use crate::helpers::{
    create_test_repo, create_test_repo_with_remote, run_gg, run_git, ProcessGroupGuard,
};

use serde_json::Value;
use std::ffi::OsString;
use std::fs;
use std::io::{BufRead, BufReader, Read};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

#[cfg(unix)]
fn write_waiting_fake_gh(path: &Path) {
    fs::write(
        path,
        r#"#!/bin/sh
set -eu
second_head=$(/usr/bin/git rev-parse refs/heads/testuser/land-wait--c-2222222 2>/dev/null || printf '2222222222222222222222222222222222222222')
third_head=$(/usr/bin/git rev-parse refs/heads/testuser/land-wait--c-3333333 2>/dev/null || printf '3333333333333333333333333333333333333333')
if [ -n "${GG_FAKE_PROVIDER_EXEC_CALLS:-}" ]; then
  calls=0; [ ! -f "$GG_FAKE_PROVIDER_EXEC_CALLS" ] || calls=$(cat "$GG_FAKE_PROVIDER_EXEC_CALLS")
  calls=$((calls + 1)); echo "$calls" > "$GG_FAKE_PROVIDER_EXEC_CALLS"
  if [ -n "${GG_FAKE_PROVIDER_EXEC_FAIL:-}" ]; then
    echo "provider preflight unavailable" >&2; exit 1
  fi
fi
if [ "$1" = "--version" ]; then
  echo "gh version 2.97.0"
  exit 0
fi

if [ "$1" = "auth" ] && [ "$2" = "status" ]; then
  exit 0
fi

if [ "$1" = "pr" ] && [ "$2" = "view" ]; then
  num="${3:-41}"
  calls=0
  if [ -f "$GG_FAKE_PR_VIEW_CALLS" ]; then calls=$(cat "$GG_FAKE_PR_VIEW_CALLS"); fi
  calls=$((calls + 1))
  echo "$calls" > "$GG_FAKE_PR_VIEW_CALLS"
  if [ -f "$GG_FAKE_RETARGET_FAIL.view-fail" ]; then
    rm -f "$GG_FAKE_RETARGET_FAIL.view-fail"
    echo "error connecting to api.github.com" >&2
    exit 1
  fi
  if [ -f "$GG_FAKE_CLEAN_PROVIDER_FAIL" ] && [ -n "${GG_FAKE_PROVIDER_FAIL_NUMBER:-}" ] && [ "$num" = "$GG_FAKE_PROVIDER_FAIL_NUMBER" ] && [ -f "$GG_FAKE_RETARGET_FAIL.applied" ]; then
    echo "provider unavailable" >&2
    exit 1
  elif [ -f "$GG_FAKE_CLEAN_PROVIDER_FAIL" ] && [ -z "${GG_FAKE_PROVIDER_FAIL_NUMBER:-}" ]; then
    fail_after=$(cat "$GG_FAKE_CLEAN_PROVIDER_FAIL")
    case "$fail_after" in *[!0-9]*|'') fail_after=1 ;; esac
    if [ "$calls" -gt "$fail_after" ]; then echo "provider unavailable" >&2; exit 1; fi
  fi
  case "$*" in
    *statusCheckRollup*)
      touch "$GG_FAKE_POLLED"
      calls=0
      if [ -f "$GG_FAKE_CI_CALLS" ]; then calls=$(cat "$GG_FAKE_CI_CALLS"); fi
      calls=$((calls + 1))
      echo "$calls" > "$GG_FAKE_CI_CALLS"
      if [ -f "$GG_FAKE_REGRESS" ] && [ "$calls" -eq 3 ]; then
        echo PENDING
      elif [ -f "$GG_FAKE_READY" ]; then
        echo SUCCESS
      else
        echo PENDING
      fi
      exit 0
      ;;
    *"--jq .reviewDecision"*)
      approval=APPROVED
      if [ -f "$GG_FAKE_APPROVAL_REGRESS" ]; then
        calls=0; [ ! -f "$GG_FAKE_APPROVAL_REGRESS.calls" ] || calls=$(cat "$GG_FAKE_APPROVAL_REGRESS.calls")
        calls=$((calls + 1)); echo "$calls" > "$GG_FAKE_APPROVAL_REGRESS.calls"
        [ "$calls" -eq 1 ] || approval=REVIEW_REQUIRED
      elif [ -f "$GG_FAKE_UNAPPROVED" ]; then approval=REVIEW_REQUIRED; fi
      echo "$approval"
      exit 0
      ;;
  esac

  if [ "$num" = "42" ]; then
    if [ -f "$GG_FAKE_MERGED.42" ]; then
      state=MERGED
      base42=main
    else
      if [ -f "$GG_FAKE_CLOSED.42" ]; then state=CLOSED; else state=OPEN; fi
      if [ -f "$GG_FAKE_RETARGET_FAIL.applied" ]; then base42=main; else base42=testuser/land-wait--c-1111111; fi
    fi
    source42=testuser/land-wait--c-2222222
    head42=$second_head
    full42=0; [ ! -f "$GG_FAKE_PR_VIEW_CALLS.full42" ] || full42=$(cat "$GG_FAKE_PR_VIEW_CALLS.full42")
    full42=$((full42 + 1)); echo "$full42" > "$GG_FAKE_PR_VIEW_CALLS.full42"
    if [ "${GG_FAKE_RACE_PR:-}" = "42" ] && [ -n "${GG_FAKE_RACE_AFTER_FULL_VIEWS:-}" ] && [ "$full42" -gt "$GG_FAKE_RACE_AFTER_FULL_VIEWS" ]; then
      case "${GG_FAKE_RACE:-}" in
        head) head42=9999999999999999999999999999999999999999 ;;
        source) source42=testuser/other-stack--c-2222222 ;;
        target) base42=release ;;
      esac
    fi
    printf '{"number":42,"title":"Second entry","state":"%s","url":"https://github.com/test/repo/pull/42","headRefName":"%s","baseRefName":"%s","headRefOid":"%s","isDraft":false,"mergeable":"MERGEABLE","reviews":[],"reviewDecision":"APPROVED"}\n' "$state" "$source42" "$base42" "$head42"
    exit 0
  fi

  if [ "$num" = "43" ]; then
    if [ -f "$GG_FAKE_MERGED.43" ]; then state=MERGED; else state=OPEN; fi
    if [ -f "$GG_FAKE_RETARGET_FAIL.applied" ]; then base43=main; else base43=testuser/land-wait--c-2222222; fi
    printf '{"number":43,"title":"Third entry","state":"%s","url":"https://github.com/test/repo/pull/43","headRefName":"testuser/land-wait--c-3333333","baseRefName":"%s","headRefOid":"%s","isDraft":false,"mergeable":"MERGEABLE","reviews":[],"reviewDecision":"APPROVED"}\n' "$state" "$base43" "$third_head"
    exit 0
  fi

  if [ -f "$GG_FAKE_CLOSED" ]; then state=CLOSED; elif [ -f "$GG_FAKE_MERGED" ] || { [ -f "$GG_FAKE_FIRST_TERMINAL_AFTER_REFRESH" ] && [ "$calls" -gt 9 ]; }; then state=MERGED; else state=OPEN; fi
  if [ -f "$GG_FAKE_DRAFT" ]; then draft=true; else draft=false; fi
  head41=${GG_FAKE_DIRECT_HEAD_SHA:-1111111111111111111111111111111111111111}
  source41=testuser/land-wait--c-1111111
  full41=0; [ ! -f "$GG_FAKE_PR_VIEW_CALLS.full41" ] || full41=$(cat "$GG_FAKE_PR_VIEW_CALLS.full41")
  full41=$((full41 + 1)); echo "$full41" > "$GG_FAKE_PR_VIEW_CALLS.full41"
  if [ "${GG_FAKE_RACE_PR:-41}" = "41" ] && [ -n "${GG_FAKE_RACE_AFTER_FULL_VIEWS:-}" ] && [ "$full41" -gt "$GG_FAKE_RACE_AFTER_FULL_VIEWS" ]; then
    case "${GG_FAKE_RACE:-}" in
      head) head41=9999999999999999999999999999999999999999 ;;
      source) source41=testuser/other-stack--c-1111111 ;;
      target) base41=release ;;
    esac
  fi
  printf '{"number":41,"title":"Land entry","state":"%s","url":"https://github.com/test/repo/pull/41","headRefName":"%s","baseRefName":"%s","headRefOid":"%s","isDraft":%s,"mergeable":"MERGEABLE","reviews":[],"reviewDecision":"APPROVED"}\n' "$state" "$source41" "${base41:-main}" "$head41" "$draft"
  exit 0
fi

if [ "$1" = "pr" ] && [ "$2" = "merge" ]; then
  printf '%s\n' "$*" >> "$(dirname "$GG_FAKE_MERGED")/merge-requests"
  case "$* " in
    *"--match-head-commit ${GG_FAKE_DIRECT_HEAD_SHA:-1111111111111111111111111111111111111111} "*|*"--match-head-commit $second_head "*|*"--match-head-commit $third_head "*) ;;
    *) echo "merge request is not bound to the validated head: $*" >&2; exit 1 ;;
  esac
  merge_mode=ok
  if [ -f "$GG_FAKE_LANDING_REQUEST_FAIL" ]; then merge_mode=$(cat "$GG_FAKE_LANDING_REQUEST_FAIL"); fi
  if [ "$merge_mode" = "block-success" ]; then
    touch "$GG_FAKE_LANDING_REQUEST_FAIL.started"
    wait_count=0
    while [ ! -f "$GG_FAKE_LANDING_REQUEST_FAIL.release" ] && [ "$wait_count" -lt 400 ]; do
      sleep 0.05; wait_count=$((wait_count + 1))
    done
  fi
  case "$merge_mode" in
    success-finalization-fail|fail-finalization-fail)
      for record in .git/gg/operations/*.json; do
        if [ -f "$record" ] && grep -q '"status": "pending"' "$record"; then mkdir "$record.tmp"; break; fi
      done
      ;;
  esac
  if [ "$merge_mode" = "fail" ] || [ "$merge_mode" = "fail-finalization-fail" ]; then
    echo "landing request failed" >&2
    exit 1
  fi
  if [ "$merge_mode" = "rejected" ]; then
    echo 'GraphQL: Required status check "ci" is expected. (mergePullRequest)' >&2
    exit 1
  fi
  touch "$GG_FAKE_MERGED"
  [ -z "${GG_FAKE_MERGE_HOOK:-}" ] || sh "$GG_FAKE_MERGE_HOOK"
  if [ "$merge_mode" = "applied-response-fail" ]; then
    echo "connection lost after merge" >&2
    exit 1
  fi
  if [ -n "${GG_FAKE_EFFECT_SAVE_BLOCK:-}" ]; then
    for record in .git/gg/operations/*.json; do
      if [ -f "$record" ] && grep -q '"status": "pending"' "$record"; then
        mkdir "$record.tmp"
        printf '%s\n' "$record.tmp" > "$GG_FAKE_EFFECT_SAVE_BLOCK"
        break
      fi
    done
  fi
  exit 0
fi

if [ "$1" = "pr" ] && [ "$2" = "edit" ]; then
  [ -z "${GG_FAKE_EDIT_HOOK:-}" ] || sh "$GG_FAKE_EDIT_HOOK"
  if [ -n "${GG_FAKE_EFFECT_SAVE_BLOCK:-}" ] && [ -f "$GG_FAKE_EFFECT_SAVE_BLOCK" ]; then
    rmdir "$(cat "$GG_FAKE_EFFECT_SAVE_BLOCK")"
    touch "$GG_FAKE_EFFECT_SAVE_BLOCK.released"
  fi
  printf '%s\n' "$*" >> "$GG_FAKE_RETARGET_FAIL.edits"
  retarget_mode=ok
  [ ! -f "$GG_FAKE_RETARGET_FAIL" ] || retarget_mode=$(cat "$GG_FAKE_RETARGET_FAIL")
  case "$retarget_mode" in
    fail)
      echo "retarget failed" >&2
      exit 1
      ;;
    applied-fail)
      touch "$GG_FAKE_RETARGET_FAIL.applied"
      echo "connection lost after retarget" >&2
      exit 1
      ;;
    applied-fail-unreadable)
      touch "$GG_FAKE_RETARGET_FAIL.applied"
      touch "$GG_FAKE_RETARGET_FAIL.view-fail"
      echo "connection lost after retarget" >&2
      exit 1
      ;;
    rejected)
      echo 'GraphQL: Base branch was modified. Review and try again. (updatePullRequest)' >&2
      exit 1
      ;;
    hang-after-apply)
      touch "$GG_FAKE_RETARGET_FAIL.applied"
      touch "$GG_FAKE_RETARGET_FAIL.started"
      wait_count=0
      while [ "$wait_count" -lt 600 ]; do sleep 0.05; wait_count=$((wait_count + 1)); done
      exit 1
      ;;
  esac
  touch "$GG_FAKE_RETARGET_FAIL.applied"
  exit 0
fi

# Clean asks whether open reviews still target an entry branch before deleting
# it; answer "none" so a cleanup that does run can finish and be observed.
[ "$1 $2" != "pr list" ] || exit 0
echo "unexpected gh invocation: $*" >&2
exit 1
"#,
    )
    .expect("write fake gh");
    let mut permissions = fs::metadata(path).expect("stat fake gh").permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(path, permissions).expect("make fake gh executable");
}

#[cfg(unix)]
fn write_fake_land_glab(path: &Path) {
    fs::write(
        path,
        r#"#!/bin/sh
set -eu
second_head=$(/usr/bin/git rev-parse refs/heads/testuser/land-wait--c-2222222 2>/dev/null || printf '2222222222222222222222222222222222222222')

if [ -f "$GG_FAKE_MERGE_SETTINGS_FAIL" ] && [ "$(cat "$GG_FAKE_MERGE_SETTINGS_FAIL")" = "forbid-all" ]; then touch "$GG_FAKE_MERGE_SETTINGS_FAIL.accessed"; printf '%s\n' "$*" >> "$GG_FAKE_MERGE_SETTINGS_FAIL.invocations"; exit 1; fi

if [ "$1" = "--version" ]; then
  echo "glab version 1.0.0"
  exit 0
fi

# MR pipeline status; with auto-merge the MR joins the train only once it passes.
ci=success
if [ -f "$GG_FAKE_GLAB_CI" ]; then ci=$(cat "$GG_FAKE_GLAB_CI"); fi
retarget_pipeline=
if [ -f "$GG_FAKE_RETARGET_PIPELINE" ]; then retarget_pipeline=$(cat "$GG_FAKE_RETARGET_PIPELINE"); fi
raw_api=false

if [ "$1" = "auth" ] && [ "$2" = "status" ]; then
  if [ -f "$GG_FAKE_AUTH_NETWORK_FAIL" ]; then
    echo "Could not resolve host: gitlab.com" >&2
    exit 1
  fi
  exit 0
fi

if [ "$1" = "api" ] && [ "$2" = "projects/:id" ]; then
  if [ -f "$GG_FAKE_MERGE_SETTINGS_FAIL" ]; then
    merge_settings_mode=$(cat "$GG_FAKE_MERGE_SETTINGS_FAIL")
    if [ "$merge_settings_mode" = "invalid" ]; then
      echo "not json"
      exit 0
    fi
    if [ "$merge_settings_mode" = "missing" ]; then
      echo '{"merge_trains_enabled":false}'
      exit 0
    fi
    echo "project settings unavailable" >&2
    exit 1
  fi
  if [ -f "$GG_FAKE_MERGE_TRAINS" ]; then trains=true; else trains=false; fi
  squash_option=default_off
  if [ -f "$GG_FAKE_SQUASH_OPTION" ]; then squash_option=$(cat "$GG_FAKE_SQUASH_OPTION"); fi
  printf '{"merge_trains_enabled":%s,"squash_option":"%s"}\n' "$trains" "$squash_option"
  exit 0
fi

if [ "$1" = "api" ] && [ "$2" = "--method" ] && [ "$3" = "PUT" ] && [ "$4" = "projects/:id/merge_requests/41" ]; then
  printf '%s\n' "$*" > "$GG_FAKE_SQUASH_DISABLED"
  printf 'attempt\n' >> "$GG_FAKE_SQUASH_DISABLED.attempts"
  squash_mode=ok
  if [ -f "$GG_FAKE_LANDING_REQUEST_FAIL" ]; then squash_mode=$(cat "$GG_FAKE_LANDING_REQUEST_FAIL"); fi
  if [ "$squash_mode" = "squash-unapplied-response-fail" ]; then
    echo "connection lost before squash update" >&2
    exit 1
  fi
  if [ "$squash_mode" = "squash-forbidden" ]; then
    echo 'glab: 403 Forbidden: {"message":"403 Forbidden"}' >&2
    exit 1
  fi
  if [ "$squash_mode" = "squash-block-success" ]; then
    touch "$GG_FAKE_LANDING_REQUEST_FAIL.started"
    wait_count=0
    while [ ! -f "$GG_FAKE_LANDING_REQUEST_FAIL.release" ] && [ "$wait_count" -lt 400 ]; do
      sleep 0.05; wait_count=$((wait_count + 1))
    done
    [ -f "$GG_FAKE_LANDING_REQUEST_FAIL.release" ] || exit 1
  fi
  rm -f "$GG_FAKE_MR_SQUASH"
  if [ "$squash_mode" = "squash-response-fail" ]; then
    echo "connection lost after squash update" >&2
    exit 1
  fi
  printf '{"iid":41,"source_project_id":7,"target_project_id":7,"state":"opened","source_branch":"testuser/land-wait--c-1111111","target_branch":"main","sha":"%s","draft":false,"work_in_progress":false,"squash":false}\n' "${GG_FAKE_DIRECT_HEAD_SHA:-1111111111111111111111111111111111111111}"
  exit 0
fi

if [ "$1" = "api" ] && [ "$2" = "-X" ] && [ "$3" = "POST" ] && [ "$4" = "projects/7/merge_requests/42/pipelines" ]; then
  printf 'attempt\n' >> "$GG_FAKE_RETARGET_PIPELINE.attempts"
  if [ "$retarget_pipeline" = "rejected" ]; then
    echo "Pipeline filtered out by workflow rules" >&2
    exit 1
  fi
  if [ "$retarget_pipeline" = "applied-response-block-fail" ]; then
    touch "$GG_FAKE_RETARGET_PIPELINE.started"
    touch "$GG_FAKE_LANDING_REQUEST_FAIL.started"
    wait_count=0
    while [ ! -f "$GG_FAKE_LANDING_REQUEST_FAIL.release" ] && [ "$wait_count" -lt 400 ]; do
      sleep 0.05
      wait_count=$((wait_count + 1))
    done
    if [ ! -f "$GG_FAKE_LANDING_REQUEST_FAIL.release" ]; then
      echo "timed out waiting to release pipeline response" >&2
      exit 1
    fi
    echo "connection lost after pipeline creation" >&2
    exit 1
  fi
  if [ "$retarget_pipeline" = "applied-response-block-success" ]; then
    touch "$GG_FAKE_RETARGET_PIPELINE.started"
    wait_count=0
    while [ ! -f "$GG_FAKE_LANDING_REQUEST_FAIL.release" ] && [ "$wait_count" -lt 400 ]; do
      sleep 0.05
      wait_count=$((wait_count + 1))
    done
    [ -f "$GG_FAKE_LANDING_REQUEST_FAIL.release" ] || exit 1
    echo '{"id":4242,"sha":"merge-result","ref":"refs/merge-requests/42/merge","status":"pending"}'
    exit 0
  fi
  if [ "$retarget_pipeline" = "applied-response-fail" ]; then
    touch "$GG_FAKE_RETARGET_PIPELINE.started"
    echo "connection lost after pipeline creation" >&2
    exit 1
  fi
  if { [ "$retarget_pipeline" != "missing" ] && [ "$retarget_pipeline" != "missing-after-pipeline" ] && [ "$retarget_pipeline" != "missing-draft" ] && [ "$retarget_pipeline" != "missing-work-in-progress" ]; } || [ ! -f "$GG_FAKE_MERGED" ] || [ -f "$GG_FAKE_RETARGET_PIPELINE.started" ]; then
    echo "unexpected pipeline creation" >&2
    exit 1
  fi
  touch "$GG_FAKE_RETARGET_PIPELINE.started"
  echo '{"id":4242,"sha":"merge-result","ref":"refs/merge-requests/42/merge","status":"pending"}'
  exit 0
fi

# A direct merge: `glab mr merge`, or the merge API without auto-merge.
direct_merge=
merge_num=
if [ "$1" = "mr" ] && [ "$2" = "merge" ]; then direct_merge=cli; merge_num=$3; fi
if [ "$1" = "api" ] && [ "$2" = "--method" ] && [ "$3" = "PUT" ]; then
  case "$4" in
    projects/:id/merge_requests/*/merge)
      case "$*" in
        *merge_when_pipeline_succeeds=true*) ;;
        *) direct_merge=api; merge_num=${4#projects/:id/merge_requests/}; merge_num=${merge_num%/merge} ;;
      esac
      ;;
  esac
fi
if [ -n "$direct_merge" ]; then
  landing_request_mode=ok
  if [ -f "$GG_FAKE_LANDING_REQUEST_FAIL" ]; then
    landing_request_mode=$(cat "$GG_FAKE_LANDING_REQUEST_FAIL")
  fi
  if [ "$landing_request_mode" = "block-fail" ] || [ "$landing_request_mode" = "block-success" ]; then
    touch "$GG_FAKE_LANDING_REQUEST_FAIL.started"
    wait_count=0
    while [ ! -f "$GG_FAKE_LANDING_REQUEST_FAIL.release" ] && [ "$wait_count" -lt 400 ]; do
      sleep 0.05
      wait_count=$((wait_count + 1))
    done
    if [ ! -f "$GG_FAKE_LANDING_REQUEST_FAIL.release" ]; then
      echo "timed out waiting to release landing request" >&2
      exit 1
    fi
  fi
  case "$landing_request_mode" in
    success-finalization-fail|fail-finalization-fail)
      for record in .git/gg/operations/*.json; do
        if [ -f "$record" ] && grep -q '"status": "pending"' "$record"; then mkdir "$record.tmp"; break; fi
      done
      ;;
  esac
  if [ "$landing_request_mode" = "block-fail" ] || [ "$landing_request_mode" = "fail" ] || [ "$landing_request_mode" = "fail-finalization-fail" ]; then
    echo "landing request failed" >&2
    exit 1
  fi
  # The request log names the MR as its own word (see `direct_merge_requests_for`).
  printf '%s %s\n' "$merge_num" "$*" >> "$GG_FAKE_MERGED.glab-merges"
  if [ "$direct_merge" = "cli" ]; then
    # Like glab's `mr merge` (mr_merge.go): auto-merge is on by default when
    # the MR has a pipeline. A failed or canceled one is refused; any other
    # pipeline that has not passed leaves the MR open and queued, exit 0.
    case "$ci" in
      failed|canceled)
        echo "Pipeline status: $ci" >&2
        echo "Cannot perform merge action" >&2
        exit 1
        ;;
      success) ;;
      *)
        printf 'projects/:id/merge_requests/%s/merge merge_when_pipeline_succeeds=true\n' "$merge_num" > "$GG_FAKE_QUEUED"
        echo "Auto-merge enabled"
        exit 0
        ;;
    esac
  else
    # GitLab merges at once, unless the project requires a passing pipeline.
    if [ -f "$GG_FAKE_PIPELINE_MUST_SUCCEED" ] && [ "$ci" != success ]; then
      echo 'glab: 405 Method Not Allowed: {"message":"405 Method Not Allowed"}' >&2
      exit 1
    fi
    if [ "$landing_request_mode" = "not-acceptable-once" ] && [ ! -f "$GG_FAKE_LANDING_REQUEST_FAIL.not-acceptable" ]; then
      touch "$GG_FAKE_LANDING_REQUEST_FAIL.not-acceptable"
      echo 'glab: 406 Not Acceptable: {"message":"Branch cannot be merged"}' >&2
      exit 1
    fi
    if [ "$landing_request_mode" = "accepted-not-merged" ]; then
      printf '{"iid":%s,"state":"opened","merge_when_pipeline_succeeds":false,"detailed_merge_status":"checking"}\n' "$merge_num"
      exit 0
    fi
  fi
  touch "$GG_FAKE_MERGED"
  touch "$GG_FAKE_MERGED.glab"
  if [ "$landing_request_mode" = "applied-response-fail" ]; then
    echo "connection lost after merge" >&2
    exit 1
  fi
  if [ "$direct_merge" = "api" ]; then
    printf '{"iid":%s,"state":"merged","merge_when_pipeline_succeeds":false}\n' "$merge_num"
  fi
  exit 0
fi

is_landing_request=false
if [ "$1" = "api" ] && [ "$2" = "-X" ] && [ "$3" = "POST" ]; then
  is_landing_request=true
fi
if [ "$1" = "api" ] && [ "$2" = "--method" ] && [ "$3" = "PUT" ] && [ "$4" = "projects/:id/merge_requests/41/merge" ]; then
  is_landing_request=true
fi
if [ "$is_landing_request" = "true" ]; then
  printf '%s\n' "$*" >> "$GG_FAKE_MERGED.landing-requests"
  case "$*" in
    *merge_when_pipeline_succeeds=true*) printf 'attempt\n' >> "$GG_FAKE_QUEUED.attempts" ;;
  esac
  if [ -n "$retarget_pipeline" ]; then
    case "$4" in
      projects/:id/merge_trains/merge_requests/41)
        merge=$(git commit-tree 'HEAD~1^{tree}' -p HEAD~2 -p HEAD~1 -m 'Merge MR !41')
        git push --quiet "$(git remote get-url origin)" "$merge:refs/heads/main"
        touch "$GG_FAKE_MERGED"
        ;;
      projects/:id/merge_trains/merge_requests/42)
        if [ "$retarget_pipeline" != "running" ] && [ ! -f "$GG_FAKE_RETARGET_PIPELINE.started" ] && [ ! -f "$GG_FAKE_RETARGET_PIPELINE.attempts" ]; then
          echo "MR !42 still needs a pipeline for the new target" >&2
          exit 1
        fi
        ;;
    esac
  fi
  landing_request_mode=ok
  if [ -f "$GG_FAKE_LANDING_REQUEST_FAIL" ]; then
    landing_request_mode=$(cat "$GG_FAKE_LANDING_REQUEST_FAIL")
  fi
  if [ -f "$GG_FAKE_AUTO_MERGE_DROPPED" ]; then
    printf 'attempt\n' >> "$GG_FAKE_LANDING_REQUEST_FAIL.attempts"
    if [ "$landing_request_mode" = "requeue-head-race" ]; then
      printf 'post:3333333333333333333333333333333333333333\n' >> "$GG_FAKE_LANDING_REQUEST_FAIL.order"
    fi
  fi
  if [ "$landing_request_mode" = "block-fail" ] || [ "$landing_request_mode" = "block-success" ] || { { [ "$landing_request_mode" = "block-requeue-success" ] || [ "$landing_request_mode" = "block-requeue-fail" ]; } && [ -f "$GG_FAKE_AUTO_MERGE_DROPPED" ]; } || { [ "$landing_request_mode" = "block-second-fail" ] && [ "$4" = "projects/:id/merge_trains/merge_requests/42" ]; } || { [ "$landing_request_mode" = "block-second-success" ] && [ "$4" = "projects/:id/merge_trains/merge_requests/42" ]; }; then
    touch "$GG_FAKE_LANDING_REQUEST_FAIL.started"
    wait_count=0
    while [ ! -f "$GG_FAKE_LANDING_REQUEST_FAIL.release" ] && [ "$wait_count" -lt 400 ]; do
      sleep 0.05
      wait_count=$((wait_count + 1))
    done
    if [ ! -f "$GG_FAKE_LANDING_REQUEST_FAIL.release" ]; then
      echo "timed out waiting to release landing request" >&2
      exit 1
    fi
  fi
  if [ -f "$GG_FAKE_AUTO_MERGE_DROPPED" ]; then
    case "$landing_request_mode" in
      requeue-success-finalization-fail|requeue-fail-finalization-fail)
        for record in .git/gg/operations/*.json; do
          if [ -f "$record" ] && grep -q 'gitlab:requeue_merge_train' "$record"; then mkdir "$record.tmp"; break; fi
        done
        ;;
      requeue-success-marker-clear-fail) mkdir .git/gg/config.tmp ;;
    esac
  else
    case "$landing_request_mode" in
      success-finalization-fail|fail-finalization-fail)
        for record in .git/gg/operations/*.json; do
          if [ -f "$record" ] && grep -q '"status": "pending"' "$record"; then mkdir "$record.tmp"; break; fi
        done
        ;;
      success-marker-clear-fail) mkdir .git/gg/config.tmp ;;
    esac
    if [ "$landing_request_mode" = "fail-finalization-fail" ]; then
      echo "landing request failed" >&2
      exit 1
    fi
  fi
  if [ "$landing_request_mode" = "block-fail" ] || { { [ "$landing_request_mode" = "block-requeue-fail" ] || [ "$landing_request_mode" = "requeue-fail-finalization-fail" ]; } && [ -f "$GG_FAKE_AUTO_MERGE_DROPPED" ]; } || { [ "$landing_request_mode" = "block-second-fail" ] && [ "$4" = "projects/:id/merge_trains/merge_requests/42" ]; }; then
    echo "landing request failed" >&2
    exit 1
  fi
  if [ "$landing_request_mode" = "fail-second" ] && [ "$4" = "projects/:id/merge_trains/merge_requests/42" ]; then
    echo "second landing request failed" >&2
    exit 1
  fi
  if [ "$landing_request_mode" = "fail" ]; then
    echo "landing request failed" >&2
    exit 1
  fi
  if [ "$landing_request_mode" = "rejected" ]; then
    printf 'attempt\n' >> "$GG_FAKE_LANDING_REQUEST_FAIL.attempts"
    echo 'glab: 422 Unprocessable Entity: {"message":"Merge request cannot be added to the merge train"}' >&2
    exit 1
  fi
  if [ "$landing_request_mode" = "already-auto-merge" ]; then echo "409 already set to Auto-Merge" >&2; exit 1; fi
  if [ "$landing_request_mode" = "auto-merge-applied-response-fail" ]; then
    printf 'attempt\n' >> "$GG_FAKE_LANDING_REQUEST_FAIL.attempts"
    printf '%s\n' "$*" > "$GG_FAKE_QUEUED"
    echo "connection lost after enabling auto-merge" >&2
    exit 1
  fi
  if [ "$landing_request_mode" = "merge-train-applied-response-fail" ]; then
    printf 'attempt\n' >> "$GG_FAKE_QUEUED.attempts"
    printf '%s\n' "$*" > "$GG_FAKE_QUEUED"
    # The POST was applied: the MR is on the train like any queued one.
    if [ "$4" = "projects/:id/merge_trains/merge_requests/42" ]; then touch "$GG_FAKE_QUEUED.second-queued"; fi
    echo "connection lost after adding MR to merge train" >&2
    exit 1
  fi
  if [ "$landing_request_mode" = "requeue-merge" ] && [ -f "$GG_FAKE_AUTO_MERGE_DROPPED" ]; then touch "$GG_FAKE_MERGED"; fi
  if [ "$landing_request_mode" = "requeue-head-race" ] && [ "$(wc -l < "$GG_FAKE_LANDING_REQUEST_FAIL.attempts")" -ge 2 ]; then touch "$GG_FAKE_MERGED"; fi
  if [ -f "$GG_FAKE_AUTO_MERGE_DROPPED" ]; then
    printf '%s\n' "$*" > "$GG_FAKE_REQUEUED"
    if [ "$landing_request_mode" != "requeue-head-race" ] || [ "$(wc -l < "$GG_FAKE_LANDING_REQUEST_FAIL.attempts")" -ge 2 ]; then
      rm -f "$GG_FAKE_AUTO_MERGE_DROPPED"
    fi
  fi
  printf '%s\n' "$*" > "$GG_FAKE_QUEUED"
  if [ "$4" = "projects/:id/merge_trains/merge_requests/42" ]; then touch "$GG_FAKE_QUEUED.second-queued"; fi
  exit 0
fi

if [ "$1" = "api" ]; then
  if [ "$2" = "projects/:id/merge_requests/42" ] && [ "$retarget_pipeline" = "lookup-fail" ]; then
    echo "MR lookup failed" >&2
    exit 1
  fi
  case "$2" in
    projects/:id/merge_requests/*/approvals)
      approved=true
      if [ -f "$GG_FAKE_APPROVAL_REGRESS" ]; then
        approval_mode=$(cat "$GG_FAKE_APPROVAL_REGRESS")
        if [ "$approval_mode" = "fail-squash-segment" ]; then
          if [ -f "$GG_FAKE_APPROVAL_REGRESS.forbid" ]; then touch "$GG_FAKE_APPROVAL_REGRESS.failed"; echo "approval lookup failed" >&2; exit 1; fi
          for record in .git/gg/operations/*.json; do
            if [ -f "$record" ] && grep -q 'gitlab:squash_disable' "$record" && grep -q '"status": "pending"' "$record"; then
              touch "$GG_FAKE_APPROVAL_REGRESS.failed"; echo "approval lookup failed" >&2; exit 1
            fi
          done
        elif [ "$approval_mode" = "after-validation" ]; then
          reads=0; [ ! -f "$GG_FAKE_APPROVAL_REGRESS.raw-reads" ] || reads=$(cat "$GG_FAKE_APPROVAL_REGRESS.raw-reads")
          printf 'approval:%s\n' "$reads" >> "$GG_FAKE_APPROVAL_REGRESS.order"
          [ "$reads" -lt 3 ] || approved=false
        elif [ "$approval_mode" = "after-requeue-validation" ]; then
          if [ -f "$GG_FAKE_AUTO_MERGE_DROPPED" ]; then
            reads=0; [ ! -f "$GG_FAKE_APPROVAL_REGRESS.raw-reads" ] || reads=$(cat "$GG_FAKE_APPROVAL_REGRESS.raw-reads")
            printf 'approval:%s\n' "$reads" >> "$GG_FAKE_APPROVAL_REGRESS.order"; [ ! -f "$GG_FAKE_APPROVAL_REGRESS.requeue-validated" ] || approved=false
          fi
        elif [ "$approval_mode" = "pipeline-operation" ]; then
          grep -q 'gitlab:pipeline_start' .git/gg/operations/*.json 2>/dev/null && approved=false
        else
          calls=0; [ ! -f "$GG_FAKE_APPROVAL_REGRESS.calls" ] || calls=$(cat "$GG_FAKE_APPROVAL_REGRESS.calls")
          calls=$((calls + 1)); echo "$calls" > "$GG_FAKE_APPROVAL_REGRESS.calls"
          [ "$calls" -le "$approval_mode" ] || approved=false
        fi
      elif [ -f "$GG_FAKE_UNAPPROVED" ]; then approved=false; fi
      if [ -f "$GG_FAKE_READINESS_POLL.enabled" ]; then touch "$GG_FAKE_READINESS_POLL.armed"; fi
      printf '{"approved":%s}\n' "$approved"
      exit 0
      ;;
    projects/:id/merge_trains/merge_requests/*)
      train_mr="${2##*/}"
      if [ -f "$GG_FAKE_TRAIN_MERGED" ] && [ "$train_mr" = "41" ]; then
        train_merged_mode=$(cat "$GG_FAKE_TRAIN_MERGED")
        if [ "$train_merged_mode" = "block" ]; then
          touch "$GG_FAKE_TRAIN_MERGED.started"
          wait_count=0
          while [ ! -f "$GG_FAKE_TRAIN_MERGED.release" ] && [ "$wait_count" -lt 400 ]; do
            sleep 0.05
            wait_count=$((wait_count + 1))
          done
          if [ ! -f "$GG_FAKE_TRAIN_MERGED.release" ]; then
            echo "timed out waiting to release merge-train status" >&2
            exit 1
          fi
        fi
        touch "$GG_FAKE_MERGED"
        printf '{"merge_request":{"iid":%s},"status":"merged","pipeline":{"status":"success"}}\n' "$train_mr"
        exit 0
      fi
      if [ -f "$GG_FAKE_MERGED" ] && { [ "$train_mr" = "41" ] || { [ -f "$GG_FAKE_QUEUED" ] && grep -q "merge_requests/$train_mr" "$GG_FAKE_QUEUED"; }; }; then
        printf '{"merge_request":{"iid":%s},"status":"merged","pipeline":{"status":"success"}}\n' "$train_mr"
        exit 0
      fi
      if [ -f "$GG_FAKE_QUEUED" ] && grep -q "merge_requests/$train_mr" "$GG_FAKE_QUEUED" && [ "$ci" = success ]; then
        touch "$GG_FAKE_POLLED"
        printf '{"merge_request":{"iid":%s},"status":"fresh","pipeline":{"status":"success"}}\n' "$train_mr"
        exit 0
      fi
      echo "404 Not Found" >&2
      exit 1
      ;;
    projects/:id/merge_trains/*scope=active*)
      if [ ! -f "$GG_FAKE_QUEUED" ] || [ "$ci" != success ]; then
        echo '[]'
        exit 0
      fi
      touch "$GG_FAKE_POLLED"
      if [ -f "$GG_FAKE_MERGED" ] || [ -f "$GG_FAKE_TRAIN_MERGED" ]; then
        echo '[]'
      else
        echo '[{"merge_request":{"iid":41},"status":"fresh","pipeline":{"status":"success"}}]'
      fi
      exit 0
      ;;
    projects/:id/merge_trains/*scope=complete*)
      if [ -f "$GG_FAKE_MERGED" ] || [ -f "$GG_FAKE_TRAIN_MERGED" ]; then
        echo '[{"merge_request":{"iid":41},"status":"merged","pipeline":{"status":"success"}}]'
      else
        echo '[]'
      fi
      exit 0
      ;;
    projects/:id/merge_requests/41|projects/:id/merge_requests/42)
      raw_api=true
      set -- mr view "${2##*/}" --output json
      ;;
  esac
fi

if [ "$1" = "mr" ] && [ "$2" = "view" ]; then
  num="${3:-41}"
  if [ "$raw_api" = "false" ] && [ -f "$GG_FAKE_READINESS_POLL.enabled" ]; then
    readiness_views=0; [ ! -f "$GG_FAKE_READINESS_POLL.view-calls" ] || readiness_views=$(cat "$GG_FAKE_READINESS_POLL.view-calls")
    readiness_views=$((readiness_views + 1)); echo "$readiness_views" > "$GG_FAKE_READINESS_POLL.view-calls"
    if [ -f "$GG_FAKE_READINESS_POLL.armed" ] && [ ! -f "$GG_FAKE_READINESS_POLL" ]; then
      touch "$GG_FAKE_READINESS_POLL"
      wait_count=0
      while [ ! -f "$GG_FAKE_READINESS_POLL.release" ] && [ "$wait_count" -lt 400 ]; do sleep 0.05; wait_count=$((wait_count + 1)); done
      [ -f "$GG_FAKE_READINESS_POLL.release" ] || { echo "timed out waiting to release readiness poll" >&2; exit 1; }
      ci=$(cat "$GG_FAKE_GLAB_CI")
    fi
  fi
  target_branch=main
  detailed_merge_status=mergeable
  head_pipeline="{\"status\":\"$ci\"}"
  if [ "$num" = "42" ]; then
    state=opened
    if { [ -f "$GG_FAKE_MERGED" ] || [ -f "$GG_FAKE_TRAIN_MERGED" ]; } && [ -f "$GG_FAKE_QUEUED.second-queued" ]; then state=merged; fi
    iid=42
    title="Second entry"
    source_branch="testuser/land-wait--c-2222222"
    sha=$second_head
    if [ -f "$GG_FAKE_RETARGET_FAIL.track-base" ] && [ ! -f "$GG_FAKE_RETARGET_FAIL.applied" ]; then
      target_branch="testuser/land-wait--c-1111111"
    fi
    if [ -n "$retarget_pipeline" ]; then
      if [ ! -f "$GG_FAKE_MERGED" ]; then
        target_branch="testuser/land-wait--c-1111111"
      elif [ -f "$GG_FAKE_RETARGET_PIPELINE.started" ]; then
        head_pipeline='{"id":4242,"status":"pending"}'
      elif [ "$retarget_pipeline" = "running" ]; then
        head_pipeline='{"id":4241,"status":"running"}'
      else
        detailed_merge_status=ci_must_pass
        head_pipeline=null
      fi
    fi
  else
    if [ -f "$GG_FAKE_CLOSED" ]; then state=closed; elif [ -f "$GG_FAKE_MERGED" ]; then state=merged; else state=opened; fi
    iid=41
    title="Land entry"
    source_branch="testuser/land-wait--c-1111111"
    # A push to the source branch moves the first MR head.
    if [ -f "$GG_FAKE_HEAD_MOVED" ]; then sha=$(cat "$GG_FAKE_HEAD_MOVED"); else sha=${GG_FAKE_DIRECT_HEAD_SHA:-1111111111111111111111111111111111111111}; fi
    if [ "$(cat "$GG_FAKE_LANDING_REQUEST_FAIL" 2>/dev/null)" = "requeue-head-race" ] && [ -f "$GG_FAKE_AUTO_MERGE_DROPPED" ]; then
      # The test writes the drop marker after the head move, so re-read the head here to avoid a stale snapshot.
      if [ -f "$GG_FAKE_HEAD_MOVED" ]; then sha=$(cat "$GG_FAKE_HEAD_MOVED"); fi
      if [ "$raw_api" = "true" ] || [ -f "$GG_FAKE_LANDING_REQUEST_FAIL.attempts" ]; then sha=3333333333333333333333333333333333333333; fi
      if [ "$raw_api" = "true" ]; then
        printf 'validation:%s\n' "$sha" >> "$GG_FAKE_LANDING_REQUEST_FAIL.order"
      elif [ ! -f "$GG_FAKE_LANDING_REQUEST_FAIL.poll-$sha" ]; then
        touch "$GG_FAKE_LANDING_REQUEST_FAIL.poll-$sha"
        printf 'poll:%s\n' "$sha" >> "$GG_FAKE_LANDING_REQUEST_FAIL.order"
      fi
    fi
  fi
  if [ "$raw_api" = "true" ] && [ "$num" = "41" ] && [ -n "${GG_FAKE_RACE_AFTER_RAW_READS:-}" ]; then
    raw41=0; [ ! -f "$GG_FAKE_MERGED.raw41" ] || raw41=$(cat "$GG_FAKE_MERGED.raw41")
    raw41=$((raw41 + 1)); echo "$raw41" > "$GG_FAKE_MERGED.raw41"
    if [ "$raw41" -gt "$GG_FAKE_RACE_AFTER_RAW_READS" ]; then
      case "${GG_FAKE_RACE:-}" in
        head) sha=9999999999999999999999999999999999999999 ;;
        source) source_branch=testuser/other-stack--c-1111111 ;;
      esac
    fi
  fi
  # GitLab reports queued MRs (auto-merge or merge train) through this flag,
  # per MR.
  if [ -f "$GG_FAKE_QUEUED" ] && grep -q "merge_requests/$num" "$GG_FAKE_QUEUED" && [ ! -f "$GG_FAKE_AUTO_MERGE_DROPPED" ]; then auto=true; else auto=false; fi
  if [ "$raw_api" = "false" ] && [ "$num" = "41" ] && [ "$(cat "$GG_FAKE_APPROVAL_REGRESS" 2>/dev/null)" = "after-requeue-validation" ] && [ -f "$GG_FAKE_AUTO_MERGE_DROPPED" ] && [ ! -f "$GG_FAKE_APPROVAL_REGRESS.poll-seen" ]; then touch "$GG_FAKE_APPROVAL_REGRESS.poll-seen"; printf 'poll\n' >> "$GG_FAKE_APPROVAL_REGRESS.order"; fi
  if [ -f "$GG_FAKE_MR_SQUASH" ]; then squash=true; else squash=false; fi
  if [ "$num" = "41" ] && [ "$squash" = "false" ] && [ "$(cat "$GG_FAKE_APPROVAL_REGRESS" 2>/dev/null)" = "fail-squash-segment" ]; then
    if [ "$raw_api" = "true" ]; then
      reads=0; [ ! -f "$GG_FAKE_APPROVAL_REGRESS.raw-reads" ] || reads=$(cat "$GG_FAKE_APPROVAL_REGRESS.raw-reads")
      reads=$((reads + 1)); echo "$reads" > "$GG_FAKE_APPROVAL_REGRESS.raw-reads"; [ "$reads" -ne 2 ] || touch "$GG_FAKE_APPROVAL_REGRESS.forbid"
    else rm -f "$GG_FAKE_APPROVAL_REGRESS.forbid"; fi
  fi
  if [ "$raw_api" = "true" ] && [ "$num" = "42" ]; then
    reads=0
    if [ -f "$GG_FAKE_RETARGET_PIPELINE.reads" ]; then reads=$(cat "$GG_FAKE_RETARGET_PIPELINE.reads"); fi
    reads=$((reads + 1)); echo "$reads" > "$GG_FAKE_RETARGET_PIPELINE.reads"
    if [ "$retarget_pipeline" = "identity-change" ] && grep -Eq 'gitlab:(pipeline_start|squash_disable)' .git/gg/operations/*.json 2>/dev/null; then
      sha=3333333333333333333333333333333333333333
    fi
    if [ "$retarget_pipeline" = "recovery-order" ]; then
      for record in .git/gg/operations/*.json; do
        if [ -f "$record" ] && grep -q 'gitlab:pipeline_start' "$record" && grep -q '"status": "pending"' "$record"; then
          touch "$GG_FAKE_RETARGET_PIPELINE.early"; echo "pipeline recovery not finalized" >&2; exit 1
        fi
      done
    fi
  fi
  if [ "$raw_api" = "true" ] && [ "$num" = "41" ] && [ "$retarget_pipeline" = "identity-change" ] && grep -q 'gitlab:squash_disable' .git/gg/operations/*.json 2>/dev/null; then
    sha=3333333333333333333333333333333333333333
  fi
  if [ "$num" = "42" ] && [ "$retarget_pipeline" = "preceding-finalize-fail" ]; then
    for record in .git/gg/operations/*.json; do
      # Only the open (last) checkpoint of a pending record is unfinished.
      if [ -f "$record" ] && grep -q '"status": "pending"' "$record" && awk '/"label": /{buf=""} {buf=buf $0 "\n"} END{printf "%s", buf}' "$record" | grep -Eq 'pr_merged|land:merged_pr'; then
        touch "$GG_FAKE_RETARGET_PIPELINE.leaked"
        mkdir "$record.tmp"
        break
      fi
    done
  fi
  if [ "$raw_api" = "true" ] && [ "$retarget_pipeline" = "malformed-squash-view" ]; then
    if [ -f "$GG_FAKE_RETARGET_PIPELINE.raw-seen" ]; then
      echo 'not json'
      exit 0
    fi
    touch "$GG_FAKE_RETARGET_PIPELINE.raw-seen"
  fi
  if [ "$raw_api" = "true" ] && [ "$retarget_pipeline" = "closed-on-landing" ]; then
    state=closed
  fi
  if [ "$raw_api" = "true" ] && [ "$retarget_pipeline" = "target-mismatch-on-landing" ]; then
    target_branch=other-base
  fi
  if [ "$raw_api" = "true" ] && { [ "$retarget_pipeline" = "draft-on-landing" ] || { [ "$retarget_pipeline" = "draft-on-requeue" ] && [ -f "$GG_FAKE_AUTO_MERGE_DROPPED" ]; }; }; then
    printf '{"iid":%s,"title":"%s","state":"%s","web_url":"https://gitlab.example/test/repo/-/merge_requests/%s","source_branch":"%s","target_branch":"%s","sha":"%s","draft":true,"work_in_progress":false,"detailed_merge_status":"%s","has_conflicts":false,"squash":%s,"merge_when_pipeline_succeeds":%s,"head_pipeline":%s}\n' "$iid" "$title" "$state" "$iid" "$source_branch" "$target_branch" "$sha" "$detailed_merge_status" "$squash" "$auto" "$head_pipeline"
    exit 0
  fi
  if [ "$raw_api" = "true" ] && [ "$retarget_pipeline" = "malformed-draft-on-landing" ]; then
    printf '{"iid":%s,"title":"%s","state":"%s","web_url":"https://gitlab.example/test/repo/-/merge_requests/%s","source_branch":"%s","target_branch":"%s","sha":"%s","draft":"unknown","work_in_progress":false,"detailed_merge_status":"%s","has_conflicts":false,"squash":%s,"merge_when_pipeline_succeeds":%s,"head_pipeline":%s}\n' "$iid" "$title" "$state" "$iid" "$source_branch" "$target_branch" "$sha" "$detailed_merge_status" "$squash" "$auto" "$head_pipeline"
    exit 0
  fi
  if [ "$raw_api" = "true" ] && { [ "$retarget_pipeline" = "missing-draft-on-landing" ] || { [ "$retarget_pipeline" = "missing-after-pipeline" ] && [ -f "$GG_FAKE_RETARGET_PIPELINE.started" ]; } || { [ "$retarget_pipeline" = "missing-after-squash" ] && [ -f "$GG_FAKE_SQUASH_DISABLED" ]; }; }; then
    printf '{"iid":%s,"title":"%s","state":"%s","web_url":"https://gitlab.example/test/repo/-/merge_requests/%s","source_branch":"%s","target_branch":"%s","sha":"%s","work_in_progress":false,"detailed_merge_status":"%s","has_conflicts":false,"squash":%s,"merge_when_pipeline_succeeds":%s,"head_pipeline":%s}\n' "$iid" "$title" "$state" "$iid" "$source_branch" "$target_branch" "$sha" "$detailed_merge_status" "$squash" "$auto" "$head_pipeline"
    exit 0
  fi
  if [ "$num" = "42" ] && [ "$retarget_pipeline" = "missing-draft" ]; then
    printf '{"iid":%s,"title":"%s","state":"%s","web_url":"https://gitlab.example/test/repo/-/merge_requests/%s","source_branch":"%s","target_branch":"%s","sha":"%s","work_in_progress":false,"detailed_merge_status":"%s","has_conflicts":false,"squash":%s,"merge_when_pipeline_succeeds":%s,"head_pipeline":%s}\n' "$iid" "$title" "$state" "$iid" "$source_branch" "$target_branch" "$sha" "$detailed_merge_status" "$squash" "$auto" "$head_pipeline"
    exit 0
  fi
  if [ "$num" = "42" ] && [ "$retarget_pipeline" = "missing-work-in-progress" ]; then
    printf '{"iid":%s,"title":"%s","state":"%s","web_url":"https://gitlab.example/test/repo/-/merge_requests/%s","source_branch":"%s","target_branch":"%s","sha":"%s","draft":false,"detailed_merge_status":"%s","has_conflicts":false,"squash":%s,"merge_when_pipeline_succeeds":%s,"head_pipeline":%s}\n' "$iid" "$title" "$state" "$iid" "$source_branch" "$target_branch" "$sha" "$detailed_merge_status" "$squash" "$auto" "$head_pipeline"
    exit 0
  fi
  if [ "$raw_api" = "true" ] && [ "$num" = "41" ] && [ "$(cat "$GG_FAKE_APPROVAL_REGRESS" 2>/dev/null)" = "after-validation" ]; then
    reads=0; [ ! -f "$GG_FAKE_APPROVAL_REGRESS.raw-reads" ] || reads=$(cat "$GG_FAKE_APPROVAL_REGRESS.raw-reads")
    reads=$((reads + 1)); echo "$reads" > "$GG_FAKE_APPROVAL_REGRESS.raw-reads"
    printf 'validation:%s\n' "$reads" >> "$GG_FAKE_APPROVAL_REGRESS.order"
  elif [ "$raw_api" = "true" ] && [ "$num" = "41" ] && [ "$(cat "$GG_FAKE_APPROVAL_REGRESS" 2>/dev/null)" = "after-requeue-validation" ] && [ -f "$GG_FAKE_AUTO_MERGE_DROPPED" ]; then
    reads=0; [ ! -f "$GG_FAKE_APPROVAL_REGRESS.raw-reads" ] || reads=$(cat "$GG_FAKE_APPROVAL_REGRESS.raw-reads")
    reads=$((reads + 1)); echo "$reads" > "$GG_FAKE_APPROVAL_REGRESS.raw-reads"
    touch "$GG_FAKE_APPROVAL_REGRESS.requeue-validated"; printf 'validation:%s\n' "$reads" >> "$GG_FAKE_APPROVAL_REGRESS.order"
  fi
  if [ "$raw_api" = "false" ] && [ -f "$GG_FAKE_QUEUED" ] && [ -f "$GG_FAKE_LANDING_REQUEST_FAIL.waiter-polled.armed" ]; then
    rm -f "$GG_FAKE_LANDING_REQUEST_FAIL.waiter-polled.armed"; touch "$GG_FAKE_LANDING_REQUEST_FAIL.waiter-polled"
  fi
  # Real `glab mr view` also reports GitLab's older `pipeline` field, which can name another pipeline.
  mr_pipeline=
  if [ -f "$GG_FAKE_MR_PIPELINE" ]; then mr_pipeline=",\"pipeline\":{\"status\":\"$(cat "$GG_FAKE_MR_PIPELINE")\"}"; fi
  printf '{"iid":%s,"source_project_id":7,"target_project_id":7,"title":"%s","state":"%s","web_url":"https://gitlab.example/test/repo/-/merge_requests/%s","source_branch":"%s","target_branch":"%s","sha":"%s","draft":false,"work_in_progress":false,"detailed_merge_status":"%s","has_conflicts":false,"squash":%s,"merge_when_pipeline_succeeds":%s%s,"head_pipeline":%s}\n' "$iid" "$title" "$state" "$iid" "$source_branch" "$target_branch" "$sha" "$detailed_merge_status" "$squash" "$auto" "$mr_pipeline" "$head_pipeline"
  exit 0
fi

if [ "$1" = "mr" ] && [ "$2" = "update" ]; then
  printf '%s\n' "$*" >> "$GG_FAKE_RETARGET_FAIL.edits"
  touch "$GG_FAKE_RETARGET_FAIL.applied"
  exit 0
fi

echo "unexpected glab invocation: $*" >&2
exit 1
"#,
    )
    .expect("write fake glab");
    let mut permissions = fs::metadata(path).expect("stat fake glab").permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(path, permissions).expect("make fake glab executable");
}

#[cfg(unix)]
struct WaitingLandFixture {
    _temp_dir: tempfile::TempDir,
    repo_path: std::path::PathBuf,
    remote_path: std::path::PathBuf,
    other_worktree: std::path::PathBuf,
    path: OsString,
    polled: std::path::PathBuf,
    readiness_poll: std::path::PathBuf,
    ready: std::path::PathBuf,
    merged: std::path::PathBuf,
    closed: std::path::PathBuf,
    draft: std::path::PathBuf,
    unapproved: std::path::PathBuf,
    approval_regress: std::path::PathBuf,
    ci_calls: std::path::PathBuf,
    regress: std::path::PathBuf,
    merge_trains: std::path::PathBuf,
    train_merged: std::path::PathBuf,
    merge_settings_fail: std::path::PathBuf,
    landing_request_fail: std::path::PathBuf,
    auth_network_fail: std::path::PathBuf,
    queued: std::path::PathBuf,
    retarget_fail: std::path::PathBuf,
    clean_provider_fail: std::path::PathBuf,
    pr_view_calls: std::path::PathBuf,
    glab_ci: std::path::PathBuf,
    first_terminal_after_refresh: std::path::PathBuf,
    mr_squash: std::path::PathBuf,
    squash_disabled: std::path::PathBuf,
    squash_option: std::path::PathBuf,
    auto_merge_dropped: std::path::PathBuf,
    requeued: std::path::PathBuf,
    head_moved: std::path::PathBuf,
    test_home: std::path::PathBuf,
}

#[cfg(unix)]
impl WaitingLandFixture {
    fn new() -> Self {
        let (temp_dir, repo_path, remote_path) = create_test_repo_with_remote();
        let gg_dir = repo_path.join(".git/gg");
        fs::create_dir_all(&gg_dir).expect("create gg dir");
        fs::write(
            gg_dir.join("config.json"),
            r#"{
  "defaults": {"branch_username":"testuser","provider":"github","base":"main"},
  "stacks": {"land-wait":{"base":"main","mrs":{"c-1111111":41}}}
}"#,
        )
        .expect("write config");

        run_git(&repo_path, &["checkout", "-b", "testuser/land-wait"]);
        fs::write(repo_path.join("land.txt"), "land\n").expect("write land entry");
        run_git(&repo_path, &["add", "land.txt"]);
        run_git(
            &repo_path,
            &["commit", "-m", "Land entry\n\nGG-ID: c-1111111"],
        );

        let other_worktree = repo_path.parent().unwrap().join("other-worktree");
        let worktree_output = Command::new("git")
            .args([
                "worktree",
                "add",
                "-b",
                "testuser/other",
                other_worktree.to_str().unwrap(),
                "main",
            ])
            .current_dir(&repo_path)
            .output()
            .expect("create other worktree");
        assert!(worktree_output.status.success());

        let fake_bin = repo_path.join("fake-bin-land-wait");
        fs::create_dir_all(&fake_bin).expect("create fake bin");
        write_waiting_fake_gh(&fake_bin.join("gh"));
        let mut path = OsString::from(fake_bin.as_os_str());
        path.push(":");
        path.push(std::env::var_os("PATH").unwrap_or_default());

        let polled = repo_path.join("fake-polled");
        let readiness_poll = repo_path.join("fake-readiness-poll");
        let ready = repo_path.join("fake-ready");
        let merged = repo_path.join("fake-merged");
        let closed = repo_path.join("fake-closed");
        let draft = repo_path.join("fake-draft");
        let unapproved = repo_path.join("fake-unapproved");
        let approval_regress = repo_path.join("fake-approval-regress");
        let ci_calls = repo_path.join("fake-ci-calls");
        let regress = repo_path.join("fake-regress");
        let merge_trains = repo_path.join("fake-merge-trains");
        let train_merged = repo_path.join("fake-train-merged");
        let merge_settings_fail = repo_path.join("fake-merge-settings-fail");
        let landing_request_fail = repo_path.join("fake-landing-request-fail");
        let auth_network_fail = repo_path.join("fake-auth-network-fail");
        let queued = repo_path.join("fake-queued");
        let retarget_fail = repo_path.join("fake-retarget-fail");
        let clean_provider_fail = repo_path.join("fake-clean-provider-fail");
        let pr_view_calls = repo_path.join("fake-pr-view-calls");
        let glab_ci = repo_path.join("fake-glab-ci");
        let first_terminal_after_refresh = repo_path.join("fake-first-terminal-after-refresh");
        let mr_squash = repo_path.join("fake-mr-squash");
        let squash_disabled = repo_path.join("fake-squash-disabled");
        let squash_option = repo_path.join("fake-squash-option");
        let auto_merge_dropped = repo_path.join("fake-auto-merge-dropped");
        let requeued = repo_path.join("fake-requeued");
        let head_moved = repo_path.join("fake-head-moved");
        let test_home = repo_path.join(".test-home");
        fs::create_dir_all(&test_home).expect("create test home");

        Self {
            _temp_dir: temp_dir,
            repo_path,
            remote_path,
            other_worktree,
            path,
            polled,
            readiness_poll,
            ready,
            merged,
            closed,
            draft,
            unapproved,
            approval_regress,
            ci_calls,
            regress,
            merge_trains,
            train_merged,
            merge_settings_fail,
            landing_request_fail,
            auth_network_fail,
            queued,
            retarget_fail,
            clean_provider_fail,
            pr_view_calls,
            glab_ci,
            first_terminal_after_refresh,
            mr_squash,
            squash_disabled,
            squash_option,
            auto_merge_dropped,
            requeued,
            head_moved,
            test_home,
        }
    }

    fn start_land(&self) -> std::process::Child {
        self.start_land_with_args(&["land", "--all", "--wait", "--no-clean"])
    }

    fn land_command(&self, args: &[&str]) -> Command {
        let (_, stack_oids) = run_git(&self.repo_path, &["rev-list", "--reverse", "main..HEAD"]);
        let direct_head = stack_oids
            .lines()
            .next()
            .unwrap_or("1111111111111111111111111111111111111111");
        let mut command = Command::new(env!("CARGO_BIN_EXE_gg"));
        command
            .args(args)
            .current_dir(&self.repo_path)
            .env("HOME", &self.test_home)
            .env("PATH", &self.path)
            .env("GG_FAKE_POLLED", &self.polled)
            .env("GG_FAKE_READINESS_POLL", &self.readiness_poll)
            .env("GG_FAKE_READY", &self.ready)
            .env("GG_FAKE_MERGED", &self.merged)
            .env("GG_FAKE_CLOSED", &self.closed)
            .env("GG_FAKE_DRAFT", &self.draft)
            .env("GG_FAKE_UNAPPROVED", &self.unapproved)
            .env("GG_FAKE_APPROVAL_REGRESS", &self.approval_regress)
            .env("GG_FAKE_CI_CALLS", &self.ci_calls)
            .env("GG_FAKE_REGRESS", &self.regress)
            .env("GG_FAKE_MERGE_TRAINS", &self.merge_trains)
            .env("GG_FAKE_TRAIN_MERGED", &self.train_merged)
            .env("GG_FAKE_MERGE_SETTINGS_FAIL", &self.merge_settings_fail)
            .env("GG_FAKE_LANDING_REQUEST_FAIL", &self.landing_request_fail)
            .env("GG_FAKE_AUTH_NETWORK_FAIL", &self.auth_network_fail)
            .env("GG_FAKE_QUEUED", &self.queued)
            .env("GG_FAKE_RETARGET_FAIL", &self.retarget_fail)
            .env(
                "GG_FAKE_RETARGET_PIPELINE",
                self.repo_path.join("fake-retarget-pipeline"),
            )
            .env("GG_FAKE_CLEAN_PROVIDER_FAIL", &self.clean_provider_fail)
            .env("GG_FAKE_PR_VIEW_CALLS", &self.pr_view_calls)
            .env("GG_FAKE_GLAB_CI", &self.glab_ci)
            .env(
                "GG_FAKE_FIRST_TERMINAL_AFTER_REFRESH",
                &self.first_terminal_after_refresh,
            )
            .env("GG_FAKE_MR_SQUASH", &self.mr_squash)
            .env("GG_FAKE_SQUASH_DISABLED", &self.squash_disabled)
            .env("GG_FAKE_SQUASH_OPTION", &self.squash_option)
            .env("GG_FAKE_AUTO_MERGE_DROPPED", &self.auto_merge_dropped)
            .env("GG_FAKE_REQUEUED", &self.requeued)
            .env("GG_FAKE_HEAD_MOVED", &self.head_moved)
            .env(
                "GG_FAKE_PIPELINE_MUST_SUCCEED",
                self.repo_path.join("fake-pipeline-must-succeed"),
            )
            .env(
                "GG_FAKE_MR_PIPELINE",
                self.repo_path.join("fake-mr-pipeline"),
            )
            .env("GG_FAKE_DIRECT_HEAD_SHA", direct_head)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    }

    fn start_land_with_args(&self, args: &[&str]) -> std::process::Child {
        self.land_command(args).spawn().expect("start waiting land")
    }

    fn wait_until_polling(&self) {
        let deadline = Instant::now() + Duration::from_secs(30);
        while !self.polled.exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(25));
        }
        assert!(self.polled.exists(), "land never started polling CI");
    }

    fn wait_until_queued(&self) {
        let deadline = Instant::now() + Duration::from_secs(30);
        while !self.queued.exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(25));
        }
        assert!(self.queued.exists(), "land never queued the MR");
    }

    fn wait_until_waiter_snapshots_queued_head(&self) {
        let marker = self.landing_request_fail.with_extension("waiter-polled");
        let armed = self
            .landing_request_fail
            .with_extension("waiter-polled.armed");
        let _ = fs::remove_file(&marker);
        fs::write(armed, "armed\n").expect("arm waiter snapshot marker");
        wait_for_file(&marker);
    }

    /// Simulates a push that makes GitLab cancel auto-merge, only after the
    /// waiter has observed the queued head so it cannot see a half-applied state.
    fn push_and_cancel_auto_merge(&self) {
        self.wait_until_waiter_snapshots_queued_head();
        fs::write(
            &self.head_moved,
            "2222222222222222222222222222222222222222\n",
        )
        .expect("move fake MR head");
        fs::write(&self.auto_merge_dropped, "dropped\n").expect("drop fake auto-merge");
    }

    /// Detach HEAD at the single entry with `gg mv 1`, as navigation does.
    fn detach_with_gg_mv(&self) {
        let output = self.land_command(&["mv", "1"]).output().expect("run gg mv");
        assert!(output.status.success(), "{output:?}");
        assert!(!run_git(&self.repo_path, &["symbolic-ref", "-q", "HEAD"]).0);
    }

    fn release_ci(&self) {
        fs::write(&self.ready, "ready\n").expect("release fake CI");
    }

    fn add_second_entry(&self) {
        fs::write(self.repo_path.join("second.txt"), "second\n").expect("write second entry");
        run_git(&self.repo_path, &["add", "second.txt"]);
        run_git(
            &self.repo_path,
            &["commit", "-m", "Second entry\n\nGG-ID: c-2222222"],
        );
        run_git(
            &self.repo_path,
            &["branch", "testuser/land-wait--c-2222222", "HEAD"],
        );
        run_git(
            &self.repo_path,
            &[
                "push",
                "origin",
                "testuser/land-wait--c-2222222:testuser/land-wait--c-2222222",
            ],
        );

        let config_path = self.repo_path.join(".git/gg/config.json");
        let mut config: Value =
            serde_json::from_slice(&fs::read(&config_path).expect("read config"))
                .expect("parse config");
        config["stacks"]["land-wait"]["mrs"]["c-2222222"] = Value::from(42);
        fs::write(
            &config_path,
            serde_json::to_vec_pretty(&config).expect("serialize config"),
        )
        .expect("write config");
    }

    fn add_third_entry(&self) {
        fs::write(self.repo_path.join("third.txt"), "third\n").expect("write third entry");
        run_git(&self.repo_path, &["add", "third.txt"]);
        run_git(
            &self.repo_path,
            &["commit", "-m", "Third entry\n\nGG-ID: c-3333333"],
        );
        run_git(
            &self.repo_path,
            &["branch", "testuser/land-wait--c-3333333", "HEAD"],
        );
        run_git(
            &self.repo_path,
            &[
                "push",
                "origin",
                "testuser/land-wait--c-3333333:testuser/land-wait--c-3333333",
            ],
        );

        let config_path = self.repo_path.join(".git/gg/config.json");
        let mut config: Value =
            serde_json::from_slice(&fs::read(&config_path).expect("read config"))
                .expect("parse config");
        config["stacks"]["land-wait"]["mrs"]["c-3333333"] = Value::from(43);
        fs::write(
            &config_path,
            serde_json::to_vec_pretty(&config).expect("serialize config"),
        )
        .expect("write config");
    }

    fn add_unsynced_entry(&self) {
        fs::write(self.repo_path.join("unsynced.txt"), "unsynced\n").expect("write unsynced entry");
        run_git(&self.repo_path, &["add", "unsynced.txt"]);
        run_git(
            &self.repo_path,
            &["commit", "-m", "Unsynced entry\n\nGG-ID: c-2222222"],
        );
    }

    fn use_gitlab_provider(&self) {
        let config_path = self.repo_path.join(".git/gg/config.json");
        let mut config: Value =
            serde_json::from_slice(&fs::read(&config_path).expect("read config"))
                .expect("parse config");
        config["defaults"]["provider"] = Value::String("gitlab".to_string());
        fs::write(
            &config_path,
            serde_json::to_vec_pretty(&config).expect("serialize config"),
        )
        .expect("write config");
        write_fake_land_glab(&self.repo_path.join("fake-bin-land-wait").join("glab"));
    }

    fn enable_gitlab_merge_trains(&self) {
        fs::write(&self.merge_trains, "enabled\n").expect("enable fake merge trains");
    }

    fn complete_merge_train_status(&self) {
        fs::write(&self.train_merged, "merged\n").expect("complete fake merge train status");
    }

    fn fail_gitlab_merge_settings_lookup(&self) {
        fs::write(&self.merge_settings_fail, "fail\n").expect("fail fake merge settings lookup");
    }

    fn return_invalid_gitlab_merge_settings(&self) {
        fs::write(&self.merge_settings_fail, "invalid\n")
            .expect("return invalid fake merge settings");
    }

    fn omit_gitlab_squash_option(&self) {
        fs::write(&self.merge_settings_fail, "missing\n").expect("omit fake squash option");
    }

    fn fail_gitlab_landing_request(&self) {
        fs::write(&self.landing_request_fail, "fail\n").expect("fail fake landing request");
    }

    fn block_second_gitlab_landing_request(&self, succeeds: bool) {
        let mode = if succeeds {
            "block-second-success\n"
        } else {
            "block-second-fail\n"
        };
        fs::write(&self.landing_request_fail, mode).expect("block second fake landing request");
    }

    fn block_then_succeed_gitlab_landing_request(&self) {
        fs::write(&self.landing_request_fail, "block-success\n")
            .expect("block then succeed fake landing request");
    }

    fn landing_request_started(&self) -> std::path::PathBuf {
        std::path::PathBuf::from(format!("{}.started", self.landing_request_fail.display()))
    }

    fn release_landing_request(&self) {
        fs::write(
            format!("{}.release", self.landing_request_fail.display()),
            "release\n",
        )
        .expect("release fake landing request");
    }

    fn fail_gitlab_squash_update_response(&self) {
        fs::write(&self.landing_request_fail, "squash-response-fail\n")
            .expect("fail fake squash update response");
    }

    fn set_glab_pipeline_status(&self, status: &str) {
        fs::write(&self.glab_ci, status).expect("set fake GitLab pipeline status");
    }

    /// Report GitLab's older `pipeline` field on `glab mr view` with `status`, next to
    /// `head_pipeline` (whose status [`Self::set_glab_pipeline_status`] sets).
    fn set_glab_mr_pipeline_status(&self, status: &str) {
        fs::write(self.repo_path.join("fake-mr-pipeline"), status)
            .expect("set fake GitLab MR pipeline status");
    }

    /// Turn on the project's "Pipelines must succeed" setting.
    fn require_passing_pipeline(&self) {
        fs::write(self.repo_path.join("fake-pipeline-must-succeed"), "on\n")
            .expect("require a passing pipeline");
    }

    fn queued_request(&self) -> String {
        fs::read_to_string(&self.queued).expect("read fake merge-train request")
    }

    fn fail_auth_with_network_error(&self) {
        fs::write(&self.auth_network_fail, "fail\n").expect("enable fake auth failure");
    }

    fn fail_retargeting(&self) {
        fs::write(&self.retarget_fail, "fail\n").expect("enable fake retarget failure");
    }

    fn fail_cleanup_provider_after_first_view(&self) {
        fs::write(&self.clean_provider_fail, "4\n").expect("enable fake cleanup provider failure");
    }

    /// Report PR 41 as merged on full-state reads after the initial refresh
    /// and the landing-identity capture and verification reads (view call 9),
    /// so only post-merge refreshes observe the terminal state.
    fn make_first_entry_terminal_after_refresh(&self) {
        fs::write(&self.first_terminal_after_refresh, "enabled\n")
            .expect("enable fake terminal race");
    }

    fn mark_closed(&self) {
        fs::write(&self.closed, "closed\n").expect("mark fake PR closed");
    }

    fn mark_draft(&self) {
        fs::write(&self.draft, "draft\n").expect("mark fake PR draft");
    }

    fn mark_unapproved(&self) {
        fs::write(&self.unapproved, "unapproved\n").expect("mark fake PR unapproved");
    }

    /// Make downstream force-pushes reach the remote but report failure.
    fn fail_downstream_push_after_apply(&self) {
        fs::write(
            self.repo_path.join("fake-bin-land-wait").join("git"),
            r#"#!/bin/sh
if [ "$1" = "push" ]; then
  case "$2" in
    --force-with-lease*)
      printf '%s\n' "$*" >> "$(dirname "$0")/pushes"
      /usr/bin/git "$@" >/dev/null 2>&1
      echo "connection lost after push" >&2
      exit 1
      ;;
  esac
fi
exec /usr/bin/git "$@"
"#,
        )
        .expect("write git shim");
        let path = self.repo_path.join("fake-bin-land-wait").join("git");
        let mut permissions = fs::metadata(&path).expect("stat git shim").permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(path, permissions).expect("make git shim executable");
    }

    fn crash_before_downstream_rebase(&self) {
        let ready = self.repo_path.join("fake-bin-land-wait/local-rebase-ready");
        fs::write(
            self.repo_path.join("fake-bin-land-wait").join("git"),
            r#"#!/bin/sh
if [ "$1" = "rebase" ] && [ "$2" = "--onto" ]; then
  touch "$(dirname "$0")/local-rebase-ready"
  kill -STOP "$PPID"
  exit 0
fi
exec /usr/bin/git "$@"
"#,
        )
        .expect("write blocking git shim");
        let path = self.repo_path.join("fake-bin-land-wait").join("git");
        let mut permissions = fs::metadata(&path).expect("stat git shim").permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(path, permissions).expect("make git shim executable");
        let mut child = self
            .land_command(&["land", "--all", "--jsonl", "--admin", "--no-clean"])
            .spawn()
            .expect("start Land through local-rebase crash window");
        wait_for_file(&ready);
        child.kill().expect("crash Land before local rebase");
        child.wait().expect("reap crashed Land");
        run_git(&self.repo_path, &["checkout", "testuser/land-wait"]);
        self.restore_downstream_push();
    }

    /// Before the downstream rebase, publish someone else's commit on the
    /// second entry's remote branch.
    fn foreign_push_before_downstream_rebase(&self) {
        fs::write(
            self.repo_path.join("fake-bin-land-wait").join("git"),
            r#"#!/bin/sh
if [ "$1" = "rebase" ] && [ "$2" = "--onto" ] && [ ! -f "$(dirname "$0")/foreign-pushed" ]; then
  touch "$(dirname "$0")/foreign-pushed"
  tree=$(/usr/bin/git rev-parse 'testuser/land-wait--c-2222222^{tree}')
  foreign=$(/usr/bin/git commit-tree "$tree" -p testuser/land-wait--c-2222222 -m 'Someone else')
  /usr/bin/git push --quiet origin "$foreign:refs/heads/testuser/land-wait--c-2222222"
  printf '%s\n' "$foreign" > "$(dirname "$0")/foreign-oid"
fi
if [ "$1" = "push" ]; then
  case "$2" in
    --force-with-lease*) printf '%s\n' "$*" >> "$(dirname "$0")/pushes" ;;
  esac
fi
exec /usr/bin/git "$@"
"#,
        )
        .expect("write git shim");
        let path = self.repo_path.join("fake-bin-land-wait").join("git");
        let mut permissions = fs::metadata(&path).expect("stat git shim").permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(path, permissions).expect("make git shim executable");
    }

    fn restore_downstream_push(&self) {
        fs::write(
            self.repo_path.join("fake-bin-land-wait").join("git"),
            r#"#!/bin/sh
if [ "$1" = "push" ]; then
  case "$2" in
    --force-with-lease*) printf '%s\n' "$*" >> "$(dirname "$0")/pushes" ;;
  esac
fi
exec /usr/bin/git "$@"
"#,
        )
        .expect("write git shim");
        let path = self.repo_path.join("fake-bin-land-wait").join("git");
        let mut permissions = fs::metadata(&path).expect("stat git shim").permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(path, permissions).expect("make git shim executable");
    }

    fn fail_downstream_push(&self) {
        fs::write(
            self.repo_path.join("fake-bin-land-wait").join("git"),
            r#"#!/bin/sh
if [ "$1" = "push" ]; then
  case "$2" in
    --force-with-lease*) echo "force-with-lease rejected" >&2; exit 1 ;;
  esac
fi
exec /usr/bin/git "$@"
"#,
        )
        .expect("write fake git");
        let path = self.repo_path.join("fake-bin-land-wait").join("git");
        let mut permissions = fs::metadata(&path).expect("stat fake git").permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(path, permissions).expect("make fake git executable");
    }
}

#[cfg(unix)]
fn land_operation_records(repo_path: &Path) -> Vec<Value> {
    let Ok(entries) = fs::read_dir(repo_path.join(".git/gg/operations")) else {
        return Vec::new();
    };
    let mut records: Vec<Value> = entries
        .filter_map(|entry| entry.ok())
        .filter(|entry| {
            entry
                .path()
                .extension()
                .and_then(|extension| extension.to_str())
                == Some("json")
        })
        .map(|entry| {
            serde_json::from_slice(&fs::read(entry.path()).expect("read operation record"))
                .expect("parse operation record")
        })
        .filter(|record: &Value| record["kind"] == "land")
        .collect();
    records.sort_by(|left, right| left["id"].as_str().cmp(&right["id"].as_str()));
    // Land's per-mutation segments are checkpoints of one invocation record.
    records
        .iter()
        .flat_map(crate::helpers::operation_segments)
        .collect()
}

#[cfg(unix)]
const PIPELINE_LAND_ARGS: [&str; 8] = [
    "land",
    "--until",
    "2",
    "--wait",
    "--jsonl",
    "--no-clean",
    "--no-squash",
    "--rebase-if-needed",
];

#[cfg(unix)]
fn gitlab_landing_attempt(repo: &Path) -> Option<Value> {
    let config: Value =
        serde_json::from_slice(&fs::read(repo.join(".git/gg/config.json")).unwrap()).unwrap();
    crate::helpers::gitlab_landing_attempt(&config, "land-wait")
        .as_object()
        .cloned()
        .map(Value::Object)
}

#[cfg(unix)]
fn pipeline_operation(repo: &Path) -> (std::path::PathBuf, Value) {
    let record = land_operation_records(repo)
        .into_iter()
        .find(|record| {
            record["args"]
                .as_array()
                .is_some_and(|args| args.iter().any(|arg| arg == "gitlab:pipeline_start"))
        })
        .expect("pipeline operation");
    let path = repo.join(format!(
        ".git/gg/operations/{}.json",
        record["id"].as_str().unwrap()
    ));
    (path, record)
}

#[cfg(unix)]
fn wait_for_file(path: &Path) {
    // Recovery matrix tests run many nested Git processes and can be delayed by
    // other integration tests on loaded runners. Match the longer async test
    // boundaries so the timeout detects a stuck child rather than contention.
    let deadline = Instant::now() + Duration::from_secs(60);
    while !path.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(path.exists(), "timed out waiting for {}", path.display());
}

#[cfg(unix)]
fn pause_requeue_after_operation_creation(
    fixture: &WaitingLandFixture,
    args: &[&str],
) -> (ProcessGroupGuard, String, std::path::PathBuf) {
    let ready = fixture.repo_path.join("requeue-operation-ready");
    let release = fixture.repo_path.join("requeue-operation-release");
    let mut command = fixture.land_command(args);
    command
        .env("GG_TEST_REQUEUE_OPERATION_READY", &ready)
        .env("GG_TEST_REQUEUE_OPERATION_RELEASE", &release);
    let child = ProcessGroupGuard::spawn(&mut command)
        .expect("start Land at the requeue operation boundary");
    fixture.wait_until_queued();
    fixture.push_and_cancel_auto_merge();
    let deadline = Instant::now() + Duration::from_secs(60);
    while !ready.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        ready.exists(),
        "Land process {} timed out waiting for {}",
        child.id(),
        ready.display()
    );
    let operation_id = fs::read_to_string(ready).expect("read requeue operation ID");
    (child, operation_id, release)
}

#[cfg(unix)]
fn assert_requeue_restart_proceeds(fixture: &WaitingLandFixture, args: &[&str]) {
    let restart = fixture.land_command(args).output().expect("restart Land");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&restart.stdout),
        String::from_utf8_lossy(&restart.stderr)
    );
    // The restart reaches the requeue POST and then completes the merged MR
    // at its pushed head (spec W2: the forge head is the review's head).
    assert!(restart.status.success(), "{text}");
    let summary: Value = serde_json::from_str(
        String::from_utf8_lossy(&restart.stdout)
            .lines()
            .last()
            .expect("summary event"),
    )
    .expect("parse summary");
    assert!(summary["error"].is_null(), "{text}");
    assert!(!text.contains("Inconsistent merge-train recovery evidence"));
    assert!(
        fixture.requeued.exists(),
        "restart never reached the requeue POST"
    );
}

#[cfg(unix)]
fn completed_pipeline_fixture() -> (WaitingLandFixture, std::process::Output) {
    let fixture = WaitingLandFixture::new();
    fixture.use_gitlab_provider();
    fixture.enable_gitlab_merge_trains();
    fixture.add_second_entry();
    let state = fixture.repo_path.join("fake-retarget-pipeline");
    fs::write(&state, "applied-response-block-success").unwrap();
    let mut command = fixture.land_command(&PIPELINE_LAND_ARGS);
    let mut guard = ProcessGroupGuard::spawn(&mut command).unwrap();
    let mut reader = BufReader::new(guard.take_stdout().expect("pipeline stdout"));
    let mut start = String::new();
    reader.read_line(&mut start).unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&start).unwrap()["event"],
        "start"
    );
    wait_for_file(&std::path::PathBuf::from(format!(
        "{}.started",
        state.display()
    )));
    drop(reader);
    fixture.release_landing_request();
    let output = guard
        .wait_with_output_timeout(Duration::from_secs(30))
        .unwrap();
    (fixture, output)
}

#[cfg(unix)]
fn repoint_completed_pipeline_handoff_to_first_entry(fixture: &WaitingLandFixture) {
    let config_path = fixture.repo_path.join(".git/gg/config.json");
    let (operation_path, mut operation) = pipeline_operation(&fixture.repo_path);
    let mut config: Value = serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
    let mut attempt = crate::helpers::gitlab_landing_attempt(&config, "land-wait");
    attempt["mr_number"] = 41.into();
    attempt["source_branch"] = "testuser/land-wait--c-1111111".into();
    attempt["source_oid"] = "1111111111111111111111111111111111111111".into();
    crate::helpers::replace_gitlab_slot(
        &mut config,
        "land-wait",
        "gitlab_landing_attempt",
        attempt,
    );
    config["stacks"]["land-wait"]["mrs"]["c-1111111"] = 41.into();
    for marker in operation["args"].as_array_mut().unwrap() {
        let Some(value) = marker.as_str() else {
            continue;
        };
        if value.starts_with("gitlab:mr=") {
            *marker = "gitlab:mr=41".into();
        } else if value.starts_with("gitlab:source_branch=") {
            *marker = "gitlab:source_branch=testuser/land-wait--c-1111111".into();
        } else if value.starts_with("gitlab:source_oid=") {
            *marker = "gitlab:source_oid=1111111111111111111111111111111111111111".into();
        }
    }
    fs::write(config_path, serde_json::to_vec_pretty(&config).unwrap()).unwrap();
    fs::write(
        operation_path,
        serde_json::to_vec_pretty(&operation).unwrap(),
    )
    .unwrap();
    let state = fixture.repo_path.join("fake-retarget-pipeline");
    fs::write(&state, "missing").unwrap();
    fs::remove_file(format!("{}.started", state.display())).unwrap();
    let _ = fs::remove_file(format!("{}.second-queued", fixture.queued.display()));
}

#[cfg(unix)]
#[test]
fn test_land_provider_preflight_failure_leaves_no_operation() {
    let fixture = WaitingLandFixture::new();
    let empty_path = fixture.repo_path.join("empty-path");
    fs::create_dir(&empty_path).expect("create empty PATH directory");

    let output = fixture
        .land_command(&["land", "--json", "--no-clean"])
        .env("PATH", empty_path)
        .output()
        .expect("run land without provider CLI");

    assert!(!output.status.success(), "provider preflight must fail");
    assert!(
        land_operation_records(&fixture.repo_path).is_empty(),
        "provider preflight failure must not create a Land operation"
    );
    assert!(!fixture.merged.exists(), "provider must not be mutated");
}

#[cfg(unix)]
#[test]
fn test_land_jsonl_disconnect_before_start_leaves_no_operation() {
    let fixture = WaitingLandFixture::new();
    let (read_stream, write_stream) =
        std::os::unix::net::UnixStream::pair().expect("create disconnected JSONL stream");
    drop(read_stream);
    let stdout_fd: std::os::fd::OwnedFd = write_stream.into();

    let output = fixture
        .land_command(&["land", "--jsonl", "--no-clean"])
        .stdout(Stdio::from(stdout_fd))
        .spawn()
        .expect("start land")
        .wait_with_output()
        .expect("wait for land");

    assert!(
        !output.status.success(),
        "closed JSONL stream must abort land"
    );
    assert!(
        land_operation_records(&fixture.repo_path).is_empty(),
        "a failed start event must not create a Land operation"
    );
    assert!(!fixture.merged.exists(), "provider must not be mutated");
}

#[cfg(unix)]
#[test]
fn test_land_surfaces_exact_effect_save_failure_before_success() {
    let fixture = WaitingLandFixture::new();
    fixture.add_second_entry();
    let save_block = fixture.repo_path.join("fake-effect-save-block");

    let output = fixture
        .land_command(&["land", "--json", "--no-clean"])
        .env("GG_FAKE_EFFECT_SAVE_BLOCK", &save_block)
        .output()
        .expect("run land with blocked exact-effect save");
    let stdout = String::from_utf8(output.stdout).expect("stdout should be UTF-8");
    let stderr = String::from_utf8(output.stderr).expect("stderr should be UTF-8");

    assert!(fixture.merged.exists(), "fake provider must merge the PR");
    assert!(
        !output.status.success(),
        "an exact-effect save failure must fail land: stdout={stdout} stderr={stderr}"
    );
    assert!(
        !std::path::PathBuf::from(format!("{}.released", save_block.display())).exists(),
        "land must stop before the later provider call can hide the save failure"
    );
    let payload: Value = serde_json::from_str(&stdout).expect("parse structured error payload");
    assert!(
        payload["land"]["error"]
            .as_str()
            .is_some_and(|error| error.contains("durably record merge")),
        "land must report the exact-effect durability failure without a success result: {payload}"
    );
    assert_landed_only_failed_entry(&payload["land"], 41);

    let pending: Vec<Value> = land_operation_records(&fixture.repo_path)
        .into_iter()
        .filter(|record| record["status"] == "pending")
        .collect();
    assert_eq!(pending.len(), 1, "expected the uncertain Land operation");
    assert_eq!(pending[0]["touched_remote"], true);

    if let Ok(blocked_path) = fs::read_to_string(&save_block) {
        let _ = fs::remove_dir(blocked_path.trim());
    }
}

#[cfg(unix)]
fn disconnect_jsonl_after_landing_request_started(
    fixture: &WaitingLandFixture,
    args: &[&str],
) -> std::process::Output {
    let mut land = fixture.start_land_with_args(args);
    let stdout = land.stdout.take().expect("capture land stdout");
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    reader.read_line(&mut line).expect("read land start event");
    let start: Value = serde_json::from_str(line.trim()).expect("parse land start event");
    assert_eq!(start["event"], "start");

    let deadline = Instant::now() + Duration::from_secs(60);
    let request_started = fixture.landing_request_started();
    while !request_started.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(25));
    }
    if !request_started.exists() {
        let _ = land.kill();
        panic!("final landing request never started");
    }

    drop(reader);
    fixture.release_landing_request();
    land.wait_with_output().expect("wait for land")
}

#[cfg(unix)]
fn disconnect_jsonl_and_capture_pending_landing(
    fixture: &WaitingLandFixture,
    args: &[&str],
) -> (std::process::Output, String) {
    let mut land = fixture.start_land_with_args(args);
    let stdout = land.stdout.take().expect("capture land stdout");
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    reader.read_line(&mut line).expect("read land start event");
    let start: Value = serde_json::from_str(line.trim()).expect("parse land start event");
    assert_eq!(start["event"], "start");

    let deadline = Instant::now() + Duration::from_secs(60);
    let request_started = fixture.landing_request_started();
    while !request_started.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(25));
    }
    if !request_started.exists() {
        let _ = land.kill();
        panic!("final landing request never started");
    }

    let pending: Vec<Value> = land_operation_records(&fixture.repo_path)
        .into_iter()
        .filter(|record| record["status"] == "pending")
        .collect();
    assert_eq!(
        pending.len(),
        1,
        "the blocked request must own one pending operation: {pending:?}"
    );
    let operation_id = pending[0]["id"]
        .as_str()
        .expect("pending operation id")
        .to_string();
    assert_eq!(
        pending[0]["touched_remote"], true,
        "remote uncertainty must be persisted before the blocked request"
    );

    drop(reader);
    fixture.release_landing_request();
    let output = land.wait_with_output().expect("wait for land");
    (output, operation_id)
}

#[cfg(unix)]
fn run_blocked_landing_and_capture_pending(
    fixture: &WaitingLandFixture,
    args: &[&str],
) -> (std::process::Output, String) {
    let mut land = fixture.start_land_with_args(args);
    let deadline = Instant::now() + Duration::from_secs(60);
    let request_started = fixture.landing_request_started();
    while !request_started.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(25));
    }
    if !request_started.exists() {
        let _ = land.kill();
        let output = land.wait_with_output().expect("collect timed-out land");
        panic!(
            "landing request never started: stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    let pending: Vec<Value> = land_operation_records(&fixture.repo_path)
        .into_iter()
        .filter(|record| record["status"] == "pending")
        .collect();
    assert_eq!(
        pending.len(),
        1,
        "expected one pending segment: {pending:?}"
    );
    let operation_id = pending[0]["id"]
        .as_str()
        .expect("pending operation id")
        .to_string();
    assert_eq!(pending[0]["touched_remote"], true);

    fixture.release_landing_request();
    let output = land.wait_with_output().expect("wait for land");
    (output, operation_id)
}

#[cfg(unix)]
#[test]
fn test_land_jsonl_streams_wait_entry_and_summary() {
    let fixture = WaitingLandFixture::new();
    let mut land = fixture.start_land_with_args(&["land", "--wait", "--no-clean", "--jsonl"]);
    let stdout = land.stdout.take().expect("capture land stdout");
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut reader = BufReader::new(stdout);
        let mut events = Vec::new();
        loop {
            let mut line = String::new();
            assert!(
                reader.read_line(&mut line).expect("read JSONL event") > 0,
                "land exited before emitting a wait heartbeat"
            );
            let event: Value = serde_json::from_str(line.trim_end()).expect("parse JSONL event");
            let is_wait = event["event"] == "wait";
            events.push(event);
            if is_wait {
                sender.send((reader, events)).expect("return JSONL reader");
                break;
            }
        }
    });
    let (mut reader, mut events) = match receiver.recv_timeout(Duration::from_secs(20)) {
        Ok(result) => result,
        Err(error) => {
            let _ = land.kill();
            panic!("land did not flush a wait heartbeat: {error}");
        }
    };

    // The command cannot finish until this file exists, so observing the wait
    // event first proves StreamingJson flushed the heartbeat immediately.
    fixture.release_ci();
    let mut remaining_stdout = String::new();
    reader
        .read_to_string(&mut remaining_stdout)
        .expect("read remaining JSONL events");

    let output = land.wait_with_output().expect("wait for land");
    let stderr = String::from_utf8(output.stderr).expect("stderr should be UTF-8");
    assert!(
        output.status.success(),
        "land --jsonl failed: stdout={remaining_stdout} stderr={stderr}"
    );
    assert!(stderr.trim().is_empty(), "unexpected stderr: {stderr}");

    events.extend(
        remaining_stdout
            .lines()
            .map(|line| serde_json::from_str(line).expect("every JSONL line must parse")),
    );
    assert_eq!(events.first().unwrap()["event"], "start");
    assert_eq!(events.first().unwrap()["total_entries"], 1);

    let wait = events
        .iter()
        .find(|event| event["event"] == "wait")
        .expect("pending CI should emit a wait heartbeat");
    assert_eq!(wait["phase"], "readiness");
    assert_eq!(wait["position"], 1);
    assert_eq!(wait["pr_number"], 41);
    assert_eq!(wait["poll"], 1);
    assert_eq!(wait["ci_status"], "pending");
    assert_eq!(wait["approved"], true);
    assert!(wait["elapsed_seconds"].is_number());

    let entry = events
        .iter()
        .find(|event| event["event"] == "entry")
        .expect("merge should emit an entry event");
    assert_eq!(entry["action"], "merged");
    assert_eq!(entry["pr_number"], 41);

    let summary = events.last().unwrap();
    assert_eq!(summary["event"], "summary");
    assert_eq!(summary["landed"][0]["action"], "merged");
    assert_eq!(summary["remaining"], 0);
}

#[cfg(unix)]
#[test]
fn test_land_all_wait_rechecks_approval_before_direct_merge() {
    let fixture = WaitingLandFixture::new();
    let land = fixture.start_land_with_args(&["land", "--all", "--wait", "--jsonl", "--no-clean"]);
    fixture.wait_until_polling();
    fixture.mark_unapproved();
    fixture.release_ci();

    let output = land.wait_with_output().expect("wait for land");
    let stdout = String::from_utf8(output.stdout).expect("stdout should be UTF-8");
    let summary: Value = serde_json::from_str(stdout.lines().last().expect("summary event"))
        .expect("parse summary event");

    assert!(!fixture.merged.exists(), "merge marker exists: {summary}");
    assert_eq!(summary["error"], "PR #41 is not approved", "{summary}");
    assert!(
        land_operation_records(&fixture.repo_path).is_empty(),
        "approval refusal must not create a Land operation"
    );
}

#[cfg(unix)]
#[test]
fn test_land_jsonl_admin_emits_no_human_warning() {
    let fixture = WaitingLandFixture::new();
    fixture.release_ci();

    let output = fixture
        .start_land_with_args(&["land", "--jsonl", "--admin", "--no-clean"])
        .wait_with_output()
        .expect("wait for land");
    let stdout = String::from_utf8(output.stdout).expect("stdout should be UTF-8");
    let stderr = String::from_utf8(output.stderr).expect("stderr should be UTF-8");
    assert!(output.status.success(), "land failed: {stderr}");
    assert!(stderr.trim().is_empty(), "unexpected stderr: {stderr}");
    assert!(
        stdout
            .lines()
            .all(|line| serde_json::from_str::<Value>(line).is_ok()),
        "every JSONL line must parse: {stdout}"
    );
}

#[cfg(unix)]
#[test]
fn test_land_jsonl_index_lock_wait_emits_no_human_warning() {
    let fixture = WaitingLandFixture::new();
    fixture.release_ci();
    let index_lock = fixture.repo_path.join(".git/index.lock");
    fs::write(&index_lock, "locked\n").expect("create index lock");

    let land = fixture.start_land_with_args(&["land", "--jsonl", "--admin", "--no-clean"]);
    std::thread::sleep(Duration::from_millis(250));
    fs::remove_file(&index_lock).expect("release index lock");

    let output = land.wait_with_output().expect("wait for land");
    let stdout = String::from_utf8(output.stdout).expect("stdout should be UTF-8");
    let stderr = String::from_utf8(output.stderr).expect("stderr should be UTF-8");
    assert!(output.status.success(), "land failed: {stderr}");
    assert!(stderr.trim().is_empty(), "unexpected stderr: {stderr}");
    assert!(
        stdout
            .lines()
            .all(|line| serde_json::from_str::<Value>(line).is_ok()),
        "every JSONL line must parse: {stdout}"
    );
}

#[cfg(unix)]
#[test]
fn test_land_jsonl_default_scope_reports_one_total_entry() {
    let fixture = WaitingLandFixture::new();
    fixture.add_second_entry();
    fixture.release_ci();

    let output = fixture
        .start_land_with_args(&["land", "--jsonl", "--admin", "--no-clean"])
        .wait_with_output()
        .expect("wait for land");
    let stdout = String::from_utf8(output.stdout).expect("stdout should be UTF-8");
    let stderr = String::from_utf8(output.stderr).expect("stderr should be UTF-8");
    assert!(output.status.success(), "land failed: {stderr}");

    let start: Value =
        serde_json::from_str(stdout.lines().next().expect("start event")).expect("parse start");
    assert_eq!(start["event"], "start");
    assert_eq!(start["total_entries"], 1);

    let summary: Value = serde_json::from_str(stdout.lines().last().expect("summary event"))
        .expect("parse summary event");
    assert_eq!(summary["event"], "summary");
    assert_eq!(summary["remaining"], 1);
}

#[cfg(unix)]
#[test]
fn test_land_jsonl_summary_reports_unsynced_remaining_entry() {
    let fixture = WaitingLandFixture::new();
    fixture.add_unsynced_entry();
    fixture.release_ci();

    let output = fixture
        .start_land_with_args(&["land", "--jsonl", "--admin", "--no-clean"])
        .wait_with_output()
        .expect("wait for land");
    let stdout = String::from_utf8(output.stdout).expect("stdout should be UTF-8");
    let stderr = String::from_utf8(output.stderr).expect("stderr should be UTF-8");
    assert!(output.status.success(), "land failed: {stderr}");
    assert!(stderr.trim().is_empty(), "unexpected stderr: {stderr}");

    let summary: Value = serde_json::from_str(stdout.lines().last().expect("summary event"))
        .expect("parse summary event");
    assert_eq!(summary["event"], "summary");
    assert_eq!(summary["status"], "warning");
    assert_eq!(summary["remaining"], 1);
    assert!(summary["warnings"]
        .as_array()
        .expect("warnings must be an array")
        .iter()
        .any(|warning| warning
            .as_str()
            .is_some_and(|warning| warning.contains("gg sync"))));
}

#[cfg(unix)]
#[test]
fn test_land_jsonl_default_scope_counts_terminal_prefix_entries() {
    let fixture = WaitingLandFixture::new();
    fixture.add_second_entry();
    fs::write(&fixture.merged, "already merged\n").expect("mark fake PR merged");
    fs::write(fixture.retarget_fail.with_extension("applied"), "").unwrap();

    let output = fixture
        .start_land_with_args(&["land", "--jsonl", "--admin", "--no-clean"])
        .wait_with_output()
        .expect("wait for land");
    let stdout = String::from_utf8(output.stdout).expect("stdout should be UTF-8");
    let stderr = String::from_utf8(output.stderr).expect("stderr should be UTF-8");
    assert!(output.status.success(), "land failed: {stderr}");
    assert!(stderr.trim().is_empty(), "unexpected stderr: {stderr}");

    let events = stdout
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).expect("parse JSONL event"))
        .collect::<Vec<_>>();
    assert_eq!(events.first().unwrap()["event"], "start");
    assert_eq!(events.first().unwrap()["total_entries"], 2);
    assert_eq!(
        events
            .iter()
            .filter(|event| event["event"] == "entry")
            .count(),
        2
    );
}

#[cfg(unix)]
#[test]
fn test_land_default_completes_provider_merged_prefix_before_open_entry() {
    let fixture = WaitingLandFixture::new();
    fixture.add_second_entry();
    let first_head = first_stack_entry_oid(&fixture);
    run_git(
        &fixture.repo_path,
        &["branch", "testuser/land-wait--c-1111111", &first_head],
    );
    let config_path = fixture.repo_path.join(".git/gg/config.json");
    let mut config: Value = serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
    config["stacks"]["land-wait"]["review_creation_intents"] = serde_json::json!({
        "c-1111111": {
            "source_branch": "testuser/land-wait--c-1111111",
            "target_branch": "main",
            "origin_operation_id": "op-41"
        },
        "c-2222222": {
            "source_branch": "testuser/land-wait--c-2222222",
            "target_branch": "testuser/land-wait--c-1111111",
            "origin_operation_id": "op-42"
        }
    });
    fs::write(&config_path, serde_json::to_vec_pretty(&config).unwrap()).unwrap();
    fs::write(&fixture.merged, "already merged\n").unwrap();
    fs::write(&fixture.landing_request_fail, "fail\n").unwrap();

    let output = fixture
        .land_command(&["land", "--jsonl", "--admin", "--no-clean", "--no-rebase"])
        .env("GG_FAKE_DIRECT_HEAD_SHA", &first_head)
        .output()
        .unwrap();
    let stdout = String::from_utf8(output.stdout).unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(output.status.success(), "{stdout}{stderr}");
    assert!(stderr.trim().is_empty(), "{stderr}");
    let events = stdout
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .collect::<Vec<_>>();
    let entries = events
        .iter()
        .filter(|event| event["event"] == "entry")
        .collect::<Vec<_>>();
    assert_eq!(
        entries
            .iter()
            .map(|event| (
                event["action"].as_str().unwrap(),
                event["pr_number"].as_u64().unwrap()
            ))
            .collect::<Vec<_>>(),
        [("already_merged", 41), ("error", 42)]
    );
    assert_eq!(direct_merge_requests_for(&fixture, false, 41), 0);
    assert_eq!(direct_merge_requests_for(&fixture, false, 42), 1);
    assert_eq!(
        fs::read_to_string(fixture.retarget_fail.with_extension("edits"))
            .unwrap()
            .lines()
            .count(),
        1,
        "merged-prefix maintenance must run exactly once"
    );
    let completed: Value = serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
    let saved = &completed["stacks"]["land-wait"];
    assert!(saved["mrs"]["c-1111111"].is_null(), "{saved}");
    assert!(
        crate::helpers::review_creation_intents(&completed, "land-wait")["c-1111111"].is_null(),
        "{saved}"
    );
    assert!(saved["land_maintenance"]["c-1111111"].is_null(), "{saved}");
    assert_eq!(saved["mrs"]["c-2222222"], 42, "{saved}");
    assert_eq!(
        crate::helpers::review_creation_intents(&completed, "land-wait")["c-2222222"]
            ["origin_operation_id"],
        "op-42"
    );
    assert!(land_operation_records(&fixture.repo_path)
        .iter()
        .all(|record| {
            record["remote_effects"]
                .as_array()
                .is_none_or(|effects| effects.iter().all(|effect| effect["number"] != 41))
        }));
}

#[cfg(unix)]
#[test]
fn test_land_all_reconciles_merged_prefix_active_suffix_once() {
    const ACTIVE_BRANCH: &str = "testuser/land-wait--c-3333333";

    let fixture = WaitingLandFixture::new();
    fixture.add_second_entry();
    fixture.add_third_entry();

    let first_head = first_stack_entry_oid(&fixture);
    run_git(
        &fixture.repo_path,
        &["branch", "testuser/land-wait--c-1111111", &first_head],
    );
    fs::write(&fixture.merged, "already merged\n").unwrap();
    fs::write(fixture.merged.with_extension("42"), "already merged\n").unwrap();
    fs::write(&fixture.landing_request_fail, "fail\n").unwrap();

    let fake_bin = fixture.repo_path.join("fake-bin-land-wait");
    fs::write(
        fake_bin.join("git"),
        r#"#!/bin/sh
if [ "$1" = "rebase" ]; then printf '%s [head=%s]\n' "$*" "$(/usr/bin/git symbolic-ref --short HEAD)" >> "$(dirname "$0")/prefix-rebases"; fi
if [ "$1" = "push" ]; then printf '%s\n' "$*" >> "$(dirname "$0")/prefix-pushes"; fi
exec /usr/bin/git "$@"
"#,
    )
    .unwrap();
    let git_shim = fake_bin.join("git");
    let mut permissions = fs::metadata(&git_shim).unwrap().permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&git_shim, permissions).unwrap();

    let output = fixture
        .land_command(&["land", "--all", "--jsonl", "--admin", "--no-clean"])
        .output()
        .unwrap();
    let stdout = String::from_utf8(output.stdout).unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(output.status.success(), "{stdout}{stderr}");
    assert!(stderr.trim().is_empty(), "{stderr}");
    let entries = stdout
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter(|event| event["event"] == "entry")
        .map(|event| {
            (
                event["pr_number"].as_u64().unwrap(),
                event["action"].as_str().unwrap().to_string(),
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(
        entries,
        [
            (41, "already_merged".into()),
            (42, "already_merged".into()),
            (43, "error".into()),
        ]
    );

    for (name, operation) in [("prefix-rebases", "rebase"), ("prefix-pushes", "push")] {
        let dispatches = fs::read_to_string(fake_bin.join(name)).unwrap_or_default();
        assert_eq!(
            dispatches.lines().count(),
            1,
            "merged-prefix completion dispatched {operation} more than once: {dispatches}"
        );
        assert!(dispatches.contains(ACTIVE_BRANCH), "{dispatches}");
    }

    let config = final_replacement_config(&fixture);
    let saved = &config["stacks"]["land-wait"];
    for gg_id in ["c-1111111", "c-2222222"] {
        assert!(saved["mrs"][gg_id].is_null(), "{saved}");
        assert!(saved["land_maintenance"][gg_id].is_null(), "{saved}");
    }
    assert_eq!(saved["mrs"]["c-3333333"], 43, "{saved}");
}

#[cfg(unix)]
#[test]
fn test_land_provider_merged_prefix_without_active_suffix_skips_retarget() {
    let fixture = WaitingLandFixture::new();
    fixture.add_second_entry();
    let first_head = first_stack_entry_oid(&fixture);
    run_git(
        &fixture.repo_path,
        &["branch", "testuser/land-wait--c-1111111", &first_head],
    );
    fs::write(&fixture.merged, "already merged\n").unwrap();
    fs::write(fixture.merged.with_extension("42"), "already merged\n").unwrap();
    run_git(
        &fixture.remote_path,
        &[
            "update-ref",
            "-d",
            "refs/heads/testuser/land-wait--c-2222222",
        ],
    );

    let output = fixture
        .land_command(&["land", "--all", "--jsonl", "--admin", "--no-clean"])
        .env("GG_FAKE_DIRECT_HEAD_SHA", &first_head)
        .output()
        .unwrap();
    let stdout = String::from_utf8(output.stdout).unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(output.status.success(), "{stdout}{stderr}");
    assert!(stderr.trim().is_empty(), "{stderr}");
    let entries = stdout
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter(|event| event["event"] == "entry")
        .map(|event| {
            (
                event["pr_number"].as_u64().unwrap(),
                event["action"].clone(),
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(
        entries,
        [(41, "already_merged".into()), (42, "already_merged".into())]
    );
    assert!(!fixture.retarget_fail.with_extension("edits").exists());

    let config = final_replacement_config(&fixture);
    let saved = &config["stacks"]["land-wait"];
    for gg_id in ["c-1111111", "c-2222222"] {
        assert!(saved["mrs"][gg_id].is_null(), "{saved}");
        assert!(saved["land_maintenance"][gg_id].is_null(), "{saved}");
    }
    assert!(land_operation_records(&fixture.repo_path).is_empty());
}

#[cfg(unix)]
#[test]
fn test_land_all_skips_terminal_reviews_downstream_of_maintenance_authority() {
    // Each layout places a terminal review inside the retarget range that
    // starts after the maintenance authority (PR #41). Only the active review
    // may be retargeted; the terminal one must receive no provider edit.
    for (layout, closed, merged, retargeted, expected_entries) in [
        (
            "closed-inside-terminal-prefix",
            Some(42_u64),
            None,
            43_u64,
            vec![
                (41_u64, "already_merged"),
                (42, "skipped_closed"),
                (43, "error"),
            ],
        ),
        (
            "merged-after-active-review",
            None,
            Some(43_u64),
            42,
            vec![(41, "already_merged"), (42, "error")],
        ),
    ] {
        let fixture = WaitingLandFixture::new();
        fixture.add_second_entry();
        fixture.add_third_entry();
        let first_head = first_stack_entry_oid(&fixture);
        run_git(
            &fixture.repo_path,
            &["branch", "testuser/land-wait--c-1111111", &first_head],
        );
        fs::write(&fixture.merged, "already merged\n").unwrap();
        if let Some(review) = closed {
            fs::write(
                fixture.closed.with_extension(review.to_string()),
                "closed\n",
            )
            .unwrap();
        }
        if let Some(review) = merged {
            fs::write(
                fixture.merged.with_extension(review.to_string()),
                "already merged\n",
            )
            .unwrap();
        }
        fs::write(&fixture.landing_request_fail, "fail\n").unwrap();

        let output = fixture
            .land_command(&["land", "--all", "--jsonl", "--admin", "--no-clean"])
            .output()
            .unwrap();
        let stdout = String::from_utf8(output.stdout).unwrap();
        let stderr = String::from_utf8(output.stderr).unwrap();
        let entries = stdout
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .filter(|event| event["event"] == "entry")
            .map(|event| {
                (
                    event["pr_number"].as_u64().unwrap(),
                    event["action"].as_str().unwrap().to_string(),
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(
            entries,
            expected_entries
                .iter()
                .map(|(review, action)| (*review, action.to_string()))
                .collect::<Vec<_>>(),
            "{layout}: {stdout}{stderr}"
        );

        let edits =
            fs::read_to_string(fixture.retarget_fail.with_extension("edits")).unwrap_or_default();
        let edited_reviews = edits
            .lines()
            .map(|line| {
                line.split_whitespace()
                    .nth(2)
                    .and_then(|review| review.parse::<u64>().ok())
                    .unwrap_or_else(|| panic!("{layout}: unexpected edit: {line}"))
            })
            .collect::<Vec<_>>();
        assert_eq!(
            edited_reviews,
            [retargeted],
            "{layout}: terminal downstream review was retargeted: {edits}"
        );
    }
}

#[cfg(unix)]
#[test]
fn test_land_provider_merged_identity_changes_fail_before_mutation() {
    // A different head on the provider is not an identity change: commits
    // added on the forge are part of the review (spec W2).
    for race in ["source", "target"] {
        let fixture = WaitingLandFixture::new();
        fixture.add_second_entry();
        let first_head = first_stack_entry_oid(&fixture);
        run_git(
            &fixture.repo_path,
            &["branch", "testuser/land-wait--c-1111111", &first_head],
        );
        fs::write(&fixture.merged, "already merged\n").unwrap();
        let config_path = fixture.repo_path.join(".git/gg/config.json");
        let before = fs::read(&config_path).unwrap();

        let output = fixture
            .land_command(&["land", "--jsonl", "--admin", "--no-clean"])
            .env("GG_FAKE_DIRECT_HEAD_SHA", &first_head)
            .env("GG_FAKE_RACE", race)
            .env("GG_FAKE_RACE_AFTER_FULL_VIEWS", "1")
            .output()
            .unwrap();
        assert!(!output.status.success(), "{race}");
        assert_eq!(fs::read(&config_path).unwrap(), before, "{race}");
        assert!(
            land_operation_records(&fixture.repo_path).is_empty(),
            "{race}"
        );
        assert_eq!(direct_merge_requests(&fixture, false), 0, "{race}");
        assert!(
            !fixture.retarget_fail.with_extension("edits").exists(),
            "{race}"
        );
        assert_eq!(
            fs::read_to_string(fixture.pr_view_calls.with_extension("full41"))
                .unwrap()
                .trim(),
            "2",
            "{race}"
        );
    }
}

#[cfg(unix)]
#[test]
fn test_land_all_merged_prefix_maintenance_authority_identity_changes_fail_before_mutation() {
    // A different head on the provider is not an identity change: commits
    // added on the forge are part of the review (spec W2).
    for race in ["source", "target"] {
        let fixture = WaitingLandFixture::new();
        fixture.add_second_entry();
        fixture.add_third_entry();
        let first_head = first_stack_entry_oid(&fixture);
        run_git(
            &fixture.repo_path,
            &["branch", "testuser/land-wait--c-1111111", &first_head],
        );
        fs::write(&fixture.merged, "already merged\n").unwrap();
        fs::write(fixture.merged.with_extension("42"), "already merged\n").unwrap();
        fs::write(&fixture.landing_request_fail, "fail\n").unwrap();

        let fake_bin = fixture.repo_path.join("fake-bin-land-wait");
        fs::write(
            fake_bin.join("git"),
            r#"#!/bin/sh
if [ "$1" = "rebase" ]; then printf '%s\n' "$*" >> "$(dirname "$0")/authority-rebases"; fi
if [ "$1" = "push" ]; then printf '%s\n' "$*" >> "$(dirname "$0")/authority-pushes"; fi
exec /usr/bin/git "$@"
"#,
        )
        .unwrap();
        let git_shim = fake_bin.join("git");
        let mut permissions = fs::metadata(&git_shim).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&git_shim, permissions).unwrap();

        let config_path = fixture.repo_path.join(".git/gg/config.json");
        let before = fs::read(&config_path).unwrap();
        let output = fixture
            .land_command(&["land", "--all", "--jsonl", "--admin", "--no-clean"])
            .env("GG_FAKE_RACE_PR", "42")
            .env("GG_FAKE_RACE", race)
            .env("GG_FAKE_RACE_AFTER_FULL_VIEWS", "1")
            .output()
            .unwrap();
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(!output.status.success(), "{race}: {text}");
        assert!(
            text.contains("PR #42 changed identity before merged completion"),
            "{race}: {text}"
        );
        assert_eq!(fs::read(&config_path).unwrap(), before, "{race}: {text}");
        assert!(
            land_operation_records(&fixture.repo_path).is_empty(),
            "{race}: {text}"
        );
        assert_eq!(direct_merge_requests(&fixture, false), 0, "{race}: {text}");
        assert!(
            !fixture.retarget_fail.with_extension("edits").exists(),
            "{race}: {text}"
        );
        for operation in ["authority-rebases", "authority-pushes"] {
            assert!(
                !fake_bin.join(operation).exists(),
                "{race}: {operation} dispatched: {text}"
            );
        }
        assert_eq!(
            fs::read_to_string(fixture.pr_view_calls.with_extension("full42"))
                .unwrap()
                .trim(),
            "2",
            "{race}: {text}"
        );
    }
}

#[cfg(unix)]
#[test]
fn test_land_all_same_run_maintenance_cursor_does_not_bypass_identity_validation() {
    // A different head on the provider is not an identity change: commits
    // added on the forge are part of the review (spec W2).
    for race in ["source", "target"] {
        let fixture = WaitingLandFixture::new();
        fixture.add_second_entry();
        fixture.add_third_entry();
        let first_head = first_stack_entry_oid(&fixture);
        run_git(
            &fixture.repo_path,
            &["branch", "testuser/land-wait--c-1111111", &first_head],
        );
        fs::write(&fixture.merged, "already merged\n").unwrap();
        fs::write(fixture.merged.with_extension("42"), "already merged\n").unwrap();
        fs::write(&fixture.landing_request_fail, "fail\n").unwrap();

        let fake_bin = fixture.repo_path.join("fake-bin-land-wait");
        fs::write(
            fake_bin.join("git"),
            r#"#!/bin/sh
if [ "$1" = "rebase" ]; then printf '%s\n' "$*" >> "$(dirname "$0")/authority-rebases"; fi
if [ "$1" = "push" ]; then printf '%s\n' "$*" >> "$(dirname "$0")/authority-pushes"; fi
exec /usr/bin/git "$@"
"#,
        )
        .unwrap();
        let git_shim = fake_bin.join("git");
        let mut permissions = fs::metadata(&git_shim).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&git_shim, permissions).unwrap();

        let config_path = fixture.repo_path.join(".git/gg/config.json");
        let output = fixture
            .land_command(&["land", "--all", "--jsonl", "--admin", "--no-clean"])
            .env("GG_FAKE_RACE_PR", "42")
            .env("GG_FAKE_RACE", race)
            .env("GG_FAKE_RACE_AFTER_FULL_VIEWS", "2")
            .output()
            .unwrap();
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(!output.status.success(), "{race}: {text}");
        assert!(
            text.contains("PR #42 changed identity before merged completion"),
            "{race}: {text}"
        );
        let config: Value = serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
        let saved = &config["stacks"]["land-wait"];
        assert!(saved["mrs"]["c-1111111"].is_null(), "{race}: {saved}");
        assert_eq!(saved["mrs"]["c-2222222"], 42, "{race}: {saved}");
        assert_eq!(saved["mrs"]["c-3333333"], 43, "{race}: {saved}");
        assert!(
            saved["land_maintenance"]["c-2222222"].is_object(),
            "{race}: {saved}"
        );
        assert_eq!(direct_merge_requests(&fixture, false), 0, "{race}: {text}");
        assert_eq!(
            fs::read_to_string(fixture.retarget_fail.with_extension("edits"))
                .unwrap()
                .lines()
                .count(),
            1,
            "{race}: {text}"
        );
        for operation in ["authority-rebases", "authority-pushes"] {
            assert_eq!(
                fs::read_to_string(fake_bin.join(operation))
                    .unwrap()
                    .lines()
                    .count(),
                1,
                "{race}: duplicate {operation}: {text}"
            );
        }
        assert_eq!(
            fs::read_to_string(fixture.pr_view_calls.with_extension("full42"))
                .unwrap()
                .trim(),
            "4",
            "{race}: repeated completion validation must reread the full identity"
        );
    }
}

#[cfg(unix)]
#[test]
fn test_land_provider_merged_completion_ignores_the_local_entry_ref() {
    let fallback = WaitingLandFixture::new();
    fs::write(&fallback.merged, "already merged\n").unwrap();
    let output = fallback
        .land_command(&["land", "--jsonl", "--admin", "--no-clean"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let config = final_replacement_config(&fallback);
    assert!(config["stacks"]["land-wait"]["mrs"]["c-1111111"].is_null());
    assert!(land_operation_records(&fallback.repo_path).is_empty());

    for symbolic in [false, true] {
        let fixture = WaitingLandFixture::new();
        let ref_path = fixture
            .repo_path
            .join(".git/refs/heads/testuser/land-wait--c-1111111");
        if symbolic {
            fs::write(&ref_path, "ref: refs/heads/testuser/land-wait\n").unwrap();
        } else {
            run_git(
                &fixture.repo_path,
                &["tag", "-a", "published-tag", "-m", "published tag"],
            );
            let (_, tag_oid) = run_git(&fixture.repo_path, &["rev-parse", "published-tag"]);
            fs::write(&ref_path, format!("{}\n", tag_oid.trim())).unwrap();
        }
        fs::write(&fixture.merged, "already merged\n").unwrap();

        // The local entry ref is not part of a merged review's identity
        // (spec W2), so an unusual local ref no longer blocks completion.
        let output = fixture
            .land_command(&["land", "--jsonl", "--admin", "--no-clean"])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "symbolic={symbolic}: {}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let config = final_replacement_config(&fixture);
        assert!(
            config["stacks"]["land-wait"]["mrs"]["c-1111111"].is_null(),
            "symbolic={symbolic}"
        );
        assert_eq!(direct_merge_requests(&fixture, false), 0);
    }
}

#[cfg(unix)]
#[test]
fn test_land_jsonl_default_scope_uses_refreshed_state_for_selection() {
    let fixture = WaitingLandFixture::new();
    fixture.add_second_entry();
    fixture.make_first_entry_terminal_after_refresh();

    let output = fixture
        .start_land_with_args(&["land", "--jsonl", "--admin", "--no-clean"])
        .wait_with_output()
        .expect("wait for land");
    let stdout = String::from_utf8(output.stdout).expect("stdout should be UTF-8");
    let stderr = String::from_utf8(output.stderr).expect("stderr should be UTF-8");
    assert!(output.status.success(), "land failed: {stderr}\n{stdout}");
    assert!(stderr.trim().is_empty(), "unexpected stderr: {stderr}");

    let events = stdout
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).expect("parse JSONL event"))
        .collect::<Vec<_>>();
    let entries = events
        .iter()
        .filter(|event| event["event"] == "entry")
        .collect::<Vec<_>>();
    assert_eq!(events.first().unwrap()["total_entries"], 1);
    assert_eq!(
        entries.len(),
        1,
        "default land emitted too many entries: {stdout}"
    );
    assert_eq!(entries[0]["action"], "merged", "{stdout}");
    assert_eq!(entries[0]["pr_number"], 41);
}

#[cfg(unix)]
#[test]
fn test_land_jsonl_unapproved_entry_emits_error_outcome() {
    let fixture = WaitingLandFixture::new();
    fixture.mark_unapproved();

    let output = fixture
        .start_land_with_args(&["land", "--jsonl", "--no-clean"])
        .wait_with_output()
        .expect("wait for land");
    let stdout = String::from_utf8(output.stdout).expect("stdout should be UTF-8");
    let stderr = String::from_utf8(output.stderr).expect("stderr should be UTF-8");
    assert!(output.status.success(), "land failed: {stderr}");
    assert!(stderr.trim().is_empty(), "unexpected stderr: {stderr}");

    let events = stdout
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).expect("parse JSONL event"))
        .collect::<Vec<_>>();
    let entry = events
        .iter()
        .find(|event| event["event"] == "entry")
        .expect("unapproved PR should emit an entry outcome");
    assert_eq!(entry["status"], "error");
    assert_eq!(entry["action"], "error");
    assert!(entry["error"]
        .as_str()
        .is_some_and(|error| error.contains("is not approved")));
    assert_eq!(events.last().unwrap()["status"], "error");
}

#[cfg(unix)]
#[test]
fn test_land_all_rechecks_approval_before_each_remote_mutation() {
    for (variant, merge_train, extra_args) in [
        ("merge train", true, &[][..]),
        ("auto-merge", false, &["--auto-merge"][..]),
        ("direct merge with GitLab admin", false, &["--admin"][..]),
    ] {
        let fixture = WaitingLandFixture::new();
        fixture.use_gitlab_provider();
        if merge_train {
            fixture.enable_gitlab_merge_trains();
        }
        fs::write(&fixture.approval_regress, "1\n").expect("regress approval");

        let mut args = vec!["land", "--all", "--jsonl", "--no-clean"];
        args.extend_from_slice(extra_args);
        let output = fixture
            .start_land_with_args(&args)
            .wait_with_output()
            .expect("wait for land");
        let stdout = String::from_utf8(output.stdout).expect("stdout should be UTF-8");
        let stderr = String::from_utf8(output.stderr).expect("stderr should be UTF-8");
        assert!(output.status.success(), "{variant}: stderr={stderr}");
        assert!(
            stderr.trim().is_empty(),
            "{variant}: unexpected stderr: {stderr}"
        );

        let events = stdout
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).expect("parse JSONL event"))
            .collect::<Vec<_>>();
        let entry = events
            .iter()
            .find(|event| event["event"] == "entry")
            .expect("approval regression should emit an entry");
        assert_eq!(entry["action"], "error", "{variant}: {stdout}");
        assert!(
            entry["error"]
                .as_str()
                .is_some_and(|error| error.contains("is not approved")),
            "{variant}: {stdout}"
        );
        assert_eq!(events.last().unwrap()["status"], "error", "{variant}");
        assert_eq!(
            fs::read_to_string(format!("{}.calls", fixture.approval_regress.display()))
                .expect("approval call count")
                .trim(),
            "2",
            "{variant}: initial refresh and final seam must each check approval"
        );
        assert!(
            !fixture.queued.exists(),
            "{variant}: remote queue was mutated"
        );
        assert!(
            !fixture.merged.exists(),
            "{variant}: remote merge was mutated"
        );
        assert!(
            land_operation_records(&fixture.repo_path).is_empty(),
            "{variant}: approval refusal must not touch a Land operation"
        );
    }
}

#[cfg(unix)]
#[test]
fn test_land_gitlab_auto_merge_all_wait_rechecks_approval_before_queue() {
    let fixture = WaitingLandFixture::new();
    fixture.use_gitlab_provider();
    fs::write(&fixture.approval_regress, "1\n").expect("regress second approval lookup");

    let output = fixture
        .land_command(&[
            "land",
            "--all",
            "--wait",
            "--auto-merge",
            "--jsonl",
            "--no-clean",
        ])
        .output()
        .expect("run land");
    let stdout = String::from_utf8(output.stdout).expect("land stdout");
    let summary: Value = serde_json::from_str(stdout.lines().last().expect("summary event"))
        .expect("parse summary event");

    assert!(!fixture.queued.exists(), "queued marker exists: {summary}");
    assert_eq!(summary["error"], "MR !41 is not approved", "{summary}");
    assert_eq!(
        fs::read_to_string(format!("{}.calls", fixture.approval_regress.display()))
            .expect("approval call count")
            .trim(),
        "2"
    );
    assert!(land_operation_records(&fixture.repo_path).is_empty());
    assert!(gitlab_landing_attempt(&fixture.repo_path).is_none());
}

#[cfg(unix)]
#[test]
fn test_land_gitlab_merge_train_wait_rechecks_approval_after_validation_before_initial_queue() {
    let fixture = WaitingLandFixture::new();
    fixture.use_gitlab_provider();
    fixture.enable_gitlab_merge_trains();
    fs::write(&fixture.approval_regress, "after-validation\n").expect("regress approval");
    fs::write(
        &fixture.landing_request_fail,
        "merge-train-applied-response-fail\n",
    )
    .expect("terminate a would-be queue request");

    let output = fixture
        .land_command(&["land", "--wait", "--jsonl", "--no-clean"])
        .output()
        .expect("run land");
    let stdout = String::from_utf8(output.stdout).expect("land stdout");
    let stderr = String::from_utf8(output.stderr).expect("land stderr");
    assert!(output.status.success(), "land failed: {stderr}");
    assert!(stderr.is_empty(), "unexpected stderr: {stderr}");
    let summary: Value = serde_json::from_str(stdout.lines().last().expect("summary event"))
        .expect("parse summary event");
    assert_eq!(summary["event"], "summary", "{summary}");
    assert_eq!(summary["status"], "error", "{summary}");
    let config: Value = serde_json::from_slice(
        &fs::read(fixture.repo_path.join(".git/gg/config.json")).expect("read config"),
    )
    .expect("parse config");

    assert_eq!(
        serde_json::json!({
            "error": summary["error"],
            "queue_post_marker": fixture.queued.exists(),
            "queue_post_attempt": std::path::PathBuf::from(format!("{}.attempts", fixture.queued.display())).exists(),
            "gitlab_landing_attempt": crate::helpers::gitlab_landing_attempt(&config, "land-wait"),
            "gitlab_merge_train_queue_attempt": crate::helpers::gitlab_merge_train_queue_attempt(&config, "land-wait"),
            "land_operation_records": land_operation_records(&fixture.repo_path),
            "validation_order": fs::read_to_string(format!("{}.order", fixture.approval_regress.display())).expect("validation order"),
            "validation_reads": fs::read_to_string(format!("{}.raw-reads", fixture.approval_regress.display())).expect("validation reads"),
        }),
        serde_json::json!({
            "error": "MR !41 is not approved",
            "queue_post_marker": false,
            "queue_post_attempt": false,
            "gitlab_landing_attempt": null,
            "gitlab_merge_train_queue_attempt": null,
            "land_operation_records": [],
            // Capture, queue validation, and the mutation-adjacent identity
            // re-read all precede the final approval recheck.
            "validation_order": "approval:0\napproval:0\napproval:0\nvalidation:1\nvalidation:2\nvalidation:3\nvalidation:4\napproval:4\n",
            "validation_reads": "4\n",
        })
    );
}

#[cfg(unix)]
#[test]
fn test_land_jsonl_draft_entry_emits_error_status() {
    let fixture = WaitingLandFixture::new();
    fixture.mark_draft();

    let output = fixture
        .start_land_with_args(&["land", "--jsonl", "--admin", "--no-clean"])
        .wait_with_output()
        .expect("wait for land");
    let stdout = String::from_utf8(output.stdout).expect("stdout should be UTF-8");
    let stderr = String::from_utf8(output.stderr).expect("stderr should be UTF-8");
    assert!(output.status.success(), "land failed: {stderr}");
    assert!(stderr.trim().is_empty(), "unexpected stderr: {stderr}");

    let events = stdout
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).expect("parse JSONL event"))
        .collect::<Vec<_>>();
    let entry = events
        .iter()
        .find(|event| event["event"] == "entry")
        .expect("draft PR should emit an entry outcome");
    assert_eq!(entry["status"], "error");
    assert_eq!(entry["action"], "skipped_draft");
    assert!(entry["error"]
        .as_str()
        .is_some_and(|error| error.contains("is a draft")));
}

#[cfg(unix)]
#[test]
fn test_land_jsonl_closed_entry_marks_warning_status() {
    let fixture = WaitingLandFixture::new();
    fixture.mark_closed();

    let output = fixture
        .start_land_with_args(&["land", "--jsonl", "--admin", "--no-clean"])
        .wait_with_output()
        .expect("wait for land");
    let stdout = String::from_utf8(output.stdout).expect("stdout should be UTF-8");
    let stderr = String::from_utf8(output.stderr).expect("stderr should be UTF-8");
    assert!(output.status.success(), "land failed: {stderr}");
    assert!(stderr.trim().is_empty(), "unexpected stderr: {stderr}");

    let events = stdout
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).expect("parse JSONL event"))
        .collect::<Vec<_>>();
    let entry = events
        .iter()
        .find(|event| event["event"] == "entry")
        .expect("closed PR should emit an entry outcome");
    assert_eq!(entry["status"], "warning");
    assert_eq!(entry["action"], "skipped_closed");

    let summary = events.last().unwrap();
    assert_eq!(summary["status"], "warning");
    assert!(summary["warnings"]
        .as_array()
        .expect("warnings must be an array")
        .iter()
        .any(|warning| warning
            .as_str()
            .is_some_and(|warning| warning.contains("is closed"))));
}

#[cfg(unix)]
#[test]
fn test_land_jsonl_reports_retarget_failure_as_error_without_marker() {
    let fixture = WaitingLandFixture::new();
    fixture.add_second_entry();
    fixture.fail_retargeting();
    fixture.release_ci();

    let output = fixture
        .start_land_with_args(&["land", "--jsonl", "--admin", "--no-clean"])
        .wait_with_output()
        .expect("wait for land");
    let stdout = String::from_utf8(output.stdout).expect("stdout should be UTF-8");
    let stderr = String::from_utf8(output.stderr).expect("stderr should be UTF-8");

    let summary: Value = serde_json::from_str(stdout.lines().last().expect("summary event"))
        .expect("parse summary event");
    assert_eq!(summary["event"], "summary");
    assert_eq!(
        summary["status"], "error",
        "a failed retarget is not success: {summary}"
    );
    // The failed edit left the base unchanged, so the same run settles it:
    // nothing was changed and no marker is kept.
    assert!(
        summary["error"].as_str().is_some_and(|error| {
            error.contains("retarget of PR #42 to main failed")
                && error.contains("nothing was changed, rerun `gg land`")
                && !error.contains("attempt marker")
        }),
        "summary must report the retarget failure: {summary}\n{stderr}"
    );
    assert_eq!(summary["landed"][0]["action"], "merged", "{summary}");
    assert_eq!(journal_entries(&fixture), []);
}

#[cfg(unix)]
#[test]
fn test_land_retarget_reads_back_committed_operation_after_clearing_its_entry() {
    let fixture = WaitingLandFixture::new();
    fixture.add_second_entry();
    fixture.release_ci();
    let ready = fixture.repo_path.join("maintenance-operation-saved-ready");
    let release = fixture
        .repo_path
        .join("maintenance-operation-saved-release");
    let mut command =
        fixture.land_command(&["land", "--json", "--admin", "--no-clean", "--no-rebase"]);
    command
        .env("GG_TEST_MAINTENANCE_OPERATION_SAVED_READY", &ready)
        .env("GG_TEST_MAINTENANCE_OPERATION_SAVED_RELEASE", &release);
    let land = ProcessGroupGuard::spawn(&mut command)
        .expect("start Land at the maintenance operation save boundary");

    wait_for_file(&ready);
    let operation_id = fs::read_to_string(&ready).expect("read maintenance operation ID");
    let operation_path = fixture
        .repo_path
        .join(format!(".git/gg/operations/{operation_id}.json"));
    let operation_bytes = fs::read(&operation_path).expect("read saved maintenance operation");
    let operation: Value =
        serde_json::from_slice(&operation_bytes).expect("parse saved maintenance operation");
    // The retarget is the invocation record's last checkpoint.
    let operation = crate::helpers::operation_segments(&operation)
        .pop()
        .expect("retarget segment");
    let config_path = fixture.repo_path.join(".git/gg/config.json");
    let checkpoint_config = fs::read(&config_path).expect("read checkpoint config");
    let checkpoint: Value =
        serde_json::from_slice(&checkpoint_config).expect("parse checkpoint config");
    let entries = checkpoint["pending_remote_changes"].clone();

    assert_eq!(operation["kind"], "land", "{operation}");
    assert_eq!(operation["status"], "committed", "{operation}");
    assert_eq!(operation["touched_remote"], true, "{operation}");
    assert!(
        operation["refs_after"]
            .as_array()
            .is_some_and(|refs| !refs.is_empty()),
        "{operation}"
    );
    assert_eq!(
        operation["remote_effects"],
        serde_json::json!([{"kind":"pr_base_updated","number":42,"base":"main"}]),
        "{operation}"
    );
    assert!(
        fixture.retarget_fail.with_extension("applied").exists(),
        "retarget was not applied"
    );
    assert_eq!(
        fs::read_to_string(format!("{}.edits", fixture.retarget_fail.display()))
            .expect("read retarget edits")
            .lines()
            .count(),
        1,
        "retarget must execute exactly once"
    );

    fs::remove_file(&operation_path).expect("remove cited operation before required read-back");
    fs::write(&release, "release\n").expect("release maintenance operation checkpoint");
    let output = land
        .wait_with_output_timeout(Duration::from_secs(30))
        .expect("wait for Land");
    fs::write(&operation_path, &operation_bytes).expect("restore cited operation record");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    // The effect was durable in the operation record before the journal
    // entry was cleared; finalization and its read-back come after.
    assert!(
        entries
            .as_array()
            .is_none_or(|entries| !entries.iter().any(|e| e["kind"] == "land_maintenance")),
        "{entries}"
    );
    assert!(!output.status.success(), "read-back succeeded: {text}");
    assert!(text.contains(&operation_id), "missing ID: {text}");
    assert_eq!(
        fs::read(&config_path).expect("read config after read-back failure"),
        checkpoint_config,
        "read-back failure advanced or removed the maintenance cursor"
    );
}

#[cfg(unix)]
fn land_maintenance(fixture: &WaitingLandFixture) -> Value {
    let config: Value = serde_json::from_slice(
        &fs::read(fixture.repo_path.join(".git/gg/config.json")).expect("read config"),
    )
    .expect("parse config");
    config["stacks"]["land-wait"]["land_maintenance"].clone()
}

#[cfg(unix)]
#[test]
fn test_land_no_rebase_skips_downstream_branch_rebase() {
    let fixture = WaitingLandFixture::new();
    fixture.add_second_entry();
    fixture.release_ci();
    fixture.fail_downstream_push();

    let output = fixture
        .start_land_with_args(&[
            "land",
            "--all",
            "--jsonl",
            "--admin",
            "--no-clean",
            "--no-rebase",
        ])
        .wait_with_output()
        .expect("wait for land");
    let stdout = String::from_utf8(output.stdout).expect("stdout should be UTF-8");
    let stderr = String::from_utf8(output.stderr).expect("stderr should be UTF-8");
    assert!(output.status.success(), "land failed: {stderr}");

    let summary: Value = serde_json::from_str(stdout.lines().last().expect("summary event"))
        .expect("parse summary event");
    assert_eq!(summary["event"], "summary");
    assert!(
        !summary["warnings"]
            .as_array()
            .expect("warnings must be an array")
            .iter()
            .any(|warning| warning
                .as_str()
                .is_some_and(|warning| warning.contains("Failed to push"))),
        "--no-rebase must not push downstream branches: {summary}"
    );
}

#[test]
fn test_gg_land_help_has_no_rebase() {
    let (_temp_dir, repo_path) = create_test_repo();
    let (success, stdout, _stderr) = run_gg(&repo_path, &["land", "--help"]);

    assert!(success);
    assert!(stdout.contains("--no-rebase"));
}

#[test]
fn test_gg_land_help_has_rebase_if_needed() {
    let (_temp_dir, repo_path) = create_test_repo();
    let (success, stdout, _stderr) = run_gg(&repo_path, &["land", "--help"]);

    assert!(success);
    assert!(stdout.contains("--rebase-if-needed"));
}

#[test]
fn test_gg_land_rejects_no_rebase_with_rebase_if_needed() {
    let (_temp_dir, repo_path) = create_test_repo();
    let (success, _stdout, stderr) =
        run_gg(&repo_path, &["land", "--no-rebase", "--rebase-if-needed"]);

    assert!(
        !success,
        "--no-rebase and --rebase-if-needed should conflict"
    );
    assert!(stderr.contains("cannot be used with"), "{stderr}");
}

#[cfg(unix)]
#[test]
fn test_land_jsonl_reports_downstream_push_failure_as_error_without_marker() {
    let fixture = WaitingLandFixture::new();
    fixture.add_second_entry();
    fixture.release_ci();
    fixture.fail_downstream_push();

    let output = fixture
        .start_land_with_args(&["land", "--all", "--jsonl", "--admin", "--no-clean"])
        .wait_with_output()
        .expect("wait for land");
    let stdout = String::from_utf8(output.stdout).expect("stdout should be UTF-8");

    let summary: Value = serde_json::from_str(stdout.lines().last().expect("summary event"))
        .expect("parse summary event");
    assert_eq!(summary["event"], "summary");
    assert_eq!(
        summary["status"], "error",
        "a failed push is not success: {summary}"
    );
    assert!(
        summary["error"].as_str().is_some_and(|error| {
            error.contains("force-push of testuser/land-wait--c-2222222 failed")
                && error.contains("nothing was changed, rerun `gg land`")
        }),
        "summary must report the push failure: {summary}"
    );
    assert!(
        summary["warnings"].as_array().unwrap().is_empty(),
        "the push failure must not be downgraded to a warning: {summary}"
    );
    // The remote still holds the pre-rebase tip, so the same run settles it.
    assert_eq!(journal_entries(&fixture), []);
}

#[cfg(unix)]
#[test]
fn test_land_jsonl_reports_provider_scan_failure() {
    let fixture = WaitingLandFixture::new();
    fixture.add_second_entry();
    fixture.fail_cleanup_provider_after_first_view();
    fs::write(&fixture.merged, "already merged\n").expect("mark first PR merged");
    let output = fixture
        .land_command(&["land", "--all", "--jsonl", "--no-clean"])
        .env("GG_FAKE_PROVIDER_FAIL_NUMBER", "42")
        .output()
        .expect("wait for land");
    let stdout = String::from_utf8(output.stdout).expect("stdout should be UTF-8");
    let stderr = String::from_utf8(output.stderr).expect("stderr should be UTF-8");
    assert!(output.status.success(), "land failed: {stderr}");
    assert!(stderr.trim().is_empty(), "unexpected stderr: {stderr}");

    let summary: Value = serde_json::from_str(stdout.lines().last().expect("summary event"))
        .expect("parse summary event");
    assert_eq!(summary["event"], "summary");
    assert_eq!(summary["status"], "error");
    assert!(
        summary["error"]
            .as_str()
            .is_some_and(|error| error.contains("Failed to fetch PR #")),
        "summary should include provider scan failure: {summary}"
    );
    assert!(
        stdout.lines().any(|line| {
            let event: Value = serde_json::from_str(line).expect("parse JSONL event");
            event["event"] == "entry" && event["status"] == "error" && event["pr_number"] == 42
        }),
        "provider scan failure should emit an entry outcome: {stdout}"
    );
}

#[cfg(unix)]
#[test]
fn test_land_gitlab_wait_reads_ci_from_the_head_pipeline_not_the_older_pipeline_field() {
    // `glab mr view` reports both `head_pipeline` and GitLab's older `pipeline` field, and the
    // two can name different pipelines. `land --wait` must keep waiting while the head pipeline
    // runs, whatever the older field says.
    let fixture = WaitingLandFixture::new();
    fixture.use_gitlab_provider();
    fixture.set_glab_pipeline_status("running");
    fixture.set_glab_mr_pipeline_status("success");

    let mut land =
        fixture.start_land_with_args(&["land", "--all", "--wait", "--jsonl", "--no-clean"]);
    let stdout = land.stdout.take().expect("capture land stdout");
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut reader = BufReader::new(stdout);
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap_or(0) == 0 {
                let _ = sender.send(None);
                return;
            }
            let event: Value = serde_json::from_str(line.trim_end()).expect("parse JSONL event");
            if matches!(event["event"].as_str(), Some("wait" | "entry" | "summary")) {
                let _ = sender.send(Some(event));
                return;
            }
        }
    });
    let first = receiver.recv_timeout(Duration::from_secs(30));
    let _ = land.kill();
    let output = land.wait_with_output().expect("collect land");
    let event = first
        .expect("land emitted no wait, entry or summary event")
        .unwrap_or_else(|| {
            panic!(
                "land exited without an event: {}",
                String::from_utf8_lossy(&output.stderr)
            )
        });
    assert_eq!(
        event["event"], "wait",
        "land must wait for the head pipeline: {event}"
    );
    assert_eq!(event["ci_status"], "running", "{event}");
    assert!(
        !fixture.merged.with_extension("glab").exists(),
        "an MR whose head pipeline is still running must not be merged"
    );
}

#[cfg(unix)]
#[test]
fn test_land_gitlab_jsonl_admin_emits_no_human_warning() {
    let fixture = WaitingLandFixture::new();
    fixture.use_gitlab_provider();

    let output = fixture
        .start_land_with_args(&["land", "--all", "--jsonl", "--admin", "--no-clean"])
        .wait_with_output()
        .expect("wait for land");
    let stdout = String::from_utf8(output.stdout).expect("stdout should be UTF-8");
    let stderr = String::from_utf8(output.stderr).expect("stderr should be UTF-8");
    assert!(output.status.success(), "land failed: {stderr}");
    assert!(
        fixture.merged.with_extension("glab").exists(),
        "fake GitLab MR should be merged"
    );
    assert!(stderr.trim().is_empty(), "unexpected stderr: {stderr}");
    assert!(
        stdout
            .lines()
            .all(|line| serde_json::from_str::<Value>(line).is_ok()),
        "every JSONL line must parse: {stdout}"
    );
}

#[cfg(unix)]
#[test]
fn test_land_gitlab_auto_merge_jsonl_reports_single_entry_total() {
    let fixture = WaitingLandFixture::new();
    fixture.use_gitlab_provider();
    fixture.add_second_entry();

    let output = fixture
        .start_land_with_args(&["land", "--all", "--jsonl", "--auto-merge", "--no-clean"])
        .wait_with_output()
        .expect("wait for land");
    let stdout = String::from_utf8(output.stdout).expect("stdout should be UTF-8");
    let stderr = String::from_utf8(output.stderr).expect("stderr should be UTF-8");
    assert!(output.status.success(), "land failed: {stderr}");
    assert!(stderr.trim().is_empty(), "unexpected stderr: {stderr}");

    let start: Value =
        serde_json::from_str(stdout.lines().next().expect("start event")).expect("parse start");
    assert_eq!(start["event"], "start");
    assert_eq!(start["total_entries"], 1);

    let summary: Value = serde_json::from_str(stdout.lines().last().expect("summary event"))
        .expect("parse summary event");
    assert_eq!(summary["event"], "summary");
    assert_eq!(summary["remaining"], 2);
}

#[cfg(unix)]
#[test]
fn test_land_gitlab_merge_train_jsonl_reports_single_entry_total_without_wait() {
    let fixture = WaitingLandFixture::new();
    fixture.use_gitlab_provider();
    fixture.enable_gitlab_merge_trains();
    fixture.add_second_entry();

    let output = fixture
        .start_land_with_args(&["land", "--all", "--jsonl", "--no-clean"])
        .wait_with_output()
        .expect("wait for land");
    let stdout = String::from_utf8(output.stdout).expect("stdout should be UTF-8");
    let stderr = String::from_utf8(output.stderr).expect("stderr should be UTF-8");
    assert!(output.status.success(), "land failed: {stderr}");
    assert!(stderr.trim().is_empty(), "unexpected stderr: {stderr}");

    let start: Value =
        serde_json::from_str(stdout.lines().next().expect("start event")).expect("parse start");
    assert_eq!(start["event"], "start");
    assert_eq!(start["total_entries"], 1);

    let summary: Value = serde_json::from_str(stdout.lines().last().expect("summary event"))
        .expect("parse summary event");
    assert_eq!(summary["event"], "summary");
    assert_eq!(summary["remaining"], 2);
}

#[cfg(unix)]
#[test]
fn test_land_jsonl_clean_silences_provider_lookup_debug() {
    let fixture = WaitingLandFixture::new();
    fs::write(&fixture.merged, "already merged\n").expect("mark fake PR merged");
    fixture.fail_cleanup_provider_after_first_view();

    let output = fixture
        .start_land_with_args(&["land", "--all", "--jsonl", "--clean"])
        .wait_with_output()
        .expect("wait for land");
    let stdout = String::from_utf8(output.stdout).expect("stdout should be UTF-8");
    let stderr = String::from_utf8(output.stderr).expect("stderr should be UTF-8");
    assert!(output.status.success(), "land failed: {stdout}{stderr}");
    assert!(stderr.trim().is_empty(), "unexpected stderr: {stderr}");
    assert!(
        stdout
            .lines()
            .all(|line| serde_json::from_str::<Value>(line).is_ok()),
        "every JSONL line must parse: {stdout}"
    );
}

#[cfg(unix)]
#[test]
fn test_land_gitlab_jsonl_network_auth_fallback_emits_no_human_warning() {
    let fixture = WaitingLandFixture::new();
    fixture.use_gitlab_provider();
    fixture.fail_auth_with_network_error();

    let output = fixture
        .start_land_with_args(&["land", "--all", "--jsonl", "--admin", "--no-clean"])
        .wait_with_output()
        .expect("wait for land");
    let stdout = String::from_utf8(output.stdout).expect("stdout should be UTF-8");
    let stderr = String::from_utf8(output.stderr).expect("stderr should be UTF-8");
    assert!(output.status.success(), "land failed: {stderr}");
    assert!(stderr.trim().is_empty(), "unexpected stderr: {stderr}");
    assert!(
        stdout
            .lines()
            .all(|line| serde_json::from_str::<Value>(line).is_ok()),
        "every JSONL line must parse: {stdout}"
    );
}

#[cfg(unix)]
#[test]
fn test_land_gitlab_jsonl_records_merge_train_merge_before_stale_stack_error() {
    let fixture = WaitingLandFixture::new();
    fixture.use_gitlab_provider();
    fixture.enable_gitlab_merge_trains();

    let land = fixture.start_land_with_args(&["land", "--all", "--wait", "--jsonl", "--no-clean"]);
    fixture.wait_until_queued();
    fixture.wait_until_polling();

    fs::write(fixture.repo_path.join("new.txt"), "new\n").expect("write new entry");
    run_git(&fixture.repo_path, &["add", "new.txt"]);
    run_git(
        &fixture.repo_path,
        &["commit", "-m", "New entry\n\nGG-ID: c-2222222"],
    );
    fs::write(&fixture.merged, "merged\n").expect("complete fake merge train");

    let output = land.wait_with_output().expect("wait for land");
    let stdout = String::from_utf8(output.stdout).expect("stdout should be UTF-8");
    let stderr = String::from_utf8(output.stderr).expect("stderr should be UTF-8");
    assert!(
        output.status.success(),
        "structured land reports the error in JSONL: stderr={stderr}"
    );
    assert!(stderr.trim().is_empty(), "unexpected stderr: {stderr}");

    let events: Vec<Value> = stdout
        .lines()
        .map(|line| serde_json::from_str(line).expect("every JSONL line must parse"))
        .collect();
    assert!(
        events.iter().any(|event| event["event"] == "entry"
            && event["pr_number"] == 41
            && event["action"] == "merged"),
        "merged entry should be emitted before stale-stack error: {stdout}"
    );
    let summary = events.last().expect("summary event");
    assert_eq!(summary["event"], "summary");
    assert_eq!(summary["landed"][0]["action"], "merged");
    assert_eq!(summary["remaining"], 0);
    assert!(
        summary["error"]
            .as_str()
            .is_some_and(|error| error.contains("Stack changed while gg land was waiting")),
        "summary should still report the stale-stack error: {summary}"
    );
}

#[cfg(unix)]
#[test]
fn test_land_gitlab_merge_train_wait_queues_auto_merge_before_pipeline_passes() {
    let fixture = WaitingLandFixture::new();
    fixture.use_gitlab_provider();
    fixture.enable_gitlab_merge_trains();
    fixture.set_glab_pipeline_status("running");

    let land = fixture.start_land_with_args(&["land", "--all", "--wait", "--jsonl", "--no-clean"]);
    fixture.wait_until_queued();
    let request = fixture.queued_request();
    assert!(
        request.contains("auto_merge=true"),
        "merge-train request must ask GitLab to add the MR when checks pass: {request}"
    );
    assert!(
        request.contains("squash=true"),
        "merge-train request must forward the default squash: {request}"
    );

    fs::write(&fixture.merged, "merged\n").expect("complete fake merge train");
    let output = land.wait_with_output().expect("wait for land");
    let stdout = String::from_utf8(output.stdout).expect("stdout should be UTF-8");
    let stderr = String::from_utf8(output.stderr).expect("stderr should be UTF-8");
    assert!(output.status.success(), "land failed: {stderr}");
    let summary: Value = serde_json::from_str(stdout.lines().last().expect("summary event"))
        .expect("parse summary event");
    assert_eq!(summary["event"], "summary");
    assert_eq!(summary["landed"][0]["action"], "merged", "{summary}");
    assert!(summary["error"].is_null(), "{summary}");
}

#[cfg(unix)]
#[test]
fn test_land_gitlab_merge_train_wait_all_persists_cleanup_between_entries() {
    let fixture = WaitingLandFixture::new();
    fixture.use_gitlab_provider();
    fixture.enable_gitlab_merge_trains();
    fixture.add_second_entry();
    fixture.set_glab_pipeline_status("running");

    let land = fixture.start_land_with_args(&["land", "--all", "--wait", "--jsonl", "--no-clean"]);
    fixture.wait_until_queued();
    fs::write(&fixture.merged, "merged\n").expect("complete fake merge train");

    let output = land.wait_with_output().expect("wait for land");
    let stdout = String::from_utf8(output.stdout).expect("stdout should be UTF-8");
    let stderr = String::from_utf8(output.stderr).expect("stderr should be UTF-8");
    assert!(output.status.success(), "land failed: {stderr}");
    let second_request = fixture.queued_request();
    assert!(
        second_request.contains("merge_trains/merge_requests/42"),
        "the continuation must submit a landing request for the second MR: {second_request}\nstdout: {stdout}\nstderr: {stderr}"
    );

    let config: Value = serde_json::from_slice(
        &fs::read(fixture.repo_path.join(".git/gg/config.json")).expect("read persisted config"),
    )
    .expect("parse persisted config");
    assert!(
        config["stacks"]["land-wait"]["mrs"]
            .get("c-1111111")
            .is_none(),
        "first merged MR mapping must be persisted before continuing: {config}"
    );
    assert!(
        config["stacks"]["land-wait"]["mrs"]
            .get("c-2222222")
            .is_none(),
        "second merged MR mapping must be removed after its own landing: {config}"
    );

    let events: Vec<Value> = stdout
        .lines()
        .map(|line| serde_json::from_str(line).expect("parse JSONL event"))
        .collect();
    assert_eq!(
        events
            .iter()
            .filter(|event| event["event"] == "entry" && event["action"] == "merged")
            .count(),
        2,
        "both merge-train landings must emit a merged entry: {stdout}"
    );

    let records = land_operation_records(&fixture.repo_path);
    assert!(
        records.len() >= 2,
        "expected multiple operation segments: {records:?}"
    );
    assert!(
        records.iter().all(|record| record["status"] == "committed"),
        "all continuation segments must be finalized: {records:?}"
    );
}

#[cfg(unix)]
#[test]
fn test_land_gitlab_starts_missing_pipeline_after_retarget_without_rebasing() {
    for pipeline in ["missing", "running"] {
        let fixture = WaitingLandFixture::new();
        fixture.use_gitlab_provider();
        fixture.enable_gitlab_merge_trains();
        fixture.add_second_entry();
        fs::write(fixture.repo_path.join("fake-retarget-pipeline"), pipeline)
            .expect("set pipeline behavior after the retarget");
        let (ok, original_head) = run_git(&fixture.repo_path, &["rev-parse", "HEAD"]);
        assert!(ok);

        let output = fixture
            .start_land_with_args(&[
                "land",
                "--until",
                "2",
                "--wait",
                "--jsonl",
                "--no-clean",
                "--no-squash",
                "--rebase-if-needed",
            ])
            .wait_with_output()
            .expect("wait for land");
        let stdout = String::from_utf8(output.stdout).expect("land stdout");
        let stderr = String::from_utf8(output.stderr).expect("land stderr");
        let summary: Value = serde_json::from_str(stdout.lines().last().expect("summary event"))
            .expect("parse summary event");
        assert!(output.status.success(), "{pipeline}: {summary}\n{stderr}");
        assert_eq!(summary["landed"][1]["pr_number"], 42, "{summary}");
        assert_eq!(summary["landed"][1]["action"], "merged", "{summary}");
        let (ok, downstream_head) = run_git(
            &fixture.repo_path,
            &["rev-parse", "testuser/land-wait--c-2222222"],
        );
        assert!(ok);
        assert_eq!(downstream_head, original_head, "downstream MR was rebased");
    }
}

#[cfg(unix)]
#[test]
fn test_land_gitlab_refuses_unknown_draft_state_before_starting_pipeline() {
    for pipeline in ["missing-draft", "missing-work-in-progress"] {
        let fixture = WaitingLandFixture::new();
        fixture.use_gitlab_provider();
        fixture.enable_gitlab_merge_trains();
        fixture.add_second_entry();
        let pipeline_state = fixture.repo_path.join("fake-retarget-pipeline");
        fs::write(&pipeline_state, pipeline).expect("set incomplete MR response");

        let output = fixture
            .start_land_with_args(&[
                "land",
                "--until",
                "2",
                "--wait",
                "--jsonl",
                "--no-clean",
                "--no-squash",
                "--rebase-if-needed",
            ])
            .wait_with_output()
            .expect("wait for land");
        let stdout = String::from_utf8(output.stdout).expect("land stdout");
        let summary: Value = serde_json::from_str(stdout.lines().last().expect("summary event"))
            .expect("parse summary event");
        let started = std::path::PathBuf::from(format!("{}.started", pipeline_state.display()));

        assert_eq!(summary["status"], "error", "{pipeline}: {summary}");
        assert!(
            summary["error"]
                .as_str()
                .or_else(|| summary["message"].as_str())
                .is_some_and(|error| error.contains("Failed to parse MR !42")),
            "{pipeline}: {summary}"
        );
        assert!(
            !started.exists(),
            "{pipeline}: pipeline must not be started"
        );
        assert!(
            !fixture.queued_request().contains("merge_requests/42"),
            "{pipeline}: MR !42 must not be queued"
        );
    }
}

#[cfg(unix)]
#[test]
fn test_land_gitlab_revalidates_draft_state_before_every_remote_mutation_path() {
    for mode in ["direct", "merge-train", "no-squash"] {
        let fixture = WaitingLandFixture::new();
        fixture.use_gitlab_provider();
        let landing_state = fixture.repo_path.join("fake-retarget-pipeline");
        fs::write(&landing_state, "missing-draft-on-landing")
            .expect("omit draft state during the final pre-mutation lookup");

        if mode == "merge-train" {
            fixture.enable_gitlab_merge_trains();
        }
        if mode == "no-squash" {
            fs::write(&fixture.squash_option, "default_on").expect("set fake squash option");
            fs::write(&fixture.mr_squash, "on\n").expect("enable fake MR squash");
        }
        let args = if mode == "no-squash" {
            vec!["land", "--json", "--no-clean", "--no-squash"]
        } else {
            vec!["land", "--json", "--no-clean"]
        };

        let output = fixture
            .start_land_with_args(&args)
            .wait_with_output()
            .expect("wait for land");
        let stdout = String::from_utf8(output.stdout).expect("land stdout");
        let stderr = String::from_utf8(output.stderr).expect("land stderr");

        assert!(!output.status.success(), "{mode}: {stdout}");
        assert!(
            format!("{stdout}{stderr}").contains("missing field `draft`"),
            "{mode}: the failure must report unknown draft state: stdout={stdout} stderr={stderr}"
        );
        assert!(!fixture.queued.exists(), "{mode}: MR must not be queued");
        assert!(!fixture.merged.exists(), "{mode}: MR must not be merged");
        assert!(
            !fixture.squash_disabled.exists(),
            "{mode}: MR squash must not be changed"
        );
    }
}

#[cfg(unix)]
#[test]
fn test_land_gitlab_rejects_unsafe_state_transitions_before_remote_mutation() {
    for (mode, expected_error) in [
        ("draft-on-landing", "draft or work in progress"),
        ("closed-on-landing", "is not open"),
        ("target-mismatch-on-landing", "targets 'other-base'"),
    ] {
        let fixture = WaitingLandFixture::new();
        fixture.use_gitlab_provider();
        fs::write(fixture.repo_path.join("fake-retarget-pipeline"), mode)
            .expect("change MR state during final pre-mutation lookup");

        let output = fixture
            .start_land_with_args(&["land", "--json", "--no-clean"])
            .wait_with_output()
            .expect("wait for land");
        let stdout = String::from_utf8(output.stdout).expect("land stdout");
        let stderr = String::from_utf8(output.stderr).expect("land stderr");

        assert!(!output.status.success(), "{mode}: {stdout}");
        assert!(
            format!("{stdout}{stderr}").contains(expected_error),
            "{mode}: stdout={stdout} stderr={stderr}"
        );
        assert!(!fixture.queued.exists(), "{mode}: MR must not be queued");
        assert!(!fixture.merged.exists(), "{mode}: MR must not be merged");
        assert!(
            !fixture.squash_disabled.exists(),
            "{mode}: MR squash must not be changed"
        );
    }
}

#[cfg(unix)]
#[test]
fn test_land_gitlab_auto_merge_rejects_unknown_or_unsafe_state_before_mutation() {
    for (mode, expected_error) in [
        ("draft-on-landing", "draft or work in progress"),
        ("closed-on-landing", "is not open"),
        ("target-mismatch-on-landing", "targets 'other-base'"),
        ("missing-draft-on-landing", "missing field `draft`"),
        ("malformed-draft-on-landing", "invalid type"),
    ] {
        let fixture = WaitingLandFixture::new();
        fixture.use_gitlab_provider();
        fs::write(fixture.repo_path.join("fake-retarget-pipeline"), mode)
            .expect("change MR state during final pre-mutation lookup");

        let output = fixture
            .start_land_with_args(&["land", "--json", "--auto-merge", "--no-clean"])
            .wait_with_output()
            .expect("wait for land");
        let stdout = String::from_utf8(output.stdout).expect("land stdout");
        let stderr = String::from_utf8(output.stderr).expect("land stderr");

        assert!(!output.status.success(), "{mode}: {stdout}");
        assert!(
            format!("{stdout}{stderr}").contains(expected_error),
            "{mode}: stdout={stdout} stderr={stderr}"
        );
        assert!(!fixture.queued.exists(), "{mode}: MR must not be queued");
        assert!(
            land_operation_records(&fixture.repo_path).is_empty(),
            "{mode}: validation failure must not create an operation"
        );
    }
}

#[cfg(unix)]
#[test]
fn test_land_gitlab_wait_validation_failure_leaves_no_pending_operation() {
    let fixture = WaitingLandFixture::new();
    fixture.use_gitlab_provider();
    fixture.enable_gitlab_merge_trains();
    fs::write(
        fixture.repo_path.join("fake-retarget-pipeline"),
        "missing-draft-on-landing",
    )
    .expect("omit draft during the authoritative post-readiness lookup");

    let output = fixture
        .start_land_with_args(&["land", "--wait", "--jsonl", "--no-clean"])
        .wait_with_output()
        .expect("wait for land");
    let stdout = String::from_utf8(output.stdout).expect("land stdout");
    assert!(
        stdout.contains("missing field `draft`"),
        "validation failure must be reported: {stdout}"
    );
    assert!(!fixture.queued.exists(), "MR must not be queued");
    assert!(
        land_operation_records(&fixture.repo_path).is_empty(),
        "post-readiness validation failure must not create a pending operation"
    );
}

#[cfg(unix)]
#[test]
fn test_land_gitlab_no_squash_view_failure_leaves_no_pending_operation() {
    let fixture = WaitingLandFixture::new();
    fixture.use_gitlab_provider();
    fs::write(&fixture.squash_option, "default_on").expect("set fake squash option");
    fs::write(&fixture.mr_squash, "on\n").expect("enable fake MR squash");
    fs::write(
        fixture.repo_path.join("fake-retarget-pipeline"),
        "malformed-squash-view",
    )
    .expect("malform the permissive squash-state lookup");

    let output = fixture
        .start_land_with_args(&["land", "--json", "--no-clean", "--no-squash"])
        .wait_with_output()
        .expect("wait for land");
    let stdout = String::from_utf8(output.stdout).expect("land stdout");
    let stderr = String::from_utf8(output.stderr).expect("land stderr");

    let summary: Value = serde_json::from_str(stdout.trim()).expect("land summary");
    assert!(
        summary["land"]["error"]
            .as_str()
            .or_else(|| summary["error"].as_str())
            .is_some_and(|error| error.contains("Failed to parse MR !41")),
        "{summary}"
    );
    assert!(format!("{stdout}{stderr}").contains("Failed to parse MR !41"));
    assert!(!fixture.squash_disabled.exists());
    assert!(!fixture.queued.exists());
    assert!(land_operation_records(&fixture.repo_path).is_empty());
}

#[cfg(unix)]
#[test]
fn test_land_gitlab_requeue_revalidates_state_and_creates_no_pending_operation() {
    let fixture = WaitingLandFixture::new();
    fixture.use_gitlab_provider();
    fixture.enable_gitlab_merge_trains();
    fixture.set_glab_pipeline_status("running");

    let land = fixture.start_land_with_args(&["land", "--all", "--wait", "--jsonl", "--no-clean"]);
    fixture.wait_until_queued();
    fs::write(
        fixture.repo_path.join("fake-retarget-pipeline"),
        "draft-on-requeue",
    )
    .expect("make the MR draft before requeue");
    fixture.push_and_cancel_auto_merge();

    let output = land.wait_with_output().expect("wait for land");
    let stdout = String::from_utf8(output.stdout).expect("land stdout");
    let summary: Value = serde_json::from_str(stdout.lines().last().expect("summary event"))
        .expect("parse summary event");
    assert_eq!(summary["event"], "summary");
    assert!(
        summary["error"]
            .as_str()
            .is_some_and(|error| error.contains("draft or work in progress")),
        "{summary}"
    );
    assert!(!fixture.requeued.exists(), "unsafe MR must not be requeued");
    let records = land_operation_records(&fixture.repo_path);
    assert_eq!(
        records.len(),
        1,
        "only the initial queue may be recorded: {records:?}"
    );
    assert_eq!(records[0]["status"], "committed");
    assert_eq!(records[0]["touched_remote"], true);
}

#[cfg(unix)]
#[test]
fn test_land_gitlab_merge_train_requeue_rechecks_approval_after_final_validation() {
    let fixture = WaitingLandFixture::new();
    fixture.use_gitlab_provider();
    fixture.enable_gitlab_merge_trains();
    fixture.set_glab_pipeline_status("running");
    fs::write(&fixture.approval_regress, "after-requeue-validation\n").unwrap();
    fs::write(&fixture.landing_request_fail, "requeue-merge\n").unwrap();
    let args = ["land", "--wait", "--admin", "--jsonl", "--no-clean"];
    let land = fixture.start_land_with_args(&args);
    fixture.wait_until_queued();
    fixture.push_and_cancel_auto_merge();
    let output = land.wait_with_output().expect("wait for land");
    let stdout = String::from_utf8(output.stdout).expect("land stdout");
    let stderr = String::from_utf8(output.stderr).expect("land stderr");
    assert!(output.status.success(), "land failed: {stderr}");
    assert!(stderr.is_empty(), "unexpected stderr: {stderr}");
    let summary: Value = serde_json::from_str(stdout.lines().last().unwrap()).unwrap();
    let config_bytes = fs::read(fixture.repo_path.join(".git/gg/config.json")).unwrap();
    let config: Value = serde_json::from_slice(&config_bytes).unwrap();
    let records = land_operation_records(&fixture.repo_path);
    let post_attempt = format!("{}.attempts", fixture.landing_request_fail.display());
    assert!(
        !Path::new(&post_attempt).exists(),
        "requeue POST occurred: config={config} records={records:?}"
    );
    assert_eq!(summary["event"], "summary");
    assert_eq!(summary["status"], "error");
    assert_eq!(summary["error"], "MR !41 is not approved");
    assert!(!fixture.requeued.exists(), "requeue POST marker exists");
    assert!(crate::helpers::gitlab_merge_train_queue_attempt(&config, "land-wait").is_null());
    assert_eq!(records.len(), 1, "{records:?}");
    let args = records[0]["args"].as_array().expect("initial queue args");
    assert!(args.iter().any(|arg| arg == "gitlab:queue_merge_train"));
    assert!(!args.iter().any(|arg| arg == "gitlab:requeue_merge_train"));
    let order =
        fs::read_to_string(format!("{}.order", fixture.approval_regress.display())).unwrap();
    assert_eq!(order, "poll\nvalidation:1\napproval:1\n");
}

#[cfg(unix)]
#[test]
fn test_land_gitlab_requeue_tracks_the_final_validated_head() {
    let fixture = WaitingLandFixture::new();
    fixture.use_gitlab_provider();
    fixture.enable_gitlab_merge_trains();
    fixture.set_glab_pipeline_status("running");
    fs::write(&fixture.landing_request_fail, "requeue-head-race\n").unwrap();

    let mut command = fixture.land_command(&["land", "--wait", "--jsonl", "--no-clean"]);
    let land = ProcessGroupGuard::spawn(&mut command).expect("start waiting Land process");
    fixture.wait_until_queued();
    fixture.push_and_cancel_auto_merge();

    let output = land
        .wait_with_output_timeout(Duration::from_secs(90))
        .expect("wait for bounded Land process");
    let stdout = String::from_utf8(output.stdout).expect("land stdout");
    let stderr = String::from_utf8(output.stderr).expect("land stderr");
    let summary: Value = serde_json::from_str(stdout.lines().last().unwrap()).unwrap();
    let attempts_path = format!("{}.attempts", fixture.landing_request_fail.display());
    assert!(
        Path::new(&attempts_path).exists(),
        "requeue POST was not attempted: status={} summary={summary} stderr={stderr}",
        output.status
    );
    let attempts = fs::read_to_string(attempts_path).unwrap();
    let order =
        fs::read_to_string(format!("{}.order", fixture.landing_request_fail.display())).unwrap();

    assert_eq!(attempts.lines().count(), 1, "second requeue POST: {order}");
    assert_eq!(summary["status"], "error");
    assert!(summary["error"]
        .as_str()
        .is_some_and(|error| error.contains("auto-merge was cancelled without a new push")));
    assert_eq!(order, "poll:2222222222222222222222222222222222222222\nvalidation:3333333333333333333333333333333333333333\npost:3333333333333333333333333333333333333333\npoll:3333333333333333333333333333333333333333\n");
}

#[cfg(unix)]
#[test]
fn test_land_gitlab_requeue_durability_boundaries_precede_post_and_allow_restart() {
    let args = ["land", "--all", "--wait", "--jsonl", "--no-clean"];
    let fixture = WaitingLandFixture::new();
    fixture.use_gitlab_provider();
    fixture.enable_gitlab_merge_trains();
    fixture.set_glab_pipeline_status("running");
    fs::write(&fixture.landing_request_fail, "requeue-merge\n").unwrap();

    let (land, operation_id, release) = pause_requeue_after_operation_creation(&fixture, &args);
    let operation_block = fixture
        .repo_path
        .join(format!(".git/gg/operations/{operation_id}.json.tmp"));
    fs::create_dir(&operation_block).expect("block touched_remote save");
    fs::write(release, "release\n").expect("release requeue operation");
    let output = land
        .wait_with_output_timeout(Duration::from_secs(60))
        .expect("wait for bounded failed requeue");
    fs::remove_dir(operation_block).expect("restore operation store");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let records = land_operation_records(&fixture.repo_path);
    // The requeue is the open (last) segment of the invocation record.
    let record = records
        .iter()
        .rev()
        .find(|record| record["id"] == operation_id)
        .expect("requeue operation record");
    let config: Value = serde_json::from_slice(
        &fs::read(fixture.repo_path.join(".git/gg/config.json")).expect("read config"),
    )
    .expect("parse config");
    let attempt = &crate::helpers::gitlab_merge_train_queue_attempt(&config, "land-wait");
    let post_attempts = std::path::PathBuf::from(format!(
        "{}.attempts",
        fixture.landing_request_fail.display()
    ));
    assert!(
        attempt.is_null(),
        "stale requeue marker survived failed touched_remote barrier: attempt={attempt} touched_remote={} requeue_post={} post_attempt_log={} output={text}",
        record["touched_remote"],
        fixture.requeued.exists(),
        post_attempts.exists()
    );
    assert_eq!(record["status"], "pending", "{record}");
    assert_eq!(record["touched_remote"], false, "{record}");
    assert_eq!(record["remote_effects"], serde_json::json!([]));
    assert!(
        !fixture.requeued.exists(),
        "requeue POST escaped the barrier"
    );
    assert!(!post_attempts.exists(), "requeue POST reached the provider");
    assert_requeue_restart_proceeds(&fixture, &args);

    let marker_fixture = WaitingLandFixture::new();
    marker_fixture.use_gitlab_provider();
    marker_fixture.enable_gitlab_merge_trains();
    marker_fixture.set_glab_pipeline_status("running");
    fs::write(&marker_fixture.landing_request_fail, "requeue-merge\n").unwrap();
    let (land, operation_id, release) =
        pause_requeue_after_operation_creation(&marker_fixture, &args);
    let config_block = marker_fixture.repo_path.join(".git/gg/config.tmp");
    fs::create_dir(&config_block).expect("block requeue marker save");
    fs::write(release, "release\n").expect("release requeue operation");
    let output = land
        .wait_with_output_timeout(Duration::from_secs(60))
        .expect("wait for bounded failed marker save");
    fs::remove_dir(config_block).expect("restore config store");
    let records = land_operation_records(&marker_fixture.repo_path);
    let record = records
        .iter()
        .rev()
        .find(|record| record["id"] == operation_id)
        .expect("requeue operation record");
    let config: Value = serde_json::from_slice(
        &fs::read(marker_fixture.repo_path.join(".git/gg/config.json")).expect("read config"),
    )
    .expect("parse config");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(record["status"], "committed", "{record}");
    assert_eq!(
        record["touched_remote"], false,
        "a failed marker save must retract the barrier: {record}"
    );
    assert_eq!(record["remote_effects"], serde_json::json!([]));
    assert_eq!(record["refs_after"], record["refs_before"], "{record}");
    assert!(crate::helpers::gitlab_merge_train_queue_attempt(&config, "land-wait").is_null());
    assert!(
        !marker_fixture.requeued.exists(),
        "requeue POST escaped marker save"
    );
    assert!(text.contains("no request was sent"), "{text}");
    assert!(!text.contains("Inconsistent merge-train recovery evidence"));
    assert_requeue_restart_proceeds(&marker_fixture, &args);
}

/// A GitLab queue action whose dispatch ordering is under test.
#[cfg(unix)]
#[derive(Clone, Copy, Debug)]
enum QueueActionCase {
    InitialMergeTrain,
    AutoMerge,
}

#[cfg(unix)]
impl QueueActionCase {
    fn args(self) -> &'static [&'static str] {
        match self {
            Self::InitialMergeTrain => &["land", "--json", "--no-clean"],
            Self::AutoMerge => &["land", "--json", "--auto-merge", "--no-clean"],
        }
    }

    fn env_prefix(self) -> &'static str {
        match self {
            Self::InitialMergeTrain => "GG_TEST_QUEUE_OPERATION",
            Self::AutoMerge => "GG_TEST_AUTO_MERGE_OPERATION",
        }
    }

    fn marker_field(self) -> &'static str {
        match self {
            Self::InitialMergeTrain => "gitlab_merge_train_queue_attempt",
            Self::AutoMerge => "gitlab_landing_attempt",
        }
    }

    fn fixture(self) -> WaitingLandFixture {
        let fixture = WaitingLandFixture::new();
        fixture.use_gitlab_provider();
        if matches!(self, Self::InitialMergeTrain) {
            fixture.enable_gitlab_merge_trains();
        }
        fixture
    }
}

#[cfg(unix)]
fn queue_marker(repo: &Path, case: QueueActionCase) -> Value {
    let config: Value =
        serde_json::from_slice(&fs::read(repo.join(".git/gg/config.json")).expect("read config"))
            .expect("parse config");
    match case {
        QueueActionCase::InitialMergeTrain => {
            crate::helpers::gitlab_merge_train_queue_attempt(&config, "land-wait")
        }
        QueueActionCase::AutoMerge => crate::helpers::gitlab_landing_attempt(&config, "land-wait"),
    }
}

#[cfg(unix)]
fn assert_queue_restart_dispatches_once(fixture: &WaitingLandFixture, case: QueueActionCase) {
    let restart = fixture
        .land_command(case.args())
        .output()
        .expect("restart Land");
    let stdout = String::from_utf8_lossy(&restart.stdout);
    let text = format!("{stdout}{}", String::from_utf8_lossy(&restart.stderr));
    assert!(restart.status.success(), "{case:?}: restart failed: {text}");
    let result: Value = serde_json::from_str(&stdout).expect("parse restart JSON");
    assert_eq!(result["land"]["landed"][0]["action"], "queued", "{text}");
    assert!(result["land"]["error"].is_null(), "{text}");
    assert!(
        fixture.queued.exists(),
        "{case:?}: restart never dispatched"
    );
    assert!(queue_marker(&fixture.repo_path, case).is_null());
}

#[cfg(unix)]
#[test]
fn test_land_gitlab_queue_checkpoint_faults_never_dispatch_or_claim_remote_touch() {
    for case in [
        QueueActionCase::InitialMergeTrain,
        QueueActionCase::AutoMerge,
    ] {
        for fault in ["barrier", "marker"] {
            let fixture = case.fixture();
            let ready = fixture.repo_path.join("queue-operation-ready");
            let release = fixture.repo_path.join("queue-operation-release");
            let mut command = fixture.land_command(case.args());
            command
                .env(format!("{}_READY", case.env_prefix()), &ready)
                .env(format!("{}_RELEASE", case.env_prefix()), &release);
            let land = ProcessGroupGuard::spawn(&mut command).expect("start Land");
            wait_for_file(&ready);
            let operation_id = fs::read_to_string(&ready).expect("read queue operation ID");
            let block = match fault {
                "barrier" => fixture
                    .repo_path
                    .join(format!(".git/gg/operations/{operation_id}.json.tmp")),
                _ => fixture.repo_path.join(".git/gg/config.tmp"),
            };
            fs::create_dir(&block).expect("block checkpoint save");
            fs::write(&release, "release\n").expect("release queue operation");
            let output = land
                .wait_with_output_timeout(Duration::from_secs(60))
                .expect("wait for checkpoint failure");
            fs::remove_dir(&block).expect("restore store");
            let text = format!(
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );

            assert!(!output.status.success(), "{case:?}/{fault}: {text}");
            assert!(
                text.contains("no request was sent"),
                "{case:?}/{fault}: {text}"
            );
            assert!(
                !fixture.queued.exists(),
                "{case:?}/{fault}: queue request escaped the checkpoint"
            );
            assert!(
                queue_marker(&fixture.repo_path, case).is_null(),
                "{case:?}/{fault}: action marker retained"
            );
            let records = land_operation_records(&fixture.repo_path);
            let record = records
                .iter()
                .find(|record| record["id"] == operation_id.as_str())
                .expect("queue operation record");
            assert_eq!(
                record["touched_remote"], false,
                "{case:?}/{fault}: false remote-touch claim: {record}"
            );
            assert_eq!(record["remote_effects"], serde_json::json!([]));
            if fault == "marker" {
                assert_eq!(record["status"], "committed", "{case:?}: {record}");
                assert_eq!(record["refs_after"], record["refs_before"], "{record}");
            } else {
                assert_eq!(record["status"], "pending", "{case:?}: {record}");
            }

            assert_queue_restart_dispatches_once(&fixture, case);
        }
    }
}

#[cfg(unix)]
#[test]
fn test_land_gitlab_queue_marker_without_barrier_recovers_as_unattempted() {
    for case in [
        QueueActionCase::InitialMergeTrain,
        QueueActionCase::AutoMerge,
    ] {
        let fixture = case.fixture();
        fixture.fail_gitlab_landing_request();
        let _ = fixture
            .land_command(case.args())
            .output()
            .expect("seed queue operation");
        // The unknown failure is resolved in that run; put a v0.10.11-style
        // marker back, citing the queue operation, as a killed run leaves it.
        let action = match case {
            QueueActionCase::InitialMergeTrain => "queue_merge_train",
            QueueActionCase::AutoMerge => "queue_auto_merge",
        };
        let mut operation = land_operation_records(&fixture.repo_path)
            .into_iter()
            .find(|record| {
                record["args"]
                    .as_array()
                    .is_some_and(|args| args.iter().any(|arg| *arg == format!("gitlab:{action}")))
            })
            .expect("seeded queue operation");
        let operation_id = operation["id"].as_str().unwrap().to_string();
        edit_land_config(&fixture, |config| {
            config["stacks"]["land-wait"][case.marker_field()] = serde_json::json!({
                "mr_number": 41,
                "action": action,
                "operation_id": operation_id,
                "state": "attempted"
            });
        });
        // Simulate the legacy marker-before-barrier ordering: the marker was
        // saved, the barrier was not, and the request never left gg. A
        // v0.10.11 record is that one queue segment on its own (schema 2).
        let operation_path = fixture
            .repo_path
            .join(format!(".git/gg/operations/{operation_id}.json"));
        operation.as_object_mut().unwrap().remove("segment");
        operation["schema_version"] = 2.into();
        operation["touched_remote"] = false.into();
        operation["status"] = "pending".into();
        fs::write(
            &operation_path,
            serde_json::to_vec_pretty(&operation).unwrap(),
        )
        .unwrap();
        fs::remove_file(&fixture.landing_request_fail).unwrap();
        // The provider preflight runs; recovery itself needs no MR read, and
        // the failing project-settings read stops Land before any dispatch.
        fixture.fail_gitlab_merge_settings_lookup();

        let _ = fixture
            .land_command(case.args())
            .output()
            .expect("recover without provider");
        assert!(
            queue_marker(&fixture.repo_path, case).is_null(),
            "{case:?}: unattempted marker survived local recovery"
        );
        let recovered: Value = serde_json::from_slice(&fs::read(&operation_path).unwrap()).unwrap();
        assert_eq!(recovered["status"], "committed", "{case:?}: {recovered}");
        assert_eq!(recovered["touched_remote"], false, "{case:?}: {recovered}");
        assert_eq!(recovered["refs_after"], recovered["refs_before"]);
        assert!(!fixture.queued.exists(), "{case:?}: recovery dispatched");

        fs::remove_file(&fixture.merge_settings_fail).unwrap();
        assert_queue_restart_dispatches_once(&fixture, case);
    }
}

#[cfg(unix)]
#[test]
fn test_land_gitlab_requeue_checkpoint_failures_preserve_remote_outcome() {
    let args = ["land", "--all", "--wait", "--jsonl", "--no-clean"];
    for (mode, provider_succeeded, expected_status) in [
        ("requeue-success-finalization-fail", true, "pending"),
        ("requeue-fail-finalization-fail", false, "pending"),
        ("requeue-success-marker-clear-fail", true, "committed"),
    ] {
        let fixture = WaitingLandFixture::new();
        fixture.use_gitlab_provider();
        fixture.enable_gitlab_merge_trains();
        fixture.set_glab_pipeline_status("running");
        fs::write(&fixture.landing_request_fail, format!("{mode}\n")).unwrap();

        let marker_clear_ready = fixture.repo_path.join("requeue-marker-clear-failed-ready");
        let marker_clear_release = fixture
            .repo_path
            .join("requeue-marker-clear-failed-release");
        let mut command = fixture.land_command(&args);
        command
            .env(
                "GG_TEST_REQUEUE_MARKER_CLEAR_FAILED_READY",
                &marker_clear_ready,
            )
            .env(
                "GG_TEST_REQUEUE_MARKER_CLEAR_FAILED_RELEASE",
                &marker_clear_release,
            );
        let land = command.spawn().expect("start waiting land");
        fixture.wait_until_queued();
        fixture.push_and_cancel_auto_merge();
        let (stdout, stderr) = if mode == "requeue-success-marker-clear-fail" {
            // gg pauses after the marker-clear checkpoint failed and before
            // it saves the config again. Remove the blocker only then, so
            // that one checkpoint fails and every later save succeeds.
            wait_for_file(&marker_clear_ready);
            fs::remove_dir(fixture.repo_path.join(".git/gg/config.tmp"))
                .expect("restore config store after marker-clear failure");
            fs::write(&marker_clear_release, "release\n").expect("release Land");
            let output = land.wait_with_output().expect("wait for Land");
            let stdout = String::from_utf8(output.stdout).expect("land stdout");
            assert!(
                stdout.lines().any(|line| {
                    serde_json::from_str::<Value>(line).is_ok_and(|event| {
                        event["event"] == "wait"
                            && event["error"].as_str().is_some_and(|error| {
                                error.contains("marker-clear checkpoint failed")
                            })
                    })
                }),
                "the wait event must carry the marker-clear failure: {stdout}"
            );
            (
                stdout,
                String::from_utf8(output.stderr).expect("land stderr"),
            )
        } else {
            let output = land
                .wait_with_output()
                .expect("wait for requeue checkpoint failure");
            (
                String::from_utf8(output.stdout).expect("land stdout"),
                String::from_utf8(output.stderr).expect("land stderr"),
            )
        };
        let text = format!("{stdout}{stderr}");
        let summary: Value = serde_json::from_str(stdout.lines().last().unwrap()).unwrap();
        let error = summary["message"]
            .as_str()
            .or_else(|| summary["error"].as_str())
            .expect("terminal error message");

        let records = land_operation_records(&fixture.repo_path);
        let record = records
            .iter()
            .find(|record| {
                record["args"]
                    .as_array()
                    .is_some_and(|args| args.iter().any(|arg| arg == "gitlab:requeue_merge_train"))
            })
            .expect("requeue operation record");
        let operation_id = record["id"].as_str().expect("operation ID");
        let operation_tmp = fixture
            .repo_path
            .join(format!(".git/gg/operations/{operation_id}.json.tmp"));
        if operation_tmp.exists() {
            fs::remove_dir(&operation_tmp).expect("remove finalization blocker");
        }
        let config_tmp = fixture.repo_path.join(".git/gg/config.tmp");
        if config_tmp.exists() {
            fs::remove_dir(&config_tmp).expect("remove marker-clear blocker");
        }
        let config: Value = serde_json::from_slice(
            &fs::read(fixture.repo_path.join(".git/gg/config.json")).unwrap(),
        )
        .unwrap();
        let attempt = &crate::helpers::gitlab_merge_train_queue_attempt(&config, "land-wait");

        assert!(
            matches!(summary["event"].as_str(), Some("error" | "summary")),
            "{mode}: {summary}"
        );
        assert_eq!(summary["status"], "error", "{mode}: {summary}");
        assert_eq!(record["status"], expected_status, "{mode}: {record}");
        assert_eq!(record["touched_remote"], true, "{mode}: {record}");
        assert_eq!(attempt["state"], "attempted", "{mode}: {attempt}");
        assert_eq!(attempt["operation_id"], operation_id, "{mode}: {attempt}");
        assert_eq!(
            fixture.requeued.exists(),
            provider_succeeded,
            "{mode}: {text}"
        );
        assert!(error.contains(operation_id), "{mode}: {text}");
        assert!(
            error.contains("requeue attempt marker remains authoritative"),
            "{mode}: {text}"
        );

        match mode {
            "requeue-success-finalization-fail" => {
                assert!(error.contains("requeue succeeded remotely"), "{text}");
                assert!(error.contains("finalization checkpoint failed"), "{text}");
                assert!(
                    error.contains("Rerun `gg land` or run `gg reconcile`"),
                    "{text}"
                );
            }
            "requeue-fail-finalization-fail" => {
                assert!(
                    error.contains("Remote mutation outcome is uncertain"),
                    "{text}"
                );
                assert!(error.contains("landing request failed"), "{text}");
                assert!(
                    error.contains("finalization checkpoint also failed"),
                    "{text}"
                );
                assert!(
                    error.contains("will not retry the POST automatically"),
                    "{text}"
                );
            }
            "requeue-success-marker-clear-fail" => {
                assert!(error.contains("requeue succeeded remotely"), "{text}");
                assert!(
                    error.contains(&format!("operation {operation_id} was finalized")),
                    "{text}"
                );
                assert!(error.contains("marker-clear checkpoint failed"), "{text}");
            }
            _ => unreachable!(),
        }
    }
}

#[cfg(unix)]
#[test]
fn test_land_gitlab_unknown_requeue_failure_is_resolved_from_gitlab() {
    let fixture = WaitingLandFixture::new();
    fixture.use_gitlab_provider();
    fixture.enable_gitlab_merge_trains();
    fixture.set_glab_pipeline_status("running");
    fs::write(&fixture.landing_request_fail, "block-requeue-fail\n")
        .expect("block and fail the requeue request");
    let args = ["land", "--all", "--wait", "--jsonl", "--no-clean"];

    let land = fixture.start_land_with_args(&args);
    fixture.wait_until_queued();
    fixture.push_and_cancel_auto_merge();
    wait_for_file(&fixture.landing_request_started());

    let pending: Vec<Value> = land_operation_records(&fixture.repo_path)
        .into_iter()
        .filter(|record| record["status"] == "pending")
        .collect();
    assert_eq!(
        pending.len(),
        1,
        "expected exact pending requeue: {pending:?}"
    );
    let operation_id = pending[0]["id"]
        .as_str()
        .expect("pending requeue operation id")
        .to_string();
    assert_eq!(pending[0]["touched_remote"], true);
    let markers = pending[0]["args"]
        .as_array()
        .expect("requeue operation args")
        .iter()
        .filter_map(Value::as_str)
        .filter(|arg| arg.starts_with("gitlab:"))
        .collect::<Vec<_>>();
    assert_eq!(
        markers,
        [
            "gitlab:requeue_merge_train",
            "gitlab:stack=land-wait",
            "gitlab:mr=41",
            "gitlab:target_branch=main",
            "gitlab:target_project=7",
            "gitlab:source_project=7",
            "gitlab:source_branch=testuser/land-wait--c-1111111",
            "gitlab:source_oid=2222222222222222222222222222222222222222",
        ]
    );
    let config_path = fixture.repo_path.join(".git/gg/config.json");
    let pending_config: Value =
        serde_json::from_slice(&fs::read(&config_path).expect("read pending config"))
            .expect("parse pending config");
    let pending_attempt =
        &crate::helpers::gitlab_merge_train_queue_attempt(&pending_config, "land-wait");
    assert_eq!(pending_attempt["action"], "requeue_merge_train");
    assert_eq!(pending_attempt["state"], "attempted");
    assert_eq!(pending_attempt["mr_number"], 41);
    assert_eq!(pending_attempt["target_branch"], "main");
    assert_eq!(pending_attempt["operation_id"], operation_id);

    fixture.release_landing_request();
    let output = land.wait_with_output().expect("wait for land");
    let first_text = land_output_text(&output);
    // The failed requeue is resolved from GitLab: the MR is not queued, so the
    // request was not applied and the marker is cleared.
    assert!(first_text.contains("MR !41"), "{first_text}");
    assert!(
        first_text.contains("shows it was not applied"),
        "{first_text}"
    );
    assert!(
        !fixture.requeued.exists(),
        "failed requeue must not look successful"
    );
    let attempts_path = std::path::PathBuf::from(format!(
        "{}.attempts",
        fixture.landing_request_fail.display()
    ));
    assert_eq!(
        fs::read_to_string(&attempts_path)
            .expect("read requeue attempt count")
            .lines()
            .count(),
        1,
        "mutation must not be retried"
    );
    let record = land_operation_records(&fixture.repo_path)
        .into_iter()
        .find(|record| record["id"].as_str() == Some(operation_id.as_str()))
        .expect("same requeue operation after failure");
    assert_eq!(record["status"], "committed");
    let config: Value = serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
    assert!(
        crate::helpers::gitlab_merge_train_queue_attempt(&config, "land-wait").is_null(),
        "{config}"
    );
}

#[cfg(unix)]
#[test]
fn test_land_gitlab_revalidates_between_consecutive_remote_mutations() {
    let pipeline_fixture = WaitingLandFixture::new();
    pipeline_fixture.use_gitlab_provider();
    pipeline_fixture.enable_gitlab_merge_trains();
    pipeline_fixture.add_second_entry();
    fs::write(
        pipeline_fixture.repo_path.join("fake-retarget-pipeline"),
        "missing-after-pipeline",
    )
    .expect("drop draft state after pipeline creation");

    let pipeline_output = pipeline_fixture
        .start_land_with_args(&[
            "land",
            "--until",
            "2",
            "--wait",
            "--json",
            "--no-clean",
            "--no-squash",
            "--rebase-if-needed",
        ])
        .wait_with_output()
        .expect("wait for pipeline landing");
    let pipeline_stdout = String::from_utf8(pipeline_output.stdout).expect("land stdout");
    let pipeline_stderr = String::from_utf8(pipeline_output.stderr).expect("land stderr");
    let pipeline_summary: Value =
        serde_json::from_str(pipeline_stdout.trim()).expect("pipeline landing summary");
    assert!(
        pipeline_summary["land"]["error"]
            .as_str()
            .is_some_and(|error| error.contains("missing field `draft`")),
        "{pipeline_summary}"
    );
    assert!(
        format!("{pipeline_stdout}{pipeline_stderr}").contains("missing field `draft`"),
        "pipeline path must report the unsafe state: stdout={pipeline_stdout} stderr={pipeline_stderr}"
    );
    assert!(
        std::path::PathBuf::from(format!(
            "{}.started",
            pipeline_fixture
                .repo_path
                .join("fake-retarget-pipeline")
                .display()
        ))
        .exists(),
        "the pipeline mutation must happen before the state transition"
    );
    assert!(
        !pipeline_fixture
            .queued_request()
            .contains("merge_requests/42"),
        "MR !42 must not be queued after the state transition"
    );

    let squash_fixture = WaitingLandFixture::new();
    squash_fixture.use_gitlab_provider();
    fs::write(&squash_fixture.squash_option, "default_on").expect("set fake squash option");
    fs::write(&squash_fixture.mr_squash, "on\n").expect("enable fake MR squash");
    fs::write(
        squash_fixture.repo_path.join("fake-retarget-pipeline"),
        "missing-after-squash",
    )
    .expect("drop draft state after squash update");

    let squash_output = squash_fixture
        .start_land_with_args(&["land", "--json", "--no-clean", "--no-squash"])
        .wait_with_output()
        .expect("wait for direct landing");
    let squash_stdout = String::from_utf8(squash_output.stdout).expect("land stdout");
    let squash_stderr = String::from_utf8(squash_output.stderr).expect("land stderr");
    let squash_summary: Value =
        serde_json::from_str(squash_stdout.trim()).expect("direct landing summary");
    assert!(
        squash_summary["land"]["error"]
            .as_str()
            .is_some_and(|error| error.contains("missing field `draft`")),
        "{squash_summary}"
    );
    assert!(squash_fixture.squash_disabled.exists());
    assert!(
        !squash_fixture.merged.exists(),
        "MR must not be merged after the state transition"
    );
    assert!(
        format!("{squash_stdout}{squash_stderr}").contains("missing field `draft`"),
        "direct path must report the unsafe state: stdout={squash_stdout} stderr={squash_stderr}"
    );
    let records = land_operation_records(&squash_fixture.repo_path);
    assert_eq!(records.len(), 1, "expected the squash segment: {records:?}");
    assert_eq!(records[0]["status"], "committed");
    assert_eq!(records[0]["touched_remote"], true);
}

#[cfg(unix)]
#[test]
fn test_land_gitlab_refuses_failed_mr_lookup_before_remote_mutation() {
    let fixture = WaitingLandFixture::new();
    fixture.use_gitlab_provider();
    fixture.enable_gitlab_merge_trains();
    fixture.add_second_entry();
    let pipeline_state = fixture.repo_path.join("fake-retarget-pipeline");
    fs::write(&pipeline_state, "lookup-fail").expect("fail MR lookup after retargeting");

    let output = fixture
        .start_land_with_args(&[
            "land",
            "--until",
            "2",
            "--wait",
            "--jsonl",
            "--no-clean",
            "--no-squash",
            "--rebase-if-needed",
        ])
        .wait_with_output()
        .expect("wait for land");
    let stdout = String::from_utf8(output.stdout).expect("land stdout");
    let summary: Value = serde_json::from_str(stdout.lines().last().expect("summary event"))
        .expect("parse summary event");

    assert_eq!(summary["status"], "error", "{summary}");
    assert!(
        summary["error"]
            .as_str()
            .or_else(|| summary["message"].as_str())
            .is_some_and(|error| error.contains("MR lookup failed")),
        "{summary}"
    );
    assert!(
        !std::path::PathBuf::from(format!("{}.started", pipeline_state.display())).exists(),
        "the pipeline must not be started when MR lookup fails"
    );
    assert!(
        !fixture.queued_request().contains("merge_requests/42"),
        "MR !42 must not be queued when its lookup fails"
    );
}

#[cfg(unix)]
#[test]
fn test_land_gitlab_pipeline_revalidates_identity_immediately_before_post() {
    let fixture = WaitingLandFixture::new();
    fixture.use_gitlab_provider();
    fixture.enable_gitlab_merge_trains();
    fixture.add_second_entry();
    let state = fixture.repo_path.join("fake-retarget-pipeline");
    fs::write(&state, "identity-change").unwrap();
    let output = fixture.land_command(&PIPELINE_LAND_ARGS).output().unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(text.contains("identity changed"), "{text}");
    assert!(!std::path::PathBuf::from(format!("{}.attempts", state.display())).exists());
    assert!(!fixture.queued_request().contains("merge_requests/42"));
    assert!(gitlab_landing_attempt(&fixture.repo_path).is_none());
    let (_, operation) = pipeline_operation(&fixture.repo_path);
    assert_eq!(operation["status"], "committed");
    assert_eq!(operation["touched_remote"], false);
}

#[cfg(unix)]
#[test]
fn test_land_gitlab_wait_rechecks_approval_before_pipeline_post() {
    let fixture = WaitingLandFixture::new();
    fixture.use_gitlab_provider();
    fixture.enable_gitlab_merge_trains();
    fixture.add_second_entry();
    let state = fixture.repo_path.join("fake-retarget-pipeline");
    fs::write(&state, "missing").unwrap();
    fs::write(&fixture.approval_regress, "pipeline-operation\n").unwrap();

    let output = fixture.land_command(&PIPELINE_LAND_ARGS).output().unwrap();
    let stdout = String::from_utf8(output.stdout).expect("land stdout");
    let summary: Value = serde_json::from_str(stdout.lines().last().expect("summary event"))
        .expect("parse summary event");
    let attempts = std::path::PathBuf::from(format!("{}.attempts", state.display()));
    let started = std::path::PathBuf::from(format!("{}.started", state.display()));

    assert!(
        !attempts.exists(),
        "pipeline POST attempt marker exists: {stdout}"
    );
    assert!(
        !started.exists(),
        "pipeline POST started marker exists: {stdout}"
    );
    assert_eq!(summary["error"], "MR !42 is not approved", "{summary}");
    assert!(
        !fixture.queued_request().contains("merge_requests/42"),
        "MR !42 queue was mutated"
    );
    assert!(gitlab_landing_attempt(&fixture.repo_path).is_none());
    let (_, operation) = pipeline_operation(&fixture.repo_path);
    assert_eq!(operation["status"], "committed");
    assert_eq!(operation["touched_remote"], false);
}

#[cfg(unix)]
#[test]
fn test_land_gitlab_waiter_reacquire_resolves_foreign_pipeline_uncertainty() {
    let fixture = WaitingLandFixture::new();
    fixture.use_gitlab_provider();
    fixture.enable_gitlab_merge_trains();
    fixture.add_second_entry();
    fs::write(&fixture.unapproved, "hold").unwrap();
    let mut command = fixture.land_command(&PIPELINE_LAND_ARGS);
    let mut guard = ProcessGroupGuard::spawn(&mut command).unwrap();
    let mut reader = BufReader::new(guard.take_stdout().expect("waiter stdout"));
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&line).unwrap()["event"],
        "start"
    );
    line.clear();
    reader.read_line(&mut line).unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&line).unwrap()["event"],
        "wait"
    );

    fs::remove_file(&fixture.unapproved).unwrap();
    fs::write(&fixture.train_merged, "ready").unwrap();
    fs::write(&fixture.merged, "merged").unwrap();
    let state = fixture.repo_path.join("fake-retarget-pipeline");
    fs::write(&state, "applied-response-fail").unwrap();
    let mut competing = fixture.land_command(&PIPELINE_LAND_ARGS);
    let competing_output = ProcessGroupGuard::spawn(&mut competing)
        .unwrap()
        .wait_with_output_timeout(Duration::from_secs(30))
        .unwrap();
    let competing_text = format!(
        "{}{}",
        String::from_utf8_lossy(&competing_output.stdout),
        String::from_utf8_lossy(&competing_output.stderr)
    );
    // The competing Land's lost pipeline response names `gg reconcile`.
    assert!(competing_text.contains("gg reconcile"), "{competing_text}");
    let output = guard
        .wait_with_output_timeout(Duration::from_secs(30))
        .unwrap();
    let mut remaining = String::new();
    reader.read_to_string(&mut remaining).unwrap();
    let text = format!("{}{}", remaining, String::from_utf8_lossy(&output.stderr));
    // After reacquiring the lock the waiter resolves the foreign marker from
    // GitLab (a head pipeline exists at the recorded head) into the completed
    // hand-off, without creating another pipeline.
    assert!(text.contains("pipeline_checkpoint"), "{text}");
    assert_eq!(
        fs::read_to_string(format!("{}.attempts", state.display()))
            .unwrap()
            .lines()
            .count(),
        1
    );
    assert!(!fixture.queued.exists());
}

#[cfg(unix)]
#[test]
fn test_land_gitlab_waiter_reacquire_after_foreign_lost_queue_response_sends_no_second_post() {
    let fixture = WaitingLandFixture::new();
    fixture.use_gitlab_provider();
    fixture.enable_gitlab_merge_trains();
    fixture.add_second_entry();
    fs::write(&fixture.unapproved, "hold").unwrap();
    let mut command = fixture.land_command(&PIPELINE_LAND_ARGS);
    let mut guard = ProcessGroupGuard::spawn(&mut command).unwrap();
    let mut reader = BufReader::new(guard.take_stdout().expect("waiter stdout"));
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&line).unwrap()["event"],
        "start"
    );
    line.clear();
    reader.read_line(&mut line).unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&line).unwrap()["event"],
        "wait"
    );

    fs::remove_file(&fixture.unapproved).unwrap();
    fs::write(&fixture.train_merged, "ready").unwrap();
    fs::write(&fixture.merged, "merged").unwrap();
    fs::write(
        &fixture.landing_request_fail,
        "merge-train-applied-response-fail",
    )
    .unwrap();
    let competing = fixture.land_command(&PIPELINE_LAND_ARGS).output().unwrap();
    let competing_text = land_output_text(&competing);
    // The competing Land's lost queue response is resolved from GitLab (the
    // MR is on the train), so it leaves no marker behind.
    assert!(
        !competing_text.contains("Remote mutation outcome is uncertain"),
        "{competing_text}"
    );
    let config: Value =
        serde_json::from_slice(&fs::read(fixture.repo_path.join(".git/gg/config.json")).unwrap())
            .unwrap();
    assert!(
        crate::helpers::gitlab_merge_train_queue_attempt(&config, "land-wait").is_null(),
        "{competing_text}"
    );

    let _ = guard
        .wait_with_output_timeout(Duration::from_secs(30))
        .unwrap();
    let mut remaining = String::new();
    reader.read_to_string(&mut remaining).unwrap();
    assert_eq!(
        fs::read_to_string(format!("{}.attempts", fixture.queued.display()))
            .unwrap()
            .lines()
            .count(),
        1
    );
}

#[cfg(unix)]
#[test]
fn test_land_gitlab_pipeline_uncertainty_is_restart_safe() {
    let fixture = WaitingLandFixture::new();
    fixture.use_gitlab_provider();
    fixture.enable_gitlab_merge_trains();
    fixture.add_second_entry();
    let pipeline_state = fixture.repo_path.join("fake-retarget-pipeline");
    fs::write(&pipeline_state, "applied-response-fail").unwrap();

    let first = fixture.land_command(&PIPELINE_LAND_ARGS).output().unwrap();
    assert!(!first.status.success(), "ambiguous POST must be fatal");
    let first_output = format!(
        "{}{}",
        String::from_utf8_lossy(&first.stdout),
        String::from_utf8_lossy(&first.stderr)
    );
    assert!(
        first_output.contains("Remote mutation outcome is uncertain"),
        "{first_output}"
    );
    assert!(
        !fixture.queued_request().contains("merge_requests/42"),
        "uncertain pipeline must not be queued"
    );

    let records = land_operation_records(&fixture.repo_path);
    let pipeline = records
        .iter()
        .find(|record| {
            record["args"]
                .as_array()
                .is_some_and(|args| args.iter().any(|arg| arg == "gitlab:pipeline_start"))
        })
        .expect("dedicated pipeline operation");
    assert_eq!(pipeline["status"], "pending");
    assert_eq!(pipeline["touched_remote"], true);

    assert!(first_output.contains("gg reconcile"), "{first_output}");

    // The restart reads the MR: it has a head pipeline at the recorded head,
    // so the POST took effect. The attempt becomes the completed hand-off and
    // Land continues without creating another pipeline.
    let retry = fixture.land_command(&PIPELINE_LAND_ARGS).output().unwrap();
    let retry_output = land_output_text(&retry);
    assert!(
        !retry_output.contains("Remote mutation outcome is uncertain"),
        "{retry_output}"
    );
    let attempts = fs::read_to_string(format!("{}.attempts", pipeline_state.display())).unwrap();
    assert_eq!(attempts.lines().count(), 1, "{retry_output}");
}

#[cfg(unix)]
#[test]
fn test_land_gitlab_completed_recovery_finalizes_without_provider_lookup() {
    let (fixture, _) = completed_pipeline_fixture();
    let (path, mut operation) = pipeline_operation(&fixture.repo_path);
    operation["status"] = "pending".into();
    fs::write(&path, serde_json::to_vec_pretty(&operation).unwrap()).unwrap();
    let state = fixture.repo_path.join("fake-retarget-pipeline");
    fs::write(&state, "recovery-order").unwrap();
    let output = fixture.land_command(&PIPELINE_LAND_ARGS).output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    let text = String::from_utf8_lossy(&output.stdout);
    let start = text.find("\"event\":\"start\"").unwrap();
    let checkpoint = text.find("\"event\":\"pipeline_checkpoint\"").unwrap();
    assert!(start < checkpoint);
    let recovered: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    assert_eq!(recovered["status"], "committed");
    assert!(!std::path::PathBuf::from(format!("{}.early", state.display())).exists());
}

#[cfg(unix)]
#[test]
fn test_land_gitlab_completed_handoff_survives_stale_null() {
    let (fixture, _) = completed_pipeline_fixture();
    let state = fixture.repo_path.join("fake-retarget-pipeline");
    fs::write(&state, "missing").unwrap();
    fs::remove_file(format!("{}.started", state.display())).unwrap();
    let mut command = fixture.land_command(&PIPELINE_LAND_ARGS);
    let output = ProcessGroupGuard::spawn(&mut command)
        .unwrap()
        .wait_with_output_timeout(Duration::from_secs(30))
        .unwrap();
    assert!(output.status.success());
    assert_eq!(
        fs::read_to_string(format!("{}.attempts", state.display()))
            .unwrap()
            .lines()
            .count(),
        1
    );
    assert!(fixture.queued_request().contains("merge_requests/42"));
    assert!(gitlab_landing_attempt(&fixture.repo_path).is_none());
}

#[cfg(unix)]
#[test]
fn test_land_gitlab_accepts_merged_results_pipeline_response() {
    let fixture = WaitingLandFixture::new();
    fixture.use_gitlab_provider();
    fixture.enable_gitlab_merge_trains();
    fixture.add_second_entry();
    let state = fixture.repo_path.join("fake-retarget-pipeline");
    fs::write(&state, "missing").unwrap();
    let output = fixture.land_command(&PIPELINE_LAND_ARGS).output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    assert_eq!(
        fs::read_to_string(format!("{}.attempts", state.display()))
            .unwrap()
            .lines()
            .count(),
        1
    );
    assert!(fixture.queued_request().contains("merge_requests/42"));
}

#[cfg(unix)]
#[test]
fn test_land_gitlab_pipeline_post_error_is_fatal_remote_uncertainty() {
    let fixture = WaitingLandFixture::new();
    fixture.use_gitlab_provider();
    fixture.enable_gitlab_merge_trains();
    fixture.add_second_entry();
    let state = fixture.repo_path.join("fake-retarget-pipeline");
    fs::write(&state, "rejected").unwrap();
    let output = fixture.land_command(&PIPELINE_LAND_ARGS).output().unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        text.contains("Remote mutation outcome is uncertain"),
        "{text}"
    );
    assert!(!fixture.queued_request().contains("merge_requests/42"));
    assert_eq!(
        gitlab_landing_attempt(&fixture.repo_path).unwrap()["state"],
        "attempted"
    );
}

#[cfg(unix)]
#[test]
fn test_land_gitlab_pipeline_checkpoint_broken_pipe_blocks_queue() {
    let (fixture, output) = completed_pipeline_fixture();
    assert!(!output.status.success());
    assert!(!fixture.queued_request().contains("merge_requests/42"));
    assert_eq!(
        gitlab_landing_attempt(&fixture.repo_path).unwrap()["state"],
        "completed"
    );
    let (_, operation) = pipeline_operation(&fixture.repo_path);
    assert_eq!(operation["status"], "committed");
}

#[cfg(unix)]
#[test]
fn test_land_gitlab_finalizes_merged_entry_segments_before_next_pipeline() {
    let fixture = WaitingLandFixture::new();
    fixture.use_gitlab_provider();
    fixture.enable_gitlab_merge_trains();
    fixture.add_second_entry();
    let state = fixture.repo_path.join("fake-retarget-pipeline");
    fs::write(&state, "preceding-finalize-fail").unwrap();
    let output = fixture.land_command(&PIPELINE_LAND_ARGS).output().unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    // The merge and every maintenance segment of the first entry are
    // finalized before the next entry's pipeline phase reads MR !42.
    assert!(
        !std::path::PathBuf::from(format!("{}.leaked", state.display())).exists(),
        "a Land segment was still pending when the next entry started: {text}"
    );
    assert!(!fixture.queued_request().contains("merge_requests/42"));
}

#[cfg(unix)]
#[test]
fn test_land_gitlab_pipeline_recovery_rejects_conflicting_identity_or_operation() {
    for corruption in ["marker", "kind", "status", "effect", "pipeline", "identity"] {
        let fixture = WaitingLandFixture::new();
        fixture.use_gitlab_provider();
        fixture.enable_gitlab_merge_trains();
        fixture.add_second_entry();
        let state = fixture.repo_path.join("fake-retarget-pipeline");
        fs::write(&state, "applied-response-fail").unwrap();
        let _ = fixture.land_command(&PIPELINE_LAND_ARGS).output().unwrap();
        let config_path = fixture.repo_path.join(".git/gg/config.json");
        let (operation_path, mut operation) = pipeline_operation(&fixture.repo_path);
        let mut config: Value = serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
        let mut attempt = crate::helpers::gitlab_landing_attempt(&config, "land-wait");
        match corruption {
            "marker" => operation["args"]
                .as_array_mut()
                .unwrap()
                .retain(|arg| arg != "gitlab:source_project=7"),
            "kind" => operation["kind"] = "sync".into(),
            "status" => operation["status"] = "invalid".into(),
            "effect" => {
                operation["remote_effects"] =
                    serde_json::json!([{"kind":"pr_merged","number":42,"url":"wrong"}])
            }
            "pipeline" => {
                attempt["state"] = "completed".into();
                attempt.as_object_mut().unwrap().remove("pipeline_id");
            }
            "identity" => {
                attempt.as_object_mut().unwrap().remove("source_oid");
            }
            _ => unreachable!(),
        }
        crate::helpers::replace_gitlab_slot(
            &mut config,
            "land-wait",
            "gitlab_landing_attempt",
            attempt,
        );
        fs::write(
            operation_path,
            serde_json::to_vec_pretty(&operation).unwrap(),
        )
        .unwrap();
        fs::write(config_path, serde_json::to_vec_pretty(&config).unwrap()).unwrap();
        let retry = fixture.land_command(&PIPELINE_LAND_ARGS).output().unwrap();
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&retry.stdout),
            String::from_utf8_lossy(&retry.stderr)
        );
        assert!(!retry.status.success(), "{corruption}: {text}");
        assert!(
            !text.contains("will not be resubmitted"),
            "{corruption}: {text}"
        );
        assert_eq!(
            fs::read_to_string(format!("{}.attempts", state.display()))
                .unwrap()
                .lines()
                .count(),
            1
        );
    }
}

#[cfg(unix)]
#[test]
fn test_land_gitlab_startup_merged_handoff_clears_before_later_entry() {
    let (fixture, _) = completed_pipeline_fixture();
    repoint_completed_pipeline_handoff_to_first_entry(&fixture);

    let output = fixture.land_command(&PIPELINE_LAND_ARGS).output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    assert!(fixture.queued_request().contains("merge_requests/42"));
    assert!(gitlab_landing_attempt(&fixture.repo_path).is_none());
}

#[cfg(unix)]
#[test]
fn test_land_gitlab_readiness_merged_handoff_clears_before_later_entry() {
    let (fixture, _) = completed_pipeline_fixture();
    repoint_completed_pipeline_handoff_to_first_entry(&fixture);
    fs::remove_file(&fixture.merged).unwrap();
    fixture.complete_merge_train_status();

    let output = fixture.land_command(&PIPELINE_LAND_ARGS).output().unwrap();
    assert!(
        output.status.success(),
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(fixture.queued_request().contains("merge_requests/42"));
    assert!(gitlab_landing_attempt(&fixture.repo_path).is_none());
}

#[cfg(unix)]
#[test]
fn test_land_gitlab_startup_closed_handoff_clears_before_later_entry() {
    let (fixture, _) = completed_pipeline_fixture();
    repoint_completed_pipeline_handoff_to_first_entry(&fixture);
    fs::write(&fixture.closed, "closed").unwrap();

    let output = fixture.land_command(&PIPELINE_LAND_ARGS).output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    assert!(fixture.queued_request().contains("merge_requests/42"));
    assert!(gitlab_landing_attempt(&fixture.repo_path).is_none());
}

#[cfg(unix)]
#[test]
fn test_land_gitlab_pipeline_recovery_rejects_internal_operation_id_mismatch() {
    let (fixture, _) = completed_pipeline_fixture();
    let (path, mut operation) = pipeline_operation(&fixture.repo_path);
    operation["status"] = "pending".into();
    operation["id"] = "op_0000000000000_mismatched".into();
    fs::write(&path, serde_json::to_vec_pretty(&operation).unwrap()).unwrap();

    let output = fixture.land_command(&PIPELINE_LAND_ARGS).output().unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!output.status.success(), "{text}");
    assert!(
        text.contains("conflicting GitLab pipeline identity"),
        "{text}"
    );
    let persisted: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    assert_eq!(persisted["status"], "pending");
}

/// A completed pipeline hand-off is bound to the MR head it started a
/// pipeline for. Once that head moves (the pipeline failed, the entry was
/// amended and synced), the hand-off is moot: the next `gg land` clears it and
/// handles the new head's pipeline as usual instead of refusing forever.
#[cfg(unix)]
#[test]
fn test_land_gitlab_moved_head_clears_completed_pipeline_handoff() {
    let (fixture, _) = completed_pipeline_fixture();
    let handoff = gitlab_landing_attempt(&fixture.repo_path).expect("completed hand-off");
    assert_eq!(handoff["state"], "completed");

    // Amend the entry and push it, as `gg sync` does: MR !42 moves to the
    // new head, which has no pipeline yet.
    fs::write(fixture.repo_path.join("second.txt"), "second, fixed\n").unwrap();
    run_git(&fixture.repo_path, &["add", "second.txt"]);
    run_git(&fixture.repo_path, &["commit", "--amend", "--no-edit"]);
    run_git(
        &fixture.repo_path,
        &["branch", "-f", "testuser/land-wait--c-2222222", "HEAD"],
    );
    run_git(
        &fixture.repo_path,
        &[
            "push",
            "-f",
            "origin",
            "testuser/land-wait--c-2222222:testuser/land-wait--c-2222222",
        ],
    );
    let (_, new_head) = run_git(&fixture.repo_path, &["rev-parse", "HEAD"]);
    assert_ne!(handoff["source_oid"], new_head.trim());
    let state = fixture.repo_path.join("fake-retarget-pipeline");
    fs::write(&state, "missing").unwrap();
    fs::remove_file(format!("{}.started", state.display())).unwrap();
    let _ = fs::remove_file(format!("{}.second-queued", fixture.queued.display()));

    let output = fixture.land_command(&PIPELINE_LAND_ARGS).output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let text = format!("{stdout}{}", String::from_utf8_lossy(&output.stderr));
    assert!(output.status.success(), "{text}");
    let summary: Value =
        serde_json::from_str(stdout.lines().last().expect("summary event")).unwrap();
    assert!(summary["error"].is_null(), "{text}");
    assert!(!text.contains("identity changed"), "{text}");
    assert!(
        Path::new(&format!("{}.started", state.display())).exists(),
        "a pipeline must be started for the new head: {text}"
    );
    assert!(fixture.queued_request().contains("merge_requests/42"));
    assert!(gitlab_landing_attempt(&fixture.repo_path).is_none());
}

/// A recovered hand-off is checked against the MR before anything is queued.
/// When the MR's head moved, the hand-off is dropped and the queue request is
/// bound to the head gg revalidated now, never to the hand-off's old head.
#[cfg(unix)]
#[test]
fn test_land_gitlab_recovered_handoff_with_moved_head_queues_revalidated_head() {
    let (fixture, _) = completed_pipeline_fixture();
    let old_head = gitlab_landing_attempt(&fixture.repo_path).unwrap()["source_oid"]
        .as_str()
        .unwrap()
        .to_string();
    let state = fixture.repo_path.join("fake-retarget-pipeline");
    fs::write(&state, "identity-change").unwrap();

    let output = fixture.land_command(&PIPELINE_LAND_ARGS).output().unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.status.success(), "{text}");
    assert!(
        gitlab_landing_attempt(&fixture.repo_path).is_none(),
        "{text}"
    );
    let queued = fixture.queued_request();
    assert!(
        queued.contains("merge_requests/42")
            && queued.contains("sha=3333333333333333333333333333333333333333")
            && !queued.contains(&old_head),
        "{queued}"
    );
}

/// A completed hand-off whose operation record is gone cannot be trusted:
/// Land stops with `gg reconcile` guidance, reconcile lists it, and
/// `--discard-pending` drops it so the next `gg land` proceeds.
#[cfg(unix)]
#[test]
fn test_land_gitlab_handoff_without_record_is_listed_and_discarded_by_reconcile() {
    let (fixture, _) = completed_pipeline_fixture();
    let (path, _) = pipeline_operation(&fixture.repo_path);
    fs::remove_file(path).unwrap();

    let land = fixture.land_command(&PIPELINE_LAND_ARGS).output().unwrap();
    let text = land_output_text(&land);
    assert!(!land.status.success(), "{text}");
    assert!(text.contains("gg reconcile"), "{text}");

    let dry = fixture
        .land_command(&["reconcile", "--dry-run", "--json"])
        .output()
        .unwrap();
    let dry_text = land_output_text(&dry);
    assert!(dry.status.success(), "{dry_text}");
    let json: Value = serde_json::from_slice(&dry.stdout).expect("one JSON document");
    let marker = json["markers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|marker| marker["kind"] == "gitlab_landing")
        .cloned()
        .unwrap_or_else(|| panic!("hand-off not listed: {json}"));
    assert_eq!(marker["resolution"], "undetermined", "{json}");
    assert_eq!(marker["review"], 42, "{json}");
    assert!(gitlab_landing_attempt(&fixture.repo_path).is_some());

    let discard = fixture
        .land_command(&["reconcile", "--discard-pending", "--yes", "--json"])
        .output()
        .unwrap();
    let discard_text = land_output_text(&discard);
    assert!(discard.status.success(), "{discard_text}");
    let json: Value = serde_json::from_slice(&discard.stdout).expect("one JSON document");
    assert!(
        json["markers"]
            .as_array()
            .unwrap()
            .iter()
            .any(|marker| marker["kind"] == "gitlab_landing" && marker["discarded"] == true),
        "{json}"
    );
    assert!(gitlab_landing_attempt(&fixture.repo_path).is_none());
}

#[cfg(unix)]
#[test]
fn test_land_gitlab_pipeline_recovery_finalizes_sweep_interrupted_record() {
    let (fixture, _) = completed_pipeline_fixture();
    let (path, mut operation) = pipeline_operation(&fixture.repo_path);
    operation["status"] = "pending".into();
    operation["created_at_ms"] = 0.into();
    fs::write(&path, serde_json::to_vec_pretty(&operation).unwrap()).unwrap();
    let sweep = Command::new(env!("CARGO_BIN_EXE_gg"))
        .args(["co", "sweep-trigger"])
        .current_dir(&fixture.other_worktree)
        .env("HOME", &fixture.test_home)
        .env("PATH", &fixture.path)
        .output()
        .unwrap();
    assert!(
        sweep.status.success(),
        "{}",
        String::from_utf8_lossy(&sweep.stderr)
    );
    let interrupted: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(interrupted["status"], "interrupted");

    let output = fixture.land_command(&PIPELINE_LAND_ARGS).output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    let recovered: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    assert_eq!(recovered["status"], "committed");
}

#[cfg(unix)]
#[test]
fn test_land_gitlab_finalizes_pipeline_mutation_when_queue_request_fails() {
    let fixture = WaitingLandFixture::new();
    fixture.use_gitlab_provider();
    fixture.enable_gitlab_merge_trains();
    fixture.add_second_entry();
    let pipeline_state = fixture.repo_path.join("fake-retarget-pipeline");
    fs::write(&pipeline_state, "missing").expect("require a pipeline after retargeting");
    fixture.block_second_gitlab_landing_request(false);

    let (output, operation_id) = run_blocked_landing_and_capture_pending(
        &fixture,
        &[
            "land",
            "--until",
            "2",
            "--wait",
            "--jsonl",
            "--no-clean",
            "--no-squash",
            "--rebase-if-needed",
        ],
    );
    let stdout = String::from_utf8(output.stdout).expect("land stdout");
    let summary: Value = serde_json::from_str(stdout.lines().last().expect("summary event"))
        .expect("parse summary event");

    assert_eq!(summary["status"], "error", "{summary}");
    assert!(
        summary["error"]
            .as_str()
            .is_some_and(|error| error.contains("landing request failed")),
        "{summary}"
    );
    assert!(
        std::path::PathBuf::from(format!("{}.started", pipeline_state.display())).exists(),
        "the pipeline must be created before the final queue request"
    );
    assert!(
        !fixture.queued_request().contains("merge_requests/42"),
        "MR !42 must not have a successful queue marker"
    );
    let records = land_operation_records(&fixture.repo_path);
    let pipeline_record = records
        .iter()
        .find(|record| record["id"].as_str() == Some(operation_id.as_str()))
        .expect("same pipeline and queue operation");
    assert_eq!(
        pipeline_record["status"], "committed",
        "the failed queue segment must be finalized: {pipeline_record}"
    );
    assert_eq!(
        pipeline_record["touched_remote"], true,
        "the successful pipeline mutation must remain non-undoable: {pipeline_record}"
    );
}

#[cfg(unix)]
#[test]
fn test_land_jsonl_disconnect_after_pipeline_creation_finalizes_remote_state() {
    for succeeds in [true, false] {
        let fixture = WaitingLandFixture::new();
        fixture.use_gitlab_provider();
        fixture.enable_gitlab_merge_trains();
        fixture.add_second_entry();
        let pipeline_state = fixture.repo_path.join("fake-retarget-pipeline");
        fs::write(&pipeline_state, "missing").expect("require a pipeline after retargeting");
        fixture.block_second_gitlab_landing_request(succeeds);

        let (output, operation_id) = disconnect_jsonl_and_capture_pending_landing(
            &fixture,
            &[
                "land",
                "--until",
                "2",
                "--wait",
                "--jsonl",
                "--no-clean",
                "--no-squash",
                "--rebase-if-needed",
            ],
        );

        assert!(!output.status.success(), "disconnected JSONL must fail");
        assert!(
            std::path::PathBuf::from(format!("{}.started", pipeline_state.display())).exists(),
            "the pipeline transition must occur before disconnecting"
        );
        assert_eq!(
            fixture.queued_request().contains("merge_requests/42"),
            succeeds,
            "the final queue marker must match the provider result"
        );
        let records = land_operation_records(&fixture.repo_path);
        let record = records
            .iter()
            .find(|record| record["id"] == operation_id)
            .expect("same operation after stream disconnect");
        assert_eq!(
            record["status"], "committed",
            "the exact blocked segment must be finalized before streaming: {record}"
        );
        assert_eq!(
            record["touched_remote"], true,
            "the exact blocked segment must remain non-undoable: {record}"
        );
    }
}

#[cfg(unix)]
#[test]
fn test_land_gitlab_merge_train_wait_stops_when_pipeline_fails_before_joining_train() {
    let fixture = WaitingLandFixture::new();
    fixture.use_gitlab_provider();
    fixture.enable_gitlab_merge_trains();
    fixture.set_glab_pipeline_status("running");

    let land = fixture.start_land_with_args(&["land", "--all", "--wait", "--jsonl", "--no-clean"]);
    fixture.wait_until_queued();
    fixture.set_glab_pipeline_status("failed");

    let output = land.wait_with_output().expect("wait for land");
    let stdout = String::from_utf8(output.stdout).expect("stdout should be UTF-8");
    let summary: Value = serde_json::from_str(stdout.lines().last().expect("summary event"))
        .expect("parse summary event");
    assert_eq!(summary["event"], "summary");
    assert!(
        summary["error"]
            .as_str()
            .is_some_and(|error| error.contains("pipeline failed")),
        "a failed pipeline must end the merge-train wait: {summary}"
    );
}

#[cfg(unix)]
#[test]
fn test_land_gitlab_merge_train_wait_requeues_when_a_push_cancels_auto_merge() {
    let fixture = WaitingLandFixture::new();
    fixture.use_gitlab_provider();
    fixture.enable_gitlab_merge_trains();
    fixture.set_glab_pipeline_status("running");

    let land = fixture.start_land_with_args(&["land", "--all", "--wait", "--jsonl", "--no-clean"]);
    fixture.wait_until_queued();
    // A push to the source branch moves the MR head and makes GitLab cancel
    // auto-merge.
    fixture.push_and_cancel_auto_merge();

    let deadline = Instant::now() + Duration::from_secs(60);
    while !fixture.requeued.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        fixture.requeued.exists(),
        "land never re-queued the MR after auto-merge was cancelled"
    );
    let requeue = fs::read_to_string(&fixture.requeued).expect("read re-queue request");
    assert!(requeue.contains("auto_merge=true"), "{requeue}");
    assert!(requeue.contains("squash=true"), "{requeue}");

    fs::write(&fixture.merged, "merged\n").expect("complete fake merge train");
    let output = land.wait_with_output().expect("wait for land");
    let stdout = String::from_utf8(output.stdout).expect("stdout should be UTF-8");
    let stderr = String::from_utf8(output.stderr).expect("stderr should be UTF-8");
    // The pushed head is the review's head now; completion of the merged MR
    // does not compare it with the local entry branch (spec W2).
    assert!(output.status.success(), "{stdout}{stderr}");

    let events: Vec<Value> = stdout
        .lines()
        .map(|line| serde_json::from_str(line).expect("parse JSONL event"))
        .collect();
    assert!(
        events.iter().any(|event| event["event"] == "wait"
            && event["status"] == "warning"
            && event["error"]
                .as_str()
                .is_some_and(|error| error.contains("re-queued"))),
        "a wait event must report the re-queue: {stdout}"
    );
    let summary = events.last().expect("summary event");
    assert_eq!(summary["event"], "summary", "{stdout}");
    assert!(summary["error"].is_null(), "{stdout}");
}

#[cfg(unix)]
#[test]
fn test_land_gitlab_merge_train_wait_stops_when_auto_merge_cancelled_without_a_push() {
    let fixture = WaitingLandFixture::new();
    fixture.use_gitlab_provider();
    fixture.enable_gitlab_merge_trains();
    fixture.set_glab_pipeline_status("running");

    let land = fixture.start_land_with_args(&["land", "--all", "--wait", "--jsonl", "--no-clean"]);
    fixture.wait_until_queued();
    // Same head: the train pipeline failed or someone cancelled auto-merge.
    fs::write(&fixture.auto_merge_dropped, "dropped\n").expect("drop fake auto-merge");

    let output = land.wait_with_output().expect("wait for land");
    let stdout = String::from_utf8(output.stdout).expect("stdout should be UTF-8");
    let summary: Value = serde_json::from_str(stdout.lines().last().expect("summary event"))
        .expect("parse summary event");
    assert_eq!(summary["event"], "summary");
    assert!(
        summary["error"]
            .as_str()
            .is_some_and(|error| error.contains("removed") && error.contains("without a new push")),
        "the wait must stop without re-queueing: {summary}"
    );
    assert!(
        !fixture.requeued.exists(),
        "gg must not re-queue an MR whose head did not move"
    );
}

#[cfg(unix)]
#[test]
fn test_land_gitlab_no_squash_turns_off_mr_squash_before_queueing() {
    let fixture = WaitingLandFixture::new();
    fixture.use_gitlab_provider();
    fixture.enable_gitlab_merge_trains();
    fs::write(&fixture.squash_option, "default_on").expect("set fake squash option");
    fs::write(&fixture.mr_squash, "on\n").expect("enable fake MR squash");

    let land = fixture.start_land_with_args(&[
        "land",
        "--all",
        "--wait",
        "--jsonl",
        "--no-clean",
        "--no-squash",
    ]);
    fixture.wait_until_queued();
    let squash_update =
        fs::read_to_string(&fixture.squash_disabled).expect("MR squash must be turned off first");
    assert!(squash_update.contains("squash=false"), "{squash_update}");
    let request = fixture.queued_request();
    assert!(request.contains("squash=false"), "{request}");

    fs::write(&fixture.merged, "merged\n").expect("complete fake merge train");
    let output = land.wait_with_output().expect("wait for land");
    let stdout = String::from_utf8(output.stdout).expect("stdout should be UTF-8");
    let stderr = String::from_utf8(output.stderr).expect("stderr should be UTF-8");
    assert!(output.status.success(), "land failed: {stderr}");
    assert!(stdout.contains("squash_checkpoint") && stdout.contains("\"squash\":false"));
    let records = land_operation_records(&fixture.repo_path);
    let squash_record = records
        .iter()
        .find(|record| record["args"].to_string().contains("gitlab:squash_disable"))
        .expect("dedicated squash operation");
    assert_eq!(squash_record["status"], "committed");
    assert_eq!(
        squash_record["remote_effects"],
        serde_json::json!([{"kind":"pr_squash_updated","number":41,"squash":false}])
    );
}

#[cfg(unix)]
#[test]
fn test_land_gitlab_no_squash_rechecks_approval_before_put() {
    let fixture = WaitingLandFixture::new();
    fixture.use_gitlab_provider();
    fs::write(&fixture.squash_option, "default_on").expect("set fake squash option");
    fs::write(&fixture.mr_squash, "on\n").expect("enable fake MR squash");
    fs::write(&fixture.approval_regress, "2\n").expect("regress third approval lookup");

    let output = fixture
        .land_command(&["land", "--json", "--no-clean", "--no-squash"])
        .output()
        .expect("run land");
    let result: Value = serde_json::from_slice(&output.stdout).expect("parse land JSON");

    assert!(!output.status.success());
    assert!(result["land"]["error"]
        .as_str()
        .or_else(|| result["error"].as_str())
        .is_some_and(|error| error.contains("MR !41 is not approved")));
    assert_eq!(
        fs::read_to_string(format!("{}.calls", fixture.approval_regress.display()))
            .expect("approval call count")
            .trim(),
        "3"
    );
    assert!(
        !fixture.squash_disabled.exists(),
        "squash PUT marker exists"
    );
    assert!(
        !std::path::PathBuf::from(format!("{}.attempts", fixture.squash_disabled.display()))
            .exists()
    );
    let record = land_operation_records(&fixture.repo_path)
        .pop()
        .expect("approval refusal segment");
    assert_eq!(record["status"], "committed", "{record}");
    assert_eq!(record["touched_remote"], false, "{record}");
    assert_eq!(record["remote_effects"], serde_json::json!([]));
    assert_eq!(record["refs_after"], record["refs_before"]);
    assert!(gitlab_landing_attempt(&fixture.repo_path).is_none());
}

#[cfg(unix)]
#[test]
fn test_land_gitlab_wait_no_squash_rechecks_approval_inside_squash_segment() {
    let fixture = WaitingLandFixture::new();
    fixture.use_gitlab_provider();
    fixture.set_glab_pipeline_status("pending");
    fs::write(
        fixture.readiness_poll.with_extension("enabled"),
        "enabled\n",
    )
    .expect("enable readiness-poll handshake");
    fs::write(&fixture.squash_option, "default_on").expect("set fake squash option");
    fs::write(&fixture.mr_squash, "on\n").expect("enable fake MR squash");
    let refs_before = Command::new("git")
        .args(["for-each-ref", "--format=%(refname) %(objectname)"])
        .current_dir(&fixture.repo_path)
        .output()
        .expect("snapshot refs")
        .stdout;

    let mut command = fixture.land_command(&[
        "land",
        "--all",
        "--wait",
        "--jsonl",
        "--no-clean",
        "--no-squash",
    ]);
    let land = ProcessGroupGuard::spawn(&mut command).expect("start waiting land");
    wait_for_file(&fixture.readiness_poll);
    assert_eq!(
        fs::read_to_string(fixture.readiness_poll.with_extension("view-calls"))
            .unwrap()
            .trim(),
        "3"
    );
    fixture.mark_unapproved();
    fixture.set_glab_pipeline_status("success");
    fs::write(
        fixture.readiness_poll.with_extension("release"),
        "release\n",
    )
    .expect("release readiness poll");
    let output = land
        .wait_with_output_timeout(Duration::from_secs(30))
        .expect("wait for bounded land");
    let stdout = String::from_utf8(output.stdout).expect("land stdout");
    let events: Vec<Value> = stdout
        .lines()
        .map(|line| serde_json::from_str(line).expect("parse JSONL event"))
        .collect();
    let terminal = events.last().expect("terminal summary event");
    let error = &events[events.len() - 2];

    assert!(!output.status.success(), "{stdout}");
    assert_eq!(error["event"], "error", "{error}");
    assert_eq!(error["message"], "MR !41 is not approved", "{error}");
    assert_eq!(terminal["event"], "summary", "{terminal}");
    assert_eq!(terminal["status"], "error", "{terminal}");
    assert_eq!(terminal["error"], "MR !41 is not approved", "{terminal}");
    assert!(
        !events
            .iter()
            .any(|event| matches!(event["event"].as_str(), Some("entry" | "squash_checkpoint"))),
        "{stdout}"
    );
    assert!(
        !fixture.squash_disabled.exists(),
        "squash PUT marker exists"
    );
    assert!(!fixture.merged.exists(), "downstream merge marker exists");
    assert!(gitlab_landing_attempt(&fixture.repo_path).is_none());
    let records = land_operation_records(&fixture.repo_path);
    assert_eq!(records.len(), 1, "{records:?}");
    assert_eq!(records[0]["status"], "committed", "{records:?}");
    assert_eq!(records[0]["touched_remote"], false, "{records:?}");
    assert_eq!(records[0]["remote_effects"], serde_json::json!([]));
    assert_eq!(records[0]["refs_after"], records[0]["refs_before"]);
    let refs_after = Command::new("git")
        .args(["for-each-ref", "--format=%(refname) %(objectname)"])
        .current_dir(&fixture.repo_path)
        .output()
        .expect("read refs")
        .stdout;
    assert_eq!(refs_after, refs_before);
}

#[cfg(unix)]
#[test]
fn test_land_gitlab_squash_approval_lookup_failure_finalizes_proven_noop() {
    let fixture = WaitingLandFixture::new();
    fixture.use_gitlab_provider();
    fs::write(&fixture.squash_option, "default_on").unwrap();
    fs::write(&fixture.mr_squash, "on\n").unwrap();
    fs::write(&fixture.approval_regress, "fail-squash-segment\n").unwrap();
    let refs_before = Command::new("git")
        .args(["for-each-ref", "--format=%(refname) %(objectname)"])
        .current_dir(&fixture.repo_path)
        .output()
        .unwrap()
        .stdout;

    let output = fixture
        .land_command(&["land", "--jsonl", "--no-clean", "--no-squash"])
        .output()
        .unwrap();
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(!output.status.success(), "{stdout}");
    assert!(stdout.contains("MR !41 is not approved"), "{stdout}");
    assert!(fixture.approval_regress.with_extension("failed").exists());
    assert!(!stdout.contains("squash_checkpoint"), "{stdout}");
    assert!(!fixture.squash_disabled.exists());
    assert!(!fixture.queued.exists() && !fixture.merged.exists());
    let records = land_operation_records(&fixture.repo_path);
    assert_eq!(records.len(), 1, "{records:?}");
    assert_eq!(records[0]["status"], "committed");
    assert_eq!(records[0]["touched_remote"], false);
    assert_eq!(records[0]["remote_effects"], serde_json::json!([]));
    assert_eq!(records[0]["refs_after"], records[0]["refs_before"]);
    assert_eq!(
        Command::new("git")
            .args(["for-each-ref", "--format=%(refname) %(objectname)"])
            .current_dir(&fixture.repo_path)
            .output()
            .unwrap()
            .stdout,
        refs_before
    );
    assert!(gitlab_landing_attempt(&fixture.repo_path).is_none());
}

#[cfg(unix)]
#[test]
fn test_land_gitlab_ambiguous_applied_squash_reconciles_without_second_put() {
    let fixture = WaitingLandFixture::new();
    fixture.use_gitlab_provider();
    fs::write(&fixture.squash_option, "default_on").expect("set fake squash option");
    fs::write(&fixture.mr_squash, "on\n").expect("enable fake MR squash");
    fixture.fail_gitlab_squash_update_response();
    let args = ["land", "--json", "--no-clean", "--no-squash"];

    assert!(!fixture
        .land_command(&args)
        .output()
        .unwrap()
        .status
        .success());
    fs::remove_file(&fixture.landing_request_fail).unwrap();
    let restart = fixture.land_command(&args).output().unwrap();
    assert!(
        restart.status.success(),
        "{}",
        String::from_utf8_lossy(&restart.stderr)
    );
    assert_eq!(
        fs::read_to_string(format!("{}.attempts", fixture.squash_disabled.display()))
            .unwrap()
            .lines()
            .count(),
        1,
        "ambiguous PUT was retried"
    );
    assert!(gitlab_landing_attempt(&fixture.repo_path).is_none());
}

#[cfg(unix)]
#[test]
fn test_land_gitlab_squash_veto_noop_and_unapplied_ambiguity_fail_closed() {
    let args = ["land", "--json", "--no-clean", "--no-squash"];

    let noop = WaitingLandFixture::new();
    noop.use_gitlab_provider();
    fs::write(&noop.squash_option, "default_on").expect("set squash policy");
    fs::write(&noop.approval_regress, "fail-squash-segment\n").unwrap();
    let output = noop.land_command(&args).output().unwrap();
    assert!(output.status.success());
    assert!(!noop.approval_regress.with_extension("failed").exists());

    assert!(!noop.squash_disabled.exists());
    assert!(
        !serde_json::to_string(&land_operation_records(&noop.repo_path))
            .unwrap()
            .contains("gitlab:squash_disable")
    );

    let veto = WaitingLandFixture::new();
    veto.use_gitlab_provider();
    fs::write(&veto.squash_option, "default_on").expect("set squash policy");
    fs::write(&veto.mr_squash, "on\n").expect("enable squash");
    fs::write(
        veto.repo_path.join("fake-retarget-pipeline"),
        "identity-change",
    )
    .expect("change fresh identity");
    let output = veto.land_command(&args).output().unwrap();
    assert!(!output.status.success());
    assert!(
        !veto.squash_disabled.exists(),
        "identity veto must precede PUT"
    );
    let veto_record = land_operation_records(&veto.repo_path)
        .pop()
        .expect("no-effect segment");
    assert_eq!(veto_record["status"], "committed");
    assert_eq!(veto_record["touched_remote"], false);

    let ambiguous = WaitingLandFixture::new();
    ambiguous.use_gitlab_provider();
    fs::write(&ambiguous.squash_option, "default_on").expect("set squash policy");
    fs::write(&ambiguous.mr_squash, "on\n").expect("enable squash");
    fs::write(
        &ambiguous.landing_request_fail,
        "squash-unapplied-response-fail\n",
    )
    .expect("fail unapplied PUT");
    for _ in 0..2 {
        assert!(!ambiguous
            .land_command(&args)
            .output()
            .unwrap()
            .status
            .success());
    }
    let attempts = fs::read_to_string(format!("{}.attempts", ambiguous.squash_disabled.display()))
        .expect("read attempts");
    // GitLab still shows squash enabled, so the ambiguous PUT was not applied
    // and the restart sends it again (disabling squash is idempotent).
    assert_eq!(attempts.lines().count(), 2, "unapplied PUT was not retried");
    assert!(
        !ambiguous.merged.exists(),
        "downstream merge must remain blocked"
    );
}

/// GitLab refusing the squash update (403) is still reported as an uncertain
/// outcome, not as a rejection (known bug B2, kept by the executor
/// refactor): Land stops with `gg reconcile` guidance, the entry stays
/// attempted and its segment pending, and the rerun finds squash still on
/// and sends the update again.
#[cfg(unix)]
#[test]
fn test_land_gitlab_squash_refusal_stays_uncertain() {
    let fixture = WaitingLandFixture::new();
    fixture.use_gitlab_provider();
    fs::write(&fixture.squash_option, "default_on").unwrap();
    fs::write(&fixture.mr_squash, "on\n").unwrap();
    fs::write(&fixture.landing_request_fail, "squash-forbidden\n").unwrap();
    let args = ["land", "--json", "--no-clean", "--no-squash"];
    let attempts = || {
        fs::read_to_string(format!("{}.attempts", fixture.squash_disabled.display()))
            .unwrap_or_default()
            .lines()
            .count()
    };

    for run in 1..=2 {
        let output = fixture.land_command(&args).output().unwrap();
        // `--json` reports the error on stdout.
        let printed = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(!output.status.success(), "run {run}: {printed}");
        assert!(
            printed.contains("Remote mutation outcome is uncertain"),
            "run {run}: {printed}"
        );
        assert!(
            printed.contains(
                "squash update of !41 (GitLab landing request): squash update for MR !41 is unresolved: "
            ),
            "run {run}: {printed}"
        );
        assert!(printed.contains("403 Forbidden"), "run {run}: {printed}");
        assert!(
            printed.contains("gg will not resubmit it"),
            "run {run}: {printed}"
        );
        assert!(!printed.contains("rejected"), "run {run}: {printed}");
        assert_eq!(attempts(), run, "run {run} sends one squash update");
        let attempt = gitlab_landing_attempt(&fixture.repo_path).expect("attempt entry");
        assert_eq!(attempt["action"], "squash_disable");
        assert_eq!(attempt["state"], "attempted");
        let record = land_operation_records(&fixture.repo_path)
            .into_iter()
            .rfind(|record| record["id"] == attempt["operation_id"])
            .expect("squash segment");
        assert_eq!(record["status"], "pending", "run {run}: {record}");
        assert_eq!(record["touched_remote"], true, "run {run}: {record}");
        assert!(record["remote_effects"].as_array().unwrap().is_empty());
        assert!(!fixture.merged.exists(), "run {run} must not merge");
    }
}

#[cfg(unix)]
#[test]
fn test_land_gitlab_squash_recovery_rejects_corrupt_foreign_terminal_and_handoff() {
    // Corrupted record evidence ("schema", "effect") no longer gates
    // recovery: the squash setting on GitLab decides it, and disabling it
    // again is idempotent. A closed or draft MR, or a marker whose action no
    // longer matches, still stops before any PUT.
    for case in ["terminal", "draft", "pipeline"] {
        let fixture = WaitingLandFixture::new();
        fixture.use_gitlab_provider();
        fs::write(&fixture.squash_option, "default_on").unwrap();
        fs::write(&fixture.mr_squash, "on\n").unwrap();
        fs::write(
            &fixture.landing_request_fail,
            "squash-unapplied-response-fail\n",
        )
        .unwrap();
        let args = ["land", "--json", "--no-clean", "--no-squash"];
        let _ = fixture.land_command(&args).output().unwrap();
        let config_path = fixture.repo_path.join(".git/gg/config.json");
        let mut config: Value = serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
        let mut attempt = crate::helpers::gitlab_landing_attempt(&config, "land-wait");
        let operation_id = attempt["operation_id"].as_str().unwrap().to_string();
        let record_path = fixture
            .repo_path
            .join(format!(".git/gg/operations/{operation_id}.json"));
        let record: Value = serde_json::from_slice(&fs::read(&record_path).unwrap()).unwrap();
        let retarget = fixture.repo_path.join("fake-retarget-pipeline");
        match case {
            "terminal" => fs::write(&retarget, "closed-on-landing").unwrap(),
            "draft" => fs::write(&retarget, "draft-on-landing").unwrap(),
            "pipeline" => attempt["action"] = Value::from("pipeline_start"),
            _ => unreachable!(),
        }
        crate::helpers::replace_gitlab_slot(
            &mut config,
            "land-wait",
            "gitlab_landing_attempt",
            attempt,
        );
        fs::write(&record_path, serde_json::to_vec_pretty(&record).unwrap()).unwrap();
        fs::write(&config_path, serde_json::to_vec_pretty(&config).unwrap()).unwrap();
        let restart = fixture.land_command(&args).output().unwrap();
        assert!(
            !restart.status.success(),
            "{case} recovery must fail closed"
        );
        let attempts =
            fs::read_to_string(format!("{}.attempts", fixture.squash_disabled.display())).unwrap();
        assert_eq!(attempts.lines().count(), 1, "{case} retried the PUT");
        assert!(!fixture.merged.exists(), "{case} allowed downstream merge");
    }
}

#[cfg(unix)]
#[test]
fn test_land_gitlab_untouched_squash_recovery_does_not_undo_intervening_ref_move() {
    let fixture = WaitingLandFixture::new();
    fixture.use_gitlab_provider();
    fs::write(&fixture.squash_option, "default_on").unwrap();
    fs::write(&fixture.mr_squash, "on\n").unwrap();
    fs::write(
        &fixture.landing_request_fail,
        "squash-unapplied-response-fail",
    )
    .unwrap();
    let args = ["land", "--json", "--no-clean", "--no-squash"];
    let _ = fixture.land_command(&args).output().unwrap();

    let config: Value =
        serde_json::from_slice(&fs::read(fixture.repo_path.join(".git/gg/config.json")).unwrap())
            .unwrap();
    let attempt = crate::helpers::gitlab_landing_attempt(&config, "land-wait");
    let id = attempt["operation_id"].as_str().unwrap();
    let record_path = fixture
        .repo_path
        .join(format!(".git/gg/operations/{id}.json"));
    let mut record: Value = serde_json::from_slice(&fs::read(&record_path).unwrap()).unwrap();
    record["touched_remote"] = false.into();
    fs::write(&record_path, serde_json::to_vec_pretty(&record).unwrap()).unwrap();

    let moved =
        fs::read_to_string(fixture.repo_path.join(".git/refs/heads/testuser/land-wait")).unwrap();
    run_git(
        &fixture.repo_path,
        &["update-ref", "refs/heads/testuser/other", moved.trim()],
    );
    fixture.fail_gitlab_merge_settings_lookup();
    let _ = fixture.land_command(&args).output().unwrap();
    assert!(gitlab_landing_attempt(&fixture.repo_path).is_none());
    let committed: Value = serde_json::from_slice(&fs::read(&record_path).unwrap()).unwrap();
    assert_eq!(committed["refs_after"], committed["refs_before"]);

    let undo = fixture
        .land_command(&["undo", id, "--json"])
        .output()
        .unwrap();
    assert!(!undo.status.success(), "moved ref must make undo refuse");
    let after =
        fs::read_to_string(fixture.repo_path.join(".git/refs/heads/testuser/other")).unwrap();
    assert_eq!(after.trim(), moved.trim());
}

#[cfg(unix)]
#[test]
fn test_land_gitlab_no_squash_records_remote_touch_when_landing_request_fails() {
    let fixture = WaitingLandFixture::new();
    fixture.use_gitlab_provider();
    fixture.enable_gitlab_merge_trains();
    fs::write(&fixture.squash_option, "default_on").expect("set fake squash option");
    fs::write(&fixture.mr_squash, "on\n").expect("enable fake MR squash");
    fixture.fail_gitlab_landing_request();

    let output = fixture
        .start_land_with_args(&["land", "--json", "--no-clean", "--no-squash"])
        .wait_with_output()
        .expect("wait for land");
    let stdout = String::from_utf8(output.stdout).expect("stdout should be UTF-8");
    let result: Value = serde_json::from_str(&stdout).expect("parse land JSON");

    assert!(
        fixture.squash_disabled.exists(),
        "MR squash must be disabled before the final request"
    );
    assert!(!fixture.queued.exists(), "final landing request must fail");
    assert!(result["land"]["error"]
        .as_str()
        .is_some_and(|error| error.contains("landing request failed")));

    let records = land_operation_records(&fixture.repo_path);
    assert_eq!(records.len(), 2, "expected squash and queue segments");
    assert!(records
        .iter()
        .all(|record| record["status"] == "committed" && record["touched_remote"] == true));
    assert!(records
        .iter()
        .any(|record| record["remote_effects"][0]["kind"] == "pr_squash_updated"));
}

#[cfg(unix)]
fn assert_failed_landing_attempt_is_committed(fixture: &WaitingLandFixture, args: &[&str]) {
    let output = fixture
        .start_land_with_args(args)
        .wait_with_output()
        .expect("wait for land");
    assert!(
        output.status.success(),
        "structured land must report failure in its payload"
    );
    let stdout = String::from_utf8(output.stdout).expect("stdout should be UTF-8");
    let result: Value = serde_json::from_str(&stdout).expect("parse land JSON");
    assert!(
        result["land"]["error"]
            .as_str()
            .is_some_and(|error| error.contains("landing request failed")),
        "the structured response must report the failed landing request: {result}"
    );
    assert!(
        !fixture.queued.exists(),
        "a failed landing request must not create the success marker"
    );
    assert!(
        !std::path::PathBuf::from(format!("{}.glab", fixture.merged.display())).exists(),
        "a failed direct merge must not create the GitLab merge-success marker"
    );
    let records = land_operation_records(&fixture.repo_path);
    assert_eq!(records.len(), 1, "expected one land operation: {records:?}");
    assert_eq!(records[0]["status"], "committed");
    assert_eq!(records[0]["touched_remote"], true);
}

#[cfg(unix)]
#[test]
fn test_land_merge_train_failure_records_remote_uncertainty_before_attempt() {
    let fixture = WaitingLandFixture::new();
    fixture.use_gitlab_provider();
    fixture.enable_gitlab_merge_trains();
    fixture.fail_gitlab_landing_request();
    assert_failed_landing_attempt_is_committed(&fixture, &["land", "--json", "--no-clean"]);
}

#[cfg(unix)]
#[test]
fn test_land_auto_merge_failure_records_remote_uncertainty_before_attempt() {
    let fixture = WaitingLandFixture::new();
    fixture.use_gitlab_provider();
    fixture.fail_gitlab_landing_request();
    assert_failed_landing_attempt_is_committed(
        &fixture,
        &["land", "--json", "--auto-merge", "--no-clean"],
    );
}

#[cfg(unix)]
#[test]
fn test_land_gitlab_auto_merge_lost_response_recovery_is_at_most_once() {
    let fixture = WaitingLandFixture::new();
    fixture.use_gitlab_provider();
    fs::write(
        &fixture.landing_request_fail,
        "auto-merge-applied-response-fail\n",
    )
    .expect("fail the response after enabling auto-merge");
    let args = ["land", "--json", "--auto-merge", "--no-clean"];
    let attempts = || {
        fs::read_to_string(format!(
            "{}.attempts",
            fixture.landing_request_fail.display()
        ))
        .map(|text| text.lines().count())
        .unwrap_or(0)
    };

    // The PUT reaches GitLab but its response is lost. Land re-reads the MR
    // once, sees auto-merge set, and reports it queued in the same run.
    let first = fixture
        .land_command(&args)
        .output()
        .expect("run first Land");
    let first_text = land_output_text(&first);
    assert!(first.status.success(), "{first_text}");
    assert!(fixture.queued.exists(), "the PUT must reach GitLab");
    let json: Value = serde_json::from_slice(&first.stdout).expect("land json");
    assert_eq!(
        json["land"]["landed"][0]["action"], "queued",
        "{first_text}"
    );
    assert!(
        gitlab_landing_attempt(&fixture.repo_path).is_none(),
        "{first_text}"
    );
    assert_eq!(attempts(), 1);
    let records = land_operation_records(&fixture.repo_path);
    let queue = records
        .iter()
        .find(|record| {
            record["args"]
                .as_array()
                .is_some_and(|args| args.iter().any(|arg| arg == "gitlab:queue_auto_merge"))
        })
        .expect("queue operation");
    assert_eq!(queue["status"], "committed", "{queue}");
    assert_eq!(queue["touched_remote"], true, "{queue}");

    // A rerun sees the MR already queued and sends nothing.
    fs::remove_file(&fixture.landing_request_fail).unwrap();
    let second = fixture.land_command(&args).output().expect("restart Land");
    let second_text = land_output_text(&second);
    assert!(second.status.success(), "{second_text}");
    assert_eq!(
        attempts(),
        1,
        "the auto-merge PUT was repeated: {second_text}"
    );
}

#[cfg(unix)]
#[test]
fn test_land_gitlab_merge_train_lost_response_restart_is_at_most_once() {
    let (fixture, pipeline_output) = completed_pipeline_fixture();
    assert!(
        !pipeline_output.status.success(),
        "the completed pipeline handoff must stop at its broken checkpoint"
    );
    let pipeline_handoff = gitlab_landing_attempt(&fixture.repo_path)
        .expect("completed pipeline handoff must remain durable");
    assert_eq!(pipeline_handoff["action"], "pipeline_start");
    assert_eq!(pipeline_handoff["state"], "completed");
    let pipeline_operation_id = pipeline_handoff["operation_id"]
        .as_str()
        .expect("pipeline operation ID")
        .to_string();

    fs::write(
        &fixture.landing_request_fail,
        "merge-train-applied-response-fail\n",
    )
    .expect("lose the response after accepting the merge-train POST");
    let first = fixture
        .land_command(&PIPELINE_LAND_ARGS)
        .output()
        .expect("queue merge train");
    let first_text = format!(
        "{}{}",
        String::from_utf8_lossy(&first.stdout),
        String::from_utf8_lossy(&first.stderr)
    );
    assert!(first.status.success(), "{first_text}");
    // The POST reached GitLab but its response was lost. Land re-reads the MR
    // once, sees it queued, and reports it queued in the same run.
    let summary: Value = serde_json::from_str(
        String::from_utf8_lossy(&first.stdout)
            .lines()
            .last()
            .expect("summary event"),
    )
    .expect("land summary");
    assert!(summary["error"].is_null(), "{first_text}");
    assert!(
        fixture
            .queued_request()
            .contains("merge_trains/merge_requests/42"),
        "the fake provider must accept the initial queue POST"
    );
    let attempts_path = std::path::PathBuf::from(format!("{}.attempts", fixture.queued.display()));
    let attempts = || {
        fs::read_to_string(&attempts_path)
            .expect("read merge-train attempts")
            .lines()
            .count()
    };
    assert_eq!(attempts(), 1);
    let config: Value =
        serde_json::from_slice(&fs::read(fixture.repo_path.join(".git/gg/config.json")).unwrap())
            .unwrap();
    assert!(
        crate::helpers::gitlab_merge_train_queue_attempt(&config, "land-wait").is_null(),
        "{config}"
    );
    let queue_operation = land_operation_records(&fixture.repo_path)
        .into_iter()
        .find(|record| {
            record["args"].as_array().is_some_and(|args| {
                args.iter().any(|arg| arg == "gitlab:queue_merge_train")
                    && args.iter().any(|arg| arg == "gitlab:mr=42")
            })
        })
        .expect("queue Land operation");
    assert_ne!(
        queue_operation["id"].as_str(),
        Some(pipeline_operation_id.as_str())
    );
    assert_eq!(queue_operation["status"], "committed");
    assert_eq!(queue_operation["touched_remote"], true);

    // A restart never sends the POST again.
    let restart = fixture
        .land_command(&PIPELINE_LAND_ARGS)
        .output()
        .expect("restart Land");
    let restart_text = land_output_text(&restart);
    assert_eq!(
        attempts(),
        1,
        "restart retried the merge-train POST: {restart_text}"
    );
}

#[cfg(unix)]
#[test]
fn test_land_gitlab_auto_merge_success_clears_attempt_after_finalization() {
    for (mode, action) in [
        (None, "queued"),
        (Some("already-auto-merge"), "already_queued"),
    ] {
        let fixture = WaitingLandFixture::new();
        fixture.use_gitlab_provider();
        if let Some(mode) = mode {
            fs::write(&fixture.landing_request_fail, mode).expect("set provider result");
        }
        let output = fixture
            .land_command(&["land", "--json", "--auto-merge", "--no-clean"])
            .output()
            .expect("run Land");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let response: Value = serde_json::from_slice(&output.stdout).expect("parse Land response");
        assert_eq!(response["land"]["landed"][0]["action"], action);
        let attempts = fs::read_to_string(format!("{}.attempts", fixture.queued.display()))
            .expect("read auto-merge PUT attempts");
        assert_eq!(attempts.lines().count(), 1, "provider PUT count");
        let records = land_operation_records(&fixture.repo_path);
        assert_eq!(records.len(), 1, "expected one Land operation: {records:?}");
        assert_eq!(records[0]["status"], "committed");
        assert!(
            gitlab_landing_attempt(&fixture.repo_path).is_none(),
            "retained attempt"
        );
    }
}

#[cfg(unix)]
#[test]
fn test_land_direct_merge_failure_records_remote_uncertainty_before_attempt() {
    let fixture = WaitingLandFixture::new();
    fixture.use_gitlab_provider();
    fixture.fail_gitlab_landing_request();
    assert_failed_landing_attempt_is_committed(&fixture, &["land", "--json", "--no-clean"]);
}

/// One landing mutation path exercised by the outcome-combination regressions.
#[cfg(unix)]
struct LandingOutcomePath {
    name: &'static str,
    gitlab: bool,
    merge_trains: bool,
    args: &'static [&'static str],
    authority: &'static str,
    marker: Option<&'static str>,
    success_action: &'static str,
}

#[cfg(unix)]
const LANDING_OUTCOME_PATHS: [LandingOutcomePath; 4] = [
    LandingOutcomePath {
        name: "merge-train queue",
        gitlab: true,
        merge_trains: true,
        args: &["land", "--json", "--no-clean"],
        authority: "the merge-train queue attempt marker remains authoritative",
        marker: Some("gitlab_merge_train_queue_attempt"),
        success_action: "queued",
    },
    LandingOutcomePath {
        name: "auto-merge queue",
        gitlab: true,
        merge_trains: false,
        args: &["land", "--json", "--auto-merge", "--no-clean"],
        authority: "the auto-merge attempt marker remains authoritative",
        marker: Some("gitlab_landing_attempt"),
        success_action: "queued",
    },
    LandingOutcomePath {
        name: "direct merge",
        gitlab: true,
        merge_trains: false,
        args: &["land", "--json", "--no-clean"],
        authority: "the direct-merge attempt marker remains authoritative",
        marker: None,
        success_action: "merged",
    },
    LandingOutcomePath {
        name: "direct merge",
        gitlab: false,
        merge_trains: false,
        args: &["land", "--json", "--no-clean"],
        authority: "the direct-merge attempt marker remains authoritative",
        marker: None,
        success_action: "merged",
    },
];

#[cfg(unix)]
fn assert_landing_outcome_combination(path: &LandingOutcomePath, mode: &str) {
    let label = format!(
        "{} on {} with {mode}",
        path.name,
        if path.gitlab { "GitLab" } else { "GitHub" }
    );
    let fixture = WaitingLandFixture::new();
    if path.gitlab {
        fixture.use_gitlab_provider();
    }
    if path.merge_trains {
        fixture.enable_gitlab_merge_trains();
    }
    if mode != "ok" {
        fs::write(&fixture.landing_request_fail, format!("{mode}\n")).expect("set landing mode");
    }

    let output = fixture
        .land_command(path.args)
        .output()
        .expect("run landing outcome scenario");
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let text = format!("{stdout}{}", String::from_utf8_lossy(&output.stderr));

    // Restore the operation and config stores the fake provider blocked.
    let operations_dir = fixture.repo_path.join(".git/gg/operations");
    for entry in fs::read_dir(&operations_dir).expect("list operations") {
        let entry_path = entry.expect("operation entry").path();
        if entry_path.is_dir() {
            fs::remove_dir(&entry_path).expect("remove finalization blocker");
        }
    }
    let config_block = fixture.repo_path.join(".git/gg/config.tmp");
    if config_block.is_dir() {
        fs::remove_dir(&config_block).expect("remove marker-clear blocker");
    }

    let records = land_operation_records(&fixture.repo_path);
    assert_eq!(records.len(), 1, "{label}: {records:?} {text}");
    let record = &records[0];
    let operation_id = record["id"].as_str().expect("operation ID");
    assert_eq!(record["touched_remote"], true, "{label}: {record}");
    let config: Value = serde_json::from_slice(
        &fs::read(fixture.repo_path.join(".git/gg/config.json")).expect("read config"),
    )
    .expect("parse config");
    let marker = path.marker.map(|key| match key {
        "gitlab_merge_train_queue_attempt" => {
            crate::helpers::gitlab_merge_train_queue_attempt(&config, "land-wait")
        }
        _ => crate::helpers::gitlab_landing_attempt(&config, "land-wait"),
    });
    let remote_applied = if path.success_action == "queued" {
        fixture.queued.exists()
    } else {
        fixture.merged.exists()
    };
    let payload: Value = serde_json::from_str(&stdout).expect("parse Land JSON");

    match mode {
        "ok" => {
            assert!(output.status.success(), "{label}: {text}");
            assert_eq!(
                payload["land"]["landed"][0]["action"], path.success_action,
                "{label}: {payload}"
            );
            assert_eq!(record["status"], "committed", "{label}: {record}");
            assert!(remote_applied, "{label}: provider was not mutated");
            if let Some(marker) = marker {
                assert!(marker.is_null(), "{label}: retained marker {marker}");
            }
            return;
        }
        "fail" => {
            assert!(
                output.status.success(),
                "{label}: structured Land reports the failed request in its payload: {text}"
            );
            let error = payload["land"]["error"].as_str().expect("entry error");
            assert!(error.contains("landing request failed"), "{label}: {error}");
            // The provider is re-read once and shows nothing was applied.
            assert!(
                error.contains("shows it was not applied"),
                "{label}: {error}"
            );
            assert_eq!(record["status"], "committed", "{label}: {record}");
            assert!(!remote_applied, "{label}: failed request looked successful");
            if let Some(marker) = marker {
                assert!(marker.is_null(), "{label}: retained marker {marker}");
            }
            return;
        }
        "success-finalization-fail" => {
            assert!(!output.status.success(), "{label}: {text}");
            let error = payload["land"]["error"].as_str().expect("fatal error");
            assert!(error.contains("succeeded remotely"), "{label}: {error}");
            assert!(error.contains("checkpoint failed"), "{label}: {error}");
            assert!(error.contains(operation_id), "{label}: {error}");
            assert!(error.contains(path.authority), "{label}: {error}");
            assert_landed_only_failed_entry(&payload["land"], 41);
            assert_eq!(record["status"], "pending", "{label}: {record}");
            assert!(remote_applied, "{label}: provider was not mutated");
        }
        "fail-finalization-fail" => {
            assert!(!output.status.success(), "{label}: {text}");
            let error = payload["land"]["error"].as_str().expect("fatal error");
            assert!(
                error.contains("Remote mutation outcome is uncertain"),
                "{label}: {error}"
            );
            assert!(error.contains("landing request failed"), "{label}: {error}");
            assert!(
                error.contains("finalization checkpoint also failed"),
                "{label}: {error}"
            );
            assert!(error.contains(operation_id), "{label}: {error}");
            assert!(error.contains(path.authority), "{label}: {error}");
            assert_eq!(record["status"], "pending", "{label}: {record}");
            assert!(!remote_applied, "{label}: failed request looked successful");
        }
        "success-marker-clear-fail" => {
            assert!(!output.status.success(), "{label}: {text}");
            let error = payload["land"]["error"].as_str().expect("fatal error");
            assert!(error.contains("succeeded remotely"), "{label}: {error}");
            assert!(
                error.contains(&format!("operation {operation_id} was finalized")),
                "{label}: {error}"
            );
            assert!(
                error.contains("marker-clear checkpoint failed"),
                "{label}: {error}"
            );
            assert!(error.contains(path.authority), "{label}: {error}");
            assert_eq!(record["status"], "committed", "{label}: {record}");
            assert!(remote_applied, "{label}: provider was not mutated");
        }
        _ => unreachable!(),
    }

    if let Some(marker) = marker {
        assert_eq!(marker["state"], "attempted", "{label}: {marker}");
        assert_eq!(marker["operation_id"], operation_id, "{label}: {marker}");
    }
}

#[cfg(unix)]
#[test]
fn test_land_preserves_provider_and_finalization_outcomes_on_every_path() {
    for path in &LANDING_OUTCOME_PATHS {
        let mut modes = vec![
            "ok",
            "fail",
            "success-finalization-fail",
            "fail-finalization-fail",
        ];
        if path.marker.is_some() {
            modes.push("success-marker-clear-fail");
        }
        for mode in modes {
            assert_landing_outcome_combination(path, mode);
        }
    }
}

#[cfg(unix)]
#[test]
fn test_land_jsonl_disconnect_after_squash_checkpoint_recovers_before_merge() {
    let fixture = WaitingLandFixture::new();
    fixture.use_gitlab_provider();
    fs::write(&fixture.squash_option, "default_on").expect("set fake squash option");
    fs::write(&fixture.mr_squash, "on\n").expect("enable fake MR squash");
    fs::write(&fixture.landing_request_fail, "squash-block-success\n")
        .expect("block squash response");

    let args = ["land", "--jsonl", "--no-clean", "--no-squash"];
    let mut land = fixture.start_land_with_args(&args);
    let stdout = land.stdout.take().expect("capture land stdout");
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    reader.read_line(&mut line).expect("read start event");
    assert_eq!(
        serde_json::from_str::<Value>(line.trim()).unwrap()["event"],
        "start"
    );
    let deadline = Instant::now() + Duration::from_secs(60);
    let started = fixture.landing_request_started();
    while !started.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(started.exists(), "squash PUT never started");
    drop(reader);
    fixture.release_landing_request();

    let output = land.wait_with_output().expect("wait for broken pipe");
    assert!(!output.status.success(), "broken checkpoint pipe must fail");
    assert!(!fixture.merged.exists(), "merge must wait for checkpoint");
    let config_path = fixture.repo_path.join(".git/gg/config.json");
    let config: Value = serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
    assert_eq!(
        crate::helpers::gitlab_landing_attempt(&config, "land-wait")["state"],
        "completed"
    );

    fs::remove_file(&fixture.landing_request_fail).expect("unblock restart");
    let restart = fixture
        .start_land_with_args(&args)
        .wait_with_output()
        .unwrap();
    let stdout = String::from_utf8(restart.stdout).unwrap();
    assert!(restart.status.success(), "{stdout}");
    let events: Vec<Value> = stdout
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let event_pos = |name| {
        events
            .iter()
            .position(|event| event["event"] == name)
            .unwrap()
    };
    assert!(event_pos("start") < event_pos("squash_checkpoint"));
    let config: Value = serde_json::from_slice(&fs::read(config_path).unwrap()).unwrap();
    assert!(crate::helpers::gitlab_landing_attempt(&config, "land-wait").is_null());
}

#[cfg(unix)]
#[test]
fn test_land_jsonl_disconnect_after_successful_merge_train_queue_finalizes_operation() {
    let fixture = WaitingLandFixture::new();
    fixture.use_gitlab_provider();
    fixture.enable_gitlab_merge_trains();
    fixture.block_then_succeed_gitlab_landing_request();

    let output = disconnect_jsonl_after_landing_request_started(
        &fixture,
        &["land", "--jsonl", "--no-clean"],
    );
    assert!(!output.status.success(), "disconnected JSONL must fail");
    assert!(
        fixture.queued.exists(),
        "MR must be queued before streaming"
    );

    let records = land_operation_records(&fixture.repo_path);
    assert_eq!(records.len(), 1, "expected one land operation: {records:?}");
    assert_eq!(records[0]["status"], "committed");
    assert_eq!(records[0]["touched_remote"], true);
}

#[cfg(unix)]
#[test]
fn test_land_jsonl_disconnect_after_successful_auto_merge_queue_finalizes_operation() {
    let fixture = WaitingLandFixture::new();
    fixture.use_gitlab_provider();
    fixture.block_then_succeed_gitlab_landing_request();

    let output = disconnect_jsonl_after_landing_request_started(
        &fixture,
        &["land", "--jsonl", "--auto-merge", "--no-clean"],
    );
    assert!(!output.status.success(), "disconnected JSONL must fail");
    assert!(
        fixture.queued.exists(),
        "MR must be queued before streaming"
    );

    let records = land_operation_records(&fixture.repo_path);
    assert_eq!(records.len(), 1, "expected one land operation: {records:?}");
    assert_eq!(records[0]["status"], "committed");
    assert_eq!(records[0]["touched_remote"], true);
}

#[cfg(unix)]
#[test]
fn test_land_jsonl_disconnect_after_successful_direct_merge_finalizes_operation() {
    let fixture = WaitingLandFixture::new();
    fixture.use_gitlab_provider();
    fixture.block_then_succeed_gitlab_landing_request();

    let output = disconnect_jsonl_after_landing_request_started(
        &fixture,
        &["land", "--jsonl", "--no-clean"],
    );
    assert!(!output.status.success(), "disconnected JSONL must fail");
    assert!(
        fixture.merged.with_extension("glab").exists(),
        "MR must be merged before streaming"
    );

    let records = land_operation_records(&fixture.repo_path);
    assert_eq!(records.len(), 1, "expected one land operation: {records:?}");
    assert_eq!(records[0]["status"], "committed");
    assert_eq!(records[0]["touched_remote"], true);
}

#[cfg(unix)]
#[test]
fn test_land_gitlab_no_squash_preserves_remote_uncertainty_before_update() {
    let fixture = WaitingLandFixture::new();
    fixture.use_gitlab_provider();
    fs::write(&fixture.squash_option, "default_on").expect("set fake squash option");
    fs::write(&fixture.mr_squash, "on\n").expect("enable fake MR squash");
    fixture.fail_gitlab_squash_update_response();

    let output = fixture
        .start_land_with_args(&["land", "--json", "--no-clean", "--no-squash"])
        .wait_with_output()
        .expect("wait for land");

    assert!(
        !output.status.success(),
        "land must report the failed update"
    );
    assert!(
        fixture.squash_disabled.exists(),
        "the fake GitLab server must apply the squash update before the response fails"
    );
    assert!(!fixture.queued.exists(), "the landing request must not run");

    let records = land_operation_records(&fixture.repo_path);
    assert_eq!(records.len(), 1, "expected one land operation: {records:?}");
    assert_eq!(records[0]["status"], "pending");
    assert_eq!(
        records[0]["touched_remote"], true,
        "an ambiguous squash-update outcome must be persisted before the request: {}",
        records[0]
    );
    assert!(records[0]["remote_effects"].as_array().unwrap().is_empty());
}

#[cfg(unix)]
#[test]
fn test_land_readiness_merged_reports_entry_without_requeueing() {
    let fixture = WaitingLandFixture::new();
    fixture.use_gitlab_provider();
    fixture.enable_gitlab_merge_trains();
    fixture.complete_merge_train_status();

    let output = fixture
        .start_land_with_args(&["land", "--wait", "--jsonl", "--no-clean"])
        .wait_with_output()
        .expect("wait for land");
    let stdout = String::from_utf8(output.stdout).expect("stdout should be UTF-8");
    let stderr = String::from_utf8(output.stderr).expect("stderr should be UTF-8");
    assert!(output.status.success(), "land failed: {stderr}");
    assert!(
        !fixture.queued.exists(),
        "merged MR must not be queued again"
    );

    let events: Vec<Value> = stdout
        .lines()
        .map(|line| serde_json::from_str(line).expect("parse JSONL event"))
        .collect();
    assert_eq!(
        events
            .iter()
            .filter(|event| event["event"] == "entry" && event["action"] == "merged")
            .count(),
        1,
        "expected exactly one merged entry: {stdout}"
    );
    let summary = events.last().expect("summary event");
    assert_eq!(summary["event"], "summary");
    assert_eq!(summary["remaining"], 0);
    assert!(summary["error"].is_null(), "{summary}");
}

#[cfg(unix)]
#[test]
fn test_land_jsonl_disconnect_after_readiness_observes_merged_train_finalizes_cleanup() {
    let fixture = WaitingLandFixture::new();
    fixture.use_gitlab_provider();
    fixture.enable_gitlab_merge_trains();
    fixture.set_glab_pipeline_status("running");
    fs::write(&fixture.unapproved, "unapproved\n").expect("hold readiness before merged status");

    let mut land = fixture.start_land_with_args(&["land", "--wait", "--jsonl", "--no-clean"]);
    let stdout = land.stdout.take().expect("capture land stdout");
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    reader.read_line(&mut line).expect("read land start event");
    let start: Value = serde_json::from_str(line.trim()).expect("parse land start event");
    assert_eq!(start["event"], "start");
    line.clear();
    reader
        .read_line(&mut line)
        .expect("read initial readiness wait event");
    let wait: Value = serde_json::from_str(line.trim()).expect("parse readiness wait event");
    assert_eq!(wait["event"], "wait");
    assert_eq!(wait["phase"], "readiness");

    fs::write(&fixture.train_merged, "block\n").expect("block fake merged-train status");
    let status_started =
        std::path::PathBuf::from(format!("{}.started", fixture.train_merged.display()));
    let deadline = Instant::now() + Duration::from_secs(30);
    while !status_started.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(
        status_started.exists(),
        "land never started the terminal merge-train status request"
    );
    drop(reader);
    fs::write(
        format!("{}.release", fixture.train_merged.display()),
        "release\n",
    )
    .expect("release fake merged-train status");

    let output = land.wait_with_output().expect("wait for land");
    assert!(
        !output.status.success(),
        "terminal merged entry must observe the disconnected JSONL consumer"
    );
    assert!(
        !fixture.queued.exists(),
        "an MR already merged through the train must not be queued again"
    );

    let config: Value = serde_json::from_slice(
        &fs::read(fixture.repo_path.join(".git/gg/config.json")).expect("read persisted config"),
    )
    .expect("parse persisted config");
    assert!(
        config["stacks"]["land-wait"]["mrs"]
            .get("c-1111111")
            .is_none(),
        "merged MR mapping must be persisted before the terminal event: {config}"
    );

    let records = land_operation_records(&fixture.repo_path);
    assert!(
        !records.is_empty(),
        "expected cleanup operations: {records:?}"
    );
    assert!(
        records.iter().all(|record| record["status"] == "committed"),
        "all cleanup operations must be finalized: {records:?}"
    );
    assert!(
        records
            .iter()
            .all(|record| record["touched_remote"] == true),
        "all cleanup operations must retain remote-touch metadata: {records:?}"
    );
}

#[cfg(unix)]
#[test]
fn test_land_jsonl_disconnect_after_merge_train_merge_finalizes_cleanup() {
    let fixture = WaitingLandFixture::new();
    fixture.use_gitlab_provider();
    fixture.enable_gitlab_merge_trains();
    fixture.set_glab_pipeline_status("running");

    let mut land =
        fixture.start_land_with_args(&["land", "--all", "--wait", "--jsonl", "--no-clean"]);
    let stdout = land.stdout.take().expect("capture land stdout");
    let mut reader = BufReader::new(stdout);
    let mut saw_queued = false;
    loop {
        let mut line = String::new();
        assert!(
            reader.read_line(&mut line).expect("read JSONL event") > 0,
            "land exited before entering merge-train wait"
        );
        let event: Value = serde_json::from_str(line.trim()).expect("parse JSONL event");
        if event["event"] == "entry"
            && matches!(event["action"].as_str(), Some("queued" | "already_queued"))
        {
            saw_queued = true;
        }
        if saw_queued && event["event"] == "wait" && event["phase"] == "merge_train" {
            break;
        }
    }

    fixture.complete_merge_train_status();
    drop(reader);

    let output = land.wait_with_output().expect("wait for land");
    assert!(
        !output.status.success(),
        "terminal merged event must observe the disconnected JSONL consumer"
    );

    let config: Value = serde_json::from_slice(
        &fs::read(fixture.repo_path.join(".git/gg/config.json")).expect("read persisted config"),
    )
    .expect("parse persisted config");
    assert!(
        config["stacks"]["land-wait"]["mrs"]
            .get("c-1111111")
            .is_none(),
        "merged MR mapping must be persisted before the terminal event: {config}"
    );

    let records = land_operation_records(&fixture.repo_path);
    assert_eq!(
        records.len(),
        2,
        "expected queue and cleanup operations: {records:?}"
    );
    assert!(
        records.iter().all(|record| record["status"] == "committed"),
        "both operation segments must be finalized: {records:?}"
    );
    assert!(
        records
            .iter()
            .all(|record| record["touched_remote"] == true),
        "both operation segments must retain remote-touch metadata: {records:?}"
    );
}

#[cfg(unix)]
#[test]
fn test_land_jsonl_disconnect_after_merge_train_requeue_finalizes_operation() {
    let fixture = WaitingLandFixture::new();
    fixture.use_gitlab_provider();
    fixture.enable_gitlab_merge_trains();
    fixture.set_glab_pipeline_status("running");
    fs::write(&fixture.landing_request_fail, "block-requeue-success\n")
        .expect("block the requeue request");

    let original_branch = run_git(&fixture.repo_path, &["branch", "--show-current"]).1;
    let original_head = run_git(&fixture.repo_path, &["rev-parse", "HEAD"]).1;
    let original_local_refs = run_git(&fixture.repo_path, &["show-ref"]).1;
    let original_remote_refs = Command::new("git")
        .args([
            "--git-dir",
            fixture.remote_path.to_str().unwrap(),
            "show-ref",
        ])
        .output()
        .expect("read original remote refs")
        .stdout;

    let mut land =
        fixture.start_land_with_args(&["land", "--all", "--wait", "--jsonl", "--no-clean"]);
    let stdout = land.stdout.take().expect("capture land stdout");
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    reader.read_line(&mut line).expect("read land start event");
    let start: Value = serde_json::from_str(line.trim()).expect("parse land start event");
    assert_eq!(start["event"], "start");

    fixture.wait_until_queued();
    let initial_operation_ids: Vec<String> = land_operation_records(&fixture.repo_path)
        .iter()
        .map(|record| record["id"].as_str().expect("operation id").to_string())
        .collect();
    assert_eq!(
        initial_operation_ids.len(),
        1,
        "initial queue must have exactly one finalized segment"
    );
    fixture.push_and_cancel_auto_merge();

    let deadline = Instant::now() + Duration::from_secs(60);
    let request_started = fixture.landing_request_started();
    while !request_started.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(request_started.exists(), "requeue request never started");
    let pending: Vec<Value> = land_operation_records(&fixture.repo_path)
        .into_iter()
        .filter(|record| record["status"] == "pending")
        .collect();
    assert_eq!(
        pending.len(),
        1,
        "expected exact pending requeue: {pending:?}"
    );
    let requeue_operation_id = pending[0]["id"]
        .as_str()
        .expect("pending requeue operation id")
        .to_string();
    assert_eq!(
        pending[0]["touched_remote"], true,
        "uncertainty must be durable before the requeue request"
    );
    fixture.release_landing_request();
    while !fixture.requeued.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        fixture.requeued.exists(),
        "land never re-queued the MR before the JSONL disconnect"
    );
    drop(reader);

    let output = land.wait_with_output().expect("wait for land");
    assert!(
        !output.status.success(),
        "land must fail when its JSONL consumer disconnects"
    );
    assert_eq!(
        run_git(&fixture.repo_path, &["branch", "--show-current"]).1,
        original_branch,
        "land must preserve the checkout"
    );
    assert_eq!(
        run_git(&fixture.repo_path, &["rev-parse", "HEAD"]).1,
        original_head,
        "land must preserve HEAD"
    );
    assert_eq!(
        run_git(&fixture.repo_path, &["show-ref"]).1,
        original_local_refs,
        "land must preserve local refs"
    );
    let remote_refs = Command::new("git")
        .args([
            "--git-dir",
            fixture.remote_path.to_str().unwrap(),
            "show-ref",
        ])
        .output()
        .expect("read final remote refs")
        .stdout;
    assert_eq!(
        remote_refs, original_remote_refs,
        "land must preserve remote refs"
    );

    let records = land_operation_records(&fixture.repo_path);
    let requeue_record = records
        .iter()
        .find(|record| record["id"].as_str() == Some(requeue_operation_id.as_str()))
        .expect("same requeue operation after disconnect");
    assert_eq!(
        requeue_record["status"], "committed",
        "the requeue operation must be finalized before the broken-pipe failure returns: {}",
        requeue_record
    );
    assert_eq!(requeue_record["touched_remote"], true);
}

#[cfg(unix)]
#[test]
fn test_land_gitlab_no_squash_refused_when_project_requires_squash() {
    let fixture = WaitingLandFixture::new();
    fixture.use_gitlab_provider();
    fixture.enable_gitlab_merge_trains();
    fs::write(&fixture.squash_option, "always").expect("set fake squash option");

    let output = fixture
        .start_land_with_args(&["land", "--all", "--json", "--no-clean", "--no-squash"])
        .wait_with_output()
        .expect("wait for land");
    let stdout = String::from_utf8(output.stdout).expect("stdout should be UTF-8");
    let stderr = String::from_utf8(output.stderr).expect("stderr should be UTF-8");

    assert!(!output.status.success(), "land must refuse: {stdout}");
    assert!(
        format!("{stdout}{stderr}").contains("requires squashing"),
        "stdout={stdout} stderr={stderr}"
    );
    assert!(!fixture.queued.exists(), "no MR may be queued");
    assert!(!fixture.merged.exists(), "no MR may be merged");
}

#[cfg(unix)]
#[test]
fn test_land_gitlab_refuses_when_project_settings_cannot_be_read() {
    let fixture = WaitingLandFixture::new();
    fixture.use_gitlab_provider();
    fixture.fail_gitlab_merge_settings_lookup();

    let output = fixture
        .start_land_with_args(&["land", "--json", "--no-clean"])
        .wait_with_output()
        .expect("wait for land");
    let stdout = String::from_utf8(output.stdout).expect("stdout should be UTF-8");
    let stderr = String::from_utf8(output.stderr).expect("stderr should be UTF-8");

    assert!(!output.status.success(), "land must fail closed: {stdout}");
    assert!(
        format!("{stdout}{stderr}").contains("project merge settings"),
        "error should explain that GitLab project merge settings could not be read: stdout={stdout} stderr={stderr}"
    );
    assert!(!fixture.queued.exists(), "MR must not be queued");
    assert!(!fixture.merged.exists(), "MR must not be merged");
    assert!(
        land_operation_records(&fixture.repo_path).is_empty(),
        "provider preflight failure must not leave a pending operation"
    );
}

#[cfg(unix)]
#[test]
fn test_land_gitlab_no_squash_refuses_when_project_settings_cannot_be_read() {
    let fixture = WaitingLandFixture::new();
    fixture.use_gitlab_provider();
    fixture.fail_gitlab_merge_settings_lookup();

    let output = fixture
        .start_land_with_args(&["land", "--json", "--no-clean", "--no-squash"])
        .wait_with_output()
        .expect("wait for land");
    let stdout = String::from_utf8(output.stdout).expect("stdout should be UTF-8");
    let stderr = String::from_utf8(output.stderr).expect("stderr should be UTF-8");

    assert!(!output.status.success(), "land must fail closed: {stdout}");
    assert!(
        format!("{stdout}{stderr}").contains("project merge settings"),
        "error should explain that GitLab project merge settings could not be read: stdout={stdout} stderr={stderr}"
    );
    assert!(
        !fixture.squash_disabled.exists(),
        "MR squash must not be changed"
    );
    assert!(!fixture.queued.exists(), "MR must not be queued");
    assert!(!fixture.merged.exists(), "MR must not be merged");
    assert!(
        land_operation_records(&fixture.repo_path).is_empty(),
        "provider preflight failure must not leave a pending operation"
    );
}

#[cfg(unix)]
#[test]
fn test_land_gitlab_no_squash_refuses_unparseable_project_settings() {
    let fixture = WaitingLandFixture::new();
    fixture.use_gitlab_provider();
    fixture.return_invalid_gitlab_merge_settings();

    let output = fixture
        .start_land_with_args(&["land", "--json", "--no-clean", "--no-squash"])
        .wait_with_output()
        .expect("wait for land");
    let stdout = String::from_utf8(output.stdout).expect("stdout should be UTF-8");
    let stderr = String::from_utf8(output.stderr).expect("stderr should be UTF-8");

    assert!(!output.status.success(), "land must fail closed: {stdout}");
    assert!(
        format!("{stdout}{stderr}").contains("parse GitLab project merge settings"),
        "error should explain that GitLab project merge settings could not be parsed: stdout={stdout} stderr={stderr}"
    );
    assert!(
        !fixture.squash_disabled.exists(),
        "MR squash must not be changed"
    );
    assert!(!fixture.queued.exists(), "MR must not be queued");
    assert!(!fixture.merged.exists(), "MR must not be merged");
}

#[cfg(unix)]
#[test]
fn test_land_gitlab_no_squash_refuses_missing_squash_option() {
    let fixture = WaitingLandFixture::new();
    fixture.use_gitlab_provider();
    fixture.omit_gitlab_squash_option();

    let output = fixture
        .start_land_with_args(&["land", "--json", "--no-clean", "--no-squash"])
        .wait_with_output()
        .expect("wait for land");
    let stdout = String::from_utf8(output.stdout).expect("stdout should be UTF-8");
    let stderr = String::from_utf8(output.stderr).expect("stderr should be UTF-8");

    assert!(!output.status.success(), "land must fail closed: {stdout}");
    assert!(
        format!("{stdout}{stderr}")
            .to_ascii_lowercase()
            .contains("could not establish"),
        "error should explain that the squash policy is unknown: stdout={stdout} stderr={stderr}"
    );
    assert!(
        !fixture.squash_disabled.exists(),
        "MR squash must not be changed"
    );
    assert!(!fixture.queued.exists(), "MR must not be queued");
    assert!(!fixture.merged.exists(), "MR must not be merged");
}

#[cfg(unix)]
#[test]
fn test_land_gitlab_no_squash_refuses_unrecognized_squash_option() {
    let fixture = WaitingLandFixture::new();
    fixture.use_gitlab_provider();
    fs::write(&fixture.squash_option, "unexpected").expect("set unknown squash option");

    let output = fixture
        .start_land_with_args(&["land", "--json", "--no-clean", "--no-squash"])
        .wait_with_output()
        .expect("wait for land");
    let stdout = String::from_utf8(output.stdout).expect("stdout should be UTF-8");
    let stderr = String::from_utf8(output.stderr).expect("stderr should be UTF-8");

    assert!(!output.status.success(), "land must fail closed: {stdout}");
    assert!(
        format!("{stdout}{stderr}")
            .to_ascii_lowercase()
            .contains("could not establish"),
        "error should explain that the squash policy is unknown: stdout={stdout} stderr={stderr}"
    );
    assert!(
        !fixture.squash_disabled.exists(),
        "MR squash must not be changed"
    );
    assert!(!fixture.queued.exists(), "MR must not be queued");
    assert!(!fixture.merged.exists(), "MR must not be merged");
}

#[cfg(unix)]
#[test]
fn test_land_jsonl_clean_does_not_prompt_for_a_configured_worktree() {
    let fixture = WaitingLandFixture::new();
    fixture.release_ci();
    let config_path = fixture.repo_path.join(".git/gg/config.json");
    let mut config: Value = serde_json::from_slice(&fs::read(&config_path).expect("read config"))
        .expect("parse config");
    config["stacks"]["land-wait"]["worktree_path"] = Value::String(
        fixture
            .repo_path
            .join("configured-worktree")
            .display()
            .to_string(),
    );
    fs::write(
        &config_path,
        serde_json::to_vec_pretty(&config).expect("serialize config"),
    )
    .expect("write config");

    // The merge puts the entry on the remote's main, as the forge would.
    let hook = fixture.merged.with_extension("hook");
    fs::write(
        &hook,
        format!(
            "set -eu\n/usr/bin/git push -q origin {}:refs/heads/main\n",
            first_stack_entry_oid(&fixture)
        ),
    )
    .unwrap();
    let output = fixture
        .land_command(&["land", "--jsonl", "--clean"])
        .env("GG_FAKE_MERGE_HOOK", &hook)
        .output()
        .expect("run land");
    let stdout = String::from_utf8(output.stdout).expect("stdout should be UTF-8");
    let stderr = String::from_utf8(output.stderr).expect("stderr should be UTF-8");
    assert!(
        output.status.success(),
        "land failed: stdout={stdout} stderr={stderr}"
    );
    assert!(stderr.trim().is_empty(), "unexpected stderr: {stderr}");
    assert!(
        stdout
            .lines()
            .all(|line| serde_json::from_str::<Value>(line).is_ok()),
        "every JSONL line must parse: {stdout}"
    );
    let summary: Value = serde_json::from_str(stdout.lines().last().expect("summary event"))
        .expect("parse summary event");
    assert_eq!(summary["cleaned"], false);
    assert!(
        summary["warnings"]
            .as_array()
            .expect("warnings must be an array")
            .iter()
            .any(|warning| warning
                .as_str()
                .is_some_and(|warning| warning.contains("worktree"))),
        "summary should explain why cleanup was skipped: {summary}"
    );
}

#[cfg(unix)]
#[test]
fn test_land_wait_releases_operation_lock_for_sync_in_another_worktree() {
    let fixture = WaitingLandFixture::new();
    let land = fixture.start_land();
    fixture.wait_until_polling();

    let sync = Command::new(env!("CARGO_BIN_EXE_gg"))
        .arg("sync")
        .current_dir(&fixture.other_worktree)
        .env("HOME", &fixture.test_home)
        .output()
        .expect("run sync in other worktree");
    let config_path = fixture.repo_path.join(".git/gg/config.json");
    let mut concurrent_config: Value =
        serde_json::from_slice(&fs::read(&config_path).expect("read config after concurrent sync"))
            .expect("parse config after concurrent sync");
    concurrent_config["stacks"]["other"] = serde_json::json!({"base":"main"});
    fs::write(
        &config_path,
        serde_json::to_vec_pretty(&concurrent_config).expect("serialize concurrent config"),
    )
    .expect("simulate unrelated stack config update");
    fixture.release_ci();
    let land_output = land.wait_with_output().expect("wait for land");
    assert!(
        sync.status.success(),
        "sync should run while land is waiting: {}",
        String::from_utf8_lossy(&sync.stderr)
    );
    assert!(
        land_output.status.success(),
        "land should finish: stdout={} stderr={}",
        String::from_utf8_lossy(&land_output.stdout),
        String::from_utf8_lossy(&land_output.stderr)
    );
    assert!(
        fixture.merged.exists(),
        "land should merge after CI becomes ready"
    );
    let final_config: Value =
        serde_json::from_slice(&fs::read(&config_path).expect("read config after land"))
            .expect("parse config after land");
    assert_eq!(final_config["stacks"]["other"]["base"], "main");

    let operations_dir = fixture.repo_path.join(".git/gg/operations");
    for entry in fs::read_dir(operations_dir).expect("read operation records") {
        let path = entry.expect("read operation record entry").path();
        if path.extension().and_then(|extension| extension.to_str()) != Some("json") {
            continue;
        }
        let record: Value = serde_json::from_slice(&fs::read(path).expect("read operation record"))
            .expect("parse operation record");
        assert_eq!(record["status"], "committed");
    }
}

#[cfg(unix)]
#[test]
fn test_land_wait_aborts_when_target_stack_changes() {
    let fixture = WaitingLandFixture::new();
    let land = fixture.start_land();
    fixture.wait_until_polling();

    fs::write(fixture.repo_path.join("new.txt"), "new\n").expect("write new entry");
    run_git(&fixture.repo_path, &["add", "new.txt"]);
    run_git(
        &fixture.repo_path,
        &["commit", "-m", "New entry\n\nGG-ID: c-2222222"],
    );

    fixture.release_ci();
    let output = land.wait_with_output().expect("wait for land");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !output.status.success(),
        "land should reject stale stack state"
    );
    assert!(
        stderr.contains("Stack changed while gg land was waiting"),
        "unexpected error: {stderr}"
    );
    assert!(
        !fixture.merged.exists(),
        "land must not merge after its target stack changes"
    );
}

#[cfg(unix)]
#[test]
fn test_land_wait_rechecks_readiness_after_reacquiring_lock() {
    let fixture = WaitingLandFixture::new();
    fixture.release_ci();
    fs::write(&fixture.regress, "regress once\n").expect("enable readiness regression");

    let land = fixture.start_land();
    let output = land.wait_with_output().expect("wait for land");
    assert!(
        output.status.success(),
        "land should resume waiting and finish: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let ci_calls: u32 = fs::read_to_string(&fixture.ci_calls)
        .expect("read CI call count")
        .trim()
        .parse()
        .expect("parse CI call count");
    assert!(
        ci_calls >= 4,
        "land should recheck readiness and observe the regression; calls={ci_calls}"
    );
}

#[test]
fn test_gg_land_help_has_until() {
    let (_temp_dir, repo_path) = create_test_repo();
    let (success, stdout, _stderr) = run_gg(&repo_path, &["land", "--help"]);

    assert!(success);
    assert!(stdout.contains("--until"));
}

#[test]
fn test_gg_land_json_help() {
    let (_temp_dir, repo_path) = create_test_repo();
    let (success, stdout, _stderr) = run_gg(&repo_path, &["land", "--help"]);

    assert!(success);
    assert!(stdout.contains("--json"));
}

#[test]
fn test_gg_land_jsonl_help() {
    let (_temp_dir, repo_path) = create_test_repo();
    let (success, stdout, _stderr) = run_gg(&repo_path, &["land", "--help"]);

    assert!(success);
    assert!(stdout.contains("--jsonl"), "help should mention --jsonl");
}

#[test]
fn test_gg_land_rejects_json_and_jsonl_together() {
    let (_temp_dir, repo_path) = create_test_repo();
    let (success, _stdout, stderr) = run_gg(&repo_path, &["land", "--json", "--jsonl"]);

    assert!(!success, "--json and --jsonl should conflict");
    assert!(stderr.contains("cannot be used with"));
}

#[test]
fn test_gg_land_json_error_without_provider() {
    let (_temp_dir, repo_path) = create_test_repo();

    let gg_dir = repo_path.join(".git/gg");
    fs::create_dir_all(&gg_dir).expect("Failed to create gg dir");
    fs::write(
        gg_dir.join("config.json"),
        r#"{"defaults":{"branch_username":"testuser"}}"#,
    )
    .expect("Failed to write config");

    let (success, _stdout, stderr) = run_gg(&repo_path, &["co", "json-land-error"]);
    assert!(success, "Failed to create stack: {}", stderr);

    let (success, stdout, stderr) = run_gg(&repo_path, &["land", "--json"]);
    assert!(!success, "land --json should fail without provider");
    assert!(
        stderr.trim().is_empty(),
        "stderr should be empty in JSON mode"
    );

    let parsed: Value = serde_json::from_str(&stdout).expect("stdout must be valid JSON");
    assert_eq!(parsed["version"], 1);
    assert!(parsed["error"].is_string(), "error field must be string");
}

#[test]
fn test_gg_land_jsonl_error_without_provider() {
    let (_temp_dir, repo_path) = create_test_repo();

    let gg_dir = repo_path.join(".git/gg");
    fs::create_dir_all(&gg_dir).expect("Failed to create gg dir");
    fs::write(
        gg_dir.join("config.json"),
        r#"{"defaults":{"branch_username":"testuser"}}"#,
    )
    .expect("Failed to write config");

    let (success, _stdout, stderr) = run_gg(&repo_path, &["co", "jsonl-land-error"]);
    assert!(success, "Failed to create stack: {stderr}");

    let (success, stdout, stderr) = run_gg(&repo_path, &["land", "--jsonl"]);
    assert!(!success, "land --jsonl should fail without provider");
    assert!(
        stderr.trim().is_empty(),
        "stderr should be empty in JSONL mode: {stderr}"
    );

    let lines: Vec<_> = stdout.lines().collect();
    assert_eq!(lines.len(), 1, "fatal error should emit one event");
    let event: Value = serde_json::from_str(lines[0]).expect("error line must be valid JSON");
    assert_eq!(event["version"], 1);
    assert_eq!(event["command"], "land");
    assert_eq!(event["status"], "error");
    assert_eq!(event["event"], "error");
    assert!(event["message"].is_string());
}

#[test]
fn test_land_help_shows_no_squash_option() {
    let (_temp_dir, repo_path) = create_test_repo();

    let (success, stdout, _stderr) = run_gg(&repo_path, &["land", "--help"]);

    assert!(success, "Help should succeed");
    assert!(
        stdout.contains("--no-squash"),
        "Should show --no-squash option: {}",
        stdout
    );
    assert!(
        stdout.contains("squash") && stdout.contains("default"),
        "Should mention squash is default: {}",
        stdout
    );
}

#[test]
fn test_land_help_shows_admin_option() {
    let (_temp_dir, repo_path) = create_test_repo();

    let (success, stdout, _stderr) = run_gg(&repo_path, &["land", "--help"]);

    assert!(success, "Help should succeed");
    assert!(
        stdout.contains("--admin"),
        "Should show --admin option: {}",
        stdout
    );
    assert!(
        stdout.contains("GitHub only") || stdout.contains("GitHub-only"),
        "Should indicate --admin is GitHub-only: {}",
        stdout
    );
}

#[test]
fn test_land_admin_flag_accepted() {
    // Test that the --admin flag is recognized and doesn't cause a clap error
    let (_temp_dir, repo_path) = create_test_repo();

    // Set up config with username
    let gg_dir = repo_path.join(".git/gg");
    fs::create_dir_all(&gg_dir).expect("Failed to create gg dir");
    fs::write(
        gg_dir.join("config.json"),
        r#"{"defaults":{"branch_username":"testuser"}}"#,
    )
    .expect("Failed to write config");

    // Create a stack
    let (success, _, stderr) = run_gg(&repo_path, &["co", "test-stack"]);
    assert!(success, "Failed to create stack: {}", stderr);

    // Verify --admin flag is accepted (it will fail for other reasons,
    // like no PRs to land, but should not fail on unknown argument)
    let (_, _stdout, stderr) = run_gg(&repo_path, &["land", "--admin"]);

    // Should not contain clap errors
    assert!(
        !stderr.contains("unexpected argument") && !stderr.contains("invalid value"),
        "The --admin flag should be recognized, stderr: {}",
        stderr
    );
}

#[test]
fn test_land_admin_config_default() {
    // Test that land_admin config defaults to false (not present in minimal config)
    let (_temp_dir, repo_path) = create_test_repo();

    let gg_dir = repo_path.join(".git/gg");
    fs::create_dir_all(&gg_dir).expect("Failed to create gg dir");
    fs::write(gg_dir.join("config.json"), r#"{"defaults":{}}"#).expect("Failed to write config");

    let config_path = gg_dir.join("config.json");
    let content = fs::read_to_string(config_path).expect("Failed to read config");

    assert!(
        !content.contains("land_admin"),
        "Default config should not contain land_admin when false"
    );
}

#[test]
fn test_land_admin_config_enabled() {
    // Test that land_admin can be set to true in config
    let (_temp_dir, repo_path) = create_test_repo();

    let gg_dir = repo_path.join(".git/gg");
    fs::create_dir_all(&gg_dir).expect("Failed to create gg dir");
    fs::write(
        gg_dir.join("config.json"),
        r#"{"defaults":{"land_admin":true}}"#,
    )
    .expect("Failed to write config");

    let config_path = gg_dir.join("config.json");
    let content = fs::read_to_string(config_path).expect("Failed to read config");

    assert!(
        content.contains("\"land_admin\":true"),
        "Config should contain land_admin when enabled"
    );
}

#[cfg(unix)]
#[test]
fn land_persists_removal_of_only_the_successfully_merged_entry_intent() {
    let fixture = WaitingLandFixture::new();
    fixture.add_second_entry();
    let config_path = fixture.repo_path.join(".git/gg/config.json");
    let mut config: Value = serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
    config["stacks"]["land-wait"]["review_creation_intents"] = serde_json::json!({
        "c-1111111": {
            "source_branch": "testuser/land-wait--c-1111111",
            "target_branch": "main",
            "origin_operation_id": "op_0000000000041_landed"
        },
        "c-2222222": {
            "source_branch": "testuser/land-wait--c-2222222",
            "target_branch": "testuser/land-wait--c-1111111",
            "origin_operation_id": "op_0000000000042_pending"
        }
    });
    fs::write(&config_path, serde_json::to_vec_pretty(&config).unwrap()).unwrap();

    let stdout_path = fixture.repo_path.join("land-intent-cleanup.stdout");
    let stderr_path = fixture.repo_path.join("land-intent-cleanup.stderr");
    let mut command = fixture.land_command(&["land", "--wait", "--no-clean"]);
    command
        .stdout(Stdio::from(fs::File::create(&stdout_path).unwrap()))
        .stderr(Stdio::from(fs::File::create(&stderr_path).unwrap()));
    let mut child = ProcessGroupGuard::spawn(&mut command).expect("start guarded land");

    let readiness_deadline = Instant::now() + Duration::from_secs(30);
    while !fixture.polled.exists() {
        if let Some(status) = child.try_wait().unwrap() {
            panic!(
                "land exited before readiness ({status}): stdout={} stderr={}",
                fs::read_to_string(&stdout_path).unwrap_or_default(),
                fs::read_to_string(&stderr_path).unwrap_or_default()
            );
        }
        assert!(
            Instant::now() < readiness_deadline,
            "land did not reach CI polling readiness"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
    fixture.release_ci();

    let execution_deadline = Instant::now() + Duration::from_secs(60);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        assert!(
            Instant::now() < execution_deadline,
            "land did not finish before the execution deadline"
        );
        std::thread::sleep(Duration::from_millis(25));
    };
    drop(child);
    let stdout = fs::read_to_string(&stdout_path).unwrap();
    let stderr = fs::read_to_string(&stderr_path).unwrap();
    assert!(
        status.success(),
        "land failed: stdout={stdout} stderr={stderr}"
    );

    let persisted: Value = serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
    assert!(
        crate::helpers::review_creation_intents(&persisted, "land-wait")["c-1111111"].is_null()
    );
    assert_eq!(
        crate::helpers::review_creation_intents(&persisted, "land-wait")["c-2222222"]
            ["origin_operation_id"],
        "op_0000000000042_pending"
    );
}

#[cfg(unix)]
#[test]
fn test_land_refuses_direct_merge_when_review_identity_changes_before_dispatch() {
    for (race, needle) in [("head", "head moved"), ("source", "source branch")] {
        let fixture = WaitingLandFixture::new();
        fixture.release_ci();
        // Full-state views of PR 41: initial refresh, identity capture, then
        // the mutation-adjacent re-read, which observes the race.
        let output = fixture
            .land_command(&["land", "--jsonl", "--admin", "--no-clean"])
            .env("GG_FAKE_RACE", race)
            .env("GG_FAKE_RACE_AFTER_FULL_VIEWS", "2")
            .output()
            .expect("run land");
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(text.contains(needle), "{race}: {text}");
        assert!(
            !fixture.merged.exists(),
            "{race}: no merge may be sent for a changed identity: {text}"
        );
        assert!(
            !fixture
                .merged
                .parent()
                .unwrap()
                .join("merge-requests")
                .exists(),
            "{race}: no merge request may reach the provider: {text}"
        );
    }
}

#[cfg(unix)]
#[test]
fn test_land_binds_direct_merge_to_the_validated_head() {
    let fixture = WaitingLandFixture::new();
    let (_, head) = run_git(
        &fixture.repo_path,
        &["rev-parse", "refs/heads/testuser/land-wait"],
    );
    let head = head.trim();
    fixture.release_ci();
    let output = fixture
        .land_command(&["land", "--jsonl", "--admin", "--no-clean"])
        .output()
        .expect("run land");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let requests =
        fs::read_to_string(fixture.merged.parent().unwrap().join("merge-requests")).unwrap();
    assert!(
        requests.contains(&format!("--match-head-commit {head}")),
        "{requests}"
    );
}

#[cfg(unix)]
#[test]
fn test_land_gitlab_refuses_merge_train_queue_when_head_changes_before_dispatch() {
    let fixture = WaitingLandFixture::new();
    fixture.use_gitlab_provider();
    fixture.enable_gitlab_merge_trains();
    fixture.release_ci();
    let output = fixture
        .land_command(&["land", "--jsonl", "--no-clean"])
        .env("GG_FAKE_RACE", "head")
        .env("GG_FAKE_RACE_AFTER_RAW_READS", "2")
        .output()
        .expect("run land");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(text.contains("head moved"), "{text}");
    let requests = fixture.merged.with_extension("landing-requests");
    let requests = fs::read_to_string(&requests).unwrap_or_default();
    assert!(
        !requests.contains("merge_trains"),
        "no queue request may be sent for a changed head: {requests}\n{text}"
    );
}

#[cfg(unix)]
#[test]
fn test_land_gitlab_binds_merge_train_queue_to_the_validated_head() {
    let fixture = WaitingLandFixture::new();
    let (_, head) = run_git(
        &fixture.repo_path,
        &["rev-parse", "refs/heads/testuser/land-wait"],
    );
    let head = head.trim();
    fixture.use_gitlab_provider();
    fixture.enable_gitlab_merge_trains();
    fixture.release_ci();
    let output = fixture
        .land_command(&["land", "--jsonl", "--no-clean"])
        .output()
        .expect("run land");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let requests =
        fs::read_to_string(fixture.merged.with_extension("landing-requests")).unwrap_or_default();
    assert!(
        requests.contains("merge_trains/merge_requests/41")
            && requests.contains(&format!("sha={head}")),
        "queue request must carry the validated head: {requests}\n{text}"
    );
}

#[cfg(unix)]
fn seed_final_replacement_state(fixture: &WaitingLandFixture) {
    fixture.add_second_entry();
    let path = fixture.repo_path.join(".git/gg/config.json");
    let mut config: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    config["stacks"]["land-wait"]["review_creation_intents"] = serde_json::json!({
        "c-1111111": {
            "source_branch": "testuser/land-wait--c-1111111",
            "target_branch": "main",
            "origin_operation_id": "op-first"
        },
        "c-2222222": {
            "source_branch": "testuser/land-wait--c-2222222",
            "target_branch": "testuser/land-wait--c-1111111",
            "origin_operation_id": "op-unrelated"
        }
    });
    fs::write(path, serde_json::to_vec_pretty(&config).unwrap()).unwrap();
    fixture.release_ci();
}

#[cfg(unix)]
fn final_replacement_config(fixture: &WaitingLandFixture) -> Value {
    serde_json::from_slice(&fs::read(fixture.repo_path.join(".git/gg/config.json")).unwrap())
        .unwrap()
}

#[cfg(unix)]
fn direct_merge_operation(fixture: &WaitingLandFixture) -> Value {
    land_operation_records(&fixture.repo_path)
        .into_iter()
        .find(|record| {
            record["args"]
                .as_array()
                .is_some_and(|args| args.iter().any(|arg| arg == "land:direct_merge"))
        })
        .expect("direct merge operation")
}

/// A Land that stopped on a fatal error claims no success: its only `landed`
/// item is the entry it was landing, with action `error` and the command's
/// error (spec W5). The error text says whether the request reached the forge.
#[cfg(unix)]
fn assert_landed_only_failed_entry(land: &Value, pr_number: u64) {
    let landed = land["landed"].as_array().expect("landed");
    assert_eq!(landed.len(), 1, "{land}");
    assert_eq!(landed[0]["pr_number"], pr_number, "{land}");
    assert_eq!(landed[0]["action"], "error", "{land}");
    assert!(land["error"].is_string(), "{land}");
    assert_eq!(landed[0]["error"], land["error"], "{land}");
}

/// A failed `--json` Land reports its `land` object with the error and no
/// success (spec W5).
#[cfg(unix)]
fn assert_land_failed_without_success(stdout: &str) {
    let payload: Value = serde_json::from_str(stdout).expect("one JSON object");
    assert!(
        payload["land"]["error"]
            .as_str()
            .is_some_and(|error| error.contains("Durability checkpoint error")),
        "{payload}"
    );
    assert_landed_only_failed_entry(&payload["land"], 41);
}

#[cfg(unix)]
#[test]
fn test_land_final_replacement_pre_rename_failure_retains_complete_direct_tuple() {
    let fixture = WaitingLandFixture::new();
    seed_final_replacement_state(&fixture);
    let seam = fixture.repo_path.join("final-replacement-seam");
    fs::write(&seam, "pre-rename\n").unwrap();

    let first = fixture
        .land_command(&["land", "--json", "--admin", "--no-clean"])
        .env("GG_TEST_LAND_FINAL_REPLACEMENT", &seam)
        .output()
        .expect("run obstructed Land");
    let first_stdout = String::from_utf8_lossy(&first.stdout);
    assert!(!first.status.success(), "{first_stdout}");
    assert_land_failed_without_success(&first_stdout);

    let config = final_replacement_config(&fixture);
    let stack = &config["stacks"]["land-wait"];
    let operation = direct_merge_operation(&fixture);
    let operation_id = operation["id"].as_str().unwrap();
    assert_eq!(stack["mrs"]["c-1111111"], 41, "{stack}");
    assert_eq!(
        crate::helpers::review_creation_intents(&config, "land-wait")["c-1111111"]
            ["origin_operation_id"],
        "op-first"
    );
    assert_eq!(
        crate::helpers::direct_merge_attempt(&config, "land-wait")["operation_id"],
        operation_id
    );
    // The completed retarget left nothing behind: no progress record, no
    // journal entry.
    assert!(stack["land_maintenance"]["c-1111111"].is_null(), "{stack}");
    assert_eq!(journal_entries(&fixture), []);
    assert_eq!(operation["status"], "committed", "{operation}");
    assert_eq!(operation["touched_remote"], true, "{operation}");
    assert_eq!(operation["remote_effects"].as_array().unwrap().len(), 1);
    assert_eq!(operation["refs_after"], operation["refs_before"]);
    assert_eq!(direct_merge_requests(&fixture, false), 1);

    let restart = fixture
        .land_command(&["land", "--json", "--admin", "--no-clean"])
        .env("GG_TEST_LAND_FINAL_REPLACEMENT", &seam)
        .output()
        .expect("restart Land");
    assert!(
        restart.status.success(),
        "{}",
        String::from_utf8_lossy(&restart.stderr)
    );
    assert_eq!(direct_merge_requests(&fixture, false), 1);
    let stack = &final_replacement_config(&fixture)["stacks"]["land-wait"];
    assert!(stack["mrs"]["c-1111111"].is_null(), "{stack}");
    assert!(
        crate::helpers::review_creation_intents(&final_replacement_config(&fixture), "land-wait")
            ["c-1111111"]
            .is_null(),
        "{stack}"
    );
    assert!(
        crate::helpers::direct_merge_attempt(&final_replacement_config(&fixture), "land-wait")
            .is_null(),
        "{stack}"
    );
    assert!(stack["land_maintenance"]["c-1111111"].is_null(), "{stack}");
    assert_eq!(stack["mrs"]["c-2222222"], 42);
    assert_eq!(
        crate::helpers::review_creation_intents(&final_replacement_config(&fixture), "land-wait")
            ["c-2222222"]["origin_operation_id"],
        "op-unrelated"
    );
}

#[cfg(unix)]
#[test]
fn test_land_all_completed_maintenance_retry_preserves_dirty_checkout_without_dispatch() {
    const BRANCH: &str = "testuser/land-wait--c-2222222";

    for variant in ["completed push cursor", "remote already has rebased oid"] {
        let fixture = WaitingLandFixture::new();
        seed_final_replacement_state(&fixture);
        let obstruction = fixture.repo_path.join("final-replacement-seam");
        fs::write(&obstruction, "pre-rename\n").unwrap();
        let producer = fixture
            .land_command(&["land", "--all", "--jsonl", "--admin", "--no-clean"])
            .env("GG_TEST_LAND_FINAL_REPLACEMENT", &obstruction)
            .output()
            .expect("produce completed maintenance checkpoint");
        assert!(
            !producer.status.success(),
            "variant={variant}: producer unexpectedly completed: {}{}",
            String::from_utf8_lossy(&producer.stdout),
            String::from_utf8_lossy(&producer.stderr)
        );

        let config_path = fixture.repo_path.join(".git/gg/config.json");
        let mut config: Value = serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
        let progress = &config["stacks"]["land-wait"]["land_maintenance"]["c-1111111"];
        assert_eq!(
            progress["local_rebases"][BRANCH]["state"], "completed",
            "variant={variant}: {progress}"
        );
        // The push settled: no journal entry and no legacy cursor.
        assert!(
            progress.get("pushes").is_none(),
            "variant={variant}: {progress}"
        );
        assert_eq!(journal_entries(&fixture), [], "variant={variant}");
        let rebased_oid = progress["local_rebases"][BRANCH]["rebased_oid"]
            .as_str()
            .unwrap()
            .to_string();
        let remote = run_git(&fixture.repo_path, &["ls-remote", "origin", BRANCH]).1;
        assert_eq!(
            remote.split_whitespace().next(),
            Some(rebased_oid.as_str()),
            "variant={variant}: setup remote is not at the completed rebase"
        );
        if variant == "completed push cursor" {
            // As v0.10.13 left it: loading drops the completed cursor, and
            // the remote already at the rebased commit is the idempotence.
            config["stacks"]["land-wait"]["land_maintenance"]["c-1111111"]["pushes"] = serde_json::json!({
                BRANCH: {"state": "completed", "operation_id": "op_legacy", "pushed_oid": rebased_oid}
            });
            fs::write(&config_path, serde_json::to_vec_pretty(&config).unwrap()).unwrap();
        }

        let fake_bin = fixture.repo_path.join("fake-bin-land-wait");
        fs::write(
            fake_bin.join("git"),
            r#"#!/bin/sh
if [ "$1" = "rebase" ]; then printf '%s\n' "$*" >> "$(dirname "$0")/retry-rebases"; fi
if [ "$1" = "push" ]; then printf '%s\n' "$*" >> "$(dirname "$0")/retry-pushes"; fi
exec /usr/bin/git "$@"
"#,
        )
        .unwrap();
        let git_shim = fake_bin.join("git");
        let mut permissions = fs::metadata(&git_shim).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&git_shim, permissions).unwrap();

        fixture.mark_unapproved();
        let tracked = fixture.repo_path.join("land.txt");
        fs::write(&tracked, b"dirty user data\n").unwrap();
        let bytes_before = fs::read(&tracked).unwrap();
        let status_before = run_git(
            &fixture.repo_path,
            &["status", "--porcelain=v1", "-z", "--untracked-files=all"],
        )
        .1;
        let head_before = run_git(&fixture.repo_path, &["symbolic-ref", "-q", "HEAD"]).1;
        let local_rebases_before = land_maintenance_records(&fixture, "local_rebase").len();
        let pushes_before = land_maintenance_records(&fixture, "push").len();

        let retry = fixture
            .land_command(&["land", "--all", "--jsonl", "--no-clean"])
            .output()
            .expect("retry Land through the command policy path");
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&retry.stdout),
            String::from_utf8_lossy(&retry.stderr)
        );
        assert!(retry.status.success(), "variant={variant}: {text}");
        assert!(
            text.contains("\"pr_number\":42") && text.contains("\"action\":\"error\""),
            "variant={variant}: --all did not select the active reviewed entry: {text}"
        );
        assert_eq!(
            fs::read(&tracked).unwrap(),
            bytes_before,
            "variant={variant}: tracked bytes changed"
        );
        assert_eq!(
            run_git(
                &fixture.repo_path,
                &["status", "--porcelain=v1", "-z", "--untracked-files=all"],
            )
            .1,
            status_before,
            "variant={variant}: porcelain status changed"
        );
        assert_eq!(
            run_git(&fixture.repo_path, &["symbolic-ref", "-q", "HEAD"]).1,
            head_before,
            "variant={variant}: symbolic HEAD changed"
        );
        assert!(
            !fake_bin.join("retry-rebases").exists(),
            "variant={variant}: retry dispatched a rebase"
        );
        assert!(
            !fake_bin.join("retry-pushes").exists(),
            "variant={variant}: retry dispatched a push"
        );
        assert_eq!(
            land_maintenance_records(&fixture, "local_rebase").len(),
            local_rebases_before,
            "variant={variant}: retry created another local-rebase segment"
        );
        assert_eq!(
            land_maintenance_records(&fixture, "push").len(),
            pushes_before,
            "variant={variant}: retry created another push segment"
        );
    }
}

#[cfg(unix)]
#[test]
fn test_land_completed_maintenance_survives_recovery_until_direct_completion() {
    let fixture = WaitingLandFixture::new();
    seed_final_replacement_state(&fixture);
    let obstruction = fixture.repo_path.join("final-replacement-seam");
    fs::write(&obstruction, "pre-rename\n").unwrap();
    let first = fixture
        .land_command(&["land", "--all", "--json", "--admin", "--no-clean"])
        .env("GG_TEST_LAND_FINAL_REPLACEMENT", &obstruction)
        .output()
        .expect("run producer-shaped Land");
    assert!(
        !first.status.success(),
        "{}",
        String::from_utf8_lossy(&first.stdout)
    );

    let config_path = fixture.repo_path.join(".git/gg/config.json");
    let checkpoint = fs::read(&config_path).unwrap();
    let saved: Value = serde_json::from_slice(&checkpoint).unwrap();
    let progress = &saved["stacks"]["land-wait"]["land_maintenance"]["c-1111111"];
    assert_eq!(
        progress["local_rebases"]["testuser/land-wait--c-2222222"]["state"], "completed",
        "{progress}"
    );
    // The retarget and the push settled: no journal entry, no legacy cursor.
    assert!(progress.get("retargets").is_none(), "{progress}");
    assert!(progress.get("pushes").is_none(), "{progress}");
    assert_eq!(journal_entries(&fixture), []);
    let snapshot_operations = || {
        let mut files = fs::read_dir(fixture.repo_path.join(".git/gg/operations"))
            .unwrap()
            .map(|entry| {
                let path = entry.unwrap().path();
                (
                    path.file_name().unwrap().to_owned(),
                    fs::read(path).unwrap(),
                )
            })
            .collect::<Vec<_>>();
        files.sort_by(|left, right| left.0.cmp(&right.0));
        files
    };
    let operations = snapshot_operations();
    let merge_requests = direct_merge_requests(&fixture, false);
    let retargets = fs::read(fixture.retarget_fail.with_extension("edits")).unwrap();
    let (_, remote) = run_git(
        &fixture.repo_path,
        &["ls-remote", "origin", "testuser/land-wait--c-2222222"],
    );
    let provider_reads = fs::read(&fixture.pr_view_calls).unwrap();

    let pause = fixture.repo_path.join("recovery-pause");
    let mut command = fixture.land_command(&["land", "--json", "--admin", "--no-clean"]);
    command.env("GG_TEST_LAND_RECOVERY_PAUSE", &pause);
    let child = ProcessGroupGuard::spawn(&mut command).expect("restart Land");
    let ready = pause.with_extension("ready");
    let deadline = Instant::now() + Duration::from_secs(30);
    while !ready.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    let paused_config: Value = serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
    let paused_operations = snapshot_operations();
    let paused_merge_requests = direct_merge_requests(&fixture, false);
    let paused_retargets = fs::read(fixture.retarget_fail.with_extension("edits"));
    let paused_provider_reads = fs::read(&fixture.pr_view_calls);
    fs::write(pause.with_extension("release"), "release\n").unwrap();
    let restart = child
        .wait_with_output_timeout(Duration::from_secs(30))
        .expect("reap restarted Land");

    assert!(ready.exists(), "restart never reached the recovery barrier");
    // The merge is proven by its recorded effect, so startup resolution
    // retires only the attempt marker; the mapping and the completed
    // maintenance stay until the entry is completed.
    let paused_stack = &paused_config["stacks"]["land-wait"];
    assert!(
        crate::helpers::direct_merge_attempt(&paused_config, "land-wait").is_null(),
        "{paused_stack}"
    );
    assert_eq!(paused_stack["mrs"]["c-1111111"], 41, "{paused_stack}");
    assert_eq!(
        paused_stack["land_maintenance"]["c-1111111"],
        saved["stacks"]["land-wait"]["land_maintenance"]["c-1111111"],
        "recovery dropped retained maintenance"
    );
    assert_eq!(
        paused_operations, operations,
        "recovery rewrote terminal operations"
    );
    assert_eq!(
        paused_merge_requests, merge_requests,
        "recovery repeated the merge"
    );
    assert_eq!(
        paused_retargets.unwrap(),
        retargets,
        "recovery repeated retargeting"
    );
    assert_eq!(
        paused_provider_reads.unwrap(),
        provider_reads,
        "terminal recovery contacted provider"
    );
    assert!(
        restart.status.success(),
        "{}{}",
        String::from_utf8_lossy(&restart.stdout),
        String::from_utf8_lossy(&restart.stderr)
    );
    assert_eq!(
        snapshot_operations(),
        operations,
        "completion rewrote terminal operations"
    );
    assert_eq!(direct_merge_requests(&fixture, false), merge_requests);
    assert_eq!(
        fs::read(fixture.retarget_fail.with_extension("edits")).unwrap(),
        retargets
    );
    assert_eq!(
        run_git(
            &fixture.repo_path,
            &["ls-remote", "origin", "testuser/land-wait--c-2222222"],
        )
        .1,
        remote
    );
    let final_stack = &final_replacement_config(&fixture)["stacks"]["land-wait"];
    assert!(final_stack["mrs"]["c-1111111"].is_null(), "{final_stack}");
    assert!(crate::helpers::review_creation_intents(
        &final_replacement_config(&fixture),
        "land-wait"
    )["c-1111111"]
        .is_null());
    assert!(
        crate::helpers::direct_merge_attempt(&final_replacement_config(&fixture), "land-wait")
            .is_null()
    );
    assert!(final_stack["land_maintenance"]["c-1111111"].is_null());
    assert_eq!(final_stack["mrs"]["c-2222222"], 42);
}

#[cfg(unix)]
#[test]
fn test_land_recorded_direct_merge_resumes_without_resubmission() {
    let fixture = WaitingLandFixture::new();
    fixture.release_ci();
    let obstruction = fixture.repo_path.join("final-replacement-seam");
    fs::write(&obstruction, "pre-rename\n").unwrap();
    let first = fixture
        .land_command(&["land", "--json", "--admin", "--no-clean"])
        .env("GG_TEST_LAND_FINAL_REPLACEMENT", &obstruction)
        .output()
        .unwrap();
    assert!(!first.status.success());
    let operations = raw_operation_records(&fixture.repo_path);

    // The merge's recorded effect proves it, so the restart retires the
    // marker and completes the entry. Land still runs its provider preflight
    // (the local-only completion shortcut of v0.10.11 is gone).
    let restart = fixture
        .land_command(&["land", "--json", "--admin", "--no-clean"])
        .output()
        .unwrap();

    assert!(restart.status.success(), "{}", land_output_text(&restart));
    assert_eq!(raw_operation_records(&fixture.repo_path), operations);
    assert_eq!(direct_merge_requests(&fixture, false), 1);
    let stack = &final_replacement_config(&fixture)["stacks"]["land-wait"];
    assert!(stack["mrs"]["c-1111111"].is_null(), "{stack}");
    assert!(
        crate::helpers::direct_merge_attempt(&final_replacement_config(&fixture), "land-wait")
            .is_null(),
        "{stack}"
    );
}

#[cfg(unix)]
#[test]
fn test_land_reconciled_direct_completion_does_not_gain_same_run_provider_bypass() {
    let fixture = WaitingLandFixture::new();
    fixture.release_ci();
    let obstruction = fixture.repo_path.join("final-replacement-seam");
    fs::write(&obstruction, "pre-rename\n").unwrap();
    let producer = fixture
        .land_command(&["land", "--json", "--admin", "--no-clean"])
        .env("GG_TEST_LAND_FINAL_REPLACEMENT", &obstruction)
        .output()
        .unwrap();
    assert!(!producer.status.success());

    let config_path = fixture.repo_path.join(".git/gg/config.json");
    let config_before = fs::read(&config_path).unwrap();
    let config: Value = serde_json::from_slice(&config_before).unwrap();
    let stack = &config["stacks"]["land-wait"];
    let attempt = &crate::helpers::direct_merge_attempt(&config, "land-wait");
    let operation_id = attempt["operation_id"].as_str().unwrap();
    assert_eq!(stack["mrs"].as_object().unwrap().len(), 1);
    assert!(stack["land_maintenance"].is_null());
    let operation_path = fixture
        .repo_path
        .join(format!(".git/gg/operations/{operation_id}.json"));
    let mut pending: Value = serde_json::from_slice(&fs::read(&operation_path).unwrap()).unwrap();
    assert!(pending["refs_before"]
        .as_array()
        .is_some_and(|refs| !refs.is_empty()));
    assert_eq!(pending["touched_remote"], true);
    assert_eq!(pending["remote_effects"].as_array().unwrap().len(), 1);
    assert_eq!(pending["remote_effects"][0]["kind"], "pr_merged");
    // The merge identity is on the merge checkpoint, not the invocation's args.
    let merge_segment = crate::helpers::operation_segments(&pending)
        .into_iter()
        .find(|segment| {
            segment["args"]
                .as_array()
                .is_some_and(|args| args.iter().any(|arg| arg == "land:direct_merge"))
        })
        .expect("direct merge checkpoint");
    let markers = merge_segment["args"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|arg| arg.as_str().unwrap().starts_with("land:"))
        .cloned()
        .collect::<Vec<_>>();
    let field = |key| attempt[key].as_str().unwrap();
    assert_eq!(
        Value::Array(markers),
        serde_json::json!([
            "land:direct_merge",
            format!("land:provider={}", field("provider")),
            format!("land:pr={}", attempt["number"]),
            format!("land:source_branch={}", field("source_branch")),
            format!("land:head={}", field("head_sha")),
            format!("land:target_branch={}", field("target_branch")),
        ])
    );
    pending["status"] = "pending".into();
    pending["refs_after"] = serde_json::json!([]);
    fs::write(
        &operation_path,
        serde_json::to_vec_pretty(&pending).unwrap(),
    )
    .unwrap();
    let merges_before = direct_merge_requests(&fixture, false);
    let provider_calls = fixture.repo_path.join("c3-provider-exec-calls");

    let output = fixture
        .land_command(&["land", "--json", "--admin", "--no-clean"])
        .env("GG_FAKE_PROVIDER_EXEC_CALLS", &provider_calls)
        .env("GG_FAKE_PROVIDER_EXEC_FAIL", "1")
        .output()
        .unwrap();
    let calls = fs::read_to_string(&provider_calls).unwrap_or_default();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    // The provider preflight runs before any marker is resolved, so a missing
    // CLI leaves the operation and the config exactly as they were.
    let terminal: Value = serde_json::from_slice(&fs::read(&operation_path).unwrap()).unwrap();
    assert_eq!(terminal, pending, "the operation changed before preflight");
    assert_eq!(direct_merge_requests(&fixture, false), merges_before);
    assert!(
        !output.status.success() && calls == "1\n",
        "reconciled direct completion bypassed provider preflight: calls={calls:?} output={text}"
    );
    assert!(text.contains("gh CLI not installed"), "{text}");
    assert_eq!(fs::read(&config_path).unwrap(), config_before);
}

#[cfg(unix)]
#[test]
fn test_land_final_replacement_directory_sync_failure_adopts_removed_tuple() {
    let fixture = WaitingLandFixture::new();
    seed_final_replacement_state(&fixture);
    let seam = fixture.repo_path.join("final-replacement-seam");
    fs::write(&seam, "directory-sync\n").unwrap();

    let output = fixture
        .land_command(&["land", "--json", "--admin", "--no-clean"])
        .env("GG_TEST_LAND_FINAL_REPLACEMENT", &seam)
        .output()
        .expect("run Land with uncertain directory sync");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(!output.status.success(), "{stdout}");
    assert_land_failed_without_success(&stdout);
    let stack = &final_replacement_config(&fixture)["stacks"]["land-wait"];
    assert!(stack["mrs"]["c-1111111"].is_null(), "{stack}");
    assert!(
        crate::helpers::review_creation_intents(&final_replacement_config(&fixture), "land-wait")
            ["c-1111111"]
            .is_null(),
        "{stack}"
    );
    assert!(
        crate::helpers::direct_merge_attempt(&final_replacement_config(&fixture), "land-wait")
            .is_null(),
        "{stack}"
    );
    assert!(stack["land_maintenance"]["c-1111111"].is_null(), "{stack}");
    assert_eq!(stack["mrs"]["c-2222222"], 42);
    assert_eq!(
        crate::helpers::review_creation_intents(&final_replacement_config(&fixture), "land-wait")
            ["c-2222222"]["origin_operation_id"],
        "op-unrelated"
    );
    assert_eq!(direct_merge_operation(&fixture)["status"], "committed");
}

#[cfg(unix)]
fn direct_merge_marker(fixture: &WaitingLandFixture) -> Value {
    let config: Value = serde_json::from_slice(
        &fs::read(fixture.repo_path.join(".git/gg/config.json")).expect("read config"),
    )
    .expect("parse config");
    crate::helpers::direct_merge_attempt(&config, "land-wait")
}

#[cfg(unix)]
fn direct_merge_requests(fixture: &WaitingLandFixture, gitlab: bool) -> usize {
    let log = if gitlab {
        fixture.merged.with_extension("glab-merges")
    } else {
        fixture.merged.parent().unwrap().join("merge-requests")
    };
    fs::read_to_string(log)
        .map(|text| text.lines().count())
        .unwrap_or(0)
}

#[cfg(unix)]
fn direct_merge_requests_for(fixture: &WaitingLandFixture, gitlab: bool, number: u64) -> usize {
    let log = if gitlab {
        fixture.merged.with_extension("glab-merges")
    } else {
        fixture.merged.parent().unwrap().join("merge-requests")
    };
    let number = number.to_string();
    fs::read_to_string(log)
        .map(|text| {
            text.lines()
                .filter(|line| line.split_whitespace().any(|part| part == number))
                .count()
        })
        .unwrap_or(0)
}

#[cfg(unix)]
fn direct_land_args(gitlab: bool) -> &'static [&'static str] {
    if gitlab {
        &["land", "--json", "--no-clean"]
    } else {
        &["land", "--json", "--admin", "--no-clean"]
    }
}

#[cfg(unix)]
fn first_stack_entry_oid(fixture: &WaitingLandFixture) -> String {
    let output = Command::new("git")
        .args(["rev-list", "--reverse", "main..HEAD"])
        .current_dir(&fixture.repo_path)
        .output()
        .expect("read stack entries");
    assert!(output.status.success(), "{:?}", output);
    String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .next()
        .expect("first stack entry")
        .to_string()
}

#[cfg(unix)]
fn direct_land_command(fixture: &WaitingLandFixture, gitlab: bool, recorded_head: &str) -> Command {
    let mut command = fixture.land_command(direct_land_args(gitlab));
    command.env("GG_FAKE_DIRECT_HEAD_SHA", recorded_head);
    command
}

/// Run a GitLab direct `gg land` while the MR's pipeline reports `status`.
#[cfg(unix)]
fn gitlab_direct_land(
    fixture: &WaitingLandFixture,
    status: &str,
) -> (std::process::Output, String) {
    fixture.use_gitlab_provider();
    fixture.set_glab_pipeline_status(status);
    let recorded_head = first_stack_entry_oid(fixture);
    let output = direct_land_command(fixture, true, &recorded_head)
        .output()
        .expect("run land");
    let text = land_output_text(&output);
    (output, text)
}

#[cfg(unix)]
fn gitlab_direct_merge_log(fixture: &WaitingLandFixture) -> String {
    fs::read_to_string(fixture.merged.with_extension("glab-merges")).unwrap_or_default()
}

/// `gg land` without `--wait` merges the MR now even while its pipeline is
/// still pending or running. It used to call `glab mr merge`, which turns on
/// auto-merge whenever the MR has a pipeline and exits 0 with the MR only
/// queued; gg then reported it merged and went on with the stack.
#[cfg(unix)]
#[test]
fn test_land_gitlab_direct_merge_merges_while_pipeline_runs() {
    for status in ["running", "pending"] {
        let fixture = WaitingLandFixture::new();
        let (output, text) = gitlab_direct_land(&fixture, status);
        assert!(output.status.success(), "{status}: {text}");
        let json: Value = serde_json::from_slice(&output.stdout).expect("land json");
        assert_eq!(
            json["land"]["landed"][0]["action"], "merged",
            "{status}: {text}"
        );
        assert!(
            fixture.merged.exists(),
            "{status}: gg reported MR !41 merged but GitLab only queued it: {text}"
        );
        assert!(
            !fixture.queued.exists(),
            "{status}: the direct merge turned on auto-merge: {text}"
        );
        let log = gitlab_direct_merge_log(&fixture);
        assert_eq!(log.lines().count(), 1, "{status}: {log}");
        assert!(!log.contains("merge_when_pipeline_succeeds"), "{log}");
        assert!(!log.contains("auto_merge"), "{log}");
        assert!(direct_merge_marker(&fixture).is_null(), "{status}: {text}");
    }
}

/// When the project requires a passing pipeline, GitLab refuses a merge
/// while the pipeline runs. Land reports the refusal, merges nothing, leaves
/// nothing queued, and keeps no journal entry.
#[cfg(unix)]
#[test]
fn test_land_gitlab_direct_merge_reports_refusal_while_required_pipeline_runs() {
    let fixture = WaitingLandFixture::new();
    fixture.require_passing_pipeline();
    let (output, text) = gitlab_direct_land(&fixture, "running");
    let json: Value = serde_json::from_slice(&output.stdout).expect("land json");
    let error = json["land"]["error"].as_str().expect("land error");
    assert!(error.contains("rejected by the provider"), "{text}");
    assert!(error.contains("405 Method Not Allowed"), "{text}");
    assert!(
        json["land"]["landed"]
            .as_array()
            .unwrap()
            .iter()
            .all(|entry| entry["action"] != "merged"),
        "{text}"
    );
    assert!(!fixture.merged.exists(), "{text}");
    assert!(!fixture.queued.exists(), "{text}");
    assert_eq!(
        gitlab_direct_merge_log(&fixture).lines().count(),
        1,
        "{text}"
    );
    assert!(direct_merge_marker(&fixture).is_null(), "{text}");
}

/// `glab mr merge` refused an MR whose pipeline failed or was canceled; the
/// merge API does not, so gg keeps that refusal and sends nothing.
#[cfg(unix)]
#[test]
fn test_land_gitlab_direct_merge_refuses_failed_pipeline_without_sending() {
    for status in ["failed", "canceled"] {
        let fixture = WaitingLandFixture::new();
        let (output, text) = gitlab_direct_land(&fixture, status);
        let json: Value = serde_json::from_slice(&output.stdout).expect("land json");
        let error = json["land"]["error"].as_str().expect("land error");
        assert!(
            error.contains(&format!("head pipeline {status}")),
            "{status}: {text}"
        );
        assert!(error.contains("not applied"), "{status}: {text}");
        assert!(!fixture.merged.exists(), "{status}: {text}");
        assert!(!fixture.queued.exists(), "{status}: {text}");
        assert_eq!(gitlab_direct_merge_log(&fixture), "", "{status}: {text}");
        assert!(direct_merge_marker(&fixture).is_null(), "{status}: {text}");
    }
}

/// GitLab can answer 406 for a moment after a push while it recomputes
/// mergeability. `glab mr merge` retried that; the direct merge still does.
#[cfg(unix)]
#[test]
fn test_land_gitlab_direct_merge_retries_not_acceptable() {
    let fixture = WaitingLandFixture::new();
    fs::write(&fixture.landing_request_fail, "not-acceptable-once\n").unwrap();
    let (output, text) = gitlab_direct_land(&fixture, "success");
    assert!(output.status.success(), "{text}");
    assert!(fixture.merged.exists(), "{text}");
    assert_eq!(
        gitlab_direct_merge_log(&fixture).lines().count(),
        2,
        "{text}"
    );
}

/// GitLab accepted the merge request but answered with the MR still open.
/// Land does not record it as merged: it re-reads the MR, finds it open and
/// not queued, and reports that nothing merged.
#[cfg(unix)]
#[test]
fn test_land_gitlab_direct_merge_accepted_but_open_is_not_merged() {
    let fixture = WaitingLandFixture::new();
    fs::write(&fixture.landing_request_fail, "accepted-not-merged\n").unwrap();
    let (output, text) = gitlab_direct_land(&fixture, "success");
    let json: Value = serde_json::from_slice(&output.stdout).expect("land json");
    let error = json["land"]["error"].as_str().expect("land error");
    assert!(error.contains("did not merge it"), "{text}");
    assert!(error.contains("not applied"), "{text}");
    assert!(
        json["land"]["landed"]
            .as_array()
            .unwrap()
            .iter()
            .all(|entry| entry["action"] != "merged"),
        "{text}"
    );
    assert!(direct_merge_marker(&fixture).is_null(), "{text}");
    let config: Value =
        serde_json::from_slice(&fs::read(fixture.repo_path.join(".git/gg/config.json")).unwrap())
            .unwrap();
    assert_eq!(config["stacks"]["land-wait"]["mrs"]["c-1111111"], 41);
}

/// The merge reached GitHub but its response was lost, and the re-read
/// fails too: the outcome stays unknown. Land reports it on the entry with
/// `gg reconcile` guidance, keeps the journal entry attempted and commits the
/// segment as remote-touching; the rerun settles it from the provider and
/// does not merge again.
#[cfg(unix)]
#[test]
fn test_land_direct_merge_unreadable_outcome_keeps_entry_for_rerun() {
    let fixture = WaitingLandFixture::new();
    let recorded_head = first_stack_entry_oid(&fixture);
    fixture.release_ci();
    fs::write(&fixture.landing_request_fail, "applied-response-fail\n").unwrap();
    let hook = fixture.repo_path.join("unreadable-after-merge.sh");
    fs::write(&hook, "touch \"$GG_FAKE_RETARGET_FAIL.view-fail\"\n").unwrap();

    let first = direct_land_command(&fixture, false, &recorded_head)
        .env("GG_FAKE_MERGE_HOOK", &hook)
        .output()
        .expect("run land");
    let text = land_output_text(&first);
    let attempt = direct_merge_marker(&fixture);
    let operation_id = attempt["operation_id"]
        .as_str()
        .unwrap_or_else(|| panic!("the entry stays: {text}"))
        .to_string();
    let output: Value = serde_json::from_slice(&first.stdout).expect("land json");
    let error = output["land"]["error"].as_str().expect("entry error");
    let expected = format!(
        "Remote mutation outcome is uncertain: direct merge for PR #41 is unresolved after provider error for operation {operation_id}: "
    );
    assert!(error.starts_with(&expected), "{error}");
    assert!(error.contains("connection lost after merge"), "{error}");
    assert!(error.contains("; PR #41 could not be read ("), "{error}");
    assert!(
        error.ends_with(". Run `gg reconcile --dry-run` to inspect, or `gg reconcile --discard-pending` to abandon it."),
        "{error}"
    );
    assert_eq!(output["land"]["landed"][0]["action"], "error", "{text}");
    assert_eq!(attempt["number"], 41, "{attempt}");
    let config = land_config(&fixture);
    let entry = config["pending_remote_changes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["kind"] == "direct_merge")
        .unwrap();
    assert_eq!(entry["state"], "attempted", "{entry}");
    let record = direct_merge_operation(&fixture);
    assert_eq!(record["id"], operation_id.as_str(), "{record}");
    assert_eq!(record["status"], "committed", "{record}");
    assert_eq!(record["touched_remote"], true, "{record}");
    assert_eq!(record["remote_effects"], serde_json::json!([]), "{record}");
    assert_eq!(direct_merge_requests(&fixture, false), 1);

    fs::remove_file(&fixture.landing_request_fail).unwrap();
    let second = direct_land_command(&fixture, false, &recorded_head)
        .output()
        .expect("rerun land");
    let text = land_output_text(&second);
    assert!(second.status.success(), "{text}");
    assert_eq!(direct_merge_requests(&fixture, false), 1, "{text}");
    assert!(direct_merge_marker(&fixture).is_null(), "{text}");
}

#[cfg(unix)]
#[test]
fn test_land_direct_merge_lost_response_reconciles_without_resubmission() {
    for gitlab in [false, true] {
        let fixture = WaitingLandFixture::new();
        fixture.add_second_entry();
        if gitlab {
            fixture.use_gitlab_provider();
        }
        fs::write(fixture.retarget_fail.with_extension("track-base"), "").unwrap();
        let recorded_head = first_stack_entry_oid(&fixture);
        fixture.release_ci();
        fs::write(&fixture.landing_request_fail, "applied-response-fail\n").unwrap();

        let first = direct_land_command(&fixture, gitlab, &recorded_head)
            .output()
            .expect("run land");
        let first_text = format!(
            "{}{}",
            String::from_utf8_lossy(&first.stdout),
            String::from_utf8_lossy(&first.stderr)
        );
        // The merge reached the provider but its response was lost. Land
        // re-reads the review once, sees it merged at the validated head, and
        // finishes the entry in the same run without resubmitting.
        assert!(first.status.success(), "gitlab={gitlab}: {first_text}");
        let first_json: Value = serde_json::from_slice(&first.stdout).expect("land json");
        assert_eq!(
            first_json["land"]["landed"][0]["action"], "merged",
            "gitlab={gitlab}: {first_text}"
        );
        assert!(direct_merge_marker(&fixture).is_null(), "{first_text}");
        assert_eq!(direct_merge_requests(&fixture, gitlab), 1);
        let operation_id = land_operation_records(&fixture.repo_path)
            .into_iter()
            .find(|record| {
                record["args"]
                    .as_array()
                    .is_some_and(|args| args.iter().any(|arg| arg == "land:direct_merge"))
            })
            .and_then(|record| record["id"].as_str().map(str::to_string))
            .expect("direct-merge operation");

        fs::remove_file(&fixture.landing_request_fail).unwrap();
        let second = direct_land_command(&fixture, gitlab, &recorded_head)
            .arg("--all")
            .output()
            .expect("rerun land");
        let second_text = format!(
            "{}{}",
            String::from_utf8_lossy(&second.stdout),
            String::from_utf8_lossy(&second.stderr)
        );
        assert!(second.status.success(), "gitlab={gitlab}: {second_text}");
        assert_eq!(
            direct_merge_requests_for(&fixture, gitlab, 41),
            1,
            "gitlab={gitlab}: the applied merge must not be resubmitted: {second_text}"
        );
        assert_eq!(
            direct_merge_requests(&fixture, gitlab),
            2,
            "gitlab={gitlab}: recovery must continue by landing review 42: {second_text}"
        );
        assert!(direct_merge_marker(&fixture).is_null(), "{second_text}");
        let record = land_operation_records(&fixture.repo_path)
            .into_iter()
            .find(|record| record["id"] == operation_id.as_str())
            .expect("cited direct-merge operation");
        let merges = record["remote_effects"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|effect| effect["kind"] == "pr_merged" && effect["number"] == 41)
            .count();
        assert_eq!(merges, 1, "gitlab={gitlab}: {record}");
        assert_eq!(record["status"], "committed", "{record}");
        assert!(!record["refs_before"].as_array().unwrap().is_empty());
        assert_eq!(
            record["refs_after"], record["refs_before"],
            "gitlab={gitlab}: {record}"
        );
        let config: Value = serde_json::from_slice(
            &fs::read(fixture.repo_path.join(".git/gg/config.json")).unwrap(),
        )
        .unwrap();
        assert!(
            config["stacks"]["land-wait"]["mrs"]["c-1111111"].is_null(),
            "gitlab={gitlab}: recovered merge must remove its mapping: {config}"
        );
        assert!(
            config["stacks"]["land-wait"]["mrs"]["c-2222222"].is_null(),
            "gitlab={gitlab}: continuation must land and remove review 42: {config}"
        );
        assert!(
            config["stacks"]["land-wait"]["land_maintenance"]
                .as_object()
                .is_none_or(serde_json::Map::is_empty),
            "gitlab={gitlab}: recovered maintenance must finish durably: {config}"
        );
        let edits =
            fs::read_to_string(fixture.retarget_fail.with_extension("edits")).unwrap_or_default();
        assert_eq!(
            edits.lines().count(),
            1,
            "gitlab={gitlab}: recovered maintenance must retarget exactly once: {edits}"
        );
        assert!(
            edits.contains("42") && edits.contains("main"),
            "gitlab={gitlab}: the surviving review must target authoritative base main: {edits}"
        );
        assert_no_pending_land_records(&fixture);
    }
}

#[cfg(unix)]
fn create_rebased_first_entry_branch(fixture: &WaitingLandFixture) -> (String, String) {
    let stack_entry_oid = first_stack_entry_oid(fixture);
    let tree = Command::new("git")
        .args(["rev-parse", &format!("{stack_entry_oid}^{{tree}}")])
        .current_dir(&fixture.repo_path)
        .output()
        .expect("read stack entry tree");
    assert!(tree.status.success(), "{:?}", tree);
    let tree = String::from_utf8(tree.stdout).unwrap();
    let rebased = Command::new("git")
        .args([
            "commit-tree",
            tree.trim(),
            "-p",
            "main",
            "-m",
            "Rebased land entry\n\nGG-ID: c-1111111",
        ])
        .current_dir(&fixture.repo_path)
        .output()
        .expect("create rebased entry commit");
    assert!(rebased.status.success(), "{:?}", rebased);
    let recorded_head = String::from_utf8(rebased.stdout).unwrap();
    let recorded_head = recorded_head.trim().to_string();
    assert_ne!(recorded_head, stack_entry_oid);
    run_git(
        &fixture.repo_path,
        &["branch", "testuser/land-wait--c-1111111", &recorded_head],
    );
    (stack_entry_oid, recorded_head)
}

#[cfg(unix)]
#[test]
fn test_land_direct_merge_recovery_accepts_the_persisted_entry_branch_tip() {
    let fixture = WaitingLandFixture::new();
    let (_, recorded_head) = create_rebased_first_entry_branch(&fixture);

    fixture.release_ci();
    fs::write(&fixture.landing_request_fail, "applied-response-fail\n").unwrap();
    let first = direct_land_command(&fixture, false, &recorded_head)
        .output()
        .expect("seed direct merge attempt");
    let first_text = format!(
        "{}{}",
        String::from_utf8_lossy(&first.stdout),
        String::from_utf8_lossy(&first.stderr)
    );
    // The lost response is resolved from the provider in the same run.
    assert!(first.status.success(), "{first_text}");
    assert!(direct_merge_marker(&fixture).is_null(), "{first_text}");
    assert_eq!(direct_merge_requests(&fixture, false), 1);
    fs::remove_file(&fixture.landing_request_fail).unwrap();

    let recovered = direct_land_command(&fixture, false, &recorded_head)
        .output()
        .expect("recover direct merge");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&recovered.stdout),
        String::from_utf8_lossy(&recovered.stderr)
    );
    assert!(recovered.status.success(), "{text}");
    assert_eq!(
        direct_merge_requests(&fixture, false),
        1,
        "the applied merge must not be resubmitted: {text}"
    );
    assert!(direct_merge_marker(&fixture).is_null(), "{text}");
    assert_no_pending_land_records(&fixture);
}

#[cfg(unix)]
#[test]
fn test_land_direct_merge_recovery_ignores_a_moved_entry_branch() {
    let fixture = WaitingLandFixture::new();
    let (stack_entry_oid, recorded_head) = create_rebased_first_entry_branch(&fixture);
    run_git(
        &fixture.repo_path,
        &["tag", "testuser/land-wait--c-1111111", &recorded_head],
    );
    fixture.release_ci();
    // A merge whose response was lost before Land could record it.
    seed_direct_merge_attempt(&fixture, &recorded_head);
    fs::write(&fixture.merged, "merged\n").unwrap();
    // The local entry branch moves afterwards; identity is the review number
    // and its forge head, so recovery is not affected (spec W2).
    run_git(
        &fixture.repo_path,
        &[
            "branch",
            "-f",
            "testuser/land-wait--c-1111111",
            &stack_entry_oid,
        ],
    );

    let recovered = direct_land_command(&fixture, false, &recorded_head)
        .output()
        .expect("recover after moving the local entry branch");
    let text = land_output_text(&recovered);
    assert!(recovered.status.success(), "{text}");
    assert!(direct_merge_marker(&fixture).is_null(), "{text}");
    assert!(
        land_config(&fixture)["stacks"]["land-wait"]["mrs"]["c-1111111"].is_null(),
        "{text}"
    );
    assert_eq!(
        direct_merge_requests(&fixture, false),
        0,
        "the merge must not be resubmitted: {text}"
    );
}

#[cfg(unix)]
const LAND_ERROR_CLEANUP_WARNING: &str = "Cleanup skipped because landing stopped with an error; resolve it and rerun `gg land` or `gg clean`";

/// Publishes the single entry branch and lands it directly with `args`,
/// optionally setting `land_auto_clean` in config. When `drift_entry` is set,
/// `gh pr merge` moves the local entry ref.
#[cfg(unix)]
fn land_single_entry_with_auto_clean(
    configured: bool,
    args: &[&str],
    drift_entry: bool,
) -> (WaitingLandFixture, String, Value, String) {
    let fixture = WaitingLandFixture::new();
    let merged_head = first_stack_entry_oid(&fixture);
    let entry = "testuser/land-wait--c-1111111";
    run_git(&fixture.repo_path, &["branch", entry, &merged_head]);
    run_git(&fixture.repo_path, &["push", "origin", entry]);
    if configured {
        let config_path = fixture.repo_path.join(".git/gg/config.json");
        let mut config: Value = serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
        config["defaults"]["land_auto_clean"] = Value::Bool(true);
        fs::write(&config_path, serde_json::to_vec_pretty(&config).unwrap()).unwrap();
    }
    let hook = fixture.merged.with_extension("hook");
    // The merge puts the entry on the remote's main, as the forge would.
    let mut script =
        format!("set -eu\n/usr/bin/git push -q origin {merged_head}:refs/heads/main\n");
    if drift_entry {
        script.push_str(
            "entry=refs/heads/testuser/land-wait--c-1111111\n\
             drifted=$(/usr/bin/git commit-tree \"$entry^{tree}\" -p \"$entry\" -m drift)\n\
             /usr/bin/git update-ref \"$entry\" \"$drifted\"\nprintf '%s' \"$drifted\" > \"$0.drifted\"\n",
        );
    }
    fs::write(&hook, script).unwrap();
    fixture.release_ci();
    let mut command = fixture.land_command(args);
    command.env("GG_FAKE_MERGE_HOOK", &hook);
    let output = command.output().expect("run land");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.status.success(), "{text}");
    let land: Value = serde_json::from_slice(&output.stdout).expect("land JSON");
    (fixture, merged_head, land["land"].clone(), text)
}

#[cfg(unix)]
fn assert_land_error_skips_auto_clean(configured: bool) {
    let args: &[&str] = if configured {
        &["land", "--json", "--admin"]
    } else {
        &["land", "--json", "--admin", "--clean"]
    };
    let (fixture, merged_head, land, text) =
        land_single_entry_with_auto_clean(configured, args, true);
    let entry = "refs/heads/testuser/land-wait--c-1111111";
    let drifted = fs::read_to_string(fixture.merged.with_extension("hook.drifted")).unwrap();
    assert!(
        land["error"]
            .as_str()
            .is_some_and(|error| error.contains("Inconsistent merged completion authority")),
        "{text}"
    );
    assert_eq!(land["cleaned"], false, "{text}");
    assert_eq!(
        land["warnings"],
        serde_json::json!([LAND_ERROR_CLEANUP_WARNING]),
        "{text}"
    );
    let rev_parse = |path: &Path, name: &str| {
        run_git(path, &["rev-parse", "--verify", "--quiet", name])
            .1
            .trim()
            .to_string()
    };
    assert_eq!(rev_parse(&fixture.repo_path, entry), drifted, "{text}");
    assert!(!rev_parse(&fixture.repo_path, "refs/heads/testuser/land-wait").is_empty());
    assert_eq!(
        rev_parse(&fixture.remote_path, entry),
        merged_head,
        "{text}"
    );
    let config: Value =
        serde_json::from_slice(&fs::read(fixture.repo_path.join(".git/gg/config.json")).unwrap())
            .unwrap();
    assert_eq!(config["stacks"]["land-wait"]["mrs"]["c-1111111"], 41);
    assert!(!direct_merge_marker(&fixture).is_null(), "{config}");

    // The rerun resolves the merge from the provider (it is merged at the
    // validated head) and finishes the entry; it never resubmits the merge.
    let rerun = fixture.land_command(args).output().expect("rerun land");
    let rerun_text = land_output_text(&rerun);
    assert!(rerun.status.success(), "{rerun_text}");
    let rerun_json: Value = serde_json::from_slice(&rerun.stdout).expect("land JSON");
    assert_eq!(
        rerun_json["land"]["landed"][0]["action"], "already_merged",
        "{rerun_text}"
    );
    assert_eq!(direct_merge_requests(&fixture, false), 1, "{rerun_text}");
    assert!(direct_merge_marker(&fixture).is_null(), "{rerun_text}");
    assert_eq!(rerun_json["land"]["cleaned"], true, "{rerun_text}");
}

#[cfg(unix)]
#[test]
fn test_land_clean_skips_cleanup_after_a_landing_error() {
    assert_land_error_skips_auto_clean(false);
}

#[cfg(unix)]
#[test]
fn test_land_auto_clean_config_skips_cleanup_after_a_landing_error() {
    assert_land_error_skips_auto_clean(true);
}

#[cfg(unix)]
#[test]
fn test_land_clean_still_cleans_after_an_error_free_landing() {
    let args: &[&str] = &["land", "--json", "--admin", "--clean"];
    let (fixture, _, land, text) = land_single_entry_with_auto_clean(false, args, false);
    assert!(land["error"].is_null(), "{text}");
    assert_eq!(land["cleaned"], true, "{text}");
    assert_eq!(land["warnings"], serde_json::json!([]), "{text}");
    assert!(direct_merge_marker(&fixture).is_null(), "{text}");
}

/// Pushes a commit that writes `content` to `file` onto the remote's `main`,
/// leaving the checked-out stack and the local `main` alone.
#[cfg(unix)]
fn push_commit_to_remote_main(fixture: &WaitingLandFixture, file: &str, content: &str) {
    let repo = &fixture.repo_path;
    let (_, stack) = run_git(repo, &["rev-parse", "--abbrev-ref", "HEAD"]);
    run_git(repo, &["checkout", "-q", "-b", "scratch-main", "main"]);
    fs::write(repo.join(file), content).unwrap();
    run_git(repo, &["add", file]);
    run_git(
        repo,
        &["commit", "-q", "-m", &format!("Change {file} on main")],
    );
    let (pushed, output) = run_git(repo, &["push", "-q", "origin", "scratch-main:main"]);
    assert!(pushed, "{output}");
    run_git(repo, &["checkout", "-q", stack.trim()]);
    run_git(repo, &["branch", "-q", "-D", "scratch-main"]);
}

/// HEAD, the stack branch, the working tree, the stash list and whether a
/// rebase is in progress.
#[cfg(unix)]
fn cleanup_checkout_state(fixture: &WaitingLandFixture) -> Vec<String> {
    let repo = &fixture.repo_path;
    let read = |args: &[&str]| run_git(repo, args).1.trim().to_string();
    let rebasing =
        repo.join(".git/rebase-merge").exists() || repo.join(".git/rebase-apply").exists();
    vec![
        current_head(repo),
        read(&["rev-parse", "testuser/land-wait"]),
        read(&["status", "--porcelain", "--untracked-files=no"]),
        read(&["stash", "list", "--format=%H"]),
        format!("rebasing={rebasing}"),
    ]
}

/// Lands the single entry with `--clean` after `main` gained a commit from
/// `push_commit_to_remote_main(file, content)`; the fake merge leaves the
/// entry off `main`, so cleanup's rebase cannot empty the stack. Asserts the
/// stack is kept with `reason` and the checkout is exactly as before. With
/// `detach`, land runs from a HEAD detached at the stack tip, as `gg mv`
/// leaves it.
#[cfg(unix)]
fn assert_cleanup_keeps_stack(file: &str, content: &str, dirty: bool, reason: &str) {
    assert_cleanup_keeps_stack_from(file, content, dirty, false, reason);
}

#[cfg(unix)]
fn assert_cleanup_keeps_stack_from(
    file: &str,
    content: &str,
    dirty: bool,
    detach: bool,
    reason: &str,
) {
    let fixture = WaitingLandFixture::new();
    push_commit_to_remote_main(&fixture, file, content);
    if dirty {
        fs::write(fixture.repo_path.join("README.md"), "# Local edit\n").unwrap();
    }
    if detach {
        fixture.detach_with_gg_mv();
    }
    fixture.release_ci();
    let before = cleanup_checkout_state(&fixture);
    let output = fixture
        .land_command(&["land", "--json", "--admin", "--clean"])
        .output()
        .expect("run land");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.status.success(), "{text}");
    let land: Value = serde_json::from_slice(&output.stdout).expect("land JSON");
    let land = &land["land"];
    assert!(land["error"].is_null(), "{text}");
    assert_eq!(land["cleaned"], false, "{text}");
    let warning = format!(
        "Kept stack land-wait: {reason}. Its land deletions stay queued; sync or drop the remaining commits, then run `gg clean`."
    );
    assert_eq!(land["warnings"], serde_json::json!([warning]), "{text}");
    assert_eq!(cleanup_checkout_state(&fixture), before, "{text}");
    assert_eq!(
        run_git(&fixture.repo_path, &["symbolic-ref", "-q", "HEAD"]).0,
        !detach,
        "{text}"
    );
    let config: Value =
        serde_json::from_slice(&fs::read(fixture.repo_path.join(".git/gg/config.json")).unwrap())
            .unwrap();
    assert!(config["stacks"].get("land-wait").is_some(), "{text}");
}

#[cfg(unix)]
#[test]
fn test_land_clean_keeps_stack_when_cleanup_rebase_conflicts() {
    assert_cleanup_keeps_stack(
        "land.txt",
        "from main\n",
        false,
        "rebasing it onto origin/main stopped on a conflict, so the rebase was aborted",
    );
}

#[cfg(unix)]
#[test]
fn test_land_clean_keeps_stack_and_uncommitted_changes_when_cleanup_rebase_conflicts() {
    assert_cleanup_keeps_stack(
        "land.txt",
        "from main\n",
        true,
        "rebasing it onto origin/main stopped on a conflict, so the rebase was aborted",
    );
}

/// In human mode, cleanup's aborted conflict prints no advice to continue the
/// rebase or about stashed changes, only the kept-stack warning.
#[cfg(unix)]
#[test]
fn test_land_clean_human_output_has_no_continue_advice_for_aborted_cleanup_rebase() {
    let fixture = WaitingLandFixture::new();
    push_commit_to_remote_main(&fixture, "land.txt", "from main\n");
    fs::write(fixture.repo_path.join("README.md"), "# Local edit\n").unwrap();
    fixture.release_ci();
    let output = fixture
        .land_command(&["land", "--all", "--admin", "--clean"])
        .output()
        .expect("run land");
    let text = land_output_text(&output);
    assert!(output.status.success(), "{text}");
    assert!(text.contains("Kept stack land-wait: rebasing it onto origin/main stopped on a conflict, so the rebase was aborted."), "{text}");
    assert!(!text.contains("gg continue"), "{text}");
    assert!(!text.contains("gg abort"), "{text}");
    assert!(!text.contains("uncommitted changes are stashed"), "{text}");
}

/// `README.md` with ten lines, the last one `last`.
#[cfg(unix)]
fn ten_line_readme(first: &str, last: &str) -> String {
    let middle: String = (2..10).map(|n| format!("line {n}\n")).collect();
    format!("{first}\n{middle}{last}\n")
}

/// Puts the stack on a `main` whose `README.md` has ten lines, then pushes a
/// commit changing its last line to the remote's `main` only, and edits
/// `README.md` without committing: the first line, or the last one when
/// `edit_last_line`. The fake merge leaves the entry off `main`, so cleanup's
/// rebase finishes with the entry still on the stack. Returns the fixture,
/// the stack tip and the land output.
#[cfg(unix)]
fn land_clean_over_uncommitted_readme_edit(
    edit_last_line: bool,
) -> (WaitingLandFixture, String, std::process::Output) {
    land_clean_over_readme(Some(edit_last_line), false)
}

/// [`land_clean_over_uncommitted_readme_edit`], with no edit when `edit` is
/// `None`, and from a HEAD detached at the stack tip when `detach`.
#[cfg(unix)]
fn land_clean_over_readme(
    edit: Option<bool>,
    detach: bool,
) -> (WaitingLandFixture, String, std::process::Output) {
    let fixture = WaitingLandFixture::new();
    let repo = &fixture.repo_path;
    push_commit_to_remote_main(
        &fixture,
        "README.md",
        &ten_line_readme("# Test Repo", "line 10"),
    );
    for args in [
        &["fetch", "-q", "origin"][..],
        &["update-ref", "refs/heads/main", "origin/main"],
        &["rebase", "-q", "origin/main"],
    ] {
        let (ok, output) = run_git(repo, args);
        assert!(ok, "{args:?}: {output}");
    }
    push_commit_to_remote_main(
        &fixture,
        "README.md",
        &ten_line_readme("# Test Repo", "line 10 on main"),
    );
    if let Some(edit_last_line) = edit {
        let edit = if edit_last_line {
            ten_line_readme("# Test Repo", "line 10 local")
        } else {
            ten_line_readme("# Local edit", "line 10")
        };
        fs::write(repo.join("README.md"), edit).unwrap();
    }
    if detach {
        fixture.detach_with_gg_mv();
    }
    fixture.release_ci();
    let (_, tip) = run_git(repo, &["rev-parse", "testuser/land-wait"]);
    let output = fixture
        .land_command(&["land", "--json", "--admin", "--clean"])
        .output()
        .expect("run land");
    (fixture, tip.trim().to_string(), output)
}

/// Cleanup's rebase finishes but leaves the entry on the stack: the stack is
/// kept rebased, as `gg rebase` leaves it, with exactly the user's
/// uncommitted edit on top (main's change to the same file is not shown as
/// theirs) and no stash left behind.
#[cfg(unix)]
#[test]
fn test_land_clean_keeps_rebased_stack_when_commits_remain_after_cleanup_rebase() {
    let (fixture, tip_before, output) = land_clean_over_uncommitted_readme_edit(false);
    let repo = &fixture.repo_path;
    let text = land_output_text(&output);
    assert!(output.status.success(), "{text}");
    let land: Value = serde_json::from_slice(&output.stdout).expect("land JSON");
    let land = &land["land"];
    assert!(land["error"].is_null(), "{text}");
    assert_eq!(land["cleaned"], false, "{text}");
    assert_eq!(
        land["warnings"],
        serde_json::json!(["Kept stack land-wait: 1 commit remains on testuser/land-wait after rebasing it onto origin/main. Its land deletions stay queued; sync or drop the remaining commits, then run `gg clean`."]),
        "{text}"
    );
    let read = |args: &[&str]| run_git(repo, args).1.trim().to_string();
    assert_eq!(
        read(&["symbolic-ref", "HEAD"]),
        "refs/heads/testuser/land-wait"
    );
    let tip = read(&["rev-parse", "testuser/land-wait"]);
    assert_ne!(tip, tip_before, "the stack was rewound: {text}");
    assert_eq!(
        read(&["rev-parse", "testuser/land-wait~1"]),
        read(&["rev-parse", "origin/main"]),
        "{text}"
    );
    assert_eq!(read(&["show", "testuser/land-wait:land.txt"]), "land");
    assert_eq!(
        fs::read_to_string(repo.join("README.md")).unwrap(),
        ten_line_readme("# Local edit", "line 10 on main"),
        "{text}"
    );
    assert_eq!(
        read(&["status", "--porcelain", "--untracked-files=no"]),
        "M README.md",
        "{text}"
    );
    assert_eq!(
        read(&["diff", "--numstat", "HEAD"]),
        "1\t1\tREADME.md",
        "{text}"
    );
    assert_eq!(read(&["stash", "list"]), "", "{text}");
    assert!(!repo.join(".git/rebase-merge").exists() && !repo.join(".git/rebase-apply").exists());
    let config: Value =
        serde_json::from_slice(&fs::read(repo.join(".git/gg/config.json")).unwrap()).unwrap();
    assert!(config["stacks"].get("land-wait").is_some(), "{text}");
}

/// Restoring the uncommitted edit after cleanup's rebase conflicts with
/// main's change to the same line: land fails instead of reporting the stack
/// kept over an unmerged index, and leaves the stack and the stash in place.
#[cfg(unix)]
#[test]
fn test_land_clean_fails_when_cleanup_autostash_restore_conflicts() {
    let (fixture, _, output) = land_clean_over_uncommitted_readme_edit(true);
    let repo = &fixture.repo_path;
    let text = land_output_text(&output);
    assert!(!output.status.success(), "{text}");
    assert!(
        text.contains("restoring your uncommitted changes conflicted"),
        "{text}"
    );
    assert!(!text.contains("Kept stack"), "{text}");
    assert!(!text.contains("\"cleaned\": true"), "{text}");
    let (_, stash) = run_git(repo, &["stash", "list"]);
    assert!(stash.contains("gg-rebase-autostash"), "{stash}");
    let config: Value =
        serde_json::from_slice(&fs::read(repo.join(".git/gg/config.json")).unwrap()).unwrap();
    assert!(config["stacks"].get("land-wait").is_some(), "{text}");
    // The cleanup segment is finalized, not left pending.
    let records = land_operation_records(repo);
    assert!(!records.is_empty(), "{text}");
    assert!(
        records.iter().all(|record| record["status"] != "pending"),
        "{records:?}\n{text}"
    );
}

/// `git rebase` refuses before it starts, with "conflict" in its error, over
/// an uncommitted edit: gg reports a rebase conflict that left no rebase in
/// progress. Cleanup still puts the edit back from its autostash before it
/// keeps the stack, and leaves no `gg-rebase-autostash` entry behind.
#[cfg(unix)]
#[test]
fn test_land_clean_restores_autostash_when_cleanup_conflict_left_no_rebase() {
    let fixture = WaitingLandFixture::new();
    let repo = &fixture.repo_path;
    push_commit_to_remote_main(&fixture, "main.txt", "from main\n");
    fs::write(repo.join("README.md"), "# Local edit\n").unwrap();
    let hook = repo.join(".git/hooks/pre-rebase");
    fs::create_dir_all(hook.parent().unwrap()).unwrap();
    fs::write(
        &hook,
        "#!/bin/sh\necho 'CONFLICT (injected): refusing' >&2\nexit 1\n",
    )
    .unwrap();
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    fixture.release_ci();
    let before = cleanup_checkout_state(&fixture);
    let output = fixture
        .land_command(&["land", "--json", "--admin", "--clean"])
        .output()
        .expect("run land");
    let text = land_output_text(&output);
    assert!(output.status.success(), "{text}");
    let land: Value = serde_json::from_slice(&output.stdout).expect("land JSON");
    assert_eq!(land["land"]["cleaned"], false, "{text}");
    assert_eq!(
        land["land"]["warnings"],
        serde_json::json!(["Kept stack land-wait: rebasing it onto origin/main stopped on a conflict, so the rebase was aborted. Its land deletions stay queued; sync or drop the remaining commits, then run `gg clean`."]),
        "{text}"
    );
    assert_eq!(
        fs::read_to_string(repo.join("README.md")).unwrap(),
        "# Local edit\n",
        "{text}"
    );
    assert_eq!(run_git(repo, &["stash", "list"]).1.trim(), "", "{text}");
    assert_eq!(cleanup_checkout_state(&fixture), before, "{text}");
}

/// Cleanup's rebase conflicts from a HEAD detached at the stack tip, as
/// `gg mv` leaves it: the rebase is aborted and HEAD is detached where it was.
#[cfg(unix)]
#[test]
fn test_land_clean_from_detached_head_restores_it_when_cleanup_rebase_conflicts() {
    assert_cleanup_keeps_stack_from(
        "land.txt",
        "from main\n",
        true,
        true,
        "rebasing it onto origin/main stopped on a conflict, so the rebase was aborted",
    );
}

/// Cleanup's rebase from a detached HEAD finishes with the entry still on
/// the stack: the stack branch stays rebased and HEAD is put back, detached
/// at the commit it was on.
#[cfg(unix)]
#[test]
fn test_land_clean_from_detached_head_restores_it_when_commits_remain() {
    let (fixture, tip_before, output) = land_clean_over_readme(None, true);
    let repo = &fixture.repo_path;
    let text = land_output_text(&output);
    assert!(output.status.success(), "{text}");
    let land: Value = serde_json::from_slice(&output.stdout).expect("land JSON");
    assert_eq!(land["land"]["cleaned"], false, "{text}");
    assert_eq!(
        land["land"]["warnings"],
        serde_json::json!(["Kept stack land-wait: 1 commit remains on testuser/land-wait after rebasing it onto origin/main. Its land deletions stay queued; sync or drop the remaining commits, then run `gg clean`."]),
        "{text}"
    );
    let read = |args: &[&str]| run_git(repo, args).1.trim().to_string();
    assert_eq!(current_head(repo), tip_before, "{text}");
    assert_eq!(
        read(&["rev-parse", "testuser/land-wait~1"]),
        read(&["rev-parse", "origin/main"]),
        "the stack branch was not rebased: {text}"
    );
    assert_eq!(read(&["status", "--porcelain", "--untracked-files=no"]), "");
}

/// The detached checkout cannot be put back over the user's uncommitted
/// edit, which the rebased tree changes too: the stack is kept, rebased, HEAD
/// stays on the stack branch with the edit, and the warning says so.
#[cfg(unix)]
#[test]
fn test_land_clean_from_detached_head_says_when_it_cannot_restore_it() {
    let (fixture, tip_before, output) = land_clean_over_readme(Some(false), true);
    let repo = &fixture.repo_path;
    let text = land_output_text(&output);
    assert!(output.status.success(), "{text}");
    let land: Value = serde_json::from_slice(&output.stdout).expect("land JSON");
    assert_eq!(land["land"]["cleaned"], false, "{text}");
    let warning = land["land"]["warnings"][0].as_str().unwrap_or_default();
    assert!(
        warning.starts_with("Kept stack land-wait: 1 commit remains on testuser/land-wait after rebasing it onto origin/main; HEAD stays on testuser/land-wait because putting back your detached checkout at "),
        "{text}"
    );
    assert!(warning.contains(&tip_before), "{text}");
    assert_eq!(current_head(repo), "refs/heads/testuser/land-wait");
    assert_eq!(
        fs::read_to_string(repo.join("README.md")).unwrap(),
        ten_line_readme("# Local edit", "line 10 on main"),
        "{text}"
    );
    assert_eq!(run_git(repo, &["stash", "list"]).1.trim(), "", "{text}");
}

/// A landed stack whose `land --all --clean` starts from the detached HEAD a
/// navigation command leaves cleans exactly as from the stack branch.
#[cfg(unix)]
fn assert_land_all_clean_from_detached(nav: &[&str]) {
    let stack = SharedForgeStack::synced_entries(&["a", "b"]);
    stack.gg_ok(nav);
    assert!(!run_git(&stack.repo, &["symbolic-ref", "-q", "HEAD"]).0);
    let (success, stdout, stderr) = stack.gg(&["land", "--all", "--clean", "--json"]);
    assert!(success, "{stdout}\n{stderr}");
    let land: Value = serde_json::from_str(&stdout).unwrap();
    assert!(land["land"]["error"].is_null(), "{land}");
    assert_eq!(land["land"]["warnings"], serde_json::json!([]), "{land}");
    assert_eq!(land["land"]["cleaned"], true, "{land}");
    for number in 101..=102 {
        assert_eq!(stack.pr(number)["state"], "MERGED", "#{number}");
    }
    assert_eq!(current_head(&stack.repo), "refs/heads/main");
    let config = feat_config(&stack);
    assert!(config["stacks"].get("feat").is_none(), "{config}");
    let (_, branches) = run_git(&stack.repo, &["branch", "--list", "testuser/*"]);
    assert_eq!(branches.trim(), "", "{branches}");
}

#[cfg(unix)]
#[test]
fn test_land_all_clean_from_detached_stack_tip_cleans() {
    assert_land_all_clean_from_detached(&["mv", "2"]);
}

#[cfg(unix)]
#[test]
fn test_land_all_clean_from_detached_lower_entry_cleans() {
    assert_land_all_clean_from_detached(&["first"]);
}

/// Cleanup cannot check out the stack branch over the detached caller's
/// untracked file that the stack tip tracks: nothing is changed and the stack
/// is kept with the reason.
#[cfg(unix)]
#[test]
fn test_land_clean_keeps_stack_when_it_cannot_check_out_the_stack_branch() {
    let stack = SharedForgeStack::synced_entries(&["a", "b"]);
    stack.gg_ok(&["land", "--json"]);
    stack.gg_ok(&["first"]);
    let head = current_head(&stack.repo);
    fs::write(stack.repo.join("b"), "untracked\n").unwrap();
    let (success, stdout, stderr) = stack.gg(&["land", "--all", "--clean", "--json"]);
    assert!(success, "{stdout}\n{stderr}");
    let land: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(land["land"]["cleaned"], false, "{land}");
    assert_eq!(stack.pr(102)["state"], "MERGED");
    let warning = land["land"]["warnings"][0].as_str().unwrap_or_default();
    assert!(
        warning.starts_with("Kept stack feat: could not check out testuser/feat for cleanup: "),
        "{land}"
    );
    assert!(!warning.contains("caller checkout"), "{land}");
    assert!(
        warning.ends_with(
            "Its land deletions stay queued; move the files blocking the checkout out of the way, then run `gg clean`."
        ),
        "{land}"
    );
    assert!(!warning.contains("sync or drop"), "{land}");
    assert_eq!(current_head(&stack.repo), head);
    assert_eq!(
        fs::read_to_string(stack.repo.join("b")).unwrap(),
        "untracked\n"
    );
    assert!(feat_config(&stack)["stacks"].get("feat").is_some());
}

#[cfg(unix)]
#[test]
fn test_land_error_without_auto_clean_adds_no_cleanup_warning() {
    let args: &[&str] = &["land", "--json", "--admin", "--no-clean"];
    let (fixture, _, land, text) = land_single_entry_with_auto_clean(false, args, true);
    assert!(
        land["error"]
            .as_str()
            .is_some_and(|error| error.contains("Inconsistent merged completion authority")),
        "{text}"
    );
    assert_eq!(land["cleaned"], false, "{text}");
    assert_eq!(land["warnings"], serde_json::json!([]), "{text}");
    assert!(!direct_merge_marker(&fixture).is_null(), "{text}");
}

/// Writes a fake-gh hook that advances (or creates, or detaches for `HEAD`)
/// only `branch` and records its new OID next to the hook as `hook.moved`.
#[cfg(unix)]
fn branch_move_hook(fixture: &WaitingLandFixture, branch: &str) -> std::path::PathBuf {
    let hook = fixture.merged.with_extension("hook");
    let target = match branch {
        "HEAD" => branch.to_string(),
        _ => format!("refs/heads/{branch}"),
    };
    fs::write(
        &hook,
        format!(
            "set -eu\nref={target}\nold=$(/usr/bin/git rev-parse -q --verify \"$ref\" || /usr/bin/git rev-parse HEAD)\n\
             moved=$(/usr/bin/git commit-tree \"$old^{{tree}}\" -p \"$old\" -m moved)\n\
             /usr/bin/git update-ref --no-deref \"$ref\" \"$moved\"\nprintf '%s' \"$moved\" > \"$0.moved\"\n"
        ),
    )
    .unwrap();
    hook
}

/// Lands the single entry directly while `gh pr merge` advances only
/// `branch`. `merge_mode` seeds the fake merge request. Returns the fixture,
/// the run's output and the moved OID.
#[cfg(unix)]
fn land_while_branch_moves(
    branch: &str,
    merge_mode: Option<&str>,
) -> (WaitingLandFixture, std::process::Output, String) {
    let fixture = WaitingLandFixture::new();
    let hook = branch_move_hook(&fixture, branch);
    fixture.release_ci();
    if let Some(mode) = merge_mode {
        fs::write(&fixture.landing_request_fail, format!("{mode}\n")).unwrap();
    }
    let output = fixture
        .land_command(direct_land_args(false))
        .env("GG_FAKE_MERGE_HOOK", &hook)
        .output()
        .expect("run land");
    let moved = fs::read_to_string(hook.with_extension("hook.moved")).expect("hook moved branch");
    (fixture, output, moved)
}

/// Asserts that review 41 is fully completed, that `testuser/other` stays at
/// `moved`, and that a rerun of Land is clean.
#[cfg(unix)]
fn assert_unrelated_move_kept_completion(fixture: &WaitingLandFixture, moved: &str, text: &str) {
    let config: Value =
        serde_json::from_slice(&fs::read(fixture.repo_path.join(".git/gg/config.json")).unwrap())
            .unwrap();
    assert!(
        config["stacks"]["land-wait"]["mrs"]["c-1111111"].is_null(),
        "{config}\n{text}"
    );
    assert!(direct_merge_marker(fixture).is_null(), "{config}\n{text}");
    let other = || {
        run_git(
            &fixture.repo_path,
            &["rev-parse", "refs/heads/testuser/other"],
        )
        .1
    };
    assert_eq!(other().trim(), moved, "{text}");
    let rerun = fixture
        .land_command(direct_land_args(false))
        .output()
        .expect("rerun land");
    let rerun_text = format!(
        "{}{}",
        String::from_utf8_lossy(&rerun.stdout),
        String::from_utf8_lossy(&rerun.stderr)
    );
    assert!(rerun.status.success(), "{rerun_text}");
    assert!(!rerun_text.contains("Inconsistent"), "{rerun_text}");
    assert_eq!(direct_merge_requests(fixture, false), 1, "{rerun_text}");
    assert_eq!(other().trim(), moved, "{rerun_text}");
    assert_no_pending_land_records(fixture);
}

#[cfg(unix)]
#[test]
fn test_land_direct_merge_ignores_an_unrelated_branch_move() {
    let (fixture, output, moved) = land_while_branch_moves("testuser/other", None);
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.status.success(), "{text}");
    let land: Value = serde_json::from_slice(&output.stdout).expect("land JSON");
    assert!(land["land"]["error"].is_null(), "{text}");
    assert_eq!(land["land"]["landed"][0]["pr_number"], 41, "{text}");
    assert_eq!(land["land"]["landed"][0]["action"], "merged", "{text}");
    assert_unrelated_move_kept_completion(&fixture, &moved, &text);

    let undo = fixture
        .land_command(&["undo", "--json"])
        .output()
        .expect("run undo");
    let undo_text = format!(
        "{}{}",
        String::from_utf8_lossy(&undo.stdout),
        String::from_utf8_lossy(&undo.stderr)
    );
    assert_eq!(undo.status.code(), Some(1), "{undo_text}");
    let undo_json: Value = serde_json::from_slice(&undo.stdout).expect("undo JSON");
    assert_eq!(
        undo_json["error"], "Operation '<none>' is not undoable: no undoable operation in the log",
        "{undo_text}"
    );
    let other = run_git(
        &fixture.repo_path,
        &["rev-parse", "refs/heads/testuser/other"],
    )
    .1;
    assert_eq!(other.trim(), moved, "undo must not revert it: {undo_text}");
}

#[cfg(unix)]
#[test]
fn test_land_direct_merge_recovery_ignores_an_unrelated_branch_move() {
    let (fixture, output, moved) =
        land_while_branch_moves("testuser/other", Some("applied-response-fail"));
    let text = land_output_text(&output);
    // The lost merge response is resolved from the provider in the same run.
    assert!(output.status.success(), "{text}");
    let first: Value = serde_json::from_slice(&output.stdout).expect("land JSON");
    assert!(first["land"]["error"].is_null(), "{text}");
    fs::remove_file(&fixture.landing_request_fail).unwrap();
    assert_unrelated_move_kept_completion(&fixture, &moved, &text);
}

#[cfg(unix)]
#[test]
fn test_land_retarget_recovery_ignores_an_unrelated_branch_move() {
    // A failed edit is settled in the same run (the base did not change);
    // an edit whose outcome cannot be read stays attempted for the rerun.
    for mode in ["fail", "applied-fail-unreadable"] {
        let fixture = WaitingLandFixture::new();
        fixture.add_second_entry();
        fixture.release_ci();
        fs::write(fixture.retarget_fail.with_extension("track-base"), "").unwrap();
        fs::write(&fixture.retarget_fail, mode).unwrap();
        let hook = branch_move_hook(&fixture, "testuser/other");
        let first = fixture
            .land_command(direct_land_args(false))
            .env("GG_FAKE_EDIT_HOOK", &hook)
            .output()
            .expect("run land");
        let text = String::from_utf8_lossy(&first.stdout).into_owned();
        let payload: Value = serde_json::from_slice(&first.stdout).expect("land JSON");
        assert!(payload["land"]["error"].is_string(), "{mode}: {text}");
        let expected = match mode {
            "fail" => vec![],
            _ => vec![(
                "land:retarget:land-wait:c-1111111:42".to_string(),
                "attempted".to_string(),
            )],
        };
        assert_eq!(journal_entries(&fixture), expected, "{mode}: {text}");
        let moved = fs::read_to_string(hook.with_extension("hook.moved")).unwrap();
        fs::remove_file(&fixture.retarget_fail).unwrap();
        let rerun = fixture
            .land_command(direct_land_args(false))
            .output()
            .expect("rerun land");
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&rerun.stdout),
            String::from_utf8_lossy(&rerun.stderr)
        );
        assert!(rerun.status.success(), "{mode}: {text}");
        assert!(!text.contains("Inconsistent"), "{mode}: {text}");
        assert!(
            land_maintenance(&fixture)
                .as_object()
                .is_none_or(serde_json::Map::is_empty),
            "{mode}: {text}"
        );
        assert_eq!(journal_entries(&fixture), [], "{mode}: {text}");
        let config: Value = serde_json::from_slice(
            &fs::read(fixture.repo_path.join(".git/gg/config.json")).unwrap(),
        )
        .unwrap();
        let mrs = &config["stacks"]["land-wait"]["mrs"];
        assert!(mrs["c-1111111"].is_null(), "{mode}: {config}");
        assert!(direct_merge_marker(&fixture).is_null(), "{mode}: {config}");
        let other = run_git(&fixture.repo_path, &["rev-parse", "testuser/other"]).1;
        assert_eq!(other.trim(), moved, "{mode}: {text}");
        assert_no_pending_land_records(&fixture);
    }
}

#[cfg(unix)]
#[test]
fn test_land_direct_merge_stack_branch_move_stops_then_recovers() {
    let (fixture, output, moved) = land_while_branch_moves("testuser/land-wait", None);
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let land: Value = serde_json::from_slice(&output.stdout).expect("land JSON");
    assert_eq!(
        land["land"]["error"], "Inconsistent merged completion authority for review 41",
        "{text}"
    );
    let config: Value =
        serde_json::from_slice(&fs::read(fixture.repo_path.join(".git/gg/config.json")).unwrap())
            .unwrap();
    assert_eq!(config["stacks"]["land-wait"]["mrs"]["c-1111111"], 41);
    assert!(!direct_merge_marker(&fixture).is_null(), "{text}");
    let rerun = fixture
        .land_command(direct_land_args(false))
        .output()
        .expect("rerun land");
    let rerun_text = format!(
        "{}{}",
        String::from_utf8_lossy(&rerun.stdout),
        String::from_utf8_lossy(&rerun.stderr)
    );
    // The rerun resolves the merge from the provider and finishes the entry
    // without resubmitting it; the moved stack branch is left alone.
    assert!(rerun.status.success(), "{rerun_text}");
    let rerun_json: Value = serde_json::from_slice(&rerun.stdout).expect("land json");
    assert!(rerun_json["land"]["error"].is_null(), "{rerun_text}");
    assert!(direct_merge_marker(&fixture).is_null(), "{rerun_text}");
    assert_eq!(direct_merge_requests(&fixture, false), 1, "{rerun_text}");
    let stack = run_git(&fixture.repo_path, &["rev-parse", "testuser/land-wait"]).1;
    assert_eq!(stack.trim(), moved, "{rerun_text}");
}

#[cfg(unix)]
#[test]
fn test_land_direct_merge_scopes_drift_to_head_and_stack_refs() {
    for (branch, owned) in [
        ("HEAD", true),
        ("testuser/land-wait--c-9999999", true),
        ("testuser/land-wait-sibling", false),
    ] {
        let (fixture, output, _) = land_while_branch_moves(branch, None);
        let land: Value = serde_json::from_slice(&output.stdout).expect("land JSON");
        let error = &land["land"]["error"];
        if owned {
            let expected = "Inconsistent merged completion authority for review 41";
            assert_eq!(error, expected, "{branch}: {land}");
        } else {
            assert!(error.is_null(), "{branch}: {land}");
        }
        assert_eq!(direct_merge_marker(&fixture).is_null(), !owned, "{branch}");
    }
}

#[cfg(unix)]
#[test]
fn test_land_direct_merge_recovery_after_changed_stack_identity() {
    for case in ["head", "target", "duplicate"] {
        let fixture = WaitingLandFixture::new();
        if case == "duplicate" {
            fixture.add_second_entry();
        }
        let recorded_head = first_stack_entry_oid(&fixture);
        fixture.release_ci();
        // A merge whose response was lost before Land could record it.
        seed_direct_merge_attempt(&fixture, &recorded_head);
        fs::write(&fixture.merged, "merged\n").unwrap();

        match case {
            "head" => {
                fs::write(fixture.repo_path.join("identity-change.txt"), "changed\n").unwrap();
                run_git(&fixture.repo_path, &["add", "identity-change.txt"]);
                run_git(&fixture.repo_path, &["commit", "--amend", "--no-edit"]);
            }
            "target" => {
                run_git(&fixture.repo_path, &["branch", "other-base", "main"]);
                edit_land_config(&fixture, |config| {
                    config["stacks"]["land-wait"]["base"] = "other-base".into();
                });
            }
            "duplicate" => edit_land_config(&fixture, |config| {
                config["stacks"]["land-wait"]["mrs"]["c-2222222"] = 41.into();
            }),
            _ => unreachable!(),
        }

        let second = direct_land_command(&fixture, false, &recorded_head)
            .output()
            .expect("rerun land");
        let text = land_output_text(&second);
        // The provider shows review 41 merged at the recorded head, so the
        // marker is resolved whatever happened locally.
        assert!(
            direct_merge_marker(&fixture).is_null(),
            "case={case}: {text}"
        );
        assert_eq!(
            direct_merge_requests(&fixture, false),
            0,
            "case={case}: the merge must not be resubmitted: {text}"
        );
        let mrs = &land_config(&fixture)["stacks"]["land-wait"]["mrs"];
        match case {
            // An amended local commit is not part of the review's identity.
            "head" => {
                assert!(second.status.success(), "case={case}: {text}");
                assert!(mrs["c-1111111"].is_null(), "case={case}: {text}");
            }
            // A stack that now targets another base, or two entries mapped
            // to the same review, still stop before the entry is completed.
            _ => {
                assert!(
                    text.contains("changed identity before merged completion")
                        || text.contains("Inconsistent merged completion authority"),
                    "case={case}: {text}"
                );
                assert_eq!(mrs["c-1111111"], 41, "case={case}: {text}");
            }
        }
    }
}

#[cfg(unix)]
#[test]
fn test_land_direct_merge_recovery_rejects_a_stale_duplicate_persisted_mapping() {
    let fixture = WaitingLandFixture::new();
    let recorded_head = first_stack_entry_oid(&fixture);
    fixture.release_ci();
    seed_direct_merge_attempt(&fixture, &recorded_head);
    fs::write(&fixture.merged, "merged\n").unwrap();
    edit_land_config(&fixture, |config| {
        config["stacks"]["land-wait"]["mrs"]["stale-dropped-entry"] = 41.into();
    });

    let recovered = direct_land_command(&fixture, false, &recorded_head)
        .output()
        .expect("recover with stale duplicate mapping");
    let text = land_output_text(&recovered);
    // The merge itself is resolved from the provider, but two mappings for
    // one review still stop the entry from being completed.
    assert!(
        text.contains("Inconsistent merged completion authority"),
        "{text}"
    );
    let config = land_config(&fixture);
    assert_eq!(config["stacks"]["land-wait"]["mrs"]["c-1111111"], 41);
    assert_eq!(
        config["stacks"]["land-wait"]["mrs"]["stale-dropped-entry"],
        41
    );
    assert_eq!(
        direct_merge_requests(&fixture, false),
        0,
        "the merge must not be resubmitted"
    );
}

#[cfg(unix)]
#[test]
fn test_land_direct_merge_recovery_after_the_stack_entry_is_gone() {
    let fixture = WaitingLandFixture::new();
    let recorded_head = first_stack_entry_oid(&fixture);
    fixture.release_ci();
    seed_direct_merge_attempt(&fixture, &recorded_head);
    fs::write(&fixture.merged, "merged\n").unwrap();
    // The user drops the merged commit locally (e.g. `git reset --hard main`).
    run_git(&fixture.repo_path, &["reset", "--hard", "main"]);

    let recovered = fixture
        .land_command(direct_land_args(false))
        .output()
        .expect("recover missing stack entry");
    let text = land_output_text(&recovered);
    // Stack membership is not part of the marker's identity: the provider
    // shows the merge, so the marker is retired and nothing is resubmitted.
    assert!(recovered.status.success(), "{text}");
    assert!(direct_merge_marker(&fixture).is_null(), "{text}");
    assert_eq!(direct_merge_requests(&fixture, false), 0, "{text}");
}

#[cfg(unix)]
#[test]
fn test_land_direct_merge_recovery_finalizes_a_proven_noop_before_retry() {
    let fixture = WaitingLandFixture::new();
    let recorded_head = first_stack_entry_oid(&fixture);
    fixture.release_ci();
    // The merge fails with an unknown outcome and was not applied.
    fs::write(&fixture.landing_request_fail, "fail\n").unwrap();
    let first = direct_land_command(&fixture, false, &recorded_head)
        .output()
        .expect("unknown merge failure");
    let text = land_output_text(&first);
    assert!(direct_merge_marker(&fixture).is_null(), "{text}");
    let record = land_operation_records(&fixture.repo_path)
        .into_iter()
        .find(|record| {
            record["args"]
                .as_array()
                .is_some_and(|args| args.iter().any(|arg| arg == "land:direct_merge"))
        })
        .expect("direct-merge operation");
    // Re-reading the provider proved the request was not applied; the
    // record stays conservatively marked as remote-touching.
    assert_eq!(record["status"], "committed", "{record}");
    assert_eq!(record["remote_effects"], serde_json::json!([]), "{record}");
    fs::remove_file(&fixture.landing_request_fail).unwrap();

    let retried = direct_land_command(&fixture, false, &recorded_head)
        .output()
        .expect("retry");
    assert!(retried.status.success(), "{}", land_output_text(&retried));
    assert_eq!(direct_merge_requests(&fixture, false), 2);
}

#[cfg(unix)]
#[test]
fn test_land_direct_merge_effect_save_failure_keeps_marker_for_restart() {
    let fixture = WaitingLandFixture::new();
    let recorded_head = first_stack_entry_oid(&fixture);
    fixture.release_ci();
    let block_record = fixture.repo_path.join("effect-save-block");
    let first = direct_land_command(&fixture, false, &recorded_head)
        .env("GG_FAKE_EFFECT_SAVE_BLOCK", &block_record)
        .output()
        .expect("run land");
    assert!(
        !first.status.success(),
        "{}",
        String::from_utf8_lossy(&first.stderr)
    );
    let marker = direct_merge_marker(&fixture);
    assert_eq!(
        marker["number"], 41,
        "the marker must survive the effect failure"
    );
    let operation_id = marker["operation_id"].as_str().unwrap().to_string();
    assert_eq!(direct_merge_requests(&fixture, false), 1);
    let blocked = fs::read_to_string(&block_record).unwrap_or_else(|_| {
        panic!(
            "effect save was never blocked: {}{}",
            String::from_utf8_lossy(&first.stdout),
            String::from_utf8_lossy(&first.stderr)
        )
    });
    // The fake records the blocked record path relative to the repository.
    fs::remove_dir(fixture.repo_path.join(blocked.trim())).expect("release effect save");

    let second = direct_land_command(&fixture, false, &recorded_head)
        .output()
        .expect("rerun land");
    assert!(
        second.status.success(),
        "{}{}",
        String::from_utf8_lossy(&second.stdout),
        String::from_utf8_lossy(&second.stderr)
    );
    assert_eq!(direct_merge_requests(&fixture, false), 1);
    assert!(direct_merge_marker(&fixture).is_null());
    let record = land_operation_records(&fixture.repo_path)
        .into_iter()
        .find(|record| record["id"] == operation_id)
        .expect("cited direct-merge operation");
    assert_eq!(record["status"], "committed", "{record}");
    assert!(!record["refs_before"].as_array().unwrap().is_empty());
    assert_eq!(record["refs_after"], record["refs_before"], "{record}");
    assert_eq!(
        record["remote_effects"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|effect| effect["kind"] == "pr_merged" && effect["number"] == 41)
            .count(),
        1,
        "{record}"
    );
}

#[cfg(unix)]
#[test]
fn test_land_direct_merge_unknown_failure_is_resolved_from_the_provider() {
    let fixture = WaitingLandFixture::new();
    let recorded_head = first_stack_entry_oid(&fixture);
    fixture.release_ci();
    // The merge request fails without a provider refusal (outcome unknown);
    // the provider still shows the review open at the recorded head.
    fs::write(&fixture.landing_request_fail, "fail\n").unwrap();
    let first = direct_land_command(&fixture, false, &recorded_head)
        .output()
        .expect("run land");
    let text = land_output_text(&first);
    assert!(text.contains("shows it was not applied"), "{text}");
    assert!(direct_merge_marker(&fixture).is_null(), "{text}");
    assert_eq!(direct_merge_requests(&fixture, false), 1, "{text}");

    // The review was then closed without merging: nothing is resubmitted.
    fs::remove_file(&fixture.landing_request_fail).unwrap();
    fixture.mark_closed();
    let second = direct_land_command(&fixture, false, &recorded_head)
        .output()
        .expect("rerun land");
    let text = land_output_text(&second);
    assert_eq!(direct_merge_requests(&fixture, false), 1, "{text}");
    assert!(direct_merge_marker(&fixture).is_null(), "{text}");
}

#[cfg(unix)]
#[test]
fn test_land_direct_merge_recovery_requires_the_recorded_target() {
    let fixture = WaitingLandFixture::new();
    let recorded_head = first_stack_entry_oid(&fixture);
    fixture.release_ci();
    let marker = serde_json::json!({
        "provider": "github",
        "number": 41,
        "url": "https://github.com/test/repo/pull/41",
        "source_branch": "testuser/land-wait--c-1111111",
        "head_sha": recorded_head,
        "target_branch": "main",
        "operation_id": "op_0000000000001_00000000000000000000000000000041"
    });
    edit_land_config(&fixture, |config| {
        config["stacks"]["land-wait"]["direct_merge_attempt"] = marker.clone();
    });
    fs::write(&fixture.merged, "merged\n").unwrap();

    // The review was merged at the recorded head, but into another target:
    // whether this attempt merged it cannot be told, so the marker stays.
    let second = direct_land_command(&fixture, false, &recorded_head)
        .env("GG_FAKE_RACE", "target")
        .env("GG_FAKE_RACE_AFTER_FULL_VIEWS", "0")
        .output()
        .expect("rerun land");
    let text = land_output_text(&second);
    assert!(!second.status.success(), "{text}");
    assert!(text.contains("gg reconcile"), "{text}");
    assert_eq!(direct_merge_marker(&fixture), marker, "{text}");
    assert_eq!(direct_merge_requests(&fixture, false), 0, "{text}");
}

#[cfg(unix)]
fn land_maintenance_records(fixture: &WaitingLandFixture, action: &str) -> Vec<Value> {
    land_operation_records(&fixture.repo_path)
        .into_iter()
        .filter(|record| {
            record["args"]
                .as_array()
                .is_some_and(|args| args.iter().any(|arg| arg == &format!("land:{action}")))
        })
        .collect()
}

#[cfg(unix)]
fn raw_operation_records(repo_path: &Path) -> Vec<(OsString, Vec<u8>)> {
    let mut records = fs::read_dir(repo_path.join(".git/gg/operations"))
        .expect("list operation records")
        .map(|entry| {
            let path = entry.expect("operation record entry").path();
            (
                path.file_name().unwrap().to_os_string(),
                fs::read(path).expect("read raw operation record"),
            )
        })
        .collect::<Vec<_>>();
    records.sort_by(|left, right| left.0.cmp(&right.0));
    records
}

#[cfg(unix)]
fn retarget_edits(fixture: &WaitingLandFixture) -> usize {
    fs::read_to_string(fixture.retarget_fail.with_extension("edits"))
        .map(|text| text.lines().count())
        .unwrap_or(0)
}

#[cfg(unix)]
fn assert_no_pending_land_records(fixture: &WaitingLandFixture) {
    let pending = land_operation_records(&fixture.repo_path)
        .into_iter()
        .filter(|record| record["status"] == "pending")
        .collect::<Vec<_>>();
    assert!(
        pending.is_empty(),
        "no Land segment may remain pending: {pending:?}"
    );
}

#[cfg(unix)]
#[test]
fn test_land_retarget_lost_response_reconciles_in_the_same_run_without_repeating() {
    let fixture = WaitingLandFixture::new();
    fixture.add_second_entry();
    fixture.release_ci();
    fs::write(fixture.retarget_fail.with_extension("track-base"), "").unwrap();
    fs::write(&fixture.retarget_fail, "applied-fail").unwrap();

    // The lost response is resolved from the provider in the same run.
    let first = fixture
        .land_command(&["land", "--json", "--admin", "--no-clean"])
        .output()
        .expect("run land");
    let first_text = String::from_utf8_lossy(&first.stdout).into_owned();
    assert!(first.status.success(), "{first_text}");
    assert_eq!(journal_entries(&fixture), [], "{first_text}");
    assert_eq!(retarget_edits(&fixture), 1);
    assert_no_pending_land_records(&fixture);

    fs::remove_file(&fixture.retarget_fail).unwrap();
    let _second = fixture
        .land_command(&["land", "--json", "--admin", "--no-clean"])
        .output()
        .expect("rerun land");
    assert!(
        land_maintenance(&fixture)
            .as_object()
            .is_none_or(serde_json::Map::is_empty),
        "the reconciled retarget must clear the maintenance entry"
    );
    assert_eq!(
        retarget_edits(&fixture),
        1,
        "an applied retarget must not be repeated"
    );
    let retargets = land_maintenance_records(&fixture, "retarget");
    assert_eq!(retargets.len(), 1, "{retargets:?}");
    assert!(
        retargets[0]["remote_effects"]
            .as_array()
            .unwrap()
            .iter()
            .any(|effect| effect["kind"] == "pr_base_updated" && effect["number"] == 42),
        "{retargets:?}"
    );
}

#[cfg(unix)]
#[test]
fn test_land_unapplied_retarget_is_retired_in_the_same_run() {
    let fixture = WaitingLandFixture::new();
    fixture.add_second_entry();
    fixture.release_ci();
    fs::write(fixture.retarget_fail.with_extension("track-base"), "").unwrap();
    fs::write(&fixture.retarget_fail, "fail").unwrap();

    // The base did not change: the failed edit is settled at once.
    let first = fixture
        .land_command(&["land", "--json", "--admin", "--no-clean"])
        .output()
        .expect("run land");
    let first: Value = serde_json::from_slice(&first.stdout).expect("land JSON");
    assert!(
        first["land"]["error"]
            .as_str()
            .is_some_and(|error| error.contains("nothing was changed")),
        "{first}"
    );
    assert_eq!(journal_entries(&fixture), []);

    fs::remove_file(&fixture.retarget_fail).unwrap();
    let second = fixture
        .land_command(&["land", "--json", "--admin", "--no-clean"])
        .output()
        .expect("rerun land");
    let text = String::from_utf8_lossy(&second.stdout).into_owned();
    assert!(
        land_maintenance(&fixture)
            .as_object()
            .is_none_or(serde_json::Map::is_empty),
        "a conclusively unapplied retarget is retired: {text}"
    );
    assert!(
        second.status.success(),
        "the conclusively unapplied retarget must be retried before completion: {text}"
    );
    assert_eq!(
        retarget_edits(&fixture),
        2,
        "failed dispatch plus completion retry must occur exactly once"
    );
}

#[cfg(unix)]
#[test]
fn test_land_crash_after_retarget_is_reconciled_on_restart() {
    let fixture = WaitingLandFixture::new();
    fixture.add_second_entry();
    fixture.release_ci();
    fs::write(fixture.retarget_fail.with_extension("track-base"), "").unwrap();
    fs::write(&fixture.retarget_fail, "hang-after-apply").unwrap();

    let mut child = fixture
        .land_command(&["land", "--json", "--admin", "--no-clean"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("start land");
    let started = fixture.retarget_fail.with_extension("started");
    let deadline = Instant::now() + Duration::from_secs(30);
    while !started.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(started.exists(), "retarget never started");
    child.kill().expect("crash land");
    let _ = child.wait();
    assert_eq!(
        journal_entries(&fixture),
        [(
            "land:retarget:land-wait:c-1111111:42".to_string(),
            "attempted".to_string()
        )],
        "the attempt must be durable before the request"
    );

    fs::remove_file(&fixture.retarget_fail).unwrap();
    let _second = fixture
        .land_command(&["land", "--json", "--admin", "--no-clean"])
        .output()
        .expect("rerun land");
    assert!(land_maintenance(&fixture)
        .as_object()
        .is_none_or(serde_json::Map::is_empty));
    assert_eq!(journal_entries(&fixture), []);
    assert_eq!(
        retarget_edits(&fixture),
        1,
        "the crashed retarget must not repeat"
    );
    let retargets = land_maintenance_records(&fixture, "retarget");
    assert_eq!(retargets[0]["status"], "committed", "{retargets:?}");
}

#[cfg(unix)]
#[test]
fn test_land_push_lost_response_reconciles_in_the_same_run_without_repeating() {
    let fixture = WaitingLandFixture::new();
    fixture.add_second_entry();
    fixture.release_ci();
    fixture.fail_downstream_push_after_apply();

    // The remote holds the pushed commit: the same run settles it.
    let first = fixture
        .land_command(&["land", "--all", "--jsonl", "--admin", "--no-clean"])
        .output()
        .expect("run land");
    let first_text = String::from_utf8_lossy(&first.stdout).into_owned();
    assert!(first.status.success(), "{first_text}");
    assert_eq!(
        journal_entries(&fixture),
        [],
        "{first_text}\npushes={:?}",
        fs::read_to_string(fixture.repo_path.join("fake-bin-land-wait/pushes"))
    );
    assert_no_pending_land_records(&fixture);

    fixture.restore_downstream_push();
    let _second = fixture
        .land_command(&["land", "--all", "--jsonl", "--admin", "--no-clean"])
        .output()
        .expect("rerun land");
    assert!(land_maintenance(&fixture)
        .as_object()
        .is_none_or(serde_json::Map::is_empty));
    let pushes =
        fs::read_to_string(fixture.repo_path.join("fake-bin-land-wait/pushes")).unwrap_or_default();
    assert_eq!(
        pushes.lines().count(),
        1,
        "the applied push must be reconciled, not repeated: {pushes}"
    );
    let push_records = land_maintenance_records(&fixture, "push");
    assert!(
        push_records.iter().any(|record| record["remote_effects"]
            .as_array()
            .unwrap()
            .iter()
            .any(|effect| effect["kind"] == "pushed")),
        "{push_records:?}"
    );
}

#[cfg(unix)]
#[test]
fn test_land_human_broken_pipe_after_merge_leaves_no_pending_segment() {
    let fixture = WaitingLandFixture::new();
    fixture.add_second_entry();
    fixture.release_ci();
    fs::write(&fixture.landing_request_fail, "block-success").unwrap();

    let mut child = fixture
        .land_command(&["land", "--all", "--admin", "--no-clean"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("start land");
    let started = fixture.landing_request_fail.with_extension("started");
    let deadline = Instant::now() + Duration::from_secs(30);
    while !started.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(started.exists(), "merge never started");
    // Close stdout while the merge request is in flight, so the first
    // post-merge progress line hits a broken pipe.
    drop(child.stdout.take());
    fs::write(fixture.landing_request_fail.with_extension("release"), "").unwrap();
    let output = child.wait_with_output().expect("wait for land");
    assert!(
        !output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    assert_no_pending_land_records(&fixture);
    let merged = land_operation_records(&fixture.repo_path)
        .into_iter()
        .filter(|record| {
            record["remote_effects"]
                .as_array()
                .is_some_and(|effects| effects.iter().any(|e| e["kind"] == "pr_merged"))
        })
        .collect::<Vec<_>>();
    assert_eq!(merged.len(), 1, "{merged:?}");
    assert_eq!(merged[0]["status"], "committed", "{merged:?}");
    assert_eq!(
        retarget_edits(&fixture),
        0,
        "no retarget may be sent after the output failed"
    );
}

#[cfg(unix)]
#[test]
fn test_land_never_overwrites_a_concurrent_downstream_push() {
    let fixture = WaitingLandFixture::new();
    fixture.add_second_entry();
    fixture.release_ci();
    fixture.foreign_push_before_downstream_rebase();

    let output = fixture
        .land_command(&["land", "--all", "--jsonl", "--admin", "--no-clean"])
        .output()
        .expect("run land");
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let bin = fixture.repo_path.join("fake-bin-land-wait");
    let foreign = fs::read_to_string(bin.join("foreign-oid")).expect("foreign push happened");
    let remote = run_git(
        &fixture.repo_path,
        &[
            "ls-remote",
            "origin",
            "refs/heads/testuser/land-wait--c-2222222",
        ],
    )
    .1;
    assert!(
        remote.starts_with(foreign.trim()),
        "the concurrent push must survive: remote={remote} stdout={stdout}"
    );
    assert!(
        fs::read_to_string(bin.join("pushes"))
            .unwrap_or_default()
            .is_empty(),
        "no force-push may be attempted over an unexpected tip: {stdout}"
    );
    assert!(stdout.contains("Refusing to force-push"), "{stdout}");
    assert_no_pending_land_records(&fixture);
}

#[cfg(unix)]
#[test]
fn test_land_refuses_downstream_rebase_with_uncommitted_tracked_changes() {
    const BRANCH: &str = "testuser/land-wait--c-2222222";
    const ARGS: [&str; 6] = ["land", "--until", "1", "--json", "--admin", "--no-clean"];
    for staged in [false, true] {
        let fixture = WaitingLandFixture::new();
        fixture.add_second_entry();
        fixture.release_ci();
        let bin = fixture.repo_path.join("fake-bin-land-wait");
        let shim = bin.join("git");
        fs::write(
            &shim,
            "#!/bin/sh\nif [ \"$1\" = rebase ]; then echo \"$*\" >> \"$(dirname \"$0\")/rebases\"; fi\nexec /usr/bin/git \"$@\"\n",
        )
        .unwrap();
        fs::set_permissions(&shim, fs::Permissions::from_mode(0o755)).unwrap();
        let repo = &fixture.repo_path;
        let tracked = repo.join("land.txt");
        fs::write(&tracked, "PRECIOUS uncommitted edit\n").unwrap();
        if staged {
            run_git(repo, &["add", "land.txt"]);
        }
        let observe = || {
            (
                fs::read(&tracked).unwrap(),
                run_git(
                    repo,
                    &["status", "--porcelain=v1", "-z", "--untracked-files=no"],
                )
                .1,
                run_git(repo, &["diff", "--cached"]).1,
                run_git(repo, &["symbolic-ref", "-q", "HEAD"]).1,
            )
        };
        let before = observe();
        let downstream_before = run_git(repo, &["rev-parse", BRANCH]).1;

        let output = fixture.land_command(&ARGS).output().unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
        assert_eq!(
            observe(),
            before,
            "staged={staged}: dirty checkout changed: {stdout}"
        );
        assert!(
            !bin.join("rebases").exists(),
            "staged={staged}: rebase dispatched"
        );
        assert!(output.status.success(), "staged={staged}: {stdout}");
        let land: Value = serde_json::from_str(&stdout).unwrap();
        assert!(
            land["land"]["error"]
                .as_str()
                .is_some_and(|error| error.contains("uncommitted changes")),
            "staged={staged}: {stdout}"
        );
        assert_eq!(land["land"]["landed"][0]["action"], "merged", "{stdout}");
        assert_eq!(run_git(repo, &["rev-parse", BRANCH]).1, downstream_before);

        run_git(repo, &["stash"]);
        let rerun = fixture.land_command(&ARGS).output().unwrap();
        let rerun_stdout = String::from_utf8_lossy(&rerun.stdout).into_owned();
        assert!(run_git(repo, &["stash", "pop"]).0, "staged={staged}");
        assert!(rerun.status.success(), "staged={staged}: {rerun_stdout}");
        assert_eq!(fs::read(&tracked).unwrap(), before.0, "staged={staged}");
        let rebased = run_git(repo, &["rev-parse", BRANCH]).1;
        assert_ne!(
            rebased, downstream_before,
            "staged={staged}: {rerun_stdout}"
        );
        let remote = run_git(repo, &["ls-remote", "origin", BRANCH]).1;
        assert!(
            remote.starts_with(rebased.trim()),
            "staged={staged}: {remote}"
        );
        assert!(
            land_maintenance(&fixture)["c-1111111"].is_null(),
            "staged={staged}"
        );
    }
}

#[cfg(unix)]
const UNDO_LAND_BRANCH: &str = "testuser/land-wait--c-2222222";

/// Lands the first of two entries, so Land rebases and pushes the second in a
/// local `touched_remote=false` segment. Returns the rebased OID.
#[cfg(unix)]
fn land_first_of_two_entries() -> (WaitingLandFixture, String) {
    let fixture = WaitingLandFixture::new();
    fixture.add_second_entry();
    fixture.release_ci();
    let args = ["land", "--until", "1", "--json", "--admin", "--no-clean"];
    let output = fixture.land_command(&args).output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    assert!(output.status.success(), "{stdout}");
    let rebased = run_git(&fixture.repo_path, &["rev-parse", UNDO_LAND_BRANCH]).1;
    let remote = run_git(
        &fixture.repo_path,
        &["ls-remote", "origin", UNDO_LAND_BRANCH],
    )
    .1;
    assert!(remote.starts_with(rebased.trim()), "{remote}\n{stdout}");
    let local = land_maintenance_records(&fixture, "local_rebase");
    assert_eq!(local.len(), 1, "{stdout}");
    assert_eq!(local[0]["touched_remote"], false, "{}", local[0]);
    (fixture, rebased)
}

#[cfg(unix)]
#[test]
fn test_plain_undo_skips_land_segments_after_multi_entry_land() {
    let (fixture, rebased) = land_first_of_two_entries();
    let undo = fixture.land_command(&["undo", "--json"]).output().unwrap();
    let text = String::from_utf8_lossy(&undo.stdout).into_owned();
    let branch = run_git(&fixture.repo_path, &["rev-parse", UNDO_LAND_BRANCH]).1;
    assert_eq!(branch, rebased, "undo reverted the Land rebase: {text}");
    assert_eq!(undo.status.code(), Some(1), "{text}");
    let json: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(
        json["error"], "Operation '<none>' is not undoable: no undoable operation in the log",
        "{text}"
    );
}

#[cfg(unix)]
#[test]
fn test_undo_by_id_refuses_land_local_rebase_segment() {
    let (fixture, rebased) = land_first_of_two_entries();
    let record = &land_maintenance_records(&fixture, "local_rebase")[0];
    let id = record["id"].as_str().unwrap();
    let undo = fixture
        .land_command(&["undo", id, "--json"])
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&undo.stdout).into_owned();
    let branch = run_git(&fixture.repo_path, &["rev-parse", UNDO_LAND_BRANCH]).1;
    assert_eq!(branch, rebased, "undo reverted the Land rebase: {text}");
    assert!(!undo.status.success(), "{text}");
    let json: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(json["status"], "refused", "{text}");
    assert_eq!(json["refusal"]["reason"], "remote", "{text}");
    assert_eq!(json["refusal"]["target"]["id"], id, "{text}");
}

#[cfg(unix)]
#[test]
fn test_undo_list_reports_land_records_not_undoable() {
    let (fixture, _) = land_first_of_two_entries();
    let list = fixture
        .land_command(&["undo", "--list", "--json"])
        .output()
        .unwrap();
    let json: Value = serde_json::from_slice(&list.stdout).unwrap();
    let lands = json["operations"].as_array().unwrap().iter();
    let lands = lands.filter(|op| op["kind"] == "land").collect::<Vec<_>>();
    // One row per command: the local rebase segment is a checkpoint of the
    // remote-touching Land invocation, not a row of its own.
    assert_eq!(lands.len(), 1, "{json}");
    assert_eq!(lands[0]["touched_remote"], true, "{json}");
    assert!(lands.iter().all(|op| op["is_undoable"] == false), "{json}");

    let list = fixture.land_command(&["undo", "--list"]).output().unwrap();
    let text = String::from_utf8_lossy(&list.stdout).into_owned();
    let land_rows = text.lines().filter(|line| line.contains("  land  "));
    assert_eq!(land_rows.clone().count(), lands.len(), "{text}");
    assert!(
        land_rows.clone().all(|row| !row.contains(" yes ")),
        "{text}"
    );
}

#[cfg(unix)]
#[test]
fn test_land_merge_rejected_leaves_no_attempt_and_land_after_amend_sync_works() {
    let fixture = WaitingLandFixture::new();
    let recorded_head = first_stack_entry_oid(&fixture);
    fixture.release_ci();
    fs::write(&fixture.landing_request_fail, "rejected\n").unwrap();

    let first = direct_land_command(&fixture, false, &recorded_head)
        .output()
        .expect("run land");
    let first_text = format!(
        "{}{}",
        String::from_utf8_lossy(&first.stdout),
        String::from_utf8_lossy(&first.stderr)
    );
    // `land --json` reports a per-entry error, as for any other refusal.
    let first_json: Value = serde_json::from_slice(&first.stdout).expect("land json");
    assert_eq!(
        first_json["land"]["landed"][0]["action"], "error",
        "{first_text}"
    );
    assert!(
        first_json["land"]["error"]
            .as_str()
            .is_some_and(|error| error.contains("rejected by the provider")),
        "{first_text}"
    );
    assert!(
        !first_text.contains("uncertain"),
        "a rejection is not an uncertain outcome: {first_text}"
    );
    assert!(direct_merge_marker(&fixture).is_null(), "{first_text}");
    assert_eq!(direct_merge_requests(&fixture, false), 1);

    // Fix the cause: amend the entry and publish it, as `gg sc` + `gg sync` would.
    fs::remove_file(&fixture.landing_request_fail).unwrap();
    fs::write(fixture.repo_path.join("land.txt"), "land amended\n").unwrap();
    run_git(&fixture.repo_path, &["add", "land.txt"]);
    run_git(&fixture.repo_path, &["commit", "--amend", "--no-edit"]);
    let amended_head = first_stack_entry_oid(&fixture);
    assert_ne!(amended_head, recorded_head);
    run_git(
        &fixture.repo_path,
        &[
            "push",
            "-f",
            "origin",
            "HEAD:refs/heads/testuser/land-wait--c-1111111",
        ],
    );

    let second = direct_land_command(&fixture, false, &amended_head)
        .output()
        .expect("rerun land");
    let second_text = format!(
        "{}{}",
        String::from_utf8_lossy(&second.stdout),
        String::from_utf8_lossy(&second.stderr)
    );
    assert!(second.status.success(), "{second_text}");
    assert_eq!(direct_merge_requests(&fixture, false), 2, "{second_text}");
    assert!(direct_merge_marker(&fixture).is_null(), "{second_text}");
}

/// A merge-train or auto-merge queue request leaves no journal entry once
/// GitLab answers it, whether it queued the MR or refused it, and its
/// segment is committed as remote-touching either way.
#[cfg(unix)]
#[test]
fn test_land_gitlab_queue_entry_is_removed_on_success_and_rejection() {
    for case in [
        QueueActionCase::InitialMergeTrain,
        QueueActionCase::AutoMerge,
    ] {
        for rejected in [false, true] {
            let label = format!("{case:?} rejected={rejected}");
            let fixture = case.fixture();
            fixture.release_ci();
            if rejected {
                fs::write(&fixture.landing_request_fail, "rejected\n").unwrap();
            }
            let output = fixture
                .land_command(case.args())
                .output()
                .expect("run land");
            let text = land_output_text(&output);
            assert!(output.status.success(), "{label}: {text}");
            let payload: Value = serde_json::from_slice(&output.stdout).expect("land json");
            let landed = &payload["land"]["landed"][0];
            if rejected {
                assert_eq!(landed["action"], "error", "{label}: {text}");
                assert!(
                    landed["error"]
                        .as_str()
                        .is_some_and(|error| error.contains("rejected by the provider")),
                    "{label}: {text}"
                );
                assert!(!fixture.queued.exists(), "{label}: {text}");
            } else {
                assert_eq!(landed["action"], "queued", "{label}: {text}");
                assert!(fixture.queued.exists(), "{label}: {text}");
            }

            let config: Value = serde_json::from_slice(
                &fs::read(fixture.repo_path.join(".git/gg/config.json")).expect("read config"),
            )
            .expect("parse config");
            let journal = config
                .get("pending_remote_changes")
                .cloned()
                .unwrap_or(Value::Null);
            assert!(
                journal.as_array().is_none_or(|changes| changes.is_empty()),
                "{label}: {journal}"
            );
            assert_eq!(config["schema_version"], 2, "{label}");
            assert!(queue_marker(&fixture.repo_path, case).is_null(), "{label}");

            let records = land_operation_records(&fixture.repo_path);
            let action = match case {
                QueueActionCase::InitialMergeTrain => "gitlab:queue_merge_train",
                QueueActionCase::AutoMerge => "gitlab:queue_auto_merge",
            };
            let record = records
                .iter()
                .find(|record| {
                    record["args"]
                        .as_array()
                        .is_some_and(|args| args.iter().any(|arg| arg == action))
                })
                .expect("queue operation record");
            assert_eq!(record["status"], "committed", "{label}: {record}");
            assert_eq!(record["touched_remote"], true, "{label}: {record}");
            assert_eq!(record["remote_effects"], serde_json::json!([]), "{label}");
        }
    }
}

#[cfg(unix)]
#[test]
fn test_land_gitlab_train_request_rejected_then_rerun_queues() {
    let fixture = WaitingLandFixture::new();
    fixture.use_gitlab_provider();
    fixture.enable_gitlab_merge_trains();
    fixture.release_ci();
    fs::write(&fixture.landing_request_fail, "rejected\n").unwrap();
    let train_marker = |fixture: &WaitingLandFixture| {
        let config: Value = serde_json::from_slice(
            &fs::read(fixture.repo_path.join(".git/gg/config.json")).expect("read config"),
        )
        .expect("parse config");
        crate::helpers::gitlab_merge_train_queue_attempt(&config, "land-wait")
    };

    let first = fixture
        .land_command(&["land", "--json", "--no-clean"])
        .output()
        .expect("run land");
    let first_text = format!(
        "{}{}",
        String::from_utf8_lossy(&first.stdout),
        String::from_utf8_lossy(&first.stderr)
    );
    // `land --json` reports a per-entry error, as for any other refusal.
    let first_json: Value = serde_json::from_slice(&first.stdout).expect("land json");
    assert_eq!(
        first_json["land"]["landed"][0]["action"], "error",
        "{first_text}"
    );
    assert!(
        first_json["land"]["error"]
            .as_str()
            .is_some_and(|error| error.contains("rejected by the provider")),
        "{first_text}"
    );
    assert!(train_marker(&fixture).is_null(), "{first_text}");
    assert!(!fixture.queued.exists(), "{first_text}");

    fs::remove_file(&fixture.landing_request_fail).unwrap();
    let second = fixture
        .land_command(&["land", "--json", "--no-clean"])
        .output()
        .expect("rerun land");
    let second_text = format!(
        "{}{}",
        String::from_utf8_lossy(&second.stdout),
        String::from_utf8_lossy(&second.stderr)
    );
    assert!(second.status.success(), "{second_text}");
    assert!(
        fixture.queued.exists(),
        "the rerun must queue the MR: {second_text}"
    );
    assert!(train_marker(&fixture).is_null(), "{second_text}");
}

#[cfg(unix)]
fn land_output_text(output: &std::process::Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

#[cfg(unix)]
fn edit_land_config(fixture: &WaitingLandFixture, edit: impl FnOnce(&mut Value)) {
    let config_path = fixture.repo_path.join(".git/gg/config.json");
    let mut config: Value =
        serde_json::from_slice(&fs::read(&config_path).expect("read config")).expect("parse");
    edit(&mut config);
    fs::write(
        &config_path,
        serde_json::to_vec_pretty(&config).expect("serialize config"),
    )
    .expect("write config");
}

#[cfg(unix)]
fn land_config(fixture: &WaitingLandFixture) -> Value {
    serde_json::from_slice(
        &fs::read(fixture.repo_path.join(".git/gg/config.json")).expect("read config"),
    )
    .expect("parse config")
}

/// A commit added to the PR branch on the forge ("Apply suggestion") moves the
/// forge head away from the local entry branch. Land validates and merges the
/// forge head; finishing the merged entry must not compare it with the local tip.
#[cfg(unix)]
#[test]
fn test_land_forge_head_extra_commit_completes_after_merge() {
    let fixture = WaitingLandFixture::new();
    fixture.release_ci();
    let local_head = first_stack_entry_oid(&fixture);
    let (_, tree) = run_git(&fixture.repo_path, &["rev-parse", "HEAD^{tree}"]);
    let (_, forge_head) = run_git(
        &fixture.repo_path,
        &[
            "commit-tree",
            tree.trim(),
            "-p",
            &local_head,
            "-m",
            "Apply suggestion",
        ],
    );
    let forge_head = forge_head.trim().to_string();
    assert_ne!(forge_head, local_head);

    let first = direct_land_command(&fixture, false, &forge_head)
        .output()
        .expect("run land");
    let first_text = land_output_text(&first);
    assert!(first.status.success(), "{first_text}");
    assert_eq!(direct_merge_requests(&fixture, false), 1, "{first_text}");
    let json: Value = serde_json::from_slice(&first.stdout).expect("land json");
    assert!(json["land"]["error"].is_null(), "{first_text}");
    assert_eq!(
        json["land"]["landed"][0]["action"], "merged",
        "{first_text}"
    );
    let config = land_config(&fixture);
    assert!(
        crate::helpers::direct_merge_attempt(&config, "land-wait").is_null(),
        "{config}"
    );
    assert!(
        config["stacks"]["land-wait"]["mrs"]["c-1111111"].is_null(),
        "the merged mapping must be retired: {config}"
    );

    let rerun = direct_land_command(&fixture, false, &forge_head)
        .output()
        .expect("rerun land");
    let rerun_text = land_output_text(&rerun);
    assert!(rerun.status.success(), "{rerun_text}");
    assert_eq!(
        direct_merge_requests(&fixture, false),
        1,
        "a rerun must not send another merge: {rerun_text}"
    );
}

/// #606: a land that stopped after rebasing the downstream branch locally must
/// recover even when an unrelated gg-owned branch moved in the meantime.
#[cfg(unix)]
#[test]
fn test_land_recovery_ignores_unrelated_branch_move() {
    let fixture = WaitingLandFixture::new();
    fixture.add_second_entry();
    fixture.release_ci();
    let (_, pre_rebase) = run_git(
        &fixture.repo_path,
        &["rev-parse", "testuser/land-wait--c-2222222"],
    );
    // Someone publishes a commit on the downstream branch while Land rebases
    // it, so Land stops after the local rebase and before its force-push.
    fixture.foreign_push_before_downstream_rebase();

    let first = fixture
        .land_command(&["land", "--all", "--json", "--admin", "--no-clean"])
        .output()
        .expect("run land");
    let first_text = land_output_text(&first);
    assert!(
        first_text.contains("Refusing to force-push"),
        "{first_text}"
    );
    let maintenance = land_maintenance(&fixture);
    assert_eq!(
        maintenance["c-1111111"]["local_rebases"]["testuser/land-wait--c-2222222"]["state"],
        "completed",
        "the first land must stop after the local downstream rebase: {first_text}"
    );
    assert!(
        maintenance["c-1111111"]["pushes"].is_null(),
        "no push may be armed: {maintenance}"
    );
    // The foreign commit is withdrawn again.
    run_git(
        &fixture.repo_path,
        &[
            "push",
            "-q",
            "-f",
            "origin",
            &format!(
                "{}:refs/heads/testuser/land-wait--c-2222222",
                pre_rebase.trim()
            ),
        ],
    );

    // An unrelated gg-owned branch (another worktree's) moves before the rerun.
    fs::write(fixture.other_worktree.join("unrelated.txt"), "unrelated\n").unwrap();
    run_git(&fixture.other_worktree, &["add", "unrelated.txt"]);
    run_git(&fixture.other_worktree, &["commit", "-m", "Unrelated work"]);

    fixture.restore_downstream_push();
    let rerun = fixture
        .land_command(&["land", "--all", "--json", "--admin", "--no-clean"])
        .output()
        .expect("rerun land");
    let rerun_text = land_output_text(&rerun);
    assert!(
        !rerun_text.contains("unresolved") && !rerun_text.contains("Inconsistent"),
        "an unrelated branch move must not block recovery: {rerun_text}"
    );
    assert!(rerun.status.success(), "{rerun_text}");
    let rerun_json: Value = serde_json::from_slice(&rerun.stdout).expect("land json");
    assert!(rerun_json["land"]["error"].is_null(), "{rerun_text}");
    let (_, remote_second) = run_git(
        &fixture.repo_path,
        &["rev-parse", "origin/testuser/land-wait--c-2222222"],
    );
    let (_, local_second) = run_git(
        &fixture.repo_path,
        &["rev-parse", "testuser/land-wait--c-2222222"],
    );
    run_git(&fixture.repo_path, &["fetch", "-q", "origin"]);
    let (_, fetched_second) = run_git(
        &fixture.repo_path,
        &["rev-parse", "origin/testuser/land-wait--c-2222222"],
    );
    assert_eq!(
        fetched_second.trim(),
        local_second.trim(),
        "the rebased downstream branch must be pushed (was {})",
        remote_second.trim()
    );
    assert!(
        land_maintenance(&fixture)["c-1111111"].is_null(),
        "{rerun_text}"
    );
}

/// Review Focus 2: an unresolvable marker blocks only the stack that owns it.
#[cfg(unix)]
#[test]
fn test_land_pending_marker_on_other_stack_does_not_block() {
    let fixture = WaitingLandFixture::new();
    fixture.release_ci();
    let marker = serde_json::json!({
        "provider": "github",
        "number": 99,
        "url": "https://github.com/test/repo/pull/99",
        "source_branch": "testuser/other--c-9999999",
        "head_sha": "9999999999999999999999999999999999999999",
        "target_branch": "main",
        "operation_id": "op_0000000000001_00000000000000000000000000000099"
    });
    edit_land_config(&fixture, |config| {
        config["stacks"]["other"] = serde_json::json!({
            "base": "main",
            "mrs": {"c-9999999": 99},
            "direct_merge_attempt": marker.clone(),
        });
    });

    let output = direct_land_command(&fixture, false, &first_stack_entry_oid(&fixture))
        .output()
        .expect("run land");
    let text = land_output_text(&output);
    assert!(output.status.success(), "{text}");
    assert_eq!(direct_merge_requests(&fixture, false), 1, "{text}");
    assert_eq!(
        crate::helpers::direct_merge_attempt(&land_config(&fixture), "other"),
        marker,
        "another stack's marker must be left alone"
    );
}

/// Review Focus 2: when the forge cannot be read, the marker is kept and the
/// error names `gg reconcile` as the way out.
#[cfg(unix)]
#[test]
fn test_land_undetermined_names_reconcile() {
    let fixture = WaitingLandFixture::new();
    fixture.release_ci();
    let head = first_stack_entry_oid(&fixture);
    let marker = serde_json::json!({
        "provider": "github",
        "number": 41,
        "url": "https://github.com/test/repo/pull/41",
        "source_branch": "testuser/land-wait--c-1111111",
        "head_sha": head,
        "target_branch": "main",
        "operation_id": "op_0000000000001_00000000000000000000000000000041"
    });
    edit_land_config(&fixture, |config| {
        config["stacks"]["land-wait"]["direct_merge_attempt"] = marker.clone();
    });
    // Every `gh pr view` fails, as when the forge is unreachable.
    fs::write(&fixture.clean_provider_fail, "0\n").unwrap();

    let output = fixture
        .land_command(&["land", "--admin", "--no-clean"])
        .env("GG_FAKE_DIRECT_HEAD_SHA", &head)
        .output()
        .expect("run land");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{}", land_output_text(&output));
    assert!(stderr.contains("gg reconcile"), "{stderr}");
    assert_eq!(direct_merge_requests(&fixture, false), 0, "{stderr}");
    assert_eq!(direct_merge_marker(&fixture), marker, "{stderr}");
}

/// Following the way out the error names: `gg reconcile --discard-pending`
/// abandons the undetermined marker without touching the forge, and the next
/// `gg land` proceeds.
#[cfg(unix)]
#[test]
fn test_land_proceeds_after_reconcile_discards_undetermined_marker() {
    let fixture = WaitingLandFixture::new();
    fixture.release_ci();
    let head = first_stack_entry_oid(&fixture);
    seed_direct_merge_attempt(&fixture, &head);
    fs::write(&fixture.clean_provider_fail, "0\n").unwrap();

    let blocked = fixture
        .land_command(&["land", "--admin", "--no-clean"])
        .env("GG_FAKE_DIRECT_HEAD_SHA", &head)
        .output()
        .expect("run land");
    assert!(!blocked.status.success(), "{}", land_output_text(&blocked));

    let discard = fixture
        .land_command(&["reconcile", "--discard-pending", "--yes"])
        .output()
        .expect("run reconcile");
    let text = land_output_text(&discard);
    assert!(discard.status.success(), "{text}");
    assert!(text.contains("direct merge of #41"), "{text}");
    assert!(text.contains("may already be merged"), "{text}");
    assert!(direct_merge_marker(&fixture).is_null(), "{text}");
    assert_eq!(direct_merge_requests(&fixture, false), 0, "{text}");

    fs::remove_file(&fixture.clean_provider_fail).unwrap();
    let land = direct_land_command(&fixture, false, &head)
        .output()
        .expect("run land");
    let text = land_output_text(&land);
    assert!(land.status.success(), "{text}");
    assert_eq!(direct_merge_requests(&fixture, false), 1, "{text}");
}

/// `gg reconcile` retires a direct-merge marker the provider shows completed;
/// the next `gg land` finishes the merged entry from forge state alone and
/// lands the rest without resubmitting the merge.
#[cfg(unix)]
#[test]
fn test_land_after_reconcile_retires_completed_direct_merge() {
    let fixture = WaitingLandFixture::new();
    fixture.add_second_entry();
    let head = first_stack_entry_oid(&fixture);
    fixture.release_ci();
    seed_direct_merge_attempt(&fixture, &head);
    fs::write(&fixture.merged, "merged\n").unwrap();

    let reconcile = fixture
        .land_command(&["reconcile", "--json"])
        .env("GG_FAKE_DIRECT_HEAD_SHA", &head)
        .output()
        .expect("run reconcile");
    let text = land_output_text(&reconcile);
    assert!(reconcile.status.success(), "{text}");
    let json: Value = serde_json::from_slice(&reconcile.stdout).expect("reconcile json");
    assert_eq!(json["markers"][0]["resolution"], "completed", "{text}");
    assert!(direct_merge_marker(&fixture).is_null(), "{text}");

    let land = direct_land_command(&fixture, false, &head)
        .arg("--all")
        .output()
        .expect("run land");
    let text = land_output_text(&land);
    assert!(land.status.success(), "{text}");
    assert_eq!(
        direct_merge_requests_for(&fixture, false, 41),
        0,
        "the completed merge must not be resubmitted: {text}"
    );
    assert_eq!(
        direct_merge_requests(&fixture, false),
        1,
        "land must continue with review 42: {text}"
    );
    assert!(
        land_config(&fixture)["stacks"]["land-wait"]["mrs"]["c-1111111"].is_null(),
        "the merged entry must be completed: {text}"
    );
}

/// Seed a direct-merge attempt marker for review 41 at `head`, as a Land that
/// was killed after sending the merge leaves it. No operation record exists.
#[cfg(unix)]
fn seed_direct_merge_attempt(fixture: &WaitingLandFixture, head: &str) -> Value {
    let marker = serde_json::json!({
        "provider": "github",
        "number": 41,
        "url": "https://github.com/test/repo/pull/41",
        "source_branch": "testuser/land-wait--c-1111111",
        "head_sha": head,
        "target_branch": "main",
        "operation_id": "op_0000000000001_00000000000000000000000000000041"
    });
    edit_land_config(fixture, |config| {
        config["stacks"]["land-wait"]["direct_merge_attempt"] = marker.clone();
    });
    marker
}

/// A land that stopped after rebasing the downstream branch locally, after
/// which the user rewrote and republished that branch (amend + sync): the
/// completed local rebase is stale and must not block later lands.
#[cfg(unix)]
#[test]
fn test_land_recovery_after_downstream_branch_rewritten_by_user() {
    const BRANCH: &str = "testuser/land-wait--c-2222222";
    let fixture = WaitingLandFixture::new();
    fixture.add_second_entry();
    fixture.release_ci();
    let (_, pre_rebase) = run_git(&fixture.repo_path, &["rev-parse", BRANCH]);
    fixture.foreign_push_before_downstream_rebase();
    let first = fixture
        .land_command(&["land", "--all", "--json", "--admin", "--no-clean"])
        .output()
        .expect("run land");
    let first_text = land_output_text(&first);
    assert_eq!(
        land_maintenance(&fixture)["c-1111111"]["local_rebases"][BRANCH]["state"],
        "completed",
        "{first_text}"
    );
    fixture.restore_downstream_push();

    // The user rewrites the downstream entry on top of main and publishes it,
    // as `gg sc` + `gg sync` would.
    let (_, tree) = run_git(
        &fixture.repo_path,
        &["rev-parse", &format!("{BRANCH}^{{tree}}")],
    );
    let (_, main) = run_git(&fixture.repo_path, &["rev-parse", "origin/main"]);
    let (_, rewritten) = run_git(
        &fixture.repo_path,
        &[
            "commit-tree",
            tree.trim(),
            "-p",
            main.trim(),
            "-m",
            "Second entry (amended)\n\nGG-ID: c-2222222",
        ],
    );
    let rewritten = rewritten.trim().to_string();
    assert_ne!(rewritten, pre_rebase.trim());
    run_git(&fixture.repo_path, &["branch", "-f", BRANCH, &rewritten]);
    run_git(
        &fixture.repo_path,
        &[
            "push",
            "-q",
            "-f",
            "origin",
            &format!("{rewritten}:refs/heads/{BRANCH}"),
        ],
    );

    let rerun = fixture
        .land_command(&["land", "--all", "--json", "--admin", "--no-clean"])
        .output()
        .expect("rerun land");
    let rerun_text = land_output_text(&rerun);
    let json: Value = serde_json::from_slice(&rerun.stdout).expect("land json");
    assert!(
        json["land"]["error"].is_null(),
        "a stale completed rebase must not block land: {rerun_text}"
    );
    assert!(rerun.status.success(), "{rerun_text}");
    assert_eq!(
        direct_merge_requests_for(&fixture, false, 42),
        1,
        "the rewritten entry must land: {rerun_text}"
    );
}

/// A land killed during the local downstream rebase leaves an attempted
/// local-rebase step; the rerun resolves it from the branch and finishes.
#[cfg(unix)]
#[test]
fn test_land_rerun_after_crash_during_downstream_rebase_completes() {
    const BRANCH: &str = "testuser/land-wait--c-2222222";
    let fixture = WaitingLandFixture::new();
    fixture.add_second_entry();
    fixture.release_ci();
    fixture.crash_before_downstream_rebase();
    assert_eq!(
        land_maintenance(&fixture)["c-1111111"]["local_rebases"][BRANCH]["state"],
        "attempted"
    );

    let rerun = fixture
        .land_command(&["land", "--all", "--json", "--admin", "--no-clean"])
        .output()
        .expect("rerun land");
    let text = land_output_text(&rerun);
    assert!(rerun.status.success(), "{text}");
    let json: Value = serde_json::from_slice(&rerun.stdout).expect("land json");
    assert!(json["land"]["error"].is_null(), "{text}");
    assert_eq!(direct_merge_requests_for(&fixture, false, 41), 1, "{text}");
    assert_eq!(direct_merge_requests_for(&fixture, false, 42), 1, "{text}");
    assert!(
        land_maintenance(&fixture)
            .as_object()
            .is_none_or(serde_json::Map::is_empty),
        "{text}"
    );
}

/// A synced four-entry stack `feat` served by the stateful fake `gh` shared with the
/// differential harness (`tests/differential/fake/gh`).
#[cfg(unix)]
struct SharedForgeStack {
    _temp: tempfile::TempDir,
    repo: std::path::PathBuf,
    remote: std::path::PathBuf,
    state: std::path::PathBuf,
    path: OsString,
}

#[cfg(unix)]
impl SharedForgeStack {
    fn synced() -> Self {
        Self::synced_entries(&["a", "b", "c", "d"])
    }

    /// A synced stack with one commit (and review) per name.
    fn synced_entries(names: &[&str]) -> Self {
        Self::synced_with(names, false)
    }

    /// [`SharedForgeStack::synced_entries`] in a GitHub native stack: GitHub
    /// refuses `gh pr merge` and merges only through the asynchronous merge
    /// endpoint, holding each request pending for `pending_reads` status reads.
    fn synced_native_entries(names: &[&str], pending_reads: u64) -> Self {
        Self::synced_with(names, true).with_settings(serde_json::json!({
            "native_stacks": true,
            "merge_async_pending_reads": pending_reads,
        }))
    }

    fn with_settings(self, settings: Value) -> Self {
        fs::write(
            self.state.join("settings.json"),
            serde_json::to_vec_pretty(&settings).unwrap(),
        )
        .unwrap();
        self
    }

    fn synced_with(names: &[&str], native: bool) -> Self {
        let (temp, repo, remote) = create_test_repo_with_remote();
        let state = temp.path().join("forge-state");
        let bin = temp.path().join("forge-bin");
        fs::create_dir_all(&state).unwrap();
        fs::create_dir_all(&bin).unwrap();
        std::os::unix::fs::symlink(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/differential/fake/gh"),
            bin.join("gh"),
        )
        .unwrap();
        let mut path = OsString::from(bin.as_os_str());
        path.push(":");
        path.push(std::env::var_os("PATH").unwrap_or_default());
        fs::create_dir_all(repo.join(".git/gg")).unwrap();
        fs::write(
            repo.join(".git/gg/config.json"),
            r#"{"defaults":{"branch_username":"testuser","provider":"github","base":"main","sync_behind_threshold":0,"github":{"stacks_integration":"off"}}}"#
                .replace(
                    "\"off\"",
                    if native { "\"auto\"" } else { "\"off\"" },
                ),
        )
        .unwrap();
        if native {
            fs::write(state.join("settings.json"), r#"{"native_stacks": true}"#).unwrap();
        }
        let stack = Self {
            _temp: temp,
            repo,
            remote,
            state,
            path,
        };
        stack.gg_ok(&["co", "feat"]);
        for &x in names {
            fs::write(stack.repo.join(x), format!("{x}\n")).unwrap();
            run_git(&stack.repo, &["add", x]);
            run_git(&stack.repo, &["commit", "-q", "-m", &format!("Add {x}")]);
        }
        stack.gg_ok(&["sync", "--json"]);
        stack
    }

    fn gg(&self, args: &[&str]) -> (bool, String, String) {
        crate::helpers::run_gg_with_env(
            &self.repo,
            args,
            &[
                ("PATH", self.path.as_os_str()),
                ("FAKE_FORGE_STATE", self.state.as_os_str()),
                ("FAKE_FORGE_REMOTE", self.remote.as_os_str()),
                ("FAKE_FORGE_USER", "testuser".as_ref()),
            ],
        )
    }

    fn gg_ok(&self, args: &[&str]) -> String {
        let (success, stdout, stderr) = self.gg(args);
        assert!(success, "gg {args:?} failed: {stdout}\n{stderr}");
        stdout
    }

    fn forge(&self) -> Value {
        serde_json::from_slice(&fs::read(self.state.join("prs.json")).unwrap()).unwrap()
    }

    fn pr(&self, number: u64) -> Value {
        self.forge()["prs"][number.to_string()].clone()
    }

    fn edit_pr(&self, number: u64, patch: Value) {
        let mut forge = self.forge();
        for (key, value) in patch.as_object().unwrap() {
            forge["prs"][number.to_string()][key] = value.clone();
        }
        fs::write(
            self.state.join("prs.json"),
            serde_json::to_vec_pretty(&forge).unwrap(),
        )
        .unwrap();
    }

    /// Merge a PR on the forge the way the web UI does (squash, branch kept).
    fn merge_on_forge(&self, number: u64) {
        let output = Command::new(Path::new(&self.path_bin()).join("gh"))
            .args(["pr", "merge", &number.to_string(), "--squash"])
            .current_dir(&self.repo)
            .env("FAKE_FORGE_STATE", &self.state)
            .env("FAKE_FORGE_REMOTE", &self.remote)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
    }

    fn path_bin(&self) -> std::path::PathBuf {
        self.state.parent().unwrap().join("forge-bin")
    }

    fn provider_calls(&self) -> Vec<String> {
        fs::read_to_string(self.state.join("log"))
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }

    fn mappings(&self) -> Value {
        let config: Value =
            serde_json::from_slice(&fs::read(self.repo.join(".git/gg/config.json")).unwrap())
                .unwrap();
        config["stacks"]["feat"]["mrs"].clone()
    }
}

/// The saved config of a [`SharedForgeStack`].
#[cfg(unix)]
fn shared_config(stack: &SharedForgeStack) -> Value {
    serde_json::from_slice(&fs::read(stack.repo.join(".git/gg/config.json")).unwrap()).unwrap()
}

/// How often `gg` asked the forge to merge PR `number`, synchronously or
/// through the asynchronous merge endpoint.
#[cfg(unix)]
fn merge_requests_for(stack: &SharedForgeStack, number: u64) -> (usize, usize) {
    let calls = stack.provider_calls();
    let sync = calls
        .iter()
        .filter(|call| call.starts_with(&format!("pr merge {number} ")))
        .count();
    let endpoint = format!("repos/{{owner}}/{{repo}}/pulls/{number}/merge-async ");
    let put = calls
        .iter()
        .filter(|call| call.starts_with("api -X PUT ") && call.contains(&endpoint))
        .count();
    (sync, put)
}

/// The direct-merge Land segment that merged (or tried to merge) `number`.
#[cfg(unix)]
fn shared_direct_merge_segments(stack: &SharedForgeStack, number: u64) -> Vec<Value> {
    land_operation_records(&stack.repo)
        .into_iter()
        .filter(|record| {
            record["args"].as_array().is_some_and(|args| {
                args.iter().any(|arg| arg == "land:direct_merge")
                    && args.iter().any(|arg| arg == &format!("land:pr={number}"))
            })
        })
        .collect()
}

/// A merge that succeeded keeps its journal entry while Land stops in the
/// post-merge maintenance; the rerun settles it from the recorded effect,
/// completes the PR as already merged and never asks the forge to merge it
/// again.
#[cfg(unix)]
#[test]
fn test_land_direct_merge_survives_maintenance_stop_and_completes() {
    let stack = SharedForgeStack::synced_entries(&["a", "b"]);
    fs::write(
        stack.state.join("fail.json"),
        serde_json::to_vec(&serde_json::json!({
            "pr edit": {
                "contains": "--base",
                "times": 1,
                "stderr": "error connecting to api.github.com",
            }
        }))
        .unwrap(),
    )
    .unwrap();

    let (_, stdout, stderr) = stack.gg(&["land", "--all", "--clean", "--json"]);
    let text = format!("{stdout}{stderr}");
    let output: Value = serde_json::from_str(&stdout).expect("land JSON");
    assert!(output["land"]["error"].is_string(), "{text}");
    assert_eq!(stack.pr(101)["state"], "MERGED", "{text}");
    assert_eq!(stack.pr(102)["state"], "OPEN", "{text}");
    let config = shared_config(&stack);
    let attempt = crate::helpers::direct_merge_attempt(&config, "feat");
    assert_eq!(attempt["number"], 101, "{config}");
    assert_eq!(config["schema_version"], 3, "{config}");
    assert!(
        config["stacks"]["feat"]
            .get("direct_merge_attempt")
            .is_none(),
        "{config}"
    );
    let segments = shared_direct_merge_segments(&stack, 101);
    assert_eq!(segments.len(), 1, "{segments:?}");
    assert_eq!(segments[0]["id"], attempt["operation_id"], "{segments:?}");
    assert_eq!(merge_requests_for(&stack, 101), (1, 0));

    let (success, stdout, stderr) = stack.gg(&["land", "--all", "--clean", "--json"]);
    let text = format!("{stdout}{stderr}");
    assert!(success, "{text}");
    assert_eq!(
        landed_actions(&stdout),
        [
            ("already_merged".to_string(), 101),
            ("merged".to_string(), 102)
        ],
        "{text}"
    );
    assert_eq!(merge_requests_for(&stack, 101), (1, 0), "{text}");
    assert_eq!(stack.forge()["merges"]["101"], 1, "{text}");
    let config = shared_config(&stack);
    assert!(
        config["pending_remote_changes"]
            .as_array()
            .is_none_or(Vec::is_empty),
        "{config}"
    );
    assert_eq!(config["schema_version"], 2, "{config}");
    let segments = shared_direct_merge_segments(&stack, 101);
    assert_eq!(segments.len(), 1, "{segments:?}");
    assert_eq!(segments[0]["status"], "committed", "{segments:?}");
    assert_eq!(
        segments[0]["remote_effects"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|effect| effect["kind"] == "pr_merged" && effect["number"] == 101)
            .count(),
        1,
        "{segments:?}"
    );
}

/// GitHub still holds the asynchronous merge when gg stops polling: Land
/// reports it as still merging, keeps no journal entry and commits its record
/// as remote-touching. The rerun gets GitHub's 409 for the pending request,
/// follows it instead of starting a second merge, and completes.
#[cfg(unix)]
#[test]
fn test_land_native_pending_merge_clears_entry_and_rerun_adopts() {
    let stack = SharedForgeStack::synced_native_entries(&["a", "b"], 1);
    let polls = |n: &'static str| ("GG_TEST_MERGE_ASYNC_POLLS", std::ffi::OsStr::new(n));
    let env = |n: &'static str| {
        [
            ("PATH", stack.path.as_os_str()),
            ("FAKE_FORGE_STATE", stack.state.as_os_str()),
            ("FAKE_FORGE_REMOTE", stack.remote.as_os_str()),
            ("FAKE_FORGE_USER", "testuser".as_ref()),
            polls(n),
        ]
    };

    let (_, stdout, stderr) = crate::helpers::run_gg_with_env(
        &stack.repo,
        &["land", "--all", "--clean", "--json"],
        &env("0"),
    );
    let text = format!("{stdout}{stderr}");
    let output: Value = serde_json::from_str(&stdout).expect("land JSON");
    assert_eq!(
        output["land"]["error"].as_str(),
        Some("GitHub is still merging PR #101; run `gg land` again — gg follows the pending merge request and does not start a second merge"),
        "{text}"
    );
    assert_eq!(
        landed_actions(&stdout),
        [("error".to_string(), 101)],
        "{text}"
    );
    let forge = stack.forge();
    assert_eq!(forge["prs"]["101"]["state"], "OPEN", "{forge}");
    assert_eq!(forge["async"]["101"]["status"], "pending", "{forge}");
    let pending_request = forge["async"]["101"]["uuid"].clone();
    let config = shared_config(&stack);
    assert!(
        crate::helpers::direct_merge_attempt(&config, "feat").is_null(),
        "{config}"
    );
    let segments = shared_direct_merge_segments(&stack, 101);
    assert_eq!(segments.len(), 1, "{segments:?}");
    assert_eq!(segments[0]["status"], "committed", "{segments:?}");
    assert_eq!(segments[0]["touched_remote"], true, "{segments:?}");
    assert_eq!(segments[0]["remote_effects"], serde_json::json!([]));
    assert_eq!(merge_requests_for(&stack, 101), (1, 1));

    let (success, stdout, stderr) = crate::helpers::run_gg_with_env(
        &stack.repo,
        &["land", "--all", "--clean", "--json"],
        &env("5"),
    );
    let text = format!("{stdout}{stderr}");
    assert!(success, "{text}");
    let output: Value = serde_json::from_str(&stdout).expect("land JSON");
    assert!(output["land"]["error"].is_null(), "{text}");
    let forge = stack.forge();
    assert_eq!(forge["prs"]["101"]["state"], "MERGED", "{forge}");
    assert_eq!(forge["merges"]["101"], 1, "{forge}");
    // The rerun's request got the 409 and followed the pending request: the
    // fake accepted exactly one request for #101 (and one for #102).
    assert_eq!(forge["async"]["101"]["uuid"], pending_request, "{forge}");
    assert_eq!(forge["next_uuid"], 2, "{forge}");
    assert_eq!(merge_requests_for(&stack, 101), (2, 2));
    let config = shared_config(&stack);
    assert!(
        config["pending_remote_changes"]
            .as_array()
            .is_none_or(Vec::is_empty),
        "{config}"
    );
}

/// The ordinary rerun after "GitHub is still merging PR #N": GitHub finishes
/// the pending merge on its own clock, after the rerun read #N as open. The
/// rerun reports #N as already merged and lands the rest; before, it refused
/// ("no longer an open, ready review", or GitHub's 405 for the merge request)
/// and only a third run landed it. Reproduced on real GitHub 3 of 3 times.
///
/// The rerun reads #101 with `pr view` three times while classifying the
/// stack, then once each for the restack wait, the identity capture, the URL,
/// the identity re-check and the approval re-check, before the merge request.
/// GitHub finishes the merge after each of those in turn.
#[cfg(unix)]
#[test]
fn test_land_native_rerun_lands_pr_github_merged_while_checking() {
    for views_before_merged in 3..=7 {
        let stack = SharedForgeStack::synced_native_entries(&["a", "b"], 1);
        let polls = |n: &'static str| ("GG_TEST_MERGE_ASYNC_POLLS", std::ffi::OsStr::new(n));
        let env = |n: &'static str| {
            [
                ("PATH", stack.path.as_os_str()),
                ("FAKE_FORGE_STATE", stack.state.as_os_str()),
                ("FAKE_FORGE_REMOTE", stack.remote.as_os_str()),
                ("FAKE_FORGE_USER", "testuser".as_ref()),
                polls(n),
            ]
        };
        let (_, stdout, stderr) = crate::helpers::run_gg_with_env(
            &stack.repo,
            &["land", "--all", "--clean", "--json"],
            &env("0"),
        );
        let output: Value = serde_json::from_str(&stdout).expect("land JSON");
        assert!(
            output["land"]["error"]
                .as_str()
                .is_some_and(|error| error.starts_with("GitHub is still merging PR #101")),
            "{stdout}{stderr}"
        );
        assert_eq!(stack.forge()["async"]["101"]["status"], "pending");

        fs::write(
            stack.state.join("settings.json"),
            serde_json::to_vec(&serde_json::json!({
                "native_stacks": true,
                "merge_async_pending_reads": 1,
                "merge_async_merges_after_views": views_before_merged,
            }))
            .unwrap(),
        )
        .unwrap();
        let (success, stdout, stderr) = crate::helpers::run_gg_with_env(
            &stack.repo,
            &["land", "--all", "--clean", "--json"],
            &env("5"),
        );
        let text = format!("after {views_before_merged} views: {stdout}{stderr}");
        assert!(success, "{text}");
        assert_eq!(
            landed_actions(&stdout),
            [
                ("already_merged".to_string(), 101),
                ("merged".to_string(), 102)
            ],
            "{text}"
        );
        let forge = stack.forge();
        assert_eq!(
            forge["async"]["101"]["views"],
            views_before_merged + 1,
            "{text}"
        );
        assert_eq!(forge["merges"]["101"], 1, "{text}");
        assert_eq!(forge["prs"]["102"]["state"], "MERGED", "{text}");
        // Only run 1's request for #101 and one for #102 were accepted.
        assert_eq!(forge["next_uuid"], 2, "{text}");
        let config = shared_config(&stack);
        assert!(
            config["pending_remote_changes"]
                .as_array()
                .is_none_or(Vec::is_empty),
            "{text}\n{config}"
        );
    }
}

#[cfg(unix)]
fn landed_actions(stdout: &str) -> Vec<(String, u64)> {
    let output: Value = serde_json::from_str(stdout).expect("land JSON");
    output["land"]["landed"]
        .as_array()
        .unwrap_or_else(|| panic!("no landed entries: {output}"))
        .iter()
        .map(|entry| {
            (
                entry["action"].as_str().unwrap().to_string(),
                entry["pr_number"].as_u64().unwrap(),
            )
        })
        .collect()
}

#[cfg(unix)]
#[test]
fn test_land_retargets_draft_downstream_pr() {
    let stack = SharedForgeStack::synced();
    stack.edit_pr(102, serde_json::json!({ "draft": true }));

    let (_, stdout, stderr) = stack.gg(&["land", "--all", "--json"]);
    assert_eq!(
        landed_actions(&stdout),
        [
            ("merged".to_string(), 101),
            ("skipped_draft".to_string(), 102)
        ],
        "{stdout}\n{stderr}"
    );
    let land: Value = serde_json::from_str(&stdout).unwrap();
    assert!(
        land["land"]["error"]
            .as_str()
            .is_some_and(|error| error.contains("is a draft")),
        "{land}"
    );
    // Retargeting is not merging: the draft moves to main and stays an open draft.
    let draft = stack.pr(102);
    assert_eq!(draft["base"], "main", "{draft}");
    assert_eq!(draft["draft"], true, "{draft}");
    assert_eq!(draft["state"], "OPEN", "{draft}");
    for number in [103, 104] {
        assert_eq!(stack.pr(number)["base"], "main");
        assert_eq!(stack.pr(number)["state"], "OPEN");
    }
    let calls = stack.provider_calls();
    assert!(
        !calls
            .iter()
            .any(|call| call.starts_with("pr merge 102") || call.starts_with("pr ready")),
        "{calls:?}"
    );
}

#[cfg(unix)]
#[test]
fn test_land_all_without_local_entry_branches() {
    let stack = SharedForgeStack::synced();
    for number in 101..=104 {
        let head = stack.pr(number)["head"].as_str().unwrap().to_string();
        let (success, _) = run_git(&stack.repo, &["branch", "-q", "-D", &head]);
        assert!(success, "delete {head}");
    }

    let (success, stdout, stderr) = stack.gg(&["land", "--all", "--json"]);
    assert!(success, "{stdout}\n{stderr}");
    assert_eq!(
        landed_actions(&stdout),
        (101..=104)
            .map(|number| ("merged".to_string(), number))
            .collect::<Vec<_>>(),
        "{stdout}\n{stderr}"
    );
    let land: Value = serde_json::from_str(&stdout).unwrap();
    assert!(land["land"]["error"].is_null(), "{land}");
    for number in 101..=104 {
        assert_eq!(stack.pr(number)["state"], "MERGED");
        assert_eq!(stack.pr(number)["base"], "main");
    }
}

#[cfg(unix)]
#[test]
fn test_land_all_without_local_entry_branch_or_remote_tracking_ref_names_recovery() {
    let stack = SharedForgeStack::synced();
    let head = stack.pr(102)["head"].as_str().unwrap().to_string();
    run_git(&stack.repo, &["branch", "-q", "-D", &head]);
    let (success, _) = run_git(
        &stack.repo,
        &["update-ref", "-d", &format!("refs/remotes/origin/{head}")],
    );
    assert!(success);

    let (_, stdout, _) = stack.gg(&["land", "--all", "--json"]);
    let error = serde_json::from_str::<Value>(&stdout).unwrap()["land"]["error"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    assert!(error.contains(&head), "{error}");
    assert!(
        error.contains("git fetch") && error.contains("gg sync"),
        "{error}"
    );
    assert!(!error.contains("Git error"), "{error}");
}

#[cfg(unix)]
#[test]
fn test_land_clean_with_provider_merged_prefix() {
    let stack = SharedForgeStack::synced();
    // The first review was merged on the forge (web UI), outside gg.
    stack.merge_on_forge(101);

    let (success, stdout, stderr) = stack.gg(&["land", "--clean", "--json"]);
    assert!(success, "{stdout}\n{stderr}");
    assert_eq!(
        landed_actions(&stdout),
        [
            ("already_merged".to_string(), 101),
            ("merged".to_string(), 102)
        ],
        "{stdout}\n{stderr}"
    );
    // The completion path retargets 102 to main before the head-bound merge, so its
    // change reaches main instead of the merged predecessor's branch.
    let merged = stack.pr(102);
    assert_eq!(merged["base"], "main", "{merged}");
    assert_eq!(merged["state"], "MERGED", "{merged}");
    let calls = stack.provider_calls();
    let retarget = calls
        .iter()
        .position(|call| call.starts_with("pr edit 102 --base main"))
        .unwrap_or_else(|| panic!("102 was not retargeted: {calls:?}"));
    let merge = calls
        .iter()
        .position(|call| call.starts_with("pr merge 102") && call.contains("--match-head-commit"))
        .unwrap_or_else(|| panic!("102 was not merged head-bound: {calls:?}"));
    assert!(retarget < merge, "{calls:?}");
    let mappings = stack.mappings();
    assert_eq!(
        mappings.as_object().map(|m| m.len()),
        Some(2),
        "the merged mappings of 101 and 102 are removed: {mappings}"
    );
}

#[cfg(unix)]
#[test]
fn test_land_all_clean_with_provider_merged_prefix_lands_the_rest() {
    let stack = SharedForgeStack::synced();
    stack.merge_on_forge(101);

    let (success, stdout, stderr) = stack.gg(&["land", "--all", "--clean", "--json"]);
    assert!(success, "{stdout}\n{stderr}");
    assert_eq!(
        landed_actions(&stdout),
        [
            ("already_merged".to_string(), 101),
            ("merged".to_string(), 102),
            ("merged".to_string(), 103),
            ("merged".to_string(), 104)
        ]
    );
    let land: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(land["land"]["cleaned"], true, "{land}");
    for number in 102..=104 {
        assert_eq!(stack.pr(number)["base"], "main");
    }
    let refs = Command::new("git")
        .args(["--git-dir", stack.remote.to_str().unwrap()])
        .args(["for-each-ref", "--format=%(refname)"])
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8_lossy(&refs.stdout).trim(),
        "refs/heads/main"
    );
}

/// A hard failure after the first merge still reports the `land` object with
/// the entries landed so far (spec W5), and Land exits 1.
#[cfg(unix)]
#[test]
fn test_land_json_mid_loop_failure_keeps_land_object_with_landed_entries() {
    let fixture = WaitingLandFixture::new();
    fixture.add_second_entry();
    fixture.release_ci();
    // The second merge reaches the forge, but its operation record cannot be
    // finalized: a hard failure after PR 41 has landed.
    let hook = fixture.merged.with_extension("hook");
    fs::write(
        &hook,
        "printf 'success-finalization-fail\\n' > \"$GG_FAKE_LANDING_REQUEST_FAIL\"\n",
    )
    .unwrap();

    let output = fixture
        .land_command(&["land", "--all", "--json", "--admin", "--no-clean"])
        .env("GG_FAKE_MERGE_HOOK", &hook)
        .output()
        .expect("run land");
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();

    assert!(!output.status.success(), "{}", land_output_text(&output));
    let payload: Value = serde_json::from_str(&stdout).expect("one JSON object");
    assert!(payload.get("error").is_none(), "no bare error: {payload}");
    let land = &payload["land"];
    assert_eq!(land["stack"], "land-wait", "{payload}");
    assert_eq!(land["landed"][0]["pr_number"], 41, "{payload}");
    assert_eq!(land["landed"][0]["action"], "merged", "{payload}");
    // PR 42's merge reached the forge before its checkpoint failed: it is
    // reported as the failed entry, not omitted.
    assert_eq!(land["landed"][1]["pr_number"], 42, "{payload}");
    assert_eq!(land["landed"][1]["action"], "error", "{payload}");
    assert_eq!(land["landed"][1]["error"], land["error"], "{payload}");
    assert_eq!(land["remaining"], 1, "{payload}");
    assert_eq!(land["cleaned"], false, "{payload}");
    assert!(
        land["error"]
            .as_str()
            .is_some_and(|error| error.contains("succeeded remotely")),
        "{payload}"
    );
}

#[cfg(unix)]
#[test]
fn test_land_jsonl_mid_loop_failure_ends_with_summary() {
    let fixture = WaitingLandFixture::new();
    fixture.add_second_entry();
    fixture.release_ci();
    let hook = fixture.merged.with_extension("hook");
    fs::write(
        &hook,
        "printf 'success-finalization-fail\\n' > \"$GG_FAKE_LANDING_REQUEST_FAIL\"\n",
    )
    .unwrap();

    let output = fixture
        .land_command(&["land", "--all", "--jsonl", "--admin", "--no-clean"])
        .env("GG_FAKE_MERGE_HOOK", &hook)
        .output()
        .expect("run land");
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();

    assert!(!output.status.success(), "{}", land_output_text(&output));
    let summary: Value =
        serde_json::from_str(stdout.lines().last().expect("events")).expect("summary event");
    assert_eq!(summary["event"], "summary", "{stdout}");
    assert_eq!(summary["status"], "error", "{stdout}");
    assert_eq!(summary["landed"][0]["action"], "merged", "{stdout}");
    assert_eq!(summary["landed"][1]["pr_number"], 42, "{stdout}");
    assert_eq!(summary["landed"][1]["action"], "error", "{stdout}");
    assert!(
        summary["error"]
            .as_str()
            .is_some_and(|error| error.contains("succeeded remotely")),
        "{stdout}"
    );
}

// ---------------------------------------------------------------------------
// Post-merge retargets and pushes through the remote change journal
// ---------------------------------------------------------------------------

/// Replace the fixture's git shim with one that logs `ls-remote` and leased
/// pushes to `fake-bin-land-wait/git-calls`, and runs `hook` (shell) first.
#[cfg(unix)]
fn log_git_calls(fixture: &WaitingLandFixture, hook: &str) -> std::path::PathBuf {
    let fake_bin = fixture.repo_path.join("fake-bin-land-wait");
    fs::write(
        fake_bin.join("git"),
        format!(
            r#"#!/bin/sh
for arg in "$@"; do
  case "$arg" in
    -C) ;;
    ls-remote|push) printf '%s\n' "$arg" >> "$(dirname "$0")/git-calls"; break ;;
    -*|/*) ;;
    *) break ;;
  esac
done
{hook}
exec /usr/bin/git "$@"
"#
        ),
    )
    .unwrap();
    let git_shim = fake_bin.join("git");
    let mut permissions = fs::metadata(&git_shim).unwrap().permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&git_shim, permissions).unwrap();
    fake_bin.join("git-calls")
}

/// Provider reads and live remote reads of an uninterrupted `land --all`
/// stay what they were before maintenance moved onto the journal.
#[cfg(unix)]
#[test]
fn maintenance_call_counts_unchanged() {
    let fixture = WaitingLandFixture::new();
    fixture.add_second_entry();
    fixture.add_third_entry();
    fixture.release_ci();
    let calls = log_git_calls(&fixture, "");

    let output = fixture
        .land_command(&["land", "--all", "--jsonl", "--admin", "--no-clean"])
        // Fixed dates make the rebases deterministic: a branch rebased onto
        // an unchanged base is the same commit, whatever the clock says.
        .env("GIT_COMMITTER_DATE", "2020-01-01T00:00:00Z")
        .output()
        .unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let calls = fs::read_to_string(calls).unwrap_or_default();
    let count = |prefix: &str| calls.lines().filter(|l| l.starts_with(prefix)).count();
    let views = fs::read_to_string(&fixture.pr_view_calls)
        .unwrap_or_default()
        .trim()
        .parse::<usize>()
        .unwrap_or(0);
    let edits = fs::read_to_string(fixture.retarget_fail.with_extension("edits"))
        .unwrap_or_default()
        .lines()
        .count();
    assert_eq!(
        (
            output.status.code(),
            views,
            count("ls-remote"),
            count("push"),
            edits
        ),
        // Main (a0478e3): 31 `pr view` reads, 3 live remote reads, 3 leased
        // pushes and 1 base edit.
        (Some(0), 31, 3, 3, 1),
        "{text}\n{calls}"
    );
}

#[cfg(unix)]
fn saved_config(fixture: &WaitingLandFixture) -> Value {
    serde_json::from_slice(&fs::read(fixture.repo_path.join(".git/gg/config.json")).unwrap())
        .unwrap()
}

/// The ids and states of the config's Land maintenance journal entries.
#[cfg(unix)]
fn journal_entries(fixture: &WaitingLandFixture) -> Vec<(String, String)> {
    saved_config(fixture)["pending_remote_changes"]
        .as_array()
        .map(|entries| {
            entries
                .iter()
                .filter(|entry| entry["kind"] == "land_maintenance")
                .map(|entry| {
                    (
                        entry["id"].as_str().unwrap().to_string(),
                        entry["state"].as_str().unwrap().to_string(),
                    )
                })
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(unix)]
fn reconcile_markers(fixture: &WaitingLandFixture) -> Value {
    let output = fixture
        .land_command(&["reconcile", "--dry-run", "--json"])
        .output()
        .unwrap();
    serde_json::from_slice(&output.stdout).unwrap_or_else(|_| {
        panic!(
            "reconcile --dry-run --json: {}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    })
}

/// A forge rejection of a retarget proves nothing changed: the entry is
/// cleared and no kept marker is reported.
#[cfg(unix)]
#[test]
fn land_retarget_rejection_clears_its_entry() {
    let fixture = WaitingLandFixture::new();
    fixture.add_second_entry();
    fixture.release_ci();
    fs::write(&fixture.retarget_fail, "rejected\n").unwrap();

    let output = fixture
        .land_command(&["land", "--all", "--admin", "--no-clean"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains("retarget of PR #42 to main failed"),
        "{stderr}"
    );
    assert!(!stderr.contains("keeps the attempt marker"), "{stderr}");
    assert_eq!(retarget_edits(&fixture), 1);
    assert_eq!(journal_entries(&fixture), []);
    let markers = reconcile_markers(&fixture);
    assert!(
        !markers.to_string().contains("land_maintenance"),
        "{markers}"
    );
}

/// A retarget whose response was lost and whose outcome cannot be read in
/// the same run stays attempted; the rerun resolves it from the forge and
/// does not send it again.
#[cfg(unix)]
#[test]
fn land_retarget_network_failure_resolves_on_rerun() {
    let fixture = WaitingLandFixture::new();
    fixture.add_second_entry();
    fixture.release_ci();
    fs::write(fixture.retarget_fail.with_extension("track-base"), "").unwrap();
    fs::write(&fixture.retarget_fail, "applied-fail-unreadable").unwrap();

    let first = fixture
        .land_command(&["land", "--all", "--admin", "--no-clean"])
        .output()
        .unwrap();
    let first_text = format!(
        "{}{}",
        String::from_utf8_lossy(&first.stdout),
        String::from_utf8_lossy(&first.stderr)
    );
    assert_eq!(first.status.code(), Some(1), "{first_text}");
    assert!(first_text.contains("gg reconcile"), "{first_text}");
    assert_eq!(
        journal_entries(&fixture),
        [(
            "land:retarget:land-wait:c-1111111:42".to_string(),
            "attempted".to_string()
        )],
        "{first_text}"
    );
    assert_eq!(retarget_edits(&fixture), 1);

    fs::remove_file(&fixture.retarget_fail).unwrap();
    let second = fixture
        .land_command(&["land", "--all", "--admin", "--no-clean"])
        .output()
        .unwrap();
    let second_text = format!(
        "{}{}",
        String::from_utf8_lossy(&second.stdout),
        String::from_utf8_lossy(&second.stderr)
    );
    assert!(second.status.success(), "{second_text}");
    assert_eq!(retarget_edits(&fixture), 1, "the retarget was sent again");
    assert_eq!(journal_entries(&fixture), []);
    let retargets = land_maintenance_records(&fixture, "retarget");
    assert_eq!(retargets.len(), 1, "{retargets:?}");
    assert!(
        retargets[0]["remote_effects"]
            .as_array()
            .unwrap()
            .iter()
            .any(|effect| effect["kind"] == "pr_base_updated" && effect["number"] == 42),
        "{retargets:?}"
    );
}

/// The remote branch moves between Land's live check and its push: the
/// leased push is refused, which is a rejection, not an unknown outcome.
#[cfg(unix)]
#[test]
fn land_push_lease_refusal_is_rejected_not_uncertain() {
    const BRANCH: &str = "testuser/land-wait--c-2222222";
    let fixture = WaitingLandFixture::new();
    fixture.add_second_entry();
    fixture.release_ci();
    let hook = format!(
        r#"if [ "$1" = "push" ] && [ ! -f "$(dirname "$0")/moved" ]; then
  case "$2" in
    --force-with-lease*)
      touch "$(dirname "$0")/moved"
      tree=$(/usr/bin/git rev-parse '{BRANCH}^{{tree}}')
      foreign=$(/usr/bin/git commit-tree "$tree" -p {BRANCH} -m 'Someone else')
      /usr/bin/git push --quiet origin "+$foreign:refs/heads/{BRANCH}"
      ;;
  esac
fi"#
    );
    let calls = log_git_calls(&fixture, &hook);

    let output = fixture
        .land_command(&["land", "--all", "--admin", "--no-clean"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains(&format!("force-push of {BRANCH} failed")),
        "{stderr}"
    );
    assert!(stderr.contains("stale info"), "{stderr}");
    assert!(!stderr.contains("keeps the attempt marker"), "{stderr}");
    assert!(!stderr.contains("gg reconcile"), "{stderr}");
    assert_eq!(journal_entries(&fixture), []);
    let pushes = fs::read_to_string(calls).unwrap_or_default();
    assert_eq!(
        pushes.lines().filter(|line| *line == "push").count(),
        1,
        "Land's refused push: {pushes}"
    );
}

/// A Land resumed after its retarget and push completed (here the final
/// replacement of the merged entry failed) sends neither again and does
/// not refuse.
#[cfg(unix)]
#[test]
fn land_resume_after_completed_retarget_and_push_repeats_neither() {
    let fixture = WaitingLandFixture::new();
    seed_final_replacement_state(&fixture);
    let calls = log_git_calls(&fixture, "");
    let obstruction = fixture.repo_path.join("final-replacement-seam");
    fs::write(&obstruction, "pre-rename\n").unwrap();
    let first = fixture
        .land_command(&["land", "--all", "--admin", "--no-clean"])
        .env("GG_TEST_LAND_FINAL_REPLACEMENT", &obstruction)
        .output()
        .unwrap();
    assert!(
        !first.status.success(),
        "{}",
        String::from_utf8_lossy(&first.stdout)
    );
    let pushes_after_first = fs::read_to_string(&calls)
        .unwrap_or_default()
        .lines()
        .filter(|line| *line == "push")
        .count();
    assert_eq!(pushes_after_first, 1);
    assert_eq!(retarget_edits(&fixture), 1);
    assert_eq!(journal_entries(&fixture), []);
    let saved = saved_config(&fixture);
    let progress = &saved["stacks"]["land-wait"]["land_maintenance"]["c-1111111"];
    assert!(progress.get("retargets").is_none(), "{progress}");
    assert!(progress.get("pushes").is_none(), "{progress}");

    let second = fixture
        .land_command(&["land", "--all", "--admin", "--no-clean"])
        .output()
        .unwrap();
    assert!(
        second.status.success(),
        "{}{}",
        String::from_utf8_lossy(&second.stdout),
        String::from_utf8_lossy(&second.stderr)
    );
    assert_eq!(retarget_edits(&fixture), 1, "the retarget was sent again");
    let pushes = fs::read_to_string(&calls).unwrap_or_default();
    assert_eq!(
        pushes.lines().filter(|line| *line == "push").count(),
        1,
        "the push was sent again: {pushes}"
    );
    assert_eq!(journal_entries(&fixture), []);
}

// ---------------------------------------------------------------------------
// Restoring the caller's checkout after a crash in post-merge maintenance
// ---------------------------------------------------------------------------

/// The first remote change point of a 3-entry `land --all --clean` that is a
/// push: the merge of #101 and the retargets of #102 and #103 come first.
#[cfg(unix)]
const FIRST_MAINTENANCE_PUSH_POINT: usize = 4;

#[cfg(unix)]
fn current_head(repo: &Path) -> String {
    let (attached, reference) = run_git(repo, &["symbolic-ref", "-q", "HEAD"]);
    if attached {
        return reference.trim().to_string();
    }
    run_git(repo, &["rev-parse", "HEAD"]).1.trim().to_string()
}

#[cfg(unix)]
fn feat_config(stack: &SharedForgeStack) -> Value {
    serde_json::from_slice(&fs::read(stack.repo.join(".git/gg/config.json")).unwrap()).unwrap()
}

#[cfg(unix)]
fn write_feat_config(stack: &SharedForgeStack, config: &Value) {
    fs::write(
        stack.repo.join(".git/gg/config.json"),
        serde_json::to_vec_pretty(config).unwrap(),
    )
    .unwrap();
}

/// The saved checkout of the merged entry whose maintenance was interrupted.
#[cfg(unix)]
fn saved_caller_checkout(stack: &SharedForgeStack) -> Option<Value> {
    feat_config(stack)["stacks"]["feat"]["land_maintenance"]
        .as_object()?
        .values()
        .find_map(|progress| progress.get("caller_checkout").cloned())
}

/// A synced 3-entry stack whose `land --all --clean` crashed before pushing
/// #102's rebased branch: HEAD is left on that entry branch.
#[cfg(unix)]
fn crashed_in_maintenance_push() -> SharedForgeStack {
    crashed_before_push(FIRST_MAINTENANCE_PUSH_POINT, 102)
}

/// A synced 3-entry stack whose `land --all --clean` crashed at change point
/// `point`, a push of the rebased branch of `review`: HEAD is left on it.
#[cfg(unix)]
fn crashed_before_push(point: usize, review: u64) -> SharedForgeStack {
    let stack = SharedForgeStack::synced_entries(&["a", "b", "c"]);
    assert_eq!(current_head(&stack.repo), "refs/heads/testuser/feat");
    crash_land_before_push(stack, point, review)
}

/// Runs `land --all --clean` on `stack` from its current checkout, crashing
/// at change point `point`, a push of the rebased branch of `review`.
#[cfg(unix)]
fn crash_land_before_push(stack: SharedForgeStack, point: usize, review: u64) -> SharedForgeStack {
    let trace = stack.state.join("trace");
    let crash_at = format!("{point}:before_apply");
    let (success, stdout, stderr) = crate::helpers::run_gg_with_env(
        &stack.repo,
        &["land", "--all", "--clean"],
        &[
            ("PATH", stack.path.as_os_str()),
            ("FAKE_FORGE_STATE", stack.state.as_os_str()),
            ("FAKE_FORGE_REMOTE", stack.remote.as_os_str()),
            ("FAKE_FORGE_USER", "testuser".as_ref()),
            ("GG_TEST_CRASH_AT", crash_at.as_ref()),
            ("GG_TEST_TRACE_CHANGES", trace.as_os_str()),
        ],
    );
    assert!(!success, "the land must crash: {stdout}\n{stderr}");
    let trace = fs::read_to_string(&trace).unwrap_or_default();
    let line = trace.lines().nth(point - 1).unwrap_or_default();
    assert_eq!(
        line.split('\t').nth(1),
        Some("git_push"),
        "the crash point must be a push: {trace}"
    );
    let entry = stack.pr(review)["head"].as_str().unwrap().to_string();
    assert_eq!(
        current_head(&stack.repo),
        format!("refs/heads/{entry}"),
        "the crash leaves HEAD on the entry branch"
    );
    stack
}

/// A crash while land pushes a rebased entry branch leaves HEAD on that
/// branch; the next `gg land` puts it back and finishes the stack.
#[cfg(unix)]
#[test]
fn land_restores_checkout_after_crash_in_push() {
    let stack = crashed_in_maintenance_push();
    let saved = saved_caller_checkout(&stack).expect("the crash keeps the saved checkout");
    assert_eq!(saved["head"]["kind"], "attached", "{saved}");
    assert_eq!(saved["head"]["reference"], "refs/heads/testuser/feat");

    let (success, stdout, stderr) = stack.gg(&["land", "--all", "--clean", "--json"]);
    assert!(success, "{stdout}\n{stderr}");
    let land: Value = serde_json::from_str(&stdout).unwrap();
    assert!(land["land"]["error"].is_null(), "{land}");
    assert_eq!(land["land"]["cleaned"], true, "{land}");
    for number in 101..=103 {
        assert_eq!(stack.pr(number)["state"], "MERGED", "#{number}");
    }
    // Where an uninterrupted `land --all --clean` leaves HEAD: the stack
    // branch is cleaned, so on the base.
    assert_eq!(current_head(&stack.repo), "refs/heads/main");
    let config = feat_config(&stack);
    assert!(config["stacks"].get("feat").is_none(), "{config}");
}

/// A crash in post-merge maintenance of a `land --all --clean` started from
/// the detached HEAD `gg mv` leaves: the next `gg land` puts HEAD back,
/// detached, finishes the stack and cleans it instead of keeping it.
#[cfg(unix)]
#[test]
fn land_cleans_after_crash_resumed_from_detached_head() {
    let stack = SharedForgeStack::synced_entries(&["a", "b", "c"]);
    stack.gg_ok(&["mv", "3"]);
    let detached = current_head(&stack.repo);
    assert!(!detached.starts_with("refs/"), "{detached}");
    let stack = crash_land_before_push(stack, FIRST_MAINTENANCE_PUSH_POINT, 102);
    let saved = saved_caller_checkout(&stack).expect("the crash keeps the saved checkout");
    assert_eq!(saved["head"]["kind"], "detached", "{saved}");
    assert_eq!(saved["head"]["oid"], detached.as_str(), "{saved}");

    let (success, stdout, stderr) = stack.gg(&["land", "--all", "--clean", "--json"]);
    assert!(success, "{stdout}\n{stderr}");
    let land: Value = serde_json::from_str(&stdout).unwrap();
    assert!(land["land"]["error"].is_null(), "{land}");
    assert_eq!(land["land"]["warnings"], serde_json::json!([]), "{land}");
    assert_eq!(land["land"]["cleaned"], true, "{land}");
    for number in 101..=103 {
        assert_eq!(stack.pr(number)["state"], "MERGED", "#{number}");
    }
    assert_eq!(current_head(&stack.repo), "refs/heads/main");
    let config = feat_config(&stack);
    assert!(config["stacks"].get("feat").is_none(), "{config}");
}

/// The saved checkout belongs to another worktree: this one is left alone
/// and land fails with today's error plus a line naming the saved checkout.
#[cfg(unix)]
#[test]
fn restore_skips_other_worktree() {
    let stack = crashed_in_maintenance_push();
    let head = current_head(&stack.repo);
    let mut config = feat_config(&stack);
    let other = "/elsewhere/.git/worktrees/other";
    for progress in config["stacks"]["feat"]["land_maintenance"]
        .as_object_mut()
        .unwrap()
        .values_mut()
    {
        if let Some(saved) = progress.get_mut("caller_checkout") {
            saved["git_dir"] = Value::from(other);
        }
    }
    write_feat_config(&stack, &config);

    let (success, stdout, stderr) = stack.gg(&["land", "--all", "--clean"]);
    let text = format!("{stdout}\n{stderr}");
    assert!(!success, "{text}");
    assert!(text.contains("is not a stack branch"), "{text}");
    assert!(
        text.contains(&format!(
            "land left this worktree's checkout on {head}; the saved checkout belongs to {other}"
        )),
        "{text}"
    );
    assert_eq!(current_head(&stack.repo), head);
    assert_eq!(saved_caller_checkout(&stack).unwrap()["git_dir"], other);
}

/// Uncommitted changes are never overwritten: land refuses, names the saved
/// checkout and says to commit or stash, then rerun.
#[cfg(unix)]
#[test]
fn restore_refuses_dirty_tree() {
    let stack = crashed_in_maintenance_push();
    let head = current_head(&stack.repo);
    fs::write(stack.repo.join("a"), "uncommitted\n").unwrap();

    let (success, stdout, stderr) = stack.gg(&["land", "--all", "--clean"]);
    let text = format!("{stdout}\n{stderr}");
    assert!(!success, "{text}");
    assert!(text.contains("refs/heads/testuser/feat"), "{text}");
    assert!(text.contains("commit or stash"), "{text}");
    assert!(text.contains("rerun `gg land`"), "{text}");
    assert_eq!(current_head(&stack.repo), head);
    assert_eq!(
        fs::read_to_string(stack.repo.join("a")).unwrap(),
        "uncommitted\n"
    );
    assert!(saved_caller_checkout(&stack).is_some());
}

/// The user moved HEAD off the branch land left it on: land does not fight
/// them. The saved checkout is dropped and nothing is checked out.
#[cfg(unix)]
#[test]
fn restore_skips_when_head_moved() {
    let stack = crashed_in_maintenance_push();
    assert!(saved_caller_checkout(&stack).is_some());
    run_git(&stack.repo, &["checkout", "-q", "main"]);

    let (success, stdout, stderr) = stack.gg(&["land", "--all", "--clean"]);
    let text = format!("{stdout}\n{stderr}");
    assert!(!success, "main is not a stack branch: {text}");
    assert!(!text.contains("land left this worktree"), "{text}");
    assert_eq!(current_head(&stack.repo), "refs/heads/main");
    assert_eq!(saved_caller_checkout(&stack), None);
}

/// For a later entry branch, HEAD is already on the previous entry branch
/// when Land saves: the saved checkout stays the caller's, and only
/// `left_on` moves to the branch Land checks out next.
#[cfg(unix)]
#[test]
fn saved_checkout_stays_the_callers_for_later_branches() {
    let stack = crashed_before_push(FIRST_MAINTENANCE_PUSH_POINT + 1, 103);
    let saved = saved_caller_checkout(&stack).expect("the crash keeps the saved checkout");
    assert_eq!(
        saved["head"]["reference"], "refs/heads/testuser/feat",
        "{saved}"
    );
    let entry = stack.pr(103)["head"].as_str().unwrap().to_string();
    assert_eq!(saved["left_on"], format!("refs/heads/{entry}"), "{saved}");

    let (success, stdout, stderr) = stack.gg(&["land", "--all", "--clean", "--json"]);
    assert!(success, "{stdout}\n{stderr}");
    assert_eq!(current_head(&stack.repo), "refs/heads/main");
}

/// A GitLab pipeline whose jobs were all skipped never runs. `gg land --wait`
/// used to read it as "unknown" and poll until its timeout (30 minutes by
/// default); it now reports it as `skipped` and merges, leaving the decision
/// to GitLab's project settings.
#[cfg(unix)]
#[test]
fn test_land_gitlab_wait_merges_mr_with_skipped_pipeline() {
    let fixture = WaitingLandFixture::new();
    fixture.use_gitlab_provider();
    fixture.release_ci();
    fixture.set_glab_pipeline_status("skipped");

    let mut land =
        fixture.start_land_with_args(&["land", "--all", "--wait", "--jsonl", "--no-clean"]);
    let deadline = Instant::now() + Duration::from_secs(60);
    while land.try_wait().unwrap().is_none() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(100));
    }
    if land.try_wait().unwrap().is_none() {
        let _ = land.kill();
    }
    let output = land.wait_with_output().expect("wait for land");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stdout}{stderr}");
    assert!(
        fixture.merged.exists(),
        "the MR must merge: {stdout}{stderr}"
    );
    let events: Vec<Value> = stdout
        .lines()
        .map(|line| serde_json::from_str(line).expect("JSONL event"))
        .collect();
    let waits: Vec<&Value> = events
        .iter()
        .filter(|event| event["event"] == "wait")
        .collect();
    assert!(!waits.is_empty(), "{stdout}");
    assert!(
        waits.iter().all(|event| event["ci_status"] == "skipped"),
        "{stdout}"
    );
    let summary = events.last().expect("summary event");
    assert_eq!(summary["event"], "summary", "{stdout}");
    assert!(summary["error"].is_null(), "{stdout}");
}
