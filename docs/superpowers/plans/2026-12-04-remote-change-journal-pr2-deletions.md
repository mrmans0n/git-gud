# Remote branch deletions on the journal (Phase B part 2, PR 2) Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Move remote branch deletions from `pending_remote_branch_deletions` onto the journal and executor, and make `gg land --clean` finish cleanup when part of the stack landed in an earlier run.

**Architecture:**
- Deletions become `RemoteChange` entries of kind `RemoteDeletion` in `Config::pending_remote_changes`. The old field is read once, on load, and never written.
- The existing deletion executor (`execute_remote_deletion_intent`) is rebuilt on `executor::execute` with a `DeletionKind`. Its resolver becomes one generic `resolve_journal_entry` plus `DeletionKind::observe`.
- Land decides cleanup with one function that also counts entries an earlier `gg land` merged. It runs the same cleanup from the empty-stack path.

**Tech Stack:** Rust, serde, git2; the differential `World` and the crash target in `crates/gg-cli/tests/`.

**Spec:** `docs/superpowers/specs/2026-12-03-remote-change-journal-design.md`. Evidence: `docs/superpowers/reports/2026-12-03-crash-baseline.md` (failures 2 and 3, "Where `git_delete` fails").

## Global Constraints

- **Branch:** `nacho/remote-change-deletions`, from `origin/main` at 42f8fa0.
- **Strict refactor except the approved fix.** The owner approved one ordinary-use behaviour change (2026-12-04): `land --clean` cleans up when the remaining stack entries were landed by an earlier `gg land`, and when the stack is empty but its land deletions are still queued. Anything else that changes ordinary use is out of scope; stop and report it.
- **Differences:** every new differential difference is an `intended` entry in `crates/gg-cli/tests/differential/expected-differences.toml`, with a reason.
- **Reconcile output:** `gg reconcile` and `gg reconcile --dry-run --json` output must not change: `kind` = `remote_deletion`, key = branch name, the same wording and resolutions.
- **Phase A safety:**
  - No deletion of a branch an open review targets. The check runs both before and after the attempt is persisted, as today.
  - The delete stays leased at `expected_oid`.
  - A genuinely unknown outcome fails closed with `RemoteMutationUncertain`, naming `gg reconcile`.
- **Schema:**
  - `CONFIG_SCHEMA_VERSION = 3`.
  - Saving writes 3 when `pending_remote_changes` is non-empty and 2 otherwise (unchanged).
  - `pending_remote_branch_deletions` is never serialized again.
- **Write order (spec §2):** operation-record barrier first, then the journal entry saved as `Attempted`, then the apply.
- **No extra forge reads on uninterrupted runs.** `observe` runs only after an apply error that is not a rejection, or in the resolver.
- **Clearing rule, stated once:** a deletion entry is cleared by:
  - the executor, on success or when the branch is already absent;
  - the resolver, on `Completed`;
  - `gg reconcile --discard-pending`.

  A rejection or `Absent` returns it to `Planned` (`owed = true`).
- **Repo rules:** `cargo fmt --all`; `cargo clippy --all-targets --all-features -- -D warnings`; the crash target's clippy `cargo clippy -p gg-cli --test crash -- -D warnings`; tests for everything.
- **Commits and pushes:** conventional commits, never bare `git stash`, never `git push` (the controller ships through Alas).

## Review Focus

1. **A v0.10.13 config with a `deleting` entry loads and settles.** It is translated to an `Attempted` entry, and the next `gg clean` resolves it exactly as before. Test in Task 2.
2. **A review that starts targeting the branch between precheck and apply defers the delete.** Nothing is deleted, the entry is back to `Planned`, and the barrier is cleared. Test in Task 3.
3. **An unmapped bottom entry with no land intent is not "landed".** `land --clean` must not clean a stack whose unmapped entry gg never merged. Test in Task 4.
4. **Saving with a pending deletion writes schema 3, and saving with an empty journal writes 2.** v0.10.13 refuses to write the first and keeps working with the second. Test in Task 2.
5. **`gg reconcile --dry-run --json` over deletions in every state is identical before and after the migration.** Test in Task 2.

