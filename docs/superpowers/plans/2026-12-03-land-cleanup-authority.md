# Land Cleanup Authority Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** A merged entry's remote branch is always deleted or durably queued for deletion, and `gg clean` drains the queue (#598 cases 1–3).

**Architecture:** Tag `PendingRemoteBranchDeletion` as land-sourced, write it in the same config replacement that removes the merged mapping, keep sync away from land intents, and let every `gg clean` / `gg land --clean` run all queued land intents through the existing leased delete, reporting per branch.

**Tech Stack:** Rust workspace (`gg-core`, `gg-cli`), serde, git2, existing differential harness with stateful fake `gh`/`glab`.

**Spec:** `docs/superpowers/specs/2026-12-03-land-cleanup-authority-design.md`

## Global Constraints

- Never delete a remote branch at an OID other than the intent's `expected_oid` (leased delete via `git::delete_remote_branch_at_oid`).
- Never delete a remote branch an open review targets (`sync::remote_deletion_deferral`; fail-closed without a provider).
- No new `MarkerKind`; land intents are `MarkerKind::RemoteDeletion`, resolved by the existing `recovery::resolve_remote_deletion`.
- `CONFIG_SCHEMA_VERSION` stays `2`. The new field is `#[serde(default, skip_serializing_if = "Option::is_none")]`.
- Drop, Sync, Undo and Clean preservation tests stay unchanged (do not edit their expectations).
- `land.rs` grows only by the intent-writing code (target: < 60 non-test lines).
- Pre-commit: `cargo fmt --all`, `cargo clippy --all-targets --all-features -- -D warnings`, `cargo test --all-features`; differential: `cargo test -p gg-cli --test differential` with `GG_BASELINE_BIN` pointing at v0.10.10 (`/opt/homebrew/bin/gg` locally is not v0.10.10 any more — build it from tag `v0.10.10` into `target/baseline/` if needed).
- Commit titles: `fix(land):`, `fix(clean):`, `fix(sync):`, `test:`, `docs:`. The final PR title is `feat(clean): queue and drain remote branch deletions after land (#598)` (persisted field + behaviour change ⇒ minor bump per CLAUDE.md Change Discipline).

## Review Focus

1. Forge auto-deleted the head branch on merge (GitHub "automatically delete head branches"): the intent retires silently and the stack reports cleaned — Task 4 test `clean_retires_land_intent_when_branch_already_gone`.
2. `gg clean` when no stack config remains but land intents are queued (case 1 after config drop): it must not stop at "No stacks to clean." — Task 4 test `clean_runs_land_intents_with_no_stacks_configured`.
3. Provider unreachable during `gg clean`: land intents stay queued as deferred, stack cleanup still proceeds, exit 0 with a warning — Task 4 test `clean_defers_land_intents_without_provider`.
4. `gg sync` before rebasing a landed entry still present in the local stack: the land intent survives untouched — Task 3 test `sync_keeps_land_intent_for_landed_entry_still_in_stack`.
5. Config written by this binary read by v0.10.12 shape and back: tag dropped, intent still a valid drop-class intent — Task 1 compat fixture `config_with_land_intent`.

---

### Task 1: Land-tagged deletion intent

**Files:**
- Modify: `crates/gg-core/src/config.rs` (`PendingRemoteBranchDeletion` ~:478, `queue_remote_branch_deletions` ~:1211)
- Test: unit tests in `config.rs`; compat fixture under `crates/gg-cli/tests/differential/fixtures/` + case in `flows_compat.rs`

**Interfaces:**
- Produces:
  - field `pub landed_review: Option<u64>` on `PendingRemoteBranchDeletion` (persisted).
  - `impl PendingRemoteBranchDeletion { pub fn is_land(&self) -> bool }`
  - `impl Config { pub fn queue_land_branch_deletion(&mut self, intent: PendingRemoteBranchDeletion) }` — replaces a same-branch drop intent in `Pending`; never replaces anything in `Deleting`; replaces an older land intent for the same branch.
  - `queue_remote_branch_deletions` (drop path) skips any intent whose existing same-branch entry `is_land()`.
- Leave `gitlab_land_authorization` as is.

