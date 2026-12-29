//! Fallback autoload resolution from Composer's *generated* files.
//!
//! `mir_analyzer::Psr4Map` only understands the plain `vendor/<package>`
//! layout, so projects whose custom installers move packages elsewhere
//! (ThinkPHP unpacks the framework into the project root's `thinkphp/`;
//! FastAdmin bundles it the same way) fail to resolve even though
//! `vendor/composer/` knows exactly where every package went. This module
//! reads what Composer generates for the PHP autoloader itself:
//!
//! - `vendor/composer/autoload_psr4.php` and the `$prefixDirsPsr4` map in
//!   `autoload_static.php` — the PSR-4 prefix → base-dir tables PHP loads,
//! - `vendor/composer/installed.json` — per-package `install-path` (custom
//!   installers rewrite it away from `vendor/<name>`) plus the package's own
//!   `psr-4`,
//! - `vendor/composer/autoload_classmap.php` and `$classMap` in
//!   `autoload_static.php` — FQN → file,
//! - `vendor/composer/autoload_files.php` and `$files` in
//!   `autoload_static.php` — the `autoload.files` require list.
//!
//! Resolution mirrors the runtime autoloader's order (longest PSR-4 prefix,
//! then package-local PSR-4, then classmap, then `files`) but only ever runs
//! as a *fallback*: the primary map is consulted first and keeps priority.
//! Everything here is best-effort by design — a missing or half-understood
//! generated file contributes no candidates instead of failing the lookup,
//! and a candidate only ever resolves to a file that exists on disk.
// Fallback composer-generated autoload data; the fork's project-index
// resolution replaced its callers, so nothing in the lib reaches it today
// on any target.
#![allow(dead_code)]

use std::path::{Path, PathBuf};

/// Fallback autoload data for one composer root. Cached inside
/// [`crate::lang::autoload::Psr4Map`] and rebuilt by the same `Psr4Inputs`
/// invalidation path as the primary map (`did_change_watched_files` →
/// `reload_project_metadata`, which already treats everything directly under
/// `vendor/composer/` as map-changing input).
#[derive(Debug, Default)]
pub(crate) struct ComposerGenerated {
    /// PSR-4 prefix → candidate base dirs, sorted longest-prefix-first.
    psr4: Vec<(String, Vec<PathBuf>)>,
    /// FQN → candidate files from the generated classmaps.
    classmap: Vec<(String, Vec<PathBuf>)>,
    /// `autoload.files` require list.
    files: Vec<PathBuf>,
    /// `installed.json` packages whose own `psr-4` table applies, with every
    /// relative dir already joined against the package's `install-path`-
    /// resolved directory and normalized.
    packages: Vec<PackagePsr4>,
}

/// One `installed.json` package's PSR-4 table (longest-prefix-first).
#[derive(Debug)]
struct PackagePsr4 {
    entries: Vec<(String, Vec<PathBuf>)>,
}

impl ComposerGenerated {
    /// Read every generated file for `root`. Missing files (a project without
    /// `vendor/`, or a Composer feature the project doesn't use) simply
    /// contribute nothing.
    pub(crate) fn load(root: &Path) -> Self {
        let vendor_dir = root.join("vendor");
        let composer_dir = vendor_dir.join("composer");
        // The path variables the generated files define at their top.
        let vendor_dir_s = vendor_dir.to_string_lossy().into_owned();
        let base_dir_s = root.to_string_lossy().into_owned();
        let dir_const_s = composer_dir.to_string_lossy().into_owned();
        let ctx = MapCtx {
            vendor_dir: &vendor_dir_s,
            base_dir: &base_dir_s,
            dir_const: &dir_const_s,
        };

        let mut generated = ComposerGenerated::default();

        // PSR-4 prefixes from the two generated maps. Entries are merged so a
        // prefix spelled in either file gains both files' candidate dirs.
        for (text, marker) in [
            (
                read_generated(&composer_dir.join("autoload_psr4.php")),
                "return",
            ),
            (
                read_generated(&composer_dir.join("autoload_static.php")),
                "public static $prefixDirsPsr4",
            ),
        ] {
            for (key, values) in parse_array(&text, marker, &ctx) {
                let Some(prefix) = key else { continue };
                let dirs: Vec<PathBuf> = values.iter().map(|v| make_path(root, v)).collect();
                if dirs.is_empty() {
                    continue;
                }
                merge_psr4(&mut generated.psr4, prefix, dirs);
            }
        }
        generated
            .psr4
            .sort_by_key(|(prefix, _)| std::cmp::Reverse(prefix.len()));

        // Classmaps: FQN → file from both spellings.
        for (text, marker) in [
            (
                read_generated(&composer_dir.join("autoload_classmap.php")),
                "return",
            ),
            (
                read_generated(&composer_dir.join("autoload_static.php")),
                "public static $classMap",
            ),
        ] {
            for (key, values) in parse_array(&text, marker, &ctx) {
                let Some(fqn) = key else { continue };
                let files: Vec<PathBuf> = values.iter().map(|v| make_path(root, v)).collect();
                if !files.is_empty() {
                    generated.classmap.push((fqn, files));
                }
            }
        }

        // The `autoload.files` require list (bare expressions, no keys).
        for (text, marker) in [
            (
                read_generated(&composer_dir.join("autoload_files.php")),
                "return",
            ),
            (
                read_generated(&composer_dir.join("autoload_static.php")),
                "public static $files",
            ),
        ] {
            for (key, values) in parse_array(&text, marker, &ctx) {
                if key.is_some() {
                    continue;
                }
                generated
                    .files
                    .extend(values.iter().map(|v| make_path(root, v)));
            }
        }

        // installed.json: packages that custom installers moved elsewhere.
        // Composer 2 keeps it in vendor/composer; very old layouts put it in
        // vendor/ directly — try both.
        for path in [
            composer_dir.join("installed.json"),
            vendor_dir.join("installed.json"),
        ] {
            let json = match serde_json::from_str::<serde_json::Value>(&read_generated(&path)) {
                Ok(json) => json,
                Err(_) => continue,
            };
            load_installed_packages(&json, &composer_dir, &mut generated.packages);
        }

        generated
    }

