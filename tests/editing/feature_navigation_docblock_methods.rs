//! Navigation for docblock `@method` virtual methods — go-to-definition and
//! declaration from the tag label itself and from `Class::name(...)` call
//! sites, with real-method priority.
//!
//! The editor behavior this pins down:
//! - Cursor on the `@method` tag's `name` (`Db.php` line 21 1-based,
//!   0-based 20, char 24..28) returns a unique same-file scalar Location
//!   covering the exact method-name token (the editor's self-target check
//!   then routes Ctrl/Cmd+click to Show Usages).
//! - Cursor on a `Db::name(...)` call (`use`, alias, group import, leading
//!   `\`, same namespace) resolves to that exact tag token range.
//! - A real method with the same name on the host class or inherited from a
//!   parent/trait/interface/mixin always wins over the `@method` tag; a real
//!   `foo()` and a virtual `@method name()` coexist independently.
//! - Tag-token parsing is exact (multiple tags, case, UTF-16, CRLF,
//!   single-line docblocks; `$name` params, `rename()` substrings, prose
//!   `@method`, and `//` comments never match).

use super::*;

const DB_PHP: &str = r#"<?php
namespace think;

/**
 * Class Db
 *
 *
 *
 *
 *
 *
 *
 *
 *
 *
 *
 *
 *
 *
 *
 * @method static Query name(string $name) 指定数据表（不含前缀）
 * @method static void startTrans() 启动事务
 */
class Db
{
    public static function real(): void {}
}
"#;

const OTHER_PHP: &str = r#"<?php
namespace app;

class Other
{
    private $name;
}
"#;

const CALLER_PHP: &str = r#"<?php
namespace app;

use think\Db;

Db::name('x');
"#;

async fn setup(files: &[(&str, &str)]) -> (tempfile::TempDir, TestServer) {
    let dir = tempfile::tempdir().unwrap();
    for (name, text) in files {
        std::fs::write(dir.path().join(name), text).unwrap();
    }
    let mut server = TestServer::with_root(dir.path()).await;
    server.wait_for_index_ready().await;
    (dir, server)
}

/// 0-based `(line, utf16_col)` of `byte_offset` bytes into the first
/// occurrence of `marker` in `source` (a cursor position inside that token).
fn pos_at(source: &str, marker: &str, byte_offset: usize) -> (u32, u32) {
    let byte = source
        .find(marker)
        .unwrap_or_else(|| panic!("missing {marker:?} in source"))
        + byte_offset;
    let before = &source[..byte];
    let line = before.bytes().filter(|&b| b == b'\n').count() as u32;
    let line_start = before.rfind('\n').map(|i| i + 1).unwrap_or(0);
    let col = source[line_start..byte].encode_utf16().count() as u32;
    (line, col)
}

async fn assert_def_and_decl(
    server: &mut TestServer,
    path: &str,
    line: u32,
    ch: u32,
    expected: &str,
) {
    let def = server.definition(path, line, ch).await;
    assert!(def["error"].is_null(), "definition errored: {def:?}");
    assert!(
        def["result"].is_object(),
        "definition must be a single Scalar Location, got: {def:?}"
    );
    assert_eq!(
        render_locations(&def, &server.uri("")),
        expected,
        "definition at {path}:{line}:{ch}"
    );
    let decl = server.declaration(path, line, ch).await;
    assert!(decl["error"].is_null(), "declaration errored: {decl:?}");
    assert!(
        decl["result"].is_object(),
        "declaration must be a single Scalar Location, got: {decl:?}"
    );
    assert_eq!(
        render_locations(&decl, &server.uri("")),
        expected,
        "declaration at {path}:{line}:{ch}"
    );
}

async fn assert_def_and_decl_none(server: &mut TestServer, path: &str, line: u32, ch: u32) {
    let def = server.definition(path, line, ch).await;
    assert!(def["error"].is_null(), "definition errored: {def:?}");
    assert_eq!(
        render_locations(&def, &server.uri("")),
        "<none>",
        "definition at {path}:{line}:{ch}"
    );
    let decl = server.declaration(path, line, ch).await;
    assert!(decl["error"].is_null(), "declaration errored: {decl:?}");
    assert_eq!(
        render_locations(&decl, &server.uri("")),
        "<none>",
        "declaration at {path}:{line}:{ch}"
    );
}

