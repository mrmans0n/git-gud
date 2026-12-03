use crate::helpers::{create_test_repo, create_test_repo_with_remote, run_gg, run_git};

use serde_json::Value;
use std::fs;

fn write_test_config(repo_path: &std::path::Path) {
    let gg_dir = repo_path.join(".git/gg");
    fs::create_dir_all(&gg_dir).expect("Failed to create gg dir");
    fs::write(
        gg_dir.join("config.json"),
        r#"{"defaults":{"branch_username":"testuser"}}"#,
    )
    .expect("Failed to write config");
}

fn head_sha(repo_path: &std::path::Path) -> String {
    let (success, stdout) = run_git(repo_path, &["rev-parse", "HEAD"]);
    assert!(success, "git rev-parse HEAD failed");
    stdout.trim().to_string()
}

fn assert_next_undo_targets(repo_path: &std::path::Path, expected_kind: &str, expected_head: &str) {
    let (success, stdout, stderr) = run_gg(repo_path, &["undo", "--json"]);
    assert!(success, "undo failed: stdout={stdout} stderr={stderr}");

    let parsed: Value = serde_json::from_str(&stdout).expect("stdout must be valid JSON");
    assert_eq!(parsed["status"], "succeeded");
    assert_eq!(
        parsed["undone"]["kind"], expected_kind,
        "gg continue should finalize the interrupted {expected_kind} operation"
    );
    assert_eq!(
        head_sha(repo_path),
        expected_head,
        "undo should restore pre-{expected_kind} HEAD"
    );
}

#[test]
fn test_gg_continue_fails_with_unstaged_changes() {
    let (_temp_dir, repo_path) = create_test_repo();

    // Set up config
    write_test_config(&repo_path);

    // Create a stack
    run_gg(&repo_path, &["co", "continue-unstaged-test"]);

    fs::write(repo_path.join("test.txt"), "test").expect("Failed to write file");
    run_git(&repo_path, &["add", "."]);
    run_git(&repo_path, &["commit", "-m", "Test commit"]);

    // Simulate rebase in progress
    let rebase_dir = repo_path.join(".git/rebase-merge");
    fs::create_dir_all(&rebase_dir).expect("Failed to create rebase-merge dir");
    fs::write(
        rebase_dir.join("head-name"),
        "refs/heads/testuser/continue-unstaged-test",
    )
    .expect("Failed to write head-name");

    // Create unstaged changes
    fs::write(repo_path.join("test.txt"), "modified but not staged").expect("Failed to write file");

    // Try gg continue - should fail
    let (success, stdout, stderr) = run_gg(&repo_path, &["continue"]);

    assert!(!success, "gg continue should fail with unstaged changes");
    let combined = format!("{}{}", stdout, stderr);
    assert!(
        combined.contains("unstaged changes") || combined.contains("unstaged"),
        "Error should mention unstaged changes: {}",
        combined
    );
    assert!(
        combined.contains("git add") || combined.contains("stage"),
        "Error should mention git add: {}",
        combined
    );

    // Clean up
    fs::remove_dir_all(&rebase_dir).ok();
}

#[test]
fn test_gg_continue_fails_with_unresolved_conflicts() {
    let (_temp_dir, repo_path) = create_test_repo();

    // Set up config
    write_test_config(&repo_path);

    // Create a stack
    run_gg(&repo_path, &["co", "continue-conflict-test"]);

    fs::write(repo_path.join("conflict.txt"), "original").expect("Failed to write file");
    run_git(&repo_path, &["add", "."]);
    run_git(&repo_path, &["commit", "-m", "Initial"]);

    // Simulate rebase in progress with conflicts
    let rebase_dir = repo_path.join(".git/rebase-merge");
    fs::create_dir_all(&rebase_dir).expect("Failed to create rebase-merge dir");
    fs::write(
        rebase_dir.join("head-name"),
        "refs/heads/testuser/continue-conflict-test",
    )
    .expect("Failed to write head-name");

    // Create a conflicted file (git marks conflicts in the index)
    // We'll simulate this by creating the conflict.txt with conflict markers
    fs::write(
        repo_path.join("conflict.txt"),
        "<<<<<<< HEAD\nours\n=======\ntheirs\n>>>>>>> commit\n",
    )
    .expect("Failed to write conflict file");

    // Mark file as conflicted by NOT staging it (unstaged modification)
    // In a real conflict, git status would show "both modified" or similar
    // For this test, we simulate by having the file modified but not staged

    // Try gg continue - should fail
    let (success, stdout, stderr) = run_gg(&repo_path, &["continue"]);

    assert!(
        !success,
        "gg continue should fail with conflicts or unstaged changes"
    );
    let combined = format!("{}{}", stdout, stderr);
    // The error could mention either conflicts or unstaged changes
    assert!(
        combined.contains("conflict")
            || combined.contains("unstaged")
            || combined.contains("Resolve"),
        "Error should mention conflicts or need to resolve: {}",
        combined
    );

    // Clean up
    fs::remove_dir_all(&rebase_dir).ok();
}

