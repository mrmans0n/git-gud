use crate::helpers::{create_test_repo, run_gg, run_git};

use serde_json::Value;
use std::fs;
use std::path::PathBuf;

use tempfile::TempDir;

fn setup_undo_test_repo(stack_name: &str) -> (TempDir, PathBuf) {
    let (temp_dir, repo_path) = create_test_repo();

    let gg_dir = repo_path.join(".git/gg");
    fs::create_dir_all(&gg_dir).unwrap();
    fs::write(
        gg_dir.join("config.json"),
        r#"{"defaults":{"branch_username":"testuser"}}"#,
    )
    .unwrap();

    let (success, _, stderr) = run_gg(&repo_path, &["co", stack_name]);
    assert!(success, "Failed to create stack {stack_name}: {stderr}");
    (temp_dir, repo_path)
}

/// Return the current HEAD sha as a String.
fn head_sha(repo_path: &std::path::Path) -> String {
    let (success, stdout) = run_git(repo_path, &["rev-parse", "HEAD"]);
    assert!(success, "git rev-parse HEAD failed");
    stdout.trim().to_string()
}

#[test]
fn test_undo_list_empty_when_no_ops() {
    let (_temp_dir, repo_path) = setup_undo_test_repo("undo-empty");

    // No mutating ops yet → list should succeed with empty operations array.
    let (success, stdout, stderr) = run_gg(&repo_path, &["undo", "--list", "--json"]);
    assert!(success, "undo --list failed: stderr={stderr}");

    let parsed: Value = serde_json::from_str(&stdout).expect("stdout must be valid JSON");
    assert_eq!(parsed["version"], 1);
    let ops = parsed["operations"]
        .as_array()
        .expect("operations must be array");
    // `gg co` above actually records a checkout operation, so this is non-empty.
    // Assert the invariant we care about: only `checkout`-kind records exist.
    for op in ops {
        assert_eq!(
            op["kind"], "checkout",
            "unexpected op kind before any mutations: {op:?}"
        );
    }
}

#[test]
fn test_undo_reverses_drop() {
    let (_temp_dir, repo_path) = setup_undo_test_repo("undo-drop");

    // Build a 3-commit stack.
    for i in 1..=3 {
        fs::write(repo_path.join(format!("f{i}.txt")), format!("content {i}")).unwrap();
        run_git(&repo_path, &["add", "."]);
        run_git(&repo_path, &["commit", "-m", &format!("Commit {i}")]);
    }
    let head_before_drop = head_sha(&repo_path);

    // Drop position 2.
    let (success, _, stderr) = run_gg(&repo_path, &["drop", "2", "--force"]);
    assert!(success, "drop failed: {stderr}");
    let (_, stdout, _) = run_gg(&repo_path, &["ls"]);
    assert!(!stdout.contains("Commit 2"), "drop did not remove Commit 2");

    // Undo — HEAD should return to the pre-drop sha.
    let (success, stdout, stderr) = run_gg(&repo_path, &["undo", "--json"]);
    assert!(success, "undo failed: stdout={stdout} stderr={stderr}");

    let parsed: Value = serde_json::from_str(&stdout).expect("stdout must be valid JSON");
    assert_eq!(parsed["version"], 1);
    assert_eq!(parsed["status"], "succeeded");
    assert_eq!(parsed["undone"]["kind"], "drop");
    assert_eq!(parsed["undone"]["is_undoable"], true);
    assert_eq!(parsed["undone"]["is_undo"], false);
    assert_eq!(parsed["undone"]["touched_remote"], false);

    assert_eq!(
        head_sha(&repo_path),
        head_before_drop,
        "undo should restore pre-drop HEAD"
    );

    let (_, stdout, _) = run_gg(&repo_path, &["ls"]);
    assert!(
        stdout.contains("Commit 2"),
        "undo should restore Commit 2: {stdout}"
    );
}

