//! Bounded, advisory impact evidence for workspace plans.

mod analysis;

use crate::brain::WorkspacePlan;
use crate::contracts::goal_turn::workspace_mutation_target;
pub use crate::contracts::impact::{
    ImpactCoverage, ImpactEvidenceConfidence, ImpactFile, ImpactReference, ImpactReferenceKind,
    ImpactReport, PublicApiStatus,
};
#[cfg(test)]
use crate::task_lifecycle::TaskSession;
#[cfg(test)]
use crate::tools::text_revision;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::{Path, PathBuf};
#[cfg(test)]
use uuid::Uuid;

const MAX_IMPACT_FILES: usize = 16;
const MAX_SYMBOL_QUERIES: usize = 4;
const MAX_IMPACT_REFERENCES: usize = 64;

/// A reviewed plan paired with the evidence and full revisions used for its final analysis.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ImpactCheckedPlan {
    pub(crate) plan: WorkspacePlan,
    pub(crate) analysis: ImpactAnalysis,
}

/// Internal snapshot for repeated review and execution checks, not a provider-facing contract.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ImpactAnalysis {
    pub(crate) report: ImpactReport,
    pub(crate) expected_revisions: BTreeMap<PathBuf, String>,
    omitted_references: Vec<OmittedReference>,
}

#[derive(Clone, Eq, PartialEq)]
struct OmittedReference {
    path: PathBuf,
    symbol: String,
    line: usize,
    start_column: usize,
    end_column: usize,
    kind: ImpactReferenceKind,
    confidence: ImpactEvidenceConfidence,
    may_remain_after_plan: bool,
}

impl fmt::Debug for OmittedReference {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("OmittedReference(<redacted>)")
    }
}

impl ImpactCheckedPlan {
    /// Returns the model-approved operations that Harness will execute.
    pub fn plan(&self) -> &WorkspacePlan {
        &self.plan
    }

    /// Returns the final bounded source-impact report.
    pub fn report(&self) -> &ImpactReport {
        &self.analysis.report
    }
}

#[derive(Debug, Eq, PartialEq)]
pub(crate) enum ImpactAnalysisError {
    WorkspaceRead,
    UnsupportedMutation,
    TooManyFiles,
    ConflictingEdits,
    InvalidPreview,
    StaleDuringAnalysis,
}

impl fmt::Display for ImpactAnalysisError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::WorkspaceRead => "workspace files could not be read safely for impact analysis",
            Self::UnsupportedMutation => "impact analysis does not support this mutation type",
            Self::TooManyFiles => "impact analysis exceeded its 16-file bound",
            Self::ConflictingEdits => "a plan may mutate each path only once",
            Self::InvalidPreview => "a proposed edit could not be previewed safely",
            Self::StaleDuringAnalysis => "a mutation target changed during impact analysis",
        })
    }
}

impl std::error::Error for ImpactAnalysisError {}

pub(crate) use self::analysis::analyze_plan;

fn unique_mutation_targets(plan: &WorkspacePlan) -> Result<BTreeSet<PathBuf>, ImpactAnalysisError> {
    unique_mutation_targets_with_case_sensitivity(plan, cfg!(windows))
}

fn unique_mutation_targets_with_case_sensitivity(
    plan: &WorkspacePlan,
    case_insensitive_paths: bool,
) -> Result<BTreeSet<PathBuf>, ImpactAnalysisError> {
    let mut normalized_targets = BTreeSet::new();
    let mut targets = BTreeSet::new();
    for path in plan
        .operations()
        .iter()
        .filter_map(workspace_mutation_target)
    {
        let normalized = normalize_workspace_relative_path(path)
            .ok_or(ImpactAnalysisError::UnsupportedMutation)?;
        if !normalized_targets.insert(workspace_path_comparison_key(
            &normalized,
            case_insensitive_paths,
        )) {
            return Err(ImpactAnalysisError::ConflictingEdits);
        }
        targets.insert(path.clone());
    }
    Ok(targets)
}

struct ChangedFile {
    path: PathBuf,
    comparison_key: PathBuf,
    before: Option<String>,
    after: String,
}

impl ChangedFile {
    fn new(
        path: &Path,
        before: Option<String>,
        after: String,
    ) -> Result<Self, ImpactAnalysisError> {
        let normalized = normalize_workspace_relative_path(path)
            .ok_or(ImpactAnalysisError::UnsupportedMutation)?;
        Ok(Self {
            path: path.to_owned(),
            comparison_key: workspace_path_comparison_key(&normalized, cfg!(windows)),
            before,
            after,
        })
    }
}

struct LineCorrespondence {
    prefix: usize,
    old_end: usize,
    new_end: usize,
    old_len: usize,
    new_len: usize,
}

impl LineCorrespondence {
    fn after_index(&self, line: usize) -> Option<usize> {
        let index = line.checked_sub(1)?;
        if index >= self.old_len {
            return None;
        }
        if index < self.prefix {
            Some(index)
        } else if index >= self.old_end {
            self.new_len.checked_sub(self.old_len - index)
        } else if self.old_end == self.new_end {
            Some(index)
        } else {
            None
        }
    }
}

fn changed_lines<'a>(
    before: &'a Option<String>,
    after: &'a str,
) -> (LineCorrespondence, Vec<&'a str>, Vec<&'a str>) {
    let old = before.as_deref().unwrap_or("").lines().collect::<Vec<_>>();
    let new = after.lines().collect::<Vec<_>>();
    let prefix = old
        .iter()
        .zip(&new)
        .take_while(|(left, right)| left == right)
        .count();
    let suffix = old[prefix..]
        .iter()
        .rev()
        .zip(new[prefix..].iter().rev())
        .take_while(|(left, right)| left == right)
        .count();
    let old_end = old.len().saturating_sub(suffix);
    let new_end = new.len().saturating_sub(suffix);
    let old_changed = old[prefix..old_end].to_vec();
    let new_changed = new[prefix..new_end].to_vec();
    let correspondence = LineCorrespondence {
        prefix,
        old_end,
        new_end,
        old_len: old.len(),
        new_len: new.len(),
    };
    (correspondence, old_changed, new_changed)
}

