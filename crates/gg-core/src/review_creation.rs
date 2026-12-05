//! Sync's review creation intents and replaced-review follow-ups as journal
//! entries (`Config::pending_remote_changes`).
//!
//! - A review creation intent is one attempt-only entry (`owed = false`),
//!   kind `review_creation`, id `sync:create:<stack>:<gg_id>`, `review`
//!   none, `target`
//!   `{"gg_id","source_branch","target_branch","replaces": ReplacedReview|null}`,
//!   `expected` `{"head_sha": string|null}`, state `Attempted`, and
//!   `source_operation_id` the operation that armed the create.
//! - A replaced-review follow-up is one owed entry (`owed = true`), kind
//!   `replacement_followup`, id `sync:replaced:<stack>:<gg_id>`, `review` the
//!   old review, `target`
//!   `{"gg_id","step","provider","project","old","replacement_number",
//!   "replacement_url","replacement_source","replacement_target"}`,
//!   `expected` `{}`, and `source_operation_id` the operation that created
//!   the replacement. The phase is the step and the state:
//!   `comment_pending` = `comment`/Planned, `comment_attempted` =
//!   `comment`/Attempted, `close_pending` = `close`/Planned,
//!   `close_attempted` = `close`/Attempted.
//!
//! `gg reconcile` keys both by the GG-ID (`target.gg_id`); the stack is in
//! the id because one GG-ID can be pending in two stacks.
//!
//! A creation entry is cleared when its mapping is installed, when the forge
//! rejects the create, by the resolver, with its stack (`gg clean`), when
//! `gg land` lands its exact mapping, or by `gg reconcile --discard-pending`.
//! A follow-up entry is cleared when its close is recorded, by the resolver
//! when the old review is closed or merged, or by
//! `gg reconcile --discard-pending`.

use serde_json::{json, Value};

use crate::config::{
    Config, ReplacedReview, ReplacementFollowup, ReplacementFollowupPhase, ReviewCreationIntent,
};
use crate::error::GgError;
use crate::journal::{ChangeKind, ChangeState, RemoteChange};

const COMMENT: &str = "comment";
const CLOSE: &str = "close";

/// The journal id of the creation intent for `gg_id` in `stack`.
pub fn creation_id(stack: &str, gg_id: &str) -> String {
    format!("sync:create:{stack}:{gg_id}")
}

/// The journal id of the follow-up on the review `gg_id` replaced in `stack`.
pub fn followup_id(stack: &str, gg_id: &str) -> String {
    format!("sync:replaced:{stack}:{gg_id}")
}

/// The GG-ID a `review_creation` or `replacement_followup` entry is about,
/// read from its target even when the rest of the entry is malformed.
pub(crate) fn entry_gg_id(change: &RemoteChange) -> Option<&str> {
    change.target.get("gg_id").and_then(Value::as_str)
}

/// The key `gg reconcile` lists an entry of these kinds under: its GG-ID, or
/// the entry's own id when the target names none (so it can be discarded).
pub(crate) fn marker_key(change: &RemoteChange) -> &str {
    entry_gg_id(change).unwrap_or(&change.id)
}

/// Whether `change` is a journal entry of `kind` in `stack` listed as `key`.
pub(crate) fn is_review_entry_of(
    change: &RemoteChange,
    kind: ChangeKind,
    stack: &str,
    key: &str,
) -> bool {
    change.kind == kind && change.stack == stack && marker_key(change) == key
}

/// `(stack, gg_id, intent)` as a journal entry.
impl From<(&str, &str, &ReviewCreationIntent)> for RemoteChange {
    fn from((stack, gg_id, intent): (&str, &str, &ReviewCreationIntent)) -> Self {
        RemoteChange {
            id: creation_id(stack, gg_id),
            kind: ChangeKind::ReviewCreation,
            stack: stack.to_string(),
            review: None,
            target: json!({
                "gg_id": gg_id,
                "source_branch": intent.source_branch,
                "target_branch": intent.target_branch,
                "replaces": intent.replaces,
            }),
            expected: json!({ "head_sha": intent.head_sha }),
            state: ChangeState::Attempted,
            source_operation_id: intent.origin_operation_id.clone(),
            owed: false,
        }
    }
}

