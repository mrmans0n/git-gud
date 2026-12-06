//! One resolver for the attempt markers a command leaves behind.
//!
//! A marker records that gg sent (or was about to send) a mutation whose
//! outcome it did not see. Instead of demanding that local refs, stack shape
//! and forge state still equal the snapshot taken when the marker was
//! written, the resolver asks the forge (and, for local rebases, the branch
//! itself) what actually happened:
//!
//! - **Completed**: the effect is visible. Bookkeeping is finished and the
//!   marker is retired.
//! - **NotApplied**: the effect is absent or moot. The marker is removed, so
//!   the next run starts clean (and redoes the step when it still applies).
//! - **Undetermined**: the forge could not be read, or its answer is
//!   genuinely ambiguous. The marker is kept.
//!
//! Identity is the review number, plus the forge head SHA when the marker
//! recorded one. Local branch tips and stack membership are not compared.
//!
//! The resolver changes `config` in memory only; the caller saves it once.
//! Operation records cited by a marker are settled best effort: a missing or
//! foreign record never blocks a resolution the forge already settled.

use git2::Repository;

use crate::config::{
    Config, DirectMergeAttempt, GitLabLandingAttempt, LandMaintenanceMutationState,
    LandMaintenanceProgress, PendingRemoteBranchDeletion, ReplacedReview, ReplacementFollowup,
    ReplacementFollowupPhase, ReviewCreationIntent, StackConfig,
};
use crate::error::{GgError, Result};
use crate::journal::ChangeKind;
use crate::operations::{OperationRecord, OperationStatus, OperationStore, RemoteEffect};
use crate::provider::{PrInfo, PrState, Provider};

/// What the forge says about one pending marker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Resolution {
    /// The effect is visible; bookkeeping was finished.
    Completed,
    /// The effect is absent. A marker that only records an attempt is
    /// removed. A marker that also carries work still owed (a replaced-review
    /// follow-up, a remote deletion) is kept in its retryable state, so the
    /// owning command redoes the step.
    NotApplied,
    /// The outcome could not be told; the marker was kept.
    Undetermined(String),
}

/// The kind of persisted marker.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MarkerKind {
    /// A review create whose response was lost (journal `review_creation`;
    /// before the journal, `review_creation_intents`).
    ReviewCreation,
    /// A direct merge request (journal `direct_merge`; before the journal,
    /// `direct_merge_attempt`).
    DirectMerge,
    /// A GitLab squash update, pipeline creation or auto-merge queue
    /// (journal `gitlab_landing`; before the journal, `gitlab_landing_attempt`).
    GitLabLanding,
    /// A merge-train queue or requeue (journal `gitlab_train_queue`; before
    /// the journal, `gitlab_merge_train_queue_attempt`).
    GitLabTrainQueue,
    /// Comment on and close a replaced review (journal `replacement_followup`;
    /// before the journal, `replacement_followups`).
    ReplacementFollowup,
    /// `land_maintenance` with an `attempted` step.
    LandMaintenance,
    /// A remote branch deletion in the journal (repository-wide; `stack` is
    /// empty). Before the journal, `pending_remote_branch_deletions`.
    RemoteDeletion,
}

impl MarkerKind {
    /// The stable machine name used in JSON output.
    pub fn name(self) -> &'static str {
        match self {
            MarkerKind::ReviewCreation => "review_creation",
            MarkerKind::DirectMerge => "direct_merge",
            MarkerKind::GitLabLanding => "gitlab_landing",
            MarkerKind::GitLabTrainQueue => "gitlab_train_queue",
            MarkerKind::ReplacementFollowup => "replacement_followup",
            MarkerKind::LandMaintenance => "land_maintenance",
            MarkerKind::RemoteDeletion => "remote_deletion",
        }
    }

    /// A human-readable name for the kind.
    pub fn label(self) -> &'static str {
        match self {
            MarkerKind::ReviewCreation => "review creation",
            MarkerKind::DirectMerge => "direct merge",
            MarkerKind::GitLabLanding => "GitLab landing request",
            MarkerKind::GitLabTrainQueue => "merge-train queue",
            MarkerKind::ReplacementFollowup => "replaced-review follow-up",
            MarkerKind::LandMaintenance => "post-merge maintenance",
            MarkerKind::RemoteDeletion => "remote branch deletion",
        }
    }
}

/// One leftover marker, as listed from the config.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingMarker {
    /// Owning stack; empty for repository-wide markers.
    pub stack: String,
    pub kind: MarkerKind,
    /// The marker's key inside its stack: the operation id for single-slot
    /// markers, the entry GG-ID for per-entry markers, the branch for
    /// remote deletions.
    pub key: String,
    /// The review the marker is about, when it names one.
    pub review: Option<u64>,
    /// One human-readable line describing the marker.
    pub summary: String,
}

/// `gitlab_landing` entry actions. A `pipeline_start` or `squash_disable`
/// attempt is pending only while `attempted`; once `completed` it is a
/// hand-off that Land resumes itself.
const QUEUE_AUTO_MERGE: &str = "queue_auto_merge";
const PIPELINE_START: &str = "pipeline_start";
const SQUASH_DISABLE: &str = "squash_disable";

fn landing_attempt_pending(attempt: &crate::config::GitLabLandingAttempt) -> bool {
    attempt.action == QUEUE_AUTO_MERGE
        || ([PIPELINE_START, SQUASH_DISABLE].contains(&attempt.action.as_str())
            && attempt.state == crate::config::GitLabLandingAttemptState::Attempted)
}

/// List every leftover marker in `config`, stacks in name order.
pub fn list_markers(config: &Config) -> Vec<PendingMarker> {
    // A stack's journal entries (maintenance steps, review creations,
    // replaced-review follow-ups, direct merges and GitLab landing requests)
    // may outlive its config entry.
    let mut names = config
        .stacks
        .keys()
        .chain(
            config
                .pending_remote_changes
                .iter()
                .filter(|change| {
                    matches!(
                        change.kind,
                        ChangeKind::LandMaintenance
                            | ChangeKind::ReviewCreation
                            | ChangeKind::ReplacementFollowup
                            | ChangeKind::DirectMerge
                            | ChangeKind::GitLabLanding
                            | ChangeKind::GitLabTrainQueue
                    )
                })
                .map(|change| &change.stack),
        )
        .collect::<Vec<_>>();
    names.sort();
    names.dedup();
    let no_stack = StackConfig::default();
    let mut markers = Vec::new();
    for name in names {
        let stack = config.stacks.get(name).unwrap_or(&no_stack);
        markers.extend(stack_markers(name, stack, config));
    }
    // Journal order. A malformed entry is listed too (it resolves as
    // undetermined) so `--discard-pending` can remove it.
    for change in config
        .pending_remote_changes
        .iter()
        .filter(|change| change.kind == crate::journal::ChangeKind::RemoteDeletion)
    {
        let marker = match PendingRemoteBranchDeletion::try_from(change) {
            Ok(deletion) => PendingMarker {
                stack: String::new(),
                kind: MarkerKind::RemoteDeletion,
                key: deletion.branch.clone(),
                review: deletion.landed_review.or_else(|| {
                    deletion
                        .gitlab_land_authorization
                        .as_ref()
                        .map(|authorization| authorization.mr_number)
                }),
                summary: format!(
                    "deletion of {}/{} at {}",
                    deletion.remote, deletion.branch, deletion.expected_oid
                ),
            },
            Err(_) => PendingMarker {
                stack: String::new(),
                kind: MarkerKind::RemoteDeletion,
                key: change.id.clone(),
                review: change.review,
                summary: format!("unreadable deletion of {}", change.id),
            },
        };
        markers.push(marker);
    }
    markers
}

fn stack_markers(name: &str, stack: &StackConfig, config: &Config) -> Vec<PendingMarker> {
    let marker =
        |kind: MarkerKind, key: &str, review: Option<u64>, summary: String| PendingMarker {
            stack: name.to_string(),
            kind,
            key: key.to_string(),
            review,
            summary,
        };
    let mut markers = Vec::new();
    // A malformed entry is listed too (it resolves as undetermined) so
    // `--discard-pending` can remove it.
    let mut intents = review_entries(config, ChangeKind::ReviewCreation, name)
        .map(|change| {
            let summary = match ReviewCreationIntent::try_from(change) {
                Ok(intent) => format!(
                    "review creation for {} into {}",
                    intent.source_branch, intent.target_branch
                ),
                Err(_) => format!("unreadable review creation {}", change.id),
            };
            (crate::review_creation::marker_key(change), summary)
        })
        .collect::<Vec<_>>();
    intents.sort_by_key(|(key, _)| *key);
    for (key, summary) in intents {
        markers.push(marker(MarkerKind::ReviewCreation, key, None, summary));
    }
    for change in review_entries(config, ChangeKind::DirectMerge, name) {
        let (review, summary) = match DirectMergeAttempt::try_from(change) {
            Ok(attempt) => (
                Some(attempt.number),
                format!(
                    "direct merge of #{} at {}",
                    attempt.number,
                    short(&attempt.head_sha)
                ),
            ),
            Err(_) => (
                change.review,
                format!("unreadable direct merge {}", change.id),
            ),
        };
        markers.push(marker(
            MarkerKind::DirectMerge,
            direct_merge_marker_key(change),
            review,
            summary,
        ));
    }
    for change in review_entries(config, ChangeKind::GitLabLanding, name) {
        match GitLabLandingAttempt::try_from(change) {
            Ok(attempt) if landing_attempt_pending(&attempt) => {
                let what = match attempt.action.as_str() {
                    PIPELINE_START => "pipeline creation",
                    SQUASH_DISABLE => "squash update",
                    _ => "auto-merge queue",
                };
                markers.push(marker(
                    MarkerKind::GitLabLanding,
                    &attempt.operation_id,
                    Some(attempt.mr_number),
                    format!("{what} of !{}", attempt.mr_number),
                ));
            }
            // A completed hand-off: Land resumes it.
            Ok(_) => {}
            Err(_) => markers.push(marker(
                MarkerKind::GitLabLanding,
                crate::gitlab_landing::marker_key(change),
                change.review,
                format!("unreadable GitLab landing request {}", change.id),
            )),
        }
    }
    for change in review_entries(config, ChangeKind::GitLabTrainQueue, name) {
        markers.push(match GitLabLandingAttempt::try_from(change) {
            Ok(attempt) => marker(
                MarkerKind::GitLabTrainQueue,
                &attempt.operation_id,
                Some(attempt.mr_number),
                format!("merge-train queue of !{}", attempt.mr_number),
            ),
            Err(_) => marker(
                MarkerKind::GitLabTrainQueue,
                crate::gitlab_landing::marker_key(change),
                change.review,
                format!("unreadable merge-train queue {}", change.id),
            ),
        });
    }
    let mut followups = review_entries(config, ChangeKind::ReplacementFollowup, name)
        .map(|change| {
            let (review, summary) = match ReplacementFollowup::try_from(change) {
                Ok(followup) => (
                    Some(followup.old.number),
                    format!(
                        "follow-up on replaced review #{} (replaced by #{})",
                        followup.old.number, followup.replacement_number
                    ),
                ),
                Err(_) => (
                    change.review,
                    format!("unreadable replaced-review follow-up {}", change.id),
                ),
            };
            (crate::review_creation::marker_key(change), review, summary)
        })
        .collect::<Vec<_>>();
    followups.sort_by_key(|(key, _, _)| *key);
    for (key, review, summary) in followups {
        markers.push(marker(
            MarkerKind::ReplacementFollowup,
            key,
            review,
            summary,
        ));
    }
    markers.extend(maintenance_markers(name, stack, config));
    markers
}

/// The journal entries of `kind` owned by `stack`.
fn review_entries<'a>(
    config: &'a Config,
    kind: ChangeKind,
    stack: &'a str,
) -> impl Iterator<Item = &'a crate::journal::RemoteChange> {
    config
        .pending_remote_changes
        .iter()
        .filter(move |change| change.kind == kind && change.stack == stack)
}

/// The journal entry of `kind` a review-creation or follow-up marker lists.
fn review_entry<'a>(
    config: &'a Config,
    kind: ChangeKind,
    marker: &PendingMarker,
) -> Option<&'a crate::journal::RemoteChange> {
    config.pending_remote_changes.iter().find(|change| {
        crate::review_creation::is_review_entry_of(change, kind, &marker.stack, &marker.key)
    })
}

/// Drop the journal entries of `kind` a review-creation or follow-up marker
/// lists. Returns whether anything was removed.
fn remove_review_entries(config: &mut Config, kind: ChangeKind, marker: &PendingMarker) -> bool {
    let before = config.pending_remote_changes.len();
    config.pending_remote_changes.retain(|change| {
        !crate::review_creation::is_review_entry_of(change, kind, &marker.stack, &marker.key)
    });
    config.pending_remote_changes.len() != before
}

/// One `land_maintenance` marker per merged entry with pending work: its
/// steps live in the journal (and, before translation, in the legacy
/// `retargets`/`pushes`), its local rebases in `land_maintenance`.
fn maintenance_markers(name: &str, stack: &StackConfig, config: &Config) -> Vec<PendingMarker> {
    let journal = config.pending_remote_changes.iter().filter(|change| {
        change.kind == crate::journal::ChangeKind::LandMaintenance && change.stack == name
    });
    let mut merged_entries = stack
        .land_maintenance
        .keys()
        .map(String::as_str)
        .chain(journal.map(maintenance_marker_key))
        .collect::<Vec<_>>();
    merged_entries.sort();
    merged_entries.dedup();
    let mut markers = Vec::new();
    for key in merged_entries {
        let progress = stack.land_maintenance.get(key);
        let entries = config
            .pending_remote_changes
            .iter()
            .filter(|change| is_maintenance_entry_of(change, name, key))
            .collect::<Vec<_>>();
        let mut steps = entries
            .iter()
            .map(
                |change| match crate::land_maintenance::MaintenanceStep::try_from(*change) {
                    Ok(step) => step.describe(),
                    Err(_) => format!("unreadable step {}", change.id),
                },
            )
            .chain(progress.map(attempted_steps).unwrap_or_default())
            .collect::<Vec<_>>();
        steps.sort();
        // Deliberate: an in-memory config may still hold a v0.10.13 step in
        // `retargets`/`pushes` next to its journal entry (loading moves
        // them), and the step is listed once.
        steps.dedup();
        let finished = maintenance_finished(stack, key);
        let listed = !steps.is_empty()
            || progress.is_some_and(|progress| !progress.local_rebases.is_empty() || finished);
        if !listed {
            continue;
        }
        let merged_mr = progress.map(|progress| progress.merged_mr).or_else(|| {
            entries
                .iter()
                .find_map(|change| crate::land_maintenance::entry_merged_mr(change))
        });
        let after = merged_mr
            .map(|number| format!(" after #{number}"))
            .unwrap_or_default();
        markers.push(PendingMarker {
            stack: name.to_string(),
            kind: MarkerKind::LandMaintenance,
            key: key.to_string(),
            review: merged_mr,
            summary: if steps.is_empty() && finished {
                format!("finished post-merge maintenance{after}")
            } else if steps.is_empty() {
                format!("post-merge maintenance{after} (completed local rebases)")
            } else {
                format!("post-merge maintenance{after} ({})", steps.join(", "))
            },
        });
    }
    markers
}

/// The merged entry a maintenance journal entry is listed under; the entry's
/// own id when its target does not name one, so it can still be discarded.
fn maintenance_marker_key(change: &crate::journal::RemoteChange) -> &str {
    crate::land_maintenance::entry_merged_entry(change).unwrap_or(&change.id)
}

fn is_maintenance_entry_of(
    change: &crate::journal::RemoteChange,
    stack: &str,
    merged_entry: &str,
) -> bool {
    change.kind == crate::journal::ChangeKind::LandMaintenance
        && change.stack == stack
        && maintenance_marker_key(change) == merged_entry
}

/// Progress whose merged entry is no longer mapped is history: Land retires
/// the mapping and the progress together once the entry is complete.
fn maintenance_finished(stack: &StackConfig, merged_entry: &str) -> bool {
    !stack.mrs.contains_key(merged_entry)
}

fn has_attempted_step(progress: &LandMaintenanceProgress) -> bool {
    !attempted_steps(progress).is_empty()
}

fn attempted_steps(progress: &LandMaintenanceProgress) -> Vec<String> {
    let attempted = LandMaintenanceMutationState::Attempted;
    let mut steps = Vec::new();
    for (review, mutation) in &progress.retargets {
        if mutation.state == attempted {
            steps.push(format!("retarget of #{review}"));
        }
    }
    for (branch, mutation) in &progress.pushes {
        if mutation.state == attempted {
            steps.push(format!("push of {branch}"));
        }
    }
    for (branch, rebase) in &progress.local_rebases {
        if rebase.state == attempted {
            steps.push(format!("local rebase of {branch}"));
        }
    }
    steps.sort();
    steps
}

fn short(sha: &str) -> &str {
    &sha[..sha.len().min(7)]
}

/// Resolve one marker from provider and repository state.
///
/// On `Completed` the bookkeeping is finished and the marker removed; on
/// `NotApplied` the marker is removed; on `Undetermined` it is kept. Only
/// `config` in memory changes: the caller saves it once.
pub fn resolve(
    repo: &Repository,
    config: &mut Config,
    provider: &Provider,
    marker: &PendingMarker,
) -> Result<Resolution> {
    match marker.kind {
        MarkerKind::DirectMerge => {
            resolve_direct_merge_entry(repo, config, provider, &marker.stack, &marker.key)
        }
        MarkerKind::GitLabTrainQueue => resolve_gitlab_queue_entry(
            repo,
            config,
            provider,
            ChangeKind::GitLabTrainQueue,
            &marker.stack,
            &marker.key,
        ),
        MarkerKind::GitLabLanding => {
            let auto_merge = config.pending_remote_changes.iter().any(|change| {
                is_gitlab_queue_entry_of(
                    change,
                    ChangeKind::GitLabLanding,
                    &marker.stack,
                    &marker.key,
                )
            });
            if auto_merge {
                resolve_gitlab_queue_entry(
                    repo,
                    config,
                    provider,
                    ChangeKind::GitLabLanding,
                    &marker.stack,
                    &marker.key,
                )
            } else {
                resolve_gitlab_handoff_entry(repo, config, &marker.stack, &marker.key)
            }
        }
        MarkerKind::LandMaintenance => resolve_land_maintenance(repo, config, provider, marker),
        MarkerKind::ReviewCreation => {
            resolve_review_creation(repo, config, provider, marker).map(|o| o.resolution)
        }
        MarkerKind::ReplacementFollowup => {
            resolve_replacement_followup(repo, config, provider, marker).map(|o| o.resolution)
        }
        MarkerKind::RemoteDeletion => Ok(resolve_remote_deletion(repo, config, marker)),
    }
}

/// Resolve every marker owned by `stack`, in `list_markers` order.
pub fn resolve_stack(
    repo: &Repository,
    config: &mut Config,
    provider: &Provider,
    stack: &str,
) -> Result<Vec<(PendingMarker, Resolution)>> {
    resolve_kinds(repo, config, provider, stack, &[])
}

/// Resolve the markers of `stack` whose kind is in `kinds` (all kinds when
/// `kinds` is empty).
pub fn resolve_kinds(
    repo: &Repository,
    config: &mut Config,
    provider: &Provider,
    stack: &str,
    kinds: &[MarkerKind],
) -> Result<Vec<(PendingMarker, Resolution)>> {
    let markers = list_markers(config)
        .into_iter()
        .filter(|marker| marker.stack == stack)
        .filter(|marker| kinds.is_empty() || kinds.contains(&marker.kind))
        .collect::<Vec<_>>();
    let mut resolved = Vec::with_capacity(markers.len());
    for marker in markers {
        let resolution = resolve(repo, config, provider, &marker)?;
        resolved.push((marker, resolution));
    }
    Ok(resolved)
}

/// The error for markers left `Undetermined`: it lists each one and names the
/// way out.
pub fn undetermined_error(stack: &str, items: &[(PendingMarker, String)]) -> GgError {
    let mut message = format!(
        "stack '{stack}' has {} pending marker{} whose outcome could not be determined:",
        items.len(),
        if items.len() == 1 { "" } else { "s" }
    );
    for (marker, reason) in items {
        message.push_str(&format!(
            "\n  - {} ({}): {reason}",
            marker.summary,
            marker.kind.label()
        ));
    }
    message.push_str(
        "\nRun `gg reconcile --dry-run` to inspect, or `gg reconcile --discard-pending` to abandon them.",
    );
    GgError::RemoteMutationUncertain(message)
}

/// Collect the `Undetermined` results of a resolution pass.
pub fn undetermined(resolved: &[(PendingMarker, Resolution)]) -> Vec<(PendingMarker, String)> {
    resolved
        .iter()
        .filter_map(|(marker, resolution)| match resolution {
            Resolution::Undetermined(reason) => Some((marker.clone(), reason.clone())),
            _ => None,
        })
        .collect()
}

fn stack_config<'a>(config: &'a mut Config, marker: &PendingMarker) -> Option<&'a mut StackConfig> {
    config.stacks.get_mut(&marker.stack)
}

pub(crate) fn read_review(provider: &Provider, number: u64) -> std::result::Result<PrInfo, String> {
    let info = provider.get_pr_info(number).map_err(|error| {
        format!(
            "{} {}{number} could not be read ({error})",
            provider.pr_label(),
            provider.pr_number_prefix()
        )
    })?;
    if info.number != number {
        return Err(format!(
            "the provider answered for {}{} instead of {}{number}",
            provider.pr_number_prefix(),
            info.number,
            provider.pr_number_prefix()
        ));
    }
    Ok(info)
}

/// True when the forge head equals the recorded head, or when the marker
/// recorded none (a v0.10.11 marker without the optional field).
pub(crate) fn head_matches(info: &PrInfo, recorded: Option<&str>) -> bool {
    match recorded {
        Some(recorded) => info.head_sha.as_deref() == Some(recorded),
        None => true,
    }
}

/// Whether `change` is the direct-merge entry a marker of `stack` keyed `key`
/// lists: by its journal id, or (an entry whose id does not name its stack and
/// operation) by that id itself.
fn is_direct_merge_entry_of(change: &crate::journal::RemoteChange, stack: &str, key: &str) -> bool {
    change.kind == ChangeKind::DirectMerge
        && change.stack == stack
        && (change.id == crate::direct_merge::merge_id(stack, key) || change.id == key)
}

/// The reconcile key of a direct-merge entry: the operation that sent the
/// merge, or the entry's id when that id does not name its stack and
/// operation.
fn direct_merge_marker_key(change: &crate::journal::RemoteChange) -> &str {
    if change.id == crate::direct_merge::merge_id(&change.stack, &change.source_operation_id) {
        &change.source_operation_id
    } else {
        &change.id
    }
}

