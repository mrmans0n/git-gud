# Recovery

## Preconditions

- Inspect `git status --short`, structured stack state, and the interrupted
  operation before recovery.
- For a failed sync, classify an initial mapped-review preflight failure separately
  from a failure after remote work may have started. Preflight lookup, missing or
  null review, and unexpected source, target, or state errors stop before the
  per-entry sync loop mutates. A later fresh-authorization or provider failure can
  follow completed pushes, review creation, retargeting, or another remote effect.
  Do not infer the class from the nonzero exit status alone.

## Procedure

1. For a failed sync, run `gg undo --list --json` and enumerate every matching
   operation record. One invocation can create multiple segments. Inspect each
   record's `status`, `touched_remote`, `remote_effects`, and arguments; never
   select by timestamp or assume one record per invocation.
2. Reconcile publication state before any retry. Read the saved mapping and any
   `review_creation_intents` from `gg/config.json` under
   `git rev-parse --git-common-dir`. A creation intent binds one entry to the
   exact source branch, target branch, and origin operation ID that preceded an
   ambiguous create request. Do not delete it or issue another create manually.
   A later `gg sync` loads that origin first, then accepts only one open or draft
   provider review with the exact saved source and target; zero, multiple,
   terminal, mismatched, or failed lookups stop without mutation. Inspect the
   mapped review number's state, source, and target directly on the provider,
   and inspect the remote tips of every branch that may have been pushed or
   deleted. A successfully created replacement review can already be persisted
   in local config even when a later step failed. In that case
   `replacement_followups` keeps the replaced review's identity (number,
   source, target), the replacement's identity, provider and project, origin
   operation ID, and a phase: `comment_pending`, `comment_attempted`,
   `close_pending`, or `close_attempted`. Do not delete it, comment, or close the
   old review by hand.
   A pending remote deletion is freshly authorized after its durable checkpoint;
   a dependent-review result or lookup failure restores the intent to `pending`
   without attempting the deletion push. Treat a `deleting` intent as uncertain:
   do not infer from the provider lookup alone that no push was attempted.
