//! Dynamic constructor candidates: `new $var`, `new $$var`, `new ${expr}`.
//!
//! mir has no single type to resolve for a variable class operand, so
//! goto-definition must not guess one answer. This module answers the
//! question "which classes could this variable name?" by collecting every
//! same-file `$var = <class-ish>` assignment candidate — string literals
//! (`'App\Foo'` / `"App\Foo"`), `Foo::class` class-constant tokens — with the
//! enclosing function-like scope preferred over the rest of the file. The
//! caller (the goto-definition handler) turns the candidate names into
//! Locations and returns them all; an empty set means no answer, never a
//! fabricated one.
//!
//! Candidate collection walks the parsed AST, so it inherits the editor's
//! usual invalidation: the doc is re-parsed on every edit and the candidates
//! are recomputed per request over that fresh tree.

// Reached only through the server, which is not built for wasm.
#![cfg_attr(target_family = "wasm", allow(dead_code))]

use std::ops::ControlFlow;

use php_ast::visitor::{Visitor, walk_expr};
use php_ast::{ClassMemberKind, EnumMemberKind, Expr, ExprKind, Stmt, StmtKind};
use tower_lsp_server::ls_types::Position;

use crate::document::ast::ParsedDoc;

/// What the class operand of a `new` expression under the cursor resolves to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DynamicNewTarget {
    /// `new $var` / `new $$var` / `new ${$var}` — the class comes from
    /// `$var = <class-ish>` assignments of that variable name.
    Variable(String),
    /// `new ${'Foo'}` — the class name is the inner string literal itself.
    Literal(String),
}

/// The dynamic-`new` target under `position`, when the cursor sits on the
/// class operand of a `new` expression whose class is a variable. Returns
/// `None` everywhere else (plain `new Foo`, cursor on constructor arguments,
/// a variable unrelated to any `new`) so the caller falls through to the
/// normal resolution chain.
pub(crate) fn dynamic_new_target_at(
    doc: &ParsedDoc,
    position: Position,
) -> Option<DynamicNewTarget> {
    let cursor_offset = doc.view().byte_of_position(position);
    let mut finder = NewFinder {
        cursor_offset,
        target: None,
    };
    let _ = finder.visit_program(doc.program());
    finder.target
}

struct NewFinder {
    cursor_offset: u32,
    target: Option<DynamicNewTarget>,
}

impl<'arena, 'src> Visitor<'arena, 'src> for NewFinder {
    type Break = ();

    fn visit_expr(&mut self, expr: &Expr<'arena, 'src>) -> ControlFlow<()> {
        if let ExprKind::New(n) = &expr.kind {
            let span = n.class.span;
            if span.start <= self.cursor_offset && self.cursor_offset < span.end {
                self.target = classify_class_operand(&n.class.kind);
                return ControlFlow::Break(());
            }
        }
        walk_expr(self, expr)
    }
}

fn classify_class_operand(class: &ExprKind<'_, '_>) -> Option<DynamicNewTarget> {
    match class {
        ExprKind::Variable(v) => Some(DynamicNewTarget::Variable(v.as_str().to_string())),
        ExprKind::VariableVariable(inner) => match &inner.kind {
            // `$$x` / `${$x}` — the inner variable's assignments name the class.
            ExprKind::Variable(v) => Some(DynamicNewTarget::Variable(v.as_str().to_string())),
            // `${'Foo'}` — the name is the literal itself.
            ExprKind::String(s) => non_empty(s.to_string_lossy().trim()).map(DynamicNewTarget::Literal),
            _ => None,
        },
        _ => None,
    }
}

