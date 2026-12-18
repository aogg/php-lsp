//! Find-references for docblock `@method` virtual methods (the facade /
//! `__callStatic` pattern — ThinkPHP's `Db::name(...)`).
//!
//! The declaration-side cursor sits on the `@method` tag's method name, which
//! has no real declaration for mir to key postings on, so the reference set
//! comes from `docblock_method_refs`' workspace scan: `Owner::name(...)`
//! static call sites whose class side resolves to the host class through each
//! file's own `use` imports and namespace. Strings, comments and dynamic
//! `->name(` calls must not count; the usage-side cursor (on `name` inside
//! `Db::name(`) must find the same set, declaration line included per
//! `includeDeclaration`.

use super::*;

use expect_test::expect;
use serde_json::json;

const DB_PHP: &str = r#"<?php
namespace think;

/**
 * Class Db
 * @method static Query name(string $name) 指定数据表（不含前缀）
 * @method static void startTrans() 启动事务
 */
class Db
{
    public static function real(): void {}
}
"#;

const CALLER_USE_PHP: &str = r#"<?php
namespace app;

use think\Db;

Db::name('user');
Db::where('id', 1);
"#;

async fn virtual_method_workspace() -> (tempfile::TempDir, TestServer) {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("Db.php"), DB_PHP).unwrap();
    std::fs::write(dir.path().join("caller_use.php"), CALLER_USE_PHP).unwrap();
    std::fs::write(
        dir.path().join("caller_fq.php"),
        r#"<?php
namespace app;

\think\Db::name('log');
"#,
    )
    .unwrap();
    std::fs::write(
        dir.path().join("caller_alias.php"),
        r#"<?php
namespace app;

use think\Db as DB;

DB::name('goods');
"#,
    )
    .unwrap();
    std::fs::write(
        dir.path().join("caller_group.php"),
        r#"<?php
namespace app;

use think\{Db, Model};

Db::name('order');
"#,
    )
    .unwrap();
    std::fs::write(
        dir.path().join("caller_same_ns.php"),
        r#"<?php
namespace think;

Db::name('inside');
"#,
    )
    .unwrap();
    std::fs::write(
        dir.path().join("caller_return.php"),
        r#"<?php
namespace app;

use think\Db;

function via_return() {
    return \think\Db::name('r1');
}
function via_return_short() {
    return Db::name('r2');
}
"#,
    )
    .unwrap();
    std::fs::write(
        dir.path().join("noise.php"),
        r#"<?php
namespace app;

$s = 'Db::name(fake)';
$t = "Db::name(str)";
// Db::name(commented)
/* Db::name(block) */
$other->name('dyn');
Db::query('x');
"#,
    )
    .unwrap();
    let mut server = TestServer::with_root(dir.path()).await;
    server.wait_for_index_ready().await;
    (dir, server)
}