#[test]
fn test_conflict_detection_from_stderr() {
    let (_temp_dir, repo_path, _remote_path) = create_test_repo_with_remote();

    // Set up config
    write_test_config(&repo_path);

    // Create a stack with a commit
    run_gg(&repo_path, &["co", "stderr-conflict-test"]);

    fs::write(repo_path.join("data.txt"), "version 1").expect("Failed to write file");
    run_git(&repo_path, &["add", "."]);
    run_git(&repo_path, &["commit", "-m", "Add data"]);

    // Make a conflicting change on main
    run_git(&repo_path, &["checkout", "main"]);
    fs::write(repo_path.join("data.txt"), "version main").expect("Failed to write file");
    run_git(&repo_path, &["add", "."]);
    run_git(&repo_path, &["commit", "-m", "Update on main"]);
    run_git(&repo_path, &["push", "origin", "main"]);

    // Go back to stack and try to rebase (will conflict)
    run_git(&repo_path, &["checkout", "testuser/stderr-conflict-test"]);

    let (success, stdout, stderr) = run_gg(&repo_path, &["rebase"]);

    // Should detect conflict
    assert!(!success, "Rebase should fail with conflict");
    let combined = format!("{}{}", stdout, stderr);
    assert!(
        combined.contains("conflict") || combined.contains("CONFLICT"),
        "Should detect conflict from stderr: {}",
        combined
    );
    assert!(
        combined.contains("gg continue") || combined.contains("gg abort"),
        "Should suggest gg continue/abort: {}",
        combined
    );

    // Abort the rebase to clean up
    let _ = run_gg(&repo_path, &["abort"]);
}

#[test]
fn test_conflict_detection_from_stdout() {
    let (_temp_dir, repo_path, _remote_path) = create_test_repo_with_remote();

    // Set up config
    write_test_config(&repo_path);

    // Create a stack
    run_gg(&repo_path, &["co", "stdout-conflict-test"]);

    fs::write(repo_path.join("shared.txt"), "original").expect("Failed to write file");
    run_git(&repo_path, &["add", "."]);
    run_git(&repo_path, &["commit", "-m", "Initial shared"]);

    // Create conflicting commit on main
    run_git(&repo_path, &["checkout", "main"]);
    fs::write(repo_path.join("shared.txt"), "main version").expect("Failed to write file");
    run_git(&repo_path, &["add", "."]);
    run_git(&repo_path, &["commit", "-m", "Main update"]);
    run_git(&repo_path, &["push", "origin", "main"]);

    // Return to stack
    run_git(&repo_path, &["checkout", "testuser/stdout-conflict-test"]);

    // Rebase will conflict
    let (success, stdout, stderr) = run_gg(&repo_path, &["rebase"]);

    assert!(!success, "Rebase should fail with conflict");

    // Conflict might be reported in stdout or stderr
    let combined = format!("{}{}", stdout, stderr);
    assert!(
        combined.contains("CONFLICT") || combined.contains("conflict"),
        "Should detect conflict from output: {}",
        combined
    );

    // Abort to clean up
    let _ = run_gg(&repo_path, &["abort"]);
}

#[test]
fn test_gg_continue_provides_actionable_error_messages() {
    let (_temp_dir, repo_path) = create_test_repo();

    // Set up config
    write_test_config(&repo_path);

    // Try gg continue when no rebase is in progress
    let (success, stdout, stderr) = run_gg(&repo_path, &["continue"]);

    assert!(!success, "Should fail when no rebase in progress");
    let combined = format!("{}{}", stdout, stderr);
    // Should provide clear message (the specific error type depends on implementation)
    assert!(
        combined.contains("rebase") || combined.contains("No rebase"),
        "Should mention no rebase in progress: {}",
        combined
    );
}

