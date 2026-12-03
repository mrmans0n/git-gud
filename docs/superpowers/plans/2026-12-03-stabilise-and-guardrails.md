# Stabilise v0.10.11 and Add Release Guardrails Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Make v0.10.12 at least as usable as v0.10.10 in ordinary use, keep v0.10.11's safety gains, and add CI that fails on undeclared behaviour changes between releases.

**Architecture:** First a differential test target runs scripted flows against a baseline `gg` (v0.10.10, built from the tag) and the candidate, with one stateful fake `gh`/`glab`. Every audit regression starts as a `known-regression` entry. Then four behaviour changes, each turning its entries green and making `land.rs`/`sync.rs` smaller:
- a provider-error classifier
- one marker resolver driven by forge state, exposed through `gg reconcile`
- topology healing in sync and land
- one operation record per invocation

A JSON shape fix and docs close it out.

**Tech Stack:** Rust workspace (`gg-core`, `gg-cli`), git2, clap, serde. Test fakes are Python 3 scripts on `PATH`. CI is GitHub Actions.

**Spec:** `docs/superpowers/specs/2026-12-03-stabilise-and-guardrails-design.md`. Evidence: `.alas/artifacts/hardening-audit.md` and the probe scripts in `.alas/artifacts/probes/`. Both are local and untracked: read them, do not commit them.

## Global Constraints

- **Release:** patch release v0.10.12. On-disk state written by v0.10.10 and v0.10.11 must load, and v0.10.11 markers must be resolvable.
- **Keep (anti-goals):**
  - approval re-check before every merge request
  - merges bound to the validated head SHA
  - never deleting a remote branch that an open review targets
  - never discarding uncommitted changes
  - fail-closed on a *genuinely* ambiguous remote mutation
- **Markers:** no new persisted marker kind. Optional fields on existing markers are allowed.
- **Size:** non-test lines in `crates/gg-core/src/commands/land.rs` and `sync.rs` must go down across the phase. Check with `git diff --stat` per task and report it in the PR body.
- **Pre-commit checklist from `CLAUDE.md`, every task:**
  - `cargo fmt --all`
  - `cargo clippy --all-targets --all-features -- -D warnings`
  - `cargo test --all-features`
  - docs in `docs/src/` and skill references updated in the same commit when behaviour changes
- **Delivery:**
  - One task = one commit = one PR. Use `gg` itself: one stack, `gg sync` per task.
  - Conventional Commit titles.
  - A human approval before any merge. Never self-merge.
- **Differential classes:** `expected-differences` entries have `kind = "intended"` (with `reason`) or `kind = "known-regression"`. A `known-regression` that starts matching fails CI until its entry is deleted.

## Review Focus

1. **Unrecognised provider error text** (other `gh`/`glab` versions, non-English locale). Expected: classified Unknown, never Rejected. Test lives in Task 4.
2. **Forge unreachable while a marker is pending.** Expected:
   - Undetermined keeps the marker and blocks only the stack that owns it.
   - Other stacks still sync and land.
   - The error names `gg reconcile`.

   Test lives in Task 5.
3. **Adoption safety.** A teammate opened a review from a branch with the same name. Expected: the resolver does not adopt a review authored by someone else. Test lives in Task 6.
4. **Linked worktrees.** Markers live in the shared `.git/gg/config.json`, and the interrupted-rebase marker is per-worktree. Expected: `gg reconcile` and stale-marker clearing work from a linked worktree. Test lives in Task 7.
5. **v0.10.11 markers missing the new optional fields.** Expected: they load and resolve by the identity they do have. Test lives in Task 3 (fixtures) and Task 5.

---

### Task 1: Differential harness, shared fake, CI job, process rules

**Files:**
- Create: `crates/gg-cli/tests/differential/main.rs` (test target entry; flows registered here)
- Create: `crates/gg-cli/tests/differential/harness.rs`
- Create: `crates/gg-cli/tests/differential/fake/gh` (Python 3, executable)
- Create: `crates/gg-cli/tests/differential/fake/glab` (Python 3, executable)
- Create: `crates/gg-cli/tests/differential/expected-differences.toml`
- Create: `crates/gg-cli/tests/differential/flows_happy.rs`
- Modify: `crates/gg-cli/Cargo.toml` (`[[test]] name = "differential" path = "tests/differential/main.rs"`; add `toml` to dev-dependencies if absent)
- Modify: `.github/workflows/build.yml` (new `differential` job)
- Modify: `CLAUDE.md` (new "Change Discipline" section)

