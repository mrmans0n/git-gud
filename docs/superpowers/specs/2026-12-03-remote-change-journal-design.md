# One journal and one executor for remote changes

Phase B, part 2 of the hardening work. Part 1 (#598 cases 1–3, #612) is merged. Phase A design: `2026-12-03-stabilise-and-guardrails-design.md`.

## Intent

v0.10.11 shipped about 60 fixes, most of them one crash window at a time: a remote change that crashed, was killed, or lost its response left state that only a new patch could settle. The cause is structural. Each remote change in land, sync and clean has its own marker in `config.json`, its own way of writing it, and its own resolver in `recovery.rs`. A new remote change, or a new step in an old one, gets crash handling only if its author remembers to build it.

**Success, as the owner defined it:** no more one-at-a-time crash fixes. A crash, kill or lost response at any remote change leaves state the next ordinary gg command settles from forge state, with no hand edits, and CI proves it for every remote change, including ones added later.

## Goals

1. One record of in-flight remote changes (the *journal*) replaces the seven config marker fields.
2. One executor runs every remote change that can be left half-done: record what will change and what it expects to find, make the change, settle it from the forge.
3. One resolver settles any journal entry from forge state. Per-kind code is limited to "how do I read this change's effect on the forge".
4. A crash-test harness in CI that crashes gg at every remote change in the covered flows, runs the next command, and checks the result. A remote change that bypasses the executor fails CI.

## Non-goals

- Any user-visible change in ordinary (uninterrupted) use. This is a **strict refactor** there: the differential tests against v0.10.10 and v0.10.12 show no new differences, `gg reconcile` output (including marker `kind` names in JSON) is unchanged, and it can ship as a patch release. A unified recovery output may follow later as its own change.
- Local mutations: rebases, the interrupted-rebase marker, `gg undo`'s use of operation records. They stay as they are unless a remote flow needs them.
- Shrinking `land.rs` as a target. It will likely shrink; it is not traded against safety.

## Anti-goals

- A big-bang rewrite. Every PR keeps the differential and integration suites green and is reviewable on its own.
- Losing any Phase A safety: approval re-check before merge, merge bound to the validated head SHA, no deletion of a branch an open review targets, leased pushes, fail-closed on a genuinely ambiguous change.
- Two permanent systems. Each migration PR deletes the old marker field, its resolver and its call-site handling.

## Constraints

- **Upgrade:** markers written by v0.10.10–v0.10.13 still load and settle. Each migration PR translates its old field into journal entries on load, with a compat fixture.
- **Downgrade:** the first PR that writes journal entries bumps `CONFIG_SCHEMA_VERSION` to 3. Older binaries already refuse a newer schema with an error, so a downgrade fails loudly instead of silently losing an in-flight change. *(My call: accepted because the refusal already exists and names the version.)*
- **Repo rules:** tests for everything, fmt, clippy, docs only where behaviour changes (none expected), every marker field states what clears it, differences listed in `expected-differences.toml` (none expected), human approval per PR.

## Approaches considered

- **A. Migrate one kind at a time (chosen).** The first PR adds the crash harness and the executor; each later PR moves one kind of remote change onto them and deletes its old code. Old and new coexist for some weeks; every step is reviewable and the harness shows progress.
- **B. Rewrite land, sync and clean in one branch.** No coexistence, but one very large PR over the most-used code, which the differential tests were built to avoid betting on.
- **C. Standardise the protocol, keep the storage.** Smaller, but keeps seven stores and per-kind resolvers, which is where the one-at-a-time fixes came from.

The owner picked A on 2026-12-03, as a strict refactor.

## How it works today (summary)

- **Markers (config):** `review_creation_intents`, `direct_merge_attempt`, `gitlab_landing_attempt`, `gitlab_merge_train_queue_attempt`, `replacement_followups`, `land_maintenance` (retargets, pushes, local rebases), `pending_remote_branch_deletions`. `recovery.rs` (`list_markers`, `resolve`) dispatches each to its own resolver.
- **Operation records** (`.git/gg/operations/`): one record per invocation, split into segments; a *barrier* (`mark_touched_remote_before_attempt`) persists `touched_remote` before a call, a typed `RemoteEffect` is recorded after. Undo refuses on `touched_remote`. These stay; they are the history, not the journal.
- **Unmarked remote changes:** sync's pushes, PR title/body/base edits and nav comments write only a barrier. A rerun recomputes and re-applies them.
- **Shared code:** only remote deletions have a shared executor (`execute_remote_deletion_intent`). Land repeats the arm/combine pattern per mutation (`arm_maintenance_attempt`, `arm_gitlab_queue_attempt`, `LandingMutation::combine`).
- **Tests:** fakes can already apply-then-fail for some calls (`GG_LOST`, `fail_after_delete`), and a few debug-build hooks pause gg so a test can kill it. The differential fake can only fail *before* applying.

## Design

### 1. The journal

One config field, `pending_remote_changes: Vec<RemoteChange>`, replaces the seven marker fields as each kind migrates.

```
RemoteChange {
  id,                    // stable key, same identity the old marker used (e.g. "land:retarget:<pr>")
  kind,                  // closed enum; maps 1:1 to today's MarkerKind for reconcile output
  stack,                 // "" for repository-wide (deletions)
  review: Option<u64>,
  target,                // per-kind payload: what to change (PR number, branch, remote)
  expected,              // the precondition it was planned against (head SHA, OID, base)
  state: Planned | Attempted,
  source_operation_id,   // the operation-record segment that owns the attempt, or "" (land/drop authority)
  owed: bool,            // work still owed after NotApplied (today: follow-ups, deletions) vs attempt-only
}
```

- It stays in `config.json` because several changes must be written atomically with mapping changes (land intent with mapping removal, review creation with mapping install).
- *Planned* means queued but not sent (today's pending deletion, replacement follow-up). *Attempted* means the request may have reached the forge.
- What clears an entry: the executor on success or on a forge rejection; the resolver on `Completed`, or on `NotApplied` for attempt-only entries; `gg reconcile --discard-pending`. This is the rule for every kind, stated once.

### 2. The executor

```
trait RemoteChangeKind {
    fn precheck(&self, ctx) -> Precheck;          // Proceed | AlreadyDone | Defer(reason) | Block(reason)
    fn apply(&self, ctx) -> Result<Applied>;      // the one forge or git call
    fn observe(&self, ctx) -> Observation;        // Applied(effect) | Absent | Unknown(reason)
    fn effect(&self) -> RemoteEffect;             // what the operation record gets
}
```

`execute(change)`:
1. `precheck`. Today's guards move here unchanged (approval re-check, head-SHA binding, open-review deferral, leases).
2. Write `state = Attempted` and the operation-record barrier in **one** save.
3. `apply`.
4. Ok: record the effect, remove the entry (or advance it for multi-step kinds), save.
5. `ProviderRejected`: remove the entry (attempt-only) or return it to Planned (owed), finalize the segment as not applied, return the ordinary error.
6. Anything else: `observe` once. Applied or Absent settles as in 4 or 5; Unknown keeps the entry and returns `RemoteMutationUncertain` naming `gg reconcile`.

Callers keep their own segment policy through the existing checkpoint-callback shape that `execute_remote_deletion_intent` already uses.

**Write order** *(my call)*. The two writes live in different files, so "one save" in step 2 means a fixed order:
1. First the operation-record barrier.
2. Then the journal entry in `config.json`.

A crash between them leaves a barrier with no entry. That is today's outcome for an unmarked change: undo refuses, and nothing is retried that was never sent. The reverse order is never written. The harness treats "between barrier and entry" as its own crash point.

**No extra forge reads on uninterrupted runs** *(my call)*. Sharing one fresh read between re-check and mutation stays out of scope. Rules:
- `precheck` reuses the reads each call site makes today.
- `observe` runs only after an error that isn't a rejection, or during recovery.
- Provider-call counts in the differential flows must not rise.

### 3. The resolver

`recovery::resolve` becomes: for each journal entry *in the caller's scope*, `observe`, then settle exactly as in executor steps 4 to 6.
- Per-kind resolvers are deleted as their kind migrates.
- **Scope is unchanged** *(my call, from the strict refactor)*:
  - land settles its kinds;
  - sync settles review creation, follow-ups and non-land deletions;
  - clean settles deletions;
  - reconcile settles everything.
- `list_markers` reads the journal. Reconcile output keeps today's `kind` names, keys and wording.

**Entry granularity** *(my call)*:
- **Multi-step kinds** get one entry per step, keyed exactly as reconcile prints them today. For example, each retarget and push inside today's `land_maintenance` becomes its own entry, and reconcile groups them under the `land_maintenance` kind as now.
- **Extra states** that today's markers carry go into the per-kind payload, not the shared state: the GitLab pipeline hand-off's `Completed`, and the deletions' `Pending`/`Deleting`, which map onto Planned and Attempted.
- **`local_rebases`** are local, so they stay out of the journal. After PR 2 they remain in a slimmed `land_maintenance` field holding only local rebases, still reported as today.

### 4. Convergent changes

Changes a rerun safely recomputes (sync's leased pushes, PR title/body/base edits, nav comments) do not get journal entries. They are tagged `Convergent` and still go through the executor, which writes only the barrier. The crash harness checks that a crash at each one converges on the next run. If it does not, that change becomes journaled.

### 5. The crash harness

- **One hook, in debug builds only:** `GG_TEST_CRASH_AT=<n>:<phase>` aborts the process at the n-th remote change, where phase is `before_apply`, `after_apply` (applied, response lost) or `after_settle`. `GG_TEST_TRACE_CHANGES=<file>` lists every change point a run reaches. During migration the hook sits at the provider and git-push layer, so it covers unmigrated code too. Once everything goes through the executor, it moves there.
- **The next command N** *(my call)*. Each flow's N is declared in a table:
  - By default, N is the same command rerun.
  - A crashed `gg land` whose remaining work belongs to clean (queued deletions) uses `gg clean`.
  - N may run at most twice, and the second run only when the first exits non-zero with a retry note.
  - `gg reconcile` is never needed.
- **Oracle:** for a flow F followed by its next command N, run F clean and record the final forge state, remote refs and config. Then for each traced point p and each phase, run F crashing at p, run N (and once more under the rule above), and require:
  - the same forge state and remote refs as the clean run;
  - no leftover journal entries or pending records;
  - no hand edits and no `--discard-pending`.
  A point where the oracle cannot hold, such as a merge that really happened, has an explicit expected outcome in a table with a reason.
- **Where it runs:** a new CI job over the differential flows for land, sync and clean (GitHub and GitLab fakes). The differential fake gains an apply-then-fail mode.
- **Bypass check:** a test fails if any provider mutation method or remote push is called outside the executor. In practice this is a whitelist test over the call graph, or a debug-build counter checked against the trace.
- **Baseline:** PR 1 runs it against today's code and records which points fail. That list orders the migration.

### 6. Crash points are fixed as each kind migrates

The owner chose this on 2026-12-03.
- A migration PR also makes every harness point for its kind pass. It fixes the whole kind through the shared executor, not one crash point at a time.
- Ordinary use stays a strict refactor: the differential flows never crash, so they show no new differences.
- Only the outcome after a crash changes, and each PR states the change in the CHANGELOG as a `fix:`.
- From the PR that migrates a kind onwards, CI requires all of that kind's points to pass. The expected-outcome table is only for points where the oracle cannot hold at all (for example, a merge that really happened). It is never a holding pen for points not fixed yet.
- If a point turns out to need a user-visible change in ordinary use, that point leaves the series and gets its own design.

### 7. Live validation on the playground

The owner asked for this on 2026-12-03. The fakes model the forge, so each PR is also checked against real GitHub using `mrmans0n/git-gud-playground`.
- **What runs** *(my call)*: a script in the repo drives scenarios with the PR's debug build of gg against a fresh clone of the playground. The script lives at `scripts/playground/` and is not run in CI.
  - The happy path of each migrated kind.
  - The same kind with `GG_TEST_CRASH_AT` at each phase, followed by the declared next command.
  - Each run checks the real end state through `gh`: the PRs, their bases, merged or closed state, and the remote branches.
  - This is where `observe()` is checked against real `gh` output rather than the fake's.
- **Isolation** *(my call)*: stacks are named `phaseb-<kind>-<timestamp>`, so they never collide with the nightly `hermes-*` runs. Each run closes its PRs and deletes its branches when it ends, and again on the next run if a previous run died.
- **When:** before each PR asks for review. The results (scenario, pass or fail, PR links) go in the PR body.
- **Merges:** scenarios that land do really merge into the playground's `main`. That is expected for a playground.
- **GitLab:** no playground is known. GitLab paths are validated with the fakes only unless one is provided.

### 8. Migration order

PR 1 contains the harness, the hook, the trace, the executor and journal types, the schema bump plumbing (not yet writing), and the baseline report. Then one PR per kind, tentatively ordered by the baseline:

1. Remote branch deletions (already shaped like the executor).
2. Land maintenance: retargets, pushes, local rebases.
3. Review creation and replacement follow-ups.
4. Direct merge.
5. GitLab queue, auto-merge, squash and pipeline.
6. Convergent sync changes (barrier only).

Each PR translates its old field on load, deletes its resolver and its arm/combine code, adds its points to the harness's required list, and keeps both differential suites green.

## Left to the builder

- Exact Rust shapes (trait vs enum dispatch, where `RemoteChange` payloads live), as long as reconcile output is unchanged.
- How the harness enumerates flows; reuse the differential `World`.
- Whether the bypass check is a call-graph test or a runtime counter.
- The exact `id` format per kind, provided it equals the old marker key where reconcile prints one.