    /// Fallback resolution for `fqn`, mirroring the Composer runtime
    /// autoloader's order: generated PSR-4 (longest prefix wins), then the
    /// installed packages' own PSR-4 with `install-path` applied, then the
    /// generated classmaps, then the `autoload.files` manifest. Only existing
    /// files are returned.
    pub(crate) fn resolve(&self, fqn: &str) -> Option<PathBuf> {
        let fqn = fqn.trim_start_matches('\\');
        if fqn.is_empty() {
            return None;
        }
        lookup_psr4(&self.psr4, fqn)
            .or_else(|| {
                self.packages
                    .iter()
                    .find_map(|pkg| lookup_psr4(&pkg.entries, fqn))
            })
            .or_else(|| lookup_classmap(&self.classmap, fqn))
            .or_else(|| lookup_files(&self.files, fqn))
    }
}

/// Collects `packages[]` entries whose `install-path` applies. Composer 2
/// writes `packages` as an array in `vendor/composer/installed.json` with
/// install paths relative to it (`../../thinkphp` for a framework unpacked
/// into the project root); some older layouts use an object keyed by package
/// name instead.
fn load_installed_packages(
    json: &serde_json::Value,
    composer_dir: &Path,
    out: &mut Vec<PackagePsr4>,
) {
    let Some(packages) = json.get("packages") else {
        return;
    };
    let entries: Vec<&serde_json::Value> = match packages {
        serde_json::Value::Array(a) => a.iter().collect(),
        serde_json::Value::Object(o) => o.values().collect(),
        _ => return,
    };
    for pkg in entries {
        // install-path is relative to vendor/composer. Only packages that
        // carry the field are interesting here: the plain `vendor/<name>`
        // layout is the primary map's territory (mir already resolves it).
        let Some(rel) = pkg.get("install-path").and_then(|p| p.as_str()) else {
            continue;
        };
        // Custom installers write forms like `../../thinkphp`; the `..`
        // segments are resolved textually by `normalize`.
        let pkg_dir = normalize(&composer_dir.join(rel));
        let Some(psr4) = pkg.pointer("/autoload/psr-4").and_then(|m| m.as_object()) else {
            continue;
        };
        let mut table: Vec<(String, Vec<PathBuf>)> = Vec::new();
        for (ns, targets) in psr4 {
            let mut dirs = Vec::new();
            match targets {
                serde_json::Value::String(s) => dirs.push(pkg_dir.join(s)),
                serde_json::Value::Array(a) => {
                    for s in a {
                        if let Some(s) = s.as_str() {
                            dirs.push(pkg_dir.join(s));
                        }
                    }
                }
                _ => {}
            }
            let dirs: Vec<PathBuf> = dirs.iter().map(|d| normalize(d)).collect();
            if dirs.is_empty() {
                continue;
            }
            table.push((ensure_trailing_backslash(ns), dirs));
        }
        if table.is_empty() {
            continue;
        }
        table.sort_by_key(|(prefix, _)| std::cmp::Reverse(prefix.len()));
        out.push(PackagePsr4 { entries: table });
    }
}