**Interfaces:**
- Produces:
  - `struct World { root: TempDir, repo: PathBuf, remote: PathBuf, state: PathBuf, home: PathBuf }`
  - `World::new(provider: FakeProvider) -> World`, where `enum FakeProvider { GitHub, GitLab }` creates a bare remote, a clone with `main` pushed, and a `.git/gg/config.json` with `branch_username = "testuser"`.
  - `World::commit(&self, file: &str, msg: &str)`, `World::git(&self, args: &[&str]) -> String`
  - `World::gg(&self, bin: Bin, args: &[&str]) -> Outcome`, where `enum Bin { Baseline, Candidate }`.
  - `struct Outcome { code: i32, stdout: String, stderr: String, json: Option<serde_json::Value> }`
  - `World::forge(&self) -> serde_json::Value` (the fake's `prs.json`) and `World::forge_edit(&self, number: u64, patch: serde_json::Value)`
  - `World::provider_calls(&self) -> Vec<String>` (drains the call log)
  - `fn snapshot(w: &World, o: &Outcome) -> Observed`, where `struct Observed { code: i32, json: Option<Value>, forge: Value, remote_refs: BTreeMap<String,String> }`. JSON is normalised: SHAs become `<sha:N>` by first appearance, timestamps and operation ids are replaced, PR URLs are kept.
  - `fn run_flow(name: &str, flow: fn(&World, Bin) -> Observed)` runs the flow in two fresh `World`s, compares the `Observed` values, then applies `expected-differences.toml`.
  - Baseline binary path comes from env `GG_BASELINE_BIN`. If it is unset, `run_flow` prints `skipped: GG_BASELINE_BIN unset` and returns. The job sets it; local runs may skip.

- [ ] **Step 1: Port the fakes.**
  - Start from `.alas/artifacts/probes/sync-probe/bin/gh` (stateful, keeps `prs.json`, really merges into the bare remote) and `land-probe/glbin/glab.real`.
  - Paths come from env `FAKE_FORGE_STATE` and `FAKE_FORGE_REMOTE`.
  - Every invocation appends `argv` to `$FAKE_FORGE_STATE/log`.
  - Failure injection: `$FAKE_FORGE_STATE/fail.json` maps a subcommand prefix (e.g. `"pr create"`, `"pr merge"`, `"mr merge"`) to `{ "stderr": "...", "code": N, "times": K }`.
  - The fake checks `--author` filters and records `author` on create, using `$FAKE_FORGE_USER` (default `testuser`).
- [ ] **Step 2: Write the harness and one happy flow as the self-test.**

```rust
// flows_happy.rs
#[test] fn diff_first_sync_four_entries() { run_flow("first_sync_four_entries", |w, b| {
    w.gg(b, &["co", "feat"]); for x in ["a","b","c","d"] { w.commit(x, &format!("Add {x}")); }
    let o = w.gg(b, &["sync", "--json"]); snapshot(w, &o) }); }
```

- [ ] **Step 3: Add the remaining happy flows the audit confirmed.** All are expected to match with no entries:
  - `resync_after_amend`, `resync_after_reorder`, `resync_after_gg_drop`
  - `sync_after_land_squash`
  - `land_single`, `land_all_clean`, `land_all_no_clean`
  - `clean_merged_stack`
- [ ] **Step 4: Run locally against a v0.10.10 build.**

Run:
```bash
git worktree add /tmp/gg-base v0.10.10 && (cd /tmp/gg-base && cargo build --release -p gg-cli)
GG_BASELINE_BIN=/tmp/gg-base/target/release/gg cargo test -p gg-cli --test differential
```
Expected: all flows PASS. Any mismatch here is a harness or normalisation bug to fix now, not a regression to record.

- [ ] **Step 5: Add the CI job.**
  - The `differential` job on `ubuntu-latest` and `macos-latest`.
  - It restores a cache keyed `gg-baseline-v0.10.10-${{ runner.os }}`. On a miss, it runs `git worktree add ../base v0.10.10` and `cargo build --release -p gg-cli` there.
  - It exports `GG_BASELINE_BIN` and runs `cargo test -p gg-cli --test differential`.
  - The baseline tag is a single `env: GG_BASELINE_TAG: v0.10.10` at the top of the workflow.
- [ ] **Step 6: Add the "Change Discipline" section to `CLAUDE.md`.** Copy the four rules verbatim from spec W7, plus one more: "Behaviour differences from the baseline release must be listed in `crates/gg-cli/tests/differential/expected-differences.toml` with a reason."
- [ ] **Step 7: Run the pre-commit checklist, then commit.** Message: `test(ci): add differential release harness and change discipline rules`.

---

### Task 2: Record the audit regressions as differential flows

**Files:**
- Create: `crates/gg-cli/tests/differential/flows_regressions.rs`
- Modify: `crates/gg-cli/tests/differential/expected-differences.toml`

**Interfaces:**
- Consumes: Task 1's harness.

Each flow below reproduces one audit row. Port it from the named probe script in `.alas/artifacts/probes/`.

| Flow | Audit row | Probe |
|---|---|---|
| `sync_create_rejected_then_retry` | 1 | `sync-probe/s*.sh` ("Draft pull requests are not supported") |
| `sync_after_git_rebase_drop` | 2 | `sync-probe/s6.sh` P2 |
| `sync_after_git_rebase_fixup` | 2 | `s6.sh` P3 |
| `sync_after_manual_retarget_to_other_branch` | 3 | `s6.sh` P6b |
| `sync_upper_after_unstack_and_amend_lower` | 4 | `sync-probe` unstack script |
| `sync_noop_base_edit_rejected_by_stack` | 5 | fake rejects any `pr edit --base` with "part of a stack" |
| `land_merge_rejected_then_amend_sync_land` | 6 | `land-probe/seq.sh` |
| `land_gitlab_train_request_fails_once` | 7 | `land-probe/gl.sh` |
| `land_all_conflict_then_follow_advice` | 8 | `land-probe` |
| `land_forge_head_has_extra_commit` | 9 | `land-probe` |
| `ls_json_after_plain_rebase_abort` | 10 | `clean-probe` |
| `land_above_draft` | draft | `land-probe` |
| `land_all_without_local_entry_branches` | fresh clone | `land-probe` |
| `land_clean_provider_merged_prefix` | #598 case 4 | issue body |
| `land_recovery_after_unrelated_branch_moved` | #606 | issue body |
| `undo_rows_after_noop_resync_10` | undo history | asserts `undo --list --json` row count after 5 no-op syncs |
| `undo_after_remote_deleting_clean` | partial undo | `clean-probe` |
| `sync_json_shape_on_push_failure` | JSON | fake push failure via the git shim |

- [ ] **Step 1: Write the flows.** Each returns a `snapshot`. Where the flow's point is a later command, the snapshot is taken after the *last* command, so a permanent block shows up as a non-zero `code`.
- [ ] **Step 2: Run against the baseline and record the entries.**

Run: `GG_BASELINE_BIN=... cargo test -p gg-cli --test differential`
Expected: each new flow FAILS with a diff. For every failing flow, add an entry like this:

```toml
[[difference]]
flow = "sync_after_git_rebase_drop"
kind = "known-regression"
audit = "row 2"
```

Kept v0.10.11 behaviours get `kind = "intended"` with a `reason`. These are:
- stop-on-first-failure with exit 1
- approval re-check on `--all`
- refusing to delete a remote branch under an open review

The `intended` entries may restrict the comparison to specific JSON pointers (`fields = ["/sync/entries/1/error"]`) so the rest of the flow still has to match.

- [ ] **Step 3: Re-run.** Expected: all PASS. Then confirm the stale-entry check works: temporarily delete one `known-regression` entry and see that flow fail, then restore it.
- [ ] **Step 4: Run the pre-commit checklist, then commit.** Message: `test(ci): record v0.10.11 regressions as differential flows`.

---

### Task 3: State compatibility fixtures, release-profile smoke, CI gaps

**Files:**
- Create: `crates/gg-cli/tests/differential/fixtures/{v0.10.10,v0.10.11}/<case>/gg/` (copied `.git/gg` trees: `config.json`, `operations/*.json`)
- Create: `crates/gg-cli/tests/differential/flows_compat.rs`
- Modify: `.github/workflows/build.yml`

**Interfaces:**
- Produces: `World::install_gg_state(&self, fixture: &str)`. It copies a fixture tree into `.git/gg/` and rewrites the SHAs listed in `fixture.toml` to the world's real commits.

- [ ] **Step 1: Generate fixtures with the released binaries.** Keep the generating script at `fixtures/generate.sh` so they can be regenerated. Cases:
  - `v0.10.10/synced-stack`
  - `v0.10.10/mid-rebase-conflict`
  - `v0.10.11/pending-review-creation-intent`
  - `v0.10.11/direct-merge-attempt` (one variant without `source_oid`)
  - `v0.10.11/gitlab-queue-attempt` (one variant without `source_branch`)
  - `v0.10.11/land-maintenance`
  - `v0.10.11/pending-remote-deletion`
- [ ] **Step 2: Write candidate-only tests** (no baseline comparison):
  - `compat_<case>_loads_and_ls_json_succeeds`
  - `compat_<case>_sync_completes`
  - `compat_<case>_land_completes_or_names_reconcile`

  The last asserts `code == 0` or that `stderr` contains `gg reconcile`. Today some fail; mark those with `#[ignore = "fixed in Task N"]` naming the task that fixes them.
- [ ] **Step 3: CI changes in `build.yml`.**
  - Add `macos-latest` to the `test` job matrix.
  - Add a `release-smoke` step to the differential job that runs the same test target with the candidate built `--release` (`GG_CANDIDATE_BIN` overrides `CARGO_BIN_EXE_gg` in `harness.rs`).
  - Remove `"**.md"` from `paths-ignore`, and add a separate `skill-contract` job running `cargo test -p gg-cli --test skill_contract` for any `skills/**` or `docs/**` change.
- [ ] **Step 4: Run the pre-commit checklist, then commit.** Message: `ci: add state compatibility fixtures, macOS and release-profile checks`.

---

### Task 4: Classify provider mutation failures (spec W1)

**Files:**
- Create: `crates/gg-core/src/provider_error.rs`
- Modify: `crates/gg-core/src/lib.rs`, `crates/gg-core/src/error.rs`
- Modify: `crates/gg-core/src/gh.rs` (`create_pr`, `update_pr_base`, `update_pr_description`, `update_pr_title`, `merge_pr`, `close_pr`, `mark_ready_for_review`, `convert_pr_to_draft`)
- Modify: `crates/gg-core/src/glab.rs` (`create_mr`, `update_mr_target`, `update_mr_description`, `update_mr_title`, `merge_mr`, `add_to_merge_train`, `close_mr`, auto-merge and pipeline-start calls)
- Modify: the call sites in `land.rs`, `sync.rs` and `clean.rs` that map provider errors to `GgError::RemoteMutationUncertain`
- Test: unit tests in `provider_error.rs`; `crates/gg-cli/tests/integration_tests/sync.rs`, `land.rs`

**Interfaces:**
- Produces:
  - `pub enum MutationFailure { Rejected, Unknown }`
  - `pub fn classify_mutation_failure(provider: Provider, status: Option<i32>, stderr: &str) -> MutationFailure`. `status == None` means killed or timed out.
  - `GgError::ProviderRejected { action: String, message: String }`. Display: `"{action} was rejected by the provider: {message}"`.
  - Every mutating `gh`/`glab` fn returns `ProviderRejected` when the classifier says Rejected, and the existing `GgError::Other(..)` otherwise.
  - `pub fn is_not_applied(e: &GgError) -> bool` (true only for `ProviderRejected`).

- [ ] **Step 1: Write the failing unit tests.**

```rust
#[test] fn gh_validation_failure_is_rejected() { assert_eq!(classify_mutation_failure(Provider::GitHub, Some(1),
  "GraphQL: Draft pull requests are not supported in this repository. (createPullRequest)"), MutationFailure::Rejected); }
#[test] fn gh_required_check_is_rejected() { /* "Required status check \"ci\" is expected" */ }
#[test] fn gh_http_422_is_rejected() { /* "HTTP 422: Validation Failed" */ }
#[test] fn gh_stacked_base_edit_is_rejected() { /* "Cannot change the base branch because the pull request is part of a stack" */ }
#[test] fn glab_merge_405_is_rejected() { /* "405 Method Not Allowed" */ }
#[test] fn glab_train_422_is_rejected() { /* "422" + "merge train" */ }
#[test] fn killed_is_unknown() { assert_eq!(classify_mutation_failure(Provider::GitHub, None, ""), MutationFailure::Unknown); }
#[test] fn http_5xx_is_unknown() { /* "HTTP 502: Bad Gateway" */ }
#[test] fn transport_error_is_unknown() { /* "dial tcp: lookup api.github.com: no such host", "TLS handshake timeout" */ }
#[test] fn empty_stderr_nonzero_is_unknown() { /* Some(1), "" */ }
#[test] fn unrecognised_text_is_unknown() { /* "Fehler: Anfrage abgelehnt" */ }   // Review Focus 1
```

- [ ] **Step 2: Run them and see them fail.** Run: `cargo test -p gg-core provider_error`. Expected: compile error, because the module does not exist yet.
- [ ] **Step 3: Implement the classifier and the error variant.**
  - Rejected requires a positive match on an HTTP 4xx code (`HTTP 4\d\d`, GitLab `\b4\d\d\b` with a status word), `GraphQL:`, `Validation Failed`, `not mergeable`, `Required status check`, or `part of a stack`.
  - Everything else is Unknown.
  - Wire it into the `gh.rs`/`glab.rs` mutators listed above through one private helper per module: `fn mutation_error(action: &str, output: &std::process::Output) -> GgError`.
- [ ] **Step 4: Change the call sites so a rejected mutation is "not applied".**
  - Where land, sync or clean today write or keep an attempt marker and return `RemoteMutationUncertain` after a provider error, check `is_not_applied(&e)` first.
  - If true: remove the marker (`review_creation_intents` entry, `direct_merge_attempt`, `gitlab_landing_attempt`, `gitlab_merge_train_queue_attempt`) in the same `Config::save` that finalises the operation as failed, then return `e`.
  - Do not touch the Unknown path in this task; Task 5 changes it.
- [ ] **Step 5: Write the integration tests.**
  - `sync.rs`: `test_sync_create_rejected_leaves_no_intent_and_next_sync_creates`. The fake rejects `pr create` once. The first sync exits non-zero with "rejected by the provider". `config.json` has no `review_creation_intents`. A second sync exits 0 and creates the PR.
  - `land.rs`: `test_land_merge_rejected_leaves_no_attempt_and_land_after_amend_sync_works`.
  - `land.rs`: `test_land_gitlab_train_request_rejected_then_rerun_queues`.
- [ ] **Step 6: Run them, then the differential target.**
  - Run: `cargo test --all-features` and the differential target.
  - Expected: PASS, and the differential job flags `sync_create_rejected_then_retry`, `land_merge_rejected_then_amend_sync_land` and `land_gitlab_train_request_fails_once` as now matching.
  - Delete those three `known-regression` entries (and any `intended` entry made obsolete); re-run to green.
- [ ] **Step 7: Update the docs.** `docs/src/commands/land.md` and `sync.md`: replace "Remote mutation outcome is uncertain… do not retry" guidance for rejections. Update `skills/gg/references/recovery.md`: a rejection is safe to retry after fixing its cause.
- [ ] **Step 8: Run the pre-commit checklist, then commit.** Message: `fix(provider): treat explicit provider rejections as not applied`.

---

### Task 5: One marker resolver for land (spec W2, land side)

**Files:**
- Create: `crates/gg-core/src/recovery.rs`
- Modify: `crates/gg-core/src/lib.rs`, `crates/gg-core/src/config.rs` (optional fields only)
- Modify: `crates/gg-core/src/commands/land.rs`. Delete the three startup recovery routines (direct merge around `:2933-2990`, merge train and auto-merge around `:3818-3938`) and the identity checks at `:948-972`, `:1003`, `:2976`. Replace them with calls into `recovery`. Scope `land_maintenance` local-rebase recovery to the branches it rewrote plus `HEAD` (#606).
- Test: unit tests in `recovery.rs`; `crates/gg-cli/tests/integration_tests/land.rs`

**Interfaces:**
- Consumes: `is_not_applied` (Task 4).
- Produces:
  - `pub enum Resolution { Completed, NotApplied, Undetermined(String) }`
  - `pub enum MarkerKind { ReviewCreation, DirectMerge, GitLabLanding, GitLabTrainQueue, ReplacementFollowup, LandMaintenance, RemoteDeletion }`
  - `pub struct PendingMarker { pub stack: String, pub kind: MarkerKind, pub key: String, pub review: Option<u64>, pub summary: String }`
  - `pub fn list_markers(config: &Config) -> Vec<PendingMarker>`
  - `pub fn resolve(repo: &Repository, config: &mut Config, provider: &Provider, marker: &PendingMarker) -> Result<Resolution>`. On Completed it finishes bookkeeping; on NotApplied it removes the marker. Neither saves config: the caller saves once.
  - `pub fn resolve_stack(repo, config: &mut Config, provider, stack: &str) -> Result<Vec<(PendingMarker, Resolution)>>`
  - `pub fn undetermined_error(stack: &str, items: &[(PendingMarker, String)]) -> GgError`. The message lists each marker and ends with: ``Run `gg reconcile --dry-run` to inspect, or `gg reconcile --discard-pending` to abandon them.``
  - Identity rule: a marker matches the forge by review number, plus the forge head SHA when the marker has one. Local branch tips and stack membership are not compared.

- [ ] **Step 1: Write the failing unit tests** (the provider is faked through the existing `PATH` fake pattern used in `land.rs` unit tests):
  - `direct_merge_marker_resolves_completed_when_forge_merged_at_head`
  - `direct_merge_marker_resolves_not_applied_when_open_and_head_matches`
  - `direct_merge_marker_resolves_not_applied_when_open_and_head_moved`: the user amended and synced; the old attempt is moot.
  - `gitlab_queue_marker_asks_forge`: queued → Completed; open, not queued → NotApplied.
  - `marker_without_optional_fields_resolves_by_number` (Review Focus 5)
  - `forge_unreachable_is_undetermined_and_marker_kept` (Review Focus 2)
- [ ] **Step 2: Run them and see them fail.** Run: `cargo test -p gg-core recovery`. Expected: compile error.
- [ ] **Step 3: Implement `recovery.rs`** for `DirectMerge`, `GitLabLanding`, `GitLabTrainQueue` and `LandMaintenance`. Leave `ReviewCreation`, `ReplacementFollowup` and `RemoteDeletion` returning `Undetermined("not handled yet")`; Task 6 fills them in.
  - `LandMaintenance`: a pending retarget is Completed if the forge base already equals `target_base`, otherwise the retarget is redone.
  - A pending push is Completed if the remote ref equals `pushed_oid`, otherwise it is redone with the recorded `previous_oid` as lease.
  - A pending local rebase compares only `branch` and `HEAD` against `previous_oid`/`rebased_oid`.
- [ ] **Step 4: Wire it into `gg land` startup.**
  - Call `resolve_stack` for the current stack, save config once, and return `undetermined_error` when anything is Undetermined.
  - Remove the replaced routines. Where the old code told the user to edit config, it now goes through `undetermined_error`.
  - Also replace the Unknown path from Task 4 Step 4: after an Unknown mutation failure, call `resolve` once for that marker before returning.
- [ ] **Step 5: Write the integration tests in `land.rs`:**
  - `test_land_forge_head_extra_commit_completes_after_merge`: the fake adds a commit to the PR head. Land merges and exits 0. A rerun is a no-op.
  - `test_land_recovery_ignores_unrelated_branch_move` (#606)
  - `test_land_pending_marker_on_other_stack_does_not_block` (Review Focus 2)
  - `test_land_undetermined_names_reconcile`: the fake `gh pr view` fails with a transport error; stderr contains `gg reconcile`.
- [ ] **Step 6: Run the full suite and the differential target.** Remove the `known-regression` entries that now match: rows 6–9 and #606. Expected: PASS. Fix or update pre-existing `land.rs` tests that asserted the removed errors. List each changed expectation in the PR body (Change Discipline rule).
- [ ] **Step 7: Update the docs.** `docs/src/commands/land.md`: the recovery section, and the requeue wording at `:296` corrected to the real outcome. `skills/gg/references/recovery.md`.
- [ ] **Step 8: Run the pre-commit checklist, then commit.** Message: `fix(land): resolve pending land markers from provider state`.

---

### Task 6: Resolver for sync markers (spec W2, sync side)

**Files:**
- Modify: `crates/gg-core/src/recovery.rs`, `crates/gg-core/src/config.rs` (optional `head_sha: Option<String>` on `ReviewCreationIntent`)
- Modify: `crates/gg-core/src/commands/sync.rs`. Replace `select_recoverable_review` (`:572-595`) and the startup checks for intents and replacement follow-ups with `recovery::resolve_stack`.
- Modify: `crates/gg-core/src/commands/clean.rs`. Pending deletions go through `resolve`.
- Modify: `crates/gg-core/src/gh.rs`, `glab.rs`. Add `list_open_reviews_by_head(branch) -> Result<Vec<ReviewSummary>>` with `ReviewSummary { number, url, base, head_sha, author }`.
- Test: unit tests in `recovery.rs`; `crates/gg-cli/tests/integration_tests/sync.rs`, `clean.rs`

**Interfaces:**
- Consumes: Task 5's `resolve`, `resolve_stack`, `undetermined_error`.
- Produces:
  - `Provider::list_open_reviews_by_head(&self, branch: &str) -> Result<Vec<ReviewSummary>>`
  - `ReviewCreation` rule: candidates are open reviews whose head and base match the intent and whose `author == provider.whoami()`; if `head_sha` is recorded, the review's head must equal it. 1 match → Completed (adopt into `mrs`), 0 → NotApplied, more than 1 → Undetermined.

- [ ] **Step 1: Write the failing unit tests:**
  - `review_creation_adopts_single_matching_review`
  - `review_creation_none_found_is_not_applied`
  - `review_creation_ignores_review_by_other_author` (Review Focus 3)
  - `review_creation_two_matches_is_undetermined`
  - `replacement_followup_resolves_from_forge`
  - `remote_deletion_completed_when_branch_absent`
- [ ] **Step 2: Run them and see them fail.**
- [ ] **Step 3: Implement the rules, and write `head_sha` when sync records a new intent.**
- [ ] **Step 4: Wire `resolve_stack` into sync and clean startup.** Delete the replaced code.
- [ ] **Step 5: Write the integration tests:**
  - `sync.rs`: `test_sync_create_lost_response_adopts_created_pr`. The fake creates the PR, then exits killed. The next sync maps it, with no duplicate.
  - `sync.rs`: `test_sync_create_teammate_pr_same_branch_not_adopted`
  - `clean.rs`: `test_clean_retries_pending_deletion_after_resolve`
- [ ] **Step 6: Run the full suite and the differential target.** Delete newly matching entries. Expected: PASS.
- [ ] **Step 7: Run the pre-commit checklist, then commit.** Message: `fix(sync): resolve pending review markers from provider state`.

---

### Task 7: `gg reconcile` marker handling and stale rebase marker

**Files:**
- Modify: `crates/gg-core/src/commands/reconcile.rs` (`ReconcileOptions` gains `discard_pending: bool` and `json: bool`)
- Modify: `crates/gg-cli/src/main.rs` (`Reconcile { dry_run, yes, discard_pending, json }`)
- Modify: `crates/gg-core/src/operations.rs`: `interrupted_rebase_operation` treats "marker present, no rebase in progress" as stale and clears it.
- Modify: every error message containing "remove the marker manually" or "inspect … config.json" (`grep -rn "manually" crates/gg-core/src`) so it names `gg reconcile`.
- Modify: `crates/gg-core/src/output.rs` (`ReconcileResponse`)
- Test: `crates/gg-cli/tests/integration_tests/reconcile.rs`, `ls.rs`, `continue_flow.rs`, `worktree.rs`

**Interfaces:**
- Consumes: `recovery::list_markers` and `resolve`.
- Produces:
  - `gg reconcile --dry-run [--json]` lists `{stack, kind, key, review, resolution}` for every marker without changing anything.
  - `gg reconcile` applies Completed/NotApplied.
  - `gg reconcile --discard-pending` additionally removes Undetermined markers, printing each one first. With `--json` it requires `--yes`.
  - `pub struct ReconcileResponse { version: u32, markers: Vec<ReconcileMarkerOutput>, ... }` (existing fields kept)

- [ ] **Step 1: Write the failing tests:**
  - `test_reconcile_dry_run_lists_pending_markers_without_changes`
  - `test_reconcile_resolves_not_applied_marker`
  - `test_reconcile_discard_pending_removes_undetermined_and_prints_it`
  - `test_reconcile_discard_pending_json_requires_yes`
  - `test_ls_json_clears_stale_rebase_marker_after_plain_git_abort`. Stderr says the marker was cleared; v0.10.10 behaviour.
  - `test_continue_and_abort_clear_stale_marker`
  - `test_reconcile_from_linked_worktree` (Review Focus 4)
- [ ] **Step 2: Run them and see them fail.** Run: `cargo test -p gg-cli --test integration_tests reconcile ls continue_flow worktree`.
- [ ] **Step 3: Implement.** The stale check: the marker file exists and neither `rebase-merge` nor `rebase-apply` exists in this worktree's git dir. Keep the fail-closed path when a rebase *is* in progress and the evidence disagrees.
- [ ] **Step 4: Run the full suite and the differential target.** Delete the matching row 10 entry; un-ignore the Task 3 compat tests that now pass.
- [ ] **Step 5: Update the docs.**
  - `docs/src/commands/reconcile.md`: what reconcile does with leftover markers, plus examples.
  - `continue-abort.md` and `ls.md`.
  - `skills/gg/references/recovery.md`: replace "Do not delete it" with the reconcile route. This is an agent-decision change, so the skill update is required.
- [ ] **Step 6: Run the pre-commit checklist, then commit.** Message: `feat(reconcile): inspect, resolve and discard pending recovery markers`.

---

### Task 8: Sync heals unexpected review targets (spec W3, sync side)

**Files:**
- Modify: `crates/gg-core/src/commands/sync.rs`
  - `expected_current_target_branches` (`:906-1010`) and `migrated_review_topology_matches` (`:3690-3778`) collapse into one check: the source branch must equal the entry branch, and the target is free.
  - The edit block around `:2690-2745` sends base, body and title edits only when the fresh read differs.
- Test: `crates/gg-cli/tests/integration_tests/sync.rs`, `github_stacks.rs`, `unstack.rs`

**Interfaces:**
- Produces: `fn review_source_is_ours(info: &PrInfo, entry_branch: &str) -> bool`, which replaces both functions. A review whose target differs from the computed base is retargeted and reported with `action: "retargeted"`.

- [ ] **Step 1: Before writing code, review open PR #590** (`gh pr view 590`, `gh pr diff 590`).
  - If its no-op-edit change applies cleanly on top of Tasks 4–7, cherry-pick it as the first commit of this task with the author preserved (`git cherry-pick`, keep `Author:`).
  - Otherwise reimplement it and add `Co-authored-by:` for its author.
  - Either way, comment on #590 linking the PR.
- [ ] **Step 2: Write the failing tests:**
  - `test_sync_after_git_rebase_drop_retargets_successor`
  - `test_sync_after_git_rebase_fixup_retargets_successor`
  - `test_sync_heals_manual_retarget_to_other_branch`
  - `test_sync_upper_stack_after_unstack_and_lower_amend`
  - `test_sync_refuses_when_review_source_branch_is_not_ours`: this refusal is kept.
  - `test_sync_noop_resync_sends_no_edits` asserts `provider_calls()` contains no `pr edit`.
  - `github_stacks.rs`: `test_resync_linked_stack_does_not_edit_base`
- [ ] **Step 3: Run them and see them fail.**
- [ ] **Step 4: Implement.** Remove the replaced allowlist code and any now-unused deletion-intent lookups it needed.
- [ ] **Step 5: Run the full suite and the differential target.** Delete the entries for rows 2–5. Expected: PASS. List the changed pre-existing expectations in the PR body.
- [ ] **Step 6: Update the docs.** `docs/src/commands/sync.md` (healing behaviour, "edits only when changed") and `CHANGELOG.md`.
- [ ] **Step 7: Run the pre-commit checklist, then commit.** Message: `fix(sync): retarget reviews with unexpected targets and skip no-op edits`.

---

### Task 9: Land handles drafts, missing local branches, provider-merged prefix (spec W3, land side)

**Files:**
- Modify: `crates/gg-core/src/commands/land.rs`
  - the draft refusal at `:470-472`
  - the local-branch lookup at `:605-609`, which falls back to `refs/remotes/<remote>/<branch>` and creates the local branch from it
  - the `--clean` path, which routes provider-merged prefixes through the same completion path as `--no-clean`
- Test: `crates/gg-cli/tests/integration_tests/land.rs`

**Interfaces:**
- Consumes: Task 5's completion path.

- [ ] **Step 1: Write the failing tests:**
  - `test_land_retargets_draft_downstream_pr`
  - `test_land_all_without_local_entry_branches`
  - `test_land_clean_with_provider_merged_prefix` (#598 case 4)
- [ ] **Step 2: Run them and see them fail.**
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run the full suite and the differential target.** Delete the matching entries. Comment on #598 that case 4 is fixed and cases 1–3 move to Phase B.
- [ ] **Step 5: Run the pre-commit checklist, then commit.** Message: `fix(land): retarget drafts, recover missing entry branches, clean provider-merged prefixes`.

---

### Task 10: One operation record per invocation; schema versions (spec W4)

**Files:**
- Modify: `crates/gg-core/src/operations.rs`
  - `OperationRecord` gains `#[serde(default)] checkpoints: Vec<Checkpoint>`.
  - `prune_to_cap` counts records. Records are invocations from now on.
  - The deletion-evidence prune exemption (`:391-490`) now applies only while a pending deletion in config cites the record.
  - Plain-undo target selection (`:1321-1331`) treats a record with `touched_remote` in any checkpoint as not locally undoable.
  - `SCHEMA_VERSION` goes to 3.
- Modify: `crates/gg-core/src/commands/sync.rs`. `SyncSegment` (`:41-125`) becomes a checkpoint writer on one record.
- Modify: `crates/gg-core/src/commands/land.rs` and `clean.rs`, which write segments the same way.
- Modify: `crates/gg-core/src/config.rs`. `Config` gains `#[serde(default)] schema_version: u32`; the current value is `CONFIG_SCHEMA_VERSION = 2`, and missing means 1.
- Test: unit tests in `operations.rs` and `config.rs`; `crates/gg-cli/tests/integration_tests/undo.rs`, `clean.rs`

**Interfaces:**
- Produces:
  - `pub struct Checkpoint { pub label: String, pub refs_after: Vec<RefSnapshot>, pub remote_effects: Vec<RemoteEffect>, pub touched_remote: bool, pub created_at_ms: u64 }`
  - `OperationGuard::checkpoint(&mut self, label: &str) -> Result<()>` replaces finishing one segment record and opening the next.
  - `GgError::NewerSchema { file: String, found: u32, supported: u32 }`. Display: `"{file} was written by a newer gg (schema {found}, this gg supports {supported}). Upgrade gg to modify this repository."`
  - `Config::save` and `OperationStore::save` return `NewerSchema` when the on-disk version is greater than supported. `Config::load` never refuses, so read-only commands still work.

- [ ] **Step 1: Write the failing tests:**
  - `undo.rs`: `test_noop_resync_of_ten_entries_writes_one_record`
  - `undo.rs`: `test_undo_after_remote_deleting_clean_refuses_whole_invocation`
  - `operations.rs`: `deletion_evidence_pruned_when_no_pending_deletion_cites_it`
  - `operations.rs`: `v0_10_11_segment_records_still_list_and_undo` (uses Task 3 fixtures)
  - `config.rs`: `save_refuses_newer_config_schema` and `load_accepts_newer_config_schema`
  - `config.rs`: `missing_schema_version_is_one_and_upgrades_on_save`
- [ ] **Step 2: Run them and see them fail.**
- [ ] **Step 3: Implement.** Records already on disk keep their shape; only new invocations use checkpoints.
- [ ] **Step 4: Run the full suite and the differential target.** Delete the matching `undo_*` entries. Check `gg co` timing in a repo with 2,400 seeded records: it should be under 0.2s on a debug build (audit baseline 0.08s fresh, 0.8s seeded).
- [ ] **Step 5: Update the docs.** `docs/src/commands/undo.md` (one row per command; remote-touching commands are not locally undoable as a whole) and `docs/src/configuration.md` (schema version and newer-binary refusal).
- [ ] **Step 6: Run the pre-commit checklist, then commit.** Message: `fix(operations): record one operation per command and version on-disk state`.

---

### Task 11: One JSON error shape and docs (spec W5)

**Files:**
- Modify: `crates/gg-core/src/output.rs`. Add `SyncResponse.error: Option<String>` and `LandResponse.error: Option<String>` at the top level of the command object if absent.
- Modify: `crates/gg-core/src/commands/sync.rs` and `land.rs`. On a mid-run failure with `--json`, print the command object with the entries completed so far plus `error`, then exit 1. With `--jsonl`, emit a final `summary` event before exiting. Every `return Err(e)` reachable after output starts goes through one `fn fail_with_partial_output(...)` per command.
- Modify: the `pr_updated` emission around `sync.rs:2775`. Granular events are emitted only for edits actually sent, and the aggregate `updated` event is always emitted.
- Modify: `docs/src/commands/sync.md`, `land.md`, `ls.md`, `skills/gg/references/syncing-and-reviews.md` (`:107`)
- Test: `crates/gg-cli/tests/integration_tests/sync.rs`, `land.rs`, `crates/gg-cli/tests/skill_contract.rs` if it pins JSON names

**Interfaces:**
- Produces: the documented shape `{"version":1,"sync":{...,"entries":[...],"error":"..."}}` with exit 1, and the same under `"land"`. `{"version":1,"error":...}` without a command object remains only for failures before the command starts (repo not found, lock held).

- [ ] **Step 1: Write the failing tests:**
  - `test_sync_json_push_failure_keeps_sync_object_with_completed_entries`
  - `test_sync_jsonl_failure_emits_summary`
  - `test_land_json_mid_loop_failure_keeps_land_object_with_landed_entries`
  - `test_sync_jsonl_pr_updated_aggregate_always_present`
- [ ] **Step 2: Run them and see them fail.**
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run the full suite and the differential target.** Update the `intended` entry for stop-on-first-failure so it pins only `/sync/error` and the exit code; the remaining JSON must now match the baseline's entries.
- [ ] **Step 5: Update the docs and skill reference listed above.**
- [ ] **Step 6: Run the pre-commit checklist, then commit.** Message: `fix(output): keep command objects and summaries on JSON failures`.

---

### Task 12: Phase A completion check

**Files:**
- Modify: `CHANGELOG.md` (unreleased section)
- Modify: `crates/gg-cli/tests/differential/expected-differences.toml`, which should hold only `intended` entries

- [ ] **Step 1:** `grep -c 'known-regression' crates/gg-cli/tests/differential/expected-differences.toml`. Expected: `0`.
- [ ] **Step 2:** `grep -rn '#\[ignore = "fixed in Task' crates/gg-cli/tests`. Expected: no output.
- [ ] **Step 3:** `git diff --stat v0.10.11 -- crates/gg-core/src/commands/land.rs crates/gg-core/src/commands/sync.rs`. Expected: net deletions in non-test code. Report the numbers.
- [ ] **Step 4:** Run the full checklist, the differential target (debug and `--release`) and `mdbook build docs`. Expected: all PASS.
- [ ] **Step 5: Commit.** Message: `chore: close phase A stabilisation`. Leave tagging and releasing to the owner.
