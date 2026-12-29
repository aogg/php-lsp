use std::sync::Arc;

use tower_lsp_server::jsonrpc::Result;
use tower_lsp_server::ls_types::*;

use crate::analysis::document_highlight::document_highlights;
use crate::document::ast::ParsedDoc;
use crate::document::document_store::{ContentModified, SETTLE_POLL, WriteSettle};
use crate::lang::is_unresolvable_bareword_at;
use crate::navigation::definition::find_declaration_range;
use crate::navigation::references::{
    build_mir_symbol, dedup_ref_locations, session_tuple_to_location,
};
use crate::navigation::walk::collect_var_refs_in_scope;
use crate::text::{fqn_short_name, utf16_code_units, utf16_offset_to_byte, word_at_position};
use crate::types::type_map::{enclosing_class_at, enclosing_class_fqn_at};

use super::super::helpers::{promoted_property_at_cursor, range_within};
use super::super::panic_guard::guard_async_result;
use super::super::{Backend, class_before_double_colon, resolve_reference_symbol};

/// Result of resolving a cursor onto a docblock `@method` tag or a
/// `Class::method(...)` static call whose class documents that method:
/// either the host class really declares a same-named method (which always
/// wins over the PHPDoc virtual method, including an inherited/trait/
/// interface declaration) or the `@method` virtual method target. `@mixin`
/// is PHPDoc virtual forwarding, not a real declaration, so it never wins
/// over an `@method` tag of the same name; mixin members keep resolving
/// through the ordinary mir/@mixin member pipeline.
pub(crate) enum DocblockMethodTarget {
    RealMethod {
        location: Location,
        /// Resolved host class FQN + method name of the real method, so a tag
        /// cursor can search the real method's references directly instead of
        /// falling into mir's docblock-comment resolution.
        owner_fqn: String,
        method: String,
    },
    Virtual(crate::navigation::docblock_method_refs::VirtualMethodTarget),
}

impl Backend {
    pub(crate) async fn handle_goto_definition(
        &self,
        params: GotoDefinitionParams,
    ) -> Result<Option<GotoDefinitionResponse>> {
        guard_async_result("goto_definition", async move {
            // Held for the request's lifetime so a concurrent background
            // warm/reanalysis sweep yields at its next chunk boundary
            // instead of racing this interactive read for CPU/rayon workers.
            let _interactive = self.docs.interactive_read_guard();
            let uri = &params.text_document_position_params.text_document.uri;
            let position = params.text_document_position_params.position;
            let source = self.get_open_text(uri).unwrap_or_default();

            let doc = match self.get_doc(uri) {
                Some(d) => d,
                None => return Ok(None),
            };
            // Reused across the fallback branches below so the aggregate is
            // fetched at most once per request.
            let mut wi_cache: Option<Arc<crate::db::workspace_index::WorkspaceIndexData>> = None;

            // Laravel string-key calls (`env('KEY')`, `config('a.b')`, ...) —
            // resolved before falling through to symbol resolution, since a
            // string literal is never a `word_at_position` match.
            // `resolve_string_key` checks `is_laravel` first (one atomic load
            // + bool check) so non-Laravel workspaces never pay for the AST
            // walk inside it.
            let laravel = self.laravel.load();
            let laravel_loc =
                crate::laravel::resolve_string_key(&doc, position, &laravel).or_else(|| {
                    crate::laravel::blade::resolve_definition(uri, &source, position, &laravel)
                });
            drop(laravel);
            if let Some(loc) = laravel_loc {
                return Ok(Some(GotoDefinitionResponse::Scalar(loc)));
            }
            // Framework-agnostic relation-string jump (`$product->with('user')`,
            // `Product::with('order')`): the cursor sits inside a string
            // literal, which no symbol channel below can resolve, so this runs
            // right after the Laravel string-key channel. No framework flag
            // gates it — the trigger is the call name being an ORM relation
            // word *and* the receiver class actually declaring (or inheriting,
            // or `@mixin`-ing) a same-named method; anything else returns None
            // and falls through. See `navigation::relation_string`.
            {
                let docs = Arc::clone(&self.docs);
                let uri_task = uri.clone();
                let doc_task = Arc::clone(&doc);
                let located = self
                    .blocking_gated(super::super::debug_gate::GATE_GOTO_DEFINITION, move || {
                        crate::navigation::relation_string::relation_definition(
                            &docs, &uri_task, &doc_task, position,
                        )
                    })
                    .await;
                if let Some(Ok(Some(mut locations))) = located {
                    return Ok(Some(if locations.len() == 1 {
                        GotoDefinitionResponse::Scalar(locations.remove(0))
                    } else {
                        GotoDefinitionResponse::Array(locations)
                    }));
                }
            }
            // Docblock `@method` virtual-method navigation (tag label or
            // literal `Class::method(...)` call). Runs before mir/local/
            // workspace-index fallbacks so the label resolves to its own exact
            // token and a call resolves to the exact tag token instead of an
            // unrelated same-named property elsewhere in the workspace. Real
            // methods on the host (or its ancestors/traits/interfaces) are
            // checked first and always win; `@mixin` is PHPDoc virtual
            // forwarding and coexists with @method; ordinary methods with no
            // `@method` tag never enter this branch and keep their existing
            // pipeline. This runs before the bareword gate because a
            // semi-reserved method name (`@method ... list()`) is a valid
            // method name even though `is_bare_keyword_at` gates the keyword
            // token itself.
            if let Some(word) = word_at_position(&source, position)
                && let Some(loc) = self
                    .resolve_docblock_method_navigation(uri, Some(&doc), &source, position, &word)
                    .await
            {
                return Ok(Some(GotoDefinitionResponse::Scalar(loc)));
            }
            // Bare keyword tokens (`final`, `readonly`, `public`, `string`, ...)
            // are never a resolvable symbol. Bail out before any of the
            // fallbacks below run — in particular the workspace-index lookup
            // near the end of this function matches declarations by bare
            // name across the whole workspace/vendor tree with no kind
            // filter for non-`$`-prefixed queries, so a keyword like `final`
            // or `void` would otherwise "resolve" to any unrelated
            // class/function/property/constant that happens to share its
            // name. See `is_unresolvable_bareword_at` and its use in
            // `handle_references`.
            if let Some(word) = crate::text::word_at_position(&source, position)
                && is_unresolvable_bareword_at(&source, position, &word)
            {
                return Ok(None);
            }
            // A named argument's label names a parameter of the callee, not a symbol of its own.
            let cursor_offset = doc.view().byte_of_position(position);
            if let Some((callee_offset, label)) =
                crate::navigation::definition::named_arg_at(&doc, cursor_offset)
            {
                let docs = Arc::clone(&self.docs);
                let uri_task = uri.clone();
                let located = self
                    .blocking_gated(super::super::debug_gate::GATE_GOTO_DEFINITION, move || {
                        let callee = crate::navigation::mir_definition::mir_definition(
                            &docs,
                            &uri_task,
                            callee_offset,
                        )
                        .ok()
                        .flatten()?;
                        let decl_doc = docs.get_doc_salsa(&callee.uri)?;
                        let decl_offset = decl_doc.view().byte_of_position(callee.range.start);
                        let range = crate::navigation::definition::param_range_of_declaration(
                            &decl_doc,
                            decl_offset,
                            &label,
                        )?;
                        Some(Location {
                            uri: callee.uri,
                            range,
                        })
                    })
                    .await
                    .flatten();
                return Ok(located.map(GotoDefinitionResponse::Scalar));
            }
            // Dynamic constructors (`new $var`, `new $$var`, `new ${expr}`):
            // mir has no single type to resolve for a variable class operand,
            // so the answer becomes a *set* of same-file assignment candidates
            // instead of one guessed class. Runs before the mir channel,
            // which for a `$var` operand would otherwise fall through to the
            // variable-assignment jump and hide the class candidates
            // entirely.
            if let Some(target) =
                crate::navigation::dynamic_new::dynamic_new_target_at(&doc, position)
            {
                let raw_candidates = match &target {
                    crate::navigation::dynamic_new::DynamicNewTarget::Variable(var) => {
                        crate::navigation::dynamic_new::candidate_class_names(&doc, position, var)
                    }
                    crate::navigation::dynamic_new::DynamicNewTarget::Literal(name) => {
                        vec![name.clone()]
                    }
                };
                if raw_candidates.is_empty() {
                    // Zero candidates — return nothing rather than guessing a
                    // single class: the variable may be assigned from a
                    // function call, a parameter, or another file entirely.
                    return Ok(None);
                }
                let imports = crate::navigation::references::collect_class_imports(&doc);
                let mut locations: Vec<Location> = Vec::new();
                for name in raw_candidates {
                    // A string-literal candidate is a class name as written:
                    // PHP uses a runtime string verbatim, so an FQ candidate
                    // (`'App\Farewell'`) must not be re-resolved against the
                    // file's imports/namespace — that would double the
                    // namespace (`App\App\Farewell`). Only bare candidates
                    // go through the file's namespace/imports.
                    let fqn = if name.contains('\\') {
                        name.clone()
                    } else {
                        crate::navigation::moniker::resolve_fqn(&doc, &name, &imports)
                    };
                    if let Some(loc) = self
                        .class_fqn_goto_location(fqn.trim_start_matches('\\'), &doc, uri)
                        .await
                        && !locations
                            .iter()
                            .any(|existing| existing.uri == loc.uri && existing.range == loc.range)
                    {
                        locations.push(loc);
                    }
                }
                if locations.is_empty() {
                    return Ok(None);
                }
                return Ok(Some(if locations.len() == 1 {
                    GotoDefinitionResponse::Scalar(locations.remove(0))
                } else {
                    GotoDefinitionResponse::Array(locations)
                }));
            }
            if let Some(offset) = crate::text::word_range_at(&source, position)
                .map(|range| doc.view().byte_of_position(range.start))
            {
                let docs = Arc::clone(&self.docs);
                let uri_task = uri.clone();
                let located = self
                    .blocking_gated(super::super::debug_gate::GATE_GOTO_DEFINITION, move || {
                        crate::navigation::mir_definition::mir_definition(&docs, &uri_task, offset)
                    })
                    .await;
                if let Some(Ok(Some(loc))) = located {
                    return Ok(Some(GotoDefinitionResponse::Scalar(loc)));
                }
            }
            let uri_task = uri.clone();
            let source_task = Arc::clone(&source);
            let doc_task = Arc::clone(&doc);
            // mir found no member here, so a same-file name match would pair the
            // call with an unrelated declaration of that name.
            let foreign_receiver = source
                .lines()
                .nth(position.line as usize)
                .is_some_and(|line| {
                    crate::hover::is_arrow_access_on_non_this_receiver(
                        line,
                        position.character as usize,
                    )
                });
            let local_definition = self
                .blocking_gated(super::super::debug_gate::GATE_GOTO_DEFINITION, move || {
                    if foreign_receiver {
                        return None;
                    }
                    crate::navigation::definition::goto_definition(
                        &uri_task,
                        &source_task,
                        &doc_task,
                        &[],
                        position,
                    )
                })
                .await
                .flatten();
            if let Some(loc) = local_definition {
                return Ok(Some(GotoDefinitionResponse::Scalar(loc)));
            }
            let wi = self.workspace_index_cached(&mut wi_cache).await;
            // Unified project-index class-reference resolution: cursor word ->
            // FQN (via trait-use spans / AST class sites / file imports and
            // namespace) -> exact declaration in the workspace index. Covers
            // qualified trait uses and class/interface/trait/enum references
            // without Composer metadata.
            {
                let docs = Arc::clone(&self.docs);
                let wi_task = Arc::clone(&wi);
                let uri_task = uri.clone();
                let doc_task = Arc::clone(&doc);
                let class_loc = self
                    .blocking_gated(super::super::debug_gate::GATE_GOTO_DEFINITION, move || {
                        let fqn = crate::navigation::project_resolve::resolve_class_reference_at(
                            &docs, &wi_task, &uri_task, &doc_task, position,
                        )?;
                        crate::navigation::project_resolve::class_location_by_fqn(&wi_task, &fqn)
                    })
                    .await
                    .flatten();
                if let Some(loc) = class_loc {
                    return Ok(Some(GotoDefinitionResponse::Scalar(loc)));
                }
            }
            if let Some(word) = crate::text::word_at_position(&source, position) {
                if word.contains('\\') {
                    // Qualified names are resolved by FQN through the project
                    // index above (classes) or the exact function FQN table;
                    // never fall back to short-name matching with the full
                    // qualified spelling.
                    let fqn = if word.starts_with('\\') {
                        word.trim_start_matches('\\').to_string()
                    } else {
                        crate::navigation::moniker::resolve_fqn(&doc, &word, &doc.file_imports())
                    };
                    if let Some(loc) =
                        crate::navigation::project_resolve::function_location_by_fqn(&wi, &fqn)
                    {
                        return Ok(Some(GotoDefinitionResponse::Scalar(loc)));
                    }
                } else {
                    let docs = Arc::clone(&self.docs);
                    let wi_task = Arc::clone(&wi);
                    let uri_task = uri.clone();
                    let found = self
                        .blocking_gated(super::super::debug_gate::GATE_GOTO_DEFINITION, move || {
                            let loc = docs.find_declaration(&wi_task, &word, Some(&uri_task))?;
                            let refined = docs
                                .get_doc_salsa(&loc.uri)
                                .and_then(|doc| {
                                    find_declaration_range(&doc, &word).map(|range| Location {
                                        uri: loc.uri.clone(),
                                        range,
                                    })
                                })
                                .unwrap_or(loc);
                            Some(refined)
                        })
                        .await
                        .flatten();
                    if let Some(refined) = found {
                        // A bare-name workspace fallback must not resolve to an
                        // `@method` tag token: those are handled by the explicit
                        // tag/call branch above (which already declined this
                        // position), so landing on one here is an unrelated same-
                        // named PHPDoc tag (e.g. non-call `Db::name` or dynamic
                        // `$this->foo::bar()`).
                        let in_doc = self.docs.get_doc_salsa(&refined.uri).is_some_and(|doc| {
                            crate::navigation::docblock_method_refs::position_is_in_doc_comment(
                                &doc,
                                refined.range.start,
                            )
                        });
                        if !in_doc {
                            return Ok(Some(GotoDefinitionResponse::Scalar(refined)));
                        }
                    }
                }
            }
            // Resolve `use Foo\Bar as Alias` → navigate to Foo\Bar via the
            // project index, and bare imported names in positions the AST walker
            // didn't cover.
            if let Some(word) = word_at_position(&source, position)
                && !word.contains('\\')
                && !word.starts_with('$')
            {
                let imports = crate::navigation::references::collect_class_imports(&doc);
                let resolved = imports.get(word.as_str()).cloned().or_else(|| {
                    let fqn = crate::navigation::moniker::resolve_fqn(&doc, &word, &imports);
                    (wi.class_by_fqn(&fqn).is_some()).then_some(fqn)
                });
                if let Some(fqn) = resolved
                    && let Some(loc) =
                        crate::navigation::project_resolve::class_location_by_fqn(&wi, &fqn)
                {
                    return Ok(Some(GotoDefinitionResponse::Scalar(loc)));
                }
            }

            // `class_alias(original, alias)` edges — the last fallback, below
            // every explicit channel above (mir, same-file match, workspace
            // index, `use` imports): an alias can never shadow a real
            // declaration because it is only consulted after all of them
            // missed. The word (bare short name or qualified path) is
            // resolved the way PHP would — cursor file's `use` imports and
            // namespace — then matched against the lowercased aliased FQNs
            // recorded in any indexed file's `FileIndex`
            // (`crate::index::class_alias_edges`).
            if let Some(word) = word_at_position(&source, position) {
                let imports = crate::navigation::references::collect_class_imports(&doc);
                let resolved = crate::navigation::moniker::resolve_fqn(&doc, &word, &imports);
                let mut candidates = vec![resolved.to_ascii_lowercase()];
                let bare = word.trim_start_matches('\\').to_ascii_lowercase();
                if !candidates.contains(&bare) {
                    candidates.push(bare);
                }
                let wi_task = Arc::clone(&wi);
                let alias_target = self
                    .blocking_gated(super::super::debug_gate::GATE_GOTO_DEFINITION, move || {
                        alias_target_in_workspace(&wi_task, &candidates)
                    })
                    .await;
                if let Some(original) = alias_target.flatten()
                    && let Some(loc) = self
                        .class_fqn_goto_location(original.trim_start_matches('\\'), &doc, uri)
                        .await
                {
                    return Ok(Some(GotoDefinitionResponse::Scalar(loc)));
                }
            }

            Ok(None)
        })
        .await
    }

