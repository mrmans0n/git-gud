//! Crash tests: kill the candidate `gg` at every remote change point of a flow
//! (`GG_TEST_CRASH_AT`), run the next command, and require the uninterrupted run's remote state
//! with a readable config and no leftover markers. See `oracle.rs`.
//!
//! Run explicitly: `cargo test -p gg-cli --test crash`. The target has `test = false`, so a plain
//! `cargo test` skips it; CI runs it in its own `crash` job.
//!
//! Debug builds only (the hook is compiled out of release builds). The forge fakes are Python 3
//! scripts, so the whole target is unix-only.
#![cfg(unix)]

// The differential harness's World/Difference API is wider than the crash oracle uses; the
// harness carries its own `#![allow(dead_code)]` (an outer one here is a clippy duplicate).
mod flows;
#[path = "../differential/harness.rs"]
mod harness;
mod oracle;

use std::fs;

use harness::{Bin, FakeProvider, World};
use oracle::{
    assert_same_point, bypass_check, check_crash_flow, compare_classes, end_state, judge,
    operation_record_names, parse_known_failures, ratchet, read_trace, reference_state,
    require_executor, skip_release_candidate, CrashFlow, KnownFailure, Phase, PointResult,
    TracePoint, Verdict,
};

/// Flow names for the reused differential harness (`expected-differences.toml` validation in its
/// unit tests). The crash target registers no differential flows, so this accepts every flow the
/// checked-in file names.
pub fn all_flow_names() -> Vec<&'static str> {
    let text = include_str!("../differential/expected-differences.toml");
    let value: toml::Value = toml::from_str(text).expect("expected-differences.toml");
    let mut names: Vec<&'static str> = value
        .get("difference")
        .and_then(|d| d.as_array())
        .into_iter()
        .flatten()
        .filter_map(|d| d.get("flow").and_then(|f| f.as_str()))
        .map(|f| &*Box::leak(f.to_string().into_boxed_str()))
        .collect();
    names.sort_unstable();
    names.dedup();
    names
}

/// One-commit GitHub stack: `gg co feat` and a commit, not yet synced.
fn one_commit_stack(w: &World) {
    w.gg(Bin::Candidate, &["co", "feat"]).ok("gg co feat");
    w.commit("a", "Add a");
}

const SMOKE_SYNC: CrashFlow = CrashFlow {
    name: "smoke_first_sync_one_entry",
    provider: FakeProvider::GitHub,
    setup: one_commit_stack,
    run: &["sync"],
    next: &["sync"],
    next_runs: 1,
    env: &[],
};

#[test]
fn crash_smoke_first_sync_one_entry() {
    if skip_release_candidate() {
        return;
    }
    check_crash_flow(&SMOKE_SYNC);
}

/// Calls only [`skip_release_candidate`]; [`require_crash_fails_instead_of_skipping`] runs it in a
/// child test process with a chosen environment.
#[test]
fn skip_probe() {
    skip_release_candidate();
}

fn run_skip_probe(env: &[(&str, &str)]) -> std::process::Output {
    std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "skip_probe", "--nocapture", "--test-threads=1"])
        .env_remove("GG_REQUIRE_CRASH")
        .envs(env.iter().copied())
        .output()
        .unwrap()
}

#[test]
fn require_crash_fails_instead_of_skipping() {
    assert_eq!(
        oracle::release_candidate_reason(false, true),
        None,
        "a debug build without GG_CANDIDATE_BIN runs"
    );
    assert!(oracle::release_candidate_reason(true, true).is_some());
    assert!(oracle::release_candidate_reason(false, false).is_some());

    let skipped = run_skip_probe(&[("GG_CANDIDATE_BIN", "/nonexistent/gg")]);
    let out = String::from_utf8_lossy(&skipped.stdout);
    assert!(skipped.status.success(), "{out}");
    assert!(out.contains("skipping crash test"), "{out}");

    let required = run_skip_probe(&[
        ("GG_CANDIDATE_BIN", "/nonexistent/gg"),
        ("GG_REQUIRE_CRASH", "1"),
    ]);
    let out = format!(
        "{}{}",
        String::from_utf8_lossy(&required.stdout),
        String::from_utf8_lossy(&required.stderr)
    );
    assert!(!required.status.success(), "{out}");
    assert!(
        out.contains("GG_REQUIRE_CRASH is set but the crash test would be skipped"),
        "{out}"
    );
}

