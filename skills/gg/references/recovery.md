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
   exact source branch, target branch, pushed head, and origin operation ID that
   preceded an ambiguous create request. Do not delete it or issue another
   create manually. A later `gg sync` asks the provider first: one open review
   from that source into that target by the authenticated user (at that head,
   when recorded) is adopted; none means the create never happened and sync
   creates it; several, an own review from that source into another target or
   at another head, or a failed lookup stop without mutation and name
   `gg reconcile`. Inspect the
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
   GitHub/GitLab refusal (a GraphQL error naming the failed mutation, an HTTP
   4xx, a required status check, not mergeable). Nothing was applied. When that
   is the whole error, gg also removed the attempt marker or creation intent, so
   it is safe to fix the stated cause (wait for checks, amend and `gg sync`,
   obtain approval, drop `--draft`) and rerun the same command. When the
   rejection is wrapped in "Remote mutation outcome is uncertain" or in a
   "Durability checkpoint error" (for example "marker-clear checkpoint
   failed"), the marker may still be saved; the next `gg land` resolves it from
   the provider. For `gg land`, any other provider failure (killed process,
   transport error, HTTP 5xx, unrecognised text) makes gg read the review once
   more: if that settles it, gg proceeds or clears the marker itself. An error
   that names `gg reconcile` means the provider could not tell; follow the
   land-marker rule below. Sync and clean failures still follow the rules
   below.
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
   exact branch and expected OID. The next sync or clean retires it when the
   remote branch is gone, retries it (leased, after the open-review check) when
   the branch is still at that OID, and otherwise refuses another attempt while
   it remains (Clean skips only that stack), and a later Drop or resumed Drop cannot replace it with fresh
   `pending` authority. Do not repeat the deletion until `git ls-remote --heads
   origin <branch>`, the config entry, and the saved operation record have been
   reconciled.
   A `Completed` GitLab pipeline or squash `gitlab_landing_attempt` is a
   hand-off that `gg land` resumes; it is retained until the MR is observed
   merged or closed. In JSONL mode, `pipeline_checkpoint` and
   `squash_checkpoint` mean the known result and its operation are durable;
   failure to write them blocks every later action in that invocation.
   Land markers (`direct_merge_attempt`, `gitlab_merge_train_queue_attempt`, an
   attempted `gitlab_landing_attempt` of any action, and attempted
   `land_maintenance` steps) need no manual reconciliation. Rerun `gg land`: at startup it asks the
   provider what happened, by review number and recorded head, and finishes
   (Completed) or clears (Not applied) each marker. It never resends a request
   the provider shows applied. Local branch tips, amended commits, and unrelated
   branch moves do not block this. Do not edit these markers by hand.
   If `gg land` stops with an error that lists pending markers and names
   `gg reconcile`, the provider was unreachable or contradictory for that stack
   (other stacks still land). Retry once the provider is reachable. If it still
   stops, report the listed markers and the error; abandoning them with
   `gg reconcile --discard-pending` is the user's decision.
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
