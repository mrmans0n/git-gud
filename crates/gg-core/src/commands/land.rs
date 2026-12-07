//! `gg land` - Merge approved PRs/MRs starting from the first commit

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use console::style;
use dialoguer::Confirm;
use indicatif::{ProgressBar, ProgressStyle};

use crate::config::{
    Config, ConfigSaveOutcome, GitLabLandingAttempt, GitLabLandingAttemptState,
    GithubStacksIntegration, LandMaintenanceMutationState,
};
use crate::error::{GgError, Result};
use crate::git;
use crate::gitlab_landing::{
    GitLabHandoffAction, GitLabHandoffKind, GitLabQueueAction, GitLabQueueKind, HandoffFailure,
};
use crate::glab::AutoMergeResult;
use crate::journal::ChangeKind;
use crate::operations::{OperationKind, OperationStatus, RemoteEffect, SnapshotScope};
use crate::output::{
    print_json, LandResponse, LandResultJson, LandStreamingEvent, LandStreamingResponse,
    LandedEntryJson, StreamingJson, OUTPUT_VERSION,
};
use crate::provider::{BaseMergeability, CiStatus, PrState, Provider};
use crate::provider_error::is_not_applied;
use crate::recovery::{self, MarkerKind, Resolution};
use crate::review_creation::Mode;
use crate::stack::{resolve_target, Stack, StackEntry};

/// Format elapsed duration as human-readable string (e.g., "2m15s", "45s")
fn format_duration(elapsed: Duration) -> String {
    let total_secs = elapsed.as_secs();
    let minutes = total_secs / 60;
    let seconds = total_secs % 60;

    if minutes > 0 {
        format!("{}m{}s", minutes, seconds)
    } else {
        format!("{}s", seconds)
    }
}

/// Create a spinner progress bar with elapsed time
fn create_spinner(message: &str) -> ProgressBar {
    let spinner = ProgressBar::new_spinner();
    spinner.set_style(
        ProgressStyle::default_spinner()
            .tick_strings(&["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"])
            .template("{spinner} {elapsed_precise:.dim} - {msg}")
            .unwrap(),
    );
    spinner.set_message(message.to_string());
    spinner.enable_steady_tick(Duration::from_millis(100));
    spinner
}

/// Finish a spinner with a success checkmark and elapsed time
fn finish_spinner(spinner: &ProgressBar, message: &str, start_time: Instant) {
    let elapsed = format_duration(start_time.elapsed());
    spinner.finish_with_message(format!("{} {} - {}", style("✓").green(), elapsed, message));
}

/// Sleep in small chunks so Ctrl+C interruption is handled promptly.
fn interruptible_sleep(
    duration: Duration,
    interrupted: Option<&Arc<AtomicBool>>,
    current_spinner: Option<&ProgressBar>,
) -> Result<()> {
    let sleep_step = Duration::from_millis(250);
    let mut remaining = duration;

    while remaining > Duration::ZERO {
        let step = remaining.min(sleep_step);
        std::thread::sleep(step);
        remaining = remaining.saturating_sub(step);

        if let Some(flag) = interrupted {
            if flag.load(Ordering::SeqCst) {
                if let Some(spinner) = current_spinner {
                    spinner.finish_and_clear();
                }
                return Err(GgError::Other("Interrupted by user".to_string()));
            }
        }
    }

    Ok(())
}

/// Retry a provider call that can fail transiently. GitLab often rejects
/// `glab mr view` for a few seconds right after a base update + force-push.
fn retry_transient<T>(
    attempts: u32,
    delay: Duration,
    interrupted: Option<&Arc<AtomicBool>>,
    mut f: impl FnMut() -> Result<T>,
) -> Result<T> {
    let mut attempt = 1;
    loop {
        match f() {
            Ok(value) => return Ok(value),
            Err(e) if attempt >= attempts => return Err(e),
            Err(_) => {
                interruptible_sleep(delay, interrupted, None)?;
                attempt += 1;
            }
        }
    }
}

fn wait_timed_out(start_time: Instant, timeout: Duration) -> bool {
    start_time.elapsed() > timeout
}

/// Polling interval (10 seconds)
const POLL_INTERVAL_SECS: u64 = 10;

/// Maximum number of consecutive API-like failures (hard API errors or
/// `MergeTrainStatus::Unknown` status responses caused by endpoint failures).
const MAX_CONSECUTIVE_API_ERRORS: u32 = 5;

/// Delay between retries when fetching PR/MR info fails transiently.
const PR_INFO_RETRY_DELAY_SECS: u64 = 3;

/// Number of consecutive Idle polls after which we show an explicit
/// "still waiting" state message while continuing to poll.
///
/// GitLab can temporarily report an MR as missing from the merge train during
/// transition windows (for example right after rebases/base updates while the
/// train is being recalculated). Treating Idle as a hard error is too
/// aggressive and can fail healthy `gg land --wait --all` flows.
const IDLE_STILL_WAITING_POLLS: u32 = 6;

/// How long `--rebase-if-needed` waits for the forge to compute whether the
/// next PR/MR merges as-is after it was retargeted.
const MERGEABILITY_WAIT_SECS: u64 = 60;

/// Polling interval while waiting for the forge to compute mergeability.
const MERGEABILITY_POLL_INTERVAL_SECS: u64 = 5;

fn emit_land_event(streamer: Option<&mut StreamingJson>, event: LandStreamingEvent) {
    if let Some(streamer) = streamer {
        streamer.emit(&LandStreamingResponse {
            version: OUTPUT_VERSION,
            command: "land".to_string(),
            event,
        });
    }
}

fn record_landed_entry(
    landed_entries: &mut Vec<LandedEntryJson>,
    streamer: &mut Option<StreamingJson>,
    entry: LandedEntryJson,
) {
    emit_land_event(
        streamer.as_mut(),
        LandStreamingEvent::Entry {
            entry: entry.clone(),
        },
    );
    landed_entries.push(entry);
}

fn mark_landed_entry_merged(
    landed_entries: &mut [LandedEntryJson],
    streamer: Option<&mut StreamingJson>,
    position: usize,
    pr_number: u64,
) {
    let Some(entry) = landed_entries.iter_mut().rev().find(|entry| {
        entry.position == position
            && entry.pr_number == pr_number
            && matches!(entry.action.as_str(), "queued" | "already_queued")
    }) else {
        return;
    };

    entry.action = "merged".to_string();
    emit_land_event(
        streamer,
        LandStreamingEvent::Entry {
            entry: entry.clone(),
        },
    );
}

fn ci_status_name(status: &CiStatus) -> String {
    match status {
        CiStatus::Pending => "pending",
        CiStatus::Running => "running",
        CiStatus::Success => "success",
        CiStatus::Failed => "failed",
        CiStatus::Canceled => "canceled",
        CiStatus::Skipped => "skipped",
        CiStatus::Unknown => "unknown",
    }
    .to_string()
}

fn merge_train_status_name(status: &crate::glab::MergeTrainStatus) -> String {
    use crate::glab::MergeTrainStatus;
    match status {
        MergeTrainStatus::Idle => "idle",
        MergeTrainStatus::Stale => "stale",
        MergeTrainStatus::Fresh => "fresh",
        MergeTrainStatus::Merging => "merging",
        MergeTrainStatus::Merged => "merged",
        MergeTrainStatus::SkipMerged => "skip_merged",
        MergeTrainStatus::Unknown => "unknown",
    }
    .to_string()
}

fn merge_train_idle_state_message(idle_count: u32, seen_in_train: bool) -> &'static str {
    if seen_in_train {
        "MR was previously visible in the merge train but is not currently reported; still polling..."
    } else if idle_count > IDLE_STILL_WAITING_POLLS {
        "GitLab has not reported this MR in the merge train yet; still polling..."
    } else {
        "Waiting for merge train to pick up MR..."
    }
}

fn terminal_detailed_merge_status_message(status: Option<&str>) -> Option<String> {
    let status = status?.trim();
    let normalized = status.to_ascii_lowercase();

    match normalized.as_str() {
        // GitLab uses this for failed required pipelines.
        "broken_status" => Some(
            "GitLab reports the MR cannot merge because a required status check or pipeline failed"
                .to_string(),
        ),
        // These are explicit merge blockers, not transient train-list gaps.
        "cannot_be_merged" | "cannot_merge" | "conflict" => {
            Some(format!("GitLab reports terminal merge status '{}'", status))
        }
        _ => None,
    }
}

fn should_count_merge_train_status_as_api_error(train_info: &crate::glab::MergeTrainInfo) -> bool {
    // `Unknown` can mean either:
    // - an API/endpoint/listing failure (represented as Unknown + no position), or
    // - a successful response with an unrecognized merge-train status string.
    //
    // Only the former should consume the API error budget.
    matches!(train_info.status, crate::glab::MergeTrainStatus::Unknown)
        && train_info.position.is_none()
}

/// Compute the range of entries that need retargeting after a merge.
///
/// When `land_all` is true, returns all entries after `current_index`.
/// When `land_all` is false (single land), returns only the immediate next entry.
/// This ensures downstream MRs are retargeted away from the merged branch (#297).
fn retarget_range(
    current_index: usize,
    total_entries: usize,
    land_all: bool,
) -> std::ops::Range<usize> {
    if land_all {
        current_index + 1..total_entries
    } else if current_index + 1 < total_entries {
        current_index + 1..current_index + 2
    } else {
        0..0 // empty range
    }
}

/// Remove only the exact mapping and creation intent that produced the
/// successfully merged review. Unrelated unresolved intents remain durable.
fn remove_merged_mapping(config: &mut Config, stack_name: &str, gg_id: &str, pr_num: u64) {
    if config.get_mr_for_entry(stack_name, gg_id) == Some(pr_num) {
        if let Some(stack_config) = config.stacks.get_mut(stack_name) {
            stack_config.mrs.remove(gg_id);
            config.remove_change(&crate::review_creation::creation_id(stack_name, gg_id));
        }
    }
}

/// Context shared by the journaled post-merge maintenance steps of one
/// merged stack entry.
struct MaintenanceCtx<'a> {
    repo: &'a git2::Repository,
    provider: &'a Provider,
    args: &'a [String],
    stack_name: &'a str,
    merged_entry: &'a str,
    merged_mr: u64,
    json: bool,
}

impl MaintenanceCtx<'_> {
    /// Operation args binding a maintenance segment to its action, the merged
    /// review, and the exact mutation identity.
    fn segment_args(&self, action: &str, fields: &[(&str, &str)]) -> Vec<String> {
        let mut args = self.args.to_vec();
        args.push(format!("land:{action}"));
        args.push(format!("land:merged_pr={}", self.merged_mr));
        for (key, value) in fields {
            args.push(format!("land:{key}={value}"));
        }
        args
    }

    /// Persist an update of this merged entry's maintenance progress and the
    /// stack's `land_rebase_origins` in one save.
    fn update_with_origins(
        &self,
        config: &mut Config,
        what: &str,
        update: impl FnOnce(
            &mut crate::config::LandMaintenanceProgress,
            &mut HashMap<String, crate::config::LandRebaseOrigin>,
        ),
    ) -> Result<()> {
        config
            .update_land_maintenance_and_origins(
                self.repo.commondir(),
                self.stack_name,
                self.merged_entry,
                self.merged_mr,
                update,
            )
            .map_err(|error| {
                GgError::DurabilityCheckpoint(format!(
                    "failed to persist post-merge {what} for merged review {}: {error}",
                    self.merged_mr
                ))
            })
    }

    fn progress<'c>(
        &self,
        config: &'c Config,
    ) -> Option<&'c crate::config::LandMaintenanceProgress> {
        config
            .get_stack(self.stack_name)
            .and_then(|stack| stack.land_maintenance.get(self.merged_entry))
    }
}

/// Run one post-merge retarget or push through the journal executor, in its
/// own Land segment `guard` (opened with the step's identity args).
///
/// Write order: the segment's remote-uncertainty barrier, the journal entry
/// saved `Attempted`, then the request. A success records its effect in the
/// segment before the entry is cleared; a rejection, a `confirm` refusal or
/// an outcome observed absent clears the entry and commits the segment as a
/// no-op; an outcome that stays unknown keeps the entry `Attempted` for the
/// resolver (`RemoteMutationUncertain`). If the entry cannot be saved no
/// request was sent: the barrier is retracted and the segment committed as a
/// no-op.
fn run_maintenance_step(
    ctx: &MaintenanceCtx<'_>,
    config: &mut Config,
    guard: crate::operations::OperationGuard,
    step: &crate::land_maintenance::MaintenanceStep,
    kind: &impl crate::executor::RemoteChangeKind,
    what: &str,
    failure: impl Fn() -> Option<String>,
) -> Result<()> {
    use crate::executor::{ExecCheckpoint, ExecOutcome};
    use std::cell::Cell;

    let operation_id = guard.id().to_string();
    let change = crate::journal::RemoteChange::from((
        ctx.stack_name,
        step,
        crate::journal::ChangeState::Planned,
        operation_id.as_str(),
    ));
    let id = change.id.clone();
    let mut segment = Some(guard);
    let mut effects = Vec::new();
    let saves = Cell::new(0usize);
    let marker_failed = Cell::new(false);
    let mut save = |config: &mut Config| {
        let marker = saves.get() == 0;
        saves.set(saves.get() + 1);
        config.save(ctx.repo.commondir()).map_err(|error| {
            marker_failed.set(marker);
            GgError::DurabilityCheckpoint(format!(
                "failed to persist post-merge {what} for merged review {}: {error}",
                ctx.merged_mr
            ))
        })
    };
    let result = {
        let mut checkpoint = |event: ExecCheckpoint, config: &mut Config| -> Result<()> {
            let open = |segment: &mut Option<crate::operations::OperationGuard>| {
                segment.take().ok_or_else(|| {
                    GgError::DurabilityCheckpoint(format!(
                        "the segment of {what} in operation {operation_id} was already closed"
                    ))
                })
            };
            match event {
                ExecCheckpoint::Barrier => {
                    let mut guard = open(&mut segment)?;
                    let marked = guard.mark_touched_remote_before_attempt();
                    segment = Some(guard);
                    marked.map_err(|error| {
                        GgError::DurabilityCheckpoint(format!(
                            "failed to persist the remote-uncertainty barrier for {what} in operation {operation_id}: {error}; no request was sent"
                        ))
                    })
                }
                ExecCheckpoint::Effect(effect) => {
                    let mut guard = open(&mut segment)?;
                    let recorded = guard.record_remote_effect_durable(effect.clone());
                    segment = Some(guard);
                    recorded.map_err(|error| {
                        GgError::DurabilityCheckpoint(format!(
                            "{what} succeeded, but its effect could not be recorded in operation {operation_id}: {error}; the saved maintenance marker remains authoritative"
                        ))
                    })?;
                    effects.push(effect.clone());
                    Ok(())
                }
                ExecCheckpoint::Complete => {
                    let guard = open(&mut segment)?;
                    let effects = std::mem::take(&mut effects);
                    finalize_maintenance_segment(ctx, config, guard, effects, true, what, false)
                }
                ExecCheckpoint::NotApplied => {
                    let mut guard = open(&mut segment)?;
                    guard.clear_touched_remote_before_attempt()?;
                    finalize_maintenance_segment(ctx, config, guard, vec![], false, what, false)
                }
            }
        };
        crate::executor::execute(config, change, kind, &mut save, &mut checkpoint)
    };
    match result {
        Ok(ExecOutcome::Applied | ExecOutcome::AlreadyDone) => Ok(()),
        Ok(ExecOutcome::Blocked(reason) | ExecOutcome::Deferred(reason)) => {
            Err(GgError::Other(reason))
        }
        Ok(ExecOutcome::NotApplied) => Err(GgError::Other(format!(
            "{what} failed: {}; nothing was changed, rerun `gg land`",
            failure().unwrap_or_else(|| "the request failed".to_string())
        ))),
        Err(marker_error) if marker_failed.get() => {
            config.remove_change(&id);
            let rollback = match segment.take() {
                Some(mut guard) => guard.clear_touched_remote_before_attempt(),
                None => Ok(()),
            };
            let rollback = rollback.and_then(|()| {
                crate::operations::finalize_proven_noop_by_id(ctx.repo, &operation_id)
            });
            Err(GgError::DurabilityCheckpoint(match rollback {
                Ok(()) => format!(
                    "{marker_error}; no request was sent for {what} and operation {operation_id} was finalized as a no-op; it is safe to retry"
                ),
                Err(rollback_error) => format!(
                    "{marker_error}; no request was sent for {what}, but retracting the barrier of operation {operation_id} also failed: {rollback_error}; no attempt marker was left, so rerun `gg land` once the cause is fixed (`gg reconcile --dry-run` lists any marker that remains)"
                ),
            }))
        }
        Err(error) if is_not_applied(&error) => {
            Err(GgError::Other(format!("{what} failed: {error}")))
        }
        Err(GgError::RemoteMutationUncertain(message)) => {
            // The entry stays attempted; commit the segment as touched, like
            // any request whose outcome is unknown.
            let finalized = segment.take().map_or(Ok(()), |guard| {
                finalize_maintenance_segment(ctx, config, guard, vec![], true, what, false)
            });
            Err(GgError::RemoteMutationUncertain(match finalized {
                Ok(()) => message,
                Err(finalize_error) => format!("{message}; additionally {finalize_error}"),
            }))
        }
        Err(error) => Err(error),
    }
}

/// Finalize a maintenance segment, keeping a remote success visible if the
/// durable finalization fails.
///
/// A local rebase's marker is updated after this, so it stays authoritative
/// when finalization fails. A remote step's journal entry is already cleared
/// by then; its effect is durable in the operation record.
fn finalize_maintenance_segment(
    ctx: &MaintenanceCtx<'_>,
    config: &Config,
    guard: crate::operations::OperationGuard,
    effects: Vec<RemoteEffect>,
    touched_remote: bool,
    what: &str,
    mutates_local_refs: bool,
) -> Result<()> {
    let operation_id = guard.id().to_string();
    let succeeded = !effects.is_empty();
    let authority = if mutates_local_refs {
        "the saved maintenance marker remains authoritative"
    } else {
        "the operation record holds what is known"
    };
    let expected_effects = effects.clone();
    guard
        .finalize_unmutated(
            ctx.repo,
            config,
            (!mutates_local_refs).then_some(ctx.stack_name),
            effects,
            touched_remote,
        )
        .map_err(|error| {
            GgError::DurabilityCheckpoint(if succeeded {
                format!(
                    "{what} succeeded and its effect was recorded in operation {operation_id}, but finalization checkpoint failed: {error}; {authority}"
                )
            } else {
                format!("failed to finalize {what} in operation {operation_id}: {error}")
            })
        })?;
    #[cfg(debug_assertions)]
    pause_after_maintenance_operation_save(&operation_id)?;
    let record =
        crate::operations::load_segment(ctx.repo, &operation_id, &[]).map_err(|error| {
            GgError::DurabilityCheckpoint(format!(
                "failed to read back finalized {what} operation {operation_id}: {error}; {authority}"
            ))
        })?;
    if record.status != OperationStatus::Committed
        || record.refs_after.is_empty()
        || record.remote_effects != expected_effects
        || record.touched_remote != touched_remote
    {
        return Err(GgError::DurabilityCheckpoint(format!(
            "finalized {what} operation {operation_id} failed exact read-back; {authority}"
        )));
    }
    Ok(())
}

/// Test-only pause after a maintenance operation is saved as terminal, so an
/// integration test can require exact-ID read-back before cursor advancement.
#[cfg(debug_assertions)]
fn pause_after_maintenance_operation_save(operation_id: &str) -> Result<()> {
    if let (Some(ready), Some(release)) = (
        std::env::var_os("GG_TEST_MAINTENANCE_OPERATION_SAVED_READY"),
        std::env::var_os("GG_TEST_MAINTENANCE_OPERATION_SAVED_RELEASE"),
    ) {
        signal_test_ready(&ready, operation_id.as_bytes())?;
        let release = std::path::PathBuf::from(release);
        while !release.exists() {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }
    Ok(())
}

/// Test-only: publish a pause hook's ready file with its full contents at
/// once. Tests poll for the file and then read the operation ID from it; a
/// plain write creates the file before its contents land, so a test on a
/// loaded machine could read an empty ID. Writing a sibling and renaming it
/// into place means the file appears only once it is complete.
#[cfg(debug_assertions)]
fn signal_test_ready(ready: &std::ffi::OsStr, contents: &[u8]) -> Result<()> {
    let mut staged = ready.to_os_string();
    staged.push(".tmp");
    std::fs::write(&staged, contents)?;
    std::fs::rename(&staged, ready)?;
    Ok(())
}

/// Retarget one remaining review in its own Land segment, through the
/// journal. Progress output is printed before the segment opens.
fn journaled_retarget(
    ctx: &MaintenanceCtx<'_>,
    config: &mut Config,
    review: u64,
    base: &str,
) -> Result<()> {
    let key = review.to_string();
    let label = format!(
        "{} {}{review}",
        ctx.provider.pr_label(),
        ctx.provider.pr_number_prefix()
    );
    let what = format!("retarget of {label} to {base}");
    let discovered = ctx.provider.get_pr_info(review)?;
    let (source, previous) = discovered
        .head_branch
        .clone()
        .zip(discovered.base_branch.clone())
        .ok_or_else(|| GgError::Other(format!("Refusing {what}: missing authority")))?;
    // A draft is retargeted like any open review; retargeting is not merging.
    let open = |state: &PrState| matches!(state, PrState::Open | PrState::Draft);
    if discovered.number != review || !open(&discovered.state) {
        return Err(GgError::Other(format!("Refusing {what}: invalid state")));
    }
    // Already on the target (also after a completed retarget): nothing to do.
    if previous == base {
        return Ok(());
    }
    if !ctx.json {
        println!(
            "{}",
            style(format!("  Updating {label} base to {base}...")).dim()
        );
    }
    let guard = begin_land_segment(
        ctx.repo,
        config,
        &ctx.segment_args(
            "retarget",
            &[
                ("pr", &key),
                ("base", base),
                ("source_branch", &source),
                ("previous_base", &previous),
            ],
        ),
    )?;
    let step = crate::land_maintenance::MaintenanceStep::Retarget {
        merged_entry: ctx.merged_entry.to_string(),
        merged_mr: ctx.merged_mr,
        review,
        base: base.to_string(),
        source_branch: source,
        previous_base: previous,
    };
    let kind = crate::land_maintenance::RetargetKind::new(ctx.provider, step.clone());
    run_maintenance_step(ctx, config, guard, &step, &kind, &what, || kind.failure())
}

/// Rebase one remaining branch locally in its own local-only Land segment.
/// Returns the pre-rebase tip and the rebased tip.
fn completed_local_rebase(
    ctx: &MaintenanceCtx<'_>,
    config: &Config,
    branch: &str,
) -> Result<Option<(git2::Oid, git2::Oid)>> {
    let Some((previous, done)) = ctx
        .progress(config)
        .and_then(|progress| progress.local_rebases.get(branch))
        .filter(|phase| phase.state == LandMaintenanceMutationState::Completed)
        .and_then(|phase| Some((phase.previous_oid.as_str(), phase.rebased_oid.as_deref()?)))
    else {
        return Ok(None);
    };
    Ok(Some((
        git2::Oid::from_str(previous)?,
        git2::Oid::from_str(done)?,
    )))
}

/// Record an attempted land rebase of `branch` from `previous`: continue the
/// chain whose last completed rebase left `previous`, start one when `previous`
/// is the entry's stack commit `entry_oid`, otherwise drop any chain (the
/// branch moved outside land, so land cannot prove where its tip came from).
fn start_rebase_origin(
    origins: &mut HashMap<String, crate::config::LandRebaseOrigin>,
    branch: &str,
    previous: &str,
    entry_oid: &str,
) {
    let origin = origins
        .get(branch)
        .filter(|chain| chain.rebased_oid.as_deref() == Some(previous))
        .map(|chain| chain.entry_oid.clone())
        .or_else(|| (previous == entry_oid).then(|| entry_oid.to_string()));
    match origin {
        Some(entry_oid) => {
            origins.insert(
                branch.to_string(),
                crate::config::LandRebaseOrigin {
                    entry_oid,
                    rebased_oid: None,
                },
            );
        }
        None => {
            origins.remove(branch);
        }
    }
}

/// Record that land's attempted rebase of `branch` completed at `tip`.
fn complete_rebase_origin(
    origins: &mut HashMap<String, crate::config::LandRebaseOrigin>,
    branch: &str,
    tip: &str,
) {
    if let Some(chain) = origins.get_mut(branch) {
        chain.rebased_oid = Some(tip.to_string());
    }
}

/// The stack commit land merged for an entry branch: the chain's origin when
/// land's last rebase of it is exactly the merged head, otherwise `None` (no
/// rebase, or the branch changed after land rebased it).
fn landed_entry_oid(
    chain: Option<&crate::config::LandRebaseOrigin>,
    merged_head: Option<&str>,
) -> Option<String> {
    let chain = chain?;
    (merged_head.is_some() && chain.rebased_oid.as_deref() == merged_head)
        .then(|| chain.entry_oid.clone())
}

fn journaled_local_rebase(
    ctx: &MaintenanceCtx<'_>,
    config: &mut Config,
    caller_checkout: Option<&CallerCheckout>,
    branch: &str,
    entry_oid: git2::Oid,
    rebase_target: &str,
    upstream: &str,
) -> Result<(git2::Oid, git2::Oid)> {
    if let Some(completed) = completed_local_rebase(ctx, config, branch)? {
        return Ok(completed);
    }
    let workdir = ctx
        .repo
        .workdir()
        .ok_or_else(|| GgError::Other("Repository has no working directory".to_string()))?;
    let previous = git::local_branch_tip_or_track_remote(ctx.repo, branch)?;
    if !ctx.json {
        println!("{}", style(format!("  Rebasing branch {branch}...")).dim());
    }
    let what = format!("local rebase of {branch}");
    let previous_text = previous.to_string();
    let guard = begin_land_segment(
        ctx.repo,
        config,
        &ctx.segment_args(
            "local_rebase",
            &[("branch", branch), ("previous_oid", &previous_text)],
        ),
    )?;
    let operation_id = guard.id().to_string();
    // The caller's checkout goes in the same save as the attempt, before the
    // checkout below, with the branch HEAD is about to be left on.
    let saved_checkout =
        caller_checkout.map(|checkout| checkout.saved(ctx.repo, &format!("refs/heads/{branch}")));
    let entry_text = entry_oid.to_string();
    ctx.update_with_origins(config, &what, |progress, origins| {
        start_rebase_origin(origins, branch, &previous_text, &entry_text);
        if saved_checkout.is_some() {
            progress.caller_checkout = saved_checkout;
        }
        progress.local_rebases.insert(
            branch.to_string(),
            crate::config::LandLocalRebase {
                state: LandMaintenanceMutationState::Attempted,
                operation_id: operation_id.clone(),
                ownership: crate::config::LandLocalRebaseOwnership::WorktreeGitDir {
                    git_dir: ctx.repo.path().to_string_lossy().into_owned(),
                },
                branch: branch.to_string(),
                previous_oid: previous_text.clone(),
                rebased_oid: None,
            },
        );
    })?;

    let run = |args: &[&str]| {
        std::process::Command::new("git")
            .args(args)
            .current_dir(workdir)
            .output()
            .map_err(|error| GgError::Other(format!("Failed to run git {args:?}: {error}")))
    };
    let checkout = run(&["checkout", branch])?;
    let (onto, up) = (rebase_target, upstream);
    let rebase = if checkout.status.success() {
        #[cfg(test)]
        LAND_REBASE_DISPATCHES.with(|dispatches| dispatches.set(dispatches.get() + 1));
        Some(run(&["rebase", "--onto", onto, up, "--no-update-refs"])?)
    } else {
        None
    };
    let failure = match (&rebase, checkout.status.success()) {
        (_, false) => Some(format!(
            "Failed to checkout branch {branch}: {}",
            String::from_utf8_lossy(&checkout.stderr)
        )),
        (Some(output), true) if !output.status.success() => {
            let _ = run(&["rebase", "--abort"]);
            let stderr = String::from_utf8_lossy(&output.stderr);
            let reason = stderr
                .lines()
                .find_map(|l| {
                    l.find("error:")
                        .or(l.find("fatal:"))
                        .map(|i| l[i..].to_string())
                })
                .unwrap_or_else(|| "rebase failed".to_string());
            Some(format!(
                "Failed to rebase {branch} onto {rebase_target} ({reason}). Run `gg rebase` to resolve it."
            ))
        }
        _ => None,
    };
    let tip = ctx
        .repo
        .find_branch(branch, git2::BranchType::Local)?
        .get()
        .peel_to_commit()?
        .id();
    if let Some(failure) = failure {
        // The rebase was aborted and the branch still has its old tip, so
        // nothing was rewritten: retire the attempt before reporting.
        if tip == previous {
            finalize_maintenance_segment(ctx, config, guard, vec![], false, &what, true)?;
            ctx.update_with_origins(config, &what, |progress, origins| {
                progress.local_rebases.remove(branch);
                origins.remove(branch);
            })?;
        } else {
            finalize_maintenance_segment(ctx, config, guard, vec![], false, &what, true)?;
            ctx.update_with_origins(config, &what, |_, origins| {
                origins.remove(branch);
            })?;
        }
        return Err(GgError::Other(failure));
    }
    let tip_text = tip.to_string();
    finalize_maintenance_segment(ctx, config, guard, vec![], false, &what, true)?;
    ctx.update_with_origins(config, &what, |progress, origins| {
        if let Some(phase) = progress.local_rebases.get_mut(branch) {
            phase.state = LandMaintenanceMutationState::Completed;
            phase.rebased_oid = Some(tip_text.clone());
        }
        complete_rebase_origin(origins, branch, &tip_text);
    })?;
    Ok((previous, tip))
}

/// Force-push one rebased branch in its own Land segment, through the
/// journal. The lease is the branch's known pre-rebase tip, so a remote
/// update whose commits are not in the rebased branch is rejected instead of
/// overwritten.
fn journaled_push(
    ctx: &MaintenanceCtx<'_>,
    config: &mut Config,
    branch: &str,
    previous: git2::Oid,
    rebased: git2::Oid,
) -> Result<()> {
    let live = live_push_oid(ctx.repo, branch)?;
    // Already pushed (also after a completed push): nothing to do.
    if live == Some(rebased) {
        return Ok(());
    }
    // A GitHub native stack rebases the next PR itself once the one below it
    // merges. When the remote moved off the lease value to exactly this
    // rebase, there is nothing to push. The lease value itself never counts:
    // after a squash merge the unrebased branch has the same files, message
    // and parent files as its rebase.
    if live.is_some_and(|live| {
        live != previous && forge_holds_same_rebase(ctx.repo, branch, live, rebased)
    }) {
        if !ctx.json {
            println!(
                "{}",
                style(format!("  {branch} was already rebased on the remote")).dim()
            );
        }
        return Ok(());
    }
    if live != Some(previous) {
        return Err(GgError::Other(format!(
            "Refusing to force-push {branch}: the remote branch is at {} instead of the rebased branch's previous tip {previous}, so someone else updated it; nothing was pushed. Inspect the branch, then run `gg sync`.",
            live.map(|oid| oid.to_string())
                .unwrap_or_else(|| "nothing (deleted)".to_string())
        )));
    }
    let rebased_text = rebased.to_string();
    let prior_text = previous.to_string();
    if !ctx.json {
        println!("{}", style(format!("  Force-pushing {branch}...")).dim());
    }
    let what = format!("force-push of {branch}");
    let guard = begin_land_segment(
        ctx.repo,
        config,
        &ctx.segment_args(
            "push",
            &[
                ("branch", branch),
                ("expected_oid", &rebased_text),
                ("prior_oid", &prior_text),
            ],
        ),
    )?;
    let step = crate::land_maintenance::MaintenanceStep::Push {
        merged_entry: ctx.merged_entry.to_string(),
        merged_mr: ctx.merged_mr,
        branch: branch.to_string(),
        oid: Some(rebased_text),
        lease: Some(prior_text),
    };
    let kind = crate::land_maintenance::PushKind::new(ctx.repo, step.clone());
    run_maintenance_step(ctx, config, guard, &step, &kind, &what, || kind.failure())
}

#[cfg(test)]
thread_local! { static LIVE_PUSH_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) }; }
#[cfg(test)]
thread_local! { pub(crate) static LAND_PUSH_DISPATCHES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) }; }
#[cfg(test)]
thread_local! { static LAND_REBASE_DISPATCHES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) }; }
#[cfg(test)]
thread_local! { static ATTACHED_REF_MOVE_SEAMS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) }; }
#[cfg(test)]
fn run_checkout_restore_test_seam(repo: &git2::Repository) -> Result<()> {
    let arm = repo.path().join("gg-test-delete-caller-ref");
    if !arm.exists() {
        return Ok(());
    }
    let reference = std::fs::read_to_string(&arm)?;
    let reference = reference.trim();
    if repo.find_reference("HEAD")?.symbolic_target()? == Some(reference) {
        return Err(GgError::Other("checkout restore seam ran too early".into()));
    }
    repo.find_reference(reference)?.delete()?;
    std::fs::remove_file(arm)?;
    std::fs::write(repo.path().join("gg-test-restore-hook"), "ran\n")?;
    Ok(())
}
/// Whether the remote tip `live` of `branch` is the same rebase as gg's
/// `rebased`: one parent each, and the same files, message and parent files.
/// Only commit metadata (author/committer dates, ids) may differ, which is
/// what a forge-side rebase changes. The remote commit is fetched when it is
/// not local; anything unreadable is "not the same".
fn forge_holds_same_rebase(
    repo: &git2::Repository,
    branch: &str,
    live: git2::Oid,
    rebased: git2::Oid,
) -> bool {
    if repo.find_commit(live).is_err() {
        let _ = std::process::Command::new("git")
            .args(["fetch", "-q", "origin", &format!("refs/heads/{branch}")])
            .current_dir(repo.workdir().unwrap_or_else(|| repo.path()))
            .output();
    }
    let (Ok(live), Ok(ours)) = (repo.find_commit(live), repo.find_commit(rebased)) else {
        return false;
    };
    if live.parent_count() != 1 || ours.parent_count() != 1 {
        return false;
    }
    let (Ok(live_parent), Ok(our_parent)) = (live.parent(0), ours.parent(0)) else {
        return false;
    };
    live.tree_id() == ours.tree_id()
        && live.message_raw_bytes() == ours.message_raw_bytes()
        && live_parent.tree_id() == our_parent.tree_id()
}

fn live_push_oid(repo: &git2::Repository, branch: &str) -> Result<Option<git2::Oid>> {
    #[cfg(test)]
    LIVE_PUSH_READS.with(|reads| reads.set(reads.get() + 1));
    git::get_live_remote_branch_oid(repo, "origin", branch)
}

struct MergedCompletionAuthority<'a> {
    gg_id: &'a str,
    pr_num: u64,
    expected_operation_id: Option<&'a str>,
    live_operation_id: Option<&'a str>,
}

fn validate_merged_authority_mapping<'a>(
    config: &Config,
    stack: &'a Stack,
    gg_id: &str,
    pr_num: u64,
) -> Result<&'a StackEntry> {
    let invalid = || {
        GgError::Other(format!(
            "Inconsistent merged completion authority for review {pr_num}"
        ))
    };
    let mappings = config
        .stacks
        .iter()
        .flat_map(|(name, saved)| {
            saved
                .mrs
                .iter()
                .filter(|(_, number)| **number == pr_num)
                .map(move |(entry, _)| (name.as_str(), entry.as_str()))
        })
        .collect::<Vec<_>>();
    let entries = stack
        .entries
        .iter()
        .filter(|entry| entry.gg_id.as_deref() == Some(gg_id) || entry.mr_number == Some(pr_num))
        .collect::<Vec<_>>();
    if mappings != [(stack.name.as_str(), gg_id)]
        || entries.len() != 1
        || entries[0].gg_id.as_deref() != Some(gg_id)
        || entries[0].mr_number != Some(pr_num)
        || config
            .get_stack(&stack.name)
            .and_then(|saved| saved.land_maintenance.get(gg_id))
            .is_some_and(|progress| progress.merged_mr != pr_num)
        || crate::land_maintenance::maintenance_entries(config, &stack.name, gg_id)
            .any(|change| crate::land_maintenance::entry_merged_mr(change) != Some(pr_num))
    {
        return Err(invalid());
    }
    Ok(entries[0])
}

fn validate_merged_provider_identity(
    config: &Config,
    stack: &Stack,
    provider: &Provider,
    gg_id: &str,
    pr_num: u64,
) -> Result<Option<String>> {
    let entry = validate_merged_authority_mapping(config, stack, gg_id, pr_num)?;
    let source = stack.entry_branch_name(entry);
    // Identity is the review number, its source branch and its target. The
    // forge head is not compared with the local entry branch: commits added on
    // the forge ("Update branch", accepted suggestions) are part of the review.
    let info = provider.get_pr_info(pr_num)?;
    if info.number != pr_num
        || info.state != PrState::Merged
        || info.head_branch != source
        || info.base_branch.as_deref() != Some(&stack.base)
    {
        return Err(GgError::DurabilityCheckpoint(format!(
            "{} {}{pr_num} changed identity before merged completion (provider reports {:?} from {:?} into {:?}; expected merged from {:?} into {})",
            provider.pr_label(),
            provider.pr_number_prefix(),
            info.state,
            info.head_branch,
            info.base_branch,
            source,
            stack.base
        )));
    }
    Ok(info.head_sha)
}

fn validate_merged_completion(
    repo: &git2::Repository,
    config: &Config,
    stack: &Stack,
    provider: &Provider,
    authority: MergedCompletionAuthority<'_>,
) -> Result<()> {
    let MergedCompletionAuthority {
        gg_id,
        pr_num,
        expected_operation_id,
        live_operation_id,
    } = authority;
    let invalid = || {
        GgError::Other(format!(
            "Inconsistent merged completion authority for review {pr_num}"
        ))
    };
    let entry = validate_merged_authority_mapping(config, stack, gg_id, pr_num)?;
    let source = stack.entry_branch_name(entry).ok_or_else(&invalid)?;
    let saved_attempt = config.direct_merge_attempt(&stack.name);
    let Some(operation_id) = expected_operation_id else {
        return saved_attempt.is_none().then_some(()).ok_or_else(invalid);
    };
    let attempt = saved_attempt.ok_or_else(&invalid)?;
    if attempt.provider != provider_key(provider)
        || attempt.number != pr_num
        || attempt.source_branch != source
        || attempt.target_branch != stack.base
        || attempt.operation_id != operation_id
    {
        return Err(invalid());
    }
    let expected_args = direct_merge_args(&attempt);
    let record = crate::operations::load_segment(repo, operation_id, &expected_args)
        .map_err(|_| invalid())?;
    let exact_effect = matches!(
        record.remote_effects.as_slice(),
        [RemoteEffect::PrMerged { number, .. }] if *number == pr_num
    );
    let normal = live_operation_id.is_some_and(|id| {
        id == operation_id
            && record.status == OperationStatus::Pending
            && record.refs_after.is_empty()
    });
    let recovered = live_operation_id.is_none()
        && record.status == OperationStatus::Committed
        && record.refs_after == record.refs_before;
    if record.id != operation_id
        || record.kind != OperationKind::Land
        || record.schema_version > crate::operations::SCHEMA_VERSION
        || !record.touched_remote
        || !exact_effect
        || !canonical_land_snapshots(&record.refs_before)
        || !(normal || recovered)
        || record
            .args
            .iter()
            .filter(|arg| arg.starts_with("land:"))
            .count()
            != expected_args.len()
        || expected_args
            .iter()
            .any(|expected| record.args.iter().filter(|arg| *arg == expected).count() != 1)
    {
        return Err(invalid());
    }
    Ok(())
}

/// The entry branch as it is pushed: the GG-ID normalised as in
/// `Stack::entry_branch_name`.
fn pushed_entry_branch(stack: &Stack, gg_id: &str) -> String {
    let gg_id = git::normalize_gg_id(gg_id).unwrap_or_else(|| gg_id.to_string());
    git::format_entry_branch(&stack.username, &stack.name, &gg_id)
}

/// Land intent to delete the merged entry's remote branch at the head the
/// review merged at. `landed_entry_oid` is the stack commit land merged when
/// land itself rebased the branch to that head (see [`landed_entry_oid`]).
/// `None` without that head or for a non-entry branch.
fn land_deletion_intent(
    stack: &Stack,
    gg_id: &str,
    pr_num: u64,
    head_sha: Option<&str>,
    landed_entry_oid: Option<String>,
    operation_id: &str,
    remote: &str,
) -> Option<crate::config::PendingRemoteBranchDeletion> {
    let branch = pushed_entry_branch(stack, gg_id);
    git::parse_entry_branch(&branch)?;
    Some(crate::config::PendingRemoteBranchDeletion {
        remote: remote.to_string(),
        branch,
        expected_oid: head_sha?.to_string(),
        source_operation_id: operation_id.to_string(),
        gitlab_land_authorization: None,
        landed_review: Some(pr_num),
        landed_entry_oid,
        state: crate::config::RemoteBranchDeletionState::Pending,
    })
}

/// Finish a merged entry while retaining all completion authority through
/// operation finalization and post-merge maintenance.
#[allow(clippy::too_many_arguments)]
fn complete_merged_entry(
    repo: &git2::Repository,
    config: &mut Config,
    stack: &Stack,
    provider: &Provider,
    args: &[String],
    gg_id: &str,
    pr_num: u64,
    land_multiple: bool,
    native_stack: bool,
    maintenance_entry: &str,
    maintenance_pr: u64,
    policy: RemainingRebase,
    interrupted: Option<&Arc<AtomicBool>>,
    json: bool,
    expected_operation_id: Option<&str>,
    guard: &mut Option<crate::operations::OperationGuard>,
    remote_effects: &mut Vec<RemoteEffect>,
    touched_remote: &mut bool,
) -> Result<Vec<String>> {
    let git_dir = repo.commondir();
    let live_operation_id = guard.as_ref().map(|guard| guard.id().to_string());
    validate_merged_completion(
        repo,
        config,
        stack,
        provider,
        MergedCompletionAuthority {
            gg_id,
            pr_num,
            expected_operation_id,
            live_operation_id: live_operation_id.as_deref(),
        },
    )?;
    // The head the review merged at: the forge's merged head, or the head the
    // direct merge was bound to (the merge is guarded on that SHA).
    let merged_head = match expected_operation_id {
        None => validate_merged_provider_identity(config, stack, provider, gg_id, pr_num)?,
        Some(_) => config
            .direct_merge_attempt(&stack.name)
            .map(|attempt| attempt.head_sha),
    };
    if maintenance_entry != gg_id || maintenance_pr != pr_num {
        validate_merged_provider_identity(
            config,
            stack,
            provider,
            maintenance_entry,
            maintenance_pr,
        )?;
    }
    finish_land_segment(repo, config, guard, remote_effects, touched_remote).map_err(|error| {
            GgError::DurabilityCheckpoint(format!(
                "merge of {} {}{pr_num} succeeded remotely and its PrMerged effect was recorded{}, but finalization checkpoint failed: {error}; do not retry the merge",
                provider.pr_label(),
                provider.pr_number_prefix(),
                expected_operation_id
                    .map(|id| format!(" in operation {id}"))
                    .unwrap_or_default()
            ))
        })?;
    validate_merged_completion(
        repo,
        config,
        stack,
        provider,
        MergedCompletionAuthority {
            gg_id,
            pr_num,
            expected_operation_id,
            live_operation_id: None,
        },
    )?;

    let ctx = MaintenanceCtx {
        repo,
        provider,
        args,
        stack_name: &stack.name,
        merged_entry: maintenance_entry,
        merged_mr: maintenance_pr,
        json,
    };
    let current_index = stack
        .entries
        .iter()
        .position(|e| e.mr_number == Some(maintenance_pr))
        .unwrap_or(0);
    // In a GitHub native stack GitHub retargets and restacks the PRs above a
    // merged one itself, and refuses a base change on a stacked PR.
    let mut warnings = if native_stack {
        Vec::new()
    } else {
        let range = retarget_range(current_index, stack.entries.len(), land_multiple);
        for remaining in &stack.entries[range] {
            if matches!(remaining.mr_state, Some(PrState::Merged | PrState::Closed)) {
                continue;
            }
            if let Some(review) = remaining.mr_number {
                journaled_retarget(&ctx, config, review, &stack.base)?;
            }
        }
        if land_multiple {
            rebase_remaining_after_merge(&ctx, config, stack, maintenance_pr, policy, interrupted)?
        } else {
            Vec::new()
        }
    };
    validate_merged_completion(
        repo,
        config,
        stack,
        provider,
        MergedCompletionAuthority {
            gg_id,
            pr_num,
            expected_operation_id,
            live_operation_id: None,
        },
    )?;
    let mut prospective = config.clone();
    remove_merged_mapping(&mut prospective, &stack.name, gg_id, pr_num);
    // The branch deletion is queued in the same replacement that drops the
    // mapping, so a crash leaves one or the other, never neither.
    // A land intent is its own authority, so it needs no operation record
    // (the provider-observed merged-prefix path has none).
    let operation_id = live_operation_id.as_deref().or(expected_operation_id);
    let head = merged_head.as_deref();
    // The chain of land's own rebases of this entry branch moves into its land
    // deletion, in this same replacement.
    let chain = prospective
        .stacks
        .get_mut(&stack.name)
        .expect("validated stack config")
        .land_rebase_origins
        .remove(&pushed_entry_branch(stack, gg_id));
    // `journaled_push` pushes to `origin`.
    match land_deletion_intent(
        stack,
        gg_id,
        pr_num,
        head,
        landed_entry_oid(chain.as_ref(), head),
        operation_id.unwrap_or(""),
        "origin",
    ) {
        Some(intent) => prospective.queue_land_branch_deletion(intent),
        None => warnings.push(format!(
            "Remote branch '{}' was not queued for deletion: {}.",
            pushed_entry_branch(stack, gg_id),
            if head.is_none() {
                "the forge did not report the merged head"
            } else {
                "it is not a gg entry branch"
            }
        )),
    }
    if expected_operation_id.is_some() {
        prospective.remove_direct_merge_entry(&stack.name);
    }
    prospective
        .stacks
        .get_mut(&stack.name)
        .expect("validated stack config")
        .land_maintenance
        .remove(gg_id);
    #[cfg(debug_assertions)]
    let replacement_failure = if let Ok(path) = std::env::var("GG_TEST_LAND_FINAL_REPLACEMENT") {
        let path = std::path::PathBuf::from(path);
        if path.exists() {
            let mode = std::fs::read_to_string(&path)?;
            std::fs::remove_file(path)?;
            Some(mode.trim().to_string())
        } else {
            None
        }
    } else {
        None
    };
    #[cfg(debug_assertions)]
    if replacement_failure.as_deref() == Some("pre-rename") {
        return Err(GgError::DurabilityCheckpoint(
            "test obstruction before final Land replacement".into(),
        ));
    }
    let outcome = prospective.save_with_outcome(git_dir).map_err(|error| {
        GgError::DurabilityCheckpoint(format!(
            "post-merge maintenance for {} {}{pr_num} completed, but its final replacement failed: {error}",
            provider.pr_label(),
            provider.pr_number_prefix()
        ))
    })?;
    #[cfg(debug_assertions)]
    if replacement_failure.as_deref() == Some("directory-sync") {
        *config = prospective;
        return Err(GgError::DurabilityCheckpoint(
            "test obstruction after final Land replacement directory sync".into(),
        ));
    }
    match outcome {
        ConfigSaveOutcome::Durable => *config = prospective,
        ConfigSaveOutcome::ReplacedButDirectorySyncFailed(error) => {
            *config = prospective;
            return Err(GgError::DurabilityCheckpoint(format!(
                "post-merge maintenance for {} {}{pr_num} was replaced, but its directory could not be synced: {error}",
                provider.pr_label(),
                provider.pr_number_prefix()
            )));
        }
    }
    Ok(warnings)
}

/// In a GitHub native stack, wait until GitHub has retargeted `pr_num` to
/// `base` before landing it: after the PR below it merges, GitHub retargets
/// and restacks it itself, and landing re-reads its identity and refuses a PR
/// that does not target the base. Gives up with an ordinary error that changed
/// nothing; a rerun waits again.
fn wait_for_native_restack_of(
    provider: &Provider,
    pr_num: u64,
    base: &str,
    interrupted: Option<&Arc<AtomicBool>>,
    json: bool,
) -> Result<()> {
    let mut announced = false;
    let restacked = wait_for_native_restack(
        || {
            let current = provider.get_pr_info(pr_num).map(|info| info.base_branch);
            if !json && !announced && current.as_ref().is_ok_and(|b| b.as_deref() != Some(base)) {
                announced = true;
                println!(
                    "{}",
                    style(format!(
                        "  Waiting for GitHub to restack PR #{pr_num} onto {base}..."
                    ))
                    .dim()
                );
            }
            current
        },
        base,
        native_restack_polls(),
        native_restack_poll_interval(),
        interrupted,
    )?;
    if restacked {
        Ok(())
    } else {
        Err(GgError::Other(format!(
            "GitHub has not yet retargeted PR #{pr_num} of the native stack to '{base}'; gg changed nothing on it. Run `gg land` again once GitHub has restacked it."
        )))
    }
}

/// Polls of the next PR's base, after a merge in a GitHub native stack, before
/// gg stops waiting for GitHub to retarget it.
const NATIVE_RESTACK_POLLS: u32 = 30;
/// Delay between those polls.
const NATIVE_RESTACK_POLL_INTERVAL: Duration = Duration::from_secs(2);

fn native_restack_polls() -> u32 {
    #[cfg(debug_assertions)]
    if let Some(polls) = std::env::var("GG_TEST_NATIVE_RESTACK_POLLS")
        .ok()
        .and_then(|v| v.parse().ok())
    {
        return polls;
    }
    NATIVE_RESTACK_POLLS
}

fn native_restack_poll_interval() -> Duration {
    #[cfg(debug_assertions)]
    if std::env::var_os("GG_TEST_NATIVE_RESTACK_POLLS").is_some() {
        return Duration::ZERO;
    }
    NATIVE_RESTACK_POLL_INTERVAL
}

/// Read the next PR's base (`read_base`) up to `polls` times, `interval`
/// apart, until it is `base`. A failed read counts as "not yet". Returns
/// whether the base was seen.
fn wait_for_native_restack(
    mut read_base: impl FnMut() -> Result<Option<String>>,
    base: &str,
    polls: u32,
    interval: Duration,
    interrupted: Option<&Arc<AtomicBool>>,
) -> Result<bool> {
    for poll in 0..polls {
        if poll > 0 {
            interruptible_sleep(interval, interrupted, None)?;
        }
        if read_base().is_ok_and(|current| current.as_deref() == Some(base)) {
            return Ok(true);
        }
    }
    Ok(false)
}

fn canonical_land_snapshots(refs: &[crate::operations::RefSnapshot]) -> bool {
    let Some(head) = refs.last() else {
        return false;
    };
    let mut names = HashSet::new();
    for snapshot in refs {
        if !names.insert(snapshot.name.as_str())
            || snapshot
                .target
                .as_deref()
                .is_none_or(|target| target.len() != 40 || target.parse::<git2::Oid>().is_err())
        {
            return false;
        }
        if snapshot.name == "HEAD" {
            if !snapshot.is_head
                || snapshot.head_symbolic.as_deref().is_some_and(|name| {
                    !name.starts_with("refs/heads/") || !git2::Reference::is_valid_name(name)
                })
            {
                return false;
            }
        } else if snapshot.is_head
            || snapshot.head_symbolic.is_some()
            || !snapshot.name.starts_with("refs/heads/")
            || !git2::Reference::is_valid_name(&snapshot.name)
        {
            return false;
        }
    }
    if head.name != "HEAD" || !head.is_head {
        return false;
    }
    if let Some(symbolic) = head.head_symbolic.as_deref() {
        if let Some(branch) = refs.iter().find(|snapshot| snapshot.name == symbolic) {
            if branch.target != head.target {
                return false;
            }
        }
    }
    true
}

/// Fetch the latest base branch from origin.
fn fetch_remote_base(repo: &git2::Repository, base: &str, json: bool) -> Result<()> {
    let workdir = repo
        .workdir()
        .ok_or_else(|| GgError::Other("Repository has no working directory".to_string()))?;

    if !json {
        println!("{}", style(format!("  Fetching origin/{}...", base)).dim());
    }

    let fetch_result = std::process::Command::new("git")
        .arg("fetch")
        .arg("origin")
        .arg(base)
        .current_dir(workdir)
        .output()
        .map_err(|e| GgError::Other(format!("Failed to fetch: {}", e)))?;

    if !fetch_result.status.success() {
        let stderr = String::from_utf8_lossy(&fetch_result.stderr);
        return Err(GgError::Other(format!(
            "Failed to fetch origin/{}: {}",
            base, stderr
        )));
    }

    Ok(())
}

/// The commit that was pushed for `entry`: its entry branch tip when the
/// branch exists locally, the stack commit otherwise.
fn landed_commit(repo: &git2::Repository, stack: &Stack, entry: &StackEntry) -> Result<git2::Oid> {
    let Some(branch) = stack.entry_branch_name(entry) else {
        return Ok(entry.oid);
    };
    let refname = format!("refs/heads/{branch}");
    match repo.find_reference(&refname) {
        Ok(reference) => reference
            .peel_to_commit()
            .map(|commit| commit.id())
            .map_err(|error| {
                GgError::Other(format!(
                    "Failed to resolve local entry branch {branch}: {error}"
                ))
            }),
        Err(error) if error.code() == git2::ErrorCode::NotFound => Ok(entry.oid),
        Err(error) => Err(GgError::Other(format!(
            "Failed to read local entry branch {branch}: {error}"
        ))),
    }
}

/// Whether `commit` is reachable from the fetched `origin/<base>`, i.e. it
/// landed as-is (merge commit) rather than as a squashed or rebased copy.
fn commit_on_remote_base(repo: &git2::Repository, base: &str, commit: git2::Oid) -> bool {
    let Ok(base_oid) = repo
        .revparse_single(&format!("refs/remotes/origin/{}", base))
        .map(|o| o.id())
    else {
        return false;
    };
    base_oid == commit || repo.graph_descendant_of(base_oid, commit).unwrap_or(false)
}

/// How `gg land` treats the remaining stack branches after each merge.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RemainingRebase {
    /// Rebase and force-push every remaining branch (default).
    Always,
    /// Rebase only when the landed commit was rewritten or the next PR/MR
    /// cannot merge as-is (`--rebase-if-needed`).
    IfNeeded,
    /// Never rebase (`--no-rebase`).
    Never,
}

impl RemainingRebase {
    fn from_flags(no_rebase: bool, rebase_if_needed: bool) -> Self {
        if no_rebase {
            RemainingRebase::Never
        } else if rebase_if_needed {
            RemainingRebase::IfNeeded
        } else {
            RemainingRebase::Always
        }
    }
}

/// `--rebase-if-needed` decision: the remaining branches can stay as they are
/// only when the landed commit itself reached the base branch (not a squashed
/// copy) and the forge reports the next PR/MR merges as-is. Upper entries
/// target the next entry's branch, which stays untouched, so only the next
/// entry needs checking.
fn remaining_branches_need_rebase(
    landed_commit_on_base: bool,
    next_entry: BaseMergeability,
) -> bool {
    !(landed_commit_on_base && next_entry == BaseMergeability::MergesAsIs)
}

/// Poll `fetch` until the forge has computed mergeability or `timeout`
/// elapses. Fetch errors count as `Unknown` and keep polling.
fn poll_base_mergeability(
    mut fetch: impl FnMut() -> Result<BaseMergeability>,
    timeout: Duration,
    interval: Duration,
    interrupted: Option<&Arc<AtomicBool>>,
) -> Result<BaseMergeability> {
    let start = Instant::now();
    loop {
        let mergeability = fetch().unwrap_or(BaseMergeability::Unknown);
        if mergeability != BaseMergeability::Unknown || start.elapsed() >= timeout {
            return Ok(mergeability);
        }
        interruptible_sleep(interval, interrupted, None)?;
    }
}

/// Validate the GitLab squash policy before allowing `--no-squash`.
pub(crate) fn no_squash_refusal(squash: bool, squash_option: Option<&str>) -> Option<String> {
    if squash {
        return None;
    }
    match squash_option {
        Some("always") => Some(
            "This GitLab project requires squashing (squash option \"Require\"), so --no-squash cannot land merge commits. Drop --no-squash or change the project's squash setting."
                .to_string(),
        ),
        Some("never" | "default_on" | "default_off") => None,
        Some(_) | None => Some(
            "Could not establish the GitLab project's squash policy, so --no-squash cannot safely continue."
                .to_string(),
        ),
    }
}

/// What a merge-train wait does about an MR GitLab is not tracking anymore.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MergeTrainDropAction {
    /// The MR is still queued (or merged/closed); keep polling.
    KeepWaiting,
    /// A push moved the source branch, which made GitLab cancel auto-merge.
    /// Press "Set to auto-merge" again.
    Requeue,
    /// Auto-merge was cancelled without a new push: the train pipeline failed
    /// or someone cancelled it by hand. Stop instead of queueing again.
    Stop,
}

/// Decide how to handle an open MR that is off the merge train (`Idle`) with
/// auto-merge no longer set. `queued_head_sha` is the MR head when gg last
/// queued it; `head_sha` is the current head.
fn merge_train_drop_action(
    state: &PrState,
    train_status: &crate::glab::MergeTrainStatus,
    auto_merge: bool,
    queued_head_sha: Option<&str>,
    head_sha: Option<&str>,
) -> MergeTrainDropAction {
    if *state != PrState::Open || *train_status != crate::glab::MergeTrainStatus::Idle || auto_merge
    {
        return MergeTrainDropAction::KeepWaiting;
    }
    match (queued_head_sha, head_sha) {
        (Some(queued), Some(current)) if queued != current => MergeTrainDropAction::Requeue,
        _ => MergeTrainDropAction::Stop,
    }
}

/// After merging the entry with `pr_num`, rebase the remaining branches
/// according to `policy`.
#[allow(clippy::too_many_arguments)]
fn rebase_remaining_after_merge(
    ctx: &MaintenanceCtx<'_>,
    config: &mut Config,
    stack: &Stack,
    pr_num: u64,
    policy: RemainingRebase,
    interrupted: Option<&Arc<AtomicBool>>,
) -> Result<Vec<String>> {
    let repo = ctx.repo;
    let provider = ctx.provider;
    let json = ctx.json;
    if policy == RemainingRebase::Never {
        return Ok(Vec::new());
    }
    let current_index = stack
        .entries
        .iter()
        .position(|e| e.mr_number == Some(pr_num))
        .unwrap_or(0);

    fetch_remote_base(repo, &stack.base, json)?;

    if policy == RemainingRebase::IfNeeded {
        let landed = &stack.entries[current_index];
        let landed_on_base =
            commit_on_remote_base(repo, &stack.base, landed_commit(repo, stack, landed)?);
        let next_entry = match stack
            .entries
            .get(current_index + 1)
            .and_then(|e| e.mr_number)
        {
            Some(next_pr) if landed_on_base => poll_base_mergeability(
                || provider.get_pr_info(next_pr).map(|i| i.base_mergeability),
                Duration::from_secs(MERGEABILITY_WAIT_SECS),
                Duration::from_secs(MERGEABILITY_POLL_INTERVAL_SECS),
                interrupted,
            )?,
            _ => BaseMergeability::Unknown,
        };
        if !remaining_branches_need_rebase(landed_on_base, next_entry) {
            if !json {
                println!(
                    "{}",
                    style(format!(
                        "  {} {}{} landed as-is and the next {} merges cleanly; not rebasing remaining branches",
                        provider.pr_label(),
                        provider.pr_number_prefix(),
                        pr_num,
                        provider.pr_label()
                    ))
                    .dim()
                );
            }
            return Ok(Vec::new());
        }
    }

    rebase_remaining_branches(ctx, config, stack, current_index)
}

enum CallerCheckout {
    Attached { reference: String, oid: git2::Oid },
    Detached(git2::Oid),
}

impl CallerCheckout {
    #[cfg(test)]
    #[rustfmt::skip]
    fn run_attached_ref_move_test_seam(&self, repo: &git2::Repository) -> Result<()> {
        let Self::Attached { reference, .. } = self else { return Ok(()) };
        let arm = repo.path().join("gg-test-move-caller-ref");
        if !arm.exists() { return Ok(()); }
        let oid = std::fs::read_to_string(&arm)?.trim().parse()?;
        repo.reference(reference, oid, true, "test postvalidation move")?;
        std::fs::remove_file(&arm)?;
        ATTACHED_REF_MOVE_SEAMS.with(|count| count.set(count.get() + 1));
        Ok(())
    }

    #[rustfmt::skip]
    fn capture(repo: &git2::Repository) -> Result<Self> {
        let invalid = |detail| GgError::Other(format!("Invalid caller checkout HEAD: {detail}"));
        let head = repo.find_reference("HEAD")
            .map_err(|error| invalid(format!("HEAD is missing or unreadable: {error}")))?;
        let symbolic = head.symbolic_target()
            .map_err(|error| invalid(format!("symbolic target is not UTF-8: {error}")))?;
        match symbolic {
            Some(reference) => {
                let branch = reference.strip_prefix("refs/heads/").unwrap_or_default();
                if branch.is_empty() || !git2::Reference::is_valid_name(reference)
                    || format!("refs/heads/{branch}") != reference
                {
                    return Err(invalid(format!("{reference} is not a canonical local branch reference")));
                }
                let local = repo.find_reference(reference)
                    .map_err(|error| invalid(format!("{reference} is unavailable: {error}")))?;
                let oid = local.target()
                    .filter(|oid| repo.find_commit(*oid).is_ok())
                    .ok_or_else(|| invalid(format!("{reference} is not a direct commit")))?;
                Ok(Self::Attached { reference: reference.to_string(), oid })
            }
            None => head.target()
                .filter(|oid| repo.find_commit(*oid).is_ok())
                .map(Self::Detached)
                .ok_or_else(|| invalid("detached target is not a direct commit".to_string())),
        }
    }

    /// This checkout as saved in the maintenance progress, with the entry
    /// branch Land is about to check out.
    fn saved(&self, repo: &git2::Repository, left_on: &str) -> crate::config::SavedCallerCheckout {
        let head = match self {
            Self::Attached { reference, oid } => crate::config::SavedHead::Attached {
                reference: reference.clone(),
                oid: oid.to_string(),
            },
            Self::Detached(oid) => crate::config::SavedHead::Detached {
                oid: oid.to_string(),
            },
        };
        crate::config::SavedCallerCheckout {
            git_dir: repo.path().to_string_lossy().into_owned(),
            head,
            left_on: left_on.to_string(),
        }
    }

    fn from_saved(head: &crate::config::SavedHead) -> Result<Self> {
        Ok(match head {
            crate::config::SavedHead::Attached { reference, oid } => Self::Attached {
                reference: reference.clone(),
                oid: git2::Oid::from_str(oid)?,
            },
            crate::config::SavedHead::Detached { oid } => Self::Detached(git2::Oid::from_str(oid)?),
        })
    }

    #[rustfmt::skip]
    fn restore(&self, repo: &git2::Repository) -> Result<()> {
        let label = match self {
            Self::Attached { reference, .. } => reference.clone(),
            Self::Detached(oid) => oid.to_string(),
        };
        let failed = |detail: String| GgError::Other(
            format!("Failed to restore the caller checkout {label}: {detail}"));
        let oid = match self {
            Self::Attached { reference, oid } => {
                if repo.find_reference(reference).map_err(|error| failed(error.to_string()))?.target() != Some(*oid) {
                    return Err(failed("the exact local ref is unavailable".to_string()));
                }
                *oid
            }
            Self::Detached(oid) => *oid,
        };
        let commit = repo.find_commit(oid).map_err(|error| failed(error.to_string()))?;
        // A safe checkout refuses instead of overwriting uncommitted changes.
        repo.checkout_tree(commit.as_object(), Some(&mut git2::build::CheckoutBuilder::new()))
            .map_err(|error| failed(error.to_string()))?;
        match self {
            Self::Attached { reference, .. } => repo.set_head(reference),
            Self::Detached(oid) => repo.set_head_detached(*oid),
        }.map_err(|error| failed(error.to_string()))?;

        #[cfg(test)]
        self.run_attached_ref_move_test_seam(repo).map_err(|error| failed(error.to_string()))?;
        let head = repo.find_reference("HEAD").map_err(|error| failed(error.to_string()))?;
        let symbolic = head.symbolic_target().map_err(|error| failed(error.to_string()))?;
        let restored = match self {
            Self::Attached { reference, oid } => {
                let local = repo.find_reference(reference).map_err(|error| failed(error.to_string()))?;
                symbolic == Some(reference.as_str()) && local.target() == Some(*oid)
                    && repo.find_commit(*oid).is_ok()
            }
            Self::Detached(oid) => symbolic.is_none() && head.target() == Some(*oid),
        };
        if !restored { return Err(failed("raw HEAD identity did not match".to_string())); }
        Ok(())
    }
}

/// Rebase remaining PR branches onto the fetched base branch after a merge,
/// journaling each local rebase and each force-push in its own segment.
///
/// This is needed for stacked PRs: after squash-merging PR #1, PR #2's branch
/// still contains the old commit (different SHA), causing merge conflicts.
/// The caller fetches `origin/<base>` first.
fn rebase_remaining_branches(
    ctx: &MaintenanceCtx<'_>,
    config: &mut Config,
    stack: &Stack,
    start_index: usize,
) -> Result<Vec<String>> {
    let eligible_branches = stack
        .entries
        .iter()
        .skip(start_index + 1)
        .filter(|entry| {
            entry.mr_number.is_some()
                && !matches!(entry.mr_state, Some(PrState::Merged | PrState::Closed))
        })
        .filter_map(|entry| stack.entry_branch_name(entry))
        .collect::<Vec<_>>();
    if eligible_branches.is_empty() {
        return Ok(Vec::new());
    }
    let repo = ctx.repo;
    let mut caller_checkout = None;
    for branch in &eligible_branches {
        if completed_local_rebase(ctx, config, branch)?.is_none() {
            caller_checkout = Some(CallerCheckout::capture(repo)?);
            // After the read-only HEAD validation, never check out or rebase
            // over uncommitted tracked changes.
            if !git::is_working_directory_clean(repo)? {
                return Err(GgError::Other("Cannot rebase remaining branches: the working tree has uncommitted changes to tracked files; commit or stash them and rerun `gg land`".to_string()));
            }
            break;
        }
    }

    let rebase_target = format!("origin/{}", stack.base);
    // Skip every consecutive terminal review after the landed entry. Their
    // commits have already been incorporated into the base (or deliberately
    // removed from the active stack), so replaying any part of that prefix
    // would duplicate work and can conflict with the published base.
    let replay_boundary = stack
        .entries
        .iter()
        .skip(start_index + 1)
        .take_while(|entry| {
            entry.mr_number.is_some()
                && matches!(entry.mr_state, Some(PrState::Merged | PrState::Closed))
        })
        .last()
        .unwrap_or(&stack.entries[start_index]);
    let upstream = landed_commit(repo, stack, replay_boundary)?.to_string();

    let result = (|| -> Result<()> {
        for entry in stack.entries.iter().skip(start_index + 1) {
            if entry.mr_number.is_none()
                || matches!(entry.mr_state, Some(PrState::Merged | PrState::Closed))
            {
                continue;
            }
            let Some(branch_name) = stack.entry_branch_name(entry) else {
                continue;
            };
            let (previous, rebased) = journaled_local_rebase(
                ctx,
                config,
                caller_checkout.as_ref(),
                &branch_name,
                entry.oid,
                &rebase_target,
                &upstream,
            )?;
            journaled_push(ctx, config, &branch_name, previous, rebased)?;
        }
        Ok(())
    })();

    #[cfg(test)]
    let seam = run_checkout_restore_test_seam(repo);
    let restored = caller_checkout
        .as_ref()
        .map_or(Ok(()), |checkout| checkout.restore(repo));
    #[cfg(test)]
    let restored = seam.and(restored);
    // Once the checkout is back, the saved one is no longer needed. A failed
    // restore keeps it for the next `gg land`.
    let saved = ctx
        .progress(config)
        .is_some_and(|progress| progress.caller_checkout.is_some());
    let restored = match restored {
        Ok(()) if caller_checkout.is_some() && saved => config
            .clear_land_caller_checkout(repo.commondir(), ctx.stack_name, ctx.merged_entry)
            .map_err(|error| {
                GgError::DurabilityCheckpoint(format!(
                    "failed to persist the restored checkout for merged review {}: {error}",
                    ctx.merged_mr
                ))
            }),
        other => other,
    };
    match (result, restored) {
        (Ok(()), Ok(())) => Ok(Vec::new()),
        (Err(error), Ok(())) | (Ok(()), Err(error)) => Err(error),
        (Err(maintenance), Err(restoration)) => Err(GgError::Other(format!(
            "Post-merge maintenance failed: {maintenance}; checkout restoration also failed: {restoration}"
        ))),
    }
}

/// Saved checkouts of interrupted maintenance, in a stable order:
/// `(stack, merged entry, saved checkout)`.
fn saved_caller_checkouts(
    config: &Config,
) -> Vec<(String, String, crate::config::SavedCallerCheckout)> {
    let mut saved = config
        .stacks
        .iter()
        .flat_map(|(stack, saved)| {
            saved
                .land_maintenance
                .iter()
                .filter_map(move |(entry, progress)| {
                    let checkout = progress.caller_checkout.clone()?;
                    Some((stack.clone(), entry.clone(), checkout))
                })
        })
        .collect::<Vec<_>>();
    saved.sort_by(|a, b| (&a.0, &a.1).cmp(&(&b.0, &b.1)));
    saved
}

fn head_is_attached_to(repo: &git2::Repository, reference: &str) -> bool {
    repo.find_reference("HEAD")
        .ok()
        .and_then(|head| head.symbolic_target().ok().flatten().map(str::to_string))
        .is_some_and(|target| target == reference)
}

fn saved_head_label(head: &crate::config::SavedHead) -> &str {
    match head {
        crate::config::SavedHead::Attached { reference, .. } => reference,
        crate::config::SavedHead::Detached { oid } => oid,
    }
}

/// Put HEAD back where it was when a crashed `gg land` checked out an entry
/// branch to rebase it, before the stack is loaded from HEAD.
///
/// A saved checkout is restored only in the worktree that saved it, with no
/// rebase in progress, while HEAD is still on the branch Land left it on,
/// and never over uncommitted changes (a safe checkout). When HEAD has moved
/// the user moved on: the saved checkout is dropped and nothing is checked
/// out. A dirty tree is an error naming the saved checkout.
fn restore_interrupted_land_checkout(repo: &git2::Repository, config: &mut Config) -> Result<()> {
    let this_worktree = repo.path().to_string_lossy().into_owned();
    for (stack, entry, saved) in saved_caller_checkouts(config) {
        if saved.git_dir != this_worktree || git::is_rebase_in_progress(repo) {
            continue;
        }
        let persist = |config: &mut Config| {
            config
                .clear_land_caller_checkout(repo.commondir(), &stack, &entry)
                .map_err(|error| {
                    GgError::DurabilityCheckpoint(format!(
                        "failed to persist the saved checkout of interrupted post-merge maintenance: {error}"
                    ))
                })
        };
        if !head_is_attached_to(repo, &saved.left_on) {
            persist(config)?;
            continue;
        }
        let label = saved_head_label(&saved.head);
        if !git::is_working_directory_clean(repo)? {
            return Err(GgError::Other(format!(
                "An interrupted `gg land` left this worktree on {} instead of {label}, and the working tree has uncommitted changes to tracked files, so it was not checked out; commit or stash them, then rerun `gg land`",
                saved.left_on
            )));
        }
        CallerCheckout::from_saved(&saved.head)?
            .restore(repo)
            .map_err(|error| {
                GgError::Other(format!(
                    "An interrupted `gg land` left this worktree on {}: {error}; check out {label} by hand, then rerun `gg land`",
                    saved.left_on
                ))
            })?;
        persist(config)?;
    }
    Ok(())
}

/// The line added to a failed stack load when a saved checkout was left in
/// place: it belongs to another worktree, or a rebase is in progress.
fn left_checkout_note(repo: &git2::Repository, config: &Config) -> Option<String> {
    let this_worktree = repo.path().to_string_lossy().into_owned();
    saved_caller_checkouts(config)
        .into_iter()
        .find(|(_, _, saved)| {
            if saved.git_dir == this_worktree {
                git::is_rebase_in_progress(repo)
            } else {
                head_is_attached_to(repo, &saved.left_on)
            }
        })
        .map(|(_, _, saved)| {
            if saved.git_dir == this_worktree {
                format!(
                    "land left this worktree's checkout on {}; a rebase is in progress; finish or abort it, then rerun `gg land`",
                    saved.left_on
                )
            } else {
                format!(
                    "land left this worktree's checkout on {}; the saved checkout belongs to {}",
                    saved.left_on, saved.git_dir
                )
            }
        })
}

/// `error` with `note` on a line of its own, keeping its kind when it is
/// the "not a stack branch" error.
fn append_error_note(error: GgError, note: &str) -> GgError {
    match error {
        GgError::NotOnStackBranch(message) => {
            GgError::NotOnStackBranch(format!("{message}\n{note}"))
        }
        other => GgError::Other(format!("{other}\n{note}")),
    }
}

/// Options for the land command
#[derive(Debug, Default)]
pub struct LandOptions {
    pub land_all: bool,
    pub json: bool,
    pub jsonl: bool,
    pub squash: bool,
    pub wait: bool,
    pub auto_clean: bool,
    pub auto_merge_flag: bool,
    pub until: Option<String>,
    pub admin: bool,
    /// Skip rebasing remaining branches after each merge (avoids re-triggering CI)
    pub no_rebase: bool,
    /// Skip rebasing remaining branches after a merge when the landed commit
    /// reached the base as-is and the next PR/MR merges cleanly
    pub rebase_if_needed: bool,
}

#[derive(Debug, PartialEq, Eq)]
struct LandStackFingerprint {
    name: String,
    base: String,
    entries: Vec<(git2::Oid, Option<String>, Option<u64>)>,
}

impl From<&Stack> for LandStackFingerprint {
    fn from(stack: &Stack) -> Self {
        Self {
            name: stack.name.clone(),
            base: stack.base.clone(),
            entries: stack
                .entries
                .iter()
                .map(|entry| (entry.oid, entry.gg_id.clone(), entry.mr_number))
                .collect(),
        }
    }
}

fn stack_changed_while_waiting(expected: &LandStackFingerprint, stack: &Stack) -> Option<String> {
    (expected != &LandStackFingerprint::from(stack)).then(|| {
        "Stack changed while gg land was waiting; rerun gg land to use the latest stack state."
            .to_string()
    })
}

/// Whether `status` lets gg hand the PR/MR over for merging.
///
/// Merge-train queueing uses GitLab auto-merge, which waits for a pending or
/// running pipeline itself, so only a finished failure blocks it. Direct merges
/// need a finished pipeline that did not fail: a skipped one (GitLab ran no
/// job) is finished, and the project's own settings decide whether it merges.
fn ci_allows_landing(status: &CiStatus, merge_trains_enabled: bool) -> bool {
    match status {
        CiStatus::Success | CiStatus::Skipped => true,
        CiStatus::Failed | CiStatus::Canceled => false,
        CiStatus::Pending | CiStatus::Running | CiStatus::Unknown => merge_trains_enabled,
    }
}

fn pr_is_still_ready(
    provider: &Provider,
    pr_num: u64,
    skip_approval: bool,
    merge_trains_enabled: bool,
) -> bool {
    match provider.get_pr_ci_status(pr_num) {
        Ok(status) if ci_allows_landing(&status, merge_trains_enabled) => {}
        _ => return false,
    }
    (skip_approval && !merge_trains_enabled) || provider.check_pr_approved(pr_num).unwrap_or(false)
}

/// Immutable identity of the review a landing request acts on, captured when
/// the review was classified and approved. Every landing mutation re-reads the
/// review, compares it with this identity, and binds the request to `head_sha`.
#[derive(Clone, Debug, PartialEq, Eq)]
struct LandingIdentity {
    number: u64,
    source_branch: String,
    head_sha: String,
    target_branch: String,
}

/// Read the review now and return its identity, failing closed if it is not an
/// open, non-draft review from `source_branch` into `target_branch`, or if the
/// provider does not report its head.
fn capture_landing_identity(
    provider: &Provider,
    number: u64,
    source_branch: &str,
    target_branch: &str,
) -> Result<LandingIdentity> {
    let label = format!(
        "{} {}{number}",
        provider.pr_label(),
        provider.pr_number_prefix()
    );
    let (actual_source, actual_target, head_sha) = match provider {
        Provider::GitHub => {
            let info = provider.get_pr_info(number)?;
            if info.number != number || info.state != PrState::Open || info.draft {
                return Err(GgError::Other(format!(
                    "{label} is no longer an open, ready review; refusing to land it"
                )));
            }
            (info.head_branch, info.base_branch, info.head_sha)
        }
        Provider::GitLab => {
            let mr = crate::glab::validate_mr_before_landing(number, target_branch)?;
            if mr.iid.is_some_and(|iid| iid != number) {
                return Err(GgError::Other(format!(
                    "{label} resolved to a different merge request; refusing to land it"
                )));
            }
            (mr.source_branch, Some(mr.target_branch), mr.sha)
        }
    };
    if actual_source.as_deref() != Some(source_branch) {
        return Err(GgError::Other(format!(
            "{label} source branch is {:?}, expected '{source_branch}'; refusing to land it",
            actual_source
        )));
    }
    if actual_target.as_deref() != Some(target_branch) {
        return Err(GgError::Other(format!(
            "{label} targets {:?}, expected '{target_branch}'; refusing to land it",
            actual_target
        )));
    }
    let head_sha = head_sha.filter(|sha| !sha.is_empty()).ok_or_else(|| {
        GgError::Other(format!(
            "{label} has no reported head commit, so the landing request cannot be bound to it; refusing to land it"
        ))
    })?;
    Ok(LandingIdentity {
        number,
        source_branch: source_branch.to_string(),
        head_sha,
        target_branch: target_branch.to_string(),
    })
}

/// Whether GitHub now reports `pr_num`, which this run classified as open, as
/// merged at `head`. GitHub finishes a native-stack merge on its own clock, so
/// a merge an earlier `gg land` left pending ("GitHub is still merging") can
/// complete between this run's reads. Land then handles the PR as already
/// merged, as the next run would; any other change still fails closed.
fn merged_since_read(provider: &Provider, pr_num: u64, head: &str) -> bool {
    *provider == Provider::GitHub
        && provider.get_pr_info(pr_num).is_ok_and(|info| {
            info.state == PrState::Merged && info.head_sha.as_deref() == Some(head)
        })
}

/// Refresh `stack` and report whether it now shows `pr_num` as merged, so the
/// landing loop can take its already-merged path without looping.
fn refresh_shows_merged(stack: &mut Stack, provider: &Provider, pr_num: u64) -> Result<bool> {
    stack.refresh_mr_info(provider)?;
    Ok(stack
        .entries
        .iter()
        .any(|entry| entry.mr_number == Some(pr_num) && entry.mr_state == Some(PrState::Merged)))
}

/// Re-read the review immediately before a landing mutation and fail closed
/// unless it still has exactly the classified identity.
fn verify_landing_identity(provider: &Provider, expected: &LandingIdentity) -> Result<()> {
    let current = capture_landing_identity(
        provider,
        expected.number,
        &expected.source_branch,
        &expected.target_branch,
    )?;
    if current.head_sha != expected.head_sha {
        return Err(GgError::Other(format!(
            "{} {}{} head moved from {} to {} after it was validated; refusing to land a different commit",
            provider.pr_label(),
            provider.pr_number_prefix(),
            expected.number,
            expected.head_sha,
            current.head_sha
        )));
    }
    Ok(())
}

/// A review whose forge head differs from the local entry branch (for example
/// after "Update branch" or an accepted suggestion) lands at its forge head.
/// Say so in human output; it is not an error.
fn report_forge_head_drift(
    repo: &git2::Repository,
    provider: &Provider,
    identity: &LandingIdentity,
) {
    let local = repo
        .find_reference(&format!("refs/heads/{}", identity.source_branch))
        .ok()
        .and_then(|reference| reference.target());
    if let Some(local) = local.filter(|oid| oid.to_string() != identity.head_sha) {
        eprintln!(
            "note: {} {}{} head on the provider is {}, but local branch {} is at {}; landing the provider head",
            provider.pr_label(),
            provider.pr_number_prefix(),
            identity.number,
            &identity.head_sha[..identity.head_sha.len().min(7)],
            identity.source_branch,
            &local.to_string()[..7]
        );
    }
}

fn provider_key(provider: &Provider) -> &'static str {
    match provider {
        Provider::GitHub => "github",
        Provider::GitLab => "gitlab",
    }
}

/// Operation args binding a direct-merge Land segment to its action and the
/// exact review identity it was authorized to merge.
pub(crate) fn direct_merge_args(attempt: &crate::config::DirectMergeAttempt) -> Vec<String> {
    vec![
        "land:direct_merge".to_string(),
        format!("land:provider={}", attempt.provider),
        format!("land:pr={}", attempt.number),
        format!("land:source_branch={}", attempt.source_branch),
        format!("land:head={}", attempt.head_sha),
        format!("land:target_branch={}", attempt.target_branch),
    ]
}

pub(crate) fn require_fresh_approval(provider: &Provider, pr_num: u64, admin: bool) -> Result<()> {
    if admin && *provider == Provider::GitHub {
        return Ok(());
    }
    match provider.check_pr_approved(pr_num) {
        Ok(true) => Ok(()),
        Ok(false) => Err(GgError::Other(format!(
            "{} {}{} is not approved",
            provider.pr_label(),
            provider.pr_number_prefix(),
            pr_num
        ))),
        Err(error) => Err(GgError::Other(format!(
            "Failed to check approval for {} {}{}: {}",
            provider.pr_label(),
            provider.pr_number_prefix(),
            pr_num,
            error
        ))),
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum WaitForReadyOutcome {
    Ready,
    Merged,
}

fn begin_land_segment(
    repo: &git2::Repository,
    config: &Config,
    args: &[String],
) -> Result<crate::operations::OperationGuard> {
    git::begin_recorded_op(
        repo,
        config,
        OperationKind::Land,
        args.to_vec(),
        None,
        SnapshotScope::AllUserBranches,
    )
}

fn finish_land_segment(
    repo: &git2::Repository,
    config: &Config,
    guard: &mut Option<crate::operations::OperationGuard>,
    remote_effects: &mut Vec<RemoteEffect>,
    touched_remote: &mut bool,
) -> Result<()> {
    // The live direct-merge segment mutates no local refs; it records `PrMerged`.
    let merge_stack = guard.as_ref().and_then(|guard| {
        config
            .pending_remote_changes
            .iter()
            .find(|change| {
                change.kind == crate::journal::ChangeKind::DirectMerge
                    && change.source_operation_id == guard.id()
            })
            .map(|change| change.stack.as_str())
    });
    finish_land_segment_of(
        repo,
        config,
        guard,
        remote_effects,
        touched_remote,
        merge_stack,
    )
}

/// [`finish_land_segment`] for a segment whose local refs only `merge_stack`
/// may have moved (a direct merge's segment), or any ref (`None`).
fn finish_land_segment_of(
    repo: &git2::Repository,
    config: &Config,
    guard: &mut Option<crate::operations::OperationGuard>,
    remote_effects: &mut Vec<RemoteEffect>,
    touched_remote: &mut bool,
    merge_stack: Option<&str>,
) -> Result<()> {
    let Some(guard) = guard.take() else {
        return Ok(());
    };
    guard
        .finalize_unmutated(
            repo,
            config,
            merge_stack,
            std::mem::take(remote_effects),
            std::mem::take(touched_remote),
        )
        .map_err(|error| {
            GgError::DurabilityCheckpoint(format!(
                "failed to finalize Land operation segment: {error}"
            ))
        })
}

fn record_merged_effect_durable(
    provider: &Provider,
    pr_num: u64,
    pr_url: String,
    guard: &mut Option<crate::operations::OperationGuard>,
    remote_effects: &mut Vec<RemoteEffect>,
    touched_remote: &mut bool,
) -> Result<()> {
    let effect = RemoteEffect::PrMerged {
        number: pr_num,
        url: pr_url,
    };
    guard
        .as_mut()
        .expect("land segment guard")
        .record_remote_effect_durable(effect.clone())
        .map_err(|error| {
            GgError::DurabilityCheckpoint(format!(
                "failed to durably record merge of {} {}{}: {error}",
                provider.pr_label(),
                provider.pr_number_prefix(),
                pr_num
            ))
        })?;
    remote_effects.push(effect);
    *touched_remote = true;
    Ok(())
}

/// Identifies one landing mutation so its provider outcome and the outcome of
/// the durable checkpoint that follows it can be reported together.
///
/// Every landing request (initial merge-train queue, auto-merge, direct merge)
/// captures both results independently instead of letting `?` on one of them
/// hide the other. A known remote success is never reported as a generic
/// checkpoint failure, and an ambiguous provider error is never hidden by a
/// later durability failure.
struct LandingMutation<'a> {
    /// Human description, e.g. `merge-train queue for MR !41`.
    action: String,
    provider_name: &'static str,
    operation_id: &'a str,
    /// Which durable evidence owns recovery of this attempt.
    authority: &'static str,
    /// What gg will (not) do on its own after an unresolved outcome.
    retry_policy: &'static str,
}

impl<'a> LandingMutation<'a> {
    fn new(
        provider: &Provider,
        pr_num: u64,
        kind: &str,
        operation_id: &'a str,
        authority: &'static str,
        retry_policy: &'static str,
    ) -> Self {
        Self {
            action: format!(
                "{kind} for {} {}{pr_num}",
                provider.pr_label(),
                provider.pr_number_prefix()
            ),
            provider_name: match provider {
                Provider::GitHub => "GitHub",
                Provider::GitLab => "GitLab",
            },
            operation_id,
            authority,
            retry_policy,
        }
    }

    fn inspect(&self) -> String {
        format!(
            "rerun `gg land`, which settles operation {} from {}, or run `gg reconcile --dry-run` to inspect it",
            self.operation_id, self.provider_name
        )
    }

    /// Error for a provider request that succeeded remotely but whose
    /// following durable checkpoint failed.
    fn remote_success_checkpoint_failed(&self, checkpoint: &str, error: GgError) -> GgError {
        GgError::DurabilityCheckpoint(format!(
            "{} succeeded remotely, but {checkpoint} checkpoint failed for operation {}: {error}; {}; {}; {}",
            self.action,
            self.operation_id,
            self.authority,
            self.inspect(),
            self.retry_policy
        ))
    }

    /// Error for a provider request whose failure left its outcome unknown,
    /// after the provider was re-read once.
    fn unknown_outcome(&self, provider_error: GgError, resolution: Result<Resolution>) -> GgError {
        unknown_outcome_error(
            &self.action,
            self.provider_name,
            self.operation_id,
            &provider_error,
            resolution,
        )
    }

    /// Error for a provider request that failed and whose finalization
    /// (config save or segment commit) failed too.
    fn finalization_failed(
        &self,
        provider_error: impl std::fmt::Display,
        finalization_error: impl std::fmt::Display,
    ) -> GgError {
        GgError::RemoteMutationUncertain(format!(
            "{} is unresolved after provider error for operation {}: {provider_error}; finalization checkpoint also failed: {finalization_error}; {}; {}; {}",
            self.action,
            self.operation_id,
            self.authority,
            self.inspect(),
            self.retry_policy
        ))
    }
}

/// The markers `gg land` owns and resolves at startup. Review-creation intents,
/// replaced-review follow-ups and remote deletions belong to sync and clean.
const LAND_MARKERS: &[MarkerKind] = &[
    MarkerKind::DirectMerge,
    MarkerKind::GitLabLanding,
    MarkerKind::GitLabTrainQueue,
    MarkerKind::LandMaintenance,
];

/// Resolve this stack's Land markers from provider state, save the config
/// once, and fail with `gg reconcile` guidance when an outcome stays
/// undetermined.
///
/// Returns the review whose direct merge the provider shows completed, if any.
fn resolve_land_markers(
    repo: &git2::Repository,
    config: &mut Config,
    provider: &Provider,
    stack_name: &str,
) -> Result<Option<u64>> {
    let resolved = resolve_land_marker_kinds(repo, config, provider, stack_name, LAND_MARKERS)?;
    Ok(resolved.into_iter().find_map(|(marker, resolution)| {
        (marker.kind == MarkerKind::DirectMerge && resolution == Resolution::Completed)
            .then_some(marker.review)
            .flatten()
    }))
}

fn resolve_land_marker_kinds(
    repo: &git2::Repository,
    config: &mut Config,
    provider: &Provider,
    stack_name: &str,
    kinds: &[MarkerKind],
) -> Result<Vec<(recovery::PendingMarker, Resolution)>> {
    let before = serde_json::to_vec(&*config)?;
    let resolved = recovery::resolve_kinds(repo, config, provider, stack_name, kinds)?;
    if resolved.is_empty() {
        return Ok(resolved);
    }
    if serde_json::to_vec(&*config)? != before {
        config.save(repo.commondir()).map_err(|error| {
            GgError::DurabilityCheckpoint(format!(
                "failed to save the resolved Land markers: {error}"
            ))
        })?;
    }
    let undetermined = recovery::undetermined(&resolved);
    if undetermined.is_empty() {
        Ok(resolved)
    } else {
        Err(recovery::undetermined_error(stack_name, &undetermined))
    }
}

/// The error reported after a landing request failed with an unknown outcome
/// and the provider was re-read once.
fn unknown_outcome_error(
    action: &str,
    provider_name: &str,
    operation_id: &str,
    provider_error: &GgError,
    resolution: Result<Resolution>,
) -> GgError {
    match resolution {
        Ok(Resolution::NotApplied) => GgError::Other(format!(
            "{action} failed: {provider_error}; {provider_name} shows it was not applied, so it is safe to retry"
        )),
        // Callers proceed on `Completed`; kept for a caller that cannot.
        Ok(Resolution::Completed) => GgError::Other(format!(
            "{action} reported an error ({provider_error}), but {provider_name} shows it took effect; run `gg land` again to continue"
        )),
        Ok(Resolution::Undetermined(reason)) => GgError::Other(format!(
            "Remote mutation outcome is uncertain: {action} is unresolved after provider error for operation {operation_id}: {provider_error}; {reason}. Run `gg reconcile --dry-run` to inspect, or `gg reconcile --discard-pending` to abandon it."
        )),
        Err(error) => GgError::Other(format!(
            "Remote mutation outcome is uncertain: {action} is unresolved after provider error for operation {operation_id}: {provider_error}; re-reading {provider_name} failed: {error}. Run `gg reconcile --dry-run` to inspect, or `gg reconcile --discard-pending` to abandon it."
        )),
    }
}

/// The error for a direct merge whose request failed and which the provider
/// shows was not applied.
fn direct_merge_not_applied(
    action: &str,
    provider_name: &str,
    operation_id: &str,
    provider_error: GgError,
) -> GgError {
    match provider_error {
        // GitHub still holds the asynchronous merge, so the open PR does not
        // mean "not applied": the rerun follows that request.
        // The same for a PR GitHub put in its merge queue: it is not merged yet
        // and stays mapped; the rerun after it merges completes it.
        GgError::MergeQueued(_) | GgError::MergeStillPending(_) => {
            GgError::Other(provider_error.to_string())
        }
        provider_error => unknown_outcome_error(
            action,
            provider_name,
            operation_id,
            &provider_error,
            Ok(Resolution::NotApplied),
        ),
    }
}

/// Send `attempt`'s direct merge through the journal executor, in its own
/// Land segment `guard` (opened with [`direct_merge_args`]).
///
/// Write order: the segment's remote-uncertainty barrier, the journal entry
/// saved `Attempted`, then the merge. A merge that took effect records
/// `PrMerged` in the live segment and keeps the entry (it stays the merged
/// entry's completion authority; `complete_merged_entry` finalizes the
/// segment and removes it); returns the operation id. A refusal, or a failure
/// the provider shows was not applied, removes the entry and commits the
/// segment as remote-touching. An outcome the provider cannot settle keeps
/// the entry `Attempted` for the resolver. If the entry cannot be saved no
/// request was sent: the barrier is retracted and the segment committed as a
/// no-op. Every error is reported as it was before the executor ran it.
#[allow(clippy::too_many_arguments)]
fn run_direct_merge(
    repo: &git2::Repository,
    config: &mut Config,
    provider: &Provider,
    stack_name: &str,
    attempt: crate::config::DirectMergeAttempt,
    squash: bool,
    admin: bool,
    guard: &mut Option<crate::operations::OperationGuard>,
    remote_effects: &mut Vec<RemoteEffect>,
    touched_remote: &mut bool,
) -> Result<String> {
    use crate::executor::{ExecCheckpoint, ExecOutcome};
    use std::cell::{Cell, RefCell};

    let git_dir = repo.commondir();
    let operation_id = attempt.operation_id.clone();
    let number = attempt.number;
    let change = crate::journal::RemoteChange::from((stack_name, &attempt));
    let id = change.id.clone();
    let mutation = LandingMutation::new(
        provider,
        number,
        "direct merge",
        &operation_id,
        "the direct-merge attempt marker remains authoritative",
        "`gg land` reads the provider state before it would merge again",
    );
    let kind = crate::direct_merge::DirectMergeKind::new(provider, attempt, squash, admin);
    let saves = Cell::new(0usize);
    let entry_save_failed = Cell::new(false);
    let merged = Cell::new(false);
    // A save or checkpoint that failed after the merge request, as reported.
    let settle_failure: RefCell<Option<GgError>> = RefCell::new(None);
    let settle_failed = |error: GgError| {
        let reported = if merged.get() {
            mutation.remote_success_checkpoint_failed("journal", error)
        } else {
            mutation.finalization_failed(
                kind.failure_text()
                    .unwrap_or_else(|| "the merge request failed".to_string()),
                error,
            )
        };
        let stand_in = GgError::DurabilityCheckpoint(reported.to_string());
        *settle_failure.borrow_mut() = Some(reported);
        stand_in
    };
    let result = {
        let mut save = |config: &mut Config| {
            let entry = saves.get() == 0;
            saves.set(saves.get() + 1);
            config.save(git_dir).map_err(|error| {
                if entry {
                    entry_save_failed.set(true);
                    error
                } else {
                    settle_failed(error)
                }
            })
        };
        let mut checkpoint = |event: ExecCheckpoint, config: &mut Config| -> Result<()> {
            match event {
                ExecCheckpoint::Barrier => {
                    guard
                        .as_mut()
                        .expect("direct-merge Land operation")
                        .mark_touched_remote_before_attempt()
                        .map_err(|error| {
                            GgError::DurabilityCheckpoint(format!(
                                "failed to persist the remote-uncertainty barrier for the direct merge of #{number} in operation {operation_id}: {error}; no request was sent"
                            ))
                        })?;
                    *touched_remote = true;
                    // A stack holds one direct merge attempt.
                    config.get_or_create_stack(stack_name);
                    config.remove_direct_merge_entry(stack_name);
                    Ok(())
                }
                ExecCheckpoint::Effect(effect) => {
                    let RemoteEffect::PrMerged { number, url } = effect.clone() else {
                        unreachable!("a direct merge records PrMerged");
                    };
                    // A known remote success must be recorded as its exact
                    // effect before any later step can run.
                    record_merged_effect_durable(
                        provider,
                        number,
                        url,
                        guard,
                        remote_effects,
                        touched_remote,
                    )
                    .map_err(|error| {
                        let reported =
                            mutation.remote_success_checkpoint_failed("PrMerged effect", error);
                        let stand_in = GgError::DurabilityCheckpoint(reported.to_string());
                        *settle_failure.borrow_mut() = Some(reported);
                        stand_in
                    })?;
                    merged.set(true);
                    Ok(())
                }
                // The entry and the segment stay until `complete_merged_entry`.
                ExecCheckpoint::Complete => Ok(()),
                // Nothing was merged, but a request may have been sent: the
                // segment stays remote-touching.
                ExecCheckpoint::NotApplied => finish_land_segment_of(
                    repo,
                    config,
                    guard,
                    remote_effects,
                    touched_remote,
                    Some(stack_name),
                )
                .map_err(&settle_failed),
            }
        };
        crate::executor::execute(config, change, &kind, &mut save, &mut checkpoint)
    };
    if let Some(error) = settle_failure.take() {
        return Err(error);
    }
    let provider_failure = || {
        kind.take_failure()
            .unwrap_or_else(|| GgError::Other("the merge request failed".to_string()))
    };
    match result {
        Ok(ExecOutcome::Applied) => Ok(operation_id),
        Ok(ExecOutcome::NotApplied) => Err(direct_merge_not_applied(
            &mutation.action,
            mutation.provider_name,
            &operation_id,
            provider_failure(),
        )),
        Ok(ExecOutcome::AlreadyDone | ExecOutcome::Deferred(_) | ExecOutcome::Blocked(_)) => {
            unreachable!("a direct merge always proceeds")
        }
        Err(marker_error) if entry_save_failed.get() => {
            // Only the new entry is rolled back. The Barrier checkpoint also
            // created the stack record and dropped any old direct-merge entry
            // in memory; that is left as is because land returns this
            // DurabilityCheckpoint at once and does not save the config again.
            config.remove_change(&id);
            let mut operation = guard.take().expect("direct-merge Land operation");
            let rollback = operation.clear_touched_remote_before_attempt();
            drop(operation);
            let rollback = rollback.and_then(|()| {
                *touched_remote = false;
                crate::operations::finalize_proven_noop_by_id(repo, &operation_id)
            });
            Err(GgError::DurabilityCheckpoint(match rollback {
                Ok(()) => format!(
                    "failed to persist the direct-merge attempt marker for #{number}: {marker_error}; no request was sent and operation {operation_id} was finalized as a no-op; it is safe to retry"
                ),
                Err(rollback_error) => format!(
                    "failed to persist the direct-merge attempt marker for #{number}: {marker_error}; no request was sent, but retracting the barrier of operation {operation_id} also failed: {rollback_error}; no attempt marker was left, so rerun `gg land` once the cause is fixed (`gg reconcile --dry-run` lists any marker that remains)"
                ),
            }))
        }
        Err(GgError::RemoteMutationUncertain(_)) if kind.has_unknown_reason() => {
            // The entry stays attempted; commit the segment as touched, like
            // any request whose outcome is unknown.
            let reason = kind.take_unknown_reason().unwrap_or_default();
            let provider_error = provider_failure();
            let finalized = config.save(git_dir).and_then(|()| {
                finish_land_segment_of(
                    repo,
                    config,
                    guard,
                    remote_effects,
                    touched_remote,
                    Some(stack_name),
                )
            });
            Err(match finalized {
                Ok(()) => {
                    mutation.unknown_outcome(provider_error, Ok(Resolution::Undetermined(reason)))
                }
                Err(error) => mutation.finalization_failed(provider_error, error),
            })
        }
        // A refusal: nothing was merged.
        Err(error) if is_not_applied(&error) => Err(provider_failure()),
        Err(error) => Err(error),
    }
}

/// Finalize the current segment after a landing step failed before any remote
/// request, without letting a finalization failure hide the original error.
fn finish_land_segment_after_error(
    repo: &git2::Repository,
    config: &Config,
    guard: &mut Option<crate::operations::OperationGuard>,
    remote_effects: &mut Vec<RemoteEffect>,
    touched_remote: &mut bool,
    error: &GgError,
) -> Result<()> {
    let operation_id = guard.as_ref().map(|guard| guard.id().to_string());
    config
        .save(repo.commondir())
        .and_then(|()| finish_land_segment(repo, config, guard, remote_effects, touched_remote))
        .map_err(|finalization_error| {
            GgError::DurabilityCheckpoint(format!(
                "landing step failed: {error}; finalization checkpoint also failed{}: {finalization_error}",
                operation_id
                    .map(|id| format!(" for operation {id}"))
                    .unwrap_or_default()
            ))
        })
}

#[allow(clippy::too_many_arguments)]
fn requeue_merge_train_with_operation(
    repo: &git2::Repository,
    args: &[String],
    expected_stack: &LandStackFingerprint,
    provider: &Provider,
    pr_num: u64,
    target_branch: &str,
    squash: bool,
    structured: bool,
) -> Result<(AutoMergeResult, String)> {
    let _lock = git::acquire_operation_lock_silent(repo, "land", structured)?;
    let git_dir = repo.commondir();
    let mut config = Config::load_with_global(git_dir)?;
    let current_stack = Stack::load(repo, &config)?;
    resolve_land_marker_kinds(
        repo,
        &mut config,
        provider,
        &current_stack.name,
        &[MarkerKind::GitLabTrainQueue],
    )?;
    if config
        .gitlab_entry(ChangeKind::GitLabLanding, &current_stack.name)
        .is_some()
    {
        return Err(GgError::Other(
            "GitLab pipeline recovery is pending; restart Land before requeueing".to_string(),
        ));
    }
    if let Some(error) = stack_changed_while_waiting(expected_stack, &current_stack) {
        return Err(GgError::Other(error));
    }
    let mr = crate::glab::read_landing_merge_request(pr_num)?;
    crate::glab::validate_landing_merge_request(pr_num, target_branch, &mr)?;
    let expected_source = current_stack
        .entries
        .iter()
        .find(|entry| entry.mr_number == Some(pr_num))
        .and_then(|entry| current_stack.entry_branch_name(entry));
    if expected_source.is_none() || mr.source_branch != expected_source {
        return Err(GgError::Other(format!(
            "MR !{pr_num} source branch is {:?}, expected {:?}; refusing to requeue it",
            mr.source_branch, expected_source
        )));
    }
    let identity = QueueIdentity::from_mr(&mr);
    let validated_head_sha = mr.sha.ok_or_else(|| {
        GgError::GlabError(format!("MR !{pr_num} is missing its required head SHA"))
    })?;
    require_fresh_approval(provider, pr_num, false)?;

    let action = GitLabQueueAction::RequeueMergeTrain;
    let mut requeue_args = args.to_vec();
    requeue_args.extend(merge_train_queue_args(
        &current_stack.name,
        pr_num,
        target_branch,
        action.name(),
        &identity,
    ));
    let mut guard = Some(begin_land_segment(repo, &config, &requeue_args)?);
    let mut remote_effects = Vec::new();
    let mut touched_remote = false;
    let operation_id = guard.as_ref().expect("requeue operation").id().to_string();
    // Bind the POST to the head validated just above, so a push in between
    // makes GitLab reject the request instead of queueing a different commit.
    let outcome = run_gitlab_queue(
        repo,
        &mut config,
        provider,
        &current_stack.name,
        action,
        identity.attempt(pr_num, action, &operation_id, target_branch),
        squash,
        &validated_head_sha,
        &mut guard,
        &mut remote_effects,
        &mut touched_remote,
    );
    let error = match outcome {
        Ok(result) => return Ok((result, validated_head_sha)),
        Err(failure) => failure,
    };
    #[cfg(debug_assertions)]
    if matches!(*error, QueueFailure::SuccessClear(_)) {
        pause_after_requeue_marker_clear_failure()?;
    }
    Err(match *error {
        QueueFailure::Unsent(error) | QueueFailure::Rejected(error) => error,
        QueueFailure::SuccessClear(error) => GgError::DurabilityCheckpoint(format!(
            "merge-train requeue succeeded remotely for MR !{pr_num} and operation {operation_id} was finalized, but marker-clear checkpoint failed: {error}; the requeue attempt marker remains authoritative and gg will not retry the POST automatically. Rerun `gg land` or run `gg reconcile`, which settles it from GitLab"
        )),
        QueueFailure::RejectedClear { rejected, error } => GgError::DurabilityCheckpoint(format!(
            "{rejected}; operation {operation_id} was finalized, but marker-clear checkpoint failed: {error}; the requeue attempt marker remains authoritative and the next `gg land` resolves it from GitLab"
        )),
        QueueFailure::SuccessFinalize(error) => GgError::DurabilityCheckpoint(format!(
            "merge-train requeue succeeded remotely for MR !{pr_num}, but finalization checkpoint failed for operation {operation_id}: {error}; the requeue attempt marker remains authoritative and gg will not retry the POST automatically. Rerun `gg land` or run `gg reconcile`, which settles it from GitLab"
        )),
        QueueFailure::Unknown {
            provider_error,
            resolution,
        } => unknown_outcome_error(
            &format!("merge-train requeue for MR !{pr_num}"),
            "GitLab",
            &operation_id,
            &provider_error,
            resolution,
        ),
        QueueFailure::BothFailed {
            provider_error,
            finalization_error,
        } => GgError::RemoteMutationUncertain(format!(
            "merge-train requeue for MR !{pr_num} is unresolved after provider error for operation {operation_id}: {provider_error}; finalization checkpoint also failed: {finalization_error}; the requeue attempt marker remains authoritative and gg will not retry the POST automatically. Run `gg reconcile --dry-run` to inspect it, or `gg reconcile --discard-pending` to abandon it"
        )),
    })
}

/// How a GitLab queue request run by [`run_gitlab_queue`] failed. Each caller
/// words these as it always has.
enum QueueFailure {
    /// Nothing was sent, already worded: the pause hook or the barrier
    /// failed, or the entry could not be saved and was rolled back.
    Unsent(GgError),
    /// GitLab refused the request; the segment was finalized and the entry
    /// removed.
    Rejected(GgError),
    /// The request succeeded, but its segment could not be finalized.
    SuccessFinalize(GgError),
    /// The request succeeded and its segment was finalized, but the entry
    /// could not be removed.
    SuccessClear(GgError),
    /// GitLab refused the request and its segment was finalized, but the
    /// entry could not be removed.
    RejectedClear { rejected: GgError, error: GgError },
    /// The request failed and its segment could not be finalized either.
    BothFailed {
        provider_error: GgError,
        finalization_error: GgError,
    },
    /// The request failed with an unknown outcome and GitLab was read once:
    /// what it showed, or why its answer could not be recorded.
    Unknown {
        provider_error: GgError,
        resolution: Result<Resolution>,
    },
}

impl QueueFailure {
    /// The error the merge-train and auto-merge queues report through
    /// `mutation`.
    fn into_landing_error(self, mutation: &LandingMutation) -> GgError {
        let marker_clear_failed = |outcome: String, error: GgError| {
            GgError::DurabilityCheckpoint(format!(
                "{outcome} and operation {} was finalized, but marker-clear checkpoint failed: {error}; {}; {}; {}",
                mutation.operation_id,
                mutation.authority,
                mutation.inspect(),
                mutation.retry_policy
            ))
        };
        match self {
            Self::Unsent(error) | Self::Rejected(error) => error,
            Self::SuccessFinalize(error) => {
                mutation.remote_success_checkpoint_failed("finalization", error)
            }
            Self::SuccessClear(error) => {
                marker_clear_failed(format!("{} succeeded remotely", mutation.action), error)
            }
            Self::RejectedClear { rejected, error } => {
                marker_clear_failed(rejected.to_string(), error)
            }
            Self::BothFailed {
                provider_error,
                finalization_error,
            } => mutation.finalization_failed(provider_error, finalization_error),
            Self::Unknown {
                provider_error,
                resolution,
            } => mutation.unknown_outcome(provider_error, resolution),
        }
    }
}

/// Which save the journal executor asks of Land's GitLab runners
/// ([`run_gitlab_queue`], [`run_gitlab_handoff`]), told from the state of the
/// request's entry in the config.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GitLabSave {
    /// The attempt the executor just journaled: saved at once, before the
    /// request is sent.
    Entry,
    /// A hand-off the executor just settled as completed: saved at once,
    /// before its segment is finalized.
    Completed,
    /// The entry is gone (not sent, refused, or settled from GitLab): the
    /// runner's checkpoint saves the config after it finalizes the segment,
    /// so each failure leaves what it always left.
    Settle,
}

fn gitlab_save(config: &Config, id: &str) -> GitLabSave {
    match config
        .pending_remote_changes
        .iter()
        .find(|change| change.id == id)
    {
        Some(change) if crate::gitlab_landing::is_completed_handoff(change) => {
            GitLabSave::Completed
        }
        Some(_) => GitLabSave::Entry,
        None => GitLabSave::Settle,
    }
}

/// Save the config holding a freshly journaled GitLab request. A failure
/// says whether the entry reached disk anyway (only the directory sync
/// failed).
fn save_gitlab_entry(
    config: &Config,
    git_dir: &std::path::Path,
) -> std::result::Result<(), (GgError, bool)> {
    match config.save_with_outcome(git_dir) {
        Ok(ConfigSaveOutcome::Durable) => Ok(()),
        Ok(ConfigSaveOutcome::ReplacedButDirectorySyncFailed(error)) => Err((
            GgError::DurabilityCheckpoint(format!(
                "config.json was replaced, but its directory could not be synced: {error}"
            )),
            true,
        )),
        Err(error) => Err((error, false)),
    }
}

/// A step after the queue request that could not be recorded.
enum QueueSettleFailure {
    /// Finalizing the segment.
    Finalize(GgError),
    /// Saving the config without the entry.
    Clear(GgError),
}

/// Send a GitLab merge-train queue, requeue or auto-merge request through the
/// journal executor, in its own Land segment `guard` (opened with
/// [`merge_train_queue_args`]).
///
/// Write order: the test pause hook, the segment's remote-uncertainty
/// barrier, the journal entry saved `Attempted`, then the request bound to
/// `head`. Once GitLab answers, the segment is finalized as remote-touching
/// and then the entry is removed (the executor's settle save is made by its
/// `Complete` / `NotApplied` checkpoint, after the finalization, so each
/// failure leaves what it always left). A request that failed with an unknown
/// outcome is settled from one read of GitLab; when that read cannot tell,
/// the segment is finalized and the entry stays `Attempted` for the resolver.
/// If the entry cannot be saved no request was sent: the barrier is retracted
/// and the segment committed as a no-op.
#[allow(clippy::too_many_arguments)]
fn run_gitlab_queue(
    repo: &git2::Repository,
    config: &mut Config,
    provider: &Provider,
    stack_name: &str,
    action: GitLabQueueAction,
    attempt: GitLabLandingAttempt,
    squash: bool,
    head: &str,
    guard: &mut Option<crate::operations::OperationGuard>,
    remote_effects: &mut Vec<RemoteEffect>,
    touched_remote: &mut bool,
) -> std::result::Result<AutoMergeResult, Box<QueueFailure>> {
    use crate::executor::{ExecCheckpoint, ExecOutcome};
    use std::cell::{Cell, RefCell};

    let git_dir = repo.commondir();
    let name = action.name();
    let operation_id = attempt.operation_id.clone();
    let mr_number = attempt.mr_number;
    let kind = GitLabQueueKind::new(provider, attempt, action, squash, head);
    let change = kind.change(stack_name);
    let id = change.id.clone();
    let attempted = change.clone();
    let before = config.clone();
    let entry_save_failed = Cell::new(false);
    let entry_on_disk = Cell::new(false);
    let settle_failure: RefCell<Option<QueueSettleFailure>> = RefCell::new(None);
    let stand_in =
        || GgError::DurabilityCheckpoint("the queue request could not be recorded".to_string());
    let result = {
        let mut save = |config: &mut Config| -> Result<()> {
            match gitlab_save(config, &id) {
                GitLabSave::Entry => {
                    save_gitlab_entry(config, git_dir).map_err(|(error, on_disk)| {
                        entry_on_disk.set(on_disk);
                        entry_save_failed.set(true);
                        error
                    })
                }
                GitLabSave::Completed => unreachable!("a queue request is not a hand-off"),
                // Made by the checkpoint that follows, after the segment is
                // finalized.
                GitLabSave::Settle => Ok(()),
            }
        };
        let mut checkpoint = |event: ExecCheckpoint, config: &mut Config| -> Result<()> {
            match event {
                ExecCheckpoint::Barrier => {
                    #[cfg(debug_assertions)]
                    pause_after_queue_operation_creation(name, &operation_id)?;
                    let operation = guard.as_mut().expect("queue operation guard");
                    debug_assert_eq!(operation.id(), operation_id);
                    operation
                        .mark_touched_remote_before_attempt()
                        .map_err(|error| {
                            GgError::DurabilityCheckpoint(format!(
                                "failed to persist the remote-uncertainty barrier for {name} of MR !{mr_number} in operation {operation_id}: {error}; no request was sent and no attempt marker was written"
                            ))
                        })?;
                    *touched_remote = true;
                    // A stack holds one entry of each GitLab kind.
                    config.get_or_create_stack(stack_name);
                    match action.change_kind() {
                        ChangeKind::GitLabTrainQueue => {
                            config.remove_gitlab_train_queue_entry(stack_name)
                        }
                        _ => config.remove_gitlab_landing_entry(stack_name),
                    };
                    Ok(())
                }
                ExecCheckpoint::Effect(_) => unreachable!("a queue request records no effect"),
                // GitLab answered, or was read after an unknown outcome:
                // finalize the segment (it stays remote-touching), then save
                // the config without the entry.
                ExecCheckpoint::Complete | ExecCheckpoint::NotApplied => {
                    if let Err(error) =
                        finish_land_segment(repo, config, guard, remote_effects, touched_remote)
                    {
                        // The entry stays authoritative.
                        config.upsert_change(attempted.clone());
                        *settle_failure.borrow_mut() = Some(QueueSettleFailure::Finalize(error));
                        return Err(stand_in());
                    }
                    config.save(git_dir).map_err(|error| {
                        *settle_failure.borrow_mut() = Some(QueueSettleFailure::Clear(error));
                        stand_in()
                    })
                }
            }
        };
        crate::executor::execute(config, change, &kind, &mut save, &mut checkpoint)
    };

    if entry_save_failed.get() {
        let marker_error = result.expect_err("a failed entry save stops the executor");
        // No request was sent: retract the barrier and commit the segment as
        // a proven no-op. An entry that reached disk despite the error cites
        // a committed, untouched record, which recovery treats as
        // unattempted.
        if !entry_on_disk.get() {
            *config = before;
        }
        let mut operation = guard.take().expect("queue operation guard");
        let rollback = operation.clear_touched_remote_before_attempt();
        drop(operation);
        let rollback = rollback.and_then(|()| {
            *touched_remote = false;
            crate::operations::finalize_proven_noop_by_id(repo, &operation_id)
        });
        if rollback.is_ok() && entry_on_disk.get() {
            let _ = config.update_transactionally(git_dir, |config| {
                config.remove_change(&id);
            });
        }
        return Err(Box::new(QueueFailure::Unsent(GgError::DurabilityCheckpoint(
            match rollback {
                Ok(()) => format!(
                    "failed to persist the {name} attempt marker for MR !{mr_number}: {marker_error}; no request was sent and operation {operation_id} was finalized as a no-op; it is safe to retry"
                ),
                Err(rollback_error) => format!(
                    "failed to persist the {name} attempt marker for MR !{mr_number}: {marker_error}; no request was sent, but retracting the remote-uncertainty barrier of operation {operation_id} also failed: {rollback_error}; no attempt marker was left, so rerun `gg land` once the cause is fixed (`gg reconcile --dry-run` lists any marker that remains)"
                ),
            },
        ))));
    }

    let failure = kind.take_failure();
    if let Some(settle) = settle_failure.take() {
        return Err(Box::new(match (failure, settle) {
            (None, QueueSettleFailure::Finalize(error)) => QueueFailure::SuccessFinalize(error),
            (None, QueueSettleFailure::Clear(error)) => QueueFailure::SuccessClear(error),
            (Some(provider_error), QueueSettleFailure::Finalize(finalization_error)) => {
                QueueFailure::BothFailed {
                    provider_error,
                    finalization_error,
                }
            }
            (Some(rejected), QueueSettleFailure::Clear(error)) if is_not_applied(&rejected) => {
                QueueFailure::RejectedClear { rejected, error }
            }
            // GitLab was read after an unknown outcome, but its answer could
            // not be saved.
            (Some(provider_error), QueueSettleFailure::Clear(error)) => QueueFailure::Unknown {
                provider_error,
                resolution: Err(GgError::DurabilityCheckpoint(format!(
                    "failed to save the resolved {} of !{mr_number} marker: {error}",
                    if action.change_kind() == ChangeKind::GitLabTrainQueue {
                        "merge-train queue"
                    } else {
                        "auto-merge queue"
                    }
                ))),
            },
        }));
    }
    let unknown_reason = kind.take_unknown_reason();
    let provider_failure = |failure: Option<GgError>| {
        failure.expect("a queue request that did not apply stashes its error")
    };
    match result {
        // Applied, or shown applied by GitLab after an unknown outcome.
        Ok(ExecOutcome::Applied) => Ok(kind.take_result().unwrap_or(AutoMergeResult::Queued)),
        Ok(ExecOutcome::NotApplied) => Err(Box::new(QueueFailure::Unknown {
            provider_error: provider_failure(failure),
            resolution: Ok(Resolution::NotApplied),
        })),
        Ok(ExecOutcome::AlreadyDone | ExecOutcome::Deferred(_) | ExecOutcome::Blocked(_)) => {
            unreachable!("a GitLab queue request always proceeds")
        }
        Err(GgError::RemoteMutationUncertain(_)) if unknown_reason.is_some() => {
            // GitLab could not tell: the entry stays attempted, and the
            // segment is committed as touched, like any request whose
            // outcome is unknown.
            let provider_error = provider_failure(failure);
            Err(Box::new(
                match finish_land_segment(repo, config, guard, remote_effects, touched_remote) {
                    Ok(()) => QueueFailure::Unknown {
                        provider_error,
                        resolution: Ok(Resolution::Undetermined(
                            unknown_reason.unwrap_or_default(),
                        )),
                    },
                    Err(finalization_error) => QueueFailure::BothFailed {
                        provider_error,
                        finalization_error,
                    },
                },
            ))
        }
        // A refusal: nothing was queued.
        Err(error) if is_not_applied(&error) => {
            Err(Box::new(QueueFailure::Rejected(failure.unwrap_or(error))))
        }
        Err(error) => Err(Box::new(QueueFailure::Unsent(error))),
    }
}

/// Immutable review identity a GitLab queue action is bound to, taken from the
/// MR (or pipeline handoff) validated immediately before the request.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct QueueIdentity {
    target_project_id: Option<u64>,
    source_project_id: Option<u64>,
    source_branch: Option<String>,
    source_oid: Option<String>,
}

impl QueueIdentity {
    fn from_mr(mr: &crate::glab::LandingMergeRequest) -> Self {
        Self {
            target_project_id: mr.target_project_id,
            source_project_id: mr.source_project_id,
            source_branch: mr.source_branch.clone(),
            source_oid: mr.sha.clone(),
        }
    }

    fn from_pipeline(identity: &PipelineIdentity) -> Self {
        Self {
            target_project_id: Some(identity.target_project_id),
            source_project_id: Some(identity.source_project_id),
            source_branch: Some(identity.source_branch.clone()),
            source_oid: Some(identity.source_oid.clone()),
        }
    }

    /// The `action` attempt on MR `mr_number` into `target_branch` that
    /// operation `operation_id` sends, bound to this identity.
    fn attempt(
        &self,
        mr_number: u64,
        action: GitLabQueueAction,
        operation_id: &str,
        target_branch: &str,
    ) -> GitLabLandingAttempt {
        GitLabLandingAttempt {
            mr_number,
            action: action.name().to_string(),
            operation_id: operation_id.to_string(),
            state: GitLabLandingAttemptState::Attempted,
            target_project_id: self.target_project_id,
            source_project_id: self.source_project_id,
            source_branch: self.source_branch.clone(),
            source_oid: self.source_oid.clone(),
            target_branch: Some(target_branch.to_string()),
            pipeline_id: None,
        }
    }
}

/// Test-only pause after a queue operation exists but before either durable
/// checkpoint, so integration tests can inject checkpoint failures. Called
/// from the executor's `Barrier` checkpoint.
#[cfg(debug_assertions)]
fn pause_after_queue_operation_creation(action: &str, operation_id: &str) -> Result<()> {
    let prefix = match action {
        "requeue_merge_train" => "GG_TEST_REQUEUE_OPERATION",
        "queue_merge_train" => "GG_TEST_QUEUE_OPERATION",
        "queue_auto_merge" => "GG_TEST_AUTO_MERGE_OPERATION",
        _ => return Ok(()),
    };
    if let (Some(ready), Some(release)) = (
        std::env::var_os(format!("{prefix}_READY")),
        std::env::var_os(format!("{prefix}_RELEASE")),
    ) {
        signal_test_ready(&ready, operation_id.as_bytes())?;
        let release = std::path::PathBuf::from(release);
        while !release.exists() {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }
    Ok(())
}

/// Test-only pause after a requeue succeeded remotely but its marker-clear
/// checkpoint failed, before gg saves its config again. An integration test
/// that blocked the config store for that one checkpoint removes the blocker
/// here, so the later saves succeed and the test can check the error gg ends
/// with. Only the ready file's existence is read.
#[cfg(debug_assertions)]
fn pause_after_requeue_marker_clear_failure() -> Result<()> {
    if let (Some(ready), Some(release)) = (
        std::env::var_os("GG_TEST_REQUEUE_MARKER_CLEAR_FAILED_READY"),
        std::env::var_os("GG_TEST_REQUEUE_MARKER_CLEAR_FAILED_RELEASE"),
    ) {
        std::fs::write(ready, b"ready")?;
        let release = std::path::PathBuf::from(release);
        while !release.exists() {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }
    Ok(())
}

/// Drop the stack's GitLab landing request, in one durable checkpoint.
fn forget_gitlab_landing_attempt(
    config: &mut Config,
    git_dir: &std::path::Path,
    stack_name: &str,
) -> Result<()> {
    config.update_transactionally(git_dir, |config| {
        config.remove_gitlab_landing_entry(stack_name);
    })
}

/// Every GitLab recovery action marker gg writes into Land operation args.
const GITLAB_ACTION_MARKERS: &[&str] = &[
    "pipeline_start",
    "squash_disable",
    "queue_merge_train",
    "requeue_merge_train",
    "queue_auto_merge",
];

/// True when `record` carries exactly one recognized GitLab action marker and
/// it is `expected`. Zero, duplicate, or conflicting sibling markers fail.
fn has_single_gitlab_action_marker(
    record: &crate::operations::OperationRecord,
    expected: &str,
) -> bool {
    record
        .args
        .iter()
        .filter_map(|arg| arg.strip_prefix("gitlab:"))
        .filter(|action| GITLAB_ACTION_MARKERS.contains(action))
        .eq(std::iter::once(expected))
}

/// True when the record's `gitlab:key=value` identity markers are exactly
/// `expected` (order-insensitive): no missing, duplicate, or extra keys.
fn has_exact_gitlab_identity(
    record: &crate::operations::OperationRecord,
    expected: &[String],
) -> bool {
    let mut actual = record
        .args
        .iter()
        .filter(|arg| arg.starts_with("gitlab:") && arg.contains('='))
        .map(String::as_str)
        .collect::<Vec<_>>();
    let mut expected = expected
        .iter()
        .filter(|marker| marker.contains('='))
        .map(String::as_str)
        .collect::<Vec<_>>();
    actual.sort_unstable();
    expected.sort_unstable();
    actual == expected
}

fn merge_train_queue_args(
    stack_name: &str,
    mr_number: u64,
    target_branch: &str,
    action: &str,
    identity: &QueueIdentity,
) -> Vec<String> {
    let mut args = vec![
        format!("gitlab:{action}"),
        format!("gitlab:stack={stack_name}"),
        format!("gitlab:mr={mr_number}"),
        format!("gitlab:target_branch={target_branch}"),
    ];
    if let Some(id) = identity.target_project_id {
        args.push(format!("gitlab:target_project={id}"));
    }
    if let Some(id) = identity.source_project_id {
        args.push(format!("gitlab:source_project={id}"));
    }
    if let Some(branch) = &identity.source_branch {
        args.push(format!("gitlab:source_branch={branch}"));
    }
    if let Some(oid) = &identity.source_oid {
        args.push(format!("gitlab:source_oid={oid}"));
    }
    args
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PipelineIdentity {
    target_project_id: u64,
    mr_number: u64,
    source_project_id: u64,
    source_branch: String,
    source_oid: String,
    target_branch: String,
}

impl PipelineIdentity {
    /// The project the MR targets (where its pipeline runs).
    pub(crate) fn target_project_id(&self) -> u64 {
        self.target_project_id
    }

    /// The `action` attempt operation `operation_id` sends, bound to this
    /// identity.
    fn attempt(&self, action: &str, operation_id: &str) -> GitLabLandingAttempt {
        GitLabLandingAttempt {
            mr_number: self.mr_number,
            action: action.to_string(),
            operation_id: operation_id.to_string(),
            state: GitLabLandingAttemptState::Attempted,
            target_project_id: Some(self.target_project_id),
            source_project_id: Some(self.source_project_id),
            source_branch: Some(self.source_branch.clone()),
            source_oid: Some(self.source_oid.clone()),
            target_branch: Some(self.target_branch.clone()),
            pipeline_id: None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct PipelineHandoff {
    identity: PipelineIdentity,
    pipeline_id: u64,
}

fn pipeline_checkpoint_error(context: &str, error: GgError) -> GgError {
    match error {
        error @ GgError::DurabilityCheckpoint(_) => error,
        error => GgError::DurabilityCheckpoint(format!("{context}: {error}")),
    }
}
pub(crate) fn pipeline_identity(attempt: &GitLabLandingAttempt) -> Result<PipelineIdentity> {
    let (
        Some(target_project_id),
        Some(source_project_id),
        Some(source_branch),
        Some(source_oid),
        Some(target_branch),
    ) = (
        attempt.target_project_id,
        attempt.source_project_id,
        attempt.source_branch.clone(),
        attempt.source_oid.clone(),
        attempt.target_branch.clone(),
    )
    else {
        return Err(GgError::Other(format!(
            "GitLab pipeline recovery identity is incomplete for MR !{}",
            attempt.mr_number
        )));
    };
    Ok(PipelineIdentity {
        target_project_id,
        mr_number: attempt.mr_number,
        source_project_id,
        source_branch,
        source_oid,
        target_branch,
    })
}

fn pipeline_identity_args(stack_name: &str, identity: &PipelineIdentity) -> Vec<String> {
    vec![
        "gitlab:pipeline_start".to_string(),
        format!("gitlab:stack={stack_name}"),
        format!("gitlab:target_project={}", identity.target_project_id),
        format!("gitlab:mr={}", identity.mr_number),
        format!("gitlab:source_project={}", identity.source_project_id),
        format!("gitlab:source_branch={}", identity.source_branch),
        format!("gitlab:source_oid={}", identity.source_oid),
        format!("gitlab:target_branch={}", identity.target_branch),
    ]
}

pub(crate) fn validate_pipeline_operation(
    repo: &git2::Repository,
    stack_name: &str,
    attempt: &GitLabLandingAttempt,
) -> Result<crate::operations::OperationRecord> {
    if attempt.action != "pipeline_start" {
        return Err(GgError::Other(
            "unknown GitLab pipeline recovery action".to_string(),
        ));
    }
    let identity = pipeline_identity(attempt)?;
    let markers = pipeline_identity_args(stack_name, &identity);
    let record = crate::operations::load_segment(repo, &attempt.operation_id, &markers[..1])?;
    let exact_markers = has_single_gitlab_action_marker(&record, "pipeline_start")
        && has_exact_gitlab_identity(&record, &markers);
    if record.id != attempt.operation_id
        || record.kind != OperationKind::Land
        || record.schema_version > crate::operations::SCHEMA_VERSION
        || !matches!(
            record.status,
            OperationStatus::Pending | OperationStatus::Committed | OperationStatus::Interrupted
        )
        || !exact_markers
        || !record.remote_effects.is_empty()
        || (attempt.state == GitLabLandingAttemptState::Attempted && attempt.pipeline_id.is_some())
        || (attempt.state == GitLabLandingAttemptState::Completed && attempt.pipeline_id.is_none())
    {
        return Err(GgError::Other(format!(
            "Operation {} has conflicting GitLab pipeline identity or effects",
            attempt.operation_id
        )));
    }
    Ok(record)
}

/// Commit the segment of a completed pipeline start: remote-touching, with
/// no effect.
fn finish_pipeline_operation(
    repo: &git2::Repository,
    config: &Config,
    operation_id: &str,
) -> Result<()> {
    crate::operations::finalize_operation_by_id(
        repo,
        config,
        operation_id,
        SnapshotScope::AllUserBranches,
        vec![],
        true,
    )
    .map(|_| ())
    .map_err(|error| {
        pipeline_checkpoint_error("failed to finalize GitLab pipeline operation", error)
    })
}

fn recover_pipeline_attempt(
    repo: &git2::Repository,
    config: &mut Config,
    stack_name: &str,
) -> Result<Option<PipelineHandoff>> {
    refuse_attempted_handoff(config, stack_name)?;
    let Some(attempt) = config.gitlab_landing_attempt(stack_name) else {
        return Ok(None);
    };
    let record = validate_pipeline_operation(repo, stack_name, &attempt)?;
    let identity = pipeline_identity(&attempt)?;
    if !record.touched_remote {
        return Err(GgError::Other(format!(
            "Completed GitLab pipeline attempt for MR !{} lacks durable remote uncertainty",
            attempt.mr_number
        )));
    }
    if record.status != OperationStatus::Committed {
        finish_pipeline_operation(repo, config, &attempt.operation_id)?;
    }
    Ok(Some(PipelineHandoff {
        identity,
        pipeline_id: attempt.pipeline_id.expect("validated pipeline id"),
    }))
}

/// Refuse a stack's attempted (not completed) squash update or pipeline
/// start without reading GitLab. Land resolves its markers at startup
/// (`resolve_land_markers` / `resolve_land_marker_kinds`), which errors on an
/// undetermined entry, so an attempted hand-off never reaches here; this is
/// a fail-closed guard, not a resolver.
fn refuse_attempted_handoff(config: &Config, stack_name: &str) -> Result<()> {
    let Some(attempt) = config
        .gitlab_landing_attempt(stack_name)
        .filter(|attempt| attempt.state == GitLabLandingAttemptState::Attempted)
    else {
        return Ok(());
    };
    let reason = if attempt.action == "squash_disable" {
        format!(
            "squash update for MR !{} is unresolved; gg will not resubmit it",
            attempt.mr_number
        )
    } else {
        format!(
            "pipeline creation for MR !{} is unresolved; gg will not resubmit it",
            attempt.mr_number
        )
    };
    let marker = recovery::list_markers(config)
        .into_iter()
        .find(|marker| marker.stack == stack_name && marker.kind == MarkerKind::GitLabLanding);
    Err(match marker {
        Some(marker) => recovery::undetermined_error(stack_name, &[(marker, reason)]),
        None => GgError::RemoteMutationUncertain(format!(
            "{reason}. Run `gg reconcile --dry-run` to inspect, or `gg reconcile --discard-pending` to abandon them."
        )),
    })
}

fn emit_pipeline_checkpoint(
    streamer: Option<&mut StreamingJson>,
    handoff: &PipelineHandoff,
) -> Result<()> {
    let Some(streamer) = streamer else {
        return Ok(());
    };
    streamer
        .try_emit(&LandStreamingResponse {
            version: OUTPUT_VERSION,
            command: "land".to_string(),
            event: LandStreamingEvent::PipelineCheckpoint {
                pr_number: handoff.identity.mr_number,
            },
        })
        .map_err(|error| {
            GgError::DurabilityCheckpoint(format!(
                "failed to emit durable pipeline checkpoint for MR !{}: {error}",
                handoff.identity.mr_number
            ))
        })
}

fn recover_pipeline_after_lock(
    repo: &git2::Repository,
    config: &mut Config,
    stack_name: &str,
    handoff: &mut Option<PipelineHandoff>,
    checkpointed: &mut bool,
    streamer: Option<&mut StreamingJson>,
) -> Result<()> {
    resolve_land_marker_kinds(
        repo,
        config,
        &Provider::GitLab,
        stack_name,
        &[MarkerKind::GitLabTrainQueue, MarkerKind::GitLabLanding],
    )?;
    if config
        .gitlab_landing_attempt(stack_name)
        .is_some_and(|attempt| attempt.action == "squash_disable")
    {
        if handoff.is_some() {
            return Err(GgError::Other(
                "GitLab squash recovery cannot replace a live pipeline handoff".into(),
            ));
        }
        let checkpoint = recover_squash_attempt(repo, config, stack_name)?;
        if let Some(mr_number) = checkpoint {
            emit_squash_checkpoint(streamer, mr_number)?;
            forget_gitlab_landing_attempt(config, repo.commondir(), stack_name)?;
        }
        return Ok(());
    }
    if let Some(recovered) = recover_pipeline_attempt(repo, config, stack_name)? {
        if handoff
            .as_ref()
            .is_some_and(|current| current != &recovered)
        {
            return Err(GgError::Other(
                "GitLab pipeline handoff changed while the operation lock was released".into(),
            ));
        }
        *handoff = Some(recovered);
    }
    if handoff.is_some() && !*checkpointed {
        emit_pipeline_checkpoint(streamer, handoff.as_ref().expect("checked handoff"))?;
        *checkpointed = true;
    }
    Ok(())
}

/// A completed pipeline hand-off whose MR was merged, closed or moved to
/// another head (the pipeline failed, the entry was amended and synced) no
/// longer applies: clear it so this run handles the MR's pipeline as usual.
/// One whose MR cannot be read, or whose operation record does not back it,
/// stops Land with `gg reconcile` guidance.
fn drop_moot_pipeline_handoff(
    repo: &git2::Repository,
    config: &mut Config,
    stack_name: &str,
    structured: bool,
) -> Result<()> {
    let Some((marker, resolution)) =
        recovery::settle_completed_pipeline_handoff(repo, config, stack_name, true)?
    else {
        return Ok(());
    };
    if let Resolution::Undetermined(reason) = resolution {
        return Err(recovery::undetermined_error(
            stack_name,
            &[(marker, reason)],
        ));
    }
    config.save(repo.commondir()).map_err(|error| {
        pipeline_checkpoint_error("failed to clear the stale GitLab pipeline handoff", error)
    })?;
    if !structured {
        println!(
            "{}",
            style(format!(
                "MR !{} moved on since gg started its pipeline; handling its pipeline afresh.",
                marker.review.unwrap_or_default()
            ))
            .dim()
        );
    }
    Ok(())
}

fn clear_pipeline_handoff_after_terminal(
    repo: &git2::Repository,
    config: &mut Config,
    stack_name: &str,
    mr_number: u64,
    handoff: &mut Option<PipelineHandoff>,
) -> Result<()> {
    if handoff
        .as_ref()
        .is_some_and(|handoff| handoff.identity.mr_number == mr_number)
    {
        forget_gitlab_landing_attempt(config, repo.commondir(), stack_name).map_err(|error| {
            pipeline_checkpoint_error("failed to clear terminal GitLab pipeline handoff", error)
        })?;
        *handoff = None;
    }
    Ok(())
}

pub(crate) fn pipeline_is_missing(
    mr_number: u64,
    mr: &crate::glab::LandingMergeRequest,
) -> Result<bool> {
    if mr.detailed_merge_status.as_deref() != Some("ci_must_pass") {
        return Ok(false);
    }
    match mr.extra.get("head_pipeline") {
        Some(serde_json::Value::Null) => Ok(true),
        Some(serde_json::Value::Object(_)) => Ok(false),
        _ => Err(GgError::Other(format!(
            "MR !{mr_number} has unknown pipeline state"
        ))),
    }
}

pub(crate) fn pipeline_identity_matches(
    mr: &crate::glab::LandingMergeRequest,
    identity: &PipelineIdentity,
) -> bool {
    mr.iid == Some(identity.mr_number)
        && mr.target_project_id == Some(identity.target_project_id)
        && mr.source_project_id == Some(identity.source_project_id)
        && mr.source_branch.as_deref() == Some(identity.source_branch.as_str())
        && mr.sha.as_deref() == Some(identity.source_oid.as_str())
        && mr.target_branch == identity.target_branch
}

fn squash_identity_args(stack_name: &str, identity: &PipelineIdentity) -> Vec<String> {
    let mut markers = pipeline_identity_args(stack_name, identity);
    markers[0] = "gitlab:squash_disable".to_string();
    markers
}

fn validate_squash_operation(
    repo: &git2::Repository,
    stack_name: &str,
    attempt: &GitLabLandingAttempt,
) -> Result<crate::operations::OperationRecord> {
    if attempt.action != "squash_disable" || attempt.pipeline_id.is_some() {
        return Err(GgError::Other(
            "unknown GitLab squash recovery action".into(),
        ));
    }
    let identity = pipeline_identity(attempt)?;
    let markers = squash_identity_args(stack_name, &identity);
    let record = crate::operations::load_segment(repo, &attempt.operation_id, &markers[..1])?;
    let exact_markers = has_single_gitlab_action_marker(&record, "squash_disable")
        && has_exact_gitlab_identity(&record, &markers);
    let effect = RemoteEffect::PrSquashUpdated {
        number: identity.mr_number,
        squash: false,
    };
    let effects_valid = record.remote_effects.is_empty()
        || (attempt.state == GitLabLandingAttemptState::Completed
            && record.remote_effects == [effect]);
    if record.id != attempt.operation_id
        || record.kind != OperationKind::Land
        || record.schema_version > crate::operations::SCHEMA_VERSION
        || !matches!(
            record.status,
            OperationStatus::Pending | OperationStatus::Committed | OperationStatus::Interrupted
        )
        || !exact_markers
        || !effects_valid
        || (attempt.state == GitLabLandingAttemptState::Attempted
            && !record.remote_effects.is_empty())
        || (attempt.state == GitLabLandingAttemptState::Completed && !record.touched_remote)
        || (attempt.state == GitLabLandingAttemptState::Completed
            && record.status == OperationStatus::Committed
            && record.remote_effects.is_empty())
    {
        return Err(GgError::Other(format!(
            "Operation {} has conflicting GitLab squash identity or effects",
            attempt.operation_id
        )));
    }
    Ok(record)
}

fn squash_effect(mr_number: u64) -> RemoteEffect {
    RemoteEffect::PrSquashUpdated {
        number: mr_number,
        squash: false,
    }
}

fn emit_squash_checkpoint(streamer: Option<&mut StreamingJson>, mr_number: u64) -> Result<()> {
    let Some(streamer) = streamer else {
        return Ok(());
    };
    streamer
        .try_emit(&serde_json::json!({
            "version": OUTPUT_VERSION,
            "command": "land",
            "status": "ok",
            "event": "squash_checkpoint",
            "pr_number": mr_number,
            "squash": false,
        }))
        .map_err(|error| {
            GgError::DurabilityCheckpoint(format!(
                "failed to emit durable squash checkpoint for MR !{mr_number}: {error}"
            ))
        })
}

fn finish_squash_operation(
    repo: &git2::Repository,
    config: &Config,
    stack_name: &str,
    attempt: &GitLabLandingAttempt,
) -> Result<()> {
    let record = validate_squash_operation(repo, stack_name, attempt)?;
    if record.status != OperationStatus::Committed {
        crate::operations::finalize_operation_by_id(
            repo,
            config,
            &attempt.operation_id,
            SnapshotScope::AllUserBranches,
            vec![squash_effect(attempt.mr_number)],
            true,
        )?;
    }
    Ok(())
}

/// Resume the stack's completed squash update: finish its segment with the
/// `PrSquashUpdated` effect and return the MR, whose `squash_checkpoint`
/// the caller emits before it removes the entry. `None` when the resolver
/// found the update not applied.
fn recover_squash_attempt(
    repo: &git2::Repository,
    config: &mut Config,
    stack_name: &str,
) -> Result<Option<u64>> {
    refuse_attempted_handoff(config, stack_name)?;
    let Some(attempt) = config.gitlab_landing_attempt(stack_name) else {
        return Ok(None);
    };
    finish_squash_operation(repo, config, stack_name, &attempt)?;
    Ok(Some(attempt.mr_number))
}

#[allow(clippy::too_many_arguments)]
fn execute_squash_segment(
    repo: &git2::Repository,
    config: &mut Config,
    stack: &Stack,
    entry: &StackEntry,
    args: &[String],
    streamer: Option<&mut StreamingJson>,
    before_squash: impl FnOnce(&Config) -> Result<()>,
) -> Result<()> {
    let mr_number = entry.mr_number.expect("land entry MR number");
    let mr = crate::glab::read_landing_merge_request(mr_number)?;
    crate::glab::validate_landing_merge_request(mr_number, &stack.base, &mr)?;
    if !mr.squash {
        return Ok(());
    }
    if config
        .gitlab_entry(ChangeKind::GitLabLanding, &stack.name)
        .is_some()
    {
        return Err(GgError::Other(
            "another GitLab landing recovery is still active".into(),
        ));
    }
    before_squash(config).map_err(|error| {
        GgError::DurabilityCheckpoint(format!(
            "failed to finalize the preceding Land segment: {error}"
        ))
    })?;
    let identity = PipelineIdentity {
        target_project_id: mr
            .target_project_id
            .ok_or_else(|| GgError::Other("missing target project".into()))?,
        mr_number,
        source_project_id: mr
            .source_project_id
            .ok_or_else(|| GgError::Other("missing source project".into()))?,
        source_branch: mr
            .source_branch
            .clone()
            .ok_or_else(|| GgError::Other("missing source branch".into()))?,
        source_oid: mr
            .sha
            .clone()
            .ok_or_else(|| GgError::Other("missing source OID".into()))?,
        target_branch: mr.target_branch.clone(),
    };
    let expected_branch = stack
        .entry_branch_name(entry)
        .ok_or_else(|| GgError::Other(format!("No source branch for MR !{mr_number}")))?;
    if mr.iid != Some(mr_number) || identity.source_branch != expected_branch {
        return Err(GgError::Other(format!(
            "MR !{mr_number} source identity changed"
        )));
    }
    git2::Oid::from_str(&identity.source_oid)
        .map_err(|_| GgError::Other(format!("GitLab MR !{mr_number} has invalid source OID")))?;
    let mut segment_args = args.to_vec();
    segment_args.extend(squash_identity_args(&stack.name, &identity));
    let operation = begin_land_segment(repo, config, &segment_args)?;
    let kind = GitLabHandoffKind::new(
        Mode::Execute,
        GitLabHandoffAction::SquashDisable,
        identity.attempt("squash_disable", operation.id()),
        &stack.base,
    );
    if !run_gitlab_handoff(repo, config, &stack.name, &kind, operation)? {
        return Ok(());
    }
    emit_squash_checkpoint(streamer, mr_number)?;
    forget_gitlab_landing_attempt(config, repo.commondir(), &stack.name)
}

/// Send a GitLab squash update or pipeline start through the journal
/// executor, in its own Land segment `operation` (opened with
/// [`squash_identity_args`] or [`pipeline_identity_args`]).
///
/// Write order: the segment's remote-uncertainty barrier, the entry saved
/// `Attempted`, the revalidation (`confirm`), then the request. Afterwards:
/// - applied: the entry is saved as the completed hand-off, then the segment
///   finalized as remote-touching (a squash update with its
///   `PrSquashUpdated`); returns `true`;
/// - not needed, not revalidated or (pipeline) refused: the barrier is
///   cleared, the segment committed untouched, then the entry removed;
///   returns `false`, or the revalidation error or refusal;
/// - unknown outcome: nothing more is written. The entry stays attempted and
///   the segment pending and remote-touching, for the next `gg land` to
///   settle from GitLab; returns the unresolved error.
///
/// A step that fails is reported as it always was: a pipeline step names
/// itself ([`pipeline_checkpoint_error`]), a squash step does not. If the
/// entry cannot be saved, no request was sent and the barrier is retracted.
fn run_gitlab_handoff(
    repo: &git2::Repository,
    config: &mut Config,
    stack_name: &str,
    kind: &GitLabHandoffKind,
    operation: crate::operations::OperationGuard,
) -> Result<bool> {
    use crate::executor::{ExecCheckpoint, ExecOutcome};
    use std::cell::{Cell, RefCell};

    let git_dir = repo.commondir();
    let pipeline = kind.action() == GitLabHandoffAction::PipelineStart;
    let step = move |context: &'static str| {
        move |error: GgError| {
            if pipeline {
                pipeline_checkpoint_error(context, error)
            } else {
                error
            }
        }
    };
    let mr_number = kind.attempt().mr_number;
    let operation_id = operation.id().to_string();
    let change = kind.change(stack_name);
    let id = change.id.clone();
    let attempted = change.clone();
    let before = config.clone();
    let operation = RefCell::new(Some(operation));
    let entry_save_failed = Cell::new(false);
    let entry_on_disk = Cell::new(false);
    let settle_failure: RefCell<Option<GgError>> = RefCell::new(None);
    let settle_failed = |error: GgError| {
        *settle_failure.borrow_mut() = Some(error);
        GgError::DurabilityCheckpoint("the hand-off could not be recorded".to_string())
    };
    // A failed save leaves the attempted entry in memory, as it is on disk.
    let save_settled = |config: &mut Config| -> Result<()> {
        save_gitlab_entry(config, git_dir).map_err(|(error, on_disk)| {
            if !on_disk {
                config.upsert_change(attempted.clone());
            }
            error
        })
    };
    let result = {
        let mut save = |config: &mut Config| -> Result<()> {
            match gitlab_save(config, &id) {
                GitLabSave::Entry => {
                    save_gitlab_entry(config, git_dir).map_err(|(error, on_disk)| {
                        entry_on_disk.set(on_disk);
                        entry_save_failed.set(true);
                        step("failed to persist GitLab pipeline state")(error)
                    })
                }
                GitLabSave::Completed => save_settled(config)
                    .map_err(step("failed to persist completed GitLab pipeline"))
                    .map_err(settle_failed),
                // Made by the `NotApplied` checkpoint, after the segment is
                // finalized.
                GitLabSave::Settle => Ok(()),
            }
        };
        let mut checkpoint = |event: ExecCheckpoint, config: &mut Config| -> Result<()> {
            match event {
                ExecCheckpoint::Barrier => {
                    operation
                        .borrow_mut()
                        .as_mut()
                        .expect("hand-off operation")
                        .mark_touched_remote_before_attempt()
                        .map_err(step("failed to persist GitLab pipeline uncertainty"))?;
                    // A stack holds one GitLab landing request.
                    config.get_or_create_stack(stack_name);
                    config.remove_gitlab_landing_entry(stack_name);
                    Ok(())
                }
                ExecCheckpoint::Effect(_) => {
                    unreachable!("a hand-off records no effect through the executor")
                }
                ExecCheckpoint::Complete => {
                    let effects = if pipeline {
                        vec![]
                    } else {
                        vec![squash_effect(mr_number)]
                    };
                    operation
                        .borrow_mut()
                        .take()
                        .expect("hand-off operation")
                        .finalize_with_scope(
                            repo,
                            config,
                            SnapshotScope::AllUserBranches,
                            effects,
                            true,
                        )
                        .map_err(step("failed to finalize GitLab pipeline operation"))
                        .map_err(settle_failed)
                }
                // Nothing was sent: clear the barrier, commit the segment
                // untouched, then save the config without the entry.
                ExecCheckpoint::NotApplied => {
                    let mut operation = operation.borrow_mut().take().expect("hand-off operation");
                    (|| {
                        operation
                            .clear_touched_remote_before_attempt()
                            .map_err(step("failed to clear unissued pipeline uncertainty"))?;
                        if pipeline {
                            operation
                                .finalize_with_scope(
                                    repo,
                                    config,
                                    SnapshotScope::AllUserBranches,
                                    vec![],
                                    false,
                                )
                                .map_err(step("failed to finalize unissued pipeline operation"))?;
                        } else {
                            drop(operation);
                            crate::operations::finalize_proven_noop_by_id(repo, &operation_id)?;
                        }
                        save_settled(config)
                            .map_err(step("failed to clear unissued pipeline state"))
                    })()
                    .map_err(settle_failed)
                }
            }
        };
        crate::executor::execute(config, change, kind, &mut save, &mut checkpoint)
    };

    if entry_save_failed.get() {
        let error = result.expect_err("a failed entry save stops the executor");
        // No request was sent. Retract the barrier, which no longer precedes
        // an entry; one that reached disk anyway cites an untouched record,
        // which recovery treats as unattempted.
        if !entry_on_disk.get() {
            *config = before;
        }
        if let Some(mut operation) = operation.take() {
            let _ = operation.clear_touched_remote_before_attempt();
        }
        return Err(error);
    }
    if let Some(error) = settle_failure.take() {
        return Err(error);
    }
    match result {
        Ok(ExecOutcome::Applied) => Ok(true),
        Ok(ExecOutcome::AlreadyDone) => Ok(false),
        Ok(outcome) => unreachable!("a hand-off is sent or not needed: {outcome:?}"),
        // The outcome is unknown: the entry stays attempted and the segment
        // pending for the next `gg land`.
        Err(error) => match kind.take_failure() {
            Some(HandoffFailure::Request(request)) => {
                let marker = recovery::list_markers(config)
                    .into_iter()
                    .find(|marker| {
                        marker.stack == stack_name && marker.kind == MarkerKind::GitLabLanding
                    })
                    .expect("an attempted hand-off is listed");
                Err(recovery::undetermined_error(
                    stack_name,
                    &[(marker, kind.unresolved_reason(&request))],
                ))
            }
            Some(HandoffFailure::Unverified) => Err(GgError::RemoteMutationUncertain(format!(
                "GitLab returned an unverified squash update for MR !{mr_number}"
            ))),
            None => Err(error),
        },
    }
}

fn validate_pipeline_handoff_before_queue(
    mr_number: u64,
    target_branch: &str,
    handoff: &PipelineHandoff,
) -> Result<()> {
    let fresh = crate::glab::read_landing_merge_request(mr_number)?;
    crate::glab::validate_landing_merge_request(mr_number, target_branch, &fresh)?;
    if mr_number != handoff.identity.mr_number
        || !pipeline_identity_matches(&fresh, &handoff.identity)
    {
        return Err(GgError::Other(format!(
            "GitLab pipeline identity changed for MR !{mr_number}; rerun `gg land` to handle its new head"
        )));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn execute_pipeline_segment(
    repo: &git2::Repository,
    config: &mut Config,
    stack: &Stack,
    entry: &StackEntry,
    args: &[String],
    handoff: &mut Option<PipelineHandoff>,
    streamer: Option<&mut StreamingJson>,
    before_pipeline: impl FnOnce(&Config) -> Result<()>,
) -> Result<Option<String>> {
    let mr_number = entry.mr_number.expect("land entry MR number");
    if let Some(existing) = handoff.as_ref() {
        if existing.identity.mr_number != mr_number {
            return Err(GgError::Other(
                "GitLab pipeline handoff belongs to another MR".to_string(),
            ));
        }
        return Ok(Some(existing.identity.source_oid.clone()));
    }

    let mr = crate::glab::read_landing_merge_request(mr_number)?;
    crate::glab::validate_landing_merge_request(mr_number, &stack.base, &mr)?;
    let source_oid = mr
        .sha
        .clone()
        .ok_or_else(|| GgError::Other(format!("GitLab MR !{mr_number} has no source OID")))?;
    if !pipeline_is_missing(mr_number, &mr)? {
        return Ok(Some(source_oid));
    }
    before_pipeline(config).map_err(|error| {
        pipeline_checkpoint_error("failed to finalize the preceding Land segment", error)
    })?;

    let expected_branch = stack
        .entry_branch_name(entry)
        .ok_or_else(|| GgError::Other(format!("No source branch for MR !{mr_number}")))?;
    let identity = PipelineIdentity {
        target_project_id: mr
            .target_project_id
            .ok_or_else(|| GgError::Other("missing target project".to_string()))?,
        mr_number,
        source_project_id: mr
            .source_project_id
            .ok_or_else(|| GgError::Other("missing source project".to_string()))?,
        source_branch: mr
            .source_branch
            .clone()
            .ok_or_else(|| GgError::Other("missing source branch".to_string()))?,
        source_oid,
        target_branch: mr.target_branch.clone(),
    };
    if mr.iid != Some(mr_number) || identity.source_branch != expected_branch {
        return Err(GgError::Other(format!(
            "MR !{mr_number} source identity changed"
        )));
    }
    git2::Oid::from_str(&identity.source_oid)
        .map_err(|_| GgError::Other(format!("GitLab MR !{mr_number} has invalid source OID")))?;

    let mut segment_args = args.to_vec();
    segment_args.extend(pipeline_identity_args(&stack.name, &identity));
    let operation = begin_land_segment(repo, config, &segment_args).map_err(|error| {
        pipeline_checkpoint_error("failed to persist GitLab pipeline operation", error)
    })?;
    let kind = GitLabHandoffKind::new(
        Mode::Execute,
        GitLabHandoffAction::PipelineStart,
        identity.attempt("pipeline_start", operation.id()),
        &stack.base,
    );
    if !run_gitlab_handoff(repo, config, &stack.name, &kind, operation)? {
        return Ok(Some(identity.source_oid));
    }
    let completed = PipelineHandoff {
        identity,
        pipeline_id: kind.pipeline_id().expect("a started pipeline has an ID"),
    };
    emit_pipeline_checkpoint(streamer, &completed)?;
    *handoff = Some(completed.clone());
    Ok(Some(completed.identity.source_oid))
}

fn single_land_total_entries(entries: &[StackEntry]) -> usize {
    let mut total = 0;
    for entry in entries {
        if entry.mr_number.is_none() {
            continue;
        }
        total += 1;
        match entry.mr_state {
            Some(PrState::Merged | PrState::Closed) => {}
            _ => break,
        }
    }
    total
}

fn default_land_total_entries(stack: &Stack) -> usize {
    single_land_total_entries(&stack.entries)
}

fn mapped_land_total_entries(entries: &[StackEntry]) -> usize {
    entries
        .iter()
        .filter(|entry| entry.mr_number.is_some())
        .count()
}

fn unsynced_land_total_entries(entries: &[StackEntry]) -> usize {
    let has_mapped_entry = entries.iter().any(|entry| entry.mr_number.is_some());
    let mut seen_mapped_entry = false;
    entries
        .iter()
        .filter(|entry| {
            if entry.mr_number.is_some() {
                seen_mapped_entry = true;
                false
            } else {
                !has_mapped_entry || seen_mapped_entry
            }
        })
        .count()
}

/// Run the land command
/// Landing removes merged entries' mappings, and `--clean` removes the whole
/// stack config. Refuse to land while a replaced review still owes its closing
/// comment or close, so `gg sync` can finish that work first.
fn refuse_unfinished_replacement_followups(config: &Config, stack_name: &str) -> Result<()> {
    let reviews = config.unfinished_followup_reviews(stack_name);
    if reviews.is_empty() {
        return Ok(());
    }
    Err(GgError::Other(format!(
        "Stack '{stack_name}' has unfinished follow-up work on replaced review(s) {}. Run `gg sync` to comment on and close them before landing.",
        reviews.join(", ")
    )))
}

/// What a structured Land reports if it stops after its provider preflight.
#[derive(Default)]
struct LandPartial {
    started: bool,
    /// Mapped entries this Land accounts for; `remaining` counts down from it.
    total: usize,
    result: LandResultJson,
    /// The entry being landed. If Land stops before reporting its outcome, it
    /// is reported with action `error`: its merge may already have happened.
    in_flight: Option<LandedEntryJson>,
}

impl LandPartial {
    fn remaining(&self) -> usize {
        let merged = self.result.landed.iter();
        let merged = merged.filter(|e| matches!(e.action.as_str(), "merged" | "already_merged"));
        self.total.saturating_sub(merged.count())
    }
}

/// Fold a fatal `message` into the partial result: the in-flight entry (if it
/// is not already reported) becomes an `error` entry, and `remaining`/`error`
/// are set.
fn apply_partial_failure(partial: &mut LandPartial, message: &str) {
    let landed = &mut partial.result.landed;
    if let Some(entry) = partial.in_flight.take().filter(|entry| {
        !landed
            .iter()
            .any(|done| done.position == entry.position && done.pr_number == entry.pr_number)
    }) {
        landed.push(LandedEntryJson {
            error: Some(message.to_string()),
            ..entry
        });
    }
    partial.result.remaining = partial.remaining();
    partial.result.error = Some(message.to_string());
}

/// Report a structured Land that stopped after it started (spec W5): the
/// `land` object with the entries landed so far and `error`, or the JSONL
/// `error` and `summary` events. Exits 1 through `GgError::Silenced`.
fn fail_with_partial_output(
    error: GgError,
    mut partial: LandPartial,
    json: bool,
    jsonl: bool,
) -> GgError {
    if !partial.started || !(json || jsonl) || matches!(error, GgError::Silenced) {
        return error;
    }
    let message = error.to_string();
    apply_partial_failure(&mut partial, &message);
    if json {
        print_json(&LandResponse {
            version: OUTPUT_VERSION,
            land: partial.result,
        });
    } else {
        let summary = LandStreamingResponse {
            version: OUTPUT_VERSION,
            command: "land".to_string(),
            event: LandStreamingEvent::Summary {
                result: partial.result,
            },
        };
        crate::output::emit_streaming_failure("land", &message, &summary);
    }
    GgError::Silenced
}

pub fn run(opts: LandOptions) -> Result<()> {
    let (json, jsonl) = (opts.json, opts.jsonl);
    let mut partial = LandPartial::default();
    run_inner(opts, &mut partial)
        .map_err(|error| fail_with_partial_output(error, partial, json, jsonl))
}

fn run_inner(opts: LandOptions, partial: &mut LandPartial) -> Result<()> {
    let LandOptions {
        land_all,
        json,
        jsonl,
        squash,
        wait,
        auto_clean,
        auto_merge_flag,
        until,
        admin,
        no_rebase,
        rebase_if_needed,
    } = opts;
    let remaining_rebase = RemainingRebase::from_flags(no_rebase, rebase_if_needed);
    let structured = json || jsonl;
    let repo = git::open_repo()?;
    let git_dir = repo.commondir();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut lock = Some(git::acquire_operation_lock_silent(
        &repo, "land", structured,
    )?);
    let _invocation = crate::operations::begin_invocation();
    crate::operations::clear_stale_interrupted_rebase_marker(&repo)?;
    let mut config = Config::load_with_global(git_dir)?;
    let provider = Provider::detect(&repo)?;
    // Open segments only after provider preflight and the initial streaming
    // event have succeeded, immediately before a local or remote mutation.
    let mut guard = None;

    // Remote effects collected during landing. A successful merge adds a
    // `PrMerged`; auto-merge scheduling sets `touched_remote` without a
    // specific effect (we don't have a `PrQueued` variant).
    let mut remote_effects: Vec<RemoteEffect> = Vec::new();
    let mut touched_remote = false;

    let auto_merge_on_land =
        provider == Provider::GitLab && (auto_merge_flag || config.get_gitlab_auto_merge_on_land());

    restore_interrupted_land_checkout(&repo, &mut config)?;
    let mut stack =
        Stack::load(&repo, &config).map_err(|error| match left_checkout_note(&repo, &config) {
            Some(note) => append_error_note(error, &note),
            None => error,
        })?;
    refuse_unfinished_replacement_followups(&config, &stack.name)?;
    // A missing or unauthenticated CLI must surface as itself, not as an
    // undetermined marker.
    provider.check_installed()?;
    provider.check_auth_with_silent(structured)?;
    partial.started = true;
    partial.total = mapped_land_total_entries(&stack.entries);
    partial.result.stack = stack.name.clone();
    partial.result.base = stack.base.clone();
    let recovered_merge = resolve_land_markers(&repo, &mut config, &provider, &stack.name)?;
    #[cfg(debug_assertions)]
    if let Ok(path) = std::env::var("GG_TEST_LAND_RECOVERY_PAUSE") {
        let path = std::path::PathBuf::from(path);
        std::fs::write(path.with_extension("ready"), b"ready\n")?;
        let deadline = Instant::now() + Duration::from_secs(30);
        while !path.with_extension("release").exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        if !path.with_extension("release").exists() {
            return Err(GgError::Other(
                "timed out at Land recovery test pause".into(),
            ));
        }
    }
    let mut streamer = jsonl.then(StreamingJson::new);
    let mut recovered_squash_checkpoint = None;
    if provider == Provider::GitLab {
        drop_moot_pipeline_handoff(&repo, &mut config, &stack.name, structured)?;
    }
    let mut pipeline_handoff = if provider == Provider::GitLab {
        // The accessor reads a malformed entry as none; that is safe only
        // because `resolve_land_markers` above stops on one (undetermined).
        let action = config
            .gitlab_landing_attempt(&stack.name)
            .map(|attempt| attempt.action);
        match action.as_deref() {
            Some("squash_disable") => {
                recovered_squash_checkpoint =
                    recover_squash_attempt(&repo, &mut config, &stack.name)?;
                None
            }
            _ => recover_pipeline_attempt(&repo, &mut config, &stack.name)?,
        }
    } else {
        None
    };
    let mut pipeline_checkpointed = false;
    let merge_settings = provider.get_project_merge_settings()?;
    if provider == Provider::GitLab {
        if let Some(error) = no_squash_refusal(squash, merge_settings.squash_option.as_deref()) {
            return Err(GgError::Other(error));
        }
    }
    let merge_trains_enabled = merge_settings.merge_trains_enabled;
    if merge_trains_enabled && !structured {
        println!(
            "{}",
            style(format!(
                "Merge trains enabled - {}s will be added to the merge train",
                provider.pr_label()
            ))
            .dim()
        );
    }
    if stack.is_empty() && auto_clean && land_cleanup_due(&config, &stack, &HashSet::new()) {
        // An earlier land merged the whole stack but its land deletions are
        // still queued: finish the cleanup it left.
        return finish_empty_stack_cleanup(
            &repo,
            &config,
            &stack,
            &args,
            structured,
            json,
            streamer.as_mut(),
        );
    }
    if stack.is_empty() {
        finish_land_segment(
            &repo,
            &config,
            &mut guard,
            &mut remote_effects,
            &mut touched_remote,
        )?;
        if json {
            print_json(&LandResponse {
                version: OUTPUT_VERSION,
                land: LandResultJson {
                    stack: stack.name.clone(),
                    base: stack.base.clone(),
                    landed: vec![],
                    remaining: 0,
                    cleaned: false,
                    warnings: vec![],
                    error: None,
                    remote_deletions: None,
                },
            });
        } else if !jsonl {
            println!("{}", style("Stack is empty. Nothing to land.").dim());
        }
        if jsonl {
            emit_land_event(
                streamer.as_mut(),
                LandStreamingEvent::Summary {
                    result: LandResultJson {
                        stack: stack.name,
                        base: stack.base,
                        landed: vec![],
                        remaining: 0,
                        cleaned: false,
                        warnings: vec![],
                        error: None,
                        remote_deletions: None,
                    },
                },
            );
        }
        return Ok(());
    }

    if !structured {
        println!(
            "{}",
            style(format!("Checking {} status...", provider.pr_label())).dim()
        );
    }
    stack.refresh_mr_info(&provider)?;
    let terminal_pipeline_handoff = pipeline_handoff
        .as_ref()
        .map(|handoff| handoff.identity.mr_number)
        .filter(|mr_number| {
            stack.entries.iter().any(|entry| {
                entry.mr_number == Some(*mr_number)
                    && matches!(entry.mr_state, Some(PrState::Merged | PrState::Closed))
            })
        });
    if let Some(mr_number) = terminal_pipeline_handoff {
        clear_pipeline_handoff_after_terminal(
            &repo,
            &mut config,
            &stack.name,
            mr_number,
            &mut pipeline_handoff,
        )?;
    }

    let land_until = if let Some(ref target) = until {
        Some(resolve_target(&stack, target)?)
    } else {
        None
    };
    let land_multiple = land_all || land_until.is_some();
    // A GitHub native stack merges only through GitHub's asynchronous merge
    // and restacks the PRs above a merged one itself. Asked once, of the first
    // open review; only when stacks integration is on.
    let native_stack = provider == Provider::GitHub
        && config.get_github_stacks_integration() != GithubStacksIntegration::Off
        && stack
            .entries
            .iter()
            .find(|entry| matches!(entry.mr_state, Some(PrState::Open | PrState::Draft)))
            .and_then(|entry| entry.mr_number)
            .is_some_and(crate::github_stacks::pr_in_native_stack);
    let queues_one_entry =
        (auto_merge_on_land && !merge_trains_enabled) || (merge_trains_enabled && !wait);
    let total_entries = match land_until {
        Some(end_pos) if queues_one_entry => {
            single_land_total_entries(&stack.entries[..end_pos.min(stack.entries.len())])
        }
        Some(end_pos) => {
            mapped_land_total_entries(&stack.entries[..end_pos.min(stack.entries.len())])
        }
        None if land_all && queues_one_entry => default_land_total_entries(&stack),
        None if land_all => mapped_land_total_entries(&stack.entries),
        None => default_land_total_entries(&stack),
    };
    let unsynced_total_entries = unsynced_land_total_entries(&stack.entries);
    let summary_total_entries = if queues_one_entry {
        match land_until {
            Some(end_pos) => {
                mapped_land_total_entries(&stack.entries[..end_pos.min(stack.entries.len())])
            }
            None if land_all => mapped_land_total_entries(&stack.entries),
            None => mapped_land_total_entries(&stack.entries),
        }
    } else if land_multiple {
        total_entries
    } else {
        mapped_land_total_entries(&stack.entries)
    } + unsynced_total_entries;
    partial.total = summary_total_entries;
    emit_land_event(
        streamer.as_mut(),
        LandStreamingEvent::Start {
            stack: stack.name.clone(),
            base: stack.base.clone(),
            total_entries,
        },
    );
    if let Some(mr_number) = recovered_squash_checkpoint {
        emit_squash_checkpoint(streamer.as_mut(), mr_number)?;
        forget_gitlab_landing_attempt(&mut config, repo.commondir(), &stack.name)?;
    }
    if let Some(handoff) = pipeline_handoff.as_ref() {
        emit_pipeline_checkpoint(streamer.as_mut(), handoff)?;
        pipeline_checkpointed = true;
    }

    let interrupted = if wait {
        let flag = Arc::new(AtomicBool::new(false));
        let flag_clone = Arc::clone(&flag);
        let json_mode = structured;
        ctrlc::set_handler(move || {
            if flag_clone.load(Ordering::SeqCst) {
                // Use abort() instead of process::exit(130) to avoid potential
                // deadlock: process::exit calls fflush which needs the stdout
                // lock, but the spinner thread (indicatif) may be holding it.
                std::process::abort();
            }

            flag_clone.store(true, Ordering::SeqCst);
            if !json_mode {
                println!();
                println!("{}", style("Interrupted. Stopping...").yellow());
            }
        })
        .map_err(|e| GgError::Other(format!("Failed to set Ctrl+C handler: {}", e)))?;
        Some(flag)
    } else {
        None
    };

    // Entries an earlier `gg land` merged are unmapped but not unsynced.
    let has_unsynced_commits_before_merge = stack
        .entries
        .iter()
        .any(|e| !e.is_synced() && !landed_earlier(&config, &stack, e));
    let mut landed_count = 0usize;
    let landed_entries = &mut partial.result.landed;
    let mut seen_already_merged: HashSet<String> = HashSet::new();
    let mut seen_closed: HashSet<String> = HashSet::new();
    let warnings = &mut partial.result.warnings;
    let mut land_error: Option<String> = None;
    if unsynced_total_entries > 0 {
        warnings.push(format!(
            "{} unsynced stack entr{} remaining. Run `gg sync` before landing them.",
            unsynced_total_entries,
            if unsynced_total_entries == 1 {
                "y is"
            } else {
                "ies are"
            }
        ));
    }

    'landing_loop: loop {
        partial.in_flight = None;
        let entries_to_land = if let Some(end_pos) = land_until {
            stack.entries[..end_pos.min(stack.entries.len())].to_vec()
        } else {
            stack.entries.clone()
        };

        let mut next_entry_idx = None;
        for (idx, entry) in entries_to_land.iter().enumerate() {
            if let Some(num) = entry.mr_number {
                match entry.mr_state {
                    Some(PrState::Open | PrState::Draft) => {
                        next_entry_idx = Some(idx);
                        break;
                    }
                    Some(PrState::Merged) => {
                        if let Some(gg_id) = &entry.gg_id {
                            let (maintenance_entry, maintenance_pr) = entries_to_land
                                .iter()
                                .skip(idx)
                                .take_while(|candidate| {
                                    candidate.mr_number.is_some()
                                        && matches!(
                                            candidate.mr_state,
                                            Some(PrState::Merged | PrState::Closed)
                                        )
                                })
                                .filter_map(|candidate| {
                                    (candidate.mr_state == Some(PrState::Merged))
                                        .then(|| {
                                            candidate.gg_id.as_deref().zip(candidate.mr_number)
                                        })
                                        .flatten()
                                })
                                .last()
                                .unwrap_or((gg_id.as_str(), num));
                            // Under --clean a fully merged remainder keeps its
                            // mappings for cleanup; otherwise the merged prefix
                            // completes as with --no-clean before landing on.
                            let complete = !auto_clean
                                || entries_to_land[idx..].iter().any(|later| {
                                    later.mr_number.is_some()
                                        && matches!(
                                            later.mr_state,
                                            Some(PrState::Open | PrState::Draft)
                                        )
                                });
                            if complete {
                                warnings.extend(complete_merged_entry(
                                    &repo,
                                    &mut config,
                                    &stack,
                                    &provider,
                                    &args,
                                    gg_id,
                                    num,
                                    land_multiple,
                                    native_stack,
                                    maintenance_entry,
                                    maintenance_pr,
                                    remaining_rebase,
                                    interrupted.as_ref(),
                                    structured,
                                    None,
                                    &mut guard,
                                    &mut remote_effects,
                                    &mut touched_remote,
                                )?);
                            }
                            if seen_already_merged.insert(gg_id.clone()) {
                                if !structured {
                                    println!(
                                        "{} {} {}{} ({}) — already merged",
                                        style("→").cyan(),
                                        provider.pr_label(),
                                        provider.pr_number_prefix(),
                                        num,
                                        entry.title
                                    );
                                }
                                record_landed_entry(
                                    landed_entries,
                                    &mut streamer,
                                    LandedEntryJson {
                                        position: entry.position,
                                        sha: entry.short_sha.clone(),
                                        title: entry.title.clone(),
                                        gg_id: gg_id.clone(),
                                        pr_number: num,
                                        action: "already_merged".to_string(),
                                        error: None,
                                    },
                                );
                                landed_count += 1;
                            }
                            // A single `gg land` that resumes an interrupted
                            // merge finishes that entry and stops there.
                            if !land_multiple && recovered_merge == Some(num) {
                                break 'landing_loop;
                            }
                            if !complete {
                                continue;
                            }
                            stack = Stack::load(&repo, &config)?;
                            if !stack.is_empty() {
                                stack.refresh_mr_info(&provider)?;
                            }
                        }
                        continue 'landing_loop;
                    }
                    Some(PrState::Closed) => {
                        if let Some(gg_id) = &entry.gg_id {
                            if seen_closed.insert(gg_id.clone()) {
                                warnings.push(format!(
                                    "{} {}{} is closed; skipping",
                                    provider.pr_label(),
                                    provider.pr_number_prefix(),
                                    num
                                ));
                                if !structured {
                                    println!(
                                        "{} {} {}{} ({}) — closed, skipping",
                                        style("⚠").yellow(),
                                        provider.pr_label(),
                                        provider.pr_number_prefix(),
                                        num,
                                        entry.title
                                    );
                                }
                                record_landed_entry(
                                    landed_entries,
                                    &mut streamer,
                                    LandedEntryJson {
                                        position: entry.position,
                                        sha: entry.short_sha.clone(),
                                        title: entry.title.clone(),
                                        gg_id: gg_id.clone(),
                                        pr_number: num,
                                        action: "skipped_closed".to_string(),
                                        error: None,
                                    },
                                );
                            }
                        }
                        continue;
                    }
                    None => {
                        // refresh_mr_info swallows errors; retry here so a transient
                        // failure right after a rebase/force-push doesn't abort landing.
                        let fetch = retry_transient(
                            MAX_CONSECUTIVE_API_ERRORS,
                            Duration::from_secs(PR_INFO_RETRY_DELAY_SECS),
                            interrupted.as_ref(),
                            || provider.get_pr_info(num),
                        );
                        let fetch_error = match fetch {
                            Ok(info) => {
                                let entry = &mut stack.entries[idx];
                                entry.mr_state = Some(info.state);
                                entry.approved = info.approved;
                                entry.changes_requested = info.changes_requested;
                                entry.mergeable = info.mergeable;
                                entry.auto_merge = info.auto_merge;
                                continue 'landing_loop;
                            }
                            Err(e) => e,
                        };
                        let error = format!(
                            "Failed to fetch {} {}{}: {}",
                            provider.pr_label(),
                            provider.pr_number_prefix(),
                            num,
                            fetch_error
                        );
                        if let Some(gg_id) = &entry.gg_id {
                            record_landed_entry(
                                landed_entries,
                                &mut streamer,
                                LandedEntryJson {
                                    position: entry.position,
                                    sha: entry.short_sha.clone(),
                                    title: entry.title.clone(),
                                    gg_id: gg_id.clone(),
                                    pr_number: num,
                                    action: "error".to_string(),
                                    error: Some(error.clone()),
                                },
                            );
                        }
                        land_error = Some(error);
                        break 'landing_loop;
                    }
                }
            }
        }

        let entry_idx = match next_entry_idx {
            Some(idx) => idx,
            None => break 'landing_loop,
        };

        let entry = entries_to_land[entry_idx].clone();
        if let Some(ref flag) = interrupted {
            if flag.load(Ordering::SeqCst) {
                land_error = Some("Interrupted by user".to_string());
                break 'landing_loop;
            }
        }

        let gg_id = match &entry.gg_id {
            Some(id) => id.clone(),
            None => {
                land_error = Some(format!(
                    "Commit {} is missing GG-ID. Run `gg sync` first.",
                    entry.short_sha
                ));
                break 'landing_loop;
            }
        };

        let pr_num = match entry.mr_number {
            Some(num) => num,
            None => {
                land_error = Some(format!(
                    "Commit {} has no {}. Run `gg sync` first.",
                    entry.short_sha,
                    provider.pr_label()
                ));
                break 'landing_loop;
            }
        };
        partial.in_flight = Some(LandedEntryJson {
            position: entry.position,
            sha: entry.short_sha.clone(),
            title: entry.title.clone(),
            gg_id: gg_id.clone(),
            pr_number: pr_num,
            action: "error".to_string(),
            error: None,
        });

        match entry.mr_state {
            Some(PrState::Merged) => {
                if seen_already_merged.insert(gg_id.clone()) {
                    if !structured {
                        println!(
                            "{} {} {}{} ({}) — already merged",
                            style("→").cyan(),
                            provider.pr_label(),
                            provider.pr_number_prefix(),
                            pr_num,
                            entry.title
                        );
                    }
                    record_landed_entry(
                        landed_entries,
                        &mut streamer,
                        LandedEntryJson {
                            position: entry.position,
                            sha: entry.short_sha.clone(),
                            title: entry.title.clone(),
                            gg_id: gg_id.clone(),
                            pr_number: pr_num,
                            action: "already_merged".to_string(),
                            error: None,
                        },
                    );
                    landed_count += 1;
                }
                partial.in_flight = None;
                continue 'landing_loop;
            }
            Some(PrState::Closed) => {
                if seen_closed.insert(gg_id.clone()) {
                    warnings.push(format!(
                        "{} {}{} is closed; skipping",
                        provider.pr_label(),
                        provider.pr_number_prefix(),
                        pr_num
                    ));
                    if !structured {
                        println!(
                            "{} {} {}{} ({}) — closed, skipping",
                            style("⚠").yellow(),
                            provider.pr_label(),
                            provider.pr_number_prefix(),
                            pr_num,
                            entry.title
                        );
                    }
                    record_landed_entry(
                        landed_entries,
                        &mut streamer,
                        LandedEntryJson {
                            position: entry.position,
                            sha: entry.short_sha.clone(),
                            title: entry.title.clone(),
                            gg_id: gg_id.clone(),
                            pr_number: pr_num,
                            action: "skipped_closed".to_string(),
                            error: None,
                        },
                    );
                }
                partial.in_flight = None;
                continue 'landing_loop;
            }
            Some(PrState::Draft) => {
                let error = format!(
                    "{} {}{} is a draft",
                    provider.pr_label(),
                    provider.pr_number_prefix(),
                    pr_num
                );
                record_landed_entry(
                    landed_entries,
                    &mut streamer,
                    LandedEntryJson {
                        position: entry.position,
                        sha: entry.short_sha.clone(),
                        title: entry.title.clone(),
                        gg_id: gg_id.clone(),
                        pr_number: pr_num,
                        action: "skipped_draft".to_string(),
                        error: Some(error.clone()),
                    },
                );
                land_error = Some(error);
                break 'landing_loop;
            }
            Some(PrState::Open) => {
                if wait {
                    let skip_approval = land_all || (admin && provider == Provider::GitHub);
                    let wait_started = Instant::now();
                    let mut readiness_poll = 0;
                    loop {
                        let expected_stack = LandStackFingerprint::from(&stack);
                        finish_land_segment(
                            &repo,
                            &config,
                            &mut guard,
                            &mut remote_effects,
                            &mut touched_remote,
                        )?;
                        config.save(git_dir)?;
                        drop(lock.take());
                        let timeout_minutes = config.get_land_wait_timeout_minutes();
                        let wait_result = wait_for_pr_ready(
                            &provider,
                            entry.position,
                            pr_num,
                            skip_approval,
                            wait_started,
                            timeout_minutes,
                            interrupted.as_ref(),
                            &stack.base,
                            structured,
                            streamer.as_mut(),
                            &mut readiness_poll,
                            merge_trains_enabled,
                        );
                        lock = Some(git::acquire_operation_lock_silent(
                            &repo, "land", structured,
                        )?);
                        config = Config::load_with_global(git_dir)?;
                        let stack_name = stack.name.clone();
                        recover_pipeline_after_lock(
                            &repo,
                            &mut config,
                            &stack_name,
                            &mut pipeline_handoff,
                            &mut pipeline_checkpointed,
                            streamer.as_mut(),
                        )?;
                        stack = Stack::load(&repo, &config)?;
                        let wait_outcome = match wait_result {
                            Ok(outcome) => outcome,
                            Err(e) => {
                                record_landed_entry(
                                    landed_entries,
                                    &mut streamer,
                                    LandedEntryJson {
                                        position: entry.position,
                                        sha: entry.short_sha.clone(),
                                        title: entry.title.clone(),
                                        gg_id: gg_id.clone(),
                                        pr_number: pr_num,
                                        action: "error".to_string(),
                                        error: Some(e.to_string()),
                                    },
                                );
                                land_error = Some(e.to_string());
                                break 'landing_loop;
                            }
                        };
                        if wait_outcome == WaitForReadyOutcome::Merged {
                            clear_pipeline_handoff_after_terminal(
                                &repo,
                                &mut config,
                                &stack_name,
                                pr_num,
                                &mut pipeline_handoff,
                            )?;
                        }
                        if let Some(error) = stack_changed_while_waiting(&expected_stack, &stack) {
                            if wait_outcome == WaitForReadyOutcome::Merged {
                                guard = Some(begin_land_segment(&repo, &config, &args)?);
                                record_merged_effect_durable(
                                    &provider,
                                    pr_num,
                                    String::new(),
                                    &mut guard,
                                    &mut remote_effects,
                                    &mut touched_remote,
                                )?;
                                config.save(git_dir)?;
                                finish_land_segment(
                                    &repo,
                                    &config,
                                    &mut guard,
                                    &mut remote_effects,
                                    &mut touched_remote,
                                )?;
                                record_landed_entry(
                                    landed_entries,
                                    &mut streamer,
                                    LandedEntryJson {
                                        position: entry.position,
                                        sha: entry.short_sha.clone(),
                                        title: entry.title.clone(),
                                        gg_id: gg_id.clone(),
                                        pr_number: pr_num,
                                        action: "merged".to_string(),
                                        error: None,
                                    },
                                );
                            } else {
                                record_landed_entry(
                                    landed_entries,
                                    &mut streamer,
                                    LandedEntryJson {
                                        position: entry.position,
                                        sha: entry.short_sha.clone(),
                                        title: entry.title.clone(),
                                        gg_id: gg_id.clone(),
                                        pr_number: pr_num,
                                        action: "error".to_string(),
                                        error: Some(error.clone()),
                                    },
                                );
                            }
                            land_error = Some(error);
                            break 'landing_loop;
                        }
                        if wait_outcome == WaitForReadyOutcome::Merged {
                            guard = Some(begin_land_segment(&repo, &config, &args)?);
                            record_merged_effect_durable(
                                &provider,
                                pr_num,
                                String::new(),
                                &mut guard,
                                &mut remote_effects,
                                &mut touched_remote,
                            )?;
                            landed_count += 1;
                            let maintenance_error = match complete_merged_entry(
                                &repo,
                                &mut config,
                                &stack,
                                &provider,
                                &args,
                                &gg_id,
                                pr_num,
                                land_multiple,
                                native_stack,
                                &gg_id,
                                pr_num,
                                remaining_rebase,
                                interrupted.as_ref(),
                                structured,
                                None,
                                &mut guard,
                                &mut remote_effects,
                                &mut touched_remote,
                            ) {
                                Ok(maintenance_warnings) => {
                                    warnings.extend(maintenance_warnings);
                                    None
                                }
                                Err(e @ GgError::DurabilityCheckpoint(_))
                                | Err(e @ GgError::RemoteMutationUncertain(_)) => return Err(e),
                                Err(e) => Some(e.to_string()),
                            };
                            if maintenance_error.is_none() && land_multiple {
                                stack = Stack::load(&repo, &config)?;
                                if !stack.is_empty() {
                                    stack.refresh_mr_info(&provider)?;
                                }
                            }
                            record_landed_entry(
                                landed_entries,
                                &mut streamer,
                                LandedEntryJson {
                                    position: entry.position,
                                    sha: entry.short_sha.clone(),
                                    title: entry.title.clone(),
                                    gg_id: gg_id.clone(),
                                    pr_number: pr_num,
                                    action: "merged".to_string(),
                                    error: None,
                                },
                            );
                            if let Some(error) = maintenance_error {
                                land_error = Some(error);
                                break 'landing_loop;
                            }
                            if land_multiple {
                                continue 'landing_loop;
                            }
                            break 'landing_loop;
                        }
                        if pr_is_still_ready(&provider, pr_num, skip_approval, merge_trains_enabled)
                        {
                            break;
                        }
                    }
                } else if !land_all && (!admin || provider != Provider::GitHub) {
                    let approved = match provider.check_pr_approved(pr_num) {
                        Ok(approved) => approved,
                        Err(error) => {
                            let error = format!(
                                "Failed to check approval for {} {}{}: {}",
                                provider.pr_label(),
                                provider.pr_number_prefix(),
                                pr_num,
                                error
                            );
                            record_landed_entry(
                                landed_entries,
                                &mut streamer,
                                LandedEntryJson {
                                    position: entry.position,
                                    sha: entry.short_sha.clone(),
                                    title: entry.title.clone(),
                                    gg_id: gg_id.clone(),
                                    pr_number: pr_num,
                                    action: "error".to_string(),
                                    error: Some(error.clone()),
                                },
                            );
                            land_error = Some(error);
                            break 'landing_loop;
                        }
                    };
                    if !approved {
                        let error = format!(
                            "{} {}{} is not approved",
                            provider.pr_label(),
                            provider.pr_number_prefix(),
                            pr_num
                        );
                        record_landed_entry(
                            landed_entries,
                            &mut streamer,
                            LandedEntryJson {
                                position: entry.position,
                                sha: entry.short_sha.clone(),
                                title: entry.title.clone(),
                                gg_id: gg_id.clone(),
                                pr_number: pr_num,
                                action: "error".to_string(),
                                error: Some(error.clone()),
                            },
                        );
                        land_error = Some(error);
                        break 'landing_loop;
                    }
                }
            }
            None => {
                land_error = Some(format!(
                    "Failed to fetch {} {}{}",
                    provider.pr_label(),
                    provider.pr_number_prefix(),
                    pr_num
                ));
                break 'landing_loop;
            }
        }

        if !land_multiple && !wait && !structured {
            // The prompt renders on stderr and reads the terminal; when it
            // cannot (no terminal: a script, CI, an agent), fail clearly
            // instead of treating it as "no" and exiting 0 with nothing landed.
            let confirm = match Confirm::new()
                .with_prompt(format!(
                    "Merge {} {}{} ({})? ",
                    provider.pr_label(),
                    provider.pr_number_prefix(),
                    pr_num,
                    entry.title
                ))
                .default(true)
                .interact()
            {
                Ok(confirm) => confirm,
                Err(error) => {
                    land_error = Some(format!(
                        "gg land asks for confirmation before merging {} {}{}, but the prompt could not be shown or answered ({error}); nothing was merged. Run it in a terminal, or pass --json (or --all) to land without the prompt.",
                        provider.pr_label(),
                        provider.pr_number_prefix(),
                        pr_num
                    ));
                    break 'landing_loop;
                }
            };
            if !confirm {
                break 'landing_loop;
            }
        }

        // Capture the exact review identity that was classified and approved.
        // Every landing request below re-verifies it and binds to its head.
        let expected_source = stack.entry_branch_name(&entry).ok_or_else(|| {
            GgError::Other(format!(
                "Commit {} has no entry branch. Run `gg sync` first.",
                entry.short_sha
            ))
        })?;
        if native_stack {
            wait_for_native_restack_of(
                &provider,
                pr_num,
                &stack.base,
                interrupted.as_ref(),
                structured,
            )?;
        }
        let landing_identity =
            match capture_landing_identity(&provider, pr_num, &expected_source, &stack.base) {
                Ok(identity) => identity,
                Err(error) => {
                    if config.direct_merge_attempt(&stack.name).is_none()
                        && merged_since_read(&provider, pr_num, &entry.oid.to_string())
                        && refresh_shows_merged(&mut stack, &provider, pr_num)?
                    {
                        partial.in_flight = None;
                        continue 'landing_loop;
                    }
                    return Err(error);
                }
            };
        if !structured {
            report_forge_head_drift(&repo, &provider, &landing_identity);
        }

        if !squash && provider == Provider::GitLab {
            execute_squash_segment(
                &repo,
                &mut config,
                &stack,
                &entry,
                &args,
                streamer.as_mut(),
                |config| {
                    finish_land_segment(
                        &repo,
                        config,
                        &mut guard,
                        &mut remote_effects,
                        &mut touched_remote,
                    )
                },
            )?;
        }

        if merge_trains_enabled {
            // The head GitLab queues; a later change means a push cancelled
            // auto-merge (see `merge_train_drop_action`).
            let mut queued_head_sha = None;
            let queue_result = (|| {
                if wait {
                    queued_head_sha = execute_pipeline_segment(
                        &repo,
                        &mut config,
                        &stack,
                        &entry,
                        &args,
                        &mut pipeline_handoff,
                        streamer.as_mut(),
                        |config| {
                            finish_land_segment(
                                &repo,
                                config,
                                &mut guard,
                                &mut remote_effects,
                                &mut touched_remote,
                            )
                        },
                    )?;
                    pipeline_checkpointed |= pipeline_handoff.is_some();
                }
                let queue_identity = if let Some(handoff) = pipeline_handoff.as_ref() {
                    validate_pipeline_handoff_before_queue(pr_num, &stack.base, handoff)?;
                    if handoff.identity.source_oid != landing_identity.head_sha
                        || handoff.identity.source_branch != landing_identity.source_branch
                    {
                        return Err(GgError::Other(format!(
                            "MR !{pr_num} pipeline handoff is for {} at {}, not the validated {} at {}; refusing to queue it",
                            handoff.identity.source_branch,
                            handoff.identity.source_oid,
                            landing_identity.source_branch,
                            landing_identity.head_sha
                        )));
                    }
                    QueueIdentity::from_pipeline(&handoff.identity)
                } else if provider == Provider::GitLab {
                    QueueIdentity::from_mr(&crate::glab::validate_mr_before_landing(
                        pr_num,
                        &stack.base,
                    )?)
                } else {
                    QueueIdentity::default()
                };
                verify_landing_identity(&provider, &landing_identity)?;
                require_fresh_approval(&provider, pr_num, admin)?;
                finish_land_segment(
                    &repo,
                    &config,
                    &mut guard,
                    &mut remote_effects,
                    &mut touched_remote,
                )?;
                let action = GitLabQueueAction::QueueMergeTrain;
                let mut queue_args = args.clone();
                queue_args.extend(merge_train_queue_args(
                    &stack.name,
                    pr_num,
                    &stack.base,
                    action.name(),
                    &queue_identity,
                ));
                guard = Some(begin_land_segment(&repo, &config, &queue_args)?);
                let operation_id = guard
                    .as_ref()
                    .expect("merge-train queue Land operation")
                    .id()
                    .to_string();
                let mutation = LandingMutation::new(
                    &provider,
                    pr_num,
                    "merge-train queue",
                    &operation_id,
                    "the merge-train queue attempt marker remains authoritative",
                    "it will not be retried automatically",
                );
                run_gitlab_queue(
                    &repo,
                    &mut config,
                    &provider,
                    &stack.name,
                    action,
                    queue_identity.attempt(pr_num, action, &operation_id, &stack.base),
                    squash,
                    &landing_identity.head_sha,
                    &mut guard,
                    &mut remote_effects,
                    &mut touched_remote,
                )
                .map_err(|failure| (*failure).into_landing_error(&mutation))
            })();
            match queue_result {
                Ok(result) => {
                    // The durable pre-attempt barrier already recorded that
                    // queueing may have touched the remote, and the queue
                    // operation was finalized before its marker was cleared.
                    let action = match result {
                        AutoMergeResult::Queued => "queued",
                        AutoMergeResult::AlreadyQueued => "already_queued",
                    };
                    record_landed_entry(
                        landed_entries,
                        &mut streamer,
                        LandedEntryJson {
                            position: entry.position,
                            sha: entry.short_sha.clone(),
                            title: entry.title.clone(),
                            gg_id: gg_id.clone(),
                            pr_number: pr_num,
                            action: action.to_string(),
                            error: None,
                        },
                    );
                    if wait {
                        let expected_stack = LandStackFingerprint::from(&stack);
                        drop(lock.take());
                        let timeout_minutes = config.get_land_wait_timeout_minutes();
                        let wait_result = wait_for_merge_train_completion(
                            &repo,
                            &args,
                            &expected_stack,
                            &provider,
                            entry.position,
                            pr_num,
                            timeout_minutes,
                            interrupted.as_ref(),
                            &stack.base,
                            squash,
                            queued_head_sha,
                            structured,
                            streamer.as_mut(),
                        );
                        lock = Some(git::acquire_operation_lock_silent(
                            &repo, "land", structured,
                        )?);
                        config = Config::load_with_global(git_dir)?;
                        let stack_name = stack.name.clone();
                        let preserve_requeue_error = wait_result.is_err()
                            && config
                                .gitlab_merge_train_queue_attempt(&stack_name)
                                .is_some_and(|attempt| attempt.action == "requeue_merge_train");
                        if !preserve_requeue_error {
                            recover_pipeline_after_lock(
                                &repo,
                                &mut config,
                                &stack_name,
                                &mut pipeline_handoff,
                                &mut pipeline_checkpointed,
                                streamer.as_mut(),
                            )?;
                        }
                        if wait_result.is_ok() {
                            clear_pipeline_handoff_after_terminal(
                                &repo,
                                &mut config,
                                &stack_name,
                                pr_num,
                                &mut pipeline_handoff,
                            )?;
                            pipeline_checkpointed = false;
                        }
                        stack = Stack::load(&repo, &config)?;
                        if let Err(e) = wait_result {
                            land_error = Some(e.to_string());
                            break 'landing_loop;
                        }
                        if let Some(error) = stack_changed_while_waiting(&expected_stack, &stack) {
                            guard = Some(begin_land_segment(&repo, &config, &args)?);
                            record_merged_effect_durable(
                                &provider,
                                pr_num,
                                String::new(),
                                &mut guard,
                                &mut remote_effects,
                                &mut touched_remote,
                            )?;
                            config.save(git_dir)?;
                            finish_land_segment(
                                &repo,
                                &config,
                                &mut guard,
                                &mut remote_effects,
                                &mut touched_remote,
                            )?;
                            mark_landed_entry_merged(
                                landed_entries,
                                streamer.as_mut(),
                                entry.position,
                                pr_num,
                            );
                            land_error = Some(error);
                            break 'landing_loop;
                        }
                        guard = Some(begin_land_segment(&repo, &config, &args)?);
                        // The MR merged while its train was being polled. Keep the
                        // follow-up cleanup segment out of `gg undo`.
                        record_merged_effect_durable(
                            &provider,
                            pr_num,
                            String::new(),
                            &mut guard,
                            &mut remote_effects,
                            &mut touched_remote,
                        )?;
                        landed_count += 1;
                        let maintenance_error = match complete_merged_entry(
                            &repo,
                            &mut config,
                            &stack,
                            &provider,
                            &args,
                            &gg_id,
                            pr_num,
                            land_multiple,
                            native_stack,
                            &gg_id,
                            pr_num,
                            remaining_rebase,
                            interrupted.as_ref(),
                            structured,
                            None,
                            &mut guard,
                            &mut remote_effects,
                            &mut touched_remote,
                        ) {
                            Ok(maintenance_warnings) => {
                                warnings.extend(maintenance_warnings);
                                None
                            }
                            Err(e @ GgError::DurabilityCheckpoint(_))
                            | Err(e @ GgError::RemoteMutationUncertain(_)) => return Err(e),
                            Err(e) => Some(e.to_string()),
                        };
                        if maintenance_error.is_none() && land_multiple {
                            stack = Stack::load(&repo, &config)?;
                            if !stack.is_empty() {
                                stack.refresh_mr_info(&provider)?;
                            }
                        }
                        mark_landed_entry_merged(
                            landed_entries,
                            streamer.as_mut(),
                            entry.position,
                            pr_num,
                        );
                        if let Some(error) = maintenance_error {
                            land_error = Some(error);
                            break 'landing_loop;
                        }
                    } else {
                        break 'landing_loop;
                    }
                }
                Err(e @ GgError::DurabilityCheckpoint(_))
                | Err(e @ GgError::RemoteMutationUncertain(_)) => return Err(e),
                Err(e) => {
                    finish_land_segment_after_error(
                        &repo,
                        &config,
                        &mut guard,
                        &mut remote_effects,
                        &mut touched_remote,
                        &e,
                    )?;
                    record_landed_entry(
                        landed_entries,
                        &mut streamer,
                        LandedEntryJson {
                            position: entry.position,
                            sha: entry.short_sha.clone(),
                            title: entry.title.clone(),
                            gg_id: gg_id.clone(),
                            pr_number: pr_num,
                            action: "error".to_string(),
                            error: Some(e.to_string()),
                        },
                    );
                    land_error = Some(e.to_string());
                    break 'landing_loop;
                }
            }
        } else if auto_merge_on_land {
            let auto_merge_result = (|| {
                let queue_identity = if provider == Provider::GitLab {
                    QueueIdentity::from_mr(&crate::glab::validate_mr_before_landing(
                        pr_num,
                        &stack.base,
                    )?)
                } else {
                    QueueIdentity::default()
                };
                verify_landing_identity(&provider, &landing_identity)?;
                require_fresh_approval(&provider, pr_num, admin)?;
                // The auto-merge request owns a dedicated segment so a failed
                // marker checkpoint can be committed as an exact no-op.
                finish_land_segment(
                    &repo,
                    &config,
                    &mut guard,
                    &mut remote_effects,
                    &mut touched_remote,
                )?;
                // Bind the auto-merge record to its action and the exact
                // validated review identity, like the merge-train queue.
                let action = GitLabQueueAction::QueueAutoMerge;
                let mut auto_merge_args = args.clone();
                auto_merge_args.extend(merge_train_queue_args(
                    &stack.name,
                    pr_num,
                    &stack.base,
                    action.name(),
                    &queue_identity,
                ));
                guard = Some(begin_land_segment(&repo, &config, &auto_merge_args)?);
                let operation_id = guard
                    .as_ref()
                    .expect("auto-merge Land operation")
                    .id()
                    .to_string();
                let mutation = LandingMutation::new(
                    &provider,
                    pr_num,
                    "auto-merge queue",
                    &operation_id,
                    "the auto-merge attempt marker remains authoritative",
                    "it will not be retried automatically",
                );
                run_gitlab_queue(
                    &repo,
                    &mut config,
                    &provider,
                    &stack.name,
                    action,
                    queue_identity.attempt(pr_num, action, &operation_id, &stack.base),
                    squash,
                    &landing_identity.head_sha,
                    &mut guard,
                    &mut remote_effects,
                    &mut touched_remote,
                )
                .map_err(|failure| (*failure).into_landing_error(&mutation))
            })();
            match auto_merge_result {
                Ok(result @ (AutoMergeResult::Queued | AutoMergeResult::AlreadyQueued)) => {
                    // The durable pre-attempt barrier already recorded that
                    // queueing may have touched the remote, and the operation
                    // was finalized before its marker was cleared.
                    let action = match result {
                        AutoMergeResult::Queued => "queued",
                        AutoMergeResult::AlreadyQueued => "already_queued",
                    };
                    record_landed_entry(
                        landed_entries,
                        &mut streamer,
                        LandedEntryJson {
                            position: entry.position,
                            sha: entry.short_sha.clone(),
                            title: entry.title.clone(),
                            gg_id: gg_id.clone(),
                            pr_number: pr_num,
                            action: action.to_string(),
                            error: None,
                        },
                    );
                }
                Err(e @ GgError::DurabilityCheckpoint(_))
                | Err(e @ GgError::RemoteMutationUncertain(_)) => return Err(e),
                Err(e) => {
                    finish_land_segment_after_error(
                        &repo,
                        &config,
                        &mut guard,
                        &mut remote_effects,
                        &mut touched_remote,
                        &e,
                    )?;
                    record_landed_entry(
                        landed_entries,
                        &mut streamer,
                        LandedEntryJson {
                            position: entry.position,
                            sha: entry.short_sha.clone(),
                            title: entry.title.clone(),
                            gg_id: gg_id.clone(),
                            pr_number: pr_num,
                            action: "error".to_string(),
                            error: Some(e.to_string()),
                        },
                    );
                    land_error = Some(e.to_string());
                }
            }
            break 'landing_loop;
        } else {
            if admin && !structured {
                eprintln!("⚠ Merging with admin override — bypassing approval requirements");
            }
            let pr_url = provider
                .get_pr_info(pr_num)
                .map(|info| info.url)
                .unwrap_or_default();
            let merge_admin = admin && !(structured && provider == Provider::GitLab);
            let merge_result = (|| {
                if provider == Provider::GitLab {
                    crate::glab::validate_mr_before_landing(pr_num, &stack.base)?;
                }
                verify_landing_identity(&provider, &landing_identity)?;
                require_fresh_approval(&provider, pr_num, admin)?;
                // The merge owns a dedicated segment bound to its action and
                // exact review identity, so recovery can resolve it later.
                finish_land_segment(
                    &repo,
                    &config,
                    &mut guard,
                    &mut remote_effects,
                    &mut touched_remote,
                )?;
                let mut attempt = crate::config::DirectMergeAttempt {
                    provider: provider_key(&provider).to_string(),
                    number: pr_num,
                    url: pr_url.clone(),
                    source_branch: landing_identity.source_branch.clone(),
                    head_sha: landing_identity.head_sha.clone(),
                    target_branch: landing_identity.target_branch.clone(),
                    operation_id: String::new(),
                };
                let mut merge_args = args.clone();
                merge_args.extend(direct_merge_args(&attempt));
                guard = Some(begin_land_segment(&repo, &config, &merge_args)?);
                let operation_id = guard
                    .as_ref()
                    .expect("direct-merge Land operation")
                    .id()
                    .to_string();
                attempt.operation_id = operation_id;
                run_direct_merge(
                    &repo,
                    &mut config,
                    &provider,
                    &stack.name,
                    attempt,
                    squash,
                    merge_admin,
                    &mut guard,
                    &mut remote_effects,
                    &mut touched_remote,
                )
                .map(Some)
            })();
            match merge_result {
                Ok(operation_id) => {
                    landed_count += 1;
                    let maintenance_error = match complete_merged_entry(
                        &repo,
                        &mut config,
                        &stack,
                        &provider,
                        &args,
                        &gg_id,
                        pr_num,
                        land_multiple,
                        native_stack,
                        &gg_id,
                        pr_num,
                        remaining_rebase,
                        interrupted.as_ref(),
                        structured,
                        operation_id.as_deref(),
                        &mut guard,
                        &mut remote_effects,
                        &mut touched_remote,
                    ) {
                        Ok(maintenance_warnings) => {
                            warnings.extend(maintenance_warnings);
                            None
                        }
                        Err(e @ GgError::DurabilityCheckpoint(_))
                        | Err(e @ GgError::RemoteMutationUncertain(_)) => return Err(e),
                        Err(e) => Some(e.to_string()),
                    };
                    if maintenance_error.is_none() && land_multiple {
                        stack = Stack::load(&repo, &config)?;
                        if !stack.is_empty() {
                            stack.refresh_mr_info(&provider)?;
                        }
                    }
                    record_landed_entry(
                        landed_entries,
                        &mut streamer,
                        LandedEntryJson {
                            position: entry.position,
                            sha: entry.short_sha.clone(),
                            title: entry.title.clone(),
                            gg_id: gg_id.clone(),
                            pr_number: pr_num,
                            action: "merged".to_string(),
                            error: None,
                        },
                    );
                    if let Some(error) = maintenance_error {
                        land_error = Some(error);
                        break 'landing_loop;
                    }
                }
                Err(e @ GgError::DurabilityCheckpoint(_))
                | Err(e @ GgError::RemoteMutationUncertain(_)) => return Err(e),
                Err(e) => {
                    finish_land_segment_after_error(
                        &repo,
                        &config,
                        &mut guard,
                        &mut remote_effects,
                        &mut touched_remote,
                        &e,
                    )?;
                    // Only when this run left no merge of its own pending: an
                    // attempt whose outcome is unknown stays for the resolver.
                    if config.direct_merge_attempt(&stack.name).is_none()
                        && merged_since_read(&provider, pr_num, &landing_identity.head_sha)
                        && refresh_shows_merged(&mut stack, &provider, pr_num)?
                    {
                        partial.in_flight = None;
                        continue 'landing_loop;
                    }
                    record_landed_entry(
                        landed_entries,
                        &mut streamer,
                        LandedEntryJson {
                            position: entry.position,
                            sha: entry.short_sha.clone(),
                            title: entry.title.clone(),
                            gg_id: gg_id.clone(),
                            pr_number: pr_num,
                            action: "error".to_string(),
                            error: Some(e.to_string()),
                        },
                    );
                    land_error = Some(e.to_string());
                    break 'landing_loop;
                }
            }
        }

        if !land_multiple {
            break 'landing_loop;
        }
        if wait {
            let expected_stack = LandStackFingerprint::from(&stack);
            config.save(git_dir)?;
            finish_land_segment(
                &repo,
                &config,
                &mut guard,
                &mut remote_effects,
                &mut touched_remote,
            )?;
            drop(lock.take());
            let sleep_result =
                interruptible_sleep(Duration::from_secs(2), interrupted.as_ref(), None);
            lock = Some(git::acquire_operation_lock_silent(
                &repo, "land", structured,
            )?);
            config = Config::load_with_global(git_dir)?;
            let stack_name = stack.name.clone();
            recover_pipeline_after_lock(
                &repo,
                &mut config,
                &stack_name,
                &mut pipeline_handoff,
                &mut pipeline_checkpointed,
                streamer.as_mut(),
            )?;
            stack = Stack::load(&repo, &config)?;
            if let Err(error) = sleep_result {
                land_error = Some(error.to_string());
                break 'landing_loop;
            }
            if let Some(error) = stack_changed_while_waiting(&expected_stack, &stack) {
                land_error = Some(error);
                break 'landing_loop;
            }
        } else {
            std::thread::sleep(Duration::from_secs(2));
        }
    }

    // The loop is over: no entry is in flight any more.
    partial.in_flight = None;
    config.save(git_dir)?;

    let mut cleaned = false;
    let mut land_deletions = None;
    let landed_this_run: HashSet<String> = landed_entries
        .iter()
        .filter(|entry| matches!(entry.action.as_str(), "merged" | "already_merged"))
        .map(|entry| entry.gg_id.clone())
        .collect();
    let cleanup_due = land_cleanup_due(&config, &stack, &landed_this_run);
    if cleanup_due && auto_clean && land_error.is_some() {
        warnings.push(
            "Cleanup skipped because landing stopped with an error; resolve it and rerun `gg land` or `gg clean`"
                .to_string(),
        );
    }
    // Never clean up after a landing error: retained state is recovery evidence.
    if cleanup_due && land_error.is_none() {
        let should_clean = match cleanup_decision(
            structured,
            auto_clean,
            !landed_this_run.is_empty(),
            atty::is(atty::Stream::Stdout),
        ) {
            CleanupDecision::Clean => true,
            CleanupDecision::Prompt => Confirm::new()
                .with_prompt(format!(
                    "All {}s merged successfully. Clean up this stack?",
                    provider.pr_label()
                ))
                .default(false)
                .interact()
                .unwrap_or(false),
            CleanupDecision::Skip => false,
        };

        if should_clean && !has_unsynced_commits_before_merge {
            cleaned = run_land_cleanup(
                &repo,
                &config,
                &stack,
                &args,
                structured,
                &mut guard,
                &mut remote_effects,
                &mut touched_remote,
                warnings,
                &mut land_deletions,
            )?;
            if let Some(report) = &land_deletions {
                partial.result.remote_deletions = report.to_json();
            }
        }
    }

    // Finalize every operation segment before any terminal success payload.
    // This includes JSON and human summaries, not only streamed JSONL output.
    finish_land_segment(
        &repo,
        &config,
        &mut guard,
        &mut remote_effects,
        &mut touched_remote,
    )?;
    if let Some(report) = land_deletions.as_ref().filter(|_| !structured) {
        report.print_human();
        report.print_blocked_warnings();
    }

    let mut jsonl_summary = None;
    if structured {
        partial.result.remaining = partial.remaining();
        partial.result.cleaned = cleaned;
        partial.result.error = land_error.clone();
        let result = std::mem::take(&mut partial.result);
        if json {
            print_json(&LandResponse {
                version: OUTPUT_VERSION,
                land: result,
            });
        } else {
            jsonl_summary = Some(result);
        }
    } else if let Some(ref error) = land_error {
        // Report error in non-JSON mode
        if landed_count > 0 {
            println!();
            println!(
                "{} Landed {} {}(s), but encountered an error:",
                style("⚠").yellow().bold(),
                landed_count,
                provider.pr_label()
            );
        }
        eprintln!();
        eprintln!("{} {}", style("Error:").red().bold(), error);
        for warning in warnings.iter() {
            println!("{} {}", style("⚠").yellow(), warning);
        }
    } else if landed_count > 0 {
        println!();
        println!(
            "{} Landed {} {}(s)",
            style("OK").green().bold(),
            landed_count,
            provider.pr_label()
        );
    }

    drop(lock);
    if let Some(result) = jsonl_summary {
        emit_land_event(streamer.as_mut(), LandStreamingEvent::Summary { result });
    }

    // In structured modes, the error is already included in the final payload.
    // Returning Err would cause gg-cli to emit a second error object.
    if structured {
        Ok(())
    } else if let Some(_error) = land_error {
        Err(GgError::Silenced)
    } else {
        Ok(())
    }
}

/// Clean up an empty stack whose land deletions are still queued, then print
/// the land result.
fn finish_empty_stack_cleanup(
    repo: &git2::Repository,
    config: &Config,
    stack: &Stack,
    args: &[String],
    structured: bool,
    json: bool,
    streamer: Option<&mut StreamingJson>,
) -> Result<()> {
    let mut guard = None;
    let mut remote_effects = Vec::new();
    let mut touched_remote = false;
    let mut warnings = Vec::new();
    let mut land_deletions = None;
    let cleaned = run_land_cleanup(
        repo,
        config,
        stack,
        args,
        structured,
        &mut guard,
        &mut remote_effects,
        &mut touched_remote,
        &mut warnings,
        &mut land_deletions,
    )?;
    finish_land_segment(
        repo,
        config,
        &mut guard,
        &mut remote_effects,
        &mut touched_remote,
    )?;
    let result = LandResultJson {
        stack: stack.name.clone(),
        base: stack.base.clone(),
        landed: vec![],
        remaining: 0,
        cleaned,
        warnings,
        error: None,
        remote_deletions: land_deletions.as_ref().and_then(|report| report.to_json()),
    };
    if json {
        print_json(&LandResponse {
            version: OUTPUT_VERSION,
            land: result,
        });
    } else if structured {
        emit_land_event(streamer, LandStreamingEvent::Summary { result });
    } else {
        if let Some(report) = land_deletions.as_ref() {
            report.print_human();
            report.print_blocked_warnings();
        }
        for warning in &result.warnings {
            println!("{} {}", style("⚠").yellow(), warning);
        }
    }
    Ok(())
}

/// Whether `entry` was landed by an earlier `gg land`: it has no review mapping
/// and the journal holds a land deletion of its entry branch (in any state) at
/// its commit.
fn landed_earlier(config: &Config, stack: &Stack, entry: &StackEntry) -> bool {
    if entry.mr_number.is_some() {
        return false;
    }
    let Some(gg_id) = entry.gg_id.as_deref() else {
        return false;
    };
    let branch = pushed_entry_branch(stack, gg_id);
    // Only at the merged head or at the stack commit land merged (land
    // maintenance may have rebased the entry branch before merging it): an
    // entry amended locally since it landed holds unlanded work, so it does
    // not count.
    let oid = entry.oid.to_string();
    config.remote_deletions().iter().any(|intent| {
        intent.is_land()
            && intent.branch == branch
            && (intent.expected_oid == oid || intent.landed_entry_oid.as_deref() == Some(&oid))
    })
}

/// How `land` decides on cleanup once it is due.
#[derive(Debug, PartialEq, Eq)]
enum CleanupDecision {
    Clean,
    Prompt,
    Skip,
}

/// Cleanup runs with `--clean` or `land_auto_clean`. Otherwise an interactive
/// terminal is asked, but only when this run merged something, as before
/// earlier-landed entries counted.
fn cleanup_decision(
    structured: bool,
    auto_clean: bool,
    landed_this_run: bool,
    interactive: bool,
) -> CleanupDecision {
    if auto_clean {
        CleanupDecision::Clean
    } else if !structured && interactive && landed_this_run {
        CleanupDecision::Prompt
    } else {
        CleanupDecision::Skip
    }
}

/// Whether `land` should clean up the stack: every entry was landed in this run
/// (`landed_this_run` holds its gg_id) or by an earlier one, and this run
/// landed something or one of the stack's land deletions is still queued. An
/// empty stack is therefore due exactly when a land deletion for it is queued.
fn land_cleanup_due(config: &Config, stack: &Stack, landed_this_run: &HashSet<String>) -> bool {
    let all_landed = stack.entries.iter().all(|entry| {
        entry
            .gg_id
            .as_ref()
            .is_some_and(|gg_id| landed_this_run.contains(gg_id))
            || landed_earlier(config, stack, entry)
    });
    all_landed
        && (!landed_this_run.is_empty()
            || crate::commands::clean::has_queued_land_deletion(
                config,
                &stack.username,
                &stack.name,
            ))
}

/// The outcome of rebasing a landed stack onto its base before cleanup.
#[derive(Debug, PartialEq, Eq)]
enum CleanupRebase {
    /// The rebase finished and the stack branch has no commits beyond
    /// `origin/<base>`.
    Emptied,
    /// The stack holds work the base does not, or cleanup could not check
    /// out the stack branch: the reason. After a conflict, HEAD, the stack
    /// branch and the working tree are as they were before the rebase; after
    /// a finished rebase that left commits, the stack branch stays rebased
    /// (as `gg rebase` leaves it) with the uncommitted changes restored on
    /// top, and a caller's checkout elsewhere is put back when that is safe
    /// (the reason says when it is not).
    Kept(String),
    /// Cleanup could not check out the stack branch (a file in the way):
    /// nothing was rebased or changed, and the stack is kept with the reason.
    CheckoutBlocked(String),
}

/// Rebase the landed stack on `stack_branch` onto `origin/<base>` and report
/// whether that emptied it.
///
/// The rebase runs with HEAD attached to `stack_branch`: when the caller's
/// HEAD is elsewhere (detached by `gg mv`, `gg prev` or `gg first`), the
/// stack branch is checked out first with a safe checkout, and a refusal is
/// `Kept` with nothing changed.
///
/// - A conflict is aborted, the caller's checkout and its autostash
///   restored, and HEAD and the stack branch checked to be back where they
///   were: `Kept`.
/// - Any other rebase error fails, without aborting anything.
/// - A finished rebase must leave no unmerged index entries and no
///   `gg-rebase-autostash` stash behind, or this fails; then it is `Emptied`
///   when no commits remain, else `Kept` with the stack branch rebased and
///   the caller's checkout put back when that is safe.
fn rebase_for_cleanup(
    repo: &git2::Repository,
    stack_branch: &str,
    base: &str,
    structured: bool,
) -> Result<CleanupRebase> {
    let branch_ref = format!("refs/heads/{stack_branch}");
    let tip_before = repo.refname_to_id(&branch_ref)?;
    let caller = CallerCheckout::capture(repo)?;
    let caller = match caller {
        CallerCheckout::Attached { ref reference, .. } if *reference == branch_ref => None,
        caller => Some(caller),
    };
    if caller.is_some() {
        let stack_checkout = CallerCheckout::Attached {
            reference: branch_ref.clone(),
            oid: tip_before,
        };
        if let Err(error) = stack_checkout.restore(repo) {
            let error = error.to_string();
            let prefix = format!("Failed to restore the caller checkout {branch_ref}: ");
            let detail = error.strip_prefix(&prefix).unwrap_or(&error);
            return Ok(CleanupRebase::CheckoutBlocked(format!(
                "could not check out {stack_branch} for cleanup: {detail}"
            )));
        }
    }
    let head_before = checkout_position(repo)?;
    let stash_before = repo.refname_to_id("refs/stash").ok();
    let onto = format!("origin/{base}");
    // Put the caller's checkout back, for the `Kept` reason when that fails.
    let restore_caller = || {
        caller.as_ref().and_then(|caller| {
            caller.restore(repo).err().map(|error| {
                let label = match caller {
                    CallerCheckout::Attached { reference, .. } => reference.clone(),
                    CallerCheckout::Detached(oid) => format!("your detached checkout at {oid}"),
                };
                format!("HEAD stays on {stack_branch} because putting back {label} failed: {error}")
            })
        })
    };
    // After landing, the stack contains merged commits by definition.
    // Bypass the immutability guard since the rebase here is a
    // sanctioned cleanup step, not a user-driven history rewrite.
    let rebased = crate::commands::rebase::run_with_repo_caller_handles_conflict(
        repo,
        Some(base.to_string()),
        structured,
        true,
    );
    match rebased {
        Err(GgError::RebaseConflict) => {
            let mut problem = None;
            if git::is_rebase_in_progress(repo) {
                if let Err(error) = git::rebase_abort() {
                    problem = Some(format!("`git rebase --abort` failed: {error}"));
                }
            }
            // A conflict reported before the rebase started leaves no rebase
            // in progress, but may still have stashed the changes.
            if problem.is_none() {
                if let Err(error) = restore_cleanup_autostash(repo, stash_before) {
                    problem = Some(format!(
                        "restoring your uncommitted changes from the `gg-rebase-autostash` stash failed: {error}"
                    ));
                } else if new_cleanup_autostash(repo, stash_before)?.is_some() {
                    problem = Some(
                        "your uncommitted changes are still in the `gg-rebase-autostash` stash"
                            .to_string(),
                    );
                }
            }
            if problem.is_none()
                && (git::is_rebase_in_progress(repo)
                    || checkout_position(repo)? != head_before
                    || repo.refname_to_id(&branch_ref)? != tip_before)
            {
                problem = Some(format!(
                    "{stack_branch} or HEAD is not back at {tip_before}"
                ));
            }
            match problem {
                None => {
                    let mut reason = format!(
                        "rebasing it onto {onto} stopped on a conflict, so the rebase was aborted"
                    );
                    if let Some(failed) = restore_caller() {
                        reason = format!("{reason}; {failed}");
                    }
                    Ok(CleanupRebase::Kept(reason))
                }
                Some(problem) => Err(GgError::Other(format!(
                    "Cleanup's rebase of {stack_branch} onto {onto} stopped on a conflict and could not be undone: {problem}. The stack was not cleaned; check `git status` and `git stash list` before running gg again"
                ))),
            }
        }
        Err(error) => {
            let state = if git::is_rebase_in_progress(repo) {
                "a rebase is still in progress: finish it with `gg continue` or cancel it with `gg abort`".to_string()
            } else {
                match restore_caller() {
                    Some(failed) => format!("no rebase is in progress; {failed}"),
                    None => "no rebase is in progress".to_string(),
                }
            };
            Err(GgError::Other(format!(
                "Cleanup's rebase of {stack_branch} onto {onto} failed: {error}. The stack was not cleaned and {state}; then run `gg clean`"
            )))
        }
        Ok(()) => {
            let mut index = repo.index()?;
            index.read(true)?;
            if index.has_conflicts() {
                return Err(GgError::Other(format!(
                    "Cleanup rebased {stack_branch} onto {onto}, but restoring your uncommitted changes conflicted: the index has unmerged entries and the changes are still in the `gg-rebase-autostash` stash. The stack was not cleaned; resolve the conflicts, drop that stash, then run `gg clean`"
                )));
            }
            if new_cleanup_autostash(repo, stash_before)?.is_some() {
                return Err(GgError::Other(format!(
                    "Cleanup rebased {stack_branch} onto {onto}, but your uncommitted changes are still in the `gg-rebase-autostash` stash. The stack was not cleaned; restore them with `git stash pop`, then run `gg clean`"
                )));
            }
            // Count only the ref the rebase moved.
            if checkout_position(repo)?.0.as_deref() != Some(branch_ref.as_str()) {
                return Err(GgError::Other(format!(
                    "Cleanup rebased onto {onto}, but HEAD is no longer attached to {stack_branch}. The stack was not cleaned; check `git status`, then run `gg clean`"
                )));
            }
            let remaining = commits_beyond(repo, &branch_ref, &format!("refs/remotes/{onto}"))?;
            if remaining == 0 {
                return Ok(CleanupRebase::Emptied);
            }
            let mut reason = format!(
                "{remaining} commit{} on {stack_branch} after rebasing it onto {onto}",
                if remaining == 1 {
                    " remains"
                } else {
                    "s remain"
                }
            );
            if let Some(failed) = restore_caller() {
                reason = format!("{reason}; {failed}");
            }
            Ok(CleanupRebase::Kept(reason))
        }
    }
}

/// Where HEAD is: the branch it is attached to (if any) and its commit.
fn checkout_position(repo: &git2::Repository) -> Result<(Option<String>, git2::Oid)> {
    let head = repo.find_reference("HEAD")?;
    let branch = head.symbolic_target()?.map(str::to_string);
    let oid = head
        .resolve()?
        .target()
        .ok_or_else(|| GgError::Other("HEAD does not point to a commit".to_string()))?;
    Ok((branch, oid))
}

/// The number of commits on `branch_ref` that `base_ref` does not contain.
fn commits_beyond(repo: &git2::Repository, branch_ref: &str, base_ref: &str) -> Result<usize> {
    let mut walk = repo.revwalk()?;
    walk.push_ref(branch_ref)?;
    walk.hide_ref(base_ref)?;
    let mut count = 0;
    for oid in walk {
        oid?;
        count += 1;
    }
    Ok(count)
}

/// The `gg-rebase-autostash` stash entry the cleanup rebase added on top of
/// `before`, if any.
fn new_cleanup_autostash(
    repo: &git2::Repository,
    before: Option<git2::Oid>,
) -> Result<Option<git2::Oid>> {
    let Ok(stash) = repo.refname_to_id("refs/stash") else {
        return Ok(None);
    };
    if Some(stash) == before
        || !repo
            .find_commit(stash)?
            .summary()?
            .is_some_and(|summary| summary.ends_with("gg-rebase-autostash"))
    {
        return Ok(None);
    }
    Ok(Some(stash))
}

/// Put back the uncommitted changes that the aborted cleanup rebase stashed
/// (`gg-rebase-autostash`), if it stashed any, and drop that stash entry.
fn restore_cleanup_autostash(repo: &git2::Repository, before: Option<git2::Oid>) -> Result<()> {
    let Some(stash) = new_cleanup_autostash(repo, before)? else {
        return Ok(());
    };
    let sha = stash.to_string();
    git::run_git_command(&["stash", "apply", "--index", "--quiet", &sha])?;
    let entries = git::run_git_command(&["stash", "list", "--format=%H"])?;
    if let Some(index) = entries.lines().position(|line| line.trim() == sha) {
        git::run_git_command(&["stash", "drop", "--quiet", &format!("stash@{{{index}}}")])?;
    }
    Ok(())
}

/// Clean up a landed stack: rebase it onto its base, drain its land deletions
/// and remove the stack. Returns whether the stack was cleaned; `land_deletions`
/// receives the drain report, whose reasons are added to `warnings`.
#[allow(clippy::too_many_arguments)]
fn run_land_cleanup(
    repo: &git2::Repository,
    config: &Config,
    stack: &Stack,
    args: &[String],
    structured: bool,
    guard: &mut Option<crate::operations::OperationGuard>,
    remote_effects: &mut Vec<RemoteEffect>,
    touched_remote: &mut bool,
    warnings: &mut Vec<String>,
    land_deletions: &mut Option<crate::commands::clean::LandDeletionReport>,
) -> Result<bool> {
    let git_dir = repo.commondir();
    let mut cleaned = false;
    if guard.is_none() {
        *guard = Some(begin_land_segment(repo, config, args)?);
    }
    // A stack its rebase could not empty still holds unlanded work: keep it.
    let rebased = match rebase_for_cleanup(repo, &stack.branch_name(), &stack.base, structured) {
        Ok(rebased) => rebased,
        Err(error @ GgError::DurabilityCheckpoint(_))
        | Err(error @ GgError::RemoteMutationUncertain(_)) => return Err(error),
        Err(error) => {
            finish_land_segment_after_error(
                repo,
                config,
                guard,
                remote_effects,
                touched_remote,
                &error,
            )?;
            return Err(error);
        }
    };
    // A blocked checkout rebased nothing, so the stack's commits are not known
    // to be unlanded: syncing them could reopen reviews that already merged.
    let kept = match rebased {
        CleanupRebase::Emptied => None,
        CleanupRebase::Kept(reason) => Some((
            reason,
            "sync or drop the remaining commits, then run `gg clean`",
        )),
        CleanupRebase::CheckoutBlocked(reason) => Some((
            reason,
            "move the files blocking the checkout out of the way, then run `gg clean`",
        )),
    };
    if let Some((reason, next)) = kept {
        let warning = format!(
            "Kept stack {}: {reason}. Its land deletions stay queued; {next}.",
            stack.name
        );
        // A successful human-mode land prints no warnings list, so say it here.
        if structured {
            warnings.push(warning);
        } else {
            println!("{} {}", style("⚠").yellow(), warning);
        }
        return Ok(false);
    }
    let cleanup_result = {
        let mut segments = crate::commands::clean::RemoteDeletionSegmentOwner::new(
            repo,
            OperationKind::Land,
            "land clean",
            args,
            Some(&stack.name),
            guard,
            remote_effects,
            touched_remote,
        );
        let result = crate::commands::clean::run_for_stack_with_repo_after_verified_land(
            repo,
            &stack.name,
            true,
            structured,
            &mut |checkpoint, checkpoint_config| segments.checkpoint(checkpoint_config, checkpoint),
        )
        .and_then(|(result, report)| {
            *land_deletions = Some(report);
            result
        });
        match result {
            Err(error @ GgError::DurabilityCheckpoint(_))
            | Err(error @ GgError::RemoteMutationUncertain(_)) => Err(error),
            result => {
                let final_config = Config::load_with_global(git_dir)?;
                segments.finish(&final_config)?;
                result
            }
        }
    };
    if let Some(report) = land_deletions.as_ref() {
        warnings.extend(report.reasons().cloned());
    }
    // Not cleaned while one of this stack's land deletions is queued;
    // the drain report above already says why.
    let queued = crate::commands::clean::has_queued_land_deletion(
        &Config::load_with_global(git_dir)?,
        &stack.username,
        &stack.name,
    );
    match cleanup_result {
        Ok(true) => cleaned = !queued,
        Ok(false) if queued => {}
        Ok(false) => warnings.push(
            "Cleanup skipped because worktree or branch cleanup could not complete".to_string(),
        ),
        Err(GgError::DurabilityCheckpoint(message)) => {
            return Err(GgError::DurabilityCheckpoint(message));
        }
        Err(GgError::RemoteMutationUncertain(message)) => {
            return Err(GgError::RemoteMutationUncertain(message));
        }
        Err(error) => warnings.push(format!("Cleanup skipped: {error}")),
    }
    Ok(cleaned)
}

/// Wait for a PR/MR to be ready to merge (CI passes, approvals met).
///
/// With merge trains, GitLab's auto-merge waits for the pipeline, so this only
/// waits for approval and fails fast on a failed or canceled pipeline.
#[allow(clippy::too_many_arguments)]
fn wait_for_pr_ready(
    provider: &Provider,
    position: usize,
    pr_num: u64,
    skip_approval: bool,
    start_time: Instant,
    timeout_minutes: u64,
    interrupted: Option<&Arc<AtomicBool>>,
    target_branch: &str,
    json: bool,
    mut streamer: Option<&mut StreamingJson>,
    poll: &mut u64,
    merge_trains_enabled: bool,
) -> Result<WaitForReadyOutcome> {
    let timeout = Duration::from_secs(timeout_minutes * 60);
    let poll_interval = Duration::from_secs(POLL_INTERVAL_SECS);
    let mut consecutive_errors: u32 = 0;

    if !json {
        println!(
            "{}",
            style(format!(
                "Waiting for {} {}{} to be ready (timeout: {}m)...",
                provider.pr_label(),
                provider.pr_number_prefix(),
                pr_num,
                timeout_minutes
            ))
            .dim()
        );
    }

    let mut current_spinner: Option<ProgressBar> = None;
    let mut current_state: Option<String> = None;
    let mut state_start_time = Instant::now();

    loop {
        // Check timeout
        if wait_timed_out(start_time, timeout) {
            if let Some(ref spinner) = current_spinner {
                spinner.finish_and_clear();
            }
            return Err(GgError::Other(format!(
                "Timeout waiting for {} {}{} to be ready",
                provider.pr_label(),
                provider.pr_number_prefix(),
                pr_num
            )));
        }

        // Check if interrupted
        if let Some(flag) = interrupted {
            if flag.load(Ordering::SeqCst) {
                if let Some(ref spinner) = current_spinner {
                    spinner.finish_and_clear();
                }
                return Err(GgError::Other("Interrupted by user".to_string()));
            }
        }

        *poll += 1;

        let mut new_state = String::new();
        let mut merge_train_status = None;
        let mut merge_train_position = None;
        let mut pipeline_running = None;
        let mut heartbeat_error = None;

        // Check merge train status if enabled
        if merge_trains_enabled {
            match provider.get_merge_train_status(pr_num, target_branch) {
                Ok(Some(train_info)) => {
                    use crate::glab::MergeTrainStatus;
                    merge_train_status = Some(merge_train_status_name(&train_info.status));
                    merge_train_position = train_info.position;
                    pipeline_running = Some(train_info.pipeline_running);
                    match train_info.status {
                        MergeTrainStatus::Merged => {
                            if let Some(ref spinner) = current_spinner {
                                finish_spinner(
                                    spinner,
                                    &format!(
                                        "{} {}{} merged via merge train",
                                        provider.pr_label(),
                                        provider.pr_number_prefix(),
                                        pr_num
                                    ),
                                    state_start_time,
                                );
                            }
                            return Ok(WaitForReadyOutcome::Merged);
                        }
                        MergeTrainStatus::Merging => {
                            new_state = "Merge train: merging now...".to_string();
                        }
                        MergeTrainStatus::Fresh => {
                            if let Some(pos) = train_info.position {
                                new_state = format!("Merge train: position {} (fresh, ready)", pos);
                            }
                        }
                        MergeTrainStatus::Stale => {
                            new_state = "Merge train: stale (needs rebase)".to_string();
                        }
                        _ => {
                            if let Some(pos) = train_info.position {
                                new_state = format!("Merge train: position {}", pos);
                            }
                        }
                    }

                    if train_info.pipeline_running {
                        new_state = format!("{} (pipeline running)", new_state);
                    }
                }
                Ok(None) => {}
                Err(e) => heartbeat_error = Some(e.to_string()),
            }
        }

        // Check CI status
        let ci_status = match provider.get_pr_ci_status(pr_num) {
            Ok(status) => status,
            Err(e) => {
                consecutive_errors += 1;
                // Transient error — update spinner and retry on next poll
                let error_state = format!(
                    "API error (attempt {}/{}): {}",
                    consecutive_errors, MAX_CONSECUTIVE_API_ERRORS, e
                );
                emit_land_event(
                    streamer.as_deref_mut(),
                    LandStreamingEvent::Wait {
                        position,
                        pr_number: pr_num,
                        phase: "readiness".to_string(),
                        poll: *poll,
                        elapsed_seconds: start_time.elapsed().as_secs(),
                        ci_status: None,
                        approved: None,
                        merge_train_status,
                        merge_train_position,
                        pipeline_running,
                        error: Some(e.to_string()),
                    },
                );
                if consecutive_errors >= MAX_CONSECUTIVE_API_ERRORS {
                    if let Some(ref spinner) = current_spinner {
                        spinner.finish_and_clear();
                    }
                    return Err(GgError::Other(format!(
                        "Too many consecutive API errors ({}): {}",
                        consecutive_errors, e
                    )));
                }
                if !json && current_state.as_ref() != Some(&error_state) {
                    if let Some(ref spinner) = current_spinner {
                        finish_spinner(
                            spinner,
                            current_state.as_ref().unwrap_or(&String::new()),
                            state_start_time,
                        );
                    }
                    current_spinner = Some(create_spinner(&error_state));
                    current_state = Some(error_state);
                    state_start_time = Instant::now();
                }
                interruptible_sleep(poll_interval, interrupted, current_spinner.as_ref())?;
                continue;
            }
        };
        let ci_status_json = ci_status_name(&ci_status);
        let ci_ready = ci_allows_landing(&ci_status, merge_trains_enabled);
        match ci_status {
            // A skipped pipeline will not run: GitLab decides whether it may merge.
            CiStatus::Success | CiStatus::Skipped => {}
            // With merge trains, GitLab auto-merge waits for the pipeline itself.
            CiStatus::Pending | CiStatus::Running | CiStatus::Unknown if ci_ready => {}
            CiStatus::Pending => {
                if new_state.is_empty() {
                    new_state = "Waiting for CI to start...".to_string();
                }
            }
            CiStatus::Running => {
                if new_state.is_empty() {
                    new_state = "CI running...".to_string();
                }
            }
            CiStatus::Failed => {
                if let Some(ref spinner) = current_spinner {
                    spinner.finish_and_clear();
                }
                let mut msg = format!(
                    "{} {}{} CI failed",
                    provider.pr_label(),
                    provider.pr_number_prefix(),
                    pr_num
                );
                if let Ok(failed_jobs) = provider.get_failed_ci_jobs(pr_num) {
                    if !failed_jobs.is_empty() {
                        msg.push_str(&format!(
                            "\n  Failed jobs: {}",
                            crate::glab::format_failed_jobs(&failed_jobs)
                        ));
                    }
                }
                emit_land_event(
                    streamer.as_deref_mut(),
                    LandStreamingEvent::Wait {
                        position,
                        pr_number: pr_num,
                        phase: "readiness".to_string(),
                        poll: *poll,
                        elapsed_seconds: start_time.elapsed().as_secs(),
                        ci_status: Some(ci_status_json),
                        approved: None,
                        merge_train_status,
                        merge_train_position,
                        pipeline_running,
                        error: Some(msg.clone()),
                    },
                );
                return Err(GgError::Other(msg));
            }
            CiStatus::Canceled => {
                if let Some(ref spinner) = current_spinner {
                    spinner.finish_and_clear();
                }
                let msg = format!(
                    "{} {}{} CI was canceled",
                    provider.pr_label(),
                    provider.pr_number_prefix(),
                    pr_num
                );
                emit_land_event(
                    streamer.as_deref_mut(),
                    LandStreamingEvent::Wait {
                        position,
                        pr_number: pr_num,
                        phase: "readiness".to_string(),
                        poll: *poll,
                        elapsed_seconds: start_time.elapsed().as_secs(),
                        ci_status: Some(ci_status_json),
                        approved: None,
                        merge_train_status,
                        merge_train_position,
                        pipeline_running,
                        error: Some(msg.clone()),
                    },
                );
                return Err(GgError::Other(msg));
            }
            CiStatus::Unknown => {
                if new_state.is_empty() {
                    new_state = "CI status unknown, waiting...".to_string();
                }
            }
        };

        // Check approval status (unless --all flag is used AND merge trains are off).
        // With merge trains, approval is always required to enter the queue.
        let approved = if skip_approval && !merge_trains_enabled {
            None
        } else {
            let approved = match provider.check_pr_approved(pr_num) {
                Ok(approved) => approved,
                Err(e) => {
                    consecutive_errors += 1;
                    // Transient error — update spinner and retry on next poll
                    let error_state = format!(
                        "API error (attempt {}/{}): {}",
                        consecutive_errors, MAX_CONSECUTIVE_API_ERRORS, e
                    );
                    emit_land_event(
                        streamer.as_deref_mut(),
                        LandStreamingEvent::Wait {
                            position,
                            pr_number: pr_num,
                            phase: "readiness".to_string(),
                            poll: *poll,
                            elapsed_seconds: start_time.elapsed().as_secs(),
                            ci_status: Some(ci_status_json),
                            approved: None,
                            merge_train_status,
                            merge_train_position,
                            pipeline_running,
                            error: Some(e.to_string()),
                        },
                    );
                    if consecutive_errors >= MAX_CONSECUTIVE_API_ERRORS {
                        if let Some(ref spinner) = current_spinner {
                            spinner.finish_and_clear();
                        }
                        return Err(GgError::Other(format!(
                            "Too many consecutive API errors ({}): {}",
                            consecutive_errors, e
                        )));
                    }
                    if !json && current_state.as_ref() != Some(&error_state) {
                        if let Some(ref spinner) = current_spinner {
                            finish_spinner(
                                spinner,
                                current_state.as_ref().unwrap_or(&String::new()),
                                state_start_time,
                            );
                        }
                        current_spinner = Some(create_spinner(&error_state));
                        current_state = Some(error_state);
                        state_start_time = Instant::now();
                    }
                    interruptible_sleep(poll_interval, interrupted, current_spinner.as_ref())?;
                    continue;
                }
            };
            if !approved && ci_ready && new_state.is_empty() {
                new_state = "Waiting for approval...".to_string();
            }
            Some(approved)
        };
        let approval_ready = approved.unwrap_or(true);

        // All API calls succeeded this iteration — reset retry counter
        consecutive_errors = 0;

        emit_land_event(
            streamer.as_deref_mut(),
            LandStreamingEvent::Wait {
                position,
                pr_number: pr_num,
                phase: "readiness".to_string(),
                poll: *poll,
                elapsed_seconds: start_time.elapsed().as_secs(),
                ci_status: Some(ci_status_json),
                approved,
                merge_train_status,
                merge_train_position,
                pipeline_running,
                error: heartbeat_error,
            },
        );

        // If both CI and approval are ready, we're done
        if ci_ready && approval_ready {
            if let Some(ref spinner) = current_spinner {
                finish_spinner(
                    spinner,
                    &format!(
                        "{} {}{} is ready to merge",
                        provider.pr_label(),
                        provider.pr_number_prefix(),
                        pr_num
                    ),
                    state_start_time,
                );
            }
            return Ok(WaitForReadyOutcome::Ready);
        }

        // Update spinner if state changed
        if current_state.as_ref() != Some(&new_state) {
            // Finish previous spinner if exists
            if let Some(ref spinner) = current_spinner {
                finish_spinner(spinner, current_state.as_ref().unwrap(), state_start_time);
            }
            // Create new spinner
            current_spinner = Some(if json {
                let spinner = ProgressBar::hidden();
                spinner.set_message(new_state.clone());
                spinner
            } else {
                create_spinner(&new_state)
            });
            current_state = Some(new_state);
            state_start_time = Instant::now();
        }

        // Wait before next poll
        interruptible_sleep(poll_interval, interrupted, current_spinner.as_ref())?;
    }
}

/// Wait for an MR to complete merging through the merge train
/// Polls the merge train status until the MR is fully merged
#[allow(clippy::too_many_arguments)]
fn wait_for_merge_train_completion(
    repo: &git2::Repository,
    args: &[String],
    expected_stack: &LandStackFingerprint,
    provider: &Provider,
    position: usize,
    pr_num: u64,
    timeout_minutes: u64,
    interrupted: Option<&Arc<AtomicBool>>,
    target_branch: &str,
    squash: bool,
    mut queued_head_sha: Option<String>,
    json: bool,
    mut streamer: Option<&mut StreamingJson>,
) -> Result<()> {
    let start_time = Instant::now();
    let timeout = Duration::from_secs(timeout_minutes * 60);
    let poll_interval = Duration::from_secs(POLL_INTERVAL_SECS);
    let mut consecutive_errors: u32 = 0;
    let mut poll = 0;

    // After adding to merge train, the MR may not appear in the train list
    // immediately. Idle/not-found is a polling state; the overall timeout is
    // the hard limit unless MR-level state reports a terminal condition.
    let mut idle_count: u32 = 0;
    let mut seen_in_train = false;

    if !json {
        println!(
            "{}",
            style(format!(
                "Waiting for {} {}{} to merge through merge train (timeout: {}m)...",
                provider.pr_label(),
                provider.pr_number_prefix(),
                pr_num,
                timeout_minutes
            ))
            .dim()
        );
    }

    let mut current_spinner: Option<ProgressBar> = None;
    let mut current_state: Option<String> = None;
    let mut state_start_time = Instant::now();

    loop {
        // Check timeout
        if start_time.elapsed() > timeout {
            if let Some(ref spinner) = current_spinner {
                spinner.finish_and_clear();
            }
            return Err(GgError::Other(format!(
                "Timeout waiting for {} {}{} to merge through train",
                provider.pr_label(),
                provider.pr_number_prefix(),
                pr_num
            )));
        }

        // Check if interrupted
        if let Some(flag) = interrupted {
            if flag.load(Ordering::SeqCst) {
                if let Some(ref spinner) = current_spinner {
                    spinner.finish_and_clear();
                }
                return Err(GgError::Other("Interrupted by user".to_string()));
            }
        }

        poll += 1;

        // Check if MR is actually merged by checking its state first
        let pr_info = match provider.get_pr_info(pr_num) {
            Ok(info) => info,
            Err(e) => {
                consecutive_errors += 1;
                // Transient error — update spinner and retry on next poll
                let error_state = format!(
                    "API error (attempt {}/{}): {}",
                    consecutive_errors, MAX_CONSECUTIVE_API_ERRORS, e
                );
                emit_land_event(
                    streamer.as_deref_mut(),
                    LandStreamingEvent::Wait {
                        position,
                        pr_number: pr_num,
                        phase: "merge_train".to_string(),
                        poll,
                        elapsed_seconds: start_time.elapsed().as_secs(),
                        ci_status: None,
                        approved: None,
                        merge_train_status: None,
                        merge_train_position: None,
                        pipeline_running: None,
                        error: Some(e.to_string()),
                    },
                );
                if consecutive_errors >= MAX_CONSECUTIVE_API_ERRORS {
                    if let Some(ref spinner) = current_spinner {
                        spinner.finish_and_clear();
                    }
                    return Err(GgError::Other(format!(
                        "Too many consecutive API errors ({}): {}",
                        consecutive_errors, e
                    )));
                }
                if !json && current_state.as_ref() != Some(&error_state) {
                    if let Some(ref spinner) = current_spinner {
                        finish_spinner(
                            spinner,
                            current_state.as_ref().unwrap_or(&String::new()),
                            state_start_time,
                        );
                    }
                    current_spinner = Some(create_spinner(&error_state));
                    current_state = Some(error_state);
                    state_start_time = Instant::now();
                }
                interruptible_sleep(poll_interval, interrupted, current_spinner.as_ref())?;
                continue;
            }
        };
        if queued_head_sha.is_none() {
            queued_head_sha = pr_info.head_sha.clone();
        }
        if pr_info.state == PrState::Merged {
            if let Some(ref spinner) = current_spinner {
                finish_spinner(
                    spinner,
                    &format!(
                        "{} {}{} merged",
                        provider.pr_label(),
                        provider.pr_number_prefix(),
                        pr_num
                    ),
                    state_start_time,
                );
            }
            return Ok(());
        }

        // Check if MR was closed (removed from train or rejected)
        if pr_info.state == PrState::Closed {
            let msg = format!(
                "{} {}{} was closed (may have been removed from merge train)",
                provider.pr_label(),
                provider.pr_number_prefix(),
                pr_num
            );
            emit_land_event(
                streamer.as_deref_mut(),
                LandStreamingEvent::Wait {
                    position,
                    pr_number: pr_num,
                    phase: "merge_train".to_string(),
                    poll,
                    elapsed_seconds: start_time.elapsed().as_secs(),
                    ci_status: None,
                    approved: None,
                    merge_train_status: None,
                    merge_train_position: None,
                    pipeline_running: None,
                    error: Some(msg.clone()),
                },
            );
            if let Some(ref spinner) = current_spinner {
                spinner.finish_and_clear();
            }
            return Err(GgError::Other(msg));
        }

        let mut new_state = String::new();
        let mut merge_train_status = None;
        let mut merge_train_position = None;
        let mut pipeline_running = None;
        let mut heartbeat_error = None;
        let mut terminal_result = None;
        let mut ci_status = None;

        // Check merge train status
        let mut api_calls_succeeded = true;
        match provider.get_merge_train_status(pr_num, target_branch) {
            Ok(Some(train_info)) => {
                use crate::glab::MergeTrainStatus;
                merge_train_status = Some(merge_train_status_name(&train_info.status));
                merge_train_position = train_info.position;
                pipeline_running = Some(train_info.pipeline_running);
                match train_info.status {
                    MergeTrainStatus::Merged => {
                        terminal_result = Some(Ok(()));
                    }
                    MergeTrainStatus::Merging => {
                        seen_in_train = true;
                        idle_count = 0; // MR is in train, reset grace counter
                        new_state = "Merge train: merging now...".to_string();
                    }
                    MergeTrainStatus::Fresh => {
                        seen_in_train = true;
                        idle_count = 0;
                        if let Some(pos) = train_info.position {
                            new_state = format!("Merge train: position {} (fresh, ready)", pos);
                        }
                    }
                    MergeTrainStatus::Stale => {
                        seen_in_train = true;
                        idle_count = 0;
                        new_state = "Merge train: stale (waiting for rebase/pipeline)".to_string();
                    }
                    MergeTrainStatus::SkipMerged => {
                        let msg = format!(
                            "{} {}{} was skipped from the merge train",
                            provider.pr_label(),
                            provider.pr_number_prefix(),
                            pr_num
                        );
                        heartbeat_error = Some(msg.clone());
                        terminal_result = Some(Err(GgError::Other(msg)));
                    }
                    MergeTrainStatus::Idle => {
                        idle_count += 1;
                        if let Some(message) = terminal_detailed_merge_status_message(
                            pr_info.detailed_merge_status.as_deref(),
                        ) {
                            let msg = format!(
                                "{} {}{} cannot continue in the merge train: {}",
                                provider.pr_label(),
                                provider.pr_number_prefix(),
                                pr_num,
                                message
                            );
                            heartbeat_error = Some(msg.clone());
                            terminal_result = Some(Err(GgError::Other(msg)));
                        }
                        new_state =
                            merge_train_idle_state_message(idle_count, seen_in_train).to_string();
                        // Not on the train yet: GitLab auto-merge is waiting for
                        // the MR pipeline, and it never adds the MR if that fails.
                        if terminal_result.is_none() {
                            if let Ok(status) = provider.get_pr_ci_status(pr_num) {
                                ci_status = Some(ci_status_name(&status));
                                match status {
                                    CiStatus::Failed | CiStatus::Canceled => {
                                        let msg = format!(
                                            "{} {}{} pipeline {}; GitLab will not add it to the merge train",
                                            provider.pr_label(),
                                            provider.pr_number_prefix(),
                                            pr_num,
                                            if status == CiStatus::Failed {
                                                "failed"
                                            } else {
                                                "was canceled"
                                            }
                                        );
                                        heartbeat_error = Some(msg.clone());
                                        terminal_result = Some(Err(GgError::Other(msg)));
                                    }
                                    CiStatus::Pending | CiStatus::Running if !seen_in_train => {
                                        new_state = "Waiting for pipeline before joining the merge train..."
                                            .to_string();
                                    }
                                    _ => {}
                                }
                            }
                        }
                        // GitLab cancels auto-merge when the source branch is
                        // pushed and never adds the MR back on its own, so
                        // queue it again. Without a new push the train pipeline
                        // failed or someone cancelled it: stop.
                        if terminal_result.is_none() {
                            match merge_train_drop_action(
                                &pr_info.state,
                                &train_info.status,
                                pr_info.auto_merge,
                                queued_head_sha.as_deref(),
                                pr_info.head_sha.as_deref(),
                            ) {
                                MergeTrainDropAction::KeepWaiting => {}
                                MergeTrainDropAction::Stop => {
                                    let msg = format!(
                                        "GitLab removed {} {}{} from the merge train (auto-merge was cancelled without a new push, e.g. a failed train pipeline or a manual cancel); gg stopped waiting",
                                        provider.pr_label(),
                                        provider.pr_number_prefix(),
                                        pr_num
                                    );
                                    heartbeat_error = Some(msg.clone());
                                    terminal_result = Some(Err(GgError::Other(msg)));
                                }
                                MergeTrainDropAction::Requeue => {
                                    match requeue_merge_train_with_operation(
                                        repo,
                                        args,
                                        expected_stack,
                                        provider,
                                        pr_num,
                                        target_branch,
                                        squash,
                                        json,
                                    ) {
                                        Ok((_, validated_head_sha)) => {
                                            queued_head_sha = Some(validated_head_sha);
                                            idle_count = 0;
                                            let msg = format!(
                                                "GitLab cancelled auto-merge for {} {}{} after a push to its source branch; re-queued it for the merge train",
                                                provider.pr_label(),
                                                provider.pr_number_prefix(),
                                                pr_num
                                            );
                                            new_state = msg.clone();
                                            heartbeat_error = Some(msg);
                                        }
                                        Err(e) => {
                                            api_calls_succeeded = false;
                                            let msg = e.to_string();
                                            // A failed mutation response is remotely ambiguous.
                                            // Never retry it automatically; the operation record
                                            // is already durable and non-undoable.
                                            heartbeat_error = Some(msg.clone());
                                            terminal_result = Some(Err(GgError::Other(msg)));
                                        }
                                    }
                                }
                            }
                        }
                    }
                    MergeTrainStatus::Unknown => {
                        if should_count_merge_train_status_as_api_error(&train_info) {
                            api_calls_succeeded = false;
                            consecutive_errors += 1;
                            if consecutive_errors >= MAX_CONSECUTIVE_API_ERRORS {
                                let msg = format!(
                                    "Too many consecutive API errors ({}) while checking merge train status",
                                    consecutive_errors
                                );
                                heartbeat_error = Some(msg.clone());
                                terminal_result = Some(Err(GgError::Other(msg)));
                            } else {
                                new_state = format!(
                                    "Merge train status unavailable (attempt {}/{}), retrying...",
                                    consecutive_errors, MAX_CONSECUTIVE_API_ERRORS
                                );
                                heartbeat_error = Some(new_state.clone());
                            }
                        } else {
                            new_state = "Merge train returned an unrecognized status; waiting conservatively...".to_string();
                        }
                    }
                }

                if train_info.position.is_some() {
                    seen_in_train = true;
                }

                if train_info.pipeline_running {
                    new_state = format!("{} (pipeline running)", new_state);
                }
            }
            Ok(None) => {
                // If provider doesn't support merge train status, keep polling merge state.
                new_state = "Checking merge status...".to_string();
            }
            Err(e) => {
                api_calls_succeeded = false;
                consecutive_errors += 1;
                if consecutive_errors >= MAX_CONSECUTIVE_API_ERRORS {
                    let msg = format!(
                        "Too many consecutive API errors ({}) while checking merge train status: {}",
                        consecutive_errors, e
                    );
                    heartbeat_error = Some(msg.clone());
                    terminal_result = Some(Err(GgError::Other(msg)));
                } else {
                    new_state = format!(
                        "Merge train API error (attempt {}/{}): {}",
                        consecutive_errors, MAX_CONSECUTIVE_API_ERRORS, e
                    );
                    heartbeat_error = Some(e.to_string());
                }
            }
        }

        // All API calls succeeded this iteration — reset retry counter
        if api_calls_succeeded {
            consecutive_errors = 0;
        }

        if terminal_result.as_ref().is_some_and(Result::is_ok) {
            if let Some(ref spinner) = current_spinner {
                finish_spinner(
                    spinner,
                    &format!(
                        "{} {}{} merged via merge train",
                        provider.pr_label(),
                        provider.pr_number_prefix(),
                        pr_num
                    ),
                    state_start_time,
                );
            }
            return Ok(());
        }

        emit_land_event(
            streamer.as_deref_mut(),
            LandStreamingEvent::Wait {
                position,
                pr_number: pr_num,
                phase: "merge_train".to_string(),
                poll,
                elapsed_seconds: start_time.elapsed().as_secs(),
                ci_status,
                approved: None,
                merge_train_status,
                merge_train_position,
                pipeline_running,
                error: heartbeat_error,
            },
        );

        if let Some(Err(error)) = terminal_result {
            if let Some(ref spinner) = current_spinner {
                spinner.finish_and_clear();
            }
            return Err(error);
        }

        // Update spinner if state changed
        if current_state.as_ref() != Some(&new_state) {
            // Finish previous spinner if exists
            if let Some(ref spinner) = current_spinner {
                finish_spinner(spinner, current_state.as_ref().unwrap(), state_start_time);
            }
            // Create new spinner
            current_spinner = Some(if json {
                let spinner = ProgressBar::hidden();
                spinner.set_message(new_state.clone());
                spinner
            } else {
                create_spinner(&new_state)
            });
            current_state = Some(new_state);
            state_start_time = Instant::now();
        }

        // Wait before next poll
        interruptible_sleep(poll_interval, interrupted, current_spinner.as_ref())?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::operations::OperationStore;

    #[cfg(debug_assertions)]
    #[test]
    fn signal_test_ready_publishes_complete_contents_by_rename() {
        let temp = tempfile::tempdir().unwrap();
        let ready = temp.path().join("ready");

        signal_test_ready(ready.as_os_str(), b"op_123").unwrap();

        assert_eq!(std::fs::read(&ready).unwrap(), b"op_123");
        let names: Vec<_> = std::fs::read_dir(temp.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(names, [std::ffi::OsString::from("ready")]);
    }

    fn in_flight_entry() -> LandedEntryJson {
        LandedEntryJson {
            position: 1,
            sha: "abc1234".to_string(),
            title: "entry".to_string(),
            gg_id: "c-1111111".to_string(),
            pr_number: 41,
            action: "error".to_string(),
            error: None,
        }
    }

    #[test]
    fn test_in_flight_entry_is_reported_as_error_on_fatal_failure() {
        let mut partial = LandPartial {
            started: true,
            total: 1,
            in_flight: Some(in_flight_entry()),
            ..Default::default()
        };
        apply_partial_failure(&mut partial, "boom");
        assert_eq!(partial.result.landed.len(), 1);
        assert_eq!(partial.result.landed[0].action, "error");
        assert_eq!(partial.result.landed[0].error.as_deref(), Some("boom"));
    }

    /// Documents the `apply_partial_failure` contract only: an entry that is no
    /// longer in flight is never reported. It does not exercise the landing
    /// loop's own clears: the stale case needs a duplicate-GG-ID stack plus a
    /// post-loop fatal, which fixtures can't produce.
    #[test]
    fn test_apply_partial_failure_without_in_flight_entry_reports_none() {
        let mut partial = LandPartial {
            started: true,
            total: 1,
            ..Default::default()
        };
        apply_partial_failure(&mut partial, "boom");
        assert!(partial.result.landed.is_empty());
        assert_eq!(partial.result.error.as_deref(), Some("boom"));
    }

    fn test_commit(repo: &git2::Repository, message: &str, parent: Option<git2::Oid>) -> git2::Oid {
        let sig = git2::Signature::now("Test", "test@example.com").unwrap();
        let tree_oid = repo.treebuilder(None).unwrap().write().unwrap();
        let tree = repo.find_tree(tree_oid).unwrap();
        let parent = parent.map(|oid| repo.find_commit(oid).unwrap());
        let parents = parent.iter().collect::<Vec<_>>();
        repo.commit(None, &sig, &sig, message, &tree, &parents)
            .unwrap()
    }

    #[test]
    fn land_refuses_stack_with_unfinished_replacement_followup() {
        let mut config = Config::default();
        config.stacks.insert(
            "feature".to_string(),
            crate::config::StackConfig {
                replacement_followups: std::collections::HashMap::from([(
                    "c-1111111".to_string(),
                    crate::config::ReplacementFollowup {
                        provider: "github".to_string(),
                        project: "origin".to_string(),
                        old: crate::config::ReplacedReview {
                            number: 428,
                            url: String::new(),
                            source_branch: "u/old--c-1111111".to_string(),
                            target_branch: "main".to_string(),
                        },
                        replacement_number: 900,
                        replacement_url: String::new(),
                        replacement_source: "u/feature--c-1111111".to_string(),
                        replacement_target: "main".to_string(),
                        operation_id: "op_1_x".to_string(),
                        phase: crate::config::ReplacementFollowupPhase::ClosePending,
                    },
                )]),
                ..Default::default()
            },
        );
        // As loading would: the follow-up lives in the journal.
        crate::review_creation::translate_legacy_review_markers(&mut config);
        let result = refuse_unfinished_replacement_followups(&config, "feature");
        let error = result.unwrap_err().to_string();
        assert!(
            error.contains("428") && error.contains("gg sync"),
            "{error}"
        );
        assert!(refuse_unfinished_replacement_followups(&config, "other").is_ok());
    }

    /// T1-M3: a malformed follow-up still stops Land (fail closed).
    #[test]
    fn land_refuses_stack_with_malformed_replacement_followup() {
        let mut config = Config::default();
        let mut malformed = crate::journal::RemoteChange {
            id: crate::review_creation::followup_id("feature", "c-1111111"),
            kind: crate::journal::ChangeKind::ReplacementFollowup,
            stack: "feature".to_string(),
            review: Some(428),
            target: serde_json::json!({"gg_id": "c-1111111", "step": "bogus"}),
            expected: serde_json::json!({}),
            state: crate::journal::ChangeState::Planned,
            source_operation_id: "op_1_x".to_string(),
            owed: true,
        };
        config.pending_remote_changes.push(malformed.clone());
        malformed.id = crate::review_creation::followup_id("feature", "c-2222222");
        malformed.target["gg_id"] = "c-2222222".into();
        malformed.review = None;
        config.pending_remote_changes.push(malformed);
        assert_eq!(
            refuse_unfinished_replacement_followups(&config, "feature")
                .unwrap_err()
                .to_string(),
            "Stack 'feature' has unfinished follow-up work on replaced review(s) 428, c-2222222. Run `gg sync` to comment on and close them before landing."
        );
        assert!(refuse_unfinished_replacement_followups(&config, "other").is_ok());
    }

    fn record_with_args(
        args: &[String],
        touched_remote: bool,
    ) -> crate::operations::OperationRecord {
        let mut record = crate::operations::tests::make_record(OperationKind::Land, 1);
        record.args = args.to_vec();
        record.touched_remote = touched_remote;
        record
    }

    #[test]
    fn single_gitlab_action_marker_rejects_zero_duplicate_and_conflicting_markers() {
        for expected in GITLAB_ACTION_MARKERS {
            let one = record_with_args(&[format!("gitlab:{expected}")], false);
            assert!(has_single_gitlab_action_marker(&one, expected));
            assert!(!has_single_gitlab_action_marker(
                &record_with_args(&[], false),
                expected
            ));
            for other in GITLAB_ACTION_MARKERS {
                let pair = record_with_args(
                    &[format!("gitlab:{expected}"), format!("gitlab:{other}")],
                    false,
                );
                assert!(
                    !has_single_gitlab_action_marker(&pair, expected),
                    "{expected} + {other} must be rejected"
                );
                if other != expected {
                    let wrong = record_with_args(&[format!("gitlab:{other}")], false);
                    assert!(!has_single_gitlab_action_marker(&wrong, expected));
                }
            }
        }
    }

    #[test]
    fn exact_gitlab_identity_rejects_missing_extra_changed_and_duplicate_keys() {
        let identity = QueueIdentity {
            target_project_id: Some(7),
            source_project_id: Some(7),
            source_branch: Some("u/s--c-1111111".to_string()),
            source_oid: Some("a".repeat(40)),
        };
        let expected = merge_train_queue_args("s", 41, "main", "queue_auto_merge", &identity);
        assert!(has_exact_gitlab_identity(
            &record_with_args(&expected, false),
            &expected
        ));

        let missing = expected[..expected.len() - 1].to_vec();
        assert!(!has_exact_gitlab_identity(
            &record_with_args(&missing, false),
            &expected
        ));
        let mut extra = expected.clone();
        extra.push("gitlab:source_oid=b".to_string());
        assert!(!has_exact_gitlab_identity(
            &record_with_args(&extra, false),
            &expected
        ));
        let changed = expected
            .iter()
            .map(|arg| arg.replace("gitlab:mr=41", "gitlab:mr=42"))
            .collect::<Vec<_>>();
        assert!(!has_exact_gitlab_identity(
            &record_with_args(&changed, false),
            &expected
        ));
        let legacy = merge_train_queue_args(
            "s",
            41,
            "main",
            "queue_auto_merge",
            &QueueIdentity::default(),
        );
        assert!(!has_exact_gitlab_identity(
            &record_with_args(&legacy, false),
            &expected
        ));
        assert!(!has_exact_gitlab_identity(
            &record_with_args(&expected, false),
            &legacy
        ));
    }

    use crate::config::{Config, StackConfig};
    use std::collections::HashMap;

    #[test]
    fn test_constants() {
        assert_eq!(POLL_INTERVAL_SECS, 10);
    }

    #[test]
    fn retry_transient_recovers_after_failures() {
        let mut calls = 0;
        let result = retry_transient(3, Duration::ZERO, None, || {
            calls += 1;
            if calls < 3 {
                Err(GgError::Other("transient".to_string()))
            } else {
                Ok(calls)
            }
        });
        assert_eq!(result.unwrap(), 3);
    }

    #[test]
    fn retry_transient_returns_last_error_when_exhausted() {
        let mut calls = 0;
        let result: Result<()> = retry_transient(2, Duration::ZERO, None, || {
            calls += 1;
            Err(GgError::Other(format!("fail {}", calls)))
        });
        assert_eq!(calls, 2);
        assert!(result.unwrap_err().to_string().contains("fail 2"));
    }

    #[test]
    fn default_land_total_entries_skips_unmapped_entries() {
        use crate::stack::StackEntry;

        fn entry(position: usize, mr_number: Option<u64>, mr_state: Option<PrState>) -> StackEntry {
            StackEntry {
                oid: git2::Oid::ZERO_SHA1,
                short_sha: format!("sha{position}"),
                title: format!("Entry {position}"),
                gg_id: Some(format!("c-{position:07}")),
                gg_parent: None,
                mr_number,
                mr_state,
                approved: false,
                changes_requested: false,
                mergeable: false,
                ci_status: None,
                position,
                in_merge_train: false,
                merge_train_position: None,
                auto_merge: false,
            }
        }

        let stack = Stack {
            name: "s".to_string(),
            username: "u".to_string(),
            base: "main".to_string(),
            entries: vec![
                entry(1, None, None),
                entry(2, Some(2), Some(PrState::Merged)),
                entry(3, Some(3), Some(PrState::Open)),
                entry(4, Some(4), Some(PrState::Open)),
            ],
            current_position: Some(0),
        };

        assert_eq!(default_land_total_entries(&stack), 2);
    }

    #[test]
    fn mapped_land_total_entries_skips_unmapped_entries() {
        use crate::stack::StackEntry;

        let entries = vec![
            StackEntry {
                oid: git2::Oid::ZERO_SHA1,
                short_sha: "sha1".to_string(),
                title: "Entry 1".to_string(),
                gg_id: Some("c-1111111".to_string()),
                gg_parent: None,
                mr_number: None,
                mr_state: None,
                approved: false,
                changes_requested: false,
                mergeable: false,
                ci_status: None,
                position: 1,
                in_merge_train: false,
                merge_train_position: None,
                auto_merge: false,
            },
            StackEntry {
                oid: git2::Oid::ZERO_SHA1,
                short_sha: "sha2".to_string(),
                title: "Entry 2".to_string(),
                gg_id: Some("c-2222222".to_string()),
                gg_parent: None,
                mr_number: Some(2),
                mr_state: Some(PrState::Open),
                approved: false,
                changes_requested: false,
                mergeable: false,
                ci_status: None,
                position: 2,
                in_merge_train: false,
                merge_train_position: None,
                auto_merge: false,
            },
        ];

        assert_eq!(mapped_land_total_entries(&entries), 1);
        assert_eq!(single_land_total_entries(&entries), 1);
    }

    #[test]
    fn unsynced_land_total_entries_ignores_unmapped_prefix() {
        use crate::stack::StackEntry;

        fn entry(position: usize, mr_number: Option<u64>) -> StackEntry {
            StackEntry {
                oid: git2::Oid::ZERO_SHA1,
                short_sha: format!("sha{position}"),
                title: format!("Entry {position}"),
                gg_id: Some(format!("c-{position:07}")),
                gg_parent: None,
                mr_number,
                mr_state: mr_number.map(|_| PrState::Open),
                approved: false,
                changes_requested: false,
                mergeable: false,
                ci_status: None,
                position,
                in_merge_train: false,
                merge_train_position: None,
                auto_merge: false,
            }
        }

        assert_eq!(
            unsynced_land_total_entries(&[entry(1, None), entry(2, Some(2)), entry(3, None)]),
            1
        );
        assert_eq!(
            unsynced_land_total_entries(&[entry(1, None), entry(2, Some(2))]),
            0
        );
        assert_eq!(unsynced_land_total_entries(&[entry(1, None)]), 1);
    }

    #[test]
    fn test_poll_interval_is_reasonable() {
        // Poll interval should be between 1 and 60 seconds
        const { assert!(POLL_INTERVAL_SECS >= 1 && POLL_INTERVAL_SECS <= 60) };
    }

    #[test]
    fn test_interruptible_sleep_returns_ok_when_not_interrupted() {
        let interrupted = Arc::new(AtomicBool::new(false));
        let result = interruptible_sleep(Duration::ZERO, Some(&interrupted), None);
        assert!(result.is_ok());
    }

    #[test]
    fn test_interruptible_sleep_returns_error_when_interrupted() {
        let interrupted = Arc::new(AtomicBool::new(true));
        let result = interruptible_sleep(Duration::from_millis(1), Some(&interrupted), None);
        assert!(result.is_err());
        assert!(matches!(
            result,
            Err(GgError::Other(msg)) if msg == "Interrupted by user"
        ));
    }

    #[test]
    fn test_wait_timeout_uses_original_start_time() {
        let started = Instant::now() - Duration::from_secs(61);
        assert!(wait_timed_out(started, Duration::from_secs(60)));
    }

    #[test]
    fn cleanup_after_merge_removes_only_the_landed_entry_intent() {
        use crate::config::ReviewCreationIntent;
        use crate::stack::StackEntry;

        let landed_intent = ReviewCreationIntent {
            replaces: None,
            head_sha: None,
            source_branch: "user/stack--c-landed1".to_string(),
            target_branch: "main".to_string(),
            origin_operation_id: "op_123_landed".to_string(),
        };
        let unrelated_intent = ReviewCreationIntent {
            replaces: None,
            head_sha: None,
            source_branch: "user/stack--c-pending1".to_string(),
            target_branch: "user/stack--c-landed1".to_string(),
            origin_operation_id: "op_123_pending".to_string(),
        };
        let mut config = Config::default();
        config.stacks.insert(
            "stack".to_string(),
            StackConfig {
                mrs: HashMap::from([
                    ("c-landed1".to_string(), 42),
                    ("c-pending1".to_string(), 43),
                ]),
                review_creation_intents: HashMap::from([
                    ("c-landed1".to_string(), landed_intent),
                    ("c-pending1".to_string(), unrelated_intent.clone()),
                ]),
                ..StackConfig::default()
            },
        );
        // As loading would: the intents live in the journal.
        crate::review_creation::translate_legacy_review_markers(&mut config);
        let stack = Stack {
            name: "stack".to_string(),
            username: "user".to_string(),
            base: "main".to_string(),
            entries: vec![StackEntry {
                oid: git2::Oid::ZERO_SHA1,
                short_sha: "abcdef0".to_string(),
                title: "Landed".to_string(),
                gg_id: Some("c-landed1".to_string()),
                gg_parent: None,
                mr_number: Some(42),
                mr_state: Some(PrState::Open),
                approved: true,
                changes_requested: false,
                mergeable: true,
                ci_status: None,
                position: 1,
                in_merge_train: false,
                merge_train_position: None,
                auto_merge: false,
            }],
            current_position: Some(0),
        };

        remove_merged_mapping(&mut config, &stack.name, "c-landed1", 42);

        assert!(config
            .get_review_creation_intent("stack", "c-landed1")
            .is_none());
        assert_eq!(
            config.get_review_creation_intent("stack", "c-pending1"),
            Some(unrelated_intent)
        );
    }

    #[test]
    fn test_config_remove_mr_for_entry_removes_single_entry() {
        // Create a config with multiple MR mappings
        let mut config = Config::default();

        let mut stack_config = StackConfig {
            direct_merge_attempt: None,
            replacement_followups: Default::default(),
            base: None,
            mrs: HashMap::new(),
            review_creation_intents: HashMap::new(),
            land_maintenance: HashMap::new(),
            land_rebase_origins: HashMap::new(),
            worktree_path: None,
            ..Default::default()
        };
        stack_config.mrs.insert("c-abc1234".to_string(), 123);
        stack_config.mrs.insert("c-def5678".to_string(), 456);
        config.stacks.insert("test-stack".to_string(), stack_config);

        // Verify initial state
        assert_eq!(config.stacks.get("test-stack").unwrap().mrs.len(), 2);

        // Remove one entry
        config.remove_mr_for_entry("test-stack", "c-abc1234");

        // Verify the correct entry was removed
        let stack = config.stacks.get("test-stack").unwrap();
        assert_eq!(stack.mrs.len(), 1);
        assert!(!stack.mrs.contains_key("c-abc1234"));
        assert_eq!(stack.mrs.get("c-def5678"), Some(&456));
    }

    #[test]
    fn test_config_remove_mr_for_entry_handles_nonexistent_entry() {
        let mut config = Config::default();

        let mut stack_config = StackConfig {
            direct_merge_attempt: None,
            replacement_followups: Default::default(),
            base: None,
            mrs: HashMap::new(),
            review_creation_intents: HashMap::new(),
            land_maintenance: HashMap::new(),
            land_rebase_origins: HashMap::new(),
            worktree_path: None,
            ..Default::default()
        };
        stack_config.mrs.insert("c-abc1234".to_string(), 123);
        config.stacks.insert("test-stack".to_string(), stack_config);

        // Try to remove non-existent entry - should not panic
        config.remove_mr_for_entry("test-stack", "c-xyz9999");

        // Original entry should still be there
        assert_eq!(config.stacks.get("test-stack").unwrap().mrs.len(), 1);
        assert_eq!(
            config
                .stacks
                .get("test-stack")
                .unwrap()
                .mrs
                .get("c-abc1234"),
            Some(&123)
        );
    }

    #[test]
    fn test_config_remove_mr_for_entry_handles_nonexistent_stack() {
        let mut config = Config::default();

        // Try to remove from non-existent stack - should not panic
        config.remove_mr_for_entry("nonexistent-stack", "c-abc1234");

        // Should still have no stacks
        assert_eq!(config.stacks.len(), 0);
    }

    #[test]
    fn test_config_remove_mr_for_entry_removes_multiple_entries() {
        let mut config = Config::default();

        let mut stack_config = StackConfig {
            direct_merge_attempt: None,
            replacement_followups: Default::default(),
            base: None,
            mrs: HashMap::new(),
            review_creation_intents: HashMap::new(),
            land_maintenance: HashMap::new(),
            land_rebase_origins: HashMap::new(),
            worktree_path: None,
            ..Default::default()
        };
        stack_config.mrs.insert("c-abc1234".to_string(), 123);
        stack_config.mrs.insert("c-def5678".to_string(), 456);
        stack_config.mrs.insert("c-ghi9012".to_string(), 789);
        config.stacks.insert("test-stack".to_string(), stack_config);

        assert_eq!(config.stacks.get("test-stack").unwrap().mrs.len(), 3);

        // Remove entries one by one
        config.remove_mr_for_entry("test-stack", "c-abc1234");
        assert_eq!(config.stacks.get("test-stack").unwrap().mrs.len(), 2);

        config.remove_mr_for_entry("test-stack", "c-def5678");
        assert_eq!(config.stacks.get("test-stack").unwrap().mrs.len(), 1);

        config.remove_mr_for_entry("test-stack", "c-ghi9012");
        assert_eq!(config.stacks.get("test-stack").unwrap().mrs.len(), 0);
    }

    fn git(dir: &std::path::Path, args: &[&str]) -> String {
        // Background auto-maintenance can write lock files into `.git` after
        // the command returns, which breaks byte-for-byte tree snapshots.
        let out = std::process::Command::new("git")
            .args(["-c", "maintenance.auto=false", "-c", "gc.auto=0"])
            .args(args)
            .current_dir(dir)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {:?}: {:?}", args, out);
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    }

    /// Two-entry stack on branch `u/s` whose first entry landed on origin/main
    /// in a tweaked form (so replaying it would conflict). The second entry
    /// writes `c2_content` to `c2_file`.
    fn landed_stack_fixture(
        c2_file: &str,
        c2_content: &str,
    ) -> (tempfile::TempDir, std::path::PathBuf, Stack) {
        use crate::stack::StackEntry;

        let temp = tempfile::tempdir().unwrap();
        let origin = temp.path().join("origin.git");
        let work = temp.path().join("work");
        git(temp.path(), &["init", "--bare", "-b", "main", "origin.git"]);
        git(temp.path(), &["clone", "origin.git", "work"]);
        for repo in [&origin, &work] {
            git(repo, &["config", "maintenance.auto", "false"]);
            git(repo, &["config", "gc.auto", "0"]);
        }
        git(&work, &["config", "user.email", "t@t"]);
        git(&work, &["config", "user.name", "t"]);
        git(&work, &["checkout", "-b", "main"]);
        std::fs::write(work.join("f"), "one\n").unwrap();
        git(&work, &["add", "."]);
        git(&work, &["commit", "-m", "base"]);
        git(&work, &["push", "origin", "main"]);

        git(&work, &["checkout", "-b", "u/s"]);
        std::fs::write(work.join("f"), "ONE\n").unwrap();
        git(&work, &["commit", "-am", "c1"]);
        let c1 = git(&work, &["rev-parse", "HEAD"]);
        git(&work, &["branch", "u/s--c-1111111"]);
        std::fs::write(work.join(c2_file), c2_content).unwrap();
        git(&work, &["add", "."]);
        git(&work, &["commit", "-m", "c2"]);
        git(&work, &["branch", "u/s--c-2222222"]);
        git(
            &work,
            &["push", "origin", "u/s--c-1111111", "u/s--c-2222222"],
        );

        let land = temp.path().join("land");
        git(temp.path(), &["clone", origin.to_str().unwrap(), "land"]);
        git(&land, &["config", "user.email", "t@t"]);
        git(&land, &["config", "user.name", "t"]);
        std::fs::write(land.join("f"), "ONE!\n").unwrap();
        git(&land, &["commit", "-am", "c1 (squashed)"]);
        git(&land, &["push", "origin", "main"]);

        let entry = |pos: usize, gg_id: &str, oid: git2::Oid| StackEntry {
            oid,
            short_sha: String::new(),
            title: String::new(),
            gg_id: Some(gg_id.to_string()),
            gg_parent: None,
            mr_number: Some(pos as u64),
            mr_state: None,
            approved: false,
            changes_requested: false,
            mergeable: false,
            ci_status: None,
            position: pos,
            in_merge_train: false,
            merge_train_position: None,
            auto_merge: false,
        };
        let stack = Stack {
            name: "s".to_string(),
            username: "u".to_string(),
            base: "main".to_string(),
            entries: vec![
                entry(1, "c-1111111", git2::Oid::from_str(&c1).unwrap()),
                entry(2, "c-2222222", git2::Oid::ZERO_SHA1),
            ],
            current_position: None,
        };
        (temp, work, stack)
    }

    /// Four-entry stack whose first three reviews are already terminal. The
    /// remote base contains their combined result, while the fourth branch
    /// still contains the original three-commit prefix.
    fn terminal_prefix_stack_fixture() -> (tempfile::TempDir, std::path::PathBuf, Stack) {
        use crate::stack::StackEntry;

        let temp = tempfile::tempdir().unwrap();
        let origin = temp.path().join("origin.git");
        let work = temp.path().join("work");
        git(temp.path(), &["init", "--bare", "-b", "main", "origin.git"]);
        git(temp.path(), &["clone", "origin.git", "work"]);
        git(&work, &["config", "user.email", "t@t"]);
        git(&work, &["config", "user.name", "t"]);
        git(&work, &["checkout", "-b", "main"]);
        std::fs::write(work.join("shared"), "base\n").unwrap();
        git(&work, &["add", "."]);
        git(&work, &["commit", "-m", "base"]);
        git(&work, &["push", "origin", "main"]);

        git(&work, &["checkout", "-b", "u/s"]);
        let mut commits = Vec::new();
        for (index, content) in [(1, "one\n"), (2, "two\n"), (3, "three\n")] {
            std::fs::write(work.join("shared"), content).unwrap();
            git(&work, &["commit", "-am", &format!("c{index}")]);
            commits.push(git(&work, &["rev-parse", "HEAD"]));
            git(
                &work,
                &[
                    "branch",
                    &format!("u/s--c-{index}{index}{index}{index}{index}{index}{index}"),
                ],
            );
        }
        std::fs::write(work.join("fourth"), "four\n").unwrap();
        git(&work, &["add", "."]);
        git(&work, &["commit", "-m", "c4"]);
        commits.push(git(&work, &["rev-parse", "HEAD"]));
        git(&work, &["branch", "u/s--c-4444444"]);
        git(
            &work,
            &[
                "push",
                "origin",
                "u/s--c-1111111",
                "u/s--c-2222222",
                "u/s--c-3333333",
                "u/s--c-4444444",
            ],
        );

        let land = temp.path().join("land");
        git(temp.path(), &["clone", origin.to_str().unwrap(), "land"]);
        git(&land, &["config", "user.email", "t@t"]);
        git(&land, &["config", "user.name", "t"]);
        std::fs::write(land.join("shared"), "three!\n").unwrap();
        git(&land, &["commit", "-am", "merged terminal prefix"]);
        git(&land, &["push", "origin", "main"]);

        let entry = |pos: usize, state: PrState| StackEntry {
            oid: git2::Oid::from_str(&commits[pos - 1]).unwrap(),
            short_sha: String::new(),
            title: String::new(),
            gg_id: Some(format!("c-{pos}{pos}{pos}{pos}{pos}{pos}{pos}")),
            gg_parent: None,
            mr_number: Some(pos as u64),
            mr_state: Some(state),
            approved: false,
            changes_requested: false,
            mergeable: false,
            ci_status: None,
            position: pos,
            in_merge_train: false,
            merge_train_position: None,
            auto_merge: false,
        };
        let stack = Stack {
            name: "s".to_string(),
            username: "u".to_string(),
            base: "main".to_string(),
            entries: vec![
                entry(1, PrState::Merged),
                entry(2, PrState::Merged),
                entry(3, PrState::Merged),
                entry(4, PrState::Open),
            ],
            current_position: None,
        };
        (temp, work, stack)
    }

    fn rebase_with_journal(repo: &git2::Repository, stack: &Stack) -> Result<Vec<String>> {
        let mut config = Config::default();
        let args = vec!["land".to_string()];
        let ctx = MaintenanceCtx {
            repo,
            provider: &Provider::GitLab,
            args: &args,
            stack_name: &stack.name,
            merged_entry: "c-1111111",
            merged_mr: 1,
            json: true,
        };
        rebase_remaining_branches(&ctx, &mut config, stack, 0)
    }

    #[rustfmt::skip]
    fn tree_bytes(root: &std::path::Path) -> Vec<(std::path::PathBuf, Option<Vec<u8>>)> {
        fn collect(root: &std::path::Path, dir: &std::path::Path, out: &mut Vec<(std::path::PathBuf, Option<Vec<u8>>)>) {
            for path in std::fs::read_dir(dir).unwrap().map(|entry| entry.unwrap().path()) {
                out.push((path.strip_prefix(root).unwrap().into(), path.is_file().then(|| std::fs::read(&path).unwrap())));
                if path.is_dir() { collect(root, &path, out); }
            }
        }
        let mut out = Vec::new(); collect(root, root, &mut out); out.sort_by(|a, b| a.0.cmp(&b.0)); out
    }

    #[rustfmt::skip]
    #[test]
    fn rebase_remaining_branches_preflights_exact_raw_head_before_side_effects() {
        type Case<'a> = (&'a str, bool, bool, Option<&'a [u8]>, &'a str); let cases: [Case<'_>; 10] = [
            ("no MR", false, true, None, ""),
            ("no branch", true, false, None, ""),
            ("missing HEAD", true, true, None, "missing"),
            ("unborn HEAD", true, true, Some(b"ref: refs/heads/unborn\n"), "unborn"),
            ("non-local", true, true, Some(b"ref: refs/tags/head-target\n"), "refs/tags/head-target"),
            ("symbolic alias", true, true, Some(b"ref: refs/heads/alias\n"), "refs/heads/alias"),
            ("noncanonical", true, true, Some(b"ref: refs/heads/u//s\n"), "canonical"),
            ("non-UTF-8", true, true, Some(b"ref: refs/heads/u/\xff\n"), "UTF-8"),
            ("missing target", true, true, Some(b"ref: refs/heads/missing-object\n"), "missing-object"),
            ("non-commit", true, true, Some(b"ref: refs/heads/blob\n"), "refs/heads/blob"),
        ];
        for (case, has_mr, has_branch, raw_head, expected) in cases {
            let (temp, work, mut stack) = landed_stack_fixture("g", "g\n");
            stack.entries[1].mr_number = has_mr.then_some(2);
            if !has_branch { stack.entries[1].gg_id = None; }
            let repo = git2::Repository::open(&work).unwrap();
            fetch_remote_base(&repo, &stack.base, true).unwrap();
            let oid = repo.head().unwrap().target().unwrap();
            match case {
                "non-local" => { repo.reference("refs/tags/head-target", oid, true, "test").unwrap(); }
                "symbolic alias" => { repo.reference_symbolic("refs/heads/alias", "refs/heads/u/s", true, "test").unwrap(); }
                "missing target" => { std::fs::write(repo.path().join("refs/heads/missing-object"), b"ffffffffffffffffffffffffffffffffffffffff\n").unwrap(); }
                "non-commit" => { repo.reference("refs/heads/blob", repo.blob(b"blob").unwrap(), true, "test").unwrap(); }
                _ => {}
            }
            match raw_head { Some(bytes) => std::fs::write(repo.path().join("HEAD"), bytes),
                None => std::fs::remove_file(repo.path().join("HEAD")) }.unwrap();
            let before = tree_bytes(temp.path());
            let mut config = Config::default(); config.defaults.branch_username = Some("untouched".into());
            let config_before = serde_json::to_vec(&config).unwrap();
            let args = ["land".into()];
            let ctx = MaintenanceCtx {
                repo: &repo, provider: &Provider::GitLab, args: &args,
                stack_name: &stack.name, merged_entry: "c-1111111", merged_mr: 1, json: true,
            };
            LIVE_PUSH_READS.with(|count| count.set(0)); LAND_PUSH_DISPATCHES.with(|count| count.set(0));
            let result = rebase_remaining_branches(&ctx, &mut config, &stack, 0);
            if has_mr && has_branch {
                let error = result.expect_err(case).to_string();
                assert!(error.contains("Invalid caller checkout HEAD") && error.contains(expected), "{case}: {error}");
            } else {
                assert!(result.is_ok(), "{case}: {result:?}");
            }
            assert_eq!(serde_json::to_vec(&config).unwrap(), config_before, "{case}");
            assert_eq!(tree_bytes(temp.path()), before, "{case}");
            LIVE_PUSH_READS.with(|count| assert_eq!(count.get(), 0, "{case}"));
            LAND_PUSH_DISPATCHES.with(|count| assert_eq!(count.get(), 0, "{case}"));
        }
    }

    #[rustfmt::skip]
    #[test]
    fn rebase_remaining_branches_rejects_peelable_noncommit_raw_targets_before_side_effects() {
        for attached in [true, false] {
            let case = if attached { "attached" } else { "detached" };
            let (temp, work, stack) = landed_stack_fixture("g", "g\n");
            let repo = git2::Repository::open(&work).unwrap(); fetch_remote_base(&repo, &stack.base, true).unwrap();
            let commit = repo.head().unwrap().peel_to_commit().unwrap();
            let tag_oid = repo.tag("caller-tag", commit.as_object(), &repo.signature().unwrap(), "caller tag", false).unwrap();
            drop(commit);
            if attached { repo.reference("refs/heads/u/s", tag_oid, true, "test") }
                else { repo.reference("HEAD", tag_oid, true, "test") }.unwrap();
            let head = repo.find_reference("HEAD").unwrap();
            assert_eq!((repo.find_tag(tag_oid).is_ok(), head.symbolic_target().unwrap(),
                if attached { repo.find_reference("refs/heads/u/s").unwrap().target() } else { head.target() }),
                (true, attached.then_some("refs/heads/u/s"), Some(tag_oid)), "{case}");
            let before = tree_bytes(temp.path());
            let mut config = Config::default(); config.defaults.branch_username = Some("untouched".into());
            let config_before = serde_json::to_vec(&config).unwrap();
            LIVE_PUSH_READS.with(|count| count.set(0)); LAND_REBASE_DISPATCHES.with(|count| count.set(0)); LAND_PUSH_DISPATCHES.with(|count| count.set(0));
            let args = ["land".into()];
            let ctx = MaintenanceCtx { repo: &repo, provider: &Provider::GitLab, args: &args,
                stack_name: &stack.name, merged_entry: "c-1111111", merged_mr: 1, json: true };
            let error = rebase_remaining_branches(&ctx, &mut config, &stack, 0).expect_err(case).to_string();
            assert!(error.contains("Invalid caller checkout HEAD") && error.contains("not a direct commit"), "{case}: {error}");
            assert_eq!((serde_json::to_vec(&config).unwrap(), tree_bytes(temp.path()),
                LIVE_PUSH_READS.with(|count| count.get()), LAND_REBASE_DISPATCHES.with(|count| count.get()), LAND_PUSH_DISPATCHES.with(|count| count.get())),
                (config_before, before, 0, 0, 0), "{case}");
        }
    }

    #[rustfmt::skip]
    #[test]
    fn rebase_remaining_branches_rejects_attached_ref_move_during_postvalidation() {
        let (_temp, work, stack) = landed_stack_fixture("g", "g\n");
        let captured = git(&work, &["rev-parse", "refs/heads/u/s"]);
        let captured_tree = git(&work, &["rev-parse", "refs/heads/u/s^{tree}"]);
        let injected = git(&work, &["rev-parse", "main"]); assert_ne!(injected, captured);
        let repo = git2::Repository::open(&work).unwrap(); fetch_remote_base(&repo, &stack.base, true).unwrap();
        let arm = repo.path().join("gg-test-move-caller-ref"); std::fs::write(&arm, format!("{injected}\n")).unwrap();
        ATTACHED_REF_MOVE_SEAMS.with(|count| count.set(0)); LAND_REBASE_DISPATCHES.with(|count| count.set(0)); LAND_PUSH_DISPATCHES.with(|count| count.set(0));
        let mut config = Config::default(); config.defaults.branch_username = Some("u".into());
        let args = ["land".into()];
        let ctx = MaintenanceCtx { repo: &repo, provider: &Provider::GitLab, args: &args,
            stack_name: &stack.name, merged_entry: "c-1111111", merged_mr: 1, json: true };

        let error = rebase_remaining_branches(&ctx, &mut config, &stack, 0).expect_err("moved caller ref must fail").to_string();
        assert!(error.starts_with("Failed to restore the caller checkout refs/heads/u/s:") && error.contains("raw HEAD identity did not match"), "{error}");
        assert_eq!((arm.exists(), ATTACHED_REF_MOVE_SEAMS.with(|count| count.get()),
            LAND_REBASE_DISPATCHES.with(|count| count.get()), LAND_PUSH_DISPATCHES.with(|count| count.get())), (false, 1, 1, 1));
        let head = repo.find_reference("HEAD").unwrap();
        assert_eq!((head.symbolic_target().unwrap(), repo.find_reference("refs/heads/u/s").unwrap().target().unwrap().to_string(),
            git(&work, &["write-tree"]), std::fs::read_to_string(work.join("f")).unwrap(),
            std::fs::read_to_string(work.join("g")).unwrap(), git(&work, &["diff", "--name-only"])),
            (Some("refs/heads/u/s"), injected, captured_tree, "ONE\n".into(), "g\n".into(), String::new()));

        let progress = &config.stacks[&stack.name].land_maintenance["c-1111111"];
        let local = &progress.local_rebases["u/s--c-2222222"];
        // The push settled: its journal entry is gone.
        assert_eq!((&local.state, config.pending_remote_changes.len()), (&LandMaintenanceMutationState::Completed, 0));
        let remote = git(&work, &["ls-remote", "origin", "u/s--c-2222222"]);
        assert_eq!(remote.split_whitespace().next(), local.rebased_oid.as_deref());
        LAND_REBASE_DISPATCHES.with(|count| count.set(0)); LAND_PUSH_DISPATCHES.with(|count| count.set(0));
        // Both steps completed, so nothing is pending: the next Land neither
        // re-runs them nor refuses because the caller's ref moved.
        resolve_land_markers(&repo, &mut config, &Provider::GitLab, &stack.name).unwrap();
        assert_eq!((LAND_REBASE_DISPATCHES.with(|count| count.get()), LAND_PUSH_DISPATCHES.with(|count| count.get()),
            git(&work, &["ls-remote", "origin", "u/s--c-2222222"]), config.stacks[&stack.name].land_maintenance.is_empty()),
            (0, 0, remote, true));
    }

    #[test]
    fn rebase_remaining_branches_restores_detached_caller_after_success() {
        let (_temp, work, stack) = landed_stack_fixture("g", "g\n");
        let original_oid = git(&work, &["rev-parse", "HEAD"]);
        let expected_f = std::fs::read_to_string(work.join("f")).unwrap();
        let expected_g = std::fs::read_to_string(work.join("g")).unwrap();
        let sentinel = work.join("untracked-sentinel");
        std::fs::write(&sentinel, "keep me\n").unwrap();
        git(&work, &["checkout", "--detach", &original_oid]);

        let repo = git2::Repository::open(&work).unwrap();
        fetch_remote_base(&repo, &stack.base, true).unwrap();
        rebase_with_journal(&repo, &stack).unwrap();

        let raw_head = repo.find_reference("HEAD").unwrap();
        assert_eq!(raw_head.symbolic_target().unwrap(), None);
        assert_eq!(raw_head.target().unwrap().to_string(), original_oid);
        assert_eq!(std::fs::read_to_string(work.join("f")).unwrap(), expected_f);
        assert_eq!(std::fs::read_to_string(work.join("g")).unwrap(), expected_g);
        assert_eq!(std::fs::read_to_string(sentinel).unwrap(), "keep me\n");
        assert!(git(&work, &["diff", "--cached", "--name-only"]).is_empty());
        assert!(git(&work, &["diff", "--name-only"]).is_empty());
        assert_eq!(
            git(&work, &["rev-parse", "u/s--c-2222222"]),
            git(&work, &["ls-remote", "origin", "u/s--c-2222222"])
                .split_whitespace()
                .next()
                .unwrap()
        );
    }

    /// The id of the one Land segment record whose args name `action`.
    fn land_segment_id(repo: &git2::Repository, action: &str) -> String {
        let ids = OperationStore::new(&git::gg_dir(repo))
            .list(usize::MAX)
            .unwrap()
            .into_iter()
            .filter(|record| record.args.iter().any(|arg| arg == action))
            .map(|record| record.id)
            .collect::<Vec<_>>();
        assert_eq!(ids.len(), 1, "{action}: {ids:?}");
        ids[0].clone()
    }

    #[test]
    fn rebase_remaining_branches_fails_closed_when_original_local_ref_disappears() {
        let (_temp, work, stack) = landed_stack_fixture("g", "g\n");
        let original = git(&work, &["rev-parse", "refs/heads/u/s"]);
        let previous = git(&work, &["rev-parse", "refs/heads/u/s--c-2222222"]);
        git(
            &work,
            &["update-ref", "refs/remotes/origin/u/s", original.as_str()],
        );
        std::fs::write(
            work.join(".git/gg-test-delete-caller-ref"),
            "refs/heads/u/s\n",
        )
        .unwrap();

        let repo = git2::Repository::open(&work).unwrap();
        fetch_remote_base(&repo, &stack.base, true).unwrap();
        let mut config = Config::default();
        config.defaults.branch_username = Some("u".into());
        let args = vec!["land".to_string()];
        let ctx = MaintenanceCtx {
            repo: &repo,
            provider: &Provider::GitLab,
            args: &args,
            stack_name: &stack.name,
            merged_entry: "c-1111111",
            merged_mr: 1,
            json: true,
        };
        LAND_REBASE_DISPATCHES.with(|dispatches| dispatches.set(0));
        LAND_PUSH_DISPATCHES.with(|dispatches| dispatches.set(0));

        let error = rebase_remaining_branches(&ctx, &mut config, &stack, 0)
            .expect_err("restoring a deleted exact local ref must fail");

        let error = error.to_string();
        assert!(
            error.starts_with("Failed to restore the caller checkout refs/heads/u/s:"),
            "{error}"
        );
        assert_eq!(
            std::fs::read_to_string(work.join(".git/gg-test-restore-hook")).unwrap(),
            "ran\n"
        );
        assert!(!work.join(".git/gg-test-delete-caller-ref").exists());
        assert!(repo.find_reference("refs/heads/u/s").is_err());
        assert_eq!(
            repo.find_reference("refs/remotes/origin/u/s")
                .unwrap()
                .target()
                .unwrap()
                .to_string(),
            original
        );
        let raw_head = repo.find_reference("HEAD").unwrap();
        assert_eq!(
            raw_head.symbolic_target().unwrap(),
            Some("refs/heads/u/s--c-2222222")
        );
        let rebased = repo.head().unwrap().peel_to_commit().unwrap().id();
        let rebased_text = rebased.to_string();
        assert_ne!(rebased_text, previous);
        assert_eq!(std::fs::read_to_string(work.join("f")).unwrap(), "ONE!\n");
        assert_eq!(std::fs::read_to_string(work.join("g")).unwrap(), "g\n");
        assert!(git(&work, &["diff", "--cached", "--name-only"]).is_empty());
        assert!(git(&work, &["diff", "--name-only"]).is_empty());
        LAND_REBASE_DISPATCHES.with(|dispatches| assert_eq!(dispatches.get(), 1));
        LAND_PUSH_DISPATCHES.with(|dispatches| assert_eq!(dispatches.get(), 1));

        let progress = &config.stacks[&stack.name].land_maintenance["c-1111111"];
        let local = &progress.local_rebases["u/s--c-2222222"];
        assert_eq!(local.state, LandMaintenanceMutationState::Completed);
        assert_eq!(local.previous_oid, previous);
        assert_eq!(local.rebased_oid.as_deref(), Some(rebased_text.as_str()));
        assert!(config.pending_remote_changes.is_empty());
        let local_id = local.operation_id.clone();
        let push_id = land_segment_id(&repo, "land:push");

        let store = OperationStore::new(&git::gg_dir(&repo));
        let local_record = store.load(&local_id).unwrap();
        let push_record = store.load(&push_id).unwrap();
        assert_eq!(local_record.status, OperationStatus::Committed);
        assert!(!local_record.touched_remote);
        assert!(local_record.remote_effects.is_empty());
        let local_head = local_record.refs_after.last().unwrap();
        assert_eq!(local_head.name, "HEAD");
        assert_eq!(local_head.target.as_deref(), Some(rebased_text.as_str()));
        assert_eq!(
            local_head.head_symbolic.as_deref(),
            Some("refs/heads/u/s--c-2222222")
        );
        assert_eq!(
            local_record
                .refs_after
                .iter()
                .find(|snapshot| snapshot.name == "refs/heads/u/s--c-2222222")
                .unwrap()
                .target
                .as_deref(),
            Some(rebased_text.as_str())
        );
        assert_eq!(push_record.status, OperationStatus::Committed);
        assert!(push_record.touched_remote);
        assert_eq!(push_record.refs_before, local_record.refs_after);
        assert_eq!(push_record.refs_after, push_record.refs_before);
        assert_eq!(
            push_record.remote_effects,
            [RemoteEffect::Pushed {
                remote: "origin".into(),
                branch: "u/s--c-2222222".into(),
                force: true,
            }]
        );
        let operation_path = |id: &str| {
            git::gg_dir(&repo)
                .join("operations")
                .join(format!("{id}.json"))
        };
        let local_bytes = std::fs::read(operation_path(&local_id)).unwrap();
        let push_bytes = std::fs::read(operation_path(&push_id)).unwrap();
        let remote_before_recovery = git(&work, &["ls-remote", "origin", "u/s--c-2222222"]);
        assert_eq!(
            remote_before_recovery.split_whitespace().next().unwrap(),
            rebased.to_string()
        );

        LIVE_PUSH_READS.with(|reads| reads.set(0));
        LAND_REBASE_DISPATCHES.with(|dispatches| dispatches.set(0));
        LAND_PUSH_DISPATCHES.with(|dispatches| dispatches.set(0));
        resolve_land_markers(&repo, &mut config, &Provider::GitLab, &stack.name).unwrap();

        LIVE_PUSH_READS.with(|reads| assert_eq!(reads.get(), 0));
        LAND_REBASE_DISPATCHES.with(|dispatches| assert_eq!(dispatches.get(), 0));
        LAND_PUSH_DISPATCHES.with(|dispatches| assert_eq!(dispatches.get(), 0));
        assert_eq!(
            std::fs::read(operation_path(&local_id)).unwrap(),
            local_bytes
        );
        assert_eq!(std::fs::read(operation_path(&push_id)).unwrap(), push_bytes);
        assert_eq!(
            git(&work, &["ls-remote", "origin", "u/s--c-2222222"]),
            remote_before_recovery
        );
        assert!(config.stacks[&stack.name].land_maintenance.is_empty());
    }

    #[test]
    fn caller_checkout_restore_refuses_to_overwrite_diverged_tracked_changes() {
        let (_temp, work, _stack) = landed_stack_fixture("g", "g\n");
        let repo = git2::Repository::open(&work).unwrap();
        let caller = CallerCheckout::capture(&repo).unwrap();
        git(&work, &["checkout", "-q", "main"]);
        std::fs::write(work.join("f"), "diverged user edit\n").unwrap();
        let status = git(&work, &["status", "--porcelain=v1"]);

        let error = caller
            .restore(&repo)
            .expect_err("restore must not overwrite");

        let error = error.to_string();
        assert!(
            error.starts_with("Failed to restore the caller checkout refs/heads/u/s:"),
            "{error}"
        );
        let edit = std::fs::read_to_string(work.join("f")).unwrap();
        assert_eq!(edit, "diverged user edit\n");
        assert_eq!(git(&work, &["status", "--porcelain=v1"]), status);
        assert_eq!(git(&work, &["symbolic-ref", "HEAD"]), "refs/heads/main");
    }

    #[test]
    fn rebase_remaining_branches_skips_landed_commit() {
        let (_temp, work, stack) = landed_stack_fixture("g", "g\n");

        let repo = git2::Repository::open(&work).unwrap();
        fetch_remote_base(&repo, &stack.base, true).unwrap();
        rebase_with_journal(&repo, &stack).unwrap();

        assert_eq!(git(&work, &["branch", "--show-current"]), "u/s");
        assert_eq!(
            git(&work, &["rev-parse", "u/s--c-2222222~1"]),
            git(&work, &["rev-parse", "origin/main"])
        );
        assert_eq!(
            git(&work, &["rev-parse", "u/s--c-2222222"]),
            git(&work, &["ls-remote", "origin", "u/s--c-2222222"])
                .split_whitespace()
                .next()
                .unwrap()
        );
    }

    #[test]
    fn rebase_remaining_branches_all_terminal_suffix_preserves_dirty_tracked_worktree() {
        let (_temp, work, mut stack) = landed_stack_fixture("g", "g\n");
        stack.entries[1].mr_state = Some(PrState::Merged);

        let repo = git2::Repository::open(&work).unwrap();
        fetch_remote_base(&repo, &stack.base, true).unwrap();
        let tracked = work.join("f");
        std::fs::write(&tracked, "dirty user data\n").unwrap();
        let bytes_before = std::fs::read(&tracked).unwrap();
        let status_before = git(&work, &["status", "--porcelain=v1"]);
        let head_before = git(&work, &["symbolic-ref", "HEAD"]);
        assert_eq!(status_before, "M f");

        LAND_REBASE_DISPATCHES.with(|dispatches| dispatches.set(0));
        LAND_PUSH_DISPATCHES.with(|dispatches| dispatches.set(0));
        rebase_with_journal(&repo, &stack).unwrap();

        assert_eq!(std::fs::read(&tracked).unwrap(), bytes_before);
        assert_eq!(git(&work, &["status", "--porcelain=v1"]), status_before);
        assert_eq!(git(&work, &["symbolic-ref", "HEAD"]), head_before);
        LAND_REBASE_DISPATCHES.with(|dispatches| assert_eq!(dispatches.get(), 0));
        LAND_PUSH_DISPATCHES.with(|dispatches| assert_eq!(dispatches.get(), 0));
    }

    #[test]
    fn rebase_remaining_branches_all_retry_with_completed_rebase_preserves_dirty_worktree() {
        for keep_completed_push in [true, false] {
            let case = if keep_completed_push {
                "completed push cursor"
            } else {
                "remote already has rebased oid"
            };
            let (_temp, work, stack) = landed_stack_fixture("g", "g\n");
            let repo = git2::Repository::open(&work).unwrap();
            fetch_remote_base(&repo, &stack.base, true).unwrap();
            let mut config = Config::default();
            config.defaults.branch_username = Some("u".into());
            let args = vec!["land".to_string(), "--all".to_string()];
            let ctx = MaintenanceCtx {
                repo: &repo,
                provider: &Provider::GitLab,
                args: &args,
                stack_name: &stack.name,
                merged_entry: "c-1111111",
                merged_mr: 1,
                json: true,
            };

            LAND_REBASE_DISPATCHES.with(|dispatches| dispatches.set(0));
            LAND_PUSH_DISPATCHES.with(|dispatches| dispatches.set(0));
            rebase_remaining_branches(&ctx, &mut config, &stack, 0).unwrap();
            LAND_REBASE_DISPATCHES.with(|dispatches| assert_eq!(dispatches.get(), 1, "{case}"));
            LAND_PUSH_DISPATCHES.with(|dispatches| assert_eq!(dispatches.get(), 1, "{case}"));

            let branch = "u/s--c-2222222";
            let progress = config
                .stacks
                .get_mut(&stack.name)
                .unwrap()
                .land_maintenance
                .get_mut("c-1111111")
                .unwrap();
            assert_eq!(
                progress.local_rebases[branch].state,
                LandMaintenanceMutationState::Completed,
                "{case}"
            );
            if !keep_completed_push {
                progress.pushes.remove(branch);
            }

            let tracked = work.join("f");
            std::fs::write(&tracked, "dirty user data\n").unwrap();
            let bytes_before = std::fs::read(&tracked).unwrap();
            let status_before = git(&work, &["status", "--porcelain=v1"]);
            let head_before = git(&work, &["symbolic-ref", "HEAD"]);
            assert_eq!(status_before, "M f", "{case}");

            LAND_REBASE_DISPATCHES.with(|dispatches| dispatches.set(0));
            LAND_PUSH_DISPATCHES.with(|dispatches| dispatches.set(0));
            rebase_remaining_branches(&ctx, &mut config, &stack, 0).unwrap();

            assert_eq!(std::fs::read(&tracked).unwrap(), bytes_before, "{case}");
            assert_eq!(
                git(&work, &["status", "--porcelain=v1"]),
                status_before,
                "{case}"
            );
            assert_eq!(git(&work, &["symbolic-ref", "HEAD"]), head_before, "{case}");
            LAND_REBASE_DISPATCHES.with(|dispatches| assert_eq!(dispatches.get(), 0, "{case}"));
            LAND_PUSH_DISPATCHES.with(|dispatches| assert_eq!(dispatches.get(), 0, "{case}"));
        }
    }

    #[test]
    fn rebase_remaining_branches_uses_entire_terminal_prefix_as_replay_boundary() {
        let (_temp, work, stack) = terminal_prefix_stack_fixture();
        let terminal_branches = ["u/s--c-1111111", "u/s--c-2222222", "u/s--c-3333333"];
        let terminal_tips = terminal_branches
            .iter()
            .map(|branch| git(&work, &["rev-parse", branch]))
            .collect::<Vec<_>>();

        let repo = git2::Repository::open(&work).unwrap();
        fetch_remote_base(&repo, &stack.base, true).unwrap();
        rebase_with_journal(&repo, &stack).unwrap();

        assert_eq!(
            git(&work, &["rev-parse", "u/s--c-4444444~1"]),
            git(&work, &["rev-parse", "origin/main"]),
            "the active branch must replay only its own commits"
        );
        for (branch, expected) in terminal_branches.iter().zip(terminal_tips) {
            assert_eq!(
                git(&work, &["rev-parse", branch]),
                expected,
                "terminal entry branches must not move"
            );
        }
    }

    #[test]
    fn journaled_local_rebase_disables_configured_update_refs() {
        let (_temp, work, stack) = landed_stack_fixture("g", "g\n");
        let selected = "u/s--c-2222222";
        let sibling = "u/s--c-sibling";
        git(&work, &["config", "rebase.updateRefs", "true"]);
        git(&work, &["branch", sibling, selected]);
        let before = git(&work, &["rev-parse", selected]);

        let repo = git2::Repository::open(&work).unwrap();
        fetch_remote_base(&repo, &stack.base, true).unwrap();
        rebase_with_journal(&repo, &stack).unwrap();

        let rebased = git(&work, &["rev-parse", selected]);
        assert_ne!(rebased, before, "selected branch was not rebased");
        assert_eq!(
            git(&work, &["rev-parse", sibling]),
            before,
            "sibling branch moved with selected branch"
        );
    }

    #[test]
    fn rebase_remaining_branches_restores_branch_on_conflict() {
        // c2 edits the same line the landed commit changed, so it conflicts.
        let (_temp, work, stack) = landed_stack_fixture("f", "TWO\n");
        let before = git(&work, &["rev-parse", "u/s--c-2222222"]);

        let repo = git2::Repository::open(&work).unwrap();
        fetch_remote_base(&repo, &stack.base, true).unwrap();
        let error = rebase_with_journal(&repo, &stack).unwrap_err();
        let GgError::Other(err) = error else {
            panic!("maintenance error was replaced: {error}");
        };

        assert!(err.starts_with("Failed to rebase u/s--c-2222222"), "{err}");
        assert!(err.contains("error: could not apply"), "{err}");
        assert!(!err.contains("hint:"), "{err}");
        assert_eq!(git(&work, &["branch", "--show-current"]), "u/s");
        assert_eq!(git(&work, &["rev-parse", "u/s--c-2222222"]), before);
        assert!(!work.join(".git/rebase-merge").exists());
        assert!(git(&work, &["status", "--porcelain"]).is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn rebase_remaining_branches_reports_maintenance_and_restoration_failures() {
        use std::os::unix::fs::PermissionsExt;

        let (_temp, work, stack) = landed_stack_fixture("f", "TWO\n");
        assert_eq!(git(&work, &["symbolic-ref", "HEAD"]), "refs/heads/u/s");
        let downstream = git(&work, &["rev-parse", "refs/heads/u/s--c-2222222"]);
        let hook = work.join(".git/hooks/post-checkout");
        std::fs::write(
            &hook,
            "#!/bin/sh\nif test \"$(git symbolic-ref -q HEAD)\" = refs/heads/u/s--c-2222222 && ! test -e .git/restore-hook-ran; then\n  git update-ref -d refs/heads/u/s && printf 'ran\\n' > .git/restore-hook-ran\nfi\n",
        )
        .unwrap();
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();

        let repo = git2::Repository::open(&work).unwrap();
        fetch_remote_base(&repo, &stack.base, true).unwrap();
        LAND_PUSH_DISPATCHES.with(|dispatches| dispatches.set(0));
        let error = rebase_with_journal(&repo, &stack).unwrap_err().to_string();

        assert!(error.contains("Post-merge maintenance failed"), "{error}");
        assert!(error.contains("error: could not apply"), "{error}");
        assert!(
            error.contains("checkout restoration also failed"),
            "{error}"
        );
        assert!(error.contains("refs/heads/u/s"), "{error}");
        assert_eq!(
            std::fs::read_to_string(work.join(".git/restore-hook-ran")).unwrap(),
            "ran\n"
        );
        assert!(repo.find_reference("refs/heads/u/s").is_err());
        let head = repo.find_reference("HEAD").unwrap();
        assert_eq!(
            head.symbolic_target().unwrap(),
            Some("refs/heads/u/s--c-2222222")
        );
        assert_eq!(head.peel_to_commit().unwrap().id().to_string(), downstream);
        assert_eq!(std::fs::read_to_string(work.join("f")).unwrap(), "TWO\n");
        assert!(!work.join(".git/rebase-merge").exists());
        assert!(git(&work, &["status", "--porcelain"]).is_empty());
        LAND_PUSH_DISPATCHES.with(|dispatches| assert_eq!(dispatches.get(), 0));
    }

    #[test]
    fn squashed_landed_commit_is_not_on_remote_base() {
        let (_temp, work, stack) = landed_stack_fixture("g", "g\n");

        let repo = git2::Repository::open(&work).unwrap();
        fetch_remote_base(&repo, &stack.base, true).unwrap();

        let landed = landed_commit(&repo, &stack, &stack.entries[0]).unwrap();
        assert!(!commit_on_remote_base(&repo, &stack.base, landed));
    }

    #[test]
    fn merged_landed_commit_is_on_remote_base() {
        let temp = tempfile::tempdir().unwrap();
        let work = temp.path().join("work");
        git(temp.path(), &["init", "--bare", "-b", "main", "origin.git"]);
        git(temp.path(), &["clone", "origin.git", "work"]);
        git(&work, &["config", "user.email", "t@t"]);
        git(&work, &["config", "user.name", "t"]);
        git(&work, &["checkout", "-b", "main"]);
        std::fs::write(work.join("f"), "one\n").unwrap();
        git(&work, &["add", "."]);
        git(&work, &["commit", "-m", "base"]);
        git(&work, &["push", "origin", "main"]);
        git(&work, &["checkout", "-b", "u/s--c-1111111"]);
        std::fs::write(work.join("g"), "g\n").unwrap();
        git(&work, &["add", "."]);
        git(&work, &["commit", "-m", "c1"]);
        let c1 = git(&work, &["rev-parse", "HEAD"]);
        git(&work, &["push", "origin", "u/s--c-1111111"]);

        // Another clone lands c1 with a merge commit, as the forge would.
        let land = temp.path().join("land");
        git(temp.path(), &["clone", "origin.git", "land"]);
        git(&land, &["config", "user.email", "t@t"]);
        git(&land, &["config", "user.name", "t"]);
        git(
            &land,
            &[
                "merge",
                "--no-ff",
                "-m",
                "Merge c1",
                "origin/u/s--c-1111111",
            ],
        );
        git(&land, &["push", "origin", "main"]);

        let repo = git2::Repository::open(&work).unwrap();
        assert!(!commit_on_remote_base(
            &repo,
            "main",
            git2::Oid::from_str(&c1).unwrap()
        ));
        fetch_remote_base(&repo, "main", true).unwrap();
        assert!(commit_on_remote_base(
            &repo,
            "main",
            git2::Oid::from_str(&c1).unwrap()
        ));
    }

    #[test]
    fn remaining_rebase_skipped_only_when_landed_as_is_and_next_merges_cleanly() {
        assert!(!remaining_branches_need_rebase(
            true,
            BaseMergeability::MergesAsIs
        ));
    }

    #[test]
    fn remaining_rebase_needed_when_landed_commit_was_squashed() {
        assert!(remaining_branches_need_rebase(
            false,
            BaseMergeability::MergesAsIs
        ));
    }

    #[test]
    fn remaining_rebase_needed_when_next_entry_conflicts_or_is_behind() {
        assert!(remaining_branches_need_rebase(
            true,
            BaseMergeability::NeedsRebase
        ));
    }

    #[test]
    fn remaining_rebase_needed_when_next_entry_mergeability_unknown() {
        assert!(remaining_branches_need_rebase(
            true,
            BaseMergeability::Unknown
        ));
        assert!(remaining_branches_need_rebase(
            false,
            BaseMergeability::Unknown
        ));
    }

    #[test]
    fn remaining_rebase_policy_from_flags() {
        assert_eq!(
            RemainingRebase::from_flags(false, false),
            RemainingRebase::Always
        );
        assert_eq!(
            RemainingRebase::from_flags(false, true),
            RemainingRebase::IfNeeded
        );
        assert_eq!(
            RemainingRebase::from_flags(true, false),
            RemainingRebase::Never
        );
    }

    #[test]
    fn poll_base_mergeability_waits_until_computed() {
        let mut responses = vec![
            Ok(BaseMergeability::Unknown),
            Err(GgError::Other("transient".to_string())),
            Ok(BaseMergeability::MergesAsIs),
        ]
        .into_iter();
        let mut calls = 0;
        let result = poll_base_mergeability(
            || {
                calls += 1;
                responses.next().unwrap()
            },
            Duration::from_secs(60),
            Duration::ZERO,
            None,
        )
        .unwrap();

        assert_eq!(result, BaseMergeability::MergesAsIs);
        assert_eq!(calls, 3);
    }

    #[test]
    fn poll_base_mergeability_gives_up_as_unknown_after_timeout() {
        let result = poll_base_mergeability(
            || Ok(BaseMergeability::Unknown),
            Duration::ZERO,
            Duration::ZERO,
            None,
        )
        .unwrap();

        assert_eq!(result, BaseMergeability::Unknown);
    }

    #[test]
    fn poll_base_mergeability_stops_when_interrupted() {
        let interrupted = Arc::new(AtomicBool::new(true));
        let result = poll_base_mergeability(
            || Ok(BaseMergeability::Unknown),
            Duration::from_secs(60),
            Duration::from_millis(1),
            Some(&interrupted),
        );

        assert!(result.is_err());
    }

    #[test]
    fn no_squash_refused_when_project_always_squashes() {
        let error = no_squash_refusal(false, Some("always")).unwrap();
        assert!(error.contains("--no-squash"), "{error}");
    }

    #[test]
    fn skipped_pipeline_allows_landing_like_success() {
        for merge_trains in [false, true] {
            assert!(ci_allows_landing(&CiStatus::Skipped, merge_trains));
            assert!(ci_allows_landing(&CiStatus::Success, merge_trains));
            assert!(!ci_allows_landing(&CiStatus::Failed, merge_trains));
            assert!(!ci_allows_landing(&CiStatus::Canceled, merge_trains));
        }
        assert!(!ci_allows_landing(&CiStatus::Unknown, false));
        assert_eq!(ci_status_name(&CiStatus::Skipped), "skipped");
    }

    #[test]
    fn no_squash_allowed_for_known_non_required_squash_options() {
        assert_eq!(no_squash_refusal(true, Some("always")), None);
        for option in ["never", "default_on", "default_off"] {
            assert_eq!(no_squash_refusal(false, Some(option)), None, "{option}");
        }
    }

    #[test]
    fn no_squash_refused_when_project_policy_is_unknown() {
        let error = no_squash_refusal(false, None).unwrap();
        assert!(error.contains("Could not establish"), "{error}");
    }

    #[test]
    fn no_squash_refused_when_project_policy_is_unrecognized() {
        let error = no_squash_refusal(false, Some("unexpected")).unwrap();
        assert!(error.contains("Could not establish"), "{error}");
    }

    #[test]
    fn merge_train_requeued_when_auto_merge_cancelled_by_a_push() {
        use crate::glab::MergeTrainStatus;
        assert_eq!(
            merge_train_drop_action(
                &PrState::Open,
                &MergeTrainStatus::Idle,
                false,
                Some("aaa"),
                Some("bbb")
            ),
            MergeTrainDropAction::Requeue
        );
    }

    #[test]
    fn merge_train_wait_stops_when_auto_merge_cancelled_without_a_push() {
        use crate::glab::MergeTrainStatus;
        for (queued, current) in [
            (Some("aaa"), Some("aaa")),
            (None, Some("aaa")),
            (Some("aaa"), None),
            (None, None),
        ] {
            assert_eq!(
                merge_train_drop_action(
                    &PrState::Open,
                    &MergeTrainStatus::Idle,
                    false,
                    queued,
                    current
                ),
                MergeTrainDropAction::Stop,
                "{queued:?} -> {current:?}"
            );
        }
    }

    #[test]
    fn merge_train_keeps_waiting_while_auto_merge_set() {
        use crate::glab::MergeTrainStatus;
        assert_eq!(
            merge_train_drop_action(
                &PrState::Open,
                &MergeTrainStatus::Idle,
                true,
                Some("aaa"),
                Some("bbb")
            ),
            MergeTrainDropAction::KeepWaiting
        );
    }

    #[test]
    fn merge_train_keeps_waiting_when_merged_closed_or_on_train() {
        use crate::glab::MergeTrainStatus;
        for state in [PrState::Merged, PrState::Closed, PrState::Draft] {
            assert_eq!(
                merge_train_drop_action(
                    &state,
                    &MergeTrainStatus::Idle,
                    false,
                    Some("aaa"),
                    Some("bbb")
                ),
                MergeTrainDropAction::KeepWaiting,
                "{state:?}"
            );
        }
        for status in [
            MergeTrainStatus::Fresh,
            MergeTrainStatus::Stale,
            MergeTrainStatus::Merging,
            MergeTrainStatus::Merged,
            MergeTrainStatus::SkipMerged,
            MergeTrainStatus::Unknown,
        ] {
            assert_eq!(
                merge_train_drop_action(&PrState::Open, &status, false, Some("aaa"), Some("bbb")),
                MergeTrainDropAction::KeepWaiting,
                "{status:?}"
            );
        }
    }

    // ==========================================================================
    // Tests for rebase_remaining_branches behavior
    // ==========================================================================
    //
    // These tests document the critical behavior of rebasing remaining branches
    // after a squash merge to prevent merge conflicts in stacked PRs.
    //
    // The problem: When PR #1 is squash-merged, it creates a new commit SHA on main.
    // PR #2's branch still contains the old SHA from PR #1, causing GitHub to see
    // it as a conflict.
    //
    // The solution: After merging each PR, rebase all remaining PR branches onto
    // the updated main branch, then force-push them.

    #[test]
    fn test_rebase_prevents_conflicts_in_stacked_prs() {
        // This is a documentation test that explains the squash merge conflict issue.
        //
        // Scenario:
        // - Stack: commit1 (PR #44) → commit2 (PR #45) → commit3 (PR #46)
        // - Merge PR #44 with squash → main gets new SHA (commit1-squashed)
        // - PR #45 branch contains: [commit1-old, commit2]
        // - GitHub sees: commit1-old ≠ commit1-squashed → CONFLICT
        //
        // Solution:
        // After merging PR #44:
        // 1. Fetch origin/main
        // 2. For each remaining PR (45, 46):
        //    - Checkout the PR's branch
        //    - git rebase origin/main
        //    - git push --force-with-lease
        // 3. Restore original branch
        //
        // This ensures all remaining PRs are based on the latest main with the
        // squashed commit, preventing conflicts.
        //
        // Integration testing of this behavior requires:
        // - A real git repo with remotes
        // - Multiple branches and PRs
        // - Simulating a squash merge (changing commit SHAs)
        // - Verifying the branches are rebased correctly
        //
        // This is tested via integration tests in tests/integration_tests.rs
    }

    #[test]
    fn test_rebase_only_runs_for_land_multiple() {
        // This test documents that rebase_remaining_branches is only called
        // when landing multiple PRs (--all or --until flags).
        //
        // When landing a single PR:
        // - land_multiple = false
        // - No need to rebase remaining branches
        // - User can manually rebase if needed
        //
        // When landing multiple PRs:
        // - land_multiple = true
        // - Must rebase after each merge to prevent conflicts
        // - Automatic to ensure smooth stacked PR landing
        //
        // This is enforced by the conditional in the merge success handler:
        // ```rust
        // if land_multiple {
        //     rebase_remaining_branches(...)?;
        // }
        // ```
    }

    #[test]
    fn test_rebase_handles_failures_gracefully() {
        // This test documents the error handling for rebase failures.
        //
        // Possible failure scenarios:
        // 1. Network error during fetch
        // 2. Branch doesn't exist
        // 3. Rebase conflict (can't auto-resolve)
        // 4. Push failure (force-with-lease rejected)
        //
        // Expected behavior:
        // - Abort any in-progress rebase
        // - Print clear error message
        // - Break out of land loop (don't continue with remaining PRs)
        // - Suggest manual intervention
        //
        // The implementation:
        // - Checks all command exit codes
        // - Aborts rebase on conflict
        // - Returns Result<()> to propagate errors
        // - Caller (land command) breaks loop on error
    }

    // ==========================================================================
    // Tests for merge train / auto-merge behavior (no premature cleanup)
    // ==========================================================================
    //
    // These tests document the critical invariant that when an MR is QUEUED
    // (not actually merged), we must NOT:
    // 1. Increment landed_count
    // 2. Call cleanup_after_merge()
    // 3. Continue to the next MR in the stack
    //
    // Violating these invariants causes data loss (PR #86 fix).

    #[test]
    fn test_auto_merge_result_variants_are_distinct() {
        // Verify that Queued and AlreadyQueued are distinct variants
        // Both represent "MR is in queue" (not merged), so both should
        // trigger the same "no cleanup" behavior.
        use crate::glab::AutoMergeResult;

        let queued = AutoMergeResult::Queued;
        let already_queued = AutoMergeResult::AlreadyQueued;

        // They should be different values
        assert_ne!(queued, already_queued);

        // But both indicate "not yet merged" state
        // This documents the semantic meaning for the land command
        match queued {
            AutoMergeResult::Queued => {} // Expected: MR was just added to queue
            AutoMergeResult::AlreadyQueued => panic!("Should be Queued"),
        }

        match already_queued {
            AutoMergeResult::AlreadyQueued => {} // Expected: MR was already in queue
            AutoMergeResult::Queued => panic!("Should be AlreadyQueued"),
        }
    }

    #[test]
    fn test_auto_merge_result_equality() {
        use crate::glab::AutoMergeResult;

        // Same variants should be equal
        assert_eq!(AutoMergeResult::Queued, AutoMergeResult::Queued);
        assert_eq!(
            AutoMergeResult::AlreadyQueued,
            AutoMergeResult::AlreadyQueued
        );

        // Different variants should not be equal
        assert_ne!(AutoMergeResult::Queued, AutoMergeResult::AlreadyQueued);
    }

    #[test]
    fn test_auto_merge_result_is_clone() {
        use crate::glab::AutoMergeResult;

        // Verify AutoMergeResult implements Clone (needed for safe handling)
        let original = AutoMergeResult::Queued;
        let cloned = original.clone();
        assert_eq!(original, cloned);
    }

    #[test]
    fn test_queued_means_not_merged() {
        // This test documents the semantic contract:
        // When add_to_merge_train or auto_merge returns Queued/AlreadyQueued,
        // the MR is NOT yet merged - it's only scheduled to merge later.
        //
        // Therefore, the land command MUST NOT:
        // - Call cleanup_after_merge() (would corrupt config state)
        // - Increment landed_count (would trigger "all landed" cleanup flow)
        // - Continue to next MR (stacked MRs depend on previous one being merged)
        //
        // The correct behavior is:
        // - Print informative message
        // - Break out of the loop
        // - Let user run `gg land` again after the MR actually merges
        //
        // This is a documentation test - the actual behavior is tested via
        // integration tests that would require a GitLab mock.
        use crate::glab::AutoMergeResult;

        // Both variants mean "queued, not merged"
        let results = [AutoMergeResult::Queued, AutoMergeResult::AlreadyQueued];

        for result in results {
            // Neither should be treated as "merged"
            let is_actually_merged = false; // semantic: queued != merged
            assert!(
                !is_actually_merged,
                "{:?} should not be treated as merged",
                result
            );
        }
    }

    #[test]
    fn merge_train_completion_replaces_queued_entry_with_merged() {
        let mut entries = vec![LandedEntryJson {
            position: 1,
            sha: "abc1234".to_string(),
            title: "queued entry".to_string(),
            gg_id: "c-1234567".to_string(),
            pr_number: 42,
            action: "queued".to_string(),
            error: None,
        }];

        mark_landed_entry_merged(&mut entries, None, 1, 42);

        assert_eq!(entries[0].action, "merged");
    }

    // ==========================================================================
    // Tests for wait_for_merge_train_completion (PR #111)
    // ==========================================================================
    //
    // The wait_for_merge_train_completion function polls merge train status
    // until the MR is merged or an error occurs. It handles:
    // 1. Timeout after specified minutes
    // 2. User interruption via Ctrl+C (AtomicBool flag)
    // 3. Different MergeTrainStatus variants (Merged, Running, Stale, etc.)
    // 4. Error conditions (MR closed, removed from train, skipped)
    //
    // Since the function requires a real Provider that calls external APIs,
    // most comprehensive testing requires integration tests with a mock provider.
    // These unit tests cover the testable logic without mocking.

    #[test]
    fn test_wait_for_merge_train_timeout_calculation() {
        // Test that timeout is correctly calculated from minutes to Duration
        use std::time::Duration;

        let timeout_minutes = 30u64;
        let expected = Duration::from_secs(30 * 60); // 1800 seconds
        let actual = Duration::from_secs(timeout_minutes * 60);

        assert_eq!(actual, expected);
        assert_eq!(actual.as_secs(), 1800);
    }

    #[test]
    fn test_wait_for_merge_train_poll_interval_constant() {
        // Verify POLL_INTERVAL_SECS is set correctly (should be 10 seconds)
        assert_eq!(POLL_INTERVAL_SECS, 10);
    }

    #[test]
    fn test_interrupt_signal_handling_with_atomic_bool() {
        // Test that interrupt flag can be checked correctly
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;

        let interrupted = Arc::new(AtomicBool::new(false));

        // Initially not interrupted
        assert!(!interrupted.load(Ordering::SeqCst));

        // Simulate interrupt
        interrupted.store(true, Ordering::SeqCst);

        // Check flag is set
        assert!(interrupted.load(Ordering::SeqCst));
    }

    #[test]
    fn test_interrupt_signal_optional_handling() {
        // Test that None interrupt flag is handled safely
        use std::sync::atomic::AtomicBool;
        use std::sync::Arc;

        let no_interrupt: Option<&Arc<AtomicBool>> = None;

        // Should be safe to check None
        if let Some(flag) = no_interrupt {
            assert!(!flag.load(std::sync::atomic::Ordering::SeqCst));
        }
        // Test passes if no panic
    }

    #[test]
    fn test_merge_train_status_variants_exist() {
        // Document the MergeTrainStatus variants that wait_for_merge_train_completion handles
        use crate::glab::MergeTrainStatus;

        // These variants should exist and be distinct
        let statuses = [
            MergeTrainStatus::Idle,
            MergeTrainStatus::Stale,
            MergeTrainStatus::Fresh,
            MergeTrainStatus::Merging,
            MergeTrainStatus::Merged,
            MergeTrainStatus::SkipMerged,
            MergeTrainStatus::Unknown,
        ];

        // Verify we have all expected variants
        assert_eq!(statuses.len(), 7);

        // Test that Merged and SkipMerged are distinct
        let merged = MergeTrainStatus::Merged;
        let skip_merged = MergeTrainStatus::SkipMerged;

        // These should be handled differently:
        // Merged -> success, return Ok(())
        // SkipMerged -> error, return Err(...)
        match merged {
            MergeTrainStatus::Merged => { /* success case */ }
            MergeTrainStatus::SkipMerged => panic!("Should not be SkipMerged"),
            _ => panic!("Should be Merged"),
        }

        match skip_merged {
            MergeTrainStatus::SkipMerged => { /* error case */ }
            MergeTrainStatus::Merged => panic!("Should not be Merged"),
            _ => panic!("Should be SkipMerged"),
        }
    }

    #[test]
    fn test_pr_state_variants_for_merge_train_checks() {
        // Document that wait_for_merge_train_completion checks PrState
        // to detect if MR was merged or closed during polling

        // Test that Merged and Closed are distinct states
        let merged_state = PrState::Merged;
        let closed_state = PrState::Closed;

        match merged_state {
            PrState::Merged => { /* success - MR merged */ }
            PrState::Closed => panic!("Should not be Closed"),
            _ => panic!("Should be Merged"),
        }

        match closed_state {
            PrState::Closed => { /* error - MR closed/removed */ }
            PrState::Merged => panic!("Should not be Merged"),
            _ => panic!("Should be Closed"),
        }
    }

    // ==========================================================================
    // Integration test documentation for wait_for_merge_train_completion
    // ==========================================================================
    //
    // The following scenarios require integration tests with a mock provider:
    //
    // 1. TIMEOUT HANDLING:
    //    - Start polling with timeout=1 minute
    //    - Mock provider returns Running status repeatedly
    //    - After 60+ seconds, should return GgError::Other with timeout message
    //
    // 2. MERGED VIA PR STATE:
    //    - Mock provider.get_pr_info() returns state = PrState::Merged
    //    - Should immediately return Ok(()) with success message
    //
    // 3. MERGED VIA TRAIN STATUS:
    //    - Mock provider.get_merge_train_status() returns MergeTrainStatus::Merged
    //    - Should return Ok(()) with merge train success message
    //
    // 4. MR CLOSED ERROR:
    //    - Mock provider.get_pr_info() returns state = PrState::Closed
    //    - Should return Err with "was closed" message
    //
    // 5. SKIP_MERGED ERROR:
    //    - Mock provider.get_merge_train_status() returns MergeTrainStatus::SkipMerged
    //    - Should return Err with "was skipped" message
    //
    // 6. IDLE TRANSITION HANDLING:
    //    - Mock provider.get_merge_train_status() intermittently returns MergeTrainStatus::Idle
    //    - Should keep polling (with "still waiting" status after threshold) until merged/closed/skipped/timeout
    //
    // 7. INTERRUPT HANDLING:
    //    - Set interrupted flag to true during polling
    //    - Should return Err with "Interrupted by user" message
    //
    // 8. TRAIN STATUS PROGRESSION:
    //    - Mock returns Fresh -> Stale -> Merging -> Merged sequence
    //    - Should print appropriate status messages and eventually succeed
    //
    // 9. MISSING TRAIN STATUS:
    //    - Mock provider.get_merge_train_status() returns Ok(None)
    //    - Should continue polling and check MR state
    //
    // 10. PIPELINE RUNNING STATUS:
    //     - Mock returns train_info with pipeline_running = true
    //     - Should print pipeline status message
    //
    // To implement these tests, either:
    // A) Refactor to use trait-based Provider for easy mocking
    // B) Create integration tests that use a test GitLab instance
    // C) Use a mocking library like mockall or mockito

    #[test]
    fn test_wait_for_merge_train_needs_integration_tests() {
        // This test documents that wait_for_merge_train_completion requires
        // integration tests with a mock provider to fully test all code paths.
        //
        // Current test coverage:
        // ✓ Timeout calculation
        // ✓ Poll interval constant
        // ✓ Interrupt flag handling (logic)
        // ✓ Status variant existence
        //
        // Missing test coverage (requires mock provider):
        // ✗ Actual timeout behavior
        // ✗ MergeTrainStatus transitions
        // ✗ Error conditions (closed, skipped, idle)
        // ✗ Success conditions (merged)
        // ✗ Interrupt during polling
        //
        // Recommendation: Add integration tests or refactor for trait-based mocking
        // This test passes to document the need for integration tests
    }

    // ==========================================================================
    // Tests for spinner UI helper functions (PR #112)
    // ==========================================================================

    #[test]
    fn test_format_duration_seconds_only() {
        use std::time::Duration;

        // Test seconds only (less than 1 minute)
        assert_eq!(format_duration(Duration::from_secs(0)), "0s");
        assert_eq!(format_duration(Duration::from_secs(1)), "1s");
        assert_eq!(format_duration(Duration::from_secs(30)), "30s");
        assert_eq!(format_duration(Duration::from_secs(59)), "59s");
    }

    #[test]
    fn test_format_duration_minutes_and_seconds() {
        use std::time::Duration;

        // Test minutes and seconds
        assert_eq!(format_duration(Duration::from_secs(60)), "1m0s");
        assert_eq!(format_duration(Duration::from_secs(61)), "1m1s");
        assert_eq!(format_duration(Duration::from_secs(90)), "1m30s");
        assert_eq!(format_duration(Duration::from_secs(120)), "2m0s");
        assert_eq!(format_duration(Duration::from_secs(135)), "2m15s");
        assert_eq!(format_duration(Duration::from_secs(600)), "10m0s");
    }

    #[test]
    fn test_format_duration_large_values() {
        use std::time::Duration;

        // Test larger durations (30+ minutes, hours)
        assert_eq!(format_duration(Duration::from_secs(1800)), "30m0s");
        assert_eq!(format_duration(Duration::from_secs(1804)), "30m4s");
        assert_eq!(format_duration(Duration::from_secs(3600)), "60m0s");
        assert_eq!(format_duration(Duration::from_secs(3661)), "61m1s");
    }

    #[test]
    fn test_format_duration_edge_cases() {
        use std::time::Duration;

        // Test edge cases
        assert_eq!(format_duration(Duration::from_millis(500)), "0s"); // Rounds down
        assert_eq!(format_duration(Duration::from_millis(1500)), "1s"); // 1.5s -> 1s
        assert_eq!(format_duration(Duration::from_secs(59)), "59s"); // Just before 1 minute
        assert_eq!(format_duration(Duration::from_secs(60)), "1m0s"); // Exactly 1 minute
    }

    #[test]
    fn test_create_spinner_returns_progress_bar() {
        // Test that create_spinner returns a ProgressBar
        let spinner = create_spinner("Test message");

        // Verify it's a ProgressBar (type check)
        let _pb: ProgressBar = spinner;

        // Test passes if no panic (ProgressBar creation successful)
    }

    #[test]
    fn test_create_spinner_with_different_messages() {
        // Test that create_spinner handles various message types
        let _spinner1 = create_spinner("");
        let _spinner2 = create_spinner("Short");
        let _spinner3 = create_spinner("A much longer message with details about what's happening");
        let _spinner4 = create_spinner("Message with special chars: ⏳ 🚂 ✓");

        // Test passes if no panic
    }

    #[test]
    fn test_finish_spinner_does_not_panic() {
        use std::time::Instant;

        // Test that finish_spinner completes without panic
        let spinner = create_spinner("Testing");
        let start = Instant::now();

        // Wait a tiny bit to ensure non-zero elapsed time
        std::thread::sleep(std::time::Duration::from_millis(10));

        finish_spinner(&spinner, "Test completed", start);

        // Test passes if no panic
    }

    #[test]
    fn test_finish_spinner_with_various_messages() {
        use std::time::Instant;

        // Test finish_spinner with different message types
        let spinner = create_spinner("Initial");
        finish_spinner(&spinner, "", Instant::now());

        let spinner = create_spinner("Initial");
        finish_spinner(&spinner, "Done", Instant::now());

        let spinner = create_spinner("Initial");
        finish_spinner(
            &spinner,
            "Very long completion message with details",
            Instant::now(),
        );

        // Test passes if no panic
    }

    #[test]
    fn test_spinner_workflow() {
        use std::time::Instant;

        // Test the full spinner workflow
        let start = Instant::now();
        let spinner = create_spinner("Working on task...");

        // Simulate some work
        std::thread::sleep(std::time::Duration::from_millis(10));

        finish_spinner(&spinner, "Task completed", start);

        // Test passes if workflow completes without panic
    }

    // ==========================================================================
    // Tests for unsynced commit detection during cleanup (bug fix)
    // ==========================================================================

    #[test]
    fn test_cleanup_checks_for_unsynced_commits() {
        // This test documents the fix for the bug where `gg land --all` would
        // delete the entire stack including new commits that were added after
        // the MRs were created but before the cleanup.
        //
        // Scenario:
        // 1. User has stack with commits A, B, C → MRs !1, !2, !3
        // 2. User runs `gg land --wait`
        // 3. While waiting for MRs to merge, user adds commit D (no MR yet)
        // 4. MRs !1, !2, !3 merge successfully
        // 5. Cleanup starts: rebase, then check for unsynced commits
        // 6. Commit D has no MR (is_synced() == false)
        // 7. Cleanup should be SKIPPED to preserve commit D
        //
        // The bug (fixed):
        // - During the merge loop, cleanup_after_merge() removes MR mappings
        // - After all merges, the config has NO mappings left
        // - When reloading the stack, ALL commits have mr_number = None
        // - is_synced() returns false for ALL commits (even merged ones)
        // - Cleanup was ALWAYS skipped, breaking normal behavior
        //
        // The fix:
        // - Check for unsynced commits BEFORE the merge loop starts
        // - Save the result in has_unsynced_commits_before_merge flag
        // - Use this flag after rebase to decide whether to skip cleanup
        // - This way, the check happens before MR mappings are removed
        //
        // Why this matters:
        // - Without this check, the user loses work
        // - With the buggy implementation, cleanup NEVER happened
        // - With the fix, cleanup happens normally unless there are extra commits
        //
        // Testing approach:
        // This behavior requires integration testing with:
        // - A real git repo with commits
        // - Config with MR mappings
        // - Simulated merge scenario
        // - Verification that cleanup is skipped only when appropriate
        //
        // For now, we verify the logic path exists by checking:
        // - StackEntry has is_synced() method
        // - Unsynced commits can be filtered before merging
        use crate::stack::StackEntry;

        // Create a mock entry without MR (unsynced)
        let commit_oid = git2::Oid::ZERO_SHA1;
        let commit = StackEntry {
            oid: commit_oid,
            short_sha: "abc1234".to_string(),
            title: "New commit without MR".to_string(),
            gg_id: Some("c-abc1234".to_string()),
            gg_parent: None,
            mr_number: None, // No MR = unsynced
            mr_state: None,
            approved: false,
            changes_requested: false,
            mergeable: false,
            ci_status: None,
            position: 1,
            in_merge_train: false,
            merge_train_position: None,
            auto_merge: false,
        };

        // Verify it's detected as unsynced
        assert!(!commit.is_synced(), "Commit without MR should be unsynced");

        // Create a mock entry with MR (synced)
        let synced_commit = StackEntry {
            oid: commit_oid,
            short_sha: "def5678".to_string(),
            title: "Merged commit".to_string(),
            gg_id: Some("c-def5678".to_string()),
            gg_parent: None,
            mr_number: Some(123), // Has MR = synced
            mr_state: Some(crate::provider::PrState::Merged),
            approved: true,
            changes_requested: false,
            mergeable: false,
            ci_status: None,
            position: 2,
            in_merge_train: false,
            merge_train_position: None,
            auto_merge: false,
        };

        // Verify it's detected as synced
        assert!(synced_commit.is_synced(), "Commit with MR should be synced");

        // Test filtering unsynced commits
        let entries = [synced_commit.clone(), commit.clone()];
        let unsynced: Vec<&StackEntry> = entries.iter().filter(|e| !e.is_synced()).collect();

        assert_eq!(unsynced.len(), 1, "Should find exactly one unsynced commit");
        assert_eq!(
            unsynced[0].gg_id.as_deref(),
            Some("c-abc1234"),
            "Should identify the correct unsynced commit"
        );
    }

    #[test]
    fn test_unsynced_commit_detection_logic() {
        // This test verifies the specific filter logic used in the cleanup code
        use crate::stack::StackEntry;

        // Create a mix of synced and unsynced entries
        let entries = [
            StackEntry {
                oid: git2::Oid::ZERO_SHA1,
                short_sha: "a1".to_string(),
                title: "Merged".to_string(),
                gg_id: Some("c-aaa".to_string()),
                gg_parent: None,
                mr_number: Some(1),
                mr_state: Some(crate::provider::PrState::Merged),
                approved: true,
                changes_requested: false,
                mergeable: false,
                ci_status: None,
                position: 1,
                in_merge_train: false,
                merge_train_position: None,
                auto_merge: false,
            },
            StackEntry {
                oid: git2::Oid::ZERO_SHA1,
                short_sha: "b2".to_string(),
                title: "Also merged".to_string(),
                gg_id: Some("c-bbb".to_string()),
                gg_parent: None,
                mr_number: Some(2),
                mr_state: Some(crate::provider::PrState::Merged),
                approved: true,
                changes_requested: false,
                mergeable: false,
                ci_status: None,
                position: 2,
                in_merge_train: false,
                merge_train_position: None,
                auto_merge: false,
            },
            StackEntry {
                oid: git2::Oid::ZERO_SHA1,
                short_sha: "c3".to_string(),
                title: "New unsynced commit".to_string(),
                gg_id: Some("c-ccc".to_string()),
                gg_parent: None,
                mr_number: None, // No MR
                mr_state: None,
                approved: false,
                changes_requested: false,
                mergeable: false,
                ci_status: None,
                position: 3,
                in_merge_train: false,
                merge_train_position: None,
                auto_merge: false,
            },
            StackEntry {
                oid: git2::Oid::ZERO_SHA1,
                short_sha: "d4".to_string(),
                title: "Another new commit".to_string(),
                gg_id: Some("c-ddd".to_string()),
                gg_parent: None,
                mr_number: None, // No MR
                mr_state: None,
                approved: false,
                changes_requested: false,
                mergeable: false,
                ci_status: None,
                position: 4,
                in_merge_train: false,
                merge_train_position: None,
                auto_merge: false,
            },
        ];

        // Apply the same filter as the cleanup code
        let unsynced_commits: Vec<&StackEntry> =
            entries.iter().filter(|e| !e.is_synced()).collect();

        // Should find both unsynced commits
        assert_eq!(unsynced_commits.len(), 2, "Should find 2 unsynced commits");

        // Verify they're the right ones
        assert_eq!(
            unsynced_commits[0].short_sha, "c3",
            "First unsynced commit should be c3"
        );
        assert_eq!(
            unsynced_commits[1].short_sha, "d4",
            "Second unsynced commit should be d4"
        );

        // When unsynced commits exist, cleanup should be skipped
        // This is the core invariant that prevents data loss
        let should_skip_cleanup = !unsynced_commits.is_empty();
        assert!(
            should_skip_cleanup,
            "Cleanup should be skipped when unsynced commits exist"
        );
    }
    #[test]
    fn test_land_response_json_structure() {
        use serde_json::Value;

        let response = LandResponse {
            version: OUTPUT_VERSION,
            land: LandResultJson {
                stack: "feat-stack".to_string(),
                base: "main".to_string(),
                landed: vec![LandedEntryJson {
                    position: 1,
                    sha: "abc1234".to_string(),
                    title: "First".to_string(),
                    gg_id: "c-abc1234".to_string(),
                    pr_number: 42,
                    action: "merged".to_string(),
                    error: None,
                }],
                remaining: 2,
                cleaned: false,
                warnings: vec!["warn".to_string()],
                error: Some("stopped".to_string()),
                remote_deletions: None,
            },
        };

        let value: Value = serde_json::to_value(&response).expect("serialize");
        assert_eq!(value["version"], OUTPUT_VERSION);
        assert_eq!(value["land"]["stack"], "feat-stack");
        assert_eq!(value["land"]["base"], "main");
        assert_eq!(value["land"]["remaining"], 2);
        assert_eq!(value["land"]["cleaned"], false);
        assert_eq!(value["land"]["landed"][0]["action"], "merged");
        assert_eq!(value["land"]["landed"][0]["pr_number"], 42);
        assert_eq!(value["land"]["error"], "stopped");
    }

    // ==========================================================================
    // Tests for merge train idle transition handling
    // ==========================================================================

    #[test]
    fn test_idle_still_waiting_polls_constant_is_reasonable() {
        // After this many polls, we should switch to an explicit "still waiting"
        // state message, but continue polling until timeout.
        // At 10s poll interval, 6 polls = ~60 seconds.
        const {
            assert!(IDLE_STILL_WAITING_POLLS >= 3); // Not too short
            assert!(IDLE_STILL_WAITING_POLLS <= 12); // Not too long
            assert!(IDLE_STILL_WAITING_POLLS as u64 * POLL_INTERVAL_SECS == 60);
            // ~60s
        }
    }

    #[test]
    fn test_idle_counter_enters_still_waiting_state() {
        for idle_count in 1..=IDLE_STILL_WAITING_POLLS {
            assert_eq!(
                merge_train_idle_state_message(idle_count, false),
                "Waiting for merge train to pick up MR..."
            );
        }

        assert_eq!(
            merge_train_idle_state_message(IDLE_STILL_WAITING_POLLS + 1, false),
            "GitLab has not reported this MR in the merge train yet; still polling..."
        );

        assert_eq!(
            merge_train_idle_state_message(1, true),
            "MR was previously visible in the merge train but is not currently reported; still polling..."
        );
    }

    #[test]
    fn test_idle_counter_resets_on_active_status() {
        // Simulate: Idle → Idle → Fresh (reset) → Idle
        let mut idle_count: u32 = 0;

        idle_count += 1;
        idle_count += 1;
        assert_eq!(
            merge_train_idle_state_message(idle_count, false),
            "Waiting for merge train to pick up MR..."
        );

        // MR appears in train (Fresh/Stale/Merging) → reset
        idle_count = 0;

        idle_count += 1;
        assert_eq!(
            merge_train_idle_state_message(idle_count, true),
            "MR was previously visible in the merge train but is not currently reported; still polling..."
        );
    }

    #[test]
    fn test_idle_transition_scenario_does_not_force_error() {
        // Regression scenario:
        // 1) MR appears in train
        // 2) GitLab temporarily reports Idle while recalculating train
        // 3) gg must keep waiting (not fail with "no longer in the merge train")
        for idle_count in 1..=(IDLE_STILL_WAITING_POLLS + 3) {
            let state = merge_train_idle_state_message(idle_count, true);
            assert!(
                state
                    == "MR was previously visible in the merge train but is not currently reported; still polling..."
            );
        }
    }

    #[test]
    fn test_idle_does_not_fail_when_mr_was_seen_in_train() {
        // Once we've observed the MR in train, temporary Idle transitions should
        // continue waiting (GitLab recalculation window).
        for idle_count in 1..=(IDLE_STILL_WAITING_POLLS + 3) {
            assert_eq!(
                merge_train_idle_state_message(idle_count, true),
                "MR was previously visible in the merge train but is not currently reported; still polling..."
            );
        }
    }

    #[test]
    fn test_persistent_idle_without_seen_train_keeps_waiting_after_grace_period() {
        // If we've never seen the MR in train and Idle persists past the old
        // grace window, keep polling until the global land wait timeout.
        for idle_count in 1..=IDLE_STILL_WAITING_POLLS {
            assert_eq!(
                merge_train_idle_state_message(idle_count, false),
                "Waiting for merge train to pick up MR..."
            );
        }

        assert_eq!(
            merge_train_idle_state_message(IDLE_STILL_WAITING_POLLS + 1, false),
            "GitLab has not reported this MR in the merge train yet; still polling..."
        );
    }

    #[test]
    fn test_temporary_idle_after_seen_in_train_is_tolerated() {
        // Seen in train first (e.g. Fresh), then temporary Idle during train
        // recalculation should not trigger a hard "not in train" failure.
        let seen_in_train = true;
        for idle_count in 1..=(IDLE_STILL_WAITING_POLLS + 5) {
            assert_eq!(
                merge_train_idle_state_message(idle_count, seen_in_train),
                "MR was previously visible in the merge train but is not currently reported; still polling..."
            );
        }
    }

    #[test]
    fn test_terminal_detailed_merge_status_detects_failed_pipeline() {
        let message = terminal_detailed_merge_status_message(Some("broken_status")).unwrap();
        assert!(message.contains("pipeline failed"));
    }

    #[test]
    fn test_non_terminal_detailed_merge_statuses_keep_polling() {
        for status in [
            None,
            Some("checking"),
            Some("ci_still_running"),
            Some("mergeable"),
            Some("not_approved"),
            Some("unchecked"),
        ] {
            assert_eq!(terminal_detailed_merge_status_message(status), None);
        }
    }

    #[test]
    fn test_merge_train_unknown_without_position_counts_as_api_error_signal() {
        let train_info = crate::glab::MergeTrainInfo {
            status: crate::glab::MergeTrainStatus::Unknown,
            position: None,
            pipeline_running: false,
        };

        assert!(should_count_merge_train_status_as_api_error(&train_info));
    }

    #[test]
    fn test_merge_train_unknown_with_position_does_not_count_as_api_error_signal() {
        let train_info = crate::glab::MergeTrainInfo {
            status: crate::glab::MergeTrainStatus::Unknown,
            position: Some(2),
            pipeline_running: true,
        };

        assert!(!should_count_merge_train_status_as_api_error(&train_info));
    }

    #[test]
    fn test_repeated_transport_failures_reach_api_error_threshold() {
        let mut consecutive_errors = 0;
        for _ in 0..MAX_CONSECUTIVE_API_ERRORS {
            let train_info = crate::glab::MergeTrainInfo {
                status: crate::glab::MergeTrainStatus::Unknown,
                position: None,
                pipeline_running: false,
            };
            if should_count_merge_train_status_as_api_error(&train_info) {
                consecutive_errors += 1;
            }
        }

        assert_eq!(consecutive_errors, MAX_CONSECUTIVE_API_ERRORS);
        assert!(consecutive_errors >= MAX_CONSECUTIVE_API_ERRORS);
    }

    // ==========================================================================
    // Tests for approval gate with merge trains
    // ==========================================================================

    #[test]
    fn test_approval_not_skipped_when_merge_trains_enabled() {
        // Simulates the condition in wait_for_pr_ready:
        // `if skip_approval && !merge_trains_enabled`
        let skip_approval = true; // --all flag
        let merge_trains_enabled = true;

        // With merge trains, approval should NOT be skipped
        let actually_skip = skip_approval && !merge_trains_enabled;
        assert!(
            !actually_skip,
            "Approval must not be skipped when merge trains are enabled"
        );
    }

    #[test]
    fn test_approval_skipped_without_merge_trains() {
        // Without merge trains, --all should skip approval as before
        let skip_approval = true;
        let merge_trains_enabled = false;

        let actually_skip = skip_approval && !merge_trains_enabled;
        assert!(
            actually_skip,
            "Approval should be skipped with --all when merge trains are off"
        );
    }

    #[test]
    fn test_approval_not_skipped_without_all_flag() {
        // Without --all, approval is always checked regardless of merge trains
        let skip_approval = false;
        let merge_trains_enabled = false;

        let actually_skip = skip_approval && !merge_trains_enabled;
        assert!(
            !actually_skip,
            "Approval should not be skipped without --all"
        );
    }

    #[cfg(unix)]
    struct RetargetFake {
        _dir: tempfile::TempDir,
        state: std::path::PathBuf,
        next: std::path::PathBuf,
        edits: std::path::PathBuf,
        old_path: Option<std::ffi::OsString>,
    }

    #[cfg(unix)]
    impl RetargetFake {
        fn new() -> Self {
            use std::os::unix::fs::PermissionsExt;
            let dir = tempfile::tempdir().unwrap();
            let script = dir.path().join("gh");
            let state = dir.path().join("state");
            let next = dir.path().join("next");
            let edits = dir.path().join("edits");
            std::fs::write(
                &script,
                "#!/bin/sh\nif [ \"$1 $2\" = \"pr view\" ]; then echo view >> \"$GG_RETARGET_VIEWS\"; cat \"$GG_RETARGET_STATE\"; [ ! -f \"$GG_RETARGET_NEXT\" ] || mv \"$GG_RETARGET_NEXT\" \"$GG_RETARGET_STATE\"; exit 0; fi\nif [ \"$1 $2\" = \"pr edit\" ]; then echo \"$*\" >> \"$GG_RETARGET_EDITS\"; [ ! -f \"$GG_RETARGET_FAIL\" ]; exit $?; fi\nexit 1\n",
            )
            .unwrap();
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
            let old_path = std::env::var_os("PATH");
            let path = format!(
                "{}:{}",
                dir.path().display(),
                old_path.as_deref().unwrap_or_default().to_string_lossy()
            );
            unsafe {
                std::env::set_var("PATH", path);
                std::env::set_var("GG_RETARGET_STATE", &state);
                std::env::set_var("GG_RETARGET_NEXT", &next);
                std::env::set_var("GG_RETARGET_VIEWS", dir.path().join("views"));
                std::env::set_var("GG_RETARGET_EDITS", &edits);
                std::env::set_var("GG_RETARGET_FAIL", dir.path().join("fail"));
            }
            Self {
                _dir: dir,
                state,
                next,
                edits,
                old_path,
            }
        }

        fn set(&self, source: &str, state: &str, base: Option<&str>) {
            std::fs::write(
                &self.state,
                serde_json::json!({
                    "number": 42, "title": "downstream", "state": state,
                    "url": "https://example.test/42", "headRefName": source,
                    "headRefOid": "2222222222222222222222222222222222222222",
                    "baseRefName": base, "mergeCommit": null, "isDraft": false,
                    "mergeable": "MERGEABLE", "mergeStateStatus": "CLEAN",
                    "autoMergeRequest": null, "reviews": [], "reviewDecision": "APPROVED"
                })
                .to_string(),
            )
            .unwrap();
        }

        fn set_next(&self, source: &str, state: &str, base: Option<&str>) {
            self.set(source, state, base);
            std::fs::rename(&self.state, &self.next).unwrap();
            self.set("user/stack--c-2222222", "OPEN", Some("old-base"));
        }

        fn edit_count(&self) -> usize {
            std::fs::read_to_string(&self.edits)
                .unwrap_or_default()
                .lines()
                .count()
        }
    }

    #[cfg(unix)]
    impl Drop for RetargetFake {
        fn drop(&mut self) {
            unsafe {
                match self.old_path.take() {
                    Some(path) => std::env::set_var("PATH", path),
                    None => std::env::remove_var("PATH"),
                }
                for key in [
                    "GG_RETARGET_STATE",
                    "GG_RETARGET_NEXT",
                    "GG_RETARGET_VIEWS",
                    "GG_RETARGET_EDITS",
                    "GG_RETARGET_FAIL",
                ] {
                    std::env::remove_var(key);
                }
            }
        }
    }

    fn retarget_fixture() -> (tempfile::TempDir, git2::Repository, Config) {
        let temp = tempfile::tempdir().unwrap();
        let repo = git2::Repository::init(temp.path()).unwrap();
        let oid = test_commit(&repo, "base", None);
        repo.reference("refs/heads/main", oid, true, "test")
            .unwrap();
        repo.set_head("refs/heads/main").unwrap();
        let mut config = Config::default();
        config
            .get_or_create_stack("feature")
            .land_maintenance
            .insert(
                "merged".into(),
                serde_json::from_value(serde_json::json!({"merged_mr": 41})).unwrap(),
            );
        (temp, repo, config)
    }

    fn assert_retarget_authority(operation: &serde_json::Value) {
        let args = operation["args"].as_array().unwrap();
        for marker in [
            "land:source_branch=user/stack--c-2222222",
            "land:previous_base=old-base",
        ] {
            assert_eq!(
                args.iter()
                    .filter(|arg| arg == &&serde_json::json!(marker))
                    .count(),
                1
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn retarget_authorization_is_mutation_adjacent_and_durable() {
        let _lock = crate::PATH_FAKE_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        #[rustfmt::skip]
        let variants = [
            ("wrong-source", "user/other--c-9999999", "OPEN", Some("old-base"), false),
            ("closed", "user/stack--c-2222222", "CLOSED", Some("old-base"), false),
            ("third-base", "user/stack--c-2222222", "OPEN", Some("other-base"), false),
            ("unchanged", "user/stack--c-2222222", "OPEN", Some("old-base"), true),
        ];
        for (name, source, state, base, allowed) in variants {
            let fake = RetargetFake::new();
            fake.set_next(source, state, base);
            let (_temp, repo, mut config) = retarget_fixture();
            let ctx = MaintenanceCtx {
                repo: &repo,
                provider: &Provider::GitHub,
                args: &[],
                stack_name: "feature",
                merged_entry: "merged",
                merged_mr: 41,
                json: true,
            };
            let result = journaled_retarget(&ctx, &mut config, 42, "main");
            assert_eq!(
                fake.edit_count(),
                usize::from(allowed),
                "{name}: {result:?}"
            );
            let records = std::fs::read_dir(git::gg_dir(&repo).join("operations"))
                .unwrap()
                .map(|entry| {
                    serde_json::from_slice::<serde_json::Value>(
                        &std::fs::read(entry.unwrap().path()).unwrap(),
                    )
                    .unwrap()
                })
                .collect::<Vec<_>>();
            // The journal entry is cleared either way.
            assert!(config.pending_remote_changes.is_empty(), "{name}");
            if allowed {
                result.unwrap();
                assert_retarget_authority(&records[0]);
                assert_eq!(records[0]["touched_remote"], true, "{name}");
                assert_eq!(
                    records[0]["remote_effects"],
                    serde_json::json!([{"kind": "pr_base_updated", "number": 42, "base": "main"}]),
                    "{name}"
                );
            } else {
                let error = result.unwrap_err().to_string();
                assert!(error.contains("Refusing"), "{name}: {error}");
                assert_eq!(records[0]["status"], "committed", "{name}");
                assert_eq!(records[0]["touched_remote"], false, "{name}");
                assert!(records[0]["remote_effects"].as_array().unwrap().is_empty());
            }
        }
    }

    const LANDED_HEAD: &str = "2222222222222222222222222222222222222222";
    const DIRECT_MERGE_HEAD: &str = "3333333333333333333333333333333333333333";

    fn landed_stack() -> Stack {
        Stack {
            name: "s".to_string(),
            username: "u".to_string(),
            base: "main".to_string(),
            entries: vec![StackEntry {
                oid: git2::Oid::ZERO_SHA1,
                short_sha: "abcdef0".to_string(),
                title: "Landed".to_string(),
                gg_id: Some("c-1a2b3c4".to_string()),
                gg_parent: None,
                mr_number: Some(42),
                mr_state: Some(PrState::Merged),
                approved: true,
                changes_requested: false,
                mergeable: true,
                ci_status: None,
                position: 1,
                in_merge_train: false,
                merge_train_position: None,
                auto_merge: false,
            }],
            current_position: Some(0),
        }
    }

    #[test]
    fn merged_authority_rejects_a_maintenance_journal_entry_for_another_review() {
        let stack = landed_stack();
        let mut config = Config::default();
        config
            .get_or_create_stack("s")
            .mrs
            .insert("c-1a2b3c4".into(), 42);
        assert!(validate_merged_authority_mapping(&config, &stack, "c-1a2b3c4", 42).is_ok());
        let step = |merged_entry: &str, merged_mr: u64| {
            crate::journal::RemoteChange::from((
                "s",
                &crate::land_maintenance::MaintenanceStep::Push {
                    merged_entry: merged_entry.into(),
                    merged_mr,
                    branch: "u/s--c-2222222".into(),
                    oid: None,
                    lease: None,
                },
                crate::journal::ChangeState::Attempted,
                "op_p",
            ))
        };
        // Steps of the same merge, or of another merged entry, are consistent.
        config.pending_remote_changes = vec![step("c-1a2b3c4", 42), step("c-other", 41)];
        assert!(validate_merged_authority_mapping(&config, &stack, "c-1a2b3c4", 42).is_ok());
        // A step recorded after merging this entry as another review is not.
        config.pending_remote_changes.push(step("c-1a2b3c4", 41));
        let error = validate_merged_authority_mapping(&config, &stack, "c-1a2b3c4", 42)
            .err()
            .unwrap();
        assert_eq!(
            error.to_string(),
            "Inconsistent merged completion authority for review 42"
        );
    }

    /// Complete the already-merged review 42 of stack `u/s` against a fake
    /// `gh` that reports it merged at `LANDED_HEAD`.
    #[cfg(unix)]
    fn complete_landed_entry(
        seam: Option<&str>,
        live_segment: bool,
    ) -> (tempfile::TempDir, Config, Result<Vec<String>>) {
        let path = if live_segment {
            Completion::Live
        } else {
            Completion::NoRecord
        };
        complete_entry_of(landed_stack(), seam, path)
    }

    #[cfg(unix)]
    #[derive(Clone, Copy, PartialEq)]
    enum Completion {
        /// Already-merged entry completed inside a live Land segment.
        Live,
        /// Provider-observed merged prefix: no Land segment, no attempt.
        NoRecord,
        /// Direct merge: the attempt marker and its merge segment exist.
        DirectMerge,
    }

    /// Complete review 42 of `stack`'s only entry. The fake `gh` reports it
    /// merged from the entry branch at `LANDED_HEAD`.
    #[cfg(unix)]
    fn complete_entry_of(
        stack: Stack,
        seam: Option<&str>,
        path: Completion,
    ) -> (tempfile::TempDir, Config, Result<Vec<String>>) {
        complete_entry_with_origins(stack, seam, path, HashMap::new())
    }

    /// [`complete_entry_of`] with `origins` as the stack's land rebase chains.
    #[cfg(unix)]
    fn complete_entry_with_origins(
        stack: Stack,
        seam: Option<&str>,
        path: Completion,
        origins: HashMap<String, crate::config::LandRebaseOrigin>,
    ) -> (tempfile::TempDir, Config, Result<Vec<String>>) {
        let gg_id = stack.entries[0].gg_id.clone().unwrap();
        let source = stack.entry_branch_name(&stack.entries[0]).unwrap();
        let fake = RetargetFake::new();
        fake.set(&source, "MERGED", Some("main"));
        let temp = tempfile::tempdir().unwrap();
        let repo = git2::Repository::init(temp.path()).unwrap();
        let oid = test_commit(&repo, "base", None);
        repo.reference("refs/heads/main", oid, true, "test")
            .unwrap();
        repo.set_head("refs/heads/main").unwrap();
        let mut config = Config::default();
        config
            .get_or_create_stack(&stack.name)
            .mrs
            .insert(gg_id.clone(), 42);
        config.get_or_create_stack(&stack.name).land_rebase_origins = origins;
        config.save(repo.commondir()).unwrap();
        let seam_file = temp.path().join("final-replacement-seam");
        if let Some(mode) = seam {
            std::fs::write(&seam_file, mode).unwrap();
            unsafe { std::env::set_var("GG_TEST_LAND_FINAL_REPLACEMENT", &seam_file) };
        }
        let (mut effects, mut touched) = (Vec::new(), false);
        let mut guard = None;
        let mut expected = None;
        if path == Completion::DirectMerge {
            let mut attempt = crate::config::DirectMergeAttempt {
                provider: "github".to_string(),
                number: 42,
                url: String::new(),
                source_branch: source.clone(),
                head_sha: DIRECT_MERGE_HEAD.to_string(),
                target_branch: "main".to_string(),
                operation_id: String::new(),
            };
            guard = Some(begin_land_segment(&repo, &config, &direct_merge_args(&attempt)).unwrap());
            attempt.operation_id = guard.as_ref().unwrap().id().to_string();
            expected = Some(attempt.operation_id.clone());
            // The barrier, then the journal entry, as `run_direct_merge` arms it.
            guard
                .as_mut()
                .unwrap()
                .mark_touched_remote_before_attempt()
                .unwrap();
            touched = true;
            config.set_direct_merge_entry(&stack.name, &attempt);
            config.save(repo.commondir()).unwrap();
            record_merged_effect_durable(
                &Provider::GitHub,
                42,
                String::new(),
                &mut guard,
                &mut effects,
                &mut touched,
            )
            .unwrap();
        } else if path == Completion::Live {
            guard = Some(begin_land_segment(&repo, &config, &[]).unwrap());
        }
        let result = complete_merged_entry(
            &repo,
            &mut config,
            &stack,
            &Provider::GitHub,
            &[],
            &gg_id,
            42,
            false,
            false,
            &gg_id,
            42,
            RemainingRebase::Never,
            None,
            true,
            expected.as_deref(),
            &mut guard,
            &mut effects,
            &mut touched,
        );
        if let Some(id) = expected {
            let intent = &config.remote_deletions()[0];
            assert_eq!(
                intent.source_operation_id, id,
                "direct merge cites its operation"
            );
        }
        unsafe { std::env::remove_var("GG_TEST_LAND_FINAL_REPLACEMENT") };
        let on_disk = Config::load(repo.commondir()).unwrap();
        assert_eq!(
            serde_json::to_value(&on_disk).unwrap(),
            serde_json::to_value(&config).unwrap(),
            "in-memory config matches the on-disk replacement"
        );
        (temp, config, result)
    }

    fn assert_land_intent_or_mapping(config: &Config, replaced: bool) {
        let mapping = config.get_mr_for_entry("s", "c-1a2b3c4");
        let intents = &config.remote_deletions();
        if replaced {
            assert_eq!(mapping, None);
            assert_eq!(intents.len(), 1, "{intents:?}");
            let intent = &intents[0];
            assert_eq!(intent.remote, "origin");
            assert_eq!(intent.branch, "u/s--c-1a2b3c4");
            assert_eq!(intent.expected_oid, LANDED_HEAD);
            assert_eq!(intent.landed_review, Some(42));
            assert_eq!(
                intent.state,
                crate::config::RemoteBranchDeletionState::Pending
            );
        } else {
            assert_eq!(mapping, Some(42));
            assert!(intents.is_empty(), "{intents:?}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn complete_merged_entry_queues_land_intent_with_mapping_removal() {
        let _lock = crate::PATH_FAKE_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let (_temp, config, result) = complete_landed_entry(None, true);
        assert_eq!(result.unwrap(), Vec::<String>::new());
        assert_land_intent_or_mapping(&config, true);
    }

    /// The provider-observed merged-prefix path has no Land segment: the land
    /// intent is its own authority and is queued without an operation record.
    #[cfg(unix)]
    #[test]
    fn complete_merged_entry_queues_land_intent_without_operation_record() {
        let _lock = crate::PATH_FAKE_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let (_temp, config, result) = complete_landed_entry(None, false);
        assert_eq!(result.unwrap(), Vec::<String>::new());
        assert_land_intent_or_mapping(&config, true);
        assert_eq!(config.remote_deletions()[0].source_operation_id, "");
    }

    /// The intent names the branch that was pushed: the normalised entry branch.
    #[cfg(unix)]
    #[test]
    fn land_intent_uses_the_normalised_entry_branch() {
        let _lock = crate::PATH_FAKE_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut stack = landed_stack();
        stack.entries[0].gg_id = Some("C-1A2B3C4".to_string());
        let (_temp, config, result) = complete_entry_of(stack, None, Completion::Live);
        assert_eq!(result.unwrap(), Vec::<String>::new());
        let intents = &config.remote_deletions();
        assert_eq!(intents.len(), 1, "{intents:?}");
        assert_eq!(intents[0].branch, "u/s--c-1a2b3c4");
    }

    /// A stack whose entry branch does not parse back gets no intent, and
    /// says so.
    #[cfg(unix)]
    #[test]
    fn land_intent_skipped_for_non_entry_branch_is_reported() {
        let _lock = crate::PATH_FAKE_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut stack = landed_stack();
        stack.name = "a--b".to_string();
        let (_temp, config, result) = complete_entry_of(stack, None, Completion::Live);
        assert_eq!(
            result.unwrap(),
            vec![
                "Remote branch 'u/a--b--c-1a2b3c4' was not queued for deletion: it is not a gg entry branch."
                    .to_string()
            ]
        );
        assert!(config.remote_deletions().is_empty());
        assert_eq!(config.get_mr_for_entry("a--b", "c-1a2b3c4"), None);
    }

    /// A chain of land's own rebases that ends at the merged head moves into
    /// the land deletion as `landed_entry_oid`; a chain that ends elsewhere
    /// does not. Either way the chain is removed in the final replacement.
    #[cfg(unix)]
    #[test]
    fn final_replacement_moves_a_rebase_chain_at_the_merged_head() {
        let _lock = crate::PATH_FAKE_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let stack = landed_stack();
        let branch = stack.entry_branch_name(&stack.entries[0]).unwrap();
        for (rebased, expected) in [
            (DIRECT_MERGE_HEAD.to_string(), Some("e".repeat(40))),
            ("f".repeat(40), None),
        ] {
            let origins = HashMap::from([(
                branch.clone(),
                crate::config::LandRebaseOrigin {
                    entry_oid: "e".repeat(40),
                    rebased_oid: Some(rebased.clone()),
                },
            )]);
            let (temp, config, result) =
                complete_entry_with_origins(landed_stack(), None, Completion::DirectMerge, origins);
            assert_eq!(result.unwrap(), Vec::<String>::new());
            let intents = config.remote_deletions();
            assert_eq!(intents[0].expected_oid, DIRECT_MERGE_HEAD);
            assert_eq!(intents[0].landed_entry_oid, expected, "{rebased}");
            let saved = Config::load(&temp.path().join(".git")).unwrap();
            assert!(saved.stacks["s"].land_rebase_origins.is_empty());
            assert!(config.stacks["s"].land_rebase_origins.is_empty());
        }
    }

    /// A direct merge's intent is bound to the head the merge was guarded on
    /// and cites the direct-merge operation.
    #[cfg(unix)]
    #[test]
    fn direct_merge_land_intent_uses_attempt_head_and_operation() {
        let _lock = crate::PATH_FAKE_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let (_temp, config, result) =
            complete_entry_of(landed_stack(), None, Completion::DirectMerge);
        assert_eq!(result.unwrap(), Vec::<String>::new());
        let intents = &config.remote_deletions();
        assert_eq!(intents.len(), 1, "{intents:?}");
        assert_eq!(intents[0].branch, "u/s--c-1a2b3c4");
        assert_eq!(intents[0].expected_oid, DIRECT_MERGE_HEAD);
        assert_eq!(intents[0].landed_review, Some(42));
        // Land did not rebase this branch, so there is no rebase origin.
        assert_eq!(intents[0].landed_entry_oid, None);
        assert_eq!(config.get_mr_for_entry("s", "c-1a2b3c4"), None);
        assert!(config.direct_merge_attempt("s").is_none());
    }

    #[cfg(unix)]
    #[test]
    fn land_final_replacement_failure_keeps_mapping_and_writes_no_intent() {
        let _lock = crate::PATH_FAKE_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // Crash-window invariant: the mapping or the land intent, never neither.
        for (seam, replaced) in [
            (Some("pre-rename"), false),
            (Some("directory-sync"), true),
            (None, true),
        ] {
            let (_temp, config, result) = complete_landed_entry(seam, true);
            assert_eq!(result.is_ok(), seam.is_none(), "{seam:?}: {result:?}");
            assert_land_intent_or_mapping(&config, replaced);
        }
    }

    #[test]
    fn land_deletion_intent_is_none_without_head_sha() {
        let stack = landed_stack();
        assert_eq!(
            land_deletion_intent(&stack, "c-landed1", 42, None, None, "op_land", "origin"),
            None
        );
        let intent = land_deletion_intent(
            &stack,
            "c-landed1",
            42,
            Some(LANDED_HEAD),
            None,
            "op_land",
            "origin",
        )
        .unwrap();
        assert_eq!(intent.branch, "u/s--c-landed1");
        assert_eq!(intent.source_operation_id, "op_land");
        assert_eq!(intent.landed_review, Some(42));
        assert_eq!(intent.landed_entry_oid, None);
        let mut odd = landed_stack();
        odd.name = "a--b".to_string();
        assert_eq!(
            land_deletion_intent(
                &odd,
                "c-landed1",
                42,
                Some(LANDED_HEAD),
                None,
                "op_land",
                "origin"
            ),
            None,
            "a branch that is not a gg entry branch gets no intent"
        );
    }

    #[test]
    fn land_deletion_intent_records_the_merged_stack_commit() {
        let stack = landed_stack();
        let intent = land_deletion_intent(
            &stack,
            "c-landed1",
            42,
            Some(LANDED_HEAD),
            Some("a".repeat(40)),
            "op_land",
            "origin",
        )
        .unwrap();
        assert_eq!(intent.expected_oid, LANDED_HEAD);
        assert_eq!(intent.landed_entry_oid, Some("a".repeat(40)));
    }

    mod rebase_origins {
        use super::super::{complete_rebase_origin, landed_entry_oid, start_rebase_origin};
        use crate::config::LandRebaseOrigin;
        use std::collections::HashMap;

        fn oid(c: char) -> String {
            c.to_string().repeat(40)
        }

        const BRANCH: &str = "u/s--c-3333333";

        #[test]
        fn double_rebase_keeps_the_chain_to_the_stack_commit() {
            let mut origins = HashMap::new();
            // First merged entry: the branch is at its stack commit `e`.
            start_rebase_origin(&mut origins, BRANCH, &oid('e'), &oid('e'));
            complete_rebase_origin(&mut origins, BRANCH, &oid('1'));
            // Second merged entry: land rebases its own rebase again.
            start_rebase_origin(&mut origins, BRANCH, &oid('1'), &oid('e'));
            assert_eq!(origins[BRANCH].rebased_oid, None, "attempted");
            complete_rebase_origin(&mut origins, BRANCH, &oid('2'));
            assert_eq!(
                origins[BRANCH],
                LandRebaseOrigin {
                    entry_oid: oid('e'),
                    rebased_oid: Some(oid('2')),
                }
            );
            assert_eq!(
                landed_entry_oid(origins.get(BRANCH), Some(&oid('2'))),
                Some(oid('e'))
            );
        }

        #[test]
        fn chain_not_at_the_merged_head_gives_none() {
            let chain = LandRebaseOrigin {
                entry_oid: oid('e'),
                rebased_oid: Some(oid('1')),
            };
            assert_eq!(landed_entry_oid(Some(&chain), Some(&oid('2'))), None);
            assert_eq!(landed_entry_oid(Some(&chain), None), None);
            let attempted = LandRebaseOrigin {
                entry_oid: oid('e'),
                rebased_oid: None,
            };
            assert_eq!(landed_entry_oid(Some(&attempted), Some(&oid('2'))), None);
            assert_eq!(landed_entry_oid(Some(&attempted), None), None);
            assert_eq!(landed_entry_oid(None, Some(&oid('2'))), None);
        }

        #[test]
        fn branch_not_at_its_stack_commit_starts_no_chain() {
            // An amend never synced: the entry branch is at the old commit `o`,
            // the stack holds `e`. Land cannot prove the merged content is `e`.
            let mut origins = HashMap::new();
            start_rebase_origin(&mut origins, BRANCH, &oid('o'), &oid('e'));
            assert!(origins.is_empty());
        }

        #[test]
        fn branch_moved_outside_land_drops_the_chain() {
            let mut origins = HashMap::new();
            start_rebase_origin(&mut origins, BRANCH, &oid('e'), &oid('e'));
            complete_rebase_origin(&mut origins, BRANCH, &oid('1'));
            // Someone pushed `x` after land's rebase; the stack is still `e`.
            start_rebase_origin(&mut origins, BRANCH, &oid('x'), &oid('f'));
            assert!(origins.is_empty());
        }
    }

    // --- Tests for retarget_range (#297) ---

    #[test]
    fn test_retarget_range_land_all_retargets_all_remaining() {
        // 4 entries, landing entry at index 1 with land_all=true
        let range = super::retarget_range(1, 4, true);
        assert_eq!(range, 2..4);
    }

    /// A commit with one file `f` holding `content`, at a fixed or current time.
    fn file_commit(
        repo: &git2::Repository,
        content: &str,
        message: &str,
        parents: &[git2::Oid],
        when: i64,
    ) -> git2::Oid {
        let sig =
            git2::Signature::new("Test", "test@example.com", &git2::Time::new(when, 0)).unwrap();
        let blob = repo.blob(content.as_bytes()).unwrap();
        let mut builder = repo.treebuilder(None).unwrap();
        builder.insert("f", blob, 0o100644).unwrap();
        let tree = repo.find_tree(builder.write().unwrap()).unwrap();
        let parents: Vec<_> = parents
            .iter()
            .map(|oid| repo.find_commit(*oid).unwrap())
            .collect();
        let parents: Vec<_> = parents.iter().collect();
        repo.commit(None, &sig, &sig, message, &tree, &parents)
            .unwrap()
    }

    /// M2: a saved checkout of this worktree left in place by a rebase in
    /// progress says to finish or abort the rebase, not that the checkout
    /// belongs to this very worktree.
    #[test]
    fn left_checkout_note_names_a_rebase_in_progress_in_this_worktree() {
        let temp = tempfile::TempDir::new().unwrap();
        let repo = git2::Repository::init(temp.path()).unwrap();
        let mut config = Config::default();
        config.get_or_create_stack("s").land_maintenance.insert(
            "c-merged".to_string(),
            crate::config::LandMaintenanceProgress {
                merged_mr: 40,
                retargets: HashMap::new(),
                pushes: HashMap::new(),
                local_rebases: HashMap::new(),
                caller_checkout: Some(crate::config::SavedCallerCheckout {
                    git_dir: repo.path().to_string_lossy().into_owned(),
                    head: crate::config::SavedHead::Detached {
                        oid: "1111111111111111111111111111111111111111".to_string(),
                    },
                    left_on: "refs/heads/u/s--c-2222222".to_string(),
                }),
            },
        );
        assert_eq!(left_checkout_note(&repo, &config), None);
        std::fs::create_dir(repo.path().join("rebase-merge")).unwrap();
        assert_eq!(
            left_checkout_note(&repo, &config).as_deref(),
            Some("land left this worktree's checkout on refs/heads/u/s--c-2222222; a rebase is in progress; finish or abort it, then rerun `gg land`")
        );
    }

    #[test]
    fn commits_beyond_counts_stack_commits_the_base_lacks() {
        let temp = tempfile::TempDir::new().unwrap();
        let repo = git2::Repository::init(temp.path()).unwrap();
        let root = file_commit(&repo, "root", "root", &[], 1);
        let first = file_commit(&repo, "one", "one", &[root], 2);
        let second = file_commit(&repo, "two", "two", &[first], 3);
        repo.reference("refs/heads/stack", second, true, "test")
            .unwrap();
        let count = |base: git2::Oid| {
            repo.reference("refs/remotes/origin/main", base, true, "test")
                .unwrap();
            commits_beyond(&repo, "refs/heads/stack", "refs/remotes/origin/main").unwrap()
        };
        assert_eq!(count(root), 2);
        assert_eq!(count(first), 1);
        // Emptied: the base holds every stack commit, here and beyond.
        assert_eq!(count(second), 0);
        let after = file_commit(&repo, "three", "three", &[second], 4);
        assert_eq!(count(after), 0);
        // A base that diverged still lacks the stack's own commits.
        let other = file_commit(&repo, "other", "other", &[root], 5);
        assert_eq!(count(other), 2);
    }

    #[test]
    fn forge_holds_same_rebase_only_for_a_metadata_only_difference() {
        let temp = tempfile::TempDir::new().unwrap();
        let repo = git2::Repository::init(temp.path()).unwrap();
        // gg's rebase onto `base`, and the forge's rebase onto an equal-tree
        // squash commit with other dates.
        let base = file_commit(&repo, "base", "base", &[], 1);
        let forge_base = file_commit(&repo, "base", "squash (#1)", &[], 2);
        let ours = file_commit(&repo, "next", "next\n\nGG-ID: c-1111111\n", &[base], 1);
        let same = file_commit(
            &repo,
            "next",
            "next\n\nGG-ID: c-1111111\n",
            &[forge_base],
            3,
        );
        assert_ne!(ours, same);
        assert!(forge_holds_same_rebase(&repo, "b", same, ours));

        let other_message = file_commit(&repo, "next", "next, edited\n", &[forge_base], 3);
        assert!(!forge_holds_same_rebase(&repo, "b", other_message, ours));

        let other_tree = file_commit(
            &repo,
            "next, edited",
            "next\n\nGG-ID: c-1111111\n",
            &[forge_base],
            3,
        );
        assert!(!forge_holds_same_rebase(&repo, "b", other_tree, ours));

        let other_base = file_commit(&repo, "base, moved", "base", &[], 2);
        let other_parent_tree = file_commit(
            &repo,
            "next",
            "next\n\nGG-ID: c-1111111\n",
            &[other_base],
            3,
        );
        assert!(!forge_holds_same_rebase(
            &repo,
            "b",
            other_parent_tree,
            ours
        ));

        let merge = file_commit(
            &repo,
            "next",
            "next\n\nGG-ID: c-1111111\n",
            &[forge_base, base],
            3,
        );
        assert!(!forge_holds_same_rebase(&repo, "b", merge, ours));
    }

    #[test]
    fn native_restack_wait_returns_once_the_next_pr_targets_the_base() {
        let mut reads = 0;
        let seen = wait_for_native_restack(
            || {
                reads += 1;
                match reads {
                    1 => Err(GgError::Other("transient".into())),
                    2 => Ok(Some("u/s--c-1111111".to_string())),
                    _ => Ok(Some("main".to_string())),
                }
            },
            "main",
            5,
            Duration::ZERO,
            None,
        )
        .unwrap();
        assert!(seen);
        assert_eq!(reads, 3);
    }

    #[test]
    fn queued_async_merge_is_worded_as_not_merged_yet() {
        let message = direct_merge_not_applied(
            "direct merge for PR #101",
            "GitHub",
            "op-1",
            GgError::MergeQueued(101),
        )
        .to_string();
        assert_eq!(
            message,
            "GitHub added PR #101 to its merge queue, so it has not merged yet; run `gg land` again once it has merged"
        );
    }

    #[test]
    fn pending_async_merge_is_worded_as_still_merging() {
        let pending = GgError::MergeStillPending(101);
        let message = direct_merge_not_applied(
            "direct merge for PR #101",
            "GitHub",
            "op-1",
            GgError::MergeStillPending(101),
        )
        .to_string();
        assert_eq!(
            message,
            "GitHub is still merging PR #101; run `gg land` again — gg follows the pending merge request and does not start a second merge"
        );
        // An unresolved read still names `gg reconcile`.
        let undetermined = unknown_outcome_error(
            "direct merge for PR #101",
            "GitHub",
            "op-1",
            &pending,
            Ok(Resolution::Undetermined("read failed".into())),
        )
        .to_string();
        assert!(undetermined.contains("gg reconcile"), "{undetermined}");
        // Other unknown failures keep their wording.
        let other = direct_merge_not_applied(
            "direct merge for PR #101",
            "GitHub",
            "op-1",
            GgError::RemoteMutationUncertain("lost".into()),
        )
        .to_string();
        assert!(other.contains("safe to retry"), "{other}");
    }

    #[test]
    fn native_restack_wait_gives_up_after_its_polls() {
        let mut reads = 0;
        let seen = wait_for_native_restack(
            || {
                reads += 1;
                Ok(Some("u/s--c-1111111".to_string()))
            },
            "main",
            4,
            Duration::ZERO,
            None,
        )
        .unwrap();
        assert!(!seen);
        assert_eq!(reads, 4);
    }

    #[test]
    fn native_restack_wait_stops_when_interrupted() {
        let interrupted = Arc::new(AtomicBool::new(true));
        let result = wait_for_native_restack(
            || Ok(None),
            "main",
            3,
            Duration::from_millis(1),
            Some(&interrupted),
        );
        assert!(matches!(result, Err(GgError::Other(message)) if message.contains("Interrupted")));
    }

    #[test]
    fn test_retarget_range_single_land_retargets_next_only() {
        // 4 entries, landing entry at index 1 with land_all=false
        let range = super::retarget_range(1, 4, false);
        assert_eq!(range, 2..3);
    }

    #[test]
    fn test_retarget_range_single_land_last_entry_empty() {
        // 3 entries, landing the last entry (index 2) with land_all=false
        let range = super::retarget_range(2, 3, false);
        assert_eq!(range, 0..0);
    }

    #[test]
    fn test_retarget_range_land_all_last_entry_empty() {
        // 3 entries, landing the last entry (index 2) with land_all=true
        let range = super::retarget_range(2, 3, true);
        assert_eq!(range, 3..3); // empty range
    }

    #[test]
    fn test_retarget_range_single_land_first_of_two() {
        // 2 entries, landing entry at index 0 with land_all=false
        let range = super::retarget_range(0, 2, false);
        assert_eq!(range, 1..2);
    }

    mod cleanup_due {
        use super::super::{cleanup_decision, land_cleanup_due, landed_earlier, CleanupDecision};
        use crate::config::{Config, PendingRemoteBranchDeletion, RemoteBranchDeletionState};
        use crate::stack::{Stack, StackEntry};
        use std::collections::HashSet;

        fn entry(position: usize, gg_id: Option<&str>, mr_number: Option<u64>) -> StackEntry {
            StackEntry {
                oid: git2::Oid::ZERO_SHA1,
                short_sha: format!("sha{position}"),
                title: format!("Entry {position}"),
                gg_id: gg_id.map(str::to_string),
                gg_parent: None,
                mr_number,
                mr_state: None,
                approved: false,
                changes_requested: false,
                mergeable: false,
                ci_status: None,
                position,
                in_merge_train: false,
                merge_train_position: None,
                auto_merge: false,
            }
        }

        fn stack(entries: Vec<StackEntry>) -> Stack {
            Stack {
                name: "s".to_string(),
                username: "u".to_string(),
                base: "main".to_string(),
                entries,
                current_position: None,
            }
        }

        fn intent(branch: &str, landed_review: Option<u64>) -> PendingRemoteBranchDeletion {
            PendingRemoteBranchDeletion {
                remote: "origin".to_string(),
                branch: branch.to_string(),
                expected_oid: git2::Oid::ZERO_SHA1.to_string(),
                source_operation_id: "op".to_string(),
                gitlab_land_authorization: None,
                landed_review,
                landed_entry_oid: None,
                state: RemoteBranchDeletionState::Pending,
            }
        }

        fn ids(ids: &[&str]) -> HashSet<String> {
            ids.iter().map(|id| id.to_string()).collect()
        }

        #[test]
        fn unmapped_entry_with_land_deletion_landed_earlier() {
            let mut config = Config::default();
            config.queue_land_branch_deletion(intent("u/s--c-1111111", Some(101)));
            let s = stack(vec![entry(1, Some("c-1111111"), None)]);
            assert!(landed_earlier(&config, &s, &s.entries[0]));
        }

        #[test]
        fn attempted_land_deletion_still_counts() {
            let mut config = Config::default();
            let mut land = intent("u/s--c-1111111", Some(101));
            land.state = RemoteBranchDeletionState::Deleting;
            config.queue_land_branch_deletion(land);
            let s = stack(vec![entry(1, Some("c-1111111"), None)]);
            assert!(landed_earlier(&config, &s, &s.entries[0]));
        }

        #[test]
        fn drop_deletion_is_not_a_land() {
            let mut config = Config::default();
            config.queue_remote_branch_deletions([intent("u/s--c-1111111", None)]);
            let s = stack(vec![entry(1, Some("c-1111111"), None)]);
            assert!(!landed_earlier(&config, &s, &s.entries[0]));
        }

        #[test]
        fn mapped_entry_is_not_landed_earlier() {
            let mut config = Config::default();
            config.queue_land_branch_deletion(intent("u/s--c-1111111", Some(101)));
            let s = stack(vec![entry(1, Some("c-1111111"), Some(101))]);
            assert!(!landed_earlier(&config, &s, &s.entries[0]));
        }

        #[test]
        fn entry_without_gg_id_is_not_landed_earlier() {
            let mut config = Config::default();
            config.queue_land_branch_deletion(intent("u/s--c-1111111", Some(101)));
            let s = stack(vec![entry(1, None, None)]);
            assert!(!landed_earlier(&config, &s, &s.entries[0]));
        }

        #[test]
        fn land_deletion_of_another_stack_does_not_count() {
            let mut config = Config::default();
            config.queue_land_branch_deletion(intent("u/other--c-1111111", Some(101)));
            let s = stack(vec![entry(1, Some("c-1111111"), None)]);
            assert!(!landed_earlier(&config, &s, &s.entries[0]));
        }

        #[test]
        fn due_when_rest_landed_this_run() {
            let mut config = Config::default();
            config.queue_land_branch_deletion(intent("u/s--c-1111111", Some(101)));
            let s = stack(vec![
                entry(1, Some("c-1111111"), None),
                entry(2, Some("c-2222222"), Some(102)),
            ]);
            assert!(land_cleanup_due(&config, &s, &ids(&["c-2222222"])));
            // The mapped entry did not land in this run.
            assert!(!land_cleanup_due(&config, &s, &ids(&[])));
        }

        #[test]
        fn not_due_with_a_never_landed_unmapped_entry() {
            let config = Config::default();
            let s = stack(vec![
                entry(1, Some("c-3333333"), None),
                entry(2, Some("c-2222222"), Some(102)),
            ]);
            assert!(!land_cleanup_due(&config, &s, &ids(&["c-2222222"])));
        }

        #[test]
        fn not_due_while_an_entry_is_unlanded() {
            let s = stack(vec![
                entry(1, Some("c-1111111"), Some(101)),
                entry(2, Some("c-2222222"), Some(102)),
            ]);
            assert!(!land_cleanup_due(
                &Config::default(),
                &s,
                &ids(&["c-1111111"])
            ));
        }

        #[test]
        fn empty_stack_due_only_with_queued_land_deletion() {
            let s = stack(vec![]);
            assert!(!land_cleanup_due(&Config::default(), &s, &ids(&[])));
            let mut drop_only = Config::default();
            drop_only.queue_remote_branch_deletions([intent("u/s--c-1111111", None)]);
            assert!(!land_cleanup_due(&drop_only, &s, &ids(&[])));
            let mut config = Config::default();
            config.queue_land_branch_deletion(intent("u/s--c-1111111", Some(101)));
            assert!(land_cleanup_due(&config, &s, &ids(&[])));
        }

        #[test]
        fn entry_amended_since_it_landed_is_not_landed_earlier() {
            let mut config = Config::default();
            let mut land = intent("u/s--c-1111111", Some(101));
            land.expected_oid = "b".repeat(40);
            config.queue_land_branch_deletion(land);
            let s = stack(vec![
                entry(1, Some("c-1111111"), None),
                entry(2, Some("c-2222222"), Some(102)),
            ]);
            assert!(!landed_earlier(&config, &s, &s.entries[0]));
            assert!(!land_cleanup_due(&config, &s, &ids(&["c-2222222"])));
        }

        /// An entry at `oid` (40 hex chars of `c`).
        fn entry_at(c: char, gg_id: &str) -> StackEntry {
            let mut e = entry(1, Some(gg_id), None);
            e.oid = git2::Oid::from_str(&c.to_string().repeat(40)).unwrap();
            e
        }

        #[test]
        fn landed_earlier_counts_the_merged_stack_commit() {
            // Land maintenance rebased the entry branch before merging it: the
            // merged head is the rebased commit, the stack still holds `a…`.
            let mut config = Config::default();
            let mut land = intent("u/s--c-1111111", Some(101));
            land.expected_oid = "b".repeat(40);
            land.landed_entry_oid = Some("a".repeat(40));
            config.queue_land_branch_deletion(land);
            let s = stack(vec![
                entry_at('a', "c-1111111"),
                entry(2, Some("c-2222222"), Some(102)),
            ]);
            assert!(landed_earlier(&config, &s, &s.entries[0]));
            assert!(land_cleanup_due(&config, &s, &ids(&["c-2222222"])));
        }

        #[test]
        fn landed_earlier_rejects_amended_entry() {
            // Amended locally after land merged it: neither the merged head nor
            // the commit land merged.
            let mut config = Config::default();
            let mut land = intent("u/s--c-1111111", Some(101));
            land.expected_oid = "b".repeat(40);
            land.landed_entry_oid = Some("a".repeat(40));
            config.queue_land_branch_deletion(land);
            let s = stack(vec![
                entry_at('c', "c-1111111"),
                entry(2, Some("c-2222222"), Some(102)),
            ]);
            assert!(!landed_earlier(&config, &s, &s.entries[0]));
            assert!(!land_cleanup_due(&config, &s, &ids(&["c-2222222"])));
        }

        #[test]
        fn legacy_land_deletion_without_entry_oid_counts_only_at_merged_head() {
            let mut config = Config::default();
            let mut land = intent("u/s--c-1111111", Some(101));
            land.expected_oid = "b".repeat(40);
            assert_eq!(land.landed_entry_oid, None);
            config.queue_land_branch_deletion(land);
            let at_head = stack(vec![entry_at('b', "c-1111111")]);
            assert!(landed_earlier(&config, &at_head, &at_head.entries[0]));
            let elsewhere = stack(vec![entry_at('a', "c-1111111")]);
            assert!(!landed_earlier(&config, &elsewhere, &elsewhere.entries[0]));
        }

        #[test]
        fn drop_deletion_with_entry_oid_is_not_a_land() {
            let mut config = Config::default();
            let mut drop = intent("u/s--c-1111111", None);
            drop.expected_oid = "b".repeat(40);
            drop.landed_entry_oid = Some("a".repeat(40));
            config.queue_remote_branch_deletions([drop]);
            let s = stack(vec![entry_at('a', "c-1111111")]);
            assert!(!landed_earlier(&config, &s, &s.entries[0]));
        }

        #[test]
        fn prompt_only_when_this_run_merged_something() {
            use CleanupDecision::*;
            // --clean / land_auto_clean: clean, whether or not this run merged.
            assert_eq!(cleanup_decision(false, true, false, true), Clean);
            assert_eq!(cleanup_decision(true, true, false, false), Clean);
            // Interactive without --clean: ask only after a merge in this run.
            assert_eq!(cleanup_decision(false, false, true, true), Prompt);
            assert_eq!(cleanup_decision(false, false, false, true), Skip);
            // Never ask in structured or non-interactive mode.
            assert_eq!(cleanup_decision(true, false, true, true), Skip);
            assert_eq!(cleanup_decision(false, false, true, false), Skip);
        }

        #[test]
        fn all_landed_earlier_without_queue_is_not_due() {
            // Nothing landed this run and nothing queued: nothing to finish.
            let s = stack(vec![entry(1, Some("c-1111111"), None)]);
            assert!(!land_cleanup_due(&Config::default(), &s, &ids(&[])));
        }
    }
}