/// The headline requirement: the tag at `Db.php` line 21 (0-based line 20),
/// chars 24..28 is a unique same-file scalar self-target; references include
/// that exact declaration Range (never a zero-width 20:0..0), and a workspace
/// `Other::$name` property is never involved.
#[tokio::test]
async fn db_tag_is_precise_self_target_and_references_use_exact_token() {
    let (_dir, mut server) = setup(&[
        ("Db.php", DB_PHP),
        ("Other.php", OTHER_PHP),
        ("caller.php", CALLER_PHP),
    ])
    .await;
    server.open("Other.php", OTHER_PHP).await;
    server.open("Db.php", DB_PHP).await;
    server.open("caller.php", CALLER_PHP).await;

    assert_def_and_decl(&mut server, "Db.php", 20, 24, "Db.php:20:24-20:28").await;
    // Cursor inside the token (not only at its start) also self-targets.
    assert_def_and_decl(&mut server, "Db.php", 20, 26, "Db.php:20:24-20:28").await;

    let refs_no_decl = server.references("Db.php", 20, 24, false).await;
    assert!(
        refs_no_decl["error"].is_null(),
        "refs errored: {refs_no_decl:?}"
    );
    assert_eq!(
        render_locations(&refs_no_decl, &server.uri("")),
        "caller.php:5:4-5:8"
    );

    let refs_with_decl = server.references("Db.php", 20, 24, true).await;
    assert!(
        refs_with_decl["error"].is_null(),
        "refs errored: {refs_with_decl:?}"
    );
    let rendered = render_locations(&refs_with_decl, &server.uri(""));
    assert_eq!(rendered, "Db.php:20:24-20:28\ncaller.php:5:4-5:8");
    assert!(
        !rendered.contains("Db.php:20:0-20:0"),
        "declaration must not be the zero-width line anchor: {rendered}"
    );

    // Usage-side references for the same virtual method return the identical
    // call-site set, plus that same exact declaration Range when requested.
    let usage_no_decl = server.references("caller.php", 5, 4, false).await;
    assert!(
        usage_no_decl["error"].is_null(),
        "refs errored: {usage_no_decl:?}"
    );
    assert_eq!(
        render_locations(&usage_no_decl, &server.uri("")),
        "caller.php:5:4-5:8"
    );
    let usage_with_decl = server.references("caller.php", 5, 4, true).await;
    assert!(
        usage_with_decl["error"].is_null(),
        "refs errored: {usage_with_decl:?}"
    );
    assert_eq!(
        render_locations(&usage_with_decl, &server.uri("")),
        "Db.php:20:24-20:28\ncaller.php:5:4-5:8"
    );
}

/// Every static call spelling resolves to the exact tag token range.
#[tokio::test]
async fn call_forms_definition_and_declaration_hit_exact_tag_token() {
    let cases: &[(&str, &str)] = &[
        (
            "caller_use.php",
            "<?php\nnamespace app;\n\nuse think\\Db;\n\nDb::name('user');\n",
        ),
        (
            "caller_fq.php",
            "<?php\nnamespace app;\n\n\\think\\Db::name('log');\n",
        ),
        (
            "caller_alias.php",
            "<?php\nnamespace app;\n\nuse think\\Db as DB;\n\nDB::name('goods');\n",
        ),
        (
            "caller_group.php",
            "<?php\nnamespace app;\n\nuse think\\{Db, Model};\n\nDb::name('order');\n",
        ),
        (
            "caller_same_ns.php",
            "<?php\nnamespace think;\n\nDb::name('inside');\n",
        ),
    ];
    let mut files: Vec<(&str, &str)> = vec![("Db.php", DB_PHP), ("Other.php", OTHER_PHP)];
    files.extend_from_slice(cases);
    let (_dir, mut server) = setup(&files).await;
    server.open("Db.php", DB_PHP).await;
    server.open("Other.php", OTHER_PHP).await;

    for (path, text) in cases {
        server.open(path, text).await;
        let (line, ch) = pos_at(text, "::name", 2);
        assert_def_and_decl(&mut server, path, line, ch, "Db.php:20:24-20:28").await;
    }
}

const DB_REAL_OWN: &str = r#"<?php
namespace think;

/**
 * @method static Query name(string $name)
 * @method static void virtualOnly()
 */
class Db
{
    public static function name(string $name): void {}
    public static function foo(): void {}
}
"#;

/// Own real `name()` wins over `@method name()` at the call site AND at the
/// tag cursor, while a differently named real `foo()` and virtual
/// `virtualOnly()` coexist on the same class.
#[tokio::test]
async fn real_method_wins_over_same_named_docblock_method_and_methods_coexist() {
    let caller = "<?php\nnamespace app;\n\nuse think\\Db;\n\nDb::name('x');\nDb::virtualOnly();\nDb::foo('y');\n";
    let (_dir, mut server) = setup(&[
        ("Db.php", DB_REAL_OWN),
        ("Other.php", OTHER_PHP),
        ("caller.php", caller),
    ])
    .await;
    server.open("Db.php", DB_REAL_OWN).await;
    server.open("caller.php", caller).await;

    // Call to the real method hits the real declaration (line 9), not the tag.
    let (line, ch) = pos_at(caller, "Db::name", 4);
    assert_def_and_decl(&mut server, "caller.php", line, ch, "Db.php:9:27-9:31").await;
    // Tag cursor on the same-named @method also prefers the real declaration.
    assert_def_and_decl(&mut server, "Db.php", 4, 24, "Db.php:9:27-9:31").await;
    // Different-named real method keeps its own declaration.
    let (line, ch) = pos_at(caller, "Db::foo", 4);
    assert_def_and_decl(&mut server, "caller.php", line, ch, "Db.php:10:27-10:30").await;
    // Differently named virtual method still resolves to its own tag token.
    let (line, ch) = pos_at(caller, "Db::virtualOnly", 4);
    assert_def_and_decl(&mut server, "caller.php", line, ch, "Db.php:5:23-5:34").await;

    // References from the shadowed @method tag cursor search the real method
    // (line 9), not a guessed function/class from the docblock token.
    let refs_no_decl = server.references("Db.php", 4, 24, false).await;
    assert!(
        refs_no_decl["error"].is_null(),
        "refs errored: {refs_no_decl:?}"
    );
    assert_eq!(
        render_locations(&refs_no_decl, &server.uri("")),
        "caller.php:5:4-5:8"
    );
    let refs_with_decl = server.references("Db.php", 4, 24, true).await;
    assert!(
        refs_with_decl["error"].is_null(),
        "refs errored: {refs_with_decl:?}"
    );
    assert_eq!(
        render_locations(&refs_with_decl, &server.uri("")),
        "Db.php:9:27-9:31\ncaller.php:5:4-5:8"
    );
}

