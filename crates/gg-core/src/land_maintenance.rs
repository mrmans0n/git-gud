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

use std::cell::RefCell;

use git2::{Oid, Repository};
use serde_json::{json, Value};

use crate::config::{Config, LandMaintenanceMutationState, LegacyLandMaintenanceMutation};
use crate::error::{GgError, Result};
use crate::executor::{Observation, Precheck, RemoteChangeKind};
use crate::git;
use crate::journal::{ChangeKind, ChangeState, RemoteChange};
use crate::operations::RemoteEffect;
use crate::provider::{PrState, Provider};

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

    fn try_from(change: &RemoteChange) -> std::result::Result<Self, Self::Error> {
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
/// step and is dropped; Land never writes one.
///
/// Runs on every load (`Config`'s deserialization), so the legacy maps are
/// empty in any loaded config and never serialized.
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
            let attempted = |mutation: &LegacyLandMaintenanceMutation| {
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

/// A post-merge retarget of a remaining review, as the executor and the
/// resolver see it.
pub(crate) struct RetargetKind<'a> {
    provider: &'a Provider,
    step: MaintenanceStep,
    /// The text of a failed `apply`, for the caller's error.
    failure: RefCell<Option<String>>,
}

impl<'a> RetargetKind<'a> {
    /// `step` must be a [`MaintenanceStep::Retarget`].
    pub(crate) fn new(provider: &'a Provider, step: MaintenanceStep) -> Self {
        Self {
            provider,
            step,
            failure: RefCell::new(None),
        }
    }

    /// `(review, base, source_branch, previous_base)`.
    fn parts(&self) -> (u64, &str, &str, &str) {
        match &self.step {
            MaintenanceStep::Retarget {
                review,
                base,
                source_branch,
                previous_base,
                ..
            } => (*review, base, source_branch, previous_base),
            MaintenanceStep::Push { .. } => unreachable!("RetargetKind holds a retarget"),
        }
    }

    /// "retarget of PR #102 to main", as Land reports it.
    pub(crate) fn what(&self) -> String {
        let (review, base, _, _) = self.parts();
        format!(
            "retarget of {} {}{review} to {base}",
            self.provider.pr_label(),
            self.provider.pr_number_prefix()
        )
    }

    /// The error text of a failed `apply`, if it failed.
    pub(crate) fn failure(&self) -> Option<String> {
        self.failure.borrow().clone()
    }
}

impl RemoteChangeKind for RetargetKind<'_> {
    /// The discovery read and the `previous == base` early return run in the
    /// caller before the entry exists.
    fn precheck(&self, _config: &Config) -> Result<Precheck> {
        Ok(Precheck::Proceed)
    }

    /// Re-read the review after the attempt is saved: refuse when its source,
    /// state or base changed since discovery.
    fn confirm(&self, _config: &Config) -> Result<Precheck> {
        let (review, _, source, previous) = self.parts();
        // A draft is retargeted like any open review; retargeting is not merging.
        let open = |state: &PrState| matches!(state, PrState::Open | PrState::Draft);
        let refusal = match self.provider.get_pr_info(review) {
            Err(_) => Some("lookup-failed"),
            Ok(info) if info.number != review => Some("wrong-review"),
            Ok(info) if info.head_branch.as_deref() != Some(source) => Some("wrong-source"),
            Ok(info) if !open(&info.state) => Some("invalid-state"),
            Ok(info) if info.base_branch.as_deref() != Some(previous) => {
                Some(if info.base_branch.is_some() {
                    "third-base"
                } else {
                    "missing-base"
                })
            }
            Ok(_) => None,
        };
        Ok(match refusal {
            Some(reason) => Precheck::Block(format!("Refusing {}: {reason}", self.what())),
            None => Precheck::Proceed,
        })
    }

    fn apply(&self) -> Result<()> {
        let (review, base, _, _) = self.parts();
        self.provider
            .update_pr_base(review, base)
            .inspect_err(|error| *self.failure.borrow_mut() = Some(error.to_string()))
    }

    /// The forge base equals the target: applied. Anything else, including
    /// a third base, is absent (Land retargets again from what it reads).
    fn observe(&self) -> Observation {
        let (review, base, _, _) = self.parts();
        match crate::recovery::read_review(self.provider, review) {
            Err(reason) => Observation::Unknown(reason),
            Ok(info) if info.base_branch.as_deref() == Some(base) => Observation::Applied,
            Ok(_) => Observation::Absent,
        }
    }

    fn effect(&self) -> RemoteEffect {
        let (review, base, _, _) = self.parts();
        RemoteEffect::PrBaseUpdated {
            number: review,
            base: base.to_string(),
        }
    }
}