- [ ] **Step 1: Failing tests** in `config.rs`:
  - `land_intent_round_trips_through_save` — save/load keeps `landed_review == Some(42)`.
  - `drop_queue_does_not_replace_land_intent` — land intent for `u/s--c-1111111`, then `queue_remote_branch_deletions` with a drop intent for the same branch ⇒ the stored intent still has `landed_review == Some(42)` and the land `expected_oid`.
  - `land_queue_replaces_pending_drop_intent_but_not_deleting` — Pending drop ⇒ replaced; Deleting drop ⇒ kept unchanged.
  - `config_without_landed_review_loads_as_drop_intent` — JSON without the field ⇒ `is_land() == false`.
- [ ] **Step 2:** `cargo test -p gg-core --lib config::tests::land_` → FAIL (field missing).
- [ ] **Step 3:** Implement the field and both methods.
- [ ] **Step 4:** Add compat fixture `config_with_land_intent` (config.json holding one land intent) and a `flows_compat.rs` case asserting the baseline binary loads it (`gg ls` exit 0) and the candidate lists it in `gg reconcile --dry-run --json` as a `remote_deletion` with `review: 42`. Map `landed_review` into `PendingMarker.review` in `recovery::list_markers` (fallback to `gitlab_land_authorization`).
- [ ] **Step 5:** Tests pass; fmt/clippy clean.
- [ ] **Step 6:** Commit `fix(land): tag remote branch deletion intents that land authorises`.

### Task 2: Land writes the intent with the mapping removal

**Files:**
- Modify: `crates/gg-core/src/commands/land.rs` (`complete_merged_entry` :1015, the `prospective` replacement at ~:1123)
- Test: unit tests in `land.rs`

**Interfaces:**
- Consumes: Task 1 `queue_land_branch_deletion`, `PendingRemoteBranchDeletion { landed_review }`.
- Produces: `fn land_deletion_intent(stack: &Stack, gg_id: &str, pr_num: u64, head_sha: Option<&str>, operation_id: &str, remote: &str) -> Option<PendingRemoteBranchDeletion>` in `land.rs` — `None` when `head_sha` is `None` or the entry branch (`git::format_entry_branch(&stack.username, &stack.name, gg_id)`) does not parse via `git::parse_entry_branch`.

Decisions:
- `expected_oid` = the merged review's `PrInfo.head_sha` from the provider read already done in `validate_merged_provider_identity` (return it from there, or read `provider.get_pr_info(pr_num)` once in `complete_merged_entry`; one read total). This is the head land bound the merge to, and the forge's head for outside-merged entries.
- `source_operation_id` = live guard id, else `expected_operation_id`; if neither exists, no intent and a warning `"Could not queue deletion of remote branch '<branch>': no operation record for this landing."`.
- `remote` = the remote land pushes to (same value `journaled_push` uses).
- If `head_sha` is absent: no intent, warning `"Remote branch '<branch>' was not queued for deletion: the forge did not report the merged head."`.
- Queue on `prospective` before the single replacement (`remove_merged_mapping` + `queue_land_branch_deletion` in the same `Config` write).

- [ ] **Step 1: Failing tests**:
  - `complete_merged_entry_queues_land_intent_with_mapping_removal` — after completion, config has no mapping for `c-landed1` and one intent `{branch: "u/s--c-landed1", expected_oid: <head>, landed_review: Some(42), state: Pending}`.
  - `land_final_replacement_failure_keeps_mapping_and_writes_no_intent` — using the existing `GG_TEST_LAND_FINAL_REPLACEMENT` hook: on failure, mapping present AND no intent; on success, mapping absent AND intent present (crash-window invariant: never neither).
  - `land_deletion_intent_is_none_without_head_sha`.
- [ ] **Step 2:** Run → FAIL.
- [ ] **Step 3:** Implement.
- [ ] **Step 4:** `cargo test -p gg-core --lib commands::land` → PASS; full `cargo test --all-features` still green (land integration tests that assert exact config contents may need the new intent added — that is an expectation *addition*, not inversion; list each in the commit body).
- [ ] **Step 5:** Commit `fix(land): queue the merged entry's remote branch deletion in the mapping replacement`.

