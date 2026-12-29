//! Framework-agnostic relation-string go-to-definition.
//!
//! Cursor inside a string-literal argument of a *receiver call* named after an
//! ORM relation word — `$product->with('user')`, `Product::with('order')`,
//! `self::with('profile')` — jumps to the same-named *method* on the
//! receiver's class. The motivating shape is the ThinkPHP 5 / FastAdmin model
//! style (`$product->with('user')` → `Product::user()`, the method that
//! declares `hasOne` / `belongsTo` / `hasMany`), but nothing here is
//! Laravel- or ThinkPHP-specific: the string names a real PHP method and the
//! jump is plain symbol resolution.
//!
//! The channel is deliberately conservative (no-jump-over-guessing, the same
//! spirit as the goto-definition handler's foreign-receiver guard):
//! - the call name must be one of [`RELATION_CALL_NAMES`] — the ORM relation
//!   vocabulary, one list, matched case-insensitively the way PHP matches
//!   method names. An arbitrary string argument (`->query('user')`,
//!   `->where('user', 1)`) never triggers a jump, so query-builder words that
//!   take non-member strings stay out of the picture entirely;
//! - the string must name a method that actually exists on the receiver's
//!   class — mir's declaration lookup walks the inheritance chain, trait
//!   precedence and `@mixin` mixins, so an unknown name resolves to nothing
//!   and nothing is returned;
//! - the receiver type must resolve — a mir-recorded type (variable,
//!   chained-call return, `(new Foo)`), a written class name resolved through
//!   the cursor file's imports/namespace, or `self`/`static` in scope.
//!   Anything else returns `None`.
//!
//! Multi-string arguments (`with('user', 'profile')`) and array elements
//! (`with(['user', 'profile'])`) are collected as candidates too: every
//! candidate that resolves to a declaration contributes a location. Array
//! *keys* (`with(['user' => ...])`) name query options, not relations, and
//! are skipped.
//!
//! Unlike the Laravel string-key channel (`crate::laravel::resolve_string_key`)
//! this module never checks a framework-detection flag: the trigger is purely
//! syntactic (a receiver call whose name is in the relation vocabulary) plus
//! the same-named-method existence gate, so it works identically in any
//! workspace.

// Reached only through the server, which is not built for wasm.
#![cfg_attr(target_family = "wasm", allow(dead_code))]

use std::ops::ControlFlow;
use std::sync::Arc;

use mir_analyzer::Name;
use php_ast::visitor::{Visitor, walk_expr};
use php_ast::{Arg, Expr, ExprKind};
use tower_lsp_server::ls_types::{Location, Position, Uri};

use crate::document::ast::ParsedDoc;
use crate::document::document_store::{ContentModified, DocumentStore};
use crate::navigation::moniker::resolve_fqn;
use crate::navigation::references::collect_class_imports;
use crate::types::type_map::enclosing_class_fqn_at;
use crate::types::type_query::{class_names, type_at_offset};

/// Method-call names whose string arguments are treated as relation names.
/// The common ORM relation vocabulary shared by Laravel's Eloquent and
/// ThinkPHP's ORM (both spell it the same way); extend here, in one place,
/// when another word earns the jump.
pub(crate) const RELATION_CALL_NAMES: &[&str] = &[
    "with",
    "hasOne",
    "belongsTo",
    "hasMany",
    "hasOneThrough",
    "hasManyThrough",
    "belongsToMany",
    "morphOne",
    "morphMany",
    "morphTo",
    "morphToMany",
    "morphedByMany",
];

/// Where the receiver's class comes from.
#[derive(Debug, PartialEq, Eq)]
enum RelationReceiver {
    /// Instance receiver (`$product->with(...)`, `$a->getB()->with(...)`):
    /// mir recorded the receiver's type at this byte offset — the variable
    /// token itself, or the method identifier of the preceding call in the
    /// chain (mir records a call's return type on its method identifier, the
    /// same channel member completion uses for chain gaps).
    MirOffset(u32),
    /// A written class name (`Product::with(...)`), resolved through the
    /// cursor file's imports/namespace the way PHP resolves it.
    ClassName(String),
    /// `self::` / `static::` — the class the call site sits in.
    Enclosing,
}

/// The relation-string trigger under the cursor: a receiver call named after
/// a relation word with at least one string-literal argument containing the
/// cursor.
struct RelationSite {
    receiver: RelationReceiver,
    /// Decoded contents of the string-literal arguments the cursor sits in
    /// (usually one; several for `with('a', 'b')` / `with(['a', 'b'])`).
    strings: Vec<String>,
}