const BASE_PHP: &str = r#"<?php
namespace think;

class Base
{
    public static function name(string $name): void {}
}
"#;

const DB_INHERITS_REAL: &str = r#"<?php
namespace think;

/**
 * @method static Query name(string $name)
 */
class Db extends Base
{
    public static function helper(): void {}
}
"#;

/// A real method inherited from a parent class also wins over a child's
/// same-named `@method` tag, both from the call site and from the tag label.
#[tokio::test]
async fn inherited_real_method_wins_over_docblock_method() {
    let caller = "<?php\nnamespace app;\n\nuse think\\Db;\n\nDb::name('x');\nDb::helper();\n";
    let (_dir, mut server) = setup(&[
        ("Base.php", BASE_PHP),
        ("Db.php", DB_INHERITS_REAL),
        ("caller.php", caller),
    ])
    .await;
    server.open("Db.php", DB_INHERITS_REAL).await;
    server.open("caller.php", caller).await;

    let (line, ch) = pos_at(caller, "Db::name", 4);
    assert_def_and_decl(&mut server, "caller.php", line, ch, "Base.php:5:27-5:31").await;
    assert_def_and_decl(&mut server, "Db.php", 4, 24, "Base.php:5:27-5:31").await;

    // The child's own real method is unaffected.
    let (line, ch) = pos_at(caller, "Db::helper", 4);
    assert_def_and_decl(&mut server, "caller.php", line, ch, "Db.php:8:27-8:33").await;
}

const MULTI_UTF16: &str = r#"<?php
namespace think;

/**
 * @method void first()
 * @method static 模型😀 NAME(string $name)
 * @method void rename()
 */
class Multi
{
    public static function real(): void {}
}
"#;

/// Multiple `@method` tags are independent, matching is case-insensitive but
/// offsets stay exact UTF-16 (the emoji/Chinese return type precedes `NAME`),
/// and `rename()` is a full identifier rather than a `name` substring.
#[tokio::test]
async fn multiple_tags_case_utf16_and_rename_token_are_exact() {
    let caller = "<?php\nnamespace app;\n\nuse think\\Multi;\n\nMulti::first();\nMulti::name('x');\nMulti::rename();\n";
    let (_dir, mut server) = setup(&[("Multi.php", MULTI_UTF16), ("caller.php", caller)]).await;
    server.open("Multi.php", MULTI_UTF16).await;
    server.open("caller.php", caller).await;

    // Tag-cursor self targets for each tag, including UTF-16 `NAME`.
    assert_def_and_decl(&mut server, "Multi.php", 4, 16, "Multi.php:4:16-4:21").await;
    assert_def_and_decl(&mut server, "Multi.php", 5, 23, "Multi.php:5:23-5:27").await;
    // Cursor inside `rename` resolves to the whole identifier (16..22).
    assert_def_and_decl(&mut server, "Multi.php", 6, 18, "Multi.php:6:16-6:22").await;

    let (line, ch) = pos_at(caller, "Multi::first", 7);
    assert_def_and_decl(&mut server, "caller.php", line, ch, "Multi.php:4:16-4:21").await;
    let (line, ch) = pos_at(caller, "Multi::name", 7);
    assert_def_and_decl(&mut server, "caller.php", line, ch, "Multi.php:5:23-5:27").await;
    let (line, ch) = pos_at(caller, "Multi::rename", 7);
    assert_def_and_decl(&mut server, "caller.php", line, ch, "Multi.php:6:16-6:22").await;
}

/// Single-line `/** @method ... */` docblocks work; CRLF files keep the same
/// UTF-16 column positions.
#[tokio::test]
async fn single_line_docblock_and_crlf_positions() {
    let single = "<?php\n/** @method static Query name(string $name) */\nclass Single {}\n";
    let single_caller = "<?php\n\nSingle::name('x');\n";
    let crlf = "<?php\r\nnamespace think;\r\n\r\n/**\r\n * @method static Query name(string $name)\r\n */\r\nclass Crlf {}\r\n";
    let crlf_caller = "<?php\r\nnamespace app;\r\n\r\nuse think\\Crlf;\r\n\r\nCrlf::name('x');\r\n";
    let (_dir, mut server) = setup(&[
        ("Single.php", single),
        ("single_caller.php", single_caller),
        ("Crlf.php", crlf),
        ("crlf_caller.php", crlf_caller),
    ])
    .await;
    server.open("Single.php", single).await;
    server.open("single_caller.php", single_caller).await;
    server.open("Crlf.php", crlf).await;
    server.open("crlf_caller.php", crlf_caller).await;

    assert_def_and_decl(&mut server, "Single.php", 1, 25, "Single.php:1:25-1:29").await;
    let (line, ch) = pos_at(single_caller, "Single::name", 8);
    assert_def_and_decl(
        &mut server,
        "single_caller.php",
        line,
        ch,
        "Single.php:1:25-1:29",
    )
    .await;

    assert_def_and_decl(&mut server, "Crlf.php", 4, 24, "Crlf.php:4:24-4:28").await;
    let (line, ch) = pos_at(crlf_caller, "Crlf::name", 6);
    assert_def_and_decl(
        &mut server,
        "crlf_caller.php",
        line,
        ch,
        "Crlf.php:4:24-4:28",
    )
    .await;
}

