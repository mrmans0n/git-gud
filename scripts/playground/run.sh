#!/usr/bin/env bash
# Live validation of gg against the public playground repo. Not run in CI.
# Usage: scripts/playground/run.sh [--dry-run-cleanup | --self-test] <scenario>...
# Scenarios: sync-basic, sync-crash, land-partial-clean, land-clean-crash-delete,
#   native-land, land-maint-crash-push, review-replace,
#   land-merge-crash-<before_apply|after_apply>,
#   native-land-merge-crash-<pr_merge|pr_merge_async>-<before_apply|after_apply>,
#   review-replace-crash-<pr_create|comment_create|pr_close>-<before_apply|after_apply>,
#   sync-nav-crash-<comment_update|pr_title|pr_body|git_push>-<before_apply|after_apply>,
#   sync-after-land-crash-pr_base-<before_apply|after_apply>,
#   native-sync-crash-stack_link-<before_apply|after_apply>
set -uo pipefail

REPO="mrmans0n/git-gud-playground"
OWNER="mrmans0n"
PREFIX="${OWNER}/phaseb-"
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
GG="$ROOT/target/debug/gg"
RUN_TS="$(date -u +%Y%m%dT%H%M%SZ)"
DRY=0
SCENARIOS=()
SELF_TEST=0
WORK=""
CLONE=""
declare -a RESULTS=()
FAILED=0

for arg in "$@"; do
  case "$arg" in
    --dry-run-cleanup) DRY=1 ;;
    --self-test) SELF_TEST=1 ;;
    -h | --help)
      sed -n '2,11p' "$0"
      exit 0
      ;;
    -*)
      echo "unknown option: $arg" >&2
      exit 2
      ;;
    *) SCENARIOS+=("$arg") ;;
  esac
done

if [[ $SELF_TEST -eq 0 && $DRY -eq 0 && ${#SCENARIOS[@]} -eq 0 ]]; then
  echo "usage: $0 [--dry-run-cleanup] <scenario>..." >&2
  exit 2
fi

log() { echo "[playground] $*" >&2; }

# Timestamp embedded in a phaseb branch name (empty if the name does not match).
ts_of() {
  [[ "$1" =~ ^${PREFIX}.*-([0-9]{8}T[0-9]{6}Z)(--|$) ]] && echo "${BASH_REMATCH[1]}"
}

# selected <older|upto> <head>: succeeds when the branch is a phaseb branch of
# this repo's owner whose timestamp is older than this run ("older") or not
# newer than this run ("upto"). Pure: no network.
selected() {
  local mode="$1" head="$2" ts
  [[ "$head" == "$PREFIX"* ]] || return 1
  ts="$(ts_of "$head")"
  [[ -n "$ts" ]] || return 1
  case "$mode" in
    older) [[ "$ts" < "$RUN_TS" ]] ;;
    upto) [[ ! "$ts" > "$RUN_TS" ]] ;;
    *) return 1 ;;
  esac
}

declare -a CLEANUP_FAILURES=()
cleanup_fail() {
  CLEANUP_FAILURES+=("$1")
  echo "[playground] WARNING: cleanup failed: $1" >&2
}

# cleanup <older|upto>: close open PRs and delete remote branches that
# selected() picks. Every failure (including a failing list command) is
# recorded in CLEANUP_FAILURES. Only prints with --dry-run-cleanup.
cleanup() {
  local mode="$1" head num prs refs
  [[ -n "$CLONE" ]] || return 0
  if ! prs="$(gh pr list -R "$REPO" --state open --limit 200 --json number,headRefName \
    --jq '.[] | "\(.number)\t\(.headRefName)"' 2>"$WORK/gh.err")"; then
    cleanup_fail "could not list open PRs: $prs $(gherr)"
    prs=""
  fi
  while IFS=$'\t' read -r num head; do
    [[ -n "$num" ]] || continue
    selected "$mode" "$head" || continue
    if [[ $DRY -eq 1 ]]; then
      echo "would close PR #$num ($head)"
    elif gh pr close "$num" -R "$REPO" >/dev/null 2>&1; then
      log "closed PR #$num ($head)"
    else
      cleanup_fail "PR #$num ($head) left open"
    fi
  done <<<"$prs"
  if ! refs="$(git -C "$CLONE" ls-remote --heads origin "refs/heads/${PREFIX}*" 2>&1)"; then
    cleanup_fail "could not list remote branches: $refs"
    refs=""
  fi
  while read -r _ ref; do
    [[ -n "$ref" ]] || continue
    head="${ref#refs/heads/}"
    selected "$mode" "$head" || continue
    if [[ $DRY -eq 1 ]]; then
      echo "would delete branch $head"
    elif git -C "$CLONE" push -q origin --delete "$head" >/dev/null 2>&1; then
      log "deleted branch $head"
    else
      cleanup_fail "branch $head left on the remote"
    fi
  done <<<"$refs"
}