/// Class-name candidates for `var`: assignments collected from the enclosing
/// function-like scope first; widened to the whole file only when that scope
/// has none. Order-preserving, deduplicated case-insensitively (PHP class
/// names are case-insensitive).
pub(crate) fn candidate_class_names(doc: &ParsedDoc, position: Position, var: &str) -> Vec<String> {
    let cursor_offset = doc.view().byte_of_position(position) as usize;
    let stmts = &doc.program().stmts;
    let mut scoped = Vec::new();
    if collect_in_enclosing_scope(stmts, var, cursor_offset, &mut scoped) && !scoped.is_empty() {
        return dedup_names(scoped);
    }
    let mut everywhere = Vec::new();
    let mut collector = AssignCollector {
        var,
        out: &mut everywhere,
    };
    for stmt in stmts.iter() {
        let _ = collector.visit_stmt(stmt);
    }
    dedup_names(everywhere)
}

/// Walks every assignment in the document, collecting class-ish values
/// assigned to `var`.
struct AssignCollector<'a> {
    var: &'a str,
    out: &'a mut Vec<String>,
}

impl<'arena, 'src> Visitor<'arena, 'src> for AssignCollector<'_> {
    type Break = ();

    fn visit_expr(&mut self, expr: &Expr<'arena, 'src>) -> ControlFlow<()> {
        if let ExprKind::Assign(a) = &expr.kind
            && let ExprKind::Variable(v) = &a.target.kind
            && v.as_str() == self.var
            && let Some(name) = class_name_of_value(&a.value.kind)
        {
            self.out.push(name);
        }
        walk_expr(self, expr)
    }
}

/// Collects assignments from the innermost function-like scope containing
/// `cursor`, returning `true` when such a scope was found. At top level the
/// scope is the top-level statement list itself (assignments there are all
/// potentially "before" the `new` — order filtering would over-fit; the
/// candidate set stays honest by listing them all).
fn collect_in_enclosing_scope(
    stmts: &[Stmt<'_, '_>],
    var: &str,
    cursor: usize,
    out: &mut Vec<String>,
) -> bool {
    for stmt in stmts {
        match &stmt.kind {
            StmtKind::Function(f) => {
                if span_contains(stmt.span, cursor) {
                    collect_in_stmts(&f.body.stmts, var, out);
                    return true;
                }
            }
            StmtKind::Class(c) => {
                if span_contains(stmt.span, cursor) {
                    collect_in_class_members(&c.body.members, var, cursor, out);
                    return true;
                }
            }
            StmtKind::Trait(t) => {
                if span_contains(stmt.span, cursor) {
                    collect_in_class_members(&t.body.members, var, cursor, out);
                    return true;
                }
            }
            StmtKind::Interface(i) => {
                if span_contains(stmt.span, cursor) {
                    collect_in_class_members(&i.body.members, var, cursor, out);
                    return true;
                }
            }
            StmtKind::Enum(e) => {
                if span_contains(stmt.span, cursor) {
                    for member in e.body.members.iter() {
                        if let EnumMemberKind::Method(m) = &member.kind
                            && span_contains(member.span, cursor)
                        {
                            if let Some(body) = &m.body {
                                collect_in_stmts(&body.stmts, var, out);
                            }
                            return true;
                        }
                    }
                    return true;
                }
            }
            StmtKind::Namespace(ns) => {
                if let php_ast::NamespaceBody::Braced(inner) = &ns.body
                    && collect_in_enclosing_scope(&inner.stmts, var, cursor, out)
                {
                    return true;
                }
            }
            _ => {}
        }
    }
    // Top-level cursor (no enclosing declaration): the whole top-level list
    // is the scope.
    collect_in_stmts(stmts, var, out);
    true
}

fn collect_in_class_members(
    members: &[php_ast::ClassMember<'_, '_>],
    var: &str,
    cursor: usize,
    out: &mut Vec<String>,
) {
    // The method whose span contains the cursor is the scope; when the cursor
    // sits in the class body outside any method (property initializers, use
    // blocks), every method body is treated as the scope — candidate sets may
    // over-match, they must not under-match.
    let cursor_in_a_method = members.iter().any(|member| span_contains(member.span, cursor));
    for member in members {
        if let ClassMemberKind::Method(m) = &member.kind
            && (span_contains(member.span, cursor) || !cursor_in_a_method)
            && let Some(body) = &m.body
        {
            collect_in_stmts(&body.stmts, var, out);
        }
    }
}

