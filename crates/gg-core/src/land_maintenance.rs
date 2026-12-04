//! Land's post-merge retargets and force-pushes as journal entries
//! (`Config::pending_remote_changes`, kind `land_maintenance`).
//!
//! Each retarget and each push after a merged stack entry is its own
//! attempt-only entry (`owed = false`):
//!
//! - id `land:retarget:<stack>:<merged_entry>:<review>`, `target`
//!   `{"step":"retarget","merged_entry","merged_mr","review","base"}`,
//!   `expected` `{"source_branch","previous_base"}`;
//! - id `land:push:<stack>:<merged_entry>:<branch>`, `target`
//!   `{"step":"push","merged_entry","merged_mr","remote":"origin","branch","oid"}`,
//!   `expected` `{"lease"}` (the branch's pre-rebase tip).
//!
//! `review` is the merged review. An entry is cleared by the executor on
//! success, on a forge rejection or when `confirm` blocks; by the resolver on
//! `Completed` or `NotApplied`; or by `gg reconcile --discard-pending`.
//! Local rebases stay in `LandMaintenanceProgress::local_rebases`.

use serde_json::{json, Value};

use crate::config::{Config, LandMaintenanceMutation, LandMaintenanceMutationState};
use crate::error::GgError;
use crate::journal::{ChangeKind, ChangeState, RemoteChange};

const RETARGET: &str = "retarget";
const PUSH: &str = "push";
/// Land's maintenance pushes always go to `origin`.
const REMOTE: &str = "origin";

/// One post-merge remote step of Land.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum MaintenanceStep {
    /// Move `review` from `previous_base` onto `base` after `merged_mr` merged.
    Retarget {
        merged_entry: String,
        merged_mr: u64,
        review: u64,
        base: String,
        source_branch: String,
        previous_base: String,
    },
    /// Force-push the rebased `branch` (`oid`, when known), leased on its
    /// pre-rebase tip `lease`.
    Push {
        merged_entry: String,
        merged_mr: u64,
        branch: String,
        oid: Option<String>,
        lease: Option<String>,
    },
}

impl MaintenanceStep {
    pub(crate) fn merged_mr(&self) -> u64 {
        match self {
            MaintenanceStep::Retarget { merged_mr, .. }
            | MaintenanceStep::Push { merged_mr, .. } => *merged_mr,
        }
    }

    /// The journal id of this step in `stack`.
    pub(crate) fn id(&self, stack: &str) -> String {
        match self {
            MaintenanceStep::Retarget {
                merged_entry,
                review,
                ..
            } => format!("land:{RETARGET}:{stack}:{merged_entry}:{review}"),
            MaintenanceStep::Push {
                merged_entry,
                branch,
                ..
            } => format!("land:{PUSH}:{stack}:{merged_entry}:{branch}"),
        }
    }

    /// The step as `gg reconcile` names it.
    pub(crate) fn describe(&self) -> String {
        match self {
            MaintenanceStep::Retarget { review, .. } => format!("retarget of #{review}"),
            MaintenanceStep::Push { branch, .. } => format!("push of {branch}"),
        }
    }
}

/// `(stack, step, state, operation id)` as a journal entry.
impl From<(&str, &MaintenanceStep, ChangeState, &str)> for RemoteChange {
    fn from(
        (stack, step, state, operation_id): (&str, &MaintenanceStep, ChangeState, &str),
    ) -> Self {
        let (target, expected) = match step {
            MaintenanceStep::Retarget {
                merged_entry,
                merged_mr,
                review,
                base,
                source_branch,
                previous_base,
            } => (
                json!({
                    "step": RETARGET,
                    "merged_entry": merged_entry,
                    "merged_mr": merged_mr,
                    "review": review,
                    "base": base,
                }),
                json!({"source_branch": source_branch, "previous_base": previous_base}),
            ),
            MaintenanceStep::Push {
                merged_entry,
                merged_mr,
                branch,
                oid,
                lease,
            } => (
                json!({
                    "step": PUSH,
                    "merged_entry": merged_entry,
                    "merged_mr": merged_mr,
                    "remote": REMOTE,
                    "branch": branch,
                    "oid": oid,
                }),
                json!({"lease": lease}),
            ),
        };
        RemoteChange {
            id: step.id(stack),
            kind: ChangeKind::LandMaintenance,
            stack: stack.to_string(),
            review: Some(step.merged_mr()),
            target,
            expected,
            state,
            source_operation_id: operation_id.to_string(),
            owed: false,
        }
    }
}

