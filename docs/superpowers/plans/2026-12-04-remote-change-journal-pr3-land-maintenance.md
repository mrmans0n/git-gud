# Land maintenance on the journal (Phase B part 2, PR 3) Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Move land's post-merge retargets and force-pushes from `land_maintenance` onto the journal and executor, and make the land crash points converge: a crash during maintenance no longer strands HEAD on an entry branch, and a rerun counts an entry land rebased before merging it.

**Architecture:**
- Each retarget and each push becomes its own `RemoteChange` (kind `LandMaintenance`, attempt-only) in `Config::pending_remote_changes`, run by `executor::execute` through two kinds, `RetargetKind` and `PushKind`, in a new `crates/gg-core/src/land_maintenance.rs`.
- Local rebases are local, so they stay in a slimmed `land_maintenance` (spec §3). That record also gains the caller's checkout, so the next `gg land` can put HEAD back before it loads the stack.
- `gg reconcile` still shows one `land_maintenance` marker per merged entry, built from both stores.
- Land deletions record the stack commit land merged, so `land --clean` counts an entry rebased before it merged.

**Tech Stack:** Rust, serde, git2; the differential `World`, the crash target and the integration tests in `crates/gg-cli/tests/`.

**Spec:** `docs/superpowers/specs/2026-12-03-remote-change-journal-design.md` (§1–§6, §8 item 2). Evidence: `crates/gg-cli/tests/crash/known-failures.toml` (the `crash_land_all_clean` and `crash_gitlab_land_train` entries); root causes confirmed by reproduction on 2026-12-04 (Tasks 3–5 record them).

## Global Constraints

