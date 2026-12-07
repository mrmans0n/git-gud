//! Debug-only hook that every remote mutation is wrapped in, so crash tests
//! can number the mutations of a flow and kill the process around any one.
//!
//! Env contract (debug builds only; release builds ignore both variables):
//! - `GG_TEST_CRASH_AT=<n>:<phase>`: 1-based `n` over this process's change
//!   points in call order; phase is `before_apply`, `after_apply`,
//!   `lost_response` or `after_settle`.
//! - `GG_TEST_TRACE_CHANGES=<file>`: append one
//!   `<n>\t<kind>\t<target>\t<executor|outside>` line per point. The last
//!   column is `executor` when the point runs inside [`in_executor`] (the
//!   executor's `apply` and the convergent call) and `outside` otherwise, so a
//!   test can find a remote change that bypasses the executor.
//!
//! Aborts use `std::process::abort()`, so no destructors run and the state is
//! left as a kill would leave it. A lost response returns an error the
//! classifier treats as unknown, never as a provider rejection.

use crate::error::Result;

/// Where, relative to a change point, a simulated crash happens.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    /// Abort before the mutation is attempted.
    BeforeApply,
    /// Abort after the mutation succeeded, before the caller sees it.
    AfterApply,
    /// Apply the mutation, then return an unknown-outcome error.
    LostResponse,
    /// Abort when the executor calls [`settled`] after the last point.
    AfterSettle,
}

#[cfg(debug_assertions)]
mod imp {
    use super::Phase;
    use crate::error::{GgError, Result};
    use std::io::Write;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::OnceLock;

    pub(super) const CRASH_ENV: &str = "GG_TEST_CRASH_AT";
    pub(super) const TRACE_ENV: &str = "GG_TEST_TRACE_CHANGES";

    struct Config {
        crash: Option<(usize, Phase)>,
        trace: Option<std::path::PathBuf>,
    }

    thread_local! {
        /// Nesting depth of [`in_executor`] on this thread. No remote change
        /// runs on a spawned thread, so a thread-local is enough.
        static DEPTH: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    struct DepthGuard;

    impl Drop for DepthGuard {
        fn drop(&mut self) {
            DEPTH.with(|d| d.set(d.get() - 1));
        }
    }

    pub(super) fn in_executor<T>(f: impl FnOnce() -> T) -> T {
        DEPTH.with(|d| d.set(d.get() + 1));
        let _guard = DepthGuard;
        f()
    }

    static COUNTER: AtomicUsize = AtomicUsize::new(0);
    static CONFIG: OnceLock<Config> = OnceLock::new();

    /// Parse `<n>:<phase>`. Anything malformed yields `None` (ignored).
    pub(super) fn parse_crash_at(raw: &str) -> Option<(usize, Phase)> {
        let (n, phase) = raw.split_once(':')?;
        let n: usize = n.trim().parse().ok().filter(|n| *n >= 1)?;
        let phase = match phase.trim() {
            "before_apply" => Phase::BeforeApply,
            "after_apply" => Phase::AfterApply,
            "lost_response" => Phase::LostResponse,
            "after_settle" => Phase::AfterSettle,
            _ => return None,
        };
        Some((n, phase))
    }

    fn config() -> &'static Config {
        CONFIG.get_or_init(|| Config {
            crash: std::env::var(CRASH_ENV)
                .ok()
                .and_then(|raw| parse_crash_at(&raw)),
            trace: std::env::var_os(TRACE_ENV).map(Into::into),
        })
    }

