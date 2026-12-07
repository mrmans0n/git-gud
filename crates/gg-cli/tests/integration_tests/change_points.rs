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
