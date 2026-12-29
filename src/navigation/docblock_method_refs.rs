//! Find-references for docblock `@method` virtual methods — the facade /
//! `__callStatic` pattern (ThinkPHP's `Db::name(...)` is the canonical case:
//! a class docblock `@method static Query name(string $name)` documents a
//! method the class only forwards via `__callStatic`, so mir never sees a
//! real declaration and produces no method-level reference postings for the
//! call sites; find-references from the tag (or from a call site) comes back
//! empty without this module).
//!
//! Collection model — a per-file, token-level scan (cost model mirrors
//! `class_alias_edges`: a `::` + method-name substring gate first, then one
//! `php_lexer` pass per gated file; string literals, comments, heredocs and
//! inline HTML are single lexer tokens and can never form a call shape). The
//! class side of `Ident::method(` is resolved *per file* the way PHP resolves
//! it at that file's call sites: leading `\` is already-qualified, the first
//! segment may be a `use` import (plain, `as` alias, or group import — via
//! `use_imports::import_alias_pairs`), `namespace\` is relative to the file's
//! namespace, and anything unqualified hangs off the file's own namespace.
//! A hit is a range over the method-name token, exactly the span the mir
//! posting path would report for a real method.
//!
//! Boundaries (deliberate, this round):
//! - Dynamic member calls (`$db->name(...)`) are NOT collected — attributing
//!   a receiver expression to the host class needs flow/type inference, a
//!   much larger risk surface for a `__call`-forwarded target. Static
//!   `Owner::name(...)` is the shape the facade pattern (and ThinkPHP 5)
//!   actually produces.
//! - `self::name(...)` / `static::name(...)` inside the host class would also
//!   resolve to it, but per-file enclosing-class tracking is not worth the
//!   false-positive risk here; the same-namespace short-name form
//!   (`Db::name(...)` in `namespace think`) IS resolved.
//! - Non-call mentions are excluded: `use` import lines import the *class*,
//!   not the method, and `Owner::name` without a `(` (constant position,
//!   `::class`, strings, comments) is not a call site.
//! - Virtual methods named with PHP reserved words (`@method static X list`)
//!   are collected normally here: the cursor branch runs before the bareword
//!   gate, and a call-site token after `::` is already allowed by
//!   `crate::lang::is_unresolvable_bareword_at`.

// Reached only through the server, which is not built for wasm.
#![cfg_attr(target_family = "wasm", allow(dead_code))]

use php_lexer::{Lexer, TokenKind};
use tower_lsp_server::ls_types::{Position, Range};

use crate::document::ast::ParsedDoc;
use crate::navigation::moniker::resolve_fqn;

/// A resolved virtual-method target for the references scan: the host class
/// FQN (leading `\` stripped, source casing preserved — comparisons lowercase as needed), the
/// method name as written in the docblock, and the precise `@method` method
/// name token Location (the label the declaration/definition features jump
/// to) when the host declaration is known.
pub(crate) struct VirtualMethodTarget {
    /// The class-like (class/interface/trait/enum) whose docblock carries the
    /// `@method` tag. For a trait `@method`, every class/trait that composes
    /// the trait (and subclasses of those classes) dispatches to this tag;
    /// `call_site_owners` carries that full consumer set.
    pub owner_fqn: String,
    pub method: String,
    /// Class-like FQNs whose static `Name::method(...)` calls resolve to this
    /// virtual method: the declaring host itself plus every transitive
    /// subtype/trait user (and subclasses of trait users). The workspace scan
    /// matches the class side against this set so a trait `@method` collects
    /// call sites from every class that uses the trait.
    pub call_site_owners: Vec<String>,
    /// `(file, precise method-name token range)` of the `@method` tag itself,
    /// when the host declaration is known: from the requesting doc for a
    /// declaration-site cursor, from the workspace index for a call-site
    /// cursor. The range covers the exact method-name token (`name`), never a
    /// zero-width line anchor.
    pub decl: Option<(tower_lsp_server::ls_types::Uri, Range)>,
}