    pub(crate) async fn handle_references(
        &self,
        params: ReferenceParams,
    ) -> Result<Option<Vec<Location>>> {
        guard_async_result("references", async move {
            // Held for the request's lifetime so a concurrent background
            // warm/reanalysis sweep yields at its next chunk boundary
            // instead of racing this interactive read for CPU/rayon workers.
            let _interactive = self.docs.interactive_read_guard();
            let uri = &params.text_document_position.text_document.uri;
            let position = params.text_document_position.position;
            let source = self.get_open_text(uri).unwrap_or_default();
            let include_declaration = params.context.include_declaration;

            // Laravel string-key definition sites (`.env` entry, config array
            // key, view template start, translation key, route `->name(...)`)
            // aren't `word_at_position` matches, so this must run before that
            // check. `resolve_definition_key` checks `is_laravel` first (one
            // atomic load + bool check) so non-Laravel workspaces never pay
            // for the reverse-lookup scan inside it.
            let laravel = self.laravel.load();
            let laravel_def = crate::laravel::resolve_definition_key(uri, position, &laravel);
            drop(laravel);
            if let Some((names, key, def_location)) = laravel_def {
                let mut locations = if include_declaration {
                    vec![def_location]
                } else {
                    vec![]
                };
                // Every workspace file's cached text gets the substring
                // prefilter below (and a parse on a hit), so this runs on the
                // blocking pool like every other workspace-scanning path in
                // this handler — never sequentially on the tokio worker.
                let docs = Arc::clone(&self.docs);
                let found = tokio::task::spawn_blocking(move || {
                    let mut found = Vec::new();
                    docs.with_all_indexes(|all_indexes| {
                        for (file_uri, _) in all_indexes {
                            // Text prefilter: find_call_sites only matches
                            // string literals whose parsed content equals
                            // `key` exactly, so a raw substring miss
                            // guarantees no match — skips parsing every file
                            // that doesn't mention it at all.
                            if !docs
                                .source_text(file_uri)
                                .is_some_and(|t| t.contains(key.as_str()))
                            {
                                continue;
                            }
                            let Some(doc) = docs.get_doc_salsa(file_uri) else {
                                continue;
                            };
                            for range in crate::laravel::find_call_sites(&doc, names, &key) {
                                found.push(Location {
                                    uri: file_uri.clone(),
                                    range,
                                });
                            }
                        }
                    });
                    found
                })
                .await
                .unwrap_or_default();
                locations.extend(found);
                return Ok(Some(locations));
            }

            let word = match word_at_position(&source, position) {
                Some(w) => w,
                None => return Ok(None),
            };

            let doc_opt = self.get_doc(uri);

            // Docblock `@method` tag cursor: resolve before the bareword gate
            // (a semi-reserved method name like `list` is still a valid
            // `@method` name). A virtual target answers from the static-call
            // scan; a same-named real method on the host forces the ordinary
            // mir reference pipeline to use that real method symbol instead of
            // mirroring the docblock comment into a guessed function/class.
            let mut forced_tag_symbol: Option<mir_analyzer::Name> = None;
            if let Some(doc) = doc_opt.as_ref()
                && let Some(target) = self
                    .resolve_docblock_tag_target(uri, doc, position, &word)
                    .await
            {
                match target {
                    DocblockMethodTarget::Virtual(target) => {
                        return self
                            .virtual_method_reference_locations(uri, &target, include_declaration)
                            .await;
                    }
                    DocblockMethodTarget::RealMethod {
                        owner_fqn, method, ..
                    } => {
                        forced_tag_symbol = Some(mir_analyzer::Name::method(
                            owner_fqn.as_str(),
                            method.as_str(),
                        ));
                    }
                }
            }

            // Bare keyword tokens (`final`, `readonly`, `abstract`, ...) and
            // documentation-only PHPDoc tokens (`@param`'s tag name, a
            // `@template` parameter name, a doc `$var` name, ...) are never
            // a resolvable symbol. Bail out before mir's per-file analysis
            // runs: its declaration span for the entity the keyword modifies
            // (e.g. a class) can otherwise map the offset to that entity's
            // real symbol, triggering a full reference search from a token
            // that was never meant to be searchable.
            if forced_tag_symbol.is_none() && is_unresolvable_bareword_at(&source, position, &word)
            {
                return Ok(None);
            }

            // `parent::` is compile-time resolved: it always names the literal
            // `extends` class. Only that call site needs its own resolution; every
            // other `__construct` cursor goes through mir's symbol resolution below.
            if word == "__construct"
                && class_before_double_colon(&source, position).as_deref() == Some("parent")
                && let Some(doc) = self.get_doc(uri)
            {
                let wi = self.workspace_index_async().await;
                let imports = self.file_imports(uri);
                let class_name =
                    resolve_parent_construct_class(&doc, position, &wi, &self.docs, &imports)
                        .or_else(|| enclosing_class_fqn_at(doc.source(), &doc, position));
                if let Some(class_name) = class_name {
                    // Instantiation sites (`new Short(...)`) always name the
                    // class's short name; mir records them under
                    // `meth:{fqcn}::__construct`.
                    let fqn = if class_name.contains('\\') {
                        class_name.trim_start_matches('\\').to_string()
                    } else {
                        let imports = self.file_imports(uri);
                        crate::navigation::moniker::resolve_fqn(&doc, &class_name, &imports)
                            .trim_start_matches('\\')
                            .to_string()
                    };
                    let sym = mir_analyzer::Name::method(fqn.as_str(), "__construct");
                    let files: Vec<Arc<str>> = self.docs.reference_candidate_files(&sym);
                    let docs = Arc::clone(&self.docs);
                    let locations = tokio::task::spawn_blocking(move || {
                        let (_interactive, cancel_rev) = docs.settled_write_rev_guard();
                        let mut locs: Vec<Location> = docs
                            .indexed_references(&sym, &files, false, Some(cancel_rev))?
                            .into_iter()
                            .filter_map(session_tuple_to_location)
                            .collect();
                        dedup_ref_locations(&mut locs);
                        Ok::<_, ContentModified>(locs)
                    })
                    .await
                    .unwrap_or_else(|_| Ok(Vec::new()))?;
                    return Ok((!locations.is_empty()).then_some(locations));
                }
                // Cannot determine the owning class — return empty rather than
                // falling through to the unscoped method-reference path.
                return Ok(None);
            }

            // Variables: scope-aware search within the enclosing function/method.
            // The general-purpose reference walker only matches identifiers, not
            // `ExprKind::Variable`, so variables would otherwise return nothing.
            // Skip this path for promoted properties — they need the general
            // property-reference search (which also finds `$this->name` accesses).
            // Skip also when var_spans is empty (class/static property declarations,
            // top-level declarations) so the general path can handle them.
            if word.starts_with('$')
                && let Some(doc) = self.get_doc(uri)
            {
                let uri = uri.clone();
                let local_word = word.clone();
                let local_locations = self
                    .blocking_gated(
                        super::super::debug_gate::GATE_REFERENCES_VARIABLE,
                        move || {
                            let is_promoted = promoted_property_at_cursor(
                                doc.source(),
                                &doc.program().stmts,
                                position,
                            )
                            .is_some();
                            if is_promoted {
                                return None;
                            }

                            let bare = local_word.trim_start_matches('$');
                            let byte_off = doc.view().byte_of_position(position) as usize;
                            let mut var_spans = Vec::new();
                            collect_var_refs_in_scope(
                                &doc.program().stmts,
                                bare,
                                byte_off,
                                &mut var_spans,
                            );
                            if var_spans.is_empty() {
                                return None;
                            }

                            let name_with_sigil = format!("${bare}");
                            let name_utf16_len = utf16_code_units(&name_with_sigil);
                            let sv = doc.view();
                            let src = doc.source();
                            let precise_starts: Vec<u32> = var_spans
                                .iter()
                                .map(|(span, _kind)| {
                                    // Param spans include type annotations; narrow to $var_name.
                                    crate::document::ast::str_offset_in_range(
                                        src,
                                        *span,
                                        &name_with_sigil,
                                    )
                                    .unwrap_or(span.start)
                                })
                                .collect();
                            let starts = sv.positions_of_offsets(&precise_starts);
                            let locations: Vec<Location> = starts
                                .into_iter()
                                .map(|start| Location {
                                    uri: uri.clone(),
                                    range: Range {
                                        start,
                                        end: Position {
                                            line: start.line,
                                            character: start.character + name_utf16_len,
                                        },
                                    },
                                })
                                .collect();
                            Some(locations)
                        },
                    )
                    .await
                    .flatten();
                if let Some(locations) = local_locations {
                    return Ok(Some(locations));
                }
            }
            // Fall through to the general reference path for:
            // - promoted properties (need cross-method $this->prop search)
            // - class/static property declarations (var_spans empty)
            // - any other $word the scope walker didn't find

            // Usage-site cursor: mir's per-file analysis already resolved the
            // symbol under the cursor (receiver types, aliases, namespaces) —
            // its `ReferenceKind` maps 1:1 onto the index key. Waits and
            // retries once if mir hasn't resolved it yet (a companion file
            // this reference depends on, e.g. a `use` import's declaring
            // file, can still be settling in the background).
            let usage_symbol = self
                .resolve_usage_symbol_with_retry(uri, doc_opt.as_ref(), &source, position)
                .await;

            // Declaration-site cursor (or no analysis): classify the cursor
            // context and resolve the owner/target FQN.
            let (word, kind, constant_owner) =
                resolve_reference_symbol(doc_opt.as_ref(), &source, position, word);
            let symbol = if let Some(forced) = forced_tag_symbol {
                forced
            } else {
                match usage_symbol {
                    Some(sym) => sym,
                    None => match build_mir_symbol(&word, kind, None, constant_owner.is_some()) {
                        Some(sym) => sym,
                        None => return Ok(None),
                    },
                }
            };

            // Candidate scope: visibility narrowing for private/protected
            // methods, else the whole workspace — mir gates never-committed
            // candidates on a symbol-name text mention internally.
            let mut files: Vec<Arc<str>> = self.docs.reference_candidate_files(&symbol);
            // The requesting file's own text is what the cursor's `use`
            // import (or any other mention) lives in, so it must always be
            // in scope regardless of what the narrowing above computed —
            // a companion file opened just before this request (the common
            // `use`-import shape: declaring file opened right after the
            // importing one) can make the reachability narrowing's mention/
            // posting data for *this* file briefly lag, wrongly dropping it.
            let uri_str: Arc<str> = Arc::from(uri.as_str());
            if !files.iter().any(|f| f.as_ref() == uri_str.as_ref()) {
                files.push(uri_str);
            }
            let wants_use_imports = matches!(
                symbol,
                mir_analyzer::Name::Class(_)
                    | mir_analyzer::Name::Function(_)
                    | mir_analyzer::Name::GlobalConstant(_)
            );

            // Priority streaming: if the client asked for partial results,
            // analyze the subset of candidates that already mention the
            // owner's short name first and stream those ahead of the full
            // (authoritative) query below — those files are the likely hits
            // when the owner name is a common word shared by many unrelated
            // classes, so this is where the user-visible latency lives.
            // Skipped entirely (no extra mir call) when no token is present,
            // and also when the candidate scope is already narrowed (private/
            // protected/static methods): `files` is then already the minimal
            // necessary set, so partitioning it further would just re-scan
            // those same bytes for no streaming benefit.
            if let Some(token) = params.partial_result_params.partial_result_token.clone() {
                let owner_short = match &symbol {
                    mir_analyzer::Name::Method { class, name }
                        if !class.is_empty()
                            && !self.docs.method_scope_is_narrowed(class, name) =>
                    {
                        Some(fqn_short_name(class).to_string())
                    }
                    _ => None,
                };
                if let Some(owner_short) = owner_short {
                    let docs = Arc::clone(&self.docs);
                    let all_files = files.clone();
                    // The owner-mention partition may scan candidate texts
                    // (cold files only — warm ones answer from mir's mention
                    // cache) — do it on the blocking pool, never on the
                    // tokio worker. mir parallelizes internally. Once split,
                    // query the priority subset and the remainder separately
                    // so the authoritative response doesn't pay the priority
                    // files twice.
                    //
                    // Must settle first, same as the `indexed_references`
                    // calls below: mir's mention scan silently drops any file
                    // not yet registered as a salsa source (a background
                    // write still in flight), which would misclassify a
                    // genuine owner mention as absent under load instead of
                    // just seeing it late.
                    let (priority_files, remainder_files) =
                        tokio::task::spawn_blocking(move || {
                            let _interactive = docs.settled_write_rev_guard();
                            let priority_files: Vec<Arc<str>> =
                                docs.files_mentioning_short_name(&all_files, &owner_short);
                            let priority_set: std::collections::HashSet<&str> =
                                priority_files.iter().map(|f| f.as_ref()).collect();
                            let remainder_files: Vec<Arc<str>> = all_files
                                .into_iter()
                                .filter(|f| !priority_set.contains(f.as_ref()))
                                .collect();
                            (priority_files, remainder_files)
                        })
                        .await
                        .unwrap_or_default();

                    if !priority_files.is_empty() {
                        let priority_docs = Arc::clone(&self.docs);
                        let priority_sym = symbol.clone();
                        let mut locations = tokio::task::spawn_blocking(move || {
                            let (_interactive, cancel_rev) =
                                priority_docs.settled_write_rev_guard();
                            let mut locs: Vec<Location> = priority_docs
                                .indexed_references(
                                    &priority_sym,
                                    &priority_files,
                                    include_declaration,
                                    Some(cancel_rev),
                                )?
                                .into_iter()
                                .filter_map(session_tuple_to_location)
                                .collect();
                            dedup_ref_locations(&mut locs);
                            Ok::<_, ContentModified>(locs)
                        })
                        .await
                        .unwrap_or_else(|_| Ok(Vec::new()))?;
                        if !locations.is_empty() {
                            super::super::send_references_partial_result(
                                &self.client,
                                token,
                                locations.clone(),
                            )
                            .await;
                        }
                        if !remainder_files.is_empty() {
                            let remainder_docs = Arc::clone(&self.docs);
                            let remainder_sym = symbol.clone();
                            locations.extend(
                                tokio::task::spawn_blocking(move || {
                                    let (_interactive, cancel_rev) =
                                        remainder_docs.settled_write_rev_guard();
                                    let mut locs: Vec<Location> = remainder_docs
                                        .indexed_references(
                                            &remainder_sym,
                                            &remainder_files,
                                            include_declaration,
                                            Some(cancel_rev),
                                        )?
                                        .into_iter()
                                        .filter_map(session_tuple_to_location)
                                        .collect();
                                    dedup_ref_locations(&mut locs);
                                    Ok::<_, ContentModified>(locs)
                                })
                                .await
                                .unwrap_or_else(|_| Ok(Vec::new()))?,
                            );
                            dedup_ref_locations(&mut locations);
                        }
                        locations.extend(self.extra_reference_locations(&symbol, &files).await?);
                        if let mir_analyzer::Name::Class(fqn) = &symbol {
                            let wi = self.workspace_index_async().await;
                            locations.extend(
                                crate::navigation::project_resolve::trait_use_reference_locations(
                                    &wi, fqn,
                                ),
                            );
                        }
                        dedup_ref_locations(&mut locations);
                        if include_declaration {
                            locations.retain(|loc| location_starts_on_symbol(&self.docs, loc));
                            locations.extend(self.workspace_decl_locations(&symbol, &word).await);
                            dedup_ref_locations(&mut locations);
                        }
                        if self
                            .apply_usage_virtual_method_merge(
                                uri,
                                doc_opt.as_ref(),
                                &source,
                                position,
                                &word,
                                &symbol,
                                &mut locations,
                                include_declaration,
                            )
                            .await?
                        {
                            return Ok((!locations.is_empty()).then_some(locations));
                        }
                        return Ok((!locations.is_empty()).then_some(locations));
                    }
                }
            }

            // Declaration coverage comes from mir's definitions index (the
            // `include_declaration` flag below) — never from the raw cursor
            // span, which on a `use` import line is not a reference at all.
            // Always the full candidate set, run unconditionally: this is the
            // authoritative response, identical whether or not a priority
            // batch was streamed above — `analyze_file`'s LRU makes
            // re-analyzing the priority subset here nearly free.
            let mut locations = self
                .indexed_references_for_symbol(
                    &symbol,
                    &files,
                    include_declaration,
                    wants_use_imports,
                )
                .await?;
            if locations.is_empty() {
                // A candidate admitted by the cold-file text-mention gate but
                // never analyzed before this query (e.g. an edit that just
                // introduced the only cross-file usage) can still be
                // committing its class relationship into mir's index — that
                // commit can itself advance mir's own generation counter
                // mid-query, which is exactly the condition mir's result
                // cache treats as too fresh to cache. Same settle-then-retry
                // shape as `resolve_usage_symbol_with_retry`; a genuinely
                // empty result just repeats (cheap: mir's cache serves the
                // repeat from memo).
                self.settle_write_rev().await;
                locations = self
                    .indexed_references_for_symbol(
                        &symbol,
                        &files,
                        include_declaration,
                        wants_use_imports,
                    )
                    .await?;
            }
            // Usage-site cursor on a `X::member` static call (`Db::name(`):
            // when the literal class side resolves to a class documenting the
            // member as an `@method` virtual method, the scan's workspace-wide
            // static-call sites are authoritative. Shared with the partial-
            // result streaming path so a partialResultToken never skips it.
            if self
                .apply_usage_virtual_method_merge(
                    uri,
                    doc_opt.as_ref(),
                    &source,
                    position,
                    &word,
                    &symbol,
                    &mut locations,
                    include_declaration,
                )
                .await?
            {
                return Ok((!locations.is_empty()).then_some(locations));
            }
            locations.extend(self.extra_reference_locations(&symbol, &files).await?);
            if let mir_analyzer::Name::Class(fqn) = &symbol {
                let wi = self.workspace_index_async().await;
                locations.extend(
                    crate::navigation::project_resolve::trait_use_reference_locations(&wi, fqn),
                );
            }
            dedup_ref_locations(&mut locations);
            if include_declaration {
                locations.retain(|loc| location_starts_on_symbol(&self.docs, loc));
                locations.extend(self.workspace_decl_locations(&symbol, &word).await);
                dedup_ref_locations(&mut locations);
            }

            Ok((!locations.is_empty()).then_some(locations))
        })
        .await
    }

