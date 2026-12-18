//! Project-wide class index backing mir's [`ClassResolver`].
//!
//! Every PHP file mirrored into the workspace contributes its declared
//! class-likes (class / interface / trait / enum) here, keyed by the
//! case-insensitive fully-qualified name (leading `\` stripped).  Resolution is
//! therefore driven purely by what the project actually declares — no
//! `composer.json`, PSR-4/PSR-0 mapping or framework directory conventions are
//! consulted.
//!
//! The map is updated eagerly when a file is mirrored, edited or removed; the
//! lexical declaration scan is intentionally lightweight (it does not need a
//! full parse or mir definitions) so it can run inside the workspace scan's
//! hot path.  File declarations are also refreshed from `FileIndex` after the
//! scan's index prewarm, so the authoritative mir-derived declarations win.

use std::path::PathBuf;
use std::sync::Arc;

use dashmap::DashMap;
use php_lexer::{Lexer, Token, TokenKind};

/// Shared FQN → file URI map implementing mir's `ClassResolver`.
///
/// Values are stored as the file's URI string (`file:///...`), matching the
/// key mir uses for every workspace file, and returned as a `PathBuf` of that
/// URI string exactly like the old PSR-4 resolver did.
#[derive(Default)]
pub(crate) struct ProjectClassIndex {
    /// lowercase FQN (no leading `\`) → owning file URI.
    by_fqn: DashMap<String, Arc<str>>,
    /// lowercase FQN list per file URI, for removal/update on edits.
    by_file: DashMap<Arc<str>, Vec<String>>,
}

impl ProjectClassIndex {
    /// Replace all declarations attributed to `uri` with `fqns`.
    pub(crate) fn update_file(&self, uri: &str, fqns: Vec<String>) {
        // Normalize keys case-insensitively and deduplicate.
        let mut keys: Vec<String> = fqns
            .into_iter()
            .map(|f| fqn_key(&f))
            .filter(|k| !k.is_empty())
            .collect();
        keys.sort_unstable();
        keys.dedup();

        let uri_arc: Arc<str> = Arc::from(uri);
        let old = self.by_file.insert(Arc::clone(&uri_arc), keys.clone());
        if let Some(old_keys) = old {
            for key in old_keys {
                if keys.binary_search(&key).is_err() {
                    self.by_fqn
                        .remove_if(&key, |_, v| v.as_ref() == uri_arc.as_ref());
                }
            }
        }
        let new_is_vendor = is_vendor_uri(uri);
        for key in keys {
            let replace = match self.by_fqn.get(&key) {
                None => true,
                Some(existing) => {
                    // Duplicate FQNs: prefer a non-vendor declaration over a
                    // vendor one, otherwise keep the existing owner.
                    existing.as_ref() == uri_arc.as_ref()
                        || (is_vendor_uri(existing.as_ref()) && !new_is_vendor)
                }
            };
            if replace {
                self.by_fqn.insert(key, Arc::clone(&uri_arc));
            }
        }
    }

    /// Drop every declaration attributed to `uri`.
    pub(crate) fn remove_file(&self, uri: &str) {
        let Some((_, keys)) = self.by_file.remove(uri) else {
            return;
        };
        for key in keys {
            self.by_fqn.remove_if(&key, |_, v| v.as_ref() == uri);
        }
    }

    /// Clear all state (used when the salsa session is rebuilt from scratch).
    pub(crate) fn clear(&self) {
        self.by_fqn.clear();
        self.by_file.clear();
    }

    #[allow(dead_code)]
    pub(crate) fn class_count(&self) -> usize {
        self.by_fqn.len()
    }

    pub(crate) fn resolve_uri(&self, fqcn: &str) -> Option<Arc<str>> {
        let key = fqn_key(fqcn);
        self.by_fqn.get(&key).map(|v| Arc::clone(v.value()))
    }
}

impl mir_analyzer::ClassResolver for ProjectClassIndex {
    fn resolve(&self, fqcn: &str) -> Option<PathBuf> {
        self.resolve_uri(fqcn)
            .map(|uri| PathBuf::from(uri.as_ref()))
    }
}

