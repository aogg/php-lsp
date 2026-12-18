//! Backend support helpers, grouped by concern:
//! - [`position`] — character/offset math and the symbol-kind heuristic,
//! - [`cursor_decl`] — cursor-on-declaration detection,
//! - [`phpunit`] — the `vendor/bin/phpunit` runner.
//!
//! This module file keeps the LSP file-operation registration, the deferred
//! code-action machinery, and the non-blocking `Backend` wrappers that don't
//! belong to any of the above.

use std::sync::Arc;

use tower_lsp_server::ls_types::*;

use crate::document::ast::ParsedDoc;
use crate::document::document_store::DocumentStore;

use crate::actions::generate_action::{
    generate_constructor_actions, generate_getters_setters_actions,
};
use crate::actions::implement_action::implement_missing_actions;
use crate::actions::phpdoc_action::phpdoc_actions;
use crate::actions::promote_action::promote_constructor_actions;
use crate::actions::type_action::add_return_type_actions;

use super::Backend;

mod cursor_decl;
mod phpunit;
mod position;

pub(super) use cursor_decl::*;
pub(super) use phpunit::*;
pub(super) use position::*;

/// Build file-operation registration options with one glob filter per
/// configured extension (`LspConfig::indexed_extensions`), so `.phpt` (or
/// any other extension a user configures) gets the same rename/create/delete
/// notifications as `.php` without a code change.
pub(super) fn indexed_file_op(extensions: &[String]) -> FileOperationRegistrationOptions {
    FileOperationRegistrationOptions {
        filters: extensions
            .iter()
            .map(|ext| FileOperationFilter {
                scheme: Some("file".to_string()),
                pattern: FileOperationPattern {
                    glob: format!("**/*.{ext}"),
                    matches: Some(FileOperationPatternKind::File),
                    options: None,
                },
            })
            .collect(),
    }
}

/// [`indexed_file_op`] plus any folder, whose indexed files move with it.
pub(super) fn indexed_file_or_folder_op(extensions: &[String]) -> FileOperationRegistrationOptions {
    let mut op = indexed_file_op(extensions);
    op.filters.push(FileOperationFilter {
        scheme: Some("file".to_string()),
        pattern: FileOperationPattern {
            glob: "**/*".to_string(),
            matches: Some(FileOperationPatternKind::Folder),
            options: None,
        },
    });
    op
}

/// Whether `path` ends in one of the configured indexed extensions.
pub(super) fn has_indexed_extension(path: &str, extensions: &[String]) -> bool {
    extensions
        .iter()
        .any(|ext| path.ends_with(&format!(".{ext}")))
}

/// Strip the `edit` from each `CodeAction` and attach a `data` payload so the
/// client can request the edit lazily via `codeAction/resolve`.
pub(super) fn defer_actions(
    actions: Vec<CodeActionOrCommand>,
    kind_tag: &str,
    uri: &Uri,
    range: Range,
) -> Vec<CodeActionOrCommand> {
    actions
        .into_iter()
        .map(|a| match a {
            CodeActionOrCommand::CodeAction(mut ca) => {
                ca.edit = None;
                ca.data = Some(serde_json::json!({
                    "php_lsp_resolve": kind_tag,
                    "uri": uri.to_string(),
                    "range": range,
                }));
                CodeActionOrCommand::CodeAction(ca)
            }
            other => other,
        })
        .collect()
}

/// Tags for deferred code actions (resolved lazily via `codeAction/resolve`).
/// Iteration order controls the order items appear in the client menu.
pub(super) const DEFERRED_ACTION_TAGS: &[&str] = &[
    "phpdoc",
    "implement",
    "constructor",
    "getters_setters",
    "return_type",
    "promote",
];

impl Backend {
    /// Run [`crate::document::document_store::DocumentStore::cached_analysis`] without
    /// blocking the async executor, abandoning the cold path once a newer edit
    /// lands (the editor re-requests for the new text).
    pub(super) async fn cached_analysis_async(
        &self,
        uri: &Uri,
    ) -> Option<Arc<mir_analyzer::FileAnalysis>> {
        self.cached_analysis_async_cancellable(uri, self.docs.write_rev())
            .await
    }

