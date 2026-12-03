use crate::helpers::{
    create_test_repo, create_test_repo_with_remote, create_test_repo_with_worktree_support,
    create_worktree, run_gg, run_gg_with_env, run_git,
};

use serde_json::Value;
use std::ffi::OsStr;
use std::fs;

#[test]
fn test_gg_ls_no_stack() {
    let (_temp_dir, repo_path) = create_test_repo();

    // Running ls outside a stack should show no stacks
    let (success, _stdout, stderr) = run_gg(&repo_path, &["ls"]);

    // Should succeed but show a message about no stacks
    // (It may fail because we're on main, not a stack branch)
    assert!(success || stderr.contains("Not on a stack"));
}

#[test]
fn test_gg_ls_shows_commits() {
    let (_temp_dir, repo_path) = create_test_repo();

    // Set up config
    let gg_dir = repo_path.join(".git/gg");
    fs::create_dir_all(&gg_dir).expect("Failed to create gg dir");
    fs::write(
        gg_dir.join("config.json"),
        r#"{"defaults":{"branch_username":"testuser"}}"#,
    )
    .expect("Failed to write config");

    // Create a stack
    let (success, _, stderr) = run_gg(&repo_path, &["co", "test-stack"]);
    assert!(success, "Failed to create stack: {}", stderr);

    // Add a commit
    fs::write(repo_path.join("file1.txt"), "content1").expect("Failed to write file");
    run_git(&repo_path, &["add", "."]);
    run_git(&repo_path, &["commit", "-m", "Add file1"]);

    // Add another commit
    fs::write(repo_path.join("file2.txt"), "content2").expect("Failed to write file");
    run_git(&repo_path, &["add", "."]);
    run_git(&repo_path, &["commit", "-m", "Add file2"]);

    // List the stack
    let (success, stdout, stderr) = run_gg(&repo_path, &["ls"]);
    assert!(success, "Failed to list stack: {}", stderr);

    assert!(stdout.contains("test-stack"));
    assert!(stdout.contains("2 commits"));
    assert!(stdout.contains("Add file1") || stdout.contains("file1"));
    assert!(stdout.contains("Add file2") || stdout.contains("file2"));
}

#[test]
fn test_gg_ls_warns_on_mismatched_stack_prefix() {
    let (_temp_dir, repo_path) = create_test_repo();

    let gg_dir = repo_path.join(".git/gg");
    fs::create_dir_all(&gg_dir).expect("Failed to create gg dir");
    fs::write(
        gg_dir.join("config.json"),
        r#"{"defaults":{"branch_username":"testuser"}}"#,
    )
    .expect("Failed to write config");

    let (success, _, stderr) = run_gg(&repo_path, &["co", "wrong-prefix-ls"]);
    assert!(success, "Failed to create stack: {}", stderr);
    run_git(&repo_path, &["branch", "-m", "other/wrong-prefix-ls"]);

    let (success, stdout, stderr) = run_gg(&repo_path, &["ls"]);
    assert!(success, "gg ls failed: {}", stderr);
    assert!(
        stdout.contains("Warning:"),
        "warning should appear: {stdout}"
    );
    assert!(
        stdout.contains("configured prefix 'testuser/'"),
        "configured prefix should appear: {stdout}"
    );
    assert!(
        stdout.contains("git branch -m testuser/wrong-prefix-ls"),
        "rename hint should appear: {stdout}"
    );
}

#[test]
fn test_gg_ls_json_current_stack() {
    let (_temp_dir, repo_path) = create_test_repo();

    let gg_dir = repo_path.join(".git/gg");
    fs::create_dir_all(&gg_dir).expect("Failed to create gg dir");
    fs::write(
        gg_dir.join("config.json"),
        r#"{"defaults":{"branch_username":"testuser"}}"#,
    )
    .expect("Failed to write config");

    let (success, _stdout, stderr) = run_gg(&repo_path, &["co", "json-stack"]);
    assert!(success, "Failed to create stack: {}", stderr);

    fs::write(repo_path.join("file1.txt"), "content1").expect("Failed to write file");
    run_git(&repo_path, &["add", "."]);
    run_git(
        &repo_path,
        &["commit", "-m", "Add file1\n\nGG-ID: c-abc1234"],
    );

    let (success, stdout, stderr) = run_gg(&repo_path, &["ls", "--json"]);
    assert!(success, "gg ls --json failed: {}", stderr);

    let parsed: Value = serde_json::from_str(&stdout).expect("stdout must be valid JSON");
    assert_eq!(parsed["version"], 1);
    assert!(
        parsed.get("operation_id").is_none(),
        "normal stack output must omit operation_id: {parsed:?}"
    );
    assert_eq!(parsed["stack"]["name"], "json-stack");
    let base = parsed["stack"]["base"]
        .as_str()
        .expect("stack.base must be a string");
    assert!(
        matches!(base, "main" | "master"),
        "expected stack base to be 'main' or 'master', got '{base}'"
    );
    assert_eq!(parsed["stack"]["total_commits"], 1);

    let entries = parsed["stack"]["entries"]
        .as_array()
        .expect("entries must be an array");
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0]["position"], 1);
    assert_eq!(entries[0]["title"], "Add file1");
}

