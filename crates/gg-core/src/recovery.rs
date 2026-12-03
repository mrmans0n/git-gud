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

use crate::config::{Config, LandMaintenanceMutationState, LandMaintenanceProgress, StackConfig};
use crate::error::{GgError, Result};
use crate::operations::{OperationStatus, OperationStore, RemoteEffect};
use crate::provider::{PrInfo, PrState, Provider};

/// What the forge says about one pending marker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Resolution {
    /// The effect is visible; bookkeeping was finished.
    Completed,
    /// The effect is absent; the marker was removed.
    NotApplied,
    /// The outcome could not be told; the marker was kept.
    Undetermined(String),
}

/// The kind of persisted marker.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MarkerKind {
    /// `review_creation_intents`: a review create whose response was lost.
    ReviewCreation,
    /// `direct_merge_attempt`: a direct merge request.
    DirectMerge,
    /// `gitlab_landing_attempt` with action `queue_auto_merge`.
    GitLabLanding,
    /// `gitlab_merge_train_queue_attempt`: a merge-train queue or requeue.
    GitLabTrainQueue,
    /// `replacement_followups`: comment on and close a replaced review.
    ReplacementFollowup,
    /// `land_maintenance` with an `attempted` step.
    LandMaintenance,
    /// `pending_remote_branch_deletions` (repository-wide; `stack` is empty).
    RemoteDeletion,
}

impl MarkerKind {
    fn label(self) -> &'static str {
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

/// `gitlab_landing_attempt` actions. A `pipeline_start` or `squash_disable`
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
    let mut names = config.stacks.keys().collect::<Vec<_>>();
    names.sort();
    let mut markers = Vec::new();
    for name in names {
        markers.extend(stack_markers(name, &config.stacks[name]));
    }
    for deletion in &config.pending_remote_branch_deletions {
        markers.push(PendingMarker {
            stack: String::new(),
            kind: MarkerKind::RemoteDeletion,
            key: deletion.branch.clone(),
            review: deletion
                .gitlab_land_authorization
                .as_ref()
                .map(|authorization| authorization.mr_number),
            summary: format!(
                "deletion of {}/{} at {}",
                deletion.remote, deletion.branch, deletion.expected_oid
            ),
        });
    }
    markers
}

