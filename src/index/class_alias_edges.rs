//! `class_alias(original, alias)` call scan — a cheap text-level pass over one
//! file's source, mirroring `use_imports`' cost model (no full parse, safe to
//! run on every re-index). The collected edges ride on `FileIndex`, so they
//! refresh through the same salsa invalidation that rebuilds a file's index
//! on any edit; no separate cache exists to expire.
//!
//! PHP's runtime class aliasing (`class_alias(string $class, string $alias)`)
//! makes one class reachable under another name. Goto-definition has no
//! static channel for that, so the workspace snapshot's aggregated
//! `FileIndex::class_alias_aliases` is consulted as the *last* fallback in
//! `handle_goto_definition` — after every explicit resolution channel (mir,
//! same-file match, workspace index, PSR-4, `use` imports) has already
//! missed, an alias can therefore never shadow a real declaration.
//!
//! Argument forms handled:
//! - `'A\B'` / `"A\B"` string literals — taken literally (PHP strings are not
//!   namespace-resolved), a leading `\` is stripped;
//! - `\A\B::class` / `Alias::class` class-constant tokens — resolved the way
//!   PHP resolves the name at the call site: `use`-import match first (with
//!   qualified-first-segment expansion), then the file's own namespace.

/// One recorded `class_alias(original, alias)` call.
///
/// `alias` is the lowercased aliased FQN (lookup key — PHP class names are
/// case-insensitive). `original` keeps the case as written in the source so
/// declaration lookups render it faithfully; all consumers match it with
/// `eq_ignore_ascii_case`. `line` is 0-based, diagnostic-only.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ClassAliasEdge {
    pub alias: Box<str>,
    pub original: Box<str>,
    pub line: u32,
}

/// Scans `source` for `class_alias(original, alias)` calls, resolving each
/// argument to an FQN. `namespace` is the file's namespace without leading
/// `\` (may be `None` for global-namespace files); `imports` are the
/// `(alias, imported)` pairs from `use_imports::import_alias_pairs`, both
/// sides lowercased.
pub(crate) fn scan(
    source: &str,
    namespace: Option<&str>,
    imports: &[(String, String)],
) -> Vec<ClassAliasEdge> {
    let mut out = Vec::new();
    for offset in find_calls(source) {
        let mut args = ArgParser::new(source, offset + CALL_NAME.len());
        // class_alias(string $class, string $alias, bool $autoload = true) —
        // the third argument (and anything unexpected after the second) is
        // ignored; only the first two carry the edge.
        let Some(first) = args.next_arg() else {
            continue;
        };
        let Some(second) = args.next_arg() else {
            continue;
        };
        let original = match &first {
            ArgValue::Str(s) => strip_leading_backslash(s.trim()),
            ArgValue::ClassConst(name) => resolve_class_name(name, namespace, imports),
        };
        let alias = match &second {
            ArgValue::Str(s) => strip_leading_backslash(s.trim()),
            ArgValue::ClassConst(name) => resolve_class_name(name, namespace, imports),
        };
        if original.is_empty() || alias.is_empty() {
            continue;
        }
        if !args.expect_close() {
            // No closing paren (truncated buffer, expression third argument):
            // this call can never execute — drop the edge.
            continue;
        }
        let line = source[..offset].bytes().filter(|&b| b == b'\n').count() as u32;
        out.push(ClassAliasEdge {
            alias: alias.to_ascii_lowercase().into(),
            original: original.into(),
            line,
        });
    }
    out
}

const CALL_NAME: &str = "class_alias";