---

### Task 1: Executor additions

**Files:**
- Modify: `crates/gg-core/src/executor.rs`
- Modify: `crates/gg-core/src/recovery.rs` (new `resolve_journal_entry`)

**Interfaces:**
- **Produces:**
  - `RemoteChangeKind::confirm(&self, config: &Config) -> Result<Precheck>`. A default method returning `Ok(Precheck::Proceed)`. It runs after the entry is saved as `Attempted` and before `apply`.
  - `pub(crate) fn resolve_journal_entry(config: &mut Config, id: &str, kind: &impl RemoteChangeKind, on_not_applied: impl FnOnce(&RemoteChange) -> Result<()>) -> Resolution` in `recovery.rs`.
- **Consumes:** PR 1's `execute`, `Precheck`, `Observation`, `ExecCheckpoint`, `ExecOutcome`.

- [ ] **Step 1: Write failing tests in `executor.rs`**
  - `confirm_defer_returns_owed_entry_to_planned`: confirm returns `Defer("r")`. Expect `ExecOutcome::Deferred("r")`, the entry present with `state == Planned`, checkpoints `[Barrier, NotApplied]`, `apply` never called, and no `settled()` trace line. Use the existing trace-capture helper in the module tests, or assert through a `GG_TEST_TRACE_CHANGES` temp file.
  - `confirm_block_removes_attempt_only_entry`: `owed = false`. Expect `Blocked`, the entry removed, checkpoints `[Barrier, NotApplied]`.
  - `upsert_keeps_entry_position`: a journal `[a, b, c]`, then executing `b` until it is saved `Attempted`. Check from the save callback that the order is still `[a, b, c]`.
  - `rejection_with_failed_settle_save_reports_both`: apply returns `ProviderRejected("no")` and the settle save fails with `Other("disk")`. Expect `Err(DurabilityCheckpoint(msg))` where msg contains both "no" and "disk".
- [ ] **Step 2: Write failing tests for `resolve_journal_entry` in `recovery.rs` tests**
  - **Applied:** the entry is removed and the result is `Completed`.
  - **Absent, owed:** the state becomes `Planned`. The result is `NotApplied`. `on_not_applied` is called only if the entry was `Attempted`.
  - **Absent, not owed:** the entry is removed and the result is `NotApplied`.
  - **Unknown("x"):** the entry is unchanged and the result is `Undetermined("x")`.
  - **`on_not_applied` returns `Err(e)`:** the entry is unchanged and the result is `Undetermined` with a message containing e.
- [ ] **Step 3: Run the tests and confirm they fail**
  - Run: `cargo test -p gg-core executor:: recovery::tests::resolve_journal_entry`. Expected: FAIL, because the items are not defined yet.
- [ ] **Step 4: Implement**
  - `confirm`:
    - `Proceed` continues to `apply`.
    - `Defer` and `Block` settle as not applied: owed → `Planned`, otherwise removed. Then save, then `checkpoint(NotApplied)`, then return `Deferred` or `Blocked`. **Do not call `change_point::settled()`**: no apply ran.
    - `AlreadyDone` is handled like `precheck`'s `AlreadyDone`, plus `checkpoint(NotApplied)`.
  - `upsert_entry` replaces the entry in place when its id exists, and pushes it otherwise.
  - **Rejection path:** if `settle_not_applied` fails, return `DurabilityCheckpoint("<rejection>; additionally failed to record it: <save error>")`.
  - `resolve_journal_entry` always calls `observe`. The kind decides what `Planned` means; see `DeletionKind` in Task 3.
- [ ] **Step 5: Run the tests and confirm they pass**
  - Run the same command. Expected: PASS. Then run all of `cargo test -p gg-core`.
- [ ] **Step 6: Commit** `refactor(core): executor confirm step and a generic journal resolver`

### Task 2: Deletions stored in the journal

**Files:**
- Modify:
  - `crates/gg-core/src/config.rs`: field, load translation, accessors, `CONFIG_SCHEMA_VERSION`, the `ConfigWire` destructure, tests.
  - `crates/gg-core/src/journal.rs`: conversions.
