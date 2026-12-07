//! `gg sync` - Sync stack with remote provider (push branches and create/update PRs/MRs)

mod after_land;

use console::style;
use dialoguer::Confirm;
use git2::Repository;
use indicatif::{ProgressBar, ProgressDrawTarget, ProgressStyle};
use std::collections::HashSet;
use std::time::Duration;

use crate::config::{
    Config, GithubStacksIntegration, PendingRemoteBranchDeletion, RemoteBranchDeletionState,
    ReplacedReview, ReplacementFollowup, ReplacementFollowupPhase, ReviewCreationIntent,
};
use crate::error::{GgError, Result};
use crate::git::{self, get_commit_description, strip_gg_id_from_message};
use crate::github_stacks::{
    reconcile_with_gh_before_mutation, GithubStackAction, GithubStackReason, GithubStackSyncResult,
};
use crate::journal::RemoteChange;
use crate::managed_body;
use crate::operations::{self, OperationGuard, OperationKind, RemoteEffect, SnapshotScope};
use crate::output::{
    print_json, StreamingJson, SyncEntryResultJson, SyncMetadataJson, SyncResponse, SyncResultJson,
    SyncStreamingEvent, SyncStreamingResponse, OUTPUT_VERSION,
};
use crate::provider::{PrCreationResult, Provider};
use crate::provider_error::is_not_applied;
#[cfg(test)]
use crate::recovery::replacement_closing_comment;
use crate::recovery::{self, MarkerKind};
use crate::review_creation::{CloseKind, CommentKind, CreateKind, CreateRequest, Mode};
use crate::stack::{resolve_target, Stack};
use crate::stack_nav;
use crate::template::{self, TemplateContext};

/// Per-entry state captured during the main sync loop that the nav-comment
/// reconcile pass needs. Populated only for entries whose PR exists.
struct NavEntrySnapshot {
    pr_number: u64,
    pr_state: stack_nav::PrEntryState,
    /// Index into `json_entries` so we can attach the nav action result.
    json_index: usize,
}

/// The open segment of the sync invocation's operation record. Each segment
/// is a checkpoint of one record; its remote state lives in the guard.
struct SyncSegment {
    guard: Option<OperationGuard>,
    remote_deletion_incomplete: bool,
}

impl SyncSegment {
    fn new() -> Self {
        Self {
            guard: None,
            remote_deletion_incomplete: false,
        }
    }

    fn ensure_started(&mut self, repo: &Repository, config: &Config) -> Result<()> {
        if self.guard.is_none() {
            self.guard = Some(git::begin_recorded_op(
                repo,
                config,
                OperationKind::Sync,
                std::env::args().skip(1).collect(),
                None,
                SnapshotScope::AllUserBranches,
            )?);
        }
        Ok(())
    }

    fn guard_mut(&mut self) -> &mut OperationGuard {
        self.guard.as_mut().expect("sync segment must be started")
    }

    fn operation_id(&self) -> &str {
        self.guard
            .as_ref()
            .expect("sync segment must be started")
            .id()
    }

    fn mark_remote_before_attempt(&mut self) -> Result<()> {
        self.guard_mut().mark_touched_remote_before_attempt()
    }

    fn record_remote_effect_durable(&mut self, effect: RemoteEffect) -> Result<()> {
        self.guard_mut().record_remote_effect_durable(effect)
    }

    fn finish(&mut self, repo: &Repository, config: &Config) -> Result<()> {
        if self.remote_deletion_incomplete {
            return Err(GgError::DurabilityCheckpoint(
                "cannot finalize sync with an incomplete remote deletion segment".to_string(),
            ));
        }
        match self.guard.take() {
            Some(guard) => guard.finalize_recorded(repo, config),
            None => Ok(()),
        }
    }

    fn finish_remote_deletion(&mut self, repo: &Repository, config: &Config) -> Result<()> {
        self.remote_deletion_incomplete = false;
        let result = self.finish(repo, config);
        if result.is_err() {
            self.remote_deletion_incomplete = true;
        }
        result
    }

    fn finish_result<T>(
        &mut self,
        repo: &Repository,
        config: &Config,
        result: Result<T>,
    ) -> Result<T> {
        if self.remote_deletion_incomplete {
            return match result {
                Err(error @ GgError::RemoteMutationUncertain(_)) => {
                    match self.finish_remote_deletion(repo, config) {
                        Ok(()) => Err(error),
                        Err(finalize_error) => Err(GgError::Other(format!(
                            "{error}; additionally failed to finalize sync operation: {finalize_error}"
                        ))),
                    }
                }
                Err(error) => Err(error),
                Ok(_) => Err(GgError::DurabilityCheckpoint(
                    "cannot complete sync with an incomplete remote deletion segment".to_string(),
                )),
            };
        }
        match (result, self.finish(repo, config)) {
            (Ok(value), Ok(())) => Ok(value),
            (Err(error), Ok(())) | (Ok(_), Err(error)) => Err(error),
            (Err(error), Err(finalize_error)) => Err(GgError::Other(format!(
                "{error}; additionally failed to finalize sync operation: {finalize_error}"
            ))),
        }
    }

    fn finish_error(&mut self, repo: &Repository, config: &Config, error: GgError) -> GgError {
        self.finish_result::<()>(repo, config, Err(error))
            .expect_err("finishing an error result cannot succeed")
    }

    fn finish_emit(
        &mut self,
        repo: &Repository,
        config: &Config,
        result: std::io::Result<()>,
        message: &str,
    ) -> Result<()> {
        self.finish_on_error(
            repo,
            config,
            result.map_err(|_| GgError::Other(message.to_string())),
        )
    }

    fn finish_on_error<T, E>(
        &mut self,
        repo: &Repository,
        config: &Config,
        result: std::result::Result<T, E>,
    ) -> Result<T>
    where
        E: Into<GgError>,
    {
        match result {
            Ok(value) => Ok(value),
            Err(error) => {
                let error = error.into();
                if matches!(error, GgError::RebaseConflict) || git::is_rebase_in_progress(repo) {
                    let guard = self.guard.as_ref().expect(
                        "an interrupted sync rebase must belong to the active sync operation",
                    );
                    if let Err(marker_error) =
                        operations::remember_interrupted_rebase_operation(repo, guard.id())
                    {
                        return Err(GgError::Other(format!(
                            "{error}; additionally failed to remember interrupted sync operation {}: {marker_error}",
                            guard.id()
                        )));
                    }
                    Err(error)
                } else {
                    self.finish_result(repo, config, Err(error))
                }
            }
        }
    }

    /// Finish the segment with `error` (see [`SyncSegment::finish_on_error`])
    /// and return it.
    fn stop(&mut self, repo: &Repository, config: &Config, error: GgError) -> GgError {
        self.finish_on_error::<(), _>(repo, config, Err(error))
            .expect_err("finishing an error result cannot succeed")
    }
}

/// Saves the config for a review change run through the executor the way its
/// transactional updates did: a save that fails before replacing
/// `config.json` puts memory back to what was last saved, and one whose
/// directory sync fails keeps the replaced state.
struct ReviewSave<'a> {
    git_dir: &'a std::path::Path,
    saved: Config,
    /// The error of the last save, when it failed.
    failure: Option<String>,
}

impl<'a> ReviewSave<'a> {
    fn new(git_dir: &'a std::path::Path, config: &Config) -> Self {
        Self {
            git_dir,
            saved: config.clone(),
            failure: None,
        }
    }

    fn save(&mut self, config: &mut Config) -> Result<()> {
        use crate::config::ConfigSaveOutcome;
        let result = match config.save_with_outcome(self.git_dir) {
            Ok(ConfigSaveOutcome::Durable) => Ok(()),
            Ok(ConfigSaveOutcome::ReplacedButDirectorySyncFailed(error)) => {
                Err(GgError::DurabilityCheckpoint(format!(
                    "config.json was replaced, but its directory could not be synced: {error}"
                )))
            }
            Err(error) => {
                *config = self.saved.clone();
                Err(error)
            }
        };
        self.saved = config.clone();
        self.failure = result.as_ref().err().map(ToString::to_string);
        result
    }
}

/// How far a review change got through the executor, so each failure is
/// handled where the code before the executor handled it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReviewStage {
    /// Nothing written yet: the precheck.
    Precheck,
    /// Persisting the operation barrier.
    Barrier,
    /// The barrier is durable; saving the journal entry as attempted.
    Marker,
    /// The entry is saved as attempted; the request was or is being sent.
    Sent,
    /// The request applied; recording its effect in the operation record.
    Effect,
    /// The effect is recorded; saving the settled entry.
    Settle,
}

/// How a review creation failed.
enum CreateFailure {
    /// The create itself failed. The caller reports it (`pr_create_error`
    /// and its human line).
    Create(GgError),
    /// Anything else stopped sync; returned as is.
    Stopped(GgError),
}

/// Create the review for `gg_id` through the journal executor.
///
/// Write order: the operation barrier and the `sync:create=<gg_id>` tag, the
/// `review_creation` entry saved attempted, then the create. A created review
/// is recorded (`PrCreated`) before the entry is swapped for the mapping (and
/// a replacement's follow-up at `comment`/planned) in one save. A refusal
/// clears the entry; any other failure keeps it for the next `gg sync`.
#[allow(clippy::too_many_arguments)]
fn create_review(
    repo: &Repository,
    provider: &Provider,
    config: &mut Config,
    stack_name: &str,
    gg_id: &str,
    source_branch: &str,
    target_branch: &str,
    head_sha: git2::Oid,
    replaces: Option<ReplacedReview>,
    request: CreateRequest,
    in_flight: &mut Option<SyncEntryResultJson>,
    segment: &mut SyncSegment,
) -> std::result::Result<PrCreationResult, CreateFailure> {
    use crate::executor::{self, ExecCheckpoint};
    use std::cell::Cell;

    segment
        .ensure_started(repo, config)
        .map_err(CreateFailure::Stopped)?;
    let mut saver = ReviewSave::new(repo.commondir(), config);
    let intent = ReviewCreationIntent {
        source_branch: source_branch.to_string(),
        target_branch: target_branch.to_string(),
        origin_operation_id: segment.operation_id().to_string(),
        replaces,
        head_sha: Some(head_sha.to_string()),
    };
    let change = RemoteChange::from((stack_name, gg_id, &intent));
    // The entry's stack is saved with it, as the intent's own save did.
    config.get_or_create_stack(stack_name);
    let kind = CreateKind::new(repo, provider, Mode::Execute, intent, Some(request));
    let stage = Cell::new(ReviewStage::Precheck);
    let result = {
        let mut save = |config: &mut Config| {
            let saved = saver.save(config);
            if saved.is_ok() && stage.get() == ReviewStage::Marker {
                stage.set(ReviewStage::Sent);
            }
            saved
        };
        let mut checkpoint = |event: ExecCheckpoint, _: &mut Config| -> Result<()> {
            match event {
                ExecCheckpoint::Barrier => {
                    stage.set(ReviewStage::Barrier);
                    segment.mark_remote_before_attempt()?;
                    segment
                        .guard_mut()
                        .tag_open_segment(recovery::creation_identity(gg_id))?;
                    stage.set(ReviewStage::Marker);
                }
                ExecCheckpoint::Effect(effect) => {
                    stage.set(ReviewStage::Effect);
                    segment.record_remote_effect_durable(effect.clone())?;
                    stage.set(ReviewStage::Settle);
                }
                // The segment is finished by the caller, as before.
                ExecCheckpoint::NotApplied | ExecCheckpoint::Complete => {}
            }
            Ok(())
        };
        executor::execute(config, change, &kind, &mut save, &mut checkpoint)
    };
    if let Some(created) = kind.created() {
        record_review(in_flight, &created);
    }
    if let Some(error) = kind.take_failure() {
        let error = if is_not_applied(&error) {
            // Refused: nothing was created and the entry is cleared.
            match saver.failure.take() {
                Some(clear_error) => GgError::DurabilityCheckpoint(format!(
                    "{error}; additionally failed to clear its review-creation intent: {clear_error}"
                )),
                None => error,
            }
        } else {
            // The kept entry means the create may have reached the forge:
            // say how that gets settled.
            const SETTLES: &str = "The review may have been created anyway: the next `gg sync` settles it (run `gg reconcile --dry-run` to inspect)";
            match error {
                error @ GgError::DurabilityCheckpoint(_) => error,
                GgError::RemoteMutationUncertain(message) => {
                    GgError::RemoteMutationUncertain(format!("{message}. {SETTLES}"))
                }
                error => GgError::RemoteMutationUncertain(format!("{error}. {SETTLES}")),
            }
        };
        return Err(CreateFailure::Create(
            segment.finish_error(repo, config, error),
        ));
    }
    match result {
        // The create applied but was not settled into the config: its entry
        // is kept attempted for the next `gg sync`, so do not report success.
        Ok(_) => match kind.take_unsettled() {
            Some(reason) => Err(CreateFailure::Stopped(segment.stop(
                repo,
                config,
                GgError::RemoteMutationUncertain(reason),
            ))),
            None => kind.created().ok_or_else(|| {
                CreateFailure::Stopped(GgError::Other(format!(
                    "the review creation for {gg_id} settled without a review"
                )))
            }),
        },
        Err(error) => Err(CreateFailure::Stopped(segment.stop(repo, config, error))),
    }
}

/// The step a replaced-review follow-up ran.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FollowupStep {
    Comment,
    Close,
}

/// Send the closing comment on the review `gg_id` replaced, through the
/// journal executor, in its own operation segment.
///
/// The old review is re-read first and must still be open at its recorded
/// source and target. Applied, the follow-up moves on to its close in the
/// same save; refused, it is back at `comment`/planned (R10); any other
/// failure leaves it attempted for the next `gg sync`.
///
/// `Err` stops sync before anything about the comment is reported; `Ok`
/// carries the comment's outcome, with its segment finished.
fn comment_on_replaced_review(
    repo: &Repository,
    provider: &Provider,
    config: &mut Config,
    change: &RemoteChange,
    gg_id: &str,
    segment: &mut SyncSegment,
) -> Result<Result<()>> {
    use crate::executor::{self, ExecCheckpoint, ExecOutcome};
    use std::cell::Cell;

    let kind = CommentKind::new(provider, Mode::Execute, change)?;
    let mut saver = ReviewSave::new(repo.commondir(), config);
    let stage = Cell::new(ReviewStage::Precheck);
    let result = {
        let mut save = |config: &mut Config| {
            let marker = stage.get() == ReviewStage::Marker;
            saver.save(config).map_err(|error| {
                GgError::DurabilityCheckpoint(if marker {
                    format!("failed to persist replacement comment attempt for {gg_id}: {error}")
                } else {
                    format!("failed to persist completed replacement comment for {gg_id}: {error}")
                })
            })?;
            if marker {
                stage.set(ReviewStage::Sent);
            }
            Ok(())
        };
        let mut checkpoint = |event: ExecCheckpoint, config: &mut Config| -> Result<()> {
            if let ExecCheckpoint::Barrier = event {
                stage.set(ReviewStage::Barrier);
                segment.ensure_started(repo, config)?;
                segment.mark_remote_before_attempt()?;
                stage.set(ReviewStage::Marker);
            }
            Ok(())
        };
        executor::execute(config, change.clone(), &kind, &mut save, &mut checkpoint)
    };
    if let Some(error) = kind.take_failure() {
        // The comment's own error, as it always was, whatever the executor
        // made of it.
        return Ok(segment.finish_result(repo, config, Err(error)));
    }
    match result {
        Ok(ExecOutcome::Applied) => Ok(segment.finish_result(repo, config, Ok(()))),
        Ok(ExecOutcome::Blocked(refusal)) => {
            Err(segment.stop(repo, config, GgError::Other(refusal)))
        }
        Ok(outcome) => Err(GgError::Other(format!(
            "the closing comment for {gg_id} ended unexpectedly: {outcome:?}"
        ))),
        Err(error) => match stage.get() {
            ReviewStage::Precheck => Err(segment.stop(repo, config, error)),
            ReviewStage::Barrier => Err(error),
            _ => Ok(segment.finish_result(repo, config, Err(error))),
        },
    }
}

/// Close the review `gg_id` replaced, through the journal executor, in its
/// own operation segment, and clear the follow-up once the close effect is
/// durable.
///
/// The old review is re-read first and must still be open at its recorded
/// source and target. A refused close is back at `close`/planned (R10); any
/// other failure leaves it attempted for the next `gg sync`.
///
/// `Err` stops sync before anything about the close is reported; `Ok`
/// carries the close's outcome, with its segment finished.
fn close_replaced_review(
    repo: &Repository,
    provider: &Provider,
    config: &mut Config,
    change: &RemoteChange,
    gg_id: &str,
    segment: &mut SyncSegment,
) -> Result<Result<()>> {
    use crate::executor::{self, ExecCheckpoint, ExecOutcome};
    use std::cell::Cell;

    let kind = CloseKind::new(provider, Mode::Execute, change)?;
    let mut saver = ReviewSave::new(repo.commondir(), config);
    let stage = Cell::new(ReviewStage::Precheck);
    let result = {
        let mut save = |config: &mut Config| {
            let marker = stage.get() == ReviewStage::Marker;
            saver.save(config).map_err(|error| {
                GgError::DurabilityCheckpoint(if marker {
                    format!("failed to persist replacement close attempt for {gg_id}: {error}")
                } else {
                    format!("failed to clear completed replacement follow-up for {gg_id}: {error}")
                })
            })?;
            if marker {
                stage.set(ReviewStage::Sent);
            }
            Ok(())
        };
        let mut checkpoint = |event: ExecCheckpoint, config: &mut Config| -> Result<()> {
            match event {
                ExecCheckpoint::Barrier => {
                    stage.set(ReviewStage::Barrier);
                    segment.ensure_started(repo, config)?;
                    segment.mark_remote_before_attempt()?;
                    stage.set(ReviewStage::Marker);
                }
                ExecCheckpoint::Effect(effect) => {
                    stage.set(ReviewStage::Effect);
                    segment.record_remote_effect_durable(effect.clone())?;
                    stage.set(ReviewStage::Settle);
                }
                ExecCheckpoint::NotApplied | ExecCheckpoint::Complete => {}
            }
            Ok(())
        };
        executor::execute(config, change.clone(), &kind, &mut save, &mut checkpoint)
    };
    if let Some(error) = kind.take_failure() {
        // The close's own error, as it always was, whatever the executor made
        // of it.
        return Ok(Err(segment.finish_error(repo, config, error)));
    }
    match result {
        Ok(ExecOutcome::Applied) => {
            segment.finish(repo, config)?;
            Ok(Ok(()))
        }
        Ok(ExecOutcome::Blocked(refusal)) => {
            Err(segment.stop(repo, config, GgError::Other(refusal)))
        }
        Ok(outcome) => Err(GgError::Other(format!(
            "the close of the review {gg_id} replaced ended unexpectedly: {outcome:?}"
        ))),
        Err(error) => match stage.get() {
            ReviewStage::Precheck | ReviewStage::Sent | ReviewStage::Settle => {
                Err(segment.stop(repo, config, error))
            }
            // The close was not sent: the attempt was saved before the
            // barrier until the executor; keep the segment free of it.
            ReviewStage::Marker => {
                let error = match segment.guard_mut().clear_touched_remote_before_attempt() {
                    Ok(()) => error,
                    Err(clear_error) => GgError::DurabilityCheckpoint(format!(
                        "{error}; additionally failed to clear the operation's remote uncertainty barrier: {clear_error}"
                    )),
                };
                Err(segment.stop(repo, config, error))
            }
            // The close applied but its effect is not durable: the segment
            // stays pending and the attempted entry is settled by the next
            // `gg sync`.
            ReviewStage::Barrier | ReviewStage::Effect => Err(error),
        },
    }
}