/// Branch A — cursor on a class-docblock `@method` tag's method name (the
/// position every goto-definition target for the virtual method points at).
/// The docblock must be attached to a class-like declaration (the host) and
/// the cursor must sit inside the computed method-name token range.
/// Returns the owner FQN (leading `\` stripped, source casing preserved) and
/// the exact tag-token range.
pub(crate) fn docblock_virtual_method_at(
    doc: &ParsedDoc,
    position: Position,
    word: &str,
) -> Option<(String, Range)> {
    let offset = doc.view().byte_of_position(position);
    let (short_name, doc_comment) = class_docblock_containing(&doc.program().stmts, offset)?;
    let range = crate::navigation::declaration::doc_method_tag_range(
        doc.view(),
        *doc_comment,
        word,
        Some(offset),
    )?;
    let imports = doc.file_imports();
    let owner = resolve_fqn(doc, short_name, &imports);
    Some((owner.trim_start_matches('\\').to_string(), range))
}

/// Precise `@method` method-name token range for `method` on the class-like
/// declaration whose FQN is `owner_fqn` in `doc`. Used to turn a workspace
/// index `doc_methods` row (`start_line` only, whose serialized shape must
/// stay unchanged) into the exact declaration Location without reparsing the
/// file outside the salsa cache. Walks simple and braced namespaces.
pub(crate) fn class_doc_method_range(
    doc: &ParsedDoc,
    owner_fqn: &str,
    method: &str,
    cursor: Option<u32>,
) -> Option<Range> {
    fn walk<'a, 'arena, 'src>(
        stmts: &'a [php_ast::Stmt<'arena, 'src>],
        ns: &mut String,
        doc: &'a ParsedDoc,
        owner: &str,
        method: &str,
        cursor: Option<u32>,
    ) -> Option<Range> {
        let view = doc.view();
        for stmt in stmts {
            let (name, doc_comment) = match &stmt.kind {
                php_ast::StmtKind::Class(c) => (
                    c.name.as_ref().map(|n| n.or_error()),
                    c.doc_comment.as_ref(),
                ),
                php_ast::StmtKind::Interface(i) => {
                    (Some(i.name.or_error()), i.doc_comment.as_ref())
                }
                php_ast::StmtKind::Trait(t) => (Some(t.name.or_error()), t.doc_comment.as_ref()),
                php_ast::StmtKind::Enum(e) => (Some(e.name.or_error()), e.doc_comment.as_ref()),
                php_ast::StmtKind::Namespace(ns_decl) => {
                    let name = ns_decl
                        .name
                        .as_ref()
                        .map(|n| n.to_string_repr().to_string())
                        .unwrap_or_default();
                    match &ns_decl.body {
                        php_ast::NamespaceBody::Braced(inner) => {
                            let mut inner_ns = name;
                            if let Some(range) =
                                walk(&inner.stmts, &mut inner_ns, doc, owner, method, cursor)
                            {
                                return Some(range);
                            }
                        }
                        php_ast::NamespaceBody::Simple => {
                            *ns = name;
                        }
                        _ => {}
                    }
                    continue;
                }
                _ => continue,
            };
            let Some(name) = name else { continue };
            let fqn = crate::text::qualify_name(ns, name);
            if !fqn
                .trim_start_matches('\\')
                .eq_ignore_ascii_case(owner.trim_start_matches('\\'))
            {
                continue;
            }
            if let Some(dc) = doc_comment
                && let Some(range) =
                    crate::navigation::declaration::doc_method_tag_range(view, *dc, method, cursor)
            {
                return Some(range);
            }
        }
        None
    }
    let mut ns = String::new();
    walk(
        &doc.program().stmts,
        &mut ns,
        doc,
        owner_fqn,
        method,
        cursor,
    )
}

