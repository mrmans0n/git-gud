# Playground validation

`run.sh` drives gg (debug build) against a fresh clone of
`mrmans0n/git-gud-playground` and checks the real PRs through `gh`. It is not
run in CI; run it before a PR asks for review and paste the printed table into
the PR body.

    scripts/playground/run.sh [--dry-run-cleanup] <scenario>...

Scenarios: `sync-basic`, `sync-crash` (`GG_TEST_CRASH_AT=2:after_apply`, then a
plain `gg sync`).

Crash scenarios for sync's convergent changes (each runs `gg sync` crashing at
the first change point of the named kind, checks the trace ended there, runs a
plain `gg sync`, then checks the real end state through `gh`):

- `sync-nav-crash-<comment_update|pr_title|pr_body|git_push>-<before_apply|after_apply>`:
  a synced 3-stack with `stack_nav_comments` and `sync_update_title` switched on
  in `.git/gg/config.json` (gg has no `config set`), the middle nav comment made
  stale, and the middle commit reworded and amended. After the recovery: three
  open PRs chained on `main`, the middle title reworded, exactly one current nav
  comment per PR and every entry branch at the local commit.
- `sync-after-land-crash-pr_base-<before_apply|after_apply>`: a synced 2-stack
  whose first PR is squash-merged on the forge; the sync's retarget of the
  second PR crashes. After the recovery: the first PR merged and the second open
  on `main`.
- `native-sync-crash-stack_link-<before_apply|after_apply>`: stacks integration
  on; a probe stack finds the index of the first `stack_link`, then a fresh
  stack crashes there. After the recovery: both PRs open and in one native stack
  (stacks API). The fake `gh` of the CI crash tests has no `stack` command, so
  this is the only crash coverage of `stack_link`.

The crash trace has a fourth column, `executor` or `outside`; for the new sync
scenarios, the table's detail column prints it for each point.

Stacks are named `phaseb-<scenario>-<UTC timestamp>`, so they never collide with
the nightly `hermes-*` runs. At start the script closes PRs and deletes branches
matching `^mrmans0n/phaseb-` from earlier runs (by the timestamp in the name);
on exit it does the same for its own. `--dry-run-cleanup` only lists them.
Requires `gh` (logged in), `jq` and `cargo`.

Cleanup failures (a PR that will not close, a branch that will not delete, or a
failing PR/branch listing) are printed as warnings, listed at exit under
"LEFT BEHIND", and make the script exit non-zero.

`scripts/playground/run.sh --self-test` runs offline (no network, no clone) and
checks the stale-run filter: hermes names, phaseb names without a timestamp or
with trailing junk, `other/mrmans0n/phaseb-...`, an older run (stale), the
current run (selected only by the exit cleanup) and a newer run (never selected).
