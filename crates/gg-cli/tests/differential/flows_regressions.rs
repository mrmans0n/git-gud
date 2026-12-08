//! Flows that reproduce the v0.10.11 audit regressions (`.alas/artifacts/hardening-audit.md`).
//!
//! Each flow runs against the baseline and the candidate; the differences that exist today are
//! recorded in `expected-differences.toml`. Fixing a regression makes its flow match the
//! baseline, which turns the entry stale and forces its removal.

use serde_json::{json, Value};

use crate::harness::{
    candidate_has_test_hooks, native_synced, run_flow, run_flow_with, snapshot, synced_n,
    upper_after_unstack_and_amend_lower, Bin, FakeProvider, Outcome, World,
};

pub const FLOW_NAMES: &[&str] = &[
    "land_without_terminal_fails_clearly",
    "sync_create_rejected_then_retry",
    "sync_after_git_rebase_drop",
    "sync_after_git_rebase_fixup",
    "sync_after_manual_retarget_to_other_branch",
    "sync_upper_after_unstack_and_amend_lower",
    "sync_upper_after_unstack_and_drop_in_lower",
    "sync_noop_base_edit_rejected_by_stack",
    "land_merge_rejected_then_amend_sync_land",
    "land_gitlab_train_request_fails_once",
    "land_all_conflict_then_follow_advice",
    "land_forge_head_has_extra_commit",
    "ls_json_after_plain_rebase_abort",
    "land_above_draft",
    "land_all_without_local_entry_branches",
    "land_all_clean_without_local_entry_branches",
    "land_clean_defers_while_open_review_targets_entry",
    "land_clean_provider_merged_prefix",
    "land_recovery_after_unrelated_branch_moved",
    "undo_rows_after_noop_resync_10",
    "undo_after_remote_deleting_clean",
    "sync_json_shape_on_push_failure",
    "sync_refused_remote_delete",
    "land_single_then_all_clean",
    "land_all_clean_rerun_after_rejected_merge",
    "land_clean_empty_stack_drains_queue",
    "land_gitlab_train_clean",
    "land_gitlab_direct_while_pipeline_runs",
    "land_gitlab_wait_skipped_pipeline",
    "ls_gitlab_ci_status_from_head_pipeline",
    "land_clean_keeps_never_landed_unmapped_entry",
    "land_clean_keeps_amended_earlier_landed_entry",
    "land_twice_then_all_clean",
    "land_all_clean_rerun_after_third_merge_rejected",
    "land_unsynced_amend_then_land_all_clean_keeps_stack",
    "land_all_clean_with_unsynced_amended_middle_entry",
    "land_all_clean_same_run_unsynced_amend_keeps_stack",
    "land_all_clean_from_detached_nav_head",
    "land_native_stack_all_clean",
    "land_native_stack_pending_merge_is_followed",
    "land_native_stack_waits_for_restack",
    "land_native_stack_restack_timeout_then_rerun",
    "land_native_stack_until_does_not_wait_above_range",
    "land_native_stack_single_twice",
    "sync_signed_off_commits_trailers_for_git",
];

pub const STACK: &str = "testuser/feat";

fn synced(w: &World, b: Bin) {
    synced_n(w, b, FakeProvider::GitHub, 4);
}

/// The head branch of PR/MR `number` on the fake forge.
fn head_of(w: &World, number: u64) -> String {
    w.forge()["prs"][number.to_string()]["head"]
        .as_str()
        .unwrap_or_else(|| panic!("PR {number} has no head"))
        .to_string()
}

/// Put a commit on `origin/main` that adds `file`, without touching the local `main` or the
/// checked-out stack, so that a stack commit adding the same file conflicts when rebased.
pub fn push_conflicting_main_commit(w: &World, file: &str) {
    let stack = w.git(&["rev-parse", "--abbrev-ref", "HEAD"]);
    w.git(&["checkout", "-q", "-b", "scratch-main", "main"]);
    w.write(file, "from main\n");
    w.git(&["add", "-A"]);
    w.git(&["commit", "-q", "-m", &format!("Add {file} on main")]);
    w.git(&["push", "-q", "origin", "scratch-main:main"]);
    w.git(&["checkout", "-q", &stack]);
    w.git(&["branch", "-q", "-D", "scratch-main"]);
}

/// Scripted `git rebase -i main` that rewrites the second todo line's verb to `verb`.
fn rebase_second_line(w: &World, verb: &str) {
    let editor = format!("sequence.editor=sed -i.bak '2s/^pick/{verb}/'");
    w.git(&["-c", &editor, "rebase", "-q", "-i", "main"]);
}

#[test]
fn diff_sync_create_rejected_then_retry() {
    run_flow("sync_create_rejected_then_retry", |w, b| {
        w.gg(b, &["co", "feat"]).ok("gg co feat");
        for x in ["a", "b"] {
            w.commit(x, &format!("Add {x}"));
        }
        w.inject_failure(
            "pr create",
            "pull request create failed: GraphQL: Draft pull requests are not supported in this repository. (createPullRequest)",
            1,
            1,
        );
        // The forge definitively rejects the first create.
        let _ = w.gg(b, &["sync", "--json"]);
        let o = w.gg(b, &["sync", "--json"]);
        snapshot(w, &o)
    });
}

#[test]
fn diff_sync_after_git_rebase_drop() {
    run_flow("sync_after_git_rebase_drop", |w, b| {
        synced(w, b);
        rebase_second_line(w, "drop");
        let o = w.gg(b, &["sync", "--json"]);
        snapshot(w, &o)
    });
}

#[test]
fn diff_sync_after_git_rebase_fixup() {
    run_flow("sync_after_git_rebase_fixup", |w, b| {
        synced(w, b);
        rebase_second_line(w, "fixup");
        let o = w.gg(b, &["sync", "--json"]);
        snapshot(w, &o)
    });
}

#[test]
fn diff_sync_after_manual_retarget_to_other_branch() {
    run_flow("sync_after_manual_retarget_to_other_branch", |w, b| {
        synced(w, b);
        // Someone retargets PR 103 to a branch that is not part of the stack.
        w.forge_edit(103, json!({ "base": "develop" }));
        let o = w.gg(b, &["sync", "--json"]);
        snapshot(w, &o)
    });
}

/// Probe s9 V1: unstack at 3, amend the top lower commit and sync the lower stack, then sync the
/// upper stack (which was never synced on its own).
#[test]
fn diff_sync_upper_after_unstack_and_amend_lower() {
    run_flow("sync_upper_after_unstack_and_amend_lower", |w, b| {
        upper_after_unstack_and_amend_lower(w, b);
        let o = w.gg(b, &["sync", "--json"]);
        snapshot(w, &o)
    });
}

/// Probe s9 V2: like V1, but the lower stack loses its second entry with `gg drop`.
#[test]
fn diff_sync_upper_after_unstack_and_drop_in_lower() {
    run_flow("sync_upper_after_unstack_and_drop_in_lower", |w, b| {
        synced(w, b);
        w.gg(b, &["unstack", "-t", "3", "--no-tui", "--json"])
            .ok("gg unstack");
        w.gg(b, &["co", "feat"]).ok("gg co feat");
        w.gg(b, &["drop", "2", "--yes"]).ok("gg drop 2");
        w.gg(b, &["sync", "--json"]).ok("sync lower");
        w.gg(b, &["co", "feat-2"]).ok("gg co feat-2");
        let o = w.gg(b, &["sync", "--json"]);
        snapshot(w, &o)
    });
}

