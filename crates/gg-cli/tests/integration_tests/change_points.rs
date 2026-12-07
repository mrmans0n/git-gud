//! Tests for the debug-only change-point hook that every remote mutation is
//! routed through (`GG_TEST_TRACE_CHANGES`).

#[cfg(all(unix, debug_assertions))]
mod unix {
    use crate::helpers::{create_test_repo_with_remote, run_gg, run_gg_with_env, run_git};
    use crate::sync::install_fake_gh;
    use std::fs;

    fn checked_git(repo: &std::path::Path, args: &[&str]) {
        let (success, output) = run_git(repo, args);
        assert!(success, "git {args:?} failed: {output}");
    }

    /// Trace lines as `(n, kind, target)`. The fourth column must be present and
    /// is `executor` or `outside`; enforcing it is the crash oracle's job.
    fn read_trace(path: &std::path::Path) -> Vec<(usize, String, String)> {
        fs::read_to_string(path)
            .unwrap_or_else(|error| panic!("trace file {} missing: {error}", path.display()))
            .lines()
            .map(|line| {
                let mut fields = line.split('\t');
                let n = fields.next().unwrap().parse().unwrap();
                let kind = fields.next().unwrap().to_string();
                let target = fields.next().unwrap().to_string();
                let scope = fields.next().unwrap();
                assert!(
                    matches!(scope, "executor" | "outside"),
                    "bad scope column in {line:?}"
                );
                assert!(fields.next().is_none(), "extra column in {line:?}");
                (n, kind, target)
            })
            .collect()
    }

    /// Trace lines as `(kind, scope)`, where scope is `executor` or `outside`.
    fn read_trace_scopes(path: &std::path::Path) -> Vec<(String, String)> {
        fs::read_to_string(path)
            .unwrap_or_else(|error| panic!("trace file {} missing: {error}", path.display()))
            .lines()
            .map(|line| {
                let fields: Vec<&str> = line.split('\t').collect();
                assert_eq!(fields.len(), 4, "bad trace line {line:?}");
                (fields[1].to_string(), fields[3].to_string())
            })
            .collect()
    }

    /// Every `(kind, scope)` line of `kind` is tagged `executor`, and there is
    /// at least one.
    fn assert_in_executor(lines: &[(String, String)], kinds: &[&str]) {
        for kind in kinds {
            let scopes: Vec<&str> = lines
                .iter()
                .filter(|(k, _)| k == kind)
                .map(|(_, scope)| scope.as_str())
                .collect();
            assert!(!scopes.is_empty(), "no {kind} point: {lines:?}");
            assert!(
                scopes.iter().all(|scope| *scope == "executor"),
                "{kind} ran outside the executor: {lines:?}"
            );
        }
    }