#[test]
fn test_undo_reverses_sc_amend() {
    let (_temp_dir, repo_path) = setup_undo_test_repo("undo-sc");

    fs::write(repo_path.join("a.txt"), "v1").unwrap();
    run_git(&repo_path, &["add", "."]);
    run_git(&repo_path, &["commit", "-m", "Base commit"]);
    let head_before_sc = head_sha(&repo_path);

    // Stage a change and amend via `gg sc -a`.
    fs::write(repo_path.join("a.txt"), "v2").unwrap();
    let (success, _, stderr) = run_gg(&repo_path, &["sc", "-a"]);
    assert!(success, "gg sc -a failed: {stderr}");
    assert_ne!(head_sha(&repo_path), head_before_sc, "sc should move HEAD");

    // Undo the amend.
    let (success, stdout, stderr) = run_gg(&repo_path, &["undo", "--json"]);
    assert!(success, "undo failed: stdout={stdout} stderr={stderr}");

    let parsed: Value = serde_json::from_str(&stdout).expect("stdout must be valid JSON");
    assert_eq!(parsed["status"], "succeeded");
    assert_eq!(parsed["undone"]["kind"], "squash");

    assert_eq!(
        head_sha(&repo_path),
        head_before_sc,
        "undo should restore pre-sc HEAD"
    );
}

#[test]
fn test_undo_list_newest_first_and_limit() {
    let (_temp_dir, repo_path) = setup_undo_test_repo("undo-list-order");

    // Three commits — three separate mutating ops on top of the checkout.
    for i in 1..=3 {
        fs::write(repo_path.join(format!("f{i}.txt")), format!("content {i}")).unwrap();
        run_git(&repo_path, &["add", "."]);
        run_git(&repo_path, &["commit", "-m", &format!("Commit {i}")]);
    }
    // Two gg mutations to generate distinct log entries.
    run_gg(&repo_path, &["prev"]);
    run_gg(&repo_path, &["next"]);

    let (success, stdout, stderr) = run_gg(&repo_path, &["undo", "--list", "--json"]);
    assert!(success, "undo --list failed: {stderr}");

    let parsed: Value = serde_json::from_str(&stdout).expect("stdout must be valid JSON");
    let ops = parsed["operations"]
        .as_array()
        .expect("operations must be array");
    assert!(ops.len() >= 2, "expected at least 2 ops, got {}", ops.len());

    // Newest-first: created_at_ms is monotonically non-increasing.
    let mut prev: u64 = u64::MAX;
    for op in ops {
        let ts = op["created_at_ms"]
            .as_u64()
            .expect("created_at_ms must be u64");
        assert!(
            ts <= prev,
            "operations must be newest-first; prev={prev} ts={ts}"
        );
        prev = ts;
    }

    // --limit caps the response.
    let (success, stdout, _) = run_gg(&repo_path, &["undo", "--list", "--limit", "1", "--json"]);
    assert!(success);
    let parsed: Value = serde_json::from_str(&stdout).expect("stdout must be valid JSON");
    let ops = parsed["operations"].as_array().unwrap();
    assert_eq!(ops.len(), 1, "--limit 1 must return exactly 1 op");
}

#[test]
fn test_undo_is_itself_recorded_and_double_undo_redoes() {
    let (_temp_dir, repo_path) = setup_undo_test_repo("undo-redo");

    // One commit → one drop so there is something to undo.
    fs::write(repo_path.join("a.txt"), "v1").unwrap();
    run_git(&repo_path, &["add", "."]);
    run_git(&repo_path, &["commit", "-m", "Commit A"]);
    fs::write(repo_path.join("b.txt"), "v1").unwrap();
    run_git(&repo_path, &["add", "."]);
    run_git(&repo_path, &["commit", "-m", "Commit B"]);
    let head_with_both = head_sha(&repo_path);

    // Drop commit A (position 1).
    let (success, _, stderr) = run_gg(&repo_path, &["drop", "1", "--force"]);
    assert!(success, "drop failed: {stderr}");
    let head_after_drop = head_sha(&repo_path);
    assert_ne!(head_after_drop, head_with_both);

    // First undo → back to head_with_both.
    let (success, _, stderr) = run_gg(&repo_path, &["undo"]);
    assert!(success, "first undo failed: {stderr}");
    assert_eq!(head_sha(&repo_path), head_with_both);

    // Second undo should redo (reverse the undo), landing back at head_after_drop.
    let (success, _, stderr) = run_gg(&repo_path, &["undo"]);
    assert!(success, "second undo (redo) failed: {stderr}");
    assert_eq!(
        head_sha(&repo_path),
        head_after_drop,
        "second undo should redo to post-drop HEAD"
    );

    // The log should contain at least one undo-kind record with is_undo=true
    // and an `undoes` field pointing at another op.
    let (_, stdout, _) = run_gg(&repo_path, &["undo", "--list", "--json"]);
    let parsed: Value = serde_json::from_str(&stdout).expect("valid JSON");
    let ops = parsed["operations"].as_array().unwrap();
    let has_undo_record = ops.iter().any(|op| {
        op["kind"] == "undo"
            && op["is_undo"] == true
            && op["undoes"].as_str().is_some_and(|s| s.starts_with("op_"))
    });
    assert!(
        has_undo_record,
        "expected an undo-kind record with is_undo=true and undoes='op_...': {ops:?}"
    );
}

