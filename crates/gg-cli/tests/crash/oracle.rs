//! Crash oracle: kill `gg` at every remote change point of a flow, let the next command recover,
//! and require the same remote state as an uninterrupted run, a readable config and no leftover
//! markers. Failures are ratcheted against `known-failures.toml`.

use std::collections::HashMap;
use std::fs;
use std::path::Path;

use regex::Regex;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::harness::{snapshot, Bin, FakeProvider, Outcome, World};

const KNOWN_FAILURES: &str = include_str!("known-failures.toml");

/// The signal `std::process::abort()` raises: what the change-point hook ends `gg` with at the
/// `before_apply`, `after_apply` and `after_settle` phases. 6 on Linux and macOS.
const SIGABRT: i32 = 6;

/// Config fields that record unfinished remote work. After recovery every one must be absent or
/// empty, wherever it sits in the config (per stack or top level).
pub const MARKER_FIELDS: &[&str] = &[
    "review_creation_intents",
    "direct_merge_attempt",
    "gitlab_landing_attempt",
    "gitlab_merge_train_queue_attempt",
    "replacement_followups",
    "land_maintenance",
    "pending_remote_branch_deletions",
    "pending_remote_changes",
];

/// One crash scenario: `setup` builds the world, `run` is the command that gets killed, `next` is
/// the command a user would run afterwards.
pub struct CrashFlow {
    pub name: &'static str,
    pub provider: FakeProvider,
    pub setup: fn(&World),
    pub run: &'static [&'static str],
    pub next: &'static [&'static str],
    /// How many times the crashed path runs `next` before judging (the reference runs it once).
    /// 1 unless the flow needs more runs to finish what one uncrashed run does: a GitLab merge
    /// train queues one MR per `land` run without `--wait`, so that flow declares 2. Every
    /// non-final declared run must exit 0 ([`declared_run_failure`]). The spec §5 retry (one
    /// more run after a non-zero exit with a retry note) applies only after the final declared
    /// run, so a flow runs `next` at most `next_runs + 1` times; for a 1-run flow that is
    /// exactly spec §5 ("at most twice").
    pub next_runs: usize,
    /// Environment for every `run` and `next` of this flow (setup excluded), under the crash
    /// hook's own variables. Empty for most flows.
    pub env: &'static [(&'static str, &'static str)],
}

impl CrashFlow {
    /// Run the candidate `gg` with `args` in `w`, with the flow's [`CrashFlow::env`] and `extra`.
    pub fn gg(&self, w: &World, args: &[&str], extra: &[(&str, &str)]) -> Outcome {
        let mut env: Vec<(&str, &str)> = self.env.to_vec();
        env.extend_from_slice(extra);
        w.gg_env(Bin::Candidate, args, &env)
    }
}

/// Where the crash happens relative to the change point (`GG_TEST_CRASH_AT` phase).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    BeforeApply,
    AfterApply,
    LostResponse,
}

impl Phase {
    pub const ALL: [Phase; 3] = [Phase::BeforeApply, Phase::AfterApply, Phase::LostResponse];