#[test]
fn reference_ignores_next_exit_code() {
    if skip_release_candidate() {
        return;
    }
    // R7: an unknown subcommand exits non-zero and changes nothing, like a `next` that has
    // nothing left to do after a complete run. The reference still yields the run's state.
    let flow = CrashFlow {
        next: &["no-such-subcommand"],
        ..SMOKE_SYNC
    };
    let state = reference_state(&flow);
    assert_eq!(state["forge"]["prs"].as_object().map(|p| p.len()), Some(1));
}

#[test]
fn bypass_check_fails_on_unwrapped_mutation() {
    if skip_release_candidate() {
        return;
    }
    // The fake gh logs an extra `pr edit` on `pr create` that no change point wrapped.
    let err = bypass_check(&SMOKE_SYNC, &[("FAKE_EXTRA_LOG", "1")])
        .expect_err("an unwrapped mutating call must fail the bypass check");
    assert_eq!(
        err,
        "mutating calls {\"forge\": 2, \"git_push\": 1} != traced points {\"forge\": 1, \"git_push\": 1}"
    );
}

#[test]
fn bypass_check_fails_on_point_outside_executor() {
    // A synthetic trace: point 2 ran outside the executor's scope.
    let point = |n, inside_executor| TracePoint {
        n,
        kind: "git_push".into(),
        target: format!("origin/b{n}"),
        inside_executor,
    };
    let points = [point(1, true), point(2, false)];
    let err = require_executor(&points)
        .expect_err("a point outside the executor must fail the bypass check");
    assert!(
        err.contains("point 2") && err.contains("git_push") && err.contains("origin/b2"),
        "{err}"
    );
    assert!(require_executor(&points[..1]).is_ok());
}

#[test]
fn read_trace_rejects_missing_or_unknown_scope_column() {
    let dir = tempfile::tempdir().unwrap();
    for (name, line) in [
        ("missing", "1\tgit_push\torigin/b"),
        ("unknown", "1\tgit_push\torigin/b\tinside"),
    ] {
        let path = dir.path().join(name);
        fs::write(&path, format!("{line}\n")).unwrap();
        let result = std::panic::catch_unwind(|| read_trace(&path));
        assert!(result.is_err(), "{name} scope column must be rejected");
    }
    let ok = dir.path().join("ok");
    fs::write(&ok, "1\tgit_push\torigin/b\toutside\n").unwrap();
    assert!(!read_trace(&ok)[0].inside_executor);
}

#[test]
fn bypass_check_fails_when_a_class_is_swapped() {
    // One traced `git_delete` against one plain push in the git log: the counts agree (1 == 1)
    // but the classes do not.
    let w = World::new(FakeProvider::GitHub);
    fs::write(w.state.join("git-log"), "git push origin main\n").unwrap();
    let points = [TracePoint {
        n: 1,
        kind: "git_delete".into(),
        target: "origin/b".into(),
        inside_executor: true,
    }];
    let err = compare_classes(&w.mutating_calls_by_class(), &points)
        .expect_err("a swapped class must fail the bypass check");
    assert!(
        err.contains("git_delete") && err.contains("git_push"),
        "{err}"
    );
}

#[test]
fn oracle_reports_truncated_config_as_unreadable() {
    let w = World::new(FakeProvider::GitHub);
    let clean = end_state(&w);
    let config = w.repo.join(".git/gg/config.json");
    let text = fs::read_to_string(&config).unwrap();
    fs::write(&config, &text[..text.len() / 2]).unwrap();
    match judge(&w, &clean, &[]) {
        Verdict::Unreadable(detail) => assert!(detail.contains("config.json"), "{detail}"),
        other => panic!("expected Unreadable, got {other:?}"),
    }
}

