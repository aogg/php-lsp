/// Semantic diagnostics bridge.
///
/// Delegates all analysis to the `mir-analyzer` crate and converts its `Issue`
/// type into the `tower-lsp` `Diagnostic` type expected by the LSP backend.
use tower_lsp_server::ls_types::{Diagnostic, DiagnosticSeverity, NumberOrString, Position, Range};

use crate::analysis::diagnostics::PHP_LSP_SOURCE;
use crate::lang::config::DiagnosticsConfig;
use crate::text::Utf16Columns;

/// Run semantic checks on `doc` against the supplied `AnalysisSession`.
/// Ingests the current file through mir's diagnostics-only path and returns
/// LSP diagnostics filtered by `DiagnosticsConfig`.
///
/// Used only by `benches/semantic.rs` to measure raw analyzer cost. It is
/// not on the production request path and skips `DocumentStore`'s salsa
/// caching, PSR-4 lazy-loading, and `collector_issues` diagnostics — for
/// that, see `DocumentStore::get_semantic_issues_salsa` and
/// `compute_open_file_diagnostics`.
#[cfg(any(test, feature = "test-hooks"))]
pub fn semantic_diagnostics(
    uri: &tower_lsp_server::ls_types::Uri,
    doc: &crate::document::ast::ParsedDoc,
    session: &mut mir_analyzer::AnalysisSession,
    cfg: &DiagnosticsConfig,
) -> Vec<Diagnostic> {
    if !cfg.enabled {
        return vec![];
    }
    let file: std::sync::Arc<str> = std::sync::Arc::from(uri.as_str());
    let analysis = session.analyze_file_diagnostics(uri.as_str(), doc.source());
    let class_issues = session.class_issues(std::slice::from_ref(&file));
    let columns = Utf16Columns::new(doc.source());
    analysis
        .issues
        .into_iter()
        .chain(class_issues)
        .filter(|i| !i.suppressed)
        .filter(|i| issue_passes_filter(i, cfg))
        .map(|i| to_lsp_diagnostic(i, &columns))
        .collect()
}

/// Convert pre-computed raw issues (from `db::semantic::semantic_issues`) into
/// LSP diagnostics, applying the user's `DiagnosticsConfig` filter. Keeping
/// filter + conversion outside the salsa query preserves memoization across
/// config toggles (the user flipping a category must not rerun the analyzer).
///
/// `ParseError` issues are always excluded here, regardless of which mir API
/// produced `issues`: php-lsp already surfaces raw parse errors as
/// `SyntaxError` diagnostics from its own parser pass (see
/// `crate::analysis::diagnostics::diagnostics_from_doc`), so this is the one
/// place every issue source funnels through before becoming a `Diagnostic`.
///
/// `source` is the file's text, needed to map mir's code-point columns to UTF-16.
pub fn issues_to_diagnostics(
    issues: &[mir_issues::Issue],
    source: &str,
    cfg: &DiagnosticsConfig,
) -> Vec<Diagnostic> {
    if !cfg.enabled {
        return vec![];
    }
    let columns = Utf16Columns::new(source);
    issues
        .iter()
        .filter(|i| !matches!(i.kind, mir_issues::IssueKind::ParseError { .. }))
        .filter(|i| issue_passes_filter(i, cfg))
        .cloned()
        .map(|i| to_lsp_diagnostic(i, &columns))
        .collect()
}

/// Like [`issues_to_diagnostics`], but additionally holds back
/// workspace-symbol-dependent issues (see [`issue_needs_workspace_index`])
/// while `index_ready` is `false`. Skips the extra filter/clone pass
/// entirely once ready — the common case, well past server startup — so
/// this costs nothing in steady state.
pub fn issues_to_diagnostics_gated(
    issues: &[mir_issues::Issue],
    source: &str,
    cfg: &DiagnosticsConfig,
    index_ready: bool,
) -> Vec<Diagnostic> {
    if index_ready {
        return issues_to_diagnostics(issues, source, cfg);
    }
    let filtered: Vec<mir_issues::Issue> = issues
        .iter()
        .filter(|i| !issue_needs_workspace_index(&i.kind))
        .cloned()
        .collect();
    issues_to_diagnostics(&filtered, source, cfg)
}

