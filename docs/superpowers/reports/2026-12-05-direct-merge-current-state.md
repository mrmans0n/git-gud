# PR5 current state: direct merge (spec §8 item 4)

Repo: `/Users/nacho/.alas/.worktrees/git-gud/nacho-harden-audit` at 934f0e0 (`nacho/direct-merge-journal` = origin/main, after PR 4 #621). All paths are relative to the repo root; every line number is fresh at 934f0e0.

## 0. Scope and the item 4 / item 5 boundary

`gg land` picks one landing request per entry in the landing loop (land.rs):

| condition (checked in this order) | request | owner |
|---|---|---|
| GitLab and `!squash` | `execute_squash_segment` (`mr_squash`, `gitlab_landing_attempt` action `squash_disable`), land.rs:5002-5020. It runs **before** any of the three rows below, including the direct merge. | item 5 |
| `merge_trains_enabled` (land.rs:4153, from `get_project_merge_settings`; GitHub is always false) | pipeline (`mr_pipeline`) + `train_add`, land.rs:5022-5334 | item 5 |
| `auto_merge_on_land` (GitLab only, land.rs:4092-4093) | `auto_merge` (`gitlab_landing_attempt` action `queue_auto_merge`), land.rs:5335-5476 | item 5 |
| otherwise | **direct merge**: `provider.merge_pr(...)`, land.rs:5478-5640 | **item 4** |

- Inside the direct merge, the GitHub native-stack path (async REST merge, #617 / 6303658) is part of item 4. It lives inside `gh::merge_pr` behind the same change point.
- GitHub's merge queue (`enqueued`) and GitHub auto-merge (`autoMergeRequest`) have no item-5 owner (item 5 is GitLab only), so they belong to item 4. gg never *requests* GitHub auto-merge; it only reads it.

## 1. Call sites and provider methods

### 1a. The one call site

`provider.merge_pr(pr_num, squash, false, merge_admin, &landing_identity.head_sha)` is at land.rs:5536-5542. `rg '\.merge_pr\(|gh::merge_pr|glab::merge_mr'` finds no other caller. Nothing in sync, clean, github_stacks.rs or the MCP crate merges.

Sequence in the direct-merge arm (land.rs:5478-5590):
1. `admin` warning (5479-5481).
2. `pr_url = provider.get_pr_info(pr_num).url` (5482-5485). This is one extra full read, swallowed on error.
3. `merge_admin = admin && !(structured && GitLab)` (5486).
4. Then, inside the `merge_result` closure (5487-5590):
   1. GitLab: `glab::validate_mr_before_landing(pr_num, base)` (5489-5491; glab.rs:1018-1025 reads `projects/:id/merge_requests/N` and requires opened, not draft, and target = base).
   2. `verify_landing_identity` (land.rs:2222-2242; re-runs `capture_landing_identity` 2164-2218, which is one `get_pr_info` on GitHub or one `validate_mr_before_landing` on GitLab) and requires the same head SHA.
   3. `require_fresh_approval` (2331-2353; skipped for GitHub `--admin`).
   4. `finish_land_segment` closes the previous segment (5497-5503).
   5. Build `DirectMergeAttempt{provider, number, url, source_branch, head_sha, target_branch, operation_id: ""}` (5504-5512). Then `merge_args = args + direct_merge_args(&attempt)` and `begin_land_segment(merge_args)` (5513-5514). The operation id goes into the attempt (5519).
   6. `arm_direct_merge_attempt` (5520-5527): barrier, then marker; see §3.
   7. `LandingMutation::new(..., "direct merge", op, "the direct-merge attempt marker remains authoritative", "`gg land` reads the provider state before it would merge again")` (5528-5535).
   8. `provider.merge_pr(...)` (5536-5542).
      - **Ok** → `record_merged_effect_durable(PrMerged{number,url})` into the live segment (5543-5557, fn 2403-2430). A failure there is mapped to `remote_success_checkpoint_failed("PrMerged effect")`. Then it returns `Ok(Some(operation_id))`. **The marker is NOT cleared here, and the segment is NOT finalized.**
      - **Err** → `config.save` + `finish_land_segment` (5560-5568; this commits the segment with `touched_remote=true` and no effect). Then `mutation.combine(config, Err, finalization, forget = clear_direct_merge_attempt, resolve = resolve_after_unknown(DirectMerge), completed = || None)` (5569-5588).
5. `match merge_result` (5591-5640):
   - `Ok(op)` → `complete_merged_entry(..., expected_operation_id = op.as_deref(), ...)` (5594-5612). An `Ok(None)` (completed by the in-run re-read) takes the "already merged" authority path.
   - `Err(DurabilityCheckpoint | RemoteMutationUncertain)` → `return Err` (5617-5618).
   - Any other `Err` → `finish_land_segment_after_error`, a landed entry with `action: "error"`, `land_error`, then break (5619-5640).

### 1b. Provider methods

| layer | signature | what it sends |
|---|---|---|
| provider.rs:427-445 | `pub fn merge_pr(&self, number: u64, squash: bool, delete_branch: bool, admin: bool, expected_head: &str) -> Result<()>` | Dispatches by provider. GitLab warns "⚠ --admin is not supported on GitLab; ignoring flag" (439) and drops `admin`. |
| gh.rs:542-586 | `pub fn merge_pr(pr_number, squash, delete_branch, admin, expected_head) -> Result<()>` | `gh pr merge N --match-head-commit <sha> (--squash|--merge) [--delete-branch] [--admin]`, wrapped in `change_point::run("pr_merge", "#N")` (572). A non-zero exit whose stderr contains `STACKED_MERGE_REJECTION` (590: "must be merged using the asynchronous merge REST API") falls through to `merge_pr_async` **inside the same change point** (577-580). Any other failure goes to `mutation_error` (classified, see provider_error.rs:20-50). |
| gh.rs:625-659 | `fn merge_pr_async(pr_number, squash, admin, expected_head) -> Result<()>` | `gh api -X PUT repos/{owner}/{repo}/pulls/N/merge-async -f sha=<head> -f merge_method=squash|merge [-F bypass_rules=true]`, then `follow_merge_async`. |
| glab.rs:616-640 | `pub fn merge_mr(mr_number, squash, delete_branch, expected_head) -> Result<()>` | `glab mr merge N --yes --sha <head> [--squash] [--remove-source-branch]`, wrapped in `change_point::run("pr_merge", "#N")` (634). Failure goes to `mutation_error`. |

`delete_branch` is always `false` from land; branch deletion goes through the journal (PR 2).

### 1c. GitHub native stacks / async merge (gh.rs:588-758)

- **Detection.** `native_stack` is computed once per land (land.rs:4257-4264). It is true for GitHub with `stacks_integration != Off`, when the first open entry's PR is listed by `github_stacks::pr_in_native_stack` (github_stacks.rs:588-597, `GET repos/{o}/{r}/stacks?pull_request=N`). It is used only for the restack wait (land.rs:4987-4995, `wait_for_native_restack_of` 1365) and to skip retarget/rebase in `complete_merged_entry` (1233). **The merge call does not use it.** `gh::merge_pr` always tries the sync merge first and falls back on GitHub's refusal text.
- **Async request.** A `PUT .../merge-async` sends `sha` (the head binding) and `merge_method`.
  - `merge_async_accepted` (671-678) takes the response on success, or on a non-zero exit **only** when stderr has "HTTP 409" and the body has `details.uuid`. That adopts the request GitHub already holds; the body shape was observed live on playground PR #814 (doc 661-670).
  - Anything else goes to `mutation_error`.
- **Polling.** `follow_merge_async` (684-715) polls `GET .../merge-async/<uuid>` up to `MERGE_ASYNC_POLLS = 45` times, every 2 s (593-595). The debug override `GG_TEST_MERGE_ASYNC_POLLS` also zeroes the delay (741-758). A failed status read keeps the previous state.
- **States** (`merge_async_settled` 720-739):

  | state | result |
  |---|---|
  | `merged` | Ok |
  | `enqueued` | `Err(GgError::MergeQueued(n))` (error.rs:126-131) |
  | `failed` | `Err(ProviderRejected{action, message: details.message})` |
  | anything else | still pending |
  | still pending after the budget | `Err(GgError::MergeStillPending(n))` (error.rs:117-123) |

  `MergeQueued` and `MergeStillPending` are **not** rejections: `is_not_applied` only matches `ProviderRejected` (provider_error.rs:143-145).
- **Persisted state.** **Nothing async-specific is persisted.** The uuid exists only in memory during the poll loop. `DirectMergeAttempt` has no uuid field. A rerun relies on GitHub answering the second PUT with 409 + the pending uuid. The PR3 plan deferred this explicitly: "recording a pending GitHub async-merge uuid (direct-merge PR, it extends `direct_merge_attempt`)" (docs/superpowers/plans/2026-12-04-remote-change-journal-pr3-land-maintenance.md:38).
- **Multiple PRs.** GitHub merges every open PR *below* the target in a native stack along with it. Land only merges a PR whose base is the stack base, so in practice it merges one PR (doc gh.rs:614-617). The fake models this (`fake/gh` 262-277; self-test `fake_native_merge_async_merges_the_open_prs_below`, flows_regressions.rs:1225).
- **In-run handling** after `MergeQueued` / `MergeStillPending`: the error is not a rejection, so `combine` runs `resolve_after_unknown`, then `resolve_direct_merge`. The PR is open at the same head and `auto_merge` is false, so the result is **NotApplied** and the marker is cleared. `unknown_outcome_error` then has two special arms (land.rs:2684-2689) that return the error's own text as `GgError::Other`:
  - "GitHub is still merging PR #N; run `gg land` again — gg follows the pending merge request and does not start a second merge"
  - "GitHub added PR #N to its merge queue, so it has not merged yet; run `gg land` again once it has merged"

  Pinned by unit tests land.rs:10664 and 10680, and by the differential flow `diff_land_native_stack_pending_merge_is_followed` (flows_regressions.rs:1036, exact string at 1051).

## 2. Persisted markers and records

### 2a. `StackConfig.direct_merge_attempt: Option<DirectMergeAttempt>`

- **Type:** `DirectMergeAttempt` (config.rs:187-202). Its fields are `provider` ("github"/"gitlab"), `number`, `url` (serde default ""), `source_branch`, `head_sha`, `target_branch` and `operation_id`.
- **Field:** config.rs:465-467 (`skip_serializing_if = Option::is_none`). There is **one slot per stack**.
- **Accessors:** both go through `update_transactionally`, which is one durable save.
  - `set_direct_merge_attempt` config.rs:1115-1125
  - `clear_direct_merge_attempt` config.rs:1171-1181

**Writers**

| where | what |
|---|---|
| `arm_direct_merge_attempt` land.rs:2287-2329 | set, after the barrier |
| `combine` → `forget` (land.rs:5573) | clear, on rejection, or on provider Ok **with a failed finalization** (`Ok, Ok` arm only; the direct path never feeds `Ok` into combine) |
| `resolve_direct_merge` recovery.rs:575-656 | clear on every non-Undetermined outcome (memory only; the caller saves) |
| `complete_merged_entry` final replacement, land.rs:1300-1306 (+ save 1332-1356) | clear when `expected_operation_id.is_some()`, in the same save as `remove_merged_mapping`, the land deletion intent and `land_maintenance.remove(gg_id)` |
| `recovery::discard` recovery.rs:1405 | `--discard-pending` |
| `Config::remove_stack` config.rs:915-920 | drops it with the stack config (no guard). Clean, and land's cleanup, remove stacks. |

**Marker lifetime (the main design fact).** On a successful merge the marker is **not** cleared. It survives all post-merge maintenance (retargets, rebases, pushes) until the final replacement, and these read it meanwhile:
- `validate_merged_completion` (land.rs:1033-1102), called 3 times in `complete_merged_entry` (1160, 1200, 1247). With `expected_operation_id = Some(op)` it requires all of the following, otherwise "Inconsistent merged completion authority for review N":
  - the marker matches provider, number, source, target = base and op;
  - the cited segment is `Land`, `touched_remote`, with exactly one `PrMerged{number}`;
  - the segment is Pending and live (normal) or Committed with refs unchanged (recovered);
  - the `land:` args are exactly `direct_merge_args`.

  With `None` it requires that **no** marker exists (1056-1058).
- `merged_head = attempt.head_sha` for the direct path (land.rs:1179-1184). The provider-merged path reads `validate_merged_provider_identity` instead, which is one more `get_pr_info`.
- `finish_land_segment` (land.rs:2374-2401) finds the stack whose marker cites the live guard id (2385-2387) and finalizes the segment as `finalize_unmutated(Some(stack))`, so unrelated ref moves are not recorded (operations.rs:1660-1683).
- Operation pruning protects the marker's `operation_id` (operations.rs:822-827, inside `land_recovery_ids`).
- Evidence that this state is real on disk: the v0.10.11 fixture `fixtures/v0.10.11/land-maintenance/gg/config.json` holds both `direct_merge_attempt` (#101, op …08) and `land_maintenance`, with op 08 committed, `touched_remote`, `PrMerged #101`.

### 2b. Operation record (the direct-merge segment)

- **Args:** `land`… + `direct_merge_args` (land.rs:2276-2285). That is `land:direct_merge`, `land:provider=…`, `land:pr=N`, `land:source_branch=…`, `land:head=<sha>`, `land:target_branch=…`. These args are the marker's *cites* for `cited_segment` and `settle_operation`.
- **Barrier:** `mark_touched_remote_before_attempt` is called in `arm_direct_merge_attempt` (2296-2304), **before** the marker is saved. This is the spec order: barrier, then entry.
- **If the marker save fails:** `clear_touched_remote_before_attempt` + `finalize_proven_noop_by_id`, then a `DurabilityCheckpoint` saying "no request was sent" (2307-2328).
- **Effect:** `PrMerged{number,url}` via `record_remote_effect_durable` on Ok.
- **Finalized** by `complete_merged_entry` (1190-1199, "…succeeded remotely and its PrMerged effect was recorded…, but finalization checkpoint failed…; do not retry the merge"). On Err the segment is finalized before `combine`.
- **On failure** (rejected, or unknown then observed absent) the segment stays committed with `touched_remote = true` and no effect. Pinned by `assert_failed_landing_attempt_is_committed` (integration land.rs:5853-5883) and :9413. PR3's maintenance NotApplied checkpoint *clears* `touched_remote` (land.rs:423-426). **Direct merge must not copy that.**

### 2c. Other related state

- `land_rebase_origins` / `land_maintenance.local_rebases` / journal `LandMaintenance` entries (`review` = merged PR) all sit next to the marker after a merge. None of them is the merge marker.
- There is no `land_merge_*` / "pending merge" field and no land resume file. "Resume" means the startup resolver plus the "already merged" path in the landing loop (land.rs:4380-4470).
- `recovered_merge` (land.rs:4110) is the review whose DirectMerge marker the startup resolver settled Completed. A single `gg land` stops after completing it (4455-4457).

### 2d. How recovery.rs resolves it

- **Listing:** `stack_markers` recovery.rs:222-233. Marker `kind = DirectMerge`, `key = attempt.operation_id`, `review = Some(number)`, summary **`"direct merge of #{number} at {short7(head_sha)}"`** (the `#` is literal on GitLab too). It is listed after review-creation markers and before GitLab landing / train / follow-up / maintenance within a stack.
  - `list_markers` (129-157) iterates `config.stacks` ∪ journal stacks of `LandMaintenance | ReviewCreation | ReplacementFollowup` (139-146). **DirectMerge must be added there** once it lives in the journal.
- **Names:** `name() = "direct_merge"` (76), `label() = "direct merge"` (89). `ChangeKind::DirectMerge` already exists (journal.rs:24) with a 1:1 name test (journal.rs:176-199).
- **Dispatch:** `resolve` → `resolve_direct_merge` (456).
- **`resolve_direct_merge`** (575-656), in order:
  1. No marker, or `operation_id != key` → NotApplied.
  2. `recorded_unattempted` (761-765: the cited segment has `!touched_remote && no effects`) → settle NotApplied, clear → **NotApplied**. No forge read.
  3. `recorded_merge` (1889-1898: the record already has `PrMerged{number}`) → `settle_operation(Applied(None))`, clear → **Completed**. No forge read.
  4. Otherwise `read_review` (recovery.rs:547-565, which is `get_pr_info`). On a read error → **Undetermined** "{PR|MR} {#|!}N could not be read ({err})" or "the provider answered for …".
  5. Then:

     | forge state | head | base | result |
     |---|---|---|---|
     | Merged | same | other | **Undetermined** "{label} {p}N was merged at the recorded head into {base}, not the recorded target {target}" (marker kept) |
     | Merged | same | same | settle `Applied(PrMerged{number, url})` → **Completed** |
     | Open/Draft | same | – | `auto_merge` true → **Undetermined** "{label} {p}N is queued to merge on the provider; wait for it to merge or cancel the queued merge" |
     | anything else | – | – | open (same head, not queued), open at another head, closed, merged at another head: settle NotApplied → **NotApplied** |

     Every non-Undetermined result clears the marker.
- **Land startup:** `LAND_MARKERS = [DirectMerge, GitLabLanding, GitLabTrainQueue, LandMaintenance]` (land.rs:2571-2576). `resolve_land_markers` (2583-2595) → `resolve_land_marker_kinds` (2597-2624) saves once on change. Undetermined → `undetermined_error` (recovery.rs:513-529):
  ```
  stack '{s}' has 1 pending marker whose outcome could not be determined:
    - direct merge of #N at abc1234 (direct merge): {reason}
  Run `gg reconcile --dry-run` to inspect, or `gg reconcile --discard-pending` to abandon them.
  ```
- **In-run unknown:** `resolve_after_unknown` (land.rs:2645-2668) resolves this stack's DirectMerge marker once and saves unless Undetermined. `unknown_outcome_error` (2672-2705) then maps it:
  - NotApplied → `Other("direct merge for PR #N failed: {err}; GitHub shows it was not applied, so it is safe to retry")`;
  - Undetermined → `Other("Remote mutation outcome is uncertain: direct merge for PR #N is unresolved after provider error for operation {op}: {err}; {reason}. Run `gg reconcile --dry-run` to inspect, or `gg reconcile --discard-pending` to abandon it.")`;
  - a resolve error gets its own wording.

  These are **`GgError::Other`, not `RemoteMutationUncertain`**, so land records a per-entry `action: "error"` and does not `return Err` (5619-5640).
- **Sync / clean:** they never resolve DirectMerge. Clean does not refuse on it. `remove_stack` drops it silently.

### 2e. What `gg reconcile` prints

Per marker (reconcile.rs:786-809), human:
```
  • feat: direct merge of #41 at 1111111: not applied (marker cleared)
  • feat: direct merge of #41 at 1111111: not applied (the marker would be cleared)      # --dry-run
  • feat: direct merge of #41 at 1111111: completed (marker cleared)
  • feat: direct merge of #41 at 1111111: undetermined (<resolver reason>)
```
The docs example is reconcile.md:140.

- **No provider:** `provider_free_verdicts` (reconcile.rs:490-517) leaves DirectMerge at resolution `"unknown"`, reason `"provider unavailable"` (710). Test: reconcile.rs:374.
- **`retry_note(DirectMerge)` = None** (753-764). `discardable` = Undetermined only (684-692).
- **JSON** (722-734): `{stack:"feat", kind:"direct_merge", key:<operation_id>, review:41, summary:"direct merge of #41 at 1111111", resolution:"not_applied"|"completed"|"undetermined"|"unknown", reason, consequence, discarded}`.
- **`consequence`** (recovery.rs:1458-1460): **"review 41 may already be merged; check it on the forge before the next `gg land`"**.

## 3. Code a migration would delete or rewrite

### Deletable (direct-merge only)

| item | location | fate |
|---|---|---|
| `DirectMergeAttempt` | config.rs:187-202 | becomes a read-only legacy type (like `LegacyLandMaintenanceMutation`) |
| `StackConfig.direct_merge_attempt` | config.rs:465-467 | `#[serde(default, skip_serializing)]` + translate on load (`From<ConfigOnDisk>`, config.rs:634-663, next to `translate_legacy_maintenance` / `translate_legacy_review_markers` at 662-663) |
| `set_direct_merge_attempt`, `clear_direct_merge_attempt` | config.rs:1115-1125, 1171-1181 | delete |
| `arm_direct_merge_attempt` | land.rs:2287-2329 | replaced by the executor's Barrier checkpoint + the marker-save rollback the caller does (PR3 shape, land.rs:441-457) |
| the direct-merge arm of `merge_result` incl. its `LandingMutation::new` and `combine` call | land.rs:5487-5590 | rewrite around `executor::execute` |
| `unknown_outcome_error` arms for `MergeQueued` / `MergeStillPending` | land.rs:2684-2689 | move to the caller's mapping of `ExecOutcome::NotApplied` |
| `finish_land_segment`'s marker lookup | land.rs:2385-2387 | look the entry up in the journal by `source_operation_id` instead |
| `validate_merged_completion` / `complete_merged_entry` reads of the field | land.rs:1053-1066, 1179-1184, 1300-1306 | read or remove the journal entry |
| `resolve_direct_merge` | recovery.rs:575-656 | becomes `DirectMergeKind::observe` + `resolve_journal_entry` + op settling in the caller (PR3 pattern, recovery.rs:1083-1085) |
| `stack_markers` DirectMerge block | recovery.rs:222-233 | read from the journal; add DirectMerge to the `list_markers` journal-stack filter (139-146) |
| `discard` arm | recovery.rs:1405 | remove the journal entry |
| op-pruning protection chain | operations.rs:822-827 | journal filter by `ChangeKind::DirectMerge` (as 836-840 does for maintenance) |
| `remove_stack` | config.rs:915-920 | must also drop the stack's DirectMerge entries (it drops `ReviewCreation` today), or that state outlives the stack, which is a change |

### Shared with item 5 (keep in this PR)

- `LandingMutation` + `combine` (land.rs:2440-2565): used by train queue 5117 and auto-merge 5402.
- `resolve_after_unknown` (2645): used at 2842, 5131, 5416.
- `unknown_outcome_error`'s generic arms.
- `record_merged_effect_durable` (2403): also used by the merge-train / readiness "merged" paths at 4765, 4814, 5222, 5250.
- `finish_land_segment_after_error`, `begin_land_segment`.
- recovery.rs `recorded_unattempted` (761, also used by `resolve_gitlab_queue` 682 and `resolve_gitlab_handoff` 833), `cited_segment`, `settle_operation`, `read_review`.

## 4. Crash behaviour today

### 4a. Phase semantics at `pr_merge`

The hook is `change_point::run`, change_point.rs:86-107. `after_settle` exists but no direct-merge code calls `settled()`, and the oracle never crashes it (oracle.rs:54-71: `Phase::ALL = [BeforeApply, AfterApply, LostResponse]`).

- **before_apply** (abort before `gh pr merge`): the barrier and marker are durable, the segment is pending with `touched_remote`, and nothing was sent. Next `gg land`:
  1. `resolve_direct_merge`: `recorded_unattempted` is false (barrier set) and there is no `PrMerged`, so it reads the PR.
  2. It finds the PR open at the same head, not queued → settle NotApplied (commits the pending segment) → marker cleared.
  3. The loop merges normally.
- **after_apply** (merged, then abort; response lost): marker present, segment pending with no effect. Next `gg land`:
  1. It reads the PR: merged at the same head and target → `settle_operation(Applied(PrMerged))` (commits the segment and adds the effect) → **Completed** → marker cleared.
  2. The loop sees `Merged` and takes the "already merged" path: `complete_merged_entry(expected_operation_id = None)`, merged head from the provider (`validate_merged_provider_identity`), maintenance, final replacement.
  3. `recovered_merge` stops a single land there.
- **lost_response** (applied, then `RemoteMutationUncertain`), in the same run:
  1. `combine`: save + finalize the segment (committed, no effect).
  2. `resolve_after_unknown` → merged at head → `settle_operation` adds `PrMerged` to the committed record → Completed → `completed()` → `Ok(None)`.
  3. Completion takes the provider-identity path.
- **Async path:** the sync `gh pr merge`, the PUT and every status poll are inside **one** `pr_merge` point. So:
  - `before_apply` is before the sync attempt;
  - `after_apply` is after `merged`;
  - a kill mid-poll (request pending) is not reachable as a phase.

  If it happened: the PR is open at the head with `auto_merge = false` → NotApplied → marker cleared → the rerun re-arms and re-PUTs → 409 → follows the old uuid. If GitHub finished in between, the PR is merged and the "already merged" path runs.

### 4b. Harness coverage

- **Flows reaching `pr_merge`:** only `crash_land_all_clean` (GitHub, synced 3-stack, `land --all --clean` → same) (crates/gg-cli/tests/crash/flows.rs:101-108). It has 3 points: #101, #102, #103 (trace order: 1 `pr_merge #101`, 2-3 `pr_base`, 4-5 `git_push`, 6 `pr_merge #102`, 7 `git_push`, 8 `pr_merge #103`, 9-11 `git_delete`; baseline report :117-170).
- **Status:** all **9 crashes converge** (baseline "After PR 4" table, docs/superpowers/reports/2026-12-03-crash-baseline.md:338: `pr_merge | 3 | 9 | 9 | 0`).
  - History: at the baseline, 4 failed (#102/#103 before/after_apply, from the land drain and clean). PR 2 fixed #102 (:268, :277). PR 3 fixed #103 (`landed_entry_oid`).
  - `known-failures.toml` is header-only (empty).
- **Not traced at all:**
  - **GitLab direct merge** (`glab mr merge`). The fake supports it (`fake/glab`:98-122, 184-185), but `crash_gitlab_land_train` turns trains on and `crash_gitlab_sync*` never land.
  - **GitHub native async merge.** The crash fakes run with `stacks_integration: off`, and `native_synced` lives in `differential/flows_regressions.rs:964-971`, not in `harness.rs`.
- **"Required" list:** none exists as data. The ratchet (`oracle::ratchet`, oracle.rs:670-717) fails on any unlisted failure and on any stale entry. With an empty file, every traced `pr_merge` point is already required.
- **Expected-outcome table** (spec §5/§6): **it does not exist** in code or data. `rg -i 'expected.outcome'` hits only the spec. No direct-merge point needs one today: a really-happened merge converges, because the next land adopts it.
- **`MARKER_FIELDS`** (oracle.rs:23-32) contains `"direct_merge_attempt"` and `"pending_remote_changes"`. A journal entry left behind is still caught.
- **Bypass check** (oracle.rs:305-315 vs harness.rs:498-518) counts the forge mutating argv `pr merge` and `api … -X PUT`. A native merge makes **two** such calls (the refused `pr merge` + the `merge-async` PUT) but **one** traced point, so a native crash flow would fail `every_flow_passes_the_bypass_check` today (the fake logs every invocation). No current flow hits it.

## 5. Differential suite

**Flows that run a direct merge (GitHub fake, `pr merge` / `merge-async`):**
- flows_happy.rs: `diff_sync_after_land_squash` (75), `diff_land_single` (85), `diff_land_all_clean` (94), `diff_land_all_no_clean` (103), `diff_clean_merged_stack` (112).
- flows_regressions.rs:
  - land flows (merges in each): 203, 267, 301, 311, 324, 337, 378, 389, 590, 601, 621, 685, 731, 761, 782, 815, 904, 925, 946;
  - native-stack flows: 1000 `land_native_stack_all_clean`, 1036 `…pending_merge_is_followed`, 1098 `…waits_for_restack`, 1125 `…restack_timeout_then_rerun`, 1171 `…until_does_not_wait_above_range`, 1197 `…single_twice`;
  - 1294 `land_without_terminal_fails_clearly` (no merge).
- **No differential flow runs a GitLab direct merge.** GitLab land flows use trains: 223 and 665.

**Compat:**
- `v0.10.11/direct-merge-attempt` (flows_compat.rs:118-128, case 276-282, `compat_tests!` 468). The `pr merge` "Required status check" failure was injected under v0.10.11, which kept the marker on a refusal. Config: `stacks.feat.direct_merge_attempt` #101, head `…02`, op …06 = committed `land` record with `touched_remote` and no effects.
- `v0.10.11/land-maintenance` also carries a `direct_merge_attempt` (§2a).
- **There is no v0.10.13 direct-merge fixture and no `reconcile-dry-run.json` snapshot** (`RECONCILE_SNAPSHOTS` = deletions only, flows_compat.rs:346). PR 2 and PR 4 each added one.

**expected-differences.toml entries that mention merge:**
- `land_clean_provider_merged_prefix` (32-35)
- `land_recovery_after_unrelated_branch_moved` (50-54)
- `land_all_clean`, `land_all_clean_without_local_entry_branches` (106-118)
- `land_single_then_all_clean`, `land_all_clean_rerun_after_rejected_merge` (134-146)
- `land_gitlab_train_clean` (155-159)
- `land_clean_keeps_amended_earlier_landed_entry` … `land_all_clean_from_detached_nav_head` (161-207)
- the six `land_native_stack_*` entries (210-243)
- `land_without_terminal_fails_clearly` (246-249)

All are ordinary-use differences from earlier PRs. None is about crash recovery or the marker.

**Call counts:** provider-call counts are **not** part of the snapshot (harness.rs:633-); `provider_calls()` is only asserted ad hoc (flows_regressions.rs:1004-1022, flows_happy.rs:157-175). "Counts must not rise" is enforced only by integration tests (§6).

## 6. Tests pinning current behaviour

### Integration, crates/gg-cli/tests/integration_tests/land.rs

Helpers:
- `direct_merge_marker` (8114) reads the **raw** `stacks.<s>.direct_merge_attempt`.
- `direct_merge_requests[_for]` (8123-8150) count merge requests in the fake's log.
- `seed_direct_merge_attempt` (10534) writes the legacy field.
- `direct_merge_operation` (7570).

**Merge-request counts and resubmission**

| test | line | pins |
|---|---|---|
| `test_land_recorded_direct_merge_resumes_without_resubmission` | 7954 | 1 request; **operation records byte-identical across the restart** (`raw_operation_records`) |
| `test_land_direct_merge_lost_response_reconciles_without_resubmission` | 8185 | GitHub + GitLab |
| `test_land_direct_merge_recovery_finalizes_a_proven_noop_before_retry` | 9413 | 2 requests; record committed with `[]` effects |
| `test_land_direct_merge_effect_save_failure_keeps_marker_for_restart` | 9447 | marker kept, 1 request, exactly one `pr_merged` after the rerun |
| `test_land_direct_merge_unknown_failure_is_resolved_from_the_provider` | 9510 | "shows it was not applied", marker null, no resubmit after close |
| `test_land_after_reconcile_retires_completed_direct_merge` | 10490 | |
| `test_land_merge_rejected_leaves_no_attempt_and_land_after_amend_sync_works` | 10073 | "rejected by the provider", no "uncertain", marker null, 1 request |

**Raw-field reads that move with the journal**

| test | line |
|---|---|
| `test_land_final_replacement_pre_rename_failure_retains_complete_direct_tuple` | 7610 (also **`journal_entries == []`**, which becomes false) |
| `test_land_completed_maintenance_survives_recovery_until_direct_completion` | 7813 |
| `test_land_reconciled_direct_completion_does_not_gain_same_run_provider_bypass` | 7985 |
| `test_land_final_replacement_directory_sync_failure_adopts_removed_tuple` | 8080 |
| `…recovery_accepts_the_persisted_entry_branch_tip` | 8333 |
| `…recovery_ignores_a_moved_entry_branch` | 8373 |
| `…stack_branch_move_stops_then_recovers` | 9227 |
| `…scopes_drift_to_head_and_stack_refs` | 9266 |
| `…recovery_after_changed_stack_identity` | 9287 |
| `…rejects_a_stale_duplicate_persisted_mapping` | 9355 |
| `…after_the_stack_entry_is_gone` | 9390 |
| `test_land_pending_marker_on_other_stack_does_not_block` | 10378 |
| `test_land_undetermined_names_reconcile` | 10415 |
| `test_land_proceeds_after_reconcile_discards_undetermined_marker` | 10451 |
| `test_land_recovery_after_downstream_branch_rewritten_by_user` | 10555 |
| `test_land_rerun_after_crash_during_downstream_rebase_completes` | 10628 |
| merged-prefix authority tests | 1993, 2313, 2358, 2436, 2525 (assert no marker) |

**`test_land_direct_merge_recovery_requires_the_recorded_target`** (9538) asserts the **raw legacy marker is byte-equal** after an Undetermined run. That holds only if land does not re-save the translated config.

**Segment shape and `touched_remote`**
- `assert_failed_landing_attempt_is_committed` (5853) via `test_land_direct_merge_failure_records_remote_uncertainty_before_attempt` (6099): `touched_remote = true` after a failed GitLab direct merge.
- The `LANDING_OUTCOME_PATHS` combination table (6107-) pins the authority text "the direct-merge attempt marker remains authoritative" and `marker: Some("direct_merge_attempt")` for the direct-merge row.
- `test_land_jsonl_disconnect_after_successful_direct_merge_finalizes_operation` (6432) and `test_land_human_broken_pipe_after_merge_leaves_no_pending_segment` (9812).

**Read counts (provider *reads*)**
- `GG_FAKE_RACE_AFTER_FULL_VIEWS` counts full `gh pr view` reads of #41/#42 before a race fires.
  - `test_land_refuses_direct_merge_when_review_identity_changes_before_dispatch` (7424, value 2: "initial refresh, identity capture, then the mutation-adjacent re-read").
  - 9560 (value 0), 2332/2395 (1), 2472 (2).
- **Any new read before the merge** (in `precheck`/`confirm`) shifts these. `test_land_binds_direct_merge_to_the_validated_head` (7460) pins `--match-head-commit <head>`.

### Integration, other files

- reconcile.rs: `seed_direct_merge_marker` (308).
  - Tests at 332 (text "direct merge of #41", "not applied", JSON kind/key=op/review/resolution; dry run must not change config or record bytes), 374, 408, **429 (`!direct_merge_attempt.is_null()` after a non-discard Undetermined run)**, 446, 508, 554, 717, 761, 848, 1071, 1100.
- worktree.rs:227 `test_reconcile_from_linked_worktree` (kind `direct_merge`, field null after).

### Unit

- **recovery.rs:**
  - `direct_merge_config` 2200;
  - 2222, 2236, 2249, 2266 (the four outcomes);
  - 2488 `marker_without_optional_fields_resolves_by_number`;
  - 2510 `forge_unreachable_is_undetermined_and_marker_kept`;
  - 2530 `resolve_stack_leaves_other_stacks_alone`;
  - 3969 / 4202 `direct_merge_marker_settles_its_own_checkpoint_not_the_last`;
  - 4346 `resolve_all_covers_every_stack_and_deletions`;
  - 4478 `discard_removes_each_marker_kind_and_names_what_is_abandoned`.
- **land.rs:**
  - the `Completion::DirectMerge` harness 10088-10200;
  - 10235, 10248, 10301, 10334 `direct_merge_land_intent_uses_attempt_head_and_operation` (asserts field none);
  - 10664 / 10680 async wording;
  - `StackConfig` literals at 7652 / 7685 / 7731.
- **gh.rs:** 1141-1260 (409 adoption, poll counting, merged / enqueued / pending / failed).
- **executor.rs** tests already use `ChangeKind::DirectMerge` as the fake kind (executor.rs:294).
- **unstack.rs:963** is a `StackConfig` literal.

## 7. Observable signals for `observe()`

| question | GitHub | GitLab |
|---|---|---|
| merged? | `gh pr view N --json …state,headRefOid,baseRefName,mergeCommit,autoMergeRequest…` (gh.rs:235-255): `state == MERGED`, `head_sha`, `base_branch`, `merge_sha` | `glab mr view N --output json` (glab.rs:351-400): `state == "merged"`, `sha`, `target_branch`, `merge_commit_sha`/`squash_commit_sha` |
| queued? | `auto_merge = autoMergeRequest != null`. `isInMergeQueue` is **not fetched** | `auto_merge = merge_when_pipeline_succeeds` only |
| async request state | `GET repos/{o}/{r}/pulls/N/merge-async/<uuid>` → `status` pending / merged / enqueued / failed. Needs the uuid, which is not persisted; or a second PUT → 409 + uuid (a mutation, not a read) | n/a |
| recorded proof (no forge read) | the cited segment has `PrMerged{N}` (`recorded_merge`) or no barrier (`recorded_unattempted`) | same |

All reads go through `Provider::get_pr_info` (provider.rs:241-) and `recovery::read_review` (number check).

**Ambiguity cases and today's verdict:**
- **Merged by someone else at the same head and target:** Completed. Indistinguishable, and harmless: the intended effect holds.
- **Merged at another head:** NotApplied ("moot"). The loop then completes it as already merged via provider identity.
- **Merged at the same head into another base:** Undetermined. This is the only merged case that stops land.
- **Closed:** NotApplied. The loop skips it as closed.
- **Open at the same head with auto-merge (GitHub auto-merge, or a GitLab `merge_when_pipeline_succeeds` that the `glab mr merge` itself may have set):** Undetermined. To verify: whether the installed `glab mr merge` defaults to setting auto-merge while a pipeline runs. If it does, a lost GitLab "direct merge" response can leave a queued auto-merge, which is this Undetermined state. That is the item-5 boundary.
- **GitHub async pending, or `enqueued` into a merge queue:** open at the head, `auto_merge` false (the merge queue is not read) → NotApplied. Convergence relies on GitHub's 409 on the next PUT, or on the queue finishing before the rerun.
- **Head SHA not reported:** `head_matches` with `Some(recorded)` and forge `None` → not the same head → NotApplied.

## 8. How PR 3 and PR 4 shaped their kinds

- **Trait:** `executor::RemoteChangeKind` (crates/gg-core/src/executor.rs:12-42).
  - `precheck(&Config) -> Result<Precheck>`
  - `confirm(&Config) -> Result<Precheck>` (default Proceed; runs after the Attempted save)
  - `apply() -> Result<()>` (a rejection must be `ProviderRejected`)
  - `observe() -> Observation` (Applied / Absent / Unknown)
  - `effect() -> RemoteEffect`
  - `recorded_effect()` (default `Some(effect())`)
  - `on_applied(&mut Config, id)` (default `remove_change(id)`)
- **`execute`** (executor.rs:113-188) and settle helpers (190-239): precheck → `checkpoint(Barrier)` → upsert Attempted + save → confirm → apply. Then:
  - Ok → `checkpoint(Effect)` → `on_applied` → save → `checkpoint(Complete)` → `settled()`;
  - rejection → remove/planned + save → `checkpoint(NotApplied)` → return the original error;
  - other error → `observe`: Applied as Ok; Absent → NotApplied outcome; Unknown → `RemoteMutationUncertain("{reason}; the change stays journaled, run `gg reconcile` to resolve it")`.
- **Resolver primitive:** `recovery::resolve_journal_entry(config, id, &kind, on_not_applied)` (recovery.rs:1765-1806). It matches by **id only**. Applied → `kind.on_applied`; Absent → `on_not_applied` (settle the segment), then remove or planned. The caller settles the op on Applied (PR3: recovery.rs:1083-1085).

| | PR 3 land maintenance (land_maintenance.rs) | PR 4 review creation (review_creation.rs) |
|---|---|---|
| kinds | `RetargetKind` 346-453, `PushKind` 455-~540 | `CreateKind` 301-556, `CommentKind` 641-711, `CloseKind` 713-797 |
| id | `land:{retarget\|push}:<stack>:<merged_entry>:<review\|branch>` (69-82) | `sync:create:<stack>:<gg>` / `sync:replaced:<stack>:<gg>` (53-60) |
| reconcile key | derived (`maintenance_marker_key`) | `target.gg_id` (`marker_key` 70-72) |
| owed | false | create false, follow-up true |
| confirm | retarget re-reads the PR and Blocks on drift (402-424) | default |
| failure text | `failure: RefCell<Option<String>>` (`failure()`) | `failure: RefCell<Option<GgError>>` + `take_failure()` (456, 655, 742); apply returns a `stand_in` error so the executor only learns rejected or unknown (270-280) |
| observe | reads the forge in both run and resolver | `Mode::{Execute, Resolve}` (258-264): Execute returns `Unknown("the next `gg sync` settles it")`, so there is no in-run read (R4); Resolve reads |
| on_applied | default remove | `CreateKind` installs the mapping + follow-up in the same save (513-555); `CommentKind` advances the step (700-) |
| legacy load | `translate_legacy_maintenance` (258-~340) | `translate_legacy_review_markers` (799-) |
| caller checkpoint | land.rs:388-433: Barrier = mark touched; Effect = record durable; Complete = finalize; NotApplied = **clear touched** + finalize; marker-save failure → retract barrier + `finalize_proven_noop_by_id` (441-457); Unknown → finalize touched, return Uncertain | sync.rs:343, 447, 526, 1202 |

## 9. Open questions and risks (with recommendations)

1. **Entry lifetime vs the executor's "clear on success".**
   - Today the marker is the completion authority until the final replacement (§2a), and `finish_land_segment`, `validate_merged_completion`, `merged_head` and pruning all read it.
   - **Recommend:** `DirectMergeKind::on_applied` keeps the entry (a no-op, or set `target.merged = true` for readability). The `Complete` checkpoint does **not** finalize the segment, which stays with `complete_merged_entry`. The final replacement removes the entry in its one save (land.rs:1300-1306).
   - State this as the kind's clearing rule (CLAUDE.md marker rule) and in the journal.rs / module docs.
   - Do not invent a second authority.
2. **Id and key.**
   - Reconcile `key` = operation id, `review` = PR number, summary "direct merge of #N at sha7", one per stack.
   - **Recommend:** id `land:merge:<stack>:<operation_id>`; key = `source_operation_id`; `review = Some(number)`; `owed = false`.
   - Payload: `target = {provider, number, url, source_branch, target_branch}`, `expected = {head_sha}`.
   - Assert in a test that there is at most one DirectMerge entry per stack, and add DirectMerge to `list_markers`' journal-stack filter.
3. **Where `observe` runs, and its wording.**
   - Today the run *does* read the forge after an unknown error. Its messages are `GgError::Other` (a per-entry error, land continues to `action:"error"`), not `RemoteMutationUncertain`. The async errors have their own text.
   - **Recommend:**
     - PR 4's `take_failure` pattern: the kind keeps the real error, and the caller maps `ExecOutcome::NotApplied` to today's three texts (generic "…shows it was not applied, so it is safe to retry", `MergeStillPending`, `MergeQueued`).
     - The caller maps `Err(RemoteMutationUncertain)` back to today's `Other("Remote mutation outcome is uncertain: direct merge for … {reason}. Run `gg reconcile --dry-run`…")`.
     - No `Mode` split is needed: `observe` reads in both run and resolver.
4. **Order of finalize and observe.**
   - Today, on error: save, finalize (committed), resolve, then `settle_operation` appends `PrMerged` to the committed record, and completion uses the provider-identity path.
   - The executor observes first and then records Effect in the live segment, so completion would use the direct path. The end record looks the same (committed, touched, one `PrMerged`), and reads go *down* by one (no `validate_merged_provider_identity`).
   - **Recommend** accepting this. Keep `recovered_merge`-style single-land stop semantics, and check the JSONL / `already_merged` vs `merged` action that the lost-response path prints today (`completed()` returns `None` → action "merged").
5. **`touched_remote` on NotApplied.**
   - Today a failed direct merge commits with `touched_remote = true` (§2b, 5853).
   - **Recommend:** the NotApplied checkpoint finalizes touched and does **not** call `clear_touched_remote_before_attempt`, unlike PR3. Only the marker-save rollback clears it.
6. **Resolver shortcuts.**
   - Keep `recorded_unattempted` (needed for legacy and rollback states) and `recorded_merge` before any forge read. 7954 pins byte-identical records on restart, and read-count races pin no extra reads.
   - **Recommend:** implement them inside `DirectMergeKind::observe` in resolve mode, or as a pre-step in a `resolve_direct_merge_entry` wrapper (the PR3 `resolve_maintenance_entry` shape), with `settle_operation` writing only when changed.
7. **No new reads on uninterrupted runs.**
   - `precheck` must reuse `verify_landing_identity` + `require_fresh_approval` (run before `execute`, as today) and `confirm` must stay default.
   - Otherwise `GG_FAKE_RACE_AFTER_FULL_VIEWS` tests (7424 etc.) shift.
8. **Async uuid (deferred to this PR by PR 3).**
   - Persisting it needs a save mid-apply, because the uuid arrives only in the PUT response inside the one change point. Observing it would turn today's NotApplied plus "GitHub is still merging…" into an Unknown or Uncertain result, which is a user-visible change.
   - **Recommend:** keep the uuid unpersisted (today's 409 adoption converges), and record the ruling in the plan. If the owner wants it, make it a follow-up that splits the async merge into its own change point and kind.
9. **Bypass check vs native merges.**
   - A native merge makes 2 forge mutations in 1 traced point (§4b).
   - **Recommend:** if a native crash flow is added, split `gh::merge_pr` into `pr_merge` (sync) and `pr_merge_async` (PUT) change points. A refused sync merge is then its own point, cheap and correct.
   - That changes trace numbering only for native flows, which have no crash flow today.
10. **Crash coverage to add.**
    - `crash_gitlab_land_direct` (GitLab, trains off, synced 2-stack, `land --all --clean` → same). The fake already supports `mr merge`.
    - Optionally `crash_land_native_stack`: move `native_synced` into the harness, and do it after #9.
    - Both should pass on today's code before refactoring, so the harness proves the refactor keeps them.
    - No expected-outcome table entry is needed. Say in the plan that the table still does not exist.
11. **`remove_stack` and unstack.**
    - Today the field dies with the stack config, and unstack does not move it (no reference in unstack.rs outside a test literal).
    - **Recommend:** `remove_stack` also drops DirectMerge entries of that stack (parity), and unstack leaves them (parity).
12. **Legacy translation and compat.**
    - Translate `direct_merge_attempt` on load (a journal entry wins over the legacy one, as in PR 2).
    - Add a v0.10.13 fixture with a `direct_merge_attempt` + `reconcile-dry-run.json` snapshot (PR 2 / PR 4 pattern). The v0.10.11 fixtures (`direct-merge-attempt`, `land-maintenance`) must keep passing `compat_land_completes`.
    - Note that 9538 and reconcile.rs:429 assert the raw legacy field survives an Undetermined run. They hold only if nothing re-saves, so update them to read through a helper (like `helpers::review_creation_intents`).
13. **`glab mr merge` auto-merge default (to verify, item 4/5 boundary).**
    - If the glab in use sets auto-merge on `mr merge` while a pipeline runs, a GitLab direct merge can leave a queued merge that the resolver calls Undetermined forever until it merges.
    - **Recommend:** check glab's flag default. If it applies, pass the explicit flag that disables it, as its own `fix:` outside this refactor, after an ordinary-use reproduction.
14. **Playground.** scripts/playground/run.sh:185-187 still says land "does not support" native async merges, which is stale. It has `native-land` but no direct-merge crash scenario. **Recommend:** add `land-merge-crash-<before_apply|after_apply>`, which reuses the `land-maint-crash-push` shape at point 1.