    /// Merge the workspace-wide static-call scan for a virtual method into a
    /// usage-site cursor's reference set. Shared by the authoritative path and
    /// the partial-result streaming path (which returns early, so it must call
    /// this too). Returns `true` when the cursor is a virtual-method call and
    /// `locations` was updated; `false` leaves the ordinary real-method
    /// references untouched. Real methods win: the shared resolver returns
    /// `RealMethod` when the host hierarchy really declares the method.
    #[allow(clippy::too_many_arguments)]
    async fn apply_usage_virtual_method_merge(
        &self,
        request_uri: &Uri,
        doc: Option<&Arc<ParsedDoc>>,
        source: &str,
        position: Position,
        word: &str,
        symbol: &mir_analyzer::Name,
        locations: &mut Vec<Location>,
        include_declaration: bool,
    ) -> Result<bool> {
        if class_before_double_colon(source, position).is_none() {
            return Ok(false);
        }
        let Some(doc) = doc else { return Ok(false) };
        let Some(DocblockMethodTarget::Virtual(target)) = self
            .resolve_docblock_usage_target(doc, source, position, word)
            .await
        else {
            return Ok(false);
        };
        let scan_locations = self
            .virtual_method_call_site_locations(request_uri, &target)
            .await?;
        let name_keyed_only = matches!(
            symbol,
            mir_analyzer::Name::Method { class, .. } if class.is_empty()
        );
        if name_keyed_only {
            locations.clear();
        }
        locations.extend(scan_locations);
        if include_declaration && let Some((decl_uri, decl_range)) = &target.decl {
            // Drop any old zero-width tag-line placeholder on the
            // declaration's line before adding the exact token range; the
            // declaration row must never stay a 20:0..0 anchor.
            locations.retain(|loc| {
                !(loc.uri.as_str() == decl_uri.as_str()
                    && loc.range.start.line == decl_range.start.line
                    && loc.range.start == loc.range.end)
            });
            if !locations
                .iter()
                .any(|loc| loc.uri.as_str() == decl_uri.as_str() && loc.range == *decl_range)
            {
                locations.push(Location {
                    uri: decl_uri.clone(),
                    range: *decl_range,
                });
            }
        }
        dedup_ref_locations(locations);
        Ok(true)
    }

