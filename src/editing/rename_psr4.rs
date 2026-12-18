//! PSR-4 class-file migration and docblock/string FQN sync for symbol rename.
//!
//! `textDocument/rename` edits only the symbol's code references (mir's
//! posting lists, `src/editing/rename.rs`), which leaves two gaps for class
//! renames:
//!
//! 1. the class file itself keeps its old PSR-4 name (`src/Old.php` for
//!    `App\Old` → `App\New`), so the autoload map breaks until the file is
//!    moved by hand;
//! 2. docblock type positions (`@param App\Old $x`, `@return Old`) and string
//!    literals (`'App\Old'`, `"App\Old"`) are not code references and keep
//!    spelling the old FQN.
//!
//! This module closes both. [`class_file_migration`] decides — under a strict
//! whitelist — where the file moves to, [`fqn_sync_edits`] rewrites docblock
//! type names (via `file_rename::docblock_reference_edits`, the same channel
//! the `willRenameFiles` handler uses) and string occurrences, and
//! [`with_file_rename`] turns a `changes`-only `WorkspaceEdit` into a
//! `documentChanges` one carrying the `RenameFile` operation last: clients
//! apply text edits against the old URI and only then move the file, so the
//! rename must not come first.
//!
//! `use` import lines need no channel here — mir records them under separate
//! `use:` postings and `indexed_rename` already rewrites them.

use std::ops::ControlFlow;
use std::path::{Component, Path, PathBuf};

use php_ast::visitor::{Visitor, walk_expr};
use php_ast::{Expr, ExprKind, NamespaceBody, Span, Stmt, StmtKind, UseKind};
use tower_lsp_server::ls_types::{
    DocumentChangeOperation, DocumentChanges, OneOf, OptionalVersionedTextDocumentIdentifier,
    Position, RenameFile, RenameFileOptions, ResourceOp, TextDocumentEdit, TextEdit, Uri,
    WorkspaceEdit,
};

use crate::document::ast::{use_item_alias_and_fqn, ParsedDoc};
use crate::editing::file_rename::{docblock_reference_edits, namespace_of};
use crate::editing::rename::sort_and_dedup_edits;
use crate::lang::file_header::namespace_at;
use crate::lang::is_php_keyword;
use crate::text::{fqn_short_name, qualify_name};

// ── Symbol resolution ────────────────────────────────────────────────────────

/// The class-like FQN a class rename at `position` targets: the doc's own
/// class-like declaration spelled `word` (the declaration-site cursor), else
/// the `use` import binding `word` (cursor on an import line or on a
/// reference resolving through it), else the active namespace. `None` when
/// `word` cannot name a class-like at all (`$variable`, qualified spelling,
/// keyword).
///
/// This is a text/AST resolution only — callers gate the result through the
/// workspace index (`find_class_like`) before acting on it.
pub(crate) fn class_fqn_at(doc: &ParsedDoc, position: Position, word: &str) -> Option<String> {
    let word = word.trim_start_matches('$').trim_start_matches('\\');
    if word.is_empty() || word.contains('\\') || word.contains('$') {
        return None;
    }
    // Keyword-named class-likes don't exist: a hit here is a method or
    // function name, which no PSR-4 migration may move.
    if is_php_keyword(word) {
        return None;
    }
    let stmts = &doc.program().stmts;
    let offset = doc.view().byte_of_position(position);
    let segment = namespace_at(stmts, offset);

    // Declaration-site cursor: the file declares a class-like `word`. PHP
    // forbids importing a short name the file also declares, so the
    // declaration wins over any import binding of the same spelling.
    if let Some(decl_start) = declared_class_like_start(stmts, word) {
        let ns = namespace_at(stmts, decl_start).name();
        return Some(qualify_name(&ns, word));
    }
    if let Some(fqn) = imported_class_fqn(segment.stmts, word) {
        return Some(fqn);
    }
    Some(qualify_name(&segment.name(), word))
}

/// Span start of the first class-like declaration in `stmts` (through any
/// nesting level) whose short name is `word`, ASCII case-insensitive.
fn declared_class_like_start(stmts: &[Stmt<'_, '_>], word: &str) -> Option<u32> {
    let mut finder = DeclFinder { word, found: None };
    for stmt in stmts {
        let _ = finder.visit_stmt(stmt);
        if finder.found.is_some() {
            break;
        }
    }
    finder.found
}

