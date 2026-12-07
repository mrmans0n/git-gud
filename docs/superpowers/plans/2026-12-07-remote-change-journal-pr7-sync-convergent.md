# Sync's convergent changes through the executor (Phase B part 2, PR 7) Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Route every remote change that sync re-computes on its own (leased pushes, title, body and base edits, nav comments, the GitHub stack link) through the executor as barrier-only `Convergent` changes. Prove in CI two things:
- a crash at each one converges on the next `gg sync`;
- no remote change reached by the crash flows, and the tracing integration tests, runs outside the executor.

**Architecture:**
- A new `executor::execute_convergent` writes only the operation-record barrier: no journal entry, no config save, no `observe`. It runs the call inside an "executor scope" that `change_point` records in the trace.
- Sync's call sites keep their guards, reads, messages and segment closes. Only the barrier and the call move into `execute_convergent`.
- The crash harness gains flows that reach every convergent kind. Its bypass check then requires every traced point to be inside an executor scope.

**Tech Stack:** Rust; the differential `World`, its fake `gh`/`glab` and the crash target in `crates/gg-cli/tests/`.

**Spec:** `docs/superpowers/specs/2026-12-03-remote-change-journal-design.md`, §4 (Convergent changes), §5 (bypass check) and §8 item 6.
- Current-state map with file:line for every call site, barrier, guard and parser: `docs/superpowers/reports/2026-12-07-sync-convergent-current-state.md` (cited as "map §N"). Each brief names the sections its implementer reads.
- Executor model: `crates/gg-core/src/executor.rs`.

## Global Constraints

- **Branch:** `nacho/sync-convergent-journal`, off `main` at `c03e8ec`.
- **Strict refactor in ordinary use.**
  - An uninterrupted run, including one where the forge answers with an error or refuses a lease, shows no user-visible change.
  - The differential suites show no new differences, and `expected-differences.toml` gains no entry.
  - Provider-call counts in the differential flows do not rise.
  - Anything that would change ordinary use is out of scope: stop and report it.
- **Messages:** every line sync prints, every JSON field and every error stays byte-identical. That includes:
  - the "unchanged" nav results;
  - the managed-body "no markers" warning;
  - the stale-lease confirm prompt;
  - the `authorize_review_mutation` refusals;
  - the stack-link uncertainty error.
- **No journal entry, no new persisted field, no schema change.** Convergent changes never write `pending_remote_changes`. The schema rule is unchanged (3 while the journal is non-empty, else 2).
  - Spec §8's per-PR "translate the old field on load, delete its resolver" does not apply. These changes never had a marker field or a resolver (map §1), so there is no compat fixture.
- **Operation records:** the same segments are opened, marked `touched_remote` and closed at the same points, with the same effects. Only the push records an effect (`Pushed`). No new `RemoteEffect` variant.
- **Write order (spec §2/§4):** guards, then the barrier, then the call. Nothing else is written for a convergent change.
- **Test-only code** stays under `#[cfg(debug_assertions)]`, as `change_point` is today.
- **Repo rules:**
  - `cargo fmt --all`;
  - `cargo clippy --all-targets --all-features -- -D warnings`;
  - `cargo clippy -p gg-cli --test crash -- -D warnings`;
  - tests for everything.
- **Gates:**
  - Differential runs use `GG_BASELINE_BIN=<scratchpad>/gg-baseline-c03e8ec`, a debug build of `c03e8ec`. A run passes when no flow shows a new difference. The out-of-date expected-difference notices that also occur on `c03e8ec` are listed once in the ledger at Task 1.
  - Crash: `GG_REQUIRE_CRASH=1 cargo test -p gg-cli --test crash`.
- **Commits and pushes:** conventional commits; never bare `git stash`; never `git push`.

## Rulings made while planning

Each is listed with what it costs if wrong.

- **R1 A separate entry point, not a `RemoteChangeKind`.**
  - `execute_convergent` takes closures. A convergent change has no entry, so it has no id, `observe`, `on_applied` or `owed`. Forcing it into the trait would mean stub methods the executor never calls.
  - Cost: two entry points into the executor, documented side by side in `executor.rs`'s module doc.
- **R2 No `observe` and no settle step.**
  - The call's result, Ok or Err, is returned unchanged. The caller then closes its segment exactly as today.
  - This is today's behaviour, and the baseline shows it converges for `git_push` and `pr_body`. The rerun recomputes.
  - Cost: none in ordinary use.