/// Whether resolving this issue required looking up a symbol (class,
/// function, method, or trait) by name against the workspace-wide symbol
/// table, as opposed to something derivable from the file's own contents.
///
/// Before the initial workspace scan finishes, that table only reflects the
/// subset of files indexed so far, so these specific kinds can misreport a
/// symbol declared in a not-yet-scanned file as undefined — see issue #242.
/// Everything else (return-type mismatches, unreachable code, duplicate
/// declarations within a file, etc.) is safe to report immediately: it's
/// checked against the file's own text and can't be invalidated by more of
/// the workspace becoming known.
pub fn issue_needs_workspace_index(kind: &mir_issues::IssueKind) -> bool {
    use mir_issues::IssueKind;
    matches!(
        kind,
        IssueKind::UndefinedFunction { .. }
            | IssueKind::UndefinedMethod { .. }
            | IssueKind::UndefinedClass { .. }
            | IssueKind::UndefinedTrait { .. }
    )
}

/// Returns `true` if the mir-analyzer issue is allowed through by the config.
fn issue_passes_filter(issue: &mir_issues::Issue, cfg: &DiagnosticsConfig) -> bool {
    use mir_issues::IssueKind;
    let name = issue.kind.name();
    if cfg.disabled.iter().any(|d| d == name) {
        return false;
    }
    // Cached analyses can predate a taint toggle.
    if name.starts_with("Tainted") {
        return cfg.taint;
    }
    match &issue.kind {
        IssueKind::UndefinedVariable { .. } | IssueKind::PossiblyUndefinedVariable { .. } => {
            cfg.undefined_variables
        }
        IssueKind::UndefinedFunction { .. } | IssueKind::UndefinedMethod { .. } => {
            cfg.undefined_functions
        }
        IssueKind::UndefinedClass { .. } | IssueKind::UndefinedTrait { .. } => {
            cfg.undefined_classes
        }
        IssueKind::InvalidTraitUse { .. } => cfg.type_errors,
        IssueKind::TooFewArguments { .. }
        | IssueKind::TooManyArguments { .. }
        | IssueKind::InvalidPassByReference { .. }
        | IssueKind::InvalidNamedArgument { .. } => cfg.arity_errors,
        // InvalidArgument covers both arity errors and type mismatches in mir-analyzer;
        // show it if either toggle is on.
        IssueKind::InvalidArgument { .. } | IssueKind::PossiblyInvalidArgument { .. } => {
            cfg.arity_errors || cfg.type_errors
        }
        IssueKind::InvalidReturnType { .. }
        | IssueKind::NullMethodCall { .. }
        | IssueKind::NullPropertyFetch { .. }
        | IssueKind::NullArrayAccess
        | IssueKind::NullArgument { .. }
        | IssueKind::PossiblyNullMethodCall { .. }
        | IssueKind::PossiblyNullPropertyFetch { .. }
        | IssueKind::PossiblyNullArrayAccess
        | IssueKind::PossiblyNullArgument { .. }
        | IssueKind::NullableReturnStatement { .. }
        | IssueKind::InvalidPropertyAssignment { .. }
        | IssueKind::InvalidOperand { .. }
        | IssueKind::InvalidCast { .. }
        | IssueKind::AbstractInstantiation { .. }
        | IssueKind::MixedClone
        | IssueKind::ReadonlyPropertyAssignment { .. }
        | IssueKind::ArgumentTypeCoercion { .. } => cfg.type_errors,
        IssueKind::DeprecatedCall { .. }
        | IssueKind::DeprecatedMethodCall { .. }
        | IssueKind::DeprecatedMethod { .. }
        | IssueKind::DeprecatedClass { .. } => cfg.deprecated_calls,
        IssueKind::CircularInheritance { .. } => cfg.type_errors,
        IssueKind::DuplicateClass { .. }
        | IssueKind::DuplicateInterface { .. }
        | IssueKind::DuplicateTrait { .. }
        | IssueKind::DuplicateEnum { .. }
        | IssueKind::DuplicateFunction { .. } => cfg.duplicate_declarations,
        IssueKind::UnusedVariable { .. }
        | IssueKind::UnusedParam { .. }
        | IssueKind::UnusedMethod { .. }
        | IssueKind::UnusedProperty { .. }
        | IssueKind::UnusedFunction { .. } => cfg.unused_symbols,
        IssueKind::MissingReturnType { .. }
        | IssueKind::MissingParamType { .. }
        | IssueKind::MissingPropertyType { .. } => cfg.missing_types,
        IssueKind::MixedArgument { .. }
        | IssueKind::MixedAssignment { .. }
        | IssueKind::MixedMethodCall { .. }
        | IssueKind::MixedPropertyFetch { .. }
        | IssueKind::MixedPropertyAssignment { .. }
        | IssueKind::MixedArrayAccess
        | IssueKind::MixedArrayOffset
        | IssueKind::MixedReturnStatement { .. } => cfg.mixed_usage,
        IssueKind::DocblockTypeContradiction { .. }
        | IssueKind::UnevaluatedCode { .. }
        | IssueKind::IfThisIsMismatch { .. } => true,
        _ => true,
    }
}

