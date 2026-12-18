use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
use std::sync::{Arc, Mutex};

use rayon::prelude::*;
use tower_lsp_server::Client;
use tower_lsp_server::ls_types::Uri;
use tower_lsp_server::ls_types::request::{
    CodeLensRefresh, InlayHintRefreshRequest, InlineValueRefreshRequest, SemanticTokensRefresh,
    WorkspaceDiagnosticRefresh,
};

use crate::document::document_store::DocumentStore;
use crate::document::open_files::OpenFiles;
use crate::index::{has_included_children, matches_any, matches_include_prefix, normalize_path};

/// Ask all connected clients to re-request semantic tokens, code lenses, inlay hints,
/// and diagnostics. Called after bulk index operations so that previously-opened editors
/// immediately pick up the newly indexed symbol information.
pub(crate) async fn send_refresh_requests(client: &Client) {
    client.send_request::<SemanticTokensRefresh>(()).await.ok();
    client.send_request::<CodeLensRefresh>(()).await.ok();
    client
        .send_request::<InlayHintRefreshRequest>(())
        .await
        .ok();
    client
        .send_request::<WorkspaceDiagnosticRefresh>(())
        .await
        .ok();
    client
        .send_request::<InlineValueRefreshRequest>(())
        .await
        .ok();
}

/// Recursively scan `root` for `*.php` files and add them to the document store.
/// Skips hidden directories (names starting with `.`) and any path whose string
/// representation contains a segment matching one of the `exclude_paths` patterns,
/// **unless** that same path also matches an `include_paths` pattern (in which case
/// it is indexed).  Returns the number of files indexed.
///
/// Phase 1 — directory traversal: parallel via rayon in the blocking pool.
/// Phase 2a — file reading: async, up to 64 concurrent reads (I/O-bound).
/// Phase 2b — mirroring + indexing: `FileIndex` projected from mir's definitions,
///   parallel via rayon per chunk.
///
/// Progress update emitted after each indexing chunk: `(files_indexed, total_files)`.
pub(crate) type ScanProgressTx = tokio::sync::mpsc::UnboundedSender<(usize, usize)>;

/// Bumped whenever the scan's selection rules change, so previously cached
/// workspace indexes built under the old rules are invalidated.
pub(crate) const SCAN_POLICY_VERSION: u32 = 2;

/// VCS/IDE metadata directories that are never traversed or indexed. Every
/// other directory — including hidden source directories, `vendor/`,
/// `.gitignore`d framework trees and nested checkouts — is part of the
/// project and scanned by default. Users can narrow the scope explicitly via
/// `excludePaths`; `includePaths` still force-includes matching paths.
pub(crate) const SKIPPED_METADATA_DIRS: &[&str] = &[".git", ".svn", ".hg", ".idea", ".vscode"];

/// Observable result of one workspace scan.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct ScanOutcome {
    /// Files actually mirrored into the document store.
    pub indexed: usize,
    /// Files selected for indexing before the cap was applied.
    pub discovered: usize,
    /// True when the `maxIndexedFiles` cap dropped files.
    pub truncated: bool,
    /// The effective cap.
    pub max_files: usize,
}

impl ScanOutcome {
    pub(crate) fn add(&mut self, other: ScanOutcome) {
        self.indexed += other.indexed;
        self.discovered += other.discovered;
        self.truncated |= other.truncated;
        self.max_files = self.max_files.max(other.max_files);
    }
}

