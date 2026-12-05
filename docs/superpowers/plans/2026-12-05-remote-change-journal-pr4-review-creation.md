# Review creation and replacement follow-ups on the journal (Phase B part 2, PR 4) Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Move sync's review-creation intents and replaced-review follow-ups (closing comment, then close) from `StackConfig.review_creation_intents` / `.replacement_followups` onto the journal and executor, delete their bespoke state machines and resolvers, and prove every crash point of both kinds converges, including the comment and close points that no crash flow reaches today.

**Architecture:**
- Each intent becomes one `ReviewCreation` journal entry; each follow-up becomes one `ReplacementFollowup` entry whose payload carries its current step (`comment`, then `close`). Both live in `Config::pending_remote_changes`.
- Three executor kinds in a new `crates/gg-core/src/review_creation.rs`: `CreateKind`, `CommentKind`, `CloseKind`. The executor and the shared resolver gain one hook, `on_applied`, so a settle can install the mapping (creation) or advance to the next step (comment) in the same save that clears the entry.
- `gg reconcile` output is unchanged: one `review_creation` and one `replacement_followup` marker per GG-ID, as today.

**Tech Stack:** Rust, serde, serde_json, git2; the differential `World`, the crash target and the integration tests in `crates/gg-cli/tests/`.

**Spec:** `docs/superpowers/specs/2026-12-03-remote-change-journal-design.md` (§1–§6, §8 item 3). Current-state map with file:line citations for every writer, reader and test: `docs/superpowers/reports/2026-12-05-review-creation-current-state.md` (implementers read the sections their brief names).

## Global Constraints

- **Branch:** `nacho/review-followups-journal`, from `origin/main` at bec2928.
- **Strict refactor in ordinary use.** No user-visible change in an uninterrupted run. The differential suites show no new differences, and `expected-differences.toml` gains no entry. Anything that would change ordinary use is out of scope: stop and report it.
- **Messages:** every line sync, land, clean, unstack and reconcile print about these kinds, and every error they return, stays byte-identical. That includes `settle_failed_creation`'s "The review may have been created anyway: the next `gg sync` settles it (run `gg reconcile --dry-run` to inspect)" and "additionally failed to clear its review-creation intent". Where the executor's own wording differs, the caller returns the error the kind stashed from `apply`, or maps it.
- **Reconcile output:** `gg reconcile` and `gg reconcile --dry-run --json` output must not change for any state a v0.10.13 or current-main config can hold:
  - `kind` is `review_creation` or `replacement_followup`, and `key` is the GG-ID.
  - `review` is `None` for a creation and the old review number for a follow-up.
  - Summaries: `review creation for {source} into {target}` and `follow-up on replaced review #{old} (replaced by #{new})`.
  - Resolutions, reasons, consequences, retry notes and `discardable` stay as they are.
- **Phase A safety:**
  - A comment or close re-reads the old review and refuses unless it is open at its recorded source and target (`authorize_review_mutation`, same message).
  - A recovered review is adopted only when it is the user's own, at the recorded target and head (today's `adopt_review` rules and messages).
  - A genuinely unknown outcome fails closed.
- **Schema:** unchanged rule. Saving writes `CONFIG_SCHEMA_VERSION` 3 while `pending_remote_changes` is non-empty, else 2. `review_creation_intents` and `replacement_followups` are read on load and never serialized again.
- **Write order (spec §2):** operation-record barrier (and the `sync:create=<gg>` tag), then the journal entry saved `Attempted`, then the apply. The follow-up close used to save `close_attempted` before its barrier; it now follows the spec order.
- **No extra forge reads on uninterrupted runs.** Provider-call counts in the differential flows must not rise.
- **Clearing rule, stated once:**
  - A `ReviewCreation` entry is attempt-only (`owed = false`). The executor clears it on success (installing the mapping in the same save) and on a forge rejection. The resolver clears it on `Completed` (adopted) or `NotApplied` (no matching review). `gg reconcile --discard-pending` and `gg clean`'s stack removal also clear it, as today.
  - A `ReplacementFollowup` entry is owed (`owed = true`). The executor advances it from `comment` to `close` when the comment applies, and clears it when the close applies. The resolver clears it when the old review is closed or merged. `gg reconcile --discard-pending` clears it when it is undetermined, as today.
