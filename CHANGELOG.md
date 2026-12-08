# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.11.0] - 2026-12-08

### Fixed

- When gg writes a `GG-Parent` or `GG-ID` trailer, it adds the line to the commit's existing trailer block instead of starting a new paragraph. Before, every stack entry after the first carried `GG-Parent` in a paragraph of its own, so git's trailer tools (`git interpret-trailers`, `git log --format=%(trailers)`) saw only `GG-Parent` and missed `GG-ID` and any `Signed-off-by` above it. gg reads its trailers itself and was unaffected. Commits whose `GG-Parent` is already right keep their message, so existing stacks are not rewritten. A commit changes layout only when gg rewrites its trailers anyway. (#633)
- On GitLab, CI status comes from the MR's head pipeline only. `glab mr view` also reports GitLab's older `pipeline` field, which can name a different pipeline, and gg used to report success if either one passed. `gg land --wait` could then merge an MR whose head pipeline was still running, and `gg ls` and the MCP server could show `success` for it. (#636)
- On GitLab, `gg land` without `--wait` merges the MR now while its pipeline is still pending or running. It used to call `glab mr merge`, which turns on auto-merge whenever the MR has a pipeline: the MR was only queued, yet gg reported it merged and went on with the stack. If the project requires a passing pipeline, GitLab now refuses the merge and gg reports it. An MR whose pipeline failed or was canceled is still refused. (#626)
- `gg land --wait` on GitLab no longer waits until its timeout (30 minutes by default) on an MR whose pipeline was skipped (every job skipped by CI rules or `[ci skip]`). A skipped pipeline is finished: gg merges and GitLab's project settings decide whether it accepts the merge. `ci_status` in JSON output (`gg ls --json`, `gg land --json/--jsonl`, the MCP server) reports such a pipeline as `skipped` instead of `unknown`. (#625)
- A plain `gg land` run without a terminal (a script, CI or an agent) used to treat its "Merge PR #N?" prompt as "no" and exit 0 having merged nothing. It now exits with an error saying so and pointing at `--json`/`--all`. (#619)
- `gg land` works on GitHub native stacks: it merges each stacked PR through GitHub's asynchronous merge endpoint (head-bound, following a request GitHub already holds on a rerun), leaves retargeting and restacking the PRs above to GitHub instead of retargeting and force-pushing them itself, and waits for GitHub to retarget a PR before landing it. A merge GitHub is still finishing stops `gg land` with "GitHub is still merging PR #N"; the rerun follows that request instead of merging again, and if GitHub finishes it while the rerun is still checking the PR, the rerun reports it as already merged and carries on. `stacks_integration = off` keeps the previous flow. (#617, #624)
- `gg land --clean` now cleans up after a stack was landed over several runs, when each earlier-landed entry's merged commit is still the one in the local stack. An entry an earlier `gg land` rebased before merging it (a lower entry of a multi-entry run) counts too. An entry land cannot prove it merged (for example one you amended without syncing) still keeps the stack. (#614, #620)
- A crash or lost response while deleting a landed branch is settled by the next `gg land --clean` or `gg clean`. (#614)
- A lost response on a branch delete is settled in the same run, by reading the remote branch, for `gg sync`'s deletions of dropped entries as well as for landed branches. A failed delete that left the branch at the authorized commit is an ordinary error and stays queued. (#614)
- A branch delete the remote refuses (a protected branch or a server hook) is now reported as rejected and stays queued, instead of an uncertain outcome. (#614)
- `gg land` now puts your checkout back after it was interrupted while rebasing the rest of the stack, if HEAD is still where land left it and the tree is clean. Before, the next `gg land` refused with "not a stack branch". (#620)
- `gg land --clean` no longer removes a stack when its cleanup rebase onto the base conflicts, or leaves commits that are not on the base. It keeps the stack (rebased in the "commits remain" case), warns "Kept stack ...", and keeps the land deletions queued for `gg clean`. This also covers an unsynced amend merged in the same run, which earlier versions cleaned away. From a detached HEAD (`gg mv`, `gg prev`, `gg first`), cleanup checks out the stack branch before its rebase, so it cleans exactly as from the stack branch. (#620)
- A forge rejection of a post-merge retarget or force-push no longer leaves an attempt marker. The error says nothing was changed and to rerun `gg land`. A lost response is settled from the forge in the same run. (#620)

### Changed

- Compatibility: while a remote change is pending in the remote change journal (for example a queued remote branch deletion), gg writes `.git/gg/config.json` at schema 3, and v0.10.12 and v0.10.13 refuse to modify the repository until it is settled. Once nothing is pending, gg writes schema 2 again, so those versions work with the repository again (#614).
- After a crash, rerunning `gg land` re-checks each retarget or push it had finished. If someone closed the next PR or pushed to its branch in between, the rerun stops instead of skipping that step. (#620)
- A confirmed `gg reconcile --discard-pending`, or one with nothing to ask, also drops checkouts `gg land` saved during an interrupted rebase. Declining changes nothing. (#620)
- The README presents Alas as the GUI for git-gud and is reorganized to read friendlier; the mdBook introduction mentions Alas too (#618).
- Updated locked dependencies: `ctrlc` to 3.5.4 (#615), `console` to 0.16.7 (#616), and `serde_json` to 1.0.157 (#627). The test-only `toml` dev-dependency was updated to 1.0, and CI allows macOS test jobs 20 minutes (#611).

### Internal

- Crash-test harness for remote changes (#613)
- Remote change journal types and config schema 3 (#613)
- Remote branch deletions use the remote change journal; `config.json` is schema 3 while one is pending. (#614)
- Post-merge retargets and pushes of `gg land` use the remote change journal. (#620)
- Sync's review-creation intents and replaced-review follow-ups (the closing comment and close of a replaced review) use the remote change journal; `config.json` is schema 3 while one is pending, and older configs holding the previous `review_creation_intents` and `replacement_followups` fields are read as before. Output is unchanged. After a closing comment or close the forge refuses, the follow-up goes back to its planned step and the next `gg sync` retries it at once, without listing the old review's comments first. After an interrupted sync, a resumed comment or close re-reads the old review first (one extra read per step), so it still refuses unless that review is open at its recorded source and target. (#621)
- `gg land`'s direct-merge attempts are journaled in the remote change journal instead of a per-stack field, so an unreadable entry is listed by `gg reconcile` as undetermined. After a lost merge response, land reads the PR one fewer time. (#622)
- `gg land`'s GitLab landing requests (squash disable, pipeline start, merge-train queue and requeue, auto-merge) are journaled in the remote change journal instead of two per-stack fields, so an unreadable entry is listed by `gg reconcile` as undetermined. Output and messages are unchanged. Squash and pipeline now write the operation barrier before saving their journal entry (previously the entry was saved first). This matters only if gg dies between the two writes: a crash there leaves a barrier with no entry, which recovers like the other journaled kinds. (#623)
- The crash harness's GitLab train flow runs its next command once per queued MR, and every crash point in the covered flows now converges, so the known-failures list is empty. (#620)
- `gg sync`'s leased pushes, title, body and base edits, nav comments and GitHub stack link run through the remote change executor as barrier-only changes (no journal entry, no new persisted field). Output and messages are unchanged. The crash harness now reaches each of these on GitHub and GitLab (except the stack link, which has no CI crash flow) and fails if any traced remote change runs outside the executor. (#630)
- Deflaked tests: a GitLab requeue checkpoint test now pauses gg before removing its blocker (#628), pause hooks publish their ready files by rename so a test cannot read them half-written (#629), the PTY helper self-tests no longer stop when `cargo test` runs from a terminal (#634), and the branch-delete race heartbeat and the crash oracle's entry names no longer flake (#635).

## [0.10.13] - 2026-12-03

### Fixed

- `gg land` no longer leaves the landed entry's remote branch behind (#598 cases 1-3). It queues a deletion at the merged commit in the same config write that removes the review mapping, with or without `--clean` and even when no local entry branch exists. `gg clean` (with or without `--all`) and `gg land --clean` drain the queue: a branch an open review still targets is kept with a warning and retried by the next `gg clean`, and a branch that moved since the merge is reported and never deleted. `gg sync` leaves these deletions alone (#612).

### Changed

- Branches merged from now on are queued and deleted by `gg clean`, even once a stack's configuration is gone. Branches earlier versions already left behind have no queued deletion: delete them with `git push origin --delete <user>/<stack>--<gg-id>` after confirming the review merged (#612).
- `gg reconcile --dry-run` lists queued deletions with their review, and `gg reconcile --discard-pending` drops them and keeps the branch (#612).
- `gg clean --json` and `gg land --json` gain an additive `remote_deletions` object (`deleted`, `deferred`, `blocked`), omitted when all are empty. `gg clean` exits non-zero when a deletion is blocked (#612).
- Updated the `toml` dependency to 0.9 (#609). CI uses `actions/cache` v6 (#610).

## [0.10.12] - 2026-12-03

This release stabilises v0.10.11, which regressed several everyday flows that worked in v0.10.10.

### Added

- `gg reconcile` can inspect and settle the recovery markers an interrupted `gg sync`, `gg land` or `gg clean` leaves behind. `gg reconcile --dry-run` lists every marker and what reconcile would do with it, without changing anything. `gg reconcile --discard-pending` abandons the markers gg cannot settle itself, after printing what each one tracked; with `--json` it requires `--yes`, and `--yes` alone only approves metadata normalization. Without `--json` it prints what each discarded marker abandons, and it changes nothing on the forge. Markers that the forge can answer are resolved from provider state instead of blocking the next command (#608).

### Changed

- JSON and JSONL failures keep their command object: a `gg land` that fails after it started still prints the `land` object (or the `summary` event) with the entries landed so far, `remaining` and `error`, and exits 1; `gg sync` likewise lists the reviews it created before the failing step. `gg sync` now reports a review it retargeted with action `retargeted`, both on the `--jsonl` `pr_updated` event and on the entry in `--json` output, where v0.10.10 said `updated` (see Fixed). Only a failure before the command starts prints the bare `{"version": 1, "error": "..."}`. For `gg land`, the entry being landed when it failed is listed with `"action": "error"`; its merge may already have reached the forge, so `landed` can contain entries that are not merges. Filter on `action` (#608).
- `gg sync`, `gg land` and `gg clean` record one undo record per command instead of one per internal step. A no-op re-sync of a ten-entry stack used to write about twenty records and a three-entry `gg land --all` eleven, which pushed the real history out of the 100-record log. `gg undo --list` now shows one row per command, and `gg undo` treats the command as a unit, as in v0.10.10 (#608).
- State on disk is versioned. `.git/gg/config.json` has a `schema_version` (2), and each operation record is written at the lowest version it needs: a single-step command keeps the v0.10.10 shape (schema 2) and a multi-step command is schema 3. A gg that finds a file written by a newer gg refuses to modify it ("written by a newer gg ... Upgrade gg to modify this repository") before changing anything, while read-only commands (`gg ls`, `gg log`, `gg undo --list`, `gg reconcile --dry-run`) keep working. Older releases do not perform this check: they list schema-3 records as not undoable, so a plain `gg undo` from an older binary skips a multi-step command and reverts the newest record it understands. Upgrade every machine and tool that shares a repository. Do not run v0.10.10 commands in a repository while `gg reconcile --dry-run` still lists recovery markers: v0.10.10 knows only pending remote branch deletions and drops every other marker the next time it saves the config, so it can, for example, forget a review creation whose response was lost and open a duplicate review (#608).
- A remote branch deletion whose response was lost is retried when the branch is still at the commit gg tried to delete: the deletion is leased on that commit, so it did not happen. The retry still refuses while an open review targets the branch. v0.10.11 kept such a deletion as unresolved (#608).
- `gg land` reports a closed review on a branch from before `gg unstack` as `skipped_closed` and carries on, like any other closed review. v0.10.11 refused to land (#608).
- The release workflow inlines cargo-dist's single-use Homebrew helpers before the strict `brew style` check, so the `gg-stack` and `gg-mcp` formulas publish without a manual tap fix (#607).

### Fixed

- After an interrupted command, recovery and `gg undo` now look at the right step of the command. A `gg land` that merged a PR and then stopped during a local rebase is no longer treated as if the merge was never sent (#608).
- A pending `gg sync` review creation, a rejected remote branch deletion and a `gg land` retarget, merge or GitLab queue marker are resolved from what the provider reports. A rejected request counts as not applied, and an ambiguous one is kept for `gg reconcile` (#608).
- A lost review creation whose own matching review was retargeted or pushed to by hand is left for `gg reconcile` instead of opening a duplicate (#608).
- When a review creation fails without a clear answer from the forge, the error now says the next `gg sync` settles whether it was created (`gg reconcile --dry-run` shows the pending creation) (#608).
- `gg sync` retargets a review whose target is not the one the stack needs, as v0.10.10 did, and reports it: a "Retargeted" line in human output, and action `retargeted` on the `--jsonl` `pr_updated` event and on the `--json` entry. A retarget wins over `updated`; the entry's `pushed` field still says whether the branch was pushed. In v0.10.11 it stopped with "does not have the expected source and target" after a published commit was dropped or fixed up with plain `git rebase -i`, after a review was retargeted by hand, or after the lower stack was amended following `gg unstack`. Sync still stops when a review's source branch is not this entry's (#608).
- `gg sync` sends title and description edits only when they change the review, as it already does for the base (#608).
- `gg land` retargets a draft review above the landed entry, as v0.10.10 did; the draft stays a draft and is still skipped when gg reaches it. In v0.10.11 it stopped with "Refusing retarget of PR #N to main: invalid state" (#608).
- `gg land --all` works in a fresh clone: when a remaining entry has no local branch, gg creates it from `origin/<branch>` before rebasing it. In v0.10.11 it merged the first entry and then failed with "cannot locate local branch". If the remote-tracking branch is missing too, the error names the branch and says to run `git fetch origin` or `gg sync` (#608).
- `gg land --clean` lands the rest of a stack whose first reviews were merged on the forge: it completes them as `--no-clean` does, retargeting the next review to the base branch before merging it. In v0.10.11 it failed with "targets ..., expected 'main'; refusing to land it" (#598, case 4; cleanup of left-over remote branches is still tracked there) (#608).
- The interrupted-rebase marker left behind when a rebase gg stopped on is ended with plain `git rebase --abort` (instead of `gg abort`) is now cleared automatically, so `gg ls --json` and other commands no longer fail on it (#608).
- On GitLab, `gg land --wait` no longer gets stuck after it started a missing pipeline that then failed: once you amend the entry and run `gg sync`, the next `gg land` drops the pipeline it started for the old head and handles the new head as usual (it starts a pipeline if GitLab reports none, rechecks approval and queues the new head). In v0.10.11 every later `gg land` failed with "GitLab pipeline identity changed for MR !N". A pipeline record gg cannot verify is listed by `gg reconcile --dry-run` and can be dropped with `gg reconcile --discard-pending` (#608).
- `gg reconcile --dry-run` writes nothing. In v0.10.11 every dry run added an entry to `gg undo --list` and could sweep or prune operation records (#608).
- `gg reconcile` works without a usable provider for what needs none: it settles pending remote branch deletions (read from the remote) and this worktree's interrupted-rebase marker, lists every other marker as `unknown` and keeps it, and says the rest needs the provider. In v0.10.11 it stopped with the provider error before doing anything. With nothing of that kind to settle, it still fails with the provider error (#608).
- `gg sync` no longer fails on a PR linked into a native GitHub stack: it only edits a review's base when the base actually changes, and when GitHub blocks a needed retarget it says to run `gh stack unstack` instead of showing the raw GraphQL error (#608).

## [0.10.11] - 2026-12-02

### Added

- `gg sync --rebase-if-needed` retargets the next review after a parent lands and keeps surviving commit SHAs when the forge reports that they can merge unchanged. A verified squash or a required rebase still replays the remaining entries. The default `gg sync` behavior is unchanged (#497).

### Changed

- Compatibility: `gg land` rechecks approval immediately before every landing mutation, including each entry selected by `--all` or `--until` and in `--wait` mode. Previously, `--all` skipped the per-entry approval check. On GitLab the check also covers pipeline start, squash updates, and merge-train queue and requeue, and `--admin` does not bypass it. Only the GitHub `--admin` override still bypasses approval (#520, #522, #524, #526, #528, #530, #534).
- `gg undo` without an ID skips operation records that changed nothing and undoes the most recent record that did; `gg undo <id>` can still target a no-op record. `gg land` records are never locally undoable: `gg undo` skips them, `gg undo <id>` refuses them with reason `remote`, and `gg undo --list` marks them as not undoable. Previously, after a multi-entry land, `gg undo` could reset a downstream branch to its pre-rebase commit while the remote kept the rebased one (#605).
- `gg sync` checks the provider CLI, installation, and authentication before it opens an operation record whenever remote work is possible (#499).
- `gg lint --until` and `gg run --until` freeze the selected entries before any rewrite and resolve them by stable identity afterwards. If a selected commit without a GG-ID can no longer be resolved after an amend, the command fails with a "Stack validation could not be completed" error instead of reporting success (#581).
- Updated locked dependencies: `clap` to 4.6.10 (#493, #496), `anyhow` to 1.0.105 (#495), `rmcp` to 3.12.1 (#504, #603), and `pin-project-lite` to 0.2.19 (#600). Refreshed vulnerable or yanked lockfile entries: `crossbeam-epoch` 0.9.20, `form_urlencoded` 1.2.3, `js-sys` 0.3.107, `libz-sys` 1.1.33, `lru` 0.18.2, `rand` 0.8.6, `rustix` 1.1.6, `url` 2.5.9, and `wasm-bindgen` 0.2.130 (#570). The test-only `nix` dev-dependency was added and updated to 0.32 (#499, #500). No minimum supported Rust version is declared, and none was raised.

### Fixed

- `gg sync -u N --lint`, `gg lint --until N`, and `gg run --amend --until N` no longer drop commits above the `--until` boundary when a lint command amends a commit (#494).
- `gg lint` and `gg run` amendments keep a detached caller on its rewritten stack entry, including when a later step fails. They fall back to the exact original commit when the entry's identity is missing, duplicated, stale, or dropped (#505, #508).
- `gg sync` re-reads and authorizes the exact review before every push, retarget, metadata update, comment, close, and GitHub stack link. It also rejects replacement of a mapped review whose source branch does not belong to the stack (#501, #560).
- `gg sync` records each remote mutation in its own durable operation segment and finalizes it before JSONL or human progress output. A closed output stream no longer leaves remote work unrecorded (#502, #564).
- `gg sync` recovers an interrupted review creation without opening a duplicate review. It also persists and resumes replacement-review follow-up work, so an old review is still commented on and closed after a failure (#503, #561).
- Pending remote branch deletions are reauthorized immediately before the exact-OID push. Their uncertainty barrier is persisted before the `deleting` marker, and deferred deletions keep accurate operation snapshots, so earlier local work stays undoable (#509, #559, #582).
- `gg sync` keeps the GitLab draft prefix when it updates the title of a draft MR, so the MR is not marked ready for review (#537).
- `gg clean` journals each remote branch deletion. It refuses to delete a branch that an open review still targets and opens an operation record only at the first mutation. When local entry cleanup is incomplete, it keeps the stack configuration and no longer force-removes the worktree it runs in or other linked worktrees without confirmation (#510, #556, #557, #558).
- Operation records, configuration saves, and interrupted-rebase markers are crash-durable: guard writes are retry-safe, directory entries are fsynced, and post-rename durability failures are reported. Malformed interrupted-rebase evidence now fails closed instead of being discarded. Recovery records are retained when operation history is pruned (#498, #513, #514, #554, #555).
- `gg land` creates its operation record only after provider preflight. It persists confirmed merge effects before cleanup or success output, and reports provider and finalization failures separately instead of letting one hide the other (#511, #562).
- `gg land` on GitLab can recover interrupted pipeline creation, squash updates, auto-merge queueing, and merge-train queue and requeue attempts without resubmitting them. Requeues revalidate the MR head first, and every recovery record must carry exactly one action marker (#515, #516, #517, #518, #532, #563, #565).
- `gg land` binds each landing request to the review number, source branch, head SHA, and target that were validated and approved. An ambiguous direct merge is recovered from its durable record without being resubmitted, and is then finalized through the normal completion path (#566, #567, #569, #588).
- Post-merge maintenance in `gg land` (retargeting, local rebases, and downstream force-pushes) is journaled per step and validated against durable and live evidence before recovery. It is finalized before its progress cursor advances and fails closed on conflicting evidence. Land-owned rebases pass `--no-update-refs`, so `rebase.updateRefs` cannot move sibling branches (#568, #571, #572, #574, #576, #577, #578, #579, #580, #584, #585).
- `gg land` restores the caller's attached branch or detached commit after post-merge rebases (#589).
- `gg land --all` reconciles reviews already merged or closed outside gg. It skips them during downstream retargets, rebases, and force-pushes, and rebases the remaining open entries once, past the whole merged prefix (#592).
- `gg land --clean` and `land_auto_clean` no longer run cleanup after landing stops with an error. When every entry landed before the error, the summary says that cleanup was skipped, and the refs and recovery state are kept for a rerun (#599).
- `gg land` refuses to rebase the remaining branches while tracked files have uncommitted changes, instead of discarding them during checkout. Commit or stash the changes and rerun `gg land` to finish; untracked files do not block it (#602).
- Post-merge recovery in `gg land` no longer gets stuck when an unrelated local branch moves during a direct merge, retarget, or push step. Movement of `HEAD`, the stack branch, or its entry branches is still recorded and fails closed (#604).
- `gg sync` no longer records unrelated branch movement as its own change when every pending remote branch deletion is deferred on the first open-review lookup, so `gg undo` can no longer revert that movement (#601).

### Improved

- Release builds keep the maintained `gg-stack` and `gg-mcp` Homebrew smoke tests when cargo-dist regenerates the formulas, and fail before publishing if Ruby syntax or strict Homebrew style checks fail (#507).
- Documentation builds still run for pull requests from forks but no longer try to publish their previews (#538).
- Integration tests own their subprocess groups and clean them up reliably. GitLab requeue regressions use causal readiness handshakes (#506, #512, #536).

### Known issues

- `gg land --clean` can leave the remote branches of merged entries behind, and can fail on a prefix that was merged through the provider. As a workaround, run `gg land --no-clean`, then `gg clean`, and delete any remote branch that is still left over. See [issue 598](https://github.com/mrmans0n/git-gud/issues/598).
- Recovery of a `gg land` that stopped after a local downstream rebase still requires every represented local branch to be unchanged. Moving any of them, related or not, blocks recovery of that land's pending maintenance. See [issue 606](https://github.com/mrmans0n/git-gud/issues/606).

## [0.10.10] - 2026-11-19

### Changed

- Updated `regex` to 1.13.2 (#490) and `ctrlc` to 3.5.3 (#491)

### Fixed
- GitLab landing starts a missing required MR pipeline before queueing auto-merge, fails closed when project merge-train settings cannot be read, and revalidates that each MR is open, non-draft, and still targets the stack base before every remote mutation (#492).

## [0.10.9] - 2026-11-18

### Added
- `gg land --rebase-if-needed` skips rebasing and force-pushing the remaining stack branches after a merge when the landed commit reached the base branch unchanged and the next PR/MR still merges cleanly, and rebases as before otherwise.
- `gg ls --json` and `gg log --json` stack entries include `auto_merge`, which is true when GitHub auto-merge is enabled or a GitLab MR is set to auto-merge or is on a merge train.

### Fixed
- GitLab landing now honors `--no-squash`, fails closed when the project squash policy is unavailable, invalid, unknown, or requires squashing, and re-queues merge-train MRs only after a source-branch update. Manual or pipeline cancellations stop the wait instead of timing out (#488).
- `gg land` now persists remote mutation uncertainty before GitLab setting and landing requests, and saves cleanup and operation state before terminal JSONL events, preserving accurate records when a response or output consumer disconnects.

### Changed
- Updated the locked `rmcp` dependency to 3.11.0 (#489).

## [0.10.8] - 2026-11-17

### Added
- `gg land --no-rebase` skips rebasing and force-pushing remaining stack branches after each merge, avoiding repeated CI runs when used with `--no-squash` (#487).

### Changed
- Updated locked dependencies: `rmcp` to 3.10.0 (#483), `clap_complete` to 4.6.12 (#485), `clap` to 4.6.8 (#484), and `uuid` to 1.29.3 (#486).

## [0.10.7] - 2026-11-11

### Added
- Stream per-entry and per-command lint progress from `gg sync --jsonl`, including failed command output, timings, amendment state, and the first failing commit and command in abort errors (#482).

## [0.10.6] - 2026-11-11

### Fixed
- Avoid scanning completed GitLab merge-train history when resolving MR status, preventing long `gg ls --json` delays on projects with large train histories (#479).
- Queue approved GitLab merge-train MRs with auto-merge before CI finishes, and stop promptly if their pipeline fails before joining the train (#480).

### Changed
- Forward the selected squash behavior to GitLab merge-train requests, including `--no-squash` (#480).
- Update `rmcp` to 3.9.0 (#468, #471, #473, #475), `skim` to 5.9.0 (#469, #474), `tokio` to 1.54.1 (#470), and `uuid` to 1.29.2 (#472, #476, #477).

## [0.10.5] - 2026-10-20

### Fixed
- Rebase only the unlanded commits after each successful `gg land --all` merge, restore the original branch when rebasing fails, and avoid repeating Git's error output (#467).

## [0.10.4] - 2026-10-19

### Fixed
- Retry transient GitLab MR fetch failures after rebasing during `gg land`, and report the underlying provider error if retries are exhausted (#466).
- Bind branch reattachment to the target repository and worktree rather than the process working directory or inherited Git environment (#460).
- Prune published branches of dropped stack entries during sync and clean using exact-OID leases, while preserving branches still targeted by open reviews (#454).
- Select remote stack tips by ancestry when checking out per-entry branches, recover the complete stack, and reject divergent tips or invalid bases before local mutation (#453).

### Changed
- Update dependencies including `rmcp`, `skim`, `thiserror`, `uuid`, `tokio`, `serde_json`, and `schemars` (#449, #450, #451, #452, #455, #456, #457, #458, #459, #461, #462, #463, #464, #465).

## [0.10.3] - 2026-09-22

### Fixed
- `gg rebase` now preserves checked-out base branches in linked worktrees instead of trying to move them (#448).

### Changed
- Updated dependencies including `skim`, `uuid`, `console`, `rmcp`, `clap`, and `clap_complete` (#439, #440, #441, #442, #443, #444, #445, #446, #447).

## [0.10.2] - 2026-09-08

### Added
- `gg land --jsonl` now emits flushed NDJSON events for the start of a run, readiness and merge-train polling, each entry outcome, and the final summary (#438).

### Changed
- Updated dependencies including `uuid`, `skim`, `rmcp`, and `dirs` (#429, #430, #431, #432, #433, #434, #435, #436, #437).

## [0.10.1] - 2026-08-13

### Added
- `gg ls` can now include local-only stack snapshots for branches that do not have provider metadata yet (#428).

### Fixed
- `gg land --wait` now releases the operation lock while waiting, so other `gg` commands are not blocked during long merge waits (#427).

### Changed
- Updated dependencies including `rmcp`, `clap`, `clap_complete`, `skim`, and `thiserror` (#420, #421, #422, #423, #424, #425, #426).

## [0.10.0] - 2026-08-01

### Added
- `gg sync` can now integrate native GitHub Stacks relationships when syncing stacked pull requests (#418).

### Changed
- Updated dependencies including `rmcp`, `clap`, and `semver` (#416, #417, #419).

## [0.9.12] - 2026-07-30

### Added
- `gg inbox` can now stream progressive refresh updates while provider data is still loading (#415).

### Changed
- Updated `rmcp` to v3.0.1 (#413, #414).

## [0.9.11] - 2026-07-29

### Fixed
- `gg sync` keeps its progress spinner moving during sync work (#402).

### Changed
- Agent skill routing now selects `gg` workflows by user intent instead of requiring exact command names (#412).
- Updated dependencies including `clap`, `clap_complete`, `schemars`, and `skim` (#396, #397, #398, #399, #400, #401).

## [0.9.10] - 2026-07-21

### Added
- Native client protocol support for stacked workflows (#394).

### Fixed
- `gg absorb --and-rebase` now avoids launching an editor during autosquash rebases (#387).

### Changed
- Updated dependencies and workflow actions, including `anyhow`, `serde`, `serde_json`, `skim`, `thiserror`, `tokio`, `clap`, and `actions/checkout` (#384, #385, #386, #388, #389, #390, #391, #392, #393, #395).

## [0.9.9] - 2026-07-19

### Changed
- Updated dependencies across the CLI/MCP stack, including `actions/checkout`, `ratatui`, `rmcp`, `uuid`, `regex`, `skim`, `anyhow`, `clap_complete`, `console`, `indicatif`, `clap`, and `tokio` (#357, #358, #360, #361, #362, #363, #364, #365, #366, #367, #368, #369, #370, #371, #372, #373, #374, #375, #376, #377, #378, #379, #380, #381, #382, #383).
- Refreshed repository command and test structure guidance.

## [0.9.8] - 2026-06-18

### Added
- `gg sync --json --stream` can now emit newline-delimited JSON events as sync progresses (#355).

### Fixed
- `gg sync --json --stream` now handles closed output pipes without surfacing spurious broken-pipe errors (#356).

### Changed
- Updated dependencies: `skim` to v4.8.0 (#354).

## [0.9.7] - 2026-06-10

### Added
- `gg ls` now detects and reports detached mid-stack commits that have not been integrated back into their stack (#348).
- `gg restack` can integrate detached mid-stack commits back into the stack, including amended commits after conflict resolution (#348).
- `gg continue` now resumes interrupted mid-stack integration flows after conflicts (#348).

### Fixed
- Interrupted operations are now finalized correctly by `gg continue`.
- Mid-stack integration dry-run output now reports stack names consistently in JSON and honors `--dry-run` for detached commits (#348).
- Stack metadata is normalized after folding mid-stack commits, keeping follow-up operations aligned with the updated history (#348).
- `gg sync --no-lint` output is simpler and avoids confusing lint messaging (#342).

### Changed
- Updated dependencies including `skim`, `serde_json`, `ratatui`, `uuid`, and `regex`.
- Integration tests now isolate global config state and cover the new mid-stack integration paths.

## [0.9.6] - 2026-05-19

### Fixed
- `gg land --wait --all` now reports GitLab merge-train queue positions from active train entries instead of stale historical IDs (#338).
- `gg land --wait` now preserves terminal GitLab merge-train states when active lookup misses, avoiding timeout loops after merged or skipped entries (#339).
- Completed GitLab merge-train lookup now prefers the newest matching entry to avoid stale terminal-state results (#340).

## [0.9.5] - 2026-05-19

### Fixed
- `gg land --wait` now handles GitLab merge-train polling more robustly (#334).

### Changed
- `gg land --admin` help now states its GitHub-only scope more clearly (#335).
- Updated dependencies: `git2` to v0.21 (#337).

## [0.9.4] - 2026-05-18

### Added
- `gg reconcile --yes` can now run non-interactively for automation flows (#332).

### Fixed
- `gg sync` now shows actionable `gg rebase --force` / `gg rebase --ignore-immutable` guidance when auto-rebase hits immutable commits (#333).

### Changed
- Updated dependencies: `clap_complete` to v4.6.5 and `rmcp` to v1.7.0 (#329, #330).

## [0.9.3] - 2026-05-10

### Added
- `gg co --wt` can now emit shell auto-cd snippets for worktree checkout flows (#328).
- `gg` now warns when stack branch prefixes do not match the expected stack naming pattern (#319).

### Changed
- Split `gg-cli` integration tests for smaller, more focused coverage.
- Updated dependencies: `rmcp` to v1.6.0, `skim` to v4.6.2, `tokio` to v1.52.3, and `clap_complete` to v4.6.4 (#321, #323, #326, #327).

### Fixed
- `gg land --wait` no longer prints a duplicate error when interrupted (#325).

## [0.9.2] - 2026-04-29

### Added
- `gg unstack` command to split a stack into multiple independent stacks (#309).
- Worktree support for `gg unstack` via `--wt/--worktree` (#313).

### Changed
- Provider default detection now follows the remote host more reliably (#303).
- `gg inbox` now uses provider-specific PR/MR labels (#306).
- Updated dependencies: `skim` to v4.6.1 and `clap_complete` to v4.6.3 (#304, #307).
- Skills setup docs are now agent-neutral (#308).

### Fixed
- `gg unstack` now hardens name resolution and rebase cleanup paths (#310).
- `gg sync` now recreates PRs when the source branch changes after unstack (#314).
- `gg land --clean` now preserves verified merge state during auto-cleanup so remote branches are deleted after successful landing (#318).

## [0.9.1] - 2026-04-24

### Changed
- `gg sync` now decouples title updates from description updates, avoiding unnecessary title churn during sync (#302).

### Fixed
- `gg sync` / `gg land` now retarget downstream GitLab MRs after a parent merge (#298).
- `gg rebase` now allows stacks with squash-merged commits (#296).

## [0.9.0] - 2026-04-20

### Added
- `gg undo` command: reverses the local ref/HEAD effects of the most recent
  mutating `gg` command. `gg undo --list` shows the recent operation log
  (newest-first, with id, kind, status, args, and undoability); `gg undo
  <operation_id>` targets a specific record. A second `gg undo` redoes the
  first (undo of an undo). Operations that touched a remote (`sync`, `land`)
  are recorded but refused for local replay — `gg` prints a provider-specific
  revert hint instead of silently rewriting published history. The working
  tree is never modified.
- Per-repo operation log at `<commondir>/gg/operations/*.json` feeds the new
  command. The log is a bounded ring buffer of 100 records; `Pending`
  records are never pruned so interrupted operations stay visible.
- `gg undo --json` emits a stable, additive response schema
  (`UndoResponse` / `UndoListResponse`) — see `docs/src/commands/undo.md`.
- MCP tools `stack_undo` and `stack_undo_list` shell out to the CLI for
  agentic undo / log-inspection workflows.
- Immutability guard for history-rewriting commands: `gg sc`, `gg drop`,
  `gg reorder`/`gg arrange`, `gg split`, `gg absorb`, and `gg rebase` now
  refuse by default to rewrite commits whose PR/MR is already merged or which
  are already reachable from `origin/<base>`. A new `-f, --force` flag (alias
  `--ignore-immutable`) bypasses the check for each of these commands.
- `gg log` smartlog view plus the `stack_log` MCP tool (#279).
- `gg sync --no-verify` to skip pre-push hooks when explicitly requested (#283).
- `gg restack` ancestry repair command (#289).
- `gg inbox` command for multi-stack actionable triage (#292).

### Changed
- **Behavior change — new lock acquisition.** `gg reorder`, `gg absorb`,
  `gg reconcile`, and `gg run --amend` now acquire the existing operation
  lock for the duration of their work. Concurrent invocations will serialize
  instead of racing, which closes a latent window where two of these
  commands running in parallel could corrupt ref state. User-visible
  effect: a second concurrent invocation will print "Another gg operation
  is currently running" and exit, instead of proceeding unsafely.
- `gg drop --force` now *also* overrides the immutability check, in addition
  to skipping the existing confirmation prompt. Scripts that previously
  relied on `--force` to silently rewrite merged commits will continue to
  succeed; interactive users get a stronger safety net before they opt in.
- Updated dependencies including `uuid`, `tokio`, and `rmcp` (#278, #284, #287).
- TUI polish including lazygit-style bottom bar key hints (#295).

### Fixed
- `gg rebase` now allows stacks with squash-merged commits to refresh cleanly,
  including cases where merged commits drop only after fetching the latest base
  branch (#294, #296).
- `gg sync` / `gg land` now retarget downstream GitLab MRs after a parent merge (#298).
- `gg undo --list` aligns the ARGS column correctly (#290).
- Removed stale research/docs cruft from the repo.

## [0.8.3] - 2026-04-16

### Added
- Stack navigation comments on GitHub and GitLab pull requests and merge requests via `gg sync` (#276)

### Changed
- Updated `clap` to v4.6.1 (#277)

## [0.8.2] - 2026-04-15

### Added
- `gg sync` now preserves manual pull request body edits while still managing the generated sections it owns (#272)

### Changed
- Updated dependencies: `tokio` to v1.51.1 and v1.52.0, `clap_complete` to v4.6.2, and `skim` to v4.6.0 (#267, #268, #269, #273)
- README refresh and cleanup

## [0.8.0] - 2026-04-13

### Added
- `gg run` command to execute commands across stack commits, with read-only, amend, discard, parallel, and JSON output modes (#258)
- `--admin` flag for `gg land` to allow PR approval bypass flows where supported (#262)

### Changed
- `gg split` now defaults to the interactive hunk-selection TUI, removing the need for a separate `-i` mode (#265)

### Fixed
- `gg split` no longer fails when the editor is left unchanged and the commit message would otherwise become empty (#263)

### Dependencies
- Updated `rmcp` to v1.4.0 (#256)

## [0.7.4] - 2026-04-08

### Fixed
- `gg clean` now falls back to a detached `HEAD` strategy when branch checkout fails because the branch is checked out in a linked worktree (#255)

### Changed
- Updated `skim` to v4.5.1 (#253, #254)

## [0.7.3] - 2026-04-05

### Fixed
- `gg sync --draft` no longer converts existing GitHub pull requests to draft unexpectedly

## [0.7.2] - 2026-03-26

### Added
- GG-Parent trailers and normalized stack metadata for stack-aware workflows (#237)

### Improved
- Stack workflow roadmap planning updates (#233, #235)

## [0.7.1] - 2026-03-20

### Fixed
- `gg sync --lint` now aborts and restores repository state on lint failure instead of continuing with sync side effects (#232)

## [0.7.0] - 2026-03-19

### Added
- `gg drop` command — remove one or more commits from the stack by position, SHA, or GG-ID (#223)
- `gg drop` alias: `gg abandon` (inspired by jj) (#223)
- `gg arrange` alias for `gg reorder` (#222)
- Drop support in `gg reorder` TUI — press `d` to mark commits for dropping (#222)
- MCP tools: `stack_drop`, `stack_split`, `stack_reorder` — expose drop, split, and reorder via MCP server (#225)

## [0.6.4] - 2026-03-18

### Fixed
- Resolve `.git/` paths via `commondir()` for worktree support — lint scripts in `.git/gg/` now work in linked worktrees (#221)
- Allow remote branch deletion in `gg clean` when provider check fails but ancestor check passes (#220)

## [0.6.3] - 2026-03-17

### Improved
- `gg sync` auto-rebase UX: when `auto_rebase` is enabled, the warning now says "Auto-rebasing..." instead of the confusing "Run 'gg rebase' first to update." (#219)

## [0.6.2] - 2026-03-14

### Added
- Global config file support (`~/.config/gg/config.json`) — personal defaults that apply across all repositories (#218)
- `gg setup --all` flag — full setup mode with all options organized into groups (General, Sync, Land, Lint, Worktrees, GitLab) (#218)
- `sync_draft` config option — create new PRs/MRs as drafts by default (#218)
- `sync_update_descriptions` config option — control whether PR/MR descriptions are updated on re-sync (#218)

### Changed
- `gg setup` (without `--all`) now only asks essential settings: provider, base branch, and username (#218)

## [0.6.1] - 2026-03-13

### Added
- `gg reorder` interactive TUI — drag-and-drop commit reordering with arrow keys, full ratatui interface with color-coded commit list, `--no-tui` fallback for sequential prompts (#215)

### Fixed
- `TerminalGuard` cleanup: raw mode and alternate screen are now reliably restored on panic, Ctrl+C, or early return in all TUI commands (#217)
- `--no-tui` integration test no longer requires a real terminal (#217)

## [0.6.0] - 2026-03-13

### Added
- `gg split` command — split any commit in the stack into two, by file or by hunk (#207)
- Interactive hunk selection (`gg split -i`) with a full ratatui TUI: two-panel layout (files + colored diff), hunk checkboxes, keyboard navigation (#209, #210)
- Inline commit message editing in the split TUI — both the new commit and the remainder commit messages are edited inline, no external editor needed (#213, #214)
- `--no-tui` flag for `gg split -i` to fall back to sequential prompts (#211)

### Fixed
- Split TUI: Ctrl+C now aborts properly in raw mode (#211)
- Split TUI: diff panel scrolling works correctly when hunks exceed visible area (#211)
- Split TUI: path truncation no longer panics on narrow terminals or non-ASCII file paths (#211)

### Changed
- Updated dependencies: `console` to v0.16.3 (#208)

## [0.5.6] - 2026-03-12

### Added
- Git operation lock detection: `gg` now checks for `.git/index.lock` before starting operations — if `git` is running concurrently, `gg` waits (up to 10s) instead of risking repository corruption (#204)
- `gg setup` now prompts for all configurable fields (base branch, username, lint commands) (#196)

### Fixed
- `gg sync --lint` no longer crashes after rebase drops landed commits — fixed out-of-range index in lint position calculation (#200)
- Network errors during auth check no longer show misleading "Not authenticated" message — `gg` now prints a warning and continues instead of blocking (#203)
- Sync lint regression test is now auth-independent and exercises the actual lint-after-rebase code path (#205)

### Changed
- Updated dependencies: `rmcp` to v1.2.0 (#197)

## [0.5.5] - 2026-03-11

### Fixed
- `gg land --wait --all` now shows CI failure details when stopping mid-stack — displays failed job names and stages instead of just "Landed N MR(s)" (#195)

### Changed
- Updated dependencies: `skim` to v4 (#192)

## [0.5.4] - 2026-03-09

### Fixed
- `gg land --wait` now shows error messages instead of silently exiting — errors were swallowed in non-JSON mode (#190)
- `gg land --wait` retries transient API failures (up to 5 consecutive) instead of aborting the entire wait on a single network hiccup (#190)
- `gg land --wait --json` no longer emits duplicate JSON objects on error (#190)

### Changed
- Updated dependencies: `rmcp` to v1.1.1 (#191)

## [0.5.3] - 2026-03-09

### Fixed
- `gg sync` now correctly detects when a branch needs rebasing even if local main is up-to-date — uses merge-base between HEAD and origin/main instead of comparing local main vs origin/main (#189)

### Changed
- Updated dependencies: `skim` to v3.7.0, `uuid` to v1.22.0, `rmcp` to v1 (#183, #184, #185, #186, #187, #188)

## [0.5.2] - 2026-02-24

### Fixed
- `gg land --wait` now responds to Ctrl+C promptly instead of waiting up to 10 seconds — replaced blocking sleep with interruptible 250ms-chunk sleep (#181)
- Second Ctrl+C during `--wait` now force-exits immediately via `abort()` (#181)
- Use `git describe` to find previous tag for changelog generation (#179)
- CI: fetch full history and tags for changelog generation

### Added
- Marketplace metadata for Claude plugin (#180)

## [0.4.2] - 2026-02-20

### Fixed
- `gg amend` / `gg rebase` no longer leave detached HEAD inside git worktrees — added `ensure_branch_attached` helper that safely re-attaches HEAD after rebase (#162)
- `gg land` now shows a message when a PR/MR is already merged or closed, instead of silently skipping (#163)
- `gg clean` now correctly detects squash-merged stacks as merged — removed overly strict commit reachability check that failed with squash/rebase merge strategies (#164)
- `gg ls --remote` now separates active and landed stacks — merged stacks shown at the bottom with ✓ marker (#164)
- `gg land --wait` no longer exits immediately after adding MR to merge train — added grace period for GitLab to register the MR in the train queue (#165)

### Changed
- Updated dependencies: `anyhow` to v1.0.102, `clap` to v4.5.60 (#160, #161)

## [0.4.1] - 2026-02-19

### Fixed
- `gg amend` no longer falsely reports "Unstaged changes detected" in git worktrees — replaced libgit2 status checks with `git diff` subprocess (#158)
- `gg amend` no longer leaves detached HEAD after amending a non-tip commit in a stack (#159)

## [0.4.0] - 2026-02-19

### Added
- `--json` flag for `gg ls` — structured JSON output for single stack, all stacks, and remote stacks (#150)
- `--json` flag for `gg sync` — per-entry results with action/error fields and warnings (#152)
- `--json` flag for `gg land` — partial results, merge train support, error tracking (#154)
- `--json` flag for `gg clean` — requires `--all` in JSON mode for safety (#155)
- `--json` flag for `gg lint` — per-commit, per-command pass/fail results (#155)
- `gg ls --json` automatically refreshes PR/MR state from provider API (best-effort) (#156)

### Fixed
- Dynamic PR/MR labels in all user-facing messages — uses provider detection instead of hardcoded strings (#153)
- `gg lint` now runs commands from repo root directory, fixing relative path issues (#157)
- Lint failures are now surfaced as warnings in `gg sync --json` output (#155)
- Push failures in JSON mode no longer discard accumulated entry results (#152)
- Rebase output no longer contaminates JSON stdout (#152)

## [0.3.3] - 2026-02-18

### Added
- `unstaged_action = "add"` option to automatically stage all unstaged changes and continue during amend (#148)
- Integration test for `unstaged_action = "add"` behavior (#149)

## [0.3.2] - 2026-02-18

### Added
- `gg amend` warns about unstaged changes and offers to auto-stash them (#144)
- `unstaged_action` config option (`ask`, `stash`, `continue`, `abort`) to set default behavior for unstaged changes during amend (#145)
- `gg setup` now writes `unstaged_action` explicitly in config

## [0.3.1] - 2026-02-17

### Added
- `gg sync` now detects when stack base is behind `origin/<base>`, warns, and suggests rebasing first (#143)
- `gg sync --no-rebase-check` to bypass behind-base check for a single sync (#143)
- `sync_auto_rebase` (`sync.auto_rebase`) config to auto-run rebase during sync when threshold is met (#143)
- `sync_behind_threshold` (`sync.behind_threshold`) config to tune/disable behind-base checks (`0` disables) (#143)
- `gg ls` shows a `↓N` indicator when stack base is behind `origin/<base>` (#143)
- mdBook documentation with GitHub Pages deploy and PR previews (#139)

### Fixed
- Use hidden progress bar when stderr is not a TTY (#141)

### Dependencies
- Updated clap to 4.5.59 (#142)
- Updated indicatif to 0.18.4 (#140)

## [0.3.0] - 2026-02-14

### Added
- `--no-limit` / `-n` flag for `gg absorb`: search all commits in the stack instead of the default 10 (#138)
- `--squash` / `-s` flag for `gg absorb`: squash fixup commits directly instead of creating fixup! commits (#138)

### Changed
- Upgraded git-absorb dependency to 0.9 (#137)

### Improved
- Comprehensive integration tests for absorb (basic, worktree, edge cases) (#137, #138)

### Dependencies
- Updated uuid to 1.21.0 (#135)
- Fixed Homebrew formula capitalization and lint

## [0.2.1] - 2026-02-13

### Fixed
- `gg absorb` now works correctly in linked worktrees by setting `GIT_DIR`/`GIT_WORK_TREE` for the git-absorb library (#134)
- `gg rebase` no longer fails when the base branch is checked out in another worktree — uses `git update-ref` instead of checkout (#134)

## [0.2.0] - 2026-02-13

### Added
- Managed worktree support: `gg co --wt`/`--worktree` creates a git worktree for the stack (#133)
- Configurable worktree base path via `worktree_base_path` in config (#133)
- `[wt]` indicator in `gg ls` for stacks with associated worktrees (#133)
- `gg clean` detects and removes worktrees for merged stacks with confirmation (#133)

### Fixed
- Shared state across git worktrees using `commondir` (#131)
- Handle branches checked out in worktrees during clean (#132)
- Fall back to git-based merge detection when provider check fails (#133)
- Strip redundant version and article from Homebrew formula

## [0.1.16] - 2026-02-11

### Fixed
- Reload stack state after rebase in merge train flow (#129)
- Sort merge train results ascending to fix position calculation (#128)
- Preserve draft state when syncing existing GitLab MRs (#125)

## [0.1.15] - 2026-02-10

### Fixed
- Preserve lint changes when adding GG-IDs during sync (#123)

## [0.1.14] - 2026-02-09

### Fixed
- Prevent stack cleanup when unsynced commits exist (#121)

## [0.1.13] - 2026-02-07

### Fixed
- `gg lint` rebase conflicts now stay on stack branch instead of detached HEAD (#120)
- `gg continue` properly updates stack branch after resolving lint conflicts (#120)

### Improved
- Better UX when rebase conflict occurs during lint (#118)

## [0.1.12] - 2026-02-07

### Changed
- Remove Windows from cargo-dist targets (skim-tuikit dependency uses Unix-only APIs)

### Added
- Automated releases with cargo-dist
- Homebrew formula auto-publishing to `mrmans0n/homebrew-tap`

## [0.1.11] - 2026-02-07

### Added
- Setup cargo-dist for automated releases

## [0.1.10] - 2026-02-06

### Fixed
- Remove redundant `Draft:` prefix for GitLab MRs
- Fix rebase/continue UX issues
- Fix `gg land --wait --all` to poll merge train until merged

### Added
- Spinner UI with elapsed time for `gg land --wait`

## [0.1.9] - 2026-02-05

### Fixed
- Rebase remaining commits after lint amends a commit
- Rebase remaining branches after landing stacked PRs

### Added
- Integration tests for stacked PR rebase after squash merge

## [0.1.8] - 2026-02-04

### Added
- `--lint` flag to sync command
- `--until` flag to sync and land commands

### Fixed
- Run lint only once in sync command
- Restore branch after `lint --until` makes changes

### Improved
- Better error formatting for push failures
- Show "Up to date" when sync has no changes to push

## [0.1.7] - 2026-02-04

### Added
- `wp` alias for `clean` command

### Fixed
- Restore stack branch after lint squash
- Import PR mappings when checking out remote stacks

## [0.1.6] - 2026-02-03

### Fixed
- Replace recursion with loop in sync to prevent non-reentrant lock error
- Prevent double-lock in land command

## [0.1.5] - 2026-02-03

### Added
- Initial public release with core stacked diffs functionality

[Unreleased]: https://github.com/mrmans0n/git-gud/compare/v0.11.0...HEAD
[0.11.0]: https://github.com/mrmans0n/git-gud/compare/v0.10.13...v0.11.0
[0.10.13]: https://github.com/mrmans0n/git-gud/compare/v0.10.12...v0.10.13
[0.10.12]: https://github.com/mrmans0n/git-gud/compare/v0.10.11...v0.10.12
[0.10.11]: https://github.com/mrmans0n/git-gud/compare/v0.10.10...v0.10.11
[0.10.10]: https://github.com/mrmans0n/git-gud/compare/v0.10.9...v0.10.10
[0.10.9]: https://github.com/mrmans0n/git-gud/compare/v0.10.8...v0.10.9
[0.10.8]: https://github.com/mrmans0n/git-gud/compare/v0.10.7...v0.10.8
[0.10.7]: https://github.com/mrmans0n/git-gud/compare/v0.10.6...v0.10.7
[0.10.6]: https://github.com/mrmans0n/git-gud/compare/v0.10.5...v0.10.6
[0.10.5]: https://github.com/mrmans0n/git-gud/compare/v0.10.4...v0.10.5
[0.10.4]: https://github.com/mrmans0n/git-gud/compare/v0.10.3...v0.10.4
[0.10.3]: https://github.com/mrmans0n/git-gud/compare/v0.10.2...v0.10.3
[0.10.2]: https://github.com/mrmans0n/git-gud/compare/v0.10.1...v0.10.2
[0.10.1]: https://github.com/mrmans0n/git-gud/compare/v0.10.0...v0.10.1
[0.10.0]: https://github.com/mrmans0n/git-gud/compare/v0.9.12...v0.10.0
[0.9.12]: https://github.com/mrmans0n/git-gud/compare/v0.9.11...v0.9.12
[0.9.11]: https://github.com/mrmans0n/git-gud/compare/v0.9.10...v0.9.11
[0.9.10]: https://github.com/mrmans0n/git-gud/compare/v0.9.9...v0.9.10
[0.9.9]: https://github.com/mrmans0n/git-gud/compare/v0.9.8...v0.9.9
[0.9.8]: https://github.com/mrmans0n/git-gud/compare/v0.9.7...v0.9.8
[0.9.7]: https://github.com/mrmans0n/git-gud/compare/v0.9.6...v0.9.7
[0.9.6]: https://github.com/mrmans0n/git-gud/compare/v0.9.5...v0.9.6
[0.9.5]: https://github.com/mrmans0n/git-gud/compare/v0.9.4...v0.9.5
[0.9.4]: https://github.com/mrmans0n/git-gud/compare/v0.9.3...v0.9.4
[0.9.3]: https://github.com/mrmans0n/git-gud/compare/v0.9.2...v0.9.3
[0.9.2]: https://github.com/mrmans0n/git-gud/compare/v0.9.1...v0.9.2
[0.9.1]: https://github.com/mrmans0n/git-gud/compare/v0.9.0...v0.9.1
[0.9.0]: https://github.com/mrmans0n/git-gud/compare/v0.8.3...v0.9.0
[0.8.3]: https://github.com/mrmans0n/git-gud/compare/v0.8.2...v0.8.3
[0.8.2]: https://github.com/mrmans0n/git-gud/compare/v0.8.0...v0.8.2
[0.8.0]: https://github.com/mrmans0n/git-gud/compare/v0.7.4...v0.8.0
[0.7.4]: https://github.com/mrmans0n/git-gud/compare/v0.7.3...v0.7.4
[0.7.3]: https://github.com/mrmans0n/git-gud/compare/v0.7.2...v0.7.3
[0.7.2]: https://github.com/mrmans0n/git-gud/compare/v0.7.1...v0.7.2
[0.7.1]: https://github.com/mrmans0n/git-gud/compare/v0.7.0...v0.7.1
[0.7.0]: https://github.com/mrmans0n/git-gud/compare/v0.6.4...v0.7.0
[0.6.4]: https://github.com/mrmans0n/git-gud/compare/v0.6.3...v0.6.4
[0.6.3]: https://github.com/mrmans0n/git-gud/compare/v0.6.2...v0.6.3
[0.6.2]: https://github.com/mrmans0n/git-gud/compare/v0.6.1...v0.6.2
[0.6.1]: https://github.com/mrmans0n/git-gud/compare/v0.6.0...v0.6.1
[0.6.0]: https://github.com/mrmans0n/git-gud/compare/v0.5.6...v0.6.0
[0.5.6]: https://github.com/mrmans0n/git-gud/compare/v0.5.5...v0.5.6
[0.5.5]: https://github.com/mrmans0n/git-gud/compare/v0.5.4...v0.5.5
[0.5.4]: https://github.com/mrmans0n/git-gud/compare/v0.5.3...v0.5.4
[0.5.3]: https://github.com/mrmans0n/git-gud/compare/v0.5.2...v0.5.3
[0.5.2]: https://github.com/mrmans0n/git-gud/compare/v0.4.2...v0.5.2
[0.4.2]: https://github.com/mrmans0n/git-gud/compare/v0.4.1...v0.4.2
[0.4.1]: https://github.com/mrmans0n/git-gud/compare/v0.4.0...v0.4.1
[0.4.0]: https://github.com/mrmans0n/git-gud/compare/v0.3.3...v0.4.0
[0.3.3]: https://github.com/mrmans0n/git-gud/compare/v0.3.2...v0.3.3
[0.3.2]: https://github.com/mrmans0n/git-gud/compare/v0.3.1...v0.3.2
[0.3.1]: https://github.com/mrmans0n/git-gud/compare/v0.3.0...v0.3.1
[0.3.0]: https://github.com/mrmans0n/git-gud/compare/v0.2.1...v0.3.0
[0.2.1]: https://github.com/mrmans0n/git-gud/compare/v0.2.0...v0.2.1
[0.2.0]: https://github.com/mrmans0n/git-gud/compare/v0.1.16...v0.2.0
[0.1.16]: https://github.com/mrmans0n/git-gud/compare/v0.1.15...v0.1.16
[0.1.15]: https://github.com/mrmans0n/git-gud/compare/v0.1.14...v0.1.15
[0.1.14]: https://github.com/mrmans0n/git-gud/compare/v0.1.13...v0.1.14
[0.1.13]: https://github.com/mrmans0n/git-gud/compare/v0.1.12...v0.1.13
[0.1.12]: https://github.com/mrmans0n/git-gud/compare/v0.1.11...v0.1.12
[0.1.11]: https://github.com/mrmans0n/git-gud/compare/v0.1.10...v0.1.11
[0.1.10]: https://github.com/mrmans0n/git-gud/compare/v0.1.9...v0.1.10
[0.1.9]: https://github.com/mrmans0n/git-gud/compare/v0.1.8...v0.1.9
[0.1.8]: https://github.com/mrmans0n/git-gud/compare/v0.1.7...v0.1.8
[0.1.7]: https://github.com/mrmans0n/git-gud/compare/v0.1.6...v0.1.7
[0.1.6]: https://github.com/mrmans0n/git-gud/compare/v0.1.5...v0.1.6
[0.1.5]: https://github.com/mrmans0n/git-gud/releases/tag/v0.1.5