/// Stable signature for the scan's selection rules. Changing any input — root
/// paths, policy version, configured extensions, exclude/include patterns or
/// the file cap — changes the signature so the workspace cache is cleared and
/// rebuilt from scratch.
pub(crate) fn scan_policy_signature(
    roots: &[std::path::PathBuf],
    extensions: &mir_analyzer::PhpFileExtensions,
    exclude_paths: &[String],
    include_paths: &[String],
    max_files: usize,
) -> String {
    let mut root_strs: Vec<String> = roots
        .iter()
        .map(|r| {
            let normalized = normalize_path(r);
            let canonical = normalized
                .canonicalize()
                .unwrap_or_else(|_| normalized.clone());
            canonical.to_string_lossy().replace('\\', "/")
        })
        .collect();
    root_strs.sort();
    let mut excludes: Vec<String> = exclude_paths.to_vec();
    excludes.sort();
    let mut includes: Vec<String> = include_paths.to_vec();
    includes.sort();
    let manifest = serde_json::json!({
        "policyVersion": SCAN_POLICY_VERSION,
        "roots": root_strs,
        "extensions": extensions.as_slice(),
        "excludePaths": excludes,
        "includePaths": includes,
        "maxFiles": max_files,
        "skippedMetadataDirs": SKIPPED_METADATA_DIRS,
    });
    blake3::hash(manifest.to_string().as_bytes())
        .to_hex()
        .to_string()
}

fn is_metadata_path(rel_path: &str) -> bool {
    rel_path
        .split('/')
        .any(|seg| SKIPPED_METADATA_DIRS.iter().any(|meta| *meta == seg))
}

/// Phase 1 — directory traversal: parallel via rayon in the blocking pool.
///
/// The workspace root is indexed as a whole project: every configured PHP
/// extension file under it is included by default, regardless of
/// `composer.json`, PSR-4/PSR-0 mappings, `.gitignore`, framework directory
/// names, `vendor/` or hidden-directory status. Only VCS/IDE metadata
/// directories are skipped by default; `excludePaths` narrows the scan and
/// `includePaths` force-includes matching paths.
#[allow(clippy::too_many_arguments)]
#[tracing::instrument(
    skip(docs, open_files, workspace_roots, exclude_paths, include_paths),
    fields(root = %root.display())
)]
/// Scan `root` into `docs`; returns how many files were indexed (and whether
/// the `max_files` cap truncated the set).
pub(crate) async fn scan_workspace(
    root: std::path::PathBuf,
    docs: Arc<DocumentStore>,
    open_files: OpenFiles,
    workspace_roots: &[std::path::PathBuf],
    exclude_paths: &[String],
    include_paths: &[String],
    extensions: &mir_analyzer::PhpFileExtensions,
    max_files: usize,
    progress: Option<ScanProgressTx>,
) -> ScanOutcome {
    let root2 = root.clone();
    let excl: Vec<String> = exclude_paths.to_vec();
    let incl: Vec<String> = include_paths.to_vec();
    let exts = extensions.clone();
    let roots = workspace_roots.to_vec();
    let walk_cap = max_files.max(1).saturating_mul(WALK_OVERSHOOT);
    let (mut php_paths, discovered_count) = tokio::task::spawn_blocking(move || {
        let out = Mutex::new(Vec::new());
        let count = AtomicUsize::new(0);
        let links = SymlinkGuard::new(&root2, &roots);
        walk_dir_parallel(
            root2.clone(),
            &root2,
            &excl,
            &incl,
            &exts,
            walk_cap,
            &out,
            &count,
            &links,
        );
        let paths = out.into_inner().unwrap();
        let discovered = paths.len();
        (paths, discovered)
    })
    .await
    .unwrap_or_else(|e| {
        tracing::warn!("workspace scan (phase 1 walk) panicked: {e}");
        (Vec::new(), 0)
    });

    let walk_truncated = discovered_count >= walk_cap && discovered_count > max_files;
    let cap_truncated = keep_within_cap(&mut php_paths, &root, max_files);
    let truncated = cap_truncated || walk_truncated;
    if truncated {
        tracing::warn!(
            root = %root.display(),
            discovered = discovered_count,
            indexed_cap = max_files,
            "workspace scan reached maxIndexedFiles; indexing was truncated (raise maxIndexedFiles or narrow excludePaths)"
        );
    }

    // Phase 2a: read files concurrently (I/O-bound).
    let io_sem = Arc::new(tokio::sync::Semaphore::new(64));
    let mut read_set: tokio::task::JoinSet<Option<(Uri, String)>> = tokio::task::JoinSet::new();

    for path in php_paths {
        let permit = Arc::clone(&io_sem).acquire_owned().await.unwrap();
        read_set.spawn(async move {
            let _permit = permit;
            let text = crate::text::decode_source(tokio::fs::read(&path).await.ok()?);
            let uri = Uri::from_file_path(&path)?;
            Some((uri, text))
        });
    }

    // Drain every spawned read. A `while let Some(Ok(Some(_)))` here would stop
    // the loop the moment one task resolves to `Ok(None)` (a file that failed to
    // read, e.g. permission denied) or `Err` (a join error), silently dropping every
    // not-yet-collected file — so a single unreadable file (common under
    // `vendor/`) could truncate the whole index. Match each result instead and
    // skip only the failures.
    let mut file_contents: Vec<(Uri, String)> = Vec::new();
    while let Some(res) = read_set.join_next().await {
        if let Ok(Some(pair)) = res {
            file_contents.push(pair);
        }
    }

    // Phase 2b: mirror text into salsa, then project each chunk's `FileIndex`
    // from mir's definitions in parallel (CPU-bound; mir's own disk cache
    // makes a returning file a deserialization rather than a parse).
    let total_files = file_contents.len();
    let indexed = tokio::task::spawn_blocking(move || {
        let mut total = 0usize;
        for chunk in file_contents.chunks(500) {
            let mut mirrored: Vec<Uri> = Vec::with_capacity(chunk.len());
            for (uri, text) in chunk {
                // Requests the user is waiting on take priority over indexing:
                // pause before this file's salsa writes while any interactive
                // read is in flight, so its snapshot isn't repeatedly cancelled.
                docs.yield_to_interactive_reads();
                if open_files.contains(uri) {
                    continue;
                }
                docs.mirror_text(uri, text);
                mirrored.push(uri.clone());
            }
            docs.sync_workspace_files();
            docs.prewarm_file_indexes(&mirrored);
            total += mirrored.len();
            if let Some(ref tx) = progress {
                let _ = tx.send((total, total_files));
            }
        }
        total
    })
    .await
    .unwrap_or_else(|e| {
        tracing::warn!("workspace scan (phase 2b index) panicked: {e}");
        0
    });

    ScanOutcome {
        indexed,
        discovered: discovered_count,
        truncated,
        max_files,
    }
}

