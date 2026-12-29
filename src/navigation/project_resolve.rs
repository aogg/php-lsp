//! Project-index-driven class name resolution.
//!
//! Resolves the class-like reference at a cursor to its FQN using the current
//! file's namespace/imports, trait-use spans recorded in `FileIndex`, and the
//! AST's class-reference sites — then looks the FQN up in the workspace
//! index's exact-FQN table. This path works without Composer metadata and
//! explicitly covers class-body trait `use` clauses (which mir's `name_at`
//! does not report as symbols).

// Reached only through the server, which is not built for wasm.
#![cfg_attr(target_family = "wasm", allow(dead_code))]

use tower_lsp_server::ls_types::{Location, Position, Range, Uri};

use crate::db::workspace_index::WorkspaceIndexData;
use crate::document::ast::ParsedDoc;
use crate::document::document_store::DocumentStore;
use crate::index::file_index::{ClassDef, FileIndex};
use crate::navigation::walk::class_ref_sites_in_stmts;
use crate::text::{fqn_short_name, word_at_position};

/// Resolve the class-like FQN referenced at `position`.
pub(crate) fn resolve_class_reference_at(
    docs: &DocumentStore,
    wi: &WorkspaceIndexData,
    uri: &Uri,
    doc: &ParsedDoc,
    position: Position,
) -> Option<String> {
    let file_index = docs.get_index_salsa(uri);
    resolve_with_index(
        wi,
        doc,
        file_index.as_deref(),
        position,
    )
}

/// Variant for callers that already hold the file's `FileIndex` (or run
/// without a `DocumentStore`).
pub(crate) fn resolve_with_index(
    wi: &WorkspaceIndexData,
    doc: &ParsedDoc,
    file_index: Option<&FileIndex>,
    position: Position,
) -> Option<String> {
    let source = doc.source();
    let offset = doc.view().byte_of_position(position);

    // 1. Class-body trait `use` clauses: the recorded name span is exact even
    //    when mir's `name_at` yields nothing.
    if let Some(trait_use) = file_index.and_then(|idx| idx.trait_use_at(position.line, position.character))
    {
        if let Some(fqn) = resolve_written_name(
            &trait_use.name,
            false,
            doc,
            file_index,
            wi,
        ) {
            if wi.class_by_fqn(&fqn).is_some() {
                return Some(fqn);
            }
            let recorded = trait_use.trait_fqn.trim_start_matches('\\');
            if wi.class_by_fqn(recorded).is_some() {
                return Some(recorded.to_string());
            }
            return Some(fqn);
        }
        if wi.class_by_fqn(&trait_use.trait_fqn).is_some() {
            return Some(trait_use.trait_fqn.trim_start_matches('\\').to_string());
        }
    }

    // 2. AST class-reference sites (extends/implements/trait use/new/instanceof/
    //    static calls/type hints/catch/attributes/top-level imports).
    let sites = class_ref_sites_in_stmts(&doc.program().stmts);
    if let Some(site) = sites
        .iter()
        .filter(|s| s.span.start <= offset && offset <= s.span.end)
        .min_by_key(|s| s.span.end.saturating_sub(s.span.start))
    {
        return resolve_written_name(&site.name, site.absolute, doc, file_index, wi);
    }

    // 3. Qualified-word fallback (e.g. a docblock or syntax the AST walker
    //    didn't record). Only resolve when the resulting class exists in the
    //    project index; a bare word never hijacks a function/method lookup.
    let word = word_at_position(source, position)?;
    if !word.contains('\\') && file_index.and_then(|idx| idx.import_fqn(&word)).is_none() {
        return None;
    }
    let fqn = resolve_written_name(&word, false, doc, file_index, wi)?;
    wi.class_by_fqn(&fqn).is_some().then_some(fqn)
}

fn resolve_written_name(
    raw: &str,
    absolute: bool,
    doc: &ParsedDoc,
    file_index: Option<&FileIndex>,
    wi: &WorkspaceIndexData,
) -> Option<String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    if absolute || raw.starts_with('\\') {
        let fqn = raw.trim_start_matches('\\');
        return (!fqn.is_empty()).then(|| fqn.to_string());
    }
    if let Some((first, rest)) = raw.split_once('\\') {
        if let Some(prefix) = file_index.and_then(|idx| idx.import_fqn(first)) {
            return Some(format!("{prefix}\\{rest}"));
        }
        // mir/lib semantics keep an already-qualified name that matches an
        // existing project class as-is; otherwise PHP prefixes the namespace.
        if wi.class_by_fqn(raw).is_some() {
            return Some(raw.to_string());
        }
        let imports = doc.file_imports();
        let fqn = crate::navigation::moniker::resolve_fqn(doc, raw, &imports);
        return Some(fqn.trim_start_matches('\\').to_string());
    }
    if let Some(fqn) = file_index.and_then(|idx| idx.import_fqn(raw)) {
        return Some(fqn.to_string());
    }
    let imports = doc.file_imports();
    Some(
        crate::navigation::moniker::resolve_fqn(doc, raw, &imports)
            .trim_start_matches('\\')
            .to_string(),
    )
}

/// LSP location of a class-like declaration's name token.
pub(crate) fn class_location(uri: &Uri, cls: &ClassDef) -> Location {
    let _ = fqn_short_name(&cls.fqn);
    let len = cls.name.encode_utf16().count() as u32;
    Location {
        uri: uri.clone(),
        range: Range {
            start: Position {
                line: cls.start_line,
                character: cls.name_char,
            },
            end: Position {
                line: cls.start_line,
                character: cls.name_char + len,
            },
        },
    }
}

/// Location of the class-like declaration with exact FQN `fqn` in `wi`.
pub(crate) fn class_location_by_fqn(
    wi: &WorkspaceIndexData,
    fqn: &str,
) -> Option<Location> {
    let class_ref = wi.class_by_fqn(fqn)?;
    let (uri, cls) = wi.at(class_ref)?;
    Some(class_location(uri, cls))
}

/// LSP location of the top-level function declaration with exact FQN `fqn`.
pub(crate) fn function_location_by_fqn(
    wi: &WorkspaceIndexData,
    fqn: &str,
) -> Option<Location> {
    let function_ref = wi.function_by_fqn(fqn)?;
    let (uri, function) = wi.function_at(function_ref)?;
    let len = function.name.encode_utf16().count() as u32;
    Some(Location {
        uri: uri.clone(),
        range: Range {
            start: Position {
                line: function.start_line,
                character: function.name_char,
            },
            end: Position {
                line: function.start_line,
                character: function.name_char + len,
            },
        },
    })
}

/// Every trait-use name reference whose resolved trait FQN matches `fqn`
/// (ASCII-case-insensitive, leading `\` ignored).
pub(crate) fn trait_use_reference_locations(
    wi: &WorkspaceIndexData,
    fqn: &str,
) -> Vec<Location> {
    let target = fqn.trim_start_matches('\\');
    let mut out = Vec::new();
    for (uri, index) in &wi.files {
        for trait_use in &index.trait_uses {
            if !trait_use
                .trait_fqn
                .trim_start_matches('\\')
                .eq_ignore_ascii_case(target)
            {
                continue;
            }
            out.push(Location {
                uri: uri.clone(),
                range: Range {
                    start: Position {
                        line: trait_use.start_line,
                        character: trait_use.start_char,
                    },
                    end: Position {
                        line: trait_use.end_line,
                        character: trait_use.end_char,
                    },
                },
            });
        }
    }
    out
}