/// `(stack, gg_id, follow-up)` as a journal entry.
impl From<(&str, &str, &ReplacementFollowup)> for RemoteChange {
    fn from((stack, gg_id, followup): (&str, &str, &ReplacementFollowup)) -> Self {
        let (step, state) = match followup.phase {
            ReplacementFollowupPhase::CommentPending => (COMMENT, ChangeState::Planned),
            ReplacementFollowupPhase::CommentAttempted => (COMMENT, ChangeState::Attempted),
            ReplacementFollowupPhase::ClosePending => (CLOSE, ChangeState::Planned),
            ReplacementFollowupPhase::CloseAttempted => (CLOSE, ChangeState::Attempted),
        };
        RemoteChange {
            id: followup_id(stack, gg_id),
            kind: ChangeKind::ReplacementFollowup,
            stack: stack.to_string(),
            review: Some(followup.old.number),
            target: json!({
                "gg_id": gg_id,
                "step": step,
                "provider": followup.provider,
                "project": followup.project,
                "old": followup.old,
                "replacement_number": followup.replacement_number,
                "replacement_url": followup.replacement_url,
                "replacement_source": followup.replacement_source,
                "replacement_target": followup.replacement_target,
            }),
            expected: json!({}),
            state,
            source_operation_id: followup.operation_id.clone(),
            owed: true,
        }
    }
}

/// Readers for a journal entry's payload, failing with the entry named.
struct Payload<'a> {
    change: &'a RemoteChange,
    what: &'static str,
}

impl Payload<'_> {
    fn malformed(&self, why: &str) -> GgError {
        GgError::Other(format!(
            "journal entry {} is not a {}: {why}",
            self.change.id, self.what
        ))
    }

    fn text(&self, value: &Value, key: &str) -> Result<String, GgError> {
        value
            .get(key)
            .and_then(Value::as_str)
            .map(str::to_string)
            .ok_or_else(|| self.malformed(&format!("missing {key}")))
    }

    fn number(&self, value: &Value, key: &str) -> Result<u64, GgError> {
        value
            .get(key)
            .and_then(Value::as_u64)
            .ok_or_else(|| self.malformed(&format!("missing {key}")))
    }

    fn replaced(&self, value: Option<&Value>, key: &str) -> Result<ReplacedReview, GgError> {
        value
            .and_then(|value| serde_json::from_value(value.clone()).ok())
            .ok_or_else(|| self.malformed(&format!("bad {key}")))
    }

    /// The entry's GG-ID, checked against its id.
    fn gg_id(&self, id: fn(&str, &str) -> String) -> Result<String, GgError> {
        let gg_id = self.text(&self.change.target, "gg_id")?;
        if id(&self.change.stack, &gg_id) != self.change.id {
            return Err(self.malformed("id does not name its stack and entry"));
        }
        Ok(gg_id)
    }
}

impl TryFrom<&RemoteChange> for ReviewCreationIntent {
    type Error = GgError;

    fn try_from(change: &RemoteChange) -> Result<Self, Self::Error> {
        let payload = Payload {
            change,
            what: "review creation intent",
        };
        if change.kind != ChangeKind::ReviewCreation {
            return Err(payload.malformed("wrong kind"));
        }
        payload.gg_id(creation_id)?;
        let replaces = match change.target.get("replaces") {
            None | Some(Value::Null) => None,
            value => Some(payload.replaced(value, "replaces")?),
        };
        let head_sha = match change.expected.get("head_sha") {
            None | Some(Value::Null) => None,
            Some(Value::String(head)) => Some(head.clone()),
            Some(_) => return Err(payload.malformed("bad head_sha")),
        };
        Ok(ReviewCreationIntent {
            source_branch: payload.text(&change.target, "source_branch")?,
            target_branch: payload.text(&change.target, "target_branch")?,
            origin_operation_id: change.source_operation_id.clone(),
            replaces,
            head_sha,
        })
    }
}

impl TryFrom<&RemoteChange> for ReplacementFollowup {
    type Error = GgError;

    fn try_from(change: &RemoteChange) -> Result<Self, Self::Error> {
        let payload = Payload {
            change,
            what: "replaced-review follow-up",
        };
        if change.kind != ChangeKind::ReplacementFollowup {
            return Err(payload.malformed("wrong kind"));
        }
        payload.gg_id(followup_id)?;
        let target = &change.target;
        let phase = match (payload.text(target, "step")?.as_str(), change.state) {
            (COMMENT, ChangeState::Planned) => ReplacementFollowupPhase::CommentPending,
            (COMMENT, ChangeState::Attempted) => ReplacementFollowupPhase::CommentAttempted,
            (CLOSE, ChangeState::Planned) => ReplacementFollowupPhase::ClosePending,
            (CLOSE, ChangeState::Attempted) => ReplacementFollowupPhase::CloseAttempted,
            _ => return Err(payload.malformed("unknown step")),
        };
        let old = payload.replaced(target.get("old"), "old")?;
        if change.review != Some(old.number) {
            return Err(payload.malformed("review is not the replaced review"));
        }
        Ok(ReplacementFollowup {
            provider: payload.text(target, "provider")?,
            project: payload.text(target, "project")?,
            old,
            replacement_number: payload.number(target, "replacement_number")?,
            replacement_url: payload.text(target, "replacement_url")?,
            replacement_source: payload.text(target, "replacement_source")?,
            replacement_target: payload.text(target, "replacement_target")?,
            operation_id: change.source_operation_id.clone(),
            phase,
        })
    }
}

