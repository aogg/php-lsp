# Go-to-Definition & Navigation: Supported Patterns and Fixed Issues

[English](navigation.md) | [简体中文](navigation.zh-CN.md)

[← Back to README](../README.md)

---

This page collects the typical go-to-definition / navigation problems php-lsp has fixed and the patterns it supports today, each with a runnable demo. If your PHP project looks like this — **a framework installed outside vendor** (custom Composer installer), heavy use of **dynamic class names / `class_alias` / docblock annotations** (`@mixin`, `@method`, `@property`) — this page is written for you.

The "supported since vX" notes cite commit hashes from this repository's `main` branch. Type inference sits on top of the upstream engine, mir-analyzer 0.102.0; we keep the wording conservative and state plainly, in [Known limitations](#known-limitations), what does not work.

## 1. Supported patterns at a glance

| Pattern (demo snippet) | Status | Notes |
|---|---|---|
| `use think\Db;` + `Db::startTrans();` | ✅ | Project-wide index fallback; framework dirs outside vendor get indexed (§2) |
| `class_alias(\think\Db::class, 'Db');` then `Db` | ✅ | Alias edge table fallback; explicit hits always win over alias rewriting (§3) |
| `$c = 'App\Farewell'; new $c();` | ✅ | `new $var` collects assignment candidates; multiple candidates → multiple Locations (§4) |
| `/** @mixin \App\Feature MixAlias */` (trailing alias) | ✅ | Members still complete/hover, prefixed with the alias (§5) |
| Definition & find-references of `@method static Query name(...)` | ✅ | Exact tag token + workspace-wide static call-site scan (§6) |
| `@method` inside a trait (`Model::where(...)` references) | ✅ | Reverse trait-consumer collection; `@mixin` no longer shadows a same-named `@method` (§7) |
| `use \app\common\traits\ModelTrait;` (fully qualified trait use) | ✅ | Project-wide index + qualified-name trait navigation (§8) |
| `$product->with('user')` string argument | ✅ | Jumps to the receiver's same-named relation method, framework-agnostic (§9) |
| Rename class → file rename + docblock/string FQN sync | ✅ | `RenameFile` inside `documentChanges` (§10) |
| `$redis->eval(...)`, `uniqid()`, other built-in/extension symbols | ✅ | Stubs materialized to real `file://` paths (§11) |
| False-positive "undefined class" diagnostics (jumps work yet diagnostics complain) | ✅ | Diagnostics re-checked against the workspace index before publishing (§12) |
| `$query->order('id','asc')` union-type narrowing | ✅ | Real methods win over virtual members (§13) |
| `@property string $prop` (standard `$name` form) | ✅ | Parsed by the upstream engine; label jumps work (§14) |
| `@property string prop` (no `$`, ThinkPHP style) | ⚠️ | Not built-in currently; add the `$` prefix (§14) |
| foreach element types (complex union returns, e.g. `select()`) | ⚠️ | Complex unions / container decoration not guaranteed; use `@var` (§14) |
| Return-type inference for functions wrapped in `if (!function_exists(...))` | ❌ | Not built-in currently; use a `@return` annotation (§14) |
| `$this` inside `@mixin` target members bound to the host class | ❌ | Ancestor-chain binding not built-in; see §14 for workarounds |

## 2. Framework outside vendor: jumping to `Db::startTrans()`

FastAdmin / ThinkPHP 5 layouts commonly install the framework package into the project root `thinkphp/` via a custom installer (`topthink/think-installer`) instead of `vendor/topthink/framework/`. The actually-correct PSR-4 mapping only exists in Composer's **generated** `vendor/composer/autoload_psr4.php`. Typical layout:

```text
project/
├── application/
│   └── admin/controller/Order.php      ← application code
├── extend/                             ← extension dir (declared in composer.json psr-4)
├── thinkphp/library/think/Db.php       ← framework itself, NOT under vendor/
└── vendor/composer/autoload_psr4.php   ← generated mapping: 'think\' => thinkphp/library/think
```

Before: `Db` did not resolve — the engine looked for the framework by joining the package name onto the vendor dir, and the generated autoload files were not read.

Resolution now has several fallbacks:

```php
// application/admin/controller/Order.php
use think\Db;

Db::startTrans();     // ✅ click Db → jumps to thinkphp/library/think/Db.php
$order = \think\Db::name('order')->find();   // ✅ fully-qualified calls work too
```

Supported since [11ac5424] (project-wide index as the primary path), with the Composer generated-files fallback (`autoload_psr4.php` / `autoload_static.php` / `install-path` in `installed.json` / classmap / files list) kept as a backup since [7533fd66].

## 3. `class_alias` runtime class aliases

Calls through runtime aliases (common in facade / compatibility layers) previously had nowhere to go:

```php
// aliases registered in a compatibility layer (all three forms recognized)
class_alias(\think\Db::class, 'Db');          // ::class constant
class_alias('app\\extend\\OldService', 'NewName');   // string (escape-decoded)
use think\Db as TD;
class_alias(TD::class, 'Db2');                // original class behind a use alias
```

Call sites then jump straight to the **original class declaration**:

```php
Db::query('select 1');   // ✅ click Db → jumps to the \think\Db declaration
```

During indexing every `class_alias(...)` call builds an "alias → original" edge table (invalidated with the index); the jump chain uses it as its last fallback, and targets resolved by explicit channels are never rewritten through aliases. Supported since [d834f09f].

## 4. Dynamic `new $var` (variable class names)

Variable class names have no static type, so there was no channel for them (or at best a jump to the assignment line). Assignment candidates are now collected:

```php
$c = 'App\Farewell';            // or $c = \App\Farewell::class;
$obj = new $c();                // ✅ click $c in new $c → jumps to App\Farewell
```

Rules:

- Candidates come from the enclosing function scope first (strings and `::class`), falling back to the whole file when empty;
- **Multiple candidates return multiple Locations** (your editor shows a list), never a single guess; zero candidates return nothing;
- Candidate strings are used literally, without re-prefixing (prevents `App\App\Farewell` double-namespace mistakes).

Supported since [a0041c2a].

## 5. `@mixin` trailing alias (`@mixin \Ns\Class Alias`)

With a trailing alias, members used to disappear from completion (the alias string polluted parsing). Now:

```php
/**
 * @mixin \App\Feature MixAlias
 */
class Container {}

$c = new Container();
$c->doSomething();
// ✅ completion offers MixAlias->doSomething / doSomething, hover prefixed with the alias
// ✅ clicking the member jumps to \App\Feature::doSomething()

/** @mixin \App\Feature */   // without an alias = old behavior, unchanged
```

Supported since [84c00370] (completion, hover and member resolution all in sync).

## 6. `@method static` virtual methods: precise jumps + workspace-wide references

