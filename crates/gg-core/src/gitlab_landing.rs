//! Land's GitLab landing requests as journal entries
//! (`Config::pending_remote_changes`).
//!
//! Each request is one attempt-only entry (`owed = false`), id
//! `land:gitlab:<action>:<stack>:<operation_id>`, `review` the MR, state
//! `Attempted`, and `source_operation_id` the Land operation that sent it.
//! Its kind is the slot v0.10.13 kept it in:
//! - `gitlab_landing` (`StackConfig.gitlab_landing_attempt` before the
//!   journal): `squash_disable`, `pipeline_start` and `queue_auto_merge`;
//! - `gitlab_train_queue` (`StackConfig.gitlab_merge_train_queue_attempt`):
//!   `queue_merge_train` and `requeue_merge_train`.
//!
//! A stack holds at most one entry of each kind. `target` is
//! `{"action","mr_number","target_project_id"?,"source_project_id"?,
//! "source_branch"?,"target_branch"?,"handoff"?,"pipeline_id"?}` and
//! `expected` is `{"source_oid"?}`; optional fields are omitted when absent,
//! as v0.10.11 markers lack some. `"handoff": "completed"` marks a completed
//! hand-off (the old `state: completed`), with the pipeline it started when
//! known.
//!
//! `gg reconcile` keys an entry by its operation id. An entry that does not
//! read as a request (a hand edit) is listed as `unreadable GitLab landing
//! request <id>` or `unreadable merge-train queue <id>`, keyed by its id when
//! that id does not name its stack and operation; it resolves as
//! undetermined, so `--discard-pending` can remove it.
//!
//! Clearing rule (squash and pipeline entries are still cleared by Land's own
//! code until their executor kind arrives, at the points below):
//! - Queue, requeue and auto-merge entries are attempt-only: the executor
//!   ([`GitLabQueueKind`]) removes them on success, on a rejection and when
//!   GitLab shows the request absent; the resolver removes them on Completed
//!   or NotApplied.
//! - Squash and pipeline entries: removed when the request was not sent
//!   (revalidation said it is not needed or failed, or a pipeline
//!   rejection). On success the entry is kept with
//!   `target.handoff = "completed"`. A completed squash entry is removed once
//!   Land emits `squash_checkpoint`; a completed pipeline entry where the
//!   completed slot was cleared: a terminal MR, a moot identity, a finished
//!   queue. The resolver turns an attempted entry into a completed one or
//!   removes it.
//! - All of them: `Config::remove_stack` drops the stack's entries, and
//!   `gg reconcile --discard-pending` removes an undetermined one.

use std::cell::RefCell;

use serde_json::{Map, Value};

use crate::config::{Config, GitLabLandingAttempt, GitLabLandingAttemptState};
use crate::error::GgError;
use crate::executor::{Observation, Precheck, RemoteChangeKind};
use crate::glab::AutoMergeResult;
use crate::journal::{ChangeKind, ChangeState, RemoteChange};
use crate::operations::RemoteEffect;
use crate::provider::{PrInfo, PrState, Provider};

/// The value of `target.handoff` on a completed hand-off.
const COMPLETED: &str = "completed";

/// The journal id of the GitLab `action` attempted by `operation_id` in
/// `stack`.
pub fn gitlab_id(action: &str, stack: &str, operation_id: &str) -> String {
    format!("land:gitlab:{action}:{stack}:{operation_id}")
}

/// Whether `kind` is one of the two GitLab landing kinds.
pub(crate) fn is_gitlab_kind(kind: ChangeKind) -> bool {
    matches!(
        kind,
        ChangeKind::GitLabLanding | ChangeKind::GitLabTrainQueue
    )
}

/// `(kind, stack, attempt)` as a journal entry of `kind`.
impl From<(ChangeKind, &str, &GitLabLandingAttempt)> for RemoteChange {
    fn from((kind, stack, attempt): (ChangeKind, &str, &GitLabLandingAttempt)) -> Self {
        let mut target = Map::new();
        target.insert("action".into(), attempt.action.clone().into());
        target.insert("mr_number".into(), attempt.mr_number.into());
        if let Some(id) = attempt.target_project_id {
            target.insert("target_project_id".into(), id.into());
        }
        if let Some(id) = attempt.source_project_id {
            target.insert("source_project_id".into(), id.into());
        }
        if let Some(branch) = &attempt.source_branch {
            target.insert("source_branch".into(), branch.clone().into());
        }
        if let Some(branch) = &attempt.target_branch {
            target.insert("target_branch".into(), branch.clone().into());
        }
        if attempt.state == GitLabLandingAttemptState::Completed {
            target.insert("handoff".into(), COMPLETED.into());
        }
        if let Some(id) = attempt.pipeline_id {
            target.insert("pipeline_id".into(), id.into());
        }
        let mut expected = Map::new();
        if let Some(oid) = &attempt.source_oid {
            expected.insert("source_oid".into(), oid.clone().into());
        }
        RemoteChange {
            id: gitlab_id(&attempt.action, stack, &attempt.operation_id),
            kind,
            stack: stack.to_string(),
            review: Some(attempt.mr_number),
            target: target.into(),
            expected: expected.into(),
            state: ChangeState::Attempted,
            source_operation_id: attempt.operation_id.clone(),
            owed: false,
        }
    }
}