#[test]
fn diff_sync_noop_base_edit_rejected_by_stack() {
    run_flow("sync_noop_base_edit_rejected_by_stack", |w, b| {
        synced(w, b);
        // The forge treats every base edit as invalid once the PRs are part of a GitHub stack.
        w.inject_failure_when(
            "pr edit",
            "--base",
            0,
            "Cannot change the base branch because the pull request is part of a stack",
            1,
            1000,
        );
        w.gg(b, &["mv", "2"]).ok("gg mv 2");
        w.write("b", "b amended\n");
        w.git(&["add", "-A"]);
        w.gg(b, &["sc"]).ok("gg sc");
        let o = w.gg(b, &["sync", "--json"]);
        snapshot(w, &o)
    });
}

#[test]
fn diff_land_merge_rejected_then_amend_sync_land() {
    run_flow("land_merge_rejected_then_amend_sync_land", |w, b| {
        synced(w, b);
        w.inject_failure(
            "pr merge",
            "GraphQL: Required status check \"ci\" is expected. (mergePullRequest)",
            1,
            1,
        );
        let _ = w.gg(b, &["land", "--json"]);
        w.gg(b, &["mv", "1"]).ok("gg mv 1");
        w.write("a", "a amended\n");
        w.git(&["add", "-A"]);
        w.gg(b, &["sc"]).ok("gg sc");
        w.gg(b, &["sync", "--json"]).ok("sync after amend");
        let o = w.gg(b, &["land", "--json"]);
        snapshot(w, &o)
    });
}

#[test]
fn diff_land_gitlab_train_request_fails_once() {
    run_flow_with(
        "land_gitlab_train_request_fails_once",
        FakeProvider::GitLab,
        |w, b| {
            w.forge_setting("merge_trains_enabled", json!(true));
            synced_n(w, b, FakeProvider::GitLab, 1);
            w.inject_failure_when(
                "api",
                "-X POST projects/:id/merge_trains/merge_requests",
                0,
                "glab: 500 Internal Server Error",
                1,
                1,
            );
            let _ = w.gg(b, &["land", "--json"]);
            let o = w.gg(b, &["land", "--json"]);
            snapshot(w, &o)
        },
    );
}

#[test]
fn diff_land_all_conflict_then_follow_advice() {
    run_flow("land_all_conflict_then_follow_advice", |w, b| {
        synced(w, b);
        push_conflicting_main_commit(w, "c");
        let _ = w.gg(b, &["land", "--all", "--json"]);
        // Follow the printed advice: rebase, resolve, continue, sync, land again.
        let rebase = w.gg(b, &["rebase"]);
        let status = w.git(&["status", "--porcelain"]);
        if rebase.code != 0 && (status.contains("UU") || status.contains("AA")) {
            w.write("c", "resolved\n");
            w.git(&["add", "-A"]);
            w.gg(b, &["continue"]).ok("gg continue");
        }
        let _ = w.gg(b, &["sync", "--json"]);
        let o = w.gg(b, &["land", "--all", "--json"]);
        snapshot(w, &o)
    });
}

#[test]
fn diff_land_forge_head_has_extra_commit() {
    run_flow("land_forge_head_has_extra_commit", |w, b| {
        synced(w, b);
        // A reviewer's suggestion commit lands on the first PR's branch on the forge.
        let head = head_of(w, 101);
        let local = w.git(&["rev-parse", &head]);
        w.git(&["checkout", "-q", &head]);
        w.commit("suggestion", "Apply suggestion");
        w.git(&["push", "-q", "origin", &head]);
        w.git(&["checkout", "-q", STACK]);
        w.git(&["branch", "-q", "-f", &head, &local]);
        let o = w.gg(b, &["land", "--json"]);
        snapshot(w, &o)
    });
}

#[test]
fn diff_ls_json_after_plain_rebase_abort() {
    run_flow("ls_json_after_plain_rebase_abort", |w, b| {
        w.gg(b, &["co", "feat"]).ok("gg co feat");
        for x in ["a", "b", "c"] {
            w.commit(x, &format!("Add {x}"));
        }
        push_conflicting_main_commit(w, "b");
        let o = w.gg(b, &["rebase"]);
        assert_ne!(o.code, 0, "rebase must conflict: {}", o.stdout);
        // The user aborts with plain git instead of `gg abort`.
        w.git(&["rebase", "--abort"]);
        let o = w.gg(b, &["ls", "--json"]);
        snapshot(w, &o)
    });
}

#[test]
fn diff_land_above_draft() {
    run_flow("land_above_draft", |w, b| {
        synced(w, b);
        w.forge_edit(102, json!({ "draft": true }));
        let o = w.gg(b, &["land", "--all", "--json"]);
        snapshot(w, &o)
    });
}

#[test]
fn diff_land_all_without_local_entry_branches() {
    run_flow("land_all_without_local_entry_branches", |w, b| {
        synced(w, b);
        for n in 101..=104 {
            let head = head_of(w, n);
            w.git(&["branch", "-q", "-D", &head]);
        }
        let o = w.gg(b, &["land", "--all", "--json"]);
        snapshot(w, &o)
    });
}

#[test]
fn diff_land_all_clean_without_local_entry_branches() {
    run_flow("land_all_clean_without_local_entry_branches", |w, b| {
        synced(w, b);
        for n in 101..=104 {
            let head = head_of(w, n);
            w.git(&["branch", "-q", "-D", &head]);
        }
        let o = w.gg(b, &["land", "--all", "--clean", "--json"]);
        snapshot(w, &o)
    });
}

#[test]
fn diff_land_clean_defers_while_open_review_targets_entry() {
    run_flow(
        "land_clean_defers_while_open_review_targets_entry",
        |w, b| {
            synced_n(w, b, FakeProvider::GitHub, 2);
            // A review from outside the stack targets the first entry's branch.
            let entry = head_of(w, 101);
            w.forge_cli(
                FakeProvider::GitHub,
                &[
                    "pr",
                    "create",
                    "--head",
                    "someone/else",
                    "--base",
                    &entry,
                    "--title",
                    "Other",
                ],
            );
            let land = w.gg(b, &["land", "--all", "--clean", "--json"]);
            assert_eq!(land.code, 0, "gg land --all --clean failed");
            // The candidate keeps the entry branch while the open review targets it.
            let observed = snapshot(w, &land);
            // The outside review is closed, so a later `gg clean` can finish the deletion.
            w.forge_cli(FakeProvider::GitHub, &["pr", "close", "103"]);
            w.gg(b, &["clean", "--all", "--json"]).ok("gg clean");
            // The candidate finishes the queued deletion (v0.10.10 deleted it earlier, under the review).
            assert!(
                b == Bin::Baseline
                    || w.remote_git(&["branch", "--list", &entry])
                        .trim()
                        .is_empty(),
                "entry branch {entry} should be gone after the review was closed"
            );
            observed
        },
    );
}

#[test]
fn diff_land_clean_provider_merged_prefix() {
    run_flow("land_clean_provider_merged_prefix", |w, b| {
        synced(w, b);
        // The first review was merged on the forge (web UI), outside gg.
        w.forge_merge(FakeProvider::GitHub, 101);
        let o = w.gg(b, &["land", "--clean", "--json"]);
        snapshot(w, &o)
    });
}

#[test]
fn diff_land_recovery_after_unrelated_branch_moved() {
    run_flow("land_recovery_after_unrelated_branch_moved", |w, b| {
        synced(w, b);
        w.git(&["branch", "unrelated", "main"]);
        // The first land stops after merging the first PR and rebasing the rest locally.
        w.inject_failure_when(
            "git push",
            "--force",
            0,
            "fatal: simulated push failure",
            1,
            1,
        );
        let _ = w.gg(b, &["land", "--all", "--json"]);
        // An unrelated local branch moves before the rerun.
        w.git(&["checkout", "-q", "unrelated"]);
        w.commit("unrelated-file", "Unrelated work");
        w.git(&["checkout", "-q", STACK]);
        let o = w.gg(b, &["land", "--all", "--json"]);
        snapshot(w, &o)
    });
}

