# PR4 current state: review creation + replacement follow-ups

Repo: `/Users/nacho/.alas/.worktrees/git-gud/nacho-harden-audit` at bec2928 (`nacho/review-followups-journal` = main). All paths are relative to the repo root.

## 0. Data model

- `ReviewCreationIntent` (config.rs:171-185) has these fields:
  - `source_branch`, `target_branch`, `origin_operation_id`;
  - `replaces: Option<ReplacedReview>` (serde skip-if-none);
  - `head_sha: Option<String>` (absent in v0.10.11 intents).
- `ReplacedReview` (config.rs:203-210) has `number`, `url` (default ""), `source_branch`, `target_branch`.
- `ReplacementFollowupPhase` (config.rs:214-226), snake_case: `comment_pending | comment_attempted | close_pending | close_attempted`.
- `ReplacementFollowup` (config.rs:232-247) has:
  - `provider` ("github"/"gitlab"), `project` (origin URL), `old: ReplacedReview`;
  - `replacement_number`, `replacement_url`, `replacement_source`, `replacement_target`;
  - `operation_id` (the op that created the replacement), `phase`.
- Storage: `StackConfig.review_creation_intents: HashMap<gg_id, _>` (config.rs:457-459) and `StackConfig.replacement_followups: HashMap<gg_id, _>` (config.rs:465-468). Both are skip-if-empty and keyed by GG-ID, per stack.
- Journal kinds already exist: `ChangeKind::ReviewCreation` and `ChangeKind::ReplacementFollowup` (journal.rs:22-33). They map to `MarkerKind` (journal.rs:36-47), and the names are tested (journal.rs:177-199).
- Config accessors, all through `update_transactionally` (one durable save each; on a dir-sync failure memory adopts the disk state):
  - `get_review_creation_intent` config.rs:939
  - `set_review_creation_intent` config.rs:954
  - `remove_review_creation_intent` config.rs:974
  - `settle_failed_creation` config.rs:991-1019
  - `install_review_mapping` config.rs:1022-1035: inserts `mrs` and removes the intent, atomically.
  - `install_replacement_mapping` config.rs:1039-1056: inserts `mrs` = replacement, removes the intent and inserts the follow-up, atomically.
  - `set_replacement_followup_phase` config.rs:1125-1141
  - `clear_replacement_followup` config.rs:1143-1155
- Operation identity tag: `creation_identity(gg_id) = "sync:create=<gg_id>"` (recovery.rs:737-740). It is tagged on the open segment by `begin_review_creation` (sync.rs:211-215) and cited by both resolvers (recovery.rs:1525, 1536, 1736-1738). `cited_segment_index` (operations.rs:306-313) uses `rposition` over checkpoints, so the last segment carrying the tag wins.

## 1. Writers

### 1a. Review creation (sync.rs)

**`begin_review_creation`** (sync.rs:198-227). Order:
1. `segment.ensure_started`. This opens a Sync op segment (sync.rs:60-72).
2. `mark_remote_before_attempt`. This is the barrier: it persists `touched_remote`.
3. `tag_open_segment("sync:create=<id>")`.
4. `set_review_creation_intent`, saved with origin = the current segment's op id and `head_sha = entry.oid`.

The barrier is written before the intent, so the order matches the spec. Any error goes through `finish_on_error`, which finalizes the segment with the error.

**`provider.create_pr(...)`** (gh.rs:181/205, glab.rs:189/214) is wrapped in `change_point::run("pr_create", source_branch)`.

**On Ok:** `complete_review_creation` (sync.rs:229-250):
1. `record_remote_effect_durable(PrCreated{number,url})` in the op.
2. `install_review_mapping`, or `install_replacement_mapping` for a replacement.
3. Then `segment.finish` (sync.rs:2163, 2726).

The intent is removed only by the mapping install, in the same save.

**On Err:** `config.settle_failed_creation` (config.rs:991-1019), called at sync.rs:2381 (replacement) and sync.rs:2782 (ordinary):
- `provider_error::is_not_applied(&error)` (a rejection): `remove_review_creation_intent`, then return the original error. If that save fails, the result is a `DurabilityCheckpoint` "…; additionally failed to clear its review-creation intent: …" (config.rs:1016).
- Any other error, with the intent kept: the error becomes `RemoteMutationUncertain("<err>. The review may have been created anyway: the next `gg sync` settles it (run `gg reconcile --dry-run` to inspect)")` (config.rs:1003-1009). A `DurabilityCheckpoint` passes through unchanged.
- Then `segment.finish_error`, which commits the segment as touched with no effect. A `PrCreateError` JSONL event follows, then the human line, then return.

**Ordinary create call site:** sync.rs:2696-2808 (`None =>` arm). The human line on failure is "Failed to create {label} for {branch}: {e}" (sync.rs:2796-2803).

**Replacement create call site:** sync.rs:2089-2413. Trigger: `mismatched_pr_head_branch` (sync.rs:3584-3591) finds that a mapped active review's head branch differs from the entry branch. Ownership was already validated at sync.rs:3499-3500 via `review_source_is_ours || review_moved_by_unstack` (sync.rs:3526-3560).