/// The class-like declaration whose docblock contains `offset`, with the
/// class's short name. Recurses into braced namespace bodies.
fn class_docblock_containing<'a, 'arena, 'src>(
    stmts: &'a [php_ast::Stmt<'arena, 'src>],
    offset: u32,
) -> Option<(&'a str, &'a php_ast::Comment<'src>)> {
    fn contains(span: php_ast::Span, offset: u32) -> bool {
        span.start <= offset && offset < span.end
    }
    fn walk<'a, 'arena, 'src>(
        stmts: &'a [php_ast::Stmt<'arena, 'src>],
        offset: u32,
    ) -> Option<(&'a str, &'a php_ast::Comment<'src>)> {
        for stmt in stmts {
            let found = match &stmt.kind {
                php_ast::StmtKind::Class(c) => c
                    .doc_comment
                    .as_ref()
                    .filter(|dc| contains(dc.span, offset))
                    .map(|dc| (c.name.as_ref().map(|n| n.or_error()), dc)),
                php_ast::StmtKind::Interface(i) => i
                    .doc_comment
                    .as_ref()
                    .filter(|dc| contains(dc.span, offset))
                    .map(|dc| (Some(i.name.or_error()), dc)),
                php_ast::StmtKind::Trait(t) => t
                    .doc_comment
                    .as_ref()
                    .filter(|dc| contains(dc.span, offset))
                    .map(|dc| (Some(t.name.or_error()), dc)),
                php_ast::StmtKind::Enum(e) => e
                    .doc_comment
                    .as_ref()
                    .filter(|dc| contains(dc.span, offset))
                    .map(|dc| (Some(e.name.or_error()), dc)),
                php_ast::StmtKind::Namespace(ns) => match &ns.body {
                    php_ast::NamespaceBody::Braced(inner) => {
                        walk(&inner.stmts, offset).map(|(name, dc)| (Some(name), dc))
                    }
                    _ => None,
                },
                _ => None,
            };
            if let Some((Some(name), dc)) = found {
                return Some((name, dc));
            }
        }
        None
    }
    walk(stmts, offset)
}

/// Whether `position` falls inside a `/** ... */` docblock comment in `doc`.
/// Used to reject a bare-name declaration fallback that lands on an `@method`
/// tag token when the cursor was not on that tag (the explicit tag/call
/// branches are the only legitimate resolvers for virtual-method tags).
pub(crate) fn position_is_in_doc_comment(doc: &ParsedDoc, position: Position) -> bool {
    let source = doc.source();
    let offset = crate::text::position_to_byte_offset(source, position).min(source.len());
    let Some(before) = source.get(..offset) else {
        return false;
    };
    let Some(start) = before.rfind("/**") else {
        return false;
    };
    !before[start + 3..].contains("*/")
}

/// Whether the cursor at byte `offset` sits on the exact identifier token
/// `word` in real PHP code. Rejects strings, comments, heredoc/nowdoc bodies,
/// inline HTML and variable tokens — the cursor-side guard for the virtual
/// call branch, matching the lexer-level exclusion the workspace scan applies.
pub(crate) fn cursor_on_identifier_token(source: &str, offset: u32, word: &str) -> bool {
    if word.is_empty() {
        return false;
    }
    let mut lexer = Lexer::new(source);
    let mut prev_ident: Option<(u32, String)> = None;
    loop {
        let token = lexer.next_token();
        if token.kind == TokenKind::Eof {
            return false;
        }
        let start = token.span.start;
        let end = token.span.end;
        if start > offset {
            return prev_ident.is_some_and(|(prev_end, prev_text)| {
                prev_end == offset && prev_text.eq_ignore_ascii_case(word)
            });
        }
        if start <= offset && offset < end {
            let text = lexer.token_text(&token);
            if is_code_name_token(token.kind, text) {
                return text.eq_ignore_ascii_case(word);
            }
            // Cursor at the boundary immediately before a non-identifier
            // token (e.g. right after `name` before `(`): accept the previous
            // identifier ending at this offset.
            if offset == start
                && let Some((prev_end, prev_text)) = &prev_ident
                && *prev_end == offset
                && prev_text.eq_ignore_ascii_case(word)
            {
                return true;
            }
            return false;
        }
        let text = lexer.token_text(&token);
        if is_code_name_token(token.kind, text) {
            prev_ident = Some((end, text.to_string()));
        } else {
            prev_ident = None;
        }
    }
}

