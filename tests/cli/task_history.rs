use super::test_support::TempDir;
use super::{run, run_with_input, run_with_input_allowing_early_close, stderr, stdout};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use std::fs;

fn legacy_task_history_cursor(checkpoint: &[u8], lifecycle: u64, activity: u64) -> String {
    let mut cursor = [0; 49];
    cursor[0] = 1;
    let digest = ring::digest::digest(&ring::digest::SHA256, checkpoint);
    cursor[1..33].copy_from_slice(digest.as_ref());
    cursor[33..41].copy_from_slice(&lifecycle.to_be_bytes());
    cursor[41..49].copy_from_slice(&activity.to_be_bytes());
    URL_SAFE_NO_PAD.encode(cursor)
}

#[test]
fn task_history_reads_checkpoint_pages_without_resuming_effects() {
    let dir = TempDir::new();
    let workspace = dir.path().join("workspace");
    fs::create_dir(&workspace).unwrap();
    let checkpoint = dir.path().join("private-checkpoint.json");
    let checkpoint_path = checkpoint.to_str().unwrap();
    let paused = run_with_input(
        &workspace,
        &[
            "task",
            "--no-config",
            "--goal",
            "private-goal",
            "--max-actions",
            "3",
            "--checkpoint-out",
            checkpoint_path,
        ],
        b"create private-file.txt private-content\ncontinue\n",
    );
    assert!(paused.status.success(), "{}", stderr(&paused));
    let original = fs::read(&checkpoint).unwrap();
    let wrong_workspace = run_with_input(dir.path(), &["task-history", checkpoint_path], b"");
    assert_eq!(wrong_workspace.status.code(), Some(1));
    assert!(wrong_workspace.stdout.is_empty());
    let changed_file = workspace.join("private-file.txt");
    fs::write(&changed_file, "updated by caller").unwrap();

    let read_page = |args: &[&str]| {
        let output = run_with_input_allowing_early_close(
            &workspace,
            args,
            b"create must-not-exist.txt never\n",
        );
        assert!(output.status.success(), "{}", stderr(&output));
        assert!(output.stderr.is_empty(), "{}", stderr(&output));
        let text = stdout(&output);
        assert!(!text.contains("private-"), "{text}");
        assert!(!text.contains("updated by caller"), "{text}");
        serde_json::from_str::<serde_json::Value>(text).unwrap()
    };
    let first = read_page(&["task-history", checkpoint_path, "--limit", "1"]);
    let explicit_snapshot = read_page(&[
        "task-history",
        checkpoint_path,
        "--format",
        "snapshot",
        "--limit",
        "1",
    ]);
    assert_eq!(explicit_snapshot, first);
    assert_eq!(first["version"], 1);
    assert_eq!(first["task_state"], "running");
    assert_eq!(first["lifecycle"][0]["position"], 1);
    assert_eq!(first["activity"][0]["position"], 1);
    assert_eq!(first["activity"][0]["kind"], "file_created");
    assert_eq!(first["has_more"], true);
    let cursor = first["next_cursor"].as_str().unwrap();
    let second_args = [
        "task-history",
        checkpoint_path,
        "--limit",
        "1",
        "--after",
        cursor,
    ];
    let second = read_page(&second_args);
    assert_eq!(second, read_page(&second_args));
    assert_eq!(second["task_id"], first["task_id"]);
    assert_eq!(second["lifecycle"][0]["position"], 2);
    assert_eq!(second["activity"][0]["position"], 2);
    assert_eq!(second["activity"][0]["kind"], "continued");
    let decoded_cursor = URL_SAFE_NO_PAD.decode(cursor).unwrap();
    assert_eq!(decoded_cursor[0], 2);
    assert_eq!(fs::read(&checkpoint).unwrap(), original);
    assert_eq!(
        fs::read_to_string(&changed_file).unwrap(),
        "updated by caller"
    );
    assert!(!workspace.join("must-not-exist.txt").exists());

    // Whitespace changes checkpoint bytes but not the acknowledged event
    // prefix, so the v2 cursor continues at the same history positions.
    let different = dir.path().join("other.json");
    fs::write(&different, [&original[..], b" "].concat()).unwrap();
    let unchanged_prefix = read_page(&[
        "task-history",
        different.to_str().unwrap(),
        "--limit",
        "1",
        "--after",
        cursor,
    ]);
    assert_eq!(unchanged_prefix, second);
    let fresh = read_page(&["task-history", different.to_str().unwrap(), "--limit", "1"]);
    assert_eq!(fresh["task_id"], first["task_id"]);
    assert_eq!(fresh["next_cursor"], first["next_cursor"]);

    // Version 1 remains bound to the exact original bytes.
    let legacy_cursor = legacy_task_history_cursor(&original, 1, 1);
    let legacy_page = read_page(&[
        "task-history",
        checkpoint_path,
        "--limit",
        "1",
        "--after",
        &legacy_cursor,
    ]);
    assert_eq!(legacy_page, second);
    let legacy_expired = run_with_input(
        &workspace,
        &[
            "task-history",
            different.to_str().unwrap(),
            "--after",
            &legacy_cursor,
        ],
        b"",
    );
    assert_eq!(legacy_expired.status.code(), Some(2));
    assert!(legacy_expired.stdout.is_empty());
    assert!(stderr(&legacy_expired).contains("cursor expired"));
}

