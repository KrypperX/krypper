//! Deterministic workspace-report evidence, separate from the pinned benchmark runs.

use crate::agent_quality::support::TempRoot;
use rejentt::agent_loop::{
    run_goal_turn_with_budget, GoalTurnStopReason, WorkspaceAction, WorkspaceObservation,
};
use rejentt::harness::verification::{
    reconcile_task_state_with_checks, CompletionCheckEvidence, CompletionCheckEvidenceStatus,
    CompletionEvidenceSource, CompletionVerificationStatus, RequiredCompletionCheck,
};
use rejentt::task_lifecycle::{TaskActivityKind, TaskSession, TaskState, TurnState};
use std::fs;
use std::path::Path;

#[test]
fn report_verification_requires_current_facts_and_unchanged_inputs() {
    for (north, south, expected, stale, change_input) in [
        (3, 4, 7, false, false),
        (2, 9, 11, false, false),
        (2, 9, 11, true, false),
        (2, 9, 11, false, true),
    ] {
        let root = TempRoot::new("inventory-report").unwrap();
        let north_source = format!("{north}\nprivate-source-note-north\n");
        let south_source = format!("{south}\nprivate-source-note-south\n");
        fs::write(root.path().join("north.txt"), &north_source).unwrap();
        fs::write(root.path().join("south.txt"), &south_source).unwrap();

        let goal =
            "Report the combined count from the two workspace files without changing either input";
        let mut session = TaskSession::new_in_workspace(root.path()).unwrap();
        let task = session.create_task(goal);
        let task_id = task.id();
        task.transition(TaskState::Running).unwrap();
        let turn_id = task.create_turn().unwrap();
        task.transition_turn(turn_id, TurnState::Running).unwrap();

        let mut decisions = |_: &str, observations: &[WorkspaceObservation]| match observations {
            [] => WorkspaceAction::ReadFile {
                path: "north.txt".into(),
            },
            [WorkspaceObservation::FileRead { path, .. }] if path == Path::new("north.txt") => {
                WorkspaceAction::ReadFile {
                    path: "south.txt".into(),
                }
            }
            [WorkspaceObservation::FileRead {
                path: a,
                contents: x,
            }, WorkspaceObservation::FileRead {
                path: b,
                contents: y,
            }] if a == Path::new("north.txt") && b == Path::new("south.txt") => {
                let count = |input: &str| input.lines().next().unwrap().parse::<u32>().unwrap();
                let reported = if stale { 7 } else { count(x) + count(y) };
                WorkspaceAction::CreateFile {
                    path: "report.txt".into(),
                    contents: format!("Total items: {reported}\n"),
                }
            }
            [WorkspaceObservation::FileRead { .. }, WorkspaceObservation::FileRead { .. }, WorkspaceObservation::FileCreated { .. }]
                if change_input =>
            {
                WorkspaceAction::ReplaceText {
                    path: "north.txt".into(),
                    match_text: format!("{north}\n"),
                    replacement_text: "99\n".into(),
                }
            }
            [WorkspaceObservation::FileRead { .. }, WorkspaceObservation::FileRead { .. }, WorkspaceObservation::FileCreated { .. }]
            | [WorkspaceObservation::FileRead { .. }, WorkspaceObservation::FileRead { .. }, WorkspaceObservation::FileCreated { .. }, WorkspaceObservation::TextReplaced { .. }] => {
                WorkspaceAction::Complete {
                    result: "Report ready".into(),
                }
            }
            other => panic!("unexpected observation sequence: {other:?}"),
        };
        let result =
            run_goal_turn_with_budget(&mut session, task_id, turn_id, goal, 5, &mut decisions)
                .unwrap();
        assert_eq!(result.stop_reason(), GoalTurnStopReason::Completed);
        assert_eq!(result.actions_taken(), if change_input { 5 } else { 4 });

        // Independent expected values come from the cases, never from the
        // scripted producer or its success claim.
        let report = fs::read_to_string(root.path().join("report.txt")).unwrap();
        assert!(!report.contains("private-source-note"));
        let inputs_unchanged = fs::read_to_string(root.path().join("north.txt")).unwrap()
            == north_source
            && fs::read_to_string(root.path().join("south.txt")).unwrap() == south_source;
        let report_matches = report == format!("Total items: {expected}\n");
        assert_eq!(report_matches, !stale);
        assert_eq!(inputs_unchanged, !change_input);
        let cases = [
            (
                "report_total",
                "Compare report against fixture facts",
                report_matches,
            ),
            (
                "inputs_unchanged",
                "Compare inputs against the original bytes",
                inputs_unchanged,
            ),
        ];
        let required = cases.map(|(id, description, _)| RequiredCompletionCheck {
            id: id.into(),
            description: description.into(),
        });
        let evidence = cases.map(|(id, summary, passed)| CompletionCheckEvidence {
            check_id: id.into(),
            status: if passed {
                CompletionCheckEvidenceStatus::Passed
            } else {
                CompletionCheckEvidenceStatus::Failed
            },
            source: CompletionEvidenceSource::DeterministicLocalCheck,
            summary: summary.into(),
        });
        let verification = reconcile_task_state_with_checks(
            &mut session,
            task_id,
            result.stop_reason(),
            &required,
            &evidence,
        )
        .unwrap();
        let (expected_verification, expected_state) = if stale || change_input {
            (CompletionVerificationStatus::Failed, TaskState::Failed)
        } else {
            (CompletionVerificationStatus::Passed, TaskState::Succeeded)
        };
        assert_eq!(verification.status, expected_verification);
        for (verified, (_, _, passed)) in verification.checks.iter().zip(cases) {
            assert_eq!(
                verified.status,
                if passed {
                    CompletionVerificationStatus::Passed
                } else {
                    CompletionVerificationStatus::Failed
                }
            );
        }
        let task = session.get_task(task_id).unwrap();
        assert_eq!(task.state(), expected_state);
        assert!(!format!("{:?}", task.activity_history()).contains("private-source-note"));
    }
}

