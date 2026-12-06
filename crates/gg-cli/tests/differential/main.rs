//! Differential release tests.
//!
//! Each flow runs the same script against a baseline `gg` binary (`GG_BASELINE_BIN`, the previous
//! release) and the candidate, then compares the normalised observations. Differences must be
//! listed in `expected-differences.toml`. Without `GG_BASELINE_BIN` the flows skip.
//!
//! The forge fakes are Python 3 scripts, so the whole target is unix-only.
#![cfg(unix)]

mod flows_compat;
mod flows_happy;
mod flows_regressions;
mod harness;
#[path = "../common/pending_markers.rs"]
#[allow(dead_code)]
mod pending_markers;

/// Every flow name; `expected-differences.toml` may only refer to these.
pub fn all_flow_names() -> Vec<&'static str> {
    let mut names = Vec::new();
    names.extend_from_slice(flows_happy::FLOW_NAMES);
    names.extend_from_slice(flows_regressions::FLOW_NAMES);
    names
}