/// Run the follow-up on the review `gg_id` replaced: its current step (the
/// closing comment, then the close) until the entry is gone or an error stops
/// sync. `report` sees each step's outcome and returns the error that stops
/// sync; it must not swallow one.
///
/// An attempted entry is not sent again: the startup resolver settles it
/// from the forge first.
fn drive_replacement_followup(
    repo: &Repository,
    provider: &Provider,
    config: &mut Config,
    stack_name: &str,
    gg_id: &str,
    segment: &mut SyncSegment,
    report: &mut dyn FnMut(FollowupStep, Result<()>) -> Result<()>,
) -> Result<()> {
    let id = crate::review_creation::followup_id(stack_name, gg_id);
    while let Some(change) = config
        .pending_remote_changes
        .iter()
        .find(|change| change.id == id)
        .cloned()
    {
        let unresolved = || {
            GgError::RemoteMutationUncertain(format!(
                "the follow-up on replaced review {} is still unresolved. Run `gg reconcile --dry-run` to inspect it.",
                change.review.unwrap_or_default()
            ))
        };
        if change.state == crate::journal::ChangeState::Attempted {
            return Err(unresolved());
        }
        let step = match ReplacementFollowup::try_from(&change)?.phase {
            ReplacementFollowupPhase::CommentPending => FollowupStep::Comment,
            ReplacementFollowupPhase::ClosePending => FollowupStep::Close,
            ReplacementFollowupPhase::CommentAttempted
            | ReplacementFollowupPhase::CloseAttempted => return Err(unresolved()),
        };
        let outcome = match step {
            FollowupStep::Comment => {
                comment_on_replaced_review(repo, provider, config, &change, gg_id, segment)?
            }
            FollowupStep::Close => {
                close_replaced_review(repo, provider, config, &change, gg_id, segment)?
            }
        };
        let failed = outcome.is_err();
        report(step, outcome)?;
        if failed {
            return Err(GgError::Other(format!(
                "the follow-up on the review {gg_id} replaced stopped"
            )));
        }
    }
    Ok(())
}

/// Do the comment and close still owed to replaced reviews.
///
/// The startup resolver has already settled every attempted step from
/// provider state and checked each old review is still open at its recorded
/// source and target, so only planned steps remain.
fn finish_replacement_followups(
    repo: &Repository,
    provider: &Provider,
    config: &mut Config,
    stack_name: &str,
    segment: &mut SyncSegment,
) -> Result<Vec<String>> {
    // Sorted by GG-ID.
    let followups = config.replacement_followups_of(stack_name);

    let mut completed = Vec::new();
    for (gg_id, followup) in followups {
        drive_replacement_followup(
            repo,
            provider,
            config,
            stack_name,
            &gg_id,
            segment,
            &mut |_, outcome| outcome,
        )?;
        completed.push(followup.old.number);
    }
    Ok(completed
        .into_iter()
        .map(|number| {
            format!(
                "Closed replaced {} {}{number} left open by an earlier sync.",
                provider.pr_label(),
                provider.pr_number_prefix()
            )
        })
        .collect())
}

/// The markers `gg sync` owns and resolves at startup. Land markers belong
/// to `gg land`.
const SYNC_MARKERS: &[MarkerKind] = &[MarkerKind::ReviewCreation, MarkerKind::ReplacementFollowup];

/// Resolve this stack's sync markers and its pending remote deletions from
/// provider and remote state, save the config once, and fail with
/// `gg reconcile` guidance when an outcome stays undetermined.
///
/// Review creations go first, so a follow-up installed by adopting a lost
/// replacement is checked in the same run. Returns the resolutions, for the
/// adoption warnings and the effects whose cited record is missing.
fn resolve_sync_markers(
    repo: &Repository,
    config: &mut Config,
    provider: &Provider,
    stack: &Stack,
) -> Result<Vec<recovery::Resolved>> {
    let before = serde_json::to_vec(&*config)?;
    let mut resolved = Vec::new();
    for kind in SYNC_MARKERS {
        resolved.extend(recovery::resolve_kinds_detailed(
            repo,
            config,
            provider,
            &stack.name,
            &[*kind],
        )?);
    }
    let mut outcomes = resolved
        .iter()
        .map(|resolved| (resolved.marker.clone(), resolved.resolution.clone()))
        .collect::<Vec<_>>();
    // Land intents are `gg clean`'s: sync neither runs nor settles them.
    let land_branches = config
        .remote_deletions()
        .into_iter()
        .filter(|intent| intent.is_land())
        .map(|intent| intent.branch)
        .collect::<HashSet<_>>();
    outcomes.extend(recovery::resolve_remote_deletions(repo, config, |branch| {
        owns_entry_branch(&stack.username, &stack.name, branch) && !land_branches.contains(branch)
    }));
    if serde_json::to_vec(&*config)? != before {
        config.save(repo.commondir()).map_err(|error| {
            GgError::DurabilityCheckpoint(format!(
                "failed to save the resolved sync markers: {error}"
            ))
        })?;
    }
    let undetermined = recovery::undetermined(&outcomes);
    if undetermined.is_empty() {
        Ok(resolved)
    } else {
        Err(recovery::undetermined_error(&stack.name, &undetermined))
    }
}

/// A warning for each adopted review whose forge head differs from the local
/// entry commit. The next push brings the review up to date; it is reported,
/// not fatal.
fn adoption_warnings(
    provider: &Provider,
    stack: &Stack,
    resolved: &[recovery::Resolved],
) -> Vec<String> {
    resolved
        .iter()
        .filter_map(|resolved| {
            let review = resolved.adopted.as_ref()?;
            let forge_head = review.head_sha.as_deref()?;
            let entry = stack
                .entries
                .iter()
                .find(|entry| entry.gg_id.as_deref() == Some(resolved.marker.key.as_str()))?;
            let local = entry.oid.to_string();
            (local != forge_head).then(|| {
                format!(
                    "Adopted {} {}{} for {}: its head {} differs from the local entry {}.",
                    provider.pr_label(),
                    provider.pr_number_prefix(),
                    review.number,
                    resolved.marker.key,
                    &forge_head[..forge_head.len().min(7)],
                    &local[..7]
                )
            })
        })
        .collect()
}

fn preserve_error_on_emit(
    emit_result: std::io::Result<()>,
    error: GgError,
    output_error: &str,
) -> GgError {
    match emit_result {
        Ok(()) => error,
        Err(_) => GgError::Other(format!("{error}; additionally {output_error}")),
    }
}

fn github_stack_preflight_skip(
    mode: GithubStacksIntegration,
    until: Option<&str>,
    active_pr_numbers: &[u64],
    has_unresolved_active_pr: bool,
) -> Option<GithubStackSyncResult> {
    let reason = if mode == GithubStacksIntegration::Off {
        GithubStackReason::Disabled
    } else if until.is_some() {
        GithubStackReason::PartialSync
    } else if has_unresolved_active_pr {
        GithubStackReason::UnresolvedPrs
    } else if active_pr_numbers.len() < 2 {
        GithubStackReason::InsufficientPrs
    } else {
        return None;
    };

    Some(GithubStackSyncResult::skipped(
        mode,
        reason,
        active_pr_numbers.to_vec(),
    ))
}

fn sync_progress_bar(len: u64, draw_target: ProgressDrawTarget) -> ProgressBar {
    let progress_bar = ProgressBar::with_draw_target(Some(len), draw_target);
    progress_bar.set_style(
        ProgressStyle::default_bar()
            .template("{spinner:.green} [{bar:40.cyan/blue}] {pos}/{len} {msg}")
            .unwrap()
            .progress_chars("=>-"),
    );
    progress_bar.enable_steady_tick(Duration::from_millis(100));
    progress_bar
}

fn suspend_sync_progress<R>(progress_bar: &ProgressBar, action: impl FnOnce() -> R) -> R {
    progress_bar.suspend(action)
}

/// Apply the configured threshold and prompt to ordinary behind-base stacks.
fn maybe_rebase_if_base_is_behind(
    repo: &Repository,
    config: &Config,
    base_branch: &str,
    json: bool,
    jsonl: bool,
    rebase: impl FnOnce() -> Result<()>,
) -> Result<bool> {
    let threshold = config.get_sync_behind_threshold();
    if threshold == 0 {
        return Ok(false);
    }

    // Use merge-base to find how many commits on origin/<base_branch> are not
    // reachable from HEAD. This correctly detects when a branch needs rebasing
    // regardless of what local <base_branch> looks like.
    let behind =
        match git::count_branch_behind_upstream(repo, "HEAD", &format!("origin/{}", base_branch)) {
            Ok(count) => count,
            Err(_) => return Ok(false),
        };

    if behind < threshold {
        return Ok(false);
    }

    let prs_label = Provider::detect(repo)
        .ok()
        .map(|provider| format!("{}s", provider.pr_label()))
        .unwrap_or_else(|| "PRs/MRs".to_string());

    if config.get_sync_auto_rebase() {
        if !json && !jsonl {
            println!(
                "{} Your stack is {} commits behind origin/{}. {} may show unrelated changes. Auto-rebasing...",
                style("⚠").yellow().bold(),
                behind,
                base_branch,
                prs_label
            );
        }
        // Internal auto-rebase during sync: the user hasn't been asked to
        // --force, so respect the immutability guard rather than silently
        // bypassing it.
        match rebase() {
            Ok(()) => return Ok(true),
            Err(GgError::ImmutableTargets(msg)) => {
                return Err(GgError::ImmutableTargetsDuringSync(msg));
            }
            Err(e) => return Err(e),
        }
    }

    if !json && !jsonl {
        println!(
            "{} Your stack is {} commits behind origin/{}. {} may show unrelated changes. Run 'gg rebase' first to update.",
            style("⚠").yellow().bold(),
            behind,
            base_branch,
            prs_label
        );
    }

    if json || jsonl {
        return Ok(false);
    }

    let should_rebase = Confirm::new()
        .with_prompt("Rebase before syncing?")
        .default(true)
        .interact()
        .unwrap_or(true);

    if should_rebase {
        match rebase() {
            Ok(()) => return Ok(true),
            Err(GgError::ImmutableTargets(msg)) => {
                return Err(GgError::ImmutableTargetsDuringSync(msg));
            }
            Err(e) => return Err(e),
        }
    }

    Ok(false)
}

/// Format and display a push error with helpful context
fn format_push_error(error: &GgError, branch_name: &str) {
    match error {
        GgError::PushFailed {
            branch,
            hook_error,
            git_error,
        } => {
            println!();
            println!(
                "{} Push failed for {}",
                style("✗").red().bold(),
                style(branch).cyan()
            );
            println!();

            // Display hook error if present
            if let Some(hook_msg) = hook_error {
                println!("{}", style("Pre-push hook failed:").yellow().bold());

                // Indent the hook error output
                for line in hook_msg.lines() {
                    println!("  {}", line);
                }
                println!();

                println!("{}", style("Suggestion:").cyan().bold());
                println!("  Fix the issue, then retry {}", style("`gg sync`").green());
            }

            // Display git error if present (and different from hook error)
            if let Some(git_msg) = git_error {
                if hook_error.is_none() {
                    // No hook error, so this is the main issue
                    println!("{}", style("Git error:").red().bold());
                    for line in git_msg.lines() {
                        println!("  {}", line);
                    }
                    println!();
                }
            }

            // If no specific errors were captured, show generic message
            if hook_error.is_none() && git_error.is_none() {
                println!("  The push command failed without a clear error message.");
                println!("  This might be due to network issues or server-side hooks.");
                println!();
            }
        }
        _ => {
            // For other error types, show the error as-is
            println!();
            println!(
                "{} Push failed for {}: {}",
                style("✗").red().bold(),
                style(branch_name).cyan(),
                error
            );
            println!();
        }
    }
}

/// Compute the target branch for entry at position `i` in a sync loop.
///
/// Walks backwards through `entry_is_closed` to find the nearest predecessor
/// that is not merged/closed. If all predecessors are merged, returns `base`.
/// This ensures downstream MRs are retargeted away from merged intermediate
/// branches (fixes GitLab stacked MR retargeting — see #297).
fn compute_target_branch(
    i: usize,
    base: &str,
    entries: &[crate::stack::StackEntry],
    entry_is_closed: &[bool],
    stack: &Stack,
) -> String {
    if i == 0 {
        return base.to_string();
    }
    for j in (0..i).rev() {
        if !entry_is_closed[j] {
            return stack.entry_branch_name(&entries[j]).unwrap();
        }
    }
    base.to_string()
}

#[derive(Debug)]
pub(crate) enum RemoteDeletionCheckpoint {
    BeforeAttempt {
        remote: String,
        branch: String,
        prior_oid: String,
    },
    Effect(RemoteEffect),
    DeferredBeforeMutation,
    Complete,
    /// Clean-only boundary for a durable local mutation that has its own
    /// success output and must be finalized before that output.
    LocalMutationComplete,
    /// Clean-only boundary after the local-mutation success output has been
    /// emitted and later local cleanup is about to begin.
    AfterLocalMutationOutput,
}

pub(crate) fn remote_deletion_deferral(
    provider: Option<&Provider>,
    branch: &str,
) -> Option<String> {
    remote_deletion_deferral_for(provider, branch, false)
}

/// Like `remote_deletion_deferral`; `land_intent` selects the open-review
/// message for a branch with a queued land intent (retry with `gg clean`).
pub(crate) fn remote_deletion_deferral_for(
    provider: Option<&Provider>,
    branch: &str,
    land_intent: bool,
) -> Option<String> {
    let provider = match provider {
        Some(provider) => provider,
        None => {
            return Some(format!(
                "Kept remote branch '{branch}': could not check for open reviews targeting it (no provider detected)."
            ));
        }
    };
    match provider.list_prs_targeting_branch(branch) {
        Ok(numbers) if numbers.is_empty() => None,
        Ok(numbers) if land_intent => {
            Some(land_intent_deferral_message(provider, branch, &numbers))
        }
        Ok(numbers) => {
            let numbers = numbers
                .iter()
                .map(|n| format!("{}{n}", provider.pr_number_prefix()))
                .collect::<Vec<_>>()
                .join(", ");
            Some(format!(
                "Kept remote branch '{}': open {} {} still targets it. Retarget them (a full `gg sync` does), then sync again.",
                branch,
                provider.pr_label(),
                numbers
            ))
        }
        Err(error) => Some(format!(
            "Kept remote branch '{branch}': could not check for open reviews targeting it ({error})."
        )),
    }
}

/// Outcome of executing one remote deletion intent.
#[derive(Debug)]
pub(crate) enum IntentOutcome {
    /// The branch was deleted at the recorded OID and the intent retired.
    Deleted,
    /// The branch was already gone; the intent was retired.
    AlreadyAbsent,
    /// An open review still targets the branch (or that could not be checked).
    /// The intent stays `pending`.
    Deferred(String),
    /// The branch moved away from the recorded OID; nothing was deleted.
    Moved {
        expected: git2::Oid,
        live: git2::Oid,
    },
    /// An earlier attempt's outcome is unknown (`deleting`); not retried here.
    Uncertain,
}

/// Deferral message for a land intent whose branch open reviews still target.
pub(crate) fn land_intent_deferral_message(
    provider: &Provider,
    branch: &str,
    numbers: &[u64],
) -> String {
    let numbers = numbers
        .iter()
        .map(|n| format!("{}{n}", provider.pr_number_prefix()))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "Kept remote branch '{}': open {} {} still targets it. Retarget or close it, then run `gg clean` again; or keep the branch with `gg reconcile --discard-pending`.",
        branch,
        provider.pr_label(),
        numbers
    )
}

/// Deferral check for one intent: land intents name `gg clean` as the retry
/// path; drop intents keep `remote_deletion_deferral`'s message.
pub(crate) fn intent_deletion_deferral(
    provider: Option<&Provider>,
    intent: &PendingRemoteBranchDeletion,
) -> Option<String> {
    if !intent.is_land() {
        return remote_deletion_deferral(provider, &intent.branch);
    }
    let branch = &intent.branch;
    let Some(provider) = provider else {
        // Fail closed exactly as for drop intents.
        return remote_deletion_deferral(None, branch);
    };
    match provider.list_prs_targeting_branch(branch) {
        Ok(numbers) if numbers.is_empty() => None,
        Ok(numbers) => Some(land_intent_deferral_message(provider, branch, &numbers)),
        Err(error) => Some(format!(
            "Kept remote branch '{branch}': could not check for open reviews targeting it ({error})."
        )),
    }
}

/// Which save the executor is making, for today's error wording.
#[derive(Clone, Copy, PartialEq, Eq)]
enum DeletionSave {
    /// Before the barrier: the branch was already gone.
    AlreadyAbsent,
    /// The first save after the barrier: the attempt marker.
    Marker,
    /// After the marker: the attempt settled without an effect.
    Settle,
    /// After the effect was recorded: the deletion completed.
    Completed,
}

/// Execute one remote deletion intent through the executor: leased delete at
/// `expected_oid`, unless the branch is gone or moved, or an open review
/// targets it (checked before and again after the attempt is persisted).
/// A delete the remote refused at its lease returns that error with the
/// intent back to `pending`; a lost response is settled from the remote ref,
/// and only a genuinely unknown outcome is `RemoteMutationUncertain` (the
/// intent stays `deleting`).
pub(crate) fn execute_remote_deletion_intent(
    repo: &Repository,
    provider: Option<&Provider>,
    intent: &PendingRemoteBranchDeletion,
    config: &mut Config,
    checkpoint: &mut impl FnMut(RemoteDeletionCheckpoint, &mut Config) -> Result<()>,
) -> Result<IntentOutcome> {
    use crate::executor::{self, ExecCheckpoint, ExecOutcome};
    use std::cell::Cell;

    // The caller resolved this stack's deletions first; an attempt whose
    // outcome is still unknown is never retried here.
    if intent.state == RemoteBranchDeletionState::Deleting {
        return Ok(IntentOutcome::Uncertain);
    }
    let branch = intent.branch.clone();
    // The kind observes only after its own attempt, so it sees the intent as
    // attempted: a branch found at another OID then is not proof of absence.
    let kind = crate::remote_deletion::DeletionKind::new(
        repo,
        provider,
        PendingRemoteBranchDeletion {
            state: RemoteBranchDeletionState::Deleting,
            ..intent.clone()
        },
    );
    let phase = Cell::new(DeletionSave::AlreadyAbsent);
    let marker_failed = Cell::new(false);
    let mut save = |config: &mut Config| {
        let current = phase.get();
        if current == DeletionSave::Marker {
            phase.set(DeletionSave::Settle);
        }
        config.save(repo.commondir()).map_err(|error| {
            GgError::DurabilityCheckpoint(match current {
                DeletionSave::AlreadyAbsent => format!(
                    "failed to persist reconciliation of already-absent remote branch '{branch}': {error}"
                ),
                DeletionSave::Marker => {
                    marker_failed.set(true);
                    format!("failed to persist remote deletion marker for '{branch}': {error}")
                }
                DeletionSave::Settle if kind.applied.get() => format!(
                    "failed to persist the unapplied remote deletion of '{branch}': {error}"
                ),
                DeletionSave::Settle => format!(
                    "failed to restore deferred remote deletion state for '{branch}': {error}"
                ),
                DeletionSave::Completed => format!(
                    "failed to persist completed remote deletion for '{branch}': {error}"
                ),
            })
        })
    };
    let mut on_checkpoint = |event: ExecCheckpoint, config: &mut Config| match event {
        ExecCheckpoint::Barrier => {
            checkpoint(
                RemoteDeletionCheckpoint::BeforeAttempt {
                    remote: intent.remote.clone(),
                    branch: intent.branch.clone(),
                    prior_oid: intent.expected_oid.clone(),
                },
                config,
            )?;
            phase.set(DeletionSave::Marker);
            Ok(())
        }
        ExecCheckpoint::Effect(effect) => {
            checkpoint(RemoteDeletionCheckpoint::Effect(effect.clone()), config)?;
            phase.set(DeletionSave::Completed);
            Ok(())
        }
        ExecCheckpoint::NotApplied => {
            checkpoint(RemoteDeletionCheckpoint::DeferredBeforeMutation, config)
        }
        ExecCheckpoint::Complete => checkpoint(RemoteDeletionCheckpoint::Complete, config),
    };
    let result = executor::execute(
        config,
        crate::journal::RemoteChange::from(intent),
        &kind,
        &mut save,
        &mut on_checkpoint,
    );
    let outcome = match result {
        Ok(outcome) => outcome,
        // The attempt marker was not saved: nothing was requested and the
        // intent is still `pending` on disk. Match memory to it and clear the
        // barrier as a proven no-op.
        Err(marker_error) if marker_failed.get() => {
            config.set_remote_deletion_state(
                &intent.remote,
                &intent.branch,
                RemoteBranchDeletionState::Pending,
            );
            return match checkpoint(RemoteDeletionCheckpoint::DeferredBeforeMutation, config) {
                Ok(()) => Err(marker_error),
                Err(clear_error) => Err(GgError::DurabilityCheckpoint(format!(
                    "{marker_error}; additionally failed to clear the operation's remote uncertainty barrier: {clear_error}"
                ))),
            };
        }
        Err(error) => return Err(error),
    };
    Ok(match outcome {
        ExecOutcome::Applied => IntentOutcome::Deleted,
        ExecOutcome::AlreadyDone => IntentOutcome::AlreadyAbsent,
        ExecOutcome::Deferred(message) => IntentOutcome::Deferred(message),
        ExecOutcome::Blocked(message) => match kind.moved.get() {
            Some((expected, live)) => IntentOutcome::Moved { expected, live },
            None => IntentOutcome::Deferred(message),
        },
        // Spec §2: an `Absent` observation after a failed push settles as an
        // ordinary failure. The executor has already put the entry back to
        // pending and cleared the barrier.
        ExecOutcome::NotApplied => return Err(deletion_not_applied_error(&intent.branch)),
    })
}

