# Direct merge on the journal (Phase B part 2, PR 5) Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Move `gg land`'s direct merge from `StackConfig.direct_merge_attempt` onto the journal and executor. Delete its bespoke arm, combine and resolver code. Prove that every merge crash point converges on GitHub, on GitLab and on the GitHub native-stack async path.

**Architecture:**
- **Journal entry.** Each attempt is one `DirectMerge` journal entry in `Config::pending_remote_changes`.
- **Kind.** One executor kind, `DirectMergeKind`, lives in a new `crates/gg-core/src/direct_merge.rs`.
- **Lifetime.** The entry keeps today's marker lifetime. It is the completion authority from the barrier until `complete_merged_entry`'s final replacement removes it. So `on_applied` keeps it.
- **Recovery.** It goes through `resolve_journal_entry`, behind the two record-only shortcuts that exist today.
- **Reconcile output** is unchanged: one `direct_merge` marker per stack, keyed by the operation id.

**Tech Stack:** Rust, serde, serde_json, git2; the differential `World`, the crash target and the integration tests in `crates/gg-cli/tests/`.

**Spec:** `docs/superpowers/specs/2026-12-03-remote-change-journal-design.md` (§1–§6, §8 item 4).
- **Current-state map:** `docs/superpowers/reports/2026-12-05-direct-merge-current-state.md`. It cites file:line for every writer, reader and test, and each brief names the sections its implementer reads.
- **Model:** the PR 4 plan, `docs/superpowers/plans/2026-12-05-remote-change-journal-pr4-review-creation.md`, is the shape this plan follows.

## Global Constraints

- **Branch:** `nacho/direct-merge-journal`, from `origin/main` at 934f0e0.
- **Strict refactor in ordinary use.**
  - An uninterrupted run shows no user-visible change.
  - The differential suites show no new differences, and `expected-differences.toml` gains no entry.
  - Anything that would change ordinary use is out of scope: stop and report it.
- **Messages:** every line land, clean and reconcile print, every JSONL event and `action`, and every error stays byte-identical. In particular:
  - "direct merge for PR #N failed: {err}; GitHub shows it was not applied, so it is safe to retry";
  - the two async texts (report §1c), "GitHub is still merging PR #N; …" and "GitHub added PR #N to its merge queue, …";
  - the `Remote mutation outcome is uncertain: direct merge for PR #N is unresolved after provider error for operation {op}: …` text;
  - the marker-save failure's "no request was sent";
  - `remote_success_checkpoint_failed("PrMerged effect")`;
  - the authority text "the direct-merge attempt marker remains authoritative" pinned by `LANDING_OUTCOME_PATHS` (integration land.rs:6107).

  These in-run errors stay `GgError::Other`, so land records a per-entry `action: "error"` and carries on, as today (report §2d).
- **Reconcile output:** `gg reconcile`, `--dry-run` and `--dry-run --json` must not change for any state a v0.10.11, v0.10.13 or current-main config can hold.
  - `kind` is `direct_merge` and `key` is the operation id.
  - `review` is the PR number, and the summary is `direct merge of #{n} at {sha7}`.
  - `consequence`, `retry_note = None`, `discardable` and the no-provider `unknown` verdict are unchanged.
- **Phase A safety:**
  - The merge is bound to the validated head (`--match-head-commit` / `--sha`).
  - `verify_landing_identity` and `require_fresh_approval` run right before the merge, as today.
  - A merge at the recorded head into a different base stays Undetermined.
  - An open PR at the head with auto-merge set stays Undetermined.
- **Schema:** the rule is unchanged. Saving writes `CONFIG_SCHEMA_VERSION` 3 while `pending_remote_changes` is non-empty, else 2. `direct_merge_attempt` is read on load and never serialized again.
- **Write order (spec §2):** operation-record barrier, then the entry saved `Attempted`, then the merge. This is today's order.
- **No extra forge reads before the merge.** The `GG_FAKE_RACE_AFTER_FULL_VIEWS` tests (integration land.rs:7424, 2332, 2395, 2472, 9560) must pass unedited. `confirm` stays the default.
- **Clearing rule, stated once.** A `DirectMerge` entry is attempt-only (`owed = false`).
  - The executor removes it on a forge rejection, and when `observe` says the merge is absent.
  - It survives a successful merge.
  - `complete_merged_entry`'s final replacement removes it, in the same save that removes the mapping (land.rs:1300-1356).
  - The resolver removes it on Completed and NotApplied.
  - `gg reconcile --discard-pending` removes it when it is Undetermined.
  - `Config::remove_stack` drops the stack's entries.
  - So after a merge that land did not finish completing, the entry is on disk until the next `gg land` or `gg reconcile`. That command's resolver finds the recorded `PrMerged` and removes the entry, and the "already merged" path completes the PR, as today.
