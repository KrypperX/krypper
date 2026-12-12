use super::{
    changed_identifiers, changed_lines, identifier_ranges, public_api_changes, reference_kind,
    unique_mutation_targets, workspace_path_comparison_key, ChangedFile, ImpactAnalysis,
    ImpactAnalysisError, ImpactCoverage, ImpactEvidenceConfidence, ImpactFile, ImpactReference,
    ImpactReport, OmittedReference, PublicApiStatus, MAX_IMPACT_FILES, MAX_IMPACT_REFERENCES,
    MAX_SYMBOL_QUERIES,
};
use crate::brain::WorkspacePlan;
use crate::contracts::goal_turn::{workspace_mutation_target, WorkspaceAction};
use crate::task_lifecycle::TaskSession;
use crate::tools::{preview_replace_text, preview_workspace_patch, text_revision};
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

pub(crate) fn analyze_plan(
    session: &TaskSession,
    task_id: Uuid,
    turn_id: Uuid,
    plan: &WorkspacePlan,
) -> Result<ImpactAnalysis, ImpactAnalysisError> {
    let targets = unique_mutation_targets(plan)?;
    if targets.len() > MAX_IMPACT_FILES {
        return Err(ImpactAnalysisError::TooManyFiles);
    }

    let mut changed = Vec::new();
    let mut expected_revisions = BTreeMap::new();
    for action in plan.operations() {
        let Some(path) = workspace_mutation_target(action) else {
            continue;
        };
        match action {
            WorkspaceAction::ReplaceText {
                match_text,
                replacement_text,
                ..
            } => {
                let before = session
                    .read_workspace_file(task_id, turn_id, path)
                    .map_err(|_| ImpactAnalysisError::WorkspaceRead)?;
                let after = preview_replace_text(&before, match_text, replacement_text)
                    .map_err(|_| ImpactAnalysisError::InvalidPreview)?;
                expected_revisions.insert(path.clone(), text_revision(&before));
                changed.push(ChangedFile::new(path, Some(before), after)?);
            }
            WorkspaceAction::ApplyPatch { patch, .. } => {
                let before = session
                    .read_workspace_file(task_id, turn_id, path)
                    .map_err(|_| ImpactAnalysisError::WorkspaceRead)?;
                let relative = path
                    .to_str()
                    .ok_or(ImpactAnalysisError::UnsupportedMutation)?;
                let after = preview_workspace_patch(relative, &before, patch)
                    .map_err(|_| ImpactAnalysisError::InvalidPreview)?;
                expected_revisions.insert(path.clone(), text_revision(&before));
                changed.push(ChangedFile::new(path, Some(before), after)?);
            }
            WorkspaceAction::CreateFile { contents, .. } => {
                changed.push(ChangedFile::new(path, None, contents.clone())?);
            }
            WorkspaceAction::CreateDirectory { .. } => {}
            _ => return Err(ImpactAnalysisError::UnsupportedMutation),
        }
    }

    let mut report = ImpactReport {
        coverage: Some(ImpactCoverage::Complete),
        mutation_targets: targets
            .iter()
            .map(|path| path.to_string_lossy().into_owned())
            .collect(),
        ..ImpactReport::default()
    };
    let mut symbols = BTreeSet::new();
    let mut correspondences = Vec::with_capacity(changed.len());
    for file in &changed {
        let (correspondence, old_lines, new_lines) = changed_lines(&file.before, &file.after);
        let changed_len = old_lines.len().max(new_lines.len());
        let start_line = (changed_len > 0).then_some(correspondence.prefix + 1);
        let end_line = (changed_len > 0).then_some(correspondence.prefix + changed_len);
        correspondences.push(correspondence);
        let changed_text = old_lines.iter().chain(new_lines.iter()).copied();
        if changed_text.clone().any(|line| !line.is_ascii()) {
            report.coverage = Some(ImpactCoverage::Partial);
            report.unknowns.push(format!(
                "references in non-ASCII changed text for {} were not searched",
                file.path.display()
            ));
        }
        let (changed_symbols, reordered) = changed_identifiers(&old_lines, &new_lines);
        if reordered {
            report.coverage = Some(ImpactCoverage::Partial);
            report.unknowns.push(
                "identifier order changed among symbols with unchanged counts; impact is unknown"
                    .to_owned(),
            );
        } else if changed_symbols.is_empty() {
            // The identifier scan cannot establish the impact of, for example,
            // changing a comparison operator or a numeric threshold.
            let old_bytes = old_lines
                .iter()
                .flat_map(|line| line.bytes())
                .filter(|byte| !byte.is_ascii_whitespace());
            let new_bytes = new_lines
                .iter()
                .flat_map(|line| line.bytes())
                .filter(|byte| !byte.is_ascii_whitespace());
            if !old_bytes.eq(new_bytes) {
                report.coverage = Some(ImpactCoverage::Partial);
                report.unknowns.push(
                    "non-whitespace changes without identifier changes; impact is unknown"
                        .to_owned(),
                );
            }
        }
        symbols.extend(changed_symbols);
        let (public_api_status, public_api_symbols) = public_api_changes(&file.before, &file.after);
        if public_api_status == PublicApiStatus::Unknown {
            report.coverage = Some(ImpactCoverage::Partial);
            report.unknowns.push(format!(
                "public API status for {} is unknown",
                file.path.display()
            ));
        }
        report.files.push(ImpactFile {
            path: file.path.to_string_lossy().into_owned(),
            before_revision: file.before.as_deref().map(text_revision),
            after_revision: Some(text_revision(&file.after)),
            changed_start_line: start_line,
            changed_end_line: end_line,
            public_api_status,
            public_api_symbols,
        });
    }

    let all_candidates = symbols.into_iter().collect::<Vec<_>>();
    let omitted_short_symbols = all_candidates
        .iter()
        .filter(|symbol| symbol.len() < 3)
        .count();
    if omitted_short_symbols > 0 {
        report.coverage = Some(ImpactCoverage::Partial);
        report.unknowns.push(format!(
            "{omitted_short_symbols} short identifiers were not searched for references"
        ));
    }
    let candidates = all_candidates
        .into_iter()
        .filter(|symbol| symbol.len() >= 3)
        .collect::<Vec<_>>();
    if candidates.len() > MAX_SYMBOL_QUERIES {
        report.coverage = Some(ImpactCoverage::Partial);
        report.truncated = true;
        report.unknowns.push(format!(
            "symbol search was limited to {MAX_SYMBOL_QUERIES} identifiers; remaining references are unknown"
        ));
    }
    let mut omitted_references = Vec::new();
    let mut omitted_non_utf8_sources = false;
    let mut omitted_oversized_sources = false;
    let mut ambiguous_identifier_boundaries = false;
    'symbol_search: for symbol in candidates.iter().take(MAX_SYMBOL_QUERIES) {
        let (locations, omissions) =
            match session.search_advisory_workspace_locations(task_id, turn_id, symbol) {
                Ok(locations) => locations,
                Err(_) => {
                    report.coverage = Some(ImpactCoverage::Partial);
                    report.unknowns.push(format!(
                        "references to {symbol} are unknown because bounded search failed"
                    ));
                    continue;
                }
            };
        omitted_non_utf8_sources |= omissions.non_utf8 > 0;
        omitted_oversized_sources |= omissions.oversized > 0;
        for location in locations {
            if report.references.len() + omitted_references.len() == MAX_IMPACT_REFERENCES {
                report.coverage = Some(ImpactCoverage::Partial);
                report.truncated = true;
                report.unknowns.push(format!(
                    "references were limited to {MAX_IMPACT_REFERENCES}; additional locations are unknown"
                ));
                break;
            }
            let source_range = || {
                let line = location.line;
                match location.path.to_str() {
                    Some(path) => format!("{path}:{line}"),
                    None => format!("at an unrepresentable path on line {line}"),
                }
            };
            let Ok(contents) = session.read_workspace_file(task_id, turn_id, &location.path) else {
                report.coverage = Some(ImpactCoverage::Partial);
                report.unknowns.push(format!(
                    "source range {} changed or became unreadable during analysis",
                    source_range()
                ));
                continue;
            };
            let Some(line) = contents.lines().nth(location.line.saturating_sub(1)) else {
                report.coverage = Some(ImpactCoverage::Partial);
                report.unknowns.push(format!(
                    "source range {} became stale during analysis",
                    source_range()
                ));
                continue;
            };
            let ranges = identifier_ranges(line, symbol);
            if ranges.is_empty() {
                continue;
            }
            let reference_path = location.path.to_str();
            let location_key = workspace_path_comparison_key(&location.path, cfg!(windows));
            let changed_file = changed
                .iter()
                .zip(&correspondences)
                .find(|(file, _)| file.comparison_key == location_key);
            let after_line = changed_file.and_then(|(file, correspondence)| {
                // Reuse the range geometry from the planned edit. The current
                // workspace line above is still authorized and read per location.
                let index = correspondence.after_index(location.line)?;
                file.after.lines().nth(index)
            });
            let kind = reference_kind(&location.path, line);
            let may_remain_after_plan = match changed_file {
                None => true,
                Some(_) => {
                    after_line.is_none_or(|after| !identifier_ranges(after, symbol).is_empty())
                }
            };
            for range in ranges {
                let start_column = range.start_column;
                let end_column = range.end_column;
                let confidence = range.confidence;
                if report.references.len() + omitted_references.len() == MAX_IMPACT_REFERENCES {
                    report.coverage = Some(ImpactCoverage::Partial);
                    report.truncated = true;
                    report.unknowns.push(format!(
                        "references were limited to {MAX_IMPACT_REFERENCES}; additional locations are unknown"
                    ));
                    break 'symbol_search;
                }
                ambiguous_identifier_boundaries |=
                    confidence == ImpactEvidenceConfidence::LexicalHeuristic;
                if let Some(path) = reference_path {
                    report.references.push(ImpactReference {
                        symbol: symbol.clone(),
                        path: path.to_owned(),
                        line: location.line,
                        start_column,
                        end_column,
                        kind,
                        confidence,
                        may_remain_after_plan,
                    });
                } else {
                    // Retain exact native identity only inside the bounded comparison snapshot.
                    omitted_references.push(OmittedReference {
                        path: location.path.clone(),
                        symbol: symbol.clone(),
                        line: location.line,
                        start_column,
                        end_column,
                        kind,
                        confidence,
                        may_remain_after_plan,
                    });
                }
            }
        }
    }

    if ambiguous_identifier_boundaries {
        report.coverage = Some(ImpactCoverage::Partial);
        report.unknowns.push(
            "non-ASCII identifier boundaries could not be confirmed by lexical search".to_owned(),
        );
    }
    if omitted_non_utf8_sources {
        report.coverage = Some(ImpactCoverage::Partial);
        report
            .unknowns
            .push("non-UTF-8 source files were omitted from reference search".to_owned());
    }
    if omitted_oversized_sources {
        report.coverage = Some(ImpactCoverage::Partial);
        report
            .unknowns
            .push("oversized source files were omitted from reference search".to_owned());
    }
    if !omitted_references.is_empty() {
        report.coverage = Some(ImpactCoverage::Partial);
        report.unknowns.push(
            "reference locations with paths that cannot be represented as UTF-8 were omitted"
                .to_owned(),
        );
    }

    for (path, expected) in &expected_revisions {
        let current = session
            .read_workspace_file(task_id, turn_id, path)
            .map_err(|_| ImpactAnalysisError::StaleDuringAnalysis)?;
        if text_revision(&current) != *expected {
            return Err(ImpactAnalysisError::StaleDuringAnalysis);
        }
    }
    report.limitations.push(
        "references use bounded ASCII lexical searches; semantic resolution, macros and generated code are not parsed".to_owned(),
    );
    report.limitations.push(
        "workspace search respects applicable .gitignore rules and skips .git metadata directories; references in ignored paths are outside this report's scope".to_owned(),
    );
    Ok(ImpactAnalysis {
        report,
        expected_revisions,
        omitted_references,
    })
}