/// The ordinary error for a branch delete whose push failed while the branch
/// stayed at the authorized commit: nothing changed and the entry is queued.
pub(crate) fn deletion_not_applied_error(branch: &str) -> GgError {
    GgError::Other(format!(
        "Remote deletion of '{branch}' did not apply: the push failed and the branch is still at the authorized commit. It stays queued; rerun to retry."
    ))
}

/// True when `error` is [`deletion_not_applied_error`] for `branch`.
pub(crate) fn is_deletion_not_applied(error: &GgError, branch: &str) -> bool {
    let GgError::Other(expected) = deletion_not_applied_error(branch) else {
        return false;
    };
    matches!(error, GgError::Other(message) if *message == expected)
}

/// Delete remote entry branches authorized by earlier Drops.
///
/// Land intents are left alone: `gg clean` owns them, and a landed entry can
/// still be in the local stack before the rebase.
///
/// Returns one message per branch whose deletion was deferred because an open
/// PR/MR still targets it, or because that could not be verified. Deferred
/// intents stay pending for a later sync or clean.
pub(crate) fn reconcile_pending_remote_entry_deletions(
    repo: &Repository,
    provider: Option<&Provider>,
    username: &str,
    stack_name: &str,
    current_branches: &HashSet<String>,
    config: &mut Config,
    mut checkpoint: impl FnMut(RemoteDeletionCheckpoint, &mut Config) -> Result<()>,
) -> Result<Vec<String>> {
    let before = config.remote_deletions().len();
    config.retain_remote_deletions(|intent| {
        intent.is_land()
            || intent.state != RemoteBranchDeletionState::Pending
            || !current_branches.contains(&intent.branch)
    });
    if config.remote_deletions().len() != before {
        config.save(repo.commondir()).map_err(|error| {
            GgError::DurabilityCheckpoint(format!(
                "failed to persist removal of obsolete remote deletion intents: {error}"
            ))
        })?;
    }

    let intents = config
        .remote_deletions()
        .into_iter()
        .filter(|intent| {
            !intent.is_land() && owns_entry_branch(username, stack_name, &intent.branch)
        })
        .collect::<Vec<_>>();

    let mut deferred = Vec::new();
    for intent in intents {
        match execute_remote_deletion_intent(repo, provider, &intent, config, &mut checkpoint)? {
            IntentOutcome::Deleted | IntentOutcome::AlreadyAbsent => {}
            IntentOutcome::Deferred(message) => deferred.push(message),
            IntentOutcome::Moved { expected, live } => {
                return Err(GgError::Other(format!(
                    "Refusing to delete remote branch '{}': it changed after the local drop (authorized {}, now {}). Keep the branch or drop its current version explicitly.",
                    intent.branch, expected, live
                )));
            }
            IntentOutcome::Uncertain => {
                return Err(GgError::RemoteMutationUncertain(format!(
                    "remote deletion of '{}' has an uncertain prior outcome. Run `gg reconcile --dry-run` to inspect it.",
                    intent.branch
                )));
            }
        }
    }

    Ok(deferred)
}

fn print_prune_deferrals(deferrals: &[String]) {
    for message in deferrals {
        println!("{} {}", style("Warning:").yellow(), message);
    }
}

fn has_pending_remote_entry_deletion(config: &Config, stack: &Stack) -> bool {
    config.remote_deletions().iter().any(|intent| {
        !intent.is_land() && owns_entry_branch(&stack.username, &stack.name, &intent.branch)
    })
}

/// True when `branch` is an entry branch of `username`'s stack `stack_name`.
pub(crate) fn owns_entry_branch(username: &str, stack_name: &str, branch: &str) -> bool {
    matches!(
        git::parse_entry_branch(branch),
        Some((ref user, ref name, ref entry_id))
            if user == username
                && name == stack_name
                && git::normalize_gg_id(entry_id).is_some()
    )
}

/// Prune remote branches of dropped entries, appending deferrals to `warnings`.
#[allow(clippy::too_many_arguments)]
fn prune_stale_remote_entry_branches_for_operation(
    repo: &Repository,
    provider: Option<&Provider>,
    stack: &Stack,
    config: &mut Config,
    segment: &mut SyncSegment,
    warnings: &mut Vec<String>,
) -> Result<()> {
    let opened_deletion_segment = has_pending_remote_entry_deletion(config, stack);
    if opened_deletion_segment {
        segment.finish(repo, config)?;
        segment.ensure_started(repo, config)?;
    }
    let current_branches = stack
        .entries
        .iter()
        .filter_map(|entry| stack.entry_branch_name(entry))
        .collect();
    let result = reconcile_pending_remote_entry_deletions(
        repo,
        provider,
        &stack.username,
        &stack.name,
        &current_branches,
        config,
        |checkpoint, current_config| {
            segment.ensure_started(repo, current_config)?;
            match checkpoint {
                RemoteDeletionCheckpoint::BeforeAttempt { .. } => {
                    segment.mark_remote_before_attempt()?;
                    segment.remote_deletion_incomplete = true;
                    Ok(())
                }
                RemoteDeletionCheckpoint::Effect(effect) => {
                    segment.record_remote_effect_durable(effect)
                }
                RemoteDeletionCheckpoint::DeferredBeforeMutation => {
                    segment.guard_mut().clear_touched_remote_before_attempt()?;
                    let operation_id = segment.operation_id().to_string();
                    drop(segment.guard.take().expect("sync segment must be started"));
                    let result = operations::finalize_proven_noop_by_id(repo, &operation_id);
                    if result.is_ok() {
                        segment.remote_deletion_incomplete = false;
                    }
                    result
                }
                RemoteDeletionCheckpoint::Complete => {
                    segment.finish_remote_deletion(repo, current_config)
                }
                RemoteDeletionCheckpoint::LocalMutationComplete => Err(GgError::Other(
                    "sync received a clean-only local mutation checkpoint".to_string(),
                )),
                RemoteDeletionCheckpoint::AfterLocalMutationOutput => Err(GgError::Other(
                    "sync received a clean-only post-output checkpoint".to_string(),
                )),
            }
        },
    );
    // A deletion segment still open here with no recorded attempt or effect
    // visited only intents that were deferred, skipped, or refused before any
    // attempt. Commit it as a proven no-op so refs moved during provider lookups
    // never become undoable Sync state. A reconcile error stays the primary error.
    if opened_deletion_segment
        && !segment.remote_deletion_incomplete
        && segment
            .guard
            .as_ref()
            .is_some_and(OperationGuard::open_segment_is_local)
    {
        if let Some(guard) = segment.guard.take() {
            let operation_id = guard.id().to_string();
            drop(guard);
            if let Err(error) = operations::finalize_proven_noop_by_id(repo, &operation_id) {
                return Err(match result {
                    Ok(_) => error,
                    Err(primary) => GgError::Other(format!(
                        "{primary}; additionally failed to finalize sync operation: {error}"
                    )),
                });
            }
        }
    }
    warnings.extend(result?);
    Ok(())
}

/// What a structured sync reports if it stops after its provider preflight.
#[derive(Default)]
struct SyncPartial {
    started: bool,
    result: SyncResultJson,
    /// The entry being synced; reported with action `error` if sync stops.
    in_flight: Option<SyncEntryResultJson>,
}

/// A review now exists for the in-flight entry: a failure from here on must
/// report it, so an agent never creates a duplicate.
fn record_review(in_flight: &mut Option<SyncEntryResultJson>, created: &PrCreationResult) {
    if let Some(entry) = in_flight.as_mut() {
        entry.pr_number = Some(created.number);
        entry.pr_url = (!created.url.is_empty()).then(|| created.url.clone());
    }
}

/// Report a structured sync that stopped after it started (spec W5): the
/// `sync` object with the entries done so far and `error`, or the JSONL
/// `error` and `summary` events. Exits 1 through `GgError::Silenced`.
fn fail_with_partial_output(
    error: GgError,
    partial: SyncPartial,
    json: bool,
    jsonl: bool,
) -> GgError {
    if !partial.started || !(json || jsonl) || matches!(error, GgError::Silenced) {
        return error;
    }
    let message = error.to_string();
    let mut result = partial.result;
    result
        .entries
        .extend(partial.in_flight.map(|entry| SyncEntryResultJson {
            action: "error".to_string(),
            error: Some(message.clone()),
            ..entry
        }));
    result.error = Some(message.clone());
    if json {
        print_json(&SyncResponse {
            version: OUTPUT_VERSION,
            sync: result,
        });
    } else {
        let summary = SyncStreamingResponse {
            version: OUTPUT_VERSION,
            command: "sync".to_string(),
            event: SyncStreamingEvent::summary(result),
        };
        crate::output::emit_streaming_failure("sync", &message, &summary);
    }
    GgError::Silenced
}

/// Run the sync command
#[allow(clippy::too_many_arguments)]
pub fn run(
    draft: bool,
    json: bool,
    jsonl: bool,
    no_rebase_check: bool,
    rebase_if_needed: bool,
    force: bool,
    update_descriptions: bool,
    update_title: bool,
    run_lint: bool,
    until: Option<String>,
    no_verify: bool,
) -> Result<()> {
    let mut partial = SyncPartial::default();
    run_inner(
        draft,
        json,
        jsonl,
        no_rebase_check,
        rebase_if_needed,
        force,
        update_descriptions,
        update_title,
        run_lint,
        until,
        no_verify,
        &mut partial,
    )
    .map_err(|error| fail_with_partial_output(error, partial, json, jsonl))
}