/// Resolve the direct merge `stack` attempted in operation `key`.
///
/// The cited record answers first, with no forge read: no barrier means the
/// request was never sent (NotApplied); a recorded `PrMerged` means the merge
/// happened (Completed). Otherwise the forge answers through
/// [`crate::direct_merge::DirectMergeKind`]'s `observe`. The entry is removed
/// on Completed and NotApplied, and kept on Undetermined. A failed settle of
/// the cited record fails the resolution and keeps the entry.
pub(crate) fn resolve_direct_merge_entry(
    repo: &Repository,
    config: &mut Config,
    provider: &Provider,
    stack: &str,
    key: &str,
) -> Result<Resolution> {
    use crate::executor::RemoteChangeKind as _;
    let Some(entry) = config
        .pending_remote_changes
        .iter()
        .find(|change| is_direct_merge_entry_of(change, stack, key))
        .cloned()
    else {
        return Ok(Resolution::NotApplied);
    };
    let attempt = match DirectMergeAttempt::try_from(&entry) {
        Ok(attempt) => attempt,
        Err(error) => return Ok(Resolution::Undetermined(error.to_string())),
    };
    if attempt.operation_id != key {
        return Ok(Resolution::NotApplied);
    }
    // Only `observe` runs: the merge options are never used.
    let kind = crate::direct_merge::DirectMergeKind::new(provider, attempt, false, false);
    let attempt = kind.attempt();
    let cites = crate::commands::land::direct_merge_args(attempt);
    if recorded_unattempted(repo, &attempt.operation_id, &cites) {
        settle_operation(repo, &attempt.operation_id, &cites, Settle::NotApplied)?;
        config.remove_change(&entry.id);
        return Ok(Resolution::NotApplied);
    }
    // Land records `PrMerged` only after the provider confirmed the merge, so
    // that effect on the cited operation already proves it.
    if recorded_merge(repo, &attempt.operation_id, attempt.number) {
        settle_operation(repo, &attempt.operation_id, &cites, Settle::Applied(None))?;
        config.remove_change(&entry.id);
        return Ok(Resolution::Completed);
    }
    let mut settle_error = None;
    let resolution = resolve_journal_entry(config, &entry.id, &kind, |change| {
        settle_operation(
            repo,
            &change.source_operation_id,
            &cites,
            Settle::NotApplied,
        )
        .map(|_| ())
        .map_err(|error| {
            let message = error.to_string();
            settle_error = Some(error);
            GgError::Other(message)
        })
    });
    if let Some(error) = settle_error {
        return Err(error);
    }
    if resolution == Resolution::Completed {
        // The kind keeps the entry for Land's completion; recovery found the
        // merge without that completion running, so it settles and clears it.
        settle_operation(
            repo,
            &attempt.operation_id,
            &cites,
            Settle::Applied(Some(kind.effect())),
        )?;
        config.remove_change(&entry.id);
    }
    Ok(resolution)
}

/// The journal kind of a GitLab marker kind.
fn gitlab_change_kind(kind: MarkerKind) -> ChangeKind {
    match kind {
        MarkerKind::GitLabTrainQueue => ChangeKind::GitLabTrainQueue,
        _ => ChangeKind::GitLabLanding,
    }
}

/// Whether `change` is the GitLab entry a marker of `kind` in `stack` keyed
/// `key` lists: by its operation, or (an entry whose id does not name its
/// stack and operation) by its id.
fn is_gitlab_entry_of(
    change: &crate::journal::RemoteChange,
    kind: MarkerKind,
    stack: &str,
    key: &str,
) -> bool {
    change.kind == gitlab_change_kind(kind)
        && change.stack == stack
        && crate::gitlab_landing::marker_key(change) == key
}

/// The action of a GitLab journal entry, as its target names it.
fn gitlab_action(change: &crate::journal::RemoteChange) -> Option<&str> {
    change
        .target
        .get("action")
        .and_then(serde_json::Value::as_str)
}

/// Whether `change` is the queue request of journal kind `kind` (a
/// merge-train queue or requeue, or an auto-merge queue) of `stack` keyed
/// `key`.
fn is_gitlab_queue_entry_of(
    change: &crate::journal::RemoteChange,
    kind: ChangeKind,
    stack: &str,
    key: &str,
) -> bool {
    change.kind == kind
        && change.stack == stack
        && crate::gitlab_landing::marker_key(change) == key
        && match kind {
            ChangeKind::GitLabTrainQueue => true,
            ChangeKind::GitLabLanding => gitlab_action(change) == Some(QUEUE_AUTO_MERGE),
            _ => false,
        }
}

/// Whether `change` is the squash update or pipeline creation of `stack`
/// keyed `key`: any GitLab landing entry that is not an auto-merge queue.
fn is_gitlab_handoff_entry_of(
    change: &crate::journal::RemoteChange,
    stack: &str,
    key: &str,
) -> bool {
    is_gitlab_entry_of(change, MarkerKind::GitLabLanding, stack, key)
        && gitlab_action(change) != Some(QUEUE_AUTO_MERGE)
}

/// The journaled GitLab entry `matches` picks, with its attempt: `None` once
/// it is gone, the conversion error for a malformed entry.
fn gitlab_entry(
    config: &Config,
    matches: impl Fn(&crate::journal::RemoteChange) -> bool,
) -> Option<(
    crate::journal::RemoteChange,
    std::result::Result<GitLabLandingAttempt, String>,
)> {
    let entry = config
        .pending_remote_changes
        .iter()
        .find(|change| matches(change))?
        .clone();
    let attempt = GitLabLandingAttempt::try_from(&entry).map_err(|error| error.to_string());
    Some((entry, attempt))
}

/// Settle a GitLab entry through the shared journal resolver.
///
/// The cited record answers first, with no forge read: no barrier means the
/// request was never sent, so the record is settled as not applied and the
/// entry removed (NotApplied). Otherwise `kind`'s `observe` answers: Absent
/// settles the record as not applied and removes the entry; Applied lets the
/// kind settle the entry (`on_applied`) and the record as applied with
/// `effect`; Unknown keeps the entry. A failed settle fails the resolution
/// with the config as it was.
fn resolve_gitlab_entry(
    repo: &Repository,
    config: &mut Config,
    entry: &crate::journal::RemoteChange,
    attempt: &GitLabLandingAttempt,
    kind: &impl crate::executor::RemoteChangeKind,
    effect: Option<RemoteEffect>,
) -> Result<Resolution> {
    let cites = gitlab_cites(attempt);
    if recorded_unattempted(repo, &attempt.operation_id, &cites) {
        settle_operation(repo, &attempt.operation_id, &cites, Settle::NotApplied)?;
        config.remove_change(&entry.id);
        return Ok(Resolution::NotApplied);
    }
    let before = config.clone();
    let mut settle_error = None;
    let resolution = resolve_journal_entry(config, &entry.id, kind, |change| {
        settle_operation(
            repo,
            &change.source_operation_id,
            &cites,
            Settle::NotApplied,
        )
        .map(|_| ())
        .map_err(|error| {
            let message = error.to_string();
            settle_error = Some(error);
            GgError::Other(message)
        })
    });
    if let Some(error) = settle_error {
        return Err(error);
    }
    if resolution == Resolution::Completed {
        if let Err(error) =
            settle_operation(repo, &attempt.operation_id, &cites, Settle::Applied(effect))
        {
            *config = before;
            return Err(error);
        }
    }
    Ok(resolution)
}

/// Resolve the queue request `stack` sent in operation `key`, journaled as
/// `kind`: a merge-train queue or requeue (`GitLabTrainQueue`) or an
/// auto-merge queue (`GitLabLanding`). The kind is named because one
/// operation may journal an entry of each.
///
/// [`crate::gitlab_landing::GitLabQueueKind`]'s `observe` answers (see
/// [`resolve_gitlab_entry`]). The entry is removed on Completed and
/// NotApplied, and kept on Undetermined.
pub(crate) fn resolve_gitlab_queue_entry(
    repo: &Repository,
    config: &mut Config,
    provider: &Provider,
    kind: ChangeKind,
    stack: &str,
    key: &str,
) -> Result<Resolution> {
    use crate::gitlab_landing::{GitLabQueueAction, GitLabQueueKind};
    let Some((entry, attempt)) = gitlab_entry(config, |change| {
        is_gitlab_queue_entry_of(change, kind, stack, key)
    }) else {
        return Ok(Resolution::NotApplied);
    };
    let attempt = match attempt {
        Ok(attempt) => attempt,
        Err(reason) => return Ok(Resolution::Undetermined(reason)),
    };
    // The journal kind, not the action, says whether the MR was put on a
    // train, as the marker kind always did.
    let action = if entry.kind != ChangeKind::GitLabTrainQueue {
        GitLabQueueAction::QueueAutoMerge
    } else if attempt.action == GitLabQueueAction::RequeueMergeTrain.name() {
        GitLabQueueAction::RequeueMergeTrain
    } else {
        GitLabQueueAction::QueueMergeTrain
    };
    // Only `observe` runs: the squash option and head are never used.
    let kind = GitLabQueueKind::new(provider, attempt.clone(), action, false, "");
    resolve_gitlab_entry(repo, config, &entry, &attempt, &kind, None)
}

/// True when the cited operation proves the request was never sent: Land
/// persists the remote-uncertainty barrier before any request. Only the
/// segment the marker was armed in (the record's last) is consulted.
fn recorded_unattempted(repo: &Repository, operation_id: &str, cites: &[String]) -> bool {
    cited_segment(repo, operation_id, cites).is_some_and(|record| {
        record.id == operation_id && !record.touched_remote && record.remote_effects.is_empty()
    })
}

/// The checkpoint of `operation_id` a marker with identity `cites` was armed
/// in, shaped as a standalone record (a pre-checkpoint record is itself).
/// `None` when the record is missing or no checkpoint carries the identity.
fn cited_segment(
    repo: &Repository,
    operation_id: &str,
    cites: &[String],
) -> Option<OperationRecord> {
    let record = OperationStore::new(&crate::git::gg_dir(repo))
        .load(operation_id)
        .ok()?;
    let index = record.cited_segment_index(cites)?;
    Some(record.segment_at(index))
}

/// Identity of a GitLab landing step (`queue_*`, `pipeline_start`, ...).
fn gitlab_cites(attempt: &crate::config::GitLabLandingAttempt) -> Vec<String> {
    vec![
        format!("gitlab:{}", attempt.action),
        format!("gitlab:mr={}", attempt.mr_number),
    ]
}

/// Identity of a Land maintenance retarget of review `review_key`.
fn retarget_cites(review_key: &str) -> Vec<String> {
    vec!["land:retarget".to_string(), format!("land:pr={review_key}")]
}

/// Identity of a Land maintenance `push` or `local_rebase` of `branch`.
fn branch_cites(action: &str, branch: &str) -> Vec<String> {
    vec![format!("land:{action}"), format!("land:branch={branch}")]
}

/// Identity of the sync step that requested a review for entry `gg_id`.
pub(crate) fn creation_identity(gg_id: &str) -> String {
    format!("sync:create={gg_id}")
}

/// Identity of the Clean or Land step that deletes `remote`/`branch`.
pub(crate) fn deletion_identity(remote: &str, branch: &str) -> String {
    format!("deletion:{remote}/{branch}")
}

/// Resolve the GitLab `pipeline_start` or `squash_disable` `stack` sent in
/// operation `key`.
///
/// [`crate::gitlab_landing::GitLabHandoffKind`]'s `Mode::Resolve` `observe`
/// reads the MR once (see [`resolve_gitlab_entry`]):
///
/// - Completed: the entry becomes the `completed` hand-off Land resumes
///   (with the pipeline found, for a pipeline start), and a squash update
///   records `PrSquashUpdated`.
/// - NotApplied: the entry is removed.
/// - Undetermined: the entry is kept.
///
/// The hand-off reads GitLab through `glab`, so it takes no provider.
pub(crate) fn resolve_gitlab_handoff_entry(
    repo: &Repository,
    config: &mut Config,
    stack: &str,
    key: &str,
) -> Result<Resolution> {
    use crate::executor::RemoteChangeKind as _;
    use crate::gitlab_landing::{GitLabHandoffAction, GitLabHandoffKind};
    let Some((entry, attempt)) = gitlab_entry(config, |change| {
        is_gitlab_handoff_entry_of(change, stack, key)
    }) else {
        return Ok(Resolution::NotApplied);
    };
    let attempt = match attempt {
        Ok(attempt) => attempt,
        Err(reason) => return Ok(Resolution::Undetermined(reason)),
    };
    let action = if attempt.action == SQUASH_DISABLE {
        GitLabHandoffAction::SquashDisable
    } else {
        GitLabHandoffAction::PipelineStart
    };
    // Only `observe` runs: the base is never used.
    let kind = GitLabHandoffKind::new(
        crate::review_creation::Mode::Resolve,
        action,
        attempt.clone(),
        attempt.target_branch.as_deref().unwrap_or_default(),
    );
    let effect = (action == GitLabHandoffAction::SquashDisable).then(|| kind.effect());
    resolve_gitlab_entry(repo, config, &entry, &attempt, &kind, effect)
}

/// Check a completed GitLab `pipeline_start` hand-off of `stack_name`.
///
/// A completed hand-off is not a pending marker: Land resumes it. It is
/// returned here only when it no longer applies or cannot be trusted:
///
/// - Completed: the MR was merged or closed, or its identity (head, source,
///   target) moved away from the one the pipeline was started for. The
///   hand-off is moot; it is cleared (in `config` only) and its operation
///   settled as applied, since the pipeline was created.
/// - Undetermined: the MR cannot be read, the hand-off's identity is
///   incomplete, or (at an unchanged identity) its operation record is
///   missing or does not back it. It is kept; `gg reconcile
///   --discard-pending` can drop it.
///
/// `None` for a live hand-off (or none). Without `read_forge` only the
/// record is checked.
pub(crate) fn settle_completed_pipeline_handoff(
    repo: &Repository,
    config: &mut Config,
    stack_name: &str,
    read_forge: bool,
) -> Result<Option<(PendingMarker, Resolution)>> {
    let Some((id, attempt)) = config
        .gitlab_entry(ChangeKind::GitLabLanding, stack_name)
        .and_then(|change| {
            GitLabLandingAttempt::try_from(change)
                .ok()
                .map(|attempt| (change.id.clone(), attempt))
        })
        .filter(|(_, attempt)| {
            attempt.action == PIPELINE_START
                && attempt.state == crate::config::GitLabLandingAttemptState::Completed
        })
    else {
        return Ok(None);
    };
    let marker = PendingMarker {
        stack: stack_name.to_string(),
        kind: MarkerKind::GitLabLanding,
        key: attempt.operation_id.clone(),
        review: Some(attempt.mr_number),
        summary: format!(
            "pipeline hand-off of !{} (pipeline {})",
            attempt.mr_number,
            attempt
                .pipeline_id
                .map_or_else(|| "unknown".to_string(), |id| id.to_string())
        ),
    };
    let undetermined =
        |reason: String| Ok(Some((marker.clone(), Resolution::Undetermined(reason))));
    let identity = match crate::commands::land::pipeline_identity(&attempt) {
        Ok(identity) => identity,
        Err(error) => return undetermined(error.to_string()),
    };
    let cites = gitlab_cites(&attempt);
    // Finish a record that backs the hand-off before reading the forge, as
    // Land does; keep the reason when it does not back it.
    let invalid_record =
        match crate::commands::land::validate_pipeline_operation(repo, stack_name, &attempt) {
            Err(error) => Some(error.to_string()),
            Ok(record) if !record.touched_remote => Some(format!(
                "operation {} does not record the pipeline request",
                attempt.operation_id
            )),
            Ok(record) => {
                if record.status != OperationStatus::Committed {
                    settle_operation(repo, &attempt.operation_id, &cites, Settle::Applied(None))?;
                }
                None
            }
        };
    if read_forge {
        let mr = match crate::glab::read_landing_merge_request(attempt.mr_number) {
            Ok(mr) => mr,
            Err(error) => {
                return undetermined(format!(
                    "MR !{} could not be read ({error})",
                    attempt.mr_number
                ))
            }
        };
        let terminal = matches!(mr.state.as_str(), "merged" | "closed");
        if terminal || !crate::commands::land::pipeline_identity_matches(&mr, &identity) {
            // The pipeline was created: settle a record that backs it as
            // applied, and leave one that does not alone.
            if invalid_record.is_none() {
                settle_operation(repo, &attempt.operation_id, &cites, Settle::Applied(None))?;
            }
            config.remove_change(&id);
            return Ok(Some((marker, Resolution::Completed)));
        }
    }
    match invalid_record {
        Some(reason) => undetermined(reason),
        None => Ok(None),
    }
}

/// Outcome of one maintenance step.
enum Step {
    Completed,
    NotApplied,
    Undetermined(String),
}

fn resolve_land_maintenance(
    repo: &Repository,
    config: &mut Config,
    provider: &Provider,
    marker: &PendingMarker,
) -> Result<Resolution> {
    use crate::executor::RemoteChangeKind as _;
    let progress = config
        .get_stack(&marker.stack)
        .and_then(|stack| stack.land_maintenance.get(&marker.key))
        .cloned();
    let entries = config
        .pending_remote_changes
        .iter()
        .filter(|change| is_maintenance_entry_of(change, &marker.stack, &marker.key))
        .cloned()
        .collect::<Vec<_>>();
    if progress.is_none() && entries.is_empty() {
        return Ok(Resolution::NotApplied);
    }
    let mut outcomes = Vec::new();

    // Retargets and pushes are journal entries; each is resolved from the
    // forge or the remote ref and its cited segment settled.
    for change in &entries {
        let step = match crate::land_maintenance::MaintenanceStep::try_from(change) {
            Ok(step) => step,
            Err(error) => {
                outcomes.push((
                    format!("unreadable step {}", change.id),
                    Step::Undetermined(format!(
                        "{error}; `gg reconcile --discard-pending` drops it"
                    )),
                ));
                continue;
            }
        };
        let operation_id = change.source_operation_id.clone();
        let what = step.describe();
        let (resolution, cites, effect) = match &step {
            crate::land_maintenance::MaintenanceStep::Retarget { review, .. } => {
                let cites = retarget_cites(&review.to_string());
                let kind = crate::land_maintenance::RetargetKind::new(provider, step.clone());
                let resolution = resolve_maintenance_entry(repo, config, change, &kind, &cites);
                (resolution, cites, kind.effect())
            }
            crate::land_maintenance::MaintenanceStep::Push { branch, oid, .. } => {
                let cites = branch_cites("push", branch);
                // The pushed commit: first the one the push segment set out
                // to publish, then the entry's own.
                let mut step = step.clone();
                if let crate::land_maintenance::MaintenanceStep::Push { oid: expected, .. } =
                    &mut step
                {
                    *expected = recorded_push_target(repo, &operation_id, &cites).or(oid.clone());
                }
                let kind = crate::land_maintenance::PushKind::new(repo, step);
                let resolution = resolve_maintenance_entry(repo, config, change, &kind, &cites);
                (resolution, cites, kind.effect())
            }
        };
        let step = match resolution {
            Resolution::Completed => {
                settle_operation(repo, &operation_id, &cites, Settle::Applied(Some(effect)))?;
                Step::Completed
            }
            Resolution::NotApplied => Step::NotApplied,
            Resolution::Undetermined(reason) => Step::Undetermined(reason),
        };
        outcomes.push((what, step));
    }

    let Some(progress) = progress else {
        return Ok(maintenance_resolution(&outcomes));
    };
    let attempted = LandMaintenanceMutationState::Attempted;
    let mut updated = progress.clone();

    for (branch, rebase) in &progress.local_rebases {
        if rebase.state != attempted {
            // A completed rebase whose branch has since been rewritten (for
            // example amended and synced) is stale: drop it so Land works
            // from the branch as it is now.
            let tip = branch_tip(repo, branch)
                .ok()
                .flatten()
                .map(|oid| oid.to_string());
            let push_undetermined = outcomes.iter().any(|(what, step)| {
                *what == format!("push of {branch}") && matches!(step, Step::Undetermined(_))
            });
            if tip.is_some() && tip != rebase.rebased_oid && !push_undetermined {
                updated.local_rebases.remove(branch);
                outcomes.push((format!("stale local rebase of {branch}"), Step::NotApplied));
            }
            continue;
        }
        let step = resolve_local_rebase(repo, branch, &rebase.previous_oid);
        match &step {
            Step::Completed => {
                let tip = branch_tip(repo, branch).ok().flatten();
                settle_operation(
                    repo,
                    &rebase.operation_id,
                    &branch_cites("local_rebase", branch),
                    Settle::Rebased {
                        branch,
                        tip: tip.map(|oid| oid.to_string()),
                    },
                )?;
                if let Some(saved) = updated.local_rebases.get_mut(branch) {
                    saved.state = LandMaintenanceMutationState::Completed;
                    saved.rebased_oid = tip.map(|oid| oid.to_string());
                }
            }
            Step::NotApplied => {
                // A branch that no longer exists is recorded as absent, so
                // `gg undo` cannot recreate it from this record.
                let settle = if branch_tip(repo, branch).ok().flatten().is_none() {
                    Settle::BranchAbsent { branch }
                } else {
                    Settle::NotApplied
                };
                let cites = branch_cites("local_rebase", branch);
                settle_operation(repo, &rebase.operation_id, &cites, settle)?;
                updated.local_rebases.remove(branch);
            }
            Step::Undetermined(_) => {}
        }
        outcomes.push((format!("local rebase of {branch}"), step));
    }

    let journaled = config
        .pending_remote_changes
        .iter()
        .any(|change| is_maintenance_entry_of(change, &marker.stack, &marker.key));
    if let Some(stack) = stack_config(config, marker) {
        if !journaled && !has_attempted_step(&updated) && maintenance_finished(stack, &marker.key) {
            stack.land_maintenance.remove(&marker.key);
        } else {
            stack.land_maintenance.insert(marker.key.clone(), updated);
        }
    }
    Ok(maintenance_resolution(&outcomes))
}

/// Resolve one maintenance journal entry with `kind`; an attempt observed
/// absent settles its cited segment as not applied.
fn resolve_maintenance_entry(
    repo: &Repository,
    config: &mut Config,
    change: &crate::journal::RemoteChange,
    kind: &impl crate::executor::RemoteChangeKind,
    cites: &[String],
) -> Resolution {
    // `resolve_journal_entry` wraps a settle error in its own words; keep
    // today's reason by reporting the captured error instead.
    let mut settle_error = None;
    let resolution = resolve_journal_entry(config, &change.id, kind, |entry| {
        settle_operation(repo, &entry.source_operation_id, cites, Settle::NotApplied)
            .map(|_| ())
            .map_err(|error| {
                let message = error.to_string();
                settle_error = Some(message.clone());
                GgError::Other(message)
            })
    });
    match settle_error {
        Some(error) => {
            Resolution::Undetermined(format!("the attempt record could not be settled ({error})"))
        }
        None => resolution,
    }
}

/// The marker's resolution from its steps' outcomes: undetermined if any
/// step is, completed if any step completed (or there was nothing to do),
/// otherwise not applied.
fn maintenance_resolution(outcomes: &[(String, Step)]) -> Resolution {
    let undetermined = outcomes
        .iter()
        .filter_map(|(what, step)| match step {
            Step::Undetermined(reason) => Some(format!("{what}: {reason}")),
            _ => None,
        })
        .collect::<Vec<_>>();
    if !undetermined.is_empty() {
        Resolution::Undetermined(undetermined.join("; "))
    } else if outcomes.is_empty()
        || outcomes
            .iter()
            .any(|(_, step)| matches!(step, Step::Completed))
    {
        Resolution::Completed
    } else {
        Resolution::NotApplied
    }
}

/// One resolution with the details sync acts on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resolved {
    pub marker: PendingMarker,
    pub resolution: Resolution,
    /// The review a lost create was adopted as.
    pub adopted: Option<crate::provider::ReviewSummary>,
    /// A confirmed effect whose cited operation record is missing; the caller
    /// records it in its own operation.
    pub unrecorded: Option<RemoteEffect>,
}

struct Outcome {
    resolution: Resolution,
    adopted: Option<crate::provider::ReviewSummary>,
    unrecorded: Option<RemoteEffect>,
}

impl From<Resolution> for Outcome {
    fn from(resolution: Resolution) -> Self {
        Outcome {
            resolution,
            adopted: None,
            unrecorded: None,
        }
    }
}

/// Like [`resolve_kinds`], returning the adoption and effect details.
pub fn resolve_kinds_detailed(
    repo: &Repository,
    config: &mut Config,
    provider: &Provider,
    stack: &str,
    kinds: &[MarkerKind],
) -> Result<Vec<Resolved>> {
    let markers = list_markers(config)
        .into_iter()
        .filter(|marker| marker.stack == stack)
        .filter(|marker| kinds.is_empty() || kinds.contains(&marker.kind))
        .collect::<Vec<_>>();
    let mut resolved = Vec::with_capacity(markers.len());
    for marker in markers {
        resolved.push(resolve_detailed(repo, config, provider, marker)?);
    }
    Ok(resolved)
}

/// Like [`resolve`], returning the adoption and effect details.
pub fn resolve_detailed(
    repo: &Repository,
    config: &mut Config,
    provider: &Provider,
    marker: PendingMarker,
) -> Result<Resolved> {
    let outcome = match marker.kind {
        MarkerKind::ReviewCreation => resolve_review_creation(repo, config, provider, &marker)?,
        MarkerKind::ReplacementFollowup => {
            resolve_replacement_followup(repo, config, provider, &marker)?
        }
        _ => resolve(repo, config, provider, &marker)?.into(),
    };
    Ok(Resolved {
        marker,
        resolution: outcome.resolution,
        adopted: outcome.adopted,
        unrecorded: outcome.unrecorded,
    })
}