/// Recursively walk `dir`, collecting matching PHP paths into `out`. One
/// directory's `read_dir` (a syscall-bound, inherently serial operation) runs
/// per call; the fan-out across its subdirectories runs on the rayon pool, so
/// a workspace with many directories parallelizes across cores instead of one
/// thread walking the whole tree.
///
/// `max_files` bounds the walk exactly via a compare-exchange reservation on
/// `count`: each directory's file batch atomically claims only as much of the
/// remaining budget as is left.
#[allow(clippy::too_many_arguments)]
fn walk_dir_parallel(
    dir: std::path::PathBuf,
    root: &std::path::Path,
    excl: &[String],
    incl: &[String],
    extensions: &mir_analyzer::PhpFileExtensions,
    max_files: usize,
    out: &Mutex<Vec<std::path::PathBuf>>,
    count: &AtomicUsize,
    links: &SymlinkGuard,
) {
    if count.load(AtomicOrdering::Relaxed) >= max_files {
        return;
    }
    let rd = match std::fs::read_dir(&dir) {
        Ok(r) => r,
        Err(_) => return,
    };

    let mut subdirs = Vec::new();
    let mut files = Vec::new();
    for entry in rd.flatten() {
        let path = entry.path();
        let rel_path = path
            .strip_prefix(root)
            .map(|p| p.to_string_lossy().replace('\\', "/"))
            .unwrap_or_else(|_| path.to_string_lossy().replace('\\', "/"));

        let ft = match entry.file_type() {
            Ok(f) => f,
            Err(_) => continue,
        };
        let (is_dir, is_file, link_target) = if ft.is_symlink() {
            match links.resolve(&path, &dir) {
                Some((target, meta)) => (meta.is_dir(), meta.is_file(), Some(target)),
                None => continue,
            }
        } else {
            (ft.is_dir(), ft.is_file(), None)
        };

        if skips_entry(&rel_path, is_dir, excl, incl) {
            continue;
        }
        if is_dir {
            if link_target.is_none_or(|t| links.first_visit(t)) {
                subdirs.push(path);
            }
        } else if is_file && extensions.is_php_source(&path) {
            files.push(path);
        }
    }

    if !files.is_empty() {
        let mut current = count.load(AtomicOrdering::Relaxed);
        let claimed = loop {
            if current >= max_files {
                break 0;
            }
            let take = files.len().min(max_files - current);
            match count.compare_exchange_weak(
                current,
                current + take,
                AtomicOrdering::Relaxed,
                AtomicOrdering::Relaxed,
            ) {
                Ok(_) => break take,
                Err(actual) => current = actual,
            }
        };
        if claimed > 0 {
            files.truncate(claimed);
            out.lock().unwrap().extend(files);
        }
    }

    subdirs.into_par_iter().for_each(|sub| {
        walk_dir_parallel(
            sub, root, excl, incl, extensions, max_files, out, count, links,
        );
    });
}

