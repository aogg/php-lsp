//! Path-driven namespace inference from the project index.
//!
//! File operations (moving/renaming files and generating stubs for new files)
//! must keep working without reading `composer.json`.  The project index
//! already knows every declared class's file path and namespace, so a
//! directory-prefix → namespace-prefix mapping can be derived purely from
//! those declarations: the longest suffix of a file's directory components
//! that matches the suffix of its namespace components is attributed to the
//! namespace, and the remaining directory prefix maps to the remaining
//! namespace prefix.

// Reached only through the server, which is not built for wasm.
#![cfg_attr(target_family = "wasm", allow(dead_code))]

use std::path::Path;

use crate::db::workspace_index::WorkspaceIndexData;

#[derive(Debug, Clone, Default)]
pub(crate) struct PathNamespaceMap {
    /// `(directory prefix as absolute path segments, namespace prefix segments)`.
    entries: Vec<(Vec<String>, Vec<String>)>,
}

impl PathNamespaceMap {
    /// Derive the mapping from every class-like declaration in the workspace
    /// index.
    pub(crate) fn from_workspace_index(wi: &WorkspaceIndexData) -> Self {
        let mut entries: Vec<(Vec<String>, Vec<String>)> = Vec::new();
        for (uri, idx) in &wi.files {
            let Some(path) = uri.to_file_path() else {
                continue;
            };
            let Some(parent) = path.parent() else {
                continue;
            };
            let dir_segs = path_segments(parent);
            for cls in &idx.classes {
                let ns_segs = namespace_segments(&cls.fqn);
                let k = common_suffix_len(&dir_segs, &ns_segs);
                let dir_prefix = dir_segs[..dir_segs.len() - k].to_vec();
                let ns_prefix = ns_segs[..ns_segs.len() - k].to_vec();
                if !entries
                    .iter()
                    .any(|(d, n)| *d == dir_prefix && *n == ns_prefix)
                {
                    entries.push((dir_prefix, ns_prefix));
                }
            }
        }
        // Longest directory prefix first so the most specific mapping wins.
        entries.sort_by(|a, b| b.0.len().cmp(&a.0.len()).then_with(|| a.0.cmp(&b.0)));
        Self { entries }
    }

    /// Infer the namespace for a file located in `dir` (the directory itself
    /// need not exist yet). `Some("")` means the global namespace; `None`
    /// means no project convention could be inferred for that directory.
    pub(crate) fn namespace_for_dir(&self, dir: &Path) -> Option<String> {
        let segs = path_segments(dir);
        let (prefix, ns_prefix) = self
            .entries
            .iter()
            .filter(|(dir_prefix, _)| {
                segs.len() >= dir_prefix.len()
                    && segs
                        .iter()
                        .zip(dir_prefix.iter())
                        .all(|(a, b)| a.eq_ignore_ascii_case(b))
            })
            .max_by_key(|(dir_prefix, _)| dir_prefix.len())?;
        let mut ns = ns_prefix.clone();
        for seg in &segs[prefix.len()..] {
            if !seg.is_empty() {
                ns.push(seg.clone());
            }
        }
        Some(ns.join("\\"))
    }

    /// Infer the namespace for a file path (uses its parent directory).
    pub(crate) fn namespace_for_path(&self, path: &Path) -> Option<String> {
        self.namespace_for_dir(path.parent()?)
    }

    /// Expected class-like FQN for a file path: the inferred namespace plus
    /// the file stem. Used for new/renamed file paths that have no declaration
    /// in the index yet.
    pub(crate) fn fqn_for_new_path(&self, path: &Path) -> Option<String> {
        let ns = self.namespace_for_path(path)?;
        let stem = file_stem(path)?;
        Some(if ns.is_empty() {
            stem
        } else {
            format!("{ns}\\{stem}")
        })
    }
}

fn path_segments(path: &Path) -> Vec<String> {
    path.components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .filter(|s| !s.is_empty() && s != "." && s != "/")
        .collect()
}

fn namespace_segments(fqn: &str) -> Vec<String> {
    let fqn = fqn.trim_start_matches('\\');
    match fqn.rsplit_once('\\') {
        Some((ns, _)) => ns
            .split('\\')
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect(),
        None => Vec::new(),
    }
}

fn common_suffix_len(a: &[String], b: &[String]) -> usize {
    a.iter()
        .rev()
        .zip(b.iter().rev())
        .take_while(|(x, y)| x.eq_ignore_ascii_case(y))
        .count()
}

fn file_stem(path: &Path) -> Option<String> {
    path.file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// Find the class-like declared by `uri` whose short name matches the file
/// stem, else the first class-like declared in that file.
pub(crate) fn primary_class_in_uri<'a>(
    wi: &'a WorkspaceIndexData,
    uri: &str,
) -> Option<(
    &'a tower_lsp_server::ls_types::Uri,
    &'a crate::index::file_index::ClassDef,
)> {
    let &file_idx = wi.path_to_file_idx.get(uri)?;
    let (stored_uri, idx) = wi.files.get(file_idx as usize)?;
    let stem = uri
        .rsplit('/')
        .next()
        .and_then(|name| name.split('.').next());
    let class = stem
        .and_then(|stem| {
            idx.classes
                .iter()
                .find(|c| c.name.eq_ignore_ascii_case(stem))
        })
        .or_else(|| idx.classes.first())?;
    Some((stored_uri, class))
}

