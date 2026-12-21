//! Go-to-definition on built-in / extension symbols: mir attributes these to
//! compile-time-embedded stub sources under virtual workspace-relative paths
//! (`stubs/redis/Redis.php`), which are not URIs. `to_lsp_location`
//! materializes the exact embedded bytes on demand into the user cache
//! directory (`navigation::stub_materialize`) and hands the client a real
//! `file://` location instead of returning nothing. These tests pin that
//! behavior end-to-end over the LSP wire — the returned range must still
//! name the target token inside the materialized bytes — plus the
//! no-regression side: project-owned symbols keep resolving inside the
//! workspace and `$redis->` completion still lists stub members.
//!
//! The server harness isolates `XDG_CACHE_HOME` (see `common::client`), so
//! materialized stubs land under the test target tmpdir and never touch the
//! developer's real cache.

use super::*;

use serde_json::Value;
use tower_lsp_server::ls_types::Uri;

/// Maps a returned definition Location to the file on disk. Cache paths are
/// plain ASCII, so `Uri::to_file_path` needs no extra percent-decoding.
fn file_of_location(location: &Value) -> std::path::PathBuf {
    let uri_str = location["uri"]
        .as_str()
        .or_else(|| location["targetUri"].as_str())
        .expect("definition result carries a uri");
    let uri = uri_str
        .parse::<Uri>()
        .unwrap_or_else(|_| panic!("definition uri parses: {uri_str:?}"));
    uri.to_file_path()
        .map(|path| path.into_owned())
        .unwrap_or_else(|| panic!("definition uri maps to a file path: {uri_str:?}"))
}

/// Asserts `range` marks exactly `token` on its start line of `content`.
///
/// Lines around PHP declarations are ASCII, so UTF-16 columns and byte
/// offsets coincide and a plain slice is enough.
fn assert_range_marks_token(content: &str, range: &Value, token: &str, what: &str) {
    let start_line = range["start"]["line"].as_u64().unwrap_or(u64::MAX) as usize;
    let start = range["start"]["character"].as_u64().unwrap_or(u64::MAX) as usize;
    let end = range["end"]["character"].as_u64().unwrap_or(u64::MAX) as usize;
    let line_text = content
        .lines()
        .nth(start_line)
        .unwrap_or_else(|| panic!("{what}: range line {start_line} outside target file"));
    assert_eq!(
        &line_text[start..end],
        token,
        "{what}: range must name `{token}`"
    );
}

/// The 0-based index of the first line in `content` containing `needle`.
fn line_of(content: &str, needle: &str) -> usize {
    content
        .lines()
        .position(|line| line.contains(needle))
        .unwrap_or_else(|| panic!("target content lacks a line containing {needle:?}"))
}

async fn open_single_file(src: &str) -> (tempfile::TempDir, TestServer) {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join("main.php"), src).unwrap();
    let mut s = TestServer::with_root(tmp.path()).await;
    s.wait_for_index_ready().await;
    s.open("main.php", src).await;
    (tmp, s)
}

/// `\Redis` members (`set`, `eval`): both jump into the materialized
/// `stubs/redis/Redis.php`, whose bytes declare the target method, whose
/// range names the method token on the declaration line, and which lives in
/// the isolated test cache. A repeat jump reuses the same file.
#[tokio::test]
async fn definition_on_redis_members_materializes_stub() {
    let src =
        "<?php\n$redis = new \\Redis();\n$redis->set('k', 'v');\n$n = $redis->eval('return 1;');\n";
    let (_tmp, mut s) = open_single_file(src).await;

    for (needle, decl, token) in [
        ("->set(", "function set(", "set"),
        ("->eval(", "function eval(", "eval"),
    ] {
        let (_, line, ch) = s.locate("main.php", needle, 0);
        let resp = s.definition("main.php", line, ch).await;
        let result = &resp["result"];
        assert!(
            !result.is_null(),
            "definition on `{needle}` must resolve into the materialized stub, got: {resp}"
        );
        let file = file_of_location(result);
        assert!(
            file.ends_with("stubs/redis/Redis.php"),
            "`{needle}` must point at the redis stub, got: {}",
            file.display()
        );
        assert!(
            file.starts_with(std::path::Path::new(env!("CARGO_TARGET_TMPDIR"))),
            "materialized stub lives in the isolated test cache, got: {}",
            file.display()
        );
        let content = std::fs::read_to_string(&file)
            .unwrap_or_else(|e| panic!("materialized stub readable at {}: {e}", file.display()));
        assert!(
            content.contains(decl),
            "`{needle}` definition target must declare `{decl}`"
        );
        assert_range_marks_token(&content, &result["range"], token, needle);
        assert_eq!(
            result["range"]["start"]["line"]
                .as_u64()
                .unwrap_or(u64::MAX) as usize,
            line_of(&content, decl),
            "`{needle}` range must sit on the `{decl}` line"
        );
    }

    // A second jump lands on the same deterministic path.
    let (_, line, ch) = s.locate("main.php", "->eval(", 0);
    let first = s.definition("main.php", line, ch).await;
    let again = s.definition("main.php", line, ch).await;
    assert_eq!(
        first["result"]["uri"], again["result"]["uri"],
        "repeat jumps reuse the same materialized file"
    );
}

