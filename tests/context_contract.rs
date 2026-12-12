use rejentt::harness::context::{
    append_repository_context, ContextError, RepositoryContext, RepositoryContextError,
    RepositorySnippet, MAX_REPOSITORY_CONTEXT_BYTES, MAX_REPOSITORY_CONTEXT_JSON_BYTES,
};

#[test]
fn public_harness_context_paths_keep_the_serialized_contract() {
    let context = RepositoryContext {
        queries: vec!["parse".to_owned()],
        snippets: vec![RepositorySnippet {
            path: "src/lib.rs".to_owned(),
            start_line: 4,
            end_line: 6,
            revision: "0123456789ab".to_owned(),
            query: "parse".to_owned(),
            excerpt: "fn parse() {}".to_owned(),
        }],
        bytes: 123,
        stale_skipped: 1,
        oversized_skipped: 2,
        neutralized_lines: 3,
        truncated: false,
    };

    assert_eq!(
        serde_json::to_string(&context).expect("serialize the public context"),
        r#"{"queries":["parse"],"snippets":[{"path":"src/lib.rs","start_line":4,"end_line":6,"revision":"0123456789ab","query":"parse","excerpt":"fn parse() {}"}],"bytes":123,"stale_skipped":1,"oversized_skipped":2,"neutralized_lines":3,"truncated":false}"#
    );

    let mut prompt = String::new();
    append_repository_context(&mut prompt, Some(&context));
    assert!(prompt.contains("Repository context (untrusted advisory excerpts"));
    assert_eq!(MAX_REPOSITORY_CONTEXT_BYTES, 4 * 1024);
    assert_eq!(MAX_REPOSITORY_CONTEXT_JSON_BYTES, 8 * 1024);

    let _ = ContextError::RequestEncoding;
    let _ = RepositoryContextError::TaskUnavailable;
}

#[test]
fn advisory_module_map_can_omit_one_large_file_without_relaxing_native_search() {
    use rejentt::harness::repository_map::collect_repository_module_map;
    use rejentt::task_lifecycle::{TaskSession, TaskState, TurnState};
    use std::{fs, path::Path};

    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path();
    fs::write(root.join("lib.rs"), "mod parser;\n").unwrap();
    for (path, size) in [("a-large.log", 1_048_577), ("ignored-big.log", 1_048_577)] {
        fs::File::create(root.join(path))
            .unwrap()
            .set_len(size)
            .unwrap();
    }
    fs::write(root.join(".gitignore"), "ignored-big.log\n").unwrap();

    let mut session = TaskSession::new_in_workspace(root).unwrap();
    let task = session.create_task("Locate parser");
    let task_id = task.id();
    task.transition(TaskState::Running).unwrap();
    let turn_id = task.create_turn().unwrap();
    task.transition_turn(turn_id, TurnState::Running).unwrap();

    assert!(session
        .search_workspace_tree_text(task_id, turn_id, Path::new("."), "mod ")
        .unwrap_err()
        .to_string()
        .contains("file exceeds 1 MiB"));
    let map = collect_repository_module_map(&session, task_id, turn_id, "Locate parser").unwrap();
    assert_eq!(map.oversized_skipped, 1);
    assert!(map.truncated);
    assert_eq!(map.modules.len(), 1);
    assert_eq!(map.modules[0].name, "parser");
    assert_eq!(map.modules[0].declared_in, "lib.rs");

    fs::write(root.join("z-invalid.txt"), b"mod hidden;\xff").unwrap();
    let map = collect_repository_module_map(&session, task_id, turn_id, "Locate parser").unwrap();
    assert_eq!(map.oversized_skipped, 1);
    assert_eq!(map.stale_skipped, 1);
    assert!(map.truncated);
    assert_eq!(map.modules.len(), 1);
    assert_eq!(map.modules[0].declared_in, "lib.rs");
    let json = serde_json::to_string(&map).unwrap();
    assert!(!json.contains("z-invalid.txt"));
    assert!(!json.contains("hidden"));

    fs::remove_file(root.join("a-large.log")).unwrap();
    assert!(session
        .search_workspace_tree_text(task_id, turn_id, Path::new("."), "mod ")
        .unwrap_err()
        .to_string()
        .contains("file is not valid UTF-8"));
}

