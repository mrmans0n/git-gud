# Remote Change Journal — PR 1 (harness, executor types, baseline) Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Land the crash-test harness, the journal and executor types (not yet used by any command), and a baseline report of which crash points today's code fails. No command's behaviour changes.

**Architecture:**
- **Change-point hook.** A debug-only module, `change_point`, wraps every low-level remote mutation (gh/glab mutating subprocesses, git pushes and remote deletes). It can trace each point, abort at one, or fake a lost response.
- **Crash test target.** A new test target, `crash`, reuses the differential harness. For each flow it runs a clean run, then one crashed run per point and phase, followed by the declared next command, and compares the end states. Known failures are kept in a ratchet file.
- **Journal and executor.** `journal.rs` and `executor.rs` add the types and a generic `execute()`, unit-tested with a fake kind. The config gains `pending_remote_changes`, which bumps the written schema to 3 only when it is non-empty.

**Tech Stack:** Rust (gg-core, gg-cli tests), Python 3 fakes (`crates/gg-cli/tests/differential/fake/`), GitHub Actions, bash and `gh` for the playground script.

**Spec:** `docs/superpowers/specs/2026-12-03-remote-change-journal-design.md` (sections 1, 2, 5, 7 and the PR 1 line of 8).

## Global Constraints

- **Ordinary use is a strict refactor.** No differential flow changes, and `expected-differences.toml` is unchanged. `cargo test -p gg-cli --test differential` with `GG_BASELINE_BIN` passes as before.
- **The hook is debug-only.** It compiles to a direct call under `cfg(not(debug_assertions))`, and release builds ignore `GG_TEST_CRASH_AT` and `GG_TEST_TRACE_CHANGES`.
- **Env contract.** `GG_TEST_CRASH_AT=<n>:<phase>` uses 1-based `n` over the process's change points in call order, with phase `before_apply`, `after_apply` or `lost_response`. `GG_TEST_TRACE_CHANGES=<file>` appends one line per point: `<n>\t<kind>\t<target>`.
- **Point kinds** (exact strings): `pr_create`, `pr_base`, `pr_title`, `pr_body`, `pr_close`, `pr_merge`, `auto_merge`, `train_add`, `mr_squash`, `mr_pipeline`, `comment_create`, `comment_update`, `comment_delete`, `git_push`, `git_delete`, `pr_draft`, `pr_ready`, `pr_approve`, `stack_link` (added by Task 2; `pr_ready` and `pr_approve` wrap currently-unused functions; gh comment update/delete use target `comment-<id>` since no PR number is in scope), plus any further kind the bypass check finds. Each new kind is added to this list in the same commit.
- **Abort** uses `std::process::abort()`, which runs no destructors and leaves state as a kill would. A lost response returns an error that the existing classifier treats as unknown, never `GgError::ProviderRejected`.
- **Schema.** `CONFIG_SCHEMA_VERSION` (the highest version gg reads and writes) stays 2 in this PR; it moves to 3 in the first PR that writes journal entries (Ruling R18). A separate `JOURNAL_SCHEMA_VERSION = 3` is what a config is written with when `pending_remote_changes` is non-empty; it is written with 2 otherwise. Nothing writes entries yet, so this binary refuses to rewrite a schema-3 config like any newer one. A v0.10.12 or v0.10.13 config loads and saves byte-compatible.
- **Repo rules.** fmt, `clippy -D warnings` and tests for everything. No docs or skill change, because there's no user-visible change. CHANGELOG gets one Internal line.
- **Playground.** The repo is `mrmans0n/git-gud-playground`. Stacks are named `phaseb-<scenario>-<UTC timestamp>`. The script never touches `hermes-*` branches or any branch it didn't create.

## Review Focus

1. **A mutation the hook doesn't wrap**, such as a raw `gh api -X POST` in `gh.rs`, or land's own `git push` at `land.rs:~776`. The bypass check must fail on it. Task 3 has a self-test that adds an unwrapped call and expects failure.
2. **Point numbering that changes between runs** (HashMap iteration order) would make `n` point at different calls. Task 4 checks that the trace is identical across two clean runs of every flow.
3. **Abort during a config save** can leave a truncated `config.json`, because the save is a write-rename. The oracle must report "config unreadable" as a failure, not a panic of the harness. This is tested in Task 3.
4. **A config written by v0.10.12 with no new field** must still save with `schema_version: 2`, so that downgrading after an ordinary upgrade keeps working. This is tested in Task 5.
5. **The playground script after a previous run died** must clean up the stale `phaseb-*` PRs and branches, and must not touch others. This is tested in Task 7 with a dry-run listing.