### Task 3: Sync leaves land intents alone; shared per-intent executor

**Files:**
- Modify: `crates/gg-core/src/commands/sync.rs` (`reconcile_pending_remote_entry_deletions` :816, `has_pending_remote_entry_deletion` :969, `remote_deletion_deferral` :760)
- Test: unit tests in `sync.rs`; integration test in `crates/gg-cli/tests/integration_tests/sync.rs`

**Interfaces:**
- Produces:
  - `pub(crate) enum IntentOutcome { Deleted, AlreadyAbsent, Deferred(String), Moved { expected: Oid, live: Oid }, Uncertain }`
  - `pub(crate) fn execute_remote_deletion_intent(repo: &Repository, provider: Option<&Provider>, intent: &PendingRemoteBranchDeletion, config: &mut Config, checkpoint: &mut impl FnMut(RemoteDeletionCheckpoint, &mut Config) -> Result<()>) -> Result<IntentOutcome>` — the existing loop body, extracted. `Err` only for durability/git failures.
  - `pub(crate) fn land_intent_deferral_message(provider: &Provider, branch: &str, numbers: &[u64]) -> String` →
    `"Kept remote branch '<branch>': open <label> <prefix><n>[, …] still targets it. Retarget or close it, then run `gg clean` again; or keep the branch with `gg reconcile --discard-pending`."`