#[allow(clippy::too_many_arguments)]
fn run_inner(
    draft: bool,
    json: bool,
    jsonl: bool,
    no_rebase_check: bool,
    rebase_if_needed: bool,
    force: bool,
    update_descriptions: bool,
    update_title: bool,
    run_lint: bool,
    until: Option<String>,
    no_verify: bool,
    partial: &mut SyncPartial,
) -> Result<()> {
    let repo = git::open_repo()?;
    let git_dir = repo.commondir();
    git::signal_sync_test_before_lock()?;
    let _lock = git::acquire_operation_lock(&repo, "sync")?;
    let _invocation = operations::begin_invocation();
    operations::clear_stale_interrupted_rebase_marker(&repo)?;
    if git::is_rebase_in_progress(&repo) {
        return Err(GgError::Other(
            "A rebase is in progress. Run `gg continue` to continue or `gg abort` to cancel."
                .to_string(),
        ));
    }
    git::wait_for_sync_test_release()?;
    let mut config = Config::load_with_global(git_dir)?;

    // Apply config defaults to CLI flags:
    // - draft: CLI flag OR config setting (either one enables drafts)
    // - update_descriptions: CLI flag OR config setting (either one enables updates;
    //   set sync_update_descriptions: false in config to opt out)
    let draft = draft || config.get_sync_draft();
    let update_descriptions = update_descriptions || config.get_sync_update_descriptions();
    let update_title = update_title || config.get_sync_update_title();

    // Load stack early to validate --until and decide whether sync can remain a
    // provider-free no-op.
    let mut initial_stack = Stack::load(&repo, &config)?;
    // Keep the caller's target identity from the stack they could see before
    // fetching. Do not interpret a position a second time on a shorter stack.
    let selected = until
        .as_deref()
        .map(|target| resolve_target(&initial_stack, target))
        .transpose()?
        .map(|pos| initial_stack.entries[pos - 1].clone());
    let has_pending_deletion = has_pending_remote_entry_deletion(&config, &initial_stack);
    let has_sync_markers = recovery::list_markers(&config)
        .iter()
        .any(|marker| marker.stack == initial_stack.name && SYNC_MARKERS.contains(&marker.kind));
    let provider = if initial_stack.is_empty() && !has_pending_deletion && !has_sync_markers {
        Provider::detect(&repo).ok()
    } else {
        let provider = Provider::detect(&repo)?;
        provider.check_installed()?;
        provider.check_auth()?;
        Some(provider)
    };
    partial.started = true;
    partial.result.stack = initial_stack.name.clone();
    partial.result.base = initial_stack.base.clone();
    let resolved = if has_sync_markers || has_pending_deletion {
        resolve_sync_markers(
            &repo,
            &mut config,
            provider.as_ref().expect("marker resolution has a provider"),
            &initial_stack,
        )?
    } else {
        Vec::new()
    };
    let adoption_warnings = provider
        .as_ref()
        .map(|provider| adoption_warnings(provider, &initial_stack, &resolved))
        .unwrap_or_default();
    if has_sync_markers || has_pending_deletion {
        initial_stack = Stack::load(&repo, &config)?;
    }
    let mut segment = SyncSegment::new();
    // An effect the resolver confirmed but could not attach to its cited
    // operation (that record is gone) is recorded in this sync's own segment.
    let unrecorded = resolved
        .iter()
        .filter_map(|resolved| resolved.unrecorded.clone())
        .collect::<Vec<_>>();
    if !unrecorded.is_empty() {
        segment.ensure_started(&repo, &config)?;
        for effect in unrecorded {
            let recorded = segment.record_remote_effect_durable(effect);
            segment.finish_on_error(&repo, &config, recorded)?;
        }
        segment.finish(&repo, &config)?;
    }
    if !initial_stack.is_empty() || has_pending_deletion {
        segment.ensure_started(&repo, &config)?;
    }
    // Finish comment/close work on replaced reviews before anything else, so a
    // replacement created by an earlier run never leaves its old review open.
    let resumed_followups = if !config
        .replacement_followups_of(&initial_stack.name)
        .is_empty()
    {
        finish_replacement_followups(
            &repo,
            provider
                .as_ref()
                .expect("replacement follow-ups have a provider"),
            &mut config,
            &initial_stack.name,
            &mut segment,
        )?
    } else {
        Vec::new()
    };
    if !json && !jsonl {
        for message in &resumed_followups {
            println!("{} {}", style("OK").green().bold(), message);
        }
    }
    // Completing a follow-up finalizes its segment. Later rebase paths expect
    // an active owner (an interrupted rebase must cite it), so reopen one.
    if !initial_stack.is_empty() || has_pending_deletion {
        segment.ensure_started(&repo, &config)?;
    }
    let warnings = &mut partial.result.warnings;
    warnings.extend(
        initial_stack
            .prefix_mismatch(&config)
            .map(|mismatch| mismatch.warning_message()),
    );
    if !json && !jsonl {
        for warning in warnings.iter() {
            println!("{} {}", style("Warning:").yellow(), warning);
        }
        for warning in &adoption_warnings {
            eprintln!("{} {}", style("Warning:").yellow(), warning);
        }
    }
    warnings.extend(adoption_warnings);
    if initial_stack.is_empty() {
        let warnings_before_prune = warnings.len();
        if has_pending_deletion {
            if let Err(error) = prune_stale_remote_entry_branches_for_operation(
                &repo,
                provider.as_ref(),
                &initial_stack,
                &mut config,
                &mut segment,
                warnings,
            ) {
                return segment.finish_result(&repo, &config, Err(error));
            }
        }
        segment.finish(&repo, &config)?;
        if !json && !jsonl {
            print_prune_deferrals(&warnings[warnings_before_prune..]);
        }
        if !json && !jsonl {
            println!("{}", style("Stack is empty. Nothing to sync.").dim());
        }
        return print_sync_result(&partial.result, json, jsonl);
    }

    let provider = provider.expect("non-empty sync has a provider");
    let conditional_base = if rebase_if_needed {
        segment.finish_on_error(&repo, &config, git::fetch_and_prune())?;
        let oid = segment.finish_on_error(
            &repo,
            &config,
            repo.refname_to_id(&format!("refs/remotes/origin/{}", initial_stack.base)),
        )?;
        segment.finish_on_error(
            &repo,
            &config,
            git::validate_sync_base(&repo, &initial_stack, oid),
        )?;
        Some(oid)
    } else {
        None
    };

    if conditional_base.is_none() {
        segment.finish_on_error(&repo, &config, git::fetch_and_prune())?;
    }
    let landed = segment
        .finish_on_error(
            &repo,
            &config,
            conditional_base
                .map(|base| after_land::landed_prefix(&repo, &initial_stack, &provider, base))
                .transpose(),
        )?
        .flatten();
    let skipped = landed.as_ref().map_or(0, |p| p.len);
    if let (Some(base), Some(prefix)) = (conditional_base, &landed) {
        if prefix.rewritten {
            segment.finish_on_error(
                &repo,
                &config,
                after_land::rebase_survivors(
                    &repo,
                    &initial_stack,
                    &provider,
                    base,
                    prefix.len,
                    || Ok(()),
                ),
            )?;
            // The survivor rewrite is complete: finalize its owner before any
            // lint or metadata progress output can hit a closed stdout.
            segment.finish(&repo, &config)?;
            partial.result.rebased_before_sync = true;
        } else {
            segment.finish_on_error(
                &repo,
                &config,
                git::record_sync_base(&repo, &initial_stack, base),
            )?;
        }
    } else if !no_rebase_check {
        partial.result.rebased_before_sync = segment.finish_on_error(
            &repo,
            &config,
            maybe_rebase_if_base_is_behind(
                &repo,
                &config,
                &initial_stack.base,
                json,
                jsonl,
                || match conditional_base {
                    Some(base) => after_land::rebase_survivors(
                        &repo,
                        &initial_stack,
                        &provider,
                        base,
                        0,
                        || Ok(()),
                    ),
                    None => {
                        crate::commands::rebase::run_with_repo(&repo, None, json || jsonl, false)
                    }
                },
            ),
        )?;
    }

    let streamer = if jsonl {
        Some(StreamingJson::new())
    } else {
        None
    };
    let mut streamer = streamer;

    let mut start_emitted = false;
    let mut lint_before_sync = |current_stack: &Stack,
                                end_pos: usize,
                                streamer: &mut Option<StreamingJson>,
                                segment: &mut SyncSegment|
     -> Result<()> {
        if !run_lint || end_pos == 0 {
            return Ok(());
        }
        let sync_start_branch = git::current_branch_name(&repo);
        let sync_start_head = repo.head()?.peel_to_commit()?.id();
        if !json && !jsonl {
            println!("{}", console::style("Running lint before sync...").dim());
        }
        // Lint may amend commits. Open its owner only now, after the progress
        // line, so a closed stdout never strands a pending mutation segment.
        segment.ensure_started(&repo, &config)?;
        // Emit Start before lint so streaming clients know the stack and
        // entry count up front instead of waiting for lint to finish.
        if let Some(s) = streamer.as_mut().filter(|_| !start_emitted) {
            s.try_emit(&SyncStreamingResponse {
                version: OUTPUT_VERSION,
                command: "sync".to_string(),
                event: SyncStreamingEvent::Start {
                    stack: current_stack.name.clone(),
                    base: current_stack.base.clone(),
                    total_entries: end_pos,
                },
            })
            .map_err(|_| GgError::Other("Output stream closed before lint.".to_string()))?;
            start_emitted = true;
        }
        // If the client closes the stream mid-lint, stop emitting but let lint
        // finish so the checkout is restored (a broken pipe in `emit` would
        // exit the process while HEAD is detached on a linted commit).
        let stream_closed = std::rc::Rc::new(std::cell::Cell::new(false));
        let progress: Option<crate::commands::run::RunProgressFn> = if jsonl {
            let closed = stream_closed.clone();
            Some(Box::new(move |event| {
                if closed.get() {
                    return;
                }
                let result = StreamingJson::new().try_emit(&SyncStreamingResponse {
                    version: OUTPUT_VERSION,
                    command: "sync".to_string(),
                    event: lint_progress_event(event),
                });
                if result.is_err() {
                    closed.set(true);
                }
            }))
        } else {
            None
        };
        let lint_result =
            crate::commands::lint::run_for_sync(Some(end_pos), json || jsonl, progress)?;
        if !lint_result.all_passed {
            restore_sync_start_position(
                &repo,
                sync_start_branch.as_deref(),
                sync_start_head,
                json,
                jsonl,
            )?;
            if !stream_closed.get() {
                return Err(GgError::Other(lint_failure_message(&lint_result.results)));
            }
        }
        if stream_closed.get() {
            return Err(GgError::Other(
                "Output stream closed during lint; sync aborted.".to_string(),
            ));
        }
        if !json && !jsonl {
            println!();
        }
        Ok(())
    };

    let end_position =
        |stack: &Stack| sync_end_position(stack, selected.as_ref(), skipped, initial_stack.len());
    let (mut stack, mut end_pos) = segment.finish_on_error(
        &repo,
        &config,
        Stack::load(&repo, &config).and_then(|stack| {
            let end_pos = end_position(&stack)?;
            Ok((stack, end_pos))
        }),
    )?;
    if landed.is_some() && !partial.result.rebased_before_sync && end_pos > 0 {
        segment.finish_on_error(
            &repo,
            &config,
            after_land::check_preserved_metadata(&repo, &stack),
        )?;
    }
    if let Err(error) = lint_before_sync(&stack, end_pos, &mut streamer, &mut segment) {
        return segment.finish_on_error(&repo, &config, Err(error));
    }
    if run_lint {
        (stack, end_pos) = segment.finish_on_error(
            &repo,
            &config,
            Stack::load(&repo, &config).and_then(|stack| {
                let end_pos = end_position(&stack)?;
                Ok((stack, end_pos))
            }),
        )?;
    }
    let mut retargeted_pr = None;
    let mut retarget_started = false;
    if let (Some(base), Some(prefix)) = (conditional_base, &landed) {
        if !prefix.rewritten && end_pos > 0 {
            let first = &initial_stack.entries[skipped];
            let needs_rebase_result = after_land::needs_rebase(
                &repo,
                &stack,
                first,
                prefix.previous_target.as_deref(),
                &provider,
                || {
                    segment.ensure_started(&repo, &config)?;
                    segment.mark_remote_before_attempt()?;
                    retarget_started = true;
                    retargeted_pr = first.mr_number;
                    Ok(())
                },
            );
            let needs_rebase = match needs_rebase_result {
                Ok(needs_rebase) => {
                    if retarget_started {
                        segment.finish(&repo, &config)?;
                        if let (Some(s), Some(pr_number)) = (streamer.as_mut(), retargeted_pr) {
                            s.try_emit(&SyncStreamingResponse {
                                version: OUTPUT_VERSION,
                                command: "sync".to_string(),
                                event: SyncStreamingEvent::PrUpdated {
                                    position: first.position,
                                    pr_number,
                                    action: "retargeted".to_string(),
                                },
                            })
                            .map_err(|_| {
                                GgError::Other(
                                    "Output stream closed after review retarget; sync aborted."
                                        .to_string(),
                                )
                            })?;
                        }
                    }
                    needs_rebase
                }
                Err(error) => return segment.finish_result(&repo, &config, Err(error)),
            };
            if needs_rebase || stack.entries[0].oid != first.oid {
                // Lint may have amended commits. Replay the current survivors,
                // then lint the exact commits that will be published.
                let replay =
                    after_land::rebase_survivors(&repo, &stack, &provider, base, 0, || {
                        segment.ensure_started(&repo, &config)
                    });
                segment.finish_on_error(&repo, &config, replay)?;
                // Finalize the replay before the next lint or metadata output.
                segment.finish(&repo, &config)?;
                partial.result.rebased_before_sync = true;
                (stack, end_pos) = segment.finish_on_error(
                    &repo,
                    &config,
                    Stack::load(&repo, &config).and_then(|stack| {
                        let end_pos = end_position(&stack)?;
                        Ok((stack, end_pos))
                    }),
                )?;
                if let Err(error) = lint_before_sync(&stack, end_pos, &mut streamer, &mut segment) {
                    return segment.finish_on_error(&repo, &config, Err(error));
                }
                if run_lint {
                    (stack, end_pos) = segment.finish_on_error(
                        &repo,
                        &config,
                        Stack::load(&repo, &config).and_then(|stack| {
                            let end_pos = end_position(&stack)?;
                            Ok((stack, end_pos))
                        }),
                    )?;
                }
            }
        }
    }

    if end_pos == 0 {
        let warnings_before_prune = warnings.len();
        if has_pending_remote_entry_deletion(&config, &stack) {
            segment.ensure_started(&repo, &config)?;
            if let Err(error) = prune_stale_remote_entry_branches_for_operation(
                &repo,
                Some(&provider),
                &stack,
                &mut config,
                &mut segment,
                warnings,
            ) {
                return segment.finish_result(&repo, &config, Err(error));
            }
        }
        segment.finish(&repo, &config)?;
        if !json && !jsonl {
            print_prune_deferrals(&warnings[warnings_before_prune..]);
        }
        if !json && !jsonl {
            println!("{}", style("Stack is empty. Nothing to sync.").dim());
        }
        return print_sync_result(&partial.result, json, jsonl);
    }

    if !json && !jsonl {
        println!("{}", style("Normalizing GG metadata...").dim());
    }
    segment.ensure_started(&repo, &config)?;
    // Intentional: sync always enforces GG-ID / GG-Parent invariants for the
    // stack so branch/PR mappings stay stable, even if auto_add_gg_ids is false.
    let metadata_counts =
        segment.finish_on_error(&repo, &config, git::normalize_stack_metadata(&repo, &stack))?;
    stack = segment.finish_on_error(&repo, &config, Stack::load(&repo, &config))?;
    partial.result.metadata = SyncMetadataJson {
        gg_ids_added: metadata_counts.gg_ids_added,
        gg_parents_updated: metadata_counts.gg_parents_updated,
        gg_parents_removed: metadata_counts.gg_parents_removed,
    };

    // Metadata normalization and lint amendments preserve entry order.
    let entries_to_sync = &stack.entries[..end_pos];

    // Resolve every mapped review before the main loop can mutate anything.
    // Later mutation authorization still performs its own fresh provider read.
    let mut classified_reviews = Vec::with_capacity(entries_to_sync.len());
    for entry in entries_to_sync {
        let gg_id = entry.gg_id.as_ref().unwrap();
        let entry_branch = stack.entry_branch_name(entry).unwrap();
        let classified = match config.get_mr_for_entry(&stack.name, gg_id) {
            Some(number) => Some(segment.finish_on_error(
                &repo,
                &config,
                classify_review_for_sync(&provider, &config, number, &entry_branch),
            )?),
            None => None,
        };
        classified_reviews.push(classified);
    }

    // Load optional PR template
    let pr_template = template::load_template(git_dir);

    // Sync progress
    let pb = if json || jsonl {
        ProgressBar::hidden()
    } else if atty::is(atty::Stream::Stderr) {
        sync_progress_bar(entries_to_sync.len() as u64, ProgressDrawTarget::stderr())
    } else {
        ProgressBar::hidden()
    };

    // Process each entry
    // If a commit title starts with "WIP:" or "Draft:" (case-insensitive),
    // that PR and all subsequent PRs should be drafts.
    let mut force_draft = draft;
    let json_entries = &mut partial.result.entries;
    let mut nav_snapshots: Vec<Option<NavEntrySnapshot>> = Vec::new();
    // Track which entries are closed/merged so downstream entries can skip them
    // when computing their target branch (walk-back algorithm for stacked MRs).
    let mut entry_is_closed: Vec<bool> = Vec::with_capacity(entries_to_sync.len());
    let mut entry_has_unresolved_pr_state: Vec<bool> = Vec::with_capacity(entries_to_sync.len());

    if !start_emitted {
        if let Some(s) = streamer.as_mut() {
            segment.finish_emit(
                &repo,
                &config,
                s.try_emit(&SyncStreamingResponse {
                    version: OUTPUT_VERSION,
                    command: "sync".to_string(),
                    event: SyncStreamingEvent::Start {
                        stack: stack.name.clone(),
                        base: stack.base.clone(),
                        total_entries: entries_to_sync.len(),
                    },
                }),
                "Output stream closed before sync.",
            )?;
        }
    }

    for (i, entry) in entries_to_sync.iter().enumerate() {
        let gg_id = entry.gg_id.as_ref().unwrap();
        let entry_branch = stack.entry_branch_name(entry).unwrap();
        let commit = segment.finish_on_error(&repo, &config, repo.find_commit(entry.oid))?;
        let raw_title = strip_gg_id_from_message(&entry.title);

        if let Some(s) = streamer.as_mut() {
            segment.finish_emit(
                &repo,
                &config,
                s.try_emit(&SyncStreamingResponse {
                    version: OUTPUT_VERSION,
                    command: "sync".to_string(),
                    event: SyncStreamingEvent::EntryStarted {
                        position: entry.position,
                        sha: entry.short_sha.clone(),
                        title: entry.title.clone(),
                        gg_id: gg_id.clone(),
                        branch: entry_branch.clone(),
                    },
                }),
                "Output stream closed before entry sync.",
            )?;
        }

        if !force_draft && is_wip_or_draft_prefix(&raw_title) {
            force_draft = true;
        }
        let entry_draft = force_draft;
        partial.in_flight = Some(SyncEntryResultJson {
            position: entry.position,
            sha: entry.short_sha.clone(),
            title: entry.title.clone(),
            gg_id: gg_id.clone(),
            branch: entry_branch.clone(),
            action: "error".to_string(),
            pr_number: config.get_mr_for_entry(&stack.name, gg_id),
            pr_url: classified_reviews[i].as_ref().map(|info| info.url.clone()),
            draft: entry_draft,
            pushed: false,
            error: None,
            nav_comment_action: None,
        });

        let title = clean_title(&raw_title);

        let mut action = "up_to_date".to_string();
        let mut pr_number: Option<u64>;
        let mut pr_url: Option<String>;
        let mut pushed = false;
        let mut entry_error: Option<String> = None;
        let mut pr_state_cached: Option<crate::stack_nav::PrEntryState> = None;
        let mut effective_draft = entry_draft;
        let mut is_entry_closed = false;

        let (title, description) = build_pr_payload(
            &title,
            get_commit_description(&commit),
            &stack.name,
            &entry.short_sha,
            pr_template.as_deref(),
        );

        pb.set_message(format!("Processing {}...", entry.short_sha));

        // Classify a mapped review before creating or pushing its branch.
        // Preflight checked only its source; a terminal review is skipped
        // whatever its target.
        let target_branch =
            compute_target_branch(i, &stack.base, entries_to_sync, &entry_is_closed, &stack);
        let existing_pr = config.get_mr_for_entry(&stack.name, gg_id);
        let classified_pr_info = classified_reviews[i].clone();
        let review_is_terminal = classified_pr_info.as_ref().is_some_and(|info| {
            matches!(
                info.state,
                crate::provider::PrState::Merged | crate::provider::PrState::Closed
            )
        });

        // Check if remote branch exists and has the same OID as local
        let remote_oid = git::get_remote_branch_oid(&repo, &entry_branch);
        let needs_push = remote_oid != Some(entry.oid);
        if !review_is_terminal && (needs_push || !rebase_if_needed) {
            segment.finish_on_error(
                &repo,
                &config,
                create_entry_branch(&repo, &stack, entry, &entry_branch),
            )?;
        }

        // Only push if the remote is different or doesn't exist
        if needs_push && !review_is_terminal {
            if let Some(s) = streamer.as_mut() {
                segment.finish_emit(
                    &repo,
                    &config,
                    s.try_emit(&SyncStreamingResponse {
                        version: OUTPUT_VERSION,
                        command: "sync".to_string(),
                        event: SyncStreamingEvent::PushStarted {
                            position: entry.position,
                            branch: entry_branch.clone(),
                        },
                    }),
                    "Output stream closed before push; sync aborted.",
                )?;
            }
            pushed = true;
            if let Some(in_flight) = partial.in_flight.as_mut() {
                in_flight.pushed = true;
            }
            // Push the branch (always force-push with lease because rebases change commit SHAs)
            // This is safe because each entry branch is owned by this stack
            // If --force is passed, use hard force as an escape hatch
            //
            // The push is a convergent change. Before each attempt the
            // review is re-authorized (when classified) and the barrier is
            // written: for the first attempt, the authorize here and the
            // executor's `Barrier` checkpoint; for the stale-lease forced
            // retry, `before_attempt` inside the push.
            let before_push_attempt_failed = std::cell::Cell::new(false);
            let mut push_effect_record_failed = false;
            let authorize_push = || -> Result<()> {
                if let Some(info) = classified_pr_info.as_ref() {
                    let expected_head = info
                        .head_branch
                        .as_deref()
                        .expect("classified active review has a source");
                    let expected_base = info
                        .base_branch
                        .as_deref()
                        .expect("classified active review has a target");
                    authorize_review_mutation(
                        &provider,
                        info.number,
                        expected_head,
                        expected_base,
                    )?;
                }
                Ok(())
            };
            let push_result = match authorize_push() {
                Err(error) => {
                    before_push_attempt_failed.set(true);
                    Err(error)
                }
                Ok(()) => {
                    let segment_cell = std::cell::RefCell::new(&mut segment);
                    let mark_barrier = || -> Result<()> {
                        let mut segment = segment_cell.borrow_mut();
                        segment.ensure_started(&repo, &config)?;
                        segment.mark_remote_before_attempt()
                    };
                    let mut first_attempt = true;
                    crate::executor::execute_convergent(
                        || {
                            git::push_branch_with_confirmation(
                                &entry_branch,
                                true,
                                force,
                                no_verify,
                                |branch_name| {
                                    suspend_sync_progress(&pb, || {
                                        git::confirm_force_push(branch_name)
                                    })
                                },
                                || {
                                    if std::mem::take(&mut first_attempt) {
                                        return Ok(());
                                    }
                                    let result = authorize_push().and_then(|()| mark_barrier());
                                    if result.is_err() {
                                        before_push_attempt_failed.set(true);
                                    }
                                    result
                                },
                            )
                        },
                        // Record the push durably before changing in-memory
                        // state, finalizing its exact segment, or reporting
                        // success.
                        |()| {
                            Some(RemoteEffect::Pushed {
                                remote: "origin".to_string(),
                                branch: entry_branch.clone(),
                                force,
                            })
                        },
                        &mut |checkpoint| match checkpoint {
                            crate::executor::ConvergentCheckpoint::Barrier => {
                                let result = mark_barrier();
                                if result.is_err() {
                                    before_push_attempt_failed.set(true);
                                }
                                result
                            }
                            crate::executor::ConvergentCheckpoint::Effect(effect) => {
                                let result = segment_cell
                                    .borrow_mut()
                                    .record_remote_effect_durable(effect.clone());
                                push_effect_record_failed = result.is_err();
                                result
                            }
                        },
                    )
                }
            };
            if let Err(e) = push_result {
                if push_effect_record_failed {
                    return Err(e);
                }
                if before_push_attempt_failed.get() {
                    return segment.finish_result(&repo, &config, Err(e));
                }
                let mut e = segment.finish_error(&repo, &config, e);
                pb.finish_and_clear();
                if let Some(s) = streamer.as_mut() {
                    e = preserve_error_on_emit(
                        s.try_emit(&SyncStreamingResponse {
                            version: OUTPUT_VERSION,
                            command: "sync".to_string(),
                            event: SyncStreamingEvent::PushError {
                                position: entry.position,
                                branch: entry_branch.clone(),
                                error: e.to_string(),
                            },
                        }),
                        e,
                        "Output stream closed after push error; sync aborted.",
                    );
                }
                if !json && !jsonl {
                    format_push_error(&e, &entry_branch);
                }
                return Err(e);
            }

            segment.finish(&repo, &config)?;

            if let Some(s) = streamer.as_mut() {
                s.try_emit(&SyncStreamingResponse {
                    version: OUTPUT_VERSION,
                    command: "sync".to_string(),
                    event: SyncStreamingEvent::PushDone {
                        position: entry.position,
                        branch: entry_branch.clone(),
                        forced: force,
                    },
                })
                .map_err(|_| {
                    GgError::Other("Output stream closed after push; sync aborted.".to_string())
                })?;
            }
        }

        // Create or update PR
        match existing_pr {
            Some(pr_num) => {
                pr_number = Some(pr_num);
                let pr_info = classified_pr_info;
                pr_url = pr_info.as_ref().map(|info| info.url.clone());
                // Cache the state so the nav reconcile pass can reuse it without
                // a second network round-trip.
                pr_state_cached = pr_info.as_ref().map(|info| match info.state {
                    crate::provider::PrState::Open => crate::stack_nav::PrEntryState::Open,
                    crate::provider::PrState::Draft => crate::stack_nav::PrEntryState::Draft,
                    crate::provider::PrState::Merged => crate::stack_nav::PrEntryState::Merged,
                    crate::provider::PrState::Closed => crate::stack_nav::PrEntryState::Closed,
                });
                let is_closed = pr_info
                    .as_ref()
                    .map(|info| {
                        matches!(
                            info.state,
                            crate::provider::PrState::Merged | crate::provider::PrState::Closed
                        )
                    })
                    .unwrap_or(false);
                is_entry_closed = is_closed;

                if is_closed {
                    action = "skipped_closed".to_string();
                    if let Some(s) = streamer.as_mut() {
                        segment.finish_emit(
                            &repo,
                            &config,
                            s.try_emit(&SyncStreamingResponse {
                                version: OUTPUT_VERSION,
                                command: "sync".to_string(),
                                event: SyncStreamingEvent::PrSkippedClosed {
                                    position: entry.position,
                                    pr_number: pr_num,
                                },
                            }),
                            "Output stream closed after skipped review; sync aborted.",
                        )?;
                    }
                    // Skip updating closed/merged PRs
                    if !json && !jsonl {
                        pb.println(format!(
                            "{} {} {}{} already closed/merged, skipping",
                            style("○").dim(),
                            provider.pr_label(),
                            provider.pr_number_prefix(),
                            pr_num
                        ));
                    }
                } else if let Some(old_head_branch) =
                    mismatched_pr_head_branch(pr_info.as_ref(), &entry_branch)
                {
                    let old_base_branch = pr_info
                        .as_ref()
                        .and_then(|info| info.base_branch.as_deref())
                        .expect("classified active review has a target");
                    let replacement_draft = pr_info
                        .as_ref()
                        .map(|info| info.draft)
                        .unwrap_or(entry_draft);
                    effective_draft = replacement_draft;
                    let replacement_description = managed_body::wrap(
                        &description_with_replacement_note(&description, &provider, pr_num),
                    );

                    segment.finish_on_error(
                        &repo,
                        &config,
                        authorize_review_mutation(
                            &provider,
                            pr_num,
                            old_head_branch,
                            old_base_branch,
                        ),
                    )?;
                    let replaced_review = ReplacedReview {
                        number: pr_num,
                        url: pr_info
                            .as_ref()
                            .map(|info| info.url.clone())
                            .unwrap_or_default(),
                        source_branch: old_head_branch.to_string(),
                        target_branch: old_base_branch.to_string(),
                    };
                    let created = create_review(
                        &repo,
                        &provider,
                        &mut config,
                        &stack.name,
                        gg_id,
                        &entry_branch,
                        &target_branch,
                        entry.oid,
                        Some(replaced_review),
                        CreateRequest {
                            title: title.clone(),
                            body: replacement_description,
                            draft: replacement_draft,
                        },
                        &mut partial.in_flight,
                        &mut segment,
                    );
                    match created {
                        Ok(result) => {
                            segment.finish(&repo, &config)?;
                            if let Some(s) = streamer.as_mut() {
                                s.try_emit(&SyncStreamingResponse {
                                    version: OUTPUT_VERSION,
                                    command: "sync".to_string(),
                                    event: SyncStreamingEvent::PrCreated {
                                        position: entry.position,
                                        pr_number: result.number,
                                        pr_url: if result.url.is_empty() {
                                            None
                                        } else {
                                            Some(result.url.clone())
                                        },
                                        draft: replacement_draft,
                                    },
                                })
                                .map_err(|_| {
                                    GgError::Other(
                                        "Output stream closed after replacement review creation; sync aborted."
                                            .to_string(),
                                    )
                                })?;
                            }
                            pr_number = Some(result.number);
                            pr_url = if result.url.is_empty() {
                                None
                            } else {
                                Some(result.url.clone())
                            };
                            pr_state_cached = Some(if replacement_draft {
                                stack_nav::PrEntryState::Draft
                            } else {
                                stack_nav::PrEntryState::Open
                            });
                            action = "recreated".to_string();

                            // The closing comment, then the close, each
                            // reported as it settles.
                            let mut report = |step: FollowupStep, outcome: Result<()>| match step {
                                FollowupStep::Comment => {
                                    let comment_error =
                                        outcome.as_ref().err().map(ToString::to_string);
                                    let emit_result = streamer.as_mut().map(|s| {
                                        s.try_emit(&SyncStreamingResponse {
                                            version: OUTPUT_VERSION,
                                            command: "sync".to_string(),
                                            event: SyncStreamingEvent::PrComment {
                                                position: entry.position,
                                                pr_number: pr_num,
                                                action: if comment_error.is_some() {
                                                    "error".to_string()
                                                } else {
                                                    "created".to_string()
                                                },
                                                error: comment_error.clone(),
                                            },
                                        })
                                    });
                                    if let Err(mut e) = outcome {
                                        if let Some(emit_result) = emit_result {
                                            e = preserve_error_on_emit(
                                                emit_result,
                                                e,
                                                "Output stream closed after replacement comment; sync aborted.",
                                            );
                                        }
                                        if !json && !jsonl {
                                            pb.println(format!(
                                                "{} Could not comment on old {} {}{}: {}",
                                                style("Warning:").yellow(),
                                                provider.pr_label(),
                                                provider.pr_number_prefix(),
                                                pr_num,
                                                e
                                            ));
                                        }
                                        return Err(e);
                                    }
                                    if let Some(emit_result) = emit_result {
                                        emit_result.map_err(|_| {
                                            GgError::Other(
                                                "Output stream closed after replacement comment; sync aborted."
                                                    .to_string(),
                                            )
                                        })?;
                                    }
                                    Ok(())
                                }
                                FollowupStep::Close => match outcome {
                                    Ok(()) => {
                                        if let Some(s) = streamer.as_mut() {
                                            s.try_emit(&SyncStreamingResponse {
                                                version: OUTPUT_VERSION,
                                                command: "sync".to_string(),
                                                event: SyncStreamingEvent::PrClosed {
                                                    position: entry.position,
                                                    pr_number: pr_num,
                                                    error: None,
                                                },
                                            })
                                            .map_err(|_| {
                                                GgError::Other(
                                                    "Output stream closed after old review close; sync aborted."
                                                        .to_string(),
                                                )
                                            })?;
                                        }
                                        Ok(())
                                    }
                                    Err(mut e) => {
                                        if let Some(s) = streamer.as_mut() {
                                            e = preserve_error_on_emit(
                                                s.try_emit(&SyncStreamingResponse {
                                                    version: OUTPUT_VERSION,
                                                    command: "sync".to_string(),
                                                    event: SyncStreamingEvent::PrClosed {
                                                        position: entry.position,
                                                        pr_number: pr_num,
                                                        error: Some(e.to_string()),
                                                    },
                                                }),
                                                e,
                                                "Output stream closed after old review close error; sync aborted.",
                                            );
                                        }
                                        if !json && !jsonl {
                                            pb.println(format!(
                                                "{} Could not close old {} {}{}: {}",
                                                style("Warning:").yellow(),
                                                provider.pr_label(),
                                                provider.pr_number_prefix(),
                                                pr_num,
                                                e
                                            ));
                                        }
                                        Err(e)
                                    }
                                },
                            };
                            drive_replacement_followup(
                                &repo,
                                &provider,
                                &mut config,
                                &stack.name,
                                gg_id,
                                &mut segment,
                                &mut report,
                            )?;

                            if !json && !jsonl {
                                let status_msg = if needs_push { "Pushed" } else { "Up to date" };
                                pb.println(format!(
                                    "{} {} {} -> {} {}{} (recreated from {}{})",
                                    style("OK").green().bold(),
                                    status_msg,
                                    style(&entry_branch).cyan(),
                                    provider.pr_label(),
                                    provider.pr_number_prefix(),
                                    result.number,
                                    provider.pr_number_prefix(),
                                    pr_num
                                ));
                                if !result.url.is_empty() {
                                    pb.println(format!(
                                        "   {}",
                                        style(&result.url).underlined().blue()
                                    ));
                                }
                            }
                        }
                        Err(CreateFailure::Stopped(e)) => return Err(e),
                        Err(CreateFailure::Create(mut e)) => {
                            if let Some(s) = streamer.as_mut() {
                                e = preserve_error_on_emit(
                                    s.try_emit(&SyncStreamingResponse {
                                        version: OUTPUT_VERSION,
                                        command: "sync".to_string(),
                                        event: SyncStreamingEvent::PrCreateError {
                                            position: entry.position,
                                            branch: entry_branch.clone(),
                                            error: e.to_string(),
                                        },
                                    }),
                                    e,
                                    "Output stream closed after replacement review creation error; sync aborted.",
                                );
                            }
                            // The old PR still exists, but its head branch no
                            // longer represents this local entry. If creating
                            // the replacement fails, skip native GitHub stack
                            // reconciliation instead of linking the stale PR
                            // into the native stack.
                            if !json && !jsonl {
                                pb.println(format!(
                                    "{} Failed to recreate {} for {} after source branch changed from {}: {}",
                                    style("Error:").red().bold(),
                                    provider.pr_label(),
                                    entry_branch,
                                    old_head_branch,
                                    e
                                ));
                            }
                            return Err(e);
                        }
                    }
                } else {
                    // A base edit this sync sent wins over `updated` in the
                    // entry's action; `pushed` still reports the push.
                    let mut retargeted = retargeted_pr == Some(pr_num);
                    let mut review_changed = retargeted;
                    let info = pr_info.as_ref().expect("classified active review");
                    let current_base = info
                        .base_branch
                        .as_deref()
                        .expect("classified active review has a target");
                    // Title, body and base are each edited only when the
                    // fresh read before the edit shows a difference.
                    if update_title
                        && info.title
                            != ensure_draft_prefix_for_gitlab(
                                &title,
                                &info.title,
                                &provider,
                                info.draft,
                            )
                    {
                        let current_review = segment.finish_on_error(
                            &repo,
                            &config,
                            authorize_review_mutation(
                                &provider,
                                pr_num,
                                &entry_branch,
                                current_base,
                            ),
                        )?;
                        let updated_title = ensure_draft_prefix_for_gitlab(
                            &title,
                            &current_review.title,
                            &provider,
                            current_review.draft,
                        );
                        if current_review.title != updated_title {
                            let title_result =
                                execute_review_edit(&mut segment, &repo, &config, || {
                                    provider.update_pr_title(pr_num, &updated_title)
                                })?;
                            let title_result = segment.finish_result(&repo, &config, title_result);
                            if let Err(e) = title_result {
                                if !json && !jsonl {
                                    pb.println(format!(
                                        "{} Could not update {} {}{} title: {}",
                                        style("Warning:").yellow(),
                                        provider.pr_label(),
                                        provider.pr_number_prefix(),
                                        pr_num,
                                        e
                                    ));
                                }
                                return Err(e);
                            }
                            review_changed = true;
                            if let Some(s) = streamer.as_mut() {
                                s.try_emit(&SyncStreamingResponse {
                                    version: OUTPUT_VERSION,
                                    command: "sync".to_string(),
                                    event: SyncStreamingEvent::PrUpdated {
                                        position: entry.position,
                                        pr_number: pr_num,
                                        action: "title_updated".to_string(),
                                    },
                                })
                                .map_err(|_| {
                                    GgError::Other(
                                        "Output stream closed after review title update; sync aborted."
                                            .to_string(),
                                    )
                                })?;
                            }
                        }
                    }

                    if update_descriptions {
                        // Fetch current remote body and merge only the managed block,
                        // preserving user edits outside the markers.
                        match provider.get_pr_body(pr_num) {
                            Ok(remote_body) => {
                                let merged =
                                    managed_body::replace_managed(&remote_body, &description);
                                let new_body = match merged {
                                    Some(body) => body,
                                    None => {
                                        // Legacy PR without managed markers — skip body update
                                        let skip_msg = format!(
                                            "{} {}{} has no managed markers, skipping body update",
                                            provider.pr_label(),
                                            provider.pr_number_prefix(),
                                            pr_num
                                        );
                                        if !json && !jsonl {
                                            pb.println(format!(
                                                "{} {}",
                                                style("Warning:").yellow(),
                                                skip_msg
                                            ));
                                        }
                                        if entry_error.is_none() {
                                            entry_error = Some(skip_msg);
                                        }
                                        String::new()
                                    }
                                };
                                if !new_body.is_empty() && new_body != remote_body {
                                    segment.finish_on_error(
                                        &repo,
                                        &config,
                                        authorize_review_mutation(
                                            &provider,
                                            pr_num,
                                            &entry_branch,
                                            current_base,
                                        ),
                                    )?;
                                    let description_result =
                                        execute_review_edit(&mut segment, &repo, &config, || {
                                            provider.update_pr_description(pr_num, &new_body)
                                        })?;
                                    let description_result =
                                        segment.finish_result(&repo, &config, description_result);
                                    if let Err(e) = description_result {
                                        if !json && !jsonl {
                                            pb.println(format!(
                                                "{} Could not update {} {}{} description: {}",
                                                style("Warning:").yellow(),
                                                provider.pr_label(),
                                                provider.pr_number_prefix(),
                                                pr_num,
                                                e
                                            ));
                                        }
                                        return Err(e);
                                    }
                                    review_changed = true;
                                    if let Some(s) = streamer.as_mut() {
                                        s.try_emit(&SyncStreamingResponse {
                                            version: OUTPUT_VERSION,
                                            command: "sync".to_string(),
                                            event: SyncStreamingEvent::PrUpdated {
                                                position: entry.position,
                                                pr_number: pr_num,
                                                action: "description_updated".to_string(),
                                            },
                                        })
                                        .map_err(|_| {
                                            GgError::Other(
                                                "Output stream closed after review description update; sync aborted."
                                                    .to_string(),
                                            )
                                        })?;
                                    }
                                }
                            }
                            Err(e) => {
                                // Could not read remote body — skip update to be safe
                                if !json && !jsonl {
                                    pb.println(format!(
                                        "{} Could not read {} {}{} body, skipping description update: {}",
                                        style("Warning:").yellow(),
                                        provider.pr_label(),
                                        provider.pr_number_prefix(),
                                        pr_num,
                                        e
                                    ));
                                }
                                if entry_error.is_none() {
                                    entry_error = Some(format!("Could not read remote body: {e}"));
                                }
                            }
                        }
                    }

                    // The fresh read stops sync if the base drifted since
                    // classification. An unchanged base then needs no write:
                    // GitHub rejects even a no-op base edit on a PR linked
                    // into a native GitHub stack.
                    segment.finish_on_error(
                        &repo,
                        &config,
                        authorize_review_mutation(&provider, pr_num, &entry_branch, current_base),
                    )?;
                    if current_base != target_branch {
                        let retarget_result =
                            execute_review_edit(&mut segment, &repo, &config, || {
                                provider.update_pr_base(pr_num, &target_branch)
                            })?;
                        let retarget_result =
                            segment.finish_result(&repo, &config, retarget_result);
                        if let Err(e) = retarget_result {
                            if !json && !jsonl {
                                pb.println(format!(
                                    "{} Could not update {} {}{}: {}",
                                    style("Warning:").yellow(),
                                    provider.pr_label(),
                                    provider.pr_number_prefix(),
                                    pr_num,
                                    e
                                ));
                            }
                            return Err(e);
                        }
                        review_changed = true;
                        retargeted = true;
                        if !json && !jsonl {
                            pb.println(format!(
                                "{} Retargeted {} {}{} from {} to {}",
                                style("OK").green().bold(),
                                provider.pr_label(),
                                provider.pr_number_prefix(),
                                pr_num,
                                current_base,
                                target_branch
                            ));
                        }
                        if let Some(s) = streamer.as_mut() {
                            s.try_emit(&SyncStreamingResponse {
                                version: OUTPUT_VERSION,
                                command: "sync".to_string(),
                                event: SyncStreamingEvent::PrUpdated {
                                    position: entry.position,
                                    pr_number: pr_num,
                                    action: "retargeted".to_string(),
                                },
                            })
                            .map_err(|_| {
                                GgError::Other(
                                    "Output stream closed after review retarget; sync aborted."
                                        .to_string(),
                                )
                            })?;
                        }
                    }

                    // Show appropriate message based on whether we pushed
                    let status_msg = if needs_push {
                        "Force-pushed"
                    } else {
                        "Up to date"
                    };
                    if !json && !jsonl {
                        pb.println(format!(
                            "{} {} {} -> {} {}{}",
                            style("OK").green().bold(),
                            status_msg,
                            style(&entry_branch).cyan(),
                            provider.pr_label(),
                            provider.pr_number_prefix(),
                            pr_num
                        ));
                    }
                    if needs_push
                        || review_changed
                        || (!rebase_if_needed && (update_descriptions || update_title))
                    {
                        action = "updated".to_string();
                    }
                    // The aggregate always follows any granular edit events.
                    if let Some(s) = streamer.as_mut() {
                        segment.finish_emit(
                            &repo,
                            &config,
                            s.try_emit(&SyncStreamingResponse {
                                version: OUTPUT_VERSION,
                                command: "sync".to_string(),
                                event: SyncStreamingEvent::PrUpdated {
                                    position: entry.position,
                                    pr_number: pr_num,
                                    action: action.clone(),
                                },
                            }),
                            "Output stream closed after review status; sync aborted.",
                        )?;
                    }
                    if retargeted {
                        action = "retargeted".to_string();
                    }
                }
            }
            None => {
                // Create new PR/MR — wrap description in managed markers
                let wrapped_description = managed_body::wrap(&description);
                let created = create_review(
                    &repo,
                    &provider,
                    &mut config,
                    &stack.name,
                    gg_id,
                    &entry_branch,
                    &target_branch,
                    entry.oid,
                    None,
                    CreateRequest {
                        title: title.clone(),
                        body: wrapped_description,
                        draft: entry_draft,
                    },
                    &mut partial.in_flight,
                    &mut segment,
                );
                match created {
                    Ok(result) => {
                        segment.finish(&repo, &config)?;
                        if let Some(s) = streamer.as_mut() {
                            s.try_emit(&SyncStreamingResponse {
                                version: OUTPUT_VERSION,
                                command: "sync".to_string(),
                                event: SyncStreamingEvent::PrCreated {
                                    position: entry.position,
                                    pr_number: result.number,
                                    pr_url: if result.url.is_empty() {
                                        None
                                    } else {
                                        Some(result.url.clone())
                                    },
                                    draft: entry_draft,
                                },
                            })
                            .map_err(|_| {
                                GgError::Other(
                                    "Output stream closed after review creation; sync aborted."
                                        .to_string(),
                                )
                            })?;
                        }
                        pr_number = Some(result.number);
                        pr_url = if result.url.is_empty() {
                            None
                        } else {
                            Some(result.url.clone())
                        };
                        action = "created".to_string();

                        if !json && !jsonl {
                            let draft_label = if entry_draft { " (draft)" } else { "" };
                            let status_msg = if needs_push { "Pushed" } else { "Up to date" };
                            pb.println(format!(
                                "{} {} {} -> {} {}{}{}",
                                style("OK").green().bold(),
                                status_msg,
                                style(&entry_branch).cyan(),
                                provider.pr_label(),
                                provider.pr_number_prefix(),
                                result.number,
                                draft_label
                            ));
                            // Show clickable URL for new PRs/MRs
                            if !result.url.is_empty() {
                                pb.println(format!(
                                    "   {}",
                                    style(&result.url).underlined().blue()
                                ));
                            }
                        }
                    }
                    Err(CreateFailure::Stopped(e)) => return Err(e),
                    Err(CreateFailure::Create(mut e)) => {
                        if let Some(s) = streamer.as_mut() {
                            e = preserve_error_on_emit(
                                s.try_emit(&SyncStreamingResponse {
                                    version: OUTPUT_VERSION,
                                    command: "sync".to_string(),
                                    event: SyncStreamingEvent::PrCreateError {
                                        position: entry.position,
                                        branch: entry_branch.clone(),
                                        error: e.to_string(),
                                    },
                                }),
                                e,
                                "Output stream closed after review creation error; sync aborted.",
                            );
                        }
                        if !json && !jsonl {
                            pb.println(format!(
                                "{} Failed to create {} for {}: {}",
                                style("Error:").red().bold(),
                                provider.pr_label(),
                                entry_branch,
                                e
                            ));
                        }
                        return Err(e);
                    }
                }
            }
        }

        let record = partial.in_flight.take().expect("the entry is in flight");
        if json || jsonl {
            json_entries.push(SyncEntryResultJson {
                action,
                pr_number,
                pr_url,
                draft: effective_draft,
                pushed,
                error: entry_error,
                ..record
            });
        }

        // Capture state for nav reconcile pass after the main loop.
        let nav_snapshot: Option<NavEntrySnapshot> = if let Some(num) = pr_number {
            // Reuse state cached during the main loop if available (existing PRs);
            // fall back to a fresh fetch only for newly created PRs.
            let state = if let Some(cached) = pr_state_cached {
                cached
            } else {
                match provider.get_pr_info(num).map(|info| info.state).ok() {
                    Some(crate::provider::PrState::Open) => stack_nav::PrEntryState::Open,
                    Some(crate::provider::PrState::Draft) => stack_nav::PrEntryState::Draft,
                    Some(crate::provider::PrState::Merged) => stack_nav::PrEntryState::Merged,
                    Some(crate::provider::PrState::Closed) => stack_nav::PrEntryState::Closed,
                    // Default to Open when the API is unreachable — we know the
                    // PR exists (just created or from config). Treating it as Open
                    // means the reconcile pass will attempt to upsert/delete the
                    // nav comment; if the API is truly down, that will fail with a
                    // non-fatal warning rather than silently dropping the entry
                    // from all nav comments.
                    None => stack_nav::PrEntryState::Open,
                }
            };
            // json_entries.len() - 1 = the index of the entry we just pushed (JSON mode).
            // In non-JSON mode, json_entries is empty — use a sentinel index.
            let json_index = if json || jsonl {
                json_entries.len().saturating_sub(1)
            } else {
                0
            };
            Some(NavEntrySnapshot {
                pr_number: num,
                pr_state: state,
                json_index,
            })
        } else {
            None
        };
        nav_snapshots.push(nav_snapshot);
        entry_is_closed.push(is_entry_closed);
        entry_has_unresolved_pr_state.push(false);

        pb.inc(1);
    }

    let warnings_before_prune = warnings.len();
    let prune_result = prune_stale_remote_entry_branches_for_operation(
        &repo,
        Some(&provider),
        &stack,
        &mut config,
        &mut segment,
        warnings,
    );
    if let Err(error) = prune_result {
        pb.finish_and_clear();
        return segment.finish_result(&repo, &config, Err(error));
    }

    if !json && !jsonl {
        pb.finish_with_message("Done!");
        print_prune_deferrals(&warnings[warnings_before_prune..]);
    }

    let active_review_specs: Vec<(u64, String, String)> = entries_to_sync
        .iter()
        .enumerate()
        .zip(&nav_snapshots)
        .zip(&entry_is_closed)
        .filter_map(|(((i, entry), snapshot), is_closed)| {
            if *is_closed {
                None
            } else {
                snapshot.as_ref().map(|value| {
                    (
                        value.pr_number,
                        stack
                            .entry_branch_name(entry)
                            .expect("synced entries have GG IDs"),
                        compute_target_branch(
                            i,
                            &stack.base,
                            entries_to_sync,
                            &entry_is_closed,
                            &stack,
                        ),
                    )
                })
            }
        })
        .collect();
    let active_pr_numbers: Vec<u64> = active_review_specs
        .iter()
        .map(|(number, _, _)| *number)
        .collect();
    let has_unresolved_active_pr = nav_snapshots
        .iter()
        .zip(&entry_is_closed)
        .zip(&entry_has_unresolved_pr_state)
        .any(|((snapshot, is_closed), unresolved)| {
            !*is_closed && (snapshot.is_none() || *unresolved)
        });

    let github_stack_result = match provider {
        Provider::GitHub => {
            let mode = config.get_github_stacks_integration();
            let mut mutation_error = None;
            let result = if let Some(result) = github_stack_preflight_skip(
                mode,
                until.as_deref(),
                &active_pr_numbers,
                has_unresolved_active_pr,
            ) {
                result
            } else {
                let outcome = reconcile_with_gh_before_mutation(
                    mode,
                    &stack.base,
                    &active_pr_numbers,
                    || {
                        for (number, expected_head, expected_base) in &active_review_specs {
                            authorize_review_mutation(
                                &provider,
                                *number,
                                expected_head,
                                expected_base,
                            )?;
                        }
                        segment.ensure_started(&repo, &config)?;
                        segment.mark_remote_before_attempt()
                    },
                );
                match outcome {
                    Ok(outcome) => {
                        if outcome.mutation_attempted {
                            if outcome.result.is_warning() {
                                let error = GgError::Other(
                                    outcome.result.message.clone().unwrap_or_else(|| {
                                        "GitHub stack mutation outcome could not be confirmed"
                                            .to_string()
                                    }),
                                );
                                mutation_error = Some(segment.finish_error(&repo, &config, error));
                            } else {
                                segment.finish(&repo, &config)?;
                            }
                        }
                        outcome.result
                    }
                    Err(error) => return segment.finish_result(&repo, &config, Err(error)),
                }
            };

            let warning_message = result.is_warning().then(|| {
                result.message.clone().unwrap_or_else(|| {
                    let reason = match result.reason {
                        Some(GithubStackReason::Disabled) => "integration disabled",
                        Some(GithubStackReason::PartialSync) => "partial sync",
                        Some(GithubStackReason::InsufficientPrs) => {
                            "insufficient active pull requests"
                        }
                        Some(GithubStackReason::UnresolvedPrs) => "unresolved active pull requests",
                        Some(GithubStackReason::MissingExtension) => "missing gh stack extension",
                        Some(GithubStackReason::OutdatedExtension) => "outdated gh stack extension",
                        Some(GithubStackReason::UnsupportedRepository) => {
                            "repository does not support GitHub Stacked PRs"
                        }
                        Some(GithubStackReason::Diverged) => "native stack diverged",
                        Some(GithubStackReason::BackendFailed) => "gh stack backend failed",
                        None => "unknown reason",
                    };
                    format!("GitHub Stacked PR reconciliation warning: {reason}")
                })
            });
            if let Some(message) = &warning_message {
                warnings.push(message.clone());
            }

            if !json && !jsonl {
                match result.action {
                    GithubStackAction::Created => match result.stack_number {
                        Some(number) => println!(
                            "{} Created GitHub stack #{}",
                            style("OK").green().bold(),
                            number
                        ),
                        None => println!("{} Created GitHub stack", style("OK").green().bold()),
                    },
                    GithubStackAction::Appended => match result.stack_number {
                        Some(number) => println!(
                            "{} Updated GitHub stack #{}",
                            style("OK").green().bold(),
                            number
                        ),
                        None => println!("{} Updated GitHub stack", style("OK").green().bold()),
                    },
                    GithubStackAction::Unchanged => match result.stack_number {
                        Some(number) => println!(
                            "{}",
                            style(format!("GitHub stack #{} is already up to date", number)).dim()
                        ),
                        None => println!("{}", style("GitHub stack is already up to date").dim()),
                    },
                    GithubStackAction::Warning => println!(
                        "{} {}",
                        style("Warning:").yellow(),
                        warning_message
                            .as_deref()
                            .expect("warning actions have a warning message")
                    ),
                    GithubStackAction::Skipped => {
                        if result.reason == Some(GithubStackReason::UnresolvedPrs) {
                            println!(
                                "{}",
                                style(
                                    "GitHub stack reconciliation skipped because some active pull requests could not be resolved"
                                )
                                .dim()
                            );
                        }
                    }
                }
            }

            if let Some(s) = streamer.as_mut() {
                let emit_result = s.try_emit(&SyncStreamingResponse {
                    version: OUTPUT_VERSION,
                    command: "sync".to_string(),
                    event: SyncStreamingEvent::GithubStack {
                        result: result.clone(),
                    },
                });
                if let Some(error) = mutation_error.take() {
                    mutation_error = Some(preserve_error_on_emit(
                        emit_result,
                        error,
                        "Output stream closed after GitHub stack reconciliation; sync aborted.",
                    ));
                } else {
                    segment.finish_emit(
                        &repo,
                        &config,
                        emit_result,
                        "Output stream closed after GitHub stack reconciliation; sync aborted.",
                    )?;
                }
            }
            if let Some(error) = mutation_error {
                return Err(error);
            }

            Some(result)
        }
        Provider::GitLab => None,
    };
    partial.result.github_stack = github_stack_result;

    // --- Nav-comment reconcile pass ---
    //
    // Skipped under --until to avoid inconsistent nav comments: a partial sync
    // cannot vouch for all PRs in the stack, and the single-entry skip rule
    // would misfire for partial subsets. Full `gg sync` (no --until) will
    // reconcile navigation across the whole stack.
    // Skip nav reconcile if any entry failed during the sync — a partial set of
    // PR numbers would produce truncated stack navigation on every other PR in
    // the stack. The next full successful sync will reconcile.
    if until.is_none() && nav_snapshots.iter().all(|s| s.is_some()) {
        // For each synced entry whose PR exists and is reachable, decide whether
        // to create/update/delete the managed nav comment based on:
        //   - the stack_nav_comments setting
        //   - the total stack size
        //   - the PR's state (open/draft vs merged/closed)
        //
        // We render the nav body with `is_current = true` on the entry being
        // processed, so each PR's comment highlights the reader's location.
        let setting_enabled = config.get_stack_nav_comments();
        let stack_entry_count = entries_to_sync.len();
        let number_prefix = provider.pr_number_prefix();

        // Collect the (pr_number, index) pairs once — used to render each
        // per-PR body with a different `is_current` flag.
        let all_entries: Vec<(u64, usize)> = nav_snapshots
            .iter()
            .enumerate()
            .filter_map(|(i, s)| s.as_ref().map(|snap| (snap.pr_number, i)))
            .collect();

        for (i, snap) in nav_snapshots.iter().enumerate() {
            let snap = match snap {
                Some(s) => s,
                None => continue,
            };

            // Check for an existing managed comment once per PR.
            let existing = match provider.find_managed_comment(snap.pr_number) {
                Ok(v) => v,
                Err(e) => {
                    if !json && !jsonl {
                        println!(
                            "{} Could not list comments on {} {}{}: {}",
                            style("Warning:").yellow(),
                            provider.pr_label(),
                            number_prefix,
                            snap.pr_number,
                            e
                        );
                    }
                    if json || jsonl {
                        if let Some(entry_json) = json_entries.get_mut(snap.json_index) {
                            entry_json.nav_comment_action = Some("error".to_string());
                        }
                    }
                    continue;
                }
            };

            let decision = stack_nav::decide_action(stack_nav::NavDecisionInput {
                setting_enabled,
                stack_entry_count,
                pr_state: snap.pr_state,
                has_existing_comment: existing.is_some(),
            });
            let expected_head = stack
                .entry_branch_name(&entries_to_sync[i])
                .expect("synced entries have GG IDs");
            let expected_base =
                compute_target_branch(i, &stack.base, entries_to_sync, &entry_is_closed, &stack);

            let action_result: Option<&str> = match decision {
                stack_nav::NavAction::Skip => None,
                stack_nav::NavAction::Upsert => {
                    // Render body with `is_current = true` for this entry's position.
                    let nav_entries: Vec<stack_nav::StackNavEntry> = all_entries
                        .iter()
                        .map(|(n, j)| stack_nav::StackNavEntry {
                            pr_number: *n,
                            is_current: *j == i,
                        })
                        .collect();
                    let body = stack_nav::render(&stack.name, &nav_entries, number_prefix);

                    let result = match existing {
                        Some(ref c) if c.body == body => Some("unchanged"),
                        Some(ref c) => {
                            segment.finish_on_error(
                                &repo,
                                &config,
                                authorize_review_mutation(
                                    &provider,
                                    snap.pr_number,
                                    &expected_head,
                                    &expected_base,
                                ),
                            )?;
                            let update_result =
                                execute_review_edit(&mut segment, &repo, &config, || {
                                    provider.update_pr_comment(snap.pr_number, c.id, &body)
                                })?;
                            let update_result =
                                segment.finish_result(&repo, &config, update_result);
                            if let Err(mut e) = update_result {
                                if let Some(s) = streamer.as_mut() {
                                    e = preserve_error_on_emit(
                                        s.try_emit(&SyncStreamingResponse {
                                            version: OUTPUT_VERSION,
                                            command: "sync".to_string(),
                                            event: SyncStreamingEvent::NavComment {
                                                position: snap.json_index + 1,
                                                pr_number: snap.pr_number,
                                                action: "error".to_string(),
                                                error: Some(e.to_string()),
                                            },
                                        }),
                                        e,
                                        "Output stream closed after navigation comment update error; sync aborted.",
                                    );
                                }
                                return Err(e);
                            }
                            Some("updated")
                        }
                        None => {
                            segment.finish_on_error(
                                &repo,
                                &config,
                                authorize_review_mutation(
                                    &provider,
                                    snap.pr_number,
                                    &expected_head,
                                    &expected_base,
                                ),
                            )?;
                            let create_result =
                                execute_review_edit(&mut segment, &repo, &config, || {
                                    provider.create_pr_comment(snap.pr_number, &body)
                                })?;
                            let create_result =
                                segment.finish_result(&repo, &config, create_result);
                            if let Err(mut e) = create_result {
                                if let Some(s) = streamer.as_mut() {
                                    e = preserve_error_on_emit(
                                        s.try_emit(&SyncStreamingResponse {
                                            version: OUTPUT_VERSION,
                                            command: "sync".to_string(),
                                            event: SyncStreamingEvent::NavComment {
                                                position: snap.json_index + 1,
                                                pr_number: snap.pr_number,
                                                action: "error".to_string(),
                                                error: Some(e.to_string()),
                                            },
                                        }),
                                        e,
                                        "Output stream closed after navigation comment creation error; sync aborted.",
                                    );
                                }
                                return Err(e);
                            }
                            Some("created")
                        }
                    };
                    if let Some(s) = streamer.as_mut() {
                        segment.finish_emit(
                            &repo,
                            &config,
                            s.try_emit(&SyncStreamingResponse {
                                version: OUTPUT_VERSION,
                                command: "sync".to_string(),
                                event: SyncStreamingEvent::NavComment {
                                    position: snap.json_index + 1,
                                    pr_number: snap.pr_number,
                                    action: result.unwrap_or("skip").to_string(),
                                    error: None,
                                },
                            }),
                            "Output stream closed after navigation comment; sync aborted.",
                        )?;
                    }
                    result
                }
                stack_nav::NavAction::Delete => {
                    let result = match existing {
                        Some(c) => {
                            segment.finish_on_error(
                                &repo,
                                &config,
                                authorize_review_mutation(
                                    &provider,
                                    snap.pr_number,
                                    &expected_head,
                                    &expected_base,
                                ),
                            )?;
                            let delete_result =
                                execute_review_edit(&mut segment, &repo, &config, || {
                                    provider.delete_pr_comment(snap.pr_number, c.id)
                                })?;
                            let delete_result =
                                segment.finish_result(&repo, &config, delete_result);
                            if let Err(mut e) = delete_result {
                                if let Some(s) = streamer.as_mut() {
                                    e = preserve_error_on_emit(
                                        s.try_emit(&SyncStreamingResponse {
                                            version: OUTPUT_VERSION,
                                            command: "sync".to_string(),
                                            event: SyncStreamingEvent::NavComment {
                                                position: snap.json_index + 1,
                                                pr_number: snap.pr_number,
                                                action: "error".to_string(),
                                                error: Some(e.to_string()),
                                            },
                                        }),
                                        e,
                                        "Output stream closed after navigation comment deletion error; sync aborted.",
                                    );
                                }
                                return Err(e);
                            }
                            Some("deleted")
                        }
                        None => None,
                    };
                    if let Some(s) = streamer.as_mut() {
                        segment.finish_emit(
                            &repo,
                            &config,
                            s.try_emit(&SyncStreamingResponse {
                                version: OUTPUT_VERSION,
                                command: "sync".to_string(),
                                event: SyncStreamingEvent::NavComment {
                                    position: snap.json_index + 1,
                                    pr_number: snap.pr_number,
                                    action: result.unwrap_or("skip").to_string(),
                                    error: None,
                                },
                            }),
                            "Output stream closed after navigation comment; sync aborted.",
                        )?;
                    }
                    result
                }
            };

            if let Some(action) = action_result {
                if json || jsonl {
                    if let Some(entry_json) = json_entries.get_mut(snap.json_index) {
                        entry_json.nav_comment_action = Some(action.to_string());
                    }
                }
            }
        }
    } // end nav-comment reconcile

    // Save updated config
    if let Err(error) = config.save(git_dir) {
        return segment.finish_result(&repo, &config, Err(error));
    }
    segment.finish(&repo, &config)?;

    if json || jsonl {
        print_sync_result(&partial.result, json, jsonl)?;
    } else {
        println!();
        println!(
            "{} Synced {} commits",
            style("OK").green().bold(),
            entries_to_sync.len()
        );
    }

    Ok(())
}