fn to_lsp_diagnostic(issue: mir_issues::Issue, columns: &Utf16Columns<&str>) -> Diagnostic {
    // mir uses 1-based lines and code-point columns; LSP uses 0-based lines and UTF-16 columns.
    let line = issue.location.line.saturating_sub(1);
    let line_end = issue.location.line_end.saturating_sub(1).max(line);
    let col_start = columns.convert(line, issue.location.col_start as u32);
    let col_end = columns.convert(line_end, issue.location.col_end as u32);
    let end_character = if line_end == line {
        col_end.max(col_start + 1)
    } else {
        col_end
    };
    Diagnostic {
        range: Range {
            start: Position {
                line,
                character: col_start,
            },
            end: Position {
                line: line_end,
                character: end_character,
            },
        },
        severity: Some(match issue.severity {
            mir_issues::Severity::Error => DiagnosticSeverity::ERROR,
            mir_issues::Severity::Warning => DiagnosticSeverity::WARNING,
            mir_issues::Severity::Info => DiagnosticSeverity::INFORMATION,
        }),
        code: Some(NumberOrString::String(issue.kind.name().to_string())),
        source: Some(PHP_LSP_SOURCE.to_string()),
        message: issue.kind.message(),
        ..Default::default()
    }
}

// ---------------------------------------------------------------------------
// "Undefined class" false-positive suppression
//
// mir-analyzer only models `vendor/<package>` layouts; classes reachable
// through composer `install-path` entries or project roots it doesn't know
// (e.g. FastAdmin/ThinkPHP: `think\Db`, `app\admin\model\*`) are reported as
// missing even though the workspace index holds them — goto-definition
// resolves the very same reference. The two publish funnels
// (`compute_open_file_diagnostics`, `compute_dependent_publishes_owned`)
// re-check class-existence verdicts against the index via
// [`retain_unresolved_class_diagnostics`] and drop the contradicted ones.
// The quickfix path in `handlers/editing.rs` must NOT run this filter: it
// deliberately offers "Add use …" for diagnostics this would remove.
// ---------------------------------------------------------------------------

