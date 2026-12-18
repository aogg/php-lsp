//! Full-project project-index behavior: no composer.json / PSR-4 / framework
//! markers are required. Every configured PHP file under the workspace root is
//! indexed (root, subdirectories, vendor-like directories, .gitignore'd
//! directories, non-metadata hidden directories), while VCS/IDE metadata
//! directories stay skipped. Navigation resolves class-body trait uses
//! (`use \app\...`, `use app\...`, imported short name, same-namespace short
//! name) and FQN new/static/type-hint references through the project index.

use super::*;

use expect_test::expect;
use serde_json::json;
use std::path::Path;

fn copy_dir_all(src: &Path, dst: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let from = entry.path();
        let to = dst.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_dir_all(&from, &to)?;
        } else {
            std::fs::copy(&from, &to)?;
        }
    }
    Ok(())
}

fn demo_fixture_path() -> std::path::PathBuf {
    std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/project-index-demo")
}

/// Build a temp workspace from the demo fixture and add VCS metadata dirs
/// (with PHP files inside) that the scan must skip.
fn prepare_demo_workspace(extra_composer: Option<&str>) -> tempfile::TempDir {
    let tmp = tempfile::tempdir().expect("tempdir");
    copy_dir_all(&demo_fixture_path(), tmp.path()).expect("copy demo fixture");
    // Written at runtime so the fixture directory itself can be committed
    // without git ignoring its deliberately "gitignored" source trees.
    std::fs::write(
        tmp.path().join(".gitignore"),
        "ignored-src/\nvendor-like/\n",
    )
    .unwrap();
    std::fs::create_dir_all(tmp.path().join(".git/objects")).unwrap();
    std::fs::write(
        tmp.path().join(".git/objects/GitNoise.php"),
        "<?php\nnamespace Demo\\Metadata;\nclass GitNoise {}\n",
    )
    .unwrap();
    if let Some(composer) = extra_composer {
        std::fs::write(tmp.path().join("composer.json"), composer).unwrap();
    }
    tmp
}

async fn start_server(extra_composer: Option<&str>) -> (tempfile::TempDir, TestServer) {
    let tmp = prepare_demo_workspace(extra_composer);
    let mut server = TestServer::with_root(tmp.path()).await;
    server.wait_for_index_ready().await;
    (tmp, server)
}

async fn open_file(server: &mut TestServer, path: &str) {
    let (text, _, _) = server.locate(path, "<?php", 0);
    server.open(path, &text).await;
}

fn char_in_line(server: &TestServer, path: &str, needle: &str, offset: usize) -> (u32, u32) {
    let (_, line, ch) = server.locate(path, needle, 0);
    (line, ch + offset as u32)
}

#[tokio::test]
async fn full_project_index_scans_every_php_source_dir_and_skips_metadata() {
    let (_tmp, mut server) = start_server(None).await;
    // Workspace symbols cover root, normal subdir, vendor-like, gitignored,
    // and ordinary hidden source dirs.
    for (query, file) in [
        ("Base", "base.php"),
        ("Child", "plain/Child.php"),
        ("Lib", "vendor-like/Acme/VendorLike.php"),
        ("Cache", "ignored-src/Cache.php"),
        ("HiddenThing", ".custom/HiddenThing.php"),
    ] {
        let out = server.snapshot_workspace_symbols(query).await;
        assert!(
            out.contains(file),
            "class {query} in {file} must be indexed; got:\n{out}"
        );
    }
    expect!["<no symbols>"].assert_eq(&server.snapshot_workspace_symbols("Noise").await);
    expect!["<no symbols>"].assert_eq(&server.snapshot_workspace_symbols("GitNoise").await);
}

#[tokio::test]
async fn class_body_trait_uses_resolve_to_the_trait_file() {
    let (_tmp, mut server) = start_server(None).await;
    for (path, marker, offset) in [
        ("consumers/SlashConsumer.php", "DemoTrait;", 2usize),
        ("consumers/PlainConsumer.php", "DemoTrait;", 2usize),
        ("consumers/ImportedConsumer.php", "DemoTrait;", 2usize),
        ("consumers/SameNsConsumer.php", "DemoTrait;", 2usize),
    ] {
        open_file(&mut server, path).await;
        let (line, ch) = char_in_line(&server, path, marker, offset);
        let resp = server.definition(path, line, ch).await;
        assert!(
            resp["error"].is_null(),
            "definition error at {path}: {resp:?}"
        );
        expect!["traits/DemoTrait.php:3:6-3:15"]
            .assert_eq(&render_locations(&resp, &server.uri("")));
        let decl = server.declaration(path, line, ch).await;
        expect!["traits/DemoTrait.php:3:6-3:15"]
            .assert_eq(&render_locations(&decl, &server.uri("")));
    }
}