const PROSE_PHP: &str = r#"<?php
/**
 * This prose mentions @method static Query name() but it is not a tag.
 */
class Prose {}
"#;

const COMMENT_PHP: &str = r#"<?php
// @method static Query name(string $name)
class Commented {}
"#;

const FIELDS_PHP: &str = r#"<?php
/**
 * @method void log(string $name)
 * @method void rename()
 */
class Fields {}
"#;

/// Non-tag `@method` prose, `//` line comments, `$name` parameters and
/// `rename()` substrings never produce a virtual-method target.
#[tokio::test]
async fn prose_comments_parameters_and_substrings_do_not_match() {
    let caller = "<?php\n\nProse::name('a');\nCommented::name('b');\nFields::name('c');\nFields::log('d');\nFields::rename('e');\n";
    let (_dir, mut server) = setup(&[
        ("Prose.php", PROSE_PHP),
        ("Comment.php", COMMENT_PHP),
        ("Fields.php", FIELDS_PHP),
        ("caller.php", caller),
    ])
    .await;
    server.open("Prose.php", PROSE_PHP).await;
    server.open("Comment.php", COMMENT_PHP).await;
    server.open("Fields.php", FIELDS_PHP).await;
    server.open("caller.php", caller).await;

    let (line, ch) = pos_at(caller, "Prose::name", 7);
    assert_def_and_decl_none(&mut server, "caller.php", line, ch).await;
    let (line, ch) = pos_at(caller, "Commented::name", 11);
    assert_def_and_decl_none(&mut server, "caller.php", line, ch).await;
    // `Fields::name` matches neither the `$name` parameter nor `rename()`.
    let (line, ch) = pos_at(caller, "Fields::name", 8);
    assert_def_and_decl_none(&mut server, "caller.php", line, ch).await;

    // Real @method tags on Fields still resolve precisely.
    let (line, ch) = pos_at(caller, "Fields::log", 8);
    assert_def_and_decl(&mut server, "caller.php", line, ch, "Fields.php:2:16-2:19").await;
    let (line, ch) = pos_at(caller, "Fields::rename", 8);
    assert_def_and_decl(&mut server, "caller.php", line, ch, "Fields.php:3:16-3:22").await;

    // Cursor on the prose `name` in Prose's docblock is not a tag.
    let (line, ch) = pos_at(PROSE_PHP, "name()", 0);
    assert_def_and_decl_none(&mut server, "Prose.php", line, ch).await;
    // Cursor on the `name` part of the `$name` parameter in Fields's
    // @method log tag is not a tag token.
    let (line, ch) = pos_at(FIELDS_PHP, "$name", 1);
    assert_def_and_decl_none(&mut server, "Fields.php", line, ch).await;
}

/// Open-file-only fixture (no workspace scan / `wait_for_index_ready`):
/// the tag cursor must still prefer an own real method declaration and the
/// call cursor must go to the same real declaration.
#[tokio::test]
async fn single_open_file_real_method_priority_without_workspace_scan() {
    let mut s = TestServer::new().await;
    let tag_definition = s
        .check_definition(
            r#"<?php
/**
 * @method static Query na$0me(string $name)
 */
class Db
{
    public static function name(string $name): void {}
}
"#,
        )
        .await;
    assert_eq!(tag_definition, "main.php:6:27-6:31");

    let call_src = r#"<?php
/**
 * @method static Query name(string $name)
 */
class Db
{
    public static function name(string $name): void {}
}
Db::na$0me('x');
"#;
    let call_definition = s.check_definition(call_src).await;
    assert_eq!(call_definition, "main.php:6:27-6:31");
    let call_declaration = s.check_declaration(call_src).await;
    assert_eq!(call_declaration, "main.php:6:27-6:31");
}

/// Open-file-only virtual method with no real counterpart: both the tag token
/// and the call site resolve to the exact tag token range.
#[tokio::test]
async fn single_open_file_virtual_method_self_target_and_call() {
    let mut s = TestServer::new().await;
    let tag_src = r#"<?php
/**
 * @method static Query name(string $name)
 * @method static void other()
 */
class Db
{
    public static function real(): void {}
}
"#;
    let tag_definition = s
        .check_definition(tag_src.replace("name(", "na$0me(").as_str())
        .await;
    assert_eq!(tag_definition, "main.php:2:24-2:28");
    let tag_declaration = s
        .check_declaration(tag_src.replace("name(", "na$0me(").as_str())
        .await;
    assert_eq!(tag_declaration, "main.php:2:24-2:28");

    let call_src = format!("{}\nDb::na$0me('x');\n", tag_src);
    let call_definition = s.check_definition(&call_src).await;
    assert_eq!(call_definition, "main.php:2:24-2:28");
    let call_declaration = s.check_declaration(&call_src).await;
    assert_eq!(call_declaration, "main.php:2:24-2:28");
}