fn is_code_name_token(kind: TokenKind, text: &str) -> bool {
    kind != TokenKind::Variable
        && kind != TokenKind::Dollar
        && !kind.is_comment()
        && is_name_text(text)
}

/// Static call sites of one virtual method in one file's source, as
/// `(0-based line, utf16 col start, utf16 col end)` over the method-name
/// token. Case-insensitive on both sides (PHP names are).
#[cfg(test)]
pub(crate) fn scan_static_call_sites(
    source: &str,
    owner_fqn: &str,
    method: &str,
) -> Vec<(u32, u32, u32)> {
    let owner = owner_fqn.trim_start_matches('\\').to_ascii_lowercase();
    scan_static_call_sites_for_owners(source, &[owner], method)
}

/// [`scan_static_call_sites`] for a set of owner FQNs (case-insensitive,
/// leading `\` ignored). A trait `@method` is callable through every class
/// that composes the trait and through their subclasses, so the reference
/// scan matches the resolved class side against the whole consumer set.
pub(crate) fn scan_static_call_sites_for_owners(
    source: &str,
    owners: &[String],
    method: &str,
) -> Vec<(u32, u32, u32)> {
    let mut owner_set: Vec<String> = owners
        .iter()
        .map(|o| o.trim_start_matches('\\').to_ascii_lowercase())
        .filter(|o| !o.is_empty())
        .collect();
    owner_set.sort();
    owner_set.dedup();
    if owner_set.is_empty() || method.is_empty() {
        return Vec::new();
    }
    // Gate before any lexing: a file with no `::` can never yield a static
    // call, and neither can one that nowhere (case-insensitively) mentions
    // the method name.
    if !source.contains("::") || !contains_ignore_ascii_case(source, method) {
        return Vec::new();
    }
    let imports = crate::index::use_imports::import_alias_pairs(source);

    let mut lexer = Lexer::new(source);
    // Name run: segments of the last name-shaped token chain, e.g.
    // `think\Db` → ["think", "Db"], `\A\B` → ["A", "B"] + `run_abs`.
    let mut run: Vec<&str> = Vec::new();
    let mut run_abs = false;
    let mut pending_abs = false;
    let mut cont = false;
    // The identifier right after `->` / `?->` is a member name, never the
    // class side of a following `::` (`$this->foo::bar(...)`).
    let mut after_arrow = false;
    // File namespace (lowercased) and the brace depth of a braced
    // `namespace X { ... }` body still in scope.
    let mut ns: Option<String> = None;
    let mut ns_body_depth: Option<usize> = None;
    let mut depth = 0usize;
    enum Phase {
        Idle,
        /// Just consumed `::`; the class side resolved to this FQN
        /// (lowercased; `None` when there was nothing resolvable —
        /// `$x::method(...)`).
        AfterDc(Option<String>),
        /// Callee matched the method name; awaiting `(` (a first-class
        /// callable `...` is tolerated first). Holds the resolution and the
        /// callee token's span.
        AwaitParen(Option<String>, php_ast::Span),
    }
    let mut phase = Phase::Idle;
    let mut spans: Vec<php_ast::Span> = Vec::new();

    while let Some((kind, text, span)) = next_non_comment(&mut lexer) {
        let suppress_name_run = std::mem::take(&mut after_arrow);
        // The `::`-adjacent phases first; a non-matching token falls through
        // to the idle rules so it still participates in the name run.
        let phase_taken = std::mem::replace(&mut phase, Phase::Idle);
        match phase_taken {
            Phase::AfterDc(resolved) => {
                if text.eq_ignore_ascii_case(method) {
                    phase = Phase::AwaitParen(resolved, span);
                    continue;
                }
                // fall through: the non-matching callee token is handled by
                // the idle rules below (it may start a fresh name run).
            }
            Phase::AwaitParen(resolved, callee) => match kind {
                TokenKind::LeftParen => {
                    if resolved.as_deref().is_some_and(|resolved| {
                        owner_set
                            .binary_search_by(|probe| probe.as_str().cmp(resolved))
                            .is_ok()
                    }) {
                        spans.push(callee);
                    }
                    continue;
                }
                // PHP 8.1 first-class callable creation: `Owner::name(...)`.
                TokenKind::Ellipsis => {
                    phase = Phase::AwaitParen(resolved, callee);
                    continue;
                }
                // fall through to the idle rules for this token.
                _ => {}
            },
            Phase::Idle => {}
        }
        match kind {
            TokenKind::LeftBrace => {
                depth += 1;
                reset_run(&mut run, &mut run_abs, &mut pending_abs, &mut cont);
            }
            TokenKind::RightBrace => {
                depth = depth.saturating_sub(1);
                if ns_body_depth.is_some_and(|body| depth < body) {
                    ns = None;
                    ns_body_depth = None;
                }
                reset_run(&mut run, &mut run_abs, &mut pending_abs, &mut cont);
            }
            TokenKind::Backslash => {
                if run.is_empty() {
                    pending_abs = true;
                } else {
                    cont = true;
                }
            }
            TokenKind::DoubleColon => {
                let resolved = resolve_class_side(&run, run_abs, ns.as_deref(), &imports);
                phase = Phase::AfterDc(resolved);
                reset_run(&mut run, &mut run_abs, &mut pending_abs, &mut cont);
            }
            TokenKind::Arrow | TokenKind::NullsafeArrow => {
                after_arrow = true;
                reset_run(&mut run, &mut run_abs, &mut pending_abs, &mut cont);
            }
            TokenKind::Namespace if lexer.peek().kind == TokenKind::Backslash => {
                // `namespace\Db::...` — the relative-namespace operator, not a
                // declaration: `namespace` there participates in the name run.
                run = vec![text];
                run_abs = false;
                cont = true;
            }
            TokenKind::Namespace => {
                // `namespace X;` / `namespace X {` — track the file namespace
                // (braced form is scoped until its closing brace).
                let mut segments: Vec<&str> = Vec::new();
                while let Some((k, t, _)) = next_non_comment(&mut lexer) {
                    match k {
                        TokenKind::Semicolon => {
                            if !segments.is_empty() {
                                ns = Some(segments.join("\\").to_ascii_lowercase());
                            }
                            break;
                        }
                        TokenKind::LeftBrace => {
                            depth += 1;
                            ns_body_depth = Some(depth);
                            if !segments.is_empty() {
                                ns = Some(segments.join("\\").to_ascii_lowercase());
                            }
                            break;
                        }
                        TokenKind::Backslash => {}
                        _ if is_name_text(t) => segments.push(t),
                        _ => break,
                    }
                }
                reset_run(&mut run, &mut run_abs, &mut pending_abs, &mut cont);
            }
            // Only real identifier tokens start a fresh name run. Keyword
            // tokens (`return`, `new`, `echo`, ...) must reset the run: a
            // keyword followed by `\` (`return \think\Db::name(...)`) is
            // NOT part of a qualified class name — the lexer only folds a
            // keyword into an identifier when it is directly followed by `\`
            // with no whitespace (`implements\A`).
            _ if kind == TokenKind::Identifier && is_name_text(text) => {
                if suppress_name_run {
                    reset_run(&mut run, &mut run_abs, &mut pending_abs, &mut cont);
                } else if cont {
                    run.push(text);
                    cont = false;
                } else {
                    run = vec![text];
                    run_abs = std::mem::take(&mut pending_abs);
                }
            }
            // After a `\`, a keyword token is still a qualified-name segment
            // (`Foo\List::name(...)`); only that continuation slot accepts
            // non-Identifier tokens.
            _ if cont && is_name_text(text) => {
                run.push(text);
                cont = false;
            }
            _ => reset_run(&mut run, &mut run_abs, &mut pending_abs, &mut cont),
        }
    }
    span_line_cols(source, &spans)
}