/// Longest-prefix PSR-4 lookup over a table sorted longest-prefix-first: the
/// first matching entry whose namespace remainder maps onto an existing file
/// wins.
fn lookup_psr4(table: &[(String, Vec<PathBuf>)], fqn: &str) -> Option<PathBuf> {
    table
        .iter()
        .find_map(|(prefix, dirs)| psr4_candidates(prefix, dirs, fqn))
}

/// Maps the namespace remainder after `prefix` onto `dirs`, returning the
/// first candidate that exists on disk. `fqn` must already have its leading
/// `\` trimmed.
fn psr4_candidates(prefix: &str, dirs: &[PathBuf], fqn: &str) -> Option<PathBuf> {
    let remainder = fqn.strip_prefix(prefix)?;
    if !prefix.ends_with('\\') && !remainder.starts_with('\\') {
        // Guard the namespace boundary when a key lacks its trailing `\`:
        // "App" may match "App\Foo" but never "Application\Foo". (Normal keys
        // end with `\` and `strip_prefix` alone is boundary-safe there.)
        return None;
    }
    let class_path = remainder.trim_start_matches('\\').replace('\\', "/");
    if class_path.is_empty() || class_path.ends_with('/') {
        return None;
    }
    let rel = format!("{class_path}.php");
    dirs.iter().map(|dir| dir.join(&rel)).find(|p| p.is_file())
}

/// Exact-FQN lookup in the generated classmaps. PHP class names are
/// case-insensitive, so match case-folded.
fn lookup_classmap(classmap: &[(String, Vec<PathBuf>)], fqn: &str) -> Option<PathBuf> {
    classmap
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(fqn))
        .and_then(|(_, files)| files.iter().find(|p| p.is_file()).cloned())
}

/// Last resort: the `autoload.files` require list carries no class names —
/// it's a list of files PHP includes on every request, usually helper
/// functions whose names echo the file they live in. Match the requested
/// FQN's short name against file stems (case-folded) — `helper.php` for
/// `think\helper`, plus the grouped-helper convention `think_helper.php`
/// (ThinkPHP's bundled function files) for the same FQN; a hit returns the
/// file itself, positioned at its header.
fn lookup_files(files: &[PathBuf], fqn: &str) -> Option<PathBuf> {
    let short = fqn.rsplit('\\').next()?;
    if short.is_empty() {
        return None;
    }
    let short = short.to_ascii_lowercase();
    let grouped = format!("_{short}");
    files
        .iter()
        .find(|p| {
            p.file_stem().is_some_and(|stem| {
                let stem = stem.to_string_lossy().to_ascii_lowercase();
                (stem == short || stem.ends_with(&grouped)) && p.is_file()
            })
        })
        .cloned()
}

/// Adds `dirs` to `prefix`'s entry (creating one when new) so both generated
/// spellings of the same table contribute candidates.
fn merge_psr4(table: &mut Vec<(String, Vec<PathBuf>)>, prefix: String, dirs: Vec<PathBuf>) {
    match table.iter_mut().find(|entry| entry.0 == prefix) {
        Some((_, existing)) => {
            for dir in dirs {
                if !existing.contains(&dir) {
                    existing.push(dir);
                }
            }
        }
        None => table.push((prefix, dirs)),
    }
}

/// Composer JSON PSR-4 keys conventionally end with `\`; normalize so prefix
/// matching stays inside the namespace boundary.
fn ensure_trailing_backslash(ns: &str) -> String {
    if ns.ends_with('\\') {
        ns.to_string()
    } else {
        format!("{ns}\\")
    }
}

/// Builds a path from an evaluated Composer path expression. The expressions
/// are absolute by construction (`$vendorDir`, `$baseDir`, `__DIR__` all
/// expand to absolute strings); a bare relative tail (a dialect we didn't
/// anticipate) is anchored at the composer root.
fn make_path(root: &Path, expr: &str) -> PathBuf {
    if is_absolute_like(expr) {
        normalize(Path::new(expr))
    } else {
        normalize(&root.join(expr))
    }
}

fn is_absolute_like(s: &str) -> bool {
    s.starts_with('/')
        || s.starts_with('\\')
        || (matches!(s.as_bytes().first(), Some(b) if b.is_ascii_alphabetic())
            && matches!(s.as_bytes().get(1), Some(b':')))
}