fn skips_entry(rel_path: &str, is_dir: bool, excl: &[String], incl: &[String]) -> bool {
    // VCS/IDE metadata directories are never project sources. Everything else
    // (including hidden directories, vendor, gitignored trees) is scanned
    // unless the user explicitly excluded it.
    if is_metadata_path(rel_path) {
        return true;
    }
    let force_included = matches_include_prefix(rel_path, incl)
        || matches_any(rel_path, incl)
        || (is_dir && has_included_children(rel_path, incl));
    !force_included && matches_any(rel_path, excl)
}

/// How many times `max_files` the walk collects before choosing which files to keep.
const WALK_OVERSHOOT: usize = 4;

/// Trim an over-cap walk to `max_files`, projecting files before `vendor/` ones and
/// by path within each, so the parallel walk's order never decides what is kept.
/// Returns `true` when files were dropped.
fn keep_within_cap(
    paths: &mut Vec<std::path::PathBuf>,
    root: &std::path::Path,
    max_files: usize,
) -> bool {
    if paths.len() <= max_files {
        return false;
    }
    let in_vendor = |p: &std::path::Path| {
        p.strip_prefix(root)
            .unwrap_or(p)
            .components()
            .any(|c| c.as_os_str() == "vendor")
    };
    paths.sort_by_cached_key(|p| (in_vendor(p), p.clone()));
    tracing::warn!(
        found = paths.len(),
        max_files,
        "workspace has more PHP files than maxIndexedFiles; truncating index (project files kept before vendor)"
    );
    paths.truncate(max_files);
    true
}

/// Whether the workspace scan would leave `file`, under `root`, unindexed.
pub(crate) fn scan_skips_file(
    file: &std::path::Path,
    root: &std::path::Path,
    excl: &[String],
    incl: &[String],
) -> bool {
    let Ok(relative) = file.strip_prefix(root) else {
        return false;
    };
    let mut current = root.to_path_buf();
    let mut rel_path = String::new();
    for component in relative.components() {
        current.push(component);
        if !rel_path.is_empty() {
            rel_path.push('/');
        }
        rel_path.push_str(&component.as_os_str().to_string_lossy());
        let is_dir = current != file;
        if skips_entry(&rel_path, is_dir, excl, incl) {
            return true;
        }
    }
    false
}

/// Decides which symlinks the scan follows. Only links whose target lies
/// outside every workspace root are followed (targets inside one are reached
/// directly, and following them would index the same file twice), and a
/// directory link is entered once and never when it points at an ancestor.
pub(crate) struct SymlinkGuard {
    canonical_root: std::path::PathBuf,
    other_roots: Vec<std::path::PathBuf>,
    visited: Mutex<std::collections::HashSet<std::path::PathBuf>>,
}