/// Built-in functions `uniqid` and `preg_match` jump into their materialized
/// standard-library stubs with token-accurate ranges on the declaration line.
#[tokio::test]
async fn definition_on_builtin_functions_materializes_stub() {
    let src = "<?php\n$id = uniqid('p');\nif (preg_match('/a/', 'ab', $m) === 1) { echo $m[0]; }\n";
    let (_tmp, mut s) = open_single_file(src).await;

    for needle in ["uniqid(", "preg_match("] {
        let (_, line, ch) = s.locate("main.php", needle, 0);
        let resp = s.definition("main.php", line, ch).await;
        let result = &resp["result"];
        assert!(
            !result.is_null(),
            "definition on `{needle}` must resolve into the materialized stub, got: {resp}"
        );
        let file = file_of_location(result);
        // Extensions live in their own stub dirs (`stubs/standard/`,
        // `stubs/pcre/`, …); only the shared `stubs/` segment is stable.
        assert!(
            file.to_string_lossy().contains("stubs/"),
            "`{needle}` must point into the embedded stubs, got: {}",
            file.display()
        );
        let content = std::fs::read_to_string(&file).unwrap();
        let decl = format!("function {}", needle.trim_end_matches('('));
        assert!(
            content.contains(&decl),
            "`{needle}` definition target must declare `{decl}`"
        );
        assert_range_marks_token(
            &content,
            &result["range"],
            needle.trim_end_matches('('),
            needle,
        );
        assert_eq!(
            result["range"]["start"]["line"]
                .as_u64()
                .unwrap_or(u64::MAX) as usize,
            line_of(&content, &decl),
            "`{needle}` range must sit on its declaration line"
        );
    }
}

/// Project-owned symbols do not regress: a same-file method jump stays in
/// `main.php` and a cross-file function jump stays inside the workspace —
/// neither is hijacked into the stub cache.
#[tokio::test]
async fn definition_on_project_symbols_stays_in_workspace() {
    let tmp = tempfile::tempdir().unwrap();
    let helper = "<?php\nfunction get_redis(): \\Redis { return new \\Redis(); }\n";
    let main = "<?php\nclass Ship {\n    public function tryAcquireShipLock(): bool { return true; }\n    public function run(): bool { return $this->tryAcquireShipLock() && get_redis() instanceof \\Redis; }\n}\n";
    std::fs::write(tmp.path().join("Helper.php"), helper).unwrap();
    std::fs::write(tmp.path().join("main.php"), main).unwrap();
    let mut s = TestServer::with_root(tmp.path()).await;
    s.wait_for_index_ready().await;
    s.open("main.php", main).await;

    // Same-file method call.
    let (_, line, ch) = s.locate("main.php", "->tryAcquireShipLock(", 0);
    let resp = s.definition("main.php", line, ch).await;
    let result = &resp["result"];
    assert!(
        !result.is_null(),
        "same-file method must resolve, got: {resp}"
    );
    assert_eq!(
        result["uri"].as_str().unwrap_or("?"),
        s.uri("main.php"),
        "same-file method jumps within main.php"
    );
    assert_range_marks_token(
        main,
        &result["range"],
        "tryAcquireShipLock",
        "same-file method",
    );
    assert_eq!(
        result["range"]["start"]["line"]
            .as_u64()
            .unwrap_or(u64::MAX) as usize,
        line_of(main, "function tryAcquireShipLock"),
        "range sits on the declaration line"
    );

    // Cross-file function call.
    let (_, line, ch) = s.locate("main.php", "get_redis(", 0);
    let resp = s.definition("main.php", line, ch).await;
    let result = &resp["result"];
    assert!(
        !result.is_null(),
        "cross-file project function must resolve, got: {resp}"
    );
    let file = file_of_location(result);
    assert!(
        file.ends_with("Helper.php"),
        "project function jumps inside the workspace, got: {}",
        file.display()
    );
    let content = std::fs::read_to_string(&file).unwrap();
    assert_range_marks_token(
        &content,
        &result["range"],
        "get_redis",
        "cross-file function",
    );
    assert_eq!(
        result["range"]["start"]["line"]
            .as_u64()
            .unwrap_or(u64::MAX) as usize,
        line_of(&content, "function get_redis"),
        "range sits on the Helper.php declaration line"
    );
}

/// `$redis->` completion still surfaces stub members — the materialization
/// detour in `to_lsp_location` must not disturb mir's completion path.
#[tokio::test]
async fn completion_on_redis_receiver_lists_stub_members() {
    let mut s = TestServer::new().await;
    // No `php -l` on every dev machine; the fixture is trivially well-formed.
    s.validate_syntax(false);
    let out = s
        .check_completion(
            r#"<?php
$redis = new \Redis();
$redis->$0
"#,
        )
        .await;
    let eval_rows: Vec<&str> = out.lines().filter(|l| l.contains("eval")).collect();
    assert!(
        !eval_rows.is_empty(),
        "`$redis->` completion must include the stub member `eval`, got:\n{out}"
    );
}
