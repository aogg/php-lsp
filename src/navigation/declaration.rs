/// `textDocument/declaration` — jump to the abstract or interface declaration of a symbol.
///
/// In PHP the distinction between declaration and definition matters for:
///   - Interface methods (declared but never given a body)
///   - Abstract class methods
///
/// For concrete symbols with no abstract counterpart this falls back to the same
/// result as go-to-definition so the request is never empty-handed.
use std::sync::Arc;

use tower_lsp_server::ls_types::{Location, Position, Uri};

use crate::document::ast::ParsedDoc;
use crate::lang::is_unresolvable_bareword_at;
use crate::text::{strip_variable_sigil, word_at_position};
use crate::types::resolve::{Declaration, resolve_declaration};

/// Find the abstract or interface declaration of `word`.
/// Prefers abstract/interface declarations; falls back to any declaration.
pub fn goto_declaration(
    source: &str,
    all_docs: &[(Uri, Arc<ParsedDoc>)],
    position: Position,
) -> Option<Location> {
    let word = word_at_position(source, position)?;

    // A bare keyword (`abstract`, `final`, `class`, ...) can never be a
    // declaration name. Without this, a same-named method elsewhere in an
    // open doc (semi-reserved words are valid method names) would match via
    // `resolve_declaration`'s bare-name search below. `goto_declaration_from_
    // index` already gates on this; this in-memory pass ran first and
    // unguarded, so it could return the wrong location before that check
    // ever ran.
    if is_unresolvable_bareword_at(source, position, &word) {
        return None;
    }

    for (uri, doc) in all_docs {
        let sv = doc.view();
        if let Some(decl) = resolve_declaration(&doc.program().stmts, &word, &is_any_declaration) {
            return Some(Location {
                uri: uri.clone(),
                range: sv.name_range_in_span(decl.name(), decl.span()),
            });
        }
    }

    None
}

/// Pass 2: any declaration. Constructor-promoted parameters are not surfaced as
/// declarations here (the original `find_any_declaration` never matched them).
fn is_any_declaration(decl: &Declaration<'_>) -> bool {
    !matches!(decl, Declaration::PromotedParam { .. })
}

/// Pass-2 body scoped to a single file: any declaration named `word`
/// (`bare` for properties, which are indexed without their `$` sigil).
/// Shared by the mention-index-narrowed fast path and the exhaustive
/// fallback scan below, so both paths apply identical matching rules.
pub(crate) fn any_declaration_in_doc(
    uri: &tower_lsp_server::ls_types::Uri,
    doc: &ParsedDoc,
    word: &str,
    bare: &str,
) -> Option<Location> {
    let sv = doc.view();
    any_declaration_in_stmts(uri, sv, &doc.program().stmts, word, bare)
}

/// Find abstract or interface declaration using the aggregated workspace
/// metadata plus salsa-backed parsed docs for unopened files.
pub fn goto_declaration_from_index(
    source: &str,
    wi: &crate::db::workspace_index::WorkspaceIndexData,
    position: tower_lsp_server::ls_types::Position,
    get_doc: &dyn Fn(&Uri) -> Option<Arc<ParsedDoc>>,
    mention_candidates: &dyn Fn(&str) -> Vec<tower_lsp_server::ls_types::Uri>,
) -> Option<Location> {
    use crate::text::word_at_position;
    let word = word_at_position(source, position)?;
    // A bare keyword (`abstract`, `final`, `class`, ...) can never be a
    // declaration name — bail out before either full-workspace scan below.
    // No candidate would ever declare a bare keyword anyway, so without this
    // check every keyword click pays for the exhaustive fallback loop.
    if is_unresolvable_bareword_at(source, position, &word) {
        return None;
    }
    let bare = strip_variable_sigil(&word);
    let candidate_uris = mention_candidates(&word);

    // Second pass: any declaration. mir's mention index gives a candidate
    // file list for the common kinds (function/class/method/constant/
    // enum-case, all keyed by `word`), so the usual case scans one file's
    // classes instead of every class in every workspace file. Properties
    // keyed under `bare`, `@method` doc-methods (not indexed at all), and
    // any candidate miss fall back to the exhaustive scan below, identical
    // to the original behavior.
    let may_declare = |uri: &Uri| {
        wi.path_to_file_idx
            .get(uri.as_str())
            .and_then(|&idx| wi.files.get(idx as usize))
            .is_none_or(|(_, index)| index.may_declare(&word, bare))
    };
    for uri in candidate_uris.iter().filter(|uri| may_declare(uri)) {
        if let Some(doc) = get_doc(uri)
            && let Some(loc) = any_declaration_in_doc(uri, &doc, &word, bare)
        {
            return Some(loc);
        }
    }

    for (uri, index) in &wi.files {
        if !index.may_declare(&word, bare) {
            continue;
        }
        let Some(doc) = get_doc(uri) else { continue };
        if let Some(loc) = any_declaration_in_doc(uri, &doc, &word, bare) {
            return Some(loc);
        }
    }
    None
}

