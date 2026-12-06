use crate::helpers::{create_test_repo, run_gg, run_gg_with_env, run_git};

use std::fs;

#[test]
fn test_reconcile_help() {
    let (_temp_dir, repo_path) = create_test_repo();
    let (success, stdout, _stderr) = run_gg(&repo_path, &["reconcile", "--help"]);

    assert!(success);
    assert!(stdout.contains("--dry-run") || stdout.contains("-n"));
    assert!(stdout.contains("--yes") || stdout.contains("-y"));
    assert!(stdout.contains("Reconcile") || stdout.contains("reconcile"));
}

#[test]
fn test_reconcile_empty_stack() {
    let (_temp_dir, repo_path) = create_test_repo();

    // Set up config
    let gg_dir = repo_path.join(".git/gg");
    fs::create_dir_all(&gg_dir).expect("Failed to create gg dir");
    fs::write(
        gg_dir.join("config.json"),
        r#"{"defaults":{"branch_username":"testuser","provider":"github"}}"#,
    )
    .expect("Failed to write config");

    // Create a new empty stack
    run_gg(&repo_path, &["co", "empty-stack"]);

    // Run reconcile - should say stack is empty
    let (success, stdout, stderr) = run_gg(&repo_path, &["reconcile", "--dry-run"]);

    let combined = format!("{}{}", stdout, stderr);
    assert!(
        success || combined.contains("empty"),
        "Should handle empty stack gracefully: {}",
        combined
    );
}

#[test]
fn test_reconcile_detects_commits_without_gg_id() {
    let (_temp_dir, repo_path) = create_test_repo();

    // Set up config
    let gg_dir = repo_path.join(".git/gg");
    fs::create_dir_all(&gg_dir).expect("Failed to create gg dir");
    fs::write(
        gg_dir.join("config.json"),
        r#"{"defaults":{"branch_username":"testuser","provider":"github"}}"#,
    )
    .expect("Failed to write config");

    // Create a stack
    run_gg(&repo_path, &["co", "test-reconcile"]);

    // Make commits WITHOUT going through gg sync (simulating the problem case)
    fs::write(repo_path.join("file1.txt"), "content1").expect("Failed to write file");
    run_git(&repo_path, &["add", "."]);
    run_git(&repo_path, &["commit", "-m", "Commit without GG-ID"]);

    // Run reconcile --dry-run - should detect commits needing GG-IDs
    let (success, stdout, stderr) = run_gg(&repo_path, &["reconcile", "--dry-run"]);

    assert!(success, "Dry run should succeed: {} {}", stdout, stderr);

    let combined = format!("{}{}", stdout, stderr);
    assert!(
        combined.contains("need GG-ID") || combined.contains("commits"),
        "Should detect commits needing GG-IDs: {}",
        combined
    );
    assert!(
        combined.contains("Dry run"),
        "Should confirm dry run: {}",
        combined
    );
}

#[test]
fn test_reconcile_already_reconciled() {
    let (_temp_dir, repo_path) = create_test_repo();

    // Set up config
    let gg_dir = repo_path.join(".git/gg");
    fs::create_dir_all(&gg_dir).expect("Failed to create gg dir");
    fs::write(
        gg_dir.join("config.json"),
        r#"{"defaults":{"branch_username":"testuser","provider":"github"}}"#,
    )
    .expect("Failed to write config");

    // Create a stack
    run_gg(&repo_path, &["co", "already-reconciled"]);

    // Make a commit WITH a GG-ID (properly formatted)
    fs::write(repo_path.join("proper.txt"), "proper content").expect("Failed to write file");
    run_git(&repo_path, &["add", "."]);
    run_git(
        &repo_path,
        &["commit", "-m", "Proper commit\n\nGG-ID: c-test123"],
    );

    // Run reconcile --dry-run - should say nothing to do
    let (success, stdout, stderr) = run_gg(&repo_path, &["reconcile", "--dry-run"]);

    assert!(success, "Should succeed: {} {}", stdout, stderr);

    let combined = format!("{}{}", stdout, stderr);
    // Should indicate already reconciled (no commits needing IDs, no PRs to map)
    assert!(
        combined.contains("reconciled") || combined.contains("Nothing to do"),
        "Should say already reconciled or nothing to do: {}",
        combined
    );
}

#[test]
fn test_reconcile_not_on_stack() {
    let (_temp_dir, repo_path) = create_test_repo();

    // Try reconcile on main (not a stack branch)
    let (success, _stdout, stderr) = run_gg(&repo_path, &["reconcile"]);

    assert!(!success, "Should fail when not on a stack");
    // Error message can vary: "Not on a stack", "No origin remote", etc.
    // The key is that it fails with some error
    assert!(
        stderr.contains("Not on a stack")
            || stderr.contains("stack")
            || stderr.contains("origin")
            || stderr.contains("error"),
        "Should fail with error when not on a stack: {}",
        stderr
    );
}

#[test]
fn test_reconcile_yes_flag_parsing() {
    let (_temp_dir, repo_path) = create_test_repo();

    // Set up config
    let gg_dir = repo_path.join(".git/gg");
    fs::create_dir_all(&gg_dir).expect("Failed to create gg dir");
    fs::write(
        gg_dir.join("config.json"),
        r#"{"defaults":{"branch_username":"testuser","provider":"github"}}"#,
    )
    .expect("Failed to write config");

    // Create a stack
    run_gg(&repo_path, &["co", "test-yes-parsing"]);

    // Make a commit without GG-ID
    fs::write(repo_path.join("file.txt"), "content").expect("Failed to write file");
    run_git(&repo_path, &["add", "."]);
    run_git(&repo_path, &["commit", "-m", "Commit without GG-ID"]);

    // --dry-run --yes should parse and run (yes has no effect in dry-run)
    let (success, stdout, stderr) = run_gg(&repo_path, &["reconcile", "--dry-run", "--yes"]);
    assert!(
        success,
        "--dry-run --yes should parse and succeed: {} {}",
        stdout, stderr
    );

    // -y short form should also parse
    let (success2, stdout2, stderr2) = run_gg(&repo_path, &["reconcile", "--dry-run", "-y"]);
    assert!(
        success2,
        "--dry-run -y should parse and succeed: {} {}",
        stdout2, stderr2
    );
}