/// Print a finished sync: the `sync` object, or the final JSONL `summary`.
fn print_sync_result(result: &SyncResultJson, json: bool, jsonl: bool) -> Result<()> {
    if json {
        print_json(&SyncResponse {
            version: OUTPUT_VERSION,
            sync: result.clone(),
        });
    } else if jsonl {
        StreamingJson::new()
            .try_emit(&SyncStreamingResponse {
                version: OUTPUT_VERSION,
                command: "sync".to_string(),
                event: SyncStreamingEvent::summary(result.clone()),
            })
            .map_err(|_| GgError::Other("Output stream closed before sync summary.".to_string()))?;
    }
    Ok(())
}

fn sync_end_position(
    stack: &Stack,
    selected: Option<&crate::stack::StackEntry>,
    skipped: usize,
    initial_len: usize,
) -> Result<usize> {
    let Some(selected) = selected else {
        return Ok(stack.len());
    };
    if selected.position <= skipped || stack.is_empty() {
        return Ok(0);
    }
    let mut matches = stack.entries.iter().filter(|entry| {
        entry.oid == selected.oid || (selected.gg_id.is_some() && entry.gg_id == selected.gg_id)
    });
    match (matches.next(), matches.next()) {
        (Some(entry), None) => Ok(entry.position),
        // Lint and rebase preserve order, but can change every untagged SHA.
        // Only use the original position if no other entry was dropped.
        (None, None) if selected.gg_id.is_none() && stack.len() == initial_len - skipped => {
            Ok(selected.position - skipped)
        }
        _ => Err(GgError::Other(format!(
            "Cannot identify --until entry {} after updating the stack; inspect `gg ls` and retry.",
            selected.short_sha
        ))),
    }
}