#[test]
fn test_undo_operation_preserves_client_operation_id_in_raw_args() {
    let (_temp_dir, repo_path) = setup_undo_test_repo("undo-client-correlation");

    fs::write(repo_path.join("a.txt"), "v1").unwrap();
    run_git(&repo_path, &["add", "."]);
    run_git(&repo_path, &["commit", "-m", "Commit A"]);
    fs::write(repo_path.join("b.txt"), "v1").unwrap();
    run_git(&repo_path, &["add", "."]);
    run_git(&repo_path, &["commit", "-m", "Commit B"]);
    let (success, _, stderr) = run_gg(&repo_path, &["drop", "2", "--force"]);
    assert!(success, "drop failed: {stderr}");

    let client_id = "alas:018f84c0-3a14-7b45-a397-93c87266391d";
    let (success, stdout, stderr) = run_gg(
        &repo_path,
        &["undo", "--client-operation-id", client_id, "--json"],
    );
    assert!(
        success,
        "correlated undo failed: stdout={stdout} stderr={stderr}"
    );

    let (_, stdout, stderr) = run_gg(&repo_path, &["undo", "--list", "--json"]);
    assert!(stderr.is_empty(), "undo list failed: {stderr}");
    let parsed: Value = serde_json::from_str(&stdout).expect("stdout must be valid JSON");
    let undo_record = parsed["operations"]
        .as_array()
        .expect("operations must be array")
        .iter()
        .find(|record| record["kind"] == "undo")
        .expect("undo mutation must create an operation record");

    assert_eq!(
        undo_record["args"],
        serde_json::json!(["undo", "--client-operation-id", client_id, "--json"]),
        "undo must preserve the same raw argv as every other recorded mutation"
    );
}

#[test]
fn test_undo_unknown_operation_id_errors() {
    let (_temp_dir, repo_path) = setup_undo_test_repo("undo-unknown");

    // Pass a bogus operation id; command must fail cleanly.
    let (success, stdout, stderr) = run_gg(&repo_path, &["undo", "op_does_not_exist_xxxxxxxx"]);
    assert!(
        !success,
        "unknown operation_id must fail; stdout={stdout} stderr={stderr}"
    );
    // We don't pin the exact error text, but it must mention the id or "not found".
    let combined = format!("{stdout}{stderr}");
    assert!(
        combined.to_lowercase().contains("not found")
            || combined.contains("op_does_not_exist_xxxxxxxx"),
        "error should reference the missing op id: {combined}"
    );
}

#[test]
fn test_undo_help_mentions_list_and_json() {
    let (_temp_dir, repo_path) = create_test_repo();
    let (success, stdout, _stderr) = run_gg(&repo_path, &["undo", "--help"]);
    assert!(success);
    assert!(stdout.contains("--list"), "help must document --list");
    assert!(stdout.contains("--json"), "help must document --json");
    assert!(stdout.contains("--limit"), "help must document --limit");
}

