use crate::helpers::{
    create_test_repo_with_remote, publish_migrated_review_provenance, run_gg, run_gg_with_env,
    run_git, ProcessGroupGuard,
};

use serde_json::Value;
use std::ffi::{OsStr, OsString};
use std::fs;
#[cfg(unix)]
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::process::{Command, Stdio};
#[cfg(unix)]
use std::time::{Duration, Instant};

#[cfg(unix)]
use std::os::unix::{fs::PermissionsExt, net::UnixStream};

struct GithubStackFixture {
    _temp_dir: tempfile::TempDir,
    repo_path: PathBuf,
    fake_log: PathBuf,
    path_env: OsString,
}

impl GithubStackFixture {
    fn env(&self) -> Vec<(&str, &OsStr)> {
        vec![
            ("PATH", self.path_env.as_os_str()),
            ("GG_FAKE_GH_LOG", self.fake_log.as_os_str()),
        ]
    }

    fn log(&self) -> String {
        fs::read_to_string(&self.fake_log).unwrap_or_default()
    }

    fn link_lines(&self) -> Vec<String> {
        self.log()
            .lines()
            .filter(|line| line.starts_with("stack link"))
            .map(ToString::to_string)
            .collect()
    }

    fn set_stack_response(&self, name: &str, json: &str) -> PathBuf {
        let path = self.repo_path.join(name);
        fs::write(&path, json).expect("failed to write fake stack response");
        path
    }

    fn set_link_failure(&self, message: &str) -> PathBuf {
        let path = self.repo_path.join("fake-link-failure");
        fs::write(&path, message).expect("failed to write fake link failure");
        path
    }
}

fn operation_record(repo: &Path, id: &str) -> Value {
    serde_json::from_slice(
        &fs::read(repo.join(".git/gg/operations").join(format!("{id}.json")))
            .expect("read exact operation record"),
    )
    .expect("parse exact operation record")
}

fn setup_fixture(mode: &str) -> GithubStackFixture {
    let (temp_dir, repo_path, _remote_path) = create_test_repo_with_remote();

    let gg_dir = repo_path.join(".git/gg");
    fs::create_dir_all(&gg_dir).expect("failed to create gg dir");

    fs::write(
        gg_dir.join("config.json"),
        format!(
            r#"{{
  "defaults": {{
    "branch_username": "testuser",
    "provider": "github",
    "base": "main",
    "sync_behind_threshold": 0,
    "sync_update_descriptions": false,
    "github": {{ "stacks_integration": "{mode}" }}
  }}
}}"#
        ),
    )
    .expect("failed to write config");

    let (success, _, stderr) = run_gg(&repo_path, &["co", "native-stack"]);
    assert!(success, "failed to create stack: {stderr}");

    fs::write(repo_path.join("one.txt"), "one\n").expect("failed to write one");
    run_git(&repo_path, &["add", "one.txt"]);
    run_git(
        &repo_path,
        &["commit", "-m", "Entry one\n\nGG-ID: c-1111111"],
    );

    fs::write(repo_path.join("two.txt"), "two\n").expect("failed to write two");
    run_git(&repo_path, &["add", "two.txt"]);
    run_git(
        &repo_path,
        &[
            "commit",
            "-m",
            "Entry two\n\nGG-ID: c-2222222\nGG-Parent: c-1111111",
        ],
    );

    fs::write(
        gg_dir.join("config.json"),
        format!(
            r#"{{
  "defaults": {{
    "branch_username": "testuser",
    "provider": "github",
    "base": "main",
    "sync_behind_threshold": 0,
    "sync_update_descriptions": false,
    "github": {{ "stacks_integration": "{mode}" }}
  }},
  "stacks": {{
    "native-stack": {{
      "base": "main",
      "mrs": {{
        "c-1111111": 41,
        "c-2222222": 42
      }}
    }}
  }}
}}"#
        ),
    )
    .expect("failed to write mapped config");

    let fake_bin = repo_path.join("fake-bin");
    fs::create_dir_all(&fake_bin).expect("failed to create fake-bin");
    let fake_log = repo_path.join("fake-gh.log");
    fs::write(&fake_log, "").expect("failed to create fake log");
    write_fake_gh(&fake_bin.join("gh"));

    let old_path = std::env::var_os("PATH").unwrap_or_default();
    let mut path_env = OsString::from(fake_bin.as_os_str());
    path_env.push(":");
    path_env.push(old_path);

    GithubStackFixture {
        _temp_dir: temp_dir,
        repo_path,
        fake_log,
        path_env,
    }
}