/// Resolves `.` and `..` segments textually (no symlink or IO involvement):
/// `vendor/composer/../topthink/framework` → `vendor/topthink/framework`.
/// Both separators are accepted so the same parse works on Windows-generated
/// files. Absolute prefixes (a leading separator or a Windows drive) survive;
/// `..` climbing past the root is clamped there.
fn normalize(path: &Path) -> PathBuf {
    let text = path.to_string_lossy();
    let bytes = text.as_bytes();
    let (prefix, body) = if let Some(stripped) = text.strip_prefix('/') {
        ("/".to_string(), stripped)
    } else if bytes.len() >= 2 && bytes[1] == b':' && bytes[0].is_ascii_alphabetic() {
        // "C:\x\y" or "C:/x/y" — keep the drive plus its leading separator.
        let rest = &text[2..];
        if rest.starts_with('/') || rest.starts_with('\\') {
            (text[..3].to_string(), &rest[1..])
        } else {
            (text[..2].to_string(), rest)
        }
    } else {
        (String::new(), &text[..])
    };
    let mut parts: Vec<&str> = Vec::new();
    for seg in body.split(['/', '\\']) {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            s => parts.push(s),
        }
    }
    let mut out = prefix;
    for part in parts {
        if !out.is_empty() && !out.ends_with('/') {
            out.push('/');
        }
        out.push_str(part);
    }
    PathBuf::from(out)
}

/// Reads a generated file. Absence is the normal case (no `vendor/`, or a
/// Composer feature the project doesn't use) and simply contributes nothing —
/// this layer only ever adds fallback candidates, never errors.
fn read_generated(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_default()
}

// --- PHP array literal parsing -----------------------------------------------
//
// The generated files are machine-written with a fixed shape:
//
//   $vendorDir = dirname(__DIR__);
//   $baseDir = dirname($vendorDir);
//   return array('App\Foo\' => ...);
//
//   public static $prefixDirsPsr4 = array (
//       'ThinkPHP\Foo\' => array(__DIR__ . '/..' . '/thinkphp/library'),
//   );
//
// Values are string literals, `$vendorDir`/`$baseDir`, `__DIR__`, and `.`-
// concatenations of those, sometimes nested in a candidate array. The parser
// below is deliberately conservative: anything outside that shape (comments,
// casts, numeric keys, unknown variables) fails that entry or the whole
// array rather than guessing.

/// Evaluation context for the path expressions in Composer-generated files:
/// the variables each file defines at its top plus the `__DIR__` constant,
/// which inside `vendor/composer/*.php` is the composer dir itself.
#[derive(Clone, Copy)]
struct MapCtx<'a> {
    vendor_dir: &'a str,
    base_dir: &'a str,
    dir_const: &'a str,
}

impl MapCtx<'_> {
    /// Variable table of the generated files: `$vendorDir` and `$baseDir`.
    /// Anything else fails the entry instead of guessing a path.
    fn var(&self, name: &str) -> Option<&str> {
        match name {
            "vendorDir" => Some(self.vendor_dir),
            "baseDir" => Some(self.base_dir),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Tok {
    /// A string literal, already decoded.
    Str(String),
    /// `$vendorDir` / `$baseDir`.
    Var(String),
    /// `__DIR__`.
    DirConst,
    /// The `.` concatenation operator.
    Dot,
    /// The `=>` key/value separator.
    Arrow,
    Comma,
    /// `array(` or `[` — nested candidate array.
    Open,
    Close,
}

type CharStream<'a> = std::iter::Peekable<std::str::CharIndices<'a>>;

/// Extracts the body of the array literal `marker` introduces, e.g. the text
/// between the parens of `return array(...)` or the brackets of
/// `public static $prefixDirsPsr4 = [...];`
fn array_body_after<'a>(text: &'a str, marker: &str) -> Option<&'a str> {
    let start = text.find(marker)? + marker.len();
    let trimmed = text[start..].trim_start();
    // `return array(...)` vs `public static $x = array(...)` — skip the `=`.
    let trimmed = trimmed
        .strip_prefix('=')
        .map(str::trim_start)
        .unwrap_or(trimmed);
    let (body, closer) = if let Some(inner) = trimmed.strip_prefix('[') {
        (inner, ']')
    } else {
        let after_kw = trimmed.strip_prefix("array")?;
        (after_kw.trim_start().strip_prefix('(')?, ')')
    };
    // Scan to the matching closer, string-aware.
    let mut depth = 1usize;
    let mut chars = body.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        match c {
            '\'' | '"' => skip_string(&mut chars, c)?,
            '(' if closer == ')' => depth += 1,
            ')' if closer == ')' => {
                depth -= 1;
                if depth == 0 {
                    return Some(&body[..i]);
                }
            }
            '[' if closer == ']' => depth += 1,
            ']' if closer == ']' => {
                depth -= 1;
                if depth == 0 {
                    return Some(&body[..i]);
                }
            }
            _ => {}
        }
    }
    None
}