- **Repo rules:**
  - `cargo fmt --all`;
  - `cargo clippy --all-targets --all-features -- -D warnings`;
  - `cargo clippy -p gg-cli --test crash -- -D warnings`;
  - tests for everything;
  - no new persisted field.
- **Commits and pushes:** conventional commits; never bare `git stash`; never `git push` (the controller ships through Alas). If linking fails with "library 'git2' not found", run `cargo clean -p libgit2-sys` (and the `--release` variant) once.

## Rulings made while planning

Each is listed with what it costs if wrong.
- **R1 Order.** The baseline report (`docs/superpowers/reports/2026-12-03-crash-baseline.md:248`) ranks this kind fifth because `pr_create` already converged. We do it fourth as spec §8 lists it, as the owner agreed on 2026-12-05, and because `known-failures.toml` is now empty, so the ranking no longer separates kinds. Cost: none in correctness.
- **R2 Ids.** The journal ids are `sync:create:<stack>:<gg>` and `sync:replaced:<stack>:<gg>`. The reconcile key (the GG-ID) is read from `target.gg_id`, as PR 3 did. A bare GG-ID would collide: adoption swaps a creation for a follow-up under one GG-ID, and a GG-ID can repeat across stacks. Cost: none visible.
- **R3 One follow-up entry per GG-ID.** The step lives in the payload, and the phases map 1:1:
  - `comment_pending` = `comment`/Planned;
  - `comment_attempted` = `comment`/Attempted;
  - `close_pending` = `close`/Planned;
  - `close_attempted` = `close`/Attempted.

  Cost: none; this matches today's single marker.
- **R4 Execute-time `observe` defers.** For all three kinds, the `observe` the executor calls after a non-rejection error returns `Unknown` without reading the forge. Today these errors are left to the next `gg sync`. A list right after a lost create can miss the new review because of forge lag, and the result would be a duplicate review. The resolver uses the real forge read. A kind is built with `Mode::Execute` or `Mode::Resolve`. Cost if wrong: one extra sync after an error, as today.
- **R5 Authorization is the precheck.** `authorize_review_mutation` runs in `CommentKind`/`CloseKind::precheck`, before the barrier, as today, and a failure returns `Block`. The resume path (a follow-up left Planned by an earlier sync) used to skip it and close on the startup resolver's check. It now re-reads the old review once per step. That costs one `get_pr_info` per step, only after an interrupted sync.
- **R6 Follow-up records stay where they are.** The follow-up's `source_operation_id` stays the creation operation through both steps, and a resolved lost close settles `PrClosed` there, citing `sync:create=<gg>`, exactly as today. Cost: none.
- **R7 Pruning protection unchanged.** `review_origin_ids` protects the `source_operation_id` of `ReviewCreation` entries only, matching today's intents-only protection.
- **R9 Tests that read the old fields.** Integration and differential tests that read `review_creation_intents` / `replacement_followups` out of `config.json` switch to two helpers in `crates/gg-cli/tests/integration_tests/helpers.rs`, in the style of the deletion helper at :1070.
  - `review_creation_intents(repo, stack) -> serde_json::Map` and `replacement_followups(repo, stack) -> serde_json::Map` rebuild today's on-disk shape from the journal, phase names included (R3).
  - Their expectations do not change; only the read does.
  - An "is empty" check goes through the helper, so it cannot pass while a journal entry is stuck.
  - Any other edit to an existing test means ordinary use changed: stop and report it.
- **R10 A refused comment or close goes back to Planned.** Today it stays attempted, and the next sync lists comments before retrying. Under the spec's rule (owed work returns to Planned on a rejection), the next sync retries at once. Output and exit code are unchanged. This is not an uninterrupted-run difference, so it needs no `expected-differences.toml` entry. It is stated in the CHANGELOG `refactor` line. Cost: none.
- **R8 Out of scope:** the ordinary-use bugs found while mapping (report §9). These go to the owner as candidates for their own PRs:
  - a follow-up whose comment or close the forge keeps refusing (locked conversation) blocks sync, land and clean, `--discard-pending` cannot drop it, and no message names closing the old review by hand;
  - an https↔ssh change of `origin` blocks a pending follow-up;
  - unstack's `sync_required` ignores moved follow-ups;
  - clean drops unresolved creation intents silently.

## Review Focus

1. **A v0.10.13 config with intents and follow-ups in every phase loads, lists and settles.**
   - `gg reconcile --dry-run --json` is byte-identical to the snapshot taken from the pre-change binary.
   - The next `gg sync` adopts, creates or finishes them as before.
   - Test in Task 1.
