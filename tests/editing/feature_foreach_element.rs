//! foreach union element → property jump — php-lsp integration tests for
//! the mir-analyzer fork patch (plan T-U1 scenario, user acceptance #2).
//!
//! The thinkORM `select()` docblock union
//! `Collection|false|\PDOStatement|string|Model[]|$this[]` must let the
//! foreach value carry the array atoms (`Model|Order`) instead of being
//! shadowed by the container's unbound template placeholder, and ⌘+click on
//! `dingxiaomi_order_sn` must land on the `@property` tag token in
//! Order.php — the zuodian OrderSync:114 → Order.php:82 acceptance case in
//! minimal form.

use super::*;
use expect_test::expect;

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

async fn ordersync_foreach_setup() -> (tempfile::TempDir, TestServer, String) {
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
     * @return \think\Collection|false|\PDOStatement|string|\think\Model[]|$this[]
     */
    public function select($data = null) { return []; }
}
"#;

    let collection_php = r#"<?php
namespace think;

class Collection implements \ArrayAccess, \Countable, \IteratorAggregate, \JsonSerializable
{
    /**
     * @return \ArrayIterator
     */
    #[\ReturnTypeWillChange]
    public function getIterator() { return new \ArrayIterator([]); }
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

    let order_php = r#"<?php
namespace app\admin\model\order;

use think\Model;

/**
 * Class Order
 * @property string $dingxiaomi_order_sn 定小秘订单号
 */
class Order extends Model
{
}
"#;

    let usage_php = r#"<?php
namespace app\admin\command;

use app\admin\model\order\Order as OrderModel;

class OrderSync
{
    public function run(): void
    {
        $orders = OrderModel::where('push_status', 1)
            ->order('id', 'asc')
            ->limit(10)
            ->select();
        foreach ($orders as $order) {
            echo $order->dingxiaomi_order_sn;
        }
    }
}
"#;

    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("src/think/db")).unwrap();
    std::fs::create_dir_all(dir.path().join("src/app/admin/model/order")).unwrap();
    std::fs::write(dir.path().join("src/think/db/Query.php"), query_php).unwrap();
    std::fs::write(dir.path().join("src/think/Collection.php"), collection_php).unwrap();
    std::fs::write(dir.path().join("src/think/Model.php"), model_php).unwrap();
    std::fs::write(
        dir.path().join("src/app/admin/model/order/Order.php"),
        order_php,
    )
    .unwrap();
    std::fs::write(dir.path().join("src/OrderSync.php"), usage_php).unwrap();

    let mut server = TestServer::with_root(dir.path()).await;
    server.wait_for_index_ready().await;
    (dir, server, usage_php.to_string())
}

/// T-FE1 — ⌘+click on `dingxiaomi_order_sn` (OrderSync foreach body) lands
/// on the `@property string $dingxiaomi_order_sn` tag token in Order.php.
/// This is the whole acceptance chain: select() union keeps the array
/// atoms → foreach value merges them (`Model|Order`) → the recorded
/// property symbol names the declaring atom → the definition lookup
/// resolves the docblock property's tag location.
#[tokio::test]
async fn t_fe1_foreach_element_property_jump_lands_on_order_tag() {
    let (_dir, mut server, usage) = ordersync_foreach_setup().await;
    server.open("src/OrderSync.php", &usage).await;

    // Cursor inside the `dingxiaomi_order_sn` property token (`+1` steps
    // past the `->` onto the name itself).
    let (line, ch) = pos_at(&usage, "dingxiaomi_order_sn;\n        }", 1);
    let definition = server.definition("src/OrderSync.php", line, ch).await;
    expect![[r#"
        src/app/admin/model/order/Order.php:7:21-7:40"#]]
    .assert_eq(&render_locations(&definition, &server.uri("")));
}

/// T-FE2 — hover on the foreach element shows the merged union: the docblock
/// `string` atom (iterating a string yields chars) first, then the array
/// atoms `Model|Order` — the container's unbound `TValue` placeholder must
/// NOT appear (it would mean the short-circuit regression came back).
#[tokio::test]
async fn t_fe2_foreach_element_hover_carries_array_atoms_without_placeholder() {
    let (_dir, mut server, usage) = ordersync_foreach_setup().await;
    server.open("src/OrderSync.php", &usage).await;

    let (line, ch) = pos_at(&usage, "$order->", 1);
    let hover = server.hover("src/OrderSync.php", line, ch).await;
    let rendered = render_hover(&hover);
    assert!(
        rendered.contains("think\\Model") && rendered.contains("app\\admin\\model\\order\\Order"),
        "foreach element hover must carry both array atoms, got: {rendered}"
    );
    assert!(
        !rendered.contains("TValue"),
        "the container's unbound placeholder must not leak into the element type, got: {rendered}"
    );
}
