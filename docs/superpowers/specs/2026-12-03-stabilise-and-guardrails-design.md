# Stabilise v0.10.11 and add release guardrails (Phase A)

Date: 2026-12-03. Status: draft for approval.
Evidence: `.alas/artifacts/hardening-audit.md` and the probe scripts in `.alas/artifacts/probes/`.

## Intent

Between v0.10.10 and v0.10.11, 62 fix commits hardened `gg land`, `gg sync` and `gg clean` against kills and lost provider responses. Each added a persisted marker plus a refusal. The markers are also left behind by ordinary forge rejections and invalidated by ordinary user actions, and usually no `gg` command clears them. Users end up hand-editing `.git/gg/config.json`.

Phase A makes v0.10.12 at least as usable as v0.10.10 in ordinary use while keeping the safety gains, and adds the CI checks that would have caught these regressions. Phase B (one journal, one mutation executor) is a separate design that depends on the CI checks built here.

## Goals

1. No ordinary-use flow ends in a state that only hand-editing files can clear.
2. Every flow in the regression list below behaves as v0.10.10 did, or better, proven by a test that fails on v0.10.11.
3. CI fails when a candidate's observable behaviour differs from the previous release in a way nobody declared.
4. Undo history and command latency return to v0.10.10 levels for uninterrupted commands. Concretely: one undo row per command, `gg co` and other local commands not slowed by record count, and a no-op re-sync not slower than v0.10.10. Provider-call counts are recorded by the differential job but are not a failing target in Phase A, because the kept re-reads and approval re-checks cost calls by design. Sharing one fresh read between re-check and mutation is Phase B.

## Non-goals

- Restructuring land, sync or clean (Phase B).
- The cleanup-authority redesign in issue #598 cases 1–3.
- New crash-window hardening. No new persisted marker is added in Phase A.
- GitLab-specific audit beyond the regressions listed.

## Anti-goals

- Reintroducing the unsafe behaviour the week fixed. These stay: approval re-check before every merge request, merges bound to the validated head SHA, not deleting a remote branch that an open review targets, not discarding uncommitted changes, fail-closed on a *genuinely* ambiguous remote mutation.
- More single-seam point fixes. Each work item below removes a class, with one shared helper, not one patch per call site.
- Growing `land.rs`. Phase A should be net-negative in non-test lines for `land.rs` and `sync.rs`.

## Constraints

- Patch release (v0.10.12). On-disk state written by v0.10.11 must load; markers written by v0.10.11 must be resolvable by the new resolver.
- Repo rules in `CLAUDE.md`: tests for everything, fmt, clippy, docs and skill updated with behaviour.
- Each work item ships as one PR with a human approval before merge; no agent self-merge.

## Approaches considered

- **A. Stabilise, then guardrails (chosen).** Remove refusals that have no exit, resolve markers from forge state, add a differential CI job. About 7 PRs.
- **B. Consolidate the machinery.** One journal and executor. Would have covered 35 of the 62 fixes, but rewrites the core and is unsafe without A's CI job. Chosen as the next phase.
- **C. Roll back to v0.10.10 and re-apply selectively.** Rejected: discards the safety gains above and the changes are entangled.

The owner picked A then B on 2026-12-03.

## Design

### W1. Provider errors: "rejected" versus "outcome unknown"

Today any non-zero `gh`/`glab` exit on a mutation is treated as a lost response (`GgError::RemoteMutationUncertain`, about 30 sites in `land.rs`, plus `sync.rs` and `clean.rs`).

