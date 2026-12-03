# `gg land`

Merge approved PRs/MRs from the bottom of your stack upward.

```bash
gg land [OPTIONS]
```

## Options

- `-a, --all`: Land all approved entries in sequence
- `--auto-merge`: *(GitLab only)* Request auto-merge instead of immediate merge
- `--no-squash`: Disable squash merge (squash is default). On GitLab, gg also turns off the MR's own squash setting before merging or queueing it, and refuses up front when the project requires squashing
- `--no-rebase`: Don't rebase and force-push the remaining stack branches after each merge. Avoids re-triggering CI on every remaining PR/MR; intended for `--no-squash`, where original commit SHAs stay reachable from the base branch
- `--rebase-if-needed`: After each merge, rebase the remaining branches only when needed (see [Rebasing remaining branches](#rebasing-remaining-branches)). Conflicts with `--no-rebase`
- `-w, --wait`: Wait for CI and approvals before merging
- `-u, --until <UNTIL>`: Land up to a target entry (position, GG-ID, SHA)
- `-c, --clean`: Clean stack automatically after landing all. Auto-clean (`--clean`, `land_auto_clean` or the prompt) runs only after an error-free landing
- `--no-clean`: Disable auto-clean for this run
- `--admin`: *(GitHub only)* Use admin privileges to bypass branch protection requirements (see [Admin Override](#admin-override) below)
- `--json`: Emit machine-readable JSON output (no human logs)
- `--jsonl`: Emit flushed NDJSON events as landing and polling progress; conflicts with `--json`

For non-wait landing, gg refreshes approval for each entry immediately before
its final queue or merge request. If approval was dismissed after the initial
stack refresh, that entry is refused without starting the landing mutation.
Only the explicit GitHub admin override bypasses this check; GitLab still
requires approval when `--admin` is supplied.

Wait-mode direct merges use the same final approval refresh. This includes each
entry selected by `--all` or `--until`, so a missing or dismissed approval stops
the command before it creates landing recovery state or sends the merge request.

GitLab auto-merge queueing also refreshes approval in wait mode, immediately
before creating recovery state and asking GitLab to merge when the pipeline
succeeds. GitLab admin settings do not bypass this check.

The initial GitLab merge-train queue request has the same boundary: after the
final MR or pipeline-handoff validation, gg refreshes approval before creating
queue recovery state or sending the queue request. A refusal leaves neither an
initial queue attempt nor landing recovery state, even with `--admin`.

If a push cancels auto-merge while `--wait` is tracking the train, the requeue
has its own authorization and recovery boundary. gg re-reads and validates the
MR, requires its current head SHA, and refreshes approval before recording or
sending the requeue. GitLab `--admin` does not bypass this check.

For every GitLab landing with `--no-squash`, including `--wait`, gg also
refreshes approval inside the durable squash segment immediately before changing
the MR's setting. This happens after the final identity and policy checks. If the
setting is already disabled, gg skips both approval lookup and the PUT. If
approval was dismissed or cannot be read, gg leaves the setting unchanged,
records the segment as a committed untouched no-op, clears its attempt marker,
and stops before any later landing mutation.

In GitLab merge-train wait mode, gg refreshes approval after validating that a
pipeline is still missing and immediately before asking GitLab to create it.
If approval was dismissed while waiting, gg sends no pipeline request and
records the prepared operation as a proven no-op.

### Landing only the reviewed commit

When gg decides a PR/MR is ready to land, it records exactly what it checked:
the PR/MR number, source branch, head commit, and target branch. Right before
each merge, merge-train queue, requeue, or auto-merge request, it reads the
PR/MR again and compares. If anything changed, gg refuses to land, so a push
after approval is never merged unreviewed. Only after that check does it
confirm approval for that exact commit.

The request also carries the expected head commit, so the forge itself
rejects it if the branch moves in the last moment: GitHub merges use
`--match-head-commit`, and GitLab merge, merge-train, and auto-merge requests
pass `sha`. If the forge reports no head commit, gg refuses to land.

### Recovering an interrupted direct merge

Before sending a direct merge, gg saves what it is about to merge (PR/MR
number, source branch, head commit, target branch) and the operation that
owns the request. If the response is lost or gg cannot record the result, the
next `gg land` resolves that saved attempt before doing anything else. It does
not send the merge again. If the PR/MR is merged, gg records the merge on the
original operation. If it is still open at the same commit and not queued,
the merge did not happen, so gg clears the record and continues normally.
Anything else, such as a closed PR/MR, a moved head, or a failed lookup,
stops `gg land` with the operation ID to inspect.

### After a merge: retargets, rebases, and pushes

Once a PR/MR merges, gg records the merge and finalizes it before it prints
anything or touches the rest of the stack. Each follow-up step then runs and
is recorded on its own: retargeting each remaining active PR/MR to the base
branch, then rebasing and force-pushing each remaining active review branch with
an exact lease. Reviews observed merged or closed are skipped by all three steps.
gg refuses to rebase the remaining branches while tracked files have uncommitted
changes, staged or not, and never overwrites them when it restores your checkout;
commit or stash them, then rerun `gg land` to finish the rebases.
Before each request, gg saves that it is about to happen. After a
success, it records exactly what changed before it moves on or prints the next
line. `gg undo` never reverses these records, not even a local rebase step.

A failed retarget or push is reported as a `gg land` error, not as a warning
followed by success. Before retargeting, current versions save the review's exact
source branch, its current base, the intended base, and the Land operation that
owns the request. After arming that operation, gg re-reads the review immediately
before the update and requires the same review number, open non-draft state,
source, and current base. A mismatch sends no retarget and finalizes the prepared
operation as an untouched no-op. On restart, gg first requires all three saved
branches to match unique operation markers. It then accepts only the intended
base as applied or the exact saved previous base as conclusively unapplied; a
missing or third base, wrong source, or terminal state retains both records and
fails closed. Push recovery first validates the saved cursor and operation. An
exact recorded `Pushed` effect is historical authority: later remote movement,
deletion, or lookup failure cannot erase it, and recovery does not consult the
live remote for that outcome. An effectless attempt still requires the remote
to be exactly the saved new or prior commit; every other result fails closed,
and recovery never resubmits that attempted push.

Recovery validates every saved maintenance entry and resolves every required
live outcome before changing any operation or config record. A later unresolved
retarget, push, or local rebase therefore prevents an earlier resolved step from
being finalized.

Direct merges, retargets, and pushes change no local branch, so their own
operation records ignore movement of unrelated local branches during the step.
Movement of `HEAD`, the stack branch, or one of its entry branches is recorded
instead: a direct merge then stops before completing the review, and a later
`gg land` refuses to recover any pending retarget or push that recorded it. Local
downstream rebases rewrite local branches, so their recovery still requires the
complete local ref vector to match. After a rebase, moving any represented
branch, related or not, blocks recovery of that land's pending maintenance,
including a push that ignored the move.

An attempted retarget saved by an older version may lack the independently
persisted source branch or previous base. gg cannot safely infer that missing
authority, so it stops before contacting the provider instead of guessing or
repeating the request. Inspect the `land_maintenance` retarget in
`.git/gg/config.json`, then inspect its cited
`.git/gg/operations/<operation-id>.json` record and the PR/MR's current source,
state, and target branch in GitHub or GitLab. Preserve both local records while
investigating; do not delete the maintenance entry or resend the retarget solely
because recovery was refused. There is no automatic migration for this ambiguous
legacy state.

Local downstream-rebase recovery is also fail-closed. The `local_rebases`
entry must identify this worktree and cite a Land operation whose merged PR,
branch, and previous-commit markers agree with the entry. For each cited
operation, gg validates the complete ordered `refs_before` and `refs_after`
vectors, including every represented local ref and exactly one final `HEAD`.
Missing or moved sibling refs remain visible, and HEAD must retain its exact
symbolic branch or detached identity even when its commit is unchanged.

For multiple rebases, each historical terminal vector must exactly continue
into the next operation's initial vector. gg folds that chain once, compares the
complete live vector with the producer's final state, and accepts only the
pinned producer's checkout outcomes. An attached caller can have the original
symbolic branch after successful restoration, or the final rebase HEAD when
restoration failed. A detached caller can likewise have its exact original
detached commit after successful restoration, or the final rebase HEAD when
restoration failed. A committed local rebase still owns its unstarted
downstream push, so recovery resolves it as already applied or journals it
before clearing maintenance authority.

If this evidence is missing or contradictory, gg stops before contacting the
provider or changing recovery state. Preserve `.git/gg/config.json`, the cited
`.git/gg/operations/<operation-id>.json` record, and the local branch ref while
investigating. Compare the `local_rebases` branch and previous commit with the
operation's `land:` markers and `refs_before` snapshot. Do not delete the
maintenance entry, reset the branch, or start the rebase by hand merely because
recovery was refused; ambiguous legacy state has no automatic migration.

### Landing request outcomes

Every landing request (a direct merge, a GitLab auto-merge queue, or a merge-train
queue or requeue) has two results: what the provider answered, and whether gg
durably finalized the Land operation afterwards. gg reports both, so neither can
hide the other, and it never prints a success result before the operation is
durable:

- **Provider succeeded, checkpoint failed:** the command fails with a
  durability-checkpoint error that says the request *succeeded remotely*. It
  names the operation ID and the recovery authority (the saved attempt marker,
  or for a direct merge the Land operation record). Do not resend the request.
- **Provider rejected the request:** an explicit refusal from GitHub or GitLab
  (for example `GraphQL: Required status check "ci" is expected`, an HTTP 4xx
  such as `422 Unprocessable Entity`, or `Pull request is not mergeable`) proves
  nothing was applied. The entry is reported as an error that says the request
  "was rejected by the provider", gg removes the attempt marker, and it is safe
  to fix the cause (wait for checks, amend and `gg sync`, get the approval) and
  run `gg land` again.
- **Provider failed otherwise, checkpoint succeeded:** a killed `gh`/`glab`, a
  network or TLS error, an HTTP 5xx, or output gg does not recognise leaves the
  outcome unknown. The entry is reported as an error that names the finalized
  operation and its recovery authority. For queue requests, the saved attempt
  marker stops later runs until you inspect the MR.
- **Both failed:** the command fails with a remote-uncertainty error that
  carries both the provider error and the checkpoint error.

In every failure case, inspect the review in GitHub or GitLab and the named
operation in `.git/gg/operations/` before changing recovery data or rerunning
`gg land`.

## Examples

```bash
# Land one approved entry
gg land

# Land complete stack, waiting for readiness
gg land --all --wait

# Land part of stack
gg land --until 2

# GitLab auto-merge queue
gg land --all --auto-merge

# Land with merge commits; rebase remaining branches only when needed
gg land --all --wait --no-squash --rebase-if-needed

# JSON output for automation
gg land --all --json

# Stream landing progress and wait heartbeats
gg land --all --wait --jsonl

# Bypass approval requirements (GitHub admin)
gg land --admin

# Land full stack with admin override
gg land --all --wait --admin
```

## Admin Override

The `--admin` flag (or `land_admin` config default) passes `--admin` to `gh pr merge`, which uses GitHub's API-level admin merge. This bypasses **all** branch protection rules the merging user has permission to override, which may include both review approvals **and** required status checks depending on your repository settings.

Use `--wait --admin` if you want to wait for CI to pass before merging while still bypassing approval requirements. Without `--wait`, no client-side CI validation is performed.

On GitLab, `--admin` is a no-op — `glab mr merge` has no equivalent flag. A warning is printed and the merge proceeds normally.

A warning (`⚠ Merging with admin override`) is printed before each admin-elevated merge.

## Downstream MR Retargeting

After landing an entry, `gg land` automatically retargets active downstream reviews so they no longer point at the now-merged intermediate branch:

- **Single entry** (`gg land`): retargets the immediate next MR to `stack.base`.
- **All entries** (`gg land --all`): retargets all remaining MRs to `stack.base` as each entry is landed.

Downstream reviews observed as merged or closed at command entry are left untouched by retargeting; the scanner still handles those terminal states normally. This applies to both GitHub PRs and GitLab MRs. No manual retargeting in the provider UI is needed for active downstream reviews after landing.

## Rebasing remaining branches

When you land several entries (`--all` or `--until`), `gg land` by default rebases every remaining active review branch onto the updated base and force-pushes it after each merge; reviews already observed as merged or closed at command entry are skipped. That keeps squash merges working, but every force-push re-runs CI on every remaining active PR/MR.

With `--rebase-if-needed`, gg checks two things after each merge and skips the rebase when both hold:

1. The landed commit itself is reachable from the freshly fetched `origin/<base>`, so it landed through a merge commit rather than as a squashed or rebased copy.
2. The forge reports that the next PR/MR, already retargeted to the base, can merge as-is. On GitHub that means `mergeable` is not `CONFLICTING` and `mergeStateStatus` is not `DIRTY` or `BEHIND`. On GitLab it means no conflicts and a `detailed_merge_status` other than `conflict` or `need_rebase`.

Forges compute mergeability in the background after a retarget, so gg polls for up to a minute. If the answer is still unknown, or either check fails, gg rebases exactly as it does by default. Only the next entry is checked: the entries above it target its branch, and that branch stays untouched when it isn't rebased.

`--no-rebase` skips the rebase unconditionally. Prefer `--rebase-if-needed` unless you know the base branch keeps original commits.

## Merge Trains (GitLab)

When merge trains are enabled on the target branch, `gg land` adds MRs to the merge train instead of merging directly. It uses GitLab's auto-merge: if the MR pipeline is still pending or running, GitLab marks the MR "set to be added to the merge train" and adds it once the pipeline passes. You don't have to wait for CI before queueing, and the MR still joins the train if `gg` exits. The squash setting (`--no-squash` to disable) is sent with the request.

After a preceding MR merges, GitLab can retarget the next MR without starting a new pipeline. With `--wait`, if GitLab reports that the next MR needs CI and has no head pipeline, `gg` starts the MR pipeline before requesting auto-merge. An existing pipeline is left alone.

Before processing a GitLab stack, `gg land` reads the project's merge-train setting and stops without mutating the remote if that setting is unavailable or malformed. Immediately before every MR squash update, merge, queue, or pipeline request, it re-reads the MR through the GitLab API and requires an explicit open, non-draft state with the expected target branch.

### Pipeline creation recovery (GitLab)

Pipeline creation is a durable operation. Before the POST, gg records the target
project, MR IID, source project and branch, current source commit, and target
branch, then revalidates that immutable identity immediately before the request.
If the POST response is ambiguous, the attempt remains durably `Attempted` and
gg will not submit it again on restart because doing so could create a duplicate
pipeline. If GitLab explicitly rejects the POST (an HTTP 4xx), no pipeline was
created: gg commits the segment as a no-op, clears the attempt, and reports the
rejection, so you can fix the cause and rerun `gg land`.

Inspect the MR's pipelines and exact source/target identity directly in GitLab
before resolving an ambiguous attempt. Do not delete the recovery record or
retry the POST merely because the command returned an error. If the provider
state does not establish what happened, preserve the record and stop; gg has no
automated repair command that can turn an uncertain POST into a known result.

Once GitLab returns a pipeline ID, gg durably records a `Completed` handoff. It
retains that handoff across restarts and stale provider reads until the matching
MR is observed merged or closed, then clears it transactionally before
continuing to another entry.

For `--auto-merge` without merge trains, an ambiguous queue response also stops automatic recovery. A restart reports the saved Land operation ID without issuing another queue request; reconcile the MR in GitLab before changing the saved attempt.

GitLab only applies a squash flag that is true when queueing or merging, so an MR created while the project's squash option is "Encourage" (`default_on`) would still be squashed. With `--no-squash`, gg therefore turns off the MR's squash setting in its own durable Land segment. It rechecks project policy and the complete MR identity, then refreshes approval immediately before one PUT. An initially disabled setting is an unjournaled no-op; if the setting becomes disabled during final revalidation, gg instead commits the opened segment as untouched and clears its marker without consulting approval. Approval refusal or lookup failure does the same proven-no-op cleanup and stops downstream work. After a successful PUT, gg records `pr_squash_updated` and emits `squash_checkpoint` before any merge or queue request. If the project's squash option is "Require" (`always`), `gg land --no-squash` fails before touching any MR.

If the PUT response is ambiguous, gg never submits it again automatically. On restart it may reconcile only when a fresh, exact-identity read proves `squash=false`; otherwise it preserves the attempt and stops for manual reconciliation. A failed `squash_checkpoint` write also stops downstream work; the completed record is emitted and cleared on restart.

**Approval is always required** before an MR can enter the merge train queue — even with `--all`. If using `--wait`, the command will show "Waiting for approval..." until a reviewer approves the MR. A pipeline that has already failed or been canceled stops the command instead of queueing.

After queueing, GitLab can take time to report the MR in the merge train listing. With `--wait`, `gg` keeps polling until the configured `land_wait_timeout_minutes` instead of failing after a short not-found window. It still stops promptly if the MR is closed, GitLab reports it was skipped from the train, the MR pipeline fails before the MR joins the train, or repeated API errors occur.

If GitLab accepts the initial queue request but the response is lost, `gg` saves the unresolved request and refuses to send it again. Later `gg land` runs stop before contacting GitLab and report the MR and operation ID that need inspection. Check the MR's merge-train state and the saved operation before changing recovery data or rerunning the command. The completed pipeline handoff remains available while this queue request is unresolved.

GitLab cancels auto-merge when the MR's source branch is pushed, and it does not add the MR back by itself. gg records the MR's head commit when it queues the MR. When `--wait` sees the MR still open, off the train, and no longer set to auto-merge, it compares heads. If the head moved, a push cancelled the merge: gg queues the MR again with the same squash choice, records the new head, reports this in a `wait` event with `status: "warning"`, and keeps polling. If the head did not move, the train pipeline failed or someone cancelled auto-merge by hand, so gg stops waiting with an error instead of queueing the MR again.

The requeue request is journaled separately from the initial queue. Before the
POST, gg durably records both the requeue owner and that remote work may begin.
It clears that recovery marker only after GitLab confirms success, or explicitly
rejects the request, and the Land operation is finalized. An ambiguous response or a failed post-POST durability
checkpoint retains the marker, and a later `gg land` stops before contacting
GitLab rather than risking a duplicate requeue. Inspect the reported MR and
operation ID in GitLab and the local operation log before changing recovery
data. After a known
success, the waiter tracks the head SHA from the final MR validation rather than
the earlier polling snapshot.

Every GitLab queue action (the initial merge-train queue, a requeue, or an
auto-merge queue) follows the same order. gg first records in the operation
that remote work may begin, then saves the action's attempt marker, and only
then sends the request. If the first write fails, nothing else happened. If
the marker cannot be saved, gg clears that first write again and commits the
operation as a no-op. Either way, no request was sent and you can simply
rerun `gg land`. If an older version left a marker whose operation never
recorded possible remote work, gg treats it as proof the request was never
sent, retires it without contacting GitLab, and continues.

Each GitLab queue or auto-merge operation records which action it is (merge-train
queue, requeue, or auto-merge) and the exact MR it acts on: stack, MR number,
target branch, source project and branch, source commit, and target project.
Before recovering a saved attempt, and before contacting GitLab or clearing
anything, gg checks that the operation names exactly one GitLab action, that
it matches the saved attempt, and that the recorded MR identity matches too.
Pipeline and squash recovery apply the same check. Any missing, duplicate, or
conflicting entry stops `gg land` and leaves the evidence untouched.

## CI Failure Details

When using `--wait`, if CI fails on an MR the command stops and shows which jobs failed:

```
OK Landed 1 MR(s)

⚠ Landed 1 MR(s), but encountered an error:

Error: MR !7621 CI failed
  Failed jobs: lint (stage: test), build-android (stage: build)
```

This helps diagnose CI issues without having to open the GitLab UI. Failed job names and stages are fetched from the MR's head pipeline.

## Concurrent commands while waiting

`gg land --wait` releases the repository-wide `gg` lock while it polls CI,
approvals, or merge-train state. You can run commands such as `gg sync` for a
different stack in another worktree during that time. Landing reacquires the
lock before every merge, rebase, push, cleanup, or config update. After
reacquiring it, Land also checks for an unresolved merge-train queue request
created by another process and stops without contacting GitLab.

Do not change the stack being landed while it waits. If its commits, GG-IDs, or
PR/MR mappings change, landing stops before the next merge and asks you to rerun
the command with the latest stack state.

## JSON Output

Example JSON response:

```json
{
  "version": 1,
  "land": {
    "stack": "my-stack",
    "base": "main",
    "landed": [
      {
        "position": 1,
        "sha": "abc1234",
        "title": "feat: add parser",
        "gg_id": "c-abc1234",
        "pr_number": 42,
        "action": "merged",
        "error": null
      }
    ],
    "remaining": 0,
    "cleaned": false,
    "warnings": [],
    "error": null
  }
}
```

## Streaming NDJSON (`--jsonl`)

`gg land --jsonl` emits one compact JSON object per line and flushes each line.
Every event has `version`, `command`, `status`, and `event`. Human output is
suppressed. Use this mode to monitor a long-running `--wait` invocation.

Event kinds:

| Event | Fields | Emitted when |
|---|---|---|
| `start` | `stack`, `base`, `total_entries` | A non-empty landing run begins |
| `pipeline_checkpoint` | `pr_number` | A GitLab pipeline result and its operation finalization are durable |
| `squash_checkpoint` | `pr_number`, `squash` | A GitLab squash update, exact effect, and operation finalization are durable |
| `wait` | `position`, `pr_number`, `phase`, `poll`, `elapsed_seconds`, `ci_status`, `approved`, `merge_train_status`, `merge_train_position`, `pipeline_running`, `error` | Each readiness or merge-train provider poll completes |
| `entry` | Same fields as an item in `landed` | An entry reaches an outcome |
| `summary` | Same fields as the `land` object from `--json` | Landing finishes, including partial failures |
| `error` | `message` | A fatal error prevents a summary |

`phase` is `readiness` while checking CI and approval, or `merge_train` after
queueing an MR. Fields that the current phase did not check are `null`.
Transient provider errors appear in a `wait` event with `status: "warning"` and
the command keeps polling. Unchanged states still emit a heartbeat on the
existing 10-second polling cadence.

For a recovered or newly completed pipeline operation, `pipeline_checkpoint`
is emitted only after the durable state is complete. If writing or flushing that
event fails, including a broken output pipe, landing stops before queueing the
MR or taking the next action.

The final event is `summary` when landing reaches its normal result path.
Consumers should inspect its `error` field because partial landing failures keep
the existing `--json` exit behavior. Fatal setup failures emit `error` and exit
nonzero.

```ndjson
{"version":1,"command":"land","status":"ok","event":"start","stack":"my-stack","base":"main","total_entries":1}
{"version":1,"command":"land","status":"ok","event":"wait","position":1,"pr_number":42,"phase":"readiness","poll":1,"elapsed_seconds":0,"ci_status":"running","approved":true,"merge_train_status":null,"merge_train_position":null,"pipeline_running":null,"error":null}
{"version":1,"command":"land","status":"ok","event":"entry","position":1,"sha":"abc1234","title":"feat: add parser","gg_id":"c-abc1234","pr_number":42,"action":"merged","error":null}
{"version":1,"command":"land","status":"ok","event":"summary","stack":"my-stack","base":"main","landed":[{"position":1,"sha":"abc1234","title":"feat: add parser","gg_id":"c-abc1234","pr_number":42,"action":"merged","error":null}],"remaining":0,"cleaned":false,"warnings":[],"error":null}
```