fn any_declaration_in_stmts(
    uri: &Uri,
    sv: crate::document::ast::SourceView<'_>,
    stmts: &[php_ast::Stmt<'_, '_>],
    word: &str,
    bare: &str,
) -> Option<Location> {
    for stmt in stmts {
        match &stmt.kind {
            php_ast::StmtKind::Function(f) if f.name == word => {
                return Some(Location {
                    uri: uri.clone(),
                    range: sv.name_range_in_span(f.name.or_error(), stmt.span),
                });
            }
            php_ast::StmtKind::Class(c) => {
                if let Some(name) = c.name
                    && name == word
                {
                    return Some(Location {
                        uri: uri.clone(),
                        range: sv.name_range_in_span(name.or_error(), stmt.span),
                    });
                }
                let scope = ClassLikeScope {
                    uri,
                    sv,
                    stmt_span: stmt.span,
                    owner_name: name_text(c.name),
                    doc_comment: c.doc_comment,
                };
                if let Some(loc) =
                    any_class_like_declaration_in_members(&scope, &c.body.members, word, bare)
                {
                    return Some(loc);
                }
            }
            php_ast::StmtKind::Interface(i) => {
                if i.name == word {
                    return Some(Location {
                        uri: uri.clone(),
                        range: sv.name_range_in_span(i.name.or_error(), stmt.span),
                    });
                }
                let scope = ClassLikeScope {
                    uri,
                    sv,
                    stmt_span: stmt.span,
                    owner_name: Some(i.name.or_error()),
                    doc_comment: i.doc_comment,
                };
                if let Some(loc) =
                    any_class_like_declaration_in_members(&scope, &i.body.members, word, bare)
                {
                    return Some(loc);
                }
            }
            php_ast::StmtKind::Trait(t) => {
                if t.name == word {
                    return Some(Location {
                        uri: uri.clone(),
                        range: sv.name_range_in_span(t.name.or_error(), stmt.span),
                    });
                }
                let scope = ClassLikeScope {
                    uri,
                    sv,
                    stmt_span: stmt.span,
                    owner_name: Some(t.name.or_error()),
                    doc_comment: t.doc_comment,
                };
                if let Some(loc) =
                    any_class_like_declaration_in_members(&scope, &t.body.members, word, bare)
                {
                    return Some(loc);
                }
            }
            php_ast::StmtKind::Enum(e) => {
                if e.name == word {
                    return Some(Location {
                        uri: uri.clone(),
                        range: sv.name_range_in_span(e.name.or_error(), stmt.span),
                    });
                }
                for member in e.body.members.iter() {
                    match &member.kind {
                        php_ast::EnumMemberKind::Method(m) if m.name == word => {
                            return Some(Location {
                                uri: uri.clone(),
                                range: sv.name_range_in_span(m.name.or_error(), member.span),
                            });
                        }
                        php_ast::EnumMemberKind::Case(c) if c.name == word => {
                            return Some(Location {
                                uri: uri.clone(),
                                range: sv.name_range_in_span(e.name.or_error(), stmt.span),
                            });
                        }
                        php_ast::EnumMemberKind::ClassConst(cc) if cc.name == word => {
                            return Some(Location {
                                uri: uri.clone(),
                                range: sv.name_range_in_span(e.name.or_error(), stmt.span),
                            });
                        }
                        _ => {}
                    }
                }
                if let Some(doc_comment) = e.doc_comment
                    && let Some(range) = doc_method_tag_range(sv, doc_comment, word, None)
                {
                    return Some(Location {
                        uri: uri.clone(),
                        range,
                    });
                }
            }
            php_ast::StmtKind::Namespace(ns) => {
                if let php_ast::NamespaceBody::Braced(inner) = &ns.body
                    && let Some(loc) = any_declaration_in_stmts(uri, sv, &inner.stmts, word, bare)
                {
                    return Some(loc);
                }
            }
            _ => {}
        }
    }
    None
}