fn stack_markers(name: &str, stack: &StackConfig) -> Vec<PendingMarker> {
    let marker =
        |kind: MarkerKind, key: &str, review: Option<u64>, summary: String| PendingMarker {
            stack: name.to_string(),
            kind,
            key: key.to_string(),
            review,
            summary,
        };
    let mut markers = Vec::new();
    let mut intents = stack.review_creation_intents.iter().collect::<Vec<_>>();
    intents.sort_by_key(|(key, _)| *key);
    for (key, intent) in intents {
        markers.push(marker(
            MarkerKind::ReviewCreation,
            key,
            None,
            format!(
                "review creation for {} into {}",
                intent.source_branch, intent.target_branch
            ),
        ));
    }
    if let Some(attempt) = &stack.direct_merge_attempt {
        markers.push(marker(
            MarkerKind::DirectMerge,
            &attempt.operation_id,
            Some(attempt.number),
            format!(
                "direct merge of #{} at {}",
                attempt.number,
                short(&attempt.head_sha)
            ),
        ));
    }
    if let Some(attempt) = stack
        .gitlab_landing_attempt
        .as_ref()
        .filter(|attempt| landing_attempt_pending(attempt))
    {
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
    if let Some(attempt) = &stack.gitlab_merge_train_queue_attempt {
        markers.push(marker(
            MarkerKind::GitLabTrainQueue,
            &attempt.operation_id,
            Some(attempt.mr_number),
            format!("merge-train queue of !{}", attempt.mr_number),
        ));
    }
    let mut followups = stack.replacement_followups.iter().collect::<Vec<_>>();
    followups.sort_by_key(|(key, _)| *key);
    for (key, followup) in followups {
        markers.push(marker(
            MarkerKind::ReplacementFollowup,
            key,
            Some(followup.old.number),
            format!(
                "follow-up on replaced review #{} (replaced by #{})",
                followup.old.number, followup.replacement_number
            ),
        ));
    }
    let mut maintenance = stack
        .land_maintenance
        .iter()
        .filter(|(key, progress)| {
            has_attempted_step(progress)
                || !progress.local_rebases.is_empty()
                || maintenance_finished(stack, key)
        })
        .collect::<Vec<_>>();
    maintenance.sort_by_key(|(key, _)| *key);
    for (key, progress) in maintenance {
        let steps = attempted_steps(progress);
        markers.push(marker(
            MarkerKind::LandMaintenance,
            key,
            Some(progress.merged_mr),
            if steps.is_empty() && maintenance_finished(stack, key) {
                format!(
                    "finished post-merge maintenance after #{}",
                    progress.merged_mr
                )
            } else if steps.is_empty() {
                format!(
                    "post-merge maintenance after #{} (completed local rebases)",
                    progress.merged_mr
                )
            } else {
                format!(
                    "post-merge maintenance after #{} ({})",
                    progress.merged_mr,
                    steps.join(", ")
                )
            },
        ));
    }
    markers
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
        MarkerKind::DirectMerge => resolve_direct_merge(repo, config, provider, marker),
        MarkerKind::GitLabLanding
            if config
                .get_stack(&marker.stack)
                .and_then(|stack| stack.gitlab_landing_attempt.as_ref())
                .is_some_and(|attempt| attempt.action != QUEUE_AUTO_MERGE) =>
        {
            resolve_gitlab_handoff(repo, config, marker)
        }
        MarkerKind::GitLabLanding | MarkerKind::GitLabTrainQueue => {
            resolve_gitlab_queue(repo, config, provider, marker)
        }
        MarkerKind::LandMaintenance => resolve_land_maintenance(repo, config, provider, marker),
        MarkerKind::ReviewCreation
        | MarkerKind::ReplacementFollowup
        | MarkerKind::RemoteDeletion => Ok(Resolution::Undetermined("not handled yet".into())),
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

fn read_review(provider: &Provider, number: u64) -> std::result::Result<PrInfo, String> {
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
fn head_matches(info: &PrInfo, recorded: Option<&str>) -> bool {
    match recorded {
        Some(recorded) => info.head_sha.as_deref() == Some(recorded),
        None => true,
    }
}

fn resolve_direct_merge(
    repo: &Repository,
    config: &mut Config,
    provider: &Provider,
    marker: &PendingMarker,
) -> Result<Resolution> {
    let Some(attempt) = config
        .get_stack(&marker.stack)
        .and_then(|stack| stack.direct_merge_attempt.clone())
        .filter(|attempt| attempt.operation_id == marker.key)
    else {
        return Ok(Resolution::NotApplied);
    };
    if recorded_unattempted(repo, &attempt.operation_id) {
        settle_operation(repo, &attempt.operation_id, Settle::NotApplied)?;
        if let Some(stack) = stack_config(config, marker) {
            stack.direct_merge_attempt = None;
        }
        return Ok(Resolution::NotApplied);
    }
    // Land records `PrMerged` only after the provider confirmed the merge, so
    // that effect on the cited operation already proves it.
    if recorded_merge(repo, &attempt.operation_id, attempt.number) {
        settle_operation(repo, &attempt.operation_id, Settle::Applied(None))?;
        if let Some(stack) = stack_config(config, marker) {
            stack.direct_merge_attempt = None;
        }
        return Ok(Resolution::Completed);
    }
    let info = match read_review(provider, attempt.number) {
        Ok(info) => info,
        Err(reason) => return Ok(Resolution::Undetermined(reason)),
    };
    let same_head = head_matches(&info, Some(attempt.head_sha.as_str()));
    let same_target = info.base_branch.as_deref() == Some(attempt.target_branch.as_str());
    let resolution = match info.state {
        PrState::Merged if same_head && !same_target => {
            return Ok(Resolution::Undetermined(format!(
                "{} {}{} was merged at the recorded head into {}, not the recorded target {}",
                provider.pr_label(),
                provider.pr_number_prefix(),
                attempt.number,
                info.base_branch.as_deref().unwrap_or("an unknown branch"),
                attempt.target_branch
            )));
        }
        PrState::Merged if same_head => {
            let url = if info.url.is_empty() {
                attempt.url.clone()
            } else {
                info.url.clone()
            };
            settle_operation(
                repo,
                &attempt.operation_id,
                Settle::Applied(Some(RemoteEffect::PrMerged {
                    number: attempt.number,
                    url,
                })),
            )?;
            Resolution::Completed
        }
        PrState::Open | PrState::Draft if same_head && info.auto_merge => {
            return Ok(Resolution::Undetermined(format!(
                "{} {}{} is queued to merge on the provider; wait for it to merge or cancel the queued merge",
                provider.pr_label(),
                provider.pr_number_prefix(),
                attempt.number
            )));
        }
        // Open at the recorded head: the synchronous merge did not happen.
        // Open at another head, closed, or merged at another head: this
        // attempt did not merge it, and it is moot.
        _ => {
            settle_operation(repo, &attempt.operation_id, Settle::NotApplied)?;
            Resolution::NotApplied
        }
    };
    if let Some(stack) = stack_config(config, marker) {
        stack.direct_merge_attempt = None;
    }
    Ok(resolution)
}

fn resolve_gitlab_queue(
    repo: &Repository,
    config: &mut Config,
    provider: &Provider,
    marker: &PendingMarker,
) -> Result<Resolution> {
    let train = marker.kind == MarkerKind::GitLabTrainQueue;
    let Some(attempt) = config
        .get_stack(&marker.stack)
        .and_then(|stack| {
            if train {
                stack.gitlab_merge_train_queue_attempt.clone()
            } else {
                stack.gitlab_landing_attempt.clone()
            }
        })
        .filter(|attempt| attempt.operation_id == marker.key)
    else {
        return Ok(Resolution::NotApplied);
    };
    let unattempted = recorded_unattempted(repo, &attempt.operation_id);
    let queued = if unattempted {
        false
    } else {
        let info = match read_review(provider, attempt.mr_number) {
            Ok(info) => info,
            Err(reason) => return Ok(Resolution::Undetermined(reason)),
        };
        match gitlab_queued(&attempt, train, &info) {
            Ok(queued) => queued,
            Err(reason) => return Ok(Resolution::Undetermined(reason)),
        }
    };
    settle_operation(
        repo,
        &attempt.operation_id,
        if queued {
            Settle::Applied(None)
        } else {
            Settle::NotApplied
        },
    )?;
    if let Some(stack) = stack_config(config, marker) {
        if train {
            stack.gitlab_merge_train_queue_attempt = None;
        } else {
            stack.gitlab_landing_attempt = None;
        }
    }
    Ok(if queued {
        Resolution::Completed
    } else {
        Resolution::NotApplied
    })
}

/// Whether the provider shows the queue request took effect: the MR merged
/// at the recorded head, or still open at it with auto-merge set or on the
/// merge train.
fn gitlab_queued(
    attempt: &crate::config::GitLabLandingAttempt,
    train: bool,
    info: &PrInfo,
) -> std::result::Result<bool, String> {
    let same_head = head_matches(info, attempt.source_oid.as_deref());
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

/// True when the cited operation proves the request was never sent: Land
/// persists the remote-uncertainty barrier before any request.
fn recorded_unattempted(repo: &Repository, operation_id: &str) -> bool {
    OperationStore::new(&crate::git::gg_dir(repo))
        .load(operation_id)
        .is_ok_and(|record| {
            record.id == operation_id && !record.touched_remote && record.remote_effects.is_empty()
        })
}

/// Resolve an attempted GitLab `pipeline_start` or `squash_disable`.
///
/// - Pipeline: Completed (the attempt becomes the `completed` hand-off with
///   the pipeline ID) when the MR, still at the recorded head, has a head
///   pipeline for that head; NotApplied when it positively has none.
/// - Squash: Completed (a `completed` hand-off) when the MR's squash setting
///   is off; NotApplied when it is still on, since disabling it again is
///   idempotent.
/// - Anything unreadable or contradictory is Undetermined.
fn resolve_gitlab_handoff(
    repo: &Repository,
    config: &mut Config,
    marker: &PendingMarker,
) -> Result<Resolution> {
    let Some(attempt) = config
        .get_stack(&marker.stack)
        .and_then(|stack| stack.gitlab_landing_attempt.clone())
        .filter(|attempt| attempt.operation_id == marker.key)
    else {
        return Ok(Resolution::NotApplied);
    };
    let squash = attempt.action == SQUASH_DISABLE;
    let outcome = if recorded_unattempted(repo, &attempt.operation_id) {
        Ok(None)
    } else {
        match crate::glab::read_landing_merge_request(attempt.mr_number) {
            Err(error) => Err(format!(
                "MR !{} could not be read ({error})",
                attempt.mr_number
            )),
            Ok(mr) if mr.iid.is_some_and(|iid| iid != attempt.mr_number) => Err(format!(
                "GitLab answered for another MR instead of !{}",
                attempt.mr_number
            )),
            Ok(mr) if squash => Ok((!mr.squash).then_some(None)),
            Ok(mr) => handoff_pipeline(&attempt, &mr),
        }
    };
    let mut completed = attempt.clone();
    let resolution = match outcome {
        Err(reason) => return Ok(Resolution::Undetermined(reason)),
        Ok(None) => {
            settle_operation(repo, &attempt.operation_id, Settle::NotApplied)?;
            None
        }
        Ok(Some(pipeline_id)) => {
            let effect = squash.then_some(RemoteEffect::PrSquashUpdated {
                number: attempt.mr_number,
                squash: false,
            });
            settle_operation(repo, &attempt.operation_id, Settle::Applied(effect))?;
            completed.state = crate::config::GitLabLandingAttemptState::Completed;
            completed.pipeline_id = pipeline_id;
            Some(completed)
        }
    };
    let applied = resolution.is_some();
    if let Some(stack) = stack_config(config, marker) {
        stack.gitlab_landing_attempt = resolution;
    }
    Ok(if applied {
        Resolution::Completed
    } else {
        Resolution::NotApplied
    })
}

/// `Ok(Some(Some(id)))`: a head pipeline exists for the recorded head;
/// `Ok(None)`: the MR is at the recorded head and has no pipeline;
/// `Err`: anything else.
#[allow(clippy::type_complexity)]
fn handoff_pipeline(
    attempt: &crate::config::GitLabLandingAttempt,
    mr: &crate::glab::LandingMergeRequest,
) -> std::result::Result<Option<Option<u64>>, String> {
    let at_head = attempt.source_oid.is_some() && mr.sha == attempt.source_oid;
    if !at_head {
        return Err(format!(
            "MR !{} is no longer at the recorded head {}",
            attempt.mr_number,
            attempt.source_oid.as_deref().unwrap_or("(unknown)")
        ));
    }
    match mr.extra.get("head_pipeline") {
        Some(serde_json::Value::Null) => Ok(None),
        Some(serde_json::Value::Object(pipeline)) => {
            let sha = pipeline.get("sha").and_then(|sha| sha.as_str());
            let id = pipeline.get("id").and_then(|id| id.as_u64());
            match (id, sha) {
                (Some(id), None) => Ok(Some(Some(id))),
                (Some(id), Some(sha)) if Some(sha) == attempt.source_oid.as_deref() => {
                    Ok(Some(Some(id)))
                }
                _ => Err(format!(
                    "MR !{} has a head pipeline that does not match the recorded head",
                    attempt.mr_number
                )),
            }
        }
        _ => Err(format!(
            "MR !{} reports no readable pipeline state",
            attempt.mr_number
        )),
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
    let Some(progress) = config
        .get_stack(&marker.stack)
        .and_then(|stack| stack.land_maintenance.get(&marker.key))
        .cloned()
    else {
        return Ok(Resolution::NotApplied);
    };
    let attempted = LandMaintenanceMutationState::Attempted;
    let mut updated = progress.clone();
    let mut outcomes = Vec::new();

    for (review_key, mutation) in &progress.retargets {
        if mutation.state != attempted {
            continue;
        }
        let step = resolve_retarget(provider, review_key, mutation);
        match &step {
            Step::Completed => {
                let effect = mutation
                    .target_base
                    .clone()
                    .zip(review_key.parse().ok())
                    .map(|(base, number)| RemoteEffect::PrBaseUpdated { number, base });
                settle_operation(repo, &mutation.operation_id, Settle::Applied(effect))?;
                if let Some(saved) = updated.retargets.get_mut(review_key) {
                    saved.state = LandMaintenanceMutationState::Completed;
                }
            }
            Step::NotApplied => {
                settle_operation(repo, &mutation.operation_id, Settle::NotApplied)?;
                updated.retargets.remove(review_key);
            }
            Step::Undetermined(_) => {}
        }
        outcomes.push((format!("retarget of #{review_key}"), step));
    }

    for (branch, mutation) in &progress.pushes {
        if mutation.state != attempted {
            continue;
        }
        let expected = recorded_push_target(repo, &mutation.operation_id).or_else(|| {
            progress
                .local_rebases
                .get(branch)
                .and_then(|rebase| rebase.rebased_oid.clone())
        });
        let step = match crate::git::get_live_remote_branch_oid(repo, "origin", branch) {
            Err(error) => {
                Step::Undetermined(format!("origin/{branch} could not be read ({error})"))
            }
            Ok(live) if live.is_some() && live.map(|oid| oid.to_string()) == expected => {
                Step::Completed
            }
            // The remote does not hold the pushed commit: Land pushes again,
            // leased on the branch's recorded pre-rebase tip.
            Ok(_) => Step::NotApplied,
        };
        match &step {
            Step::Completed => {
                settle_operation(
                    repo,
                    &mutation.operation_id,
                    Settle::Applied(Some(RemoteEffect::Pushed {
                        remote: "origin".into(),
                        branch: branch.clone(),
                        force: true,
                    })),
                )?;
                if let Some(saved) = updated.pushes.get_mut(branch) {
                    saved.state = LandMaintenanceMutationState::Completed;
                    saved.pushed_oid = expected.clone();
                }
            }
            Step::NotApplied => {
                settle_operation(repo, &mutation.operation_id, Settle::NotApplied)?;
                updated.pushes.remove(branch);
            }
            Step::Undetermined(_) => {}
        }
        outcomes.push((format!("push of {branch}"), step));
    }

    for (branch, rebase) in &progress.local_rebases {
        if rebase.state != attempted {
            // A completed rebase whose branch has since been rewritten (for
            // example amended and synced) is stale: drop it and its push so
            // Land works from the branch as it is now.
            let tip = branch_tip(repo, branch)
                .ok()
                .flatten()
                .map(|oid| oid.to_string());
            let push_undetermined = outcomes.iter().any(|(what, step)| {
                *what == format!("push of {branch}") && matches!(step, Step::Undetermined(_))
            });
            if tip.is_some() && tip != rebase.rebased_oid && !push_undetermined {
                updated.local_rebases.remove(branch);
                updated.pushes.remove(branch);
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
                settle_operation(repo, &rebase.operation_id, settle)?;
                updated.local_rebases.remove(branch);
            }
            Step::Undetermined(_) => {}
        }
        outcomes.push((format!("local rebase of {branch}"), step));
    }

    if let Some(stack) = stack_config(config, marker) {
        if !has_attempted_step(&updated) && maintenance_finished(stack, &marker.key) {
            stack.land_maintenance.remove(&marker.key);
        } else {
            stack.land_maintenance.insert(marker.key.clone(), updated);
        }
    }
    let undetermined = outcomes
        .iter()
        .filter_map(|(what, step)| match step {
            Step::Undetermined(reason) => Some(format!("{what}: {reason}")),
            _ => None,
        })
        .collect::<Vec<_>>();
    Ok(if !undetermined.is_empty() {
        Resolution::Undetermined(undetermined.join("; "))
    } else if outcomes.is_empty()
        || outcomes
            .iter()
            .any(|(_, step)| matches!(step, Step::Completed))
    {
        Resolution::Completed
    } else {
        Resolution::NotApplied
    })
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

/// A pending retarget is complete when the forge base already equals the
/// target; otherwise it is dropped so Land redoes it.
fn resolve_retarget(
    provider: &Provider,
    review_key: &str,
    mutation: &crate::config::LandMaintenanceMutation,
) -> Step {
    let Ok(number) = review_key.parse::<u64>() else {
        return Step::NotApplied;
    };
    match read_review(provider, number) {
        Err(reason) => Step::Undetermined(reason),
        Ok(info) if info.base_branch.is_some() && info.base_branch == mutation.target_base => {
            Step::Completed
        }
        Ok(_) => Step::NotApplied,
    }
}

/// The commit a push segment set out to publish, from its operation record.
fn recorded_push_target(repo: &Repository, operation_id: &str) -> Option<String> {
    let record = OperationStore::new(&crate::git::gg_dir(repo))
        .load(operation_id)
        .ok()?;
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

/// A pending local rebase looks only at the rewritten branch and `HEAD`:
/// unrelated branches may move freely (#606).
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
/// the question it would have.
fn settle_operation(repo: &Repository, operation_id: &str, outcome: Settle<'_>) -> Result<()> {
    let store = OperationStore::new(&crate::git::gg_dir(repo));
    let Ok(mut record) = store.load(operation_id) else {
        return Ok(());
    };
    if record.id != operation_id {
        return Ok(());
    }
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
    if serde_json::to_vec(&record).ok() == before {
        return Ok(());
    }
    store.save(&record).map_err(|error| {
        GgError::DurabilityCheckpoint(format!(
            "failed to settle operation {operation_id} after resolving its marker: {error}"
        ))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{DirectMergeAttempt, GitLabLandingAttempt, GitLabLandingAttemptState};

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
                        "#!/bin/sh\nif [ \"$1 $2\" = \"pr view\" ] && [ -f {state}/pr ]; then cat {state}/pr; exit 0; fi\necho 'dial tcp: connection refused' >&2\nexit 1\n"
                    ),
                ),
                (
                    "glab",
                    format!(
                        "#!/bin/sh\ncase \"$*\" in *-X*|*--method*) echo \"$*\" >> {state}/posts;; esac\nif [ \"$1 $2\" = \"mr view\" ] && [ -f {state}/mr ]; then cat {state}/mr; exit 0; fi\nif [ \"$1\" = api ]; then case \"$2\" in *merge_trains*) if [ -f {state}/train_fail ]; then echo 'dial tcp: connection refused' >&2; exit 1; fi; if [ -f {state}/train ]; then cat {state}/train; exit 0; fi; echo '404 Not Found' >&2; exit 1;; projects/:id/merge_requests/*) if [ -f {state}/landing ]; then cat {state}/landing; exit 0; fi;; esac; fi\necho 'dial tcp: connection refused' >&2\nexit 1\n"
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

        fn fail_train(&self) {
            std::fs::write(self.dir.path().join("train_fail"), "").unwrap();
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
        config.get_or_create_stack("s").direct_merge_attempt = Some(DirectMergeAttempt {
            provider: "github".into(),
            number: 41,
            url: String::new(),
            source_branch: "u/s--c-1111111".into(),
            head_sha: HEAD.into(),
            target_branch: "main".into(),
            operation_id: "op_direct".into(),
        });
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
        assert!(config.stacks["s"].direct_merge_attempt.is_none());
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
        assert!(config.stacks["s"].direct_merge_attempt.is_none());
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
        assert!(config.stacks["s"].direct_merge_attempt.is_some());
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
        assert!(config.stacks["s"].direct_merge_attempt.is_none());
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
        let stack = config.get_or_create_stack("s");
        if action == QUEUE_AUTO_MERGE {
            stack.gitlab_landing_attempt = Some(attempt);
        } else {
            stack.gitlab_merge_train_queue_attempt = Some(attempt);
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
        assert!(config.stacks["s"]
            .gitlab_merge_train_queue_attempt
            .is_none());

        // Open and not queued: the request was not applied.
        std::fs::remove_file(fake.dir.path().join("train")).unwrap();
        let mut config = queue_config("queue_merge_train", true);
        let marker = only_marker(&config);
        let resolution = resolve(&repo, &mut config, &Provider::GitLab, &marker).unwrap();
        assert_eq!(resolution, Resolution::NotApplied);
        assert!(config.stacks["s"]
            .gitlab_merge_train_queue_attempt
            .is_none());

        // Auto-merge set: queued.
        fake.gitlab("opened", HEAD, true);
        let mut config = queue_config(QUEUE_AUTO_MERGE, true);
        let marker = only_marker(&config);
        assert_eq!(marker.kind, MarkerKind::GitLabLanding);
        let resolution = resolve(&repo, &mut config, &Provider::GitLab, &marker).unwrap();
        assert_eq!(resolution, Resolution::Completed);
        assert!(config.stacks["s"].gitlab_landing_attempt.is_none());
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
            let before = format!("{:?}", config.stacks["s"]);
            let marker = only_marker(&config);
            let resolution = resolve(&repo, &mut config, &Provider::GitLab, &marker).unwrap();
            assert!(
                matches!(&resolution, Resolution::Undetermined(reason) if reason.contains("could not be read")),
                "{action}: {resolution:?}"
            );
            assert_eq!(format!("{:?}", config.stacks["s"]), before, "{action}");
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
                assert_eq!(format!("{:?}", config.stacks["s"]), before, "{action}");
            }
            assert!(fake.posts().is_empty(), "{action}");
        }
    }

    fn handoff_config(action: &str) -> Config {
        let mut config = queue_config(action, true);
        let stack = config.get_or_create_stack("s");
        stack.gitlab_landing_attempt = stack.gitlab_merge_train_queue_attempt.take();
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
        let handoff = config.stacks["s"].gitlab_landing_attempt.clone().unwrap();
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
        assert!(config.stacks["s"].gitlab_landing_attempt.is_none());

        // The MR moved to another head: Undetermined, marker kept.
        fake.landing(MOVED, false, serde_json::json!({"id": 1, "sha": MOVED}));
        let mut config = handoff_config("pipeline_start");
        let marker = only_marker(&config);
        let resolution = resolve(&repo, &mut config, &Provider::GitLab, &marker).unwrap();
        assert!(
            matches!(resolution, Resolution::Undetermined(_)),
            "{resolution:?}"
        );
        assert!(config.stacks["s"].gitlab_landing_attempt.is_some());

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
        let handoff = config.stacks["s"].gitlab_landing_attempt.clone().unwrap();
        assert_eq!(handoff.state, GitLabLandingAttemptState::Completed);
        assert_eq!(handoff.pipeline_id, None);

        fake.landing(HEAD, true, serde_json::Value::Null);
        let mut config = handoff_config("squash_disable");
        let marker = only_marker(&config);
        let resolution = resolve(&repo, &mut config, &Provider::GitLab, &marker).unwrap();
        assert_eq!(resolution, Resolution::NotApplied);
        assert!(config.stacks["s"].gitlab_landing_attempt.is_none());

        std::fs::remove_file(fake.dir.path().join("landing")).unwrap();
        let mut config = handoff_config("squash_disable");
        let marker = only_marker(&config);
        let resolution = resolve(&repo, &mut config, &Provider::GitLab, &marker).unwrap();
        assert!(
            matches!(resolution, Resolution::Undetermined(_)),
            "{resolution:?}"
        );
        assert!(config.stacks["s"].gitlab_landing_attempt.is_some());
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
        assert!(config.stacks["s"]
            .gitlab_merge_train_queue_attempt
            .is_none());
    }

    /// Review Focus 2: an unreachable forge keeps the marker.
    #[cfg(unix)]
    #[test]
    fn forge_unreachable_is_undetermined_and_marker_kept() {
        let _fake = ProviderFake::new();
        let (_temp, repo) = repo();
        let mut config = direct_merge_config();
        let before = config.stacks["s"].direct_merge_attempt.clone();
        let resolved = resolve_stack(&repo, &mut config, &Provider::GitHub, "s").unwrap();
        assert!(
            matches!(&resolved[..], [(_, Resolution::Undetermined(reason))] if reason.contains("could not be read")),
            "{resolved:?}"
        );
        assert_eq!(config.stacks["s"].direct_merge_attempt, before);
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
        let resolved = resolve_stack(&repo, &mut config, &Provider::GitHub, "s").unwrap();
        assert_eq!(resolved.len(), 1);
        assert!(config.stacks["s"].direct_merge_attempt.is_none());
        assert!(config.stacks["other"].direct_merge_attempt.is_some());
    }

    /// Maintenance of a merged entry whose mapping Land has not retired yet.
    fn maintenance_config(progress: serde_json::Value) -> Config {
        let mut config = Config::default();
        let stack = config.get_or_create_stack("s");
        stack.mrs.insert("c-merged".into(), 40);
        stack
            .land_maintenance
            .insert("c-merged".into(), serde_json::from_value(progress).unwrap());
        config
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
        let progress = &config.stacks["s"].land_maintenance["c-merged"];
        assert_eq!(
            progress.retargets["41"].state,
            LandMaintenanceMutationState::Completed
        );

        // Still on the old base: the step is dropped so Land redoes it.
        fake.github("OPEN", HEAD, "u/s--c-merged");
        let mut config = maintenance_config(retarget);
        let marker = only_marker(&config);
        let resolution = resolve(&repo, &mut config, &Provider::GitHub, &marker).unwrap();
        assert_eq!(resolution, Resolution::NotApplied);
        assert!(config.stacks["s"].land_maintenance["c-merged"]
            .retargets
            .is_empty());
        assert!(list_markers(&config).is_empty());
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
        }},
        "pushes": {"u/s--c-2222222": {
            "state": "completed", "operation_id": "op_p", "pushed_oid": rebased.to_string()
        }}});

        // Still at the rebased tip: kept as the cursor Land resumes from.
        repo.reference("refs/heads/u/s--c-2222222", rebased, true, "t")
            .unwrap();
        let mut config = maintenance_config(progress.clone());
        let marker = only_marker(&config);
        resolve(&repo, &mut config, &Provider::GitHub, &marker).unwrap();
        let kept = &config.stacks["s"].land_maintenance["c-merged"];
        assert_eq!(kept.local_rebases.len(), 1);
        assert_eq!(kept.pushes.len(), 1);

        // Rewritten since (amend + sync): the rebase and its push are dropped.
        repo.reference("refs/heads/u/s--c-2222222", rewritten, true, "t")
            .unwrap();
        let mut config = maintenance_config(progress);
        let marker = only_marker(&config);
        resolve(&repo, &mut config, &Provider::GitHub, &marker).unwrap();
        let dropped = &config.stacks["s"].land_maintenance["c-merged"];
        assert!(dropped.local_rebases.is_empty());
        assert!(dropped.pushes.is_empty());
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
        assert_eq!(kept.pushes.len(), 1);
    }

    #[test]
    fn list_markers_skips_pipeline_handoffs_and_finished_maintenance() {
        let mut config = queue_config("pipeline_start", true);
        let stack = config.get_or_create_stack("s");
        stack.gitlab_landing_attempt = stack.gitlab_merge_train_queue_attempt.take();
        // A completed pipeline is a live hand-off, not a pending marker.
        if let Some(attempt) = stack.gitlab_landing_attempt.as_mut() {
            attempt.state = GitLabLandingAttemptState::Completed;
            attempt.pipeline_id = Some(4242);
        }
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
}