- Modify every reader and writer of `pending_remote_branch_deletions`. Today these are in `commands/{clean,land,reconcile,sync}.rs`, `operations.rs` and `recovery.rs`; get the full list with `grep -rn pending_remote_branch_deletions crates/`.
- Modify: `docs/src/configuration.md` (Schema versions section, around line 110).
- Test: `config.rs` unit tests, the compat flows in `crates/gg-cli/tests/differential/flows_compat.rs`, and a new fixture case.

**Interfaces:**
- **Produces:**
  - `impl From<&PendingRemoteBranchDeletion> for RemoteChange`.
  - `impl TryFrom<&RemoteChange> for PendingRemoteBranchDeletion` (error when `kind != RemoteDeletion`).
- **Produces, on `Config`:**
  - `pub fn remote_deletions(&self) -> Vec<PendingRemoteBranchDeletion>`, in journal order.
  - `pub fn remote_deletion(&self, remote: &str, branch: &str) -> Option<PendingRemoteBranchDeletion>`.
  - `pub fn remove_remote_deletion(&mut self, remote: &str, branch: &str) -> bool`.
  - `pub fn retain_remote_deletions(&mut self, keep: impl FnMut(&PendingRemoteBranchDeletion) -> bool)`.
  - `pub fn set_remote_deletion_state(&mut self, remote: &str, branch: &str, state: RemoteBranchDeletionState)`.
  - `queue_remote_branch_deletions` and `queue_land_branch_deletion`, with the same contracts as today, now over the journal.
- **Mapping (exact):**

  | `PendingRemoteBranchDeletion` | `RemoteChange` |
  |---|---|
  | `branch` | `id` (the reconcile key) |
  | — | `kind = RemoteDeletion` |
  | — | `stack = ""` |
  | `landed_review` | `review` |
  | `remote`, `branch`, `gitlab_land_authorization` | `target = {"remote", "branch", "gitlab_land_authorization"}`; the last only when `Some` |
  | `expected_oid` | `expected = {"oid": expected_oid}` |
  | `state`: `Pending` / `Deleting` | `state`: `Planned` / `Attempted` |
  | `source_operation_id` | `source_operation_id` |
  | — | `owed = true` |

  Lookups match on kind, `target.remote` and `id`.

- [ ] **Step 1: Write failing tests in `config.rs`**
  - `legacy_deletions_load_into_the_journal`: the old field holds one `pending` drop intent and one `deleting` land intent with `gitlab_land_authorization`. After load, `remote_deletions()` equals the originals, in order, and the journal holds two entries in the mapped form.
  - `legacy_field_is_never_written`: load that config, save it, and the file has no `pending_remote_branch_deletions` key.
  - `journal_entry_wins_over_legacy_duplicate`: the same branch is in both the legacy field and the journal. The journal's entry is kept and the legacy one is dropped.
  - `schema_is_three_with_a_pending_deletion_and_two_without`: Review Focus 4.
  - `round_trip_with_journal_entries`: restores the round-trip test dropped under PR 1's R18. Saving and loading a config with a deletion entry gives an equal config, and the loaded `schema_version` is 3.
  - `global_config_has_no_deletions`: `load_global` still clears the journal.
- [ ] **Step 2: Add the compat fixture and reconcile check (Review Focus 1 and 5)**
  - **Do this before any Task 2 code change.** Generate the fixture with the pre-migration build. That build is this branch's base, origin/main 42f8fa0, whose on-disk format equals v0.10.13's.
  - Create `fixtures/v0.10.13/config-with-deletions/` the same way `generate_fixtures` in `flows_compat.rs` builds the other cases. It needs three entries:
    - a `pending` drop intent;
    - a `deleting` land intent whose branch is still at `expected_oid`, made with `GG_TEST_CRASH_AT=<that git_delete>:before_apply`;
    - a `pending` land intent whose branch is gone.
  - Add a compat flow `compat_v0_10_13_deletions_settle`:
    - install the fixture;
    - `gg reconcile --dry-run --json` must equal the checked-in expected JSON. Capture it with the same pre-migration build on the same fixture, and store it next to the fixture as `reconcile-dry-run.json`;
    - `gg clean --all` then exits 0 and leaves no deletion entries and none of the three branches on the remote.
