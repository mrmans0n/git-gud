//! Types for the journal of in-flight remote changes
//! (`Config::pending_remote_changes`).
//!
//! Nothing writes entries yet; each remote change kind migrates onto the
//! journal in its own change. An entry is cleared by the executor on success
//! or forge rejection, by the resolver on `Completed` (or on `NotApplied` for
//! attempt-only entries), or by `gg reconcile --discard-pending`.

use serde::{Deserialize, Serialize};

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
}