/// LSP diagnostic codes that assert a class-like symbol is missing. Only
/// these are eligible for suppression; every other diagnostic
/// (`InvalidArgument`, `MissingThrowsDocblock`, `RedundantCast`, …) is
/// published untouched.
fn is_class_existence_code(code: &str) -> bool {
    matches!(
        code,
        "UndefinedClass" | "UndefinedDocblockClass" | "UndefinedThrowsDocblock"
    )
}

/// The class reference parsed back out of a class-existence diagnostic
/// message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UndefinedClassName {
    /// Namespace-resolved FQN as the message spells it, minus any leading `\`
    /// and surrounding whitespace.
    pub fqn: String,
    /// Last `\`-segment of [`Self::fqn`] (`Db` for `think\Db`), the key
    /// `WorkspaceIndexData::unique_class_fqn_by_short_name` matches on.
    pub short_name: String,
}

impl UndefinedClassName {
    /// Recover the referenced class from a class-existence message. mir's
    /// message grammars (`mir_issues::IssueKind::message`):
    /// - `UndefinedClass`         → `Class {fqn} does not exist`
    /// - `UndefinedDocblockClass` → `Docblock type '{fqn}' does not exist`
    /// - `UndefinedThrowsDocblock` → `@throws class '{fqn}' does not exist`
    ///
    /// The name may carry a leading `\`; it is trimmed so every consumer sees
    /// one canonical form. Returns `None` for any other code or a message
    /// that doesn't fit its grammar — callers must keep such diagnostics
    /// verbatim rather than guess.
    pub fn parse(code: &str, message: &str) -> Option<Self> {
        let raw = match code {
            "UndefinedClass" => message
                .strip_prefix("Class ")
                .and_then(|s| s.strip_suffix(" does not exist"))?,
            "UndefinedDocblockClass" => message
                .strip_prefix("Docblock type '")
                .and_then(|s| s.strip_suffix("' does not exist"))?,
            "UndefinedThrowsDocblock" => message
                .strip_prefix("@throws class '")
                .and_then(|s| s.strip_suffix("' does not exist"))?,
            _ => return None,
        };
        let fqn = raw.trim().trim_start_matches('\\');
        if fqn.is_empty() {
            return None;
        }
        // `fqn` is non-empty here, so a last segment always exists.
        let short_name = fqn.rsplit('\\').next().unwrap_or(fqn);
        Some(Self {
            fqn: fqn.to_string(),
            short_name: short_name.to_string(),
        })
    }
}

/// Drop class-existence diagnostics the workspace index overturns, keeping
/// everything else verbatim.
///
/// A diagnostic survives when:
/// - its code isn't a class-existence code (`is_class_existence_code`);
/// - its message doesn't parse into a class name ([`UndefinedClassName::parse`]
///   returned `None` — an unknown message shape must never be silently
///   hidden);
/// - no workspace lookup resolves the name (`is_known_class` returned
///   `false`) — a genuinely missing class is still reported.
///
/// `is_known_class` receives the parsed [`UndefinedClassName`] and answers
/// "does the workspace know this class?". Keeping it a parameter makes this
/// pure and unit-testable without a `DocumentStore`; the concrete lookup set
/// is [`class_known_to_workspace`].
pub fn retain_unresolved_class_diagnostics(
    diags: Vec<Diagnostic>,
    is_known_class: &dyn Fn(&UndefinedClassName) -> bool,
) -> Vec<Diagnostic> {
    diags
        .into_iter()
        .filter(|diag| {
            let Some(code) = (match &diag.code {
                Some(NumberOrString::String(code)) => Some(code.as_str()),
                _ => None,
            }) else {
                return true;
            };
            if !is_class_existence_code(code) {
                return true;
            }
            match UndefinedClassName::parse(code, &diag.message) {
                Some(class) => !is_known_class(&class),
                None => true,
            }
        })
        .collect()
}