- **Repo rules:**
  - `cargo fmt --all`;
  - `cargo clippy --all-targets --all-features -- -D warnings`;
  - `cargo clippy -p gg-cli --test crash -- -D warnings`;
  - tests for everything;
  - no new persisted field. The payload holds today's `DirectMergeAttempt` fields and nothing else.
- **Commits and pushes:**
  - conventional commits;
  - never bare `git stash`;
  - never `git push`; the controller ships through Alas.
  - If linking fails with "library 'git2' not found", run `cargo clean -p libgit2-sys` (and the `--release` variant) once.

## Rulings made while planning

Each is listed with what it costs if wrong.

- **R1 The entry outlives the merge.**
  - `DirectMergeKind::on_applied` leaves the entry in place, still `Attempted`.
  - The caller's `Complete` checkpoint does **not** finalize the segment; `complete_merged_entry` still does.
  - `validate_merged_completion`, `merged_head`, `finish_land_segment`'s stack lookup and operation pruning read the journal entry where they read the field.
  - This is today's lifetime (report §2a, §9.1).
  - Cost: none; no second authority is invented.
- **R2 Ids.**
  - The journal id is `land:merge:<stack>:<operation_id>`.
  - The reconcile key is `source_operation_id`, and `review = Some(number)`.
  - Payload: `target = {"provider","number","url","source_branch","target_branch"}`, `expected = {"head_sha"}`.
  - A stack holds at most one `DirectMerge` entry, as it holds one slot today. A test asserts this.
  - Cost: none visible.
- **R3 `observe` reads the forge in the run too (no `Mode` split).**
  - Today land re-reads the PR after a non-rejection error, so the executor's own observe replaces `resolve_after_unknown` for this kind.
  - The order changes. Today land finalizes the segment, reads, then appends `PrMerged` to the committed record and completes through the provider-identity path. The executor reads first, records the effect in the live segment, and completes through the direct path.
  - The final record is the same (committed, touched, one `PrMerged`), with one fewer read.
  - Output, `action` and exit code must not change. If an integration test's request count falls, edit it and name it in the PR body.
  - Cost: an edited count, called out.
- **R4 A merge that did not happen keeps `touched_remote = true`.**
  - The NotApplied checkpoint finalizes the segment as touched, as today (`assert_failed_landing_attempt_is_committed`, integration land.rs:5853). It does not copy PR 3's clear.
  - Only the rollback after a failed entry save clears the barrier, as `arm_direct_merge_attempt` does today.
- **R5 The resolver keeps its record-only shortcuts.**
  - `resolve_direct_merge_entry` runs, in order:
    1. the missing-entry and mismatched-key checks;
    2. `recorded_unattempted`: settle NotApplied, no forge read;
    3. `recorded_merge`: settle `Applied(None)`, Completed, no forge read;
    4. otherwise `resolve_journal_entry` with `DirectMergeKind::observe`.
  - This keeps `test_land_recorded_direct_merge_resumes_without_resubmission`'s byte-identical operation records (integration land.rs:7954).
  - It is the PR 3 `resolve_maintenance_entry` shape.
- **R6 The async merge request id stays unsaved.**
  - The PR 3 plan (line 38) deferred "record the uuid" to this PR. It is not recorded.
  - It arrives only inside the PUT's response. Saving it needs a write in the middle of `apply`.
  - Observing a saved id would turn today's NotApplied plus "GitHub is still merging…" into an uncertain result, which is a user-visible change.
  - Today's 409 adoption converges against the fake (report §1c); Task 4's crash flow shows that.
  - **Correction after the live run:** on real GitHub the first rerun after a crash at `pr_merge_async` refuses ("no longer an open, ready review") because GitHub finishes the request between land's reads; a second rerun converges. The same happens after the ordinary "GitHub is still merging" message, and on the build before this PR. It is an existing bug left to its own `fix:`, and the case for storing the request id (this ruling) is reopened there.
  - Cost: if the owner wants it saved, that is a follow-up with its own kind.