fn write_fake_gh(path: &Path) {
    fs::write(
        path,
        r#"#!/bin/sh
set -eu
echo "$@" >> "$GG_FAKE_GH_LOG"

if [ "$1" = "--version" ]; then
  echo "gh version 2.97.0"
  exit 0
fi

if [ "$1" = "auth" ] && [ "$2" = "status" ]; then
  exit 0
fi

if [ "$1" = "pr" ] && [ "$2" = "view" ]; then
  view_count_file="$GG_FAKE_GH_LOG.view$3"
  view_count=$(cat "$view_count_file" 2>/dev/null || echo 0)
  view_count=$((view_count + 1))
  echo "$view_count" > "$view_count_file"
  if [ "$3" = "42" ] && [ -n "${GG_FAKE_PR_VIEW_42_FAIL:-}" ]; then
    echo "failed to view PR #42" >&2
    exit 1
  fi
  if [ "$3" = "42" ] && [ -n "${GG_FAKE_PR_VIEW_42_FAIL_BEFORE_LINK:-}" ] && [ "$view_count" -gt 3 ]; then
    echo "failed fresh view of PR #42" >&2
    exit 1
  fi
  case "$3" in
    41)
      echo '{"number":41,"title":"Entry one","state":"OPEN","url":"https://github.com/test/repo/pull/41","headRefName":"testuser/native-stack--c-1111111","baseRefName":"main","isDraft":false,"mergeable":"MERGEABLE","reviews":[]}'
      exit 0
      ;;
    42)
      if [ -n "${GG_FAKE_PR_VIEW_42_OLD_HEAD:-}" ]; then
        echo '{"number":42,"title":"Entry two","state":"OPEN","url":"https://github.com/test/repo/pull/42","headRefName":"testuser/old-stack--c-2222222","baseRefName":"testuser/old-stack--c-1111111","isDraft":false,"mergeable":"MERGEABLE","reviews":[]}'
        exit 0
      fi
      if [ -n "${GG_FAKE_PR_VIEW_42_STALE_BEFORE_LINK:-}" ] && [ "$view_count" -gt 3 ]; then
        echo '{"number":42,"title":"Entry two","state":"CLOSED","url":"https://github.com/test/repo/pull/42","headRefName":"testuser/native-stack--c-2222222","baseRefName":"testuser/native-stack--c-1111111","isDraft":false,"mergeable":"MERGEABLE","reviews":[]}'
        exit 0
      fi
      base_42=testuser/native-stack--c-1111111
      if [ -n "${GG_FAKE_PR_VIEW_42_BASE_MAIN:-}" ]; then
        base_42=$(cat "$GG_FAKE_GH_LOG.base42" 2>/dev/null || echo main)
      fi
      echo '{"number":42,"title":"Entry two","state":"OPEN","url":"https://github.com/test/repo/pull/42","headRefName":"testuser/native-stack--c-2222222","baseRefName":"'"$base_42"'","isDraft":false,"mergeable":"MERGEABLE","reviews":[]}'
      exit 0
      ;;
  esac
fi

if [ "$1" = "pr" ] && [ "$2" = "create" ]; then
  if [ -n "${GG_FAKE_PR_CREATE_FAIL:-}" ]; then
    echo "failed to create replacement PR" >&2
    exit 1
  fi
  echo "https://github.com/test/repo/pull/99"
  exit 0
fi

if [ "$1" = "pr" ] && [ "$2" = "edit" ]; then
  if [ -n "${GG_FAKE_PR_EDIT_FAIL:-}" ]; then
    echo "failed to update PR base" >&2
    exit 1
  fi
  if [ -n "${GG_FAKE_PR_EDIT_STACKED:-}" ] && [ "$4" = "--base" ]; then
    echo "GraphQL: Cannot change the base branch because the pull request is part of a stack. (updatePullRequest)" >&2
    exit 1
  fi
  if [ "$4" = "--base" ]; then
    echo "$5" > "$GG_FAKE_GH_LOG.base$3"
  fi
  exit 0
fi

if [ "$1" = "api" ] && printf '%s' "$2" | grep -q '/issues/'; then
  echo '[]'
  exit 0
fi

if [ "$1" = "api" ] && printf '%s' "$2" | grep -q '/stacks?pull_request='; then
  if [ -n "${GG_FAKE_STACK_404:-}" ]; then
    echo 'gh: HTTP 404: Not Found' >&2
    exit 1
  fi
  if [ "$2" = "repos/{owner}/{repo}/stacks?pull_request=41" ] && [ -n "${GG_FAKE_STACK_AFTER_41:-}" ] && [ -f "${GG_FAKE_STACK_AFTER_41}" ] && [ -n "${GG_FAKE_LINKED_FILE:-}" ] && [ -f "${GG_FAKE_LINKED_FILE}" ]; then
    cat "${GG_FAKE_STACK_AFTER_41}"
    exit 0
  fi
  if [ -n "${GG_FAKE_STACK_RESPONSE:-}" ] && [ -f "${GG_FAKE_STACK_RESPONSE}" ]; then
    cat "${GG_FAKE_STACK_RESPONSE}"
    exit 0
  fi
  echo '[]'
  exit 0
fi

if [ "$1" = "stack" ] && [ "$2" = "--version" ]; then
  if [ -n "${GG_FAKE_STACK_VERSION_EXIT:-}" ]; then
    exit "$GG_FAKE_STACK_VERSION_EXIT"
  fi
  echo "gh stack version ${GG_FAKE_STACK_VERSION:-0.1.0}"
  exit 0
