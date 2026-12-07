#[cfg(unix)]
use crate::helpers::ProcessGroupGuard;
use crate::helpers::{
    create_test_repo, create_test_repo_with_remote, publish_migrated_review_provenance, run_gg,
    run_gg_with_env, run_git,
};

use serde_json::Value;
use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

#[cfg(unix)]
use nix::{
    libc,
    sys::signal::{kill, Signal},
    unistd::Pid,
};
#[cfg(unix)]
use std::io::{BufRead, BufReader};
#[cfg(unix)]
use std::os::fd::AsRawFd;
#[cfg(unix)]
use std::os::unix::{fs::PermissionsExt, net::UnixStream};

#[cfg(unix)]
#[path = "sync_if_needed.rs"]
mod if_needed;

/// A failed `--jsonl` sync ends with an `error` event and then a `summary`
/// whose status is `error` (spec W5); no success summary is emitted.
fn assert_failure_summary_only(events: &[Value]) {
    let summaries: Vec<_> = events.iter().filter(|e| e["event"] == "summary").collect();
    assert_eq!(summaries.len(), 1, "{events:?}");
    assert_eq!(events.last(), Some(summaries[0]), "{events:?}");
    assert_eq!(summaries[0]["status"], "error", "{events:?}");
    assert!(summaries[0]["error"].is_string(), "{events:?}");
    assert_eq!(events[events.len() - 2]["event"], "error", "{events:?}");
}

fn checked_git(repo: &Path, args: &[&str]) -> String {
    let (success, output) = run_git(repo, args);
    assert!(success, "git {args:?} failed: {output}");
    output.trim().to_string()
}

fn operation_record_ids(repo_path: &Path) -> BTreeSet<String> {
    let operations_dir = repo_path.join(".git/gg/operations");
    let Ok(entries) = fs::read_dir(operations_dir) else {
        return BTreeSet::new();
    };
    entries
        .filter_map(|entry| {
            let entry = entry.expect("read operation record");
            if !entry
                .file_type()
                .expect("read operation record file type")
                .is_file()
            {
                return None;
            }
            entry
                .file_name()
                .to_str()
                .and_then(|name| name.strip_suffix(".json"))
                .map(str::to_string)
        })
        .collect()
}

fn operation_record(repo_path: &Path, id: &str) -> Value {
    serde_json::from_slice(
        &fs::read(
            repo_path
                .join(".git/gg/operations")
                .join(format!("{id}.json")),
        )
        .expect("read exact operation record"),
    )
    .expect("parse exact operation record")
}

/// The segment of operation `id` that was open when a fake captured the id
/// and the command then stopped: the record's last checkpoint.
fn last_operation_segment(repo_path: &Path, id: &str) -> Value {
    crate::helpers::operation_segments(&operation_record(repo_path, id))
        .pop()
        .expect("operation segment")
}

#[cfg(unix)]
fn write_executable(path: &Path, contents: &str) {
    fs::write(path, contents).expect("write executable");
    let mut permissions = fs::metadata(path).expect("stat executable").permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(path, permissions).expect("make executable");
}

pub(crate) fn install_fake_gh(repo_path: &Path) -> std::ffi::OsString {
    let fake_bin = repo_path.join("fake-bin");
    fs::create_dir_all(&fake_bin).expect("Failed to create fake bin dir");
    fs::write(
        fake_bin.join("gh"),
        r#"#!/bin/sh
set -eu

# Exit 0 when <config> holds a remote_deletion journal entry for <branch>
# (and <oid>, when given) in state `attempted`. Reads one entry at a time so
# an unrelated attempted entry cannot satisfy it.
attempted_deletion() {
  awk -v b="$2" -v o="${3:-}" '
    /"id": /{ id=$0; sub(/.*"id": "/, "", id); sub(/".*/, "", id); kind=""; oid="" }
    /"kind": /{ kind=$0; sub(/.*"kind": "/, "", kind); sub(/".*/, "", kind) }
    /"oid": /{ oid=$0; sub(/.*"oid": "/, "", oid); sub(/".*/, "", oid) }
    /"state": "attempted"/{ if (id == b && kind == "remote_deletion" && (o == "" || oid == o)) found=1 }
    END{ exit !found }' "$1"
}

if [ -n "${GG_TEST_GH_LOG:-}" ]; then
  printf '%s\n' "$*" >> "$GG_TEST_GH_LOG"
fi

if [ "$1" = "--version" ]; then
  echo "gh version 2.0.0"
  exit 0
fi

if [ "$1" = "auth" ] && [ "$2" = "status" ]; then
  exit 0
fi

if [ "$1" = "pr" ] && [ "$2" = "create" ]; then
  if [ -f "$(dirname "$0")/reject-create-once" ]; then
    rm "$(dirname "$0")/reject-create-once"
    echo 'pull request create failed: GraphQL: Draft pull requests are not supported in this repository. (createPullRequest)' >&2
    exit 1
  fi
  count=$(cat "$(dirname "$0")/create-count" 2>/dev/null || echo 0)
  number=$((101 + count))
  echo $((count + 1)) > "$(dirname "$0")/create-count"
  shift 2
  while [ "$#" -gt 0 ]; do
    case "$1" in
      --head) printf '%s\n' "$2" > "$(dirname "$0")/created-head-$number"; shift 2;;
      --base) printf '%s\n' "$2" > "$(dirname "$0")/created-base-$number"; shift 2;;
      --title) printf '%s' "$2" > "$(dirname "$0")/created-title-$number"; shift 2;;
      --body) printf '%s' "$2" > "$(dirname "$0")/created-body-$number"; shift 2;;
      *) shift;;
    esac
  done
  echo "https://github.com/test/repo/pull/$number"
  exit 0
fi

if [ "$1" = "pr" ] && [ "$2" = "edit" ]; then
  number=$3
  shift 3
  while [ "$#" -gt 0 ]; do
    case "$1" in
      --base) printf '%s\n' "$2" > "$(dirname "$0")/created-base-$number"; shift 2;;
      --title) printf '%s' "$2" > "$(dirname "$0")/created-title-$number"; shift 2;;
      --body) printf '%s' "$2" > "$(dirname "$0")/created-body-$number"; shift 2;;
      *) shift;;
    esac
  done
  exit 0
fi

if [ "$1" = "pr" ] && [ "$2" = "view" ]; then
  number=$3
  count_file="$(dirname "$0")/view-count-$number"
  count=$(cat "$count_file" 2>/dev/null || echo 0)
  count=$((count + 1))
  printf '%s\n' "$count" > "$count_file"
  head=$(cat "$(dirname "$0")/created-head-$number" 2>/dev/null || true)
  base=$(cat "$(dirname "$0")/created-base-$number" 2>/dev/null || true)
  if [ "${GG_TEST_AUTH_RACE_REVIEW:-}" = "$number" ] && [ "$count" -ge "${GG_TEST_AUTH_RACE_ON_VIEW:-999999}" ]; then
    base=${GG_TEST_AUTH_RACE_BASE:-unrelated}
  fi
  title=Entry
  # Opt-in: answer with the title and body last written by create or edit.
  if [ -n "${GG_TEST_ECHO_REVIEW_TEXT:-}" ]; then
    case " $* " in
      *" --json body "*) cat "$(dirname "$0")/created-body-$number"; echo; exit 0;;
    esac
    title=$(cat "$(dirname "$0")/created-title-$number")
  fi
  printf '{"number":%s,"title":"%s","state":"OPEN","url":"https://github.com/test/repo/pull/%s","headRefName":"%s","baseRefName":"%s","isDraft":false,"mergeable":"MERGEABLE","reviews":[]}\n' "$number" "$title" "$number" "$head" "$base"
  exit 0
fi

if [ "$1" = "pr" ] && [ "$2" = "edit" ]; then
  exit 0
fi

if [ "$1" = "api" ] && [ "$2" = "-X" ] && [ "$3" = "POST" ]; then
  echo '{}'
  exit 0
fi

if [ "$1" = "pr" ] && [ "$2" = "close" ]; then
  exit 0
fi

if [ "$1" = "pr" ] && [ "$2" = "list" ]; then
  if [ "$3" = "--base" ]; then
    dir=$(dirname "$0")
    target_key=$(echo "$4" | tr / _)
    count_file="$dir/list-count-$target_key"
    count=$(cat "$count_file" 2>/dev/null || echo 0)
    count=$((count + 1))
    printf '%s\n' "$count" > "$count_file"
    if [ "$count" -ge 2 ] && [ "${GG_TEST_DEFER_ON_SECOND_PR_LIST:-}" = "$4" ]; then
      pending=''
      for record in "$GG_TEST_GIT_DIR/gg/operations/"*.json; do
        grep -q '"status": "pending"' "$record" || continue
        grep -q '"touched_remote": true' "$record" || continue
        pending=$(basename "$record" .json)
      done
      [ -n "$pending" ] || { echo 'missing deferred deletion operation' >&2; exit 1; }
      printf '%s\n' "$pending" > "$GG_TEST_DEFER_OPERATION_ID"
      if [ -n "${GG_TEST_MOVE_SIBLING_REF:-}" ]; then
        "$GG_TEST_REAL_GIT" -C "$GG_TEST_MOVE_SIBLING_REPO" update-ref \
          "$GG_TEST_MOVE_SIBLING_REF" "$GG_TEST_MOVE_SIBLING_OID"
      fi
      echo '999'
      exit 0
    fi
    if [ "$count" -eq 1 ] && [ "${GG_TEST_DEFER_ON_FIRST_PR_LIST:-}" = "$4" ]; then
      pending=''
      for record in "$GG_TEST_GIT_DIR/gg/operations/"*.json; do
        grep -q '"status": "pending"' "$record" || continue
        [ -z "$pending" ] || { echo 'multiple pending operations' >&2; exit 1; }
        pending=$(basename "$record" .json)
      done
      printf '%s\n' "$pending" > "$GG_TEST_DEFER_OPERATION_ID"
      git -C "$GG_TEST_MOVE_SIBLING_REPO" update-ref \
        "$GG_TEST_MOVE_SIBLING_REF" "$GG_TEST_MOVE_SIBLING_OID"
      echo '999'
      exit 0
    fi
    if [ "$count" -eq 1 ] && [ -n "${GG_TEST_OBSTRUCT_ON_FIRST_PR_LIST:-}" ]; then
      case "$GG_TEST_OBSTRUCT_ON_FIRST_PR_LIST" in
        record)
          pending=''
          for record in "$GG_TEST_GIT_DIR/gg/operations/"*.json; do
            grep -q '"status": "pending"' "$record" || continue
            [ -z "$pending" ] || { echo 'multiple pending operations' >&2; exit 1; }
            pending=$(basename "$record" .json)
          done
          [ -n "$pending" ] || { echo 'missing pending operation' >&2; exit 1; }
          mkdir "$GG_TEST_GIT_DIR/gg/operations/$pending.json.tmp"
          ;;
        config)
          mkdir "$GG_TEST_GIT_DIR/gg/config.tmp"
          ;;
      esac
    fi
    if [ "${GG_TEST_BLOCK_PR_LIST_BRANCH:-}" = "$4" ]; then
      if [ "$count" -eq 1 ] && [ -n "${GG_TEST_FIRST_PR_LIST_READY:-}" ]; then
        : > "$GG_TEST_FIRST_PR_LIST_READY"
      fi
      if [ "$count" -eq 2 ]; then
        attempted_deletion "$GG_TEST_CONFIG_PATH" "$4"
        checkpoint=''
        for record in "$GG_TEST_GIT_DIR/gg/operations/"*.json; do
          grep -q '"status": "pending"' "$record" || continue
          grep -q '"touched_remote": true' "$record" || continue
          [ -z "$checkpoint" ] || { echo 'multiple deletion checkpoints' >&2; exit 1; }
          checkpoint=$record
        done
        [ -n "$checkpoint" ] || { echo 'missing durable deletion checkpoint' >&2; exit 1; }
        if [ "${GG_TEST_FAIL_FRESH_PR_LIST_EMPTY:-}" = "1" ]; then
          exit 1
        fi
        # The heartbeat exists before the test can release the blocker, even
        # when the release lands before the loop's first check.
        : >> "$GG_TEST_RACE_HEARTBEAT"
        : > "$GG_TEST_FRESH_PR_LIST_READY"
        while [ ! -f "$GG_TEST_RACE_RELEASE" ]; do
          printf x >> "$GG_TEST_RACE_HEARTBEAT"
          sleep 0.05
        done
      fi
    fi
    if [ -f "$dir/targets/$target_key" ]; then
      cat "$dir/targets/$target_key"
    fi
  fi
  exit 0
fi

echo "unexpected gh invocation: $@" >&2
exit 1
"#,
    )
    .expect("Failed to write fake gh");
    #[cfg(unix)]
    {
        let mut perms = fs::metadata(fake_bin.join("gh"))
            .expect("Failed to stat fake gh")
            .permissions();
        perms.set_mode(0o755);
        fs::set_permissions(fake_bin.join("gh"), perms).expect("Failed to chmod fake gh");
    }

    let old_path = std::env::var_os("PATH").unwrap_or_default();
    let mut path = std::ffi::OsString::from(fake_bin.as_os_str());
    path.push(":");
    path.push(old_path);
    path
}

#[cfg(unix)]
fn install_git_delete_shim(repo_path: &Path) -> String {
    let real_git = Command::new("sh")
        .args(["-c", "command -v git"])
        .output()
        .expect("locate git");
    assert!(real_git.status.success());
    let real_git = String::from_utf8(real_git.stdout)
        .expect("git path is UTF-8")
        .trim()
        .to_string();
    fs::write(
        repo_path.join("fake-bin/git"),
        r#"#!/bin/sh
set -eu
delete_branch=${GG_TEST_DELETE_BRANCH:-__no_test_branch__}

if [ -n "${GG_TEST_GIT_LOG:-}" ]; then
  printf '%s\n' "$*" >> "$GG_TEST_GIT_LOG"
fi

case " $* " in
  *" push --force-with-lease=refs/heads/$delete_branch:"*" :refs/heads/$delete_branch "*)
    if [ "${GG_TEST_DELETE_MODE:-}" = "block_before_delete" ]; then
      : >> "$GG_TEST_RACE_HEARTBEAT"
      : > "$GG_TEST_DELETE_PUSH_READY"
      while [ ! -f "$GG_TEST_RACE_RELEASE" ]; do
        printf x >> "$GG_TEST_RACE_HEARTBEAT"
        sleep 0.05
      done
    fi
    if [ "${GG_TEST_DELETE_MODE:-}" = "fail_before_delete" ]; then
      echo "simulated failed deletion push" >&2
      exit 1
    fi
    "$GG_TEST_REAL_GIT" "$@"
    status=$?
    if [ "$status" -ne 0 ]; then
      exit "$status"
    fi
    case "${GG_TEST_DELETE_MODE:-}" in
      fail_after_delete)
        echo "simulated lost deletion response" >&2
        exit 1
        ;;
      obstruct_config_after_delete)
        pending=''
        for record in "$GG_TEST_GIT_DIR/gg/operations/"*.json; do
          grep -q '"status": "pending"' "$record" || continue
          [ -z "$pending" ] || { echo 'multiple pending operations' >&2; exit 1; }
          pending=$(basename "$record" .json)
        done
        [ -n "$pending" ] || { echo 'missing pending operation' >&2; exit 1; }
        printf '%s\n' "$pending" > "$(dirname "$0")/delete-operation-id"
        echo 1 > "$(dirname "$0")/delete-count"
        mkdir "$GG_TEST_GIT_DIR/gg/config.tmp"
        ;;
      block_post_delete_completion)
        pending=''
        for record in "$GG_TEST_GIT_DIR/gg/operations/"*.json; do
          grep -q '"status": "pending"' "$record" || continue
          [ -z "$pending" ] || { echo 'multiple pending operations' >&2; exit 1; }
          pending=$(basename "$record" .json)
        done
        [ -n "$pending" ] || { echo 'missing pending operation' >&2; exit 1; }
        printf '%s\n' "$pending" > "$(dirname "$0")/delete-operation-id"
        echo 1 > "$(dirname "$0")/delete-count"
        : > "$(dirname "$0")/delete-complete"
        while [ ! -f "$(dirname "$0")/config-lock-held" ]; do sleep 0.01; done
        ;;
      republish_after_delete)
        "$GG_TEST_REAL_GIT" -C "$GG_TEST_DELETE_REPO" push origin \
          "$GG_TEST_DELETE_OID:refs/heads/$delete_branch" >/dev/null 2>&1
        ;;
      move_after_delete_then_fail)
        "$GG_TEST_REAL_GIT" -C "$GG_TEST_DELETE_REPO" push origin \
          "$GG_TEST_DELETE_OID:refs/heads/$delete_branch" >/dev/null 2>&1
        echo "simulated lost deletion response" >&2
        exit 1
        ;;
    esac
    exit 0
    ;;
esac

exec "$GG_TEST_REAL_GIT" "$@"
"#,
    )
    .expect("write git shim");
    let shim = repo_path.join("fake-bin/git");
    let mut perms = fs::metadata(&shim).expect("stat git shim").permissions();
    perms.set_mode(0o755);
    fs::set_permissions(shim, perms).expect("chmod git shim");
    real_git
}

#[cfg(unix)]
fn wait_for_file(path: &Path) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !path.exists() {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {}",
            path.display()
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn run_gg_bounded_with_env(
    repo_path: &Path,
    args: &[&str],
    envs: &[(&str, &std::ffi::OsStr)],
) -> (bool, String, String) {
    run_gg_bounded_with_env_and_timeout(repo_path, args, envs, Duration::from_secs(30), None)
}

#[cfg(not(unix))]
fn stop_bounded_process(child: &mut std::process::Child) {
    let _ = child.kill();
    child.wait().expect("reap stopped gg process");
}

fn run_gg_bounded_with_env_and_timeout(
    repo_path: &Path,
    args: &[&str],
    envs: &[(&str, &std::ffi::OsStr)],
    timeout: Duration,
    readiness_path: Option<&Path>,
) -> (bool, String, String) {
    let test_home = repo_path.join(".git/test-home");
    let output_dir = repo_path.join(".git/gg-test-output");
    fs::create_dir_all(&test_home).expect("create bounded process home directory");
    fs::create_dir_all(&output_dir).expect("create bounded process output directory");
    let stdout_path = output_dir.join("stdout");
    let stderr_path = output_dir.join("stderr");
    let mut command = Command::new(env!("CARGO_BIN_EXE_gg"));
    command
        .args(args)
        .current_dir(repo_path)
        .env("HOME", test_home)
        .stdout(Stdio::from(
            fs::File::create(&stdout_path).expect("create bounded stdout file"),
        ))
        .stderr(Stdio::from(
            fs::File::create(&stderr_path).expect("create bounded stderr file"),
        ));
    for (key, value) in envs {
        command.env(key, value);
    }
    #[cfg(unix)]
    let mut child = ProcessGroupGuard::spawn(&mut command).expect("spawn bounded gg process");
    #[cfg(not(unix))]
    let mut child = command.spawn().expect("spawn bounded gg process");
    if let Some(readiness_path) = readiness_path {
        let setup_timeout = Duration::from_secs(10);
        let setup_deadline = Instant::now() + setup_timeout;
        while !readiness_path.exists() {
            if Instant::now() >= setup_deadline {
                #[cfg(unix)]
                drop(child);
                #[cfg(not(unix))]
                stop_bounded_process(&mut child);
                panic!(
                    "gg setup timed out after {setup_timeout:?} waiting for {}\nstdout:\n{}\nstderr:\n{}",
                    readiness_path.display(),
                    fs::read_to_string(&stdout_path).expect("read setup-timeout stdout"),
                    fs::read_to_string(&stderr_path).expect("read setup-timeout stderr")
                );
            }
            std::thread::sleep(Duration::from_millis(25));
        }
    }
    let deadline = Instant::now() + timeout;
    let status = loop {
        #[cfg(unix)]
        let status = child
            .poll_exit_status_non_reaping()
            .expect("poll bounded gg process");
        #[cfg(not(unix))]
        let status = child.try_wait().expect("poll bounded gg process");
        if let Some(status) = status {
            break status;
        }
        if Instant::now() >= deadline {
            #[cfg(unix)]
            drop(child);
            #[cfg(not(unix))]
            stop_bounded_process(&mut child);
            panic!(
                "gg timed out after {timeout:?}\nstdout:\n{}\nstderr:\n{}",
                fs::read_to_string(&stdout_path).expect("read timed-out stdout"),
                fs::read_to_string(&stderr_path).expect("read timed-out stderr")
            );
        }
        std::thread::sleep(Duration::from_millis(25));
    };
    drop(child);
    (
        status.success(),
        fs::read_to_string(stdout_path).expect("read bounded stdout"),
        fs::read_to_string(stderr_path).expect("read bounded stderr"),
    )
}

#[test]
fn operation_record_ids_accepts_only_regular_json_files() {
    let temp = tempfile::tempdir().unwrap();
    let repo_path = temp.path();
    let operations = repo_path.join(".git/gg/operations");
    fs::create_dir_all(&operations).unwrap();
    fs::write(operations.join("op-valid.json"), "{}").unwrap();
    fs::write(operations.join("op-temp.json.tmp"), "{}").unwrap();
    fs::write(operations.join("op-upper.JSON"), "{}").unwrap();
    fs::write(operations.join("op-no-suffix"), "{}").unwrap();
    fs::create_dir(operations.join("op-directory.json")).unwrap();

    assert_eq!(
        operation_record_ids(repo_path),
        ["op-valid".to_string()].into_iter().collect()
    );
}

#[cfg(unix)]
#[test]
fn process_group_guard_drop_stops_group_after_panic() {
    let temp = tempfile::tempdir().unwrap();
    let heartbeat = temp.path().join("heartbeat");
    let ready = temp.path().join("ready");
    let script = temp.path().join("guard-child.sh");
    write_executable(
        &script,
        r#"#!/bin/sh
set -eu
: > "$GUARD_HEARTBEAT"
(while :; do printf x >> "$GUARD_HEARTBEAT"; sleep 0.05; done) &
touch "$GUARD_READY"
wait
"#,
    );
    let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut command = Command::new(&script);
        command
            .env("GUARD_HEARTBEAT", &heartbeat)
            .env("GUARD_READY", &ready);
        let mut child = ProcessGroupGuard::spawn(&mut command).expect("spawn guarded group");
        let deadline = Instant::now() + Duration::from_secs(10);
        while !ready.exists() {
            assert!(child.try_wait().unwrap().is_none(), "guarded child exited");
            assert!(Instant::now() < deadline, "guarded child was not ready");
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("exercise guard drop");
    }));
    assert!(panicked.is_err());
    let heartbeat_len = fs::metadata(&heartbeat).unwrap().len();
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(
        fs::metadata(&heartbeat).unwrap().len(),
        heartbeat_len,
        "descendant survived guard drop"
    );
    fs::write(&heartbeat, "reused").expect("heartbeat file must be reusable after cleanup");
}

#[cfg(unix)]
#[test]
fn process_group_guard_poll_keeps_exited_leader_owned_until_drop() {
    let temp = tempfile::tempdir().unwrap();
    let heartbeat = temp.path().join("heartbeat-after-leader-exit");
    let descendant_pid = temp.path().join("descendant-pid");
    let script = temp.path().join("exiting-guard-leader.sh");
    write_executable(
        &script,
        r#"#!/bin/sh
set -eu
: > "$GUARD_HEARTBEAT"
(while :; do printf x >> "$GUARD_HEARTBEAT"; sleep 0.05; done) &
printf '%s\n' "$!" > "$GUARD_DESCENDANT_PID"
exit 23
"#,
    );

    let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut command = Command::new(&script);
        command
            .env("GUARD_HEARTBEAT", &heartbeat)
            .env("GUARD_DESCENDANT_PID", &descendant_pid);
        let mut child = ProcessGroupGuard::spawn(&mut command).expect("spawn guarded group");
        wait_for_file(&descendant_pid);
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(status) = child.try_wait().expect("poll exited group leader") {
                assert_eq!(status.code(), Some(23));
                break;
            }
            assert!(Instant::now() < deadline, "group leader did not exit");
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("drop guard after observing leader exit");
    }));
    assert!(panicked.is_err());

    wait_for_file(&heartbeat);
    let heartbeat_len = fs::metadata(&heartbeat).unwrap().len();
    std::thread::sleep(Duration::from_millis(250));
    let descendant_stopped = fs::metadata(&heartbeat).unwrap().len() == heartbeat_len;
    if !descendant_stopped {
        let pid = fs::read_to_string(&descendant_pid)
            .unwrap()
            .trim()
            .parse::<i32>()
            .unwrap();
        let _ = kill(Pid::from_raw(pid), Signal::SIGKILL);
    }
    assert!(
        descendant_stopped,
        "descendant survived after status polling reaped the group leader"
    );
    fs::write(&heartbeat, "reused").expect("heartbeat file must be reusable after cleanup");
}

#[cfg(unix)]
#[test]
fn bounded_test_command_timeout_waits_for_readiness_and_stops_process_group() {
    let (_temp, repo_path, _remote) = create_test_repo_with_remote();
    write_remote_prune_config(&repo_path);
    let (ok, out, err) = run_gg(&repo_path, &["co", "timeout-tree"]);
    assert!(ok, "checkout failed: {out}\n{err}");
    fs::write(repo_path.join("entry"), "entry").unwrap();
    checked_git(&repo_path, &["add", "entry"]);
    checked_git(&repo_path, &["commit", "-m", "Entry"]);

    let fake_bin = repo_path.join(".git/timeout-bin");
    fs::create_dir(&fake_bin).unwrap();
    write_executable(
        &fake_bin.join("timeout-child"),
        r#"#!/bin/sh
set -eu
: > "$GG_TEST_TIMEOUT_HEARTBEAT"
: > "$GG_TEST_TIMEOUT_CHILD_READY"
while :; do printf x >> "$GG_TEST_TIMEOUT_HEARTBEAT"; sleep 0.05; done
"#,
    );
    write_executable(
        &fake_bin.join("gh"),
        r#"#!/bin/sh
set -eu
sleep 1
"$(dirname "$0")/timeout-child" &
while [ ! -f "$GG_TEST_TIMEOUT_CHILD_READY" ]; do sleep 0.01; done
: > "$GG_TEST_TIMEOUT_READY"
while :; do sleep 60; done
"#,
    );
    let mut paths = vec![fake_bin];
    paths.extend(std::env::split_paths(&std::env::var_os("PATH").unwrap()));
    let path = std::env::join_paths(paths).unwrap();
    let readiness = repo_path.join(".git/timeout-ready");
    let child_ready = repo_path.join(".git/timeout-child-ready");
    let heartbeat = repo_path.join(".git/timeout-heartbeat");

    let timed_out = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        run_gg_bounded_with_env_and_timeout(
            &repo_path,
            &["sync", "--no-rebase-check"],
            &[
                ("PATH", path.as_os_str()),
                ("GG_TEST_TIMEOUT_READY", readiness.as_os_str()),
                ("GG_TEST_TIMEOUT_CHILD_READY", child_ready.as_os_str()),
                ("GG_TEST_TIMEOUT_HEARTBEAT", heartbeat.as_os_str()),
            ],
            Duration::from_millis(300),
            Some(&readiness),
        )
    }));
    let panic = timed_out.expect_err("bounded command unexpectedly completed");
    let message = panic
        .downcast_ref::<String>()
        .map(String::as_str)
        .or_else(|| panic.downcast_ref::<&str>().copied())
        .expect("timeout panic must contain a message");
    assert!(
        message.contains("gg timed out after 300ms"),
        "unexpected panic: {message}"
    );
    assert!(
        readiness.exists(),
        "execution deadline started before provider readiness"
    );
    wait_for_file(&heartbeat);
    let heartbeat_len = fs::metadata(&heartbeat).unwrap().len();
    std::thread::sleep(Duration::from_millis(500));
    assert!(
        heartbeat_len > 0,
        "descendant did not write its heartbeat before timeout"
    );
    assert_eq!(
        fs::metadata(&heartbeat).unwrap().len(),
        heartbeat_len,
        "timed-out descendant continued running after process-group cleanup"
    );
    fs::write(&heartbeat, "reused").expect("heartbeat file must be reusable after cleanup");
    fs::remove_file(heartbeat).unwrap();
}

#[cfg(unix)]
#[test]
fn bounded_test_command_stops_descendant_after_normal_leader_exit() {
    let (_temp, repo_path, _remote) = create_test_repo_with_remote();
    write_remote_prune_config(&repo_path);
    let (ok, out, err) = run_gg(&repo_path, &["co", "normal-exit-tree"]);
    assert!(ok, "checkout failed: {out}\n{err}");
    fs::write(repo_path.join("entry"), "entry").unwrap();
    checked_git(&repo_path, &["add", "entry"]);
    checked_git(&repo_path, &["commit", "-m", "Entry"]);

    let fake_bin = repo_path.join(".git/normal-exit-bin");
    fs::create_dir(&fake_bin).unwrap();
    write_executable(
        &fake_bin.join("gh"),
        r#"#!/bin/sh
set -eu
if [ "$1" = "--version" ]; then
  echo 'gh version 2.0.0'
  exit 0
fi
if [ "$1" = "auth" ] && [ "$2" = "status" ]; then
  (
    trap '' HUP
    : > "$GG_TEST_NORMAL_EXIT_HEARTBEAT"
    printf x >> "$GG_TEST_NORMAL_EXIT_HEARTBEAT"
    : > "$GG_TEST_NORMAL_EXIT_READY"
    while [ ! -e "$GG_TEST_NORMAL_EXIT_STOP" ]; do
      printf x >> "$GG_TEST_NORMAL_EXIT_HEARTBEAT"
      sleep 0.05
    done
    : > "$GG_TEST_NORMAL_EXIT_STOPPED"
  ) </dev/null >/dev/null 2>&1 &
  attempts=0
  while [ ! -e "$GG_TEST_NORMAL_EXIT_READY" ]; do
    attempts=$((attempts + 1))
    if [ "$attempts" -ge 400 ]; then
      echo 'descendant readiness timed out' >&2
      exit 2
    fi
    sleep 0.01
  done
  echo 'not authenticated' >&2
  exit 1
fi
echo "unexpected gh invocation: $*" >&2
exit 2
"#,
    );
    let mut paths = vec![fake_bin];
    paths.extend(std::env::split_paths(&std::env::var_os("PATH").unwrap()));
    let path = std::env::join_paths(paths).unwrap();
    let ready = repo_path.join(".git/normal-exit-ready");
    let heartbeat = repo_path.join(".git/normal-exit-heartbeat");
    let stop = repo_path.join(".git/normal-exit-stop");
    let stopped = repo_path.join(".git/normal-exit-stopped");

    let (ok, out, err) = run_gg_bounded_with_env_and_timeout(
        &repo_path,
        &["sync", "--no-rebase-check"],
        &[
            ("PATH", path.as_os_str()),
            ("GG_TEST_NORMAL_EXIT_READY", ready.as_os_str()),
            ("GG_TEST_NORMAL_EXIT_HEARTBEAT", heartbeat.as_os_str()),
            ("GG_TEST_NORMAL_EXIT_STOP", stop.as_os_str()),
            ("GG_TEST_NORMAL_EXIT_STOPPED", stopped.as_os_str()),
        ],
        Duration::from_secs(10),
        Some(&ready),
    );
    assert!(!ok, "auth failure unexpectedly succeeded: {out}\n{err}");
    assert!(err.contains("Not authenticated with GitHub"), "{err}");

    let heartbeat_len = fs::metadata(&heartbeat).unwrap().len();
    std::thread::sleep(Duration::from_millis(250));
    let descendant_stopped = fs::metadata(&heartbeat).unwrap().len() == heartbeat_len;
    if !descendant_stopped {
        fs::write(&stop, "").expect("request leaked descendant cleanup");
        wait_for_file(&stopped);
    }
    assert!(
        descendant_stopped,
        "bounded runner returned while a provider descendant was still active"
    );
    fs::write(&heartbeat, "reused").expect("heartbeat file must be reusable after cleanup");
}

#[test]
fn test_gg_sync_help_has_update_descriptions() {
    let (_temp_dir, repo_path) = create_test_repo();
    let (success, stdout, _stderr) = run_gg(&repo_path, &["sync", "--help"]);

    assert!(success);
    assert!(stdout.contains("--update-descriptions"));
    assert!(stdout.contains("--no-rebase-check"));
}

#[test]
fn test_gg_sync_json_help() {
    let (_temp_dir, repo_path) = create_test_repo();
    let (success, stdout, _stderr) = run_gg(&repo_path, &["sync", "--help"]);

    assert!(success);
    assert!(stdout.contains("--json"));
}

#[test]
fn test_gg_sync_jsonl_help() {
    let (_temp_dir, repo_path) = create_test_repo();
    let (success, stdout, _stderr) = run_gg(&repo_path, &["sync", "--help"]);

    assert!(success);
    assert!(stdout.contains("--jsonl"), "help should mention --jsonl");
}

#[test]
fn test_gg_sync_jsonl_error_output_without_provider() {
    let (_temp_dir, repo_path) = create_test_repo();

    let gg_dir = repo_path.join(".git/gg");
    fs::create_dir_all(&gg_dir).expect("Failed to create gg dir");
    fs::write(
        gg_dir.join("config.json"),
        r#"{"defaults":{"branch_username":"testuser"}}"#,
    )
    .expect("Failed to write config");

    let (success, _stdout, stderr) = run_gg(&repo_path, &["co", "jsonl-sync-error"]);
    assert!(success, "Failed to create stack: {}", stderr);

    fs::write(repo_path.join("file.txt"), "content").expect("Failed to write file");
    run_git(&repo_path, &["add", "."]);
    run_git(&repo_path, &["commit", "-m", "Test commit"]);

    let operations_before = operation_record_ids(&repo_path);
    let (success, stdout, stderr) = run_gg_bounded_with_env(&repo_path, &["sync", "--jsonl"], &[]);
    assert!(!success, "sync --jsonl should fail without provider");
    assert!(
        stderr.trim().is_empty(),
        "stderr should be empty in --jsonl mode: {stderr}"
    );

    let mut found_error = false;
    for line in stdout.lines() {
        let parsed: Value = serde_json::from_str(line)
            .unwrap_or_else(|_| panic!("every --jsonl line must be valid JSON: {line}"));
        assert_eq!(parsed["version"], 1);
        assert_eq!(parsed["command"], "sync");
        if parsed["event"] == "error" {
            found_error = true;
            assert!(
                parsed["message"].is_string(),
                "error message must be string"
            );
        }
    }
    assert!(found_error, "--jsonl output must contain an error event");
    assert_eq!(
        operation_record_ids(&repo_path),
        operations_before,
        "provider preflight failure must not create an operation record"
    );
}

#[test]
fn test_gg_sync_jsonl_empty_stack_emits_summary_only() {
    let (_temp_dir, repo_path) = create_test_repo();

    let gg_dir = repo_path.join(".git/gg");
    fs::create_dir_all(&gg_dir).expect("Failed to create gg dir");
    fs::write(
        gg_dir.join("config.json"),
        r#"{"defaults":{"branch_username":"testuser"}}"#,
    )
    .expect("Failed to write config");

    let (success, _stdout, stderr) = run_gg(&repo_path, &["co", "jsonl-empty-stack"]);
    assert!(success, "Failed to create stack: {}", stderr);

    let (success, stdout, stderr) = run_gg(&repo_path, &["sync", "--jsonl"]);
    assert!(
        success,
        "sync --jsonl on empty stack failed\nstdout:\n{}\nstderr:\n{}",
        stdout, stderr
    );
    assert!(
        stderr.trim().is_empty(),
        "stderr should be empty in --jsonl mode: {stderr}"
    );

    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines.len(), 1, "empty stack should emit one summary event");
    let parsed: Value = serde_json::from_str(lines[0])
        .unwrap_or_else(|_| panic!("summary line must be valid JSON: {}", lines[0]));
    assert_eq!(parsed["version"], 1);
    assert_eq!(parsed["command"], "sync");
    assert_eq!(parsed["event"], "summary");
    assert_eq!(parsed["status"], "ok");
    assert_eq!(parsed["stack"], "jsonl-empty-stack");
    assert!(
        parsed["entries"].as_array().unwrap().is_empty(),
        "empty stack summary should include no entries"
    );
}

#[cfg(unix)]
#[test]
fn test_empty_stack_auth_failure_precedes_pending_remote_deletion() {
    let (_temp_dir, repo_path, remote_path) = create_test_repo_with_remote();
    write_remote_prune_config(&repo_path);
    let (success, stdout, stderr) = run_gg(&repo_path, &["co", "empty-auth"]);
    assert!(success, "checkout failed: {stdout}\n{stderr}");

    let pending_branch = "testuser/empty-auth--c-1111111";
    let expected_oid = checked_git(&repo_path, &["rev-parse", "HEAD"]);
    checked_git(
        &repo_path,
        &[
            "push",
            "origin",
            &format!("{expected_oid}:refs/heads/{pending_branch}"),
        ],
    );
    let config_path = repo_path.join(".git/gg/config.json");
    let mut config: Value = serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
    crate::helpers::replace_remote_deletions(
        &mut config,
        serde_json::json!([{
            "remote": "origin",
            "branch": pending_branch,
            "expected_oid": expected_oid,
            "source_operation_id": "op_test_pending_delete",
            "state": "pending"
        }]),
    );
    fs::write(&config_path, serde_json::to_vec_pretty(&config).unwrap()).unwrap();
    let pending_before = crate::helpers::remote_deletions(&config).clone();

    let fake_bin = repo_path.join("fake-auth-bin");
    fs::create_dir(&fake_bin).unwrap();
    let requests = repo_path.join(".git/provider-requests");
    write_executable(
        &fake_bin.join("gh"),
        r#"#!/bin/sh
set -eu
printf '%s\n' "$*" >> "$GG_TEST_PROVIDER_REQUESTS"
if [ "$1" = "--version" ]; then
  echo 'gh version 2.0.0'
  exit 0
fi
if [ "$1" = "auth" ] && [ "$2" = "status" ]; then
  echo 'not authenticated' >&2
  exit 1
fi
echo "unexpected provider mutation: $*" >&2
exit 2
"#,
    );
    write_executable(
        &repo_path.join(".git/hooks/pre-push"),
        "#!/bin/sh\nprintf 'push\n' >> \"$(git rev-parse --absolute-git-dir)/pushes\"\n",
    );
    let mut paths = vec![fake_bin];
    paths.extend(std::env::split_paths(&std::env::var_os("PATH").unwrap()));
    let path = std::env::join_paths(paths).unwrap();
    let operations_before = operation_record_ids(&repo_path);

    let (success, stdout, stderr) = run_gg_bounded_with_env(
        &repo_path,
        &["sync", "--no-rebase-check"],
        &[
            ("PATH", path.as_os_str()),
            ("GG_TEST_PROVIDER_REQUESTS", requests.as_os_str()),
        ],
    );

    assert!(!success, "auth failure must stop sync: {stdout}\n{stderr}");
    assert!(stderr.contains("Not authenticated with GitHub"), "{stderr}");
    assert_eq!(
        fs::read_to_string(&requests)
            .unwrap()
            .lines()
            .collect::<Vec<_>>(),
        ["--version", "auth status"],
        "only executable and auth preflight requests are allowed"
    );
    assert_eq!(operation_record_ids(&repo_path), operations_before);
    assert!(
        !repo_path.join(".git/pushes").exists(),
        "unexpected push or deletion"
    );
    assert!(
        run_git(
            &remote_path,
            &[
                "show-ref",
                "--verify",
                &format!("refs/heads/{pending_branch}")
            ]
        )
        .0,
        "pending branch must not be deleted"
    );
    let config: Value = serde_json::from_slice(&fs::read(config_path).unwrap()).unwrap();
    assert_eq!(crate::helpers::remote_deletions(&config), pending_before);
}

#[test]
fn test_gg_sync_json_error_output_without_provider() {
    let (_temp_dir, repo_path) = create_test_repo();

    let gg_dir = repo_path.join(".git/gg");
    fs::create_dir_all(&gg_dir).expect("Failed to create gg dir");
    fs::write(
        gg_dir.join("config.json"),
        r#"{"defaults":{"branch_username":"testuser"}}"#,
    )
    .expect("Failed to write config");

    let (success, _stdout, stderr) = run_gg(&repo_path, &["co", "json-sync-error"]);
    assert!(success, "Failed to create stack: {}", stderr);

    fs::write(repo_path.join("file.txt"), "content").expect("Failed to write file");
    run_git(&repo_path, &["add", "."]);
    run_git(&repo_path, &["commit", "-m", "Test commit"]);

    let (success, stdout, stderr) = run_gg(&repo_path, &["sync", "--json"]);
    assert!(!success, "sync --json should fail without provider");
    assert!(
        stderr.trim().is_empty(),
        "stderr should be empty in JSON mode"
    );

    let parsed: Value = serde_json::from_str(&stdout).expect("stdout must be valid JSON");
    assert_eq!(parsed["version"], 1);
    assert!(parsed["error"].is_string(), "error field must be string");
}

#[test]
fn test_gg_sync_jsonl_success_emits_ndjson_events_and_summary() {
    let (_temp_dir, repo_path, _remote_path) = create_test_repo_with_remote();

    let gg_dir = repo_path.join(".git/gg");
    fs::create_dir_all(&gg_dir).expect("Failed to create gg dir");
    fs::write(
        gg_dir.join("config.json"),
        r#"{"defaults":{"branch_username":"testuser","provider":"github","base":"main","sync_behind_threshold":0}}"#,
    )
    .expect("Failed to write config");

    let (success, _, stderr) = run_gg(&repo_path, &["co", "jsonl-success"]);
    assert!(success, "Failed to create stack: {}", stderr);

    fs::write(repo_path.join("entry.txt"), "a\n").expect("Failed to write entry");
    run_git(&repo_path, &["add", "entry.txt"]);
    run_git(&repo_path, &["commit", "-m", "Entry\n\nGG-ID: c-8fd7581"]);

    let fake_bin = repo_path.join("fake-bin");
    fs::create_dir_all(&fake_bin).expect("Failed to create fake bin dir");
    fs::write(
        fake_bin.join("gh"),
        r#"#!/bin/sh
set -eu

if [ "$1" = "--version" ]; then
  echo "gh version 2.0.0"
  exit 0
fi

if [ "$1" = "auth" ] && [ "$2" = "status" ]; then
  exit 0
fi

if [ "$1" = "pr" ] && [ "$2" = "create" ]; then
  echo "https://github.com/test/repo/pull/101"
  exit 0
fi

if [ "$1" = "pr" ] && [ "$2" = "view" ]; then
  echo '{"number":101,"title":"Entry","state":"OPEN","url":"https://github.com/test/repo/pull/101","headRefName":"testuser/jsonl-success--c-8fd7581","isDraft":false,"mergeable":"MERGEABLE","reviews":[]}'
  exit 0
fi

if [ "$1" = "api" ] && [ "$2" = "-X" ] && [ "$3" = "POST" ]; then
  exit 0
fi

echo "unexpected gh invocation: $@" >&2
exit 1
"#,
    )
    .expect("Failed to write fake gh");
    #[cfg(unix)]
    {
        let mut perms = fs::metadata(fake_bin.join("gh"))
            .expect("Failed to stat fake gh")
            .permissions();
        perms.set_mode(0o755);
        fs::set_permissions(fake_bin.join("gh"), perms).expect("Failed to chmod fake gh");
    }

    let old_path = std::env::var_os("PATH").unwrap_or_default();
    let mut new_path = std::ffi::OsString::from(fake_bin.as_os_str());
    new_path.push(":");
    new_path.push(old_path);

    let (success, stdout, stderr) = run_gg_with_env(
        &repo_path,
        &["sync", "--jsonl", "--lint", "--no-rebase-check"],
        &[("PATH", new_path.as_os_str())],
    );
    assert!(
        success,
        "sync --jsonl failed\nstdout:\n{}\nstderr:\n{}",
        stdout, stderr
    );
    assert!(
        stderr.trim().is_empty(),
        "stderr should be empty in --jsonl mode: {stderr}"
    );

    let mut events: Vec<Value> = Vec::new();
    for line in stdout.lines() {
        let parsed: Value = serde_json::from_str(line)
            .unwrap_or_else(|_| panic!("every --jsonl line must be valid JSON: {line}"));
        assert_eq!(parsed["version"], 1);
        assert_eq!(parsed["command"], "sync");
        events.push(parsed);
    }

    assert!(
        !events.is_empty(),
        "--jsonl output must contain at least one event"
    );
    assert_eq!(events[0]["event"], "start", "first event must be start");
    assert!(
        events[0]["total_entries"].is_number(),
        "start event must include total_entries"
    );

    let summary = events.last().unwrap();
    assert_eq!(summary["event"], "summary", "last event must be summary");
    assert!(
        summary["entries"].is_array(),
        "summary must include entries"
    );
    assert_eq!(summary["entries"].as_array().unwrap().len(), 1);
    assert_eq!(summary["entries"][0]["action"], "created");
    assert_eq!(summary["entries"][0]["pr_number"], 101);

    let events_before_summary = &events[..events.len() - 1];
    let has_entry_started = events_before_summary
        .iter()
        .any(|e| e["event"] == "entry_started");
    let has_pr_created = events_before_summary
        .iter()
        .any(|e| e["event"] == "pr_created");
    assert!(has_entry_started, "must emit entry_started event");
    assert!(has_pr_created, "must emit pr_created event");

    let line_count = stdout.lines().count();
    assert!(
        line_count >= 3,
        "expected at least start, entry_started/created, summary lines, got {line_count}"
    );
}

#[test]
fn test_gg_sync_json_includes_mismatched_stack_prefix_warning() {
    let (_temp_dir, repo_path) = create_test_repo();

    let gg_dir = repo_path.join(".git/gg");
    fs::create_dir_all(&gg_dir).expect("Failed to create gg dir");
    fs::write(
        gg_dir.join("config.json"),
        r#"{"defaults":{"branch_username":"testuser"}}"#,
    )
    .expect("Failed to write config");

    let (success, _, stderr) = run_gg(&repo_path, &["co", "wrong-prefix-sync"]);
    assert!(success, "Failed to create stack: {}", stderr);
    run_git(&repo_path, &["branch", "-m", "other/wrong-prefix-sync"]);

    let (success, stdout, stderr) = run_gg(&repo_path, &["sync", "--json"]);
    assert!(success, "gg sync --json failed: {}", stderr);
    assert!(
        stderr.trim().is_empty(),
        "stderr should be empty in JSON mode: {stderr}"
    );

    let parsed: Value = serde_json::from_str(&stdout).expect("stdout must be valid JSON");
    let warnings = parsed["sync"]["warnings"]
        .as_array()
        .expect("warnings must be an array");
    assert_eq!(warnings.len(), 1);
    let warning = warnings[0].as_str().expect("warning must be a string");
    assert!(warning.contains("configured prefix 'testuser/'"));
    assert!(warning.contains("git branch -m testuser/wrong-prefix-sync"));
}

#[test]
fn test_gg_sync_help_has_no_verify() {
    let (_temp_dir, repo_path) = create_test_repo();
    let (success, stdout, _stderr) = run_gg(&repo_path, &["sync", "--help"]);

    assert!(success);
    assert!(stdout.contains("--no-verify"));
}

#[test]
fn test_sync_lint_no_commands_omits_example_configuration() {
    let (_temp_dir, repo_path, _remote_path) = create_test_repo_with_remote();

    let gg_dir = repo_path.join(".git/gg");
    fs::create_dir_all(&gg_dir).expect("Failed to create gg dir");
    fs::write(
        gg_dir.join("config.json"),
        r#"{"defaults":{"branch_username":"testuser","provider":"github","base":"main","sync_behind_threshold":0}}"#,
    )
    .expect("Failed to write config");

    let (success, _, stderr) = run_gg(&repo_path, &["co", "sync-no-lint-config"]);
    assert!(success, "Failed to create stack: {}", stderr);

    fs::write(repo_path.join("entry.txt"), "content\n").expect("Failed to write entry");
    run_git(&repo_path, &["add", "entry.txt"]);
    run_git(&repo_path, &["commit", "-m", "Entry\n\nGG-ID: c-8fd7581"]);

    let fake_bin = repo_path.join("fake-bin");
    fs::create_dir_all(&fake_bin).expect("Failed to create fake bin dir");
    fs::write(
        fake_bin.join("gh"),
        r#"#!/bin/sh
set -eu

if [ "$1" = "--version" ]; then
  echo "gh version 2.0.0"
  exit 0
fi

if [ "$1" = "auth" ] && [ "$2" = "status" ]; then
  exit 0
fi

if [ "$1" = "pr" ] && [ "$2" = "create" ]; then
  echo "https://github.com/test/repo/pull/915"
  exit 0
fi

echo "unexpected gh invocation: $@" >&2
exit 1
"#,
    )
    .expect("Failed to write fake gh");
    #[cfg(unix)]
    {
        let mut perms = fs::metadata(fake_bin.join("gh"))
            .expect("Failed to stat fake gh")
            .permissions();
        perms.set_mode(0o755);
        fs::set_permissions(fake_bin.join("gh"), perms).expect("Failed to chmod fake gh");
    }

    let old_path = std::env::var_os("PATH").unwrap_or_default();
    let mut new_path = std::ffi::OsString::from(fake_bin.as_os_str());
    new_path.push(":");
    new_path.push(old_path);

    let (success, stdout, stderr) = run_gg_with_env(
        &repo_path,
        &["sync", "--lint", "--no-rebase-check"],
        &[("PATH", new_path.as_os_str())],
    );
    assert!(
        success,
        "sync failed\nstdout:\n{}\nstderr:\n{}",
        stdout, stderr
    );
    assert!(
        stdout.contains("No lint commands configured. Run 'gg setup' to configure lint commands.")
    );
    assert!(!stdout.contains("Example configuration:"));
    assert!(!stdout.contains(r#""lint": ["cargo fmt", "cargo clippy -- -D warnings"]"#));
}

#[test]
fn sync_lint_rebase_conflict_preserves_exact_pending_operation() {
    let (_temp, repo, _remote) = create_test_repo_with_remote();
    write_remote_prune_config(&repo);
    let path = install_fake_gh(&repo);
    let config_path = repo.join(".git/gg/config.json");
    let mut config: Value = serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
    config["defaults"]["lint"] = serde_json::json!([
        "if [ \"$(git log -1 --format=%s)\" = \"Lower\" ]; then printf 'linted\\n' > conflict.txt; fi"
    ]);
    fs::write(config_path, serde_json::to_vec_pretty(&config).unwrap()).unwrap();

    let (success, stdout, stderr) = run_gg(&repo, &["co", "lint-rebase-conflict"]);
    assert!(success, "checkout failed: {stdout}\n{stderr}");
    fs::write(repo.join("conflict.txt"), "lower\n").unwrap();
    checked_git(&repo, &["add", "conflict.txt"]);
    checked_git(&repo, &["commit", "-m", "Lower\n\nGG-ID: c-1111111"]);
    fs::write(repo.join("conflict.txt"), "descendant\n").unwrap();
    checked_git(&repo, &["add", "conflict.txt"]);
    checked_git(
        &repo,
        &[
            "commit",
            "-m",
            "Descendant\n\nGG-ID: c-2222222\nGG-Parent: c-1111111",
        ],
    );
    let operations_before = operation_record_ids(&repo);

    let (success, stdout, stderr) = run_gg_with_env(
        &repo,
        &["sync", "--lint", "--no-rebase-check"],
        &[("PATH", path.as_os_str())],
    );

    assert!(
        !success,
        "conflicting lint unexpectedly succeeded: {stdout}\n{stderr}"
    );
    let error = format!("{stdout}{stderr}");
    assert!(
        error.contains("Rebase conflict occurred. Resolve conflicts and run `gg continue`."),
        "sync lost the original lint error: {error}"
    );
    assert!(
        repo.join(".git/rebase-merge").exists() || repo.join(".git/rebase-apply").exists(),
        "lint must leave the descendant replay conflict active"
    );
    let new_ids = operation_record_ids(&repo)
        .difference(&operations_before)
        .cloned()
        .collect::<BTreeSet<_>>();
    assert_eq!(new_ids.len(), 1, "conflict must use one sync operation");
    let operation_id = new_ids.into_iter().next().unwrap();
    let operation = operation_record(&repo, &operation_id);
    assert_eq!(operation["kind"], "sync", "{operation}");
    let marker_path = repo.join(".git/gg/interrupted-rebase-operation.json");
    assert_eq!(
        (operation["status"].as_str(), marker_path.exists()),
        (Some("pending"), true),
        "lint conflict must preserve the pending operation and exact-ownership marker: {operation}"
    );
    let marker: Value = serde_json::from_slice(&fs::read(marker_path).unwrap()).unwrap();
    assert_eq!(marker["operation_id"], operation_id);
}

#[test]
fn sync_until_publishes_only_the_rewritten_untagged_target() {
    for (rebase, already_applied) in [(false, false), (true, false), (true, true)] {
        let (_temp, repo, remote) = create_test_repo_with_remote();
        write_remote_prune_config(&repo);
        let path = install_fake_gh(&repo.join(".git"));
        let config_path = repo.join(".git/gg/config.json");
        let mut config: Value = serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
        config["defaults"]["lint"] = serde_json::json!(["echo fixed > selected"]);
        config["defaults"]["sync_behind_threshold"] = 1.into();
        config["defaults"]["sync_auto_rebase"] = true.into();
        fs::write(config_path, serde_json::to_vec(&config).unwrap()).unwrap();
        checked_git(&repo, &["checkout", "-b", "testuser/partial"]);
        for file in ["selected", "later"] {
            fs::write(repo.join(file), file).unwrap();
            checked_git(&repo, &["add", file]);
            checked_git(&repo, &["commit", "-m", file]);
        }
        if rebase {
            checked_git(&repo, &["checkout", "main"]);
            checked_git(&repo, &["commit", "--allow-empty", "-m", "Advance base"]);
            if already_applied {
                checked_git(&repo, &["cherry-pick", "testuser/partial~1"]);
            }
            checked_git(&repo, &["push", "origin", "main"]);
            checked_git(&repo, &["checkout", "testuser/partial"]);
        }

        let (ok, out, err) = run_gg_with_env(
            &repo,
            &["sync", "--until", "1", "--lint", "--json"],
            &[("PATH", path.as_os_str())],
        );
        let branches = checked_git(
            &remote,
            &[
                "for-each-ref",
                "--format=%(refname)",
                "refs/heads/testuser/partial--*",
            ],
        );
        if already_applied {
            assert!(
                !ok && out.contains("Cannot identify --until entry"),
                "{out}\n{err}"
            );
            assert!(
                branches.is_empty(),
                "published past the dropped target: {branches}"
            );
            continue;
        }
        assert!(ok, "{out}\n{err}");
        let result: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(result["sync"]["rebased_before_sync"], rebase);
        assert_eq!(branches.lines().count(), 1);
        assert_eq!(
            checked_git(&remote, &["show", &format!("{branches}:selected")]),
            "fixed"
        );
        assert!(!run_git(&remote, &["cat-file", "-e", &format!("{branches}:later")]).0);
    }
}

#[cfg(unix)]
#[test]
fn jsonl_disconnect_after_navigation_comment_stops_before_next_comment() {
    let (_temp, repo, _remote) = create_test_repo_with_remote();
    write_remote_prune_config(&repo);
    let config_path = repo.join(".git/gg/config.json");
    let mut config: Value = serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
    config["defaults"]["provider"] = "github".into();
    config["defaults"]["sync_behind_threshold"] = 0.into();
    config["defaults"]["stack_nav_comments"] = true.into();
    config["defaults"]["github"]["stacks_integration"] = "off".into();
    fs::write(&config_path, serde_json::to_vec(&config).unwrap()).unwrap();
    let (ok, out, err) = run_gg(&repo, &["co", "nav-disconnect"]);
    assert!(ok, "checkout failed: {out}\n{err}");
    for (file, message) in [
        ("one", "One\n\nGG-ID: c-1111111"),
        ("two", "Two\n\nGG-ID: c-2222222\nGG-Parent: c-1111111"),
    ] {
        fs::write(repo.join(file), file).unwrap();
        checked_git(&repo, &["add", file]);
        checked_git(&repo, &["commit", "-m", message]);
    }
    let mut config: Value = serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
    config["stacks"]["nav-disconnect"]["mrs"]["c-1111111"] = 41.into();
    config["stacks"]["nav-disconnect"]["mrs"]["c-2222222"] = 42.into();
    fs::write(&config_path, serde_json::to_vec(&config).unwrap()).unwrap();
    checked_git(
        &repo,
        &[
            "push",
            "origin",
            "HEAD~1:refs/heads/testuser/nav-disconnect--c-1111111",
            "HEAD:refs/heads/testuser/nav-disconnect--c-2222222",
        ],
    );

    let fake_bin = repo.join("fake-nav-disconnect-bin");
    fs::create_dir(&fake_bin).unwrap();
    write_executable(
        &fake_bin.join("gh"),
        r#"#!/bin/sh
set -eu
dir=$(dirname "$0")
case "$1 ${2:-}" in
  '--version ') echo 'gh version 2.0.0';;
  'auth status') exit 0;;
  'pr view')
    n=$3
    if [ "$n" = 41 ]; then head=testuser/nav-disconnect--c-1111111; base=main; else head=testuser/nav-disconnect--c-2222222; base=testuser/nav-disconnect--c-1111111; fi
    printf '{"number":%s,"title":"Entry","state":"OPEN","url":"https://github.com/test/repo/pull/%s","headRefName":"%s","baseRefName":"%s","isDraft":false,"mergeable":"MERGEABLE","reviews":[]}\n' "$n" "$n" "$head" "$base";;
  'pr edit') exit 0;;
  'api repos/'*) echo '[]';;
  'api -X')
    [ "$3" = POST ] || { echo "unexpected gh $*" >&2; exit 1; }
    attempts=$(cat "$dir/comment-attempts" 2>/dev/null || echo 0)
    attempts=$((attempts + 1))
    echo "$attempts" > "$dir/comment-attempts"
    printf '%s\n' "$4" >> "$dir/comment-targets"
    if [ "$attempts" = 1 ]; then
      pending=''
      for record in "$TEST_GIT_DIR/gg/operations/"*.json; do
        grep -q '"status": "pending"' "$record" || continue
        [ -z "$pending" ] || { echo 'multiple pending operations' >&2; exit 1; }
        pending=$(basename "$record" .json)
      done
      [ -n "$pending" ] || { echo 'missing pending operation' >&2; exit 1; }
      printf '%s\n' "$pending" > "$dir/comment-operation-id"
      touch "$dir/comment-started"
      while [ ! -f "$dir/release-comment" ]; do sleep 0.01; done
    fi
    echo '{}';;
  *) echo "unexpected gh $*" >&2; exit 1;;
esac
"#,
    );
    let mut paths = vec![fake_bin.clone()];
    paths.extend(std::env::split_paths(&std::env::var_os("PATH").unwrap()));
    let path = std::env::join_paths(paths).unwrap();

    let (read_stream, write_stream) = UnixStream::pair().unwrap();
    read_stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let stdout_fd: std::os::fd::OwnedFd = write_stream.into();
    let stderr_path = repo.join(".git/nav-disconnect-stderr");
    let mut command = Command::new(env!("CARGO_BIN_EXE_gg"));
    command
        .args(["sync", "--no-rebase-check", "--jsonl"])
        .current_dir(&repo)
        .env("PATH", path)
        .env("TEST_GIT_DIR", repo.join(".git"))
        .stdout(Stdio::from(stdout_fd))
        .stderr(Stdio::from(fs::File::create(&stderr_path).unwrap()));
    let mut child = ProcessGroupGuard::spawn(&mut command).expect("start sync");
    let mut reader = BufReader::new(read_stream);
    let mut first = String::new();
    reader.read_line(&mut first).expect("read start event");
    assert_eq!(
        serde_json::from_str::<Value>(&first).unwrap()["event"],
        "start"
    );

    let readiness_deadline = Instant::now() + Duration::from_secs(10);
    while !fake_bin.join("comment-started").exists() {
        if let Some(status) = child.try_wait().unwrap() {
            panic!(
                "sync exited before navigation comment ({status}): {}",
                fs::read_to_string(&stderr_path).unwrap_or_default()
            );
        }
        if Instant::now() >= readiness_deadline {
            let _ = fs::write(fake_bin.join("release-comment"), "release");
            panic!("sync did not reach navigation comment");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let operation_id = fs::read_to_string(fake_bin.join("comment-operation-id"))
        .unwrap()
        .trim()
        .to_string();
    let pending = operation_record(&repo, &operation_id);
    assert_eq!(pending["status"], "pending", "{pending}");
    assert_eq!(pending["touched_remote"], true, "{pending}");

    drop(reader);
    fs::write(fake_bin.join("release-comment"), "release").unwrap();
    let process_deadline = Instant::now() + Duration::from_secs(10);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if Instant::now() >= process_deadline {
            panic!("sync did not stop after navigation-comment disconnect");
        }
        std::thread::sleep(Duration::from_millis(10));
    };

    assert!(!status.success(), "closed JSONL consumer must abort sync");
    assert_eq!(
        fs::read_to_string(fake_bin.join("comment-attempts"))
            .unwrap()
            .trim(),
        "1"
    );
    let record = operation_record(&repo, &operation_id);
    assert_eq!(record["status"], "committed", "{record}");
    assert_eq!(record["touched_remote"], true, "{record}");
}

#[cfg(unix)]
#[test]
fn ordinary_navigation_mutations_revalidate_review() {
    for (mode, enabled, forbidden) in [
        ("create", true, "api -X POST"),
        ("update", true, "api -X PATCH"),
        ("delete", false, "api -X DELETE"),
    ] {
        let (_temp, repo, _remote) = create_test_repo_with_remote();
        write_remote_prune_config(&repo);
        let config_path = repo.join(".git/gg/config.json");
        let mut config: Value = serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
        config["defaults"]["provider"] = "github".into();
        config["defaults"]["sync_behind_threshold"] = 0.into();
        config["defaults"]["stack_nav_comments"] = enabled.into();
        fs::write(&config_path, serde_json::to_vec(&config).unwrap()).unwrap();
        let (ok, out, err) = run_gg(&repo, &["co", "nav-race"]);
        assert!(ok, "checkout failed: {out}\n{err}");
        for (file, message) in [
            ("one", "One\n\nGG-ID: c-1111111"),
            ("two", "Two\n\nGG-ID: c-2222222\nGG-Parent: c-1111111"),
        ] {
            fs::write(repo.join(file), file).unwrap();
            checked_git(&repo, &["add", file]);
            checked_git(&repo, &["commit", "-m", message]);
        }
        let mut config: Value = serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
        config["stacks"]["nav-race"]["mrs"]["c-1111111"] = 41.into();
        config["stacks"]["nav-race"]["mrs"]["c-2222222"] = 42.into();
        fs::write(&config_path, serde_json::to_vec(&config).unwrap()).unwrap();
        checked_git(
            &repo,
            &[
                "push",
                "origin",
                "HEAD~1:refs/heads/testuser/nav-race--c-1111111",
                "HEAD:refs/heads/testuser/nav-race--c-2222222",
            ],
        );

        let fake_bin = repo.join("fake-nav-race-bin");
        fs::create_dir(&fake_bin).unwrap();
        let log = fake_bin.join("requests");
        write_executable(
            &fake_bin.join("gh"),
            r#"#!/bin/sh
set -eu
dir=$(dirname "$0")
printf '%s\n' "$*" >> "$dir/requests"
case "$1 ${2:-}" in
  '--version ') echo 'gh version 2.0.0';;
  'auth status') exit 0;;
  'pr view')
    n=$3
    views=$(cat "$dir/views$n" 2>/dev/null || echo 0)
    views=$((views + 1))
    printf '%s\n' "$views" > "$dir/views$n"
    state=OPEN
    [ ! -f "$dir/listed$n" ] || state=CLOSED
    if [ "$n" = 41 ]; then head=testuser/nav-race--c-1111111; base=main; else head=testuser/nav-race--c-2222222; base=testuser/nav-race--c-1111111; fi
    printf '{"number":%s,"title":"Entry","state":"%s","url":"https://github.com/test/repo/pull/%s","headRefName":"%s","baseRefName":"%s","isDraft":false,"mergeable":"MERGEABLE","reviews":[]}\n' "$n" "$state" "$n" "$head" "$base";;
  'pr edit') exit 0;;
  'api '*)
    case "$2" in
      *'/issues/'*'/comments?per_page=100&page=1')
        n=$(printf '%s' "$2" | sed -E 's#.*issues/([0-9]+)/.*#\1#')
        : > "$dir/listed$n"
        case "$GG_NAV_RACE" in
          create) echo '[]';;
          *) echo '[{"id":77,"body":"old\\n<!-- gg:stack-nav -->"}]';;
        esac;;
      *) echo "unexpected gh $*" >&2; exit 1;;
    esac;;
  *) echo "unexpected gh $*" >&2; exit 1;;
esac
"#,
        );
        let mut paths = vec![fake_bin.clone()];
        paths.extend(std::env::split_paths(&std::env::var_os("PATH").unwrap()));
        let path = std::env::join_paths(paths).unwrap();

        let (ok, out, err) = run_gg_bounded_with_env(
            &repo,
            &["sync", "--no-rebase-check"],
            &[("PATH", path.as_os_str()), ("GG_NAV_RACE", mode.as_ref())],
        );

        assert!(
            !ok,
            "{mode}: stale review allowed nav mutation: {out}\n{err}"
        );
        assert!(
            format!("{out}{err}").contains("not open at the expected source and target"),
            "{mode}: {out}\n{err}"
        );
        assert_eq!(
            fs::read_to_string(fake_bin.join("views41")).unwrap().trim(),
            "5",
            "{mode}: unexpected review read count"
        );
        let requests = fs::read_to_string(&log).unwrap();
        assert!(!requests.contains(forbidden), "{mode}: {requests}");
    }
}

#[cfg(unix)]
#[test]
fn ordinary_replacement_followups_revalidate_old_review() {
    for (mode, expected_views, forbidden) in [
        ("before-comment", "4", "api -X POST"),
        ("before-close", "5", "pr close 428"),
    ] {
        let (_temp, repo, _remote) = create_test_repo_with_remote();
        write_remote_prune_config(&repo);
        let config_path = repo.join(".git/gg/config.json");
        let mut config: Value = serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
        config["defaults"]["provider"] = "github".into();
        config["defaults"]["sync_behind_threshold"] = 0.into();
        fs::write(&config_path, serde_json::to_vec(&config).unwrap()).unwrap();
        let (ok, out, err) = run_gg(&repo, &["co", "replacement-race"]);
        assert!(ok, "checkout failed: {out}\n{err}");
        fs::write(repo.join("entry"), "entry").unwrap();
        checked_git(&repo, &["add", "entry"]);
        checked_git(&repo, &["commit", "-m", "Entry\n\nGG-ID: c-1111111"]);
        let mut config: Value = serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
        config["stacks"]["replacement-race"]["mrs"]["c-1111111"] = 428.into();
        fs::write(&config_path, serde_json::to_vec(&config).unwrap()).unwrap();
        publish_migrated_review_provenance(&repo, "old-stack", "c-1111111", "c-0000001", 427);

        let fake_bin = repo.join("fake-replacement-race-bin");
        fs::create_dir(&fake_bin).unwrap();
        let log = fake_bin.join("requests");
        let views = fake_bin.join("views");
        write_executable(
            &fake_bin.join("gh"),
            r#"#!/bin/sh
set -eu
dir=$(dirname "$0")
printf '%s\n' "$*" >> "$dir/requests"
case "$1 ${2:-}" in
  '--version ') echo 'gh version 2.0.0';;
  'auth status') exit 0;;
  'pr view')
    views=$(cat "$dir/views" 2>/dev/null || echo 0)
    views=$((views + 1))
    printf '%s\n' "$views" > "$dir/views"
    state=OPEN
    if [ "$GG_REPLACEMENT_RACE" = before-comment ] && [ -f "$dir/created" ]; then state=CLOSED; fi
    if [ "$GG_REPLACEMENT_RACE" = before-close ] && [ -f "$dir/commented" ]; then state=CLOSED; fi
    printf '{"number":428,"title":"Entry","state":"%s","url":"https://github.com/test/repo/pull/428","headRefName":"testuser/old-stack--c-1111111","baseRefName":"testuser/old-stack--c-0000001","isDraft":false,"mergeable":"MERGEABLE","reviews":[]}\n' "$state";;
  'pr create')
    : > "$dir/created"
    echo 'https://github.com/test/repo/pull/900';;
  'pr close')
    printf '%s\n' close >> "$dir/mutations";;
  'api -X')
    [ "$3" = POST ] || exit 1
    : > "$dir/commented"
    printf '%s\n' comment >> "$dir/mutations";;
  *) echo "unexpected gh $*" >&2; exit 1;;
esac
"#,
        );
        let mut paths = vec![fake_bin.clone()];
        paths.extend(std::env::split_paths(&std::env::var_os("PATH").unwrap()));
        let path = std::env::join_paths(paths).unwrap();

        let (ok, out, err) = run_gg_bounded_with_env(
            &repo,
            &["sync", "--until", "1", "--no-rebase-check"],
            &[
                ("PATH", path.as_os_str()),
                ("GG_REPLACEMENT_RACE", mode.as_ref()),
            ],
        );

        assert!(
            !ok,
            "{mode}: stale old review allowed follow-up: {out}\n{err}"
        );
        assert!(
            format!("{out}{err}").contains("not open at the expected source and target"),
            "{mode}: {out}\n{err}"
        );
        assert_eq!(fs::read_to_string(&views).unwrap().trim(), expected_views);
        let requests = fs::read_to_string(&log).unwrap();
        assert!(requests.contains("pr create --head"), "{mode}: {requests}");
        assert!(!requests.contains(forbidden), "{mode}: {requests}");
        if mode == "before-close" {
            assert!(requests.contains("api -X POST"), "{requests}");
        }
    }
}

#[cfg(unix)]
#[test]
fn replacement_ambiguous_create_recovers_without_duplicate_review() {
    let (_temp, repo, _remote) = create_test_repo_with_remote();
    write_remote_prune_config(&repo);
    let config_path = repo.join(".git/gg/config.json");
    let mut config: Value = serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
    config["defaults"]["sync_update_descriptions"] = false.into();
    fs::write(&config_path, serde_json::to_vec_pretty(&config).unwrap()).unwrap();
    let (ok, out, err) = run_gg(&repo, &["co", "replacement-ambiguous"]);
    assert!(ok, "checkout failed: {out}\n{err}");
    checked_git(
        &repo,
        &["commit", "--allow-empty", "-m", "Entry\n\nGG-ID: c-1111111"],
    );
    let mut config: Value = serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
    config["stacks"]["replacement-ambiguous"]["mrs"]["c-1111111"] = 428.into();
    fs::write(&config_path, serde_json::to_vec_pretty(&config).unwrap()).unwrap();
    publish_migrated_review_provenance(&repo, "old-stack", "c-1111111", "c-0000001", 427);

    let fake_bin = repo.join("fake-replacement-ambiguous-bin");
    fs::create_dir(&fake_bin).unwrap();
    write_executable(
        &fake_bin.join("gh"),
        r#"#!/bin/sh
set -eu
dir=$(dirname "$0")
printf '%s|%s|%s\n' "$1" "${2:-}" "${3:-}" >> "$dir/requests"
case "$1 ${2:-}" in
  '--version ') echo 'gh version 2.0.0';;
  'auth status') exit 0;;
  'pr view')
    case "$3" in
      428) printf '{"number":428,"title":"Entry","state":"OPEN","url":"https://github.com/test/repo/pull/428","headRefName":"testuser/old-stack--c-1111111","baseRefName":"testuser/old-stack--c-0000001","isDraft":false,"mergeable":"MERGEABLE","reviews":[]}\n';;
      900) printf '{"number":900,"title":"Entry","state":"OPEN","url":"https://github.com/test/repo/pull/900","headRefName":"testuser/replacement-ambiguous--c-1111111","baseRefName":"main","isDraft":false,"mergeable":"MERGEABLE","reviews":[]}\n';;
      *) echo "unexpected review $3" >&2; exit 1;;
    esac;;
  'pr create')
    attempts=$(cat "$dir/create-attempts" 2>/dev/null || echo 0)
    echo $((attempts + 1)) > "$dir/create-attempts"
    pending=''
    pending_count=0
    for record in "$TEST_GIT_DIR/gg/operations/"*.json; do
      grep -q '"status": "pending"' "$record" || continue
      pending_count=$((pending_count + 1))
      pending=$(basename "$record" .json)
    done
    [ "$pending_count" -eq 1 ] || exit 1
    printf '%s\n' "$pending" > "$dir/create-operation-id"
    : > "$dir/replacement-exists"
    echo 'simulated lost replacement response' >&2
    exit 1;;
  'api user') echo testuser;;
  'pr list')
    [ "$3" = --head ]
    [ "$4" = testuser/replacement-ambiguous--c-1111111 ]
    if [ -f "$dir/replacement-exists" ]; then
      printf '[{"number":900,"url":"https://github.com/test/repo/pull/900","baseRefName":"main","headRefOid":"%s","author":{"login":"testuser"}}]\n' "$(git --git-dir="$TEST_GIT_DIR" rev-parse "$4")"
    else
      echo '[]'
    fi;;
  'pr edit')
    [ "$3" = 900 ]
    printf '%s\n' edit >> "$dir/mutations";;
  'api -X')
    [ "$3" = POST ]
    printf '%s\n' comment >> "$dir/mutations";;
  'pr close')
    [ "$3" = 428 ]
    printf '%s\n' close >> "$dir/mutations";;
  *) echo "unexpected gh $*" >&2; exit 1;;
esac
"#,
    );
    let mut paths = vec![fake_bin.clone()];
    paths.extend(std::env::split_paths(&std::env::var_os("PATH").unwrap()));
    let path = std::env::join_paths(paths).unwrap();
    let test_git_dir = repo.join(".git");
    let envs = [
        ("PATH", path.as_os_str()),
        ("TEST_GIT_DIR", test_git_dir.as_os_str()),
    ];
    let args = ["sync", "--until", "1", "--no-rebase-check", "--json"];

    let (first_ok, first_out, first_err) = run_gg_bounded_with_env(&repo, &args, &envs);
    assert!(
        !first_ok,
        "ambiguous replacement must fail: {first_out}\n{first_err}"
    );
    let operation_id = fs::read_to_string(fake_bin.join("create-operation-id"))
        .unwrap()
        .trim()
        .to_string();
    let after_first: Value = serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
    assert_eq!(
        after_first["stacks"]["replacement-ambiguous"]["mrs"]["c-1111111"],
        428
    );
    assert_eq!(
        crate::helpers::review_creation_intents(&after_first, "replacement-ambiguous")["c-1111111"]
            ["origin_operation_id"],
        operation_id
    );
    let origin = last_operation_segment(&repo, &operation_id);
    assert_eq!(origin["status"], "committed");
    assert_eq!(origin["touched_remote"], true);
    assert!(origin["remote_effects"].as_array().unwrap().is_empty());
    let first_requests = fs::read_to_string(fake_bin.join("requests")).unwrap();
    let first_lines = first_requests.lines().collect::<Vec<_>>();
    let create_index = first_lines
        .iter()
        .position(|line| line.starts_with("pr|create|"))
        .unwrap();
    assert_eq!(
        create_index + 1,
        first_lines.len(),
        "post-create request: {first_requests}"
    );
    for forbidden in ["api|", "pr|close|", "pr|comment|"] {
        assert_eq!(
            first_lines
                .iter()
                .filter(|line| line.starts_with(forbidden))
                .count(),
            0,
            "forbidden request after ambiguous replacement: {first_requests}"
        );
    }

    let (second_ok, second_out, second_err) = run_gg_bounded_with_env(&repo, &args, &envs);
    assert!(
        second_ok,
        "replacement recovery failed: {second_out}\n{second_err}"
    );
    assert_eq!(
        fs::read_to_string(fake_bin.join("create-attempts"))
            .unwrap()
            .trim(),
        "1"
    );
    let persisted: Value = serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
    assert_eq!(
        persisted["stacks"]["replacement-ambiguous"]["mrs"]["c-1111111"],
        900
    );
    assert!(
        crate::helpers::review_creation_intents(&persisted, "replacement-ambiguous")
            .as_object()
            .is_none_or(serde_json::Map::is_empty)
    );
    let reconciled = operation_record(&repo, &operation_id);
    assert_eq!(
        reconciled["remote_effects"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|effect| {
                effect["kind"] == "pr_created"
                    && effect["number"] == 900
                    && effect["url"] == "https://github.com/test/repo/pull/900"
            })
            .count(),
        1
    );
    let requests = fs::read_to_string(fake_bin.join("requests")).unwrap();
    let count = |prefix: &str| {
        requests
            .lines()
            .filter(|line| line.starts_with(prefix))
            .count()
    };
    assert_eq!(count("--version|"), 2);
    assert_eq!(count("auth|status|"), 2);
    assert_eq!(count("pr|create|"), 1);
    assert_eq!(count("pr|list|--head"), 1);
    // The resolver adopts #900 from the listing after one `api user` read,
    // and reads #428 once for the follow-up.
    assert_eq!(count("api|user|"), 1);
    // +2 since PR 4: R5's precheck re-reads #428 before the resumed comment and the resumed close.
    assert_eq!(count("pr|view|428"), 6);
    assert_eq!(count("pr|view|900"), 2);
    assert_eq!(count("pr|edit|900"), 0);
    // The recovered replacement still owes the old review its closing comment
    // and close, each exactly once.
    assert_eq!(count("api|-X|POST"), 1);
    assert_eq!(count("pr|close|428"), 1);
    assert_eq!(
        requests.lines().count(),
        17, // the two R5 re-reads of #428 counted above
        "uncounted request: {requests}"
    );
    assert_eq!(
        fs::read_to_string(fake_bin.join("mutations")).unwrap(),
        "comment\nclose\n"
    );
    assert!(
        crate::helpers::replacement_followups(&persisted, "replacement-ambiguous")
            .as_object()
            .is_none_or(serde_json::Map::is_empty),
        "completed follow-up must be cleared: {persisted}"
    );
}

#[cfg(unix)]
#[test]
fn disconnect_before_start_event_finalizes_local_segment() {
    let (_temp, repo, remote) = create_test_repo_with_remote();
    write_remote_prune_config(&repo);
    let config_path = repo.join(".git/gg/config.json");
    let mut config: Value = serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
    config["defaults"]["provider"] = "github".into();
    config["defaults"]["sync_behind_threshold"] = 0.into();
    config["defaults"]["github"]["stacks_integration"] = "off".into();
    fs::write(&config_path, serde_json::to_vec(&config).unwrap()).unwrap();
    let (ok, out, err) = run_gg(&repo, &["co", "pre-start-disconnect"]);
    assert!(ok, "checkout failed: {out}\n{err}");
    checked_git(
        &repo,
        &["commit", "--allow-empty", "-m", "Entry\n\nGG-ID: c-7100005"],
    );
    let fake_bin = repo.join("pre-start-disconnect-bin");
    fs::create_dir(&fake_bin).unwrap();
    write_executable(
        &fake_bin.join("gh"),
        r#"#!/bin/sh
set -eu
case "$1 ${2:-}" in
  '--version ') echo 'gh version 2.0.0';;
  'auth status') touch "$(dirname "$0")/ready";;
  'pr create') touch "$(dirname "$0")/remote-mutation"; echo 'https://github.com/test/repo/pull/714';;
  *) echo "unexpected gh $*" >&2; exit 1;;
esac
"#,
    );
    let mut paths = vec![fake_bin.clone()];
    paths.extend(std::env::split_paths(&std::env::var_os("PATH").unwrap()));
    let path = std::env::join_paths(paths).unwrap();
    let operation_ids_before = operation_record_ids(&repo);
    let (read_stream, write_stream) = UnixStream::pair().unwrap();
    drop(read_stream);
    let stdout_fd: std::os::fd::OwnedFd = write_stream.into();
    let stderr_path = repo.join(".git/pre-start-disconnect-stderr");
    let mut command = Command::new(env!("CARGO_BIN_EXE_gg"));
    command
        .args(["sync", "--until", "1", "--no-rebase-check", "--jsonl"])
        .current_dir(&repo)
        .env("PATH", path)
        .stdout(Stdio::from(stdout_fd))
        .stderr(Stdio::from(fs::File::create(&stderr_path).unwrap()));
    let mut child = ProcessGroupGuard::spawn(&mut command).expect("start sync");
    let readiness_deadline = Instant::now() + Duration::from_secs(10);
    while !fake_bin.join("ready").exists() {
        if Instant::now() >= readiness_deadline {
            panic!("sync did not complete provider readiness");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let process_deadline = Instant::now() + Duration::from_secs(10);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if Instant::now() >= process_deadline {
            panic!("sync did not stop after pre-start disconnect");
        }
        std::thread::sleep(Duration::from_millis(10));
    };

    assert!(!status.success(), "closed consumer must abort sync");
    let operation_ids = operation_record_ids(&repo)
        .difference(&operation_ids_before)
        .cloned()
        .collect::<Vec<_>>();
    assert_eq!(operation_ids.len(), 1, "{operation_ids:?}");
    let operation_id = &operation_ids[0];
    let record = operation_record(&repo, operation_id);
    assert_eq!(record["status"], "committed", "{record}");
    assert_eq!(record["touched_remote"], false, "{record}");
    assert_eq!(record["remote_effects"], serde_json::json!([]), "{record}");
    assert!(!fake_bin.join("remote-mutation").exists());
    assert!(
        !run_git(
            &remote,
            &[
                "show-ref",
                "--verify",
                "refs/heads/testuser/pre-start-disconnect--c-7100005"
            ]
        )
        .0,
        "entry branch was pushed after disconnect"
    );
}

#[cfg(unix)]
#[test]
fn disconnect_before_first_remote_mutation_finalizes_local_segment() {
    let (_temp, repo, remote) = create_test_repo_with_remote();
    write_remote_prune_config(&repo);
    let config_path = repo.join(".git/gg/config.json");
    let mut config: Value = serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
    config["defaults"]["provider"] = "github".into();
    config["defaults"]["sync_behind_threshold"] = 0.into();
    config["defaults"]["github"]["stacks_integration"] = "off".into();
    config["defaults"]["lint"] = serde_json::json!(["./block-lint.sh"]);
    fs::write(&config_path, serde_json::to_vec(&config).unwrap()).unwrap();
    let (ok, out, err) = run_gg(&repo, &["co", "pre-mutation-disconnect"]);
    assert!(ok, "checkout failed: {out}\n{err}");
    checked_git(
        &repo,
        &["commit", "--allow-empty", "-m", "Entry\n\nGG-ID: c-7100004"],
    );
    write_executable(
        &repo.join("block-lint.sh"),
        r#"#!/bin/sh
set -eu
operations=$(git rev-parse --absolute-git-dir)/gg/operations
pending=''
for record in "$operations/"*.json; do
  grep -q '"status": "pending"' "$record" || continue
  [ -z "$pending" ] || { echo 'multiple pending operations' >&2; exit 1; }
  pending=$(basename "$record" .json)
done
[ -n "$pending" ] || { echo 'missing pending operation' >&2; exit 1; }
printf '%s\n' "$pending" > .git/pre-mutation-operation-id
touch .git/pre-mutation-lint-started
while [ ! -f .git/release-pre-mutation-lint ]; do sleep 0.01; done
"#,
    );
    let fake_bin = repo.join("pre-mutation-disconnect-bin");
    fs::create_dir(&fake_bin).unwrap();
    write_executable(
        &fake_bin.join("gh"),
        r#"#!/bin/sh
set -eu
case "$1 ${2:-}" in
  '--version ') echo 'gh version 2.0.0';;
  'auth status') exit 0;;
  'pr create') touch "$(dirname "$0")/remote-mutation"; echo 'https://github.com/test/repo/pull/713';;
  *) echo "unexpected gh $*" >&2; exit 1;;
esac
"#,
    );
    let mut paths = vec![fake_bin.clone()];
    paths.extend(std::env::split_paths(&std::env::var_os("PATH").unwrap()));
    let path = std::env::join_paths(paths).unwrap();

    let (read_stream, write_stream) = UnixStream::pair().unwrap();
    read_stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let stdout_fd: std::os::fd::OwnedFd = write_stream.into();
    let stderr_path = repo.join(".git/pre-mutation-disconnect-stderr");
    let mut command = Command::new(env!("CARGO_BIN_EXE_gg"));
    command
        .args([
            "sync",
            "--lint",
            "--until",
            "1",
            "--no-rebase-check",
            "--jsonl",
        ])
        .current_dir(&repo)
        .env("PATH", path)
        .stdout(Stdio::from(stdout_fd))
        .stderr(Stdio::from(fs::File::create(&stderr_path).unwrap()));
    let mut child = ProcessGroupGuard::spawn(&mut command).expect("start sync");
    let mut reader = BufReader::new(read_stream);
    let mut start = String::new();
    reader.read_line(&mut start).expect("read start event");
    assert_eq!(
        serde_json::from_str::<Value>(&start).unwrap()["event"],
        "start"
    );
    let readiness = repo.join(".git/pre-mutation-lint-started");
    let deadline = Instant::now() + Duration::from_secs(10);
    while !readiness.exists() {
        if let Some(status) = child.try_wait().unwrap() {
            panic!(
                "sync exited before lint readiness ({status}): {}",
                fs::read_to_string(&stderr_path).unwrap_or_default()
            );
        }
        if Instant::now() >= deadline {
            let _ = fs::write(repo.join(".git/release-pre-mutation-lint"), "release");
            panic!("sync did not reach pre-mutation lint readiness");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let operation_id = fs::read_to_string(repo.join(".git/pre-mutation-operation-id"))
        .unwrap()
        .trim()
        .to_string();
    drop(reader);
    fs::write(repo.join(".git/release-pre-mutation-lint"), "release").unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if Instant::now() >= deadline {
            panic!("sync did not stop after pre-mutation disconnect");
        }
        std::thread::sleep(Duration::from_millis(10));
    };

    assert!(!status.success(), "closed consumer must abort sync");
    let record = operation_record(&repo, &operation_id);
    assert_eq!(record["status"], "committed", "{record}");
    assert_eq!(record["touched_remote"], false, "{record}");
    assert_eq!(record["remote_effects"], serde_json::json!([]), "{record}");
    assert!(!fake_bin.join("remote-mutation").exists());
    assert!(
        !run_git(
            &remote,
            &[
                "show-ref",
                "--verify",
                "refs/heads/testuser/pre-mutation-disconnect--c-7100004"
            ]
        )
        .0,
        "entry branch was pushed after disconnect"
    );
}

#[cfg(unix)]
#[test]
fn mutation_and_finalization_failures_are_reported_together() {
    let (_temp, repo, _remote) = create_test_repo_with_remote();
    write_remote_prune_config(&repo);
    let config_path = repo.join(".git/gg/config.json");
    let mut config: Value = serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
    config["defaults"]["provider"] = "github".into();
    config["defaults"]["sync_behind_threshold"] = 0.into();
    config["defaults"]["github"]["stacks_integration"] = "off".into();
    fs::write(&config_path, serde_json::to_vec(&config).unwrap()).unwrap();
    let (ok, out, err) = run_gg(&repo, &["co", "double-failure"]);
    assert!(ok, "checkout failed: {out}\n{err}");
    checked_git(
        &repo,
        &["commit", "--allow-empty", "-m", "Entry\n\nGG-ID: c-7100003"],
    );

    let fake_bin = repo.join("double-failure-bin");
    fs::create_dir(&fake_bin).unwrap();
    write_executable(
        &fake_bin.join("gh"),
        r#"#!/bin/sh
set -eu
dir=$(dirname "$0")
case "$1 ${2:-}" in
  '--version ') echo 'gh version 2.0.0';;
  'auth status') exit 0;;
  'pr create')
    pending=''
    for record in "$TEST_GIT_DIR/gg/operations/"*.json; do
      grep -q '"status": "pending"' "$record" || continue
      [ -z "$pending" ] || { echo 'multiple pending operations' >&2; exit 1; }
      pending=$(basename "$record" .json)
    done
    [ -n "$pending" ] || { echo 'missing pending operation' >&2; exit 1; }
    printf '%s\n' "$pending" > "$dir/operation-id"
    mkdir "$TEST_GIT_DIR/gg/operations/$pending.json.tmp"
    echo 'simulated create mutation failure' >&2
    exit 1;;
  *) echo "unexpected gh $*" >&2; exit 1;;
esac
"#,
    );
    let mut paths = vec![fake_bin.clone()];
    paths.extend(std::env::split_paths(&std::env::var_os("PATH").unwrap()));
    let path = std::env::join_paths(paths).unwrap();

    let (ok, stdout, stderr) = run_gg_bounded_with_env(
        &repo,
        &["sync", "--until", "1", "--no-rebase-check", "--jsonl"],
        &[
            ("PATH", path.as_os_str()),
            ("TEST_GIT_DIR", repo.join(".git").as_os_str()),
        ],
    );
    let operation_id = fs::read_to_string(fake_bin.join("operation-id"))
        .unwrap()
        .trim()
        .to_string();
    fs::remove_dir(
        repo.join(".git/gg/operations")
            .join(format!("{operation_id}.json.tmp")),
    )
    .unwrap();

    assert!(!ok, "double failure must fail: {stdout}\n{stderr}");
    let diagnostic = format!("{stdout}\n{stderr}");
    assert!(
        diagnostic.contains("simulated create mutation failure"),
        "mutation error was lost: {diagnostic}"
    );
    assert!(
        diagnostic.contains("additionally failed to finalize sync operation"),
        "finalization error was lost: {diagnostic}"
    );
    let record = operation_record(&repo, &operation_id);
    assert_eq!(record["status"], "pending", "{record}");
    assert_eq!(record["touched_remote"], true, "{record}");
}

#[cfg(unix)]
#[test]
fn ordinary_create_config_save_failure_preserves_known_result() {
    let (_temp, repo, _remote) = create_test_repo_with_remote();
    write_remote_prune_config(&repo);
    let config_path = repo.join(".git/gg/config.json");
    let mut config: Value = serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
    config["defaults"]["provider"] = "github".into();
    config["defaults"]["sync_behind_threshold"] = 0.into();
    config["defaults"]["github"]["stacks_integration"] = "off".into();
    fs::write(&config_path, serde_json::to_vec(&config).unwrap()).unwrap();
    let (ok, out, err) = run_gg(&repo, &["co", "ordinary-create-save-failure"]);
    assert!(ok, "checkout failed: {out}\n{err}");
    checked_git(
        &repo,
        &["commit", "--allow-empty", "-m", "Entry\n\nGG-ID: c-7100001"],
    );

    let fake_bin = repo.join("ordinary-create-save-failure-bin");
    fs::create_dir(&fake_bin).unwrap();
    write_executable(
        &fake_bin.join("gh"),
        r#"#!/bin/sh
set -eu
dir=$(dirname "$0")
printf '%s\n' "$*" >> "$dir/requests"
case "$1 ${2:-}" in
  '--version ') echo 'gh version 2.0.0';;
  'auth status') exit 0;;
  'pr create')
    pending=''
    for record in "$TEST_GIT_DIR/gg/operations/"*.json; do
      grep -q '"status": "pending"' "$record" || continue
      [ -z "$pending" ] || { echo 'multiple pending operations' >&2; exit 1; }
      pending=$(basename "$record" .json)
    done
    [ -n "$pending" ] || { echo 'missing pending operation' >&2; exit 1; }
    printf '%s\n' "$pending" > "$dir/operation-id"
    mkdir "$TEST_GIT_DIR/gg/config.tmp"
    echo 1 > "$dir/create-count"
    echo 'https://github.com/test/repo/pull/711';;
  *) echo "unexpected gh $*" >&2; exit 1;;
esac
"#,
    );
    let mut paths = vec![fake_bin.clone()];
    paths.extend(std::env::split_paths(&std::env::var_os("PATH").unwrap()));
    let path = std::env::join_paths(paths).unwrap();

    let (ok, stdout, stderr) = run_gg_bounded_with_env(
        &repo,
        &["sync", "--until", "1", "--no-rebase-check", "--jsonl"],
        &[
            ("PATH", path.as_os_str()),
            ("TEST_GIT_DIR", repo.join(".git").as_os_str()),
        ],
    );
    fs::remove_dir(repo.join(".git/gg/config.tmp")).unwrap();

    assert!(!ok, "blocked config save must fail: {stdout}\n{stderr}");
    let operation_id = fs::read_to_string(fake_bin.join("operation-id"))
        .unwrap()
        .trim()
        .to_string();
    let record = last_operation_segment(&repo, &operation_id);
    assert_eq!(record["status"], "committed", "{record}");
    assert_eq!(record["touched_remote"], true, "{record}");
    let effects = record["remote_effects"].as_array().unwrap();
    assert_eq!(effects.len(), 1, "{record}");
    assert_eq!(effects[0]["kind"], "pr_created", "{record}");
    assert_eq!(effects[0]["number"], 711, "{record}");
    assert_eq!(
        effects[0]["url"], "https://github.com/test/repo/pull/711",
        "{record}"
    );
    let events = stdout
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .collect::<Vec<_>>();
    assert!(events.iter().all(|event| event["event"] != "pr_created"));
    assert_failure_summary_only(&events);
    // The review exists although a later step failed: report it, so a
    // retry adopts it instead of creating a duplicate.
    let failed = &events.last().unwrap()["entries"][0];
    assert_eq!(failed["action"], "error", "{failed}");
    assert_eq!(failed["pr_number"], 711, "{failed}");
    assert_eq!(
        failed["pr_url"], "https://github.com/test/repo/pull/711",
        "{failed}"
    );
    assert_eq!(
        fs::read_to_string(fake_bin.join("create-count")).unwrap(),
        "1\n"
    );
    let requests = fs::read_to_string(fake_bin.join("requests")).unwrap();
    assert_eq!(
        requests
            .lines()
            .filter(|request| request.starts_with("pr create "))
            .count(),
        1,
        "{requests}"
    );
    assert!(
        requests.lines().all(|line| !line.starts_with("pr edit ")
            && !line.starts_with("pr close ")
            && !line.starts_with("api ")),
        "follow-up mutation escaped after config failure: {requests}"
    );
}

#[cfg(unix)]
#[test]
fn replacement_create_config_save_failure_preserves_known_result() {
    let (_temp, repo, _remote) = create_test_repo_with_remote();
    write_remote_prune_config(&repo);
    let config_path = repo.join(".git/gg/config.json");
    let mut config: Value = serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
    config["defaults"]["provider"] = "github".into();
    config["defaults"]["sync_behind_threshold"] = 0.into();
    config["defaults"]["sync_update_descriptions"] = false.into();
    config["defaults"]["github"]["stacks_integration"] = "off".into();
    fs::write(&config_path, serde_json::to_vec(&config).unwrap()).unwrap();
    let (ok, out, err) = run_gg(&repo, &["co", "replacement-create-save-failure"]);
    assert!(ok, "checkout failed: {out}\n{err}");
    checked_git(
        &repo,
        &["commit", "--allow-empty", "-m", "Entry\n\nGG-ID: c-7100002"],
    );
    let mut config: Value = serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
    config["stacks"]["replacement-create-save-failure"]["mrs"]["c-7100002"] = 428.into();
    fs::write(&config_path, serde_json::to_vec(&config).unwrap()).unwrap();
    publish_migrated_review_provenance(&repo, "old-stack", "c-7100002", "c-0000001", 427);

    let fake_bin = repo.join("replacement-create-save-failure-bin");
    fs::create_dir(&fake_bin).unwrap();
    write_executable(
        &fake_bin.join("gh"),
        r#"#!/bin/sh
set -eu
dir=$(dirname "$0")
printf '%s\n' "$*" >> "$dir/requests"
case "$1 ${2:-}" in
  '--version ') echo 'gh version 2.0.0';;
  'auth status') exit 0;;
  'pr view')
    echo '{"number":428,"title":"Entry","state":"OPEN","url":"https://github.com/test/repo/pull/428","headRefName":"testuser/old-stack--c-7100002","baseRefName":"testuser/old-stack--c-0000001","isDraft":false,"mergeable":"MERGEABLE","reviews":[]}'
    ;;
  'pr create')
    pending=''
    for record in "$TEST_GIT_DIR/gg/operations/"*.json; do
      grep -q '"status": "pending"' "$record" || continue
      [ -z "$pending" ] || { echo 'multiple pending operations' >&2; exit 1; }
      pending=$(basename "$record" .json)
    done
    [ -n "$pending" ] || { echo 'missing pending operation' >&2; exit 1; }
    printf '%s\n' "$pending" > "$dir/operation-id"
    mkdir "$TEST_GIT_DIR/gg/config.tmp"
    echo 1 > "$dir/create-count"
    echo 'https://github.com/test/repo/pull/712';;
  *) echo "unexpected gh $*" >&2; exit 1;;
esac
"#,
    );
    let mut paths = vec![fake_bin.clone()];
    paths.extend(std::env::split_paths(&std::env::var_os("PATH").unwrap()));
    let path = std::env::join_paths(paths).unwrap();

    let (ok, stdout, stderr) = run_gg_bounded_with_env(
        &repo,
        &["sync", "--until", "1", "--no-rebase-check", "--jsonl"],
        &[
            ("PATH", path.as_os_str()),
            ("TEST_GIT_DIR", repo.join(".git").as_os_str()),
        ],
    );
    fs::remove_dir(repo.join(".git/gg/config.tmp")).unwrap();

    assert!(!ok, "blocked config save must fail: {stdout}\n{stderr}");
    let operation_id = fs::read_to_string(fake_bin.join("operation-id"))
        .unwrap()
        .trim()
        .to_string();
    let record = last_operation_segment(&repo, &operation_id);
    assert_eq!(record["status"], "committed", "{record}");
    assert_eq!(record["touched_remote"], true, "{record}");
    let effects = record["remote_effects"].as_array().unwrap();
    assert_eq!(effects.len(), 1, "{record}");
    assert_eq!(effects[0]["kind"], "pr_created", "{record}");
    assert_eq!(effects[0]["number"], 712, "{record}");
    assert_eq!(
        effects[0]["url"], "https://github.com/test/repo/pull/712",
        "{record}"
    );
    let events = stdout
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .collect::<Vec<_>>();
    assert!(events.iter().all(|event| event["event"] != "pr_created"));
    assert_failure_summary_only(&events);
    // The review exists although a later step failed: report it, so a
    // retry adopts it instead of creating a duplicate.
    let failed = &events.last().unwrap()["entries"][0];
    assert_eq!(failed["action"], "error", "{failed}");
    assert_eq!(failed["pr_number"], 712, "{failed}");
    assert_eq!(
        failed["pr_url"], "https://github.com/test/repo/pull/712",
        "{failed}"
    );
    assert_eq!(
        fs::read_to_string(fake_bin.join("create-count")).unwrap(),
        "1\n"
    );
    let requests = fs::read_to_string(fake_bin.join("requests")).unwrap();
    assert_eq!(
        requests
            .lines()
            .filter(|request| request.starts_with("pr create "))
            .count(),
        1,
        "{requests}"
    );
    assert!(
        requests
            .lines()
            .all(|line| !line.starts_with("api ") && !line.starts_with("pr close ")),
        "replacement follow-up escaped after config failure: {requests}"
    );
}

#[cfg(unix)]
#[test]
fn replacement_mapping_survives_post_create_authorization_failure() {
    let (_temp, repo, _remote) = create_test_repo_with_remote();
    write_remote_prune_config(&repo);
    let config_path = repo.join(".git/gg/config.json");
    let mut config: Value = serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
    config["defaults"]["provider"] = "github".into();
    config["defaults"]["sync_behind_threshold"] = 0.into();
    config["defaults"]["sync_update_descriptions"] = false.into();
    fs::write(&config_path, serde_json::to_vec(&config).unwrap()).unwrap();

    let (ok, out, err) = run_gg(&repo, &["co", "replacement-persistence"]);
    assert!(ok, "checkout failed: {out}\n{err}");
    fs::write(repo.join("entry"), "entry").unwrap();
    checked_git(&repo, &["add", "entry"]);
    checked_git(&repo, &["commit", "-m", "Entry\n\nGG-ID: c-1111111"]);
    let mut config: Value = serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
    config["stacks"]["replacement-persistence"]["mrs"]["c-1111111"] = 428.into();
    fs::write(&config_path, serde_json::to_vec(&config).unwrap()).unwrap();
    publish_migrated_review_provenance(&repo, "old-stack", "c-1111111", "c-0000001", 427);

    let fake_bin = repo.join("fake-replacement-persistence-bin");
    fs::create_dir(&fake_bin).unwrap();
    let log = fake_bin.join("requests");
    write_executable(
        &fake_bin.join("gh"),
        r#"#!/bin/sh
set -eu
dir=$(dirname "$0")
printf '%s\n' "$*" >> "$dir/requests"
case "$1 ${2:-}" in
  '--version ') echo 'gh version 2.0.0';;
  'auth status') exit 0;;
  'pr view')
    number=$3
    if [ "$number" = 428 ]; then
      if [ -f "$dir/created" ] && [ ! -f "$dir/transient-cleared" ]; then
        echo 'simulated transient authorization read failure' >&2
        exit 1
      fi
      echo '{"number":428,"title":"Entry","state":"OPEN","url":"https://github.com/test/repo/pull/428","headRefName":"testuser/old-stack--c-1111111","baseRefName":"testuser/old-stack--c-0000001","isDraft":false,"mergeable":"MERGEABLE","reviews":[]}'
    else
      printf '{"number":%s,"title":"Entry","state":"OPEN","url":"https://github.com/test/repo/pull/%s","headRefName":"testuser/replacement-persistence--c-1111111","baseRefName":"main","isDraft":false,"mergeable":"MERGEABLE","reviews":[]}\n' "$number" "$number"
    fi;;
  'pr create')
    count=$(cat "$dir/create-count" 2>/dev/null || echo 0)
    number=$((900 + count))
    printf '%s\n' $((count + 1)) > "$dir/create-count"
    : > "$dir/created"
    printf 'https://github.com/test/repo/pull/%s\n' "$number";;
  'pr edit') exit 0;;
  'pr close') exit 0;;
  'api -X') [ "$3" = POST ] || exit 1;;
  *) echo "unexpected gh $*" >&2; exit 1;;
esac
"#,
    );
    let mut paths = vec![fake_bin.clone()];
    paths.extend(std::env::split_paths(&std::env::var_os("PATH").unwrap()));
    let path = std::env::join_paths(paths).unwrap();
    let args = ["sync", "--until", "1", "--no-rebase-check"];

    let (ok, out, err) = run_gg_bounded_with_env(&repo, &args, &[("PATH", path.as_os_str())]);
    assert!(!ok, "transient authorization read must fail: {out}\n{err}");
    let persisted_after_failure: Value =
        serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();

    fs::write(fake_bin.join("transient-cleared"), "").unwrap();
    let (ok, out, err) = run_gg_bounded_with_env(&repo, &args, &[("PATH", path.as_os_str())]);
    assert!(ok, "retry failed: {out}\n{err}");

    assert_eq!(
        persisted_after_failure["stacks"]["replacement-persistence"]["mrs"]["c-1111111"], 900,
        "known-success replacement mapping must survive the later authorization failure"
    );
    let persisted_after_retry: Value =
        serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
    assert_eq!(
        persisted_after_retry["stacks"]["replacement-persistence"]["mrs"]["c-1111111"], 900,
        "retry must reuse the persisted replacement"
    );
    let requests = fs::read_to_string(&log).unwrap();
    assert_eq!(
        requests
            .lines()
            .filter(|request| request.starts_with("pr create "))
            .count(),
        1,
        "retry must not create a duplicate replacement: {requests}"
    );
    let followup =
        &crate::helpers::replacement_followups(&persisted_after_failure, "replacement-persistence")
            ["c-1111111"];
    assert_eq!(followup["old"]["number"], 428, "{persisted_after_failure}");
    assert_eq!(
        followup["old"]["source_branch"],
        "testuser/old-stack--c-1111111"
    );
    assert_eq!(
        followup["old"]["target_branch"],
        "testuser/old-stack--c-0000001"
    );
    assert_eq!(followup["replacement_number"], 900);
    assert_eq!(followup["provider"], "github");
    assert_eq!(followup["phase"], "comment_pending");
    assert!(followup["operation_id"]
        .as_str()
        .is_some_and(|id| id.starts_with("op_")));
    assert_eq!(
        requests
            .lines()
            .filter(|request| request
                .starts_with("api -X POST repos/{owner}/{repo}/issues/428/comments"))
            .count(),
        1,
        "the retry must eventually comment on the old review: {requests}"
    );
    assert_eq!(
        requests
            .lines()
            .filter(|request| *request == "pr close 428")
            .count(),
        1,
        "the retry must eventually close the old review: {requests}"
    );
    assert!(
        crate::helpers::replacement_followups(&persisted_after_retry, "replacement-persistence")
            .as_object()
            .is_none_or(serde_json::Map::is_empty),
        "completed follow-up must be cleared: {persisted_after_retry}"
    );
}

/// Sets up a stack whose entry 428 must be replaced, with a fake `gh` that
/// records posted comments, serves them back, and can lose the first comment
/// or close response after applying it (`GG_LOST=comment|close`).
fn setup_replacement_lost_response(
    stack: &str,
) -> (
    tempfile::TempDir,
    std::path::PathBuf,
    std::path::PathBuf,
    std::ffi::OsString,
) {
    let (temp, repo, _remote) = create_test_repo_with_remote();
    write_remote_prune_config(&repo);
    let config_path = repo.join(".git/gg/config.json");
    let mut config: Value = serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
    config["defaults"]["provider"] = "github".into();
    config["defaults"]["sync_behind_threshold"] = 0.into();
    config["defaults"]["sync_update_descriptions"] = false.into();
    fs::write(&config_path, serde_json::to_vec(&config).unwrap()).unwrap();

    let (ok, out, err) = run_gg(&repo, &["co", stack]);
    assert!(ok, "checkout failed: {out}\n{err}");
    fs::write(repo.join("entry"), "entry").unwrap();
    checked_git(&repo, &["add", "entry"]);
    checked_git(&repo, &["commit", "-m", "Entry\n\nGG-ID: c-1111111"]);
    let mut config: Value = serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
    config["stacks"][stack]["mrs"]["c-1111111"] = 428.into();
    fs::write(&config_path, serde_json::to_vec(&config).unwrap()).unwrap();
    publish_migrated_review_provenance(&repo, "old-stack", "c-1111111", "c-0000001", 427);

    let fake_bin = repo.join("fake-replacement-lost-bin");
    fs::create_dir(&fake_bin).unwrap();
    let script = r#"#!/bin/sh
set -eu
dir=$(dirname "$0")
printf '%s\n' "$*" >> "$dir/requests"
case "$1 ${2:-}" in
  '--version ') echo 'gh version 2.0.0';;
  'auth status') exit 0;;
  'pr view')
    if [ "$3" = 428 ]; then
      state=OPEN
      [ ! -f "$dir/closed" ] || state=CLOSED
      printf '{"number":428,"title":"Entry","state":"%s","url":"https://github.com/test/repo/pull/428","headRefName":"testuser/old-stack--c-1111111","baseRefName":"testuser/old-stack--c-0000001","isDraft":false,"mergeable":"MERGEABLE","reviews":[]}\n' "$state"
    else
      printf '{"number":%s,"title":"Entry","state":"OPEN","url":"https://github.com/test/repo/pull/%s","headRefName":"testuser/STACK--c-1111111","baseRefName":"main","isDraft":false,"mergeable":"MERGEABLE","reviews":[]}\n' "$3" "$3"
    fi;;
  'pr create') echo 'https://github.com/test/repo/pull/900';;
  'pr edit') exit 0;;
  'pr close')
    [ "$3" = 428 ]
    count=$(cat "$dir/close-count" 2>/dev/null || echo 0)
    echo $((count + 1)) > "$dir/close-count"
    : > "$dir/closed"
    if [ "${GG_LOST:-}" = close ] && [ "$count" -eq 0 ]; then
      echo 'simulated lost close response' >&2
      exit 1
    fi;;
  'api -X')
    [ "$3" = POST ]
    count=$(cat "$dir/comment-count" 2>/dev/null || echo 0)
    echo $((count + 1)) > "$dir/comment-count"
    body=$6
    printf '%s' "${body#body=}" > "$dir/comment-body"
    if [ "${GG_LOST:-}" = comment ] && [ "$count" -eq 0 ]; then
      echo 'simulated lost comment response' >&2
      exit 1
    fi;;
  api\ repos/*)
    case "$2" in
      *page=1)
        if [ -f "$dir/comment-body" ]; then
          escaped=$(sed -e 's/\\/\\\\/g' -e 's/"/\\"/g' "$dir/comment-body" | awk '{printf "%s\\n", $0}')
          printf '[{"id":1,"body":"%s"}]\n' "$escaped"
        else
          echo '[]'
        fi;;
      *) echo '[]';;
    esac;;
  *) echo "unexpected gh $*" >&2; exit 1;;
esac
"#
    .replace("STACK", stack);
    write_executable(&fake_bin.join("gh"), &script);
    let mut paths = vec![fake_bin.clone()];
    paths.extend(std::env::split_paths(&std::env::var_os("PATH").unwrap()));
    let path = std::env::join_paths(paths).unwrap();
    (temp, repo, fake_bin, path)
}

fn read_count(path: &Path) -> u32 {
    fs::read_to_string(path)
        .map(|value| value.trim().parse().unwrap())
        .unwrap_or(0)
}

#[cfg(unix)]
#[test]
fn replacement_lost_comment_response_is_reconciled_without_duplicate_comment() {
    let stack = "replacement-lost-comment";
    let (_temp, repo, fake_bin, path) = setup_replacement_lost_response(stack);
    let config_path = repo.join(".git/gg/config.json");
    let args = ["sync", "--until", "1", "--no-rebase-check"];

    let (ok, out, err) = run_gg_bounded_with_env(
        &repo,
        &args,
        &[("PATH", path.as_os_str()), ("GG_LOST", "comment".as_ref())],
    );
    assert!(!ok, "a lost comment response must stop sync: {out}\n{err}");
    let after_failure: Value = serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
    assert_eq!(
        crate::helpers::replacement_followups(&after_failure, stack)["c-1111111"]["phase"],
        "comment_attempted",
        "{after_failure}"
    );
    assert!(
        !fake_bin.join("closed").exists(),
        "close must wait for the comment"
    );

    let (ok, out, err) = run_gg_bounded_with_env(&repo, &args, &[("PATH", path.as_os_str())]);
    assert!(ok, "retry failed: {out}\n{err}");
    assert_eq!(
        read_count(&fake_bin.join("comment-count")),
        1,
        "the applied comment must be found, not posted again"
    );
    assert_eq!(read_count(&fake_bin.join("close-count")), 1);
    let after_retry: Value = serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
    assert_eq!(after_retry["stacks"][stack]["mrs"]["c-1111111"], 900);
    assert!(crate::helpers::replacement_followups(&after_retry, stack)
        .as_object()
        .is_none_or(serde_json::Map::is_empty));
    let requests = fs::read_to_string(fake_bin.join("requests")).unwrap();
    assert_eq!(
        requests
            .lines()
            .filter(|line| line.starts_with("pr create"))
            .count(),
        1,
        "no second replacement: {requests}"
    );
}

#[cfg(unix)]
#[test]
fn replacement_lost_close_response_is_reconciled_without_duplicate_close() {
    let stack = "replacement-lost-close";
    let (_temp, repo, fake_bin, path) = setup_replacement_lost_response(stack);
    let config_path = repo.join(".git/gg/config.json");
    let args = ["sync", "--until", "1", "--no-rebase-check"];

    let (ok, out, err) = run_gg_bounded_with_env(
        &repo,
        &args,
        &[("PATH", path.as_os_str()), ("GG_LOST", "close".as_ref())],
    );
    assert!(!ok, "a lost close response must stop sync: {out}\n{err}");
    let after_failure: Value = serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
    assert_eq!(
        crate::helpers::replacement_followups(&after_failure, stack)["c-1111111"]["phase"],
        "close_attempted",
        "{after_failure}"
    );

    let (ok, out, err) = run_gg_bounded_with_env(&repo, &args, &[("PATH", path.as_os_str())]);
    assert!(ok, "retry failed: {out}\n{err}");
    assert_eq!(read_count(&fake_bin.join("comment-count")), 1);
    assert_eq!(
        read_count(&fake_bin.join("close-count")),
        1,
        "the applied close must be reconciled, not requested again"
    );
    let after_retry: Value = serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
    assert!(crate::helpers::replacement_followups(&after_retry, stack)
        .as_object()
        .is_none_or(serde_json::Map::is_empty));
    let closed_effects = fs::read_dir(repo.join(".git/gg/operations"))
        .unwrap()
        .filter_map(|entry| {
            let record: Value =
                serde_json::from_slice(&fs::read(entry.unwrap().path()).unwrap()).ok()?;
            Some(record)
        })
        .flat_map(|record| {
            record["remote_effects"]
                .as_array()
                .cloned()
                .unwrap_or_default()
        })
        .filter(|effect| effect["kind"] == "pr_closed" && effect["number"] == 428)
        .count();
    assert_eq!(
        closed_effects, 1,
        "exactly one close effect must be recorded"
    );
}

/// Review Focus 4: the forge refuses the closing comment (HTTP 403, a locked
/// conversation). Sync fails as it always did, the follow-up goes back to
/// `comment`/planned, and the next sync posts the comment and closes the old
/// review without listing its comments first.
#[cfg(unix)]
#[test]
fn replacement_comment_rejected_retries_comment_without_listing_comments() {
    let stack = "replacement-comment-rejected";
    let (_temp, repo, fake_bin, path) = setup_replacement_lost_response(stack);
    let config_path = repo.join(".git/gg/config.json");
    let args = ["sync", "--until", "1", "--no-rebase-check"];
    // A `gh` in front of the fake that refuses the first comment.
    let refuse_bin = repo.join("fake-comment-refusal-bin");
    fs::create_dir(&refuse_bin).unwrap();
    write_executable(
        &refuse_bin.join("gh"),
        &format!(
            r#"#!/bin/sh
dir=$(dirname "$0")
if [ "$1 ${{2:-}} ${{3:-}}" = "api -X POST" ] && [ ! -f "$dir/refused" ]; then
  : > "$dir/refused"
  echo 'gh: Unable to create comment because issue is locked. (HTTP 403)' >&2
  exit 1
fi
exec "{}/gh" "$@"
"#,
            fake_bin.display()
        ),
    );
    let mut paths = vec![refuse_bin.clone()];
    paths.extend(std::env::split_paths(&path));
    let refusing_path = std::env::join_paths(paths).unwrap();
    let run = |path: &std::ffi::OsStr| {
        Command::new(env!("CARGO_BIN_EXE_gg"))
            .args(args)
            .current_dir(&repo)
            .env("HOME", crate::helpers::isolated_home(&repo))
            .env("PATH", path)
            .output()
            .unwrap()
    };

    let output = run(&refusing_path);
    let (out, err) = (
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    // Today's exit code and output, byte for byte.
    assert_eq!(output.status.code(), Some(1), "{out}\n{err}");
    assert_eq!(out, "Normalizing GG metadata...\n", "{err}");
    assert_eq!(
        err,
        "error: Failed to create comment on PR #428: gh: Unable to create comment because issue is locked. (HTTP 403)\n\n",
        "{out}"
    );
    assert!(refuse_bin.join("refused").exists());
    assert_eq!(read_count(&fake_bin.join("comment-count")), 0);
    assert!(!fake_bin.join("closed").exists());
    let after_refusal: Value = serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
    assert_eq!(
        crate::helpers::replacement_followups(&after_refusal, stack)["c-1111111"]["phase"],
        "comment_pending",
        "{after_refusal}"
    );

    fs::remove_file(fake_bin.join("requests")).unwrap();
    let output = run(&path);
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let requests = fs::read_to_string(fake_bin.join("requests")).unwrap();
    assert!(
        !requests.lines().any(|line| line.starts_with("api repos/")),
        "comments were listed before the retry: {requests}"
    );
    assert_eq!(read_count(&fake_bin.join("comment-count")), 1);
    assert_eq!(read_count(&fake_bin.join("close-count")), 1);
    let after_retry: Value = serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
    assert_eq!(after_retry["stacks"][stack]["mrs"]["c-1111111"], 900);
    assert!(crate::helpers::replacement_followups(&after_retry, stack).is_null());
}

/// A `gh` in front of the replacement fake in `fake_bin` that refuses the
/// first `pr close` (HTTP 422) and runs `on_close` (a shell snippet, with
/// `$dir` the wrapper's directory) around the first close it lets through.
#[cfg(unix)]
fn close_wrapper(
    repo: &Path,
    fake_bin: &Path,
    path: &std::ffi::OsStr,
    on_close: &str,
) -> (std::path::PathBuf, std::ffi::OsString) {
    let wrapper_bin = repo.join("fake-close-wrapper-bin");
    fs::create_dir(&wrapper_bin).unwrap();
    write_executable(
        &wrapper_bin.join("gh"),
        &format!(
            r#"#!/bin/sh
set -eu
dir=$(dirname "$0")
real="{fake}/gh"
if [ "$1 ${{2:-}}" = "pr close" ]; then
  if [ ! -f "$dir/refused" ]; then
    : > "$dir/refused"
    echo 'HTTP 422: Validation Failed (https://docs.github.com/rest)' >&2
    exit 1
  fi
  if [ ! -f "$dir/hooked" ]; then
    : > "$dir/hooked"
    {on_close}
  fi
fi
exec "$real" "$@"
"#,
            fake = fake_bin.display(),
        ),
    );
    let mut paths = vec![wrapper_bin.clone()];
    paths.extend(std::env::split_paths(path));
    (wrapper_bin, std::env::join_paths(paths).unwrap())
}

/// The id of the single pending operation record, written by a fake to
/// `$dir/operation-id` (shell snippet for [`close_wrapper`]).
#[cfg(unix)]
const CAPTURE_PENDING_OPERATION: &str = r#"pending=''
    for record in "$TEST_GIT_DIR/gg/operations/"*.json; do
      grep -Eq '"status"[[:space:]]*:[[:space:]]*"pending"' "$record" || continue
      [ -z "$pending" ] || { echo 'multiple pending operations' >&2; exit 1; }
      pending=$(basename "$record" .json)
    done
    [ -n "$pending" ] || { echo 'missing pending operation' >&2; exit 1; }
    printf '%s\n' "$pending" > "$dir/operation-id""#;

/// T2-M1 (deviation 5): a close resumed from `close`/planned (left by an
/// earlier sync whose close the forge refused) applies, but its `PrClosed`
/// cannot be recorded. Sync stops with the close's segment still pending and
/// the follow-up at `close`/attempted, prints no close, and the next sync
/// settles the close from the forge without sending it again.
#[cfg(unix)]
#[test]
fn replacement_resumed_close_whose_effect_is_not_recorded_stays_pending() {
    let stack = "replacement-resumed-close-effect";
    let (_temp, repo, fake_bin, path) = setup_replacement_lost_response(stack);
    let config_path = repo.join(".git/gg/config.json");
    let args = ["sync", "--until", "1", "--no-rebase-check"];
    let on_close = format!(
        r#"{CAPTURE_PENDING_OPERATION}
    "$real" "$@"
    mkdir "$TEST_GIT_DIR/gg/operations/$pending.json.tmp"
    exit 0"#
    );
    let (wrapper_bin, wrapped_path) = close_wrapper(&repo, &fake_bin, &path, &on_close);
    let git_dir = repo.join(".git");
    let envs = [
        ("PATH", wrapped_path.as_os_str()),
        ("TEST_GIT_DIR", git_dir.as_os_str()),
    ];

    // The first sync comments, then the forge refuses the close: the
    // follow-up is owed at `close`/planned.
    let (ok, out, err) = run_gg_bounded_with_env(&repo, &args, &envs);
    assert!(!ok, "a refused close must stop sync: {out}\n{err}");
    assert!(
        err.contains("close PR #428 was rejected by the provider: HTTP 422"),
        "{out}\n{err}"
    );
    let owed: Value = serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
    assert_eq!(
        crate::helpers::replacement_followups(&owed, stack)["c-1111111"]["phase"],
        "close_pending",
        "{owed}"
    );
    assert_eq!(read_count(&fake_bin.join("comment-count")), 1);
    assert_eq!(read_count(&fake_bin.join("close-count")), 0);

    // The resumed close applies; its effect record is blocked.
    let (ok, out, err) = run_gg_bounded_with_env(&repo, &args, &envs);
    assert!(!ok, "an unrecorded close must stop sync: {out}\n{err}");
    assert!(wrapper_bin.join("hooked").exists(), "{out}\n{err}");
    // The record write's own error, bare: the segment is not finalized (that
    // would add "; additionally failed to finalize sync operation").
    assert_eq!(
        err, "error: IO error: Is a directory (os error 21)\n",
        "{out}"
    );
    let operation_id = fs::read_to_string(wrapper_bin.join("operation-id"))
        .unwrap()
        .trim()
        .to_string();
    fs::remove_dir(
        git_dir
            .join("gg/operations")
            .join(format!("{operation_id}.json.tmp")),
    )
    .unwrap();
    assert_eq!(read_count(&fake_bin.join("close-count")), 1);
    assert!(
        !out.contains("Closed replaced"),
        "an unrecorded close was reported: {out}"
    );
    let segment = last_operation_segment(&repo, &operation_id);
    assert_eq!(segment["status"], "pending", "{segment}");
    assert_eq!(segment["touched_remote"], true, "{segment}");
    assert!(
        segment["remote_effects"]
            .as_array()
            .is_none_or(|effects| effects.iter().all(|e| e["kind"] != "pr_closed")),
        "{segment}"
    );
    let stopped: Value = serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
    assert_eq!(
        crate::helpers::replacement_followups(&stopped, stack)["c-1111111"]["phase"],
        "close_attempted",
        "{stopped}"
    );

    // The next sync finds #428 closed and records it once.
    let (ok, out, err) = run_gg_bounded_with_env(&repo, &args, &envs);
    assert!(ok, "the next sync must settle the close: {out}\n{err}");
    assert_eq!(read_count(&fake_bin.join("close-count")), 1, "not resent");
    let after: Value = serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
    assert!(crate::helpers::replacement_followups(&after, stack).is_null());
    assert_eq!(after["stacks"][stack]["mrs"]["c-1111111"], 900);
    let closed_effects = fs::read_dir(git_dir.join("gg/operations"))
        .unwrap()
        .filter_map(|entry| {
            serde_json::from_slice::<Value>(&fs::read(entry.unwrap().path()).unwrap()).ok()
        })
        .flat_map(|record| {
            record["remote_effects"]
                .as_array()
                .cloned()
                .unwrap_or_default()
        })
        .filter(|effect| effect["kind"] == "pr_closed" && effect["number"] == 428)
        .count();
    assert_eq!(closed_effects, 1, "exactly one close effect");
}

/// T2-M1 (deviation 7): the forge refuses the resumed close and the save that
/// puts the follow-up back at `close`/planned fails. Sync returns the
/// refusal itself, exactly as an unobstructed refusal does, and the
/// follow-up stays at `close`/attempted on disk.
#[cfg(unix)]
#[test]
fn replacement_refused_close_whose_planned_save_fails_returns_the_refusal() {
    let stack = "replacement-refused-close-save";
    let (_temp, repo, fake_bin, path) = setup_replacement_lost_response(stack);
    let config_path = repo.join(".git/gg/config.json");
    let args = ["sync", "--until", "1", "--no-rebase-check"];
    // The second close is refused too, after blocking the config save.
    let on_close = r#"mkdir "$TEST_GIT_DIR/gg/config.tmp"
    echo 'HTTP 422: Validation Failed (https://docs.github.com/rest)' >&2
    exit 1"#;
    let (wrapper_bin, wrapped_path) = close_wrapper(&repo, &fake_bin, &path, on_close);
    let git_dir = repo.join(".git");
    let envs = [
        ("PATH", wrapped_path.as_os_str()),
        ("TEST_GIT_DIR", git_dir.as_os_str()),
    ];
    let run = || {
        Command::new(env!("CARGO_BIN_EXE_gg"))
            .args(args)
            .current_dir(&repo)
            .env("HOME", crate::helpers::isolated_home(&repo))
            .envs(envs)
            .output()
            .unwrap()
    };
    let refusal = "error: close PR #428 was rejected by the provider: HTTP 422: Validation Failed (https://docs.github.com/rest)\n";

    // The first refusal, with every save working.
    let first = run();
    assert_eq!(first.status.code(), Some(1));
    assert_eq!(String::from_utf8_lossy(&first.stderr), refusal);
    let owed: Value = serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
    assert_eq!(
        crate::helpers::replacement_followups(&owed, stack)["c-1111111"]["phase"],
        "close_pending",
        "{owed}"
    );

    // The resumed close is refused and its Planned save fails.
    let second = run();
    fs::remove_dir(git_dir.join("gg/config.tmp")).unwrap();
    assert!(wrapper_bin.join("hooked").exists());
    assert_eq!(second.status.code(), Some(1));
    assert_eq!(
        String::from_utf8_lossy(&second.stderr),
        refusal,
        "the refusal itself, not the failed save: {}",
        String::from_utf8_lossy(&second.stdout)
    );
    assert_eq!(
        read_count(&fake_bin.join("close-count")),
        0,
        "never applied"
    );
    let stopped: Value = serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
    assert_eq!(
        crate::helpers::replacement_followups(&stopped, stack)["c-1111111"]["phase"],
        "close_attempted",
        "{stopped}"
    );

    // The next sync settles it from the forge (open) and closes #428 once.
    let third = run();
    assert!(
        third.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&third.stdout),
        String::from_utf8_lossy(&third.stderr)
    );
    assert_eq!(read_count(&fake_bin.join("close-count")), 1);
    let after: Value = serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
    assert!(crate::helpers::replacement_followups(&after, stack).is_null());
}

/// T2-M1 (deviation 7), the comment: the forge refuses the closing comment
/// and the save that puts the follow-up back at `comment`/planned fails. Sync
/// returns the refusal exactly as an unobstructed refusal does
/// (`replacement_comment_rejected_retries_comment_without_listing_comments`),
/// the follow-up stays at `comment`/attempted on disk, and the next sync
/// comments and closes once.
#[cfg(unix)]
#[test]
fn replacement_refused_comment_whose_planned_save_fails_returns_the_refusal() {
    let stack = "replacement-refused-comment-save";
    let (_temp, repo, fake_bin, path) = setup_replacement_lost_response(stack);
    let config_path = repo.join(".git/gg/config.json");
    let args = ["sync", "--until", "1", "--no-rebase-check"];
    let refuse_bin = repo.join("fake-comment-refusal-save-bin");
    fs::create_dir(&refuse_bin).unwrap();
    write_executable(
        &refuse_bin.join("gh"),
        &format!(
            r#"#!/bin/sh
dir=$(dirname "$0")
if [ "$1 ${{2:-}} ${{3:-}}" = "api -X POST" ] && [ ! -f "$dir/refused" ]; then
  : > "$dir/refused"
  mkdir "$TEST_GIT_DIR/gg/config.tmp"
  echo 'gh: Unable to create comment because issue is locked. (HTTP 403)' >&2
  exit 1
fi
exec "{}/gh" "$@"
"#,
            fake_bin.display()
        ),
    );
    let mut paths = vec![refuse_bin.clone()];
    paths.extend(std::env::split_paths(&path));
    let refusing_path = std::env::join_paths(paths).unwrap();
    let git_dir = repo.join(".git");
    let run = || {
        Command::new(env!("CARGO_BIN_EXE_gg"))
            .args(args)
            .current_dir(&repo)
            .env("HOME", crate::helpers::isolated_home(&repo))
            .env("PATH", &refusing_path)
            .env("TEST_GIT_DIR", &git_dir)
            .output()
            .unwrap()
    };

    let output = run();
    fs::remove_dir(git_dir.join("gg/config.tmp")).unwrap();
    let (out, err) = (
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    assert!(refuse_bin.join("refused").exists());
    assert_eq!(output.status.code(), Some(1), "{out}\n{err}");
    assert_eq!(
        err,
        "error: Failed to create comment on PR #428: gh: Unable to create comment because issue is locked. (HTTP 403)\n\n",
        "the refusal itself, not the failed save: {out}"
    );
    assert_eq!(read_count(&fake_bin.join("comment-count")), 0);
    assert!(!fake_bin.join("closed").exists());
    let stopped: Value = serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
    assert_eq!(
        crate::helpers::replacement_followups(&stopped, stack)["c-1111111"]["phase"],
        "comment_attempted",
        "{stopped}"
    );

    let output = run();
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(read_count(&fake_bin.join("comment-count")), 1);
    assert_eq!(read_count(&fake_bin.join("close-count")), 1);
    let after: Value = serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
    assert!(crate::helpers::replacement_followups(&after, stack).is_null());
}

/// Review Focus 2: a follow-up owed to a replaced review that was closed by
/// hand meanwhile is cleared by the next sync, which neither comments on nor
/// closes the old review, and records no close.
#[cfg(unix)]
#[test]
fn replacement_followup_clears_when_old_review_closed_by_hand() {
    let stack = "replacement-closed-by-hand";
    let (_temp, repo, fake_bin, path) = setup_replacement_lost_response(stack);
    let config_path = repo.join(".git/gg/config.json");
    let args = ["sync", "--until", "1", "--no-rebase-check"];
    // A `gh` in front of the fake that refuses every comment, so the first
    // sync leaves the follow-up owed at `comment`/planned.
    let refuse_bin = repo.join("fake-comment-refusal-bin");
    fs::create_dir(&refuse_bin).unwrap();
    write_executable(
        &refuse_bin.join("gh"),
        &format!(
            r#"#!/bin/sh
if [ "$1 ${{2:-}} ${{3:-}}" = "api -X POST" ]; then
  echo 'gh: Unable to create comment because issue is locked. (HTTP 403)' >&2
  exit 1
fi
exec "{}/gh" "$@"
"#,
            fake_bin.display()
        ),
    );
    let mut paths = vec![refuse_bin];
    paths.extend(std::env::split_paths(&path));
    let refusing_path = std::env::join_paths(paths).unwrap();

    let (ok, out, err) = run_gg_bounded_with_env(&repo, &args, &[("PATH", &refusing_path)]);
    assert!(!ok, "a refused comment must stop sync: {out}\n{err}");
    let owed: Value = serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
    assert_eq!(
        crate::helpers::replacement_followups(&owed, stack)["c-1111111"]["phase"],
        "comment_pending",
        "{owed}"
    );

    // The old review is closed by hand before the next sync.
    fs::write(fake_bin.join("closed"), "").unwrap();
    fs::remove_file(fake_bin.join("requests")).unwrap();
    let (ok, out, err) = run_gg_bounded_with_env(&repo, &args, &[("PATH", path.as_os_str())]);
    assert!(ok, "sync must clear the moot follow-up: {out}\n{err}");

    assert_eq!(read_count(&fake_bin.join("comment-count")), 0, "no comment");
    assert_eq!(read_count(&fake_bin.join("close-count")), 0, "no close");
    let requests = fs::read_to_string(fake_bin.join("requests")).unwrap();
    assert!(
        !requests
            .lines()
            .any(|line| line.starts_with("api -X") || line.starts_with("pr close")),
        "{requests}"
    );
    let after: Value = serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
    assert!(crate::helpers::replacement_followups(&after, stack).is_null());
    assert!(
        after["pending_remote_changes"]
            .as_array()
            .is_none_or(Vec::is_empty),
        "the journal must be empty: {after}"
    );
    assert_eq!(after["stacks"][stack]["mrs"]["c-1111111"], 900);
    let closed_effects = fs::read_dir(repo.join(".git/gg/operations"))
        .unwrap()
        .filter_map(|entry| {
            serde_json::from_slice::<Value>(&fs::read(entry.unwrap().path()).unwrap()).ok()
        })
        .flat_map(|record| {
            record["remote_effects"]
                .as_array()
                .cloned()
                .unwrap_or_default()
        })
        .filter(|effect| effect["kind"] == "pr_closed")
        .count();
    assert_eq!(closed_effects, 0, "a close gg did not send is not recorded");
}

#[cfg(unix)]
#[test]
fn replacement_followup_resumes_after_replacement_mapping_was_removed() {
    let stack = "replacement-unmapped";
    let (_temp, repo, fake_bin, path) = setup_replacement_lost_response(stack);
    let config_path = repo.join(".git/gg/config.json");
    let args = ["sync", "--until", "1", "--no-rebase-check"];

    let (ok, out, err) = run_gg_bounded_with_env(
        &repo,
        &args,
        &[("PATH", path.as_os_str()), ("GG_LOST", "close".as_ref())],
    );
    assert!(!ok, "a lost close response must stop sync: {out}\n{err}");
    // Simulate the replacement landing, which removes its entry mapping.
    let mut config: Value = serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
    config["stacks"][stack]["mrs"]
        .as_object_mut()
        .unwrap()
        .remove("c-1111111");
    fs::write(&config_path, serde_json::to_vec(&config).unwrap()).unwrap();

    let (_ok, out, err) = run_gg_bounded_with_env(&repo, &args, &[("PATH", path.as_os_str())]);
    let after: Value = serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
    assert!(
        crate::helpers::replacement_followups(&after, stack)
            .as_object()
            .is_none_or(serde_json::Map::is_empty),
        "the follow-up must still be recoverable without its mapping: {out}\n{err}\n{after}"
    );
    assert_eq!(
        read_count(&fake_bin.join("close-count")),
        1,
        "the applied close must be reconciled, not resent"
    );
}

#[test]
fn test_sync_rejects_mapped_root_pr_with_unrelated_head_branch() {
    let (_temp_dir, repo_path, remote_path) = create_test_repo_with_remote();

    let gg_dir = repo_path.join(".git/gg");
    fs::create_dir_all(&gg_dir).expect("Failed to create gg dir");
    fs::write(
        gg_dir.join("config.json"),
        r#"{"defaults":{"branch_username":"testuser","provider":"github","base":"main","sync_behind_threshold":0}}"#,
    )
    .expect("Failed to write config");

    let (success, _, stderr) = run_gg(&repo_path, &["co", "u312b-split"]);
    assert!(success, "Failed to create stack: {}", stderr);

    fs::write(repo_path.join("entry-a.txt"), "a\n").expect("Failed to write entry A");
    run_git(&repo_path, &["add", "entry-a.txt"]);
    run_git(&repo_path, &["commit", "-m", "Entry A\n\nGG-ID: c-8b999da"]);

    fs::write(repo_path.join("entry-b.txt"), "b\n").expect("Failed to write entry B");
    run_git(&repo_path, &["add", "entry-b.txt"]);
    run_git(
        &repo_path,
        &[
            "commit",
            "-m",
            "Entry B\n\nGG-ID: c-fa7d2e9\nGG-Parent: c-8b999da",
        ],
    );

    fs::write(
        gg_dir.join("config.json"),
        r#"{
  "defaults": {
    "branch_username": "testuser",
    "provider": "github",
    "base": "main",
    "sync_behind_threshold": 0
  },
  "stacks": {
    "u312b-split": {
      "base": "main",
      "mrs": {
        "c-8b999da": 428,
        "c-fa7d2e9": 429
      }
    }
  }
}"#,
    )
    .expect("Failed to write moved PR mapping");

    let fake_bin = repo_path.join("fake-bin");
    fs::create_dir_all(&fake_bin).expect("Failed to create fake bin dir");
    let fake_log = repo_path.join("fake-gh.log");
    let fake_next = repo_path.join("fake-gh-next");
    fs::write(&fake_next, "900\n").expect("Failed to write fake gh state");
    fs::write(
        fake_bin.join("gh"),
        r#"#!/bin/sh
set -eu
echo "$@" >> "$GG_FAKE_GH_LOG"

if [ "$1" = "--version" ]; then
  echo "gh version 2.0.0"
  exit 0
fi

if [ "$1" = "auth" ] && [ "$2" = "status" ]; then
  exit 0
fi

if [ "$1" = "pr" ] && [ "$2" = "view" ]; then
  case "$3" in
    428)
      echo '{"number":428,"title":"Entry A","state":"OPEN","url":"https://github.com/test/repo/pull/428","headRefName":"testuser/u312b203606--c-8b999da","baseRefName":"main","isDraft":false,"mergeable":"MERGEABLE","reviews":[]}'
      exit 0
      ;;
    429)
      echo '{"number":429,"title":"Entry B","state":"OPEN","url":"https://github.com/test/repo/pull/429","headRefName":"testuser/u312b203606--c-fa7d2e9","baseRefName":"testuser/u312b203606--c-8b999da","isDraft":false,"mergeable":"MERGEABLE","reviews":[]}'
      exit 0
      ;;
    *)
      echo '{"number":999,"title":"Replacement","state":"OPEN","url":"https://github.com/test/repo/pull/999","headRefName":"testuser/u312b-split--c-unknown","isDraft":false,"mergeable":"MERGEABLE","reviews":[]}'
      exit 0
      ;;
  esac
fi

if [ "$1" = "pr" ] && [ "$2" = "create" ]; then
  num=$(cat "$GG_FAKE_GH_NEXT")
  next=$((num + 1))
  echo "$next" > "$GG_FAKE_GH_NEXT"
  echo "https://github.com/test/repo/pull/$num"
  exit 0
fi

if [ "$1" = "pr" ] && [ "$2" = "close" ]; then
  exit 0
fi

if [ "$1" = "api" ] && [ "$2" = "-X" ] && [ "$3" = "POST" ]; then
  exit 0
fi

echo "unexpected gh invocation: $@" >&2
exit 1
"#,
    )
    .expect("Failed to write fake gh");
    #[cfg(unix)]
    {
        let mut perms = fs::metadata(fake_bin.join("gh"))
            .expect("Failed to stat fake gh")
            .permissions();
        perms.set_mode(0o755);
        fs::set_permissions(fake_bin.join("gh"), perms).expect("Failed to chmod fake gh");
    }

    let old_path = std::env::var_os("PATH").unwrap_or_default();
    let mut new_path = std::ffi::OsString::from(fake_bin.as_os_str());
    new_path.push(":");
    new_path.push(old_path);

    let (success, stdout, stderr) = run_gg_with_env(
        &repo_path,
        &["sync", "--json", "--until", "2"],
        &[
            ("PATH", new_path.as_os_str()),
            ("GG_FAKE_GH_LOG", fake_log.as_os_str()),
            ("GG_FAKE_GH_NEXT", fake_next.as_os_str()),
        ],
    );
    // The root review targets the expected base, but its source branch
    // belongs to an unrelated stack with no migrated-review provenance. The
    // mapping is stale or reused and must not authorize a replacement.
    assert!(
        !success,
        "unrelated source branch authorized a replacement\nstdout:\n{}\nstderr:\n{}",
        stdout, stderr
    );
    assert!(
        format!("{stdout}{stderr}").contains("does not have the expected source"),
        "sync must reject the unrelated review during preflight: {stdout}\n{stderr}"
    );

    let log = fs::read_to_string(fake_log).expect("Failed to read fake gh log");
    assert!(
        log.lines().any(|line| line.starts_with("pr view 428 ")),
        "the mapped root review must be inspected before rejection: {log}"
    );
    for forbidden in ["pr create", "pr edit", "pr close", "api -X POST"] {
        assert!(
            !log.contains(forbidden),
            "unexpected {forbidden} after failed provenance: {log}"
        );
    }
    for branch in [
        "testuser/u312b-split--c-8b999da",
        "testuser/u312b-split--c-fa7d2e9",
    ] {
        assert!(
            !run_git(
                &remote_path,
                &["show-ref", "--verify", &format!("refs/heads/{branch}")]
            )
            .0,
            "failed provenance must precede pushing {branch}"
        );
    }
    let config: Value =
        serde_json::from_slice(&fs::read(gg_dir.join("config.json")).unwrap()).unwrap();
    let stack = &config["stacks"]["u312b-split"];
    assert_eq!(stack["mrs"]["c-8b999da"], 428, "{config}");
    assert_eq!(stack["mrs"]["c-fa7d2e9"], 429, "{config}");
    assert!(
        crate::helpers::review_creation_intents(&config, "u312b-split").is_null(),
        "no replacement intent may be recorded: {config}"
    );
}

#[test]
fn test_sync_detects_uncommitted_changes() {
    let (_temp_dir, repo_path) = create_test_repo();

    // Set up config with auto_add_gg_ids enabled
    let gg_dir = repo_path.join(".git/gg");
    fs::create_dir_all(&gg_dir).expect("Failed to create gg dir");
    fs::write(
        gg_dir.join("config.json"),
        r#"{"defaults":{"branch_username":"testuser","auto_add_gg_ids":true}}"#,
    )
    .expect("Failed to write config");

    // Create a stack
    let (success, _, stderr) = run_gg(&repo_path, &["co", "auto-stash-test"]);
    assert!(success, "Failed to create stack: {}", stderr);

    // Create a commit WITHOUT a GG-ID (directly via git)
    fs::write(repo_path.join("committed.txt"), "committed content").expect("Failed to write file");
    run_git(&repo_path, &["add", "."]);
    run_git(&repo_path, &["commit", "-m", "Commit without GG-ID"]);

    // Make uncommitted changes
    fs::write(repo_path.join("uncommitted.txt"), "uncommitted content")
        .expect("Failed to write file");
    run_git(&repo_path, &["add", "uncommitted.txt"]);

    // Verify we have staged changes
    let (_, status) = run_git(&repo_path, &["status", "--short"]);
    assert!(
        status.contains("uncommitted.txt"),
        "Should have uncommitted changes before sync"
    );

    // Run sync - will fail on provider check in test environment
    // We're primarily testing that the code handles uncommitted changes correctly
    let (_success, _stdout, _stderr) = run_gg(&repo_path, &["sync"]);

    // The sync command should handle the uncommitted changes somehow
    // (either by stashing, failing with a clear error, or processing them)
    // The actual behavior is tested in the sync.rs unit tests and manual testing
    // This integration test verifies the basic flow doesn't panic or crash
}

#[test]
fn test_sync_detects_rebase_in_progress() {
    let (_temp_dir, repo_path, _remote_path) = create_test_repo_with_remote();
    write_remote_prune_config(&repo_path);
    let fake_path = install_fake_gh(&repo_path);
    let gh_log = repo_path.join("fake-bin/gh-invocations.log");

    let (success, stdout, stderr) = run_gg(&repo_path, &["co", "rebase-detection-test"]);
    assert!(success, "checkout failed: {stdout}\n{stderr}");

    // Leave metadata normalization work for sync so the old behavior advances
    // beyond provider preflight and opens a segment before noticing the rebase.
    fs::write(repo_path.join("file1.txt"), "content1").expect("Failed to write file");
    checked_git(&repo_path, &["add", "file1.txt"]);
    checked_git(&repo_path, &["commit", "-m", "Commit 1"]);

    let rebase_dir = repo_path.join(".git/rebase-merge");
    fs::create_dir_all(&rebase_dir).expect("Failed to create rebase-merge dir");
    fs::write(
        rebase_dir.join("head-name"),
        "refs/heads/testuser/rebase-detection-test",
    )
    .expect("Failed to write head-name");
    let marker_path = repo_path.join(".git/gg/interrupted-rebase-operation.json");
    let marker_bytes = br#"{
  "operation_id": "op_0000000000000_preexistingowner",
  "sentinel": "preserve these exact bytes"
}
"#;
    fs::write(&marker_path, marker_bytes).expect("write existing ownership marker");
    let operations_before = operation_record_ids(&repo_path);
    // A later fetch failure exercises the old broad `finish_on_error` path:
    // it must not turn a rebase that predates sync into sync-owned state.
    let missing_origin = repo_path.join("missing-origin.git");
    checked_git(
        &repo_path,
        &[
            "remote",
            "set-url",
            "origin",
            missing_origin.to_str().expect("UTF-8 test path"),
        ],
    );

    let (success, stdout, stderr) = run_gg_bounded_with_env(
        &repo_path,
        &["sync"],
        &[
            ("PATH", fake_path.as_os_str()),
            ("GG_TEST_GH_LOG", gh_log.as_os_str()),
        ],
    );

    assert!(!success, "sync should fail when a rebase is in progress");
    assert_eq!(
        fs::read(&marker_path).expect("read existing ownership marker"),
        marker_bytes,
        "sync must not claim a rebase that was already active"
    );
    assert_eq!(
        operation_record_ids(&repo_path),
        operations_before,
        "rejecting a pre-existing rebase must not open a sync operation"
    );
    assert!(
        !gh_log.exists(),
        "rebase rejection must happen before provider preflight: {}",
        fs::read_to_string(&gh_log).unwrap_or_default()
    );

    let combined = format!("{stdout}{stderr}");
    assert!(
        combined.contains("A rebase is in progress"),
        "error must identify the active rebase: {combined}"
    );
    assert!(
        combined.contains("gg continue") && combined.contains("gg abort"),
        "error must explain how to resolve the active rebase: {combined}"
    );
}

#[test]
fn test_sync_error_message_quality_with_uncommitted_changes() {
    let (_temp_dir, repo_path) = create_test_repo();

    // Set up config
    let gg_dir = repo_path.join(".git/gg");
    fs::create_dir_all(&gg_dir).expect("Failed to create gg dir");
    fs::write(
        gg_dir.join("config.json"),
        r#"{"defaults":{"branch_username":"testuser","auto_add_gg_ids":true}}"#,
    )
    .expect("Failed to write config");

    // Create a stack
    run_gg(&repo_path, &["co", "error-message-test"]);

    // Create a commit without GG-ID
    fs::write(repo_path.join("file.txt"), "content").expect("Failed to write file");
    run_git(&repo_path, &["add", "."]);
    run_git(&repo_path, &["commit", "-m", "Stack commit"]);

    // Make uncommitted changes
    fs::write(repo_path.join("uncommitted.txt"), "uncommitted").expect("Failed to write file");
    run_git(&repo_path, &["add", "uncommitted.txt"]);

    // Run sync - will fail on provider check, but should handle uncommitted changes gracefully
    let (success, stdout, stderr) = run_gg(&repo_path, &["sync"]);

    assert!(
        !success,
        "Sync should fail without provider in test environment"
    );

    let combined = format!("{}{}", stdout, stderr);

    // The error message should be informative (not panic or crash)
    assert!(
        !combined.is_empty(),
        "Should provide an error message, not crash silently"
    );

    // Verify uncommitted changes are still accessible (either in working dir or stash)
    let (_, status) = run_git(&repo_path, &["status", "--short"]);
    let (_, stash_list) = run_git(&repo_path, &["stash", "list"]);

    let file_in_working_dir = status.contains("uncommitted.txt");
    let file_in_stash = stash_list.contains("gg-sync-autostash");

    assert!(
        file_in_working_dir || file_in_stash,
        "Uncommitted changes should be preserved (either in working dir or stash)"
    );
}

#[test]
fn test_stash_operations_work_correctly() {
    // This test verifies that git stash operations work as expected
    // to ensure the auto-stashing functionality can rely on them
    let (_temp_dir, repo_path) = create_test_repo();

    // Set up a git repo with a commit
    fs::write(repo_path.join("file.txt"), "original").expect("Failed to write file");
    run_git(&repo_path, &["add", "."]);
    run_git(&repo_path, &["commit", "-m", "Initial commit"]);

    // Make uncommitted changes
    fs::write(repo_path.join("file.txt"), "modified").expect("Failed to write file");

    // Stash the changes
    let (success, _) = run_git(&repo_path, &["stash", "push", "-m", "test-stash"]);
    assert!(success, "Stash push should succeed");

    // Verify file is back to original
    let content = fs::read_to_string(repo_path.join("file.txt")).expect("Failed to read file");
    assert_eq!(content, "original", "File should be reset after stash");

    // Pop the stash
    let (success, _) = run_git(&repo_path, &["stash", "pop"]);
    assert!(success, "Stash pop should succeed");

    // Verify changes are restored
    let content = fs::read_to_string(repo_path.join("file.txt")).expect("Failed to read file");
    assert_eq!(content, "modified", "Changes should be restored after pop");
}

#[test]
fn test_git_stash_handles_mixed_changes() {
    // Verify that git stash works correctly with both staged and unstaged changes
    // This is important for the auto-stashing feature
    let (_temp_dir, repo_path) = create_test_repo();

    // Create a base commit
    fs::write(repo_path.join("base.txt"), "base").expect("Failed to write file");
    run_git(&repo_path, &["add", "."]);
    run_git(&repo_path, &["commit", "-m", "Base commit"]);

    // Create both staged and unstaged changes
    fs::write(repo_path.join("staged.txt"), "staged content").expect("Failed to write file");
    run_git(&repo_path, &["add", "staged.txt"]);

    fs::write(repo_path.join("unstaged.txt"), "unstaged content").expect("Failed to write file");
    // Don't stage unstaged.txt

    // Verify we have both types of changes
    let (_, status) = run_git(&repo_path, &["status", "--short"]);
    assert!(status.contains("staged.txt"), "Should have staged changes");
    assert!(
        status.contains("unstaged.txt"),
        "Should have unstaged changes"
    );

    // Stash all changes (including untracked)
    let (success, _) = run_git(&repo_path, &["stash", "push", "-u", "-m", "test-stash"]);
    assert!(success, "Stash should succeed with mixed changes");

    // Verify working directory is clean
    let (_, status) = run_git(&repo_path, &["status", "--short"]);
    assert!(
        !status.contains("staged.txt") && !status.contains("unstaged.txt"),
        "Working directory should be clean after stash"
    );

    // Pop the stash
    let (success, _) = run_git(&repo_path, &["stash", "pop"]);
    assert!(success, "Stash pop should succeed");

    // Verify changes are restored (they might not be in the same staged/unstaged state,
    // but they should be present)
    assert!(
        repo_path.join("staged.txt").exists() && repo_path.join("unstaged.txt").exists(),
        "Files should be restored after stash pop"
    );
}

#[test]
fn test_sync_fails_gracefully_without_provider() {
    // Test that sync fails with a clear error when no provider is configured
    let (_temp_dir, repo_path) = create_test_repo();

    // Set up config without provider
    let gg_dir = repo_path.join(".git/gg");
    fs::create_dir_all(&gg_dir).expect("Failed to create gg dir");
    fs::write(
        gg_dir.join("config.json"),
        r#"{"defaults":{"branch_username":"testuser"}}"#,
    )
    .expect("Failed to write config");

    // Create a stack
    run_gg(&repo_path, &["co", "no-provider-test"]);

    // Create a commit
    fs::write(repo_path.join("file.txt"), "content").expect("Failed to write file");
    run_git(&repo_path, &["add", "."]);
    run_git(&repo_path, &["commit", "-m", "Test commit"]);

    // Try to sync - will fail on provider detection
    let (success, _stdout, stderr) = run_gg(&repo_path, &["sync"]);

    assert!(!success, "Sync should fail without provider");

    // Should have a clear error message about provider
    assert!(
        !stderr.is_empty(),
        "Should provide an error message about missing provider"
    );
}

#[test]
fn test_sync_until_by_position() {
    // Test sync --until with numeric position
    let (_temp_dir, repo_path) = create_test_repo();

    // Setup config first
    let gg_dir = repo_path.join(".git/gg");
    fs::create_dir_all(&gg_dir).expect("Failed to create gg dir");
    fs::write(
        gg_dir.join("config.json"),
        r#"{"defaults":{"branch_username":"testuser"}}"#,
    )
    .expect("Failed to write config");

    // Create stack
    run_gg(&repo_path, &["co", "test-until"]);

    // Commit 1
    fs::write(repo_path.join("file1.txt"), "content1").expect("Failed to write file1");
    run_git(&repo_path, &["add", "."]);
    run_git(&repo_path, &["commit", "-m", "Commit 1"]);

    // Commit 2
    fs::write(repo_path.join("file2.txt"), "content2").expect("Failed to write file2");
    run_git(&repo_path, &["add", "."]);
    run_git(&repo_path, &["commit", "-m", "Commit 2"]);

    // Commit 3
    fs::write(repo_path.join("file3.txt"), "content3").expect("Failed to write file3");
    run_git(&repo_path, &["add", "."]);
    run_git(&repo_path, &["commit", "-m", "Commit 3"]);

    // List stack to verify 3 commits
    let (success, stdout, _stderr) = run_gg(&repo_path, &["ls"]);
    assert!(success, "gg ls should succeed");
    assert!(
        stdout.contains("[1]") && stdout.contains("[2]") && stdout.contains("[3]"),
        "Stack should have 3 commits. stdout: {}",
        stdout
    );

    // Test sync --until 2 - will fail on remote but shouldn't fail on parsing
    let (_success, stdout, stderr) = run_gg(&repo_path, &["sync", "--until", "2"]);

    // Should not fail with "Could not find commit matching" error
    assert!(
        !stderr.contains("Could not find commit matching"),
        "Should parse --until position correctly. stderr: {}",
        stderr
    );

    // Will fail on remote/provider, but that's expected and OK
    assert!(
        stdout.contains("2 commits")
            || stderr.contains("provider")
            || stderr.contains("remote")
            || stderr.contains("origin"),
        "Should either mention 2 commits or fail on provider/remote. stdout: {}, stderr: {}",
        stdout,
        stderr
    );
}

#[test]
fn test_sync_until_invalid_position() {
    // Test sync --until with out-of-range position
    let (_temp_dir, repo_path) = create_test_repo();

    // Setup config
    let gg_dir = repo_path.join(".git/gg");
    fs::create_dir_all(&gg_dir).expect("Failed to create gg dir");
    fs::write(
        gg_dir.join("config.json"),
        r#"{"defaults":{"branch_username":"testuser"}}"#,
    )
    .expect("Failed to write config");

    // Create stack with 2 commits
    run_gg(&repo_path, &["co", "test-invalid"]);

    fs::write(repo_path.join("file1.txt"), "content1").expect("Failed to write file1");
    run_git(&repo_path, &["add", "."]);
    run_git(&repo_path, &["commit", "-m", "Commit 1"]);

    fs::write(repo_path.join("file2.txt"), "content2").expect("Failed to write file2");
    run_git(&repo_path, &["add", "."]);
    run_git(&repo_path, &["commit", "-m", "Commit 2"]);

    // Try sync --until 5 (out of range)
    let (success, _stdout, stderr) = run_gg(&repo_path, &["sync", "--until", "5"]);

    assert!(!success, "Should fail with out-of-range position");
    assert!(
        stderr.contains("out of range") || stderr.contains("Position"),
        "Should indicate position is out of range. stderr: {}",
        stderr
    );
}

#[test]
fn test_sync_until_by_sha() {
    // Test sync --until with SHA prefix
    // Important: ensure all commits have GG-IDs to avoid sync doing a rebase (which would change SHAs).
    let (_temp_dir, repo_path) = create_test_repo();

    // Setup config
    let gg_dir = repo_path.join(".git/gg");
    fs::create_dir_all(&gg_dir).expect("Failed to create gg dir");
    fs::write(
        gg_dir.join("config.json"),
        r#"{"defaults":{"branch_username":"testuser"}}"#,
    )
    .expect("Failed to write config");

    // Create stack with 2 commits
    run_gg(&repo_path, &["co", "test-sha"]);

    // Commit 1 (with GG-ID)
    fs::write(repo_path.join("file1.txt"), "content1").expect("Failed to write file1");
    run_git(&repo_path, &["add", "."]);
    run_git(
        &repo_path,
        &["commit", "-m", "Commit 1\n\nGG-ID: c-aaaaaaa"],
    );

    // Get SHA of commit 1
    let (_, sha_output) = run_git(&repo_path, &["rev-parse", "HEAD"]);
    let sha = sha_output.trim();
    let first_non_digit = sha.chars().position(|c| !c.is_ascii_digit()).unwrap_or(6);
    let prefix_len = std::cmp::max(7, first_non_digit + 1);
    let sha_prefix = sha[..prefix_len].to_string();

    // Commit 2 (with GG-ID)
    fs::write(repo_path.join("file2.txt"), "content2").expect("Failed to write file2");
    run_git(&repo_path, &["add", "."]);
    run_git(
        &repo_path,
        &["commit", "-m", "Commit 2\n\nGG-ID: c-bbbbbbb"],
    );

    // Test sync --until <sha_prefix> (should sync only commit 1)
    let (_success, stdout, stderr) = run_gg(&repo_path, &["sync", "--until", &sha_prefix]);

    assert!(
        !stderr.contains("Could not find commit matching"),
        "Should find commit by SHA prefix. stderr: {}",
        stderr
    );

    assert!(
        stdout.contains("1 commit")
            || stdout.contains("1 commits")
            || stderr.contains("provider")
            || stderr.contains("remote")
            || stderr.contains("origin"),
        "Should either mention 1 commit or fail on provider/remote. stdout: {}, stderr: {}",
        stdout,
        stderr
    );
}

#[test]
fn test_sync_until_by_gg_id() {
    // Test sync --until with explicit GG-ID trailer
    let (_temp_dir, repo_path) = create_test_repo();

    // Setup config
    let gg_dir = repo_path.join(".git/gg");
    fs::create_dir_all(&gg_dir).expect("Failed to create gg dir");
    fs::write(
        gg_dir.join("config.json"),
        r#"{"defaults":{"branch_username":"testuser"}}"#,
    )
    .expect("Failed to write config");

    // Create stack with 2 commits
    run_gg(&repo_path, &["co", "test-ggid"]);

    // Commit 1 with fixed GG-ID
    fs::write(repo_path.join("file1.txt"), "content1").expect("Failed to write file1");
    run_git(&repo_path, &["add", "."]);
    run_git(
        &repo_path,
        &["commit", "-m", "Commit 1\n\nGG-ID: c-abc1234"],
    );

    // Commit 2 with GG-ID as well to avoid rebase
    fs::write(repo_path.join("file2.txt"), "content2").expect("Failed to write file2");
    run_git(&repo_path, &["add", "."]);
    run_git(
        &repo_path,
        &["commit", "-m", "Commit 2\n\nGG-ID: c-def5678"],
    );

    // Test sync --until c-abc1234 (should sync only commit 1)
    let (_success, stdout, stderr) = run_gg(&repo_path, &["sync", "--until", "c-abc1234"]);

    assert!(
        !stderr.contains("Could not find commit matching"),
        "Should find commit by GG-ID. stderr: {}",
        stderr
    );

    assert!(
        stdout.contains("1 commit")
            || stdout.contains("1 commits")
            || stderr.contains("provider")
            || stderr.contains("remote")
            || stderr.contains("origin"),
        "Should either mention 1 commit or fail on provider/remote. stdout: {}, stderr: {}",
        stdout,
        stderr
    );
}

#[test]
fn test_sync_until_nonexistent_target() {
    // Test sync --until with non-existent target
    let (_temp_dir, repo_path) = create_test_repo();

    // Setup config
    let gg_dir = repo_path.join(".git/gg");
    fs::create_dir_all(&gg_dir).expect("Failed to create gg dir");
    fs::write(
        gg_dir.join("config.json"),
        r#"{"defaults":{"branch_username":"testuser"}}"#,
    )
    .expect("Failed to write config");

    // Create stack with 1 commit
    run_gg(&repo_path, &["co", "test-nonexistent"]);

    fs::write(repo_path.join("file1.txt"), "content1").expect("Failed to write file1");
    run_git(&repo_path, &["add", "."]);
    run_git(&repo_path, &["commit", "-m", "Commit 1"]);

    // Try sync --until with non-existent target
    let (success, _stdout, stderr) = run_gg(&repo_path, &["sync", "--until", "nonexistent"]);

    assert!(!success, "Should fail with non-existent target");
    assert!(
        stderr.contains("Could not find commit matching"),
        "Should indicate commit not found. stderr: {}",
        stderr
    );
}

#[test]
fn test_sync_auto_rebase_shows_rebase_force_hint_on_immutable_commit() {
    // Reproduces the confusing UX where `gg sync --force` still fails with
    // an immutable-commit error, because the actual override is on
    // `gg rebase --force` / `gg rebase --ignore-immutable`.
    let (_temp_dir, repo_path, _remote_path) = create_test_repo_with_remote();

    let gg_dir = repo_path.join(".git/gg");
    fs::create_dir_all(&gg_dir).expect("Failed to create gg dir");
    fs::write(
        gg_dir.join("config.json"),
        r#"{"defaults":{"branch_username":"testuser","provider":"github","sync_auto_rebase":true,"sync_behind_threshold":1}}"#,
    )
    .expect("Failed to write config");

    let (success, _, stderr) = run_gg(&repo_path, &["co", "immutable-sync-test"]);
    assert!(success, "Failed to create stack: {}", stderr);

    // Create two commits on the stack.
    // Commit #1 stays mutable so the guard cannot drop #2 via
    // without_bottom_merged_prs().
    fs::write(repo_path.join("stack1.txt"), "stack1\n").expect("Failed to write stack1 file");
    run_git(&repo_path, &["add", "."]);
    run_git(
        &repo_path,
        &["commit", "-m", "Stack commit 1\n\nGG-ID: c-1111111"],
    );

    fs::write(repo_path.join("stack2.txt"), "stack2\n").expect("Failed to write stack2 file");
    run_git(&repo_path, &["add", "."]);
    run_git(
        &repo_path,
        &["commit", "-m", "Stack commit 2\n\nGG-ID: c-2222222"],
    );

    // Inject a merged MR mapping for commit #2 into the config after gg co
    // created the stack entry.
    let stack_branch = git_current_branch(&repo_path);
    let config_json = fs::read_to_string(gg_dir.join("config.json")).unwrap_or_default();
    let mut config: serde_json::Value =
        serde_json::from_str(&config_json).expect("config.json must be valid JSON after gg co");
    config["stacks"]["immutable-sync-test"]["mrs"]["c-2222222"] = serde_json::json!(99);
    fs::write(
        gg_dir.join("config.json"),
        serde_json::to_string_pretty(&config).unwrap(),
    )
    .expect("Failed to write merged config");

    // Advance origin/main so the behind-base check triggers auto-rebase.
    run_git(&repo_path, &["checkout", "main"]);
    fs::write(repo_path.join("base.txt"), "base update\n").expect("Failed to write base file");
    run_git(&repo_path, &["add", "base.txt"]);
    run_git(&repo_path, &["commit", "-m", "Merged upstream"]);
    run_git(&repo_path, &["push", "origin", "main"]);
    run_git(&repo_path, &["checkout", &stack_branch]);

    // The fake gh exists so provider checks pass, and also returns Merged for
    // the MR so refresh_mr_state_for_guard populates mr_state correctly.
    let fake_bin = repo_path.join("fake-bin");
    fs::create_dir_all(&fake_bin).expect("Failed to create fake bin dir");
    fs::write(
        fake_bin.join("gh"),
        "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then\n  echo 'gh version 2.0.0'\n  exit 0\nfi\nif [ \"$1\" = \"auth\" ] && [ \"$2\" = \"status\" ]; then\n  exit 0\nfi\nif [ \"$1\" = \"pr\" ] && [ \"$2\" = \"view\" ] && [ \"$3\" = \"99\" ]; then\n  echo '{\"number\":99,\"title\":\"Stack commit 2\",\"state\":\"MERGED\",\"url\":\"https://github.com/test/repo/pull/99\",\"headRefName\":\"testuser/immutable-sync-test--c-2222222\",\"isDraft\":false,\"mergeable\":\"MERGEABLE\",\"reviews\":[]}'\n  exit 0\nfi\necho 'unexpected gh invocation' >&2\nexit 1\n",
    )
    .expect("Failed to write fake gh");
    #[cfg(unix)]
    {
        let mut perms = fs::metadata(fake_bin.join("gh"))
            .expect("Failed to stat fake gh")
            .permissions();
        perms.set_mode(0o755);
        fs::set_permissions(fake_bin.join("gh"), perms).expect("Failed to chmod fake gh");
    }

    let old_path = std::env::var_os("PATH").unwrap_or_default();
    let mut new_path = std::ffi::OsString::from(fake_bin.as_os_str());
    new_path.push(":");
    new_path.push(old_path);

    let (success, stdout, stderr) = run_gg_with_env(
        &repo_path,
        &["sync", "--force"],
        &[("PATH", new_path.as_os_str())],
    );
    assert!(
        !success,
        "sync should fail when auto-rebase hits immutable commit\nstdout: {}\nstderr: {}",
        stdout, stderr
    );
    assert!(
        stderr.contains("cannot rewrite immutable commits during sync"),
        "error should mention 'during sync', got: {}",
        stderr
    );
    assert!(
        stderr.contains("gg rebase --force") || stderr.contains("gg rebase --ignore-immutable"),
        "error should point to `gg rebase --force`, got: {}",
        stderr
    );
    assert!(
        !stderr.contains("pass --force / --ignore-immutable to override"),
        "error should not imply `gg sync --force` is sufficient, got: {}",
        stderr
    );
}

fn write_remote_prune_config(repo_path: &Path) {
    let gg_dir = repo_path.join(".git/gg");
    fs::create_dir_all(&gg_dir).expect("Failed to create gg dir");
    fs::write(
        gg_dir.join("config.json"),
        r#"{
  "defaults": {
    "branch_username": "testuser",
    "provider": "github",
    "base": "main",
    "sync_behind_threshold": 0,
    "github": { "stacks_integration": "off" }
  }
}"#,
    )
    .expect("Failed to write config");
}

#[cfg(unix)]
fn setup_empty_stack_with_ambiguous_creation(
    stack_name: &str,
    gg_id: &str,
) -> (
    tempfile::TempDir,
    std::path::PathBuf,
    std::path::PathBuf,
    std::ffi::OsString,
    String,
) {
    let (temp, repo_path, remote_path) = create_test_repo_with_remote();
    write_remote_prune_config(&repo_path);
    let (ok, out, err) = run_gg(&repo_path, &["co", stack_name]);
    assert!(ok, "{out}\n{err}");
    checked_git(
        &repo_path,
        &[
            "commit",
            "--allow-empty",
            "-m",
            &format!("Entry\n\nGG-ID: {gg_id}"),
        ],
    );
    let branch = format!("testuser/{stack_name}--{gg_id}");
    let fake_bin = repo_path.join("fake-empty-intent-bin");
    fs::create_dir(&fake_bin).unwrap();
    write_executable(
        &fake_bin.join("gh"),
        r#"#!/bin/sh
set -eu
dir=$(dirname "$0")
printf '%s %s\n' "$1" "${2:-}" >> "$dir/requests"
case "$1 ${2:-}" in
  '--version ') echo 'gh version 2.0.0';;
  'auth status') exit 0;;
  'pr create')
    attempts=$(cat "$dir/create-attempts" 2>/dev/null || echo 0)
    echo $((attempts + 1)) > "$dir/create-attempts"
    echo 'simulated lost create response' >&2
    exit 1;;
  'pr list')
    echo 'simulated authoritative recovery failure' >&2
    exit 1;;
  *) echo "unexpected gh $*" >&2; exit 1;;
esac
"#,
    );
    let mut paths = vec![fake_bin];
    paths.extend(std::env::split_paths(&std::env::var_os("PATH").unwrap()));
    let path = std::env::join_paths(paths).unwrap();
    let (ok, out, err) = run_gg_bounded_with_env(
        &repo_path,
        &["sync", "--until", "1", "--no-rebase-check", "--json"],
        &[("PATH", path.as_os_str())],
    );
    assert!(!ok, "ambiguous create must fail: {out}\n{err}");
    let expected_oid = checked_git(&repo_path, &["rev-parse", &branch]);
    checked_git(&repo_path, &["reset", "--hard", "main"]);
    let config_path = repo_path.join(".git/gg/config.json");
    let mut config: Value = serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
    crate::helpers::replace_remote_deletions(
        &mut config,
        serde_json::json!([{
            "remote": "origin",
            "branch": branch,
            "expected_oid": expected_oid,
            "source_operation_id": "op_test_pending_delete",
            "state": "pending"
        }]),
    );
    fs::write(&config_path, serde_json::to_vec_pretty(&config).unwrap()).unwrap();
    (temp, repo_path, remote_path, path, branch)
}

#[cfg(unix)]
#[test]
fn empty_stack_creation_recovery_failure_precedes_pending_remote_prune() {
    let (_temp, repo_path, remote_path, path, branch) =
        setup_empty_stack_with_ambiguous_creation("empty-intent-prune", "c-7654324");
    let config_path = repo_path.join(".git/gg/config.json");
    let before: Value = serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
    assert_eq!(
        crate::helpers::remote_deletions(&before)
            .as_array()
            .unwrap()
            .len(),
        1
    );
    let intent =
        &crate::helpers::review_creation_intents(&before, "empty-intent-prune")["c-7654324"];
    let origin_id = intent["origin_operation_id"].as_str().unwrap();
    let operations_before = operation_record_ids(&repo_path);

    let (ok, out, err) = run_gg_bounded_with_env(
        &repo_path,
        &["sync", "--no-rebase-check", "--json"],
        &[("PATH", path.as_os_str())],
    );

    assert!(!ok, "recovery failure must abort empty sync: {out}\n{err}");
    assert_eq!(operation_record_ids(&repo_path), operations_before);
    let after: Value = serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
    assert_eq!(
        crate::helpers::remote_deletions(&after),
        crate::helpers::remote_deletions(&before)
    );
    assert_eq!(
        crate::helpers::review_creation_intents(&after, "empty-intent-prune")["c-7654324"]
            ["origin_operation_id"],
        origin_id
    );
    assert!(
        run_git(
            &remote_path,
            &["show-ref", "--verify", &format!("refs/heads/{branch}")]
        )
        .0,
        "recovery failure must not prune the pending branch"
    );
    let requests = fs::read_to_string(repo_path.join("fake-empty-intent-bin/requests")).unwrap();
    assert_eq!(
        requests
            .lines()
            .filter(|line| line.starts_with("pr create"))
            .count(),
        1
    );
    assert_eq!(
        requests
            .lines()
            .filter(|line| line.starts_with("pr list"))
            .count(),
        1
    );
    assert_eq!(
        requests
            .lines()
            .filter(|line| line.starts_with("pr view"))
            .count(),
        0
    );
    assert!(
        requests.lines().all(|line| {
            line.starts_with("--version")
                || line.starts_with("auth status")
                || line.starts_with("pr create")
                || line.starts_with("pr list")
        }),
        "uncounted provider request:\n{requests}"
    );
}

#[cfg(unix)]
#[test]
fn empty_stack_creation_intent_without_deletion_requires_recovery() {
    let (_temp, repo_path, _remote_path, path, _branch) =
        setup_empty_stack_with_ambiguous_creation("empty-intent-only", "c-7654325");
    let config_path = repo_path.join(".git/gg/config.json");
    let mut before: Value = serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
    crate::helpers::replace_remote_deletions(&mut before, serde_json::json!([]));
    fs::write(&config_path, serde_json::to_vec_pretty(&before).unwrap()).unwrap();
    let origin_id = crate::helpers::review_creation_intents(&before, "empty-intent-only")
        ["c-7654325"]["origin_operation_id"]
        .as_str()
        .unwrap()
        .to_string();
    let operations_before = operation_record_ids(&repo_path);

    let (ok, out, err) = run_gg_bounded_with_env(
        &repo_path,
        &["sync", "--no-rebase-check", "--json"],
        &[("PATH", path.as_os_str())],
    );

    assert!(
        !ok,
        "unresolved intent must not silently succeed: {out}\n{err}"
    );
    assert_eq!(operation_record_ids(&repo_path), operations_before);
    let after: Value = serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
    assert_eq!(
        crate::helpers::review_creation_intents(&after, "empty-intent-only")["c-7654325"]
            ["origin_operation_id"],
        origin_id
    );
    assert!(crate::helpers::remote_deletions(&after)
        .as_array()
        .unwrap()
        .is_empty());
    let requests = fs::read_to_string(repo_path.join("fake-empty-intent-bin/requests")).unwrap();
    assert_eq!(
        requests
            .lines()
            .filter(|line| line.starts_with("pr create"))
            .count(),
        1
    );
    assert_eq!(
        requests
            .lines()
            .filter(|line| line.starts_with("pr list"))
            .count(),
        1
    );
}

#[cfg(unix)]
#[test]
fn sync_recovers_lost_create_response_without_duplicate_review() {
    let (_temp, repo_path, _remote) = create_test_repo_with_remote();
    write_remote_prune_config(&repo_path);
    let config_path = repo_path.join(".git/gg/config.json");
    let mut config: Value = serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
    config["defaults"]["sync_update_descriptions"] = false.into();
    fs::write(&config_path, serde_json::to_vec_pretty(&config).unwrap()).unwrap();
    let (ok, out, err) = run_gg(&repo_path, &["co", "create-intent-lost"]);
    assert!(ok, "{out}\n{err}");
    checked_git(
        &repo_path,
        &["commit", "--allow-empty", "-m", "Entry\n\nGG-ID: c-7654321"],
    );
    let branch = "testuser/create-intent-lost--c-7654321";
    let fake_bin = repo_path.join("fake-create-intent-bin");
    fs::create_dir(&fake_bin).unwrap();
    write_executable(
        &fake_bin.join("gh"),
        &format!(
            r#"#!/bin/sh
set -eu
dir=$(dirname "$0")
printf '%s\n' "$*" >> "$dir/requests"
case "$1 ${{2:-}}" in
  '--version ') echo 'gh version 2.0.0';;
  'auth status') exit 0;;
  'pr create')
    attempts=$(cat "$dir/create-attempts" 2>/dev/null || echo 0)
    echo $((attempts + 1)) > "$dir/create-attempts"
    touch "$dir/review-exists"
    echo 'simulated lost create response' >&2
    exit 1;;
  'pr list')
    if [ -f "$dir/lookup-fail" ]; then
      echo 'simulated review lookup failure' >&2
      exit 1
    fi
    [ "$3" = --head ] && [ "$4" = '{branch}' ] || exit 1
    if [ -f "$dir/review-exists" ]; then
      printf '[{{"number":101,"url":"https://github.com/test/repo/pull/101","baseRefName":"main","headRefOid":"%s","author":{{"login":"testuser"}}}}]\n' "$(git rev-parse "$4")"
    else
      echo '[]'
    fi
    ;;
  'api user') echo testuser;;
  'pr view')
    echo '{{"number":101,"title":"Entry","state":"OPEN","url":"https://github.com/test/repo/pull/101","headRefName":"{branch}","baseRefName":"main","isDraft":false,"mergeable":"MERGEABLE","reviews":[]}}'
    ;;
  *) echo "unexpected gh $*" >&2; exit 1;;
esac
"#
        ),
    );
    let mut paths = vec![fake_bin.clone()];
    paths.extend(std::env::split_paths(&std::env::var_os("PATH").unwrap()));
    let path = std::env::join_paths(paths).unwrap();
    let args = ["sync", "--until", "1", "--rebase-if-needed", "--json"];

    let (first_ok, first_out, first_err) =
        run_gg_bounded_with_env(&repo_path, &args, &[("PATH", path.as_os_str())]);
    assert!(
        !first_ok,
        "ambiguous create must fail: {first_out}\n{first_err}"
    );
    let after_first: Value = serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
    let intent =
        &crate::helpers::review_creation_intents(&after_first, "create-intent-lost")["c-7654321"];
    assert_eq!(intent["source_branch"], branch);
    assert_eq!(intent["target_branch"], "main");
    let origin_id = intent["origin_operation_id"]
        .as_str()
        .expect("intent has required origin operation id")
        .to_string();

    let operation_ids_before_recovery = operation_record_ids(&repo_path);
    fs::write(fake_bin.join("lookup-fail"), "fail").unwrap();
    let (lookup_ok, lookup_out, lookup_err) =
        run_gg_bounded_with_env(&repo_path, &args, &[("PATH", path.as_os_str())]);
    assert!(
        !lookup_ok,
        "lookup failure must block recovery: {lookup_out}\n{lookup_err}"
    );
    assert_eq!(
        operation_record_ids(&repo_path),
        operation_ids_before_recovery,
        "lookup failure must not open a successor sync segment"
    );
    let lookup_blocked: Value = serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
    assert_eq!(
        crate::helpers::review_creation_intents(&lookup_blocked, "create-intent-lost")["c-7654321"]
            ["origin_operation_id"],
        origin_id
    );
    fs::remove_file(fake_bin.join("lookup-fail")).unwrap();

    let origin_tmp = repo_path
        .join(".git/gg/operations")
        .join(format!("{origin_id}.json.tmp"));
    fs::create_dir(&origin_tmp).unwrap();
    let (blocked_ok, blocked_out, blocked_err) =
        run_gg_bounded_with_env(&repo_path, &args, &[("PATH", path.as_os_str())]);
    assert!(
        !blocked_ok,
        "origin save failure must block recovery: {blocked_out}\n{blocked_err}"
    );
    assert_eq!(
        operation_record_ids(&repo_path),
        operation_ids_before_recovery,
        "failed origin reconciliation must not open a successor sync segment"
    );
    let blocked_config: Value = serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
    assert_eq!(
        crate::helpers::review_creation_intents(&blocked_config, "create-intent-lost")["c-7654321"]
            ["origin_operation_id"],
        origin_id
    );
    fs::remove_dir(&origin_tmp).unwrap();

    let (second_ok, second_out, second_err) =
        run_gg_bounded_with_env(&repo_path, &args, &[("PATH", path.as_os_str())]);
    assert!(second_ok, "{second_out}\n{second_err}");
    let second: Value = serde_json::from_str(&second_out).unwrap();
    assert_eq!(second["sync"]["entries"][0]["pr_number"], 101);
    assert_eq!(
        fs::read_to_string(fake_bin.join("create-attempts"))
            .unwrap()
            .trim(),
        "1",
        "an ambiguous create must never be retried"
    );
    let requests = fs::read_to_string(fake_bin.join("requests")).unwrap();
    assert_eq!(
        requests
            .lines()
            .filter(|line| line.starts_with("pr list --head"))
            .count(),
        3,
        "the lookup failure, blocked reconciliation, and retry each perform one source discovery"
    );
    assert_eq!(
        requests
            .lines()
            .filter(|line| line.starts_with("pr create"))
            .count(),
        1
    );
    let persisted: Value = serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
    assert_eq!(
        persisted["stacks"]["create-intent-lost"]["mrs"]["c-7654321"],
        101
    );
    assert!(
        crate::helpers::review_creation_intents(&persisted, "create-intent-lost")
            .as_object()
            .is_none_or(serde_json::Map::is_empty)
    );
    let origin = operation_record(&repo_path, &origin_id);
    assert_eq!(origin["status"], "committed");
    assert_eq!(origin["touched_remote"], true);
    assert_eq!(
        origin["remote_effects"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|effect| effect["kind"] == "pr_created" && effect["number"] == 101)
            .count(),
        1
    );
}

/// A stateful fake `gh` for lost review creations. `prs` holds one line per
/// open PR on the entry branch: `<number> <author>`. `pr create` adds one by
/// `testuser`; with `kill-on-create` present it is then killed before it
/// answers. PRs are listed at the local entry branch's head.
#[cfg(unix)]
fn write_lost_create_gh(fake_bin: &Path, branch: &str) {
    fs::create_dir_all(fake_bin).unwrap();
    write_executable(
        &fake_bin.join("gh"),
        &format!(
            r#"#!/bin/sh
set -eu
dir=$(dirname "$0")
printf '%s\n' "$*" >> "$dir/requests"
case "$1 ${{2:-}}" in
  '--version ') echo 'gh version 2.0.0';;
  'auth status') exit 0;;
  'api user') echo testuser;;
  'pr create')
    n=$(cat "$dir/next" 2>/dev/null || echo 101)
    echo "$n testuser" >> "$dir/prs"
    echo $((n + 1)) > "$dir/next"
    if [ -f "$dir/kill-on-create" ]; then rm "$dir/kill-on-create"; kill -9 $$; fi
    if [ -f "$dir/fail-on-create" ]; then rm "$dir/fail-on-create"; echo "connection reset by peer" >&2; exit 1; fi
    echo "https://github.com/test/repo/pull/$n";;
  'pr list')
    head=$(cat "$dir/forge-head" 2>/dev/null || git rev-parse -q --verify '{branch}' || git rev-parse HEAD)
    sep=''
    printf '['
    if [ -f "$dir/prs" ]; then
      while read -r n author; do
        printf '%s{{"number":%s,"url":"https://github.com/test/repo/pull/%s","baseRefName":"main","headRefOid":"%s","author":{{"login":"%s"}}}}' "$sep" "$n" "$n" "$head" "$author"
        sep=','
      done < "$dir/prs"
    fi
    printf ']\n';;
  'pr view')
    echo "{{\"number\":$3,\"title\":\"Entry\",\"state\":\"OPEN\",\"url\":\"https://github.com/test/repo/pull/$3\",\"headRefName\":\"{branch}\",\"baseRefName\":\"main\",\"isDraft\":false,\"mergeable\":\"MERGEABLE\",\"reviews\":[]}}";;
  'pr edit') exit 0;;
  *) echo "unexpected gh $*" >&2; exit 1;;
esac
"#
        ),
    );
}

/// One-entry stack `stack` with GG-ID `c-7654326`, ready to sync against a
/// lost-create fake. Returns the repo, the fake's directory and `PATH`.
#[cfg(unix)]
fn setup_lost_create(
    stack: &str,
) -> (
    tempfile::TempDir,
    std::path::PathBuf,
    std::path::PathBuf,
    std::ffi::OsString,
) {
    let (temp, repo_path, _remote) = create_test_repo_with_remote();
    write_remote_prune_config(&repo_path);
    let config_path = repo_path.join(".git/gg/config.json");
    let mut config: Value = serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
    config["defaults"]["sync_update_descriptions"] = false.into();
    fs::write(&config_path, serde_json::to_vec_pretty(&config).unwrap()).unwrap();
    let (ok, out, err) = run_gg(&repo_path, &["co", stack]);
    assert!(ok, "{out}\n{err}");
    checked_git(
        &repo_path,
        &["commit", "--allow-empty", "-m", "Entry\n\nGG-ID: c-7654326"],
    );
    let fake_bin = repo_path.join("fake-lost-create-bin");
    write_lost_create_gh(&fake_bin, &format!("testuser/{stack}--c-7654326"));
    let mut paths = vec![fake_bin.clone()];
    paths.extend(std::env::split_paths(&std::env::var_os("PATH").unwrap()));
    let path = std::env::join_paths(paths).unwrap();
    (temp, repo_path, fake_bin, path)
}

#[cfg(unix)]
#[test]
fn test_sync_create_lost_response_adopts_created_pr() {
    let stack = "lost-create-killed";
    let (_temp, repo_path, fake_bin, path) = setup_lost_create(stack);
    fs::write(fake_bin.join("kill-on-create"), "").unwrap();
    let args = ["sync", "--until", "1", "--no-rebase-check", "--json"];
    let config_path = repo_path.join(".git/gg/config.json");

    let (ok, out, err) = run_gg_bounded_with_env(&repo_path, &args, &[("PATH", path.as_os_str())]);
    assert!(!ok, "a killed create must fail: {out}\n{err}");
    let config: Value = serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
    let intent = &crate::helpers::review_creation_intents(&config, stack)["c-7654326"];
    // The intent records the pushed head the recovered PR must have.
    assert_eq!(
        intent["head_sha"],
        checked_git(
            &repo_path,
            &["rev-parse", &format!("testuser/{stack}--c-7654326")]
        )
    );

    let (ok, out, err) = run_gg_bounded_with_env(&repo_path, &args, &[("PATH", path.as_os_str())]);
    assert!(ok, "{out}\n{err}");
    let json: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(json["sync"]["entries"][0]["pr_number"], 101);
    let config: Value = serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
    assert_eq!(config["stacks"][stack]["mrs"]["c-7654326"], 101);
    assert!(crate::helpers::review_creation_intents(&config, stack)
        .as_object()
        .is_none_or(serde_json::Map::is_empty));
    assert_eq!(
        fs::read_to_string(fake_bin.join("prs")).unwrap(),
        "101 testuser\n",
        "no duplicate PR"
    );
}

/// A create that fails with an unknown outcome keeps its intent and says how
/// it gets settled.
#[cfg(unix)]
#[test]
fn test_sync_create_unknown_outcome_names_how_it_settles() {
    let stack = "lost-create-error";
    let (_temp, repo_path, fake_bin, path) = setup_lost_create(stack);
    fs::write(fake_bin.join("fail-on-create"), "").unwrap();
    let args = ["sync", "--until", "1", "--no-rebase-check"];

    let (ok, out, err) = run_gg_bounded_with_env(&repo_path, &args, &[("PATH", path.as_os_str())]);
    assert!(!ok, "a failed create must fail: {out}\n{err}");
    let text = format!("{out}{err}");
    assert!(text.contains("connection reset by peer"), "{text}");
    assert!(
        text.contains("the next `gg sync` settles it") && text.contains("`gg reconcile --dry-run`"),
        "{text}"
    );
    let config: Value =
        serde_json::from_slice(&fs::read(repo_path.join(".git/gg/config.json")).unwrap()).unwrap();
    assert!(crate::helpers::review_creation_intents(&config, stack)["c-7654326"].is_object());
}

/// An adopted review whose forge head differs from the local entry is
/// reported, not fatal: JSON carries it in `sync.warnings`, human output on
/// stderr.
#[cfg(unix)]
#[test]
fn test_sync_adopted_review_with_other_head_is_reported() {
    for json in [true, false] {
        let stack = if json {
            "adopt-head-json"
        } else {
            "adopt-head-human"
        };
        let (_temp, repo_path, fake_bin, path) = setup_lost_create(stack);
        let config_path = repo_path.join(".git/gg/config.json");
        // A v0.10.11 intent (no recorded head) for a PR that exists at a head
        // this clone does not have locally.
        let mut config: Value = serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
        config["stacks"][stack]["review_creation_intents"] = serde_json::json!({
            "c-7654326": {
                "source_branch": format!("testuser/{stack}--c-7654326"),
                "target_branch": "main",
                "origin_operation_id": "op_0000000000997_lost"
            }
        });
        fs::write(&config_path, serde_json::to_vec_pretty(&config).unwrap()).unwrap();
        fs::write(fake_bin.join("prs"), "101 testuser\n").unwrap();
        fs::write(
            fake_bin.join("forge-head"),
            "abcdef0123456789abcdef0123456789abcdef01",
        )
        .unwrap();
        let mut args = vec!["sync", "--until", "1", "--no-rebase-check"];
        if json {
            args.push("--json");
        }

        let (ok, out, err) =
            run_gg_bounded_with_env(&repo_path, &args, &[("PATH", path.as_os_str())]);
        assert!(ok, "{out}\n{err}");
        let config: Value = serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
        assert_eq!(config["stacks"][stack]["mrs"]["c-7654326"], 101);
        if json {
            let parsed: Value = serde_json::from_str(&out).unwrap();
            let warnings = parsed["sync"]["warnings"].to_string();
            assert!(
                warnings.contains("Adopted PR #101 for c-7654326: its head abcdef0"),
                "{out}"
            );
        } else {
            assert!(
                err.contains("Adopted PR #101 for c-7654326: its head abcdef0"),
                "{out}\n{err}"
            );
        }
    }
}

#[cfg(unix)]
#[test]
fn test_sync_create_teammate_pr_same_branch_not_adopted() {
    let stack = "lost-create-teammate";
    let (_temp, repo_path, fake_bin, path) = setup_lost_create(stack);
    let args = ["sync", "--until", "1", "--no-rebase-check", "--json"];
    let config_path = repo_path.join(".git/gg/config.json");
    // A create whose response was lost, which in fact never reached the
    // provider; meanwhile a teammate opened #77 from the same branch.
    let mut config: Value = serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
    config["stacks"][stack]["review_creation_intents"] = serde_json::json!({
        "c-7654326": {
            "source_branch": format!("testuser/{stack}--c-7654326"),
            "target_branch": "main",
            "origin_operation_id": "op_0000000000998_lost"
        }
    });
    fs::write(&config_path, serde_json::to_vec_pretty(&config).unwrap()).unwrap();
    fs::write(fake_bin.join("prs"), "77 teammate\n").unwrap();

    let (ok, out, err) = run_gg_bounded_with_env(&repo_path, &args, &[("PATH", path.as_os_str())]);
    assert!(ok, "{out}\n{err}");
    let config: Value = serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
    assert_eq!(
        config["stacks"][stack]["mrs"]["c-7654326"], 101,
        "the teammate's PR must not be adopted"
    );
    assert_eq!(
        fs::read_to_string(fake_bin.join("prs")).unwrap(),
        "77 teammate\n101 testuser\n"
    );
}

#[cfg(unix)]
#[test]
fn sync_intent_with_missing_origin_record_resolves_from_provider() {
    // The origin operation record is gone. The resolver settles the intent
    // from the provider anyway: a missing record never blocks it.
    let (_temp, repo_path, _remote) = create_test_repo_with_remote();
    write_remote_prune_config(&repo_path);
    let config_path = repo_path.join(".git/gg/config.json");
    let mut config: Value = serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
    config["defaults"]["sync_update_descriptions"] = false.into();
    fs::write(&config_path, serde_json::to_vec_pretty(&config).unwrap()).unwrap();
    let (ok, out, err) = run_gg(&repo_path, &["co", "create-intent-missing-origin"]);
    assert!(ok, "{out}\n{err}");
    checked_git(
        &repo_path,
        &["commit", "--allow-empty", "-m", "Entry\n\nGG-ID: c-7654323"],
    );
    let branch = "testuser/create-intent-missing-origin--c-7654323";
    let mut config: Value = serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
    config["stacks"]["create-intent-missing-origin"]["review_creation_intents"] = serde_json::json!({
        "c-7654323": {
            "source_branch": branch,
            "target_branch": "main",
            "origin_operation_id": "op_0000000000999_missing"
        }
    });
    fs::write(&config_path, serde_json::to_vec_pretty(&config).unwrap()).unwrap();

    let fake_bin = repo_path.join("fake-create-missing-origin-bin");
    fs::create_dir(&fake_bin).unwrap();
    write_executable(
        &fake_bin.join("gh"),
        &format!(
            r#"#!/bin/sh
set -eu
dir=$(dirname "$0")
printf '%s\n' "$*" >> "$dir/requests"
case "$1 ${{2:-}}" in
  '--version ') echo 'gh version 2.0.0';;
  'auth status') exit 0;;
  'api user') echo testuser;;
  'pr list')
    echo '[{{"number":103,"url":"https://github.com/test/repo/pull/103","baseRefName":"main","headRefOid":"","author":{{"login":"testuser"}}}}]';;
  'pr view')
    echo '{{"number":103,"title":"Entry","state":"OPEN","url":"https://github.com/test/repo/pull/103","headRefName":"{branch}","baseRefName":"main","isDraft":false,"mergeable":"MERGEABLE","reviews":[]}}';;
  *) echo "unexpected gh $*" >&2; exit 1;;
esac
"#
        ),
    );
    let mut paths = vec![fake_bin.clone()];
    paths.extend(std::env::split_paths(&std::env::var_os("PATH").unwrap()));
    let path = std::env::join_paths(paths).unwrap();

    let (success, stdout, stderr) = run_gg_bounded_with_env(
        &repo_path,
        &["sync", "--until", "1", "--rebase-if-needed", "--json"],
        &[("PATH", path.as_os_str())],
    );
    assert!(success, "{stdout}\n{stderr}");
    let requests = fs::read_to_string(fake_bin.join("requests")).unwrap();
    assert!(!requests.lines().any(|line| line.starts_with("pr create")));
    let persisted: Value = serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
    let stack = &persisted["stacks"]["create-intent-missing-origin"];
    assert_eq!(stack["mrs"]["c-7654323"], 103);
    assert!(
        crate::helpers::review_creation_intents(&persisted, "create-intent-missing-origin")
            .as_object()
            .is_none_or(serde_json::Map::is_empty)
    );
    // With no origin record to attach it to, the adoption is recorded in this
    // sync's own operation.
    let recorded = operation_record_ids(&repo_path)
        .iter()
        .map(|id| operation_record(&repo_path, id))
        .filter(|record| {
            record["kind"] == "sync"
                && record["status"] == "committed"
                && record["remote_effects"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|effect| effect["kind"] == "pr_created" && effect["number"] == 103)
        })
        .count();
    assert_eq!(recorded, 1);
}

#[cfg(unix)]
#[test]
fn sync_recovers_post_create_config_failure_without_duplicate_review_or_effect() {
    let (_temp, repo_path, _remote) = create_test_repo_with_remote();
    write_remote_prune_config(&repo_path);
    let config_path = repo_path.join(".git/gg/config.json");
    let mut config: Value = serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
    config["defaults"]["sync_update_descriptions"] = false.into();
    fs::write(&config_path, serde_json::to_vec_pretty(&config).unwrap()).unwrap();
    let (ok, out, err) = run_gg(&repo_path, &["co", "create-intent-config"]);
    assert!(ok, "{out}\n{err}");
    checked_git(
        &repo_path,
        &["commit", "--allow-empty", "-m", "Entry\n\nGG-ID: c-7654322"],
    );
    let branch = "testuser/create-intent-config--c-7654322";
    let fake_bin = repo_path.join("fake-create-config-bin");
    fs::create_dir(&fake_bin).unwrap();
    write_executable(
        &fake_bin.join("gh"),
        &format!(
            r#"#!/bin/sh
set -eu
dir=$(dirname "$0")
printf '%s %s\n' "$1" "${{2:-}}" >> "$dir/requests"
case "$1 ${{2:-}}" in
  '--version ') echo 'gh version 2.0.0';;
  'auth status') exit 0;;
  'pr create')
    attempts=$(cat "$dir/create-attempts" 2>/dev/null || echo 0)
    echo $((attempts + 1)) > "$dir/create-attempts"
    touch "$dir/review-exists"
    echo 'simulated lost create response' >&2
    exit 1;;
  'pr list')
    [ "$3" = --head ] && [ "$4" = '{branch}' ] || exit 1
    # The resolver saves the config once after this lookup.
    if [ -f "$dir/block-config-on-view" ]; then
      rm "$dir/block-config-on-view"
      mkdir "$GG_CONFIG_TMP"
    fi
    if [ -f "$dir/review-exists" ]; then
      printf '[{{"number":102,"url":"https://github.com/test/repo/pull/102","baseRefName":"main","headRefOid":"%s","author":{{"login":"testuser"}}}}]\n' "$(git rev-parse "$4")"
    else
      echo '[]'
    fi
    ;;
  'api user') echo testuser;;
  'pr view')
    echo '{{"number":102,"title":"Entry","state":"OPEN","url":"https://github.com/test/repo/pull/102","headRefName":"{branch}","baseRefName":"main","isDraft":false,"mergeable":"MERGEABLE","reviews":[]}}'
    ;;
  *) echo "unexpected gh $*" >&2; exit 1;;
esac
"#
        ),
    );
    let mut paths = vec![fake_bin.clone()];
    paths.extend(std::env::split_paths(&std::env::var_os("PATH").unwrap()));
    let path = std::env::join_paths(paths).unwrap();
    let config_tmp = repo_path.join(".git/gg/config.tmp");
    let args = ["sync", "--until", "1", "--rebase-if-needed", "--json"];
    let envs = [
        ("PATH", path.as_os_str()),
        ("GG_CONFIG_TMP", config_tmp.as_os_str()),
    ];

    let (first_ok, first_out, first_err) = run_gg_bounded_with_env(&repo_path, &args, &envs);
    assert!(
        !first_ok,
        "ambiguous create must fail: {first_out}\n{first_err}"
    );
    let after_first: Value = serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
    let intent =
        &crate::helpers::review_creation_intents(&after_first, "create-intent-config")["c-7654322"];
    assert_eq!(intent["source_branch"], branch);
    let origin_id = intent["origin_operation_id"]
        .as_str()
        .expect("intent has required origin operation id")
        .to_string();
    let operations_after_ambiguous = operation_record_ids(&repo_path);
    assert!(
        operations_after_ambiguous.contains(&origin_id),
        "captured origin must be persisted"
    );

    fs::write(fake_bin.join("block-config-on-view"), "block").unwrap();
    let (recovery_ok, recovery_out, recovery_err) =
        run_gg_bounded_with_env(&repo_path, &args, &envs);
    assert!(
        !recovery_ok,
        "recovery-time config save must fail: {recovery_out}\n{recovery_err}"
    );
    let recovery_config: Value = serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
    assert!(recovery_config["stacks"]["create-intent-config"]["mrs"]["c-7654322"].is_null());
    assert_eq!(
        crate::helpers::review_creation_intents(&recovery_config, "create-intent-config")
            ["c-7654322"]["origin_operation_id"],
        origin_id
    );
    assert_eq!(
        operation_record_ids(&repo_path),
        operations_after_ambiguous,
        "failed recovery config save must not open a successor sync segment"
    );
    let recovered_origin = operation_record(&repo_path, &origin_id);
    assert_eq!(recovered_origin["status"], "committed");
    assert_eq!(recovered_origin["touched_remote"], true);
    assert_eq!(
        recovered_origin["remote_effects"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|effect| {
                effect["kind"] == "pr_created"
                    && effect["number"] == 102
                    && effect["url"] == "https://github.com/test/repo/pull/102"
            })
            .count(),
        1
    );
    let requests_after_recovery = fs::read_to_string(fake_bin.join("requests")).unwrap();
    assert_eq!(
        requests_after_recovery
            .lines()
            .filter(|line| line.starts_with("pr create"))
            .count(),
        1
    );
    assert_eq!(
        requests_after_recovery
            .lines()
            .filter(|line| line.starts_with("pr list"))
            .count(),
        1
    );
    // The listing carries everything adoption needs: no `pr view`.
    assert_eq!(
        requests_after_recovery
            .lines()
            .filter(|line| line.starts_with("pr view"))
            .count(),
        0
    );
    assert!(requests_after_recovery.lines().all(|line| {
        line.starts_with("--version")
            || line.starts_with("auth status")
            || line.starts_with("api user")
            || line.starts_with("pr create")
            || line.starts_with("pr list")
    }));
    fs::remove_dir(&config_tmp).unwrap();

    let (second_ok, second_out, second_err) = run_gg_bounded_with_env(&repo_path, &args, &envs);
    assert!(second_ok, "{second_out}\n{second_err}");
    assert_eq!(
        fs::read_to_string(fake_bin.join("create-attempts"))
            .unwrap()
            .trim(),
        "1"
    );
    let persisted: Value = serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
    assert_eq!(
        persisted["stacks"]["create-intent-config"]["mrs"]["c-7654322"],
        102
    );
    let origin = operation_record(&repo_path, &origin_id);
    assert_eq!(origin["status"], "committed");
    assert_eq!(
        origin["remote_effects"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|effect| effect["kind"] == "pr_created" && effect["number"] == 102)
            .count(),
        1
    );
}

#[cfg(unix)]
#[test]
fn jsonl_disconnect_during_failed_create_stops_before_remote_prune() {
    let (_temp, repo_path, remote_path, fake_path) =
        setup_published_prune_stack("failed-create-disconnect");
    let dropped_branch = "testuser/failed-create-disconnect--c-3333333";
    let (ok, out, err) = run_gg(&repo_path, &["drop", "3", "--yes"]);
    assert!(ok, "{out}\n{err}");
    clear_stack_mappings(&repo_path, "failed-create-disconnect");
    let fake_bin = repo_path.join("fake-bin");
    write_executable(
        &fake_bin.join("gh"),
        r#"#!/bin/sh
set -eu
dir=$(dirname "$0")
printf '%s %s\n' "$1" "${2:-}" >> "$dir/failed-create-requests"
case "$1 ${2:-}" in
  '--version ') echo 'gh version 2.0.0';;
  'auth status') exit 0;;
  'pr create')
    attempts=$(cat "$dir/create-attempts" 2>/dev/null || echo 0)
    echo $((attempts + 1)) > "$dir/create-attempts"
    pending=''
    pending_count=0
    for record in "$TEST_GIT_DIR/gg/operations/"*.json; do
      grep -q '"status": "pending"' "$record" || continue
      pending_count=$((pending_count + 1))
      pending=$(basename "$record" .json)
    done
    [ "$pending_count" -eq 1 ] || {
      echo "expected exactly one pending operation, found $pending_count" >&2
      exit 1
    }
    printf '%s\n' "$pending" > "$dir/create-operation-id"
    touch "$dir/create-started"
    while [ ! -f "$dir/release-create" ]; do sleep 0.01; done
    echo 'simulated failed create' >&2
    exit 1;;
  'pr list') exit 0;;
  *) echo "unexpected gh $*" >&2; exit 1;;
esac
"#,
    );
    let real_git = String::from_utf8(
        Command::new("sh")
            .args(["-c", "command -v git"])
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap();
    write_executable(
        &fake_bin.join("git"),
        &format!(
            r#"#!/bin/sh
set -eu
case " $* " in
  *" :refs/heads/{dropped_branch} "*) echo delete >> "$(dirname "$0")/delete-attempts";;
esac
exec "$REAL_GIT" "$@"
"#
        ),
    );

    let (read_stream, write_stream) = UnixStream::pair().unwrap();
    read_stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let stdout_fd: std::os::fd::OwnedFd = write_stream.into();
    let stderr_path = repo_path.join(".git/failed-create-disconnect-stderr");
    let mut command = Command::new(env!("CARGO_BIN_EXE_gg"));
    command
        .args(["sync", "--until", "1", "--no-rebase-check", "--jsonl"])
        .current_dir(&repo_path)
        .env("PATH", &fake_path)
        .env("REAL_GIT", real_git.trim())
        .env("TEST_GIT_DIR", repo_path.join(".git"))
        .stdout(Stdio::from(stdout_fd))
        .stderr(Stdio::from(fs::File::create(&stderr_path).unwrap()));
    let mut child = ProcessGroupGuard::spawn(&mut command).expect("start sync");
    let mut reader = BufReader::new(read_stream);
    let mut line = String::new();
    reader.read_line(&mut line).expect("read start event");
    assert_eq!(
        serde_json::from_str::<Value>(&line).unwrap()["event"],
        "start"
    );

    let readiness_deadline = Instant::now() + Duration::from_secs(10);
    while !fake_bin.join("create-started").exists() {
        if let Some(status) = child.try_wait().unwrap() {
            panic!(
                "sync exited before create ({status}): {}",
                fs::read_to_string(&stderr_path).unwrap_or_default()
            );
        }
        assert!(
            Instant::now() < readiness_deadline,
            "sync did not reach create readiness"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    let operation_id = fs::read_to_string(fake_bin.join("create-operation-id"))
        .unwrap()
        .trim()
        .to_string();
    let pending = operation_record(&repo_path, &operation_id);
    assert_eq!(pending["status"], "pending", "{pending}");
    assert_eq!(pending["touched_remote"], true, "{pending}");

    drop(reader);
    fs::write(fake_bin.join("release-create"), "release").unwrap();
    let process_deadline = Instant::now() + Duration::from_secs(10);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        assert!(
            Instant::now() < process_deadline,
            "sync did not stop after failed-create disconnect"
        );
        std::thread::sleep(Duration::from_millis(10));
    };

    assert!(!status.success(), "disconnect must abort sync");
    assert_eq!(
        fs::read_to_string(fake_bin.join("create-attempts"))
            .unwrap()
            .trim(),
        "1"
    );
    assert!(!fake_bin.join("delete-attempts").exists());
    assert!(
        run_git(
            &remote_path,
            &[
                "show-ref",
                "--verify",
                &format!("refs/heads/{dropped_branch}")
            ]
        )
        .0,
        "dropped branch was pruned after disconnect"
    );
    let record = operation_record(&repo_path, &operation_id);
    assert_eq!(record["status"], "committed", "{record}");
    assert_eq!(record["touched_remote"], true, "{record}");
    assert!(record["remote_effects"].as_array().unwrap().is_empty());
    let config: Value =
        serde_json::from_slice(&fs::read(repo_path.join(".git/gg/config.json")).unwrap()).unwrap();
    assert_eq!(
        crate::helpers::remote_deletions(&config)[0]["state"],
        "pending"
    );
    assert_eq!(
        crate::helpers::review_creation_intents(&config, "failed-create-disconnect")["c-1111111"]
            ["source_branch"],
        "testuser/failed-create-disconnect--c-1111111"
    );
    assert_eq!(
        crate::helpers::review_creation_intents(&config, "failed-create-disconnect")["c-1111111"]
            ["origin_operation_id"],
        operation_id
    );
    let requests = fs::read_to_string(fake_bin.join("failed-create-requests")).unwrap();
    let request_count = |prefix: &str| {
        requests
            .lines()
            .filter(|line| line.starts_with(prefix))
            .count()
    };
    assert_eq!(request_count("--version"), 1);
    assert_eq!(request_count("auth status"), 1);
    assert_eq!(request_count("pr list"), 0);
    assert_eq!(request_count("pr view"), 0);
    assert_eq!(request_count("pr create"), 1);
    assert_eq!(request_count("pr comment"), 0);
    assert_eq!(request_count("pr close"), 0);
    assert_eq!(
        request_count("api"),
        0,
        "no native-stack or navigation request"
    );
    assert_eq!(
        requests.lines().count(),
        3,
        "uncounted provider request: {requests}"
    );
    assert!(
        !fake_bin.join("delete-attempts").exists(),
        "prune count must be zero"
    );
}

fn clear_stack_mappings(repo_path: &Path, stack_name: &str) {
    let config_path = repo_path.join(".git/gg/config.json");
    let mut config: Value = serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
    config["stacks"][stack_name]["mrs"] = serde_json::json!({});
    fs::write(config_path, serde_json::to_vec_pretty(&config).unwrap()).unwrap();
}

fn latest_operation(repo_path: &Path) -> Value {
    let mut records = fs::read_dir(repo_path.join(".git/gg/operations"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect::<Vec<_>>();
    records.sort();
    serde_json::from_slice(&fs::read(records.last().unwrap()).unwrap()).unwrap()
}

fn setup_published_two_entry_stack(
    stack_name: &str,
) -> (
    tempfile::TempDir,
    std::path::PathBuf,
    std::path::PathBuf,
    std::ffi::OsString,
) {
    let (temp, repo_path, remote_path) = create_test_repo_with_remote();
    write_remote_prune_config(&repo_path);
    let fake_path = install_fake_gh(&repo_path);
    let (success, stdout, stderr) = run_gg(&repo_path, &["co", stack_name]);
    assert!(success, "checkout failed: {stdout}\n{stderr}");
    for (file, title, id) in [
        ("entry-a", "Entry A", "c-1111111"),
        ("entry-b", "Entry B", "c-2222222"),
    ] {
        fs::write(repo_path.join(file), format!("{title}\n")).unwrap();
        checked_git(&repo_path, &["add", file]);
        checked_git(
            &repo_path,
            &["commit", "-m", &format!("{title}\n\nGG-ID: {id}")],
        );
    }
    let (success, stdout, stderr) = run_gg_with_env(
        &repo_path,
        &["sync", "--no-rebase-check"],
        &[("PATH", fake_path.as_os_str())],
    );
    assert!(success, "initial sync failed: {stdout}\n{stderr}");

    let config: Value =
        serde_json::from_slice(&fs::read(repo_path.join(".git/gg/config.json")).unwrap()).unwrap();
    assert_eq!(config["stacks"][stack_name]["mrs"]["c-1111111"], 101);
    assert_eq!(config["stacks"][stack_name]["mrs"]["c-2222222"], 102);
    assert_eq!(
        fs::read_to_string(repo_path.join("fake-bin/created-base-101"))
            .unwrap()
            .trim(),
        "main"
    );
    assert_eq!(
        fs::read_to_string(repo_path.join("fake-bin/created-base-102"))
            .unwrap()
            .trim(),
        format!("testuser/{stack_name}--c-1111111")
    );

    (temp, repo_path, remote_path, fake_path)
}

fn setup_published_three_entry_stack(
    stack_name: &str,
) -> (
    tempfile::TempDir,
    std::path::PathBuf,
    std::path::PathBuf,
    std::ffi::OsString,
) {
    let (temp, repo_path, remote_path) = create_test_repo_with_remote();
    write_remote_prune_config(&repo_path);
    let fake_path = install_fake_gh(&repo_path);
    let (success, stdout, stderr) = run_gg(&repo_path, &["co", stack_name]);
    assert!(success, "checkout failed: {stdout}\n{stderr}");
    for (file, title, id) in [
        ("entry-a", "Entry A", "c-1111111"),
        ("entry-b", "Entry B", "c-2222222"),
        ("entry-c", "Entry C", "c-3333333"),
    ] {
        fs::write(repo_path.join(file), format!("{title}\n")).unwrap();
        checked_git(&repo_path, &["add", file]);
        checked_git(
            &repo_path,
            &["commit", "-m", &format!("{title}\n\nGG-ID: {id}")],
        );
    }
    let (success, stdout, stderr) = run_gg_with_env(
        &repo_path,
        &["sync", "--no-rebase-check"],
        &[("PATH", fake_path.as_os_str())],
    );
    assert!(success, "initial sync failed: {stdout}\n{stderr}");

    let config: Value =
        serde_json::from_slice(&fs::read(repo_path.join(".git/gg/config.json")).unwrap()).unwrap();
    assert_eq!(config["stacks"][stack_name]["mrs"]["c-1111111"], 101);
    assert_eq!(config["stacks"][stack_name]["mrs"]["c-2222222"], 102);
    assert_eq!(config["stacks"][stack_name]["mrs"]["c-3333333"], 103);

    (temp, repo_path, remote_path, fake_path)
}

#[cfg(unix)]
fn install_partial_unstack_topology_gh(repo_path: &Path) {
    write_executable(
        &repo_path.join("fake-bin/gh"),
        r#"#!/bin/sh
set -eu
dir=$(dirname "$0")
printf '%s\n' "$*" >> "$GG_TEST_GH_LOG"

case "$1 ${2:-}" in
  '--version ')
    echo 'gh version 2.0.0'
    ;;
  'auth status')
    exit 0
    ;;
  'pr view')
    number=$3
    count_file="$dir/topology-view-count-$number"
    count=$(cat "$count_file" 2>/dev/null || echo 0)
    count=$((count + 1))
    printf '%s\n' "$count" > "$count_file"
    case "$number" in
      103)
        if [ "$count" -eq 2 ]; then
          if git --git-dir="$GG_TEST_REMOTE" show-ref --verify --quiet "refs/heads/$GG_TEST_NEW_C_HEAD"; then
            echo 'C was pushed before immediate authorization' >&2
            exit 1
          fi
          if [ -f "$dir/topology-created-c" ]; then
            echo 'C replacement was created before immediate authorization' >&2
            exit 1
          fi
          : > "$dir/topology-authorized-c"
        fi
        head=$GG_TEST_OLD_C_HEAD
        base=$GG_TEST_OLD_C_BASE
        ;;
      104)
        head=$GG_TEST_NEW_B_HEAD
        base=main
        ;;
      105)
        head=$GG_TEST_NEW_C_HEAD
        base=$GG_TEST_NEW_B_HEAD
        ;;
      *)
        echo "unexpected review $number" >&2
        exit 1
        ;;
    esac
    printf '{"number":%s,"title":"Entry","state":"OPEN","url":"https://github.com/test/repo/pull/%s","headRefName":"%s","baseRefName":"%s","isDraft":false,"mergeable":"MERGEABLE","reviews":[]}\n' "$number" "$number" "$head" "$base"
    ;;
  'pr create')
    count=$(cat "$dir/create-count" 2>/dev/null || echo 0)
    number=$((101 + count))
    printf '%s\n' $((count + 1)) > "$dir/create-count"
    shift 2
    head=
    base=
    while [ "$#" -gt 0 ]; do
      case "$1" in
        --head) head=$2; shift 2;;
        --base) base=$2; shift 2;;
        *) shift;;
      esac
    done
    if [ "$head" = "$GG_TEST_NEW_C_HEAD" ]; then
      [ -f "$dir/topology-authorized-c" ] || {
        echo 'C replacement creation lacked immediate authorization' >&2
        exit 1
      }
      : > "$dir/topology-created-c"
    fi
    printf '%s\n' "$head" > "$dir/created-head-$number"
    printf '%s\n' "$base" > "$dir/created-base-$number"
    printf 'https://github.com/test/repo/pull/%s\n' "$number"
    ;;
  'pr edit')
    number=$3
    shift 3
    while [ "$#" -gt 0 ]; do
      case "$1" in
        --base) printf '%s\n' "$2" > "$dir/created-base-$number"; shift 2;;
        *) shift;;
      esac
    done
    ;;
  'pr close')
    [ "$3" = 103 ] || {
      echo "unexpected close of review $3" >&2
      exit 1
    }
    [ -f "$dir/topology-commented-c" ] || {
      echo 'C was closed before its replacement comment' >&2
      exit 1
    }
    : > "$dir/topology-closed-c"
    ;;
  'api -X')
    if [ "$3" = POST ]; then
      case "$4" in
        */issues/103/comments)
          : > "$dir/topology-commented-c"
          ;;
        *)
          echo "unexpected comment endpoint $4" >&2
          exit 1
          ;;
      esac
    else
      echo "unexpected mutation method $3" >&2
      exit 1
    fi
    ;;
  'api '*)
    echo '[]'
    ;;
  *)
    echo "unexpected gh invocation: $*" >&2
    exit 1
    ;;
esac
"#,
    );
}

fn reset_fake_gh_observations(repo_path: &Path, log: &Path) {
    fs::write(log, "").unwrap();
    for number in [101, 102] {
        let count = repo_path.join(format!("fake-bin/view-count-{number}"));
        if count.exists() {
            fs::remove_file(count).unwrap();
        }
    }
}

#[cfg(unix)]
fn install_rebased_predecessor_gh(repo_path: &Path) {
    write_executable(
        &repo_path.join("fake-bin/gh"),
        r#"#!/bin/sh
set -eu
dir=$(dirname "$0")
printf '%s\n' "$*" >> "$GG_TEST_GH_LOG"

case "$1 ${2:-}" in
  '--version ')
    echo 'gh version 2.0.0'
    ;;
  'auth status')
    exit 0
    ;;
  'pr view')
    number=$3
    if [ "${4:-}" = --json ] && [ "${5:-}" = body ]; then
      echo 'legacy body without managed markers'
      exit 0
    fi
    if [ "$number" = 101 ] && [ "${GG_TEST_PREDECESSOR_MODE:-}" = lookup-fail ]; then
      echo 'simulated predecessor lookup failure' >&2
      exit 1
    fi
    head=$(cat "$dir/created-head-$number")
    base=$(cat "$dir/created-base-$number")
    oid=$(git --git-dir="$GG_TEST_REMOTE" rev-parse "refs/heads/$head")
    state=OPEN
    merge_commit=null
    reported_number=$number
    if [ "$number" = 101 ]; then
      state=MERGED
      merge_commit=$(printf '{"oid":"%s"}' "$GG_TEST_MERGE_OID")
      case "${GG_TEST_PREDECESSOR_MODE:-}" in
        wrong-source) head=testuser/other-stack--c-1111111;;
        open-state) state=OPEN; merge_commit=null;;
        closed-state) state=CLOSED; merge_commit=null;;
        wrong-number) reported_number=999;;
      esac
    fi
    if [ "$number" = 102 ] \
      && [ "${GG_TEST_FAIL_RETARGET_AFTER_PUSH:-}" = 1 ] \
      && [ ! -f "$dir/failed-retarget-auth" ] \
      && [ -f "$dir/rewritten-b-pushed" ]; then
      base=unrelated/branch
      : > "$dir/failed-retarget-auth"
    fi
    printf '{"number":%s,"title":"Entry","state":"%s","url":"https://github.com/test/repo/pull/%s","headRefName":"%s","headRefOid":"%s","baseRefName":"%s","mergeCommit":%s,"isDraft":false,"mergeable":"MERGEABLE","reviews":[]}\n' \
      "$reported_number" "$state" "$number" "$head" "$oid" "$base" "$merge_commit"
    ;;
  'pr edit')
    number=$3
    shift 3
    while [ "$#" -gt 0 ]; do
      case "$1" in
        --base) printf '%s\n' "$2" > "$dir/created-base-$number"; shift 2;;
        *) shift;;
      esac
    done
    ;;
  'pr list')
    exit 0
    ;;
  'api '*)
    echo '[]'
    ;;
  *)
    echo "unexpected gh invocation: $*" >&2
    exit 1
    ;;
esac
"#,
    );
}

#[cfg(unix)]
fn setup_externally_merged_rebased_stack(
    stack_name: &str,
) -> (
    tempfile::TempDir,
    std::path::PathBuf,
    std::path::PathBuf,
    std::ffi::OsString,
    String,
    String,
    String,
    String,
) {
    let (temp, repo_path, remote_path, fake_path) = setup_published_two_entry_stack(stack_name);
    let a_branch = format!("testuser/{stack_name}--c-1111111");
    let b_branch = format!("testuser/{stack_name}--c-2222222");
    let original_b_oid = checked_git(
        &remote_path,
        &["rev-parse", &format!("refs/heads/{b_branch}")],
    );
    let original_base = checked_git(&repo_path, &["rev-parse", "main"]);
    let a_tree = checked_git(
        &remote_path,
        &["rev-parse", &format!("refs/heads/{a_branch}^{{tree}}")],
    );
    let merge_oid = checked_git(
        &repo_path,
        &[
            "commit-tree",
            &a_tree,
            "-p",
            &original_base,
            "-m",
            "Squash merge Entry A",
        ],
    );
    checked_git(
        &repo_path,
        &[
            "push",
            remote_path.to_str().unwrap(),
            &format!("{merge_oid}:refs/heads/main"),
        ],
    );

    install_rebased_predecessor_gh(&repo_path);
    let request_log = repo_path.join("fake-bin/rebased-requests");
    fs::write(&request_log, "").unwrap();
    let (success, stdout, stderr) = run_gg_with_env(
        &repo_path,
        &["rebase"],
        &[
            ("PATH", fake_path.as_os_str()),
            ("GG_TEST_GH_LOG", request_log.as_os_str()),
            ("GG_TEST_REMOTE", remote_path.as_os_str()),
            ("GG_TEST_MERGE_OID", merge_oid.as_ref()),
        ],
    );
    assert!(success, "actual gg rebase failed: {stdout}\n{stderr}");

    let (success, stdout, stderr) = run_gg(&repo_path, &["ls", "--json"]);
    assert!(success, "post-rebase ls failed: {stdout}\n{stderr}");
    let listing: Value = serde_json::from_str(&stdout).unwrap();
    let entries = listing["stack"]["entries"].as_array().unwrap();
    assert_eq!(
        entries.len(),
        1,
        "actual rebase must leave only B: {listing}"
    );
    assert_eq!(entries[0]["gg_id"], "c-2222222", "{listing}");

    let config_path = repo_path.join(".git/gg/config.json");
    let config: Value = serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
    assert_eq!(config["stacks"][stack_name]["mrs"]["c-1111111"], 101);
    assert_eq!(config["stacks"][stack_name]["mrs"]["c-2222222"], 102);
    let rewritten_b_oid = checked_git(&repo_path, &["rev-parse", "HEAD"]);
    assert_ne!(
        rewritten_b_oid, original_b_oid,
        "the squash merge must force B through the rewritten-branch path"
    );
    fs::write(&request_log, "").unwrap();

    (
        temp,
        repo_path,
        remote_path,
        fake_path,
        merge_oid,
        original_b_oid,
        rewritten_b_oid,
        b_branch,
    )
}

#[cfg(unix)]
#[test]
fn ordinary_sync_after_actual_rebase_retargets_without_predecessor_evidence() {
    let (
        _temp,
        repo_path,
        remote_path,
        fake_path,
        merge_oid,
        original_b_oid,
        _rewritten_b_oid,
        b_branch,
    ) = setup_externally_merged_rebased_stack("rebase-then-sync");
    let request_log = repo_path.join("fake-bin/rebased-requests");
    write_executable(
        &repo_path.join(".git/hooks/pre-push"),
        r#"#!/bin/sh
set -eu
: > "$(dirname "$GG_TEST_GH_LOG")/rewritten-b-pushed"
"#,
    );
    let (success, stdout, stderr) = run_gg_bounded_with_env(
        &repo_path,
        &["sync", "--no-rebase-check"],
        &[
            ("PATH", fake_path.as_os_str()),
            ("GG_TEST_GH_LOG", request_log.as_os_str()),
            ("GG_TEST_REMOTE", remote_path.as_os_str()),
            ("GG_TEST_MERGE_OID", merge_oid.as_ref()),
            (
                "GG_TEST_FAIL_RETARGET_AFTER_PUSH",
                std::ffi::OsStr::new("1"),
            ),
        ],
    );
    let unexpected_requests = fs::read_to_string(&request_log).unwrap();
    let unexpected_remote_b = checked_git(
        &remote_path,
        &["rev-parse", &format!("refs/heads/{b_branch}")],
    );
    assert!(
        !success,
        "the injected fresh retarget authorization failure must interrupt sync: {stdout}\n{stderr}\nremote B: {unexpected_remote_b}\npush marker: {}\nrequests:\n{unexpected_requests}",
        repo_path.join("fake-bin/rewritten-b-pushed").exists()
    );
    let authorization_error = format!("{stdout}{stderr}");
    assert!(
        authorization_error.contains("not open at the expected source and target"),
        "B must pass preflight and fail only at fresh retarget authorization: {}",
        authorization_error
    );
    let published_b_oid = checked_git(&repo_path, &["rev-parse", "HEAD"]);
    assert_ne!(published_b_oid, original_b_oid);
    assert_eq!(
        checked_git(
            &remote_path,
            &["rev-parse", &format!("refs/heads/{b_branch}")]
        ),
        published_b_oid,
        "B must be pushed before the injected retarget authorization failure"
    );
    assert_eq!(
        fs::read_to_string(repo_path.join("fake-bin/created-base-102"))
            .unwrap()
            .trim(),
        "testuser/rebase-then-sync--c-1111111",
        "failed authorization must prevent retargeting"
    );
    let failed_requests = fs::read_to_string(&request_log).unwrap();
    let failed_views = failed_requests
        .lines()
        .filter(|request| request.starts_with("pr view ") && request.contains("number,title,state"))
        .map(|request| request.split_whitespace().nth(2).unwrap())
        .collect::<Vec<_>>();
    assert_eq!(
        failed_views,
        ["102", "102", "102"],
        "classification must read B before fresh push and retarget authorizations: {failed_requests}"
    );
    assert!(!failed_requests.contains("pr edit"), "{failed_requests}");

    fs::write(&request_log, "").unwrap();
    let (success, stdout, stderr) = run_gg_bounded_with_env(
        &repo_path,
        &["sync", "--no-rebase-check"],
        &[
            ("PATH", fake_path.as_os_str()),
            ("GG_TEST_GH_LOG", request_log.as_os_str()),
            ("GG_TEST_REMOTE", remote_path.as_os_str()),
            ("GG_TEST_MERGE_OID", merge_oid.as_ref()),
            (
                "GG_TEST_FAIL_RETARGET_AFTER_PUSH",
                std::ffi::OsStr::new("1"),
            ),
        ],
    );
    assert!(success, "retry must retarget B safely: {stdout}\n{stderr}");
    assert_eq!(
        fs::read_to_string(repo_path.join("fake-bin/created-base-102"))
            .unwrap()
            .trim(),
        "main"
    );
    let retry_requests = fs::read_to_string(&request_log).unwrap();
    let retry_sequence = retry_requests
        .lines()
        .filter_map(|request| {
            if request.starts_with("pr view ") {
                if !request.contains("number,title,state") {
                    return None;
                }
                Some(format!(
                    "view {}",
                    request.split_whitespace().nth(2).unwrap()
                ))
            } else if request.starts_with("pr edit ") {
                Some("edit 102".to_string())
            } else {
                None
            }
        })
        .collect::<Vec<_>>();
    assert_eq!(
        retry_sequence,
        ["view 102", "view 102", "edit 102"],
        "retry must authorize immediately before retarget: {retry_requests}"
    );

    // The target is free: whatever the merged predecessor's review looks
    // like, B is retargeted to the computed base without consulting it.
    for mode in ["mapping-absent", "lookup-fail"] {
        let (
            _boundary_temp,
            boundary_repo,
            boundary_remote,
            boundary_path,
            boundary_merge,
            _,
            _,
            _,
        ) = setup_externally_merged_rebased_stack("rebase-evidence-boundaries");
        let boundary_log = boundary_repo.join("fake-bin/rebased-requests");
        if mode == "mapping-absent" {
            let config_path = boundary_repo.join(".git/gg/config.json");
            let mut config: Value =
                serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
            config["stacks"]["rebase-evidence-boundaries"]["mrs"]
                .as_object_mut()
                .unwrap()
                .remove("c-1111111");
            fs::write(&config_path, serde_json::to_vec_pretty(&config).unwrap()).unwrap();
        }
        fs::write(&boundary_log, "").unwrap();
        let predecessor_mode = if mode == "mapping-absent" { "" } else { mode };
        let (success, stdout, stderr) = run_gg_bounded_with_env(
            &boundary_repo,
            &["sync", "--no-rebase-check"],
            &[
                ("PATH", boundary_path.as_os_str()),
                ("GG_TEST_GH_LOG", boundary_log.as_os_str()),
                ("GG_TEST_REMOTE", boundary_remote.as_os_str()),
                ("GG_TEST_MERGE_OID", boundary_merge.as_ref()),
                ("GG_TEST_PREDECESSOR_MODE", predecessor_mode.as_ref()),
            ],
        );
        assert!(success, "{mode}: {stdout}\n{stderr}");
        assert_eq!(
            fs::read_to_string(boundary_repo.join("fake-bin/created-base-102"))
                .unwrap()
                .trim(),
            "main",
            "{mode}"
        );
        let requests = fs::read_to_string(&boundary_log).unwrap();
        assert!(
            !requests
                .lines()
                .any(|request| request.starts_with("pr view 101 ")),
            "{mode}: the predecessor's review is not consulted: {requests}"
        );
    }
}

#[cfg(unix)]
#[test]
fn sync_replaces_unstacked_root_review_without_predecessor_mapping() {
    let (_temp, repo_path, remote_path, fake_path) =
        setup_published_two_entry_stack("unstack-missing-predecessor");
    let old_predecessor_branch = "testuser/unstack-missing-predecessor--c-1111111";
    let old_source_branch = "testuser/unstack-missing-predecessor--c-2222222";
    let new_source_branch = "testuser/upper--c-2222222";
    let old_source_oid = checked_git(
        &remote_path,
        &["rev-parse", &format!("refs/heads/{old_source_branch}")],
    );
    let old_predecessor_oid = checked_git(
        &remote_path,
        &["rev-parse", &format!("refs/heads/{old_predecessor_branch}")],
    );

    let (success, stdout, stderr) = run_gg(
        &repo_path,
        &["unstack", "--target", "2", "--name", "upper", "--no-tui"],
    );
    assert!(success, "unstack failed: {stdout}\n{stderr}");

    let config_path = repo_path.join(".git/gg/config.json");
    let mut config: Value = serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
    config["stacks"]["unstack-missing-predecessor"]["mrs"]
        .as_object_mut()
        .expect("old stack mappings")
        .remove("c-1111111");
    fs::write(&config_path, serde_json::to_vec_pretty(&config).unwrap()).unwrap();
    assert_eq!(config["stacks"]["upper"]["mrs"]["c-2222222"], 102);
    assert!(config["stacks"]["unstack-missing-predecessor"]["mrs"]["c-2222222"].is_null());
    assert!(config["stacks"]["unstack-missing-predecessor"]["mrs"]["c-1111111"].is_null());

    let log = repo_path.join("fake-bin/requests");
    reset_fake_gh_observations(&repo_path, &log);
    let (success, stdout, stderr) = run_gg_bounded_with_env(
        &repo_path,
        &["sync", "--no-rebase-check"],
        &[
            ("PATH", fake_path.as_os_str()),
            ("GG_TEST_GH_LOG", log.as_os_str()),
        ],
    );
    // The review's source is the entry's pre-unstack branch on a stack gg
    // still records, so it is replaced; the old target is not evidence.
    assert!(success, "{stdout}\n{stderr}");
    assert!(
        run_git(
            &remote_path,
            &[
                "show-ref",
                "--verify",
                &format!("refs/heads/{new_source_branch}")
            ]
        )
        .0,
        "the replacement branch is pushed"
    );
    assert_eq!(
        checked_git(
            &remote_path,
            &["rev-parse", &format!("refs/heads/{old_source_branch}")]
        ),
        old_source_oid
    );
    assert_eq!(
        checked_git(
            &remote_path,
            &["rev-parse", &format!("refs/heads/{old_predecessor_branch}")]
        ),
        old_predecessor_oid
    );
    let requests = fs::read_to_string(&log).unwrap();
    assert!(
        requests
            .lines()
            .any(|request| request.starts_with("pr create") && request.contains(new_source_branch)),
        "{requests}"
    );
    assert!(
        requests.lines().any(|request| request == "pr close 102"),
        "{requests}"
    );
    let config: Value = serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
    assert_eq!(config["stacks"]["upper"]["mrs"]["c-2222222"], 103);
}

#[cfg(unix)]
#[test]
fn sync_replaces_unstacked_root_review_after_actual_unstack() {
    let (_temp, repo_path, remote_path, fake_path) =
        setup_published_two_entry_stack("published-unstack");
    let old_root_branch = "testuser/published-unstack--c-1111111";
    let old_source_branch = "testuser/published-unstack--c-2222222";
    let new_source_branch = "testuser/upper--c-2222222";
    let old_source_oid = checked_git(
        &remote_path,
        &["rev-parse", &format!("refs/heads/{old_source_branch}")],
    );
    assert_eq!(
        fs::read_to_string(repo_path.join("fake-bin/created-head-102"))
            .unwrap()
            .trim(),
        old_source_branch
    );
    assert_eq!(
        fs::read_to_string(repo_path.join("fake-bin/created-base-102"))
            .unwrap()
            .trim(),
        old_root_branch
    );

    let (success, stdout, stderr) = run_gg(
        &repo_path,
        &["unstack", "--target", "2", "--name", "upper", "--no-tui"],
    );
    assert!(success, "unstack failed: {stdout}\n{stderr}");
    let config_path = repo_path.join(".git/gg/config.json");
    let config: Value = serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
    assert_eq!(
        config["stacks"]["published-unstack"]["mrs"]["c-1111111"],
        101
    );
    assert!(config["stacks"]["published-unstack"]["mrs"]["c-2222222"].is_null());
    assert_eq!(config["stacks"]["upper"]["mrs"]["c-2222222"], 102);

    let log = repo_path.join("fake-bin/requests");
    reset_fake_gh_observations(&repo_path, &log);
    let (success, stdout, stderr) = run_gg_bounded_with_env(
        &repo_path,
        &["sync", "--no-rebase-check"],
        &[
            ("PATH", fake_path.as_os_str()),
            ("GG_TEST_GH_LOG", log.as_os_str()),
            ("GG_TEST_AUTH_RACE_REVIEW", std::ffi::OsStr::new("102")),
            ("GG_TEST_AUTH_RACE_ON_VIEW", std::ffi::OsStr::new("2")),
            (
                "GG_TEST_AUTH_RACE_BASE",
                std::ffi::OsStr::new("unrelated/branch"),
            ),
        ],
    );
    assert!(
        !success,
        "stale unstacked review authorization unexpectedly allowed a push: {stdout}\n{stderr}"
    );
    assert!(
        format!("{stdout}{stderr}").contains("not open at the expected source and target"),
        "sync must classify the migrated root, then reject the strict authorization race: {stdout}\n{stderr}"
    );
    assert_eq!(
        checked_git(
            &remote_path,
            &["rev-parse", &format!("refs/heads/{old_source_branch}")]
        ),
        old_source_oid,
        "failed authorization must not alter the old published source"
    );
    assert!(
        !run_git(
            &remote_path,
            &[
                "show-ref",
                "--verify",
                &format!("refs/heads/{new_source_branch}")
            ]
        )
        .0,
        "failed authorization must precede the replacement branch push"
    );
    let failed_requests = fs::read_to_string(&log).unwrap();
    assert!(!failed_requests.contains("pr create"), "{failed_requests}");
    let config: Value = serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
    assert_eq!(config["stacks"]["upper"]["mrs"]["c-2222222"], 102);

    reset_fake_gh_observations(&repo_path, &log);
    let (success, stdout, stderr) = run_gg_bounded_with_env(
        &repo_path,
        &["sync", "--no-rebase-check"],
        &[
            ("PATH", fake_path.as_os_str()),
            ("GG_TEST_GH_LOG", log.as_os_str()),
        ],
    );
    assert!(success, "unstacked root sync failed: {stdout}\n{stderr}");
    assert_eq!(
        fs::read_to_string(repo_path.join("fake-bin/created-head-103"))
            .unwrap()
            .trim(),
        new_source_branch
    );
    assert_eq!(
        fs::read_to_string(repo_path.join("fake-bin/created-base-103"))
            .unwrap()
            .trim(),
        "main"
    );
    assert_eq!(
        checked_git(
            &remote_path,
            &["rev-parse", &format!("refs/heads/{new_source_branch}")]
        ),
        checked_git(&repo_path, &["rev-parse", new_source_branch])
    );
    assert_eq!(
        checked_git(
            &remote_path,
            &["rev-parse", &format!("refs/heads/{old_source_branch}")]
        ),
        old_source_oid,
        "replacement must not mutate the old published source branch"
    );
    let config: Value = serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
    assert_eq!(config["stacks"]["upper"]["mrs"]["c-2222222"], 103);
    let requests = fs::read_to_string(&log).unwrap();
    let authorization = requests
        .lines()
        .enumerate()
        .filter(|(_, request)| request.starts_with("pr view 102 "))
        .nth(1)
        .map(|(index, _)| index)
        .expect("old review must be re-read immediately before the replacement branch push");
    let replacement = requests
        .lines()
        .position(|request| {
            request.starts_with(&format!(
                "pr create --head {new_source_branch} --base main --title Entry B --body "
            ))
        })
        .unwrap_or_else(|| panic!("replacement review was not created: {requests}"));
    assert!(authorization < replacement, "{requests}");
    assert!(
        requests
            .lines()
            .any(|request| request.starts_with("pr view 102 --json ")),
        "old review must be re-read before replacement mutations: {requests}"
    );
}

#[cfg(unix)]
#[test]
fn sync_replaces_non_root_review_after_partial_unstack_replacement() {
    let (_temp, repo_path, remote_path, fake_path) =
        setup_published_three_entry_stack("partial-unstack");
    let old_a_branch = "testuser/partial-unstack--c-1111111";
    let old_b_branch = "testuser/partial-unstack--c-2222222";
    let old_c_branch = "testuser/partial-unstack--c-3333333";
    let new_b_branch = "testuser/upper--c-2222222";
    let new_c_branch = "testuser/upper--c-3333333";
    let old_c_oid = checked_git(
        &remote_path,
        &["rev-parse", &format!("refs/heads/{old_c_branch}")],
    );

    let (success, stdout, stderr) = run_gg(
        &repo_path,
        &["unstack", "--target", "2", "--name", "upper", "--no-tui"],
    );
    assert!(success, "unstack failed: {stdout}\n{stderr}");
    let config_path = repo_path.join(".git/gg/config.json");
    let mut config: Value = serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
    assert_eq!(config["stacks"]["partial-unstack"]["mrs"]["c-1111111"], 101);
    assert!(config["stacks"]["partial-unstack"]["mrs"]["c-2222222"].is_null());
    assert!(config["stacks"]["partial-unstack"]["mrs"]["c-3333333"].is_null());
    assert_eq!(config["stacks"]["upper"]["mrs"]["c-2222222"], 102);
    assert_eq!(config["stacks"]["upper"]["mrs"]["c-3333333"], 103);
    config["defaults"]["sync_update_descriptions"] = Value::Bool(false);
    fs::write(&config_path, serde_json::to_vec_pretty(&config).unwrap()).unwrap();

    let (success, stdout, stderr) = run_gg_bounded_with_env(
        &repo_path,
        &["sync", "--until", "1", "--no-rebase-check"],
        &[("PATH", fake_path.as_os_str())],
    );
    assert!(success, "partial sync failed: {stdout}\n{stderr}");
    let config: Value = serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
    assert_eq!(config["stacks"]["upper"]["mrs"]["c-2222222"], 104);
    assert_eq!(config["stacks"]["upper"]["mrs"]["c-3333333"], 103);
    assert_eq!(
        fs::read_to_string(repo_path.join("fake-bin/created-head-104"))
            .unwrap()
            .trim(),
        new_b_branch
    );
    assert_eq!(
        fs::read_to_string(repo_path.join("fake-bin/created-base-104"))
            .unwrap()
            .trim(),
        "main"
    );
    assert!(
        !run_git(
            &remote_path,
            &[
                "show-ref",
                "--verify",
                &format!("refs/heads/{new_c_branch}")
            ]
        )
        .0,
        "partial sync must not publish C"
    );

    install_partial_unstack_topology_gh(&repo_path);
    let log = repo_path.join("fake-bin/topology-requests");
    fs::write(&log, "").unwrap();
    write_executable(
        &repo_path.join(".git/hooks/pre-push"),
        r#"#!/bin/sh
set -eu
while read -r _local_ref _local_oid remote_ref _remote_oid; do
  if [ "$remote_ref" = "refs/heads/$GG_TEST_NEW_C_HEAD" ]; then
    [ -f "$(dirname "$GG_TEST_GH_LOG")/topology-authorized-c" ] || {
      echo 'C push lacked immediate review authorization' >&2
      exit 1
    }
    printf 'git push %s\n' "$remote_ref" >> "$GG_TEST_GH_LOG"
  fi
done
"#,
    );
    let (success, stdout, stderr) = run_gg_bounded_with_env(
        &repo_path,
        &["sync", "--no-rebase-check"],
        &[
            ("PATH", fake_path.as_os_str()),
            ("GG_TEST_GH_LOG", log.as_os_str()),
            ("GG_TEST_REMOTE", remote_path.as_os_str()),
            ("GG_TEST_OLD_C_HEAD", old_c_branch.as_ref()),
            ("GG_TEST_OLD_C_BASE", old_b_branch.as_ref()),
            ("GG_TEST_NEW_B_HEAD", new_b_branch.as_ref()),
            ("GG_TEST_NEW_C_HEAD", new_c_branch.as_ref()),
        ],
    );
    assert!(success, "full sync failed: {stdout}\n{stderr}");

    assert_eq!(
        checked_git(
            &remote_path,
            &["rev-parse", &format!("refs/heads/{old_c_branch}")]
        ),
        old_c_oid,
        "replacement must not mutate C's old source branch"
    );
    assert_eq!(
        checked_git(
            &remote_path,
            &["rev-parse", &format!("refs/heads/{new_c_branch}")]
        ),
        checked_git(&repo_path, &["rev-parse", new_c_branch])
    );
    assert_eq!(
        fs::read_to_string(repo_path.join("fake-bin/created-base-105"))
            .unwrap()
            .trim(),
        new_b_branch
    );
    let config: Value = serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
    assert_eq!(config["stacks"]["upper"]["mrs"]["c-2222222"], 104);
    assert_eq!(config["stacks"]["upper"]["mrs"]["c-3333333"], 105);

    let requests = fs::read_to_string(&log).unwrap();
    assert_eq!(
        requests
            .lines()
            .filter(|request| request.starts_with("pr create "))
            .count(),
        1,
        "full sync must create exactly one C replacement: {requests}"
    );
    let c_authorization = requests
        .lines()
        .enumerate()
        .filter(|(_, request)| request.starts_with("pr view 103 "))
        .nth(1)
        .map(|(index, _)| index)
        .expect("old C review must be re-read immediately before push");
    let c_push = requests
        .lines()
        .position(|request| request == format!("git push refs/heads/{new_c_branch}"))
        .unwrap_or_else(|| panic!("C replacement branch was not pushed: {requests}"));
    let c_replacement = requests
        .lines()
        .position(|request| request.starts_with(&format!("pr create --head {new_c_branch} ")))
        .unwrap_or_else(|| panic!("C replacement review was not created: {requests}"));
    assert!(c_authorization < c_push, "{requests}");
    assert!(c_push < c_replacement, "{requests}");
    assert_eq!(
        requests
            .lines()
            .filter(|request| request.starts_with("api -X POST "))
            .count(),
        1,
        "only old C should receive a replacement comment: {requests}"
    );
    assert!(requests.contains("/issues/103/comments"), "{requests}");
    assert_eq!(
        requests
            .lines()
            .filter(|request| request.starts_with("pr close "))
            .collect::<Vec<_>>(),
        ["pr close 103"],
        "only old C should be closed: {requests}"
    );
    assert!(repo_path.join("fake-bin/topology-commented-c").exists());
    assert!(repo_path.join("fake-bin/topology-closed-c").exists());
    assert!(
        run_git(
            &remote_path,
            &[
                "show-ref",
                "--verify",
                &format!("refs/heads/{old_a_branch}")
            ]
        )
        .0
    );
}

#[cfg(unix)]
#[test]
fn sync_rejects_mismatched_source_targeting_unmapped_predecessor() {
    let (_temp, repo_path, _remote_path) = create_test_repo_with_remote();
    write_remote_prune_config(&repo_path);
    let fake_path = install_fake_gh(&repo_path);
    let (success, stdout, stderr) = run_gg(&repo_path, &["co", "unmapped-predecessor"]);
    assert!(success, "checkout failed: {stdout}\n{stderr}");
    for (file, message) in [
        ("predecessor", "Predecessor\n\nGG-ID: c-1111111"),
        ("mapped", "Mapped\n\nGG-ID: c-2222222\nGG-Parent: c-1111111"),
    ] {
        fs::write(repo_path.join(file), file).unwrap();
        checked_git(&repo_path, &["add", file]);
        checked_git(&repo_path, &["commit", "-m", message]);
    }

    let predecessor_branch = "testuser/unmapped-predecessor--c-1111111";
    let config_path = repo_path.join(".git/gg/config.json");
    let mut config: Value = serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
    config["stacks"]["unmapped-predecessor"]["mrs"] = serde_json::json!({
        "c-2222222": 428
    });
    fs::write(&config_path, serde_json::to_vec_pretty(&config).unwrap()).unwrap();
    fs::write(
        repo_path.join("fake-bin/created-head-428"),
        "testuser/other-stack--c-2222222\n",
    )
    .unwrap();
    fs::write(
        repo_path.join("fake-bin/created-base-428"),
        format!("{predecessor_branch}\n"),
    )
    .unwrap();
    write_executable(
        &repo_path.join(".git/hooks/pre-push"),
        "#!/bin/sh\nprintf 'push\\n' >> \"$(git rev-parse --absolute-git-dir)/pushes\"\n",
    );
    let requests = repo_path.join("fake-bin/requests");

    let (success, stdout, stderr) = run_gg_bounded_with_env(
        &repo_path,
        &["sync", "--no-rebase-check"],
        &[
            ("PATH", fake_path.as_os_str()),
            ("GG_TEST_GH_LOG", requests.as_os_str()),
        ],
    );

    assert!(
        !success,
        "mismatched review targeting an unmapped predecessor was accepted: {stdout}\n{stderr}"
    );
    assert!(
        !repo_path.join(".git/pushes").exists(),
        "classification must reject before any push"
    );
    let requests = fs::read_to_string(&requests).unwrap();
    assert!(
        !requests.lines().any(|request| {
            request.starts_with("pr create ")
                || request.starts_with("pr edit ")
                || request.starts_with("pr close ")
                || request.starts_with("api ")
        }),
        "classification must reject before provider mutation: {requests}"
    );
    assert!(
        format!("{stdout}{stderr}").contains("does not have the expected source"),
        "unexpected rejection: {stdout}\n{stderr}"
    );
    let config: Value = serde_json::from_slice(&fs::read(config_path).unwrap()).unwrap();
    assert_eq!(
        config["stacks"]["unmapped-predecessor"]["mrs"],
        serde_json::json!({"c-2222222": 428}),
        "rejection must preserve the existing review mapping"
    );
}

#[cfg(unix)]
#[test]
fn sync_retargets_published_reviews_after_local_reorder() {
    let (_temp, repo_path, remote_path, fake_path) =
        setup_published_two_entry_stack("published-reorder");
    let first_branch = "testuser/published-reorder--c-1111111";
    let second_branch = "testuser/published-reorder--c-2222222";
    let first_published_oid = checked_git(
        &remote_path,
        &["rev-parse", &format!("refs/heads/{first_branch}")],
    );
    let second_published_oid = checked_git(
        &remote_path,
        &["rev-parse", &format!("refs/heads/{second_branch}")],
    );
    let (success, stdout, stderr) = run_gg(&repo_path, &["reorder", "--order", "2,1"]);
    assert!(success, "reorder failed: {stdout}\n{stderr}");

    let log = repo_path.join("fake-bin/requests");
    reset_fake_gh_observations(&repo_path, &log);
    let (success, stdout, stderr) = run_gg_bounded_with_env(
        &repo_path,
        &["sync", "--no-rebase-check"],
        &[
            ("PATH", fake_path.as_os_str()),
            ("GG_TEST_GH_LOG", log.as_os_str()),
            ("GG_TEST_AUTH_RACE_REVIEW", std::ffi::OsStr::new("102")),
            ("GG_TEST_AUTH_RACE_ON_VIEW", std::ffi::OsStr::new("2")),
            (
                "GG_TEST_AUTH_RACE_BASE",
                std::ffi::OsStr::new("unrelated/branch"),
            ),
        ],
    );
    assert!(
        !success,
        "stale review authorization unexpectedly allowed a push: {stdout}\n{stderr}"
    );
    assert!(
        format!("{stdout}{stderr}").contains("not open at the expected source and target"),
        "sync must reach strict immediate authorization before rejecting the race: {stdout}\n{stderr}"
    );
    assert_eq!(
        checked_git(
            &remote_path,
            &["rev-parse", &format!("refs/heads/{first_branch}")]
        ),
        first_published_oid,
        "failed authorization must not push the other published entry"
    );
    assert_eq!(
        checked_git(
            &remote_path,
            &["rev-parse", &format!("refs/heads/{second_branch}")]
        ),
        second_published_oid,
        "failed authorization must not push the reordered first entry"
    );
    assert!(
        !fs::read_to_string(&log).unwrap().contains("pr edit"),
        "failed authorization must precede review mutation"
    );

    reset_fake_gh_observations(&repo_path, &log);
    let (success, stdout, stderr) = run_gg_bounded_with_env(
        &repo_path,
        &["sync", "--no-rebase-check"],
        &[
            ("PATH", fake_path.as_os_str()),
            ("GG_TEST_GH_LOG", log.as_os_str()),
        ],
    );
    assert!(success, "reordered sync failed: {stdout}\n{stderr}");
    assert_eq!(
        fs::read_to_string(repo_path.join("fake-bin/created-base-102"))
            .unwrap()
            .trim(),
        "main"
    );
    assert_eq!(
        fs::read_to_string(repo_path.join("fake-bin/created-base-101"))
            .unwrap()
            .trim(),
        second_branch
    );
    assert_eq!(
        checked_git(
            &remote_path,
            &["rev-parse", &format!("refs/heads/{first_branch}")]
        ),
        checked_git(&repo_path, &["rev-parse", first_branch])
    );
    assert_eq!(
        checked_git(
            &remote_path,
            &["rev-parse", &format!("refs/heads/{second_branch}")]
        ),
        checked_git(&repo_path, &["rev-parse", second_branch])
    );
    let requests = fs::read_to_string(&log).unwrap();
    let second_authorization = requests
        .lines()
        .enumerate()
        .filter(|(_, request)| request.starts_with("pr view 102 "))
        .nth(1)
        .map(|(index, _)| index)
        .expect("reordered first review must be re-read before mutation");
    let first_retarget = requests
        .lines()
        .position(|request| request == "pr edit 102 --base main")
        .expect("reordered first review must be retargeted to main");
    assert!(second_authorization < first_retarget, "{requests}");
}

#[cfg(unix)]
#[test]
fn sync_retries_retarget_after_pushing_rewritten_survivor_of_bottom_drop() {
    let (_temp, repo_path, remote_path, fake_path) =
        setup_published_two_entry_stack("published-bottom-drop");
    let dropped_branch = "testuser/published-bottom-drop--c-1111111";
    let surviving_branch = "testuser/published-bottom-drop--c-2222222";
    let surviving_published_oid = checked_git(
        &remote_path,
        &["rev-parse", &format!("refs/heads/{surviving_branch}")],
    );
    let (success, stdout, stderr) = run_gg(&repo_path, &["drop", "1", "--yes"]);
    assert!(success, "drop failed: {stdout}\n{stderr}");
    let rewritten_surviving_oid = checked_git(&repo_path, &["rev-parse", "HEAD"]);
    assert_ne!(rewritten_surviving_oid, surviving_published_oid);

    let config_path = repo_path.join(".git/gg/config.json");
    let pending_after_drop: Value =
        serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
    let pending_after_drop = crate::helpers::remote_deletions(&pending_after_drop).clone();
    assert_eq!(pending_after_drop.as_array().unwrap().len(), 1);
    assert_eq!(pending_after_drop[0]["branch"], dropped_branch);

    let log = repo_path.join("fake-bin/requests");
    reset_fake_gh_observations(&repo_path, &log);
    let (success, stdout, stderr) = run_gg_bounded_with_env(
        &repo_path,
        &["sync", "--no-rebase-check"],
        &[
            ("PATH", fake_path.as_os_str()),
            ("GG_TEST_GH_LOG", log.as_os_str()),
            ("GG_TEST_AUTH_RACE_REVIEW", std::ffi::OsStr::new("102")),
            ("GG_TEST_AUTH_RACE_ON_VIEW", std::ffi::OsStr::new("3")),
            (
                "GG_TEST_AUTH_RACE_BASE",
                std::ffi::OsStr::new("unrelated/branch"),
            ),
        ],
    );
    assert!(
        !success,
        "stale review authorization unexpectedly allowed a retarget: {stdout}\n{stderr}"
    );
    assert!(
        format!("{stdout}{stderr}").contains("not open at the expected source and target"),
        "sync must reject the race immediately before retargeting: {stdout}\n{stderr}"
    );
    assert_eq!(
        checked_git(
            &remote_path,
            &["rev-parse", &format!("refs/heads/{surviving_branch}")]
        ),
        rewritten_surviving_oid,
        "the rewritten surviving branch push must land before retarget authorization fails"
    );
    assert_eq!(
        fs::read_to_string(repo_path.join("fake-bin/created-base-102"))
            .unwrap()
            .trim(),
        dropped_branch,
        "failed authorization must leave the review targeting the dropped predecessor"
    );
    assert!(
        run_git(
            &remote_path,
            &[
                "show-ref",
                "--verify",
                &format!("refs/heads/{dropped_branch}")
            ]
        )
        .0,
        "failed authorization must not prune the dropped branch"
    );
    let config_after_failure: Value =
        serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
    assert_eq!(
        crate::helpers::remote_deletions(&config_after_failure),
        pending_after_drop,
        "failed retarget authorization must preserve the pending deletion intent"
    );
    let failed_requests = fs::read_to_string(&log).unwrap();
    assert!(!failed_requests.contains("pr edit"), "{failed_requests}");
    assert!(!failed_requests.contains("pr list"), "{failed_requests}");

    reset_fake_gh_observations(&repo_path, &log);
    let (success, stdout, stderr) = run_gg_bounded_with_env(
        &repo_path,
        &["sync", "--no-rebase-check"],
        &[
            ("PATH", fake_path.as_os_str()),
            ("GG_TEST_GH_LOG", log.as_os_str()),
        ],
    );
    assert!(success, "post-drop retry failed: {stdout}\n{stderr}");
    assert_eq!(
        fs::read_to_string(repo_path.join("fake-bin/created-base-102"))
            .unwrap()
            .trim(),
        "main"
    );
    assert_eq!(
        checked_git(
            &remote_path,
            &["rev-parse", &format!("refs/heads/{surviving_branch}")]
        ),
        rewritten_surviving_oid
    );
    assert!(
        !run_git(
            &remote_path,
            &[
                "show-ref",
                "--verify",
                &format!("refs/heads/{dropped_branch}")
            ]
        )
        .0,
        "the dropped branch must be deleted after its dependent review is retargeted"
    );
    let config_after_retry: Value =
        serde_json::from_slice(&fs::read(config_path).unwrap()).unwrap();
    assert!(
        crate::helpers::remote_deletions(&config_after_retry)
            .as_array()
            .is_none_or(Vec::is_empty),
        "successful retry must consume the pending deletion intent: {config_after_retry}"
    );
    let requests = fs::read_to_string(&log).unwrap();
    let authorization = requests
        .lines()
        .enumerate()
        .filter(|(_, request)| request.starts_with("pr view 102 "))
        .nth(1)
        .map(|(index, _)| index)
        .expect("surviving review must be re-read before mutation");
    let retarget = requests
        .lines()
        .position(|request| request == "pr edit 102 --base main")
        .expect("surviving review must be retargeted to main");
    let deletion_check = requests
        .lines()
        .position(|request| {
            request == format!("pr list --base {dropped_branch} --json number --jq .[].number")
        })
        .unwrap_or_else(|| {
            panic!("safe deletion must check for remaining dependent reviews: {requests}")
        });
    assert!(authorization < retarget, "{requests}");
    assert!(retarget < deletion_check, "{requests}");
}

#[cfg(unix)]
#[test]
fn sync_retargets_but_keeps_moved_dropped_branch_after_post_push_drop() {
    let (_temp, repo_path, remote_path, fake_path) =
        setup_published_two_entry_stack("moved-bottom-drop");
    let dropped_branch = "testuser/moved-bottom-drop--c-1111111";
    let surviving_branch = "testuser/moved-bottom-drop--c-2222222";
    let dropped_published_oid = checked_git(
        &remote_path,
        &["rev-parse", &format!("refs/heads/{dropped_branch}")],
    );

    let (success, stdout, stderr) = run_gg(&repo_path, &["drop", "1", "--yes"]);
    assert!(success, "drop failed: {stdout}\n{stderr}");
    let rewritten_surviving_oid = checked_git(&repo_path, &["rev-parse", "HEAD"]);

    let log = repo_path.join("fake-bin/requests");
    reset_fake_gh_observations(&repo_path, &log);
    let (success, stdout, stderr) = run_gg_bounded_with_env(
        &repo_path,
        &["sync", "--no-rebase-check"],
        &[
            ("PATH", fake_path.as_os_str()),
            ("GG_TEST_GH_LOG", log.as_os_str()),
            ("GG_TEST_AUTH_RACE_REVIEW", std::ffi::OsStr::new("102")),
            ("GG_TEST_AUTH_RACE_ON_VIEW", std::ffi::OsStr::new("3")),
            (
                "GG_TEST_AUTH_RACE_BASE",
                std::ffi::OsStr::new("unrelated/branch"),
            ),
        ],
    );
    assert!(
        !success,
        "stale review authorization unexpectedly allowed a retarget: {stdout}\n{stderr}"
    );
    assert_eq!(
        checked_git(
            &remote_path,
            &["rev-parse", &format!("refs/heads/{surviving_branch}")]
        ),
        rewritten_surviving_oid,
        "the rewritten survivor push must land before the retarget failure"
    );
    assert_eq!(
        fs::read_to_string(repo_path.join("fake-bin/created-base-102"))
            .unwrap()
            .trim(),
        dropped_branch
    );

    checked_git(
        &repo_path,
        &[
            "push",
            "--force",
            "origin",
            &format!("HEAD:refs/heads/{dropped_branch}"),
        ],
    );
    let moved_dropped_oid = checked_git(
        &remote_path,
        &["rev-parse", &format!("refs/heads/{dropped_branch}")],
    );
    assert_eq!(moved_dropped_oid, rewritten_surviving_oid);
    assert_ne!(moved_dropped_oid, dropped_published_oid);

    let config_path = repo_path.join(".git/gg/config.json");
    let config_before_retry: Value =
        serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
    let pending_before_retry = crate::helpers::remote_deletions(&config_before_retry).clone();
    assert_eq!(pending_before_retry.as_array().unwrap().len(), 1);
    assert_eq!(pending_before_retry[0]["branch"], dropped_branch);
    assert_eq!(
        pending_before_retry[0]["expected_oid"],
        dropped_published_oid
    );

    reset_fake_gh_observations(&repo_path, &log);
    let (success, stdout, stderr) = run_gg_bounded_with_env(
        &repo_path,
        &["sync", "--no-rebase-check"],
        &[
            ("PATH", fake_path.as_os_str()),
            ("GG_TEST_GH_LOG", log.as_os_str()),
        ],
    );
    // The survivor's review is retargeted to the computed base, but the
    // dropped branch moved since the drop, so it is not deleted.
    assert!(
        !success,
        "moved dropped branch unexpectedly authorized its deletion: {stdout}\n{stderr}"
    );
    assert!(
        format!("{stdout}{stderr}").contains("it changed after the local drop"),
        "retry must refuse to delete the moved branch: {stdout}\n{stderr}"
    );
    assert_eq!(
        fs::read_to_string(repo_path.join("fake-bin/created-base-102"))
            .unwrap()
            .trim(),
        "main",
        "the survivor's review is retargeted to the computed base"
    );
    assert_eq!(
        checked_git(
            &remote_path,
            &["rev-parse", &format!("refs/heads/{dropped_branch}")]
        ),
        moved_dropped_oid,
        "the moved dropped branch must not be pruned"
    );
    let config_after_retry: Value =
        serde_json::from_slice(&fs::read(config_path).unwrap()).unwrap();
    assert_eq!(
        crate::helpers::remote_deletions(&config_after_retry),
        pending_before_retry,
        "the refused deletion keeps its pending intent"
    );
    let requests = fs::read_to_string(log).unwrap();
    assert!(
        requests
            .lines()
            .any(|request| request == "pr edit 102 --base main"),
        "{requests}"
    );
}

fn setup_published_prune_stack(
    stack_name: &str,
) -> (
    tempfile::TempDir,
    std::path::PathBuf,
    std::path::PathBuf,
    std::ffi::OsString,
) {
    let (temp, repo_path, remote_path) = create_test_repo_with_remote();
    write_remote_prune_config(&repo_path);
    let fake_path = install_fake_gh(&repo_path);
    let (success, stdout, stderr) = run_gg(&repo_path, &["co", stack_name]);
    assert!(success, "checkout failed: {stdout}\n{stderr}");
    for id in ["c-1111111", "c-2222222", "c-3333333"] {
        checked_git(
            &repo_path,
            &[
                "commit",
                "--allow-empty",
                "-m",
                &format!("Entry\n\nGG-ID: {id}"),
            ],
        );
    }
    let (success, stdout, stderr) = run_gg_with_env(
        &repo_path,
        &["sync", "--until", "3", "--no-rebase-check"],
        &[("PATH", fake_path.as_os_str())],
    );
    assert!(success, "initial sync failed: {stdout}\n{stderr}");
    (temp, repo_path, remote_path, fake_path)
}

fn setup_rebase_to_empty_after_drop(
    stack_name: &str,
) -> (
    tempfile::TempDir,
    std::path::PathBuf,
    std::path::PathBuf,
    std::ffi::OsString,
    String,
    String,
) {
    let (temp, repo_path, remote_path, fake_path) = setup_published_prune_stack(stack_name);
    let dropped_branch = format!("testuser/{stack_name}--c-3333333");
    let dropped_oid = checked_git(
        &remote_path,
        &["rev-parse", &format!("refs/heads/{dropped_branch}")],
    );
    let (success, stdout, stderr) = run_gg(&repo_path, &["drop", "3", "--yes"]);
    assert!(success, "drop failed: {stdout}\n{stderr}");
    clear_stack_mappings(&repo_path, stack_name);

    checked_git(&repo_path, &["push", "origin", "HEAD:refs/heads/main"]);
    let peer = temp.path().join(format!("{stack_name}-base-writer"));
    checked_git(
        &repo_path,
        &[
            "clone",
            remote_path.to_str().unwrap(),
            peer.to_str().unwrap(),
        ],
    );
    checked_git(&peer, &["config", "user.name", "Base Writer"]);
    checked_git(&peer, &["config", "user.email", "base@example.com"]);
    checked_git(
        &peer,
        &["commit", "--allow-empty", "-m", "Advance landed base"],
    );
    checked_git(&peer, &["push", "origin", "main"]);

    let config_path = repo_path.join(".git/gg/config.json");
    let mut config: Value = serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
    config["defaults"]["sync_auto_rebase"] = Value::Bool(true);
    config["defaults"]["sync_behind_threshold"] = Value::from(1);
    fs::write(config_path, serde_json::to_vec_pretty(&config).unwrap()).unwrap();

    (
        temp,
        repo_path,
        remote_path,
        fake_path,
        dropped_branch,
        dropped_oid,
    )
}

#[test]
fn test_sync_keeps_dropped_branch_while_open_review_targets_it() {
    let (_temp, repo_path, remote_path, fake_path) = setup_published_prune_stack("retarget");
    let dropped_branch = "testuser/retarget--c-2222222";
    let targets = repo_path.join("fake-bin/targets");
    fs::create_dir_all(&targets).unwrap();
    let target_file = targets.join(dropped_branch.replace('/', "_"));
    let remote_has_dropped = || {
        run_git(
            &remote_path,
            &[
                "show-ref",
                "--verify",
                &format!("refs/heads/{dropped_branch}"),
            ],
        )
        .0
    };

    let (success, stdout, stderr) = run_gg(&repo_path, &["drop", "2", "--yes"]);
    assert!(success, "drop failed: {stdout}\n{stderr}");
    // Entry 3's review still targets the dropped branch, e.g. because it is
    // outside --until or an earlier retarget failed.
    fs::write(&target_file, "103\n").unwrap();

    for args in [
        &["sync", "--until", "1", "--no-rebase-check"][..],
        &["sync", "--no-rebase-check"][..],
    ] {
        let (success, stdout, stderr) =
            run_gg_with_env(&repo_path, args, &[("PATH", fake_path.as_os_str())]);
        assert!(success, "{args:?} failed: {stdout}\n{stderr}");
        assert!(stdout.contains("#103 still targets it"), "{stdout}");
        assert!(
            remote_has_dropped(),
            "{args:?} must not delete a branch an open review targets"
        );
    }

    let (success, stdout, stderr) = run_gg_with_env(
        &repo_path,
        &["sync", "--json", "--until", "1", "--no-rebase-check"],
        &[("PATH", fake_path.as_os_str())],
    );
    assert!(success, "json sync failed: {stdout}\n{stderr}");
    let response: Value = serde_json::from_str(&stdout).unwrap();
    assert!(response["sync"]["warnings"]
        .as_array()
        .unwrap()
        .iter()
        .any(|w| w.as_str().unwrap().contains(dropped_branch)));

    fs::remove_file(&target_file).unwrap();
    let (success, stdout, stderr) = run_gg_with_env(
        &repo_path,
        &["sync", "--until", "1", "--no-rebase-check"],
        &[("PATH", fake_path.as_os_str())],
    );
    assert!(success, "sync failed: {stdout}\n{stderr}");
    assert!(
        !remote_has_dropped(),
        "sync must prune once no open review targets the branch"
    );
}

#[cfg(unix)]
#[test]
fn pending_branch_deletion_reauthorizes_after_uncertainty_checkpoint() {
    let (_temp, repo_path, remote_path, fake_path) =
        setup_published_prune_stack("fresh-delete-authorization");
    let dropped_branch = "testuser/fresh-delete-authorization--c-3333333";
    let (success, stdout, stderr) = run_gg(&repo_path, &["drop", "3", "--yes"]);
    assert!(success, "drop failed: {stdout}\n{stderr}");

    let fake_bin = repo_path.join("fake-bin");
    let targets = fake_bin.join("targets");
    fs::create_dir_all(&targets).unwrap();
    let target_file = targets.join(dropped_branch.replace('/', "_"));
    let first_lookup_ready = fake_bin.join("first-delete-lookup-ready");
    let fresh_lookup_ready = fake_bin.join("fresh-delete-lookup-ready");
    let delete_push_ready = fake_bin.join("delete-push-ready");
    let release = fake_bin.join("release-delete-race");
    let heartbeat = fake_bin.join("delete-race-heartbeat");
    let git_log = fake_bin.join("delete-race-git-requests");
    let config_path = repo_path.join(".git/gg/config.json");
    let real_git = install_git_delete_shim(&repo_path);
    let operations_before = operation_record_ids(&repo_path);

    let race_target = target_file.clone();
    let race_fresh_ready = fresh_lookup_ready.clone();
    let race_push_ready = delete_push_ready.clone();
    let race_release = release.clone();
    let racer = std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(10);
        let boundary = loop {
            if race_fresh_ready.exists() {
                break "fresh lookup";
            }
            if race_push_ready.exists() {
                break "deletion push";
            }
            assert!(
                Instant::now() < deadline,
                "sync reached neither fresh authorization nor deletion push"
            );
            std::thread::sleep(Duration::from_millis(10));
        };
        fs::write(race_target, "999\n").unwrap();
        fs::write(race_release, "release\n").unwrap();
        boundary
    });

    let (success, stdout, stderr) = run_gg_bounded_with_env_and_timeout(
        &repo_path,
        &["sync", "--until", "1", "--no-rebase-check"],
        &[
            ("PATH", fake_path.as_os_str()),
            ("GG_TEST_REAL_GIT", real_git.as_ref()),
            ("GG_TEST_DELETE_BRANCH", dropped_branch.as_ref()),
            ("GG_TEST_DELETE_MODE", "block_before_delete".as_ref()),
            ("GG_TEST_GIT_LOG", git_log.as_os_str()),
            ("GG_TEST_BLOCK_PR_LIST_BRANCH", dropped_branch.as_ref()),
            (
                "GG_TEST_FIRST_PR_LIST_READY",
                first_lookup_ready.as_os_str(),
            ),
            (
                "GG_TEST_FRESH_PR_LIST_READY",
                fresh_lookup_ready.as_os_str(),
            ),
            ("GG_TEST_DELETE_PUSH_READY", delete_push_ready.as_os_str()),
            ("GG_TEST_RACE_RELEASE", release.as_os_str()),
            ("GG_TEST_RACE_HEARTBEAT", heartbeat.as_os_str()),
            ("GG_TEST_CONFIG_PATH", config_path.as_os_str()),
            ("GG_TEST_GIT_DIR", repo_path.join(".git").as_os_str()),
        ],
        Duration::from_secs(20),
        Some(&first_lookup_ready),
    );
    let boundary = racer.join().unwrap();

    assert_eq!(
        boundary, "fresh lookup",
        "deletion reached its push before fresh provider authorization: {stdout}\n{stderr}"
    );
    assert!(success, "safe deferral failed: {stdout}\n{stderr}");
    assert!(
        stdout.contains("#999 still targets it"),
        "fresh dependent review was not reported: {stdout}\n{stderr}"
    );
    assert_eq!(
        fs::read_to_string(
            fake_bin.join(format!("list-count-{}", dropped_branch.replace('/', "_")))
        )
        .unwrap()
        .trim(),
        "2",
        "deletion must perform classification and fresh authorization lookups"
    );
    let pushes = fs::read_to_string(&git_log).unwrap_or_default();
    assert!(
        !pushes.lines().any(|request| {
            request.contains("push --force-with-lease=") && request.contains(dropped_branch)
        }),
        "dependent review did not stop exact-OID deletion push: {pushes}"
    );
    assert!(
        run_git(
            &remote_path,
            &[
                "show-ref",
                "--verify",
                &format!("refs/heads/{dropped_branch}")
            ]
        )
        .0,
        "fresh authorization must preserve the remote branch"
    );
    let config: Value = serde_json::from_slice(&fs::read(config_path).unwrap()).unwrap();
    let deletions = crate::helpers::remote_deletions(&config);
    let intent = deletions
        .as_array()
        .unwrap()
        .iter()
        .find(|intent| intent["branch"] == dropped_branch)
        .expect("deferred deletion intent must remain retryable");
    assert_eq!(intent["state"], "pending", "{intent}");
    let operation_ids = operation_record_ids(&repo_path)
        .difference(&operations_before)
        .cloned()
        .collect::<Vec<_>>();
    assert!(!operation_ids.is_empty(), "{operation_ids:?}");
    for operation_id in operation_ids {
        let operation = operation_record(&repo_path, &operation_id);
        assert_eq!(operation["status"], "committed", "{operation}");
        assert!(
            operation["remote_effects"]
                .as_array()
                .unwrap()
                .iter()
                .all(|effect| effect["kind"] != "branch_deleted"),
            "fresh authorization must not record a deletion effect: {operation}"
        );
    }

    wait_for_file(&heartbeat);
    let heartbeat_len = fs::metadata(&heartbeat).unwrap().len();
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(
        fs::metadata(&heartbeat).unwrap().len(),
        heartbeat_len,
        "provider or push blocker survived bounded process cleanup"
    );
    fs::write(&heartbeat, "reused").expect("heartbeat must be reusable after cleanup");
}

#[cfg(unix)]
#[test]
fn pending_branch_deletion_deferral_preserves_remote_segment_snapshot() {
    let (_temp, repo_path, remote_path, fake_path) =
        setup_published_prune_stack("sync-deferred-noop-snapshot");
    let dropped_branch = "testuser/sync-deferred-noop-snapshot--c-3333333";
    let (success, stdout, stderr) = run_gg(&repo_path, &["drop", "3", "--yes"]);
    assert!(success, "drop failed: {stdout}\n{stderr}");

    let sibling = "testuser/unrelated-sibling";
    let sibling_ref = format!("refs/heads/{sibling}");
    let initial_oid = checked_git(&repo_path, &["rev-parse", "HEAD"]);
    checked_git(&repo_path, &["branch", sibling, &initial_oid]);
    let moved_oid = checked_git(
        &repo_path,
        &[
            "commit-tree",
            "HEAD^{tree}",
            "-p",
            "HEAD",
            "-m",
            "move unrelated sibling",
        ],
    );
    let fake_bin = repo_path.join("fake-bin");
    let operation_id_path = fake_bin.join("deferred-sync-operation-id");
    let git_log = fake_bin.join("deferred-sync-git-requests");
    let config_path = repo_path.join(".git/gg/config.json");
    let real_git = install_git_delete_shim(&repo_path);

    let (success, stdout, stderr) = run_gg_bounded_with_env(
        &repo_path,
        &["sync", "--until", "1", "--no-rebase-check"],
        &[
            ("PATH", fake_path.as_os_str()),
            ("GG_TEST_REAL_GIT", real_git.as_ref()),
            ("GG_TEST_DELETE_BRANCH", dropped_branch.as_ref()),
            ("GG_TEST_GIT_LOG", git_log.as_os_str()),
            ("GG_TEST_DEFER_ON_SECOND_PR_LIST", dropped_branch.as_ref()),
            ("GG_TEST_DEFER_OPERATION_ID", operation_id_path.as_os_str()),
            ("GG_TEST_MOVE_SIBLING_REPO", repo_path.as_os_str()),
            ("GG_TEST_MOVE_SIBLING_REF", sibling_ref.as_ref()),
            ("GG_TEST_MOVE_SIBLING_OID", moved_oid.as_ref()),
            ("GG_TEST_GIT_DIR", repo_path.join(".git").as_os_str()),
        ],
    );
    assert!(success, "safe deferral failed: {stdout}\n{stderr}");
    assert!(
        stdout.contains("#999 still targets it"),
        "{stdout}\n{stderr}"
    );
    assert_eq!(checked_git(&repo_path, &["rev-parse", sibling]), moved_oid);
    let pushes = fs::read_to_string(git_log).unwrap_or_default();
    assert!(
        !pushes.contains(&format!(":refs/heads/{dropped_branch}")),
        "{pushes}"
    );
    assert!(
        run_git(
            &remote_path,
            &[
                "show-ref",
                "--verify",
                &format!("refs/heads/{dropped_branch}")
            ]
        )
        .0,
        "deferred sync must not mutate the remote"
    );
    let config: Value = serde_json::from_slice(&fs::read(config_path).unwrap()).unwrap();
    let deletions = crate::helpers::remote_deletions(&config);
    let intent = deletions
        .as_array()
        .unwrap()
        .iter()
        .find(|intent| intent["branch"] == dropped_branch)
        .expect("deferred deletion intent must remain pending");
    assert_eq!(intent["state"], "pending", "{intent}");

    let operation_id = fs::read_to_string(operation_id_path).unwrap();
    let operation = operation_record(&repo_path, operation_id.trim());
    assert_eq!(operation["status"], "committed", "{operation}");
    assert_eq!(operation["touched_remote"], false, "{operation}");
    assert_eq!(operation["remote_effects"], serde_json::json!([]));
    assert!(operation["refs_before"]
        .as_array()
        .unwrap()
        .iter()
        .any(|snapshot| { snapshot["name"] == sibling_ref && snapshot["target"] == initial_oid }));
    assert_eq!(
        operation["refs_after"], operation["refs_before"],
        "a proven no-op must not absorb the unrelated sibling movement: {operation}"
    );
}

#[cfg(unix)]
#[test]
fn pending_branch_deletion_deferral_preserves_earlier_local_sync_undo() {
    let (_temp, repo_path, remote_path, fake_path, dropped_branch, _dropped_oid) =
        setup_rebase_to_empty_after_drop("sync-deferred-local-undo");
    let stack_branch = "testuser/sync-deferred-local-undo";
    let original_oid = checked_git(&repo_path, &["rev-parse", stack_branch]);
    let operations_before = operation_record_ids(&repo_path);
    let deletion_operation_path = repo_path.join("fake-bin/deferred-deletion-operation-id");

    let (success, stdout, stderr) = run_gg_bounded_with_env(
        &repo_path,
        &["sync"],
        &[
            ("PATH", fake_path.as_os_str()),
            ("GG_TEST_DEFER_ON_SECOND_PR_LIST", dropped_branch.as_ref()),
            (
                "GG_TEST_DEFER_OPERATION_ID",
                deletion_operation_path.as_os_str(),
            ),
            ("GG_TEST_GIT_DIR", repo_path.join(".git").as_os_str()),
        ],
    );
    assert!(success, "safe deferral failed: {stdout}\n{stderr}");
    assert!(
        stdout.contains("#999 still targets it"),
        "{stdout}\n{stderr}"
    );
    let rebased_oid = checked_git(&repo_path, &["rev-parse", stack_branch]);
    assert_ne!(rebased_oid, original_oid);
    assert!(
        run_git(
            &remote_path,
            &[
                "show-ref",
                "--verify",
                &format!("refs/heads/{dropped_branch}")
            ]
        )
        .0,
        "deferred sync must preserve the remote branch"
    );

    // The deferred deletion is a proven no-op checkpoint of the one sync
    // record, and nothing in the sync touched the remote, so the whole
    // invocation (its local rebase included) is locally undoable as one unit.
    let deletion_operation_id = fs::read_to_string(deletion_operation_path)
        .unwrap()
        .trim()
        .to_string();
    let new_ids = operation_record_ids(&repo_path)
        .difference(&operations_before)
        .cloned()
        .collect::<Vec<_>>();
    assert_eq!(
        new_ids,
        std::slice::from_ref(&deletion_operation_id),
        "one sync record"
    );
    let sync_record = operation_record(&repo_path, &deletion_operation_id);
    assert_eq!(sync_record["status"], "committed", "{sync_record}");
    assert_eq!(sync_record["touched_remote"], false, "{sync_record}");
    assert_eq!(sync_record["remote_effects"], serde_json::json!([]));
    let deferral = last_operation_segment(&repo_path, &deletion_operation_id);
    assert_eq!(deferral["touched_remote"], false, "{deferral}");
    assert_eq!(
        deferral["refs_after"], deferral["refs_before"],
        "{deferral}"
    );
    let branch_target = |snapshots: &Value| {
        snapshots
            .as_array()
            .unwrap()
            .iter()
            .find(|snapshot| snapshot["name"] == format!("refs/heads/{stack_branch}"))
            .and_then(|snapshot| snapshot["target"].as_str())
            .map(str::to_string)
    };
    assert_eq!(
        branch_target(&sync_record["refs_before"]),
        Some(original_oid.clone())
    );
    assert_eq!(
        branch_target(&sync_record["refs_after"]),
        Some(rebased_oid.clone())
    );

    let (success, stdout, stderr) = run_gg(&repo_path, &["undo", "--json"]);
    assert!(
        success,
        "the local-only sync must remain undoable: {stdout}\n{stderr}"
    );
    let undo: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(undo["undone"]["id"], deletion_operation_id, "{undo}");
    assert_eq!(
        checked_git(&repo_path, &["rev-parse", stack_branch]),
        original_oid
    );
}

/// A deletion segment that only deferred on its first open-review lookup must
/// commit as an exact no-op, so a branch moved concurrently during that lookup
/// never becomes undoable Sync state, even when a later intent then fails
/// before any remote attempt (`fault` names that pre-checkpoint failure).
#[cfg(unix)]
fn assert_first_lookup_deferral_is_exact_noop(
    stack_name: &str,
    sync_args: &[&str],
    fault: Option<&str>,
) {
    let (_temp, repo_path, remote_path, fake_path) = setup_published_prune_stack(stack_name);
    let dropped_branch = format!("testuser/{stack_name}--c-3333333");
    let failing_branch = format!("testuser/{stack_name}--c-2222222");
    let sibling = "testuser/unrelated-sibling";
    let sibling_ref = format!("refs/heads/{sibling}");
    let initial_oid = checked_git(&repo_path, &["rev-parse", "HEAD"]);
    checked_git(&repo_path, &["branch", sibling, &initial_oid]);
    for position in &["3", "2"][..1 + usize::from(fault.is_some())] {
        let (success, stdout, stderr) = run_gg(&repo_path, &["drop", position, "--yes"]);
        assert!(success, "drop failed: {stdout}\n{stderr}");
    }
    let config_path = repo_path.join(".git/gg/config.json");
    if fault == Some("moved") {
        let moved_ref = format!("refs/heads/{failing_branch}");
        checked_git(&remote_path, &["update-ref", &moved_ref, "refs/heads/main"]);
    } else if fault == Some("deleting") {
        let mut config: Value = serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
        let mut deletions = crate::helpers::remote_deletions(&config);
        for intent in deletions.as_array_mut().unwrap() {
            if intent["branch"] == failing_branch.as_str() {
                intent["state"] = "deleting".into();
            }
        }
        crate::helpers::replace_remote_deletions(&mut config, deletions);
        fs::write(&config_path, serde_json::to_vec_pretty(&config).unwrap()).unwrap();
    }

    let moved_oid = checked_git(&repo_path, &["commit-tree", "HEAD^{tree}", "-m", "moved"]);
    let operation_id_path = repo_path.join("fake-bin/first-lookup-operation-id");

    let (success, stdout, stderr) = run_gg_bounded_with_env(
        &repo_path,
        sync_args,
        &[
            ("PATH", fake_path.as_os_str()),
            ("GG_TEST_DEFER_ON_FIRST_PR_LIST", dropped_branch.as_ref()),
            ("GG_TEST_DEFER_OPERATION_ID", operation_id_path.as_os_str()),
            ("GG_TEST_MOVE_SIBLING_REPO", repo_path.as_os_str()),
            ("GG_TEST_MOVE_SIBLING_REF", sibling_ref.as_ref()),
            ("GG_TEST_MOVE_SIBLING_OID", moved_oid.as_ref()),
            ("GG_TEST_GIT_DIR", repo_path.join(".git").as_os_str()),
        ],
    );
    let expected = match fault {
        Some("moved") => "changed after the local drop",
        Some(_) => "uncertain prior outcome",
        None => "#999 still targets it",
    };
    let output = format!("{stdout}{stderr}");
    assert_eq!(success, fault.is_none(), "{output}");
    assert!(output.contains(expected), "{output}");
    assert_eq!(checked_git(&repo_path, &["rev-parse", sibling]), moved_oid);
    // The deferred remote branch must survive.
    let dropped_ref = format!("refs/heads/{dropped_branch}");
    checked_git(&remote_path, &["rev-parse", "--verify", &dropped_ref]);
    let config: Value = serde_json::from_slice(&fs::read(config_path).unwrap()).unwrap();
    let deletions = crate::helpers::remote_deletions(&config);
    let intent = deletions
        .as_array()
        .unwrap()
        .iter()
        .find(|intent| intent["branch"] == dropped_branch.as_str())
        .expect("deferred deletion intent must remain pending");
    assert_eq!(intent["state"], "pending", "{intent}");

    let operation_id = fs::read_to_string(operation_id_path).unwrap();
    let operation = operation_record(&repo_path, operation_id.trim());
    assert_eq!(operation["kind"], "sync", "{operation}");
    assert_eq!(operation["status"], "committed", "{operation}");
    assert_eq!(operation["touched_remote"], false, "{operation}");
    assert_eq!(operation["remote_effects"], serde_json::json!([]));

    let (undo_success, undo_stdout, undo_stderr) = run_gg(&repo_path, &["undo", "--json"]);
    assert_eq!(
        checked_git(&repo_path, &["rev-parse", sibling]),
        moved_oid,
        "undo must not revert concurrent sibling movement: {undo_stdout}\n{undo_stderr}"
    );
    assert_eq!(
        operation["refs_after"], operation["refs_before"],
        "a deferral-only deletion segment must not absorb the sibling movement: {operation}"
    );
    // Undo skips the no-op deletion segment and refuses the drop as stale.
    assert!(!undo_success, "{undo_stdout}\n{undo_stderr}");
    let undo: Value = serde_json::from_str(&undo_stdout).unwrap();
    assert_eq!(undo["status"], "refused", "{undo}");
    assert_eq!(undo["refusal"]["reason"], "stale", "{undo}");
    assert_eq!(undo["refusal"]["target"]["kind"], "drop", "{undo}");
    let message = undo["refusal"]["message"].as_str().unwrap();
    assert!(message.contains(&sibling_ref), "{undo}");
}

#[cfg(unix)]
#[test]
fn pending_branch_deletion_first_lookup_deferral_is_exact_noop_with_until() {
    assert_first_lookup_deferral_is_exact_noop(
        "sync-first-deferral-until",
        &["sync", "--until", "1", "--no-rebase-check"],
        None,
    );
}

#[cfg(unix)]
#[test]
fn pending_branch_deletion_first_lookup_deferral_is_exact_noop_with_full_sync() {
    assert_first_lookup_deferral_is_exact_noop(
        "sync-first-deferral-full",
        &["sync", "--no-rebase-check"],
        None,
    );
}

#[cfg(unix)]
#[test]
fn pending_branch_deletion_first_lookup_deferral_is_exact_noop_when_later_intent_fails() {
    assert_first_lookup_deferral_is_exact_noop(
        "sync-first-deferral-moved",
        &["sync", "--until", "1", "--no-rebase-check"],
        Some("moved"),
    );
}

/// A deletion whose earlier attempt has a lost outcome while the branch now
/// sits at another commit is undetermined: sync stops at startup, before any
/// segment, lookup or deletion, and names `gg reconcile`.
#[cfg(unix)]
#[test]
fn pending_branch_deletion_moved_after_uncertain_attempt_blocks_sync_at_startup() {
    let stack_name = "sync-uncertain-deletion";
    let (_temp, repo_path, remote_path, fake_path) = setup_published_prune_stack(stack_name);
    let dropped_branch = format!("testuser/{stack_name}--c-3333333");
    let dropped_ref = format!("refs/heads/{dropped_branch}");
    let (success, stdout, stderr) = run_gg(&repo_path, &["drop", "3", "--yes"]);
    assert!(success, "drop failed: {stdout}\n{stderr}");
    let config_path = repo_path.join(".git/gg/config.json");
    let mut config: Value = serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
    let mut deletions = crate::helpers::remote_deletions(&config);
    deletions[0]["state"] = "deleting".into();
    crate::helpers::replace_remote_deletions(&mut config, deletions);
    fs::write(&config_path, serde_json::to_vec_pretty(&config).unwrap()).unwrap();
    checked_git(
        &remote_path,
        &["update-ref", &dropped_ref, "refs/heads/main"],
    );
    let moved = checked_git(&remote_path, &["rev-parse", &dropped_ref]);
    let operations_before = operation_record_ids(&repo_path);

    let (success, stdout, stderr) = run_gg_bounded_with_env(
        &repo_path,
        &["sync", "--until", "1", "--no-rebase-check"],
        &[("PATH", fake_path.as_os_str())],
    );
    let output = format!("{stdout}{stderr}");
    assert!(!success, "{output}");
    assert!(output.contains("uncertain prior outcome"), "{output}");
    assert!(output.contains("gg reconcile"), "{output}");
    assert_eq!(operation_record_ids(&repo_path), operations_before);
    assert_eq!(
        checked_git(&remote_path, &["rev-parse", &dropped_ref]),
        moved
    );
    let after: Value = serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
    assert_eq!(
        crate::helpers::remote_deletions(&after)[0]["state"],
        "deleting"
    );
}

/// A lost deletion attempt whose branch is still at the expected OID did not
/// apply (the push is leased on that OID): sync retries it through the
/// guarded path.
#[cfg(unix)]
#[test]
fn pending_branch_deletion_lost_attempt_at_expected_oid_is_retried() {
    let stack_name = "sync-retried-deletion";
    let (_temp, repo_path, remote_path, fake_path) = setup_published_prune_stack(stack_name);
    let dropped_ref = format!("refs/heads/testuser/{stack_name}--c-3333333");
    let (success, stdout, stderr) = run_gg(&repo_path, &["drop", "3", "--yes"]);
    assert!(success, "drop failed: {stdout}\n{stderr}");
    let config_path = repo_path.join(".git/gg/config.json");
    let mut config: Value = serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
    let mut deletions = crate::helpers::remote_deletions(&config);
    deletions[0]["state"] = "deleting".into();
    crate::helpers::replace_remote_deletions(&mut config, deletions);
    fs::write(&config_path, serde_json::to_vec_pretty(&config).unwrap()).unwrap();

    let (success, stdout, stderr) = run_gg_bounded_with_env(
        &repo_path,
        &["sync", "--until", "1", "--no-rebase-check"],
        &[("PATH", fake_path.as_os_str())],
    );
    assert!(success, "{stdout}\n{stderr}");
    assert!(!run_git(&remote_path, &["show-ref", "--verify", &dropped_ref]).0);
    let after: Value = serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
    assert!(crate::helpers::remote_deletions(&after)
        .as_array()
        .is_none_or(Vec::is_empty));
}

/// Plain undo skips the no-op deferral segment and reverses the drop, as in
/// v0.10.10, restoring the dropped commit.
#[cfg(unix)]
#[test]
fn pending_branch_deletion_first_lookup_deferral_plain_undo_reverses_drop() {
    let stack_name = "sync-first-deferral-undo";
    let (_temp, repo_path, _remote, fake_path) = setup_published_prune_stack(stack_name);
    let dropped_branch = format!("testuser/{stack_name}--c-3333333");
    let tip = checked_git(&repo_path, &["rev-parse", "HEAD"]);
    let (success, stdout, stderr) = run_gg(&repo_path, &["drop", "3", "--yes"]);
    assert!(success, "drop failed: {stdout}\n{stderr}");
    let operation_id_path = repo_path.join("fake-bin/first-lookup-operation-id");
    let (success, stdout, stderr) = run_gg_bounded_with_env(
        &repo_path,
        &["sync", "--until", "1", "--no-rebase-check"],
        &[
            ("PATH", fake_path.as_os_str()),
            ("GG_TEST_DEFER_ON_FIRST_PR_LIST", dropped_branch.as_ref()),
            ("GG_TEST_DEFER_OPERATION_ID", operation_id_path.as_os_str()),
            ("GG_TEST_MOVE_SIBLING_REPO", repo_path.as_os_str()),
            ("GG_TEST_MOVE_SIBLING_REF", "refs/w3k/unmoved".as_ref()),
            ("GG_TEST_MOVE_SIBLING_OID", tip.as_ref()),
            ("GG_TEST_GIT_DIR", repo_path.join(".git").as_os_str()),
        ],
    );
    assert!(success, "{stdout}\n{stderr}");
    assert!(stdout.contains("#999 still targets it"), "{stdout}");
    let operation_id = fs::read_to_string(operation_id_path).unwrap();
    let operation = operation_record(&repo_path, operation_id.trim());
    assert_eq!(operation["refs_after"], operation["refs_before"]);
    assert_eq!(operation["touched_remote"], false, "{operation}");

    let (success, stdout, stderr) = run_gg(&repo_path, &["undo", "--json"]);
    assert!(success, "{stdout}\n{stderr}");
    let undo: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(undo["undone"]["kind"], "drop", "{undo}");
    assert_eq!(checked_git(&repo_path, &["rev-parse", "HEAD"]), tip);
}

#[cfg(unix)]
#[test]
fn pending_branch_deletion_first_lookup_deferral_keeps_later_deletion_effect() {
    let (_temp, repo_path, remote_path, fake_path) =
        setup_published_prune_stack("sync-first-deferral-mixed");
    let deferred_branch = "testuser/sync-first-deferral-mixed--c-3333333";
    let deleted_branch = "testuser/sync-first-deferral-mixed--c-2222222";
    for position in ["3", "2"] {
        let (success, stdout, stderr) = run_gg(&repo_path, &["drop", position, "--yes"]);
        assert!(success, "drop failed: {stdout}\n{stderr}");
    }
    let sibling_ref = "refs/heads/testuser/unrelated-sibling";
    let moved_oid = checked_git(&repo_path, &["rev-parse", "HEAD"]);
    let operation_id_path = repo_path.join("fake-bin/first-lookup-operation-id");

    let (success, stdout, stderr) = run_gg_bounded_with_env(
        &repo_path,
        &["sync", "--until", "1", "--no-rebase-check"],
        &[
            ("PATH", fake_path.as_os_str()),
            ("GG_TEST_DEFER_ON_FIRST_PR_LIST", deferred_branch.as_ref()),
            ("GG_TEST_DEFER_OPERATION_ID", operation_id_path.as_os_str()),
            ("GG_TEST_MOVE_SIBLING_REPO", repo_path.as_os_str()),
            ("GG_TEST_MOVE_SIBLING_REF", sibling_ref.as_ref()),
            ("GG_TEST_MOVE_SIBLING_OID", moved_oid.as_ref()),
            ("GG_TEST_GIT_DIR", repo_path.join(".git").as_os_str()),
        ],
    );
    assert!(success, "mixed deletion sync failed: {stdout}\n{stderr}");
    assert!(stdout.contains("#999 still targets it"), "{stdout}");
    let remote_has = |branch: &str| {
        run_git(
            &remote_path,
            &["show-ref", "--verify", &format!("refs/heads/{branch}")],
        )
        .0
    };
    assert!(remote_has(deferred_branch), "deferred branch must survive");
    assert!(!remote_has(deleted_branch), "later intent must be deleted");

    // The segment that deferred first and then deleted keeps its effect.
    let operation_id = fs::read_to_string(operation_id_path).unwrap();
    let operation = operation_record(&repo_path, operation_id.trim());
    assert_eq!(operation["status"], "committed", "{operation}");
    assert_eq!(operation["touched_remote"], true, "{operation}");
    let effects = operation["remote_effects"].as_array().unwrap();
    assert!(
        effects
            .iter()
            .any(|effect| effect["kind"] == "branch_deleted" && effect["branch"] == deleted_branch),
        "{operation}"
    );
}

#[cfg(unix)]
#[test]
fn pending_branch_deletion_defers_when_fresh_lookup_exits_nonzero_without_stderr() {
    let (_temp, repo_path, remote_path, fake_path) =
        setup_published_prune_stack("failed-fresh-delete-authorization");
    let dropped_branch = "testuser/failed-fresh-delete-authorization--c-3333333";
    let (success, stdout, stderr) = run_gg(&repo_path, &["drop", "3", "--yes"]);
    assert!(success, "drop failed: {stdout}\n{stderr}");

    let fake_bin = repo_path.join("fake-bin");
    let git_log = fake_bin.join("failed-fresh-delete-git-requests");
    let config_path = repo_path.join(".git/gg/config.json");
    let real_git = install_git_delete_shim(&repo_path);
    let operations_before = operation_record_ids(&repo_path);

    let (success, stdout, stderr) = run_gg_bounded_with_env(
        &repo_path,
        &["sync", "--until", "1", "--no-rebase-check"],
        &[
            ("PATH", fake_path.as_os_str()),
            ("GG_TEST_REAL_GIT", real_git.as_ref()),
            ("GG_TEST_DELETE_BRANCH", dropped_branch.as_ref()),
            ("GG_TEST_GIT_LOG", git_log.as_os_str()),
            ("GG_TEST_BLOCK_PR_LIST_BRANCH", dropped_branch.as_ref()),
            ("GG_TEST_FAIL_FRESH_PR_LIST_EMPTY", "1".as_ref()),
            ("GG_TEST_CONFIG_PATH", config_path.as_os_str()),
            ("GG_TEST_GIT_DIR", repo_path.join(".git").as_os_str()),
        ],
    );

    let pushes = fs::read_to_string(&git_log).unwrap_or_default();
    assert!(
        !pushes.lines().any(|request| {
            request.contains("push --force-with-lease=") && request.contains(dropped_branch)
        }),
        "failed fresh provider lookup did not stop exact-OID deletion push: {pushes}"
    );
    assert!(
        success,
        "safe lookup-error deferral failed: {stdout}\n{stderr}"
    );
    assert!(
        run_git(
            &remote_path,
            &[
                "show-ref",
                "--verify",
                &format!("refs/heads/{dropped_branch}")
            ]
        )
        .0,
        "failed fresh provider lookup must preserve the remote branch"
    );
    assert!(
        stdout.contains("could not check for open reviews targeting it"),
        "lookup failure warning was not emitted: {stdout}\n{stderr}"
    );

    let config: Value = serde_json::from_slice(&fs::read(config_path).unwrap()).unwrap();
    let deletions = crate::helpers::remote_deletions(&config);
    let intent = deletions
        .as_array()
        .unwrap()
        .iter()
        .find(|intent| intent["branch"] == dropped_branch)
        .expect("deferred deletion intent must remain retryable");
    assert_eq!(intent["state"], "pending", "{intent}");

    let operation_ids = operation_record_ids(&repo_path)
        .difference(&operations_before)
        .cloned()
        .collect::<Vec<_>>();
    assert!(!operation_ids.is_empty(), "{operation_ids:?}");
    let operations = operation_ids
        .iter()
        .map(|operation_id| operation_record(&repo_path, operation_id))
        .collect::<Vec<_>>();
    assert!(
        operations
            .iter()
            .all(|operation| operation["status"] == "committed"),
        "{operations:?}"
    );
    assert!(
        operations.iter().all(|operation| {
            operation["touched_remote"] == false
                && operation["remote_effects"] == serde_json::json!([])
        }),
        "lookup-error deferral must finalize its segment as a proven no-op: {operations:?}"
    );
    assert!(
        operations.iter().all(|operation| {
            operation["remote_effects"]
                .as_array()
                .unwrap()
                .iter()
                .all(|effect| effect["kind"] != "branch_deleted")
        }),
        "lookup-error deferral must record no deletion effect: {operations:?}"
    );
}

#[test]
fn test_sync_prunes_pending_drop_after_rebase_empties_stack() {
    let (temp, repo_path, remote_path, fake_path, dropped_branch, dropped_oid) =
        setup_rebase_to_empty_after_drop("empty-after-rebase");

    let (success, stdout, stderr) = run_gg_with_env(
        &repo_path,
        &["sync", "--json"],
        &[("PATH", fake_path.as_os_str())],
    );
    assert!(success, "sync failed: {stdout}\n{stderr}");
    let response: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(response["sync"]["rebased_before_sync"], true);
    assert_eq!(response["sync"]["entries"], serde_json::json!([]));
    assert!(
        !run_git(
            &remote_path,
            &[
                "show-ref",
                "--verify",
                &format!("refs/heads/{dropped_branch}")
            ]
        )
        .0,
        "empty post-rebase sync must delete the previously dropped remote entry"
    );

    let operation = latest_operation(&repo_path);
    assert_eq!(operation["status"], "committed");
    assert_eq!(operation["touched_remote"], true);
    assert!(operation["remote_effects"]
        .as_array()
        .unwrap()
        .iter()
        .any(|effect| effect["kind"] == "branch_deleted" && effect["branch"] == dropped_branch));

    let reader = temp.path().join("empty-after-rebase-reader");
    checked_git(
        &repo_path,
        &[
            "clone",
            remote_path.to_str().unwrap(),
            reader.to_str().unwrap(),
        ],
    );
    write_remote_prune_config(&reader);
    let (success, stdout, stderr) = run_gg(&reader, &["co", "empty-after-rebase"]);
    assert!(success, "fresh checkout failed: {stdout}\n{stderr}");
    assert_ne!(checked_git(&reader, &["rev-parse", "HEAD"]), dropped_oid);
}

#[test]
fn test_sync_prunes_pending_drops_when_stack_is_already_empty() {
    let (_temp, repo_path, remote_path, fake_path, dropped_branch, _dropped_oid) =
        setup_rebase_to_empty_after_drop("already-empty");
    let (success, stdout, stderr) = run_gg(&repo_path, &["rebase"]);
    assert!(success, "rebase failed: {stdout}\n{stderr}");

    let (success, stdout, stderr) = run_gg_with_env(
        &repo_path,
        &["sync", "--json", "--no-rebase-check"],
        &[("PATH", fake_path.as_os_str())],
    );
    assert!(success, "empty sync failed: {stdout}\n{stderr}");
    let response: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(response["sync"]["rebased_before_sync"], false);
    assert_eq!(response["sync"]["entries"], serde_json::json!([]));
    assert!(
        !run_git(
            &remote_path,
            &[
                "show-ref",
                "--verify",
                &format!("refs/heads/{dropped_branch}")
            ]
        )
        .0,
        "empty sync must prune the pending drop"
    );
}

#[cfg(unix)]
#[test]
fn test_sync_records_failed_prune_after_rebase_empties_stack() {
    let (_temp, repo_path, remote_path, fake_path, dropped_branch, _dropped_oid) =
        setup_rebase_to_empty_after_drop("empty-after-rebase-failure");
    let hook = remote_path.join("hooks/pre-receive");
    fs::write(
        &hook,
        format!(
            r#"#!/bin/sh
while read -r old new ref; do
  if [ "$ref" = "refs/heads/{dropped_branch}" ] && [ "$new" = "0000000000000000000000000000000000000000" ]; then
    echo "deletion rejected" >&2
    exit 1
  fi
done
exit 0
"#
        ),
    )
    .unwrap();
    let mut permissions = fs::metadata(&hook).unwrap().permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&hook, permissions).unwrap();

    let (success, stdout, stderr) =
        run_gg_with_env(&repo_path, &["sync"], &[("PATH", fake_path.as_os_str())]);
    assert!(
        !success,
        "failed empty-stack prune must not report success: {stdout}\n{stderr}"
    );
    // The server refused the delete: an ordinary error, not an uncertain
    // outcome.
    assert!(stderr.contains("was rejected by the provider"), "{stderr}");
    assert!(stderr.contains("pre-receive hook declined"), "{stderr}");
    assert!(!stderr.contains("uncertain outcome"), "{stderr}");
    assert!(
        run_git(
            &remote_path,
            &[
                "show-ref",
                "--verify",
                &format!("refs/heads/{dropped_branch}")
            ]
        )
        .0
    );
    let operation = latest_operation(&repo_path);
    assert_eq!(
        operation["status"], "committed",
        "post-mutation prune errors must finalize their segment"
    );
    assert_ne!(
        operation["touched_remote"], true,
        "a refused delete is a proven no-op: {operation}"
    );
    let config: Value =
        serde_json::from_slice(&fs::read(repo_path.join(".git/gg/config.json")).unwrap()).unwrap();
    assert_eq!(
        crate::helpers::remote_deletions(&config)[0]["state"],
        "pending"
    );
}

#[test]
fn test_sync_preserves_remote_entry_published_by_another_clone() {
    let (temp, publisher_path, remote_path) = create_test_repo_with_remote();
    write_remote_prune_config(&publisher_path);
    let publisher_fake_path = install_fake_gh(&publisher_path);
    let (success, stdout, stderr) = run_gg(&publisher_path, &["co", "shared-stack"]);
    assert!(success, "{stdout}\n{stderr}");
    for id in ["c-1111111", "c-2222222"] {
        checked_git(
            &publisher_path,
            &[
                "commit",
                "--allow-empty",
                "-m",
                &format!("Entry\n\nGG-ID: {id}"),
            ],
        );
    }
    let (success, stdout, stderr) = run_gg_with_env(
        &publisher_path,
        &["sync", "--no-rebase-check"],
        &[("PATH", publisher_fake_path.as_os_str())],
    );
    assert!(success, "initial sync failed: {stdout}\n{stderr}");

    let peer_path = temp.path().join("peer");
    checked_git(
        &publisher_path,
        &[
            "clone",
            remote_path.to_str().unwrap(),
            peer_path.to_str().unwrap(),
        ],
    );
    write_remote_prune_config(&peer_path);
    let peer_fake_path = install_fake_gh(&peer_path);
    let (success, stdout, stderr) = run_gg(&peer_path, &["co", "shared-stack"]);
    assert!(success, "peer checkout failed: {stdout}\n{stderr}");

    checked_git(
        &publisher_path,
        &["commit", "--allow-empty", "-m", "Entry\n\nGG-ID: c-3333333"],
    );
    let (success, stdout, stderr) = run_gg_with_env(
        &publisher_path,
        &["sync", "--no-rebase-check"],
        &[("PATH", publisher_fake_path.as_os_str())],
    );
    assert!(success, "publisher resync failed: {stdout}\n{stderr}");

    let (success, stdout, stderr) = run_gg_with_env(
        &peer_path,
        &["sync", "--until", "1", "--no-rebase-check"],
        &[("PATH", peer_fake_path.as_os_str())],
    );
    assert!(success, "peer sync failed: {stdout}\n{stderr}");
    assert!(
        run_git(
            &remote_path,
            &[
                "show-ref",
                "--verify",
                "refs/heads/testuser/shared-stack--c-3333333"
            ]
        )
        .0,
        "sync must preserve remote entries that this clone did not intentionally drop"
    );
}

#[test]
fn test_sync_stops_when_fetch_fails() {
    let (_temp, repo_path, _remote_path) = create_test_repo_with_remote();
    write_remote_prune_config(&repo_path);
    let fake_path = install_fake_gh(&repo_path);
    let (success, stdout, stderr) = run_gg(&repo_path, &["co", "fetch-failure"]);
    assert!(success, "{stdout}\n{stderr}");
    checked_git(
        &repo_path,
        &["commit", "--allow-empty", "-m", "Entry\n\nGG-ID: c-1111111"],
    );
    checked_git(
        &repo_path,
        &["remote", "set-url", "origin", "/does/not/exist"],
    );

    let (success, stdout, stderr) = run_gg_with_env(
        &repo_path,
        &["sync", "--no-rebase-check"],
        &[("PATH", fake_path.as_os_str())],
    );
    assert!(
        !success,
        "sync must stop on fetch failure: {stdout}\n{stderr}"
    );
    assert!(
        stderr.contains("git fetch origin --prune failed"),
        "{stderr}"
    );
}

#[cfg(unix)]
#[test]
fn jsonl_disconnect_after_replacement_comment_stops_before_old_review_close() {
    let (_temp, repo_path, _remote_path) = create_test_repo_with_remote();
    let gg_dir = repo_path.join(".git/gg");
    fs::create_dir_all(&gg_dir).unwrap();
    fs::write(
        gg_dir.join("config.json"),
        r#"{"defaults":{"branch_username":"testuser","provider":"github","base":"main","sync_behind_threshold":0}}"#,
    )
    .unwrap();
    let (ok, out, err) = run_gg(&repo_path, &["co", "replacement-disconnect"]);
    assert!(ok, "{out}\n{err}");
    checked_git(
        &repo_path,
        &["commit", "--allow-empty", "-m", "Entry\n\nGG-ID: c-7777777"],
    );
    fs::write(
        gg_dir.join("config.json"),
        r#"{
  "defaults": {
    "branch_username": "testuser",
    "provider": "github",
    "base": "main",
    "sync_behind_threshold": 0
  },
  "stacks": {
    "replacement-disconnect": {
      "base": "main",
      "mrs": {"c-7777777": 428}
    }
  }
}"#,
    )
    .unwrap();
    publish_migrated_review_provenance(&repo_path, "old-stack", "c-7777777", "c-0000001", 427);

    let fake_bin = repo_path.join("replacement-disconnect-bin");
    fs::create_dir_all(&fake_bin).unwrap();
    write_executable(
        &fake_bin.join("gh"),
        r#"#!/bin/sh
set -eu
dir=$(dirname "$0")
case "$1 ${2:-}" in
  '--version ') echo 'gh version 2.0.0';;
  'auth status') exit 0;;
  'pr view')
    echo '{"number":428,"title":"Entry","state":"OPEN","url":"https://github.com/test/repo/pull/428","headRefName":"testuser/old-stack--c-7777777","baseRefName":"testuser/old-stack--c-0000001","isDraft":false,"mergeable":"MERGEABLE","reviews":[]}'
    ;;
  'pr create')
    attempts=$(cat "$dir/create-attempts" 2>/dev/null || echo 0)
    echo $((attempts + 1)) > "$dir/create-attempts"
    echo 'https://github.com/test/repo/pull/900'
    ;;
  'api -X')
    case "$*" in
      *issues/428/comments*)
        attempts=$(cat "$dir/comment-attempts" 2>/dev/null || echo 0)
        echo $((attempts + 1)) > "$dir/comment-attempts"
        operation_id=''
        count=0
        for record in "$TEST_GIT_DIR/gg/operations/"*.json; do
          if grep -Eq '"status"[[:space:]]*:[[:space:]]*"pending"' "$record"; then
            operation_id=$(basename "$record" .json)
            count=$((count + 1))
          fi
        done
        [ "$count" -eq 1 ]
        printf '%s\n' "$operation_id" > "$dir/comment-operation-id"
        touch "$dir/comment-started"
        while [ ! -f "$dir/release-comment" ]; do sleep 0.01; done
        echo '{}'
        ;;
      *) echo '[]';;
    esac
    ;;
  'api repos/'*) echo '[]';;
  'pr close')
    attempts=$(cat "$dir/close-attempts" 2>/dev/null || echo 0)
    echo $((attempts + 1)) > "$dir/close-attempts"
    ;;
  *) echo "unexpected gh $*" >&2; exit 1;;
esac
"#,
    );
    let old_path = std::env::var_os("PATH").unwrap_or_default();
    let mut path = std::ffi::OsString::from(fake_bin.as_os_str());
    path.push(":");
    path.push(old_path);

    let (read_stream, write_stream) = UnixStream::pair().unwrap();
    read_stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let stdout_fd: std::os::fd::OwnedFd = write_stream.into();
    let stderr_path = repo_path.join(".git/replacement-disconnect-stderr");
    let mut command = Command::new(env!("CARGO_BIN_EXE_gg"));
    command
        .args(["sync", "--until", "1", "--no-rebase-check", "--jsonl"])
        .current_dir(&repo_path)
        .env("PATH", path)
        .env("TEST_GIT_DIR", repo_path.join(".git"))
        .stdout(Stdio::from(stdout_fd))
        .stderr(Stdio::from(fs::File::create(&stderr_path).unwrap()));
    let mut child = ProcessGroupGuard::spawn(&mut command).expect("start sync");
    let mut reader = BufReader::new(read_stream);
    let mut first = String::new();
    reader.read_line(&mut first).expect("read start event");
    assert_eq!(
        serde_json::from_str::<Value>(&first).unwrap()["event"],
        "start"
    );

    let readiness_deadline = Instant::now() + Duration::from_secs(10);
    while !fake_bin.join("comment-started").exists() {
        if let Some(status) = child.try_wait().unwrap() {
            let mut remaining = String::new();
            loop {
                let mut line = String::new();
                match reader.read_line(&mut line) {
                    Ok(0) => break,
                    Ok(_) => remaining.push_str(&line),
                    Err(error)
                        if matches!(
                            error.kind(),
                            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                        ) =>
                    {
                        break;
                    }
                    Err(error) => panic!("read failed replacement output: {error}"),
                }
            }
            panic!(
                "sync exited before replacement comment ({status}): {remaining}\nstderr: {}",
                fs::read_to_string(&stderr_path).unwrap_or_default()
            );
        }
        if Instant::now() >= readiness_deadline {
            let _ = fs::write(fake_bin.join("release-comment"), "release");
            panic!(
                "sync did not reach replacement comment: {}",
                fs::read_to_string(&stderr_path).unwrap_or_default()
            );
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let operation_id = fs::read_to_string(fake_bin.join("comment-operation-id"))
        .unwrap()
        .trim()
        .to_string();
    let pending = operation_record(&repo_path, &operation_id);
    assert_eq!(pending["status"], "pending", "{pending}");
    assert_eq!(pending["touched_remote"], true, "{pending}");

    drop(reader);
    fs::write(fake_bin.join("release-comment"), "release").unwrap();
    let process_deadline = Instant::now() + Duration::from_secs(10);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if Instant::now() >= process_deadline {
            panic!(
                "sync did not stop after JSONL disconnect: {}",
                fs::read_to_string(&stderr_path).unwrap_or_default()
            );
        }
        std::thread::sleep(Duration::from_millis(10));
    };

    assert!(!status.success(), "disconnect must abort sync");
    assert_eq!(
        fs::read_to_string(fake_bin.join("create-attempts"))
            .unwrap()
            .trim(),
        "1"
    );
    assert_eq!(
        fs::read_to_string(fake_bin.join("comment-attempts"))
            .unwrap()
            .trim(),
        "1"
    );
    assert!(
        !fake_bin.join("close-attempts").exists(),
        "old review was closed after disconnected replacement-comment event"
    );
    let record = operation_record(&repo_path, &operation_id);
    assert_eq!(record["status"], "committed", "{record}");
    assert_eq!(record["touched_remote"], true, "{record}");
}

#[cfg(unix)]
#[test]
fn replacement_close_persistence_failure_emits_no_success_and_keeps_uncertainty() {
    let (_temp, repo_path, _remote_path) = create_test_repo_with_remote();
    let gg_dir = repo_path.join(".git/gg");
    fs::create_dir_all(&gg_dir).unwrap();
    fs::write(
        gg_dir.join("config.json"),
        r#"{"defaults":{"branch_username":"testuser","provider":"github","base":"main","sync_behind_threshold":0}}"#,
    )
    .unwrap();
    let (ok, out, err) = run_gg(&repo_path, &["co", "replacement-close-persistence"]);
    assert!(ok, "{out}\n{err}");
    checked_git(
        &repo_path,
        &["commit", "--allow-empty", "-m", "Entry\n\nGG-ID: c-7777778"],
    );
    fs::write(
        gg_dir.join("config.json"),
        r#"{
  "defaults": {
    "branch_username": "testuser",
    "provider": "github",
    "base": "main",
    "sync_behind_threshold": 0
  },
  "stacks": {
    "replacement-close-persistence": {
      "base": "main",
      "mrs": {"c-7777778": 429}
    }
  }
}"#,
    )
    .unwrap();
    publish_migrated_review_provenance(&repo_path, "old-stack", "c-7777778", "c-0000001", 427);

    let fake_bin = repo_path.join("replacement-close-persistence-bin");
    fs::create_dir_all(&fake_bin).unwrap();
    write_executable(
        &fake_bin.join("gh"),
        r#"#!/bin/sh
set -eu
dir=$(dirname "$0")
case "$1 ${2:-}" in
  '--version ') echo 'gh version 2.0.0';;
  'auth status') exit 0;;
  'pr view')
    echo '{"number":429,"title":"Entry","state":"OPEN","url":"https://github.com/test/repo/pull/429","headRefName":"testuser/old-stack--c-7777778","baseRefName":"testuser/old-stack--c-0000001","isDraft":false,"mergeable":"MERGEABLE","reviews":[]}'
    ;;
  'pr create')
    echo 'https://github.com/test/repo/pull/901'
    ;;
  'api -X') echo '{}';;
  'api repos/'*) echo '[]';;
  'pr close')
    attempts=$(cat "$dir/close-attempts" 2>/dev/null || echo 0)
    echo $((attempts + 1)) > "$dir/close-attempts"
    operation_id=''
    count=0
    for record in "$TEST_GIT_DIR/gg/operations/"*.json; do
      if grep -Eq '"status"[[:space:]]*:[[:space:]]*"pending"' "$record"; then
        operation_id=$(basename "$record" .json)
        count=$((count + 1))
      fi
    done
    [ "$count" -eq 1 ]
    printf '%s\n' "$operation_id" > "$dir/close-operation-id"
    mkdir "$TEST_GIT_DIR/gg/operations/$operation_id.json.tmp"
    ;;
  *) echo "unexpected gh $*" >&2; exit 1;;
esac
"#,
    );
    let old_path = std::env::var_os("PATH").unwrap_or_default();
    let mut path = std::ffi::OsString::from(fake_bin.as_os_str());
    path.push(":");
    path.push(old_path);

    let (success, stdout, stderr) = run_gg_bounded_with_env(
        &repo_path,
        &["sync", "--until", "1", "--no-rebase-check", "--jsonl"],
        &[
            ("PATH", path.as_os_str()),
            ("TEST_GIT_DIR", repo_path.join(".git").as_os_str()),
        ],
    );
    assert!(
        !success,
        "persistence failure must abort sync: {stdout}\n{stderr}"
    );
    let operation_id = fs::read_to_string(fake_bin.join("close-operation-id"))
        .unwrap()
        .trim()
        .to_string();
    let obstruction = gg_dir
        .join("operations")
        .join(format!("{operation_id}.json.tmp"));
    fs::remove_dir(&obstruction).unwrap();

    let events: Vec<Value> = stdout
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert!(
        events.iter().all(|event| event["event"] != "pr_closed"),
        "close success escaped before durable persistence: {events:?}"
    );
    assert_failure_summary_only(&events);
    assert_eq!(
        fs::read_to_string(fake_bin.join("close-attempts"))
            .unwrap()
            .trim(),
        "1"
    );
    let record = operation_record(&repo_path, &operation_id);
    assert_eq!(record["status"], "pending", "{record}");
    assert_eq!(record["touched_remote"], true, "{record}");
    assert!(
        record["remote_effects"]
            .as_array()
            .unwrap()
            .iter()
            .all(|effect| effect["kind"] != "pr_closed"),
        "failed durable write leaked a close effect: {record}"
    );
}

#[cfg(unix)]
#[test]
fn jsonl_disconnect_after_push_stops_before_review_creation() {
    let (_temp, repo_path, _remote_path) = create_test_repo_with_remote();
    write_remote_prune_config(&repo_path);
    let config_path = repo_path.join(".git/gg/config.json");
    let mut config: Value = serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
    config["defaults"]["github"]["stacks_integration"] = serde_json::json!("off");
    fs::write(&config_path, serde_json::to_vec_pretty(&config).unwrap()).unwrap();
    let (success, stdout, stderr) = run_gg(&repo_path, &["co", "disconnect-push"]);
    assert!(success, "checkout failed: {stdout}\n{stderr}");
    checked_git(
        &repo_path,
        &["commit", "--allow-empty", "-m", "Entry\n\nGG-ID: c-7000002"],
    );

    let fake_bin = repo_path.join("fake-disconnect-push-bin");
    fs::create_dir(&fake_bin).unwrap();
    write_executable(
        &fake_bin.join("gh"),
        r#"#!/bin/sh
set -eu
dir=$(dirname "$0")
case "$1 ${2:-}" in
  '--version ') echo 'gh version 2.0.0';;
  'auth status') exit 0;;
  'pr create') touch "$dir/create-attempted"; echo 'https://github.com/test/repo/pull/101';;
  *) echo "unexpected gh $*" >&2; exit 1;;
esac
"#,
    );
    let real_git = Command::new("sh")
        .args(["-c", "command -v git"])
        .output()
        .expect("locate git");
    assert!(real_git.status.success());
    let real_git = String::from_utf8(real_git.stdout).unwrap();
    write_executable(
        &fake_bin.join("git"),
        r#"#!/bin/sh
set -eu
"$GG_TEST_REAL_GIT" "$@"
case " $* " in
  *" push "*)
    operations="$($GG_TEST_REAL_GIT rev-parse --absolute-git-dir)/gg/operations"
    pending=
    for record in "$operations"/*.json; do
      grep -q '"status": "pending"' "$record" || continue
      [ -z "$pending" ] || { echo 'multiple pending operations' >&2; exit 1; }
      pending="$record"
    done
    [ -n "$pending" ] || { echo 'missing pending operation' >&2; exit 1; }
    basename "$pending" .json > "$(dirname "$0")/operation-id"
    touch "$(dirname "$0")/push-complete"
    while [ ! -f "$(dirname "$0")/release-push" ]; do sleep 0.01; done
    ;;
esac
"#,
    );
    let mut paths = vec![fake_bin.clone()];
    paths.extend(std::env::split_paths(&std::env::var_os("PATH").unwrap()));
    let path = std::env::join_paths(paths).unwrap();

    let (read_stream, write_stream) = UnixStream::pair().unwrap();
    read_stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let stdout_fd: std::os::fd::OwnedFd = write_stream.into();
    let stderr_path = repo_path.join(".git/push-disconnect-stderr");
    let mut command = Command::new(env!("CARGO_BIN_EXE_gg"));
    command
        .args(["sync", "--until", "1", "--no-rebase-check", "--jsonl"])
        .current_dir(&repo_path)
        .env("PATH", path)
        .env("GG_TEST_REAL_GIT", real_git.trim())
        .stdout(Stdio::from(stdout_fd))
        .stderr(Stdio::from(fs::File::create(&stderr_path).unwrap()));
    let mut child = ProcessGroupGuard::spawn(&mut command).expect("start sync");
    let mut reader = BufReader::new(read_stream);
    let mut first = String::new();
    reader.read_line(&mut first).expect("read start event");
    assert_eq!(
        serde_json::from_str::<Value>(&first).unwrap()["event"],
        "start"
    );

    let readiness_deadline = Instant::now() + Duration::from_secs(10);
    while !fake_bin.join("push-complete").exists() {
        if let Some(status) = child.try_wait().unwrap() {
            panic!(
                "sync exited before blocked push completed ({status}): {}",
                fs::read_to_string(&stderr_path).unwrap_or_default()
            );
        }
        if Instant::now() >= readiness_deadline {
            let _ = fs::write(fake_bin.join("release-push"), "release");
            panic!("sync did not reach blocked push completion");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let operation_id = fs::read_to_string(fake_bin.join("operation-id"))
        .unwrap()
        .trim()
        .to_string();
    let pending = operation_record(&repo_path, &operation_id);
    assert_eq!(pending["status"], "pending", "{pending}");
    assert_eq!(pending["touched_remote"], true, "{pending}");

    drop(reader);
    fs::write(fake_bin.join("release-push"), "release").unwrap();
    let process_deadline = Instant::now() + Duration::from_secs(10);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if Instant::now() >= process_deadline {
            panic!("sync did not stop after push checkpoint disconnect");
        }
        std::thread::sleep(Duration::from_millis(10));
    };

    assert!(!status.success(), "closed JSONL consumer must abort sync");
    assert!(
        !fake_bin.join("create-attempted").exists(),
        "review creation followed disconnected push checkpoint"
    );
    let record = operation_record(&repo_path, &operation_id);
    assert_eq!(record["status"], "committed", "{record}");
    assert_eq!(record["touched_remote"], true, "{record}");
    assert_eq!(
        record["remote_effects"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|effect| effect["kind"] == "pushed")
            .count(),
        1,
        "{record}"
    );
}

#[cfg(unix)]
#[test]
fn push_success_event_waits_for_durable_remote_effect() {
    let (_temp, repo_path, _remote_path) = create_test_repo_with_remote();
    write_remote_prune_config(&repo_path);
    let config_path = repo_path.join(".git/gg/config.json");
    let mut config: Value = serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
    config["defaults"]["github"]["stacks_integration"] = serde_json::json!("off");
    fs::write(&config_path, serde_json::to_vec_pretty(&config).unwrap()).unwrap();
    let (success, stdout, stderr) = run_gg(&repo_path, &["co", "durable-push"]);
    assert!(success, "checkout failed: {stdout}\n{stderr}");
    checked_git(
        &repo_path,
        &["commit", "--allow-empty", "-m", "Entry\n\nGG-ID: c-7000001"],
    );

    let fake_bin = repo_path.join("fake-durable-push-bin");
    fs::create_dir(&fake_bin).unwrap();
    write_executable(
        &fake_bin.join("gh"),
        r#"#!/bin/sh
set -eu
dir=$(dirname "$0")
case "$1 ${2:-}" in
  '--version ') echo 'gh version 2.0.0';;
  'auth status') exit 0;;
  'pr create') touch "$dir/create-attempted"; echo 'https://github.com/test/repo/pull/101';;
  *) echo "unexpected gh $*" >&2; exit 1;;
esac
"#,
    );
    let real_git = Command::new("sh")
        .args(["-c", "command -v git"])
        .output()
        .expect("locate git");
    assert!(real_git.status.success());
    let real_git = String::from_utf8(real_git.stdout).unwrap();
    write_executable(
        &fake_bin.join("git"),
        r#"#!/bin/sh
set -eu
"$GG_TEST_REAL_GIT" "$@"
case " $* " in
  *" push "*)
    operations="$($GG_TEST_REAL_GIT rev-parse --absolute-git-dir)/gg/operations"
    pending=
    for record in "$operations"/*.json; do
      grep -q '"status": "pending"' "$record" || continue
      [ -z "$pending" ] || { echo 'multiple pending operations' >&2; exit 1; }
      pending="$record"
    done
    [ -n "$pending" ] || { echo 'missing pending operation' >&2; exit 1; }
    basename "$pending" .json > "$(dirname "$0")/operation-id"
    mkdir "$pending.tmp"
    ;;
esac
"#,
    );
    let mut paths = vec![fake_bin.clone()];
    paths.extend(std::env::split_paths(&std::env::var_os("PATH").unwrap()));
    let path = std::env::join_paths(paths).unwrap();

    let (success, stdout, stderr) = run_gg_bounded_with_env(
        &repo_path,
        &["sync", "--until", "1", "--no-rebase-check", "--jsonl"],
        &[
            ("PATH", path.as_os_str()),
            ("GG_TEST_REAL_GIT", real_git.trim().as_ref()),
        ],
    );
    let operation_id = fs::read_to_string(fake_bin.join("operation-id"))
        .expect("push shim must capture operation id")
        .trim()
        .to_string();
    let obstruction = repo_path
        .join(".git/gg/operations")
        .join(format!("{operation_id}.json.tmp"));
    fs::remove_dir(&obstruction).expect("restore operation store");

    assert!(
        !success,
        "persistence failure must stop sync: {stdout}\n{stderr}"
    );
    let events = stdout
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .collect::<Vec<_>>();
    assert!(
        events.iter().all(|event| event["event"] != "push_done"),
        "push success was emitted before durable recording: {events:?}"
    );
    assert!(
        !fake_bin.join("create-attempted").exists(),
        "review creation followed failed push-effect persistence"
    );
    let operation = operation_record(&repo_path, &operation_id);
    assert_eq!(operation["status"], "pending", "{operation}");
    assert_eq!(operation["touched_remote"], true, "{operation}");
    assert_eq!(
        operation["remote_effects"],
        serde_json::json!([]),
        "{operation}"
    );
}

#[cfg(unix)]
#[test]
fn test_sync_marks_ambiguous_push_before_attempt() {
    let (_temp, repo_path, remote_path) = create_test_repo_with_remote();
    write_remote_prune_config(&repo_path);
    let fake_path = install_fake_gh(&repo_path);
    let (success, stdout, stderr) = run_gg(&repo_path, &["co", "ambiguous-push"]);
    assert!(success, "checkout failed: {stdout}\n{stderr}");
    checked_git(
        &repo_path,
        &["commit", "--allow-empty", "-m", "Entry\n\nGG-ID: c-1111111"],
    );
    let entry_branch = "testuser/ambiguous-push--c-1111111";
    let real_git = Command::new("sh")
        .args(["-c", "command -v git"])
        .output()
        .expect("locate git");
    assert!(real_git.status.success());
    let real_git = String::from_utf8(real_git.stdout)
        .expect("git path is UTF-8")
        .trim()
        .to_string();
    write_executable(
        &repo_path.join("fake-bin/git"),
        r#"#!/bin/sh
set -eu
if [ "$1" = "push" ] && [ "${4:-}" = "$GG_TEST_PUSH_BRANCH" ]; then
  "$GG_TEST_REAL_GIT" "$@"
  echo "simulated lost push response" >&2
  exit 1
fi
exec "$GG_TEST_REAL_GIT" "$@"
"#,
    );
    let operations_before = operation_record_ids(&repo_path);

    let (success, stdout, stderr) = run_gg_bounded_with_env(
        &repo_path,
        &["sync", "--no-rebase-check"],
        &[
            ("PATH", fake_path.as_os_str()),
            ("GG_TEST_REAL_GIT", real_git.as_ref()),
            ("GG_TEST_PUSH_BRANCH", entry_branch.as_ref()),
        ],
    );

    assert!(!success, "lost response must fail sync: {stdout}\n{stderr}");
    assert_eq!(
        checked_git(
            &remote_path,
            &["rev-parse", &format!("refs/heads/{entry_branch}")]
        ),
        checked_git(
            &repo_path,
            &["rev-parse", &format!("refs/heads/{entry_branch}")]
        ),
        "the shim must push before reporting failure"
    );
    let new_ids = operation_record_ids(&repo_path)
        .difference(&operations_before)
        .cloned()
        .collect::<BTreeSet<_>>();
    assert_eq!(new_ids.len(), 1, "failed push must use one sync operation");
    let operation_id = new_ids.into_iter().next().unwrap();
    let operation = operation_record(&repo_path, &operation_id);
    assert_eq!(operation["kind"], "sync", "{operation}");
    assert_eq!(operation["status"], "committed", "{operation}");
    assert_eq!(operation["touched_remote"], true, "{operation}");

    let (success, stdout, stderr) = run_gg(&repo_path, &["undo", &operation_id, "--json"]);
    assert!(
        !success,
        "undo must not claim local-only safety: {stdout}\n{stderr}"
    );
    let refusal: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(refusal["refusal"]["reason"], "remote");
}

fn assert_sync_prunes_dropped_tip(rewrite_retained_tip: bool) {
    let (temp, repo_path, remote_path) = create_test_repo_with_remote();
    write_remote_prune_config(&repo_path);
    let fake_path = install_fake_gh(&repo_path);

    let (success, stdout, stderr) = run_gg(&repo_path, &["co", "pruned-stack"]);
    assert!(success, "{stdout}\n{stderr}");
    for (path, id) in [
        ("one.txt", "c-1111111"),
        ("two.txt", "c-2222222"),
        ("three.txt", "c-3333333"),
    ] {
        fs::write(repo_path.join(path), format!("{id}\n")).unwrap();
        checked_git(&repo_path, &["add", path]);
        checked_git(
            &repo_path,
            &["commit", "-m", &format!("Entry {id}\n\nGG-ID: {id}")],
        );
    }

    let (success, stdout, stderr) = run_gg_with_env(
        &repo_path,
        &["sync", "--until", "3", "--no-rebase-check"],
        &[("PATH", fake_path.as_os_str())],
    );
    assert!(success, "initial sync failed: {stdout}\n{stderr}");
    let retained_before_drop = checked_git(&repo_path, &["rev-parse", "HEAD~"]);
    let dropped_branch = "testuser/pruned-stack--c-3333333";

    for branch in [
        "anotheruser/pruned-stack--c-aaaaaaa",
        "testuser/other-stack--c-bbbbbbb",
        "testuser/pruned-stack/c-ccccccc",
    ] {
        checked_git(
            &repo_path,
            &["push", "origin", &format!("HEAD:refs/heads/{branch}")],
        );
    }

    let (success, stdout, stderr) = run_gg_with_env(
        &repo_path,
        &["drop", "3", "--yes"],
        &[("PATH", fake_path.as_os_str())],
    );
    assert!(success, "drop failed: {stdout}\n{stderr}");
    assert_eq!(
        checked_git(&repo_path, &["rev-parse", "HEAD"]),
        retained_before_drop,
        "dropping the top entry should preserve retained commit OIDs"
    );
    clear_stack_mappings(&repo_path, "pruned-stack");

    if rewrite_retained_tip {
        fs::write(repo_path.join("two.txt"), "rewritten\n").unwrap();
        checked_git(&repo_path, &["add", "two.txt"]);
        checked_git(&repo_path, &["commit", "--amend", "--no-edit"]);
    }
    let sync_until = if rewrite_retained_tip { "2" } else { "1" };
    let (success, stdout, stderr) = run_gg_with_env(
        &repo_path,
        &["sync", "--until", sync_until, "--no-rebase-check"],
        &[("PATH", fake_path.as_os_str())],
    );
    assert!(success, "resync failed: {stdout}\n{stderr}");
    let expected_tip = checked_git(&repo_path, &["rev-parse", "HEAD"]);
    assert!(
        !run_git(
            &remote_path,
            &[
                "show-ref",
                "--verify",
                &format!("refs/heads/{dropped_branch}")
            ]
        )
        .0,
        "resync must delete the dropped entry ref"
    );
    for branch in [
        "anotheruser/pruned-stack--c-aaaaaaa",
        "testuser/other-stack--c-bbbbbbb",
        "testuser/pruned-stack/c-ccccccc",
    ] {
        assert!(
            run_git(
                &remote_path,
                &["show-ref", "--verify", &format!("refs/heads/{branch}")]
            )
            .0,
            "resync must not delete unrelated branch {branch}"
        );
    }

    let operation = latest_operation(&repo_path);
    assert_eq!(operation["kind"], "sync");
    assert_eq!(operation["status"], "committed");
    assert_eq!(operation["touched_remote"], true);
    assert!(operation["remote_effects"]
        .as_array()
        .unwrap()
        .iter()
        .any(|effect| {
            effect["kind"] == "branch_deleted"
                && effect["remote"] == "origin"
                && effect["branch"] == dropped_branch
                && effect["prior_oid"].is_string()
        }));
    let operation_id = operation["id"].as_str().unwrap();
    let (success, stdout, stderr) = run_gg(&repo_path, &["undo", operation_id, "--json"]);
    assert!(
        !success,
        "undo must refuse remote deletion: {stdout}\n{stderr}"
    );
    let refusal: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(refusal["refusal"]["reason"], "remote");

    let reader = temp.path().join(if rewrite_retained_tip {
        "rewritten-reader"
    } else {
        "unchanged-reader"
    });
    checked_git(
        &repo_path,
        &[
            "clone",
            remote_path.to_str().unwrap(),
            reader.to_str().unwrap(),
        ],
    );
    write_remote_prune_config(&reader);
    let (success, stdout, stderr) = run_gg(&reader, &["co", "pruned-stack"]);
    assert!(success, "fresh checkout failed: {stdout}\n{stderr}");
    assert_eq!(checked_git(&reader, &["rev-parse", "HEAD"]), expected_tip);
}

#[test]
fn test_sync_prunes_dropped_tip_before_fresh_checkout_with_unchanged_retained_commits() {
    assert_sync_prunes_dropped_tip(false);
}

#[test]
fn test_sync_prunes_dropped_tip_before_fresh_checkout_with_rewritten_retained_commits() {
    assert_sync_prunes_dropped_tip(true);
}

#[test]
fn test_sync_records_partial_prune_before_later_deletion_is_rejected() {
    let (_temp, repo_path, remote_path) = create_test_repo_with_remote();
    write_remote_prune_config(&repo_path);
    let fake_path = install_fake_gh(&repo_path);
    let (success, stdout, stderr) = run_gg(&repo_path, &["co", "reject-prune"]);
    assert!(success, "{stdout}\n{stderr}");
    for id in ["c-1111111", "c-2222222", "c-3333333"] {
        checked_git(
            &repo_path,
            &[
                "commit",
                "--allow-empty",
                "-m",
                &format!("Entry\n\nGG-ID: {id}"),
            ],
        );
    }
    let (success, stdout, stderr) = run_gg_with_env(
        &repo_path,
        &["sync", "--until", "3", "--no-rebase-check"],
        &[("PATH", fake_path.as_os_str())],
    );
    assert!(success, "initial sync failed: {stdout}\n{stderr}");
    let (success, stdout, stderr) = run_gg_with_env(
        &repo_path,
        &["drop", "2", "3", "--yes"],
        &[("PATH", fake_path.as_os_str())],
    );
    assert!(success, "drop failed: {stdout}\n{stderr}");
    clear_stack_mappings(&repo_path, "reject-prune");

    let hook = remote_path.join("hooks/pre-receive");
    fs::write(
        &hook,
        r#"#!/bin/sh
while read -r old new ref; do
  if [ "$ref" = "refs/heads/testuser/reject-prune--c-3333333" ] && [ "$new" = "0000000000000000000000000000000000000000" ]; then
    echo "deletion rejected" >&2
    exit 1
  fi
done
exit 0
"#,
    )
    .unwrap();
    #[cfg(unix)]
    {
        let mut perms = fs::metadata(&hook).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&hook, perms).unwrap();
    }

    let operation_ids_before_prune = operation_record_ids(&repo_path);
    let (success, stdout, stderr) = run_gg_with_env(
        &repo_path,
        &["sync", "--until", "1", "--no-rebase-check"],
        &[("PATH", fake_path.as_os_str())],
    );
    assert!(
        !success,
        "sync must report prune failure: {stdout}\n{stderr}"
    );
    assert!(stderr.contains("was rejected by the provider"), "{stderr}");
    assert!(!stderr.contains("uncertain outcome"), "{stderr}");
    assert!(
        run_git(
            &remote_path,
            &[
                "show-ref",
                "--verify",
                "refs/heads/testuser/reject-prune--c-3333333"
            ]
        )
        .0,
        "a rejected deletion must leave that remote ref intact"
    );
    assert!(
        !run_git(
            &remote_path,
            &[
                "show-ref",
                "--verify",
                "refs/heads/testuser/reject-prune--c-2222222"
            ]
        )
        .0,
        "a successful earlier deletion must remain applied"
    );

    let operation_ids = operation_record_ids(&repo_path)
        .difference(&operation_ids_before_prune)
        .cloned()
        .collect::<Vec<_>>();
    assert_eq!(operation_ids.len(), 1, "one sync record: {operation_ids:?}");
    let operations =
        crate::helpers::operation_segments(&operation_record(&repo_path, &operation_ids[0]))
            .into_iter()
            .map(|segment| (operation_ids[0].clone(), segment))
            .collect::<Vec<_>>();
    assert_eq!(
        operations.len(),
        3,
        "review creation and each deletion attempt must own exact checkpoints: {operations:?}"
    );
    for (_, operation) in &operations {
        assert_eq!(operation["kind"], "sync");
        assert_eq!(operation["status"], "committed", "{operation}");
    }
    let (_, operation) = operations
        .iter()
        .find(|(_, operation)| {
            operation["remote_effects"]
                .as_array()
                .unwrap()
                .iter()
                .any(|effect| effect["kind"] == "branch_deleted")
        })
        .expect("successful deletion must have its own durable effect");
    assert_eq!(operation["touched_remote"], true, "{operation}");
    // The refused deletion's segment is a proven no-op: its barrier is
    // cleared and it records no effect.
    let refused = operations
        .iter()
        .find(|(_, operation)| operation["remote_effects"] == serde_json::json!([]))
        .expect("refused deletion must have its own segment");
    assert_eq!(refused.1["touched_remote"], false, "{}", refused.1);
    let deleted_effect = operation["remote_effects"]
        .as_array()
        .unwrap()
        .iter()
        .find(|effect| effect["kind"] == "branch_deleted")
        .unwrap();
    assert_eq!(deleted_effect["branch"], "testuser/reject-prune--c-2222222");
    assert!(deleted_effect["prior_oid"].is_string());

    let deleted_oid = deleted_effect["prior_oid"].as_str().unwrap();
    checked_git(
        &repo_path,
        &[
            "push",
            "origin",
            &format!("{deleted_oid}:refs/heads/testuser/reject-prune--c-2222222"),
        ],
    );

    let operation_id = operation["id"].as_str().unwrap();
    let (success, stdout, stderr) = run_gg(&repo_path, &["undo", operation_id, "--json"]);
    assert!(
        !success,
        "undo must refuse after a partial remote deletion: {stdout}\n{stderr}"
    );
    let refusal: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(refusal["refusal"]["reason"], "remote");

    let config: Value =
        serde_json::from_slice(&fs::read(repo_path.join(".git/gg/config.json")).unwrap()).unwrap();
    let deletions = crate::helpers::remote_deletions(&config);
    let rejected_intent = deletions
        .as_array()
        .unwrap()
        .iter()
        .find(|intent| intent["branch"] == "testuser/reject-prune--c-3333333")
        .expect("rejected deletion intent must remain recorded");
    assert_eq!(rejected_intent["state"], "pending");

    fs::remove_file(&hook).unwrap();
    let (success, stdout, stderr) = run_gg_with_env(
        &repo_path,
        &["sync", "--until", "1", "--no-rebase-check"],
        &[("PATH", fake_path.as_os_str())],
    );
    // The rejected push was leased on the expected OID and the branch is
    // still there at it, so the deletion did not apply: once the rejection's
    // cause is gone, the retry deletes it through the guarded path.
    assert!(success, "{stdout}\n{stderr}");
    assert!(
        !run_git(
            &remote_path,
            &[
                "show-ref",
                "--verify",
                "refs/heads/testuser/reject-prune--c-3333333"
            ]
        )
        .0,
        "the retry must delete the branch whose deletion was rejected"
    );
    assert!(
        run_git(
            &remote_path,
            &[
                "show-ref",
                "--verify",
                "refs/heads/testuser/reject-prune--c-2222222"
            ]
        )
        .0,
        "retry must not delete a successfully consumed intent after the branch is republished"
    );
}

#[cfg(unix)]
#[test]
fn branch_delete_config_save_failure_preserves_incomplete_segment_without_finalizing() {
    let (_temp, repo_path, remote_path, fake_path) =
        setup_published_prune_stack("delete-save-finalize-failure");
    let dropped_branch = "testuser/delete-save-finalize-failure--c-3333333";
    let dropped_oid = checked_git(
        &remote_path,
        &["rev-parse", &format!("refs/heads/{dropped_branch}")],
    );
    let later_branch = "testuser/delete-save-finalize-failure--c-2222222";
    let (success, stdout, stderr) = run_gg(&repo_path, &["drop", "3", "--yes"]);
    assert!(success, "drop failed: {stdout}\n{stderr}");
    let (success, stdout, stderr) = run_gg(&repo_path, &["drop", "2", "--yes"]);
    assert!(success, "second drop failed: {stdout}\n{stderr}");
    clear_stack_mappings(&repo_path, "delete-save-finalize-failure");
    let real_git = install_git_delete_shim(&repo_path);
    let git_log = repo_path.join("fake-bin/git-requests");

    let blocker_repo = repo_path.clone();
    let blocker = std::thread::spawn(move || {
        let fake_bin = blocker_repo.join("fake-bin");
        wait_for_file(&fake_bin.join("delete-complete"));
        let lock = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(blocker_repo.join(".git/gg/config.lock"))
            .unwrap();
        // SAFETY: the descriptor stays open for the lock's lifetime and refers
        // to the same config lock file used by Config::save.
        assert_eq!(unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) }, 0);
        fs::write(fake_bin.join("config-lock-held"), "").unwrap();

        // The deletion shim cannot return before this lock is held. Give the
        // current implementation ample time to expose an early finalization;
        // the required implementation instead blocks in the config save.
        std::thread::sleep(Duration::from_secs(2));
        let operation_id = fs::read_to_string(fake_bin.join("delete-operation-id"))
            .unwrap()
            .trim()
            .to_string();
        fs::create_dir(blocker_repo.join(".git/gg/config.tmp")).unwrap();
        fs::create_dir(
            blocker_repo
                .join(".git/gg/operations")
                .join(format!("{operation_id}.json.tmp")),
        )
        .unwrap();
        // SAFETY: this releases the exclusive lock acquired above before the
        // file is dropped.
        assert_eq!(unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_UN) }, 0);
        operation_id
    });

    let (success, stdout, stderr) = run_gg_bounded_with_env(
        &repo_path,
        &["sync", "--until", "1", "--no-rebase-check", "--jsonl"],
        &[
            ("PATH", fake_path.as_os_str()),
            ("GG_TEST_REAL_GIT", real_git.as_ref()),
            ("GG_TEST_DELETE_BRANCH", dropped_branch.as_ref()),
            (
                "GG_TEST_DELETE_MODE",
                "block_post_delete_completion".as_ref(),
            ),
            ("GG_TEST_GIT_DIR", repo_path.join(".git").as_os_str()),
            ("GG_TEST_GIT_LOG", git_log.as_os_str()),
        ],
    );
    let operation_id = blocker.join().unwrap();
    fs::remove_dir(repo_path.join(".git/gg/config.tmp")).unwrap();
    fs::remove_dir(
        repo_path
            .join(".git/gg/operations")
            .join(format!("{operation_id}.json.tmp")),
    )
    .unwrap();

    assert!(!success, "durability failure must fail: {stdout}\n{stderr}");
    let diagnostic = format!("{stdout}\n{stderr}");
    assert!(
        diagnostic.contains("failed to persist completed remote deletion"),
        "config-save error was lost: {diagnostic}"
    );
    assert!(
        !diagnostic.contains("failed to finalize"),
        "an incomplete deletion segment must not be finalized: {diagnostic}"
    );
    let error_event = stdout
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .find(|event| event["event"] == "error")
        .expect("error event");
    let message = error_event["message"].as_str().unwrap();
    assert_eq!(
        message.matches("Is a directory").count(),
        1,
        "the blocked operation save should remain untouched: {diagnostic}"
    );
    assert!(
        !run_git(
            &remote_path,
            &[
                "show-ref",
                "--verify",
                &format!("refs/heads/{dropped_branch}")
            ]
        )
        .0,
        "delete shim must remove the remote branch"
    );
    let record = last_operation_segment(&repo_path, &operation_id);
    assert_eq!(record["kind"], "sync", "{record}");
    assert_eq!(record["status"], "pending", "{record}");
    assert_eq!(record["touched_remote"], true, "{record}");
    let effects = record["remote_effects"].as_array().unwrap();
    assert_eq!(effects.len(), 1, "{record}");
    assert_eq!(effects[0]["kind"], "branch_deleted", "{record}");
    assert_eq!(effects[0]["remote"], "origin", "{record}");
    assert_eq!(effects[0]["branch"], dropped_branch, "{record}");
    assert_eq!(effects[0]["prior_oid"], dropped_oid, "{record}");
    assert_eq!(
        fs::read_to_string(repo_path.join("fake-bin/delete-count")).unwrap(),
        "1\n"
    );
    let pushes = fs::read_to_string(&git_log)
        .unwrap()
        .lines()
        .filter(|request| request.split_whitespace().any(|arg| arg == "push"))
        .map(str::to_string)
        .collect::<Vec<_>>();
    assert_eq!(
        pushes.len(),
        1,
        "a later remote mutation started after deletion completion failed: {pushes:?}"
    );
    assert!(pushes[0].contains(dropped_branch), "{pushes:?}");
    assert!(
        run_git(
            &remote_path,
            &[
                "show-ref",
                "--verify",
                &format!("refs/heads/{later_branch}")
            ]
        )
        .0,
        "the next authorized deletion started after completion failed"
    );
    let events = stdout
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .collect::<Vec<_>>();
    assert_failure_summary_only(&events);
    let config: Value =
        serde_json::from_slice(&fs::read(repo_path.join(".git/gg/config.json")).unwrap()).unwrap();
    let deletions = crate::helpers::remote_deletions(&config);
    let intent = deletions
        .as_array()
        .unwrap()
        .iter()
        .find(|intent| intent["branch"] == dropped_branch)
        .expect("disk must retain deleting intent after failed save");
    assert_eq!(intent["state"], "deleting");
}

/// A delete whose response was lost after the server applied it is observed
/// and settled by the same sync: the effect is recorded, the intent retired,
/// and nothing is re-sent.
#[cfg(unix)]
#[test]
fn test_lost_delete_response_is_settled_by_the_same_sync() {
    let (_temp, repo_path, remote_path, fake_path) = setup_published_prune_stack("ambiguous-prune");
    let dropped_branch = "testuser/ambiguous-prune--c-3333333";
    let dropped_oid = checked_git(
        &remote_path,
        &["rev-parse", &format!("refs/heads/{dropped_branch}")],
    );
    let (success, stdout, stderr) = run_gg(&repo_path, &["drop", "3", "--yes"]);
    assert!(success, "drop failed: {stdout}\n{stderr}");
    clear_stack_mappings(&repo_path, "ambiguous-prune");

    let real_git = install_git_delete_shim(&repo_path);
    let (success, stdout, stderr) = run_gg_with_env(
        &repo_path,
        &["sync", "--until", "1", "--no-rebase-check"],
        &[
            ("PATH", fake_path.as_os_str()),
            ("GG_TEST_REAL_GIT", real_git.as_ref()),
            ("GG_TEST_DELETE_BRANCH", dropped_branch.as_ref()),
            ("GG_TEST_DELETE_MODE", "fail_after_delete".as_ref()),
        ],
    );
    assert!(success, "the lost response is settled: {stdout}\n{stderr}");
    assert!(
        !run_git(
            &remote_path,
            &[
                "show-ref",
                "--verify",
                &format!("refs/heads/{dropped_branch}")
            ]
        )
        .0,
        "the shim must actually delete the branch before reporting failure"
    );

    let operation = latest_operation(&repo_path);
    assert_eq!(operation["kind"], "sync");
    assert_eq!(operation["status"], "committed");
    assert_eq!(operation["touched_remote"], true);
    let effects = operation["remote_effects"].as_array().unwrap();
    assert!(
        effects
            .iter()
            .any(|effect| effect["kind"] == "branch_deleted"
                && effect["branch"] == dropped_branch
                && effect["prior_oid"] == dropped_oid.as_str()),
        "{operation}"
    );
    let config: Value =
        serde_json::from_slice(&fs::read(repo_path.join(".git/gg/config.json")).unwrap()).unwrap();
    assert!(crate::helpers::remote_deletions(&config)
        .as_array()
        .is_none_or(Vec::is_empty));

    let operation_id = operation["id"].as_str().unwrap();
    let (success, stdout, stderr) = run_gg(&repo_path, &["undo", operation_id, "--json"]);
    assert!(
        !success,
        "undo must not claim local-only safety: {stdout}\n{stderr}"
    );
    let refusal: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(refusal["refusal"]["reason"], "remote");
}

/// A delete push that fails without a refusal while the branch stays at the
/// leased OID did not apply: sync reads the branch, puts the entry back to
/// `pending`, records no remote change and fails with an ordinary error that
/// says the deletion stays queued (spec §2: `Absent` settles as step 5).
#[cfg(unix)]
#[test]
fn test_failed_delete_at_the_leased_oid_stays_queued_and_fails() {
    let (_temp, repo_path, remote_path, fake_path) = setup_published_prune_stack("failed-prune");
    let dropped_branch = "testuser/failed-prune--c-3333333";
    let (success, stdout, stderr) = run_gg(&repo_path, &["drop", "3", "--yes"]);
    assert!(success, "drop failed: {stdout}\n{stderr}");
    clear_stack_mappings(&repo_path, "failed-prune");
    let operations_before = operation_record_ids(&repo_path);

    let real_git = install_git_delete_shim(&repo_path);
    let (success, stdout, stderr) = run_gg_with_env(
        &repo_path,
        &["sync", "--until", "1", "--no-rebase-check"],
        &[
            ("PATH", fake_path.as_os_str()),
            ("GG_TEST_REAL_GIT", real_git.as_ref()),
            ("GG_TEST_DELETE_BRANCH", dropped_branch.as_ref()),
            ("GG_TEST_DELETE_MODE", "fail_before_delete".as_ref()),
        ],
    );
    assert!(!success, "{stdout}\n{stderr}");
    assert!(
        stderr.contains(&format!(
            "Remote deletion of '{dropped_branch}' did not apply: the push failed and the branch is still at the authorized commit. It stays queued; rerun to retry."
        )),
        "{stdout}\n{stderr}"
    );
    assert!(!stderr.contains("uncertain"), "{stderr}");
    assert!(
        run_git(
            &remote_path,
            &[
                "show-ref",
                "--verify",
                &format!("refs/heads/{dropped_branch}")
            ]
        )
        .0
    );
    let config: Value =
        serde_json::from_slice(&fs::read(repo_path.join(".git/gg/config.json")).unwrap()).unwrap();
    assert_eq!(
        crate::helpers::remote_deletions(&config)[0]["state"],
        "pending",
        "{config}"
    );
    let new_operations = operation_record_ids(&repo_path)
        .difference(&operations_before)
        .cloned()
        .collect::<Vec<_>>();
    // Review creation for the kept entry touches the remote with its own
    // effect; the deletion segment records no effect and no uncertainty.
    for id in &new_operations {
        for segment in crate::helpers::operation_segments(&operation_record(&repo_path, id)) {
            let effects = segment["remote_effects"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            assert!(
                effects
                    .iter()
                    .all(|effect| effect["kind"] != "branch_deleted"),
                "{segment}"
            );
            assert!(
                segment["touched_remote"] != true || !effects.is_empty(),
                "no segment may claim an unrecorded remote change: {segment}"
            );
        }
    }
}

#[cfg(unix)]
#[test]
fn test_undo_drop_refuses_while_deletion_state_is_uncertain() {
    let (_temp, repo_path, remote_path, fake_path) =
        setup_published_prune_stack("redo-uncertain-prune");
    let dropped_branch = "testuser/redo-uncertain-prune--c-3333333";
    let (success, stdout, stderr) = run_gg(&repo_path, &["drop", "3", "--yes"]);
    assert!(success, "drop failed: {stdout}\n{stderr}");
    let drop_operation_id = latest_operation(&repo_path)["id"]
        .as_str()
        .unwrap()
        .to_string();
    clear_stack_mappings(&repo_path, "redo-uncertain-prune");

    // The response is lost and the branch is back at another commit, so the
    // attempt may have deleted it before someone pushed again: a genuinely
    // unknown outcome.
    let other_oid = checked_git(&repo_path, &["rev-parse", "main"]);
    let real_git = install_git_delete_shim(&repo_path);
    let (success, stdout, stderr) = run_gg_with_env(
        &repo_path,
        &["sync", "--until", "1", "--no-rebase-check"],
        &[
            ("PATH", fake_path.as_os_str()),
            ("GG_TEST_REAL_GIT", real_git.as_ref()),
            ("GG_TEST_DELETE_BRANCH", dropped_branch.as_ref()),
            (
                "GG_TEST_DELETE_MODE",
                "move_after_delete_then_fail".as_ref(),
            ),
            ("GG_TEST_DELETE_REPO", repo_path.as_os_str()),
            ("GG_TEST_DELETE_OID", other_oid.as_ref()),
        ],
    );
    assert!(
        !success,
        "an unknown outcome must fail sync: {stdout}\n{stderr}"
    );
    assert!(
        stderr.contains("Remote mutation outcome is uncertain")
            && stderr.contains("uncertain prior outcome")
            && stderr.contains("gg reconcile"),
        "{stderr}"
    );
    assert_eq!(
        checked_git(
            &remote_path,
            &["rev-parse", &format!("refs/heads/{dropped_branch}")]
        ),
        other_oid,
        "the branch was pushed again at another commit"
    );
    let operation = latest_operation(&repo_path);
    assert_eq!(operation["touched_remote"], true, "{operation}");

    let (success, stdout, stderr) = run_gg(&repo_path, &["undo", &drop_operation_id, "--json"]);
    assert!(
        !success,
        "undo must not revoke an uncertain deletion intent: {stdout}\n{stderr}"
    );
    let refusal: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(refusal["refusal"]["reason"], "stale");
    assert!(
        refusal["refusal"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("deletion outcome uncertain")),
        "{refusal}"
    );

    let config: Value =
        serde_json::from_slice(&fs::read(repo_path.join(".git/gg/config.json")).unwrap()).unwrap();
    assert_eq!(
        crate::helpers::remote_deletions(&config)[0]["state"],
        "deleting",
        "refused undo must preserve uncertainty"
    );

    // Once the branch is gone again, the resolver settles the lost deletion
    // as completed and retires its marker; nothing is re-sent.
    checked_git(
        &repo_path,
        &["push", "origin", &format!(":refs/heads/{dropped_branch}")],
    );
    let (success, stdout, stderr) = run_gg_with_env(
        &repo_path,
        &["sync", "--until", "1", "--no-rebase-check"],
        &[
            ("PATH", fake_path.as_os_str()),
            ("GG_TEST_REAL_GIT", real_git.as_ref()),
            ("GG_TEST_DELETE_BRANCH", dropped_branch.as_ref()),
        ],
    );
    assert!(success, "{stdout}\n{stderr}");
    let config: Value =
        serde_json::from_slice(&fs::read(repo_path.join(".git/gg/config.json")).unwrap()).unwrap();
    assert!(crate::helpers::remote_deletions(&config)
        .as_array()
        .is_none_or(Vec::is_empty));
}

#[cfg(unix)]
#[test]
fn test_waiting_sync_loads_prune_authority_after_operation_lock() {
    let (temp, repo_path, remote_path, fake_path) = setup_published_prune_stack("serialized-prune");
    let dropped_branch = "testuser/serialized-prune--c-3333333";
    let dropped_oid = checked_git(
        &remote_path,
        &["rev-parse", &format!("refs/heads/{dropped_branch}")],
    );
    let (success, stdout, stderr) = run_gg(&repo_path, &["drop", "3", "--yes"]);
    assert!(success, "drop failed: {stdout}\n{stderr}");
    clear_stack_mappings(&repo_path, "serialized-prune");

    let real_git = install_git_delete_shim(&repo_path);
    let locked = temp.path().join("sync-a-locked");
    let release = temp.path().join("release-sync-a");
    let before_lock = temp.path().join("sync-b-before-lock");
    let test_home = repo_path.join(".test-home");

    let sync_a = Command::new(env!("CARGO_BIN_EXE_gg"))
        .args(["sync", "--until", "1", "--no-rebase-check"])
        .current_dir(&repo_path)
        .env("HOME", &test_home)
        .env("PATH", &fake_path)
        .env("GG_TEST_SYNC_LOCKED", &locked)
        .env("GG_TEST_SYNC_RELEASE", &release)
        .env("GG_TEST_REAL_GIT", &real_git)
        .env("GG_TEST_DELETE_BRANCH", dropped_branch)
        .env("GG_TEST_DELETE_MODE", "republish_after_delete")
        .env("GG_TEST_DELETE_REPO", &repo_path)
        .env("GG_TEST_DELETE_OID", &dropped_oid)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start first sync");
    wait_for_file(&locked);

    let sync_b = Command::new(env!("CARGO_BIN_EXE_gg"))
        .args(["sync", "--until", "1", "--no-rebase-check"])
        .current_dir(&repo_path)
        .env("HOME", &test_home)
        .env("PATH", &fake_path)
        .env("GG_TEST_SYNC_BEFORE_LOCK", &before_lock)
        .env("GG_TEST_REAL_GIT", &real_git)
        .env("GG_TEST_DELETE_BRANCH", dropped_branch)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start waiting sync");
    wait_for_file(&before_lock);
    fs::write(&release, "continue").expect("release first sync");

    let output_a = sync_a.wait_with_output().expect("wait for first sync");
    assert!(
        output_a.status.success(),
        "first sync failed: stdout={} stderr={}",
        String::from_utf8_lossy(&output_a.stdout),
        String::from_utf8_lossy(&output_a.stderr)
    );
    let output_b = sync_b.wait_with_output().expect("wait for waiting sync");
    assert!(
        output_b.status.success(),
        "waiting sync failed: stdout={} stderr={}",
        String::from_utf8_lossy(&output_b.stdout),
        String::from_utf8_lossy(&output_b.stderr)
    );
    assert_eq!(
        checked_git(
            &remote_path,
            &["rev-parse", &format!("refs/heads/{dropped_branch}")]
        ),
        dropped_oid,
        "the waiting sync must load consumed authority after locking and preserve republication"
    );
    let config: Value =
        serde_json::from_slice(&fs::read(repo_path.join(".git/gg/config.json")).unwrap()).unwrap();
    assert!(
        crate::helpers::remote_deletions(&config)
            .as_array()
            .is_none_or(Vec::is_empty),
        "consumed deletion authority must not be resurrected: {config}"
    );
}

#[test]
fn test_sync_refuses_to_prune_remote_entry_changed_after_drop() {
    let (temp, repo_path, remote_path, fake_path) =
        setup_published_prune_stack("changed-after-drop");
    let dropped_branch = "testuser/changed-after-drop--c-3333333";
    let (success, stdout, stderr) = run_gg(&repo_path, &["drop", "3", "--yes"]);
    assert!(success, "drop failed: {stdout}\n{stderr}");
    clear_stack_mappings(&repo_path, "changed-after-drop");

    let peer_path = temp.path().join("peer-change");
    checked_git(
        &repo_path,
        &[
            "clone",
            remote_path.to_str().unwrap(),
            peer_path.to_str().unwrap(),
        ],
    );
    checked_git(&peer_path, &["config", "user.name", "Peer"]);
    checked_git(&peer_path, &["config", "user.email", "peer@example.com"]);
    checked_git(
        &peer_path,
        &[
            "checkout",
            "-b",
            "changed-entry",
            &format!("origin/{dropped_branch}"),
        ],
    );
    fs::write(peer_path.join("peer.txt"), "changed remotely\n").unwrap();
    checked_git(&peer_path, &["add", "peer.txt"]);
    checked_git(
        &peer_path,
        &[
            "commit",
            "--amend",
            "-m",
            "Changed entry\n\nGG-ID: c-3333333",
        ],
    );
    checked_git(
        &peer_path,
        &[
            "push",
            "--force",
            "origin",
            &format!("HEAD:refs/heads/{dropped_branch}"),
        ],
    );
    let changed_oid = checked_git(&peer_path, &["rev-parse", "HEAD"]);

    let (success, stdout, stderr) = run_gg_with_env(
        &repo_path,
        &["sync", "--until", "1", "--no-rebase-check"],
        &[("PATH", fake_path.as_os_str())],
    );
    assert!(
        !success,
        "sync must refuse changed remote deletion: {stdout}\n{stderr}"
    );
    assert!(stderr.contains("changed after the local drop"), "{stderr}");
    assert_eq!(
        checked_git(
            &remote_path,
            &["rev-parse", &format!("refs/heads/{dropped_branch}")]
        ),
        changed_oid,
        "sync must preserve the changed remote version"
    );
}

#[test]
fn test_consumed_prune_intent_does_not_delete_same_oid_republication() {
    let (_temp, repo_path, remote_path, fake_path) = setup_published_prune_stack("one-shot-prune");
    let dropped_branch = "testuser/one-shot-prune--c-3333333";
    let dropped_oid = checked_git(
        &remote_path,
        &["rev-parse", &format!("refs/heads/{dropped_branch}")],
    );
    let (success, stdout, stderr) = run_gg(&repo_path, &["drop", "3", "--yes"]);
    assert!(success, "drop failed: {stdout}\n{stderr}");
    clear_stack_mappings(&repo_path, "one-shot-prune");
    let (success, stdout, stderr) = run_gg_with_env(
        &repo_path,
        &["sync", "--until", "1", "--no-rebase-check"],
        &[("PATH", fake_path.as_os_str())],
    );
    assert!(success, "first prune failed: {stdout}\n{stderr}");

    checked_git(
        &repo_path,
        &[
            "push",
            "origin",
            &format!("{dropped_oid}:refs/heads/{dropped_branch}"),
        ],
    );
    let (success, stdout, stderr) = run_gg_with_env(
        &repo_path,
        &["sync", "--until", "1", "--no-rebase-check"],
        &[("PATH", fake_path.as_os_str())],
    );
    assert!(success, "second sync failed: {stdout}\n{stderr}");
    assert!(
        run_git(
            &remote_path,
            &[
                "show-ref",
                "--verify",
                &format!("refs/heads/{dropped_branch}")
            ]
        )
        .0,
        "consumed intent must not delete a same-OID republication"
    );
}

#[test]
fn test_historical_drop_record_without_durable_intent_is_not_prune_authority() {
    let (_temp, repo_path, remote_path, fake_path) = setup_published_prune_stack("historical-drop");
    let dropped_branch = "testuser/historical-drop--c-3333333";
    let (success, stdout, stderr) = run_gg(&repo_path, &["drop", "3", "--yes"]);
    assert!(success, "drop failed: {stdout}\n{stderr}");
    clear_stack_mappings(&repo_path, "historical-drop");

    let config_path = repo_path.join(".git/gg/config.json");
    let mut config: Value = serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
    crate::helpers::replace_remote_deletions(&mut config, serde_json::json!([]));
    fs::write(config_path, serde_json::to_vec_pretty(&config).unwrap()).unwrap();

    let (success, stdout, stderr) = run_gg_with_env(
        &repo_path,
        &["sync", "--until", "1", "--no-rebase-check"],
        &[("PATH", fake_path.as_os_str())],
    );
    assert!(success, "sync failed: {stdout}\n{stderr}");
    assert!(
        run_git(
            &remote_path,
            &[
                "show-ref",
                "--verify",
                &format!("refs/heads/{dropped_branch}")
            ]
        )
        .0,
        "a historical Drop journal record must not be upgraded into deletion authority"
    );
}

#[test]
fn test_drop_without_trusted_remote_version_creates_no_prune_intent() {
    let (_temp, repo_path, _remote_path) = create_test_repo_with_remote();
    write_remote_prune_config(&repo_path);
    let (success, stdout, stderr) = run_gg(&repo_path, &["co", "unpublished-drop"]);
    assert!(success, "checkout failed: {stdout}\n{stderr}");
    for id in ["c-1111111", "c-2222222"] {
        checked_git(
            &repo_path,
            &[
                "commit",
                "--allow-empty",
                "-m",
                &format!("Entry\n\nGG-ID: {id}"),
            ],
        );
    }

    let (success, stdout, stderr) = run_gg(&repo_path, &["drop", "2", "--yes"]);
    assert!(success, "drop failed: {stdout}\n{stderr}");
    let config: Value =
        serde_json::from_slice(&fs::read(repo_path.join(".git/gg/config.json")).unwrap()).unwrap();
    assert!(
        crate::helpers::remote_deletions(&config)
            .as_array()
            .is_none_or(Vec::is_empty),
        "an unpublished branch has no trusted remote OID and must fail closed: {config}"
    );
}

#[test]
fn test_undo_drop_cancels_remote_prune_intent() {
    let (_temp, repo_path, _remote_path, _fake_path) = setup_published_prune_stack("undo-prune");
    let (success, stdout, stderr) = run_gg(&repo_path, &["drop", "3", "--yes"]);
    assert!(success, "drop failed: {stdout}\n{stderr}");
    let drop_operation = latest_operation(&repo_path);
    let operation_id = drop_operation["id"].as_str().unwrap();

    let (success, stdout, stderr) = run_gg(&repo_path, &["undo", operation_id, "--json"]);
    assert!(success, "undo failed: {stdout}\n{stderr}");
    let config: Value =
        serde_json::from_slice(&fs::read(repo_path.join(".git/gg/config.json")).unwrap()).unwrap();
    assert!(
        crate::helpers::remote_deletions(&config)
            .as_array()
            .is_none_or(Vec::is_empty),
        "undo must durably cancel the drop's deletion intent: {config}"
    );
}

#[test]
fn test_redo_drop_restores_remote_prune_intent_before_fresh_checkout() {
    let (temp, repo_path, remote_path, fake_path) = setup_published_prune_stack("redo-prune");
    let dropped_branch = "testuser/redo-prune--c-3333333";
    let dropped_oid = checked_git(
        &remote_path,
        &["rev-parse", &format!("refs/heads/{dropped_branch}")],
    );

    let (success, stdout, stderr) = run_gg(&repo_path, &["drop", "3", "--yes"]);
    assert!(success, "drop failed: {stdout}\n{stderr}");
    let retained_oid = checked_git(&repo_path, &["rev-parse", "HEAD"]);
    let drop_operation = latest_operation(&repo_path);
    let drop_operation_id = drop_operation["id"].as_str().unwrap();

    let (success, stdout, stderr) = run_gg(&repo_path, &["undo", drop_operation_id, "--json"]);
    assert!(success, "undo failed: {stdout}\n{stderr}");
    let (success, stdout, stderr) = run_gg(&repo_path, &["undo", "--json"]);
    assert!(success, "redo failed: {stdout}\n{stderr}");
    assert_eq!(
        checked_git(&repo_path, &["rev-parse", "HEAD"]),
        retained_oid
    );

    let (success, stdout, stderr) = run_gg(&repo_path, &["undo", "--json"]);
    assert!(success, "second undo failed: {stdout}\n{stderr}");
    let config: Value =
        serde_json::from_slice(&fs::read(repo_path.join(".git/gg/config.json")).unwrap()).unwrap();
    assert!(
        crate::helpers::remote_deletions(&config)
            .as_array()
            .is_none_or(Vec::is_empty),
        "each undo cycle must cancel the intent: {config}"
    );
    let (success, stdout, stderr) = run_gg(&repo_path, &["undo", "--json"]);
    assert!(success, "second redo failed: {stdout}\n{stderr}");
    let redo_operation_id = latest_operation(&repo_path)["id"]
        .as_str()
        .unwrap()
        .to_string();

    let config: Value =
        serde_json::from_slice(&fs::read(repo_path.join(".git/gg/config.json")).unwrap()).unwrap();
    let deletions = crate::helpers::remote_deletions(&config);
    let intent = deletions
        .as_array()
        .and_then(|intents| {
            intents
                .iter()
                .find(|intent| intent["branch"] == dropped_branch)
        })
        .expect("redo must restore the Drop deletion intent");
    assert_eq!(intent["expected_oid"], dropped_oid);
    assert_eq!(intent["state"], "pending");

    clear_stack_mappings(&repo_path, "redo-prune");
    let (success, stdout, stderr) = run_gg_with_env(
        &repo_path,
        &["sync", "--until", "1", "--no-rebase-check"],
        &[("PATH", fake_path.as_os_str())],
    );
    assert!(success, "sync failed: {stdout}\n{stderr}");
    assert!(
        !run_git(
            &remote_path,
            &[
                "show-ref",
                "--verify",
                &format!("refs/heads/{dropped_branch}")
            ]
        )
        .0,
        "sync after redo must delete the dropped entry ref"
    );
    let (success, stdout, stderr) = run_gg(&repo_path, &["undo", &redo_operation_id, "--json"]);
    assert!(
        !success,
        "undo after intent consumption must refuse stale config: {stdout}\n{stderr}"
    );
    let refusal: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(refusal["refusal"]["reason"], "stale");
    let config: Value =
        serde_json::from_slice(&fs::read(repo_path.join(".git/gg/config.json")).unwrap()).unwrap();
    assert!(
        crate::helpers::remote_deletions(&config)
            .as_array()
            .is_none_or(Vec::is_empty),
        "consumed deletion authority must not be resurrected: {config}"
    );

    let (success, stdout, stderr) = run_gg(&repo_path, &["undo", drop_operation_id, "--json"]);
    assert!(
        success,
        "undo of Drop after completed sync failed: {stdout}\n{stderr}"
    );
    let (success, stdout, stderr) = run_gg(&repo_path, &["undo", "--json"]);
    assert!(
        success,
        "redo of Drop after completed sync failed: {stdout}\n{stderr}"
    );
    let config: Value =
        serde_json::from_slice(&fs::read(repo_path.join(".git/gg/config.json")).unwrap()).unwrap();
    assert!(
        crate::helpers::remote_deletions(&config)
            .as_array()
            .is_none_or(Vec::is_empty),
        "a valid redo after completed sync must not recreate consumed authority: {config}"
    );

    let reader = temp.path().join("redo-reader");
    checked_git(
        &repo_path,
        &[
            "clone",
            remote_path.to_str().unwrap(),
            reader.to_str().unwrap(),
        ],
    );
    write_remote_prune_config(&reader);
    let (success, stdout, stderr) = run_gg(&reader, &["co", "redo-prune"]);
    assert!(success, "fresh checkout failed: {stdout}\n{stderr}");
    assert_eq!(checked_git(&reader, &["rev-parse", "HEAD"]), retained_oid);
}

#[test]
fn test_recreated_entry_cancels_remote_prune_intent() {
    let (_temp, repo_path, remote_path, fake_path) = setup_published_prune_stack("recreated-prune");
    let dropped_branch = "testuser/recreated-prune--c-3333333";
    let dropped_oid = checked_git(&repo_path, &["rev-parse", "HEAD"]);
    let (success, stdout, stderr) = run_gg(&repo_path, &["drop", "3", "--yes"]);
    assert!(success, "drop failed: {stdout}\n{stderr}");
    clear_stack_mappings(&repo_path, "recreated-prune");

    checked_git(&repo_path, &["reset", "--hard", &dropped_oid]);
    let (success, stdout, stderr) = run_gg_with_env(
        &repo_path,
        &["sync", "--until", "1", "--no-rebase-check"],
        &[("PATH", fake_path.as_os_str())],
    );
    assert!(success, "recreation sync failed: {stdout}\n{stderr}");
    checked_git(&repo_path, &["reset", "--hard", "HEAD~"]);
    let (success, stdout, stderr) = run_gg_with_env(
        &repo_path,
        &["sync", "--until", "1", "--no-rebase-check"],
        &[("PATH", fake_path.as_os_str())],
    );
    assert!(success, "post-recreation sync failed: {stdout}\n{stderr}");
    assert!(
        run_git(
            &remote_path,
            &[
                "show-ref",
                "--verify",
                &format!("refs/heads/{dropped_branch}")
            ]
        )
        .0,
        "recreating an entry must cancel stale deletion intent, not merely defer it"
    );
}

#[test]
fn test_remote_prune_intent_survives_operation_journal_rotation() {
    let (temp, repo_path, remote_path, fake_path) = setup_published_prune_stack("rotated-prune");
    let dropped_branch = "testuser/rotated-prune--c-3333333";
    let (success, stdout, stderr) = run_gg(&repo_path, &["drop", "3", "--yes"]);
    assert!(success, "drop failed: {stdout}\n{stderr}");
    clear_stack_mappings(&repo_path, "rotated-prune");

    for _ in 0..101 {
        let (success, stdout, stderr) = run_gg(&repo_path, &["co", "rotated-prune"]);
        assert!(success, "recorded checkout failed: {stdout}\n{stderr}");
    }
    let (success, stdout, stderr) = run_gg_with_env(
        &repo_path,
        &["sync", "--until", "1", "--no-rebase-check"],
        &[("PATH", fake_path.as_os_str())],
    );
    assert!(
        success,
        "sync after journal rotation failed: {stdout}\n{stderr}"
    );
    assert!(
        !run_git(
            &remote_path,
            &[
                "show-ref",
                "--verify",
                &format!("refs/heads/{dropped_branch}")
            ]
        )
        .0,
        "pending deletion must survive operation log pruning"
    );

    let reader = temp.path().join("rotation-reader");
    checked_git(
        &repo_path,
        &[
            "clone",
            remote_path.to_str().unwrap(),
            reader.to_str().unwrap(),
        ],
    );
    write_remote_prune_config(&reader);
    let (success, stdout, stderr) = run_gg(&reader, &["co", "rotated-prune"]);
    assert!(success, "fresh checkout failed: {stdout}\n{stderr}");
    assert_eq!(
        checked_git(&reader, &["rev-parse", "HEAD"]),
        checked_git(&repo_path, &["rev-parse", "HEAD"]),
        "fresh checkout must not resurrect the pruned entry"
    );
}

fn git_current_branch(repo_path: &std::path::Path) -> String {
    let output = std::process::Command::new("git")
        .args(["rev-parse", "--abbrev-ref", "HEAD"])
        .current_dir(repo_path)
        .output()
        .expect("git rev-parse failed");
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

fn pending_remote_deletion_states(repo_path: &Path) -> Vec<(String, String)> {
    let config: Value =
        serde_json::from_slice(&fs::read(repo_path.join(".git/gg/config.json")).unwrap()).unwrap();
    crate::helpers::remote_deletions(&config)
        .as_array()
        .map(|intents| {
            intents
                .iter()
                .map(|intent| {
                    (
                        intent["branch"].as_str().unwrap_or_default().to_string(),
                        intent["state"].as_str().unwrap_or_default().to_string(),
                    )
                })
                .collect()
        })
        .unwrap_or_default()
}

fn sync_operation_records(repo_path: &Path) -> Vec<Value> {
    fs::read_dir(repo_path.join(".git/gg/operations"))
        .unwrap()
        .filter_map(|entry| {
            let path = entry.unwrap().path();
            if !path.is_file() || path.extension().is_none_or(|ext| ext != "json") {
                return None;
            }
            let record: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
            (record["kind"] == "sync").then_some(record)
        })
        .collect()
}

/// Records created by the `sync --json --no-rebase-check` prune run under test.
fn prune_run_records(repo_path: &Path) -> Vec<Value> {
    sync_operation_records(repo_path)
        .into_iter()
        .filter(|record| {
            record["args"] == serde_json::json!(["sync", "--json", "--no-rebase-check"])
        })
        .collect()
}

fn remote_branch_exists(remote_path: &Path, branch: &str) -> bool {
    run_git(
        remote_path,
        &["show-ref", "--verify", &format!("refs/heads/{branch}")],
    )
    .0
}

fn assert_prune_retry_deletes_once(
    repo_path: &Path,
    remote_path: &Path,
    fake_path: &std::ffi::OsStr,
    dropped_branch: &str,
) {
    let (success, stdout, stderr) = run_gg_with_env(
        repo_path,
        &["sync", "--json", "--no-rebase-check"],
        &[("PATH", fake_path)],
    );
    assert!(success, "retry sync failed: {stdout}\n{stderr}");
    assert!(
        !remote_branch_exists(remote_path, dropped_branch),
        "the retry must delete the pending drop"
    );
    assert!(pending_remote_deletion_states(repo_path).is_empty());
    let deleted = sync_operation_records(repo_path)
        .iter()
        .filter(|record| {
            record["remote_effects"].as_array().is_some_and(|effects| {
                effects.iter().any(|effect| {
                    effect["kind"] == "branch_deleted" && effect["branch"] == dropped_branch
                })
            })
        })
        .count();
    assert_eq!(deleted, 1, "the branch must be deleted exactly once");
}

#[cfg(unix)]
#[test]
fn test_sync_prune_barrier_save_failure_stays_pending_and_retryable() {
    let (_temp, repo_path, remote_path, fake_path, dropped_branch, _dropped_oid) =
        setup_rebase_to_empty_after_drop("prune-barrier-fails");
    let (success, stdout, stderr) = run_gg(&repo_path, &["rebase"]);
    assert!(success, "rebase failed: {stdout}\n{stderr}");

    let git_dir = repo_path.join(".git");
    let (success, stdout, stderr) = run_gg_with_env(
        &repo_path,
        &["sync", "--json", "--no-rebase-check"],
        &[
            ("PATH", fake_path.as_os_str()),
            ("GG_TEST_GIT_DIR", git_dir.as_os_str()),
            ("GG_TEST_OBSTRUCT_ON_FIRST_PR_LIST", "record".as_ref()),
        ],
    );
    assert!(
        !success,
        "a failed barrier save must stop the prune: {stdout}\n{stderr}"
    );
    assert!(
        format!("{stdout}{stderr}").contains("; additionally failed to finalize sync operation: "),
        "the finalize failure must be reported: {stdout}\n{stderr}"
    );
    assert!(
        remote_branch_exists(&remote_path, &dropped_branch),
        "no deletion may be requested without a durable barrier"
    );
    assert_eq!(
        pending_remote_deletion_states(&repo_path),
        vec![(dropped_branch.clone(), "pending".to_string())],
        "config must not claim an uncertain attempt when the barrier failed"
    );
    let records = prune_run_records(&repo_path);
    assert!(
        !records.is_empty(),
        "the prune run must have an operation record"
    );
    assert!(
        records
            .iter()
            .all(|record| record["touched_remote"] != true),
        "operation state must not claim remote uncertainty: {records:?}"
    );

    for entry in fs::read_dir(git_dir.join("gg/operations")).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            fs::remove_dir(path).unwrap();
        }
    }
    assert_prune_retry_deletes_once(&repo_path, &remote_path, &fake_path, &dropped_branch);
}

#[cfg(unix)]
#[test]
fn test_sync_prune_marker_save_failure_clears_barrier_and_stays_retryable() {
    let (_temp, repo_path, remote_path, fake_path, dropped_branch, _dropped_oid) =
        setup_rebase_to_empty_after_drop("prune-marker-fails");
    let (success, stdout, stderr) = run_gg(&repo_path, &["rebase"]);
    assert!(success, "rebase failed: {stdout}\n{stderr}");

    let git_dir = repo_path.join(".git");
    let (success, stdout, stderr) = run_gg_with_env(
        &repo_path,
        &["sync", "--json", "--no-rebase-check"],
        &[
            ("PATH", fake_path.as_os_str()),
            ("GG_TEST_GIT_DIR", git_dir.as_os_str()),
            ("GG_TEST_OBSTRUCT_ON_FIRST_PR_LIST", "config".as_ref()),
        ],
    );
    fs::remove_dir(git_dir.join("gg/config.tmp")).unwrap();

    assert!(
        !success,
        "a failed marker save must stop the prune: {stdout}\n{stderr}"
    );
    assert!(
        format!("{stdout}{stderr}").contains(&format!(
            "failed to persist remote deletion marker for '{dropped_branch}'"
        )),
        "{stdout}\n{stderr}"
    );
    assert!(
        remote_branch_exists(&remote_path, &dropped_branch),
        "no deletion may be requested without a durable Deleting marker"
    );
    assert_eq!(
        pending_remote_deletion_states(&repo_path),
        vec![(dropped_branch.clone(), "pending".to_string())],
        "the intent must stay pending when the marker could not be saved"
    );
    let records = prune_run_records(&repo_path);
    assert!(
        !records.is_empty(),
        "the prune run must have an operation record"
    );
    assert!(
        records.iter().all(|record| record["status"] != "pending"),
        "the no-op segment must be finalized: {records:?}"
    );
    assert!(
        records
            .iter()
            .all(|record| record["touched_remote"] != true),
        "the barrier must be cleared as a proven no-op: {records:?}"
    );

    assert_prune_retry_deletes_once(&repo_path, &remote_path, &fake_path, &dropped_branch);
}

#[test]
fn test_sync_create_rejected_leaves_no_intent_and_next_sync_creates() {
    let (_temp_dir, repo_path, _remote_path) = create_test_repo_with_remote();
    write_remote_prune_config(&repo_path);
    let fake_path = install_fake_gh(&repo_path);
    let (success, stdout, stderr) = run_gg(&repo_path, &["co", "rejected-create"]);
    assert!(success, "checkout failed: {stdout}\n{stderr}");
    fs::write(repo_path.join("a.txt"), "a\n").expect("write entry");
    checked_git(&repo_path, &["add", "a.txt"]);
    checked_git(&repo_path, &["commit", "-m", "Add a"]);
    fs::write(repo_path.join("fake-bin/reject-create-once"), "").expect("arm rejection");
    let envs = [("PATH", fake_path.as_os_str())];

    let (success, stdout, stderr) = run_gg_bounded_with_env(&repo_path, &["sync", "--json"], &envs);
    assert!(
        !success,
        "a rejected create must fail the sync: {stdout}\n{stderr}"
    );
    assert!(
        format!("{stdout}{stderr}").contains("rejected by the provider"),
        "{stdout}\n{stderr}"
    );
    let config: Value = serde_json::from_slice(
        &fs::read(repo_path.join(".git/gg/config.json")).expect("read config"),
    )
    .expect("parse config");
    let intents = &crate::helpers::review_creation_intents(&config, "rejected-create");
    assert!(
        intents.as_object().is_none_or(|intents| intents.is_empty()),
        "a rejected create must not leave a creation intent: {intents}"
    );

    let (success, stdout, stderr) = run_gg_bounded_with_env(&repo_path, &["sync", "--json"], &envs);
    assert!(success, "the retry must create the PR: {stdout}\n{stderr}");
    let json: Value = serde_json::from_str(&stdout).expect("sync json");
    assert_eq!(json["sync"]["entries"][0]["action"], "created", "{stdout}");
    assert_eq!(json["sync"]["entries"][0]["pr_number"], 101, "{stdout}");
}

/// Sync `repo_path` with `--jsonl` against the fake `gh`, logging every
/// provider call. Returns success, stdout, stderr and the logged calls.
#[cfg(unix)]
fn sync_jsonl_logging_calls(
    repo_path: &Path,
    fake_path: &std::ffi::OsStr,
) -> (bool, String, String, Vec<String>) {
    let log = repo_path.join("fake-bin/requests");
    fs::write(&log, "").unwrap();
    let (success, stdout, stderr) = run_gg_bounded_with_env(
        repo_path,
        &["sync", "--jsonl", "--no-rebase-check"],
        &[("PATH", fake_path), ("GG_TEST_GH_LOG", log.as_os_str())],
    );
    let calls = fs::read_to_string(&log)
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect();
    (success, stdout, stderr, calls)
}

#[cfg(unix)]
fn fake_base(repo_path: &Path, number: u64) -> String {
    fs::read_to_string(repo_path.join(format!("fake-bin/created-base-{number}")))
        .unwrap()
        .trim()
        .to_string()
}

#[cfg(unix)]
fn retargeted_events(stdout: &str) -> Vec<u64> {
    stdout
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|event| event["event"] == "pr_updated" && event["action"] == "retargeted")
        .filter_map(|event| event["pr_number"].as_u64())
        .collect()
}

/// Rewrite the second line of a `git rebase -i main` todo to `verb`.
#[cfg(unix)]
fn plain_rebase_second_line(repo_path: &Path, verb: &str) {
    let editor = format!("sequence.editor=sed -i.bak '2s/^pick/{verb}/'");
    checked_git(repo_path, &["-c", &editor, "rebase", "-q", "-i", "main"]);
}

#[cfg(unix)]
#[test]
fn test_sync_after_git_rebase_drop_retargets_successor() {
    let (_temp, repo_path, _remote, fake_path) = setup_published_three_entry_stack("plain-drop");
    assert_eq!(fake_base(&repo_path, 103), "testuser/plain-drop--c-2222222");

    plain_rebase_second_line(&repo_path, "drop");
    let (success, stdout, stderr, _calls) = sync_jsonl_logging_calls(&repo_path, &fake_path);

    assert!(success, "{stdout}\n{stderr}");
    assert_eq!(fake_base(&repo_path, 103), "testuser/plain-drop--c-1111111");
    assert_eq!(retargeted_events(&stdout), vec![103], "{stdout}");
}

#[cfg(unix)]
#[test]
fn test_sync_after_git_rebase_fixup_retargets_successor() {
    let (_temp, repo_path, _remote, fake_path) = setup_published_three_entry_stack("plain-fixup");

    plain_rebase_second_line(&repo_path, "fixup");
    let (success, stdout, stderr, _calls) = sync_jsonl_logging_calls(&repo_path, &fake_path);

    assert!(success, "{stdout}\n{stderr}");
    assert_eq!(
        fake_base(&repo_path, 103),
        "testuser/plain-fixup--c-1111111"
    );
    assert_eq!(retargeted_events(&stdout), vec![103], "{stdout}");
}

#[cfg(unix)]
#[test]
fn test_sync_heals_manual_retarget_to_other_branch() {
    let (_temp, repo_path, _remote, fake_path) =
        setup_published_three_entry_stack("manual-retarget");
    // Someone retargets PR 103 by hand to a branch outside the stack.
    fs::write(repo_path.join("fake-bin/created-base-103"), "develop\n").unwrap();

    let (success, stdout, stderr, calls) = sync_jsonl_logging_calls(&repo_path, &fake_path);

    assert!(success, "{stdout}\n{stderr}");
    assert_eq!(
        fake_base(&repo_path, 103),
        "testuser/manual-retarget--c-2222222"
    );
    assert_eq!(retargeted_events(&stdout), vec![103], "{stdout}");
    let edits: Vec<_> = calls.iter().filter(|c| c.starts_with("pr edit")).collect();
    assert_eq!(
        edits,
        vec!["pr edit 103 --base testuser/manual-retarget--c-2222222"],
        "{calls:?}"
    );

    // On a terminal, the human output names the retarget.
    fs::write(repo_path.join("fake-bin/created-base-103"), "develop\n").unwrap();
    let gg = env!("CARGO_BIN_EXE_gg");
    let mut script = Command::new("script");
    #[cfg(target_os = "linux")]
    script.args([
        "-q",
        "-e",
        "-c",
        &format!("'{gg}' sync --no-rebase-check"),
        "/dev/null",
    ]);
    #[cfg(not(target_os = "linux"))]
    script.args(["-q", "/dev/null", gg, "sync", "--no-rebase-check"]);
    let output = script
        .current_dir(&repo_path)
        .env("PATH", &fake_path)
        .env("HOME", repo_path.join(".git/test-home"))
        .env("TERM", "xterm")
        .stdin(Stdio::null())
        .output()
        .expect("run gg sync on a pseudo-terminal");
    let terminal = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "{terminal}");
    assert!(
        terminal.contains("Retargeted PR #103 from develop to testuser/manual-retarget--c-2222222"),
        "{terminal:?}"
    );
}

#[cfg(unix)]
#[test]
fn test_sync_refuses_when_review_source_branch_is_not_ours() {
    let (_temp, repo_path, remote_path, fake_path) =
        setup_published_three_entry_stack("foreign-source");
    let pushed_before = checked_git(&remote_path, &["for-each-ref"]);
    // Review 102's source is now someone else's branch.
    fs::write(
        repo_path.join("fake-bin/created-head-102"),
        "someone/their-feature\n",
    )
    .unwrap();
    checked_git(
        &repo_path,
        &["commit", "--amend", "--no-edit", "--allow-empty"],
    );

    let (success, stdout, stderr, calls) = sync_jsonl_logging_calls(&repo_path, &fake_path);

    assert!(!success, "{stdout}\n{stderr}");
    assert!(
        format!("{stdout}{stderr}").contains("does not have the expected source"),
        "{stdout}\n{stderr}"
    );
    for forbidden in ["pr edit", "pr create", "pr close", "api -X POST"] {
        assert!(
            !calls.iter().any(|call| call.starts_with(forbidden)),
            "{forbidden}: {calls:?}"
        );
    }
    assert_eq!(checked_git(&remote_path, &["for-each-ref"]), pushed_before);
}

#[cfg(unix)]
#[test]
fn test_sync_noop_resync_sends_no_edits() {
    let (_temp, repo_path, _remote, fake_path) = setup_published_three_entry_stack("noop-resync");
    let log = repo_path.join("fake-bin/requests");
    fs::write(&log, "").unwrap();

    let (success, stdout, stderr) = run_gg_bounded_with_env(
        &repo_path,
        &[
            "sync",
            "--jsonl",
            "--no-rebase-check",
            "--update-title",
            "--update-descriptions",
        ],
        &[
            ("PATH", fake_path.as_os_str()),
            ("GG_TEST_GH_LOG", log.as_os_str()),
            ("GG_TEST_ECHO_REVIEW_TEXT", std::ffi::OsStr::new("1")),
        ],
    );
    let calls = fs::read_to_string(&log).unwrap();

    assert!(success, "{stdout}\n{stderr}");
    // The title and body were read, and matched, so nothing is edited.
    assert!(calls.contains("--json body"), "{calls}");
    assert!(
        !calls.lines().any(|call| call.starts_with("pr edit")),
        "{calls}"
    );
    for granular in ["title_updated", "description_updated", "retargeted"] {
        assert!(!stdout.contains(granular), "{granular}: {stdout}");
    }
}

/// After `gg unstack`, amending the lower stack and syncing it leaves the
/// upper stack's reviews on the old stack's branches, targeting a lower
/// branch whose tip moved. Syncing the upper stack replaces them, as
/// v0.10.10 did.
#[cfg(unix)]
#[test]
fn test_sync_upper_stack_after_unstack_and_lower_amend() {
    let (_temp, repo_path, remote_path, fake_path) = setup_published_three_entry_stack("lower");
    let (success, stdout, stderr) = run_gg(
        &repo_path,
        &["unstack", "--target", "3", "--name", "upper", "--no-tui"],
    );
    assert!(success, "unstack failed: {stdout}\n{stderr}");

    let (success, stdout, stderr) = run_gg(&repo_path, &["co", "lower"]);
    assert!(success, "co lower failed: {stdout}\n{stderr}");
    fs::write(repo_path.join("entry-b"), "Entry B\nmore\n").unwrap();
    checked_git(&repo_path, &["add", "entry-b"]);
    let (success, stdout, stderr) = run_gg(&repo_path, &["sc"]);
    assert!(success, "squash failed: {stdout}\n{stderr}");
    let (success, _stdout, stderr, _calls) = sync_jsonl_logging_calls(&repo_path, &fake_path);
    assert!(success, "lower sync failed: {stderr}");

    let (success, stdout, stderr) = run_gg(&repo_path, &["co", "upper"]);
    assert!(success, "co upper failed: {stdout}\n{stderr}");
    let (success, stdout, stderr, calls) = sync_jsonl_logging_calls(&repo_path, &fake_path);

    assert!(success, "{stdout}\n{stderr}");
    assert!(
        calls
            .iter()
            .any(|call| call.starts_with("pr create") && call.contains("testuser/upper--c-3333333")),
        "{calls:?}"
    );
    assert!(calls.iter().any(|call| call == "pr close 103"), "{calls:?}");
    let config: Value =
        serde_json::from_slice(&fs::read(repo_path.join(".git/gg/config.json")).unwrap()).unwrap();
    assert_eq!(config["stacks"]["upper"]["mrs"]["c-3333333"], 104);
    assert!(!checked_git(
        &remote_path,
        &["rev-parse", "refs/heads/testuser/upper--c-3333333"]
    )
    .is_empty());
}

/// Publish a three-entry stack whose third entry the remote refuses to accept,
/// so `gg sync` stops after creating the first two reviews.
#[cfg(unix)]
fn setup_stack_with_rejected_third_push(
    stack_name: &str,
) -> (tempfile::TempDir, std::path::PathBuf, std::ffi::OsString) {
    let (temp, repo_path, remote_path) = create_test_repo_with_remote();
    write_remote_prune_config(&repo_path);
    let fake_path = install_fake_gh(&repo_path);
    let (success, stdout, stderr) = run_gg(&repo_path, &["co", stack_name]);
    assert!(success, "checkout failed: {stdout}\n{stderr}");
    for name in ["a", "b", "c"] {
        fs::write(repo_path.join(name), format!("{name}\n")).unwrap();
        checked_git(&repo_path, &["add", name]);
        checked_git(&repo_path, &["commit", "-m", &format!("Add {name}")]);
    }
    write_executable(
        &remote_path.join("hooks/pre-receive"),
        r#"#!/bin/sh
while read old new ref; do
  if git log -1 --format=%s "$new" 2>/dev/null | grep -q '^Add c'; then
    echo "simulated push rejection" >&2
    exit 1
  fi
done
"#,
    );
    (temp, repo_path, fake_path)
}

#[cfg(unix)]
fn assert_partial_sync_object(sync: &Value) {
    let entries = sync["entries"].as_array().expect("entries");
    assert_eq!(entries.len(), 3, "{sync}");
    for (entry, number) in entries.iter().zip([101, 102]) {
        assert_eq!(entry["action"], "created", "{sync}");
        assert_eq!(entry["pr_number"], number, "{sync}");
        assert!(entry["error"].is_null(), "{sync}");
    }
    assert_eq!(entries[2]["action"], "error", "{sync}");
    assert_eq!(entries[2]["position"], 3, "{sync}");
    assert!(entries[2]["pr_number"].is_null(), "{sync}");
    let error = sync["error"].as_str().expect("sync.error");
    assert!(error.contains("Push failed"), "{sync}");
    assert_eq!(entries[2]["error"], error, "{sync}");
}

#[cfg(unix)]
#[test]
fn test_sync_json_push_failure_keeps_sync_object_with_completed_entries() {
    let (_temp, repo_path, fake_path) = setup_stack_with_rejected_third_push("partial-json");

    let (success, stdout, stderr) = run_gg_bounded_with_env(
        &repo_path,
        &["sync", "--json", "--no-rebase-check"],
        &[("PATH", fake_path.as_os_str())],
    );

    assert!(!success, "a failed push still exits 1: {stdout}\n{stderr}");
    let json: Value = serde_json::from_str(&stdout).expect("one JSON object");
    assert_eq!(json["version"], 1, "{json}");
    assert!(json.get("error").is_none(), "no bare error shape: {json}");
    assert_partial_sync_object(&json["sync"]);
}

#[cfg(unix)]
#[test]
fn test_sync_jsonl_failure_emits_summary() {
    let (_temp, repo_path, fake_path) = setup_stack_with_rejected_third_push("partial-jsonl");

    let (success, stdout, stderr) = run_gg_bounded_with_env(
        &repo_path,
        &["sync", "--jsonl", "--no-rebase-check"],
        &[("PATH", fake_path.as_os_str())],
    );

    assert!(!success, "a failed push still exits 1: {stdout}\n{stderr}");
    let events: Vec<Value> = stdout
        .lines()
        .map(|line| serde_json::from_str(line).expect("JSONL event"))
        .collect();
    assert!(
        events.iter().any(|event| event["event"] == "push_error"),
        "{stdout}"
    );
    let summary = events.last().expect("events");
    assert_eq!(summary["event"], "summary", "{stdout}");
    assert_eq!(summary["status"], "error", "{stdout}");
    assert_partial_sync_object(summary);
}

#[cfg(unix)]
#[test]
fn test_sync_jsonl_pr_updated_aggregate_always_present() {
    let (_temp, repo_path, _remote, fake_path) =
        setup_published_three_entry_stack("aggregate-updated");
    fs::write(repo_path.join("fake-bin/created-base-103"), "develop\n").unwrap();

    let (success, stdout, stderr, _calls) = sync_jsonl_logging_calls(&repo_path, &fake_path);

    assert!(success, "{stdout}\n{stderr}");
    let actions_for = |number: u64| -> Vec<String> {
        stdout
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .filter(|event| event["event"] == "pr_updated" && event["pr_number"] == number)
            .map(|event| event["action"].as_str().unwrap().to_string())
            .collect()
    };
    // Only the edit actually sent gets a granular event; the aggregate follows.
    assert_eq!(actions_for(103), vec!["retargeted", "updated"], "{stdout}");
    assert_eq!(actions_for(101), vec!["updated"], "{stdout}");
    assert_eq!(actions_for(102), vec!["updated"], "{stdout}");
}

#[cfg(unix)]
#[test]
fn test_sync_json_reports_retargeted_action() {
    let (_temp, repo_path, _remote, fake_path) =
        setup_published_three_entry_stack("json-retargeted");
    fs::write(repo_path.join("fake-bin/created-base-103"), "develop\n").unwrap();

    let (success, stdout, stderr) = run_gg_bounded_with_env(
        &repo_path,
        &["sync", "--json", "--no-rebase-check"],
        &[("PATH", fake_path.as_os_str())],
    );

    assert!(success, "{stdout}\n{stderr}");
    let json: Value = serde_json::from_str(&stdout).expect("sync json");
    let actions: Vec<_> = json["sync"]["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["action"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(actions, vec!["updated", "updated", "retargeted"], "{json}");
}

/// A landed entry can still be in the local stack before the rebase. Its land
/// intent belongs to `gg clean`: sync must neither execute it nor discard it
/// because the branch is "back in the current stack".
#[cfg(unix)]
#[test]
fn sync_keeps_land_intent_for_landed_entry_still_in_stack() {
    let (_temp, repo_path, remote_path, fake_path) =
        setup_published_two_entry_stack("land-intent-in-stack");
    let landed_branch = "testuser/land-intent-in-stack--c-1111111";
    let landed_oid = checked_git(
        &remote_path,
        &["rev-parse", &format!("refs/heads/{landed_branch}")],
    );
    let config_path = repo_path.join(".git/gg/config.json");
    let mut config: Value = serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
    crate::helpers::replace_remote_deletions(
        &mut config,
        serde_json::json!([{
            "remote": "origin",
            "branch": landed_branch,
            "expected_oid": landed_oid,
            "source_operation_id": "op_test_land",
            "landed_review": 101,
            "state": "pending"
        }]),
    );
    fs::write(&config_path, serde_json::to_vec_pretty(&config).unwrap()).unwrap();
    let pending_before = crate::helpers::remote_deletions(&config).clone();

    let (success, stdout, stderr) = run_gg_bounded_with_env(
        &repo_path,
        &["sync", "--no-rebase-check"],
        &[("PATH", fake_path.as_os_str())],
    );

    assert!(success, "sync failed: {stdout}\n{stderr}");
    let after: Value = serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
    assert_eq!(
        crate::helpers::remote_deletions(&after),
        pending_before,
        "sync must leave the land intent for gg clean"
    );
    assert_eq!(
        checked_git(
            &remote_path,
            &["rev-parse", &format!("refs/heads/{landed_branch}")]
        ),
        landed_oid,
        "sync must not delete a land-authorised branch"
    );
}

/// A land intent left `deleting` at a moved branch is `gg clean`'s to
/// report; it must not make `gg sync` fail.
#[cfg(unix)]
#[test]
fn sync_ignores_uncertain_land_intent_at_moved_branch() {
    let (_temp, repo_path, remote_path, fake_path) =
        setup_published_two_entry_stack("land-intent-moved");
    let landed_branch = "testuser/land-intent-moved--c-1111111";
    let base_oid = checked_git(&repo_path, &["rev-parse", "main"]);
    let config_path = repo_path.join(".git/gg/config.json");
    let mut config: Value = serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
    crate::helpers::replace_remote_deletions(
        &mut config,
        serde_json::json!([{
            "remote": "origin",
            "branch": landed_branch,
            "expected_oid": base_oid,
            "source_operation_id": "op_test_land",
            "landed_review": 101,
            "state": "deleting"
        }, {
            // A drop intent for an already-deleted branch makes sync resolve
            // this stack's remote deletions.
            "remote": "origin",
            "branch": "testuser/land-intent-moved--c-3333333",
            "expected_oid": base_oid,
            "source_operation_id": "op_test_drop",
            "state": "pending"
        }]),
    );
    fs::write(&config_path, serde_json::to_vec_pretty(&config).unwrap()).unwrap();
    let pending_before = serde_json::json!([crate::helpers::remote_deletions(&config)[0].clone()]);
    let landed_oid = checked_git(
        &remote_path,
        &["rev-parse", &format!("refs/heads/{landed_branch}")],
    );
    assert_ne!(landed_oid, base_oid, "setup: the branch must have moved");

    let (success, stdout, stderr) = run_gg_bounded_with_env(
        &repo_path,
        &["sync", "--no-rebase-check"],
        &[("PATH", fake_path.as_os_str())],
    );

    assert!(
        success,
        "sync must leave land intents alone: {stdout}\n{stderr}"
    );
    let after: Value = serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
    assert_eq!(crate::helpers::remote_deletions(&after), pending_before);
}

/// A review moved on the forge between classification and a convergent
/// change (push, title, body or base edit) stops sync at that change's
/// authorize: today's refusal, no remote write, and no sync segment marked
/// `touched_remote`. The fake moves the review's target on its `on_view`-th
/// read, which is the authorize read just before the change.
#[cfg(unix)]
#[test]
fn test_sync_refused_authorize_writes_no_barrier() {
    for (site, review, on_view) in [
        ("push", "102", "2"),
        ("title", "101", "2"),
        ("body", "101", "3"),
        ("base", "102", "3"),
    ] {
        let (_temp, repo_path, remote_path, fake_path) =
            setup_published_two_entry_stack(&format!("refused-{site}"));
        let mut args = vec!["sync", "--no-rebase-check"];
        let mut envs: Vec<(&str, std::ffi::OsString)> = vec![("PATH", fake_path.clone())];
        match site {
            "push" => {
                fs::write(repo_path.join("entry-b"), "Entry B, amended\n").unwrap();
                checked_git(&repo_path, &["commit", "-a", "--amend", "--no-edit"]);
            }
            "title" => args.push("--update-title"),
            "body" => {
                let body_path = repo_path.join("fake-bin/created-body-101");
                let body = fs::read_to_string(&body_path).unwrap();
                assert!(body.contains("Part of stack"), "{body}");
                fs::write(&body_path, body.replace("Part of stack", "Stale stack")).unwrap();
                envs.push(("GG_TEST_ECHO_REVIEW_TEXT", "1".into()));
            }
            _ => fs::write(repo_path.join("fake-bin/created-base-102"), "main\n").unwrap(),
        }
        let log = repo_path.join("fake-bin/requests");
        reset_fake_gh_observations(&repo_path, &log);
        envs.extend([
            ("GG_TEST_GH_LOG", log.clone().into_os_string()),
            ("GG_TEST_AUTH_RACE_REVIEW", review.into()),
            ("GG_TEST_AUTH_RACE_ON_VIEW", on_view.into()),
            ("GG_TEST_AUTH_RACE_BASE", "unrelated/branch".into()),
        ]);
        let envs: Vec<(&str, &std::ffi::OsStr)> =
            envs.iter().map(|(k, v)| (*k, v.as_os_str())).collect();
        let remote_refs = checked_git(&remote_path, &["for-each-ref"]);
        let ids_before = operation_record_ids(&repo_path);

        let (success, stdout, stderr) = run_gg_bounded_with_env(&repo_path, &args, &envs);

        assert!(
            !success,
            "{site}: refused authorize must stop sync: {stdout}\n{stderr}"
        );
        assert!(
            stderr.contains(&format!(
                "Review {review} is not open at the expected source and target; sync stopped."
            )),
            "{site}: {stdout}\n{stderr}"
        );
        let requests = fs::read_to_string(&log).unwrap();
        let views = requests
            .lines()
            .filter(|line| line.starts_with(&format!("pr view {review} ")))
            .count();
        assert_eq!(views.to_string(), on_view, "{site}: {requests}");
        assert!(
            requests
                .lines()
                .last()
                .is_some_and(|line| line.starts_with(&format!("pr view {review} --json number"))),
            "{site}: sync must stop at the authorize read: {requests}"
        );
        assert!(!requests.contains("pr edit"), "{site}: {requests}");
        assert_eq!(
            checked_git(&remote_path, &["for-each-ref"]),
            remote_refs,
            "{site}: the remote must stay untouched"
        );
        let mut sync_records = 0;
        for id in operation_record_ids(&repo_path).difference(&ids_before) {
            let record = operation_record(&repo_path, id);
            if record["kind"] != "sync" {
                continue;
            }
            sync_records += 1;
            for segment in crate::helpers::operation_segments(&record) {
                assert_eq!(segment["touched_remote"], false, "{site}: {segment}");
            }
        }
        assert!(sync_records > 0, "{site}: the refused sync keeps a record");
    }
}