#[test]
fn task_history_cursor_continues_across_appended_checkpoint_history() {
    let temporary = TempDir::new();
    let workspace = temporary.path().join("workspace");
    fs::create_dir(&workspace).unwrap();
    let first_checkpoint = temporary.path().join("first-checkpoint.json");
    let next_checkpoint = temporary.path().join("next-checkpoint.json");

    let first_pause = run_with_input(
        &workspace,
        &[
            "task",
            "--no-config",
            "--goal",
            "checkpoint cursor reconnect",
            "--max-actions",
            "3",
            "--checkpoint-out",
            first_checkpoint.to_str().unwrap(),
        ],
        b"create before-reconnect.txt first\ncontinue\n",
    );
    assert!(first_pause.status.success(), "{}", stderr(&first_pause));

    let accepted_output = run_with_input(
        &workspace,
        &[
            "task-history",
            first_checkpoint.to_str().unwrap(),
            "--format",
            "events",
        ],
        b"",
    );
    assert!(
        accepted_output.status.success(),
        "{}",
        stderr(&accepted_output)
    );
    let accepted: serde_json::Value = serde_json::from_str(stdout(&accepted_output)).unwrap();
    assert_eq!(accepted["has_more"], false);
    let cursor = accepted["next_cursor"].as_str().unwrap();
    let previous_events = accepted["events"].as_array().unwrap();
    let lifecycle_position = previous_events
        .iter()
        .filter(|event| event["type"] == "task_lifecycle_changed")
        .map(|event| event["history_position"].as_u64().unwrap())
        .max()
        .unwrap();
    let activity_position = previous_events
        .iter()
        .filter(|event| event["type"] == "task_activity_recorded")
        .map(|event| event["activity_position"].as_u64().unwrap())
        .max()
        .unwrap();

    let next_pause = run_with_input(
        &workspace,
        &[
            "task",
            "--no-config",
            "--resume",
            first_checkpoint.to_str().unwrap(),
            "--max-actions",
            "3",
            "--checkpoint-out",
            next_checkpoint.to_str().unwrap(),
        ],
        b"create after-reconnect.txt second\ncontinue\n",
    );
    assert!(next_pause.status.success(), "{}", stderr(&next_pause));

    let continuation = run_with_input(
        &workspace,
        &[
            "task-history",
            next_checkpoint.to_str().unwrap(),
            "--format",
            "events",
            "--after",
            cursor,
        ],
        b"",
    );
    assert!(continuation.status.success(), "{}", stderr(&continuation));
    let page: serde_json::Value = serde_json::from_str(stdout(&continuation)).unwrap();
    assert_eq!(page["task_id"], accepted["task_id"]);
    assert_eq!(page["has_more"], false);
    let events = page["events"].as_array().unwrap();
    assert!(!events.is_empty());
    assert!(events.iter().any(|event| {
        event["type"] == "task_activity_recorded" && event["kind"] == "file_created"
    }));
    for event in events {
        match event["type"].as_str().unwrap() {
            "task_lifecycle_changed" => {
                assert!(event["history_position"].as_u64().unwrap() > lifecycle_position);
            }
            "task_activity_recorded" => {
                assert!(event["activity_position"].as_u64().unwrap() > activity_position);
            }
            other => panic!("unexpected history event type: {other}"),
        }
    }
}