#[test]
fn partial_report_evidence_stays_unknown_despite_completed_turn() {
    let root = TempRoot::new("partial-inventory-report").unwrap();
    let source = root.path().join("north.txt");
    fs::write(&source, "3\n").unwrap();

    let goal = "Write a report from both input files";
    let mut session = TaskSession::new_in_workspace(root.path()).unwrap();
    let task = session.create_task(goal);
    let task_id = task.id();
    task.transition(TaskState::Running).unwrap();
    let turn_id = task.create_turn().unwrap();
    task.transition_turn(turn_id, TurnState::Running).unwrap();

    let mut decisions = |_: &str, observations: &[WorkspaceObservation]| match observations {
        [] => WorkspaceAction::ReadFile {
            path: "north.txt".into(),
        },
        [WorkspaceObservation::FileRead { .. }] => WorkspaceAction::Complete {
            result: "Report ready".into(),
        },
        _ => panic!("the fixture only reads one input before claiming completion"),
    };
    let result =
        run_goal_turn_with_budget(&mut session, task_id, turn_id, goal, 2, &mut decisions).unwrap();
    assert_eq!(result.stop_reason(), GoalTurnStopReason::Completed);
    assert_eq!(fs::read_to_string(source).unwrap(), "3\n");
    assert!(!root.path().join("report.txt").exists());

    let verification = reconcile_task_state_with_checks(
        &mut session,
        task_id,
        result.stop_reason(),
        &[
            RequiredCompletionCheck {
                id: "source_preserved".into(),
                description: "Existing source is unchanged".into(),
            },
            RequiredCompletionCheck {
                id: "report_total".into(),
                description: "Both facts are available and the report matches their total".into(),
            },
        ],
        &[CompletionCheckEvidence {
            check_id: "source_preserved".into(),
            status: CompletionCheckEvidenceStatus::Passed,
            source: CompletionEvidenceSource::DeterministicLocalCheck,
            summary: "Read back the original source".into(),
        }],
    )
    .unwrap();
    assert_eq!(verification.status, CompletionVerificationStatus::Unknown);
    assert_eq!(
        verification.checks[0].status,
        CompletionVerificationStatus::Passed
    );
    assert_eq!(
        verification.checks[1].status,
        CompletionVerificationStatus::Unknown
    );
    assert_eq!(
        session.get_task(task_id).unwrap().state(),
        TaskState::Failed
    );
}