impl TryFrom<&RemoteChange> for GitLabLandingAttempt {
    type Error = GgError;

    fn try_from(change: &RemoteChange) -> Result<Self, Self::Error> {
        let malformed = |why: &str| {
            GgError::Other(format!(
                "journal entry {} is not a GitLab landing request: {why}",
                change.id
            ))
        };
        let optional = |value: &Value, key: &str| -> Result<Option<Value>, GgError> {
            match value.get(key) {
                None => Ok(None),
                Some(field) => Ok(Some(field.clone())),
            }
        };
        let text = |value: &Value, key: &str| -> Result<Option<String>, GgError> {
            optional(value, key)?
                .map(|field| {
                    field
                        .as_str()
                        .map(str::to_string)
                        .ok_or_else(|| malformed(&format!("bad {key}")))
                })
                .transpose()
        };
        let number = |value: &Value, key: &str| -> Result<Option<u64>, GgError> {
            optional(value, key)?
                .map(|field| {
                    field
                        .as_u64()
                        .ok_or_else(|| malformed(&format!("bad {key}")))
                })
                .transpose()
        };
        if !is_gitlab_kind(change.kind) {
            return Err(malformed("wrong kind"));
        }
        if change.state != ChangeState::Attempted || change.owed {
            return Err(malformed("not an attempt"));
        }
        let action = text(&change.target, "action")?.ok_or_else(|| malformed("missing action"))?;
        if gitlab_id(&action, &change.stack, &change.source_operation_id) != change.id {
            return Err(malformed(
                "id does not name its action, stack and operation",
            ));
        }
        let mr_number =
            number(&change.target, "mr_number")?.ok_or_else(|| malformed("missing mr_number"))?;
        if change.review != Some(mr_number) {
            return Err(malformed("review is not the MR"));
        }
        let state = match text(&change.target, "handoff")?.as_deref() {
            None => GitLabLandingAttemptState::Attempted,
            Some(COMPLETED) => GitLabLandingAttemptState::Completed,
            Some(_) => return Err(malformed("bad handoff")),
        };
        Ok(GitLabLandingAttempt {
            mr_number,
            action,
            operation_id: change.source_operation_id.clone(),
            state,
            target_project_id: number(&change.target, "target_project_id")?,
            source_project_id: number(&change.target, "source_project_id")?,
            source_branch: text(&change.target, "source_branch")?,
            source_oid: text(&change.expected, "source_oid")?,
            target_branch: text(&change.target, "target_branch")?,
            pipeline_id: number(&change.target, "pipeline_id")?,
        })
    }
}

/// The reconcile key of a GitLab entry: the operation that sent the request,
/// or the entry's id when that id does not name its action, stack and
/// operation.
pub(crate) fn marker_key(change: &RemoteChange) -> &str {
    let names_itself = change
        .target
        .get("action")
        .and_then(Value::as_str)
        .is_some_and(|action| {
            gitlab_id(action, &change.stack, &change.source_operation_id) == change.id
        });
    if names_itself {
        &change.source_operation_id
    } else {
        &change.id
    }
}

/// Move v0.10.13's per-stack `gitlab_landing_attempt` and
/// `gitlab_merge_train_queue_attempt` into the journal. An entry already
/// journaled for the stack and kind wins (a stack holds one of each).
pub(crate) fn translate_legacy_gitlab_landing(config: &mut Config) {
    let mut names = config.stacks.keys().cloned().collect::<Vec<_>>();
    names.sort();
    for name in names {
        let stack = config.stacks.get_mut(&name).expect("listed stack");
        let legacy = [
            (
                ChangeKind::GitLabLanding,
                stack.gitlab_landing_attempt.take(),
            ),
            (
                ChangeKind::GitLabTrainQueue,
                stack.gitlab_merge_train_queue_attempt.take(),
            ),
        ];
        for (kind, attempt) in legacy {
            let Some(attempt) = attempt else {
                continue;
            };
            let journaled = config
                .pending_remote_changes
                .iter()
                .any(|change| change.kind == kind && change.stack == name);
            if !journaled {
                config.pending_remote_changes.push(RemoteChange::from((
                    kind,
                    name.as_str(),
                    &attempt,
                )));
            }
        }
    }
}

