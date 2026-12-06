# Recovery

## Preconditions

- Inspect `git status --short`, structured stack state, and the interrupted
  operation before recovery.
- For a failed sync, classify an initial mapped-review preflight failure separately
  from a failure after remote work may have started. Preflight lookup, missing or
  null review, and unexpected source or state errors stop before the
  per-entry sync loop mutates. An unexpected target is not an error: sync
  retargets the review. A later fresh-authorization or provider failure can
  follow completed pushes, review creation, retargeting, or another remote effect.
  Do not infer the class from the nonzero exit status alone.

## Procedure

1. For a failed sync, run `gg undo --list --json` and find the invocation's
   operation record. From v0.10.12 each command writes one record, with one
   checkpoint per remote mutation under `checkpoints` in its JSON file; records
   written by v0.10.11 may still show one record per segment. Inspect `status`,
   `touched_remote`, `remote_effects`, and arguments; never select by timestamp.
   If any part of the command touched the remote, none of it is locally
   undoable.
2. Reconcile publication state before any retry. Read the saved mapping and the
   `pending_remote_changes` journal from `gg/config.json` under
   `git rev-parse --git-common-dir`. A `review_creation` entry binds one entry
   to the exact source branch, target branch, pushed head, and origin operation
   ID that preceded an ambiguous create request. (Configs from before this
   release kept it in `review_creation_intents`; gg moves it into the journal on the
   next save.) Do not edit it or issue another
   create manually. A later `gg sync` asks the provider first: one open review
   from that source into that target by the authenticated user (at that head,
   when recorded) is adopted; none means the create never happened and sync
   creates it; several, an own review from that source into another target or
   at another head, or a failed lookup stop without mutation and name
   `gg reconcile`. Inspect the
   mapped review number's state, source, and target directly on the provider,
   and inspect the remote tips of every branch that may have been pushed or
   deleted. A successfully created replacement review can already be persisted
   in local config even when a later step failed. In that case a
   `replacement_followup` journal entry keeps the replaced review's identity
   (number, source, target), the replacement's identity, provider and project,
   origin operation ID, and the step still owed (`comment` or `close`, in
   `target.step`) with the journal `state` saying whether that step was only
   `planned` or already `attempted` (formerly the `replacement_followups`
   phases such as `comment_attempted`). Do not edit it, comment, or close the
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
   obtain approval, drop `--draft`) and rerun the same command. A remote
   branch deletion the git remote refused is reported the same way; its
   deletion stays queued as `pending`. When the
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
   `gg sync` authoritatively discovers the exact saved source/target review
   from its durable intent and installs the mapping without a second create.
   It records one `pr_created` effect on the origin operation when that record
   still exists; an origin record that is missing or already pruned does
   not stop recovery, which resolves from the provider alone. If the mapping
   cannot be saved or the provider cannot be read, it retains the intent and
   stops. Replacement follow-ups are the second exception. Before
   anything else, the next `gg sync` validates every saved follow-up against the
   current provider, project, and entry mapping, then re-reads the old review.
   If the old review is open but its source or target changed, sync stops. For
   step `comment` in state `attempted`, it lists the old review's comments and re-sends only if
   the exact closing comment is absent. For step `close` in state `attempted`, it reads the old
   review: closed means record one `pr_closed` effect, merged means nothing to
   do, open means close it again. It never creates another replacement. While a
   follow-up is outstanding, `gg land` refuses the stack and `gg clean` keeps
   it, so run `gg sync` first. If that sync stops, report its error and the saved
   follow-up instead of working around it. Do not silently undo or rerun any
   other remote mutation.
   Retry only after provider state, remote refs, local config, and the operation
   records have been reconciled. For failed `gg clean` or land auto-clean, inspect
   every deletion checkpoint separately. Any durably saved `branch_deleted` effect
   is exact evidence of the deleted branch and prior OID regardless of whether
   its operation record is pending, committed, or interrupted. A touched checkpoint
   without that effect means the request outcome is uncertain. The 100-record
   operation history cap counts every record except source operation IDs
   referenced by live remote-deletion intents; deletion evidence no longer cited
   by an intent is ordinary history.
   Pending records and source operation IDs referenced by live review-creation
   intents remain protected from deletion, but share the cap and can reduce the
   retained ordinary history. An interrupted Drop or Clean source is protected
   outside the cap only while its remote-deletion intent remains. Direct Clean
   deletions also
   retain a remote deletion entry (`pending_remote_changes`, state `attempted`) with the
   exact branch and expected OID. The next sync or clean retires it when the
   remote branch is gone, retries it (leased, after the open-review check) when
   the branch is still at that OID, and otherwise refuses another attempt while
   it remains (Clean skips only that stack), and a later Drop or resumed Drop cannot replace it with fresh
   `pending` authority. Do not repeat the deletion by hand; follow the
   `gg reconcile` route below.
   A `Completed` GitLab pipeline or squash `gitlab_landing_attempt` is a
   hand-off that `gg land` resumes; it is retained until the MR is observed
   merged or closed. In JSONL mode, `pipeline_checkpoint` and
   `squash_checkpoint` mean the known result and its operation are durable;
   failure to write them blocks every later action in that invocation.
   Land markers (a direct-merge entry in `pending_remote_changes`,
   `gitlab_merge_train_queue_attempt`, an attempted `gitlab_landing_attempt` of
   any action, and attempted `land_maintenance` steps) need no manual
   reconciliation. Rerun `gg land`: at startup it asks the
   provider what happened, by review number and recorded head, and finishes
   (Completed) or clears (Not applied) each marker. It never resends a request
   the provider shows applied. Local branch tips, amended commits, and unrelated
   branch moves do not block this. Do not edit these markers by hand.
   If `gg land` stops with an error that lists pending markers and names
   `gg reconcile`, the provider was unreachable or contradictory for that stack
   (other stacks still land). Follow the `gg reconcile` route below.
   **The `gg reconcile` route** (any sync, land, clean or rebase-marker error
   that names `gg reconcile`; never edit `gg/config.json` or delete a marker
   file by hand):
   1. Run `gg reconcile --dry-run --json`. It changes nothing and lists every
      marker in the repository, across all stacks (including removed stacks),
      with `resolution`: `completed`, `not_applied`, `undetermined`,
      `unknown` (provider CLI unavailable), or `in_progress` (a paused rebase gg
      still owns).
   2. If any marker is `completed` or `not_applied`, run `gg reconcile --json`
      to apply them (without `--yes` it never rebases the stack). It only
      reads the forge; it never merges, comments, closes or deletes. Then rerun
      the command that stopped.
   3. `undetermined` means the forge could not answer or was contradictory.
      Retry once it is reachable. If it stays undetermined, stop and report
      each marker's `summary` and `reason`. Abandoning with
      `gg reconcile --discard-pending --yes --json` is the user's decision:
      it gives up what the marker tracked (a lost review creation may have
      opened a review; a discarded remote deletion leaves the branch on the
      remote; a discarded merge may already have happened). Each discardable
      marker's `consequence` field states it; show it to the user. With
      `--discard-pending`, `--yes` confirms only the discard: no stack rebase
      happens in that run. Report what was abandoned (`discarded: true`) after
      the user approves.
   4. A `not_applied` pending deletion whose `reason` says no stack owns the
      branch is never retried; it is also discardable (same rules as step 3).
   Every landing request error that says it "succeeded remotely" means the
   provider applied the merge or queue but a later durability checkpoint failed;
   never resend it. Errors that carry both a provider error and "finalization
   checkpoint also failed" are unresolved. In both cases, inspect the named
   operation ID and the stated recovery authority before rerunning `gg land`.
4. While a rebase is paused, confirm its exact `operation_id` with `gg ls --json`,
   then run the argument-free `gg continue` or `gg abort`; those commands recover
   the operation named by the saved marker. Pass an operation ID explicitly only
   when targeting a completed record with `gg undo <operation_id>`. A marker
   left by a plain `git rebase --abort` (no rebase in progress) is stale:
   `gg ls`, `gg continue`, `gg abort`, `gg sync` and `gg land` clear it and say
   so on stderr; no action is needed. If a command reports inconsistent
   interrupted-rebase recovery evidence while a rebase is in progress, stop and
   report it; do not delete the marker or continue the rebase with raw Git. The
   user's options are `gg abort` (ends the rebase and clears the marker) or
   `gg reconcile --discard-pending` followed by `gg continue` (keeps the
   rebase; the operation that started it is not finalized in the undo log).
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
operation checkpoint and its `touched_remote` state, the recovery action, affected
refs and reviews, remaining working-tree changes, exact refusal reason or
provider hint, and unresolved next steps.
