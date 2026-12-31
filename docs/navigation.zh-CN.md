# 跳转定义与导航：支持的写法与已解决的问题

[English](navigation.md) | [简体中文](navigation.zh-CN.md)

[← 返回 README](../README.md)

---

本文整理 php-lsp 在跳转定义（go-to-definition）/导航上已解决的典型问题与当前支持的写法，每条都附可直接对照的 demo。如果你的 PHP 项目属于这类情况——**框架安装在 vendor 之外**（自定义 Composer 安装器）、大量使用**动态类名 / `class_alias` / docblock 注解**（`@mixin`、`@method`、`@property`）——本文正是为你准备的。

文中「自 vX 起支持」引用的提交哈希均为本仓库 `main` 分支的公开提交。类型推断部分基于上游引擎 mir-analyzer 0.102.0 的行为边界，推断类能力我们不夸大：做不了的会如实写进[已知限制](#已知限制)。

## 1. 支持的写法总览

| 写法（demo 片段） | 状态 | 说明 |
|---|---|---|
| `use think\Db;` + `Db::startTrans();` | ✅ | 全项目索引兜底，vendor 外框架目录照样入索引（§2） |
| `class_alias(\think\Db::class, 'Db');` 后用 `Db` | ✅ | 别名边表兜底；显式命中优先于别名改写（§3） |
| `$c = 'App\Farewell'; new $c();` | ✅ | `new $var` 收集赋值候选，多候选返回多 Location（§4） |
| `/** @mixin \App\Feature MixAlias */`（尾随别名） | ✅ | 成员照常进补全/悬停，前缀显示别名（§5） |
| `@method static Query name(...)` 的定义与查找引用 | ✅ | 标签精确 token + 全工作区静态调用点扫描（§6） |
| trait 内 `@method`（`Model::where(...)` 找引用） | ✅ | trait 使用者反向收集，`@mixin` 不再抢占同名 `@method`（§7） |
| `use \app\common\traits\ModelTrait;`（完全限定 trait use） | ✅ | 全项目索引 + 限定名 trait 导航（§8） |
| `$product->with('user')` 字符串实参 | ✅ | 跳接收方同名关联方法，框架无关（§9） |
| rename 类 → 类文件改名 + docblock/字符串 FQN 同步 | ✅ | `documentChanges` 携带 `RenameFile`（§10） |
| `$redis->eval(...)`、`uniqid()` 等内置/扩展符号 | ✅ | stub 物化为真实 `file://` 路径（§11） |
| 未定义类诊断假阳性（跳转成功却报 does not exist） | ✅ | 诊断发布前用工作区索引复核（§12） |
| `$query->order('id','asc')` 联合类型收窄 | ✅ | 真实方法优先于虚拟成员（§13） |
| `@property string $prop`（标准 `$name` 形态） | ✅ | 由上游引擎解析；标签跳转可用（§14） |
| `@property string prop`（无 `$` 的 ThinkPHP 风格） | ⚠️ | 当前版本不内置，建议补 `$` 前缀（§14） |
| foreach 元素类型（复杂联合返回，如 `select()`） | ⚠️ | 复杂联合/容器装饰不保证，建议 `@var` 注解（§14） |
| `if (!function_exists('getRedis'))` 包裹的函数体返回类型推断 | ❌ | 当前版本不内置，建议 `@return` 注解（§14） |
| `@mixin` 目标成员返回 `$this` 绑定宿主类 | ❌ | 祖先链绑定不内置，见 §14 限制与替代写法 |

## 2. 框架在 vendor 外：`Db::startTrans()` 跳转

FastAdmin / ThinkPHP 5 常见布局：框架包被自定义安装器（`topthink/think-installer`）装到项目根 `thinkphp/`，而不是 `vendor/topthink/framework/`。真实可用的 PSR-4 映射只存在于 Composer **生成的** `vendor/composer/autoload_psr4.php` 里。典型目录结构：

```text
project/
├── application/
│   └── admin/controller/Order.php      ← 业务代码
├── extend/                             ← 扩展目录（composer.json psr-4 声明了它）
├── thinkphp/library/think/Db.php       ← 框架本体，不在 vendor/ 下
└── vendor/composer/autoload_psr4.php   ← 生成的映射：'think\' => thinkphp/library/think
```

在此之前：`Db` 无法跳转——引擎按「包名硬拼 vendor 目录」找框架，找不到；生成的 autoload 文件也没被读取。

现在的解析链有多路兜底：

```php
// application/admin/controller/Order.php
use think\Db;

Db::startTrans();     // ✅ 点击 Db → 跳 thinkphp/library/think/Db.php
$order = \think\Db::name('order')->find();   // ✅ 完全限定调用同样可跳
```

自 [11ac5424] 起支持（全项目索引为主路径），Composer 生成文件兜底（`autoload_psr4.php` / `autoload_static.php` / `installed.json` 的 `install-path` / classmap / files 清单）自 [7533fd66] 起保留为后备。

## 3. `class_alias` 运行时类别名

运行时别名注册（门面/兼容层常见写法）此前无法从别名调用点跳到原类：

```php
// 兼容层里注册的别名（三种形态都识别）
class_alias(\think\Db::class, 'Db');          // ::class 常量
class_alias('app\\extend\\OldService', 'NewName');   // 字符串（含转义解码）
use think\Db as TD;
class_alias(TD::class, 'Db2');                // use 别名包裹的原类
```

之后的调用点可以直接跳到**原类声明**：

```php
Db::query('select 1');   // ✅ 点击 Db → 跳 \think\Db 声明处
```

索引阶段扫描每个 `class_alias(...)` 调用建「别名 → 原类」边表，随索引失效；跳转链最末兜底，显式通道命中的目标永远不会被别名改写。自 [d834f09f] 起支持。

## 4. 动态 `new $var`（可变类名）

可变类名没有静态类型，此前没有通道处理（或只能跳到变量赋值行）。现在会收集同作用域里的赋值候选：

```php
$c = 'App\Farewell';            // 或 $c = \App\Farewell::class;
$obj = new $c();                // ✅ 点击 new $c 的 $c → 跳 App\Farewell 声明
```

规则：

- 候选来源：同函数作用域优先（字符串、`::class`），为空时放宽到全文件；
- **多个候选返回多个 Location**（编辑器弹列表让你选），绝不猜单一答案；零候选不返回；
- 候选字符串按字面使用，不再二次解析前缀（避免 `App\App\Farewell` 双重命名空间误拼）。

自 [a0041c2a] 起支持。

## 5. `@mixin` 尾随别名（`@mixin \Ns\Class Alias`）

带尾随别名时，成员此前会从补全里消失（别名串污染了解析）。现在：

```php
/**
 * @mixin \App\Feature MixAlias
 */
class Container {}

$c = new Container();
$c->doSomething();
// ✅ 补全列表出现 MixAlias->doSomething / doSomething，hover 前缀用别名
// ✅ 点击成员也可跳到 \App\Feature::doSomething()

/** @mixin \App\Feature */   // 无别名 = 完全维持旧行为
```

自 [84c00370] 起支持（补全、悬停、成员解析三处同步）。

## 6. `@method static` 虚拟方法：精确跳转 + 全工作区查找引用

门面类用 `@method static` 声明转发到 `__callStatic` 的虚拟方法（ThinkPHP 5 的 `Db` 类同族约 30 个标签，全项目调用点数千处）。此前光标放在标签上或调用点上都没有结果：

```php
// thinkphp/library/think/Db.php
/**
 * @method static Query name(string $name) 指定数据表（不含前缀）
 * @method static Query table(string $table)
 */
class Db {}
```

现在两个方向都通：

```php
Db::name('order')->where('id', 1)->find();
// ✅ 光标在调用点的 name 上 → 查找引用返回全工作区所有 Db::name( 调用点
// ✅ 光标在 @method 标签的 name 上 → definition/declaration 返回精确标签 token；
//    编辑器对这种「自指」目标自动转 Show Usages 弹可选列表
```

调用点形态覆盖：`Db::name(`、`\think\Db::name(`、`use think\Db as DB;` 后的 `DB::name(`、同命名空间裸名、`use think\{Db, Query};` 组导入；注释/字符串/heredoc 天然排除。

**边界**（有意不做，防止误报）：动态成员调用 `$db->name(`；类内的 `self::` / `static::` / `parent::`；use 导入行与无 `(` 的非调用提及；子类继承调用点。虚拟方法名是保留字（如 `list`）也能命中。

真实方法优先：同名真实方法存在时（本类 → trait → 父类 → 接口）优先返回真实声明，虚拟标签让位。自 [d5bdbf26] 起支持。

## 7. trait 内 `@method` 标签的引用 + 与 `@mixin` 共存

模型公共 trait 用 `@method` 族暴露查询方法，`@mixin` 把 Query 成员带进来。此前：光标放在 trait 的 `where` 标签上查找引用为空，而且 `@mixin` 会抢占同名标签。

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
// ✅ 光标在 trait 的 @method where 标签上 → 查找引用返回全部使用者调用点（直接 use + 继承链间接使用者）
// ✅ @mixin 与同名 @method 标签共存，互不抢占
```

自 [90a8dc80] 起支持。

## 8. 完全限定 trait `use` 跳转（全项目索引）

`use \app\common\traits\model\ModelTrait;` 这种完全限定形态此前依赖 Composer 映射，框架装在 vendor 外时整条链断裂：

```php
namespace think;

abstract class Model implements \JsonSerializable, \ArrayAccess
{
    use \app\common\traits\model\ModelTrait;   // ✅ 点击 → 跳 trait 声明
}
```

全项目索引：从项目根扫描全部 PHP 文件建 FQN → 声明映射（不读 composer.json；vendor、被 gitignore 的目录也入索引，仅跳过 `.git` 等 VCS/IDE 元数据目录与嵌套的独立 git 检出），文件增删改全同步，项目结构变化自动重建缓存。类体内 `use` 与顶部导入行都可跳。自 [11ac5424] 起支持。

## 9. ORM 关联字符串跳转：`with('user')` → `user()` 方法

字符串实参没有类型，LSP 默认不给目标。现在关联词调用的字符串实参可以直接跳到接收方的同名方法：

```php
$product->with('user');      // ✅ 点击 'user' → 跳 Product::user() 声明
Product::with('order');      // ✅ 静态形态同样可跳

// 声明侧（Laravel belongsTo/hasMany、ThinkPHP hasOne 均适用）
public function user() { return $this->belongsTo(User::class); }
```

识别的关联词：`with`、`hasOne`、`belongsTo`、`hasMany`、`hasOneThrough`、`hasManyThrough`、`belongsToMany`、`morphOne` 等——**无框架检测门禁**，任何 ORM 只要方法名匹配就生效；同名真实方法不存在时不猜。自 [ec5b8e6d] 起支持。

## 10. 类重命名：类文件改名 + docblock/字符串 FQN 同步

对类执行 rename 时，除符号引用外还同步做两件事：

```php
// rename App\Service\OldService → NewService：
// ① 类文件 OldService.php 同步改名为 NewService.php（documentChanges 携带 RenameFile）
// ② 全工作区 docblock 与字符串里的旧 FQN 同步更新：
/** @param App\Service\OldService $s */   // → 自动改写
$cls = 'App\Service\OldService';          // → 自动改写
```

白名单约束（避免误迁移）：只改短名（新名必须是裸标识符）；旧文件名主干须与旧类短名一致；路径在 `vendor/` 下不迁移；编辑器需声明 `documentChanges` + `rename` 资源操作能力，否则只做文本编辑。docblock/字符串通道匹配 `\Old` 与 `Old` 两种形态，边界（`App\Old\Sub`、插值、转义）不误伤。自 [bdac6a90] 起支持。

## 11. 内置/扩展符号跳转（stub 物化）

`uniqid()`、`preg_match()`、`new \Redis` 的成员此前 definition 返回空——引擎给的是编译期内嵌 stub 的**相对虚拟路径**，无法转成 LSP 位置。现在按需物化：

```php
$redis = new \Redis();
$redis->eval($script);   // ✅ 跳物化后的 Redis stub 声明
uniqid();                // ✅ 跳 stub 函数声明
preg_match($re, $s);     // ✅ 同上
```

stub 物化到用户缓存目录 `<cache>/php-lsp/<schema>/stubs/<stamp>/`（stamp 为内嵌 stub 集合的哈希），目录可安全清理、下次跳转自动重写；内容不一致时自动覆写。自 [5089a4fc] 起支持（缓存 schema 同步升级于 [2dc96b4b]）。

> 注意：`$redis` 变量能拿到 `\Redis` 类型，取决于赋值右侧的返回类型解析——见 §14 关于条件定义函数的限制。

## 12. 「未定义类」诊断假阳性抑制

同屏自相矛盾曾很常见：诊断报 `Class think\Db does not exist`，同一位置的跳转却成功。现在语义诊断发布前会用工作区索引复核：`UndefinedClass` / `UndefinedDocblockClass` / `UndefinedThrowsDocblock` 三类诊断，只要索引里能解析到该类名就判假阳性剔除；真缺失的类照常报；QuickFix 的「Add use」建议不受过滤影响。自 [9811f014] 起支持。

## 13. 链式调用的联合类型收窄（真实方法优先）

模型与 Query 同名方法并存时（`Order|Query` 联合接收方调 `order()`），返回类型此前会合并两侧。现在**真实方法优先**：本类/trait/父类/接口存在同名真实方法时只取真实方法侧的返回类型：

```php
$query = OrderModel::where('status', 1);   // Order|Query
$orders = $query->order('id', 'asc')       // 收窄为 think\db\Query（@return $this）
                ->limit(10)->select();
```

自 [90a8dc80] 起支持。

## 14. 已知限制

以下能力当前版本**不内置**，给出可用的替代写法。类型推断基于上游 mir-analyzer 0.102.0，本仓库未修改引擎行为。

### 条件定义函数的返回类型推断

```php
// common.php —— 引擎不穿透 if 守卫做函数体推断
if (!function_exists('getRedis')) {
    function getRedis() {
        $redis = new \Redis();
        // ...
        return $redis;
    }
}

$redis = getRedis();
$redis->eval($script);   // ❌ 类型未知，成员无跳转
```

**替代写法**：给函数加 `@return` 注解——

```php
/** @return \Redis|null */
function getRedis() { ... }

$redis = getRedis();
$redis->eval($script);   // ✅ 恢复跳转（§11 的 stub 物化随之生效）
```

### `@property` 无 `$` 名称（ThinkPHP 风格）

```php
/** @property string third_order_sn */      // ⚠️ 当前不解析（名称无 $ 前缀）
/** @property string $third_order_sn */     // ✅ 标准形态，属性访问可跳到标签
```

模型属性标签跳转要求标准 PHPDoc 形态：`@property string $name`（`@property-read` / `@property-write` 同理）。

### foreach 元素类型（复杂联合返回）

```php
$orders = $query->order('id', 'asc')->select();
// select() 的 docblock 返回是复杂联合：Collection|false|Model[]|$this[] ……

foreach ($orders as $order) {
    $order->third_order_sn;   // ⚠️ 元素类型可能解析不出 → 属性无跳转
}
```

简单数组类型（`@return Order[]`）的 foreach 元素推断由上游引擎支持；**复杂联合返回**（多原子合并）与**框架集合类容器装饰**（`think\Collection` 等 `ArrayAccess`/`IteratorAggregate` 包装）当前不内置。**替代写法**：循环前加 `@var`——

```php
/** @var Order[] $orders */
foreach ($orders as $order) {
    $order->third_order_sn;   // ✅ 跳到 Order 的 @property 标签
}
```

### `@mixin` 目标成员的 `$this` 绑定

`@mixin` 目标类的方法返回 `$this` / `static` 时，`$this` 按目标类自身解释（沿本类 → trait → 父类 → 接口祖先链回退绑定的语义未内置）。影响：`@mixin \think\db\Query` 后 `Query` 里 `@return $this` 的方法，链式收窄可能停在 `Query` 而不是宿主模型。缓解：`$query->order(...)` 这类同名场景已被 §13 的「真实方法优先」收窄兜住；确有需要时在调用链上补 `@var` 注解。

## 相关提交

| 提交 | 内容 |
|---|---|
| `84c00370` | `@mixin Target Alias` 尾随别名的成员补全与解析 |
| `bdac6a90` | PSR-4 类重命名：类文件改名与 docblock/字符串 FQN 同步 |
| `a0041c2a` | `new $var` 动态类名跳转 |
| `d834f09f` | `class_alias` 别名边表与兜底解析 |
| `7533fd66` | Composer 生成文件兜底（vendor 外框架 autoload 解析） |
| `9811f014` | 未定义类诊断误报抑制 |
| `ec5b8e6d` | 通用（框架无关）ORM 关联字符串跳转 |
| `d5bdbf26` | `@method` 虚拟方法导航与引用（精确 token + 真实方法优先） |
| `90a8dc80` | `@mixin` 与 `@method` 共存、trait `@method` 引用、真实方法优先收窄 |
| `11ac5424` | 全项目索引与限定名 trait 导航（去 Composer 依赖） |
| `5089a4fc` | stub 符号跳转修复（虚拟路径物化） |
| `2dc96b4b` | 缓存 schema 升级（v7→v8，防旧缓存掩盖新行为） |
