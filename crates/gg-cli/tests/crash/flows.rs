//! The baseline crash flows: sync, land and clean on the GitHub and GitLab fakes. Each flow is
//! crashed at every change point and phase; failures are ratcheted in `known-failures.toml`.

use std::collections::HashMap;
use std::fs;

use regex::Regex;
use serde_json::json;

use crate::harness::{
    native_synced, upper_after_unstack_and_amend_lower, Bin, FakeProvider, World,
};
use crate::oracle::{
    bypass_check, check_crash_flow, fresh_world, skip_release_candidate, CrashFlow,
};

/// `gg co feat` and `n` commits (files a, b, c, ...), not yet synced.
fn stack_n(w: &World, n: usize) {
    w.gg(Bin::Candidate, &["co", "feat"]).ok("gg co feat");
    for i in 0..n {
        let x = ((b'a' + i as u8) as char).to_string();
        w.commit(&x, &format!("Add {x}"));
    }
}

/// [`stack_n`], then a first `gg sync`. The fakes report every review as approved with green CI.
fn synced_n(w: &World, n: usize) {
    stack_n(w, n);
    w.gg(Bin::Candidate, &["sync"]).ok("first sync");
}

fn three_commit_stack(w: &World) {
    stack_n(w, 3);
}

fn two_commit_stack(w: &World) {
    stack_n(w, 2);
}

fn synced_three(w: &World) {
    synced_n(w, 3);
}

/// Synced 3-stack with the middle commit amended locally.
fn synced_three_amend_middle(w: &World) {
    synced_n(w, 3);
    w.gg(Bin::Candidate, &["mv", "2"]).ok("gg mv 2");
    w.write("b", "b amended\n");
    w.git(&["add", "-A"]);
    w.gg(Bin::Candidate, &["sc"]).ok("gg sc");
}

/// Turn on `defaults` settings of the repo's gg config (`stack_nav_comments`,
/// `sync_update_title`), the way `.git/gg/config.json` holds them. gg has no `config set`.
fn enable_defaults(w: &World, keys: &[&str]) {
    let path = w.repo.join(".git/gg/config.json");
    let mut config: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&path).expect("read gg config"))
            .expect("parse gg config");
    for key in keys {
        config["defaults"][*key] = json!(true);
    }
    fs::write(&path, serde_json::to_string_pretty(&config).unwrap()).expect("write gg config");
}

/// Reword the subject of the current commit (HEAD), keeping its GG-ID trailer.
fn reword_head(w: &World, subject: &str) {
    let message = w.git(&["log", "-1", "--format=%B"]);
    let body = message.split_once('\n').map_or("", |(_, rest)| rest);
    w.git(&[
        "commit",
        "-q",
        "--amend",
        "-m",
        &format!("{subject}\n{body}"),
    ]);
}

/// Make the nav comment on review `number` stale, as if edited on the forge: it keeps gg's marker
/// but no longer matches what sync would write, so the next sync updates it. The nav comment's
/// body lists review numbers, not titles, so a reworded title alone never changes it.
fn stale_nav_comment(w: &World, number: u64) {
    let mut comments = w.forge()["prs"][number.to_string()]["comments"].clone();
    for comment in comments.as_array_mut().expect("comments") {
        comment["body"] = json!("stale\n<!-- gg:stack-nav -->");
    }
    w.forge_edit(number, json!({ "comments": comments }));
}

/// Synced 3-stack with nav comments and title updates on, whose middle commit is reworded and
/// amended locally: the next `gg sync` pushes it, edits its title and body, and updates the nav
/// comments. The middle entry's nav comment is made stale first (see [`stale_nav_comment`]),
/// since a title edit does not change a nav comment's body.
fn synced_three_nav_title(w: &World) {
    enable_defaults(w, &["stack_nav_comments", "sync_update_title"]);
    synced_n(w, 3);
    stale_nav_comment(w, 102);
    w.gg(Bin::Candidate, &["mv", "2"]).ok("gg mv 2");
    reword_head(w, "Reword b");
    w.gg(Bin::Candidate, &["restack"]).ok("gg restack");
    w.write("b", "b amended\n");
    w.git(&["add", "-A"]);
    w.gg(Bin::Candidate, &["sc"]).ok("gg sc");
}

