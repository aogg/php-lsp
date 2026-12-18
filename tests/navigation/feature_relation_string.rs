//! Framework-agnostic relation-string go-to-definition: cursor inside a
//! string-literal argument of an ORM relation-word call jumps to the
//! same-named method on the receiver's class.
//!
//! Every fixture here is a bare tempdir — no composer.json, no artisan, no
//! vendor: the workspace carries no Laravel marker of any kind, which is the
//! point. The trigger is plain PHP (a receiver call whose name is a relation
//! word, plus a real same-named method), so these pass or fail identically in
//! a ThinkPHP 5 / FastAdmin project.

use super::*;

use expect_test::expect;

/// The shared model fixture: two relation-style declarers (`user`, `order`)
/// on a plain class. Rendered locations below use 0-based lines, as
/// `render_locations` does.
fn write_product_model(root: &std::path::Path) {
    std::fs::write(
        root.join("Product.php"),
        "<?php\nclass Product {\n    public function user() { return null; }\n    public function order() { return null; }\n}\n",
    )
    .unwrap();
}

async fn open_caller(src: &str) -> (tempfile::TempDir, TestServer) {
    let tmp = tempfile::tempdir().unwrap();
    write_product_model(tmp.path());
    std::fs::write(tmp.path().join("caller.php"), src).unwrap();
    let mut s = TestServer::with_root(tmp.path()).await;
    s.wait_for_index_ready().await;
    s.open("caller.php", src).await;
    (tmp, s)
}

/// `$product->with('user')` — cursor inside the string — jumps to
/// `Product::user()`.
#[tokio::test]
async fn relation_string_instance_with_jumps_to_relation_method() {
    let caller_src = "<?php\n$product = new Product();\n$product->with('user')->select();\n";
    let (_tmp, mut s) = open_caller(caller_src).await;

    let (_, line, ch) = s.locate("caller.php", "'user'", 0);
    let resp = s.definition("caller.php", line, ch).await;
    let out = common::render_locations(&resp, &s.uri(""));
    expect!["Product.php:2:20-2:24"].assert_eq(&out);
}

/// Static `Product::with('order')` — the same jump, resolved through the
/// written class name.
#[tokio::test]
async fn relation_string_static_with_jumps_to_relation_method() {
    let caller_src = "<?php\n$list = Product::with('order')->select();\n";
    let (_tmp, mut s) = open_caller(caller_src).await;

    let (_, line, ch) = s.locate("caller.php", "'order'", 0);
    let resp = s.definition("caller.php", line, ch).await;
    let out = common::render_locations(&resp, &s.uri(""));
    expect!["Product.php:3:20-3:25"].assert_eq(&out);
}

/// Negative gate: `'nobody'` names no method on `Product` — no jump, never a
/// guess.
#[tokio::test]
async fn relation_string_unknown_name_returns_none() {
    let caller_src = "<?php\n$product = new Product();\n$product->with('nobody')->select();\n";
    let (_tmp, mut s) = open_caller(caller_src).await;

    let (_, line, ch) = s.locate("caller.php", "'nobody'", 0);
    let resp = s.definition("caller.php", line, ch).await;
    let out = common::render_locations(&resp, &s.uri(""));
    expect!["<none>"].assert_eq(&out);
}

/// A non-`with` relation word triggers the channel too (`belongsTo`), in the
/// same marker-free workspace — the vocabulary is the general ORM set, not
/// one framework's helper list.
#[tokio::test]
async fn relation_string_belongs_to_word_in_non_laravel_workspace() {
    let caller_src = "<?php\n$product = new Product();\n$product->belongsTo('user')->select();\n";
    let (_tmp, mut s) = open_caller(caller_src).await;

    let (_, line, ch) = s.locate("caller.php", "'user'", 0);
    let resp = s.definition("caller.php", line, ch).await;
    let out = common::render_locations(&resp, &s.uri(""));
    expect!["Product.php:2:20-2:24"].assert_eq(&out);
}