#[test]
fn test_gg_ls_json_no_refresh_preserves_stack_output() {
    let (_temp_dir, repo_path) = create_test_repo();
    setup_json_stack(&repo_path, "local-json-stack");
    fs::write(repo_path.join("local.txt"), "local").expect("Failed to write file");
    run_git(&repo_path, &["add", "."]);
    run_git(&repo_path, &["commit", "-m", "Add local file"]);

    let (success, stdout, stderr) = run_gg(&repo_path, &["ls", "--json", "--no-refresh"]);
    assert!(success, "gg ls --json --no-refresh failed: {stderr}");

    let parsed: Value = serde_json::from_str(&stdout).expect("stdout must be valid JSON");
    assert_eq!(parsed["version"], 1);
    assert_eq!(parsed["stack"]["name"], "local-json-stack");
    assert_eq!(parsed["stack"]["total_commits"], 1);
}

#[test]
fn test_gg_ls_no_refresh_conflicts_with_refresh() {
    let (_temp_dir, repo_path) = create_test_repo();
    let (success, _, stderr) = run_gg(&repo_path, &["ls", "--json", "--refresh", "--no-refresh"]);

    assert!(!success);
    assert!(stderr.contains("cannot be used with"), "{stderr}");
}

#[test]
fn test_gg_ls_no_refresh_conflicts_with_remote() {
    let (_temp_dir, repo_path) = create_test_repo();
    let (success, _, stderr) = run_gg(&repo_path, &["ls", "--remote", "--no-refresh"]);

    assert!(!success);
    assert!(
        stderr.contains("cannot be used with") && stderr.contains("--no-refresh"),
        "{stderr}"
    );
}

#[test]
fn test_gg_ls_no_refresh_requires_configured_username_for_all_stacks() {
    let (_temp_dir, repo_path) = create_test_repo();
    let (success, stdout, stderr) = run_gg_with_env(
        &repo_path,
        &["ls", "--all", "--json", "--no-refresh"],
        &[("PATH", OsStr::new(""))],
    );

    assert!(!success);
    assert!(
        stdout.contains("--no-refresh requires defaults.branch_username"),
        "{stdout}"
    );
    assert!(
        stderr.is_empty(),
        "structured error should use stdout: {stderr}"
    );
}

#[test]
fn test_gg_ls_json_reports_valid_interrupted_rebase_operation_id() {
    let (_temp_dir, repo_path) = create_test_repo();
    setup_json_stack(&repo_path, "paused-json-stack");

    let operation_id = latest_operation_id(&repo_path);
    set_operation_status(&repo_path, &operation_id, "pending");
    set_operation_kind(&repo_path, &operation_id, "rebase");
    write_rebase_state(
        &repo_path,
        "refs/heads/testuser/paused-json-stack",
        "aaaa",
        "bbbb",
    );
    write_interrupted_rebase_marker(
        &repo_path,
        &operation_id,
        "refs/heads/testuser/paused-json-stack",
        "aaaa",
        "bbbb",
    );

    let (success, stdout, stderr) = run_gg(&repo_path, &["ls", "--json"]);
    assert!(success, "gg ls --json failed: {stderr}");

    let parsed: Value = serde_json::from_str(&stdout).expect("stdout must be valid JSON");
    assert_eq!(parsed["operation_id"], operation_id);
}

#[test]
fn test_gg_ls_json_reports_interrupted_rebase_operation_id_while_head_is_detached() {
    let (_temp_dir, repo_path) = create_test_repo();
    setup_json_stack(&repo_path, "detached-paused-json-stack");

    let operation_id = latest_operation_id(&repo_path);
    set_operation_status(&repo_path, &operation_id, "pending");
    set_operation_kind(&repo_path, &operation_id, "rebase");
    write_rebase_state(
        &repo_path,
        "refs/heads/testuser/detached-paused-json-stack",
        "aaaa",
        "bbbb",
    );
    write_interrupted_rebase_marker(
        &repo_path,
        &operation_id,
        "refs/heads/testuser/detached-paused-json-stack",
        "aaaa",
        "bbbb",
    );
    run_git(&repo_path, &["checkout", "--detach"]);
    let _ = fs::remove_file(repo_path.join(".git/gg/current_stack"));

    let (success, stdout, stderr) = run_gg(&repo_path, &["ls", "--json"]);
    assert!(success, "gg ls --json failed: {stderr}");

    let parsed: Value = serde_json::from_str(&stdout).expect("stdout must be valid JSON");
    assert_eq!(parsed["current_stack"], Value::Null);
    assert!(parsed["stacks"].is_array(), "expected all-stacks response");
    assert_eq!(parsed["operation_id"], operation_id);
}