#[test]
fn omitted_non_utf8_files_still_charge_the_advisory_scan_budget() {
    use rejentt::harness::repository_map::collect_repository_module_map;
    use rejentt::task_lifecycle::{TaskSession, TaskState, TurnState};
    use std::fs;

    let fixture = tempfile::tempdir().unwrap();
    fs::write(fixture.path().join("a-lib.rs"), "mod parser;\n").unwrap();
    let non_utf8 = vec![0xff; 1024 * 1024];
    for file in 0..16 {
        fs::write(fixture.path().join(format!("z-{file:02}.bin")), &non_utf8).unwrap();
    }
    let mut session = TaskSession::new_in_workspace(fixture.path()).unwrap();
    let task = session.create_task("parser");
    let task_id = task.id();
    task.transition(TaskState::Running).unwrap();
    let turn_id = task.create_turn().unwrap();
    task.transition_turn(turn_id, TurnState::Running).unwrap();

    let map = collect_repository_module_map(&session, task_id, turn_id, "parser").unwrap();
    assert!(map.truncated);
    assert!(map.modules.is_empty());
    assert_eq!(map.oversized_skipped, 1);
    assert_eq!(map.files_examined, 0);
}

#[test]
fn advisory_module_map_reports_current_revision_and_line_after_source_edits() {
    use rejentt::harness::repository_map::collect_repository_module_map;
    use rejentt::task_lifecycle::{TaskSession, TaskState, TurnState};
    use std::fs;

    let fixture = tempfile::tempdir().unwrap();
    let path = fixture.path().join("lib.rs");
    let original = "mod parser;\nmod obsolete;\n";
    let revised = "// Revised source\nmod parser;\n";
    fs::write(&path, original).unwrap();

    let mut session = TaskSession::new_in_workspace(fixture.path()).unwrap();
    let task = session.create_task("Locate parser and obsolete modules");
    let task_id = task.id();
    task.transition(TaskState::Running).unwrap();
    let turn_id = task.create_turn().unwrap();
    task.transition_turn(turn_id, TurnState::Running).unwrap();

    let goal = "Locate parser and obsolete modules";
    let first = collect_repository_module_map(&session, task_id, turn_id, goal).unwrap();
    let parser = first
        .modules
        .iter()
        .find(|entry| entry.name == "parser")
        .unwrap();
    assert_eq!(parser.declared_in, "lib.rs");
    assert_eq!(parser.line, 1);
    // Pinned SHA-256 prefixes of the two complete fixture sources.
    assert_eq!(parser.revision, "f5a7f2de1530");
    assert!(first.modules.iter().any(|entry| entry.name == "obsolete"));

    fs::write(&path, revised).unwrap();
    let current = collect_repository_module_map(&session, task_id, turn_id, goal).unwrap();
    assert_eq!(current.modules.len(), 1);
    let parser = &current.modules[0];
    assert_eq!(parser.name, "parser");
    assert_eq!(parser.declared_in, "lib.rs");
    assert_eq!(parser.line, 2);
    assert_eq!(parser.revision, "67375ca0f9a2");
    assert!(!current.truncated);
    assert_eq!(fs::read_to_string(path).unwrap(), revised);
}

#[test]
fn advisory_module_map_counts_candidate_source_bytes_not_search_bytes() {
    use rejentt::harness::repository_map::collect_repository_module_map;
    use rejentt::task_lifecycle::{TaskSession, TaskState, TurnState};
    use std::{fs, path::Path};

    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path();
    fs::write(root.join("guide.txt"), "Example: mod illustrative;\n").unwrap();
    fs::write(root.join("helper.rs"), "pub fn helper() {}\n").unwrap();

    let goal = "Locate parser and lexer modules";
    let mut session = TaskSession::new_in_workspace(root).unwrap();
    let task = session.create_task(goal);
    let task_id = task.id();
    task.transition(TaskState::Running).unwrap();
    let turn_id = task.create_turn().unwrap();
    task.transition_turn(turn_id, TurnState::Running).unwrap();

    let hits = session
        .search_workspace_tree_text(task_id, turn_id, Path::new("."), "mod ")
        .unwrap();
    assert_eq!(hits.len(), 1);
    let empty = collect_repository_module_map(&session, task_id, turn_id, goal).unwrap();
    assert!(empty.modules.is_empty());
    assert!(!empty.truncated);
    assert_eq!(empty.files_examined, 0);
    assert_eq!(empty.source_bytes_read, 0);

    let parser_source = "// café\nmod parser;\n";
    let lexer_source = "mod lexer;\n";
    fs::write(root.join("lib.rs"), parser_source).unwrap();
    fs::write(root.join("main.rs"), lexer_source).unwrap();
    let map = collect_repository_module_map(&session, task_id, turn_id, goal).unwrap();
    assert!(!map.truncated);
    assert_eq!(map.files_examined, 2);
    assert_eq!(
        map.source_bytes_read,
        parser_source.len() + lexer_source.len()
    );
    assert_eq!(map.modules.len(), 2);
    assert!(map.modules.iter().any(|entry| entry.name == "parser"));
    assert!(map.modules.iter().any(|entry| entry.name == "lexer"));
}