---

### Task 1: The change-point hook

**Files:**
- Create: `crates/gg-core/src/change_point.rs`
- Modify: `crates/gg-core/src/lib.rs` (add `pub mod change_point;`)

**Interfaces:**
- Produces:
  - `pub fn run<T>(kind: &'static str, target: &str, apply: impl FnOnce() -> Result<T>) -> Result<T>`.
  - `pub fn settled()`, a no-op marker that the executor (Task 6) calls after settling. It aborts when the phase is `after_settle` for the last point. *Ruling: `after_settle` is accepted in the env grammar from this task on. Until the executor exists, the oracle doesn't enumerate it, because `before_apply` of point n+1 covers it in today's code.*
  - `pub enum Phase { BeforeApply, AfterApply, LostResponse, AfterSettle }`.

- [ ] **Step 1: Write the failing tests** in `change_point.rs` `#[cfg(test)]`. Use the existing child-process pattern (`GG_TEST_CHILD_CASE` in gg-core tests) for the abort cases:
  - `trace_numbers_points_in_call_order`: two `run` calls append the lines `1\tpr_create\t#1` and `2\tgit_push\torigin/b` to the trace file.
  - `crash_before_apply_does_not_run_closure`: the child aborts (non-zero signal exit), and the closure's marker file is absent.
  - `crash_after_apply_runs_closure_then_aborts`: the marker file is present and the child aborted.
  - `lost_response_returns_unknown_error_after_apply`: the closure ran, `run` returns Err, and `crate::provider_error::is_not_applied(&err) == false`.
  - `unset_env_is_transparent`: returns the closure's value, with no trace written.
  - `malformed_env_is_ignored_with_no_crash`: `GG_TEST_CRASH_AT=abc` is ignored.
- [ ] **Step 2:** Run `cargo test -p gg-core change_point`. Expected: it fails to compile, because the module is missing.
- [ ] **Step 3: Implement it.**
  - The counter is a process-global `AtomicUsize`.
  - Env is read once, through `OnceLock`.
  - Trace writes use append mode and are flushed per line.
  - Everything sits behind `cfg(debug_assertions)`. Release builds use `#[inline] pub fn run(...) { apply() }`.
- [ ] **Step 4:** Run `cargo test -p gg-core change_point`. Expected: PASS.
- [ ] **Step 5: Commit:** `test(core): add debug-only change-point hook for crash tests`

### Task 2: Wrap every remote mutation

**Files:**
- Modify: the mutating functions in `crates/gg-core/src/gh.rs` and `glab.rs`:
  - PR/MR create, edit base, edit title and body, close, merge and auto-merge;
  - comment create, update and delete;
  - the `api -X POST|PATCH|PUT|DELETE` callers at `gh.rs:~848/872/894` and `glab.rs:~406/582/649/1012/1059/1464/1493/1520`;
  - `disable_mr_squash`, `start_mr_pipeline` and merge-train add.
- Modify: `crates/gg-core/src/git.rs`, around the push execution (`~1076`) and `delete_remote_branch_at_oid` / `delete_remote_branch` (`~1321`, `~1353`).
- Modify: `crates/gg-core/src/commands/land.rs`, around the leased push at `~776`.
- Test: `crates/gg-cli/tests/integration_tests/change_points.rs` (new; add it to the integration `main.rs`).

**Interfaces:**
- Consumes: `change_point::run` (Task 1).
- Produces: the trace lines listed in Global Constraints. `target` is `#<n>` for reviews and `<remote>/<branch>` for git.

- [ ] **Step 1: Write the failing test** `sync_new_stack_traces_create_and_push_points`.
  - Use the existing `install_fake_gh` setup: a 2-commit stack, with `gg sync` run with `GG_TEST_TRACE_CHANGES`.
  - Assert that the trace contains 2 `git_push` lines and 2 `pr_create` lines, in push-before-create order per entry, with `n` contiguous from 1.
- [ ] **Step 2:** Run it. Expected: FAIL, because the trace file is missing.
- [ ] **Step 3: Wrap each site.**
  - Wrap only the call that mutates, not the read-backs.
  - Where a function returns `Output` and checks the status afterwards, wrap the code that turns the call into a `Result`, so that `after_apply` means "the forge accepted it".