Facade classes forward calls to `__callStatic` through `@method static` tags (ThinkPHP 5's `Db` class carries ~30 such tags, with thousands of call sites project-wide). Neither the tag nor the call site used to resolve:

```php
// thinkphp/library/think/Db.php
/**
 * @method static Query name(string $name) Specify the table (without prefix)
 * @method static Query table(string $table)
 */
class Db {}
```

Both directions now work:

```php
Db::name('order')->where('id', 1)->find();
// ✅ cursor on the call-site name → find-references returns every Db::name( call in the workspace
// ✅ cursor on name inside the @method tag → definition/declaration return the exact tag token;
//    the editor turns this "self target" into Show Usages automatically
```

Call-site forms covered: `Db::name(`, `\think\Db::name(`, `DB::name(` after `use think\Db as DB;`, same-namespace bare names, and group imports (`use think\{Db, Query};`); comments/strings/heredocs are naturally excluded.

**Boundaries** (deliberately excluded to avoid false positives): dynamic member calls (`$db->name(`); `self::` / `static::` / `parent::` inside the class; `use` import lines and non-call mentions without `(`; inherited call sites in child classes. Virtual methods named after reserved words (e.g. `list`) still resolve.

Real-method-first: when a same-named real method exists (this class → traits → parent → interfaces), the real declaration wins and the virtual tag steps aside. Supported since [d5bdbf26].

## 7. `@method` tags inside traits + coexistence with `@mixin`

A shared model trait exposes query methods via `@method` tags and pulls Query members in through `@mixin`. Previously: find-references on the trait's `where` tag returned nothing, and `@mixin` shadowed the same-named tag.

```php
// application/common/traits/model/ModelTrait.php
/**
 * @mixin \think\db\Query
 * @method static $this|\think\db\Query where($field, $op = null, $condition = null)
 */
trait ModelTrait {}

// application/common/model/BaseModel.php
class BaseModel { use \app\common\traits\model\ModelTrait; }

BaseModel::where('id', 1);
// ✅ cursor on the trait's @method where tag → references return every consumer call site
//    (direct use + indirect consumers through inheritance)
// ✅ @mixin and the same-named @method tag coexist, neither shadows the other
```

Supported since [90a8dc80].

## 8. Fully qualified trait `use` jumps (project-wide index)

`use \app\common\traits\model\ModelTrait;` used to depend on Composer mappings, which break when the framework lives outside vendor:

```php
namespace think;

abstract class Model implements \JsonSerializable, \ArrayAccess
{
    use \app\common\traits\model\ModelTrait;   // ✅ click → jumps to the trait declaration
}
```

The project-wide index scans every PHP file under the project root into an FQN → declaration map (composer.json is not read; vendor and gitignored trees are indexed too — only `.git`-style VCS/IDE metadata dirs and nested standalone git checkouts are skipped). It stays in sync on file create/delete/edit and rebuilds automatically when the project structure changes. Trait `use` inside class bodies and top-level import lines both jump. Supported since [11ac5424].

## 9. ORM relation-string jumps: `with('user')` → `user()`

String arguments carry no type, so LSPs return nothing by default. The string argument of a relation-named call now jumps to the receiver's same-named method:

```php
$product->with('user');      // ✅ click 'user' → jumps to Product::user()
Product::with('order');      // ✅ static form works too

// declaration side (Laravel belongsTo/hasMany, ThinkPHP hasOne — anything works)
public function user() { return $this->belongsTo(User::class); }
```

Recognized relation names: `with`, `hasOne`, `belongsTo`, `hasMany`, `hasOneThrough`, `hasManyThrough`, `belongsToMany`, `morphOne`, and more — **no framework detection gate**: any ORM works as long as the method name matches; when no same-named real method exists, nothing is guessed. Supported since [ec5b8e6d].

## 10. Class rename: file rename + docblock/string FQN sync

Renaming a class now does two extra things beyond rewriting symbol references:

```php
// rename App\Service\OldService → NewService:
// ① the class file OldService.php is renamed to NewService.php (RenameFile inside documentChanges)
// ② every docblock and string spelling the old FQN is updated workspace-wide:
/** @param App\Service\OldService $s */   // → rewritten automatically
$cls = 'App\Service\OldService';          // → rewritten automatically
```

Whitelist constraints (to avoid wrong moves): the short name only (the new name must be a bare identifier); the old file stem must match the old short name; paths under `vendor/` are never moved; the editor must declare `documentChanges` + the `rename` resource operation, otherwise only text edits apply. The docblock/string channel matches both `\Old` and `Old` forms; boundaries (`App\Old\Sub`, interpolation, escapes) are not touched. Supported since [bdac6a90].

## 11. Built-in / extension symbol jumps (stub materialization)

`uniqid()`, `preg_match()`, members of `new \Redis` — definition used to return nothing, because the engine reports the compile-time embedded stub's **relative virtual path**, which cannot become an LSP location. Stubs are now materialized on demand:

```php
$redis = new \Redis();
$redis->eval($script);   // ✅ jumps to the materialized Redis stub declaration
uniqid();                // ✅ jumps to the stub function declaration
preg_match($re, $s);     // ✅ same
```

Stubs materialize into the user cache dir `<cache>/php-lsp/<schema>/stubs/<stamp>/` (the stamp is a hash over the embedded stub set); the directory is safe to delete and is rewritten on the next jump; divergent content is overwritten automatically. Supported since [5089a4fc] (cache schema bumped in [2dc96b4b]).

> Note: for `$redis` to carry the `\Redis` type at all, the right-hand side's return type must resolve — see §14 on conditional function definitions.

## 12. Suppressing false-positive "undefined class" diagnostics

Self-contradicting screens used to be common: the diagnostic says `Class think\Db does not exist` while go-to-definition on the same spot succeeds. Semantic diagnostics are now re-checked against the workspace index before publishing: for `UndefinedClass` / `UndefinedDocblockClass` / `UndefinedThrowsDocblock`, if the class name resolves in the index the diagnostic is dropped as a false positive; genuinely missing classes still report; the "Add use" QuickFix is not filtered. Supported since [9811f014].

## 13. Union-type narrowing on chained calls (real-method-first)

When Model and Query both declare the same method (`Order|Query` receiver calling `order()`), the return type used to be merged from both sides. Now **real methods win**: when a same-named real method exists on this class / a trait / the parent / an interface, only that side's return type is taken:

```php
$query = OrderModel::where('status', 1);   // Order|Query
$orders = $query->order('id', 'asc')       // narrows to think\db\Query (@return $this)
                ->limit(10)->select();
```

Supported since [90a8dc80].

## 14. Known limitations

The following are **not built-in** in the current version, each with a working alternative. Type inference is bound by the upstream mir-analyzer 0.102.0; this repository does not modify engine behavior.

### Return-type inference for conditionally defined functions

```php
// common.php — the engine does not infer through the if guard into the body
if (!function_exists('getRedis')) {
    function getRedis() {
        $redis = new \Redis();
        // ...
        return $redis;
    }
}

$redis = getRedis();
$redis->eval($script);   // ❌ unknown type, no member jumps
```

**Alternative**: annotate the function's return type —

```php
/** @return \Redis|null */
function getRedis() { ... }

$redis = getRedis();
$redis->eval($script);   // ✅ jumps restored (§11 stub materialization kicks in)
```

### `@property` without a `$` name (ThinkPHP style)

```php
/** @property string third_order_sn */      // ⚠️ not parsed currently (name has no $ prefix)
/** @property string $third_order_sn */     // ✅ standard form; property access jumps to the tag
```

Model property tag jumps require the standard PHPDoc form: `@property string $name` (`@property-read` / `@property-write` likewise).

### foreach element types (complex union returns)

```php
$orders = $query->order('id', 'asc')->select();
// select()'s docblock return is a complex union: Collection|false|Model[]|$this[] …

foreach ($orders as $order) {
    $order->third_order_sn;   // ⚠️ element type may not resolve → no property jump
}
```

Simple array types (`@return Order[]`) get foreach element inference from the upstream engine; **complex union returns** (multi-atom merging) and **framework collection-container decoration** (`think\Collection` and other `ArrayAccess`/`IteratorAggregate` wrappers) are not built-in. **Alternative**: add a `@var` before the loop —

```php
/** @var Order[] $orders */
foreach ($orders as $order) {
    $order->third_order_sn;   // ✅ jumps to Order's @property tag
}
```

### `$this` binding inside `@mixin` target members

When a `@mixin` target method returns `$this` / `static`, `$this` is interpreted as the target class itself (the ancestor-chain fallback binding — this class → traits → parent → interfaces — is not built-in). Effect: after `@mixin \think\db\Query`, a `@return $this` method on `Query` may keep the chain narrowed at `Query` instead of the host model. Mitigation: same-name scenarios like `$query->order(...)` are already covered by §13's real-method-first narrowing; add a `@var` annotation on the chain where needed.

## Related commits

| Commit | Content |
|---|---|
| `84c00370` | `@mixin Target Alias` trailing-alias member completion & parsing |
| `bdac6a90` | PSR-4 class rename: file rename + docblock/string FQN sync |
| `a0041c2a` | `new $var` dynamic class-name jumps |
| `d834f09f` | `class_alias` edge table and fallback resolution |
| `7533fd66` | Composer generated-files fallback (framework autoload outside vendor) |
| `9811f014` | Undefined-class diagnostic false-positive suppression |
| `ec5b8e6d` | Framework-agnostic ORM relation-string jumps |
| `d5bdbf26` | `@method` virtual-method navigation & references (exact token + real-method-first) |
| `90a8dc80` | `@mixin`/`@method` coexistence, trait `@method` references, real-method-first narrowing |
| `11ac5424` | Project-wide index & qualified-name trait navigation (Composer-independent) |
| `5089a4fc` | Stub symbol jump fix (virtual path materialization) |
| `2dc96b4b` | Cache schema bump (v7→v8, keeps stale caches from masking new behavior) |