#[test]
fn test_undo_roundtrip_from_worktree() {
    let (_temp_dir, repo_path) = create_test_repo();

    let gg_dir = repo_path.join(".git/gg");
    fs::create_dir_all(&gg_dir).expect("Failed to create gg dir");
    fs::write(
        gg_dir.join("config.json"),
        r#"{"defaults":{"branch_username":"testuser"}}"#,
    )
    .expect("Failed to write config");

    let stack_name = "undo-wt-test";
    let (success, _stdout, stderr) = run_gg(&repo_path, &["co", stack_name, "--worktree"]);
    assert!(success, "Failed to create worktree stack: {stderr}");

    let worktree_path = repo_path.parent().unwrap().join(format!(
        "{}.{}",
        repo_path.file_name().unwrap().to_string_lossy(),
        stack_name
    ));
    assert!(
        worktree_path.exists(),
        "Worktree should exist at {}",
        worktree_path.display()
    );
    let wt = worktree_path.to_path_buf();

    for i in 1..=3 {
        fs::write(
            worktree_path.join(format!("f{i}.txt")),
            format!("content {i}"),
        )
        .unwrap();
        run_git(&wt, &["add", "."]);
        run_git(&wt, &["commit", "-m", &format!("Commit {i}")]);
    }
    let head_before_drop = head_sha(&wt);

    let (success, _, stderr) = run_gg(&wt, &["drop", "2", "--force"]);
    assert!(success, "drop from worktree failed: {stderr}");
    assert_ne!(
        head_sha(&wt),
        head_before_drop,
        "drop should move HEAD in the worktree"
    );

    let (success, stdout, stderr) = run_gg(&wt, &["undo", "--list", "--json"]);
    assert!(success, "undo --list from worktree failed: {stderr}");
    let parsed: Value = serde_json::from_str(&stdout).expect("stdout must be valid JSON");
    let ops = parsed["operations"]
        .as_array()
        .expect("operations must be array");
    assert!(
        ops.iter().any(|op| op["kind"] == "drop"),
        "worktree op-log should include the drop record: {ops:?}"
    );

    let (success, stdout, stderr) = run_gg(&wt, &["undo", "--json"]);
    assert!(
        success,
        "undo from worktree failed: stdout={stdout} stderr={stderr}"
    );
    let parsed: Value = serde_json::from_str(&stdout).expect("stdout must be valid JSON");
    assert_eq!(parsed["status"], "succeeded");
    assert_eq!(parsed["undone"]["kind"], "drop");

    assert_eq!(
        head_sha(&wt),
        head_before_drop,
        "undo from worktree should restore pre-drop HEAD"
    );
}

#[cfg(unix)]
fn operation_records(repo_path: &std::path::Path) -> Vec<Value> {
    let dir = repo_path.join(".git/gg/operations");
    let mut records: Vec<Value> = fs::read_dir(dir)
        .unwrap()
        .filter_map(|entry| {
            let path = entry.unwrap().path();
            (path.extension().and_then(|e| e.to_str()) == Some("json"))
                .then(|| serde_json::from_slice(&fs::read(path).unwrap()).unwrap())
        })
        .collect();
    records.sort_by_key(|record| record["created_at_ms"].as_u64());
    records
}

#[cfg(unix)]
fn github_stack_with_remote(
    stack_name: &str,
    entries: usize,
) -> (TempDir, PathBuf, std::path::PathBuf) {
    let (temp_dir, repo_path, remote_path) = crate::helpers::create_test_repo_with_remote();
    fs::create_dir_all(repo_path.join(".git/gg")).unwrap();
    fs::write(
        repo_path.join(".git/gg/config.json"),
        r#"{"defaults":{"branch_username":"testuser","provider":"github","base":"main","sync_behind_threshold":0,"github":{"stacks_integration":"off"}}}"#,
    )
    .unwrap();
    let (success, _, stderr) = run_gg(&repo_path, &["co", stack_name]);
    assert!(success, "Failed to create stack {stack_name}: {stderr}");
    for i in 0..entries {
        let (success, output) = run_git(
            &repo_path,
            &[
                "commit",
                "--allow-empty",
                "-m",
                &format!("Entry {i}\n\nGG-ID: c-{i:07}"),
            ],
        );
        assert!(success, "commit failed: {output}");
    }
    (temp_dir, repo_path, remote_path)
}