    pub fn as_str(self) -> &'static str {
        match self {
            Phase::BeforeApply => "before_apply",
            Phase::AfterApply => "after_apply",
            Phase::LostResponse => "lost_response",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Verdict {
    Converged,
    /// Forge, remote refs or the config's stack mappings differ from the uninterrupted run, or
    /// `next` failed without telling the user to rerun it.
    Diverged(String),
    /// A marker field or a `pending` operation record survived recovery.
    LeftMarkers(String),
    /// `config.json` or an operation record does not parse.
    Unreadable(String),
}

impl Verdict {
    /// The variant name used in `known-failures.toml`.
    pub fn label(&self) -> &'static str {
        match self {
            Verdict::Converged => "converged",
            Verdict::Diverged(_) => "diverged",
            Verdict::LeftMarkers(_) => "left_markers",
            Verdict::Unreadable(_) => "unreadable",
        }
    }

    fn detail(&self) -> &str {
        match self {
            Verdict::Converged => "",
            Verdict::Diverged(d) | Verdict::LeftMarkers(d) | Verdict::Unreadable(d) => d,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PointResult {
    pub n: usize,
    pub kind: String,
    /// The change point's target with GG-IDs numbered by first appearance (`<gg:0>`), so it is
    /// stable across worlds.
    pub target: String,
    pub phase: Phase,
    pub outcome: Verdict,
}

/// One traced change point, target normalised.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TracePoint {
    pub n: usize,
    pub kind: String,
    pub target: String,
    /// The trace's fourth column: the point ran inside the executor's scope.
    pub inside_executor: bool,
}

/// Print a note and return true when the crash target cannot run: the change-point hook only
/// exists in debug builds, and `GG_CANDIDATE_BIN` may be a release binary. With
/// `GG_REQUIRE_CRASH` set (CI's crash job) it panics instead, so the job cannot pass by skipping.
pub fn skip_release_candidate() -> bool {
    let Some(reason) = release_candidate_reason(
        std::env::var_os("GG_CANDIDATE_BIN").is_some(),
        cfg!(debug_assertions),
    ) else {
        return false;
    };
    assert!(
        std::env::var_os("GG_REQUIRE_CRASH").is_none(),
        "GG_REQUIRE_CRASH is set but the crash test would be skipped: {reason}"
    );
    println!("skipping crash test: {reason}; the change-point hook is debug-only");
    true
}

/// Why the crash target cannot run against this candidate, if it cannot.
pub fn release_candidate_reason(candidate_bin_set: bool, debug: bool) -> Option<&'static str> {
    if candidate_bin_set {
        Some("GG_CANDIDATE_BIN is set (the candidate may be a release build)")
    } else if !debug {
        Some("the candidate is a release build")
    } else {
        None
    }
}

/// A world with `flow`'s setup done and the fakes' call logs cleared.
pub fn fresh_world(flow: &CrashFlow) -> World {
    let w = World::new(flow.provider);
    (flow.setup)(&w);
    // Only the `run` command's calls count for the bypass check.
    for log in ["log", "git-log"] {
        fs::write(w.state.join(log), "").unwrap();
    }
    w
}

/// The state a recovered world must share with the uninterrupted run: forge and remote refs,
/// normalised as in the differential harness, plus the config's [`stack_mappings`]. The command
/// output is left out, so it cannot renumber identifiers.
pub fn end_state(w: &World) -> Value {
    let none = Outcome {
        code: 0,
        signal: None,
        stdout: String::new(),
        stderr: String::new(),
        json: None,
    };
    let observed = snapshot(w, &none);
    json!({
        "forge": observed.forge,
        "remote_refs": observed.remote_refs,
        "stacks": stack_mappings(w),
    })
}

/// The config's stacks, normalised so worlds compare: every stack that exists, each with its
/// `mrs` mapping keyed by the subject of the commit carrying the GG-ID (`Add a`) instead of the
/// random GG-ID. A GG-ID no commit or review names stays visible as `<unknown:c-...>`. `null`
/// when `config.json` is missing or unreadable ([`judge`] reports that first).
pub fn stack_mappings(w: &World) -> Value {
    let Some(config) = fs::read_to_string(w.repo.join(".git/gg/config.json"))
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
    else {
        return Value::Null;
    };
    let subjects = gg_id_subjects(w);
    let mut stacks = serde_json::Map::new();
    if let Some(map) = config.get("stacks").and_then(Value::as_object) {
        for (name, stack) in map {
            let mut mrs = serde_json::Map::new();
            if let Some(m) = stack.get("mrs").and_then(Value::as_object) {
                for (gg_id, number) in m {
                    let key = subjects
                        .get(gg_id)
                        .cloned()
                        .unwrap_or_else(|| format!("<unknown:{gg_id}>"));
                    mrs.insert(key, number.clone());
                }
            }
            stacks.insert(name.clone(), json!({ "mrs": mrs }));
        }
    }
    Value::Object(stacks)
}

/// GG-ID to commit subject: first from the local branches, which hold each entry as it stands
/// now; then, for a GG-ID no local branch carries, from every commit the repository still reaches
/// (refs and reflogs, the oldest commit's subject); then from the forge's reviews (the head branch
/// names the GG-ID, the title is the subject).
///
/// A reworded entry's old commit keeps its GG-ID in the reflog. Naming the entry by that commit
/// made the name depend on git's order for commits that share a committer second, which differs
/// between a crashed world and the reference, so a converged run could read as diverged.
fn gg_id_subjects(w: &World) -> HashMap<String, String> {
    let gg_id = Regex::new(r"\bc-[0-9a-f]{7}\b").unwrap();
    let mut map = HashMap::new();
    for (id, subject) in commit_gg_ids(w, &["--branches"]) {
        map.entry(id).or_insert(subject);
    }
    let mut reachable = HashMap::new();
    for (id, subject) in commit_gg_ids(w, &["--all", "--reflog"]) {
        reachable.insert(id, subject);
    }
    for (id, subject) in reachable {
        map.entry(id).or_insert(subject);
    }
    let forge = w.forge();
    for pr in forge["prs"]
        .as_object()
        .into_iter()
        .flat_map(|p| p.values())
    {
        let (Some(head), Some(title)) = (pr["head"].as_str(), pr["title"].as_str()) else {
            continue;
        };
        for id in gg_id.find_iter(head) {
            map.entry(id.as_str().to_string())
                .or_insert_with(|| title.to_string());
        }
    }
    map
}

/// `(GG-ID, subject)` for every GG-ID trailer in the commits `revs` reach, newest commit first.
fn commit_gg_ids(w: &World, revs: &[&str]) -> Vec<(String, String)> {
    let mut args = vec!["log"];
    args.extend_from_slice(revs);
    args.push("--format=%x01%s%n%B");
    let log = w.git_try(&args).unwrap_or_default();
    let mut ids = Vec::new();
    for commit in log.split('\u{1}').filter(|c| !c.is_empty()) {
        let subject = commit.lines().next().unwrap_or_default().to_string();
        for id in commit.lines().filter_map(|l| l.strip_prefix("GG-ID: ")) {
            ids.push((id.trim().to_string(), subject.clone()));
        }
    }
    ids
}

/// Parse a `GG_TEST_TRACE_CHANGES` file, numbering GG-IDs in targets by first appearance.
pub fn read_trace(path: &Path) -> Vec<TracePoint> {
    let gg_id = Regex::new(r"\bc-[0-9a-f]{7}\b").unwrap();
    let mut seen: Vec<String> = Vec::new();
    let text = fs::read_to_string(path).unwrap_or_default();
    text.lines()
        .map(|line| {
            let mut fields = line.splitn(4, '\t');
            let n = fields.next().unwrap_or_default();
            let kind = fields.next().unwrap_or_default().to_string();
            let target = fields.next().unwrap_or_default();
            let inside_executor = match fields.next() {
                Some("executor") => true,
                Some("outside") => false,
                other => panic!("bad trace line {line:?}: scope column {other:?}"),
            };
            let target = gg_id
                .replace_all(target, |c: &regex::Captures| {
                    let id = c[0].to_string();
                    let i = seen.iter().position(|s| *s == id).unwrap_or_else(|| {
                        seen.push(id);
                        seen.len() - 1
                    });
                    format!("<gg:{i}>")
                })
                .into_owned();
            TracePoint {
                n: n.parse()
                    .unwrap_or_else(|_| panic!("bad trace line {line:?}")),
                kind,
                target,
                inside_executor,
            }
        })
        .collect()
}

/// The trace's points counted by class, as `World::mutating_calls_by_class` classifies the calls:
/// `git_delete` and `git_push` are their own classes, every other kind is a `forge` call.
fn traced_classes(points: &[TracePoint]) -> std::collections::BTreeMap<&'static str, usize> {
    let mut classes = std::collections::BTreeMap::new();
    for p in points {
        let class = match p.kind.as_str() {
            "git_delete" => "git_delete",
            "git_push" => "git_push",
            _ => "forge",
        };
        *classes.entry(class).or_insert(0) += 1;
    }
    classes
}

/// Require the fakes' mutating calls and the trace to agree class by class.
pub fn compare_classes(
    mutating: &std::collections::BTreeMap<&'static str, usize>,
    points: &[TracePoint],
) -> Result<(), String> {
    let traced = traced_classes(points);
    if *mutating != traced {
        return Err(format!(
            "mutating calls {mutating:?} != traced points {traced:?}"
        ));
    }
    Ok(())
}

/// Require every traced point to have run inside the executor's scope: a remote change outside
/// it bypasses the journal.
pub fn require_executor(points: &[TracePoint]) -> Result<(), String> {
    match points.iter().find(|p| !p.inside_executor) {
        Some(p) => Err(format!(
            "point {} ({} {}) ran outside the executor",
            p.n, p.kind, p.target
        )),
        None => Ok(()),
    }
}

/// Run setup and `run` with the trace on (plus `run_env`), and require that every mutating call
/// the fakes saw is a traced change point. Returns the trace.
pub fn bypass_check(flow: &CrashFlow, run_env: &[(&str, &str)]) -> Result<Vec<TracePoint>, String> {
    let w = fresh_world(flow);
    let trace = w.root.path().join("trace");
    let mut env = vec![("GG_TEST_TRACE_CHANGES", trace.to_str().unwrap())];
    env.extend_from_slice(run_env);
    flow.gg(&w, flow.run, &env)
        .ok(&format!("{}: traced run {:?}", flow.name, flow.run));
    let points = read_trace(&trace);
    compare_classes(&w.mutating_calls_by_class(), &points)?;
    require_executor(&points)?;
    Ok(points)
}

/// File names of the operation records in `.git/gg/operations` (`*.json`), sorted.
pub fn operation_record_names(w: &World) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(w.repo.join(".git/gg/operations"))
        .into_iter()
        .flatten()
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|x| x == "json"))
        .map(|p| p.file_name().unwrap().to_string_lossy().to_string())
        .collect();
    names.sort();
    names
}