- **R7 Native merges get two change points.**
  - `gh::merge_pr` traces the sync `gh pr merge` as `pr_merge` and the `merge-async` PUT as `pr_merge_async`. Both are inside the one `apply` and the one journal entry.
  - `pr_merge_async` wraps the PUT alone; the status polls are reads outside any point.
  - So `after_apply` at `pr_merge_async` is "request accepted, still pending". With the fake's `merge_async_pending_reads` set, the rerun must adopt the pending request through the fake's 409 and send no second merge (R6).
  - Today the two mutations share one point. A native crash flow would fail `every_flow_passes_the_bypass_check` (report §4b).
  - Only native traces change numbering, and no crash flow reaches them today.
- **R8 Unstack leaves the entry, and `remove_stack` drops it.**
  - This is parity with today's field, which dies with the stack config and which unstack never moves.
- **R9 Tests that read the old field.**
  - Integration and differential tests that read `stacks.<s>.direct_merge_attempt` switch to a helper in `crates/gg-cli/tests/common/review_markers.rs`, renamed `pending_markers.rs`.
  - The helper is `direct_merge_attempt(config: &Value, stack) -> Value`. It rebuilds today's on-disk shape from the journal, or returns `null`, in the style of PR 4's helpers.
  - The tests that seed the legacy field keep seeding it; that exercises the load translation.
  - **Allowed expectation edits.** Each is named in the PR body:
    - `test_land_final_replacement_pre_rename_failure_retains_complete_direct_tuple` (7610): "journal empty" becomes "journal holds exactly the DirectMerge entry".
    - `test_land_direct_merge_recovery_requires_the_recorded_target` (9538) and reconcile.rs:429: the byte-equality and not-null checks of the raw field go through the helper.
    - Downward request counts under R3.
  - Any other edit to an existing test means ordinary use changed: stop and report it.
- **R10 Out of scope, for the owner:**
  - `glab mr merge` sets auto-merge by default. glab 1.135 says: "auto-merge is enabled by default. Pass `--auto-merge=false` to merge immediately".
  - A GitLab direct merge while a pipeline runs may therefore queue rather than merge. A lost response then leaves the Undetermined "queued to merge" state.
  - This needs an ordinary-use reproduction and its own `fix:`. This PR passes the same arguments as today.
- **R11 No expected-outcome table.** No merge point needs one: a merge that really happened converges, because the next land adopts it. The table from spec §5 still does not exist. The baseline report says so.

## Review Focus

1. **A v0.10.11 or v0.10.13 config holding `direct_merge_attempt` loads, lists and settles.** This covers both a refused attempt and the after-merge state with `land_maintenance` beside it.
   - `gg reconcile --dry-run --json` is byte-identical to the snapshot from the pre-change binary.
   - The next `gg land` completes as before.
   - Test in Task 1.
2. **Merge succeeded, then land stopped during maintenance.**
   - Within the stopped run, the entry stays until the stop, and it is on disk at schema 3.
   - On the rerun, the startup resolver settles the entry from the recorded `PrMerged` with no forge read for the merge (R5 step 3) and removes it.
   - The landing loop then completes the PR through the "already merged" path (`expected_operation_id = None`, which requires no entry), as today (land.rs:4380-4470).
   - No second merge request is sent, and the final save is schema 2.
   - Test in Task 2.
3. **GitHub answers "still merging" or "merge queue".**
   - Today's exact message is shown.
   - The entry is gone, and the record is committed and touched.
   - The rerun adopts the pending request through 409 and sends no second merge.
   - Test in Task 2, and the crash flow in Task 4.
4. **Merge refused ("Required status check").**
   - No entry is left, and the record is committed and touched.
   - `action: "error"` with today's text, and land moves on as today.
   - Test in Task 2. The existing tests at integration land.rs:10073 and 9413 stay unedited.
