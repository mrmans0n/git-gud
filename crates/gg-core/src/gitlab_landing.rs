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
//! Clearing rule (the executor kinds that make the executor parts real arrive
//! in Tasks 3–4; until then Land's own code clears entries at the same
//! points):
//! - Queue, requeue and auto-merge entries are attempt-only: removed on
//!   success, on a rejection and when GitLab shows the request absent; the
//!   resolver removes them on Completed or NotApplied.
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

use serde_json::{Map, Value};

use crate::config::{Config, GitLabLandingAttempt, GitLabLandingAttemptState};
use crate::error::GgError;
use crate::journal::{ChangeKind, ChangeState, RemoteChange};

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