fn reset_run(run: &mut Vec<&str>, run_abs: &mut bool, pending_abs: &mut bool, cont: &mut bool) {
    run.clear();
    *run_abs = false;
    *pending_abs = false;
    *cont = false;
}

/// Next non-comment token: `(kind, text, span)`. The lexer yields comments
/// as tokens; every raw token-stream scanner in this crate skips them the
/// same way (`use_imports`' `Tokens` wrapper is the precedent).
fn next_non_comment<'src>(
    lexer: &mut Lexer<'src>,
) -> Option<(TokenKind, &'src str, php_ast::Span)> {
    loop {
        let token = lexer.next_token();
        if token.kind == TokenKind::Eof {
            return None;
        }
        if token.kind.is_comment() {
            continue;
        }
        let text = lexer.token_text(&token);
        return Some((token.kind, text, token.span));
    }
}

/// Resolve the class side of `Segments::method(...)` the way PHP resolves the
/// name at that call site, lowercased for the owner comparison. Mirrors
/// `class_alias_edges::resolve_class_name` (leading `\` is absolute,
/// first-segment `use` alias expansion, `namespace\` relative, unqualified
/// names hang off the file's own namespace).
fn resolve_class_side(
    segments: &[&str],
    abs: bool,
    ns: Option<&str>,
    imports: &[(String, String)],
) -> Option<String> {
    if segments.is_empty() {
        return None;
    }
    let joined = segments.join("\\").to_ascii_lowercase();
    if abs {
        return Some(joined);
    }
    if segments[0].eq_ignore_ascii_case("namespace") {
        let rest = segments[1..].join("\\").to_ascii_lowercase();
        return Some(match ns {
            Some(ns) if !rest.is_empty() => format!("{ns}\\{rest}"),
            Some(ns) => ns.to_ascii_lowercase(),
            None => rest,
        });
    }
    if let Some((_, imported)) = imports
        .iter()
        .find(|(alias, _)| alias.eq_ignore_ascii_case(segments[0]))
    {
        let rest = segments[1..].join("\\").to_ascii_lowercase();
        return Some(if rest.is_empty() {
            imported.clone()
        } else {
            format!("{imported}\\{rest}")
        });
    }
    Some(match ns {
        Some(ns) => format!("{ns}\\{joined}"),
        None => joined,
    })
}