- [ ] **Step 3: Run the tests and confirm they fail**
  - Run: `cargo test -p gg-core config::` and `cargo test -p gg-cli --test differential compat_v0_10_13`. Expected: FAIL.
- [ ] **Step 4: Implement**
  - Add `CONFIG_SCHEMA_VERSION = 3` and update its doc comment. In the same commit, update the doc comments on `JOURNAL_SCHEMA_VERSION` and `JOURNAL_FREE_CONFIG_SCHEMA_VERSION`.
  - The old field becomes deserialize-only and is translated at every load path. One post-deserialize step covers `load`, `load_with_global` and any `from_str` path.
  - Remove the field from `ConfigWire`.
  - Switch every reader and writer to the accessors. Behaviour must not change: the existing deletion tests in `crates/gg-cli/tests/integration_tests/clean.rs`, `sync.rs` and `land.rs` stay green untouched.
- [ ] **Step 5: Update `docs/src/configuration.md`**
  - The schema is "`2`, or `3` while a remote change is pending (for example a queued branch deletion)".
  - Add one sentence: gg v0.10.13 and older refuse to rewrite a version-3 config, and say what clears it: let `gg clean` finish, or run `gg reconcile`.
- [ ] **Step 6: Run the tests and confirm they pass**
  - Run: `cargo test -p gg-core`, `cargo test -p gg-cli --test integration_tests`, and the differential suite with `GG_BASELINE_BIN=target/baseline/bin/gg GG_REQUIRE_BASELINE=1 cargo test -p gg-cli --test differential`. Expected: all pass, with no new differences.
- [ ] **Step 7: Commit** `refactor(core): store remote branch deletions in the remote change journal`

### Task 3: Deletions run through the executor

**Files:**
- Modify:
  - `crates/gg-core/src/commands/sync.rs`: `execute_remote_deletion_intent`, `set_remote_deletion_state`.
  - `crates/gg-core/src/recovery.rs`: `resolve_remote_deletions`, `resolve_remote_deletion`.
- Create: `crates/gg-core/src/remote_deletion.rs` for `DeletionKind`, and register it in `lib.rs`.
- Test: unit tests in `remote_deletion.rs`, plus `crates/gg-cli/tests/integration_tests/clean.rs` (unix, `debug_assertions`).