#[test]
fn task_history_cursor_expires_for_forked_or_shortened_history_prefix() {
    let temporary = TempDir::new();
    let workspace = temporary.path().join("workspace");
    fs::create_dir(&workspace).unwrap();
    let base_checkpoint = temporary.path().join("base.json");
    let branch_a = temporary.path().join("branch-a.json");
    let branch_b = temporary.path().join("branch-b.json");

    let base_pause = run_with_input(
        &workspace,
        &[
            "task",
            "--no-config",
            "--goal",
            "forked checkpoint history",
            "--max-actions",
            "3",
            "--checkpoint-out",
            base_checkpoint.to_str().unwrap(),
        ],
        b"create shared.txt base\ncontinue\n",
    );
    assert!(base_pause.status.success(), "{}", stderr(&base_pause));

    for (checkpoint, input) in [
        (
            &branch_a,
            b"create branch-a.txt alpha\ncontinue\n".as_slice(),
        ),
        (&branch_b, b"list .\ncontinue\n".as_slice()),
    ] {
        let branch = run_with_input(
            &workspace,
            &[
                "task",
                "--no-config",
                "--resume",
                base_checkpoint.to_str().unwrap(),
                "--max-actions",
                "3",
                "--checkpoint-out",
                checkpoint.to_str().unwrap(),
            ],
            input,
        );
        assert!(branch.status.success(), "{}", stderr(&branch));
    }

    let branch_page = run_with_input(
        &workspace,
        &[
            "task-history",
            branch_a.to_str().unwrap(),
            "--format",
            "events",
        ],
        b"",
    );
    assert!(branch_page.status.success(), "{}", stderr(&branch_page));
    let branch_page: serde_json::Value = serde_json::from_str(stdout(&branch_page)).unwrap();
    let cursor = branch_page["next_cursor"].as_str().unwrap();

    for checkpoint in [&branch_b, &base_checkpoint] {
        let expired = run_with_input(
            &workspace,
            &[
                "task-history",
                checkpoint.to_str().unwrap(),
                "--format",
                "events",
                "--after",
                cursor,
            ],
            b"",
        );
        assert_eq!(expired.status.code(), Some(2));
        assert!(expired.stdout.is_empty());
        assert!(stderr(&expired).contains("cursor expired"));
    }

    let unrelated_checkpoint = temporary.path().join("unrelated.json");
    let unrelated_task = run_with_input(
        &workspace,
        &[
            "task",
            "--no-config",
            "--goal",
            "a separate task identity",
            "--max-actions",
            "3",
            "--checkpoint-out",
            unrelated_checkpoint.to_str().unwrap(),
        ],
        b"create unrelated.txt separate\ncontinue\n",
    );
    assert!(
        unrelated_task.status.success(),
        "{}",
        stderr(&unrelated_task)
    );
    let expired = run_with_input(
        &workspace,
        &[
            "task-history",
            unrelated_checkpoint.to_str().unwrap(),
            "--after",
            cursor,
        ],
        b"",
    );
    assert_eq!(expired.status.code(), Some(2));
    assert!(expired.stdout.is_empty());
    assert!(stderr(&expired).contains("cursor expired"));
}