impl SymlinkGuard {
    pub(crate) fn new(root: &std::path::Path, workspace_roots: &[std::path::PathBuf]) -> Self {
        let canonical =
            |p: &std::path::Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
        SymlinkGuard {
            canonical_root: canonical(root),
            other_roots: workspace_roots.iter().map(|r| canonical(r)).collect(),
            visited: Mutex::default(),
        }
    }

    /// The canonical target and metadata of `link` (found in `parent`) when
    /// it should be followed.
    fn resolve(
        &self,
        link: &std::path::Path,
        parent: &std::path::Path,
    ) -> Option<(std::path::PathBuf, std::fs::Metadata)> {
        let target = std::fs::canonicalize(link).ok()?;
        if target.starts_with(&self.canonical_root)
            || self.canonical_root.starts_with(&target)
            || self.other_roots.iter().any(|r| target.starts_with(r))
        {
            return None;
        }
        let meta = std::fs::metadata(&target).ok()?;
        if meta.is_dir() && std::fs::canonicalize(parent).ok()?.starts_with(&target) {
            return None;
        }
        Some((target, meta))
    }

    fn first_visit(&self, target: std::path::PathBuf) -> bool {
        self.visited.lock().unwrap().insert(target)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use tower_lsp_server::ls_types::Uri;

    use super::scan_workspace;
    use crate::document::document_store::DocumentStore;
    use crate::document::open_files::OpenFiles;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn scan_pauses_while_an_interactive_read_is_in_flight() {
        let src_dir = tempfile::tempdir().unwrap();
        for i in 0..3 {
            std::fs::write(
                src_dir.path().join(format!("F{i}.php")),
                format!("<?php\nclass F{i} {{}}"),
            )
            .unwrap();
        }

        let docs = Arc::new(DocumentStore::new());
        let guard = docs.interactive_read_guard();
        let extensions: &'static mir_analyzer::PhpFileExtensions = Box::leak(Box::default());
        let scan = tokio::spawn(scan_workspace(
            src_dir.path().to_path_buf(),
            Arc::clone(&docs),
            OpenFiles::default(),
            &[],
            &[],
            &[],
            extensions,
            50_000,
            None,
        ));

        // The per-file yield is bounded at 500 ms; a 3-file scan otherwise
        // finishes in a few ms, so still-running at 150 ms proves it paused.
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        assert!(
            !scan.is_finished(),
            "scan should pause at file boundaries while a read guard is held"
        );

        drop(guard);
        let outcome = scan.await.unwrap();
        assert_eq!(outcome.indexed, 3, "scan must resume and index everything");
    }

    fn write_php(root: &std::path::Path, rel: &str) {
        let path = root.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, "<?php\nfunction f() {}").unwrap();
    }

    async fn scan_count(root: &std::path::Path, include: &[String]) -> usize {
        scan_workspace(
            root.to_path_buf(),
            Arc::new(DocumentStore::new()),
            OpenFiles::default(),
            &[],
            &[],
            include,
            &Default::default(),
            50_000,
            None,
        )
        .await
        .indexed
    }

    fn git_repo(root: &std::path::Path, gitignore: &str) {
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::write(root.join(".gitignore"), gitignore).unwrap();
    }

    #[tokio::test]
    async fn scan_indexes_entire_project_root_except_metadata_dirs() {
        let dir = tempfile::tempdir().unwrap();
        git_repo(dir.path(), "/vendor/\nfixtures/\ngenerated/\n*.gen.php\n");
        write_php(dir.path(), "src/App.php");
        write_php(dir.path(), "generated/Model.php");
        write_php(dir.path(), "src/drop.gen.php");
        write_php(dir.path(), "vendor/acme/Lib.php");
        write_php(dir.path(), "vendor/source/Installed.php");
        std::fs::create_dir(dir.path().join("vendor/source/.git")).unwrap();
        write_php(dir.path(), "fixtures/loose/Sample.php");
        write_php(dir.path(), "fixtures/clone/Cloned.php");
        std::fs::create_dir(dir.path().join("fixtures/clone/.git")).unwrap();
        write_php(dir.path(), "submodule/Tracked.php");
        std::fs::create_dir(dir.path().join("submodule/.git")).unwrap();
        // Metadata directories are the only default skips.
        write_php(dir.path(), ".git/objects/GitPhp.php");
        write_php(dir.path(), ".vscode/Settings.php");
        write_php(dir.path(), ".idea/IdeaPhp.php");
        write_php(dir.path(), ".svn/SvnPhp.php");
        write_php(dir.path(), ".hg/HgPhp.php");

        assert_eq!(scan_count(dir.path(), &[]).await, 8);
    }