/// The workspace-side existence checks for one parsed class name, mirroring
/// the goto-definition index fallback (`handlers/navigation.rs`): exact-FQN
/// resolution, the index declaration scan, then a unique short-name match.
/// Any hit means the workspace knows the class, so mir's "does not exist"
/// verdict is a false positive.
pub fn class_known_to_workspace(
    docs: &crate::DocumentStore,
    wi: &crate::db::workspace_index::WorkspaceIndexData,
    class: &UndefinedClassName,
) -> bool {
    if docs.resolve_class_ref_by_fqn(wi, &class.fqn).is_some() {
        return true;
    }
    if docs.find_declaration(wi, &class.fqn, None).is_some() {
        return true;
    }
    // The short-name fallback recovers case-spelling drift (PHP class names
    // are case-insensitive), not a namespace hop: `App\GlobalOnlyThing` must
    // stay flagged even when a global `GlobalOnlyThing` is indexed, because
    // PHP classes — unlike functions and constants — never fall back to the
    // global namespace.
    match wi.unique_class_fqn_by_short_name(&class.short_name) {
        Some(index_fqn) => {
            namespace_of(&class.fqn).eq_ignore_ascii_case(&namespace_of(index_fqn))
        }
        None => false,
    }
}

/// Everything above the last `\` of a canonical FQN (leading `\` trimmed),
/// lowercased; `""` for a global name.
fn namespace_of(fqn: &str) -> String {
    let trimmed = fqn.trim_start_matches('\\');
    match trimmed.rsplit_once('\\') {
        Some((ns, _)) => ns.to_ascii_lowercase(),
        None => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn to_lsp_diagnostic_sets_code_to_issue_kind_name() {
        use mir_issues::{Issue, IssueKind, Location};
        use std::sync::Arc;
        use tower_lsp_server::ls_types::NumberOrString;

        let location = Location {
            file: Arc::from("file:///test.php"),
            line: 1,
            line_end: 1,
            col_start: 0,
            col_end: 3,
        };
        let issue = Issue::new(
            IssueKind::UndefinedClass {
                name: "Foo".to_string(),
            },
            location,
        );
        let diag = to_lsp_diagnostic(issue, &Utf16Columns::new(""));
        assert_eq!(
            diag.code,
            Some(NumberOrString::String("UndefinedClass".to_string())),
            "diagnostic code must be the IssueKind name so code actions can match by type"
        );
        assert!(
            diag.message.contains("Foo"),
            "diagnostic message should mention the class name"
        );
    }

    #[test]
    fn disabled_list_filters_issue_by_name() {
        use mir_issues::{Issue, IssueKind, Location};
        use std::sync::Arc;

        let issue = Issue::new(
            IssueKind::UndefinedClass {
                name: "Foo".to_string(),
            },
            Location {
                file: Arc::from("file:///test.php"),
                line: 1,
                line_end: 1,
                col_start: 0,
                col_end: 3,
            },
        );
        let mut cfg = DiagnosticsConfig::default();
        assert_eq!(
            issues_to_diagnostics(std::slice::from_ref(&issue), "", &cfg).len(),
            1
        );
        cfg.disabled = vec!["UndefinedClass".to_string()];
        assert!(issues_to_diagnostics(&[issue], "", &cfg).is_empty());
    }

    #[test]
    fn to_lsp_diagnostic_spans_multiple_lines() {
        use mir_issues::{Issue, IssueKind, Location};
        use std::sync::Arc;

        let issue = Issue::new(
            IssueKind::UndefinedClass {
                name: "Foo".to_string(),
            },
            Location {
                file: Arc::from("file:///test.php"),
                line: 2,
                line_end: 4,
                col_start: 8,
                col_end: 1,
            },
        );
        let range = to_lsp_diagnostic(issue, &Utf16Columns::new("")).range;
        assert_eq!(range.start, Position::new(1, 8));
        assert_eq!(range.end, Position::new(3, 1));
    }

    // -- "Undefined class" false-positive suppression -----------------------

    /// Build a minimal diagnostic the way `to_lsp_diagnostic` would.
    fn class_diag(code: &str, message: &str) -> Diagnostic {
        Diagnostic {
            range: Range::default(),
            severity: None,
            code: Some(NumberOrString::String(code.to_string())),
            source: None,
            message: message.to_string(),
            ..Default::default()
        }
    }

    #[test]
    fn undefined_class_message_parses_fqn_and_short_name() {
        let class =
            UndefinedClassName::parse("UndefinedClass", "Class think\\Db does not exist")
                .expect("plain UndefinedClass message must parse");
        assert_eq!(class.fqn, "think\\Db");
        assert_eq!(class.short_name, "Db");
    }

    #[test]
    fn undefined_class_message_with_leading_backslash_is_trimmed() {
        let class =
            UndefinedClassName::parse("UndefinedClass", "Class \\think\\Db does not exist")
                .expect("leading-backslash message must parse");
        assert_eq!(
            class.fqn, "think\\Db",
            "the leading `\\` must be trimmed so FQN lookups see one canonical form"
        );
        assert_eq!(class.short_name, "Db");
    }

    #[test]
    fn docblock_class_message_parses_quoted_fqn() {
        let class = UndefinedClassName::parse(
            "UndefinedDocblockClass",
            "Docblock type 'app\\admin\\model\\OrderKeyword' does not exist",
        )
        .expect("UndefinedDocblockClass message must parse");
        assert_eq!(class.fqn, "app\\admin\\model\\OrderKeyword");
        assert_eq!(class.short_name, "OrderKeyword");
    }

    #[test]
    fn throws_docblock_message_parses_quoted_fqn() {
        let class = UndefinedClassName::parse(
            "UndefinedThrowsDocblock",
            "@throws class 'think\\Exception' does not exist",
        )
        .expect("UndefinedThrowsDocblock message must parse");
        assert_eq!(class.fqn, "think\\Exception");
        assert_eq!(class.short_name, "Exception");
    }

    #[test]
    fn throws_docblock_counts_as_class_existence_code() {
        assert!(is_class_existence_code("UndefinedThrowsDocblock"));
        // Field-observed warm-up wave shape: a `@throws` docblock naming a
        // class the workspace can resolve is dropped; one it can't stays.
        let known = vec![class_diag(
            "UndefinedThrowsDocblock",
            "@throws class 'think\\Exception' does not exist",
        )];
        let kept = retain_unresolved_class_diagnostics(known, &|class| {
            class.fqn == "think\\Exception"
        });
        assert!(
            kept.is_empty(),
            "an index-resolvable @throws verdict must be dropped"
        );
        let unknown = vec![class_diag(
            "UndefinedThrowsDocblock",
            "@throws class 'app\\Gone' does not exist",
        )];
        let kept =
            retain_unresolved_class_diagnostics(unknown, &|class| class.fqn == "think\\Exception");
        assert_eq!(
            kept.len(),
            1,
            "a genuinely missing @throws class must survive"
        );
    }

    #[test]
    fn namespace_prefix_helper_is_case_insensitive_and_global_is_empty() {
        assert_eq!(namespace_of("App\\GlobalOnlyThing"), "app");
        assert_eq!(namespace_of("\\Think\\Db"), "think");
        assert_eq!(namespace_of("GlobalOnlyThing"), "");
        // Case-insensitive agreement is the short-name fallback's purpose.
        assert!(namespace_of("Think\\Db").eq_ignore_ascii_case(&namespace_of("\\think\\Db")));
    }

    #[test]
    fn short_name_fallback_does_not_bridge_namespaces() {
        // The workspace only knows the global `GlobalOnlyThing`; the
        // diagnostic names `App\GlobalOnlyThing`. PHP classes don't fall
        // back to the global namespace, so the verdict must survive.
        let known = vec![class_diag(
            "UndefinedClass",
            "Class App\\GlobalOnlyThing does not exist",
        )];
        let kept = retain_unresolved_class_diagnostics(known, &|class| {
            class.fqn == "GlobalOnlyThing"
        });
        assert_eq!(
            kept.len(),
            1,
            "a namespaced verdict must not be overturned by a same-short-name \
             class in another namespace"
        );
    }

    #[test]
    fn other_codes_and_unparseable_class_messages_do_not_parse() {
        assert!(
            UndefinedClassName::parse("UndefinedFunction", "Function f() is not defined")
                .is_none(),
            "only class-existence codes may parse"
        );
        assert!(
            UndefinedClassName::parse("UndefinedTrait", "Trait App\\T does not exist").is_none(),
            "UndefinedTrait is out of scope for this filter"
        );
        assert!(
            UndefinedClassName::parse("UndefinedClass", "something went wrong").is_none(),
            "a message that doesn't fit the grammar must not yield a name"
        );
        assert!(
            UndefinedClassName::parse("UndefinedClass", "Class  does not exist").is_none(),
            "an empty name must not parse"
        );
        assert!(
            UndefinedClassName::parse("UndefinedClass", "Class \\ does not exist").is_none(),
            "a backslash-only name must not parse"
        );
        assert!(
            UndefinedClassName::parse("UndefinedDocblockClass", "Docblock type '' does not exist")
                .is_none(),
            "an empty docblock name must not parse"
        );
    }

    #[test]
    fn index_known_class_is_dropped_and_everything_else_is_kept() {
        let diags = vec![
            class_diag("UndefinedClass", "Class think\\Db does not exist"),
            class_diag("UndefinedClass", "Class Unknown\\Thing does not exist"),
            class_diag(
                "UndefinedDocblockClass",
                "Docblock type 'app\\admin\\model\\OrderKeyword' does not exist",
            ),
            class_diag("UndefinedClass", "Class \\also\\Known does not exist"),
            class_diag("InvalidArgument", "Argument #1 is invalid"),
            class_diag("UndefinedTrait", "Trait App\\MissingTrait does not exist"),
        ];
        // Stands in for the workspace lookups (`class_known_to_workspace`):
        // only these two FQNs resolve.
        let kept = retain_unresolved_class_diagnostics(diags, &|class| {
            class.fqn == "think\\Db"
                || class.fqn == "app\\admin\\model\\OrderKeyword"
                || class.fqn == "also\\Known"
        });
        let messages: Vec<&str> = kept.iter().map(|d| d.message.as_str()).collect();
        assert_eq!(
            messages,
            vec![
                "Class Unknown\\Thing does not exist",
                "Argument #1 is invalid",
                "Trait App\\MissingTrait does not exist",
            ],
            "index-resolvable class verdicts must be dropped; genuinely missing \
             classes, other codes and other kinds must all survive"
        );
    }

    #[test]
    fn unparseable_class_message_is_never_dropped() {
        let diags = vec![class_diag("UndefinedClass", "Class  does not exist")];
        let kept = retain_unresolved_class_diagnostics(diags, &|_| true);
        assert_eq!(
            kept.len(),
            1,
            "a class-existence diagnostic whose FQN can't be parsed must be kept verbatim"
        );
    }

    #[test]
    fn numeric_or_missing_code_is_never_dropped() {
        let diags = vec![
            Diagnostic {
                range: Range::default(),
                code: Some(NumberOrString::Number(42)),
                message: "Class think\\Db does not exist".to_string(),
                ..Default::default()
            },
            Diagnostic {
                range: Range::default(),
                code: None,
                message: "Class think\\Db does not exist".to_string(),
                ..Default::default()
            },
        ];
        let kept = retain_unresolved_class_diagnostics(diags, &|_| true);
        assert_eq!(
            kept.len(),
            2,
            "only string-coded class-existence diagnostics are filter candidates"
        );
    }
}