#[test]
fn task_history_cursor_rejects_session_and_task_mismatches_independently() {
    let temporary = TempDir::new();
    let workspace = temporary.path().join("workspace");
    fs::create_dir(&workspace).unwrap();
    let checkpoint = temporary.path().join("original.json");
    let session_mismatch = temporary.path().join("different-session.json");
    let task_mismatch = temporary.path().join("different-task.json");

    let paused = run_with_input(
        &workspace,
        &[
            "task",
            "--no-config",
            "--goal",
            "checkpoint identity cursor",
            "--max-actions",
            "3",
            "--checkpoint-out",
            checkpoint.to_str().unwrap(),
        ],
        b"create identity.txt original\ncontinue\n",
    );
    assert!(paused.status.success(), "{}", stderr(&paused));

    let page = run(
        Some(&workspace),
        &[
            "task-history",
            checkpoint.to_str().unwrap(),
            "--format",
            "events",
        ],
    );
    assert!(page.status.success(), "{}", stderr(&page));
    let page: serde_json::Value = serde_json::from_slice(&page.stdout).unwrap();
    let cursor = page["next_cursor"].as_str().unwrap();
    let task_id = page["task_id"].as_str().unwrap();
    let checkpoint_bytes = fs::read(&checkpoint).unwrap();
    let original: serde_json::Value = serde_json::from_slice(&checkpoint_bytes).unwrap();

    let mut different_session = original.clone();
    different_session["session_id"] = serde_json::json!(uuid::Uuid::new_v4().to_string());
    fs::write(
        &session_mismatch,
        serde_json::to_vec(&different_session).unwrap(),
    )
    .unwrap();

    fn replace_task_id(value: &mut serde_json::Value, old: &str, new: &str) {
        match value {
            serde_json::Value::String(value) if value == old => *value = new.to_owned(),
            serde_json::Value::Array(values) => {
                for value in values {
                    replace_task_id(value, old, new);
                }
            }
            serde_json::Value::Object(values) => {
                for value in values.values_mut() {
                    replace_task_id(value, old, new);
                }
            }
            _ => {}
        }
    }

    let mut different_task = original;
    let different_task_id = uuid::Uuid::new_v4().to_string();
    replace_task_id(&mut different_task, task_id, &different_task_id);
    fs::write(&task_mismatch, serde_json::to_vec(&different_task).unwrap()).unwrap();

    for checkpoint in [&session_mismatch, &task_mismatch] {
        let expired = run(
            Some(&workspace),
            &[
                "task-history",
                checkpoint.to_str().unwrap(),
                "--format",
                "events",
                "--after",
                cursor,
            ],
        );
        assert_eq!(expired.status.code(), Some(2));
        assert!(expired.stdout.is_empty());
        assert!(stderr(&expired).contains("cursor expired"));
    }
}