#[test]
fn test_continue_finalizes_interrupted_rebase_for_undo() {
    let (_temp_dir, repo_path, _remote_path) = create_test_repo_with_remote();
    write_test_config(&repo_path);

    let (success, _, stderr) = run_gg(&repo_path, &["co", "continue-rebase-undo"]);
    assert!(success, "co failed: {stderr}");

    fs::write(repo_path.join("README.md"), "stack version\n").unwrap();
    run_git(&repo_path, &["add", "."]);
    run_git(&repo_path, &["commit", "-m", "Stack update"]);
    let head_before_rebase = head_sha(&repo_path);

    run_git(&repo_path, &["checkout", "main"]);
    fs::write(repo_path.join("README.md"), "main version\n").unwrap();
    run_git(&repo_path, &["add", "."]);
    run_git(&repo_path, &["commit", "-m", "Main update"]);
    run_git(&repo_path, &["push", "origin", "main"]);
    run_git(&repo_path, &["checkout", "testuser/continue-rebase-undo"]);

    let (success, stdout, stderr) = run_gg(&repo_path, &["rebase"]);
    assert!(
        !success,
        "rebase should conflict: stdout={stdout} stderr={stderr}"
    );

    fs::write(repo_path.join("README.md"), "resolved version\n").unwrap();
    run_git(&repo_path, &["add", "."]);
    let (success, stdout, stderr) = run_gg(&repo_path, &["continue"]);
    assert!(
        success,
        "continue should complete: stdout={stdout} stderr={stderr}"
    );

    assert_next_undo_targets(&repo_path, "rebase", &head_before_rebase);
}

#[test]
fn test_continue_finalizes_interrupted_restack_for_undo() {
    let (_temp_dir, repo_path) = create_test_repo();
    write_test_config(&repo_path);

    let (success, _, stderr) = run_gg(&repo_path, &["co", "continue-restack-undo"]);
    assert!(success, "co failed: {stderr}");

    fs::write(repo_path.join("README.md"), "stack version\n").unwrap();
    run_git(&repo_path, &["add", "."]);
    run_git(
        &repo_path,
        &["commit", "-m", "Commit 1\n\nGG-ID: c-0000001"],
    );
    fs::write(repo_path.join("second.txt"), "second\n").unwrap();
    run_git(&repo_path, &["add", "."]);
    run_git(
        &repo_path,
        &[
            "commit",
            "-m",
            "Commit 2\n\nGG-ID: c-0000002\nGG-Parent: c-deadbee",
        ],
    );
    let head_before_restack = head_sha(&repo_path);

    run_git(&repo_path, &["checkout", "main"]);
    fs::write(repo_path.join("README.md"), "main version\n").unwrap();
    run_git(&repo_path, &["add", "."]);
    run_git(&repo_path, &["commit", "-m", "Main update"]);
    run_git(&repo_path, &["checkout", "testuser/continue-restack-undo"]);

    let (success, stdout, stderr) = run_gg(&repo_path, &["restack"]);
    assert!(
        !success,
        "restack should conflict: stdout={stdout} stderr={stderr}"
    );

    fs::write(repo_path.join("README.md"), "resolved version\n").unwrap();
    run_git(&repo_path, &["add", "."]);
    let (success, stdout, stderr) = run_gg(&repo_path, &["continue"]);
    assert!(
        success,
        "continue should complete: stdout={stdout} stderr={stderr}"
    );

    assert_next_undo_targets(&repo_path, "restack", &head_before_restack);
}

// ==================== gg reconcile tests ====================

/// Stop `gg rebase` on a conflict, then abort it with plain git: the
/// interrupted-rebase marker outlives the rebase it was written for.
pub(crate) fn leave_stale_rebase_marker(repo_path: &std::path::Path, stack: &str) {
    pause_conflicting_gg_rebase(repo_path, stack);
    let (success, _) = run_git(repo_path, &["rebase", "--abort"]);
    assert!(success, "git rebase --abort failed");
    assert!(
        repo_path
            .join(".git/gg/interrupted-rebase-operation.json")
            .exists(),
        "the marker must outlive the plain git abort"
    );
}

/// Stop `gg rebase` on a README conflict, leaving its marker.
fn pause_conflicting_gg_rebase(repo_path: &std::path::Path, stack: &str) {
    write_test_config(repo_path);
    let (success, _, stderr) = run_gg(repo_path, &["co", stack]);
    assert!(success, "co failed: {stderr}");
    fs::write(repo_path.join("README.md"), "stack version\n").unwrap();
    run_git(repo_path, &["add", "."]);
    run_git(repo_path, &["commit", "-m", "Stack update"]);
    run_git(repo_path, &["checkout", "main"]);
    fs::write(repo_path.join("README.md"), "main version\n").unwrap();
    run_git(repo_path, &["add", "."]);
    run_git(repo_path, &["commit", "-m", "Main update"]);
    run_git(repo_path, &["push", "origin", "main"]);
    run_git(repo_path, &["checkout", &format!("testuser/{stack}")]);

    let (success, stdout, stderr) = run_gg(repo_path, &["rebase"]);
    assert!(!success, "rebase should conflict: {stdout}\n{stderr}");
}