fn any_class_like_declaration_in_members(
    scope: &ClassLikeScope<'_>,
    members: &[php_ast::ClassMember<'_, '_>],
    word: &str,
    bare: &str,
) -> Option<Location> {
    for member in members {
        match &member.kind {
            php_ast::ClassMemberKind::Method(m) if m.name == word => {
                return Some(Location {
                    uri: scope.uri.clone(),
                    range: scope.sv.name_range_in_span(m.name.or_error(), member.span),
                });
            }
            php_ast::ClassMemberKind::Property(p) if p.name == bare => {
                return Some(Location {
                    uri: scope.uri.clone(),
                    range: scope.sv.name_range_in_span(p.name.or_error(), member.span),
                });
            }
            php_ast::ClassMemberKind::ClassConst(cc) if cc.name == word => {
                return Some(Location {
                    uri: scope.uri.clone(),
                    range: scope
                        .owner_name
                        .map(|name| scope.sv.name_range_in_span(name, scope.stmt_span))
                        .unwrap_or_else(|| scope.sv.range_of(scope.stmt_span)),
                });
            }
            _ => {}
        }
    }

    if let Some(doc_comment) = scope.doc_comment
        && let Some(range) = doc_method_tag_range(scope.sv, doc_comment, word, None)
    {
        return Some(Location {
            uri: scope.uri.clone(),
            range,
        });
    }

    None
}

fn name_text(name: Option<php_ast::Ident<'_>>) -> Option<&str> {
    name.map(|n| n.or_error())
}

struct ClassLikeScope<'a> {
    uri: &'a Uri,
    sv: crate::document::ast::SourceView<'a>,
    stmt_span: php_ast::Span,
    owner_name: Option<&'a str>,
    doc_comment: Option<php_ast::Comment<'a>>,
}