/// Every problem in the persisted gg state, as a verdict. Never panics on bad files.
/// `crashed_records` are the operation records that existed before the recovery command ran: a
/// `pending` one among them belongs to the crashed process and counts as interrupted.
fn state_verdict(w: &World, crashed_records: &[String]) -> Verdict {
    let gg_dir = w.repo.join(".git/gg");
    let config = match fs::read_to_string(gg_dir.join("config.json")) {
        Ok(text) => match serde_json::from_str::<Value>(&text) {
            Ok(v) => v,
            Err(e) => return Verdict::Unreadable(format!("config.json: {e}")),
        },
        Err(e) => return Verdict::Unreadable(format!("config.json: {e}")),
    };
    let mut records = Vec::new();
    if let Ok(entries) = fs::read_dir(gg_dir.join("operations")) {
        let mut paths: Vec<_> = entries
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.extension().is_some_and(|x| x == "json"))
            .collect();
        paths.sort();
        for path in paths {
            let name = path.file_name().unwrap().to_string_lossy().to_string();
            let parsed = fs::read_to_string(&path)
                .map_err(|e| e.to_string())
                .and_then(|t| serde_json::from_str::<Value>(&t).map_err(|e| e.to_string()));
            match parsed {
                Ok(v) => records.push((name, v)),
                Err(e) => return Verdict::Unreadable(format!("operations/{name}: {e}")),
            }
        }
    }
    let mut left = Vec::new();
    find_markers(&config, "", &mut left);
    for (name, record) in &records {
        if record.get("status").and_then(Value::as_str) == Some("pending")
            && !crashed_records.contains(name)
        {
            left.push(format!("operations/{name} is pending"));
        }
    }
    if left.is_empty() {
        Verdict::Converged
    } else {
        Verdict::LeftMarkers(left.join("; "))
    }
}