// ============================================================
// Tests for auto-stashing functionality in sync command
// ============================================================
//
// Note: Full end-to-end sync testing requires a configured provider (glab/gh)
// which is not available in the integration test environment. These tests
// verify the auto-stashing logic works correctly when it's triggered.

// ============================================================
// Pending recovery markers
// ============================================================

const MARKER_HEAD: &str = "1111111111111111111111111111111111111111";

/// A fake `gh` on `PATH`: `pr view <n>` answers from `<state>/pr<n>`, and
/// every other read fails as an unreachable forge does.
#[cfg(unix)]
pub(crate) struct ReconcileFakeGh {
    pub(crate) dir: tempfile::TempDir,
}

#[cfg(unix)]
impl ReconcileFakeGh {
    pub(crate) fn new() -> Self {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().expect("fake gh dir");
        let state = dir.path().display().to_string();
        let script = format!(
            "#!/bin/sh\n\
             case \"$1\" in --version) echo 'gh version 2.0.0'; exit 0;; esac\n\
             case \"$1 $2\" in\n\
             \"auth status\") exit 0;;\n\
             \"api user\") echo testuser; exit 0;;\n\
             \"pr view\") if [ -f \"{state}/pr$3\" ]; then cat \"{state}/pr$3\"; exit 0; fi;;\n\
             esac\n\
             echo 'dial tcp: connection refused' >&2\n\
             exit 1\n"
        );
        let gh = dir.path().join("gh");
        fs::write(&gh, script).unwrap();
        fs::set_permissions(&gh, fs::Permissions::from_mode(0o755)).unwrap();
        Self { dir }
    }

    /// Answer `gh pr view <number>` with an open review at `head`.
    pub(crate) fn open_review(&self, number: u64, head: &str) {
        let pr = serde_json::json!({
            "number": number,
            "title": "Review",
            "state": "OPEN",
            "url": format!("https://github.com/test/repo/pull/{number}"),
            "headRefName": "testuser/feat--c-1111111",
            "headRefOid": head,
            "baseRefName": "main",
            "isDraft": false,
            "mergeable": "MERGEABLE",
            "autoMergeRequest": null,
            "reviews": []
        });
        fs::write(self.dir.path().join(format!("pr{number}")), pr.to_string()).unwrap();
    }

    pub(crate) fn path_env(&self) -> std::ffi::OsString {
        let mut path = std::ffi::OsString::from(self.dir.path());
        path.push(":");
        path.push(std::env::var_os("PATH").unwrap_or_default());
        path
    }
}

#[cfg(unix)]
pub(crate) fn run_gg_with_fake_gh(
    repo_path: &std::path::Path,
    fake: &ReconcileFakeGh,
    args: &[&str],
) -> (bool, String, String) {
    let path = fake.path_env();
    run_gg_with_env(repo_path, args, &[("PATH", path.as_os_str())])
}

/// Config with an empty `feat` stack checked out.
fn setup_marker_repo() -> (tempfile::TempDir, std::path::PathBuf) {
    let (temp_dir, repo_path) = create_test_repo();
    write_marker_config(&repo_path);
    let (success, _stdout, stderr) = run_gg(&repo_path, &["co", "feat"]);
    assert!(success, "gg co failed: {stderr}");
    (temp_dir, repo_path)
}

pub(crate) fn write_marker_config(repo_path: &std::path::Path) {
    let gg_dir = repo_path.join(".git/gg");
    fs::create_dir_all(&gg_dir).expect("Failed to create gg dir");
    fs::write(
        gg_dir.join("config.json"),
        r#"{"defaults":{"branch_username":"testuser","provider":"github"}}"#,
    )
    .expect("Failed to write config");
}

pub(crate) fn edit_config(repo_path: &std::path::Path, edit: impl FnOnce(&mut serde_json::Value)) {
    let path = repo_path.join(".git/gg/config.json");
    let mut config: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    edit(&mut config);
    fs::write(path, serde_json::to_vec_pretty(&config).unwrap()).unwrap();
}

fn read_config(repo_path: &std::path::Path) -> serde_json::Value {
    serde_json::from_slice(&fs::read(repo_path.join(".git/gg/config.json")).unwrap()).unwrap()
}