#[test]
fn oracle_reports_marker_and_pending_record() {
    let w = World::new(FakeProvider::GitHub);
    let config = w.repo.join(".git/gg/config.json");
    let mut value: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&config).unwrap()).unwrap();
    value["stacks"] = serde_json::json!({ "feat": {
        "review_creation_intents": { "c-0000000": {} },
        "replacement_followups": {},
    }});
    fs::write(&config, value.to_string()).unwrap();
    // The reference has the same stacks, so only the marker is wrong.
    let clean = end_state(&w);
    match judge(&w, &clean, &[]) {
        Verdict::LeftMarkers(detail) => {
            assert!(detail.contains("review_creation_intents"), "{detail}");
            assert!(!detail.contains("replacement_followups"), "{detail}");
        }
        other => panic!("expected LeftMarkers, got {other:?}"),
    }

    let w = World::new(FakeProvider::GitHub);
    let clean = end_state(&w);
    let ops = w.repo.join(".git/gg/operations");
    fs::create_dir_all(&ops).unwrap();
    fs::write(ops.join("op_1_a.json"), r#"{"status":"interrupted"}"#).unwrap();
    assert_eq!(judge(&w, &clean, &[]), Verdict::Converged);
    fs::write(ops.join("op_2_b.json"), r#"{"status":"pending"}"#).unwrap();
    match judge(&w, &clean, &[]) {
        Verdict::LeftMarkers(detail) => assert!(detail.contains("op_2_b.json"), "{detail}"),
        other => panic!("expected LeftMarkers, got {other:?}"),
    }
}

/// Write `stacks` into the world's config.
fn set_stacks(w: &World, stacks: serde_json::Value) {
    let config = w.repo.join(".git/gg/config.json");
    let mut value: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&config).unwrap()).unwrap();
    value["stacks"] = stacks;
    fs::write(&config, value.to_string()).unwrap();
}