/// [`synced_three_nav_title`] on GitLab, with the reworded entry's MR also marked draft, so the
/// title edit carries the `Draft:` prefix.
fn gitlab_synced_three_nav_title(w: &World) {
    enable_defaults(w, &["stack_nav_comments", "sync_update_title"]);
    synced_n(w, 3);
    w.forge_edit(102, json!({ "draft": true }));
    stale_nav_comment(w, 102);
    w.gg(Bin::Candidate, &["mv", "2"]).ok("gg mv 2");
    reword_head(w, "Reword b");
    w.gg(Bin::Candidate, &["restack"]).ok("gg restack");
    w.write("b", "b amended\n");
    w.git(&["add", "-A"]);
    w.gg(Bin::Candidate, &["sc"]).ok("gg sc");
}

/// Unsynced 3-commit stack with nav comments on: the first `gg sync` creates the nav comments.
fn three_commit_stack_nav(w: &World) {
    enable_defaults(w, &["stack_nav_comments"]);
    stack_n(w, 3);
}

/// Synced 2-stack with nav comments on, whose top commit is dropped: the next `gg sync` deletes
/// the nav comment of the one entry left.
fn synced_two_nav_dropped_top(w: &World) {
    enable_defaults(w, &["stack_nav_comments"]);
    synced_n(w, 2);
    w.gg(Bin::Candidate, &["drop", "2", "--yes"])
        .ok("gg drop 2");
}

/// Synced 2-stack whose first review was squash-merged on the forge, the way the web UI does it
/// (branch kept, the second review still targeting the first's branch): the next `gg sync` finds
/// the landed prefix and retargets the second review onto the base (E, `after_land.rs`).
///
/// The brief's setup was `gg land --until 1 --no-clean`, but `gg land` retargets the second
/// review itself, so the following sync found nothing to retarget through E and reached only the
/// entry loop's `pr_base` (D).
fn synced_two_after_first_land(w: &World) {
    synced_n(w, 2);
    w.forge_merge(FakeProvider::GitHub, 101);
}

/// Synced 3-stack whose middle commit is dropped: the next `gg sync` retargets the third
/// entry's review onto the first (D).
fn synced_three_dropped_middle(w: &World) {
    synced_n(w, 3);
    w.gg(Bin::Candidate, &["drop", "2", "--yes"])
        .ok("gg drop 2");
}

/// Synced 2-stack landed uninterrupted with `land --all --no-clean`, leaving the landed entries'
/// remote branch deletions queued for `gg clean`.
fn landed_two_no_clean(w: &World) {
    synced_n(w, 2);
    w.gg(Bin::Candidate, &["land", "--all", "--no-clean"])
        .ok("gg land --all --no-clean");
}

/// GitLab project with merge trains on, synced 2-stack, after the first `land --all --clean` ran
/// uninterrupted. Each run lands one MR of a 2-MR train (the first only queues !101), so the
/// crashed run and `next` are the second and third runs and the reference needs all three.
fn gitlab_train_after_first_land(w: &World) {
    w.forge_setting("merge_trains_enabled", json!(true));
    synced_n(w, 2);
    w.gg(Bin::Candidate, &["land", "--all", "--clean"])
        .ok("first gg land --all --clean");
}

/// The upper stack of an unstacked, synced 4-stack whose lower stack was amended and synced
/// (the differential flow `sync_upper_after_unstack_and_amend_lower`). Its `gg sync` replaces
/// the upper entries' reviews, so it reaches `pr_create`, then the replaced review's
/// `comment_create` and `pr_close`.
///
/// The replacement flows declare `next_runs = 2`. A replacing sync creates the new review with
/// a one-shot "Replaces PR #103 ..." note in its body, and the next sync rewrites the body
/// without it (the v0.10.13 baseline does the same). The reference's own `next` therefore strips
/// the note, while a review the crashed run did not create is created by the first recovery
/// sync, note included. The second run removes it; every point is already free of markers and
/// pending records after the first, and that first run must exit 0.
fn upper_after_amended_lower(w: &World) {
    upper_after_unstack_and_amend_lower(w, Bin::Candidate);
}

/// GitLab project with merge trains off (the fake's default), synced 2-stack: `land --all
/// --clean` merges each MR directly with `glab mr merge` (`pr_merge`).
fn gitlab_synced_two(w: &World) {
    synced_n(w, 2);
}