- **Branch:** `nacho/land-maintenance-journal`, from `origin/main` at 90756bc.
- **Strict refactor in ordinary use, except one approved extension.** PR 2's owner-approved fix (2026-12-04, "`land --clean` cleans up when the remaining stack entries were landed by an earlier `gg land`") is extended to entries land rebased before merging them (Task 4). This is an ordinary-use change: flow `land_all_clean_rerun_after_third_merge_rejected` now cleans. **The owner confirms this extension before the PR is opened.** It changes an existing test expectation, so the PR title carries `!` (CLAUDE.md change discipline). Anything else that changes ordinary use is out of scope: stop and report it.
- **Differences:** every new differential difference is an `intended` entry in `crates/gg-cli/tests/differential/expected-differences.toml`, with a reason. Removing or rewriting an existing entry is fine when the difference it describes is gone or changed.
- **Reconcile output:** `gg reconcile` and `gg reconcile --dry-run --json` output must not change for any state a v0.10.13 or current-main config can hold: `kind` = `land_maintenance`, key = the merged GG-ID, `review` = the merged review, the same descriptions (`retarget of #N`, `push of <branch>`, `local rebase of <branch>`, "completed local rebases", "finished post-merge maintenance") and resolutions.
- **Phase A safety:**
  - A retarget re-reads the review after the attempt is saved and refuses on a changed source, state or base (today's `confirm`-time refusals, same reasons: `lookup-failed`, `wrong-review`, `wrong-source`, `invalid-state`, `third-base`, `missing-base`).
  - A push stays leased on the branch's pre-rebase tip.
  - A genuinely unknown outcome fails closed with `RemoteMutationUncertain`.
  - Local rebases and checkout restores never overwrite uncommitted changes (safe checkout only).
- **Schema:** unchanged rule from PR 2. Saving writes `CONFIG_SCHEMA_VERSION` (3) when `pending_remote_changes` is non-empty, else 2. `LandMaintenanceProgress.retargets` and `.pushes` are read on load and never serialized again.
- **Write order (spec §2):** operation-record barrier, then the journal entry saved `Attempted`, then the apply.
- **No extra forge reads on uninterrupted runs.** `observe` runs only after a non-rejection apply error, or in the resolver. Provider-call counts in the differential flows must not rise.
- **Clearing rule, stated once:** a maintenance journal entry is attempt-only (`owed = false`). It is cleared by:
  - the executor, on success, on a forge rejection, or when `confirm` blocks;
  - the resolver, on `Completed` or `NotApplied`;
  - `gg reconcile --discard-pending`.
  The new `LandMaintenanceProgress.caller_checkout` is cleared when land restores the checkout, with its progress record, and by `--discard-pending`.
- **Repo rules:** `cargo fmt --all`; `cargo clippy --all-targets --all-features -- -D warnings`; `cargo clippy -p gg-cli --test crash -- -D warnings`; tests for everything; a new persisted field states what clears it and is handled in `crates/gg-core/src/recovery.rs`.
- **Commits and pushes:** conventional commits, never bare `git stash`, never `git push` (the controller ships through Alas). If linking fails with "library 'git2' not found": `cargo clean -p libgit2-sys` (and the `--release` variant) once.
- **Out of scope (moved, owner to be told):** clean's own branch-delete path onto the executor (its own small PR, deletion kind); recording a pending GitHub async-merge uuid (direct-merge PR, it extends `direct_merge_attempt`).

## Review Focus

1. **A v0.10.13 config with an `attempted` retarget or push (and `completed` steps next to it) loads and settles.** Attempted steps become `Attempted` journal entries; completed steps are dropped; the next `gg land` resolves them exactly as before. An attempted push with no recorded OID resolves `NotApplied`, as today. Test in Task 1.
2. **`gg reconcile --dry-run --json` for every maintenance shape is identical before and after:** retarget-only, push-only, local-rebase-only, completed local rebases, finished progress, and a merged entry whose steps are only in the journal. Test in Task 1.
3. **A forge rejection of a retarget clears its entry and says nothing about a kept marker.** The next `gg land` does not report it as pending. Test in Task 2.
4. **An entry amended locally after land merged it is not "landed earlier".** `land --clean` keeps a stack whose unmapped entry's commit is neither the merged head nor the commit land merged. Test in Task 4.
5. **A crash restore never fights the user:** HEAD is restored only in the worktree that saved it, only when HEAD is still where land left it, and never over uncommitted changes. Otherwise land fails with today's error plus a line naming the saved checkout. Test in Task 3.

---

### Task 1: Maintenance steps as journal entries, reconcile parity

**Files:**
- Create: `crates/gg-core/src/land_maintenance.rs` (payload types and conversions only in this task; the kinds come in Task 2)
- Modify: `crates/gg-core/src/lib.rs` (module), `crates/gg-core/src/config.rs` (`LandMaintenanceProgress`, load-time translation), `crates/gg-core/src/recovery.rs` (`list_markers`, discard), `crates/gg-core/src/operations.rs:807-847` (protected operation ids)

**Interfaces:**
- **Produces:**
  - Journal ids: `land:retarget:<stack>:<merged_entry>:<review>` and `land:push:<stack>:<merged_entry>:<branch>`.
  - `RemoteChange` for a retarget: `kind = LandMaintenance`, `stack`, `review = Some(merged_mr)`, `target = {"step":"retarget","merged_entry","merged_mr","review","base"}`, `expected = {"source_branch","previous_base"}`, `owed = false`.
  - `RemoteChange` for a push: `target = {"step":"push","merged_entry","merged_mr","remote":"origin","branch","oid": <rebased oid or null>}`, `expected = {"lease": <pre-rebase oid>}`, `owed = false`.
  - `pub(crate) enum MaintenanceStep { Retarget { merged_entry: String, merged_mr: u64, review: u64, base: String, source_branch: String, previous_base: String }, Push { merged_entry: String, merged_mr: u64, branch: String, oid: Option<String>, lease: Option<String> } }` with `impl From<(&str /*stack*/, &MaintenanceStep, ChangeState, &str /*operation id*/)> for RemoteChange` and `impl TryFrom<&RemoteChange> for MaintenanceStep`.
  - `pub(crate) fn maintenance_entries<'a>(config: &'a Config, stack: &str, merged_entry: &str) -> impl Iterator<Item = &'a RemoteChange>`.
  - `pub(crate) fn translate_legacy_maintenance(config: &mut Config)`: moves every `Attempted` legacy retarget and push into the journal and drops `Completed` ones. **Written and unit-tested here, wired into `Config::load` in Task 2**, in the same commit that switches land's writes. Until then land keeps writing the legacy fields, so the tree stays green between tasks.
  - From Task 2 on, `LandMaintenanceProgress` keeps `merged_mr` and `local_rebases`; `retargets` and `pushes` become deserialize-only (`#[serde(default, skip_serializing)]`), drained on load the way PR 2 drains `pending_remote_branch_deletions`.
- **Consumes:** PR 2's journal types (`RemoteChange`, `ChangeKind::LandMaintenance`, `ChangeState`) and load-translation hook in `config.rs`.

- [ ] **Step 1: Write failing tests (`land_maintenance.rs` tests, calling `translate_legacy_maintenance` directly)**
  - `legacy_attempted_retarget_becomes_journal_entry`: a v0.10.13 fixture with `retargets: {"102": attempted, target_base "main", source_branch, previous_base}` and `pushes: {"u/s--c-2": completed}`. After translation: one `Attempted` journal entry with id `land:retarget:s:c-1:102`, its target and expected fields as above; no push entry; `land_maintenance["c-1"]` still present with `merged_mr` and empty legacy maps.
  - `legacy_attempted_push_without_oid_has_null_oid`: an attempted push with no `pushed_oid` and no recorded `land:expected_oid` → one entry with `target.oid == null`. With a local rebase `rebased_oid`, that OID is used (today's `recorded_push_target` fallback order: operation record first, then the local rebase).
  - `step_round_trips_through_remote_change`: both `MaintenanceStep` variants.
- [ ] **Step 2: Write failing reconcile-parity tests (`recovery.rs` tests)**
  - `land_maintenance_markers_match_legacy_listing`: for each shape in Review Focus 2, build the legacy config, take `list_markers` (kind, key, review, description) **on main's code** and paste the expected values into the test, then assert the migrated listing equals them. Shapes: retarget-only; push-only; retarget + push attempted (description lists retargets before pushes, then local rebases); completed local rebases only; finished progress (mapping removed); journal entries with no `land_maintenance` record (still one marker, review = merged_mr).
  - `discard_land_maintenance_drops_journal_steps_and_attempted_rebases`: discard removes that merged entry's journal entries, keeps completed local rebases, removes the progress when finished.
- [ ] **Step 3: Run them and confirm they fail.** Run: `cargo test -p gg-core legacy_attempted_ land_maintenance_markers discard_land_maintenance`. Expected: FAIL (items undefined).
- [ ] **Step 4: Implement.**
  - `list_markers`: the set of merged entries is the union of `land_maintenance` keys and the `merged_entry` of this stack's `LandMaintenance` journal entries; steps listed from the journal (entries are always `Attempted`), then attempted local rebases. Keep today's filter (attempted step, any local rebase, or finished) and wording.
  - Discard: also `retain` away the merged entry's journal entries.
  - `operations.rs`: protect the `source_operation_id` of every `LandMaintenance` journal entry instead of walking `retargets`/`pushes`.
  - `validate_merged_authority_mapping` (`land.rs:~950`): the `merged_mr` consistency check also rejects a journal entry for `gg_id` whose `merged_mr != pr_num`.
- [ ] **Step 5: Run the tests above plus `cargo test -p gg-core` and `cargo test -p gg-cli --test integration_tests land`.** Expected: PASS. Land still writes and reads the legacy fields in this task; listing and discard read both stores.
- [ ] **Step 6: Commit** `refactor(land): store post-merge retargets and pushes as journal entries`.

### Task 2: `RetargetKind` and `PushKind` through the executor

**Files:**
- Modify: `crates/gg-core/src/land_maintenance.rs`, `crates/gg-core/src/commands/land.rs` (`journaled_retarget`, `journaled_push`, `arm_maintenance_attempt`, `MaintenanceCtx::update`, `finalize_maintenance_segment`), `crates/gg-core/src/recovery.rs` (`resolve_land_maintenance`, `resolve_retarget`), `crates/gg-core/src/git.rs` (classified leased push)
- Test: `land_maintenance.rs` unit tests, `crates/gg-cli/tests/integration_tests/` land tests, differential suite

**Interfaces:**
- **Produces:**
  - `pub(crate) struct RetargetKind<'a> { provider: &'a Provider, step: MaintenanceStep /* Retarget */ }`, `impl RemoteChangeKind`:
    - `precheck`: `Proceed` (the discovery read and the `previous == base` early return stay in the caller, before the entry exists, as today).
    - `confirm`: today's fresh re-read; a refusal is `Block("Refusing <what>: <reason>")` with today's reason strings.
    - `apply`: `provider.update_pr_base(review, base)`.
    - `observe`: today's `resolve_retarget` rule: base == target → `Applied`; read error → `Unknown(reason)`; otherwise `Absent`.
    - `effect`: `RemoteEffect::PrBaseUpdated { number: review, base }`.
  - `pub(crate) struct PushKind<'a> { repo: &'a Repository, step: MaintenanceStep /* Push */ }`:
    - `precheck`: `Proceed`; the live checks and `forge_holds_same_rebase` stay in the caller before the entry exists.
    - `apply`: `git::force_push_at_lease_classified(repo, "origin", branch, rebased, lease) -> Result<()>` (new in `git.rs`, built like `delete_remote_branch_at_oid_classified`: a lease refusal is `ProviderRejected` via `provider_error::is_push_refused`, anything else `Other`). It keeps the `git_push` change point, target `origin/<branch>`, and the `LAND_PUSH_DISPATCHES` test counter.
    - `observe`: live remote OID == `oid` → `Applied`; read error → `Unknown`; otherwise (including `oid == null`) `Absent`.
    - `effect`: `RemoteEffect::Pushed { remote: "origin", branch, force: true }`.
  - The segment checkpoint callback behaves like `RemoteDeletionSegmentOwner` (`clean.rs:46`): `Barrier` → `mark_touched_remote_before_attempt`; `Effect` → `record_remote_effect_durable`; `Complete` → `finalize_maintenance_segment(.., effects, touched_remote = true, ..)` with its exact read-back; `NotApplied` → clear the barrier and finalize as a no-op.
- **Consumes:** Task 1's `MaintenanceStep`, ids and conversions; `executor::execute`; `recovery::resolve_journal_entry`.

- [ ] **Step 1: Write failing unit tests (`land_maintenance.rs`, `config.rs`)**
  - `legacy_maintenance_drained_on_load` (`config.rs`): loading the Task 1 fixture yields the journal entry; saving omits `retargets`/`pushes` and writes `schema_version == 3`; saving after the entry settles writes 2.
  - `retarget_observe`: fake `Provider` read returning base == target → `Applied`; == previous → `Absent`; a third base → `Absent`; error → `Unknown`.
  - `retarget_confirm_refusals`: each reason string above yields `Block` with the exact text `Refusing retarget of PR #102 to main: <reason>`.
  - `push_observe`: live == oid → `Applied`; live == lease → `Absent`; `oid == null` → `Absent`; unreadable remote → `Unknown`.
- [ ] **Step 2: Write failing integration tests (land tests)**
  - `land_retarget_rejection_clears_its_entry`: the fake `gh pr edit --base` fails with a rejection (`GraphQL: ... (updatePullRequest)`). `gg land --all` exits 1; stderr contains `retarget of PR #102 to main failed` and not `keeps the attempt marker`; `gg reconcile --dry-run --json` lists no `land_maintenance` marker; config has no journal entry.
  - `land_retarget_network_failure_resolves_on_rerun`: `gh pr edit` applies then fails without a rejection (the fake's apply-then-fail mode): land exits 1 and keeps an `Attempted` entry; the rerun resolves it `Completed` from the forge and finishes.
  - `land_push_lease_refusal_is_rejected_not_uncertain`: the remote branch moved between the live check and the push (use the existing `gg-test-push-ambiguous` style seam or a pre-push hook in the test remote): land exits 1 with today's lease wording, no entry left.
  - `maintenance_call_counts_unchanged`: on the existing 3-entry `land --all` integration flow, `LIVE_PUSH_READS` and provider `get_pr_info` counts equal main's (paste main's numbers).
- [ ] **Step 3: Run and confirm they fail.**
- [ ] **Step 4: Implement.**
  - Wire `translate_legacy_maintenance` into `Config::load` and make `retargets`/`pushes` deserialize-only (Task 1's Interfaces).
  - `journaled_retarget` / `journaled_push` build the step, open the segment with today's `segment_args`, and call `executor::execute` with `save = config.save` (wrapped in today's `DurabilityCheckpoint` wording) and the checkpoint callback above.
  - Outcomes: `Applied`/`AlreadyDone` → `Ok(())`. `Blocked(reason)` → `Err(Other(reason))`. A rejection error → `Err(Other("<what> failed: <error>"))`. `NotApplied` (observed absent after a failed apply) → `Err(Other("<what> failed: <error>; nothing was changed, rerun `gg land`"))`. `RemoteMutationUncertain` passes through.
  - Delete `arm_maintenance_attempt`, the `Completed` skip-caches (the existing `previous == base` and `live == rebased` checks are the idempotence now), `LandMaintenanceMutation`, `LandMaintenanceMutationWire` (keep a deserialize-only legacy struct for Task 1's translation), and `resolve_retarget`.
  - `resolve_land_maintenance`: for each journal entry of the merged entry, build the kind and call `resolve_journal_entry`; on `Completed` call `settle_operation(.., Settle::Applied(effect))`, on `NotApplied` `settle_operation(.., Settle::NotApplied)`, with today's cites and the entry's `source_operation_id` captured before resolving. Then local rebases exactly as today, except the stale-completed-rebase rule drops only the local rebase (there is no push record any more).
- [ ] **Step 5: Run** `cargo test -p gg-core`, `cargo test -p gg-cli --test integration_tests land`, and the differential suite (`GG_BASELINE_BIN=$PWD/target/baseline/bin/gg GG_REQUIRE_BASELINE=1 cargo test -p gg-cli --test differential`). Expected: PASS with no new differences.
- [ ] **Step 6: Commit** `refactor(land): run post-merge retargets and pushes through the executor`.

### Task 3: Put HEAD back after a crash in land maintenance

Root cause (reproduced 2026-12-04):
- `rebase_remaining_branches` holds the caller checkout only in memory (`land.rs:~1786`) and restores it at the end (`~1834`).
- After a crash, the next `gg land` fails in `Stack::load` (`land.rs:~3875`, error at `stack.rs:424`) before `resolve_land_markers` runs. Checking out the stack branch by hand makes points 4, 5 and 7 converge in one run.
- The operation record cannot stand in for the saved checkout. All of a run's segments are checkpoints of one record, and for the second branch, the `local_rebase` checkpoint that `load_segment` returns has HEAD on the first entry branch. That is why the checkout gets its own field.
- Correct the doc comment on `LandLocalRebase.operation_id` (`config.rs:~361`), which claims the record holds the caller's HEAD.

**Files:**
- Modify: `crates/gg-core/src/config.rs` (`LandMaintenanceProgress.caller_checkout`), `crates/gg-core/src/commands/land.rs` (`rebase_remaining_branches`, `CallerCheckout`, `run_inner` before `Stack::load`), `crates/gg-core/src/recovery.rs` (discard, listing)
- Test: land integration tests, crash target

**Interfaces:**
- **Produces:**
  - `pub struct SavedCallerCheckout { pub git_dir: String, pub head: SavedHead, pub left_on: String }` with `#[serde(tag = "kind", rename_all = "snake_case")] pub enum SavedHead { Attached { reference: String, oid: String }, Detached { oid: String } }`. `left_on` is the `refs/heads/...` land checks out (the entry branch being rebased; updated before each checkout).
  - `LandMaintenanceProgress.caller_checkout: Option<SavedCallerCheckout>` (`skip_serializing_if = "Option::is_none"`).
  - `fn restore_interrupted_land_checkout(repo: &git2::Repository, config: &mut Config) -> Result<()>` in `land.rs`, called in `run_inner` right after `Config::load_with_global` and before `Stack::load`.
- **Consumes:** `CallerCheckout::{capture, restore}`.

- [ ] **Step 1: Write failing tests**
  - Integration `land_restores_checkout_after_crash_in_push`: arm `GG_TEST_CRASH_AT` at the first `git_push` `before_apply` of a 3-entry `land --all --clean`; after the crash HEAD is on an entry branch; the next `gg land --all --clean` exits 0 and ends with HEAD on the stack branch (or wherever the user started), the stack cleaned.
  - `restore_skips_other_worktree`: `caller_checkout.git_dir` names another worktree → no checkout change, land fails with today's "not a stack branch" error plus `land left this worktree's checkout on <left_on>; the saved checkout belongs to <git_dir>`.
  - `restore_refuses_dirty_tree`: uncommitted tracked change → no checkout, error names the saved checkout and says to commit or stash, then rerun.
  - `restore_skips_when_head_moved`: HEAD is not on `left_on` (the user switched away) → the field is cleared and nothing is checked out.
  - `discard_clears_caller_checkout` (recovery tests).
- [ ] **Step 2: Run and confirm they fail.**
- [ ] **Step 3: Implement.**
  - In `rebase_remaining_branches`, save `caller_checkout` (with `left_on`) in the same config save that precedes the first checkout, and update `left_on` before each later checkout. Clear it in the save after a successful `restore`.
  - `restore_interrupted_land_checkout`, for each stack's progress with a `caller_checkout`:
    - another worktree's `git_dir`, or a rebase in progress: leave it; if `Stack::load` then fails, append the "land left this worktree's checkout…" line to its error.
    - HEAD is not attached to `left_on`: the user moved on; clear the field and save.
    - HEAD on `left_on` and the tree is dirty: return an error naming the saved checkout and saying to commit or stash, then rerun `gg land`.
    - otherwise: `CallerCheckout::restore` (safe checkout), clear the field, save.
  - `final replacement` in `complete_merged_entry` already removes the progress, and with it the field.
  - Reconcile: a progress with only a `caller_checkout` lists as today's "completed local rebases" marker (the field never exists without local rebases); discard drops it.
- [ ] **Step 4: Run** the tests above, then `GG_REQUIRE_CRASH=1 cargo test -p gg-cli --test crash`. Expected: the six `crash_land_all_clean` `git_push` known failures now report "no longer fails": remove those entries from `known-failures.toml`.
- [ ] **Step 5: Commit** `fix(land): restore the caller's checkout after an interrupted post-merge rebase`.

### Task 4: Count an entry land rebased before merging it

**Files:**
- Modify: `crates/gg-core/src/config.rs` (`PendingRemoteBranchDeletion.landed_entry_oid`), `crates/gg-core/src/journal.rs` (deletion conversions), `crates/gg-core/src/commands/land.rs` (`land_deletion_intent`, `landed_earlier`)
- Test: land tests, differential `flows_regressions.rs`, `expected-differences.toml`, crash `known-failures.toml`

**Interfaces:**
- **Produces:**
  - `PendingRemoteBranchDeletion.landed_entry_oid: Option<String>`: the stack commit of the entry land merged, as loaded by that `gg land`. In the journal it is `target.landed_entry_oid` (absent when `None`). Cleared with the deletion entry.
  - `land_deletion_intent(stack, entry: &StackEntry, gg_id, pr_num, head_sha, operation_id, remote)` sets it from `entry.oid`.
  - `landed_earlier` also matches `intent.landed_entry_oid == Some(entry.oid)`.
- **Consumes:** PR 2's deletion journal conversions.

- [ ] **Step 1: Write failing tests**
  - Unit `landed_earlier_counts_the_merged_stack_commit`: a land deletion whose `expected_oid` is the rebased head and `landed_entry_oid` the entry's commit → true.
  - Unit `landed_earlier_rejects_amended_entry`: `landed_entry_oid` is the old commit, the entry's commit differs (amended locally) → false.
  - Unit `legacy_land_deletion_without_entry_oid_counts_only_at_merged_head`.
  - Journal round-trip: `landed_entry_oid` survives `RemoteChange` ↔ `PendingRemoteBranchDeletion`.
  - Differential `land_all_clean_rerun_after_third_merge_rejected`: flip the candidate assertion to `cleaned: true`, all three entry branches deleted, stack removed.
- [ ] **Step 2: Run and confirm they fail.**
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Update `expected-differences.toml`.** Rewrite the R16 entry's reason: the candidate now cleans on the rerun (v0.10.10 keeps the stack), as the owner-approved extension of PR 2's fix; adjust `fields` to the paths that differ.
- [ ] **Step 5: Run** the differential suite and `GG_REQUIRE_CRASH=1 cargo test -p gg-cli --test crash`. Expected: the two point-8 `pr_merge #103` known failures no longer fail: remove them.
- [ ] **Step 6: Commit** `fix(land): count an entry rebased before merging as landed`.

### Task 4b: Land cleanup keeps a stack its rebase could not empty

Added 2026-12-05, owner decision ("fold into PR 3").

Root cause, reproduced: `run_land_cleanup` (`land.rs:~6008`) ignores its rebase result (`let _ = rebase::run_with_repo(...)`). Repro steps:
1. Land #101.
2. Amend #102 without syncing.
3. Run `gg land --all --clean`.

Cleanup becomes due: #101 landed earlier at its merged head, and #102/#103 land in this run. The rebase onto the base then stops on a conflict, the stack is removed anyway, and the repo is left mid-rebase with the amendment reachable from no ref. v0.10.10 keeps the stack in this flow. It already loses work when the amended entry is merged in the same run with nothing landed earlier; this fix changes that too (owner-approved).

**Files:** `crates/gg-core/src/commands/land.rs` (`run_land_cleanup`, and `finish_empty_stack_cleanup` if it rebases), `crates/gg-cli/tests/differential/flows_regressions.rs`, `expected-differences.toml`, `docs/src/commands/land.md`, `skills/gg/references/landing-and-cleanup.md`, `CHANGELOG.md` is Task 6.

**Interfaces:**
- **Produces:** `fn rebase_for_cleanup(repo, stack_name, base, structured) -> Result<CleanupRebase>` with `enum CleanupRebase { Emptied, Kept(String /*reason*/) }`. `Emptied` means the rebase finished and the stack branch has no commits beyond `origin/<base>` (the same `<base>` the rebase used). The function returns `Kept` in two cases:
  - The rebase failed or stopped. It runs `git rebase --abort` when a rebase is in progress, and checks that the stack branch is back at its pre-cleanup tip.
  - Commits remain on the stack after the rebase.

  On `Kept`, cleanup does not run: no stack removal, no branch deletions. Land deletions stay queued for a later `gg clean`. The run exits 0 with a warning: `Kept stack <name>: <reason>. Its land deletions stay queued; sync or drop the remaining commits, then run \`gg clean\`.` JSON keeps `cleaned: false`, and the warning appears in `warnings`.

- [ ] **Step 1: Write failing tests**
  - Differential `land_all_clean_with_unsynced_amended_middle_entry`, the Minor 5 probe in `.superpowers/sdd/.../task-4-probe-middle-amend-flow.rs`: three entries; land #101; amend #102 without syncing; `land --all --clean`. Candidate: exit 0; stack kept; the amended commit reachable from the stack branch; no rebase in progress; warning text present. Record the baseline difference as `intended` if one exists.
  - Differential `land_all_clean_same_run_unsynced_amend_keeps_stack`: three entries; amend #102 without syncing; `land --all --clean` in one run. Candidate keeps the stack and the amendment. v0.10.10 cleans it: record as `intended`, with reason "owner-approved 2026-12-05: cleanup no longer removes a stack whose rebase leaves unmerged commits".
  - Unit or integration: a conflicting cleanup rebase leaves HEAD and the stack branch exactly as before cleanup.
- [ ] **Step 2: Run them and confirm they fail.**
- [ ] **Step 3: Implement.** Use the result in `run_land_cleanup` and in the empty-stack path, if that path rebases.
- [ ] **Step 4: Docs.** Replace Task 4's scoped sentence in land.md and the skill: cleanup keeps a stack whose rebase onto the base leaves commits or conflicts, whether the entry merged in this run or earlier. The skill line changes an agent decision: after a kept stack, inspect, then sync or drop, then `gg clean`.
- [ ] **Step 5: Run** all gates (fmt, both clippies, gg-core, integration land/clean/reconcile, differential with baseline, crash with `GG_REQUIRE_CRASH=1`, skill_contract). Every other flow must be unchanged; the happy-path `land --all --clean` flows still clean.
- [ ] **Step 6: Commit** `fix(land): keep the stack when cleanup's rebase leaves unmerged commits`.

### Task 5: The GitLab train crash flow's next command

Root cause (investigated 2026-12-04; full notes in the controller's scratchpad, `gitlab-train-rootcause.md`):
- The fake GitLab merges an MR as soon as it joins the train, and `gg land` without `--wait` stops after queueing (`land.rs:~5078`). So the flow needs three runs: setup's run 1, the crashed run 2, and the reference's run 3 (`next`).
- For `pr_base #102` (all three phases) and `git_push` `lost_response`, the crashed run's `next` redoes exactly what an uncrashed run 2 does: retarget, rebase, push, queue !102. It exits 0 one step behind the reference, and one more run reaches the reference exactly. This is not a gg bug, and changing gg to continue after queueing would change ordinary use for no gain on a real, asynchronous GitLab.
- `git_push` `before_apply`/`after_apply` are the HEAD cause that Task 3 fixes, with the same one-step lag behind it.
- **Ruling:** the flow declares its next command as two runs of `land --all --clean`, because without `--wait` one land run queues one MR. This is a per-flow declaration (spec §5: "each flow's N is declared in a table"), not a retry. It costs one extra land run per crash point of that flow; if wrong, the four entries go back to the list.

**Files:** `crates/gg-cli/tests/crash/oracle.rs` (`CrashFlow`), `crates/gg-cli/tests/crash/flows.rs`, `crates/gg-cli/tests/crash/known-failures.toml`

**Interfaces:**
- **Produces:** `CrashFlow.next_runs: usize`, how many times the crashed path runs `next` before judging. It is 1 for every flow except `crash_gitlab_land_train`, which is 2. The reference path is unchanged. The existing "second run only after a non-zero exit with a retry note" rule still applies on top, within each declared run.

- [ ] **Step 1:** Add the field and set it on every flow. In `check_crash_flow`, run `next` `next_runs` times on the crashed path; every run's exit and output feed the judge as today.
- [ ] **Step 2:** Run `GG_REQUIRE_CRASH=1 cargo test -p gg-cli --test crash` (after Tasks 3 and 4). Expected: the `crash_gitlab_land_train` `pr_base #102` ×3 and `git_push` ×3 entries report "no longer fails"; remove them. If `train_add #102` also passes, remove it too; otherwise correct its reason (the deletion is queued only after maintenance, `land.rs:~1227`), and leave it for the GitLab-queue PR.
- [ ] **Step 3:** Check a second `next` does no harm on a converged state: the extra run on the `after_settle`-equivalent points must leave the reference state unchanged (the judge already compares it).
- [ ] **Step 4: Commit** `test(crash): run the GitLab train flow's next command once per queued MR`.

### Task 6: Docs, changelog, playground

**Files:** `docs/src/configuration.md` (journal entry kinds), `docs/src/commands/land.md` (rerun after a crash restores the checkout; `--clean` counts rebased entries), `CHANGELOG.md` `[Unreleased]` → `### Fixed`, `scripts/playground/run.sh`

- [ ] **Step 1:** Document both fixes and the journal's new kind in the pages above; CHANGELOG lines: "`gg land` puts your checkout back after it was interrupted while rebasing the rest of the stack" and "`gg land --clean` cleans up when an earlier `gg land` merged entries it had rebased".
- [ ] **Step 2:** Add playground scenarios `land-maint-crash-push` (3-entry stack, `GG_TEST_CRASH_AT` on the first `git_push` in each phase, then `gg land --all --clean`; check PRs merged, branches deleted, HEAD on the stack branch) and `land-maint-retarget-rejected` only if it can be triggered on real GitHub without a native stack; otherwise note it is fake-only.
- [ ] **Step 3:** Full gate: fmt, both clippies, `cargo test --all-features`, differential with baseline, crash with `GG_REQUIRE_CRASH=1`, `skill_contract`.
- [ ] **Step 4: Commit** `docs(land): describe crash recovery of post-merge maintenance`.