fn changed_identifiers(old_lines: &[&str], new_lines: &[&str]) -> (BTreeSet<String>, bool) {
    let old_counts = identifier_counts(old_lines.iter().copied());
    let new_counts = identifier_counts(new_lines.iter().copied());
    let changed: BTreeSet<String> = old_counts
        .keys()
        .chain(new_counts.keys())
        .filter(|symbol| old_counts.get(*symbol) != new_counts.get(*symbol))
        .cloned()
        .collect();
    // Compare the remaining identifiers independently of frequency changes:
    // adding an unrelated identifier must not hide swapped existing arguments.
    let old_order = old_lines
        .iter()
        .flat_map(|line| line_identifiers(line))
        .filter(|token| !changed.contains(*token));
    let new_order = new_lines
        .iter()
        .flat_map(|line| line_identifiers(line))
        .filter(|token| !changed.contains(*token));
    let reordered = !old_order.eq(new_order);
    (changed, reordered)
}

fn identifier_counts<'a>(lines: impl Iterator<Item = &'a str>) -> BTreeMap<String, usize> {
    let mut result = BTreeMap::new();
    for token in lines.flat_map(line_identifiers) {
        *result.entry(token.to_owned()).or_default() += 1;
    }
    result
}

fn line_identifiers(line: &str) -> impl Iterator<Item = &str> {
    const KEYWORDS: &[&str] = &[
        "as", "async", "await", "bool", "break", "const", "continue", "crate", "else", "enum",
        "false", "fn", "for", "if", "impl", "in", "let", "loop", "match", "mod", "move", "mut",
        "pub", "return", "self", "Self", "static", "struct", "super", "trait", "true", "type",
        "unsafe", "use", "where", "while", "String", "Option", "Result", "Some", "None",
    ];
    let bytes = line.as_bytes();
    let mut index = 0;
    std::iter::from_fn(move || {
        while index < bytes.len() && !is_identifier_start(bytes[index]) {
            index += 1;
        }
        if index == bytes.len() {
            return None;
        }
        let start = index;
        index += 1;
        while index < bytes.len() && is_identifier_continue(bytes[index]) {
            index += 1;
        }
        Some(&line[start..index])
    })
    .filter(|token| !KEYWORDS.contains(token))
}

fn public_declaration_tail(line: &str) -> Option<&str> {
    let suffix = line.trim_start().strip_prefix("pub")?;
    (suffix.is_empty() || suffix.starts_with(char::is_whitespace)).then_some(suffix)
}

fn may_contain_public_api(source: &str) -> bool {
    // Preserve the conservative inline check for public fields or nested items.
    source.contains("pub ")
        || source
            .lines()
            .any(|line| public_declaration_tail(line).is_some())
}

fn public_api_changes(before: &Option<String>, after: &str) -> (PublicApiStatus, Vec<String>) {
    let Some(before) = before else {
        if !may_contain_public_api(after) {
            return (PublicApiStatus::NotApplicable, Vec::new());
        }
        return match public_declarations(after) {
            Some(declarations) if !declarations.is_empty() => (
                PublicApiStatus::Changed,
                declarations
                    .into_iter()
                    .map(|name| format!("added:{name}"))
                    .collect(),
            ),
            _ => (PublicApiStatus::Unknown, Vec::new()),
        };
    };
    if before.as_str() == after {
        return (PublicApiStatus::NoChangeDetected, Vec::new());
    }
    if !may_contain_public_api(before) && !may_contain_public_api(after) {
        return (PublicApiStatus::NoChangeDetected, Vec::new());
    }
    let old = public_declarations(before);
    let new = public_declarations(after);
    if old.is_none() || new.is_none() {
        return (PublicApiStatus::Unknown, Vec::new());
    }
    let old = old.unwrap_or_default();
    let new = new.unwrap_or_default();
    let changes = old
        .difference(&new)
        .map(|name| format!("removed:{name}"))
        .chain(new.difference(&old).map(|name| format!("added:{name}")))
        .collect::<Vec<_>>();
    if changes.is_empty() {
        // Names alone cannot prove API compatibility: parameters, return types, fields and
        // enum variants can change while the item name remains stable. Keep this unknown so
        // the caller routes the report through model review.
        (PublicApiStatus::Unknown, changes)
    } else {
        (PublicApiStatus::Changed, changes)
    }
}

fn normalize_workspace_relative_path(path: &Path) -> Option<PathBuf> {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                if !normalized.pop() {
                    return None;
                }
            }
            std::path::Component::Normal(name) => normalized.push(name),
            std::path::Component::Prefix(_) | std::path::Component::RootDir => return None,
        }
    }
    (!normalized.as_os_str().is_empty()).then_some(normalized)
}

fn workspace_path_comparison_key(path: &Path, case_insensitive_paths: bool) -> PathBuf {
    if case_insensitive_paths {
        // Windows paths are case-insensitive. Lowercase only the comparison key, preserving the
        // caller's original path for all reads and writes. Lossy conversion errs on the safe side
        // by rejecting potentially equivalent non-Unicode paths as duplicates.
        PathBuf::from(path.to_string_lossy().to_lowercase())
    } else {
        path.to_path_buf()
    }
}