1. `authorize_review_mutation(provider, old#, old_head, old_base)` (sync.rs:3562-3582). It reads `get_pr_info` and requires the same number, open or draft state, and head and base equal to the old ones. Otherwise it fails with "Review {number} is not open at the expected source and target; sync stopped." (sync.rs:3578).
2. `begin_review_creation(..., replaces=Some(ReplacedReview))` (sync.rs:2123-2133).
3. `create_pr` with the description from `description_with_replacement_note` (sync.rs:3472-3480: "Replaces {label} {prefix}{n} because the source branch changed after `gg unstack`.").
4. On Ok:
   - Build `new_replacement_followup(...)` (recovery.rs:1594-1615), phase `CommentPending`, `operation_id` = the current segment.
   - `complete_review_creation` installs mapping + follow-up in one save (sync.rs:2152-2160).
   - `segment.finish`, then the `PrCreated` JSONL event, then `action = "recreated"` (sync.rs:2196).
5. Comment step (sync.rs:2198-2277):
   - Build the body with `replacement_closing_comment` (recovery.rs:1631-1655).
   - Re-run `authorize_review_mutation`.
   - `ensure_started` and `mark_remote_before_attempt` (barrier on a new segment).
   - `comment_on_replaced_review` (sync.rs:254-288), which does: save phase `CommentAttempted`, then `provider.create_pr_comment` (gh.rs:1039-1040 `comment_create`), then save phase `ClosePending`.
   - `segment.finish_result`, then the `PrComment` JSONL event.
   - On error: "Warning: Could not comment on old {label} {prefix}{n}: {e}" (sync.rs:2257), then return Err. The phase stays `comment_attempted`.
6. Close step (sync.rs:2279-2355):
   - Re-run `authorize_review_mutation`.
   - `persist_close_attempt`: phase `CloseAttempted` saved **before** the barrier (sync.rs:2289-2290).
   - `ensure_started` and `mark_remote_before_attempt`.
   - `provider.close_pr(old#)` (gh.rs:293-294 `pr_close`).
   - Ok: `record_remote_effect_durable(PrClosed)` (a bare `?`, not `finish_on_error`), then `clear_completed_followup`, then `segment.finish`, then the `PrClosed` event.
   - Err: `segment.finish_error`, then "Could not close old {label} …" (sync.rs:2347), then return. The phase stays `close_attempted`.
7. Human success line: "OK {Pushed|Up to date} {branch} -> {label} {prefix}{new} (recreated from {prefix}{old})" (sync.rs:2362).

Replacement create failure: "Error: Failed to recreate {label} for {branch} after source branch changed from {old}: {e}" (sync.rs:2405).

### 1b. Follow-up phase transitions (complete list)

| from → to | where | saved before/after provider call |
|---|---|---|
| (none) → comment_pending | `install_replacement_mapping` (sync.rs:245 via config.rs:1039) or `adopt_review` (recovery.rs:1548-1568, in-memory; caller saves) | after create Ok |
| comment_pending → comment_attempted | `comment_on_replaced_review` sync.rs:263-273 | before `create_pr_comment` (after barrier) |
| comment_attempted → close_pending | sync.rs:276-287 | after comment Ok |
| close_pending → close_attempted | `persist_close_attempt` sync.rs:290-308 (inline sync.rs:2289; resume sync.rs:336) | before barrier and before `close_pr` |
| close_attempted → (removed) | `clear_completed_followup` sync.rs:310-323 (inline sync.rs:2299-2306; resume `record_close_and_clear` sync.rs:347-366) | after `PrClosed` effect durable |
| resolver: comment_attempted → close_pending / comment_pending | recovery.rs:1760-1780 | (read only) |
| resolver: close_attempted → close_pending | recovery.rs:1781-1784 | |
| resolver: any → removed when old review Closed/Merged | recovery.rs:1720-1746 | |

**Resume path: `finish_replacement_followups`** (sync.rs:370-431). It is called at sync start (sync.rs:1391-1405), after the resolver, and only for the current stack. Follow-ups are sorted by GG-ID, then:
- `CommentPending`: barrier, then `comment_on_replaced_review` with `followup_closing_comment` (recovery.rs:1618-1629), then `finish_result`.
- `ClosePending`: go straight to close.
- `*Attempted`: Err `RemoteMutationUncertain` "the follow-up on replaced review {n} is still unresolved. Run `gg reconcile --dry-run` to inspect it." (sync.rs:411). This is unreachable in practice, because the resolver always moves attempted phases or errors first.
- Then `close_replaced_review` (sync.rs:327-345). Unlike the inline path, the resume path does **not** re-run `authorize_review_mutation`; it relies on the startup resolver's head/base check (recovery.rs:1748-1757).
- Each resumed close prints "OK Closed replaced {label} {prefix}{n} left open by an earlier sync." (sync.rs:425, 1407-1411).

### 1c. Other writers

- **unstack:** `migrate_config` (unstack.rs:536-603) moves the intent and the follow-up of each moved GG-ID from the old stack to the new one (unstack.rs:564-584).
  - The returned counts are `(mrs.len(), review_creation_intents.len())`; follow-ups are not counted (unstack.rs:599-601).
  - `sync_required = mappings>0 || intents>0` (unstack.rs:214).
  - Intents keep their original `source_branch`/`target_branch` (the old topology).