fi

if [ "$1" = "stack" ] && [ "$2" = "link" ]; then
  if [ -n "${GG_FAKE_LINK_FAILURE:-}" ]; then
    cat "${GG_FAKE_LINK_FAILURE}" >&2
    exit 1
  fi
  if [ -n "${GG_FAKE_BLOCK_LINK:-}" ]; then
    pending=''
    for record in "$GG_TEST_GIT_DIR/gg/operations/"*.json; do
      grep -q '"status": "pending"' "$record" || continue
      [ -z "$pending" ] || { echo 'multiple pending operations' >&2; exit 1; }
      pending=$(basename "$record" .json)
    done
    [ -n "$pending" ] || { echo 'missing pending operation' >&2; exit 1; }
    printf '%s\n' "$pending" > "$GG_FAKE_LINK_OPERATION_ID"
    touch "$GG_FAKE_BLOCK_LINK"
    while [ ! -f "$GG_FAKE_RELEASE_LINK" ]; do sleep 0.01; done
  fi
  if [ -n "${GG_FAKE_LINKED_FILE:-}" ]; then
    echo linked > "${GG_FAKE_LINKED_FILE}"
  fi
  exit 0
fi

echo "unexpected gh invocation: $@" >&2
exit 1
"#,
    )
    .expect("failed to write fake gh");

    #[cfg(unix)]
    {
        let mut perms = fs::metadata(path)
            .expect("failed to stat fake gh")
            .permissions();
        perms.set_mode(0o755);
        fs::set_permissions(path, perms).expect("failed to chmod fake gh");
    }
}

fn stack_created_json() -> &'static str {
    r#"[{"number":7,"pull_requests":[
{"number":41,"state":"open","draft":false,"merged_at":null},
{"number":42,"state":"open","draft":false,"merged_at":null}
]}]"#
}

fn stack_prefix_json() -> &'static str {
    r#"[{"number":7,"pull_requests":[
{"number":40,"state":"closed","draft":false,"merged_at":"2026-07-01T00:00:00Z"},
{"number":41,"state":"open","draft":false,"merged_at":null}
]}]"#
}

fn stack_diverged_json() -> &'static str {
    r#"[{"number":7,"pull_requests":[
{"number":42,"state":"open","draft":false,"merged_at":null},
{"number":41,"state":"open","draft":false,"merged_at":null}
]}]"#
}

fn run_sync_json(
    fixture: &GithubStackFixture,
    extra_env: &[(&str, &OsStr)],
) -> (bool, String, String) {
    let mut env = fixture.env();
    env.extend_from_slice(extra_env);
    run_gg_with_env(
        &fixture.repo_path,
        &["sync", "--json", "--no-rebase-check"],
        &env,
    )
}

#[test]
fn sync_stack_link_revalidates_lookup_and_stale_state() {
    for (env_name, expected_error) in [
        (
            "GG_FAKE_PR_VIEW_42_FAIL_BEFORE_LINK",
            "failed fresh view of PR #42",
        ),
        (
            "GG_FAKE_PR_VIEW_42_STALE_BEFORE_LINK",
            "expected source and target",
        ),
    ] {
        let fixture = setup_fixture("auto");
        let (success, stdout, stderr) = run_sync_json(&fixture, &[(env_name, OsStr::new("1"))]);
        let view_count = fs::read_to_string(format!("{}.view42", fixture.fake_log.display()))
            .unwrap_or_default();

        assert!(
            !success,
            "{env_name}: stale stack link succeeded: {stdout}\n{stderr}"
        );
        assert!(
            format!("{stdout}{stderr}").contains(expected_error),
            "{env_name}: {stdout}\n{stderr}"
        );
        assert!(fixture.link_lines().is_empty(), "{env_name}");
        assert_eq!(view_count.trim(), "4", "{env_name}");
    }
}

#[test]
fn sync_json_creates_native_stack_with_exact_pr_order() {
    let fixture = setup_fixture("auto");
    let after = fixture.set_stack_response("stack-after.json", stack_created_json());
    let linked = fixture.repo_path.join("fake-linked");
    let (success, stdout, stderr) = run_sync_json(
        &fixture,
        &[
            ("GG_FAKE_STACK_AFTER_41", after.as_os_str()),
            ("GG_FAKE_LINKED_FILE", linked.as_os_str()),
        ],
    );
    assert!(success, "sync failed\nstdout:{stdout}\nstderr:{stderr}");
    assert!(stderr.trim().is_empty(), "stderr should be empty: {stderr}");

    let value: Value = serde_json::from_str(&stdout).expect("sync should emit JSON");
    let stack = &value["sync"]["github_stack"];
    assert_eq!(stack["action"], "created");
    assert_eq!(stack["stack_number"], 7);
    assert_eq!(stack["pr_numbers"], serde_json::json!([41, 42]));
    assert_eq!(fixture.link_lines(), vec!["stack link --base main 41 42"]);
}