- Add one classifier in `provider.rs` used by every mutating call: **Rejected** (the forge answered with a refusal: HTTP 4xx, GraphQL/validation errors, "not mergeable", "required status check") or **Unknown** (process killed or timed out, transport/DNS/TLS errors, HTTP 5xx, empty or unparseable output). Anything unrecognised is Unknown.
- **Rejected:** the mutation did not happen. Clear the attempt marker in the same step, finalise the operation record as failed, and report an ordinary error. The next run starts clean.
- **Unknown:** before giving up, re-read the forge once (W2's resolver). If it settles the question, proceed or clear. Only if the re-read also fails does the marker stay.

Removes regressions 1, 6, 7 from the audit.

### W2. One resolver for leftover markers, driven by forge state

Markers in scope: `review_creation_intents`, `direct_merge_attempt`, the GitLab queue-attempt markers, `replacement_followups`, `land_maintenance`, pending remote-branch deletions, and the interrupted-rebase marker file.

- One function per marker kind with the same contract: read the forge and the local repo, then return **Completed** (effect is visible: finish bookkeeping), **NotApplied** (effect is absent: drop the marker), or **Undetermined** (forge unreachable or genuinely contradictory: keep it).
- Identity is the review number and the forge-side head SHA recorded in the marker. Markers may gain optional fields (that is not a new marker); a v0.10.11 marker without them falls back to what it has.
- A review-creation intent has no number yet. Its resolver looks for an open review whose source and target branches match the intent and whose author is the authenticated user. Exactly one match is Completed (adopt it); none is NotApplied; more than one is Undetermined. Intents written from v0.10.12 on also record the pushed head SHA, and a match must have that head. Local branch tips, stack membership and unrelated refs are not part of the match. A local entry branch that differs from the forge head is reported, not fatal. This also covers issue #606 and regression 9.
- `gg land` and `gg sync` call the resolver at startup, replacing the three diverged recovery routines in `land.rs` (direct merge, merge train, auto-merge) and the startup checks in `sync.rs`.
- **Explicit exit:** `gg reconcile` gains marker handling. `gg reconcile --dry-run` lists each leftover marker and what the resolver concludes. `gg reconcile` applies Completed/NotApplied. `gg reconcile --discard-pending` drops Undetermined markers after printing exactly what is being abandoned; with `--json` it requires `--yes`.
- Every error that today says "inspect the config and remove manually" instead names `gg reconcile`.
- Interrupted-rebase marker: if git reports no rebase in progress, the marker is stale. `gg ls`, `gg abort` and `gg continue` clear it (restoring v0.10.10 behaviour) and say so on stderr.

Removes regressions 6–10.

### W3. Sync heals unexpected topology

`expected_current_target_branches` and `migrated_review_topology_matches` refuse any review whose base is not one gg itself produced.

- Keep the pre-mutation re-read of each review. Keep refusing when the review's **source branch** is not the entry branch gg owns, because that is someone else's review.
- Commits added on the forge side ("Update branch", accepted suggestions) are not a new check. They stay governed by the existing `--force-with-lease` push, which v0.10.10 already used, with `gg sync --force` as the documented override. W3 adds no head comparison of its own.
- When only the **target** is unexpected (predecessor removed by plain `git rebase`, review retargeted by hand, lower stack changed after `gg unstack`), retarget to the computed base as v0.10.10 did, and report it as `retargeted` in the output.
- Send `pr edit --base` and body/title edits only when the fresh read shows a difference. This is the substance of outside PR #590; review that PR and land it or supersede it with credit, whichever is cleaner after W3.
- Land: retarget draft downstream reviews as v0.10.10 did; fall back to the remote-tracking ref when a local entry branch is missing; handle the provider-merged prefix under `--clean` (#598 case 4) through the same completion path as `--no-clean`.

Removes regressions 2–5, the draft and fresh-clone regressions, and #598 case 4.

### W4. One operation record per invocation

- A command invocation writes one user-visible operation record. Per-mutation segments become checkpoints inside it. `gg undo --list` shows one row per command and `OPERATION_LOG_CAP` counts invocations.
- Plain `gg undo` treats an invocation as one unit: if any part touched the remote, none of it is locally undoable (v0.10.10 semantics). This removes the partial undo of `clean`.
- Records v0.10.11 already wrote stay readable as they are.
- Deletion-evidence records lose their unconditional prune exemption: they are kept only while a pending deletion marker cites them.
- Bump the record `SCHEMA_VERSION` for the variants added in v0.10.11, and give `config.json` its own `schema_version`. Bump either only when a change would be lost or misread by an older binary, not on every release. A binary that finds a newer schema version on a file refuses to write that file (config or a record) and says to upgrade; commands that only read (`ls`, `log`, `undo --list`) still run. Mixed patch versions with the same schema keep working. (This protects v0.10.12 onward; nothing can be done for v0.10.10.)

### W5. One error shape for JSON

- Keep v0.10.11's stop-on-first-failure and non-zero exit for sync and land; it is safer and already shipped.
- But always emit the command's own object: `{"version":1,"sync":{…,"entries":[…],"error":…}}` / `{"land":{…}}` including entries completed before the failure, and in JSONL always a final `summary` event.
- `pr_updated`: emit the granular events only for edits actually sent, and always emit the aggregate, as `docs/src/commands/sync.md` states.
- Update `skills/gg/references/syncing-and-reviews.md` and `docs/src/commands/{sync,land,ls}.md` to match.

### W6. Guardrails in CI

- **Differential job.** Port the audit probes into `crates/gg-cli/tests/differential/`: scripted flows run against two binaries (a baseline release built from source, and the candidate) with one shared stateful fake `gh`/`glab`. Each flow asserts exit code, normalised JSON, forge end state and remote refs. Differences must be listed in a checked-in `expected-differences` file with a reason, so a behaviour change is a reviewed line in the diff.
  - Initial flow set: every regression row in the audit, plus the happy paths the audit confirmed.
  - **Baseline during Phase A is v0.10.10**, because the goal is "behaves as v0.10.10 did". `expected-differences` has two kinds of entry: `intended` (a kept v0.10.11 change, such as stop-on-first-failure, exit 1, the JSON shape and the approval re-checks, each with its reason) and `known-regression` (a flow that should match v0.10.10 but does not yet). The job fails on any unlisted difference and on any `known-regression` that has started matching, so the entry must be removed in the PR that fixes it. Phase A is done when no `known-regression` entries remain.
  - After v0.10.12 ships, the baseline moves to the latest release tag and `expected-differences` is reset to empty.
- **State compatibility test.** Fixtures of `.git/gg/` written by v0.10.10 and v0.10.11 load and complete a sync, land and clean on the candidate.
- **macOS job** for `cargo test`, since release ships darwin targets.
- **Release-profile smoke test** of the differential flows, because 19 `GG_TEST_*` hooks are compiled only into debug builds.
- Run `skill_contract.rs` on docs-only and skill-only PRs (today `paths-ignore: "**.md"` skips it).
- Consolidate the copy-pasted fake `gh` preambles in integration tests into the shared fake as flows are ported. No blanket rewrite of existing tests.

### W7. Process rules (written into `CLAUDE.md`)

- A bug fix needs an ordinary-use reproduction. Crash-window findings are labelled and batched into a design, not fixed one seam at a time.
- A PR that inverts or deletes an existing test expectation is not a patch-release `fix:`; it needs `!` or a minor bump, and the doc change in the same PR.
- A PR that adds a persisted marker or record field must state what clears it and add it to the W2 resolver.
- No merge without a human approval.

## Order

W6's differential job and fixtures first, with the regression flows recorded as currently failing. Then W1 → W2 → W3 → W4 → W5, each turning its flows green. W7 with the first PR.

## Decided by the owner

- Approach A, then B.

## Calls made in this design (not yet confirmed by the owner)

- Differential baseline is v0.10.10 during Phase A, then the latest tag.
- Provider-call counts are measured, not enforced, in Phase A.
- Sync adds no forge-head check; the existing lease and `--force` cover "Update branch".
- A lost review creation is resolved by matching source, target and author on the forge.
- Separate schema versions for config and records, bumped only for incompatible changes; read-only commands ignore them.

- Extend `gg reconcile` as the way out, not a new `gg doctor` or `gg land --abort`: the command already exists for "state was changed outside gg".
- Keep stop-on-first-failure and exit 1 for sync; fix only the output shape.
- Restore healing of unexpected review targets, but keep refusing unexpected sources.
- Include #606 and #598 case 4; leave #598 cases 1–3 for Phase B.
- Ship as v0.10.12.
- Previous-release binary for the differential job is built from the tag in CI (cached), not downloaded.

## Left to the builder

- The exact text patterns the classifier recognises for each forge, provided unrecognised means Unknown.
- Module layout for the resolver and where the shared fake lives.
- Normalisation rules for JSON comparison in the differential job.
- How segments are represented as checkpoints inside one record.