/// Best FQN for an existing indexed file URI (see [`primary_class_in_uri`]).
pub(crate) fn file_fqn_for_uri(wi: &WorkspaceIndexData, uri: &str) -> Option<String> {
    primary_class_in_uri(wi, uri).map(|(_, cls)| cls.fqn.trim_start_matches('\\').to_string())
}

/// All class-like FQNs declared by a file URI.
pub(crate) fn class_fqns_in_uri(wi: &WorkspaceIndexData, uri: &str) -> Vec<String> {
    let Some(&file_idx) = wi.path_to_file_idx.get(uri) else {
        return Vec::new();
    };
    let Some((_, idx)) = wi.files.get(file_idx as usize) else {
        return Vec::new();
    };
    idx.classes
        .iter()
        .map(|c| c.fqn.trim_start_matches('\\').to_string())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::str::FromStr;
    use std::sync::Arc;
    use tower_lsp_server::ls_types::Uri;

    use crate::index::file_index::FileIndex;

    /// Build a `file:` URI from a synthetic POSIX-style snapshot path
    /// **without touching the filesystem**. Wire-form parsing plus the
    /// `/C:/` snapshot prefix dodge two Windows portability traps:
    /// - Construction parses the `file:` string directly instead of going
    ///   through `Uri::from_file_path`: that constructor canonicalizes any
    ///   path it does not see as OS-absolute, and on Windows a drive-less
    ///   `/proj/...` path is *not* absolute (no drive letter) and exists
    ///   nowhere, so it returns `None` before any assertion runs.
    /// - `PathNamespaceMap::from_workspace_index` derives directories via
    ///   `Uri::to_file_path`, which on Windows only yields a usable drive
    ///   path for `file:///C:/...`; a drive-less `file:///proj/...` fails it
    ///   and the map silently comes out empty.
    ///
    /// The lookup side must mirror the map side component-for-component —
    /// see [`lookup_path`] for the remaining half.
    fn file_uri(path: &str) -> Uri {
        Uri::from_str(&format!("file://{path}")).unwrap()
    }

    /// Build the lookup `Path` for a snapshot path. On Windows the map side
    /// derives its directory segments from the drive path `Uri::to_file_path`
    /// returns for `file:///C:/...` (`C:\proj\...`, whose components are
    /// `Prefix("C:")`, `RootDir("\")`, ...), and `path_segments` keeps that
    /// `RootDir` because it only filters the `/` spelling. A `/C:/proj/...`
    /// lookup parses to a plain `RootDir("/")` there, which IS filtered, so
    /// the two segment lists can never line up. Feeding the drive form on
    /// Windows (`C:/proj/...` — forward slashes parse fine on Windows)
    /// reproduces the map side's exact component order, while unix keeps the
    /// POSIX spelling `to_file_path` already returns unchanged.
    #[cfg(windows)]
    fn lookup_path(snapshot: &str) -> std::path::PathBuf {
        std::path::PathBuf::from(&snapshot[1..]) // "/C:/proj/..." -> "C:/proj/..."
    }

    #[cfg(not(windows))]
    fn lookup_path(snapshot: &str) -> std::path::PathBuf {
        std::path::PathBuf::from(snapshot)
    }

    fn wi_with(files: &[(&str, &str)]) -> WorkspaceIndexData {
        let entries = files
            .iter()
            .map(|(path, src)| (file_uri(path), Arc::new(FileIndex::from_source(path, src))))
            .collect();
        WorkspaceIndexData::from_files(entries)
    }

    #[test]
    fn maps_src_model_to_app_namespace_from_declarations() {
        let wi = wi_with(&[
            (
                "/C:/proj/src/Model/User.php",
                "<?php\nnamespace App\\Model;\nclass User {}\n",
            ),
            (
                "/C:/proj/src/Service/Registry.php",
                "<?php\nnamespace App\\Service;\nclass Registry {}\n",
            ),
        ]);
        let map = PathNamespaceMap::from_workspace_index(&wi);
        assert_eq!(
            map.namespace_for_path(&lookup_path("/C:/proj/src/Model/Product.php")),
            Some("App\\Model".to_string())
        );
        assert_eq!(
            map.namespace_for_path(&lookup_path("/C:/proj/src/Alpha.php")),
            Some("App".to_string())
        );
        assert_eq!(
            map.fqn_for_new_path(&lookup_path("/C:/proj/src/Model/Product.php")),
            Some("App\\Model\\Product".to_string())
        );
        assert_eq!(
            map.namespace_for_path(&lookup_path("/C:/proj/scripts/bootstrap.php")),
            None
        );
    }

    #[test]
    fn maps_framework_style_directory_prefix() {
        let wi = wi_with(&[(
            "/C:/proj/application/common/controller/Backend.php",
            "<?php\nnamespace app\\common\\controller;\nclass Backend {}\n",
        )]);
        let map = PathNamespaceMap::from_workspace_index(&wi);
        assert_eq!(
            map.namespace_for_path(&lookup_path(
                "/C:/proj/application/admin/controller/NewController.php"
            )),
            Some("app\\admin\\controller".to_string())
        );
    }

    #[test]
    fn global_namespace_directory_maps_to_empty_namespace() {
        let wi = wi_with(&[("/C:/proj/lib/Base.php", "<?php\nclass Base {}\n")]);
        let map = PathNamespaceMap::from_workspace_index(&wi);
        assert_eq!(
            map.namespace_for_path(&lookup_path("/C:/proj/lib/User.php")),
            Some(String::new())
        );
        assert_eq!(
            map.fqn_for_new_path(&lookup_path("/C:/proj/lib/User.php")),
            Some("User".to_string())
        );
    }
}