/// GitLab project with merge trains off and every MR's squash setting on (the fake's `mr_squash`),
/// synced 2-stack: `land --all --clean --no-squash` turns squash off on each MR (`mr_squash`)
/// before merging it directly (`pr_merge`).
fn gitlab_synced_two_mr_squash(w: &World) {
    w.forge_setting("mr_squash", json!(true));
    synced_n(w, 2);
}

/// GitLab project with merge trains off and every MR's pipeline still running (the fake's
/// `ci_status`), synced 2-stack, after the first `land --all --clean --auto-merge` ran
/// uninterrupted. The auto-merge request (`auto_merge`) leaves the MR queued; the fake lets its
/// pipeline pass, and the MR merge, before the next `gg` command. Each run therefore moves one MR
/// (the first only queues !101, the second adopts it as merged and queues !102, the third adopts
/// !102 and cleans), so the first run is part of the setup and the reference's `next` is final.
fn gitlab_auto_merge_after_first_land(w: &World) {
    w.forge_setting("ci_status", json!("running"));
    synced_n(w, 2);
    w.gg(
        Bin::Candidate,
        &["land", "--all", "--clean", "--auto-merge"],
    )
    .ok("first gg land --all --clean --auto-merge");
}

/// GitLab project with merge trains on, MRs that require a passing pipeline
/// (`detailed_merge_status: ci_must_pass`) and no pipeline unless one is requested (the fake's
/// `ci_must_pass` and `pipelines_on_request`), synced 2-stack: `land --all --clean --wait` starts
/// each MR's pipeline (`mr_pipeline`) before it queues it on the train (`train_add`).
fn gitlab_train_pipeline(w: &World) {
    w.forge_setting("merge_trains_enabled", json!(true));
    w.forge_setting("ci_must_pass", json!(true));
    w.forge_setting("pipelines_on_request", json!(true));
    synced_n(w, 2);
}

/// GitHub native stack (`native_synced`), synced 2-stack, whose asynchronous merges stay pending
/// for one status read. GitHub refuses the synchronous merge of a stacked PR (`pr_merge`), so
/// each merge is the `merge-async` PUT (`pr_merge_async`) followed by status polls, which are
/// reads. With a pending read, a crash `after_apply` at `pr_merge_async` leaves the request
/// accepted and still pending: the rerun's PUT gets GitHub's 409 with that request's id and
/// follows it, so no second merge is accepted (R6, R7).
///
/// One `next` run suffices (`next_runs = 1`): the fake restacks the PR above a merged one at
/// once (no `restack_reads`), so the restack wait never stops a run.
fn native_synced_pending_merge(w: &World) {
    native_synced(w, Bin::Candidate, 2);
    w.forge_setting("merge_async_pending_reads", json!(1));
}

pub const CRASH_SYNC_NEW_STACK: CrashFlow = CrashFlow {
    name: "crash_sync_new_stack",
    provider: FakeProvider::GitHub,
    setup: three_commit_stack,
    run: &["sync"],
    next: &["sync"],
    next_runs: 1,
    env: &[],
};

pub const CRASH_SYNC_AMEND: CrashFlow = CrashFlow {
    name: "crash_sync_amend",
    provider: FakeProvider::GitHub,
    setup: synced_three_amend_middle,
    run: &["sync"],
    next: &["sync"],
    next_runs: 1,
    env: &[],
};

pub const CRASH_LAND_ALL_CLEAN: CrashFlow = CrashFlow {
    name: "crash_land_all_clean",
    provider: FakeProvider::GitHub,
    setup: synced_three,
    run: &["land", "--all", "--clean"],
    next: &["land", "--all", "--clean"],
    next_runs: 1,
    env: &[],
};

pub const CRASH_LAND_THEN_CLEAN: CrashFlow = CrashFlow {
    name: "crash_land_then_clean",
    provider: FakeProvider::GitHub,
    setup: landed_two_no_clean,
    run: &["clean", "--all"],
    next: &["clean", "--all"],
    next_runs: 1,
    env: &[],
};

pub const CRASH_GITLAB_LAND_TRAIN: CrashFlow = CrashFlow {
    name: "crash_gitlab_land_train",
    provider: FakeProvider::GitLab,
    setup: gitlab_train_after_first_land,
    run: &["land", "--all", "--clean"],
    next: &["land", "--all", "--clean"],
    next_runs: 2,
    env: &[],
};