fn collect_in_stmts(stmts: &[Stmt<'_, '_>], var: &str, out: &mut Vec<String>) {
    let mut collector = AssignCollector { var, out };
    for stmt in stmts {
        let _ = collector.visit_stmt(stmt);
    }
}

fn span_contains(span: php_ast::Span, cursor: usize) -> bool {
    (span.start as usize..span.end as usize).contains(&cursor)
}

/// The class-ish value of an assignment's right-hand side: string literals
/// and `Name::class` tokens only — anything else (function calls, method
/// calls, concatenations) yields no candidate rather than a wrong one.
/// `self::class`/`static::class`/`parent::class` are skipped: they don't name
/// a statically jumpable class from the assignment alone.
fn class_name_of_value(value: &ExprKind<'_, '_>) -> Option<String> {
    match value {
        ExprKind::String(s) => non_empty(s.to_string_lossy().trim()),
        ExprKind::ClassConstAccess(acc) => {
            let names_class =
                matches!(&acc.member.kind, ExprKind::Identifier(id) if id.eq_ignore_ascii_case("class"));
            if !names_class {
                return None;
            }
            match &acc.class.kind {
                ExprKind::Name(n) => {
                    let name = n.to_string_repr();
                    let name = name.trim();
                    if name.eq_ignore_ascii_case("self")
                        || name.eq_ignore_ascii_case("static")
                        || name.eq_ignore_ascii_case("parent")
                    {
                        return None;
                    }
                    non_empty(name.trim_start_matches('\\'))
                }
                // `$obj::class`, `self::class` — not statically nameable here.
                _ => None,
            }
        }
        ExprKind::Parenthesized(inner) => class_name_of_value(&inner.kind),
        _ => None,
    }
}

fn non_empty(s: &str) -> Option<String> {
    (!s.is_empty()).then(|| s.to_string())
}