/// Resolve a `::class`-style name the way PHP resolves it at the call site:
/// leading `\` is already-qualified; the first segment may be a `use` alias
/// (`FB\Child` after `use Foo\Bar as FB`); a bare name imports wholly; the
/// `namespace\` prefix and plain unqualified names hang off the file's own
/// namespace. Returns a lowercase FQN (imports from `use_imports` are already
/// lowercased; namespace prefixing lowercases to match).
fn resolve_class_name(name: &str, namespace: Option<&str>, imports: &[(String, String)]) -> String {
    let raw = name.trim();
    if let Some(rest) = raw.strip_prefix('\\') {
        return rest.trim().to_ascii_lowercase();
    }
    let lowered = raw.to_ascii_lowercase();
    if let Some((first, rest)) = lowered.split_once('\\') {
        if let Some((_, imported)) = imports.iter().find(|(alias, _)| alias == first) {
            return format!("{imported}\\{rest}");
        }
    } else if let Some((_, imported)) = imports.iter().find(|(alias, _)| *alias == lowered) {
        return imported.clone();
    }
    if let Some(rest) = lowered.strip_prefix("namespace\\") {
        return match namespace {
            Some(ns) => format!("{}\\{rest}", namespace_prefix(ns)),
            None => rest.to_string(),
        };
    }
    match namespace {
        Some(ns) => format!("{}\\{lowered}", namespace_prefix(ns)),
        None => lowered,
    }
}

fn namespace_prefix(ns: &str) -> String {
    ns.trim_start_matches('\\')
        .trim_end_matches('\\')
        .to_ascii_lowercase()
}

fn strip_leading_backslash(s: &str) -> String {
    s.trim_start_matches('\\').trim().to_string()
}

/// Byte offsets of every `class_alias` token that plausibly starts a call.
/// A single-state-machine walk skips string literals and comments so calls
/// mentioned inside them don't register, and rejects look-alikes: preceded
/// by an identifier character (`my_class_alias`), by `$` (variable function
/// `$class_alias(...)`), by `>` or `:` (`->class_alias` / `::class_alias`
/// member calls), or by `\<word>\` (a namespaced `Foo\class_alias(...)`;
/// a global `\class_alias(...)` still registers).
fn find_calls(source: &str) -> Vec<usize> {
    let bytes = source.as_bytes();
    let mut calls = Vec::new();
    let mut prev_significant: Option<u8> = None;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        match b {
            b'\'' => {
                i = skip_quoted(source, i, b'\'');
                prev_significant = Some(b'\'');
            }
            b'"' => {
                i = skip_quoted(source, i, b'"');
                prev_significant = Some(b'"');
            }
            b'/' if bytes.get(i + 1) == Some(&b'/') => {
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
            }
            b'#' => {
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
            }
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                i += 2;
                while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                    i += 1;
                }
                i = (i + 2).min(bytes.len());
            }
            b'<' if source[i..]
                .get(..5)
                .is_some_and(|tag| tag.eq_ignore_ascii_case("<?php")) =>
            {
                // The open tag resets the lookalike context: `class_alias`
                // may be the very first statement of a file, and nothing in
                // `<?php` may read as a call predecessor.
                i += 5;
                prev_significant = None;
            }
            b'c' if source[i..].starts_with(CALL_NAME)
                && !bytes
                    .get(i + CALL_NAME.len())
                    .is_some_and(|&b| is_word_char(b))
                && prev_significant.is_none_or(|p| {
                    if p == b'\\' {
                        // `\` directly after an identifier is a namespace
                        // separator (`Foo\class_alias`); after anything
                        // else it's the global `\class_alias` call.
                        !(i >= 2 && is_word_char(bytes[i - 2]))
                    } else {
                        !(is_word_char(p) || p == b'$' || p == b'>' || p == b':')
                    }
                }) =>
            {
                calls.push(i);
                prev_significant = Some(b'l');
                i += CALL_NAME.len();
            }
            _ => {
                if !b.is_ascii_whitespace() {
                    prev_significant = Some(b);
                }
                // Advance a full char so `i` stays on a UTF-8 boundary (the
                // `source[i..]` slicing in this loop requires it).
                i += source[i..].chars().next().map_or(1, char::len_utf8);
            }
        }
    }
    calls
}

fn is_word_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b >= 0x80
}

fn is_word_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_' || b >= 0x80
}

/// Index just past the closing quote of the string literal opening at `i`
/// (unterminated literals run to end of source). Escape pairs are consumed
/// wholesale — the content is re-decoded later only for extracted args.
fn skip_quoted(source: &str, i: usize, quote: u8) -> usize {
    let bytes = source.as_bytes();
    let mut j = i + 1;
    while j < bytes.len() {
        match bytes[j] {
            b'\\' => j += 2,
            b if b == quote => return j + 1,
            _ => j += 1,
        }
    }
    bytes.len()
}