pub const CRASH_GITLAB_SYNC: CrashFlow = CrashFlow {
    name: "crash_gitlab_sync",
    provider: FakeProvider::GitLab,
    setup: two_commit_stack,
    run: &["sync"],
    next: &["sync"],
    next_runs: 1,
    env: &[],
};

pub const CRASH_SYNC_REPLACEMENT: CrashFlow = CrashFlow {
    name: "crash_sync_replacement",
    provider: FakeProvider::GitHub,
    setup: upper_after_amended_lower,
    run: &["sync"],
    next: &["sync"],
    next_runs: 2,
    env: &[],
};

pub const CRASH_GITLAB_SYNC_REPLACEMENT: CrashFlow = CrashFlow {
    name: "crash_gitlab_sync_replacement",
    provider: FakeProvider::GitLab,
    setup: upper_after_amended_lower,
    run: &["sync"],
    next: &["sync"],
    next_runs: 2,
    env: &[],
};

pub const CRASH_GITLAB_LAND_DIRECT: CrashFlow = CrashFlow {
    name: "crash_gitlab_land_direct",
    provider: FakeProvider::GitLab,
    setup: gitlab_synced_two,
    run: &["land", "--all", "--clean"],
    next: &["land", "--all", "--clean"],
    next_runs: 1,
    env: &[],
};

/// Trains off, so each MR merges directly in the one run; `next` finds nothing left to land
/// (`next_runs = 1`).
pub const CRASH_GITLAB_LAND_NO_SQUASH: CrashFlow = CrashFlow {
    name: "crash_gitlab_land_no_squash",
    provider: FakeProvider::GitLab,
    setup: gitlab_synced_two_mr_squash,
    run: &["land", "--all", "--clean", "--no-squash"],
    next: &["land", "--all", "--clean", "--no-squash"],
    next_runs: 1,
    env: &[],
};

/// `next_runs = 2`: an auto-merge request only queues, and land stops after queueing one MR. A
/// crash before the request reaches GitLab costs a run (the first `next` queues !102, the second
/// adopts it as merged and cleans), the way the train flow's crashes do; once the reference's
/// `next` has landed everything, a further run has nothing left to do.
pub const CRASH_GITLAB_LAND_AUTO_MERGE: CrashFlow = CrashFlow {
    name: "crash_gitlab_land_auto_merge",
    provider: FakeProvider::GitLab,
    setup: gitlab_auto_merge_after_first_land,
    run: &["land", "--all", "--clean", "--auto-merge"],
    next: &["land", "--all", "--clean", "--auto-merge"],
    next_runs: 2,
    env: &[],
};

/// `next_runs = 1`: with `--wait` one run queues each MR, waits for the train to merge it and
/// moves on, so the run lands the whole stack and `next` finds nothing left to land.
pub const CRASH_GITLAB_LAND_TRAIN_PIPELINE: CrashFlow = CrashFlow {
    name: "crash_gitlab_land_train_pipeline",
    provider: FakeProvider::GitLab,
    setup: gitlab_train_pipeline,
    run: &["land", "--all", "--clean", "--wait"],
    next: &["land", "--all", "--clean", "--wait"],
    next_runs: 1,
    env: &[],
};

/// The native flow's `run` and `next` read async-merge status without the real 2 s delay:
/// `GG_TEST_MERGE_ASYNC_POLLS` (debug builds only) zeroes the interval whenever it is set. 45 is
/// the default poll budget, so the pending read the flow sets is still followed in one run.
const NATIVE_MERGE_ENV: &[(&str, &str)] = &[("GG_TEST_MERGE_ASYNC_POLLS", "45")];

pub const CRASH_LAND_NATIVE_STACK: CrashFlow = CrashFlow {
    name: "crash_land_native_stack",
    provider: FakeProvider::GitHub,
    setup: native_synced_pending_merge,
    run: &["land", "--all", "--clean"],
    next: &["land", "--all", "--clean"],
    next_runs: 1,
    env: NATIVE_MERGE_ENV,
};

pub const CRASH_SYNC_NAV_TITLE: CrashFlow = CrashFlow {
    name: "crash_sync_nav_title",
    provider: FakeProvider::GitHub,
    setup: synced_three_nav_title,
    run: &["sync"],
    next: &["sync"],
    next_runs: 1,
    env: &[],
};

pub const CRASH_SYNC_NAV_NEW: CrashFlow = CrashFlow {
    name: "crash_sync_nav_new",
    provider: FakeProvider::GitHub,
    setup: three_commit_stack_nav,
    run: &["sync"],
    next: &["sync"],
    next_runs: 1,
    env: &[],
};