fn public_declarations(contents: &str) -> Option<BTreeSet<String>> {
    let mut declarations = BTreeSet::new();
    // An empty tail means the item is on another line. Don't call this
    // a complete declaration scan without parsing across lines.
    for line in contents.lines().filter_map(public_declaration_tail) {
        // Keep the full name token so unsupported Rust identifier spellings
        // cannot be reported as a different ASCII declaration.
        let mut words = line
            .split(|character: char| {
                character.is_whitespace() || matches!(character, '(' | '<' | ':' | '{' | '=' | ';')
            })
            .filter(|word| !word.is_empty());
        let mut kind = words.next()?;
        let mut name = words.next()?;
        // A leading const can be an item kind or a qualifier on a function.
        if matches!(kind, "async" | "unsafe")
            || (kind == "const" && matches!(name, "fn" | "async" | "unsafe" | "extern"))
        {
            while matches!(kind, "const" | "async" | "unsafe") {
                kind = name;
                name = words.next()?;
            }
            if kind != "fn" {
                return None;
            }
        }
        if !matches!(
            kind,
            "fn" | "struct" | "enum" | "trait" | "type" | "const" | "static" | "mod"
        ) {
            return None;
        }
        if kind == "static" && name == "mut" {
            name = words.next()?;
        }
        let mut name_bytes = name.bytes();
        if !name_bytes.next().is_some_and(is_identifier_start)
            || !name_bytes.all(is_identifier_continue)
        {
            return None;
        }
        declarations.insert(name.to_owned());
    }
    Some(declarations)
}

fn reference_kind(path: &Path, line: &str) -> ImpactReferenceKind {
    if path.components().any(|part| part.as_os_str() == "tests")
        || path
            .file_name()
            .is_some_and(|name| name.to_string_lossy().contains("test"))
    {
        ImpactReferenceKind::TestReference
    } else if line.trim_start().starts_with("pub ") {
        ImpactReferenceKind::PublicApiReference
    } else {
        ImpactReferenceKind::SymbolReference
    }
}

struct IdentifierRange {
    start_column: usize,
    end_column: usize,
    confidence: ImpactEvidenceConfidence,
}

fn identifier_ranges(line: &str, symbol: &str) -> Vec<IdentifierRange> {
    let mut search_from = 0;
    let mut ranges = Vec::new();
    while let Some(offset) = line[search_from..].find(symbol) {
        let start = search_from + offset;
        let end = start + symbol.len();
        let before_ok = start == 0 || !is_identifier_continue(line.as_bytes()[start - 1]);
        let after_ok = end == line.len() || !is_identifier_continue(line.as_bytes()[end]);
        if before_ok && after_ok {
            let adjacent = [
                line[..start].chars().next_back(),
                line[end..].chars().next(),
            ];
            let ambiguous = adjacent
                .into_iter()
                .flatten()
                .any(|ch| !ch.is_ascii() && !ch.is_whitespace());
            ranges.push(IdentifierRange {
                start_column: start + 1,
                end_column: end + 1,
                confidence: if ambiguous {
                    ImpactEvidenceConfidence::LexicalHeuristic
                } else {
                    ImpactEvidenceConfidence::ExactSourceRange
                },
            });
        }
        search_from = end;
        if search_from >= line.len() {
            break;
        }
    }
    ranges
}

fn is_identifier_start(byte: u8) -> bool {
    byte.is_ascii_alphabetic() || byte == b'_'
}