/// Case-insensitive FQN key: leading `\` stripped, ASCII lowercased. PHP class
/// names are case-insensitive, so `App\Foo` and `app\foo` are one symbol.
pub(crate) fn fqn_key(fqn: &str) -> String {
    fqn.trim_start_matches('\\').to_ascii_lowercase()
}

fn is_vendor_uri(uri: &str) -> bool {
    uri.split('/').any(|seg| seg == "vendor")
}

fn is_ident_text(text: &str) -> bool {
    let mut bytes = text.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    let ident = |b: u8| b.is_ascii_alphanumeric() || b == b'_' || b >= 0x80;
    (first.is_ascii_alphabetic() || first == b'_' || first >= 0x80) && bytes.all(ident)
}

fn next_non_comment(lexer: &mut Lexer<'_>) -> Option<Token> {
    loop {
        let token = lexer.next_token();
        if token.kind == TokenKind::Eof {
            return None;
        }
        if !token.kind.is_comment() {
            return Some(token);
        }
    }
}

fn token_text<'a>(source: &'a str, token: Token) -> &'a str {
    source
        .get(token.span.start as usize..token.span.end as usize)
        .unwrap_or("")
}

/// Lexically extract every class-like FQN declared in `source` (no leading
/// `\`), in deterministic order. Handles simple and braced namespaces,
/// multiple namespaces per file, attributes/readonly modifiers (irrelevant to
/// the token scan) and skips `::class` and anonymous `new class` forms.
pub(crate) fn declared_class_fqns(source: &str) -> Vec<String> {
    let mut lexer = Lexer::new(source);
    let mut out: Vec<String> = Vec::new();
    let mut prev_kind: Option<TokenKind> = None;
    let mut depth: usize = 0;
    let mut simple_ns = String::new();
    let mut braced_ns: Vec<(usize, String)> = Vec::new();
    let mut pending: Option<Token> = None;

    loop {
        let token = match pending.take() {
            Some(t) => t,
            None => match next_non_comment(&mut lexer) {
                Some(t) => t,
                None => break,
            },
        };
        let kind = token.kind;

        match kind {
            TokenKind::LeftBrace => {
                depth += 1;
                prev_kind = Some(kind);
                continue;
            }
            TokenKind::RightBrace => {
                depth = depth.saturating_sub(1);
                while braced_ns.last().is_some_and(|(d, _)| *d > depth) {
                    braced_ns.pop();
                }
                prev_kind = Some(kind);
                continue;
            }
            TokenKind::Namespace => {
                // `namespace\Foo` (relative name) is not a declaration.
                let Some(next) = next_non_comment(&mut lexer) else {
                    break;
                };
                if next.kind == TokenKind::Backslash {
                    pending = Some(next);
                    prev_kind = Some(kind);
                    continue;
                }
                let mut name = String::new();
                let mut cur = Some(next);
                while let Some(t) = cur.take() {
                    match t.kind {
                        TokenKind::LeftBrace => {
                            depth += 1;
                            braced_ns.push((depth, name.trim_matches('\\').to_string()));
                            break;
                        }
                        TokenKind::Semicolon => {
                            simple_ns = name.trim_matches('\\').to_string();
                            break;
                        }
                        TokenKind::Backslash => {
                            if !name.is_empty() {
                                name.push('\\');
                            }
                            cur = next_non_comment(&mut lexer);
                        }
                        _ => {
                            let text = token_text(source, t);
                            if is_ident_text(text) {
                                name.push_str(text);
                                cur = next_non_comment(&mut lexer);
                            } else {
                                pending = Some(t);
                                break;
                            }
                        }
                    }
                }
                prev_kind = Some(kind);
                continue;
            }
            TokenKind::Class | TokenKind::Interface | TokenKind::Trait | TokenKind::Enum_
                if !matches!(
                    prev_kind,
                    Some(
                        TokenKind::DoubleColon
                            | TokenKind::New
                            | TokenKind::Function
                            | TokenKind::Const
                            | TokenKind::Arrow
                            | TokenKind::NullsafeArrow
                    )
                ) =>
            {
                let Some(name_token) = next_non_comment(&mut lexer) else {
                    break;
                };
                let name_text = token_text(source, name_token);
                if !is_ident_text(name_text) {
                    pending = Some(name_token);
                    prev_kind = Some(kind);
                    continue;
                }
                let Some(after) = next_non_comment(&mut lexer) else {
                    // Malformed trailing declaration; treat as declaration.
                    let ns = active_namespace(&braced_ns, &simple_ns);
                    out.push(qualify(&ns, name_text));
                    break;
                };
                let valid = match kind {
                    TokenKind::Class => matches!(
                        after.kind,
                        TokenKind::LeftBrace | TokenKind::Extends | TokenKind::Implements
                    ),
                    TokenKind::Interface => {
                        matches!(after.kind, TokenKind::LeftBrace | TokenKind::Extends)
                    }
                    TokenKind::Trait => after.kind == TokenKind::LeftBrace,
                    TokenKind::Enum_ => matches!(
                        after.kind,
                        TokenKind::LeftBrace | TokenKind::Implements | TokenKind::Colon
                    ),
                    _ => false,
                };
                if valid {
                    let ns = active_namespace(&braced_ns, &simple_ns);
                    out.push(qualify(&ns, name_text));
                }
                prev_kind = Some(name_token.kind);
                pending = Some(after);
                continue;
            }
            _ => {}
        }
        prev_kind = Some(kind);
    }

    out.sort_by(|a, b| a.to_ascii_lowercase().cmp(&b.to_ascii_lowercase()));
    out.dedup_by(|a, b| a.eq_ignore_ascii_case(b));
    out
}