pub const CRASH_SYNC_NAV_SHRINK: CrashFlow = CrashFlow {
    name: "crash_sync_nav_shrink",
    provider: FakeProvider::GitHub,
    setup: synced_two_nav_dropped_top,
    run: &["sync"],
    next: &["sync"],
    next_runs: 1,
    env: &[],
};

pub const CRASH_SYNC_AFTER_LAND: CrashFlow = CrashFlow {
    name: "crash_sync_after_land",
    provider: FakeProvider::GitHub,
    setup: synced_two_after_first_land,
    run: &["sync"],
    next: &["sync"],
    next_runs: 1,
    env: &[],
};

pub const CRASH_SYNC_REBASE_BASE: CrashFlow = CrashFlow {
    name: "crash_sync_rebase_base",
    provider: FakeProvider::GitHub,
    setup: synced_three_dropped_middle,
    run: &["sync"],
    next: &["sync"],
    next_runs: 1,
    env: &[],
};

pub const CRASH_GITLAB_SYNC_NAV_TITLE: CrashFlow = CrashFlow {
    name: "crash_gitlab_sync_nav_title",
    provider: FakeProvider::GitLab,
    setup: gitlab_synced_three_nav_title,
    run: &["sync"],
    next: &["sync"],
    next_runs: 1,
    env: &[],
};

pub const CRASH_GITLAB_SYNC_NAV_NEW: CrashFlow = CrashFlow {
    name: "crash_gitlab_sync_nav_new",
    provider: FakeProvider::GitLab,
    setup: three_commit_stack_nav,
    run: &["sync"],
    next: &["sync"],
    next_runs: 1,
    env: &[],
};

pub const CRASH_GITLAB_SYNC_NAV_SHRINK: CrashFlow = CrashFlow {
    name: "crash_gitlab_sync_nav_shrink",
    provider: FakeProvider::GitLab,
    setup: synced_two_nav_dropped_top,
    run: &["sync"],
    next: &["sync"],
    next_runs: 1,
    env: &[],
};

pub const CRASH_GITLAB_SYNC_REBASE_BASE: CrashFlow = CrashFlow {
    name: "crash_gitlab_sync_rebase_base",
    provider: FakeProvider::GitLab,
    setup: synced_three_dropped_middle,
    run: &["sync"],
    next: &["sync"],
    next_runs: 1,
    env: &[],
};

pub const ALL_FLOWS: &[&CrashFlow] = &[
    &CRASH_SYNC_NEW_STACK,
    &CRASH_SYNC_AMEND,
    &CRASH_LAND_ALL_CLEAN,
    &CRASH_LAND_THEN_CLEAN,
    &CRASH_GITLAB_LAND_TRAIN,
    &CRASH_GITLAB_SYNC,
    &CRASH_SYNC_REPLACEMENT,
    &CRASH_GITLAB_SYNC_REPLACEMENT,
    &CRASH_GITLAB_LAND_DIRECT,
    &CRASH_LAND_NATIVE_STACK,
    &CRASH_GITLAB_LAND_NO_SQUASH,
    &CRASH_GITLAB_LAND_AUTO_MERGE,
    &CRASH_GITLAB_LAND_TRAIN_PIPELINE,
    &CRASH_SYNC_NAV_TITLE,
    &CRASH_SYNC_NAV_NEW,
    &CRASH_SYNC_NAV_SHRINK,
    &CRASH_SYNC_AFTER_LAND,
    &CRASH_SYNC_REBASE_BASE,
    &CRASH_GITLAB_SYNC_NAV_TITLE,
    &CRASH_GITLAB_SYNC_NAV_NEW,
    &CRASH_GITLAB_SYNC_NAV_SHRINK,
    &CRASH_GITLAB_SYNC_REBASE_BASE,
];

macro_rules! crash_tests {
    ($($test:ident => $flow:ident;)*) => {$(
        #[test]
        fn $test() {
            if skip_release_candidate() {
                return;
            }
            check_crash_flow(&$flow);
        }
    )*};
}