#[test]
fn resumed_report_uses_current_facts_without_repeating_a_saved_write() {
    let root = TempRoot::new("resumed-inventory-report").unwrap();
    fs::write(root.path().join("south.txt"), "4\n").unwrap();
    let goal = "Reconcile inventory from the latest two inputs";
    let mut session = TaskSession::new_in_workspace(root.path()).unwrap();
    let task = session.create_task(goal);
    let task_id = task.id();
    task.transition(TaskState::Running).unwrap();
    let first_turn = task.create_turn().unwrap();
    task.transition_turn(first_turn, TurnState::Running)
        .unwrap();
    let mut first = |_: &str, observations: &[WorkspaceObservation]| match observations {
        [] => WorkspaceAction::CreateFile {
            path: "north.txt".into(),
            contents: "8\n".into(),
        },
        [WorkspaceObservation::FileCreated { .. }] => WorkspaceAction::Continue,
        _ => panic!("unexpected first-turn observation"),
    };
    let prefix =
        run_goal_turn_with_budget(&mut session, task_id, first_turn, goal, 3, &mut first).unwrap();
    assert_eq!(prefix.stop_reason(), GoalTurnStopReason::Continued);
    let checkpoint = session.export_checkpoint().unwrap();
    drop(session);

    let north = root.path().join("north.txt");
    fs::write(&north, "9\n").unwrap();
    let mut restored =
        TaskSession::restore_checkpoint_in_workspace(&checkpoint, root.path()).unwrap();
    let task = restored.get_task_mut(task_id).unwrap();
    let next_turn = task.create_turn().unwrap();
    assert_ne!(next_turn, first_turn);
    task.transition_turn(next_turn, TurnState::Running).unwrap();

    let mut next = |_: &str, observations: &[WorkspaceObservation]| match observations {
        [] => WorkspaceAction::ReadFile {
            path: "north.txt".into(),
        },
        [WorkspaceObservation::FileRead { .. }] => WorkspaceAction::ReadFile {
            path: "south.txt".into(),
        },
        [WorkspaceObservation::FileRead {
            contents: north, ..
        }, WorkspaceObservation::FileRead {
            contents: south, ..
        }] => {
            let total = north.trim().parse::<u32>().unwrap() + south.trim().parse::<u32>().unwrap();
            WorkspaceAction::CreateFile {
                path: "report.txt".into(),
                contents: format!("Total items: {total}\n"),
            }
        }
        [_, _, WorkspaceObservation::FileCreated { .. }] => WorkspaceAction::Complete {
            result: "Report ready".into(),
        },
        _ => panic!("unexpected resumed-turn observation"),
    };
    let result =
        run_goal_turn_with_budget(&mut restored, task_id, next_turn, goal, 4, &mut next).unwrap();
    assert_eq!(result.stop_reason(), GoalTurnStopReason::Completed);
    assert_eq!(fs::read_to_string(&north).unwrap(), "9\n");
    let report = fs::read_to_string(root.path().join("report.txt")).unwrap();
    let evidence = CompletionCheckEvidence {
        check_id: "report_total_after_resume".into(),
        status: if report == "Total items: 13\n" {
            CompletionCheckEvidenceStatus::Passed
        } else {
            CompletionCheckEvidenceStatus::Failed
        },
        source: CompletionEvidenceSource::DeterministicLocalCheck,
        summary: "Read back the expected count from the resumed report".into(),
    };
    let verification = reconcile_task_state_with_checks(
        &mut restored,
        task_id,
        result.stop_reason(),
        &[RequiredCompletionCheck {
            id: "report_total_after_resume".into(),
            description: "Resumed report includes the updated input".into(),
        }],
        &[evidence],
    )
    .unwrap();
    assert_eq!(verification.status, CompletionVerificationStatus::Passed);
    let task = restored.get_task(task_id).unwrap();
    assert_eq!(task.state(), TaskState::Succeeded);
    let write_turns: Vec<_> = task
        .activity_history()
        .iter()
        .filter(|event| event.summary().kind() == TaskActivityKind::FileCreated)
        .map(|event| event.turn_id())
        .collect();
    assert_eq!(write_turns, [first_turn, next_turn]);
}