fn restore_sync_start_position(
    repo: &Repository,
    start_branch: Option<&str>,
    start_head: git2::Oid,
    json: bool,
    jsonl: bool,
) -> Result<()> {
    if !json && !jsonl {
        println!(
            "{} Restoring repository to pre-sync state...",
            style("→").cyan()
        );
    }

    if let Some(branch) = start_branch {
        let branch_ref = format!("refs/heads/{}", branch);
        let mut reference = repo.find_reference(&branch_ref)?;
        reference.set_target(start_head, "gg sync: restore after lint failure")?;
        git::checkout_branch(repo, branch)?;
    } else {
        let commit = repo.find_commit(start_head)?;
        git::checkout_commit(repo, &commit)?;
    }

    if !json && !jsonl {
        println!("{} Repository restored", style("OK").green());
    }

    Ok(())
}

fn build_pr_payload(
    title: &str,
    description: Option<String>,
    stack_name: &str,
    short_sha: &str,
    template: Option<&str>,
) -> (String, String) {
    let body = match template {
        Some(tmpl) => {
            // Use template with placeholders
            let ctx = TemplateContext {
                description: description.as_deref(),
                stack_name,
                commit_sha: short_sha,
                title,
            };
            template::render_template(tmpl, &ctx)
        }
        None => {
            // Default behavior: use description or fallback
            let fallback = format!("Part of stack `{}`\n\nCommit: {}", stack_name, short_sha);
            description.unwrap_or(fallback)
        }
    };
    (title.to_string(), body)
}

fn is_wip_or_draft_prefix(title: &str) -> bool {
    let t = title.trim_start();
    let lower = t.to_ascii_lowercase();
    lower.starts_with("wip:") || lower.starts_with("draft:")
}

fn clean_title(title: &str) -> String {
    let trimmed = title.trim();
    trimmed.strip_suffix('.').unwrap_or(trimmed).to_string()
}

fn description_with_replacement_note(
    description: &str,
    provider: &Provider,
    old_pr_number: u64,
) -> String {
    format!(
        "{}\n\nReplaces {} {}{} because the source branch changed after `gg unstack`.",
        description,
        provider.pr_label(),
        provider.pr_number_prefix(),
        old_pr_number
    )
}

/// Read a mapped review before the main loop mutates anything.
///
/// Only the source decides whether the review is this entry's: a review whose
/// source is not a branch gg owns for the entry is someone else's, and sync
/// stops. The target is free; the main loop retargets it to the computed base.
fn classify_review_for_sync(
    provider: &Provider,
    config: &Config,
    number: u64,
    entry_branch: &str,
) -> Result<crate::provider::PrInfo> {
    let info = provider.get_pr_info(number)?;
    if info.number != number
        || !(review_source_is_ours(&info, entry_branch)
            || review_moved_by_unstack(config, &info, entry_branch))
    {
        return Err(GgError::Other(format!(
            "Review {number} does not have the expected source branch {entry_branch} (found {}); sync stopped.",
            info.head_branch.as_deref().unwrap_or("none")
        )));
    }
    if matches!(
        info.state,
        crate::provider::PrState::Merged | crate::provider::PrState::Closed
    ) {
        return Ok(info);
    }
    if !matches!(
        info.state,
        crate::provider::PrState::Open | crate::provider::PrState::Draft
    ) || info.base_branch.is_none()
    {
        return Err(GgError::Other(format!(
            "Review {number} is not open at an identifiable source and target; sync stopped."
        )));
    }
    Ok(info)
}

/// True when the review's source is `entry_branch`, the entry branch gg owns.
fn review_source_is_ours(info: &crate::provider::PrInfo, entry_branch: &str) -> bool {
    info.head_branch.as_deref() == Some(entry_branch)
}

/// True when the review's source is the branch this entry had before
/// `gg unstack` moved it: the same user and GG-ID on a stack gg still records,
/// which no longer maps that entry. Its review is replaced on the new branch.
fn review_moved_by_unstack(
    config: &Config,
    info: &crate::provider::PrInfo,
    entry_branch: &str,
) -> bool {
    let Some((user, stack, entry_id)) = git::parse_entry_branch(entry_branch) else {
        return false;
    };
    let Some((source_user, source_stack, source_id)) = info
        .head_branch
        .as_deref()
        .and_then(git::parse_entry_branch)
    else {
        return false;
    };
    let (Some(entry_id), Some(source_id)) = (
        git::normalize_gg_id(&entry_id),
        git::normalize_gg_id(&source_id),
    ) else {
        return false;
    };
    source_user == user
        && source_stack != stack
        && source_id == entry_id
        && config
            .get_stack(&source_stack)
            .is_some_and(|old_stack| !old_stack.mrs.contains_key(&source_id))
}

/// Run one of sync's review edits (title, body or base, or a nav comment's
/// create, update or delete) as a convergent change: the executor writes
/// today's barrier (`ensure_started`, then `mark_remote_before_attempt`) and
/// then makes the edit. The outer error is a failed barrier, which the caller
/// returns bare as it always has; the inner result is the edit's own,
/// unchanged.
fn execute_review_edit<T>(
    segment: &mut SyncSegment,
    repo: &Repository,
    config: &Config,
    edit: impl FnOnce() -> Result<T>,
) -> Result<Result<T>> {
    let mut barrier_failed = false;
    let result = crate::executor::execute_convergent(edit, |_| None, &mut |_| {
        let barrier = segment
            .ensure_started(repo, config)
            .and_then(|()| segment.mark_remote_before_attempt());
        barrier_failed = barrier.is_err();
        barrier
    });
    match result {
        Err(error) if barrier_failed => Err(error),
        result => Ok(result),
    }
}

fn authorize_review_mutation(
    provider: &Provider,
    number: u64,
    expected_head: &str,
    expected_base: &str,
) -> Result<crate::provider::PrInfo> {
    crate::review_creation::review_mutation_refusal(provider, number, expected_head, expected_base)?
        .map_err(GgError::Other)
}

fn mismatched_pr_head_branch<'a>(
    pr_info: Option<&'a crate::provider::PrInfo>,
    entry_branch: &str,
) -> Option<&'a str> {
    pr_info
        .and_then(|info| info.head_branch.as_deref())
        .filter(|head_branch| *head_branch != entry_branch)
}

/// Preserve an existing GitLab MR's draft status when replacing its title.
fn ensure_draft_prefix_for_gitlab(
    title: &str,
    current_title: &str,
    provider: &Provider,
    is_draft: bool,
) -> String {
    if !is_draft || !matches!(provider, Provider::GitLab) || gitlab_draft_prefix(title).is_some() {
        return title.to_string();
    }

    let prefix = gitlab_draft_prefix(current_title).unwrap_or("Draft:");
    format!("{prefix} {title}")
}

fn gitlab_draft_prefix(title: &str) -> Option<&str> {
    let title = title.trim_start();
    ["Draft:", "[Draft]", "(Draft)"]
        .into_iter()
        .find_map(|prefix| {
            title
                .get(..prefix.len())
                .filter(|candidate| candidate.eq_ignore_ascii_case(prefix))
        })
}