/// The relation-string target under `position`, when the cursor sits inside a
/// string-literal argument of a relation-word call on a resolvable receiver.
fn relation_site_at(doc: &ParsedDoc, position: Position) -> Option<RelationSite> {
    let cursor_offset = doc.view().byte_of_position(position);
    let mut finder = RelationFinder {
        cursor_offset,
        site: None,
    };
    let _ = finder.visit_program(doc.program());
    finder.site
}

struct RelationFinder {
    cursor_offset: u32,
    site: Option<RelationSite>,
}

/// Which operand of a matched call carries the receiver.
enum ReceiverOperand<'a, 'arena, 'src> {
    /// `$obj->method(...)` / `$obj?->method(...)`
    Object(&'a Expr<'arena, 'src>),
    /// `Class::method(...)`
    Static(&'a Expr<'arena, 'src>),
}

impl RelationFinder {
    /// Checks one call node: relation-word name, cursor inside one of its
    /// string-literal arguments, resolvable receiver. Returns whether the
    /// cursor was consumed (the AST walk can stop there).
    fn inspect(
        &mut self,
        method_expr: &Expr<'_, '_>,
        operand: ReceiverOperand<'_, '_, '_>,
        args: &[Arg<'_, '_>],
    ) -> bool {
        let ExprKind::Identifier(method_name) = &method_expr.kind else {
            return false;
        };
        let call_name = method_name.as_str();
        if !RELATION_CALL_NAMES
            .iter()
            .any(|name| name.eq_ignore_ascii_case(call_name))
        {
            return false;
        }
        // A refused receiver shape (`parent::`, dynamic class expression)
        // never produces a jump — resolve that before touching arguments.
        let receiver = match operand {
            ReceiverOperand::Object(expr) => {
                Some(RelationReceiver::MirOffset(receiver_type_offset(expr)))
            }
            ReceiverOperand::Static(expr) => static_receiver(expr),
        };
        let Some(receiver) = receiver else {
            return false;
        };
        // Collect the string-literal arguments (multi-arg and array-element
        // forms included) and keep only the ones the cursor sits inside — the
        // same closed-token test the Laravel string-key channel applies.
        let mut strings = Vec::new();
        let mut on_cursor = false;
        for (token_span, content) in string_arg_candidates(args) {
            if token_span.start <= self.cursor_offset && self.cursor_offset < token_span.end {
                on_cursor = true;
                strings.push(content);
            }
        }
        if !on_cursor {
            return false;
        }
        self.site = Some(RelationSite { receiver, strings });
        true
    }
}

impl<'arena, 'src> Visitor<'arena, 'src> for RelationFinder {
    type Break = ();

    fn visit_expr(&mut self, expr: &Expr<'arena, 'src>) -> ControlFlow<()> {
        let hit = match &expr.kind {
            ExprKind::MethodCall(call) => {
                self.inspect(call.method, ReceiverOperand::Object(call.object), &call.args)
            }
            ExprKind::NullsafeMethodCall(call) => {
                self.inspect(call.method, ReceiverOperand::Object(call.object), &call.args)
            }
            ExprKind::StaticMethodCall(call) => {
                self.inspect(call.method, ReceiverOperand::Static(call.class), &call.args)
            }
            _ => false,
        };
        if hit {
            // The innermost matching call owns the cursor; strings cannot
            // contain calls, so nothing deeper can match inside it.
            return ControlFlow::Break(());
        }
        walk_expr(self, expr)
    }
}

/// String-literal arguments of a call, in order: every positional plain
/// string, plus every string element of a first-position array literal.
/// Returns the full token span (quotes included — what the cursor test
/// needs) and the decoded content.
fn string_arg_candidates(args: &[Arg<'_, '_>]) -> Vec<(php_ast::Span, String)> {
    let mut out = Vec::new();
    for arg in args {
        if arg.name.is_some() || arg.is_spread() {
            continue;
        }
        if let Some(value) = arg.value() {
            collect_string_literals(value, &mut out);
        }
    }
    out
}

fn collect_string_literals(expr: &Expr<'_, '_>, out: &mut Vec<(php_ast::Span, String)>) {
    match &expr.kind {
        ExprKind::String(content) => {
            out.push((expr.span, content.to_string_lossy().into_owned()));
        }
        ExprKind::Array(elements) => {
            for element in elements.iter() {
                if element.key.is_some() {
                    continue;
                }
                collect_string_literals(element.value(), out);
            }
        }
        ExprKind::Parenthesized(inner) => collect_string_literals(inner, out),
        _ => {}
    }
}

/// The byte offset mir recorded the receiver expression's type at.
///
/// A bare variable carries its type on the variable token (the `$` is inside
/// mir's end-exclusive span). A chained call carries its *return* type on the
/// method identifier — so `$a->getUser()->with('x')` reads `getUser`'s
/// declared return type. `(new Foo)` names its class operand.
fn receiver_type_offset(expr: &Expr<'_, '_>) -> u32 {
    match &expr.kind {
        ExprKind::MethodCall(call) | ExprKind::NullsafeMethodCall(call) => call.method.span.start,
        ExprKind::StaticMethodCall(call) => call.method.span.start,
        ExprKind::FunctionCall(call) => call.name.span.start,
        ExprKind::New(new_expr) => new_expr.class.span.start,
        _ => expr.span.start,
    }
}

/// The receiver of a static relation call: a written class name (kept as
/// written — the caller resolves it through the file's imports), `self` /
/// `static` (the enclosing class), or a variable typed by mir. `None` for
/// shapes this channel refuses to guess on — `parent::` needs the runtime
/// parent chain (mir's recorded `TParent` carries the containing class, not
/// the parent) and dynamic member class names have no single type.
fn static_receiver(class_expr: &Expr<'_, '_>) -> Option<RelationReceiver> {
    match &class_expr.kind {
        ExprKind::Name(name) => {
            let written = name.to_string_repr();
            let lower = written.to_ascii_lowercase();
            if lower == "self" || lower == "static" {
                Some(RelationReceiver::Enclosing)
            } else if lower == "parent" {
                None
            } else {
                Some(RelationReceiver::ClassName(written.into_owned()))
            }
        }
        _ => Some(RelationReceiver::MirOffset(class_expr.span.start)),
    }
}

/// Locations of the same-named method(s) on the receiver's class(es), for the
/// relation-string site under `position` — one per union member and per
/// string candidate, deduplicated. `Ok(None)` when the cursor isn't on a
/// relation string, the receiver type doesn't resolve, or no candidate names
/// a real method: this channel never guesses.
///
/// `Err(ContentModified)` is the usual doc-race signal: the caller falls
/// through to the remaining channels and the next request retries.
pub(crate) fn relation_definition(
    docs: &DocumentStore,
    uri: &Uri,
    doc: &ParsedDoc,
    position: Position,
) -> Result<Option<Vec<Location>>, ContentModified> {
    let Some(site) = relation_site_at(doc, position) else {
        return Ok(None);
    };
    let imports = collect_class_imports(doc);
    let mut fqns: Vec<String> = Vec::new();
    match &site.receiver {
        RelationReceiver::MirOffset(offset) => {
            // The offset lands inside the receiver token, where mir's
            // per-file analysis recorded the resolved type (see the
            // type_query module contract).
            let analysis = docs.cached_analysis(uri);
            let names = analysis
                .as_deref()
                .and_then(|a| type_at_offset(a, *offset))
                .map(class_names)
                .unwrap_or_default();
            for name in names {
                push_unique(&mut fqns, name.trim_start_matches('\\').to_owned());
            }
        }
        RelationReceiver::ClassName(written) => {
            // A fully-qualified written name is used verbatim (PHP does not
            // re-resolve it against imports); a bare name goes through the
            // file's namespace/use imports, the same rule as everywhere else.
            let fqn = if written.contains('\\') {
                written.clone()
            } else {
                resolve_fqn(doc, written, &imports)
            };
            push_unique(&mut fqns, fqn.trim_start_matches('\\').to_owned());
        }
        RelationReceiver::Enclosing => {
            if let Some(fqn) = enclosing_class_fqn_at(doc.source(), doc, position) {
                push_unique(&mut fqns, fqn.trim_start_matches('\\').to_owned());
            }
        }
    }
    if fqns.is_empty() {
        return Ok(None);
    }

    let file: Arc<str> = Arc::from(uri.as_str());
    let locations: Vec<Location> = docs.with_snapshot(
        |session| session.prepare_for_query(Some(&file)),
        |snap| {
            let mut found: Vec<Location> = Vec::new();
            for fqn in &fqns {
                for name in &site.strings {
                    // The existence gate and the inheritance walk in one
                    // query: mir's declaration lookup for a method walks the
                    // receiver's ancestors (and `@mixin`s, with trait
                    // precedence) and returns None when no class in the chain
                    // declares the name — the only signal that produces a
                    // jump.
                    let symbol = Name::method(fqn.as_str(), name);
                    if let Some((decl_file, decl_range)) =
                        snap.declaration_name_range_cached(&symbol)?
                        && let Some(location) = super::mir_definition::to_lsp_location(
                            docs,
                            &symbol,
                            &decl_file,
                            decl_range,
                        )
                        && !found.iter().any(|existing| {
                            existing.uri == location.uri && existing.range == location.range
                        })
                    {
                        found.push(location);
                    }
                }
            }
            Ok(found)
        },
    )?;
    Ok((!locations.is_empty()).then_some(locations))
}

fn push_unique(names: &mut Vec<String>, name: String) {
    if !names.contains(&name) {
        names.push(name);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(src: &str) -> ParsedDoc {
        ParsedDoc::parse(src.to_string())
    }

    fn site(src: &str, needle: &str) -> Option<RelationSite> {
        let doc = parse(src);
        let at = src.find(needle).unwrap() as u32;
        relation_site_at(&doc, doc.view().position_of(at))
    }

    /// `$product->with('user')` — the canonical TP5/Eloquent instance shape.
    #[test]
    fn instance_call_site() {
        let src = "<?php\n$product = new Product();\n$product->with('user')->select();\n";
        let s = site(src, "'user'").expect("relation site under cursor");
        assert_eq!(s.strings, ["user"]);
        assert!(matches!(s.receiver, RelationReceiver::MirOffset(_)));
    }

    /// The list gate: a call name outside [`RELATION_CALL_NAMES`] never
    /// forms a site, even with the exact same string. Query-builder words
    /// take strings that aren't member names.
    #[test]
    fn call_outside_list_is_not_a_site() {
        let src = "<?php\n$product->query('user');\n$where = $product->where('user', 1);\n";
        assert!(site(src, "'user'").is_none(), "query('user') must not trigger");
        assert!(site(src, "'user', 1").is_none(), "where('user', 1) must not trigger");
    }

    /// Static form: the written class name is kept for import resolution.
    #[test]
    fn static_call_site_keeps_written_class_name() {
        let src = "<?php\n$list = Product::with('order')->select();\n";
        let s = site(src, "'order'").expect("relation site under cursor");
        assert_eq!(s.strings, ["order"]);
        assert_eq!(
            s.receiver,
            RelationReceiver::ClassName("Product".to_owned())
        );
    }

    /// `self::` / `static::` resolve against the enclosing class.
    #[test]
    fn self_and_static_name_enclosing_class() {
        let self_src = "<?php\nclass P {\n    public function f() { return self::with('user'); }\n}\n";
        let s = site(self_src, "'user'").expect("relation site under cursor");
        assert!(matches!(s.receiver, RelationReceiver::Enclosing), "self::");

        let static_src = "<?php\nclass P {\n    public function f() { return static::with('user'); }\n}\n";
        let s = site(static_src, "'user'").expect("relation site under cursor");
        assert!(matches!(s.receiver, RelationReceiver::Enclosing), "static::");
    }

    /// `parent::with(...)` is refused — the runtime parent chain isn't
    /// guessable from the call site.
    #[test]
    fn parent_receiver_is_refused() {
        let src = "<?php\nclass C extends P {\n    public function f() { return parent::with('user'); }\n}\n";
        assert!(site(src, "'user'").is_none(), "parent:: must not trigger");
    }

    /// A chained receiver reads the preceding call's identifier — where mir
    /// records the return type — not the whole chain's start.
    #[test]
    fn chained_receiver_offset_is_method_identifier() {
        let src = "<?php\n$profile->getProduct()->with('user')->select();\n";
        let doc = parse(src);
        let at = src.find("'user'").unwrap() as u32;
        let s = relation_site_at(&doc, doc.view().position_of(at)).expect("relation site");
        let RelationReceiver::MirOffset(offset) = s.receiver else {
            panic!("expected a mir-offset receiver");
        };
        let expected = src.find("getProduct").unwrap() as u32;
        assert_eq!(offset, expected);
    }

    /// Multi-string and array-element arguments are candidates; array *keys*
    /// name query options, not relations, and are skipped.
    #[test]
    fn multi_string_and_array_element_candidates() {
        let multi = "<?php\n$product->with('user', 'order')->select();\n";
        assert_eq!(site(multi, "'user'").unwrap().strings, ["user"]);
        assert_eq!(site(multi, "'order'").unwrap().strings, ["order"]);

        let array = "<?php\n$product->with(['user', 'order'])->select();\n";
        assert_eq!(site(array, "'user'").unwrap().strings, ["user"]);
        assert_eq!(site(array, "'order'").unwrap().strings, ["order"]);

        // `['user' => ...]`: the key is a query option, not a relation name.
        let keyed = "<?php\n$product->with(['user' => function ($q) { return $q; }])->select();\n";
        assert!(site(keyed, "'user'").is_none(), "array keys must not trigger");
    }

    /// A string argument is required: a relation-word call whose argument is
    /// not a string (or whose cursor sits outside the strings) forms no site.
    #[test]
    fn non_string_argument_is_not_a_site() {
        let src = "<?php\n$product->with($relations)->select();\n";
        assert!(site(src, "$relations").is_none());
    }
}