/// A post-merge force-push of a rebased branch to `origin`, leased on its
/// pre-rebase tip, as the executor and the resolver see it.
pub(crate) struct PushKind<'a> {
    repo: &'a Repository,
    step: MaintenanceStep,
    /// The text of a failed `apply`, for the caller's error.
    failure: RefCell<Option<String>>,
}

impl<'a> PushKind<'a> {
    /// `step` must be a [`MaintenanceStep::Push`].
    pub(crate) fn new(repo: &'a Repository, step: MaintenanceStep) -> Self {
        Self {
            repo,
            step,
            failure: RefCell::new(None),
        }
    }

    /// `(branch, oid, lease)`.
    fn parts(&self) -> (&str, Option<&str>, Option<&str>) {
        match &self.step {
            MaintenanceStep::Push {
                branch, oid, lease, ..
            } => (branch, oid.as_deref(), lease.as_deref()),
            MaintenanceStep::Retarget { .. } => unreachable!("PushKind holds a push"),
        }
    }

    /// The error text of a failed `apply`, if it failed.
    pub(crate) fn failure(&self) -> Option<String> {
        self.failure.borrow().clone()
    }
}

impl RemoteChangeKind for PushKind<'_> {
    /// The live checks run in the caller before the entry exists.
    fn precheck(&self, _config: &Config) -> Result<Precheck> {
        Ok(Precheck::Proceed)
    }

    fn apply(&self) -> Result<()> {
        let (branch, oid, lease) = self.parts();
        let result = (|| {
            let (Some(oid), Some(lease)) = (oid, lease) else {
                return Err(GgError::Other(format!(
                    "push of {branch} has no recorded commit or lease"
                )));
            };
            #[cfg(test)]
            crate::commands::land::LAND_PUSH_DISPATCHES
                .with(|dispatches| dispatches.set(dispatches.get() + 1));
            git::force_push_at_lease_classified(
                self.repo,
                REMOTE,
                branch,
                Oid::from_str(oid)?,
                Oid::from_str(lease)?,
            )
        })();
        result.inspect_err(|error| *self.failure.borrow_mut() = Some(error.to_string()))
    }

    /// The remote holds the pushed commit: applied. Anything else (the lease,
    /// another commit, no branch, or no recorded commit) is absent: Land
    /// pushes again, leased on the pre-rebase tip.
    fn observe(&self) -> Observation {
        let (branch, oid, _) = self.parts();
        match git::get_live_remote_branch_oid(self.repo, REMOTE, branch) {
            Err(error) => {
                Observation::Unknown(format!("{REMOTE}/{branch} could not be read ({error})"))
            }
            Ok(Some(live)) if Some(live.to_string().as_str()) == oid => Observation::Applied,
            Ok(_) => Observation::Absent,
        }
    }

    fn effect(&self) -> RemoteEffect {
        let (branch, _, _) = self.parts();
        RemoteEffect::Pushed {
            remote: REMOTE.to_string(),
            branch: branch.to_string(),
            force: true,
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
        // Loading translates; put the journal entry back next to the legacy
        // push as a config holding both would load.
        config.pending_remote_changes = vec![journaled.clone()];
        config.stacks.get_mut("s").unwrap().land_maintenance.insert(
            "c-1".into(),
            serde_json::from_value(serde_json::json!({
                "merged_mr": 101,
                "pushes": {"u/s--c-2": {"state": "attempted", "operation_id": "op_legacy"}}
            }))
            .unwrap(),
        );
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

    // -- RetargetKind and PushKind -------------------------------------------

    use crate::executor::{Observation, Precheck, RemoteChangeKind};
    use crate::provider::Provider;

    /// A `gh` on `PATH` whose `pr view` prints the JSON in its state file, or
    /// fails like a dropped connection when that file is absent.
    #[cfg(unix)]
    struct ViewFake {
        _lock: std::sync::MutexGuard<'static, ()>,
        dir: tempfile::TempDir,
        old_path: Option<std::ffi::OsString>,
    }

    #[cfg(unix)]
    impl ViewFake {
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
                    "#!/bin/sh\nif [ \"$1 $2\" = \"pr view\" ] && [ -f '{state}' ]; then cat '{state}'; exit 0; fi\necho 'error connecting to api.github.com' >&2\nexit 1\n",
                    state = dir.path().join("pr.json").display()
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

        /// Answer reads with review `number` at `source` -> `base`, `state`.
        fn set(&self, number: u64, source: &str, state: &str, base: Option<&str>) {
            std::fs::write(
                self.dir.path().join("pr.json"),
                serde_json::json!({
                    "number": number, "title": "downstream", "state": state,
                    "url": "https://example.test/102", "headRefName": source,
                    "headRefOid": REBASED, "baseRefName": base, "mergeCommit": null,
                    "isDraft": false, "mergeable": "MERGEABLE",
                    "mergeStateStatus": "CLEAN", "autoMergeRequest": null,
                    "reviews": [], "reviewDecision": "APPROVED"
                })
                .to_string(),
            )
            .unwrap();
        }

        fn unreachable(&self) {
            let _ = std::fs::remove_file(self.dir.path().join("pr.json"));
        }
    }

    #[cfg(unix)]
    impl Drop for ViewFake {
        fn drop(&mut self) {
            unsafe {
                match self.old_path.take() {
                    Some(path) => std::env::set_var("PATH", path),
                    None => std::env::remove_var("PATH"),
                }
            }
        }
    }

    fn retarget_kind(provider: &Provider) -> RetargetKind<'_> {
        let [retarget, _, _] = steps();
        RetargetKind::new(provider, retarget)
    }

    #[cfg(unix)]
    #[test]
    fn retarget_observe() {
        let fake = ViewFake::new();
        let provider = Provider::GitHub;
        let kind = retarget_kind(&provider);
        fake.set(102, "u/s--c-2", "OPEN", Some("main"));
        assert_eq!(kind.observe(), Observation::Applied);
        fake.set(102, "u/s--c-2", "OPEN", Some("u/s--c-1"));
        assert_eq!(kind.observe(), Observation::Absent);
        fake.set(102, "u/s--c-2", "OPEN", Some("release"));
        assert_eq!(kind.observe(), Observation::Absent);
        fake.unreachable();
        assert!(
            matches!(kind.observe(), Observation::Unknown(reason) if reason.starts_with("PR #102 could not be read (")),
        );
        assert_eq!(
            kind.effect(),
            crate::operations::RemoteEffect::PrBaseUpdated {
                number: 102,
                base: "main".into()
            }
        );
    }

    #[cfg(unix)]
    #[test]
    fn retarget_confirm_refusals() {
        let fake = ViewFake::new();
        let provider = Provider::GitHub;
        let kind = retarget_kind(&provider);
        let config = Config::default();
        assert_eq!(kind.precheck(&config).unwrap(), Precheck::Proceed);
        fake.set(102, "u/s--c-2", "OPEN", Some("u/s--c-1"));
        assert_eq!(kind.confirm(&config).unwrap(), Precheck::Proceed);
        let cases: [(&str, &dyn Fn()); 6] = [
            ("lookup-failed", &|| fake.unreachable()),
            ("wrong-review", &|| {
                fake.set(103, "u/s--c-2", "OPEN", Some("u/s--c-1"))
            }),
            ("wrong-source", &|| {
                fake.set(102, "u/t--c-9", "OPEN", Some("u/s--c-1"))
            }),
            ("invalid-state", &|| {
                fake.set(102, "u/s--c-2", "CLOSED", Some("u/s--c-1"))
            }),
            ("third-base", &|| {
                fake.set(102, "u/s--c-2", "OPEN", Some("release"))
            }),
            ("missing-base", &|| fake.set(102, "u/s--c-2", "OPEN", None)),
        ];
        for (reason, arrange) in cases {
            arrange();
            assert_eq!(
                kind.confirm(&config).unwrap(),
                Precheck::Block(format!("Refusing retarget of PR #102 to main: {reason}")),
                "{reason}"
            );
        }
    }

    /// A work tree whose `origin` holds `u/s--c-2` at the returned commit,
    /// plus a second commit that is not on the remote.
    fn push_repo() -> (tempfile::TempDir, git2::Repository, String, String) {
        let temp = tempfile::tempdir().unwrap();
        let repo = git2::Repository::init(temp.path().join("work")).unwrap();
        let remote = temp.path().join("remote.git");
        git2::Repository::init_bare(&remote).unwrap();
        repo.remote("origin", remote.to_str().unwrap()).unwrap();
        let sig = git2::Signature::now("Test", "test@example.com").unwrap();
        let tree = repo
            .find_tree(repo.treebuilder(None).unwrap().write().unwrap())
            .unwrap();
        let first = repo.commit(None, &sig, &sig, "first", &tree, &[]).unwrap();
        let second = repo.commit(None, &sig, &sig, "second", &tree, &[]).unwrap();
        let status = std::process::Command::new("git")
            .arg("-C")
            .arg(repo.workdir().unwrap())
            .args([
                "push",
                "-q",
                "origin",
                &format!("{first}:refs/heads/u/s--c-2"),
            ])
            .status()
            .unwrap();
        assert!(status.success());
        drop(tree);
        (temp, repo, first.to_string(), second.to_string())
    }

    fn push_step(oid: Option<&str>, lease: Option<&str>) -> MaintenanceStep {
        MaintenanceStep::Push {
            merged_entry: "c-1".into(),
            merged_mr: 101,
            branch: "u/s--c-2".into(),
            oid: oid.map(str::to_string),
            lease: lease.map(str::to_string),
        }
    }

    #[test]
    fn push_observe() {
        let (_temp, repo, live, other) = push_repo();
        let observe = |oid: Option<&str>, lease: Option<&str>| {
            PushKind::new(&repo, push_step(oid, lease)).observe()
        };
        // The remote holds the pushed commit.
        assert_eq!(observe(Some(&live), Some(&other)), Observation::Applied);
        // The remote still holds the lease: the push did not happen.
        assert_eq!(observe(Some(&other), Some(&live)), Observation::Absent);
        // Nothing says what was pushed.
        assert_eq!(observe(None, Some(&live)), Observation::Absent);
        let kind = PushKind::new(&repo, push_step(Some(&live), None));
        assert_eq!(
            kind.effect(),
            crate::operations::RemoteEffect::Pushed {
                remote: "origin".into(),
                branch: "u/s--c-2".into(),
                force: true
            }
        );
        repo.remote_set_url("origin", "/nonexistent/remote.git")
            .unwrap();
        assert!(
            matches!(observe(Some(&live), None), Observation::Unknown(reason) if reason.starts_with("origin/u/s--c-2 could not be read (")),
        );
    }

    #[test]
    fn push_apply_is_leased_and_a_lease_refusal_is_a_rejection() {
        let (_temp, repo, live, other) = push_repo();
        // Leased on a commit the remote does not hold: refused, nothing sent.
        let refused = PushKind::new(&repo, push_step(Some(&other), Some(&other)));
        let error = refused.apply().unwrap_err();
        assert!(crate::provider_error::is_not_applied(&error), "{error:?}");
        assert!(error.to_string().contains("stale info"), "{error}");
        assert_eq!(refused.observe(), Observation::Absent);
        // Leased on the remote's tip: the rebased commit replaces it.
        let pushed = PushKind::new(&repo, push_step(Some(&other), Some(&live)));
        pushed.apply().unwrap();
        assert_eq!(pushed.observe(), Observation::Applied);
    }
}