    fn trace(n: usize, kind: &str, target: &str) {
        let Some(path) = &config().trace else {
            return;
        };
        if let Ok(mut file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
        {
            let scope = if DEPTH.with(|d| d.get()) > 0 {
                "executor"
            } else {
                "outside"
            };
            let _ = writeln!(file, "{n}\t{kind}\t{target}\t{scope}");
            let _ = file.flush();
        }
    }

    pub(super) fn run<T>(
        kind: &'static str,
        target: &str,
        apply: impl FnOnce() -> Result<T>,
    ) -> Result<T> {
        let config = config();
        let n = COUNTER.fetch_add(1, Ordering::SeqCst) + 1;
        trace(n, kind, target);
        let phase = config
            .crash
            .and_then(|(at, phase)| (at == n).then_some(phase));
        if phase == Some(Phase::BeforeApply) {
            std::process::abort();
        }
        let value = apply()?;
        match phase {
            Some(Phase::AfterApply) => std::process::abort(),
            Some(Phase::LostResponse) => Err(GgError::RemoteMutationUncertain(format!(
                "simulated lost response ({CRASH_ENV}) for {kind} {target}"
            ))),
            _ => Ok(value),
        }
    }

    pub(super) fn settled() {
        if let Some((at, Phase::AfterSettle)) = config().crash {
            if at == COUNTER.load(Ordering::SeqCst) {
                std::process::abort();
            }
        }
    }
}

/// Run one remote mutation as a numbered change point.
#[cfg(debug_assertions)]
pub fn run<T>(kind: &'static str, target: &str, apply: impl FnOnce() -> Result<T>) -> Result<T> {
    imp::run(kind, target, apply)
}

/// Run one remote mutation as a numbered change point (no-op in release).
#[cfg(not(debug_assertions))]
#[inline]
pub fn run<T>(_kind: &'static str, _target: &str, apply: impl FnOnce() -> Result<T>) -> Result<T> {
    apply()
}

/// Run `f` as an executor scope: change points inside it are traced as
/// `executor`. Nests, and unwinds cleanly through a panic.
#[cfg(debug_assertions)]
pub(crate) fn in_executor<T>(f: impl FnOnce() -> T) -> T {
    imp::in_executor(f)
}

/// Run `f` as an executor scope (a pass-through in release).
#[cfg(not(debug_assertions))]
#[inline]
pub(crate) fn in_executor<T>(f: impl FnOnce() -> T) -> T {
    f()
}

/// Marker the executor calls after settling; aborts when the requested phase
/// is `after_settle` and the most recent point's number matches.
#[cfg(debug_assertions)]
pub fn settled() {
    imp::settled();
}

/// Marker the executor calls after settling (no-op in release).
#[cfg(not(debug_assertions))]
#[inline]
pub fn settled() {}

#[cfg(all(test, debug_assertions))]
mod tests {
    use super::imp::{parse_crash_at, CRASH_ENV, TRACE_ENV};
    use super::*;
    use crate::error::GgError;
    use crate::provider_error::is_not_applied;
    use std::path::Path;
    use std::process::{Command, Output};

    const CHILD_CASE_ENV: &str = "GG_TEST_CHILD_CASE";
    const CHILD_TEST: &str = "change_point::tests::child_entry";

    /// Re-executes this test binary on `child_entry` with the given env.
    fn run_child(case: &str, dir: &Path, crash: Option<&str>) -> Output {
        let mut cmd = Command::new(std::env::current_exe().unwrap());
        cmd.arg(CHILD_TEST)
            .arg("--exact")
            .arg("--nocapture")
            .env(CHILD_CASE_ENV, case)
            .env("GG_TEST_DIR", dir)
            .env_remove(CRASH_ENV)
            .env_remove(TRACE_ENV);
        if let Some(crash) = crash {
            cmd.env(CRASH_ENV, crash);
        }
        if case == "trace" {
            cmd.env(TRACE_ENV, dir.join("trace.txt"));
        }
        cmd.output().unwrap()
    }

    fn aborted(output: &Output) -> bool {
        #[cfg(unix)]
        {
            use std::os::unix::process::ExitStatusExt;
            output.status.signal() == Some(6)
        }
        #[cfg(not(unix))]
        {
            !output.status.success()
        }
    }

    fn marker(dir: &Path) -> std::path::PathBuf {
        dir.join("marker")
    }

    /// The child body: a no-op unless re-executed with a case set.
    #[test]
    fn child_entry() {
        let Ok(case) = std::env::var(CHILD_CASE_ENV) else {
            return;
        };
        let dir = std::path::PathBuf::from(std::env::var_os("GG_TEST_DIR").unwrap());
        let touch = || {
            std::fs::write(marker(&dir), "applied").unwrap();
            Ok(())
        };
        match case.as_str() {
            "trace" => {
                run("pr_create", "#1", || Ok(())).unwrap();
                run("git_push", "origin/b", || Ok(())).unwrap();
            }
            "depth" => {
                run("pr_create", "#1", || Ok(())).unwrap();
                in_executor(|| run("pr_create", "#2", || Ok(())).unwrap());
                in_executor(|| in_executor(|| run("pr_create", "#3", || Ok(())).unwrap()));
                let caught = std::panic::catch_unwind(|| {
                    in_executor(|| -> () { panic!("inside the scope") })
                });
                assert!(caught.is_err());
                run("pr_create", "#4", || Ok(())).unwrap();
            }
            "apply" => {
                run("pr_create", "#1", touch).unwrap();
            }
            "lost" => {
                let err = run("pr_create", "#1", touch).unwrap_err();
                assert!(matches!(err, GgError::RemoteMutationUncertain(_)));
                assert!(!is_not_applied(&err));
                assert!(err.to_string().contains("GG_TEST_CRASH_AT"));
            }
            "settle" => {
                run("pr_create", "#1", || Ok(())).unwrap();
                run("pr_create", "#2", || Ok(())).unwrap();
                settled();
                std::fs::write(marker(&dir), "survived").unwrap();
            }
            "malformed" => {
                assert_eq!(run("pr_create", "#1", || Ok(7)).unwrap(), 7);
                settled();
            }
            other => panic!("unknown child case {other}"),
        }
    }