#[test]
fn diff_undo_rows_after_noop_resync_10() {
    run_flow("undo_rows_after_noop_resync_10", |w, b| {
        synced_n(w, b, FakeProvider::GitHub, 10);
        for _ in 0..5 {
            w.gg(b, &["sync", "--json"]).ok("no-op sync");
        }
        let list = w.gg(b, &["undo", "--list", "--json"]).ok("undo --list");
        // Project to stable fields: the rows carry wall-clock timestamps.
        let rows = list.json.as_ref().unwrap()["operations"]
            .as_array()
            .unwrap();
        let o = Outcome {
            json: Some(json!({
                "rows": rows.len(),
                "kinds": rows.iter().map(|r| r["kind"].clone()).collect::<Vec<_>>(),
            })),
            ..list
        };
        snapshot(w, &o)
    });
}

#[test]
fn diff_undo_after_remote_deleting_clean() {
    run_flow("undo_after_remote_deleting_clean", |w, b| {
        synced(w, b);
        for n in 101..=104 {
            w.forge_edit(n, json!({ "state": "MERGED" }));
        }
        w.git(&["checkout", "-q", "main"]);
        w.gg(b, &["clean", "--all", "--json"]).ok("gg clean");
        let undo = w.gg(b, &["undo", "--json"]);
        // Project to stable fields: the records carry wall-clock timestamps.
        let j = undo.json.clone().unwrap_or_default();
        let o = Outcome {
            json: Some(json!({
                "status": j["status"],
                "refusal_reason": j["refusal"]["reason"],
                "undone_kind": j["undone"]["kind"],
            })),
            ..undo
        };
        snapshot(w, &o)
    });
}

#[test]
fn diff_sync_json_shape_on_push_failure() {
    run_flow("sync_json_shape_on_push_failure", |w, b| {
        w.gg(b, &["co", "feat"]).ok("gg co feat");
        for x in ["a", "b", "c"] {
            w.commit(x, &format!("Add {x}"));
        }
        // The push of the third entry fails.
        w.inject_failure_when(
            "git push",
            "--force",
            2,
            "fatal: unable to access remote: simulated push failure",
            1,
            1,
        );
        let o: Outcome = w.gg(b, &["sync", "--json"]);
        snapshot(w, &o)
    });
}

/// The queued deletion of `branch` in the repo's config, as `pending` or
/// `deleting`, whichever schema stored it (v0.10.13's
/// `pending_remote_branch_deletions` or the remote change journal).
fn deletion_state(w: &World, branch: &str) -> Value {
    let config: Value =
        serde_json::from_slice(&std::fs::read(w.repo.join(".git/gg/config.json")).unwrap())
            .unwrap();
    let legacy = config["pending_remote_branch_deletions"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|d| d["branch"] == branch)
        .map(|d| d["state"].clone());
    let journal = config["pending_remote_changes"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|c| c["kind"] == "remote_deletion" && c["id"] == branch)
        .map(|c| {
            json!(if c["state"] == "attempted" {
                "deleting"
            } else {
                "pending"
            })
        });
    legacy.or(journal).unwrap_or(Value::Null)
}

#[test]
fn diff_sync_refused_remote_delete() {
    run_flow("sync_refused_remote_delete", |w, b| {
        synced_n(w, b, FakeProvider::GitHub, 3);
        let dropped = head_of(w, 103);
        w.gg(b, &["drop", "3", "--yes"]).ok("gg drop");
        // The server refuses every branch deletion.
        w.remote_git(&["config", "receive.denyDeletes", "true"]);
        let sync = w.gg(b, &["sync", "--json"]);
        let text = format!("{}{}", sync.stdout, sync.stderr);
        let o = Outcome {
            json: Some(json!({
                "uncertain": text.contains("uncertain outcome"),
                "rejected": text.contains("was rejected by the provider"),
                "deletion_state": deletion_state(w, &dropped),
            })),
            ..sync
        };
        snapshot(w, &o)
    });
}

/// The repo's config file as JSON.
fn config_json(w: &World) -> Value {
    serde_json::from_slice(&std::fs::read(w.repo.join(".git/gg/config.json")).unwrap()).unwrap()
}

/// `o` with its JSON extended by what cleanup leaves behind: whether the stack's
/// config is still there and which remote branch deletions are still queued
/// (either schema).
fn with_cleanup_state(w: &World, o: Outcome) -> Outcome {
    let config = config_json(w);
    let mut queued: Vec<Value> = ["pending_remote_branch_deletions", "pending_remote_changes"]
        .iter()
        .flat_map(|key| config[*key].as_array().cloned().unwrap_or_default())
        .filter(|d| d.get("kind").is_none_or(|k| k == "remote_deletion"))
        .map(|d| {
            d.get("branch")
                .or(d.get("id"))
                .cloned()
                .unwrap_or(Value::Null)
        })
        .collect();
    queued.sort_by_key(|b| b.to_string());
    let json = json!({
        "land": o.json.clone().unwrap_or(Value::Null),
        "stack_kept": config["stacks"].get("feat").is_some(),
        "queued_deletions": queued,
    });
    Outcome {
        json: Some(json),
        ..o
    }
}

/// The candidate's end state after a finished `land --clean`: only `main` on the
/// remote, no `feat` stack config and no queued deletions.
fn assert_cleaned(w: &World, b: Bin, o: &Outcome) {
    if b == Bin::Baseline {
        return;
    }
    let j = o.json.as_ref().unwrap();
    assert_eq!(
        j["land"]["land"]["cleaned"],
        json!(true),
        "not cleaned: {j}"
    );
    assert_eq!(j["stack_kept"], json!(false), "stack config kept: {j}");
    assert_eq!(
        j["queued_deletions"],
        json!([]),
        "deletions still queued: {j}"
    );
    let heads = w.remote_git(&["for-each-ref", "--format=%(refname)", "refs/heads"]);
    assert_eq!(
        heads.trim(),
        "refs/heads/main",
        "remote branches left: {heads}"
    );
}

#[test]
fn diff_land_single_then_all_clean() {
    run_flow("land_single_then_all_clean", |w, b| {
        synced_n(w, b, FakeProvider::GitHub, 2);
        w.gg(b, &["land", "--json"]).ok("gg land (merges 101)");
        let o = with_cleanup_state(w, w.gg(b, &["land", "--all", "--clean", "--json"]));
        assert_cleaned(w, b, &o);
        snapshot(w, &o)
    });
}

#[test]
fn diff_land_all_clean_rerun_after_rejected_merge() {
    run_flow("land_all_clean_rerun_after_rejected_merge", |w, b| {
        synced_n(w, b, FakeProvider::GitHub, 2);
        w.inject_failure_when(
            "pr merge",
            "102",
            0,
            "GraphQL: Required status check \"ci\" is expected. (mergePullRequest)",
            1,
            1,
        );
        let first = w.gg(b, &["land", "--all", "--clean"]);
        assert_eq!(first.code, 1, "the rejected merge must fail the first land");
        let o = with_cleanup_state(w, w.gg(b, &["land", "--all", "--clean", "--json"]));
        assert_cleaned(w, b, &o);
        snapshot(w, &o)
    });
}