/// The route the fail-closed error names, on a real paused rebase: reconcile
/// drops the inconsistent marker without touching the rebase (and without
/// starting a metadata rebase of its own), then `gg continue` finishes it.
#[cfg(unix)]
#[test]
fn test_reconcile_discard_then_continue_on_real_paused_rebase() {
    use crate::reconcile::{run_gg_with_fake_gh, write_marker_config, ReconcileFakeGh};

    let (_temp_dir, repo_path, _remote_path) = create_test_repo_with_remote();
    pause_conflicting_gg_rebase(&repo_path, "paused");
    write_marker_config(&repo_path);
    let marker = repo_path.join(".git/gg/interrupted-rebase-operation.json");
    fs::write(&marker, b"{not json").unwrap();

    let (success, stdout, _stderr) = run_gg(&repo_path, &["ls", "--json"]);
    assert!(!success, "{stdout}");
    assert!(
        stdout.contains("gg reconcile --discard-pending"),
        "{stdout}"
    );

    let fake = ReconcileFakeGh::new();
    let (success, stdout, stderr) = run_gg_with_fake_gh(
        &repo_path,
        &fake,
        &["reconcile", "--discard-pending", "--yes"],
    );
    assert!(success, "{stdout}\n{stderr}");
    assert!(stdout.contains("a rebase is in progress"), "{stdout}");
    assert!(
        !marker.exists(),
        "the inconsistent marker must be discarded"
    );
    assert!(
        repo_path.join(".git/rebase-merge").exists()
            || repo_path.join(".git/rebase-apply").exists(),
        "the rebase must still be paused"
    );

    fs::write(repo_path.join("README.md"), "resolved version\n").unwrap();
    run_git(&repo_path, &["add", "."]);
    let (success, stdout, stderr) = run_gg(&repo_path, &["continue"]);
    assert!(success, "continue should complete: {stdout}\n{stderr}");
    assert_eq!(
        fs::read_to_string(repo_path.join("README.md")).unwrap(),
        "resolved version\n"
    );
}

#[test]
fn test_continue_and_abort_clear_stale_marker() {
    for command in ["continue", "abort"] {
        let (_temp_dir, repo_path, _remote_path) = create_test_repo_with_remote();
        leave_stale_rebase_marker(&repo_path, &format!("stale-{command}"));
        let marker = repo_path.join(".git/gg/interrupted-rebase-operation.json");
        // A paused `gg restack` integration written with the same marker.
        let integration = repo_path.join(".git/gg/pending_integration");
        fs::write(
            &integration,
            "testuser/stale|1111111111111111111111111111111111111111",
        )
        .unwrap();

        let (success, stdout, stderr) = run_gg(&repo_path, &[command]);
        // As in v0.10.10: there is nothing to continue or abort.
        assert!(!success, "gg {command}: {stdout}\n{stderr}");
        assert!(stderr.contains("No rebase in progress"), "{stderr}");
        assert!(
            stderr.contains("stale interrupted-rebase marker"),
            "gg {command} must say it cleared the marker: {stderr}"
        );
        assert!(!marker.exists(), "gg {command} must clear the stale marker");
        assert!(
            !integration.exists(),
            "gg {command} must clear the stale pending integration with it"
        );
    }
}

/// `gg sync` never reads the marker to continue a rebase, but it clears a
/// stale one so it does not linger.
#[test]
fn test_sync_clears_stale_marker() {
    let (_temp_dir, repo_path) = create_test_repo();
    write_test_config(&repo_path);
    let (success, _, stderr) = run_gg(&repo_path, &["co", "stale-sync"]);
    assert!(success, "co failed: {stderr}");
    let marker = repo_path.join(".git/gg/interrupted-rebase-operation.json");
    fs::write(
        &marker,
        br#"{"operation_id":"op_0000000000001_00000000000000000000000000000001"}"#,
    )
    .unwrap();

    let (_success, _stdout, stderr) = run_gg(&repo_path, &["sync"]);
    assert!(
        stderr.contains("stale interrupted-rebase marker"),
        "{stderr}"
    );
    assert!(!marker.exists(), "gg sync must clear the stale marker");
}