- **R3 Guards stay in the caller, before `execute_convergent`.** This keeps every read in today's order.
  - **The push is the one exception, because it re-authorizes before a retry.** Today `before_attempt` runs `authorize_review_mutation` and then the barrier, both before the first push and again before the stale-lease forced retry (map §2 push detail).
    - Before the first push: the caller authorizes, and the executor writes the barrier.
    - Inside `apply`: the `before_attempt` given to `push_branch_with_confirmation` does nothing on its first call. On every later call it runs `authorize_review_mutation` when `classified_pr_info` is set, as today, and re-marks the barrier.
  - An error from the caller's authorize goes down today's `before_push_attempt_failed` path unchanged.
  - **A failed `Barrier` checkpoint** now returns from `execute_convergent`, not from inside the push. It must reach the same `before_push_attempt_failed` handling, with the same error text.
  - **Checked while planning** (`git.rs:1148-1170`): `push_branch_with_confirmation_and_runner` only builds its args before the first `before_attempt()`. No early return can skip a barrier that today's code writes, so the new order writes no barrier that today's doesn't.
  - Cost: none if the stale-lease integration tests pass unedited, which is required.
- **R4 `settled()` is called once after the call returns, Ok or Err,** after the `Effect` checkpoint on Ok. This matches `execute`'s "exactly once and never before apply". The harness does not crash at `after_settle` (`Phase::ALL`, `oracle.rs:73`), so this adds no crash run.
- **R5 Executor scope and the trace.**
  - `change_point` gains a debug-only executor-depth counter. `execute` wraps `kind.apply()` in it, and `execute_convergent` wraps the call in it.
  - `change_point::run` appends a fourth trace column: `executor` when the depth is above zero, `outside` when it is not.
  - The hook stays at the provider and git layer. The spec's §5 "moves there" is met by requiring every point to be inside an executor scope, which keeps today's kinds and targets.
  - Cost: the trace format changes. Only test code and the playground script read it.
    - Two parsers need the new column: `oracle.rs:262` (its `splitn(3, ..)` would fold the column into the target) and `integration_tests/change_points.rs:21`.
    - The other readers take field 2 or the first three fields, and stay as they are: `integration_tests/land.rs:12216`, `clean.rs`, `flows_compat.rs`, `flows_regressions.rs` and `scripts/playground/run.sh` (`cut -f2`, `awk $1..$3`).
  - **Threads:** no remote change runs on a spawned thread (checked in `sync.rs`, `github_stacks.rs`, `gh.rs`, `glab.rs` and `git.rs`), so a thread-local depth is sound.
- **R6 The GitHub stack link goes through `execute_convergent` but gets no crash flow.**
  - The fake `gh` has no `stack` subcommand. Modelling `gh stack` is a fake project of its own.
  - Coverage:
    - the existing `github_stacks` integration tests, which must pass unedited;
    - an integration test that runs a stack-link sync with `GG_TEST_TRACE_CHANGES` and asserts every `stack_link` line is tagged `executor`;
    - live playground crashes at `stack_link` against real `gh stack link` (Task 6).
  - Cost: `stack_link` has no CI crash flow. This is named in the PR body and in the baseline report.
- **R7 A convergent point that does not converge stops the plan.**
  - Spec §4 says such a change "becomes journaled". That is a new design, not a step in this plan.
  - Task 1 records it in the ledger and the baseline report, and the controller stops and reports to the owner. It is not listed in `known-failures.toml`.
  - Cost: possibly a paused PR.
- **R8 No CHANGELOG `fix:` line unless Task 1 finds a point that failed and is now fixed.** None is expected: every reached point converged at the baseline. The CHANGELOG gets one `refactor` line.

## Review Focus

