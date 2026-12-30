# 在 OpenIDEA 中使用 php-lsp

[English](openidea.md) | [简体中文](openidea.zh-CN.md)

[← 返回 README](../README.md)

---

OpenIDEA 通过语言定义 TOML 文件（PHP 对应 `php.toml`）来注册语言服务器。本指南带你完成三件事：安装 php-lsp、把 OpenIDEA 的 PHP 定义指向它、验证配置生效。内容适用于 OpenIDEA 支持的所有平台。

## 1. 前置条件

先安装 php-lsp 二进制——OpenIDEA 不自带它。

**方式一：Cargo（推荐）**

```bash
cargo install php-lsp
```

二进制会装到 `~/.cargo/bin`。确认这个目录在 `PATH` 上（Rust 安装器通常会自动加好）。

**方式二：预编译包** — 从 [Releases](https://github.com/jorgsowa/php-lsp/releases) 下载。macOS/Linux 是 `php-lsp-<target>.tar.gz`，Windows 是 `php-lsp-<target>.zip`，每个包都配有对应的 `.sha256` 校验文件——下载后先校验再解压。解压后把二进制放到 `PATH` 上的某个位置，例如：

```bash
sudo mv php-lsp /usr/local/bin/php-lsp
```

放哪里按你自己的习惯来；只要记住最终路径，后面写 `php.toml` 时要用。

## 2. 验证二进制

```bash
php-lsp --version
```

应当输出一个版本号。

php-lsp 走 stdio 通信（Language Server Protocol），启动**不需要任何命令行参数**——`--version` / `-V` 是它仅支持的两个参数。启动它的程序只需要知道二进制的路径即可，OpenIDEA 正是这么做的。

## 3. 找到 OpenIDEA 的语言定义目录

用户语言定义放在按平台区分的目录里：

| 平台 | 目录 |
|---|---|
| Windows（桌面版） | `%APPDATA%\ai.l0ng.openidea\languages\` |
| macOS（桌面版） | `~/Library/Application Support/ai.l0ng.openidea/languages/` |
| Linux（桌面版） | `~/.config/ai.l0ng.openidea/languages/` |
| 无头 / web 服务模式（`openidea-server`） | `<home>/config/languages/` |

`openidea-server` 的 `<home>` 按 `--home` 参数 → 环境变量 `OPENIDEA_SERVER_HOME` → 默认 `~/.openidea` 的顺序解析。

如果目录或其中的 `php.toml` 还不存在，直接新建即可。用户的 `php.toml` 只要 `id` 与内置语言相同，就会**覆盖** OpenIDEA 内置的 PHP 定义——这正是我们要做的。

## 4. 在 php.toml 中注册 php-lsp

在上一步找到的目录里新建或编辑 `php.toml`，内容如下：

```toml
id = "php"
name = "PHP"
extensions = ["php", "phtml", "php3", "php4", "php5", "phps", "phpt"]
first-line = "^(<\\?php|#!.*\\bphp\\b)"
line-comment = "//"
block-comment = ["/*", "*/"]
indent = { tab-size = 4, insert-spaces = true }
ui-mode = "PHP"
tree-sitter = "php"

[[language-servers]]
name = "php-lsp"
command = "/usr/local/bin/php-lsp"
args = []
root-markers = ["composer.json", ".php-lsp.json"]
install-hint = "cargo install php-lsp"
resync-on-configuration = true
```

顶层字段描述的是 PHP 语言本身：它处理的文件 `extensions`（扩展名）、用来识别 PHP 内容的 `first-line` 首行正则、`line-comment` / `block-comment` 注释符、`indent` 缩进设置，以及使用的 `tree-sitter` 语法。

`[[language-servers]]` 块才是接入 php-lsp 的地方：

- **顺序有讲究。** 条目按顺序依次尝试，第一个 `command` 能真正解析到的才会生效。要配备用服务器就排在第一个后面，并给每个备用项标 `fallback = true`——它们只在主服务器解析不到时顶上。
- **`command` 建议写绝对路径**，指向你机器上二进制的真实位置（`~/.cargo/bin/php-lsp`、`/usr/local/bin/php-lsp` 等）。写命令名也行，只要它在 `PATH` 上能解析到；但绝对路径更稳。
- **`args` 留空。** php-lsp 不需要任何启动参数——它走 stdio 通信。
- **Windows 下路径用 TOML 字面量字符串（单引号）**，反斜杠不用转义：

  ```toml
  command = 'C:\Users\you\.cargo\bin\php-lsp.exe'
  ```

- **`root-markers` 告诉 php-lsp 什么样的目录算项目根。** `["composer.json", ".php-lsp.json"]` 覆盖大多数 PHP 项目；可以按需增删（比如传统布局没有 Composer，就补一个 `index.php`）。
- `install-hint` 是服务器解析不到时展示的安装提示；`resync-on-configuration` 表示配置变化时让服务器重新同步。

## 5. 重启 OpenIDEA

语言定义**只在启动时读取一次**。改完 `php.toml` 必须重启 OpenIDEA——改动对运行中的实例不生效。

## 6. 项目级配置

php-lsp 会读取工作区根目录的 `.php-lsp.json`：`phpVersion`、`excludePaths`、`diagnostics` 等。全部选项见[配置参考](https://jorgsowa.github.io/php-lsp/configuration/)。

有一个值得知道的点——PHP 版本探测顺序：`.php-lsp.json` 里的 `phpVersion` → `composer.json` 的 `config.platform.php` → `PATH` 上的 `php` 可执行文件 → 默认 `8.5`。

## 7. 故障排查

按顺序逐项检查：

1. **二进制本身能跑吗？** 在终端里执行 `php-lsp --version`。跑不起来就先解决安装问题（检查二进制所在目录是否在 `PATH` 上）。
2. **`command` 写对了吗？** 打开 `php.toml`，确认绝对路径指向你机器上二进制的真实位置。（macOS/Linux 用 `which php-lsp`，Windows 用 `where php-lsp`，可以查到实际位置。）
3. **项目根识别到了吗？** php-lsp 只在打开的文件夹里存在 `root-markers` 之一的文件（如 `composer.json`）时才会接入工作区。
4. **重启过吗？** `php.toml` 只在启动时读取，改完必须重启 OpenIDEA。
5. **打开调试日志。** `RUST_LOG=php_lsp=debug php-lsp` 会让服务器把 tracing 日志以 JSON 形式打到 stderr——从终端这样启动它，就能看清它到底在干什么。（PowerShell 先执行 `$env:RUST_LOG = "php_lsp=debug"`。）