fn active_namespace(braced_ns: &[(usize, String)], simple_ns: &str) -> String {
    braced_ns
        .last()
        .map(|(_, ns)| ns.clone())
        .unwrap_or_else(|| simple_ns.to_string())
}

fn qualify(ns: &str, short: &str) -> String {
    let ns = ns.trim_matches('\\');
    if ns.is_empty() {
        short.to_string()
    } else {
        format!("{ns}\\{short}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fqns(src: &str) -> Vec<String> {
        declared_class_fqns(src)
    }

    #[test]
    fn extracts_simple_and_braced_namespaces() {
        let mut got = fqns(
            "<?php\nnamespace App\\Model;\nclass User {}\ninterface Contract {}\ntrait Helpers {}\nenum Status: string { case A = 'a'; }\n",
        );
        got.sort();
        assert_eq!(
            got,
            [
                "App\\Model\\Contract",
                "App\\Model\\Helpers",
                "App\\Model\\Status",
                "App\\Model\\User",
            ]
        );
        let braced = fqns("<?php\nnamespace A { class One {} }\nnamespace B { trait Two {} }\n");
        assert!(braced.contains(&"A\\One".to_string()));
        assert!(braced.contains(&"B\\Two".to_string()));
        assert_eq!(braced.len(), 2);
    }

    #[test]
    fn ignores_class_keyword_lookalikes_and_anonymous_classes() {
        let src = r#"<?php
namespace App;
class Real {
    public function f(): string { return self::class; }
}
$x = new class { public function nope(): void {} };
enum Suit: string { case Hearts = 'H'; }
interface I {}
trait T {}
"#;
        let mut got = fqns(src);
        got.sort();
        assert_eq!(got, ["App\\I", "App\\Real", "App\\Suit", "App\\T"]);
    }

    #[test]
    fn handles_global_namespace_and_nested_braced_namespaces() {
        let got = fqns("<?php\nclass GlobalClass {}\nnamespace { class InsideGlobal {} }\n");
        assert!(got.contains(&"GlobalClass".to_string()));
        assert!(got.contains(&"InsideGlobal".to_string()));
    }

    #[test]
    fn index_updates_and_removes_files() {
        let index = ProjectClassIndex::default();
        index.update_file("file:///a.php", vec!["App\\A".into(), "App\\B".into()]);
        assert_eq!(
            index.resolve_uri("\\app\\a").as_deref(),
            Some("file:///a.php")
        );
        index.update_file("file:///a.php", vec!["App\\A".into(), "App\\C".into()]);
        assert!(index.resolve_uri("App\\B").is_none());
        assert_eq!(
            index.resolve_uri("App\\C").as_deref(),
            Some("file:///a.php")
        );
        index.remove_file("file:///a.php");
        assert!(index.resolve_uri("App\\A").is_none());
        assert_eq!(index.class_count(), 0);
    }
}