    /// Collect the reference set for a docblock `@method` virtual method: the
    /// exact `@method` method-name token (`include_declaration`, the same flag
    /// semantics as mir's declaration token) plus every `Owner::method(...)`
    /// static call site whose class side resolves to the host class through
    /// each file's own `use` imports and namespace
    /// (`docblock_method_refs::scan_static_call_sites`; dynamic `->method(...)`
    /// calls are out of scope there). Runs on the blocking pool like every
    /// other workspace-walking path; the substring gate keeps files without
    /// `::`/a mention at `contains` cost.
    pub(crate) async fn virtual_method_reference_locations(
        &self,
        request_uri: &Uri,
        target: &crate::navigation::docblock_method_refs::VirtualMethodTarget,
        include_declaration: bool,
    ) -> Result<Option<Vec<Location>>> {
        let mut locations = Vec::new();
        if include_declaration && let Some((decl_uri, decl_range)) = &target.decl {
            locations.push(Location {
                uri: decl_uri.clone(),
                range: *decl_range,
            });
        }
        locations.extend(
            self.virtual_method_call_site_locations(request_uri, target)
                .await?,
        );
        dedup_ref_locations(&mut locations);
        Ok((!locations.is_empty()).then_some(locations))
    }

    /// Just the scanned `Owner::method(...)` static call sites of a virtual
    /// method (no declaration row) — the mergeable part for a usage-site
    /// cursor, where mir may already contribute a declaration row and partial
    /// typed postings.
    async fn virtual_method_call_site_locations(
        &self,
        request_uri: &Uri,
        target: &crate::navigation::docblock_method_refs::VirtualMethodTarget,
    ) -> Result<Vec<Location>> {
        let docs = Arc::clone(&self.docs);
        let request_file: Arc<str> = Arc::from(request_uri.as_str());
        let owners = if target.call_site_owners.is_empty() {
            vec![target.owner_fqn.clone()]
        } else {
            target.call_site_owners.clone()
        };
        let method = target.method.clone();
        let tuples = tokio::task::spawn_blocking(move || {
            let mut files: Vec<Arc<str>> = Vec::new();
            docs.with_all_indexes(|all_indexes| {
                files.extend(all_indexes.iter().map(|(uri, _)| Arc::from(uri.as_str())));
            });
            // The requesting file mirrors its live buffer — keep it in scope
            // even when the workspace index hasn't swept it into its list yet.
            if !files.iter().any(|f| f.as_ref() == request_file.as_ref()) {
                files.push(request_file);
            }
            let mut out: Vec<(Arc<str>, u32, u32, u32)> = Vec::new();
            for file in files {
                let Ok(uri) = file.parse::<Uri>() else {
                    continue;
                };
                let Some(text) = docs.source_text(&uri) else {
                    continue;
                };
                for (line, start, end) in
                    crate::navigation::docblock_method_refs::scan_static_call_sites_for_owners(
                        &text, &owners, &method,
                    )
                {
                    out.push((file.clone(), line, start, end));
                }
            }
            out
        })
        .await
        .unwrap_or_default();
        Ok(tuples
            .into_iter()
            .filter_map(session_tuple_to_location)
            .collect())
    }

    /// Branch A — cursor on a class-docblock `@method` tag's method-name token.
    /// Real methods always win: if the host class (or anything it inherits /
    /// uses / implements / mixes in) really declares a same-named method, the
    /// result is that real declaration instead of the PHPDoc tag.
    pub(crate) async fn resolve_docblock_tag_target(
        &self,
        uri: &Uri,
        doc: &Arc<ParsedDoc>,
        position: Position,
        word: &str,
    ) -> Option<DocblockMethodTarget> {
        let (owner_fqn, tag_range) =
            crate::navigation::docblock_method_refs::docblock_virtual_method_at(
                doc, position, word,
            )?;
        let wi = self.workspace_index_async().await;
        if let Some(location) = self.find_real_method_location(&wi, &owner_fqn, word) {
            return Some(DocblockMethodTarget::RealMethod {
                location,
                owner_fqn,
                method: word.to_string(),
            });
        }
        let call_site_owners = self.docblock_call_site_owners(&wi, &owner_fqn, None);
        Some(DocblockMethodTarget::Virtual(
            crate::navigation::docblock_method_refs::VirtualMethodTarget {
                owner_fqn,
                method: word.to_string(),
                call_site_owners,
                decl: Some((uri.clone(), tag_range)),
            },
        ))
    }

