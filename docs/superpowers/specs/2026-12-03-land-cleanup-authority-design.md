# Land cleanup authority (#598 cases 1–3) — design

Phase B, part 1. Part 2 (one journal, one mutation executor) is a separate design that starts after this ships.

## Intent

When `gg land` merges an entry, it removes the `stack → review` mapping before anything durable says that the entry's remote branch should be deleted. If cleanup does not happen in the same run, nothing can find the branch again:

1. **No local entry ref.** `gg land --all --clean` reports `cleaned: true` and drops the stack config, but the remote entry branch stays at the merged head.
2. **Land stops after mapping removal.** A later `gg clean --all` says merge verification is unavailable and keeps the branch.
3. **Deletion deferred by an open review.** Cleanup correctly keeps the branch while an open PR/MR targets it, but records nothing, so no later `gg clean` retries it.

The user has to find and delete these branches by hand. The goal is that a merged entry's remote branch is always either deleted or durably queued for deletion, and the queue always drains when it is safe to.

## Goals

1. No merged mapping is removed by `gg land` without a durable deletion intent for its remote entry branch in the **same** config replacement. When `gg clean` verifies a stack merged but has to defer or skip a remote deletion, it queues the same intent before dropping the stack config. (*My call:* other mapping removals, such as `gg unstack`, are out of scope.)
2. `gg clean` (and `gg land --clean`) deletes from that intent alone. It does not depend on the mapping, the local entry ref, or a fresh merge verification.
3. A deletion that is deferred, blocked, or interrupted stays queued and is retried by the next `gg clean`.
4. Cases 1–3 each have a public-CLI regression test that fails on v0.10.12.

## Non-goals

- Finding remote branches that older versions already orphaned (no intent exists for them). *My call:* the user cleans those up by hand once; the docs give the one-line command. Adding a forge-verified sweep later is possible but is not part of this change.
- Restructuring land, sync or clean, or the operation journal (part 2).
- Changing when land itself deletes branches (still only under `--clean` / auto-clean).

## Anti-goals (must stay true)

- Never delete a remote branch at an OID other than the one recorded (exact-OID lease, as today).
- Never delete a remote branch that an open review targets (`remote_deletion_deferral`, as today, fail-closed when the provider is unavailable).
- No new kind of persisted marker. The change reuses `PendingRemoteBranchDeletion` and the existing `RemoteDeletion` resolver in `recovery.rs`.
- Drop, Sync, Undo and Clean preservation tests stay unchanged.
- `land.rs` does not grow by more than the intent-writing code itself.

## Approaches considered

- **A. Reuse the existing pending-deletion intent (chosen).** `gg drop` already writes `PendingRemoteBranchDeletion { remote, branch, expected_oid, source_operation_id, state }`, and clean, sync and `gg reconcile` already execute, retry and recover it. Land writes one too, tagged as land-sourced. No new state kind, so part 2 has nothing extra to absorb.
- **B. A separate land-cleanup marker.** Clearer in isolation, but an eighth marker kind with its own resolver — the opposite of part 2's direction.
- **C. Stateless sweep.** `gg clean` lists `user/stack--c-*` remote branches and deletes those whose review is merged at exactly that head. Also catches old leftovers, but needs the forge on every clean and contradicts goal 2.

The user picked A.

## Design

### The intent