fn find_markers(v: &Value, path: &str, out: &mut Vec<String>) {
    match v {
        Value::Object(map) => {
            for (k, x) in map {
                let here = format!("{path}/{k}");
                if MARKER_FIELDS.contains(&k.as_str()) && !is_empty(x) {
                    out.push(format!("{here} = {x}"));
                }
                find_markers(x, &here, out);
            }
        }
        Value::Array(items) => {
            for (i, x) in items.iter().enumerate() {
                find_markers(x, &format!("{path}/{i}"), out);
            }
        }
        _ => {}
    }
}

fn is_empty(v: &Value) -> bool {
    match v {
        Value::Null => true,
        Value::Array(a) => a.is_empty(),
        Value::Object(m) => m.is_empty(),
        Value::String(s) => s.is_empty(),
        _ => false,
    }
}

fn diff_paths(a: &Value, b: &Value, path: &str, out: &mut Vec<String>) {
    match (a, b) {
        (Value::Object(x), Value::Object(y)) => {
            let mut keys: Vec<&String> = x.keys().chain(y.keys()).collect();
            keys.sort();
            keys.dedup();
            for k in keys {
                let here = format!("{path}/{k}");
                match (x.get(k), y.get(k)) {
                    (Some(p), Some(q)) => diff_paths(p, q, &here, out),
                    _ => out.push(here),
                }
            }
        }
        _ if a != b => out.push(path.to_string()),
        _ => {}
    }
}

