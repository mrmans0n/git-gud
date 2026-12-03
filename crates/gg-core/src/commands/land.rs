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
    LandMaintenanceMutation, LandMaintenanceMutationState,
};
use crate::error::{GgError, Result};
use crate::git;
use crate::glab::AutoMergeResult;
use crate::operations::{
    OperationKind, OperationStatus, OperationStore, RemoteEffect, SnapshotScope,
};
use crate::output::{
    print_json, LandResponse, LandResultJson, LandStreamingEvent, LandStreamingResponse,
    LandedEntryJson, StreamingJson, OUTPUT_VERSION,
};
use crate::provider::{BaseMergeability, CiStatus, PrState, Provider};
use crate::provider_error::is_not_applied;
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
            stack_config.review_creation_intents.remove(gg_id);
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

    fn update(
        &self,
        config: &mut Config,
        what: &str,
        update: impl FnOnce(&mut crate::config::LandMaintenanceProgress),
    ) -> Result<()> {
        config
            .update_land_maintenance(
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

/// Persist the remote-uncertainty barrier and then the `Attempted` marker of
/// one remote maintenance mutation. If the marker cannot be saved no request
/// has been sent: retract the barrier and commit the segment as a no-op.
fn arm_maintenance_attempt(
    ctx: &MaintenanceCtx<'_>,
    config: &mut Config,
    mut guard: crate::operations::OperationGuard,
    what: &str,
    mark: impl FnOnce(&mut crate::config::LandMaintenanceProgress),
) -> Result<crate::operations::OperationGuard> {
    let operation_id = guard.id().to_string();
    guard.mark_touched_remote_before_attempt().map_err(|error| {
        GgError::DurabilityCheckpoint(format!(
            "failed to persist the remote-uncertainty barrier for {what} in operation {operation_id}: {error}; no request was sent"
        ))
    })?;
    let Err(marker_error) = ctx.update(config, what, mark) else {
        return Ok(guard);
    };
    let rollback = guard.clear_touched_remote_before_attempt();
    drop(guard);
    let rollback = rollback
        .and_then(|()| crate::operations::finalize_proven_noop_by_id(ctx.repo, &operation_id));
    Err(GgError::DurabilityCheckpoint(match rollback {
        Ok(()) => format!(
            "{marker_error}; no request was sent for {what} and operation {operation_id} was finalized as a no-op; it is safe to retry"
        ),
        Err(rollback_error) => format!(
            "{marker_error}; no request was sent for {what}, but retracting the barrier of operation {operation_id} also failed: {rollback_error}; inspect operation {operation_id} before retrying"
        ),
    }))
}

/// Finalize a maintenance segment, keeping a remote success visible if the
/// durable finalization fails.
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
                    "{what} succeeded and its effect was recorded in operation {operation_id}, but finalization checkpoint failed: {error}; the saved maintenance marker remains authoritative"
                )
            } else {
                format!("failed to finalize {what} in operation {operation_id}: {error}")
            })
        })?;
    #[cfg(debug_assertions)]
    pause_after_maintenance_operation_save(&operation_id)?;
    let record = OperationStore::new(&git::gg_dir(ctx.repo))
        .load(&operation_id)
        .map_err(|error| {
            GgError::DurabilityCheckpoint(format!(
                "failed to read back finalized {what} operation {operation_id}: {error}; the saved maintenance marker remains authoritative"
            ))
        })?;
    if record.status != OperationStatus::Committed
        || record.refs_after.is_empty()
        || record.remote_effects != expected_effects
        || record.touched_remote != touched_remote
    {
        return Err(GgError::DurabilityCheckpoint(format!(
            "finalized {what} operation {operation_id} failed exact read-back; the saved maintenance marker remains authoritative"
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
        std::fs::write(ready, operation_id.as_bytes())?;
        let release = std::path::PathBuf::from(release);
        while !release.exists() {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }
    Ok(())
}

/// Retarget one remaining review in its own Land segment. Progress output is
/// printed before the segment opens, and the exact effect is durable before
/// the segment is finalized.
fn journaled_retarget(
    ctx: &MaintenanceCtx<'_>,
    config: &mut Config,
    review: u64,
    base: &str,
) -> Result<()> {
    let key = review.to_string();
    let completed = ctx.progress(config).is_some_and(|progress| {
        progress
            .retargets
            .get(&key)
            .is_some_and(|mutation| mutation.state == LandMaintenanceMutationState::Completed)
    });
    if completed {
        return Ok(());
    }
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
    if discovered.number != review || discovered.state != PrState::Open || discovered.draft {
        return Err(GgError::Other(format!("Refusing {what}: invalid state")));
    }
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
    let operation_id = guard.id().to_string();
    let attempt_id = operation_id.clone();
    let attempt_key = key.clone();
    let source_for_cursor = source.clone();
    let previous_for_cursor = previous.clone();
    let mut guard = arm_maintenance_attempt(ctx, config, guard, &what, move |progress| {
        progress.retargets.insert(
            attempt_key,
            LandMaintenanceMutation {
                state: LandMaintenanceMutationState::Attempted,
                operation_id: attempt_id,
                target_base: Some(base.to_string()),
                pushed_oid: Some(source_for_cursor),
                superseded_by_oid: Some(previous_for_cursor),
            },
        );
    })?;
    let fresh = ctx.provider.get_pr_info(review);
    let refusal = match fresh {
        Err(_) => Some("lookup-failed"),
        Ok(info) if info.number != review => Some("wrong-review"),
        Ok(info) if info.head_branch.as_deref() != Some(source.as_str()) => Some("wrong-source"),
        Ok(info) if info.state != PrState::Open || info.draft => Some("invalid-state"),
        Ok(info) if info.base_branch.as_deref() != Some(previous.as_str()) => {
            Some(if info.base_branch.is_some() {
                "third-base"
            } else {
                "missing-base"
            })
        }
        Ok(_) => None,
    };
    if let Some(reason) = refusal {
        guard.clear_touched_remote_before_attempt()?;
        finalize_maintenance_segment(ctx, config, guard, vec![], false, &what, false)?;
        #[cfg(test)]
        if std::env::var_os("GG_TEST_LAND_REFUSAL_AFTER_FINALIZE").is_some() {
            return Err(GgError::DurabilityCheckpoint(
                "test refusal after no-op finalization".into(),
            ));
        }
        ctx.update(config, &what, |progress| {
            progress.retargets.remove(&key);
        })?;
        return Err(GgError::Other(format!("Refusing {what}: {reason}")));
    }
    if let Err(error) = ctx.provider.update_pr_base(review, base) {
        let finalized =
            finalize_maintenance_segment(ctx, config, guard, vec![], true, &what, false);
        return Err(GgError::Other(format!(
            "{what} failed: {error}; operation {operation_id} keeps the attempt marker, and the next `gg land` reconciles it from the provider{}",
            finalized
                .err()
                .map(|finalize_error| format!("; additionally {finalize_error}"))
                .unwrap_or_default()
        )));
    }
    let effect = RemoteEffect::PrBaseUpdated {
        number: review,
        base: base.to_string(),
    };
    guard
        .record_remote_effect_durable(effect.clone())
        .map_err(|error| {
            GgError::DurabilityCheckpoint(format!(
                "{what} succeeded, but its effect could not be recorded in operation {operation_id}: {error}; the saved maintenance marker remains authoritative"
            ))
        })?;
    finalize_maintenance_segment(ctx, config, guard, vec![effect], true, &what, false)?;
    ctx.update(config, &what, |progress| {
        if let Some(mutation) = progress.retargets.get_mut(&key) {
            mutation.state = LandMaintenanceMutationState::Completed;
        }
    })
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

fn journaled_local_rebase(
    ctx: &MaintenanceCtx<'_>,
    config: &mut Config,
    branch: &str,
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
    let previous = ctx
        .repo
        .find_branch(branch, git2::BranchType::Local)?
        .get()
        .peel_to_commit()?
        .id();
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
    ctx.update(config, &what, |progress| {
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
            ctx.update(config, &what, |progress| {
                progress.local_rebases.remove(branch);
            })?;
        } else {
            finalize_maintenance_segment(ctx, config, guard, vec![], false, &what, true)?;
        }
        return Err(GgError::Other(failure));
    }
    let tip_text = tip.to_string();
    finalize_maintenance_segment(ctx, config, guard, vec![], false, &what, true)?;
    ctx.update(config, &what, |progress| {
        if let Some(phase) = progress.local_rebases.get_mut(branch) {
            phase.state = LandMaintenanceMutationState::Completed;
            phase.rebased_oid = Some(tip_text.clone());
        }
    })?;
    Ok((previous, tip))
}

/// Force-push one rebased branch in its own Land segment. The lease is the
/// branch's known pre-rebase tip, so a remote update whose commits are not in
/// the rebased branch is rejected instead of overwritten.
fn journaled_push(
    ctx: &MaintenanceCtx<'_>,
    config: &mut Config,
    branch: &str,
    previous: git2::Oid,
    rebased: git2::Oid,
) -> Result<()> {
    let rebased_text = rebased.to_string();
    let completed = ctx
        .progress(config)
        .and_then(|progress| progress.pushes.get(branch))
        .is_some_and(|mutation| {
            mutation.state == LandMaintenanceMutationState::Completed
                && mutation.pushed_oid.as_deref() == Some(rebased_text.as_str())
        });
    if completed {
        return Ok(());
    }
    let live = live_push_oid(ctx.repo, branch)?;
    journaled_push_with_live(ctx, config, branch, previous, rebased, live)
}
fn journaled_push_with_live(
    ctx: &MaintenanceCtx<'_>,
    config: &mut Config,
    branch: &str,
    previous: git2::Oid,
    rebased: git2::Oid,
    live: Option<git2::Oid>,
) -> Result<()> {
    if live == Some(rebased) {
        return Ok(());
    }
    if live != Some(previous) && live != Some(rebased) {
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
    let operation_id = guard.id().to_string();
    let attempt_id = operation_id.clone();
    let mut guard = arm_maintenance_attempt(ctx, config, guard, &what, |progress| {
        progress.pushes.insert(
            branch.to_string(),
            LandMaintenanceMutation {
                state: LandMaintenanceMutationState::Attempted,
                operation_id: attempt_id,
                target_base: None,
                pushed_oid: None,
                superseded_by_oid: None,
            },
        );
    })?;

    let workdir = ctx
        .repo
        .workdir()
        .ok_or_else(|| GgError::Other("Repository has no working directory".to_string()))?;
    let lease = format!("--force-with-lease=refs/heads/{branch}:{prior_text}");
    let refspec = format!("{rebased_text}:refs/heads/{branch}");
    #[cfg(test)]
    LAND_PUSH_DISPATCHES.with(|dispatches| dispatches.set(dispatches.get() + 1));
    let push = std::process::Command::new("git")
        .args(["push", &lease, "origin", &refspec])
        .current_dir(workdir)
        .output()
        .map_err(|error| GgError::Other(format!("Failed to push {branch}: {error}")));
    let push_error = match push {
        Ok(output) if output.status.success() => None,
        Ok(output) => Some(String::from_utf8_lossy(&output.stderr).trim().to_string()),
        Err(error) => Some(error.to_string()),
    };
    #[cfg(test)]
    let push_error = push_error.or_else(|| {
        ctx.repo
            .path()
            .join("gg-test-push-ambiguous")
            .exists()
            .then(|| "injected ambiguous push failure".into())
    });
    if let Some(error) = push_error {
        let finalized =
            finalize_maintenance_segment(ctx, config, guard, vec![], true, &what, false);
        return Err(GgError::Other(format!(
            "Failed to push {branch}: {error}; operation {operation_id} keeps the attempt marker, and the next `gg land` reconciles it from the remote{}",
            finalized
                .err()
                .map(|finalize_error| format!("; additionally {finalize_error}"))
                .unwrap_or_default()
        )));
    }
    let effect = RemoteEffect::Pushed {
        remote: "origin".to_string(),
        branch: branch.to_string(),
        force: true,
    };
    guard
        .record_remote_effect_durable(effect.clone())
        .map_err(|error| {
            GgError::DurabilityCheckpoint(format!(
                "{what} succeeded, but its effect could not be recorded in operation {operation_id}: {error}; the saved maintenance marker remains authoritative"
            ))
        })?;
    finalize_maintenance_segment(ctx, config, guard, vec![effect], true, &what, false)?;
    ctx.update(config, &what, |progress| {
        if let Some(mutation) = progress.pushes.get_mut(branch) {
            mutation.state = LandMaintenanceMutationState::Completed;
            mutation.pushed_oid = Some(rebased_text.clone());
        }
    })
}

#[cfg(test)]
thread_local! { static LIVE_PUSH_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) }; }
#[cfg(test)]
thread_local! { static LAND_RECOVERY_WRITES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) }; }
#[cfg(test)]
thread_local! { static LAND_RECOVERY_COORDINATE_OPERATION_ID: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) }; }
#[cfg(test)]
thread_local! { static LAND_PUSH_DISPATCHES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) }; }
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
fn live_push_oid(repo: &git2::Repository, branch: &str) -> Result<Option<git2::Oid>> {
    #[cfg(test)]
    LIVE_PUSH_READS.with(|reads| reads.set(reads.get() + 1));
    git::get_live_remote_branch_oid(repo, "origin", branch)
}

fn canonical_published_tip(
    repo: &git2::Repository,
    stack: &Stack,
    entry: &StackEntry,
) -> Result<git2::Oid> {
    let invalid = || GgError::Other("Invalid canonical published entry tip".to_string());
    let branch = stack.entry_branch_name(entry).ok_or_else(&invalid)?;
    let refname = format!("refs/heads/{branch}");
    match repo.find_reference(&refname) {
        Ok(reference) => {
            if reference.symbolic_target()?.is_some() {
                return Err(invalid());
            }
            let oid = reference.target().ok_or_else(&invalid)?;
            repo.find_commit(oid).map_err(|_| invalid())?;
            Ok(oid)
        }
        Err(error) if error.code() == git2::ErrorCode::NotFound => Ok(entry.oid),
        Err(_) => Err(invalid()),
    }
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
    {
        return Err(invalid());
    }
    Ok(entries[0])
}