/// Create a branch pointing to a specific entry's commit
fn create_entry_branch(
    repo: &Repository,
    _stack: &Stack,
    entry: &crate::stack::StackEntry,
    branch_name: &str,
) -> Result<()> {
    let commit = repo.find_commit(entry.oid)?;

    // Delete existing branch if it exists
    if let Ok(mut branch) = repo.find_branch(branch_name, git2::BranchType::Local) {
        branch.delete()?;
    }

    // Create new branch at commit
    repo.branch(branch_name, &commit, true)?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        build_pr_payload, clean_title, compute_target_branch, description_with_replacement_note,
        ensure_draft_prefix_for_gitlab, github_stack_preflight_skip, is_wip_or_draft_prefix,
        mismatched_pr_head_branch, preserve_error_on_emit, replacement_closing_comment,
        review_moved_by_unstack, review_source_is_ours, suspend_sync_progress, sync_progress_bar,
        SyncSegment,
    };
    use crate::config::{Config, GithubStacksIntegration};
    use crate::git;
    use crate::github_stacks::{GithubStackReason, GithubStackSyncResult};
    use crate::operations::{OperationRecord, OperationStatus, RemoteEffect};
    use crate::output::{
        SyncEntryResultJson, SyncMetadataJson, SyncResponse, SyncResultJson, OUTPUT_VERSION,
    };
    use indicatif::{ProgressDrawTarget, TermLike};
    use std::fs;
    use std::io;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::thread;
    use std::time::{Duration, Instant};

    #[derive(Debug)]
    struct FlushCountingTerm {
        flush_count: Arc<AtomicUsize>,
    }

    #[test]
    fn output_failure_preserves_primary_and_finalization_errors() {
        let primary = crate::error::GgError::Other(
            "mutation failed; additionally failed to finalize sync operation: finalize failed"
                .to_string(),
        );
        let error = preserve_error_on_emit(
            Err(io::Error::new(io::ErrorKind::BrokenPipe, "closed")),
            primary,
            "Output stream closed while reporting mutation failure.",
        );

        assert_eq!(
            error.to_string(),
            "mutation failed; additionally failed to finalize sync operation: finalize failed; additionally Output stream closed while reporting mutation failure."
        );
    }

    #[test]
    fn failed_prune_checkpoint_cannot_be_committed_from_segment_memory() {
        let temp = tempfile::tempdir().unwrap();
        let repo = git2::Repository::init(temp.path()).unwrap();
        let config = Config::default();
        let mut segment = SyncSegment::new();
        segment.ensure_started(&repo, &config).unwrap();
        let operation_id = segment.guard_mut().id().to_string();
        let blocked_tmp = repo
            .path()
            .join("gg/operations")
            .join(format!("{operation_id}.json.tmp"));
        fs::create_dir(&blocked_tmp).unwrap();

        let result = segment.record_remote_effect_durable(RemoteEffect::BranchDeleted {
            remote: "origin".to_string(),
            branch: "testuser/stack--c-1111111".to_string(),
            prior_oid: Some("1111111111111111111111111111111111111111".to_string()),
        });
        assert!(result.is_err(), "blocked checkpoint unexpectedly succeeded");

        fs::remove_dir(blocked_tmp).unwrap();
        segment.finish(&repo, &config).unwrap();
        let record: OperationRecord = serde_json::from_slice(
            &fs::read(
                repo.path()
                    .join("gg/operations")
                    .join(format!("{operation_id}.json")),
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(record.status, OperationStatus::Committed);
        assert!(
            record.remote_effects.is_empty(),
            "a failed durable checkpoint leaked into finalization"
        );
        assert!(!record.touched_remote);
    }

    impl TermLike for FlushCountingTerm {
        fn width(&self) -> u16 {
            80
        }

        fn move_cursor_up(&self, _n: usize) -> io::Result<()> {
            Ok(())
        }

        fn move_cursor_down(&self, _n: usize) -> io::Result<()> {
            Ok(())
        }

        fn move_cursor_right(&self, _n: usize) -> io::Result<()> {
            Ok(())
        }

        fn move_cursor_left(&self, _n: usize) -> io::Result<()> {
            Ok(())
        }

        fn write_line(&self, _s: &str) -> io::Result<()> {
            Ok(())
        }

        fn write_str(&self, _s: &str) -> io::Result<()> {
            Ok(())
        }

        fn clear_line(&self) -> io::Result<()> {
            Ok(())
        }

        fn flush(&self) -> io::Result<()> {
            self.flush_count.fetch_add(1, Ordering::Relaxed);
            Ok(())
        }
    }

    #[test]
    fn sync_progress_bar_keeps_rendering_without_progress_updates() {
        let flush_count = Arc::new(AtomicUsize::new(0));
        let draw_target = ProgressDrawTarget::term_like(Box::new(FlushCountingTerm {
            flush_count: flush_count.clone(),
        }));
        let progress_bar = sync_progress_bar(1, draw_target);
        progress_bar.set_message("Processing abc1234...");
        let initial_flush_count = flush_count.load(Ordering::Relaxed);
        let deadline = Instant::now() + Duration::from_secs(1);

        while flush_count.load(Ordering::Relaxed) == initial_flush_count
            && Instant::now() < deadline
        {
            thread::sleep(Duration::from_millis(10));
        }

        let redrew_while_idle = flush_count.load(Ordering::Relaxed) > initial_flush_count;
        progress_bar.finish_and_clear();
        assert!(
            redrew_while_idle,
            "the spinner did not redraw while sync work was idle"
        );
    }

    #[test]
    fn sync_progress_bar_pauses_rendering_during_interactive_output() {
        let flush_count = Arc::new(AtomicUsize::new(0));
        let draw_target = ProgressDrawTarget::term_like(Box::new(FlushCountingTerm {
            flush_count: flush_count.clone(),
        }));
        let progress_bar = sync_progress_bar(1, draw_target);
        progress_bar.set_message("Processing abc1234...");

        let flushes_while_suspended = suspend_sync_progress(&progress_bar, || {
            let initial_flush_count = flush_count.load(Ordering::Relaxed);
            thread::sleep(Duration::from_millis(250));
            flush_count.load(Ordering::Relaxed) - initial_flush_count
        });

        progress_bar.finish_and_clear();
        assert_eq!(
            flushes_while_suspended, 0,
            "the spinner redrew while interactive output owned the terminal"
        );
    }

    #[test]
    fn test_get_remote_branch_oid() {
        // This is a simple unit test for the new function
        // Integration tests for the full sync flow exist in tests/integration_tests.rs
        use git2::Repository;

        // Create a temporary test repo
        let temp_dir = tempfile::tempdir().unwrap();
        let repo = Repository::init(temp_dir.path()).unwrap();

        // Non-existent remote branch should return None
        let result = git::get_remote_branch_oid(&repo, "non-existent-branch");
        assert!(result.is_none());
    }

    #[test]
    fn test_build_pr_payload_prefers_description() {
        let (title, description) = build_pr_payload(
            "Add feature",
            Some("Details here".to_string()),
            "stack",
            "abc123",
            None,
        );
        assert_eq!(title, "Add feature");
        assert_eq!(description, "Details here");
    }

    #[test]
    fn test_build_pr_payload_falls_back_without_description() {
        let (title, description) = build_pr_payload("Add feature", None, "stack", "abc123", None);
        assert_eq!(title, "Add feature");
        assert_eq!(description, "Part of stack `stack`\n\nCommit: abc123");
    }

    #[test]
    fn test_clean_title_trims_trailing_period() {
        assert_eq!(clean_title("Add feature."), "Add feature");
        assert_eq!(clean_title("Add feature"), "Add feature");
        assert_eq!(clean_title(" Add feature. "), "Add feature");
    }

    #[test]
    fn test_is_wip_or_draft_prefix_case_insensitive() {
        assert!(is_wip_or_draft_prefix("WIP: something"));
        assert!(is_wip_or_draft_prefix("wip: something"));
        assert!(is_wip_or_draft_prefix("Draft: something"));
        assert!(is_wip_or_draft_prefix("draft: something"));
        assert!(is_wip_or_draft_prefix("   DRAFT: leading spaces"));
        assert!(!is_wip_or_draft_prefix("Not wip: prefix"));
        assert!(!is_wip_or_draft_prefix("WIP something"));
    }

    #[test]
    fn test_build_pr_payload_description_should_not_contain_gg_id() {
        // The description passed to build_pr_payload should already be filtered
        // by get_commit_description (which uses strip_gg_id_from_message internally).
        // This test documents that expectation - the caller is responsible for
        // passing a clean description without any GG-ID trailers.
        let clean_description = "This is the body.\n\nMore details about the change.";
        let (_, description) = build_pr_payload(
            "Add feature",
            Some(clean_description.to_string()),
            "stack",
            "abc123",
            None,
        );
        // Verify the description is passed through unchanged
        assert_eq!(description, clean_description);
        // And confirm no GG-ID trailer is present (which would indicate a bug in the caller)
        assert!(!description.contains("GG-ID:"));
    }

    #[test]
    fn test_build_pr_payload_with_template() {
        let template =
            "# {{title}}\n\n{{description}}\n\n---\nStack: {{stack_name}} | Commit: {{commit_sha}}";
        let (title, description) = build_pr_payload(
            "Add feature",
            Some("This is the description".to_string()),
            "my-stack",
            "abc1234",
            Some(template),
        );
        assert_eq!(title, "Add feature");
        assert_eq!(
            description,
            "# Add feature\n\nThis is the description\n\n---\nStack: my-stack | Commit: abc1234"
        );
    }

    #[test]
    fn test_build_pr_payload_with_template_no_description() {
        let template = "## {{title}}\n\n{{description}}\n\nPart of `{{stack_name}}`";
        let (title, description) =
            build_pr_payload("Fix bug", None, "bugfix", "def5678", Some(template));
        assert_eq!(title, "Fix bug");
        // {{description}} should be replaced with empty string when None
        assert_eq!(description, "## Fix bug\n\n\n\nPart of `bugfix`");
    }

    #[test]
    fn test_build_pr_payload_template_overrides_default_behavior() {
        // When template is provided, it should be used even if description is None
        // (instead of the default fallback)
        let template = "Custom: {{title}}";
        let (_, description) = build_pr_payload("Test", None, "stack", "abc", Some(template));
        assert_eq!(description, "Custom: Test");
        // Should NOT contain the default fallback
        assert!(!description.contains("Part of stack"));
    }

    #[test]
    fn test_ensure_draft_prefix_for_gitlab_adds_prefix() {
        use crate::provider::Provider;
        // GitLab + draft = should add prefix
        assert_eq!(
            ensure_draft_prefix_for_gitlab("Add feature", "Old title", &Provider::GitLab, true),
            "Draft: Add feature"
        );
    }

    #[test]
    fn test_ensure_draft_prefix_for_gitlab_no_double_add() {
        use crate::provider::Provider;
        for prefix in ["Draft:", "draft:", "DRAFT:", "[Draft]", "(Draft)"] {
            let title = format!("{prefix} Add feature");
            assert_eq!(
                ensure_draft_prefix_for_gitlab(&title, "Draft: Old title", &Provider::GitLab, true),
                title
            );
        }
    }

    #[test]
    fn test_ensure_draft_prefix_for_gitlab_non_draft() {
        use crate::provider::Provider;
        // GitLab + not draft = no prefix
        assert_eq!(
            ensure_draft_prefix_for_gitlab("Add feature", "Old title", &Provider::GitLab, false),
            "Add feature"
        );
    }

    #[test]
    fn test_ensure_draft_prefix_for_github_unchanged() {
        use crate::provider::Provider;
        // GitHub doesn't use title prefix for draft, so should be unchanged
        assert_eq!(
            ensure_draft_prefix_for_gitlab("Add feature", "Old title", &Provider::GitHub, true),
            "Add feature"
        );
        assert_eq!(
            ensure_draft_prefix_for_gitlab("Add feature", "Old title", &Provider::GitHub, false),
            "Add feature"
        );
    }

    #[test]
    fn test_ensure_draft_prefix_with_whitespace() {
        use crate::provider::Provider;
        // Should handle leading whitespace in draft prefix check
        assert_eq!(
            ensure_draft_prefix_for_gitlab(
                "  Draft: Add feature",
                "Old title",
                &Provider::GitLab,
                true
            ),
            "  Draft: Add feature"
        );
    }

    #[test]
    fn test_build_pr_payload_wrapped_in_managed_markers() {
        use crate::managed_body;

        let (_, description) = build_pr_payload(
            "Add feature",
            Some("Details here".to_string()),
            "stack",
            "abc123",
            None,
        );
        let wrapped = managed_body::wrap(&description);
        assert!(wrapped.starts_with("<!-- gg:managed:start -->"));
        assert!(wrapped.ends_with("<!-- gg:managed:end -->"));
        assert!(wrapped.contains("Details here"));

        // Simulate user editing the PR body around the managed block
        let user_edited = format!(
            "## Checklist\n- [x] Tests pass\n- [ ] Docs updated\n\n{}\n\n## Notes\nReviewer comments here",
            wrapped
        );

        // Re-sync with updated description preserves user edits
        let (_, new_description) = build_pr_payload(
            "Add feature v2",
            Some("Updated details".to_string()),
            "stack",
            "abc123",
            None,
        );
        let result = managed_body::replace_managed(&user_edited, &new_description).unwrap();
        assert!(result.contains("- [x] Tests pass"));
        assert!(result.contains("- [ ] Docs updated"));
        assert!(result.contains("Reviewer comments here"));
        assert!(result.contains("Updated details"));
        assert!(!result.contains("Details here"));
    }

    #[test]
    fn test_description_with_replacement_note_mentions_old_pr() {
        use crate::provider::Provider;

        let description =
            description_with_replacement_note("Original body", &Provider::GitHub, 428);

        assert!(description.contains("Original body"));
        assert!(description.contains("Replaces PR #428"));
        assert!(description.contains("source branch changed after `gg unstack`"));
    }

    #[test]
    fn test_mismatched_pr_head_branch_detects_old_stack_head() {
        let info = crate::provider::PrInfo {
            number: 428,
            title: "Test PR".to_string(),
            state: crate::provider::PrState::Open,
            url: "https://example.com/pr/428".to_string(),
            head_branch: Some("testuser/old-stack--c-8b999da".to_string()),
            base_branch: None,
            merge_sha: None,
            draft: false,
            approved: false,
            mergeable: true,
            changes_requested: false,
            detailed_merge_status: None,
            auto_merge: false,
            head_sha: None,
            base_mergeability: crate::provider::BaseMergeability::Unknown,
        };

        assert_eq!(
            mismatched_pr_head_branch(Some(&info), "testuser/new-stack--c-8b999da"),
            Some("testuser/old-stack--c-8b999da")
        );
    }

    #[test]
    fn test_mismatched_pr_head_branch_skips_matching_or_unknown_head() {
        let matching = crate::provider::PrInfo {
            number: 428,
            title: "Test PR".to_string(),
            state: crate::provider::PrState::Open,
            url: "https://example.com/pr/428".to_string(),
            head_branch: Some("testuser/new-stack--c-8b999da".to_string()),
            base_branch: None,
            merge_sha: None,
            draft: false,
            approved: false,
            mergeable: true,
            changes_requested: false,
            detailed_merge_status: None,
            auto_merge: false,
            head_sha: None,
            base_mergeability: crate::provider::BaseMergeability::Unknown,
        };
        let unknown = crate::provider::PrInfo {
            head_branch: None,
            ..matching.clone()
        };

        assert_eq!(
            mismatched_pr_head_branch(Some(&matching), "testuser/new-stack--c-8b999da"),
            None
        );
        assert_eq!(
            mismatched_pr_head_branch(Some(&unknown), "testuser/new-stack--c-8b999da"),
            None
        );
    }

    fn review_with_source(head: &str, base: &str) -> crate::provider::PrInfo {
        crate::provider::PrInfo {
            number: 428,
            title: "Test PR".to_string(),
            state: crate::provider::PrState::Open,
            url: "https://example.com/pr/428".to_string(),
            head_branch: Some(head.to_string()),
            base_branch: Some(base.to_string()),
            merge_sha: None,
            draft: false,
            approved: false,
            mergeable: true,
            changes_requested: false,
            detailed_merge_status: None,
            auto_merge: false,
            head_sha: None,
            base_mergeability: crate::provider::BaseMergeability::Unknown,
        }
    }

    #[test]
    fn review_source_is_ours_ignores_the_target() {
        for base in ["main", "develop", "testuser/stack--c-1111111"] {
            let review = review_with_source("testuser/stack--c-2222222", base);
            assert!(review_source_is_ours(&review, "testuser/stack--c-2222222"));
        }
        let foreign = review_with_source("someone/feature", "main");
        assert!(!review_source_is_ours(
            &foreign,
            "testuser/stack--c-2222222"
        ));
        let unknown = crate::provider::PrInfo {
            head_branch: None,
            ..foreign
        };
        assert!(!review_source_is_ours(
            &unknown,
            "testuser/stack--c-2222222"
        ));
    }

    #[test]
    fn review_moved_by_unstack_accepts_any_target() {
        let mut config = Config::default();
        config.set_mr_for_entry("upper", "c-2222222", 428);
        config.set_mr_for_entry("old-stack", "c-1111111", 427);
        // The target is not evidence either way: a lower stack amended after
        // the unstack leaves no parent relation to check.
        for base in ["testuser/old-stack--c-1111111", "main", "develop"] {
            let review = review_with_source("testuser/old-stack--c-2222222", base);
            assert!(review_moved_by_unstack(
                &config,
                &review,
                "testuser/upper--c-2222222"
            ));
        }
    }

    #[test]
    fn review_moved_by_unstack_requires_a_recorded_old_stack_without_the_entry() {
        let review = review_with_source("testuser/old-stack--c-2222222", "main");
        let mut config = Config::default();
        config.set_mr_for_entry("upper", "c-2222222", 428);
        config.set_mr_for_entry("old-stack", "c-1111111", 427);

        let mut missing_old_stack = config.clone();
        missing_old_stack.remove_stack("old-stack");
        assert!(!review_moved_by_unstack(
            &missing_old_stack,
            &review,
            "testuser/upper--c-2222222"
        ));

        let mut source_still_mapped = config.clone();
        source_still_mapped.set_mr_for_entry("old-stack", "c-2222222", 428);
        assert!(!review_moved_by_unstack(
            &source_still_mapped,
            &review,
            "testuser/upper--c-2222222"
        ));

        for (head, entry) in [
            (
                "otheruser/old-stack--c-2222222",
                "testuser/upper--c-2222222",
            ),
            ("testuser/old-stack--c-3333333", "testuser/upper--c-2222222"),
            ("testuser/upper--c-2222222", "testuser/upper--c-2222222"),
            ("someone/feature", "testuser/upper--c-2222222"),
        ] {
            let review = review_with_source(head, "main");
            assert!(!review_moved_by_unstack(&config, &review, entry), "{head}");
        }
    }

    #[test]
    fn test_replacement_closing_comment_mentions_branches_and_replacement() {
        use crate::provider::Provider;

        let comment = replacement_closing_comment(
            &Provider::GitHub,
            "testuser/old--c-1234567",
            "testuser/new--c-1234567",
            430,
            "https://github.com/org/repo/pull/430",
        );

        assert!(comment.contains("testuser/old--c-1234567"));
        assert!(comment.contains("testuser/new--c-1234567"));
        assert!(comment.contains("#430"));
        assert!(comment.contains("https://github.com/org/repo/pull/430"));
    }

    #[test]
    fn test_build_pr_payload_with_template_wrapped_survives_resync() {
        use crate::managed_body;

        let template = "## {{title}}\n\n{{description}}\n\n---\nStack: {{stack_name}}";
        let (_, description) = build_pr_payload(
            "Fix bug",
            Some("Bug fix description".to_string()),
            "my-stack",
            "def456",
            Some(template),
        );
        let wrapped = managed_body::wrap(&description);

        // User adds checklist before and after
        let body = format!("- [x] Review done\n\n{}\n\n- [ ] Deploy verified", wrapped);

        // Re-sync with new description
        let (_, new_desc) = build_pr_payload(
            "Fix bug v2",
            Some("Updated fix".to_string()),
            "my-stack",
            "def456",
            Some(template),
        );
        let result = managed_body::replace_managed(&body, &new_desc).unwrap();
        assert!(result.contains("- [x] Review done"));
        assert!(result.contains("- [ ] Deploy verified"));
        assert!(result.contains("Fix bug v2"));
        assert!(result.contains("Updated fix"));
    }

    #[test]
    fn test_legacy_body_without_markers_returns_none() {
        use crate::managed_body;

        let legacy_body =
            "This is a PR created before managed markers were introduced.\n\n- [x] Tests pass";
        assert!(managed_body::replace_managed(legacy_body, "New content").is_none());
    }

    #[test]
    fn test_sync_json_response_structure() {
        let github_stack = GithubStackSyncResult::skipped(
            GithubStacksIntegration::Auto,
            GithubStackReason::InsufficientPrs,
            vec![42],
        );
        let response = SyncResponse {
            version: OUTPUT_VERSION,
            sync: SyncResultJson {
                stack: "test-stack".to_string(),
                base: "main".to_string(),
                rebased_before_sync: false,
                warnings: vec![],
                github_stack: Some(github_stack),
                metadata: SyncMetadataJson::default(),
                entries: vec![SyncEntryResultJson {
                    position: 1,
                    sha: "abc1234".to_string(),
                    title: "Add feature".to_string(),
                    gg_id: "c-abc1234".to_string(),
                    branch: "user/test-stack/c-abc1234".to_string(),
                    action: "created".to_string(),
                    pr_number: Some(42),
                    pr_url: Some("https://github.com/org/repo/pull/42".to_string()),
                    draft: false,
                    pushed: true,
                    error: None,
                    nav_comment_action: None,
                }],
                error: None,
            },
        };

        let json_str = serde_json::to_string_pretty(&response).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json_str).unwrap();

        assert_eq!(parsed["version"], OUTPUT_VERSION);
        assert_eq!(parsed["sync"]["stack"], "test-stack");
        assert_eq!(parsed["sync"]["base"], "main");
        assert_eq!(parsed["sync"]["rebased_before_sync"], false);
        assert!(parsed["sync"]["warnings"].is_array());
        assert_eq!(parsed["sync"]["github_stack"]["reason"], "insufficient_prs");
        assert!(parsed["sync"]["entries"].is_array());

        let entry = &parsed["sync"]["entries"][0];
        assert_eq!(entry["position"], 1);
        assert_eq!(entry["action"], "created");
        assert_eq!(entry["pr_number"], 42);
        assert_eq!(entry["pushed"], true);
        assert!(entry["error"].is_null());
    }

    #[test]
    fn github_stack_preflight_off_is_disabled() {
        let result =
            github_stack_preflight_skip(GithubStacksIntegration::Off, None, &[41, 42], false)
                .unwrap();
        assert_eq!(result.reason, Some(GithubStackReason::Disabled));
    }

    #[test]
    fn github_stack_preflight_partial_sync_skips_before_backend() {
        let result =
            github_stack_preflight_skip(GithubStacksIntegration::Auto, Some("2"), &[41, 42], false)
                .unwrap();
        assert_eq!(result.reason, Some(GithubStackReason::PartialSync));
    }

    #[test]
    fn github_stack_preflight_unresolved_prs_skip_before_insufficient_prs() {
        let result =
            github_stack_preflight_skip(GithubStacksIntegration::Auto, None, &[41], true).unwrap();
        assert_eq!(result.reason, Some(GithubStackReason::UnresolvedPrs));
    }

    #[test]
    fn github_stack_preflight_fewer_than_two_active_prs_is_insufficient() {
        let result =
            github_stack_preflight_skip(GithubStacksIntegration::Auto, None, &[41], false).unwrap();
        assert_eq!(result.reason, Some(GithubStackReason::InsufficientPrs));
    }

    // --- Tests for compute_target_branch (walk-back algorithm) ---

    fn make_test_stack(entries: Vec<crate::stack::StackEntry>) -> crate::stack::Stack {
        crate::stack::Stack {
            name: "test-stack".to_string(),
            username: "user".to_string(),
            base: "main".to_string(),
            entries,
            current_position: None,
        }
    }

    fn make_test_entry(gg_id: &str) -> crate::stack::StackEntry {
        crate::stack::StackEntry {
            oid: git2::Oid::ZERO_SHA1,
            short_sha: "abc1234".to_string(),
            title: "Test entry".to_string(),
            gg_id: Some(gg_id.to_string()),
            gg_parent: None,
            mr_number: None,
            mr_state: None,
            approved: false,
            ci_status: None,
            position: 1,
            in_merge_train: false,
            merge_train_position: None,
            auto_merge: false,
            changes_requested: false,
            mergeable: false,
        }
    }

    #[test]
    fn test_compute_target_branch_first_entry_targets_base() {
        let entries = vec![make_test_entry("c-aaa1111")];
        let stack = make_test_stack(entries.clone());
        let closed = vec![false];
        let result = compute_target_branch(0, "main", &entries, &closed, &stack);
        assert_eq!(result, "main");
    }

    #[test]
    fn test_compute_target_branch_targets_previous_when_open() {
        let entries = vec![make_test_entry("c-aaa1111"), make_test_entry("c-bbb2222")];
        let stack = make_test_stack(entries.clone());
        let closed = vec![false];
        let result = compute_target_branch(1, "main", &entries, &closed, &stack);
        // Should target the branch for entries[0]
        let expected = stack.entry_branch_name(&entries[0]).unwrap();
        assert_eq!(result, expected);
    }

    #[test]
    fn test_compute_target_branch_skips_merged_predecessor() {
        let entries = vec![make_test_entry("c-aaa1111"), make_test_entry("c-bbb2222")];
        let stack = make_test_stack(entries.clone());
        // entries[0] is merged
        let closed = vec![true];
        let result = compute_target_branch(1, "main", &entries, &closed, &stack);
        // All predecessors merged → falls back to base
        assert_eq!(result, "main");
    }

    #[test]
    fn test_compute_target_branch_skips_multiple_merged_predecessors() {
        let entries = vec![
            make_test_entry("c-aaa1111"),
            make_test_entry("c-bbb2222"),
            make_test_entry("c-ccc3333"),
        ];
        let stack = make_test_stack(entries.clone());
        // entries[0] and entries[1] are both merged
        let closed = vec![true, true];
        let result = compute_target_branch(2, "main", &entries, &closed, &stack);
        assert_eq!(result, "main");
    }

    #[test]
    fn test_compute_target_branch_finds_nearest_open_ancestor() {
        let entries = vec![
            make_test_entry("c-aaa1111"),
            make_test_entry("c-bbb2222"),
            make_test_entry("c-ccc3333"),
        ];
        let stack = make_test_stack(entries.clone());
        // entries[0] is open, entries[1] is merged
        let closed = vec![false, true];
        let result = compute_target_branch(2, "main", &entries, &closed, &stack);
        // Should skip entries[1] (merged) and target entries[0]
        let expected = stack.entry_branch_name(&entries[0]).unwrap();
        assert_eq!(result, expected);
    }
}

