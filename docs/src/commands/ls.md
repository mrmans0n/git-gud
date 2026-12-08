# `gg ls`

List the current stack, all local stacks, or remote-only stacks.

When the stack base is behind `origin/<base>`, output includes a `↓N` indicator (`N` = commits behind).

When showing the current stack, if the current branch has a valid stack shape
but uses a different prefix than `defaults.branch_username`, `gg ls` warns that
stack discovery, listing, and saved PR/MR mappings may be inaccurate. Rename the
branch to the configured prefix to keep stack metadata aligned. `gg ls --all`
and `gg ls --remote` do not show this warning.

```bash
gg ls [OPTIONS]
```

## Options

- `-a, --all`: Show all local stacks
- `-r, --refresh`: Refresh PR/MR status from remote
- `--no-refresh`: Skip the provider API and return local stack data immediately. Conflicts with `--refresh` and `--remote`; listing all stacks also requires `defaults.branch_username` to be configured. Intended for local-only JSON consumers.
- `--remote`: List remote stacks not checked out locally. Stacks whose PRs/MRs are all merged are shown in a separate "Landed" section at the bottom with a `✓` marker
- `--json`: Print structured JSON output (for scripts and automation). Automatically performs a best-effort refresh of PR/MR state from the provider API, so `pr_state` and `ci_status` fields are populated without needing `--refresh`. On GitLab, `ci_status` is the status of the MR's head pipeline (the pipeline for its current head commit), or `unknown` while it has none.

## Examples

```bash
# Current stack status
gg ls

# All local stacks
gg ls --all

# Remote stacks (active first, then landed)
gg ls --remote

# Refresh status badges from provider
gg ls --refresh

# Structured JSON for automation
gg ls --json
gg ls --all --json
gg ls --remote --json

# Local-only JSON without waiting for the provider API
gg ls --json --no-refresh
```

## Queued merges in JSON output

Each stack entry in `gg ls --json` has an `auto_merge` boolean. It is `true` when the forge already has a merge queued for that entry: GitHub auto-merge is enabled, or a GitLab MR is set to auto-merge or sits on a merge train. Pushing to such a branch makes GitLab cancel the queued merge, so automation should avoid rebasing or syncing the stack while an open entry reports `auto_merge: true`.

## Errors in JSON output

When `gg ls --json` fails, for example outside a Git repository or when the
provider cannot be reached for a remote listing, it prints
`{"version": 1, "error": "..."}` and exits 1. Commands that report progress,
such as `gg sync` and `gg land`, use this bare shape only for failures before
they start; after that they keep their own `sync` or `land` object with an
`error` field, so the work done before the failure stays visible.

`auto_merge` comes from the provider refresh. With `--no-refresh` it is always `false`, like the other provider-backed fields.

## Un-integrated commits at HEAD

`gg ls` is read-only — it never mutates the stack. When you navigate to a mid-stack commit with `gg mv` and make a `git commit` (or `git commit --amend`) there, HEAD becomes detached with a commit that isn't part of the stack yet. `gg ls` detects this and shows a callout instead of silently losing the commit:

```
⚠ Un-integrated commit at HEAD (detached):
    3fb873d inserted  — sits on top of [1]
  Run `gg restack` to fold it into the stack.
```

The commit is not lost — run `gg restack` to fold it into the stack.

### `unintegrated_commits` in JSON output

When `gg ls --json` is called for the current stack, an `unintegrated_commits` array is included on the stack object when there are commits at a detached HEAD that haven't been integrated yet. The array is omitted entirely when empty.

```json
{
  "version": 1,
  "stack": {
    "name": "my-feature",
    "entries": [...],
    "unintegrated_commits": [
      {
        "sha": "3fb873d",
        "subject": "inserted",
        "sits_on_position": 1,
        "count": 1
      }
    ]
  }
}
```

Field types for each entry in `unintegrated_commits`:
- `sha`: `string` — short SHA of the un-integrated commit
- `subject`: `string` — first line of the commit message
- `sits_on_position`: `number` — position of the stack entry that this commit sits directly on top of
- `count`: `number` — total number of un-integrated commits at HEAD (useful when multiple commits were made before restacking)

### Interrupted operation ID in JSON output

While a GG mutation is paused on the current Git rebase, `gg ls --json`
includes its opaque operation-log ID at the top level:

```json
{
  "version": 1,
  "operation_id": "op_...",
  "stack": {
    "name": "my-feature",
    "entries": []
  }
}
```

If the paused rebase leaves `HEAD` detached and no current-stack navigation
state is available, the command returns the all-stacks envelope instead. Its
top level still includes the same `operation_id` alongside `current_stack` and
`stacks`.

Pass the value unchanged to `gg undo <operation_id> --json` after the operation
has been completed or aborted. The field is omitted when no operation is paused.

If the rebase was ended with plain Git (`git rebase --abort`), the marker that
named the operation is stale. `gg ls` clears it, prints a note on stderr, and
lists the stack as usual. While a rebase is in progress, a marker that does not
match it makes `gg ls --json` fail; see
[`gg continue` / `gg abort`](continue-abort.md) for the way out.