/// Judge a recovered world against the uninterrupted run's [`end_state`]. Precedence:
/// unreadable state, then a forge, remote-ref or stack-mapping difference, then leftover markers. `crashed_records` are the
/// [`operation_record_names`] taken after the crashed run, before recovery started.
pub fn judge(w: &World, clean: &Value, crashed_records: &[String]) -> Verdict {
    let state = state_verdict(w, crashed_records);
    if let Verdict::Unreadable(_) = state {
        return state;
    }
    let observed = end_state(w);
    if observed != *clean {
        let mut paths = Vec::new();
        diff_paths(clean, &observed, "", &mut paths);
        return Verdict::Diverged(format!("differs at {}", paths.join(", ")));
    }
    state
}

/// Whether `next`'s output tells the user to run a gg command again, the only case where spec §5
/// allows a second run. The wording is gg's own: "run `gg land` again", "then run `gg clean`
/// again", "sync again", "rerun `gg land`", "re-run", "it is safe to retry", "then retry". A
/// sentence that forbids a retry ("do not retry the merge") or reports one in progress
/// ("retrying...") does not count, and neither does a pointer to `gg reconcile`, which the spec
/// says recovery never needs.
pub fn asks_to_rerun(o: &Outcome) -> bool {
    let rerun = Regex::new(r"(?i)\b(again|rerun|re-run|retry)\b").unwrap();
    let forbidden = Regex::new(r"(?i)\b(do not|don't|never) retry\b").unwrap();
    [&o.stdout, &o.stderr]
        .iter()
        .flat_map(|text| text.lines())
        .any(|line| rerun.is_match(line) && !forbidden.is_match(line))
}

/// The verdict for a non-final declared `next` run `k` of `n` (1-based) that exited non-zero, or
/// `None` when it exited 0. A non-final run has no retry allowance, with or without a retry
/// note. Markers and records are checked only after the last run: an intermediate state of a
/// multi-run flow can hold in-flight queue state that the later runs are meant to finish.
pub fn declared_run_failure(k: usize, n: usize, o: &Outcome) -> Option<Verdict> {
    if o.code == 0 {
        return None;
    }
    let first_line = o
        .stderr
        .lines()
        .chain(o.stdout.lines())
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("");
    Some(Verdict::Diverged(format!(
        "declared next run {k} of {n} failed: exit {}: {first_line:?}",
        o.code
    )))
}

/// The verdict once `next` ran once (`first`), under Ruling R20:
/// - if the state then equals the reference ([`Verdict::Converged`]), the point converges
///   whatever `next`'s exit code (as for the reference's own `next`, R7);
/// - otherwise, if `next` exited non-zero with a retry note ([`asks_to_rerun`]), spec §5 allows
///   one more run, and the state after it decides;
/// - otherwise, a non-zero exit is [`Verdict::Diverged`] ("next failed without a retry note",
///   with the exit, the first output line and the verdict the state alone gets), unless the
///   state is unreadable, which wins. After exit 0 the state's verdict stands.
pub fn verdict_after_next(
    first: &Outcome,
    rerun: impl FnOnce(),
    mut judge: impl FnMut() -> Verdict,
) -> Verdict {
    let state = judge();
    if first.code == 0 || state == Verdict::Converged {
        return state;
    }
    if asks_to_rerun(first) {
        rerun();
        return judge();
    }
    if let Verdict::Unreadable(_) = state {
        return state;
    }
    let first_line = first
        .stderr
        .lines()
        .chain(first.stdout.lines())
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("");
    Verdict::Diverged(format!(
        "next failed without a retry note (exit {}: {first_line:?}); the state alone {}: {}",
        first.code,
        state.label(),
        state.detail()
    ))
}