/// What one `class_alias` argument evaluates to.
enum ArgValue {
    /// A string literal with its PHP-decoded content.
    Str(String),
    /// A `<name>::class` token with the raw name text (no resolution yet).
    ClassConst(String),
}

/// Cursor over the argument list following a `class_alias` token.
struct ArgParser<'a> {
    src: &'a str,
    bytes: &'a [u8],
    i: usize,
}

impl<'a> ArgParser<'a> {
    fn new(src: &'a str, i: usize) -> Self {
        Self {
            src,
            bytes: src.as_bytes(),
            i,
        }
    }

    fn skip_ws_comments(&mut self) {
        loop {
            while self.i < self.bytes.len() && self.bytes[self.i].is_ascii_whitespace() {
                self.i += 1;
            }
            match self.bytes.get(self.i) {
                Some(b'/') if self.bytes.get(self.i + 1) == Some(&b'/') => {
                    while self.i < self.bytes.len() && self.bytes[self.i] != b'\n' {
                        self.i += 1;
                    }
                }
                Some(b'#') => {
                    while self.i < self.bytes.len() && self.bytes[self.i] != b'\n' {
                        self.i += 1;
                    }
                }
                Some(b'/') if self.bytes.get(self.i + 1) == Some(&b'*') => {
                    self.i += 2;
                    while self.i + 1 < self.bytes.len()
                        && !(self.bytes[self.i] == b'*' && self.bytes[self.i + 1] == b'/')
                    {
                        self.i += 1;
                    }
                    self.i = (self.i + 2).min(self.bytes.len());
                }
                _ => return,
            }
        }
    }

    /// The next argument value, or `None` when the token stream doesn't form
    /// one of the two supported shapes (the caller then drops the edge).
    fn next_arg(&mut self) -> Option<ArgValue> {
        self.skip_ws_comments();
        // Opening `(` of the call and `,` between arguments are consumed here
        // too, so the caller just keeps calling until it has two values.
        while matches!(self.bytes.get(self.i), Some(b'(') | Some(b',')) {
            self.i += 1;
            self.skip_ws_comments();
        }
        match self.bytes.get(self.i)? {
            b'\'' | b'"' => {
                let quote = self.bytes[self.i];
                let content = self.quoted_content(quote)?;
                Some(ArgValue::Str(if quote == b'\'' {
                    decode_single_quoted(&content)
                } else {
                    decode_double_quoted(&content)
                }))
            }
            b if is_word_start(*b) || *b == b'\\' => {
                let name = self.qualified_name()?;
                self.skip_ws_comments();
                if self.bytes.get(self.i) == Some(&b':')
                    && self.bytes.get(self.i + 1) == Some(&b':')
                {
                    self.i += 2;
                    self.skip_ws_comments();
                    let member = self.ident()?;
                    if !member.eq_ignore_ascii_case("class") {
                        // `SomeConst::BAR`-style values aren't statically known
                        // class names — don't record an edge we can't trust.
                        return None;
                    }
                    return Some(ArgValue::ClassConst(name));
                }
                // A bare token that is not followed by `::class` — PHP would
                // only accept a string here, so this is not an edge we model.
                None
            }
            _ => None,
        }
    }

    /// Whether the call closes properly after the recorded arguments: an
    /// optional literal third argument (`$autoload`) is skipped, then `)` is
    /// required. Anything else (truncation, an expression third argument)
    /// fails, dropping the edge — a call that never executes shouldn't
    /// contribute one.
    fn expect_close(&mut self) -> bool {
        self.skip_ws_comments();
        if self.bytes.get(self.i) == Some(&b',') {
            self.i += 1;
            self.skip_ws_comments();
            if self
                .bytes
                .get(self.i)
                .is_some_and(|&b| is_word_start(b) || b.is_ascii_digit())
            {
                self.skip_literal_token();
                self.skip_ws_comments();
            }
        }
        self.bytes.get(self.i) == Some(&b')')
    }