- [ ] **Step 4:** Run the test, then `cargo test --all-features`. Expected: all PASS, with no other test changed.
- [ ] **Step 5: Commit:** `test(core): route every remote mutation through the change-point hook`

### Task 3: Crash harness runner, oracle, bypass check

**Files:**
- Create: `crates/gg-cli/tests/crash/main.rs`, which reuses `#[path = "../differential/harness.rs"] mod harness;`.
- Create: `crates/gg-cli/tests/crash/oracle.rs`.
- Modify: `crates/gg-cli/Cargo.toml` (add `[[test]] name = "crash"`).
- Modify: `crates/gg-cli/tests/differential/fake/git`, so that it appends `push …` argv lines to `$FAKE_FORGE_STATE/git-log`. Use a separate file, so `provider_calls()` and the differential snapshots are untouched.
- Modify: `harness.rs`. Add only `pub fn gg_env(&self, bin, args, env: &[(&str,&str)]) -> Outcome` and `pub fn mutating_calls(&self) -> usize`, which counts the `log` lines matching `pr create|pr edit|pr close|pr merge|pr comment|mr create|mr update|mr close|mr merge|mr note|api -X (POST|PATCH|PUT|DELETE)|api --method` plus the `git-log` lines.

**Interfaces:**
- Produces:
  - `pub struct CrashFlow { name: &'static str, provider: FakeProvider, setup: fn(&World), run: &'static [&'static str], next: &'static [&'static str] }`
  - `pub fn run_crash_flow(flow: &CrashFlow) -> Vec<PointResult>`
  - `pub struct PointResult { n: usize, kind: String, target: String, phase: Phase, outcome: Verdict }`
  - `pub enum Verdict { Converged, Diverged(String), LeftMarkers(String), Unreadable(String) }`
  - Ratchet file: `crates/gg-cli/tests/crash/known-failures.toml`, with entries `[[failure]] flow, kind, target, phase, verdict, reason`.

**Oracle per flow:**
1. In a fresh `World`, run setup, then `run` and `next`, then snapshot (forge and remote refs, normalised as in the differential harness). Run it once more with the trace and record N points.
2. Assert that the clean `run` has `mutating_calls() == N` (the bypass check).
3. For each point p from 1 to N and each phase in `before_apply`, `after_apply` and `lost_response`, use a fresh `World`:
   - Run setup, then `run` with the crash env.
   - Run `next`. If that exits non-zero, run `next` once more.
   - Compare against the clean snapshot. Then require that config parses and that every marker field is empty (`review_creation_intents`, `direct_merge_attempt`, `gitlab_landing_attempt`, `gitlab_merge_train_queue_attempt`, `replacement_followups`, `land_maintenance`, `pending_remote_branch_deletions`, `pending_remote_changes`). Also require that no operation record has status `pending`. `interrupted` is allowed.
4. **Ratchet:** a failure not listed fails the test, and so does a listed failure that now converges ("remove it from known-failures.toml"). Report all points before failing.

- [ ] **Step 1: Write the failing tests** in `crash/main.rs`:
  - `ratchet_rejects_unlisted_failure`, `ratchet_rejects_stale_entry` and `ratchet_accepts_listed_failure`. These are pure tests of the comparison function over hand-built `PointResult`s.
  - `oracle_reports_truncated_config_as_unreadable`. Write a half `config.json` and expect `Verdict::Unreadable`, not a panic.
  - `bypass_check_fails_on_unwrapped_mutation`. A flow whose setup makes the fake count an extra mutating call (append a `pr edit` line to `log` during `run` through a fake-side env `FAKE_EXTRA_LOG=1`) fails with "mutating calls 3 != traced points 2".
- [ ] **Step 2:** Run `cargo test -p gg-cli --test crash`. Expected: FAIL to compile.
- [ ] **Step 3: Implement** `oracle.rs` and the harness additions. Skip the target, with a printed note, when the candidate binary is a release build: check `gg --version` output, or `GG_CANDIDATE_BIN` being set.
- [ ] **Step 4:** Run `cargo test -p gg-cli --test crash`. Expected: PASS.
- [ ] **Step 5: Commit:** `test(crash): add crash oracle, ratchet and bypass check`