crash_tests! {
    crash_sync_new_stack => CRASH_SYNC_NEW_STACK;
    crash_sync_amend => CRASH_SYNC_AMEND;
    crash_land_all_clean => CRASH_LAND_ALL_CLEAN;
    crash_land_then_clean => CRASH_LAND_THEN_CLEAN;
    crash_gitlab_sync => CRASH_GITLAB_SYNC;
    crash_sync_replacement => CRASH_SYNC_REPLACEMENT;
    crash_gitlab_sync_replacement => CRASH_GITLAB_SYNC_REPLACEMENT;
    crash_gitlab_land_direct => CRASH_GITLAB_LAND_DIRECT;
    crash_land_native_stack => CRASH_LAND_NATIVE_STACK;
    crash_gitlab_land_no_squash => CRASH_GITLAB_LAND_NO_SQUASH;
    crash_gitlab_land_auto_merge => CRASH_GITLAB_LAND_AUTO_MERGE;
    crash_gitlab_land_train_pipeline => CRASH_GITLAB_LAND_TRAIN_PIPELINE;
    crash_sync_nav_title => CRASH_SYNC_NAV_TITLE;
    crash_sync_nav_new => CRASH_SYNC_NAV_NEW;
    crash_sync_nav_shrink => CRASH_SYNC_NAV_SHRINK;
    crash_sync_after_land => CRASH_SYNC_AFTER_LAND;
    crash_sync_rebase_base => CRASH_SYNC_REBASE_BASE;
    crash_gitlab_sync_nav_title => CRASH_GITLAB_SYNC_NAV_TITLE;
    crash_gitlab_sync_nav_new => CRASH_GITLAB_SYNC_NAV_NEW;
    crash_gitlab_sync_nav_shrink => CRASH_GITLAB_SYNC_NAV_SHRINK;
    crash_gitlab_sync_rebase_base => CRASH_GITLAB_SYNC_REBASE_BASE;
}

/// Every GG-ID in the repo's history, mapped to the subject of the commit that carries it
/// (`Add a`, ...). Subjects are the same in every world; GG-IDs are random.
fn gg_id_subjects(w: &World) -> HashMap<String, String> {
    let log = w.git(&["log", "--all", "--format=%x01%s%n%B"]);
    let mut map = HashMap::new();
    for commit in log.split('\u{1}').filter(|c| !c.is_empty()) {
        let subject = commit.lines().next().unwrap_or_default().to_string();
        for id in commit.lines().filter_map(|l| l.strip_prefix("GG-ID: ")) {
            map.insert(id.trim().to_string(), subject.clone());
        }
    }
    map
}

/// GitLab merge train: each `land --all --clean` moves one MR of the 2-MR train (the first only
/// queues !101, the second lands it and adds !102, the third lands !102 and cleans), so the first
/// run is part of the setup and the crashed run and `next` are the second and third. It takes
/// part in `trace_is_stable_across_clean_runs` and `every_flow_passes_the_bypass_check` too.
#[test]
fn crash_gitlab_land_train() {
    if skip_release_candidate() {
        return;
    }
    check_crash_flow(&CRASH_GITLAB_LAND_TRAIN);
}

