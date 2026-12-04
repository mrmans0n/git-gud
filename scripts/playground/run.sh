#!/usr/bin/env bash
# Live validation of gg against the public playground repo. Not run in CI.
# Usage: scripts/playground/run.sh [--dry-run-cleanup] <scenario>...
# Scenarios: sync-basic, sync-crash
set -uo pipefail

REPO="mrmans0n/git-gud-playground"
OWNER="mrmans0n"
PREFIX="${OWNER}/phaseb-"
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
GG="$ROOT/target/debug/gg"
RUN_TS="$(date -u +%Y%m%dT%H%M%SZ)"
DRY=0
SCENARIOS=()
WORK=""
CLONE=""
declare -a RESULTS=()
FAILED=0

for arg in "$@"; do
  case "$arg" in
    --dry-run-cleanup) DRY=1 ;;
    -h | --help)
      sed -n '2,4p' "$0"
      exit 0
      ;;
    -*)
      echo "unknown option: $arg" >&2
      exit 2
      ;;
    *) SCENARIOS+=("$arg") ;;
  esac
done

if [[ $DRY -eq 0 && ${#SCENARIOS[@]} -eq 0 ]]; then
  echo "usage: $0 [--dry-run-cleanup] <scenario>..." >&2
  exit 2
fi

log() { echo "[playground] $*" >&2; }

# Timestamp embedded in a phaseb branch name (empty if the name does not match).
ts_of() {
  [[ "$1" =~ ^${PREFIX}.*-([0-9]{8}T[0-9]{6}Z)(--|$) ]] && echo "${BASH_REMATCH[1]}"
}

# cleanup <older|upto>: close open PRs and delete remote branches whose head
# matches ^mrmans0n/phaseb- and whose timestamp is older than this run
# ("older") or not newer than this run ("upto"). Only prints with --dry-run-cleanup.
cleanup() {
  local mode="$1" head ts num
  local -a stale_branches=()
  [[ -n "$CLONE" ]] || return 0
  while IFS=$'\t' read -r num head; do
    [[ "$head" == "$PREFIX"* ]] || continue
    ts="$(ts_of "$head")"
    [[ -n "$ts" ]] || continue
    if [[ "$mode" == older && ! "$ts" < "$RUN_TS" ]]; then continue; fi
    if [[ "$mode" == upto && "$ts" > "$RUN_TS" ]]; then continue; fi
    if [[ $DRY -eq 1 ]]; then
      echo "would close PR #$num ($head)"
    else
      gh pr close "$num" -R "$REPO" >/dev/null 2>&1 && log "closed PR #$num ($head)"
    fi
  done < <(gh pr list -R "$REPO" --state open --limit 200 --json number,headRefName \
    --jq '.[] | "\(.number)\t\(.headRefName)"')
  while read -r _ ref; do
    head="${ref#refs/heads/}"
    [[ "$head" == "$PREFIX"* ]] || continue
    ts="$(ts_of "$head")"
    [[ -n "$ts" ]] || continue
    if [[ "$mode" == older && ! "$ts" < "$RUN_TS" ]]; then continue; fi
    if [[ "$mode" == upto && "$ts" > "$RUN_TS" ]]; then continue; fi
    stale_branches+=("$head")
  done < <(git -C "$CLONE" ls-remote --heads origin "refs/heads/${PREFIX}*")
  for head in "${stale_branches[@]+"${stale_branches[@]}"}"; do
    if [[ $DRY -eq 1 ]]; then
      echo "would delete branch $head"
    else
      git -C "$CLONE" push -q origin --delete "$head" 2>/dev/null && log "deleted branch $head"
    fi
  done
}

# shellcheck disable=SC2329
on_exit() {
  if [[ $DRY -eq 1 ]]; then
    [[ -n "$WORK" ]] && rm -rf "$WORK"
    return 0
  fi
  cleanup upto
  [[ -n "$WORK" ]] && rm -rf "$WORK"
}
trap on_exit EXIT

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
write_config() {
  mkdir -p "$CLONE/.git/gg"
  cat >"$CLONE/.git/gg/config.json" <<JSON
{
  "schema_version": 2,
  "defaults": {
    "provider": "github",
    "base": "main",
    "branch_username": "$OWNER",
    "sync_auto_lint": false,
    "unstaged_action": "add"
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

make_stack() {
  local stack="$1" i
  gg co "$stack" >/dev/null || return 1
  for i in 1 2; do
    echo "$stack file $i" >"$CLONE/phaseb-$stack-$i.txt"
    git -C "$CLONE" add . && git -C "$CLONE" commit -q -m "phaseb $stack file $i" || return 1
  done
}

record() { # scenario status urls detail
  RESULTS+=("| $1 | $2 | $3 | $4 |")
  [[ "$2" == PASS ]] || FAILED=1
}

run_scenario() {
  local name="$1" stack="phaseb-$1-$RUN_TS" trace="$WORK/$1.trace" res detail="" rc
  write_config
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
    *)
      record "$name" FAIL "" "unknown scenario"
      return
      ;;
  esac
  if [[ -f "$trace" ]]; then
    detail+="trace: $(awk -F'\t' '{printf "%s:%s(%s) ", $1, $2, $3}' "$trace")"
  fi
  res="$(check_prs "$stack")"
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
