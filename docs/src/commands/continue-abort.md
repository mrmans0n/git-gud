# `gg continue` / `gg abort`

Control paused operations (typically rebases with conflicts).

```bash
gg continue
gg abort
```

Use `gg continue` after resolving conflicts and staging files.
Use `gg abort` when you want to stop and roll back the in-progress operation.

When a recorded `gg` operation stops on a rebase conflict, `gg continue`
finalizes that original operation in the undo log after the rebase completes.
That means the completed operation can still be reversed with `gg undo`.

`gg` records which operation owns a paused rebase in
`.git/gg/interrupted-rebase-operation.json`. If that marker is malformed, cites
a missing or already-finished operation, cites a command that never pauses on a
rebase, or no longer matches the rebase in progress, `gg continue` and
`gg ls --json` refuse to run. They leave both the marker and the rebase
untouched, so nothing finalizes the wrong operation. Inspect the marker and
`gg undo --list`, then resolve the rebase with Git. Delete the marker by hand
only after you have decided what to do with the operation it cites.