#[test]
fn sync_jsonl_appends_after_merged_prefix_and_repeats_result_in_summary() {
    let fixture = setup_fixture("auto");
    let prefix = fixture.set_stack_response("stack-prefix.json", stack_prefix_json());
    let mut env = fixture.env();
    env.push(("GG_FAKE_STACK_RESPONSE", prefix.as_os_str()));
    let (success, stdout, stderr) = run_gg_with_env(
        &fixture.repo_path,
        &["sync", "--jsonl", "--no-rebase-check"],
        &env,
    );
    assert!(success, "sync failed\nstdout:{stdout}\nstderr:{stderr}");
    assert!(stderr.trim().is_empty(), "stderr should be empty: {stderr}");

    let events: Vec<Value> = stdout
        .lines()
        .map(|line| serde_json::from_str(line).expect("every JSONL line must parse"))
        .collect();
    let github_event_index = events
        .iter()
        .position(|event| event["event"] == "github_stack")
        .expect("github_stack event should be emitted");
    let summary_index = events
        .iter()
        .position(|event| event["event"] == "summary")
        .expect("summary should be emitted");
    assert!(github_event_index < summary_index);
    assert_eq!(events[github_event_index]["action"], "appended");
    assert_eq!(events[github_event_index]["stack_number"], 7);
    assert_eq!(
        events[summary_index]["github_stack"]["action"],
        events[github_event_index]["action"]
    );
    assert_eq!(
        events[summary_index]["github_stack"]["stack_number"],
        events[github_event_index]["stack_number"]
    );
    assert_eq!(
        events[summary_index]["github_stack"]["pr_numbers"],
        events[github_event_index]["pr_numbers"]
    );
    assert_eq!(fixture.link_lines(), vec!["stack link 7 42"]);
}

