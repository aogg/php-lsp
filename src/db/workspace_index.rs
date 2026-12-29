//! `workspace_index` salsa query — aggregates every file's `FileIndex` into a
//! single structure with pre-built reverse maps.
//!
//! Before Phase J, cross-file queries (`workspace_symbols`,
//! `prepare_type_hierarchy`, `supertypes_of`, `subtypes_of`,
//! `find_implementations`) called `DocumentStore::all_indexes()` on every
//! request. `all_indexes()` takes the host mutex once per file via
//! `get_index_salsa` → `snapshot_query`, so a workspace with 1600 files
//! paid 1600 lock acquisitions per lookup.
//!
//! This query runs once per workspace revision and returns `files`: the flat
//! `(Uri, Arc<FileIndex>)` list every handler used to rebuild by hand, plus
//! `classes_by_lowercase_name` for completion's prefix search.
//!
//! All lookups on the aggregate run in memory against an already-materialised
//! `Arc`; edits invalidate the aggregate through `file_index` dependency
//! tracking as usual.
//!
//! Vocabulary note: `ClassRef` is an internal back-pointer/handle into the
//! index — *not* an LSP reference. A symbol usage in code is a "reference"
//! spelled out (see `navigation/references.rs`). See the crate-root glossary
//! in `lib.rs`.
//!
//! Short-name class lookup and disambiguation (`DocumentStore::
//! resolve_class_ref`/`class_candidates`) and arbitrary-name declaration
//! lookup (`DocumentStore::declaration_candidate_files`/`find_declaration`)
//! no longer have eagerly rebuilt-per-revision maps here. Both narrow
//! candidates via mir's persistent per-file mention cache instead: an edit
//! invalidates only that file's cached mention set, not the whole
//! workspace's. Only `classes_by_lowercase_name` remains eager — prefix
//! search genuinely needs to enumerate every distinct name, which a
//! point-query mention cache can't answer.

use std::collections::HashMap;
use std::sync::Arc;

use tower_lsp_server::ls_types::Uri;

use crate::index::file_index::FileIndex;

/// Back-pointer into `WorkspaceIndexData.files`: `(file_idx, class_idx)` where
/// `class_idx` indexes into `files[file_idx].1.classes`.
#[derive(Debug, Clone, Copy)]
pub struct ClassRef {
    pub file: u32,
    pub class: u32,
}

/// Back-pointer into `WorkspaceIndexData.files`: `(file_idx, function_idx)`
/// where `function_idx` indexes into `files[file_idx].1.functions`.
#[derive(Debug, Clone, Copy)]
pub struct FunctionRef {
    pub file: u32,
    pub function: u32,
}

/// Aggregated workspace-level index. Constructed once per salsa revision by
/// `workspace_index` and held behind an `Arc` for cheap cross-request sharing.
pub struct WorkspaceIndexData {
    pub files: Vec<(Uri, Arc<FileIndex>)>,
    /// `files`' URIs as mir path strings, precomputed once per revision so
    /// `DocumentStore::declaration_candidate_files`/`class_candidates` don't
    /// re-allocate one `Arc<str>` per file on every call.
    pub(crate) file_paths: Vec<Arc<str>>,
    /// `file_paths[i] → i`, for O(1) resolution of a mention-index candidate
    /// path back to its `files`/`file_paths` index (no per-candidate linear
    /// scan or `Uri` round-trip).
    pub(crate) path_to_file_idx: HashMap<Arc<str>, u32>,
    /// One `(lowercase_short_name, ClassRef)` pair per distinct class name,
    /// sorted by the lowercase key. Built once per revision so completion's
    /// prefix search can binary-search a range instead of scanning every
    /// class name (and re-lowercasing it) on every keystroke.
    pub classes_by_lowercase_name: Vec<(Box<str>, ClassRef)>,
    /// Exact-FQN lookup table, keyed by the ASCII-lowercased FQN with any
    /// leading `\\` stripped. This is the primary project-index lookup used
    /// by navigation, hover, diagnostics and the mir `ClassResolver`: no
    /// Composer/PSR-4 map is consulted. Built once per revision.
    pub classes_by_fqn: HashMap<Box<str>, ClassRef>,
    /// Exact-FQN lookup for top-level functions (same key normalization).
    pub functions_by_fqn: HashMap<Box<str>, FunctionRef>,
    /// Name lookup for top-level constants. PHP constants are case-sensitive,
    /// so these keys preserve the declared spelling.
    pub constants_by_name: HashMap<Box<str>, (u32, u32)>,
}