/// Whether `text` is a single identifier segment (`use_imports`' segment
/// rule: identifier-start char first, identifier chars throughout, keywords
/// included — a keyword-named callee like `Db::list(` must still match).
fn is_name_text(text: &str) -> bool {
    let mut bytes = text.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    let ident = |b: u8| b.is_ascii_alphanumeric() || b == b'_' || b >= 0x80;
    ident(first) && !first.is_ascii_digit() && bytes.all(ident)
}

fn contains_ignore_ascii_case(haystack: &str, needle: &str) -> bool {
    let needle = needle.as_bytes();
    if needle.is_empty() {
        return false;
    }
    haystack
        .as_bytes()
        .windows(needle.len())
        .any(|w| w.eq_ignore_ascii_case(needle))
}

/// Convert matched token spans (ascending, non-overlapping — they arrive in
/// token order) to `(line, utf16 col start, utf16 col end)`. One forward pass
/// over the source tracks the line counter and current line start; identifier
/// tokens never span a newline, so bytes inside a span need no newline scan.
fn span_line_cols(source: &str, spans: &[php_ast::Span]) -> Vec<(u32, u32, u32)> {
    if spans.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(spans.len());
    let bytes = source.as_bytes();
    let mut line: u32 = 0;
    let mut line_start: usize = 0;
    let mut si = 0usize;
    let mut i = 0usize;
    while i < bytes.len() && si < spans.len() {
        let span = spans[si];
        if i == span.start as usize {
            let start = utf16_len(&source[line_start..i]);
            let end = start + utf16_len(&source[i..span.end as usize]);
            out.push((line, start, end));
            si += 1;
            i = span.end as usize;
            continue;
        }
        if bytes[i] == b'\n' {
            line += 1;
            line_start = i + 1;
        }
        i += 1;
    }
    out
}

