//! Land's direct merge attempt as a journal entry
//! (`Config::pending_remote_changes`).
//!
//! An attempt is one attempt-only entry (`owed = false`), kind
//! `direct_merge`, id `land:merge:<stack>:<operation_id>`, `review` the
//! merged review, `target`
//! `{"provider","number","url","source_branch","target_branch"}`, `expected`
//! `{"head_sha"}`, state `Attempted`, and `source_operation_id` the Land
//! operation that sent the merge. A stack holds at most one.
//!
//! `gg reconcile` keys it by that operation id. An entry that does not read
//! as an attempt (a hand edit) is listed as `unreadable direct merge <id>`,
//! keyed by its id when that id does not name its stack and operation; it
//! resolves as undetermined, so `--discard-pending` can remove it.
//!
//! The entry outlives a successful merge: it stays the completion authority
//! of the merged entry until Land's final replacement removes it. It is also
//! cleared when the forge refuses the merge, by the resolver, with its stack
//! (`gg clean`), and by `gg reconcile --discard-pending`.

use std::cell::RefCell;

use serde_json::{json, Value};

use crate::config::{Config, DirectMergeAttempt};
use crate::error::{GgError, Result as GgResult};
use crate::executor::{Observation, Precheck, RemoteChangeKind};
use crate::journal::{ChangeKind, ChangeState, RemoteChange};
use crate::operations::RemoteEffect;
use crate::provider::{PrState, Provider};

/// The journal id of the direct merge attempted by `operation_id` in `stack`.
pub fn merge_id(stack: &str, operation_id: &str) -> String {
    format!("land:merge:{stack}:{operation_id}")
}

/// `(stack, attempt)` as a journal entry.
impl From<(&str, &DirectMergeAttempt)> for RemoteChange {
    fn from((stack, attempt): (&str, &DirectMergeAttempt)) -> Self {
        RemoteChange {
            id: merge_id(stack, &attempt.operation_id),
            kind: ChangeKind::DirectMerge,
            stack: stack.to_string(),
            review: Some(attempt.number),
            target: json!({
                "provider": attempt.provider,
                "number": attempt.number,
                "url": attempt.url,
                "source_branch": attempt.source_branch,
                "target_branch": attempt.target_branch,
            }),
            expected: json!({ "head_sha": attempt.head_sha }),
            state: ChangeState::Attempted,
            source_operation_id: attempt.operation_id.clone(),
            owed: false,
        }
    }
}

impl TryFrom<&RemoteChange> for DirectMergeAttempt {
    type Error = GgError;

    fn try_from(change: &RemoteChange) -> Result<Self, Self::Error> {
        let malformed = |why: &str| {
            GgError::Other(format!(
                "journal entry {} is not a direct merge attempt: {why}",
                change.id
            ))
        };
        let text = |value: &Value, key: &str| {
            value
                .get(key)
                .and_then(Value::as_str)
                .map(str::to_string)
                .ok_or_else(|| malformed(&format!("missing {key}")))
        };
        if change.kind != ChangeKind::DirectMerge {
            return Err(malformed("wrong kind"));
        }
        if merge_id(&change.stack, &change.source_operation_id) != change.id {
            return Err(malformed("id does not name its stack and operation"));
        }
        let number = change
            .target
            .get("number")
            .and_then(Value::as_u64)
            .ok_or_else(|| malformed("missing number"))?;
        if change.review != Some(number) {
            return Err(malformed("review is not the merged review"));
        }
        Ok(DirectMergeAttempt {
            provider: text(&change.target, "provider")?,
            number,
            url: text(&change.target, "url")?,
            source_branch: text(&change.target, "source_branch")?,
            head_sha: text(&change.expected, "head_sha")?,
            target_branch: text(&change.target, "target_branch")?,
            operation_id: change.source_operation_id.clone(),
        })
    }
}

