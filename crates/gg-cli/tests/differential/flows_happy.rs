//! Happy flows the audit confirmed. All must match the baseline with no expected-difference entries.

use serde_json::json;

use crate::harness::{run_flow, snapshot, Bin, FakeProvider, World};

pub const FLOW_NAMES: &[&str] = &[
    "first_sync_four_entries",
    "resync_after_amend",
    "resync_after_reorder",
    "resync_after_gg_drop",
    "sync_after_land_squash",
    "land_single",
    "land_all_clean",
    "land_all_no_clean",
    "clean_merged_stack",
];

/// Create stack `feat` with four commits (a..d) and sync it.
fn synced_stack(w: &World, b: Bin) {
    w.gg(b, &["co", "feat"]).ok("gg co feat");
    for x in ["a", "b", "c", "d"] {
        w.commit(x, &format!("Add {x}"));
    }
    w.gg(b, &["sync", "--json"]).ok("first sync");
}

#[test]
fn diff_first_sync_four_entries() {
    run_flow("first_sync_four_entries", |w, b| {
        w.gg(b, &["co", "feat"]).ok("gg co feat");
        for x in ["a", "b", "c", "d"] {
            w.commit(x, &format!("Add {x}"));
        }
        let o = w.gg(b, &["sync", "--json"]);
        snapshot(w, &o)
    });
}

#[test]
fn diff_resync_after_amend() {
    run_flow("resync_after_amend", |w, b| {
        synced_stack(w, b);
        w.gg(b, &["mv", "2"]).ok("gg mv 2");
        w.write("b", "b amended\n");
        w.git(&["add", "-A"]);
        w.gg(b, &["sc"]).ok("gg sc");
        let o = w.gg(b, &["sync", "--json"]);
        snapshot(w, &o)
    });
}

#[test]
fn diff_resync_after_reorder() {
    run_flow("resync_after_reorder", |w, b| {
        synced_stack(w, b);
        w.gg(b, &["reorder", "--order", "2,1,3,4", "--no-tui"])
            .ok("gg reorder");
        let o = w.gg(b, &["sync", "--json"]);
        snapshot(w, &o)
    });
}

#[test]
fn diff_resync_after_gg_drop() {
    run_flow("resync_after_gg_drop", |w, b| {
        synced_stack(w, b);
        w.gg(b, &["drop", "2", "--yes"]).ok("gg drop 2");
        let o = w.gg(b, &["sync", "--json"]);
        snapshot(w, &o)
    });
}

#[test]
fn diff_sync_after_land_squash() {
    run_flow("sync_after_land_squash", |w, b| {
        synced_stack(w, b);
        w.gg(b, &["land", "--json"]).ok("gg land");
        let o = w.gg(b, &["sync", "--json"]);
        snapshot(w, &o)
    });
}

#[test]
fn diff_land_single() {
    run_flow("land_single", |w, b| {
        synced_stack(w, b);
        let o = w.gg(b, &["land", "--json"]);
        snapshot(w, &o)
    });
}

#[test]
fn diff_land_all_clean() {
    run_flow("land_all_clean", |w, b| {
        synced_stack(w, b);
        let o = w.gg(b, &["land", "--all", "--clean", "--json"]);
        snapshot(w, &o)
    });
}

#[test]
fn diff_land_all_no_clean() {
    run_flow("land_all_no_clean", |w, b| {
        synced_stack(w, b);
        let o = w.gg(b, &["land", "--all", "--no-clean", "--json"]);
        snapshot(w, &o)
    });
}

#[test]
fn diff_clean_merged_stack() {
    run_flow("clean_merged_stack", |w, b| {
        synced_stack(w, b);
        // Every PR was merged on the forge (web UI); gg still tracks them.
        for n in 101..=104 {
            w.forge_edit(n, json!({ "state": "MERGED" }));
        }
        // `gg clean` skips the stack that is currently checked out.
        w.git(&["checkout", "-q", "main"]);
        let o = w.gg(b, &["clean", "--all", "--json"]);
        snapshot(w, &o)
    });
}

/// Smoke test for the GitLab fake (candidate only, no baseline needed): a first sync must
/// create four MRs through `glab`.
#[test]
fn glab_fake_supports_first_sync() {
    let w = World::new(FakeProvider::GitLab);
    w.gg(Bin::Candidate, &["co", "feat"]).ok("gg co feat");
    for x in ["a", "b", "c", "d"] {
        w.commit(x, &format!("Add {x}"));
    }
    let o = w.gg(Bin::Candidate, &["sync", "--json"]).ok("gg sync");
    let entries = o.json.as_ref().unwrap()["sync"]["entries"]
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(entries.len(), 4, "{}", o.stdout);
    assert!(
        entries.iter().all(|e| e["action"] == "created"),
        "{}",
        o.stdout
    );
    assert_eq!(w.forge()["prs"].as_object().unwrap().len(), 4);
}

/// Candidate-only check of the harness itself: an injected failure is consumed once, and
/// `provider_calls` records every attempt. (`auth status` is used because a failed `pr create`
/// is itself a recorded regression, so a retry after it does not succeed on v0.10.11.)
#[test]
fn injected_failure_is_consumed_once_and_calls_are_logged() {
    let w = World::new(FakeProvider::GitHub);
    w.gg(Bin::Candidate, &["co", "feat"]).ok("gg co feat");
    w.commit("a", "Add a");
    w.provider_calls();
    w.inject_failure("auth status", "injected: not logged in", 1, 1);
    let first = w.gg(Bin::Candidate, &["sync", "--json"]);
    assert_ne!(first.code, 0, "{}", first.stdout);
    let first_calls = w.provider_calls();
    assert_eq!(
        first_calls.iter().filter(|c| *c == "auth status").count(),
        1,
        "{first_calls:?}"
    );
    assert!(w.forge()["prs"].as_object().is_none_or(|p| p.is_empty()));
    let second = w.gg(Bin::Candidate, &["sync", "--json"]);
    assert_eq!(second.code, 0, "{}\n{}", second.stdout, second.stderr);
    let second_calls = w.provider_calls();
    assert!(
        second_calls.iter().any(|c| c.starts_with("pr create")),
        "{second_calls:?}"
    );
    assert_eq!(w.forge()["prs"].as_object().unwrap().len(), 1);
}