#[test]
fn diff_land_clean_empty_stack_drains_queue() {
    run_flow("land_clean_empty_stack_drains_queue", |w, b| {
        synced_n(w, b, FakeProvider::GitHub, 2);
        // A review from outside the stack targets the second entry's branch, so its
        // deletion is deferred and the stack is kept.
        let entry = head_of(w, 102);
        w.forge_cli(
            FakeProvider::GitHub,
            &[
                "pr",
                "create",
                "--head",
                "someone/else",
                "--base",
                &entry,
                "--title",
                "Other",
            ],
        );
        w.gg(b, &["land", "--all", "--clean", "--json"])
            .ok("gg land --all --clean (deferred)");
        if b == Bin::Candidate {
            // The setup reached an empty stack with one queued land deletion.
            let log = w.git(&["log", "--oneline", &format!("main..{STACK}")]);
            assert!(log.trim().is_empty(), "stack not empty: {log}");
            let state = with_cleanup_state(
                w,
                Outcome {
                    json: None,
                    ..w.gg(b, &["ls", "--json"])
                },
            );
            let j = state.json.unwrap();
            assert_eq!(j["stack_kept"], json!(true), "{j}");
            assert_eq!(j["queued_deletions"], json!([entry]), "{j}");
        }
        w.forge_cli(FakeProvider::GitHub, &["pr", "close", "103"]);
        let o = with_cleanup_state(w, w.gg(b, &["land", "--all", "--clean", "--json"]));
        assert_cleaned(w, b, &o);
        snapshot(w, &o)
    });
}

#[test]
fn diff_land_gitlab_train_clean() {
    run_flow_with("land_gitlab_train_clean", FakeProvider::GitLab, |w, b| {
        w.forge_setting("merge_trains_enabled", json!(true));
        synced_n(w, b, FakeProvider::GitLab, 2);
        // Each run lands one MR. v0.10.10's second run fails (MR 102 still
        // targets the merged entry branch), so only the candidate must succeed.
        for _ in 0..2 {
            let o = w.gg(b, &["land", "--all", "--clean", "--json"]);
            if b == Bin::Candidate {
                o.ok("train land");
            }
        }
        let o = with_cleanup_state(w, w.gg(b, &["land", "--all", "--clean", "--json"]));
        assert_cleaned(w, b, &o);
        snapshot(w, &o)
    });
}

/// A GitLab direct merge (no `--wait`, no merge trains) while the MR's
/// pipeline is still running. glab's `mr merge` turns on auto-merge when the MR
/// has a pipeline, so the baseline left MR !101 open and queued yet reported it
/// merged. The candidate asks GitLab to merge it now, and GitLab merges.
#[test]
fn diff_land_gitlab_direct_while_pipeline_runs() {
    run_flow_with(
        "land_gitlab_direct_while_pipeline_runs",
        FakeProvider::GitLab,
        |w, b| {
            w.forge_setting("ci_status", json!("running"));
            synced_n(w, b, FakeProvider::GitLab, 1);
            let o = w.gg(b, &["land", "--json"]);
            snapshot(w, &o)
        },
    );
}

/// A GitLab MR whose pipeline GitLab skipped (no job ran). `gg land --wait`
/// read the skipped pipeline as unknown and polled until its timeout; it now
/// counts it as finished and merges. A one-minute timeout keeps the baseline's
/// wait short.
#[test]
fn diff_land_gitlab_wait_skipped_pipeline() {
    run_flow_with(
        "land_gitlab_wait_skipped_pipeline",
        FakeProvider::GitLab,
        |w, b| {
            w.forge_setting("ci_status", json!("skipped"));
            synced_n(w, b, FakeProvider::GitLab, 1);
            let path = w.repo.join(".git/gg/config.json");
            let mut config = config_json(w);
            config["defaults"]["land_wait_timeout_minutes"] = json!(1);
            std::fs::write(&path, serde_json::to_vec_pretty(&config).unwrap()).unwrap();
            let mut o = w.gg(b, &["land", "--wait", "--json"]);
            if b == Bin::Candidate {
                o = o.ok("land --wait on a skipped pipeline");
            }
            snapshot(w, &o)
        },
    );
}

/// A GitLab MR whose head pipeline is still running while GitLab's older `pipeline` field, which
/// `glab mr view` also reports, names a pipeline that passed. `gg ls --json` read any passed
/// pipeline in the response as the MR's CI status; it now reads the head pipeline only.
#[test]
fn diff_ls_gitlab_ci_status_from_head_pipeline() {
    run_flow_with(
        "ls_gitlab_ci_status_from_head_pipeline",
        FakeProvider::GitLab,
        |w, b| {
            w.forge_setting("ci_status", json!("running"));
            w.forge_setting("older_pipeline_status", json!("success"));
            synced_n(w, b, FakeProvider::GitLab, 1);
            let o = w.gg(b, &["ls", "--json"]);
            snapshot(w, &o)
        },
    );
}

/// Review Focus 3: an unmapped entry gg never landed is not "landed earlier".
#[test]
fn diff_land_clean_keeps_never_landed_unmapped_entry() {
    run_flow("land_clean_keeps_never_landed_unmapped_entry", |w, b| {
        synced_n(w, b, FakeProvider::GitHub, 2);
        // Insert a new commit at the bottom of the stack with plain git.
        let editor = w.home.join("insert-bottom.sh");
        std::fs::write(
            &editor,
            "#!/bin/sh\n{ echo 'exec echo z > z && git add z && git commit -q -m \"Add z\" -m \"GG-ID: c-0000aaa\"'; cat \"$1\"; } > \"$1.new\" && mv \"$1.new\" \"$1\"\n",
        )
        .unwrap();
        let editor = format!("sequence.editor=sh {}", editor.display());
        w.git(&["-c", &editor, "rebase", "-q", "-i", "main"]);
        w.forge_merge(FakeProvider::GitHub, 101);
        w.forge_merge(FakeProvider::GitHub, 102);
        let o = with_cleanup_state(w, w.gg(b, &["land", "--all", "--clean", "--json"]));
        let j = o.json.as_ref().unwrap();
        assert_eq!(o.code, 0, "land failed: {j}");
        assert_eq!(j["land"]["land"]["error"], Value::Null, "{j}");
        let landed: Vec<_> = j["land"]["land"]["landed"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| (e["pr_number"].clone(), e["action"].clone()))
            .collect();
        assert_eq!(
            landed,
            vec![
                (json!(101), json!("already_merged")),
                (json!(102), json!("already_merged"))
            ],
            "{j}"
        );
        assert_eq!(j["land"]["land"]["cleaned"], json!(false), "cleaned: {j}");
        assert_eq!(j["stack_kept"], json!(true), "stack config removed: {j}");
        let log = w.git(&["log", "--format=%s", &format!("main..{STACK}")]);
        assert!(
            log.lines().any(|s| s == "Add z"),
            "inserted commit lost: {log}"
        );
        snapshot(w, &o)
    });
}

/// An entry landed earlier and then amended locally holds unlanded work, so it is
/// not "landed earlier" and `land --clean` keeps the stack.
#[test]
fn diff_land_clean_keeps_amended_earlier_landed_entry() {
    run_flow("land_clean_keeps_amended_earlier_landed_entry", |w, b| {
        synced_n(w, b, FakeProvider::GitHub, 2);
        w.gg(b, &["land", "--json"]).ok("gg land (merges 101)");
        // Amend the landed bottom entry; `gg sc` keeps its GG-ID trailer.
        w.gg(b, &["mv", "1"]).ok("gg mv 1");
        w.write("a", "a amended\n");
        w.git(&["add", "-A"]);
        w.gg(b, &["sc"]).ok("gg sc");
        w.gg(b, &["last"]).ok("gg last");
        let o = with_cleanup_state(w, w.gg(b, &["land", "--all", "--clean", "--json"]));
        let j = o.json.as_ref().unwrap();
        assert_eq!(o.code, 0, "land failed: {j}");
        assert_eq!(j["land"]["land"]["cleaned"], json!(false), "cleaned: {j}");
        assert_eq!(j["stack_kept"], json!(true), "stack config removed: {j}");
        let a = w.git(&["show", &format!("{STACK}:a")]);
        assert_eq!(a.trim(), "a amended", "amendment lost from {STACK}");
        let log = w.git(&["log", "--format=%s", &format!("main..{STACK}")]);
        assert!(
            log.lines().any(|s| s == "Add a"),
            "amended commit lost: {log}"
        );
        snapshot(w, &o)
    });
}