# shellcheck disable=SC2329
on_exit() {
  local rc=$?
  [[ $DRY -eq 1 ]] || cleanup upto
  [[ -n "$WORK" ]] && rm -rf "$WORK"
  if [[ ${#CLEANUP_FAILURES[@]} -gt 0 ]]; then
    echo "[playground] LEFT BEHIND (clean up by hand, only phaseb-* items):" >&2
    printf '[playground]   %s\n' "${CLEANUP_FAILURES[@]}" >&2
    exit 1
  fi
  exit "$rc"
}
trap on_exit EXIT

self_test() {
  local bad=0 mode head want got
  RUN_TS="20261204T120000Z"
  check() { # mode head expected(1|0)
    mode="$1" head="$2" want="$3"
    if selected "$mode" "$head"; then got=1; else got=0; fi
    if [[ "$got" != "$want" ]]; then
      echo "FAIL: selected $mode '$head' = $got, want $want"
      bad=1
    fi
  }
  local old="mrmans0n/phaseb-sync-basic-20261203T010101Z--c-abc1234"
  local cur="mrmans0n/phaseb-sync-crash-20261204T120000Z"
  local new="mrmans0n/phaseb-sync-basic-20261204T130000Z--c-abc1234"
  check older "$old" 1
  check upto "$old" 1
  check older "$cur" 0
  check upto "$cur" 1
  check older "$new" 0
  check upto "$new" 0
  for head in "mrmans0n/hermes-20261203T030101Z-2804b457cf78--c-3fdff2a" \
    "mrmans0n/phaseb-sync-basic" "mrmans0n/phaseb-" \
    "mrmans0n/phaseb-sync-basic-20261203T010101Z-junk" \
    "mrmans0n/phaseb-sync-basic-20261203T010101Zjunk" \
    "other/mrmans0n/phaseb-sync-basic-20261203T010101Z--c-abc1234" \
    "nacho/phaseb-sync-basic-20261203T010101Z" "main" ""; do
    check older "$head" 0
    check upto "$head" 0
  done
  [[ "$(ts_of "$old")" == "20261203T010101Z" ]] || { echo "FAIL: ts_of"; bad=1; }
  [[ -z "$(ts_of "mrmans0n/phaseb-sync-basic")" ]] || { echo "FAIL: ts_of no timestamp"; bad=1; }
  if [[ $bad -eq 0 ]]; then echo "self-test: ok"; fi
  return "$bad"
}

if [[ $SELF_TEST -eq 1 ]]; then
  trap - EXIT
  self_test
  exit $?
fi

command -v gh >/dev/null || { echo "gh is required" >&2; exit 2; }
if [[ $DRY -eq 0 ]]; then
  (cd "$ROOT" && cargo build -q -p gg-cli) || { echo "build failed" >&2; exit 2; }
fi

WORK="$(mktemp -d)"
CLONE="$WORK/clone"
gh repo clone "$REPO" "$CLONE" -- -q || { echo "clone failed" >&2; exit 2; }
git -C "$CLONE" config user.name "gg playground"
git -C "$CLONE" config user.email "gg-playground@example.invalid"

# Stale items from earlier (possibly dead) runs.
cleanup older
[[ $DRY -eq 1 ]] && exit 0

# Non-interactive setup: write the config the way a GitHub user would have it.
# (`gg setup` is interactive-only, and auto-detection picks the provider from
# the host environment, so pin the values the hermes runs use.)
# $1: GitHub stacks integration mode. The land scenarios pass "off": GitHub
# refuses `gh pr merge` on a PR in a native stack ("must be merged using the
# asynchronous merge REST API"). gg land supports that merge (#617), and the
# native-land scenarios leave stacks integration on; the others pin it off to
# exercise the direct-merge flow.
write_config() {
  local stacks="${1:-auto}"
  mkdir -p "$CLONE/.git/gg"
  cat >"$CLONE/.git/gg/config.json" <<JSON
{
  "schema_version": 2,
  "defaults": {
    "provider": "github",
    "base": "main",
    "branch_username": "$OWNER",
    "sync_auto_lint": false,
    "unstaged_action": "add",
    "github": { "stacks_integration": "$stacks" }
  },
  "stacks": {}
}
JSON
}

gg() { (cd "$CLONE" && "$GG" "$@" </dev/null); }

# Prints "pass" or "fail: <why>" after checking the two open PRs of <stack>.
check_prs() {
  local stack="$1" json n1 n2 b1 b2 h1
  json="$(gh pr list -R "$REPO" --state open --limit 100 --json number,headRefName,baseRefName,url \
    --jq "[.[] | select(.headRefName | startswith(\"$OWNER/$stack--\"))]")"
  n1="$(jq length <<<"$json")"
  [[ "$n1" == 2 ]] || { echo "fail: expected 2 open PRs, found $n1"; return; }
  # The bottom PR targets main; the other targets the bottom PR's head.
  h1="$(jq -r '[.[] | select(.baseRefName == "main")][0].headRefName // empty' <<<"$json")"
  [[ -n "$h1" ]] || { echo "fail: no PR based on main"; return; }
  n2="$(jq -r --arg h "$h1" '[.[] | select(.baseRefName == $h)] | length' <<<"$json")"
  [[ "$n2" == 1 ]] || { echo "fail: no PR stacked on $h1"; return; }
  b1="$(jq -r '[.[] | select(.baseRefName == "main")] | length' <<<"$json")"
  b2="$(jq -r '.[].url' <<<"$json" | paste -sd' ' -)"
  [[ "$b1" == 1 ]] || { echo "fail: $b1 PRs based on main"; return; }
  echo "pass|$b2"
}

# Prints "pass|<urls>" or "fail: <why>" after checking that all <count> (default
# 2) PRs of <stack> are merged, no entry branch is left on the remote and gg no
# longer lists it.
check_landed() {
  local stack="$1" count="${2:-2}" json n urls refs left ls_out shown
  if ! json="$(gh pr list -R "$REPO" --state merged --limit 100 --json number,headRefName,url \
    --jq "[.[] | select(.headRefName | startswith(\"$OWNER/$stack--\"))]" 2>"$WORK/gh.err")"; then
    echo "fail: could not list merged PRs: $json $(gherr)"
    return
  fi
  n="$(jq length <<<"$json")"
  [[ "$n" == "$count" ]] || { echo "fail: expected $count merged PRs, found $n"; return; }
  urls="$(jq -r '.[].url' <<<"$json" | paste -sd' ' -)"
  if ! refs="$(git -C "$CLONE" ls-remote --heads origin "refs/heads/$OWNER/$stack--*" 2>&1)"; then
    echo "fail: could not list remote branches: $refs"
    return
  fi
  left="$(awk '{print $2}' <<<"$refs" | paste -sd' ' -)"
  [[ -z "$left" ]] || { echo "fail: entry branches left on the remote: $left"; return; }
  # Keep stderr (warnings) out of the JSON that jq parses below.
  if ! ls_out="$(gg ls --all --json 2>"$WORK/$stack.ls.err")"; then
    echo "fail: gg ls failed: $ls_out $(cat "$WORK/$stack.ls.err")"
    return
  fi
  if ! shown="$(jq -r --arg s "$stack" '[.stacks[]? | select(.name == $s)] | length' <<<"$ls_out" 2>&1)"; then
    echo "fail: could not parse gg ls --json: $shown"
    return
  fi
  [[ "$shown" == 0 ]] || { echo "fail: gg ls still shows the stack"; return; }
  echo "pass|$urls"
}

# make_stack <stack> [entries]: a stack of <entries> (default 2) commits.
make_stack() {
  local stack="$1" count="${2:-2}" i
  gg co "$stack" >/dev/null || return 1
  for i in $(seq 1 "$count"); do
    echo "$stack file $i" >"$CLONE/phaseb-$stack-$i.txt"
    git -C "$CLONE" add . && git -C "$CLONE" commit -q -m "phaseb $stack file $i" || return 1
  done
}

record() { # scenario status urls detail
  RESULTS+=("| $1 | $2 | $3 | $4 |")
  [[ "$2" == PASS ]] || FAILED=1
}

# land-maint-crash-push: a 3-entry stack landed with `gg land --all --clean`
# while the first post-merge `git_push` crashes, once per phase (one stack per
# phase), then a plain rerun must finish: all PRs merged, entry branches gone,
# the stack removed, and the checkout back on a branch (an interrupted rebase
# of the remaining entries leaves HEAD on an entry branch; the rerun restores
# it before cleanup moves to the base branch).
# Expected points of a 3-PR land --all --clean with stacks_integration off:
# pr_merge, pr_base, pr_base, git_push (4th), ... The trace check catches drift.
# A rejected post-merge retarget (land-maint-retarget-rejected) is fake-only:
# real GitHub gives no way to make it refuse a retarget of an open PR on demand.
scenario_land_maint_crash_push() {
  local name="$1" phase stack trace rc earlier res urls="" detail="" head
  for phase in before_apply after_apply; do
    stack="phaseb-$name-${phase%_apply}-$RUN_TS"
    trace="$WORK/$stack.trace"
    make_stack "$stack" 3 || { record "$name" FAIL "" "$phase: stack setup failed"; return; }
    gg sync >"$WORK/$stack.sync" 2>&1 \
      || { record "$name" FAIL "" "$phase: gg sync failed: $(tail -3 "$WORK/$stack.sync" | tr '\n' ' ')"; return; }
    GG_TEST_TRACE_CHANGES="$trace" GG_TEST_CRASH_AT="4:$phase" gg land --all --clean >"$WORK/$stack.out" 2>&1
    rc=$?
    [[ $rc -ne 0 ]] || { record "$name" FAIL "" "$phase: crash did not fire (rc=0)"; return; }
    [[ -s "$trace" ]] || { record "$name" FAIL "" "$phase: crash did not hit a change point (no trace); $(tail -3 "$WORK/$stack.out" | tr '\n' ' ')"; return; }
    earlier="$(sed '$d' "$trace" | cut -f2 | grep -c '^git_push$')"
    if [[ "$(tail -n 1 "$trace" | cut -f2)" != git_push || "$earlier" != 0 ]]; then
      record "$name" FAIL "" "$phase: crash did not hit the first git_push (trace: $(awk -F'\t' '{printf "%s:%s(%s) ", $1, $2, $3}' "$trace"))"
      return
    fi
    detail+="$phase crash rc=$rc; "
    gg land --all --clean >"$WORK/$stack.out2" 2>&1 \
      || { record "$name" FAIL "" "$phase: recovery gg land --all --clean failed: $(tail -3 "$WORK/$stack.out2" | tr '\n' ' ')"; return; }
    head="$(git -C "$CLONE" symbolic-ref -q --short HEAD)" \
      || { record "$name" FAIL "" "$phase: HEAD is detached after recovery"; return; }
    [[ "$head" != "$OWNER/$stack--"* ]] \
      || { record "$name" FAIL "" "$phase: HEAD left on entry branch $head"; return; }
    res="$(check_landed "$stack" 3)"
    [[ "$res" == pass\|* ]] || { record "$name" FAIL "" "$detail${res}"; return; }
    urls+="${res#pass|} "
    detail+="HEAD on $head; "
    git -C "$CLONE" checkout -q main 2>/dev/null || true
  done
  record "$name" PASS "$urls" "$detail"
}

# land-merge-crash / native-land-merge-crash: a 2-entry stack landed with
# `gg land --all --clean` while the first merge request crashes, then a plain
# rerun must finish (all PRs merged, stack removed). <point> is the change
# point crashed at and <idx> its 1-based index in the trace of the land:
#   land-merge-crash (stacks integration off): pr_merge is the 1st change.
#   native-land-merge-crash (native stack): the first PR traces pr_merge (the
#   `gh pr merge` attempt, 1st) then pr_merge_async (the merge-async PUT, 2nd).
# The trace check below catches drift.
scenario_land_merge_crash() {
  local name="$1" point="$2" idx="$3" phase="$4" stack trace rc earlier res crash_trace
  stack="phaseb-$name-$RUN_TS"
  trace="$WORK/$stack.trace"
  make_stack "$stack" 2 || { record "$name" FAIL "" "stack setup failed"; return; }
  gg sync >"$WORK/$stack.sync" 2>&1 \
    || { record "$name" FAIL "" "gg sync failed: $(tail -3 "$WORK/$stack.sync" | tr '\n' ' ')"; return; }
  if [[ "$name" == native-* ]]; then
    grep -q "GitHub stack" "$WORK/$stack.sync" \
      || { record "$name" FAIL "" "sync did not create a native stack: $(tail -3 "$WORK/$stack.sync" | tr '\n' ' ')"; return; }
  fi
  GG_TEST_TRACE_CHANGES="$trace" GG_TEST_CRASH_AT="$idx:$phase" gg land --all --clean >"$WORK/$stack.out" 2>&1
  rc=$?
  [[ $rc -ne 0 ]] || { record "$name" FAIL "" "crash did not fire (rc=0)"; return; }
  [[ -s "$trace" ]] || { record "$name" FAIL "" "crash did not hit a change point (no trace); $(tail -3 "$WORK/$stack.out" | tr '\n' ' ')"; return; }
  earlier="$(sed '$d' "$trace" | cut -f2 | grep -c "^$point\$")"
  if [[ "$(tail -n 1 "$trace" | cut -f2)" != "$point" || "$earlier" != 0 ]]; then
    record "$name" FAIL "" "crash did not hit the first $point (trace: $(awk -F'\t' '{printf "%s:%s(%s) ", $1, $2, $3}' "$trace"))"
    return
  fi
  crash_trace="$(awk -F'\t' '{printf "%s:%s(%s) ", $1, $2, $3}' "$trace")"
  gg land --all --clean >"$WORK/$stack.out2" 2>&1 \
    || { record "$name" FAIL "" "recovery gg land --all --clean failed: $(tail -3 "$WORK/$stack.out2" | tr '\n' ' ')"; return; }
  res="$(check_landed "$stack")"
  git -C "$CLONE" checkout -q main 2>/dev/null || true
  if [[ "$res" == pass\|* ]]; then
    record "$name" PASS "${res#pass|}" "crash rc=$rc at $point #$idx ($phase); crash trace: $crash_trace"
  else
    record "$name" FAIL "" "crash rc=$rc at $point #$idx ($phase); $res"
  fi
}

# replace_setup <lower> <upper>: a synced 3-entry stack <lower>, unstacked at
# entry 2 into <upper> (entries 2 and 3), then the lower stack amended and
# synced, and the checkout moved to <upper>. Sets OLD2 and OLD3 to the numbers
# of the PRs the upper entries had, and REPLACE_ERR on failure.
replace_setup() {
  local lower="$1" upper="$2" nums
  REPLACE_ERR=""
  make_stack "$lower" 3 || { REPLACE_ERR="stack setup failed"; return 1; }
  gg sync >"$WORK/$lower.sync" 2>&1 \
    || { REPLACE_ERR="gg sync failed: $(tail -3 "$WORK/$lower.sync" | tr '\n' ' ')"; return 1; }
  nums="$(gh pr list -R "$REPO" --state open --limit 100 --json number,headRefName \
    --jq "[.[] | select(.headRefName | startswith(\"$OWNER/$lower--\"))] | sort_by(.number) | map(.number)" 2>"$WORK/gh.err")" \
    || { REPLACE_ERR="could not list PRs: $nums $(gherr)"; return 1; }
  [[ "$(jq length <<<"$nums" 2>/dev/null)" == 3 ]] \
    || { REPLACE_ERR="expected 3 open PRs after the first sync, got: $nums"; return 1; }
  OLD2="$(jq -r '.[1]' <<<"$nums")"
  OLD3="$(jq -r '.[2]' <<<"$nums")"
  gg unstack -t 2 --no-tui -n "$upper" --json >"$WORK/$lower.unstack" 2>&1 \
    || { REPLACE_ERR="gg unstack failed: $(tail -3 "$WORK/$lower.unstack" | tr '\n' ' ')"; return 1; }
  gg co "$lower" >/dev/null 2>&1 || { REPLACE_ERR="gg co $lower failed"; return 1; }
  echo "amended" >>"$CLONE/phaseb-$lower-1.txt"
  git -C "$CLONE" add . >/dev/null 2>&1
  gg sc -a >"$WORK/$lower.amend" 2>&1 \
    || { REPLACE_ERR="gg sc -a failed: $(tail -3 "$WORK/$lower.amend" | tr '\n' ' ')"; return 1; }
  gg sync >"$WORK/$lower.sync2" 2>&1 \
    || { REPLACE_ERR="lower gg sync failed: $(tail -3 "$WORK/$lower.sync2" | tr '\n' ' ')"; return 1; }
  gg co "$upper" >/dev/null 2>&1 || { REPLACE_ERR="gg co $upper failed"; return 1; }
}

# replace_check <upper> <old2> <old3>: prints "pass|<urls>" or "fail: <why>".
# Exactly 2 open PRs on the upper stack (the bottom one on main, the other on
# the bottom one's branch), and each old PR closed with exactly 1 comment (the
# closing comment, not repeated by a recovery).
replace_check() {
  local upper="$1" old json n bottom stacked urls info
  json="$(gh pr list -R "$REPO" --state open --limit 100 --json number,headRefName,baseRefName,url \
    --jq "[.[] | select(.headRefName | startswith(\"$OWNER/$upper--\"))]" 2>"$WORK/gh.err")" \
    || { echo "fail: could not list PRs: $json $(gherr)"; return; }
  n="$(jq length <<<"$json")"
  [[ "$n" == 2 ]] || { echo "fail: expected 2 open upper PRs, found $n"; return; }
  bottom="$(jq -r '[.[] | select(.baseRefName == "main")][0].headRefName // empty' <<<"$json")"
  [[ -n "$bottom" ]] || { echo "fail: no upper PR targets main"; return; }
  stacked="$(jq -r --arg h "$bottom" '[.[] | select(.baseRefName == $h)] | length' <<<"$json")"
  [[ "$stacked" == 1 ]] || { echo "fail: no upper PR targets $bottom"; return; }
  for old in "$2" "$3"; do
    info="$(gh pr view "$old" -R "$REPO" --json state,comments --jq '"\(.state) \(.comments | length)"' 2>"$WORK/gh.err")" \
      || { echo "fail: could not read old PR #$old: $info $(gherr)"; return; }
    [[ "$info" == "CLOSED 1" ]] || { echo "fail: old PR #$old is '$info', want 'CLOSED 1' (state, comments)"; return; }
  done
  urls="$(jq -r '.[].url' <<<"$json" | paste -sd' ' -)"
  echo "pass|$urls"
}

# first_point <trace> <kind>: index of the first change point of that kind.
first_point() { awk -F'\t' -v k="$2" '$2 == k { print $1; exit }' "$1"; }

# review-replace: the uncrashed replacement flow. Syncing the upper stack
# creates a review per entry, comments on the old review and closes it.
scenario_review_replace() {
  local name="$1" sn="${1//_/-}" lower upper trace res
  lower="phaseb-$sn-lower-$RUN_TS"
  upper="phaseb-$sn-upper-$RUN_TS"
  trace="$WORK/$name.trace"
  replace_setup "$lower" "$upper" || { record "$name" FAIL "" "$REPLACE_ERR"; return; }
  GG_TEST_TRACE_CHANGES="$trace" gg sync >"$WORK/$name.out" 2>&1 \
    || { record "$name" FAIL "" "gg sync failed: $(tail -3 "$WORK/$name.out" | tr '\n' ' ')"; return; }
  res="$(replace_check "$upper" "$OLD2" "$OLD3")"
  if [[ "$res" == pass\|* ]]; then
    record "$name" PASS "${res#pass|}" "trace: $(awk -F'\t' '{printf "%s:%s(%s) ", $1, $2, $3}' "$trace")"
  else
    record "$name" FAIL "" "$res"
  fi
}

# review-replace-crash-<point>-<phase>: the same flow with the upper `gg sync`
# crashing at the first <point> (pr_create, comment_create or pr_close) in
# <phase> (before_apply or after_apply), then a plain `gg sync` must finish it:
# the same end state as review-replace, no duplicate review and no repeated
# comment. The index of each point comes from a probe run of the flow, and the
# trace of the crashed run is checked against it.
PROBE_ERR=""
PROBE_DONE=0
probe_replace() {
  local lower="phaseb-review-replace-probe-lower-$RUN_TS" upper="phaseb-review-replace-probe-upper-$RUN_TS" trace="$WORK/probe.trace" res kind
  [[ $PROBE_DONE -eq 1 ]] && return "$([[ -z "$PROBE_ERR" ]] && echo 0 || echo 1)"
  PROBE_DONE=1
  replace_setup "$lower" "$upper" || { PROBE_ERR="probe: $REPLACE_ERR"; return 1; }
  GG_TEST_TRACE_CHANGES="$trace" gg sync >"$WORK/probe.out" 2>&1 \
    || { PROBE_ERR="probe: gg sync failed: $(tail -3 "$WORK/probe.out" | tr '\n' ' ')"; return 1; }
  res="$(replace_check "$upper" "$OLD2" "$OLD3")"
  [[ "$res" == pass\|* ]] || { PROBE_ERR="probe: $res"; return 1; }
  for kind in pr_create comment_create pr_close; do
    PROBE_INDEX[${#PROBE_INDEX[@]}]="$kind=$(first_point "$trace" "$kind")"
  done
  git -C "$CLONE" checkout -q main 2>/dev/null || true
}
declare -a PROBE_INDEX=()
probe_index() { # kind
  local e
  for e in "${PROBE_INDEX[@]}"; do [[ "$e" == "$1="* ]] && echo "${e#*=}"; done
}

scenario_review_replace_crash() {
  local name="$1" point="$2" phase="$3" sn="${1//_/-}" lower upper trace idx rc earlier res
  lower="phaseb-$sn-lower-$RUN_TS"
  upper="phaseb-$sn-upper-$RUN_TS"
  trace="$WORK/$name.trace"
  probe_replace || { record "$name" FAIL "" "$PROBE_ERR"; return; }
  idx="$(probe_index "$point")"
  [[ -n "$idx" ]] || { record "$name" FAIL "" "probe trace had no $point"; return; }
  replace_setup "$lower" "$upper" || { record "$name" FAIL "" "$REPLACE_ERR"; return; }
  GG_TEST_TRACE_CHANGES="$trace" GG_TEST_CRASH_AT="$idx:$phase" gg sync >"$WORK/$name.out" 2>&1
  rc=$?
  [[ $rc -ne 0 ]] || { record "$name" FAIL "" "crash did not fire (rc=0)"; return; }
  [[ -s "$trace" ]] || { record "$name" FAIL "" "crash did not hit a change point (no trace); $(tail -3 "$WORK/$name.out" | tr '\n' ' ')"; return; }
  earlier="$(sed '$d' "$trace" | cut -f2 | grep -c "^$point\$")"
  if [[ "$(tail -n 1 "$trace" | cut -f2)" != "$point" || "$earlier" != 0 ]]; then
    record "$name" FAIL "" "crash did not hit the first $point (trace: $(awk -F'\t' '{printf "%s:%s(%s) ", $1, $2, $3}' "$trace"))"
    return
  fi
  gg co "$upper" >/dev/null 2>&1 || true
  gg sync >"$WORK/$name.out2" 2>&1 \
    || { record "$name" FAIL "" "crash rc=$rc; recovery gg sync failed: $(tail -3 "$WORK/$name.out2" | tr '\n' ' ')"; return; }
  res="$(replace_check "$upper" "$OLD2" "$OLD3")"
  if [[ "$res" == pass\|* ]]; then
    record "$name" PASS "${res#pass|}" "crash rc=$rc at $point #$idx ($phase)"
  else
    record "$name" FAIL "" "crash rc=$rc at $point #$idx ($phase); $res"
  fi
}

# set_defaults <key>...: switch boolean `defaults` settings on in the clone's
# gg config (gg has no `config set`; users edit .git/gg/config.json).
set_defaults() {
  local key tmp="$WORK/config.tmp"
  for key in "$@"; do
    jq --arg k "$key" '.defaults[$k] = true' "$CLONE/.git/gg/config.json" >"$tmp" \
      && mv "$tmp" "$CLONE/.git/gg/config.json" || return 1
  done
}

# jq predicate for "this issue comment is gg's managed nav comment": the body
# ends with the nav marker, trailing whitespace ignored. Shared by the checker
# and the scenarios so the two cannot drift.
NAV_MANAGED='(.body | gsub("\\s+$"; "") | endswith("<!-- gg:stack-nav -->"))'

# gherr: the stderr of the last captured gh command, on one line. gh prints
# hints on stderr, so captures keep stdout only and read stderr from here
# when the command failed.
gherr() { tr '\n' ' ' <"$WORK/gh.err" 2>/dev/null; }

# open_prs <stack>: the open PRs of <stack> as JSON, oldest first (stack order).
open_prs() {
  gh pr list -R "$REPO" --state open --limit 100 --json number,headRefName,baseRefName,title,url \
    --jq "[.[] | select(.headRefName | startswith(\"$OWNER/$1--\"))] | sort_by(.number)" 2>"$WORK/gh.err"
}

# crash_sync_at <stack> <point> <idx> <phase>: run `gg sync` crashing at change
# point <idx> in <phase> and check that the trace ended at the first <point>.
# Sets CRASH_RC, CRASH_TRACE and (on failure) CRASH_ERR.
crash_sync_at() {
  local stack="$1" point="$2" idx="$3" phase="$4" trace="$WORK/$1.trace" earlier
  CRASH_ERR=""
  GG_TEST_TRACE_CHANGES="$trace" GG_TEST_CRASH_AT="$idx:$phase" gg sync >"$WORK/$stack.out" 2>&1
  CRASH_RC=$?
  [[ $CRASH_RC -ne 0 ]] || { CRASH_ERR="crash did not fire (rc=0)"; return 1; }
  [[ -s "$trace" ]] || { CRASH_ERR="crash did not hit a change point (no trace); $(tail -3 "$WORK/$stack.out" | tr '\n' ' ')"; return 1; }
  CRASH_TRACE="$(awk -F'\t' '{printf "%s:%s(%s,%s) ", $1, $2, $3, $4}' "$trace")"
  earlier="$(sed '$d' "$trace" | cut -f2 | grep -c "^$point\$")"
  if [[ "$(tail -n 1 "$trace" | cut -f2)" != "$point" || "$earlier" != 0 ]]; then
    CRASH_ERR="crash did not hit the first $point (trace: $CRASH_TRACE)"
    return 1
  fi
}

# check_pushed <stack>: every entry's remote branch is at the local commit.
# Run from the stack branch. Prints "pass" or "fail: <why>".
check_pushed() {
  local stack="$1" sha id remote
  # Range from the remote base: gg may rebase survivors onto origin/main
  # without moving the local main.
  git -C "$CLONE" fetch -q origin main 2>/dev/null || { echo "fail: could not fetch origin/main"; return; }
  while read -r sha; do
    [[ -n "$sha" ]] || continue
    # Read it the way gg does: gg puts GG-Parent in its own paragraph after
    # GG-ID, so GG-ID is not in git's final trailer block.
    id="$(git -C "$CLONE" show -s --format=%B "$sha" | sed -n 's/^[Gg][Gg]-[Ii][Dd]:[[:space:]]*//p' | head -n 1 | tr -d '[:space:]')"
    [[ -n "$id" ]] || { echo "fail: commit $sha has no GG-ID"; return; }
    remote="$(git -C "$CLONE" ls-remote origin "refs/heads/$OWNER/$stack--$id" | awk '{print $1}')"
    [[ "$remote" == "$sha" ]] || { echo "fail: $OWNER/$stack--$id is at '${remote:-missing}', local tip is $sha"; return; }
  done < <(git -C "$CLONE" log --reverse --format=%H origin/main..HEAD)
  echo pass
}

# check_sync_converged <stack> <entries> <title2|-> <nav 0|1>: prints
# "pass|<urls>" or "fail: <why>" after checking that <entries> open PRs form a
# chain on main, entry 2's title is <title2> (unless "-"), every PR has exactly
# one current nav comment (when <nav> is 1), every branch is at the local tip
# and every PR body names its entry's current commit in a managed block.
check_sync_converged() {
  local stack="$1" count="$2" title2="$3" nav="$4" json n i prev base num comments body other res sha
  json="$(open_prs "$stack")" || { echo "fail: could not list PRs: $json $(gherr)"; return; }
  n="$(jq length <<<"$json")"
  [[ "$n" == "$count" ]] || { echo "fail: expected $count open PRs, found $n"; return; }
  prev=main
  for ((i = 0; i < count; i++)); do
    base="$(jq -r ".[$i].baseRefName" <<<"$json")"
    [[ "$base" == "$prev" ]] || { echo "fail: PR $((i + 1)) targets '$base', want '$prev'"; return; }
    prev="$(jq -r ".[$i].headRefName" <<<"$json")"
  done
  if [[ "$title2" != - ]]; then
    [[ "$(jq -r '.[1].title' <<<"$json")" == "$title2" ]] \
      || { echo "fail: PR 2 title is '$(jq -r '.[1].title' <<<"$json")', want '$title2'"; return; }
  fi
  if [[ "$nav" == 1 ]]; then
    for ((i = 0; i < count; i++)); do
      num="$(jq -r ".[$i].number" <<<"$json")"
      comments="$(gh api "repos/$REPO/issues/$num/comments" --paginate \
        --jq "[.[] | select($NAV_MANAGED) | .body]" 2>"$WORK/gh.err")" \
        || { echo "fail: could not read comments of #$num: $comments $(gherr)"; return; }
      [[ "$(jq length <<<"$comments")" == 1 ]] \
        || { echo "fail: #$num has $(jq length <<<"$comments") nav comments, want 1"; return; }
      body="$(jq -r '.[0]' <<<"$comments")"
      grep -qF -- "- 👉 #$num" <<<"$body" || { echo "fail: nav comment of #$num does not mark itself current"; return; }
      for other in $(jq -r '.[].number' <<<"$json"); do
        [[ "$other" == "$num" ]] || grep -qF -- "- #$other" <<<"$body" \
          || { echo "fail: nav comment of #$num does not list #$other"; return; }
      done
    done
  fi
  res="$(check_pushed "$stack")"
  [[ "$res" == pass ]] || { echo "$res"; return; }
  # Every PR body holds a managed block that names its entry's current short
  # commit (the default body and templates both end in "Commit: <short sha>"),
  # so a body edit a crash left undone shows as an old commit.
  i=0
  while read -r sha; do
    [[ -n "$sha" ]] || continue
    num="$(jq -r ".[$i].number" <<<"$json")"
    body="$(gh pr view "$num" -R "$REPO" --json body --jq .body 2>"$WORK/gh.err")" \
      || { echo "fail: could not read the body of #$num: $body $(gherr)"; return; }
    if ! grep -qF -- "<!-- gg:managed:start -->" <<<"$body" || ! grep -qF -- "<!-- gg:managed:end -->" <<<"$body"; then
      echo "fail: body of #$num has no managed block"
      return
    fi
    grep -qF -- "Commit: ${sha:0:7}" <<<"$body" \
      || { echo "fail: body of #$num does not name its current commit ${sha:0:7}"; return; }
    i=$((i + 1))
  done < <(git -C "$CLONE" log --reverse --format=%H origin/main..HEAD)
  [[ "$i" == "$count" ]] || { echo "fail: $i local commits for $count PRs"; return; }
  echo "pass|$(jq -r '.[].url' <<<"$json" | paste -sd' ' -)"
}

# sync-nav-crash-<point>-<phase>: a synced 3-stack with nav comments and title
# updates on; the middle nav comment is made stale on the forge, then the
# middle commit is reworded and amended. The next `gg sync` traces git_push (1),
# pr_title (2), pr_body (3), git_push, pr_body, comment_update (6). It crashes at
# the first <point>, then a plain `gg sync` must converge: title, bases, one
# current nav comment per PR and every branch at the local tip. The trace check
# catches drift in the indexes.
scenario_sync_nav_crash() {
  local name="$1" point="$2" phase="$3" sn="${1//_/-}" stack idx n2 cid title res msg
  case "$point" in
    git_push) idx=1 ;;
    pr_title) idx=2 ;;
    pr_body) idx=3 ;;
    comment_update) idx=6 ;;
    *) record "$name" FAIL "" "unknown scenario"; return ;;
  esac
  stack="phaseb-$sn-$RUN_TS"
  title="phaseb $stack reworded 2"
  set_defaults stack_nav_comments sync_update_title || { record "$name" FAIL "" "could not edit the gg config"; return; }
  make_stack "$stack" 3 || { record "$name" FAIL "" "stack setup failed"; return; }
  gg sync >"$WORK/$stack.sync" 2>&1 \
    || { record "$name" FAIL "" "gg sync failed: $(tail -3 "$WORK/$stack.sync" | tr '\n' ' ')"; return; }
  n2="$(open_prs "$stack" | jq -r '.[1].number')"
  [[ "$n2" =~ ^[0-9]+$ ]] || { record "$name" FAIL "" "no second open PR number (got '$n2')"; return; }
  cid="$(gh api "repos/$REPO/issues/$n2/comments" --jq "[.[] | select($NAV_MANAGED)][0].id" 2>"$WORK/gh.err")" \
    || { record "$name" FAIL "" "could not read the nav comment of #$n2: $cid $(gherr)"; return; }
  [[ "$cid" =~ ^[0-9]+$ ]] || { record "$name" FAIL "" "no nav comment id on #$n2 (got '$cid')"; return; }
  gh api -X PATCH "repos/$REPO/issues/comments/$cid" -f body=$'stale\n<!-- gg:stack-nav -->' >/dev/null 2>&1 \
    || { record "$name" FAIL "" "could not make the nav comment of #$n2 stale"; return; }
  gg mv 2 >/dev/null 2>&1 || { record "$name" FAIL "" "gg mv 2 failed"; return; }
  msg="$(git -C "$CLONE" log -1 --format=%B)"
  { echo "$title"; sed 1d <<<"$msg"; } >"$WORK/$stack.msg"
  git -C "$CLONE" commit -q --amend -F "$WORK/$stack.msg" || { record "$name" FAIL "" "reword failed"; return; }
  gg restack >/dev/null 2>&1 || { record "$name" FAIL "" "gg restack failed"; return; }
  echo "amended" >>"$CLONE/phaseb-$stack-2.txt"
  git -C "$CLONE" add . >/dev/null 2>&1
  gg sc >"$WORK/$stack.sc" 2>&1 \
    || { record "$name" FAIL "" "gg sc failed: $(tail -3 "$WORK/$stack.sc" | tr '\n' ' ')"; return; }
  crash_sync_at "$stack" "$point" "$idx" "$phase" || { record "$name" FAIL "" "$CRASH_ERR"; return; }
  gg co "$stack" >/dev/null 2>&1 || true
  gg sync >"$WORK/$stack.out2" 2>&1 \
    || { record "$name" FAIL "" "crash rc=$CRASH_RC; recovery gg sync failed: $(tail -3 "$WORK/$stack.out2" | tr '\n' ' ')"; return; }
  res="$(check_sync_converged "$stack" 3 "$title" 1)"
  if [[ "$res" == pass\|* ]]; then
    record "$name" PASS "${res#pass|}" "crash rc=$CRASH_RC at $point #$idx ($phase); trace: $CRASH_TRACE"
  else
    record "$name" FAIL "" "crash rc=$CRASH_RC at $point #$idx ($phase); $res"
  fi
}

AFTER_LAND_PROBE_IDX=""
AFTER_LAND_PROBE_ERR=""
# after_land_setup <stack>: a synced 2-stack whose first PR is squash-merged on
# the forge. Sets AL_N1, AL_N2 and (on failure) AL_ERR.
after_land_setup() {
  local stack="$1" nums
  AL_ERR=""
  make_stack "$stack" 2 || { AL_ERR="stack setup failed"; return 1; }
  gg sync >"$WORK/$stack.sync" 2>&1 \
    || { AL_ERR="gg sync failed: $(tail -3 "$WORK/$stack.sync" | tr '\n' ' ')"; return 1; }
  nums="$(open_prs "$stack")"
  AL_N1="$(jq -r '.[0].number' <<<"$nums")"
  AL_N2="$(jq -r '.[1].number' <<<"$nums")"
  [[ "$AL_N1" =~ ^[0-9]+$ && "$AL_N2" =~ ^[0-9]+$ ]] \
    || { AL_ERR="expected 2 open PRs, got numbers '$AL_N1' '$AL_N2'"; return 1; }
  gh pr merge "$AL_N1" -R "$REPO" --squash >"$WORK/$stack.merge" 2>&1 \
    || { AL_ERR="could not merge #$AL_N1 on the forge: $(tail -3 "$WORK/$stack.merge" | tr '\n' ' ')"; return 1; }
}

# sync-after-land-crash-pr_base-<phase>: a synced 2-stack whose first PR is
# squash-merged on the forge (as the web UI does; the second PR still targets
# the first's branch). The next `gg sync` pushes the rebased second entry and
# retargets the second PR to main. A probe stack with the same setup, synced
# uninterrupted, gives the index of the first pr_base (a push can come before
# it on real GitHub). The real stack crashes there, then a plain `gg sync` must
# leave PR 1 merged and PR 2 open on main with its branch at the local tip.
scenario_sync_after_land_crash() {
  local name="$1" phase="$2" sn="${1//_/-}" stack probe trace idx n1 n2 base state res
  probe="phaseb-$sn-probe-$RUN_TS"
  stack="phaseb-$sn-$RUN_TS"
  if [[ -z "$AFTER_LAND_PROBE_IDX" && -z "$AFTER_LAND_PROBE_ERR" ]]; then
    trace="$WORK/$probe.trace"
    if ! after_land_setup "$probe"; then
      AFTER_LAND_PROBE_ERR="probe: $AL_ERR"
    elif ! GG_TEST_TRACE_CHANGES="$trace" gg sync >"$WORK/$probe.out" 2>&1; then
      AFTER_LAND_PROBE_ERR="probe: gg sync failed: $(tail -3 "$WORK/$probe.out" | tr '\n' ' ')"
    else
      AFTER_LAND_PROBE_IDX="$(first_point "$trace" pr_base)"
      [[ "$AFTER_LAND_PROBE_IDX" =~ ^[0-9]+$ ]] \
        || { AFTER_LAND_PROBE_ERR="probe trace had no pr_base: $(tr '\t\n' ' ,' <"$trace")"; AFTER_LAND_PROBE_IDX=""; }
    fi
    git -C "$CLONE" checkout -q main 2>/dev/null || true
  fi
  [[ -z "$AFTER_LAND_PROBE_ERR" ]] || { record "$name" FAIL "" "$AFTER_LAND_PROBE_ERR (probe failed earlier this run)"; return; }
  idx="$AFTER_LAND_PROBE_IDX"
  after_land_setup "$stack" || { record "$name" FAIL "" "$AL_ERR"; return; }
  n1="$AL_N1"
  n2="$AL_N2"
  crash_sync_at "$stack" pr_base "$idx" "$phase" || { record "$name" FAIL "" "$CRASH_ERR"; return; }
  gg co "$stack" >/dev/null 2>&1 || true
  gg sync >"$WORK/$stack.out2" 2>&1 \
    || { record "$name" FAIL "" "crash rc=$CRASH_RC; recovery gg sync failed: $(tail -3 "$WORK/$stack.out2" | tr '\n' ' ')"; return; }
  state="$(gh pr view "$n1" -R "$REPO" --json state --jq .state 2>"$WORK/gh.err")"
  [[ "$state" == MERGED ]] || { record "$name" FAIL "" "crash rc=$CRASH_RC; #$n1 is '$state', want MERGED $(gherr)"; return; }
  base="$(gh pr view "$n2" -R "$REPO" --json state,baseRefName --jq '"\(.state) \(.baseRefName)"' 2>"$WORK/gh.err")"
  if [[ "$base" != "OPEN main" ]]; then
    record "$name" FAIL "" "crash rc=$CRASH_RC at pr_base #$idx ($phase); #$n2 is '$base', want 'OPEN main' $(gherr)"
    return
  fi
  res="$(check_pushed "$stack")"
  if [[ "$res" == pass ]]; then
    record "$name" PASS "$(gh pr view "$n2" -R "$REPO" --json url --jq .url 2>/dev/null)" "crash rc=$CRASH_RC at pr_base #$idx ($phase); trace: $CRASH_TRACE"
  else
    record "$name" FAIL "" "crash rc=$CRASH_RC at pr_base #$idx ($phase); $res"
  fi
}

# native-sync-crash-stack_link-<phase>: with stacks integration on, the first
# `gg sync` of a 2-stack creates the PRs and then links them as a GitHub native
# stack (stack_link). A probe stack finds the index of that point; the real
# stack crashes there, then a plain `gg sync` must leave both PRs open and in
# one native stack (read through the stacks API).
NATIVE_PROBE_IDX=""
NATIVE_PROBE_ERR=""
scenario_native_sync_crash() {
  local name="$1" phase="$2" sn="${1//_/-}" stack probe trace idx nums n1 n2 linked
  probe="phaseb-$sn-probe-$RUN_TS"
  stack="phaseb-$sn-$RUN_TS"
  if [[ -z "$NATIVE_PROBE_IDX" && -z "$NATIVE_PROBE_ERR" ]]; then
    trace="$WORK/$probe.trace"
    if ! make_stack "$probe" 2; then
      NATIVE_PROBE_ERR="probe: stack setup failed"
    elif ! GG_TEST_TRACE_CHANGES="$trace" gg sync >"$WORK/$probe.sync" 2>&1; then
      NATIVE_PROBE_ERR="probe: gg sync failed: $(tail -3 "$WORK/$probe.sync" | tr '\n' ' ')"
    else
      NATIVE_PROBE_IDX="$(first_point "$trace" stack_link)"
      [[ "$NATIVE_PROBE_IDX" =~ ^[0-9]+$ ]] \
        || { NATIVE_PROBE_ERR="probe trace had no stack_link: $(tr '\t\n' ' ,' <"$trace")"; NATIVE_PROBE_IDX=""; }
    fi
    git -C "$CLONE" checkout -q main 2>/dev/null || true
  fi
  [[ -z "$NATIVE_PROBE_ERR" ]] || { record "$name" FAIL "" "$NATIVE_PROBE_ERR (probe failed earlier this run)"; return; }
  idx="$NATIVE_PROBE_IDX"
  make_stack "$stack" 2 || { record "$name" FAIL "" "stack setup failed"; return; }
  crash_sync_at "$stack" stack_link "$idx" "$phase" || { record "$name" FAIL "" "$CRASH_ERR"; return; }
  gg co "$stack" >/dev/null 2>&1 || true
  gg sync >"$WORK/$stack.out2" 2>&1 \
    || { record "$name" FAIL "" "crash rc=$CRASH_RC; recovery gg sync failed: $(tail -3 "$WORK/$stack.out2" | tr '\n' ' ')"; return; }
  nums="$(open_prs "$stack")"
  [[ "$(jq length <<<"$nums")" == 2 ]] || { record "$name" FAIL "" "expected 2 open PRs, found $(jq length <<<"$nums")"; return; }
  n1="$(jq -r '.[0].number' <<<"$nums")"
  n2="$(jq -r '.[1].number' <<<"$nums")"
  linked="$(gh api "repos/$REPO/stacks?pull_request=$n1" --jq "[.[] | select([.pull_requests[].number] | (index($n1) != null and index($n2) != null))] | length" 2>"$WORK/gh.err")"
  if [[ "$linked" == 1 ]]; then
    record "$name" PASS "$(jq -r '.[].url' <<<"$nums" | paste -sd' ' -)" "crash rc=$CRASH_RC at stack_link #$idx ($phase); trace: $CRASH_TRACE"
  else
    record "$name" FAIL "" "crash rc=$CRASH_RC at stack_link #$idx ($phase); #$n1 and #$n2 are in $linked native stacks together ($linked) $(gherr)"
  fi
}

run_scenario() {
  local name="$1" stack="phaseb-$1-$RUN_TS" trace="$WORK/$1.trace" res detail="" rc landed=0 crash_trace merged earlier
  case "$name" in
    land-* | review-replace* | sync-nav-crash-* | sync-after-land-crash-*) write_config off ;;
    *) write_config ;;
  esac
  case "$name" in
    review-replace)
      scenario_review_replace "$name"
      return
      ;;
    review-replace-crash-*)
      local rest="${name#review-replace-crash-}" point phase
      phase="${rest##*-}"
      point="${rest%-*}"
      case "$point:$phase" in
        pr_create:before_apply | pr_create:after_apply | comment_create:before_apply | comment_create:after_apply | pr_close:before_apply | pr_close:after_apply)
          scenario_review_replace_crash "$name" "$point" "$phase"
          ;;
        *) record "$name" FAIL "" "unknown scenario" ;;
      esac
      return
      ;;
  esac
  case "$name" in
    land-merge-crash-before_apply | land-merge-crash-after_apply)
      scenario_land_merge_crash "$name" pr_merge 1 "${name##*-}"
      return
      ;;
    native-land-merge-crash-pr_merge-before_apply | native-land-merge-crash-pr_merge-after_apply)
      scenario_land_merge_crash "$name" pr_merge 1 "${name##*-}"
      return
      ;;
    native-land-merge-crash-pr_merge_async-before_apply | native-land-merge-crash-pr_merge_async-after_apply)
      scenario_land_merge_crash "$name" pr_merge_async 2 "${name##*-}"
      return
      ;;
  esac
  case "$name" in
    sync-nav-crash-*)
      local rest="${name#sync-nav-crash-}"
      case "${rest##*-}" in
        before_apply | after_apply) scenario_sync_nav_crash "$name" "${rest%-*}" "${rest##*-}" ;;
        *) record "$name" FAIL "" "unknown scenario" ;;
      esac
      return
      ;;
    sync-after-land-crash-pr_base-before_apply | sync-after-land-crash-pr_base-after_apply)
      scenario_sync_after_land_crash "$name" "${name##*-}"
      return
      ;;
    native-sync-crash-stack_link-before_apply | native-sync-crash-stack_link-after_apply)
      scenario_native_sync_crash "$name" "${name##*-}"
      return
      ;;
  esac
  if [[ "$name" == land-maint-crash-push ]]; then
    scenario_land_maint_crash_push "$name"
    return
  fi
  make_stack "$stack" || { record "$name" FAIL "" "stack setup failed"; return; }
  case "$name" in
    sync-basic)
      GG_TEST_TRACE_CHANGES="$trace" gg sync >"$WORK/$name.out" 2>&1 \
        || { record "$name" FAIL "" "gg sync failed: $(tail -3 "$WORK/$name.out" | tr '\n' ' ')"; return; }
      ;;
    sync-crash)
      GG_TEST_TRACE_CHANGES="$trace" GG_TEST_CRASH_AT=2:after_apply gg sync >"$WORK/$name.out" 2>&1
      rc=$?
      [[ $rc -ne 0 ]] || { record "$name" FAIL "" "crash did not fire (rc=0)"; return; }
      detail="crash rc=$rc; "
      gg sync >"$WORK/$name.out2" 2>&1 \
        || { record "$name" FAIL "" "recovery sync failed: $(tail -3 "$WORK/$name.out2" | tr '\n' ' ')"; return; }
      ;;
    land-partial-clean)
      gg sync >"$WORK/$name.sync" 2>&1 \
        || { record "$name" FAIL "" "gg sync failed: $(tail -3 "$WORK/$name.sync" | tr '\n' ' ')"; return; }
      gg land --json >"$WORK/$name.out" 2>&1 \
        || { record "$name" FAIL "" "gg land failed: $(tail -3 "$WORK/$name.out" | tr '\n' ' ')"; return; }
      merged="$(gh pr list -R "$REPO" --state merged --limit 100 --json headRefName \
        --jq "[.[] | select(.headRefName | startswith(\"$OWNER/$stack--\"))] | length" 2>"$WORK/gh.err")" \
        || { record "$name" FAIL "" "could not count merged PRs: $merged $(gherr)"; return; }
      [[ "$merged" == 1 ]] \
        || { record "$name" FAIL "" "first gg land should merge exactly 1 PR, found $merged merged"; return; }
      GG_TEST_TRACE_CHANGES="$trace" gg land --all --clean >"$WORK/$name.out2" 2>&1 \
        || { record "$name" FAIL "" "gg land --all --clean failed: $(tail -3 "$WORK/$name.out2" | tr '\n' ' ')"; return; }
      landed=1
      ;;
    native-land)
      # Stacks integration stays on: the PRs form a GitHub native stack, whose
      # PRs only merge through the asynchronous merge endpoint.
      gg sync >"$WORK/$name.sync" 2>&1 \
        || { record "$name" FAIL "" "gg sync failed: $(tail -3 "$WORK/$name.sync" | tr '\n' ' ')"; return; }
      grep -q "GitHub stack" "$WORK/$name.sync" \
        || { record "$name" FAIL "" "sync did not create a native stack: $(tail -3 "$WORK/$name.sync" | tr '\n' ' ')"; return; }
      GG_TEST_TRACE_CHANGES="$trace" gg land --all --clean --json >"$WORK/$name.out" 2>&1 \
        || { record "$name" FAIL "" "gg land --all --clean failed: $(tail -c 600 "$WORK/$name.out" | tr '\n' ' ')"; return; }
      landed=1
      ;;
    land-clean-crash-delete)
      gg sync >"$WORK/$name.sync" 2>&1 \
        || { record "$name" FAIL "" "gg sync failed: $(tail -3 "$WORK/$name.sync" | tr '\n' ' ')"; return; }
      # Expected points of a 2-PR land --all --clean: pr_merge, pr_base,
      # git_push, pr_merge, git_delete (5th), git_delete. The trace check below
      # catches drift.
      GG_TEST_TRACE_CHANGES="$trace" GG_TEST_CRASH_AT=5:after_apply gg land --all --clean >"$WORK/$name.out" 2>&1
      rc=$?
      [[ $rc -ne 0 ]] || { record "$name" FAIL "" "crash did not fire (rc=0)"; return; }
      [[ -s "$trace" ]] || { record "$name" FAIL "" "crash did not hit git_delete (no trace); $(tail -3 "$WORK/$name.out" | tr '\n' ' ')"; return; }
      earlier="$(sed '$d' "$trace" | cut -f2 | grep -c '^git_delete$')"
      if [[ "$(tail -n 1 "$trace" | cut -f2)" != git_delete || "$earlier" != 0 ]]; then
        record "$name" FAIL "" "crash did not hit the first git_delete (trace: $(awk -F'\t' '{printf "%s:%s(%s) ", $1, $2, $3}' "$trace"))"
        return
      fi
      detail="crash rc=$rc; "
      crash_trace="$(awk -F'\t' '{printf "%s:%s(%s) ", $1, $2, $3}' "$trace")"
      rm -f "$trace"
      GG_TEST_TRACE_CHANGES="$trace" gg land --all --clean >"$WORK/$name.out2" 2>&1 \
        || { record "$name" FAIL "" "recovery gg land --all --clean failed: $(tail -3 "$WORK/$name.out2" | tr '\n' ' ')"; return; }
      detail+="crash trace: $crash_trace; "
      landed=1
      ;;
    *)
      record "$name" FAIL "" "unknown scenario"
      return
      ;;
  esac
  if [[ -f "$trace" ]]; then
    detail+="trace: $(awk -F'\t' '{printf "%s:%s(%s) ", $1, $2, $3}' "$trace")"
  fi
  if [[ $landed -eq 1 ]]; then
    res="$(check_landed "$stack")"
  else
    res="$(check_prs "$stack")"
  fi
  if [[ "$res" == pass\|* ]]; then
    record "$name" PASS "${res#pass|}" "$detail"
  else
    record "$name" FAIL "" "$detail${res}"
  fi
}

for s in "${SCENARIOS[@]}"; do
  log "scenario $s"
  run_scenario "$s"
done

echo
echo "| Scenario | Result | PRs | Detail |"
echo "| --- | --- | --- | --- |"
printf '%s\n' "${RESULTS[@]+"${RESULTS[@]}"}"
exit "$FAILED"
