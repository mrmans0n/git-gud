# Crash baseline, 2026-12-03

This is the baseline for the remote-change journal (spec
`docs/superpowers/specs/2026-12-03-remote-change-journal-design.md`, §5 and §8). It records which remote change
points recover today when `gg` is killed at them.

**How it was measured:** the `crash` test target (`crates/gg-cli/tests/crash/`) was run on macOS with a debug build
against the differential fakes, at commit 71c02cf plus this change. Each flow runs uninterrupted first, which gives
the reference state. Then, for every change point that `run` traces and for each of the phases `before_apply`,
`after_apply` and `lost_response`, it does the following:

1. It runs `run` with `GG_TEST_CRASH_AT=<n>:<phase>`.
2. It runs `next`, and runs it a second time if the first exits non-zero.
3. It judges the result.

A point **converges** when it meets all three of these:
- the forge state and remote refs equal the reference;
- `config.json` and the operation records are readable;
- no marker field is set and no `pending` operation record was created by `next`.

The full suite ran three times with identical verdicts. The failures are listed in
`crates/gg-cli/tests/crash/known-failures.toml`.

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

**The GitLab train flow is ignored:** its own uninterrupted reference leaves a marker (see "Ordinary-use finding"
below). Its test is `#[ignore]`d until that is ruled on. It still takes part in
`trace_is_stable_across_clean_runs`.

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

- **Failures vs entries:** the 20 failing crashes give 18 `known-failures.toml` entries. In
  `crash_land_all_clean`, points 5 and 7 are both `git_push origin/testuser/feat--<gg:1>`. The ratchet key has no
  `n`, so their `before_apply` and `after_apply` failures share one entry each.
- **A regression can be masked:** the `lost_response` entry for that key covers point 7 (diverged). A future
  regression at point 5, which converges today, would also match it.

### Kinds with no point in any flow

| kind | why it has no point |
|---|---|
| `pr_title` | sync does not retitle by default (`sync_update_title: false`) |
| `pr_close`, `comment_create`, `comment_update`, `comment_delete`, `pr_draft` | no flow reaches them (nav comments off, no drafts, no closes) |
| `pr_ready`, `pr_approve` | they wrap functions with no callers |
| `stack_link` | the fakes' config sets GitHub stacks integration off, and the fake `gh` has no `stack` subcommand |
| `train_add`, `auto_merge`, `mr_squash`, `mr_pipeline` | GitLab land: the train flow is ignored (see below), and no flow uses auto-merge |
| `pr_base` (GitLab `mr update`) | the same: the GitLab land flow is ignored |

## The three worst failures

### 1. A crash during land maintenance strands HEAD on an entry branch

This is `crash_land_all_clean` at points 4, 5 and 7: `git_push` in `before_apply` or `after_apply`.

**What happens:** `gg land --all` merges #101, then retargets #102 and #103 to `main`. It checks out each upper
entry branch, rebases it and force-pushes it. A crash at that push leaves HEAD on `testuser/feat--<id>`. The config
still holds `direct_merge_attempt` (#101) and `land_maintenance` (the push is `attempted`). The next
`gg land --all --clean` exits 1 both times with:

> Current branch 'testuser/feat--…' is not a stack branch.

The run never gets as far as recovery, so the following state remains:
- #102 and #103 stay open (at point 7, #103);
- `main` is not advanced;
- every entry branch stays on the remote;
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

**When the last deletion already applied** (point 11, `after_apply` and `lost_response`): the remote matches the
reference, but the `deleting` entry is never settled, so the verdict is `left_markers`.

**`gg clean --all` recovers every one of these.** It deletes the remaining branches and clears the entries.
Because `land` exits 0 here, the user gets no hint that anything is left.

### 3. A resumed `land --all --clean` skips the clean

This is `crash_land_all_clean` at points 6 and 8 (`pr_merge` #102 and #103, `before_apply` and `after_apply`) and
point 7 (`git_push`, `lost_response`). Point 7's lost response ends land with "Remote mutation outcome is
uncertain" after #102 landed.

**What happens:** the next `gg land --all --clean` lands the remaining PRs, or adopts the one that already merged
("already merged"), and prints "Landed N PR(s)". It then never runs the clean step. All three entry branches stay
on the remote, with their deletions queued, until a manual `gg clean`.

`lost_response` on the merges converges. The mechanism there was not dumped.

## Ordinary-use finding: GitLab merge-train land never settles the last MR

This happens in the fake, with no crash involved. With merge trains on:
1. The first `land --all --clean` adds !101 to the train and exits. The fake merges it at once.
2. The second run sees !101 merged, queues its branch deletion, retargets !102 to `main`, force-pushes it and adds
   it to the train.
3. The third and later runs print "→ MR !102 (Add b) — already merged / OK Landed 1 MR(s)" every time. They keep
   !102 in the stack's `mrs` mapping, never queue its deletion and never drain !101's.

Only `gg clean --all` reaches a clean state: it deletes !101's branch and the stack.

Compare plain `land --all`, without `--clean` (the first observation for this task). Its third run did drop the
!102 mapping and queued both deletions. So with `--clean`, the "already merged" path for the last MR does not
complete.

This needs checking against real GitLab before it is treated as a bug: the fake merges on train add. It blocks
`crash_gitlab_land_train`, because the reference run leaves `pending_remote_branch_deletions` set.

## Proposed migration order

The evidence changes the order in spec §8 slightly:

1. **Remote branch deletions, including the land-side drain.** This fixes 14 of the 20 failures: failures 2 and 3,
   with `git_delete` and the `pr_merge` / `lost_response` points. The deletion primitive already recovers under
   `gg clean`. What is missing is that a rerun of `land --clean` must drain the queue, even when the stack is empty
   or when it resumes after a crash. This was already first in §8 and the evidence confirms it.
2. **Land maintenance (retargets, pushes, local rebases).** This fixes the remaining 6, failure 1, which is the
   most severe: the next command is blocked outright. Recovery has to restore the stack branch before anything
   else.
3. **GitLab land: queue, auto-merge, squash and pipeline.** This moves up from fifth. The flow is blocked today by
   an ordinary-use problem (above), and `train_add`, `auto_merge`, `mr_squash` and `mr_pipeline` have no coverage.
   The flow table needs a GitLab reference that ends clean before this kind can be measured.
4. **Direct merge.** `pr_merge` itself recovers: `after_apply` on #101 converges, and the #102 and #103 failures are
   the land drain in step 1. Little is left once steps 1 and 2 land.
5. **Review creation and replacement follow-ups.** `pr_create` converged at all 15 crashes on both providers. This
   moves down from third.
6. **Convergent sync changes (barrier only).** `git_push` and `pr_body` in sync converged at all 27 crashes.

## Runtime

**This suite (macOS, debug build, default test threads, build cached):** about 7 minutes. The time is mostly
waiting, not compute:
- a land point costs about 12 s, against about 2.5 s for a sync point;
- `gg land --all` sleeps 2 s between landed PRs (`land.rs`, `interruptible_sleep(Duration::from_secs(2))`);
- `crash_land_all_clean` runs 33 crashes, each with a full land.

The new `crash` job has a 30-minute timeout. The crash target is also part of the existing `test` job
(`cargo test --all-features`, 15-minute timeout). Locally that command took 11 minutes, so the 15-minute limit is at
risk on slower runners.
