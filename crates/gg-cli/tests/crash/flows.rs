//! The baseline crash flows: sync, land and clean on the GitHub and GitLab fakes. Each flow is
//! crashed at every change point and phase; failures are ratcheted in `known-failures.toml`.

use std::collections::HashMap;
use std::fs;

use regex::Regex;
use serde_json::json;

use crate::harness::{Bin, FakeProvider, World};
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

/// Synced 2-stack landed uninterrupted with `land --all --no-clean`, leaving the landed entries'
/// remote branch deletions queued for `gg clean`.
fn landed_two_no_clean(w: &World) {
    synced_n(w, 2);
    w.gg(Bin::Candidate, &["land", "--all", "--no-clean"])
        .ok("gg land --all --no-clean");
}

/// GitLab project with merge trains on, synced 2-stack.
fn gitlab_train_synced_two(w: &World) {
    w.forge_setting("merge_trains_enabled", json!(true));
    synced_n(w, 2);
}

pub const CRASH_SYNC_NEW_STACK: CrashFlow = CrashFlow {
    name: "crash_sync_new_stack",
    provider: FakeProvider::GitHub,
    setup: three_commit_stack,
    run: &["sync"],
    next: &["sync"],
};

pub const CRASH_SYNC_AMEND: CrashFlow = CrashFlow {
    name: "crash_sync_amend",
    provider: FakeProvider::GitHub,
    setup: synced_three_amend_middle,
    run: &["sync"],
    next: &["sync"],
};

pub const CRASH_LAND_ALL_CLEAN: CrashFlow = CrashFlow {
    name: "crash_land_all_clean",
    provider: FakeProvider::GitHub,
    setup: synced_three,
    run: &["land", "--all", "--clean"],
    next: &["land", "--all", "--clean"],
};

pub const CRASH_LAND_THEN_CLEAN: CrashFlow = CrashFlow {
    name: "crash_land_then_clean",
    provider: FakeProvider::GitHub,
    setup: landed_two_no_clean,
    run: &["clean", "--all"],
    next: &["clean", "--all"],
};

pub const CRASH_GITLAB_LAND_TRAIN: CrashFlow = CrashFlow {
    name: "crash_gitlab_land_train",
    provider: FakeProvider::GitLab,
    setup: gitlab_train_synced_two,
    run: &["land", "--all", "--clean"],
    next: &["land", "--all", "--clean"],
};

pub const CRASH_GITLAB_SYNC: CrashFlow = CrashFlow {
    name: "crash_gitlab_sync",
    provider: FakeProvider::GitLab,
    setup: two_commit_stack,
    run: &["sync"],
    next: &["sync"],
};

pub const ALL_FLOWS: &[&CrashFlow] = &[
    &CRASH_SYNC_NEW_STACK,
    &CRASH_SYNC_AMEND,
    &CRASH_LAND_ALL_CLEAN,
    &CRASH_LAND_THEN_CLEAN,
    &CRASH_GITLAB_LAND_TRAIN,
    &CRASH_GITLAB_SYNC,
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

/// Ignored (R10): the uninterrupted reference itself is not clean. With merge trains, each
/// `land --all --clean` queues one MR; the second run lands !101 (queueing its branch deletion)
/// and adds !102 to the train; later runs print "MR !102 (Add b) — already merged" but keep !102
/// mapped, never queue its deletion and never drain !101's. Only `gg clean --all` drains it.
/// After the deletions migration the reference still does not end clean (!101's `remote_deletion`
/// stays `planned` and owed), so the test stays ignored until that is fixed. The flow still takes part in
/// `trace_is_stable_across_clean_runs` and `every_flow_passes_the_bypass_check`.
#[test]
#[ignore = "reference not clean: uninterrupted `land --all --clean` x2 with merge trains leaves !101's deletion queued and keeps !102 mapped after \"already merged\"; its remote_deletion for !101 stays planned and owed (PR 2 did not change this); un-ignore once the reference ends clean"]
fn crash_gitlab_land_train() {
    if skip_release_candidate() {
        return;
    }
    check_crash_flow(&CRASH_GITLAB_LAND_TRAIN);
}

/// The bypass check on a clean traced run of every flow, including the ignored
/// `crash_gitlab_land_train`, whose crash test would otherwise be the only place it ran.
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
    w.gg_env(
        Bin::Candidate,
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