### Task 4: Crash flows, baseline and CI job

**Files:**
- Create: `crates/gg-cli/tests/crash/flows.rs`.
- Create: `crates/gg-cli/tests/crash/known-failures.toml` (generated, then reviewed).
- Create: `docs/superpowers/reports/2026-12-03-crash-baseline.md`.
- Modify: `.github/workflows/build.yml`. Add a job `crash (${{ matrix.os }})` on ubuntu and macos running `cargo test -p gg-cli --test crash`, with a timeout of 30 minutes.
- Modify: `CHANGELOG.md`. Add one Internal line: "Crash-test harness for remote changes".

**Flows** (name, provider, `run`, `next`):

| name | provider | setup | run | next |
|---|---|---|---|---|
| `crash_sync_new_stack` | GitHub | 3-commit stack | `sync` | `sync` |
| `crash_sync_amend` | GitHub | synced 3-stack, amend middle | `sync` | `sync` |
| `crash_land_all_clean` | GitHub | synced 3-stack, all approved | `land --all --clean` | `land --all --clean` |
| `crash_land_then_clean` | GitHub | synced 2-stack, approved, landed uninterrupted with `land --all --no-clean` (R9) | `clean --all` | `clean --all` |
| `crash_gitlab_land_train` | GitLab (merge trains on) | synced 2-stack | `land --all --clean` (R8) | `land --all --clean` |
| `crash_gitlab_sync` | GitLab | 2-commit stack | `sync` | `sync` |

- [ ] **Step 1:** Write the flows. Add the test `trace_is_stable_across_clean_runs`: the trace of each flow is identical over two clean runs (Review Focus 2).
- [ ] **Step 2:** Run with an empty `known-failures.toml`. Expected: it fails and lists the failing points.
- [ ] **Step 3: Write the listed failures** into `known-failures.toml`, each with a one-line reason. Read the verdict, don't guess. Then write the baseline report:
  - a per-kind table of points, phases, converged and failed counts;
  - the three worst failures in prose;
  - a proposed migration order, which may differ from spec §8 when the evidence says so.
- [ ] **Step 4:** Run `cargo test -p gg-cli --test crash`, then run the differential suite with `GG_BASELINE_BIN`. Expected: both PASS.
- [ ] **Step 5: Commit:** `test(crash): add crash flows and record today's baseline`

### Task 5: Journal types and schema-3 plumbing

**Files:**
- Create: `crates/gg-core/src/journal.rs`.
- Modify: `crates/gg-core/src/config.rs`:
  - add the field `pub pending_remote_changes: Vec<RemoteChange>` with `#[serde(default, skip_serializing_if = "Vec::is_empty")]`;
  - change the schema serializer at `~519` to write `3` if the field is non-empty, else `2`;
  - add `JOURNAL_SCHEMA_VERSION = 3` and keep `CONFIG_SCHEMA_VERSION = 2` (Ruling R18).
- Modify: `crates/gg-core/src/lib.rs`.
- Fixture: reuse `crates/gg-cli/tests/differential/fixtures/v0.10.12/*`.

**Interfaces:**
- Produces, in `journal.rs` and exactly as in spec §1:
  - `pub struct RemoteChange { id: String, kind: ChangeKind, stack: String, review: Option<u64>, target: serde_json::Value, expected: serde_json::Value, state: ChangeState, source_operation_id: String, owed: bool }`. *Ruling: the payloads are `serde_json::Value` until each kind's PR types its own, which avoids designing seven payloads ahead of use.*
  - `pub enum ChangeState { Planned, Attempted }`, serialized `snake_case`.
  - `pub enum ChangeKind`, with one variant per `recovery::MarkerKind` and `fn marker_kind(self) -> MarkerKind`.

- [ ] **Step 1: Write the failing tests** in config.rs tests:
  - `empty_journal_saves_schema_2`;
  - `non_empty_journal_saves_schema_3`;
  - `schema_3_config_is_refused_for_writing` (Ruling R18; was `schema_3_config_loads`);
  - `v0_10_12_fixture_round_trips_unchanged`: load the fixture config, save it, compare JSON values;
  - `remote_change_serde_round_trip`.
- [ ] **Step 2:** Run `cargo test -p gg-core config`. Expected: FAIL.
- [ ] **Step 3: Implement.** Update the existing `save_refuses_newer_config_schema` test only if its constant arithmetic needs it.
- [ ] **Step 4:** Run `cargo test --all-features`. Expected: PASS.
- [ ] **Step 5: Commit:** `refactor(core): add remote change journal types and schema 3 plumbing`