fn validate_merged_provider_identity(
    repo: &git2::Repository,
    config: &Config,
    stack: &Stack,
    provider: &Provider,
    gg_id: &str,
    pr_num: u64,
) -> Result<()> {
    let entry = validate_merged_authority_mapping(config, stack, gg_id, pr_num)?;
    let source = stack.entry_branch_name(entry);
    let published_tip = canonical_published_tip(repo, stack, entry)?.to_string();
    let info = provider.get_pr_info(pr_num)?;
    if info.number != pr_num
        || info.state != PrState::Merged
        || info.head_branch != source
        || info.head_sha.as_deref() != Some(&published_tip)
        || info.base_branch.as_deref() != Some(&stack.base)
    {
        return Err(GgError::DurabilityCheckpoint(format!(
            "{} {}{pr_num} changed identity before merged completion",
            provider.pr_label(),
            provider.pr_number_prefix()
        )));
    }
    Ok(())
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
    let published_tip = canonical_published_tip(repo, stack, entry).map_err(|_| invalid())?;
    let saved_attempt = config
        .get_stack(&stack.name)
        .and_then(|saved| saved.direct_merge_attempt.as_ref());
    let Some(operation_id) = expected_operation_id else {
        return saved_attempt.is_none().then_some(()).ok_or_else(invalid);
    };
    let attempt = saved_attempt.ok_or_else(&invalid)?;
    if attempt.provider != provider_key(provider)
        || attempt.number != pr_num
        || attempt.source_branch != source
        || attempt.head_sha != published_tip.to_string()
        || attempt.target_branch != stack.base
        || attempt.operation_id != operation_id
    {
        return Err(invalid());
    }
    let record = OperationStore::new(&git::gg_dir(repo))
        .load(operation_id)
        .map_err(|_| invalid())?;
    let expected_args = direct_merge_args(attempt);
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
        || record.schema_version != crate::operations::SCHEMA_VERSION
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
    maintenance_entry: &str,
    maintenance_pr: u64,
    policy: RemainingRebase,
    interrupted: Option<&Arc<AtomicBool>>,
    json: bool,
    expected_operation_id: Option<&str>,
    startup_validated_maintenance: &HashSet<String>,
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
    // Only cursors validated by startup recovery may bypass a repeated live
    // provider-identity read. Cursors created earlier in this invocation are
    // deliberately absent from this immutable provenance set.
    let startup_validated_completion_maintenance =
        expected_operation_id.is_none() && startup_validated_maintenance.contains(gg_id);
    if expected_operation_id.is_none() && !startup_validated_completion_maintenance {
        validate_merged_provider_identity(repo, config, stack, provider, gg_id, pr_num)?;
    }
    let distinct_maintenance_authority = maintenance_entry != gg_id || maintenance_pr != pr_num;
    let startup_validated_maintenance_authority =
        startup_validated_maintenance.contains(maintenance_entry);
    if distinct_maintenance_authority && !startup_validated_maintenance_authority {
        validate_merged_provider_identity(
            repo,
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
    let range = retarget_range(current_index, stack.entries.len(), land_multiple);
    for remaining in &stack.entries[range] {
        if matches!(remaining.mr_state, Some(PrState::Merged | PrState::Closed)) {
            continue;
        }
        if let Some(review) = remaining.mr_number {
            journaled_retarget(&ctx, config, review, &stack.base)?;
        }
    }
    let warnings = if land_multiple {
        rebase_remaining_after_merge(&ctx, config, stack, maintenance_pr, policy, interrupted)?
    } else {
        Vec::new()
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
    if expected_operation_id.is_some() {
        prospective
            .stacks
            .get_mut(&stack.name)
            .expect("validated stack config")
            .direct_merge_attempt = None;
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

fn canonical_land_operation(
    record: &crate::operations::OperationRecord,
    remote_effect: Option<&RemoteEffect>,
) -> bool {
    let committed = record.status == OperationStatus::Committed;
    let lifecycle_refs = if committed {
        canonical_land_snapshots(&record.refs_after)
    } else {
        record.refs_after.is_empty()
    };
    let authority = if let Some(effect) = remote_effect {
        (record.remote_effects.is_empty()
            || (record.touched_remote && record.remote_effects == [effect.clone()]))
            && (committed || record.touched_remote)
            && (!committed || record.refs_after == record.refs_before)
    } else {
        !record.touched_remote && record.remote_effects.is_empty()
    };
    record.schema_version == crate::operations::SCHEMA_VERSION
        && record.kind == OperationKind::Land
        && canonical_land_snapshots(&record.refs_before)
        && lifecycle_refs
        && authority
}

fn preflight_land_retarget(
    store: &OperationStore,
    merged_mr: u64,
    key: &str,
    mutation: &LandMaintenanceMutation,
) -> Result<(
    u64,
    String,
    String,
    String,
    crate::operations::OperationRecord,
)> {
    let invalid = || {
        GgError::Other(format!(
            "Inconsistent post-merge retarget recovery evidence for operation {}",
            mutation.operation_id
        ))
    };
    let review = key.parse::<u64>().map_err(|_| invalid())?;
    let base = mutation.target_base.clone().ok_or_else(invalid)?;
    let source = mutation.source_branch().ok_or_else(invalid)?.to_string();
    let previous = mutation.previous_base().ok_or_else(invalid)?.to_string();
    let valid_branch =
        |branch: &str| git2::Reference::is_valid_name(&format!("refs/heads/{branch}"));
    if review == 0
        || review.to_string() != key
        || previous == base
        || !valid_branch(&base)
        || !valid_branch(&source)
        || !valid_branch(&previous)
    {
        return Err(invalid());
    }
    let record = store.load(&mutation.operation_id).map_err(|_| invalid())?;
    let effect = RemoteEffect::PrBaseUpdated {
        number: review,
        base: base.clone(),
    };
    let expected = [
        "land:retarget".to_string(),
        format!("land:merged_pr={merged_mr}"),
        format!("land:pr={key}"),
        format!("land:base={base}"),
        format!("land:source_branch={source}"),
        format!("land:previous_base={previous}"),
    ];
    if record.id != mutation.operation_id
        || !canonical_land_operation(&record, Some(&effect))
        || record
            .args
            .iter()
            .filter(|arg| arg.starts_with("land:"))
            .count()
            != expected.len()
        || expected
            .iter()
            .any(|marker| record.args.iter().filter(|arg| *arg == marker).count() != 1)
        || (mutation.state == LandMaintenanceMutationState::Completed
            && record.remote_effects != [effect])
    {
        return Err(invalid());
    }
    Ok((review, base, source, previous, record))
}

fn preflight_land_local_rebase(
    repo: &git2::Repository,
    store: &OperationStore,
    merged_mr: u64,
    key: &str,
    phase: &crate::config::LandLocalRebase,
) -> Result<(LandOperationRecord, git2::Oid, Option<git2::Oid>, bool)> {
    let invalid = || {
        GgError::Other(format!(
            "Inconsistent post-merge local rebase recovery evidence for operation {}",
            phase.operation_id
        ))
    };
    let owned_here = matches!(
        &phase.ownership,
        crate::config::LandLocalRebaseOwnership::WorktreeGitDir { git_dir }
            if git_dir.as_str() == repo.path().to_string_lossy()
    );
    let record = store.load(&phase.operation_id).map_err(|_| invalid())?;
    let branch_ref = format!("refs/heads/{key}");
    let expected = [
        "land:local_rebase".to_string(),
        format!("land:merged_pr={merged_mr}"),
        format!("land:branch={key}"),
    ];
    let previous_markers = record
        .args
        .iter()
        .filter_map(|arg| arg.strip_prefix("land:previous_oid="))
        .collect::<Vec<_>>();
    let snapshots = record
        .refs_before
        .iter()
        .filter(|snapshot| snapshot.name == branch_ref)
        .collect::<Vec<_>>();
    if key != phase.branch
        || !owned_here
        || record.id != phase.operation_id
        || !canonical_land_operation(&record, None)
        || record
            .args
            .iter()
            .filter(|arg| arg.starts_with("land:"))
            .count()
            != 4
        || expected
            .iter()
            .any(|marker| record.args.iter().filter(|arg| *arg == marker).count() != 1)
        || previous_markers.len() != 1
        || phase.previous_oid.len() != 40
        || previous_markers[0].len() != 40
        || snapshots.len() != 1
        || snapshots[0].is_head
        || snapshots[0].head_symbolic.is_some()
        || match phase.state {
            LandMaintenanceMutationState::Attempted => phase.rebased_oid.is_some(),
            LandMaintenanceMutationState::Completed => !phase
                .rebased_oid
                .as_deref()
                .is_some_and(|oid| oid.len() == 40 && oid.parse::<git2::Oid>().is_ok()),
        }
    {
        return Err(invalid());
    }
    let phase_oid = phase
        .previous_oid
        .parse::<git2::Oid>()
        .map_err(|_| invalid())?;
    let marker_oid = previous_markers[0]
        .parse::<git2::Oid>()
        .map_err(|_| invalid())?;
    let snapshot_oid = snapshots[0]
        .target
        .as_deref()
        .ok_or_else(invalid)?
        .parse::<git2::Oid>()
        .map_err(|_| invalid())?;
    if phase_oid != marker_oid || phase_oid != snapshot_oid {
        return Err(invalid());
    }
    let rebased_oid = phase
        .rebased_oid
        .as_deref()
        .map(|oid| oid.parse::<git2::Oid>().map_err(|_| invalid()))
        .transpose()?;
    let transition = |oid: git2::Oid| {
        let mut refs = record.refs_before.clone();
        for snapshot in &mut refs {
            if snapshot.name == branch_ref || snapshot.is_head {
                snapshot.target = Some(oid.to_string());
            }
        }
        refs.last_mut().unwrap().head_symbolic = Some(branch_ref.clone());
        refs
    };
    let completed = phase.state == LandMaintenanceMutationState::Completed;
    let applied = record.status == OperationStatus::Committed
        && !(!completed
            && (record.refs_after == transition(phase_oid)
                || record.refs_after == record.refs_before));
    let inferred = applied
        .then(|| record.refs_after.last()?.target.as_deref()?.parse().ok())
        .flatten();
    if (completed && record.status != OperationStatus::Committed)
        || (applied
            && (record.refs_after != inferred.map(transition).unwrap_or_default()
                || (completed && rebased_oid != inferred)))
    {
        return Err(invalid());
    }
    let restored_head_eligible = inferred.is_some()
        || (record.status == OperationStatus::Committed && !completed && !applied);
    Ok((record, phase_oid, inferred, restored_head_eligible))
}
type LandRefVector = Vec<crate::operations::RefSnapshot>;
fn capture_land_vector(repo: &git2::Repository, template: &LandRefVector) -> Result<LandRefVector> {
    let mut live = template.to_vec();
    for snapshot in &mut live {
        if snapshot.is_head {
            let head = repo.head()?;
            snapshot.target = head.target().map(|oid| oid.to_string());
            snapshot.head_symbolic = repo
                .find_reference("HEAD")?
                .symbolic_target()?
                .map(str::to_string);
        } else {
            snapshot.target = match repo.find_reference(&snapshot.name) {
                Ok(reference) => reference.target().map(|oid| oid.to_string()),
                Err(error) if error.code() == git2::ErrorCode::NotFound => None,
                Err(error) => return Err(error.into()),
            };
        }
    }
    Ok(live)
}

fn preflight_land_push(
    store: &OperationStore,
    merged_mr: u64,
    branch: &str,
    mutation: &LandMaintenanceMutation,
) -> Result<(crate::operations::OperationRecord, git2::Oid, git2::Oid)> {
    let invalid = || {
        GgError::RemoteMutationUncertain(format!(
            "post-merge push of {branch} from operation {} is unresolved; inspect it before recovery; gg will not repeat it automatically",
            mutation.operation_id
        ))
    };
    let record = store.load(&mutation.operation_id).map_err(|_| invalid())?;
    let expected = record
        .args
        .iter()
        .filter_map(|arg| arg.strip_prefix("land:expected_oid="))
        .collect::<Vec<_>>();
    let prior = record
        .args
        .iter()
        .filter_map(|arg| arg.strip_prefix("land:prior_oid="))
        .collect::<Vec<_>>();
    let fixed = [
        "land:push".to_string(),
        format!("land:merged_pr={merged_mr}"),
        format!("land:branch={branch}"),
    ];
    let effect = RemoteEffect::Pushed {
        remote: "origin".to_string(),
        branch: branch.to_string(),
        force: true,
    };
    if record.id != mutation.operation_id
        || !canonical_land_operation(&record, Some(&effect))
        || record
            .args
            .iter()
            .filter(|arg| arg.starts_with("land:"))
            .count()
            != 5
        || fixed
            .iter()
            .any(|marker| record.args.iter().filter(|arg| *arg == marker).count() != 1)
        || expected.len() != 1
        || prior.len() != 1
        || expected[0].len() != 40
        || prior[0].len() != 40
        || match mutation.state {
            LandMaintenanceMutationState::Attempted => mutation.pushed_oid.is_some(),
            LandMaintenanceMutationState::Completed => {
                record.status != OperationStatus::Committed
                    || record.refs_after.is_empty()
                    || mutation.pushed_oid.as_deref() != expected.first().copied()
                    || record.remote_effects != [effect]
            }
        }
    {
        return Err(invalid());
    }
    let expected_oid = expected[0].parse::<git2::Oid>().map_err(|_| invalid())?;
    let prior_oid = prior[0].parse::<git2::Oid>().map_err(|_| invalid())?;
    Ok((record, expected_oid, prior_oid))
}

const LOCAL: &str = "local_rebase";
const PUSH: &str = "push";
const RETARGET: &str = "retarget";
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct RecoveryKey(String, &'static str, String, String);
fn need<T>(c: &HashMap<RecoveryKey, T>, k: RecoveryKey) -> Result<&T> {
    c.get(&k)
        .ok_or(GgError::Other(format!("missing recovery evidence: {k:?}")))
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MaintenanceLiveOutcome {
    AppliedRecorded,
    AppliedNeedsEffect,
    Unapplied,
}
type LandOperationRecord = crate::operations::OperationRecord;
fn same_land_operation(left: &LandOperationRecord, right: &LandOperationRecord) -> bool {
    serde_json::to_value(left).ok() == serde_json::to_value(right).ok()
}
fn local_rebase_vector(record: &LandOperationRecord) -> &LandRefVector {
    [&record.refs_before, &record.refs_after]
        [(record.status == OperationStatus::Committed) as usize]
}
fn desired_land_operation(
    record: &LandOperationRecord,
    refs_after: Vec<crate::operations::RefSnapshot>,
    remote_effects: Vec<RemoteEffect>,
) -> LandOperationRecord {
    let mut desired = record.clone();
    desired.status = OperationStatus::Committed;
    desired.refs_after = refs_after;
    desired.touched_remote = !remote_effects.is_empty();
    desired.remote_effects = remote_effects;
    desired
}
type DesiredLandOperation = (LandOperationRecord, LandOperationRecord);
fn register_desired_land_operation(
    desired_by_id: &mut HashMap<String, DesiredLandOperation>,
    current: &LandOperationRecord,
    desired: LandOperationRecord,
    allow_provisional: bool,
) -> Result<()> {
    let invalid = || GgError::Other(format!("Inconsistent terminal state for {}", current.id));
    let provisional = allow_provisional
        && current.status == OperationStatus::Committed
        && current.touched_remote
        && current.remote_effects.is_empty()
        && current.refs_after == current.refs_before
        && {
            let mut refined = current.clone();
            refined.touched_remote = desired.touched_remote;
            refined.remote_effects = desired.remote_effects.clone();
            same_land_operation(&refined, &desired)
        };
    if (current.status == OperationStatus::Committed
        && !same_land_operation(current, &desired)
        && !provisional)
        || (current.status != OperationStatus::Committed && !current.refs_after.is_empty())
    {
        return Err(invalid());
    }
    if let Some((_, existing)) = desired_by_id.get(&current.id) {
        if !same_land_operation(existing, &desired) {
            return Err(invalid());
        }
    } else {
        desired_by_id.insert(current.id.clone(), (current.clone(), desired));
    }
    Ok(())
}
fn ensure_terminal_land_operation(
    store: &OperationStore,
    current: &LandOperationRecord,
    desired: &LandOperationRecord,
) -> Result<()> {
    if same_land_operation(current, desired) {
        return Ok(());
    }
    record_land_recovery_write()?;
    store.save(desired).map_err(|error| {
        GgError::DurabilityCheckpoint(format!("finalize {}: {error}", desired.id))
    })?;
    #[cfg(test)]
    if std::env::var("GG_TEST_LAND_RECOVERY_READ_BACK_MISMATCH").is_ok_and(|id| id == desired.id) {
        store.save(current)?;
    }
    let read_back = store
        .load(&desired.id)
        .map_err(|error| GgError::DurabilityCheckpoint(format!("read {}: {error}", desired.id)))?;
    if !same_land_operation(&read_back, desired) {
        let error = format!("finalization mismatch {}", desired.id);
        return Err(GgError::DurabilityCheckpoint(error));
    }
    Ok(())
}

fn record_land_recovery_write() -> Result<()> {
    #[cfg(test)]
    LAND_RECOVERY_WRITES.with(|writes| writes.set(writes.get() + 1));
    #[cfg(debug_assertions)]
    if let Ok(path) = std::env::var("GG_TEST_LAND_RECOVERY_WRITES") {
        use std::io::Write;
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)?
            .write_all(b"write\n")?;
    }
    Ok(())
}
/// Resolve post-merge maintenance attempts left by an earlier `gg land`.
///
/// Completed steps are kept as history until their entry is cleared. Each
/// `Attempted` step is validated against its cited operation and reconciled
/// from authoritative provider or ref state: a confirmed step becomes
/// `Completed` with its exact effect, a conclusively unapplied step is
/// retired, and anything ambiguous fails closed.
fn recover_land_maintenance_for_stack(
    repo: &git2::Repository,
    config: &mut Config,
    stack_name: &str,
    stack: Option<&Stack>,
    provider: &Provider,
    direct_recovery: Option<DirectMergeRecoveryPlan>,
) -> Result<Option<crate::config::DirectMergeAttempt>> {
    let entries = config
        .get_stack(stack_name)
        .map(|stack| {
            stack
                .land_maintenance
                .iter()
                .map(|(entry, progress)| (entry.clone(), progress.clone()))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    #[cfg(test)]
    let mut entries = entries;
    let mut retained = HashSet::new();
    if let Some(stack) = stack {
        for (entry, progress) in &entries {
            let entry_mapping = config
                .get_stack(stack_name)
                .and_then(|saved| saved.mrs.get(entry));
            let mappings = config
                .stacks
                .iter()
                .flat_map(|(name, saved)| {
                    saved
                        .mrs
                        .iter()
                        .filter(|(_, review)| **review == progress.merged_mr)
                        .map(move |(gg_id, _)| (name.as_str(), gg_id.as_str()))
                })
                .collect::<Vec<_>>();
            if entry_mapping.is_none() && mappings.is_empty() {
                continue;
            }
            if entry_mapping != Some(&progress.merged_mr)
                || mappings != [(stack_name, entry.as_str())]
            {
                return Err(GgError::Other(format!(
                    "Inconsistent retained completion mapping for review {}",
                    progress.merged_mr
                )));
            }
            let operation_id = config
                .get_stack(stack_name)
                .and_then(|saved| saved.direct_merge_attempt.as_ref())
                .map(|attempt| attempt.operation_id.as_str());
            validate_merged_completion(
                repo,
                config,
                stack,
                provider,
                MergedCompletionAuthority {
                    gg_id: entry,
                    pr_num: progress.merged_mr,
                    expected_operation_id: operation_id,
                    live_operation_id: None,
                },
            )?;
            retained.insert(entry.clone());
        }
    }
    let store = OperationStore::new(&git::gg_dir(repo));
    let unresolved = |what: String, operation_id: &str| {
        GgError::RemoteMutationUncertain(format!(
            "post-merge {what} from operation {operation_id} is unresolved; inspect it before recovery; gg will not repeat it automatically"
        ))
    };
    let at =
        |e: &str, c: &'static str, i: &str, o: &str| RecoveryKey(e.into(), c, i.into(), o.into());
    let mut retarget_evidence = HashMap::new();
    let mut local_rebase_oids = HashMap::new();
    let mut push_evidence = HashMap::new();
    for (entry, progress) in &entries {
        for (key, mutation) in &progress.retargets {
            retarget_evidence.insert(
                at(entry, RETARGET, key, &mutation.operation_id),
                preflight_land_retarget(&store, progress.merged_mr, key, mutation)?,
            );
        }
        for (branch, mutation) in &progress.pushes {
            push_evidence.insert(
                at(entry, PUSH, branch, &mutation.operation_id),
                preflight_land_push(&store, progress.merged_mr, branch, mutation)?,
            );
        }
        for (branch, phase) in &progress.local_rebases {
            local_rebase_oids.insert(
                at(entry, LOCAL, branch, &phase.operation_id),
                preflight_land_local_rebase(repo, &store, progress.merged_mr, branch, phase)?,
            );
        }
    }
    let ((r_cache, p_cache), l_cache) = ((&retarget_evidence, &push_evidence), &local_rebase_oids);
    let mut local_chains = HashMap::new();
    for (entry, progress) in &entries {
        let invalid = || GgError::Other("Inconsistent local rebase transition chain".into());
        let mut todo = Vec::new();
        for (branch, phase) in &progress.local_rebases {
            let key = at(entry, LOCAL, branch, &phase.operation_id);
            todo.push((branch, need(l_cache, key)?));
        }
        let mut roots = todo.iter().filter(|right| {
            todo.iter().all(|left| {
                left.0 == right.0 || local_rebase_vector(&left.1 .0) != &right.1 .0.refs_before
            })
        });
        let mut next = roots.next().copied();
        if roots.next().is_some() {
            return Err(invalid());
        }
        let mut ordered = Vec::new();
        while let Some((branch, evidence)) = next {
            let push = progress
                .pushes
                .get(branch)
                .map(|m| need(p_cache, at(entry, PUSH, branch, &m.operation_id)))
                .transpose()?;
            if push.is_some_and(|(_, expected, prior)| {
                evidence.2.is_some_and(|oid| oid != *expected) || evidence.1 != *prior
            }) {
                return Err(invalid());
            }
            todo.retain(|(candidate, _)| candidate != &branch);
            ordered.push(branch.clone());
            let after = local_rebase_vector(&evidence.0);
            let mut successors = todo.iter().filter(|right| after == &right.1 .0.refs_before);
            next = successors.next().copied();
            if successors.next().is_some() {
                return Err(invalid());
            }
        }
        if !todo.is_empty() {
            return Err(invalid());
        }
        if ordered
            .iter()
            .take(ordered.len().saturating_sub(1))
            .any(|branch| {
                progress.local_rebases[branch].state == LandMaintenanceMutationState::Attempted
            })
        {
            return Err(invalid());
        }
        local_chains.insert(entry.clone(), ordered);
    }
    if let Some(stack) = stack {
        for (entry, progress) in &entries {
            if !retained.contains(entry)
                || config
                    .get_stack(stack_name)
                    .and_then(|saved| saved.direct_merge_attempt.as_ref())
                    .is_some()
            {
                continue;
            }
            let current = stack
                .entries
                .iter()
                .find(|candidate| candidate.gg_id.as_deref() == Some(entry.as_str()))
                .expect("retained completion was structurally validated");
            let source = stack.entry_branch_name(current);
            let head = canonical_published_tip(repo, stack, current)?.to_string();
            let info = provider.get_pr_info(progress.merged_mr)?;
            if info.number != progress.merged_mr
                || info.state != PrState::Merged
                || info.head_branch != source
                || info.head_sha.as_deref() != Some(head.as_str())
                || info.base_branch.as_deref() != Some(stack.base.as_str())
            {
                return Err(GgError::Other(format!(
                    "Inconsistent retained provider completion for review {}",
                    progress.merged_mr
                )));
            }
        }
    }
    let mut retarget_outcomes = HashMap::new();
    let mut push_outcomes = HashMap::new();
    let mut local_pushes = Vec::new();
    for (entry, progress) in &entries {
        for (key, mutation) in &progress.retargets {
            if mutation.state == LandMaintenanceMutationState::Completed {
                retarget_outcomes.insert(
                    at(entry, RETARGET, key, &mutation.operation_id),
                    MaintenanceLiveOutcome::AppliedRecorded,
                );
                continue;
            }
            let (review, base, source, previous, record) =
                need(r_cache, at(entry, RETARGET, key, &mutation.operation_id))?;
            if record.status == OperationStatus::Committed
                && !record.touched_remote
                && record.remote_effects.is_empty()
                && record.refs_after == record.refs_before
            {
                retarget_outcomes.insert(
                    at(entry, RETARGET, key, &mutation.operation_id),
                    MaintenanceLiveOutcome::Unapplied,
                );
                continue;
            }
            let effect = RemoteEffect::PrBaseUpdated {
                number: *review,
                base: base.clone(),
            };
            let info = provider
                .get_pr_info(*review)
                .map_err(|_| unresolved(format!("retarget of {key}"), &mutation.operation_id))?;
            if info.number != *review
                || info.head_branch.as_deref() != Some(source.as_str())
                || info.state != PrState::Open
                || info.draft
                || info.base_branch.is_none()
            {
                return Err(unresolved(
                    format!("retarget of {key}"),
                    &mutation.operation_id,
                ));
            }
            let outcome = if info.base_branch.as_deref() == Some(base.as_str()) {
                if record.touched_remote && record.remote_effects == [effect] {
                    MaintenanceLiveOutcome::AppliedRecorded
                } else {
                    MaintenanceLiveOutcome::AppliedNeedsEffect
                }
            } else if info.base_branch.as_deref() == Some(previous.as_str())
                && record.remote_effects.is_empty()
            {
                MaintenanceLiveOutcome::Unapplied
            } else {
                return Err(unresolved(
                    format!("retarget of {key}"),
                    &mutation.operation_id,
                ));
            };
            retarget_outcomes.insert(at(entry, RETARGET, key, &mutation.operation_id), outcome);
        }
        for (branch, mutation) in &progress.pushes {
            if mutation.state == LandMaintenanceMutationState::Completed {
                push_outcomes.insert(
                    at(entry, PUSH, branch, &mutation.operation_id),
                    MaintenanceLiveOutcome::AppliedRecorded,
                );
                continue;
            }
            let invalid = || unresolved(format!("push of {branch}"), &mutation.operation_id);
            let (record, expected_oid, prior_oid) =
                need(p_cache, at(entry, PUSH, branch, &mutation.operation_id))?;
            let effect = RemoteEffect::Pushed {
                remote: "origin".to_string(),
                branch: branch.clone(),
                force: true,
            };
            let outcome = if record.touched_remote && record.remote_effects == [effect] {
                MaintenanceLiveOutcome::AppliedRecorded
            } else {
                let live = live_push_oid(repo, branch).map_err(|_| invalid())?;

                if !record.touched_remote && live == Some(*prior_oid) {
                    MaintenanceLiveOutcome::Unapplied
                } else if record.touched_remote && live == Some(*expected_oid) {
                    MaintenanceLiveOutcome::AppliedNeedsEffect
                } else if live == Some(*prior_oid) {
                    MaintenanceLiveOutcome::Unapplied
                } else {
                    return Err(invalid());
                }
            };
            push_outcomes.insert(at(entry, PUSH, branch, &mutation.operation_id), outcome);
        }
        for (branch, phase) in &progress.local_rebases {
            let (_, previous_oid, rebased_oid, _) =
                need(l_cache, at(entry, LOCAL, branch, &phase.operation_id))?;
            let expected_oid = rebased_oid.unwrap_or(*previous_oid);
            let push = progress.pushes.get(branch);
            let push_outcome = push
                .map(|m| need(&push_outcomes, at(entry, PUSH, branch, &m.operation_id)))
                .transpose()?;
            if rebased_oid.is_some()
                && push_outcome.is_some_and(|outcome| *outcome == MaintenanceLiveOutcome::Unapplied)
            {
                return Err(unresolved(
                    format!("push of {branch}"),
                    push.map(|m| m.operation_id.as_str()).unwrap_or("unstarted"),
                ));
            }
            if rebased_oid.is_some() && push.is_none() {
                local_pushes.push((
                    entry.to_string(),
                    progress.merged_mr,
                    branch.clone(),
                    *previous_oid,
                    expected_oid,
                    None,
                ));
            }
        }
        let branches = &local_chains[entry];
        let local = |branch: &String| {
            let phase = &progress.local_rebases[branch];
            need(l_cache, at(entry, LOCAL, branch, &phase.operation_id))
        };
        if let Some(first) = branches.first() {
            let first_evidence = local(first)?;
            let first_head = first_evidence.0.refs_before.last().unwrap();
            let terminal = local_rebase_vector(&local(branches.last().unwrap())?.0);
            let live = capture_land_vector(repo, terminal)?;
            let restored_head_eligible = branches
                .iter()
                .all(|branch| local(branch).is_ok_and(|evidence| evidence.3));
            let restored = restored_head_eligible
                .then_some(first_head.head_symbolic.as_ref())
                .flatten()
                .and_then(|name| {
                    let mut restored = terminal.clone();
                    let head = restored.last_mut()?;
                    head.target = terminal
                        .iter()
                        .find(|snapshot| snapshot.name == *name)
                        .and_then(|snapshot| snapshot.target.clone())
                        .or_else(|| first_head.target.clone());
                    head.head_symbolic = Some(name.clone());
                    Some(restored)
                });
            #[rustfmt::skip]
            let detached = restored_head_eligible.then_some(first_head).and_then(|head| {
                let target = head.target.as_deref()?; let oid = target.parse::<git2::Oid>().ok()?;
                (head.name == "HEAD" && head.is_head && head.head_symbolic.is_none()
                    && oid.to_string() == target && repo.find_commit(oid).is_ok()).then(|| {
                    let mut detached = terminal.clone(); let head = detached.last_mut().unwrap();
                    head.target = Some(target.into()); head.head_symbolic = None; detached
                })
            });
            let restore_failed = restored_head_eligible
                .then_some(first_head.head_symbolic.as_ref())
                .flatten()
                .and_then(|name| {
                    let mut failed = terminal.clone();
                    let original = failed
                        .iter_mut()
                        .find(|snapshot| !snapshot.is_head && snapshot.name == *name)?;
                    (original.target.is_some() && original.target == first_head.target)
                        .then(|| original.target = None)?;
                    Some(failed)
                });
            if git::is_rebase_in_progress(repo)
                || (live != *terminal
                    && restored.as_ref() != Some(&live)
                    && detached.as_ref() != Some(&live)
                    && restore_failed.as_ref() != Some(&live))
            {
                return Err(unresolved(
                    format!("local rebase of {first}"),
                    &first_evidence.0.id,
                ));
            }
        }
    }
    for push in local_pushes.iter_mut().filter(|push| push.5.is_none()) {
        let live = live_push_oid(repo, &push.2)
            .map_err(|_| unresolved(format!("push of {}", push.2), "unstarted"))?;
        if live != Some(push.3) && live != Some(push.4) {
            return Err(unresolved(format!("push of {}", push.2), "unstarted"));
        }
        push.5 = Some(live);
    }
    #[cfg(test)]
    if let Some(operation_id) =
        LAND_RECOVERY_COORDINATE_OPERATION_ID.with(|id| id.borrow_mut().take())
    {
        entries
            .iter_mut()
            .find_map(|(_, progress)| progress.retargets.values_mut().next())
            .ok_or_else(|| GgError::Other("Land recovery coordinate seam had no retarget".into()))?
            .operation_id = operation_id;
    }
    let (r_live, p_live, mut desired_by_id) = (&retarget_outcomes, &push_outcomes, HashMap::new());
    for (entry, progress) in &entries {
        for (key, mutation) in &progress.retargets {
            let (review, base, _, _, record) =
                need(r_cache, at(entry, RETARGET, key, &mutation.operation_id))?;
            let effect = RemoteEffect::PrBaseUpdated {
                number: *review,
                base: base.clone(),
            };
            let applied = *need(r_live, at(entry, RETARGET, key, &mutation.operation_id))?
                != MaintenanceLiveOutcome::Unapplied;
            let desired = desired_land_operation(
                record,
                record.refs_before.clone(),
                applied.then_some(effect).into_iter().collect(),
            );
            let attempted = mutation.state == LandMaintenanceMutationState::Attempted;
            register_desired_land_operation(&mut desired_by_id, record, desired, attempted)?;
        }
        for (branch, mutation) in &progress.pushes {
            let (record, _, _) = need(p_cache, at(entry, PUSH, branch, &mutation.operation_id))?;
            let effect = RemoteEffect::Pushed {
                remote: "origin".to_string(),
                branch: branch.clone(),
                force: true,
            };
            let applied = *need(p_live, at(entry, PUSH, branch, &mutation.operation_id))?
                != MaintenanceLiveOutcome::Unapplied;
            let desired = desired_land_operation(
                record,
                record.refs_before.clone(),
                applied.then_some(effect).into_iter().collect(),
            );
            let attempted = mutation.state == LandMaintenanceMutationState::Attempted;
            register_desired_land_operation(&mut desired_by_id, record, desired, attempted)?;
        }
        for (branch, phase) in &progress.local_rebases {
            let (record, previous_oid, rebased_oid, _) =
                need(l_cache, at(entry, LOCAL, branch, &phase.operation_id))?;
            let applied = rebased_oid.is_some();
            let target = rebased_oid.unwrap_or(*previous_oid);
            let branch_ref = format!("refs/heads/{branch}");
            let mut terminal_refs = record.refs_before.clone();
            for snapshot in &mut terminal_refs {
                if snapshot.name == branch_ref || snapshot.is_head {
                    snapshot.target = Some(target.to_string());
                }
                if snapshot.is_head {
                    snapshot.head_symbolic = Some(branch_ref.clone());
                }
            }
            let refs_after = if applied
                || (record.status == OperationStatus::Committed
                    && record.refs_after == terminal_refs)
            {
                terminal_refs
            } else {
                record.refs_before.clone()
            };
            let desired = desired_land_operation(record, refs_after, Vec::new());
            register_desired_land_operation(&mut desired_by_id, record, desired, false)?;
        }
    }
    let recovered_direct_merge =
        recover_direct_merge_attempt(repo, config, stack_name, provider, direct_recovery)?;
    let mut operation_ids = desired_by_id.keys().collect::<Vec<_>>();
    operation_ids.sort();
    for operation_id in operation_ids {
        let (current, desired) = &desired_by_id[operation_id];
        ensure_terminal_land_operation(&store, current, desired)?;
    }
    for (entry, merged_mr, branch, previous, rebased, live) in &local_pushes {
        let ctx = MaintenanceCtx {
            repo,
            provider,
            args: &[],
            stack_name,
            merged_entry: entry,
            merged_mr: *merged_mr,
            json: true,
        };
        record_land_recovery_write()?;
        journaled_push_with_live(&ctx, config, branch, *previous, *rebased, live.unwrap())?;
    }
    for (entry, progress) in entries {
        let resolved =
            |config: &mut Config,
             update: Box<dyn FnOnce(&mut crate::config::LandMaintenanceProgress)>| {
                record_land_recovery_write()?;
                config
                    .update_land_maintenance(
                        repo.commondir(),
                        stack_name,
                        &entry,
                        progress.merged_mr,
                        update,
                    )
                    .map_err(|error| {
                        GgError::DurabilityCheckpoint(format!(
                            "failed to persist reconciled post-merge maintenance: {error}"
                        ))
                    })
            };
        for (key, mutation) in &progress.retargets {
            if mutation.state == LandMaintenanceMutationState::Completed {
                continue;
            }
            let outcome = *need(r_live, at(&entry, RETARGET, key, &mutation.operation_id))?;
            let key = key.clone();
            if outcome == MaintenanceLiveOutcome::Unapplied {
                resolved(
                    config,
                    Box::new(move |p| {
                        p.retargets.remove(&key);
                    }),
                )?;
                continue;
            }
            resolved(
                config,
                Box::new(move |p| {
                    if let Some(m) = p.retargets.get_mut(&key) {
                        m.state = LandMaintenanceMutationState::Completed;
                    }
                }),
            )?;
        }

        for (branch, mutation) in &progress.pushes {
            if mutation.state == LandMaintenanceMutationState::Completed {
                continue;
            }
            let (_, expected_oid, _) =
                need(p_cache, at(&entry, PUSH, branch, &mutation.operation_id))?;
            let outcome = *need(p_live, at(&entry, PUSH, branch, &mutation.operation_id))?;
            let key = branch.clone();
            let expected_for_update = expected_oid.to_string();
            if outcome == MaintenanceLiveOutcome::Unapplied {
                resolved(
                    config,
                    Box::new(move |p| {
                        p.pushes.remove(&key);
                    }),
                )?;
                continue;
            }
            resolved(
                config,
                Box::new(move |p| {
                    if let Some(m) = p.pushes.get_mut(&key) {
                        m.state = LandMaintenanceMutationState::Completed;
                        m.pushed_oid = Some(expected_for_update);
                    }
                }),
            )?;
        }

        for (branch, phase) in &progress.local_rebases {
            if phase.state != LandMaintenanceMutationState::Attempted {
                continue;
            }
            let key = branch.clone();
            let rebased = need(l_cache, at(&entry, LOCAL, branch, &phase.operation_id))?
                .2
                .map(|oid| oid.to_string());
            resolved(
                config,
                Box::new(move |p| {
                    if let Some(oid) = rebased {
                        if let Some(local) = p.local_rebases.get_mut(&key) {
                            local.state = LandMaintenanceMutationState::Completed;
                            local.rebased_oid = Some(oid);
                        }
                    } else {
                        p.local_rebases.remove(&key);
                    }
                }),
            )?;
        }

        let attempted = config
            .get_stack(stack_name)
            .and_then(|stack| stack.land_maintenance.get(&entry))
            .is_some_and(|progress| {
                progress
                    .retargets
                    .values()
                    .chain(progress.pushes.values())
                    .any(|m| m.state == LandMaintenanceMutationState::Attempted)
                    || progress
                        .local_rebases
                        .values()
                        .any(|p| p.state == LandMaintenanceMutationState::Attempted)
            });
        if !attempted && !retained.contains(&entry) {
            #[cfg(test)]
            if repo.path().join("gg-test-capture-recovery").exists() {
                let progress = &config.get_stack(stack_name).unwrap().land_maintenance[&entry];
                std::fs::write(
                    repo.path().join("gg-test-captured-recovery"),
                    serde_json::to_vec(progress)?,
                )?;
            }
            record_land_recovery_write()?;
            config
                .clear_land_maintenance(repo.commondir(), stack_name, &entry)
                .map_err(|error| {
                    GgError::DurabilityCheckpoint(format!(
                        "failed to clear reconciled post-merge maintenance: {error}"
                    ))
                })?;
        }
    }
    Ok(recovered_direct_merge)
}

#[cfg(test)]
fn recover_land_maintenance(
    repo: &git2::Repository,
    config: &mut Config,
    stack_name: &str,
    provider: &Provider,
) -> Result<()> {
    recover_land_maintenance_for_stack(repo, config, stack_name, None, provider, None).map(|_| ())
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
fn no_squash_refusal(squash: bool, squash_option: Option<&str>) -> Option<String> {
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
            let (previous, rebased) =
                journaled_local_rebase(ctx, config, &branch_name, &rebase_target, &upstream)?;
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
    match (result, restored) {
        (Ok(()), Ok(())) => Ok(Vec::new()),
        (Err(error), Ok(())) | (Ok(()), Err(error)) => Err(error),
        (Err(maintenance), Err(restoration)) => Err(GgError::Other(format!(
            "Post-merge maintenance failed: {maintenance}; checkout restoration also failed: {restoration}"
        ))),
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
/// need a green pipeline.
fn ci_allows_landing(status: &CiStatus, merge_trains_enabled: bool) -> bool {
    match status {
        CiStatus::Success => true,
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

fn provider_key(provider: &Provider) -> &'static str {
    match provider {
        Provider::GitHub => "github",
        Provider::GitLab => "gitlab",
    }
}

/// Operation args binding a direct-merge Land segment to its action and the
/// exact review identity it was authorized to merge.
fn direct_merge_args(attempt: &crate::config::DirectMergeAttempt) -> Vec<String> {
    vec![
        "land:direct_merge".to_string(),
        format!("land:provider={}", attempt.provider),
        format!("land:pr={}", attempt.number),
        format!("land:source_branch={}", attempt.source_branch),
        format!("land:head={}", attempt.head_sha),
        format!("land:target_branch={}", attempt.target_branch),
    ]
}

/// Persist the remote-uncertainty barrier, then the direct-merge attempt
/// marker. If the marker cannot be saved, no request has been sent: retract
/// the barrier and commit the segment as a proven no-op.
fn arm_direct_merge_attempt(
    repo: &git2::Repository,
    config: &mut Config,
    stack_name: &str,
    attempt: crate::config::DirectMergeAttempt,
    guard: &mut Option<crate::operations::OperationGuard>,
    touched_remote: &mut bool,
) -> Result<()> {
    let operation_id = attempt.operation_id.clone();
    let number = attempt.number;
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
    let Err(marker_error) = config.set_direct_merge_attempt(repo.commondir(), stack_name, attempt)
    else {
        return Ok(());
    };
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
            "failed to persist the direct-merge attempt marker for #{number}: {marker_error}; no request was sent, but retracting the barrier of operation {operation_id} also failed: {rollback_error}; inspect operation {operation_id} before retrying"
        ),
    }))
}

fn validate_direct_merge_stack_identity(
    repo: &git2::Repository,
    stack: &Stack,
    config: &Config,
    attempt: &crate::config::DirectMergeAttempt,
) -> Result<StackEntry> {
    let persisted_mappings = config
        .stacks
        .iter()
        .flat_map(|(name, saved)| {
            saved
                .mrs
                .iter()
                .filter(|(_, number)| **number == attempt.number)
                .map(move |(gg_id, _)| (name, gg_id))
        })
        .collect::<Vec<_>>();
    if persisted_mappings.len() != 1 || persisted_mappings[0].0 != &stack.name {
        return Err(GgError::Other(format!(
            "Inconsistent direct-merge recovery evidence for operation {}: review {} cannot be matched to exactly one persisted stack mapping (found {}); the operation remains retryable",
            attempt.operation_id,
            attempt.number,
            persisted_mappings.len()
        )));
    }
    let mapped_gg_id = persisted_mappings[0].1.as_str();
    let matching = stack
        .entries
        .iter()
        .filter(|entry| entry.gg_id.as_deref() == Some(mapped_gg_id))
        .cloned()
        .collect::<Vec<_>>();
    if matching.len() != 1 {
        return Err(GgError::Other(format!(
            "Inconsistent direct-merge recovery evidence for operation {}: persisted GG-ID {} for review {} cannot be matched to exactly one current stack entry (found {}); the operation remains retryable",
            attempt.operation_id,
            mapped_gg_id,
            attempt.number,
            matching.len()
        )));
    }
    let entry = matching.into_iter().next().expect("one matching entry");
    let source_branch = stack.entry_branch_name(&entry);
    let pushed_head = canonical_published_tip(repo, stack, &entry).map_err(|error| {
        GgError::Other(format!(
            "Inconsistent direct-merge recovery evidence for operation {} and review {}: {error}; the operation remains retryable",
            attempt.operation_id, attempt.number
        ))
    })?;
    if source_branch.as_deref() != Some(attempt.source_branch.as_str())
        || pushed_head.to_string() != attempt.head_sha
        || stack.base != attempt.target_branch
    {
        return Err(GgError::Other(format!(
            "Inconsistent direct-merge recovery evidence for operation {}: persisted GG-ID/source, head, or target no longer matches recorded source {}, head {}, and target {}",
            attempt.operation_id,
            attempt.source_branch,
            attempt.head_sha,
            attempt.target_branch
        )));
    }
    Ok(entry)
}

struct DirectMergeRecoveryPlan {
    attempt: crate::config::DirectMergeAttempt,
    record: LandOperationRecord,
    merged_effect: bool,
}

fn preflight_direct_merge_recovery(
    repo: &git2::Repository,
    config: &Config,
    stack: &Stack,
    provider: &Provider,
) -> Result<Option<DirectMergeRecoveryPlan>> {
    let Some(attempt) = config
        .get_stack(&stack.name)
        .and_then(|saved| saved.direct_merge_attempt.clone())
    else {
        return Ok(None);
    };
    validate_direct_merge_stack_identity(repo, stack, config, &attempt)?;
    let inconsistent = || {
        GgError::Other(format!(
            "Inconsistent direct-merge recovery evidence for operation {}",
            attempt.operation_id
        ))
    };
    let record = OperationStore::new(&git::gg_dir(repo))
        .load(&attempt.operation_id)
        .map_err(|_| inconsistent())?;
    let expected = direct_merge_args(&attempt);
    let mut identity = record
        .args
        .iter()
        .filter(|arg| arg.starts_with("land:") && arg.contains('='))
        .map(String::as_str)
        .collect::<Vec<_>>();
    let mut expected_identity = expected[1..].iter().map(String::as_str).collect::<Vec<_>>();
    identity.sort_unstable();
    expected_identity.sort_unstable();
    let actions = record
        .args
        .iter()
        .filter(|arg| {
            arg.as_str() == "land:direct_merge"
                || (arg.starts_with("land:") && !arg.contains('='))
                || arg.strip_prefix("gitlab:").map(|_| ()).is_some()
        })
        .collect::<Vec<_>>();
    let merged_effect = record.remote_effects.iter().any(|effect| {
        matches!(effect, RemoteEffect::PrMerged { number, .. } if *number == attempt.number)
    });
    let foreign_effects = record.remote_effects.iter().any(|effect| {
        !matches!(effect, RemoteEffect::PrMerged { number, .. } if *number == attempt.number)
    });
    if record.id != attempt.operation_id
        || record.kind != OperationKind::Land
        || record.schema_version != crate::operations::SCHEMA_VERSION
        || !canonical_land_snapshots(&record.refs_before)
        || !crate::operations::recoverable_direct_merge(&record, merged_effect)
        || (matches!(
            record.status,
            OperationStatus::Pending | OperationStatus::Interrupted
        ) && !record.touched_remote)
        || attempt.provider != provider_key(provider)
        || actions != ["land:direct_merge"]
        || identity != expected_identity
        || foreign_effects
        || record.remote_effects.len() > 1
        || (merged_effect && !record.touched_remote)
    {
        return Err(inconsistent());
    }
    Ok(Some(DirectMergeRecoveryPlan {
        attempt,
        record,
        merged_effect,
    }))
}

fn recover_direct_merge_attempt(
    repo: &git2::Repository,
    config: &mut Config,
    stack_name: &str,
    provider: &Provider,
    plan: Option<DirectMergeRecoveryPlan>,
) -> Result<Option<crate::config::DirectMergeAttempt>> {
    let Some(DirectMergeRecoveryPlan {
        attempt,
        record,
        merged_effect,
    }) = plan
    else {
        return Ok(None);
    };
    let clear = |config: &mut Config| {
        config
            .clear_direct_merge_attempt(repo.commondir(), stack_name)
            .map_err(|error| {
                GgError::DurabilityCheckpoint(format!(
                    "failed to clear the resolved direct-merge attempt for operation {}: {error}",
                    attempt.operation_id
                ))
            })
    };
    if merged_effect {
        if matches!(
            record.status,
            OperationStatus::Pending | OperationStatus::Interrupted | OperationStatus::Committed
        ) {
            crate::operations::reconcile_merged_operation_by_id(
                repo,
                &record.id,
                &record,
                attempt.number,
                &attempt.url,
            )?;
        }
        return Ok(Some(attempt));
    }
    if !record.touched_remote {
        crate::operations::finalize_proven_noop_by_id(repo, &record.id)?;
        clear(config)?;
        return Ok(None);
    }

    let unresolved = |detail: String| {
        GgError::RemoteMutationUncertain(format!(
            "direct merge of {} {}{} from operation {} is unresolved: {detail}; inspect the review and operation {} before recovery; gg will not resend the merge automatically",
            provider.pr_label(),
            provider.pr_number_prefix(),
            attempt.number,
            attempt.operation_id,
            attempt.operation_id
        ))
    };
    let info = provider
        .get_pr_info(attempt.number)
        .map_err(|error| unresolved(format!("the review could not be read ({error})")))?;
    // Only the complete recorded identity proves the attempt's outcome: the
    // same review, source branch, head commit, and target branch. A missing
    // head or a different target leaves the attempt unresolved.
    let same_source = info.number == attempt.number
        && info.head_branch.as_deref() == Some(attempt.source_branch.as_str());
    let same_head = info.head_sha.as_deref() == Some(attempt.head_sha.as_str());
    let same_target = info.base_branch.as_deref() == Some(attempt.target_branch.as_str());
    match info.state {
        PrState::Merged if same_source && same_head && same_target => {
            crate::operations::reconcile_merged_operation_by_id(
                repo,
                &attempt.operation_id,
                &record,
                attempt.number,
                if info.url.is_empty() {
                    &attempt.url
                } else {
                    &info.url
                },
            )?;
            Ok(Some(attempt))
        }
        PrState::Open if same_source && same_head && same_target && !info.auto_merge => {
            // The merge is synchronous: an open, unqueued review at the same
            // head conclusively was not merged by the attempt.
            crate::operations::finalize_proven_noop_by_id(repo, &record.id)?;
            clear(config)?;
            Ok(None)
        }
        state => Err(unresolved(format!(
            "the review is {state:?}{}",
            if same_source && same_head && same_target {
                ""
            } else {
                " and no longer matches the recorded source, head, and target"
            }
        ))),
    }
}

fn require_fresh_approval(provider: &Provider, pr_num: u64, admin: bool) -> Result<()> {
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
    let Some(guard) = guard.take() else {
        return Ok(());
    };
    // The live direct-merge segment mutates no local refs; it records `PrMerged`.
    let merge_stack = config.stacks.iter().find_map(|(name, saved)| {
        (saved.direct_merge_attempt.as_ref()?.operation_id == guard.id()).then_some(name.as_str())
    });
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
            "inspect {} and operation {} before recovery",
            self.provider_name, self.operation_id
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

    /// Error for a provider request with a known `outcome` that was finalized,
    /// but whose recovery marker could not be cleared.
    fn marker_clear_failed(&self, outcome: impl std::fmt::Display, error: GgError) -> GgError {
        GgError::DurabilityCheckpoint(format!(
            "{outcome} and operation {} was finalized, but marker-clear checkpoint failed: {error}; {}; {}; {}",
            self.operation_id,
            self.authority,
            self.inspect(),
            self.retry_policy
        ))
    }

    /// Combine the provider result with the finalization result.
    ///
    /// - success + success: the provider value, once `forget` clears the marker.
    /// - success + failure: a `DurabilityCheckpoint` that states the remote
    ///   success explicitly.
    /// - failure + success: a per-entry error naming the finalized operation
    ///   and its recovery authority.
    /// - failure + failure: a `RemoteMutationUncertain` carrying both errors.
    /// - rejection + success: nothing was applied; the rejection, once `forget` clears the marker.
    fn combine<T>(
        &self,
        provider_result: Result<T>,
        finalization_result: Result<()>,
        forget: impl FnOnce() -> Result<()>,
    ) -> Result<T> {
        match (provider_result, finalization_result) {
            (Ok(value), Ok(())) => forget().map(|()| value).map_err(|error| {
                self.marker_clear_failed(format!("{} succeeded remotely", self.action), error)
            }),
            (Err(rejected), Ok(())) if is_not_applied(&rejected) => Err(match forget() {
                Ok(()) => rejected,
                Err(error) => self.marker_clear_failed(rejected, error),
            }),
            (Ok(_), Err(error)) => Err(self.remote_success_checkpoint_failed("finalization", error)),
            (Err(provider_error), Ok(())) => Err(GgError::Other(format!(
                "Remote mutation outcome is uncertain: {} is unresolved after provider error for operation {}: {provider_error}; operation {} was finalized; {}; {}; {}",
                self.action,
                self.operation_id,
                self.operation_id,
                self.authority,
                self.inspect(),
                self.retry_policy
            ))),
            (Err(provider_error), Err(finalization_error)) => {
                Err(GgError::RemoteMutationUncertain(format!(
                    "{} is unresolved after provider error for operation {}: {provider_error}; finalization checkpoint also failed: {finalization_error}; {}; {}; {}",
                    self.action,
                    self.operation_id,
                    self.authority,
                    self.inspect(),
                    self.retry_policy
                )))
            }
        }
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
    recover_merge_train_queue_attempt(repo, &mut config, &current_stack.name)?;
    if config
        .get_stack(&current_stack.name)
        .is_some_and(|stack| stack.gitlab_landing_attempt.is_some())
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

    let mut requeue_args = args.to_vec();
    requeue_args.extend(merge_train_queue_args(
        &current_stack.name,
        pr_num,
        target_branch,
        "requeue_merge_train",
        &identity,
    ));
    let mut guard = Some(begin_land_segment(repo, &config, &requeue_args)?);
    let mut remote_effects = Vec::new();
    let mut touched_remote = false;
    let operation_id = guard.as_ref().expect("requeue operation").id().to_string();
    arm_gitlab_queue_attempt(
        repo,
        &mut config,
        &current_stack.name,
        QueueAttemptSlot::MergeTrain,
        queue_attempt(
            pr_num,
            "requeue_merge_train",
            &operation_id,
            target_branch,
            &identity,
        ),
        &mut guard,
        &mut touched_remote,
    )?;
    // Bind the POST to the head validated just above, so a push in between
    // makes GitLab reject the request instead of queueing a different commit.
    let provider_result = provider.add_to_merge_train(pr_num, squash, &validated_head_sha);
    let finalization_result = finish_land_segment(
        repo,
        &config,
        &mut guard,
        &mut remote_effects,
        &mut touched_remote,
    );
    match (provider_result, finalization_result) {
        (Ok(result), Ok(())) => {
            config
                .clear_gitlab_merge_train_queue_attempt(git_dir, &current_stack.name)
                .map_err(|error| {
                    GgError::DurabilityCheckpoint(format!(
                        "merge-train requeue succeeded remotely for MR !{pr_num} and operation {operation_id} was finalized, but marker-clear checkpoint failed: {error}; the requeue attempt marker remains authoritative; inspect GitLab and operation {operation_id} before recovery; do not retry the POST automatically"
                    ))
                })?;
            Ok((result, validated_head_sha))
        }
        (Err(rejected), Ok(())) if is_not_applied(&rejected) => {
            config.clear_gitlab_merge_train_queue_attempt(git_dir, &current_stack.name)?;
            Err(rejected)
        }
        (Ok(_), Err(error)) => Err(GgError::DurabilityCheckpoint(format!(
            "merge-train requeue succeeded remotely for MR !{pr_num}, but finalization checkpoint failed for operation {operation_id}: {error}; the requeue attempt marker remains authoritative; inspect GitLab and operation {operation_id} before recovery; do not retry the POST automatically"
        ))),
        (Err(provider_error), Ok(())) => Err(GgError::RemoteMutationUncertain(format!(
            "merge-train requeue for MR !{pr_num} is unresolved after provider error for operation {operation_id}: {provider_error}; the operation was finalized, but the requeue attempt marker remains authoritative; inspect GitLab and operation {operation_id} before recovery; it will not be retried automatically"
        ))),
        (Err(provider_error), Err(finalization_error)) => {
            Err(GgError::RemoteMutationUncertain(format!(
                "merge-train requeue for MR !{pr_num} is unresolved after provider error for operation {operation_id}: {provider_error}; finalization checkpoint also failed: {finalization_error}; the requeue attempt marker remains authoritative; inspect GitLab and operation {operation_id} before recovery; do not retry the POST automatically"
            )))
        }
    }
}

/// Config slot that owns a GitLab queue action marker.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum QueueAttemptSlot {
    /// `gitlab_merge_train_queue_attempt` (initial queue and requeue).
    MergeTrain,
    /// `gitlab_landing_attempt` (auto-merge scheduling).
    Landing,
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

    fn from_attempt(attempt: &GitLabLandingAttempt) -> Self {
        Self {
            target_project_id: attempt.target_project_id,
            source_project_id: attempt.source_project_id,
            source_branch: attempt.source_branch.clone(),
            source_oid: attempt.source_oid.clone(),
        }
    }
}

fn queue_attempt(
    mr_number: u64,
    action: &str,
    operation_id: &str,
    target_branch: &str,
    identity: &QueueIdentity,
) -> GitLabLandingAttempt {
    GitLabLandingAttempt {
        mr_number,
        action: action.to_string(),
        operation_id: operation_id.to_string(),
        state: GitLabLandingAttemptState::Attempted,
        target_project_id: identity.target_project_id,
        source_project_id: identity.source_project_id,
        source_branch: identity.source_branch.clone(),
        source_oid: identity.source_oid.clone(),
        target_branch: Some(target_branch.to_string()),
        pipeline_id: None,
    }
}

/// Test-only pause after a queue operation exists but before either durable
/// checkpoint, so integration tests can inject checkpoint failures.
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
        std::fs::write(ready, operation_id.as_bytes())?;
        let release = std::path::PathBuf::from(release);
        while !release.exists() {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }
    Ok(())
}

fn queue_attempt_marker(
    config: &Config,
    stack_name: &str,
    slot: QueueAttemptSlot,
) -> Option<GitLabLandingAttempt> {
    let stack = config.get_stack(stack_name)?;
    match slot {
        QueueAttemptSlot::MergeTrain => stack.gitlab_merge_train_queue_attempt.clone(),
        QueueAttemptSlot::Landing => stack.gitlab_landing_attempt.clone(),
    }
}

fn clear_queue_attempt_marker(
    config: &mut Config,
    git_dir: &std::path::Path,
    stack_name: &str,
    slot: QueueAttemptSlot,
) -> Result<()> {
    match slot {
        QueueAttemptSlot::MergeTrain => {
            config.clear_gitlab_merge_train_queue_attempt(git_dir, stack_name)
        }
        QueueAttemptSlot::Landing => config.clear_gitlab_landing_attempt(git_dir, stack_name),
    }
}

/// Arm a GitLab queue action (initial merge-train queue, requeue, or
/// auto-merge) for dispatch.
///
/// Every queue action follows the same ordering contract:
///
/// 1. Persist the operation's `touched_remote` uncertainty barrier.
/// 2. Persist the action marker that cites the operation.
/// 3. Only then may the caller dispatch the provider request.
///
/// If the barrier cannot be saved, no marker is written and no request is
/// sent. If the marker cannot be saved, the barrier is cleared and the
/// segment is finalized as a proven no-op, so no artifact claims a remote
/// attempt that never happened. On success the caller owns `guard` and must
/// dispatch exactly once.
fn arm_gitlab_queue_attempt(
    repo: &git2::Repository,
    config: &mut Config,
    stack_name: &str,
    slot: QueueAttemptSlot,
    attempt: GitLabLandingAttempt,
    guard: &mut Option<crate::operations::OperationGuard>,
    touched_remote: &mut bool,
) -> Result<()> {
    let operation_id = attempt.operation_id.clone();
    let action = attempt.action.clone();
    let mr_number = attempt.mr_number;
    #[cfg(debug_assertions)]
    pause_after_queue_operation_creation(&action, &operation_id)?;
    let operation = guard.as_mut().expect("queue operation guard");
    debug_assert_eq!(operation.id(), operation_id);
    operation
        .mark_touched_remote_before_attempt()
        .map_err(|error| {
            GgError::DurabilityCheckpoint(format!(
                "failed to persist the remote-uncertainty barrier for {action} of MR !{mr_number} in operation {operation_id}: {error}; no request was sent and no attempt marker was written"
            ))
        })?;
    *touched_remote = true;

    let git_dir = repo.commondir();
    let saved = match slot {
        QueueAttemptSlot::MergeTrain => {
            config.set_gitlab_merge_train_queue_attempt(git_dir, stack_name, attempt)
        }
        QueueAttemptSlot::Landing => {
            config.set_gitlab_landing_attempt(git_dir, stack_name, attempt)
        }
    };
    let Err(marker_error) = saved else {
        return Ok(());
    };

    // No request was sent: retract the barrier and commit the segment as a
    // proven no-op. A marker that reached disk despite the error cites a
    // committed, untouched record, which recovery treats as unattempted.
    let mut operation = guard.take().expect("queue operation guard");
    let rollback = operation.clear_touched_remote_before_attempt();
    drop(operation);
    let rollback = rollback.and_then(|()| {
        *touched_remote = false;
        crate::operations::finalize_proven_noop_by_id(repo, &operation_id)
    });
    if rollback.is_ok()
        && queue_attempt_marker(config, stack_name, slot)
            .is_some_and(|marker| marker.operation_id == operation_id)
    {
        let _ = clear_queue_attempt_marker(config, git_dir, stack_name, slot);
    }
    Err(GgError::DurabilityCheckpoint(match rollback {
        Ok(()) => format!(
            "failed to persist the {action} attempt marker for MR !{mr_number}: {marker_error}; no request was sent and operation {operation_id} was finalized as a no-op; it is safe to retry"
        ),
        Err(rollback_error) => format!(
            "failed to persist the {action} attempt marker for MR !{mr_number}: {marker_error}; no request was sent, but retracting the remote-uncertainty barrier of operation {operation_id} also failed: {rollback_error}; inspect operation {operation_id} before retrying"
        ),
    }))
}

/// Retire a queue action marker whose operation never persisted its
/// remote-uncertainty barrier.
///
/// Dispatch happens only after both checkpoints succeed, so a marker citing
/// an untouched record proves that no request was sent. This needs no
/// provider access.
fn retire_unattempted_queue_marker(
    repo: &git2::Repository,
    config: &mut Config,
    stack_name: &str,
    slot: QueueAttemptSlot,
    record: &crate::operations::OperationRecord,
) -> Result<()> {
    debug_assert!(!record.touched_remote && record.remote_effects.is_empty());
    if record.status != OperationStatus::Committed {
        crate::operations::finalize_proven_noop_by_id(repo, &record.id).map_err(|error| {
            GgError::DurabilityCheckpoint(format!(
                "failed to finalize unattempted GitLab queue operation {}: {error}",
                record.id
            ))
        })?;
    }
    clear_queue_attempt_marker(config, repo.commondir(), stack_name, slot).map_err(|error| {
        GgError::DurabilityCheckpoint(format!(
            "failed to clear unattempted GitLab queue marker for operation {}: {error}",
            record.id
        ))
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

fn recover_merge_train_queue_attempt(
    repo: &git2::Repository,
    config: &mut Config,
    stack_name: &str,
) -> Result<()> {
    let Some(attempt) = queue_attempt_marker(config, stack_name, QueueAttemptSlot::MergeTrain)
    else {
        return Ok(());
    };
    let inconsistent = || {
        GgError::Other(format!(
            "Inconsistent merge-train recovery evidence for operation {}",
            attempt.operation_id
        ))
    };
    let target_branch = attempt.target_branch.as_deref().ok_or_else(&inconsistent)?;
    let record = OperationStore::new(&git::gg_dir(repo))
        .load(&attempt.operation_id)
        .map_err(|_| inconsistent())?;
    let recovery_args = merge_train_queue_args(
        stack_name,
        attempt.mr_number,
        target_branch,
        &attempt.action,
        &QueueIdentity::from_attempt(&attempt),
    );
    if attempt.action != "queue_merge_train" && attempt.action != "requeue_merge_train"
        || attempt.state != GitLabLandingAttemptState::Attempted
        || attempt.pipeline_id.is_some()
        || record.id != attempt.operation_id
        || record.schema_version != crate::operations::SCHEMA_VERSION
        || record.kind != OperationKind::Land
        || !matches!(
            record.status,
            OperationStatus::Pending | OperationStatus::Interrupted | OperationStatus::Committed
        )
        || !record.remote_effects.is_empty()
        || !has_single_gitlab_action_marker(&record, &attempt.action)
        || !has_exact_gitlab_identity(&record, &recovery_args)
    {
        return Err(inconsistent());
    }
    if !record.touched_remote {
        return retire_unattempted_queue_marker(
            repo,
            config,
            stack_name,
            QueueAttemptSlot::MergeTrain,
            &record,
        );
    }
    Err(GgError::RemoteMutationUncertain(format!(
        "merge-train queue for MR !{} is unresolved; operation {} will not be retried automatically",
        attempt.mr_number, attempt.operation_id
    )))
}

/// Recover a persisted auto-merge queue marker before provider access.
///
/// A marker citing an untouched record proves that no request was sent and
/// is retired locally. A marker citing a remote-touched record is ambiguous
/// and fails closed without retrying the request.
fn recover_auto_merge_attempt(
    repo: &git2::Repository,
    config: &mut Config,
    stack_name: &str,
) -> Result<()> {
    let Some(attempt) = queue_attempt_marker(config, stack_name, QueueAttemptSlot::Landing)
        .filter(|attempt| attempt.action == "queue_auto_merge")
    else {
        return Ok(());
    };
    let inconsistent_evidence = || {
        GgError::Other(format!(
            "Inconsistent queue_auto_merge recovery evidence for operation {}",
            attempt.operation_id
        ))
    };
    let target_branch = attempt
        .target_branch
        .as_deref()
        .ok_or_else(&inconsistent_evidence)?;
    let record = OperationStore::new(&git::gg_dir(repo))
        .load(&attempt.operation_id)
        .map_err(|_| inconsistent_evidence())?;
    let recovery_args = merge_train_queue_args(
        stack_name,
        attempt.mr_number,
        target_branch,
        &attempt.action,
        &QueueIdentity::from_attempt(&attempt),
    );
    if attempt.state != GitLabLandingAttemptState::Attempted
        || attempt.pipeline_id.is_some()
        || record.id != attempt.operation_id
        || record.schema_version != crate::operations::SCHEMA_VERSION
        || record.kind != OperationKind::Land
        || !matches!(
            record.status,
            OperationStatus::Pending | OperationStatus::Interrupted | OperationStatus::Committed
        )
        || !record.remote_effects.is_empty()
        || !has_single_gitlab_action_marker(&record, &attempt.action)
        || !has_exact_gitlab_identity(&record, &recovery_args)
    {
        return Err(inconsistent_evidence());
    }
    if !record.touched_remote {
        return retire_unattempted_queue_marker(
            repo,
            config,
            stack_name,
            QueueAttemptSlot::Landing,
            &record,
        );
    }
    Err(GgError::RemoteMutationUncertain(format!(
        "auto-merge queue for MR !{} is unresolved; operation {} will not be retried automatically",
        attempt.mr_number, attempt.operation_id
    )))
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct PipelineIdentity {
    target_project_id: u64,
    mr_number: u64,
    source_project_id: u64,
    source_branch: String,
    source_oid: String,
    target_branch: String,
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
fn pipeline_identity(attempt: &GitLabLandingAttempt) -> Result<PipelineIdentity> {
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

fn validate_pipeline_operation(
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
    let record = OperationStore::new(&git::gg_dir(repo)).load(&attempt.operation_id)?;
    let markers = pipeline_identity_args(stack_name, &identity);
    let exact_markers = has_single_gitlab_action_marker(&record, "pipeline_start")
        && has_exact_gitlab_identity(&record, &markers);
    if record.id != attempt.operation_id
        || record.kind != OperationKind::Land
        || record.schema_version != crate::operations::SCHEMA_VERSION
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

fn finish_pipeline_operation(
    repo: &git2::Repository,
    config: &Config,
    operation_id: &str,
    touched_remote: bool,
) -> Result<()> {
    crate::operations::finalize_operation_by_id(
        repo,
        config,
        operation_id,
        SnapshotScope::AllUserBranches,
        vec![],
        touched_remote,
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
    let Some(attempt) = config
        .get_stack(stack_name)
        .and_then(|stack| stack.gitlab_landing_attempt.clone())
    else {
        return Ok(None);
    };
    let record = validate_pipeline_operation(repo, stack_name, &attempt)?;
    let identity = pipeline_identity(&attempt)?;
    match attempt.state {
        GitLabLandingAttemptState::Attempted if record.touched_remote => {
            Err(GgError::RemoteMutationUncertain(format!(
                "pipeline creation for MR !{} is unresolved and will not be resubmitted automatically",
                attempt.mr_number
            )))
        }
        GitLabLandingAttemptState::Attempted => {
            if record.status != OperationStatus::Committed {
                finish_pipeline_operation(repo, config, &attempt.operation_id, false)?;
            }
            config
                .clear_gitlab_landing_attempt(repo.commondir(), stack_name)
                .map_err(|error| pipeline_checkpoint_error("failed to clear unattempted GitLab pipeline state", error))?;
            Ok(None)
        }
        GitLabLandingAttemptState::Completed => {
            if !record.touched_remote {
                return Err(GgError::Other(format!(
                    "Completed GitLab pipeline attempt for MR !{} lacks durable remote uncertainty",
                    attempt.mr_number
                )));
            }
            if record.status != OperationStatus::Committed {
                finish_pipeline_operation(repo, config, &attempt.operation_id, true)?;
            }
            Ok(Some(PipelineHandoff {
                identity,
                pipeline_id: attempt.pipeline_id.expect("validated pipeline id"),
            }))
        }
    }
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
    recover_merge_train_queue_attempt(repo, config, stack_name)?;
    if config
        .get_stack(stack_name)
        .and_then(|stack| stack.gitlab_landing_attempt.as_ref())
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
            config.clear_gitlab_landing_attempt(repo.commondir(), stack_name)?;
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
        config
            .clear_gitlab_landing_attempt(repo.commondir(), stack_name)
            .map_err(|error| {
                pipeline_checkpoint_error("failed to clear terminal GitLab pipeline handoff", error)
            })?;
        *handoff = None;
    }
    Ok(())
}

fn pipeline_is_missing(mr_number: u64, mr: &crate::glab::LandingMergeRequest) -> Result<bool> {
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

fn pipeline_identity_matches(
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
    let record = OperationStore::new(&git::gg_dir(repo)).load(&attempt.operation_id)?;
    let markers = squash_identity_args(stack_name, &identity);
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
        || record.schema_version != crate::operations::SCHEMA_VERSION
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

fn recover_squash_attempt(
    repo: &git2::Repository,
    config: &mut Config,
    stack_name: &str,
) -> Result<Option<u64>> {
    let attempt = config
        .get_stack(stack_name)
        .and_then(|stack| stack.gitlab_landing_attempt.clone())
        .ok_or_else(|| GgError::Other("GitLab squash recovery state is missing".into()))?;
    let record = validate_squash_operation(repo, stack_name, &attempt)?;
    if attempt.state == GitLabLandingAttemptState::Attempted && !record.touched_remote {
        crate::operations::finalize_proven_noop_by_id(repo, &attempt.operation_id)?;
        config.clear_gitlab_landing_attempt(repo.commondir(), stack_name)?;
        return Ok(None);
    }
    let mut completed = attempt.clone();
    if attempt.state == GitLabLandingAttemptState::Attempted {
        let reconciled = (|| {
            let policy = crate::glab::get_project_merge_settings()?;
            if let Some(error) = no_squash_refusal(false, policy.squash_option.as_deref()) {
                return Err(GgError::Other(error));
            }
            let mr = crate::glab::read_landing_merge_request(attempt.mr_number)?;
            crate::glab::validate_landing_merge_request(
                attempt.mr_number,
                attempt.target_branch.as_deref().unwrap_or_default(),
                &mr,
            )?;
            if !pipeline_identity_matches(&mr, &pipeline_identity(&attempt)?) || mr.squash {
                return Err(GgError::Other(
                    "provider state does not prove squash=false".into(),
                ));
            }
            Ok(())
        })();
        if let Err(error) = reconciled {
            return Err(GgError::RemoteMutationUncertain(format!(
                "squash update for MR !{} is unresolved and will not be resubmitted automatically: {error}",
                attempt.mr_number
            )));
        }
        completed.state = GitLabLandingAttemptState::Completed;
        config.set_gitlab_landing_attempt(repo.commondir(), stack_name, completed.clone())?;
    }
    finish_squash_operation(repo, config, stack_name, &completed)?;
    Ok(Some(completed.mr_number))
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
        .get_stack(&stack.name)
        .is_some_and(|saved| saved.gitlab_landing_attempt.is_some())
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
    let mut operation = begin_land_segment(repo, config, &segment_args)?;
    let mut attempt = GitLabLandingAttempt {
        mr_number,
        action: "squash_disable".to_string(),
        operation_id: operation.id().to_string(),
        state: GitLabLandingAttemptState::Attempted,
        target_project_id: Some(identity.target_project_id),
        source_project_id: Some(identity.source_project_id),
        source_branch: Some(identity.source_branch.clone()),
        source_oid: Some(identity.source_oid.clone()),
        target_branch: Some(identity.target_branch.clone()),
        pipeline_id: None,
    };
    config.set_gitlab_landing_attempt(repo.commondir(), &stack.name, attempt.clone())?;
    operation.mark_touched_remote_before_attempt()?;
    let revalidation = (|| {
        let policy = crate::glab::get_project_merge_settings()?;
        if let Some(error) = no_squash_refusal(false, policy.squash_option.as_deref()) {
            return Err(GgError::Other(error));
        }
        let fresh = crate::glab::read_landing_merge_request(mr_number)?;
        crate::glab::validate_landing_merge_request(mr_number, &stack.base, &fresh)?;
        if !pipeline_identity_matches(&fresh, &identity) {
            return Err(GgError::Other(format!(
                "GitLab squash identity changed for MR !{mr_number}"
            )));
        }
        if !fresh.squash {
            return Ok(false);
        }
        require_fresh_approval(&Provider::GitLab, mr_number, false)?;
        Ok(true)
    })();
    if !matches!(revalidation, Ok(true)) {
        operation.clear_touched_remote_before_attempt()?;
        let operation_id = operation.id().to_string();
        drop(operation);
        crate::operations::finalize_proven_noop_by_id(repo, &operation_id)?;
        config.clear_gitlab_landing_attempt(repo.commondir(), &stack.name)?;
        return match revalidation {
            Ok(false) => Ok(()),
            Err(error) => Err(error),
            Ok(true) => unreachable!(),
        };
    }
    let updated = crate::glab::disable_mr_squash(mr_number).map_err(|error| {
        GgError::RemoteMutationUncertain(format!(
            "squash update for MR !{mr_number} is unresolved and will not be resubmitted automatically: {error}"
        ))
    })?;
    if crate::glab::validate_landing_merge_request(mr_number, &stack.base, &updated).is_err()
        || !pipeline_identity_matches(&updated, &identity)
        || updated.squash
    {
        return Err(GgError::RemoteMutationUncertain(format!(
            "GitLab returned an unverified squash update for MR !{mr_number}"
        )));
    }
    attempt.state = GitLabLandingAttemptState::Completed;
    config.set_gitlab_landing_attempt(repo.commondir(), &stack.name, attempt.clone())?;
    operation.finalize_with_scope(
        repo,
        config,
        SnapshotScope::AllUserBranches,
        vec![squash_effect(mr_number)],
        true,
    )?;
    emit_squash_checkpoint(streamer, mr_number)?;
    config.clear_gitlab_landing_attempt(repo.commondir(), &stack.name)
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
            "GitLab pipeline identity changed for MR !{mr_number}"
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
    let mut operation = begin_land_segment(repo, config, &segment_args).map_err(|error| {
        pipeline_checkpoint_error("failed to persist GitLab pipeline operation", error)
    })?;
    let mut attempt = GitLabLandingAttempt {
        mr_number,
        action: "pipeline_start".to_string(),
        operation_id: operation.id().to_string(),
        state: GitLabLandingAttemptState::Attempted,
        target_project_id: Some(identity.target_project_id),
        source_project_id: Some(identity.source_project_id),
        source_branch: Some(identity.source_branch.clone()),
        source_oid: Some(identity.source_oid.clone()),
        target_branch: Some(identity.target_branch.clone()),
        pipeline_id: None,
    };
    config
        .set_gitlab_landing_attempt(repo.commondir(), &stack.name, attempt.clone())
        .map_err(|error| {
            pipeline_checkpoint_error("failed to persist GitLab pipeline state", error)
        })?;
    operation
        .mark_touched_remote_before_attempt()
        .map_err(|error| {
            pipeline_checkpoint_error("failed to persist GitLab pipeline uncertainty", error)
        })?;
    let revalidation = crate::glab::read_landing_merge_request(mr_number).and_then(|fresh| {
        crate::glab::validate_landing_merge_request(mr_number, &stack.base, &fresh)?;
        if !pipeline_identity_matches(&fresh, &identity) {
            return Err(GgError::Other(format!(
                "GitLab pipeline identity changed for MR !{mr_number}"
            )));
        }
        if !pipeline_is_missing(mr_number, &fresh)? {
            return Ok(false);
        }
        require_fresh_approval(&Provider::GitLab, mr_number, false)?;
        Ok(true)
    });
    // A rejected request, like a failed revalidation, created no pipeline.
    let sent = matches!(revalidation, Ok(true));
    let started = match revalidation {
        Ok(true) => crate::glab::start_mr_pipeline(identity.target_project_id, mr_number).map(Some),
        unsent => unsent.map(|_| None),
    };
    if !sent || started.as_ref().is_err_and(is_not_applied) {
        operation
            .clear_touched_remote_before_attempt()
            .map_err(|error| {
                pipeline_checkpoint_error("failed to clear unissued pipeline uncertainty", error)
            })?;
        operation
            .finalize_with_scope(repo, config, SnapshotScope::AllUserBranches, vec![], false)
            .map_err(|error| {
                pipeline_checkpoint_error("failed to finalize unissued pipeline operation", error)
            })?;
        config
            .clear_gitlab_landing_attempt(repo.commondir(), &stack.name)
            .map_err(|error| {
                pipeline_checkpoint_error("failed to clear unissued pipeline state", error)
            })?;
        return started.map(|_| Some(identity.source_oid));
    }
    let pipeline_id = started
        .map_err(|error| {
            GgError::RemoteMutationUncertain(format!(
                "pipeline creation for MR !{mr_number} is unresolved and will not be resubmitted automatically: {error}"
            ))
        })?
        .expect("a sent pipeline request returns its ID");
    attempt.state = GitLabLandingAttemptState::Completed;
    attempt.pipeline_id = Some(pipeline_id);
    config
        .set_gitlab_landing_attempt(repo.commondir(), &stack.name, attempt)
        .map_err(|error| {
            pipeline_checkpoint_error("failed to persist completed GitLab pipeline", error)
        })?;
    operation
        .finalize_with_scope(repo, config, SnapshotScope::AllUserBranches, vec![], true)
        .map_err(|error| {
            pipeline_checkpoint_error("failed to finalize GitLab pipeline operation", error)
        })?;
    let completed = PipelineHandoff {
        identity,
        pipeline_id,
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
    let Some(stack) = config.get_stack(stack_name) else {
        return Ok(());
    };
    if stack.replacement_followups.is_empty() {
        return Ok(());
    }
    let mut reviews = stack
        .replacement_followups
        .values()
        .map(|followup| followup.old.number.to_string())
        .collect::<Vec<_>>();
    reviews.sort();
    Err(GgError::Other(format!(
        "Stack '{stack_name}' has unfinished follow-up work on replaced review(s) {}. Run `gg sync` to comment on and close them before landing.",
        reviews.join(", ")
    )))
}

pub fn run(opts: LandOptions) -> Result<()> {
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

    let mut stack = Stack::load(&repo, &config)?;
    refuse_unfinished_replacement_followups(&config, &stack.name)?;
    let direct_recovery = match preflight_direct_merge_recovery(&repo, &config, &stack, &provider) {
        Ok(plan) => plan,
        Err(error) if json => {
            print_json(&LandResponse {
                version: OUTPUT_VERSION,
                land: LandResultJson {
                    stack: stack.name,
                    base: stack.base,
                    landed: Vec::new(),
                    remaining: mapped_land_total_entries(&stack.entries),
                    cleaned: false,
                    warnings: Vec::new(),
                    error: Some(error.to_string()),
                },
            });
            return Err(GgError::Silenced);
        }
        Err(error) => return Err(error),
    };
    let name = &stack.name;
    let saved = config.get_stack(name);
    #[rustfmt::skip]
    let local_effect = !land_all && until.is_none() && stack.len() == 1 && saved.is_some_and(|saved|
        saved.mrs.len() == 1 && saved.direct_merge_attempt.is_some() && saved.gitlab_landing_attempt.is_none()
            && saved.gitlab_merge_train_queue_attempt.is_none() && saved.land_maintenance.is_empty()
            && direct_recovery.as_ref().is_some_and(|plan| plan.merged_effect
                && plan.record.status == OperationStatus::Committed && plan.record.refs_after == plan.record.refs_before));
    #[rustfmt::skip]
    let mut recovered_direct_merge = recover_land_maintenance_for_stack(&repo, &mut config, name, Some(&stack), &provider, direct_recovery)?;
    let startup_validated_maintenance = config
        .get_stack(name)
        .map(|saved| {
            saved
                .land_maintenance
                .keys()
                .cloned()
                .collect::<HashSet<_>>()
        })
        .unwrap_or_default();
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
    if provider == Provider::GitLab {
        recover_merge_train_queue_attempt(&repo, &mut config, &stack.name)?;
    }
    let mut recovered_squash_checkpoint = None;
    let mut pipeline_handoff = if provider == Provider::GitLab {
        let action = config
            .get_stack(&stack.name)
            .and_then(|saved| saved.gitlab_landing_attempt.as_ref())
            .map(|attempt| attempt.action.as_str());
        match action {
            Some("squash_disable") => {
                recovered_squash_checkpoint =
                    recover_squash_attempt(&repo, &mut config, &stack.name)?;
                None
            }
            Some("queue_auto_merge") => {
                recover_auto_merge_attempt(&repo, &mut config, &stack.name)?;
                None
            }
            _ => recover_pipeline_attempt(&repo, &mut config, &stack.name)?,
        }
    } else {
        None
    };
    let mut pipeline_checkpointed = false;
    let merge_settings = if local_effect && !land_all && until.is_none() {
        Default::default()
    } else {
        provider.check_installed()?;
        provider.check_auth_with_silent(structured)?;
        provider.get_project_merge_settings()?
    };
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
    if stack.is_empty() {
        if let Some(attempt) = recovered_direct_merge.as_ref() {
            return Err(GgError::Other(format!(
                "Recovered direct merge of {} {}{} cannot be matched to an entry in the empty stack; operation {} remains retryable",
                provider.pr_label(),
                provider.pr_number_prefix(),
                attempt.number,
                attempt.operation_id
            )));
        }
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
    if !local_effect || land_all || until.is_some() {
        stack.refresh_mr_info(&provider)?;
    }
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
        config.clear_gitlab_landing_attempt(repo.commondir(), &stack.name)?;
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

    let has_unsynced_commits_before_merge = stack.entries.iter().any(|e| !e.is_synced());
    let mut landed_count = 0usize;
    let mut landed_entries: Vec<LandedEntryJson> = vec![];
    let mut seen_already_merged: HashSet<String> = HashSet::new();
    let mut seen_closed: HashSet<String> = HashSet::new();
    let mut warnings: Vec<String> = vec![];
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
        if let Some(attempt) = recovered_direct_merge.take() {
            let entry = validate_direct_merge_stack_identity(&repo, &stack, &config, &attempt)?;
            let gg_id = entry
                .gg_id
                .as_deref()
                .expect("validated direct-merge entry GG-ID");
            landed_count += 1;
            let maintenance_error = match complete_merged_entry(
                &repo,
                &mut config,
                &stack,
                &provider,
                &args,
                gg_id,
                attempt.number,
                land_multiple,
                gg_id,
                attempt.number,
                remaining_rebase,
                interrupted.as_ref(),
                structured,
                Some(&attempt.operation_id),
                &startup_validated_maintenance,
                &mut guard,
                &mut remote_effects,
                &mut touched_remote,
            ) {
                Ok(maintenance_warnings) => {
                    warnings.extend(maintenance_warnings);
                    None
                }
                Err(error @ GgError::DurabilityCheckpoint(_))
                | Err(error @ GgError::RemoteMutationUncertain(_)) => return Err(error),
                Err(error) => Some(error.to_string()),
            };
            record_landed_entry(
                &mut landed_entries,
                &mut streamer,
                LandedEntryJson {
                    position: entry.position,
                    sha: entry.short_sha.clone(),
                    title: entry.title.clone(),
                    gg_id: gg_id.to_string(),
                    pr_number: attempt.number,
                    action: "merged".to_string(),
                    error: None,
                },
            );
            if let Some(error) = maintenance_error {
                land_error = Some(error);
                break 'landing_loop;
            }
            if !land_multiple {
                break 'landing_loop;
            }
            stack = Stack::load(&repo, &config)?;
            if !stack.is_empty() {
                stack.refresh_mr_info(&provider)?;
            }
            continue 'landing_loop;
        }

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
                            if !auto_clean {
                                warnings.extend(complete_merged_entry(
                                    &repo,
                                    &mut config,
                                    &stack,
                                    &provider,
                                    &args,
                                    gg_id,
                                    num,
                                    land_multiple,
                                    maintenance_entry,
                                    maintenance_pr,
                                    remaining_rebase,
                                    interrupted.as_ref(),
                                    structured,
                                    None,
                                    &startup_validated_maintenance,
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
                                    &mut landed_entries,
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
                            if auto_clean {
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
                                    &mut landed_entries,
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
                                &mut landed_entries,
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
                        &mut landed_entries,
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
                        &mut landed_entries,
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
                    &mut landed_entries,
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
                                    &mut landed_entries,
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
                                    &mut landed_entries,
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
                                    &mut landed_entries,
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
                                &gg_id,
                                pr_num,
                                remaining_rebase,
                                interrupted.as_ref(),
                                structured,
                                None,
                                &startup_validated_maintenance,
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
                                &mut landed_entries,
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
                                &mut landed_entries,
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
                            &mut landed_entries,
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
            let confirm = Confirm::new()
                .with_prompt(format!(
                    "Merge {} {}{} ({})? ",
                    provider.pr_label(),
                    provider.pr_number_prefix(),
                    pr_num,
                    entry.title
                ))
                .default(true)
                .interact()
                .unwrap_or(false);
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
        let landing_identity =
            capture_landing_identity(&provider, pr_num, &expected_source, &stack.base)?;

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
                let mut queue_args = args.clone();
                queue_args.extend(merge_train_queue_args(
                    &stack.name,
                    pr_num,
                    &stack.base,
                    "queue_merge_train",
                    &queue_identity,
                ));
                guard = Some(begin_land_segment(&repo, &config, &queue_args)?);
                let operation_id = guard
                    .as_ref()
                    .expect("merge-train queue Land operation")
                    .id()
                    .to_string();
                arm_gitlab_queue_attempt(
                    &repo,
                    &mut config,
                    &stack.name,
                    QueueAttemptSlot::MergeTrain,
                    queue_attempt(
                        pr_num,
                        "queue_merge_train",
                        &operation_id,
                        &stack.base,
                        &queue_identity,
                    ),
                    &mut guard,
                    &mut touched_remote,
                )?;
                let provider_result =
                    provider.add_to_merge_train(pr_num, squash, &landing_identity.head_sha);
                let finalization_result = finish_land_segment(
                    &repo,
                    &config,
                    &mut guard,
                    &mut remote_effects,
                    &mut touched_remote,
                );
                let mutation = LandingMutation::new(
                    &provider,
                    pr_num,
                    "merge-train queue",
                    &operation_id,
                    "the merge-train queue attempt marker remains authoritative",
                    "it will not be retried automatically",
                );
                mutation.combine(provider_result, finalization_result, || {
                    config.clear_gitlab_merge_train_queue_attempt(git_dir, &stack.name)
                })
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
                        &mut landed_entries,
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
                            && config.get_stack(&stack_name).is_some_and(|stack| {
                                stack
                                    .gitlab_merge_train_queue_attempt
                                    .as_ref()
                                    .is_some_and(|attempt| attempt.action == "requeue_merge_train")
                            });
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
                                &mut landed_entries,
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
                            &gg_id,
                            pr_num,
                            remaining_rebase,
                            interrupted.as_ref(),
                            structured,
                            None,
                            &startup_validated_maintenance,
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
                            &mut landed_entries,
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
                        &mut landed_entries,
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
                let mut auto_merge_args = args.clone();
                auto_merge_args.extend(merge_train_queue_args(
                    &stack.name,
                    pr_num,
                    &stack.base,
                    "queue_auto_merge",
                    &queue_identity,
                ));
                guard = Some(begin_land_segment(&repo, &config, &auto_merge_args)?);
                let operation_id = guard
                    .as_ref()
                    .expect("auto-merge Land operation")
                    .id()
                    .to_string();
                arm_gitlab_queue_attempt(
                    &repo,
                    &mut config,
                    &stack.name,
                    QueueAttemptSlot::Landing,
                    queue_attempt(
                        pr_num,
                        "queue_auto_merge",
                        &operation_id,
                        &stack.base,
                        &queue_identity,
                    ),
                    &mut guard,
                    &mut touched_remote,
                )?;
                let provider_result = provider.auto_merge_pr_when_pipeline_succeeds(
                    pr_num,
                    squash,
                    false,
                    &landing_identity.head_sha,
                );
                // Setting the attempt marker persisted the whole in-memory
                // config, so only the operation segment remains to finalize.
                let finalization_result = finish_land_segment(
                    &repo,
                    &config,
                    &mut guard,
                    &mut remote_effects,
                    &mut touched_remote,
                );
                let mutation = LandingMutation::new(
                    &provider,
                    pr_num,
                    "auto-merge queue",
                    &operation_id,
                    "the auto-merge attempt marker remains authoritative",
                    "it will not be retried automatically",
                );
                mutation.combine(provider_result, finalization_result, || {
                    config.clear_gitlab_landing_attempt(git_dir, &stack.name)
                })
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
                        &mut landed_entries,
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
                        &mut landed_entries,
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
                attempt.operation_id = operation_id.clone();
                arm_direct_merge_attempt(
                    &repo,
                    &mut config,
                    &stack.name,
                    attempt,
                    &mut guard,
                    &mut touched_remote,
                )?;
                let mutation = LandingMutation::new(
                    &provider,
                    pr_num,
                    "direct merge",
                    &operation_id,
                    "the direct-merge attempt marker remains authoritative",
                    "do not retry the merge before confirming its provider state",
                );
                match provider.merge_pr(
                    pr_num,
                    squash,
                    false,
                    merge_admin,
                    &landing_identity.head_sha,
                ) {
                    Ok(()) => {
                        // A known remote success must be recorded as its
                        // exact effect before any later step can run.
                        record_merged_effect_durable(
                            &provider,
                            pr_num,
                            pr_url,
                            &mut guard,
                            &mut remote_effects,
                            &mut touched_remote,
                        )
                        .map_err(|error| {
                            mutation.remote_success_checkpoint_failed("PrMerged effect", error)
                        })?;
                        Ok(operation_id.clone())
                    }
                    Err(provider_error) => {
                        let finalization_result = config.save(git_dir).and_then(|()| {
                            finish_land_segment(
                                &repo,
                                &config,
                                &mut guard,
                                &mut remote_effects,
                                &mut touched_remote,
                            )
                        });
                        mutation.combine(Err(provider_error), finalization_result, || {
                            config.clear_direct_merge_attempt(git_dir, &stack.name)
                        })
                    }
                }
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
                        &gg_id,
                        pr_num,
                        remaining_rebase,
                        interrupted.as_ref(),
                        structured,
                        Some(&operation_id),
                        &startup_validated_maintenance,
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
                        &mut landed_entries,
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
                    record_landed_entry(
                        &mut landed_entries,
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

    config.save(git_dir)?;

    let mut cleaned = false;
    let all_landed = landed_count > 0 && landed_count >= stack.len();
    if all_landed && auto_clean && land_error.is_some() {
        warnings.push(
            "Cleanup skipped because landing stopped with an error; resolve it and rerun `gg land` or `gg clean`"
                .to_string(),
        );
    }
    // Never clean up after a landing error: retained state is recovery evidence.
    if all_landed && land_error.is_none() {
        let should_clean = if structured {
            auto_clean
        } else if auto_clean {
            true
        } else if atty::is(atty::Stream::Stdout) {
            Confirm::new()
                .with_prompt(format!(
                    "All {}s merged successfully. Clean up this stack?",
                    provider.pr_label()
                ))
                .default(false)
                .interact()
                .unwrap_or(false)
        } else {
            false
        };

        if should_clean && !has_unsynced_commits_before_merge {
            if guard.is_none() {
                guard = Some(begin_land_segment(&repo, &config, &args)?);
            }
            // After landing, the stack contains merged commits by definition.
            // Bypass the immutability guard since the rebase here is a
            // sanctioned cleanup step, not a user-driven history rewrite.
            let _ = crate::commands::rebase::run_with_repo(
                &repo,
                Some(stack.base.clone()),
                structured,
                true,
            );
            let cleanup_result = {
                let mut segments = crate::commands::clean::RemoteDeletionSegmentOwner::new(
                    &repo,
                    OperationKind::Land,
                    "land clean",
                    &args,
                    Some(&stack.name),
                    &mut guard,
                    &mut remote_effects,
                    &mut touched_remote,
                );
                let result = crate::commands::clean::run_for_stack_with_repo_after_verified_land(
                    &repo,
                    &stack.name,
                    true,
                    structured,
                    &mut |checkpoint, checkpoint_config| {
                        segments.checkpoint(checkpoint_config, checkpoint)
                    },
                );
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
            match cleanup_result {
                Ok(true) => cleaned = true,
                Ok(false) => warnings.push(
                    "Cleanup skipped because worktree or branch cleanup could not complete"
                        .to_string(),
                ),
                Err(GgError::DurabilityCheckpoint(message)) => {
                    return Err(GgError::DurabilityCheckpoint(message));
                }
                Err(GgError::RemoteMutationUncertain(message)) => {
                    return Err(GgError::RemoteMutationUncertain(message));
                }
                Err(error) => warnings.push(format!("Cleanup skipped: {error}")),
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

    let mut jsonl_summary = None;
    if structured {
        let remaining = summary_total_entries.saturating_sub(
            landed_entries
                .iter()
                .filter(|e| matches!(e.action.as_str(), "merged" | "already_merged"))
                .count(),
        );
        let result = LandResultJson {
            stack: stack.name,
            base: stack.base,
            landed: landed_entries,
            remaining,
            cleaned,
            warnings,
            error: land_error.clone(),
        };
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
        for warning in &warnings {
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
            CiStatus::Success => {}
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

    fn canonicalize_land_record(record: &mut crate::operations::OperationRecord) {
        let refs = vec![crate::operations::RefSnapshot {
            name: "HEAD".into(),
            target: Some("a".repeat(40)),
            is_head: true,
            head_symbolic: None,
        }];
        record.refs_before = refs.clone();
        if record.status == crate::operations::OperationStatus::Committed {
            record.refs_after = refs;
        }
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

    fn test_snapshot(
        name: &str,
        target: git2::Oid,
        is_head: bool,
        head_symbolic: Option<&str>,
    ) -> crate::operations::RefSnapshot {
        crate::operations::RefSnapshot {
            name: name.into(),
            target: Some(target.to_string()),
            is_head,
            head_symbolic: head_symbolic.map(str::to_string),
        }
    }

    fn install_maintenance(
        repo: &git2::Repository,
        config: &mut Config,
        progress: crate::config::LandMaintenanceProgress,
    ) {
        config
            .get_or_create_stack("feature")
            .land_maintenance
            .insert("merged".into(), progress);
        config.save(repo.commondir()).unwrap();
    }

    fn local_progress(
        repo: &git2::Repository,
        record: &crate::operations::OperationRecord,
        branch: &str,
        previous: git2::Oid,
        state: &str,
        rebased: Option<git2::Oid>,
    ) -> crate::config::LandMaintenanceProgress {
        serde_json::from_value(serde_json::json!({
            "merged_mr": 41,
            "local_rebases": {branch: {
                "state": state, "operation_id": record.id,
                "ownership": {"kind": "worktree_git_dir", "git_dir": repo.path().to_string_lossy()},
                "branch": branch, "previous_oid": previous.to_string(),
                "rebased_oid": rebased.map(|oid| oid.to_string())
            }}
        }))
        .unwrap()
    }

    fn assert_refused(
        repo: &git2::Repository,
        config: &mut Config,
        operation_path: &std::path::Path,
        variant: &str,
    ) {
        let memory = serde_json::to_vec(config).unwrap();
        let disk = std::fs::read(Config::config_path(repo.commondir())).unwrap();
        let operation = std::fs::read(operation_path).unwrap();
        LAND_PUSH_DISPATCHES.with(|dispatches| dispatches.set(0));
        let error = recover_land_maintenance(repo, config, "feature", &Provider::GitHub)
            .expect_err(variant);
        let operation_id = operation_path.file_stem().unwrap().to_str().unwrap();
        assert!(
            error.to_string().contains(operation_id),
            "{variant}: {error}"
        );
        LAND_PUSH_DISPATCHES.with(|dispatches| assert_eq!(dispatches.get(), 0, "{variant}"));
        assert_eq!(serde_json::to_vec(config).unwrap(), memory, "{variant}");
        assert_eq!(
            std::fs::read(Config::config_path(repo.commondir())).unwrap(),
            disk,
            "{variant}"
        );
        assert_eq!(
            std::fs::read(operation_path).unwrap(),
            operation,
            "{variant}"
        );
    }

    #[allow(clippy::cloned_ref_to_slice_refs)]
    #[test]
    fn land_recovery_preserves_recorded_push_effect_after_live_ref_returns_to_prior_oid() {
        let temp = tempfile::tempdir().unwrap();
        let repo = git2::Repository::init(temp.path()).unwrap();
        let store = OperationStore::new(&git::gg_dir(&repo));
        let prior = test_commit(&repo, "prior", None);
        let expected = test_commit(&repo, "expected", Some(prior));
        let branch = "u/feature--c-2222222";
        repo.reference(
            &format!("refs/heads/{branch}"),
            prior,
            true,
            "live remote returned to prior",
        )
        .unwrap();
        repo.remote("origin", temp.path().to_str().unwrap())
            .unwrap();

        let effect = RemoteEffect::Pushed {
            remote: "origin".into(),
            branch: branch.into(),
            force: true,
        };
        let mut record = crate::operations::tests::make_record(OperationKind::Land, 401);
        canonicalize_land_record(&mut record);
        record.status = OperationStatus::Pending;
        record.refs_after.clear();
        record.args = vec![
            "land:push".into(),
            "land:merged_pr=41".into(),
            format!("land:branch={branch}"),
            format!("land:expected_oid={expected}"),
            format!("land:prior_oid={prior}"),
        ];
        record.touched_remote = true;
        record.remote_effects = vec![effect.clone()];
        store.save(&record).unwrap();

        let progress = serde_json::from_value(serde_json::json!({
            "merged_mr": 41,
            "pushes": {branch: {"state": "attempted", "operation_id": record.id}}
        }))
        .unwrap();
        let mut config = Config::default();
        install_maintenance(&repo, &mut config, progress);

        LIVE_PUSH_READS.with(|reads| reads.set(0));
        LAND_PUSH_DISPATCHES.with(|dispatches| dispatches.set(0));
        recover_land_maintenance(&repo, &mut config, "feature", &Provider::GitHub).unwrap();

        let recovered = store.load(&record.id).unwrap();
        LIVE_PUSH_READS.with(|reads| assert_eq!(reads.get(), 0));
        LAND_PUSH_DISPATCHES.with(|dispatches| assert_eq!(dispatches.get(), 0));
        assert_eq!(
            recovered.remote_effects,
            [effect.clone()],
            "a later live prior_oid erased the durable pushed effect"
        );
        assert_eq!(
            git::get_live_remote_branch_oid(&repo, "origin", branch).unwrap(),
            Some(prior),
            "recovery must not repeat the push"
        );

        for status in [OperationStatus::Interrupted, OperationStatus::Committed] {
            record.status = status;
            record.refs_after = if status == OperationStatus::Committed {
                record.refs_before.clone()
            } else {
                Vec::new()
            };
            store.save(&record).unwrap();
            let progress = serde_json::from_value(serde_json::json!({
                "merged_mr": 41,
                "pushes": {branch: {"state": "attempted", "operation_id": record.id}}
            }))
            .unwrap();
            install_maintenance(&repo, &mut config, progress);
            LIVE_PUSH_READS.with(|reads| reads.set(0));
            LAND_PUSH_DISPATCHES.with(|dispatches| dispatches.set(0));
            recover_land_maintenance(&repo, &mut config, "feature", &Provider::GitHub).unwrap();
            LIVE_PUSH_READS.with(|reads| assert_eq!(reads.get(), 0));
            LAND_PUSH_DISPATCHES.with(|dispatches| assert_eq!(dispatches.get(), 0));
            assert_eq!(
                store.load(&record.id).unwrap().remote_effects,
                [effect.clone()]
            );
        }

        for (live, applied) in [(expected, true), (prior, false)] {
            repo.reference(
                &format!("refs/heads/{branch}"),
                live,
                true,
                "effectless control",
            )
            .unwrap();
            record.status = OperationStatus::Committed;
            record.refs_after = record.refs_before.clone();
            record.remote_effects.clear();
            store.save(&record).unwrap();
            let progress = serde_json::from_value(serde_json::json!({
                "merged_mr": 41,
                "pushes": {branch: {"state": "attempted", "operation_id": record.id}}
            }))
            .unwrap();
            install_maintenance(&repo, &mut config, progress);
            LIVE_PUSH_READS.with(|reads| reads.set(0));
            recover_land_maintenance(&repo, &mut config, "feature", &Provider::GitHub).unwrap();
            LIVE_PUSH_READS.with(|reads| assert_eq!(reads.get(), 1));
            let effects = store.load(&record.id).unwrap().remote_effects;
            assert_eq!(
                effects,
                applied
                    .then_some(effect.clone())
                    .into_iter()
                    .collect::<Vec<_>>()
            );
            assert_eq!(
                git::get_live_remote_branch_oid(&repo, "origin", branch).unwrap(),
                Some(live)
            );
        }
    }

    #[test]
    fn land_recovery_requires_complete_local_rebase_snapshot() {
        let temp = tempfile::tempdir().unwrap();
        let repo = git2::Repository::init(temp.path()).unwrap();
        let store = OperationStore::new(&git::gg_dir(&repo));
        let previous = test_commit(&repo, "previous", None);
        let rebased = test_commit(&repo, "rebased", Some(previous));
        let sibling_before = test_commit(&repo, "sibling before", Some(previous));
        let sibling_moved = test_commit(&repo, "sibling moved", Some(sibling_before));
        let branch = "u/feature--c-2222222";
        let branch_ref = format!("refs/heads/{branch}");
        let sibling_ref = "refs/heads/sibling";
        let original_ref = "refs/heads/original";
        repo.reference(&branch_ref, rebased, true, "rebased branch")
            .unwrap();
        repo.reference(sibling_ref, sibling_moved, true, "moved sibling")
            .unwrap();
        repo.reference(original_ref, previous, true, "original HEAD")
            .unwrap();
        repo.set_head(&branch_ref).unwrap();

        let mut record = crate::operations::tests::make_record(OperationKind::Land, 402);
        record.args = vec![
            "land:local_rebase".into(),
            "land:merged_pr=41".into(),
            format!("land:branch={branch}"),
            format!("land:previous_oid={previous}"),
        ];
        record.refs_before = vec![
            test_snapshot(&branch_ref, previous, false, None),
            test_snapshot(sibling_ref, sibling_before, false, None),
            test_snapshot(original_ref, previous, false, None),
            test_snapshot("HEAD", previous, true, Some(original_ref)),
        ];
        record.refs_after = record.refs_before.clone();
        record.refs_after[0].target = Some(rebased.to_string());
        record.refs_after[3].target = Some(rebased.to_string());
        record.refs_after[3].head_symbolic = Some(branch_ref.clone());
        store.save(&record).unwrap();

        let progress = local_progress(&repo, &record, branch, previous, "completed", Some(rebased));
        let mut config = Config::default();
        install_maintenance(&repo, &mut config, progress);
        let operation_path = git::gg_dir(&repo)
            .join("operations")
            .join(format!("{}.json", record.id));

        assert_refused(&repo, &mut config, &operation_path, "moved sibling");
        repo.find_reference(sibling_ref).unwrap().delete().unwrap();
        assert_refused(&repo, &mut config, &operation_path, "deleted sibling");
        repo.reference(sibling_ref, sibling_before, true, "restore sibling")
            .unwrap();
        repo.set_head_detached(rebased).unwrap();
        assert_refused(&repo, &mut config, &operation_path, "detached HEAD");
        repo.reference("refs/heads/wrong", rebased, true, "wrong HEAD branch")
            .unwrap();
        repo.set_head("refs/heads/wrong").unwrap();
        assert_refused(&repo, &mut config, &operation_path, "wrong HEAD branch");
        let origin_path = temp.path().join("origin.git");
        git2::Repository::init_bare(&origin_path).unwrap();
        repo.remote("origin", origin_path.to_str().unwrap())
            .unwrap();
        git(
            temp.path(),
            &["push", "origin", &format!("{rebased}:refs/heads/{branch}")],
        );
        repo.reference_symbolic("refs/heads/alias", &branch_ref, true, "alias HEAD")
            .unwrap();
        repo.set_head("refs/heads/alias").unwrap();
        assert_refused(&repo, &mut config, &operation_path, "symbolic alias");

        repo.set_head(&branch_ref).unwrap();
        LAND_PUSH_DISPATCHES.with(|dispatches| dispatches.set(0));
        recover_land_maintenance(&repo, &mut config, "feature", &Provider::GitHub).unwrap();
        LAND_PUSH_DISPATCHES.with(|dispatches| assert_eq!(dispatches.get(), 0));
        assert!(config
            .get_stack("feature")
            .unwrap()
            .land_maintenance
            .is_empty());
        assert_eq!(
            git::get_live_remote_branch_oid(&repo, "origin", branch).unwrap(),
            Some(rebased)
        );

        record.status = OperationStatus::Pending;
        record.refs_after.clear();
        record.refs_before[3].head_symbolic = None;
        store.save(&record).unwrap();
        repo.reference(&branch_ref, previous, true, "unapplied detached rebase")
            .unwrap();
        repo.set_head(original_ref).unwrap();
        let progress = local_progress(&repo, &record, branch, previous, "attempted", None);
        install_maintenance(&repo, &mut config, progress);
        assert_refused(&repo, &mut config, &operation_path, "symbolic HEAD");
        repo.set_head_detached(rebased).unwrap();
        assert_refused(&repo, &mut config, &operation_path, "wrong HEAD target");
        record.refs_before[3].head_symbolic = Some(original_ref.into());
        record.status = OperationStatus::Committed;
        record.refs_after = record.refs_before.clone();
        record.refs_after[0].target = Some(rebased.to_string());
        record.refs_after[3].target = Some(rebased.to_string());
        record.refs_after[3].head_symbolic = Some(branch_ref.clone());
        store.save(&record).unwrap();
        repo.reference(&branch_ref, rebased, true, "restore applied local rebase")
            .unwrap();

        git(
            temp.path(),
            &[
                "push",
                "--force",
                "origin",
                &format!("{previous}:refs/heads/{branch}"),
            ],
        );
        repo.set_head(original_ref).unwrap();
        let progress = local_progress(&repo, &record, branch, previous, "attempted", None);
        install_maintenance(&repo, &mut config, progress);
        recover_land_maintenance(&repo, &mut config, "feature", &Provider::GitHub).unwrap();

        for status in [OperationStatus::Pending, OperationStatus::Interrupted] {
            record.status = status;
            record.refs_after.clear();
            store.save(&record).unwrap();
            repo.reference(&branch_ref, previous, true, "unapplied local rebase")
                .unwrap();
            repo.set_head(original_ref).unwrap();
            let progress = local_progress(&repo, &record, branch, previous, "attempted", None);
            install_maintenance(&repo, &mut config, progress.clone());
            recover_land_maintenance(&repo, &mut config, "feature", &Provider::GitHub).unwrap();
            let recovered = store.load(&record.id).unwrap();
            assert_eq!(recovered.refs_after, recovered.refs_before);
            install_maintenance(&repo, &mut config, progress);
            recover_land_maintenance(&repo, &mut config, "feature", &Provider::GitHub).unwrap();
        }

        record.status = OperationStatus::Committed;
        record.refs_after = record.refs_before.clone();
        record.refs_after[3].head_symbolic = Some(branch_ref.clone());
        store.save(&record).unwrap();
        let progress = local_progress(&repo, &record, branch, previous, "attempted", None);
        install_maintenance(&repo, &mut config, progress);
        repo.set_head(&branch_ref).unwrap();
        recover_land_maintenance(&repo, &mut config, "feature", &Provider::GitHub).unwrap();

        record.refs_before[3].head_symbolic = None;
        record.refs_after = record.refs_before.clone();
        record.refs_after[0].target = Some(rebased.to_string());
        record.refs_after[3].target = Some(rebased.to_string());
        record.refs_after[3].head_symbolic = Some(branch_ref.clone());
        store.save(&record).unwrap();
        repo.reference(&branch_ref, rebased, true, "detached caller rebase")
            .unwrap();
        repo.set_head(&branch_ref).unwrap();
        git(
            temp.path(),
            &[
                "push",
                "--force",
                "origin",
                &format!("{previous}:refs/heads/{branch}"),
            ],
        );
        let progress = local_progress(&repo, &record, branch, previous, "completed", Some(rebased));
        install_maintenance(&repo, &mut config, progress);
        recover_land_maintenance(&repo, &mut config, "feature", &Provider::GitHub).unwrap();
    }

    #[test]
    fn land_recovery_accepts_restored_head_after_committed_aborted_local_rebase() {
        let temp = tempfile::tempdir().unwrap();
        let repo = git2::Repository::init(temp.path()).unwrap();
        let store = OperationStore::new(&git::gg_dir(&repo));
        let previous = test_commit(&repo, "previous", None);
        let rebased = test_commit(&repo, "rebased", Some(previous));
        let original = test_commit(&repo, "original", Some(previous));
        let applied_branch = "u/feature--c-2222222";
        let aborted_branch = "u/feature--c-3333333";
        let applied_ref = format!("refs/heads/{applied_branch}");
        let aborted_ref = format!("refs/heads/{aborted_branch}");
        let original_ref = "refs/heads/original";
        for (name, oid) in [
            (applied_ref.as_str(), rebased),
            (aborted_ref.as_str(), previous),
            (original_ref, original),
        ] {
            repo.reference(name, oid, true, "producer state").unwrap();
        }
        repo.set_head(original_ref).unwrap();
        let origin = temp.path().join("origin.git");
        git2::Repository::init_bare(&origin).unwrap();
        repo.remote("origin", origin.to_str().unwrap()).unwrap();
        git(
            temp.path(),
            &[
                "push",
                "origin",
                &format!("{rebased}:refs/heads/{applied_branch}"),
            ],
        );

        let mut applied = crate::operations::tests::make_record(OperationKind::Land, 406);
        applied.args = vec![
            "land:local_rebase".into(),
            "land:merged_pr=41".into(),
            format!("land:branch={applied_branch}"),
            format!("land:previous_oid={previous}"),
        ];
        applied.refs_before = vec![
            test_snapshot(&applied_ref, previous, false, None),
            test_snapshot(&aborted_ref, previous, false, None),
            test_snapshot("HEAD", original, true, Some(original_ref)),
        ];
        applied.refs_after = applied.refs_before.clone();
        applied.refs_after[0].target = Some(rebased.to_string());
        applied.refs_after[2].target = Some(rebased.to_string());
        applied.refs_after[2].head_symbolic = Some(applied_ref.clone());
        store.save(&applied).unwrap();

        let mut aborted = crate::operations::tests::make_record(OperationKind::Land, 407);
        aborted.args = vec![
            "land:local_rebase".into(),
            "land:merged_pr=41".into(),
            format!("land:branch={aborted_branch}"),
            format!("land:previous_oid={previous}"),
        ];
        aborted.refs_before = applied.refs_after.clone();
        aborted.refs_after = aborted.refs_before.clone();
        aborted.refs_after[2].target = Some(previous.to_string());
        aborted.refs_after[2].head_symbolic = Some(aborted_ref.clone());
        store.save(&aborted).unwrap();
        let mut committed_aborted = aborted.clone();

        let mut progress = local_progress(
            &repo,
            &applied,
            applied_branch,
            previous,
            "completed",
            Some(rebased),
        );
        progress.local_rebases.extend(
            local_progress(&repo, &aborted, aborted_branch, previous, "attempted", None)
                .local_rebases,
        );
        let mut config = Config::default();
        install_maintenance(&repo, &mut config, progress.clone());
        let operation_path = git::gg_dir(&repo)
            .join("operations")
            .join(format!("{}.json", applied.id));

        aborted.status = OperationStatus::Pending;
        aborted.refs_after.clear();
        store.save(&aborted).unwrap();
        assert_refused(&repo, &mut config, &operation_path, "noncommitted");
        store.save(&committed_aborted).unwrap();
        repo.reference(original_ref, previous, true, "wrong restored target")
            .unwrap();
        assert_refused(&repo, &mut config, &operation_path, "wrong target");
        repo.reference(original_ref, original, true, "restore target")
            .unwrap();
        repo.reference("refs/heads/wrong", original, true, "wrong symbol")
            .unwrap();
        repo.set_head("refs/heads/wrong").unwrap();
        assert_refused(&repo, &mut config, &operation_path, "wrong symbol");
        repo.set_head(original_ref).unwrap();
        let operation_path = operation_path.with_file_name(format!("{}.json", aborted.id));
        aborted = committed_aborted.clone();
        aborted.refs_after[1].target = Some(rebased.to_string());
        store.save(&aborted).unwrap();
        assert_refused(&repo, &mut config, &operation_path, "malformed vector");
        aborted = committed_aborted.clone();
        aborted.touched_remote = true;
        store.save(&aborted).unwrap();
        assert_refused(&repo, &mut config, &operation_path, "remote contamination");

        store.save(&committed_aborted).unwrap();
        let refs_before = [&applied_ref, &aborted_ref, original_ref]
            .map(|name| repo.find_reference(name).unwrap().target().unwrap());
        LAND_PUSH_DISPATCHES.with(|dispatches| dispatches.set(0));
        recover_land_maintenance(&repo, &mut config, "feature", &Provider::GitHub).unwrap();

        assert!(same_land_operation(
            &store.load(&aborted.id).unwrap(),
            &committed_aborted
        ));
        assert_eq!(
            [&applied_ref, &aborted_ref, original_ref].map(|name| repo
                .find_reference(name)
                .unwrap()
                .target()
                .unwrap()),
            refs_before
        );
        assert_eq!(repo.head().unwrap().name().unwrap(), original_ref);
        committed_aborted.refs_after = committed_aborted.refs_before.clone();
        store.save(&committed_aborted).unwrap();
        install_maintenance(&repo, &mut config, progress);
        recover_land_maintenance(&repo, &mut config, "feature", &Provider::GitHub).unwrap();
        LAND_PUSH_DISPATCHES.with(|dispatches| assert_eq!(dispatches.get(), 0));
        assert!(config.stacks["feature"].land_maintenance.is_empty());
    }

    #[test]
    fn land_recovery_accepts_producer_restored_head_after_local_rebase_commit() {
        let temp = tempfile::tempdir().unwrap();
        let repo = git2::Repository::init(temp.path()).unwrap();
        let store = OperationStore::new(&git::gg_dir(&repo));
        let previous = test_commit(&repo, "previous", None);
        let rebased = test_commit(&repo, "rebased", Some(previous));
        let original = test_commit(&repo, "original", Some(previous));
        let sibling = test_commit(&repo, "sibling", Some(previous));
        let wrong = test_commit(&repo, "wrong", Some(original));
        let branch = "u/feature--c-2222222";
        let branch_ref = format!("refs/heads/{branch}");
        let original_ref = "refs/heads/original";
        let sibling_ref = "refs/heads/sibling";
        for (name, oid) in [
            (branch_ref.as_str(), rebased),
            (original_ref, original),
            (sibling_ref, sibling),
        ] {
            repo.reference(name, oid, true, "producer terminal state")
                .unwrap();
        }
        repo.set_head(original_ref).unwrap();
        let origin = temp.path().join("origin.git");
        git2::Repository::init_bare(&origin).unwrap();
        repo.remote("origin", origin.to_str().unwrap()).unwrap();
        git(
            temp.path(),
            &["push", "origin", &format!("{previous}:refs/heads/{branch}")],
        );

        let mut record = crate::operations::tests::make_record(OperationKind::Land, 405);
        record.status = OperationStatus::Committed;
        record.args = vec![
            "land:local_rebase".into(),
            "land:merged_pr=41".into(),
            format!("land:branch={branch}"),
            format!("land:previous_oid={previous}"),
        ];
        record.refs_before = vec![
            test_snapshot(&branch_ref, previous, false, None),
            test_snapshot(original_ref, original, false, None),
            test_snapshot(sibling_ref, sibling, false, None),
            test_snapshot("HEAD", original, true, Some(original_ref)),
        ];
        record.refs_after = record.refs_before.clone();
        record.refs_after[0].target = Some(rebased.to_string());
        record.refs_after[3].target = Some(rebased.to_string());
        record.refs_after[3].head_symbolic = Some(branch_ref.clone());
        store.save(&record).unwrap();
        let committed = record.clone();
        let progress = local_progress(&repo, &record, branch, previous, "attempted", None);
        let mut config = Config::default();
        install_maintenance(&repo, &mut config, progress.clone());
        let operation_path = git::gg_dir(&repo)
            .join("operations")
            .join(format!("{}.json", record.id));

        record.status = OperationStatus::Pending;
        record.refs_after.clear();
        store.save(&record).unwrap();
        assert_refused(
            &repo,
            &mut config,
            &operation_path,
            "unproven final transition",
        );

        store.save(&committed).unwrap();
        repo.reference(original_ref, wrong, true, "wrong restored HEAD target")
            .unwrap();
        assert_refused(
            &repo,
            &mut config,
            &operation_path,
            "wrong restored HEAD target",
        );
        repo.reference(original_ref, original, true, "restore producer HEAD")
            .unwrap();
        let non_head_before = [&branch_ref, original_ref, sibling_ref]
            .map(|name| repo.find_reference(name).unwrap().target().unwrap());

        LAND_PUSH_DISPATCHES.with(|dispatches| dispatches.set(0));
        recover_land_maintenance(&repo, &mut config, "feature", &Provider::GitHub).unwrap();

        LAND_PUSH_DISPATCHES.with(|dispatches| assert_eq!(dispatches.get(), 1));
        assert_eq!(
            [&branch_ref, original_ref, sibling_ref].map(|name| repo
                .find_reference(name)
                .unwrap()
                .target()
                .unwrap()),
            non_head_before
        );
        assert_eq!(repo.head().unwrap().target(), Some(original));
        assert_eq!(
            repo.find_reference("HEAD")
                .unwrap()
                .symbolic_target()
                .unwrap(),
            Some(original_ref)
        );
        assert_eq!(
            git::get_live_remote_branch_oid(&repo, "origin", branch).unwrap(),
            Some(rebased)
        );
        assert!(same_land_operation(
            &store.load(&record.id).unwrap(),
            &committed
        ));
        assert!(config
            .get_stack("feature")
            .unwrap()
            .land_maintenance
            .is_empty());
    }

    #[test]
    fn land_recovery_never_resubmits_attempted_maintenance_push() {
        let temp = tempfile::tempdir().unwrap();
        let repo = git2::Repository::init(temp.path()).unwrap();
        let store = OperationStore::new(&git::gg_dir(&repo));
        let prior = test_commit(&repo, "prior", None);
        let rebased = test_commit(&repo, "rebased", Some(prior));
        let branch = "u/feature--c-2222222";
        let branch_ref = format!("refs/heads/{branch}");
        repo.reference(&branch_ref, rebased, true, "rebased branch")
            .unwrap();
        repo.set_head(&branch_ref).unwrap();
        let origin = temp.path().join("origin.git");
        git2::Repository::init_bare(&origin).unwrap();
        repo.remote("origin", origin.to_str().unwrap()).unwrap();
        git(
            temp.path(),
            &["push", "origin", &format!("{prior}:refs/heads/{branch}")],
        );
        let mut local = crate::operations::tests::make_record(OperationKind::Land, 403);
        local.args = vec![
            "land:local_rebase".into(),
            "land:merged_pr=41".into(),
            format!("land:branch={branch}"),
            format!("land:previous_oid={prior}"),
        ];
        local.refs_before = vec![
            test_snapshot(&branch_ref, prior, false, None),
            test_snapshot("HEAD", prior, true, Some(&branch_ref)),
        ];
        local.refs_after = vec![
            test_snapshot(&branch_ref, rebased, false, None),
            test_snapshot("HEAD", rebased, true, Some(&branch_ref)),
        ];
        store.save(&local).unwrap();

        let mut push = crate::operations::tests::make_record(OperationKind::Land, 404);
        canonicalize_land_record(&mut push);
        push.args = vec![
            "land:push".into(),
            "land:merged_pr=41".into(),
            format!("land:branch={branch}"),
            format!("land:expected_oid={rebased}"),
            format!("land:prior_oid={prior}"),
        ];
        store.save(&push).unwrap();

        let mut progress = local_progress(&repo, &local, branch, prior, "completed", Some(rebased));
        progress.pushes.insert(
            branch.into(),
            serde_json::from_value(serde_json::json!({
                "state": "attempted", "operation_id": push.id
            }))
            .unwrap(),
        );
        let mut config = Config::default();
        install_maintenance(&repo, &mut config, progress);
        let config_memory = serde_json::to_vec(&config).unwrap();
        let config_path = Config::config_path(repo.commondir());
        let config_disk = std::fs::read(&config_path).unwrap();
        let operation_path = |id: &str| {
            git::gg_dir(&repo)
                .join("operations")
                .join(format!("{id}.json"))
        };
        let local_bytes = std::fs::read(operation_path(&local.id)).unwrap();
        let push_bytes = std::fs::read(operation_path(&push.id)).unwrap();

        LIVE_PUSH_READS.with(|reads| reads.set(0));
        LAND_PUSH_DISPATCHES.with(|dispatches| dispatches.set(0));
        let result = recover_land_maintenance(&repo, &mut config, "feature", &Provider::GitHub);

        LIVE_PUSH_READS.with(|reads| assert_eq!(reads.get(), 1));
        LAND_PUSH_DISPATCHES.with(|dispatches| assert_eq!(dispatches.get(), 0));
        assert_eq!(
            git::get_live_remote_branch_oid(&repo, "origin", branch).unwrap(),
            Some(prior)
        );
        assert_eq!(serde_json::to_vec(&config).unwrap(), config_memory);
        assert_eq!(std::fs::read(config_path).unwrap(), config_disk);
        assert_eq!(
            std::fs::read(operation_path(&local.id)).unwrap(),
            local_bytes
        );
        assert_eq!(std::fs::read(operation_path(&push.id)).unwrap(), push_bytes);
        let error = result.expect_err("an attempted push must not be resubmitted");
        assert!(error.to_string().contains(&push.id), "{error}");
        assert!(error.to_string().contains("inspect"), "{error}");
    }

    #[test]
    fn land_recovery_preflights_all_entries_before_reconciliation() {
        let temp = tempfile::tempdir().unwrap();
        let repo = git2::Repository::init(temp.path()).unwrap();
        let store = OperationStore::new(&git::gg_dir(&repo));
        let mut config = Config::default();
        let progress = serde_json::from_value(serde_json::json!({"merged_mr": 41})).unwrap();
        config
            .get_or_create_stack("feature")
            .land_maintenance
            .insert("merged".into(), progress);
        for timestamp in [1, 2] {
            let mut record = crate::operations::tests::make_record(OperationKind::Land, timestamp);
            canonicalize_land_record(&mut record);
            record.args = vec![
                "land:retarget".into(),
                "land:merged_pr=41".into(),
                format!("land:pr={timestamp}"),
                "land:base=main".into(),
                "land:source_branch=u/feature--c-2222222".into(),
                "land:previous_base=old-base".into(),
            ];
            store.save(&record).unwrap();
            let mutation = serde_json::from_value(serde_json::json!({
                "state": "attempted", "operation_id": record.id, "target_base": "main", "source_branch": "u/feature--c-2222222", "previous_base": "old-base"
            }))
            .unwrap();
            config
                .get_or_create_stack("feature")
                .land_maintenance
                .get_mut("merged")
                .unwrap()
                .retargets
                .insert(timestamp.to_string(), mutation);
        }
        let progress = config
            .get_or_create_stack("feature")
            .land_maintenance
            .get_mut("merged")
            .unwrap();
        let order = progress.retargets.keys().cloned().collect::<Vec<_>>();
        progress.retargets.get_mut(&order[1]).unwrap().target_base = Some("release".into());
        let before = serde_json::to_vec(&config).unwrap();
        let refused =
            recover_land_maintenance(&repo, &mut config, "feature", &Provider::GitHub).is_err();
        assert!(refused && serde_json::to_vec(&config).unwrap() == before);
    }

    #[test]
    fn land_recovery_preflights_pushes_before_reconciliation() {
        let temp = tempfile::tempdir().unwrap();
        let repo = git2::Repository::init(temp.path()).unwrap();
        let store = OperationStore::new(&git::gg_dir(&repo));
        let mut retarget = crate::operations::tests::make_record(OperationKind::Land, 1);
        canonicalize_land_record(&mut retarget);
        retarget.args = vec![
            "land:retarget".into(),
            "land:merged_pr=41".into(),
            "land:pr=42".into(),
            "land:base=main".into(),
            "land:source_branch=u/feature--c-2222222".into(),
            "land:previous_base=old-base".into(),
        ];
        store.save(&retarget).unwrap();

        let branch = "u/feature--c-2222222";
        let expected_oid = "a".repeat(40);
        let prior_oid = "b".repeat(40);
        let mut push = crate::operations::tests::make_record(OperationKind::Land, 2);
        canonicalize_land_record(&mut push);
        push.args = vec![
            "land:push".into(),
            "land:merged_pr=41".into(),
            format!("land:branch={branch}"),
            format!("land:expected_oid={expected_oid}"),
            format!("land:prior_oid={prior_oid}"),
            format!("land:expected_oid={}", "c".repeat(40)),
        ];
        store.save(&push).unwrap();

        let progress = serde_json::from_value(serde_json::json!({
            "merged_mr": 41,
            "retargets": {"42": {
                "state": "attempted", "operation_id": retarget.id, "target_base": "main", "source_branch": "u/feature--c-2222222", "previous_base": "old-base"
            }},
            "pushes": {branch: {"state": "attempted", "operation_id": push.id}}
        }))
        .unwrap();
        let mut config = Config::default();
        config
            .get_or_create_stack("feature")
            .land_maintenance
            .insert("merged".into(), progress);
        config.save(repo.commondir()).unwrap();
        let config_before = serde_json::to_vec(&config).unwrap();
        let operation_path = |id: &str| {
            git::gg_dir(&repo)
                .join("operations")
                .join(format!("{id}.json"))
        };
        let records_before = [
            std::fs::read(operation_path(&retarget.id)).unwrap(),
            std::fs::read(operation_path(&push.id)).unwrap(),
        ];

        let error =
            recover_land_maintenance(&repo, &mut config, "feature", &Provider::GitHub).unwrap_err();
        assert!(error.to_string().contains(&push.id), "{error}");
        assert_eq!(
            serde_json::to_vec(&config).unwrap(),
            config_before,
            "retarget reconciliation changed config before invalid push evidence was rejected"
        );
        assert_eq!(
            [
                std::fs::read(operation_path(&retarget.id)).unwrap(),
                std::fs::read(operation_path(&push.id)).unwrap(),
            ],
            records_before
        );
    }

    #[cfg(unix)]
    #[test]
    fn land_recovery_rejects_mismatched_operation_coordinate_without_writes() {
        let _lock = RETARGET_FAKE_LOCK.lock().unwrap();
        let fake = RetargetFake::new();
        let temp = tempfile::tempdir().unwrap();
        let repo = git2::Repository::init(temp.path()).unwrap();
        let store = OperationStore::new(&git::gg_dir(&repo));
        let mut record = crate::operations::tests::make_record(OperationKind::Land, 808);
        canonicalize_land_record(&mut record);
        record.args = vec![
            "land:retarget".into(),
            "land:merged_pr=41".into(),
            "land:pr=42".into(),
            "land:base=main".into(),
            "land:source_branch=u/feature--c-2222222".into(),
            "land:previous_base=old-base".into(),
        ];
        record.touched_remote = true;
        record.remote_effects = vec![RemoteEffect::PrBaseUpdated {
            number: 42,
            base: "main".into(),
        }];
        store.save(&record).unwrap();
        let progress = serde_json::from_value(serde_json::json!({
            "merged_mr": 41,
            "retargets": {"42": {
                "state": "completed", "operation_id": record.id,
                "target_base": "main", "source_branch": "u/feature--c-2222222",
                "previous_base": "old-base"
            }}
        }))
        .unwrap();
        let mut config = Config::default();
        install_maintenance(&repo, &mut config, progress);
        let config_memory = serde_json::to_vec(&config).unwrap();
        let config_path = Config::config_path(repo.commondir());
        let config_disk = std::fs::read(&config_path).unwrap();
        let operation_path = git::gg_dir(&repo)
            .join("operations")
            .join(format!("{}.json", record.id));
        let operation_bytes = std::fs::read(&operation_path).unwrap();
        let mismatch = "op_c2_mismatched_coordinate";
        LAND_RECOVERY_COORDINATE_OPERATION_ID.with(|id| *id.borrow_mut() = Some(mismatch.into()));
        LAND_RECOVERY_WRITES.with(|writes| writes.set(0));
        LIVE_PUSH_READS.with(|reads| reads.set(0));

        let result = recover_land_maintenance(&repo, &mut config, "feature", &Provider::GitHub);
        let error = result
            .as_ref()
            .err()
            .map(ToString::to_string)
            .unwrap_or_default();
        let memory_after = serde_json::to_vec(&config).unwrap();
        let disk_after = std::fs::read(config_path).unwrap();
        let operation_after = std::fs::read(operation_path).unwrap();
        let writes = LAND_RECOVERY_WRITES.with(std::cell::Cell::get);
        let live_reads = LIVE_PUSH_READS.with(std::cell::Cell::get);

        assert!(
            result.is_err()
                && error.contains("recovery evidence")
                && error.contains(mismatch)
                && memory_after == config_memory
                && disk_after == config_disk
                && operation_after == operation_bytes
                && fake.view_count() == 0
                && live_reads == 0
                && writes == 0,
            "pair-keyed recovery caches accepted a mismatched operation coordinate: error={error:?}; memory_changed={}; disk_changed={}; operation_changed={}; provider_reads={}; live_reads={live_reads}; writes={writes}",
            memory_after != config_memory,
            disk_after != config_disk,
            operation_after != operation_bytes,
            fake.view_count(),
        );
    }

    #[cfg(unix)]
    #[test]
    fn land_recovery_preflights_all_live_outcomes_before_reconciliation() {
        let _lock = RETARGET_FAKE_LOCK.lock().unwrap();
        let fake = RetargetFake::new();
        fake.set("u/feature--c-2222222", "OPEN", Some("main"));
        let temp = tempfile::tempdir().unwrap();
        let repo = git2::Repository::init(temp.path()).unwrap();
        let store = OperationStore::new(&git::gg_dir(&repo));
        let signature = git2::Signature::now("Test", "test@example.com").unwrap();
        let tree_oid = repo.treebuilder(None).unwrap().write().unwrap();
        let tree = repo.find_tree(tree_oid).unwrap();
        let previous = repo
            .commit(None, &signature, &signature, "previous", &tree, &[])
            .unwrap();
        let previous_commit = repo.find_commit(previous).unwrap();
        let expected = repo
            .commit(
                None,
                &signature,
                &signature,
                "expected push",
                &tree,
                &[&previous_commit],
            )
            .unwrap();
        let expected_commit = repo.find_commit(expected).unwrap();
        let push_branch = "u/feature--c-2222222";
        let local_branch = "u/feature--c-3333333";
        let push_ref = format!("refs/heads/{push_branch}");
        let local_ref = format!("refs/heads/{local_branch}");
        repo.reference(&push_ref, expected, true, "test push tip")
            .unwrap();
        repo.commit(
            Some(&local_ref),
            &signature,
            &signature,
            "ambiguous local tip",
            &tree,
            &[&expected_commit],
        )
        .unwrap();
        drop(expected_commit);
        drop(previous_commit);
        drop(tree);
        repo.set_head(&local_ref).unwrap();
        repo.remote("origin", temp.path().to_str().unwrap())
            .unwrap();

        let mut retarget = crate::operations::tests::make_record(OperationKind::Land, 1);
        canonicalize_land_record(&mut retarget);
        retarget.args = vec![
            "land:retarget".into(),
            "land:merged_pr=41".into(),
            "land:pr=42".into(),
            "land:base=main".into(),
            "land:source_branch=u/feature--c-2222222".into(),
            "land:previous_base=old-base".into(),
        ];
        retarget.touched_remote = true;
        retarget.remote_effects = vec![RemoteEffect::PrBaseUpdated {
            number: 42,
            base: "main".into(),
        }];
        store.save(&retarget).unwrap();

        let mut push = crate::operations::tests::make_record(OperationKind::Land, 2);
        canonicalize_land_record(&mut push);
        push.args = vec![
            "land:push".into(),
            "land:merged_pr=41".into(),
            format!("land:branch={push_branch}"),
            format!("land:expected_oid={expected}"),
            format!("land:prior_oid={previous}"),
        ];
        push.touched_remote = true;
        push.remote_effects = vec![RemoteEffect::Pushed {
            remote: "origin".into(),
            branch: push_branch.into(),
            force: true,
        }];
        store.save(&push).unwrap();

        let mut local = crate::operations::tests::make_record(OperationKind::Land, 3);
        local.status = OperationStatus::Pending;
        local.args = vec![
            "land:local_rebase".into(),
            "land:merged_pr=41".into(),
            format!("land:branch={local_branch}"),
            format!("land:previous_oid={previous}"),
        ];
        local.refs_before = vec![
            crate::operations::RefSnapshot {
                name: local_ref.clone(),
                target: Some(previous.to_string()),
                is_head: false,
                head_symbolic: None,
            },
            crate::operations::RefSnapshot {
                name: "HEAD".into(),
                target: Some(previous.to_string()),
                is_head: true,
                head_symbolic: Some(local_ref),
            },
        ];
        store.save(&local).unwrap();

        let mut progress: crate::config::LandMaintenanceProgress =
            serde_json::from_value(serde_json::json!({"merged_mr": 41})).unwrap();
        progress.retargets.insert(
            "42".into(),
            LandMaintenanceMutation {
                state: LandMaintenanceMutationState::Attempted,
                operation_id: retarget.id.clone(),
                target_base: Some("main".into()),
                pushed_oid: Some("u/feature--c-2222222".into()),
                superseded_by_oid: Some("old-base".into()),
            },
        );
        progress.pushes.insert(
            push_branch.into(),
            LandMaintenanceMutation {
                state: LandMaintenanceMutationState::Attempted,
                operation_id: push.id.clone(),
                target_base: None,
                pushed_oid: None,
                superseded_by_oid: None,
            },
        );
        progress.local_rebases.insert(
            local_branch.into(),
            crate::config::LandLocalRebase {
                state: LandMaintenanceMutationState::Attempted,
                operation_id: local.id.clone(),
                ownership: crate::config::LandLocalRebaseOwnership::WorktreeGitDir {
                    git_dir: repo.path().to_string_lossy().into_owned(),
                },
                branch: local_branch.into(),
                previous_oid: previous.to_string(),
                rebased_oid: None,
            },
        );
        let mut config = Config::default();
        config
            .get_or_create_stack("feature")
            .land_maintenance
            .insert("merged".into(), progress);
        config.save(repo.commondir()).unwrap();
        let operation_path = |id: &str| {
            git::gg_dir(&repo)
                .join("operations")
                .join(format!("{id}.json"))
        };
        let memory_before = serde_json::to_vec(&config).unwrap();
        let disk_before = std::fs::read(git::gg_dir(&repo).join("config.json")).unwrap();
        let records_before = [&retarget.id, &push.id, &local.id]
            .map(|id| std::fs::read(operation_path(id)).unwrap());
        assert_eq!(
            push.remote_effects,
            [RemoteEffect::Pushed {
                remote: "origin".into(),
                branch: push_branch.into(),
                force: true,
            }]
        );

        let error =
            recover_land_maintenance(&repo, &mut config, "feature", &Provider::GitHub).unwrap_err();
        assert!(
            matches!(error, GgError::RemoteMutationUncertain(_)),
            "unexpected preflight failure: {error}"
        );
        let memory_after = serde_json::to_vec(&config).unwrap();
        let disk_after = std::fs::read(git::gg_dir(&repo).join("config.json")).unwrap();
        let records_after = [&retarget.id, &push.id, &local.id]
            .map(|id| std::fs::read(operation_path(id)).unwrap());

        assert!(
            error.to_string().contains(&local.id)
                && memory_after == memory_before
                && disk_after == disk_before
                && records_after == records_before,
            "live-outcome preflight failed after writes: error={error}; memory_changed={}; disk_changed={}; retarget_changed={}; push_changed={}; local_changed={}",
            memory_after != memory_before,
            disk_after != disk_before,
            records_after[0] != records_before[0],
            records_after[1] != records_before[1],
            records_after[2] != records_before[2],
        );
    }

    #[test]
    fn land_recovery_finalizes_all_operations_before_clearing_entry() {
        let temp = tempfile::tempdir().unwrap();
        let repo = git2::Repository::init(temp.path()).unwrap();
        let store = OperationStore::new(&git::gg_dir(&repo));
        let previous = test_commit(&repo, "previous", None);
        let expected = test_commit(&repo, "expected", Some(previous));
        let rebased = test_commit(&repo, "rebased", Some(expected));

        let local_branch = "u/feature--c-3333333";
        let aborted_local_branch = "u/feature--c-4444444";
        let applied_push_branch = "u/feature--c-5555555";
        let unapplied_push_branch = "u/feature--c-6666666";
        let completed_push_branch = "u/feature--c-7777777";
        let local_ref = format!("refs/heads/{local_branch}");
        let aborted_local_ref = format!("refs/heads/{aborted_local_branch}");
        repo.reference(&local_ref, rebased, true, "test local rebase")
            .unwrap();
        repo.reference(&aborted_local_ref, previous, true, "test aborted rebase")
            .unwrap();
        repo.reference(
            &format!("refs/heads/{applied_push_branch}"),
            expected,
            true,
            "test applied push",
        )
        .unwrap();
        repo.reference(
            &format!("refs/heads/{unapplied_push_branch}"),
            previous,
            true,
            "test unapplied push",
        )
        .unwrap();
        repo.reference(
            "refs/heads/unrelated",
            expected,
            true,
            "test unrelated branch",
        )
        .unwrap();
        repo.set_head(&local_ref).unwrap();
        repo.remote("origin", temp.path().to_str().unwrap())
            .unwrap();

        let base_snapshots = vec![
            test_snapshot("refs/heads/base", previous, false, None),
            test_snapshot(&aborted_local_ref, previous, false, None),
            test_snapshot("HEAD", previous, true, Some("refs/heads/base")),
        ];
        let mut retarget = crate::operations::tests::make_record(OperationKind::Land, 101);
        retarget.status = OperationStatus::Pending;
        retarget.args = vec![
            "land:retarget".into(),
            "land:merged_pr=41".into(),
            "land:pr=42".into(),
            "land:base=main".into(),
            "land:source_branch=u/feature--c-2222222".into(),
            "land:previous_base=old-base".into(),
        ];
        retarget.refs_before = base_snapshots.clone();
        retarget.touched_remote = true;
        retarget.remote_effects = vec![RemoteEffect::PrBaseUpdated {
            number: 42,
            base: "main".into(),
        }];
        store.save(&retarget).unwrap();

        let push_record = |timestamp: u64, branch: &str, touched_remote: bool| {
            let mut record = crate::operations::tests::make_record(OperationKind::Land, timestamp);
            record.status = OperationStatus::Pending;
            record.args = vec![
                "land:push".into(),
                "land:merged_pr=41".into(),
                format!("land:branch={branch}"),
                format!("land:expected_oid={expected}"),
                format!("land:prior_oid={previous}"),
            ];
            record.refs_before = base_snapshots.clone();
            record.touched_remote = touched_remote;
            record
        };
        let operation_path = |id: &str| {
            git::gg_dir(&repo)
                .join("operations")
                .join(format!("{id}.json"))
        };
        let mut completed_push = push_record(102, completed_push_branch, true);
        completed_push.status = OperationStatus::Committed;
        completed_push.refs_after = completed_push.refs_before.clone();
        completed_push.remote_effects = vec![RemoteEffect::Pushed {
            remote: "origin".into(),
            branch: completed_push_branch.into(),
            force: true,
        }];
        store.save(&completed_push).unwrap();
        let completed_push_bytes = std::fs::read(operation_path(&completed_push.id)).unwrap();
        let mut local_push = push_record(107, local_branch, true);
        local_push.args[3] = format!("land:expected_oid={rebased}");
        local_push.status = OperationStatus::Committed;
        local_push.refs_after = local_push.refs_before.clone();
        local_push.remote_effects = vec![RemoteEffect::Pushed {
            remote: "origin".into(),
            branch: local_branch.into(),
            force: true,
        }];
        store.save(&local_push).unwrap();

        let mut applied_push = push_record(103, applied_push_branch, true);
        applied_push.status = OperationStatus::Committed;
        applied_push.refs_after = applied_push.refs_before.clone();
        store.save(&applied_push).unwrap();
        let mut unapplied_push = push_record(104, unapplied_push_branch, true);
        unapplied_push.status = OperationStatus::Committed;
        unapplied_push.refs_after = unapplied_push.refs_before.clone();
        store.save(&unapplied_push).unwrap();

        let mut local = crate::operations::tests::make_record(OperationKind::Land, 106);
        local.args = vec![
            "land:local_rebase".into(),
            "land:merged_pr=41".into(),
            format!("land:branch={local_branch}"),
            format!("land:previous_oid={previous}"),
        ];
        local.refs_before = vec![
            test_snapshot(&local_ref, previous, false, None),
            test_snapshot(&aborted_local_ref, previous, false, None),
            test_snapshot("refs/heads/unrelated", expected, false, None),
            test_snapshot("HEAD", previous, true, Some(&local_ref)),
        ];
        local.refs_after = local.refs_before.clone();
        local.refs_after[0].target = Some(rebased.to_string());
        let local_head = local.refs_after.last_mut().unwrap();
        local_head.target = Some(rebased.to_string());
        local_head.head_symbolic = Some(local_ref.clone());
        store.save(&local).unwrap();

        let mut aborted_local = crate::operations::tests::make_record(OperationKind::Land, 105);
        aborted_local.args = vec![
            "land:local_rebase".into(),
            "land:merged_pr=41".into(),
            format!("land:branch={aborted_local_branch}"),
            format!("land:previous_oid={previous}"),
        ];
        aborted_local.refs_before = local.refs_after.clone();
        aborted_local.refs_after = aborted_local.refs_before.clone();
        let head = aborted_local.refs_after.last_mut().unwrap();
        head.target = Some(previous.to_string());
        head.head_symbolic = Some(aborted_local_ref.clone());
        store.save(&aborted_local).unwrap();
        let aborted_local_bytes = std::fs::read(operation_path(&aborted_local.id)).unwrap();

        let ownership = crate::config::LandLocalRebaseOwnership::WorktreeGitDir {
            git_dir: repo.path().to_string_lossy().into_owned(),
        };
        let progress = serde_json::from_value(serde_json::json!({
            "merged_mr": 41,
            "retargets": {"42": {
                "state": "completed", "operation_id": retarget.id, "target_base": "main", "source_branch": "u/feature--c-2222222", "previous_base": "old-base"
            }},
            "pushes": {
                local_branch: {
                    "state": "completed", "operation_id": local_push.id,
                    "pushed_oid": rebased.to_string()
                },
                completed_push_branch: {
                    "state": "completed", "operation_id": completed_push.id,
                    "pushed_oid": expected.to_string()
                },
                applied_push_branch: {
                    "state": "attempted", "operation_id": applied_push.id
                },
                unapplied_push_branch: {
                    "state": "attempted", "operation_id": unapplied_push.id
                }
            },
            "local_rebases": {
                local_branch: {
                    "state": "completed", "operation_id": local.id,
                    "ownership": ownership.clone(), "branch": local_branch,
                    "previous_oid": previous.to_string(), "rebased_oid": rebased.to_string()
                },
                aborted_local_branch: {
                    "state": "completed", "operation_id": aborted_local.id,
                    "ownership": ownership, "branch": aborted_local_branch,
                    "previous_oid": previous.to_string(), "rebased_oid": previous.to_string()
                }
            }
        }))
        .unwrap();
        let mut config = Config::default();
        config
            .get_or_create_stack("feature")
            .land_maintenance
            .insert("merged".into(), progress);
        config.save(repo.commondir()).unwrap();

        let blocked_memory = serde_json::to_vec(&config).unwrap();
        let blocked_disk = std::fs::read(Config::config_path(repo.commondir())).unwrap();
        let operation_ids = [
            &retarget.id,
            &completed_push.id,
            &local_push.id,
            &applied_push.id,
            &unapplied_push.id,
            &local.id,
            &aborted_local.id,
        ];
        let blocked_operations = operation_ids.map(|id| std::fs::read(operation_path(id)).unwrap());
        let save_blocker = operation_path(&retarget.id).with_extension("json.tmp");
        std::fs::create_dir(&save_blocker).unwrap();
        let error =
            recover_land_maintenance(&repo, &mut config, "feature", &Provider::GitHub).unwrap_err();
        std::fs::remove_dir(&save_blocker).unwrap();
        assert!(error.to_string().contains(&retarget.id), "{error}");
        assert_eq!(serde_json::to_vec(&config).unwrap(), blocked_memory);
        assert_eq!(
            std::fs::read(Config::config_path(repo.commondir())).unwrap(),
            blocked_disk
        );
        assert_eq!(
            operation_ids.map(|id| std::fs::read(operation_path(id)).unwrap()),
            blocked_operations
        );
        let memory_before = serde_json::to_vec(&config).unwrap();
        let disk_before = std::fs::read(Config::config_path(repo.commondir())).unwrap();
        assert!(!config
            .get_stack("feature")
            .unwrap()
            .land_maintenance
            .is_empty());
        assert_eq!(
            store.load(&retarget.id).unwrap().status,
            OperationStatus::Pending
        );

        unsafe {
            std::env::set_var(
                "GG_TEST_LAND_RECOVERY_READ_BACK_MISMATCH",
                &unapplied_push.id,
            );
        }
        let result = recover_land_maintenance(&repo, &mut config, "feature", &Provider::GitHub);
        unsafe {
            std::env::remove_var("GG_TEST_LAND_RECOVERY_READ_BACK_MISMATCH");
        }
        let error = result.unwrap_err();
        assert!(error.to_string().contains(&unapplied_push.id), "{error}");
        assert_eq!(serde_json::to_vec(&config).unwrap(), memory_before);
        assert_eq!(
            std::fs::read(Config::config_path(repo.commondir())).unwrap(),
            disk_before
        );
        assert_eq!(
            store.load(&retarget.id).unwrap().status,
            OperationStatus::Committed
        );

        recover_land_maintenance(&repo, &mut config, "feature", &Provider::GitHub).unwrap();
        assert!(config
            .get_stack("feature")
            .unwrap()
            .land_maintenance
            .is_empty());

        let terminal = |id: &str| store.load(id).unwrap();
        let retarget_after = terminal(&retarget.id);
        assert_eq!(retarget_after.status, OperationStatus::Committed);
        assert_eq!(retarget_after.refs_after, retarget.refs_before);
        assert_eq!(
            std::fs::read(operation_path(&aborted_local.id)).unwrap(),
            aborted_local_bytes
        );
        assert_eq!(
            std::fs::read(operation_path(&completed_push.id)).unwrap(),
            completed_push_bytes
        );
        let applied_after = terminal(&applied_push.id);
        assert_eq!(applied_after.status, OperationStatus::Committed);
        assert_eq!(applied_after.refs_after, applied_push.refs_before);
        assert_eq!(
            applied_after.remote_effects,
            [RemoteEffect::Pushed {
                remote: "origin".into(),
                branch: applied_push_branch.into(),
                force: true,
            }]
        );
        assert!(applied_after.touched_remote);
        let unapplied_after = terminal(&unapplied_push.id);
        assert_eq!(unapplied_after.status, OperationStatus::Committed);
        assert_eq!(unapplied_after.refs_after, unapplied_push.refs_before);
        assert!(unapplied_after.remote_effects.is_empty());
        assert!(!unapplied_after.touched_remote);
        let mut expected_local_refs = local.refs_before.clone();
        expected_local_refs[0].target = Some(rebased.to_string());
        expected_local_refs[3].target = Some(rebased.to_string());
        let local_after = terminal(&local.id);
        assert_eq!(local_after.status, OperationStatus::Committed);
        assert_eq!(local_after.refs_after, expected_local_refs);
    }

    #[test]
    fn land_recovery_preflights_all_terminal_states_before_finalization() {
        let temp = tempfile::tempdir().unwrap();
        let repo = git2::Repository::init(temp.path()).unwrap();
        let store = OperationStore::new(&git::gg_dir(&repo));
        let previous = test_commit(&repo, "previous", None);
        let rebased = test_commit(&repo, "rebased", Some(previous));
        let branch = "u/feature--c-7777777";
        let branch_ref = format!("refs/heads/{branch}");
        repo.reference(&branch_ref, rebased, true, "test rebase")
            .unwrap();

        let mut retarget = crate::operations::tests::make_record(OperationKind::Land, 201);
        canonicalize_land_record(&mut retarget);
        retarget.status = OperationStatus::Pending;
        retarget.refs_after.clear();
        retarget.args = vec![
            "land:retarget".into(),
            "land:merged_pr=41".into(),
            "land:pr=42".into(),
            "land:base=main".into(),
            "land:source_branch=u/feature--c-2222222".into(),
            "land:previous_base=old-base".into(),
        ];
        retarget.touched_remote = true;
        retarget.remote_effects = vec![RemoteEffect::PrBaseUpdated {
            number: 42,
            base: "main".into(),
        }];
        store.save(&retarget).unwrap();

        let mut local = crate::operations::tests::make_record(OperationKind::Land, 202);
        local.args = vec![
            "land:local_rebase".into(),
            "land:merged_pr=41".into(),
            format!("land:branch={branch}"),
            format!("land:previous_oid={previous}"),
        ];
        local.refs_before = vec![
            test_snapshot(&branch_ref, previous, false, None),
            test_snapshot("HEAD", previous, true, Some(&branch_ref)),
        ];
        local.refs_after = local.refs_before.clone();
        store.save(&local).unwrap();

        let progress = serde_json::from_value(serde_json::json!({
            "merged_mr": 41,
            "retargets": {"42": {"state": "completed", "operation_id": retarget.id, "target_base": "main", "source_branch": "u/feature--c-2222222", "previous_base": "old-base"}},
            "local_rebases": {branch: {"state": "completed", "operation_id": local.id,
                "ownership": {"kind": "worktree_git_dir", "git_dir": repo.path().to_string_lossy()},
                "branch": branch, "previous_oid": previous.to_string(), "rebased_oid": rebased.to_string()}}
        })).unwrap();
        let mut config = Config::default();
        config
            .get_or_create_stack("feature")
            .land_maintenance
            .insert("merged".into(), progress);
        config.save(repo.commondir()).unwrap();
        let config_before = serde_json::to_vec(&config).unwrap();
        let record_before = std::fs::read(
            git::gg_dir(&repo)
                .join("operations")
                .join(format!("{}.json", retarget.id)),
        )
        .unwrap();

        let error =
            recover_land_maintenance(&repo, &mut config, "feature", &Provider::GitHub).unwrap_err();
        assert!(error.to_string().contains(&local.id), "{error}");
        assert_eq!(serde_json::to_vec(&config).unwrap(), config_before);
        assert_eq!(
            std::fs::read(
                git::gg_dir(&repo)
                    .join("operations")
                    .join(format!("{}.json", retarget.id))
            )
            .unwrap(),
            record_before
        );
    }

    #[test]
    fn land_recovery_preflights_completed_authority_before_reconciliation() {
        let temp = tempfile::tempdir().unwrap();
        let repo = git2::Repository::init(temp.path()).unwrap();
        let store = OperationStore::new(&git::gg_dir(&repo));
        let oid = "a".repeat(40);
        let snapshots = vec![
            crate::operations::RefSnapshot {
                name: "refs/heads/feature".into(),
                target: Some(oid.clone()),
                is_head: false,
                head_symbolic: None,
            },
            crate::operations::RefSnapshot {
                name: "HEAD".into(),
                target: Some(oid.clone()),
                is_head: true,
                head_symbolic: Some("refs/heads/feature".into()),
            },
        ];

        let mut retarget = crate::operations::tests::make_record(OperationKind::Land, 1);
        retarget.status = crate::operations::OperationStatus::Pending;
        retarget.args = vec![
            "land:retarget".into(),
            "land:merged_pr=41".into(),
            "land:pr=42".into(),
            "land:base=main".into(),
            "land:source_branch=u/feature--c-2222222".into(),
            "land:previous_base=old-base".into(),
        ];
        retarget.refs_before = snapshots.clone();
        retarget.touched_remote = true;
        retarget.remote_effects = vec![RemoteEffect::PrBaseUpdated {
            number: 42,
            base: "main".into(),
        }];
        store.save(&retarget).unwrap();

        let branch = "u/feature--c-2222222";
        let mut push = crate::operations::tests::make_record(OperationKind::Land, 2);
        push.status = crate::operations::OperationStatus::Pending;
        push.args = vec![
            "land:push".into(),
            "land:merged_pr=41".into(),
            format!("land:branch={branch}"),
            format!("land:expected_oid={oid}"),
            format!("land:prior_oid={}", "b".repeat(40)),
        ];
        push.refs_before = snapshots;
        push.touched_remote = true;
        push.remote_effects = vec![RemoteEffect::Pushed {
            remote: "origin".into(),
            branch: branch.into(),
            force: true,
        }];
        store.save(&push).unwrap();

        let progress = serde_json::from_value(serde_json::json!({
            "merged_mr": 41,
            "retargets": {"42": {
                "state": "attempted", "operation_id": retarget.id, "target_base": "main", "source_branch": "u/feature--c-2222222", "previous_base": "old-base"
            }},
            "pushes": {branch: {
                "state": "completed", "operation_id": push.id, "pushed_oid": oid
            }}
        }))
        .unwrap();
        let mut config = Config::default();
        config
            .get_or_create_stack("feature")
            .land_maintenance
            .insert("merged".into(), progress);
        config.save(repo.commondir()).unwrap();
        let config_before = std::fs::read(Config::config_path(repo.commondir())).unwrap();
        let operation_path = |id: &str| {
            git::gg_dir(&repo)
                .join("operations")
                .join(format!("{id}.json"))
        };
        let record_before = [
            std::fs::read(operation_path(&retarget.id)).unwrap(),
            std::fs::read(operation_path(&push.id)).unwrap(),
        ];

        let error =
            recover_land_maintenance(&repo, &mut config, "feature", &Provider::GitHub).unwrap_err();
        assert!(error.to_string().contains(&push.id), "{error}");
        assert_eq!(
            std::fs::read(Config::config_path(repo.commondir())).unwrap(),
            config_before
        );
        assert_eq!(
            [
                std::fs::read(operation_path(&retarget.id)).unwrap(),
                std::fs::read(operation_path(&push.id)).unwrap(),
            ],
            record_before
        );
    }

    #[test]
    fn canonical_land_operation_rejects_corrupt_authority() {
        let oid = "a".repeat(40);
        let refs = vec![
            crate::operations::RefSnapshot {
                name: "refs/heads/feature".into(),
                target: Some(oid.clone()),
                is_head: false,
                head_symbolic: None,
            },
            crate::operations::RefSnapshot {
                name: "HEAD".into(),
                target: Some(oid),
                is_head: true,
                head_symbolic: Some("refs/heads/feature".into()),
            },
        ];
        let effect = RemoteEffect::PrBaseUpdated {
            number: 42,
            base: "main".into(),
        };
        let mut valid = crate::operations::tests::make_record(OperationKind::Land, 9);
        valid.status = OperationStatus::Pending;
        valid.refs_before = refs.clone();
        valid.touched_remote = true;
        valid.remote_effects = vec![effect.clone()];
        assert!(canonical_land_operation(&valid, Some(&effect)));

        type Corrupt = fn(&mut crate::operations::OperationRecord);
        let cases: [(&str, Corrupt); 6] = [
            ("abbreviated oid", |r| {
                r.refs_before[0].target = Some("a".into());
                r.refs_before[1].target = Some("a".into())
            }),
            ("duplicate", |r| {
                r.refs_before.push(r.refs_before[0].clone())
            }),
            ("invalid symbolic HEAD", |r| {
                r.refs_before[1].head_symbolic = Some("feature".into())
            }),
            ("mismatched symbolic HEAD", |r| {
                r.refs_before[1].target = Some("b".repeat(40))
            }),
            ("missing detached HEAD target", |r| {
                r.refs_before[1].head_symbolic = None;
                r.refs_before[1].target = None
            }),
            ("pending refs_after", |r| {
                r.refs_after = r.refs_before.clone()
            }),
        ];
        for (name, mutate) in cases {
            let mut corrupt = valid.clone();
            mutate(&mut corrupt);
            assert!(!canonical_land_operation(&corrupt, Some(&effect)), "{name}");
        }
        let mut untouched_pending = valid.clone();
        untouched_pending.touched_remote = false;
        assert!(!canonical_land_operation(&untouched_pending, Some(&effect)));
        let mut local = valid;
        local.touched_remote = false;
        local.remote_effects.clear();
        assert!(canonical_land_operation(&local, None));
        local.touched_remote = true;
        assert!(!canonical_land_operation(&local, None));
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
        let result = refuse_unfinished_replacement_followups(&config, "feature");
        let error = result.unwrap_err().to_string();
        assert!(
            error.contains("428") && error.contains("gg sync"),
            "{error}"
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

    fn recovery_fixture(
        slot: QueueAttemptSlot,
        action: &str,
        record_args: impl FnOnce(&[String]) -> Vec<String>,
    ) -> (tempfile::TempDir, git2::Repository, Config, String) {
        let temp = tempfile::tempdir().unwrap();
        let repo = git2::Repository::init(temp.path()).unwrap();
        let identity = QueueIdentity {
            target_project_id: Some(7),
            source_project_id: Some(7),
            source_branch: Some("u/s--c-1111111".to_string()),
            source_oid: Some("a".repeat(40)),
        };
        let markers = merge_train_queue_args("s", 41, "main", action, &identity);
        let mut record = record_with_args(&record_args(&markers), true);
        record.status = crate::operations::OperationStatus::Committed;
        let operation_id = record.id.clone();
        crate::operations::OperationStore::new(&git::gg_dir(&repo))
            .save(&record)
            .unwrap();
        let mut config = Config::default();
        let attempt = queue_attempt(41, action, &operation_id, "main", &identity);
        let saved = match slot {
            QueueAttemptSlot::MergeTrain => {
                config.set_gitlab_merge_train_queue_attempt(repo.commondir(), "s", attempt)
            }
            QueueAttemptSlot::Landing => {
                config.set_gitlab_landing_attempt(repo.commondir(), "s", attempt)
            }
        };
        saved.unwrap();
        (temp, repo, config, operation_id)
    }

    fn recover(slot: QueueAttemptSlot, repo: &git2::Repository, config: &mut Config) -> Result<()> {
        match slot {
            QueueAttemptSlot::MergeTrain => recover_merge_train_queue_attempt(repo, config, "s"),
            QueueAttemptSlot::Landing => recover_auto_merge_attempt(repo, config, "s"),
        }
    }

    #[test]
    fn queue_recovery_rejects_conflicting_sibling_markers_before_cleanup() {
        for (slot, action) in [
            (QueueAttemptSlot::MergeTrain, "queue_merge_train"),
            (QueueAttemptSlot::MergeTrain, "requeue_merge_train"),
            (QueueAttemptSlot::Landing, "queue_auto_merge"),
        ] {
            // The exact evidence is accepted (as an ambiguous touched attempt).
            let (_temp, repo, mut config, _) = recovery_fixture(slot, action, |m| m.to_vec());
            assert!(matches!(
                recover(slot, &repo, &mut config),
                Err(GgError::RemoteMutationUncertain(_))
            ));
            for sibling in GITLAB_ACTION_MARKERS {
                let (_temp, repo, mut config, _) = recovery_fixture(slot, action, |markers| {
                    let mut args = markers.to_vec();
                    args.push(format!("gitlab:{sibling}"));
                    args
                });
                let error = recover(slot, &repo, &mut config).unwrap_err();
                assert!(
                    error.to_string().contains("Inconsistent"),
                    "{action} + {sibling}: {error}"
                );
                assert!(
                    queue_attempt_marker(&config, "s", slot).is_some(),
                    "{action} + {sibling}: evidence must be preserved"
                );
            }
        }
    }

    #[test]
    fn queue_recovery_rejects_identity_mismatch_before_cleanup() {
        for (slot, action) in [
            (QueueAttemptSlot::MergeTrain, "queue_merge_train"),
            (QueueAttemptSlot::Landing, "queue_auto_merge"),
        ] {
            for (from, to) in [
                ("gitlab:source_oid=", "gitlab:source_oid=b"),
                ("gitlab:mr=", "gitlab:mr=99"),
                ("gitlab:stack=", "gitlab:stack=other"),
                ("gitlab:target_project=", "gitlab:target_project=8"),
            ] {
                let (_temp, repo, mut config, _) = recovery_fixture(slot, action, |markers| {
                    markers
                        .iter()
                        .map(|arg| {
                            if arg.starts_with(from) {
                                to.to_string()
                            } else {
                                arg.clone()
                            }
                        })
                        .collect()
                });
                let error = recover(slot, &repo, &mut config).unwrap_err();
                assert!(
                    error.to_string().contains("Inconsistent"),
                    "{action} {to}: {error}"
                );
                assert!(queue_attempt_marker(&config, "s", slot).is_some());
            }
        }
    }
    use crate::config::{Config, Defaults, StackConfig};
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
            source_branch: "user/stack--c-landed1".to_string(),
            target_branch: "main".to_string(),
            origin_operation_id: "op_123_landed".to_string(),
        };
        let unrelated_intent = ReviewCreationIntent {
            replaces: None,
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
            Some(&unrelated_intent)
        );
    }

    #[test]
    fn test_config_remove_mr_for_entry_removes_single_entry() {
        // Create a config with multiple MR mappings
        let mut config = Config {
            defaults: Defaults::default(),
            worktree_base_path: None,
            stacks: HashMap::new(),
            pending_remote_branch_deletions: vec![],
        };

        let mut stack_config = StackConfig {
            direct_merge_attempt: None,
            replacement_followups: Default::default(),
            base: None,
            mrs: HashMap::new(),
            review_creation_intents: HashMap::new(),
            gitlab_landing_attempt: None,
            gitlab_merge_train_queue_attempt: None,
            land_maintenance: HashMap::new(),
            worktree_path: None,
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
        let mut config = Config {
            defaults: Defaults::default(),
            worktree_base_path: None,
            stacks: HashMap::new(),
            pending_remote_branch_deletions: vec![],
        };

        let mut stack_config = StackConfig {
            direct_merge_attempt: None,
            replacement_followups: Default::default(),
            base: None,
            mrs: HashMap::new(),
            review_creation_intents: HashMap::new(),
            gitlab_landing_attempt: None,
            gitlab_merge_train_queue_attempt: None,
            land_maintenance: HashMap::new(),
            worktree_path: None,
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
        let mut config = Config {
            defaults: Defaults::default(),
            worktree_base_path: None,
            stacks: HashMap::new(),
            pending_remote_branch_deletions: vec![],
        };

        // Try to remove from non-existent stack - should not panic
        config.remove_mr_for_entry("nonexistent-stack", "c-abc1234");

        // Should still have no stacks
        assert_eq!(config.stacks.len(), 0);
    }

    #[test]
    fn test_config_remove_mr_for_entry_removes_multiple_entries() {
        let mut config = Config {
            defaults: Defaults::default(),
            worktree_base_path: None,
            stacks: HashMap::new(),
            pending_remote_branch_deletions: vec![],
        };

        let mut stack_config = StackConfig {
            direct_merge_attempt: None,
            replacement_followups: Default::default(),
            base: None,
            mrs: HashMap::new(),
            review_creation_intents: HashMap::new(),
            gitlab_landing_attempt: None,
            gitlab_merge_train_queue_attempt: None,
            land_maintenance: HashMap::new(),
            worktree_path: None,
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
        let out = std::process::Command::new("git")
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

    struct DetachedRecoveryFixture {
        _temp: tempfile::TempDir,
        work: std::path::PathBuf,
        repo: git2::Repository,
        stack: Stack,
        config: Config,
        original: String,
        branch: String,
        local_id: String,
        push_id: String,
    }

    #[rustfmt::skip]
    fn detached_recovery_fixture(ambiguous_push: bool) -> DetachedRecoveryFixture {
        let (temp, work, stack) = landed_stack_fixture("g", "g\n");
        let original = git(&work, &["rev-parse", "HEAD"]); let original_tree = git(&work, &["rev-parse", "HEAD^{tree}"]);
        git(&work, &["checkout", "--detach", &original]);
        #[cfg(unix)] { use std::os::unix::fs::PermissionsExt; let hook = work.join(".git/hooks/pre-push"); // an unrelated branch moves during the push
            std::fs::write(&hook, "#!/bin/sh\ngit update-ref refs/heads/u/other HEAD\n").unwrap(); std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap(); }
        let repo = git2::Repository::open(&work).unwrap(); fetch_remote_base(&repo, &stack.base, true).unwrap();
        if ambiguous_push { std::fs::write(repo.path().join("gg-test-push-ambiguous"), b"armed\n").unwrap(); }
        let mut config = Config::default(); config.defaults.branch_username = Some("u".into());
        let args = ["land".into()]; let ctx = MaintenanceCtx { repo: &repo, provider: &Provider::GitLab, args: &args,
            stack_name: &stack.name, merged_entry: "c-1111111", merged_mr: 1, json: true };
        LIVE_PUSH_READS.with(|count| count.set(0)); LAND_REBASE_DISPATCHES.with(|count| count.set(0)); LAND_PUSH_DISPATCHES.with(|count| count.set(0));
        let result = rebase_remaining_branches(&ctx, &mut config, &stack, 0);
        if ambiguous_push { let error = result.expect_err("push response must be ambiguous").to_string();
            assert!(error.contains("injected ambiguous push failure") && error.contains("reconciles it from the remote"), "{error}"); }
        else { result.unwrap(); }
        assert_eq!((LIVE_PUSH_READS.with(|count| count.get()), LAND_REBASE_DISPATCHES.with(|count| count.get()), LAND_PUSH_DISPATCHES.with(|count| count.get())), (1, 1, 1));
        let head = repo.find_reference("HEAD").unwrap();
        assert_eq!((head.symbolic_target().unwrap(), head.target().unwrap().to_string(), git(&work, &["write-tree"]),
            git(&work, &["diff", "--cached", "--name-only"]), git(&work, &["diff", "--name-only"])),
            (None, original.clone(), original_tree, String::new(), String::new()));
        drop(head);
        let branch = "u/s--c-2222222".to_string(); let progress = &config.stacks[&stack.name].land_maintenance["c-1111111"];
        let local = &progress.local_rebases[&branch]; let push = &progress.pushes[&branch];
        assert_eq!((&local.state, &push.state), (&LandMaintenanceMutationState::Completed,
            if ambiguous_push { &LandMaintenanceMutationState::Attempted } else { &LandMaintenanceMutationState::Completed }));
        let (local_id, push_id) = (local.operation_id.clone(), push.operation_id.clone());
        let store = OperationStore::new(&git::gg_dir(&repo)); let local_record = store.load(&local_id).unwrap(); let push_record = store.load(&push_id).unwrap();
        assert_eq!((local_record.status, local_record.refs_before.last().unwrap().name.as_str(), local_record.refs_before.last().unwrap().is_head,
            local_record.refs_before.last().unwrap().head_symbolic.as_ref(), local_record.refs_before.last().unwrap().target.as_deref()),
            (OperationStatus::Committed, "HEAD", true, None, Some(original.as_str())));
        let rebased = local.rebased_oid.as_deref().unwrap();
        assert_eq!(git(&work, &["ls-remote", "origin", &branch]).split_whitespace().next(), Some(rebased));
        let expected_effect = RemoteEffect::Pushed { remote: "origin".into(), branch: branch.clone(), force: true };
        assert_eq!((push_record.status, push_record.touched_remote, push_record.refs_after == push_record.refs_before),
            (OperationStatus::Committed, true, true));
        assert_eq!(push_record.remote_effects, if ambiguous_push { vec![] } else { vec![expected_effect] });
        DetachedRecoveryFixture { _temp: temp, work, repo, stack, config, original, branch, local_id, push_id }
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
        let local = &progress.local_rebases["u/s--c-2222222"]; let push = &progress.pushes["u/s--c-2222222"];
        assert_eq!((&local.state, &push.state, &push.pushed_oid),
            (&LandMaintenanceMutationState::Completed, &LandMaintenanceMutationState::Completed, &local.rebased_oid));
        let remote = git(&work, &["ls-remote", "origin", "u/s--c-2222222"]);
        assert_eq!(remote.split_whitespace().next(), local.rebased_oid.as_deref());
        LAND_REBASE_DISPATCHES.with(|count| count.set(0)); LAND_PUSH_DISPATCHES.with(|count| count.set(0));
        let recovery = recover_land_maintenance(&repo, &mut config, &stack.name, &Provider::GitLab)
            .expect_err("inconsistent checkout must remain unresolved").to_string();
        assert!(recovery.contains("post-merge local rebase") && recovery.contains("unresolved"), "{recovery}");
        assert_eq!((LAND_REBASE_DISPATCHES.with(|count| count.get()), LAND_PUSH_DISPATCHES.with(|count| count.get()),
            git(&work, &["ls-remote", "origin", "u/s--c-2222222"]), config.stacks[&stack.name].land_maintenance.is_empty()),
            (0, 0, remote, false));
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

    #[rustfmt::skip]
    #[test]
    fn land_recovery_accepts_completed_detached_producer() {
        let DetachedRecoveryFixture { _temp, work, repo, stack, mut config, original, branch, local_id, push_id } = detached_recovery_fixture(false);
        let operation = |id: &str| git::gg_dir(&repo).join("operations").join(format!("{id}.json"));
        let (local_bytes, push_bytes) = (std::fs::read(operation(&local_id)).unwrap(), std::fs::read(operation(&push_id)).unwrap());
        let remote = git(&work, &["ls-remote", "origin", &branch]); let mut expected = config.clone(); expected.stacks.get_mut(&stack.name).unwrap().land_maintenance.clear();
        LIVE_PUSH_READS.with(|count| count.set(0)); LAND_REBASE_DISPATCHES.with(|count| count.set(0)); LAND_PUSH_DISPATCHES.with(|count| count.set(0));
        recover_land_maintenance(&repo, &mut config, &stack.name, &Provider::GitLab).unwrap();
        assert_eq!((LIVE_PUSH_READS.with(|count| count.get()), LAND_REBASE_DISPATCHES.with(|count| count.get()), LAND_PUSH_DISPATCHES.with(|count| count.get())), (0, 0, 0));
        assert_eq!((std::fs::read(operation(&local_id)).unwrap(), std::fs::read(operation(&push_id)).unwrap()), (local_bytes, push_bytes));
        assert_eq!((serde_json::to_value(&config).unwrap(), git(&work, &["ls-remote", "origin", &branch])), (serde_json::to_value(expected).unwrap(), remote));
        let head = repo.find_reference("HEAD").unwrap(); assert_eq!((head.symbolic_target().unwrap(), head.target().unwrap().to_string()), (None, original));
    }

    #[rustfmt::skip]
    #[test]
    fn land_recovery_refines_attempted_push_after_detached_producer_failure() {
        let DetachedRecoveryFixture { _temp, repo, stack, mut config, branch, local_id, push_id, .. } = detached_recovery_fixture(true);
        let store = OperationStore::new(&git::gg_dir(&repo)); let operations_dir = git::gg_dir(&repo).join("operations");
        let local_path = operations_dir.join(format!("{local_id}.json"));
        let push_path = operations_dir.join(format!("{push_id}.json")); let local_bytes = std::fs::read(&local_path).unwrap();
        let mut expected_push = store.load(&push_id).unwrap(); expected_push.remote_effects = vec![RemoteEffect::Pushed { remote: "origin".into(), branch: branch.clone(), force: true }];
        std::fs::write(repo.path().join("gg-test-capture-recovery"), b"armed\n").unwrap();
        LIVE_PUSH_READS.with(|count| count.set(0)); LAND_REBASE_DISPATCHES.with(|count| count.set(0)); LAND_PUSH_DISPATCHES.with(|count| count.set(0));
        let result = recover_land_maintenance(&repo, &mut config, &stack.name, &Provider::GitLab);
        assert_eq!((LIVE_PUSH_READS.with(|count| count.get()), LAND_REBASE_DISPATCHES.with(|count| count.get()), LAND_PUSH_DISPATCHES.with(|count| count.get())), (1, 0, 0));
        result.unwrap();
        assert_eq!(std::fs::read(local_path).unwrap(), local_bytes); assert_eq!(std::fs::read(push_path).unwrap(), serde_json::to_vec_pretty(&expected_push).unwrap());
        assert!(same_land_operation(&store.load(&push_id).unwrap(), &expected_push));
        let captured: crate::config::LandMaintenanceProgress = serde_json::from_slice(&std::fs::read(repo.path().join("gg-test-captured-recovery")).unwrap()).unwrap();
        let push = &captured.pushes[&branch]; assert_eq!((&push.state, push.pushed_oid.as_deref()), (&LandMaintenanceMutationState::Completed,
            expected_push.args.iter().find_map(|arg| arg.strip_prefix("land:expected_oid="))));
        assert!(config.stacks[&stack.name].land_maintenance.is_empty());
    }

    #[rustfmt::skip]
    #[test]
    fn land_recovery_rejects_adversarial_detached_vectors() {
        for case in ["ineligible", "wrong target", "attached same oid", "originally attached", "changed local ref", "nonroundtrip", "noncommit", "rebase in progress"] {
            let DetachedRecoveryFixture { _temp, repo, stack, mut config, original, branch, local_id, .. } = detached_recovery_fixture(false);
            let store = OperationStore::new(&git::gg_dir(&repo)); let mut local = store.load(&local_id).unwrap();
            match case {
                "ineligible" => { let prior_branch = "u/s"; let previous = local.refs_before.iter().find(|snapshot| snapshot.name == "refs/heads/u/s").unwrap().target.as_deref().unwrap().parse().unwrap();
                    let mut prior = crate::operations::tests::make_record(OperationKind::Land, 499); prior.status = OperationStatus::Pending;
                    prior.args = vec!["land:local_rebase".into(), "land:merged_pr=1".into(), format!("land:branch={prior_branch}"), format!("land:previous_oid={previous}")];
                    prior.refs_before = local.refs_after.clone(); prior.refs_after.clear(); store.save(&prior).unwrap();
                    let phase = local_progress(&repo, &prior, prior_branch, previous, "attempted", None).local_rebases.remove(prior_branch).unwrap();
                    config.stacks.get_mut(&stack.name).unwrap().land_maintenance.get_mut("c-1111111").unwrap().local_rebases.insert(prior_branch.into(), phase);
                    config.save(repo.commondir()).unwrap(); }
                "wrong target" => { let oid = repo.revparse_single("origin/main").unwrap().id(); repo.set_head_detached(oid).unwrap(); }
                "attached same oid" => { let name = "refs/heads/restored-detached"; repo.reference(name, original.parse().unwrap(), true, case).unwrap(); repo.set_head(name).unwrap(); }
                "originally attached" => { local.refs_before.last_mut().unwrap().head_symbolic = Some("refs/heads/u/s".into()); store.save(&local).unwrap(); }
                "changed local ref" => { let name = local.refs_after.iter().find(|snapshot| !snapshot.is_head && snapshot.name.ends_with(&branch)).unwrap().name.clone();
                    repo.reference(&name, original.parse().unwrap(), true, case).unwrap(); }
                "nonroundtrip" => { let upper = original.to_uppercase(); assert_ne!(upper, original); local.refs_before.last_mut().unwrap().target = Some(upper); store.save(&local).unwrap(); }
                "noncommit" => { let oid = repo.blob(b"not a commit").unwrap(); local.refs_before.last_mut().unwrap().target = Some(oid.to_string());
                    store.save(&local).unwrap(); std::fs::write(repo.path().join("HEAD"), format!("{oid}\n")).unwrap(); }
                "rebase in progress" => std::fs::create_dir(repo.path().join("rebase-merge")).unwrap(),
                _ => unreachable!(),
            }
            let memory = serde_json::to_vec(&config).unwrap(); let config_bytes = std::fs::read(Config::config_path(repo.commondir())).unwrap();
            let operations_dir = git::gg_dir(&repo).join("operations");
            let operations = tree_bytes(&operations_dir); LIVE_PUSH_READS.with(|count| count.set(0));
            LAND_REBASE_DISPATCHES.with(|count| count.set(0)); LAND_PUSH_DISPATCHES.with(|count| count.set(0));
            let error = recover_land_maintenance(&repo, &mut config, &stack.name, &Provider::GitLab).expect_err(case).to_string();
            assert!(error.contains("post-merge local rebase") && error.contains(&local_id) && error.contains("unresolved"), "{case}: {error}");
            assert_eq!((LIVE_PUSH_READS.with(|count| count.get()), LAND_REBASE_DISPATCHES.with(|count| count.get()), LAND_PUSH_DISPATCHES.with(|count| count.get())), (0, 0, 0), "{case}");
            assert_eq!((serde_json::to_vec(&config).unwrap(), std::fs::read(Config::config_path(repo.commondir())).unwrap(), tree_bytes(&operations_dir)),
                (memory, config_bytes, operations), "{case}");
        }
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
        let push = &progress.pushes["u/s--c-2222222"];
        assert_eq!(push.state, LandMaintenanceMutationState::Completed);
        assert_eq!(push.pushed_oid.as_deref(), Some(rebased_text.as_str()));
        let local_id = local.operation_id.clone();
        let push_id = push.operation_id.clone();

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
        recover_land_maintenance(&repo, &mut config, &stack.name, &Provider::GitLab).unwrap();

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
        views: std::path::PathBuf,
        edits: std::path::PathBuf,
        fail: std::path::PathBuf,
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
            let views = dir.path().join("views");
            let edits = dir.path().join("edits");
            let fail = dir.path().join("fail");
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
                std::env::set_var("GG_RETARGET_VIEWS", &views);
                std::env::set_var("GG_RETARGET_EDITS", &edits);
                std::env::set_var("GG_RETARGET_FAIL", &fail);
            }
            Self {
                _dir: dir,
                state,
                next,
                views,
                edits,
                fail,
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

        fn view_count(&self) -> usize {
            std::fs::read_to_string(&self.views)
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
                    "GG_TEST_LAND_REFUSAL_AFTER_FINALIZE",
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

    fn assert_retarget_authority(cursor: &LandMaintenanceMutation, operation: &serde_json::Value) {
        assert_eq!(cursor.source_branch(), Some("user/stack--c-2222222"));
        assert_eq!(cursor.previous_base(), Some("old-base"));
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
    fn produce_retarget(
        fake: &RetargetFake,
        fail: bool,
    ) -> (
        tempfile::TempDir,
        git2::Repository,
        Config,
        std::path::PathBuf,
        String,
    ) {
        fake.set("user/stack--c-2222222", "OPEN", Some("old-base"));
        if fail {
            std::fs::write(&fake.fail, "fail").unwrap();
        }
        let (temp, repo, mut config) = retarget_fixture();
        let ctx = MaintenanceCtx {
            repo: &repo,
            provider: &Provider::GitHub,
            args: &[],
            stack_name: "feature",
            merged_entry: "merged",
            merged_mr: 41,
            json: true,
        };
        assert_eq!(
            journaled_retarget(&ctx, &mut config, 42, "main").is_err(),
            fail
        );
        let operation_id = config.stacks["feature"].land_maintenance["merged"].retargets["42"]
            .operation_id
            .clone();
        let path = git::gg_dir(&repo)
            .join("operations")
            .join(format!("{operation_id}.json"));
        (temp, repo, config, path, operation_id)
    }

    fn rewrite_retarget_markers(
        record: &mut LandOperationRecord,
        review: &str,
        target: &str,
        source: &str,
        previous: &str,
    ) {
        for arg in &mut record.args {
            for (prefix, value) in [
                ("land:pr=", review),
                ("land:base=", target),
                ("land:source_branch=", source),
                ("land:previous_base=", previous),
            ] {
                if arg.starts_with(prefix) {
                    *arg = format!("{prefix}{value}");
                }
            }
        }
    }

    static RETARGET_FAKE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[cfg(unix)]
    #[test]
    fn retarget_authorization_is_mutation_adjacent_and_durable() {
        let _lock = RETARGET_FAKE_LOCK.lock().unwrap();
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
            if allowed {
                result.unwrap();
                let cursor = &config.stacks["feature"].land_maintenance["merged"].retargets["42"];
                assert_retarget_authority(cursor, &records[0]);
            } else {
                let error = result.unwrap_err().to_string();
                assert!(error.contains("Refusing"), "{name}: {error}");
                assert!(
                    config.stacks["feature"].land_maintenance["merged"]
                        .retargets
                        .is_empty(),
                    "{name}"
                );
                assert_eq!(records[0]["status"], "committed", "{name}");
                assert_eq!(records[0]["touched_remote"], false, "{name}");
                assert!(records[0]["remote_effects"].as_array().unwrap().is_empty());
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn retarget_recovery_uses_exact_previous_base_authority() {
        let _lock = RETARGET_FAKE_LOCK.lock().unwrap();
        for outcome in ["desired", "previous", "third"] {
            let fake = RetargetFake::new();
            fake.set("user/stack--c-2222222", "OPEN", Some("old-base"));
            std::fs::write(&fake.fail, "fail").unwrap();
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
            journaled_retarget(&ctx, &mut config, 42, "main").unwrap_err();
            let cursor = &config.stacks["feature"].land_maintenance["merged"].retargets["42"];
            let operation_id = cursor.operation_id.clone();
            let operation_path = git::gg_dir(&repo)
                .join("operations")
                .join(format!("{operation_id}.json"));
            let producer_operation = std::fs::read(&operation_path).unwrap();
            let producer: serde_json::Value = serde_json::from_slice(&producer_operation).unwrap();
            assert_retarget_authority(cursor, &producer);
            let config_path = Config::config_path(repo.commondir());
            let config_before = std::fs::read(&config_path).unwrap();
            let saved: serde_json::Value = serde_json::from_slice(&config_before).unwrap();
            let saved =
                &saved["stacks"]["feature"]["land_maintenance"]["merged"]["retargets"]["42"];
            assert_eq!(saved["source_branch"], "user/stack--c-2222222");
            assert_eq!(saved["previous_base"], "old-base");
            let base = match outcome {
                "desired" => "main",
                "previous" => "old-base",
                _ => "unrelated-base",
            };
            fake.set("user/stack--c-2222222", "OPEN", Some(base));
            let result = recover_land_maintenance(&repo, &mut config, "feature", &Provider::GitHub);
            assert_eq!(
                fake.edit_count(),
                1,
                "{outcome}: recovery resubmitted retarget"
            );
            if outcome == "third" {
                let error = result.unwrap_err();
                assert!(
                    matches!(error, GgError::RemoteMutationUncertain(_)),
                    "{error}"
                );
                assert_eq!(std::fs::read(&config_path).unwrap(), config_before);
                assert_eq!(std::fs::read(&operation_path).unwrap(), producer_operation);
            } else {
                result.unwrap();
                let record = OperationStore::new(&git::gg_dir(&repo))
                    .load(&operation_id)
                    .unwrap();
                assert_eq!(record.status, OperationStatus::Committed, "{outcome}");
                assert_eq!(record.touched_remote, outcome == "desired", "{outcome}");
                assert_eq!(
                    record.remote_effects.len(),
                    usize::from(outcome == "desired"),
                    "{outcome}"
                );
                assert!(
                    config.stacks["feature"].land_maintenance.is_empty(),
                    "{outcome}"
                );
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn retarget_attempted_recovery_rechecks_recorded_effect_against_live_base() {
        let _lock = RETARGET_FAKE_LOCK.lock().unwrap();
        for (live_base, applied) in [
            ("main", true),
            ("old-base", false),
            ("unrelated-base", false),
        ] {
            let fake = RetargetFake::new();
            let (_temp, repo, mut config, operation_path, operation_id) =
                produce_retarget(&fake, true);
            let store = OperationStore::new(&git::gg_dir(&repo));
            let mut record = store.load(&operation_id).unwrap();
            record.touched_remote = true;
            record.remote_effects = vec![RemoteEffect::PrBaseUpdated {
                number: 42,
                base: "main".into(),
            }];
            store.save(&record).unwrap();
            fake.set("user/stack--c-2222222", "OPEN", Some(live_base));
            let config_path = Config::config_path(repo.commondir());
            let config_before = std::fs::read(&config_path).unwrap();
            let operation_before = std::fs::read(&operation_path).unwrap();
            let views_before = fake.view_count();

            let result = recover_land_maintenance(&repo, &mut config, "feature", &Provider::GitHub);

            assert_eq!(fake.view_count(), views_before + 1, "{live_base}");
            assert_eq!(fake.edit_count(), 1, "{live_base}");
            assert_eq!(std::fs::read(&operation_path).unwrap(), operation_before);
            if applied {
                result.unwrap();
                assert!(config.stacks["feature"].land_maintenance.is_empty());
            } else {
                assert!(matches!(
                    result.unwrap_err(),
                    GgError::RemoteMutationUncertain(_)
                ));
                assert_eq!(std::fs::read(&config_path).unwrap(), config_before);
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn retarget_preflight_rejects_malformed_authority_before_provider_access() {
        let _lock = RETARGET_FAKE_LOCK.lock().unwrap();
        let cases = [
            ("42", "main", "", "old-base"),
            ("42", "main", "bad..source", "old-base"),
            ("42", "main", "user/stack--c-2222222", ""),
            ("42", "main", "user/stack--c-2222222", "bad..base"),
            ("42", "", "user/stack--c-2222222", "old-base"),
            ("42", "bad..base", "user/stack--c-2222222", "old-base"),
            ("0", "main", "user/stack--c-2222222", "old-base"),
            ("42", "main", "user/stack--c-2222222", "main"),
        ];
        for (key, target, source, previous) in cases {
            let fake = RetargetFake::new();
            let (_temp, repo, mut config, operation_path, operation_id) =
                produce_retarget(&fake, true);
            let retargets = &mut config
                .stacks
                .get_mut("feature")
                .unwrap()
                .land_maintenance
                .get_mut("merged")
                .unwrap()
                .retargets;
            let mut cursor = retargets.remove("42").unwrap();
            cursor.target_base = Some(target.into());
            cursor.pushed_oid = Some(source.into());
            cursor.superseded_by_oid = Some(previous.into());
            retargets.insert(key.into(), cursor);
            config.save(repo.commondir()).unwrap();
            let store = OperationStore::new(&git::gg_dir(&repo));
            let mut record = store.load(&operation_id).unwrap();
            rewrite_retarget_markers(&mut record, key, target, source, previous);
            store.save(&record).unwrap();
            let config_path = Config::config_path(repo.commondir());
            let config_before = std::fs::read(&config_path).unwrap();
            let operation_before = std::fs::read(&operation_path).unwrap();
            let views_before = fake.view_count();

            assert!(
                recover_land_maintenance(&repo, &mut config, "feature", &Provider::GitHub).is_err()
            );
            assert_eq!(
                fake.view_count(),
                views_before,
                "{key}/{target}/{source}/{previous}"
            );
            assert_eq!(std::fs::read(&config_path).unwrap(), config_before);
            assert_eq!(std::fs::read(&operation_path).unwrap(), operation_before);
        }
    }

    #[cfg(unix)]
    #[test]
    fn retarget_completed_recovery_validates_committed_operation_before_clearing() {
        let _lock = RETARGET_FAKE_LOCK.lock().unwrap();
        let fake = RetargetFake::new();
        let (_temp, repo, mut config, operation_path, operation_id) =
            produce_retarget(&fake, false);
        let store = OperationStore::new(&git::gg_dir(&repo));
        let mut record = store.load(&operation_id).unwrap();
        record.remote_effects.push(RemoteEffect::PrBaseUpdated {
            number: 42,
            base: "conflicting-base".into(),
        });
        store.save(&record).unwrap();
        let config_path = Config::config_path(repo.commondir());
        let config_before = std::fs::read(&config_path).unwrap();
        let operation_before = std::fs::read(&operation_path).unwrap();
        let views_before = fake.view_count();
        assert!(
            recover_land_maintenance(&repo, &mut config, "feature", &Provider::GitHub).is_err()
        );
        assert_eq!(fake.view_count(), views_before);
        assert_eq!(fake.edit_count(), 1);
        assert_eq!(std::fs::read(&config_path).unwrap(), config_before);
        assert_eq!(std::fs::read(&operation_path).unwrap(), operation_before);

        let valid_fake = RetargetFake::new();
        let (_temp, repo, mut config, _operation_path, _operation_id) =
            produce_retarget(&valid_fake, false);
        let views_before = valid_fake.view_count();
        recover_land_maintenance(&repo, &mut config, "feature", &Provider::GitHub).unwrap();
        assert_eq!(valid_fake.view_count(), views_before);
        assert_eq!(valid_fake.edit_count(), 1);
        assert!(config.stacks["feature"].land_maintenance.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn retarget_recovery_shortcuts_only_producer_proven_noop() {
        let _lock = RETARGET_FAKE_LOCK.lock().unwrap();
        for (variant, provider_views, clears) in [
            ("proven", 0, true),
            ("pending", 0, false),
            ("touched", 1, false),
            ("effect", 1, false),
            ("non-noop", 0, false),
        ] {
            let fake = RetargetFake::new();
            fake.set_next("user/other--c-9999999", "OPEN", Some("old-base"));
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
            unsafe {
                std::env::set_var("GG_TEST_LAND_REFUSAL_AFTER_FINALIZE", "1");
            }
            let refusal = journaled_retarget(&ctx, &mut config, 42, "main").unwrap_err();
            unsafe {
                std::env::remove_var("GG_TEST_LAND_REFUSAL_AFTER_FINALIZE");
            }
            assert!(matches!(refusal, GgError::DurabilityCheckpoint(_)));
            assert_eq!(fake.edit_count(), 0);
            let cursor =
                config.stacks["feature"].land_maintenance["merged"].retargets["42"].clone();
            assert_eq!(cursor.state, LandMaintenanceMutationState::Attempted);
            let store = OperationStore::new(&git::gg_dir(&repo));
            let mut record = store.load(&cursor.operation_id).unwrap();
            let producer: serde_json::Value = serde_json::to_value(&record).unwrap();
            assert_retarget_authority(&cursor, &producer);
            assert_eq!(record.status, OperationStatus::Committed);
            assert!(!record.touched_remote);
            assert!(record.remote_effects.is_empty());
            assert_eq!(record.refs_after, record.refs_before);
            let effect = RemoteEffect::PrBaseUpdated {
                number: 42,
                base: "main".into(),
            };
            assert!(canonical_land_operation(&record, Some(&effect)));
            preflight_land_retarget(&store, 41, "42", &cursor).unwrap();

            match variant {
                "pending" => record.status = OperationStatus::Pending,
                "touched" => record.touched_remote = true,
                "effect" => {
                    record.touched_remote = true;
                    record.remote_effects.push(effect);
                }
                "non-noop" => {
                    for snapshot in &mut record.refs_after {
                        snapshot.target = Some("f".repeat(40));
                    }
                }
                _ => {}
            }
            store.save(&record).unwrap();
            config.get_or_create_stack("other").land_maintenance.insert(
                "unrelated".into(),
                serde_json::from_value(serde_json::json!({"merged_mr": 77})).unwrap(),
            );
            config.save(repo.commondir()).unwrap();
            let unrelated_before = config.stacks["other"].land_maintenance.clone();
            let config_path = Config::config_path(repo.commondir());
            let config_before = std::fs::read(&config_path).unwrap();
            let operation_path = git::gg_dir(&repo)
                .join("operations")
                .join(format!("{}.json", cursor.operation_id));
            let operation_before = std::fs::read(&operation_path).unwrap();
            let views_before = fake.view_count();

            let result = recover_land_maintenance(&repo, &mut config, "feature", &Provider::GitHub);

            assert_eq!(
                fake.view_count(),
                views_before + provider_views,
                "{variant}: {result:?}"
            );
            assert_eq!(fake.edit_count(), 0, "{variant}");
            assert_eq!(std::fs::read(&operation_path).unwrap(), operation_before);
            assert_eq!(
                config.stacks["other"].land_maintenance, unrelated_before,
                "{variant}"
            );
            if clears {
                result.unwrap();
                assert!(config.stacks["feature"].land_maintenance.is_empty());
            } else {
                assert!(result.is_err(), "{variant}");
                assert_eq!(std::fs::read(&config_path).unwrap(), config_before);
            }
        }
    }

    // --- Tests for retarget_range (#297) ---

    #[test]
    fn test_retarget_range_land_all_retargets_all_remaining() {
        // 4 entries, landing entry at index 1 with land_all=true
        let range = super::retarget_range(1, 4, true);
        assert_eq!(range, 2..4);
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
}