/// Two plain `gg land` runs merge #101 and #102, then `land --all --clean`
/// merges #103 and cleans up: the earlier-landed entries are still at their
/// merged heads.
#[test]
fn diff_land_twice_then_all_clean() {
    run_flow("land_twice_then_all_clean", |w, b| {
        synced_n(w, b, FakeProvider::GitHub, 3);
        w.gg(b, &["land", "--json"]).ok("gg land (merges 101)");
        w.gg(b, &["land", "--json"]).ok("gg land (merges 102)");
        let o = with_cleanup_state(w, w.gg(b, &["land", "--all", "--clean", "--json"]));
        assert_cleaned(w, b, &o);
        snapshot(w, &o)
    });
}

/// In a three-entry stack the forge rejects #103's merge once, so the first
/// `land --all --clean` merges #101 and #102 and exits 1. Land maintenance
/// rebased #102's entry branch from its stack commit before merging it, so its
/// land deletion is at the rebased merged head. Because land's own rebase
/// chain ends exactly at that head, the deletion also records the stack commit
/// the chain started from (`landed_entry_oid`), which is still the local
/// commit. The rerun merges #103, counts #101 and #102 as landed earlier and
/// cleans (approved by the owner on 2026-12-04 as an extension of PR 2's
/// `land --clean` fix; formerly limitation R16).
#[test]
fn diff_land_all_clean_rerun_after_third_merge_rejected() {
    run_flow("land_all_clean_rerun_after_third_merge_rejected", |w, b| {
        synced_n(w, b, FakeProvider::GitHub, 3);
        w.inject_failure_when(
            "pr merge",
            "103",
            0,
            "GraphQL: Required status check \"ci\" is expected. (mergePullRequest)",
            1,
            1,
        );
        let first = w.gg(b, &["land", "--all", "--clean"]);
        assert_eq!(first.code, 1, "the rejected merge must fail the first land");
        let state = |n: u64| w.forge()["prs"][n.to_string()]["state"].clone();
        assert_eq!(state(101), json!("MERGED"), "{}", w.forge());
        assert_eq!(state(102), json!("MERGED"), "{}", w.forge());
        assert_eq!(state(103), json!("OPEN"), "{}", w.forge());
        let o = with_cleanup_state(w, w.gg(b, &["land", "--all", "--clean", "--json"]));
        assert_eq!(state(103), json!("MERGED"), "{}", w.forge());
        if b == Bin::Candidate {
            let j = o.json.as_ref().unwrap();
            assert_eq!(o.code, 0, "land failed: {j}");
        }
        assert_cleaned(w, b, &o);
        snapshot(w, &o)
    });
}

/// The bottom entry is amended locally and never synced, then a plain `gg land`
/// merges #101 at its forge head (the old commit) and `land --all --clean`
/// merges #102. Land never rebased #101's branch, so nothing proves the
/// amended commit landed: both versions keep the stack and the amendment.
#[test]
fn diff_land_unsynced_amend_then_land_all_clean_keeps_stack() {
    run_flow(
        "land_unsynced_amend_then_land_all_clean_keeps_stack",
        |w, b| {
            synced_n(w, b, FakeProvider::GitHub, 2);
            // Amend the bottom entry without syncing; `gg sc` keeps its GG-ID.
            w.gg(b, &["mv", "1"]).ok("gg mv 1");
            w.write("a", "a amended\n");
            w.git(&["add", "-A"]);
            w.gg(b, &["sc"]).ok("gg sc");
            w.gg(b, &["last"]).ok("gg last");
            w.gg(b, &["land", "--json"]).ok("gg land (merges 101)");
            let o = with_cleanup_state(w, w.gg(b, &["land", "--all", "--clean", "--json"]));
            let j = o.json.as_ref().unwrap();
            assert_eq!(o.code, 0, "land failed: {j}");
            assert_eq!(j["land"]["land"]["cleaned"], json!(false), "cleaned: {j}");
            assert_eq!(j["stack_kept"], json!(true), "stack config removed: {j}");
            let a = w.git(&["show", &format!("{STACK}:a")]);
            assert_eq!(a.trim(), "a amended", "amendment lost from {STACK}");
            snapshot(w, &o)
        },
    );
}

/// The candidate's end state after `land --clean` kept the stack because its
/// rebase onto the base could not empty it: exit 0, `cleaned: false`, the
/// stack and its land deletions kept, the warning in `warnings`, no rebase in
/// progress, HEAD and the stack branch where they were before the run, and
/// the unsynced amendment of `b` still on the stack branch.
fn assert_kept_with_amendment(w: &World, b: Bin, o: &Outcome, tip_before: &str) {
    if b == Bin::Baseline {
        return;
    }
    let j = o.json.as_ref().unwrap();
    assert_eq!(o.code, 0, "land failed: {j}");
    assert_eq!(j["land"]["land"]["cleaned"], json!(false), "cleaned: {j}");
    assert_eq!(j["stack_kept"], json!(true), "stack config removed: {j}");
    assert_ne!(
        j["queued_deletions"],
        json!([]),
        "land deletions drained: {j}"
    );
    let warning = "Kept stack feat: rebasing it onto origin/main stopped on a conflict, so the rebase was aborted. Its land deletions stay queued; sync or drop the remaining commits, then run `gg clean`.";
    assert!(
        j["land"]["land"]["warnings"]
            .as_array()
            .is_some_and(|warnings| warnings.iter().any(|w| w == warning)),
        "warning missing: {j}"
    );
    let git_dir = w.git(&["rev-parse", "--git-dir"]);
    let git_dir = w.repo.join(git_dir.trim());
    assert!(
        !git_dir.join("rebase-merge").exists() && !git_dir.join("rebase-apply").exists(),
        "a rebase is left in progress"
    );
    assert_eq!(
        w.git(&["symbolic-ref", "HEAD"]).trim(),
        format!("refs/heads/{STACK}")
    );
    assert_eq!(
        w.git(&["rev-parse", STACK]).trim(),
        tip_before,
        "stack branch moved"
    );
    assert_eq!(
        w.git(&["status", "--porcelain"]).trim(),
        "",
        "working tree changed"
    );
    let amended = w.git(&["show", &format!("{STACK}:b")]);
    assert_eq!(amended.trim(), "b amended", "amendment lost from {STACK}");
}

/// Amend the middle of three synced entries without syncing, then return to
/// the top. The amendment of `b` conflicts with the `b` that lands on main.
fn amend_middle_entry_unsynced(w: &World, b: Bin) {
    w.gg(b, &["mv", "2"]).ok("gg mv 2");
    w.write("b", "b amended\n");
    w.git(&["add", "-A"]);
    w.gg(b, &["sc"]).ok("gg sc");
    w.gg(b, &["last"]).ok("gg last");
}