/// Move v0.10.13's per-stack `direct_merge_attempt` into the journal. An
/// attempt already journaled for the stack wins (a stack holds one).
pub(crate) fn translate_legacy_direct_merge(config: &mut Config) {
    let mut names = config.stacks.keys().cloned().collect::<Vec<_>>();
    names.sort();
    for name in names {
        let stack = config.stacks.get_mut(&name).expect("listed stack");
        let Some(attempt) = stack.direct_merge_attempt.take() else {
            continue;
        };
        let journaled = config
            .pending_remote_changes
            .iter()
            .any(|change| change.kind == ChangeKind::DirectMerge && change.stack == name);
        if !journaled {
            config
                .pending_remote_changes
                .push(RemoteChange::from((name.as_str(), &attempt)));
        }
    }
}

/// Land's direct merge of one review, as the executor runs it.
///
/// `apply` sends the merge bound to the recorded head. The executor learns
/// only whether the forge refused it; the kind keeps the real error for the
/// caller (`take_failure`), which reports it as it always has. `observe`
/// reads the review once, and keeps the reason it gives for an unknown outcome
/// (`take_unknown_reason`). A merge that took effect leaves the entry in the
/// journal (`on_applied` does nothing): it stays the completion authority of
/// the merged entry until Land's final replacement removes it.
pub struct DirectMergeKind<'a> {
    provider: &'a Provider,
    attempt: DirectMergeAttempt,
    squash: bool,
    admin: bool,
    failure: RefCell<Option<GgError>>,
    unknown_reason: RefCell<Option<String>>,
    merged_url: RefCell<Option<String>>,
}

impl<'a> DirectMergeKind<'a> {
    /// The merge of `attempt` (squashed or not, with GitHub's admin override
    /// or not) through `provider`.
    pub fn new(
        provider: &'a Provider,
        attempt: DirectMergeAttempt,
        squash: bool,
        admin: bool,
    ) -> Self {
        Self {
            provider,
            attempt,
            squash,
            admin,
            failure: RefCell::new(None),
            unknown_reason: RefCell::new(None),
            merged_url: RefCell::new(None),
        }
    }

    /// The attempt this kind merges.
    pub(crate) fn attempt(&self) -> &DirectMergeAttempt {
        &self.attempt
    }

    /// The merge request's own error, when it failed.
    pub fn take_failure(&self) -> Option<GgError> {
        self.failure.borrow_mut().take()
    }

    /// The merge request's own error, without taking it.
    pub(crate) fn failure_text(&self) -> Option<String> {
        self.failure.borrow().as_ref().map(ToString::to_string)
    }

    /// Whether the last `observe` could not tell what happened.
    pub(crate) fn has_unknown_reason(&self) -> bool {
        self.unknown_reason.borrow().is_some()
    }

    /// Why the last `observe` could not tell what happened, if it could not.
    pub fn take_unknown_reason(&self) -> Option<String> {
        self.unknown_reason.borrow_mut().take()
    }

    fn unknown(&self, reason: String) -> Observation {
        *self.unknown_reason.borrow_mut() = Some(reason.clone());
        Observation::Unknown(reason)
    }

    /// The review's label and number, e.g. `PR #41` or `MR !41`.
    fn review(&self) -> String {
        format!(
            "{} {}{}",
            self.provider.pr_label(),
            self.provider.pr_number_prefix(),
            self.attempt.number
        )
    }
}

/// What the executor sees of a failed merge: only whether the forge refused
/// it. The kind keeps the real error for its caller.
fn stand_in(rejected: bool) -> GgError {
    if rejected {
        GgError::ProviderRejected {
            action: "the merge".to_string(),
            message: "refused".to_string(),
        }
    } else {
        GgError::RemoteMutationUncertain("the merge's outcome is unknown".to_string())
    }
}