/// The precise UTF-16 `Range` of the method-name token on the `@method` tag
/// naming `method_name` inside `doc_comment`, or `None` when the docblock has
/// no matching tag.
///
/// Only docblock tag lines count: the line (after an optional leading
/// whitespace) must start with `*` (or be the `/**` opener of a single-line
/// docblock), followed by the `@method` tag at the start of the line content.
/// A description line mentioning `@method` or a `//` comment is never
/// considered. The signature is parsed as `@method [static] [Type]
/// name(...)`: the identifier immediately before the parameter list's `(` is
/// the method name, so `$name` parameters and `rename(...)` substrings never
/// match `name`. Matching is ASCII-case-insensitive, but the returned Range is
/// computed from the original source offsets through `SourceView::range_of`
/// (never from a lowercased copy), so UTF-16 columns stay correct for
/// multibyte text and CRLF files.
///
/// `cursor`, when supplied, restricts the result to the matching tag token
/// that actually contains the cursor byte offset (so a cursor on a different
/// line/token never falls back to the first same-named tag). With `None`, the
/// first matching tag is returned.
pub(crate) fn doc_method_tag_range(
    view: crate::document::ast::SourceView<'_>,
    doc_comment: php_ast::Comment<'_>,
    method_name: &str,
    cursor: Option<u32>,
) -> Option<tower_lsp_server::ls_types::Range> {
    let text = doc_comment.text;
    let base = doc_comment.span.start as usize;
    let mut line_start = 0usize;
    while line_start <= text.len() {
        let line_end = text[line_start..]
            .find('\n')
            .map(|i| line_start + i)
            .unwrap_or(text.len());
        let raw_line = &text[line_start..line_end];
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);

        let trimmed = line.trim_start();
        let leading = line.len() - trimmed.len();
        let (content_start, rest) = if let Some(rest) = trimmed.strip_prefix("/**") {
            (leading + 3, rest)
        } else if let Some(rest) = trimmed.strip_prefix('*') {
            (leading + 1, rest)
        } else {
            if line_end == text.len() {
                break;
            }
            line_start = line_end + 1;
            continue;
        };
        // A docblock closes at the first `*/`; anything after it is not part
        // of this comment's tag line (single-line `/** @method ... */`).
        let content_end = rest.find("*/").unwrap_or(rest.len());
        let content = &rest[..content_end];
        let content_trim = content.trim_start();
        let tag_rel = content.len() - content_trim.len();
        let tag_abs = content_start + tag_rel;
        let is_method_tag = content_trim
            .get(..7)
            .is_some_and(|tag| tag.eq_ignore_ascii_case("@method"))
            && content_trim[7..]
                .chars()
                .next()
                .is_none_or(char::is_whitespace);
        if is_method_tag {
            let after_tag = &content_trim[7..];
            let body = after_tag.trim_start();
            let body_ws = after_tag.len() - body.len();
            // The first `(` in the signature is not always the parameter
            // list: a callable/Closure return type carries its own parenthesized
            // parameter list (`@method callable(int): void name()`). Skip such
            // type parentheses (the matching `)` is followed by a type operator
            // `:`, `|` or `&`) and use the identifier before the real parameter
            // list.
            let mut search_from = 0usize;
            while let Some(rel_open) = body[search_from..].find('(') {
                let open = search_from + rel_open;
                let prefix = body[..open].trim_end();
                let bytes = prefix.as_bytes();
                let mut ident_start = prefix.len();
                while ident_start > 0 {
                    let Some(ch) = prefix[..ident_start].chars().next_back() else {
                        break;
                    };
                    if ch.is_alphanumeric() || ch == '_' || (ch as u32) >= 0x80 {
                        ident_start -= ch.len_utf8();
                    } else {
                        break;
                    }
                }
                let ident_end = prefix.len();
                let preceded_by_dollar = ident_start > 0 && bytes[ident_start - 1] == b'$';
                let preceded_by_space = ident_start == 0
                    || prefix[..ident_start]
                        .chars()
                        .next_back()
                        .is_some_and(char::is_whitespace);
                let valid_ident =
                    ident_start < ident_end && !preceded_by_dollar && preceded_by_space;

                // Balance parentheses to find the matching close of this open.
                let close = {
                    let mut depth = 0usize;
                    let mut found = None;
                    for (i, b) in body.as_bytes()[open..].iter().enumerate() {
                        match b {
                            b'(' => depth += 1,
                            b')' => {
                                depth = depth.saturating_sub(1);
                                if depth == 0 {
                                    found = Some(open + i);
                                    break;
                                }
                            }
                            _ => {}
                        }
                    }
                    found
                };
                let paren_is_type = close.is_some_and(|close| {
                    body.get(close + 1..)
                        .map(|rest| rest.trim_start())
                        .is_some_and(|rest| {
                            rest.starts_with(':') || rest.starts_with('|') || rest.starts_with('&')
                        })
                });
                if paren_is_type {
                    if let Some(close) = close {
                        search_from = close + 1;
                        continue;
                    }
                }
                if valid_ident {
                    let ident = &prefix[ident_start..ident_end];
                    if ident.eq_ignore_ascii_case(method_name) {
                        let body_abs = tag_abs + 7 + body_ws;
                        let abs_start = (base + line_start + body_abs + ident_start) as u32;
                        let abs_end = (base + line_start + body_abs + ident_end) as u32;
                        let span = php_ast::Span::new(abs_start, abs_end);
                        let hit = match cursor {
                            Some(offset) => span.start <= offset && offset <= span.end,
                            None => true,
                        };
                        if hit {
                            return Some(view.range_of(span));
                        }
                    }
                }
                // This is the signature's parameter list (or not a signature
                // at all): no later `(` can be the method-name token.
                break;
            }
        }

        if line_end == text.len() {
            break;
        }
        line_start = line_end + 1;
    }
    None
}