/// #101 lands first; then the middle entry is amended and never synced, and
/// `land --all --clean` merges #102 (at its old forge head) and #103. Cleanup
/// is due, but rebasing the stack onto main stops on the amendment, so the
/// candidate aborts that rebase and keeps the stack, the amendment and the
/// land deletions. v0.10.10 kept the stack because it did not count #101.
#[test]
fn diff_land_all_clean_with_unsynced_amended_middle_entry() {
    run_flow(
        "land_all_clean_with_unsynced_amended_middle_entry",
        |w, b| {
            synced_n(w, b, FakeProvider::GitHub, 3);
            amend_middle_entry_unsynced(w, b);
            w.gg(b, &["land", "--json"]).ok("gg land (merges 101)");
            let tip_before = w.git(&["rev-parse", STACK]).trim().to_string();
            let o = with_cleanup_state(w, w.gg(b, &["land", "--all", "--clean", "--json"]));
            assert_kept_with_amendment(w, b, &o, &tip_before);
            snapshot(w, &o)
        },
    );
}

/// The middle entry is amended and never synced, and one `land --all --clean`
/// merges all three entries at their forge heads. Rebasing the stack onto main
/// then stops on the amendment: the candidate aborts that rebase and keeps the
/// stack and the amendment, where v0.10.10 removed both (owner-approved
/// 2026-12-05).
#[test]
fn diff_land_all_clean_same_run_unsynced_amend_keeps_stack() {
    run_flow(
        "land_all_clean_same_run_unsynced_amend_keeps_stack",
        |w, b| {
            synced_n(w, b, FakeProvider::GitHub, 3);
            amend_middle_entry_unsynced(w, b);
            let tip_before = w.git(&["rev-parse", STACK]).trim().to_string();
            let o = with_cleanup_state(w, w.gg(b, &["land", "--all", "--clean", "--json"]));
            assert_kept_with_amendment(w, b, &o, &tip_before);
            snapshot(w, &o)
        },
    );
}

/// `land --all --clean` from the detached HEAD that `gg mv 2` leaves. Cleanup
/// checks out the stack branch before its rebase, so the candidate counts the
/// commits of the rebased stack branch and cleans exactly as from the
/// attached stack branch, leaving HEAD on main. Before this fix it rebased
/// the detached HEAD, counted the unmoved stack branch and falsely kept the
/// stack. v0.10.10 fails earlier: not a stack branch.
#[test]
fn diff_land_all_clean_from_detached_nav_head() {
    run_flow("land_all_clean_from_detached_nav_head", |w, b| {
        synced_n(w, b, FakeProvider::GitHub, 2);
        w.gg(b, &["mv", "2"]).ok("gg mv 2");
        let o = with_cleanup_state(w, w.gg(b, &["land", "--all", "--clean", "--json"]));
        if b == Bin::Candidate {
            let j = o.json.as_ref().unwrap();
            assert_eq!(o.code, 0, "land failed: {j}");
            assert_eq!(j["land"]["land"]["warnings"], json!([]), "warnings: {j}");
            assert_eq!(w.git(&["symbolic-ref", "HEAD"]).trim(), "refs/heads/main");
        }
        assert_cleaned(w, b, &o);
        snapshot(w, &o)
    });
}

/// `gg push`es the git shim recorded so far.
fn recorded_pushes(w: &World) -> usize {
    std::fs::read_to_string(w.state.join("git-log"))
        .unwrap_or_default()
        .lines()
        .count()
}

fn assert_merged_once(w: &World, numbers: &[u64]) {
    let forge = w.forge();
    for n in numbers {
        let key = n.to_string();
        assert_eq!(forge["prs"][&key]["state"], json!("MERGED"), "{forge}");
        assert_eq!(
            forge["merges"][&key],
            json!(1),
            "merged more than once: {forge}"
        );
    }
}

/// A GitHub native stack: GitHub refuses `gh pr merge` and base edits on its
/// PRs, merges them only through the asynchronous merge endpoint, and itself
/// retargets and restacks the PRs above a merged one. The candidate merges all
/// three through that endpoint, lets GitHub restack (no retarget, no push) and
/// cleans; v0.10.10 cannot merge a stacked PR.
#[test]
fn diff_land_native_stack_all_clean() {
    run_flow("land_native_stack_all_clean", |w, b| {
        native_synced(w, b, 3);
        let pushes = recorded_pushes(w);
        w.provider_calls();
        let o = with_cleanup_state(w, w.gg(b, &["land", "--all", "--clean", "--json"]));
        if b == Bin::Candidate {
            let j = o.json.as_ref().unwrap();
            assert_eq!(o.code, 0, "land failed: {j}\nstderr: {}", o.stderr);
            assert_eq!(j["land"]["land"]["error"], Value::Null, "{j}");
            assert_merged_once(w, &[101, 102, 103]);
            assert_cleaned(w, b, &o);
            let calls = w.provider_calls();
            assert!(
                !calls.iter().any(|c| c.starts_with("pr edit")),
                "land retargeted a stacked PR: {calls:?}"
            );
            // Only the three branch deletions: GitHub restacked the branches.
            let pushed = std::fs::read_to_string(w.state.join("git-log")).unwrap();
            let pushed: Vec<&str> = pushed.lines().skip(pushes).collect();
            assert!(
                pushed
                    .iter()
                    .all(|l| l.contains("--delete") || l.contains(" :")),
                "land pushed a branch GitHub restacks: {pushed:?}"
            );
        }
        snapshot(w, &o)
    });
}

/// GitHub keeps the first asynchronous merge pending past gg's poll budget, so
/// the first `land --all --clean` stops with #101 still open. The rerun's
/// merge request gets GitHub's 409 with the pending request's id, follows that
/// request instead of starting a second merge, and lands and cleans the stack.
#[test]
fn diff_land_native_stack_pending_merge_is_followed() {
    run_flow("land_native_stack_pending_merge_is_followed", |w, b| {
        native_synced(w, b, 2);
        w.forge_setting("merge_async_pending_reads", json!(2));
        // The poll budget override is a debug-only hook; a release candidate
        // waits out the pending reads in one run.
        if b == Bin::Candidate && candidate_has_test_hooks() {
            let first = w.gg_env(
                b,
                &["land", "--all", "--clean", "--json"],
                &[("GG_TEST_MERGE_ASYNC_POLLS", "1")],
            );
            let error = &first.json.as_ref().expect("land --json")["land"]["error"];
            assert_eq!(
                error.as_str(),
                Some("GitHub is still merging PR #101; run `gg land` again — gg follows the pending merge request and does not start a second merge"),
                "stdout: {}\nstderr: {}",
                first.stdout,
                first.stderr
            );
            assert_eq!(w.forge()["prs"]["101"]["state"], json!("OPEN"));
            assert_eq!(w.forge()["async"]["101"]["status"], json!("pending"));
        }
        let o = with_cleanup_state(
            w,
            w.gg_env(
                b,
                &["land", "--all", "--clean", "--json"],
                &[("GG_TEST_MERGE_ASYNC_POLLS", "5")],
            ),
        );
        if b == Bin::Candidate {
            let j = o.json.as_ref().unwrap();
            assert_eq!(o.code, 0, "land failed: {j}\nstderr: {}", o.stderr);
            assert_eq!(j["land"]["land"]["error"], Value::Null, "{j}");
            assert_merged_once(w, &[101, 102]);
            assert_cleaned(w, b, &o);
        }
        snapshot(w, &o)
    });
}

/// Debug-only override of the restack wait's poll count (no delay between polls).
const RESTACK_POLLS: &str = "GG_TEST_NATIVE_RESTACK_POLLS";

fn state_of(w: &World, n: u64) -> Value {
    w.forge()["prs"][n.to_string()]["state"].clone()
}