**Interfaces:**
- **Consumes:** Task 1's `confirm` and `resolve_journal_entry`; Task 2's accessors and `RemoteChange` mapping.
- **Produces:** `pub(crate) struct DeletionKind<'a> { repo, provider: Option<&'a Provider>, intent: PendingRemoteBranchDeletion, moved: Cell<Option<(Oid, Oid)>> }`, implementing `RemoteChangeKind`:
  - `precheck`: today's checks, in today's order:
    - live OID absent → `AlreadyDone`;
    - live OID ≠ expected → record `moved`, return `Block(<today's moved text>)`;
    - `intent_deletion_deferral` → `Defer(msg)`;
    - otherwise `Proceed`.
  - `confirm`: `intent_deletion_deferral` again (today's post-checkpoint re-authorisation) → `Defer(msg)` or `Proceed`.
  - `apply`: `git::delete_remote_branch_at_oid`.
  - `observe`:
    - live OID absent → `Applied`;
    - intent `Pending` → `Absent`;
    - live = expected → `Absent` (the delete is leased);
    - live is another OID → `Unknown(<today's "uncertain prior outcome" text>)`;
    - read error → `Unknown("<remote>/<branch> could not be read (<e>)")`.
  - `effect`: `RemoteEffect::BranchDeleted { remote, branch, prior_oid: Some(expected_oid) }`.
- **Checkpoint mapping:**

  | `ExecCheckpoint` | `RemoteDeletionCheckpoint` |
  |---|---|
  | `Barrier` | `BeforeAttempt { remote, branch, prior_oid }` |
  | `Effect(e)` | `Effect(e.clone())` |
  | `NotApplied` | `DeferredBeforeMutation` |
  | `Complete` | `Complete` |

- **`IntentOutcome` mapping:**

  | Situation | `IntentOutcome` |
  |---|---|
  | Entry is `Attempted` before execution (caller's resolve left it undetermined) | `Uncertain`, without calling the executor (unchanged) |
  | `Applied` | `Deleted` |
  | `AlreadyDone` | `AlreadyAbsent` |
  | `Deferred(m)` | `Deferred(m)` |
  | `Blocked` | `Moved { expected, live }`, from `moved` |
  | `NotApplied` | `Deferred("Kept remote branch '<b>': the deletion did not apply; it stays queued.")` |
  | `Err(RemoteMutationUncertain)` | propagated |

- [ ] **Step 1: Write failing tests**
  - `confirm_defers_when_a_review_starts_targeting_the_branch` (Review Focus 2): in `remote_deletion.rs` with a stub provider, or in `clean.rs` with the fake `gh` returning a targeting PR on its second `pr list --base`. The branch is still on the remote, the entry is `Planned`, and the operation record shows no remote effect.
  - `lost_delete_response_settles_in_the_same_run`: in `clean.rs`. Use `GG_TEST_CRASH_AT=<first git_delete>:lost_response`, `gg clean --all`. Expected: exit 0, the branch gone, no deletion entry left, and the record carries `BranchDeleted`. Today this ends in `RemoteMutationUncertain`.
  - `rejected_delete_returns_to_planned`: inject a `git push --delete` failure with a lease-rejection stderr that `provider_error` classifies as rejected. Expected: entry `Planned`, branch present, an ordinary error, and no `deleting` state.
  - `observe_planned_present_is_absent_regardless_of_oid`: a unit test that keeps today's `(Some(_), Pending) => NotApplied` resolver behaviour.
- [ ] **Step 2: Run the tests and confirm they fail**
  - Run: `cargo test -p gg-core remote_deletion` and `cargo test -p gg-cli --test integration_tests clean::`. Expected: the new tests FAIL.
- [ ] **Step 3: Implement**
  - Rebuild `execute_remote_deletion_intent` on `executor::execute` with `DeletionKind`. Its signature and `IntentOutcome` stay the same, so callers do not change. Error texts that callers or tests match stay word for word.
  - Rebuild `resolve_remote_deletion` on `resolve_journal_entry`. The `on_not_applied` closure carries today's `settle_operation` rule unchanged: only for non-land entries whose source record is not a Drop.
  - Delete `set_remote_deletion_state` in `sync.rs`, and any bespoke state writes it leaves unused.
- [ ] **Step 4: Run the tests and confirm they pass**
  - Run: `cargo test -p gg-core`, `cargo test -p gg-cli --test integration_tests`, and the differential suite as in Task 2. Expected: all pass, with no new differences.
- [ ] **Step 5: Commit** `refactor(core): run remote branch deletions through the executor`

### Task 4: Land finishes cleanup after an earlier land (approved ordinary-use fix)

**Files:**
- Modify: `crates/gg-core/src/commands/land.rs`:
  - the empty-stack return, around line 3787;
  - `has_unsynced_commits_before_merge`, around line 3933;
  - `all_landed` and the cleanup block, around lines 5290–5380.
- Test:
  - `crates/gg-cli/tests/differential/flows_regressions.rs`: new flows plus `FLOW_NAMES`;
  - `expected-differences.toml`.
- Docs:
  - `docs/src/commands/land.md` (around lines 165–183);
  - `skills/gg/references/landing-and-cleanup.md` (around lines 165–185);
  - `CHANGELOG.md` `[Unreleased]`.

**Interfaces:**
- **Consumes:** Task 2's `remote_deletion` and `remote_deletions`.
- **Produces:**
  - `fn landed_earlier(config: &Config, stack: &Stack, entry: &StackEntry) -> bool`. True when `entry.mr_number.is_none()` and the journal holds a **land** deletion (`review.is_some()`) for `git::format_entry_branch(&stack.username, &stack.name, gg_id)`. The deletion's state does not matter.
  - `fn land_cleanup_due(config: &Config, stack: &Stack, landed_this_run: &HashSet<String>) -> bool`. True when both hold:
    - every entry's gg_id is in `landed_this_run` or the entry is `landed_earlier`;
    - `landed_this_run` is non-empty, or at least one land deletion for this stack's entry branches is queued.

    An empty stack is therefore due exactly when a land deletion for it is queued.
  - `landed_this_run`: the gg_ids recorded with action `merged` or `already_merged` in this run.

- [ ] **Step 1: Write failing differential flows.** Each asserts its intermediate steps with `.ok()` and ends with `snapshot`.
  - `land_single_then_all_clean`: 2-stack, `land --json` (merges #101), then `land --all --clean --json`.

    Candidate end state: the remote has only `main`, no `stacks.feat`, no deletion entries.
  - `land_all_clean_rerun_after_rejected_merge`: inject a "Required status check" failure on `pr merge` for 102, once. Run `land --all --clean` (exit 1), then rerun it.

    Candidate end state: the same as above.
  - `land_clean_empty_stack_drains_queue`:
    - land the stack with `--clean` while a third-party PR (created with `forge_cli`) targets #102's entry branch, so that deletion is deferred and the stack is kept;
    - close that PR;
    - rerun `land --all --clean`.

    Candidate: the branch is deleted and the stack removed.
  - `land_gitlab_train_clean`: GitLab, `merge_trains_enabled`, 2-stack, `land --all --clean` three times. Candidate: clean end state.
  - `land_clean_keeps_never_landed_unmapped_entry` (Review Focus 3):
    - a 2-stack synced, then a new commit inserted at the bottom via `git rebase` with an exec that commits, so it is unmapped and unlanded;
    - merge both PRs on the forge;
    - `land --all --clean`.

    Expected: the stack is **not** cleaned (`cleaned: false`), the inserted commit still exists on `testuser/feat`, and the result is the same on both binaries (no difference entry).
- [ ] **Step 2: Run the flows and confirm they fail**
  - Run: `GG_BASELINE_BIN=target/baseline/bin/gg GG_REQUIRE_BASELINE=1 cargo test -p gg-cli --test differential land_`. Expected: the first four FAIL with unlisted differences, or match the baseline's unclean state; the fifth passes.
- [ ] **Step 3: Implement**
  - Compute cleanup as `land_cleanup_due(...) && land_error.is_none()`. Keep the existing `--clean`, `land_auto_clean` and prompt logic unchanged.
  - `has_unsynced_commits_before_merge` ignores `landed_earlier` entries.
  - In the empty-stack path, when auto-clean is on (`--clean` or `land_auto_clean`, never the prompt) and `land_cleanup_due` holds, run the same cleanup as after the loop. Extract that block into `fn run_land_cleanup(...)` rather than duplicating it.
  - Otherwise the empty-stack output is unchanged.
- [ ] **Step 4: Run the flows and record the differences**
  - Run the same command. For each of the four flows, add an `intended` entry whose reason names the owner's 2026-12-04 approval and the baseline report's failure 3. Use `fields` only if the difference is partial.
  - Then run the whole differential suite.
- [ ] **Step 5: Update the docs**
  - `land.md` and the skill reference: `--clean` also finishes cleanup when earlier `gg land` runs merged part of the stack, and when only queued deletions are left.
  - CHANGELOG `[Unreleased]` → `### Fixed`:
    - "`gg land --clean` now cleans up after a stack was landed over several runs."
    - "A crash or lost response while deleting a landed branch is settled by the next `gg land --clean` or `gg clean`."
  - CHANGELOG `### Internal`: "Remote branch deletions use the remote change journal; `config.json` is schema 3 while one is pending."
- [ ] **Step 6: Run `cargo test -p gg-cli --test integration_tests land::` and `cargo test -p gg-cli --test skill_contract`.** Expected: PASS.
- [ ] **Step 7: Commit** `fix(land): finish cleanup when part of the stack landed in an earlier run`

### Task 5: Crash harness: per-class bypass check, ratchet, GitLab train flow

**Files:**
- Modify:
  - `crates/gg-cli/tests/differential/harness.rs` (`mutating_calls`);
  - `crates/gg-cli/tests/crash/oracle.rs` (`bypass_check`);
  - `crates/gg-cli/tests/crash/known-failures.toml`;
  - `crates/gg-cli/tests/crash/flows.rs`;
  - `docs/superpowers/reports/2026-12-03-crash-baseline.md`.

**Interfaces:**
- **Produces:** `World::mutating_calls_by_class(&self) -> BTreeMap<&'static str, usize>`, with classes:
  - `git_delete`: git-log lines that delete (`--delete` or a `:<ref>` refspec);
  - `git_push`: the other git-log lines;
  - `forge`: the mutating forge lines matched by today's regex.

  `bypass_check` compares this with the trace classified the same way (`git_delete` → `git_delete`, `git_push` → `git_push`, every other kind → `forge`).

- [ ] **Step 1: Write a failing self-test** `bypass_check_fails_when_a_class_is_swapped` in `crates/gg-cli/tests/crash/main.rs`. It feeds a trace of one `git_delete` against a git-log holding one plain push and expects `Err` naming both classes. Then make it pass.
- [ ] **Step 2: Run the crash suite**
  - Run: `GG_REQUIRE_CRASH=1 cargo test -p gg-cli --test crash` (about 7 min).
  - Remove every `known-failures.toml` entry the ratchet reports as now converging. Expected: the 9 `git_delete`, the 4 `pr_merge` (#102 and #103, `before_apply` and `after_apply`) and point 7's `lost_response` `git_push`, 14 in all.
  - **Any `git_delete` point still failing is a defect in Tasks 3–4. Fix it there; never list it.**
- [ ] **Step 3: GitLab train flow**
  - Remove `#[ignore]` from `crash_gitlab_land_train` (PR 1's R10 depended on its reference not ending clean).
  - Run it. Every `git_delete` point must pass. Record other kinds' failures (`train_add`, `pr_base`, `git_push`, and so on) in `known-failures.toml` with reasons taken from the observed state, as for the other flows. Those kinds are not migrated yet.
  - If its reference still does not end clean, keep the `#[ignore]` and report why. Do not record anything.
- [ ] **Step 4: Add an "After PR 2" section to the baseline report** (no more than 25 lines): the new per-kind table, what is left (failure 1: land maintenance), and the train flow's results.
- [ ] **Step 5: Run the clippy for the crash target and the suite again.** Expected: green with `GG_REQUIRE_CRASH=1`.
- [ ] **Step 6: Commit** `test(crash): per-class bypass check and re-baseline after migrating deletions`

### Task 6: Playground scenarios

**Files:** `scripts/playground/run.sh`

- [ ] **Step 1: Add two scenarios.** Same structure, naming (`phaseb-<scenario>-<ts>`), cleanup and `check_prs` reporting as `sync-basic`.
  - **`land-partial-clean`:** a 2-commit stack, `gg sync`, `gg land` (one PR), then `gg land --all --clean`.
    - Pass when both PRs are merged, neither entry branch exists on the remote, and `gg ls` no longer shows the stack.
  - **`land-clean-crash-delete`:** a 2-commit stack, `gg sync`, then `gg land --all --clean` with `GG_TEST_CRASH_AT=<n>:after_apply`.
    - `n` is the first `git_delete` point.
    - The scenario reads the crashed run's trace. It fails with "crash did not hit git_delete" when the last traced kind is not `git_delete`.
    - It then reruns `gg land --all --clean`, with the same pass condition as `land-partial-clean`.
  - Both land into the playground's `main`, which spec §7 allows.
  - If gg refuses to land for missing approval, the scenario records FAIL with gg's message. Never change repository settings.
- [ ] **Step 2: Check the script without touching GitHub.** Run `scripts/playground/run.sh --self-test` and `--dry-run-cleanup`. Expected: OK.
- [ ] **Step 3: Commit** `test(playground): land scenarios for partial landing and a crashed branch delete`
- **The live run is the controller's job, not this task's.** Before the PR, the controller runs `scripts/playground/run.sh sync-basic land-partial-clean land-clean-crash-delete` with the branch's debug build and puts the results table in the PR body.
