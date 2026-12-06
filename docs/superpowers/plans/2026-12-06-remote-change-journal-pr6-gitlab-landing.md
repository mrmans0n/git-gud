# GitLab landing requests on the journal (Phase B part 2, PR 6) Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Move `gg land`'s GitLab landing requests (squash disable, pipeline start, merge-train queue and requeue, auto-merge) from `StackConfig.gitlab_landing_attempt` / `.gitlab_merge_train_queue_attempt` onto the journal and executor, delete `combine`, `resolve_after_unknown`, `pending_marker_error` and the slot resolvers, and prove every point of these kinds converges after a crash, including the squash, pipeline and auto-merge points no crash flow reaches today.

**Architecture:**
- Each attempt becomes one journal entry in `Config::pending_remote_changes`. The kinds keep their reconcile names: `GitLabLanding` (squash, pipeline, auto-merge) and `GitLabTrainQueue` (queue, requeue).
- Two executor kinds in a new `crates/gg-core/src/gitlab_landing.rs`: `GitLabQueueKind` (queue, requeue, auto-merge) and `GitLabHandoffKind` (squash, pipeline). The hand-off kind keeps its entry after apply, marked completed, as today's Completed slot is kept (PR 5's R1 shape).
- `gg reconcile` output is unchanged.

**Tech Stack:** Rust, serde, serde_json, git2; the differential `World` and its fake `glab`, the crash target and the integration tests in `crates/gg-cli/tests/`.

**Spec:** `docs/superpowers/specs/2026-12-03-remote-change-journal-design.md` (§1–§6, §8 item 5).
- Current-state map with file:line for every writer, reader and test: `docs/superpowers/reports/2026-12-06-gitlab-landing-current-state.md`. Each brief names the sections its implementer reads.
- Model: the PR 5 plan, `docs/superpowers/plans/2026-12-05-remote-change-journal-pr5-direct-merge.md`, and `crates/gg-core/src/direct_merge.rs`.

## Global Constraints