- **land:** `remove_merged_mapping` (land.rs:270-279) removes `mrs[gg]` and `review_creation_intents[gg]` only when the mapping equals the merged PR. It is applied to the "prospective" config at land.rs:1266, inside the final replacement save of `complete_merged_entry`.
  - land never resolves `ReviewCreation`: `LAND_MARKERS` is DirectMerge/GitLabLanding/GitLabTrainQueue/LandMaintenance (land.rs:2573-2578).
  - `refuse_unfinished_replacement_followups` (land.rs:3969-3986), called at land.rs:4111 before the provider checks, fails with: "Stack '{s}' has unfinished follow-up work on replaced review(s) {n,…}. Run `gg sync` to comment on and close them before landing."
- **clean:** `unfinished_replacement_followups` (clean.rs:951-966): "Keeping stack '{s}': replaced review(s) {…} still need their closing comment or close. Run `gg sync` first."
  - Single-stack clean returns Err (clean.rs:1103-1105).
  - `--all` prints "Note: …" and skips, with "(unfinished replacement follow-up)" (clean.rs:1347-1352).
  - `config.remove_stack` (config.rs:906; clean.rs:1235, 1405, 1630) drops every remaining **intent** with the stack config, with no guard.
- **reconcile:** `discard` (recovery.rs:1332, 1336-1338) removes the intent or follow-up by key.
- **operations pruning:** `review_origin_ids` (operations.rs:801-806) protects the `origin_operation_id` of every live intent from the 100-record cap (operations.rs:848-853). A follow-up's `operation_id` is **not** protected. If that record is pruned, `settle_operation` returns false and the effect is returned as `unrecorded` and recorded in the current sync segment (sync.rs:1368-1381).
  - Test: `store_preserves_creation_intent_origin_until_intent_is_removed` (operations.rs:~2487).

## 2. Readers and resolvers (recovery.rs)