    /// Branch B — a usage-site cursor right of a `::` (`Db::name(`): resolve
    /// the literal `Class::` text the way PHP resolves it in this file
    /// (`\` absolute names, `use` imports/aliases/group imports, same
    /// namespace), verify the host class documents the method as `@method`
    /// in the workspace index, and then apply the real-method priority check.
    /// A real method anywhere in the host's hierarchy wins over the virtual
    /// tag; an ordinary method with no `@method` tag at all never enters this
    /// branch. `self::` / `static::` / `parent::` keep their existing
    /// pipeline.
    pub(crate) async fn resolve_docblock_usage_target(
        &self,
        doc: &Arc<ParsedDoc>,
        source: &str,
        position: Position,
        word: &str,
    ) -> Option<DocblockMethodTarget> {
        let raw = class_before_double_colon(source, position)?;
        if matches!(
            raw.to_ascii_lowercase().as_str(),
            "self" | "static" | "parent"
        ) {
            return None;
        }
        // Only a real call shape (`Class::name(...)`) — not a constant/member
        // access (`echo Db::name;`) — may resolve to the virtual method.
        let word_range = crate::text::word_range_at(source, position)?;
        let view = doc.view();
        let offset = view.byte_of_position(position);
        let call_end = view.byte_of_position(word_range.end) as usize;
        let after_call = source.get(call_end..)?;
        if !after_call
            .trim_start_matches(char::is_whitespace)
            .starts_with('(')
        {
            return None;
        }
        // The cursor must sit on this exact identifier token, not inside a
        // string, comment, heredoc/nowdoc body, inline HTML or variable token.
        if !crate::navigation::docblock_method_refs::cursor_on_identifier_token(
            source, offset, word,
        ) {
            return None;
        }
        let imports = doc.file_imports();
        let owner_fqn = crate::navigation::moniker::resolve_fqn(doc, &raw, &imports)
            .trim_start_matches('\\')
            .to_string();
        let wi = self.workspace_index_async().await;
        let (decl_uri, decl_range, decl_owner_fqn) =
            self.find_doc_method_decl(&wi, &owner_fqn, word)?;
        if let Some(location) = self.find_real_method_location(&wi, &owner_fqn, word) {
            return Some(DocblockMethodTarget::RealMethod {
                location,
                owner_fqn,
                method: word.to_string(),
            });
        }
        let call_site_owners =
            self.docblock_call_site_owners(&wi, &decl_owner_fqn, Some(&owner_fqn));
        Some(DocblockMethodTarget::Virtual(
            crate::navigation::docblock_method_refs::VirtualMethodTarget {
                owner_fqn: decl_owner_fqn,
                method: word.to_string(),
                call_site_owners,
                decl: Some((decl_uri, decl_range)),
            },
        ))
    }

    /// Shared target-resolution entry for both cursor shapes: Branch A
    /// (cursor on an `@method` tag token) first, then Branch B (cursor on a
    /// literal `Class::method(...)` static call). Returns either the real
    /// method declaration that must win, or the `@method` virtual target.
    pub(crate) async fn resolve_docblock_method_target(
        &self,
        uri: &Uri,
        doc: Option<&Arc<ParsedDoc>>,
        source: &str,
        position: Position,
        word: &str,
    ) -> Option<DocblockMethodTarget> {
        let doc = doc?;
        if let Some(target) = self
            .resolve_docblock_tag_target(uri, doc, position, word)
            .await
        {
            return Some(target);
        }
        self.resolve_docblock_usage_target(doc, source, position, word)
            .await
    }

    /// Shared navigation result (goto-definition and goto-declaration): the
    /// precise Location to jump to, whether it is the real method declaration
    /// or the `@method` tag's method-name token.
    pub(crate) async fn resolve_docblock_method_navigation(
        &self,
        uri: &Uri,
        doc: Option<&Arc<ParsedDoc>>,
        source: &str,
        position: Position,
        word: &str,
    ) -> Option<Location> {
        match self
            .resolve_docblock_method_target(uri, doc, source, position, word)
            .await?
        {
            DocblockMethodTarget::RealMethod { location, .. } => Some(location),
            DocblockMethodTarget::Virtual(target) => {
                let (decl_uri, decl_range) = target.decl?;
                Some(Location {
                    uri: decl_uri,
                    range: decl_range,
                })
            }
        }
    }