    /// One literal token (`true`, `false`, `1`, `0.5`) — consumed, ignored.
    fn skip_literal_token(&mut self) {
        let start = self.i;
        while self.i < self.bytes.len()
            && (is_word_char(self.bytes[self.i]) || self.bytes[self.i] == b'.')
        {
            self.i += 1;
        }
        let _ = self.src.get(start..self.i);
    }

    /// The raw text between the quotes of the literal opening at the cursor.
    fn quoted_content(&mut self, quote: u8) -> Option<String> {
        let start = self.i + 1;
        let mut j = start;
        while j < self.bytes.len() {
            match self.bytes[j] {
                b'\\' => j += 2,
                b if b == quote => {
                    self.i = j + 1;
                    return self
                        .src
                        .get(start..j.min(self.src.len()))
                        .map(str::to_string);
                }
                _ => j += 1,
            }
        }
        None
    }

    /// A possibly-qualified name: optional leading `\`, ident segments joined
    /// by `\`. PHP keywords qualify as segments (`use List;` — same rule as
    /// `use_imports`).
    fn qualified_name(&mut self) -> Option<String> {
        let mut name = String::new();
        if self.bytes.get(self.i) == Some(&b'\\') {
            name.push('\\');
            self.i += 1;
        }
        loop {
            name.push_str(&self.ident()?);
            if self.bytes.get(self.i) != Some(&b'\\') {
                return Some(name);
            }
            self.i += 1;
            name.push('\\');
        }
    }

    fn ident(&mut self) -> Option<String> {
        let start = self.i;
        let b = *self.bytes.get(self.i)?;
        if !is_word_start(b) {
            return None;
        }
        self.i += 1;
        while self.i < self.bytes.len() && is_word_char(self.bytes[self.i]) {
            self.i += 1;
        }
        self.src.get(start..self.i).map(str::to_string)
    }
}

/// PHP single-quoted decoding: only `\\` and `\'` are escapes; every other
/// backslash sequence stays verbatim (class names keep their `\`).
fn decode_single_quoted(content: &str) -> String {
    let mut out = String::with_capacity(content.len());
    let mut chars = content.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('\'') => out.push('\''),
            Some('\\') => out.push('\\'),
            Some(other) => {
                out.push('\\');
                out.push(other);
            }
            None => out.push('\\'),
        }
    }
    out
}