/// Require that the crashed run reached the same change point `n` as the uninterrupted run.
/// A mismatch means change-point numbering depends on something other than the flow (iteration
/// order, timing), so `n` cannot name a call. That is a harness bug, never a verdict the ratchet
/// could list.
pub fn assert_same_point(flow: &str, expected: &TracePoint, hit: Option<&TracePoint>) {
    assert!(
        hit == Some(expected),
        "{flow}: nondeterministic change-point numbering: point {} was {hit:?} in the crashed run, \
         not {expected:?} as in the uninterrupted run",
        expected.n
    );
}

/// The uninterrupted reference: setup, `run` (must exit 0), then `next`, and the resulting
/// [`end_state`]. Only `next`'s end state counts, not its exit code: after a complete `run` the
/// next command may have nothing left to do and say so with a non-zero exit (R7). Panics when the
/// reference leaves a marker, a `pending` record or an unreadable config.
pub fn reference_state(flow: &CrashFlow) -> Value {
    let w = fresh_world(flow);
    flow.gg(&w, flow.run, &[])
        .ok(&format!("{}: clean {:?}", flow.name, flow.run));
    flow.gg(&w, flow.next, &[]);
    assert_eq!(
        state_verdict(&w, &[]),
        Verdict::Converged,
        "{}: the uninterrupted run leaves bad state",
        flow.name
    );
    end_state(&w)
}

/// Run `flow` uninterrupted, check the bypass invariant, then crash it at every change point and
/// phase, run `next` (twice only under [`verdict_after_next`]'s rule) and judge the recovery. Panics on harness errors (a bad flow, a dead hook), not on
/// verdicts.
pub fn run_crash_flow(flow: &CrashFlow) -> Vec<PointResult> {
    // 1. Uninterrupted reference.
    let clean = reference_state(flow);

    // 2. Bypass check on a traced uninterrupted run.
    let points = bypass_check(flow, &[]).unwrap_or_else(|e| panic!("{}: {e}", flow.name));
    assert!(
        !points.is_empty(),
        "{}: `{:?}` traced no change points",
        flow.name,
        flow.run
    );

    // 3. Crash at every point and phase.
    let mut results = Vec::new();
    for point in &points {
        for phase in Phase::ALL {
            let w = fresh_world(flow);
            let trace = w.root.path().join("trace");
            let crash_at = format!("{}:{}", point.n, phase.as_str());
            let crashed = flow.gg(
                &w,
                flow.run,
                &[
                    ("GG_TEST_CRASH_AT", &crash_at),
                    ("GG_TEST_TRACE_CHANGES", trace.to_str().unwrap()),
                ],
            );
            if phase != Phase::LostResponse {
                assert_eq!(
                    crashed.signal,
                    Some(SIGABRT),
                    "{}: GG_TEST_CRASH_AT={crash_at} did not abort {:?} (exit {}): {}",
                    flow.name,
                    flow.run,
                    crashed.code,
                    crashed.stderr
                );
            }
            let hit = read_trace(&trace).into_iter().nth(point.n - 1);
            assert_same_point(flow.name, point, hit.as_ref());
            let crashed_records = operation_record_names(&w);
            let mut early_failure = None;
            for k in 1..flow.next_runs {
                let o = flow.gg(&w, flow.next, &[]);
                if early_failure.is_none() {
                    early_failure = declared_run_failure(k, flow.next_runs, &o);
                }
            }
            let outcome = if let Some(v) = early_failure {
                v
            } else {
                let first = flow.gg(&w, flow.next, &[]);
                verdict_after_next(
                    &first,
                    || {
                        flow.gg(&w, flow.next, &[]);
                    },
                    || judge(&w, &clean, &crashed_records),
                )
            };
            results.push(PointResult {
                n: point.n,
                kind: point.kind.clone(),
                target: point.target.clone(),
                phase,
                outcome,
            });
        }
    }
    results
}

