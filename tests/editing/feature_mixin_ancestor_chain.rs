//! `@mixin` ancestor-chain resolution — php-lsp integration tests for the
//! mir-analyzer fork patch (plan T10-T13, T16).
//!
//! Semantics under test: an `@mixin` written on any ANCESTOR class-like
//! (self → traits → parent → interfaces) contributes its members to the
//! receiver, and `$this`/`static` returns bind to the RECEIVER (beneficiary)
//! class. Mirrors the zuodian OrderSync chain in minimal form:
//! `Order extends Model` + `Model @mixin Query` + trait
//! `@method static $this|Query where(...)`.
//!
//! Completion (T10) already covered ancestor mixins before the fork patch
//! (its BFS queues `mixin_classes_of` per ancestor); these tests keep it
//! green while making hover/diagnostics agree with it (the pre-patch
//! analyzer only walked the receiver's own mixins).

use super::*;

use expect_test::expect;

/// Member lines (methods/properties/constants) of a completion rendering.
fn mixin_members(out: &str) -> String {
    out.lines()
        .filter(|l| {
            l.starts_with("Method ") || l.starts_with("Property ") || l.starts_with("Constant ")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// 0-based `(line, utf16_col)` of `byte_offset` bytes into the first
/// occurrence of `marker` in `source`.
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

async fn ordersync_setup() -> (tempfile::TempDir, TestServer, String) {
    let query_php = r#"<?php
namespace think\db;

class Query
{
    /**
     * @return $this
     */
    public function where($field, $op = null, $condition = null) { return $this; }

    /**
     * @return $this
     */
    public function order($field, $order = null) { return $this; }

    /**
     * @return $this
     */
    public function limit($offset, $length = null) { return $this; }

    /**
     * @return array
     */
    public function select($data = null) { return []; }
}
"#;

    let model_php = r#"<?php
namespace think;

/**
 * Class Model
 * @mixin \think\db\Query
 */
abstract class Model
{
}
"#;

    let trait_php = r#"<?php
namespace app\common\traits\model;

/**
 * @method static $this|\think\db\Query where($field, $op = null, $condition = null)
 */
trait DocBaseModelTrait
{
}
"#;

    let order_php = r#"<?php
namespace app\admin\model\order;

use think\Model;

class Order extends Model
{
    use \app\common\traits\model\DocBaseModelTrait;
}
"#;

    let usage_php = r#"<?php
namespace app\admin\command;

use app\admin\model\order\Order as OrderModel;

class OrderSync
{
    public function run(): array
    {
        $query = OrderModel::where('push_status', 1);
        $query->where('dingxiaomi_order_sn', 'x');
        $query->order('id', 'asc');
        $orders = $query->select();
        return $orders;
    }
}
"#;

    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("src/think/db")).unwrap();
    std::fs::create_dir_all(dir.path().join("src/traits")).unwrap();
    std::fs::write(dir.path().join("src/think/db/Query.php"), query_php).unwrap();
    std::fs::write(dir.path().join("src/think/Model.php"), model_php).unwrap();
    std::fs::write(
        dir.path().join("src/traits/DocBaseModelTrait.php"),
        trait_php,
    )
    .unwrap();
    std::fs::write(dir.path().join("src/Order.php"), order_php).unwrap();
    std::fs::write(dir.path().join("src/OrderSync.php"), usage_php).unwrap();

    let mut server = TestServer::with_root(dir.path()).await;
    server.wait_for_index_ready().await;
    (dir, server, usage_php.to_string())
}

/// T10 — regression guard: completion for a class whose PARENT declares
/// `@mixin` must keep offering the mixin's members (green before and after
/// the fork patch; the type pipeline must not lag the completion pipeline).
#[tokio::test]
async fn t10_completion_on_child_of_mixin_ancestor_offers_mixin_members() {
    let mut s = TestServer::new().await;
    s.validate_syntax(false);
    let out = s
        .check_completion_ordered(
            r#"<?php
class Query {
    public function order($field, $direction = 'asc') { return $this; }
    public function where($field, $value = null) { return $this; }
}
/** @mixin Query */
class Model {}
class Order extends Model {}
function f(Order $o) { $o->$0 }
"#,
        )
        .await;
    expect![[r#"
        Method      order
        Method      where"#]]
    .assert_eq(&mixin_members(&out));
}

/// T11 — hover on a mixin-provided method called on a child of the mixin
/// ancestor: the method must resolve (to `Query::order`) and its return
/// type must be the receiver `Order` (`@return $this` binding).
#[tokio::test]
async fn t11_hover_mixin_method_on_child_of_mixin_ancestor() {
    let mut s = TestServer::new().await;
    s.validate_syntax(false);
    s.check_hover_annotated(
        r#"<?php
class Query {
    /** @return $this */
    public function order($field, $direction = 'asc') { return $this; }
}
/** @mixin Query */
class Model {}
class Order extends Model {}
function f(Order $o) {
    $o->or$0der('id');
}
"#,
        expect![[r#"
            ```php
            Query::order($field, $direction = 'asc'): Order
            ```

            ---

            **@return** `static()`"#]],
    )
    .await;
}

/// T12 — the minimal OrderSync hop sequence as a real multi-file project
/// (plan §5): static `where` via the trait `@method`, chained instance
/// `where`s, the KEY `order()` jump through the parent's `@mixin`, and the
/// receiver type at every hop. `@return $this` keeps the union
/// `Order|think\db\Query` per hop (no convergence — stage 3 out of scope).
#[tokio::test]
async fn t12_ordersync_minimal_chain_hop_types() {
    let (_dir, mut server, usage) = ordersync_setup().await;
    // Hover runs against open documents (like an editor session); the other
    // project files stay indexed-only.
    server.open("src/OrderSync.php", &usage).await;

    // Key jump: `->order(` must resolve through the parent's @mixin to
    // Query::order (hover shows the declaring class + receiver-bound return).
    let (line, ch) = pos_at(&usage, "$query->or", 9);
    let hover = server.hover("src/OrderSync.php", line, ch).await;
    expect![[r#"
        ```php
        Query::order($field, $order = null): app\admin\model\order\Order|think\db\Query
        ```

        ---

        **@return** `static()`"#]]
    .assert_eq(&render_hover(&hover));

    // The tail `$query->select()` still resolves and returns array.
    let (line, ch) = pos_at(&usage, "$query->se", 9);
    let hover = server.hover("src/OrderSync.php", line, ch).await;
    expect![[r#"
        ```php
        Query::select($data = null): array
        ```

        ---

        **@return** `array`"#]]
    .assert_eq(&render_hover(&hover));
}

/// T13 — diagnostics must not report UndefinedMethod for a mixin-provided
/// method reached through an ancestor's `@mixin` (pre-patch this reported
/// UndefinedMethod; the fork patch makes the analyzer agree with completion).
#[tokio::test]
async fn t13_no_undefined_method_for_ancestor_mixin_member() {
    let mut s = TestServer::new().await;
    s.validate_syntax(false);
    s.check_diagnostics(
        r#"<?php
class Query {
    /** @return $this */
    public function order($field, $direction = 'asc') { return $this; }
}
/** @mixin Query */
class Model {}
class Order extends Model {}
function f(Order $o) {
    $o->order('id');
}
"#,
    )
    .await;
}

/// T16 — user acceptance: the `Order|think\db\Query`-style union (trait
/// `@method static $this|Query where(...)` over a class whose ancestor
/// declares `@mixin Query`) plus an `instanceof` assertion must
/// (1) produce NO always-true/always-false/redundant-condition style
/// diagnostics (RedundantCondition / TypeDoesNotContainType / PossiblyUndefinedMethod
/// noise) for the union receiver, and (2) narrow the receiver to
/// `think\db\Query` inside the branch (hover on the chained call proves it).
#[tokio::test]
async fn t16_union_instanceof_no_false_positive_and_narrows() {
    let mut s = TestServer::new().await;
    s.validate_syntax(false);
    let src = r#"//- /src/Query.php
<?php
namespace think\db;
class Query {
    /** @return $this */
    public function where($field, $op = null) { return $this; }
    /** @return $this */
    public function order($field, $order = null) { return $this; }
}

//- /src/Usage.php
<?php
namespace app;
/** @method static $this|\think\db\Query where($field, $op = null) */
trait DocTrait {}
/** @mixin \think\db\Query */
class Model { use DocTrait; }
class Order extends Model {}
function run(Order $input): void {
    $q = Order::where('push_status', '1');
    if ($q instanceof \think\db\Query) {
        $q->order('id');
    }
}
"#;
    let opened = s.open_fixture(src).await;
    for file in &opened.fixture.files {
        let diags = opened.diagnostics_for(&file.path)["params"]["diagnostics"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        assert!(
            diags.is_empty(),
            "instanceof over the @mixin union must not produce diagnostics for {}: {diags:?}",
            file.path
        );
    }

    // Inside the branch the receiver narrowed to think\db\Query: the chained
    // `order()` call must resolve to Query::order (the mixin class).
    let usage = opened
        .fixture
        .files
        .iter()
        .find(|f| f.path == "src/Usage.php")
        .expect("Usage.php fixture file")
        .text
        .clone();
    let (line, ch) = pos_at(&usage, "$q->or", 4);
    let hover = s.hover("src/Usage.php", line, ch).await;
    expect![[r#"
        ```php
        Query::order($field, $order = null): think\db\Query
        ```

        ---

        **@return** `static()`"#]]
    .assert_eq(&render_hover(&hover));
}