impl TryFrom<&RemoteChange> for MaintenanceStep {
    type Error = GgError;

    fn try_from(change: &RemoteChange) -> Result<Self, Self::Error> {
        let malformed = |what: &str| {
            GgError::Other(format!(
                "journal entry {} is not a Land maintenance step: {what}",
                change.id
            ))
        };
        if change.kind != ChangeKind::LandMaintenance {
            return Err(malformed("wrong kind"));
        }
        let text = |value: &Value, key: &str| {
            value
                .get(key)
                .and_then(Value::as_str)
                .map(str::to_string)
                .ok_or_else(|| malformed(&format!("missing {key}")))
        };
        let number = |value: &Value, key: &str| {
            value
                .get(key)
                .and_then(Value::as_u64)
                .ok_or_else(|| malformed(&format!("missing {key}")))
        };
        let optional = |value: &Value, key: &str| match value.get(key) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(text)) => Ok(Some(text.clone())),
            Some(_) => Err(malformed(&format!("bad {key}"))),
        };
        let target = &change.target;
        let merged_entry = text(target, "merged_entry")?;
        let merged_mr = number(target, "merged_mr")?;
        let step = match text(target, "step")?.as_str() {
            RETARGET => MaintenanceStep::Retarget {
                merged_entry,
                merged_mr,
                review: number(target, "review")?,
                base: text(target, "base")?,
                source_branch: text(&change.expected, "source_branch")?,
                previous_base: text(&change.expected, "previous_base")?,
            },
            PUSH => {
                if text(target, "remote")? != REMOTE {
                    return Err(malformed("remote is not origin"));
                }
                MaintenanceStep::Push {
                    merged_entry,
                    merged_mr,
                    branch: text(target, "branch")?,
                    oid: optional(target, "oid")?,
                    lease: optional(&change.expected, "lease")?,
                }
            }
            _ => return Err(malformed("unknown step")),
        };
        if step.id(&change.stack) != change.id {
            return Err(malformed("id does not name its step"));
        }
        if change.review != Some(merged_mr) {
            return Err(malformed("review is not the merged review"));
        }
        Ok(step)
    }
}

/// The merged entry a `land_maintenance` journal entry belongs to, read from
/// its target even when the rest of the entry is malformed.
pub(crate) fn entry_merged_entry(change: &RemoteChange) -> Option<&str> {
    change.target.get("merged_entry").and_then(Value::as_str)
}

/// The merged review a `land_maintenance` journal entry was recorded after.
pub(crate) fn entry_merged_mr(change: &RemoteChange) -> Option<u64> {
    change
        .target
        .get("merged_mr")
        .and_then(Value::as_u64)
        .or(change.review)
}

/// The journal entries of `stack` recorded after `merged_entry` merged.
pub(crate) fn maintenance_entries<'a>(
    config: &'a Config,
    stack: &'a str,
    merged_entry: &'a str,
) -> impl Iterator<Item = &'a RemoteChange> {
    config.pending_remote_changes.iter().filter(move |change| {
        change.kind == ChangeKind::LandMaintenance
            && change.stack == stack
            && entry_merged_entry(change) == Some(merged_entry)
    })
}