/// One `[[failure]]` of `known-failures.toml`.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KnownFailure {
    pub flow: String,
    pub kind: String,
    pub target: String,
    pub phase: String,
    pub verdict: String,
    pub reason: String,
    /// Which occurrence (1-based, in point order) of this flow's (kind, target, phase) the entry
    /// names, for a kind and target that a flow reaches more than once. Defaults to 1.
    #[serde(default = "first_occurrence")]
    pub occurrence: usize,
}

fn first_occurrence() -> usize {
    1
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct KnownFailures {
    #[serde(default)]
    failure: Vec<KnownFailure>,
}

pub fn parse_known_failures(text: &str) -> Result<Vec<KnownFailure>, String> {
    let parsed: KnownFailures = toml::from_str(text).map_err(|e| e.to_string())?;
    for f in &parsed.failure {
        if !Phase::ALL.iter().any(|p| p.as_str() == f.phase) {
            return Err(format!("unknown phase {:?} in {f:?}", f.phase));
        }
        if !["diverged", "left_markers", "unreadable"].contains(&f.verdict.as_str()) {
            return Err(format!("unknown verdict {:?} in {f:?}", f.verdict));
        }
    }
    Ok(parsed.failure)
}

pub fn checked_in_known_failures() -> Vec<KnownFailure> {
    parse_known_failures(KNOWN_FAILURES).expect("known-failures.toml")
}

/// Compare a flow's results with the known failures. Every failure must be listed (same kind,
/// target, phase and verdict variant), and every entry for the flow must still fail that way.
pub fn ratchet(flow: &str, results: &[PointResult], known: &[KnownFailure]) -> Result<(), String> {
    let entries: Vec<&KnownFailure> = known.iter().filter(|k| k.flow == flow).collect();
    let numbered = occurrences(results);
    let same_point = |k: &KnownFailure, (r, occurrence): &(&PointResult, usize)| {
        k.kind == r.kind
            && k.target == r.target
            && k.phase == r.phase.as_str()
            && k.occurrence == *occurrence
    };
    let mut errors = Vec::new();
    for item in &numbered {
        let (r, occurrence) = item;
        if r.outcome == Verdict::Converged {
            continue;
        }
        if !entries
            .iter()
            .any(|k| same_point(k, item) && k.verdict == r.outcome.label())
        {
            errors.push(format!(
                "unlisted failure: {flow} point {} {} {} {} (occurrence {occurrence}): {} ({})",
                r.n,
                r.kind,
                r.target,
                r.phase.as_str(),
                r.outcome.label(),
                r.outcome.detail()
            ));
        }
    }
    for k in &entries {
        let matching: Vec<&(&PointResult, usize)> =
            numbered.iter().filter(|item| same_point(k, item)).collect();
        if matching.iter().any(|(r, _)| r.outcome.label() == k.verdict) {
            continue;
        }
        let observed: Vec<&str> = matching.iter().map(|(r, _)| r.outcome.label()).collect();
        errors.push(format!(
            "stale entry: {flow} {} {} {} (occurrence {}) expects {} ({}) but observed {observed:?}; remove it from known-failures.toml",
            k.kind, k.target, k.phase, k.occurrence, k.verdict, k.reason
        ));
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join("\n"))
    }
}

/// Each result with its 1-based occurrence among the results sharing its (kind, target, phase),
/// in point order, so two points with the same kind and target are ratcheted separately.
pub fn occurrences(results: &[PointResult]) -> Vec<(&PointResult, usize)> {
    results
        .iter()
        .enumerate()
        .map(|(i, r)| {
            let earlier = results[..i]
                .iter()
                .filter(|e| e.kind == r.kind && e.target == r.target && e.phase == r.phase)
                .count();
            (r, earlier + 1)
        })
        .collect()
}

/// Run `flow`, print every point's verdict, then apply the ratchet.
pub fn check_crash_flow(flow: &CrashFlow) {
    let results = run_crash_flow(flow);
    for r in &results {
        println!(
            "{} point {} {} {} {}: {} {}",
            flow.name,
            r.n,
            r.kind,
            r.target,
            r.phase.as_str(),
            r.outcome.label(),
            r.outcome.detail()
        );
    }
    if let Err(e) = ratchet(flow.name, &results, &checked_in_known_failures()) {
        panic!("{}: crash ratchet failed:\n{e}", flow.name);
    }
}