2. **A follow-up whose old review was merged or closed by hand is cleared, with no comment and no close.** The `PrClosed` effect lands on the creation record only for a lost close. Test in Task 3 (existing `replacement_followup_resumes_after_replacement_mapping_was_removed` plus a closed-by-hand case).
3. **The same GG-ID in two stacks, each with a pending creation:** each stack's sync settles only its own entry, and unstack moves an entry by rewriting its id and stack. Test in Task 1.
4. **A comment or close refused by the forge (rejection, not a lost response):** the entry returns to Planned at the same step. Sync's output and exit code match today, and the next sync retries that step without listing comments first. Test in Task 2.
5. **Land and clean with a pending follow-up in the journal:** land refuses and clean keeps the stack with today's messages, and `gg clean` removing a stack drops that stack's `ReviewCreation` entries and no other journal entry. Test in Task 1. No end-to-end test exists for these today.

---

### Task 1: Storage swap: intents and follow-ups live in the journal

All callers keep their current control flow. Only where the state is stored changes, so every existing test must pass, edited only as R9 allows.

**Files:**
- Create: `crates/gg-core/src/review_creation.rs` (payload conversions, ids; the kinds arrive in Task 2)
- Modify:
  - `crates/gg-core/src/lib.rs`
  - `crates/gg-core/src/config.rs`: types become deserialize-only on `StackConfig`; the accessors at :939-1155; load-time translation next to `translate_legacy_maintenance`; `remove_stack`
  - `crates/gg-core/src/recovery.rs`: `stack_markers`, `list_markers`, `discard`, both resolvers' reads
  - `crates/gg-core/src/commands/{sync,unstack,land,clean,reconcile}.rs`: only their reads and writes of the two fields
  - `crates/gg-core/src/operations.rs:801-853`: protected ids
- Test:
  - `crates/gg-cli/tests/differential/flows_compat.rs`
  - new fixture `crates/gg-cli/tests/differential/fixtures/v0.10.13/pending-review-creation-and-followups/`
  - unit tests in the touched modules

**Interfaces:**
- **Produces:**
  - Ids: `pub fn creation_id(stack: &str, gg_id: &str) -> String` (`sync:create:<stack>:<gg>`) and `pub fn followup_id(stack: &str, gg_id: &str) -> String` (`sync:replaced:<stack>:<gg>`).
  - A creation entry:
    - `kind = ReviewCreation`, `stack`, `review = None`;
    - `target = {"gg_id","source_branch","target_branch","replaces": ReplacedReview|null}`;
    - `expected = {"head_sha": string|null}`;
    - `state = Attempted`, `source_operation_id = origin_operation_id`, `owed = false`.
  - A follow-up entry:
    - `kind = ReplacementFollowup`, `stack`, `review = Some(old.number)`;
    - `target = {"gg_id","step":"comment"|"close","provider","project","old": ReplacedReview,"replacement_number","replacement_url","replacement_source","replacement_target"}`;
    - `expected = {}`;
    - `state` per R3, `source_operation_id = operation_id`, `owed = true`.
  - Conversions `ReviewCreationIntent`/`ReplacementFollowup` ⇄ `RemoteChange`, in the style of `journal.rs`'s deletion conversions, with `TryFrom` returning a malformed-entry error.
  - `pub(crate) fn translate_legacy_review_markers(config: &mut Config)`, called on load. An entry already in the journal under the same id wins.
  - Config accessors keep their names and signatures, so callers do not change shape. New: `Config::review_creation_entries(&self, stack) -> impl Iterator<Item=(&str /*gg*/, ReviewCreationIntent)>` and `Config::replacement_followups_of(&self, stack) -> Vec<(String, ReplacementFollowup)>` for readers.

- [ ] **Step 1: Capture the parity snapshot before any change.**
  - Build the fixture: a v0.10.13-shaped `gg/config.json` with:
    - stack `feat` holding a creation intent with `head_sha` and one without;
    - one replaced-review follow-up in each of the four phases;
    - stack `other` holding a creation intent for the same GG-ID as one in `feat`.
  - Add matching op records, following the v0.10.11 fixture.
  - Run the **current** binary's `gg reconcile --dry-run --json` on it with no provider and with the fake provider. Save the output as `reconcile-dry-run.json` in the fixture, following PR 2's `compat_v0_10_13_deletions_settle`.