fn utf16_len(s: &str) -> u32 {
    s.chars().map(char::len_utf16).sum::<usize>() as u32
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sites(src: &str, owner: &str, method: &str) -> Vec<(u32, u32, u32)> {
        scan_static_call_sites(src, owner, method)
    }

    #[test]
    fn strings_comments_heredoc_and_html_never_register() {
        let src = "<?php\n$s = 'Db::name(fake)';\n$t = \"Db::name(x)\";\n// Db::name(commented)\n/* Db::name(block) */\n# Db::name(hash)\n$u = <<<TXT\nDb::name(heredoc)\nTXT;\n?>\n<b>Db::name(html)</b>\n<?php\n\\think\\Db::name('real');\n";
        assert_eq!(sites(src, "think\\Db", "name"), vec![(12, 11, 15)]);
    }

    #[test]
    fn use_plain_alias_group_and_fully_qualified_forms() {
        let src = "<?php\nuse think\\Db;\nDb::name('a');\n";
        assert_eq!(sites(src, "think\\Db", "name"), vec![(2, 4, 8)]);
        let src = "<?php\nuse think\\Db as DB;\nDB::name('b');\n";
        assert_eq!(sites(src, "think\\Db", "name"), vec![(2, 4, 8)]);
        let src = "<?php\nuse think\\{Db, Model};\nDb::name('c');\nModel::name('other');\n";
        assert_eq!(sites(src, "think\\Db", "name"), vec![(2, 4, 8)]);
        let src = "<?php\n\\think\\Db::name('d');\nthink\\Db::name('e');\n";
        // The second line has no import and no namespace → `think\Db` resolves
        // relative to the global namespace, which is the same FQN here.
        assert_eq!(
            sites(src, "think\\Db", "name"),
            vec![(1, 11, 15), (2, 10, 14)]
        );
        let src = "<?php\nnamespace app;\nthink\\Db::name('f');\n";
        assert!(
            sites(src, "think\\Db", "name").is_empty(),
            "qualified name under another namespace resolves to app\\think\\Db"
        );
    }

    #[test]
    fn keywords_before_qualified_or_short_class_names_are_not_part_of_the_run() {
        let src = "<?php\nuse think\\Db;\nfunction f() { return \\think\\Db::name('a'); }\nfunction g() { return Db::name('b'); }\nfunction h() { echo \\think\\Db::name('c'); }\n$f = new \\think\\Db();\n";
        assert_eq!(
            sites(src, "think\\Db", "name"),
            vec![(2, 33, 37), (3, 26, 30), (4, 31, 35)]
        );
    }

    #[test]
    fn keyword_named_method_callee_still_matches() {
        let src = "<?php\nuse think\\Db;\nDb::list('a');\nreturn Db::list('b');\n";
        assert_eq!(
            sites(src, "think\\Db", "list"),
            vec![(2, 4, 8), (3, 11, 15)]
        );
    }

    #[test]
    fn keyword_segment_after_backslash_is_still_a_class_name() {
        let src = "<?php\nuse think\\List as L;\n\\think\\List::name('a');\n\\think\\List\\Db::name('b');\n";
        assert_eq!(sites(src, "think\\List", "name"), vec![(2, 13, 17)]);
        assert_eq!(sites(src, "think\\List\\Db", "name"), vec![(3, 16, 20)]);
    }

    #[test]
    fn namespace_relative_operator_resolves_through_own_namespace() {
        let src = "<?php\nnamespace app;\nnamespace\\Db::name('g');\n";
        assert_eq!(sites(src, "app\\Db", "name"), vec![(2, 14, 18)]);
    }

    #[test]
    fn same_namespace_self_reference_resolves() {
        let src = "<?php\nnamespace think;\nDb::name('inside');\n";
        assert_eq!(sites(src, "think\\Db", "name"), vec![(2, 4, 8)]);
        // A different namespace is a different class.
        let src = "<?php\nnamespace app;\nDb::name('elsewhere');\n";
        assert!(sites(src, "think\\Db", "name").is_empty());
    }

    #[test]
    fn non_calls_and_lookalikes_are_excluded() {
        let src = "<?php\nuse think\\Db;\nDb::name;\nDb::QUERY;\nDb::class;\n$dyn::name('x');\n$other->name('y');\nmy_Db::name('z');\nX::name('unrelated');\n";
        assert!(
            sites(src, "think\\Db", "name").is_empty(),
            "bare mention, const access, ::class, dynamic class, member call and other owners are not call sites"
        );
    }

    #[test]
    fn member_expression_before_double_colon_is_not_a_class() {
        let src = "<?php\n$this->foo::bar('x');\n$obj?->foo::bar('y');\nfoo::bar('real');\n";
        assert_eq!(sites(src, "foo", "bar"), vec![(3, 5, 8)]);
        assert!(sites(src, "this", "bar").is_empty());
    }

    #[test]
    fn cursor_guard_rejects_heredoc_html_comments_and_strings() {
        let src = "<?php\n$s = 'Db::name()';\n$u = <<<TXT\nDb::name()\nTXT;\n// Db::name()\n?>\n<b>Db::name()</b>\n<?php\nDb::name();\n";
        let at_name = |needle: &str| -> u32 {
            let base = src.find(needle).unwrap();
            let rel = needle.find("Db::name").unwrap();
            (base + rel + 4) as u32
        };
        assert!(!cursor_on_identifier_token(
            src,
            at_name("Db::name()\nTXT"),
            "name"
        ));
        assert!(!cursor_on_identifier_token(
            src,
            at_name("<b>Db::name"),
            "name"
        ));
        assert!(!cursor_on_identifier_token(
            src,
            at_name("// Db::name"),
            "name"
        ));
        assert!(!cursor_on_identifier_token(
            src,
            at_name("'Db::name()'"),
            "name"
        ));
        let call_off = src.rfind("Db::name();").unwrap() as u32 + 4;
        assert!(cursor_on_identifier_token(src, call_off, "name"));
    }

    #[test]
    fn case_insensitive_on_both_sides() {
        let src = "<?php\nuse think\\Db;\nDB::NAME('upper');\n";
        assert_eq!(sites(src, "Think\\db", "Name"), vec![(2, 4, 8)]);
    }

    #[test]
    fn first_class_callable_syntax_matches() {
        let src = "<?php\nuse think\\Db;\n$f = Db::name(...);\n";
        assert_eq!(sites(src, "think\\Db", "name"), vec![(2, 9, 13)]);
    }

    #[test]
    fn self_static_parent_are_not_resolved() {
        let src = "<?php\nnamespace think;\nclass Db { function f() { self::name('a'); static::name('b'); parent::name('c'); } }\n";
        assert!(
            sites(src, "think\\Db", "name").is_empty(),
            "self/static/parent receivers are out of scope this round"
        );
    }

    #[test]
    fn braced_namespace_scope_is_tracked() {
        let src = "<?php\nnamespace think {\nDb::name('braced');\n}\nDb::name('outside');\n";
        assert_eq!(
            sites(src, "think\\Db", "name"),
            vec![(2, 4, 8)],
            "the global-namespace call after the braced body resolves to \\Db, not think\\Db"
        );
    }

    #[test]
    fn multibyte_before_call_keeps_utf16_columns_correct() {
        // The callee token itself is ASCII, but the file's earlier lines carry
        // wide chars — column math must count UTF-16 code units per line.
        let src = "<?php\n$s = 'π😀——中文';\nDb::name('x');\n";
        assert_eq!(sites(src, "\\Db", "name"), vec![(2, 4, 8)]);
    }

    #[test]
    fn use_statements_never_form_call_shapes() {
        let src = "<?php\nnamespace think;\nuse think\\Db;\nDb::name('x');\n";
        assert_eq!(sites(src, "think\\Db", "name"), vec![(3, 4, 8)]);
    }
}