`PendingRemoteBranchDeletion` gains an optional, provider-neutral land tag carrying at least the landed review number (for example `landed_review: Option<u64>`). An intent with the tag is a **land intent**; one without is a **drop intent** (today's behaviour).

- `expected_oid` is the head SHA land validated and merged (the head land bound the merge request to). For entries merged outside gg (the provider-observed merged-prefix path), it is the review's head SHA as the forge reports it for the merged review. *My call:* never the live remote OID or the local entry ref, since those may hold commits that were never merged. If the forge gives no head SHA, no intent is written and today's warning stays.
- `source_operation_id` is the land operation record's id.
- `state` starts as `Pending`.
- There is an existing `gitlab_land_authorization` field that config tests show does not survive a save/load round trip; nothing in the product writes it. The builder may replace it with the provider-neutral tag or leave it alone, but the new tag **must persist** across save/load.

### Writing it

In land, the config update that removes the merged mapping (`remove_merged_mapping` and its callers) also queues the land intent for that entry's remote branch, in one `Config` replacement. This happens on every successful merge, with or without `--clean`, whenever the entry branch is a gg entry branch (`parse_entry_branch`) for this stack.

Covers the provider-observed merged-prefix path too (entries merged outside gg that land completes): they remove a mapping, so they write an intent.

If the forge already deleted the branch (GitHub "automatically delete head branches"), the intent retires itself the first time it runs (live branch absent ⇒ drop intent, existing behaviour).

### Consuming it

- **`gg clean`** (with or without `--all`) and **`gg land --clean`** run **every** queued land intent for this user's entry branches, whether or not its stack is in scope or still has a config. *My call:* a land intent is already authorised by a verified merge, so it needs no stack in scope, and this way the stack config can be dropped as usual without orphaning the intent (cases 1 and 2). They use the existing path: `Deleting` checkpoint, live-OID check, `remote_deletion_deferral`, leased delete, intent removed.
- A moved branch (live OID ≠ expected) keeps the intent and is reported with an actionable message naming the branch, both OIDs, and how to keep or discard it (`gg reconcile --discard-pending`).
- *My call:* one land intent that cannot run (moved branch, uncertain earlier attempt) is reported for that branch and the others still run; the command exits non-zero if any intent is blocked. Drop intents keep today's stop-the-run behaviour. This needs a small wrapper around the shared executor, not a restructure.
- Stack cleanup (local branches, worktree, stack config) proceeds as today; queued land intents are top-level and survive it.
- A deferred deletion (open review targets it, or provider unavailable) keeps the intent `Pending` and reports it as deferred, not cleaned. This fixes case 3. Case 3 arises when a review gg does not manage (or one whose retarget failed) still targets the landed branch. The deferral message names that review and says to retarget or close it, or to run `gg reconcile --discard-pending` to keep the branch; it no longer suggests `gg sync`, which leaves land intents alone. A deferral can last indefinitely; it is reported on every `gg clean` until resolved. *My call.*
- Land `--clean` must not report `cleaned: true` for a stack while one of its land intents is still queued.
- The interactive `gg clean` prompt lists queued land deletions for the stack it asks about.

### Interactions

- `queue_remote_branch_deletions` (drop) must not replace a land intent for the same branch.
- Sync leaves land intents alone: it neither executes them nor drops them because the branch is "back in the current stack". (A landed entry can still be in the local stack before the rebase.) The same "branch is in the current stack" discard must skip land intents when clean runs the shared executor too, and `has_pending_remote_entry_deletion` (which opens sync's prune segments) must ignore them.
- Sync checks that look at pending deletions (for example `has_pending_remote_entry_deletion`) ignore land intents.
- Recovery: the existing `RemoteDeletion` resolver handles land intents unchanged (absent ⇒ retire; `Deleting` at expected OID ⇒ back to `Pending`; other OID ⇒ Undetermined). `gg reconcile --discard-pending` can drop them, saying the remote branch will be left.
- Plain `gg undo` already skips land records; nothing changes there.

### On-disk compatibility

The new field is additive and optional. *My call:* no `CONFIG_SCHEMA_VERSION` bump. An older binary that rewrites the config drops the tag and so treats the intent as a drop intent: its sync may then delete the branch at the recorded OID, which is still safe (the review was merged at that head). Bumping the schema would instead stop older binaries from saving the config at all, which is worse. Record this in the compat fixtures.

### What clears it (Change Discipline)

A land intent is cleared by: a successful delete; finding the branch already gone; `gg reconcile --discard-pending`. It is resolved by the existing `RemoteDeletion` resolver in `recovery.rs`.

## Tests

- Public-CLI regressions for cases 1, 2 and 3, each RED on v0.10.12, GREEN after.
- Crash-window matrix: at every failure point between merge and cleanup, either the mapping still exists or a land intent does — never neither.
- No deletion at a non-recorded OID; a moved branch blocks.
- Drop intent vs land intent for the same branch: land intent survives.
- Sync never executes or drops a land intent.
- Compat fixture: config with a land intent loads in v0.10.12 shape; v0.10.12-written config loads here.
- `expected-differences.toml`: v0.10.10 left branches behind in cases 1–2; deleting them is an `intended` difference with this design as the reason.

## Docs

`docs/src/commands/{land,clean,reconcile}.md` (queued deletions, deferred state, the manual cleanup command for pre-existing leftovers); `skills/gg/references/landing-and-cleanup.md` only if an agent decision changes (it does: "cleaned" vs "deletion queued"). CHANGELOG under Unreleased.

## Left to the builder

- Exact field name and shape of the land tag.
- JSON shape for queued/deferred deletions in `gg clean --json` and `gg land --json`, kept additive.
- Release: this changes behaviour (branches that used to be left are now deleted) and adds a persisted field; title and version per CLAUDE.md Change Discipline.