- [ ] **Step 2: Write the failing tests.**
  - `compat_v0_10_13_review_markers_reconcile_parity`: reconcile output equals the snapshot.
  - `compat_v0_10_13_review_markers_settle`: `gg sync` on the fixture ends with an empty journal and no legacy fields on disk, and saves schema 2.
  - Unit: `translate_legacy_review_markers_maps_every_phase`, asserting the R3 table.
  - Unit: `journal_entry_wins_over_legacy_marker`.
  - Unit: `review_markers_saved_only_in_journal`: the serialized JSON has no `review_creation_intents`/`replacement_followups` key and has `"schema_version": 3` while an entry exists.
  - Unit: `same_gg_id_in_two_stacks_keeps_two_entries`.
  - Unit: `remove_stack_drops_only_its_review_creation_entries`: a deletion entry, a land-maintenance entry and another stack's creation entry survive.
  - Unit: `unstack_moves_review_entries_by_rewriting_id_and_stack`.
- [ ] **Step 3: Run them.** Run `cargo test -p gg-core review_markers` and `cargo test -p gg-cli --test differential compat_v0_10_13_review`. Expected: FAIL.
- [ ] **Step 4: Implement the swap.**
  - `list_markers` must include journal stacks that have no `StackConfig`, as PR 3 did for land maintenance.
  - `discard` removes by journal id.
  - Pruning protection follows R7.
- [ ] **Step 5: Run the gates.**
  - The new tests, `cargo test -p gg-core`, `cargo test -p gg-cli --test integration_tests` and `cargo test -p gg-cli --test differential`: all PASS.
  - Existing tests are edited only as R9 allows.
  - The crash oracle needs no change: `MARKER_FIELDS` already fails on a non-empty `pending_remote_changes`.
  - `GG_REQUIRE_CRASH=1 cargo test -p gg-cli --test crash`: PASS.
- [ ] **Step 6: Commit.** Message: `refactor(sync): keep review creation intents and replacement follow-ups in the journal`.

### Task 2: Creation, comment and close through the executor

**Files:**
- Modify:
  - `crates/gg-core/src/executor.rs` (the hook);
  - `crates/gg-core/src/recovery.rs` (`resolve_journal_entry` uses the hook);
  - `crates/gg-core/src/review_creation.rs` (the kinds);
  - `crates/gg-core/src/commands/sync.rs`: `begin_review_creation`, `complete_review_creation`, the create call sites at :2089-2413 and :2696-2808, `comment_on_replaced_review`, `persist_close_attempt`, `clear_completed_followup`, `close_replaced_review`, `record_close_and_clear`, `finish_replacement_followups`;
  - `crates/gg-core/src/config.rs`: `settle_failed_creation` and the phase accessors are deleted once unused.

**Interfaces:**
- **Consumes:** Task 1's ids, conversions and accessors.
- **Produces:**
  - On `RemoteChangeKind`: `fn on_applied(&self, config: &mut Config, id: &str)`. The default removes the entry. `settle_applied` and `resolve_journal_entry`'s `Applied` arm call it in place of the plain removal, before the same save.
  - `pub enum Mode { Execute, Resolve }`.
  - `CreateKind`:
    - `apply` is `provider.create_pr`, wrapped as today; it stashes the created `(number, url)` or the error.
    - `effect` is `PrCreated`.
    - `on_applied` removes the entry, sets `mrs[gg]`, and when `replaces` is set, upserts the follow-up entry at `comment`/Planned.
    - `observe` in `Execute` mode returns `Unknown` (R4).
  - `CommentKind` and `CloseKind`:
    - `precheck` is `authorize_review_mutation` (R5), returning `Block(message)`.
    - `apply` is `create_pr_comment` or `close_pr`.
    - `effect` is `PrComment` (whatever sync records today) or `PrClosed`.
    - `CommentKind::on_applied` sets `step = "close"` and `state = Planned` and keeps the entry; `CloseKind`'s removes it.
  - The checkpoint closure maps Barrier / Effect / NotApplied / Complete onto the sync segment exactly as the current code does, including the `sync:create=<gg>` tag at Barrier for creation.
  - `sync.rs` drives a Planned follow-up by executing its current step until the entry is gone or an error stops sync. The inline replacement path and the startup resume path share this.

