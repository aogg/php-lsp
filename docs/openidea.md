# Using php-lsp with OpenIDEA

[English](openidea.md) | [简体中文](openidea.zh-CN.md)

[← Back to README](../README.md)

---

OpenIDEA registers language servers through language-definition TOML files (`php.toml` for PHP). This guide walks through installing php-lsp, pointing OpenIDEA's PHP definition at it, and verifying the setup. It applies to every platform OpenIDEA runs on.

## 1. Prerequisites

Install the php-lsp binary first — OpenIDEA does not bundle it.

**Option A — Cargo (recommended):**

```bash
cargo install php-lsp
```

This installs the binary to `~/.cargo/bin`. Make sure that directory is on your `PATH` (the Rust installer usually adds it for you).

**Option B — Pre-built binary:** download a package from [Releases](https://github.com/jorgsowa/php-lsp/releases). Archives are named `php-lsp-<target>.tar.gz` on macOS/Linux and `php-lsp-<target>.zip` on Windows, and each one ships with a `.sha256` checksum file — verify the download against it. Extract the archive and place the binary somewhere on your `PATH`, for example:

```bash
sudo mv php-lsp /usr/local/bin/php-lsp
```

Adjust the location to whatever your setup prefers; just remember the final path, because you will need it in `php.toml`.

## 2. Verify the binary

```bash
php-lsp --version
```

This should print a version string.

php-lsp speaks the Language Server Protocol over stdio. It starts **without any command-line arguments** — `--version` / `-V` are the only flags it supports. Whatever launches it only needs to know the path to the binary; OpenIDEA will do exactly that.

## 3. Locate OpenIDEA's language-definition directory

User language definitions live in a per-platform directory:

| Platform | Directory |
|---|---|
| Windows (desktop app) | `%APPDATA%\ai.l0ng.openidea\languages\` |
| macOS (desktop app) | `~/Library/Application Support/ai.l0ng.openidea/languages/` |
| Linux (desktop app) | `~/.config/ai.l0ng.openidea/languages/` |
| Headless / web service mode (`openidea-server`) | `<home>/config/languages/` |

For `openidea-server`, `<home>` is resolved from the `--home` argument, then the `OPENIDEA_SERVER_HOME` environment variable, and defaults to `~/.openidea` when neither is set.

If the directory or a `php.toml` in it does not exist yet, just create them. A user-supplied `php.toml` with an `id` matching a built-in language **overrides** OpenIDEA's built-in PHP definition — which is exactly what we want here.

## 4. Register php-lsp in php.toml

Create or edit `php.toml` in the directory from the previous step, with the following content:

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

The top-level fields describe the PHP language itself: the file `extensions` it handles, the `first-line` pattern used to detect PHP content, the `line-comment` / `block-comment` tokens, `indent` settings, and the `tree-sitter` grammar to use.

The `[[language-servers]]` block is where php-lsp gets wired in:

- **Order matters.** Entries are tried in order, and the first one whose `command` actually resolves is the one used. Add further servers below the first and mark each backup with `fallback = true` — they only take over when the primary cannot be resolved.
- **`command` should be an absolute path**, pointing at where *your* binary actually lives (`~/.cargo/bin/php-lsp`, `/usr/local/bin/php-lsp`, …). A bare command name also works as long as it resolves on `PATH`, but an absolute path is more robust.
- **`args` stays empty.** php-lsp needs no startup flags — it communicates over stdio.
- **On Windows, write paths as TOML literal (single-quoted) strings** so backslashes need no escaping:

  ```toml
  command = 'C:\Users\you\.cargo\bin\php-lsp.exe'
  ```

- **`root-markers` tells php-lsp what a project root looks like.** `["composer.json", ".php-lsp.json"]` fits most PHP projects; add or remove entries to taste (for example, add `index.php` for classic layouts without Composer).
- `install-hint` is the suggestion surfaced when the server cannot be resolved, and `resync-on-configuration` makes the server resync when its configuration changes.

## 5. Restart OpenIDEA

Language definitions are read **once, at startup**. After changing `php.toml`, restart OpenIDEA — the change does not apply to a running instance.

## 6. Project-level configuration

php-lsp reads `.php-lsp.json` at the workspace root: `phpVersion`, `excludePaths`, `diagnostics` and more. See the [Configuration reference](https://jorgsowa.github.io/php-lsp/configuration/) for every option.

One option worth knowing is the PHP version detection order: `phpVersion` in `.php-lsp.json` → `config.platform.php` in `composer.json` → the `php` binary on `PATH` → default `8.5`.

## 7. Troubleshooting

Work through these in order:

1. **Does the binary run at all?** Run `php-lsp --version` in a terminal. If that fails, fix the installation first (check that the directory containing the binary is on your `PATH`).
2. **Is `command` correct?** Open `php.toml` and confirm the absolute path points at the real binary location on your machine. (`which php-lsp` on macOS/Linux, `where php-lsp` on Windows, tells you where it is.)
3. **Is a project root detected?** php-lsp attaches to a workspace only when one of the `root-markers` files (e.g. `composer.json`) exists at the folder you opened.
4. **Did you restart?** `php.toml` is only read at startup. Changes to it require restarting OpenIDEA.
5. **Turn on debug logging.** `RUST_LOG=php_lsp=debug php-lsp` makes the server emit its tracing logs as JSON on stderr — start it this way from a terminal and you can see exactly what it is doing. (PowerShell: `$env:RUST_LOG = "php_lsp=debug"` first.)