#[test]
fn test_gg_ls_json_fails_closed_on_legacy_interrupted_rebase_marker_without_state() {
    let (_temp_dir, repo_path) = create_test_repo();
    setup_json_stack(&repo_path, "legacy-marker-json-stack");

    let operation_id = latest_operation_id(&repo_path);
    set_operation_status(&repo_path, &operation_id, "pending");
    // A rebase is in progress, so the marker is not merely stale.
    write_rebase_state(
        &repo_path,
        "refs/heads/testuser/legacy-marker-json-stack",
        "aaaa",
        "bbbb",
    );
    write_raw_interrupted_rebase_marker(
        &repo_path,
        serde_json::to_vec_pretty(&serde_json::json!({
            "operation_id": operation_id,
        }))
        .expect("marker must serialize"),
    );

    assert_marker_evidence_fails_closed(&repo_path);
}

#[test]
fn test_gg_ls_json_fails_closed_on_malformed_interrupted_rebase_marker() {
    let (_temp_dir, repo_path) = create_test_repo();
    setup_json_stack(&repo_path, "malformed-marker-json-stack");
    // A rebase is in progress, so the marker is not merely stale.
    write_rebase_state(
        &repo_path,
        "refs/heads/testuser/malformed-marker-json-stack",
        "aaaa",
        "bbbb",
    );
    write_raw_interrupted_rebase_marker(&repo_path, b"{not json".to_vec());

    assert_marker_evidence_fails_closed(&repo_path);
}

#[test]
fn test_gg_ls_json_fails_closed_on_interrupted_rebase_marker_with_missing_record() {
    let (_temp_dir, repo_path) = create_test_repo();
    setup_json_stack(&repo_path, "missing-record-json-stack");
    write_rebase_state(
        &repo_path,
        "refs/heads/testuser/missing-record-json-stack",
        "aaaa",
        "bbbb",
    );
    write_interrupted_rebase_marker(
        &repo_path,
        "op_1000000000000_00000000000000000000000000000000",
        "refs/heads/testuser/missing-record-json-stack",
        "aaaa",
        "bbbb",
    );

    assert_marker_evidence_fails_closed(&repo_path);
}

#[test]
fn test_gg_ls_json_fails_closed_on_interrupted_rebase_marker_for_committed_record() {
    let (_temp_dir, repo_path) = create_test_repo();
    setup_json_stack(&repo_path, "committed-record-json-stack");

    let operation_id = latest_operation_id(&repo_path);
    set_operation_kind(&repo_path, &operation_id, "rebase");
    write_rebase_state(
        &repo_path,
        "refs/heads/testuser/committed-record-json-stack",
        "aaaa",
        "bbbb",
    );
    write_interrupted_rebase_marker(
        &repo_path,
        &operation_id,
        "refs/heads/testuser/committed-record-json-stack",
        "aaaa",
        "bbbb",
    );

    assert_marker_evidence_fails_closed(&repo_path);
}

#[test]
fn test_gg_ls_json_fails_closed_on_interrupted_rebase_marker_for_unsupported_record_schema() {
    let (_temp_dir, repo_path) = create_test_repo();
    setup_json_stack(&repo_path, "future-record-json-stack");

    let operation_id = latest_operation_id(&repo_path);
    set_operation_status(&repo_path, &operation_id, "pending");
    set_operation_schema(&repo_path, &operation_id, 999);
    set_operation_kind(&repo_path, &operation_id, "rebase");
    write_rebase_state(
        &repo_path,
        "refs/heads/testuser/future-record-json-stack",
        "aaaa",
        "bbbb",
    );
    write_interrupted_rebase_marker(
        &repo_path,
        &operation_id,
        "refs/heads/testuser/future-record-json-stack",
        "aaaa",
        "bbbb",
    );

    assert_marker_evidence_fails_closed(&repo_path);
}

#[test]
fn test_gg_ls_json_fails_closed_on_stale_interrupted_rebase_state() {
    let (_temp_dir, repo_path) = create_test_repo();
    setup_json_stack(&repo_path, "stale-json-stack");

    let operation_id = latest_operation_id(&repo_path);
    set_operation_status(&repo_path, &operation_id, "pending");
    set_operation_kind(&repo_path, &operation_id, "rebase");
    write_rebase_state(
        &repo_path,
        "refs/heads/testuser/stale-json-stack",
        "aaaa",
        "current",
    );
    write_interrupted_rebase_marker(
        &repo_path,
        &operation_id,
        "refs/heads/testuser/stale-json-stack",
        "aaaa",
        "stale",
    );

    assert_marker_evidence_fails_closed(&repo_path);
}

/// A marker that outlives its rebase is stale whatever it says: `gg ls`
/// clears it, says so on stderr, and lists the stack (v0.10.10 behaviour).
#[test]
fn test_gg_ls_json_clears_marker_that_outlives_the_rebase() {
    let (_temp_dir, repo_path) = create_test_repo();
    setup_json_stack(&repo_path, "finished-rebase-json-stack");

    let operation_id = latest_operation_id(&repo_path);
    set_operation_status(&repo_path, &operation_id, "pending");
    set_operation_kind(&repo_path, &operation_id, "rebase");
    write_interrupted_rebase_marker(
        &repo_path,
        &operation_id,
        "refs/heads/testuser/finished-rebase-json-stack",
        "aaaa",
        "bbbb",
    );
    let marker = repo_path.join(".git/gg/interrupted-rebase-operation.json");

    let (success, stdout, stderr) = run_gg(&repo_path, &["ls", "--json"]);
    assert!(success, "{stdout}\n{stderr}");
    let parsed: Value = serde_json::from_str(&stdout).expect("stdout must be valid JSON");
    assert_eq!(parsed["operation_id"], Value::Null);
    assert!(
        stderr.contains("stale interrupted-rebase marker"),
        "{stderr}"
    );
    assert!(!marker.exists(), "the stale marker must be cleared");

    // A malformed marker with no rebase in progress is just as stale.
    write_raw_interrupted_rebase_marker(&repo_path, b"{not json".to_vec());
    let (success, stdout, stderr) = run_gg(&repo_path, &["ls", "--json"]);
    assert!(success, "{stdout}\n{stderr}");
    assert!(
        !marker.exists(),
        "the malformed stale marker must be cleared"
    );
}