1. **The stale-lease push retry** still asks before forcing and still re-authorizes the review before the forced push. The integration tests for the stale-lease confirm and `--force` pass unedited (Task 3).
2. **A refused authorize** (the review's head or base moved) still stops before any barrier and prints today's refusal. The operation record stays untouched. Integration tests pass unedited, and Task 3 adds `test_sync_refused_authorize_writes_no_barrier`, which checks every convergent site that authorizes.
3. **Nav comments when the stack shrinks to one entry or the setting is turned off.** The delete is crash-tested on both forges (Task 1 flows), and converges.
4. **GitLab title edits that only add or remove the `Draft:` prefix** go through the same path and converge (Task 1 GitLab title flow).
5. **A failed barrier save** (operation store unwritable) at each convergent site still leaves the remote untouched and prints today's error. Existing integration tests pass unedited. Task 3 adds a unit test that `execute_convergent` does not call the change when the `Barrier` checkpoint fails.

---

### Task 1: Flows that reach every convergent kind, on today's code

**Files:**
- Modify:
  - `crates/gg-cli/tests/crash/flows.rs`: new flows plus a reach test;
  - the fakes only if a flow needs a route they lack (map §4 says comments are served).
  - `docs/superpowers/reports/2026-12-03-crash-baseline.md`: a "Before PR 7" section.

**Interfaces:**
- **Produces:** new flows, each with `next` = the same command and `next_runs = 1` unless a comment gives the reason for 2:
  - `CRASH_SYNC_NAV_TITLE` (GitHub): `stack_nav_comments` and `sync_update_title` on; synced 3-stack; reword the middle commit's subject and amend its content; `sync`. It reaches `git_push`, `pr_title`, `pr_body` and `comment_update`.
  - `CRASH_SYNC_NAV_NEW` (GitHub): nav comments on; unsynced 3-commit stack; `sync`. It reaches `comment_create`.
  - `CRASH_SYNC_NAV_SHRINK` (GitHub): nav comments on; synced 2-stack; drop the top commit with `gg drop`; `sync`. It reaches `comment_delete`.
  - `CRASH_SYNC_AFTER_LAND` (GitHub): synced 2-stack, first entry landed by `gg land --no-clean` (one entry); `sync`. It reaches E's `pr_base`.
  - `CRASH_SYNC_REBASE_BASE` (GitHub): synced 3-stack; drop the middle commit; `sync`. It reaches D's `pr_base`.
  - `CRASH_GITLAB_SYNC_NAV_TITLE` (GitLab): as `CRASH_SYNC_NAV_TITLE`, with the reworded entry also marked draft, so the title edit carries the `Draft:` prefix.
  - `CRASH_GITLAB_SYNC_NAV_NEW`, `CRASH_GITLAB_SYNC_NAV_SHRINK` and `CRASH_GITLAB_SYNC_REBASE_BASE` (GitLab): as their GitHub namesakes. glab's note create and delete and its `mr update --target-branch` are separate functions from gh's (map §2), so they need their own points.
- If a setup step reaches its kind some other way, keep the flow's name and change only the setup, with a comment.
- **Reach test:** `sync_flows_reach_convergent_points` asserts that, across the sync flows' traces, `git_push`, `pr_title`, `pr_body`, `pr_base`, `comment_create`, `comment_update` and `comment_delete` each appear on both GitHub and GitLab. `pr_base` from E (after land) is required on GitHub only.

- [ ] **Step 1: Add the flows and the reach test.**
- [ ] **Step 2: Run the crash target on today's code** (`c03e8ec` plus this task only).
  - Command: `GG_REQUIRE_CRASH=1 cargo test -p gg-cli --test crash`.
  - The reach test, `trace_is_stable_across_clean_runs` and `every_flow_passes_the_bypass_check` must pass.
  - Any non-converging point stops the plan (R7). Record it with its root cause and report it.
- [ ] **Step 3: Baseline report.** Add a "Before PR 7" section: each new flow, its points per kind and the results.
- [ ] **Step 4: Gate.** Every existing differential flow is byte-identical against the baseline.
- [ ] **Step 5: Commit.** Message: `test(crash): crash sync at nav comments, title and base edits`.

### Task 2: `execute_convergent`, the executor scope and the trace column

**Files:**
- Modify:
  - `crates/gg-core/src/executor.rs` (module doc, R1);
  - `crates/gg-core/src/change_point.rs` (module doc, R5);
  - `crates/gg-cli/tests/crash/oracle.rs:262`, and `crates/gg-cli/tests/integration_tests/change_points.rs:21`, to read the fourth column. Today's assertions are unchanged.

**Interfaces:**
- **Produces:**
  - `pub fn execute_convergent<T>(apply: impl FnOnce() -> Result<T>, effect: impl FnOnce(&T) -> Option<RemoteEffect>, checkpoint: &mut impl FnMut(ConvergentCheckpoint) -> Result<()>) -> Result<T>`.
  - `pub enum ConvergentCheckpoint<'a> { Barrier, Effect(&'a RemoteEffect) }`.
  - **Order:**
    1. `checkpoint(Barrier)?`.
    2. `apply` inside the executor scope.
    3. On Ok: when `effect` returns `Some`, `checkpoint(Effect(..))?`.
    4. `change_point::settled()`, then return the call's result unchanged (R2, R4).
  - In `change_point`, debug-only: `pub fn in_executor<T>(f: impl FnOnce() -> T) -> T`, which increments a thread-local depth for the duration of `f` and is panic-safe through a drop guard. Release builds get a pass-through.
  - `execute` wraps `kind.apply()` in it.
  - Trace line: `<n>\t<kind>\t<target>\t<executor|outside>`.
- In the crash oracle: a parsed point has `inside_executor: bool`. Enforcement waits until Task 5.

- [ ] **Step 1: Write the failing tests.**
  - Unit `convergent_writes_barrier_then_calls_then_effect`: the log is `["barrier", "apply", "effect"]` when `effect` returns `Some`, and `["barrier", "apply"]` when it returns `None`.
  - Unit `convergent_returns_the_call_error_unchanged`: a `ProviderRejected` and a `RemoteMutationUncertain` come back as the same variant and message. No effect checkpoint runs.
  - Unit `convergent_barrier_failure_skips_the_call` (Review Focus 5): the call closure never runs.
  - Unit (change_point) `trace_marks_points_inside_and_outside_the_executor`: write a trace to a temp file through `imp`'s writer (or a pure formatter extracted for the test). Assert the fourth column for depth 0 and for depth 1, including after a panic inside `in_executor`.
- [ ] **Step 2: Run them.** Expected: they do not compile, or FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run the gates.**
  - `cargo test -p gg-core`;
  - integration tests;
  - differential, with the baseline;
  - crash.
- [ ] **Step 5: List every point outside the executor.**
  - Run every crash flow once, uninterrupted, with `GG_TEST_TRACE_CHANGES`. Record each `outside` point's kind and target in the task report.
  - Expected: exactly map §2's sites, that is sync's `git_push`, `pr_title`, `pr_body`, `pr_base` and the three `comment_*` kinds.
  - Any land, clean or other point tagged `outside` stops the plan: it is a remote change that bypasses the executor. Report it before Tasks 3–4 start.
- [ ] **Step 6: Commit.** Message: `refactor(executor): add a barrier-only path for convergent changes`.

### Task 3: Push, title, body and base edits through `execute_convergent`

**Files:**
- Modify:
  - `crates/gg-core/src/commands/sync.rs`: sites A, B, C and D (map §2);
  - `crates/gg-core/src/commands/sync/after_land.rs:182-183`: site E. The `before_retarget` callback becomes the `Barrier` checkpoint.

**Interfaces:**
- **Consumes:** Task 2's `execute_convergent` and `ConvergentCheckpoint`.
- For each site:
  - the `Barrier` checkpoint is today's barrier lines (`segment.ensure_started` + `mark_remote_before_attempt`, plus the `before_push_attempt_failed` / `retarget_started` bookkeeping where present);
  - `apply` is today's single call;
  - the segment close after it is unchanged.
- Push (A):
  - `effect` returns `Pushed{..}` only on a successful push;
  - the `Effect` checkpoint is today's `record_remote_effect_durable`;
  - `before_attempt` follows R3.

- [ ] **Step 1: Write the failing test.**
  - Integration `test_sync_convergent_points_run_inside_the_executor`: a GitHub sync of an amended synced stack, with `stack_nav_comments` and `sync_update_title` on and `GG_TEST_TRACE_CHANGES` set. Every `git_push`, `pr_title`, `pr_body` and `pr_base` line ends in `executor`.
  - Integration `test_sync_refused_authorize_writes_no_barrier` (Review Focus 2): for the push, title, body and base sites, the fake moves the review's head before the authorize. Assert today's refusal text, and that the sync operation record has `touched_remote == false` for that segment.
- [ ] **Step 2: Run them.** Expected: the first FAILS on `outside`. The second passes before and after; it pins today's behaviour.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run the gates.**
  - Same as Task 2 Step 4.
  - Every existing sync integration test passes unedited, including the stale-lease confirm and `--force` tests (Review Focus 1) and the barrier-failure tests (Review Focus 5).
- [ ] **Step 5: Commit.** Message: `refactor(sync): push and edit reviews through the executor`.

### Task 4: Nav comments and the stack link through `execute_convergent`

**Files:**
- Modify:
  - `crates/gg-core/src/commands/sync.rs`: sites F1–F3 and G's `before_mutation` hand-off;
  - `crates/gg-core/src/github_stacks.rs:353` and `:402`: each `run_link` call goes through `execute_convergent`, whose `Barrier` checkpoint is the existing `before_mutation`. `mutation_attempted` and the uncertainty tracking are unchanged.

**Interfaces:**
- **Consumes:** Task 2.
- F2 keeps the `create_pr_comment` wrapper. Its result type passes through `execute_convergent` unchanged.

- [ ] **Step 1: Write the failing tests.**
  - Extend Task 3's tracing test with `comment_create`, `comment_update` and `comment_delete`. Use one sync run per action: new stack, amended stack, shrunk stack.
  - Integration `test_sync_stack_link_runs_inside_the_executor` (R6): reuse the `github_stacks` integration fixture, set `GG_TEST_TRACE_CHANGES`, and assert every `stack_link` line ends in `executor`.
- [ ] **Step 2: Run them.** Expected: FAIL on `outside`.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run the gates.** Same as Task 3 Step 4. The `github_stacks` and nav-comment integration tests pass unedited.
- [ ] **Step 5: Commit.** Message: `refactor(sync): write nav comments and stack links through the executor`.

### Task 5: The bypass check requires the executor

**Files:**
- Modify: `crates/gg-cli/tests/crash/oracle.rs` (`bypass_check`), `crates/gg-cli/tests/crash/main.rs`.

**Interfaces:**
- `bypass_check` fails when any traced point has `inside_executor == false`, naming the point's number, kind and target. The per-class count comparison stays.

- [ ] **Step 1: Write the failing test.**
  - `bypass_check_fails_on_point_outside_executor` in `main.rs`, in the style of `bypass_check_fails_on_unwrapped_mutation` (`main.rs:134`). Feed the checker a trace with one `outside` line, and assert the error names that point.
- [ ] **Step 2: Run it.** Expected: FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run the gates.**
  - Crash: `every_flow_passes_the_bypass_check` passes for every flow, land and clean included.
  - If any point outside sync is tagged `outside`, stop: it is a remote change that bypasses the executor. Report it.
- [ ] **Step 5: Commit.** Message: `test(crash): fail the bypass check on a change point outside the executor`.

### Task 6: Docs, changelog, report, playground

**Files:**
- Modify:
  - `docs/superpowers/reports/2026-12-03-crash-baseline.md`: "Before PR 7" → "After PR 7", with the per-kind table and R6's `stack_link` coverage;
  - `CHANGELOG.md`: one `refactor` line (R8);
  - the module docs touched in Task 2, if any still say "during migration";
  - `scripts/playground/run.sh` and its `README.md`: new scenarios (spec §7).
- No mdBook or skill change: ordinary use is unchanged and no persisted field changed.

- [ ] **Step 1: Update the report and the changelog.**
- [ ] **Step 2: Add the playground scenarios.** Use `phaseb-*` stacks only, and reuse the existing crash-scenario shape (`first_point`, the trace check and `record`). Each crash is followed by a plain `gg sync`, and each checks the real end state through `gh`.
  - `sync-nav-crash-<comment_update|pr_title|pr_body|git_push>-<before_apply|after_apply>`. The scenario sets `stack_nav_comments` and `sync_update_title` with `gg config` in its clone, syncs a 3-stack, then rewords and amends the middle commit.
  - `sync-after-land-crash-pr_base-<before_apply|after_apply>`: land the first entry, then crash the sync's retarget.
  - `native-sync-crash-stack_link-<before_apply|after_apply>`: with stacks integration on, as the `native-land` scenarios have it.
- [ ] **Step 3: Run the gates.**
  - `cargo test -p gg-cli --test skill_contract --test docs_preview_contract`: PASS.
  - `scripts/playground/run.sh --self-test`: PASS.
  - Full suite, clippy (both commands), differential with the baseline, and crash: all PASS.
- [ ] **Step 4: Commit.** Message: `docs(sync): record that every remote change runs through the executor`.
- [ ] **Step 5: Run the playground (controller).**
  - Run the new scenarios plus `sync-basic`, `sync-crash` and `native-land` against `mrmans0n/git-gud-playground` with the debug build.
  - Put the results table in the PR body.
  - A failing live scenario is handled like R7: stop and report.