#[cfg(unix)]
#[test]
fn jsonl_disconnect_after_native_stack_link_stops_before_navigation_comments() {
    let fixture = setup_fixture("auto");
    let after = fixture.set_stack_response("stack-after.json", stack_created_json());
    let linked = fixture.repo_path.join("fake-linked");
    let block = fixture.repo_path.join("fake-link-started");
    let release = fixture.repo_path.join("release-fake-link");
    let operation_id_path = fixture.repo_path.join("fake-link-operation-id");
    let git_dir = fixture.repo_path.join(".git");

    let (read_stream, write_stream) = UnixStream::pair().unwrap();
    read_stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let stdout_fd: std::os::fd::OwnedFd = write_stream.into();
    let stderr_path = fixture.repo_path.join("native-stack-disconnect-stderr");
    let mut command = Command::new(env!("CARGO_BIN_EXE_gg"));
    command
        .args(["sync", "--jsonl", "--no-rebase-check"])
        .current_dir(&fixture.repo_path)
        .env("PATH", &fixture.path_env)
        .env("GG_FAKE_GH_LOG", &fixture.fake_log)
        .env("GG_FAKE_STACK_AFTER_41", &after)
        .env("GG_FAKE_LINKED_FILE", &linked)
        .env("GG_FAKE_BLOCK_LINK", &block)
        .env("GG_FAKE_RELEASE_LINK", &release)
        .env("GG_FAKE_LINK_OPERATION_ID", &operation_id_path)
        .env("GG_TEST_GIT_DIR", &git_dir)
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
    while !block.exists() {
        if let Some(status) = child.try_wait().unwrap() {
            panic!(
                "sync exited before native stack link ({status}): {}",
                fs::read_to_string(&stderr_path).unwrap_or_default()
            );
        }
        if Instant::now() >= readiness_deadline {
            let _ = fs::write(&release, "release");
            panic!("sync did not reach native stack link");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let operation_id = fs::read_to_string(&operation_id_path)
        .unwrap()
        .trim()
        .to_string();
    let pending = operation_record(&fixture.repo_path, &operation_id);
    assert_eq!(pending["status"], "pending", "{pending}");
    assert_eq!(pending["touched_remote"], true, "{pending}");

    drop(reader);
    fs::write(&release, "release").unwrap();
    let process_deadline = Instant::now() + Duration::from_secs(10);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if Instant::now() >= process_deadline {
            panic!("sync did not stop after native stack checkpoint disconnect");
        }
        std::thread::sleep(Duration::from_millis(10));
    };

    assert!(!status.success(), "closed JSONL consumer must abort sync");
    assert_eq!(fixture.link_lines(), vec!["stack link --base main 41 42"]);
    assert!(
        !fixture.log().contains("/issues/"),
        "navigation-comment mutation followed disconnected native-stack checkpoint: {}",
        fixture.log()
    );
    let record = operation_record(&fixture.repo_path, &operation_id);
    assert_eq!(record["status"], "committed", "{record}");
    assert_eq!(record["touched_remote"], true, "{record}");
}

#[test]
fn sync_until_reports_partial_skip_without_stack_command() {
    let fixture = setup_fixture("auto");
    let env = fixture.env();
    let (success, stdout, stderr) = run_gg_with_env(
        &fixture.repo_path,
        &["sync", "--json", "--until", "1", "--no-rebase-check"],
        &env,
    );
    assert!(success, "sync failed\nstdout:{stdout}\nstderr:{stderr}");
    let value: Value = serde_json::from_str(&stdout).expect("sync should emit JSON");
    assert_eq!(value["sync"]["github_stack"]["reason"], "partial_sync");
    let log = fixture.log();
    assert!(!log.contains("stack --version"));
    assert!(!log.contains("/stacks"));
}

#[test]
fn sync_off_reports_disabled_without_stack_command() {
    let fixture = setup_fixture("off");
    let (success, stdout, stderr) = run_sync_json(&fixture, &[]);
    assert!(success, "sync failed\nstdout:{stdout}\nstderr:{stderr}");
    let value: Value = serde_json::from_str(&stdout).expect("sync should emit JSON");
    assert_eq!(value["sync"]["github_stack"]["reason"], "disabled");
    assert!(!fixture.log().contains("stack --version"));
}

#[test]
fn existing_review_lookup_failure_stops_before_main_loop_mutation() {
    let fixture = setup_fixture("auto");
    let (success, stdout, stderr) =
        run_sync_json(&fixture, &[("GG_FAKE_PR_VIEW_42_FAIL", OsStr::new("1"))]);
    assert!(
        !success,
        "lookup failure must stop sync: {stdout}\n{stderr}"
    );
    assert!(
        format!("{stdout}{stderr}").contains("failed to view PR #42"),
        "{stdout}\n{stderr}"
    );
    let log = fixture.log();
    assert!(!log.contains("pr edit"), "{log}");
    assert!(!log.contains("pr create"), "{log}");
    assert!(!log.contains("stack --version"), "{log}");
    assert!(!log.contains("/stacks"), "{log}");
}

#[test]
fn sync_base_update_failure_stops_without_stack_command() {
    let fixture = setup_fixture("auto");
    let (success, stdout, stderr) = run_sync_json(
        &fixture,
        &[
            ("GG_FAKE_PR_VIEW_42_BASE_MAIN", OsStr::new("1")),
            ("GG_FAKE_PR_EDIT_FAIL", OsStr::new("1")),
        ],
    );
    assert!(!success, "base update failure must stop sync");
    assert!(
        format!("{stdout}{stderr}").contains("failed to update PR base"),
        "{stdout}\n{stderr}"
    );
    let log = fixture.log();
    assert!(log.contains("pr edit 42 --base testuser/native-stack--c-1111111"));
    assert!(!log.contains("stack --version"));
    assert!(!log.contains("/stacks"));
}

#[test]
fn sync_skips_base_edit_when_base_is_unchanged() {
    for args in [
        &["sync", "--json", "--no-rebase-check"][..],
        &["sync", "--json", "--rebase-if-needed"][..],
    ] {
        let fixture = setup_fixture("auto");
        let stack_response = fixture.set_stack_response("stack-created.json", stack_created_json());
        let mut env = fixture.env();
        env.push(("GG_FAKE_STACK_RESPONSE", stack_response.as_os_str()));
        // A PR linked into a native GitHub stack rejects every base edit,
        // including one to its current base.
        env.push(("GG_FAKE_PR_EDIT_STACKED", OsStr::new("1")));
        let (success, stdout, stderr) = run_gg_with_env(&fixture.repo_path, args, &env);
        assert!(success, "{args:?}: {stdout}\n{stderr}");
        let log = fixture.log();
        assert!(!log.contains("pr edit"), "{args:?}: {log}");
    }
}

/// Once a sync has linked the stack, GitHub rejects every base edit on its
/// PRs. A re-sync with nothing to retarget must not send one.
#[test]
fn test_resync_linked_stack_does_not_edit_base() {
    let fixture = setup_fixture("auto");
    let (success, stdout, stderr) = run_sync_json(&fixture, &[]);
    assert!(success, "first sync: {stdout}\n{stderr}");
    assert_eq!(fixture.link_lines(), vec!["stack link --base main 41 42"]);

    let stack_response = fixture.set_stack_response("stack-created.json", stack_created_json());
    let (success, stdout, stderr) = run_sync_json(
        &fixture,
        &[
            ("GG_FAKE_STACK_RESPONSE", stack_response.as_os_str()),
            ("GG_FAKE_PR_EDIT_STACKED", OsStr::new("1")),
        ],
    );
    assert!(success, "re-sync of a linked stack: {stdout}\n{stderr}");
    let log = fixture.log();
    assert!(!log.contains("pr edit"), "{log}");
    assert_eq!(fixture.link_lines().len(), 1, "{log}");
}

#[test]
fn sync_retargets_review_whose_base_changed() {
    let fixture = setup_fixture("auto");
    let (success, stdout, stderr) = run_sync_json(
        &fixture,
        &[("GG_FAKE_PR_VIEW_42_BASE_MAIN", OsStr::new("1"))],
    );
    assert!(success, "{stdout}\n{stderr}");
    let log = fixture.log();
    let base_edits = log
        .lines()
        .filter(|line| line.starts_with("pr edit"))
        .collect::<Vec<_>>();
    assert_eq!(
        base_edits,
        vec!["pr edit 42 --base testuser/native-stack--c-1111111"],
        "{log}"
    );
    assert_eq!(fixture.link_lines(), vec!["stack link --base main 41 42"]);
}

#[test]
fn sync_explains_native_stack_base_rejection() {
    let fixture = setup_fixture("auto");
    let (success, stdout, stderr) = run_sync_json(
        &fixture,
        &[
            ("GG_FAKE_PR_VIEW_42_BASE_MAIN", OsStr::new("1")),
            ("GG_FAKE_PR_EDIT_STACKED", OsStr::new("1")),
        ],
    );
    assert!(!success, "a rejected retarget must stop sync");
    let output = format!("{stdout}{stderr}");
    assert!(
        output.contains("linked into a GitHub stack"),
        "{stdout}\n{stderr}"
    );
    assert!(output.contains("gh stack unstack"), "{stdout}\n{stderr}");
    assert!(fixture.link_lines().is_empty());
}

#[test]
fn sync_replacement_create_failure_stops_without_stack_command() {
    let fixture = setup_fixture("auto");
    publish_migrated_review_provenance(
        &fixture.repo_path,
        "old-stack",
        "c-2222222",
        "c-1111111",
        40,
    );
    let (success, stdout, stderr) = run_sync_json(
        &fixture,
        &[
            ("GG_FAKE_PR_VIEW_42_OLD_HEAD", OsStr::new("1")),
            ("GG_FAKE_PR_CREATE_FAIL", OsStr::new("1")),
        ],
    );
    assert!(!success, "replacement creation failure must stop sync");
    assert!(
        format!("{stdout}{stderr}").contains("failed to create replacement PR"),
        "{stdout}\n{stderr}"
    );
    let log = fixture.log();
    assert!(log.contains("pr create --head testuser/native-stack--c-2222222"));
    assert!(!log.contains("stack --version"));
    assert!(!log.contains("/stacks"));
}

#[test]
fn sync_rejects_mismatched_head_without_migrated_review_provenance() {
    let fixture = setup_fixture("auto");
    let (success, stdout, stderr) = run_sync_json(
        &fixture,
        &[("GG_FAKE_PR_VIEW_42_OLD_HEAD", OsStr::new("1"))],
    );
    assert!(
        !success,
        "mismatched source without provenance must stop sync: {stdout}\n{stderr}"
    );
    assert!(
        format!("{stdout}{stderr}").contains("does not have the expected source"),
        "{stdout}\n{stderr}"
    );
    let log = fixture.log();
    for forbidden in [
        "pr create",
        "pr edit",
        "pr close",
        "api -X POST",
        "stack link",
        "stack --version",
    ] {
        assert!(!log.contains(forbidden), "unexpected {forbidden}: {log}");
    }
    let (pushed, _) = run_git(
        &fixture.repo_path,
        &[
            "ls-remote",
            "--exit-code",
            "origin",
            "refs/heads/testuser/native-stack--c-2222222",
        ],
    );
    assert!(!pushed, "preflight rejection must precede any push");
    let config: Value =
        serde_json::from_slice(&fs::read(fixture.repo_path.join(".git/gg/config.json")).unwrap())
            .unwrap();
    assert_eq!(config["stacks"]["native-stack"]["mrs"]["c-2222222"], 42);
    assert!(crate::helpers::review_creation_intents(&config, "native-stack").is_null());
}

#[test]
fn sync_auto_missing_extension_is_silent_and_non_fatal() {
    let fixture = setup_fixture("auto");
    let (success, stdout, stderr) =
        run_sync_json(&fixture, &[("GG_FAKE_STACK_VERSION_EXIT", OsStr::new("1"))]);
    assert!(success, "sync failed\nstdout:{stdout}\nstderr:{stderr}");
    assert!(stderr.trim().is_empty(), "stderr should be empty: {stderr}");
    let value: Value = serde_json::from_str(&stdout).expect("sync should emit JSON");
    assert_eq!(value["sync"]["github_stack"]["action"], "skipped");
    assert_eq!(value["sync"]["github_stack"]["reason"], "missing_extension");
    assert_eq!(value["sync"]["warnings"], serde_json::json!([]));
}

#[test]
fn sync_force_missing_extension_is_warning_and_non_fatal() {
    let fixture = setup_fixture("force");
    let (success, stdout, stderr) =
        run_sync_json(&fixture, &[("GG_FAKE_STACK_VERSION_EXIT", OsStr::new("1"))]);
    assert!(success, "sync failed\nstdout:{stdout}\nstderr:{stderr}");
    let value: Value = serde_json::from_str(&stdout).expect("sync should emit JSON");
    assert_eq!(value["sync"]["github_stack"]["action"], "warning");
    assert_eq!(value["sync"]["github_stack"]["reason"], "missing_extension");
    assert!(value["sync"]["warnings"].as_array().unwrap().len() == 1);
}

#[test]
fn sync_divergence_warns_without_link() {
    let fixture = setup_fixture("auto");
    let diverged = fixture.set_stack_response("stack-diverged.json", stack_diverged_json());
    let (success, stdout, stderr) = run_sync_json(
        &fixture,
        &[("GG_FAKE_STACK_RESPONSE", diverged.as_os_str())],
    );
    assert!(success, "sync failed\nstdout:{stdout}\nstderr:{stderr}");
    let value: Value = serde_json::from_str(&stdout).expect("sync should emit JSON");
    assert_eq!(value["sync"]["github_stack"]["action"], "warning");
    assert_eq!(value["sync"]["github_stack"]["reason"], "diverged");
    assert!(!fixture.log().contains("stack link"));
}

#[test]
fn sync_link_failure_returns_error_without_corrupting_json() {
    let fixture = setup_fixture("auto");
    let link_failure = fixture.set_link_failure("link failed");
    let (success, stdout, stderr) = run_sync_json(
        &fixture,
        &[("GG_FAKE_LINK_FAILURE", link_failure.as_os_str())],
    );
    assert!(
        !success,
        "ambiguous link failure must stop sync: {stdout}\n{stderr}"
    );
    let value: Value = serde_json::from_str(&stdout).expect("sync should remain one JSON document");
    assert_eq!(value["sync"]["error"], "link failed");

    let (success, undo_stdout, undo_stderr) =
        run_gg(&fixture.repo_path, &["undo", "--list", "--json"]);
    assert!(
        success,
        "undo list failed\nstdout:{undo_stdout}\nstderr:{undo_stderr}"
    );
    let listed: Value = serde_json::from_str(&undo_stdout).expect("undo list should emit JSON");
    let sync_record = listed["operations"]
        .as_array()
        .expect("operations should be an array")
        .iter()
        .find(|record| record["kind"] == "sync")
        .expect("sync operation should be recorded");
    assert_eq!(sync_record["touched_remote"], true);
    assert_eq!(sync_record["is_undoable"], false);
}

#[test]
fn sync_gitlab_never_invokes_or_serializes_github_stacks() {
    let (_temp_dir, repo_path, _remote_path) = create_test_repo_with_remote();
    let gg_dir = repo_path.join(".git/gg");
    fs::create_dir_all(&gg_dir).expect("failed to create gg dir");
    fs::write(
        gg_dir.join("config.json"),
        r#"{"defaults":{"branch_username":"testuser","provider":"gitlab","base":"main","sync_behind_threshold":0}}"#,
    )
    .expect("failed to write config");
    let (success, _, stderr) = run_gg(&repo_path, &["co", "gitlab-stack"]);
    assert!(success, "failed to create stack: {stderr}");
    fs::write(repo_path.join("one.txt"), "one\n").expect("failed to write one");
    run_git(&repo_path, &["add", "one.txt"]);
    run_git(
        &repo_path,
        &["commit", "-m", "Entry one\n\nGG-ID: c-1111111"],
    );

    let fake_bin = repo_path.join("fake-bin");
    fs::create_dir_all(&fake_bin).expect("failed to create fake-bin");
    fs::write(
        fake_bin.join("glab"),
        r#"#!/bin/sh
set -eu
if [ "$1" = "--version" ]; then echo "glab version 1.0.0"; exit 0; fi
if [ "$1" = "auth" ] && [ "$2" = "status" ]; then exit 0; fi
if [ "$1" = "mr" ] && [ "$2" = "create" ]; then echo "https://gitlab.com/test/repo/-/merge_requests/51"; exit 0; fi
echo "unexpected glab invocation: $@" >&2
exit 1
"#,
    )
    .expect("failed to write fake glab");
    #[cfg(unix)]
    {
        let mut perms = fs::metadata(fake_bin.join("glab"))
            .expect("failed to stat fake glab")
            .permissions();
        perms.set_mode(0o755);
        fs::set_permissions(fake_bin.join("glab"), perms).expect("failed to chmod fake glab");
    }
    let old_path = std::env::var_os("PATH").unwrap_or_default();
    let mut new_path = OsString::from(fake_bin.as_os_str());
    new_path.push(":");
    new_path.push(old_path);
    let (success, stdout, stderr) = run_gg_with_env(
        &repo_path,
        &["sync", "--json", "--no-rebase-check"],
        &[("PATH", new_path.as_os_str())],
    );
    assert!(success, "sync failed\nstdout:{stdout}\nstderr:{stderr}");
    let value: Value = serde_json::from_str(&stdout).expect("sync should emit JSON");
    assert!(value["sync"]["github_stack"].is_null());
}

#[test]
fn sync_gitlab_jsonl_omits_github_stack_field_and_event() {
    let (_temp_dir, repo_path, _remote_path) = create_test_repo_with_remote();
    let gg_dir = repo_path.join(".git/gg");
    fs::create_dir_all(&gg_dir).expect("failed to create gg dir");
    fs::write(
        gg_dir.join("config.json"),
        r#"{"defaults":{"branch_username":"testuser","provider":"gitlab","base":"main","sync_behind_threshold":0}}"#,
    )
    .expect("failed to write config");
    let (success, _, stderr) = run_gg(&repo_path, &["co", "gitlab-jsonl-stack"]);
    assert!(success, "failed to create stack: {stderr}");
    fs::write(repo_path.join("one.txt"), "one\n").expect("failed to write one");
    run_git(&repo_path, &["add", "one.txt"]);
    run_git(
        &repo_path,
        &["commit", "-m", "Entry one\n\nGG-ID: c-1111111"],
    );

    let fake_bin = repo_path.join("fake-bin");
    fs::create_dir_all(&fake_bin).expect("failed to create fake-bin");
    fs::write(
        fake_bin.join("glab"),
        r#"#!/bin/sh
set -eu
if [ "$1" = "--version" ]; then echo "glab version 1.0.0"; exit 0; fi
if [ "$1" = "auth" ] && [ "$2" = "status" ]; then exit 0; fi
if [ "$1" = "mr" ] && [ "$2" = "create" ]; then echo "https://gitlab.com/test/repo/-/merge_requests/51"; exit 0; fi
echo "unexpected glab invocation: $@" >&2
exit 1
"#,
    )
    .expect("failed to write fake glab");
    #[cfg(unix)]
    {
        let mut perms = fs::metadata(fake_bin.join("glab"))
            .expect("failed to stat fake glab")
            .permissions();
        perms.set_mode(0o755);
        fs::set_permissions(fake_bin.join("glab"), perms).expect("failed to chmod fake glab");
    }
    let old_path = std::env::var_os("PATH").unwrap_or_default();
    let mut new_path = OsString::from(fake_bin.as_os_str());
    new_path.push(":");
    new_path.push(old_path);
    let (success, stdout, stderr) = run_gg_with_env(
        &repo_path,
        &["sync", "--jsonl", "--no-rebase-check"],
        &[("PATH", new_path.as_os_str())],
    );
    assert!(success, "sync failed\nstdout:{stdout}\nstderr:{stderr}");
    let events: Vec<Value> = stdout
        .lines()
        .map(|line| serde_json::from_str(line).expect("every JSONL line should parse"))
        .collect();
    assert!(
        !events.iter().any(|event| event["event"] == "github_stack"),
        "GitLab JSONL must not emit github_stack events"
    );
    let summary = events
        .iter()
        .find(|event| event["event"] == "summary")
        .expect("summary should be emitted");
    assert!(
        summary.get("github_stack").is_none(),
        "GitLab JSONL summary must omit github_stack"
    );
}

/// Both `gh stack link` calls (create, and append after a merged prefix) run
/// inside the executor (`execute_convergent`), so the trace tags every
/// `stack_link` point `executor`.
#[cfg(debug_assertions)]
#[test]
fn test_sync_stack_link_runs_inside_the_executor() {
    for (case, expected_link) in [
        ("create", "stack link --base main 41 42"),
        ("append", "stack link 7 42"),
    ] {
        let fixture = setup_fixture("auto");
        let trace = fixture.repo_path.join("trace.tsv");
        let linked = fixture.repo_path.join("fake-linked");
        let response = match case {
            "create" => fixture.set_stack_response("stack-after.json", stack_created_json()),
            _ => fixture.set_stack_response("stack-prefix.json", stack_prefix_json()),
        };
        let response_env = match case {
            "create" => "GG_FAKE_STACK_AFTER_41",
            _ => "GG_FAKE_STACK_RESPONSE",
        };
        let (success, stdout, stderr) = run_sync_json(
            &fixture,
            &[
                (response_env, response.as_os_str()),
                ("GG_FAKE_LINKED_FILE", linked.as_os_str()),
                ("GG_TEST_TRACE_CHANGES", trace.as_os_str()),
            ],
        );
        assert!(
            success,
            "{case}: sync failed\nstdout:{stdout}\nstderr:{stderr}"
        );
        assert_eq!(fixture.link_lines(), vec![expected_link], "{case}");

        let trace = fs::read_to_string(&trace).expect("trace file");
        let scopes: Vec<&str> = trace
            .lines()
            .filter(|line| line.split('\t').nth(1) == Some("stack_link"))
            .map(|line| line.rsplit('\t').next().unwrap())
            .collect();
        assert_eq!(scopes.len(), 1, "{case}: {trace}");
        assert!(
            scopes.iter().all(|scope| *scope == "executor"),
            "{case}: stack_link ran outside the executor:\n{trace}"
        );
    }
}