### Task 6: The executor (generic, unused)

**Files:**
- Create: `crates/gg-core/src/executor.rs`.

**Interfaces:**
- Consumes: `RemoteChange` and `ChangeState` (Task 5), `change_point::settled` (Task 1), `provider_error::is_not_applied`.
- Produces:
  - `pub trait RemoteChangeKind`, with these methods:
    - `fn precheck(&self, config: &Config) -> Result<Precheck>`;
    - `fn apply(&self) -> Result<()>`;
    - `fn observe(&self) -> Observation`;
    - `fn effect(&self) -> RemoteEffect`.
  - `pub enum Precheck { Proceed, AlreadyDone, Defer(String), Block(String) }`.
  - `pub enum Observation { Applied, Absent, Unknown(String) }`.
  - `pub enum ExecCheckpoint<'a> { Barrier, Effect(&'a RemoteEffect), NotApplied, Complete }`.
  - `pub fn execute(config: &mut Config, change: RemoteChange, kind: &impl RemoteChangeKind, save: &mut impl FnMut(&mut Config) -> Result<()>, checkpoint: &mut impl FnMut(ExecCheckpoint, &mut Config) -> Result<()>) -> Result<ExecOutcome>`.
  - `pub enum ExecOutcome { Applied, AlreadyDone, Deferred(String), Blocked(String), NotApplied }`. An unknown outcome is `Err(GgError::RemoteMutationUncertain{..})` naming `gg reconcile`.
- Order, from spec §2: `precheck`, then `checkpoint(Barrier)`, then push the entry as Attempted and `save`, then `apply`, then settle and `change_point::settled()`.

- [ ] **Step 1: Write the failing tests** with a `FakeKind` (scripted results):
  - `ok_records_effect_and_removes_entry`;
  - `rejected_removes_attempt_only_entry`;
  - `rejected_returns_owed_entry_to_planned`;
  - `unknown_then_observe_applied_settles_applied`;
  - `unknown_then_observe_absent_settles_not_applied`;
  - `unknown_then_observe_unknown_keeps_attempted_and_errors`;
  - `barrier_checkpoint_precedes_entry_save`, which records call order;
  - `precheck_defer_writes_nothing`.
- [ ] **Step 2:** Run `cargo test -p gg-core executor`. Expected: FAIL.
- [ ] **Step 3: Implement.** Keep it at 150 non-test lines or fewer.
- [ ] **Step 4:** Run `cargo test -p gg-core executor`. Expected: PASS.
- [ ] **Step 5: Commit:** `refactor(core): add the generic remote change executor`

### Task 7: Playground script and first live run

**Files:**
- Create: `scripts/playground/run.sh` and `scripts/playground/README.md`.

**Contract:**
- Usage: `scripts/playground/run.sh [--dry-run-cleanup] <scenario>...`.
- Scenarios in PR 1:
  - `sync-basic`: 2 commits, `gg sync`, then check 2 open PRs with the right bases.
  - `sync-crash`: `GG_TEST_CRASH_AT=2:after_apply gg sync`, then `gg sync`, then the same check.
- The script builds `target/debug/gg`. It clones `mrmans0n/git-gud-playground` into `mktemp -d` and runs `gg setup` non-interactively, the same way the hermes runs do. Look at a `hermes-*` PR's branch for the convention, or use `gg setup` flags.
- Cleanup:
  - On start, find PRs and branches matching `^<user>/phaseb-` that are older than the current run, close them and delete their branches.
  - On exit (trap), do the same for this run's own.
  - `--dry-run-cleanup` only lists what it would close or delete (Review Focus 5).
- It prints a Markdown result table for the PR body.

- [ ] **Step 1:** Write the script, plus `shellcheck` if it's installed.
- [ ] **Step 2:** Run `--dry-run-cleanup` on its own. Expected: it lists only `phaseb-*` items (none on the first run).
- [ ] **Step 3:** Run `sync-basic sync-crash`. Expected: both pass, cleanup leaves no `phaseb-*` PRs open, and `gh pr list -R mrmans0n/git-gud-playground --search phaseb --state open` is empty.
- [ ] **Step 4: Commit:** `test: add live playground validation script`