fn assert_never_merged(w: &World, n: u64) {
    let forge = w.forge();
    assert_eq!(
        forge["prs"][n.to_string()]["state"],
        json!("OPEN"),
        "{forge}"
    );
    assert_eq!(forge["merges"][n.to_string()], Value::Null, "{forge}");
}

/// GitHub retargets each restacked PR only after a few reads of it, so land
/// really polls before landing the next PR; every PR still merges once.
#[test]
fn diff_land_native_stack_waits_for_restack() {
    run_flow("land_native_stack_waits_for_restack", |w, b| {
        native_synced(w, b, 3);
        w.forge_setting("restack_reads", json!(3));
        let o = with_cleanup_state(
            w,
            w.gg_env(
                b,
                &["land", "--all", "--clean", "--json"],
                &[(RESTACK_POLLS, "10")],
            ),
        );
        if b == Bin::Candidate {
            let j = o.json.as_ref().unwrap();
            assert_eq!(o.code, 0, "land failed: {j}\nstderr: {}", o.stderr);
            assert_eq!(j["land"]["land"]["error"], Value::Null, "{j}");
            assert_merged_once(w, &[101, 102, 103]);
            assert_cleaned(w, b, &o);
        }
        snapshot(w, &o)
    });
}

/// GitHub is slow to retarget #102 after #101 merged: land gives up with an
/// ordinary error that names the PR and changed nothing on it. #101's merge is
/// already recorded, so the rerun waits again, lands #102 and cleans.
#[test]
fn diff_land_native_stack_restack_timeout_then_rerun() {
    run_flow("land_native_stack_restack_timeout_then_rerun", |w, b| {
        native_synced(w, b, 2);
        w.forge_setting("restack_reads", json!(8));
        // The poll-count override is a debug-only hook; a release candidate
        // waits out the delay in one run.
        if b == Bin::Candidate && candidate_has_test_hooks() {
            let first = w.gg_env(
                b,
                &["land", "--all", "--clean", "--json"],
                &[(RESTACK_POLLS, "2")],
            );
            let stderr = &first.stderr;
            assert_ne!(first.code, 0, "stdout: {}\nstderr: {stderr}", first.stdout);
            assert!(
                format!("{}{stderr}", first.stdout).contains(
                    "GitHub has not yet retargeted PR #102 of the native stack to 'main'; gg changed nothing on it. Run `gg land` again once GitHub has restacked it."
                ),
                "stdout: {}\nstderr: {stderr}",
                first.stdout
            );
            assert_merged_once(w, &[101]);
            assert_never_merged(w, 102);
        }
        let o = with_cleanup_state(
            w,
            w.gg_env(
                b,
                &["land", "--all", "--clean", "--json"],
                &[(RESTACK_POLLS, "20")],
            ),
        );
        if b == Bin::Candidate {
            let j = o.json.as_ref().unwrap();
            assert_eq!(o.code, 0, "land failed: {j}\nstderr: {}", o.stderr);
            assert_eq!(j["land"]["land"]["error"], Value::Null, "{j}");
            assert_merged_once(w, &[101, 102]);
            assert_cleaned(w, b, &o);
        }
        snapshot(w, &o)
    });
}

/// `land --until 2` lands #101 and #102 and stops: it never waits for GitHub to
/// retarget #103 (here, it never would), which it does not land.
#[test]
fn diff_land_native_stack_until_does_not_wait_above_range() {
    run_flow(
        "land_native_stack_until_does_not_wait_above_range",
        |w, b| {
            native_synced(w, b, 3);
            w.forge_setting("restack_reads", json!({ "102": 2, "103": 100000 }));
            let o = w.gg_env(
                b,
                &["land", "--until", "2", "--json"],
                &[(RESTACK_POLLS, "10")],
            );
            if b == Bin::Candidate {
                let j = o.json.as_ref().unwrap();
                assert_eq!(o.code, 0, "land failed: {j}\nstderr: {}", o.stderr);
                assert_eq!(j["land"]["error"], Value::Null, "{j}");
                assert_merged_once(w, &[101, 102]);
                assert_never_merged(w, 103);
            }
            snapshot(w, &o)
        },
    );
}

/// Two plain `gg land` runs each land one PR; neither waits for (or fails on)
/// a PR it does not land. The second waits for GitHub to retarget #102.
#[test]
fn diff_land_native_stack_single_twice() {
    run_flow("land_native_stack_single_twice", |w, b| {
        native_synced(w, b, 3);
        w.forge_setting("restack_reads", json!(3));
        let first = w.gg_env(b, &["land", "--json"], &[(RESTACK_POLLS, "10")]);
        if b == Bin::Candidate {
            let j = first.json.as_ref().unwrap();
            assert_eq!(first.code, 0, "first land failed: {j}");
            assert_eq!(j["land"]["error"], Value::Null, "{j}");
            assert_merged_once(w, &[101]);
            assert_eq!(state_of(w, 102), json!("OPEN"));
        }
        let o = w.gg_env(b, &["land", "--json"], &[(RESTACK_POLLS, "10")]);
        if b == Bin::Candidate {
            let j = o.json.as_ref().unwrap();
            assert_eq!(o.code, 0, "second land failed: {j}\nstderr: {}", o.stderr);
            assert_eq!(j["land"]["error"], Value::Null, "{j}");
            assert_merged_once(w, &[101, 102]);
            assert_never_merged(w, 103);
        }
        snapshot(w, &o)
    });
}

/// Self-test of the fake: like GitHub, a merge-async request for a PR merges
/// every open PR below it in the native stack, so a land that skipped its base
/// check would show extra merges in the flows' merge counts.
#[test]
fn fake_native_merge_async_merges_the_open_prs_below() {
    let w = World::new(FakeProvider::GitHub);
    w.forge_setting("native_stacks", json!(true));
    let gh = |args: &[&str]| w.forge_cli(FakeProvider::GitHub, args);
    let mut base = "main".to_string();
    for x in ["a", "b"] {
        w.git(&["checkout", "-q", "-b", x]);
        w.commit(x, &format!("Add {x}"));
        w.git(&["push", "-q", "origin", x]);
        gh(&["pr", "create", "--head", x, "--base", &base, "--title", x]);
        base = x.to_string();
    }
    let head = w.remote_git(&["rev-parse", "refs/heads/b"]);
    let put = gh(&[
        "api",
        "-X",
        "PUT",
        "repos/{owner}/{repo}/pulls/102/merge-async",
        "-f",
        &format!("sha={head}"),
        "-f",
        "merge_method=squash",
    ]);
    assert!(put.contains("\"pending\""), "{put}");
    let forge = w.forge();
    assert_eq!(forge["merges"], json!({ "101": 1, "102": 1 }), "{forge}");
    // A pending request answers a second PUT with GitHub's 409 body.
    w.forge_setting("merge_async_pending_reads", json!(1));
    w.git(&["checkout", "-q", "-b", "c"]);
    w.commit("c", "Add c");
    w.git(&["push", "-q", "origin", "c"]);
    gh(&[
        "pr", "create", "--head", "c", "--base", "main", "--title", "c",
    ]);
    let c = w.remote_git(&["rev-parse", "refs/heads/c"]);
    let put = [
        "api",
        "-X",
        "PUT",
        "repos/{owner}/{repo}/pulls/103/merge-async",
        "-f",
        &format!("sha={c}"),
        "-f",
        "merge_method=squash",
    ];
    gh(&put);
    let out = std::process::Command::new(w.root.path().join("bin/gh"))
        .args(put)
        .current_dir(&w.repo)
        .env("FAKE_FORGE_STATE", &w.state)
        .env("FAKE_FORGE_REMOTE", &w.remote)
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("(HTTP 409)"));
    let body: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        body,
        json!({"status": "pending", "details": {
            "message": "A merge request already exists for this pull request.",
            "uuid": body["details"]["uuid"], "merge_method": "squash", "merge_action": "default",
            "expected_head_sha": c, "bypass_rules": false}})
    );
}