#[tokio::test]
async fn fqn_new_static_and_type_hint_resolve_without_composer() {
    let (_tmp, mut server) = start_server(None).await;
    open_file(&mut server, "fqn.php").await;
    // type hint `\Demo\Base $base`
    let (line, ch) = char_in_line(&server, "fqn.php", "\\Demo\\Base $base", 7);
    let def = server.definition("fqn.php", line, ch).await;
    expect!["base.php:3:6-3:10"].assert_eq(&render_locations(&def, &server.uri("")));
    // `new \Demo\Base()`
    let (line, ch) = char_in_line(&server, "fqn.php", "new \\Demo\\Base()", 8);
    let def = server.definition("fqn.php", line, ch).await;
    expect!["base.php:3:6-3:10"].assert_eq(&render_locations(&def, &server.uri("")));
    // `\Demo\Base::name()`
    let (line, ch) = char_in_line(&server, "fqn.php", "\\Demo\\Base::name", 7);
    let def = server.definition("fqn.php", line, ch).await;
    expect!["base.php:3:6-3:10"].assert_eq(&render_locations(&def, &server.uri("")));
}

#[tokio::test]
async fn hover_completion_references_type_hierarchy_and_symbols_share_the_index() {
    let (_tmp, mut server) = start_server(None).await;

    // Hover on a class-body qualified trait use reports the trait signature
    // (not the top-level `use` import line's header echo).
    open_file(&mut server, "consumers/SlashConsumer.php").await;
    open_file(&mut server, "traits/DemoTrait.php").await;
    let (line, ch) = char_in_line(&server, "consumers/SlashConsumer.php", "DemoTrait;", 2);
    let hover = server.hover("consumers/SlashConsumer.php", line, ch).await;
    assert!(
        render_hover(&hover).contains("trait DemoTrait"),
        "expected trait hover from project index, got: {hover:?}"
    );

    // Completion sees classes from gitignored/vendor-like dirs.
    let (text, line, ch) = server.locate("completion-caller.php", "Ca", 0);
    server.open("completion-caller.php", &text).await;
    let items = server
        .completion("completion-caller.php", line, ch + 2)
        .await;
    let rendered = crate::common::render_completion_ordered(&items);
    assert!(
        rendered.contains("Cache"),
        "completion must include the gitignored-dir class, got:\n{rendered}"
    );

    // References on DemoTrait include every class-body trait use site.
    let (line, ch) = char_in_line(&server, "traits/DemoTrait.php", "DemoTrait", 2);
    let refs = server
        .references("traits/DemoTrait.php", line, ch, true)
        .await;
    let rendered = render_locations(&refs, &server.uri(""));
    for site in [
        "traits/DemoTrait.php:3:6-3:15",
        "consumers/SlashConsumer.php:5:8-5:36",
        "consumers/PlainConsumer.php:3:8-3:35",
        "consumers/ImportedConsumer.php:7:8-7:17",
        "consumers/SameNsConsumer.php:5:8-5:17",
    ] {
        assert!(
            rendered.contains(site),
            "references must include {site}; got:\n{rendered}"
        );
    }

    // Type hierarchy: Child extends Base, implements Contract, uses Mixin.
    open_file(&mut server, "plain/Child.php").await;
    let (line, ch) = char_in_line(&server, "plain/Child.php", "class Child", 6);
    let prep = server
        .prepare_type_hierarchy("plain/Child.php", line, ch)
        .await;
    let item = prep["result"][0].clone();
    let supers = server.supertypes(item).await;
    let rendered = crate::common::render::render_type_hierarchy(&supers, &server.uri(""));
    for expected in [
        "Base (Class) @ base.php:3",
        "Contract (Interface) @ contract.php:3",
        "Mixin (Class) @ trait-mix.php:3",
    ] {
        assert!(
            rendered.contains(expected),
            "supertypes must include {expected}; got:\n{rendered}"
        );
    }
}