    /// Like [`Self::cached_analysis_async`], with the staleness revision taken
    /// by the caller (e.g. at request start) instead of at this call.
    pub(super) async fn cached_analysis_async_cancellable(
        &self,
        uri: &Uri,
        cancel_rev: u64,
    ) -> Option<Arc<mir_analyzer::FileAnalysis>> {
        if let Some(hit) = self.docs.cached_analysis_if_fresh(uri) {
            return Some(hit);
        }
        let docs = Arc::clone(&self.docs);
        let docs_cancel = Arc::clone(&self.docs);
        let uri_owned = uri.clone();
        match tokio::task::spawn_blocking(move || {
            docs.cached_analysis_cancellable(&uri_owned, &|| docs_cancel.write_rev() != cancel_rev)
        })
        .await
        {
            Ok(r) => r,
            Err(e) => {
                tracing::warn!("cached_analysis panicked for {uri:?}: {e}");
                None
            }
        }
    }

    /// Fetch the salsa-memoized workspace aggregate without blocking the async
    /// executor. A warm memo returns quickly, but the cold rebuild after any
    /// file change walks every `FileIndex` in the workspace — run it on the
    /// blocking pool.
    pub(super) async fn workspace_index_async(
        &self,
    ) -> Arc<crate::db::workspace_index::WorkspaceIndexData> {
        let docs = Arc::clone(&self.docs);
        match tokio::task::spawn_blocking(move || docs.get_workspace_index_salsa()).await {
            Ok(wi) => wi,
            // JoinError (panicked/cancelled blocking task): retry inline so a
            // panic surfaces through the caller's panic guard.
            Err(_) => self.docs.get_workspace_index_salsa(),
        }
    }

    /// Reuse `slot` if already populated this request; otherwise fetch and
    /// populate it — an aggregate-fetch optimization for the common case where
    /// no file-set change happens between fallback branches.
    pub(super) async fn workspace_index_cached(
        &self,
        slot: &mut Option<Arc<crate::db::workspace_index::WorkspaceIndexData>>,
    ) -> Arc<crate::db::workspace_index::WorkspaceIndexData> {
        if let Some(wi) = slot {
            return Arc::clone(wi);
        }
        let wi = self.workspace_index_async().await;
        *slot = Some(Arc::clone(&wi));
        wi
    }

    /// Created or changed files the workspace scan would leave out and that aren't indexed yet.
    pub(super) async fn unscanned_watched_files(
        &self,
        changes: &[tower_lsp_server::ls_types::FileEvent],
    ) -> std::collections::HashSet<tower_lsp_server::ls_types::Uri> {
        use tower_lsp_server::ls_types::FileChangeType;
        let untracked: Vec<_> = changes
            .iter()
            .filter(|c| c.typ != FileChangeType::DELETED)
            .filter(|c| !self.open_files.contains(&c.uri) && !self.docs.is_indexed(&c.uri))
            .map(|c| c.uri.clone())
            .collect();
        if untracked.is_empty() {
            return Default::default();
        }
        let (exclude, include) = {
            let cfg = self.config.load();
            (cfg.exclude_paths.clone(), cfg.include_paths.clone())
        };
        let roots = self.root_paths.load_full();
        tokio::task::spawn_blocking(move || {
            untracked
                .into_iter()
                .filter(|uri| {
                    uri.to_file_path().is_some_and(|file| {
                        let mut containing = roots
                            .iter()
                            .filter(|root| file.starts_with(root))
                            .peekable();
                        containing.peek().is_some()
                            && containing.all(|root| {
                                crate::index::workspace_scan::scan_skips_file(
                                    &file, root, &exclude, &include,
                                )
                            })
                    })
                })
                .collect()
        })
        .await
        .unwrap_or_default()
    }

