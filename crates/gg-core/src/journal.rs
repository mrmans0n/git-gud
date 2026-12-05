//! Types for the journal of in-flight remote changes
//! (`Config::pending_remote_changes`).
//!
//! Remote branch deletions are stored here (see the conversions with
//! [`PendingRemoteBranchDeletion`]); the other kinds migrate onto the
//! journal in their own changes. An entry is cleared by the executor on success
//! or forge rejection, by the resolver on `Completed` (or on `NotApplied` for
//! attempt-only entries), or by `gg reconcile --discard-pending`.

use serde::{Deserialize, Serialize};

use crate::config::{
    GitLabBranchDeletionAuthorization, PendingRemoteBranchDeletion, RemoteBranchDeletionState,
};
use crate::error::GgError;
use crate::recovery::MarkerKind;

/// The kind of remote change; one variant per [`MarkerKind`]. Each serializes
/// to its marker kind's [`MarkerKind::name`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChangeKind {
    ReviewCreation,
    DirectMerge,
    // `snake_case` alone would give `git_lab_landing`.
    #[serde(rename = "gitlab_landing")]
    GitLabLanding,
    #[serde(rename = "gitlab_train_queue")]
    GitLabTrainQueue,
    ReplacementFollowup,
    LandMaintenance,
    RemoteDeletion,
}

impl ChangeKind {
    /// The marker kind this change reports as in `gg reconcile` output.
    pub fn marker_kind(self) -> MarkerKind {
        match self {
            ChangeKind::ReviewCreation => MarkerKind::ReviewCreation,
            ChangeKind::DirectMerge => MarkerKind::DirectMerge,
            ChangeKind::GitLabLanding => MarkerKind::GitLabLanding,
            ChangeKind::GitLabTrainQueue => MarkerKind::GitLabTrainQueue,
            ChangeKind::ReplacementFollowup => MarkerKind::ReplacementFollowup,
            ChangeKind::LandMaintenance => MarkerKind::LandMaintenance,
            ChangeKind::RemoteDeletion => MarkerKind::RemoteDeletion,
        }
    }
}

/// How far a remote change got.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChangeState {
    /// Queued but not sent.
    Planned,
    /// The request may have reached the forge.
    Attempted,
}

/// One in-flight remote change.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteChange {
    /// Stable key, the same identity the old marker used.
    pub id: String,
    pub kind: ChangeKind,
    /// Owning stack; empty for repository-wide changes.
    pub stack: String,
    pub review: Option<u64>,
    /// Per-kind payload: what to change.
    pub target: serde_json::Value,
    /// The precondition the change was planned against.
    pub expected: serde_json::Value,
    pub state: ChangeState,
    /// The operation record that owns the attempt, or empty.
    pub source_operation_id: String,
    /// Work still owed after `NotApplied`, as opposed to attempt-only.
    pub owed: bool,
}

/// A remote branch deletion as a journal entry: `id` is the branch (the
/// reconcile key), `target` names `remote`, `branch` and, when present,
/// `gitlab_land_authorization` and `landed_entry_oid`; `expected` is
/// `{"oid": expected_oid}`.
/// Deletions are owed work and repository-wide (`stack` is empty).
impl From<&PendingRemoteBranchDeletion> for RemoteChange {
    fn from(deletion: &PendingRemoteBranchDeletion) -> Self {
        let mut target = serde_json::Map::new();
        target.insert("remote".into(), deletion.remote.clone().into());
        target.insert("branch".into(), deletion.branch.clone().into());
        if let Some(authorization) = &deletion.gitlab_land_authorization {
            target.insert(
                "gitlab_land_authorization".into(),
                serde_json::to_value(authorization).expect("authorization serializes"),
            );
        }
        if let Some(oid) = &deletion.landed_entry_oid {
            target.insert("landed_entry_oid".into(), oid.clone().into());
        }
        RemoteChange {
            id: deletion.branch.clone(),
            kind: ChangeKind::RemoteDeletion,
            stack: String::new(),
            review: deletion.landed_review,
            target: target.into(),
            expected: serde_json::json!({ "oid": deletion.expected_oid }),
            state: match deletion.state {
                RemoteBranchDeletionState::Pending => ChangeState::Planned,
                RemoteBranchDeletionState::Deleting => ChangeState::Attempted,
            },
            source_operation_id: deletion.source_operation_id.clone(),
            owed: true,
        }
    }
}

impl TryFrom<&RemoteChange> for PendingRemoteBranchDeletion {
    type Error = GgError;

