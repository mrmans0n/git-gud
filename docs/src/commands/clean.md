# `gg clean`

Delete merged stacks (and associated managed worktrees).

```bash
gg clean [OPTIONS]
```

## Options

- `-a, --all`: Clean all merged stacks without prompting
- `--json`: Emit machine-readable JSON output

## Worktrees and incomplete cleanup

Clean never removes the worktree you run it from. If your current branch is one
of the stack's branches, Clean first switches to the stack's base branch, or
detaches HEAD when the base is checked out elsewhere, and then deletes the
branch.

A stack's managed worktree is removed only after you confirm the prompt. The
same goes for any other linked worktree that has one of the stack's branches
checked out. With `--json`, or without an interactive terminal, Clean never
removes those worktrees. It skips the stack instead and reports why. Declining
also skips the stack, because its branches cannot be deleted while a worktree
holds them.

Deleting the stack's local branches is required, not best-effort. If any branch
cannot be deleted, Clean reports the failure, exits with an error, and keeps the
stack's configuration so you can fix the cause and run `gg clean` again.

## Examples

```bash
gg clean
gg clean --all
gg clean --json
```

`--json` prints:
- `version`: output schema version
- `clean.cleaned`: stacks that were cleaned
- `clean.skipped`: stacks skipped (unmerged or declined in interactive mode)

When merge verification allows Clean to delete an entry branch from `origin`,
the Clean operation records a `branch_deleted` remote effect with the branch's
exact server-side OID. Deletion uses a matching force-with-lease so a concurrent
server update is never deleted or misreported. Before deleting, Clean asks the
provider for open PRs/MRs whose target is that branch, both before saving the
deletion and again immediately before the push. That applies to `gg clean` and
to `gg land --clean`. If a review still targets the branch, or the lookup is
impossible because no provider is detected, the request fails, or the output is
malformed, Clean keeps the remote branch, the local entry branch, and the stack
configuration. It reports the blocking review and leaves the deletion
retryable. Retarget the review, for example with a full `gg sync`, then run
`gg clean` again. Each remote branch deletion has
its own durable checkpoint in the clean's operation record: uncertainty is saved
before the request, and the exact effect is saved and checkpointed before Clean
reports success or starts the next deletion. The whole `gg clean` is one record,
so once it deleted a remote branch none of it is locally undoable. Clean also saves the branch and expected OID in
`pending_remote_branch_deletions` before a direct request. If the request outcome
is ambiguous, Clean leaves that entry in `deleting` and stops. The next
`gg clean` checks the remote first. If the branch is gone, the deletion took
effect and the entry is retired. If it is still at the expected commit, the
deletion is retried: Clean sends the leased push again through the same
open-review check. If it now points at
another commit, Clean keeps that stack, reports it as skipped with an error
naming `gg reconcile`, and still cleans the other stacks. Managed
worktree removal clears and durably saves its configured path, then finalizes its
local checkpoint before printing the unchanged `Removed worktree` success
message. A retry reconciles an already removed, unregistered worktree after a
failed config save. `gg undo` refuses local replay for a completed remote deletion
and prints the exact `git push origin <prior_oid>:refs/heads/<branch>` recovery
command.