const CALLABLE_TAGS: &str = r#"<?php
/**
 * @method callable(int): void name()
 * @method static void list()
 */
class CallableBox {}
"#;

/// A callable return type's own `(int)` must not be mistaken for the method
/// parameter list, and a semi-reserved keyword method name (`list`) still
/// resolves from both its tag token and its call site.
#[tokio::test]
async fn callable_return_type_and_keyword_method_name_resolve() {
    let caller = "<?php\n\nCallableBox::name('x');\nCallableBox::list('y');\n";
    let (_dir, mut server) =
        setup(&[("CallableBox.php", CALLABLE_TAGS), ("caller.php", caller)]).await;
    server.open("CallableBox.php", CALLABLE_TAGS).await;
    server.open("caller.php", caller).await;

    assert_def_and_decl(
        &mut server,
        "CallableBox.php",
        2,
        31,
        "CallableBox.php:2:31-2:35",
    )
    .await;
    assert_def_and_decl(
        &mut server,
        "CallableBox.php",
        3,
        23,
        "CallableBox.php:3:23-3:27",
    )
    .await;
    let (line, ch) = pos_at(caller, "CallableBox::name", 13);
    assert_def_and_decl(
        &mut server,
        "caller.php",
        line,
        ch,
        "CallableBox.php:2:31-2:35",
    )
    .await;
    let (line, ch) = pos_at(caller, "CallableBox::list", 13);
    assert_def_and_decl(
        &mut server,
        "caller.php",
        line,
        ch,
        "CallableBox.php:3:23-3:27",
    )
    .await;

    let refs_no_decl = server.references("CallableBox.php", 3, 23, false).await;
    assert!(
        refs_no_decl["error"].is_null(),
        "refs errored: {refs_no_decl:?}"
    );
    assert_eq!(
        render_locations(&refs_no_decl, &server.uri("")),
        "caller.php:3:13-3:17"
    );
    let refs_with_decl = server.references("CallableBox.php", 3, 23, true).await;
    assert!(
        refs_with_decl["error"].is_null(),
        "refs errored: {refs_with_decl:?}"
    );
    assert_eq!(
        render_locations(&refs_with_decl, &server.uri("")),
        "CallableBox.php:3:23-3:27\ncaller.php:3:13-3:17"
    );
}

const TRAIT_NAME_PHP: &str = r#"<?php
namespace think;

trait TraitName
{
    public static function traitName(): void {}
}
"#;

const MIXIN_NAME_PHP: &str = r#"<?php
namespace think;

class MixName
{
    public static function mixinName(): void {}
    public static function onlyInMixin(): void {}
}
"#;

const INTERFACE_NAME_PHP: &str = r#"<?php
namespace think;

interface NameInterface
{
    public static function interfaceName(): void;
}
"#;

const HOST_PHP: &str = r#"<?php
namespace think;

/**
 * @method static void traitName()
 * @method static void interfaceName()
 * @method static void mixinName()
 * @mixin MixName
 */
abstract class Host implements NameInterface
{
    use TraitName;
}
"#;