    #[tokio::test]
    async fn gitignored_framework_dirs_and_nested_checkouts_are_indexed() {
        // FastAdmin/ThinkPHP layout: the framework lives in a gitignored
        // directory (and may even carry its own .git metadata dir). Only the
        // metadata dir is skipped; the PHP sources are part of the project.
        let dir = tempfile::tempdir().unwrap();
        git_repo(dir.path(), "thinkphp/\nruntime/\n");
        write_php(dir.path(), "thinkphp/library/think/App.php");
        write_php(dir.path(), "runtime/stale/Cache.php");
        write_php(dir.path(), "application/Index.php");
        write_php(dir.path(), "thinkphp/clone/Remote.php");
        std::fs::create_dir_all(dir.path().join("thinkphp/clone/.git")).unwrap();
        write_php(dir.path(), "thinkphp/clone/.git/objects/Skip.php");

        let docs = Arc::new(DocumentStore::new());
        let outcome = scan_workspace(
            dir.path().to_path_buf(),
            Arc::clone(&docs),
            OpenFiles::default(),
            &[],
            &[],
            &[],
            &Default::default(),
            50_000,
            None,
        )
        .await;
        let indexed: Vec<String> = docs
            .workspace_file_paths()
            .iter()
            .filter_map(|f| {
                let uri = f.parse::<Uri>().ok()?;
                uri.to_file_path().map(|p| p.into_owned())
            })
            .map(|p| {
                p.strip_prefix(dir.path())
                    .unwrap_or(&p)
                    .to_string_lossy()
                    .replace('\\', "/")
            })
            .collect();
        assert!(indexed.contains(&"thinkphp/library/think/App.php".to_string()));
        assert!(indexed.contains(&"runtime/stale/Cache.php".to_string()));
        assert!(indexed.contains(&"application/Index.php".to_string()));
        assert!(indexed.contains(&"thinkphp/clone/Remote.php".to_string()));
        assert!(!indexed.contains(&"thinkphp/clone/.git/objects/Skip.php".to_string()));
        assert_eq!(indexed.len(), 4);
        assert_eq!(outcome.indexed, 4);
        assert!(!outcome.truncated);
    }

    #[test]
    fn scan_skips_file_agrees_with_the_walk() {
        use super::scan_skips_file;
        let dir = tempfile::tempdir().unwrap();
        git_repo(dir.path(), "fixtures/\ngenerated/\n");
        std::fs::create_dir_all(dir.path().join("fixtures/clone/.git")).unwrap();
        std::fs::create_dir_all(dir.path().join("vendor/source/.git")).unwrap();
        let skips = |rel: &str, excl: &[&str], incl: &[&str]| {
            let strings = |v: &[&str]| v.iter().map(|p| p.to_string()).collect::<Vec<_>>();
            scan_skips_file(
                &dir.path().join(rel),
                dir.path(),
                &strings(excl),
                &strings(incl),
            )
        };

        assert!(!skips("src/App.php", &[], &[]));
        assert!(!skips("generated/Model.php", &[], &[]));
        assert!(!skips("vendor/source/Installed.php", &[], &[]));
        assert!(!skips("fixtures/clone/deep/Cloned.php", &[], &[]));
        assert!(!skips(".cache/Stale.php", &[], &[]));
        assert!(skips(".git/objects/Stale.php", &[], &[]));
        assert!(skips(".vscode/settings.php", &[], &["**"]));
        assert!(skips("cache/Compiled.php", &["cache/"], &[]));
        assert!(!skips(
            "fixtures/clone/Cloned.php",
            &["fixtures/"],
            &["fixtures"]
        ));
        assert!(!skips("cache/Keep.php", &["cache/"], &["cache/Keep.php"]));
    }