#[test]
fn test_ls_json_clears_stale_rebase_marker_after_plain_git_abort() {
    let (_temp_dir, repo_path, _remote_path) = create_test_repo_with_remote();
    crate::continue_flow::leave_stale_rebase_marker(&repo_path, "plain-abort");
    let marker = repo_path.join(".git/gg/interrupted-rebase-operation.json");

    let (success, stdout, stderr) = run_gg(&repo_path, &["ls", "--json"]);
    assert!(success, "{stdout}\n{stderr}");
    let parsed: Value = serde_json::from_str(&stdout).expect("stdout must be valid JSON");
    assert_eq!(parsed["stack"]["name"], "plain-abort", "{parsed}");
    assert!(
        stderr.contains("stale interrupted-rebase marker"),
        "{stderr}"
    );
    assert!(!marker.exists(), "the stale marker must be cleared");

    // Human output works too, and stays quiet once the marker is gone.
    let (success, stdout, stderr) = run_gg(&repo_path, &["ls"]);
    assert!(success, "{stdout}\n{stderr}");
    assert!(
        !stderr.contains("stale interrupted-rebase marker"),
        "{stderr}"
    );
}

#[test]
fn test_gg_ls_json_fails_closed_on_interrupted_rebase_record_id_mismatch() {
    let (_temp_dir, repo_path) = create_test_repo();
    setup_json_stack(&repo_path, "id-mismatch-json-stack");

    let operation_id = latest_operation_id(&repo_path);
    set_operation_status(&repo_path, &operation_id, "pending");
    set_operation_kind(&repo_path, &operation_id, "rebase");
    // Copy the record under a different file name so the marker-named file
    // contains another operation's internal id.
    let cited = "op_1000000000000_00000000000000000000000000000000";
    let ops = repo_path.join(".git/gg/operations");
    fs::copy(
        ops.join(format!("{operation_id}.json")),
        ops.join(format!("{cited}.json")),
    )
    .expect("Failed to copy operation record");
    write_rebase_state(
        &repo_path,
        "refs/heads/testuser/id-mismatch-json-stack",
        "aaaa",
        "bbbb",
    );
    write_interrupted_rebase_marker(
        &repo_path,
        cited,
        "refs/heads/testuser/id-mismatch-json-stack",
        "aaaa",
        "bbbb",
    );

    assert_marker_evidence_fails_closed(&repo_path);
}

#[test]
fn test_gg_ls_json_fails_closed_on_interrupted_rebase_marker_for_wrong_kind() {
    let (_temp_dir, repo_path) = create_test_repo();
    setup_json_stack(&repo_path, "wrong-kind-json-stack");

    // The latest record is a Checkout, which never pauses on a rebase.
    let operation_id = latest_operation_id(&repo_path);
    set_operation_status(&repo_path, &operation_id, "pending");
    write_rebase_state(
        &repo_path,
        "refs/heads/testuser/wrong-kind-json-stack",
        "aaaa",
        "bbbb",
    );
    write_interrupted_rebase_marker(
        &repo_path,
        &operation_id,
        "refs/heads/testuser/wrong-kind-json-stack",
        "aaaa",
        "bbbb",
    );

    assert_marker_evidence_fails_closed(&repo_path);
}

#[test]
fn test_gg_continue_fails_closed_on_malformed_interrupted_rebase_marker() {
    let (_temp_dir, repo_path) = create_test_repo();
    setup_json_stack(&repo_path, "continue-malformed-stack");
    write_rebase_state(
        &repo_path,
        "refs/heads/testuser/continue-malformed-stack",
        "aaaa",
        "bbbb",
    );
    write_raw_interrupted_rebase_marker(&repo_path, b"{not json".to_vec());
    let marker = repo_path.join(".git/gg/interrupted-rebase-operation.json");

    let (success, _stdout, stderr) = run_gg(&repo_path, &["continue"]);

    assert!(!success, "gg continue must fail closed");
    assert!(
        stderr.contains("Interrupted-rebase recovery evidence is inconsistent"),
        "unexpected stderr: {stderr}"
    );
    assert_eq!(fs::read(&marker).unwrap(), b"{not json");
    assert!(
        repo_path.join(".git/rebase-merge").exists(),
        "gg continue must not continue the rebase"
    );
}