/// Max bytes of failed-command output carried on `lint_command_done` events.
const LINT_EVENT_OUTPUT_MAX_BYTES: usize = 8 * 1024;

fn tail_bytes(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_string();
    }
    let mut start = text.len() - max;
    while !text.is_char_boundary(start) {
        start += 1;
    }
    format!("…{}", &text[start..])
}

fn lint_progress_event(event: crate::commands::run::RunProgress) -> SyncStreamingEvent {
    use crate::commands::run::RunProgress as P;
    match event {
        P::Started {
            total_entries,
            commands,
        } => SyncStreamingEvent::LintStarted {
            total_entries,
            commands,
        },
        P::EntryStarted {
            position,
            sha,
            title,
        } => SyncStreamingEvent::LintEntryStarted {
            position,
            sha,
            title,
        },
        P::CommandDone {
            position,
            command,
            passed,
            duration_ms,
            output,
        } => SyncStreamingEvent::LintCommandDone {
            position,
            command,
            passed,
            duration_ms,
            output: output.map(|o| tail_bytes(&o, LINT_EVENT_OUTPUT_MAX_BYTES)),
        },
        P::EntryDone {
            position,
            sha,
            passed,
            amended,
        } => SyncStreamingEvent::LintEntryDone {
            position,
            sha,
            passed,
            amended,
        },
        P::Done { all_passed } => SyncStreamingEvent::LintDone { all_passed },
    }
}

/// Build the sync-abort error, naming the first failing commit and command.
fn lint_failure_message(results: &[crate::output::RunCommitResult]) -> String {
    let detail = results
        .iter()
        .find(|r| !r.passed)
        .map(|r| {
            let cmd = r
                .commands
                .iter()
                .find(|c| !c.passed)
                .map(|c| format!(" (command: {})", c.command))
                .unwrap_or_default();
            format!(": first failure at [{}] {}{}", r.position, r.sha, cmd)
        })
        .unwrap_or_default();
    format!(
        "Lint failed for one or more commits{}. Sync aborted; repository restored to its original state.",
        detail
    )
}

#[cfg(test)]
mod lint_event_tests {
    use super::*;
    use crate::output::{RunCommandResult, RunCommitResult};

    #[test]
    fn tail_bytes_keeps_tail_on_char_boundary() {
        assert_eq!(tail_bytes("abc", 10), "abc");
        assert_eq!(tail_bytes("abcdef", 3), "…def");
        assert_eq!(tail_bytes("aéé", 3), "…é");
    }

    #[test]
    fn failure_message_names_commit_and_command() {
        let results = vec![
            RunCommitResult {
                position: 1,
                sha: "aaa".into(),
                title: "t".into(),
                passed: true,
                commands: vec![],
            },
            RunCommitResult {
                position: 2,
                sha: "bbb".into(),
                title: "t".into(),
                passed: false,
                commands: vec![RunCommandResult {
                    command: "./lint.sh".into(),
                    passed: false,
                    output: None,
                }],
            },
        ];
        let msg = lint_failure_message(&results);
        assert!(msg.starts_with("Lint failed for one or more commits"));
        assert!(msg.contains("[2] bbb"));
        assert!(msg.contains("./lint.sh"));
        assert!(msg.contains("restored"));
    }
}

#[cfg(test)]
mod remote_deletion_intent_tests {
    use super::*;

    const OID: &str = "1111111111111111111111111111111111111111";

    fn intent(branch: &str, landed_review: Option<u64>) -> PendingRemoteBranchDeletion {
        PendingRemoteBranchDeletion {
            remote: "origin".to_string(),
            branch: branch.to_string(),
            expected_oid: OID.to_string(),
            source_operation_id: "op_test".to_string(),
            gitlab_land_authorization: None,
            landed_review,
            landed_entry_oid: None,
            state: RemoteBranchDeletionState::Pending,
        }
    }

    fn test_stack() -> Stack {
        Stack {
            name: "stack".to_string(),
            username: "user".to_string(),
            base: "main".to_string(),
            entries: Vec::new(),
            current_position: None,
        }
    }

    #[test]
    fn sync_reconcile_skips_land_intents() {
        let temp = tempfile::tempdir().unwrap();
        let repo = Repository::init(temp.path()).unwrap();
        let in_stack = "user/stack--c-1111111";
        let left_stack = "user/stack--c-2222222";
        let mut config = Config::default();
        config.push_remote_deletion(&intent(in_stack, Some(41)));
        config.push_remote_deletion(&intent(left_stack, Some(42)));
        config.save(repo.commondir()).unwrap();
        let current: HashSet<String> = [in_stack.to_string()].into_iter().collect();
        let mut checkpoints = 0;

        // No `origin` remote exists: executing either intent would fail at
        // the live-OID lookup, so `Ok` proves neither was executed.
        let deferred = reconcile_pending_remote_entry_deletions(
            &repo,
            None,
            "user",
            "stack",
            &current,
            &mut config,
            |_, _| {
                checkpoints += 1;
                Ok(())
            },
        )
        .expect("land intents must be left to gg clean");

        assert!(deferred.is_empty(), "{deferred:?}");
        assert_eq!(checkpoints, 0);
        let expected = vec![intent(in_stack, Some(41)), intent(left_stack, Some(42))];
        assert_eq!(config.remote_deletions(), expected);
        let reloaded = Config::load(repo.commondir()).unwrap();
        assert_eq!(reloaded.remote_deletions(), expected);
    }

    #[test]
    fn has_pending_remote_entry_deletion_ignores_land_intents() {
        let stack = test_stack();
        let mut config = Config::default();
        config.push_remote_deletion(&intent("user/stack--c-1111111", Some(41)));
        assert!(!has_pending_remote_entry_deletion(&config, &stack));

        config.push_remote_deletion(&intent("user/stack--c-2222222", None));
        assert!(has_pending_remote_entry_deletion(&config, &stack));
    }

    #[test]
    fn land_intent_deferral_message_names_open_reviews_and_clean() {
        assert_eq!(
            land_intent_deferral_message(&Provider::GitHub, "user/stack--c-1111111", &[7, 9]),
            "Kept remote branch 'user/stack--c-1111111': open PR #7, #9 still targets it. Retarget or close it, then run `gg clean` again; or keep the branch with `gg reconcile --discard-pending`."
        );
        assert_eq!(
            land_intent_deferral_message(&Provider::GitLab, "user/stack--c-1111111", &[3]),
            "Kept remote branch 'user/stack--c-1111111': open MR !3 still targets it. Retarget or close it, then run `gg clean` again; or keep the branch with `gg reconcile --discard-pending`."
        );
    }
}

/// T2-M1 (deviation 6): a close whose attempt cannot be saved after its
/// barrier retracts the barrier before it stops sync.
#[cfg(all(test, unix))]
mod replaced_review_close_save_tests {
    use super::*;
    use crate::config::{ReplacedReview, ReplacementFollowup, ReplacementFollowupPhase};
    use crate::journal::{ChangeState, RemoteChange};
    use crate::operations::{OperationRecord, OperationStatus};
    use std::fs;

    /// A `gh` on `PATH`: `pr view` answers review 41 open from
    /// `u/old--c-1111111` into `main`; every other call is logged and fails.
    struct GhFake {
        _lock: std::sync::MutexGuard<'static, ()>,
        dir: tempfile::TempDir,
        old_path: Option<std::ffi::OsString>,
    }

    impl GhFake {
        fn new() -> Self {
            use std::os::unix::fs::PermissionsExt;
            let lock = crate::PATH_FAKE_LOCK
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let dir = tempfile::tempdir().unwrap();
            let script = format!(
                r#"#!/bin/sh
echo "$*" >> {log}
case "$1 $2" in
  "pr view") echo '{{"number":41,"title":"t","state":"OPEN","url":"https://example.test/41","headRefName":"u/old--c-1111111","baseRefName":"main","isDraft":false,"mergeable":"MERGEABLE","reviews":[]}}';;
  *) echo 'dial tcp: connection refused' >&2; exit 1;;
esac
"#,
                log = dir.path().join("log").display()
            );
            let gh = dir.path().join("gh");
            fs::write(&gh, script).unwrap();
            fs::set_permissions(&gh, fs::Permissions::from_mode(0o755)).unwrap();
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

        fn calls(&self) -> Vec<String> {
            fs::read_to_string(self.dir.path().join("log"))
                .unwrap_or_default()
                .lines()
                .map(str::to_string)
                .collect()
        }
    }

    impl Drop for GhFake {
        fn drop(&mut self) {
            unsafe {
                match self.old_path.take() {
                    Some(path) => std::env::set_var("PATH", path),
                    None => std::env::remove_var("PATH"),
                }
            }
        }
    }

    /// A config owing review 41's close (`close`/planned), saved to `repo`.
    fn owed_close(repo: &Repository) -> (Config, RemoteChange) {
        let mut config = Config::default();
        config
            .get_or_create_stack("s")
            .mrs
            .insert("c-1111111".into(), 50);
        let change = RemoteChange::from((
            "s",
            "c-1111111",
            &ReplacementFollowup {
                provider: "github".into(),
                project: String::new(),
                old: ReplacedReview {
                    number: 41,
                    url: String::new(),
                    source_branch: "u/old--c-1111111".into(),
                    target_branch: "main".into(),
                },
                replacement_number: 50,
                replacement_url: String::new(),
                replacement_source: "u/s--c-1111111".into(),
                replacement_target: "main".into(),
                operation_id: "op_1_create".into(),
                phase: ReplacementFollowupPhase::ClosePending,
            },
        ));
        config.upsert_change(change.clone());
        config.save(repo.commondir()).unwrap();
        (config, change)
    }

    fn gg_dir(repo: &Repository) -> std::path::PathBuf {
        repo.commondir().join("gg")
    }

    fn record(repo: &Repository, operation_id: &str) -> OperationRecord {
        serde_json::from_slice(
            &fs::read(
                gg_dir(repo)
                    .join("operations")
                    .join(format!("{operation_id}.json")),
            )
            .unwrap(),
        )
        .unwrap()
    }

    fn on_disk(repo: &Repository) -> Config {
        Config::load(repo.commondir()).unwrap()
    }

    /// The attempt save fails after the barrier: the barrier is cleared, the
    /// segment is finished without remote uncertainty, nothing is sent, and
    /// the follow-up stays at `close`/planned in memory and on disk.
    #[test]
    fn failed_close_attempt_save_retracts_the_barrier() {
        let gh = GhFake::new();
        let temp = tempfile::tempdir().unwrap();
        let repo = Repository::init(temp.path()).unwrap();
        let (mut config, change) = owed_close(&repo);
        fs::create_dir(gg_dir(&repo).join("config.tmp")).unwrap();
        let mut segment = SyncSegment::new();

        let error = close_replaced_review(
            &repo,
            &Provider::GitHub,
            &mut config,
            &change,
            "c-1111111",
            &mut segment,
        )
        .unwrap_err();

        assert_eq!(
            error.to_string(),
            "Durability checkpoint error: failed to persist replacement close attempt for c-1111111: IO error: Is a directory (os error 21)"
        );
        assert!(
            !error.to_string().contains("additionally"),
            "the barrier was cleared: {error}"
        );
        assert!(
            gh.calls().iter().any(|call| call.starts_with("pr view 41")),
            "the precheck read the old review: {:?}",
            gh.calls()
        );
        assert!(
            gh.calls().iter().all(|call| !call.starts_with("pr close")),
            "{:?}",
            gh.calls()
        );
        assert!(segment.guard.is_none(), "the segment is finished");
        let ids: Vec<String> = fs::read_dir(gg_dir(&repo).join("operations"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().to_string())
            .filter_map(|name| name.strip_suffix(".json").map(str::to_string))
            .collect();
        assert_eq!(ids.len(), 1, "{ids:?}");
        let record = record(&repo, &ids[0]);
        assert_eq!(record.status, OperationStatus::Committed);
        assert!(!record.touched_remote, "the barrier was retracted");
        assert!(record.remote_effects.is_empty());
        for config in [&config, &on_disk(&repo)] {
            let entry = &config.pending_remote_changes[0];
            assert_eq!(entry.state, ChangeState::Planned);
            assert_eq!(
                ReplacementFollowup::try_from(entry).unwrap().phase,
                ReplacementFollowupPhase::ClosePending
            );
        }
    }

    /// The attempt save fails after the barrier and clearing the barrier
    /// fails too: sync stops with both errors, nothing is sent, and the
    /// follow-up stays at `close`/planned.
    #[test]
    fn failed_close_attempt_save_reports_a_barrier_it_could_not_clear() {
        let gh = GhFake::new();
        let temp = tempfile::tempdir().unwrap();
        let repo = Repository::init(temp.path()).unwrap();
        let (mut config, change) = owed_close(&repo);
        // An earlier change of this segment already set the barrier, so the
        // close's own barrier writes nothing and only the clear is blocked.
        let mut segment = SyncSegment::new();
        segment.ensure_started(&repo, &config).unwrap();
        segment.mark_remote_before_attempt().unwrap();
        let operation_id = segment.operation_id().to_string();
        fs::create_dir(gg_dir(&repo).join("config.tmp")).unwrap();
        fs::create_dir(
            gg_dir(&repo)
                .join("operations")
                .join(format!("{operation_id}.json.tmp")),
        )
        .unwrap();

        let error = close_replaced_review(
            &repo,
            &Provider::GitHub,
            &mut config,
            &change,
            "c-1111111",
            &mut segment,
        )
        .unwrap_err();

        // The save error, then the failed clear; finishing the segment
        // fails on the same blocked record.
        assert_eq!(
            error.to_string(),
            "Durability checkpoint error: Durability checkpoint error: failed to persist replacement close attempt for c-1111111: IO error: Is a directory (os error 21); additionally failed to clear the operation's remote uncertainty barrier: IO error: Is a directory (os error 21); additionally failed to finalize sync operation: IO error: Is a directory (os error 21)"
        );
        assert!(
            gh.calls().iter().all(|call| !call.starts_with("pr close")),
            "{:?}",
            gh.calls()
        );
        let record = record(&repo, &operation_id);
        assert!(record.touched_remote, "the barrier could not be cleared");
        assert!(record.remote_effects.is_empty());
        for config in [&config, &on_disk(&repo)] {
            let entry = &config.pending_remote_changes[0];
            assert_eq!(entry.state, ChangeState::Planned);
            assert_eq!(
                ReplacementFollowup::try_from(entry).unwrap().phase,
                ReplacementFollowupPhase::ClosePending
            );
        }
    }
}