    #[tokio::test]
    async fn file_cap_keeps_project_files_before_vendor_in_path_order() {
        let dir = tempfile::tempdir().unwrap();
        for i in 0..6 {
            write_php(dir.path(), &format!("vendor/acme/V{i}.php"));
        }
        for i in 0..4 {
            write_php(dir.path(), &format!("src/S{i}.php"));
        }
        let indexed_under_cap = |cap: usize| {
            let root = dir.path().to_path_buf();
            async move {
                let docs = Arc::new(DocumentStore::new());
                scan_workspace(
                    root.clone(),
                    Arc::clone(&docs),
                    OpenFiles::default(),
                    &[],
                    &[],
                    &[],
                    &Default::default(),
                    cap,
                    None,
                )
                .await;
                let mut rels: Vec<String> = docs
                    .workspace_file_paths()
                    .iter()
                    .filter_map(|f| {
                        f.parse::<Uri>()
                            .ok()?
                            .to_file_path()
                            .map(|p| p.into_owned())
                    })
                    .map(|p| {
                        let p = p.canonicalize().unwrap_or(p);
                        let root = root.canonicalize().unwrap();
                        p.strip_prefix(&root)
                            .unwrap()
                            .to_string_lossy()
                            .replace('\\', "/")
                    })
                    .collect();
                rels.sort();
                rels
            }
        };

        assert_eq!(
            indexed_under_cap(5).await,
            [
                "src/S0.php",
                "src/S1.php",
                "src/S2.php",
                "src/S3.php",
                "vendor/acme/V0.php"
            ]
        );
        assert_eq!(
            indexed_under_cap(3).await,
            ["src/S0.php", "src/S1.php", "src/S2.php"]
        );
    }

    #[tokio::test]
    async fn include_paths_force_include_excluded_source() {
        let dir = tempfile::tempdir().unwrap();
        write_php(dir.path(), "fixtures/clone/Cloned.php");
        let indexed = |include: Vec<String>| {
            let root = dir.path().to_path_buf();
            async move {
                scan_workspace(
                    root,
                    Arc::new(DocumentStore::new()),
                    OpenFiles::default(),
                    &[],
                    &["fixtures/".to_string()],
                    &include,
                    &Default::default(),
                    50_000,
                    None,
                )
                .await
                .indexed
            }
        };
        assert_eq!(indexed(vec![]).await, 0);
        assert_eq!(indexed(vec!["fixtures".to_string()]).await, 1);
    }

    #[tokio::test]
    async fn gitignore_in_repo_root_does_not_hide_subdirectory_sources() {
        let dir = tempfile::tempdir().unwrap();
        git_repo(dir.path(), "app/fixtures/\n");
        write_php(dir.path(), "app/src/A.php");
        write_php(dir.path(), "app/fixtures/clone/B.php");

        assert_eq!(scan_count(&dir.path().join("app"), &[]).await, 2);
    }