/// The GitLab queue requests Land sends: the merge-train queue, its requeue
/// inside `--wait`, and the auto-merge queue.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GitLabQueueAction {
    /// The first merge-train queue of an entry.
    QueueMergeTrain,
    /// The merge-train requeue after a push cancelled auto-merge.
    RequeueMergeTrain,
    /// Auto-merge when the pipeline succeeds (no merge trains).
    QueueAutoMerge,
}

impl GitLabQueueAction {
    /// The action as the entry and the operation-record args name it.
    pub fn name(self) -> &'static str {
        match self {
            Self::QueueMergeTrain => "queue_merge_train",
            Self::RequeueMergeTrain => "requeue_merge_train",
            Self::QueueAutoMerge => "queue_auto_merge",
        }
    }

    /// Whether the request puts the MR on a merge train.
    fn train(self) -> bool {
        !matches!(self, Self::QueueAutoMerge)
    }

    /// The journal kind the request is kept under (the slot v0.10.13 used).
    pub fn change_kind(self) -> ChangeKind {
        if self.train() {
            ChangeKind::GitLabTrainQueue
        } else {
            ChangeKind::GitLabLanding
        }
    }
}

/// Whether GitLab shows a queue request took effect: the MR merged at the
/// recorded head, or still open at it with auto-merge set or, for a train
/// request, with a car on the train. A recorded head of `None` (a v0.10.11
/// marker) matches any head. `Err` is the reason the train could not be read.
pub(crate) fn gitlab_queued(
    attempt: &GitLabLandingAttempt,
    train: bool,
    info: &PrInfo,
) -> std::result::Result<bool, String> {
    let same_head = crate::recovery::head_matches(info, attempt.source_oid.as_deref());
    Ok(match info.state {
        PrState::Merged => same_head,
        PrState::Open | PrState::Draft if same_head => {
            if info.auto_merge {
                true
            } else if train {
                let target = attempt
                    .target_branch
                    .clone()
                    .or_else(|| info.base_branch.clone())
                    .unwrap_or_default();
                // Any car on the train, including an `idle` one still waiting
                // for its pipeline, means the queue request took effect.
                match crate::glab::find_merge_train_car(attempt.mr_number, &target) {
                    Ok(car) => car.is_some(),
                    Err(error) => {
                        return Err(format!(
                            "the merge train for !{} could not be read ({error})",
                            attempt.mr_number
                        ))
                    }
                }
            } else {
                false
            }
        }
        _ => false,
    })
}

/// Land's merge-train queue, requeue or auto-merge queue of one MR, as the
/// executor runs it.
///
/// `apply` sends the request bound to the validated head. The executor learns
/// only whether GitLab refused it; the kind keeps GitLab's answer
/// (`take_result`) and the real error (`take_failure`) for the caller, which
/// reports them as it always has. `observe` reads the MR (and, for a train
/// request, the train) once, and keeps the reason it gives for an unknown
/// outcome (`take_unknown_reason`). Land revalidates the MR before it calls
/// the executor, so `precheck` reads nothing. The request records no
/// operation effect, and a settled entry is removed.
pub struct GitLabQueueKind<'a> {
    provider: &'a Provider,
    attempt: GitLabLandingAttempt,
    action: GitLabQueueAction,
    squash: bool,
    head: String,
    result: RefCell<Option<AutoMergeResult>>,
    failure: RefCell<Option<GgError>>,
    unknown_reason: RefCell<Option<String>>,
}

impl<'a> GitLabQueueKind<'a> {
    /// The `action` request of `attempt` through `provider`, squashed or not,
    /// bound to `head`.
    pub fn new(
        provider: &'a Provider,
        attempt: GitLabLandingAttempt,
        action: GitLabQueueAction,
        squash: bool,
        head: &str,
    ) -> Self {
        Self {
            provider,
            attempt,
            action,
            squash,
            head: head.to_string(),
            result: RefCell::new(None),
            failure: RefCell::new(None),
            unknown_reason: RefCell::new(None),
        }
    }

    /// The attempt as `stack`'s journal entry.
    pub fn change(&self, stack: &str) -> RemoteChange {
        RemoteChange::from((self.action.change_kind(), stack, &self.attempt))
    }