#[test]
fn task_history_replays_saved_history_as_versioned_event_pages() {
    let dir = TempDir::new();
    let workspace = dir.path().join("workspace");
    fs::create_dir(&workspace).unwrap();
    let checkpoint = dir.path().join("private-checkpoint.json");
    let checkpoint_path = checkpoint.to_str().unwrap();
    let paused = run_with_input(
        &workspace,
        &[
            "task",
            "--no-config",
            "--goal",
            "private-goal",
            "--max-actions",
            "3",
            "--checkpoint-out",
            checkpoint_path,
        ],
        b"create private-file.txt private-content\ncontinue\n",
    );
    assert!(paused.status.success(), "{}", stderr(&paused));
    let original = fs::read(&checkpoint).unwrap();

    let read_page = |args: &[&str]| {
        let output = run_with_input_allowing_early_close(
            &workspace,
            args,
            b"create must-not-exist.txt never\n",
        );
        assert!(output.status.success(), "{}", stderr(&output));
        assert!(output.stderr.is_empty(), "{}", stderr(&output));
        let text = stdout(&output);
        assert!(!text.contains("private-goal"), "{text}");
        assert!(!text.contains("private-file.txt"), "{text}");
        assert!(!text.contains("private-content"), "{text}");
        assert!(!text.contains(workspace.to_str().unwrap()), "{text}");
        serde_json::from_str::<serde_json::Value>(text).unwrap()
    };

    let first = read_page(&[
        "task-history",
        checkpoint_path,
        "--format",
        "events",
        "--limit",
        "1",
    ]);
    assert_eq!(first["version"], 1);
    assert_eq!(first["format"], "events");
    assert_eq!(first["task_state"], "running");
    assert_eq!(first["events"].as_array().unwrap().len(), 2);
    assert_eq!(first["events"][0]["version"], 1);
    assert_eq!(first["events"][0]["sequence"], 1);
    assert_eq!(first["events"][0]["type"], "task_lifecycle_changed");
    assert_eq!(first["events"][0]["history_position"], 1);
    assert_eq!(first["events"][1]["sequence"], 2);
    assert_eq!(first["events"][1]["type"], "task_activity_recorded");
    assert_eq!(first["events"][1]["activity_position"], 1);
    assert_eq!(first["has_more"], true);

    let first_snapshot = read_page(&["task-history", checkpoint_path, "--limit", "1"]);
    let snapshot_cursor = first_snapshot["next_cursor"].as_str().unwrap();
    let cursor = first["next_cursor"].as_str().unwrap();
    assert_eq!(snapshot_cursor, cursor);
    let second_args = [
        "task-history",
        checkpoint_path,
        "--format",
        "events",
        "--limit",
        "1",
        "--after",
        cursor,
    ];
    let second = read_page(&second_args);
    assert_eq!(second, read_page(&second_args));
    assert_eq!(second["task_id"], first["task_id"]);
    assert_eq!(second["events"][0]["sequence"], 1);
    assert_eq!(second["events"][0]["history_position"], 2);
    assert_eq!(second["events"][1]["sequence"], 2);
    assert_eq!(second["events"][1]["activity_position"], 2);
    let second_snapshot = read_page(&[
        "task-history",
        checkpoint_path,
        "--limit",
        "1",
        "--after",
        cursor,
    ]);
    assert_eq!(second_snapshot["lifecycle"][0]["position"], 2);
    assert_eq!(second_snapshot["activity"][0]["position"], 2);
    assert_eq!(second_snapshot["next_cursor"], second["next_cursor"]);
    let events_after_snapshot = read_page(&[
        "task-history",
        checkpoint_path,
        "--format",
        "events",
        "--limit",
        "1",
        "--after",
        snapshot_cursor,
    ]);
    assert_eq!(events_after_snapshot, second);
    assert_eq!(fs::read(&checkpoint).unwrap(), original);
    assert!(!workspace.join("must-not-exist.txt").exists());

    let changed = dir.path().join("changed-checkpoint.json");
    fs::write(&changed, [&original[..], b" "].concat()).unwrap();
    let unchanged_prefix = read_page(&[
        "task-history",
        changed.to_str().unwrap(),
        "--format",
        "events",
        "--limit",
        "1",
        "--after",
        cursor,
    ]);
    assert_eq!(unchanged_prefix, second);
}

#[test]
fn task_history_rejects_invalid_input_and_non_regular_checkpoints() {
    let dir = TempDir::new();
    let help = run_with_input(dir.path(), &["task-history", "--help"], b"");
    assert!(help.status.success());
    assert!(stdout(&help).contains("--format snapshot|events"));

    for arguments in [
        vec!["task-history"],
        vec!["task-history", "missing.json", "--after", "not-a-cursor"],
        vec!["task-history", "missing.json", "--limit", "129"],
        vec!["task-history", "missing.json", "--format", "jsonl"],
        vec![
            "task-history",
            "missing.json",
            "--limit",
            "1",
            "--limit",
            "2",
        ],
        vec![
            "task-history",
            "missing.json",
            "--format",
            "events",
            "--format",
            "snapshot",
        ],
    ] {
        let output = run_with_input(dir.path(), &arguments, b"");
        assert_eq!(output.status.code(), Some(2), "{}", stderr(&output));
        assert!(output.stdout.is_empty());
    }
    let non_regular = run_with_input(dir.path(), &["task-history", "."], b"");
    assert_eq!(non_regular.status.code(), Some(1));
    assert!(non_regular.stdout.is_empty());
    assert!(stderr(&non_regular).contains("checkpoint must be a regular file"));
}