    /// Resolve a class-like declaration in the workspace index by exact FQN
    /// (case-insensitive). Uses mir's FQN index fast path and falls back to a
    /// linear workspace-index scan when mir hasn't committed the class yet.
    fn lookup_class_in_index<'a>(
        &self,
        wi: &'a crate::db::workspace_index::WorkspaceIndexData,
        fqn: &str,
    ) -> Option<(&'a Uri, &'a crate::index::file_index::ClassDef)> {
        let trimmed = fqn.trim_start_matches('\\');
        if let Some(class_ref) = self.docs.resolve_class_ref_by_fqn(wi, trimmed)
            && let Some(found) = wi.at(class_ref)
        {
            return Some(found);
        }
        for (uri, index) in &wi.files {
            for cls in &index.classes {
                if cls
                    .fqn
                    .trim_start_matches('\\')
                    .eq_ignore_ascii_case(trimmed)
                {
                    return Some((uri, cls));
                }
            }
        }
        None
    }

    /// The real (non-`@method`) method declaration named `method` on
    /// `owner_fqn` or its real PHP hierarchy (`extends` / `use` traits /
    /// `implements` interfaces), if any. `ClassDef::methods` is the index's
    /// real-method list (`@method` entries live separately in `doc_methods`),
    /// so walking it is exactly the "does the host class really have this
    /// method?" check. Trait method aliases (`use T { original as alias; }`)
    /// count as real declarations too and resolve to the trait's original
    /// method. `@mixin` is deliberately NOT walked: its members are PHPDoc
    /// virtual forwarding and must coexist with `@method` tags instead of
    /// shadowing them.
    fn find_real_method_location(
        &self,
        wi: &crate::db::workspace_index::WorkspaceIndexData,
        owner_fqn: &str,
        method: &str,
    ) -> Option<Location> {
        let mut seen = std::collections::HashSet::new();
        self.find_real_method_in_class(wi, owner_fqn, method, &mut seen)
    }

    fn find_real_method_in_class(
        &self,
        wi: &crate::db::workspace_index::WorkspaceIndexData,
        class_fqn: &str,
        method: &str,
        seen: &mut std::collections::HashSet<(String, String)>,
    ) -> Option<Location> {
        let key = (
            class_fqn.trim_start_matches('\\').to_ascii_lowercase(),
            method.to_ascii_lowercase(),
        );
        if !seen.insert(key) {
            return None;
        }
        let (uri, cls) = self.lookup_class_in_index(wi, class_fqn)?;
        if let Some(m) = cls
            .methods
            .iter()
            .find(|m| m.name.eq_ignore_ascii_case(method))
        {
            let end = m.name_char + m.name.encode_utf16().count() as u32;
            return Some(Location {
                uri: uri.clone(),
                range: Range::new(
                    Position::new(m.start_line, m.name_char),
                    Position::new(m.start_line, end),
                ),
            });
        }
        if let Some(alias) = cls
            .trait_method_aliases
            .iter()
            .find(|a| a.alias.eq_ignore_ascii_case(method))
        {
            let trait_fqns: Vec<&str> = match alias.trait_name.as_deref() {
                Some(t) => vec![t],
                None => cls.traits.iter().map(|t| t.as_ref()).collect(),
            };
            for trait_fqn in trait_fqns {
                if let Some(loc) =
                    self.find_real_method_in_class(wi, trait_fqn, &alias.original, seen)
                {
                    return Some(loc);
                }
            }
        }
        // Traits take precedence over an inherited parent method in PHP.
        for trait_fqn in &cls.traits {
            if let Some(loc) = self.find_real_method_in_class(wi, trait_fqn, method, seen) {
                return Some(loc);
            }
        }
        if let Some(parent) = cls.parent.as_deref()
            && let Some(loc) = self.find_real_method_in_class(wi, parent, method, seen)
        {
            return Some(loc);
        }
        for interface in &cls.implements {
            if let Some(loc) = self.find_real_method_in_class(wi, interface, method, seen) {
                return Some(loc);
            }
        }
        None
    }

    /// The workspace class-like whose FQN matches `owner` (case-insensitively)
    /// or whose hierarchy (parent / traits / interfaces, transitively) carries
    /// an `@method` tag naming `method`: its file URI, the exact method-name
    /// token Range, and the FQN of the declaring class-like (which may differ
    /// from `owner` when a trait or parent declares the tag).
    fn find_doc_method_decl(
        &self,
        wi: &crate::db::workspace_index::WorkspaceIndexData,
        owner_fqn: &str,
        method: &str,
    ) -> Option<(Uri, Range, String)> {
        let mut seen = std::collections::HashSet::new();
        self.find_doc_method_decl_in_class(wi, owner_fqn, method, &mut seen)
    }

    fn find_doc_method_decl_in_class(
        &self,
        wi: &crate::db::workspace_index::WorkspaceIndexData,
        class_fqn: &str,
        method: &str,
        seen: &mut std::collections::HashSet<(String, String)>,
    ) -> Option<(Uri, Range, String)> {
        let key = (
            class_fqn.trim_start_matches('\\').to_ascii_lowercase(),
            method.to_ascii_lowercase(),
        );
        if !seen.insert(key) {
            return None;
        }
        let (uri, cls) = self.lookup_class_in_index(wi, class_fqn)?;
        if !cls
            .fqn
            .trim_start_matches('\\')
            .eq_ignore_ascii_case(class_fqn.trim_start_matches('\\'))
        {
            return None;
        }
        let declaring_fqn = cls.fqn.trim_start_matches('\\').to_string();
        // The index's `doc_methods` row is the fast existence gate. It is
        // absent when mir skipped a docblock `@method` because the class also
        // declares a real method of that name (mir keeps the real method and
        // never adds the virtual duplicate); parse the class docblock directly
        // in that case so the real-method-priority check still runs instead
        // of falling through to an unrelated same-named property.
        let in_index = cls
            .doc_methods
            .iter()
            .any(|m| m.name.eq_ignore_ascii_case(method));
        if (in_index
            || self.docs.get_doc_salsa(uri).is_some_and(|doc| {
                crate::text::contains_ascii_case_insensitive(doc.source(), "@method")
            }))
            && let Some(doc) = self.docs.get_doc_salsa(uri)
            && let Some(range) = crate::navigation::docblock_method_refs::class_doc_method_range(
                &doc,
                &declaring_fqn,
                method,
                None,
            )
        {
            return Some((uri.clone(), range, declaring_fqn));
        }
        if let Some(parent) = cls.parent.as_deref()
            && let Some(found) = self.find_doc_method_decl_in_class(wi, parent, method, seen)
        {
            return Some(found);
        }
        for trait_fqn in &cls.traits {
            if let Some(found) = self.find_doc_method_decl_in_class(wi, trait_fqn, method, seen) {
                return Some(found);
            }
        }
        for interface in &cls.implements {
            if let Some(found) = self.find_doc_method_decl_in_class(wi, interface, method, seen) {
                return Some(found);
            }
        }
        None
    }

    /// All class-like FQNs whose static `Name::method(...)` call resolves to
    /// the `@method` tag declared on `decl_owner_fqn`: the declaring owner
    /// itself, every class/trait that extends/implements/uses it (transitively,
    /// so a trait `@method` reaches classes using the trait and their
    /// subclasses), plus `caller_fqn` when given (the call-site owner that led
    /// here, guarding against a not-yet-committed hierarchy edge).
    fn docblock_call_site_owners(
        &self,
        wi: &crate::db::workspace_index::WorkspaceIndexData,
        decl_owner_fqn: &str,
        caller_fqn: Option<&str>,
    ) -> Vec<String> {
        use std::collections::{HashMap, HashSet, VecDeque};
        let normalize = |s: &str| s.trim_start_matches('\\').to_string();
        let mut display: HashMap<String, String> = HashMap::new();
        let mut dependents: HashMap<String, Vec<String>> = HashMap::new();
        for (_, index) in &wi.files {
            for cls in &index.classes {
                let fqn = normalize(&cls.fqn);
                let key = fqn.to_ascii_lowercase();
                display.entry(key.clone()).or_insert_with(|| fqn.clone());
                let mut edges: Vec<&str> = Vec::new();
                if let Some(parent) = cls.parent.as_deref() {
                    edges.push(parent);
                }
                for interface in &cls.implements {
                    edges.push(interface);
                }
                for trait_fqn in &cls.traits {
                    edges.push(trait_fqn);
                }
                for dep in edges {
                    let dep_key = dep.trim_start_matches('\\').to_ascii_lowercase();
                    if dep_key.is_empty() || dep_key == key {
                        continue;
                    }
                    dependents.entry(dep_key).or_default().push(key.clone());
                }
            }
        }
        let mut seen: HashSet<String> = HashSet::new();
        let mut queue: VecDeque<String> = VecDeque::new();
        let decl_key = normalize(decl_owner_fqn).to_ascii_lowercase();
        if !decl_key.is_empty() {
            seen.insert(decl_key.clone());
            queue.push_back(decl_key);
        }
        if let Some(caller) = caller_fqn {
            let key = normalize(caller).to_ascii_lowercase();
            if !key.is_empty() && seen.insert(key.clone()) {
                display
                    .entry(key.clone())
                    .or_insert_with(|| normalize(caller));
                queue.push_back(key);
            }
        }
        while let Some(current) = queue.pop_front() {
            if let Some(children) = dependents.get(&current) {
                for child in children {
                    if seen.insert(child.clone()) {
                        queue.push_back(child.clone());
                    }
                }
            }
        }
        let mut out: Vec<String> = seen
            .into_iter()
            .map(|key| display.get(&key).cloned().unwrap_or(key))
            .collect();
        out.sort();
        out.dedup();
        out
    }

    /// Rename via mir's inverted indexes: resolve the symbol under the cursor
    /// exactly like the references handler, collect its posting-list sites
    /// *plus* the declaration name token (`include_declaration`) and — for
    /// importable symbols — the `use:` import lines, then narrow each span to
    /// the renamed token (qualified names and import items cover the whole
    /// written path).
    ///
    /// Variables never reach this: their rename is scope-bound to one
    /// document and stays on the AST scope walker.
    pub(crate) async fn indexed_rename(
        &self,
        uri: &Uri,
        position: Position,
        new_name: &str,
    ) -> Option<WorkspaceEdit> {
        let (word, locations) = self.indexed_rename_locations(uri, position).await?;
        let mut changes: std::collections::HashMap<Uri, Vec<TextEdit>> =
            std::collections::HashMap::new();
        let mut doc_cache: std::collections::HashMap<
            Uri,
            Option<Arc<crate::document::ast::ParsedDoc>>,
        > = std::collections::HashMap::new();
        for loc in locations {
            let ndoc = doc_cache
                .entry(loc.uri.clone())
                .or_insert_with(|| self.docs.get_doc_salsa(&loc.uri));
            let Some(doc) = ndoc else { continue };
            let Some(range) =
                crate::editing::rename::narrow_range_to_word(doc.source(), loc.range, &word)
            else {
                continue;
            };
            changes.entry(loc.uri).or_default().push(TextEdit {
                range,
                new_text: new_name.to_string(),
            });
        }
        for edits in changes.values_mut() {
            crate::editing::rename::sort_and_dedup_edits(edits);
        }
        Some(WorkspaceEdit {
            changes: Some(changes),
            ..Default::default()
        })
    }

    /// Edits renaming the `old: value` named arguments to `new` in every call
    /// of the callee whose name token sits at `callee` in `uri`.
    pub(crate) async fn named_arg_rename_edits(
        &self,
        uri: &Uri,
        callee: Position,
        old: &str,
        new: &str,
    ) -> std::collections::HashMap<Uri, Vec<TextEdit>> {
        let mut changes: std::collections::HashMap<Uri, Vec<TextEdit>> =
            std::collections::HashMap::new();
        let Some((_, locations)) = self.indexed_rename_locations(uri, callee).await else {
            return changes;
        };
        let mut by_uri: std::collections::HashMap<Uri, Vec<Range>> =
            std::collections::HashMap::new();
        for loc in locations {
            by_uri.entry(loc.uri).or_default().push(loc.range);
        }
        for (loc_uri, callee_ranges) in by_uri {
            let Some(doc) = self.docs.get_doc_salsa(&loc_uri) else {
                continue;
            };
            let edits: Vec<TextEdit> =
                crate::editing::rename::named_arg_ranges(&doc, &callee_ranges, old)
                    .into_iter()
                    .map(|range| TextEdit {
                        range,
                        new_text: new.to_string(),
                    })
                    .collect();
            if !edits.is_empty() {
                changes.insert(loc_uri, edits);
            }
        }
        changes
    }

    /// Edits renaming the `old: value` named arguments of `new Foo(...)` when
    /// `edit` renames a property promoted by `Foo`'s constructor.
    pub(crate) async fn promoted_param_named_arg_edits(
        &self,
        edit: &WorkspaceEdit,
        old: &str,
        new: &str,
    ) -> std::collections::HashMap<Uri, Vec<TextEdit>> {
        for (uri, edits) in edit.changes.iter().flatten() {
            let Some(doc) = self.docs.get_doc_salsa(uri) else {
                continue;
            };
            let ranges: Vec<Range> = edits.iter().map(|e| e.range).collect();
            if let Some(class) = crate::editing::rename::promoted_param_class(&doc, &ranges, old) {
                return self.named_arg_rename_edits(uri, class, old, new).await;
            }
        }
        Default::default()
    }

    /// The symbol under the cursor and every site a rename of it must edit.
    async fn indexed_rename_locations(
        &self,
        uri: &Uri,
        position: Position,
    ) -> Option<(String, Vec<Location>)> {
        let source = self.get_open_text(uri).unwrap_or_default();
        let word = word_at_position(&source, position)?;
        if is_unresolvable_bareword_at(&source, position, &word) {
            return None;
        }
        let doc_opt = self.get_doc(uri);

        // Usage-site cursor: mir's per-file analysis already resolved the
        // symbol (receiver types, aliases, namespaces). Waits and retries
        // once if mir hasn't resolved it yet — see
        // `resolve_usage_symbol_with_retry`.
        let usage_symbol = self
            .resolve_usage_symbol_with_retry(uri, doc_opt.as_ref(), &source, position)
            .await;

        // Declaration-site cursor (or no analysis): classify the cursor
        // context and resolve the owner/target FQN.
        let (word, kind, constant_owner) =
            resolve_reference_symbol(doc_opt.as_ref(), &source, position, word);
        let symbol = match usage_symbol {
            Some(sym) => sym,
            None => build_mir_symbol(&word, kind, None, constant_owner.is_some())?,
        };
        if self.is_builtin_function(&symbol, &word) {
            return None;
        }

        // Candidate scope: same shape as the references handler — visibility
        // narrowing for private/protected methods, else the whole workspace
        // (mir gates never-committed candidates internally).
        let files: Vec<Arc<str>> = self.docs.reference_candidate_files(&symbol);

        // `use` imports are recorded under separate `use:` keys so plain
        // find-references stays blind to them; a rename must edit them too.
        let wants_use_imports = matches!(
            symbol,
            mir_analyzer::Name::Class(_)
                | mir_analyzer::Name::Function(_)
                | mir_analyzer::Name::GlobalConstant(_)
        );
        // Class/function declaration tokens come from the salsa workspace
        // index, which matches names case-sensitively — mir's declaration
        // lookup follows PHP's case-insensitive dispatch and would return a
        // declaration differing only in case. Member declarations stay on
        // mir's hierarchy-aware lookup.
        let mir_include_decl = !matches!(
            symbol,
            mir_analyzer::Name::Class(_) | mir_analyzer::Name::Function(_)
        );
        let docs = Arc::clone(&self.docs);
        let sym = symbol.clone();
        let mut locations = tokio::task::spawn_blocking(move || {
            let (_interactive, cancel_rev) = docs.settled_write_rev_guard();
            let mut locs: Vec<Location> = docs
                .indexed_references(&sym, &files, mir_include_decl, Some(cancel_rev))?
                .into_iter()
                .filter_map(session_tuple_to_location)
                .collect();
            if wants_use_imports {
                // The freshness pass above committed the candidates, so this
                // read-only lookup observes their current `use:` postings.
                locs.extend(
                    docs.indexed_use_imports(&sym, &files)?
                        .into_iter()
                        .filter_map(session_tuple_to_location),
                );
            }
            dedup_ref_locations(&mut locs);
            Ok::<_, ContentModified>(locs)
        })
        .await
        .ok()?
        .ok()?;

        if !mir_include_decl {
            locations.extend(self.workspace_decl_locations(&symbol, &word).await);
            dedup_ref_locations(&mut locations);
        }

        Some((word, locations))
    }

    /// Sites mir's typed postings miss: accesses through an untyped property
    /// whose class php-lsp can infer, `$expr::CONST` on an unresolved receiver,
    /// docblock `@see`/`@uses` links, and function names passed as strings.
    async fn extra_reference_locations(
        &self,
        symbol: &mir_analyzer::Name,
        files: &[Arc<str>],
    ) -> Result<Vec<Location>> {
        let docs = Arc::clone(&self.docs);
        let symbol = symbol.clone();
        let files = files.to_vec();
        tokio::task::spawn_blocking(move || {
            use crate::navigation::reference_extras::{
                ExtraTarget, docblock_and_string_spans, dynamic_class_constant_spans,
                inferred_untyped_property_receiver, may_contain_extra_site,
                may_contain_untyped_property_access,
            };
            use mir_analyzer::Name;

            let (_interactive, cancel_rev) = docs.settled_write_rev_guard();
            let mut locs: Vec<Location> = Vec::new();

            // mir records these under a name-only key and surfaces them only
            // when the typed lookup is empty; an empty owner reads that key.
            let untyped_receiver = match &symbol {
                Name::Method { class, name } if !class.is_empty() && &**name != "__construct" => {
                    Some(Name::method("", name))
                }
                Name::Property { class, name } if !class.is_empty() => {
                    Some(Name::property("", name.trim_start_matches('$')))
                }
                _ => None,
            };
            if let Some(untyped) = untyped_receiver {
                let owner = match &symbol {
                    Name::Method { class, .. } | Name::Property { class, .. } => {
                        class.trim_start_matches('\\').to_string()
                    }
                    _ => String::new(),
                };
                let untyped_name = match &untyped {
                    Name::Method { name, .. } | Name::Property { name, .. } => name.to_string(),
                    _ => String::new(),
                };
                let scope: Vec<Arc<str>> = files
                    .iter()
                    .filter(|f| {
                        f.parse::<Uri>()
                            .ok()
                            .and_then(|uri| docs.source_text(&uri))
                            .is_none_or(|text| {
                                may_contain_untyped_property_access(&text, &untyped_name)
                            })
                    })
                    .cloned()
                    .collect();
                let sites: Vec<Location> = if scope.is_empty() {
                    Vec::new()
                } else {
                    docs.indexed_references(&untyped, &scope, false, Some(cancel_rev))?
                        .into_iter()
                        .filter_map(session_tuple_to_location)
                        .collect()
                };
                // Only sites whose receiver php-lsp can type as the owner (or a subclass).
                for site in sites {
                    let Some(doc) = docs.get_doc_salsa(&site.uri) else {
                        continue;
                    };
                    let offset = doc.view().byte_of_position(site.range.start);
                    let Some(receiver) = inferred_untyped_property_receiver(&doc, offset) else {
                        continue;
                    };
                    let in_hierarchy = receiver.eq_ignore_ascii_case(&owner)
                        || docs.with_session(|s| {
                            s.ancestors_of(&receiver)
                                .iter()
                                .any(|a| a.trim_start_matches('\\').eq_ignore_ascii_case(&owner))
                        });
                    if in_hierarchy {
                        locs.push(site);
                    }
                }
            }

            let target = match &symbol {
                Name::Function(fqn) => ExtraTarget::Function(fqn.trim_start_matches('\\')),
                Name::Method { class, name } if !class.is_empty() => ExtraTarget::Method {
                    class: class.trim_start_matches('\\'),
                    name,
                },
                Name::Property { class, name } if !class.is_empty() => ExtraTarget::Property {
                    class: class.trim_start_matches('\\'),
                    name,
                },
                Name::ClassConstant { class, name } if !class.is_empty() => ExtraTarget::Constant {
                    class: class.trim_start_matches('\\'),
                    name,
                },
                _ => return Ok(locs),
            };
            for file in docs.files_mentioning_short_name(&files, target.needle()) {
                if docs.write_rev() != cancel_rev {
                    return Err(ContentModified);
                }
                let Ok(uri) = file.parse::<Uri>() else {
                    continue;
                };
                if docs
                    .source_text(&uri)
                    .is_some_and(|text| !may_contain_extra_site(&text, target))
                {
                    continue;
                }
                let Some(doc) = docs.get_doc_salsa(&uri) else {
                    continue;
                };
                let mut spans = docblock_and_string_spans(&doc, target);
                if let ExtraTarget::Constant { class, name } = target {
                    // Keep only the accesses mir couldn't attribute to some class.
                    for span in dynamic_class_constant_spans(&doc, name) {
                        let resolved = docs.mir_name_at(&uri, span.start)?;
                        let unknown_or_same = match &resolved {
                            None => true,
                            Some(Name::ClassConstant { class: owner, .. }) => {
                                owner.trim_start_matches('\\').eq_ignore_ascii_case(class)
                            }
                            Some(_) => false,
                        };
                        if unknown_or_same {
                            spans.push(span);
                        }
                    }
                }
                let view = doc.view();
                locs.extend(spans.into_iter().map(|span| Location {
                    uri: uri.clone(),
                    range: view.range_of(span),
                }));
            }
            Ok::<_, ContentModified>(locs)
        })
        .await
        .unwrap_or_else(|_| Ok(Vec::new()))
        .map_err(Into::into)
    }

    /// Run mir's indexed-references query for `symbol` over `files` plus,
    /// when `wants_use_imports`, the separate `use:` postings — the shared
    /// body behind `handle_references`'s authoritative (and, on an empty
    /// first attempt, retried) lookup.
    async fn indexed_references_for_symbol(
        &self,
        symbol: &mir_analyzer::Name,
        files: &[Arc<str>],
        include_declaration: bool,
        wants_use_imports: bool,
    ) -> Result<Vec<Location>> {
        let docs = Arc::clone(&self.docs);
        let symbol = symbol.clone();
        let files = files.to_vec();
        tokio::task::spawn_blocking(move || {
            // Pause the background scan and snapshot a settled revision so
            // only a genuine user edit cancels the search.
            let (_interactive, cancel_rev) = docs.settled_write_rev_guard();
            let mut locs: Vec<Location> = docs
                .indexed_references(&symbol, &files, include_declaration, Some(cancel_rev))?
                .into_iter()
                .filter_map(session_tuple_to_location)
                .collect();
            if wants_use_imports {
                // The freshness pass above commits candidate analyses, so
                // the separate `use:` postings are current before this
                // read-only lookup appends them.
                locs.extend(
                    docs.indexed_use_imports(&symbol, &files)?
                        .into_iter()
                        .filter_map(session_tuple_to_location),
                );
            }
            dedup_ref_locations(&mut locs);
            Ok::<_, ContentModified>(locs)
        })
        .await
        .unwrap_or_else(|_| Ok(Vec::new()))
        .map_err(Into::into)
    }

    /// Mir's targeted per-file resolution of the symbol identity under the
    /// cursor (receiver types, aliases, namespaces). `None` means either no
    /// codebase symbol exists there or mir has not yet analyzed a companion
    /// file this reference depends on.
    /// Whether the symbol at `position` is a PHP built-in function, which
    /// rename must leave alone.
    pub(crate) async fn is_builtin_function_at(&self, uri: &Uri, position: Position) -> bool {
        let source = self.get_open_text(uri).unwrap_or_default();
        let Some(word) = word_at_position(&source, position) else {
            return false;
        };
        let doc = self.get_doc(uri);
        self.resolve_usage_symbol(uri, doc.as_ref(), &source, position)
            .await
            .is_some_and(|symbol| self.is_builtin_function(&symbol, &word))
    }

    /// A built-in function that no workspace file declares (a polyfill does).
    fn is_builtin_function(&self, symbol: &mir_analyzer::Name, word: &str) -> bool {
        let mir_analyzer::Name::Function(fqn) = symbol else {
            return false;
        };
        let name = fqn.trim_start_matches('\\');
        (mir_analyzer::is_builtin_function(name)
            || mir_analyzer::is_builtin_function(&name.to_ascii_lowercase()))
            && self.workspace_decl_locations_once(symbol, word).is_empty()
    }

    async fn resolve_usage_symbol(
        &self,
        uri: &Uri,
        doc_opt: Option<&Arc<crate::document::ast::ParsedDoc>>,
        source: &str,
        position: Position,
    ) -> Option<mir_analyzer::Name> {
        let doc = doc_opt?;
        let offset = crate::text::word_range_at(source, position)
            .map(|range| doc.view().byte_of_position(range.start))?;
        let docs = Arc::clone(&self.docs);
        let uri = uri.clone();
        tokio::task::spawn_blocking(move || docs.mir_name_at(&uri, offset))
            .await
            .ok()?
            .ok()?
    }

    /// [`Self::resolve_usage_symbol`], but when the first attempt comes back
    /// empty, waits for the write revision to quiesce and retries once
    /// before giving up. A companion file a usage-site reference depends on
    /// (e.g. a `use` import's declaring file, opened right before this
    /// request in the same batch) can still be settling in the background
    /// when the first attempt runs — trust mir's own resolution rather than
    /// falling through to the name-only fallback the moment mir is merely
    /// running behind.
    async fn resolve_usage_symbol_with_retry(
        &self,
        uri: &Uri,
        doc_opt: Option<&Arc<crate::document::ast::ParsedDoc>>,
        source: &str,
        position: Position,
    ) -> Option<mir_analyzer::Name> {
        let first = self
            .resolve_usage_symbol(uri, doc_opt, source, position)
            .await;
        if first.is_some() {
            return first;
        }
        // Test-only hold point: lets a test force a companion declaring file
        // to open between this empty attempt and the settle-wait/retry
        // below, proving the retry actually observes it. No-op outside test
        // builds.
        self.blocking_gated(super::super::debug_gate::GATE_USAGE_SYMBOL_RETRY, || ())
            .await;
        self.settle_write_rev().await;
        self.resolve_usage_symbol(uri, doc_opt, source, position)
            .await
    }

    /// Declaration name tokens for a class or function symbol from the salsa
    /// workspace index — matched and ranged by `word`'s own short name (a
    /// no-op shortening when `word` is already bare), never by the resolved
    /// FQN's short name: mir's own resolution follows PHP's case-insensitive
    /// dispatch, so it can differ in case from what the user actually typed.
    /// Prefers declarations whose FQN matches the symbol; falls back to
    /// same-named declarations when none does.
    ///
    /// A companion file opened moments earlier (e.g. the declaring file for
    /// a `use` import, opened right before this request in the same batch)
    /// can race the workspace-index snapshot this reads: [`Self::workspace_decl_locations_once`]
    /// comes back empty on the first try, then non-empty on a fresh re-fetch,
    /// which is only explainable by that snapshot having briefly lagged
    /// behind the file set. An immediate re-read only wins that race by luck
    /// (whatever scheduling happens to land between the two calls), so under
    /// real concurrent load it can still lose — wait for the write revision
    /// to quiesce first, the same freshness condition `settled_write_rev_guard`
    /// enforces for the mir query paths, before retrying.
    async fn workspace_decl_locations(
        &self,
        symbol: &mir_analyzer::Name,
        word: &str,
    ) -> Vec<Location> {
        let first = self.workspace_decl_locations_once(symbol, word);
        if !first.is_empty() {
            return first;
        }
        self.settle_write_rev().await;
        self.workspace_decl_locations_once(symbol, word)
    }

    /// Wait (up to 50ms) for the write revision to stop advancing while the
    /// initial index scan is still running; a no-op once the index is ready.
    async fn settle_write_rev(&self) {
        if self.docs.is_index_ready() {
            return;
        }
        let mut settle = WriteSettle::new(self.docs.write_rev());
        loop {
            tokio::time::sleep(SETTLE_POLL).await;
            if settle.settled(self.docs.write_rev()) {
                break;
            }
        }
    }

    fn workspace_decl_locations_once(
        &self,
        symbol: &mir_analyzer::Name,
        word: &str,
    ) -> Vec<Location> {
        let ws = self.docs.get_workspace_index_salsa();
        // The cursor's own `word` is whatever's under it as literally typed —
        // on a qualified path (e.g. a `use` import's `App\Services\Logger`)
        // that's the whole path, not the declared short name a
        // workspace-index class/function is keyed and ranged by. Shorten
        // `word` itself (a no-op when it's already a bare name) rather than
        // using the resolved FQN's short name: mir's own FQN resolution
        // follows PHP's case-insensitive dispatch and can differ in case
        // from what the user actually typed, which would silently break
        // rename's case-sensitive declaration matching below.
        let short = fqn_short_name(word);
        let name_range = |line: u32, ch: u32| tower_lsp_server::ls_types::Range {
            start: Position {
                line,
                character: ch,
            },
            end: Position {
                line,
                character: ch + utf16_code_units(short),
            },
        };
        let mut exact = Vec::new();
        match symbol {
            mir_analyzer::Name::Class(fqn) => {
                let target = fqn.trim_start_matches('\\');
                if let Some((uri, cls)) = self
                    .docs
                    .class_ref_by_fqn(&ws, target)
                    .and_then(|r| ws.at(r))
                    .filter(|(_, cls)| cls.name.as_ref() == short)
                {
                    exact.push(Location {
                        uri: uri.clone(),
                        range: name_range(cls.start_line, cls.name_char),
                    });
                }
                if exact.is_empty() {
                    for (uri, idx) in &ws.files {
                        for cls in &idx.classes {
                            if cls.name.as_ref() == short
                                && cls
                                    .fqn
                                    .trim_start_matches('\\')
                                    .eq_ignore_ascii_case(target)
                            {
                                exact.push(Location {
                                    uri: uri.clone(),
                                    range: name_range(cls.start_line, cls.name_char),
                                });
                            }
                        }
                    }
                }
            }
            mir_analyzer::Name::Function(fqn) => {
                let target = fqn.trim_start_matches('\\');
                if let Some((uri, function)) = self
                    .docs
                    .function_ref_by_fqn(&ws, target)
                    .and_then(|r| ws.function_at(r))
                    .filter(|(_, function)| function.name.as_ref() == short)
                {
                    exact.push(Location {
                        uri: uri.clone(),
                        range: name_range(function.start_line, function.name_char),
                    });
                }
                if exact.is_empty() {
                    for (uri, idx) in &ws.files {
                        for function in &idx.functions {
                            if function.name.as_ref() == short
                                && function
                                    .fqn
                                    .trim_start_matches('\\')
                                    .eq_ignore_ascii_case(target)
                            {
                                exact.push(Location {
                                    uri: uri.clone(),
                                    range: name_range(function.start_line, function.name_char),
                                });
                            }
                        }
                    }
                }
            }
            _ => {}
        }
        exact
    }

    /// Resolve an already-qualified class FQN to its declaration location:
    /// workspace index (O(1) FQN lookup) → same-file AST match.
    /// Shared by the dynamic-`new` candidate list and the `class_alias`
    /// fallback.
    async fn class_fqn_goto_location(
        &self,
        fqn: &str,
        doc: &crate::document::ast::ParsedDoc,
        uri: &Uri,
    ) -> Option<Location> {
        let short = fqn_short_name(fqn);
        let ws = self.docs.get_workspace_index_salsa();
        if let Some(loc) = crate::navigation::project_resolve::class_location_by_fqn(&ws, fqn) {
            return Some(loc);
        }
        if let Some(range) = crate::navigation::definition::find_declaration_range(doc, short) {
            return Some(Location {
                uri: uri.clone(),
                range,
            });
        }
        None
    }

    pub(crate) async fn handle_linked_editing_range(
        &self,
        params: LinkedEditingRangeParams,
    ) -> Result<Option<LinkedEditingRanges>> {
        let uri = &params.text_document_position_params.text_document.uri;
        let position = params.text_document_position_params.position;
        let source = self.get_open_text(uri).unwrap_or_default();
        let doc = match self.get_doc(uri) {
            Some(d) => d,
            None => return Ok(None),
        };
        // The highlight/class-scoping walks below are CPU-bound over the
        // whole document; keep them off the async runtime worker (the
        // same work `document_highlight` already runs via spawn_blocking).
        Ok(self
            .blocking_gated(
                super::super::debug_gate::GATE_LINKED_EDITING_RANGE,
                move || {
                    let word = crate::text::word_at_position(&source, position)?;
                    let is_variable = word.starts_with('$');
                    let cursor_word_range = crate::text::word_range_at(&source, position)?;

                    let highlights = document_highlights(&source, &doc, position);
                    if highlights.is_empty() {
                        return None;
                    }

                    if !highlights.iter().any(|h| h.range == cursor_word_range) {
                        return None;
                    }

                    let scope_to_class = !is_variable
                        && crate::types::type_map::enclosing_class_at(&source, &doc, position)
                            .as_deref()
                            != Some(word.as_str());
                    let other_class_ranges: Vec<Range> = if scope_to_class {
                        let cursor_class =
                            crate::types::type_map::enclosing_class_range_at(&doc, position);
                        crate::types::type_map::collect_all_class_ranges(&doc)
                            .into_iter()
                            .filter(|r| Some(*r) != cursor_class)
                            .collect()
                    } else {
                        Vec::new()
                    };
                    let ranges: Vec<Range> = highlights
                        .into_iter()
                        .map(|h| h.range)
                        .filter(|r| !other_class_ranges.iter().any(|ocr| range_within(*r, *ocr)))
                        .collect();
                    if ranges.is_empty() {
                        return None;
                    }

                    let word_pattern = if is_variable {
                        "\\$[a-zA-Z_\\u00A0-\\uFFFF][a-zA-Z0-9_\\u00A0-\\uFFFF]*".to_string()
                    } else {
                        "[a-zA-Z_\\u00A0-\\uFFFF][a-zA-Z0-9_\\u00A0-\\uFFFF]*".to_string()
                    };
                    Some(LinkedEditingRanges {
                        ranges,
                        word_pattern: Some(word_pattern),
                    })
                },
            )
            .await
            .unwrap_or_default())
    }
}