/// PHP double-quoted decoding, reduced to what class-name arguments can ever
/// contain: `\\`, `\"`, `\$`, `\n`, `\r`, `\t` are decoded; any other
/// backslash sequence keeps both characters (PHP leaves unrecognized escapes
/// verbatim, so `"App\Real"` is the class `App\Real`).
fn decode_double_quoted(content: &str) -> String {
    let mut out = String::with_capacity(content.len());
    let mut chars = content.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('\\') => out.push('\\'),
            Some('"') => out.push('"'),
            Some('$') => out.push('$'),
            Some('n') => out.push('\n'),
            Some('r') => out.push('\r'),
            Some('t') => out.push('\t'),
            Some(other) => {
                out.push('\\');
                out.push(other);
            }
            None => out.push('\\'),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::file_index::FileIndex;

    fn edges(src: &str) -> Vec<ClassAliasEdge> {
        scan(src, None, &[])
    }

    #[test]
    fn string_and_class_const_argument_forms() {
        // String form: both sides literal, case preserved.
        assert_eq!(
            edges("<?php\nclass_alias('A\\B', 'MyAlias');\n"),
            vec![ClassAliasEdge {
                alias: "myalias".into(),
                original: "A\\B".into(),
                line: 1,
            }]
        );
        // `::class` form, fully qualified: names resolve lowercased (PHP
        // class names are case-insensitive; every consumer matches
        // case-insensitively).
        assert_eq!(
            edges("<?php\nclass_alias(\\A\\B::class, 'MyAlias');\n"),
            vec![ClassAliasEdge {
                alias: "myalias".into(),
                original: "a\\b".into(),
                line: 1,
            }]
        );
    }

    #[test]
    fn use_alias_wrapped_original_resolves_through_imports() {
        let src = "<?php\nuse Foo\\Bar as FB;\nuse App\\Svc;\nclass_alias(FB::class, 'svc_alias');\nclass_alias(Svc::class, 'other');\nclass_alias(FB\\Child::class, 'child_alias');\n";
        let imports = crate::index::use_imports::import_alias_pairs(src);
        let got = scan(src, Some("App"), &imports);
        let originals: Vec<&str> = got.iter().map(|e| e.original.as_ref()).collect();
        // Import-resolved names come back lowercase (`use_imports` lowercases).
        assert_eq!(originals, ["foo\\bar", "app\\svc", "foo\\bar\\child"]);
        assert_eq!(got[0].alias.as_ref(), "svc_alias");
        assert_eq!(got[2].alias.as_ref(), "child_alias");
    }

    #[test]
    fn namespaced_class_const_gets_namespace_prefix() {
        let src = "<?php\nnamespace App\\Model;\nclass_alias(User::class, 'u');\nclass_alias(\\Global\\One::class, 'g');\n";
        let got = scan(src, Some("App\\Model"), &[]);
        assert_eq!(got[0].original.as_ref(), "app\\model\\user");
        assert_eq!(got[1].original.as_ref(), "global\\one");
    }

    #[test]
    fn strings_are_taken_literally_without_namespace_resolution() {
        // A string arg inside a namespaced file is NOT namespace-prefixed:
        // PHP strings don't go through name resolution.
        let src = "<?php\nnamespace App;\nclass_alias('Real', 'alias_here');\n";
        let got = scan(src, Some("App"), &[]);
        assert_eq!(got[0].original.as_ref(), "Real");
    }

    #[test]
    fn comments_strings_and_lookalikes_are_ignored() {
        let src = "<?php\n// class_alias('Fake\\One', 'x');\n/* class_alias('Fake\\Two', 'y'); */\n$s = \"class_alias('Fake\\\\Three', 'z')\";\nmy_class_alias('A', 'b');\n$class_alias('A', 'b');\n$obj->class_alias('A', 'b');\nFoo::class_alias('A', 'b');\nclass_alias('Real\\One', 'real_alias');\n";
        let got = edges(src);
        assert_eq!(got.len(), 1, "only the real call registers: {got:?}");
        assert_eq!(got[0].original.as_ref(), "Real\\One");
    }

    #[test]
    fn malformed_calls_register_nothing() {
        assert!(edges("<?php\nclass_alias('A');\n").is_empty());
        assert!(edges("<?php\nclass_alias(SomeConst::BAR, 'x');\n").is_empty());
        assert!(edges("<?php\nclass_alias(BareName, 'x');\n").is_empty());
        assert!(edges("<?php\nclass_alias('A', 'b'\n").is_empty());
        assert!(edges("<?php\nclass_alias('A', 'b', $flag);\n").is_empty());
    }

    #[test]
    fn double_quoted_escapes_decode_like_php() {
        // `\\` is an escape (single backslash), a bare `\R` is not (kept verbatim).
        let got =
            edges("<?php\nclass_alias(\"App\\\\Real\", 'a');\nclass_alias(\"App\\Real2\", 'b');\n");
        assert_eq!(got[0].original.as_ref(), "App\\Real");
        assert_eq!(got[1].original.as_ref(), "App\\Real2");
    }

    #[test]
    fn third_argument_autoload_flag_is_tolerated() {
        let got = edges("<?php\nclass_alias('A', 'b', true);\n");
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].alias.as_ref(), "b");
    }

    #[test]
    fn same_declarations_ignores_line_shifts_but_not_retargeting() {
        let before = FileIndex::from_source(
            "file:///t.php",
            "<?php\nclass_alias('A', 'edge_one');\nclass X {}\n",
        );
        // Pure line shift: same edges, different position → unchanged.
        let shifted = FileIndex::from_source(
            "file:///t.php",
            "<?php\nclass X {}\n\nclass_alias('A', 'edge_one');\n",
        );
        assert!(crate::index::file_index::SameDeclarations::same_declarations(&before, &shifted));
        // Retargeted alias → changed.
        let retargeted = FileIndex::from_source(
            "file:///t.php",
            "<?php\nclass_alias('B', 'edge_one');\nclass X {}\n",
        );
        assert!(
            !crate::index::file_index::SameDeclarations::same_declarations(&before, &retargeted)
        );
    }
}