fn setup_json_stack(repo_path: &std::path::Path, stack_name: &str) {
    let gg_dir = repo_path.join(".git/gg");
    fs::create_dir_all(&gg_dir).expect("Failed to create gg dir");
    fs::write(
        gg_dir.join("config.json"),
        r#"{"defaults":{"branch_username":"testuser"}}"#,
    )
    .expect("Failed to write config");

    let (success, _stdout, stderr) = run_gg(repo_path, &["co", stack_name]);
    assert!(success, "Failed to create stack: {stderr}");
}

fn latest_operation_id(repo_path: &std::path::Path) -> String {
    fs::read_dir(repo_path.join(".git/gg/operations"))
        .expect("checkout must create an operation record")
        .filter_map(|entry| entry.ok())
        .filter_map(|entry| fs::read(entry.path()).ok())
        .filter_map(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .filter_map(|record| record["id"].as_str().map(ToOwned::to_owned))
        .max()
        .expect("checkout operation id must exist")
}

fn set_operation_status(repo_path: &std::path::Path, operation_id: &str, status: &str) {
    let path = repo_path
        .join(".git/gg/operations")
        .join(format!("{operation_id}.json"));
    let mut record: Value =
        serde_json::from_slice(&fs::read(&path).expect("operation record must be readable"))
            .expect("operation record must be valid JSON");
    record["status"] = Value::String(status.to_string());
    fs::write(
        path,
        serde_json::to_vec_pretty(&record).expect("operation record must serialize"),
    )
    .expect("Failed to update operation status");
}

fn set_operation_kind(repo_path: &std::path::Path, operation_id: &str, kind: &str) {
    let path = repo_path
        .join(".git/gg/operations")
        .join(format!("{operation_id}.json"));
    let mut record: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    record["kind"] = Value::String(kind.to_string());
    fs::write(path, serde_json::to_vec_pretty(&record).unwrap()).unwrap();
}

fn set_operation_schema(repo_path: &std::path::Path, operation_id: &str, schema_version: u32) {
    let path = repo_path
        .join(".git/gg/operations")
        .join(format!("{operation_id}.json"));
    let mut record: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    record["schema_version"] = Value::from(schema_version);
    fs::write(path, serde_json::to_vec_pretty(&record).unwrap()).unwrap();
}

fn write_rebase_state(repo_path: &std::path::Path, head_name: &str, orig_head: &str, onto: &str) {
    let rebase_dir = repo_path.join(".git/rebase-merge");
    fs::create_dir_all(&rebase_dir).expect("Failed to create rebase state");
    fs::write(rebase_dir.join("head-name"), head_name).expect("Failed to write head-name");
    fs::write(rebase_dir.join("orig-head"), orig_head).expect("Failed to write orig-head");
    fs::write(rebase_dir.join("onto"), onto).expect("Failed to write onto");
}

fn write_interrupted_rebase_marker(
    repo_path: &std::path::Path,
    operation_id: &str,
    head_name: &str,
    orig_head: &str,
    onto: &str,
) {
    let marker = serde_json::json!({
        "operation_id": operation_id,
        "rebase_state": {
            "head_name": head_name,
            "orig_head": orig_head,
            "onto": onto,
        }
    });
    write_raw_interrupted_rebase_marker(
        repo_path,
        serde_json::to_vec_pretty(&marker).expect("marker must serialize"),
    );
}

fn write_raw_interrupted_rebase_marker(repo_path: &std::path::Path, bytes: Vec<u8>) {
    fs::write(
        repo_path.join(".git/gg/interrupted-rebase-operation.json"),
        bytes,
    )
    .expect("Failed to write interrupted rebase marker");
}

fn assert_marker_evidence_fails_closed(repo_path: &std::path::Path) {
    let marker = repo_path.join(".git/gg/interrupted-rebase-operation.json");
    let before = fs::read(&marker).expect("marker must exist before validation");

    let (success, stdout, stderr) = run_gg(repo_path, &["ls", "--json"]);
    assert!(
        !success,
        "conflicting marker evidence must fail closed: {stdout}"
    );
    assert!(
        stderr.contains("Interrupted-rebase recovery evidence is inconsistent")
            || stdout.contains("Interrupted-rebase recovery evidence is inconsistent"),
        "unexpected output: stdout={stdout} stderr={stderr}"
    );
    assert_eq!(
        fs::read(&marker).expect("marker must be preserved"),
        before,
        "validation must preserve the marker byte-for-byte"
    );
}

#[test]
fn test_gg_ls_all_json() {
    let (_temp_dir, repo_path) = create_test_repo();

    let gg_dir = repo_path.join(".git/gg");
    fs::create_dir_all(&gg_dir).expect("Failed to create gg dir");
    fs::write(
        gg_dir.join("config.json"),
        r#"{"defaults":{"branch_username":"testuser"}}"#,
    )
    .expect("Failed to write config");

    let (success, _stdout, stderr) = run_gg(&repo_path, &["co", "json-a"]);
    assert!(success, "Failed to create stack: {}", stderr);

    fs::write(repo_path.join("a.txt"), "a").expect("Failed to write file");
    run_git(&repo_path, &["add", "."]);
    run_git(&repo_path, &["commit", "-m", "Add A"]);

    run_git(&repo_path, &["checkout", "main"]);

    let (success, _stdout, stderr) = run_gg(&repo_path, &["co", "json-b"]);
    assert!(success, "Failed to create second stack: {}", stderr);

    fs::write(repo_path.join("b.txt"), "b").expect("Failed to write file");
    run_git(&repo_path, &["add", "."]);
    run_git(&repo_path, &["commit", "-m", "Add B"]);

    let (success, stdout, stderr) = run_gg(&repo_path, &["ls", "--all", "--json"]);
    assert!(success, "gg ls -a --json failed: {}", stderr);

    let parsed: Value = serde_json::from_str(&stdout).expect("stdout must be valid JSON");
    assert_eq!(parsed["version"], 1);
    assert_eq!(parsed["current_stack"], "json-b");

    let stacks = parsed["stacks"]
        .as_array()
        .expect("stacks must be an array");
    assert!(
        stacks.iter().any(|s| s["name"] == "json-a"),
        "json-a stack should be present"
    );
    assert!(
        stacks.iter().any(|s| s["name"] == "json-b"),
        "json-b stack should be present"
    );
}

#[test]
fn test_gg_ls_shows_behind_indicator_when_base_is_behind_origin() {
    let (_temp_dir, repo_path, _remote_path) = create_test_repo_with_remote();

    let gg_dir = repo_path.join(".git/gg");
    fs::create_dir_all(&gg_dir).expect("Failed to create gg dir");
    fs::write(
        gg_dir.join("config.json"),
        r#"{"defaults":{"branch_username":"testuser"}}"#,
    )
    .expect("Failed to write config");

    // Create stack so `gg ls` has something to show.
    let (success, _stdout, stderr) = run_gg(&repo_path, &["co", "behind-test"]);
    assert!(success, "Failed to create stack: {}", stderr);

    fs::write(repo_path.join("feature.txt"), "feature").expect("Failed to write file");
    run_git(&repo_path, &["add", "."]);
    run_git(&repo_path, &["commit", "-m", "Feature commit"]);

    // Move main ahead on origin, then make local main behind.
    run_git(&repo_path, &["checkout", "main"]);
    let (_, old_main_sha) = run_git(&repo_path, &["rev-parse", "HEAD"]);
    let old_main_sha = old_main_sha.trim().to_string();

    fs::write(repo_path.join("main.txt"), "remote ahead").expect("Failed to write file");
    run_git(&repo_path, &["add", "."]);
    run_git(&repo_path, &["commit", "-m", "Main moved"]);
    run_git(&repo_path, &["push", "origin", "main"]);
    run_git(&repo_path, &["reset", "--hard", &old_main_sha]);

    // Back to stack and list all stacks.
    run_git(&repo_path, &["checkout", "testuser/behind-test"]);
    let (success, stdout, stderr) = run_gg(&repo_path, &["ls", "--all"]);
    assert!(success, "ls --all failed: {}", stderr);
    assert!(
        stdout.contains("↓1"),
        "Expected behind indicator in output: {}",
        stdout
    );
}

#[test]
fn test_gg_ls_remote_no_stacks() {
    let (_temp_dir, repo_path, _remote_path) = create_test_repo_with_remote();

    // Set up config
    let gg_dir = repo_path.join(".git/gg");
    fs::create_dir_all(&gg_dir).expect("Failed to create gg dir");
    fs::write(
        gg_dir.join("config.json"),
        r#"{"defaults":{"branch_username":"testuser"}}"#,
    )
    .expect("Failed to write config");

    // List remote stacks - should show no stacks
    let (success, stdout, _stderr) = run_gg(&repo_path, &["ls", "--remote"]);
    assert!(success, "ls --remote should succeed");
    assert!(
        stdout.contains("No remote stacks") || stdout.contains("Remote stacks"),
        "Should show remote stacks message: {}",
        stdout
    );
}

#[test]
fn test_gg_ls_remote_with_stacks() {
    let (_temp_dir, repo_path, _remote_path) = create_test_repo_with_remote();

    // Set up config with empty stacks (simulating fresh clone)
    let gg_dir = repo_path.join(".git/gg");
    fs::create_dir_all(&gg_dir).expect("Failed to create gg dir");
    fs::write(
        gg_dir.join("config.json"),
        r#"{"defaults":{"branch_username":"testuser"}}"#,
    )
    .expect("Failed to write config");

    // Create a stack and push it
    run_gg(&repo_path, &["co", "test-remote-stack"]);

    fs::write(repo_path.join("test.txt"), "test").expect("Failed to write file");
    run_git(&repo_path, &["add", "."]);
    run_git(&repo_path, &["commit", "-m", "Test commit"]);

    // Push the branch to remote
    run_git(
        &repo_path,
        &["push", "-u", "origin", "testuser/test-remote-stack"],
    );

    // Switch back to main and delete local stack branch
    run_git(&repo_path, &["checkout", "main"]);
    run_git(&repo_path, &["branch", "-D", "testuser/test-remote-stack"]);

    // Reset config to remove the stack entry (simulating a fresh clone scenario)
    fs::write(
        gg_dir.join("config.json"),
        r#"{"defaults":{"branch_username":"testuser"}}"#,
    )
    .expect("Failed to reset config");

    // List remote stacks - should show the stack
    let (success, stdout, _stderr) = run_gg(&repo_path, &["ls", "--remote"]);
    assert!(success, "ls --remote should succeed");
    assert!(
        stdout.contains("test-remote-stack"),
        "Should list the remote stack: {}",
        stdout
    );
}

#[test]
fn test_gg_ls_remote_json() {
    let (_temp_dir, repo_path, _remote_path) = create_test_repo_with_remote();

    let gg_dir = repo_path.join(".git/gg");
    fs::create_dir_all(&gg_dir).expect("Failed to create gg dir");
    fs::write(
        gg_dir.join("config.json"),
        r#"{"defaults":{"branch_username":"testuser"}}"#,
    )
    .expect("Failed to write config");

    run_gg(&repo_path, &["co", "test-remote-json"]);

    fs::write(repo_path.join("test-json.txt"), "test json").expect("Failed to write file");
    run_git(&repo_path, &["add", "."]);
    run_git(&repo_path, &["commit", "-m", "Test remote json commit"]);

    run_git(
        &repo_path,
        &["push", "-u", "origin", "testuser/test-remote-json"],
    );

    run_git(&repo_path, &["checkout", "main"]);
    run_git(&repo_path, &["branch", "-D", "testuser/test-remote-json"]);

    fs::write(
        gg_dir.join("config.json"),
        r#"{"defaults":{"branch_username":"testuser"}}"#,
    )
    .expect("Failed to reset config");

    let (success, stdout, stderr) = run_gg(&repo_path, &["ls", "--remote", "--json"]);
    assert!(success, "gg ls --remote --json failed: {}", stderr);

    let parsed: Value = serde_json::from_str(&stdout).expect("stdout must be valid JSON");
    assert_eq!(parsed["version"], 1);

    let stacks = parsed["stacks"]
        .as_array()
        .expect("stacks must be an array");
    assert!(!stacks.is_empty(), "expected at least one remote stack");

    let stack = stacks
        .iter()
        .find(|s| s["name"] == "test-remote-json")
        .expect("test-remote-json stack should be present");

    assert!(stack["name"].is_string(), "name must be a string");
    assert!(
        stack["commit_count"].as_u64().is_some(),
        "commit_count must be a number"
    );
    assert!(
        stack["pr_numbers"].is_array(),
        "pr_numbers must be an array"
    );
}

#[test]
fn test_gg_ls_reads_shared_repo_config_from_worktree() {
    let (_parent_dir, repo_path) = create_test_repo_with_worktree_support();

    let fake_home = repo_path.parent().unwrap().join("fake-home");
    fs::create_dir_all(&fake_home).expect("Failed to create fake home");

    let gg_dir = repo_path.join(".git/gg");
    fs::create_dir_all(&gg_dir).expect("Failed to create gg dir");
    fs::write(
        gg_dir.join("config.json"),
        r#"{"defaults":{"branch_username":"testuser"}}"#,
    )
    .expect("Failed to write config");

    let home = fake_home.as_os_str();
    let (success, _, stderr) = run_gg_with_env(
        &repo_path,
        &["co", "shared-config-stack"],
        &[("HOME", home)],
    );
    assert!(success, "Failed to create stack: {}", stderr);

    let worktree_path = create_worktree(&repo_path, "wt-shared-config-stack");

    let (success, stdout, stderr) =
        run_gg_with_env(&worktree_path, &["ls", "-a"], &[("HOME", home)]);

    assert!(
        success,
        "gg ls -a from worktree should succeed. stdout: {}, stderr: {}",
        stdout, stderr
    );
    assert!(
        stdout.contains("shared-config-stack"),
        "gg ls -a from worktree should use shared repo config and list the stack. stdout: {}",
        stdout
    );

    let worktree_git_dir = repo_path.join(".git/worktrees/wt-shared-config-stack/gg/config.json");
    assert!(
        !worktree_git_dir.exists(),
        "Worktree should NOT have its own config - should use shared config"
    );
}

#[test]
fn test_gg_ls_marks_stacks_with_worktree_indicator() {
    let (_temp_dir, repo_path) = create_test_repo();

    let gg_dir = repo_path.join(".git/gg");
    fs::create_dir_all(&gg_dir).expect("Failed to create gg dir");
    fs::write(
        gg_dir.join("config.json"),
        r#"{"defaults":{"branch_username":"testuser"}}"#,
    )
    .expect("Failed to write config");

    let (success, _stdout, stderr) = run_gg(&repo_path, &["co", "wt-list", "--worktree"]);
    assert!(success, "checkout --worktree should succeed: {}", stderr);

    let (success, stdout, stderr) = run_gg(&repo_path, &["ls", "--all"]);
    assert!(success, "ls should succeed: {}", stderr);
    assert!(stdout.contains("wt-list"), "ls should show stack name");
    assert!(stdout.contains("[wt]"), "ls should show worktree indicator");
}

#[test]
fn test_ls_reports_unintegrated_midstack_commit() {
    use std::fs;

    let (_temp_dir, repo_path) = create_test_repo();
    let gg_dir = repo_path.join(".git/gg");
    fs::create_dir_all(&gg_dir).unwrap();
    fs::write(
        gg_dir.join("config.json"),
        r#"{"defaults":{"branch_username":"testuser"}}"#,
    )
    .unwrap();

    run_gg(&repo_path, &["co", "testing"]);
    run_git(&repo_path, &["commit", "--allow-empty", "-m", "one"]);
    run_git(&repo_path, &["commit", "--allow-empty", "-m", "two"]);
    let (ok, out, err) = run_gg(&repo_path, &["mv", "1"]);
    assert!(ok, "mv failed: {out}{err}");
    run_git(&repo_path, &["commit", "--allow-empty", "-m", "inserted"]);

    let (ok, out, err) = run_gg(&repo_path, &["ls"]);
    assert!(ok, "ls failed: {out}{err}");
    assert!(out.contains("Un-integrated commit"), "ls output: {out}");
    assert!(out.contains("inserted"), "ls output: {out}");
    assert!(out.contains("gg restack"), "ls output: {out}");

    let (_ok, log) = run_git(&repo_path, &["log", "--oneline", "testuser/testing"]);
    assert!(log.contains("two"), "branch log: {log}");
    assert!(!log.contains("inserted"), "branch must be untouched: {log}");
}

#[test]
fn test_ls_json_includes_unintegrated_commits() {
    use std::fs;

    let (_temp_dir, repo_path) = create_test_repo();
    let gg_dir = repo_path.join(".git/gg");
    fs::create_dir_all(&gg_dir).unwrap();
    fs::write(
        gg_dir.join("config.json"),
        r#"{"defaults":{"branch_username":"testuser"}}"#,
    )
    .unwrap();

    run_gg(&repo_path, &["co", "testing"]);
    run_git(&repo_path, &["commit", "--allow-empty", "-m", "one"]);
    run_git(&repo_path, &["commit", "--allow-empty", "-m", "two"]);
    run_gg(&repo_path, &["mv", "1"]);
    run_git(&repo_path, &["commit", "--allow-empty", "-m", "inserted"]);

    let (ok, out, err) = run_gg(&repo_path, &["ls", "--json"]);
    assert!(ok, "ls --json failed: {out}{err}");
    let v: serde_json::Value = serde_json::from_str(&out).expect("valid json");
    let arr = v["stack"]["unintegrated_commits"]
        .as_array()
        .expect("unintegrated_commits array present");
    assert_eq!(arr.len(), 1, "json: {out}");
    assert_eq!(arr[0]["subject"], "inserted", "json: {out}");
    assert_eq!(arr[0]["sits_on_position"], 1, "json: {out}");

    // With an orphan present, HEAD is on the orphan — no listed entry is current
    // (parity with the human-readable view).
    let entries = v["stack"]["entries"].as_array().expect("entries array");
    assert!(
        entries.iter().all(|e| e["is_current"] == false),
        "no entry should be current while an orphan exists: {out}"
    );
}

/// The fail-closed error names `gg reconcile`; following it drops the
/// inconsistent marker and keeps the rebase in progress.
#[cfg(unix)]
#[test]
fn test_reconcile_discards_inconsistent_rebase_marker_named_by_ls_error() {
    use crate::reconcile::{run_gg_with_fake_gh, ReconcileFakeGh};

    let (_temp_dir, repo_path) = create_test_repo();
    setup_json_stack(&repo_path, "inconsistent-marker-stack");
    crate::reconcile::write_marker_config(&repo_path);
    write_rebase_state(
        &repo_path,
        "refs/heads/testuser/inconsistent-marker-stack",
        "aaaa",
        "bbbb",
    );
    write_raw_interrupted_rebase_marker(&repo_path, b"{not json".to_vec());
    let marker = repo_path.join(".git/gg/interrupted-rebase-operation.json");

    let (success, stdout, _stderr) = run_gg(&repo_path, &["ls", "--json"]);
    assert!(!success, "{stdout}");
    assert!(
        stdout.contains("gg reconcile --discard-pending"),
        "{stdout}"
    );

    let fake = ReconcileFakeGh::new();
    let (success, stdout, stderr) =
        run_gg_with_fake_gh(&repo_path, &fake, &["reconcile", "--dry-run", "--json"]);
    assert!(success, "{stdout}\n{stderr}");
    let json: Value = serde_json::from_str(&stdout).expect("one JSON document");
    assert_eq!(json["markers"][0]["kind"], "interrupted_rebase", "{json}");
    assert_eq!(json["markers"][0]["resolution"], "undetermined", "{json}");
    assert!(marker.exists(), "a dry run keeps the marker");

    let (success, stdout, stderr) = run_gg_with_fake_gh(
        &repo_path,
        &fake,
        &["reconcile", "--discard-pending", "--yes"],
    );
    assert!(success, "{stdout}\n{stderr}");
    assert!(stdout.contains("interrupted-rebase marker"), "{stdout}");
    assert!(
        !marker.exists(),
        "the inconsistent marker must be discarded"
    );
    assert!(
        repo_path.join(".git/rebase-merge").exists(),
        "the rebase itself is kept"
    );
}