fn location_starts_on_symbol(
    docs: &crate::document::document_store::DocumentStore,
    loc: &Location,
) -> bool {
    let Some(source) = docs.source_text(&loc.uri) else {
        return true;
    };
    let Some(raw_line) = source.split('\n').nth(loc.range.start.line as usize) else {
        return true;
    };
    let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
    let start = utf16_offset_to_byte(line, loc.range.start.character as usize);
    let Some(text) = line.get(start..) else {
        return true;
    };
    text.chars().next().is_some_and(|c| {
        c.is_alphabetic() || c == '_' || c.is_ascii_digit() || c == '\\' || c == '$' || c == '&'
    })
}

/// First alias edge in the workspace snapshot whose lowercased aliased FQN
/// matches one of `candidates`, returning the original class FQN (case as
/// written in the `class_alias` call). Pure so the unit tests below can pin
/// the edge/declaration coexistence contract on a synthetic snapshot.
fn alias_target_in_workspace(
    wi: &crate::db::workspace_index::WorkspaceIndexData,
    candidates: &[String],
) -> Option<String> {
    wi.files.iter().find_map(|(_, index)| {
        index
            .class_alias_aliases
            .iter()
            .find(|edge| candidates.iter().any(|c| c.as_str() == edge.alias.as_ref()))
            .map(|edge| edge.original.to_string())
    })
}

