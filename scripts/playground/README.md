# Playground validation

`run.sh` drives gg (debug build) against a fresh clone of
`mrmans0n/git-gud-playground` and checks the real PRs through `gh`. It is not
run in CI; run it before a PR asks for review and paste the printed table into
the PR body.

    scripts/playground/run.sh [--dry-run-cleanup] <scenario>...

Scenarios: `sync-basic`, `sync-crash` (`GG_TEST_CRASH_AT=2:after_apply`, then a
plain `gg sync`).

Stacks are named `phaseb-<scenario>-<UTC timestamp>`, so they never collide with
the nightly `hermes-*` runs. At start the script closes PRs and deletes branches
matching `^mrmans0n/phaseb-` from earlier runs (by the timestamp in the name);
on exit it does the same for its own. `--dry-run-cleanup` only lists them.
Requires `gh` (logged in), `jq` and `cargo`.