struct DeclFinder<'w> {
    word: &'w str,
    found: Option<u32>,
}

impl<'arena, 'src> Visitor<'arena, 'src> for DeclFinder<'_> {
    type Break = ();

    fn visit_stmt(&mut self, stmt: &Stmt<'arena, 'src>) -> ControlFlow<()> {
        let hit = match &stmt.kind {
            StmtKind::Class(c) => c
                .name
                .and_then(|n| n.as_str())
                .is_some_and(|n| n.eq_ignore_ascii_case(self.word)),
            StmtKind::Interface(d) => d
                .name
                .as_str()
                .is_some_and(|n| n.eq_ignore_ascii_case(self.word)),
            StmtKind::Trait(d) => d
                .name
                .as_str()
                .is_some_and(|n| n.eq_ignore_ascii_case(self.word)),
            StmtKind::Enum(d) => d
                .name
                .as_str()
                .is_some_and(|n| n.eq_ignore_ascii_case(self.word)),
            _ => false,
        };
        if hit {
            self.found = Some(stmt.span.start);
            return ControlFlow::Break(());
        }
        php_ast::visitor::walk_stmt(self, stmt)
    }
}

/// The FQN of the class import binding `word` as its alias or short name —
/// `use App\Old`, `use App\Old as Old`, `use App\{Old, Other}` — else `None`.
fn imported_class_fqn(stmts: &[Stmt<'_, '_>], word: &str) -> Option<String> {
    for stmt in stmts {
        match &stmt.kind {
            StmtKind::Use(u) if u.kind == UseKind::Normal => {
                for item in u.uses.iter() {
                    if !matches!(item.kind, None | Some(UseKind::Normal)) {
                        continue;
                    }
                    let (alias, fqn) = use_item_alias_and_fqn(item);
                    if alias.eq_ignore_ascii_case(word) {
                        return Some(fqn.trim_start_matches('\\').to_string());
                    }
                }
            }
            StmtKind::Namespace(ns) => {
                if let NamespaceBody::Braced(inner) = &ns.body
                    && let Some(fqn) = imported_class_fqn(&inner.stmts, word)
                {
                    return Some(fqn);
                }
            }
            _ => {}
        }
    }
    None
}

/// `old_fqn` with its last segment replaced by the bare identifier
/// `new_name`; `None` when `new_name` isn't a rename of just the short name
/// (a namespace-moving "rename" needs `willRenameFiles`, not this channel).
pub(crate) fn renamed_fqn(old_fqn: &str, new_name: &str) -> Option<String> {
    let new_name = new_name.trim_start_matches('\\');
    if new_name.contains('\\') || !is_class_like_name(new_name) {
        return None;
    }
    Some(qualify_name(namespace_of(old_fqn), new_name))
}

// ── PSR-4 file migration ─────────────────────────────────────────────────────

