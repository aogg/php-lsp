//! Built-in zero-dependency fallback formatter.
//!
//! Used by [`super::format_document`] / [`super::format_range`] only when no
//! external tool (php-cs-fixer / phpcbf) is available. Scope — deliberately
//! NOT PSR-12: per-line whitespace only, which can be applied safely without
//! re-printing the syntax tree:
//!
//! - re-indent line starts by brace-nesting depth (indent unit auto-detected
//!   per document: tabs, or the smallest space width observed on depth-1
//!   lines, falling back to 4 spaces);
//! - strip trailing whitespace and turn whitespace-only lines into empty ones;
//! - end the file with exactly one newline.
//!
//! Safety properties:
//! - Idempotent: a correctly indented document produces no edits at all.
//! - Minimal: per-line primitive fixes are merged into the fewest contiguous
//!   `TextEdit`s; untouched lines never take part in an edit.
//! - Literal/comment aware: a small PHP-mode scanner classifies every byte, so
//!   braces inside strings, comments, and heredocs never skew the depth, and
//!   literal content is never re-indented.
//! - Parse-gated: indentation is applied only when the repo parser
//!   ([`ParsedDoc::parse`]) accepts the document and the braces balance.
//!   Broken documents keep the user's indentation and only get the provably
//!   safe whitespace hygiene.
//!
//! Known limitations (accepted for the fallback scope): no `case:` arm
//! indentation, no continuation-line alignment, no line re-wrapping, and the
//! indent unit can only be detected from at least one correctly indented line
//! (a fully flush-left document defaults to 4 spaces).

use tower_lsp_server::ls_types::{Position, Range, TextEdit};

use crate::document::ast::ParsedDoc;
use crate::text::byte_to_utf16;

// ── PHP-mode scanner ─────────────────────────────────────────────────────────

/// Scanner state of a single source byte. Recorded for the byte *before* the
/// state consumes it, so a byte that opens a literal/comment is still `Code`.
#[derive(Clone, Copy, PartialEq, Eq)]
enum St {
    /// Inline HTML outside any `<?php` region; lines starting here stay untouched.
    Html,
    /// Plain PHP code.
    Code,
    /// `// …` / `# …` comment (`?>` still terminates PHP from inside one).
    LineComment,
    /// `/* … */` comment; unterminated runs to end of file, like PHP.
    BlockComment,
    /// `'…'` single-quoted string.
    SingleQuoted,
    /// `"…"` double-quoted and `` `…` `` shell-exec strings (escape aware).
    Quoted,
    /// Heredoc/nowdoc body, including its closing-marker line.
    Heredoc,
}

struct Scan {
    /// One [`St`] per source byte.
    states: Vec<St>,
    /// Brace depth *before* each source byte.
    depth_at: Vec<u32>,
    /// `true` when every `{` had a matching `}` in PHP code.
    balanced: bool,
}