- [ ] **Step 1: Write the failing tests.**
  - Unit, in `executor.rs`: `on_applied_runs_in_the_settle_save`, where a fake kind's hook advances the entry instead of removing it, and the save sees the advanced entry.
  - Unit, in `recovery.rs`: `resolve_journal_entry_applied_calls_on_applied`.
  - Unit, in `review_creation.rs`:
    - `create_on_applied_installs_mapping_and_followup_atomically`;
    - `execute_mode_observe_is_unknown_without_forge_reads` (a provider double that panics on any read);
    - `comment_rejection_returns_entry_to_planned_comment` (Review Focus 4).
  - Integration: `replacement_comment_body_is_identical_inline_and_resumed`.
    - It pins the exact closing-comment body, from `replacement_closing_comment`, on GitHub and GitLab.
    - It asserts that an uninterrupted replacement and one resumed after a crash before the comment send byte-identical text.
    - Both paths build the body from the entry through `followup_closing_comment`.
  - Integration, `crates/gg-cli/tests/integration_tests/sync.rs`: `replacement_comment_rejected_retries_comment_without_listing_comments`.
    - The fake rejects the first comment.
    - Sync exits with today's code and message.
    - The journal holds the follow-up at `comment`/planned.
    - The next sync reads no comment list, then makes one comment and one close.
- [ ] **Step 2: Run them.** Expected: FAIL.
- [ ] **Step 3: Implement.**
  - Delete the bespoke phase machine and `settle_failed_creation`.
  - Remove each dead accessor in the same commit.
  - Keep the human lines, the JSONL events (`pr_created`, `pr_comment`, `pr_closed`, `pr_create_error`) and the `action = "recreated"` output exactly as they are.
- [ ] **Step 4: Run the gates.** Same as Task 1 Step 5: all PASS. Existing tests are edited only as R9 allows; any other change means ordinary use changed, so stop and report it.
- [ ] **Step 5: Commit.** Message: `refactor(sync): create reviews and finish replaced reviews through the executor`.

### Task 3: One resolver for both kinds

**Files:**
- Modify:
  - `crates/gg-core/src/recovery.rs`: `resolve_review_creation`, `adopt_review`, `resolve_replacement_followup` and their dispatch in `resolve` / `resolve_detailed` / `resolve_all_detailed`;
  - `crates/gg-core/src/review_creation.rs`: `observe` in `Resolve` mode;
  - `crates/gg-core/src/commands/sync.rs`: `resolve_sync_markers`.

**Interfaces:**
- **Consumes:** Task 2's kinds and `on_applied`.
- **Produces:**
  - `CreateKind::observe` in `Resolve` mode is today's adoption read:
    - list open reviews by head;
    - `whoami`;
    - partition by base and head;
    - return `Applied` with the adopted review stashed for `on_applied` and for the `adopted` warning, `Absent`, or `Unknown(<today's exact reason>)`.
  - `CommentKind::observe`: Closed or Merged old review → handled by the follow-up resolver before observe (clear, plus the lost-close `PrClosed` per R6). Otherwise, comment body present → `Applied`, absent → `Absent`, read failure → `Unknown(today's reason)`.
  - `CloseKind::observe`: old review closed → `Applied`; open → `Absent`.
  - On a **Planned** follow-up entry (nothing sent), `observe` returns `Absent` without a forge read, as today's `comment_pending`/`close_pending` resolve to NotApplied without listing comments. Only the old-review read that precedes observe runs.
  - The resolver keeps the follow-up checks that come before observe, in today's order: project/provider match, then mapping match, then old review state and head/base. Each keeps its exact `Undetermined` text.
  - Both resolvers end in `resolve_journal_entry`. `on_not_applied` settles the cited origin segment as today.
  - **The Applied path** is finished by the per-kind resolver function after `resolve_journal_entry` returns `Completed`, because `Resolution` carries no effect:
    - **Creation:** `settle_operation(origin, [creation_identity], Applied(PrCreated))` with the adopted review the kind stashed. When that returns false, the effect goes back as `Outcome.unrecorded`, as today. `Outcome.adopted` is set from the stash, for `adoption_warnings`.
    - **Follow-up:** a lost close settles `PrClosed` the same way onto the follow-up's `source_operation_id` (R6). A confirmed comment returns `Completed` with no effect, as today.
  - `resolve_detailed` keeps its `Outcome` shape. Callers do not change.
  - `resolve_all_detailed` keeps its two passes, creations first.