/// Resolve every marker in `config`, across all stacks, including stacks
/// that no longer exist and repository-wide remote deletions.
///
/// Review creations go first, then the markers are listed again: adopting a
/// lost replacement installs a follow-up that is resolved in the same pass,
/// as `gg sync` does. Nothing remote is mutated; the resolvers only read.
pub fn resolve_all_detailed(
    repo: &Repository,
    config: &mut Config,
    provider: &Provider,
) -> Result<Vec<Resolved>> {
    let mut resolved = Vec::new();
    for creation_pass in [true, false] {
        let markers = list_markers(config)
            .into_iter()
            .filter(|marker| (marker.kind == MarkerKind::ReviewCreation) == creation_pass)
            .collect::<Vec<_>>();
        for marker in markers {
            resolved.push(resolve_detailed(repo, config, provider, marker)?);
        }
    }
    let read_forge = *provider == Provider::GitLab;
    for (marker, resolution) in completed_pipeline_handoffs(repo, config, read_forge)? {
        resolved.push(Resolved {
            marker,
            resolution,
            adopted: None,
            unrecorded: None,
        });
    }
    Ok(resolved)
}

/// [`settle_completed_pipeline_handoff`] for every stack, in name order:
/// the completed hand-offs that are moot (cleared) or cannot be trusted.
pub fn completed_pipeline_handoffs(
    repo: &Repository,
    config: &mut Config,
    read_forge: bool,
) -> Result<Vec<(PendingMarker, Resolution)>> {
    // A stack's hand-off may outlive its config entry, like its other
    // journal entries.
    let mut names = config
        .stacks
        .keys()
        .chain(
            config
                .pending_remote_changes
                .iter()
                .filter(|change| change.kind == ChangeKind::GitLabLanding)
                .map(|change| &change.stack),
        )
        .cloned()
        .collect::<Vec<_>>();
    names.sort();
    names.dedup();
    let mut found = Vec::new();
    for name in names {
        found.extend(settle_completed_pipeline_handoff(
            repo, config, &name, read_forge,
        )?);
    }
    Ok(found)
}

thread_local! {
    static INSPECTING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Run `f` in inspect mode: resolvers still read the forge and change the
/// `config` they are given, but cited operation records are never written.
/// Pair it with a copy of the config to preview resolutions without changing
/// anything.
pub fn inspect<T>(f: impl FnOnce() -> T) -> T {
    struct Reset(bool);
    impl Drop for Reset {
        fn drop(&mut self) {
            INSPECTING.with(|flag| flag.set(self.0));
        }
    }
    let _reset = Reset(INSPECTING.with(|flag| flag.replace(true)));
    f()
}

fn inspecting() -> bool {
    INSPECTING.with(|flag| flag.get())
}

/// Remove an `Undetermined` marker from `config`, abandoning what it tracked.
/// Nothing remote is touched. Returns whether anything was removed.
///
/// A land-maintenance marker loses only its attempted steps (its journal
/// entries and attempted local rebases), so the next `gg land` redoes them;
/// its completed steps are kept. Every `land_rebase_origins` chain of its
/// stack goes with it: they are keyed by entry branch, not by merged entry,
/// and a missing chain only makes `land --clean` count less as landed.
pub fn discard(config: &mut Config, marker: &PendingMarker) -> bool {
    if marker.kind == MarkerKind::RemoteDeletion {
        // Every deletion entry of the branch, malformed ones included.
        let before = config.pending_remote_changes.len();
        config.pending_remote_changes.retain(|change| {
            change.kind != crate::journal::ChangeKind::RemoteDeletion || change.id != marker.key
        });
        return config.pending_remote_changes.len() != before;
    }
    match marker.kind {
        MarkerKind::ReviewCreation => {
            return remove_review_entries(config, ChangeKind::ReviewCreation, marker)
        }
        MarkerKind::ReplacementFollowup => {
            return remove_review_entries(config, ChangeKind::ReplacementFollowup, marker)
        }
        MarkerKind::DirectMerge => {
            let before = config.pending_remote_changes.len();
            config
                .pending_remote_changes
                .retain(|change| !is_direct_merge_entry_of(change, &marker.stack, &marker.key));
            return config.pending_remote_changes.len() != before;
        }
        MarkerKind::GitLabLanding | MarkerKind::GitLabTrainQueue => {
            let before = config.pending_remote_changes.len();
            config.pending_remote_changes.retain(|change| {
                !is_gitlab_entry_of(change, marker.kind, &marker.stack, &marker.key)
            });
            return config.pending_remote_changes.len() != before;
        }
        _ => {}
    }
    let mut discarded_steps = false;
    if marker.kind == MarkerKind::LandMaintenance {
        let before = config.pending_remote_changes.len();
        config
            .pending_remote_changes
            .retain(|change| !is_maintenance_entry_of(change, &marker.stack, &marker.key));
        discarded_steps = config.pending_remote_changes.len() != before;
    }
    let Some(stack) = config.stacks.get_mut(&marker.stack) else {
        return discarded_steps;
    };
    if marker.kind == MarkerKind::LandMaintenance && !stack.land_rebase_origins.is_empty() {
        stack.land_rebase_origins.clear();
        discarded_steps = true;
    }
    match marker.kind {
        MarkerKind::LandMaintenance => {
            let Some(progress) = stack.land_maintenance.get_mut(&marker.key) else {
                return discarded_steps;
            };
            let attempted = LandMaintenanceMutationState::Attempted;
            progress.retargets.retain(|_, step| step.state != attempted);
            progress.pushes.retain(|_, step| step.state != attempted);
            progress
                .local_rebases
                .retain(|_, step| step.state != attempted);
            progress.caller_checkout = None;
            if maintenance_finished(stack, &marker.key) {
                stack.land_maintenance.remove(&marker.key);
            }
            true
        }
        MarkerKind::RemoteDeletion
        | MarkerKind::ReviewCreation
        | MarkerKind::ReplacementFollowup
        | MarkerKind::DirectMerge
        | MarkerKind::GitLabLanding
        | MarkerKind::GitLabTrainQueue => unreachable!("handled above"),
    }
}

/// Drop every checkout Land saved before its local rebases, for
/// `gg reconcile --discard-pending`. A record that held nothing else, which
/// is never listed, goes with it. Nothing is checked out. Returns whether
/// anything was removed.
pub fn discard_caller_checkouts(config: &mut Config) -> bool {
    let mut discarded = false;
    for stack in config.stacks.values_mut() {
        stack.land_maintenance.retain(|_, progress| {
            if progress.caller_checkout.take().is_none() {
                return true;
            }
            discarded = true;
            !progress.local_rebases.is_empty()
        });
    }
    discarded
}

/// What discarding `marker` abandons, for the line printed before it goes.
pub fn discard_consequence(marker: &PendingMarker) -> String {
    let review = marker
        .review
        .map(|number| format!("review {number}"))
        .unwrap_or_else(|| "the review".to_string());
    match marker.kind {
        MarkerKind::ReviewCreation => {
            "a review may exist on the forge for this branch; check it before the next `gg sync`, which opens a new one if none is mapped".to_string()
        }
        MarkerKind::DirectMerge => format!(
            "{review} may already be merged; check it on the forge before the next `gg land`"
        ),
        MarkerKind::GitLabLanding => format!(
            "the request on {review} may already have been applied; check it on GitLab before the next `gg land`"
        ),
        MarkerKind::GitLabTrainQueue => format!(
            "{review} may already be on the merge train; check it on GitLab before the next `gg land`"
        ),
        MarkerKind::ReplacementFollowup => format!(
            "gg will no longer comment on or close replaced {review}; close it by hand if it is still open"
        ),
        MarkerKind::LandMaintenance => {
            "the attempted steps are forgotten; the next `gg land` redoes them, so check the forge first".to_string()
        }
        MarkerKind::RemoteDeletion => {
            "gg gives up its authority to delete this branch: the remote branch will be left on the remote; delete it by hand if it is no longer needed".to_string()
        }
    }
}

/// Resolve a review create whose response was lost, through
/// [`resolve_journal_entry`] with [`CreateKind`](crate::review_creation::CreateKind)'s
/// adoption read.
///
/// Candidates are the open reviews from the intent's source branch into its
/// target, opened by the authenticated user, and at the recorded head when
/// the intent has one. One candidate is adopted (Completed: the entry is
/// mapped, a replacement's follow-up journaled, and `PrCreated` settled on
/// the cited operation); none means the create did not happen (NotApplied,
/// the intent is dropped so sync creates it); more than one is Undetermined.
/// An own open review from that source that misses only the target or the
/// head (retargeted or pushed to by hand) is also Undetermined, so sync never
/// opens a duplicate next to it.
fn resolve_review_creation(
    repo: &Repository,
    config: &mut Config,
    provider: &Provider,
    marker: &PendingMarker,
) -> Result<Outcome> {
    use crate::review_creation::{CreateKind, Mode};
    let Some(entry) = review_entry(config, ChangeKind::ReviewCreation, marker).cloned() else {
        return Ok(Resolution::NotApplied.into());
    };
    let intent = match ReviewCreationIntent::try_from(&entry) {
        Ok(intent) => intent,
        Err(error) => return Ok(Resolution::Undetermined(error.to_string()).into()),
    };
    let cites = [creation_identity(&marker.key)];
    let kind = CreateKind::new(repo, provider, Mode::Resolve, intent, None);
    let before = config.clone();
    let mut settle_error = None;
    let resolution = resolve_journal_entry(config, &entry.id, &kind, |entry| {
        settle_operation(repo, &entry.source_operation_id, &cites, Settle::NotApplied)
            .map(|_| ())
            .map_err(|error| {
                let message = error.to_string();
                settle_error = Some(error);
                GgError::Other(message)
            })
    });
    // A failed settle fails the resolution, with the config as it was.
    if let Some(error) = settle_error {
        return Err(error);
    }
    if let Some(reason) = kind.take_unsettled() {
        *config = before;
        return Ok(Resolution::Undetermined(reason).into());
    }
    if resolution != Resolution::Completed {
        return Ok(resolution.into());
    }
    let review = kind
        .adopted()
        .expect("an adopted lost create names its review");
    let effect = RemoteEffect::PrCreated {
        number: review.number,
        url: review.url.clone(),
    };
    let recorded = match settle_operation(
        repo,
        &entry.source_operation_id,
        &cites,
        Settle::Applied(Some(effect.clone())),
    ) {
        Ok(recorded) => recorded,
        Err(error) => {
            *config = before;
            return Err(error);
        }
    };
    Ok(Outcome {
        resolution: Resolution::Completed,
        adopted: Some(review),
        unrecorded: (!recorded).then_some(effect),
    })
}

/// Stable provider key stored in durable markers.
pub(crate) fn provider_key(provider: &Provider) -> &'static str {
    match provider {
        Provider::GitHub => "github",
        Provider::GitLab => "gitlab",
    }
}

/// The `origin` remote URL, which identifies the provider project.
pub(crate) fn origin_project(repo: &Repository) -> String {
    repo.find_remote("origin")
        .ok()
        .and_then(|remote| remote.url().ok().map(|url| url.to_string()))
        .unwrap_or_default()
}

/// The follow-up owed to a review replaced by `replacement_number`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn new_replacement_followup(
    repo: &Repository,
    provider: &Provider,
    old: ReplacedReview,
    replacement_number: u64,
    replacement_url: &str,
    replacement_source: &str,
    replacement_target: &str,
    operation_id: &str,
) -> ReplacementFollowup {
    ReplacementFollowup {
        provider: provider_key(provider).to_string(),
        project: origin_project(repo),
        old,
        replacement_number,
        replacement_url: replacement_url.to_string(),
        replacement_source: replacement_source.to_string(),
        replacement_target: replacement_target.to_string(),
        operation_id: operation_id.to_string(),
        phase: ReplacementFollowupPhase::CommentPending,
    }
}

/// The comment posted on a replaced review before it is closed.
pub(crate) fn followup_closing_comment(
    provider: &Provider,
    followup: &ReplacementFollowup,
) -> String {
    replacement_closing_comment(
        provider,
        &followup.old.source_branch,
        &followup.replacement_source,
        followup.replacement_number,
        &followup.replacement_url,
    )
}

pub(crate) fn replacement_closing_comment(
    provider: &Provider,
    old_head_branch: &str,
    new_head_branch: &str,
    new_pr_number: u64,
    new_pr_url: &str,
) -> String {
    let replacement = if new_pr_url.is_empty() {
        format!("{}{}", provider.pr_number_prefix(), new_pr_number)
    } else {
        format!(
            "{}{} ({})",
            provider.pr_number_prefix(),
            new_pr_number,
            new_pr_url
        )
    };

    format!(
        "Closed by git-gud because this stack entry moved to a new source branch after `gg unstack`.\n\nOld source branch: `{}`\nNew source branch: `{}`\nReplacement: {}",
        old_head_branch, new_head_branch, replacement
    )
}

/// Resolve the follow-up on a replaced review from the old review's state.
///
/// The checks that come first, in order: the follow-up's provider and
/// project, the entry's mapping, and the old review, read once.
/// - Old review closed or merged: nothing is owed (Completed, cleared). A
///   lost close response (`close` attempted, the review closed) is recorded
///   on the cited operation, the one that made the replacement (R6).
/// - Open at its recorded source and target: the step is settled through
///   [`resolve_journal_entry`]. A comment attempted and found posted is
///   Completed (the close is next); not found is NotApplied (back to
///   `comment`/planned). A close attempted is NotApplied (back to
///   `close`/planned). A planned step is NotApplied, with no other read;
///   sync does it.
/// - Another provider or project, a mapping to another review, an old review
///   no longer at its recorded source and target, or anything unreadable:
///   Undetermined.
fn resolve_replacement_followup(
    repo: &Repository,
    config: &mut Config,
    provider: &Provider,
    marker: &PendingMarker,
) -> Result<Outcome> {
    use crate::executor::RemoteChangeKind;
    use crate::review_creation::{CloseKind, CommentKind, Mode};
    let Some(entry) = review_entry(config, ChangeKind::ReplacementFollowup, marker).cloned() else {
        return Ok(Resolution::NotApplied.into());
    };
    let followup = match ReplacementFollowup::try_from(&entry) {
        Ok(followup) => followup,
        Err(error) => return Ok(Resolution::Undetermined(error.to_string()).into()),
    };
    let project = origin_project(repo);
    if followup.provider != provider_key(provider) || followup.project != project {
        return Ok(Resolution::Undetermined(format!(
            "it belongs to {} project '{}', not {} project '{project}'",
            followup.provider,
            followup.project,
            provider_key(provider)
        ))
        .into());
    }
    // The follow-up carries both reviews' identity, so a missing mapping (the
    // replacement landed) is fine. A mapping to another review is not.
    let mapped = config.get_mr_for_entry(&marker.stack, &marker.key);
    if mapped.is_some_and(|number| number != followup.replacement_number) {
        return Ok(Resolution::Undetermined(format!(
            "it expects {} to map to {}{}, but the stack maps {}{}",
            marker.key,
            provider.pr_number_prefix(),
            followup.replacement_number,
            provider.pr_number_prefix(),
            mapped.unwrap_or_default()
        ))
        .into());
    }
    let info = match read_review(provider, followup.old.number) {
        Ok(info) => info,
        Err(reason) => return Ok(Resolution::Undetermined(reason).into()),
    };
    let lost_close =
        followup.phase == ReplacementFollowupPhase::CloseAttempted && info.state == PrState::Closed;
    if !lost_close {
        if matches!(info.state, PrState::Closed | PrState::Merged) {
            // Closed or merged without gg's close: nothing is owed, and
            // nothing gg sent is recorded.
            config.remove_change(&entry.id);
            return Ok(Resolution::Completed.into());
        }
        if info.head_branch.as_deref() != Some(followup.old.source_branch.as_str())
            || info.base_branch.as_deref() != Some(followup.old.target_branch.as_str())
        {
            return Ok(Resolution::Undetermined(format!(
                "replaced {} {}{} is no longer open at its recorded source and target",
                provider.pr_label(),
                provider.pr_number_prefix(),
                followup.old.number
            ))
            .into());
        }
    }
    // The follow-up's steps settle no operation when they did not happen.
    let resolution = match followup.phase {
        ReplacementFollowupPhase::CommentPending | ReplacementFollowupPhase::CommentAttempted => {
            let kind = CommentKind::new(provider, Mode::Resolve, &entry)?;
            resolve_journal_entry(config, &entry.id, &kind, |_| Ok(()))
        }
        ReplacementFollowupPhase::ClosePending | ReplacementFollowupPhase::CloseAttempted => {
            let kind = CloseKind::resolving(provider, &entry, info.state.clone())?;
            let before = config.clone();
            let resolution = resolve_journal_entry(config, &entry.id, &kind, |_| Ok(()));
            if resolution == Resolution::Completed {
                // A close whose response was lost took effect: record it on
                // the operation the follow-up cites (the one that made the
                // replacement). When that record is missing, the caller
                // records it instead.
                let effect = kind.effect();
                return match settle_operation(
                    repo,
                    &entry.source_operation_id,
                    &[creation_identity(&marker.key)],
                    Settle::Applied(Some(effect.clone())),
                ) {
                    Ok(recorded) => Ok(Outcome {
                        resolution,
                        adopted: None,
                        unrecorded: (!recorded).then_some(effect),
                    }),
                    Err(error) => {
                        *config = before;
                        Err(error)
                    }
                };
            }
            resolution
        }
    };
    Ok(resolution.into())
}

/// Resolve one journal entry from `kind.observe()`. A missing entry is
/// NotApplied and `observe` is not called.
/// What `Planned` means is the kind's business (see `observe`).
///
/// - Applied: the kind settles the entry ([`crate::executor::RemoteChangeKind::on_applied`]:
///   removed by default); Completed.
/// - Absent: owed entries return to `Planned`, others are removed; NotApplied.
///   An `Attempted` entry first runs `on_not_applied` (to settle its
///   operation segment); if that fails the entry is left unchanged and the
///   result is Undetermined.
/// - Unknown: the entry is unchanged; Undetermined.
pub(crate) fn resolve_journal_entry(
    config: &mut Config,
    id: &str,
    kind: &impl crate::executor::RemoteChangeKind,
    on_not_applied: impl FnOnce(&crate::journal::RemoteChange) -> Result<()>,
) -> Resolution {
    use crate::executor::Observation;
    use crate::journal::ChangeState;
    let Some(position) = config
        .pending_remote_changes
        .iter()
        .position(|c| c.id == id)
    else {
        return Resolution::NotApplied;
    };
    match kind.observe() {
        Observation::Applied => {
            kind.on_applied(config, id);
            Resolution::Completed
        }
        Observation::Unknown(reason) => Resolution::Undetermined(reason),
        Observation::Absent => {
            let entry = &config.pending_remote_changes[position];
            if entry.state == ChangeState::Attempted {
                if let Err(error) = on_not_applied(entry) {
                    return Resolution::Undetermined(format!(
                        "could not record the unsent change ({error})"
                    ));
                }
            }
            if config.pending_remote_changes[position].owed {
                config.pending_remote_changes[position].state = ChangeState::Planned;
            } else {
                config.pending_remote_changes.remove(position);
            }
            Resolution::NotApplied
        }
    }
}

/// Resolve the repository-wide remote deletions whose branch `owned`
/// accepts. They need no provider: the remote ref answers.
pub fn resolve_remote_deletions(
    repo: &Repository,
    config: &mut Config,
    owned: impl Fn(&str) -> bool,
) -> Vec<(PendingMarker, Resolution)> {
    list_markers(config)
        .into_iter()
        .filter(|marker| marker.kind == MarkerKind::RemoteDeletion && owned(&marker.key))
        .map(|marker| {
            let resolution = resolve_remote_deletion(repo, config, &marker);
            (marker, resolution)
        })
        .collect()
}

/// Resolve one pending remote deletion from the live remote ref. Nothing is
/// deleted here.
///
/// - Branch absent: Completed, the deletion is retired.
/// - Branch present, never attempted (`pending`): NotApplied; the guarded
///   deletion path retries it, refusing while an open review targets it.
/// - Branch present at the expected OID after an attempt whose outcome was
///   lost (`deleting`): NotApplied. The push is leased on that OID, so it did
///   not delete it; the entry goes back to `pending` for the guarded retry.
/// - Branch present at another OID after such an attempt: Undetermined.
/// - Remote unreadable: Undetermined.
fn resolve_remote_deletion(
    repo: &Repository,
    config: &mut Config,
    marker: &PendingMarker,
) -> Resolution {
    if let Some(reason) = config.malformed_remote_deletion(&marker.key) {
        return Resolution::Undetermined(format!(
            "the queued deletion cannot be read ({reason}); `gg reconcile --discard-pending` drops it"
        ));
    }
    let Some(deletion) = config
        .remote_deletions()
        .into_iter()
        .find(|deletion| deletion.branch == marker.key)
    else {
        return Resolution::NotApplied;
    };
    let kind = crate::remote_deletion::DeletionKind::new(repo, None, deletion.clone());
    // `resolve_journal_entry` wraps a settle error in its own words; keep
    // today's reason by reporting the captured error instead.
    let mut settle_error = None;
    let resolution = resolve_journal_entry(config, &deletion.branch, &kind, |_| {
        // A direct Clean or Land deletion cites its own attempt segment:
        // settle it as not applied. A Drop record is the authority, not the
        // attempt, and is left alone; so is the merged Land record a land
        // intent cites (the intent is its own authority).
        let attempt = !deletion.is_land()
            && OperationStore::new(&crate::git::gg_dir(repo))
                .load(&deletion.source_operation_id)
                .is_ok_and(|record| record.kind != crate::operations::OperationKind::Drop);
        if !attempt {
            return Ok(());
        }
        let cites = [deletion_identity(&deletion.remote, &deletion.branch)];
        settle_operation(
            repo,
            &deletion.source_operation_id,
            &cites,
            Settle::NotApplied,
        )
        .map_err(|error| {
            let message = error.to_string();
            settle_error = Some(message.clone());
            GgError::Other(message)
        })
        .map(|_| ())
    });
    match settle_error {
        Some(error) => {
            Resolution::Undetermined(format!("the attempt record could not be settled ({error})"))
        }
        None => resolution,
    }
}

/// True when `operation_id` already records the merge of `number`.
fn recorded_merge(repo: &Repository, operation_id: &str, number: u64) -> bool {
    OperationStore::new(&crate::git::gg_dir(repo))
        .load(operation_id)
        .is_ok_and(|record| {
            record.id == operation_id
                && record.remote_effects.iter().any(|effect| {
                    matches!(effect, RemoteEffect::PrMerged { number: merged, .. } if *merged == number)
                })
        })
}

/// The commit a push segment set out to publish, from its operation record.
fn recorded_push_target(repo: &Repository, operation_id: &str, cites: &[String]) -> Option<String> {
    let record = cited_segment(repo, operation_id, cites)?;
    let mut targets = record
        .args
        .iter()
        .filter_map(|arg| arg.strip_prefix("land:expected_oid="));
    let target = targets.next()?.to_string();
    targets.next().is_none().then_some(target)
}

