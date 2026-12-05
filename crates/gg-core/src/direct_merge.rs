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
//! `gg reconcile` keys it by that operation id.
//!
//! The entry outlives a successful merge: it stays the completion authority
//! of the merged entry until Land's final replacement removes it. It is also
//! cleared when the forge refuses the merge, by the resolver, with its stack
//! (`gg clean`), and by `gg reconcile --discard-pending`.

use serde_json::{json, Value};

use crate::config::{Config, DirectMergeAttempt};
use crate::error::GgError;
use crate::journal::{ChangeKind, ChangeState, RemoteChange};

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
}