5. **Two stacks.**
   - A pending DirectMerge entry on stack A does not block landing B (existing integration land.rs:10378, read through the helper).
   - `gg clean` removing A drops only A's DirectMerge entry. Deletion, maintenance and review entries survive.
   - Test in Task 1.

---

### Task 1: Storage swap: the attempt lives in the journal

All callers keep their current control flow; only the storage changes. Every existing test must pass, edited only as R9 allows.

**Files:**
- Create: `crates/gg-core/src/direct_merge.rs` (ids, payload conversions; the kind arrives in Task 2)
- Modify:
  - `crates/gg-core/src/lib.rs`
  - `crates/gg-core/src/config.rs`:
    - `DirectMergeAttempt` becomes deserialize-only on `StackConfig`;
    - delete `set_direct_merge_attempt` and `clear_direct_merge_attempt` once their callers move;
    - load translation goes next to `translate_legacy_review_markers`;
    - `remove_stack`.
  - `crates/gg-core/src/recovery.rs`: `stack_markers`, the `list_markers` journal-stack filter, `discard`, and `resolve_direct_merge`'s reads.
  - `crates/gg-core/src/commands/land.rs`:
    - `arm_direct_merge_attempt` (writes the entry);
    - `validate_merged_completion`, `merged_head`, the `finish_land_segment` lookup and `complete_merged_entry`'s final removal (reads and removes the entry).
  - `crates/gg-core/src/operations.rs:822-827`: pruning protection by `ChangeKind::DirectMerge`.
- Test:
  - `crates/gg-cli/tests/common/pending_markers.rs`, renamed from `review_markers.rs`, with callers updated;
  - integration `land.rs`, `reconcile.rs`, `worktree.rs` reads (R9);
  - `crates/gg-cli/tests/differential/flows_compat.rs`;
  - new fixture `crates/gg-cli/tests/differential/fixtures/v0.10.13/direct-merge-attempt/`;
  - unit tests in the touched modules.

**Interfaces:**
- **Produces:**
  - `pub fn merge_id(stack: &str, operation_id: &str) -> String` returns `land:merge:<stack>:<operation_id>`.
  - Conversions `DirectMergeAttempt` ⇄ `RemoteChange` follow R2: `kind = DirectMerge`, `state = Attempted`, `source_operation_id = operation_id`, `owed = false`. `TryFrom` returns the malformed-entry error.
  - `pub(crate) fn translate_legacy_direct_merge(config: &mut Config)` is called on load. An entry already in the journal for that stack wins.
  - `Config::direct_merge_attempt(&self, stack: &str) -> Option<DirectMergeAttempt>` (owned), `Config::set_direct_merge_entry(&mut self, attempt: &DirectMergeAttempt)` and `Config::remove_direct_merge_entry(&mut self, stack: &str) -> bool`. The last two are in memory; the caller saves, as today's transactional accessors did.

- [ ] **Step 1: Capture the parity snapshot before any change.**
  - Build the fixture, a v0.10.13-shaped `gg/config.json` with:
    - stack `feat`: a refused-attempt `direct_merge_attempt`, plus a committed touched `land` op with no effect;
    - stack `done`: the after-merge state, `direct_merge_attempt` plus a `land_maintenance` entry, with an op carrying `PrMerged`, as in `v0.10.11/land-maintenance`.
  - Run the **current** binary's `gg reconcile --dry-run --json` on it, with no provider and with the fake provider. Save the output as `reconcile-dry-run.json` and add the fixture to `RECONCILE_SNAPSHOTS`.
- [ ] **Step 2: Write the failing tests.**
  - `compat_v0_10_13_direct_merge_reconcile_parity`: reconcile output equals the snapshot.
  - `compat_v0_10_13_direct_merge_settles`: `gg land` on the fixture ends with an empty journal and no legacy field on disk, and saves schema 2.
  - Unit `translate_legacy_direct_merge_keeps_every_field`.
  - Unit `journal_direct_merge_wins_over_legacy_field`.
  - Unit `direct_merge_saved_only_in_journal`: no `direct_merge_attempt` key, and `"schema_version": 3` while the entry exists.
  - Unit `one_direct_merge_entry_per_stack`: setting a second attempt on a stack replaces the first.
  - Unit `remove_stack_drops_only_its_direct_merge_entry` (Review Focus 5).
  - Unit `pruning_protects_the_direct_merge_operation`.
