# `gg undo`

Reverse the local ref/HEAD effects of the most recent mutating `gg`
command, backed by a per-repo operation log.

```bash
gg undo [OPERATION_ID] [--json]
gg undo --list [--limit N] [--json]
```

`gg undo` only moves refs and `HEAD` — it never modifies your working
tree, working-copy files, or the index. The log lives at
`<commondir>/gg/operations/*.json` and keeps the last **100 records**;
`Pending` records (operations interrupted by a crash, Ctrl-C, or a
long-running conflict) are never pruned.

## Options

- `OPERATION_ID`: Target a specific record (`op_…`). When omitted,
  undoes the most recent locally-undoable operation that changed something.
  It skips records that moved no ref and touched no remote, such as a sync
  segment that only deferred a branch deletion; `--list` still marks those
  undoable, and passing the ID targets one explicitly.
- `--list`: Show recent operations with id, kind, status, timestamp,
  and undoability marker.
- `--limit N`: Cap `--list` output (default: 20).
- `--json`: Emit machine-readable JSON.

## How it works

Every mutating `gg` command (`sc`, `drop`, `split`, `unstack`, `rebase`, `reorder`,
`absorb`, `reconcile`, `checkout`, `mv`/`first`/`last`/`prev`/`next`,
`clean`, `sync`, `land`, and `run --amend`) now snapshots the refs it
will touch before mutating and finalises the record on success. `gg undo`
replays the `refs_before` snapshot of the target record, moving
refs back to where they were.

One command invocation can own more than one operation record when a completed
remote mutation must be separated from later work. In particular,
`gg sync --rebase-if-needed` finalizes a successful review retarget before it
opens a successor segment for replay, lint, or publication. Run
`gg undo --list --json` and inspect all records that match the invocation before
choosing an ID. Do not infer the target from timestamps or assume the newest
record represents the earlier remote mutation. The remote-touched retarget
segment refuses local undo, while a later local-only successor can be targeted
separately if its ref snapshot is still current.

`gg land` records are never locally undoable, including local rebase steps that
did not touch the remote: plain `gg undo` skips them, `gg undo <id>` refuses
them with reason `remote`, and `--list` reports them as not undoable.

If one of those operations pauses on a rebase conflict, resolving the
conflict and running `gg continue` finalises the original operation
record. The completed operation then appears as undoable in `gg undo
--list`, unless it is a `gg land` record.

A second `gg undo` redoes the first — because `undo` is itself
recorded as an operation, running it twice reverses the reversal. For a
published `gg drop`, this also replays the exact deferred remote-branch
deletion-intent change: undo cancels unconsumed authority and redo restores
the same OID-bound state. It does not recreate authority already consumed by
Sync or turn an uncertain `deleting` state back into retryable authority.
Entries created by `gg undo` appear in `--list` with a `↶` marker and
an `undoes` field pointing at the original operation id.

## Native-client correlation

All `gg` commands accept the global `--client-operation-id <ID>` option. A
native client can assign a unique token to a mutation and then identify the
operation record created by that invocation without relying on timestamps or
newest-record ordering:

```bash
gg drop 3 --yes --client-operation-id alas:018f84c0-3a14-7b45-a397-93c87266391d
gg undo --list --json
```

The operation record's `args` array preserves the exact adjacent
`"--client-operation-id", "alas:..."` pair. Match that pair, then pass the
record's opaque `op_...` `id` to `gg undo <OPERATION_ID> --json`. The client
token is correlation metadata only: it never replaces or influences GG's
operation ID.

Client operation IDs must be 1–128 characters of ASCII letters, digits, `-`,
`_`, `.`, or `:`. Generate a unique token for every attempted mutation and do
not reuse one across concurrent requests.

## Refusal modes

`gg undo` refuses (exit 1, no refs touched) when:

| Reason | Condition | What to do |
|---|---|---|
| `remote` | The target op pushed, deleted a remote branch, or created/merged/closed a PR or MR, or it is a `gg land` record. | Use the printed recovery hint. Deleted branches include an exact `git push origin <prior_oid>:refs/heads/<branch>` command when GG captured the prior OID. Local state is unchanged. |
| `interrupted` | The op crashed, was Ctrl-C'd, or was aborted before completion and has `status: Interrupted`. | Fix the underlying state manually; the stale Pending record is swept into Interrupted on the next lock-acquiring op. |
| `stale` | Refs have moved since the target op finalised. | Run `gg undo --list` and target a more recent record instead. The error names the ref, the expected OID, and the actual OID. |
| `unsupported_schema` | The record was written by a newer `gg` with a schema version this binary does not understand. | Upgrade `gg` or delete the offending record. |

## Examples

```bash
# Reverse the last local operation
gg undo

# See what's on the log (newest first)
gg undo --list
gg undo --list --limit 5

# Target a specific record from --list
gg undo op_0000001750000000_018f…

# Redo: undo twice in a row
gg undo
gg undo

# Scripting
gg undo --list --json | jq '.operations[] | select(.is_undoable)'
```

## JSON output

Schema versioning: all `gg` JSON responses share the top-level `version`
field (`OUTPUT_VERSION`). The undo types are additive — new optional
fields may be added in future releases without bumping the version.
Forward-compatible consumers should ignore unknown fields.

### `gg undo --json`

```json
{
  "version": 1,
  "status": "succeeded",
  "undone": {
    "id": "op_0000001750000000_018f…",
    "kind": "drop",
    "status": "committed",
    "created_at_ms": 1750000000000,
    "args": ["drop", "3"],
    "stack_name": "feat/login",
    "touched_remote": false,
    "is_undoable": true,
    "is_undo": false,
    "remote_effects": []
  }
}
```

On refusal:

```json
{
  "version": 1,
  "status": "refused",
  "refusal": {
    "reason": "remote",
    "message": "Cannot locally undo 'sync': it touched a remote.",
    "target": { "id": "op_…", "kind": "sync", "touched_remote": true, "…": "…" },
    "hints": [
      "Close PR #42: gh pr close 42",
      "Delete remote branch: git push --delete origin nacho/feat/1"
    ]
  }
}
```

`refusal.reason` is one of `remote`, `interrupted`, `stale`,
`unsupported_schema`.

### `gg undo --list --json`

```json
{
  "version": 1,
  "operations": [
    {
      "id": "op_…",
      "kind": "undo",
      "status": "committed",
      "created_at_ms": 1750000100000,
      "args": ["undo"],
      "stack_name": "feat/login",
      "touched_remote": false,
      "is_undoable": true,
      "is_undo": true,
      "undoes": "op_previous…"
    },
    { "…": "…" }
  ]
}
```

Operations are returned newest-first. Use `is_undoable` to gate
UI/agent actions; use `is_undo` + `undoes` to render redo markers.

## What `gg undo` does NOT do

- It does **not** restore working-tree files or the index. If you amended
  a commit and want the old source back, use `git reflog` or
  `git stash`.
- It does **not** touch remotes. Operations that pushed, deleted a remote
  branch, or created/merged/closed PRs/MRs are recorded (so you can see them in `--list`) but
  refused for local replay.
- It does **not** guarantee atomicity of the replay. If the process dies
  mid-replay, inspect the interrupted operation, refs, and any
  `pending_remote_branch_deletions` entries before reconciling manually. The
  working tree remains untouched, but refs or recorded deletion intent may
  already have changed.
- It does **not** support an `--all` / `--range` mode. Each call
  reverses exactly one operation.

## See also

- [`gg log`](./log.md) — smartlog view of the current stack
- [MCP server](../mcp-server.md) — `stack_undo` and `stack_undo_list`
  tools for agentic workflows