    #[tokio::test]
    async fn gitignore_outside_a_repository_is_not_applied() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(".gitignore"), "fixtures/\n").unwrap();
        write_php(dir.path(), "fixtures/clone/Cloned.php");
        std::fs::create_dir(dir.path().join("fixtures/clone/.git")).unwrap();

        assert_eq!(scan_count(dir.path(), &[]).await, 1);
    }

    #[tokio::test]
    async fn scan_indexes_only_configured_extensions() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["a.php", "b.module", "c.inc", "d.txt"] {
            std::fs::write(dir.path().join(name), "<?php\nfunction f() {}").unwrap();
        }
        let scan = |exts: mir_analyzer::PhpFileExtensions| {
            let root = dir.path().to_path_buf();
            async move {
                scan_workspace(
                    root,
                    Arc::new(DocumentStore::new()),
                    OpenFiles::default(),
                    &[],
                    &[],
                    &[],
                    &exts,
                    50_000,
                    None,
                )
                .await
                .indexed
            }
        };
        assert_eq!(scan(Default::default()).await, 1);
        assert_eq!(
            scan(mir_analyzer::PhpFileExtensions::new([
                "php", ".module", "inc"
            ]))
            .await,
            3
        );
    }

    #[test]
    fn scan_policy_signature_changes_with_scan_inputs() {
        use super::scan_policy_signature;
        let exts = mir_analyzer::PhpFileExtensions::default();
        let roots = vec![std::path::PathBuf::from("/tmp/project")];
        let base = scan_policy_signature(&roots, &exts, &[], &[], 50_000);
        assert_eq!(base, scan_policy_signature(&roots, &exts, &[], &[], 50_000));
        let another_root = vec![std::path::PathBuf::from("/tmp/other")];
        assert_ne!(
            base,
            scan_policy_signature(&another_root, &exts, &[], &[], 50_000)
        );
        let more_exts = mir_analyzer::PhpFileExtensions::new(["php", "inc"]);
        assert_ne!(
            base,
            scan_policy_signature(&roots, &more_exts, &[], &[], 50_000)
        );
        assert_ne!(
            base,
            scan_policy_signature(&roots, &exts, &["vendor/".into()], &[], 50_000)
        );
        assert_ne!(
            base,
            scan_policy_signature(&roots, &exts, &[], &["src/".into()], 50_000)
        );
        assert_ne!(base, scan_policy_signature(&roots, &exts, &[], &[], 1234));
    }

    #[tokio::test]
    async fn file_cap_reports_truncation() {
        let dir = tempfile::tempdir().unwrap();
        for i in 0..10 {
            write_php(dir.path(), &format!("F{i}.php"));
        }
        let outcome = scan_workspace(
            dir.path().to_path_buf(),
            Arc::new(DocumentStore::new()),
            OpenFiles::default(),
            &[],
            &[],
            &[],
            &Default::default(),
            3,
            None,
        )
        .await;
        assert_eq!(outcome.indexed, 3);
        assert!(outcome.truncated);
        assert_eq!(outcome.max_files, 3);
    }

    #[tokio::test]
    async fn edit_reindexes_file() {
        let src_dir = tempfile::tempdir().unwrap();
        let php_path = src_dir.path().join("Bar.php");

        std::fs::write(
            &php_path,
            "<?php\nclass Bar { public function a(): void {} }",
        )
        .unwrap();

        let docs = Arc::new(DocumentStore::new());

        scan_workspace(
            src_dir.path().to_path_buf(),
            Arc::clone(&docs),
            OpenFiles::default(),
            &[],
            &[],
            &[],
            &Default::default(),
            50_000,
            None,
        )
        .await;

        let uri = Uri::from_file_path(&php_path).unwrap();
        let idx_before = docs
            .snapshot_query_file_index(&uri)
            .expect("Bar.php must be indexed");
        assert_eq!(idx_before.classes[0].methods.len(), 1);
        assert_eq!(idx_before.classes[0].methods[0].name.as_ref(), "a");

        // Simulate an edit.
        let new_src =
            "<?php\nclass Bar { public function a(): void {} public function b(): void {} }";
        docs.mirror_text(&uri, new_src);

        // Re-query: salsa should re-extract (2 methods now).
        let idx_after = docs
            .snapshot_query_file_index(&uri)
            .expect("Bar.php must still be indexed after edit");
        assert_eq!(
            idx_after.classes[0].methods.len(),
            2,
            "edit must re-index the file"
        );
        let method_names: Vec<&str> = idx_after.classes[0]
            .methods
            .iter()
            .map(|m| m.name.as_ref())
            .collect();
        assert_eq!(method_names, vec!["a", "b"]);
    }
}