    /// GitLab's answer to a request that succeeded.
    pub fn take_result(&self) -> Option<AutoMergeResult> {
        self.result.borrow_mut().take()
    }

    /// The request's own error, when it failed.
    pub fn take_failure(&self) -> Option<GgError> {
        self.failure.borrow_mut().take()
    }

    /// Why the last `observe` could not tell what happened, if it could not.
    pub fn take_unknown_reason(&self) -> Option<String> {
        self.unknown_reason.borrow_mut().take()
    }

    fn unknown(&self, reason: String) -> Observation {
        *self.unknown_reason.borrow_mut() = Some(reason.clone());
        Observation::Unknown(reason)
    }
}

/// What the executor sees of a failed queue request: only whether GitLab
/// refused it. The kind keeps the real error for its caller.
fn stand_in(rejected: bool) -> GgError {
    if rejected {
        GgError::ProviderRejected {
            action: "the queue request".to_string(),
            message: "refused".to_string(),
        }
    } else {
        GgError::RemoteMutationUncertain("the queue request's outcome is unknown".to_string())
    }
}

impl RemoteChangeKind for GitLabQueueKind<'_> {
    /// Land revalidates the MR right before it calls the executor, so
    /// nothing is read here.
    fn precheck(&self, _: &Config) -> crate::error::Result<Precheck> {
        Ok(Precheck::Proceed)
    }

    fn apply(&self) -> crate::error::Result<()> {
        let number = self.attempt.mr_number;
        let result = if self.action.train() {
            self.provider
                .add_to_merge_train(number, self.squash, &self.head)
        } else {
            self.provider.auto_merge_pr_when_pipeline_succeeds(
                number,
                self.squash,
                false,
                &self.head,
            )
        };
        match result {
            Ok(result) => {
                *self.result.borrow_mut() = Some(result);
                Ok(())
            }
            Err(error) => {
                let rejected = crate::provider_error::is_not_applied(&error);
                *self.failure.borrow_mut() = Some(error);
                Err(stand_in(rejected))
            }
        }
    }

    /// The MR read once, mapped by [`gitlab_queued`]; an unreadable MR or
    /// train is unknown.
    fn observe(&self) -> Observation {
        let info = match crate::recovery::read_review(self.provider, self.attempt.mr_number) {
            Ok(info) => info,
            Err(reason) => return self.unknown(reason),
        };
        match gitlab_queued(&self.attempt, self.action.train(), &info) {
            Ok(true) => Observation::Applied,
            Ok(false) => Observation::Absent,
            Err(reason) => self.unknown(reason),
        }
    }

    fn effect(&self) -> RemoteEffect {
        unreachable!("a GitLab queue request records no effect (see `recorded_effect`)")
    }

    /// Land has never recorded a queue request as an operation effect.
    fn recorded_effect(&self) -> Option<RemoteEffect> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Config, GitLabLandingAttempt, GitLabLandingAttemptState};
    use crate::journal::{ChangeKind, ChangeState, RemoteChange};
    use serde_json::{json, Value};

    fn attempt(action: &str, operation_id: &str) -> GitLabLandingAttempt {
        GitLabLandingAttempt {
            mr_number: 41,
            action: action.to_string(),
            operation_id: operation_id.to_string(),
            state: GitLabLandingAttemptState::Attempted,
            target_project_id: Some(7),
            source_project_id: Some(8),
            source_branch: Some("u/s--c-1111111".to_string()),
            source_oid: Some("1111111111111111111111111111111111111111".to_string()),
            target_branch: Some("main".to_string()),
            pipeline_id: None,
        }
    }

    /// A v0.10.11 train attempt: no identity beyond the MR and target.
    fn bare(action: &str, operation_id: &str) -> GitLabLandingAttempt {
        GitLabLandingAttempt {
            target_project_id: None,
            source_project_id: None,
            source_branch: None,
            source_oid: None,
            ..attempt(action, operation_id)
        }
    }

    fn completed_pipeline(operation_id: &str, pipeline_id: Option<u64>) -> GitLabLandingAttempt {
        GitLabLandingAttempt {
            state: GitLabLandingAttemptState::Completed,
            pipeline_id,
            ..attempt("pipeline_start", operation_id)
        }
    }

    #[test]
    fn gitlab_id_names_action_stack_and_operation() {
        assert_eq!(
            gitlab_id("queue_merge_train", "s", "op_1"),
            "land:gitlab:queue_merge_train:s:op_1"
        );
    }

    #[test]
    fn gitlab_entry_round_trips_every_shape() {
        let attempted = attempt("squash_disable", "op_squash");
        let change = RemoteChange::from((ChangeKind::GitLabLanding, "s", &attempted));
        assert_eq!(change.id, "land:gitlab:squash_disable:s:op_squash");
        assert_eq!(change.kind, ChangeKind::GitLabLanding);
        assert_eq!(change.stack, "s");
        assert_eq!(change.review, Some(41));
        assert_eq!(change.state, ChangeState::Attempted);
        assert_eq!(change.source_operation_id, "op_squash");
        assert!(!change.owed);
        assert_eq!(
            change.target,
            json!({
                "action": "squash_disable",
                "mr_number": 41,
                "target_project_id": 7,
                "source_project_id": 8,
                "source_branch": "u/s--c-1111111",
                "target_branch": "main",
            })
        );
        assert_eq!(
            change.expected,
            json!({"source_oid": "1111111111111111111111111111111111111111"})
        );
        assert_eq!(GitLabLandingAttempt::try_from(&change).unwrap(), attempted);

        // Optional fields stay absent; a completed hand-off says so, with or without its id.
        let train = bare("queue_merge_train", "op_train");
        let change = RemoteChange::from((ChangeKind::GitLabTrainQueue, "s", &train));
        assert_eq!(
            change.target,
            json!({"action": "queue_merge_train", "mr_number": 41, "target_branch": "main"})
        );
        assert_eq!(change.expected, json!({}));
        assert_eq!(GitLabLandingAttempt::try_from(&change).unwrap(), train);
        for pipeline_id in [Some(4242), None] {
            let handoff = completed_pipeline("op_pipeline", pipeline_id);
            let change = RemoteChange::from((ChangeKind::GitLabLanding, "s", &handoff));
            assert_eq!(change.target["handoff"], "completed");
            assert_eq!(
                change.target.get("pipeline_id"),
                pipeline_id.map(Value::from).as_ref()
            );
            assert_eq!(change.state, ChangeState::Attempted);
            assert_eq!(GitLabLandingAttempt::try_from(&change).unwrap(), handoff);
        }
    }

    #[test]
    fn malformed_gitlab_entry_names_itself() {
        let entry = || RemoteChange::from((ChangeKind::GitLabLanding, "s", &attempt("x", "op")));
        let mut missing = entry();
        missing.target.as_object_mut().unwrap().remove("mr_number");
        assert_eq!(
            GitLabLandingAttempt::try_from(&missing)
                .unwrap_err()
                .to_string(),
            "journal entry land:gitlab:x:s:op is not a GitLab landing request: missing mr_number"
        );
        let mut moved = entry();
        moved.stack = "other".to_string();
        assert!(GitLabLandingAttempt::try_from(&moved).is_err());
        let mut wrong_kind = entry();
        wrong_kind.kind = ChangeKind::DirectMerge;
        assert!(GitLabLandingAttempt::try_from(&wrong_kind).is_err());
        let mut other_review = entry();
        other_review.review = Some(42);
        assert!(GitLabLandingAttempt::try_from(&other_review).is_err());
        let mut bad_handoff = entry();
        bad_handoff.target["handoff"] = json!("maybe");
        assert!(GitLabLandingAttempt::try_from(&bad_handoff).is_err());
        let mut bad_oid = entry();
        bad_oid.expected["source_oid"] = json!(7);
        assert!(GitLabLandingAttempt::try_from(&bad_oid).is_err());
    }

    /// A config as v0.10.13 saved it, with both slots on stack `s`: a completed pipeline
    /// hand-off and a v0.10.11 train attempt, and a completed squash hand-off on `t`.
    fn legacy_on_disk() -> Value {
        json!({
            "schema_version": 2,
            "stacks": {
                "s": {
                    "mrs": {"c-1111111": 41},
                    "gitlab_landing_attempt": {
                        "mr_number": 41,
                        "action": "pipeline_start",
                        "operation_id": "op_pipeline",
                        "state": "completed",
                        "target_project_id": 7,
                        "source_project_id": 8,
                        "source_branch": "u/s--c-1111111",
                        "source_oid": "1111111111111111111111111111111111111111",
                        "target_branch": "main",
                        "pipeline_id": 4242,
                    },
                    "gitlab_merge_train_queue_attempt": {
                        "mr_number": 41,
                        "action": "queue_merge_train",
                        "operation_id": "op_train",
                        "target_branch": "main",
                    },
                },
                "t": {
                    "gitlab_landing_attempt": {
                        "mr_number": 41,
                        "action": "squash_disable",
                        "operation_id": "op_squash",
                        "state": "completed",
                        "target_project_id": 7,
                        "source_project_id": 8,
                        "source_branch": "u/s--c-1111111",
                        "source_oid": "1111111111111111111111111111111111111111",
                        "target_branch": "main",
                    },
                },
            },
        })
    }

    #[test]
    fn translate_legacy_gitlab_landing_keeps_every_field_and_state() {
        let config: Config = serde_json::from_value(legacy_on_disk()).unwrap();
        for stack in config.stacks.values() {
            assert!(stack.gitlab_landing_attempt.is_none());
            assert!(stack.gitlab_merge_train_queue_attempt.is_none());
        }
        let pipeline = completed_pipeline("op_pipeline", Some(4242));
        let train = bare("queue_merge_train", "op_train");
        let squash = GitLabLandingAttempt {
            state: GitLabLandingAttemptState::Completed,
            ..attempt("squash_disable", "op_squash")
        };
        assert_eq!(
            config.pending_remote_changes,
            [
                RemoteChange::from((ChangeKind::GitLabLanding, "s", &pipeline)),
                RemoteChange::from((ChangeKind::GitLabTrainQueue, "s", &train)),
                RemoteChange::from((ChangeKind::GitLabLanding, "t", &squash)),
            ]
        );
        assert_eq!(config.gitlab_landing_attempt("s"), Some(pipeline));
        assert_eq!(config.gitlab_merge_train_queue_attempt("s"), Some(train));
        assert_eq!(config.gitlab_landing_attempt("t"), Some(squash));
        assert_eq!(config.gitlab_merge_train_queue_attempt("t"), None);
    }

    // -- GitLabQueueKind -------------------------------------------------------

    const HEAD: &str = "1111111111111111111111111111111111111111";
    const MOVED: &str = "2222222222222222222222222222222222222222";

    /// A `glab` on `PATH` that logs every call to `calls`: `mr view` prints
    /// `mr` (or fails like a dropped connection without it); a merge-train
    /// read prints `train`, fails on `train_fail`, or answers 404; a
    /// landing request fails with `request.err` when present.
    #[cfg(unix)]
    struct GlabFake {
        _lock: std::sync::MutexGuard<'static, ()>,
        dir: tempfile::TempDir,
        old_path: Option<std::ffi::OsString>,
    }

    #[cfg(unix)]
    impl GlabFake {
        fn new() -> Self {
            use std::os::unix::fs::PermissionsExt;
            let lock = crate::PATH_FAKE_LOCK
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let dir = tempfile::tempdir().unwrap();
            let script = dir.path().join("glab");
            std::fs::write(
                &script,
                format!(
                    r#"#!/bin/sh
d='{dir}'
echo "$*" >> "$d/calls"
if [ "$1 $2" = "mr view" ] && [ -f "$d/mr" ]; then cat "$d/mr"; exit 0; fi
case "$*" in
  *-X\ POST*|*--method\ PUT*)
    if [ -f "$d/request.err" ]; then cat "$d/request.err" >&2; exit 1; fi
    echo '{{}}'; exit 0;;
esac
if [ "$1" = api ]; then case "$2" in *merge_trains*)
  if [ -f "$d/train_fail" ]; then echo 'dial tcp: connection refused' >&2; exit 1; fi
  if [ -f "$d/train" ]; then cat "$d/train"; exit 0; fi
  echo '404 Not Found' >&2; exit 1;;
esac; fi
echo 'dial tcp: connection refused' >&2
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

        /// Answer `mr view` with MR `iid` in `state` at `head`.
        fn mr(&self, iid: u64, state: &str, head: &str, auto_merge: bool) {
            self.write(
                "mr",
                &json!({
                    "iid": iid, "title": "entry", "state": state,
                    "web_url": "https://example.test/41", "source_branch": "u/s--c-1111111",
                    "target_branch": "main", "sha": head,
                    "merge_when_pipeline_succeeds": auto_merge
                })
                .to_string(),
            );
        }

        /// Put MR !41 on the train as a car in `status`.
        fn car(&self, status: &str) {
            self.write(
                "train",
                &json!({"merge_request": {"iid": 41}, "status": status}).to_string(),
            );
        }

        fn write(&self, name: &str, contents: &str) {
            std::fs::write(self.dir.path().join(name), contents).unwrap();
        }

        fn remove(&self, name: &str) {
            let _ = std::fs::remove_file(self.dir.path().join(name));
        }

        fn calls(&self) -> String {
            std::fs::read_to_string(self.dir.path().join("calls")).unwrap_or_default()
        }
    }

    #[cfg(unix)]
    impl Drop for GlabFake {
        fn drop(&mut self) {
            unsafe {
                match self.old_path.take() {
                    Some(path) => std::env::set_var("PATH", path),
                    None => std::env::remove_var("PATH"),
                }
            }
        }
    }

    fn queue_kind(provider: &Provider, action: GitLabQueueAction) -> GitLabQueueKind<'_> {
        GitLabQueueKind::new(
            provider,
            GitLabLandingAttempt {
                source_oid: Some(HEAD.to_string()),
                ..attempt(action.name(), "op_queue")
            },
            action,
            true,
            HEAD,
        )
    }

    #[cfg(unix)]
    #[test]
    fn queue_observe_maps_every_forge_state() {
        let fake = GlabFake::new();
        let provider = Provider::GitLab;
        for action in [
            GitLabQueueAction::QueueMergeTrain,
            GitLabQueueAction::RequeueMergeTrain,
        ] {
            let kind = queue_kind(&provider, action);
            assert_eq!(
                kind.precheck(&Config::default()).unwrap(),
                Precheck::Proceed
            );
            assert_eq!(kind.recorded_effect(), None);

            // Merged at the recorded head: queued.
            fake.remove("train");
            fake.mr(41, "merged", HEAD, false);
            assert_eq!(kind.observe(), Observation::Applied, "{action:?}");
            // Open at the recorded head with auto-merge set: queued.
            fake.mr(41, "opened", HEAD, true);
            assert_eq!(kind.observe(), Observation::Applied, "{action:?}");
            // Open at the head on the train, even as an idle car: queued.
            fake.mr(41, "opened", HEAD, false);
            for status in ["fresh", "idle"] {
                fake.car(status);
                assert_eq!(kind.observe(), Observation::Applied, "{action:?} {status}");
            }
            // Open at the head and off the train: not applied.
            fake.remove("train");
            assert_eq!(kind.observe(), Observation::Absent, "{action:?}");
            assert_eq!(kind.take_unknown_reason(), None);
            // Merged or open at another head, or closed: not applied.
            fake.car("fresh");
            for (state, head) in [("merged", MOVED), ("opened", MOVED), ("closed", HEAD)] {
                fake.mr(41, state, head, true);
                assert_eq!(
                    kind.observe(),
                    Observation::Absent,
                    "{action:?} {state} at {head}"
                );
            }

            // The train cannot be read.
            fake.mr(41, "opened", HEAD, false);
            fake.write("train_fail", "");
            let observed = kind.observe();
            assert!(
                matches!(&observed, Observation::Unknown(reason)
                    if reason.starts_with("the merge train for !41 could not be read (")),
                "{action:?}: {observed:?}"
            );
            assert!(kind
                .take_unknown_reason()
                .is_some_and(|reason| reason.starts_with("the merge train for !41")));
            assert_eq!(kind.take_unknown_reason(), None);
            fake.remove("train_fail");

            // The MR cannot be read, or GitLab answers for another MR.
            fake.remove("mr");
            assert!(
                matches!(kind.observe(), Observation::Unknown(reason)
                    if reason.starts_with("MR !41 could not be read (")),
                "{action:?}"
            );
            fake.mr(42, "merged", HEAD, false);
            assert_eq!(
                kind.observe(),
                Observation::Unknown("the provider answered for !42 instead of !41".to_string())
            );
        }

        // A v0.10.11 attempt recorded no head: any head matches.
        let bare = GitLabQueueKind::new(
            &provider,
            GitLabLandingAttempt {
                source_oid: None,
                ..attempt("queue_merge_train", "op_queue")
            },
            GitLabQueueAction::QueueMergeTrain,
            true,
            HEAD,
        );
        fake.mr(41, "merged", MOVED, false);
        assert_eq!(bare.observe(), Observation::Applied);
        assert!(fake.calls().lines().all(|call| !call.contains("-X POST")));
    }

    #[cfg(unix)]
    #[test]
    fn auto_merge_observe_never_reads_the_train() {
        let fake = GlabFake::new();
        let provider = Provider::GitLab;
        let kind = queue_kind(&provider, GitLabQueueAction::QueueAutoMerge);
        // On the train, and the train unreadable: neither is consulted.
        fake.car("fresh");
        fake.mr(41, "opened", HEAD, false);
        assert_eq!(kind.observe(), Observation::Absent);
        fake.write("train_fail", "");
        assert_eq!(kind.observe(), Observation::Absent);
        fake.mr(41, "opened", HEAD, true);
        assert_eq!(kind.observe(), Observation::Applied);
        fake.mr(41, "merged", HEAD, false);
        assert_eq!(kind.observe(), Observation::Applied);
        let calls = fake.calls();
        assert!(!calls.contains("merge_trains"), "{calls}");
        assert_eq!(calls.lines().count(), 4, "{calls}");
    }

    #[cfg(unix)]
    #[test]
    fn queue_apply_stashes_the_result_and_the_real_error() {
        let fake = GlabFake::new();
        let provider = Provider::GitLab;
        for action in [
            GitLabQueueAction::QueueMergeTrain,
            GitLabQueueAction::QueueAutoMerge,
        ] {
            // Queued, bound to the recorded head.
            fake.remove("request.err");
            let kind = queue_kind(&provider, action);
            kind.apply().unwrap();
            assert_eq!(kind.take_result(), Some(AutoMergeResult::Queued));
            assert!(kind.take_failure().is_none());
            let calls = fake.calls();
            let request = calls.lines().last().unwrap();
            assert!(request.contains(&format!("sha={HEAD}")), "{request}");
            assert!(request.contains("squash=true"), "{request}");

            // Already queued.
            fake.write("request.err", "409 already set to Auto-Merge");
            let kind = queue_kind(&provider, action);
            kind.apply().unwrap();
            assert_eq!(kind.take_result(), Some(AutoMergeResult::AlreadyQueued));

            // Refused: the executor sees a rejection, the caller the real error.
            fake.write(
                "request.err",
                r#"glab: 422 Unprocessable Entity: {"message":"cannot be added"}"#,
            );
            let kind = queue_kind(&provider, action);
            let error = kind.apply().unwrap_err();
            assert!(crate::provider_error::is_not_applied(&error), "{error:?}");
            let failure = kind.take_failure().unwrap();
            assert!(crate::provider_error::is_not_applied(&failure));
            assert!(failure.to_string().contains("cannot be added"), "{failure}");
            assert_eq!(kind.take_result(), None);

            // A dropped connection is an unknown outcome.
            fake.write("request.err", "dial tcp: connection refused");
            let kind = queue_kind(&provider, action);
            let error = kind.apply().unwrap_err();
            assert!(!crate::provider_error::is_not_applied(&error), "{error:?}");
            assert!(kind.take_failure().is_some());
        }
    }

    #[test]
    fn queue_kind_journals_its_attempt_and_removes_it_once_applied() {
        let provider = Provider::GitLab;
        for (action, kind_of) in [
            (
                GitLabQueueAction::QueueMergeTrain,
                ChangeKind::GitLabTrainQueue,
            ),
            (
                GitLabQueueAction::RequeueMergeTrain,
                ChangeKind::GitLabTrainQueue,
            ),
            (GitLabQueueAction::QueueAutoMerge, ChangeKind::GitLabLanding),
        ] {
            let kind = queue_kind(&provider, action);
            let change = kind.change("s");
            assert_eq!(change.kind, kind_of);
            assert_eq!(
                change.id,
                format!("land:gitlab:{}:s:op_queue", action.name())
            );
            assert_eq!(
                GitLabLandingAttempt::try_from(&change).unwrap(),
                kind.attempt
            );
            let mut config = Config {
                pending_remote_changes: vec![change.clone()],
                ..Config::default()
            };
            kind.on_applied(&mut config, &change.id);
            assert!(config.pending_remote_changes.is_empty(), "{action:?}");
        }
    }

    #[test]
    fn journal_gitlab_entry_wins_over_legacy_slot() {
        let journaled = attempt("queue_auto_merge", "op_journaled");
        let entry = RemoteChange::from((ChangeKind::GitLabLanding, "s", &journaled));
        let mut on_disk = legacy_on_disk();
        on_disk["pending_remote_changes"] = json!([entry]);
        let config: Config = serde_json::from_value(on_disk).unwrap();
        // The landing slot of `s` loses to its journal entry; its train slot and `t`'s
        // landing slot are still translated.
        assert_eq!(config.pending_remote_changes[0], entry);
        assert_eq!(config.pending_remote_changes.len(), 3);
        assert_eq!(config.gitlab_landing_attempt("s"), Some(journaled));
        assert_eq!(
            config.gitlab_merge_train_queue_attempt("s"),
            Some(bare("queue_merge_train", "op_train"))
        );
        assert!(config.stacks["s"].gitlab_landing_attempt.is_none());
        assert!(config.stacks["s"]
            .gitlab_merge_train_queue_attempt
            .is_none());
    }
}