- [ ] **Step 1: Write the failing tests.**
  - Every unit test at `recovery.rs:2608-2830` and :2878 keeps its assertions, reseeded through the journal. Port them; do not rewrite their expectations.
  - New integration test `replacement_followup_clears_when_old_review_closed_by_hand` (Review Focus 2): no comment, no close, journal empty, exit 0.
- [ ] **Step 2: Run them.** Expected: the new test FAILS or the ported tests do not compile.
- [ ] **Step 3: Implement.** Delete the per-kind resolver bodies that `resolve_journal_entry` now covers.
- [ ] **Step 4: Run the gates.** Same as Task 2 Step 4.
- [ ] **Step 5: Commit.** Message: `refactor(recovery): settle review creation and replaced-review follow-ups through the shared resolver`.

### Task 4: Crash flows that reach comment and close

**Files:**
- Modify:
  - `crates/gg-cli/tests/crash/flows.rs`, `main.rs`, `oracle.rs` (`MARKER_FIELDS`: replace the two legacy fields with a journal-kind check if the oracle does not already fail on any non-empty `pending_remote_changes`);
  - `known-failures.toml` stays empty;
  - the differential fake in `crates/gg-cli/tests/differential/harness.rs`, only if it lacks the comment-list read or the GitLab notes read;
  - `docs/superpowers/reports/2026-12-03-crash-baseline.md` (an "After PR 4" section).

**Interfaces:**
- **Produces:**
  - Flows `CRASH_SYNC_REPLACEMENT` (GitHub) and `CRASH_GITLAB_SYNC_REPLACEMENT`.
  - Setup: the setup of `diff_sync_upper_after_unstack_and_amend_lower` (`crates/gg-cli/tests/differential/flows_regressions.rs:152-169`), reused, not copied.
  - Run: `sync`. Next: `sync`, `next_runs = 1`.

- [ ] **Step 1: Add the flows and run the crash target.** Run `GG_REQUIRE_CRASH=1 cargo test -p gg-cli --test crash`.
  - Expected: the trace for both flows contains `pr_create`, `comment_create` and `pr_close`, and every point passes in every phase.
  - A failing point is fixed in the kind's code, never listed (spec §6). Record its root cause in the report.
- [ ] **Step 2: Run the bypass check.** Run `every_flow_passes_the_bypass_check`. Expected: PASS.
- [ ] **Step 3: Update the baseline report.** Add the "After PR 4" section: points per kind, and `pr_close` / `comment_create` no longer unreached.
- [ ] **Step 4: Commit.** Message: `test(crash): crash sync at every replaced-review comment and close`.

### Task 5: Docs, changelog, playground

**Files:**
- Modify:
  - `docs/src/configuration.md`: name the two kinds in the journal section PR 2 added; storage only, no behaviour.
  - `skills/gg/references/recovery.md:24-43`: the intent and follow-up now live in `pending_remote_changes`; still "do not edit".
  - `skills/gg/references/recovery.md:65-71`: correct the claim that recovery needs the origin record intact, which `sync_intent_with_missing_origin_record_resolves_from_provider` disproves.
  - `CHANGELOG.md`.
  - `scripts/playground/run.sh`.

- [ ] **Step 1: Update the docs.** Make the edits above. `docs/src/commands/{sync,reconcile,land}.md` change only where they name the old config fields.
- [ ] **Step 2: Update the changelog.**
  - Add a `refactor` entry.
  - Add a `fix:` line only if Task 4 found and fixed a non-converging point. State the outcome after a crash.
- [ ] **Step 3: Add the playground scenarios.**
  - `review-replace`: a 3-entry stack, then `gg unstack`, amend the lower stack, and sync the upper one. It checks that the old PR is commented on and closed and the new PR targets the right base.
  - `review-replace-crash-<point>-<phase>`: for `pr_create`, `comment_create` and `pr_close`, each × `before_apply` and `after_apply`, followed by `gg sync`.
  - Branches are `phaseb-*` only.
- [ ] **Step 4: Run the gates.**
  - `cargo test -p gg-cli --test skill_contract --test docs_preview_contract`: PASS.
  - `mdbook build docs`: OK.
- [ ] **Step 5: Commit.** Message: `docs(sync): describe where review creation and follow-ups are journaled`.
- [ ] **Step 6: Run the playground (controller).** Run the scenarios against `mrmans0n/git-gud-playground` with the debug build, and put the results table in the PR body.
