//! `@mixin` ancestor-chain resolution — behaviour guards for the official
//! mir-analyzer 0.102.0 (upstream analyzer, no fork patch).
//!
//! Semantics under test: an `@mixin` written on any ANCESTOR class-like
//! (self → traits → parent → interfaces) contributes its members to the
//! receiver, and `$this`/`static` returns bind to the RECEIVER (beneficiary)
//! class. Mirrors the zuodian OrderSync chain in minimal form:
//! `Order extends Model` + `Model @mixin Query` + trait
//! `@method static $this|Query where(...)`.
//!
//! T10 keeps the ancestor-mixin completion guard green and T16 keeps the
//! union + `instanceof` narrowing guard green under the official analyzer.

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