fn branch_tip(repo: &Repository, branch: &str) -> Result<Option<git2::Oid>> {
    match repo.find_reference(&format!("refs/heads/{branch}")) {
        Ok(reference) => Ok(reference.target()),
        Err(error) if error.code() == git2::ErrorCode::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// A pending local rebase looks only at the rewritten branch's tip and
/// whether a rebase is still in progress (here or in another worktree
/// rewriting that branch): unrelated branches may move freely (#606).
fn resolve_local_rebase(repo: &Repository, branch: &str, previous_oid: &str) -> Step {
    if crate::git::is_rebase_in_progress(repo) {
        return Step::Undetermined(
            "a rebase is still in progress in this worktree; finish it with `git rebase --continue` or stop it with `git rebase --abort`".into(),
        );
    }
    if let Some(worktree) = rebasing_worktree(repo, branch) {
        return Step::Undetermined(format!(
            "{branch} is being rebased in the worktree at {}; finish or abort that rebase first",
            worktree.display()
        ));
    }
    match branch_tip(repo, branch) {
        Err(error) => Step::Undetermined(format!("{branch} could not be read ({error})")),
        Ok(None) => Step::NotApplied,
        Ok(Some(tip)) if tip.to_string() == previous_oid => Step::NotApplied,
        // The branch moved off its recorded pre-rebase tip and no rebase is
        // running: the rewrite finished. Land pushes this tip, leased on the
        // pre-rebase tip, so a concurrent remote update is still refused.
        Ok(Some(_)) => Step::Completed,
    }
}

/// How the operation a marker cites turned out.
enum Settle<'a> {
    /// The remote effect is visible (with its typed effect, when one exists).
    Applied(Option<RemoteEffect>),
    /// The marker's own request was not applied.
    NotApplied,
    /// A local rebase moved `branch` (and `HEAD` with it) to `tip`.
    Rebased {
        branch: &'a str,
        tip: Option<String>,
    },
    /// The local rebase did not run, and `branch` no longer exists.
    BranchAbsent { branch: &'a str },
}

/// The git dir of another worktree of this repository whose in-progress
/// rebase is rewriting `branch`, if any.
fn rebasing_worktree(repo: &Repository, branch: &str) -> Option<std::path::PathBuf> {
    let common = repo.commondir();
    let mut git_dirs = vec![common.to_path_buf()];
    if let Ok(entries) = std::fs::read_dir(common.join("worktrees")) {
        git_dirs.extend(entries.flatten().map(|entry| entry.path()));
    }
    let own = repo.path().canonicalize().ok();
    let wanted = format!("refs/heads/{branch}");
    git_dirs.into_iter().find(|git_dir| {
        git_dir.canonicalize().ok() != own
            && ["rebase-merge", "rebase-apply"].iter().any(|state| {
                std::fs::read_to_string(git_dir.join(state).join("head-name"))
                    .is_ok_and(|head| head.trim() == wanted)
            })
    })
}

/// Settle the operation record a marker cites: commit a pending record with
/// the outcome the resolver established, and attach a confirmed effect once.
/// A missing or unreadable record is left alone; the forge already answered
/// the question it would have. Returns whether the cited record was found.
///
/// Only the checkpoint the marker was armed in (`cites`: its identity args) is
/// settled; the invocation's other checkpoints keep what they recorded. A
/// record with no checkpoint carrying that identity is left alone.
fn settle_operation(
    repo: &Repository,
    operation_id: &str,
    cites: &[String],
    outcome: Settle<'_>,
) -> Result<bool> {
    let store = OperationStore::new(&crate::git::gg_dir(repo));
    let Ok(mut invocation) = store.load(operation_id) else {
        return Ok(false);
    };
    if invocation.id != operation_id {
        return Ok(false);
    }
    let Some(segment_index) = invocation.cited_segment_index(cites) else {
        return Ok(false);
    };
    let mut record = invocation.segment_at(segment_index);
    let pending = matches!(
        record.status,
        OperationStatus::Pending | OperationStatus::Interrupted
    );
    let before = serde_json::to_vec(&record).ok();
    if pending {
        record.status = OperationStatus::Committed;
        record.refs_after = record.refs_before.clone();
    }
    match outcome {
        Settle::Applied(effect) => {
            if let Some(effect) = effect {
                if !record.remote_effects.contains(&effect) {
                    record.remote_effects.push(effect);
                }
            }
            record.touched_remote = true;
        }
        // `touched_remote` is left as recorded: one segment may also hold an
        // earlier mutation that did happen (a GitLab pipeline before its
        // queue request), so a no-op here never makes it locally undoable.
        Settle::NotApplied => {}
        Settle::Rebased { branch, tip } if pending => {
            let branch_ref = format!("refs/heads/{branch}");
            for snapshot in &mut record.refs_after {
                if snapshot.name == branch_ref || snapshot.is_head {
                    snapshot.target = tip.clone();
                }
                if snapshot.is_head {
                    snapshot.head_symbolic = Some(branch_ref.clone());
                }
            }
        }
        Settle::Rebased { .. } => {}
        Settle::BranchAbsent { branch } if pending => {
            let branch_ref = format!("refs/heads/{branch}");
            for snapshot in &mut record.refs_after {
                if snapshot.name == branch_ref {
                    snapshot.target = None;
                }
            }
        }
        Settle::BranchAbsent { .. } => {}
    }
    if serde_json::to_vec(&record).ok() == before || inspecting() {
        return Ok(true);
    }
    invocation.store_segment(segment_index, &record);
    store.save(&invocation).map(|()| true).map_err(|error| {
        GgError::DurabilityCheckpoint(format!(
            "failed to settle operation {operation_id} after resolving its marker: {error}"
        ))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{
        DirectMergeAttempt, GitLabLandingAttempt, GitLabLandingAttemptState,
        PendingRemoteBranchDeletion, RemoteBranchDeletionState, ReplacedReview,
        ReplacementFollowup, ReplacementFollowupPhase, ReviewCreationIntent,
    };
    use crate::operations::Checkpoint;

    const HEAD: &str = "1111111111111111111111111111111111111111";
    const MOVED: &str = "2222222222222222222222222222222222222222";

    /// `gh` and `glab` fakes on `PATH` that answer reads from state files.
    struct ProviderFake {
        _lock: std::sync::MutexGuard<'static, ()>,
        dir: tempfile::TempDir,
        old_path: Option<std::ffi::OsString>,
    }

    impl ProviderFake {
        fn new() -> Self {
            use std::os::unix::fs::PermissionsExt;
            let lock = crate::PATH_FAKE_LOCK
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let dir = tempfile::tempdir().unwrap();
            let state = dir.path().display().to_string();
            for (name, body) in [
                (
                    "gh",
                    format!(
                        "#!/bin/sh\necho \"$*\" >> {state}/gh_calls\nif [ \"$1 $2\" = \"pr view\" ] && [ -f {state}/pr ]; then cat {state}/pr; exit 0; fi\nif [ \"$1 $2\" = \"api user\" ] && [ -f {state}/user ]; then cat {state}/user; exit 0; fi\nif [ \"$1 $2\" = \"pr list\" ] && [ -f {state}/prlist ]; then cat {state}/prlist; exit 0; fi\nif [ -f {state}/comments ]; then case \"$*\" in *comments*page=1) cat {state}/comments; exit 0;; *comments*) echo '[]'; exit 0;; esac; fi\necho 'dial tcp: connection refused' >&2\nexit 1\n"
                    ),
                ),
                (
                    "glab",
                    format!(
                        "#!/bin/sh\ncase \"$*\" in *-X*|*--method*) echo \"$*\" >> {state}/posts;; esac\nif [ \"$1 $2\" = \"mr view\" ] && [ -f {state}/mr ]; then cat {state}/mr; exit 0; fi\nif [ \"$1 $2\" = \"mr list\" ] && [ -f {state}/mrlist ]; then cat {state}/mrlist; exit 0; fi\nif [ \"$1 $2\" = \"auth status\" ] && [ -f {state}/user ]; then echo \"Logged in to gitlab.com as $(cat {state}/user)\"; exit 0; fi\nif [ \"$1\" = api ]; then case \"$2\" in *merge_trains*) if [ -f {state}/train_fail ]; then echo 'dial tcp: connection refused' >&2; exit 1; fi; if [ -f {state}/train ]; then cat {state}/train; exit 0; fi; echo '404 Not Found' >&2; exit 1;; projects/:id/merge_requests/*) if [ -f {state}/landing ]; then cat {state}/landing; exit 0; fi;; esac; fi\necho 'dial tcp: connection refused' >&2\nexit 1\n"
                    ),
                ),
            ] {
                let path = dir.path().join(name);
                std::fs::write(&path, body).unwrap();
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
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

        fn github(&self, state: &str, head: &str, base: &str) {
            std::fs::write(
                self.dir.path().join("pr"),
                serde_json::json!({
                    "number": 41, "title": "entry", "state": state,
                    "url": "https://example.test/41", "headRefName": "u/s--c-1111111",
                    "headRefOid": head, "baseRefName": base, "mergeCommit": null,
                    "isDraft": false, "mergeable": "MERGEABLE", "mergeStateStatus": "CLEAN",
                    "autoMergeRequest": null, "reviews": [], "reviewDecision": "APPROVED"
                })
                .to_string(),
            )
            .unwrap();
        }

        fn gitlab(&self, state: &str, head: &str, auto_merge: bool) {
            std::fs::write(
                self.dir.path().join("mr"),
                serde_json::json!({
                    "iid": 41, "title": "entry", "state": state,
                    "web_url": "https://example.test/41", "source_branch": "u/s--c-1111111",
                    "target_branch": "main", "sha": head,
                    "merge_when_pipeline_succeeds": auto_merge
                })
                .to_string(),
            )
            .unwrap();
        }

        fn landing(&self, sha: &str, squash: bool, head_pipeline: serde_json::Value) {
            std::fs::write(
                self.dir.path().join("landing"),
                serde_json::json!({
                    "iid": 41, "source_project_id": 7, "target_project_id": 7,
                    "source_branch": "u/s--c-1111111", "sha": sha, "state": "opened",
                    "draft": false, "work_in_progress": false, "target_branch": "main",
                    "squash": squash, "head_pipeline": head_pipeline
                })
                .to_string(),
            )
            .unwrap();
        }

        fn file(&self, name: &str, contents: &str) {
            std::fs::write(self.dir.path().join(name), contents).unwrap();
        }

        fn fail_train(&self) {
            std::fs::write(self.dir.path().join("train_fail"), "").unwrap();
        }

        /// Every `gh` invocation, one per line.
        fn gh_calls(&self) -> String {
            std::fs::read_to_string(self.dir.path().join("gh_calls")).unwrap_or_default()
        }

        fn posts(&self) -> String {
            std::fs::read_to_string(self.dir.path().join("posts")).unwrap_or_default()
        }

        fn train(&self, status: &str) {
            std::fs::write(
                self.dir.path().join("train"),
                serde_json::json!({"merge_request": {"iid": 41}, "status": status}).to_string(),
            )
            .unwrap();
        }
    }

    impl Drop for ProviderFake {
        fn drop(&mut self) {
            unsafe {
                match self.old_path.take() {
                    Some(path) => std::env::set_var("PATH", path),
                    None => std::env::remove_var("PATH"),
                }
            }
        }
    }

    fn repo() -> (tempfile::TempDir, Repository) {
        let temp = tempfile::tempdir().unwrap();
        let repo = Repository::init(temp.path()).unwrap();
        (temp, repo)
    }

    fn direct_merge_config() -> Config {
        let mut config = Config::default();
        config.set_direct_merge_entry(
            "s",
            &DirectMergeAttempt {
                provider: "github".into(),
                number: 41,
                url: String::new(),
                source_branch: "u/s--c-1111111".into(),
                head_sha: HEAD.into(),
                target_branch: "main".into(),
                operation_id: "op_direct".into(),
            },
        );
        config
    }

    fn only_marker(config: &Config) -> PendingMarker {
        let markers = list_markers(config);
        assert_eq!(markers.len(), 1, "{markers:?}");
        markers.into_iter().next().unwrap()
    }

    #[cfg(unix)]
    #[test]
    fn direct_merge_marker_resolves_completed_when_forge_merged_at_head() {
        let fake = ProviderFake::new();
        fake.github("MERGED", HEAD, "main");
        let (_temp, repo) = repo();
        let mut config = direct_merge_config();
        let marker = only_marker(&config);
        assert_eq!(marker.kind, MarkerKind::DirectMerge);
        let resolution = resolve(&repo, &mut config, &Provider::GitHub, &marker).unwrap();
        assert_eq!(resolution, Resolution::Completed);
        assert!(config.direct_merge_attempt("s").is_none());
    }

    #[cfg(unix)]
    #[test]
    fn direct_merge_marker_resolves_not_applied_when_open_and_head_matches() {
        let fake = ProviderFake::new();
        fake.github("OPEN", HEAD, "main");
        let (_temp, repo) = repo();
        let mut config = direct_merge_config();
        let marker = only_marker(&config);
        let resolution = resolve(&repo, &mut config, &Provider::GitHub, &marker).unwrap();
        assert_eq!(resolution, Resolution::NotApplied);
        assert!(config.direct_merge_attempt("s").is_none());
    }

    #[cfg(unix)]
    #[test]
    fn direct_merge_marker_merged_into_another_target_is_undetermined() {
        let fake = ProviderFake::new();
        fake.github("MERGED", HEAD, "release");
        let (_temp, repo) = repo();
        let mut config = direct_merge_config();
        let marker = only_marker(&config);
        let resolution = resolve(&repo, &mut config, &Provider::GitHub, &marker).unwrap();
        assert!(
            matches!(&resolution, Resolution::Undetermined(reason) if reason.contains("release")),
            "{resolution:?}"
        );
        assert!(config.direct_merge_attempt("s").is_some());
    }

    /// The user amended and synced: the old attempt is moot.
    #[cfg(unix)]
    #[test]
    fn direct_merge_marker_resolves_not_applied_when_open_and_head_moved() {
        let fake = ProviderFake::new();
        fake.github("OPEN", MOVED, "main");
        let (_temp, repo) = repo();
        let mut config = direct_merge_config();
        let marker = only_marker(&config);
        let resolution = resolve(&repo, &mut config, &Provider::GitHub, &marker).unwrap();
        assert_eq!(resolution, Resolution::NotApplied);
        assert!(config.direct_merge_attempt("s").is_none());
    }

    fn queue_config(action: &str, identity: bool) -> Config {
        let mut config = Config::default();
        let attempt = GitLabLandingAttempt {
            mr_number: 41,
            action: action.into(),
            operation_id: "op_queue".into(),
            state: GitLabLandingAttemptState::Attempted,
            target_project_id: identity.then_some(7),
            source_project_id: identity.then_some(7),
            source_branch: identity.then(|| "u/s--c-1111111".into()),
            source_oid: identity.then(|| HEAD.into()),
            target_branch: identity.then(|| "main".into()),
            pipeline_id: None,
        };
        if action == QUEUE_AUTO_MERGE {
            config.set_gitlab_landing_entry("s", &attempt);
        } else {
            config.set_gitlab_train_queue_entry("s", &attempt);
        }
        config
    }

    #[cfg(unix)]
    #[test]
    fn gitlab_queue_marker_asks_forge() {
        let fake = ProviderFake::new();
        let (_temp, repo) = repo();

        // Queued on the train: the request took effect.
        fake.gitlab("opened", HEAD, false);
        fake.train("fresh");
        let mut config = queue_config("queue_merge_train", true);
        let marker = only_marker(&config);
        assert_eq!(marker.kind, MarkerKind::GitLabTrainQueue);
        let resolution = resolve(&repo, &mut config, &Provider::GitLab, &marker).unwrap();
        assert_eq!(resolution, Resolution::Completed);
        assert!(config.gitlab_merge_train_queue_attempt("s").is_none());

        // Open and not queued: the request was not applied.
        std::fs::remove_file(fake.dir.path().join("train")).unwrap();
        let mut config = queue_config("queue_merge_train", true);
        let marker = only_marker(&config);
        let resolution = resolve(&repo, &mut config, &Provider::GitLab, &marker).unwrap();
        assert_eq!(resolution, Resolution::NotApplied);
        assert!(config.gitlab_merge_train_queue_attempt("s").is_none());

        // Auto-merge set: queued.
        fake.gitlab("opened", HEAD, true);
        let mut config = queue_config(QUEUE_AUTO_MERGE, true);
        let marker = only_marker(&config);
        assert_eq!(marker.kind, MarkerKind::GitLabLanding);
        let resolution = resolve(&repo, &mut config, &Provider::GitLab, &marker).unwrap();
        assert_eq!(resolution, Resolution::Completed);
        assert!(config.gitlab_landing_attempt("s").is_none());
    }

    #[cfg(unix)]
    #[test]
    fn gitlab_train_queue_with_an_idle_car_is_completed() {
        let fake = ProviderFake::new();
        let (_temp, repo) = repo();
        // A freshly added car stays `idle` until its pipeline exists.
        fake.gitlab("opened", HEAD, false);
        fake.train("idle");
        let mut config = queue_config("queue_merge_train", true);
        let marker = only_marker(&config);
        let resolution = resolve(&repo, &mut config, &Provider::GitLab, &marker).unwrap();
        assert_eq!(resolution, Resolution::Completed);
        assert!(fake.posts().is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn gitlab_queue_markers_are_undetermined_when_gitlab_is_unreachable() {
        for action in ["queue_merge_train", QUEUE_AUTO_MERGE] {
            // (i) `glab mr view` fails with a transport error.
            let fake = ProviderFake::new();
            let (_temp, repo) = repo();
            let mut config = queue_config(action, true);
            let before = format!(
                "{:?} {:?}",
                config.stacks["s"], config.pending_remote_changes
            );
            let marker = only_marker(&config);
            let resolution = resolve(&repo, &mut config, &Provider::GitLab, &marker).unwrap();
            assert!(
                matches!(&resolution, Resolution::Undetermined(reason) if reason.contains("could not be read")),
                "{action}: {resolution:?}"
            );
            assert_eq!(
                format!(
                    "{:?} {:?}",
                    config.stacks["s"], config.pending_remote_changes
                ),
                before,
                "{action}"
            );
            assert!(fake.posts().is_empty(), "{action}");
            drop(fake);

            // (ii) the MR reads open and unqueued, but the train read fails.
            let fake = ProviderFake::new();
            fake.gitlab("opened", HEAD, false);
            fake.fail_train();
            let mut config = queue_config(action, true);
            let marker = only_marker(&config);
            let resolution = resolve(&repo, &mut config, &Provider::GitLab, &marker).unwrap();
            if action == QUEUE_AUTO_MERGE {
                // Auto-merge without trains is decided by the MR alone.
                assert_eq!(resolution, Resolution::NotApplied, "{action}");
            } else {
                assert!(
                    matches!(&resolution, Resolution::Undetermined(reason) if reason.contains("merge train")),
                    "{action}: {resolution:?}"
                );
                assert_eq!(
                    format!(
                        "{:?} {:?}",
                        config.stacks["s"], config.pending_remote_changes
                    ),
                    before,
                    "{action}"
                );
            }
            assert!(fake.posts().is_empty(), "{action}");
        }
    }

    fn handoff_config(action: &str) -> Config {
        let mut config = queue_config(action, true);
        let attempt = config.gitlab_merge_train_queue_attempt("s").unwrap();
        config.remove_gitlab_train_queue_entry("s");
        config.set_gitlab_landing_entry("s", &attempt);
        config
    }

    #[cfg(unix)]
    #[test]
    fn gitlab_pipeline_start_resolves_from_the_head_pipeline() {
        let fake = ProviderFake::new();
        let (_temp, repo) = repo();
        // A pipeline exists at the recorded head: Completed hand-off.
        fake.landing(HEAD, false, serde_json::json!({"id": 4242, "sha": HEAD}));
        let mut config = handoff_config("pipeline_start");
        let marker = only_marker(&config);
        assert_eq!(marker.kind, MarkerKind::GitLabLanding);
        let resolution = resolve(&repo, &mut config, &Provider::GitLab, &marker).unwrap();
        assert_eq!(resolution, Resolution::Completed);
        let handoff = config.gitlab_landing_attempt("s").unwrap();
        assert_eq!(handoff.state, GitLabLandingAttemptState::Completed);
        assert_eq!(handoff.pipeline_id, Some(4242));
        assert!(
            list_markers(&config).is_empty(),
            "a hand-off is not pending"
        );

        // At the recorded head with no pipeline: NotApplied.
        fake.landing(HEAD, false, serde_json::Value::Null);
        let mut config = handoff_config("pipeline_start");
        let marker = only_marker(&config);
        let resolution = resolve(&repo, &mut config, &Provider::GitLab, &marker).unwrap();
        assert_eq!(resolution, Resolution::NotApplied);
        assert!(config.gitlab_landing_attempt("s").is_none());

        // The MR moved to another head: Undetermined, marker kept.
        fake.landing(MOVED, false, serde_json::json!({"id": 1, "sha": MOVED}));
        let mut config = handoff_config("pipeline_start");
        let marker = only_marker(&config);
        let resolution = resolve(&repo, &mut config, &Provider::GitLab, &marker).unwrap();
        assert!(
            matches!(resolution, Resolution::Undetermined(_)),
            "{resolution:?}"
        );
        assert!(config.gitlab_landing_attempt("s").is_some());

        // The MR cannot be read: Undetermined.
        std::fs::remove_file(fake.dir.path().join("landing")).unwrap();
        let mut config = handoff_config("pipeline_start");
        let marker = only_marker(&config);
        let resolution = resolve(&repo, &mut config, &Provider::GitLab, &marker).unwrap();
        assert!(
            matches!(resolution, Resolution::Undetermined(_)),
            "{resolution:?}"
        );
        assert!(fake.posts().is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn gitlab_squash_disable_resolves_from_the_squash_setting() {
        let fake = ProviderFake::new();
        let (_temp, repo) = repo();
        fake.landing(HEAD, false, serde_json::Value::Null);
        let mut config = handoff_config("squash_disable");
        let marker = only_marker(&config);
        let resolution = resolve(&repo, &mut config, &Provider::GitLab, &marker).unwrap();
        assert_eq!(resolution, Resolution::Completed);
        let handoff = config.gitlab_landing_attempt("s").unwrap();
        assert_eq!(handoff.state, GitLabLandingAttemptState::Completed);
        assert_eq!(handoff.pipeline_id, None);

        fake.landing(HEAD, true, serde_json::Value::Null);
        let mut config = handoff_config("squash_disable");
        let marker = only_marker(&config);
        let resolution = resolve(&repo, &mut config, &Provider::GitLab, &marker).unwrap();
        assert_eq!(resolution, Resolution::NotApplied);
        assert!(config.gitlab_landing_attempt("s").is_none());

        std::fs::remove_file(fake.dir.path().join("landing")).unwrap();
        let mut config = handoff_config("squash_disable");
        let marker = only_marker(&config);
        let resolution = resolve(&repo, &mut config, &Provider::GitLab, &marker).unwrap();
        assert!(
            matches!(resolution, Resolution::Undetermined(_)),
            "{resolution:?}"
        );
        assert!(config.gitlab_landing_attempt("s").is_some());
        assert!(fake.posts().is_empty());
    }

    /// The cited Land checkpoint of GitLab request `action` for !41.
    fn gitlab_checkpoint(action: &str, touched: bool) -> Checkpoint {
        checkpoint(
            &["land", &format!("gitlab:{action}"), "gitlab:mr=41"],
            touched,
            vec![],
        )
    }

    /// The GitLab entry resolvers settle only their own entry, by journal id:
    /// a record that proves the request was never sent settles it with no
    /// forge read; otherwise the kind's `observe` answers and the cited
    /// checkpoint is settled with what it found.
    #[cfg(unix)]
    #[test]
    fn gitlab_entry_resolvers_settle_their_own_entry() {
        let fake = ProviderFake::new();
        let (_temp, repo) = repo();
        let mut config = queue_config("queue_merge_train", true);
        let mut queue = config.gitlab_merge_train_queue_attempt("s").unwrap();
        queue.operation_id = "op_1_queue".into();
        config.set_gitlab_train_queue_entry("s", &queue);
        let mut squash = queue.clone();
        squash.action = SQUASH_DISABLE.into();
        squash.operation_id = "op_1_squash".into();
        config.set_gitlab_landing_entry("s", &squash);
        let store = OperationStore::new(&crate::git::gg_dir(&repo));

        // Never sent: no MR is readable, yet the queue settles as NotApplied.
        invocation(
            &repo,
            "op_1_queue",
            crate::operations::OperationKind::Land,
            vec![gitlab_checkpoint("queue_merge_train", false)],
        );
        let resolution = resolve_gitlab_queue_entry(
            &repo,
            &mut config,
            &Provider::GitLab,
            ChangeKind::GitLabTrainQueue,
            "s",
            "op_1_queue",
        )
        .unwrap();
        assert_eq!(resolution, Resolution::NotApplied);
        assert!(config.gitlab_merge_train_queue_attempt("s").is_none());
        assert_eq!(config.gitlab_landing_attempt("s"), Some(squash.clone()));
        assert_eq!(
            store.load("op_1_queue").unwrap().status,
            OperationStatus::Committed
        );

        // Sent, and GitLab shows squash off: the completed hand-off, with the
        // update recorded on its checkpoint.
        fake.landing(HEAD, false, serde_json::Value::Null);
        invocation(
            &repo,
            "op_1_squash",
            crate::operations::OperationKind::Land,
            vec![gitlab_checkpoint(SQUASH_DISABLE, true)],
        );
        let resolution =
            resolve_gitlab_handoff_entry(&repo, &mut config, "s", "op_1_squash").unwrap();
        assert_eq!(resolution, Resolution::Completed);
        let handoff = config.gitlab_landing_attempt("s").unwrap();
        assert_eq!(handoff.state, GitLabLandingAttemptState::Completed);
        assert_eq!(config.pending_remote_changes.len(), 1);
        let settled = store.load("op_1_squash").unwrap();
        assert_eq!(settled.status, OperationStatus::Committed);
        assert_eq!(
            settled.remote_effects,
            vec![RemoteEffect::PrSquashUpdated {
                number: 41,
                squash: false
            }]
        );
        assert!(fake.posts().is_empty());
    }

    /// A GitLab request found applied, or found not applied, whose cited
    /// record cannot be settled fails the resolution with the config exactly
    /// as it was.
    #[cfg(unix)]
    #[test]
    fn gitlab_entry_whose_settle_fails_leaves_the_config_as_it_was() {
        let fake = ProviderFake::new();
        for (applied, action) in [true, false].into_iter().flat_map(|applied| {
            [QUEUE_AUTO_MERGE, PIPELINE_START, SQUASH_DISABLE].map(|action| (applied, action))
        }) {
            if applied {
                fake.gitlab("opened", HEAD, true);
                fake.landing(HEAD, false, serde_json::json!({"id": 4242, "sha": HEAD}));
            } else {
                fake.gitlab("opened", HEAD, false);
                fake.landing(HEAD, true, serde_json::Value::Null);
            }
            let (_temp, repo) = repo();
            let mut config = Config::default();
            let mut attempt = queue_config(QUEUE_AUTO_MERGE, true)
                .gitlab_landing_attempt("s")
                .unwrap();
            attempt.action = action.into();
            attempt.operation_id = "op_1_queue".into();
            config.set_gitlab_landing_entry("s", &attempt);
            invocation(
                &repo,
                "op_1_queue",
                crate::operations::OperationKind::Land,
                vec![gitlab_checkpoint(action, true)],
            );
            obstruct_record(&repo, "op_1_queue");
            let before = serde_json::to_value(&config).unwrap();
            let marker = only_marker(&config);

            let error = resolve(&repo, &mut config, &Provider::GitLab, &marker).unwrap_err();

            assert!(
                matches!(&error, GgError::DurabilityCheckpoint(message)
                    if message.starts_with("failed to settle operation op_1_queue after resolving its marker: ")),
                "{action} applied={applied}: {error}"
            );
            assert_eq!(
                serde_json::to_value(&config).unwrap(),
                before,
                "{action} applied={applied}"
            );
        }
        assert!(fake.posts().is_empty());
    }

    /// A moot completed pipeline hand-off is cleared by its journal id: the
    /// stack's merge-train entry stays.
    #[cfg(unix)]
    #[test]
    fn moot_pipeline_handoff_clears_only_its_own_entry() {
        let fake = ProviderFake::new();
        fake.landing(MOVED, false, serde_json::json!({"id": 1, "sha": MOVED}));
        let (_temp, repo) = repo();
        let mut config = queue_config("queue_merge_train", true);
        let mut handoff = config.gitlab_merge_train_queue_attempt("s").unwrap();
        handoff.action = PIPELINE_START.into();
        handoff.operation_id = "op_pipeline".into();
        handoff.state = GitLabLandingAttemptState::Completed;
        handoff.pipeline_id = Some(4242);
        config.set_gitlab_landing_entry("s", &handoff);
        let train = config.gitlab_merge_train_queue_attempt("s");

        let found = completed_pipeline_handoffs(&repo, &mut config, true).unwrap();

        assert!(
            matches!(&found[..], [(marker, Resolution::Completed)]
                if marker.summary == "pipeline hand-off of !41 (pipeline 4242)"),
            "{found:?}"
        );
        assert!(config.gitlab_landing_attempt("s").is_none());
        assert_eq!(config.gitlab_merge_train_queue_attempt("s"), train);
        assert_eq!(config.pending_remote_changes.len(), 1);
        assert!(fake.posts().is_empty());
    }

    /// Review Focus 5: a v0.10.11 marker without the optional identity fields
    /// resolves by review number alone.
    #[cfg(unix)]
    #[test]
    fn marker_without_optional_fields_resolves_by_number() {
        let fake = ProviderFake::new();
        let (_temp, repo) = repo();
        fake.gitlab("opened", MOVED, true);
        let mut config = queue_config(QUEUE_AUTO_MERGE, false);
        let marker = only_marker(&config);
        let resolution = resolve(&repo, &mut config, &Provider::GitLab, &marker).unwrap();
        assert_eq!(resolution, Resolution::Completed);

        fake.gitlab("opened", MOVED, false);
        let mut config = queue_config("requeue_merge_train", false);
        let marker = only_marker(&config);
        let resolution = resolve(&repo, &mut config, &Provider::GitLab, &marker).unwrap();
        assert_eq!(resolution, Resolution::NotApplied);
        assert!(config.gitlab_merge_train_queue_attempt("s").is_none());
    }

    /// Review Focus 2: an unreachable forge keeps the marker.
    #[cfg(unix)]
    #[test]
    fn forge_unreachable_is_undetermined_and_marker_kept() {
        let _fake = ProviderFake::new();
        let (_temp, repo) = repo();
        let mut config = direct_merge_config();
        let before = config.direct_merge_attempt("s");
        let resolved = resolve_stack(&repo, &mut config, &Provider::GitHub, "s").unwrap();
        assert!(
            matches!(&resolved[..], [(_, Resolution::Undetermined(reason))] if reason.contains("could not be read")),
            "{resolved:?}"
        );
        assert_eq!(config.direct_merge_attempt("s"), before);
        let error = undetermined_error("s", &undetermined(&resolved)).to_string();
        assert!(error.contains("direct merge of #41"), "{error}");
        assert!(
            error.ends_with("Run `gg reconcile --dry-run` to inspect, or `gg reconcile --discard-pending` to abandon them."),
            "{error}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn resolve_stack_leaves_other_stacks_alone() {
        let fake = ProviderFake::new();
        fake.github("OPEN", HEAD, "main");
        let (_temp, repo) = repo();
        let mut config = direct_merge_config();
        config
            .stacks
            .insert("other".into(), config.stacks["s"].clone());
        let attempt = config.direct_merge_attempt("s").unwrap();
        config.set_direct_merge_entry("other", &attempt);
        let resolved = resolve_stack(&repo, &mut config, &Provider::GitHub, "s").unwrap();
        assert_eq!(resolved.len(), 1);
        assert!(config.direct_merge_attempt("s").is_none());
        assert!(config.direct_merge_attempt("other").is_some());
    }

    fn creation_config(head_sha: Option<&str>) -> Config {
        creation_config_replacing(head_sha, None)
    }

    fn creation_config_replacing(
        head_sha: Option<&str>,
        replaces: Option<ReplacedReview>,
    ) -> Config {
        let mut config = Config::default();
        // As sync's intent save does: the stack and its journal entry.
        config.get_or_create_stack("s");
        config.upsert_change(crate::journal::RemoteChange::from((
            "s",
            "c-1111111",
            &ReviewCreationIntent {
                source_branch: "u/s--c-1111111".into(),
                target_branch: "main".into(),
                origin_operation_id: "op_create".into(),
                replaces,
                head_sha: head_sha.map(str::to_string),
            },
        )));
        config
    }

    fn listed(number: u64, base: &str, head: &str, author: &str) -> serde_json::Value {
        serde_json::json!({
            "number": number, "url": format!("https://example.test/{number}"),
            "baseRefName": base, "headRefOid": head, "author": {"login": author}
        })
    }

    #[cfg(unix)]
    #[test]
    fn review_creation_adopts_single_matching_review() {
        let fake = ProviderFake::new();
        fake.file("user", "me\n");
        fake.file(
            "prlist",
            &serde_json::json!([
                listed(41, "main", HEAD, "me"),
                listed(42, "main", HEAD, "teammate"),
                listed(43, "release", HEAD, "me"),
                listed(44, "main", MOVED, "me"),
            ])
            .to_string(),
        );
        let (_temp, repo) = repo();
        let mut config = creation_config(Some(HEAD));
        let marker = only_marker(&config);
        assert_eq!(marker.kind, MarkerKind::ReviewCreation);
        let resolution = resolve(&repo, &mut config, &Provider::GitHub, &marker).unwrap();
        assert_eq!(resolution, Resolution::Completed);
        let stack = &config.stacks["s"];
        assert_eq!(stack.mrs.get("c-1111111"), Some(&41));
        assert!(config
            .get_review_creation_intent("s", "c-1111111")
            .is_none());
        assert!(config.replacement_followups_of("s").is_empty());
    }

    /// A recovered replacement still owes the replaced review its follow-up.
    #[cfg(unix)]
    #[test]
    fn review_creation_adopting_a_replacement_installs_its_followup() {
        let fake = ProviderFake::new();
        fake.file("user", "me\n");
        fake.file(
            "prlist",
            &serde_json::json!([listed(41, "main", HEAD, "me")]).to_string(),
        );
        let (_temp, repo) = repo();
        let mut config = creation_config_replacing(
            None,
            Some(ReplacedReview {
                number: 7,
                url: String::new(),
                source_branch: "u/old--c-1111111".into(),
                target_branch: "main".into(),
            }),
        );
        let marker = only_marker(&config);
        let resolution = resolve(&repo, &mut config, &Provider::GitHub, &marker).unwrap();
        assert_eq!(resolution, Resolution::Completed);
        let followup = &config.get_replacement_followup("s", "c-1111111").unwrap();
        assert_eq!(followup.old.number, 7);
        assert_eq!(followup.replacement_number, 41);
        assert_eq!(followup.phase, ReplacementFollowupPhase::CommentPending);
    }

    #[cfg(unix)]
    #[test]
    fn review_creation_none_found_is_not_applied() {
        let fake = ProviderFake::new();
        fake.file("user", "me\n");
        fake.file("prlist", "[]");
        let (_temp, repo) = repo();
        let mut config = creation_config(Some(HEAD));
        let marker = only_marker(&config);
        let resolution = resolve(&repo, &mut config, &Provider::GitHub, &marker).unwrap();
        assert_eq!(resolution, Resolution::NotApplied);
        let stack = &config.stacks["s"];
        assert!(config
            .get_review_creation_intent("s", "c-1111111")
            .is_none());
        assert!(stack.mrs.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn review_creation_ignores_review_by_other_author() {
        let fake = ProviderFake::new();
        fake.file("user", "me\n");
        fake.file(
            "prlist",
            &serde_json::json!([listed(42, "main", HEAD, "teammate")]).to_string(),
        );
        let (_temp, repo) = repo();
        let mut config = creation_config(Some(HEAD));
        let marker = only_marker(&config);
        let resolution = resolve(&repo, &mut config, &Provider::GitHub, &marker).unwrap();
        assert_eq!(resolution, Resolution::NotApplied);
        assert!(config.stacks["s"].mrs.is_empty());
    }

    /// An own open review from the source that misses only the target or the
    /// head may be the lost create, changed by hand: never open a duplicate.
    #[cfg(unix)]
    #[test]
    fn review_creation_own_review_with_other_base_or_head_is_undetermined() {
        let fake = ProviderFake::new();
        fake.file("user", "me\n");
        let (_temp, repo) = repo();
        for (base, head) in [("release", HEAD), ("main", MOVED)] {
            fake.file(
                "prlist",
                &serde_json::json!([
                    listed(41, base, head, "me"),
                    listed(42, "main", HEAD, "teammate")
                ])
                .to_string(),
            );
            let mut config = creation_config(Some(HEAD));
            let marker = only_marker(&config);
            let resolution = resolve(&repo, &mut config, &Provider::GitHub, &marker).unwrap();
            assert!(
                matches!(&resolution, Resolution::Undetermined(reason)
                    if reason.contains("#41") && reason.contains("gg reconcile")),
                "{base} {head}: {resolution:?}"
            );
            assert!(config
                .get_review_creation_intent("s", "c-1111111")
                .is_some());
            assert!(config.stacks["s"].mrs.is_empty());
        }
    }

    /// A lost create adopted while its origin record is gone hands the
    /// confirmed effect back for the caller to record.
    #[cfg(unix)]
    #[test]
    fn review_creation_without_origin_record_returns_the_unrecorded_effect() {
        let fake = ProviderFake::new();
        fake.file("user", "me\n");
        fake.file(
            "prlist",
            &serde_json::json!([listed(41, "main", HEAD, "me")]).to_string(),
        );
        let (_temp, repo) = repo();
        let mut config = creation_config(Some(HEAD));
        let resolved = resolve_kinds_detailed(
            &repo,
            &mut config,
            &Provider::GitHub,
            "s",
            &[MarkerKind::ReviewCreation],
        )
        .unwrap();
        assert_eq!(resolved[0].resolution, Resolution::Completed);
        assert_eq!(
            resolved[0].adopted.as_ref().map(|review| review.number),
            Some(41)
        );
        assert_eq!(
            resolved[0].unrecorded,
            Some(RemoteEffect::PrCreated {
                number: 41,
                url: "https://example.test/41".into()
            })
        );
    }

    #[cfg(unix)]
    #[test]
    fn review_creation_two_matches_is_undetermined() {
        let fake = ProviderFake::new();
        fake.file("user", "me\n");
        fake.file(
            "prlist",
            &serde_json::json!([
                listed(41, "main", HEAD, "me"),
                listed(42, "main", HEAD, "me")
            ])
            .to_string(),
        );
        let (_temp, repo) = repo();
        // A v0.10.11 intent without a head matches on branches and author.
        let mut config = creation_config(None);
        let marker = only_marker(&config);
        let resolution = resolve(&repo, &mut config, &Provider::GitHub, &marker).unwrap();
        assert!(
            matches!(&resolution, Resolution::Undetermined(reason) if reason.contains("#41") && reason.contains("#42")),
            "{resolution:?}"
        );
        assert!(config
            .get_review_creation_intent("s", "c-1111111")
            .is_some());
        assert!(config.stacks["s"].mrs.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn review_creation_is_undetermined_when_the_user_or_listing_is_unreadable() {
        let fake = ProviderFake::new();
        let (_temp, repo) = repo();
        let mut config = creation_config(Some(HEAD));
        let marker = only_marker(&config);
        // The listing fails.
        let resolution = resolve(&repo, &mut config, &Provider::GitHub, &marker).unwrap();
        assert!(
            matches!(resolution, Resolution::Undetermined(_)),
            "{resolution:?}"
        );
        // A candidate is listed, but the authenticated user cannot be read.
        fake.file(
            "prlist",
            &serde_json::json!([listed(41, "main", HEAD, "me")]).to_string(),
        );
        let resolution = resolve(&repo, &mut config, &Provider::GitHub, &marker).unwrap();
        assert!(
            matches!(&resolution, Resolution::Undetermined(reason) if reason.contains("user")),
            "{resolution:?}"
        );
        assert!(config
            .get_review_creation_intent("s", "c-1111111")
            .is_some());
    }

    #[cfg(unix)]
    #[test]
    fn review_creation_on_gitlab_adopts_only_the_users_open_mr() {
        let fake = ProviderFake::new();
        fake.file("user", "me");
        let mr = |iid: u64, author: &str, state: &str| {
            serde_json::json!({
                "iid": iid, "web_url": format!("https://example.test/{iid}"),
                "target_branch": "main", "state": state, "sha": HEAD,
                "author": {"username": author}
            })
        };
        fake.file(
            "mrlist",
            &serde_json::json!([
                mr(41, "me", "opened"),
                mr(42, "teammate", "opened"),
                mr(43, "me", "merged")
            ])
            .to_string(),
        );
        let (_temp, repo) = repo();
        let mut config = creation_config(Some(HEAD));
        let marker = only_marker(&config);
        let resolution = resolve(&repo, &mut config, &Provider::GitLab, &marker).unwrap();
        assert_eq!(resolution, Resolution::Completed);
        assert_eq!(config.stacks["s"].mrs.get("c-1111111"), Some(&41));
    }

    fn followup_config(phase: ReplacementFollowupPhase) -> Config {
        let mut config = Config::default();
        config
            .get_or_create_stack("s")
            .mrs
            .insert("c-1111111".into(), 50);
        config.upsert_change(crate::journal::RemoteChange::from((
            "s",
            "c-1111111",
            &ReplacementFollowup {
                provider: "github".into(),
                project: String::new(),
                old: ReplacedReview {
                    number: 41,
                    url: String::new(),
                    source_branch: "u/s--c-1111111".into(),
                    target_branch: "main".into(),
                },
                replacement_number: 50,
                replacement_url: String::new(),
                replacement_source: "u/t--c-1111111".into(),
                replacement_target: "main".into(),
                operation_id: "op_create".into(),
                phase,
            },
        )));
        config
    }

    #[cfg(unix)]
    #[test]
    fn replacement_followup_resolves_from_forge() {
        let fake = ProviderFake::new();
        let (_temp, repo) = repo();
        let phase = |config: &Config| {
            config
                .get_replacement_followup("s", "c-1111111")
                .map(|followup| followup.phase)
        };

        // Unreadable: kept as it was.
        let mut config = followup_config(ReplacementFollowupPhase::CloseAttempted);
        let marker = only_marker(&config);
        assert_eq!(marker.kind, MarkerKind::ReplacementFollowup);
        let resolution = resolve(&repo, &mut config, &Provider::GitHub, &marker).unwrap();
        assert!(
            matches!(resolution, Resolution::Undetermined(_)),
            "{resolution:?}"
        );
        assert_eq!(
            phase(&config),
            Some(ReplacementFollowupPhase::CloseAttempted)
        );

        // The close took effect: the follow-up is finished.
        fake.github("CLOSED", HEAD, "main");
        let resolution = resolve(&repo, &mut config, &Provider::GitHub, &marker).unwrap();
        assert_eq!(resolution, Resolution::Completed);
        assert_eq!(phase(&config), None);

        // The close did not happen: back to pending, for sync to redo.
        fake.github("OPEN", HEAD, "main");
        let mut config = followup_config(ReplacementFollowupPhase::CloseAttempted);
        let resolution = resolve(&repo, &mut config, &Provider::GitHub, &marker).unwrap();
        assert_eq!(resolution, Resolution::NotApplied);
        assert_eq!(phase(&config), Some(ReplacementFollowupPhase::ClosePending));

        // The comment was posted: the close is next.
        let mut config = followup_config(ReplacementFollowupPhase::CommentAttempted);
        let body = followup_closing_comment(
            &Provider::GitHub,
            &config.get_replacement_followup("s", "c-1111111").unwrap(),
        );
        fake.file(
            "comments",
            &serde_json::json!([{"id": 1, "body": body}]).to_string(),
        );
        let resolution = resolve(&repo, &mut config, &Provider::GitHub, &marker).unwrap();
        assert_eq!(resolution, Resolution::Completed);
        assert_eq!(phase(&config), Some(ReplacementFollowupPhase::ClosePending));

        // The comment is absent: post it again.
        fake.file("comments", "[]");
        let mut config = followup_config(ReplacementFollowupPhase::CommentAttempted);
        let resolution = resolve(&repo, &mut config, &Provider::GitHub, &marker).unwrap();
        assert_eq!(resolution, Resolution::NotApplied);
        assert_eq!(
            phase(&config),
            Some(ReplacementFollowupPhase::CommentPending)
        );

        // The old review moved to another target: not ours to touch.
        fake.github("OPEN", HEAD, "release");
        let mut config = followup_config(ReplacementFollowupPhase::ClosePending);
        let resolution = resolve(&repo, &mut config, &Provider::GitHub, &marker).unwrap();
        assert!(
            matches!(resolution, Resolution::Undetermined(_)),
            "{resolution:?}"
        );
        assert_eq!(phase(&config), Some(ReplacementFollowupPhase::ClosePending));

        // The old review was merged meanwhile: nothing is owed any more.
        fake.github("MERGED", HEAD, "main");
        let resolution = resolve(&repo, &mut config, &Provider::GitHub, &marker).unwrap();
        assert_eq!(resolution, Resolution::Completed);
        assert_eq!(phase(&config), None);
    }

    /// T1-M1: a lost replacement create whose stack only the journal names
    /// is adopted with its mapping and its follow-up, never left untracked.
    #[cfg(unix)]
    #[test]
    fn review_creation_adopted_for_a_journal_only_stack_installs_mapping_and_followup() {
        let fake = ProviderFake::new();
        fake.file("user", "me\n");
        fake.file(
            "prlist",
            &serde_json::json!([listed(41, "main", HEAD, "me")]).to_string(),
        );
        let (_temp, repo) = repo();
        let mut config = creation_config_replacing(
            Some(HEAD),
            Some(ReplacedReview {
                number: 7,
                url: String::new(),
                source_branch: "u/old--c-1111111".into(),
                target_branch: "main".into(),
            }),
        );
        config.stacks.clear();
        let marker = only_marker(&config);
        let resolution = resolve(&repo, &mut config, &Provider::GitHub, &marker).unwrap();
        assert_eq!(resolution, Resolution::Completed);
        assert_eq!(config.get_mr_for_entry("s", "c-1111111"), Some(41));
        assert!(config
            .get_review_creation_intent("s", "c-1111111")
            .is_none());
        let followup = config.get_replacement_followup("s", "c-1111111").unwrap();
        assert_eq!(followup.old.number, 7);
        assert_eq!(followup.replacement_number, 41);
        assert_eq!(followup.operation_id, "op_create");
        assert_eq!(followup.phase, ReplacementFollowupPhase::CommentPending);
    }

    /// Review Focus 2: an old review closed or merged meanwhile clears the
    /// follow-up in every phase without listing its comments, and only a
    /// lost close (a close attempted, the review closed) is a `PrClosed`.
    #[cfg(unix)]
    #[test]
    fn replacement_followup_records_a_close_only_when_it_was_lost() {
        let fake = ProviderFake::new();
        let (_temp, repo) = repo();
        let closed = RemoteEffect::PrClosed {
            number: 41,
            url: String::new(),
        };
        for (state, phase, effect) in [
            (
                "CLOSED",
                ReplacementFollowupPhase::CloseAttempted,
                Some(closed.clone()),
            ),
            ("MERGED", ReplacementFollowupPhase::CloseAttempted, None),
            ("CLOSED", ReplacementFollowupPhase::ClosePending, None),
            ("CLOSED", ReplacementFollowupPhase::CommentPending, None),
            ("CLOSED", ReplacementFollowupPhase::CommentAttempted, None),
            ("MERGED", ReplacementFollowupPhase::CommentAttempted, None),
        ] {
            // A different head and base: a review no longer open is not
            // compared with its recorded source and target.
            fake.github(state, MOVED, "release");
            let mut config = followup_config(phase);
            let marker = only_marker(&config);
            let resolved = resolve_detailed(&repo, &mut config, &Provider::GitHub, marker).unwrap();
            assert_eq!(
                resolved.resolution,
                Resolution::Completed,
                "{state} {phase:?}"
            );
            assert_eq!(resolved.unrecorded, effect, "{state} {phase:?}");
            assert!(
                config.pending_remote_changes.is_empty(),
                "{state} {phase:?}"
            );
        }
    }

    /// R6: a lost close's `PrClosed` lands on the operation that made the
    /// replacement, on the checkpoint tagged `sync:create=<gg>`, after the
    /// create's own effect; the record's other checkpoints are untouched.
    #[cfg(unix)]
    #[test]
    fn lost_close_settles_its_close_on_the_creation_record() {
        let fake = ProviderFake::new();
        fake.github("CLOSED", MOVED, "release");
        let (_temp, repo) = repo();
        let created = RemoteEffect::PrCreated {
            number: 50,
            url: "https://example.test/50".into(),
        };
        let record = invocation(
            &repo,
            OP_CREATE,
            crate::operations::OperationKind::Sync,
            vec![
                checkpoint(&["sync"], true, vec![]),
                checkpoint(
                    &["sync", &creation_identity("c-1111111")],
                    true,
                    vec![created.clone()],
                ),
                checkpoint(&["sync"], false, vec![]),
            ],
        );
        let mut config = followup_config(ReplacementFollowupPhase::CloseAttempted);
        cite(&mut config, OP_CREATE);
        let marker = only_marker(&config);

        let resolved = resolve_detailed(&repo, &mut config, &Provider::GitHub, marker).unwrap();

        assert_eq!(resolved.resolution, Resolution::Completed);
        assert_eq!(resolved.unrecorded, None, "the record was found");
        assert!(config.pending_remote_changes.is_empty());
        let after = OperationStore::new(&crate::git::gg_dir(&repo))
            .load(OP_CREATE)
            .unwrap();
        let closed = RemoteEffect::PrClosed {
            number: 41,
            url: String::new(),
        };
        assert_eq!(
            after.checkpoints[1].remote_effects,
            vec![created, closed.clone()]
        );
        assert!(after.checkpoints[1].touched_remote);
        assert_eq!(after.checkpoints[0], record.checkpoints[0]);
        assert_eq!(after.checkpoints[2], record.checkpoints[2]);
        assert!(after.remote_effects.contains(&closed));
    }

    /// The id of the operation record the review tests' entries cite.
    const OP_CREATE: &str = "op_1_create";

    /// Point every journal entry at `operation_id`, whose record a test
    /// writes (the fixtures cite `op_create`, which has none).
    fn cite(config: &mut Config, operation_id: &str) {
        for change in &mut config.pending_remote_changes {
            change.source_operation_id = operation_id.to_string();
        }
    }

    /// Block `operation_id`'s record from being saved again: its temporary
    /// file's path is taken by a directory.
    fn obstruct_record(repo: &Repository, operation_id: &str) {
        std::fs::create_dir(
            crate::git::gg_dir(repo)
                .join("operations")
                .join(format!("{operation_id}.json.tmp")),
        )
        .unwrap();
    }

    /// A creation checkpoint of [`OP_CREATE`] for `c-1111111`, pending.
    fn creation_record(repo: &Repository) -> OperationRecord {
        invocation(
            repo,
            OP_CREATE,
            crate::operations::OperationKind::Sync,
            vec![checkpoint(
                &["sync", &creation_identity("c-1111111")],
                true,
                vec![],
            )],
        )
    }

    /// T3-M1: adopting a lost create changes the config (mapping, follow-up,
    /// entry removed) before its `PrCreated` is settled. When that settle
    /// fails, the resolution fails with the config exactly as it was.
    #[cfg(unix)]
    #[test]
    fn adopted_create_whose_settle_fails_leaves_the_config_as_it_was() {
        let fake = ProviderFake::new();
        fake.file("user", "me\n");
        fake.file(
            "prlist",
            &serde_json::json!([listed(41, "main", HEAD, "me")]).to_string(),
        );
        let (_temp, repo) = repo();
        let record = creation_record(&repo);
        obstruct_record(&repo, OP_CREATE);
        let mut config = creation_config_replacing(
            Some(HEAD),
            Some(ReplacedReview {
                number: 7,
                url: String::new(),
                source_branch: "u/old--c-1111111".into(),
                target_branch: "main".into(),
            }),
        );
        cite(&mut config, OP_CREATE);
        let before = serde_json::to_value(&config).unwrap();
        let marker = only_marker(&config);

        let error = resolve_detailed(&repo, &mut config, &Provider::GitHub, marker).unwrap_err();

        assert!(
            matches!(&error, GgError::DurabilityCheckpoint(message)
                if message.starts_with("failed to settle operation op_1_create after resolving its marker: ")),
            "{error}"
        );
        assert_eq!(serde_json::to_value(&config).unwrap(), before);
        assert!(config.get_mr_for_entry("s", "c-1111111").is_none());
        assert!(config.replacement_followups_of("s").is_empty());
        assert!(config
            .get_review_creation_intent("s", "c-1111111")
            .is_some());
        let after = OperationStore::new(&crate::git::gg_dir(&repo))
            .load(OP_CREATE)
            .unwrap();
        assert_eq!(after.status, OperationStatus::Pending);
        assert_eq!(
            after.checkpoints, record.checkpoints,
            "the blocked record is unchanged"
        );
    }

    /// T3-M1: a lost close found closed removes its follow-up before its
    /// `PrClosed` is settled. When that settle fails, the resolution fails
    /// with the follow-up still at `close`/attempted.
    #[cfg(unix)]
    #[test]
    fn lost_close_whose_settle_fails_leaves_the_config_as_it_was() {
        let fake = ProviderFake::new();
        fake.github("CLOSED", MOVED, "release");
        let (_temp, repo) = repo();
        let record = creation_record(&repo);
        obstruct_record(&repo, OP_CREATE);
        let mut config = followup_config(ReplacementFollowupPhase::CloseAttempted);
        cite(&mut config, OP_CREATE);
        let before = serde_json::to_value(&config).unwrap();
        let marker = only_marker(&config);

        let error = resolve_detailed(&repo, &mut config, &Provider::GitHub, marker).unwrap_err();

        assert!(
            matches!(&error, GgError::DurabilityCheckpoint(message)
                if message.starts_with("failed to settle operation op_1_create after resolving its marker: ")),
            "{error}"
        );
        assert_eq!(serde_json::to_value(&config).unwrap(), before);
        assert_eq!(
            config
                .get_replacement_followup("s", "c-1111111")
                .unwrap()
                .phase,
            ReplacementFollowupPhase::CloseAttempted
        );
        let after = OperationStore::new(&crate::git::gg_dir(&repo))
            .load(OP_CREATE)
            .unwrap();
        assert_eq!(after.status, OperationStatus::Pending);
        assert_eq!(
            after.checkpoints, record.checkpoints,
            "the blocked record is unchanged"
        );
    }

    /// A step never sent resolves as not applied from the old review alone:
    /// its comments are not listed (the listing would fail here).
    #[cfg(unix)]
    #[test]
    fn planned_followup_step_is_not_applied_without_listing_comments() {
        let fake = ProviderFake::new();
        let (_temp, repo) = repo();
        fake.github("OPEN", HEAD, "main");
        for phase in [
            ReplacementFollowupPhase::CommentPending,
            ReplacementFollowupPhase::ClosePending,
        ] {
            let mut config = followup_config(phase);
            let before = config.pending_remote_changes.clone();
            let marker = only_marker(&config);
            let resolution = resolve(&repo, &mut config, &Provider::GitHub, &marker).unwrap();
            assert_eq!(resolution, Resolution::NotApplied, "{phase:?}");
            assert_eq!(config.pending_remote_changes, before, "{phase:?}");
        }
        // An attempted comment does list them, and an unreadable listing is
        // undetermined with the entry kept.
        let mut config = followup_config(ReplacementFollowupPhase::CommentAttempted);
        let before = config.pending_remote_changes.clone();
        let marker = only_marker(&config);
        let resolution = resolve(&repo, &mut config, &Provider::GitHub, &marker).unwrap();
        assert!(
            matches!(&resolution, Resolution::Undetermined(reason)
                if reason.starts_with("comments on #41 could not be read (")),
            "{resolution:?}"
        );
        assert_eq!(config.pending_remote_changes, before);
    }

    /// A work tree whose `origin` is a fresh bare repository holding `branch`
    /// at the returned commit when `present`.
    fn repo_with_origin(branch: &str, present: bool) -> (tempfile::TempDir, Repository, String) {
        let (temp, repo) = repo();
        let remote = temp.path().join("remote.git");
        Repository::init_bare(&remote).unwrap();
        repo.remote("origin", remote.to_str().unwrap()).unwrap();
        let oid = commit(&repo, "entry");
        if present {
            let status = std::process::Command::new("git")
                .arg("-C")
                .arg(temp.path())
                .args([
                    "push",
                    "-q",
                    "origin",
                    &format!("{oid}:refs/heads/{branch}"),
                ])
                .status()
                .unwrap();
            assert!(status.success());
        }
        (temp, repo, oid.to_string())
    }

    fn deletion_config(oid: &str, state: RemoteBranchDeletionState) -> Config {
        let mut config = Config::default();
        config.push_remote_deletion(&PendingRemoteBranchDeletion {
            remote: "origin".into(),
            branch: "u/s--c-1111111".into(),
            expected_oid: oid.into(),
            source_operation_id: "op_drop".into(),
            gitlab_land_authorization: None,
            landed_review: None,
            landed_entry_oid: None,
            state,
        });
        config
    }

    #[test]
    fn remote_deletion_completed_when_branch_absent() {
        let (_temp, repo, oid) = repo_with_origin("u/s--c-1111111", false);
        for state in [
            RemoteBranchDeletionState::Pending,
            RemoteBranchDeletionState::Deleting,
        ] {
            let mut config = deletion_config(&oid, state);
            let marker = only_marker(&config);
            assert_eq!(marker.kind, MarkerKind::RemoteDeletion);
            let resolved = resolve_remote_deletions(&repo, &mut config, |_| true);
            assert_eq!(resolved, vec![(marker, Resolution::Completed)]);
            assert!(config.remote_deletions().is_empty());
        }
    }

    #[test]
    fn malformed_remote_deletion_is_listed_undetermined_and_discardable() {
        let (_temp, repo, oid) = repo_with_origin("u/s--c-1111111", true);
        let mut config = deletion_config(&oid, RemoteBranchDeletionState::Pending);
        config.pending_remote_changes[0].expected = serde_json::json!({});
        let marker = only_marker(&config);
        assert_eq!(marker.kind, MarkerKind::RemoteDeletion);
        assert_eq!(marker.key, "u/s--c-1111111");
        let resolved = resolve_remote_deletions(&repo, &mut config, |_| true);
        assert!(
            matches!(&resolved[..], [(_, Resolution::Undetermined(reason))] if reason.contains("missing oid")),
            "{resolved:?}"
        );
        assert_eq!(
            config.pending_remote_changes.len(),
            1,
            "kept until discarded"
        );
        assert!(discard(&mut config, &marker));
        assert!(config.pending_remote_changes.is_empty());
    }

    #[test]
    fn remote_deletion_present_is_retried_unless_it_moved() {
        let (_temp, repo, oid) = repo_with_origin("u/s--c-1111111", true);
        let mut config = deletion_config(&oid, RemoteBranchDeletionState::Pending);
        let resolved = resolve_remote_deletions(&repo, &mut config, |_| true);
        assert_eq!(resolved[0].1, Resolution::NotApplied);
        assert_eq!(config.remote_deletions().len(), 1);

        // A lost attempt with the branch still at the expected OID did not
        // delete it (the push is leased on that OID): back to `pending`.
        let mut config = deletion_config(&oid, RemoteBranchDeletionState::Deleting);
        let resolved = resolve_remote_deletions(&repo, &mut config, |_| true);
        assert_eq!(resolved[0].1, Resolution::NotApplied);
        assert_eq!(
            config.remote_deletions()[0].state,
            RemoteBranchDeletionState::Pending
        );

        // At another OID, the lost attempt may have deleted it before someone
        // pushed again: undetermined, kept as it was.
        let mut config = deletion_config(HEAD, RemoteBranchDeletionState::Deleting);
        let resolved = resolve_remote_deletions(&repo, &mut config, |_| true);
        assert!(
            matches!(&resolved[0].1, Resolution::Undetermined(reason) if reason.contains("uncertain prior outcome")),
            "{resolved:?}"
        );
        assert_eq!(
            config.remote_deletions()[0].state,
            RemoteBranchDeletionState::Deleting
        );

        // Deletions of other stacks' branches are left alone.
        let resolved = resolve_remote_deletions(&repo, &mut config, |_| false);
        assert!(resolved.is_empty());
    }

    /// A land intent is its own authority: recovering a lost delete puts it
    /// back to `pending` without settling the merged Land record it cites (or
    /// failing when it cites none).
    #[test]
    fn lost_land_intent_delete_leaves_the_land_record_unsettled() {
        let (_temp, repo, oid) = repo_with_origin("u/s--c-1111111", true);
        let merged = RemoteEffect::PrMerged {
            number: 42,
            url: "https://example/42".into(),
        };
        // The single Land segment that merged review 42 (its finished merge
        // segment, as `begin_land_segment` writes it).
        let mut record =
            crate::operations::tests::make_record(crate::operations::OperationKind::Land, 1);
        record.id = "op_1_land".into();
        record.status = OperationStatus::Pending;
        record.remote_effects = vec![merged];
        record.touched_remote = true;
        OperationStore::new(&crate::git::gg_dir(&repo))
            .save(&record)
            .unwrap();
        for source in ["op_1_land", ""] {
            let mut config = deletion_config(&oid, RemoteBranchDeletionState::Deleting);
            let mut intent = config.remote_deletions().remove(0);
            intent.landed_review = Some(42);
            intent.landed_entry_oid = Some("a".repeat(40));
            intent.source_operation_id = source.into();
            config.retain_remote_deletions(|_| false);
            config.push_remote_deletion(&intent);
            let resolved = resolve_remote_deletions(&repo, &mut config, |_| true);
            assert_eq!(resolved[0].1, Resolution::NotApplied, "{source:?}");
            assert_eq!(
                config.remote_deletions()[0].state,
                RemoteBranchDeletionState::Pending,
                "{source:?}"
            );
            // The merged stack commit stays with its deletion entry.
            assert_eq!(
                config.remote_deletions()[0].landed_entry_oid,
                Some("a".repeat(40)),
                "{source:?}"
            );
            let after = OperationStore::new(&crate::git::gg_dir(&repo))
                .load("op_1_land")
                .unwrap();
            assert_eq!(after.status, OperationStatus::Pending, "{source:?}");
            assert_eq!(after.refs_after, record.refs_after, "{source:?}");
        }
    }

    #[test]
    fn remote_deletion_unreadable_remote_is_undetermined() {
        let (_temp, repo) = repo();
        repo.remote("origin", "/nonexistent/remote.git").unwrap();
        let mut config = deletion_config(HEAD, RemoteBranchDeletionState::Pending);
        let resolved = resolve_remote_deletions(&repo, &mut config, |_| true);
        assert!(
            matches!(resolved[0].1, Resolution::Undetermined(_)),
            "{resolved:?}"
        );
        assert_eq!(config.remote_deletions().len(), 1);
    }

    /// Maintenance of a merged entry whose mapping Land has not retired yet.
    fn maintenance_config(progress: serde_json::Value) -> Config {
        let mut config = Config::default();
        let stack = config.get_or_create_stack("s");
        stack.mrs.insert("c-merged".into(), 40);
        stack
            .land_maintenance
            .insert("c-merged".into(), serde_json::from_value(progress).unwrap());
        // As loading does: v0.10.13 steps move into the journal.
        crate::land_maintenance::translate_legacy_maintenance(&mut config);
        config
    }

    /// v0.10.13 maintenance shapes for reconcile parity: `(name, config)`.
    /// Stack `s`, merged entry `c-merged` (review 40) unless noted.
    fn legacy_maintenance_shapes() -> Vec<(&'static str, Config)> {
        let retarget = |state: &str| {
            serde_json::json!({
                "state": state, "operation_id": "op_r", "target_base": "main",
                "source_branch": "u/s--c-1111111", "previous_base": "u/s--c-merged"
            })
        };
        let push = |state: &str| {
            serde_json::json!({"state": state, "operation_id": "op_p",
                "pushed_oid": if state == "completed" { Some(HEAD) } else { None }})
        };
        let rebase = |state: &str, branch: &str| {
            serde_json::json!({"state": state, "operation_id": "op_l", "branch": branch,
                "previous_oid": "1111111111111111111111111111111111111111",
                "rebased_oid": HEAD})
        };
        let mut shapes = vec![
            (
                "retarget-only",
                maintenance_config(serde_json::json!({"merged_mr": 40,
                    "retargets": {"41": retarget("attempted")},
                    "pushes": {"u/s--c-2222222": push("completed")}})),
            ),
            (
                "push-only",
                maintenance_config(serde_json::json!({"merged_mr": 40,
                    "pushes": {"u/s--c-2222222": push("attempted")},
                    "local_rebases": {"u/s--c-2222222": rebase("completed", "u/s--c-2222222")}})),
            ),
            (
                "retarget-push-and-rebase",
                maintenance_config(serde_json::json!({"merged_mr": 40,
                    "retargets": {"41": retarget("attempted"), "43": retarget("attempted")},
                    "pushes": {"u/s--c-2222222": push("attempted")},
                    "local_rebases": {
                        "u/s--c-2222222": rebase("completed", "u/s--c-2222222"),
                        "u/s--c-3333333": rebase("attempted", "u/s--c-3333333")}})),
            ),
            (
                "completed-local-rebases",
                maintenance_config(serde_json::json!({"merged_mr": 40,
                    "retargets": {"41": retarget("completed")},
                    "local_rebases": {"u/s--c-2222222": rebase("completed", "u/s--c-2222222")}})),
            ),
            (
                "finished",
                maintenance_config(serde_json::json!({"merged_mr": 40,
                    "retargets": {"41": retarget("completed")},
                    "pushes": {"u/s--c-2222222": push("completed")}})),
            ),
            (
                "finished-with-attempted-retarget",
                maintenance_config(serde_json::json!({"merged_mr": 40,
                    "retargets": {"41": retarget("attempted")}})),
            ),
            (
                "steps-only",
                maintenance_config(serde_json::json!({"merged_mr": 40,
                    "retargets": {"41": retarget("attempted")},
                    "pushes": {"u/s--c-2222222": push("attempted")}})),
            ),
        ];
        for (name, config) in &mut shapes {
            if name.starts_with("finished") {
                config.get_or_create_stack("s").mrs.clear();
            }
        }
        // Two merged entries in one stack, listed in key order.
        let mut two = maintenance_config(serde_json::json!({"merged_mr": 40,
            "pushes": {"u/s--c-2222222": push("attempted")}}));
        let stack = two.get_or_create_stack("s");
        stack.mrs.insert("c-earlier".into(), 39);
        stack.land_maintenance.insert(
            "c-earlier".into(),
            serde_json::from_value(serde_json::json!({"merged_mr": 39,
                "retargets": {"40": retarget("attempted")}}))
            .unwrap(),
        );
        shapes.push(("two-merged-entries", two));
        shapes.push((
            "local-rebase-only",
            maintenance_config(serde_json::json!({"merged_mr": 40,
                "local_rebases": {"u/s--c-3333333": rebase("attempted", "u/s--c-3333333")}})),
        ));
        // Mapped progress with only completed remote steps: nothing pending.
        shapes.push((
            "completed-only",
            maintenance_config(serde_json::json!({"merged_mr": 40,
                "retargets": {"41": retarget("completed")},
                "pushes": {"u/s--c-2222222": push("completed")}})),
        ));
        shapes
    }

    fn listing(config: &Config) -> Vec<(String, &'static str, String, Option<u64>, String)> {
        list_markers(config)
            .into_iter()
            .map(|m| (m.stack, m.kind.name(), m.key, m.review, m.summary))
            .collect()
    }

    /// The listing main's code (v0.10.13 layout) gives for each legacy
    /// shape, recorded before maintenance moved onto the journal. Reconcile
    /// output must not change, before or after the legacy steps are
    /// translated into journal entries.
    #[test]
    fn land_maintenance_markers_match_legacy_listing() {
        let marker = |key: &str, review: u64, summary: &str| {
            (
                "s".to_string(),
                "land_maintenance",
                key.to_string(),
                Some(review),
                summary.to_string(),
            )
        };
        let after_40 = |what: &str| {
            marker(
                "c-merged",
                40,
                &format!("post-merge maintenance after #40 ({what})"),
            )
        };
        let expected = [
            ("retarget-only", vec![after_40("retarget of #41")]),
            ("push-only", vec![after_40("push of u/s--c-2222222")]),
            (
                "retarget-push-and-rebase",
                vec![after_40(
                    "local rebase of u/s--c-3333333, push of u/s--c-2222222, retarget of #41, retarget of #43",
                )],
            ),
            ("completed-local-rebases", vec![after_40("completed local rebases")]),
            (
                "finished",
                vec![marker("c-merged", 40, "finished post-merge maintenance after #40")],
            ),
            ("finished-with-attempted-retarget", vec![after_40("retarget of #41")]),
            ("steps-only", vec![after_40("push of u/s--c-2222222, retarget of #41")]),
            (
                "two-merged-entries",
                vec![
                    marker("c-earlier", 39, "post-merge maintenance after #39 (retarget of #40)"),
                    after_40("push of u/s--c-2222222"),
                ],
            ),
            ("local-rebase-only", vec![after_40("local rebase of u/s--c-3333333")]),
            ("completed-only", vec![]),
        ];
        let shapes = legacy_maintenance_shapes();
        assert_eq!(shapes.len(), expected.len());
        for ((name, mut config), (expected_name, expected)) in shapes.into_iter().zip(expected) {
            assert_eq!(name, expected_name);
            assert_eq!(listing(&config), expected, "legacy {name}");
            crate::land_maintenance::translate_legacy_maintenance(&mut config);
            assert_eq!(listing(&config), expected, "migrated {name}");
            if name == "steps-only" {
                // Steps only in the journal still make one marker per merged
                // entry, with the merged review.
                assert_eq!(config.pending_remote_changes.len(), 2);
                config.get_or_create_stack("s").land_maintenance.clear();
                assert_eq!(listing(&config), expected, "journal-only {name}");
                // Also when the stack has no config left at all.
                config.stacks.clear();
                assert_eq!(listing(&config), expected, "stackless {name}");
            }
        }
    }

    #[test]
    fn discard_land_maintenance_drops_journal_steps_and_attempted_rebases() {
        let (_, mut config) = legacy_maintenance_shapes()
            .into_iter()
            .find(|(name, _)| *name == "retarget-push-and-rebase")
            .unwrap();
        crate::land_maintenance::translate_legacy_maintenance(&mut config);
        // Another merged entry's step is not touched.
        let other = crate::land_maintenance::MaintenanceStep::Push {
            merged_entry: "c-other".into(),
            merged_mr: 39,
            branch: "u/s--c-4444444".into(),
            oid: None,
            lease: None,
        };
        let other = crate::journal::RemoteChange::from((
            "s",
            &other,
            crate::journal::ChangeState::Attempted,
            "op_other",
        ));
        config.pending_remote_changes.push(other.clone());
        assert_eq!(config.pending_remote_changes.len(), 4);
        let marker = list_markers(&config)
            .into_iter()
            .find(|marker| marker.key == "c-merged")
            .unwrap();
        assert!(discard(&mut config, &marker));
        assert_eq!(config.pending_remote_changes, vec![other.clone()]);
        let progress = &config.stacks["s"].land_maintenance["c-merged"];
        assert_eq!(
            progress.local_rebases.keys().collect::<Vec<_>>(),
            ["u/s--c-2222222"],
            "completed local rebases are kept"
        );
        // Mapped progress with only completed rebases still lists.
        assert_eq!(
            listing(&config)
                .into_iter()
                .filter(|marker| marker.2 == "c-merged")
                .map(|marker| marker.4)
                .collect::<Vec<_>>(),
            ["post-merge maintenance after #40 (completed local rebases)"]
        );

        // Once the merged entry is retired, discard removes the progress.
        config.get_or_create_stack("s").mrs.remove("c-merged");
        let marker = list_markers(&config)
            .into_iter()
            .find(|marker| marker.key == "c-merged")
            .unwrap();
        assert!(discard(&mut config, &marker));
        assert!(!config.stacks["s"].land_maintenance.contains_key("c-merged"));

        // A merged entry whose steps are only in the journal, in a stack
        // with no config: discard removes them.
        config.stacks.clear();
        let marker = only_marker(&config);
        assert_eq!((marker.key.as_str(), marker.review), ("c-other", Some(39)));
        assert!(discard(&mut config, &marker));
        assert!(config.pending_remote_changes.is_empty());
        assert!(!discard(&mut config, &marker));
    }

    /// R12: discarding a stack's `land_maintenance` marker clears every
    /// `land_rebase_origins` chain of that stack, also when the marker's
    /// steps are only in the journal; another stack's chains are kept.
    #[test]
    fn discard_land_maintenance_clears_the_stacks_rebase_origins() {
        let origin = |entry: &str| crate::config::LandRebaseOrigin {
            entry_oid: entry.to_string(),
            rebased_oid: Some(HEAD.to_string()),
        };
        let (_, mut config) = legacy_maintenance_shapes()
            .into_iter()
            .find(|(name, _)| *name == "retarget-push-and-rebase")
            .unwrap();
        crate::land_maintenance::translate_legacy_maintenance(&mut config);
        let chains = |config: &mut Config, stack: &str| {
            let origins = &mut config.get_or_create_stack(stack).land_rebase_origins;
            origins.insert("u/s--c-2222222".into(), origin("a"));
            origins.insert("u/s--c-3333333".into(), origin("b"));
        };
        chains(&mut config, "s");
        chains(&mut config, "t");
        let marker = list_markers(&config)
            .into_iter()
            .find(|marker| marker.key == "c-merged")
            .unwrap();
        assert!(discard(&mut config, &marker));
        assert!(config.stacks["s"].land_rebase_origins.is_empty());
        assert_eq!(config.stacks["t"].land_rebase_origins.len(), 2);

        // Steps only in the journal: the stack has no progress record.
        let (_, mut config) = legacy_maintenance_shapes()
            .into_iter()
            .find(|(name, _)| *name == "retarget-push-and-rebase")
            .unwrap();
        crate::land_maintenance::translate_legacy_maintenance(&mut config);
        config.get_or_create_stack("s").land_maintenance.clear();
        chains(&mut config, "s");
        let marker = list_markers(&config)
            .into_iter()
            .find(|marker| marker.key == "c-merged")
            .unwrap();
        assert!(discard(&mut config, &marker));
        assert!(config.stacks["s"].land_rebase_origins.is_empty());
    }

    fn caller_checkout_json() -> serde_json::Value {
        serde_json::json!({
            "git_dir": "/repo/.git",
            "head": {"kind": "attached", "reference": "refs/heads/u/s", "oid": HEAD},
            "left_on": "refs/heads/u/s--c-3333333"
        })
    }

    /// The saved checkout changes no listing, and discarding the marker
    /// drops it with the attempted steps.
    #[test]
    fn discard_clears_caller_checkout() {
        let rebase = serde_json::json!({"state": "attempted", "operation_id": "op_l",
            "branch": "u/s--c-3333333",
            "previous_oid": "1111111111111111111111111111111111111111"});
        let plain = maintenance_config(serde_json::json!({"merged_mr": 40,
            "local_rebases": {"u/s--c-3333333": rebase.clone()}}));
        let mut config = maintenance_config(serde_json::json!({"merged_mr": 40,
            "local_rebases": {"u/s--c-3333333": rebase},
            "caller_checkout": caller_checkout_json()}));
        assert!(config.stacks["s"].land_maintenance["c-merged"]
            .caller_checkout
            .is_some());
        assert_eq!(listing(&config), listing(&plain));

        let marker = only_marker(&config);
        assert!(discard(&mut config, &marker));
        assert_eq!(
            config.stacks["s"].land_maintenance["c-merged"].caller_checkout,
            None
        );
    }

    /// A progress record holding only a saved checkout is not listed;
    /// `--discard-pending` drops it, and drops the saved checkout of a
    /// record whose marker it does not discard.
    #[test]
    fn discard_caller_checkouts_drops_every_saved_checkout() {
        let mut config = maintenance_config(serde_json::json!({"merged_mr": 40,
            "caller_checkout": caller_checkout_json()}));
        assert!(list_markers(&config).is_empty());
        assert!(discard_caller_checkouts(&mut config));
        assert!(config.stacks["s"].land_maintenance.is_empty());
        assert!(!discard_caller_checkouts(&mut config));

        let mut listed = maintenance_config(serde_json::json!({"merged_mr": 40,
            "local_rebases": {"u/s--c-3333333": {"state": "completed", "operation_id": "op_l",
                "branch": "u/s--c-3333333",
                "previous_oid": "1111111111111111111111111111111111111111",
                "rebased_oid": HEAD}},
            "caller_checkout": caller_checkout_json()}));
        assert!(discard_caller_checkouts(&mut listed));
        let progress = &listed.stacks["s"].land_maintenance["c-merged"];
        assert_eq!(progress.caller_checkout, None);
        assert_eq!(progress.local_rebases.len(), 1, "the rebases are kept");
    }

    #[test]
    fn finished_maintenance_of_a_retired_entry_is_cleared() {
        let (_temp, repo) = repo();
        let mut config =
            maintenance_config(serde_json::json!({"merged_mr": 40, "retargets": {"41": {
                "state": "completed", "operation_id": "op_r", "target_base": "main",
                "source_branch": "u/s--c-1111111", "previous_base": "u/s--c-merged"
            }}}));
        assert!(
            list_markers(&config).is_empty(),
            "mapped progress is still in use"
        );
        config.get_or_create_stack("s").mrs.clear();
        let marker = only_marker(&config);
        assert_eq!(marker.kind, MarkerKind::LandMaintenance);
        let resolution = resolve(&repo, &mut config, &Provider::GitHub, &marker).unwrap();
        assert_eq!(resolution, Resolution::Completed);
        assert!(config.stacks["s"].land_maintenance.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn land_maintenance_retarget_completed_when_forge_base_matches() {
        let fake = ProviderFake::new();
        let (_temp, repo) = repo();
        let retarget = serde_json::json!({"merged_mr": 40, "retargets": {"41": {
            "state": "attempted", "operation_id": "op_r", "target_base": "main",
            "source_branch": "u/s--c-1111111", "previous_base": "u/s--c-merged"
        }}});

        fake.github("OPEN", HEAD, "main");
        let mut config = maintenance_config(retarget.clone());
        let marker = only_marker(&config);
        assert_eq!(marker.kind, MarkerKind::LandMaintenance);
        let resolution = resolve(&repo, &mut config, &Provider::GitHub, &marker).unwrap();
        assert_eq!(resolution, Resolution::Completed);
        // The settled step leaves the journal; the progress of the mapped
        // entry stays for Land.
        assert!(config.pending_remote_changes.is_empty());
        assert_eq!(
            config.stacks["s"].land_maintenance["c-merged"].merged_mr,
            40
        );
        assert!(list_markers(&config).is_empty());

        // Still on the old base: the step is dropped so Land redoes it.
        fake.github("OPEN", HEAD, "u/s--c-merged");
        let mut config = maintenance_config(retarget);
        let marker = only_marker(&config);
        let resolution = resolve(&repo, &mut config, &Provider::GitHub, &marker).unwrap();
        assert_eq!(resolution, Resolution::NotApplied);
        assert!(config.pending_remote_changes.is_empty());
        assert!(list_markers(&config).is_empty());

        // A v0.10.13 step without its target base never matches the forge,
        // as before: not applied.
        fake.github("OPEN", HEAD, "main");
        let mut config = maintenance_config(serde_json::json!({"merged_mr": 40, "retargets": {
            "41": {"state": "attempted", "operation_id": "op_r"}
        }}));
        let marker = only_marker(&config);
        let resolution = resolve(&repo, &mut config, &Provider::GitHub, &marker).unwrap();
        assert_eq!(resolution, Resolution::NotApplied);
        assert!(config.pending_remote_changes.is_empty());
    }

    fn commit(repo: &Repository, message: &str) -> git2::Oid {
        let sig = git2::Signature::now("Test", "test@example.com").unwrap();
        let tree = repo
            .find_tree(repo.treebuilder(None).unwrap().write().unwrap())
            .unwrap();
        repo.commit(None, &sig, &sig, message, &tree, &[]).unwrap()
    }

    #[test]
    fn land_maintenance_local_rebase_ignores_unrelated_branches() {
        let (_temp, repo) = repo();
        let previous = commit(&repo, "previous");
        let rebased = commit(&repo, "rebased");
        let unrelated = commit(&repo, "unrelated");
        repo.reference("refs/heads/u/s--c-2222222", rebased, true, "t")
            .unwrap();
        repo.reference("refs/heads/u/other", unrelated, true, "t")
            .unwrap();
        let progress = serde_json::json!({"merged_mr": 40, "local_rebases": {"u/s--c-2222222": {
            "state": "attempted", "operation_id": "op_l", "branch": "u/s--c-2222222",
            "previous_oid": previous.to_string()
        }}});
        let mut config = maintenance_config(progress.clone());
        let marker = only_marker(&config);
        let resolution = resolve(&repo, &mut config, &Provider::GitHub, &marker).unwrap();
        assert_eq!(resolution, Resolution::Completed);
        let rebase =
            &config.stacks["s"].land_maintenance["c-merged"].local_rebases["u/s--c-2222222"];
        assert_eq!(rebase.state, LandMaintenanceMutationState::Completed);
        assert_eq!(rebase.rebased_oid, Some(rebased.to_string()));

        // Still at the pre-rebase tip: not applied, dropped so Land redoes it.
        repo.reference("refs/heads/u/s--c-2222222", previous, true, "t")
            .unwrap();
        let mut config = maintenance_config(progress);
        let marker = only_marker(&config);
        let resolution = resolve(&repo, &mut config, &Provider::GitHub, &marker).unwrap();
        assert_eq!(resolution, Resolution::NotApplied);
        assert!(config.stacks["s"].land_maintenance["c-merged"]
            .local_rebases
            .is_empty());
    }

    #[test]
    fn land_maintenance_stale_completed_rebase_is_dropped() {
        let (_temp, repo) = repo();
        let previous = commit(&repo, "previous");
        let rebased = commit(&repo, "rebased");
        let rewritten = commit(&repo, "rewritten by the user");
        let progress = serde_json::json!({"merged_mr": 40,
        "local_rebases": {"u/s--c-2222222": {
            "state": "completed", "operation_id": "op_l", "branch": "u/s--c-2222222",
            "previous_oid": previous.to_string(), "rebased_oid": rebased.to_string()
        }}});

        // Still at the rebased tip: kept as the cursor Land resumes from.
        repo.reference("refs/heads/u/s--c-2222222", rebased, true, "t")
            .unwrap();
        let mut config = maintenance_config(progress.clone());
        let marker = only_marker(&config);
        resolve(&repo, &mut config, &Provider::GitHub, &marker).unwrap();
        let kept = &config.stacks["s"].land_maintenance["c-merged"];
        assert_eq!(kept.local_rebases.len(), 1);

        // Rewritten since (amend + sync): the rebase is dropped.
        repo.reference("refs/heads/u/s--c-2222222", rewritten, true, "t")
            .unwrap();
        let mut config = maintenance_config(progress);
        let marker = only_marker(&config);
        resolve(&repo, &mut config, &Provider::GitHub, &marker).unwrap();
        let dropped = &config.stacks["s"].land_maintenance["c-merged"];
        assert!(dropped.local_rebases.is_empty());
    }

    #[test]
    fn land_maintenance_local_rebase_in_another_worktree_is_undetermined() {
        let (_temp, repo) = repo();
        let previous = commit(&repo, "previous");
        let moved = commit(&repo, "mid-rebase");
        repo.reference("refs/heads/u/s--c-2222222", moved, true, "t")
            .unwrap();
        let other = repo.commondir().join("worktrees/other/rebase-merge");
        std::fs::create_dir_all(&other).unwrap();
        std::fs::write(other.join("head-name"), "refs/heads/u/s--c-2222222\n").unwrap();
        let mut config = maintenance_config(serde_json::json!({"merged_mr": 40,
        "local_rebases": {"u/s--c-2222222": {
            "state": "attempted", "operation_id": "op_l", "branch": "u/s--c-2222222",
            "previous_oid": previous.to_string()
        }}}));
        let marker = only_marker(&config);
        let resolution = resolve(&repo, &mut config, &Provider::GitHub, &marker).unwrap();
        assert!(
            matches!(&resolution, Resolution::Undetermined(reason) if reason.contains("being rebased")),
            "{resolution:?}"
        );
        assert_eq!(
            config.stacks["s"].land_maintenance["c-merged"].local_rebases["u/s--c-2222222"].state,
            LandMaintenanceMutationState::Attempted
        );

        // Another branch being rebased elsewhere does not matter.
        std::fs::write(other.join("head-name"), "refs/heads/u/unrelated\n").unwrap();
        let resolution = resolve(&repo, &mut config, &Provider::GitHub, &marker).unwrap();
        assert_eq!(resolution, Resolution::Completed);
    }

    #[test]
    fn land_maintenance_local_rebase_of_a_deleted_branch_records_it_absent() {
        let (_temp, repo) = repo();
        let previous = commit(&repo, "previous");
        let branch_ref = "refs/heads/u/s--c-2222222";
        let mut record =
            crate::operations::tests::make_record(crate::operations::OperationKind::Land, 1);
        record.status = OperationStatus::Pending;
        record.refs_after = Vec::new();
        record.refs_before = vec![
            crate::operations::RefSnapshot {
                name: branch_ref.into(),
                target: Some(previous.to_string()),
                is_head: false,
                head_symbolic: None,
            },
            crate::operations::RefSnapshot {
                name: "HEAD".into(),
                target: Some(previous.to_string()),
                is_head: true,
                head_symbolic: None,
            },
        ];
        let store = OperationStore::new(&crate::git::gg_dir(&repo));
        store.save(&record).unwrap();
        let mut config = maintenance_config(serde_json::json!({"merged_mr": 40,
        "local_rebases": {"u/s--c-2222222": {
            "state": "attempted", "operation_id": record.id, "branch": "u/s--c-2222222",
            "previous_oid": previous.to_string()
        }}}));
        let marker = only_marker(&config);
        let resolution = resolve(&repo, &mut config, &Provider::GitHub, &marker).unwrap();
        assert_eq!(resolution, Resolution::NotApplied);
        let settled = store.load(&record.id).unwrap();
        assert_eq!(settled.status, OperationStatus::Committed);
        let branch = settled
            .refs_after
            .iter()
            .find(|snapshot| snapshot.name == branch_ref)
            .unwrap();
        assert_eq!(branch.target, None, "the deleted branch is recorded absent");
    }

    /// A marker cites the invocation record; only the checkpoint open when the
    /// command stopped (the last) is settled. Earlier checkpoints, and the
    /// remote state they hold in the aggregate, are left as recorded.
    #[test]
    fn settling_a_multi_checkpoint_record_settles_only_its_open_checkpoint() {
        use crate::operations::RefSnapshot;
        let (_temp, repo) = repo();
        let previous = commit(&repo, "previous");
        let branch_ref = "refs/heads/u/s--c-2222222";
        let snapshot = |target: Option<String>| {
            vec![
                RefSnapshot {
                    name: branch_ref.into(),
                    target: target.clone(),
                    is_head: false,
                    head_symbolic: None,
                },
                RefSnapshot {
                    name: "HEAD".into(),
                    target,
                    is_head: true,
                    head_symbolic: None,
                },
            ]
        };
        let merged = RemoteEffect::PrMerged {
            number: 40,
            url: "https://example/40".into(),
        };
        let mut record =
            crate::operations::tests::make_record(crate::operations::OperationKind::Land, 1);
        record.status = OperationStatus::Pending;
        record.checkpoints = vec![
            Checkpoint {
                label: "land:direct_merge".into(),
                args: vec!["land".into(), "land:direct_merge".into()],
                refs_before: snapshot(Some(previous.to_string())),
                refs_after: snapshot(Some(previous.to_string())),
                remote_effects: vec![merged.clone()],
                touched_remote: true,
                created_at_ms: 1,
            },
            Checkpoint {
                label: "land:local_rebase".into(),
                args: vec![
                    "land".into(),
                    "land:local_rebase".into(),
                    "land:branch=u/s--c-2222222".into(),
                ],
                refs_before: snapshot(Some(previous.to_string())),
                refs_after: Vec::new(),
                remote_effects: Vec::new(),
                touched_remote: false,
                created_at_ms: 2,
            },
        ];
        record.refs_before = record.checkpoints[0].refs_before.clone();
        record.refs_after = Vec::new();
        record.remote_effects = vec![merged.clone()];
        record.touched_remote = true;
        let store = OperationStore::new(&crate::git::gg_dir(&repo));
        store.save(&record).unwrap();
        let mut config = maintenance_config(serde_json::json!({"merged_mr": 40,
        "local_rebases": {"u/s--c-2222222": {
            "state": "attempted", "operation_id": record.id, "branch": "u/s--c-2222222",
            "previous_oid": previous.to_string()
        }}}));
        let marker = only_marker(&config);

        let resolution = resolve(&repo, &mut config, &Provider::GitHub, &marker).unwrap();

        assert_eq!(resolution, Resolution::NotApplied);
        let settled = store.load(&record.id).unwrap();
        assert_eq!(settled.status, OperationStatus::Committed);
        assert_eq!(settled.checkpoints[0], record.checkpoints[0]);
        let open = &settled.checkpoints[1];
        assert!(!open.touched_remote);
        let branch = open
            .refs_after
            .iter()
            .find(|snapshot| snapshot.name == branch_ref)
            .unwrap();
        assert_eq!(branch.target, None, "the deleted branch is recorded absent");
        // The aggregate keeps the earlier merge: never locally undoable.
        assert!(settled.touched_remote);
        assert_eq!(settled.remote_effects, vec![merged]);
        assert_eq!(settled.refs_after, open.refs_after);
        assert!(!settled.is_undoable_locally());
    }

    fn checkpoint(args: &[&str], touched: bool, effects: Vec<RemoteEffect>) -> Checkpoint {
        Checkpoint {
            label: "step".into(),
            args: args.iter().map(|arg| arg.to_string()).collect(),
            refs_before: vec![],
            refs_after: if touched || !effects.is_empty() {
                vec![crate::operations::RefSnapshot {
                    name: "HEAD".into(),
                    target: None,
                    is_head: true,
                    head_symbolic: None,
                }]
            } else {
                vec![]
            },
            remote_effects: effects,
            touched_remote: touched,
            created_at_ms: 1,
        }
    }

    /// A journal-only maintenance marker (no `land_maintenance` record) is
    /// settled: the push's commit comes from its operation record first, then
    /// from the entry; with neither the push is not applied.
    #[test]
    fn land_maintenance_journal_only_push_settles_from_the_operation_record() {
        const BRANCH: &str = "u/s--c-2222222";
        let (temp, repo) = repo();
        let remote = temp.path().join("remote.git");
        Repository::init_bare(&remote).unwrap();
        repo.remote("origin", remote.to_str().unwrap()).unwrap();
        let pushed = commit(&repo, "rebased");
        let other = commit(&repo, "other");
        let status = std::process::Command::new("git")
            .arg("-C")
            .arg(repo.workdir().unwrap())
            .args([
                "push",
                "-q",
                "origin",
                &format!("{pushed}:refs/heads/{BRANCH}"),
            ])
            .status()
            .unwrap();
        assert!(status.success());
        let expected = format!("land:expected_oid={pushed}");
        let branch_arg = format!("land:branch={BRANCH}");
        invocation(
            &repo,
            "op_2_push",
            crate::operations::OperationKind::Land,
            vec![checkpoint(
                &["land", "land:push", &branch_arg, &expected],
                true,
                vec![],
            )],
        );
        let config_with = |oid: Option<String>, operation_id: &str| {
            let mut config = Config::default();
            config.get_or_create_stack("s").mrs.insert("c-2".into(), 41);
            config
                .pending_remote_changes
                .push(crate::journal::RemoteChange::from((
                    "s",
                    &crate::land_maintenance::MaintenanceStep::Push {
                        merged_entry: "c-merged".into(),
                        merged_mr: 40,
                        branch: BRANCH.into(),
                        oid,
                        lease: None,
                    },
                    crate::journal::ChangeState::Attempted,
                    operation_id,
                )));
            config
        };

        // The record's commit wins over the entry's.
        let mut config = config_with(Some(other.to_string()), "op_2_push");
        let marker = only_marker(&config);
        assert_eq!(
            (marker.key.as_str(), marker.review, marker.summary.as_str()),
            (
                "c-merged",
                Some(40),
                "post-merge maintenance after #40 (push of u/s--c-2222222)"
            )
        );
        let resolution = resolve(&repo, &mut config, &Provider::GitHub, &marker).unwrap();
        assert_eq!(resolution, Resolution::Completed);
        assert!(config.pending_remote_changes.is_empty());
        assert!(config.stacks["s"].land_maintenance.is_empty());
        assert!(list_markers(&config).is_empty());
        let record = OperationStore::new(&crate::git::gg_dir(&repo))
            .load("op_2_push")
            .unwrap();
        assert_eq!(
            record.checkpoints[0].remote_effects,
            [RemoteEffect::Pushed {
                remote: "origin".into(),
                branch: BRANCH.into(),
                force: true
            }]
        );

        // No record: the entry's commit decides.
        let mut config = config_with(Some(pushed.to_string()), "op_3_missing");
        let marker = only_marker(&config);
        let resolution = resolve(&repo, &mut config, &Provider::GitHub, &marker).unwrap();
        assert_eq!(resolution, Resolution::Completed);
        assert!(config.pending_remote_changes.is_empty());

        // Neither says what was pushed: not applied, Land pushes again.
        let mut config = config_with(None, "op_3_missing");
        let marker = only_marker(&config);
        let resolution = resolve(&repo, &mut config, &Provider::GitHub, &marker).unwrap();
        assert_eq!(resolution, Resolution::NotApplied);
        assert!(config.pending_remote_changes.is_empty());
    }

    /// Save a Pending invocation record whose last checkpoint is still open.
    fn invocation(
        repo: &Repository,
        id: &str,
        kind: crate::operations::OperationKind,
        checkpoints: Vec<Checkpoint>,
    ) -> OperationRecord {
        let mut record = crate::operations::tests::make_record(kind, 1);
        record.id = id.into();
        record.status = OperationStatus::Pending;
        record.checkpoints = checkpoints;
        record.touched_remote = record.checkpoints.iter().any(|c| c.touched_remote);
        record.remote_effects = record
            .checkpoints
            .iter()
            .flat_map(|c| c.remote_effects.clone())
            .collect();
        OperationStore::new(&crate::git::gg_dir(repo))
            .save(&record)
            .unwrap();
        record
    }

    /// A direct-merge marker still set while Land went on to a local rebase
    /// (e.g. `land --all` stopped on a conflict): recovery reads and settles
    /// the merge checkpoint, not the open rebase checkpoint after it.
    #[test]
    fn direct_merge_marker_settles_its_own_checkpoint_not_the_last() {
        let (_temp, repo) = repo();
        let mut config = direct_merge_config();
        let mut attempt = config.direct_merge_attempt("s").unwrap();
        attempt.operation_id = "op_1_direct".into();
        config.set_direct_merge_entry("s", &attempt);
        let merged = RemoteEffect::PrMerged {
            number: 41,
            url: "https://example/41".into(),
        };
        let mut merge_args = vec!["land".to_string()];
        merge_args.extend(crate::commands::land::direct_merge_args(&attempt));
        let merge_args = merge_args.iter().map(String::as_str).collect::<Vec<_>>();
        let record = invocation(
            &repo,
            "op_1_direct",
            crate::operations::OperationKind::Land,
            vec![
                checkpoint(&merge_args, true, vec![merged.clone()]),
                checkpoint(
                    &["land", "land:local_rebase", "land:branch=u/s--c-2222222"],
                    false,
                    vec![],
                ),
            ],
        );
        assert!(!recorded_unattempted(
            &repo,
            "op_1_direct",
            &crate::commands::land::direct_merge_args(&attempt)
        ));

        let marker = only_marker(&config);
        let resolution = resolve(&repo, &mut config, &Provider::GitHub, &marker).unwrap();

        assert_eq!(resolution, Resolution::Completed);
        assert!(config.direct_merge_attempt("s").is_none());
        let after = OperationStore::new(&crate::git::gg_dir(&repo))
            .load("op_1_direct")
            .unwrap();
        // The in-progress rebase checkpoint stays open for its own marker.
        assert_eq!(after.status, OperationStatus::Pending);
        assert_eq!(after.checkpoints, record.checkpoints);
    }

    /// Settling by identity: a creation effect lands on the checkpoint that
    /// requested it, and a deletion that did not apply leaves the open
    /// checkpoint after it pending. An unknown identity settles nothing.
    #[test]
    fn settle_operation_targets_the_cited_checkpoint() {
        let (_temp, repo) = repo();
        let creation = creation_identity("c-1111111");
        let deletion = deletion_identity("origin", "u/s--c-3333333");
        let record = invocation(
            &repo,
            "op_1_steps",
            crate::operations::OperationKind::Clean,
            vec![
                checkpoint(&["sync", &creation], true, vec![]),
                checkpoint(&["clean", &deletion], true, vec![]),
                checkpoint(&["clean"], false, vec![]),
            ],
        );
        let store = OperationStore::new(&crate::git::gg_dir(&repo));
        let created = RemoteEffect::PrCreated {
            number: 7,
            url: "https://example/7".into(),
        };

        assert!(settle_operation(
            &repo,
            "op_1_steps",
            std::slice::from_ref(&creation),
            Settle::Applied(Some(created.clone()))
        )
        .unwrap());
        assert!(settle_operation(
            &repo,
            "op_1_steps",
            std::slice::from_ref(&deletion),
            Settle::NotApplied
        )
        .unwrap());
        assert!(!settle_operation(
            &repo,
            "op_1_steps",
            &[deletion_identity("origin", "u/other")],
            Settle::NotApplied
        )
        .unwrap());

        let after = store.load("op_1_steps").unwrap();
        assert_eq!(after.checkpoints[0].remote_effects, vec![created.clone()]);
        assert_eq!(after.checkpoints[1], record.checkpoints[1]);
        assert_eq!(after.checkpoints[2], record.checkpoints[2]);
        assert_eq!(after.status, OperationStatus::Pending);
        assert_eq!(after.remote_effects, vec![created]);
        assert!(after.touched_remote);
    }

    /// `gg reconcile --dry-run`: resolving in inspect mode never writes the
    /// cited operation record.
    #[test]
    fn inspect_mode_never_settles_the_cited_record() {
        let (_temp, repo) = repo();
        let previous = commit(&repo, "previous");
        let mut record =
            crate::operations::tests::make_record(crate::operations::OperationKind::Land, 1);
        record.status = OperationStatus::Pending;
        let store = OperationStore::new(&crate::git::gg_dir(&repo));
        store.save(&record).unwrap();
        let path = crate::git::gg_dir(&repo)
            .join("operations")
            .join(format!("{}.json", record.id));
        let before = std::fs::read(&path).unwrap();
        let progress = serde_json::json!({"merged_mr": 40,
        "local_rebases": {"u/s--c-2222222": {
            "state": "attempted", "operation_id": record.id, "branch": "u/s--c-2222222",
            "previous_oid": previous.to_string()
        }}});

        let mut config = maintenance_config(progress.clone());
        let resolved =
            inspect(|| resolve_all_detailed(&repo, &mut config, &Provider::GitHub)).unwrap();
        assert_eq!(resolved[0].resolution, Resolution::NotApplied);
        assert_eq!(
            std::fs::read(&path).unwrap(),
            before,
            "inspect wrote the record"
        );

        // Outside inspect mode the same resolution settles it.
        let mut config = maintenance_config(progress);
        resolve_all_detailed(&repo, &mut config, &Provider::GitHub).unwrap();
        assert_eq!(
            store.load(&record.id).unwrap().status,
            OperationStatus::Committed
        );
    }

    /// `resolve_all_detailed` covers markers of every stack, including stacks
    /// with no branch, and repository-wide deletions.
    #[cfg(unix)]
    #[test]
    fn resolve_all_covers_every_stack_and_deletions() {
        let fake = ProviderFake::new();
        fake.github("OPEN", HEAD, "main");
        let (_temp, repo) = repo();
        let mut config = direct_merge_config();
        let other = config.stacks["s"].clone();
        config.stacks.insert("gone".into(), other);
        let attempt = config.direct_merge_attempt("s").unwrap();
        config.set_direct_merge_entry("gone", &attempt);
        config.push_remote_deletion(&crate::config::PendingRemoteBranchDeletion {
            remote: "origin".into(),
            branch: "u/gone--c-3333333".into(),
            expected_oid: HEAD.into(),
            source_operation_id: "op_gone".into(),
            gitlab_land_authorization: None,
            landed_review: None,
            landed_entry_oid: None,
            state: RemoteBranchDeletionState::Deleting,
        });
        let resolved = resolve_all_detailed(&repo, &mut config, &Provider::GitHub).unwrap();
        let stacks = resolved
            .iter()
            .map(|resolved| (resolved.marker.stack.as_str(), resolved.marker.kind))
            .collect::<Vec<_>>();
        assert_eq!(
            stacks,
            [
                ("gone", MarkerKind::DirectMerge),
                ("s", MarkerKind::DirectMerge),
                ("", MarkerKind::RemoteDeletion)
            ]
        );
        assert!(config.direct_merge_attempt("gone").is_none());
        // No `origin` remote: the deletion stays undetermined.
        assert!(matches!(
            resolved[2].resolution,
            Resolution::Undetermined(_)
        ));
    }

    /// A review creation or follow-up whose stack has no config left is still
    /// listed, under its stack, and can be discarded.
    #[test]
    fn journal_only_review_entries_are_listed_and_discardable() {
        let mut config = creation_config(Some(HEAD));
        let followup = followup_config(ReplacementFollowupPhase::ClosePending);
        config
            .pending_remote_changes
            .extend(followup.pending_remote_changes);
        config.stacks.clear();
        let markers = list_markers(&config);
        let listed = markers
            .iter()
            .map(|marker| {
                (
                    marker.stack.as_str(),
                    marker.kind,
                    marker.key.as_str(),
                    marker.review,
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(
            listed,
            [
                ("s", MarkerKind::ReviewCreation, "c-1111111", None),
                ("s", MarkerKind::ReplacementFollowup, "c-1111111", Some(41)),
            ]
        );
        for marker in &markers {
            assert!(discard(&mut config, marker), "{marker:?}");
        }
        assert!(config.pending_remote_changes.is_empty());
        assert!(list_markers(&config).is_empty());
    }

    /// A review-creation or follow-up journal entry that does not convert is
    /// listed under its id, resolves as undetermined without reading the
    /// forge, and `--discard-pending` removes it.
    #[test]
    fn malformed_review_entries_are_listed_undetermined_and_discardable() {
        let (_temp, repo) = repo();
        let mut config = creation_config(None);
        config.pending_remote_changes[0].expected = serde_json::json!({"head_sha": 7});
        let mut broken = followup_config(ReplacementFollowupPhase::ClosePending)
            .pending_remote_changes
            .remove(0);
        broken.target.as_object_mut().unwrap().remove("gg_id");
        config.pending_remote_changes.push(broken);
        let markers = list_markers(&config);
        let listed = markers
            .iter()
            .map(|marker| {
                (
                    marker.kind,
                    marker.key.as_str(),
                    marker.review,
                    marker.summary.as_str(),
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(
            listed,
            [
                (
                    MarkerKind::ReviewCreation,
                    "c-1111111",
                    None,
                    "unreadable review creation sync:create:s:c-1111111"
                ),
                (
                    MarkerKind::ReplacementFollowup,
                    "sync:replaced:s:c-1111111",
                    Some(41),
                    "unreadable replaced-review follow-up sync:replaced:s:c-1111111"
                ),
            ]
        );
        for marker in &markers {
            // No provider fake is installed: a forge read would fail differently.
            let resolution = resolve(&repo, &mut config, &Provider::GitHub, marker).unwrap();
            assert!(
                matches!(&resolution, Resolution::Undetermined(reason) if reason.contains("journal entry")),
                "{resolution:?}"
            );
        }
        assert_eq!(list_markers(&config), markers);
        for marker in &markers {
            assert!(discard(&mut config, marker), "{marker:?}");
        }
        assert!(config.pending_remote_changes.is_empty());
    }

    /// R5: an attempt its record proves was never sent, and one whose record
    /// already holds the merge, settle without reading the forge.
    #[cfg(unix)]
    #[test]
    fn resolver_shortcuts_read_no_forge() {
        let fake = ProviderFake::new();
        let (_temp, repo) = repo();
        let mut attempt = direct_merge_config().direct_merge_attempt("s").unwrap();
        attempt.operation_id = "op_1_direct".into();
        let mut args = vec!["land".to_string()];
        args.extend(crate::commands::land::direct_merge_args(&attempt));
        let args = args.iter().map(String::as_str).collect::<Vec<_>>();
        let merged = RemoteEffect::PrMerged {
            number: 41,
            url: "https://example/41".into(),
        };
        for (touched, effects, expected) in [
            (false, vec![], Resolution::NotApplied),
            (true, vec![merged.clone()], Resolution::Completed),
        ] {
            invocation(
                &repo,
                "op_1_direct",
                crate::operations::OperationKind::Land,
                vec![checkpoint(&args, touched, effects)],
            );
            let mut config = Config::default();
            config.set_direct_merge_entry("s", &attempt);
            let resolution = resolve_direct_merge_entry(
                &repo,
                &mut config,
                &Provider::GitHub,
                "s",
                "op_1_direct",
            )
            .unwrap();
            assert_eq!(resolution, expected);
            assert!(config.pending_remote_changes.is_empty());
            let settled = OperationStore::new(&crate::git::gg_dir(&repo))
                .load("op_1_direct")
                .unwrap();
            assert_eq!(settled.status, OperationStatus::Committed);
        }
        assert_eq!(fake.gh_calls(), "");

        // Control: a sent attempt with no recorded effect asks the forge.
        invocation(
            &repo,
            "op_1_direct",
            crate::operations::OperationKind::Land,
            vec![checkpoint(&args, true, vec![])],
        );
        let mut config = Config::default();
        config.set_direct_merge_entry("s", &attempt);
        let resolution =
            resolve_direct_merge_entry(&repo, &mut config, &Provider::GitHub, "s", "op_1_direct")
                .unwrap();
        assert!(
            matches!(&resolution, Resolution::Undetermined(reason) if reason.contains("could not be read")),
            "{resolution:?}"
        );
        assert!(
            fake.gh_calls().starts_with("pr view 41"),
            "{}",
            fake.gh_calls()
        );
        assert_eq!(config.direct_merge_attempt("s"), Some(attempt));
    }

    /// A hand-edited direct-merge entry that does not convert is listed (under
    /// the stack it names, keyed by its operation or, when its id does not
    /// name them, by its id), resolves as undetermined without reading the
    /// forge, and `--discard-pending` removes it.
    #[cfg(unix)]
    #[test]
    fn malformed_direct_merge_entry_is_listed_and_discardable() {
        let fake = ProviderFake::new();
        let (_temp, repo) = repo();
        let mut config = direct_merge_config();
        let mut attempt = config.direct_merge_attempt("s").unwrap();
        config.pending_remote_changes[0].expected = serde_json::json!({});
        attempt.operation_id = "op_moved".into();
        let mut moved = crate::journal::RemoteChange::from(("s", &attempt));
        moved.stack = "other".into();
        config.pending_remote_changes.push(moved);
        let markers = list_markers(&config);
        let listed = markers
            .iter()
            .map(|marker| {
                (
                    marker.stack.as_str(),
                    marker.kind,
                    marker.key.as_str(),
                    marker.review,
                    marker.summary.as_str(),
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(
            listed,
            [
                (
                    "other",
                    MarkerKind::DirectMerge,
                    "land:merge:s:op_moved",
                    Some(41),
                    "unreadable direct merge land:merge:s:op_moved"
                ),
                (
                    "s",
                    MarkerKind::DirectMerge,
                    "op_direct",
                    Some(41),
                    "unreadable direct merge land:merge:s:op_direct"
                ),
            ]
        );
        for marker in &markers {
            let resolution = resolve(&repo, &mut config, &Provider::GitHub, marker).unwrap();
            assert!(
                matches!(&resolution, Resolution::Undetermined(reason) if reason.starts_with("journal entry land:merge:s:op_") && reason.contains("is not a direct merge attempt")),
                "{resolution:?}"
            );
        }
        assert_eq!(fake.gh_calls(), "");
        assert_eq!(list_markers(&config), markers);
        for marker in &markers {
            assert!(discard(&mut config, marker), "{marker:?}");
        }
        assert!(config.pending_remote_changes.is_empty());
        assert!(list_markers(&config).is_empty());
    }

    /// A hand-edited GitLab landing or merge-train entry that does not
    /// convert is listed (under the stack it names, keyed by its operation
    /// or, when its id does not name them, by its id), resolves as
    /// undetermined even though GitLab would answer, and `--discard-pending`
    /// removes it.
    #[cfg(unix)]
    #[test]
    fn malformed_gitlab_entry_is_listed_and_discardable() {
        let fake = ProviderFake::new();
        fake.gitlab("opened", HEAD, true);
        fake.landing(HEAD, false, serde_json::json!({"id": 4242, "sha": HEAD}));
        let (_temp, repo) = repo();
        let mut config = queue_config("queue_merge_train", true);
        let mut squash = config.gitlab_merge_train_queue_attempt("s").unwrap();
        squash.action = "squash_disable".into();
        squash.operation_id = "op_squash".into();
        config.set_gitlab_landing_entry("s", &squash);
        // The train entry loses its MR number; the landing entry moves to another stack.
        config.pending_remote_changes[0]
            .target
            .as_object_mut()
            .unwrap()
            .remove("mr_number");
        config.pending_remote_changes[1].stack = "other".into();
        let markers = list_markers(&config);
        let listed = markers
            .iter()
            .map(|marker| {
                (
                    marker.stack.as_str(),
                    marker.kind,
                    marker.key.as_str(),
                    marker.review,
                    marker.summary.as_str(),
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(
            listed,
            [
                (
                    "other",
                    MarkerKind::GitLabLanding,
                    "land:gitlab:squash_disable:s:op_squash",
                    Some(41),
                    "unreadable GitLab landing request land:gitlab:squash_disable:s:op_squash"
                ),
                (
                    "s",
                    MarkerKind::GitLabTrainQueue,
                    "op_queue",
                    Some(41),
                    "unreadable merge-train queue land:gitlab:queue_merge_train:s:op_queue"
                ),
            ]
        );
        for marker in &markers {
            let resolution = resolve(&repo, &mut config, &Provider::GitLab, marker).unwrap();
            assert!(
                matches!(&resolution, Resolution::Undetermined(reason) if reason.starts_with("journal entry land:gitlab:") && reason.contains("is not a GitLab landing request")),
                "{resolution:?}"
            );
        }
        assert!(fake.posts().is_empty());
        assert_eq!(list_markers(&config), markers);
        assert!(completed_pipeline_handoffs(&repo, &mut config, true)
            .unwrap()
            .is_empty());
        for marker in &markers {
            assert!(discard(&mut config, marker), "{marker:?}");
        }
        assert!(config.pending_remote_changes.is_empty());
        assert!(list_markers(&config).is_empty());
    }

    #[test]
    fn discard_removes_each_marker_kind_and_names_what_is_abandoned() {
        let mut config = direct_merge_config();
        {
            let stack = config.stacks.get_mut("s").unwrap();
            stack.review_creation_intents.insert(
                "c-2222222".into(),
                ReviewCreationIntent {
                    source_branch: "u/s--c-2222222".into(),
                    target_branch: "main".into(),
                    origin_operation_id: "op_create".into(),
                    replaces: None,
                    head_sha: None,
                },
            );
        }
        // As loading would: the intent lives in the journal.
        crate::review_creation::translate_legacy_review_markers(&mut config);
        config.push_remote_deletion(&crate::config::PendingRemoteBranchDeletion {
            remote: "origin".into(),
            branch: "u/gone--c-3333333".into(),
            expected_oid: HEAD.into(),
            source_operation_id: "op_gone".into(),
            gitlab_land_authorization: None,
            landed_review: None,
            landed_entry_oid: None,
            state: RemoteBranchDeletionState::Deleting,
        });
        let markers = list_markers(&config);
        assert_eq!(markers.len(), 3);
        for marker in &markers {
            let consequence = discard_consequence(marker);
            match marker.kind {
                MarkerKind::RemoteDeletion => assert!(consequence.contains("will be left")),
                MarkerKind::ReviewCreation => assert!(consequence.contains("may exist")),
                _ => assert!(consequence.contains("review 41")),
            }
            assert!(discard(&mut config, marker), "{marker:?}");
        }
        assert!(list_markers(&config).is_empty());
    }

    #[test]
    fn stale_completed_rebase_is_kept_while_its_push_is_undetermined() {
        let (_temp, repo) = repo();
        let previous = commit(&repo, "previous");
        let rebased = commit(&repo, "rebased");
        let rewritten = commit(&repo, "rewritten");
        repo.reference("refs/heads/u/s--c-2222222", rewritten, true, "t")
            .unwrap();
        // No `origin` remote: reading the remote branch fails.
        let mut config = maintenance_config(serde_json::json!({"merged_mr": 40,
            "local_rebases": {"u/s--c-2222222": {
                "state": "completed", "operation_id": "op_l", "branch": "u/s--c-2222222",
                "previous_oid": previous.to_string(), "rebased_oid": rebased.to_string()
            }},
            "pushes": {"u/s--c-2222222": {"state": "attempted", "operation_id": "op_p"}}}));
        let marker = only_marker(&config);
        let resolution = resolve(&repo, &mut config, &Provider::GitHub, &marker).unwrap();
        assert!(
            matches!(resolution, Resolution::Undetermined(_)),
            "{resolution:?}"
        );
        let kept = &config.stacks["s"].land_maintenance["c-merged"];
        assert_eq!(kept.local_rebases.len(), 1);
        assert_eq!(config.pending_remote_changes.len(), 1);
    }

    #[test]
    fn list_markers_skips_pipeline_handoffs_and_finished_maintenance() {
        let mut config = handoff_config("pipeline_start");
        // A completed pipeline is a live hand-off, not a pending marker.
        let mut attempt = config.gitlab_landing_attempt("s").unwrap();
        attempt.state = GitLabLandingAttemptState::Completed;
        attempt.pipeline_id = Some(4242);
        config.set_gitlab_landing_entry("s", &attempt);
        config
            .get_or_create_stack("s")
            .mrs
            .insert("c-merged".into(), 40);
        config.get_or_create_stack("s").land_maintenance.insert(
            "c-merged".into(),
            serde_json::from_value(serde_json::json!({"merged_mr": 40, "retargets": {"41": {
                "state": "completed", "operation_id": "op_r", "target_base": "main",
                "source_branch": "u/s--c-1111111", "previous_base": "u/s--c-merged"
            }}}))
            .unwrap(),
        );
        assert!(list_markers(&config).is_empty());
    }

    mod journal_resolver {
        use super::*;
        use crate::executor::{Observation, Precheck, RemoteChangeKind};
        use crate::journal::{ChangeKind, ChangeState, RemoteChange};

        struct Obs(Observation);
        impl RemoteChangeKind for Obs {
            fn precheck(&self, _: &Config) -> Result<Precheck> {
                Ok(Precheck::Proceed)
            }
            fn apply(&self) -> Result<()> {
                Ok(())
            }
            fn observe(&self) -> Observation {
                self.0.clone()
            }
            fn effect(&self) -> RemoteEffect {
                RemoteEffect::PrMerged {
                    number: 1,
                    url: "u".into(),
                }
            }
        }

        fn config_with(state: ChangeState, owed: bool) -> Config {
            Config {
                pending_remote_changes: vec![RemoteChange {
                    id: "x".into(),
                    kind: ChangeKind::RemoteDeletion,
                    stack: String::new(),
                    review: None,
                    target: serde_json::Value::Null,
                    expected: serde_json::Value::Null,
                    state,
                    source_operation_id: String::new(),
                    owed,
                }],
                ..Config::default()
            }
        }

        #[test]
        fn resolve_journal_entry_applied_removes_entry() {
            let mut config = config_with(ChangeState::Attempted, false);
            let r = resolve_journal_entry(&mut config, "x", &Obs(Observation::Applied), |_| Ok(()));
            assert_eq!(r, Resolution::Completed);
            assert!(config.pending_remote_changes.is_empty());
        }

        /// A kind whose settle installs a mapping and keeps its entry.
        struct Installing;
        impl RemoteChangeKind for Installing {
            fn precheck(&self, _: &Config) -> Result<Precheck> {
                Ok(Precheck::Proceed)
            }
            fn apply(&self) -> Result<()> {
                Ok(())
            }
            fn observe(&self) -> Observation {
                Observation::Applied
            }
            fn effect(&self) -> RemoteEffect {
                Obs(Observation::Applied).effect()
            }
            fn on_applied(&self, config: &mut Config, id: &str) {
                config.set_mr_for_entry("s", id, 7);
                config.pending_remote_changes[0].state = ChangeState::Planned;
            }
        }

        #[test]
        fn resolve_journal_entry_applied_calls_on_applied() {
            let mut config = config_with(ChangeState::Attempted, true);
            let r = resolve_journal_entry(&mut config, "x", &Installing, |_| {
                panic!("an applied change is not settled as unsent")
            });
            assert_eq!(r, Resolution::Completed);
            assert_eq!(config.get_mr_for_entry("s", "x"), Some(7));
            assert_eq!(config.pending_remote_changes.len(), 1);
            assert_eq!(config.pending_remote_changes[0].state, ChangeState::Planned);
        }

        #[test]
        fn resolve_journal_entry_absent_owed_returns_to_planned() {
            for (state, called) in [
                (ChangeState::Attempted, true),
                (ChangeState::Planned, false),
            ] {
                let mut config = config_with(state, true);
                let mut hit = false;
                let r = resolve_journal_entry(&mut config, "x", &Obs(Observation::Absent), |_| {
                    hit = true;
                    Ok(())
                });
                assert_eq!(r, Resolution::NotApplied);
                assert_eq!(hit, called);
                assert_eq!(config.pending_remote_changes[0].state, ChangeState::Planned);
            }
        }

        #[test]
        fn resolve_journal_entry_absent_not_owed_removes_entry() {
            let mut config = config_with(ChangeState::Attempted, false);
            let r = resolve_journal_entry(&mut config, "x", &Obs(Observation::Absent), |_| Ok(()));
            assert_eq!(r, Resolution::NotApplied);
            assert!(config.pending_remote_changes.is_empty());
        }

        #[test]
        fn resolve_journal_entry_missing_entry_is_not_applied() {
            struct Panics;
            impl RemoteChangeKind for Panics {
                fn precheck(&self, _: &Config) -> Result<Precheck> {
                    unreachable!()
                }
                fn apply(&self) -> Result<()> {
                    unreachable!()
                }
                fn observe(&self) -> Observation {
                    panic!("observe must not be called");
                }
                fn effect(&self) -> RemoteEffect {
                    unreachable!()
                }
            }
            let mut config = Config::default();
            let r = resolve_journal_entry(&mut config, "x", &Panics, |_| Ok(()));
            assert_eq!(r, Resolution::NotApplied);
        }

        #[test]
        fn resolve_journal_entry_unknown_keeps_entry() {
            let mut config = config_with(ChangeState::Attempted, true);
            let r = resolve_journal_entry(
                &mut config,
                "x",
                &Obs(Observation::Unknown("x".into())),
                |_| Ok(()),
            );
            assert_eq!(r, Resolution::Undetermined("x".into()));
            assert_eq!(
                config.pending_remote_changes[0].state,
                ChangeState::Attempted
            );
        }

        #[test]
        fn resolve_journal_entry_callback_error_keeps_entry() {
            let mut config = config_with(ChangeState::Attempted, true);
            let r = resolve_journal_entry(&mut config, "x", &Obs(Observation::Absent), |_| {
                Err(GgError::Other("boom".into()))
            });
            match r {
                Resolution::Undetermined(m) => assert!(m.contains("boom"), "{m}"),
                other => panic!("{other:?}"),
            }
            assert_eq!(
                config.pending_remote_changes[0].state,
                ChangeState::Attempted
            );
        }
    }
}