/// Real PHP declarations reached through `extends`, trait use and
/// `implements` take priority over the host's same-named `@method` tags.
/// `@mixin` is PHPDoc virtual forwarding, NOT a real declaration: when the
/// same name is both on `@mixin` and `@method` the `@method` tag wins, while
/// a mixin-only method keeps resolving to the mixin's real declaration.
#[tokio::test]
async fn real_php_methods_win_over_docblock_methods_and_mixin_methods_coexist() {
    let caller = "<?php\nnamespace app;\n\nuse think\\Host;\n\nHost::traitName();\nHost::interfaceName();\nHost::mixinName();\nHost::onlyInMixin();\n";
    let (_dir, mut server) = setup(&[
        ("TraitName.php", TRAIT_NAME_PHP),
        ("MixName.php", MIXIN_NAME_PHP),
        ("NameInterface.php", INTERFACE_NAME_PHP),
        ("Host.php", HOST_PHP),
        ("caller.php", caller),
    ])
    .await;
    server.open("Host.php", HOST_PHP).await;
    server.open("caller.php", caller).await;

    // Real methods from trait use and an implemented interface still win.
    let (line, ch) = pos_at(caller, "Host::traitName", 6);
    assert_def_and_decl(
        &mut server,
        "caller.php",
        line,
        ch,
        "TraitName.php:5:27-5:36",
    )
    .await;
    let (line, ch) = pos_at(caller, "Host::interfaceName", 6);
    assert_def_and_decl(
        &mut server,
        "caller.php",
        line,
        ch,
        "NameInterface.php:5:27-5:40",
    )
    .await;

    // `mixinName` is declared by both `@mixin MixName` and `@method` on Host:
    // `@mixin` must not steal it — the call and the tag self-target Host's tag.
    let (line, ch) = pos_at(caller, "Host::mixinName", 6);
    assert_def_and_decl(&mut server, "caller.php", line, ch, "Host.php:6:23-6:32").await;
    assert_def_and_decl(&mut server, "Host.php", 6, 23, "Host.php:6:23-6:32").await;

    // A method only reachable through `@mixin` (no `@method` tag) still
    // resolves through the ordinary mixin/member pipeline.
    let (line, ch) = pos_at(caller, "Host::onlyInMixin", 6);
    assert_def_and_decl(&mut server, "caller.php", line, ch, "MixName.php:6:27-6:38").await;

    // Real declarations also win from the tag cursor itself.
    assert_def_and_decl(&mut server, "Host.php", 4, 23, "TraitName.php:5:27-5:36").await;
    assert_def_and_decl(
        &mut server,
        "Host.php",
        5,
        23,
        "NameInterface.php:5:27-5:40",
    )
    .await;

    // The coexisting `@method mixinName` still owns virtual references: the
    // tag's Show Usages covers the Host::mixinName call and nothing else.
    let refs_no_decl = server.references("Host.php", 6, 23, false).await;
    assert!(
        refs_no_decl["error"].is_null(),
        "refs errored: {refs_no_decl:?}"
    );
    assert_eq!(
        render_locations(&refs_no_decl, &server.uri("")),
        "caller.php:7:6-7:15"
    );
    let refs_with_decl = server.references("Host.php", 6, 23, true).await;
    assert!(
        refs_with_decl["error"].is_null(),
        "refs errored: {refs_with_decl:?}"
    );
    assert_eq!(
        render_locations(&refs_with_decl, &server.uri("")),
        "Host.php:6:23-6:32\ncaller.php:7:6-7:15"
    );
    let (line, ch) = pos_at(caller, "Host::mixinName", "Host::".len());
    let usage_refs = server.references("caller.php", line, ch, true).await;
    assert!(
        usage_refs["error"].is_null(),
        "refs errored: {usage_refs:?}"
    );
    assert_eq!(
        render_locations(&usage_refs, &server.uri("")),
        "Host.php:6:23-6:32\ncaller.php:7:6-7:15"
    );
}

/// Non-call `Class::name` and a dynamic member-expression receiver
/// (`$this->foo::bar()`) must not be treated as virtual-method calls.
#[tokio::test]
async fn non_call_and_dynamic_member_receivers_are_not_virtual_calls() {
    let foo = "<?php\nnamespace think;\n\n/**\n * @method static void bar()\n */\nclass Foo {}\n";
    let caller = "<?php\nnamespace app;\n\nuse think\\Db;\nuse think\\Foo;\n\necho Db::name;\n\nclass Caller\n{\n    private $foo;\n\n    public function run()\n    {\n        $this->foo::bar();\n    }\n}\n";
    let (_dir, mut server) =
        setup(&[("Db.php", DB_PHP), ("Foo.php", foo), ("caller.php", caller)]).await;
    server.open("Db.php", DB_PHP).await;
    server.open("Foo.php", foo).await;
    server.open("caller.php", caller).await;

    let (line, ch) = pos_at(caller, "Db::name", 6);
    assert_def_and_decl_none(&mut server, "caller.php", line, ch).await;

    let (line, ch) = pos_at(caller, "foo::bar", 5);
    assert_def_and_decl_none(&mut server, "caller.php", line, ch).await;
}

const TRAIT_QUERY_PHP: &str = r#"<?php
namespace think\Db;

class Query
{
    public static function where(): void {}
    public static function otherMixin(): void {}
}
"#;

const TRAIT_ARR_PHP: &str = r#"<?php
namespace think;

class Arr
{
    public static function where(): void {}
}
"#;

const TRAIT_DOCBAR_PHP: &str = r#"<?php
namespace app\common\traits\model;

/**
 * @method static $this|\think\Db\Query where(mixed $field)
 * @mixin \think\Db\Query
 */
trait DocBaseModelTrait
{
}
"#;

const TRAIT_MODEL_PHP: &str = r#"<?php
namespace think;

use app\common\traits\model\DocBaseModelTrait;

class Model
{
    use DocBaseModelTrait;
}
"#;

const TRAIT_ORDER_PHP: &str = r#"<?php
namespace think;

class Order extends Model
{
}
"#;

const TRAIT_ORDER_MODEL_PHP: &str = r#"<?php
namespace app;

use think\Order;

class OrderModel extends Order
{
}
"#;

const TRAIT_DIRECT_PHP: &str = r#"<?php
namespace app;

use app\common\traits\model\DocBaseModelTrait;

class DirectConsumer
{
    use DocBaseModelTrait;
}
"#;

const TRAIT_DIRECT_CHILD_PHP: &str = r#"<?php
namespace app;

class DirectChild extends DirectConsumer
{
}
"#;

const TRAIT_OTHER_CONSUMER_PHP: &str = r#"<?php
namespace app;

use app\common\traits\model\DocBaseModelTrait;

class OtherConsumer
{
    use DocBaseModelTrait;
}
"#;