fn is_identifier_continue(byte: u8) -> bool {
    is_identifier_start(byte) || byte.is_ascii_digit()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_loop::WorkspaceAction;
    use crate::harness::execution::{
        run_goal_turn_with_impact_checked_plan, GoalTurnStopReason, WorkspaceObservation,
    };
    use crate::task_lifecycle::TurnOutcome;
    use crate::task_lifecycle::{TaskState, TurnState};
    use std::fs;

    struct TempWorkspace(crate::test_support::TempDir);

    impl TempWorkspace {
        fn new() -> Self {
            Self(crate::test_support::TempDir::with_prefix(
                "rejentt-impact-analysis-",
            ))
        }

        fn path(&self) -> &Path {
            self.0.path()
        }
    }

    fn running_session(workspace: &Path) -> (TaskSession, Uuid, Uuid) {
        let mut session = TaskSession::new_in_workspace(workspace).expect("bind workspace");
        let task = session.create_task("inspect source impact");
        let task_id = task.id();
        task.transition(TaskState::Running).expect("start task");
        let turn_id = task.create_turn().expect("create turn");
        task.transition_turn(turn_id, TurnState::Running)
            .expect("start turn");
        (session, task_id, turn_id)
    }

    #[test]
    fn analysis_reports_source_range_test_reference_and_full_revision() {
        let workspace = TempWorkspace::new();
        fs::create_dir_all(workspace.path().join("src")).expect("create src");
        fs::create_dir_all(workspace.path().join("tests")).expect("create tests");
        fs::write(workspace.path().join("src/lib.rs"), "pub fn old_api() {}\n")
            .expect("write source");
        fs::write(
            workspace.path().join("tests/api.rs"),
            "fn check() { old_api(); }\n",
        )
        .expect("write test reference");
        let (session, task_id, turn_id) = running_session(workspace.path());
        let plan = WorkspacePlan::try_from_actions(
            vec![WorkspaceAction::ReplaceText {
                path: PathBuf::from("src/lib.rs"),
                match_text: "old_api".to_owned(),
                replacement_text: "new_api".to_owned(),
            }],
            1,
        )
        .expect("valid plan");

        let ImpactAnalysis {
            report,
            expected_revisions: revisions,
            ..
        } = analyze_plan(&session, task_id, turn_id, &plan)
            .expect("analyze bounded source and test references");

        assert_eq!(report.files[0].public_api_status, PublicApiStatus::Changed);
        assert_eq!(report.files[0].changed_start_line, Some(1));
        assert!(report.references.iter().any(|reference| {
            reference.path == "tests/api.rs"
                && reference.symbol == "old_api"
                && reference.kind == ImpactReferenceKind::TestReference
                && reference.line == 1
        }));
        assert_eq!(revisions[Path::new("src/lib.rs")].len(), 64);
        assert_eq!(report.coverage, Some(ImpactCoverage::Complete));
        assert!(!report.limitations.is_empty());
        assert!(report.unknowns.is_empty());
    }

    #[test]
    fn impact_keeps_small_references_when_regular_contents_are_omitted() {
        let workspace = TempWorkspace::new();
        fs::write(workspace.path().join("lib.rs"), "pub fn old_api() {}\n").unwrap();
        fs::write(
            workspace.path().join("caller.rs"),
            "fn call() { old_api(); }\n",
        )
        .unwrap();
        let invalid = workspace.path().join("invalid.bin");
        let oversized = workspace.path().join("oversized.bin");
        let (session, task_id, turn_id) = running_session(workspace.path());
        let plan = WorkspacePlan::try_from_actions(
            vec![WorkspaceAction::ReplaceText {
                path: PathBuf::from("lib.rs"),
                match_text: "old_api".to_owned(),
                replacement_text: "new_api".to_owned(),
            }],
            1,
        )
        .unwrap();

        for path in [&invalid, &oversized] {
            if path == &invalid {
                fs::write(path, b"\xff").unwrap();
            } else {
                fs::write(path, vec![b'x'; 1024 * 1024 + 1]).unwrap();
            }
            assert!(session
                .search_workspace_tree_text(task_id, turn_id, Path::new("."), "old_api")
                .is_err());
            let analysis = analyze_plan(&session, task_id, turn_id, &plan).unwrap();
            let report = analysis.report;
            assert_eq!(report.coverage, Some(ImpactCoverage::Partial));
            assert!(report
                .references
                .iter()
                .any(|entry| { entry.path == "caller.rs" && entry.symbol == "old_api" }));
            assert!(report
                .unknowns
                .iter()
                .any(|note| note.contains("source files")));
            assert!(!report
                .unknowns
                .iter()
                .any(|note| { note.contains("invalid.bin") || note.contains("oversized.bin") }));
            fs::remove_file(path).unwrap();
        }
    }

    #[test]
    fn dot_prefixed_edit_path_uses_the_same_reference_as_plain_path() {
        let workspace = TempWorkspace::new();
        fs::create_dir(workspace.path().join("src")).unwrap();
        fs::write(workspace.path().join("src/lib.rs"), "pub fn old_api() {}\n").unwrap();
        fs::write(
            workspace.path().join("src/caller.rs"),
            "fn caller() { old_api(); }\n",
        )
        .unwrap();
        let (session, task_id, turn_id) = running_session(workspace.path());
        for edit_path in ["src/lib.rs", "./src/lib.rs"] {
            let plan = WorkspacePlan::try_from_actions(
                vec![WorkspaceAction::ReplaceText {
                    path: PathBuf::from(edit_path),
                    match_text: "old_api".to_owned(),
                    replacement_text: "new_api".to_owned(),
                }],
                1,
            )
            .unwrap();
            let ImpactAnalysis { report, .. } =
                analyze_plan(&session, task_id, turn_id, &plan).unwrap();
            let edited_reference = report
                .references
                .iter()
                .find(|reference| {
                    Path::new(&reference.path) == Path::new("src/lib.rs")
                        && reference.symbol == "old_api"
                })
                .unwrap();
            assert!(!edited_reference.may_remain_after_plan, "{edit_path}");
            assert!(report.references.iter().any(|reference| {
                Path::new(&reference.path) == Path::new("src/caller.rs")
                    && reference.symbol == "old_api"
                    && reference.may_remain_after_plan
            }));
        }
        assert_eq!(
            fs::read_to_string(workspace.path().join("src/lib.rs")).unwrap(),
            "pub fn old_api() {}\n"
        );
    }

    // The fixture requires a filesystem that accepts raw non-UTF-8 names.
    #[cfg(target_os = "linux")]
    #[test]
    fn impact_references_do_not_alias_an_unrepresentable_native_path() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;

        let workspace = TempWorkspace::new();
        let utf8_path = "ref-\u{fffd}.rs";
        let native_path = Path::new(OsStr::from_bytes(b"ref-\xff.rs"));
        fs::write(workspace.path().join("lib.rs"), "pub fn old_api() {}\n").unwrap();
        fs::write(
            workspace.path().join(native_path),
            "fn example() { old_api(); }\n",
        )
        .unwrap();
        fs::write(
            workspace.path().join(utf8_path),
            "\nfn example() { old_api(); }\n",
        )
        .unwrap();
        let (session, task_id, turn_id) = running_session(workspace.path());
        let direct = session
            .search_workspace_tree_text(task_id, turn_id, Path::new("."), "old_api")
            .unwrap();
        assert!(direct
            .iter()
            .any(|hit| hit.path == native_path && hit.line == 1));
        assert!(direct
            .iter()
            .any(|hit| hit.path == Path::new(utf8_path) && hit.line == 2));

        let plan = WorkspacePlan::try_from_actions(
            vec![WorkspaceAction::ReplaceText {
                path: PathBuf::from("lib.rs"),
                match_text: "old_api".to_owned(),
                replacement_text: "new_api".to_owned(),
            }],
            1,
        )
        .unwrap();
        let ImpactAnalysis { report, .. } =
            analyze_plan(&session, task_id, turn_id, &plan).unwrap();

        let reported_lines: Vec<_> = report
            .references
            .iter()
            .filter(|entry| entry.path == utf8_path && entry.symbol == "old_api")
            .map(|entry| entry.line)
            .collect();
        assert_eq!(reported_lines, [2]);
        assert_eq!(report.coverage, Some(ImpactCoverage::Partial));
        assert!(report
            .unknowns
            .iter()
            .any(|reason| reason.contains("cannot be represented as UTF-8")));

        // Native search is literal, but an impact reference must be a whole identifier.
        fs::write(
            workspace.path().join(native_path),
            "fn example() { old_api_suffix(); }\n",
        )
        .unwrap();
        let direct = session
            .search_workspace_tree_text(task_id, turn_id, Path::new("."), "old_api")
            .unwrap();
        assert!(direct.iter().any(|hit| hit.path == native_path));
        let ImpactAnalysis { report, .. } =
            analyze_plan(&session, task_id, turn_id, &plan).unwrap();
        assert!(report.references.iter().any(|entry| {
            entry.path == utf8_path && entry.symbol == "old_api" && entry.line == 2
        }));
        assert_eq!(report.coverage, Some(ImpactCoverage::Complete));
        assert!(report.unknowns.is_empty());
        assert_eq!(
            fs::read_to_string(workspace.path().join("lib.rs")).unwrap(),
            "pub fn old_api() {}\n"
        );
    }

    #[test]
    fn analysis_rejects_multiple_edits_to_one_path_before_mutation() {
        let workspace = TempWorkspace::new();
        fs::write(workspace.path().join("file.rs"), "old name\n").expect("write source");
        let (session, task_id, turn_id) = running_session(workspace.path());
        let plan = WorkspacePlan::try_from_actions(
            vec![
                WorkspaceAction::ReplaceText {
                    path: PathBuf::from("file.rs"),
                    match_text: "old".to_owned(),
                    replacement_text: "new".to_owned(),
                },
                WorkspaceAction::ReplaceText {
                    path: PathBuf::from("file.rs"),
                    match_text: "name".to_owned(),
                    replacement_text: "symbol".to_owned(),
                },
            ],
            2,
        )
        .expect("valid bounded plan");

        assert_eq!(
            analyze_plan(&session, task_id, turn_id, &plan),
            Err(ImpactAnalysisError::ConflictingEdits)
        );
        assert_eq!(
            fs::read_to_string(workspace.path().join("file.rs")).unwrap(),
            "old name\n"
        );
    }

    #[test]
    fn analysis_rejects_lexical_path_aliases_before_mutation() {
        let workspace = TempWorkspace::new();
        fs::create_dir(workspace.path().join("src")).expect("create source directory");
        fs::write(workspace.path().join("file.rs"), "old name\n").expect("write source");
        let (session, task_id, turn_id) = running_session(workspace.path());
        let plan = WorkspacePlan::try_from_actions(
            vec![
                WorkspaceAction::ReplaceText {
                    path: PathBuf::from("file.rs"),
                    match_text: "old".to_owned(),
                    replacement_text: "new".to_owned(),
                },
                WorkspaceAction::ReplaceText {
                    path: PathBuf::from("src/../file.rs"),
                    match_text: "name".to_owned(),
                    replacement_text: "symbol".to_owned(),
                },
            ],
            2,
        )
        .expect("valid bounded plan");

        assert_eq!(
            analyze_plan(&session, task_id, turn_id, &plan),
            Err(ImpactAnalysisError::ConflictingEdits)
        );
        assert_eq!(
            fs::read_to_string(workspace.path().join("file.rs")).unwrap(),
            "old name\n"
        );
    }

    #[test]
    fn case_equivalent_targets_follow_filesystem_path_case_sensitivity() {
        let plan = WorkspacePlan::try_from_actions(
            vec![
                WorkspaceAction::ReplaceText {
                    path: PathBuf::from("Foo.rs"),
                    match_text: "old".to_owned(),
                    replacement_text: "new".to_owned(),
                },
                WorkspaceAction::ReplaceText {
                    path: PathBuf::from("foo.rs"),
                    match_text: "name".to_owned(),
                    replacement_text: "symbol".to_owned(),
                },
            ],
            2,
        )
        .expect("valid bounded plan");

        assert_eq!(
            unique_mutation_targets_with_case_sensitivity(&plan, true),
            Err(ImpactAnalysisError::ConflictingEdits)
        );
        assert_eq!(
            unique_mutation_targets_with_case_sensitivity(&plan, false)
                .expect("case-sensitive paths remain distinct")
                .len(),
            2
        );
    }

    #[test]
    fn analysis_reports_ignored_path_search_scope() {
        let workspace = TempWorkspace::new();
        fs::write(workspace.path().join("source.rs"), "fn old_name() {}\n").expect("write source");
        fs::write(workspace.path().join(".gitignore"), "ignored.rs\n").expect("write ignore rules");
        fs::write(
            workspace.path().join("ignored.rs"),
            "fn caller() { old_name(); }\n",
        )
        .expect("write ignored reference");
        let (session, task_id, turn_id) = running_session(workspace.path());
        let plan = WorkspacePlan::try_from_actions(
            vec![WorkspaceAction::ReplaceText {
                path: PathBuf::from("source.rs"),
                match_text: "old_name".to_owned(),
                replacement_text: "new_name".to_owned(),
            }],
            1,
        )
        .expect("valid bounded plan");

        let ImpactAnalysis { report, .. } = analyze_plan(&session, task_id, turn_id, &plan)
            .expect("analyze bounded source and visible workspace paths");

        assert_eq!(report.coverage, Some(ImpactCoverage::Complete));
        assert!(!report
            .references
            .iter()
            .any(|reference| reference.path == "ignored.rs"));
        assert!(report.limitations.iter().any(|limitation| {
            limitation.contains(".gitignore") && limitation.contains("ignored paths")
        }));
    }

    #[test]
    fn line_correspondence_rebases_only_the_known_regions() {
        let old = Some("prefixé\r\nold\r\nsuffixé\r\n".to_owned());
        let new = "prefixé\nnew\nextra\nsuffixé\n";
        let (mapping, _, _) = changed_lines(&old, new);
        let resolved: Vec<_> = (0..=4)
            .map(|line| mapping.after_index(line).and_then(|i| new.lines().nth(i)))
            .collect();
        assert_eq!(
            resolved,
            [None, Some("prefixé"), None, Some("suffixé"), None]
        );
    }

    #[test]
    fn analysis_preserves_multiple_references_in_one_changed_file() {
        let workspace = TempWorkspace::new();
        fs::write(
            workspace.path().join("source.rs"),
            "fn before() { old_name(); }\nfn old_name() {}\nfn after() { old_name(); }\n",
        )
        .unwrap();
        let (session, task_id, turn_id) = running_session(workspace.path());
        let plan = WorkspacePlan::try_from_actions(
            vec![WorkspaceAction::ReplaceText {
                path: PathBuf::from("source.rs"),
                match_text: "fn old_name() {}".to_owned(),
                replacement_text: "fn new_name() {}".to_owned(),
            }],
            1,
        )
        .unwrap();
        let report = analyze_plan(&session, task_id, turn_id, &plan)
            .unwrap()
            .report;
        let references = report
            .references
            .iter()
            .map(|reference| (reference.line, reference.may_remain_after_plan))
            .collect::<Vec<_>>();
        assert_eq!(references, [(1, true), (2, false), (3, true)]);
    }

    #[test]
    fn analysis_caps_reference_ranges_within_a_line() {
        let workspace = TempWorkspace::new();
        let before = format!("fn old_name() {{ {} }}\n", "old_name(); ".repeat(70));
        fs::write(workspace.path().join("source.rs"), &before).expect("write source");
        let (session, task_id, turn_id) = running_session(workspace.path());
        let plan = WorkspacePlan::try_from_actions(
            vec![WorkspaceAction::ReplaceText {
                path: PathBuf::from("source.rs"),
                match_text: "fn old_name".to_owned(),
                replacement_text: "fn new_name".to_owned(),
            }],
            1,
        )
        .expect("valid bounded plan");

        let ImpactAnalysis { report, .. } = analyze_plan(&session, task_id, turn_id, &plan)
            .expect("analyze bounded source references");

        assert_eq!(report.references.len(), MAX_IMPACT_REFERENCES);
        assert_eq!(report.coverage, Some(ImpactCoverage::Partial));
        assert!(report.truncated);
    }

    #[test]
    fn public_signature_and_membership_changes_remain_unknown_for_review() {
        for (before, after) in [
            (
                "pub fn parse(input: &str) -> usize;\n",
                "pub fn parse(input: Path) -> usize;\n",
            ),
            (
                "pub struct Config { pub name: String }\n",
                "pub struct Config { pub key: String }\n",
            ),
            (
                "pub enum State { Ready }\n",
                "pub enum State { Ready, Broken }\n",
            ),
        ] {
            assert_eq!(
                public_api_changes(&Some(before.to_owned()), after).0,
                PublicApiStatus::Unknown
            );
        }
    }

    #[test]
    fn qualified_public_functions_never_report_a_keyword_as_the_symbol() {
        for (declaration, symbol) in [
            ("pub\tconst fn route() {}\n", "route"),
            ("pub const fn rail() {}\n", "rail"),
            ("pub\tasync fn receive() {}\n", "receive"),
            ("pub const unsafe fn extract() {}\n", "extract"),
            ("pub const LIMIT: usize = 12;\n", "LIMIT"),
            ("pub static mut COUNTER: usize = 0;\n", "COUNTER"),
        ] {
            assert_eq!(
                public_api_changes(&None, declaration),
                (PublicApiStatus::Changed, vec![format!("added:{symbol}")]),
                "{declaration:?}"
            );
        }
        assert_eq!(
            public_api_changes(&None, "pub unsafe extern \"C\" fn call() {}\n"),
            (PublicApiStatus::Unknown, Vec::new())
        );
    }

    #[test]
    fn unsupported_public_names_are_not_reported_as_different_ascii_symbols() {
        for source in [
            "pub fn r#match() {}\n",
            "pub struct Café;\n",
            "pub const ÉLAN: usize = 1;\n",
        ] {
            assert_eq!(
                public_api_changes(&None, source),
                (PublicApiStatus::Unknown, Vec::new()),
                "{source:?}"
            );
        }
        let before = Some("pub fn route() {}\n".to_owned());
        assert_eq!(
            public_api_changes(&before, "pub fn r#match() {}\n"),
            (PublicApiStatus::Unknown, Vec::new())
        );
        assert_eq!(
            public_api_changes(&before, "pub fn reroute() {}\n"),
            (
                PublicApiStatus::Changed,
                vec!["removed:route".to_owned(), "added:reroute".to_owned()]
            )
        );
    }

    #[test]
    fn split_public_visibility_remains_unknown_in_advisory_analysis() {
        let workspace = TempWorkspace::new();
        let before = "pub\nfn route(left: Sender) -> Receiver { todo!() }\n";
        let after = "pub\nfn route(left: Receiver) -> Sender { todo!() }\n";
        fs::write(workspace.path().join("routing.rs"), before).unwrap();
        let (session, task_id, turn_id) = running_session(workspace.path());
        let plan = WorkspacePlan::try_from_actions(
            vec![WorkspaceAction::ReplaceText {
                path: PathBuf::from("routing.rs"),
                match_text: before.trim_end().to_owned(),
                replacement_text: after.trim_end().to_owned(),
            }],
            1,
        )
        .unwrap();
        let analysis = analyze_plan(&session, task_id, turn_id, &plan).unwrap();
        assert_eq!(analysis.report.coverage, Some(ImpactCoverage::Partial));
        assert_eq!(
            analysis.report.files[0].public_api_status,
            PublicApiStatus::Unknown
        );
        assert!(analysis.report.files[0].public_api_symbols.is_empty());
        assert_eq!(
            fs::read_to_string(workspace.path().join("routing.rs")).unwrap(),
            before
        );

        assert_eq!(
            public_api_changes(&None, "pub\nfn route() {}\n").0,
            PublicApiStatus::Unknown
        );
        assert_eq!(
            public_api_changes(&None, "pub\tfn route() {}\n"),
            (PublicApiStatus::Changed, vec!["added:route".to_owned()])
        );
        assert_eq!(
            public_api_changes(
                &Some("fn publish() {}\n".into()),
                "fn publish() { ready(); }\n"
            )
            .0,
            PublicApiStatus::NoChangeDetected
        );
    }

    #[test]
    fn ascii_impact_symbols_do_not_claim_exact_ranges_inside_unicode_identifiers() {
        let workspace = TempWorkspace::new();
        fs::write(workspace.path().join("api.rs"), "fn route() {}\n").unwrap();
        fs::write(
            workspace.path().join("consumer.rs"),
            "fn consume() { éroute(); routeé(); }\nfn valid() { route(); }\n",
        )
        .unwrap();
        let (session, task_id, turn_id) = running_session(workspace.path());
        let plan = WorkspacePlan::try_from_actions(
            vec![WorkspaceAction::ReplaceText {
                path: PathBuf::from("api.rs"),
                match_text: "route".to_owned(),
                replacement_text: "dispatch".to_owned(),
            }],
            1,
        )
        .unwrap();
        let report = analyze_plan(&session, task_id, turn_id, &plan)
            .unwrap()
            .report;
        let external_ranges: Vec<_> = report
            .references
            .iter()
            .filter(|reference| reference.path == "consumer.rs" && reference.symbol == "route")
            .map(|reference| (reference.line, reference.confidence))
            .collect();
        assert_eq!(
            external_ranges,
            [
                (1, ImpactEvidenceConfidence::LexicalHeuristic),
                (1, ImpactEvidenceConfidence::LexicalHeuristic),
                (2, ImpactEvidenceConfidence::ExactSourceRange),
            ]
        );
        assert_eq!(report.coverage, Some(ImpactCoverage::Partial));
        assert!(report
            .unknowns
            .iter()
            .any(|reason| reason.contains("non-ASCII identifier boundaries")));
    }

    #[test]
    fn reordering_count_stable_identifiers_is_not_complete_impact_evidence() {
        for (replacement, expected) in [
            ("send(beta, alpha)", ImpactCoverage::Partial),
            ("send(beta, alpha, extra)", ImpactCoverage::Partial),
            ("send(alpha, beta, extra)", ImpactCoverage::Complete),
            ("send( alpha, beta )", ImpactCoverage::Complete),
        ] {
            let workspace = TempWorkspace::new();
            let before = "fn route(alpha: Item, beta: Item) { send(alpha, beta); }\n";
            fs::write(workspace.path().join("source.rs"), before).unwrap();
            let (session, task_id, turn_id) = running_session(workspace.path());
            let plan = WorkspacePlan::try_from_actions(
                vec![WorkspaceAction::ReplaceText {
                    path: PathBuf::from("source.rs"),
                    match_text: "send(alpha, beta)".to_owned(),
                    replacement_text: replacement.to_owned(),
                }],
                1,
            )
            .unwrap();
            let analysis = analyze_plan(&session, task_id, turn_id, &plan).unwrap();
            assert_eq!(analysis.report.coverage, Some(expected));
            assert_eq!(
                analysis
                    .report
                    .unknowns
                    .iter()
                    .any(|note| note.contains("identifier order")),
                expected == ImpactCoverage::Partial
            );
            assert_eq!(
                fs::read_to_string(workspace.path().join("source.rs")).unwrap(),
                before
            );
        }
    }

    #[test]
    fn non_whitespace_changes_without_identifier_deltas_are_partial() {
        for (replacement, expected) in [
            ("count < 10", ImpactCoverage::Partial),
            ("count > 20", ImpactCoverage::Partial),
            ("count  >  10", ImpactCoverage::Complete),
        ] {
            let workspace = TempWorkspace::new();
            let before = "fn eligible(count: u32) -> bool { count > 10 }\n";
            let path = workspace.path().join("source.rs");
            fs::write(&path, before).unwrap();
            let (session, task_id, turn_id) = running_session(workspace.path());
            let plan = WorkspacePlan::try_from_actions(
                vec![WorkspaceAction::ReplaceText {
                    path: PathBuf::from("source.rs"),
                    match_text: "count > 10".to_owned(),
                    replacement_text: replacement.to_owned(),
                }],
                1,
            )
            .unwrap();
            let report = analyze_plan(&session, task_id, turn_id, &plan)
                .unwrap()
                .report;
            assert_eq!(report.coverage, Some(expected), "{replacement}");
            assert_eq!(
                report
                    .unknowns
                    .iter()
                    .any(|note| note.contains("non-whitespace changes without identifier changes")),
                expected == ImpactCoverage::Partial,
                "{replacement}"
            );
            assert_eq!(fs::read_to_string(path).unwrap(), before);
        }
    }

    #[test]
    fn short_or_unicode_changed_identifiers_are_reported_as_unknown() {
        for (before, after) in [
            ("fn go() { x(); }\n", "fn go() { y(); }\n"),
            ("fn café() {}\n", "fn café_new() {}\n"),
        ] {
            let workspace = TempWorkspace::new();
            fs::write(workspace.path().join("source.rs"), before).expect("write source");
            let (session, task_id, turn_id) = running_session(workspace.path());
            let plan = WorkspacePlan::try_from_actions(
                vec![WorkspaceAction::ReplaceText {
                    path: PathBuf::from("source.rs"),
                    match_text: before.trim_end().to_owned(),
                    replacement_text: after.trim_end().to_owned(),
                }],
                1,
            )
            .expect("bounded plan");

            let ImpactAnalysis { report, .. } =
                analyze_plan(&session, task_id, turn_id, &plan).expect("analyze changed text");

            assert_eq!(report.coverage, Some(ImpactCoverage::Partial));
            assert!(!report.unknowns.is_empty());
        }
    }

    #[test]
    fn analysis_detects_public_api_added_by_a_new_file() {
        let workspace = TempWorkspace::new();
        let (session, task_id, turn_id) = running_session(workspace.path());
        let plan = WorkspacePlan::try_from_actions(
            vec![WorkspaceAction::CreateFile {
                path: PathBuf::from("src/new_api.rs"),
                contents: "pub fn new_api() {}\n".to_owned(),
            }],
            1,
        )
        .expect("bounded plan");

        let ImpactAnalysis { report, .. } =
            analyze_plan(&session, task_id, turn_id, &plan).expect("analyze new file public API");

        assert_eq!(report.files[0].public_api_status, PublicApiStatus::Changed);
        assert!(report.files[0]
            .public_api_symbols
            .contains(&"added:new_api".to_owned()));
    }

    #[test]
    fn atomic_replace_rejects_a_revision_that_changed_after_analysis() {
        let workspace = TempWorkspace::new();
        fs::write(workspace.path().join("file.rs"), "before\n").expect("write source");
        let (session, task_id, turn_id) = running_session(workspace.path());
        let expected = text_revision("before\n");
        fs::write(workspace.path().join("file.rs"), "external edit\n")
            .expect("change source after analysis");

        let result = session.replace_workspace_text_with_revision(
            task_id,
            turn_id,
            Path::new("file.rs"),
            "external",
            "agent",
            Some(&expected),
        );

        assert!(result.is_err());
        assert_eq!(
            fs::read_to_string(workspace.path().join("file.rs")).unwrap(),
            "external edit\n"
        );
    }

    #[test]
    fn denied_path_fails_preflight_without_touching_safe_targets() {
        let workspace = TempWorkspace::new();
        let task_workspace = workspace.path().join("workspace");
        fs::create_dir(&task_workspace).expect("create task workspace");
        fs::write(task_workspace.join("safe.rs"), "old\n").expect("write safe source");
        let outside = workspace.path().join("outside.rs");
        fs::write(&outside, "outside\n").expect("write outside sentinel");
        let (session, task_id, turn_id) = running_session(&task_workspace);
        let plan = WorkspacePlan::try_from_actions(
            vec![
                WorkspaceAction::ReplaceText {
                    path: PathBuf::from("safe.rs"),
                    match_text: "old".to_owned(),
                    replacement_text: "new".to_owned(),
                },
                WorkspaceAction::ReplaceText {
                    path: PathBuf::from("../outside.rs"),
                    match_text: "outside".to_owned(),
                    replacement_text: "changed".to_owned(),
                },
            ],
            2,
        )
        .expect("bounded plan");

        assert_eq!(
            analyze_plan(&session, task_id, turn_id, &plan),
            Err(ImpactAnalysisError::UnsupportedMutation)
        );
        assert_eq!(
            fs::read_to_string(task_workspace.join("safe.rs")).unwrap(),
            "old\n"
        );
        assert_eq!(fs::read_to_string(outside).unwrap(), "outside\n");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn changed_omitted_reference_rejects_the_checked_plan() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;

        let workspace = TempWorkspace::new();
        let target = workspace.path().join("source.rs");
        let hidden = workspace.path().join(OsStr::from_bytes(b"ref-\xff.rs"));
        fs::write(&target, "pub fn old_api() {}\n").unwrap();
        fs::write(&hidden, "fn caller() { old_api(); }\n").unwrap();
        let (mut session, task_id, turn_id) = running_session(workspace.path());
        let plan = WorkspacePlan::try_from_actions(
            vec![WorkspaceAction::ReplaceText {
                path: PathBuf::from("source.rs"),
                match_text: "old_api".to_owned(),
                replacement_text: "new_api".to_owned(),
            }],
            1,
        )
        .unwrap();
        let analysis = analyze_plan(&session, task_id, turn_id, &plan).unwrap();
        assert_eq!(analysis.report.coverage, Some(ImpactCoverage::Partial));
        fs::write(&hidden, "fn caller() { old_api(); old_api(); }\n").unwrap();
        let fresh = analyze_plan(&session, task_id, turn_id, &plan).unwrap();
        assert_eq!(analysis.report, fresh.report);
        assert_eq!(analysis.expected_revisions, fresh.expected_revisions);
        assert_ne!(analysis, fresh);
        let checked = ImpactCheckedPlan { plan, analysis };
        let mut control =
            |_goal: &str, _observations: &[WorkspaceObservation]| WorkspaceAction::Complete {
                result: "must not complete".to_owned(),
            };
        let result = run_goal_turn_with_impact_checked_plan(
            &mut session,
            task_id,
            turn_id,
            "rename source",
            2,
            Ok(checked),
            &mut control,
        )
        .unwrap();
        assert_eq!(result.stop_reason(), GoalTurnStopReason::ActionFailed);
        assert!(matches!(
            result.outcome(),
            Some(TurnOutcome::Failure { .. })
        ));
        assert_eq!(
            fs::read_to_string(&target).unwrap(),
            "pub fn old_api() {}\n"
        );
    }

    #[test]
    fn stale_checked_plan_fails_before_any_planned_mutation() {
        let workspace = TempWorkspace::new();
        fs::write(workspace.path().join("source.rs"), "old_name\n").expect("write source");
        let (mut session, task_id, turn_id) = running_session(workspace.path());
        let plan = WorkspacePlan::try_from_actions(
            vec![WorkspaceAction::ReplaceText {
                path: PathBuf::from("source.rs"),
                match_text: "old_name".to_owned(),
                replacement_text: "new_name".to_owned(),
            }],
            1,
        )
        .expect("bounded plan");
        let analysis =
            analyze_plan(&session, task_id, turn_id, &plan).expect("initial impact analysis");
        let checked = ImpactCheckedPlan { plan, analysis };
        fs::write(workspace.path().join("source.rs"), "concurrent edit\n")
            .expect("change source after analysis");
        let mut control =
            |_goal: &str, _observations: &[WorkspaceObservation]| WorkspaceAction::Complete {
                result: "must not complete".to_owned(),
            };

        let result = run_goal_turn_with_impact_checked_plan(
            &mut session,
            task_id,
            turn_id,
            "rename source",
            2,
            Ok(checked),
            &mut control,
        )
        .expect("record stale precondition as a failed turn");

        assert_eq!(result.stop_reason(), GoalTurnStopReason::ActionFailed);
        assert!(matches!(
            result.outcome(),
            Some(TurnOutcome::Failure { .. })
        ));
        assert_eq!(
            fs::read_to_string(workspace.path().join("source.rs")).unwrap(),
            "concurrent edit\n"
        );
    }
}