/// Resolve a `parent::__construct()` call site to the FQN of the class named
/// in the enclosing class's `extends` clause. Looks up the `extends` name
/// (same-file, as written in source) and resolves it the same way PHP
/// itself would: `use`-import match, else the declaring file's own
/// namespace — never a same-short-name guess across the workspace. A bare
/// `extends Base` has exactly one meaning (PHP has no "which same-named
/// `Base` did you mean" concept); disambiguating via a workspace-wide
/// short-name candidate list was solving the wrong problem; this resolves
/// it the way the language actually does. Confirmed against an indexed
/// class via `DocumentStore::class_ref_by_fqn` (O(1) FQCN lookup, not a
/// short-name scan) — an external/vendor parent with no workspace
/// `FileIndex` entry returns `None` so the caller falls back to the
/// enclosing-class heuristic, same as when nothing resolves at all.
fn resolve_parent_construct_class(
    doc: &crate::document::ast::ParsedDoc,
    position: Position,
    wi: &crate::db::workspace_index::WorkspaceIndexData,
    docs: &crate::document::document_store::DocumentStore,
    file_imports: &std::collections::HashMap<String, String>,
) -> Option<String> {
    let child_short = enclosing_class_at(doc.source(), doc, position)?;
    let raw_parent = crate::types::type_map::parent_class_name(doc, &child_short)?;
    let resolved = crate::navigation::moniker::resolve_fqn(doc, &raw_parent, file_imports);
    let resolved = resolved.trim_start_matches('\\').to_string();
    docs.class_ref_by_fqn(wi, &resolved)?;
    Some(resolved)
}

#[cfg(test)]
mod alias_edge_tests {
    use std::str::FromStr;
    use std::sync::Arc;

    use tower_lsp_server::ls_types::Uri;

    use crate::db::workspace_index::WorkspaceIndexData;
    use crate::index::file_index::FileIndex;

    use super::alias_target_in_workspace;

    /// The alias fallback runs after every explicit channel, so a word that
    /// IS a declared class resolves through the workspace index first and the
    /// edge table can never hijack it. Pins both halves of that contract on
    /// one synthetic snapshot: the explicit declaration stays visible through
    /// the index, and the edge is present for words that miss every explicit
    /// channel — `handle_goto_definition` consults this helper only at the
    /// end of its chain, after all of those channels returned nothing.
    #[test]
    fn explicit_declarations_and_edges_coexist_in_one_snapshot() {
        let declaring = "<?php\nclass Alias {}\n";
        let aliasing = "<?php\nclass_alias('Vendor\\Real', 'Alias');\n";
        // Parse the `file:` wire form directly instead of going through
        // `Uri::from_file_path`: that constructor canonicalizes any path it
        // does not see as OS-absolute, and on Windows a drive-less `/w/...`
        // path is not absolute (no drive letter) and exists nowhere, so it
        // returns `None`. `Uri::from_str` is pure parsing and yields the same
        // `file:///w/...` string on every platform, keeping the synthetic
        // snapshot identical across OSes.
        let files = vec![
            (
                Uri::from_str("file:///w/declaring.php").unwrap(),
                Arc::new(FileIndex::from_source("file:///w/declaring.php", declaring)),
            ),
            (
                Uri::from_str("file:///w/aliasing.php").unwrap(),
                Arc::new(FileIndex::from_source("file:///w/aliasing.php", aliasing)),
            ),
        ];
        let wi = WorkspaceIndexData::from_files(files);

        // The explicit channel answers for the word on its own…
        assert_eq!(
            wi.unique_class_fqn_by_short_name("Alias"),
            Some("Alias"),
            "an explicit class Alias must stay resolvable through the index"
        );
        // …while the alias target stays available for words no explicit
        // channel resolved.
        assert_eq!(
            alias_target_in_workspace(&wi, &["alias".to_string()]).as_deref(),
            Some("Vendor\\Real")
        );
        assert_eq!(
            alias_target_in_workspace(&wi, &["nomatch".to_string()]),
            None
        );
    }
}
