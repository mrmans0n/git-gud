# PR6 current state: GitLab squash, pipeline, merge-train queue and auto-merge (spec §8 item 5)

Repo: `/Users/nacho/.alas/.worktrees/git-gud/nacho-harden-audit` at 0a3d1a6 (`nacho/gitlab-landing-journal`, stacked on PR 5's `nacho/direct-merge-journal`). All paths are relative to the repo root. Every line number is fresh at 0a3d1a6.

**Method.** I read the land, recovery and reconcile code directly. The test catalogue in §6 and part of the harness map in §4/§5 came from read-only sweeps; I spot-checked their line numbers. **No test, crash flow or differential flow was run for this report.**

## 0. Scope

`gg land` chooses one landing request per open entry (land.rs). Conditions are checked in this order:

| # | condition | change | change point | marker slot | owner |
|---|---|---|---|---|---|
| 1 | GitLab and `--no-squash` (`!squash`) | squash disable `execute_squash_segment` (call 5208-5226, fn 3819-3951) | `mr_squash` | `gitlab_landing_attempt`, action `squash_disable` | **item 5** |
| 2 | `merge_trains_enabled` **and** `--wait` | pipeline start `execute_pipeline_segment` (call 5233-5251, fn 3971-4125) | `mr_pipeline` | `gitlab_landing_attempt`, action `pipeline_start` | **item 5** |
| 3 | `merge_trains_enabled` | merge-train queue (5228-5345) | `train_add` | `gitlab_merge_train_queue_attempt`, action `queue_merge_train` | **item 5** |
| 3a | inside the `--wait` poll loop, after a push cancelled auto-merge | requeue `requeue_merge_train_with_operation` (called at 7170, fn 2937-3073) | `train_add` | `gitlab_merge_train_queue_attempt`, action `requeue_merge_train` | **item 5** |
| 4 | `auto_merge_on_land` and not trains (`else if`, 5541) | auto-merge queue (5541-5665) | `auto_merge` | `gitlab_landing_attempt`, action `queue_auto_merge` | **item 5** |
| 5 | otherwise | direct merge `run_direct_merge` (2724-2912) | `pr_merge` | journal `direct_merge` (PR 5) | item 4, done |

- Row 1 runs **before** rows 2-5, including the direct merge.
- Rows 2 and 3 share one closure (5232-5345).
- Rows 3 and 4 `break 'landing_loop` after one entry unless `--wait` is given (row 4 always breaks, 5664; row 3 breaks without `--wait`, 5510). `queues_one_entry` (4471-4472) sizes the JSONL totals to match.
- **Four persisted things** carry these changes:
  - two config slots;
  - the *Completed* states of the `pipeline_start` and `squash_disable` hand-offs, held in the same slot;
  - the operation-record args `gitlab:<action>` + identity.

## 1. The remote changes

### 1a. Where the settings come from

| setting | source | line |
|---|---|---|
| `auto_merge_on_land` | `provider == GitLab && (--auto-merge \|\| config.defaults.gitlab.auto_merge_on_land)` | land.rs:4298-4299; flag main.rs:339, 817; config getter config.rs:1323-1324 (field config.rs:151, set by `gg setup` setup.rs:227) |
| `merge_trains_enabled` | `provider.get_project_merge_settings()` → `glab api projects/:id` → `merge_trains_enabled` (required bool; a missing or invalid value is an error). GitHub returns the default (false). | land.rs:4353, 4359; provider.rs:549-555; glab.rs:917-956 |
| `squash` | `!--no-squash` (main.rs:341-343, 814). Project policy: `squash_option` from the same `projects/:id` read. `no_squash_refusal` (land.rs:1603-1618) refuses `--no-squash` when the option is `always` (Require), or unknown or missing ("Could not establish…"). The check runs at startup (4354-4358) and again inside the squash segment and its recovery. | |
| MR-level `squash` | `LandingMergeRequest.squash`, read via `read_landing_merge_request` (`glab api projects/:id/merge_requests/N`, glab.rs:978) | |

### 1b. Provider and glab methods (argv)

All are wrapped in `change_point::run(<point>, "#N")`.

| change | layer | signature | argv / API | failure classification |
|---|---|---|---|---|
| squash disable | glab.rs:588-614 (called directly, no `Provider` method) | `pub(crate) fn disable_mr_squash(mr_number) -> Result<LandingMergeRequest>` | `glab api --method PUT projects/:id/merge_requests/N -f squash=false`. The updated MR JSON is parsed and returned. | **unclassified**: a plain `GgError::GlabError("Failed to disable squash…")`, never `ProviderRejected` (see §9 B2) |
| pipeline start | glab.rs:1027-1056 (called directly) | `pub(crate) fn start_mr_pipeline(target_project_id, mr_number) -> Result<u64>` | `glab api -X POST projects/<target_project_id>/merge_requests/N/pipelines`, returns `id` | `provider_error::mutation_failure_error`: Rejected only when stderr matches refusal text or GitLab's refusal-code regex (`classify_mutation_failure`, provider_error.rs:21-49). Otherwise unknown. The integration fake's `rejected` mode ("Pipeline filtered out by workflow rules", no status) is **unknown**, and test 4812 pins uncertain. |
| train add (queue + requeue) | provider.rs:562-575 → glab.rs:1072-1102 | `add_to_merge_train(number, squash, expected_head) -> Result<AutoMergeResult>` | `glab api -X POST projects/:id/merge_trains/merge_requests/N -f sha=<head> -f auto_merge=true -f when_pipeline_succeeds=true -f squash=<bool>`. A 409 whose stderr has "409", "already" and "Auto-Merge" maps to `Ok(AlreadyQueued)`. | `mutation_error`; a 422 is Rejected (provider_error.rs test :263) |
| auto-merge | provider.rs:454-472 → glab.rs:655-704 | `auto_merge_pr_when_pipeline_succeeds(number, squash, delete_branch=false, expected_head) -> Result<AutoMergeResult>` | `glab api --method PUT projects/:id/merge_requests/N/merge -f merge_when_pipeline_succeeds=true -f sha=<head> -f should_remove_source_branch=false -f squash=<bool>`. Same 409 → `AlreadyQueued`. | `mutation_error` |
| (direct merge, item 4) | glab.rs:618-640 | `merge_mr(n, squash, delete_branch, expected_head)` | `glab mr merge N --yes --sha <head> [--squash]`. **No `--auto-merge=false`** (see §9 B1). | `mutation_error` |

Reads used around these changes:
- `read_landing_merge_request` / `validate_landing_merge_request` / `validate_mr_before_landing` (glab.rs:978-1025);
- `get_merge_train_status`, `find_merge_train_car` (merge-train API GETs);
- `get_pr_info` → `glab mr view N --output json`. Its `auto_merge` comes from `merge_when_pipeline_succeeds` (glab.rs:76, 398).

### 1c. Sequences

Shared names in the sequences below:
- **"the checkpoint"** = `finish_land_segment`.
- **"approval"** = `require_fresh_approval`.
- **"identity"** = `pipeline_identity_matches` (land.rs:3654-3663). It compares iid, target_project_id, source_project_id, source_branch, sha (head) and target_branch.

**Squash disable.** Runs per entry, before any queue or merge. `execute_squash_segment` (3819-3951):
1. `read_landing_merge_request` + validate. If `!mr.squash`, return Ok: no segment, no PUT.
2. Refuse when any `gitlab_landing_attempt` exists: "another GitLab landing recovery is still active" (3834-3841).
3. `before_squash` = the checkpoint closes the previous segment.
4. Build `PipelineIdentity`. Any missing project id, branch or sha is an error. Require source branch == the entry branch, and a valid OID.
5. `begin_land_segment(args + squash_identity_args)`. The args are `gitlab:squash_disable`, `gitlab:stack=`, `gitlab:target_project=`, `gitlab:mr=`, `gitlab:source_project=`, `gitlab:source_branch=`, `gitlab:source_oid=`, `gitlab:target_branch=` (3386-3397, 3666-3670).
6. **Marker first:** `set_gitlab_landing_attempt(Attempted)` (3890). **Then the barrier:** `mark_touched_remote_before_attempt` (3891). This is the reverse of spec §2 and of `arm_gitlab_queue_attempt`.
7. Revalidate (3892-3909): project settings + `no_squash_refusal`, MR re-read + validate + identity. If `!fresh.squash` → `Ok(false)`. Then approval → `Ok(true)`.
8. If not `Ok(true)`: clear the barrier, `finalize_proven_noop_by_id`, clear the marker, then return `Ok(())` or the error (3910-3920).
9. `disable_mr_squash`. **Err** → `pending_marker_error(GitLabLanding, "squash update for MR !N is unresolved: {err}; gg will not resubmit it")` (3922-3931). The marker stays Attempted and the segment stays **Pending**: no finalize, no in-run forge read.
10. The response must validate, match the identity and show `squash == false`. Otherwise `RemoteMutationUncertain("GitLab returned an unverified squash update for MR !N")` (3932-3938). The marker stays Attempted and the segment Pending.
11. Marker → `Completed` (save, 3940-3941). Finalize the segment with `[PrSquashUpdated{N, squash:false}]`, touched (3942-3948). Emit the JSONL `squash_checkpoint` (3949). **Clear the marker** (3950).

**Pipeline start.** Trains on and `--wait` only. `execute_pipeline_segment` (3971-4125):
1. If a hand-off exists: it must be for this MR, return its `source_oid` (3981-3988).
2. Read + validate the MR. `pipeline_is_missing` (3641-3652) is true only when `detailed_merge_status == "ci_must_pass"` and `head_pipeline == null`. Otherwise return the head.
3. `before_pipeline` = the checkpoint. Build the identity (same checks as squash).
4. `begin_land_segment(args + pipeline_identity_args)` (4031). **Marker first** (`set_gitlab_landing_attempt(Attempted)`, 4046-4051), **then the barrier** (4052-4056).
5. Revalidate (4057-4069): re-read, validate, identity, still missing → approval.
6. `start_mr_pipeline` only if `Ok(true)`.
7. If not sent, or the error `is_not_applied`: clear the barrier, finalize untouched with `[]`, clear the marker, return (4075-4093).
8. **Unknown error** → `pending_marker_error(GitLabLanding, "pipeline creation for MR !N is unresolved: {err}; gg will not resubmit it")` (4094-4105). The segment stays **Pending**; no in-run forge read.
9. **Ok(id)** → marker `Completed{pipeline_id}` (save, 4106-4113). Finalize touched with **no effect** (4114-4118). Emit `pipeline_checkpoint`. Keep `PipelineHandoff` in memory (4119-4124).
10. **The Completed marker stays on disk.** It is the hand-off that binds the later queue to the identity. Who clears it is in §2a.

**Merge-train queue** (5232-5345, inside the `queue_result` closure):
1. Optionally the pipeline segment (`--wait`).
2. Queue identity:
   - from the hand-off: `validate_pipeline_handoff_before_queue` (3953-3969, one more MR read) plus a match against `landing_identity`;
   - otherwise `QueueIdentity::from_mr(validate_mr_before_landing)`.
3. `verify_landing_identity` → approval → the checkpoint.
4. `begin_land_segment(args + merge_train_queue_args(stack, N, base, "queue_merge_train", identity))` (3306-3333: `gitlab:queue_merge_train`, `gitlab:stack=`, `gitlab:mr=`, `gitlab:target_branch=`, then whichever of `target_project`, `source_project`, `source_branch`, `source_oid` are known).
5. `arm_gitlab_queue_attempt(MergeTrain, queue_attempt(...))` (3197-3260): **barrier, then marker**. If the marker save fails: retract the barrier, `finalize_proven_noop_by_id`, best-effort clear, and `DurabilityCheckpoint("…no request was sent and operation X was finalized as a no-op; it is safe to retry")`.
6. `provider.add_to_merge_train(N, squash, landing_identity.head_sha)` (5313-5314).
7. The checkpoint (finalize, committed + touched, no effect) **before** the outcome is inspected (5315-5321).
8. `LandingMutation::new(..., "merge-train queue", op, "the merge-train queue attempt marker remains authoritative", "it will not be retried automatically").combine(...)` (5323-5345), with `forget = clear_gitlab_merge_train_queue_attempt`, `resolve = resolve_after_unknown(GitLabTrainQueue)` and `completed = Queued`.
9. Ok → landed action `queued` / `already_queued` (5352-5368).
   - Without `--wait`: break.
   - With `--wait`: release the lock → `wait_for_merge_train_completion` (6882-) → re-lock + reload config → `recover_pipeline_after_lock` (unless a requeue marker stays, 5390-5408) → `clear_pipeline_handoff_after_terminal` → `record_merged_effect_durable` in a fresh segment → `complete_merged_entry(expected_operation_id = None)`.

**Requeue** (wait loop, 7148-7189 → 2937-3073). The decision is `merge_train_drop_action` (1636-1652): open, train Idle, `!auto_merge`, and the head moved since queueing → Requeue. The function:
1. Takes its own lock and does `Config::load`.
2. `resolve_land_marker_kinds([GitLabTrainQueue])`.
3. Refuses if `gitlab_landing_attempt` is set ("GitLab pipeline recovery is pending; restart Land before requeueing").
4. Stack fingerprint check, MR re-read, source-branch check, approval.
5. Segment with `requeue_merge_train` args, then `arm_gitlab_queue_attempt(MergeTrain, "requeue_merge_train")`.
6. `add_to_merge_train`, then the checkpoint.
7. A **hand-rolled copy of `combine`** (3022-3072) with its own wording: "requeue attempt marker remains authoritative", "gg will not retry the POST automatically", "Rerun `gg land` or run `gg reconcile`, which settles it from GitLab". It uses `resolve_after_unknown(GitLabTrainQueue)` and `unknown_outcome_error("merge-train requeue for MR !N", "GitLab", …)`.
8. The wait loop turns any `Err` into `GgError::Other` and stops (7181-7188).

**Auto-merge** (5541-5665):
1. `validate_mr_before_landing` → identity → `verify_landing_identity` → approval → the checkpoint.
2. Segment with `queue_auto_merge` args. `arm_gitlab_queue_attempt(Landing)`: barrier, then marker into `gitlab_landing_attempt`.
3. `provider.auto_merge_pr_when_pipeline_succeeds(N, squash, false, head)`, then the checkpoint.
4. `LandingMutation("auto-merge queue", "the auto-merge attempt marker remains authoritative", "it will not be retried automatically").combine(forget = clear_gitlab_landing_attempt, resolve = resolve_after_unknown(GitLabLanding), completed = Queued)`.
5. Ok → action `queued` / `already_queued`. Error → `finish_land_segment_after_error` + action `error`. `DurabilityCheckpoint` / `RemoteMutationUncertain` → `return Err`. Then always `break`.

**Order relative to the direct merge:**
- The squash PUT precedes every merge path in the same entry.
- Trains and auto-merge exclude the direct merge (if / else-if / else).
- Trains win over auto-merge.
- The direct merge never runs for an entry that queued.

**Startup** (land.rs:4296-4512):
1. `resolve_land_markers` (4316; `LAND_MARKERS` = DirectMerge, GitLabLanding, GitLabTrainQueue, LandMaintenance; 2559-2564).
2. For GitLab: `drop_moot_pipeline_handoff` (4333-4335, 3587-3618).
3. Then, by slot action (4336-4351):
   - `squash_disable` → `recover_squash_attempt` (3765-3817);
   - otherwise → `recover_pipeline_attempt` (3454-3507), which errors on any action other than `pipeline_start` via `validate_pipeline_operation`.
4. A recovered squash checkpoint is emitted after the JSONL `Start` and then cleared (4506-4510). A recovered pipeline hand-off emits `pipeline_checkpoint` (4511-4514, call 4512).
5. Only then: project settings, `no_squash_refusal`, the trains banner.

## 2. Persisted state

### 2a. Config slots

**Type.** `GitLabLandingAttempt` (config.rs:417-438) has these fields:
- `mr_number`, `action: String`, `operation_id`;
- `state: Attempted|Completed` (default Attempted; enum 408-415);
- optional `target_project_id`, `source_project_id`, `source_branch`, `source_oid`, `target_branch`, `pipeline_id`.

**Slots** (one per stack each; config.rs:478-484):
- `StackConfig.gitlab_landing_attempt`;
- `StackConfig.gitlab_merge_train_queue_attempt`.

**Accessors.** Each is one durable `update_transactionally` save:
- `set_gitlab_landing_attempt` / `clear_gitlab_landing_attempt` (1213-1236);
- `set_gitlab_merge_train_queue_attempt` / `clear_gitlab_merge_train_queue_attempt` (1238-1261).

Both slots exist since v0.10.11, with every action. `action: "direct_merge"` appears only as a test literal: config.rs:2089 and operations.rs:2624. No release writes it.

**`gitlab_landing_attempt` writers and clearers:**

| action | written (state) | cleared / changed by |
|---|---|---|
| `squash_disable` | execute_squash_segment: Attempted 3890, Completed 3941 | clear 3915 (no-op), 3950 (done); `recover_squash_attempt` 3777 (unattempted), → Completed 3812; startup clear after emitting 4509; `recover_pipeline_after_lock` 3560; `resolve_gitlab_handoff` (Completed or None, recovery.rs:895-898); discard recovery.rs:1440 |
| `pipeline_start` | execute_pipeline_segment: Attempted 4047, Completed{pipeline_id} 4109 | clear 4088 (unsent); `recover_pipeline_attempt` 3482 (unattempted); `clear_pipeline_handoff_after_terminal` 3620-3639 (merged/closed after refresh 4437-4451 (call 4445), readiness Merged 4960, wait Ok 5412); `settle_completed_pipeline_handoff` → None on terminal or moved identity (recovery.rs:1030-1032), called from `drop_moot_pipeline_handoff` and reconcile; `resolve_gitlab_handoff`; discard |
| `queue_auto_merge` | `arm_gitlab_queue_attempt` 3227-3229 (Attempted only) | `combine` forget 5620; arm rollback 3247-3250; `resolve_gitlab_queue` on non-Undetermined (recovery.rs:733-739); discard |

**`gitlab_merge_train_queue_attempt` writers and clearers:**

| action | written | cleared by |
|---|---|---|
| `queue_merge_train` | arm 3224-3226 | `combine` forget 5335; arm rollback; `resolve_gitlab_queue`; discard |
| `requeue_merge_train` | arm (from 2999-3013) | hand-rolled clear 3027-3044; `resolve_gitlab_queue` (via `resolve_land_marker_kinds` at the start of the next requeue 2951, `recover_pipeline_after_lock` 3540, or startup); discard |

**Other code that reads or protects the slots:**
- Op-pruning GC roots: both slots' `operation_id` (operations.rs:808-821, `land_recovery_ids`; test operations.rs:2599).
- `Config::remove_stack` (config.rs:920-927) drops them with the stack's config entry. The journal retain there lists only `ReviewCreation | DirectMerge`.
- unstack does not touch them (unstack.rs:968-969 is a test literal).
- Requeue guard 2958-2964. Squash guard 3834-3841. `preserve_requeue_error` 5390-5397.

### 2b. Operation records

| change | args (`gitlab:` prefix) | barrier | effect | on NotApplied / no-send |
|---|---|---|---|---|
| squash | `squash_disable`, `stack`, `target_project`, `mr`, `source_project`, `source_branch`, `source_oid`, `target_branch` | after marker | `PrSquashUpdated{number, squash:false}` | barrier cleared, `finalize_proven_noop_by_id` (untouched) |
| pipeline | `pipeline_start` + same identity (3386-3397) | after marker | **none** (Completed is finalized touched with `[]`) | barrier cleared, finalized untouched |
| train queue | `queue_merge_train`, `stack`, `mr`, `target_branch` + optional identity | before marker | **none** ("no `PrQueued` variant", land.rs:4292-4295) | rejection: committed **touched** (finalized before combine) |
| requeue | `requeue_merge_train`, … | before marker | none | same |
| auto-merge | `queue_auto_merge`, … | before marker | none | same (pinned: `assert_failed_landing_attempt_is_committed`, integration land.rs:5853, used at 5886/5896) |

**Recovery validates the records strictly:**
- `validate_pipeline_operation` (3399-3432) requires all of:
  - same id, kind Land, schema ≤ current;
  - status Pending, Committed or Interrupted;
  - exactly one action marker (`has_single_gitlab_action_marker` 3272-3283 over `GITLAB_ACTION_MARKERS` 3262-3268);
  - exact identity args (`has_exact_gitlab_identity` 3286-3304);
  - no effects;
  - `pipeline_id` present iff Completed.
- `validate_squash_operation` (3672-3716) is the same shape, with effects `[]` or exactly `[PrSquashUpdated]` when Completed, and touched when Completed.
- Failure text: "Operation X has conflicting GitLab {pipeline|squash} identity or effects".
- Queue markers are *not* validated this way. The resolver only uses `cited_segment` with `gitlab_cites` = [`gitlab:<action>`, `gitlab:mr=N`] (recovery.rs:811-816).

### 2c. Recovery (recovery.rs)

**Listing** (`stack_markers` 247-271; order within a stack: review creations, direct merge, **GitLabLanding**, **GitLabTrainQueue**, follow-ups, maintenance):

| slot / state | listed? | kind | key | review | summary |
|---|---|---|---|---|---|
| landing `queue_auto_merge` (any state) | yes (`landing_attempt_pending` 123-127) | `gitlab_landing` | operation_id | mr | `auto-merge queue of !N` |
| landing `pipeline_start` Attempted | yes | `gitlab_landing` | op | mr | `pipeline creation of !N` |
| landing `squash_disable` Attempted | yes | `gitlab_landing` | op | mr | `squash update of !N` |
| landing `pipeline_start` **Completed** | **no**. It appears only through `completed_pipeline_handoffs` (1350-1365, in `resolve_all_detailed` 1339 and `provider_free_verdicts`) when moot or untrusted. | `gitlab_landing` | op | mr | `pipeline hand-off of !N (pipeline <id>\|unknown)` |
| landing `squash_disable` **Completed** | **never**: neither reconcile nor `--discard-pending` sees it; only land clears it | – | – | – | – |
| train slot (queue or requeue) | yes | `gitlab_train_queue` | op | mr | `merge-train queue of !N` (the same text for a requeue) |

- `list_markers` (129-157) adds journal stacks only for LandMaintenance, ReviewCreation, ReplacementFollowup and DirectMerge (143-150). The GitLab kinds must be added there.
- Names: `gitlab_landing` / `gitlab_train_queue` (78-79). Labels: "GitLab landing request" / "merge-train queue" (91-92).
- `ChangeKind::GitLabLanding` / `GitLabTrainQueue` already exist (journal.rs:27-29, 41-42, name test 181-182).
- Stale doc: recovery.rs:58 says `GitLabLanding` is "`gitlab_landing_attempt` with action `queue_auto_merge`"; it is all three actions.

**Dispatch** (`resolve` 469-481): `GitLabLanding` goes to `resolve_gitlab_handoff` if the slot's current action ≠ `queue_auto_merge`. Otherwise it, and `GitLabTrainQueue`, go to `resolve_gitlab_queue`.

**`resolve_gitlab_queue`** (688-743):
1. Pick the slot (train or landing) with `operation_id == key`, else **NotApplied**.
2. `recorded_unattempted` (789-794: the cited segment is the record's own id, `!touched_remote`, no effects) → `queued = false`, with **no forge read**.
3. Otherwise `read_review` (562-578, `get_pr_info` = `glab mr view`). Error → **Undetermined** "MR !N could not be read ({err})" or "the provider answered for !M instead of !N".
4. `gitlab_queued` (748-786), with `same_head = head_matches` (a recorded `source_oid` of `None` matches any head, for v0.10.11 markers):
   - Merged → `same_head`.
   - Open/Draft at the same head → `auto_merge` (`merge_when_pipeline_succeeds`) true → queued. Otherwise, for the train only, `find_merge_train_car(N, target_branch or base)`: any car, including idle → queued. A train read error → **Undetermined** "the merge train for !N could not be read ({error})".
   - Anything else → not queued.
5. `settle_operation(Applied(None) | NotApplied)`, clear the slot → **Completed** / **NotApplied**.
   - Auto-merge never reads the train: an unreadable train still gives NotApplied (test recovery.rs:2398).

**`resolve_gitlab_handoff`** (838-902), for `pipeline_start` and `squash_disable` Attempted:
1. `recorded_unattempted` → outcome None (NotApplied), no read.
2. Otherwise `read_landing_merge_request` (a raw API read, not `mr view`):
   - read error → **Undetermined** "MR !N could not be read ({error})";
   - iid mismatch → **Undetermined** "GitLab answered for another MR instead of !N".
3. Squash: `!mr.squash` → Completed (pipeline_id None). Otherwise NotApplied.
4. Pipeline, `handoff_pipeline` (908-942):
   - MR not at the recorded head → **Undetermined** "MR !N is no longer at the recorded head {sha|(unknown)}";
   - `head_pipeline` null → NotApplied;
   - an object with `id` and (no sha, or sha == head) → Completed(id);
   - a mismatched sha → **Undetermined** "MR !N has a head pipeline that does not match the recorded head";
   - anything else → **Undetermined** "MR !N reports no readable pipeline state".
5. NotApplied → `settle_operation(NotApplied)`, slot = None.
6. Completed → `settle_operation(Applied(squash ? PrSquashUpdated : None))`. The slot becomes **Completed hand-off** with `pipeline_id`. **It is not cleared**: land resumes it.
7. No identity check here beyond the head (squash does no head check at all).

**`settle_completed_pipeline_handoff`** (961-1037), for a Completed `pipeline_start` only:
1. Incomplete identity → Undetermined (reason = error text).
2. `validate_pipeline_operation`: invalid or untouched → keep the reason. A valid, uncommitted record → `settle_operation(Applied(None))`.
3. With `read_forge`:
   - MR unreadable → **Undetermined** "MR !N could not be read ({error})";
   - merged or closed, or identity mismatch → settle Applied (if the record is valid), slot = None → **Completed** (moot).
4. Live and valid → `None` (not reported). Invalid → **Undetermined** (reason).
5. `read_forge` is true from land (`drop_moot_pipeline_handoff`) and from reconcile on GitLab (1338); false provider-free.

**Land-side recovery on top of the resolver:**
- **`recover_pipeline_attempt`** (3454-3507). Attempted + touched → `pending_marker_error("pipeline creation for MR !N is unresolved; gg will not resubmit it")`. This path is only reachable if the resolver left it, i.e. Undetermined has already returned. Attempted + untouched → finalize untouched + clear. Completed → requires touched, finalizes if needed, returns the hand-off.
- **`recover_squash_attempt`** (3765-3817):
  - Attempted + untouched → `finalize_proven_noop_by_id` + clear → None.
  - Attempted + touched (the resolver normally settles it first) → re-read the project policy and the MR. If the identity does not match, or squash is still on → `pending_marker_error("squash update for MR !N is unresolved: {error}; gg will not resubmit it")`. Otherwise mark it Completed.
  - Then `finish_squash_operation` (finalize with `[PrSquashUpdated]`, touched) → `Some(N)` → the caller emits `squash_checkpoint` and clears.

**Land in-run unknown**, via `resolve_after_unknown` (2633-2656): resolve this stack's one marker of `kind`; save unless Undetermined. Then `unknown_outcome_error` (2660-2683) produces:
- **NotApplied** → `Other("{action} failed: {err}; GitLab shows it was not applied, so it is safe to retry")`
- **Completed** → `combine` returns `completed()` = `Queued` (land continues, action `queued`)
- **Undetermined** → `Other("Remote mutation outcome is uncertain: {action} is unresolved after provider error for operation {op}: {err}; {reason}. Run `gg reconcile --dry-run` to inspect, or `gg reconcile --discard-pending` to abandon it.")`
- **resolve Err** → the same, with "re-reading GitLab failed: {error}"

All four are `GgError::Other`: a per-entry `action:"error"`; land does not `return Err`.

`combine`'s other arms (2509-2537):
- Ok + finalize Err → `DurabilityCheckpoint("{action} succeeded remotely, but finalization checkpoint failed for operation X: …; {authority}; rerun `gg land`, which settles operation X from GitLab, or run `gg reconcile --dry-run` to inspect it; {retry_policy}")`.
- Ok + clear Err → `marker_clear_failed`: "… and operation X was finalized, but marker-clear checkpoint failed: …".
- Err + Err → `RemoteMutationUncertain("{action} is unresolved after provider error for operation X: {err}; finalization checkpoint also failed: …")`.

`{action}` is "merge-train queue for MR !N" / "auto-merge queue for MR !N".

**Startup Undetermined** → `undetermined_error` (528-545), a `RemoteMutationUncertain`:
```
stack 's' has 1 pending marker whose outcome could not be determined:
  - auto-merge queue of !41 (GitLab landing request): MR !41 could not be read (...)
Run `gg reconcile --dry-run` to inspect, or `gg reconcile --discard-pending` to abandon them.
```

### 2d. `gg reconcile` output (reconcile.rs)

- **Human** (`display_markers` 765-818): `  • feat: merge-train queue of !41: not applied (marker cleared)`.
  - The dry run says "(the marker would be cleared)".
  - Completed → `completed (marker cleared)`; undetermined → `undetermined (<reason>)`.
  - The pipeline hand-off line is `feat: pipeline hand-off of !42 (pipeline 4242): completed (marker cleared)` or `undetermined (...)`.
- **JSON** (`marker_output_in` 707-735): `{stack, kind:"gitlab_landing"|"gitlab_train_queue", key:<operation_id>, review:N, summary, resolution:"completed"|"not_applied"|"undetermined"|"unknown", reason, consequence, discarded}`.
- **`retry_note`** (753-764) is None for both kinds.
- **`discardable`** (684-692): Undetermined only.
- **`consequence`** (`discard_consequence`, recovery.rs:1484-1508) is set only when discardable or discarded:
  - GitLabLanding: **"the request on review N may already have been applied; check it on GitLab before the next `gg land`"**
  - GitLabTrainQueue: **"review N may already be on the merge train; check it on GitLab before the next `gg land`"**
- **No provider** (`provider_free_verdicts` 490-517): listed markers → `"unknown"`, reason `"provider unavailable"`. Completed pipeline hand-offs are checked against the record only (`read_forge=false`): an invalid one → `undetermined`, a valid one → not listed.
- **Discard** (recovery.rs:1440-1441) `take()`s the slot.
- Docs: reconcile.md:179-180 (kinds); land.md:98-114 (outcome table).
- Pinned end to end by integration land.rs:5103 (kind `gitlab_landing`, undetermined, review 42, discarded, raw marker gone).
- **There is no reconcile-output snapshot for either kind** (§5).

## 3. Code the migration deletes vs code that stays

### Deletable (item 5 only)

| item | location | note |
|---|---|---|
| `GitLabLandingAttempt{,State}` as stored type, the two `StackConfig` fields | config.rs:408-438, 478-484 | Becomes a read-only legacy type plus `#[serde(default, skip_serializing)]`, translated on load like `translate_legacy_direct_merge` (direct_merge.rs:105). |
| 4 set/clear accessors | config.rs:1213-1261 | |
| `LandingMutation::combine`, `marker_clear_failed` | land.rs:2486-2537 | Callers are only 5331 and 5616. **`LandingMutation` itself stays**: `run_direct_merge` uses `new`, `remote_success_checkpoint_failed`, `finalization_failed` and `unknown_outcome` (2744, 2760, 2762, 2819, 2901, 2903). `inspect()` stays with them. |
| `resolve_after_unknown` | land.rs:2633-2656 | Callers are only 3048, 5337 and 5622, all item 5. **Dead after item 5.** |
| `pending_marker_error` | land.rs:2614-2629 | Callers are only 3468, 3801, 3923 and 4096, all item 5. |
| `arm_gitlab_queue_attempt`, `QueueAttemptSlot`, `queue_attempt`, `queue_attempt_marker`, `clear_queue_attempt_marker` | 3076-3260 | Replaced by executor Barrier plus the caller's marker-save rollback. |
| `pause_after_queue_operation_creation` | 3135-3155 | Test hook (`GG_TEST_{QUEUE,REQUEUE,AUTO_MERGE}_OPERATION_{READY,RELEASE}`) that integration tests 3806, 3978 and 1425 depend on. Must be **kept**, moved into the Barrier checkpoint, or the tests rewritten. |
| requeue's hand-rolled combine | 3015-3072 | |
| train and auto-merge arms' arm/combine blocks | 5292-5345, 5571-5631 | |
| squash and pipeline marker writes, revalidation rollback, unknown mapping | 3876-3951, 4031-4124 | |
| `recover_pipeline_attempt`, `recover_squash_attempt`, `finish_squash_operation`, `finish_pipeline_operation` | 3434-3507, 3745-3817 | Merge into the kinds' resolver plus hand-off resume. |
| `recover_pipeline_after_lock`'s marker handling, `drop_moot_pipeline_handoff`, `clear_pipeline_handoff_after_terminal` | 3532-3639 | Rewritten around journal entries. |
| recovery.rs: `QUEUE_AUTO_MERGE`/`PIPELINE_START`/`SQUASH_DISABLE`, `landing_attempt_pending`, the `stack_markers` GitLab block, the dispatch guard, `resolve_gitlab_queue`, `gitlab_queued`, `resolve_gitlab_handoff`, `handoff_pipeline`, `settle_completed_pipeline_handoff`, `completed_pipeline_handoffs`, discard arms | 116-127, 247-271, 472-481, 688-786, 838-942, 961-1037, 1350-1365, 1440-1441 | Become `observe()` plus `resolve_journal_entry` wrappers. The hand-off listing needs a journal equivalent. |
| op-pruning slot chain | operations.rs:808-821 | Journal filter by kind. |
| `remove_stack` | config.rs:920-927 | Must also drop the GitLab kinds' entries for parity. |

### Shared; stays after item 5

- `LandingMutation` (minus `combine` and `marker_clear_failed`), `unknown_outcome_error` (also `direct_merge_not_applied` 2686-2708 and `LandingMutation::unknown_outcome`).
- `resolve_land_markers` / `resolve_land_marker_kinds` (startup), `LAND_MARKERS`, `finish_land_segment{,_of,_after_error}`, `begin_land_segment`, `record_merged_effect_durable` (train-wait merged paths 4971, 5020, 5428, 5456).
- `QueueIdentity` and `merge_train_queue_args` (still the record args). `GITLAB_ACTION_MARKERS`, `has_single_gitlab_action_marker` and `has_exact_gitlab_identity` stay only if the strict record validation stays. **Recommend keeping it**, because tests 4876/4990/5720 pin it.
- `pipeline_identity{,_args,_matches}`, `PipelineIdentity`/`PipelineHandoff`, `pipeline_is_missing`, `emit_{pipeline,squash}_checkpoint`.
- recovery.rs `recorded_unattempted`, `cited_segment`, `settle_operation`, `read_review`, `head_matches` (direct merge and maintenance use them too).

**Answer:** after item 5, `combine`, `marker_clear_failed`, `resolve_after_unknown` and `pending_marker_error` are fully dead. `LandingMutation` and `unknown_outcome_error` are **not**: the direct merge (PR 5) still formats its errors through them. Fold them into a small `landing_errors` helper, or leave them.

## 4. Crash behaviour today

### 4a. Harness coverage

From crates/gg-cli/tests/crash/ and the baseline report, "After PR 5" (docs/superpowers/reports/2026-12-03-crash-baseline.md:355-436).

| point | flow reaching it | traced points | status |
|---|---|---|---|
| `train_add` | `crash_gitlab_land_train` (flows.rs:146-155). Setup: trains on, synced 2-stack, one uninterrupted `land --all --clean` (`gitlab_train_after_first_land` 64-69), so `train_add #101` is in **setup and untraced**. Run/next `land --all --clean`, `next_runs: 2`. | `pr_base #102`, `git_push`, `train_add #102` (report 290-293) | 1 point, 3/3 converge (table 408-421) |
| `mr_squash` | **none**. No flow passes `--no-squash`; the fake MR `squash` defaults false and `squash_option` is fixed `default_off` (fake/glab:91, 143) | – | not traced |
| `mr_pipeline` | **none**. Needs trains + `--wait` + `ci_must_pass` + null `head_pipeline`; the fake has no pipelines route (it would `die("UNEXPECTED glab …")`) and always reports a `head_pipeline` object and `mergeable` (fake/glab:90-93) | – | not traced |
| `auto_merge` | **none**. No flow sets `--auto-merge` or `gitlab.auto_merge_on_land` (harness config harness.rs:178-184) | – | not traced |
| requeue (`train_add` inside `--wait`) | **none** (needs `--wait` and a push mid-wait) | – | not traced |

Other harness facts:
- `crash_gitlab_land_train` has its own `#[test]` (flows.rs:266-272), not via `crash_tests!`. The comment at flows.rs:274-275 still calls it "the ignored" flow, which is stale.
- **Nothing asserts that `train_add` appears in the train flow's trace.** Compare `direct_merge_flows_reach_merge_points` (flows.rs:373-395).
- `known-failures.toml` is header-only. There is no required-kinds list and no expected-outcome table (report 422-425).
- `MARKER_FIELDS` (oracle.rs:23-32) includes `gitlab_landing_attempt` and `gitlab_merge_train_queue_attempt`. After the next command each must be absent or empty, checked at any depth (oracle.rs:393). A Completed hand-off left behind would fail the oracle.
- **Bypass check** (oracle.rs:288-327, `World::mutating_calls_by_class` harness.rs:498-519): `api … (-X|--method) (POST|PUT|…)` counts as `forge`. Squash PUT, pipeline POST, train POST and auto-merge PUT each make exactly one mutating call per point, so a new flow would pass.
- **Fake gaps** (differential fake/glab, shared with crash). Confirmed by grep:
  - `mr_json` has **no `target_project_id` / `source_project_id`**, so the squash and pipeline identity builders would fail ("missing target project").
  - No `pipelines` POST route.
  - `merge_when_pipeline_succeeds` is hardcoded `False` (91).
  - The auto-merge PUT is routed to `do_merge` and **merges immediately** (203-206).
  - The train POST merges immediately (199-202).
  - `mr merge` merges immediately, with no auto-merge default (184-186).
- **Crash flows for squash, pipeline, auto-merge and a "queued but not merged" state need a fake-extension task first.**

### 4b. Phase semantics per change (today's code, by reading)

`change_point::run` phases are `before_apply`, `after_apply` (applied, abort) and `lost_response` (applied, then `RemoteMutationUncertain` in the same run). The oracle crashes all three (oracle.rs `Phase::ALL`).

| change | before_apply → next land | after_apply → next land | lost_response (same run) |
|---|---|---|---|
| train queue | Marker Attempted, segment pending + touched. `resolve_gitlab_queue`: open at the head, not auto-merge, no car → NotApplied, settle, clear → requeued. **Converges.** | Fake: merged at the head → Completed → "already merged" path. Real GitLab: car on train or `auto_merge` → Completed; the loop would POST again → 409 `already_queued`. | finalize → `combine` → `resolve_after_unknown` → Completed → `queued` |
| requeue | Same as the queue. The rerun is a fresh `gg land` (not inside the wait), so it queues from the main loop. | Same. | hand-rolled → Completed → `Queued` |
| auto-merge | Same as the queue (auto-merge kind: no train read). | Fake: merged → Completed. Real: open + `merge_when_pipeline_succeeds` → Completed; the rerun re-PUTs → 409 → `already_queued`, or a merge if the pipeline already passed. | → Completed → `queued` |
| squash | Marker Attempted, touched, segment Pending. The resolver reads `squash`: still on → NotApplied → the rerun PUTs again (pinned: 2 PUTs, test 5651). | Squash off → Completed hand-off with `PrSquashUpdated` → `recover_squash_attempt` → finalize, emit `squash_checkpoint`, clear → the entry's segment sees `!squash`, no PUT (pinned: 1 PUT, 5617). | **No in-run read.** `pending_marker_error` → `RemoteMutationUncertain` → land stops (`return Err`); the next land resolves as after_apply. |
| pipeline | Same shape. `head_pipeline` null → NotApplied → recreate. | `head_pipeline` at the head → Completed hand-off with id → resume → queue (pinned: 1 POST, 4686). | **No in-run read.** Stop with Uncertain; the next land resolves. |

- Crash **between the marker and the barrier** (squash and pipeline only, because their order is reversed): marker Attempted, segment pending, untouched → `recorded_unattempted` → NotApplied, no read.
  - The executor flips the order to barrier → entry. A crash between those leaves a pending touched segment and no entry, which is the spec §2 "barrier with no entry" state.
- `after_settle` is never crashed. These paths call no `settled()`.
- Squash and pipeline have a **post-apply checkpoint chain** (Completed save → finalize → JSONL emit → clear). A failure there is a `DurabilityCheckpoint` or a broken pipe. Tests 4838 and 6322 pin "completed hand-off survives, restart emits the checkpoint".

## 5. Differential suite

**Flows:**
- `diff_land_gitlab_train_request_fails_once` (flows_regressions.rs:212-233). Trains on, one 500 on the train POST, `land --json` twice, snapshot.
- `diff_land_gitlab_train_clean` (653-670). 2-MR train, `land --all --clean --json` ×3.
- **No differential flow** runs auto-merge, `--no-squash`, `--wait` or a pipeline on GitLab.

**`expected-differences.toml`:**
- `land_gitlab_train_clean` (154-158). Intended, owner-approved 2026-12-04. The candidate retargets and queues !102, then adopts it as merged and cleans; v0.10.10's second run fails.
- Nothing about squash, pipeline or auto-merge, and no crash or marker entries.

**Compat fixtures.** All are v0.10.11; nothing exists for v0.10.13:

| fixture | slot | action | op | notes |
|---|---|---|---|---|
| `v0.10.11/gitlab-auto-merge-attempt` | landing | `queue_auto_merge` Attempted, mr 101 | `op_1000000005000_…006` | `setup_gitlab_auto_merge_attempt` flows_compat.rs:129-142 (timeout on the `/101/merge` PUT) |
| `…-without-source-oid` | landing | same | same | `strip_source_oid` 233-236 |
| `v0.10.11/gitlab-queue-attempt` | train | `queue_merge_train` Attempted, mr 101 | `op_1000000003000_…004` | `setup_gitlab_queue_attempt` 144-156 (500 on the train POST) |
| `…-without-source-branch` | train | same | same | `strip_source_branch` 238-241 |

- Cases flows_compat.rs:284-314; `compat_tests!` 469-472. Each runs `compat_loads_and_ls_json_succeeds`, `compat_sync_completes` and `compat_land_completes`; `compat_land` (423-443) only asserts exit 0 and a null `land.error`.
- **No pipeline or squash hand-off fixture.** No `pipeline_id`.
- **No `reconcile-dry-run.json`** for any GitLab fixture. `RECONCILE_SNAPSHOTS = &[V01013_DELETIONS]` (flows_compat.rs:346).
- Provider-call counts are not part of the snapshot. They are pinned only by integration tests (§6).

## 6. Tests pinning today's behaviour

From a read-only sweep; I spot-checked 4686, 5103, 5617, 5908, 5971, 6303 and recovery 2345/2445/2496/4726. **Raw** = reads or seeds `stacks.<s>.gitlab_landing_attempt` / `gitlab_merge_train_queue_attempt` directly, and must move to a journal helper.

### Integration (crates/gg-cli/tests/integration_tests/land.rs)

**The `write_fake_land_glab` fake** (237-781) counts provider calls in these files:

| file | counts |
|---|---|
| `$GG_FAKE_SQUASH_DISABLED.attempts` | squash PUT |
| `$GG_FAKE_RETARGET_PIPELINE.attempts` | pipeline POST |
| `$GG_FAKE_QUEUED.attempts` | `merge_when_pipeline_succeeds=true`, i.e. the auto-merge PUT |
| `$GG_FAKE_MERGED.landing-requests` | every queue / merge request |
| `$GG_FAKE_LANDING_REQUEST_FAIL.attempts` | requeue |

- The fake also **greps `.git/gg/operations/*.json`** for `gitlab:pipeline_start` / `gitlab:squash_disable` / `"status": "pending"`. The record args must keep these strings.
- Raw helpers: `gitlab_landing_attempt` 1386, `pipeline_operation` 1396, `repoint_completed_pipeline_handoff_to_first_entry` 1509 (edits the raw marker + record args), `queue_marker` 3950, `QueueActionCase.marker_field` 3932, `edit_land_config` 10286.

**Provider-call counts (at most once)**

| test | line | pins |
|---|---|---|
| `test_land_gitlab_pipeline_uncertainty_is_restart_safe` | 4686 | first run "Remote mutation outcome is uncertain" + "gg reconcile"; record pending + touched; retry: no "uncertain", pipeline `.attempts`==1 |
| `test_land_gitlab_waiter_reacquire_resolves_foreign_pipeline_uncertainty` | 4563 | pipeline `.attempts`==1 |
| `test_land_gitlab_waiter_reacquire_after_foreign_lost_queue_response_sends_no_second_post` | 4624 | queue `.attempts`==1; raw train marker null |
| `test_land_gitlab_completed_handoff_survives_stale_null` / `test_land_gitlab_accepts_merged_results_pipeline_response` | 4763 / 4787 | `.attempts`==1 |
| `test_land_gitlab_pipeline_recovery_rejects_conflicting_identity_or_operation` | 4876 | corrupt record or raw marker → retry fails, no "will not be resubmitted", `.attempts` stays 1 |
| `test_land_gitlab_ambiguous_applied_squash_reconciles_without_second_put` | 5617 | squash PUT `.attempts`==1; marker none |
| `test_land_gitlab_squash_veto_noop_and_unapplied_ambiguity_fail_closed` | 5651 | unapplied ambiguity → squash PUT **2** |
| `test_land_gitlab_squash_recovery_rejects_corrupt_foreign_terminal_and_handoff` | 5720 | squash `.attempts`==1 (raw `operation_id`, sets raw `action`) |
| `test_land_gitlab_auto_merge_lost_response_recovery_is_at_most_once` | 5908 | action `queued`, marker none, `.attempts`==1, rerun keeps 1 |
| `test_land_gitlab_merge_train_lost_response_restart_is_at_most_once` | 5971 | raw hand-off action/state/op; queue `.attempts`==1; raw train marker null |
| `test_land_gitlab_auto_merge_success_clears_attempt_after_finalization` | 6063 | `queued` / `already_queued`; PUT 1; marker none |
| `test_land_gitlab_requeue_tracks_the_final_validated_head` | 3768 | requeue 1; exact `.order` `poll`/`validation`/`post`/`poll` |
| `test_land_gitlab_unknown_requeue_failure_is_resolved_from_gitlab` | 4260 | exact requeue args list; raw marker fields; "MR !41" + "shows it was not applied"; requeue 1; marker null |

**Raw-field and record-shape tests** (besides the rows above)

| test | line | pins |
|---|---|---|
| `test_land_gitlab_auto_merge_all_wait_rechecks_approval_before_queue` | 2714 | "MR !41 is not approved"; `gitlab_landing_attempt` none |
| `test_land_gitlab_merge_train_wait_rechecks_approval_after_validation_before_initial_queue` | 2748 | both raw slots null; exact `validation_order` and `validation_reads` |
| `test_land_gitlab_merge_train_requeue_rechecks_approval_after_final_validation` | 3727 | raw train slot null; `.order` |
| `test_land_gitlab_requeue_durability_boundaries_precede_post_and_allow_restart` | 3806 | `GG_TEST_REQUEUE_OPERATION`; barrier fault → pending, untouched; marker fault → committed, untouched, "no request was sent" |
| `test_land_gitlab_queue_checkpoint_faults_never_dispatch_or_claim_remote_touch` | 3978 | `GG_TEST_QUEUE_OPERATION` / `GG_TEST_AUTO_MERGE_OPERATION` faults |
| `test_land_gitlab_queue_marker_without_barrier_recovers_as_unattempted` | 4049 | **seeds** the raw marker + a v0.10.11-shaped record → null, committed, untouched, no dispatch |
| `test_land_gitlab_requeue_checkpoint_failures_preserve_remote_outcome` | 4124 | raw `state=="attempted"`, op == record; the requeue texts |
| `test_land_gitlab_pipeline_revalidates_identity_immediately_before_post` / `…_wait_rechecks_approval_before_pipeline_post` | 4502 / 4526 | marker none; pipeline record committed, untouched |
| `test_land_gitlab_pipeline_post_error_is_fatal_remote_uncertainty` | 4812 | fake `rejected` (stderr with no HTTP status, so it is **Unknown**) → "Remote mutation outcome is uncertain", raw `state=="attempted"` |
| `test_land_gitlab_pipeline_checkpoint_broken_pipe_blocks_queue` | 4838 | raw `state=="completed"` |
| `test_land_gitlab_{startup,readiness}_merged_handoff_clears_before_later_entry`, `…startup_closed…` | 4938 / 4954 / 4973 | marker none |
| `test_land_gitlab_moved_head_clears_completed_pipeline_handoff` / `…recovered_handoff_with_moved_head_queues_revalidated_head` | 5018 / 5069 | raw `source_oid`; marker none |
| `test_land_gitlab_handoff_without_record_is_listed_and_discarded_by_reconcile` | 5103 | reconcile kind `gitlab_landing`, undetermined, review 42, discarded |
| `test_land_gitlab_no_squash_turns_off_mr_squash_before_queueing` | 5400 | `remote_effects == [{"kind":"pr_squash_updated","number":41,"squash":false}]`; `squash_checkpoint` with `"squash":false` |
| `test_land_gitlab_no_squash_rechecks_approval_before_put`, `…wait_no_squash_rechecks_approval_inside_squash_segment`, `…squash_approval_lookup_failure_finalizes_proven_noop` | 5442 / 5486 / 5573 | untouched no-op; marker none |
| `test_land_gitlab_untouched_squash_recovery_does_not_undo_intervening_ref_move` | 5768 | raw op id; `gg undo` refuses |
| `test_land_gitlab_no_squash_records_remote_touch_when_landing_request_fails` | 5818 | 2 records, both touched |
| `test_land_{merge_train,auto_merge}_failure_records_remote_uncertainty_before_attempt` | 5886 / 5896 | via `assert_failed_landing_attempt_is_committed` (5853): "landing request failed", committed + touched |
| `test_land_preserves_provider_and_finalization_outcomes_on_every_path` | 6303 | every `LANDING_OUTCOME_PATHS` (6119) row: raw slot null on ok/fail, otherwise attempted + op; all the combine texts |
| `test_land_jsonl_disconnect_after_squash_checkpoint_recovers_before_merge` | 6322 | raw `state=="completed"`, then key absent; start before `squash_checkpoint` |
| `test_land_gitlab_no_squash_preserves_remote_uncertainty_before_update` | 6455 | 1 record, **pending**, touched, effects empty |
| `test_land_jsonl_disconnect_after_successful_{merge_train,auto_merge}_queue_finalizes_operation` | 6385 / 6409 | committed + touched |
| `test_land_gitlab_train_request_rejected_then_rerun_queues` | 10220 | "rejected by the provider"; raw train slot null |

Other files pinning text: 3688 (`…requeue_revalidates_state…`, 1 record committed touched), 4360 (`…revalidates_between_consecutive_remote_mutations`), 4739, 4990 ("conflicting GitLab pipeline identity"), 5319 ("re-queued"), 6800-6938 (squash-policy refusals: "requires squashing", "could not establish").

### Unit

- **recovery.rs** (module 2094):
  - `ProviderFake` 2108, with a `posts()` counter.
  - `queue_config` 2320, `handoff_config` 2436.
  - `gitlab_queue_marker_asks_forge` 2345, `gitlab_train_queue_with_an_idle_car_is_completed` 2383, `gitlab_queue_markers_are_undetermined_when_gitlab_is_unreachable` 2398, `gitlab_pipeline_start_resolves_from_the_head_pipeline` 2445, `gitlab_squash_disable_resolves_from_the_squash_setting` 2496, `marker_without_optional_fields_resolves_by_number` 2531, `list_markers_skips_pipeline_handoffs_and_finished_maintenance` 4726. All assert `posts()` is empty, i.e. resolvers never mutate.
- **land.rs** (module 7330):
  - `single_gitlab_action_marker_rejects_zero_duplicate_and_conflicting_markers` 7466;
  - `exact_gitlab_identity_rejects_missing_extra_changed_and_duplicate_keys` 7492;
  - `StackConfig` literals naming both fields at 7806-7807, 7839-7840, 7885-7886, which **break at compile time** when the fields go;
  - `no_squash_*` 8853-8873;
  - `merge_train_drop_action` 8879-8932;
  - `AutoMergeResult` 9067-9118.
- **config.rs:2054** round-trips `gitlab_landing_attempt`. config.rs:2378/2384 cover `auto_merge_on_land`.
- **operations.rs:2599**: the slot op id is a GC root.
- **journal.rs:177**: the name map.
- **unstack.rs:968-969**: a literal.
- **glab.rs**: no unit test for any of the four mutating functions; parsing tests only (2132-2352).

## 7. Observable signals for `observe()`

| change | applied | absent | read | ambiguity |
|---|---|---|---|---|
| squash disable | `LandingMergeRequest.squash == false` | `squash == true` | `glab api projects/:id/merge_requests/N` (raw) | Someone else turned it off: Completed, harmless. A project `squash_option: never` may report false regardless; the precheck only sends when it read true. Today there is **no head or identity check** in the resolver, though land's `recover_squash_attempt` checks identity. A recorded `PrSquashUpdated` on the cited segment already proves it (a "recorded_effect" shortcut, unused today). |
| pipeline start | `head_pipeline` object with `id`, and `sha == recorded head` or no sha | MR at the recorded head and `head_pipeline == null` | same raw read | A pipeline from a push or someone else is adopted as ours (Completed, harmless). Head moved → Undetermined today (the moot handling exists only for Completed hand-offs). `head_pipeline` may lag the POST, so a fast re-read can see null → NotApplied → **second pipeline**. |
| train add (queue/requeue) | merged at the recorded head; or open at it with `merge_when_pipeline_succeeds`; or any merge-train car (`find_merge_train_car`, including idle) | open at the head, not auto-merge, no car; open at another head; closed; merged at another head | `glab mr view` + merge-train GET | `auto_merge=true` before the pipeline passes may show only `merge_when_pipeline_succeeds` (newer GitLab also has `auto_merge_enabled`, **not read**; to verify). Someone else queueing reads as Completed. A train read error → Undetermined. A head of `None` from v0.10.11 matches any head. |
| auto-merge | merged at the recorded head; open at it with `merge_when_pipeline_succeeds` | otherwise | `glab mr view` | With the pipeline already green, the PUT merges at once: merged → Completed (land reports `queued`). Someone else setting auto-merge reads as Completed. A cancelled auto-merge (push) reads as Absent. |
| merged (all) | `state == "merged"`, `sha`, `target_branch` | | | Merged into another target: the queue kinds ignore the target. |

Recorded-proof shortcuts available without a forge read:
- `recorded_unattempted` (no barrier) for all kinds;
- `PrSquashUpdated` on the segment for squash.

Queue and pipeline record no effect, so there is no `recorded_merge` analogue.

## 8. Convergent (spec §4) vs journaled: recommendation

| change | recompute safe? | today's pinned semantics | recommendation |
|---|---|---|---|
| squash disable | Mostly. The PUT is idempotent and land already skips when `!mr.squash` (3831). | An unknown outcome stops with Uncertain + `gg reconcile` text (docs land.md:431). 5617 pins one PUT after an ambiguous apply. `squash_checkpoint` must be emitted on restart (6322, native-client contract in skills/gg/references/recovery.md:110-116, landing-and-cleanup.md:159). Raw-marker reads in ~6 tests. | **Journal.** Barrier-only would drop the restart `squash_checkpoint` and change the in-run text, which is not a strict refactor and inverts tests. |
| pipeline start | **No.** Each POST creates a pipeline; dedup relies on reading `head_pipeline`, which may lag. | At most one POST (4686, 4876); the Completed hand-off binds the queue identity (5018, 5069). | **Journal**, with payload `{state: attempted\|completed, pipeline_id}` (spec §3 "extra states"). |
| train queue / requeue | Partly (a 409 maps to `AlreadyQueued`). | At most once (5971, 4624, 4260); in-run observe with "shows it was not applied". | **Journal.** |
| auto-merge | Partly (a 409); but a repeat after a green pipeline merges. | At most once (5908, 6063); in-run observe. | **Journal.** |

None of them qualifies for §4. Each has a marker, a resolver and pinned at-most-once tests today. Making any of them barrier-only would invert test expectations, which CLAUDE.md rules out for a patch `fix:`.

## 9. Ordinary-use bugs noticed (not fixed)

**B1. A GitLab direct merge can silently set auto-merge, and gg then treats the MR as merged.**

*Item 4 code. It also bears on the item-5 boundary. Evidence: glab 1.135 help text only. The fake cannot show it, and there is no live GitLab.*

- `glab mr merge --help` (glab 1.135.0, installed here): "When a pipeline is running, auto-merge is enabled by default. Pass `--auto-merge=false` to merge immediately." The flag listing shows `--auto-merge  Set auto-merge. (true)`.
- `glab::merge_mr` (glab.rs:618-640) sends `mr merge N --yes --sha H [--squash]` with no `--auto-merge=false`.
- **Reachable without any race.** Without `--wait`, land checks **no CI at all** before the direct merge:
  - The readiness loop with `ci_allows_landing` runs only `if wait` (4895-5088).
  - The non-wait branch checks only approval, and only for `!land_all` (5089-5141).
  - So `gg land` or `gg land --all` while the MR's pipeline is running reaches `glab mr merge`. glab sets auto-merge and, presumably, exits 0.
- **What gg then does:**
  1. `DirectMergeKind::apply` returns Ok.
  2. `run_direct_merge` records `PrMerged` and keeps the entry.
  3. `complete_merged_entry(expected_operation_id = Some)` takes `merged_head` from the attempt, with **no forge read** (land.rs:1176-1181). The `validate_merged_provider_identity` at 1182-1190 runs only when `maintenance_entry != gg_id`, and the direct path passes the same entry for both (caller 5743-5762 passes `&gg_id, pr_num` twice).
  4. Post-merge maintenance then runs on an MR that is still open: retarget the next MR onto the base, rebase and push the remaining branches, remove the mapping, queue a land deletion of the source branch.
     - Whether the clean-time deletion guard later catches the still-open MR is **unverified**; I did not read it.
- The PR 5 plan already records this as **R10, out of scope for the owner** (plan:125-128). It asks for an ordinary-use reproduction and its own `fix:`. New here: the no-`--wait` path checks no CI at all, so a reproduction needs no race.
- **Reproduce:**
  1. GitLab project, trains off, `auto_merge_on_land` false, a synced 2-entry stack.
  2. Push or retry so !1's pipeline is running.
  3. `gg land --all --clean` (or `gg land`, confirm).
  4. Expected: an error or a wait. Observed (predicted): !1 shows "Set to auto-merge", gg reports it `merged` and retargets !2.
- **Fake test:** make fake `mr merge` set `merge_when_pipeline_succeeds` instead of merging when a `ci: running` knob is set and `--auto-merge=false` is absent.
- **Fix** (its own `fix:`):
  - pass `--auto-merge=false`. Older glab may reject the unknown flag, so check the minimum supported glab version first;
  - or merge through `glab api PUT …/merge` without `merge_when_pipeline_succeeds`;
  - and/or re-read the state after the merge.
- **The item-5 paths are not affected.** They use `glab api` with explicit fields. The `pr_merge` resolver already calls "open at head with auto-merge" Undetermined, so the crash path fails closed; only the Ok path is wrong.

**B2. Every squash-disable failure is reported as an uncertain outcome.**
- `disable_mr_squash` returns a plain `GlabError` (glab.rs:601-606) instead of `mutation_error`, so a 403/422 refusal is never `ProviderRejected`.
- Land stops with `RemoteMutationUncertain` "stack 's' has 1 pending marker … squash update of !N … unresolved … Run `gg reconcile --dry-run`…".
- The next land resolves it NotApplied (squash still on) and PUTs again, which loops on a permanent refusal.
- Found by reading only. **No ordinary-use reproduction is established.** A user who may merge but not edit the MR is a guess. With the integration fake, make the squash PUT exit 1 with `403 Forbidden`: expected "rejected", predicted uncertain + reconcile guidance.
- The executor requires rejections to be classified, so the migration either fixes this or must preserve it explicitly. **Recommend** its own `fix:` before or after this PR, not inside it.

**B3. Possible (to verify, readiness code, not item 5).** `get_mr_ci_status` (glab.rs:795-822) detects success by substring:
- `"pipeline_status":"success"`, or `"head_pipeline":{` plus any `"status":"success"`.
- Pretty-printed JSON (`"status": "success"`) would never match, and any nested `"status":"success"` matches even while the head pipeline runs.
- Reproduce with a real `glab mr view --output json` capture. Only `--wait` and trains use it.

**Not bugs, noted:**
- With a green pipeline, the auto-merge PUT merges immediately and land reports `queued`; the next run completes it.
- The train-queue summary says "merge-train queue of !N" for requeues too.
- recovery.rs:58 is a stale doc comment.

**Crash-window only (labelled; for the design, not separate fixes):**
- Squash and pipeline write the marker before the barrier.
- A Completed `squash_disable` hand-off is invisible to reconcile and `--discard-pending`.
- Squash and pipeline unknown outcomes leave their segment Pending until the next land.

## 10. Open questions, risks, recommendations

1. **Entry kinds and ids.** Keep `ChangeKind::GitLabLanding` (squash, pipeline, auto-merge) and `GitLabTrainQueue` (queue, requeue), so reconcile `kind` is unchanged.
   - id `land:gitlab:<action>:<stack>:<operation_id>`; reconcile `key` = `source_operation_id`; `review = Some(mr)`; `owed = false`.
   - `target = {action, mr_number, target_project_id?, source_project_id?, source_branch?, target_branch?}`, `expected = {source_oid?}`, payload `{state: attempted|completed, pipeline_id?}` for hand-offs.
   - **Invariant:** at most one GitLabLanding and one GitLabTrainQueue entry per stack. Assert it in a test; code relies on it at 2958, 3834 and 5390.
2. **Hand-off lifetime (on_applied).** Like DirectMerge, squash and pipeline `on_applied` must **keep** the entry, marked Completed:
   - Pipeline: until terminal, moot or queued (today's clear points, §2a).
   - Squash: until `squash_checkpoint` is emitted.
   - The executor `Complete` checkpoint must not clear it. Listing rules must stay: Completed squash is never listed; Completed pipeline is listed only via the moot/untrusted check. State this clearing rule in journal.rs and recovery.rs (CLAUDE.md marker rule).
3. **In-run observe split** (PR 4 `Mode` pattern):
   - Squash and pipeline: `Mode::Execute` → `observe` returns `Unknown` with no read. The caller maps `RemoteMutationUncertain` back to today's `undetermined_error` text ("squash update for MR !N is unresolved: …; gg will not resubmit it"). Pinned by 4686, 4812, 5617; docs land.md:431.
   - Train and auto-merge: observe reads in-run (today's `resolve_after_unknown`). The caller maps `ExecOutcome::NotApplied` to the "GitLab shows it was not applied, so it is safe to retry" text.
4. **Rejection classification** (B2). The squash kind's `apply` must keep treating every error as unknown (stand-in non-rejection), or B2 gets fixed first. **Recommend preserving** it in the refactor.
5. **Segment policy per change** (caller checkpoints):
   - Queue/auto-merge: NotApplied keeps `touched_remote = true` (5853); like direct merge, do not clear it.
   - Squash/pipeline unsent or confirm-fail: **clear** touched and finalize as a proven no-op (PR 3 shape).
   - Squash/pipeline unknown: today the segment stays **Pending** + touched. That is **not** crash-only: an ordinary failed response pins it (4686 `…pipeline_uncertainty_is_restart_safe`, 6455 `…no_squash_preserves_remote_uncertainty_before_update`). **Recommend preserving Pending** (the caller's Unknown checkpoint does not finalize for these kinds). Committing it would invert those two tests and needs an owner ruling.
6. **confirm().** The squash and pipeline revalidation (policy, MR, identity, still needed, approval) runs *after* the barrier and marker today. Map it onto `confirm`:
   - "already off" / "pipeline exists" → `AlreadyDone`;
   - an error → unsent.
   - Queue and auto-merge revalidate **before** the barrier: keep that in the caller and leave `confirm` at its default. The read counts in 2748/3727/3768 pin the order.
7. **Write order flip** (marker → barrier becomes barrier → entry) for squash and pipeline. Crash-only. List it as a `fix:` in the CHANGELOG. Tests 3806/3978 (queue fault injection) already assume barrier-first.
8. **Effects.** Queue, auto-merge and pipeline have no `RemoteEffect`: use `recorded_effect() -> None`. Squash records `PrSquashUpdated`. `apply` returns `()`, so `AutoMergeResult`, the pipeline id and the updated MR (for squash verification) go through a `RefCell` on the kind. The unverified squash response must surface as an unknown, not Ok.
9. **Requeue.** It runs under its own lock and `Config::load` inside the wait loop, and resolves `GitLabTrainQueue` first. Keep the pre-resolve. Wording differs from the initial queue ("requeue attempt marker remains authoritative", "gg will not retry the POST automatically"); keep both texts (4124). There is no crash flow; accept it as harness-unreachable or add a `--wait` flow (heavy).
10. **Legacy translation.** Translate both slots on load (journal wins).
    - Hand-offs: Completed pipeline (with `pipeline_id`) and Completed squash.
    - v0.10.11 markers without `source_oid` / `source_branch` (compat fixtures). `head_matches(None)` must keep matching any head.
    - Tests that assert raw-field bytes survive an Undetermined run need a read-through helper.
    - Add a **v0.10.13 fixture** with an attempted `queue_auto_merge` and one with a Completed `pipeline_start` hand-off, plus `reconcile-dry-run.json` snapshots (PR 2/4/5 pattern).
11. **The `pause_after_queue_operation_creation` test hook.** Keep the env names and their position (after the segment exists, before both durable checkpoints), or 3806/3978/1425 break.
12. **Record validation.** Keep `validate_{pipeline,squash}_operation` and the exact-args checks: 4876, 4990 and 5720 pin "conflicting … identity" and no resubmission. The integration fake greps record args, so keep the `gitlab:<action>` arg strings byte-identical.
13. **`remove_stack`.** Add GitLabLanding and GitLabTrainQueue to the retain at config.rs:922-927 (parity: the fields died with the stack). Add both kinds to the `list_markers` journal-stack filter (143-150) and to the op-pruning roots.
14. **The GitLab fake must grow before any crash flow** (§4a): project ids in `mr_json`; a `squash: true` knob; a pipelines POST route plus `detailed_merge_status: ci_must_pass` / null `head_pipeline` knobs; an auto-merge PUT that sets `merge_when_pipeline_succeeds` (queued, not merged) when CI is pending; optionally a train that holds a car. Do it as its own task, and check that the existing differential flows stay byte-identical.
15. **Expected-outcome table.** None is needed. Queue/auto-merge "queued but not merged" converges because the rerun gets a 409 → `already_queued`. Confirm this with the new fake mode; if a flow's end state differs only by `queued` vs `merged` timing, the oracle may need the table's first entry.
16. **No live playground for GitLab** (spec §7). Validation is fakes-only. Say so in the PR body. B1 cannot be checked live.

### Suggested task breakdown (mirrors PR 5)

1. **Storage swap.**
   - `GitLabLandingAttempt` → journal entries (ids, payload, Completed-state); legacy translate on load; `skip_serializing`.
   - Accessors replaced by journal helpers; `remove_stack`, `list_markers` filter, op-pruning roots.
   - Raw-field tests switched to a helper; the `StackConfig` literals updated.
   - v0.10.13 fixtures + reconcile snapshots.
   - No behaviour change: `combine` and arm still run, but on entries.
2. **Executor: train queue and auto-merge.**
   - `GitLabQueueKind { action: QueueMergeTrain|RequeueMergeTrain|QueueAutoMerge }`: apply = `add_to_merge_train` / `auto_merge_…`, observe = `gitlab_queued`.
   - The caller maps outcomes to today's texts.
   - Delete `combine`, `marker_clear_failed`, `resolve_after_unknown`, `arm_gitlab_queue_attempt` and the requeue hand-rolled combine.
   - Keep `pause_after_queue_operation_creation`.
3. **Executor: squash and pipeline.**
   - `GitLabHandoffKind { Squash, Pipeline }` with `Mode`, `confirm` revalidation, `on_applied` keeps the entry as Completed, post-apply verification as unknown.
   - Delete `pending_marker_error` and the marker writes. Keep the record validation and the JSONL checkpoints.
4. **Resolver.**
   - `resolve_gitlab_queue_entry` / `resolve_gitlab_handoff_entry` via `resolve_journal_entry`, with the `recorded_unattempted` pre-step and `settle_operation`.
   - `settle_completed_pipeline_handoff` on entries; `discard`; reconcile listing unchanged (summaries, keys, consequence, no-provider verdicts).
   - Delete the slot resolvers.
5. **Fake extension + crash flows.**
   - Fake: project ids, squash knob, pipelines route, queued-not-merged auto-merge.
   - Flows: `crash_gitlab_land_no_squash` (trains off, `--no-squash`, synced 2-stack), `crash_gitlab_land_auto_merge` (`--auto-merge`, `next_runs` 2?), `crash_gitlab_land_train_wait_pipeline` (trains + `--wait` + missing pipeline). Keep `crash_gitlab_land_train`.
   - Add a trace assertion that each flow reaches its point (`train_add`, `mr_squash`, `auto_merge`, `mr_pipeline`). Fix the stale "ignored" comment.
   - Prove the flows pass on pre-refactor code first, as in PR 5.
6. **Docs, changelog, skill.**
   - land.md:95-114 and 429-431, reconcile.md (unchanged kinds).
   - skills/gg/references/recovery.md:110-116 names the raw config fields, so it needs an edit.
   - CHANGELOG `fix:` for the crash-only changes (write order, unknown segment committed).
   - No playground: record "GitLab: fakes only" in the PR.
   - B1 and B2 are separate `fix:` PRs, outside this refactor.