/// Lowercased FQN key without a leading `\\`, matching PHP's
/// case-insensitive class/function name semantics.
pub(crate) fn fqn_lookup_key(fqn: &str) -> String {
    fqn.trim_start_matches('\\').to_ascii_lowercase()
}

/// One entry per distinct class name (first-encountered `ClassRef` wins —
/// matches the old `classes_by_name`-derived construction), for
/// [`WorkspaceIndexData::classes_by_lowercase_name`]'s sorted table. No
/// longer builds a full name→candidates map or a subtype reverse map: every
/// other caller now resolves those via mir's mention index
/// (`DocumentStore::class_candidates`/`resolve_class_ref`/
/// `declaration_candidate_files`) instead of an eagerly rebuilt structure.
pub(crate) fn build_maps(files: &[(Uri, Arc<FileIndex>)]) -> Vec<(Box<str>, ClassRef)> {
    let mut first_by_name: HashMap<Box<str>, ClassRef> = HashMap::new();
    for (file_idx, (_, idx)) in files.iter().enumerate() {
        let file_idx = file_idx as u32;
        for (cls_idx, cls) in idx.classes.iter().enumerate() {
            first_by_name
                .entry(cls.name.as_ref().into())
                .or_insert(ClassRef {
                    file: file_idx,
                    class: cls_idx as u32,
                });
        }
    }
    let mut classes_by_lowercase_name: Vec<(Box<str>, ClassRef)> = first_by_name
        .into_iter()
        .map(|(name, cr)| (name.to_lowercase().into(), cr))
        .collect();
    classes_by_lowercase_name.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    classes_by_lowercase_name
}

/// Exact-FQN maps built once per revision: classes, functions, and constants
/// (`(file, item)` handle pairs).
type FqnMaps = (
    HashMap<Box<str>, ClassRef>,
    HashMap<Box<str>, FunctionRef>,
    HashMap<Box<str>, (u32, u32)>,
);

/// Build the exact-FQN maps (classes, functions, constants) once per revision.
fn build_fqn_maps(files: &[(Uri, Arc<FileIndex>)]) -> FqnMaps {
    let mut classes: HashMap<Box<str>, ClassRef> = HashMap::new();
    let mut functions: HashMap<Box<str>, FunctionRef> = HashMap::new();
    let mut constants: HashMap<Box<str>, (u32, u32)> = HashMap::new();
    for (file_idx, (_, idx)) in files.iter().enumerate() {
        let file_idx = file_idx as u32;
        for (cls_idx, cls) in idx.classes.iter().enumerate() {
            let key: Box<str> = fqn_lookup_key(&cls.fqn).into();
            classes.entry(key).or_insert(ClassRef {
                file: file_idx,
                class: cls_idx as u32,
            });
        }
        for (fn_idx, function) in idx.functions.iter().enumerate() {
            let key: Box<str> = fqn_lookup_key(&function.fqn).into();
            functions.entry(key).or_insert(FunctionRef {
                file: file_idx,
                function: fn_idx as u32,
            });
        }
        for (const_idx, constant) in idx.constants.iter().enumerate() {
            constants
                .entry(constant.clone())
                .or_insert((file_idx, const_idx as u32));
        }
    }
    (classes, functions, constants)
}

impl WorkspaceIndexData {
    /// Resolve a `ClassRef` back to its `(uri, class_def)` pair.
    pub fn at(&self, r: ClassRef) -> Option<(&Uri, &crate::index::file_index::ClassDef)> {
        let (uri, idx) = self.files.get(r.file as usize)?;
        let cls = idx.classes.get(r.class as usize)?;
        Some((uri, cls))
    }

    /// Resolve a `FunctionRef` back to its `(uri, function_def)` pair.
    pub fn function_at(
        &self,
        r: FunctionRef,
    ) -> Option<(&Uri, &crate::index::file_index::FunctionDef)> {
        let (uri, idx) = self.files.get(r.file as usize)?;
        let function = idx.functions.get(r.function as usize)?;
        Some((uri, function))
    }