/// The relation method may live anywhere on the inheritance chain: `Child`
/// inherits `Base::user()`, and `with('user')` on a `Child` receiver jumps
/// there.
#[tokio::test]
async fn relation_string_resolves_through_inheritance_chain() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(
        tmp.path().join("Base.php"),
        "<?php\nclass Base {\n    public function user() { return null; }\n}\n",
    )
    .unwrap();
    std::fs::write(
        tmp.path().join("Child.php"),
        "<?php\nclass Child extends Base {}\n",
    )
    .unwrap();
    let caller_src = "<?php\n$child = new Child();\n$child->with('user')->select();\n";
    std::fs::write(tmp.path().join("caller.php"), caller_src).unwrap();

    let mut s = TestServer::with_root(tmp.path()).await;
    s.wait_for_index_ready().await;
    s.open("caller.php", caller_src).await;

    let (_, line, ch) = s.locate("caller.php", "'user'", 0);
    let resp = s.definition("caller.php", line, ch).await;
    let out = common::render_locations(&resp, &s.uri(""));
    expect!["Base.php:2:20-2:24"].assert_eq(&out);
}

/// A call name outside [`RELATION_CALL_NAMES`] never enters the channel:
/// query-builder words take strings that aren't member names (`query`,
/// `where`, `order`, ...). This cursor has no resolvable target in any
/// channel.
#[tokio::test]
async fn relation_string_call_outside_list_returns_none() {
    let caller_src = "<?php\n$product = new Product();\n$product->query('nobody')->select();\n";
    let (_tmp, mut s) = open_caller(caller_src).await;

    let (_, line, ch) = s.locate("caller.php", "'nobody'", 0);
    let resp = s.definition("caller.php", line, ch).await;
    let out = common::render_locations(&resp, &s.uri(""));
    expect!["<none>"].assert_eq(&out);
}

/// Array-element form: `$product->with(['order'])` — the element string is a
/// relation name candidate like a bare one.
#[tokio::test]
async fn relation_string_array_element_argument() {
    let caller_src = "<?php\n$product = new Product();\n$product->with(['order'])->select();\n";
    let (_tmp, mut s) = open_caller(caller_src).await;

    let (_, line, ch) = s.locate("caller.php", "'order'", 0);
    let resp = s.definition("caller.php", line, ch).await;
    let out = common::render_locations(&resp, &s.uri(""));
    expect!["Product.php:3:20-3:25"].assert_eq(&out);
}

/// Multi-string form: `$product->with('user', 'order')` — the cursor's own
/// argument is the candidate.
#[tokio::test]
async fn relation_string_second_argument_candidate() {
    let caller_src =
        "<?php\n$product = new Product();\n$product->with('user', 'order')->select();\n";
    let (_tmp, mut s) = open_caller(caller_src).await;

    let (_, line, ch) = s.locate("caller.php", "'order'", 0);
    let resp = s.definition("caller.php", line, ch).await;
    let out = common::render_locations(&resp, &s.uri(""));
    expect!["Product.php:3:20-3:25"].assert_eq(&out);
}

/// `self::with('user')` inside the model resolves against the enclosing
/// class.
#[tokio::test]
async fn relation_string_self_static_resolves_to_enclosing_class() {
    let src = "<?php\nclass Product {\n    public function user() { return null; }\n    public function loadOwn() { return self::with('user'); }\n}\n";
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join("Product.php"), src).unwrap();
    let mut s = TestServer::with_root(tmp.path()).await;
    s.wait_for_index_ready().await;
    s.open("Product.php", src).await;

    let (_, line, ch) = s.locate("Product.php", "'user'", 0);
    let resp = s.definition("Product.php", line, ch).await;
    let out = common::render_locations(&resp, &s.uri(""));
    expect!["Product.php:2:20-2:24"].assert_eq(&out);
}
