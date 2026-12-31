# php-lsp

[English](README.md) | [简体中文](README.zh-CN.md)

> 用 Rust 编写的高性能 PHP 语言服务器。

[![Build](https://github.com/jorgsowa/php-lsp/actions/workflows/release.yml/badge.svg)](https://github.com/jorgsowa/php-lsp/actions/workflows/release.yml)
[![Crates.io](https://img.shields.io/crates/v/php-lsp.svg)](https://crates.io/crates/php-lsp)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)

**[文档站](https://jorgsowa.github.io/php-lsp)** · [快速上手](https://jorgsowa.github.io/php-lsp/getting-started/) · [功能特性](https://jorgsowa.github.io/php-lsp/features/) · [编辑器与 AI 客户端](https://jorgsowa.github.io/php-lsp/editors/) · [配置](https://jorgsowa.github.io/php-lsp/configuration/) · [架构](https://jorgsowa.github.io/php-lsp/architecture/) · [参与贡献](CONTRIBUTING.md)

---

php-lsp 是一个功能完备的 PHP LSP 实现：跨文件的实时诊断、类型感知补全、代码导航与重构——用 Rust 编写，内存占用低、启动快、没有 GC 停顿。

**独到的长处：**

- **完整支持 LSP 3.17 规范** — 调用层级、类型层级、语义标记（semantic tokens）、内嵌提示（inlay hints）、选区范围、关联编辑等等——这些能力在同类服务器那里要么锁在付费档位里，要么干脆没做
- **丰富的代码操作** — 提取变量/方法/常量/接口、内联变量、生成构造函数/getter/setter、实现缺失的方法、构造器参数提升、`switch` 转 `match`、闭包转箭头函数、整理 import、生成/更新 PHPDoc、补充返回类型，全部免费
- **清晰的职责分离** — 解析（[php-rs-parser](https://crates.io/crates/php-rs-parser)、[php-ast](https://crates.io/crates/php-ast)）与静态分析（[mir-php](https://github.com/jorgsowa/mir)）各自是独立的 crate，LSP 层保持轻量，只专注协议功能本身
- **Rust 原生性能** — 基于 tokio 的异步优先设计，用 dashmap 实现无锁文档存储，全程没有 GC 停顿
- **补全有深度** — 类型感知的 `->` / `::` 链式补全、`match` 枚举成员补全、自动插入 `use`、驼峰/下划线模糊匹配
- **分层诊断，而非二选一** — 内置的 `mir` 分析器零配置开箱即用；项目自己的 PHPStan/PHPCS 配置可以作为可选叠加层（`externalTools`）接进来，而不是取而代之——用了一个，不必放弃另一个
- **对 Laravel 友好** — 路由/视图/翻译/env/资源的字符串键补全、导航与缺键警告、`->middleware(...)` 别名解析，并为缺失路由、Facade 转依赖注入、未防护的批量赋值提供快速修复；`$request` 字段补全与验证规则生成补齐了请求处理的最后一环
- **支持 Blade 模板** — 在 `{{ }}` / `{!! !!}` 表达式内对 `route()` / `view()` / `config()` / `asset()` / `env()` / `trans()` 提供补全、悬停、跳转定义和文档链接；支持 `@include` / `@extends` / `@each` / `@component` / `@livewire` 指令与 `<x-alert>` / `<x-forms.input>` / `<livewire:counter>` 组件标签——通过 `resources/views` 解析匿名 Blade 组件与 Livewire 纯视图组件，找不到匹配视图时回退到 `App\View\Components\*` / `App\Livewire\*` 类组件

---

## 安装

```bash
cargo install php-lsp
```

也可以从 [Releases](https://github.com/jorgsowa/php-lsp/releases) 下载预编译二进制（macOS、Linux、Windows），放到 `PATH` 里。

装有 Nix 或在 NixOS 上：

```bash
nix run github:jorgsowa/php-lsp
```

验证：

```bash
php-lsp --version
```

完整的安装说明见 **[快速上手](https://jorgsowa.github.io/php-lsp/getting-started/)**。

---

## 编辑器配置

| 编辑器 | 配置方式 |
|---|---|
| VS Code | [php-lsp](https://marketplace.visualstudio.com/items?itemName=jorgsowa.php-lsp) 扩展（[源码](https://github.com/jorgsowa/php-lsp-vscode-plugin)） |
| Neovim 0.11+ | 原生 `vim.lsp.enable` |
| Neovim 0.10 | 在 `FileType` 自动命令里用 `vim.lsp.start` |
| Zed | `~/.config/zed/settings.json` 里的 `lsp` 块 |
| Cursor | Settings → Features → Language Servers |
| PhpStorm | [php-lsp](https://plugins.jetbrains.com/plugin/31223-php-lsp) 插件（[源码](https://github.com/jorgsowa/php-lsp-phpstorm-plugin)） |
| OpenIDEA | `languages/php.toml` 里的 `[[language-servers]]` — 参见 [OpenIDEA 指南](docs/openidea.zh-CN.md)（[English](docs/openidea.md)） |
| Claude Code | 先 `claude plugin marketplace add https://github.com/jorgsowa/claude-php-lsp-plugin`，再 `claude plugin install php-lsp` |
| OpenCode | `opencode.json` 里的 `lsp` 块 |

各编辑器的配置片段：**[编辑器与 AI 客户端](https://jorgsowa.github.io/php-lsp/editors/)**。OpenIDEA 的安装配置参见 [docs/openidea.zh-CN.md](docs/openidea.zh-CN.md)（[English](docs/openidea.md)）。

跳转定义的常见写法与近期修复记录：参见 [docs/navigation.zh-CN.md](docs/navigation.zh-CN.md)（[English](docs/navigation.md)）。

---

## 配置

通过 `initializationOptions` 传参：

```json
{
  "phpVersion": "8.2",
  "excludePaths": ["cache/*", "storage/*"],
  "diagnostics": {
    "deprecatedCalls": false
  }
}
```

`phpVersion` 可以不填——服务器会按优先级自动探测：先看工作区根目录 `.php-lsp.json` 里的 `phpVersion`，再看 `composer.json` 的 `config.platform.php`（显式平台锁定），然后是 `$PATH` 上的 `php` 可执行文件（实际运行时版本），再退回 `composer.json` 的 `require.php`（兼容范围，最后手段），都没有才默认 `8.5`。探测到的版本与来源会记录在启动日志里。需要覆盖时可以显式设置 `phpVersion`，比如 PHP 跑在 Docker 里的时候。

所有配置项（含各诊断项的开关）见 **[配置](https://jorgsowa.github.io/php-lsp/configuration/)**。

---

## 参与贡献

见 **[CONTRIBUTING.md](CONTRIBUTING.md)**。动手做非琐碎改动之前请先开一个 issue。PR 需要 `cargo test` 全绿、`cargo clippy -- -D warnings` 无告警。

---

## 许可证

[MIT](LICENSE)