fn dedup_names(names: Vec<String>) -> Vec<String> {
    // Original case is kept — the handler feeds these into `use`-import
    // resolution, whose alias keys preserve the written case. Dedup is
    // case-insensitive because PHP class names are.
    let mut seen: Vec<String> = Vec::with_capacity(names.len());
    let mut out = Vec::new();
    for name in names {
        let lowered = name.to_ascii_lowercase();
        if !seen.contains(&lowered) {
            seen.push(lowered);
            out.push(name);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(src: &str) -> ParsedDoc {
        ParsedDoc::parse(src.to_string())
    }

    /// Byte offset of `needle`'s first character in `src`.
    fn offset_of(src: &str, needle: &str) -> u32 {
        src.find(needle).unwrap() as u32
    }

    /// Resolve a byte offset to a Position: production callers start from a
    /// Position and go to bytes; tests start from bytes, so invert via the
    /// doc's own view.
    fn position_at(doc: &ParsedDoc, byte_offset: u32) -> Position {
        doc.view().position_of(byte_offset)
    }

    #[test]
    fn double_assignment_candidates_in_one_scope() {
        let src = "<?php\nfunction f(bool $flag) {\n    $x = 'App\\\\Service';\n    if ($flag) {\n        $x = \\App\\Worker::class;\n    }\n    return new $x();\n}\n";
        let doc = parse(src);
        let target = dynamic_new_target_at(&doc, position_at(&doc, offset_of(src, "new $x") + 4));
        let DynamicNewTarget::Variable(var) = target.expect("new $x under cursor") else {
            panic!("expected Variable target");
        };
        assert_eq!(var, "x");
        // Dedup keeps first-occurrence order and written case; both forms.
        assert_eq!(
            candidate_class_names(&doc, position_at(&doc, offset_of(src, "new $x") + 4), &var),
            ["App\\Service", "App\\Worker"]
        );
    }

    #[test]
    fn same_scope_wins_over_file_level_assignments() {
        let src = "<?php\nfunction a() {\n    $x = 'App\\\\Here';\n    return new $x();\n}\nfunction b() {\n    $x = 'App\\\\Elsewhere';\n    return new $x();\n}\n";
        let doc = parse(src);
        // Cursor inside a's `new $x`.
        let at = offset_of(src, "return new $x") + "return new ".len() as u32;
        assert_eq!(
            candidate_class_names(&doc, position_at(&doc, at), "x"),
            ["App\\Here"],
            "the other function's assignment must not leak in"
        );
    }

    #[test]
    fn widens_to_the_file_when_the_scope_has_no_assignment() {
        let src = "<?php\nfunction a() {\n    return new $x();\n}\nfunction b() {\n    $x = 'App\\\\Wide';\n}\n";
        let doc = parse(src);
        let at = offset_of(src, "return new $x") + "return new ".len() as u32;
        assert_eq!(candidate_class_names(&doc, position_at(&doc, at), "x"), ["App\\Wide"]);
    }

    #[test]
    fn zero_candidates_yield_nothing() {
        let src = "<?php\nclass C {\n    function f() {\n        $x = $this->resolveClass();\n        return new $x();\n    }\n}\n";
        let doc = parse(src);
        let at = offset_of(src, "return new $x") + "return new ".len() as u32;
        assert!(
            candidate_class_names(&doc, position_at(&doc, at), "x").is_empty(),
            "a non-class RHS must produce no candidate"
        );
    }

    #[test]
    fn class_const_and_variable_variable_forms() {
        // `$$x` — candidates from $x's assignments.
        let src = "<?php\nfunction f() {\n    $x = 'Foo';\n    return new $$x();\n}\n";
        let doc = parse(src);
        let at = offset_of(src, "new $$x") + "new $".len() as u32;
        let target = dynamic_new_target_at(&doc, position_at(&doc, at));
        assert_eq!(target, Some(DynamicNewTarget::Variable("x".to_string())));
        assert_eq!(candidate_class_names(&doc, position_at(&doc, at), "x"), ["Foo"]);

        // `${$x}` — same shape, brace spelling.
        let src2 = "<?php\nfunction f() {\n    $x = Foo::class;\n    return new ${$x}();\n}\n";
        let doc2 = parse(src2);
        let at2 = offset_of(src2, "${$x}") + 1;
        assert_eq!(
            dynamic_new_target_at(&doc2, position_at(&doc2, at2)),
            Some(DynamicNewTarget::Variable("x".to_string()))
        );
        assert_eq!(candidate_class_names(&doc2, position_at(&doc2, at2), "x"), ["Foo"]);
    }

    #[test]
    fn literal_inner_expression_is_the_name_itself() {
        let src = "<?php\nreturn new ${'Foo'}();\n";
        let doc = parse(src);
        let at = offset_of(src, "'Foo'");
        assert_eq!(
            dynamic_new_target_at(&doc, position_at(&doc, at)),
            Some(DynamicNewTarget::Literal("Foo".to_string()))
        );
    }

    #[test]
    fn non_dynamic_news_are_ignored() {
        let src = "<?php\n$x = 'Foo';\n$a = new Foo($x);\n$b = $x;\n";
        let doc = parse(src);
        // Cursor on the constructor argument's $x — inside `new`, but not on
        // the class operand.
        let arg_at = offset_of(src, "new Foo($x)") + "new Foo(".len() as u32;
        assert_eq!(dynamic_new_target_at(&doc, position_at(&doc, arg_at)), None);
        // Cursor on a plain assignment — no `new` at all.
        let plain_at = offset_of(src, "$b = $x") + 7;
        assert_eq!(dynamic_new_target_at(&doc, position_at(&doc, plain_at)), None);
    }

    #[test]
    fn self_static_parent_class_values_are_skipped() {
        let src = "<?php\nclass C {\n    function f() {\n        $x = self::class;\n        $y = static::class;\n        return new $x();\n    }\n}\n";
        let doc = parse(src);
        let at = offset_of(src, "return new $x") + "return new ".len() as u32;
        assert!(candidate_class_names(&doc, position_at(&doc, at), "x").is_empty());
    }
}
