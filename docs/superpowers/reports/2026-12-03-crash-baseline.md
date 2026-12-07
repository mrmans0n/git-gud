# Crash baseline, 2026-12-03

This is the baseline for the remote-change journal (spec
`docs/superpowers/specs/2026-12-03-remote-change-journal-design.md`, §5 and §8). It records which remote change
points recover today when `gg` is killed at them.

**How it was measured:** the `crash` test target (`crates/gg-cli/tests/crash/`) was run on macOS with a debug build
against the differential fakes, at commit 9d741f9 (the R19 oracle) with the re-baselined list of 8ab597d. Each flow runs uninterrupted first, which gives
the reference state. Then, for every change point that `run` traces and for each of the phases `before_apply`,
`after_apply` and `lost_response`, it does the following:

1. It runs `run` with `GG_TEST_CRASH_AT=<n>:<phase>`. At `before_apply` and `after_apply` the run must end by
   `SIGABRT`.
2. It runs `next`. If the state then equals the reference, the point converges whatever `next`'s exit code
   (Ruling R20, as for the reference itself, R7). Otherwise it runs `next` a second time only if the first run
   exited non-zero **with a retry note**, that is, gg's own wording for "run it again": "run `gg land` again", "then run `gg clean` again", "sync again",
   "rerun `gg land`", "re-run", "it is safe to retry", "then retry". A forbidden or in-progress retry ("do not retry
   the merge", "retrying...") and a pointer to `gg reconcile` do not count (Ruling R19, spec §5).
3. It judges the result.

A point **converges** when, after the first `next`, it meets these:
- the forge state, the remote refs and the config's stacks equal the reference. Stacks are compared as which stacks
  exist and, per stack, its `mrs` mapping keyed by commit subject (GG-IDs are random per world);
- failing that, `next` exited non-zero with a retry note and the state after its second run meets the other
  criteria. A non-zero exit without one, on a state that differs from the reference, is `diverged` ("next failed
  without a retry note");
- `config.json` and the operation records are readable;
- no marker field is set and no `pending` operation record was created by `next`.

After the R19 oracle changes, one instrumented run (stacks comparison in, the old unconditional second `next`
still in) recorded each point's state and its first `next` exit and output. The verdicts under the retry-note rule
were derived from that record and confirmed by a full run through the ratchet. R20 then made reference-equal states
converge before the retry-note rule applies, and a further full run confirmed that. The failures are listed in `crates/gg-cli/tests/crash/known-failures.toml`.

## Flows

| flow | provider | setup | run | next |
|---|---|---|---|---|
| `crash_sync_new_stack` | GitHub | 3-commit stack | `sync` | `sync` |
| `crash_sync_amend` | GitHub | synced 3-stack, amend middle | `sync` | `sync` |
| `crash_land_all_clean` | GitHub | synced 3-stack, all approved | `land --all --clean` | `land --all --clean` |
| `crash_land_then_clean` | GitHub | synced 2-stack, landed uninterrupted with `land --all --no-clean` (R9) | `clean --all` | `clean --all` |
| `crash_gitlab_land_train` | GitLab (merge trains on) | synced 2-stack | `land --all --clean` (R8) | `land --all --clean` |
| `crash_gitlab_sync` | GitLab | 2-commit stack | `sync` | `sync` |

The reference run checks only the end state of `next`, not its exit code (R7). After a complete
`land --all --clean`, the next `land` exits 1 because HEAD is on `main`.

**Merge trains:** the GitLab fake supports merge trains, so `crash_gitlab_land_train` uses trains. The auto-merge
fallback (R3) was not needed.

**The GitLab train flow is ignored:** its own uninterrupted reference leaves a marker (see "Candidate ordinary-use
finding" below). Its test is `#[ignore]`d until that is ruled on. It still takes part in
`trace_is_stable_across_clean_runs` and `every_flow_passes_the_bypass_check`, which it passes.

## Results per flow and kind

A "point" is one traced change point. Each point is crashed in all three phases.

| flow | kind | points | crashes | converged | failed |
|---|---|---|---|---|---|
| `crash_sync_new_stack` | `git_push` | 3 | 9 | 9 | 0 |
| `crash_sync_new_stack` | `pr_create` | 3 | 9 | 9 | 0 |
| `crash_sync_amend` | `git_push` | 2 | 6 | 6 | 0 |
| `crash_sync_amend` | `pr_body` | 2 | 6 | 6 | 0 |
| `crash_gitlab_sync` | `git_push` | 2 | 6 | 6 | 0 |
| `crash_gitlab_sync` | `pr_create` (`glab mr create`) | 2 | 6 | 6 | 0 |
| `crash_land_then_clean` | `git_delete` | 2 | 6 | 6 | 0 |
| `crash_land_all_clean` | `pr_merge` | 3 | 9 | 5 | 4 |
| `crash_land_all_clean` | `pr_base` | 2 | 6 | 6 | 0 |
| `crash_land_all_clean` | `git_push` (land maintenance) | 3 | 9 | 2 | 7 |
| `crash_land_all_clean` | `git_delete` | 3 | 9 | 0 | 9 |
| **total** | | **27** | **81** | **61** | **20** |

### Per kind, all flows

| kind | crashes | converged | failed |
|---|---|---|---|
| `git_push` | 30 | 23 | 7 |
| `pr_create` | 15 | 15 | 0 |
| `pr_body` | 6 | 6 | 0 |
| `pr_base` | 6 | 6 | 0 |
| `pr_merge` | 9 | 5 | 4 |
| `git_delete` | 15 | 6 | 9 |

### Where `git_delete` fails

`git_delete` converges at all 6 crashes under `gg clean` and fails at all 9 under `gg land --clean`. Deletion
itself recovers. What fails is `land`, which does not drain the deletion queue when it is rerun.

### Ratchet notes

- **Failures vs entries:** the 20 failing crashes give 20 `known-failures.toml` entries. All are `diverged`. In
  `crash_land_all_clean`, points 5 and 7 are both `git_push origin/testuser/feat--<gg:1>`. The ratchet key carries
  an `occurrence` (1-based, in point order, default 1) for each repeated (flow, kind, target, phase). Point 7's
  entries therefore say `occurrence = 2` (R12), and a regression at point 5 cannot hide behind point 7's entry.

### Kinds with no point in any flow

| kind | why it has no point |
|---|---|
| `pr_title` | sync does not retitle by default (`sync_update_title: false`) |
| `pr_close`, `comment_create`, `comment_update`, `comment_delete`, `pr_draft` | no flow reaches them (nav comments off, no drafts, no closes) |
| `pr_ready`, `pr_approve` | they wrap functions with no callers |
| `stack_link` | the fakes' config sets GitHub stacks integration off, and the fake `gh` has no `stack` subcommand |
| `auto_merge`, `mr_squash`, `mr_pipeline` | GitLab land: no flow uses auto-merge, and the train flow reaches none of them |

At this baseline `train_add` and GitLab `pr_base` (`mr update`) had no point either, because the train flow was
ignored (see below). Since PR 2 un-ignored it, both have points (see "After PR 2").

## The three worst failures

### 1. A crash during land maintenance strands HEAD on an entry branch

This is `crash_land_all_clean` at points 4, 5 and 7: `git_push` in `before_apply` or `after_apply`.

**What happens:** `gg land --all` merges #101, then retargets #102 and #103 to `main`. It checks out each upper
entry branch, rebases it and force-pushes it. A crash at that push leaves HEAD on `testuser/feat--<id>`. The config
still holds `direct_merge_attempt` (#101, or #102 at point 7) and `land_maintenance` (the push is `attempted`).
The next `gg land --all --clean` exits 1 with:

> Current branch 'testuser/feat--…' is not a stack branch. Expected format: '<prefix>/<stack-name>'. Use
> `gg co <stack-name>` to create or switch to a stack.

That is no retry note, so it is not rerun. It never gets as far as recovery, so the following state remains:
- #102 and #103 stay open (at point 7, #103);
- `main` is not advanced;
- every entry branch stays on the remote;
- `feat` keeps its mappings;
- the markers stay set.

A later `gg clean --all` cannot help either: it skips the stack because it "has unmerged commits". The user must
notice the detached-looking branch and run `gg co feat` themselves. This is the only failure where the next command
makes no progress at all.

### 2. A crash in land's final clean step is never finished by land

This is `crash_land_all_clean` at points 9, 10 and 11 (`git_delete`), all phases.

**What happens:** by the time of the crash, every PR is merged and the stack's mappings are gone. The landed
branches sit in `pending_remote_branch_deletions`, one of them in state `deleting`. The next
`gg land --all --clean` prints "Stack is empty. Nothing to land." and exits 0. It does not drain the queue. The
undeleted entry branches stay on the remote.

In every one of these, an empty `feat` stack also stays in the config; the reference removes it.

**When the last deletion already applied** (point 11, `after_apply` and `lost_response`): the forge and the remote
match the reference, but the `deleting` entry is never settled and the empty `feat` stack stays. The verdict is
`diverged` (at `/stacks/feat`), which takes precedence over the leftover marker; before the stacks were compared it
was `left_markers`.

**`gg clean --all` recovers every one of these.** It deletes the remaining branches and clears the entries.
Because `land` exits 0 here, the user gets no hint that anything is left.

### 3. A resumed `land --all --clean` skips the clean

This is `crash_land_all_clean` at points 6 and 8 (`pr_merge` #102 and #103, `before_apply` and `after_apply`) and
point 7 (`git_push`, `lost_response`). Point 7's lost response ends land with "Remote mutation outcome is
uncertain" after #102 landed.

**What happens:** the next `gg land --all --clean` lands the remaining PRs, or adopts one the crashed run already
merged ("already merged"), prints "Landed N PR(s)" and exits 0. It never runs the clean step. All three entry
branches stay on the remote, with their deletions queued, and an empty `feat` stack stays in the config, until a
manual `gg clean`.

**Point 8 `after_apply` is worse.** There, #103 was merged by the crashed run. The next run prints
"PR #103 (Add c) — already merged / Landed 1 PR(s)" and exits 0, but it:
- keeps #103 mapped;
- never queues #103's deletion;
- never drains the deletions for #101 and #102.

This is the same symptom as the GitLab train finding below, on GitHub.

### Lost responses on the merges converge

`crash_land_all_clean` at points 1, 6 and 8 (`pr_merge`, `lost_response`). A lost response is not a crash: the
crashed run settles the merge, finishes landing and cleaning, and exits 0, so the state equals the reference. The
next `gg land --all --clean` then exits 1 on `main` ("Current branch 'main' is not a stack branch"), as the
reference's own `next` does. Under R20 that exit does not matter once the state equals the reference.

## Candidate ordinary-use finding: GitLab merge-train land never settles the last MR

This was seen in the fake with no crash involved. It needs checking against real GitLab before it is treated as a
bug, because the fake merges an MR as soon as it is added to the train.

### Observation

With merge trains on and a synced 2-stack (!101, !102):

1. The first `gg land --all --clean` adds !101 to the train and exits 0. The fake merges !101.
2. The second run prints "→ MR !101 (Add a) — already merged / OK Landed 1 MR(s)". It also:
   - queues `pending_remote_branch_deletions` for !101's branch (state `pending`);
   - retargets !102 to `main` and force-pushes it;
   - adds !102 to the train, and the fake merges it.
3. The third and every later run prints "→ MR !102 (Add b) — already merged / OK Landed 1 MR(s)" and exits 0, but:
   - !102 stays in `stacks.feat.mrs`;
   - no deletion is queued for !102's branch;
   - !101's queued deletion is never drained;
   - both entry branches stay on the remote.

`gg clean --all` deletes !101's branch and the stack and leaves no markers.

Compare the same sequence with plain `land --all`. There, the third run drops the !102 mapping and queues both
deletions. So only the `--clean` path for an "already merged" last MR fails to finish.

### Reproducing it with the fake

Use the crash target's `crash_gitlab_land_train` setup:

```rust
let w = World::new(FakeProvider::GitLab);
w.forge_setting("merge_trains_enabled", json!(true));
w.gg(Bin::Candidate, &["co", "feat"]).ok("co");
w.commit("a", "Add a");
w.commit("b", "Add b");
w.gg(Bin::Candidate, &["sync"]).ok("sync");
for _ in 0..3 {
    w.gg(Bin::Candidate, &["land", "--all", "--clean"]).ok("land");
}
// .git/gg/config.json: pending_remote_branch_deletions holds !101's branch,
// and stacks.feat.mrs still maps !102.
```

Running `cargo test -p gg-cli --test crash -- --ignored crash_gitlab_land_train` shows the oracle's reference
check failing with `LeftMarkers(/pending_remote_branch_deletions = [...])`.

The flow stays `#[ignore]`d (R10) until the GitLab migration PR un-ignores it. Until then, `train_add` and the other
GitLab land kinds have no crash coverage.

## Proposed migration order

The evidence changes the order in spec §8 slightly:

1. **Remote branch deletions, including the land-side drain.** This fixes 14 of the 20 failures: failures 2 and 3,
   that is all 9 `git_delete` points, the 4 `pr_merge` points at #102 and #103 (`before_apply`, `after_apply`), and
   point 7's `lost_response` `git_push`. The land drain must also remove the emptied stack, which the stacks
   comparison now checks. The deletion primitive already recovers under
   `gg clean`. What is missing is that a rerun of `land --clean` must drain the queue, even when the stack is empty
   or when it resumes after a crash. This was already first in §8 and the evidence confirms it.
2. **Land maintenance (retargets, pushes, local rebases).** This fixes 6 more, failure 1, which is the most
   severe: the next command is blocked outright, with no retry note. Recovery has to restore the stack branch before anything
   else.
3. **GitLab land: queue, auto-merge, squash and pipeline.** This moves up from fifth. The flow is blocked today by
   an ordinary-use problem (above), and `train_add`, `auto_merge`, `mr_squash` and `mr_pipeline` have no coverage.
   The flow table needs a GitLab reference that ends clean before this kind can be measured.
4. **Direct merge.** `pr_merge` itself recovers: `before_apply` and `after_apply` on #101 converge, the #102 and
   #103 crash failures are the land drain in step 1, and `lost_response` converges on all three merges. Little is left once steps 1 and 2 land.
5. **Review creation and replacement follow-ups.** `pr_create` converged at all 15 crashes on both providers. This
   moves down from third.
6. **Convergent sync changes (barrier only).** `git_push` and `pr_body` in sync converged at all 27 crashes.

## Runtime

**This suite (macOS, debug build, default test threads, build cached):** about 7 minutes. The time is mostly
waiting, not compute:
- a land point costs about 12 s, against about 2.5 s for a sync point;
- `gg land --all` sleeps 2 s between landed PRs (`land.rs`, `interruptible_sleep(Duration::from_secs(2))`);
- `crash_land_all_clean` runs 33 crashes, each with a full land.

The new `crash` job has a 30-minute timeout (raised to 50 minutes in PR 7, when the added sync flows pushed macOS runners past 30). The target has `test = false` (R11), so `cargo test --all-features` and the existing
`test` job skip it. It runs only when named: `cargo test -p gg-cli --test crash`.

## After PR 2 (remote deletions on the journal and executor)

Remote branch deletions now run through the journal and executor, `land --clean` finishes cleanup
after an earlier land and on an empty stack with queued deletions, and the bypass check compares
mutating calls per class (`git_delete`, `git_push`, `forge`). Of the 20 baseline failures, 12 were
removed from `known-failures.toml`: all 9 `git_delete`, the 2 `pr_merge` #102 and point 7's
`lost_response` `git_push`. The train flow adds 7 entries, so the file holds 15 (8 + 7).

| kind | crashes | converged | failed |
|---|---|---|---|
| `git_push` | 33 | 24 | 9 |
| `pr_create` | 15 | 15 | 0 |
| `pr_body` | 6 | 6 | 0 |
| `pr_base` | 9 | 6 | 3 |
| `pr_merge` | 9 | 7 | 2 |
| `git_delete` | 15 | 15 | 0 |
| `train_add` | 3 | 2 | 1 |
| **total** | **90** | **75** | **15** |

Left in `crash_land_all_clean` (8): failure 1, land maintenance, at points 4, 5 and 7's
`before_apply`/`after_apply` (6 `git_push`: HEAD stays on an entry branch and the next
`land --all --clean` exits 1 without a retry note), and point 8's two `pr_merge` #103 entries (the
next run lands or adopts #103 but does not clean: land maintenance rebased #102's entry branch
before merging it, so the local #102 commit differs from the merged head its land deletion records.
The differential flow `land_all_clean_rerun_after_third_merge_rejected` reproduces it without a crash
(ruling R16); it is settled when land records the pre-rebase OID).

Train flow: `crash_gitlab_land_train` is un-ignored. Its reference needs three runs (each moves one
MR), so the first `land --all --clean` moved into the setup and the crashed run and `next` are the
second and third; that ends clean. Its traced points are `pr_base` #102, a `git_push` and `train_add`
#102 (7 of 9 crashes fail, listed). No `git_delete` point is traced there: the clean step runs in the
untraced third run.

Not migrated yet: `gg clean`'s direct deletions of a merged stack's entry branches (clean.rs
`delete_remote_branch`, `complete_remote_deletion` and `RemoteDeletionSegmentOwner`) still use their own
deletion code, not the journal and executor. Queued drop and land deletions do go through the executor.
The next migration PR owes them.

## After PR 4 (review creation and replaced-review follow-ups on the journal and executor)

Review creation, the replaced review's closing comment and its close now run through the journal,
the executor and the shared resolver. Two flows reach the comment and the close, which no flow
reached before:

| flow | provider | setup | run | next |
|---|---|---|---|---|
| `crash_sync_replacement` | GitHub | the setup of the differential flow `sync_upper_after_unstack_and_amend_lower`: synced 4-stack unstacked at 3, lower stack amended and synced, `gg co feat-2` | `sync` | `sync` (`next_runs = 2`) |
| `crash_gitlab_sync_replacement` | GitLab | the same | `sync` | `sync` (`next_runs = 2`) |

The setup is one function in the differential harness (`upper_after_unstack_and_amend_lower`), so
the differential flow and both crash flows share it. Each flow traces 8 points:
- for each of the two upper entries, `git_push`, then `pr_create` of the new review;
- then `comment_create` and `pr_close` on the review it replaces (#103, then #104).

**Why `next_runs = 2`.** A replacing sync creates the new review with a one-shot "Replaces PR #103
because the source branch changed after `gg unstack`." line in its managed body. The next sync
rewrites the body without that line. The v0.10.13 baseline does the same, checked with two
uninterrupted syncs on each binary and provider. The reference's own `next` therefore strips the
line. A review that the crashed run did not create is created by the first recovery sync, with the
line still in it. With `next_runs = 1`, every crash diverged at `/forge/prs/105/body` or
`/forge/prs/106/body` and nowhere else, including crashes before the first push. After the first
recovery sync, every one of the 48 crashes exited 0 and left no marker and no pending operation
record. The second run only rewrites the body. This is not a recovery defect. As an ordinary-use
quirk (the line lasts one sync), it goes to the owner.

Every point converges in every phase. `known-failures.toml` stays empty, and no kind needed a fix.

| kind | points | crashes | converged | failed |
|---|---|---|---|---|
| `git_push` | 15 | 45 | 45 | 0 |
| `pr_create` | 9 | 27 | 27 | 0 |
| `comment_create` | 4 | 12 | 12 | 0 |
| `pr_close` | 4 | 12 | 12 | 0 |
| `pr_body` | 2 | 6 | 6 | 0 |
| `pr_base` | 3 | 9 | 9 | 0 |
| `pr_merge` | 3 | 9 | 9 | 0 |
| `git_delete` | 5 | 15 | 15 | 0 |
| `train_add` | 1 | 3 | 3 | 0 |
| **total** | **46** | **138** | **138** | **0** |

The table counts all eight flows. The smoke flow (`smoke_first_sync_one_entry`, 6 crashes) also
converges and is not counted here.

`pr_close` and `comment_create` leave the "Kinds with no point in any flow" table. Still unreached:
- `pr_title`, `comment_update`, `comment_delete`, `pr_draft`, `pr_ready`, `pr_approve`;
- `stack_link`, `auto_merge`, `mr_squash`, `mr_pipeline`;

for the reasons given there.

Runtime: the whole target took about 9 minutes (525 s) on macOS with a debug build. The two new
flows add about 3.5 minutes when run on their own.

## After PR 5 (direct merge on the journal and executor)

`gg land`'s direct merge now runs through the journal, the executor and the shared resolver
(`DirectMergeKind`, `resolve_direct_merge_entry`). Before this PR only the GitHub non-native merge
(`crash_land_all_clean`) was crashed. Two flows now reach the GitLab merge and the GitHub
native-stack merge:

| flow | provider | setup | run | next |
|---|---|---|---|---|
| `crash_gitlab_land_direct` | GitLab, merge trains off | synced 2-stack | `land --all --clean` | the same (`next_runs = 1`) |
| `crash_land_native_stack` | GitHub native stack (`native_synced`), `merge_async_pending_reads = 1` | synced 2-stack | `land --all --clean` | the same (`next_runs = 1`) |

`native_synced` moved from the differential regressions into the differential harness (with
`synced_n`), so the differential native-stack flows and the crash flow share it.

**Native merges get two change points (R7).** GitHub refuses `gh pr merge` on a PR in a native
stack. That refused call is now the `pr_merge` point. The `merge-async` PUT that follows is its
own point, `pr_merge_async`, and wraps only the PUT; the status polls are reads outside any point.
Both points sit inside the one `apply` and the one journal entry. Before the split, one point
covered two mutating calls, so a native flow would have failed the bypass check. Only native traces
change numbering, and no crash flow reached them before. The unit test
`gh::tests::native_merge_traces_two_change_points` pins the order.

Traces (uninterrupted run):
- `crash_gitlab_land_direct`: `pr_merge #101`, `pr_base #102`, `git_push`, `pr_merge #102`,
  `git_delete`, `git_delete` (6 points).
- `crash_land_native_stack`: `pr_merge #101`, `pr_merge_async #101`, `pr_merge #102`,
  `pr_merge_async #102`, `git_delete`, `git_delete` (6 points). No `pr_base` and no `git_push`:
  GitHub retargets and restacks the PR above a merged one itself.

**The pending request is adopted (R6).** With one pending status read, a crash `after_apply` at
`pr_merge_async` leaves GitHub holding an accepted, still pending request. The async request id is
not persisted. The next land observes the PR open, settles the entry as not applied and merges
again: the sync merge is refused, the PUT gets GitHub's 409 naming the pending request, and gg
follows that request. `native_rerun_adopts_the_pending_merge_request` checks it directly: after
the crash #101 is open with a pending request, after the rerun every PR merged once and the fake
issued one request per PR. The end-state comparison would also catch a second accepted request,
since the fake's request counter and ids are part of the forge state.

**Against real GitHub this point takes one more run.** The fake keeps a request pending until gg
polls it; GitHub finishes it on its own clock. On the playground (PR 5, 3 of 3 attempts), the
first rerun read the PR as open and not queued, settled the entry as not applied, and then found
the PR merged when it re-read it just before merging: "PR #N is no longer an open, ready review;
refusing to land it". A second rerun landed it through the already-merged path, with no second
merge and an empty journal. The same refusal follows the ordinary "GitHub is still merging PR #N;
run `gg land` again" message when the user reruns at once, and the build before PR 5 (934f0e0)
behaves the same (3 of 3), so this is an existing ordinary-use bug, not a crash-window one. It is
left to its own `fix:`; storing the async request id (R6) is one way to close it.

**Fixed afterwards** by `fix(land): finish a native-stack rerun when GitHub merged the PR meanwhile`:
when an identity read, or GitHub's answer to the merge request, finds the PR merged at the head gg
classified, land refreshes the stack and takes the already-merged path in the same run.

**Why `next_runs = 1` for the native flow.** The fake restacks the PR above a merged one at once
(no `restack_reads`), so land's restack wait never stops a run.

Every point converges in every phase. `known-failures.toml` stays empty, and no kind needed a fix.

| kind | points | crashes | converged | failed |
|---|---|---|---|---|
| `git_push` | 16 | 48 | 48 | 0 |
| `pr_create` | 9 | 27 | 27 | 0 |
| `comment_create` | 4 | 12 | 12 | 0 |
| `pr_close` | 4 | 12 | 12 | 0 |
| `pr_body` | 2 | 6 | 6 | 0 |
| `pr_base` | 4 | 12 | 12 | 0 |
| `pr_merge` | 7 | 21 | 21 | 0 |
| `pr_merge_async` | 2 | 6 | 6 | 0 |
| `git_delete` | 9 | 27 | 27 | 0 |
| `train_add` | 1 | 3 | 3 | 0 |
| **total** | **58** | **174** | **174** | **0** |

The table counts all ten flows. The smoke flow (6 crashes) also converges and is not counted.

**No expected-outcome table (R11).** No merge point needs one: a merge that really happened
converges, because the next land adopts it (the resolver observes it merged at the recorded head,
or the 409 names the pending request). The expected-outcome table from spec §5 still does not
exist.

Runtime: the whole target took about 9 minutes (556 s) on macOS with a debug build and four test
threads. Run alone, `crash_gitlab_land_direct` took about 3 minutes and `crash_land_native_stack`
about 3.3 (199 s). The native flow sets `GG_TEST_MERGE_ASYNC_POLLS=45` through the new per-flow
`CrashFlow::env`. In a debug build that variable zeroes the delay between async-merge status
polls, and 45 is the default poll budget, so the pending read is still followed. Without it, each
native merge waited through two real 2-second polls: the flow took about 6 minutes and the target
644 s.

## Before PR 6 (GitLab landing requests, pre-refactor code)

PR 6 moves GitLab's landing requests (squash disable, pipeline start, merge-train queue and
auto-merge) onto the journal and the executor. Before any of that, Task 1 grew the fake `glab` and
crashed today's code (the tree of 0a3d1a6) at the three requests no flow reached: `mr_squash`,
`auto_merge` and `mr_pipeline`.

**The fake (R11).** New `settings.json` knobs, all off by default, so every existing differential
flow is byte-identical (the differential suite's output before and after is the same, failures
included):
- `mr_json` reports `source_project_id` / `target_project_id` (both 1), which the squash and
  pipeline identities require.
- `mr_squash`: the squash setting of every MR without its own. A merge that names no squash option
  follows it, as GitLab does.
- `ci_status`: the head pipeline status (default `success`). An auto-merge PUT on an MR whose
  pipeline has not succeeded leaves it queued (`merge_when_pipeline_succeeds: true`); a second PUT
  gets GitLab's 409 "already set to Auto-Merge". The pipeline passes before the next `gg` command:
  the first glab call from another process (another parent pid) merges the MR at the queued head,
  or drops the request if the head moved. The parent pid is kept out of `prs.json`.
- `ci_must_pass` (`detailed_merge_status: ci_must_pass`) and `pipelines_on_request` (`head_pipeline`
  is null until `POST .../merge_requests/N/pipelines` starts one for the current head; pipeline ids
  come from a counter in `prs.json`, so a second pipeline shows as a divergence).

**Fake limits (R12).** The fake cannot show `head_pipeline` lagging the pipeline POST (a fast
re-read seeing no pipeline, and a rerun creating a second one), or an MR merging or a train
advancing between two reads of one run. "Converges" below means against the fake.

| flow | provider | setup | run | next |
|---|---|---|---|---|
| `crash_gitlab_land_no_squash` | GitLab, trains off, `mr_squash` | synced 2-stack | `land --all --clean --no-squash` | the same (`next_runs = 1`) |
| `crash_gitlab_land_auto_merge` | GitLab, trains off, `ci_status = running` | synced 2-stack, then one uninterrupted `land --all --clean --auto-merge` (queues !101) | `land --all --clean --auto-merge` | the same (`next_runs = 2`) |
| `crash_gitlab_land_train_pipeline` | GitLab, trains on, `ci_must_pass`, `pipelines_on_request` | synced 2-stack | `land --all --clean --wait` | the same (`next_runs = 1`) |

`next_runs`: without trains each run of the no-squash flow merges the whole stack, and with `--wait`
the pipeline flow's run lands both MRs through the train, so `next` has nothing left. Auto-merge
queues one MR per run, so its first run is setup and the reference's `next` is final; a crash before
the request reaches GitLab costs one run, as in the train flow.

Traces (uninterrupted run):
- `crash_gitlab_land_no_squash`: `mr_squash #101`, `pr_merge #101`, `pr_base #102`, `git_push`,
  `mr_squash #102`, `pr_merge #102`, `git_delete`, `git_delete` (8 points).
- `crash_gitlab_land_auto_merge`: `pr_base #102`, `git_push`, `auto_merge #102` (3 points). !101 is
  adopted as merged; its queue was in the setup's run.
- `crash_gitlab_land_train_pipeline`: `mr_pipeline #101`, `train_add #101`, `pr_base #102`,
  `git_push`, `mr_pipeline #102`, `train_add #102`, `git_delete`, `git_delete` (8 points).

`gitlab_flows_reach_their_points` asserts that the references reach `mr_squash`, `auto_merge`,
`mr_pipeline` and `train_add` (the last in both train flows).

**Every point converges in every phase on today's code.** `known-failures.toml` stays empty.

| kind | points | crashes | converged | failed |
|---|---|---|---|---|
| `mr_squash` | 2 | 6 | 6 | 0 |
| `auto_merge` | 1 | 3 | 3 | 0 |
| `mr_pipeline` | 2 | 6 | 6 | 0 |
| `train_add` | 2 | 6 | 6 | 0 |
| `pr_merge` | 2 | 6 | 6 | 0 |
| `pr_base` | 3 | 9 | 9 | 0 |
| `git_push` | 3 | 9 | 9 | 0 |
| `git_delete` | 4 | 12 | 12 | 0 |
| **new flows** | **19** | **57** | **57** | **0** |

Still unreached: the merge-train requeue inside `--wait` (needs a push mid-wait), `pr_title`,
`comment_update`, `comment_delete`, `pr_draft`, `pr_ready`, `pr_approve` and `stack_link`.

Runtime: the whole target (55 tests) took about 9.4 minutes (562 s) on macOS with a debug build.

## After PR 6 (GitLab landing requests on the journal and executor)

Tasks 2-5 moved the squash, pipeline, merge-train queue/requeue and auto-merge attempts from the
two per-stack fields into the journal (`gitlab_landing`, `gitlab_train_queue`), through the executor
and the shared resolver. The flows, fake and traces above are unchanged. After Task 5,
`GG_REQUIRE_CRASH=1 cargo test -p gg-cli --test crash` passes all 55 crash tests (0 failed) and
`known-failures.toml` stays empty, as it was before the change.

The 19 GitLab points (57 crashes) still converge in every phase, with one difference (R6): squash and
pipeline now write the operation barrier before saving their journal entry. A crash between the two
writes leaves a barrier with no entry, which recovers like the other journaled kinds. Squash and
pipeline also now fire the `after_settle` phase, and that converges too. Because every point already
converged before, no point changed from failing to converging.

| kind | points | crashes | converged | failed |
|---|---|---|---|---|
| `mr_squash` | 2 | 6 | 6 | 0 |
| `auto_merge` | 1 | 3 | 3 | 0 |
| `mr_pipeline` | 2 | 6 | 6 | 0 |
| `train_add` | 2 | 6 | 6 | 0 |
| `pr_merge` | 2 | 6 | 6 | 0 |
| `pr_base` | 3 | 9 | 9 | 0 |
| `git_push` | 3 | 9 | 9 | 0 |
| `git_delete` | 4 | 12 | 12 | 0 |
| **new flows** | **19** | **57** | **57** | **0** |

Runtime was not re-measured for this section.

## After PR 7 (sync's convergent changes on the executor)

PR 7 moved sync's convergent remote changes (the leased push, title, body and base edits, nav
comment create, update and delete, and the GitHub stack link) onto the executor as barrier-only
`execute_convergent` calls: the operation-record barrier, the call and the effect, with no journal
entry, no config save and no `observe`. Before that, Task 1 added nine sync flows and crashed the
unchanged code (`c03e8ec` plus the flows only; no product code and no fake changed) at every kind
the existing flows did not reach: `pr_title`, `comment_update`, `comment_delete`, a nav-comment
`comment_create`, and `pr_base` from sync's entry loop (D) and after a land (E). The nav comments
and title updates are switched on in the setups through `.git/gg/config.json`
(`stack_nav_comments`, `sync_update_title`). The flows below are unchanged by the refactor; the
trace gained a fourth column, `executor` or `outside`.

| flow | provider | setup | run | next |
|---|---|---|---|---|
| `crash_sync_nav_title` | GitHub, nav comments and title updates on | synced 3-stack; middle nav comment made stale on the forge; middle commit reworded and amended | `sync` | `sync` (`next_runs = 1`) |
| `crash_sync_nav_new` | GitHub, nav comments on | unsynced 3-commit stack | `sync` | `sync` (`next_runs = 1`) |
| `crash_sync_nav_shrink` | GitHub, nav comments on | synced 2-stack; `gg drop 2 --yes` | `sync` | `sync` (`next_runs = 1`) |
| `crash_sync_after_land` | GitHub | synced 2-stack; review #101 squash-merged on the forge | `sync` | `sync` (`next_runs = 1`) |
| `crash_sync_rebase_base` | GitHub | synced 3-stack; `gg drop 2 --yes` | `sync` | `sync` (`next_runs = 1`) |
| `crash_gitlab_sync_nav_title` | GitLab, nav comments and title updates on | as the GitHub flow, with !102 also marked draft (the title edit becomes `Draft: Reword b`) | `sync` | `sync` (`next_runs = 1`) |
| `crash_gitlab_sync_nav_new` | GitLab, nav comments on | as the GitHub flow | `sync` | `sync` (`next_runs = 1`) |
| `crash_gitlab_sync_nav_shrink` | GitLab, nav comments on | as the GitHub flow | `sync` | `sync` (`next_runs = 1`) |
| `crash_gitlab_sync_rebase_base` | GitLab | as the GitHub flow | `sync` | `sync` (`next_runs = 1`) |

Two setups differ from the plan's first wording, and the flow names are unchanged:
- `crash_sync_after_land` merges #101 on the forge (`forge_merge`, the way the web UI does it)
  instead of running `gg land --until 1 --no-clean`. `gg land` retargets the second review itself,
  so the following sync only reached the entry loop's `pr_base` (D), and sync opened a review for the
  landed entry again. After a forge-side merge the second review still targets the first's branch,
  and sync's `pr_base` is the after-land retarget (E). (`gg land --no-clean` without `--all` also
  stops to ask for confirmation, so the setup would have needed `--until` anyway.)
- `crash_sync_nav_title` makes the middle review's nav comment stale on the forge before the
  reword. A nav comment lists review numbers, not titles, so a title edit never changes it and
  the sync would not reach `comment_update` otherwise.

There is no GitLab flow for E: GitLab landing has its own retarget through `land`, covered by the
PR 6 flows.

Traces (uninterrupted run; the GitLab flows trace the same kinds, with the targets `#102` for
`comment_update` and `#101` for `comment_delete`):
- `crash_sync_nav_title`: `git_push` (Reword b), `pr_title #102`, `pr_body #102`, `git_push` (Add c),
  `pr_body #103`, `comment_update` (6 points).
- `crash_sync_nav_new`: three times `git_push`, `pr_create`, then `comment_create #101..#103`
  (9 points).
- `crash_sync_nav_shrink`: `git_delete` (Add b), `comment_delete` (2 points).
- `crash_sync_after_land`: `pr_base #102` (1 point).
- `crash_sync_rebase_base`: `git_push` (Add c), `pr_body #103`, `pr_base #103`, `git_delete`
  (Add b) (4 points).

`sync_flows_reach_convergent_points` asserts that, across the sync flows, `git_push`, `pr_title`,
`pr_body`, `pr_base`, `comment_create`, `comment_update` and `comment_delete` each appear on both
GitHub and GitLab, and that `crash_sync_after_land` reaches `pr_base` on its own (E).

**Every point converges in every phase, before and after the change (R7 does not apply).**
`known-failures.toml` stays empty. All 65 crash tests passed on the unchanged code; the 67 tests of the
target pass after it.

| kind | points | crashes | converged | failed |
|---|---|---|---|---|
| `git_push` | 12 | 36 | 36 | 0 |
| `pr_title` | 2 | 6 | 6 | 0 |
| `pr_body` | 6 | 18 | 18 | 0 |
| `pr_base` | 3 | 9 | 9 | 0 |
| `comment_create` | 6 | 18 | 18 | 0 |
| `comment_update` | 2 | 6 | 6 | 0 |
| `comment_delete` | 2 | 6 | 6 | 0 |
| `pr_create` | 6 | 18 | 18 | 0 |
| `git_delete` | 4 | 12 | 12 | 0 |
| **new flows** | **43** | **129** | **129** | **0** |

Per kind, the table above is the result on the unchanged code. That the same flows give the same
points after the refactor is inferred, not measured per point: the flows are unchanged, the 67
tests pass, and the harness reports totals, not per-point verdicts; no before/after diff of each
flow's reference trace (with the new column cut) was run. After PR 7
(`GG_REQUIRE_CRASH=1 cargo test -p gg-cli --test crash`): 129 crashes in the nine new flows, all
converged, none failed; no point changed from failing to converging, so there is no `fix:` line in
the changelog (R8).

**Every traced point in every flow now runs inside the executor.** The crash target's bypass check
(`every_flow_passes_the_bypass_check`) fails on any traced point whose fourth column is `outside`,
for every flow on both forges, so a remote change added outside the executor breaks CI.

**`stack_link` has no CI crash flow (R6).** The fake `gh` has no `stack` subcommand, and modelling
`gh stack` is a fake project of its own. It is covered by the `github_stacks` integration tests
(passing unedited), an executor-scope trace test (`test_sync_stack_link_runs_inside_the_executor`:
every `stack_link` line ends in `executor`), and by live playground crashes against real
`gh stack link`.

**Live playground results (2026-12-07, debug build of this branch, `mrmans0n/git-gud-playground`).**
All scenarios pass:
- `native-sync-crash-stack_link-before_apply` and `-after_apply`: the crash hits `stack_link` #5,
  and the rerun `gg sync` leaves both PRs open, chained, pushed and linked in one native stack.
- All eight `sync-nav-crash-*` (`comment_update`, `pr_title`, `pr_body`, `git_push`, each in
  `before_apply` and `after_apply`).
- `sync-after-land-crash-pr_base-before_apply` and `-after_apply`. Live, the after-land sync's
  points are `git_push`, `pr_body`, then `pr_base` (#3); the fake reached only `pr_base`.
- `sync-basic`, `sync-crash`, `native-land` and `review-replace`.
- Every traced point on real GitHub carried the `executor` column.

The scenarios needed three fixes found only live, all in the playground script and none in gg:
gg's GG-ID / GG-Parent paragraph layout (git's trailer parser does not see GG-ID), a stale local
`main` as the range base, and gh's hints on stderr leaking into captured values.

Still unreached: `stack_link` in the CI flows (above), `pr_draft`, `pr_ready` and `pr_approve`.

Runtime: the whole target (65 tests, `--test-threads=4`) took about 17 minutes (1035 s) on macOS
with a debug build.
After PR 7 the 67-test target took 644 s on the same machine (default test threads).