    #[test]
    fn trace_numbers_points_in_call_order() {
        let dir = tempfile::tempdir().unwrap();
        let out = run_child("trace", dir.path(), None);
        assert!(out.status.success(), "{out:?}");
        assert_eq!(
            std::fs::read_to_string(dir.path().join("trace.txt")).unwrap(),
            "1\tpr_create\t#1\toutside\n2\tgit_push\torigin/b\toutside\n"
        );
    }

    #[test]
    fn trace_marks_points_inside_and_outside_the_executor() {
        let dir = tempfile::tempdir().unwrap();
        let mut cmd = Command::new(std::env::current_exe().unwrap());
        cmd.arg(CHILD_TEST)
            .arg("--exact")
            .arg("--nocapture")
            .env(CHILD_CASE_ENV, "depth")
            .env("GG_TEST_DIR", dir.path())
            .env_remove(CRASH_ENV)
            .env(TRACE_ENV, dir.path().join("trace.txt"));
        let out = cmd.output().unwrap();
        assert!(out.status.success(), "{out:?}");
        // Depth 0, 1 and 2 (nesting), then depth 0 again after a panic
        // unwound through `in_executor`.
        assert_eq!(
            std::fs::read_to_string(dir.path().join("trace.txt")).unwrap(),
            "1\tpr_create\t#1\toutside\n2\tpr_create\t#2\texecutor\n\
             3\tpr_create\t#3\texecutor\n4\tpr_create\t#4\toutside\n"
        );
    }

    #[test]
    fn crash_before_apply_does_not_run_closure() {
        let dir = tempfile::tempdir().unwrap();
        let out = run_child("apply", dir.path(), Some("1:before_apply"));
        assert!(aborted(&out), "{out:?}");
        assert!(!marker(dir.path()).exists());
    }

    #[test]
    fn crash_after_apply_runs_closure_then_aborts() {
        let dir = tempfile::tempdir().unwrap();
        let out = run_child("apply", dir.path(), Some("1:after_apply"));
        assert!(aborted(&out), "{out:?}");
        assert!(marker(dir.path()).exists());
    }

    #[test]
    fn lost_response_returns_unknown_error_after_apply() {
        let dir = tempfile::tempdir().unwrap();
        let out = run_child("lost", dir.path(), Some("1:lost_response"));
        assert!(out.status.success(), "{out:?}");
        assert!(marker(dir.path()).exists());
    }

    #[test]
    fn after_settle_aborts_only_at_the_last_point() {
        let dir = tempfile::tempdir().unwrap();
        let out = run_child("settle", dir.path(), Some("2:after_settle"));
        assert!(aborted(&out), "{out:?}");
        assert!(!marker(dir.path()).exists());
        let out = run_child("settle", dir.path(), Some("1:after_settle"));
        assert!(out.status.success(), "{out:?}");
        assert!(marker(dir.path()).exists());
    }

    #[test]
    fn unset_env_is_transparent() {
        // Env is read once per process; this test binary sets neither
        // variable, so the hook must pass the value straight through.
        assert_eq!(run("pr_create", "#1", || Ok(41 + 1)).unwrap(), 42);
        assert!(run::<()>("pr_close", "#1", || Err(GgError::Other("x".into()))).is_err());
        settled();
    }

    #[test]
    fn malformed_env_is_ignored_with_no_crash() {
        for raw in ["abc", "0:before_apply", "1:nope", ":", "x:after_apply", ""] {
            assert_eq!(parse_crash_at(raw), None, "{raw}");
        }
        assert_eq!(
            parse_crash_at("3:lost_response"),
            Some((3, Phase::LostResponse))
        );
        assert_eq!(
            parse_crash_at("1:after_settle"),
            Some((1, Phase::AfterSettle))
        );
        let dir = tempfile::tempdir().unwrap();
        let out = run_child("malformed", dir.path(), Some("abc"));
        assert!(out.status.success(), "{out:?}");
    }
}