/// Skips to the closing `quote` of the string literal whose opening quote was
/// just consumed. Honors backslash escapes so a quoted `'` doesn't end the
/// string early.
fn skip_string(chars: &mut CharStream<'_>, quote: char) -> Option<()> {
    while let Some((_, c)) = chars.next() {
        match c {
            '\\' => {
                chars.next()?;
            }
            q if q == quote => return Some(()),
            _ => {}
        }
    }
    None
}

/// Tokenizes an array literal body. Unknown syntax fails the whole array:
/// generated files are machine-written, so anything else means we misread the
/// dialect and must not guess.
fn lex_array_body(body: &str) -> Option<Vec<Tok>> {
    let mut toks = Vec::new();
    let mut chars = body.char_indices().peekable();
    while let Some(&(i, c)) = chars.peek() {
        match c {
            ' ' | '\t' | '\n' | '\r' => {
                chars.next();
            }
            '\'' | '"' => {
                let s = lex_string(&mut chars, c)?;
                toks.push(Tok::Str(s));
            }
            '$' => {
                chars.next();
                let name = lex_ident(&mut chars)?;
                toks.push(Tok::Var(name));
            }
            '_' => {
                if body[i..].starts_with("__DIR__") {
                    for _ in 0.."__DIR__".len() {
                        chars.next();
                    }
                    toks.push(Tok::DirConst);
                } else {
                    return None;
                }
            }
            'a' => {
                // Nested candidate arrays are spelled `array(` in Composer's
                // output: skip the keyword, the `(` alone pushes `Tok::Open`.
                if body[i..].starts_with("array") {
                    for _ in 0.."array".len() {
                        chars.next();
                    }
                } else {
                    return None;
                }
            }
            '.' => {
                chars.next();
                toks.push(Tok::Dot);
            }
            '=' => {
                if body[i..].starts_with("=>") {
                    chars.next();
                    chars.next();
                    toks.push(Tok::Arrow);
                } else {
                    return None;
                }
            }
            ',' => {
                chars.next();
                toks.push(Tok::Comma);
            }
            '(' | '[' => {
                chars.next();
                toks.push(Tok::Open);
            }
            ')' | ']' => {
                chars.next();
                toks.push(Tok::Close);
            }
            _ => return None,
        }
    }
    Some(toks)
}

/// Lexes a PHP string literal starting at the quote `quote` (which is
/// consumed here) and returns the decoded text.
fn lex_string(chars: &mut CharStream<'_>, quote: char) -> Option<String> {
    chars.next();
    let mut out = String::new();
    loop {
        let (_, c) = chars.next()?;
        match c {
            q if q == quote => return Some(out),
            '\\' => {
                let (_, escape) = chars.next()?;
                out.push_str(&decode_escape(escape, quote));
            }
            c => out.push(c),
        }
    }
}

/// PHP single quotes only escape the backslash and the quote itself; double
/// quotes honor the common escapes.
fn decode_escape(escape: char, quote: char) -> String {
    match (quote, escape) {
        (_, '\\') => "\\".to_string(),
        ('\'', '\'') => "'".to_string(),
        ('"', '"') => "\"".to_string(),
        ('"', 'n') => "\n".to_string(),
        ('"', 't') => "\t".to_string(),
        ('"', 'r') => "\r".to_string(),
        ('"', '$') => "$".to_string(),
        // Unknown escapes: PHP keeps the backslash and the character verbatim
        // in both quote styles (`'\d'` is `\d`; `"App\Real"` keeps the `\`).
        // Other quote characters (not reachable from `lex_string`, but the
        // match must stay exhaustive) follow the same rule.
        (_, other) => format!("\\{other}"),
    }
}

fn lex_ident(chars: &mut CharStream<'_>) -> Option<String> {
    let mut name = String::new();
    while let Some(&(_, c)) = chars.peek() {
        if c.is_ascii_alphanumeric() || c == '_' {
            name.push(c);
            chars.next();
        } else {
            break;
        }
    }
    if name.is_empty() { None } else { Some(name) }
}

