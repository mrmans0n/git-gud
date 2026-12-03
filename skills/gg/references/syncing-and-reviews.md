# Syncing and reviews

## Preconditions

- Require explicit publishing or syncing intent before remote mutation.
- Run `git status --short` and inspect the current stack/base. Before deciding
  whether to rebase, run `git fetch origin <base>` and compare the stack tip
  with the fetched remote base using
  `git merge-base --is-ancestor origin/<base> <stack-tip>`. Do not use
  `gg ls` behind counts for this predicate; they show local base freshness, not
  whether the stack contains the latest base commits.
- Before every sync, apply a fresh immutable-target preflight for metadata
  normalization. Identify stack entries that may be normalized before `--until`
  filtering, reject entries already contained in `origin/<base>`, refresh mapped
  PR/MR state, and stop on merged or closed targets unless the user separately
  approved rewriting them.
- Before honoring `--lint` or effective `defaults.sync_auto_lint`, apply the
  same amend-mode safety preflight as `gg lint`: require zero pre-existing
  untracked files or explicit approval to include those exact files, fetch the
  current base, reject targets already in `origin/<base>`, and refresh mapped
  PR/MR state so merged or closed targets are not rewritten.
- Before any sync, or a rebase that will be synced, refresh with
  `gg ls --refresh --json` and stop when any open entry reports
  `auto_merge: true`. Pushing cancels a queued GitLab merge or merge-train add,
  and may drop auto-merge on other forges. Ask the user to wait for the merge
  or cancel auto-merge first.

## Procedure

1. When a bottom entry landed and the installed sync help lists
   `--rebase-if-needed`, use that option instead of rebasing first. It checks
   the fetched base and the newly targeted review before deciding to rewrite.
   It does not authorize landing. Otherwise, if the fetched remote base is
   not an ancestor of the stack tip, use ordinary `gg rebase`. Stop on
   `ImmutableTargets`; do not infer permission to force.
2. Respect repository lint and draft configuration unless the user specifies
   an override. Complete the metadata-normalization preflight before every
   `gg sync`. If lint will run, also complete the amend-mode safety preflight.
   Sync may consume one-shot remote deletion intent created by a successful
   local `gg drop`, including during `--until`. Each intent authorizes only the
   exact remote OID known at Drop time. Stop if the branch changed or if sync
   reports any unsuccessful deletion attempt or an uncertain prior outcome; do
   not delete the branch yourself or replace the expected OID with a fresh
   server tip. The next `gg sync` retries a failed deletion only while the
   branch is still at that OID.
   Undo or local recreation cancels intent, and absence
   from this clone or a historical Drop journal record is never authority.
   Sync rechecks for dependent PRs/MRs after persisting its deletion checkpoint
   and immediately before the exact-OID push. A "Kept remote branch" warning
   means that one of these checks found a dependent review or failed; the
   deletion intent remains pending. Retarget with a full `gg sync`, never delete
   the branch by hand. If review creation returns an ambiguous response, stop
   immediately.
   Sync persists the source, target, pushed head, and origin operation before
   create; the next sync adopts only one open review from that source into that
   target by the authenticated user at that head, creates again when there is
   none, and stops naming `gg reconcile` when there are several, when one of
   the user's reviews from that source has another target or head, or when the
   provider cannot be read. Do not remove the intent or retry creation by hand.
   When a replacement review was created but commenting on or closing the old
   review failed, the next `gg sync` resumes that work from
   `replacement_followups` before anything else; see the recovery reference.
3. Prefer `gg sync --jsonl` for monitored agent execution. Use `gg sync --json`
   when only the final aggregate is needed.
4. Consume the final summary event for publication results only: stack, base,
   pre-sync rebase status, warnings, metadata normalization, GitHub native stack
   reconciliation, and each entry's source branch, push result, draft flag, PR
   or MR number, URL, error, and action.
5. Use the exact publication action `"up_to_date"` when no publication change
   is needed.
   Other observed actions include `"created"`, `"updated"`, `"retargeted"`
   (this sync changed the review's target; it wins over `"updated"`),
   `"recreated"`, `"skipped_closed"`, and `"error"`.
   Sync stops at the first failure and exits 1. The `sync` object (or the
   final JSONL `summary`, with `status: "error"`) still lists the entries
   finished before it, plus the failed entry with action `"error"`, and its
   top-level `error` says why. A failed entry with a `pr_number` has a review
   (possibly created by this run); rerun `gg sync` to adopt it, never create
   another by hand. Entries after the failure are absent: they were
   not attempted. Only a failure before sync starts prints a bare
   `{"version":1,"error":...}`.
6. The summary does not contain review, CI, approval, behind-base, or target
   branch state. After sync, refresh provider-backed state with
   `gg ls --refresh --json` and direct provider inspection when a gate matters.
   Do not treat `gg inbox --json` as authoritative for CI; require a populated
   successful CI result or direct verification that exposes lookup failures.
   Re-run the stack-tip versus `origin/<base>` merge-base check for behind-base
   decisions. If the exact target branch is decision-critical, inspect it
   through the provider rather than inferring it from the sync summary.
7. Surface branch-prefix warnings and `"recreated"` source-branch remaps.
8. For GitHub syncs, read the optional `github_stack` result from the JSON
   summary or the flat `github_stack` JSONL event. Report `"created"`,
   `"appended"`, and `"unchanged"` as native GitHub Stacks outcomes alongside
   normal PR publication. Treat `"warning"` as actionable: report the
   `reason`, `message` when present, and the affected `pr_numbers`. Treat
   `"skipped"` as non-fatal and report the skip reason when it affects user
   expectations (`"disabled"`, `"partial_sync"`, `"unresolved_prs"`,
   `"insufficient_prs"`, `"missing_extension"`, `"unsupported_repository"`, or
   `"outdated_extension"`). Do not infer review, CI, or mergeability from this
   result.
9. Treat managed PR body blocks and stack-navigation comments as gg-owned; do
   not edit them manually.
10. Keep GitHub and GitLab terminology provider-correct while accepting `pr_*`
   JSON fields for both.

## Stop conditions

Stop on lost publishing authority, unrelated dirty state, a queued merge on an
open entry, failed lint, conflicts, authentication failure, immutable
auto-rebase, or terminal sync failure.

## Verification

Re-inspect the local stack and the provider-backed review state. Confirm the
final summary belongs to the current operation, then use the refreshed state to
confirm current review, CI, and approval. Confirm behind-base status with a
fresh stack-tip versus `origin/<base>` merge-base check.

## Report

Report created, updated, `up_to_date`, retargeted, recreated, skipped-closed,
or failed PRs or MRs (the entry with action `"error"` and the top-level
`error`, plus the entries the stopped sync never reached); URLs; GitHub native stack created/appended/unchanged/skipped/warning
state when present; refreshed review and CI state; refreshed behind-base state;
warnings; and every remaining non-terminal gate.