**Listing:** `stack_markers` (recovery.rs:182-260).
- ReviewCreation marker: key = GG-ID, review = None, summary `"review creation for {source_branch} into {target_branch}"` (recovery.rs:192-204).
- ReplacementFollowup marker: key = GG-ID, review = Some(old#), summary `"follow-up on replaced review #{old} (replaced by #{new})"` (recovery.rs:242-258). The `#` is literal, even on GitLab.
- Both are sorted by key within a stack.
- `list_markers` (recovery.rs:125-180) iterates `config.stacks` plus journal LandMaintenance stacks. **PR4 must add the journal stacks of its kinds here**, or entries whose stack has no config would be invisible.
- Kind names and labels: `review_creation` / "review creation"; `replacement_followup` / "replaced-review follow-up" (recovery.rs:67-92).

**Dispatch:**
- `resolve` (recovery.rs:385-414): ReviewCreation → `resolve_review_creation(...).resolution`; ReplacementFollowup → `resolve_replacement_followup(...).resolution`.
- `resolve_detailed` (recovery.rs:1204-1225) keeps `adopted` / `unrecorded` through the `Outcome` struct (recovery.rs:1167-1181).
- `resolve_kinds_detailed` (recovery.rs:1184-1201).
- `resolve_all_detailed` (recovery.rs:1231-1257): two passes, ReviewCreation first. Then it re-lists, so a follow-up installed by adopting a lost replacement is resolved in the same run.

**`resolve_review_creation(repo, &mut Config, &Provider, &PendingMarker) -> Result<Outcome>`** (recovery.rs:1417-1500). Forge reads:
1. `provider.list_open_reviews_by_head(intent.source_branch)`: GitHub `gh pr list --head <b> --state open --json …` (gh.rs:885); GitLab `glab mr list --source-branch <b> --output json` (glab.rs:832).
2. `provider.whoami()` (provider.rs:204), only when the list is non-empty.

Outcomes:
- No intent: NotApplied.
- List fails: Undetermined "open {label}s from {src} could not be listed ({err})" (recovery.rs:1434).
- whoami fails: Undetermined "the authenticated {provider} user could not be read ({err})" (recovery.rs:1448).
- The intent has `head_sha` and one of the user's own reviews lacks `head_sha`: Undetermined "the provider did not report the head of an open {label} from {src}" (recovery.rs:1462).
- Own reviews are partitioned by `base == target && (head unset || head == review.head_sha)`.
- No match but some mismatched: Undetermined "your open {label} {#n (into b, at sha)…} from {src} does not match the lost create (into {tgt}[, at sha]); it may be that review retargeted or updated by hand. Inspect it, then run `gg reconcile`" (recovery.rs:1491).
- Then `adopt_review` (recovery.rs:1502-1575):
  - more than one match: Undetermined "{k} open {label}s from {src} into {tgt} could be the lost create: {#…}" (recovery.rs:1517);
  - zero matches: `settle_operation(origin, [creation_identity], NotApplied)` and the intent is removed → **NotApplied** (sync then creates normally);
  - one match: `settle_operation(origin, …, Applied(PrCreated))`. If that returns false, the effect goes back as `unrecorded`. The intent is removed, `mrs[key] = n` is inserted, and when `intent.replaces` is set a follow-up is inserted via `new_replacement_followup(…, origin_operation_id)` → **Completed**, with `adopted: Some(review)`.
  - Memory only; the caller saves.

**`resolve_replacement_followup(...) -> Result<Outcome>`** (recovery.rs:1666-1790). Forge reads:
- `read_review(provider, old#)`, i.e. `get_pr_info` (recovery.rs:483-502). This can fail with "{label} {prefix}{n} could not be read (…)" or "the provider answered for …".
- `list_pr_comment_bodies(old#)` (provider.rs:364-376), paged: `gh api repos/{owner}/{repo}/issues/N/comments?per_page=100&page=k` (gh.rs:996-1030), or glab `projects/…/merge_requests/N/notes` (glab.rs:1435).

Steps, in order:
1. No stack or follow-up: NotApplied.
2. `provider` or `project` differs from `origin_project(repo)` (recovery.rs:1585-1591, the raw `origin` URL string): Undetermined "it belongs to {p} project '{x}', not {q} project '{y}'" (recovery.rs:1681).
3. `mrs[key]` exists and is not the replacement: Undetermined "it expects {key} to map to {#r}, but the stack maps {#m}" (recovery.rs:1693). A missing mapping is accepted.
4. Read the old review. Closed or Merged → remove → **Completed**. For a Closed review in `close_attempted`, `PrClosed` is also settled onto `followup.operation_id` citing `creation_identity` (it lands on the creation segment), or returned as `unrecorded` (recovery.rs:1720-1746).
5. Old review open but head or base differs from the recorded `old.*`: Undetermined "replaced {label} {prefix}{n} is no longer open at its recorded source and target" (recovery.rs:1752).
6. `comment_attempted`: list comments. If the trimmed exact body is present → phase `close_pending`, **Completed**; if absent → `comment_pending`, **NotApplied**. A list failure is Undetermined "comments on {#n} could not be read (…)" (recovery.rs:1766).
7. `close_attempted` → `close_pending`, **NotApplied**.
8. `comment_pending` / `close_pending` → **NotApplied**, unchanged.

**Callers:**
- **sync start:** `resolve_sync_markers` (sync.rs:445-488) with `SYNC_MARKERS = [ReviewCreation, ReplacementFollowup]` (sync.rs:435), one kind at a time and in that order, **current stack only**.
  - Then non-land deletions.
  - Saves once on change: "failed to save the resolved sync markers: …" (sync.rs:478).
  - Undetermined → `undetermined_error` (recovery.rs:449-466): "stack '{s}' has N pending marker(s) whose outcome could not be determined:\n  - {summary} ({label}): {reason}\nRun `gg reconcile --dry-run` to inspect, or `gg reconcile --discard-pending` to abandon them."
  - Gate: `has_sync_markers` (sync.rs:1340-1342). This forces provider detect, install and auth (sync.rs:1343-1350) even for an empty stack.
  - `adoption_warnings` (sync.rs:493-521): "Adopted {label} {prefix}{n} for {key}: its head {7} differs from the local entry {7}." It goes to stderr for humans and `sync.warnings` in JSON (sync.rs:1424-1430).
  - Then `finish_replacement_followups` (§1b).
- **reconcile:** `reconcile_markers` (reconcile.rs:384-440), all stacks, via `resolve_all_detailed`. A dry run uses a scratch config plus `recovery::inspect` (no record writes).
  - With no provider, `provider_free_verdicts`: these kinds print resolution "unknown" / "provider unavailable" (reconcile.rs:710) and are kept.
  - `discardable` (reconcile.rs:684-692): only Undetermined (or ownerless/land deletions).
  - `retry_note(ReplacementFollowup)` = "kept: the next `gg sync` comments on and closes the replaced review" (reconcile.rs:755-757).
  - `discard_consequence` (recovery.rs:1378-1415):
    - ReviewCreation: "a review may exist on the forge for this branch; check it before the next `gg sync`, which opens a new one if none is mapped";
    - ReplacementFollowup: "gg will no longer comment on or close replaced review {n}; close it by hand if it is still open".
  - Human line: "  • {stack}: {summary}: {resolution} ({reason|marker cleared|the marker would be cleared})" (reconcile.rs:786-809).
  - JSON: `kind`, `key` (GG-ID), `review`, `summary`, `resolution`, `reason`, `consequence`, `discarded` (reconcile.rs:722-734).
- **land / clean / ls:** do not resolve these kinds. Land and clean only read `replacement_followups` to refuse or keep. ls and inbox do not read either field. `output.rs:504` is only a doc comment.

**Reconcile keys PR4 must preserve:** `key` = GG-ID for both kinds; `review` = None (creation) or old# (follow-up); the summaries above.

**Id hazard (confirmed from code):** `executor::{remove_entry, upsert_entry, settle_unsent}` (executor.rs:213-239) and `resolve_journal_entry` (recovery.rs:1801-1841) match journal entries by **`id` alone** (no kind, no stack).
- If the journal `id` were the bare GG-ID, both kinds would collide for the same entry. `adopt_review` removes an intent and adds a follow-up under the same GG-ID, and `install_replacement_mapping` does the same.
- The same GG-ID can also exist in two stacks.
- PR3 precedent: the journal id is internal (`land:retarget:<stack>:<merged>:<review>`, land_maintenance.rs:69-82), and the reconcile key is derived from the target (`maintenance_marker_key`, recovery.rs:330-344). So "id equals the old marker key" was already relaxed to "the reconcile key is unchanged".
- Suggestion: `sync:create:<stack>:<gg>` and `sync:replaced:<stack>:<gg>` (or similar), with marker key = GG-ID.
- `unstack` must then re-key or re-stack the journal entries it moves.

## 3. Prior migrations (pattern)

**Executor** (executor.rs:11-27, 95-177): `trait RemoteChangeKind { precheck(&Config)->Result<Precheck>; confirm (default Proceed); apply()->Result<()>; observe()->Observation; effect()->RemoteEffect }`.

`execute(config, change, kind, save, checkpoint)`:
1. precheck: AlreadyDone (remove + save), Defer, or Block.
2. `checkpoint(Barrier)`.
3. Upsert the entry as Attempted, then `save`.
4. `confirm`: on Err, `settle_unsent`, then return the err.
5. `apply`.
   - Ok → `settle_applied`: `checkpoint(Effect)`, remove, save, `checkpoint(Complete)`, `change_point::settled()`.
   - `is_not_applied(err)` → `settle_not_applied` (owed → Planned, else removed; save; `checkpoint(NotApplied)`; `settled()`), then return the original error.
   - Other error → `observe`: Applied settles as applied; Absent → NotApplied outcome; Unknown → `settled()` + `RemoteMutationUncertain("{reason}; the change stays journaled, run `gg reconcile` to resolve it")`.

**Remote deletions (PR2)**
- `DeletionKind` (remote_deletion.rs:19-146): precheck (live OID / moved / open-review deferral), confirm (re-check deferral), apply (leased delete), observe (remote ref), effect `BranchDeleted`.
- Id = branch (journal.rs:99-113), `owed = true`, stack "".
- `From`/`TryFrom` conversions live in journal.rs:85-170.
- Legacy translation is inline in `ConfigOnDisk → Config` (config.rs:632-658), reading `pending_remote_branch_deletions` (config.rs:613-619). A journal entry wins over a legacy one.
- Executor call site: sync.rs:~900-1000 (`execute_remote_deletion_intent`), which maps `ExecCheckpoint` onto `RemoteDeletionCheckpoint` (sync.rs:946-967) and rolls back on a marker-save failure (sync.rs:977-994).
- Resolver: `resolve_remote_deletion` (recovery.rs:1869-1923) → `resolve_journal_entry`, with an `on_not_applied` that settles the cited segment.
- `malformed_remote_deletion` handling: config.rs:1468-1475, recovery.rs:1873-1877.

**Land maintenance (PR3)**
- `RetargetKind` (land_maintenance.rs:~350-460) and `PushKind` (~462-560).
- Id `land:{retarget|push}:<stack>:<merged_entry>:<review|branch>`, `owed = false`, `review = merged_mr` (land_maintenance.rs:1-17, 69-82, 92-146).
- `translate_legacy_maintenance(&mut Config)` (land_maintenance.rs:258-~340) is called from `From<ConfigOnDisk>` (config.rs:656). Legacy read-only types: config.rs:261-320.
- Executor call site: land.rs:~380-470. The checkpoint closure maps Barrier/Effect/Complete/NotApplied onto the maintenance segment. On a marker-save failure it retracts the barrier and runs `finalize_proven_noop_by_id`.
- Resolver: `resolve_land_maintenance` (recovery.rs:957-1102) → `resolve_maintenance_entry` (recovery.rs:1104-1131) → `resolve_journal_entry`, then `maintenance_resolution` (recovery.rs:1134-1155).
- `discard` for LandMaintenance: recovery.rs:1316-1351. Op-pruning protection extended for the journal kind at operations.rs:834-840.

**Schema:** the config is written as v3 only while the journal is non-empty, else v2 (config.rs:556-571, 700-723). Legacy fields are read on load and never serialized.

**Bypass check:** a runtime counter, not per-kind.
- `bypass_check` (crates/gg-cli/tests/crash/oracle.rs:305-315) compares `World::mutating_calls_by_class` (crates/gg-cli/tests/differential/harness.rs:496-518) with `traced_classes` (oracle.rs:276-287). The classes are forge / git_push / git_delete.
- It proves that every mutation passes through `change_point::run`, **not** through `executor::execute`.
- Self-tests: main.rs:132-163. Flow test: `every_flow_passes_the_bypass_check` (flows.rs:180-194).
- PR2 made it per-class; PR3 left it unchanged.

## 4. Crash harness

- Flows (crates/gg-cli/tests/crash/flows.rs:69-130):
  - `CRASH_SYNC_NEW_STACK`, `CRASH_SYNC_AMEND`, `CRASH_LAND_ALL_CLEAN`, `CRASH_LAND_THEN_CLEAN`, `CRASH_GITLAB_LAND_TRAIN` (next_runs 2), `CRASH_GITLAB_SYNC`;
  - plus `SMOKE_SYNC` (main.rs:53-68).
  - `CrashFlow{name, provider, setup, run, next, next_runs}`: oracle.rs:36-50.
- Phases crashed: `before_apply`, `after_apply`, `lost_response` (oracle.rs:54-61). `after_settle` exists in change_point.rs:19-28 but the oracle never crashes it.
- `MARKER_FIELDS` (oracle.rs:23-32) already includes `review_creation_intents` and `replacement_followups`. The verdict is LeftMarkers if any of them is non-empty after `next`.
- **Review creation today:**
  - `pr_create` is reached by `crash_sync_new_stack` (3 points), `crash_gitlab_sync` (2) and SMOKE (1).
  - All converge: baseline crates report lines 63, 67, 80, 274 (`pr_create | 15 | 15 | 0`).
- **Replacement follow-ups today:** `comment_create` and `pr_close` are reached by **no flow** (baseline report :103). PR4 needs a new flow, for example:
  - setup: synced 3-entry stack, `gg unstack -t 3`, `gg co feat-2`;
  - run: `sync`;
  - next: `sync`.
  - It would trace `git_push`, `pr_create` (replacement), `comment_create #old`, `pr_close #old`.
  - Ideally a GitLab twin as well.
  - The differential `diff_sync_upper_after_unstack_and_amend_lower` (flows_regressions.rs:152-169) already builds this setup.
- **"Required list":** none exists as data. The ratchet is the mechanism:
  - `known-failures.toml` must list every failing point and must not list passing ones (`ratchet()` oracle.rs:670-717).
  - The file is empty (header only, lines 1-14), so every traced point of every flow must already converge.
  - PR2 (7304e3d) and PR3 (bec2928) "added their points" by removing entries after `GG_REQUIRE_CRASH=1 cargo test -p gg-cli --test crash`.
  - PR3 also added `next_runs` and `declared_run_failure` (oracle.rs:461-476).
  - No known-failures entry has ever existed for create/comment/close.
  - Run: `cargo test -p gg-cli --test crash` (`test = false`, unix; main.rs:5-10).
- Hook points:

  | point | GitHub | GitLab |
  |---|---|---|
  | `pr_create` | gh.rs:205 | glab.rs:214 |
  | `pr_close` | gh.rs:294 | glab.rs:405 |
  | `comment_create` | gh.rs:1040 | glab.rs:~1479 |

  - `change_point::run` is at change_point.rs:120-130; `settled()` is at :134-142.

## 5. Differential suites

- Fixture `crates/gg-cli/tests/differential/fixtures/v0.10.11/pending-review-creation-intent/`:
  - `gg/config.json` has `stacks.feat.review_creation_intents.c-0000001 = {origin_operation_id: op_1000000002000_…03, source_branch: testuser/feat--c-0000001, target_branch: main}`. It has no `head_sha`, no `mrs` and no follow-ups.
  - There are 3 op records; op 03 is a committed sync with `touched_remote` and no effects.
- Setup: `setup_pending_review_creation_intent` (flows_compat.rs:106-116) injects a one-time `pr create` failure ("GraphQL: Draft pull requests are not supported…").
- Case: flows_compat.rs:268-275 (writer V01011). `compat_tests!` at :457 generates:
  - `compat_loads_and_ls_json_succeeds` (:365-374);
  - `compat_sync_completes` (:376-411): exactly one review per entry and no `review_creation_intents` left;
  - `compat_land_completes` (:413-433).
- It is **not** in `RECONCILE_SNAPSHOTS` (:346; only v0.10.13 deletions). There is no reconcile-parity snapshot for these kinds and **no fixture with `replacement_followups`**.
- PR2 pattern to copy: new fixture + `reconcile-dry-run.json` snapshot + `compat_v0_10_13_deletions_settle` (:522-584).
- expected-differences.toml:
  - Only `sync_create_rejected_then_retry` (lines 17-22): a rejected create leaves no intent.
  - No entry mentions replacement, comment or close.
  - The replacement flows `diff_sync_upper_after_unstack_and_amend_lower` / `_drop_in_lower` (flows_regressions.rs:152-186) must match the baseline.

## 6. Baseline report (docs/superpowers/reports/2026-12-03-crash-baseline.md)

- :63 `crash_sync_new_stack | pr_create | 3 | 9 | 9 | 0`
- :67 `crash_gitlab_sync | pr_create (glab mr create) | 2 | 6 | 6 | 0`
- :80 per kind `pr_create | 15 | 15 | 0`
- :274 (After PR 2) `pr_create | 15 | 15 | 0`
- :98-106 kinds with no point: :103 "`pr_close`, `comment_create`, `comment_update`, `comment_delete`, `pr_draft` | no flow reaches them".
- :230-250 proposed order: :248-249 "**Review creation and replacement follow-ups.** `pr_create` converged at all 15 crashes on both providers. This moves down from third." The report ranks it 5th, after GitLab land (3rd) and direct merge (4th).
  - **This conflicts with doing it as PR4.** Record a ruling.
- Stale parts: train `#[ignore]` mentions at :52-54 and :227-228; no "After PR 3" section; :296-299 says clean's direct deletions are still owed.

## 7. Integration and unit tests that pin these markers

**sync.rs (crates/gg-cli/tests/integration_tests/sync.rs)**
- :1689 `ordinary_replacement_followups_revalidate_old_review`: old #428 closed by a race before the comment or the close → "not open at the expected source and target", no comment or close sent (`GG_REPLACEMENT_RACE`).
- :1778 `replacement_ambiguous_create_recovers_without_duplicate_review`: lost replacement create keeps mrs=428 and the intent. Rerun adopts #900, one `pr_created`, then exactly one comment and one close; both maps end empty.
- :2285 `ordinary_create_config_save_failure_preserves_known_result`: create OK and config save blocked → op has `pr_created`, no follow-up mutations.
- :2396 `replacement_create_config_save_failure_preserves_known_result`: same for a replacement; no comment or close.
- :2515 `replacement_mapping_survives_post_create_authorization_failure`: create #900, then the re-read fails → mrs=900 and the follow-up is persisted `comment_pending` with full identity. Rerun: one comment, one close, cleared.
- :2744 `replacement_lost_comment_response_is_reconciled_without_duplicate_comment` (`GG_LOST=comment`): phase `comment_attempted`, no close. Rerun: comment count 1, close 1.
- :2793 `replacement_lost_close_response_is_reconciled_without_duplicate_close` (`GG_LOST=close`): `close_attempted`. Rerun: close count 1, one `pr_closed` across records.
- :2847 `replacement_followup_resumes_after_replacement_mapping_was_removed`: mapping removed → follow-up cleared, no second close (exit code not asserted).
- :2883 `test_sync_rejects_mapped_root_pr_with_unrelated_head_branch`: unrelated head → "does not have the expected source", no intent.
- :3804 `empty_stack_creation_recovery_failure_precedes_pending_remote_prune`: an unresolvable intent blocks the prune of a pending deletion.
- :3881 `empty_stack_creation_intent_without_deletion_requires_recovery`: an empty stack with an intent fails; the intent is kept.
- :3935 `sync_recovers_lost_create_response_without_duplicate_review`: lookup failure and origin-record write failure both keep the intent with no successor op. The final run adopts #101, 1 create, `pr_created` on the origin.
- :4184 `test_sync_create_lost_response_adopts_created_pr` (kill-on-create): intent `head_sha` = pushed OID; the rerun adopts and makes no duplicate.
- :4224 `test_sync_create_unknown_outcome_names_how_it_settles`: message contains "the next `gg sync` settles it" and "`gg reconcile --dry-run`".
- :4248 `test_sync_adopted_review_with_other_head_is_reported`: a v0.10.11 intent (no head) is adopted with the "Adopted PR #101 for …: its head …" warning.
- :4302 `test_sync_create_teammate_pr_same_branch_not_adopted`: a teammate's #77 is ignored and #101 is created.
- :4335 `sync_intent_with_missing_origin_record_resolves_from_provider`: missing origin → effect recorded in this sync's op.
- :4421 `sync_recovers_post_create_config_failure_without_duplicate_review_or_effect`.
- :4599 `jsonl_disconnect_during_failed_create_stops_before_remote_prune`: intent kept with the op id; no prune.
- :5392 `sync_replaces_unstacked_root_review_without_predecessor_mapping`.
- :5480 `sync_replaces_unstacked_root_review_after_actual_unstack` (`GG_TEST_AUTH_RACE_*`).
- :5632 `sync_replaces_non_root_review_after_partial_unstack_replacement`: only old C gets a comment and a close.
- :5812 `sync_rejects_mismatched_source_targeting_unmapped_predecessor`.
- :7433 `jsonl_disconnect_after_replacement_comment_stops_before_old_review_close`.
- :7627 `replacement_close_persistence_failure_emits_no_success_and_keeps_uncertainty`: close OK, op write blocked → op stays pending, no `pr_closed`.
- :7755 `jsonl_disconnect_after_push_stops_before_review_creation`.
- :9542 `test_sync_create_rejected_leaves_no_intent_and_next_sync_creates`: "rejected by the provider", no intent, the retry creates.
- :9712 `test_sync_refuses_when_review_source_branch_is_not_ours`.
- :9785 `test_sync_upper_stack_after_unstack_and_lower_amend`.

**Other integration tests**
- sync_if_needed.rs:797 `resumed_followup_reopens_segment_before_conflicting_replay`: a seeded `close_attempted` follow-up with old #77 closed → cleared, `pr_closed` committed separately, then the rebase conflict is handled.
- github_stacks.rs:674 `sync_replacement_create_failure_stops_without_stack_command`.
- github_stacks.rs:702 `sync_rejects_mismatched_head_without_migrated_review_provenance` (no intent).
- unstack.rs:705 `unstack_persists_review_creation_intents_for_only_moved_entries`.
- unstack.rs:763 `unstack_intent_only_migration_requires_sync_in_json_and_human_output`.
- land.rs:1993 `test_land_default_completes_provider_merged_prefix_before_open_entry`: intent of merged #41 removed; c-2222222's kept.
- land.rs:7347 `land_persists_removal_of_only_the_successfully_merged_entry_intent`.
- land.rs:7607 / 7806 / 8069: final-replacement seam tests that check intent retention and removal.
- land.rs:7670, 7943, 7974, 11294: seed intents only.
- reconcile.rs:446 `test_reconcile_discard_pending_removes_undetermined_and_prints_it`: "review creation for testuser/feat--c-2222222 into main", "may exist".
- reconcile.rs:893 `test_reconcile_without_provider_settles_provider_free_markers`: `review_creation` resolution "unknown", kept.

**Unit tests**
- recovery.rs:2608-2830: review_creation adopts / replacement installs follow-up / none / other author / other base or head / no origin record / two matches / unreadable / GitLab.
- recovery.rs:2878 `replacement_followup_resolves_from_forge`.
- recovery.rs:4118 `discard_removes_each_marker_kind_and_names_what_is_abandoned`.
- config.rs: `review_creation_intents_round_trip_with_required_origin`, `failed_intent_removal_save_preserves_in_memory_and_disk_state`, `failed_mapping_install_save_preserves_intent_without_memory_only_mapping` (~2658-2750).
- unstack.rs:725, 778, ~828: `migrate_config_moves_*`.
- land.rs:7249 `land_refuses_stack_with_unfinished_replacement_followup`.
- clean.rs:2580 `clean_keeps_stack_with_unfinished_replacement_followup`.
- sync.rs:4024 and 4191: replacement note and comment text.
- operations.rs ~2487: pruning protection.

**Gaps**
- No test seeds follow-ups for `gg land` or `gg clean` end-to-end. Only unit tests cover that.
- No reconcile test with a `replacement_followup` marker.
- No follow-up startup refusal test where the old review changed source or target.
- No GitLab replacement test.
- No test pins the exact comment body.

## 8. Docs

**docs/src/commands/sync.md**
- :39-52: creation intent is recorded before create; on ambiguity, stop.
- :54-84: adopt / create / stop rules; explicit rejection removes the intent ("was rejected by the provider").
- :86-100: follow-ups are settled at startup; lost comment or close is checked first; unstack keeps the saved topology; land removes only the landed entry's intent; storage under `git rev-parse --git-common-dir`.
- :194-219: replacement flow, the `"recreated"` action, the follow-up saved with the remap, land refuses and clean keeps, ownership proof.
- :439-442: JSONL `pr_create_error`, `pr_comment`, `pr_closed`.
- :525-528: a failed entry with `pr_number` is adopted next time.

**docs/src/commands/reconcile.md**
- :31-47: outcome semantics. A follow-up NotApplied is kept for sync.
- :103-108: discard consequences.
- :139, :149: examples.
- :162-169: JSON example `kind: review_creation`.
- :179-182: kind list.

**docs/src/commands/land.md:605**: "unfinished replacement follow-ups" is a pre-start failure.

**docs/src/configuration.md**: no mention of either field or of the journal.

**skills/gg/references/recovery.md**
- :24-43: intent and follow-up fields; "do not edit".
- :48-53: rejection.
- :65-82: the two auto-recovery exceptions. :65-71 says the exact origin record must be intact, which conflicts with sync.rs:4335, where recovery proceeds without the origin record.
- :92-94: pruning protection.
- :135-137: discard.

**skills/gg/references/syncing-and-reviews.md**
- :52-62: stop on an ambiguous create; follow-ups resume first.
- :71-79, :90, :121: `recreated`, and adopt via `pr_number`.

## 9. Possible ordinary-use bugs (separate from the refactor)

1. **A follow-up that keeps getting rejected locks the stack with no gg way out.** Confirmed from code; not reproduced.
   - Example input: a replacement is created, then the closing comment on the old PR is refused, for example because the conversation was locked by a maintainer (GitHub 403 for non-admins) or GitLab locked discussions.
   - The comment failure leaves `comment_attempted` (sync.rs:263-273, the error returned at 2268).
   - Each later `gg sync` goes: resolver → comment absent → `comment_pending` → NotApplied (recovery.rs:1777-1778) → `finish_replacement_followups` comments again → refused again. Sync fails every time.
   - Meanwhile `gg land` refuses (land.rs:3969-3986) and `gg clean` keeps the stack (clean.rs:951).
   - `gg reconcile --discard-pending` does not drop it: NotApplied follow-ups are not `discardable` (reconcile.rs:684-692; `retry_note` says "kept: the next `gg sync` comments…").
   - The only exit is closing the old PR by hand (the resolver then sees Closed and clears it, recovery.rs:1720). No message says so; the error is only "Could not comment on old PR #N: …".
   - The same applies to a refused `close_pr`.
2. **Changing the origin URL format blocks a pending follow-up.** Suspicion.
   - Example input: with a follow-up pending, `git remote set-url origin` switches https ↔ ssh.
   - `followup.project != origin_project(repo)` compares raw URL strings (recovery.rs:1585-1591, 1679-1687), so the follow-up is Undetermined forever.
   - Sync is blocked until `--discard-pending`, and after that gg no longer closes the old review.
3. **Unstack under-reports a move that carries only a follow-up.** Suspicion, minor.
   - `migrate_config` returns `(mrs, intents)` counts (unstack.rs:599-601), and `sync_required` ignores moved follow-ups (unstack.rs:214).
   - Example input: a moved entry whose replacement already landed (no `mrs`, follow-up pending) reports `sync_required: false` while a comment or close is still owed.
4. **`gg clean` drops intents with the stack config without checking.** Suspicion, edge.
   - `remove_stack` (config.rs:906) removes `review_creation_intents` with no guard; clean only guards follow-ups (clean.rs:951-966, 1103, 1347).
   - Example input: a stack judged fully merged, but an entry still has an unresolved intent (a lost create of a review now open on the forge). That review is orphaned silently, and no reconcile marker remains.
5. **Not bugs, but needed for PR4 parity:**
   - The inline and resume close paths save `close_attempted` **before** the operation barrier (sync.rs:2289-2292, 336-339). This is the reverse of the spec's barrier-then-entry order. It is harmless, since nothing has been sent at that point.
   - The inline close records `PrClosed` with a bare `?` (sync.rs:2297), leaving the segment pending on failure. This is pinned by sync.rs:7627.
   - A lost close's `PrClosed` is settled onto the **creation** segment (it cites `creation_identity` on `followup.operation_id`, recovery.rs:1730-1738), not the close segment.
   - A follow-up's `operation_id` is not protected from op pruning (operations.rs:801-853). This is handled through `unrecorded`.