    /// Put a `gh` in front of `install_fake_gh`'s that keeps PR comments in
    /// `<dir>/comments/<pr>/<id>` and serves the list, create, update and
    /// delete endpoints `gh.rs` calls. Every other call goes to the inner
    /// fake. Opt-in, so the shared fake's failing comment list is unchanged
    /// for every other test. Bodies are served one JSON string per comment,
    /// with newlines escaped; gg's nav body holds no `"` or `\`.
    fn install_fake_gh_comments(
        repo_path: &std::path::Path,
        inner_path: &std::ffi::OsStr,
    ) -> std::ffi::OsString {
        let dir = repo_path.join("fake-comments-bin");
        fs::create_dir_all(&dir).unwrap();
        let script = dir.join("gh");
        fs::write(
            &script,
            r#"#!/bin/sh
set -eu
dir=$(dirname "$0")
store="$dir/comments"
if [ "$1" = api ]; then
  case "$2" in
    'repos/{owner}/{repo}/issues/'*'/comments?per_page=100&page='*)
      n=$(printf '%s' "$2" | sed -E 's#.*issues/([0-9]+)/comments.*#\1#')
      printf '['
      sep=''
      if [ "${2##*page=}" = 1 ] && [ -d "$store/$n" ]; then
        for id in $(ls "$store/$n" | sort -n); do
          printf '%s{"id":%s,"body":"' "$sep" "$id"
          awk '{ printf "%s%s", (NR > 1 ? "\\n" : ""), $0 }' "$store/$n/$id"
          printf '"}'
          sep=','
        done
      fi
      echo ']'
      exit 0;;
    -X)
      case "$3 $4" in
        'POST repos/{owner}/{repo}/issues/'*'/comments')
          n=$(printf '%s' "$4" | sed -E 's#.*issues/([0-9]+)/comments#\1#')
          id=$(( $(cat "$dir/next-comment-id" 2>/dev/null || echo 900) + 1 ))
          printf '%s\n' "$id" > "$dir/next-comment-id"
          mkdir -p "$store/$n"
          printf '%s' "${6#body=}" > "$store/$n/$id"
          echo '{}'
          exit 0;;
        'PATCH repos/{owner}/{repo}/issues/comments/'*)
          file=$(ls -d "$store"/*/"${4##*/}")
          printf '%s' "${6#body=}" > "$file"
          echo '{}'
          exit 0;;
        'DELETE repos/{owner}/{repo}/issues/comments/'*)
          rm "$(ls -d "$store"/*/"${4##*/}")"
          echo '{}'
          exit 0;;
      esac;;
  esac
fi
exec "$dir/../fake-bin/gh" "$@"
"#,
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        let mut path = std::ffi::OsString::from(dir.as_os_str());
        path.push(":");
        path.push(inner_path);
        path
    }

    /// The nav comment bodies the fake holds for review `number`.
    fn fake_comments(repo_path: &std::path::Path, number: u64) -> Vec<String> {
        let dir = repo_path.join(format!("fake-comments-bin/comments/{number}"));
        let Ok(entries) = fs::read_dir(&dir) else {
            return Vec::new();
        };
        entries
            .map(|entry| fs::read_to_string(entry.unwrap().path()).unwrap())
            .collect()
    }

    /// Sync's leased push, its title, body and base edits and its nav comment
    /// create, update and delete run inside the executor
    /// (`execute_convergent`), so the trace tags them `executor`. One sync
    /// per nav action: a new stack creates, an amended stack updates, and a
    /// shrunk stack deletes.
    #[test]
    fn test_sync_convergent_points_run_inside_the_executor() {
        let (temp, repo_path, _remote_path) = create_test_repo_with_remote();
        let inner_path = install_fake_gh(&repo_path);
        let fake_path = install_fake_gh_comments(&repo_path, &inner_path);
        fs::create_dir_all(repo_path.join(".git/gg")).unwrap();
        fs::write(
            repo_path.join(".git/gg/config.json"),
            r#"{
  "defaults": {
    "branch_username": "testuser",
    "provider": "github",
    "base": "main",
    "sync_behind_threshold": 0,
    "stack_nav_comments": true,
    "sync_update_title": true,
    "github": { "stacks_integration": "off" }
  }
}"#,
        )
        .unwrap();
        let (success, stdout, stderr) = run_gg(&repo_path, &["co", "convergent"]);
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
        let echo = std::ffi::OsStr::new("1");
        let traced_sync = |name: &str| -> Vec<(String, String)> {
            let trace = temp.path().join(format!("trace-{name}.tsv"));
            let (success, stdout, stderr) = run_gg_with_env(
                &repo_path,
                &["sync", "--no-rebase-check"],
                &[
                    ("PATH", fake_path.as_os_str()),
                    ("GG_TEST_ECHO_REVIEW_TEXT", echo),
                    ("GG_TEST_TRACE_CHANGES", trace.as_os_str()),
                ],
            );
            assert!(success, "{name} sync failed: {stdout}\n{stderr}");
            read_trace_scopes(&trace)
        };

        // New stack: the first sync creates both reviews' nav comments.
        let lines = traced_sync("new");
        assert_in_executor(&lines, &["comment_create"]);
        for number in [101, 102] {
            let comments = fake_comments(&repo_path, number);
            assert_eq!(comments.len(), 1, "#{number}: {comments:?}");
            assert!(
                comments[0].contains("- 👉 #") && comments[0].ends_with("<!-- gg:stack-nav -->"),
                "#{number}: {comments:?}"
            );
        }

        // Amended stack: amend the top entry's content, title and
        // description, and move its review's base on the forge, so the next
        // sync pushes it and edits its title, body and base. Its nav comment
        // is made stale on the forge too, since an amend does not change a
        // nav comment's body, so the sync updates it.
        fs::write(repo_path.join("entry-b"), "Entry B, amended\n").unwrap();
        checked_git(&repo_path, &["add", "entry-b"]);
        let (success, message) = run_git(&repo_path, &["log", "-1", "--format=%B"]);
        assert!(success, "{message}");
        let message = message.replacen("Entry B", "Entry B2\n\nAmended description.", 1);
        checked_git(&repo_path, &["commit", "--amend", "-m", message.trim()]);
        fs::write(repo_path.join("fake-bin/created-base-102"), "main\n").unwrap();
        let nav_102 = fs::read_dir(repo_path.join("fake-comments-bin/comments/102"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let fresh_102 = fs::read_to_string(&nav_102).unwrap();
        fs::write(&nav_102, "stale\n<!-- gg:stack-nav -->").unwrap();

        let lines = traced_sync("amended");
        assert_in_executor(
            &lines,
            &[
                "git_push",
                "pr_title",
                "pr_body",
                "pr_base",
                "comment_update",
            ],
        );
        assert_eq!(fs::read_to_string(&nav_102).unwrap(), fresh_102);

        // Shrunk stack: dropping the top entry leaves one, whose nav comment
        // the next sync deletes.
        let (success, stdout, stderr) = run_gg(&repo_path, &["drop", "2", "--yes"]);
        assert!(success, "drop failed: {stdout}\n{stderr}");

        let lines = traced_sync("shrunk");
        assert_in_executor(&lines, &["comment_delete"]);
        assert_eq!(fake_comments(&repo_path, 101), Vec::<String>::new());
    }

    #[test]
    fn sync_new_stack_traces_create_and_push_points() {
        let (temp, repo_path, _remote_path) = create_test_repo_with_remote();
        let fake_path = install_fake_gh(&repo_path);
        fs::create_dir_all(repo_path.join(".git/gg")).unwrap();
        fs::write(
            repo_path.join(".git/gg/config.json"),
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
        .unwrap();
        let (success, stdout, stderr) = run_gg(&repo_path, &["co", "traced"]);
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

        let trace = temp.path().join("trace.tsv");
        let (success, stdout, stderr) = run_gg_with_env(
            &repo_path,
            &["sync", "--no-rebase-check"],
            &[
                ("PATH", fake_path.as_os_str()),
                ("GG_TEST_TRACE_CHANGES", trace.as_os_str()),
            ],
        );
        assert!(success, "sync failed: {stdout}\n{stderr}");

        let lines = read_trace(&trace);
        let numbers: Vec<usize> = lines.iter().map(|(n, _, _)| *n).collect();
        assert_eq!(numbers, (1..=lines.len()).collect::<Vec<_>>());
        let kinds: Vec<&str> = lines.iter().map(|(_, k, _)| k.as_str()).collect();
        assert_eq!(kinds.iter().filter(|k| **k == "git_push").count(), 2);
        assert_eq!(kinds.iter().filter(|k| **k == "pr_create").count(), 2);
        for (entry, gg_id) in [("a", "c-1111111"), ("b", "c-2222222")] {
            let branch = format!("testuser/traced--{gg_id}");
            let push = lines
                .iter()
                .position(|(_, k, t)| k == "git_push" && t == &format!("origin/{branch}"))
                .unwrap_or_else(|| panic!("no git_push for entry {entry}: {lines:?}"));
            let create = lines
                .iter()
                .position(|(_, k, t)| k == "pr_create" && t == &branch)
                .unwrap_or_else(|| panic!("no pr_create for entry {entry}: {lines:?}"));
            assert!(push < create, "push must precede create: {lines:?}");
        }
    }
}