/// The newest operation record id (the `gg co` that created the stack).
fn latest_operation_id(repo_path: &std::path::Path) -> String {
    fs::read_dir(repo_path.join(".git/gg/operations"))
        .unwrap()
        .filter_map(|entry| entry.ok())
        .filter_map(|entry| fs::read(entry.path()).ok())
        .filter_map(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
        .filter_map(|record| record["id"].as_str().map(ToOwned::to_owned))
        .max()
        .unwrap()
}

fn record_path(repo_path: &std::path::Path, id: &str) -> std::path::PathBuf {
    repo_path
        .join(".git/gg/operations")
        .join(format!("{id}.json"))
}

/// Turn the `gg co` record into the pending Land segment a killed direct
/// merge leaves behind, and cite it from a direct-merge marker on #41.
pub(crate) fn seed_direct_merge_marker(repo_path: &std::path::Path) -> String {
    let id = latest_operation_id(repo_path);
    let path = record_path(repo_path, &id);
    let mut record: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    record["status"] = "pending".into();
    record["touched_remote"] = true.into();
    fs::write(&path, serde_json::to_vec_pretty(&record).unwrap()).unwrap();
    let marker = serde_json::json!({
        "provider": "github",
        "number": 41,
        "url": "https://github.com/test/repo/pull/41",
        "source_branch": "testuser/feat--c-1111111",
        "head_sha": MARKER_HEAD,
        "target_branch": "main",
        "operation_id": id,
    });
    edit_config(repo_path, |config| {
        config["stacks"]["feat"]["direct_merge_attempt"] = marker;
    });
    id
}

#[cfg(unix)]
#[test]
fn test_reconcile_dry_run_lists_pending_markers_without_changes() {
    let (_temp_dir, repo_path) = setup_marker_repo();
    let fake = ReconcileFakeGh::new();
    fake.open_review(41, MARKER_HEAD);
    let id = seed_direct_merge_marker(&repo_path);
    let config_before = fs::read(repo_path.join(".git/gg/config.json")).unwrap();
    let record_before = fs::read(record_path(&repo_path, &id)).unwrap();

    let (success, stdout, stderr) =
        run_gg_with_fake_gh(&repo_path, &fake, &["reconcile", "--dry-run"]);
    assert!(success, "{stdout}\n{stderr}");
    assert!(stdout.contains("direct merge of #41"), "{stdout}");
    assert!(stdout.contains("not applied"), "{stdout}");

    let (success, stdout, stderr) =
        run_gg_with_fake_gh(&repo_path, &fake, &["reconcile", "--dry-run", "--json"]);
    assert!(success, "{stdout}\n{stderr}");
    let json: serde_json::Value = serde_json::from_str(&stdout).expect("one JSON document");
    assert_eq!(json["version"], 1);
    assert_eq!(json["dry_run"], true);
    let markers = json["markers"].as_array().expect("markers array");
    assert_eq!(markers.len(), 1, "{json}");
    assert_eq!(markers[0]["stack"], "feat");
    assert_eq!(markers[0]["kind"], "direct_merge");
    assert_eq!(markers[0]["key"], id.as_str());
    assert_eq!(markers[0]["review"], 41);
    assert_eq!(markers[0]["resolution"], "not_applied");

    assert_eq!(
        fs::read(repo_path.join(".git/gg/config.json")).unwrap(),
        config_before,
        "dry run must not change the config"
    );
    assert_eq!(
        fs::read(record_path(&repo_path, &id)).unwrap(),
        record_before,
        "dry run must not settle the cited operation record"
    );
}

#[cfg(unix)]
#[test]
fn test_reconcile_dry_run_without_provider_lists_markers_as_unknown() {
    let (_temp_dir, repo_path) = setup_marker_repo();
    seed_direct_merge_marker(&repo_path);
    // A `gh` that fails every call, first on PATH: the provider CLI is
    // unusable whatever else the machine has installed.
    let broken = tempfile::tempdir().unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        let gh = broken.path().join("gh");
        fs::write(&gh, "#!/bin/sh\nexit 1\n").unwrap();
        fs::set_permissions(&gh, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let mut path = std::ffi::OsString::from(broken.path());
    path.push(":");
    path.push(std::env::var_os("PATH").unwrap_or_default());

    let (success, stdout, stderr) = run_gg_with_env(
        &repo_path,
        &["reconcile", "--dry-run", "--json"],
        &[("PATH", path.as_os_str())],
    );
    assert!(success, "{stdout}\n{stderr}");
    let json: serde_json::Value = serde_json::from_str(&stdout).expect("one JSON document");
    assert_eq!(json["markers"][0]["resolution"], "unknown", "{json}");
    assert!(
        json["markers"][0]["reason"]
            .as_str()
            .is_some_and(|reason| reason.contains("provider unavailable")),
        "{json}"
    );
}

#[cfg(unix)]
#[test]
fn test_reconcile_resolves_not_applied_marker() {
    let (_temp_dir, repo_path) = setup_marker_repo();
    let fake = ReconcileFakeGh::new();
    fake.open_review(41, MARKER_HEAD);
    let id = seed_direct_merge_marker(&repo_path);

    let (success, stdout, stderr) = run_gg_with_fake_gh(&repo_path, &fake, &["reconcile"]);
    assert!(success, "{stdout}\n{stderr}");
    assert!(stdout.contains("direct merge of #41"), "{stdout}");
    assert!(stdout.contains("not applied"), "{stdout}");
    assert!(
        crate::helpers::direct_merge_attempt(&read_config(&repo_path), "feat").is_null(),
        "the marker must be removed"
    );
    let record: serde_json::Value =
        serde_json::from_slice(&fs::read(record_path(&repo_path, &id)).unwrap()).unwrap();
    assert_eq!(record["status"], "committed", "{record}");
}

#[cfg(unix)]
#[test]
fn test_reconcile_keeps_undetermined_marker_without_discard() {
    let (_temp_dir, repo_path) = setup_marker_repo();
    let fake = ReconcileFakeGh::new();
    seed_direct_merge_marker(&repo_path);

    let (success, stdout, stderr) = run_gg_with_fake_gh(&repo_path, &fake, &["reconcile"]);
    assert!(success, "{stdout}\n{stderr}");
    assert!(stdout.contains("undetermined"), "{stdout}");
    assert!(stdout.contains("--discard-pending"), "{stdout}");
    assert!(
        !crate::helpers::direct_merge_attempt(&read_config(&repo_path), "feat").is_null(),
        "an undetermined marker must be kept"
    );
}

#[cfg(unix)]
#[test]
fn test_reconcile_discard_pending_removes_undetermined_and_prints_it() {
    let (_temp_dir, repo_path) = setup_marker_repo();
    let fake = ReconcileFakeGh::new();
    seed_direct_merge_marker(&repo_path);
    edit_config(&repo_path, |config| {
        config["stacks"]["feat"]["review_creation_intents"] = serde_json::json!({
            "c-2222222": {
                "source_branch": "testuser/feat--c-2222222",
                "target_branch": "main",
                "origin_operation_id": "op_0000000000001_00000000000000000000000000000002"
            }
        });
        // A deletion owned by a stack that no longer exists. No `origin`
        // remote, so the remote ref cannot be read.
        crate::helpers::replace_remote_deletions(
            config,
            serde_json::json!([{
                "remote": "origin",
                "branch": "testuser/gone--c-3333333",
                "expected_oid": MARKER_HEAD,
                "source_operation_id": "op_0000000000001_00000000000000000000000000000003",
                "state": "deleting"
            }]),
        );
    });

    let (success, stdout, stderr) = run_gg_with_fake_gh(
        &repo_path,
        &fake,
        &["reconcile", "--discard-pending", "--yes"],
    );
    assert!(success, "{stdout}\n{stderr}");
    assert!(stdout.contains("direct merge of #41"), "{stdout}");
    assert!(
        stdout.contains("review creation for testuser/feat--c-2222222 into main"),
        "{stdout}"
    );
    assert!(
        stdout.contains("may exist"),
        "a discarded review creation must say a review may exist: {stdout}"
    );
    assert!(
        stdout.contains("deletion of origin/testuser/gone--c-3333333"),
        "{stdout}"
    );
    assert!(
        stdout.contains("will be left"),
        "a discarded deletion must say the remote branch is left: {stdout}"
    );

    let config = read_config(&repo_path);
    assert!(crate::helpers::direct_merge_attempt(&config, "feat").is_null());
    assert!(crate::helpers::review_creation_intents(&config, "feat")
        .as_object()
        .is_none_or(|intents| intents.is_empty()));
    assert!(crate::helpers::remote_deletions(&config)
        .as_array()
        .is_none_or(|deletions| deletions.is_empty()));
}

#[cfg(unix)]
#[test]
fn test_reconcile_discard_pending_json_requires_yes() {
    let (_temp_dir, repo_path) = setup_marker_repo();
    let fake = ReconcileFakeGh::new();
    seed_direct_merge_marker(&repo_path);
    let config_before = fs::read(repo_path.join(".git/gg/config.json")).unwrap();

    let (success, stdout, stderr) = run_gg_with_fake_gh(
        &repo_path,
        &fake,
        &["reconcile", "--discard-pending", "--json"],
    );
    assert!(!success, "{stdout}\n{stderr}");
    let json: serde_json::Value = serde_json::from_str(&stdout).expect("JSON error");
    assert!(
        json["error"]
            .as_str()
            .is_some_and(|error| error.contains("--yes")),
        "{json}"
    );
    assert_eq!(
        fs::read(repo_path.join(".git/gg/config.json")).unwrap(),
        config_before
    );

    let (success, stdout, stderr) = run_gg_with_fake_gh(
        &repo_path,
        &fake,
        &["reconcile", "--discard-pending", "--json", "--yes"],
    );
    assert!(success, "{stdout}\n{stderr}");
    let json: serde_json::Value = serde_json::from_str(&stdout).expect("one JSON document");
    assert_eq!(json["markers"][0]["resolution"], "undetermined", "{json}");
    assert_eq!(json["markers"][0]["discarded"], true, "{json}");
    assert!(
        json["markers"][0]["consequence"]
            .as_str()
            .is_some_and(|consequence| consequence.contains("may already be merged")),
        "{json}"
    );
    assert!(crate::helpers::direct_merge_attempt(&read_config(&repo_path), "feat").is_null());
}

/// The marker phase runs even when HEAD is not on a stack: a marker whose
/// stack is gone must still be reachable.
#[cfg(unix)]
#[test]
fn test_reconcile_resolves_markers_when_not_on_a_stack() {
    let (_temp_dir, repo_path) = setup_marker_repo();
    let fake = ReconcileFakeGh::new();
    fake.open_review(41, MARKER_HEAD);
    seed_direct_merge_marker(&repo_path);
    run_git(&repo_path, &["checkout", "main"]);

    let (success, stdout, stderr) = run_gg_with_fake_gh(&repo_path, &fake, &["reconcile"]);
    assert!(success, "{stdout}\n{stderr}");
    assert!(crate::helpers::direct_merge_attempt(&read_config(&repo_path), "feat").is_null());
}

/// A never-attempted deletion whose stack is gone is not retried by anyone;
/// reconcile says so instead of promising a retry.
#[cfg(unix)]
#[test]
fn test_reconcile_reports_ownerless_pending_deletion_truthfully() {
    let (_temp_dir, repo_path, _remote) = crate::helpers::create_test_repo_with_remote();
    write_marker_config(&repo_path);
    let (success, _stdout, stderr) = run_gg(&repo_path, &["co", "feat"]);
    assert!(success, "gg co failed: {stderr}");
    let branch = "testuser/gone--c-3333333";
    run_git(
        &repo_path,
        &["push", "-q", "origin", &format!("main:refs/heads/{branch}")],
    );
    let (_, oid) = run_git(&repo_path, &["rev-parse", "main"]);
    let deletion = |branch: &str| {
        serde_json::json!({
            "remote": "origin",
            "branch": branch,
            "expected_oid": oid.trim(),
            "source_operation_id": "op_0000000000001_00000000000000000000000000000003",
            "state": "pending"
        })
    };
    run_git(
        &repo_path,
        &[
            "push",
            "-q",
            "origin",
            "main:refs/heads/testuser/feat--c-4444444",
        ],
    );
    edit_config(&repo_path, |config| {
        crate::helpers::replace_remote_deletions(
            config,
            serde_json::json!([deletion(branch), deletion("testuser/feat--c-4444444")]),
        );
    });

    let fake = ReconcileFakeGh::new();
    let (success, stdout, stderr) =
        run_gg_with_fake_gh(&repo_path, &fake, &["reconcile", "--dry-run", "--json"]);
    assert!(success, "{stdout}\n{stderr}");
    let json: serde_json::Value = serde_json::from_str(&stdout).expect("one JSON document");
    let markers = json["markers"].as_array().unwrap();
    let reason = |key: &str| {
        markers
            .iter()
            .find(|marker| marker["key"] == key)
            .and_then(|marker| marker["reason"].as_str())
            .unwrap_or_default()
            .to_string()
    };
    assert!(reason(branch).contains("no stack"), "{json}");
    assert!(
        reason("testuser/feat--c-4444444").contains("retries"),
        "an owned deletion is retried by its stack: {json}"
    );

    // Nothing would ever retry the ownerless one, so --discard-pending drops
    // it (and only it), without deleting the remote branch.
    let (success, stdout, stderr) = run_gg_with_fake_gh(
        &repo_path,
        &fake,
        &["reconcile", "--discard-pending", "--yes", "--json"],
    );
    assert!(success, "{stdout}\n{stderr}");
    let json: serde_json::Value = serde_json::from_str(&stdout).expect("one JSON document");
    let marker = |key: &str| {
        json["markers"]
            .as_array()
            .unwrap()
            .iter()
            .find(|marker| marker["key"] == key)
            .cloned()
            .unwrap_or_default()
    };
    assert_eq!(marker(branch)["discarded"], true, "{json}");
    assert!(
        marker(branch)["consequence"]
            .as_str()
            .is_some_and(|consequence| consequence.contains("will be left")),
        "{json}"
    );
    assert_eq!(
        marker("testuser/feat--c-4444444")["discarded"],
        false,
        "{json}"
    );
    assert!(
        marker("testuser/feat--c-4444444")["consequence"].is_null(),
        "{json}"
    );
    let deletions = crate::helpers::remote_deletions(&read_config(&repo_path)).clone();
    assert_eq!(deletions.as_array().map(Vec::len), Some(1), "{deletions}");
    assert_eq!(deletions[0]["branch"], "testuser/feat--c-4444444");
    let (_, remote) = run_git(&repo_path, &["ls-remote", "--heads", "origin", branch]);
    assert!(
        remote.contains(branch),
        "the remote branch must be left: {remote}"
    );

    // Human output prints the same line.
    edit_config(&repo_path, |config| {
        let mut deletions = crate::helpers::remote_deletions(config);
        deletions.as_array_mut().unwrap().push(deletion(branch));
        crate::helpers::replace_remote_deletions(config, deletions);
    });
    let (success, stdout, stderr) = run_gg_with_fake_gh(
        &repo_path,
        &fake,
        &["reconcile", "--discard-pending", "--yes"],
    );
    assert!(success, "{stdout}\n{stderr}");
    assert!(stdout.contains("gives up its authority"), "{stdout}");
    assert!(stdout.contains("will be left"), "{stdout}");
}

/// `--json --yes` normalizes metadata (a rebase) and still prints exactly one
/// JSON document.
#[cfg(unix)]
#[test]
fn test_reconcile_json_yes_normalizes_and_prints_one_document() {
    let (_temp_dir, repo_path) = setup_marker_repo();
    fs::write(repo_path.join("file.txt"), "content").unwrap();
    run_git(&repo_path, &["add", "."]);
    run_git(&repo_path, &["commit", "-m", "Commit without GG-ID"]);
    let fake = ReconcileFakeGh::new();

    let (success, stdout, stderr) =
        run_gg_with_fake_gh(&repo_path, &fake, &["reconcile", "--json"]);
    assert!(success, "{stdout}\n{stderr}");
    let json: serde_json::Value = serde_json::from_str(&stdout).expect("one JSON document");
    assert_eq!(json["normalized"], false, "no --yes, no rebase: {json}");
    assert_eq!(json["commits_needing_ids"].as_array().unwrap().len(), 1);

    let (success, stdout, stderr) =
        run_gg_with_fake_gh(&repo_path, &fake, &["reconcile", "--json", "--yes"]);
    assert!(success, "{stdout}\n{stderr}");
    let json: serde_json::Value = serde_json::from_str(&stdout)
        .unwrap_or_else(|error| panic!("one JSON document ({error}): {stdout}"));
    assert_eq!(json["normalized"], true, "{json}");
    let (_, message) = run_git(&repo_path, &["log", "-1", "--format=%B"]);
    assert!(message.contains("GG-ID:"), "{message}");
}

/// With --discard-pending, --yes confirms only the discard: commits missing
/// GG trailers are reported but not rebased in that run.
#[cfg(unix)]
#[test]
fn test_reconcile_discard_pending_yes_does_not_normalize_metadata() {
    let (_temp_dir, repo_path) = setup_marker_repo();
    fs::write(repo_path.join("file.txt"), "content").unwrap();
    run_git(&repo_path, &["add", "."]);
    run_git(&repo_path, &["commit", "-m", "Commit without GG-ID"]);
    seed_direct_merge_marker(&repo_path);
    let (_, head_before) = run_git(&repo_path, &["rev-parse", "HEAD"]);
    let fake = ReconcileFakeGh::new();

    let (success, stdout, stderr) = run_gg_with_fake_gh(
        &repo_path,
        &fake,
        &["reconcile", "--discard-pending", "--json", "--yes"],
    );
    assert!(success, "{stdout}\n{stderr}");
    let json: serde_json::Value = serde_json::from_str(&stdout).expect("one JSON document");
    assert_eq!(json["markers"][0]["discarded"], true, "{json}");
    assert_eq!(json["normalized"], false, "{json}");
    assert_eq!(
        json["commits_needing_ids"].as_array().unwrap().len(),
        1,
        "{json}"
    );
    let (_, head_after) = run_git(&repo_path, &["rev-parse", "HEAD"]);
    assert_eq!(head_after, head_before, "no rebase with --discard-pending");

    let (success, stdout, stderr) = run_gg_with_fake_gh(
        &repo_path,
        &fake,
        &["reconcile", "--discard-pending", "--yes"],
    );
    assert!(success, "{stdout}\n{stderr}");
    assert!(
        stdout.contains("Run `gg reconcile` to apply it"),
        "{stdout}"
    );
    let (_, head_after) = run_git(&repo_path, &["rev-parse", "HEAD"]);
    assert_eq!(head_after, head_before, "no rebase with --discard-pending");
}

/// A dry run whose provider cannot even be detected (no `provider` setting,
/// no recognisable remote) still lists every marker.
#[cfg(unix)]
#[test]
fn test_reconcile_dry_run_without_detectable_provider_lists_markers() {
    let (_temp_dir, repo_path) = setup_marker_repo();
    seed_direct_merge_marker(&repo_path);
    edit_config(&repo_path, |config| {
        config["defaults"]
            .as_object_mut()
            .unwrap()
            .remove("provider");
        crate::helpers::replace_remote_deletions(
            config,
            serde_json::json!([{
                "remote": "origin",
                "branch": "testuser/gone--c-3333333",
                "expected_oid": MARKER_HEAD,
                "source_operation_id": "op_0000000000001_00000000000000000000000000000003",
                "state": "deleting"
            }]),
        );
    });

    let (success, stdout, stderr) = run_gg(&repo_path, &["reconcile", "--dry-run", "--json"]);
    assert!(success, "{stdout}\n{stderr}");
    let json: serde_json::Value = serde_json::from_str(&stdout).expect("one JSON document");
    let markers = json["markers"].as_array().unwrap();
    let direct = markers
        .iter()
        .find(|m| m["kind"] == "direct_merge")
        .unwrap();
    assert_eq!(direct["resolution"], "unknown", "{json}");
    assert_eq!(direct["reason"], "provider unavailable", "{json}");
    // A deletion is still read from the remote (here: no `origin`).
    let deletion = markers
        .iter()
        .find(|m| m["kind"] == "remote_deletion")
        .unwrap();
    assert_eq!(deletion["resolution"], "undetermined", "{json}");
}

#[test]
fn test_reconcile_dry_run_runs_under_a_newer_config_but_reconcile_is_refused() {
    let (_temp_dir, repo_path) = create_test_repo();
    let gg_dir = repo_path.join(".git/gg");
    fs::create_dir_all(&gg_dir).unwrap();
    fs::write(
        gg_dir.join("config.json"),
        r#"{"defaults":{"branch_username":"testuser","provider":"github"}}"#,
    )
    .unwrap();
    let (success, _, stderr) = run_gg(&repo_path, &["co", "newer-dry-run"]);
    assert!(success, "{stderr}");
    fs::write(repo_path.join("file1.txt"), "content1").unwrap();
    run_git(&repo_path, &["add", "."]);
    run_git(&repo_path, &["commit", "-m", "Commit without GG-ID"]);
    let mut config: serde_json::Value =
        serde_json::from_slice(&fs::read(gg_dir.join("config.json")).unwrap()).unwrap();
    config["schema_version"] = 99.into();
    let newer = serde_json::to_vec(&config).unwrap();
    fs::write(gg_dir.join("config.json"), &newer).unwrap();

    // A dry run only reads: it still reports what reconcile would do.
    let (success, stdout, stderr) = run_gg(&repo_path, &["reconcile", "--dry-run"]);
    assert!(success, "dry run must run: {stdout}\n{stderr}");

    let (success, stdout, stderr) = run_gg(&repo_path, &["reconcile", "--yes"]);
    assert!(!success, "a mutating reconcile must be refused: {stdout}");
    assert!(stderr.contains("written by a newer gg"), "{stderr}");
    assert_eq!(fs::read(gg_dir.join("config.json")).unwrap(), newer);
}

/// Every file under `.git/gg/operations`, with its contents.
fn operations_snapshot(repo_path: &std::path::Path) -> Vec<(String, Vec<u8>)> {
    let mut files = fs::read_dir(repo_path.join(".git/gg/operations"))
        .unwrap()
        .filter_map(|entry| entry.ok())
        .map(|entry| {
            (
                entry.file_name().to_string_lossy().into_owned(),
                fs::read(entry.path()).unwrap_or_default(),
            )
        })
        .collect::<Vec<_>>();
    files.sort();
    files
}

#[cfg(unix)]
#[test]
fn test_reconcile_dry_run_writes_no_operation_record() {
    let (_temp_dir, repo_path) = setup_marker_repo();
    let fake = ReconcileFakeGh::new();
    fake.open_review(41, MARKER_HEAD);
    let id = seed_direct_merge_marker(&repo_path);
    // A stale pending record: a recorded command would sweep it.
    let path = record_path(&repo_path, &id);
    let mut record: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    record["created_at_ms"] = 0.into();
    fs::write(&path, serde_json::to_vec_pretty(&record).unwrap()).unwrap();
    let before = operations_snapshot(&repo_path);

    for args in [
        &["reconcile", "--dry-run"][..],
        &["reconcile", "--dry-run", "--json"][..],
    ] {
        let (success, stdout, stderr) = run_gg_with_fake_gh(&repo_path, &fake, args);
        assert!(success, "{args:?}: {stdout}\n{stderr}");
        assert_eq!(
            operations_snapshot(&repo_path),
            before,
            "{args:?} must not write, sweep or prune operation records"
        );
    }
}

/// A `PATH` whose `gh` fails every call, ahead of everything else (so `git`
/// still works): the provider is unusable.
#[cfg(unix)]
fn broken_gh_path() -> (tempfile::TempDir, std::ffi::OsString) {
    use std::os::unix::fs::PermissionsExt;
    let broken = tempfile::tempdir().unwrap();
    let gh = broken.path().join("gh");
    fs::write(&gh, "#!/bin/sh\necho 'gh: not logged in' >&2\nexit 1\n").unwrap();
    fs::set_permissions(&gh, fs::Permissions::from_mode(0o755)).unwrap();
    let mut path = std::ffi::OsString::from(broken.path());
    path.push(":");
    path.push(std::env::var_os("PATH").unwrap_or_default());
    (broken, path)
}

/// Without a provider, `gg reconcile` still settles the markers that need
/// none (a remote deletion answered by `ls-remote`) and leaves the rest.
#[cfg(unix)]
#[test]
fn test_reconcile_without_provider_settles_provider_free_markers() {
    let (_temp_dir, repo_path, _remote) = crate::helpers::create_test_repo_with_remote();
    write_marker_config(&repo_path);
    let (success, _stdout, stderr) = run_gg(&repo_path, &["co", "feat"]);
    assert!(success, "gg co failed: {stderr}");
    let (_, oid) = run_git(&repo_path, &["rev-parse", "main"]);
    // The branch is already gone from the remote: the deletion completed.
    edit_config(&repo_path, |config| {
        crate::helpers::replace_remote_deletions(
            config,
            serde_json::json!([{
                "remote": "origin",
                "branch": "testuser/feat--c-3333333",
                "expected_oid": oid.trim(),
                "source_operation_id": "op_0000000000001_00000000000000000000000000000003",
                "state": "deleting"
            }]),
        );
        config["stacks"]["feat"]["review_creation_intents"] = serde_json::json!({
            "c-2222222": {
                "source_branch": "testuser/feat--c-2222222",
                "target_branch": "main",
                "origin_operation_id": "op_0000000000997_lost"
            }
        });
    });
    let (_broken, path) = broken_gh_path();

    let (success, stdout, stderr) = run_gg_with_env(
        &repo_path,
        &["reconcile", "--discard-pending", "--yes", "--json"],
        &[("PATH", path.as_os_str())],
    );
    assert!(success, "{stdout}\n{stderr}");
    let json: serde_json::Value = serde_json::from_str(&stdout).expect("one JSON document");
    let marker = |kind: &str| {
        json["markers"]
            .as_array()
            .unwrap()
            .iter()
            .find(|marker| marker["kind"] == kind)
            .cloned()
            .unwrap_or_default()
    };
    assert_eq!(
        marker("remote_deletion")["resolution"],
        "completed",
        "{json}"
    );
    assert_eq!(marker("review_creation")["resolution"], "unknown", "{json}");
    assert_eq!(marker("review_creation")["discarded"], false, "{json}");
    let config = read_config(&repo_path);
    assert!(
        crate::helpers::remote_deletions(&config)
            .as_array()
            .is_none_or(Vec::is_empty),
        "{config}"
    );
    assert!(
        crate::helpers::review_creation_intents(&config, "feat")["c-2222222"].is_object(),
        "a marker that needs the provider must be kept: {config}"
    );

    // Nothing provider-free is left, so the provider error is the answer.
    let (success, stdout, stderr) =
        run_gg_with_env(&repo_path, &["reconcile"], &[("PATH", path.as_os_str())]);
    assert!(!success, "{stdout}\n{stderr}");
    assert!(stderr.contains("gh"), "{stdout}\n{stderr}");
    assert!(
        crate::helpers::review_creation_intents(&read_config(&repo_path), "feat")["c-2222222"]
            .is_object(),
        "{stdout}\n{stderr}"
    );
}

/// Without a provider and with a provider-free marker to settle, the human
/// output names what needs the provider.
#[cfg(unix)]
#[test]
fn test_reconcile_without_provider_names_what_needs_it() {
    let (_temp_dir, repo_path, _remote) = crate::helpers::create_test_repo_with_remote();
    write_marker_config(&repo_path);
    let (success, _stdout, stderr) = run_gg(&repo_path, &["co", "feat"]);
    assert!(success, "gg co failed: {stderr}");
    let (_, oid) = run_git(&repo_path, &["rev-parse", "main"]);
    edit_config(&repo_path, |config| {
        crate::helpers::replace_remote_deletions(
            config,
            serde_json::json!([{
                "remote": "origin",
                "branch": "testuser/feat--c-3333333",
                "expected_oid": oid.trim(),
                "source_operation_id": "op_0000000000001_00000000000000000000000000000003",
                "state": "pending"
            }]),
        );
    });
    let (_broken, path) = broken_gh_path();

    let (success, stdout, stderr) =
        run_gg_with_env(&repo_path, &["reconcile"], &[("PATH", path.as_os_str())]);
    assert!(success, "{stdout}\n{stderr}");
    assert!(
        stdout.contains("deletion of origin/testuser/feat--c-3333333"),
        "{stdout}"
    );
    assert!(
        stdout.contains("Skipping the markers that need the provider"),
        "{stdout}"
    );
}

/// A Land progress record holding only a saved checkout is not listed, and
/// `--discard-pending` drops it without a marker line.
#[cfg(unix)]
#[test]
fn test_reconcile_discard_pending_drops_unlisted_caller_checkout() {
    let (_temp_dir, repo_path) = setup_marker_repo();
    let fake = ReconcileFakeGh::new();
    edit_config(&repo_path, |config| {
        // The merged entry is still mapped: its maintenance is not finished.
        config["stacks"]["feat"]["mrs"]["c-1111111"] = serde_json::json!(41);
        config["stacks"]["feat"]["land_maintenance"] = serde_json::json!({
            "c-1111111": {
                "merged_mr": 41,
                "caller_checkout": {
                    "git_dir": "/elsewhere/.git",
                    "head": {"kind": "attached", "reference": "refs/heads/testuser/feat",
                        "oid": MARKER_HEAD},
                    "left_on": "refs/heads/testuser/feat--c-2222222"
                }
            }
        });
    });

    let (success, stdout, stderr) =
        run_gg_with_fake_gh(&repo_path, &fake, &["reconcile", "--dry-run", "--json"]);
    assert!(success, "{stdout}\n{stderr}");
    let json: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(json["markers"], serde_json::json!([]), "{json}");

    let (success, stdout, stderr) = run_gg_with_fake_gh(
        &repo_path,
        &fake,
        &["reconcile", "--discard-pending", "--yes"],
    );
    assert!(success, "{stdout}\n{stderr}");
    let config = read_config(&repo_path);
    assert!(
        config["stacks"]["feat"]["land_maintenance"]
            .as_object()
            .is_none_or(|progress| progress.is_empty()),
        "{config}"
    );
}

#[cfg(unix)]
fn seed_unlisted_caller_checkout(repo_path: &std::path::Path) {
    edit_config(repo_path, |config| {
        config["stacks"]["feat"]["mrs"]["c-1111111"] = serde_json::json!(41);
        config["stacks"]["feat"]["land_maintenance"] = serde_json::json!({
            "c-1111111": {
                "merged_mr": 41,
                "caller_checkout": {
                    "git_dir": "/elsewhere/.git",
                    "head": {"kind": "attached", "reference": "refs/heads/testuser/feat",
                        "oid": MARKER_HEAD},
                    "left_on": "refs/heads/testuser/feat--c-2222222"
                }
            }
        });
    });
}

/// Declining the discard prompt changes nothing on disk: the saved checkout
/// is kept with the undetermined marker.
#[cfg(unix)]
#[test]
fn test_reconcile_discard_pending_declined_keeps_caller_checkout() {
    let (_temp_dir, repo_path) = setup_marker_repo();
    let fake = ReconcileFakeGh::new();
    seed_direct_merge_marker(&repo_path);
    seed_unlisted_caller_checkout(&repo_path);
    let config_path = repo_path.join(".git/gg/config.json");
    let before = fs::read(&config_path).unwrap();

    // No terminal and no --yes: the prompt is declined.
    let (success, stdout, stderr) =
        run_gg_with_fake_gh(&repo_path, &fake, &["reconcile", "--discard-pending"]);
    assert!(success, "{stdout}\n{stderr}");
    assert!(stdout.contains("Nothing discarded."), "{stdout}");
    assert_eq!(
        fs::read(&config_path).unwrap(),
        before,
        "a declined discard must leave the config byte-identical"
    );
    let config = read_config(&repo_path);
    assert!(
        !config["stacks"]["feat"]["land_maintenance"]["c-1111111"]["caller_checkout"].is_null(),
        "{config}"
    );
}

/// With an undetermined marker confirmed by --yes, the saved checkout goes
/// with the marker.
#[cfg(unix)]
#[test]
fn test_reconcile_discard_pending_confirmed_drops_caller_checkout() {
    let (_temp_dir, repo_path) = setup_marker_repo();
    let fake = ReconcileFakeGh::new();
    seed_direct_merge_marker(&repo_path);
    seed_unlisted_caller_checkout(&repo_path);

    let (success, stdout, stderr) = run_gg_with_fake_gh(
        &repo_path,
        &fake,
        &["reconcile", "--discard-pending", "--yes"],
    );
    assert!(success, "{stdout}\n{stderr}");
    let config = read_config(&repo_path);
    assert!(crate::helpers::direct_merge_attempt(&config, "feat").is_null());
    assert!(
        config["stacks"]["feat"]["land_maintenance"]
            .as_object()
            .is_none_or(|progress| progress.is_empty()),
        "{config}"
    );
}

/// With no marker to confirm, no prompt is shown, and the saved checkout is
/// dropped without `--yes`.
#[cfg(unix)]
#[test]
fn test_reconcile_discard_pending_nothing_to_confirm_drops_caller_checkout() {
    let (_temp_dir, repo_path) = setup_marker_repo();
    let fake = ReconcileFakeGh::new();
    seed_unlisted_caller_checkout(&repo_path);

    let (success, stdout, stderr) =
        run_gg_with_fake_gh(&repo_path, &fake, &["reconcile", "--discard-pending"]);
    assert!(success, "{stdout}\n{stderr}");
    assert!(!stdout.contains("Nothing discarded."), "{stdout}");
    let config = read_config(&repo_path);
    assert!(
        config["stacks"]["feat"]["land_maintenance"]
            .as_object()
            .is_none_or(|progress| progress.is_empty()),
        "{config}"
    );
}
