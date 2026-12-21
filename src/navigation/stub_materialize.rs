//! Materialize mir's embedded PHP stubs onto disk so go-to-definition can
//! hand any client a real `file://` location.
//!
//! mir attributes built-in symbols (`\Redis::eval`, `uniqid`, …) to
//! compile-time-embedded stub sources under virtual workspace-relative paths
//! like `stubs/redis/Redis.php`. Those strings are not URIs — parsing them as
//! one fails, so definition on built-in symbols used to return nothing and
//! the handler chain fell through to unrelated same-name declarations.
//! Rather than teaching clients about virtual documents, the stub's exact
//! embedded source is written into the user cache directory on first use and
//! that file's location is returned. The bytes are identical to what mir
//! analyzed, so mir's ranges apply unchanged.
//!
//! Layout mirrors the index cache (`index::cache`):
//! `<cache>/php-lsp/<schema-version>/stubs/<stub-stamp>/<virtual path>`.
//! The stamp is a hash over the embedded stub set, so a build whose stubs
//! changed materializes fresh files instead of serving stale ones, and a
//! php-lsp version bump moves to a new schema directory that the existing
//! cache pruner eventually cleans up. The directory may be pruned while
//! idle — every definition request materializes on demand, so a pruned file
//! is simply rewritten at the same deterministic path on the next jump.

use std::collections::HashMap;
use std::io;
use std::path::PathBuf;
use std::sync::LazyLock;
use std::sync::atomic::{AtomicU64, Ordering};

/// Embedded stub sources by virtual path (`stubs/redis/Redis.php` → source).
fn stub_sources() -> &'static HashMap<&'static str, &'static str> {
    static SOURCES: LazyLock<HashMap<&'static str, &'static str>> = LazyLock::new(|| {
        mir_analyzer::stub_files()
            .iter()
            .copied()
            .collect::<HashMap<_, _>>()
    });
    &SOURCES
}

/// Hash over the whole embedded stub set — namespaces the on-disk directory.
fn stub_stamp() -> &'static str {
    static STAMP: LazyLock<String> = LazyLock::new(|| {
        let mut hasher = blake3::Hasher::new();
        for (path, content) in mir_analyzer::stub_files() {
            hasher.update(path.as_bytes());
            hasher.update(b"\0");
            hasher.update(content.as_bytes());
            hasher.update(b"\0");
        }
        let hex = hasher.finalize().to_hex();
        hex.as_str()[..16].to_string()
    });
    &STAMP
}

/// Shared with the index cache's per-version namespace so a php-lsp update
/// starts a fresh stub directory that the existing cache pruner cleans up
/// with the rest of that version's cache. Both layouts rotate through the
/// one `index::CACHE_SCHEMA_VERSION` literal, so they can never drift apart.
fn schema_version() -> &'static str {
    crate::index::CACHE_SCHEMA_VERSION
}

/// The stub source embedded in this binary for a virtual path.
pub(crate) fn stub_source(virtual_path: &str) -> Option<&'static str> {
    stub_sources().get(virtual_path).copied()
}

/// Materializes the stub `virtual_path` into the user cache directory and
/// returns the materialized file's path. `None` (logged) when the path isn't
/// an embedded stub or the platform has no usable cache directory /
/// the write fails — go-to-definition then behaves as before this existed.
pub(crate) fn materialize(virtual_path: &str) -> Option<PathBuf> {
    let source = stub_source(virtual_path)?;
    let root = cache_root()?;
    match materialize_into(&root, virtual_path, source) {
        Ok(path) => Some(path),
        Err(error) => {
            tracing::warn!(
                "stub materialization failed for {virtual_path:?} under {}: {error}",
                root.display()
            );
            None
        }
    }
}

/// Directory holding the materialized stubs for this build's stub set.
fn cache_root() -> Option<PathBuf> {
    Some(
        crate::index::cache_base_dir()?
            .join("php-lsp")
            .join(schema_version())
            .join("stubs")
            .join(stub_stamp()),
    )
}

/// Writes `source` to `<root>/<virtual path>` if not already there, and
/// returns the materialized path. The write is atomic (unique sibling temp
/// file + rename) so concurrent php-lsp processes materializing the same
/// stub can never expose partial content, and a failed attempt leaves any
/// previous file untouched.
fn materialize_into(root: &std::path::Path, virtual_path: &str, source: &str) -> io::Result<PathBuf> {
    let target = root.join(virtual_path);
    if std::fs::read_to_string(&target).is_ok_and(|existing| existing == source) {
        return Ok(target);
    }
    let parent = target.parent().ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "stub path has no parent directory")
    })?;
    std::fs::create_dir_all(parent)?;
    let name = target
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "stub path has no file name"))?
        .to_string_lossy();
    static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);
    let temp = parent.join(format!(
        ".{name}.{}.{}.tmp",
        std::process::id(),
        TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::write(&temp, source)?;
    match std::fs::rename(&temp, &target) {
        Ok(()) => Ok(target),
        Err(error) => {
            let _ = std::fs::remove_file(&temp);
            Err(error)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn any_stub_path() -> (&'static str, &'static str) {
        mir_analyzer::stub_files()
            .first()
            .copied()
            .expect("the binary embeds at least one stub")
    }

    #[test]
    fn stub_source_looks_up_embedded_paths() {
        let (path, content) = any_stub_path();
        assert_eq!(stub_source(path), Some(content));
        assert_eq!(stub_source("not-a-stub/Path.php"), None);
    }

    #[test]
    fn materialize_writes_embedded_content_atomically() {
        let root = TempDir::new().unwrap();
        let (path, content) = any_stub_path();
        let materialized = materialize_into(root.path(), path, content).unwrap();
        assert_eq!(
            materialized,
            root.path().join(path),
            "materialized under the root, keeping the virtual path layout"
        );
        assert_eq!(std::fs::read_to_string(&materialized).unwrap(), content);
        // Re-materializing is a no-op (content already matches).
        materialize_into(root.path(), path, content).unwrap();
        assert_eq!(std::fs::read_to_string(&materialized).unwrap(), content);
        // No temp siblings left behind.
        let parent = materialized.parent().unwrap();
        let leftovers: Vec<_> = std::fs::read_dir(parent)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name.ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "temp files leaked: {leftovers:?}");
    }

    #[test]
    fn materialize_overwrites_divergent_content() {
        let root = TempDir::new().unwrap();
        let (path, content) = any_stub_path();
        let target = root.path().join(path);
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
        std::fs::write(&target, "<?php // tampered\n").unwrap();
        materialize_into(root.path(), path, content).unwrap();
        assert_eq!(std::fs::read_to_string(&target).unwrap(), content);
    }

    #[test]
    fn stamp_is_stable_and_sixteen_hex_chars() {
        assert_eq!(stub_stamp().len(), 16);
        assert!(stub_stamp().chars().all(|c| c.is_ascii_hexdigit()));
        // Second call resolves the same LazyLock value.
        assert_eq!(stub_stamp(), stub_stamp());
    }
}