/// Trait `@method` + `@mixin` scenario (DocBaseModelTrait / Model / Order):
/// the trait's `@method where` is indexed, found through class -> parent ->
/// trait chains, and every static call site (subclasses, direct trait users,
/// and a direct trait call) resolves to the exact tag token — never to the
/// `@mixin \think\Db\Query::where` or an unrelated `Arr::where`. References
/// from the tag cursor and from a call cursor cover the same call-site set.
#[tokio::test]
async fn trait_docblock_method_resolves_and_collects_all_consumer_call_sites() {
    let mixin_calls = r#"<?php
namespace app\test;

use app\OrderModel;
use app\DirectConsumer;

OrderModel::otherMixin();
DirectConsumer::otherMixin();
"#;
    let calls = r#"<?php
namespace app\test;

use think\Order;
use app\OrderModel;
use app\DirectConsumer;
use app\DirectChild;
use app\OtherConsumer;
use app\common\traits\model\DocBaseModelTrait;
use think\Db\Query;

Order::where('a');
OrderModel::where('b');
DirectConsumer::where('c');
DirectChild::where('d');
OtherConsumer::where('e');
DocBaseModelTrait::where('f');
Query::where('explicit-mixin-owner');

// Query::where('comment') is not a call site
$s = 'Order::where("string")';
$u = <<<TXT
OrderModel::where(heredoc)
TXT;
$obj = new \stdClass();
$obj::where('dynamic');
$obj->where('member');
echo Order::where;
"#;
    let files: &[(&str, &str)] = &[
        ("Query.php", TRAIT_QUERY_PHP),
        ("Arr.php", TRAIT_ARR_PHP),
        ("DocBaseModelTrait.php", TRAIT_DOCBAR_PHP),
        ("Model.php", TRAIT_MODEL_PHP),
        ("Order.php", TRAIT_ORDER_PHP),
        ("OrderModel.php", TRAIT_ORDER_MODEL_PHP),
        ("DirectConsumer.php", TRAIT_DIRECT_PHP),
        ("DirectChild.php", TRAIT_DIRECT_CHILD_PHP),
        ("OtherConsumer.php", TRAIT_OTHER_CONSUMER_PHP),
        ("calls.php", calls),
        ("mixin_calls.php", mixin_calls),
    ];
    let (_dir, mut server) = setup(files).await;
    for (name, text) in files {
        server.open(name, text).await;
    }

    // The trait doc tag token is at line 4, cols 40..45 (`where`).
    let tag_line = 4u32;
    let tag_ch = 40u32;
    let tag_expected = "DocBaseModelTrait.php:4:40-4:45";
    assert_def_and_decl(
        &mut server,
        "DocBaseModelTrait.php",
        tag_line,
        tag_ch,
        tag_expected,
    )
    .await;

    // Every consumer call resolves to the exact trait tag token.
    let call_markers = [
        "Order::where",
        "OrderModel::where",
        "DirectConsumer::where",
        "DirectChild::where",
        "OtherConsumer::where",
        "DocBaseModelTrait::where",
    ];
    let mut expected_locs: Vec<String> = Vec::new();
    for marker in call_markers {
        let (line, ch) = pos_at(calls, marker, marker.find("where").unwrap());
        assert_def_and_decl(&mut server, "calls.php", line, ch, tag_expected).await;
        expected_locs.push(format!("calls.php:{line}:{ch}-{line}:{}", ch + 5));
    }
    expected_locs.sort();
    let calls_expected = expected_locs.join("\n");

    // References from the tag cursor: six exact call sites, no decoys. The
    // explicit `Query::where(...)` call belongs to Query's real method and is
    // excluded from the trait `@method` reference set.
    let refs_no_decl = server
        .references("DocBaseModelTrait.php", tag_line, tag_ch, false)
        .await;
    assert!(
        refs_no_decl["error"].is_null(),
        "refs errored: {refs_no_decl:?}"
    );
    assert_eq!(
        render_locations(&refs_no_decl, &server.uri("")),
        calls_expected
    );
    let refs_with_decl = server
        .references("DocBaseModelTrait.php", tag_line, tag_ch, true)
        .await;
    assert!(
        refs_with_decl["error"].is_null(),
        "refs errored: {refs_with_decl:?}"
    );
    assert_eq!(
        render_locations(&refs_with_decl, &server.uri("")),
        format!("{tag_expected}\n{calls_expected}")
    );

    // References from a usage cursor (`OrderModel::where`) give the same set.
    let (usage_line, usage_ch) = pos_at(calls, "OrderModel::where", "OrderModel::".len());
    let usage_no_decl = server
        .references("calls.php", usage_line, usage_ch, false)
        .await;
    assert!(
        usage_no_decl["error"].is_null(),
        "refs errored: {usage_no_decl:?}"
    );
    assert_eq!(
        render_locations(&usage_no_decl, &server.uri("")),
        calls_expected
    );
    let usage_with_decl = server
        .references("calls.php", usage_line, usage_ch, true)
        .await;
    assert!(
        usage_with_decl["error"].is_null(),
        "refs errored: {usage_with_decl:?}"
    );
    assert_eq!(
        render_locations(&usage_with_decl, &server.uri("")),
        format!("{tag_expected}\n{calls_expected}")
    );

    // The explicit `Query::where(...)` call belongs to Query and was excluded
    // from every reference set above (it is not one of the six call sites).

    // A different method on the `@mixin \think\Db\Query` target keeps its
    // ordinary mixin/member resolution (not rewritten to the @method tag).
    for marker in ["OrderModel::otherMixin", "DirectConsumer::otherMixin"] {
        let (line, ch) = pos_at(mixin_calls, marker, marker.find("otherMixin").unwrap());
        assert_def_and_decl(
            &mut server,
            "mixin_calls.php",
            line,
            ch,
            "Query.php:6:27-6:37",
        )
        .await;
    }
}