3. An error that says a request "was rejected by the provider" is an explicit
   GitHub/GitLab refusal (a GraphQL validation error, an HTTP 4xx, a required
   status check, not mergeable). Nothing was applied and gg already removed the
   attempt marker or creation intent. It is safe to fix the stated cause (wait
   for checks, amend and `gg sync`, obtain approval, drop `--draft`) and rerun
   the same command. Every other provider failure, including killed processes,
   transport errors, HTTP 5xx, and unrecognised text, stays ambiguous and follows
   the rules below.
   Treat `touched_remote: true`, or an ambiguous push or deletion response, as a
   boundary against automatic recovery. Review creation is the narrow exception:
   when its durable intent and exact origin record are intact, `gg sync`
   authoritatively discovers the exact saved source/target review, reconciles
   one `pr_created` effect on that origin, and installs the mapping without a
   second create. If any prerequisite cannot be read or saved, it retains the
   intent and stops. Replacement follow-ups are the second exception. Before
   anything else, the next `gg sync` validates every saved follow-up against the
   current provider, project, and entry mapping, then re-reads the old review.
   If the old review is open but its source or target changed, sync stops. For
   `comment_attempted`, it lists the old review's comments and re-sends only if
   the exact closing comment is absent. For `close_attempted`, it reads the old
   review: closed means record one `pr_closed` effect, merged means nothing to
   do, open means close it again. It never creates another replacement. While a
   follow-up is outstanding, `gg land` refuses the stack and `gg clean` keeps
   it, so run `gg sync` first. If that sync stops, report its error and the saved
   follow-up instead of working around it. Do not silently undo or rerun any
   other remote mutation.
   Retry only after provider state, remote refs, local config, and the operation
   records have been reconciled. For failed `gg clean` or land auto-clean, inspect
   every deletion segment separately. Any durably saved `branch_deleted` effect
   is exact evidence of the deleted branch and prior OID regardless of whether
   its operation record is pending, committed, or interrupted. A touched segment
   without that effect means the request outcome is uncertain. The 100-record
   operation history cap counts every record except exact branch-deletion
   evidence and source operation IDs referenced by live remote-deletion intents.
   Pending records and source operation IDs referenced by live review-creation
   intents remain protected from deletion, but share the cap and can reduce the
   retained ordinary history. An interrupted Drop or Clean source is protected
   outside the cap only while its remote-deletion intent remains. Direct Clean
   deletions also
   retain a `pending_remote_branch_deletions` entry in `deleting` state with the
   exact branch and expected OID. Clean refuses another attempt while that entry
   remains, and a later Drop or resumed Drop cannot replace it with fresh
   `pending` authority. Do not repeat the deletion until `git ls-remote --heads
   origin <branch>`, the config entry, and the saved operation record have been
   reconciled.
   For GitLab pipeline creation, inspect the stack's
   `gitlab_landing_attempt` in `<git-common-dir>/gg/config.json` and its exact
   referenced Land operation. The saved identity covers target project, MR IID,
   source project and branch, source OID, and target branch. `Attempted` means
   the POST may have succeeded: gg will not retry it automatically, and neither
   should the agent. Check the matching MR's pipeline list and immutable identity
   directly in GitLab. If those observations do not prove the outcome, preserve
   the record and stop; there is no automated gg repair command for an uncertain
   pipeline POST. A `Completed` handoff is retained until the matching MR is
   observed merged or closed. In JSONL mode, `pipeline_checkpoint` means the
   known pipeline result and operation finalization are durable; failure to
   write or flush that event blocks queueing and every later action in that
   invocation.
   For a GitLab `squash_disable` attempt, inspect the same saved full MR identity and referenced Land record. `Attempted` with `touched_remote: true` is never retried automatically. gg reconciles it only when a fresh policy and exact-identity read proves `squash=false`; otherwise preserve the evidence and stop.
   `Completed` is recovered from the exact record without a provider lookup. In JSONL mode, `squash_checkpoint` means the completed attempt, exact `pr_squash_updated` effect, and finalization are durable. A broken pipe keeps `Completed` and blocks every later mutation until restart emits the checkpoint.
   Treat a GitLab `queue_auto_merge` attempt the same way: restart reports its exact Land operation ID and stops without another PUT. Reconcile the MR in GitLab before changing the saved attempt.
   An initial merge-train `queue_merge_train` attempt is stored separately from any completed pipeline handoff. Preserve both records, inspect the MR in GitLab manually, and do not retry the POST automatically.
   A pushed-head merge-train `requeue_merge_train` attempt is also a separate
   Land operation. Its marker must reference that exact operation, MR, stack,
   and target branch. An ambiguous provider response or failed post-POST
   checkpoint retains the marker even when GitLab may have accepted the
   request. Preserve it, inspect the MR and operation ID manually, and do not
   retry the POST automatically. A later `gg land` refuses this unresolved
   evidence before contacting GitLab.
   A saved `direct_merge_attempt` in `gg/config.json` is the authority for an
   interrupted direct merge. The next `gg land` validates it against its
   operation, then reconciles a merged review or retires a conclusively
   unapplied one, and never resends the merge. If it reports the attempt as
   unresolved, stop, report the review and operation ID, and do not delete the
   marker or merge by hand.
   Post-merge retargets and downstream pushes are journaled per step under
   `land_maintenance`. A failed or interrupted step stops `gg land` with an
   error, and the next `gg land` reconciles it from provider or remote state.
   If it reports a step as unresolved, stop and report that step's operation
   ID. Do not retarget, push, or edit `land_maintenance` by hand.
   A saved downstream local rebase must name this worktree and cite one Land
   operation whose merged review, branch, previous OID, and unique pre-rebase
   branch snapshot all agree and show no remote effects. `gg land` validates
   every pending maintenance entry before reconciling any one of them. If it
   reports inconsistent local-rebase recovery evidence, preserve
   `gg/config.json`, the cited operation record, and the local branch ref. Report
   the branch, operation ID, `land:` markers, and `refs_before` snapshot; do not
   delete the marker, reset the branch, or run a raw rebase.
   Every landing request error that says it "succeeded remotely" means the
   provider applied the merge or queue but a later durability checkpoint failed;
   never resend it. Errors that carry both a provider error and "finalization
   checkpoint also failed" are unresolved. In both cases, inspect the named
   operation ID and the stated recovery authority before rerunning `gg land`.
4. While a rebase is paused, confirm its exact `operation_id` with `gg ls --json`,
   then run the argument-free `gg continue` or `gg abort`; those commands recover
   the operation named by the saved marker. Pass an operation ID explicitly only
   when targeting a completed record with `gg undo <operation_id>`. If either
   command reports inconsistent interrupted-rebase recovery evidence, stop and
   report it; do not delete the marker or continue the rebase with raw Git.
5. Resolve conflicts, stage only resolved files, then run `gg continue`.
   After continuing a conflicted `gg rebase`, inspect for the operation's
   `gg-rebase-autostash`; restore it or explicitly surface it before declaring
   the worktree clean.
6. Use `gg abort` only when aborting is requested or necessary to return safely.
   After aborting a conflicted `gg rebase`, inspect for the operation's
   `gg-rebase-autostash`; restore it or explicitly surface it before declaring
   the worktree clean.
7. Treat undo as moving refs and `HEAD` only; it never restores working-tree or
   remote state.
8. If `refusal.reason == "remote"`, surface the provider-specific revert hint
   and stop. Never execute remote rollback silently.
9. On `interrupted`, `stale`, or `unsupported_schema` refusal, report the exact
   reason and stop.
10. Before ancestry repair, run `gg restack --dry-run --json` when the required
   mutation is not already clear.

## Stop conditions

Stop when conflicts remain unresolved, the recovery target is ambiguous, a
remote effect or `touched_remote` record has not been reconciled, a refusal
requires external action, or the requested safe state cannot be established
without a new destructive decision.

## Verification

After recovery, verify refs, `HEAD`, every relevant operation record, stack order,
dirty state, and whether any `gg-rebase-autostash` remains. For sync recovery,
also verify local mappings, provider review source/target/state, and remote branch
tips.

## Report

Report whether the failure was preflight or partial remote progress, every
operation segment and its `touched_remote` state, the recovery action, affected
refs and reviews, remaining working-tree changes, exact refusal reason or
provider hint, and unresolved next steps.