/// `(namespace prefix ending in `\`, root directory)` pairs from every
/// workspace root's project `composer.json` — `autoload` + `autoload-dev`
/// psr-4 sections, longest prefix first. Mirrors `lang::autoload`'s private
/// project-entry extraction (`read_project_psr4_entries` feeds the resolution
/// map; here the raw entries drive the file-move path math), including its
/// vendor exclusion: only the project's own manifest is read, so vendor
/// packages never become migration roots.
pub(crate) fn project_psr4_entries(roots: &[PathBuf]) -> Vec<(String, PathBuf)> {
    let mut entries: Vec<(String, PathBuf)> = Vec::new();
    for root in roots {
        let Some(composer_root) = find_composer_root(root) else {
            continue;
        };
        let Ok(text) = std::fs::read_to_string(composer_root.join("composer.json")) else {
            continue;
        };
        let Ok(json) = serde_json::from_str::<serde_json::Value>(&text) else {
            continue;
        };
        for section in ["autoload", "autoload-dev"] {
            let Some(psr4) = json
                .get(section)
                .and_then(|a| a.get("psr-4"))
                .and_then(|v| v.as_object())
            else {
                continue;
            };
            for (ns, paths) in psr4 {
                let prefix = if ns.ends_with('\\') {
                    ns.clone()
                } else {
                    format!("{ns}\\")
                };
                match paths {
                    serde_json::Value::String(s) => {
                        entries.push((prefix, composer_root.join(s)));
                    }
                    serde_json::Value::Array(arr) => {
                        for item in arr {
                            if let Some(s) = item.as_str() {
                                entries.push((prefix.clone(), composer_root.join(s)));
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    entries.sort_by_key(|e| std::cmp::Reverse(e.0.len()));
    entries
}

/// Nearest ancestor of `start` (at most 8 levels up) holding a
/// `composer.json` — the same walk `lang::autoload` does to build the PSR-4
/// map, so a workspace rooted at a `src/` subdir still finds the manifest.
fn find_composer_root(start: &Path) -> Option<PathBuf> {
    let mut dir = start.to_path_buf();
    for _ in 0..8 {
        if dir.join("composer.json").is_file() {
            return Some(dir);
        }
        if !dir.pop() {
            return None;
        }
    }
    None
}

/// Where the class file of `old_fqn` moves when its last segment becomes
/// `new_name`, under the migration whitelist. `None` means the rename must
/// stay references-only:
///
/// - `old_fqn` must sit under exactly one project PSR-4 entry. Composer's own
///   rule picks the longest matching prefix, so nested entries
///   (`App\` → `src`, `App\Model\` → `lib`) stay deterministic — but two
///   entries of the same prefix length with different roots make the mapping
///   ambiguous and are refused.
/// - neither path may cross a `vendor` directory: a psr-4 entry pointing into
///   a dependency tree is never auto-moved.
/// - `new_name` must be a bare identifier renaming only the short name.
///
/// Returns `(old class file path, new class file path)`; the caller decides
/// whether the old file really exists on disk.
pub(crate) fn class_file_migration(
    entries: &[(String, PathBuf)],
    old_fqn: &str,
    new_name: &str,
) -> Option<(PathBuf, PathBuf)> {
    let old = old_fqn.trim_start_matches('\\');
    let new_name = new_name.trim_start_matches('\\');
    if old.is_empty()
        || new_name.contains('\\')
        || !is_class_like_name(new_name)
        || fqn_short_name(old).eq_ignore_ascii_case(new_name)
    {
        return None;
    }

    // Longest matching prefix is composer's own resolution rule; a second
    // equally long match with a different root makes the mapping ambiguous.
    let mut match_len = 0usize;
    let mut root: Option<&Path> = None;
    let mut ambiguous = false;
    for (prefix, dir) in entries {
        if !matches_prefix(old, prefix) {
            continue;
        }
        match match_len.cmp(&prefix.len()) {
            std::cmp::Ordering::Less => {
                match_len = prefix.len();
                root = Some(dir);
                ambiguous = false;
            }
            std::cmp::Ordering::Equal => ambiguous |= root.is_some_and(|r| r != dir.as_path()),
            std::cmp::Ordering::Greater => {}
        }
    }
    if ambiguous {
        return None;
    }
    let root = root?;
    let tail = &old[match_len..];
    if tail.is_empty() {
        // The entry maps a class-like itself (`"Foo": "src"`), not a
        // namespace directory — nothing to relocate beneath it.
        return None;
    }

    let segments: Vec<&str> = tail.split('\\').collect();
    if segments.iter().any(|seg| seg.is_empty()) {
        return None;
    }
    let mut old_path = root.to_path_buf();
    let mut new_path = root.to_path_buf();
    for seg in &segments[..segments.len() - 1] {
        old_path.push(seg);
        new_path.push(seg);
    }
    old_path.push(format!("{}.php", segments[segments.len() - 1]));
    new_path.push(format!("{new_name}.php"));
    if is_under_vendor(&old_path) || is_under_vendor(&new_path) {
        return None;
    }
    Some((old_path, new_path))
}

/// True when `fqn` lives under the namespace `prefix` (`App\`), ASCII
/// case-insensitive — the prefix must align on a `\` boundary.
fn matches_prefix(fqn: &str, prefix: &str) -> bool {
    let Some(ns) = prefix.strip_suffix('\\') else {
        return false;
    };
    if ns.is_empty() {
        return false;
    }
    fqn.get(..ns.len())
        .is_some_and(|head| head.eq_ignore_ascii_case(ns))
        && fqn[ns.len()..].starts_with('\\')
}

/// A bare PHP identifier: letter/underscore first, letters/digits/underscores
/// after. Anything else (`$x`, `9New`, `New-Name`) can't be a class-like's
/// new name and refuses the migration.
fn is_class_like_name(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(c) if c.is_alphabetic() || c == '_' => {}
        _ => return false,
    }
    chars.all(|c| c.is_alphanumeric() || c == '_')
}

/// True when any path component is `vendor`: a psr-4 entry pointing into (or
/// across) a dependency directory must never be auto-moved.
fn is_under_vendor(path: &Path) -> bool {
    path.components()
        .any(|c| matches!(c, Component::Normal(seg) if seg.eq_ignore_ascii_case("vendor")))
}

// ── docblock / string FQN sync ───────────────────────────────────────────────

/// Edits syncing every docblock/string spelling of `old_fqn` in `doc` to
/// `new_fqn`. Docblock type positions go through
/// [`docblock_reference_edits`] with no target namespace — a class rename
/// keeps its namespace, so unqualified names need no import insertion and
/// that path degrades to plain short-name rewrites. Code references are
/// mir's job and live outside these channels, so the combined edit list
/// never overlaps the posting-list edits.
pub(crate) fn fqn_sync_edits(doc: &ParsedDoc, old_fqn: &str, new_fqn: &str) -> Vec<TextEdit> {
    let old = old_fqn.trim_start_matches('\\');
    if old.is_empty() || old.eq_ignore_ascii_case(new_fqn.trim_start_matches('\\')) {
        return Vec::new();
    }
    let mut edits = docblock_reference_edits(doc, old_fqn, new_fqn, None);
    edits.extend(string_fqn_edits(doc, old_fqn, new_fqn));
    sort_and_dedup_edits(&mut edits);
    edits
}

/// Text edits rewriting occurrences of `old_fqn` (leading `\` optional) in
/// `doc`'s string literals. The parser has already classified the literal
/// regions — quoted strings, heredocs, nowdocs — so this needs no lexer.
/// Global-namespace names (`'Old'`) are skipped: without a `\` separator a
/// bare word is indistinguishable from prose inside a string.
fn string_fqn_edits(doc: &ParsedDoc, old_fqn: &str, new_fqn: &str) -> Vec<TextEdit> {
    let old = old_fqn.trim_start_matches('\\');
    if !old.contains('\\') {
        return Vec::new();
    }
    let source = doc.source();
    let view = doc.view();
    let mut edits = Vec::new();
    for region in string_literal_spans(doc) {
        for (start, end, new_text) in fqn_occurrences_in_region(source, region, old_fqn, new_fqn) {
            edits.push(TextEdit {
                range: view.range_of(Span::new(start, end)),
                new_text,
            });
        }
    }
    edits
}

/// Source spans of PHP string literals that may carry a class FQN: quoted
/// strings (interpolated or not) and heredocs/nowdocs. Backtick shell-execs
/// are descended into (they can nest literals) but never recorded.
fn string_literal_spans(doc: &ParsedDoc) -> Vec<Span> {
    struct Collector {
        spans: Vec<Span>,
    }

    impl<'arena, 'src> Visitor<'arena, 'src> for Collector {
        type Break = ();

        fn visit_expr(&mut self, expr: &Expr<'arena, 'src>) -> ControlFlow<()> {
            match &expr.kind {
                ExprKind::String(_) | ExprKind::Nowdoc { .. } => {
                    self.spans.push(expr.span);
                    ControlFlow::Continue(())
                }
                ExprKind::InterpolatedString(parts) | ExprKind::Heredoc { parts, .. } => {
                    self.spans.push(expr.span);
                    for part in parts.iter() {
                        if let php_ast::StringPart::Expr(inner) = part {
                            self.visit_expr(inner)?;
                        }
                    }
                    ControlFlow::Continue(())
                }
                ExprKind::ShellExec(parts) => {
                    for part in parts.iter() {
                        if let php_ast::StringPart::Expr(inner) = part {
                            self.visit_expr(inner)?;
                        }
                    }
                    ControlFlow::Continue(())
                }
                _ => walk_expr(self, expr),
            }
        }
    }

    let mut collector = Collector { spans: Vec::new() };
    let _ = collector.visit_program(doc.program());
    collector.spans
}

/// Occurrences of `old_fqn` (leading `\` optional, ASCII case-insensitive
/// like PHP's class-name resolution) inside `region` of `source`, as
/// `(start byte, end byte, replacement)` triples. A match must not extend a
/// longer name: rejected when a name character, `\` or `$` sits next to it —
/// so `App\Old\Sub`, `MyApp\Old`, `\\App\Old` (escaped backslash) and
/// `"$app\old"` (interpolation) spellings are left alone. Escaped forms like
/// `'App\\Old'` contain no contiguous single-backslash FQN and are skipped by
/// the same rule — a conservative miss, never a wrong edit.
fn fqn_occurrences_in_region(
    source: &str,
    region: Span,
    old_fqn: &str,
    new_fqn: &str,
) -> Vec<(u32, u32, String)> {
    let Some(text) = source.get(region.start as usize..region.end as usize) else {
        return Vec::new();
    };
    let old = old_fqn.trim_start_matches('\\');
    let new = new_fqn.trim_start_matches('\\');
    if old.is_empty() || new.is_empty() {
        return Vec::new();
    }
    let lowered = text.to_ascii_lowercase();
    let bytes = text.as_bytes();
    let is_name_char = |b: u8| b.is_ascii_alphanumeric() || b == b'_' || b >= 0x80;

    let mut out = Vec::new();
    let mut accepted: Vec<(usize, usize)> = Vec::new();
    for needle in [format!("\\{old}"), old.to_string()] {
        let needle = needle.to_ascii_lowercase();
        let mut from = 0usize;
        while let Some(at) = lowered[from..].find(&needle) {
            let at = from + at;
            let end = at + needle.len();
            from = end;
            let before_ok = at == 0
                || !(is_name_char(bytes[at - 1])
                    || bytes[at - 1] == b'\\'
                    || bytes[at - 1] == b'$');
            let after_ok = end >= bytes.len()
                || !(is_name_char(bytes[end]) || bytes[end] == b'\\' || bytes[end] == b'$');
            if !before_ok || !after_ok {
                continue;
            }
            // The leading-`\` spelling and the bare spelling can overlap; a
            // bare match inside an already-accepted leading match is the same
            // occurrence, not a second one.
            if accepted.iter().any(|(s, e)| at < *e && *s < end) {
                continue;
            }
            let replacement = if bytes[at] == b'\\' {
                format!("\\{new}")
            } else {
                new.to_string()
            };
            accepted.push((at, end));
            out.push((region.start + at as u32, region.start + end as u32, replacement));
        }
    }
    out
}

// ── WorkspaceEdit shaping ────────────────────────────────────────────────────

/// Attach the class-file move to a reference-only `WorkspaceEdit`:
/// `documentChanges` becomes an `Operations` list holding one
/// `TextDocumentEdit` per changed file (URIs sorted for a stable payload)
/// followed by the `RenameFile` operation **last** — a client applies text
/// edits against the old URI and only then moves the file, so the rename must
/// not come first. `changes` stays populated: clients without the
/// `workspace.workspaceEdit.documentChanges` capability apply `changes` and
/// silently skip the file move (the LSP lets both coexist;
/// `documentChanges` wins where supported). `ignore_if_exists` is set so a
/// client never clobbers a file the target name lands on — it skips the move
/// instead.
pub(crate) fn with_file_rename(edit: &mut WorkspaceEdit, old_path: &Path, new_path: &Path) {
    let (Some(old_uri), Some(new_uri)) =
        (Uri::from_file_path(old_path), Uri::from_file_path(new_path))
    else {
        return;
    };
    let mut uris: Vec<Uri> = edit
        .changes
        .as_ref()
        .map(|changes| changes.keys().cloned().collect())
        .unwrap_or_default();
    uris.sort_by(|a, b| a.as_str().cmp(b.as_str()));

    let mut ops = Vec::with_capacity(uris.len() + 1);
    for uri in &uris {
        let edits = edit
            .changes
            .as_ref()
            .and_then(|changes| changes.get(uri))
            .map(|list| list.iter().cloned().map(OneOf::Left).collect())
            .unwrap_or_default();
        ops.push(DocumentChangeOperation::Edit(TextDocumentEdit {
            text_document: OptionalVersionedTextDocumentIdentifier {
                uri: uri.clone(),
                version: None,
            },
            edits,
        }));
    }
    ops.push(DocumentChangeOperation::Op(ResourceOp::Rename(RenameFile {
        old_uri,
        new_uri,
        // `overwrite` would beat `ignore_if_exists`, so it stays unset.
        options: Some(RenameFileOptions {
            overwrite: None,
            ignore_if_exists: Some(true),
        }),
        annotation_id: None,
    })));
    edit.document_changes = Some(DocumentChanges::Operations(ops));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entries() -> Vec<(String, PathBuf)> {
        vec![
            ("App\\".to_string(), PathBuf::from("/proj/src")),
            ("App\\Model\\".to_string(), PathBuf::from("/proj/lib")),
        ]
    }

    // ── psr-4 new path computation ───────────────────────────────────────

    #[test]
    fn migration_moves_file_under_the_longest_matching_prefix() {
        let (old, new) =
            class_file_migration(&entries(), "App\\Model\\Old", "New").expect("migrates");
        assert_eq!(old, PathBuf::from("/proj/lib/Old.php"));
        assert_eq!(new, PathBuf::from("/proj/lib/New.php"));
    }

    #[test]
    fn migration_keeps_directory_segments_of_the_tail() {
        let entries = vec![("App\\".to_string(), PathBuf::from("/proj/src"))];
        let (old, new) =
            class_file_migration(&entries, "App\\Http\\Controller\\Old", "New").expect("migrates");
        assert_eq!(old, PathBuf::from("/proj/src/Http/Controller/Old.php"));
        assert_eq!(new, PathBuf::from("/proj/src/Http/Controller/New.php"));
    }

    // ── whitelist rejections ─────────────────────────────────────────────

    #[test]
    fn no_psr4_entry_stays_references_only() {
        assert_eq!(class_file_migration(&entries(), "Other\\Old", "New"), None);
    }

    #[test]
    fn equal_prefix_roots_are_ambiguous_and_refused() {
        let entries = vec![
            ("App\\".to_string(), PathBuf::from("/proj/src")),
            ("App\\".to_string(), PathBuf::from("/proj/packages/app")),
        ];
        assert_eq!(class_file_migration(&entries, "App\\Old", "New"), None);
    }

    #[test]
    fn vendor_roots_are_never_moved() {
        let entries = vec![("Acme\\".to_string(), PathBuf::from("/proj/vendor/acme/src"))];
        assert_eq!(class_file_migration(&entries, "Acme\\Old", "New"), None);
    }

    #[test]
    fn namespace_moving_new_name_is_refused() {
        assert_eq!(class_file_migration(&entries(), "App\\Old", "Sub\\New"), None);
    }

    #[test]
    fn non_identifier_new_names_are_refused() {
        assert_eq!(class_file_migration(&entries(), "App\\Old", "$New"), None);
        assert_eq!(class_file_migration(&entries(), "App\\Old", "9New"), None);
        assert_eq!(class_file_migration(&entries(), "App\\Old", "New-Name"), None);
    }

    #[test]
    fn case_only_rename_moves_nothing() {
        assert_eq!(class_file_migration(&entries(), "App\\old", "OLD"), None);
    }

    // ── docblock / string hit replacement ────────────────────────────────

    #[test]
    fn string_spellings_are_replaced_and_guards_held() {
        let src = r#"<?php
$a = 'App\Old';
$b = "\App\Old";
$c = 'App\Old\Sub';
$d = 'MyApp\Old';
$e = 'App\\Old';
$f = 'Old';
$g = 'still App\Old here';
"#;
        let doc = ParsedDoc::parse(src);
        let edits = string_fqn_edits(&doc, "App\\Old", "App\\New");
        let mut texts: Vec<&str> = edits.iter().map(|e| e.new_text.as_str()).collect();
        texts.sort_unstable();
        assert_eq!(texts, vec!["App\\New", "App\\New", "\\App\\New"]);
    }

    #[test]
    fn heredoc_spellings_are_replaced() {
        let src = "<?php\n$x = <<<TXT\n$cls = App\\Old::class;\nTXT;\n";
        let doc = ParsedDoc::parse(src);
        let edits = string_fqn_edits(&doc, "App\\Old", "App\\New");
        assert_eq!(edits.len(), 1);
        assert_eq!(edits[0].new_text, "App\\New");
    }

    #[test]
    fn global_namespace_names_stay_out_of_the_string_channel() {
        let doc = ParsedDoc::parse("<?php\n$a = 'Old';\n");
        assert!(string_fqn_edits(&doc, "Old", "New").is_empty());
    }

    #[test]
    fn docblock_type_positions_are_synced() {
        let src = "<?php\nnamespace App;\n/** @param Old $x @return \\App\\Old */\nclass Old {}\n";
        let doc = ParsedDoc::parse(src);
        let edits = fqn_sync_edits(&doc, "App\\Old", "App\\New");
        let mut texts: Vec<&str> = edits.iter().map(|e| e.new_text.as_str()).collect();
        texts.sort_unstable();
        // `Old` short name and the `\App\Old` qualified spelling.
        assert_eq!(texts, vec!["New", "\\App\\New"]);
    }

    #[test]
    fn docblock_aliases_keep_their_spelling() {
        let src = "<?php\nnamespace Other;\nuse App\\Old as W;\n/** @var W $x */\n$a = 1;\n";
        let doc = ParsedDoc::parse(src);
        assert!(fqn_sync_edits(&doc, "App\\Old", "App\\New").is_empty());
    }

    // ── symbol resolution ────────────────────────────────────────────────

    /// UTF-16 position of the first occurrence of `needle` in `src`.
    fn position_of(src: &str, needle: &str) -> Position {
        let at = src.find(needle).expect("needle present");
        let before = &src[..at];
        let line = before.matches('\n').count() as u32;
        let col = at - before.rfind('\n').map_or(0, |i| i + 1);
        Position::new(line, col as u32)
    }

    #[test]
    fn cursor_on_the_declaration_resolves_through_the_file_namespace() {
        let src = "<?php\nnamespace App;\nclass Old {}\n";
        let doc = ParsedDoc::parse(src);
        let pos = position_of(src, "Old");
        assert_eq!(class_fqn_at(&doc, pos, "Old"), Some("App\\Old".to_string()));
    }

    #[test]
    fn cursor_on_an_import_resolves_the_imported_fqn() {
        let src = "<?php\nuse Lib\\Widget;\n$a = 1;\n";
        let doc = ParsedDoc::parse(src);
        let pos = position_of(src, "Widget");
        assert_eq!(class_fqn_at(&doc, pos, "Widget"), Some("Lib\\Widget".to_string()));
    }

    #[test]
    fn cursor_on_an_unqualified_reference_resolves_through_imports() {
        let src = "<?php\nnamespace App;\nuse Lib\\Widget;\n$x = new Widget();\n";
        let doc = ParsedDoc::parse(src);
        let pos = position_of(src, "Widget();");
        assert_eq!(class_fqn_at(&doc, pos, "Widget"), Some("Lib\\Widget".to_string()));
    }

    #[test]
    fn keywords_and_variables_never_resolve() {
        let src = "<?php\n$list = 1;\nclass Old {}\n";
        let doc = ParsedDoc::parse(src);
        let pos = position_of(src, "$list");
        assert_eq!(class_fqn_at(&doc, pos, "$list"), None);
        assert_eq!(class_fqn_at(&doc, pos, "match"), None);
    }

    #[test]
    fn renamed_fqn_replaces_only_the_short_name() {
        assert_eq!(renamed_fqn("App\\Old", "New"), Some("App\\New".to_string()));
        assert_eq!(renamed_fqn("App\\Old", "\\Other\\New"), None);
        assert_eq!(renamed_fqn("\\App\\Old", "New"), Some("App\\New".to_string()));
    }
}