- `reconcile_pending_remote_entry_deletions` keeps its signature and behaviour for drop intents (maps `Moved`/`Uncertain` to today's errors) and **filters out `is_land()` intents** both from the "branch back in current stack" retain and from execution. `has_pending_remote_entry_deletion` ignores land intents.

- [ ] **Step 1: Failing tests**:
  - `sync_reconcile_skips_land_intents` (unit) — a land intent for an owned branch in `current_branches` is neither removed nor executed.
  - `has_pending_remote_entry_deletion_ignores_land_intents` (unit).
  - `sync_keeps_land_intent_for_landed_entry_still_in_stack` (integration, Review Focus 4).
- [ ] **Step 2:** Run → FAIL.
- [ ] **Step 3:** Extract `execute_remote_deletion_intent`, add the filters and the land deferral message (drop-intent message unchanged).
- [ ] **Step 4:** All existing sync/drop/undo tests pass unchanged.
- [ ] **Step 5:** Commit `fix(sync): leave land-authorised deletions to gg clean`.

### Task 4: Clean drains land intents

**Files:**
- Modify: `crates/gg-core/src/commands/clean.rs` (`run` :956, early returns at :1016/:1326, `run_for_stack_with_repo_after_verified_land` :403, remote-deletion skip paths around :849/:1169, `delete_remote_branch` :2114), `crates/gg-core/src/commands/land.rs` (`cleaned` at ~:5222–5322 only), `crates/gg-core/src/output.rs` (clean/land JSON).
- Test: `crates/gg-cli/tests/integration_tests/clean.rs`, `.../land.rs`

**Interfaces:**
- Consumes: Task 3 `execute_remote_deletion_intent`, `IntentOutcome`, `land_intent_deferral_message`; Task 1 `queue_land_branch_deletion`.
- Produces:
  - `pub(crate) struct LandDeletionReport { pub deleted: Vec<String>, pub deferred: Vec<(String, String)>, pub blocked: Vec<(String, String)> }`
  - `pub(crate) fn drain_land_deletion_intents(repo: &Repository, provider: Option<&Provider>, username: &str, config: &mut Config, record: &mut dyn FnMut(RemoteDeletionCheckpoint, &mut Config) -> Result<()>) -> Result<LandDeletionReport>` in `clean.rs` — runs every `is_land()` intent whose branch parses with user `username`, any stack; one blocked intent does not stop the rest. `Moved` message: `"Remote branch '<branch>' moved since it was merged (merged <expected>, now <live>). Delete it yourself if the new commits are not needed, or keep it with `gg reconcile --discard-pending`."` `Uncertain` message: `"Remote deletion of '<branch>' has an uncertain prior outcome. Run `gg reconcile --dry-run` to inspect it."`
  - JSON (additive): clean and land objects gain `"remote_deletions": {"deleted": [branch…], "deferred": [{"branch","reason"}…], "blocked": [{"branch","reason"}…]}`, omitted when all empty.

Decisions:
- `gg clean` (with or without `--all`) and `gg land --clean` call `drain_land_deletion_intents` once, **before** the "No stacks to clean." early returns, then do per-stack cleanup as today.
- Exit code: non-zero (error `GgError::Other` listing blocked branches) iff `blocked` is non-empty; deferred ⇒ warning only.
- Land `--clean`: `cleaned = false` if any land intent for that stack remains after the drain.
- Where clean verifies a stack merged but skips or defers a remote entry-branch deletion (the "merge verification is unavailable" paths and `remote_deletion_deferral` in `delete_remote_branch`), call `queue_land_branch_deletion` with `landed_review` = that entry's merged review number and `expected_oid` = the review's `PrInfo.head_sha` (no intent if absent), before the stack config is dropped, in the same save.
- Stack config, local branches and worktree are still removed as today.

- [ ] **Step 1: Failing integration tests** (fake `gh` as in existing `clean.rs` tests):
  - `land_all_clean_without_local_entry_refs_deletes_remote_branch` (case 1).
  - `clean_all_after_land_stops_post_mapping_deletes_remote_branch` (case 2; stop land via existing debug hook after the final replacement).
  - `clean_retries_deferred_land_deletion_once_review_closed` (case 3: open PR targets branch ⇒ deferred + intent kept + exit 0; close PR in fake; second `gg clean` deletes).
  - `clean_blocks_moved_land_branch_and_continues_others` — two intents, one moved ⇒ other deleted, exit non-zero, moved intent kept.
  - `clean_retires_land_intent_when_branch_already_gone` (Review Focus 1).
  - `clean_runs_land_intents_with_no_stacks_configured` (Review Focus 2).
  - `clean_defers_land_intents_without_provider` (Review Focus 3).
  - `land_clean_reports_not_cleaned_while_land_intent_queued` — JSON `cleaned: false` and `remote_deletions.deferred[0].branch`.
- [ ] **Step 2:** Run each on the Task 3 head → FAIL. Also run cases 1–3 against v0.10.12 (`cargo install --git … --tag v0.10.12` or the release binary) and record they fail there.
- [ ] **Step 3:** Implement.
- [ ] **Step 4:** `cargo test --all-features` green.
- [ ] **Step 5:** Commit `fix(clean): drain land-authorised remote branch deletions`.

### Task 5: Differential entries, docs, skill, changelog

**Files:**
- Modify: `crates/gg-cli/tests/differential/expected-differences.toml`, `flows_regressions.rs` (add `land_clean_then_open_review_defers` for case 3 if the fake supports targeting reviews; otherwise extend `fake/gh`), `docs/src/commands/{land,clean,reconcile}.md`, `skills/gg/references/landing-and-cleanup.md`, `CHANGELOG.md`.

- [ ] **Step 1:** Run the differential target with the v0.10.10 baseline. `land_all_without_local_entry_branches` will now differ (remote entry branch deleted): add an `intended` entry with `audit = "#598 case 1"`, reason citing this spec, `fields` narrowed to the deleted ref pointers. Add the case-3 flow and its `intended` entry.
- [ ] **Step 2:** Docs: clean.md and land.md — "queued remote deletions", deferred vs blocked, the JSON `remote_deletions` object, and the manual command for branches older versions left: `git push origin --delete <user>/<stack>--<gg-id>` after confirming the review is merged. reconcile.md — land intents listed with their review; `--discard-pending` keeps the branch.
- [ ] **Step 3:** Skill `landing-and-cleanup.md`: an agent must treat `cleaned: false` with `remote_deletions.deferred` as "needs follow-up `gg clean`", not as failure; `blocked` needs the user.
- [ ] **Step 4:** CHANGELOG Unreleased: Fixed (#598 cases 1–3), Changed (branches v0.10.10 left behind are now deleted; JSON `remote_deletions`).
- [ ] **Step 5:** Full pre-commit + differential green. Commit `docs: document queued remote branch deletions after land` (and `test(differential): …` separately).