/// Move the v0.10.13 `retargets` and `pushes` of every
/// `LandMaintenanceProgress` into the journal: each `attempted` step becomes
/// an `Attempted` entry and each `completed` one is dropped. A journal entry
/// already holding the same step wins over the legacy one.
///
/// A push's `oid` is its recorded `pushed_oid`, else the local rebase's
/// `rebased_oid`, else null; its lease is the local rebase's `previous_oid`.
/// The resolver still reads the operation record's `land:expected_oid`
/// (through `source_operation_id`) before `oid`, as it did before.
///
/// A retarget whose key is not a review number cannot be expressed as a
/// step and is left where it is; Land never writes one.
// Wired into `Config::load` with the switch of Land's writes (Task 2).
#[allow(dead_code)]
pub(crate) fn translate_legacy_maintenance(config: &mut Config) {
    let mut names = config.stacks.keys().cloned().collect::<Vec<_>>();
    names.sort();
    let mut translated = Vec::new();
    for name in names {
        let stack = config.stacks.get_mut(&name).expect("listed stack");
        let mut merged_entries = stack.land_maintenance.keys().cloned().collect::<Vec<_>>();
        merged_entries.sort();
        for merged_entry in merged_entries {
            let progress = stack
                .land_maintenance
                .get_mut(&merged_entry)
                .expect("listed progress");
            let merged_mr = progress.merged_mr;
            let attempted = |mutation: &LandMaintenanceMutation| {
                mutation.state == LandMaintenanceMutationState::Attempted
            };

            let mut retargets = std::mem::take(&mut progress.retargets)
                .into_iter()
                .collect::<Vec<_>>();
            retargets.sort_by(|(a, _), (b, _)| a.cmp(b));
            for (key, mutation) in retargets {
                if !attempted(&mutation) {
                    continue;
                }
                let Ok(review) = key.parse::<u64>() else {
                    progress.retargets.insert(key, mutation);
                    continue;
                };
                // In memory a retarget keeps its source branch in
                // `pushed_oid` and its previous base in `superseded_by_oid`.
                let step = MaintenanceStep::Retarget {
                    merged_entry: merged_entry.clone(),
                    merged_mr,
                    review,
                    base: mutation.target_base.clone().unwrap_or_default(),
                    source_branch: mutation.pushed_oid.clone().unwrap_or_default(),
                    previous_base: mutation.superseded_by_oid.clone().unwrap_or_default(),
                };
                translated.push(RemoteChange::from((
                    name.as_str(),
                    &step,
                    ChangeState::Attempted,
                    mutation.operation_id.as_str(),
                )));
            }

            let mut pushes = std::mem::take(&mut progress.pushes)
                .into_iter()
                .collect::<Vec<_>>();
            pushes.sort_by(|(a, _), (b, _)| a.cmp(b));
            for (branch, mutation) in pushes {
                if !attempted(&mutation) {
                    continue;
                }
                let rebase = progress.local_rebases.get(&branch);
                let step = MaintenanceStep::Push {
                    merged_entry: merged_entry.clone(),
                    merged_mr,
                    oid: mutation
                        .pushed_oid
                        .clone()
                        .or_else(|| rebase.and_then(|rebase| rebase.rebased_oid.clone())),
                    lease: rebase.map(|rebase| rebase.previous_oid.clone()),
                    branch,
                };
                translated.push(RemoteChange::from((
                    name.as_str(),
                    &step,
                    ChangeState::Attempted,
                    mutation.operation_id.as_str(),
                )));
            }
        }
    }
    for change in translated {
        let journaled = config
            .pending_remote_changes
            .iter()
            .any(|existing| existing.kind == change.kind && existing.id == change.id);
        if !journaled {
            config.pending_remote_changes.push(change);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Config, LandMaintenanceMutationState};
    use crate::journal::{ChangeKind, ChangeState, RemoteChange};

    const PREVIOUS: &str = "1111111111111111111111111111111111111111";
    const REBASED: &str = "2222222222222222222222222222222222222222";

    /// A v0.10.13 config: stack `s`, merged entry `c-1` (review 101).
    fn legacy_config(progress: serde_json::Value) -> Config {
        serde_json::from_value(serde_json::json!({
            "schema_version": 2,
            "defaults": {"base": "main"},
            "stacks": {"s": {
                "mrs": {"c-1": 101, "c-2": 102},
                "land_maintenance": {"c-1": progress}
            }}
        }))
        .unwrap()
    }

    #[test]
    fn legacy_attempted_retarget_becomes_journal_entry() {
        let mut config = legacy_config(serde_json::json!({
            "merged_mr": 101,
            "retargets": {"102": {
                "state": "attempted", "operation_id": "op_r", "target_base": "main",
                "source_branch": "u/s--c-2", "previous_base": "u/s--c-1"
            }},
            "pushes": {"u/s--c-2": {
                "state": "completed", "operation_id": "op_p", "pushed_oid": REBASED
            }}
        }));
        translate_legacy_maintenance(&mut config);

        assert_eq!(
            config.pending_remote_changes,
            vec![RemoteChange {
                id: "land:retarget:s:c-1:102".into(),
                kind: ChangeKind::LandMaintenance,
                stack: "s".into(),
                review: Some(101),
                target: serde_json::json!({
                    "step": "retarget", "merged_entry": "c-1", "merged_mr": 101,
                    "review": 102, "base": "main"
                }),
                expected: serde_json::json!({
                    "source_branch": "u/s--c-2", "previous_base": "u/s--c-1"
                }),
                state: ChangeState::Attempted,
                source_operation_id: "op_r".into(),
                owed: false,
            }]
        );
        let progress = &config.stacks["s"].land_maintenance["c-1"];
        assert_eq!(progress.merged_mr, 101);
        assert!(progress.retargets.is_empty());
        assert!(progress.pushes.is_empty());
        // Translating again changes nothing.
        let before = config.pending_remote_changes.clone();
        translate_legacy_maintenance(&mut config);
        assert_eq!(config.pending_remote_changes, before);
    }

    #[test]
    fn legacy_attempted_push_without_oid_has_null_oid() {
        let attempted_push = serde_json::json!({"u/s--c-2": {
            "state": "attempted", "operation_id": "op_p"
        }});
        let mut config = legacy_config(serde_json::json!({
            "merged_mr": 101, "pushes": attempted_push
        }));
        translate_legacy_maintenance(&mut config);
        assert_eq!(
            config.pending_remote_changes,
            vec![RemoteChange {
                id: "land:push:s:c-1:u/s--c-2".into(),
                kind: ChangeKind::LandMaintenance,
                stack: "s".into(),
                review: Some(101),
                target: serde_json::json!({
                    "step": "push", "merged_entry": "c-1", "merged_mr": 101,
                    "remote": "origin", "branch": "u/s--c-2", "oid": null
                }),
                expected: serde_json::json!({"lease": null}),
                state: ChangeState::Attempted,
                source_operation_id: "op_p".into(),
                owed: false,
            }]
        );
        assert!(config.stacks["s"].land_maintenance["c-1"].pushes.is_empty());

        // The local rebase supplies the pushed commit and the lease. The
        // operation record's `land:expected_oid` stays the resolver's first
        // choice: it is reached through `source_operation_id`.
        let mut config = legacy_config(serde_json::json!({
            "merged_mr": 101, "pushes": attempted_push,
            "local_rebases": {"u/s--c-2": {
                "state": "completed", "operation_id": "op_l", "branch": "u/s--c-2",
                "previous_oid": PREVIOUS, "rebased_oid": REBASED
            }}
        }));
        translate_legacy_maintenance(&mut config);
        let [change] = config.pending_remote_changes.as_slice() else {
            panic!("{:?}", config.pending_remote_changes);
        };
        assert_eq!(change.target["oid"], REBASED);
        assert_eq!(change.expected, serde_json::json!({"lease": PREVIOUS}));
        assert_eq!(
            config.stacks["s"].land_maintenance["c-1"].local_rebases["u/s--c-2"].state,
            LandMaintenanceMutationState::Completed
        );
    }

    #[test]
    fn legacy_completed_steps_are_dropped_and_journal_entries_win() {
        let mut config = legacy_config(serde_json::json!({
            "merged_mr": 101,
            "retargets": {"102": {
                "state": "completed", "operation_id": "op_r", "target_base": "main",
                "source_branch": "u/s--c-2", "previous_base": "u/s--c-1"
            }},
            "pushes": {"u/s--c-2": {"state": "attempted", "operation_id": "op_legacy"}}
        }));
        let journaled = RemoteChange::from((
            "s",
            &MaintenanceStep::Push {
                merged_entry: "c-1".into(),
                merged_mr: 101,
                branch: "u/s--c-2".into(),
                oid: Some(REBASED.into()),
                lease: Some(PREVIOUS.into()),
            },
            ChangeState::Attempted,
            "op_journal",
        ));
        config.pending_remote_changes.push(journaled.clone());
        translate_legacy_maintenance(&mut config);
        assert_eq!(config.pending_remote_changes, vec![journaled]);
        let progress = &config.stacks["s"].land_maintenance["c-1"];
        assert!(progress.retargets.is_empty() && progress.pushes.is_empty());
    }

    fn steps() -> [MaintenanceStep; 3] {
        [
            MaintenanceStep::Retarget {
                merged_entry: "c-1".into(),
                merged_mr: 101,
                review: 102,
                base: "main".into(),
                source_branch: "u/s--c-2".into(),
                previous_base: "u/s--c-1".into(),
            },
            MaintenanceStep::Push {
                merged_entry: "c-1".into(),
                merged_mr: 101,
                branch: "u/s--c-2".into(),
                oid: Some(REBASED.into()),
                lease: Some(PREVIOUS.into()),
            },
            MaintenanceStep::Push {
                merged_entry: "c-1".into(),
                merged_mr: 101,
                branch: "u/s--c-3".into(),
                oid: None,
                lease: None,
            },
        ]
    }

    #[test]
    fn step_round_trips_through_remote_change() {
        for step in steps() {
            for state in [ChangeState::Planned, ChangeState::Attempted] {
                let change = RemoteChange::from(("s", &step, state, "op_1"));
                assert_eq!(change.kind, ChangeKind::LandMaintenance);
                assert_eq!(change.stack, "s");
                assert_eq!(change.review, Some(101));
                assert_eq!(change.state, state);
                assert_eq!(change.source_operation_id, "op_1");
                assert!(!change.owed);
                assert_eq!(MaintenanceStep::try_from(&change).unwrap(), step);
                // The journal entry survives a save and load.
                let reloaded: RemoteChange =
                    serde_json::from_value(serde_json::to_value(&change).unwrap()).unwrap();
                assert_eq!(MaintenanceStep::try_from(&reloaded).unwrap(), step);
            }
        }
        let [retarget, push, _] = steps();
        assert_eq!(
            RemoteChange::from(("s", &retarget, ChangeState::Attempted, "op")).id,
            "land:retarget:s:c-1:102"
        );
        assert_eq!(
            RemoteChange::from(("s", &push, ChangeState::Attempted, "op")).id,
            "land:push:s:c-1:u/s--c-2"
        );
        assert_eq!(retarget.describe(), "retarget of #102");
        assert_eq!(push.describe(), "push of u/s--c-2");
    }

    #[test]
    fn malformed_entries_are_not_steps() {
        let [retarget, push, _] = steps();
        let good = RemoteChange::from(("s", &retarget, ChangeState::Attempted, "op"));
        let mut wrong_kind = good.clone();
        wrong_kind.kind = ChangeKind::RemoteDeletion;
        let mut wrong_id = good.clone();
        wrong_id.id = "land:retarget:s:c-1:999".into();
        let mut wrong_review = good.clone();
        wrong_review.review = Some(7);
        let mut no_base = good.clone();
        no_base.target.as_object_mut().unwrap().remove("base");
        let mut unknown_step = good.clone();
        unknown_step.target["step"] = "rebase".into();
        let mut push_without_branch =
            RemoteChange::from(("s", &push, ChangeState::Attempted, "op"));
        push_without_branch.target["branch"] = serde_json::Value::Null;
        for change in [
            wrong_kind,
            wrong_id,
            wrong_review,
            no_base,
            unknown_step,
            push_without_branch,
        ] {
            assert!(MaintenanceStep::try_from(&change).is_err(), "{change:?}");
        }
    }

    #[test]
    fn maintenance_entries_selects_one_merged_entry_of_one_stack() {
        let [retarget, push, other] = steps();
        let mut config = Config::default();
        let mut other_entry = other;
        if let MaintenanceStep::Push { merged_entry, .. } = &mut other_entry {
            *merged_entry = "c-9".into();
        }
        for (stack, step) in [
            ("s", &retarget),
            ("s", &push),
            ("s", &other_entry),
            ("t", &push),
        ] {
            config.pending_remote_changes.push(RemoteChange::from((
                stack,
                step,
                ChangeState::Attempted,
                "op",
            )));
        }
        let ids = maintenance_entries(&config, "s", "c-1")
            .map(|change| change.id.as_str())
            .collect::<Vec<_>>();
        assert_eq!(ids, ["land:retarget:s:c-1:102", "land:push:s:c-1:u/s--c-2"]);
        assert_eq!(maintenance_entries(&config, "t", "c-9").count(), 0);
    }
}