    fn try_from(change: &RemoteChange) -> Result<Self, Self::Error> {
        let malformed = |what: &str| {
            GgError::Other(format!(
                "journal entry {} is not a remote branch deletion: {what}",
                change.id
            ))
        };
        if change.kind != ChangeKind::RemoteDeletion {
            return Err(malformed("wrong kind"));
        }
        let text = |value: &serde_json::Value, key: &str| {
            value
                .get(key)
                .and_then(serde_json::Value::as_str)
                .map(str::to_string)
                .ok_or_else(|| malformed(&format!("missing {key}")))
        };
        let gitlab_land_authorization = match change.target.get("gitlab_land_authorization") {
            None => None,
            Some(value) => Some(
                serde_json::from_value::<GitLabBranchDeletionAuthorization>(value.clone())
                    .map_err(|_| malformed("bad gitlab_land_authorization"))?,
            ),
        };
        let landed_entry_oid = match change.target.get("landed_entry_oid") {
            None => None,
            Some(value) => Some(
                value
                    .as_str()
                    .map(str::to_string)
                    .ok_or_else(|| malformed("bad landed_entry_oid"))?,
            ),
        };
        let branch = text(&change.target, "branch")?;
        if branch != change.id {
            return Err(malformed("id is not the target branch"));
        }
        Ok(PendingRemoteBranchDeletion {
            remote: text(&change.target, "remote")?,
            branch,
            expected_oid: text(&change.expected, "oid")?,
            source_operation_id: change.source_operation_id.clone(),
            gitlab_land_authorization,
            landed_review: change.review,
            landed_entry_oid,
            state: match change.state {
                ChangeState::Planned => RemoteBranchDeletionState::Pending,
                ChangeState::Attempted => RemoteBranchDeletionState::Deleting,
            },
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn marker_kind_is_one_to_one() {
        let kinds = [
            (ChangeKind::ReviewCreation, "review_creation"),
            (ChangeKind::DirectMerge, "direct_merge"),
            (ChangeKind::GitLabLanding, "gitlab_landing"),
            (ChangeKind::GitLabTrainQueue, "gitlab_train_queue"),
            (ChangeKind::ReplacementFollowup, "replacement_followup"),
            (ChangeKind::LandMaintenance, "land_maintenance"),
            (ChangeKind::RemoteDeletion, "remote_deletion"),
        ];
        for (kind, name) in kinds {
            assert_eq!(kind.marker_kind().name(), name);
            // The journal's on-disk name is the marker kind's name.
            assert_eq!(
                serde_json::to_value(kind).unwrap(),
                serde_json::json!(kind.marker_kind().name())
            );
            assert_eq!(
                serde_json::from_value::<ChangeKind>(serde_json::json!(name)).unwrap(),
                kind
            );
        }
    }

    fn deletion(authorization: bool) -> PendingRemoteBranchDeletion {
        PendingRemoteBranchDeletion {
            remote: "origin".to_string(),
            branch: "user/stack--c-1111111".to_string(),
            expected_oid: "1111111111111111111111111111111111111111".to_string(),
            source_operation_id: "op_1".to_string(),
            gitlab_land_authorization: authorization.then(|| GitLabBranchDeletionAuthorization {
                mr_number: 7,
                project_url: "https://gitlab.example/group/project".to_string(),
            }),
            landed_review: Some(7),
            landed_entry_oid: Some("2222222222222222222222222222222222222222".to_string()),
            state: RemoteBranchDeletionState::Deleting,
        }
    }

    #[test]
    fn deletion_maps_to_the_journal_and_back() {
        let original = deletion(true);
        let change = RemoteChange::from(&original);
        assert_eq!(
            change,
            RemoteChange {
                id: "user/stack--c-1111111".to_string(),
                kind: ChangeKind::RemoteDeletion,
                stack: String::new(),
                review: Some(7),
                target: serde_json::json!({
                    "remote": "origin",
                    "branch": "user/stack--c-1111111",
                    "gitlab_land_authorization": {
                        "mr_number": 7,
                        "project_url": "https://gitlab.example/group/project",
                    },
                    "landed_entry_oid": "2222222222222222222222222222222222222222",
                }),
                expected: serde_json::json!({"oid": "1111111111111111111111111111111111111111"}),
                state: ChangeState::Attempted,
                source_operation_id: "op_1".to_string(),
                owed: true,
            }
        );
        assert_eq!(
            PendingRemoteBranchDeletion::try_from(&change).unwrap(),
            original
        );
    }

    #[test]
    fn deletion_without_authorization_omits_it_and_pending_is_planned() {
        let mut original = deletion(false);
        original.state = RemoteBranchDeletionState::Pending;
        original.landed_review = None;
        original.landed_entry_oid = None;
        let change = RemoteChange::from(&original);
        assert!(change.target.get("gitlab_land_authorization").is_none());
        assert!(change.target.get("landed_entry_oid").is_none());
        assert_eq!(change.state, ChangeState::Planned);
        assert_eq!(change.review, None);
        assert_eq!(
            PendingRemoteBranchDeletion::try_from(&change).unwrap(),
            original
        );
    }

    #[test]
    fn deletion_rejects_a_malformed_landed_entry_oid() {
        let mut change = RemoteChange::from(&deletion(false));
        change.target["landed_entry_oid"] = serde_json::json!(7);
        assert!(PendingRemoteBranchDeletion::try_from(&change)
            .is_err_and(|error| error.to_string().contains("bad landed_entry_oid")));
    }

    #[test]
    fn deletion_id_must_be_its_branch() {
        let mut change = RemoteChange::from(&deletion(false));
        change.id = "user/stack--c-2222222".to_string();
        assert!(PendingRemoteBranchDeletion::try_from(&change)
            .is_err_and(|error| error.to_string().contains("id is not the target branch")));
    }

    #[test]
    fn other_kinds_are_not_deletions() {
        let mut change = RemoteChange::from(&deletion(false));
        change.kind = ChangeKind::LandMaintenance;
        assert!(PendingRemoteBranchDeletion::try_from(&change).is_err());
    }
}