/// Cursor on the docblock `@method` tag's `name` (line 5, char 24): every
/// static call form registers once, exactly at the method-name token;
/// strings, comments and dynamic member calls don't.
/// `includeDeclaration=false` excludes the tag line, `true` includes it.
#[tokio::test]
async fn references_from_virtual_method_decl_scan_all_static_call_forms() {
    let (_dir, mut server) = virtual_method_workspace().await;
    server.open("Db.php", DB_PHP).await;

    let resp = server.references("Db.php", 5, 24, false).await;
    assert!(resp["error"].is_null(), "references errored: {resp:?}");
    let out = render_locations(&resp, &server.uri(""));
    expect![[r#"
        caller_alias.php:5:4-5:8
        caller_fq.php:3:11-3:15
        caller_group.php:5:4-5:8
        caller_return.php:6:22-6:26
        caller_return.php:9:15-9:19
        caller_same_ns.php:3:4-3:8
        caller_use.php:5:4-5:8"#]]
    .assert_eq(&out);

    let resp = server.references("Db.php", 5, 24, true).await;
    assert!(resp["error"].is_null(), "references errored: {resp:?}");
    let out = render_locations(&resp, &server.uri(""));
    expect![[r#"
        Db.php:5:24-5:28
        caller_alias.php:5:4-5:8
        caller_fq.php:3:11-3:15
        caller_group.php:5:4-5:8
        caller_return.php:6:22-6:26
        caller_return.php:9:15-9:19
        caller_same_ns.php:3:4-3:8
        caller_use.php:5:4-5:8"#]]
    .assert_eq(&out);
}

/// Cursor on the call site (`name` inside `Db::name('user')`, line 5 char 4)
/// resolves to the same virtual method: the full call-site set comes back,
/// plus the declaration tag line when `includeDeclaration` is set — the
/// declaration convention of the ordinary (mir posting) pipeline.
#[tokio::test]
async fn references_from_usage_site_of_virtual_method_find_decl_and_calls() {
    let (_dir, mut server) = virtual_method_workspace().await;
    server.open("caller_use.php", CALLER_USE_PHP).await;

    let resp = server.references("caller_use.php", 5, 4, true).await;
    assert!(resp["error"].is_null(), "references errored: {resp:?}");
    let out = render_locations(&resp, &server.uri(""));
    // The fully-analyzed workspace answers from mir's virtual-method postings,
    // whose declaration row carries the precise `name` token range; when mir's
    // postings are missing (the `Db.php` file state this feature targets), the
    // shared virtual-method resolver answers instead with the same precise
    // tag-token range. Either way the reference set is the same call sites
    // plus the declaration.
    expect![[r#"
        Db.php:5:24-5:28
        caller_alias.php:5:4-5:8
        caller_fq.php:3:11-3:15
        caller_group.php:5:4-5:8
        caller_return.php:6:22-6:26
        caller_return.php:9:15-9:19
        caller_same_ns.php:3:4-3:8
        caller_use.php:5:4-5:8"#]]
    .assert_eq(&out);

    let resp = server.references("caller_use.php", 5, 4, false).await;
    assert!(resp["error"].is_null(), "references errored: {resp:?}");
    let out = render_locations(&resp, &server.uri(""));
    expect![[r#"
        caller_alias.php:5:4-5:8
        caller_fq.php:3:11-3:15
        caller_group.php:5:4-5:8
        caller_return.php:6:22-6:26
        caller_return.php:9:15-9:19
        caller_same_ns.php:3:4-3:8
        caller_use.php:5:4-5:8"#]]
    .assert_eq(&out);
}

/// A client-supplied `partialResultToken` must not skip the workspace scan /
/// exact declaration merge: the final response still carries the same full
/// virtual-method reference set.
#[tokio::test]
async fn references_from_usage_with_partial_result_token_keep_virtual_scan() {
    let (_dir, mut server) = virtual_method_workspace().await;
    server.open("caller_use.php", CALLER_USE_PHP).await;

    let params = json!({
        "textDocument": { "uri": server.uri("caller_use.php") },
        "position": { "line": 5, "character": 4 },
        "context": { "includeDeclaration": true },
        "partialResultToken": "docblock-method-refs",
    });
    let (resp, _progress) = server
        .client()
        .request_capturing_notifications("textDocument/references", params, "$/progress")
        .await;
    assert!(resp["error"].is_null(), "references errored: {resp:?}");
    let out = render_locations(&resp, &server.uri(""));
    expect![[r#"
        Db.php:5:24-5:28
        caller_alias.php:5:4-5:8
        caller_fq.php:3:11-3:15
        caller_group.php:5:4-5:8
        caller_return.php:6:22-6:26
        caller_return.php:9:15-9:19
        caller_same_ns.php:3:4-3:8
        caller_use.php:5:4-5:8"#]]
    .assert_eq(&out);
}

/// A second virtual method on the same docblock is independent: `startTrans`
/// finds its own calls and its own tag line.
#[tokio::test]
async fn references_resolve_per_virtual_method_not_per_docblock() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("Db.php"), DB_PHP).unwrap();
    std::fs::write(
        dir.path().join("tx.php"),
        r#"<?php
namespace app;

use think\Db;

Db::startTrans();
Db::name('still-name');
"#,
    )
    .unwrap();
    let mut server = TestServer::with_root(dir.path()).await;
    server.wait_for_index_ready().await;
    server.open("Db.php", DB_PHP).await;

    // `startTrans` on line 6, char 23 (after ` * @method static void `).
    let resp = server.references("Db.php", 6, 23, true).await;
    assert!(resp["error"].is_null(), "references errored: {resp:?}");
    let out = render_locations(&resp, &server.uri(""));
    expect![[r#"
        Db.php:6:23-6:33
        tx.php:5:4-5:14"#]]
    .assert_eq(&out);
}

/// Control: a real static method on the same class keeps its ordinary
/// (mir posting) reference pipeline — the virtual scan must not interfere.
#[tokio::test]
async fn references_on_real_static_method_keep_ordinary_pipeline() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("Db.php"), DB_PHP).unwrap();
    std::fs::write(
        dir.path().join("real_calls.php"),
        r#"<?php
namespace app;

use think\Db;

Db::real();
"#,
    )
    .unwrap();
    let mut server = TestServer::with_root(dir.path()).await;
    server.wait_for_index_ready().await;
    server.open("Db.php", DB_PHP).await;

    // `real` on line 10, char 28 (`    public static function real...`).
    let resp = server.references("Db.php", 10, 28, false).await;
    assert!(resp["error"].is_null(), "references errored: {resp:?}");
    let out = render_locations(&resp, &server.uri(""));
    expect!["real_calls.php:5:4-5:8"].assert_eq(&out);
}