#[test]
fn verified_report_requires_both_human_and_machine_readable_artifacts() {
    use CompletionVerificationStatus::{Failed, Passed, Unknown};
    for (stale_machine_total, duplicate_machine_evidence, expected_status) in [
        (false, false, Passed),
        (true, false, Failed),
        (false, true, Unknown),
    ] {
        let root = TempRoot::new("paired-inventory-report").unwrap();
        let source = root.path().join("counts.txt");
        fs::write(&source, "3\n4\nunrelated-private-source-note\n").unwrap();

        let goal = "Write a human-readable inventory summary and a JSON record";
        let mut session = TaskSession::new_in_workspace(root.path()).unwrap();
        let task = session.create_task(goal);
        let task_id = task.id();
        task.transition(TaskState::Running).unwrap();
        let turn_id = task.create_turn().unwrap();
        task.transition_turn(turn_id, TurnState::Running).unwrap();

        let total_from_source = |source: &str| {
            source
                .lines()
                .take(2)
                .map(|line| line.parse::<u32>().unwrap())
                .sum::<u32>()
        };
        let mut decisions = |_: &str, observations: &[WorkspaceObservation]| match observations {
            [] => WorkspaceAction::ReadFile {
                path: "counts.txt".into(),
            },
            [WorkspaceObservation::FileRead { contents, .. }] => WorkspaceAction::CreateFile {
                path: "report.txt".into(),
                contents: format!("Total items: {}\n", total_from_source(contents)),
            },
            [WorkspaceObservation::FileRead { contents, .. }, WorkspaceObservation::FileCreated { .. }] =>
            {
                let total_items = if stale_machine_total {
                    6
                } else {
                    total_from_source(contents)
                };
                WorkspaceAction::CreateFile {
                    path: "report.json".into(),
                    contents: serde_json::json!({"total_items": total_items}).to_string(),
                }
            }
            [WorkspaceObservation::FileRead { .. }, WorkspaceObservation::FileCreated { .. }, WorkspaceObservation::FileCreated { .. }] => {
                WorkspaceAction::Complete {
                    result: "Both reports ready".into(),
                }
            }
            _ => panic!("unexpected mixed-artifact fixture observation"),
        };
        let result =
            run_goal_turn_with_budget(&mut session, task_id, turn_id, goal, 4, &mut decisions)
                .unwrap();
        assert_eq!(result.stop_reason(), GoalTurnStopReason::Completed);
        assert_eq!(result.actions_taken(), 4);

        // Read both outputs back. Expected facts are fixture constants, not
        // derived from one output or the scripted producer's completion claim.
        let text = fs::read_to_string(root.path().join("report.txt")).unwrap();
        let json = fs::read_to_string(root.path().join("report.json")).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        let checks = [
            (
                "human_report",
                "Human summary matches the fixture total",
                text == "Total items: 7\n",
            ),
            (
                "machine_report",
                "JSON artifact matches the fixture total and shape",
                parsed == serde_json::json!({"total_items": 7}),
            ),
        ];
        assert!(checks[0].2);
        assert_eq!(checks[1].2, !stale_machine_total);
        let required = checks.map(|(id, description, _)| RequiredCompletionCheck {
            id: id.into(),
            description: description.into(),
        });
        let mut evidence = Vec::from(checks.map(|(id, _, passed)| CompletionCheckEvidence {
            check_id: id.into(),
            status: if passed {
                CompletionCheckEvidenceStatus::Passed
            } else {
                CompletionCheckEvidenceStatus::Failed
            },
            source: CompletionEvidenceSource::DeterministicLocalCheck,
            summary: "Read back the corresponding artifact independently".into(),
        }));
        if duplicate_machine_evidence {
            // A repeated result is ambiguous, even when the bytes are correct
            // and both copies agree. It must not be treated as one check.
            evidence.push(evidence[1].clone());
        }
        let verified = reconcile_task_state_with_checks(
            &mut session,
            task_id,
            result.stop_reason(),
            &required,
            &evidence,
        )
        .unwrap();
        let expected_state = if expected_status == Passed {
            TaskState::Succeeded
        } else {
            TaskState::Failed
        };
        assert_eq!(
            verified.checks[0].status,
            CompletionVerificationStatus::Passed
        );
        assert_eq!(verified.checks[1].status, expected_status);
        assert_eq!(verified.status, expected_status);
        let task = session.get_task(task_id).unwrap();
        assert_eq!(task.state(), expected_state);
        assert_eq!(
            task.activity_history()
                .iter()
                .filter(|event| event.summary().kind() == TaskActivityKind::FileCreated)
                .count(),
            2
        );
        assert_eq!(
            fs::read_to_string(&source).unwrap(),
            "3\n4\nunrelated-private-source-note\n"
        );
        assert!(!text.contains("unrelated-private-source-note"));
        assert!(!json.contains("unrelated-private-source-note"));
        assert!(!format!("{:?}", task.activity_history()).contains("unrelated-private-source-note"));
    }
}