    /// Re-scan every current root and replay warm-start disk-cache postings,
    /// after a runtime PHP-version change dropped the session-scoped file
    /// set (`DocumentStore::set_php_version`'s `drop_session_scoped_state`).
    /// Mirrors `did_change_workspace_folders`'s per-folder scan+warm-start
    /// sequence; unlike the initial-boot indexing path this needs no
    /// progress-bar UI, so it isn't shared with that richer flow.
    pub(super) async fn rescan_roots_after_version_change(&self, roots: &[std::path::PathBuf]) {
        let (exclude_paths, include_paths, max_indexed_files) = {
            let cfg = self.config.load();
            (
                cfg.exclude_paths.clone(),
                cfg.include_paths.clone(),
                cfg.max_indexed_files,
            )
        };
        let extensions = self.config.load().php_file_extensions();
        for root in roots {
            crate::index::workspace_scan::scan_workspace(
                root.clone(),
                Arc::clone(&self.docs),
                self.open_files.clone(),
                roots,
                &exclude_paths,
                &include_paths,
                &extensions,
                max_indexed_files,
                None,
            )
            .await;
        }
        let docs = Arc::clone(&self.docs);
        let open_urls = self.open_files.urls();
        let warm_analysis = self.config.load().warm_analysis;
        // The new PHP version gets a fresh `AnalysisSession`, so the old
        // session's warm memos are gone: replay disk-cached postings, then
        // re-run the reference-warm phase so references go back to memo hits
        // under the new version.
        let _ = tokio::task::spawn_blocking(move || {
            docs.get_workspace_index_salsa();
            let untrusted = docs.warm_start_indexes();
            docs.warm_references_phase(untrusted, &open_urls, warm_analysis, None);
        })
        .await;
    }

    /// Reload optional framework metadata (currently the Laravel index) when
    /// its files change. Composer metadata never influences the core project
    /// index: project navigation/resolution is driven solely by the full
    /// workspace scan, so `composer.json` / `vendor/composer` changes do not
    /// trigger an index rebuild.
    pub(super) async fn reload_project_metadata(
        &self,
        changed: &[(std::path::PathBuf, FileChangeType)],
    ) {
        let roots: Vec<std::path::PathBuf> = (**self.root_paths.load()).clone();
        if roots.is_empty() {
            return;
        }
        let current = self.laravel.load_full();
        let changed = changed.to_vec();
        if let Ok(Some(index)) =
            tokio::task::spawn_blocking(move || current.reloaded(&roots, &changed)).await
        {
            self.laravel.store(Arc::new(index));
        }
    }
}

/// Tag → generator mapping for deferred code actions. A free function (not a
/// `Backend` method) so `handle_code_action` can call it from inside
/// `spawn_blocking` with only an owned `Arc<DocumentStore>` in hand, instead
/// of needing `&Backend` on a non-'static blocking thread.
pub(super) fn generate_deferred_actions(
    docs: &Arc<DocumentStore>,
    tag: &str,
    source: &str,
    doc: &Arc<ParsedDoc>,
    range: Range,
    uri: &Uri,
) -> Vec<CodeActionOrCommand> {
    match tag {
        "phpdoc" => phpdoc_actions(uri, doc, source, range),
        "implement" => {
            let imports = doc.file_imports();
            let needles = crate::actions::implement_action::target_type_names(
                &doc.program().stmts,
                doc.view(),
                range,
            );
            let all_docs = if needles.is_empty() {
                Vec::new()
            } else {
                docs_declaring_short_names(docs, &needles)
            };
            implement_missing_actions(source, doc, &all_docs, range, uri, &imports)
        }
        "constructor" => generate_constructor_actions(source, doc, range, uri),
        "getters_setters" => generate_getters_setters_actions(source, doc, range, uri),
        "return_type" => add_return_type_actions(source, doc, range, uri),
        "promote" => promote_constructor_actions(source, doc, range, uri),
        _ => Vec::new(),
    }
}

/// Parsed docs of the files declaring a class-like whose short name is in
/// `names` (ASCII-case-insensitive), found through the workspace index.
fn docs_declaring_short_names(
    docs: &DocumentStore,
    names: &[String],
) -> Vec<(Uri, Arc<ParsedDoc>)> {
    let wi = docs.get_workspace_index_salsa();
    let mut uris: Vec<Uri> = Vec::new();
    wi.for_each_class(|uri, cls| {
        if names.iter().any(|n| cls.name.eq_ignore_ascii_case(n)) && !uris.contains(uri) {
            uris.push(uri.clone());
        }
    });
    uris.into_iter()
        .filter_map(|uri| docs.get_doc_salsa(&uri).map(|doc| (uri, doc)))
        .collect()
}