- **Branch:** `nacho/gitlab-landing-journal`, stacked on PR 5 (`nacho/direct-merge-journal`, #622) at 0a3d1a6. Rebase onto `main` once #622 merges.
- **Strict refactor in ordinary use.**
  - An uninterrupted run, including one where GitLab answers with an error, shows no user-visible change.
  - The differential suites show no new differences, and `expected-differences.toml` gains no entry.
  - Anything that would change ordinary use is out of scope: stop and report it.
- **Messages:** every line land, clean and reconcile print, every JSONL event (`queued`, `already_queued`, `squash_checkpoint`, `pipeline_checkpoint`) and every error stays byte-identical. That includes all of these (map §1c, §2c):
  - the `combine` texts and the requeue texts;
  - "GitLab shows it was not applied, so it is safe to retry";
  - "squash update for MR !N is unresolved: …; gg will not resubmit it" and "pipeline creation for MR !N is unresolved: …; gg will not resubmit it";
  - "GitLab returned an unverified squash update for MR !N";
  - "Operation X has conflicting GitLab {pipeline|squash} identity or effects";
  - the arm-rollback "no request was sent … it is safe to retry".

  The per-entry `action: "error"` versus `return Err` split stays as today.
- **Reconcile output:** `gg reconcile`, `--dry-run` and `--dry-run --json` must not change for any state a v0.10.11, v0.10.13 or current-main config can hold:
  - kinds `gitlab_landing` / `gitlab_train_queue`; `key` = operation id; `review` = MR number;
  - the summaries `auto-merge queue of !N`, `pipeline creation of !N`, `squash update of !N`, `merge-train queue of !N`, `pipeline hand-off of !N (pipeline P|unknown)`;
  - the two consequences, `retry_note = None`, `discardable`, the no-provider verdicts;
  - a completed squash hand-off is never listed; a completed pipeline hand-off is listed only when moot or invalid.
- **Records:** the operation-record args stay byte-identical (`gitlab:<action>`, `gitlab:stack=`, … , map §2b): the integration fake greps them. `validate_pipeline_operation`, `validate_squash_operation` and the exact-identity checks stay.
- **Schema:** the rule is unchanged. Saving writes 3 while `pending_remote_changes` is non-empty, else 2. Neither old field is serialized again.
- **Write order (spec §2):** barrier, then the entry saved `Attempted`, then the request, for every kind. Squash and pipeline save their marker before the barrier today; they now follow the spec order (R6).
- **No extra forge reads** on uninterrupted runs. The read and order logs pinned by integration land.rs 2748, 3727, 3768 and 4360 must pass unedited.
- **Test hooks stay:** `GG_TEST_{QUEUE,REQUEUE,AUTO_MERGE}_OPERATION_{READY,RELEASE}` fire at the same point: after the segment exists, before both durable checkpoints.
- **Clearing rule, stated once** (goes in `gitlab_landing.rs`'s module doc):
  - **Queue, requeue, auto-merge entries:** attempt-only (`owed = false`). The executor removes them on success, on a rejection and when `observe` says absent. The resolver removes them on Completed or NotApplied. `--discard-pending` removes them when Undetermined.
  - **Squash and pipeline entries:** attempt-only.
    - The executor removes one when it was not sent: `confirm` said not needed or failed, or a pipeline rejection.
    - On success, `on_applied` keeps it with `target.handoff = "completed"`.
    - A completed squash entry is removed once land emits `squash_checkpoint`, as today.
    - A completed pipeline entry is removed where today's Completed slot is cleared (map §2a): terminal MR, moot identity, queue done.
    - The resolver turns an attempted entry into a completed one or removes it.
    - `--discard-pending` removes it when Undetermined.
  - **All four:** `Config::remove_stack` drops the stack's entries.
- **Repo rules:**
  - `cargo fmt --all`;
  - `cargo clippy --all-targets --all-features -- -D warnings`;
  - `cargo clippy -p gg-cli --test crash -- -D warnings`;
  - tests for everything.
  - No new persisted struct field. The entry payload holds today's slot fields, plus `handoff` and `pipeline_id` for a completed hand-off, which today's `state` and `pipeline_id` already carry.
- **Gates:** differential runs use `GG_BASELINE_BIN=<scratchpad>/gg-baseline-0a3d1a6`, the pre-change build. A run passes when no flow shows a new difference. The out-of-date expected-difference notices also occur before this branch (PR 5's ledger has the list).
- **Commits and pushes:** conventional commits; never bare `git stash`; never `git push`.

## Rulings made while planning

Each is listed with what it costs if wrong.

- **R1 Ids and payload.**
  - The id is `land:gitlab:<action>:<stack>:<operation_id>`. The reconcile key is `source_operation_id`, `review = Some(mr)`, `owed = false`.
  - `target = {"action","mr_number","target_project_id"?,"source_project_id"?,"source_branch"?,"target_branch"?,"handoff"?,"pipeline_id"?}`, `expected = {"source_oid"?}`. Optional fields are omitted when absent, as v0.10.11 markers lack some.
  - A stack holds at most one `GitLabLanding` and one `GitLabTrainQueue` entry, as it holds one slot of each today. The code relies on it (map §10.1), and a test asserts it.
  - Cost: none visible.
- **R2 Two kinds, one module.** `GitLabQueueKind { QueueMergeTrain, RequeueMergeTrain, QueueAutoMerge }` and `GitLabHandoffKind { Squash, Pipeline }`.
- **R3 Where `observe` reads** (PR 4's `Mode`):
  - The queue kinds read the forge in the run, as `resolve_after_unknown` does today.
  - The hand-off kinds in `Mode::Execute` return `Unknown` without a read. The caller then returns today's "… is unresolved: …; gg will not resubmit it" error, and the segment stays Pending (R5).
  - In `Mode::Resolve`, both kinds read as today's resolvers do (map §2c).
  - Cost: none; this matches today in each case.
- **R4 Squash failures stay "unknown"** (map §9 B2). `GitLabHandoffKind::Squash::apply` reports every error as a non-rejection, as `disable_mr_squash` does today. B2 is its own `fix:`, outside this refactor.
  - Cost: none; the bug stays as it is.
- **R5 Segment policy per kind**, in the caller's checkpoint closure:

  | kind | not applied | unknown |
  |---|---|---|
  | queue, requeue, auto-merge | finalize the segment touched, as today (integration land.rs:5853) | finalize touched, as today |
  | squash, pipeline: not sent | clear the barrier and finalize as a proven no-op, as today | – |
  | squash, pipeline: sent | – | leave the segment **Pending** and touched, as today (pinned in ordinary use by 4686 and 6455) |

- **R6 Write order for squash and pipeline.** Barrier first, then the entry. Today the marker comes first.
  - This is crash-window only: a crash between the two used to leave an unattempted marker, and now leaves a barrier with no entry, which recovers as PR 2–5's kinds do.
  - It is stated in the CHANGELOG `refactor` line.
- **R7 `confirm` carries the squash and pipeline revalidation.**
  - That is policy, MR re-read, identity, "still needed" and approval, which run after the barrier and marker today.
  - "Already off" or "pipeline exists" → `AlreadyDone`; an error → returned after the unsent settle, as today.
  - The queue kinds keep their revalidation in the caller, before `execute`, so the pinned read order holds.
- **R8 Effects.**
  - The queue kinds and pipeline have no `RemoteEffect` today: `recorded_effect() -> None`.
  - Squash's `recorded_effect()` is also None. The caller still records `PrSquashUpdated{number, squash:false}` at finalize, after `on_applied` has saved the entry as completed: Completed save, then finalize with the effect, then emit, then clear, exactly as today.
    - This is forced: `validate_squash_operation` rejects an attempted entry whose record already holds the effect (land.rs:3690-3707). The executor's order (effect, then the `on_applied` save) would create that state if the second save failed.
  - `AutoMergeResult`, the pipeline id and the updated MR go through `RefCell` stashes on the kind. An unverified squash response is an unknown outcome, not Ok.
- **R9 The requeue keeps its own lock, load, pre-resolve and texts.** No crash flow reaches it: it needs a push during `--wait`. Its integration tests (3768, 3806, 4124, 4260) are the coverage.
  - Cost: one point covered by integration tests only.
- **R10 Tests that read the old fields.**
  - Integration and differential tests switch to helpers in `crates/gg-cli/tests/common/pending_markers.rs`: `gitlab_landing_attempt(config, stack)` and `gitlab_merge_train_queue_attempt(config, stack)`. They rebuild today's on-disk shape from the journal, or `null`.
  - Tests that seed the old fields keep seeding them, which tests the load translation.
  - The three `StackConfig` literals (land.rs:7806, 7839, 7885) drop the fields.
  - Any other expectation edit means ordinary use changed: stop and report it.
- **R11 The fake grows first, in its own task (Task 1), with the crash flows, on the pre-change code.** This shows which squash, pipeline and auto-merge points converge today before the kinds are designed, and every later task's crash gate covers them. The fake `glab` gets:
  - project ids in `mr_json`;
  - a `squash: true` knob;
  - a pipelines POST route, with `ci_must_pass` / null `head_pipeline` knobs;
  - an auto-merge PUT that leaves the MR queued (`merge_when_pipeline_succeeds: true`) while CI is pending.

  Existing differential flows must stay byte-identical. The new crash flows must pass on the pre-change code before the refactor lands (PR 5's method).
- **R12 No live validation.** GitLab has no playground (spec §7), so this PR is validated against the fakes only, and the PR body says so.
  - #622 showed what a fake hides: GitHub finished a request between land's reads, and the fake could not.
  - The fake here cannot show two things: `head_pipeline` lagging the pipeline POST, where a fast re-read sees no pipeline and a rerun creates a second one; and an MR merging or a train advancing between land's reads.
  - "Every point converges" means against the fake.
- **R13 Out of scope, for the owner** (map §9):
  - B1: `glab mr merge` turns auto-merge on by default, and land checks no CI before a direct merge without `--wait`. This is item 4 code, already R10 in PR 5.
  - B2: squash refusals are reported as uncertain.
  - B3: `get_mr_ci_status` matches substrings.

## Review Focus

1. **Every slot, action and state in a v0.10.11 or v0.10.13 config loads, lists and settles.** This covers an attempted queue, requeue, auto-merge, squash and pipeline; a completed pipeline hand-off with and without `pipeline_id`; a completed squash hand-off; and markers without `source_oid` or `source_branch`.
   - `gg reconcile --dry-run --json` is byte-identical to the pre-change binary's snapshot.
   - The next `gg land` completes as before.
   - Test in Task 2.
2. **A pipeline POST whose response is lost in ordinary use.**
   - Land stops with today's uncertain text, and the segment is Pending and touched.
   - The rerun sends no second POST.
   - Existing test 4686, unedited.
   - Task 4.
3. **A squash PUT refused by GitLab (403)** is still reported as uncertain, with no change (R4). Test in Task 4: `test_land_gitlab_squash_refusal_stays_uncertain`, which pins today's B2 behaviour so a later `fix:` must change it on purpose.
4. **A requeue inside `--wait`** keeps its pre-resolve, its lock and its texts. Existing tests 3768, 3806, 4124 and 4260, unedited. Task 3.
5. **Two stacks.**
   - A pending GitLab entry on stack A does not block landing B.
   - `gg clean` removing A drops only A's GitLab entries.
   - Operation pruning protects both kinds.
   - Test in Task 2.

---

### Task 1: The fake and the crash flows

**Files:**
- Modify:
  - `crates/gg-cli/tests/differential/fake/glab` (R11);
  - `crates/gg-cli/tests/crash/flows.rs` and `oracle.rs` (only if a flow needs per-flow env; `CrashFlow::env` already exists);
  - `docs/superpowers/reports/2026-12-03-crash-baseline.md`: a "Before PR 6" section (Task 6 turns it into "After PR 6").

**Interfaces:**
- **Produces:** flows on the GitLab fake, each a synced 2-entry stack:
  - `CRASH_GITLAB_LAND_NO_SQUASH`: trains off, MR squash on, `land --all --clean --no-squash`.
  - `CRASH_GITLAB_LAND_AUTO_MERGE`: `--auto-merge`, CI pending, then CI passes before the next run.
  - `CRASH_GITLAB_LAND_TRAIN_PIPELINE`: trains on, `--wait`, `ci_must_pass` with no head pipeline.
  - Next command: the same land. `next_runs` is chosen per flow, with the reason in a comment.
  - A reach test `gitlab_flows_reach_their_points` asserts `mr_squash`, `auto_merge`, `mr_pipeline` and `train_add` (the existing train flow) appear in the traces. Fix the stale "ignored" comment at flows.rs:274-275.

- [ ] **Step 1: Grow the fake.** Every existing differential flow stays byte-identical.
- [ ] **Step 2: Add the flows and run the crash target on the pre-change code (this branch at 0a3d1a6 plus this task only).**
  - Command: `GG_REQUIRE_CRASH=1 cargo test -p gg-cli --test crash`. The reach test and `every_flow_passes_the_bypass_check` must pass.
  - Record every point and phase that does not converge today, with its root cause, in the task report and the baseline report. Do not fix any of them here.
  - A non-converging point is listed in `known-failures.toml` for this task only. Tasks 3–5 must fix it in the kind's code and remove the entry (spec §6). The file is empty again before Task 6.
- [ ] **Step 3: Update the baseline report.** Add a "Before PR 6" section with the new flows' points and results.
- [ ] **Step 4: Gate.** Every existing differential flow is byte-identical against the baseline.
- [ ] **Step 5: Commit.** Message: `test(crash): crash land at GitLab squash, pipeline and auto-merge requests`.

### Task 2: Storage swap: both slots live in the journal

All callers keep their control flow; only the storage changes. Every existing test must pass, edited only as R10 allows.

**Files:**
- Create: `crates/gg-core/src/gitlab_landing.rs` (ids, payload conversions, load translation; the kinds arrive in Tasks 2–3).
- Modify:
  - `crates/gg-core/src/lib.rs`;
  - `crates/gg-core/src/config.rs`: both fields become deserialize-only; the four accessors are replaced; translation goes next to `translate_legacy_direct_merge`; `remove_stack`;
  - `crates/gg-core/src/recovery.rs`: `stack_markers`, `landing_attempt_pending`, the `list_markers` journal-stack filter, `completed_pipeline_handoffs`, `discard`, and the slot resolvers' reads and writes;
  - `crates/gg-core/src/commands/land.rs`: every read and write of the two slots (map §2a);
  - `crates/gg-core/src/operations.rs:808-821`: pruning roots by kind.
- Test:
  - `crates/gg-cli/tests/common/pending_markers.rs` and the R10 reads;
  - `crates/gg-cli/tests/differential/flows_compat.rs`;
  - new fixtures `crates/gg-cli/tests/differential/fixtures/v0.10.13/gitlab-landing-attempts/` and `…/gitlab-handoffs/`;
  - unit tests in the touched modules.

**Interfaces:**
- **Produces:**
  - `pub fn gitlab_id(action: &str, stack: &str, operation_id: &str) -> String`.
  - Conversions `GitLabLandingAttempt` ⇄ `RemoteChange` per R1. `TryFrom` returns the malformed-entry error, and a malformed entry is listed as undetermined and can be discarded (PR 5's `unreadable direct merge` pattern).
  - `pub(crate) fn translate_legacy_gitlab_landing(config: &mut Config)`, called on load; a journal entry wins.
  - `Config::gitlab_landing_attempt(&self, stack) -> Option<GitLabLandingAttempt>` and `Config::gitlab_merge_train_queue_attempt(&self, stack) -> Option<GitLabLandingAttempt>`, both owned.
  - `set_gitlab_landing_entry(&mut self, stack, &attempt)`, `set_gitlab_train_queue_entry(&mut self, stack, &attempt)` and `remove_gitlab_landing_entry(&mut self, stack) -> bool` / `remove_gitlab_train_queue_entry(&mut self, stack) -> bool`. All four are in memory; callers keep today's transactional saves.

- [ ] **Step 1: Capture the parity snapshots before any change.**
  - Build two v0.10.13-shaped fixtures with matching operation records:
    - `gitlab-landing-attempts`: stack `a` with an attempted `queue_auto_merge`; stack `b` with an attempted `queue_merge_train` and an attempted `squash_disable`; stack `c` with an attempted `pipeline_start`.
    - `gitlab-handoffs`: a completed `pipeline_start` with `pipeline_id`, one without, one that is moot (MR merged), and a completed `squash_disable`.
  - Run the pre-change binary's `gg reconcile --dry-run --json` with the fake provider and with no provider. Save the snapshots, following PR 5's `compat_v0_10_13_direct_merge_reconcile_parity`.
- [ ] **Step 2: Write the failing tests.**
  - `compat_v0_10_13_gitlab_landing_reconcile_parity` and `compat_v0_10_13_gitlab_handoffs_reconcile_parity`.
  - `compat_v0_10_13_gitlab_landing_settles`: `gg land` then `gg clean --all` ends with an empty journal and schema 2.
  - Unit `translate_legacy_gitlab_landing_keeps_every_field_and_state`.
  - Unit `journal_gitlab_entry_wins_over_legacy_slot`.
  - Unit `gitlab_slots_saved_only_in_journal`.
  - Unit `one_gitlab_entry_of_each_kind_per_stack`.
  - Unit `remove_stack_drops_only_its_gitlab_entries`.
  - Unit `pruning_protects_gitlab_operations`.
  - Unit `malformed_gitlab_entry_is_listed_and_discardable`.
- [ ] **Step 3: Run them.** Expected: FAIL.
- [ ] **Step 4: Implement the swap.** Keep `combine`, the arms and the slot resolvers working; they read and write entries now.
- [ ] **Step 5: Run the gates.** All must PASS:
  - `cargo test -p gg-core`;
  - integration tests;
  - differential, with the baseline;
  - `GG_REQUIRE_CRASH=1 cargo test -p gg-cli --test crash`.

  Existing tests are edited only as R10 allows.
- [ ] **Step 6: Commit.** Message: `refactor(land): keep GitLab landing attempts in the journal`.

### Task 3: Queue, requeue and auto-merge through the executor

**Files:**
- Modify:
  - `crates/gg-core/src/gitlab_landing.rs`;
  - `crates/gg-core/src/commands/land.rs`:
    - the train arm (5232-5345) and the auto-merge arm (5541-5665);
    - `requeue_merge_train_with_operation` (2937-3073);
    - delete `arm_gitlab_queue_attempt`, `QueueAttemptSlot`, `queue_attempt*`, `combine`, `marker_clear_failed`, `resolve_after_unknown`, and the requeue's hand-rolled combine;
    - keep `pause_after_queue_operation_creation`, called from the Barrier checkpoint.

**Interfaces:**
- **Consumes:** Task 2's ids and accessors.
- **Produces:** `pub struct GitLabQueueKind`, built from `&Provider`, the attempt, the action and `squash`.
  - `precheck`: Proceed. The revalidation stays in the caller.
  - `apply`: `add_to_merge_train` or `auto_merge_pr_when_pipeline_succeeds`, with the head binding. It stashes `AutoMergeResult` and the real error (PR 4's `stand_in`, `take_failure()`).
  - `observe`: today's `gitlab_queued` mapping (map §2c), with the same Undetermined texts. Its reason is available through `take_unknown_reason()`.
  - `recorded_effect`: None. `on_applied`: default (remove).
  - The caller's checkpoints follow R5.
  - The marker-save rollback text and the `DurabilityCheckpoint` texts are today's, through `LandingMutation`'s remaining helpers.
  - **Outcome mapping:**
    - applied → `Queued` / `AlreadyQueued` from the stash;
    - absent → "… GitLab shows it was not applied, so it is safe to retry";
    - rejection → the real error;
    - unknown → today's uncertain text.
    - The requeue uses its own texts.

- [ ] **Step 1: Write the failing tests.**
  - Unit `queue_observe_maps_every_forge_state`.
  - Unit `auto_merge_observe_never_reads_the_train`.
  - Integration `test_land_gitlab_queue_entry_is_removed_on_success_and_rejection`.
- [ ] **Step 2: Run them.** Expected: FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run the gates.**
  - Same as Task 2 Step 5.
  - The tests at 3768, 3806, 3978, 4124, 4260, 4624, 5853/5886/5896, 5908, 5971, 6063, 6303, 6385, 6409 and 10220 pass unedited.
  - If the executor's extra save after `on_applied` shifts a save-injection test, it is fixed in the test's index and named.
- [ ] **Step 5: Commit.** Message: `refactor(land): queue GitLab merges through the executor`.

### Task 4: Squash and pipeline through the executor

**Files:**
- Modify:
  - `crates/gg-core/src/gitlab_landing.rs`;
  - `crates/gg-core/src/commands/land.rs`: `execute_squash_segment` (3819-3951), `execute_pipeline_segment` (3971-4125), `recover_pipeline_attempt`, `recover_squash_attempt`, `finish_{squash,pipeline}_operation`, `recover_pipeline_after_lock`, `drop_moot_pipeline_handoff`, `clear_pipeline_handoff_after_terminal`. Delete `pending_marker_error`.

**Interfaces:**
- **Consumes:** Task 2's accessors and the `Mode` pattern (PR 4, `review_creation.rs`).
- **Produces:** `pub struct GitLabHandoffKind`, built from the action, the identity, `Mode`, and the project-policy inputs `confirm` needs.
  - `confirm`: R7. `apply`: `disable_mr_squash` (R4) or `start_mr_pipeline`, stashing the MR or the pipeline id.
  - The squash response is verified in `apply`. An unverified one returns a non-rejection error, and the caller shows "GitLab returned an unverified squash update for MR !N".
  - `observe`: `Execute` → `Unknown`, with no read. `Resolve` → today's `resolve_gitlab_handoff` / `handoff_pipeline` mapping and texts.
  - `on_applied`: sets `target.handoff = "completed"` (and `pipeline_id`), and keeps the entry (R1, clearing rule).
  - `recorded_effect`: squash → `PrSquashUpdated`; pipeline → None.
  - The caller keeps the JSONL checkpoints and today's finalize-then-emit-then-clear chain for squash.

- [ ] **Step 1: Write the failing tests.**
  - Unit `handoff_execute_mode_reads_nothing`, with a provider double that panics on reads.
  - Unit `handoff_on_applied_keeps_a_completed_entry`.
  - Integration `test_land_gitlab_squash_refusal_stays_uncertain` (Review Focus 3).
- [ ] **Step 2: Run them.** Expected: FAIL. The B2 test passes before the change; it must still pass after.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run the gates.**
  - Same as Task 3 Step 4.
  - The tests at 4502, 4526, 4563, 4686, 4763, 4787, 4812, 4838, 4876, 4938-5103, 5400-5820, 6322 and 6455 pass unedited.
- [ ] **Step 5: Commit.** Message: `refactor(land): run GitLab squash and pipeline requests through the executor`.

### Task 5: The resolver

**Files:**
- Modify: `crates/gg-core/src/recovery.rs`: replace `resolve_gitlab_queue`, `gitlab_queued`, `resolve_gitlab_handoff`, `handoff_pipeline` and `settle_completed_pipeline_handoff` with entry resolvers; fix the stale doc at recovery.rs:58.

**Interfaces:**
- **Produces:**
  - `resolve_gitlab_queue_entry(repo, config, &Provider, stack, key) -> Result<Resolution>` and `resolve_gitlab_handoff_entry(...)`. Each does the `recorded_unattempted` pre-step, then `resolve_journal_entry` with the kind's `Mode::Resolve` observe and `settle_operation`, in the PR 5 shape.
  - The completed-pipeline settle keeps its listing and moot rules.
  - Removal is by journal id.

- [ ] **Step 1: Port the tests.**
  - recovery.rs 2320-2531 and 4726 keep their assertions, reseeded through the journal, with `posts()` still empty.
  - The mapping exists once: in the kinds' `observe`, not in recovery.rs.
- [ ] **Step 2: Run them.** Expected: they do not compile, or FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run the gates.** Same as Task 4 Step 4.
- [ ] **Step 5: Commit.** Message: `refactor(recovery): settle GitLab landing requests through the shared resolver`.

### Task 6: Docs, changelog, skill

**Files:**
- Modify:
  - `docs/src/configuration.md`: name the two kinds in the journal section.
  - `docs/src/commands/land.md`: change only lines that name the old fields.
  - `skills/gg/references/recovery.md:110-116`: it names the raw config fields.
  - `CHANGELOG.md`: one `refactor` line naming R6's crash-only order change. Add a `fix:` line for each point Task 1 listed that now converges, stating the outcome after a crash. Update the baseline report's section to "After PR 6".

- [ ] **Step 1: Update the docs.**
- [ ] **Step 2: Update the changelog.**
- [ ] **Step 3: Run the gates.**
  - `cargo test -p gg-cli --test skill_contract --test docs_preview_contract`: PASS.
  - `mdbook build docs`: OK.
- [ ] **Step 4: Commit.** Message: `docs(land): describe where GitLab landing attempts are journaled`.