#[test]
fn local_report_uses_an_approved_fixture_tool_but_never_runs_a_denied_one() {
    use rejentt::extensions::{
        CapabilityContext, CapabilityGrant, ExtensionAuthority, ExtensionDescriptor,
        ExtensionEffect, ExtensionTool, EXTENSION_CONTRACT_VERSION,
    };
    use rejentt::harness::execution::{
        run_goal_turn_with_budget_and_approved_extensions, ExtensionApprovalGate,
        ExtensionApprovalRequest, GoalTurnError, RegisteredExtensionWithArguments, TurnExtensions,
    };
    use serde_json::{json, Value};
    use std::sync::atomic::{AtomicUsize, Ordering};

    static CALLS: AtomicUsize = AtomicUsize::new(0);
    fn stock_lookup(arguments: &Value) -> String {
        assert_eq!(arguments, &json!({"region":"north"}));
        CALLS.fetch_add(1, Ordering::Relaxed);
        json!({"total_items":9,"internal_note":"private-tool-fixture-note"}).to_string()
    }

    for (allow, pause_after_write) in [(false, false), (true, false), (true, true)] {
        let before = CALLS.load(Ordering::Relaxed);
        let root = TempRoot::new("approved-inventory-lookup").unwrap();
        let goal = "Make a report using the authorized local inventory lookup";
        let mut session = TaskSession::new_in_workspace(root.path()).unwrap();
        let task = session.create_task(goal);
        let task_id = task.id();
        task.transition(TaskState::Running).unwrap();
        let turn_id = task.create_turn().unwrap();
        task.transition_turn(turn_id, TurnState::Running).unwrap();
        let grant = CapabilityGrant {
            task_id,
            namespace: "inventory".into(),
            operation: "lookup".into(),
            effect: ExtensionEffect::ReadWorkspace,
            generation: 1,
            host_approved: false,
        };
        let registry = [RegisteredExtensionWithArguments {
            tool: ExtensionTool {
                descriptor: ExtensionDescriptor {
                    version: EXTENSION_CONTRACT_VERSION,
                    namespace: "inventory",
                    name: "lookup",
                    effect: ExtensionEffect::ReadWorkspace,
                    authority: ExtensionAuthority::Task,
                },
                description: "Read a synthetic inventory record",
                parameters: json!({
                    "type":"object",
                    "properties":{"region":{"type":"string"}},
                    "required":["region"],
                    "additionalProperties":false,
                }),
                grant: &grant,
            },
            execute: stock_lookup,
        }];
        let extensions = TurnExtensions {
            registry: &registry,
            context: CapabilityContext {
                task_id,
                generation: 1,
                task_authorized: true,
            },
        };
        let mut lookup_context = || Ok(extensions.context);
        let mut prompt_count = 0;
        let mut prompt = |request: &ExtensionApprovalRequest| {
            assert_eq!(request.qualified_name, "inventory_lookup");
            assert_eq!(request.arguments, json!({"region":"north"}));
            prompt_count += 1;
            Ok(allow)
        };
        let mut gate = ExtensionApprovalGate::new(&mut lookup_context, &mut prompt);
        let mut decide = |_: &str, prior: &[WorkspaceObservation]| match prior {
            [] => WorkspaceAction::Extension {
                name: "inventory_lookup".into(),
                arguments: json!({"region":"north"}),
            },
            [WorkspaceObservation::ExtensionCompleted { name, result }]
                if name == "inventory_lookup" =>
            {
                let record: Value = serde_json::from_str(result).unwrap();
                WorkspaceAction::CreateFile {
                    path: "report.txt".into(),
                    contents: format!("Total items: {}\n", record["total_items"]),
                }
            }
            [WorkspaceObservation::ExtensionCompleted { .. }, WorkspaceObservation::FileCreated { .. }]
                if pause_after_write =>
            {
                WorkspaceAction::Continue
            }
            [WorkspaceObservation::ExtensionCompleted { .. }, WorkspaceObservation::FileCreated { .. }] => {
                WorkspaceAction::Complete {
                    result: "Inventory ready".into(),
                }
            }
            _ => panic!("unexpected inventory extension observations"),
        };
        let result = run_goal_turn_with_budget_and_approved_extensions(
            &mut session,
            task_id,
            turn_id,
            goal,
            4,
            &mut decide,
            &extensions,
            &mut gate,
        );
        assert_eq!(prompt_count, 1);
        let report_path = root.path().join("report.txt");
        if allow {
            let turn = result.unwrap();
            assert_eq!(
                turn.stop_reason(),
                if pause_after_write {
                    GoalTurnStopReason::Continued
                } else {
                    GoalTurnStopReason::Completed
                }
            );
            if !pause_after_write {
                assert_eq!(turn.actions_taken(), 3);
            }
            let stop_reason = if pause_after_write {
                let checkpoint = session.export_checkpoint().unwrap();
                assert!(!String::from_utf8_lossy(&checkpoint).contains("private-tool-fixture-note"));
                session =
                    TaskSession::restore_checkpoint_in_workspace(&checkpoint, root.path()).unwrap();
                let task = session.get_task_mut(task_id).unwrap();
                let resumed = task.create_turn().unwrap();
                assert_ne!(resumed, turn_id);
                task.transition_turn(resumed, TurnState::Running).unwrap();
                let mut read_saved_report = |_: &str, seen: &[WorkspaceObservation]| match seen {
                    [] => WorkspaceAction::ReadFile {
                        path: "report.txt".into(),
                    },
                    [WorkspaceObservation::FileRead { path, contents }]
                        if path == Path::new("report.txt") && contents == "Total items: 9\n" =>
                    {
                        WorkspaceAction::Complete {
                            result: "Saved inventory report read".into(),
                        }
                    }
                    _ => panic!("resume must only read the saved report"),
                };
                let finished = run_goal_turn_with_budget(
                    &mut session,
                    task_id,
                    resumed,
                    goal,
                    2,
                    &mut read_saved_report,
                )
                .unwrap();
                assert_eq!(finished.actions_taken(), 2);
                finished.stop_reason()
            } else {
                turn.stop_reason()
            };
            assert_eq!(stop_reason, GoalTurnStopReason::Completed);
            assert_eq!(CALLS.load(Ordering::Relaxed), before + 1);
            let report = fs::read_to_string(report_path).unwrap();
            let verifies = report == "Total items: 9\n";
            let outcome = reconcile_task_state_with_checks(
                &mut session,
                task_id,
                stop_reason,
                &[RequiredCompletionCheck {
                    id: "inventory_total".into(),
                    description: "Report matches the fixed fixture value".into(),
                }],
                &[CompletionCheckEvidence {
                    check_id: "inventory_total".into(),
                    status: if verifies {
                        CompletionCheckEvidenceStatus::Passed
                    } else {
                        CompletionCheckEvidenceStatus::Failed
                    },
                    source: CompletionEvidenceSource::DeterministicLocalCheck,
                    summary: "Read back independently expected report bytes".into(),
                }],
            )
            .unwrap();
            assert_eq!(outcome.status, CompletionVerificationStatus::Passed);
            assert_eq!(
                session.get_task(task_id).unwrap().state(),
                TaskState::Succeeded
            );
            assert_eq!(
                session
                    .get_task(task_id)
                    .unwrap()
                    .activity_history()
                    .iter()
                    .filter(|event| event.summary().kind() == TaskActivityKind::FileCreated)
                    .count(),
                1
            );
        } else {
            assert!(matches!(
                result,
                Err(GoalTurnError::PermissionDenied {
                    action: "registered extension"
                })
            ));
            assert_eq!(CALLS.load(Ordering::Relaxed), before);
            assert!(!report_path.exists());
            assert_ne!(
                session.get_task(task_id).unwrap().state(),
                TaskState::Succeeded
            );
        }
        assert!(!format!(
            "{:?}",
            session.get_task(task_id).unwrap().activity_history()
        )
        .contains("private-tool-fixture-note"));
    }
}