/// A trait's `@method` tag shares its docblock with `@mixin`; a real method
/// of the same name on the trait / parent / implementing interface still
/// wins, and a real method from the consuming class wins at usage sites.
#[tokio::test]
async fn trait_docblock_method_real_php_priority_preserved() {
    let trait_real = r#"<?php
namespace app;

/**
 * @method static void where()
 * @mixin \think\Db\Query
 */
trait RealWhereTrait
{
    public static function where(): void {}
}
"#;
    let iface = r#"<?php
namespace app;

interface WhereInterface
{
    public static function where(): void;
}
"#;
    let iface_trait = r#"<?php
namespace app;

/**
 * @method static void where()
 */
trait IfaceWhereTrait
{
}
"#;
    let iface_host = r#"<?php
namespace app;

/**
 * @method static void where()
 */
class IfaceHost implements WhereInterface
{
}
"#;
    let iface_trait_host = r#"<?php
namespace app;

/**
 * @method static void where()
 */
class IfaceTraitHost implements WhereInterface
{
    use IfaceWhereTrait;
}
"#;
    let parent_cls = r#"<?php
namespace app;

class RealParent
{
    public static function where(): void {}
}
"#;
    let child = r#"<?php
namespace app;

/**
 * @method static void where()
 */
class ParentDocChild extends RealParent
{
}
"#;
    let own = r#"<?php
namespace app;

/**
 * @method static void where()
 */
class OwnReal
{
    public static function where(): void {}
}
"#;
    let caller = r#"<?php
namespace app\test;

use app\RealWhereTrait;
use app\IfaceHost;
use app\IfaceTraitHost;
use app\ParentDocChild;
use app\OwnReal;

RealWhereTrait::where();
IfaceHost::where();
IfaceTraitHost::where();
ParentDocChild::where();
OwnReal::where();
"#;
    let (_dir, mut server) = setup(&[
        ("RealWhereTrait.php", trait_real),
        ("WhereInterface.php", iface),
        ("IfaceWhereTrait.php", iface_trait),
        ("IfaceHost.php", iface_host),
        ("IfaceTraitHost.php", iface_trait_host),
        ("RealParent.php", parent_cls),
        ("ParentDocChild.php", child),
        ("OwnReal.php", own),
        ("caller.php", caller),
    ])
    .await;
    for (name, text) in [
        ("RealWhereTrait.php", trait_real),
        ("WhereInterface.php", iface),
        ("IfaceWhereTrait.php", iface_trait),
        ("IfaceHost.php", iface_host),
        ("IfaceTraitHost.php", iface_trait_host),
        ("RealParent.php", parent_cls),
        ("ParentDocChild.php", child),
        ("OwnReal.php", own),
        ("caller.php", caller),
    ] {
        server.open(name, text).await;
    }

    // Trait real method wins at usage and tag cursor.
    let (line, ch) = pos_at(
        caller,
        "RealWhereTrait::where",
        "RealWhereTrait::".len() + 1,
    );
    assert_def_and_decl(
        &mut server,
        "caller.php",
        line,
        ch,
        "RealWhereTrait.php:9:27-9:32",
    )
    .await;
    assert_def_and_decl(
        &mut server,
        "RealWhereTrait.php",
        4,
        23,
        "RealWhereTrait.php:9:27-9:32",
    )
    .await;

    // Interface real method wins (inherited through implements).
    let (line, ch) = pos_at(caller, "IfaceHost::where", "IfaceHost::".len() + 1);
    assert_def_and_decl(
        &mut server,
        "caller.php",
        line,
        ch,
        "WhereInterface.php:5:27-5:32",
    )
    .await;
    // Interface real method wins over both the class and trait @method tags.
    let (line, ch) = pos_at(
        caller,
        "IfaceTraitHost::where",
        "IfaceTraitHost::".len() + 1,
    );
    assert_def_and_decl(
        &mut server,
        "caller.php",
        line,
        ch,
        "WhereInterface.php:5:27-5:32",
    )
    .await;

    // Parent real method wins.
    let (line, ch) = pos_at(
        caller,
        "ParentDocChild::where",
        "ParentDocChild::".len() + 1,
    );
    assert_def_and_decl(
        &mut server,
        "caller.php",
        line,
        ch,
        "RealParent.php:5:27-5:32",
    )
    .await;

    // Own real method wins.
    let (line, ch) = pos_at(caller, "OwnReal::where", "OwnReal::".len() + 1);
    assert_def_and_decl(&mut server, "caller.php", line, ch, "OwnReal.php:8:27-8:32").await;
}