#[cfg(unix)]
#[test]
fn test_noop_resync_of_ten_entries_writes_one_record() {
    let (_temp_dir, repo_path, _remote) = github_stack_with_remote("resync", 10);
    let path = crate::sync::install_fake_gh(&repo_path);
    let sync = |label: &str| {
        let (success, stdout, stderr) = crate::helpers::run_gg_with_env(
            &repo_path,
            &["sync", "--json"],
            &[("PATH", path.as_os_str())],
        );
        assert!(success, "{label} failed: {stdout}\n{stderr}");
    };

    let before = operation_records(&repo_path).len();
    // The single-step `gg co` record is written at the schema v0.10.10 reads.
    assert!(operation_records(&repo_path)
        .iter()
        .all(|record| record["schema_version"] == 2 && record.get("checkpoints").is_none()));
    sync("first sync");
    let after_first = operation_records(&repo_path);
    assert_eq!(
        after_first.len(),
        before + 1,
        "a sync that pushes and opens ten reviews is one operation"
    );
    let first = after_first.last().unwrap();
    assert_eq!(first["kind"], "sync");
    assert_eq!(first["status"], "committed");
    assert_eq!(first["touched_remote"], true);
    assert_eq!(first["schema_version"], 3);

    for _ in 0..3 {
        sync("no-op sync");
    }
    let records = operation_records(&repo_path);
    assert_eq!(
        records.len(),
        before + 4,
        "each no-op re-sync is one record"
    );

    let (success, stdout, stderr) = run_gg(&repo_path, &["undo", "--list", "--json"]);
    assert!(success, "undo --list failed: {stderr}");
    let listed: Value = serde_json::from_str(&stdout).unwrap();
    let kinds: Vec<&str> = listed["operations"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["kind"].as_str().unwrap())
        .collect();
    assert_eq!(kinds, ["sync", "sync", "sync", "sync", "checkout"]);
}

#[cfg(unix)]
#[test]
fn test_undo_after_remote_deleting_clean_refuses_whole_invocation() {
    let (_temp_dir, repo_path, remote_path) = github_stack_with_remote("cleaned", 2);
    let path = crate::clean::install_fake_merged_gh(&repo_path);
    let (success, stdout, stderr) = crate::helpers::run_gg_with_env(
        &repo_path,
        &["sync", "--no-rebase-check"],
        &[("PATH", path.as_os_str())],
    );
    assert!(success, "sync failed: {stdout}\n{stderr}");
    let (success, output) = run_git(&repo_path, &["checkout", "main"]);
    assert!(success, "{output}");

    let (success, stdout, stderr) = crate::helpers::run_gg_with_env(
        &repo_path,
        &["clean", "--all", "--json"],
        &[("PATH", path.as_os_str())],
    );
    assert!(success, "clean failed: {stdout}\n{stderr}");
    let remote_heads = |repo: &std::path::Path| {
        let (_, refs) = run_git(repo, &["for-each-ref", "--format=%(refname)", "refs/heads"]);
        refs.lines()
            .filter(|name| name.contains("testuser/cleaned"))
            .map(str::to_string)
            .collect::<Vec<_>>()
    };
    assert!(
        remote_heads(&remote_path).is_empty(),
        "clean must delete the remote entry branches"
    );

    // The clean is one record, and it is not locally undoable as a whole.
    let records = operation_records(&repo_path);
    let cleans: Vec<&Value> = records.iter().filter(|r| r["kind"] == "clean").collect();
    assert_eq!(cleans.len(), 1, "one clean invocation is one record");
    let clean = cleans[0];
    assert_eq!(clean["touched_remote"], true);
    assert!(clean["checkpoints"].as_array().unwrap().len() > 1);

    let (_, stdout, _) = run_gg(&repo_path, &["undo", "--json"]);
    let undo: Value = serde_json::from_str(&stdout).unwrap();
    assert_ne!(
        undo["undone"]["kind"], "clean",
        "plain undo must never revert part of a remote-touching clean: {undo}"
    );
    assert!(
        remote_heads(&repo_path).is_empty(),
        "no ghost stack: the cleaned local branches stay deleted"
    );

    let clean_id = clean["id"].as_str().unwrap();
    let (success, stdout, _) = run_gg(&repo_path, &["undo", clean_id, "--json"]);
    assert!(!success, "undoing the clean by id must be refused");
    let refused: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(refused["status"], "refused");
    assert_eq!(refused["refusal"]["reason"], "remote");
    assert!(remote_heads(&repo_path).is_empty());
}