impl RemoteChangeKind for DirectMergeKind<'_> {
    /// Land checks the review's identity and approval right before it calls
    /// the executor, so nothing is read here.
    fn precheck(&self, _: &Config) -> GgResult<Precheck> {
        Ok(Precheck::Proceed)
    }

    fn apply(&self) -> GgResult<()> {
        self.provider
            .merge_pr(
                self.attempt.number,
                self.squash,
                false,
                self.admin,
                &self.attempt.head_sha,
            )
            .map_err(|error| {
                // Only a refusal is a rejection; a merge GitHub still runs
                // or queued (`MergeStillPending`, `MergeQueued`) is not.
                let rejected = crate::provider_error::is_not_applied(&error);
                *self.failure.borrow_mut() = Some(error);
                stand_in(rejected)
            })
    }

    /// Merged at the recorded head into the recorded target: applied. Merged
    /// at that head into another base, or open at it with a queued merge, or
    /// unreadable: unknown. Anything else (open, closed, merged at another
    /// head): this attempt did not merge it.
    fn observe(&self) -> Observation {
        let info = match crate::recovery::read_review(self.provider, self.attempt.number) {
            Ok(info) => info,
            Err(reason) => return self.unknown(reason),
        };
        let same_head = info.head_sha.as_deref() == Some(self.attempt.head_sha.as_str());
        let same_target = info.base_branch.as_deref() == Some(self.attempt.target_branch.as_str());
        match info.state {
            PrState::Merged if same_head && !same_target => self.unknown(format!(
                "{} was merged at the recorded head into {}, not the recorded target {}",
                self.review(),
                info.base_branch.as_deref().unwrap_or("an unknown branch"),
                self.attempt.target_branch
            )),
            PrState::Merged if same_head => {
                if !info.url.is_empty() {
                    *self.merged_url.borrow_mut() = Some(info.url);
                }
                Observation::Applied
            }
            PrState::Open | PrState::Draft if same_head && info.auto_merge => self.unknown(format!(
                "{} is queued to merge on the provider; wait for it to merge or cancel the queued merge",
                self.review()
            )),
            _ => Observation::Absent,
        }
    }

    fn effect(&self) -> RemoteEffect {
        RemoteEffect::PrMerged {
            number: self.attempt.number,
            url: self
                .merged_url
                .borrow()
                .clone()
                .unwrap_or_else(|| self.attempt.url.clone()),
        }
    }

    /// The entry stays: it is the merged entry's completion authority until
    /// Land's final replacement removes it.
    fn on_applied(&self, _: &mut Config, _: &str) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    fn attempt(number: u64, operation_id: &str) -> DirectMergeAttempt {
        DirectMergeAttempt {
            provider: "github".to_string(),
            number,
            url: format!("https://github.com/test/repo/pull/{number}"),
            source_branch: "u/s--c-1111111".to_string(),
            head_sha: "1111111111111111111111111111111111111111".to_string(),
            target_branch: "main".to_string(),
            operation_id: operation_id.to_string(),
        }
    }

    /// A config as v0.10.13 saved it, with a legacy attempt on stack `s`.
    fn legacy_on_disk() -> Value {
        json!({
            "schema_version": 2,
            "stacks": {"s": {
                "mrs": {"c-1111111": 41},
                "direct_merge_attempt": {
                    "provider": "github",
                    "number": 41,
                    "url": "https://github.com/test/repo/pull/41",
                    "source_branch": "u/s--c-1111111",
                    "head_sha": "1111111111111111111111111111111111111111",
                    "target_branch": "main",
                    "operation_id": "op_merge",
                },
            }},
        })
    }

    #[test]
    fn merge_id_names_stack_and_operation() {
        assert_eq!(merge_id("s", "op_merge"), "land:merge:s:op_merge");
    }

    #[test]
    fn direct_merge_entry_round_trips() {
        let attempt = attempt(41, "op_merge");
        let change = RemoteChange::from(("s", &attempt));
        assert_eq!(change.id, "land:merge:s:op_merge");
        assert_eq!(change.kind, ChangeKind::DirectMerge);
        assert_eq!(change.review, Some(41));
        assert_eq!(change.state, ChangeState::Attempted);
        assert_eq!(change.source_operation_id, "op_merge");
        assert!(!change.owed);
        assert_eq!(
            change.target,
            json!({
                "provider": "github",
                "number": 41,
                "url": "https://github.com/test/repo/pull/41",
                "source_branch": "u/s--c-1111111",
                "target_branch": "main",
            })
        );
        assert_eq!(
            change.expected,
            json!({"head_sha": "1111111111111111111111111111111111111111"})
        );
        assert_eq!(DirectMergeAttempt::try_from(&change).unwrap(), attempt);
    }

    #[test]
    fn malformed_direct_merge_entry_names_itself() {
        let mut change = RemoteChange::from(("s", &attempt(41, "op_merge")));
        change.expected = json!({});
        let error = DirectMergeAttempt::try_from(&change).unwrap_err();
        assert_eq!(
            error.to_string(),
            "journal entry land:merge:s:op_merge is not a direct merge attempt: missing head_sha"
        );
        let mut moved = RemoteChange::from(("s", &attempt(41, "op_merge")));
        moved.stack = "other".to_string();
        assert!(DirectMergeAttempt::try_from(&moved).is_err());
        let mut wrong_kind = RemoteChange::from(("s", &attempt(41, "op_merge")));
        wrong_kind.kind = ChangeKind::LandMaintenance;
        assert!(DirectMergeAttempt::try_from(&wrong_kind).is_err());
    }

    #[test]
    fn translate_legacy_direct_merge_keeps_every_field() {
        let config: Config = serde_json::from_value(legacy_on_disk()).unwrap();
        assert!(config.stacks["s"].direct_merge_attempt.is_none());
        assert_eq!(
            config.pending_remote_changes,
            [RemoteChange::from(("s", &attempt(41, "op_merge")))]
        );
        assert_eq!(
            config.direct_merge_attempt("s"),
            Some(attempt(41, "op_merge"))
        );
    }

    #[test]
    fn translate_legacy_direct_merge_reads_a_missing_url_as_empty() {
        let mut on_disk = legacy_on_disk();
        on_disk["stacks"]["s"]["direct_merge_attempt"]
            .as_object_mut()
            .unwrap()
            .remove("url");
        let config: Config = serde_json::from_value(on_disk).unwrap();
        let mut expected = attempt(41, "op_merge");
        expected.url = String::new();
        assert_eq!(config.direct_merge_attempt("s"), Some(expected));
    }

    #[test]
    fn journal_direct_merge_wins_over_legacy_field() {
        let journaled = attempt(42, "op_journaled");
        let journal_entry = RemoteChange::from(("s", &journaled));
        let mut on_disk = legacy_on_disk();
        on_disk["pending_remote_changes"] = json!([journal_entry]);
        let config: Config = serde_json::from_value(on_disk).unwrap();
        assert_eq!(config.pending_remote_changes, [journal_entry]);
        assert_eq!(config.direct_merge_attempt("s"), Some(journaled));
        assert!(config.stacks["s"].direct_merge_attempt.is_none());
    }

    // -- DirectMergeKind -------------------------------------------------------

    use crate::executor::{Observation, Precheck, RemoteChangeKind};
    use crate::provider::Provider;

    const HEAD: &str = "1111111111111111111111111111111111111111";

    /// A `gh` on `PATH`: `pr view` prints `pr.json` (or fails like a dropped
    /// connection without it); `pr merge` fails with `merge.err` when present;
    /// `api -X PUT` (the asynchronous merge) prints `put.json`.
    #[cfg(unix)]
    struct GhFake {
        _lock: std::sync::MutexGuard<'static, ()>,
        dir: tempfile::TempDir,
        old_path: Option<std::ffi::OsString>,
    }

    #[cfg(unix)]
    impl GhFake {
        fn new() -> Self {
            use std::os::unix::fs::PermissionsExt;
            let lock = crate::PATH_FAKE_LOCK
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let dir = tempfile::tempdir().unwrap();
            let script = dir.path().join("gh");
            std::fs::write(
                &script,
                format!(
                    r#"#!/bin/sh
d='{dir}'
if [ "$1 $2" = "pr view" ] && [ -f "$d/pr.json" ]; then cat "$d/pr.json"; exit 0; fi
if [ "$1 $2" = "pr merge" ]; then
  if [ -f "$d/merge.err" ]; then cat "$d/merge.err" >&2; exit 1; fi
  exit 0
fi
if [ "$1 $2 $3" = "api -X PUT" ] && [ -f "$d/put.json" ]; then cat "$d/put.json"; exit 0; fi
echo 'error connecting to api.github.com' >&2
exit 1
"#,
                    dir = dir.path().display()
                ),
            )
            .unwrap();
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
            let old_path = std::env::var_os("PATH");
            let path = format!(
                "{}:{}",
                dir.path().display(),
                old_path.as_deref().unwrap_or_default().to_string_lossy()
            );
            unsafe { std::env::set_var("PATH", path) };
            Self {
                _lock: lock,
                dir,
                old_path,
            }
        }

        /// Answer reads with review `number` in `state` at `head` into `base`.
        fn view(&self, number: u64, state: &str, head: &str, base: &str, auto_merge: bool) {
            std::fs::write(
                self.dir.path().join("pr.json"),
                json!({
                    "number": number, "title": "entry", "state": state,
                    "url": "https://example.test/pull/41", "headRefName": "u/s--c-1111111",
                    "headRefOid": head, "baseRefName": base, "mergeCommit": null,
                    "isDraft": false, "mergeable": "MERGEABLE",
                    "mergeStateStatus": "CLEAN",
                    "autoMergeRequest": if auto_merge { json!({"enabledAt": "now"}) } else { Value::Null },
                    "reviews": [], "reviewDecision": "APPROVED"
                })
                .to_string(),
            )
            .unwrap();
        }

        fn unreachable(&self) {
            let _ = std::fs::remove_file(self.dir.path().join("pr.json"));
        }

        /// Make `gh pr merge` fail with `stderr`.
        fn refuse_merge(&self, stderr: &str) {
            std::fs::write(self.dir.path().join("merge.err"), stderr).unwrap();
        }

        /// Answer the asynchronous merge request with `response`.
        fn answer_async(&self, response: Value) {
            std::fs::write(self.dir.path().join("put.json"), response.to_string()).unwrap();
        }
    }

    #[cfg(unix)]
    impl Drop for GhFake {
        fn drop(&mut self) {
            unsafe {
                match self.old_path.take() {
                    Some(path) => std::env::set_var("PATH", path),
                    None => std::env::remove_var("PATH"),
                }
            }
        }
    }

    fn kind(provider: &Provider) -> DirectMergeKind<'_> {
        let mut attempt = attempt(41, "op_merge");
        attempt.head_sha = HEAD.to_string();
        DirectMergeKind::new(provider, attempt, true, false)
    }

    #[cfg(unix)]
    #[test]
    fn observe_maps_every_forge_state() {
        let fake = GhFake::new();
        let provider = Provider::GitHub;
        let kind = kind(&provider);
        let other = "2222222222222222222222222222222222222222";
        assert_eq!(
            kind.precheck(&Config::default()).unwrap(),
            Precheck::Proceed
        );

        // Merged at the recorded head into the recorded target.
        fake.view(41, "MERGED", HEAD, "main", false);
        assert_eq!(kind.observe(), Observation::Applied);
        assert_eq!(
            kind.effect(),
            crate::operations::RemoteEffect::PrMerged {
                number: 41,
                url: "https://example.test/pull/41".to_string()
            }
        );
        assert_eq!(kind.take_unknown_reason(), None);

        // Merged at the recorded head into another base.
        fake.view(41, "MERGED", HEAD, "release", false);
        let into_other_base =
            "PR #41 was merged at the recorded head into release, not the recorded target main";
        assert_eq!(
            kind.observe(),
            Observation::Unknown(into_other_base.to_string())
        );
        assert_eq!(kind.take_unknown_reason().as_deref(), Some(into_other_base));
        assert_eq!(kind.take_unknown_reason(), None);

        // Open at the recorded head with auto-merge set.
        fake.view(41, "OPEN", HEAD, "main", true);
        let queued = "PR #41 is queued to merge on the provider; wait for it to merge or cancel the queued merge";
        assert_eq!(kind.observe(), Observation::Unknown(queued.to_string()));
        assert_eq!(kind.take_unknown_reason().as_deref(), Some(queued));

        // The forge cannot be read, or answers for another review.
        fake.unreachable();
        assert!(
            matches!(kind.observe(), Observation::Unknown(reason) if reason.starts_with("PR #41 could not be read (")),
        );
        assert!(kind
            .take_unknown_reason()
            .is_some_and(|reason| reason.starts_with("PR #41 could not be read (")));
        fake.view(42, "MERGED", HEAD, "main", false);
        assert_eq!(
            kind.observe(),
            Observation::Unknown("the provider answered for #42 instead of #41".to_string())
        );

        // Everything else: this attempt did not merge it.
        for (state, head, auto_merge) in [
            ("OPEN", HEAD, false),
            ("OPEN", other, false),
            ("OPEN", other, true),
            ("CLOSED", HEAD, false),
            ("MERGED", other, false),
        ] {
            fake.view(41, state, head, "main", auto_merge);
            assert_eq!(
                kind.observe(),
                Observation::Absent,
                "{state} at {head} (auto-merge {auto_merge})"
            );
        }
    }

    #[test]
    fn on_applied_keeps_the_entry() {
        let provider = Provider::GitHub;
        let kind = kind(&provider);
        let mut config = Config::default();
        config.set_direct_merge_entry("s", &kind.attempt);
        let before = config.pending_remote_changes.clone();
        kind.on_applied(&mut config, &merge_id("s", "op_merge"));
        assert_eq!(config.pending_remote_changes, before);
        assert_eq!(config.direct_merge_attempt("s"), Some(kind.attempt.clone()));
    }

    #[cfg(unix)]
    #[test]
    fn async_pending_and_queued_are_not_rejections() {
        let fake = GhFake::new();
        let provider = Provider::GitHub;
        fake.refuse_merge(
            "GraphQL: This pull request is part of a stack and must be merged using the asynchronous merge REST API. (mergePullRequest)",
        );
        // Still pending: no request id to follow, so no status read either.
        fake.answer_async(json!({"status": "pending", "details": {}}));
        let pending = kind(&provider);
        let error = pending.apply().unwrap_err();
        assert!(!crate::provider_error::is_not_applied(&error), "{error:?}");
        assert!(
            matches!(pending.take_failure(), Some(GgError::MergeStillPending(41))),
            "pending"
        );
        assert!(pending.take_failure().is_none());

        // Added to a merge queue.
        fake.answer_async(json!({"status": "enqueued", "details": {}}));
        let queued = kind(&provider);
        let error = queued.apply().unwrap_err();
        assert!(!crate::provider_error::is_not_applied(&error), "{error:?}");
        assert!(
            matches!(queued.take_failure(), Some(GgError::MergeQueued(41))),
            "queued"
        );

        // A failed asynchronous merge is GitHub's refusal.
        fake.answer_async(json!({"status": "failed", "details": {"message": "review required"}}));
        let failed = kind(&provider);
        let error = failed.apply().unwrap_err();
        assert!(crate::provider_error::is_not_applied(&error), "{error:?}");
        let failure = failed.take_failure().unwrap();
        assert!(
            crate::provider_error::is_not_applied(&failure),
            "{failure:?}"
        );
        assert!(failure.to_string().contains("review required"), "{failure}");

        // An ordinary connection failure is not a refusal either.
        let lost = kind(&provider);
        std::fs::remove_file(fake.dir.path().join("put.json")).unwrap();
        let error = lost.apply().unwrap_err();
        assert!(!crate::provider_error::is_not_applied(&error), "{error:?}");
        assert!(lost.take_failure().is_some());
    }

    #[cfg(unix)]
    #[test]
    fn apply_success_keeps_no_failure() {
        let _fake = GhFake::new();
        let provider = Provider::GitHub;
        let kind = kind(&provider);
        kind.apply().unwrap();
        assert!(kind.take_failure().is_none());
    }
}