/// Commit `msg` in `w` with committer and author time `epoch`, amending HEAD when `amend`.
fn commit_at(w: &World, msg: &str, epoch: u64, amend: bool) {
    let date = format!("{epoch} +0000");
    let mut args = vec!["commit", "-q", "--allow-empty", "-m", msg];
    if amend {
        args.push("--amend");
    }
    let out = std::process::Command::new("git")
        .args(&args)
        .current_dir(&w.repo)
        .env("HOME", &w.home)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_DATE", &date)
        .env("GIT_COMMITTER_DATE", &date)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn oracle_names_a_reworded_entry_by_its_current_subject() {
    // A synced entry reworded locally: the old commit (`Add b`) survives only in the reflog, with
    // the same GG-ID as its replacement. On a fast machine the two commits can share a committer
    // second, and git orders commits that tie on date by which refs and reflogs lead to them, so
    // a world with extra reflog entries (a crashed run) must not get a different name.
    let world = |rewritten_after: u64| {
        let w = World::new(FakeProvider::GitHub);
        commit_at(&w, "Add b\n\nGG-ID: c-bbbbbbb", 1_800_000_000, false);
        commit_at(
            &w,
            "Reword b\n\nGG-ID: c-bbbbbbb",
            1_800_000_000 + rewritten_after,
            true,
        );
        set_stacks(
            &w,
            serde_json::json!({ "feat": { "mrs": { "c-bbbbbbb": 102 } } }),
        );
        w
    };
    let expected = serde_json::json!({ "feat": { "mrs": { "Reword b": 102 } } });
    for rewritten_after in [0, 2] {
        let w = world(rewritten_after);
        assert_eq!(
            oracle::stack_mappings(&w),
            expected,
            "rewritten {rewritten_after}s after the original"
        );
    }
}

#[test]
fn oracle_compares_stack_mappings_by_commit_subject() {
    // Two worlds whose commits carry different GG-IDs but the same subjects.
    let world = |a: &str, b: &str| {
        let w = World::new(FakeProvider::GitHub);
        w.commit("a", &format!("Add a\n\nGG-ID: {a}"));
        w.commit("b", &format!("Add b\n\nGG-ID: {b}"));
        set_stacks(
            &w,
            serde_json::json!({ "feat": { "base": "main", "mrs": { a: 101, b: 102 } } }),
        );
        w
    };
    let reference = world("c-aaaaaaa", "c-bbbbbbb");
    let clean = end_state(&reference);
    assert_eq!(
        clean["stacks"],
        serde_json::json!({ "feat": { "mrs": { "Add a": 101, "Add b": 102 } } })
    );
    assert_eq!(judge(&reference, &clean, &[]), Verdict::Converged);

    // Same mapping under other GG-IDs: converged.
    let w = world("c-1111111", "c-2222222");
    assert_eq!(judge(&w, &clean, &[]), Verdict::Converged);

    // A different review number for one entry: diverged, naming the entry.
    set_stacks(
        &w,
        serde_json::json!({ "feat": { "mrs": { "c-1111111": 101, "c-2222222": 103 } } }),
    );
    match judge(&w, &clean, &[]) {
        Verdict::Diverged(detail) => {
            assert_eq!(detail, "differs at /stacks/feat/mrs/Add b", "{detail}")
        }
        other => panic!("expected Diverged, got {other:?}"),
    }

    // A dropped mapping, and a GG-ID no commit carries (kept visible, not merged into another).
    set_stacks(
        &w,
        serde_json::json!({ "feat": { "mrs": { "c-1111111": 101, "c-9999999": 102 } } }),
    );
    match judge(&w, &clean, &[]) {
        Verdict::Diverged(detail) => {
            assert!(detail.contains("/stacks/feat/mrs/Add b"), "{detail}");
            assert!(
                detail.contains("/stacks/feat/mrs/<unknown:c-9999999>"),
                "{detail}"
            );
        }
        other => panic!("expected Diverged, got {other:?}"),
    }

    // A stack the reference does not have (or lacks one it has): diverged, naming the stack.
    set_stacks(
        &w,
        serde_json::json!({
            "feat": { "mrs": { "c-1111111": 101, "c-2222222": 102 } },
            "other": {},
        }),
    );
    match judge(&w, &clean, &[]) {
        Verdict::Diverged(detail) => assert_eq!(detail, "differs at /stacks/other"),
        other => panic!("expected Diverged, got {other:?}"),
    }
    set_stacks(&w, serde_json::json!({}));
    match judge(&w, &clean, &[]) {
        Verdict::Diverged(detail) => assert_eq!(detail, "differs at /stacks/feat"),
        other => panic!("expected Diverged, got {other:?}"),
    }
}

#[test]
fn oracle_allows_crashed_runs_pending_record_only() {
    let w = World::new(FakeProvider::GitHub);
    let clean = end_state(&w);
    let ops = w.repo.join(".git/gg/operations");
    fs::create_dir_all(&ops).unwrap();
    // Left `pending` by the crashed run, before recovery started: counts as interrupted.
    fs::write(ops.join("op_1_a.json"), r#"{"status":"pending"}"#).unwrap();
    let crashed_records = operation_record_names(&w);
    assert_eq!(crashed_records, vec!["op_1_a.json".to_string()]);
    assert_eq!(judge(&w, &clean, &crashed_records), Verdict::Converged);
    // Created `pending` by the recovery command itself: reported.
    fs::write(ops.join("op_2_b.json"), r#"{"status":"pending"}"#).unwrap();
    match judge(&w, &clean, &crashed_records) {
        Verdict::LeftMarkers(detail) => {
            assert!(detail.contains("op_2_b.json"), "{detail}");
            assert!(!detail.contains("op_1_a.json"), "{detail}");
        }
        other => panic!("expected LeftMarkers, got {other:?}"),
    }
}

fn next_outcome(code: i32, stdout: &str, stderr: &str) -> harness::Outcome {
    harness::Outcome {
        code,
        signal: None,
        stdout: stdout.to_string(),
        stderr: stderr.to_string(),
        json: None,
    }
}

#[test]
fn retry_note_matches_gg_wording_only() {
    let asks = |stderr: &str| oracle::asks_to_rerun(&next_outcome(1, "", stderr));
    for note in [
        "Error: merge of #102 reported an error (boom), but GitHub shows it took effect; run `gg land` again to continue",
        "Kept remote branch 'u/s--c-1111111': open PR #7 still targets it. Retarget or close it, then run `gg clean` again; or keep the branch with `gg reconcile --discard-pending`.",
        "Stack changed while gg land was waiting; rerun gg land to use the latest stack state.",
        "merge failed: 502; GitHub shows it was not applied, so it is safe to retry",
        "  Fix the issue, then retry `gg sync`",
    ] {
        assert!(asks(note), "{note}");
    }
    for not_a_note in [
        "error: Current branch 'testuser/feat--c-1111111' is not a stack branch. Expected format: '<prefix>/<stack-name>'. Use `gg co <stack-name>` to create or switch to a stack.",
        "merge of #102 succeeded remotely and its PrMerged effect was recorded, but finalization checkpoint failed: io; do not retry the merge",
        "Merge train status unavailable (attempt 1/3), retrying...",
        "Run `gg reconcile --dry-run` to inspect, or `gg reconcile --discard-pending` to abandon them.",
    ] {
        assert!(!asks(not_a_note), "{not_a_note}");
    }
    // stdout counts as well as stderr.
    assert!(oracle::asks_to_rerun(&next_outcome(
        1,
        "then sync again",
        ""
    )));
}

#[test]
fn next_runs_twice_only_after_a_retry_note() {
    let diverged = || Verdict::Diverged("differs at /forge".to_string());
    let no_note = next_outcome(
        1,
        "",
        "\nerror: Current branch 'main' is not a stack branch\n",
    );
    let note = next_outcome(1, "", "error: x; run `gg land` again to continue");

    // Exit 0: one run, the state decides.
    let mut reruns = 0;
    let v = oracle::verdict_after_next(&next_outcome(0, "", ""), || reruns += 1, diverged);
    assert_eq!((reruns, v), (0, diverged()));

    // (a) R20: non-zero, but the state equals the reference: converged, no second run.
    for first in [&no_note, &note] {
        let mut reruns = 0;
        let v = oracle::verdict_after_next(first, || reruns += 1, || Verdict::Converged);
        assert_eq!((reruns, v), (0, Verdict::Converged));
    }

    // (b) Non-zero, a different state and no retry note: diverged, no second run.
    let mut reruns = 0;
    let v = oracle::verdict_after_next(&no_note, || reruns += 1, diverged);
    assert_eq!(reruns, 0);
    match v {
        Verdict::Diverged(detail) => {
            assert!(
                detail.starts_with("next failed without a retry note (exit 1: \"error: Current branch 'main' is not a stack branch\")"),
                "{detail}"
            );
            assert!(
                detail.ends_with("the state alone diverged: differs at /forge"),
                "{detail}"
            );
        }
        other => panic!("expected Diverged, got {other:?}"),
    }

    // (c) Non-zero, a different state and a retry note: a second run, whose state decides.
    let mut reruns = 0;
    let mut states = vec![Verdict::Converged, diverged()];
    let v = oracle::verdict_after_next(&note, || reruns += 1, || states.pop().unwrap());
    assert_eq!((reruns, v), (1, Verdict::Converged));

    // An unreadable state still wins over the missing note.
    let v = oracle::verdict_after_next(
        &no_note,
        || {},
        || Verdict::Unreadable("config.json".into()),
    );
    assert_eq!(v, Verdict::Unreadable("config.json".into()));
}

#[test]
fn declared_run_failure_judges_non_final_runs() {
    let ok = next_outcome(0, "", "");
    assert_eq!(oracle::declared_run_failure(1, 2, &ok), None);
    // A non-zero exit fails the run with or without a retry note.
    for o in [
        next_outcome(1, "", "error: boom\n"),
        next_outcome(1, "", "error: x; run `gg land` again"),
    ] {
        match oracle::declared_run_failure(1, 2, &o) {
            Some(Verdict::Diverged(d)) => {
                assert!(
                    d.starts_with("declared next run 1 of 2 failed: exit 1: \"error:"),
                    "{d}"
                )
            }
            other => panic!("expected Diverged, got {other:?}"),
        }
    }
}

fn trace_point(n: usize, kind: &str) -> TracePoint {
    TracePoint {
        n,
        kind: kind.to_string(),
        target: "origin/testuser/feat--<gg:0>".to_string(),
        inside_executor: true,
    }
}

#[test]
fn same_change_point_in_crashed_run_passes() {
    let expected = trace_point(2, "pr_create");
    assert_same_point("f", &expected, Some(&trace_point(2, "pr_create")));
}

#[test]
#[should_panic(expected = "nondeterministic change-point numbering")]
fn renumbered_change_point_in_crashed_run_panics() {
    assert_same_point(
        "f",
        &trace_point(2, "pr_create"),
        Some(&trace_point(2, "git_push")),
    );
}

#[test]
#[should_panic(expected = "nondeterministic change-point numbering")]
fn missing_change_point_in_crashed_run_panics() {
    assert_same_point("f", &trace_point(2, "pr_create"), None);
}

fn point(kind: &str, phase: Phase, outcome: Verdict) -> PointResult {
    PointResult {
        n: 1,
        kind: kind.to_string(),
        target: "#101".to_string(),
        phase,
        outcome,
    }
}

fn known(kind: &str, phase: &str, verdict: &str) -> KnownFailure {
    KnownFailure {
        occurrence: 1,
        flow: "f".to_string(),
        kind: kind.to_string(),
        target: "#101".to_string(),
        phase: phase.to_string(),
        verdict: verdict.to_string(),
        reason: "test".to_string(),
    }
}

#[test]
fn ratchet_rejects_unlisted_failure() {
    let results = [
        point("pr_body", Phase::BeforeApply, Verdict::Converged),
        point(
            "pr_body",
            Phase::AfterApply,
            Verdict::Diverged("x".to_string()),
        ),
    ];
    let err = ratchet("f", &results, &[]).unwrap_err();
    assert!(err.contains("unlisted failure"), "{err}");
    assert!(err.contains("after_apply"), "{err}");
    // An entry for another flow, phase or verdict does not cover it.
    let other = [
        KnownFailure {
            flow: "g".to_string(),
            ..known("pr_body", "after_apply", "diverged")
        },
        known("pr_body", "before_apply", "diverged"),
        known("pr_body", "after_apply", "left_markers"),
    ];
    let err = ratchet("f", &results, &other).unwrap_err();
    assert!(err.contains("unlisted failure"), "{err}");
}

#[test]
fn repeated_point_needs_one_entry_per_occurrence() {
    let diverged = || Verdict::Diverged("x".to_string());
    let results = [
        PointResult {
            n: 5,
            ..point("git_push", Phase::BeforeApply, diverged())
        },
        PointResult {
            n: 7,
            ..point("git_push", Phase::BeforeApply, diverged())
        },
    ];
    let first = known("git_push", "before_apply", "diverged");
    let err = ratchet("f", &results, std::slice::from_ref(&first)).unwrap_err();
    assert!(err.contains("point 7"), "{err}");
    assert!(err.contains("occurrence 2"), "{err}");
    assert!(!err.contains("point 5"), "{err}");
    let second = KnownFailure {
        occurrence: 2,
        ..first.clone()
    };
    ratchet("f", &results, &[first.clone(), second.clone()]).unwrap();
    // Once the second occurrence converges, its entry is stale.
    let fixed = [
        results[0].clone(),
        PointResult {
            n: 7,
            ..point("git_push", Phase::BeforeApply, Verdict::Converged)
        },
    ];
    let err = ratchet("f", &fixed, &[first, second]).unwrap_err();
    assert!(err.contains("occurrence 2"), "{err}");
    assert!(err.contains("remove it from known-failures.toml"), "{err}");
}

#[test]
fn ratchet_rejects_stale_entry() {
    let results = [point("pr_body", Phase::AfterApply, Verdict::Converged)];
    let err = ratchet(
        "f",
        &results,
        &[known("pr_body", "after_apply", "diverged")],
    )
    .unwrap_err();
    assert!(err.contains("remove it from known-failures.toml"), "{err}");
}

#[test]
fn ratchet_accepts_listed_failure() {
    let results = [
        point("pr_body", Phase::BeforeApply, Verdict::Converged),
        point(
            "pr_body",
            Phase::AfterApply,
            Verdict::LeftMarkers("stacks/feat/review_creation_intents".to_string()),
        ),
    ];
    ratchet(
        "f",
        &results,
        &[known("pr_body", "after_apply", "left_markers")],
    )
    .unwrap();
    // Entries for other flows are ignored.
    let other_flow = KnownFailure {
        flow: "g".to_string(),
        ..known("pr_create", "before_apply", "diverged")
    };
    ratchet(
        "f",
        &results,
        &[known("pr_body", "after_apply", "left_markers"), other_flow],
    )
    .unwrap();
}

#[test]
fn checked_in_known_failures_parse() {
    oracle::checked_in_known_failures();
    assert!(parse_known_failures(
        "[[failure]]\nflow='f'\nkind='k'\ntarget='t'\nphase='after_settle'\nverdict='diverged'\nreason='r'\n"
    )
    .is_err());
    assert!(parse_known_failures(
        "[[failure]]\nflow='f'\nkind='k'\ntarget='t'\nphase='after_apply'\nverdict='converged'\nreason='r'\n"
    )
    .is_err());
}
