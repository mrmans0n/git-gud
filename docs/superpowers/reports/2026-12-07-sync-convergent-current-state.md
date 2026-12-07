# Sync's convergent remote changes: current state, 2026-12-07

Map for PR 7 of the remote-change journal (spec `docs/superpowers/specs/2026-12-03-remote-change-journal-design.md` §4, §8 item 6). Read at `c03e8ec`. Line numbers are as of that commit.

## §1 Shared shape

- **Barrier:** `segment.ensure_started(..)?; segment.mark_remote_before_attempt()?`.
  - `SyncSegment::mark_remote_before_attempt` is at `sync.rs:87`. It calls `OperationGuard::mark_touched_remote_before_attempt` (`operations.rs:1506`), which is idempotent.
  - The segment is closed after the call by `segment.finish_result(..)` (`sync.rs:116`).
- **Effects:** only the leased push records a `RemoteEffect` (`Pushed`). Title, body, base, comment and stack-link changes keep only `touched_remote`.
  - `PrBaseUpdated` (`operations.rs:153`) exists, but sync never records it.
- **Change points:** `change_point::run` wraps the gh/glab/git functions, not the sync call sites. Every point below is therefore already traced and counted by the crash harness's bypass check (`oracle.rs:317`, `compare_classes` `:302`).
- **Not in sync's scope:**
  - `gh::convert_pr_to_draft` (`pr_draft`), `mark_ready_for_review` (`pr_ready`) and `approve_pr` (`pr_approve`) have no non-test callers.
  - GitLab draft state is a title prefix inside the title edit (`ensure_draft_prefix_for_gitlab`, `sync.rs:3736`).

## §2 Call sites (none goes through `executor::execute`)

| id | change | call site | provider fn → gh / glab (change point) | barrier | guards before it | effect |
|---|---|---|---|---|---|---|
| A | leased push | `sync.rs:2184` `git::push_branch_with_confirmation(.., before_attempt)` | `git.rs:1126` → `run_push_command` `git.rs:1068` (`git_push` `git.rs:1080`) | inside `before_attempt`, `sync.rs:2195-2210` | `needs_push && !review_is_terminal` (`2150-2154`); `authorize_review_mutation` inside `before_attempt` when `classified_pr_info` is set (`2197-2207`) | `Pushed{origin, branch, force}` via `record_remote_effect_durable`, `2244-2250` |
| B | title | `sync.rs:2620` `provider.update_pr_title` | `provider.rs:421` → `gh.rs:522` / `glab.rs:570` (`pr_title`) | `2618-2619` | flag and title differ (`2586-2599`); `authorize_review_mutation` (`2600-2610`); re-check title differs (`2617`) | none |
| C | body | `sync.rs:2699-2700` `provider.update_pr_description` | `provider.rs:331` → `gh.rs:504` / `glab.rs:546` (`pr_body`) | `2697-2698` | `update_descriptions`; body read (`2644`); `replace_managed` (`2646`), skipped with a warning when there are no markers (`2649-2665`); body differs (`2669`); `authorize_review_mutation` (`2671-2682`) | none |
| D | base (entry loop) | `sync.rs:2767` `provider.update_pr_base` | `provider.rs:307` → `gh.rs:431` / `glab.rs:498` (`pr_base`) | `2765-2766` | `authorize_review_mutation(.., current_base)` (`2753-2757`); `current_base != target_branch` (`2758`) | none |
| E | base after land | `sync/after_land.rs:183` `provider.update_pr_base(number, &stack.base)` | as D | `before_retarget` callback, `sync.rs:1897-1903`, called at `after_land.rs:182` | `after_land.rs:116-181`: open, source matches the remote oid, base equals `previous_target`. Afterwards it re-reads and polls mergeability for up to 10 s | none |
| F1 | nav comment update | `sync.rs:3336` `provider.update_pr_comment` | `provider.rs:405` → `gh.rs:1095` / `glab.rs:1603` (`comment_update`) | `3334` | `authorize_review_mutation`; `c.body == body` → "unchanged" (`3326`) | none |
| F2 | nav comment create | `sync.rs:3373` `provider.create_pr_comment` | `provider.rs:381` → `gh.rs:1048` / `glab.rs:1552` (`comment_create`) | `3372` | `authorize_review_mutation` | none |
| F3 | nav comment delete | `sync.rs:3432` `provider.delete_pr_comment` | `provider.rs:413` → `gh.rs:1121` / `glab.rs:1634` (`comment_delete`) | `3431` | `authorize_review_mutation` | none |
| G | GitHub stack link | `github_stacks.rs:353` and `:402` `run_link` (`github_stacks.rs:597`), driven from `sync.rs:3094` `reconcile_with_gh_before_mutation` | `stack_link` (`github_stacks.rs:610`) | `before_mutation` closure, `sync.rs:3095-3109`: authorize every active review, then the barrier | the closure gates every link; the segment is finished only if `outcome.mutation_attempted` (`3114-3126`); an uncertain outcome → `RemoteMutationUncertain` | none |

Segment close for each: B `2621`, C `2701`, D `2768-2769`, E `1907-1908` / `1930`, F `3337-3338`, `3374-3375`, `3433-3434`.

**Push detail (A):**
- `before_attempt` runs before the first push (`git.rs:1160`). It runs again before the stale-lease hard-force retry (`git.rs:1197`), after the interactive confirm (`git.rs:1176-1200`).
- If the barrier fails, `before_push_attempt_failed` is set (`sync.rs:2210`), and the segment finishes with the error (`2216-2218`).
- A rejected push returns `Ok(PushCommandOutput{success:false})`.

## §3 Already on the executor

These sync sites already go through the executor: `sync.rs:343`, `:447`, `:526` and `:1202` (review creation, replaced-review follow-ups and remote deletions). All of land's remote changes go through it, including `land_maintenance.rs:429` (`pr_base`) and `:505` (`git_push`). So do clean's deletions. Reconcile, nav, restack, run, inbox, undo and gg-mcp make no remote changes.

## §4 Crash harness today

- **Points are discovered from the trace, not listed.**
  - `run_crash_flow` (`oracle.rs:~562`) traces an uninterrupted run, then crashes each point in every phase in `Phase::ALL` (`oracle.rs:73`).
  - `known-failures.toml` is the ratchet. It is empty.
  - The trace line is `<n>\t<kind>\t<target>` (`change_point.rs`).
- **Bypass check:** counts mutating calls in the fake logs per class (`forge`, `git_push`, `git_delete`; `harness.rs:498`). It requires the same counts as the traced points. It cannot tell a point inside the executor from one outside it.
- **Reach assertions:** they exist for creation and follow-up, direct merge, and GitLab landing (`flows.rs:429`, `:452`, `:482`), but none exists for the convergent kinds.
- **Coverage gaps (baseline report, "Kinds with no point in any flow"):**
  - `pr_title`: no flow enables `sync_update_title`.
  - `comment_update` and `comment_delete`: no flow enables `stack_nav_comments`. `comment_create` is reached only by the replaced-review follow-up.
  - `stack_link`: the fake `gh` has no `stack` subcommand.
  - D and E (`pr_base` in sync): no sync flow changes a base.
- **What does converge:** `git_push` and `pr_body` in sync converged at all 27 crashes at the baseline.
- **Fakes:** both fakes already serve comment list, create, update and delete (`fake/gh:405-423`, `fake/glab:353-368`).
- **Trace parsers:**
  - `oracle.rs` (trace reading, `traced_classes` `:288`);
  - `crates/gg-cli/tests/integration_tests/change_points.rs` (`sync_new_stack_traces_create_and_push_points`, ~`:33`).