/// Parses the array literal `marker` introduces in a Composer-generated file
/// into evaluated `(key, values)` pairs. A marker miss or any unparsable
/// syntax yields an empty list: this layer only adds fallback candidates, and
/// a half-understood map must not silently redirect resolution.
fn parse_array(text: &str, marker: &str, ctx: &MapCtx) -> Vec<(Option<String>, Vec<String>)> {
    let Some(body) = array_body_after(text, marker) else {
        return Vec::new();
    };
    let Some(toks) = lex_array_body(body) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for seg in split_entries(&toks) {
        if let Some(entry) = eval_entry(seg, ctx) {
            out.push(entry);
        }
    }
    out
}

/// Splits a token stream into entries at depth-0 commas.
fn split_entries(toks: &[Tok]) -> Vec<&[Tok]> {
    let mut segments = Vec::new();
    let mut depth = 0usize;
    let mut start = 0usize;
    for (i, tok) in toks.iter().enumerate() {
        match tok {
            Tok::Open => depth += 1,
            Tok::Close => depth = depth.saturating_sub(1),
            Tok::Comma if depth == 0 => {
                segments.push(&toks[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    if start < toks.len() {
        segments.push(&toks[start..]);
    }
    segments.retain(|seg| !seg.is_empty());
    segments
}

/// Evaluates one array entry: a keyed multi-candidate array or a bare
/// concatenated path. Returns the key (when `=>`-separated) and the evaluated
/// value strings; nested candidate arrays flatten into `values`. `None` means
/// the entry couldn't be evaluated (unknown variable, odd shape) and must be
/// dropped.
fn eval_entry(seg: &[Tok], ctx: &MapCtx) -> Option<(Option<String>, Vec<String>)> {
    let arrow = seg.iter().position(|tok| *tok == Tok::Arrow);
    let (key_toks, value_toks) = match arrow {
        Some(pos) => (&seg[..pos], &seg[pos + 1..]),
        None => (&seg[..0], seg),
    };
    // Keys in these maps are always plain string literals.
    let key = match key_toks {
        [] => None,
        [Tok::Str(s)] => Some(s.clone()),
        _ => return None,
    };
    let mut values = Vec::new();
    let mut expr = String::new();
    let mut i = 0usize;
    while i < value_toks.len() {
        match &value_toks[i] {
            Tok::Str(s) => {
                expr.push_str(s);
                i += 1;
            }
            Tok::Var(name) => {
                expr.push_str(ctx.var(name)?);
                i += 1;
            }
            Tok::DirConst => {
                expr.push_str(ctx.dir_const);
                i += 1;
            }
            Tok::Dot => i += 1, // concatenation operator between path atoms
            Tok::Open => {
                // A nested candidate array: PSR-4's multi-dir form. It can't
                // be concatenated onto an expression prefix.
                if !expr.is_empty() {
                    return None;
                }
                let close = matching_close(value_toks, i)?;
                for sub in split_entries(&value_toks[i + 1..close]) {
                    let (_, sub_values) = eval_entry(sub, ctx)?;
                    values.extend(sub_values);
                }
                i = close + 1;
            }
            Tok::Close | Tok::Arrow | Tok::Comma => return None,
        }
    }
    if !expr.is_empty() {
        values.push(expr);
    }
    Some((key, values))
}

/// Index of the `Close` matching the `Open` at `start`.
fn matching_close(toks: &[Tok], start: usize) -> Option<usize> {
    let mut depth = 0usize;
    for (i, tok) in toks.iter().enumerate().skip(start) {
        match tok {
            Tok::Open => depth += 1,
            Tok::Close => {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => {}
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(path: &Path, content: &str) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(path, content).unwrap();
    }

    #[test]
    fn psr4_from_autoload_psr4_with_base_dir_and_multiple_candidates() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(&root.join("src/lib/Bar.php"), "<?php");
        write(&root.join("src/lib/Sub/Baz.php"), "<?php");
        write(&root.join("vendor/foo/src/Other.php"), "<?php");
        write(
            &root.join("composer.json"),
            r#"{"name": "acme/app"}"#, // no psr-4: the primary map must miss
        );
        // Raw strings below hold the file text verbatim, backslashes
        // included — exactly what Composer writes.
        write(
            &root.join("vendor/composer/autoload_psr4.php"),
            r#"<?php

// autoload_psr4.php @generated by Composer

$vendorDir = dirname(__DIR__);
$baseDir = dirname($vendorDir);

return array(
    'Foo\\' => array($baseDir . '/src/lib', $vendorDir . '/foo/src'),
    'Foo\\Sub\\' => array($baseDir . '/nowhere'),
);
"#,
        );

        let generated = ComposerGenerated::load(root);
        assert_eq!(
            generated.resolve("Foo\\Bar").unwrap(),
            root.join("src/lib/Bar.php")
        );
        // The longer prefix maps to a missing dir, so the shorter prefix's
        // candidate dirs are tried next — the runtime autoloader behaves the
        // same way.
        assert_eq!(
            generated.resolve("Foo\\Sub\\Baz").unwrap(),
            root.join("src/lib/Sub/Baz.php")
        );
        // The second candidate dir is tried when the first misses.
        assert_eq!(
            generated.resolve("Foo\\Other").unwrap(),
            root.join("vendor/foo/src/Other.php")
        );
        assert!(generated.resolve("Foo\\Missing").is_none());
    }

    #[test]
    fn psr4_from_static_map_with_dir_const_and_dot_dot_segments() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(&root.join("thinkphp/library/think/App.php"), "<?php");
        write(
            &root.join("vendor/composer/autoload_static.php"),
            r#"<?php

// autoload_static.php @generated by Composer

namespace Composer\Autoload;

class ComposerStaticInit12345
{
    public static $prefixDirsPsr4 = array (
        'think\\' => array(__DIR__ . '/../..' . '/thinkphp/library/think'),
    );
}
"#,
        );

        let generated = ComposerGenerated::load(root);
        // `__DIR__` (vendor/composer) + `/../..` + `/thinkphp/library` lands
        // in the project root's thinkphp/ after textual normalization — the
        // ThinkPHP/FastAdmin zuodian layout.
        assert_eq!(
            generated.resolve("think\\App").unwrap(),
            root.join("thinkphp/library/think/App.php")
        );
    }

    #[test]
    fn string_escapes_in_single_and_double_quotes() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        // An apostrophe inside a directory name: unescaped inside a PHP
        // double-quoted string, spelled `\'` inside a single-quoted one —
        // exactly how Composer emits each form.
        write(&root.join("weird dir'O/Class.php"), "<?php");
        write(&root.join("it's/Sub.php"), "<?php");
        write(
            &root.join("vendor/composer/autoload_psr4.php"),
            r#"<?php
$vendorDir = dirname(__DIR__);
$baseDir = dirname($vendorDir);
return array(
    'Weird\\' => array($baseDir . "/weird dir'O"),
    'Quoted\\' => array($baseDir . '/it\'s'),
);
"#,
        );

        // Double-quoted `\\` collapses to one backslash and `\"` to a quote.
        let toks = lex_array_body(r#""a\\b\"c" . $baseDir"#).unwrap();
        let ctx = MapCtx {
            vendor_dir: "",
            base_dir: "/base",
            dir_const: "",
        };
        let (_, values) = eval_entry(&toks, &ctx).unwrap();
        assert_eq!(values, vec!["a\\b\"c/base"]);

        let generated = ComposerGenerated::load(root);
        assert_eq!(
            generated.resolve("Weird\\Class").unwrap(),
            root.join("weird dir'O/Class.php")
        );
        // The single-quoted `\'` decodes to a bare quote.
        assert_eq!(
            generated.resolve("Quoted\\Sub").unwrap(),
            root.join("it's/Sub.php")
        );
    }

    #[test]
    fn install_path_normalization_resolves_packages_outside_vendor_layout() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(&root.join("thinkphp/src/App.php"), "<?php");
        write(
            &root.join("vendor/composer/installed.json"),
            r#"{"packages": [
                {
                    "name": "topthink/framework",
                    "install-path": "../../thinkphp",
                    "autoload": {"psr-4": {"think\\": "src"}}
                }
            ]}"#,
        );

        let generated = ComposerGenerated::load(root);
        // install-path is relative to vendor/composer: `../../thinkphp`
        // climbs out of vendor/composer into the project root.
        assert_eq!(
            generated.resolve("think\\App").unwrap(),
            root.join("thinkphp/src/App.php")
        );
        // Unrelated FQNs don't leak into the package table.
        assert!(generated.resolve("other\\App").is_none());
    }

    #[test]
    fn classmap_direct_hit_and_files_manifest() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(&root.join("maps/Legacy.php"), "<?php");
        write(&root.join("helper.php"), "<?php function think_helper() {}");
        write(
            &root.join("vendor/composer/autoload_classmap.php"),
            r#"<?php
$vendorDir = dirname(__DIR__);
$baseDir = dirname($vendorDir);
return array(
    'Old\\Legacy\\Class' => $baseDir . '/maps/Legacy.php',
);
"#,
        );
        write(
            &root.join("vendor/composer/autoload_files.php"),
            r#"<?php
$vendorDir = dirname(__DIR__);
return array(
    $vendorDir . '/../helper.php',
);
"#,
        );

        let generated = ComposerGenerated::load(root);
        // Classmap is a direct FQN → file hit (case-folded, like PHP).
        assert_eq!(
            generated.resolve("Old\\Legacy\\Class").unwrap(),
            root.join("maps/Legacy.php")
        );
        assert_eq!(
            generated.resolve("old\\legacy\\CLASS").unwrap(),
            root.join("maps/Legacy.php")
        );
        // `files` entries match by file stem against the FQN's short name.
        assert_eq!(
            generated.resolve("think\\helper").unwrap(),
            root.join("helper.php")
        );
        assert!(generated.resolve("think\\unrelated").is_none());
    }

    #[test]
    fn longest_prefix_wins_over_shorter() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(&root.join("src/Foo.php"), "<?php");
        write(&root.join("core/Foo.php"), "<?php");
        write(
            &root.join("vendor/composer/autoload_psr4.php"),
            r#"<?php
$baseDir = dirname(dirname(__DIR__));
return array(
    'App\\' => array($baseDir . '/src'),
    'App\\Core\\' => array($baseDir . '/core'),
);
"#,
        );

        let generated = ComposerGenerated::load(root);
        assert_eq!(
            generated.resolve("App\\Core\\Foo").unwrap(),
            root.join("core/Foo.php")
        );
        assert_eq!(
            generated.resolve("App\\Foo").unwrap(),
            root.join("src/Foo.php")
        );
    }

    #[test]
    fn prefix_never_matches_across_a_namespace_boundary() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(&root.join("src/lication/Foo.php"), "<?php");
        write(
            &root.join("vendor/composer/autoload_psr4.php"),
            r#"<?php
$baseDir = dirname(dirname(__DIR__));
return array(
    'App\\' => array($baseDir . '/src'),
);
"#,
        );

        let generated = ComposerGenerated::load(root);
        assert!(generated.resolve("Application\\Foo").is_none());
        // Leading backslashes are trimmed.
        assert_eq!(
            generated.resolve("\\App\\lication\\Foo").unwrap(),
            root.join("src/lication/Foo.php")
        );
    }

    #[test]
    fn unknown_variable_or_syntax_drops_only_that_entry() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(&root.join("good/Foo.php"), "<?php");
        write(
            &root.join("vendor/composer/autoload_psr4.php"),
            r#"<?php
$baseDir = dirname(dirname(__DIR__));
return array(
    'Custom\\' => array($somePluginVar . '/x'),
    'Good\\' => array($baseDir . '/good'),
);
"#,
        );

        // The un-evaluable entry is dropped; the rest of the map survives.
        let generated = ComposerGenerated::load(root);
        assert!(generated.resolve("Custom\\Foo").is_none());
        assert_eq!(
            generated.resolve("Good\\Foo").unwrap(),
            root.join("good/Foo.php")
        );
    }

    #[test]
    fn empty_or_missing_generated_files_yield_an_empty_layer() {
        let dir = tempfile::tempdir().unwrap();
        let generated = ComposerGenerated::load(dir.path());
        assert!(generated.resolve("App\\Foo").is_none());

        // A generated-but-empty classmap (`return array();`) parses to nothing.
        write(
            &dir.path().join("vendor/composer/autoload_classmap.php"),
            "<?php\nreturn array();\n",
        );
        let generated = ComposerGenerated::load(dir.path());
        assert!(generated.resolve("App\\Foo").is_none());
    }

    #[test]
    fn normalize_resolves_dot_segments_and_keeps_absolute_prefixes() {
        assert_eq!(
            normalize(Path::new("/a/b/../c/./d")),
            PathBuf::from("/a/c/d")
        );
        assert_eq!(
            normalize(Path::new("vendor/composer/../../thinkphp")),
            PathBuf::from("thinkphp")
        );
        // A Windows drive survives textual normalization.
        assert_eq!(
            normalize(Path::new("C:/project/vendor/composer/../framework")),
            PathBuf::from("C:/project/vendor/framework")
        );
        // Climbing past the root clamps at the root.
        assert_eq!(normalize(Path::new("/../x")), PathBuf::from("/x"));
    }

    #[test]
    fn psr4_boundary_helper_rejects_bare_prefix_crossings() {
        let dirs = vec![PathBuf::from("/nowhere")];
        // A bare "App" key must not match across the namespace boundary.
        assert!(psr4_candidates("App", &dirs, "Application\\Foo").is_none());
        assert!(psr4_candidates("App\\", &dirs, "Application\\Foo").is_none());
        // The exact class named by a bare prefix is not a file mapping either.
        assert!(psr4_candidates("App", &dirs, "App").is_none());
    }
}