    /// Look up a class-like by exact FQN (ASCII-case-insensitive, leading `\\`
    /// ignored), without touching mir's loaded-class state.
    pub fn class_by_fqn(&self, fqn: &str) -> Option<ClassRef> {
        let key = fqn_lookup_key(fqn);
        self.classes_by_fqn.get(key.as_str()).copied()
    }

    /// Look up a top-level function by exact FQN.
    pub fn function_by_fqn(&self, fqn: &str) -> Option<FunctionRef> {
        let key = fqn_lookup_key(fqn);
        self.functions_by_fqn.get(key.as_str()).copied()
    }

    /// Look up a top-level constant by its exact declared name.
    pub fn constant_by_name(&self, name: &str) -> Option<(u32, u32)> {
        self.constants_by_name.get(name).copied()
    }

    /// Return the canonical FQN when exactly one workspace class has `name`
    /// as its short name. A duplicate FQN is harmless; distinct FQNs make a
    /// short-name lookup ambiguous.
    ///
    /// This is deliberately a scan rather than another eager reverse map:
    /// short-name disambiguation is only needed by infrequent interactive
    /// operations, whereas completion needs its dedicated sorted index.
    pub fn unique_class_fqn_by_short_name(&self, name: &str) -> Option<&str> {
        let mut candidate = None;
        for (_, index) in &self.files {
            for class in &index.classes {
                if !class.name.eq_ignore_ascii_case(name) {
                    continue;
                }
                match candidate {
                    None => candidate = Some(class.fqn.as_ref()),
                    Some(fqn) if fqn.eq_ignore_ascii_case(&class.fqn) => {}
                    Some(_) => return None,
                }
            }
        }
        candidate
    }

    /// Visit every class-like declaration stored in the aggregate.
    pub fn for_each_class(&self, mut f: impl FnMut(&Uri, &crate::index::file_index::ClassDef)) {
        for (uri, idx) in &self.files {
            for cls in &idx.classes {
                f(uri, cls);
            }
        }
    }

    /// Visit every class-like declaration in the files named by `uris`.
    /// Missing paths are skipped; callers typically source `uris` from mir's
    /// mention or subtype indexes, which are candidate sets rather than proof.
    pub fn for_each_class_in_uris(
        &self,
        uris: &[Uri],
        mut f: impl FnMut(&Uri, &crate::index::file_index::ClassDef),
    ) {
        for uri in uris {
            let Some(&file_idx) = self.path_to_file_idx.get(uri.as_str()) else {
                continue;
            };
            let Some((stored_uri, idx)) = self.files.get(file_idx as usize) else {
                continue;
            };
            for cls in &idx.classes {
                f(stored_uri, cls);
            }
        }
    }

    /// Constructor that builds the reverse maps from an already-materialised
    /// `(Uri, Arc<FileIndex>)` slice. Exposed so callers that don't want to
    /// spin up a full `AnalysisHost` (unit tests of
    /// `find_implementations_from_workspace`, benchmark crates) can exercise
    /// the aggregate-shaped helpers directly. Production code goes through
    /// the `workspace_index` salsa query instead.
    pub fn from_files(files: Vec<(Uri, Arc<FileIndex>)>) -> Self {
        let classes_by_lowercase_name = build_maps(&files);
        let (classes_by_fqn, functions_by_fqn, constants_by_name) = build_fqn_maps(&files);
        let file_paths: Vec<Arc<str>> = files.iter().map(|(u, _)| Arc::from(u.as_str())).collect();
        let path_to_file_idx = file_paths
            .iter()
            .enumerate()
            .map(|(i, p)| (Arc::clone(p), i as u32))
            .collect();
        Self {
            files,
            file_paths,
            path_to_file_idx,
            classes_by_lowercase_name,
            classes_by_fqn,
            functions_by_fqn,
            constants_by_name,
        }
    }
}

/// Arc wrapper for `workspace_index`, which is `#[salsa::tracked(no_eq)]` —
/// every rebuild allocates a fresh `Arc` and salsa never attempts to compare
/// `WorkspaceIndexData` structurally.
#[derive(Clone)]
pub struct WorkspaceIndexArc(pub Arc<WorkspaceIndexData>);