/// The bypass check on a clean traced run of every flow, so a flow's mutating calls are all traced
/// change points even when only its own crash test would otherwise check them.
#[test]
fn every_flow_passes_the_bypass_check() {
    if skip_release_candidate() {
        return;
    }
    let failures: Vec<String> = ALL_FLOWS
        .iter()
        .filter_map(|flow| {
            bypass_check(flow, &[])
                .err()
                .map(|e| format!("{}: {e}", flow.name))
        })
        .collect();
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// The raw trace of one uninterrupted traced `run`, with each GG-ID replaced by the subject of
/// its commit (`<Add a>`). Unlike [`crate::oracle::read_trace`], which numbers GG-IDs by first
/// appearance, this keeps two calls swapped between runs distinguishable. The mapping is taken
/// before and after `run`, since `run` may assign the GG-IDs (first sync) or land the stack.
fn trace_by_commit_subject(flow: &CrashFlow) -> Vec<String> {
    let w = fresh_world(flow);
    let mut subjects = gg_id_subjects(&w);
    let trace = w.root.path().join("trace");
    flow.gg(
        &w,
        flow.run,
        &[("GG_TEST_TRACE_CHANGES", trace.to_str().unwrap())],
    )
    .ok(&format!("{}: traced run {:?}", flow.name, flow.run));
    subjects.extend(gg_id_subjects(&w));
    let gg_id = Regex::new(r"\bc-[0-9a-f]{7}\b").unwrap();
    fs::read_to_string(&trace)
        .unwrap_or_default()
        .lines()
        .map(|line| {
            gg_id
                .replace_all(line, |c: &regex::Captures| match subjects.get(&c[0]) {
                    Some(subject) => format!("<{subject}>"),
                    None => format!("<unknown:{}>", &c[0]),
                })
                .into_owned()
        })
        .collect()
}

/// Review Focus 2: change point `n` must name the same call in every run, so each flow's trace
/// is identical over two uninterrupted runs.
#[test]
fn trace_is_stable_across_clean_runs() {
    if skip_release_candidate() {
        return;
    }
    for flow in ALL_FLOWS {
        let first = trace_by_commit_subject(flow);
        let second = trace_by_commit_subject(flow);
        assert!(!first.is_empty(), "{}: no change points traced", flow.name);
        assert!(
            !first.iter().any(|l| l.contains("<unknown:")),
            "{}: trace names a GG-ID no commit carries: {first:#?}",
            flow.name
        );
        assert_eq!(
            first, second,
            "{}: change-point trace differs between two clean runs",
            flow.name
        );
    }
}

/// The replacement flows exist to reach the review-creation and replaced-review follow-up
/// kinds. If their setup drifts so the reference run stops creating a review and commenting on
/// and closing the one it replaced, they would still pass while covering nothing.
#[test]
fn replacement_flows_reach_creation_and_followup_kinds() {
    if skip_release_candidate() {
        return;
    }
    for flow in [&CRASH_SYNC_REPLACEMENT, &CRASH_GITLAB_SYNC_REPLACEMENT] {
        let trace = trace_by_commit_subject(flow);
        for kind in ["pr_create", "comment_create", "pr_close"] {
            assert!(
                trace
                    .iter()
                    .any(|line| line.split('\t').nth(1) == Some(kind)),
                "{}: reference trace never reaches `{kind}`: {trace:#?}",
                flow.name
            );
        }
    }
}

/// The sync flows exist to reach sync's convergent remote changes: the leased push, title, body
/// and base edits, and nav comment create, update and delete, on both forges. `pr_base` from E
/// (after a land) is required on GitHub only. If their setup drifts (nav comments or title
/// updates off, nothing to retarget), they would still pass while covering none of them.
#[test]
fn sync_flows_reach_convergent_points() {
    if skip_release_candidate() {
        return;
    }
    let kind_of = |line: &String| line.split('\t').nth(1).map(str::to_string);
    let mut reached: HashMap<&str, Vec<String>> = HashMap::new();
    for (provider, flows) in [
        (
            "github",
            &[
                &CRASH_SYNC_NAV_TITLE,
                &CRASH_SYNC_NAV_NEW,
                &CRASH_SYNC_NAV_SHRINK,
                &CRASH_SYNC_AFTER_LAND,
                &CRASH_SYNC_REBASE_BASE,
            ][..],
        ),
        (
            "gitlab",
            &[
                &CRASH_GITLAB_SYNC_NAV_TITLE,
                &CRASH_GITLAB_SYNC_NAV_NEW,
                &CRASH_GITLAB_SYNC_NAV_SHRINK,
                &CRASH_GITLAB_SYNC_REBASE_BASE,
            ][..],
        ),
    ] {
        let kinds = reached.entry(provider).or_default();
        for flow in flows {
            kinds.extend(trace_by_commit_subject(flow).iter().filter_map(kind_of));
        }
    }
    for (provider, kinds) in &reached {
        for kind in [
            "git_push",
            "pr_title",
            "pr_body",
            "pr_base",
            "comment_create",
            "comment_update",
            "comment_delete",
        ] {
            assert!(
                kinds.iter().any(|k| k == kind),
                "{provider}: no sync flow's reference trace reaches `{kind}`: {kinds:#?}"
            );
        }
    }
    // E: the base edit after a land is its own call site, so its flow must reach it by itself.
    // Its reference trace is exactly that one point: a drift back to the entry loop's `pr_base`
    // (D) would add a push or change the target.
    let after_land = trace_by_commit_subject(&CRASH_SYNC_AFTER_LAND);
    let points: Vec<(&str, &str)> = after_land
        .iter()
        .map(|line| {
            let fields: Vec<&str> = line.split('\t').collect();
            (fields[1], fields[2])
        })
        .collect();
    assert_eq!(
        points,
        [("pr_base", "#102")],
        "crash_sync_after_land: reference trace is not the after-land retarget alone: \
         {after_land:#?}"
    );
}

/// The direct-merge flows exist to reach the merge change points: GitLab's `glab mr merge`
/// (`pr_merge`), and on a GitHub native stack the refused synchronous merge (`pr_merge`) and the
/// `merge-async` PUT (`pr_merge_async`). If their setup drifts (trains on, native stacks off),
/// they would still pass while covering none of them.
#[test]
fn direct_merge_flows_reach_merge_points() {
    if skip_release_candidate() {
        return;
    }
    for (flow, kinds) in [
        (&CRASH_GITLAB_LAND_DIRECT, &["pr_merge"][..]),
        (
            &CRASH_LAND_NATIVE_STACK,
            &["pr_merge", "pr_merge_async"][..],
        ),
    ] {
        let trace = trace_by_commit_subject(flow);
        for kind in kinds {
            assert!(
                trace
                    .iter()
                    .any(|line| line.split('\t').nth(1) == Some(*kind)),
                "{}: reference trace never reaches `{kind}`: {trace:#?}",
                flow.name
            );
        }
    }
}

/// The GitLab landing flows exist to reach the GitLab landing requests: turning MR squash off
/// (`mr_squash`), queueing auto-merge (`auto_merge`), starting a required pipeline
/// (`mr_pipeline`) and queueing on the merge train (`train_add`). If their setup drifts (MR squash
/// off, CI green, a pipeline already running, trains off), they would still pass while covering
/// none of them.
#[test]
fn gitlab_flows_reach_their_points() {
    if skip_release_candidate() {
        return;
    }
    for (flow, kinds) in [
        (&CRASH_GITLAB_LAND_NO_SQUASH, &["mr_squash", "pr_merge"][..]),
        (&CRASH_GITLAB_LAND_AUTO_MERGE, &["auto_merge"][..]),
        (
            &CRASH_GITLAB_LAND_TRAIN_PIPELINE,
            &["mr_pipeline", "train_add"][..],
        ),
        (&CRASH_GITLAB_LAND_TRAIN, &["train_add"][..]),
    ] {
        let trace = trace_by_commit_subject(flow);
        for kind in kinds {
            assert!(
                trace
                    .iter()
                    .any(|line| line.split('\t').nth(1) == Some(*kind)),
                "{}: reference trace never reaches `{kind}`: {trace:#?}",
                flow.name
            );
        }
    }
}

/// R6/R7: a crash right after GitHub accepted the first `merge-async` request leaves it pending
/// (the flow keeps it pending for one status read). The next land's PUT gets the 409 that names
/// the pending request and follows it: every PR merges once and GitHub issued one request per
/// PR, so no second merge was accepted.
#[test]
fn native_rerun_adopts_the_pending_merge_request() {
    if skip_release_candidate() {
        return;
    }
    let flow = &CRASH_LAND_NATIVE_STACK;
    let points = bypass_check(flow, &[]).unwrap_or_else(|e| panic!("{e}"));
    let first_async = points
        .iter()
        .find(|p| p.kind == "pr_merge_async")
        .expect("the native flow reaches pr_merge_async");

    let w = fresh_world(flow);
    let crash_at = format!("{}:after_apply", first_async.n);
    let crashed = flow.gg(&w, flow.run, &[("GG_TEST_CRASH_AT", crash_at.as_str())]);
    assert_eq!(crashed.signal, Some(6), "{}", crashed.stderr);
    let forge = w.forge();
    assert_eq!(forge["async"]["101"]["status"], "pending", "{forge}");
    assert_eq!(forge["prs"]["101"]["state"], "OPEN", "{forge}");

    let next = flow.gg(&w, flow.next, &[]);
    assert_eq!(next.code, 0, "{}\n{}", next.stdout, next.stderr);
    let forge = w.forge();
    for pr in ["101", "102"] {
        assert_eq!(forge["prs"][pr]["state"], "MERGED", "{forge}");
        assert_eq!(
            forge["merges"][pr], 1,
            "{pr} merged more than once: {forge}"
        );
    }
    // One accepted request per PR: the rerun's PUT for #101 was answered 409, not accepted.
    assert_eq!(forge["next_uuid"], 2, "{forge}");
    assert_eq!(forge["async"]["101"]["uuid"], "u-101-1", "{forge}");
}