#[tokio::test]
async fn composer_json_without_mapping_behaves_like_no_composer() {
    let (_tmp_a, mut plain) = start_server(None).await;
    let (_tmp_b, mut with_composer) =
        start_server(Some(r#"{"name":"demo/no-mapping","require":{}}"#)).await;

    for (path, marker, offset) in [
        ("consumers/SlashConsumer.php", "DemoTrait;", 2usize),
        ("consumers/PlainConsumer.php", "DemoTrait;", 2usize),
        ("consumers/ImportedConsumer.php", "DemoTrait;", 2usize),
        ("consumers/SameNsConsumer.php", "DemoTrait;", 2usize),
    ] {
        open_file(&mut plain, path).await;
        open_file(&mut with_composer, path).await;
        let (line_a, ch_a) = char_in_line(&plain, path, marker, offset);
        let (line_b, ch_b) = char_in_line(&with_composer, path, marker, offset);
        let out_a = render_locations(&plain.definition(path, line_a, ch_a).await, &plain.uri(""));
        let out_b = render_locations(
            &with_composer.definition(path, line_b, ch_b).await,
            &with_composer.uri(""),
        );
        expect!["traits/DemoTrait.php:3:6-3:15"].assert_eq(&out_a);
        assert_eq!(
            out_a, out_b,
            "composer without mapping must not change behavior"
        );
    }
    let symbols_a = plain.snapshot_workspace_symbols("Lib").await;
    let symbols_b = with_composer.snapshot_workspace_symbols("Lib").await;
    assert!(symbols_a.contains("vendor-like/Acme/VendorLike.php"));
    assert_eq!(symbols_a, symbols_b);
}

#[tokio::test]
async fn scan_policy_cache_signature_invalidates_on_config_change() {
    let workspace = prepare_demo_workspace(None);
    let cache_dir = tempfile::tempdir().unwrap();
    let base_opts = json!({
        "cachePath": cache_dir.path().to_str().unwrap(),
        "diagnostics": {"enabled": false},
    });

    // First launch populates cache; second launch same options warm-starts.
    {
        let mut s = TestServer::with_root_and_options(workspace.path(), base_opts.clone()).await;
        s.wait_for_index_ready().await;
        expect!["Class       Cache @ ignored-src/Cache.php:3 in Demo\\Ignored"]
            .assert_eq(&s.snapshot_workspace_symbols("Cache").await);
    }
    let manifest = cache_dir.path().join("index-manifest.json");
    assert!(
        manifest.is_file(),
        "scan signature manifest must be written"
    );
    let signature_before = std::fs::read_to_string(&manifest).unwrap();

    // Second launch with a different exclude policy changes the signature and
    // clears the cached index so the new scope is reflected.
    let mut excluded_opts = base_opts;
    excluded_opts["excludePaths"] = json!(["ignored-src/"]);
    {
        let mut s = TestServer::with_root_and_options(workspace.path(), excluded_opts).await;
        s.wait_for_index_ready().await;
        expect!["<no symbols>"].assert_eq(&s.snapshot_workspace_symbols("Cache").await);
        expect!["Class       Base @ base.php:3 in Demo"]
            .assert_eq(&s.snapshot_workspace_symbols("Base").await);
    }
    let signature_after = std::fs::read_to_string(&manifest).unwrap();
    assert_ne!(signature_before, signature_after);
}

#[tokio::test]
async fn created_and_deleted_files_update_project_index() {
    let tmp = prepare_demo_workspace(None);
    let mut s = TestServer::with_root(tmp.path()).await;
    s.wait_for_index_ready().await;

    std::fs::write(
        tmp.path().join("ignored-src/NewThing.php"),
        "<?php\nnamespace Demo\\Ignored;\nclass NewThing {}\n",
    )
    .unwrap();
    let new_uri = s.uri("ignored-src/NewThing.php");
    s.did_change_watched_files(vec![(new_uri, 1)]).await;
    s.wait_until_symbol_present("NewThing", std::time::Duration::from_secs(5))
        .await;
    assert!(
        s.snapshot_workspace_symbols("NewThing")
            .await
            .contains("ignored-src/NewThing.php")
    );

    std::fs::remove_file(tmp.path().join("ignored-src/NewThing.php")).unwrap();
    s.did_change_watched_files(vec![(s.uri("ignored-src/NewThing.php"), 3)])
        .await;
    s.wait_until_symbol_absent("NewThing", std::time::Duration::from_secs(5))
        .await;
    expect!["<no symbols>"].assert_eq(&s.snapshot_workspace_symbols("NewThing").await);
}

#[tokio::test]
async fn folder_rename_and_delete_update_index() {
    let tmp = prepare_demo_workspace(None);
    let mut s = TestServer::with_root(tmp.path()).await;
    s.wait_for_index_ready().await;

    let old_uri = tower_lsp_server::ls_types::Uri::from_file_path(tmp.path().join("plain"))
        .unwrap()
        .to_string();
    let new_uri = tower_lsp_server::ls_types::Uri::from_file_path(tmp.path().join("moved-plain"))
        .unwrap()
        .to_string();
    std::fs::rename(tmp.path().join("plain"), tmp.path().join("moved-plain")).unwrap();
    s.did_rename_files(vec![(old_uri, new_uri)]).await;

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let out = loop {
        let out = s.snapshot_workspace_symbols("Child").await;
        if out.contains("moved-plain/Child.php") || std::time::Instant::now() > deadline {
            break out;
        }
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
    };
    assert!(
        out.contains("moved-plain/Child.php"),
        "folder rename must update child paths in index; got:\n{out}"
    );
    assert_eq!(
        s.snapshot_workspace_symbols("Status").await,
        "Enum        Status @ moved-plain/Status.php:3 in Demo\\Plain"
    );

    // Deleting the renamed folder removes all of its indexed children.
    std::fs::remove_dir_all(tmp.path().join("moved-plain")).unwrap();
    let folder_uri =
        tower_lsp_server::ls_types::Uri::from_file_path(tmp.path().join("moved-plain"))
            .unwrap()
            .to_string();
    s.did_delete_files(vec![folder_uri]).await;
    s.wait_until_symbol_absent("Child", std::time::Duration::from_secs(5))
        .await;
    expect!["<no symbols>"].assert_eq(&s.snapshot_workspace_symbols("Child").await);
    expect!["<no symbols>"].assert_eq(&s.snapshot_workspace_symbols("Status").await);
}