- [ ] **Step 3: Run them.**
  - Commands: `cargo test -p gg-core direct_merge` and `cargo test -p gg-cli --test differential compat_v0_10_13_direct`.
  - Expected: FAIL.
- [ ] **Step 4: Implement the swap.**
  - `list_markers` includes stacks that have only a DirectMerge journal entry.
  - `discard` removes by journal id.
  - `arm_direct_merge_attempt` keeps its control flow and messages, and writes the entry instead of the field.
- [ ] **Step 5: Run the gates.** All must PASS:
  - the new tests;
  - `cargo test -p gg-core`;
  - `cargo test -p gg-cli --test integration_tests`;
  - `cargo test -p gg-cli --test differential`, with `GG_BASELINE_BIN` set to a 934f0e0 build, so the baseline flows run;
  - `GG_REQUIRE_CRASH=1 cargo test -p gg-cli --test crash`.

  Existing tests are edited only as R9 allows.
- [ ] **Step 6: Commit.** Message: `refactor(land): keep the direct-merge attempt in the journal`.

### Task 2: The merge through the executor

**Files:**
- Modify:
  - `crates/gg-core/src/direct_merge.rs` (the kind);
  - `crates/gg-core/src/commands/land.rs`: the direct-merge arm at :5478-5640, `arm_direct_merge_attempt` (deleted), and the `MergeQueued` / `MergeStillPending` arms of `unknown_outcome_error` (moved to the caller's mapping).

**Interfaces:**
- **Consumes:** Task 1's id, conversions and accessors.
- **Produces:** `pub struct DirectMergeKind`, built from a `&Provider`, the `DirectMergeAttempt`, `squash` and `merge_admin`.
  - `precheck`: Proceed. The identity and approval checks stay before `execute`, unchanged, so the read count is unchanged.
  - `apply`: `provider.merge_pr(number, squash, false, merge_admin, &head_sha)`.
    - It stashes the real error for `take_failure() -> Option<GgError>`, using PR 4's `stand_in` pattern.
    - A `ProviderRejected` is a rejection, and so is nothing else. `MergeQueued` and `MergeStillPending` are not rejections, as today.
  - `observe`: one `read_review` (`get_pr_info`), mapped as `resolve_direct_merge` maps it today (report §2d table):
    - merged at the head into the target → `Applied`;
    - merged at the head into another base → `Unknown("{label} {p}N was merged at the recorded head into {base}, not the recorded target {target}")`;
    - open at the head with auto-merge → `Unknown("… is queued to merge on the provider; …")`;
    - read failure → `Unknown(today's text)`;
    - anything else → `Absent`.
  - `effect`: `PrMerged{number, url}`.
  - `on_applied`: no-op (R1).
  - The caller's checkpoint closure:

    | checkpoint | action |
    |---|---|
    | Barrier | `mark_touched_remote_before_attempt` |
    | Effect | `record_merged_effect_durable`. A failure maps to `remote_success_checkpoint_failed("PrMerged effect")`. |
    | Complete | nothing (R1) |
    | NotApplied | finalize the segment touched (R4) |

    A failed Attempted save rolls back as `arm_direct_merge_attempt` does today: `clear_touched_remote_before_attempt` + `finalize_proven_noop_by_id`, with the "no request was sent" text.

    On `Err(RemoteMutationUncertain)` (observe said Unknown), the entry stays Attempted, as today's Undetermined marker does. The caller then:
    1. saves and finalizes the segment as touched, as today's error path does before `combine` (land.rs:5560-5568);
    2. builds today's uncertain text from `take_failure()` (`{err}`) and `take_unknown_reason()` (`{reason}`).

    The executor's own `RemoteMutationUncertain` wording is never shown.
  - `DirectMergeKind::take_unknown_reason(&self) -> Option<String>` returns the reason the last `observe` gave with `Unknown`.
  - Every in-run outcome other than `Settled` and the durability errors comes back as `GgError::Other`. Land records it as the entry's `action: "error"` and moves on (land.rs:5619-5640); it never does `return Err`.
  - **Brief note:** Task 1 rewrote `arm_direct_merge_attempt` to write the journal. That version is the one this task deletes.
  - **Saves:** the executor saves after `on_applied` even when that is a no-op, which adds one config save on the success path. Before treating a shift as an ordinary-use change, check the tests that inject a failure at the n-th save (integration land.rs:9447 and the 7610 family). A save-index shift caused only by this extra save is fixed in the test's injection index, and named in the PR body.
  - The caller maps the outcomes:
    - `Settled` → `Ok(Some(op))`, as today.
    - `NotApplied` with `take_failure()`:
      - `MergeStillPending` or `MergeQueued` → their own text as `Other`;
      - else → the "…shows it was not applied, so it is safe to retry" `Other`.
    - A rejection → today's rejection text.
    - `Err(RemoteMutationUncertain)` → today's `Other("Remote mutation outcome is uncertain: direct merge for PR #N is unresolved after provider error for operation {op}: {err}; {reason}. Run …")`.

- [ ] **Step 1: Write the failing tests.**
  - Unit, in `direct_merge.rs`:
    - `observe_maps_every_forge_state` (the report §2d table, one case per row);
    - `on_applied_keeps_the_entry`;
    - `async_pending_and_queued_are_not_rejections`.
  - Integration, `crates/gg-cli/tests/integration_tests/land.rs`:
    - `test_land_direct_merge_survives_maintenance_stop_and_completes` (Review Focus 2).
      - The fake fails the first post-merge retarget.
      - After the run, the journal holds the entry and the config is schema 3.
      - The rerun reports the PR "already merged", as today, and sends no merge request.
      - It ends with an empty journal, and the config is schema 2.
    - `test_land_native_pending_merge_clears_entry_and_rerun_adopts` (Review Focus 3). Native fake with `GG_TEST_MERGE_ASYNC_POLLS=0`; today's "still merging" text; the journal is empty and the record committed and touched. Then the fake finishes the merge, and the rerun completes with no second `merge-async` PUT accepted as new.
- [ ] **Step 2: Run them.** Expected: FAIL (the kind does not exist).
- [ ] **Step 3: Implement.**
  - Delete `arm_direct_merge_attempt` and the direct path's `LandingMutation` / `combine` use.
  - `LandingMutation`, `combine` and `resolve_after_unknown` stay for the GitLab train and auto-merge (item 5). Keep `LANDING_OUTCOME_PATHS`' direct-merge row passing unedited: the authority text moves to wherever the caller now builds it.
- [ ] **Step 4: Run the gates.**
  - Same as Task 1 Step 5: all PASS.
  - The tests at integration land.rs:7424, 7460, 7954, 8185, 9413, 9447, 9510, 10073, 10490, 6099, 6432 and 9812 stay unedited, except downward counts under R3.
- [ ] **Step 5: Commit.** Message: `refactor(land): merge through the executor`.

### Task 3: The resolver

**Files:**
- Modify:
  - `crates/gg-core/src/recovery.rs`: `resolve_direct_merge` (replaced) and its dispatch;
  - `crates/gg-core/src/direct_merge.rs`;
  - `crates/gg-core/src/commands/land.rs`: `resolve_after_unknown`'s DirectMerge use, if any remains.

**Interfaces:**
- **Consumes:** Task 2's kind.
- **Produces:** `pub(crate) fn resolve_direct_merge_entry(config: &mut Config, provider: Option<&Provider>, stack: &str, key: &str) -> Result<Outcome>`. It follows R5's order and ends in `resolve_journal_entry`.
  - On `Applied`, it calls `settle_operation(Applied(PrMerged{number,url}))` on `source_operation_id` and returns Completed, then removes the entry. The resolver, unlike `on_applied`, clears it, because recovery found the merge without land's completion running, as today.
  - On `Absent`, `on_not_applied` settles the segment NotApplied, as today.
  - `Unknown` returns Undetermined with the reason text unchanged, and keeps the entry.

- [ ] **Step 1: Port the tests.**
  - Every unit test at recovery.rs:2200-2530, 3969, 4202, 4346 and 4478 keeps its assertions, reseeded through the journal. Port them; do not rewrite their expectations.
  - New unit `resolver_shortcuts_read_no_forge`: a provider double that panics on any read, used on an unattempted record and on a record with `PrMerged`.
- [ ] **Step 2: Run them.** Expected: the ported tests do not compile, or the new test FAILS.
- [ ] **Step 3: Implement.** Delete `resolve_direct_merge`'s body once `resolve_journal_entry` covers it.
- [ ] **Step 4: Run the gates.** Same as Task 2 Step 4.
- [ ] **Step 5: Commit.** Message: `refactor(recovery): settle direct merges through the shared resolver`.

### Task 4: Crash flows on GitLab and GitHub native stacks

**Files:**
- Modify:
  - `crates/gg-core/src/gh.rs`: the `pr_merge_async` change point (R7);
  - `crates/gg-cli/tests/crash/flows.rs` and `main.rs`;
  - `crates/gg-cli/tests/differential/harness.rs`: move `native_synced` here from `flows_regressions.rs:964-971`, reused, not copied;
  - `known-failures.toml` stays empty;
  - `docs/superpowers/reports/2026-12-03-crash-baseline.md`: an "After PR 5" section.

**Interfaces:**
- **Produces:**
  - Flow `CRASH_GITLAB_LAND_DIRECT`:
    - GitLab fake with trains off;
    - setup: a synced 2-entry stack;
    - run: `land --all --clean`; next: the same, `next_runs = 1`.
  - Flow `CRASH_LAND_NATIVE_STACK`:
    - GitHub native fake (`native_synced`) with `merge_async_pending_reads` > 0, so that `after_apply` at `pr_merge_async` leaves a pending request;
    - run: `land --all --clean`; next: the same, `next_runs = 2` only if the restack wait needs it;
    - record the reason in the flow's comment.

- [ ] **Step 1: Add the change point.**
  - Unit test in gh.rs: `native_merge_traces_two_change_points`.
  - The trace of a refused sync merge followed by the PUT reads `pr_merge`, then `pr_merge_async`.
- [ ] **Step 2: Add the flows and run the crash target.**
  - Command: `GG_REQUIRE_CRASH=1 cargo test -p gg-cli --test crash`.
  - Expected:
    - the GitLab trace contains `pr_merge`, and the native trace contains `pr_merge` and `pr_merge_async`;
    - every point passes in every phase;
    - `every_flow_passes_the_bypass_check` passes.
  - A failing point is fixed in the kind's code, never listed (spec §6). Record its root cause in the report.
- [ ] **Step 3: Update the baseline report.** Add the "After PR 5" section: points per kind, the native and GitLab merge points now reached, and R11.
- [ ] **Step 4: Commit.** Message: `test(crash): crash land at GitLab and native-stack merges`.

### Task 5: Docs, changelog, playground

**Files:**
- Modify:
  - `docs/src/configuration.md`: name the kind in the journal section; storage only.
  - `skills/gg/references/recovery.md`: the direct-merge marker now lives in `pending_remote_changes`; still "do not edit". Change only the lines that name the old field.
  - `CHANGELOG.md`.
  - `scripts/playground/run.sh`: fix the stale comment at :185-187, and add scenarios.

- [ ] **Step 1: Update the docs.**
  - Make the edits above.
  - `docs/src/commands/{land,reconcile}.md` change only where they name the old field.
- [ ] **Step 2: Update the changelog.**
  - Add one `refactor` line. It states R3's one-fewer read after a lost response.
  - Add a `fix:` line only if Task 4 found and fixed a non-converging point. It states the outcome after a crash.
- [ ] **Step 3: Add the playground scenarios.**
  - `land-merge-crash-<before_apply|after_apply>` at point 1, reusing the `land-maint-crash-push` shape.
  - `native-land-merge-crash-<pr_merge|pr_merge_async>-<before_apply|after_apply>`.
  - Each is followed by `gg land`, with `phaseb-*` branches only.
- [ ] **Step 4: Run the gates.**
  - `cargo test -p gg-cli --test skill_contract --test docs_preview_contract`: PASS.
  - `mdbook build docs`: OK.
- [ ] **Step 5: Commit.** Message: `docs(land): describe where the direct-merge attempt is journaled`.
- [ ] **Step 6: Run the playground (controller).**
  - Run the scenarios and `native-land` against `mrmans0n/git-gud-playground` with the debug build.
  - Put the results table in the PR body.