#[test]
fn correct_report_evidence_does_not_override_a_noncompletion_stop() {
    for (terminal_action, budget, expected_stop, expected_state) in [
        (
            WorkspaceAction::Complete {
                result: "Inventory report ready".into(),
            },
            4,
            GoalTurnStopReason::Completed,
            TaskState::Succeeded,
        ),
        (
            WorkspaceAction::Continue,
            4,
            GoalTurnStopReason::Continued,
            TaskState::Running,
        ),
        (
            WorkspaceAction::Continue,
            3,
            GoalTurnStopReason::ActionBudgetExhausted,
            TaskState::Failed,
        ),
        (
            WorkspaceAction::Cancel,
            4,
            GoalTurnStopReason::Cancelled,
            TaskState::Cancelled,
        ),
    ] {
        let root = TempRoot::new("verified-report-stop").unwrap();
        let source_path = root.path().join("source.txt");
        let source_text = "12\nprivate-source-fixture-note\n";
        fs::write(&source_path, source_text).unwrap();
        let goal = "Write a report from the inventory source";
        let mut session = TaskSession::new_in_workspace(root.path()).unwrap();
        let task = session.create_task(goal);
        let task_id = task.id();
        task.transition(TaskState::Running).unwrap();
        let turn_id = task.create_turn().unwrap();
        task.transition_turn(turn_id, TurnState::Running).unwrap();

        let mut decide = |_: &str, observations: &[WorkspaceObservation]| match observations {
            [] => WorkspaceAction::ReadFile {
                path: "source.txt".into(),
            },
            [WorkspaceObservation::FileRead { contents, .. }] => WorkspaceAction::CreateFile {
                path: "report.txt".into(),
                contents: format!("Total items: {}\n", contents.lines().next().unwrap()),
            },
            [WorkspaceObservation::FileRead { .. }, WorkspaceObservation::FileCreated { .. }] => {
                terminal_action.clone()
            }
            other => panic!("unexpected report observations: {other:?}"),
        };
        let turn =
            run_goal_turn_with_budget(&mut session, task_id, turn_id, goal, budget, &mut decide)
                .unwrap();
        assert_eq!(turn.stop_reason(), expected_stop);
        let report_path = root.path().join("report.txt");
        let report = fs::read_to_string(&report_path).unwrap();
        let verification = reconcile_task_state_with_checks(
            &mut session,
            task_id,
            turn.stop_reason(),
            &[RequiredCompletionCheck {
                id: "known_inventory_total".into(),
                description: "Report matches the independently known fixture total".into(),
            }],
            &[CompletionCheckEvidence {
                check_id: "known_inventory_total".into(),
                status: if report == "Total items: 12\n" {
                    CompletionCheckEvidenceStatus::Passed
                } else {
                    CompletionCheckEvidenceStatus::Failed
                },
                source: CompletionEvidenceSource::DeterministicLocalCheck,
                summary: "Read the report and compared it to the fixture expectation".into(),
            }],
        )
        .unwrap();
        assert_eq!(verification.status, CompletionVerificationStatus::Passed);

        let checkpoint = session.export_checkpoint().unwrap();
        let restored =
            TaskSession::restore_checkpoint_in_workspace(&checkpoint, root.path()).unwrap();
        let task = restored.get_task(task_id).unwrap();
        assert_eq!(task.state(), expected_state);
        assert_eq!(fs::read_to_string(&source_path).unwrap(), source_text);
        assert_eq!(
            fs::read_to_string(&report_path).unwrap(),
            "Total items: 12\n"
        );
        assert_eq!(
            task.activity_history()
                .iter()
                .filter(|entry| entry.summary().kind() == TaskActivityKind::FileCreated)
                .count(),
            1,
        );
        assert!(!String::from_utf8_lossy(&checkpoint).contains("private-source-fixture-note"));
    }
}