/// Classify every byte of `source` and track brace depth, skipping braces and
/// whitespace that live inside literals or comments.
fn scan(source: &str) -> Scan {
    let bytes = source.as_bytes();
    let len = bytes.len();
    let mut states = vec![St::Html; len];
    let mut depth_at = vec![0u32; len];
    let mut depth: u32 = 0;
    let mut balanced = true;
    let mut st = St::Html;
    // Closing quote of the current `Quoted` region (`"` or `` ` ``).
    let mut quote = b'"';
    let mut heredoc_marker: Option<String> = None;
    let mut i = 0;
    while i < len {
        depth_at[i] = depth;
        states[i] = st;
        match st {
            St::Html => {
                if let Some(tag_len) = open_tag_len(bytes, i) {
                    st = St::Code;
                    i += tag_len;
                } else {
                    i += 1;
                }
            }
            St::Code => match bytes[i] {
                b'\'' => {
                    st = St::SingleQuoted;
                    i += 1;
                }
                b'"' => {
                    st = St::Quoted;
                    quote = b'"';
                    i += 1;
                }
                b'`' => {
                    st = St::Quoted;
                    quote = b'`';
                    i += 1;
                }
                b'/' if bytes.get(i + 1) == Some(&b'/') => {
                    st = St::LineComment;
                    i += 2;
                }
                b'/' if bytes.get(i + 1) == Some(&b'*') => {
                    st = St::BlockComment;
                    i += 2;
                }
                // `#` starts a comment unless it opens an attribute (`#[…]`).
                b'#' if bytes.get(i + 1) != Some(&b'[') => {
                    st = St::LineComment;
                    i += 1;
                }
                b'<' if bytes[i..].starts_with(b"<<<") => {
                    i = enter_heredoc(bytes, i, &mut heredoc_marker, &mut st);
                }
                b'?' if bytes[i..].starts_with(b"?>") => {
                    st = St::Html;
                    i += 2;
                }
                b'{' => {
                    depth += 1;
                    i += 1;
                }
                b'}' => {
                    if depth == 0 {
                        balanced = false;
                    } else {
                        depth -= 1;
                    }
                    i += 1;
                }
                _ => i += 1,
            },
            St::LineComment => {
                if bytes[i..].starts_with(b"?>") {
                    st = St::Html;
                    i += 2;
                } else {
                    if bytes[i] == b'\n' {
                        st = St::Code;
                    }
                    i += 1;
                }
            }
            St::BlockComment => {
                if bytes[i..].starts_with(b"?>") {
                    st = St::Html;
                    i += 2;
                } else if bytes[i..].starts_with(b"*/") {
                    st = St::Code;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            St::SingleQuoted => {
                if bytes[i] == b'\\' {
                    i += 2;
                } else {
                    if bytes[i] == b'\'' {
                        st = St::Code;
                    }
                    i += 1;
                }
            }
            St::Quoted => {
                if bytes[i] == b'\\' {
                    i += 2;
                } else {
                    if bytes[i] == quote {
                        st = St::Code;
                    }
                    i += 1;
                }
            }
            St::Heredoc => {
                if bytes[i] == b'\n' {
                    i += 1;
                } else if let Some(consumed) = heredoc_marker
                    .as_deref()
                    .and_then(|marker| closing_marker_len(bytes, i, marker.as_bytes()))
                    .filter(|_| i == 0 || bytes[i - 1] == b'\n')
                {
                    // Closing-marker line: its indent and marker bytes stay
                    // Heredoc (the line is left untouched so indenting closer
                    // markers can't break < 7.3 targets); the rest of the line
                    // — and everything after — resumes as plain code.
                    for k in i..i + consumed {
                        states[k] = St::Heredoc;
                        depth_at[k] = depth;
                    }
                    i += consumed;
                    st = St::Code;
                } else {
                    i += 1;
                }
            }
        }
    }
    Scan {
        states,
        depth_at,
        balanced: balanced && depth == 0,
    }
}

/// Length of a PHP open tag at `i` (`<?php`, case-insensitive, or `<?=`).
/// A bare `<?` short open tag is not recognized, matching PHP's default
/// `short_open_tag=Off`.
fn open_tag_len(bytes: &[u8], i: usize) -> Option<usize> {
    if bytes[i..].starts_with(b"<?=") {
        return Some(3);
    }
    let tag = bytes.get(i..i + 5)?;
    if tag.eq_ignore_ascii_case(b"<?php") {
        return Some(5);
    }
    None
}

/// Consume a `<<<` heredoc/nowdoc header at `i`, setting `st` to [`St::Heredoc`]
/// and storing the closing marker. Returns the offset to continue from. When no
/// valid label follows, the scanner stays in code and the offset skips `<<<`.
fn enter_heredoc(bytes: &[u8], mut i: usize, marker: &mut Option<String>, st: &mut St) -> usize {
    let len = bytes.len();
    i += 3; // "<<<"
    while i < len && matches!(bytes[i], b' ' | b'\t') {
        i += 1;
    }
    let quote = match bytes.get(i) {
        Some(&b'"') => {
            i += 1;
            Some(b'"')
        }
        Some(&b'\'') => {
            i += 1;
            Some(b'\'')
        }
        _ => None,
    };
    let label_start = i;
    while i < len && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_' || bytes[i] >= 0x80) {
        i += 1;
    }
    if i == label_start {
        // No label: not a heredoc after all; keep scanning as plain code.
        *st = St::Code;
        return label_start;
    }
    let label_end = i;
    if quote.is_some_and(|q| bytes.get(i) == Some(&q)) {
        i += 1;
    }
    // The marker excludes the optional wrapping quotes (`<<<'EOD'` closes at
    // a bare `EOD;` line).
    *marker = Some(String::from_utf8_lossy(&bytes[label_start..label_end]).into_owned());
    *st = St::Heredoc;
    i
}

/// Length of an indented heredoc/nowdoc closing marker starting at `i`:
/// optional spaces/tabs, the marker, then a non-identifier byte (or EOF).
fn closing_marker_len(bytes: &[u8], mut i: usize, marker: &[u8]) -> Option<usize> {
    let start = i;
    while i < bytes.len() && matches!(bytes[i], b' ' | b'\t') {
        i += 1;
    }
    if !bytes[i..].starts_with(marker) {
        return None;
    }
    match bytes.get(i + marker.len()) {
        None => {}
        Some(&b) if !(b.is_ascii_alphanumeric() || b == b'_' || b >= 0x80) => {}
        Some(_) => return None,
    }
    Some(i + marker.len() - start)
}

// ── per-line analysis ────────────────────────────────────────────────────────

/// Byte offsets where each line starts (line 0 starts at 0).
fn line_starts(source: &str) -> Vec<usize> {
    let mut starts = vec![0usize];
    for (i, b) in source.bytes().enumerate() {
        if b == b'\n' {
            starts.push(i + 1);
        }
    }
    starts
}

/// `(start, content_end)` per line; `content_end` excludes `\n` and one
/// trailing `\r`, so line terminators are never part of an edit.
fn line_spans(source: &str) -> Vec<(usize, usize)> {
    let bytes = source.as_bytes();
    let starts = line_starts(source);
    let mut spans = Vec::with_capacity(starts.len());
    for (line, &s) in starts.iter().enumerate() {
        if s == source.len() {
            break; // phantom last line of a source ending with a newline
        }
        let nl = if line + 1 < starts.len() {
            starts[line + 1] - 1
        } else {
            source.len()
        };
        let mut end = nl;
        if end > s && bytes[end - 1] == b'\r' {
            end -= 1;
        }
        spans.push((s, end));
    }
    spans
}

struct LineRec {
    /// 0-based line index.
    line: u32,
    start: usize,
    content_end: usize,
    /// First non-`[ \t]` byte, when the leading run and that byte are plain
    /// code — the only lines whose indentation may be rewritten.
    code_first: Option<usize>,
    /// Whitespace-only line whose whitespace is entirely plain code.
    blank_code: bool,
    /// Brace depth at the start of the line.
    depth: u32,
    /// First code byte is `}`: the line sits one level shallower than `depth`.
    closes_block: bool,
    /// The code-state leading whitespace contains a tab.
    leading_tabs: bool,
    /// Leading whitespace width when it is all spaces (0 otherwise).
    leading_spaces: u32,
}

fn line_records(source: &str, scan: &Scan) -> Vec<LineRec> {
    let bytes = source.as_bytes();
    let mut recs = Vec::new();
    for (line_no, (start, content_end)) in line_spans(source).into_iter().enumerate() {
        let mut fc = start;
        while fc < content_end && matches!(bytes[fc], b' ' | b'\t') {
            fc += 1;
        }
        let blank = fc == content_end;
        // `all()` over the leading run: for blank lines that is the whole line.
        let leading_is_code = scan.states[start..fc].iter().all(|&s| s == St::Code);
        let code_first = if !blank && leading_is_code && scan.states[fc] == St::Code {
            Some(fc)
        } else {
            None
        };
        recs.push(LineRec {
            line: line_no as u32,
            start,
            content_end,
            code_first,
            blank_code: blank && leading_is_code,
            depth: scan.depth_at[start],
            closes_block: code_first.is_some_and(|c| bytes[c] == b'}'),
            leading_tabs: code_first.is_some() && bytes[start..fc].contains(&b'\t'),
            leading_spaces: if code_first.is_some() && bytes[start..fc].iter().all(|&b| b == b' ')
            {
                (fc - start) as u32
            } else {
                0
            },
        });
    }
    recs
}

/// Indentation depth of a line: one level per enclosing block; a line whose
/// first code byte is `}` sits one level shallower.
fn indent_levels(rec: &LineRec) -> u32 {
    if rec.closes_block && rec.depth > 0 {
        rec.depth - 1
    } else {
        rec.depth
    }
}

/// Auto-detect the indent unit: tabs win if any code line indents with one;
/// otherwise the smallest space width seen on depth-1 lines (direct block
/// children), else the smallest width seen anywhere, else 4 spaces.
fn detect_indent_unit(recs: &[LineRec]) -> String {
    if recs.iter().any(|r| r.code_first.is_some() && r.leading_tabs) {
        return "\t".to_string();
    }
    let width = recs
        .iter()
        .filter(|r| r.code_first.is_some() && indent_levels(r) == 1 && r.leading_spaces > 0)
        .map(|r| r.leading_spaces)
        .min()
        .or_else(|| {
            recs.iter()
                .filter(|r| r.code_first.is_some() && r.leading_spaces > 0)
                .map(|r| r.leading_spaces)
                .min()
        })
        .unwrap_or(4);
    " ".repeat(width as usize)
}

// ── fixes ────────────────────────────────────────────────────────────────────

struct Fix {
    /// Line index of `start` — used to clip range-formatting edits.
    line: u32,
    start: usize,
    end: usize,
    new_text: String,
}

/// Per-line whitespace fixes: re-indent code-line starts by block depth and
/// strip code-state trailing whitespace. Blank lines become empty.
///
/// `with_final_newline` must be `true` when the caller appends
/// [`final_newline_fix`] afterwards: that fix owns the whole tail region after
/// the last content byte, so the last line's own trailing-whitespace / blank
/// fixes are skipped to never emit overlapping edits.
fn line_fixes(source: &str, with_final_newline: bool) -> Vec<Fix> {
    let scan = scan(source);
    // Re-indent only documents the parser accepts with balanced braces; a
    // broken document keeps its indentation and gets whitespace hygiene only.
    let reindent = scan.balanced && ParsedDoc::parse(source).errors.is_empty();
    let recs = line_records(source, &scan);
    let unit = detect_indent_unit(&recs);
    let bytes = source.as_bytes();
    let last_line = recs.last().map(|r| r.line);
    let mut fixes = Vec::new();
    for rec in recs {
        // The final-newline fix owns the last line's tail when it will run.
        let tail_owned = with_final_newline && Some(rec.line) == last_line;
        if rec.blank_code {
            if rec.content_end > rec.start && !tail_owned {
                fixes.push(Fix {
                    line: rec.line,
                    start: rec.start,
                    end: rec.content_end,
                    new_text: String::new(),
                });
            }
            continue;
        }
        let Some(fc) = rec.code_first else { continue };
        if reindent {
            let desired = unit.repeat(indent_levels(&rec) as usize);
            if &source[rec.start..fc] != desired.as_str() {
                fixes.push(Fix {
                    line: rec.line,
                    start: rec.start,
                    end: fc,
                    new_text: desired,
                });
            }
        }
        // Trailing `[ \t]` while in plain code (literal content is preserved).
        let mut j = rec.content_end;
        while j > fc && matches!(bytes[j - 1], b' ' | b'\t') && scan.states[j - 1] == St::Code {
            j -= 1;
        }
        if j < rec.content_end && !tail_owned {
            fixes.push(Fix {
                line: rec.line,
                start: j,
                end: rec.content_end,
                new_text: String::new(),
            });
        }
    }
    fixes
}

/// Fix the file tail so it ends with exactly one newline: append one when
/// missing, collapse extra blank lines/trailing spaces, keep a clean tail as is.
fn final_newline_fix(source: &str) -> Option<Fix> {
    let bytes = source.as_bytes();
    if bytes.is_empty() {
        return None;
    }
    let mut s = bytes.len();
    while s > 0 && matches!(bytes[s - 1], b' ' | b'\t' | b'\r' | b'\n') {
        s -= 1;
    }
    let crlf = source.find('\n').is_some_and(|i| source[..i].ends_with('\r'));
    let eol = if crlf { "\r\n" } else { "\n" };
    if s == bytes.len() {
        // Content reaches EOF: no trailing newline at all — append one.
        return Some(Fix {
            line: 0, // document-level fix; `line` only matters for range clipping
            start: bytes.len(),
            end: bytes.len(),
            new_text: eol.to_string(),
        });
    }
    if &source[s..] == eol {
        return None;
    }
    Some(Fix {
        line: 0,
        start: s,
        end: bytes.len(),
        new_text: eol.to_string(),
    })
}

/// Merge per-line fixes into the fewest contiguous `TextEdit`s.
fn merged_edits(source: &str, mut fixes: Vec<Fix>) -> Vec<TextEdit> {
    if fixes.is_empty() {
        return Vec::new();
    }
    fixes.sort_by_key(|f| f.start);
    let starts = line_starts(source);
    let mut merged: Vec<Fix> = Vec::with_capacity(fixes.len());
    for fix in fixes {
        match merged.last_mut() {
            Some(prev) if prev.end == fix.start => {
                prev.new_text.push_str(&fix.new_text);
                prev.end = fix.end;
            }
            _ => merged.push(fix),
        }
    }
    merged
        .into_iter()
        .map(|f| TextEdit {
            range: Range {
                start: position_at(&starts, source, f.start),
                end: position_at(&starts, source, f.end),
            },
            new_text: f.new_text,
        })
        .collect()
}

/// LSP position (UTF-16 columns) for a byte offset, matching the convention of
/// `crate::text::end_position` (`\r` counts towards the column).
fn position_at(starts: &[usize], source: &str, offset: usize) -> Position {
    let line = starts.partition_point(|&s| s <= offset).saturating_sub(1);
    let line_start = starts[line];
    Position {
        line: line as u32,
        character: byte_to_utf16(&source[line_start..offset], offset - line_start),
    }
}

// ── public API ───────────────────────────────────────────────────────────────

/// Whole-document fallback format. `None` when nothing needs changing.
pub fn format_document(source: &str) -> Option<Vec<TextEdit>> {
    let mut fixes = line_fixes(source, true);
    if let Some(fix) = final_newline_fix(source) {
        fixes.push(fix);
    }
    let edits = merged_edits(source, fixes);
    if edits.is_empty() {
        None
    } else {
        Some(edits)
    }
}

/// Fallback range format: document-level fixes clipped to the requested lines.
pub fn format_range(source: &str, range: Range) -> Option<Vec<TextEdit>> {
    // Same rule as `formatting::range_edit`: an end on column 0 of a later
    // line doesn't cover that line.
    let last_line = if range.end.character == 0 && range.end.line > range.start.line {
        range.end.line - 1
    } else {
        range.end.line
    };
    let fixes: Vec<Fix> = line_fixes(source, false)
        .into_iter()
        .filter(|f| f.line >= range.start.line && f.line <= last_line)
        .collect();
    let edits = merged_edits(source, fixes);
    if edits.is_empty() {
        None
    } else {
        Some(edits)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn apply(source: &str, edits: &[TextEdit]) -> String {
        let mut text = source.to_string();
        for edit in edits.iter().rev() {
            crate::text::apply_content_change(&mut text, edit.range, &edit.new_text);
        }
        text
    }

    fn formatted(source: &str) -> String {
        let edits = format_document(source).expect("expected edits");
        apply(source, &edits)
    }

    #[test]
    fn reindents_by_brace_depth_with_default_four_spaces() {
        let src = "<?php\nfunction f() {\nif (true) {\ng();\n}\n}\n";
        assert_eq!(
            formatted(src),
            "<?php\nfunction f() {\n    if (true) {\n        g();\n    }\n}\n"
        );
    }

    #[test]
    fn keeps_well_indented_documents_untouched() {
        let src = "<?php\nclass A {\n  function f() {\n    return 1;\n  }\n}\n";
        assert_eq!(format_document(src), None);
    }

    #[test]
    fn reindents_with_detected_two_space_unit_and_is_idempotent() {
        let src = "<?php\nclass A {\n  function f() {\n  return 1;\n  }\n}\n";
        let expected = "<?php\nclass A {\n  function f() {\n    return 1;\n  }\n}\n";
        assert_eq!(formatted(src), expected);
        assert_eq!(format_document(&expected), None);
    }

    #[test]
    fn reindents_tab_indented_documents_with_tabs() {
        let src = "<?php\nfunction f() {\n\tif (true) {\ng();\n\t}\n}\n";
        assert_eq!(
            formatted(src),
            "<?php\nfunction f() {\n\tif (true) {\n\t\tg();\n\t}\n}\n"
        );
    }

    #[test]
    fn strips_trailing_whitespace_and_blank_line_padding() {
        let src = "<?php\n$f = 1;   \n\t\ng();  \n";
        assert_eq!(formatted(src), "<?php\n$f = 1;\n\ng();\n");
    }

    #[test]
    fn string_and_comment_content_is_never_touched() {
        let src = concat!(
            "<?php\n",
            "$s = \"multiline\n",
            "    {  indent kept  }\n",
            "\";\n",
            "f();\n",
            "// comment } here   \n",
            "/* block\n",
            "} still comment\n",
            "*/ g();\n"
        );
        assert_eq!(format_document(src), None);
    }

    #[test]
    fn html_regions_are_left_alone() {
        let src = "<?php echo 1; ?>\n<p>  keep  </p>\n<?php\ng();\n";
        assert_eq!(format_document(src), None);
    }

    #[test]
    fn ensures_single_trailing_newline() {
        assert_eq!(formatted("<?php\n$f = 1;"), "<?php\n$f = 1;\n");
        assert_eq!(formatted("<?php\n$f = 1;\n\n\n"), "<?php\n$f = 1;\n");
        assert_eq!(format_document("<?php\n$f = 1;\n"), None);
        assert_eq!(formatted("<?php\r\n$f = 1;"), "<?php\r\n$f = 1;\r\n");
        assert_eq!(format_document("<?php\r\n$f = 1;\r\n"), None);
    }

    #[test]
    fn unterminated_string_keeps_following_lines_untouched() {
        let src = "<?php\n$s = \"oops   \nf();\n";
        assert_eq!(format_document(src), None);
    }

    #[test]
    fn produces_minimal_edits_only_for_changed_lines() {
        let src = "<?php\nfunction f() {\n    g();\n}\n  h();\n";
        let edits = format_document(src).unwrap();
        assert_eq!(edits.len(), 1);
        assert_eq!(apply(src, &edits), "<?php\nfunction f() {\n    g();\n}\nh();\n");
    }

    #[test]
    fn formatting_is_idempotent_on_a_messy_document() {
        let messy = "<?php\nif ($a) {\nf();\n}\n   \ng();  \n";
        let expected = "<?php\nif ($a) {\n    f();\n}\n\ng();\n";
        assert_eq!(formatted(messy), expected);
        assert_eq!(format_document(&expected), None);
    }

    #[test]
    fn heredoc_body_is_untouched_and_depth_unaffected() {
        let src = "<?php\nfunction f() {\n$s = <<<EOD\n} {\nEOD;\nf();\n}\n";
        assert_eq!(
            formatted(src),
            "<?php\nfunction f() {\n    $s = <<<EOD\n} {\nEOD;\n    f();\n}\n"
        );
        // Nowdoc (`<<<'EOD'`) closes at a bare, unquoted marker line.
        let nowdoc = "<?php\nfunction f() {\n$s = <<<'EOD'\n} {\nEOD;\nf();\n}\n";
        assert_eq!(
            formatted(nowdoc),
            "<?php\nfunction f() {\n    $s = <<<'EOD'\n} {\nEOD;\n    f();\n}\n"
        );
    }

    #[test]
    fn last_line_tail_produces_a_single_edit() {
        // No final newline: the whole tail is one edit.
        let src = "<?php\nf();  ";
        let edits = format_document(src).unwrap();
        assert_eq!(edits.len(), 1);
        assert_eq!(apply(src, &edits), "<?php\nf();\n");
        // Trailing whitespace before the final newline: still one edit.
        let src = "<?php\nf();  \n";
        let edits = format_document(src).unwrap();
        assert_eq!(edits.len(), 1);
        assert_eq!(apply(src, &edits), "<?php\nf();\n");
        // A whitespace-only last line collapses to a single newline.
        let src = "<?php\nf();\n   ";
        let edits = format_document(src).unwrap();
        assert_eq!(edits.len(), 1);
        assert_eq!(apply(src, &edits), "<?php\nf();\n");
        // CRLF tail keeps CRLF.
        let src = "<?php\r\nf();  \r\n";
        let edits = format_document(src).unwrap();
        assert_eq!(edits.len(), 1);
        assert_eq!(apply(src, &edits), "<?php\r\nf();\r\n");
    }

    #[test]
    fn range_formatting_only_touches_the_requested_lines() {
        let src = "<?php\nfunction f() {\ng();\n}\n    h();\n";
        let range = Range {
            start: Position {
                line: 2,
                character: 0,
            },
            end: Position {
                line: 4,
                character: 0,
            },
        };
        let edits = format_range(src, range).unwrap();
        assert_eq!(
            apply(src, &edits),
            "<?php\nfunction f() {\n    g();\n}\n    h();\n"
        );
    }
}