/// A plain `gg land` (one PR, no `--all`/`--json`/`--wait`) asks for
/// confirmation. Without a terminal it must fail clearly instead of silently
/// answering "no" and exiting 0 with nothing merged.
#[test]
fn diff_land_without_terminal_fails_clearly() {
    run_flow("land_without_terminal_fails_clearly", |w, b| {
        synced_n(w, b, FakeProvider::GitHub, 2);
        let o = w.gg(b, &["land"]);
        let merged = w.forge()["prs"]
            .as_object()
            .unwrap()
            .values()
            .filter(|p| p["state"] == "MERGED")
            .count();
        assert_eq!(merged, 0, "nothing may be merged without confirmation");
        if b == Bin::Candidate {
            assert_eq!(o.code, 1, "stdout: {}\nstderr: {}", o.stdout, o.stderr);
            let text = format!("{}{}", o.stdout, o.stderr);
            assert!(
                text.contains("asks for confirmation before merging"),
                "stdout: {}\nstderr: {}",
                o.stdout,
                o.stderr
            );
        }
        snapshot(w, &o)
    });
}

/// Unstack a synced 4-entry stack at 3 and check out the upper stack, whose two entries are still
/// mapped to the reviews opened from `testuser/feat`: its next sync replaces both.
fn upper_stack_needing_replacements(w: &World) {
    synced_n(w, Bin::Candidate, FakeProvider::GitHub, 4);
    w.gg(
        Bin::Candidate,
        &["unstack", "-t", "3", "--no-tui", "--json"],
    )
    .ok("gg unstack");
    w.gg(Bin::Candidate, &["co", "feat-2"]).ok("gg co feat-2");
}

/// The closing comment on each replaced review, by old review number.
fn closing_comments(w: &World) -> std::collections::BTreeMap<u64, Vec<String>> {
    w.forge()["prs"]
        .as_object()
        .unwrap()
        .iter()
        .filter(|(_, pr)| !pr["comments"].as_array().unwrap().is_empty())
        .map(|(number, pr)| {
            let bodies = pr["comments"]
                .as_array()
                .unwrap()
                .iter()
                .map(|comment| comment["body"].as_str().unwrap().to_string())
                .collect();
            (number.parse().unwrap(), bodies)
        })
        .collect()
}

/// The exact comment git-gud leaves on each review it replaced after `gg unstack`, from the
/// forge's reviews: one per entry of `feat-2`, naming its old and new source branches and the
/// replacement review.
fn expected_closing_comments(
    w: &World,
    provider: FakeProvider,
) -> std::collections::BTreeMap<u64, Vec<String>> {
    let prs = w.forge()["prs"].as_object().unwrap().clone();
    let number_of = |head: &str| -> u64 {
        prs.iter()
            .find(|(_, pr)| pr["head"] == head)
            .map(|(number, _)| number.parse().unwrap())
            .unwrap_or_else(|| panic!("no review from {head}"))
    };
    let (prefix, url) = match provider {
        FakeProvider::GitHub => ("#", "https://github.com/test/repo/pull/"),
        FakeProvider::GitLab => ("!", "https://gitlab.com/test/repo/-/merge_requests/"),
    };
    w.stack_gg_ids("testuser/feat-2")
        .iter()
        .map(|gg_id| {
            let old_branch = format!("testuser/feat--{gg_id}");
            let new_branch = format!("testuser/feat-2--{gg_id}");
            let replacement = number_of(&new_branch);
            (
                number_of(&old_branch),
                vec![format!(
                    "Closed by git-gud because this stack entry moved to a new source branch after `gg unstack`.\n\nOld source branch: `{old_branch}`\nNew source branch: `{new_branch}`\nReplacement: {prefix}{replacement} ({url}{replacement})"
                )],
            )
        })
        .collect()
}

/// A replaced review gets the same closing comment whether sync posts it right after creating
/// the replacement or a later sync resumes the follow-up after a crash before the comment was
/// sent. Both paths build it from the follow-up entry.
#[test]
fn replacement_comment_body_is_identical_inline_and_resumed() {
    if !candidate_has_test_hooks() {
        return;
    }
    for provider in [FakeProvider::GitHub, FakeProvider::GitLab] {
        // Uninterrupted, traced to find the first comment's change point.
        let inline = World::new(provider);
        upper_stack_needing_replacements(&inline);
        let trace = inline.root.path().join("trace");
        inline
            .gg_env(
                Bin::Candidate,
                &["sync", "--json"],
                &[("GG_TEST_TRACE_CHANGES", trace.to_str().unwrap())],
            )
            .ok("uninterrupted sync");
        let expected = expected_closing_comments(&inline, provider);
        assert_eq!(expected.len(), 2, "{provider:?}");
        assert_eq!(closing_comments(&inline), expected, "{provider:?}");
        let comment_point = std::fs::read_to_string(&trace)
            .unwrap()
            .lines()
            .find(|line| line.split('\t').nth(1) == Some("comment_create"))
            .and_then(|line| line.split('\t').next())
            .expect("the sync posts a comment")
            .to_string();

        // Killed just before the first comment is sent, then resumed by the next sync.
        let resumed = World::new(provider);
        upper_stack_needing_replacements(&resumed);
        let crash = format!("{comment_point}:before_apply");
        let killed = resumed.gg_env(
            Bin::Candidate,
            &["sync", "--json"],
            &[("GG_TEST_CRASH_AT", crash.as_str())],
        );
        assert!(killed.signal.is_some(), "{provider:?}: {}", killed.stderr);
        assert!(closing_comments(&resumed).is_empty(), "{provider:?}");
        resumed
            .gg(Bin::Candidate, &["sync", "--json"])
            .ok("resuming sync");
        assert_eq!(
            closing_comments(&resumed),
            expected_closing_comments(&resumed, provider),
            "{provider:?}"
        );
        // Byte-identical text across the two runs, up to the random GG-IDs.
        let bodies = |w: &World| {
            let ids = w.stack_gg_ids("testuser/feat-2");
            closing_comments(w)
                .into_values()
                .flatten()
                .map(|body| {
                    ids.iter().enumerate().fold(body, |body, (i, id)| {
                        body.replace(id, &format!("<entry {i}>"))
                    })
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(bodies(&resumed), bodies(&inline), "{provider:?}");
    }
}

/// Sync a stack whose commits carry `Signed-off-by`, then record the trailers git itself parses
/// from each stack commit (`%(trailers)`), bottom first. gg reads its own trailers with its own
/// parser, so this is the only place the layout of the trailers it writes shows up.
#[test]
fn diff_sync_signed_off_commits_trailers_for_git() {
    run_flow("sync_signed_off_commits_trailers_for_git", |w, b| {
        w.gg(b, &["co", "feat"]).ok("gg co feat");
        for x in ["a", "b"] {
            w.commit(
                x,
                &format!("Add {x}\n\nSigned-off-by: Test User <test@example.com>"),
            );
        }
        let mut o = w.gg(b, &["sync", "--json"]);
        let revs = w.git(&["rev-list", "--reverse", "main..HEAD"]);
        let trailers: Vec<Value> = revs
            .lines()
            .map(|rev| {
                let parsed = w.git(&["log", "-1", "--format=%(trailers:only,unfold)", rev]);
                json!(parsed.lines().collect::<Vec<_>>())
            })
            .collect();
        o.json = Some(json!({ "sync": o.json.take(), "git_trailers": trailers }));
        snapshot(w, &o)
    });
}