/// Move v0.10.13's per-stack `review_creation_intents` and
/// `replacement_followups` into the journal, one entry each. A journal entry
/// already under the same id wins over the legacy marker.
///
/// Runs on every load (`Config`'s deserialization), so the legacy maps are
/// empty in any loaded config and never serialized.
pub(crate) fn translate_legacy_review_markers(config: &mut Config) {
    let mut names = config.stacks.keys().cloned().collect::<Vec<_>>();
    names.sort();
    let mut translated = Vec::new();
    for name in names {
        let stack = config.stacks.get_mut(&name).expect("listed stack");
        let mut intents = std::mem::take(&mut stack.review_creation_intents)
            .into_iter()
            .collect::<Vec<_>>();
        intents.sort_by(|(a, _), (b, _)| a.cmp(b));
        for (gg_id, intent) in &intents {
            translated.push(RemoteChange::from((name.as_str(), gg_id.as_str(), intent)));
        }
        let mut followups = std::mem::take(&mut stack.replacement_followups)
            .into_iter()
            .collect::<Vec<_>>();
        followups.sort_by(|(a, _), (b, _)| a.cmp(b));
        for (gg_id, followup) in &followups {
            translated.push(RemoteChange::from((
                name.as_str(),
                gg_id.as_str(),
                followup,
            )));
        }
    }
    for change in translated {
        let journaled = config
            .pending_remote_changes
            .iter()
            .any(|existing| existing.id == change.id);
        if !journaled {
            config.pending_remote_changes.push(change);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn intent(head_sha: Option<&str>, replaces: bool) -> ReviewCreationIntent {
        ReviewCreationIntent {
            source_branch: "u/s--c-1111111".into(),
            target_branch: "main".into(),
            origin_operation_id: "op_create".into(),
            replaces: replaces.then(|| ReplacedReview {
                number: 7,
                url: "https://example.test/7".into(),
                source_branch: "u/old--c-1111111".into(),
                target_branch: "main".into(),
            }),
            head_sha: head_sha.map(str::to_string),
        }
    }

    fn followup(phase: ReplacementFollowupPhase) -> ReplacementFollowup {
        ReplacementFollowup {
            provider: "github".into(),
            project: "git@github.com:test/repo.git".into(),
            old: ReplacedReview {
                number: 41,
                url: "https://example.test/41".into(),
                source_branch: "u/old--c-1111111".into(),
                target_branch: "main".into(),
            },
            replacement_number: 50,
            replacement_url: "https://example.test/50".into(),
            replacement_source: "u/s--c-1111111".into(),
            replacement_target: "main".into(),
            operation_id: "op_create".into(),
            phase,
        }
    }

    #[test]
    fn creation_intent_maps_to_the_journal_and_back() {
        let original = intent(Some("abc"), true);
        let change = RemoteChange::from(("s", "c-1111111", &original));
        assert_eq!(
            change,
            RemoteChange {
                id: "sync:create:s:c-1111111".into(),
                kind: ChangeKind::ReviewCreation,
                stack: "s".into(),
                review: None,
                target: json!({
                    "gg_id": "c-1111111",
                    "source_branch": "u/s--c-1111111",
                    "target_branch": "main",
                    "replaces": {
                        "number": 7,
                        "url": "https://example.test/7",
                        "source_branch": "u/old--c-1111111",
                        "target_branch": "main",
                    },
                }),
                expected: json!({"head_sha": "abc"}),
                state: ChangeState::Attempted,
                source_operation_id: "op_create".into(),
                owed: false,
            }
        );
        assert_eq!(ReviewCreationIntent::try_from(&change).unwrap(), original);

        // A v0.10.11 intent: no head, no replaced review.
        let original = intent(None, false);
        let change = RemoteChange::from(("s", "c-1111111", &original));
        assert_eq!(change.target["replaces"], Value::Null);
        assert_eq!(change.expected, json!({"head_sha": null}));
        assert_eq!(ReviewCreationIntent::try_from(&change).unwrap(), original);
    }

    #[test]
    fn followup_maps_each_phase_to_a_step_and_state() {
        for (phase, step, state) in [
            (
                ReplacementFollowupPhase::CommentPending,
                COMMENT,
                ChangeState::Planned,
            ),
            (
                ReplacementFollowupPhase::CommentAttempted,
                COMMENT,
                ChangeState::Attempted,
            ),
            (
                ReplacementFollowupPhase::ClosePending,
                CLOSE,
                ChangeState::Planned,
            ),
            (
                ReplacementFollowupPhase::CloseAttempted,
                CLOSE,
                ChangeState::Attempted,
            ),
        ] {
            let original = followup(phase);
            let change = RemoteChange::from(("s", "c-1111111", &original));
            assert_eq!(
                change,
                RemoteChange {
                    id: "sync:replaced:s:c-1111111".into(),
                    kind: ChangeKind::ReplacementFollowup,
                    stack: "s".into(),
                    review: Some(41),
                    target: json!({
                        "gg_id": "c-1111111",
                        "step": step,
                        "provider": "github",
                        "project": "git@github.com:test/repo.git",
                        "old": {
                            "number": 41,
                            "url": "https://example.test/41",
                            "source_branch": "u/old--c-1111111",
                            "target_branch": "main",
                        },
                        "replacement_number": 50,
                        "replacement_url": "https://example.test/50",
                        "replacement_source": "u/s--c-1111111",
                        "replacement_target": "main",
                    }),
                    expected: json!({}),
                    state,
                    source_operation_id: "op_create".into(),
                    owed: true,
                },
                "{phase:?}"
            );
            assert_eq!(ReplacementFollowup::try_from(&change).unwrap(), original);
        }
    }

    #[test]
    fn malformed_entries_do_not_convert() {
        let creation = RemoteChange::from(("s", "c-1111111", &intent(None, false)));
        let mut moved = creation.clone();
        moved.stack = "t".into();
        assert!(ReviewCreationIntent::try_from(&moved)
            .is_err_and(|error| error.to_string().contains("id does not name")));
        let mut headless = creation.clone();
        headless.expected = json!({"head_sha": 7});
        assert!(ReviewCreationIntent::try_from(&headless)
            .is_err_and(|error| error.to_string().contains("bad head_sha")));
        let mut wrong = creation.clone();
        wrong.kind = ChangeKind::ReplacementFollowup;
        assert!(ReviewCreationIntent::try_from(&wrong).is_err());
        assert!(ReplacementFollowup::try_from(&creation).is_err());

        let change = RemoteChange::from((
            "s",
            "c-1111111",
            &followup(ReplacementFollowupPhase::ClosePending),
        ));
        let mut step = change.clone();
        step.target["step"] = json!("merge");
        assert!(ReplacementFollowup::try_from(&step)
            .is_err_and(|error| error.to_string().contains("unknown step")));
        let mut review = change.clone();
        review.review = Some(42);
        assert!(ReplacementFollowup::try_from(&review)
            .is_err_and(|error| error.to_string().contains("not the replaced review")));
        let mut keyless = change;
        keyless.target.as_object_mut().unwrap().remove("gg_id");
        assert!(ReplacementFollowup::try_from(&keyless)
            .is_err_and(|error| error.to_string().contains("missing gg_id")));
        assert_eq!(marker_key(&keyless), "sync:replaced:s:c-1111111");
    }

    /// v0.10.13 config with a creation intent and a follow-up in each phase.
    fn legacy_config() -> Config {
        let followups = [
            ("c-3333333", "comment_pending"),
            ("c-4444444", "comment_attempted"),
            ("c-5555555", "close_pending"),
            ("c-6666666", "close_attempted"),
        ]
        .into_iter()
        .map(|(gg_id, phase)| {
            (
                gg_id.to_string(),
                json!({
                    "provider": "github",
                    "project": "git@github.com:test/repo.git",
                    "old": {"number": 41, "source_branch": "u/old", "target_branch": "main"},
                    "replacement_number": 50,
                    "replacement_source": "u/s",
                    "replacement_target": "main",
                    "operation_id": "op_create",
                    "phase": phase,
                }),
            )
        })
        .collect::<serde_json::Map<_, _>>();
        serde_json::from_value(json!({
            "schema_version": 2,
            "stacks": {"s": {
                "review_creation_intents": {"c-1111111": {
                    "source_branch": "u/s--c-1111111",
                    "target_branch": "main",
                    "origin_operation_id": "op_intent",
                    "head_sha": "abc",
                }},
                "replacement_followups": followups,
            }},
        }))
        .unwrap()
    }

    #[test]
    fn translate_legacy_review_markers_maps_every_phase() {
        let config = legacy_config();
        let stack = &config.stacks["s"];
        assert!(stack.review_creation_intents.is_empty());
        assert!(stack.replacement_followups.is_empty());
        let entries = config
            .pending_remote_changes
            .iter()
            .map(|change| {
                (
                    change.id.as_str(),
                    change.kind,
                    change.target.get("step").and_then(Value::as_str),
                    change.state,
                    change.owed,
                    change.source_operation_id.as_str(),
                )
            })
            .collect::<Vec<_>>();
        use ChangeKind::{ReplacementFollowup as Followup, ReviewCreation as Creation};
        use ChangeState::{Attempted, Planned};
        assert_eq!(
            entries,
            [
                (
                    "sync:create:s:c-1111111",
                    Creation,
                    None,
                    Attempted,
                    false,
                    "op_intent"
                ),
                (
                    "sync:replaced:s:c-3333333",
                    Followup,
                    Some(COMMENT),
                    Planned,
                    true,
                    "op_create"
                ),
                (
                    "sync:replaced:s:c-4444444",
                    Followup,
                    Some(COMMENT),
                    Attempted,
                    true,
                    "op_create"
                ),
                (
                    "sync:replaced:s:c-5555555",
                    Followup,
                    Some(CLOSE),
                    Planned,
                    true,
                    "op_create"
                ),
                (
                    "sync:replaced:s:c-6666666",
                    Followup,
                    Some(CLOSE),
                    Attempted,
                    true,
                    "op_create"
                ),
            ]
        );
        // The url a v0.10.11 follow-up lacked reads as empty.
        let followups = config.replacement_followups_of("s");
        assert_eq!(followups.len(), 4);
        assert!(followups
            .iter()
            .all(|(_, followup)| followup.old.url.is_empty()));
    }

    #[test]
    fn journal_entry_wins_over_legacy_marker() {
        let mut journaled = followup(ReplacementFollowupPhase::ClosePending);
        journaled.replacement_number = 99;
        let journal_entry = RemoteChange::from(("s", "c-3333333", &journaled));
        let mut on_disk = serde_json::to_value(legacy_config()).unwrap();
        on_disk["pending_remote_changes"] = json!([journal_entry]);
        // The legacy marker for the same entry, as an older gg left it.
        on_disk["stacks"]["s"]["replacement_followups"] = json!({"c-3333333": {
            "provider": "github",
            "project": "git@github.com:test/repo.git",
            "old": {"number": 41, "source_branch": "u/old", "target_branch": "main"},
            "replacement_number": 50,
            "replacement_source": "u/s",
            "replacement_target": "main",
            "operation_id": "op_create",
            "phase": "comment_pending",
        }});
        let config: Config = serde_json::from_value(on_disk).unwrap();
        let entries = config
            .pending_remote_changes
            .iter()
            .filter(|change| change.id == followup_id("s", "c-3333333"))
            .collect::<Vec<_>>();
        assert_eq!(entries, [&journal_entry]);
        assert_eq!(
            config.replacement_followups_of("s"),
            [("c-3333333".to_string(), journaled)]
        );
    }

    #[test]
    fn same_gg_id_in_two_stacks_keeps_two_entries() {
        let config: Config = serde_json::from_value(json!({"stacks": {
            "s": {"review_creation_intents": {"c-1111111": {
                "source_branch": "u/s--c-1111111", "target_branch": "main",
                "origin_operation_id": "op_s"}}},
            "t": {"review_creation_intents": {"c-1111111": {
                "source_branch": "u/t--c-1111111", "target_branch": "main",
                "origin_operation_id": "op_t"}}},
        }}))
        .unwrap();
        let ids = config
            .pending_remote_changes
            .iter()
            .map(|change| change.id.as_str())
            .collect::<Vec<_>>();
        assert_eq!(ids, ["sync:create:s:c-1111111", "sync:create:t:c-1111111"]);
        let source = |stack: &str| {
            config
                .get_review_creation_intent(stack, "c-1111111")
                .map(|intent| intent.source_branch)
        };
        assert_eq!(source("s").as_deref(), Some("u/s--c-1111111"));
        assert_eq!(source("t").as_deref(), Some("u/t--c-1111111"));
        let listed = crate::recovery::list_markers(&config)
            .into_iter()
            .map(|marker| (marker.stack, marker.key))
            .collect::<Vec<_>>();
        assert_eq!(
            listed,
            [
                ("s".to_string(), "c-1111111".to_string()),
                ("t".to_string(), "c-1111111".to_string())
            ]
        );
    }
}
