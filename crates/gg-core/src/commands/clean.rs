//! `gg clean` - Clean up merged stacks

use console::style;
use dialoguer::Confirm;
use git2::{BranchType, Repository};
use std::collections::HashSet;
use std::fs::{self, File};
use std::io::Write;
use std::path::{Component, Path, PathBuf};

use crate::config::{Config, PendingRemoteBranchDeletion, RemoteBranchDeletionState};
use crate::error::{GgError, Result};
use crate::git;
use crate::operations::{OperationKind, RemoteEffect, SnapshotScope};
use crate::output::{
    print_json, BranchReasonJson, CleanResponse, CleanResultJson, RemoteDeletionsJson,
    OUTPUT_VERSION,
};
use crate::provider::{PrState, Provider};
use crate::stack;

use super::sync::{
    execute_remote_deletion_intent, is_deletion_not_applied, remote_deletion_deferral,
    remote_deletion_deferral_for, IntentOutcome, RemoteDeletionCheckpoint,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RemoteDeletionSegmentState {
    Idle,
    AttemptStarted,
    EffectRecorded,
}

pub(crate) struct RemoteDeletionSegmentOwner<'a> {
    repo: &'a Repository,
    kind: OperationKind,
    label: &'static str,
    args: &'a [String],
    stack_name: Option<&'a str>,
    guard: &'a mut Option<crate::operations::OperationGuard>,
    remote_effects: &'a mut Vec<RemoteEffect>,
    touched_remote: &'a mut bool,
    state: RemoteDeletionSegmentState,
}

impl<'a> RemoteDeletionSegmentOwner<'a> {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        repo: &'a Repository,
        kind: OperationKind,
        label: &'static str,
        args: &'a [String],
        stack_name: Option<&'a str>,
        guard: &'a mut Option<crate::operations::OperationGuard>,
        remote_effects: &'a mut Vec<RemoteEffect>,
        touched_remote: &'a mut bool,
    ) -> Self {
        Self {
            repo,
            kind,
            label,
            args,
            stack_name,
            guard,
            remote_effects,
            touched_remote,
            state: RemoteDeletionSegmentState::Idle,
        }
    }

    fn durability_error(&self, action: &str, error: impl std::fmt::Display) -> GgError {
        GgError::DurabilityCheckpoint(format!("failed to {action}: {error}"))
    }

    fn begin_segment(&mut self, config: &Config, action: &str) -> Result<()> {
        *self.guard = Some(
            git::begin_recorded_op(
                self.repo,
                config,
                self.kind,
                self.args.to_vec(),
                self.stack_name.map(str::to_string),
                SnapshotScope::AllUserBranches,
            )
            .map_err(|error| self.durability_error(action, error))?,
        );
        Ok(())
    }

    /// Close the open segment and open the next as a checkpoint of the same
    /// invocation record (one durable save), or open the first segment.
    fn next_segment(&mut self, config: &Config, label: &str, action: &str) -> Result<()> {
        let Some(guard) = self.guard.as_mut() else {
            return self.begin_segment(config, action);
        };
        guard
            .checkpoint(self.repo, config, label)
            .map_err(|error| self.durability_error(action, error))?;
        self.remote_effects.clear();
        *self.touched_remote = false;
        Ok(())
    }

    fn finalize_current(&mut self, config: &Config, action: &str) -> Result<()> {
        let Some(segment) = self.guard.take() else {
            return Ok(());
        };
        segment
            .finalize_with_scope(
                self.repo,
                config,
                SnapshotScope::AllUserBranches,
                std::mem::take(self.remote_effects),
                std::mem::take(self.touched_remote),
            )
            .map_err(|error| self.durability_error(action, error))
    }

    pub(crate) fn checkpoint(
        &mut self,
        config: &mut Config,
        checkpoint: RemoteDeletionCheckpoint,
    ) -> Result<()> {
        match (self.state, checkpoint) {
            (
                RemoteDeletionSegmentState::Idle,
                RemoteDeletionCheckpoint::BeforeAttempt {
                    remote,
                    branch,
                    prior_oid,
                },
            ) => {
                self.next_segment(
                    config,
                    "remote deletion",
                    &format!("finalize {} segment before deletion", self.label),
                )?;
                let identity = crate::recovery::deletion_identity(&remote, &branch);
                self.guard
                    .as_mut()
                    .expect("remote deletion segment guard")
                    .mark_touched_remote_before_attempt()
                    .and_then(|()| {
                        self.guard
                            .as_mut()
                            .expect("remote deletion segment guard")
                            .tag_open_segment(identity)
                    })
                    .map_err(|error| {
                        self.durability_error(
                            &format!("persist {} remote deletion uncertainty", self.label),
                            error,
                        )
                    })?;
                *self.touched_remote = true;
                if config.remote_deletion(&remote, &branch).is_none() {
                    let source_operation_id = self
                        .guard
                        .as_ref()
                        .expect("remote deletion segment guard")
                        .id()
                        .to_string();
                    config.push_remote_deletion(&PendingRemoteBranchDeletion {
                        remote,
                        branch,
                        expected_oid: prior_oid,
                        source_operation_id,
                        gitlab_land_authorization: None,
                        landed_review: None,
                        landed_entry_oid: None,
                        state: RemoteBranchDeletionState::Deleting,
                    });
                    config.save(self.repo.commondir()).map_err(|error| {
                        self.durability_error(
                            &format!("persist {} remote deletion identity", self.label),
                            error,
                        )
                    })?;
                }
                self.state = RemoteDeletionSegmentState::AttemptStarted;
                Ok(())
            }
            (
                RemoteDeletionSegmentState::AttemptStarted,
                RemoteDeletionCheckpoint::Effect(effect),
            ) => {
                self.guard
                    .as_mut()
                    .expect("remote deletion segment guard")
                    .record_remote_effect_durable(effect.clone())
                    .map_err(|error| {
                        self.durability_error(
                            &format!(
                                "durably record exact remote deletion effect for {}",
                                self.label
                            ),
                            error,
                        )
                    })?;
                self.remote_effects.push(effect);
                self.state = RemoteDeletionSegmentState::EffectRecorded;
                Ok(())
            }
            (RemoteDeletionSegmentState::EffectRecorded, RemoteDeletionCheckpoint::Complete) => {
                self.next_segment(
                    config,
                    "local cleanup",
                    &format!("finalize {} deletion segment", self.label),
                )?;
                self.state = RemoteDeletionSegmentState::Idle;
                Ok(())
            }
            (
                RemoteDeletionSegmentState::AttemptStarted,
                RemoteDeletionCheckpoint::DeferredBeforeMutation,
            ) => {
                let operation_id = self
                    .guard
                    .as_ref()
                    .expect("remote deletion segment guard")
                    .id()
                    .to_string();
                self.guard
                    .as_mut()
                    .expect("remote deletion segment guard")
                    .clear_touched_remote_before_attempt()
                    .map_err(|error| {
                        self.durability_error(
                            &format!("clear deferred {} deletion uncertainty", self.label),
                            error,
                        )
                    })?;
                *self.touched_remote = false;
                drop(self.guard.take().expect("remote deletion segment guard"));
                crate::operations::finalize_proven_noop_by_id(self.repo, &operation_id).map_err(
                    |error| {
                        self.durability_error(
                            &format!("finalize deferred {} deletion segment", self.label),
                            error,
                        )
                    },
                )?;
                self.remote_effects.clear();
                self.begin_segment(
                    config,
                    &format!("open post-deferral {} local cleanup segment", self.label),
                )?;
                self.state = RemoteDeletionSegmentState::Idle;
                Ok(())
            }
            (RemoteDeletionSegmentState::Idle, RemoteDeletionCheckpoint::LocalMutationComplete) => {
                self.finalize_current(
                    config,
                    &format!(
                        "finalize {} local mutation before success output",
                        self.label
                    ),
                )?;
                Ok(())
            }
            (
                RemoteDeletionSegmentState::Idle,
                RemoteDeletionCheckpoint::AfterLocalMutationOutput,
            ) => {
                // Also used as the "local mutation is about to begin" boundary:
                // open a segment lazily, but never stack a second one.
                if self.guard.is_none() {
                    self.begin_segment(
                        config,
                        &format!("open {} local cleanup segment", self.label),
                    )?;
                }
                Ok(())
            }
            (state, checkpoint) => Err(GgError::DurabilityCheckpoint(format!(
                "invalid {} remote deletion checkpoint transition: {state:?} -> {checkpoint:?}",
                self.label
            ))),
        }
    }

    pub(crate) fn finish(mut self, config: &Config) -> Result<()> {
        if self.state != RemoteDeletionSegmentState::Idle {
            return Err(GgError::DurabilityCheckpoint(format!(
                "cannot finish {} cleanup with an incomplete remote deletion segment",
                self.label
            )));
        }
        self.finalize_current(config, &format!("finalize {} cleanup", self.label))
    }

    fn ensure_local_segment(&mut self, config: &Config) -> Result<()> {
        if self.state != RemoteDeletionSegmentState::Idle {
            return Err(GgError::DurabilityCheckpoint(format!(
                "cannot open {} local cleanup segment during a remote deletion",
                self.label
            )));
        }
        if self.guard.is_none() {
            self.begin_segment(
                config,
                &format!("open {} local cleanup segment", self.label),
            )?;
        }
        Ok(())
    }

    /// Finalize the open local cleanup segment before any human or JSON
    /// output (success, skip, warning, or failure) so a broken output stream
    /// cannot leave partially applied cleanup behind a `Pending` record.
    fn finalize_before_output(&mut self, config: &Config) -> Result<()> {
        if self.state != RemoteDeletionSegmentState::Idle {
            return Err(GgError::DurabilityCheckpoint(format!(
                "cannot report {} cleanup with an incomplete remote deletion segment",
                self.label
            )));
        }
        self.finalize_current(
            config,
            &format!("finalize {} cleanup before output", self.label),
        )
    }
}

/// What draining the queued land deletions did, per branch.
#[derive(Debug, Default)]
pub(crate) struct LandDeletionReport {
    pub deleted: Vec<String>,
    pub deferred: Vec<(String, String)>,
    pub blocked: Vec<(String, String)>,
}

impl LandDeletionReport {
    fn is_empty(&self) -> bool {
        self.deleted.is_empty() && self.deferred.is_empty() && self.blocked.is_empty()
    }

    /// The additive `remote_deletions` JSON object, omitted when empty.
    pub(crate) fn to_json(&self) -> Option<RemoteDeletionsJson> {
        let reasons = |items: &[(String, String)]| {
            items
                .iter()
                .map(|(branch, reason)| BranchReasonJson {
                    branch: branch.clone(),
                    reason: reason.clone(),
                })
                .collect()
        };
        (!self.is_empty()).then(|| RemoteDeletionsJson {
            deleted: self.deleted.clone(),
            deferred: reasons(&self.deferred),
            blocked: reasons(&self.blocked),
        })
    }

    /// Deferred and blocked reasons, for warnings.
    pub(crate) fn reasons(&self) -> impl Iterator<Item = &String> {
        self.deferred
            .iter()
            .chain(&self.blocked)
            .map(|(_, reason)| reason)
    }

    /// Human output: deletions and deferrals. Blocked branches are reported
    /// by [`Self::blocked_error`].
    pub(crate) fn print_human(&self) {
        for branch in &self.deleted {
            println!(
                "{} Deleted landed remote branch '{}'",
                style("OK").green().bold(),
                branch
            );
        }
        for (_, reason) in &self.deferred {
            println!("{} {}", style("Warning:").yellow(), reason);
        }
    }

    /// Human warnings for blocked branches, where the command does not fail
    /// on them (`gg land --clean`).
    pub(crate) fn print_blocked_warnings(&self) {
        for (_, reason) in &self.blocked {
            println!("{} {}", style("Warning:").yellow(), reason);
        }
    }

    fn blocked_error(&self) -> Option<String> {
        (!self.blocked.is_empty()).then(|| {
            self.blocked
                .iter()
                .map(|(_, reason)| reason.as_str())
                .collect::<Vec<_>>()
                .join(" ")
        })
    }
}

/// Run every queued land intent for `username`'s entry branches, in any
/// stack, configured or not. A verified merge already authorised each one.
///
/// Earlier attempts are settled from the remote first. One branch that cannot
/// be deleted (moved, or an earlier attempt still uncertain) is reported as
/// blocked and the others still run, as does one whose delete the remote
/// refused or whose failed delete push left it at the merged commit. A remote
/// that cannot be read defers the branch. A failed delete push that leaves the
/// outcome unknown stops the run (`RemoteMutationUncertain`).
pub(crate) fn drain_land_deletion_intents(
    repo: &Repository,
    provider: Option<&Provider>,
    username: &str,
    config: &mut Config,
    record: &mut dyn FnMut(RemoteDeletionCheckpoint, &mut Config) -> Result<()>,
) -> Result<LandDeletionReport> {
    let mut report = LandDeletionReport::default();
    let land_branches = config
        .remote_deletions()
        .iter()
        .filter(|intent| {
            intent.is_land()
                && git::parse_entry_branch(&intent.branch)
                    .is_some_and(|(user, _, _)| user == username)
        })
        .map(|intent| intent.branch.clone())
        .collect::<HashSet<_>>();
    if land_branches.is_empty() {
        return Ok(report);
    }

    let before = config.remote_deletions();
    crate::recovery::resolve_remote_deletions(repo, config, |branch| {
        land_branches.contains(branch)
    });
    if config.remote_deletions() != before {
        config.save(repo.commondir()).map_err(|error| {
            GgError::DurabilityCheckpoint(format!(
                "failed to save the resolved land deletions: {error}"
            ))
        })?;
    }

    let intents = config
        .remote_deletions()
        .into_iter()
        .filter(|intent| intent.is_land() && land_branches.contains(&intent.branch))
        .collect::<Vec<_>>();
    for intent in intents {
        let branch = intent.branch.clone();
        let outcome =
            execute_remote_deletion_intent(repo, provider, &intent, config, &mut |c, cfg| {
                record(c, cfg)
            });
        let outcome = match outcome {
            Err(GgError::RemoteMutationUncertain(cause)) => {
                return Err(GgError::RemoteMutationUncertain(format!(
                    "Remote deletion of '{branch}' failed with an unknown outcome ({cause}). Inspect it with `gg reconcile --dry-run`; keep the branch with `gg reconcile --discard-pending`."
                )));
            }
            Err(error) if is_durability_error(&error) => return Err(error),
            // The remote refused the delete: nothing was deleted, the intent
            // is queued again, and the other intents still run.
            Err(error) if crate::provider_error::is_not_applied(&error) => {
                report.blocked.push((
                    branch.clone(),
                    format!("Kept remote branch '{branch}': the remote refused its deletion; it stays queued for the next `gg clean` ({error})."),
                ));
                continue;
            }
            // The push failed and the branch is still at the merged commit:
            // nothing was deleted, the intent is queued again, and the other
            // intents still run.
            Err(error) if is_deletion_not_applied(&error, &branch) => {
                report.blocked.push((branch.clone(), error.to_string()));
                continue;
            }
            // Nothing was mutated (the remote could not be read): retry later.
            Err(error) => IntentOutcome::Deferred(format!(
                "Kept remote branch '{branch}': could not check it on the remote ({error})."
            )),
            Ok(outcome) => outcome,
        };
        match outcome {
            IntentOutcome::Deleted => report.deleted.push(branch),
            IntentOutcome::AlreadyAbsent => {}
            IntentOutcome::Deferred(reason) => report.deferred.push((branch, reason)),
            IntentOutcome::Moved { expected, live } => {
                let reason = format!(
                    "Remote branch '{branch}' moved since it was merged (merged {expected}, now {live}). Delete it yourself if the new commits are not needed, or keep it with `gg reconcile --discard-pending`."
                );
                report.blocked.push((branch, reason));
            }
            IntentOutcome::Uncertain => {
                let reason = format!(
                    "Remote deletion of '{branch}' has an uncertain prior outcome. Run `gg reconcile --dry-run` to inspect it."
                );
                report.blocked.push((branch, reason));
            }
        }
    }
    Ok(report)
}

/// The branch username clean runs as.
fn clean_username(config: &Config, provider: Option<&Provider>) -> Result<String> {
    let username = config
        .defaults
        .branch_username
        .clone()
        .or_else(|| provider.and_then(|p| p.whoami().ok()))
        .unwrap_or_else(|| "unknown".to_string());
    git::validate_branch_username(&username)?;
    Ok(username)
}

/// A review the provider reported merged while clean checked a stack.
#[derive(Debug, Clone)]
struct MergedReview {
    gg_id: String,
    number: u64,
    head_sha: Option<String>,
}

/// Queue a land intent for each merged review of `stack_name` (or only for
/// `branch`) whose head the provider reported, so a remote deletion clean
/// skips or defers is retried by the next `gg clean`.
fn queue_merged_review_deletions(
    config: &mut Config,
    stack_name: &str,
    username: &str,
    merged: &[MergedReview],
    branch: Option<&str>,
) -> bool {
    let mut queued = false;
    for review in merged {
        let (Some(gg_id), Some(head)) = (git::normalize_gg_id(&review.gg_id), &review.head_sha)
        else {
            continue;
        };
        let entry_branch = git::format_entry_branch(username, stack_name, &gg_id);
        if branch.is_some_and(|branch| branch != entry_branch) {
            continue;
        }
        config.queue_land_branch_deletion(PendingRemoteBranchDeletion {
            remote: "origin".to_string(),
            branch: entry_branch,
            expected_oid: head.clone(),
            source_operation_id: String::new(),
            gitlab_land_authorization: None,
            landed_review: Some(review.number),
            landed_entry_oid: None,
            state: RemoteBranchDeletionState::Pending,
        });
        queued = true;
    }
    queued
}

/// Human-message suffix telling the user a skipped deletion was queued.
fn queued_deletion_suffix(queued: bool) -> &'static str {
    if queued {
        " Its deletion is queued for the next `gg clean`."
    } else {
        ""
    }
}

/// Run the clean command for a specific stack (used by auto-clean)
#[allow(dead_code)]
pub fn run_for_stack(stack_name: &str, force: bool) -> Result<()> {
    let repo = git::open_repo()?;
    let _lock = git::acquire_operation_lock(&repo, "clean")?;
    let args: Vec<String> = std::env::args().skip(1).collect();
    run_for_stack_with_owned_journal(&repo, stack_name, force, args)
}

fn run_for_stack_with_owned_journal(
    repo: &Repository,
    stack_name: &str,
    force: bool,
    args: Vec<String>,
) -> Result<()> {
    let _invocation = crate::operations::begin_invocation();
    // The operation record is opened lazily, immediately before the first
    // mutation, so preflight failures and no-op skips leave no journal entry.
    let mut guard = None;
    let mut remote_effects = Vec::new();
    let mut touched_remote = false;
    let mut segments = RemoteDeletionSegmentOwner::new(
        repo,
        OperationKind::Clean,
        "clean",
        &args,
        Some(stack_name),
        &mut guard,
        &mut remote_effects,
        &mut touched_remote,
    );

    let cleanup_result = run_for_stack_with_repo_options(
        repo,
        stack_name,
        force,
        false,
        false,
        &mut |checkpoint, checkpoint_config| segments.checkpoint(checkpoint_config, checkpoint),
    );

    match cleanup_result {
        Ok(_) => {
            let final_config = Config::load_with_global(repo.commondir())?;
            segments.finish(&final_config)?;
            Ok(())
        }
        Err(error @ GgError::DurabilityCheckpoint(_))
        | Err(error @ GgError::RemoteMutationUncertain(_)) => Err(error),
        Err(error) => {
            let finish_result = Config::load_with_global(repo.commondir())
                .and_then(|final_config| segments.finish(&final_config));
            match finish_result {
                Ok(()) => Err(error),
                Err(finalize_error) => Err(GgError::Other(format!(
                    "{error}; additionally failed to finalize clean operation: {finalize_error}"
                ))),
            }
        }
    }
}

/// Run clean for a stack with an already-open repository.
pub fn run_for_stack_with_repo(repo: &Repository, stack_name: &str, force: bool) -> Result<()> {
    let _lock = git::acquire_operation_lock(repo, "clean")?;
    run_for_stack_with_owned_journal(
        repo,
        stack_name,
        force,
        vec!["clean".to_string(), stack_name.to_string()],
    )
}

/// Run clean after `gg land` has already verified that every PR/MR in the stack
/// was merged via the provider.
///
/// `gg land` removes merged PR/MR mappings from config before auto-clean runs,
/// so a normal clean cannot always re-check provider state. This entry point
/// carries the verification that land just obtained and allows remote entry
/// branch deletion while keeping normal `gg clean` conservative.
///
/// Queued land deletions (of any stack) are drained first; the report says
/// what happened to them. The outer `Err` is the drain's own failure; the
/// inner result is this stack's cleanup.
pub(crate) fn run_for_stack_with_repo_after_verified_land(
    repo: &Repository,
    stack_name: &str,
    force: bool,
    silent: bool,
    record_remote_effect: &mut dyn FnMut(RemoteDeletionCheckpoint, &mut Config) -> Result<()>,
) -> Result<(Result<bool>, LandDeletionReport)> {
    // Land holds the shared operation lock whenever it calls this helper.
    let mut config = Config::load_with_global(repo.commondir())?;
    let provider = Provider::detect(repo).ok();
    let username = clean_username(&config, provider.as_ref())?;
    let report = drain_land_deletion_intents(
        repo,
        provider.as_ref(),
        &username,
        &mut config,
        record_remote_effect,
    )?;
    let cleaned = run_for_stack_with_repo_options(
        repo,
        stack_name,
        force,
        true,
        silent,
        record_remote_effect,
    );
    Ok((cleaned, report))
}

/// True while a land deletion of one of `stack_name`'s entry branches is queued.
pub(crate) fn has_queued_land_deletion(config: &Config, username: &str, stack_name: &str) -> bool {
    config.remote_deletions().iter().any(|intent| {
        intent.is_land() && super::sync::owns_entry_branch(username, stack_name, &intent.branch)
    })
}

/// Local-cleanup context captured during preflight, before any mutation.
///
/// `invocation_worktree` is the working tree `gg` runs in; it is never removed.
/// `approved_worktrees` names linked worktrees the user explicitly confirmed
/// for removal because they hold branches of the stack being cleaned.
struct LocalCleanupScope {
    invocation_worktree: Option<PathBuf>,
    approved_worktrees: HashSet<String>,
}

impl LocalCleanupScope {
    fn capture(repo: &Repository, approved_worktrees: HashSet<String>) -> Self {
        Self {
            invocation_worktree: repo.workdir().map(canonical_or_owned),
            approved_worktrees,
        }
    }

    fn is_invocation_worktree(&self, path: &Path) -> bool {
        self.invocation_worktree
            .as_deref()
            .is_some_and(|invocation| invocation == canonical_or_owned(path))
    }
}

fn canonical_or_owned(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
}

/// A live linked worktree (other than the invocation worktree) whose HEAD is a
/// branch of the stack being cleaned.
struct HeldBranch {
    branch: String,
    worktree: String,
    path: PathBuf,
}

/// Find live linked worktrees holding the stack branch or any of its local
/// entry branches. Stale registrations are ignored because they can be pruned
/// without touching a working tree. `skip_path` excludes the configured stack
/// worktree, which has its own confirmation.
fn linked_worktrees_holding_stack(
    repo: &Repository,
    username: &str,
    stack_name: &str,
    skip_path: Option<&Path>,
) -> Vec<HeldBranch> {
    let stack_branch = git::format_stack_branch(username, stack_name);
    let invocation = repo.workdir().map(canonical_or_owned);
    let skip = skip_path.map(canonical_or_owned);
    let mut held = Vec::new();
    let Ok(branches) = repo.branches(Some(BranchType::Local)) else {
        return held;
    };
    for (branch, _) in branches.filter_map(|b| b.ok()) {
        let Some(name) = branch.name().ok().flatten().map(String::from) else {
            continue;
        };
        let belongs = name == stack_branch
            || git::parse_entry_branch(&name)
                .is_some_and(|(user, stack, _)| user == username && stack == *stack_name);
        if !belongs {
            continue;
        }
        let Some(worktree) = git::is_branch_checked_out_in_worktree(repo, &name) else {
            continue;
        };
        let Ok(wt) = repo.find_worktree(&worktree) else {
            continue;
        };
        if wt.validate().is_err() {
            continue;
        }
        let path = canonical_or_owned(wt.path());
        if invocation.as_ref() == Some(&path) || skip.as_ref() == Some(&path) {
            continue;
        }
        held.push(HeldBranch {
            branch: name,
            worktree,
            path,
        });
    }
    held
}

/// Preflight decision for unmanaged linked worktrees that hold stack branches.
enum LinkedWorktreePlan {
    Proceed(HashSet<String>),
    Keep(String),
}

/// Ask for explicit confirmation before removing unmanaged linked worktrees.
/// Non-interactive runs never remove them.
fn plan_linked_worktree_removal(
    repo: &Repository,
    username: &str,
    stack_name: &str,
    configured: &ConfiguredWorktreePlan,
    silent: bool,
) -> LinkedWorktreePlan {
    let skip = match configured {
        ConfiguredWorktreePlan::Remove { path, .. } => Some(normalize_worktree_path(repo, path)),
        _ => None,
    };
    let held = linked_worktrees_holding_stack(repo, username, stack_name, skip.as_deref());
    if held.is_empty() {
        return LinkedWorktreePlan::Proceed(HashSet::new());
    }
    let listing = held
        .iter()
        .map(|h| {
            format!(
                "'{}' at {} (holds {})",
                h.worktree,
                h.path.display(),
                h.branch
            )
        })
        .collect::<Vec<_>>()
        .join(", ");
    let confirmed = if test_worktree_removal_confirmed() {
        true
    } else if silent {
        false
    } else {
        Confirm::new()
            .with_prompt(format!(
                "Stack '{stack_name}' has branches checked out in linked worktree(s) {listing}. Remove them?"
            ))
            .default(false)
            .interact()
            .unwrap_or(false)
    };
    if confirmed {
        LinkedWorktreePlan::Proceed(held.into_iter().map(|h| h.worktree).collect())
    } else {
        LinkedWorktreePlan::Keep(format!(
            "branches are checked out in linked worktree(s) {listing}; remove them or confirm removal interactively"
        ))
    }
}

/// Move HEAD of the invocation worktree off `branch_name` so the branch can be
/// deleted without touching the invocation worktree itself.
fn leave_current_branch(
    repo: &Repository,
    config: &Config,
    stack_name: &str,
    branch_name: &str,
    diagnostics: &mut Vec<String>,
) -> Result<()> {
    if git::current_branch_name(repo).as_deref() != Some(branch_name) {
        return Ok(());
    }
    let base = config
        .get_base_for_stack(stack_name)
        .map(|s| s.to_string())
        .or_else(|| git::find_base_branch(repo).ok())
        .unwrap_or_else(|| "main".to_string());

    if let Err(e) = git::checkout_branch(repo, &base) {
        let msg = e.to_string();
        if !msg.contains("current HEAD of a linked") {
            return Err(e);
        }
        diagnostics.push(format!(
            "{} '{}' is checked out in another worktree; detaching HEAD before branch deletion.",
            style("Note:").cyan(),
            base
        ));
        // `checkout_branch` already installed the base tree and index before
        // `set_head` refused the occupied branch, so detach at the base commit
        // to keep HEAD consistent with the checked-out tree.
        let base_oid = repo
            .revparse_single(&format!("refs/heads/{base}"))?
            .peel_to_commit()?
            .id();
        repo.set_head_detached(base_oid)?;
    }
    Ok(())
}

/// Delete one local branch that cleanup intends to remove, and verify it is
/// gone. Never removes the invocation worktree, and removes another live
/// linked worktree only when the user approved it during preflight.
fn delete_local_cleanup_branch(
    repo: &Repository,
    config: &Config,
    stack_name: &str,
    branch_name: &str,
    scope: &LocalCleanupScope,
    diagnostics: &mut Vec<String>,
) -> Result<()> {
    if repo.find_branch(branch_name, BranchType::Local).is_err() {
        return Ok(());
    }

    leave_current_branch(repo, config, stack_name, branch_name, diagnostics)?;

    if let Some(wt_name) = git::is_branch_checked_out_in_worktree(repo, branch_name) {
        let wt_path = repo
            .find_worktree(&wt_name)
            .ok()
            .map(|wt| wt.path().to_path_buf());
        if wt_path
            .as_deref()
            .is_some_and(|path| scope.is_invocation_worktree(path))
        {
            return Err(GgError::Other(format!(
                "branch '{branch_name}' is checked out in the current worktree; refusing to remove it"
            )));
        }
        if !git::try_prune_worktree(repo, &wt_name) {
            if !scope.approved_worktrees.contains(&wt_name) {
                return Err(GgError::Other(format!(
                    "branch '{branch_name}' is checked out in linked worktree '{wt_name}', which was not confirmed for removal"
                )));
            }
            diagnostics.push(format!(
                "{} Branch '{}' is checked out in worktree '{}'. Removed worktree.",
                style("Note:").cyan(),
                branch_name,
                wt_name
            ));
            git::remove_worktree(&wt_name).map_err(|error| {
                GgError::Other(format!(
                    "could not remove worktree '{wt_name}' holding '{branch_name}': {error}"
                ))
            })?;
        }
    }

    let mut branch = repo.find_branch(branch_name, BranchType::Local)?;
    branch.delete().map_err(|error| {
        GgError::Other(format!(
            "could not delete local branch '{branch_name}': {error}"
        ))
    })?;
    if repo.find_branch(branch_name, BranchType::Local).is_ok() {
        return Err(GgError::Other(format!(
            "local branch '{branch_name}' still exists after deletion"
        )));
    }
    Ok(())
}

/// Delete the local stack branch.
///
/// Human-facing notes are appended to `diagnostics` instead of being printed,
/// so callers can finalize the operation segment before any output is emitted.
fn delete_stack_branch(
    repo: &Repository,
    config: &Config,
    stack_name: &str,
    branch_name: &str,
    scope: &LocalCleanupScope,
    diagnostics: &mut Vec<String>,
) -> Result<()> {
    delete_local_cleanup_branch(repo, config, stack_name, branch_name, scope, diagnostics)
}

/// Removing a stack's config would drop the follow-up that still owes a
/// replaced review its closing comment or close; keep such stacks until
/// `gg sync` finishes that work.
fn unfinished_replacement_followups(config: &Config, stack_name: &str) -> Option<String> {
    let reviews = config.unfinished_followup_reviews(stack_name);
    if reviews.is_empty() {
        return None;
    }
    Some(format!(
        "Keeping stack '{stack_name}': replaced review(s) {} still need their closing comment or close. Run `gg sync` first.",
        reviews.join(", ")
    ))
}

fn emit_diagnostics(diagnostics: &[String], silent: bool) {
    if silent {
        return;
    }
    for line in diagnostics {
        println!("{line}");
    }
}

fn is_durability_error(error: &GgError) -> bool {
    matches!(
        error,
        GgError::DurabilityCheckpoint(_) | GgError::RemoteMutationUncertain(_)
    )
}

fn land_intent_branches(config: &Config) -> HashSet<String> {
    config
        .remote_deletions()
        .into_iter()
        .filter(|intent| intent.is_land())
        .map(|intent| intent.branch)
        .collect()
}

/// A land deletion of one of this stack's entry branches (configured or
/// local) that the drain deferred or blocked this run. The stack is kept for
/// it: the drain already reported it, and deleting the local entry ref would
/// lose recovery evidence.
fn queued_land_branch(
    repo: &Repository,
    config: &Config,
    stack_name: &str,
    username: &str,
) -> Option<String> {
    let land_branches = land_intent_branches(config);
    collect_all_entry_branches(repo, config, stack_name, username)
        .into_iter()
        .find(|branch| land_branches.contains(branch))
}

fn print_kept_for_queued_deletion(stack_name: &str, branch: &str) {
    println!(
        "{} Keeping stack '{}' until the queued deletion of '{}' runs.",
        style("Note:").cyan(),
        stack_name,
        branch
    );
}

fn reconcile_pending_deletions(
    repo: &Repository,
    provider: Option<&Provider>,
    config: &mut Config,
    stack_name: &str,
    username: &str,
    record_remote_effect: &mut dyn FnMut(RemoteDeletionCheckpoint, &mut Config) -> Result<()>,
) -> Result<()> {
    // Settle earlier deletion attempts from the remote first. An undetermined
    // one keeps only this stack, so other stacks are still cleaned.
    // Land intents are drained (and settled) by `drain_land_deletion_intents`.
    let land_branches = land_intent_branches(config);
    let before = config.remote_deletions().len();
    let resolved = crate::recovery::resolve_remote_deletions(repo, config, |branch| {
        super::sync::owns_entry_branch(username, stack_name, branch)
            && !land_branches.contains(branch)
    });
    if config.remote_deletions().len() != before {
        config.save(repo.commondir()).map_err(|error| {
            GgError::DurabilityCheckpoint(format!(
                "failed to save the resolved remote deletions: {error}"
            ))
        })?;
    }
    let undetermined = crate::recovery::undetermined(&resolved);
    if !undetermined.is_empty() {
        return Err(GgError::Other(
            crate::recovery::undetermined_error(stack_name, &undetermined).to_string(),
        ));
    }

    let branch_name = git::format_stack_branch(username, stack_name);
    let stack_tip = repo.refname_to_id(&format!("refs/heads/{branch_name}"));
    let current_branches = if let Ok(tip) = stack_tip {
        let base = config
            .get_base_for_stack(stack_name)
            .map(str::to_owned)
            .or_else(|| git::find_base_branch(repo).ok())
            .ok_or(GgError::NoBaseBranch)?;
        let mut branches = HashSet::new();
        for oid in git::get_stack_commit_oids_from_tip(repo, &base, Some(&branch_name), tip)? {
            if let Some(entry_id) = git::get_gg_id(&repo.find_commit(oid)?) {
                branches.insert(git::format_entry_branch(username, stack_name, &entry_id));
            }
        }
        branches
    } else {
        HashSet::new()
    };

    let deferred = super::sync::reconcile_pending_remote_entry_deletions(
        repo,
        provider,
        username,
        stack_name,
        &current_branches,
        config,
        |checkpoint, config| record_remote_effect(checkpoint, config),
    )?;
    // Keep the stack (and its intents) recoverable instead of stranding them.
    if deferred.is_empty() {
        Ok(())
    } else {
        Err(GgError::Other(deferred.join(" ")))
    }
}

fn run_for_stack_with_repo_options(
    repo: &Repository,
    stack_name: &str,
    force: bool,
    merge_verified_by_land: bool,
    silent: bool,
    record_remote_effect: &mut dyn FnMut(RemoteDeletionCheckpoint, &mut Config) -> Result<()>,
) -> Result<bool> {
    let git_dir = repo.commondir();
    let mut config = Config::load_with_global(git_dir)?;

    // --- Non-mutating preflight. Nothing here may open an operation record. ---

    // Detect provider (best-effort)
    let provider = Provider::detect(repo).ok();

    let username = clean_username(&config, provider.as_ref())?;

    if let Some(reason) = unfinished_replacement_followups(&config, stack_name) {
        return Err(GgError::Other(reason));
    }

    // Check if the stack exists
    let branch_name = git::format_stack_branch(&username, stack_name);

    // Check if stack is fully merged
    let merge_status = check_stack_merged(
        repo,
        &config,
        stack_name,
        &username,
        provider.as_ref(),
        silent,
    )?;

    if !merge_status.merged && !force {
        return Err(GgError::Other(format!(
            "Stack '{}' has unmerged commits",
            stack_name
        )));
    }

    let worktree_plan = plan_configured_worktree_removal(repo, &config, stack_name, silent)?;
    if matches!(worktree_plan, ConfiguredWorktreePlan::Keep) {
        return Ok(false);
    }
    let scope =
        match plan_linked_worktree_removal(repo, &username, stack_name, &worktree_plan, silent) {
            LinkedWorktreePlan::Proceed(approved) => LocalCleanupScope::capture(repo, approved),
            LinkedWorktreePlan::Keep(reason) => {
                if !silent {
                    println!(
                        "{} Keeping stack '{}': {}.",
                        style("Note:").cyan(),
                        stack_name,
                        reason
                    );
                }
                return Ok(false);
            }
        };

    let allow_remote_delete = should_delete_remote_branches(&merge_status, merge_verified_by_land);
    if !allow_remote_delete {
        let queued = queue_merged_review_deletions(
            &mut config,
            stack_name,
            &username,
            &merge_status.merged_reviews,
            None,
        );
        if !silent {
            println!(
                "{} Skipping remote branch deletion for '{}' because merge verification is unavailable.{}",
                style("Warning:").yellow(),
                stack_name,
                queued_deletion_suffix(queued)
            );
        }
    } else if let Some(branch) = queued_land_branch(repo, &config, stack_name, &username) {
        if !silent {
            print_kept_for_queued_deletion(stack_name, &branch);
        }
        return Ok(false);
    }

    // --- Mutations. Open the local cleanup segment immediately before the first one. ---
    record_remote_effect(
        RemoteDeletionCheckpoint::AfterLocalMutationOutput,
        &mut config,
    )?;

    reconcile_pending_deletions(
        repo,
        provider.as_ref(),
        &mut config,
        stack_name,
        &username,
        record_remote_effect,
    )?;

    let worktree_cleanup =
        execute_configured_worktree_removal(repo, &mut config, stack_name, worktree_plan)?;
    config.save(git_dir).map_err(|error| {
        GgError::DurabilityCheckpoint(format!(
            "failed to persist configured worktree cleanup for stack '{stack_name}': {error}"
        ))
    })?;
    worktree_cleanup.clear_recovery_marker().map_err(|error| {
        GgError::DurabilityCheckpoint(format!(
            "failed to finalize configured worktree removal intent for stack '{stack_name}': {error}"
        ))
    })?;
    if worktree_cleanup.removed_path.is_some() {
        record_remote_effect(RemoteDeletionCheckpoint::LocalMutationComplete, &mut config)?;
        worktree_cleanup.emit_success(silent);
        record_remote_effect(
            RemoteDeletionCheckpoint::AfterLocalMutationOutput,
            &mut config,
        )?;
    }

    // Delete entry branches (local and remote when verified), then the stack branch.
    let mut diagnostics = Vec::new();
    let outcome = delete_entry_branches(
        repo,
        provider.as_ref(),
        &mut config,
        stack_name,
        &username,
        /*delete_remote=*/ allow_remote_delete.then_some(&merge_status.merged_reviews[..]),
        &scope,
        &mut diagnostics,
        record_remote_effect,
    )
    .and_then(|()| {
        delete_stack_branch(
            repo,
            &config,
            stack_name,
            &branch_name,
            &scope,
            &mut diagnostics,
        )
    });

    match &outcome {
        Err(error) if is_durability_error(error) => return outcome.map(|()| true),
        // Every intended ref is verified absent: only now drop the stack config.
        Ok(()) => {
            config.remove_stack(stack_name);
            config.save(git_dir).map_err(|error| {
                GgError::DurabilityCheckpoint(format!(
                    "failed to persist cleanup of stack '{stack_name}': {error}"
                ))
            })?;
        }
        // Incomplete local cleanup keeps the stack config so a retry can finish.
        Err(_) => {}
    }

    if !silent && !diagnostics.is_empty() {
        // Finalize the partial or complete local cleanup before any output.
        record_remote_effect(RemoteDeletionCheckpoint::LocalMutationComplete, &mut config)?;
        emit_diagnostics(&diagnostics, silent);
    }

    outcome.map(|()| true)
}

/// Persist configuration and finalize the current stack's local cleanup
/// segment before any per-stack output is emitted.
fn finish_stack_segment(
    segments: &mut RemoteDeletionSegmentOwner<'_>,
    config: &Config,
    git_dir: &Path,
    stack_name: &str,
) -> Result<()> {
    config.save(git_dir).map_err(|error| {
        GgError::DurabilityCheckpoint(format!(
            "failed to persist cleanup state of stack '{stack_name}': {error}"
        ))
    })?;
    segments.finalize_before_output(config)
}

/// Run the clean command
pub fn run(clean_all: bool, json: bool) -> Result<()> {
    let repo = git::open_repo()?;

    if json && !clean_all {
        crate::output::print_json_error(
            "--json requires --all (cannot show interactive prompts in JSON mode)",
        );
        std::process::exit(1);
    }

    let git_dir = repo.commondir();
    let _lock = git::acquire_operation_lock(&repo, "clean")?;
    let _invocation = crate::operations::begin_invocation();
    let mut config = Config::load_with_global(git_dir)?;

    let args: Vec<String> = std::env::args().skip(1).collect();
    // Operation segments are opened lazily, immediately before each stack's
    // first mutation, so preflight failures and no-op skips are not journaled.
    let mut guard = None;

    // Detect provider (best-effort).
    // Some repos (e.g. local remotes in tests) won't match GitHub/GitLab.
    let provider = Provider::detect(&repo).ok();

    let username = clean_username(&config, provider.as_ref())?;

    // Get all stacks
    let stacks = stack::list_all_stacks(&repo, &config, &username)?;

    let mut cleaned: Vec<String> = Vec::new();
    let mut skipped: Vec<String> = Vec::new();
    let mut remote_effects = Vec::new();
    let mut touched_remote = false;
    let mut segments = RemoteDeletionSegmentOwner::new(
        &repo,
        OperationKind::Clean,
        "clean",
        &args,
        None,
        &mut guard,
        &mut remote_effects,
        &mut touched_remote,
    );
    let mut cleanup_error: Option<String> = None;

    // Queued land deletions run whether or not their stack is still here.
    let land_deletions = drain_land_deletion_intents(
        &repo,
        provider.as_ref(),
        &username,
        &mut config,
        &mut |checkpoint, checkpoint_config| segments.checkpoint(checkpoint_config, checkpoint),
    )?;
    segments.finalize_before_output(&config)?;
    if !json {
        land_deletions.print_human();
    }

    if stacks.is_empty() {
        if json {
            print_json(&CleanResponse {
                version: OUTPUT_VERSION,
                clean: CleanResultJson {
                    cleaned,
                    skipped,
                    remote_deletions: land_deletions.to_json(),
                },
            });
        } else {
            println!("{}", style("No stacks to clean.").dim());
        }
        return clean_exit(&land_deletions, None, json);
    }

    for stack_name in &stacks {
        if let Some(reason) = unfinished_replacement_followups(&config, stack_name) {
            if !json {
                println!("{} {}", style("Note:").cyan(), reason);
            }
            skipped.push(format!("{stack_name} (unfinished replacement follow-up)"));
            continue;
        }
        // Try to determine if stack is fully merged
        let branch_name = git::format_stack_branch(&username, stack_name);

        // Check if the branch exists
        if repo.find_branch(&branch_name, BranchType::Local).is_err() {
            // Branch doesn't exist: clean LOCAL orphan entry branches and config.
            // Be conservative: do NOT delete remote branches here because we can't
            // reliably verify merge status without the main stack branch.
            let scope = match plan_linked_worktree_removal(
                &repo,
                &username,
                stack_name,
                &ConfiguredWorktreePlan::NotConfigured,
                json,
            ) {
                LinkedWorktreePlan::Proceed(approved) => {
                    LocalCleanupScope::capture(&repo, approved)
                }
                LinkedWorktreePlan::Keep(reason) => {
                    skipped.push(format!("{stack_name} ({reason})"));
                    continue;
                }
            };
            segments.ensure_local_segment(&config)?;
            let mut diagnostics = Vec::new();
            let outcome = match reconcile_pending_deletions(
                &repo,
                provider.as_ref(),
                &mut config,
                stack_name,
                &username,
                &mut |checkpoint, checkpoint_config| {
                    segments.checkpoint(checkpoint_config, checkpoint)
                },
            ) {
                Ok(()) => delete_entry_branches(
                    &repo,
                    provider.as_ref(),
                    &mut config,
                    stack_name,
                    &username,
                    /*delete_remote=*/ None,
                    &scope,
                    &mut diagnostics,
                    &mut |_, _| Ok(()),
                ),
                Err(error) => Err(error),
            };
            match outcome {
                Err(error) if is_durability_error(&error) => return Err(error),
                Ok(()) => {
                    config.remove_stack(stack_name);
                    finish_stack_segment(&mut segments, &config, git_dir, stack_name)?;
                    emit_diagnostics(&diagnostics, json);
                    cleaned.push(stack_name.clone());
                }
                Err(error) => {
                    finish_stack_segment(&mut segments, &config, git_dir, stack_name)?;
                    emit_diagnostics(&diagnostics, json);
                    cleanup_error.get_or_insert_with(|| error.to_string());
                    skipped.push(format!("{stack_name} ({error})"));
                }
            }
            continue;
        }

        // --- Per-stack preflight: merge state, confirmations, worktree plan. ---
        let merge_status = check_stack_merged(
            &repo,
            &config,
            stack_name,
            &username,
            provider.as_ref(),
            json,
        )?;

        if !merge_status.merged {
            if !json {
                println!(
                    "{} Stack '{}' has unmerged commits, skipping",
                    style("○").yellow(),
                    stack_name
                );
            }
            skipped.push(stack_name.clone());
            continue;
        }

        if !clean_all && !json {
            let confirm = Confirm::new()
                .with_prompt(format!("Delete merged stack '{}'? ", stack_name))
                .default(true)
                .interact()
                .unwrap_or(false);

            if !confirm {
                skipped.push(stack_name.clone());
                continue;
            }
        }

        let worktree_plan = plan_configured_worktree_removal(&repo, &config, stack_name, json)?;
        if matches!(worktree_plan, ConfiguredWorktreePlan::Keep) {
            // The kept worktree holds the stack branch, so cleanup cannot
            // finish without removing it. Skip instead of force-removing it.
            skipped.push(if json {
                format!(
                    "{} (worktree not removed: confirmation defaults to false in --json mode)",
                    stack_name
                )
            } else {
                format!("{stack_name} (worktree kept)")
            });
            continue;
        }
        let scope = match plan_linked_worktree_removal(
            &repo,
            &username,
            stack_name,
            &worktree_plan,
            json,
        ) {
            LinkedWorktreePlan::Proceed(approved) => LocalCleanupScope::capture(&repo, approved),
            LinkedWorktreePlan::Keep(reason) => {
                if !json {
                    println!(
                        "{} Keeping stack '{}': {}.",
                        style("Note:").cyan(),
                        stack_name,
                        reason
                    );
                }
                skipped.push(format!("{stack_name} ({reason})"));
                continue;
            }
        };

        let allow_remote_delete = merge_status.verified;
        if !allow_remote_delete {
            let queued = queue_merged_review_deletions(
                &mut config,
                stack_name,
                &username,
                &merge_status.merged_reviews,
                None,
            );
            if !json {
                println!(
                    "{} Skipping remote branch deletion for '{}' because merge verification is unavailable.{}",
                    style("Warning:").yellow(),
                    stack_name,
                    queued_deletion_suffix(queued)
                );
            }
        } else if let Some(branch) = queued_land_branch(&repo, &config, stack_name, &username) {
            if !json {
                print_kept_for_queued_deletion(stack_name, &branch);
            }
            skipped.push(format!(
                "{stack_name} (remote deletion of '{branch}' is still queued)"
            ));
            continue;
        }

        // --- Mutations: open this stack's segment right before the first one. ---
        segments.ensure_local_segment(&config)?;

        if let Err(error) = reconcile_pending_deletions(
            &repo,
            provider.as_ref(),
            &mut config,
            stack_name,
            &username,
            &mut |checkpoint, checkpoint_config| segments.checkpoint(checkpoint_config, checkpoint),
        ) {
            if is_durability_error(&error) {
                return Err(error);
            }
            finish_stack_segment(&mut segments, &config, git_dir, stack_name)?;
            cleanup_error.get_or_insert_with(|| error.to_string());
            skipped.push(format!("{stack_name} ({error})"));
            continue;
        }

        let worktree_cleanup = match execute_configured_worktree_removal(
            &repo,
            &mut config,
            stack_name,
            worktree_plan,
        ) {
            Ok(cleanup) => cleanup,
            Err(error) if is_durability_error(&error) => return Err(error),
            Err(error) => {
                finish_stack_segment(&mut segments, &config, git_dir, stack_name)?;
                return Err(error);
            }
        };
        config.save(git_dir).map_err(|error| {
            GgError::DurabilityCheckpoint(format!(
                "failed to persist configured worktree cleanup for stack '{stack_name}': {error}"
            ))
        })?;
        worktree_cleanup.clear_recovery_marker().map_err(|error| {
            GgError::DurabilityCheckpoint(format!(
                "failed to finalize configured worktree removal intent for stack '{stack_name}': {error}"
            ))
        })?;
        if worktree_cleanup.removed_path.is_some() {
            segments.checkpoint(&mut config, RemoteDeletionCheckpoint::LocalMutationComplete)?;
            worktree_cleanup.emit_success(json);
            segments.checkpoint(
                &mut config,
                RemoteDeletionCheckpoint::AfterLocalMutationOutput,
            )?;
        }

        // Delete entry branches (local and remote when verified)
        let mut diagnostics = Vec::new();
        if let Err(error) = delete_entry_branches(
            &repo,
            provider.as_ref(),
            &mut config,
            stack_name,
            &username,
            /*delete_remote=*/
            allow_remote_delete.then_some(&merge_status.merged_reviews[..]),
            &scope,
            &mut diagnostics,
            &mut |checkpoint, checkpoint_config| segments.checkpoint(checkpoint_config, checkpoint),
        ) {
            if is_durability_error(&error) {
                return Err(error);
            }
            finish_stack_segment(&mut segments, &config, git_dir, stack_name)?;
            emit_diagnostics(&diagnostics, json);
            if !json {
                println!(
                    "{} Could not delete entry branches for '{}': {}",
                    style("Warning:").yellow(),
                    stack_name,
                    error
                );
            }
            cleanup_error.get_or_insert_with(|| error.to_string());
            skipped.push(format!("{stack_name} ({error})"));
            continue;
        }

        match delete_stack_branch(
            &repo,
            &config,
            stack_name,
            &branch_name,
            &scope,
            &mut diagnostics,
        ) {
            Ok(()) => {}
            Err(error) if is_durability_error(&error) => return Err(error),
            Err(error) => {
                finish_stack_segment(&mut segments, &config, git_dir, stack_name)?;
                emit_diagnostics(&diagnostics, json);
                if !json {
                    println!(
                        "{} Could not delete stack branch for '{}': {}",
                        style("Warning:").yellow(),
                        stack_name,
                        error
                    );
                }
                cleanup_error.get_or_insert_with(|| error.to_string());
                skipped.push(format!("{stack_name} ({error})"));
                continue;
            }
        }

        // Remove from config
        config.remove_stack(stack_name);
        config.save(git_dir).map_err(|error| {
            GgError::DurabilityCheckpoint(format!(
                "failed to persist cleanup of stack '{stack_name}': {error}"
            ))
        })?;
        segments.finalize_before_output(&config)?;
        emit_diagnostics(&diagnostics, json);
        if !json {
            println!(
                "{} Deleted stack '{}'",
                style("OK").green().bold(),
                stack_name
            );
        }
        cleaned.push(stack_name.clone());
    }

    // Save updated config
    config.save(git_dir).map_err(|error| {
        GgError::DurabilityCheckpoint(format!(
            "failed to persist final clean configuration: {error}"
        ))
    })?;

    segments.finish(&config)?;

    if json {
        print_json(&CleanResponse {
            version: OUTPUT_VERSION,
            clean: CleanResultJson {
                cleaned,
                skipped,
                remote_deletions: land_deletions.to_json(),
            },
        });
    } else if !cleaned.is_empty() {
        println!();
        println!(
            "{} Cleaned {} stack(s)",
            style("OK").green().bold(),
            cleaned.len()
        );
    } else {
        println!("{}", style("No stacks to clean.").dim());
    }

    clean_exit(&land_deletions, cleanup_error, json)
}

/// Clean's exit status: a blocked land deletion fails the command (after the
/// JSON payload, which already reports it); a deferred one only warns.
fn clean_exit(
    land_deletions: &LandDeletionReport,
    cleanup_error: Option<String>,
    json: bool,
) -> Result<()> {
    let blocked = land_deletions.blocked_error();
    if json {
        return match blocked {
            Some(_) => Err(GgError::Silenced),
            None => Ok(()),
        };
    }
    match (blocked, cleanup_error) {
        (None, None) => Ok(()),
        (Some(error), None) | (None, Some(error)) => Err(GgError::Other(error)),
        (Some(blocked), Some(error)) => Err(GgError::Other(format!("{blocked} {error}"))),
    }
}

struct ConfiguredWorktreeCleanup {
    removed_path: Option<String>,
    recovery_marker: Option<PathBuf>,
}

impl ConfiguredWorktreeCleanup {
    fn unchanged() -> Self {
        Self {
            removed_path: None,
            recovery_marker: None,
        }
    }

    fn removed(path: String, recovery_marker: PathBuf) -> Self {
        Self {
            removed_path: Some(path),
            recovery_marker: Some(recovery_marker),
        }
    }

    fn clear_recovery_marker(&self) -> Result<()> {
        let Some(marker) = &self.recovery_marker else {
            return Ok(());
        };
        match fs::remove_file(marker) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error.into()),
        }
        #[cfg(unix)]
        if let Some(parent) = marker.parent() {
            File::open(parent)?.sync_all()?;
        }
        Ok(())
    }

    fn emit_success(&self, silent: bool) {
        emit_removed_worktree_success(self.removed_path.as_deref(), silent);
    }
}

pub(crate) fn emit_removed_worktree_success(path: Option<&str>, silent: bool) {
    if let Some(path) = path.filter(|_| !silent) {
        println!(
            "{} Removed worktree '{}'.",
            style("OK").green().bold(),
            path
        );
    }
}

#[cfg(debug_assertions)]
fn test_worktree_removal_confirmed() -> bool {
    std::env::var_os("GG_TEST_CONFIRM_WORKTREE_REMOVAL").is_some()
}

#[cfg(not(debug_assertions))]
fn test_worktree_removal_confirmed() -> bool {
    false
}

fn normalize_worktree_path(repo: &Repository, configured_path: &str) -> PathBuf {
    let path = Path::new(configured_path);
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        repo.workdir()
            .unwrap_or_else(|| repo.commondir())
            .join(path)
    };
    let mut normalized = PathBuf::new();
    for component in absolute.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            component => normalized.push(component.as_os_str()),
        }
    }
    normalized
}

fn worktree_removal_marker_path(repo: &Repository, stack_name: &str) -> PathBuf {
    let encoded_name = stack_name
        .as_bytes()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    Config::config_path(repo.commondir())
        .parent()
        .expect("config path has a parent")
        .join(format!("worktree-removal-{encoded_name}.json"))
}

fn persist_worktree_removal_marker(marker: &Path, worktree_path: &str) -> Result<()> {
    let temp = marker.with_extension("tmp");
    let contents = serde_json::to_vec(worktree_path)?;
    {
        let mut file = File::create(&temp)?;
        file.write_all(&contents)?;
        file.sync_all()?;
    }
    fs::rename(&temp, marker)?;
    #[cfg(unix)]
    if let Some(parent) = marker.parent() {
        File::open(parent)?.sync_all()?;
    }
    Ok(())
}

fn worktree_removal_marker_matches(marker: &Path, worktree_path: &str) -> Result<bool> {
    match fs::read(marker) {
        Ok(contents) => Ok(serde_json::from_slice::<String>(&contents)? == worktree_path),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

/// Preflight decision for a stack's configured worktree. Computed (and any
/// confirmation prompt answered) before the operation record is opened.
enum ConfiguredWorktreePlan {
    NotConfigured,
    Keep,
    AlreadyRemoved { path: String, marker: PathBuf },
    Remove { path: String, marker: PathBuf },
}

fn plan_configured_worktree_removal(
    repo: &Repository,
    config: &Config,
    stack_name: &str,
    silent: bool,
) -> Result<ConfiguredWorktreePlan> {
    let Some(stack_cfg) = config.get_stack(stack_name) else {
        return Ok(ConfiguredWorktreePlan::NotConfigured);
    };
    let Some(worktree_path) = stack_cfg.worktree_path.clone() else {
        return Ok(ConfiguredWorktreePlan::NotConfigured);
    };

    let repo_root = repo
        .workdir()
        .ok_or_else(|| GgError::Other("Repository has no working directory".to_string()))?;

    let recovery_marker = worktree_removal_marker_path(repo, stack_name);
    let normalized_worktree_path = normalize_worktree_path(repo, &worktree_path);
    if !normalized_worktree_path.exists() {
        let output = std::process::Command::new("git")
            .args(["worktree", "list", "--porcelain"])
            .current_dir(repo_root)
            .output()?;
        if !output.status.success() {
            return Err(GgError::Other(format!(
                "Failed to inspect worktree '{}': {}",
                worktree_path,
                String::from_utf8_lossy(&output.stderr).trim()
            )));
        }
        let registered = String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter_map(|line| line.strip_prefix("worktree "))
            .any(|path| normalize_worktree_path(repo, path) == normalized_worktree_path);
        if !registered && worktree_removal_marker_matches(&recovery_marker, &worktree_path)? {
            return Ok(ConfiguredWorktreePlan::AlreadyRemoved {
                path: worktree_path,
                marker: recovery_marker,
            });
        }
    }

    let confirm = if test_worktree_removal_confirmed() {
        true
    } else if silent {
        false
    } else {
        let prompt = format!(
            "Stack '{}' has an associated worktree at '{}'. Remove it?",
            stack_name, worktree_path
        );
        Confirm::new()
            .with_prompt(prompt)
            .default(false)
            .interact()
            .unwrap_or(false)
    };

    if !confirm {
        if !silent {
            println!(
                "{} Keeping worktree '{}'.",
                style("Note:").cyan(),
                worktree_path
            );
        }
        return Ok(ConfiguredWorktreePlan::Keep);
    }

    Ok(ConfiguredWorktreePlan::Remove {
        path: worktree_path,
        marker: recovery_marker,
    })
}

fn execute_configured_worktree_removal(
    repo: &Repository,
    config: &mut Config,
    stack_name: &str,
    plan: ConfiguredWorktreePlan,
) -> Result<ConfiguredWorktreeCleanup> {
    let (worktree_path, recovery_marker) = match plan {
        ConfiguredWorktreePlan::NotConfigured | ConfiguredWorktreePlan::Keep => {
            return Ok(ConfiguredWorktreeCleanup::unchanged())
        }
        ConfiguredWorktreePlan::AlreadyRemoved { path, marker } => {
            if let Some(stack_cfg_mut) = config.stacks.get_mut(stack_name) {
                stack_cfg_mut.worktree_path = None;
            }
            return Ok(ConfiguredWorktreeCleanup::removed(path, marker));
        }
        ConfiguredWorktreePlan::Remove { path, marker } => (path, marker),
    };

    let repo_root = repo
        .workdir()
        .ok_or_else(|| GgError::Other("Repository has no working directory".to_string()))?;

    persist_worktree_removal_marker(&recovery_marker, &worktree_path).map_err(|error| {
        GgError::DurabilityCheckpoint(format!(
            "failed to persist configured worktree removal intent for stack '{stack_name}': {error}"
        ))
    })?;

    let output = std::process::Command::new("git")
        .arg("worktree")
        .arg("remove")
        .arg(&worktree_path)
        .arg("--force")
        .current_dir(repo_root)
        .output()?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(GgError::Other(format!(
            "Failed to remove worktree '{}': {}",
            worktree_path,
            stderr.trim()
        )));
    }

    if let Some(stack_cfg_mut) = config.stacks.get_mut(stack_name) {
        stack_cfg_mut.worktree_path = None;
    }

    let removed = !Path::new(&worktree_path).exists();
    Ok(if removed {
        ConfiguredWorktreeCleanup::removed(worktree_path, recovery_marker)
    } else {
        ConfiguredWorktreeCleanup::unchanged()
    })
}

#[derive(Debug, Clone, Default)]
struct MergeStatus {
    merged: bool,
    /// True when merge state was verified via provider checks.
    verified: bool,
    /// Reviews the provider reported merged, with their heads.
    merged_reviews: Vec<MergedReview>,
}

fn should_delete_remote_branches(merge_status: &MergeStatus, merge_verified_by_land: bool) -> bool {
    merge_status.verified || (merge_verified_by_land && merge_status.merged)
}

/// Check if a stack is fully merged
fn check_stack_merged(
    repo: &git2::Repository,
    config: &Config,
    stack_name: &str,
    username: &str,
    provider: Option<&Provider>,
    silent: bool,
) -> Result<MergeStatus> {
    // Track whether any provider API call failed - if so, we cannot trust
    // verification and must be conservative about remote branch deletion.
    let mut had_provider_error = false;

    // Track whether we actually consulted the provider API. If we have a provider
    // configured but never called it (e.g., no MRs tracked), we cannot claim
    // verified=true based on provider existence alone.
    let mut provider_was_consulted = false;

    // Track MRs that are Closed (not Merged). These need ancestry fallback
    // because the commits may have been landed manually/directly.
    let mut any_explicitly_open = false;
    let mut merged_reviews = Vec::new();

    // Primary method: check if all MRs are merged.
    // This works correctly with squash and rebase merges.
    if let Some(stack_config) = config.get_stack(stack_name) {
        if !stack_config.mrs.is_empty() {
            if let Some(provider) = provider {
                let mut all_provider_merged = true;

                for (gg_id, mr_num) in &stack_config.mrs {
                    match provider.get_pr_info(*mr_num) {
                        Ok(info) => {
                            provider_was_consulted = true;
                            match info.state {
                                PrState::Merged => {
                                    // Explicitly merged - good
                                    merged_reviews.push(MergedReview {
                                        gg_id: gg_id.clone(),
                                        number: *mr_num,
                                        head_sha: info.head_sha.clone(),
                                    });
                                }
                                PrState::Open | PrState::Draft => {
                                    // Explicitly open/draft - NOT merged
                                    any_explicitly_open = true;
                                    all_provider_merged = false;
                                }
                                PrState::Closed => {
                                    // Closed but not merged. This can happen when:
                                    // - MR was closed without merging (genuinely unmerged)
                                    // - Commits were landed manually (cherry-pick, direct push)
                                    //   and MR was auto-closed or manually closed after.
                                    //
                                    // We cannot distinguish these cases from provider state alone.
                                    // Mark as not-provider-merged but allow ancestry fallback.
                                    all_provider_merged = false;
                                }
                            }
                        }
                        Err(e) => {
                            // PR/MR might be deleted or inaccessible.
                            // Log the error for debugging but continue checking other MRs.
                            if !silent {
                                eprintln!(
                                    "{} Could not fetch MR #{} ({}): {}",
                                    console::style("Debug:").dim(),
                                    mr_num,
                                    gg_id,
                                    e
                                );
                            }
                            had_provider_error = true;
                            provider_was_consulted = true; // We tried, it failed
                        }
                    }
                }

                // If we found any MR that is explicitly Open/Draft, the stack is not merged.
                // (Closed MRs are ambiguous and need ancestry check.)
                if any_explicitly_open {
                    return Ok(MergeStatus {
                        merged: false,
                        verified: true,
                        merged_reviews,
                    });
                }

                // Note: we intentionally do NOT call verify_commits_reachable here.
                // With squash or rebase merges, the local commit SHAs will differ from
                // what's on the base branch, so a revwalk check would incorrectly report
                // unmerged commits. The provider API confirmation is authoritative.

                // If all checked MRs are Merged (and NO provider errors occurred)
                if all_provider_merged && !had_provider_error {
                    return Ok(MergeStatus {
                        merged: true,
                        verified: true,
                        merged_reviews,
                    });
                }

                // If some MRs are Closed or had errors, fall through to ancestor check.
                // Closed MRs may have had their commits landed manually.
            }
        }
    }

    // Fallback: check if stack branch is ancestor of base.
    // This supports:
    // - Local/manual merge simulations when provider checks are unavailable
    // - Closed MRs where commits were landed manually (cherry-pick, direct push)
    // - Stacks with no tracked MRs
    let local_merged = is_stack_branch_ancestor_of_base(repo, config, stack_name, username)?;

    if !local_merged {
        return Ok(MergeStatus {
            merged: false,
            verified: false,
            merged_reviews,
        });
    }

    // Stack is locally merged (ancestor of base). Now determine verification status.

    // SAFETY: If we had ANY provider error while checking MRs, we must NOT
    // allow verified=true. This prevents remote branch deletion when the
    // provider state is uncertain (network issues, stale refs, etc.).
    if had_provider_error {
        return Ok(MergeStatus {
            merged: true,
            verified: false,
            merged_reviews,
        });
    }

    // SAFETY: If provider exists but was never consulted (no MRs tracked),
    // we cannot claim verification. The provider might have info we didn't check.
    // Remote branch deletion requires explicit provider confirmation OR
    // ancestry verification after successful provider consultation.
    if provider.is_some() && !provider_was_consulted {
        return Ok(MergeStatus {
            merged: true,
            verified: false,
            merged_reviews,
        });
    }

    // Local check passed and either:
    // - No provider configured (local-only workflow)
    // - Provider was consulted without errors (but some MRs were Closed, not Merged)
    //
    // For the Closed MR case: if ancestry check passed, the commits ARE in base,
    // so they were landed somehow. Safe to clean up.
    //
    // For additional safety with a provider, also verify against remote base branch.
    // This provides confidence that the merge is complete on the server side.
    // IMPORTANT: For stacked PRs, we must verify that ALL entry branches are merged,
    // not just the stack tip. Otherwise we could delete remote branches for MRs that
    // are still open. This includes orphan entry branches discovered via pattern scan.
    let remote_verified = if provider.is_some() && provider_was_consulted {
        let stack_merged =
            is_stack_branch_ancestor_of_remote_base(repo, config, stack_name, username)
                .unwrap_or(false);
        let all_entries_merged =
            are_all_entry_branches_merged_to_remote_base(repo, config, stack_name, username)
                .unwrap_or(false);
        stack_merged && all_entries_merged
    } else {
        false
    };

    Ok(MergeStatus {
        merged: true,
        verified: remote_verified,
        merged_reviews,
    })
}

fn is_stack_branch_ancestor_of_base(
    repo: &git2::Repository,
    config: &Config,
    stack_name: &str,
    username: &str,
) -> Result<bool> {
    let branch_name = git::format_stack_branch(username, stack_name);

    // Get base branch
    let base = config
        .get_base_for_stack(stack_name)
        .map(|s| s.to_string())
        .or_else(|| git::find_base_branch(repo).ok())
        .ok_or(GgError::NoBaseBranch)?;

    // Check if stack branch is ancestor of base (fully merged)
    let stack_ref = repo.revparse_single(&branch_name)?;
    let base_ref = repo
        .revparse_single(&base)
        .or_else(|_| repo.revparse_single(&format!("origin/{}", base)))?;

    let stack_oid = stack_ref.id();
    let base_oid = base_ref.id();

    Ok(repo.merge_base(stack_oid, base_oid)? == stack_oid)
}

/// Check if stack branch is an ancestor of the remote base branch (origin/<base>).
/// This provides stronger verification that the merge is complete on the server.
fn is_stack_branch_ancestor_of_remote_base(
    repo: &git2::Repository,
    config: &Config,
    stack_name: &str,
    username: &str,
) -> Result<bool> {
    let branch_name = git::format_stack_branch(username, stack_name);

    // Get base branch
    let base = config
        .get_base_for_stack(stack_name)
        .map(|s| s.to_string())
        .or_else(|| git::find_base_branch(repo).ok())
        .ok_or(GgError::NoBaseBranch)?;

    // Get stack branch commit
    let stack_ref = repo.revparse_single(&branch_name)?;
    let stack_oid = stack_ref.id();

    // Try to get origin/<base> - if it doesn't exist, we can't verify
    let remote_base = format!("origin/{}", base);
    let remote_ref = match repo.revparse_single(&remote_base) {
        Ok(r) => r,
        Err(_) => {
            // Remote tracking branch doesn't exist - can't verify
            return Ok(false);
        }
    };
    let remote_oid = remote_ref.id();

    // Check if stack branch is an ancestor of origin/<base>
    Ok(repo.merge_base(stack_oid, remote_oid)? == stack_oid)
}

/// Collect all entry branches for a stack that would be targeted for deletion.
/// This includes both branches from config.mrs AND orphan branches discovered via pattern scan.
/// This mirrors the discovery logic in `delete_entry_branches`.
fn collect_all_entry_branches(
    repo: &git2::Repository,
    config: &Config,
    stack_name: &str,
    username: &str,
) -> Vec<String> {
    let mut branches = Vec::new();

    // Collect entry branches from config
    if let Some(stack_config) = config.get_stack(stack_name) {
        for entry_id in stack_config.mrs.keys() {
            if let Some(normalized_id) = git::normalize_gg_id(entry_id) {
                let entry_branch = git::format_entry_branch(username, stack_name, &normalized_id);
                branches.push(entry_branch);
            }
        }
    }

    // Also scan for orphan entry branches matching this stack (pattern scan)
    // This mirrors the discovery logic in delete_entry_branches
    if let Ok(branch_iter) = repo.branches(Some(BranchType::Local)) {
        for branch_result in branch_iter.flatten() {
            if let Ok(Some(name)) = branch_result.0.name() {
                // Match branches like "username/stack-name--c-XXXXX"
                if let Some((branch_user, branch_stack, _)) = git::parse_entry_branch(name) {
                    if branch_user == username && branch_stack == *stack_name {
                        let name_string = name.to_string();
                        if !branches.contains(&name_string) {
                            branches.push(name_string);
                        }
                    }
                }
            }
        }
    }

    branches
}

/// Check if ALL entry branches in the stack are ancestors of the remote base branch.
/// This is crucial for stacked PRs: the stack tip being merged doesn't mean all
/// intermediate entry branches' MRs were merged. We must verify each one.
/// This includes orphan entry branches discovered via pattern scan (same as delete_entry_branches).
fn are_all_entry_branches_merged_to_remote_base(
    repo: &git2::Repository,
    config: &Config,
    stack_name: &str,
    username: &str,
) -> Result<bool> {
    // Get base branch
    let base = config
        .get_base_for_stack(stack_name)
        .map(|s| s.to_string())
        .or_else(|| git::find_base_branch(repo).ok())
        .ok_or(GgError::NoBaseBranch)?;

    // Get remote base commit
    let remote_base = format!("origin/{}", base);
    let remote_ref = match repo.revparse_single(&remote_base) {
        Ok(r) => r,
        Err(_) => {
            // Remote tracking branch doesn't exist - can't verify
            return Ok(false);
        }
    };
    let remote_oid = remote_ref.id();

    // Collect ALL entry branches (from config + orphan pattern scan)
    let entry_branches = collect_all_entry_branches(repo, config, stack_name, username);

    // Verify each entry branch is an ancestor of remote base
    for entry_branch in entry_branches {
        // Try to get the entry branch - if it doesn't exist locally, it's already been deleted
        // (which is fine - it means it was already cleaned up)
        let entry_ref = match repo.revparse_single(&entry_branch) {
            Ok(r) => r,
            Err(_) => {
                // Entry branch doesn't exist locally - skip (already deleted)
                continue;
            }
        };
        let entry_oid = entry_ref.id();

        // Check if this entry branch is an ancestor of remote base
        let merge_base = repo.merge_base(entry_oid, remote_oid)?;
        if merge_base != entry_oid {
            // This entry branch is NOT merged to remote base - can't verify
            return Ok(false);
        }
    }

    // All entry branches are either merged or don't exist locally
    Ok(true)
}

#[allow(dead_code)]
/// Verify that all commits in the stack are reachable from the base branch
/// This provides additional safety before deleting remote branches
fn verify_commits_reachable(
    repo: &git2::Repository,
    config: &Config,
    stack_name: &str,
    username: &str,
) -> Result<()> {
    let branch_name = git::format_stack_branch(username, stack_name);

    // Get base branch
    let base = config
        .get_base_for_stack(stack_name)
        .map(|s| s.to_string())
        .or_else(|| git::find_base_branch(repo).ok())
        .ok_or(GgError::NoBaseBranch)?;

    // Get base commit (prefer origin/<base> for most up-to-date state)
    let base_ref = repo
        .revparse_single(&format!("origin/{}", base))
        .or_else(|_| repo.revparse_single(&base))?;
    let base_commit = base_ref.peel_to_commit()?;

    // Get stack branch commit
    let stack_ref = repo.revparse_single(&branch_name)?;
    let stack_commit = stack_ref.peel_to_commit()?;

    // Walk commits from stack to base
    let mut revwalk = repo.revwalk()?;
    revwalk.push(stack_commit.id())?;
    revwalk.hide(base_commit.id())?;

    // If there are any commits not reachable from base, it's not fully merged
    if let Some(oid) = revwalk.next() {
        let _oid = oid?;
        // If we get here, there are commits in stack not in base
        return Err(GgError::Other(format!(
            "Stack '{}' has commits not reachable from {}",
            stack_name, base
        )));
    }

    Ok(())
}

/// Delete all entry branches for a stack (both local and remote).
///
/// `delete_remote` is `Some(merged reviews)` when remote entry branches may be
/// deleted; a deletion deferred by an open review queues a land intent for
/// the entry's merged review.
#[allow(clippy::too_many_arguments)]
fn delete_entry_branches(
    repo: &git2::Repository,
    provider: Option<&Provider>,
    config: &mut Config,
    stack_name: &str,
    username: &str,
    delete_remote: Option<&[MergedReview]>,
    scope: &LocalCleanupScope,
    diagnostics: &mut Vec<String>,
    record_remote_effect: &mut dyn FnMut(RemoteDeletionCheckpoint, &mut Config) -> Result<()>,
) -> Result<()> {
    // Local ref deletion is required cleanup: failures are collected and
    // returned so the caller retains the stack configuration for a retry.
    let mut local_failures = Vec::new();
    // First, delete entry branches from config (if any)
    let configured_entry_ids = config
        .get_stack(stack_name)
        .map(|stack_config| stack_config.mrs.keys().cloned().collect::<Vec<_>>())
        .unwrap_or_default();
    for entry_id in configured_entry_ids {
        let entry_id = match git::normalize_gg_id(&entry_id) {
            Some(id) => id,
            None => {
                diagnostics.push(format!(
                    "{} Skipping invalid GG-ID '{}' in config.",
                    style("Warning:").yellow(),
                    entry_id
                ));
                continue;
            }
        };
        let entry_branch = git::format_entry_branch(username, stack_name, &entry_id);
        // Delete remote entry branch first so a remote failure leaves the local ref
        // discoverable for a retry.
        if let Some(merged) = delete_remote {
            if let Some(effect) = delete_remote_branch(
                repo,
                provider,
                config,
                &entry_branch,
                (stack_name, username, merged),
                record_remote_effect,
            )? {
                complete_remote_deletion(repo, config, effect, record_remote_effect)?;
            }
        }
        if let Err(error) =
            delete_local_cleanup_branch(repo, config, stack_name, &entry_branch, scope, diagnostics)
        {
            local_failures.push(error.to_string());
        }
    }

    // Also scan for any orphaned entry branches matching this stack
    // (in case config is out of sync with actual branches)
    let branches: Vec<String> = repo
        .branches(Some(BranchType::Local))
        .ok()
        .map(|branches| {
            branches
                .filter_map(|b| b.ok())
                .filter_map(|(branch, _)| branch.name().ok().flatten().map(String::from))
                .filter(|name| {
                    // Match branches like "username/stack-name--c-XXXXX"
                    if let Some((branch_user, branch_stack, _)) = git::parse_entry_branch(name) {
                        branch_user == username && branch_stack == *stack_name
                    } else {
                        false
                    }
                })
                .collect()
        })
        .unwrap_or_default();

    for branch_name in branches {
        // Delete remote first so a remote failure leaves the local orphan ref
        // discoverable for a retry.
        if let Some(merged) = delete_remote {
            if let Some(effect) = delete_remote_branch(
                repo,
                provider,
                config,
                &branch_name,
                (stack_name, username, merged),
                record_remote_effect,
            )? {
                complete_remote_deletion(repo, config, effect, record_remote_effect)?;
            }
        }
        if let Err(error) =
            delete_local_cleanup_branch(repo, config, stack_name, &branch_name, scope, diagnostics)
        {
            local_failures.push(error.to_string());
        }
    }
    if local_failures.is_empty() {
        Ok(())
    } else {
        Err(GgError::Other(format!(
            "local cleanup of stack '{stack_name}' is incomplete: {}",
            local_failures.join("; ")
        )))
    }
}

fn complete_remote_deletion(
    repo: &Repository,
    config: &mut Config,
    effect: RemoteEffect,
    record_remote_effect: &mut dyn FnMut(RemoteDeletionCheckpoint, &mut Config) -> Result<()>,
) -> Result<()> {
    let RemoteEffect::BranchDeleted { remote, branch, .. } = &effect else {
        return Err(GgError::DurabilityCheckpoint(
            "remote deletion completed without a branch_deleted effect".to_string(),
        ));
    };
    let remote = remote.clone();
    let branch = branch.clone();
    record_remote_effect(RemoteDeletionCheckpoint::Effect(effect), config)?;
    config.remove_remote_deletion(&remote, &branch);
    config.save(repo.commondir()).map_err(|error| {
        GgError::DurabilityCheckpoint(format!(
            "failed to persist completed remote deletion for '{branch}': {error}"
        ))
    })?;
    record_remote_effect(RemoteDeletionCheckpoint::Complete, config)
}

/// Delete one remote entry branch at its exact live OID.
///
/// Uses the same provider authorization as pending deletion reconciliation:
/// open reviews targeting the branch are listed before the deletion is
/// journaled and again immediately before the push. A missing provider, a
/// failed or malformed lookup, or any dependent review fails closed without a
/// push and leaves the deletion retryable; when the entry's review is known
/// merged, a land intent is queued so the next `gg clean` retries it.
///
/// A branch with a queued land intent is left to `drain_land_deletion_intents`,
/// which deletes only at the merged head.
fn delete_remote_branch(
    repo: &Repository,
    provider: Option<&Provider>,
    config: &mut Config,
    branch: &str,
    (stack_name, username, merged): (&str, &str, &[MergedReview]),
    record_remote_effect: &mut dyn FnMut(RemoteDeletionCheckpoint, &mut Config) -> Result<()>,
) -> Result<Option<RemoteEffect>> {
    let Some(prior_oid) = git::get_live_remote_branch_oid(repo, "origin", branch)? else {
        return Ok(None);
    };
    // Defensive: unreachable in practice, because `queued_land_branch` checks
    // the same branch set before clean reaches this point.
    if land_intent_branches(config).contains(branch) {
        return Err(GgError::Other(format!(
            "Kept remote branch '{branch}': its deletion queued by `gg land` has not run yet."
        )));
    }
    if let Some(mut message) = remote_deletion_deferral(provider, branch) {
        queue_merged_review_deletions(config, stack_name, username, merged, Some(branch));
        if land_intent_branches(config).contains(branch) {
            config.save(repo.commondir()).map_err(|error| {
                GgError::DurabilityCheckpoint(format!(
                    "failed to queue the deferred deletion of '{branch}': {error}"
                ))
            })?;
            // Queued: the way out is `gg clean`, not `gg sync`.
            if let Some(land_message) = remote_deletion_deferral_for(provider, branch, true) {
                message = land_message;
            }
        }
        return Err(GgError::Other(message));
    }
    record_remote_effect(
        RemoteDeletionCheckpoint::BeforeAttempt {
            remote: "origin".to_string(),
            branch: branch.to_string(),
            prior_oid: prior_oid.to_string(),
        },
        config,
    )?;
    // The first lookup ran before the durable checkpoint and may be stale.
    // Re-authorize right before the push so a review that started targeting
    // the branch in the meantime still stops the deletion.
    if let Some(message) = remote_deletion_deferral(provider, branch) {
        if config.remote_deletion("origin", branch).is_some() {
            let mut updated = config.clone();
            updated.set_remote_deletion_state("origin", branch, RemoteBranchDeletionState::Pending);
            updated.save(repo.commondir()).map_err(|error| {
                GgError::DurabilityCheckpoint(format!(
                    "failed to restore deferred remote deletion state for '{branch}': {error}"
                ))
            })?;
            *config = updated;
        }
        record_remote_effect(RemoteDeletionCheckpoint::DeferredBeforeMutation, config)?;
        return Err(GgError::Other(message));
    }
    if let Err(delete_error) = git::delete_remote_branch_at_oid(repo, "origin", branch, prior_oid) {
        return Err(GgError::RemoteMutationUncertain(delete_error.to_string()));
    }
    Ok(Some(RemoteEffect::BranchDeleted {
        remote: "origin".to_string(),
        branch: branch.to_string(),
        prior_oid: Some(prior_oid.to_string()),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clean_keeps_stack_with_unfinished_replacement_followup() {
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
        let result = unfinished_replacement_followups(&config, "feature");
        let reason = result.expect("stack must be kept");
        assert!(
            reason.contains("428") && reason.contains("gg sync"),
            "{reason}"
        );
        assert!(unfinished_replacement_followups(&config, "other").is_none());
    }

    /// T1-M3: a malformed follow-up still keeps the stack (fail closed).
    #[test]
    fn clean_keeps_stack_with_malformed_replacement_followup() {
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
            unfinished_replacement_followups(&config, "feature").as_deref(),
            Some("Keeping stack 'feature': replaced review(s) 428, c-2222222 still need their closing comment or close. Run `gg sync` first.")
        );
        assert!(unfinished_replacement_followups(&config, "other").is_none());
    }

    #[test]
    fn remote_deletion_segment_rejects_complete_before_exact_effect() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let repo = Repository::init(temp.path()).expect("init repo");
        let mut config = Config::default();
        let args = vec!["clean".to_string()];
        let mut guard = Some(
            git::begin_recorded_op(
                &repo,
                &config,
                OperationKind::Clean,
                args.clone(),
                Some("stack".to_string()),
                SnapshotScope::AllUserBranches,
            )
            .expect("begin initial clean segment"),
        );
        let mut remote_effects = Vec::new();
        let mut touched_remote = false;
        let mut owner = RemoteDeletionSegmentOwner::new(
            &repo,
            OperationKind::Clean,
            "clean",
            &args,
            Some("stack"),
            &mut guard,
            &mut remote_effects,
            &mut touched_remote,
        );
        owner
            .checkpoint(
                &mut config,
                RemoteDeletionCheckpoint::BeforeAttempt {
                    remote: "origin".to_string(),
                    branch: "user/stack--c-1111111".to_string(),
                    prior_oid: "1111111111111111111111111111111111111111".to_string(),
                },
            )
            .expect("persist pre-attempt uncertainty");

        let error = owner
            .checkpoint(&mut config, RemoteDeletionCheckpoint::Complete)
            .expect_err("complete without an exact effect must be rejected");

        assert!(
            error.to_string().contains(
                "invalid clean remote deletion checkpoint transition: AttemptStarted -> Complete"
            ),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn local_mutation_checkpoint_leaves_no_pending_segment_before_success_output() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let repo = Repository::init(temp.path()).expect("init repo");
        let mut config = Config::default();
        let args = vec!["clean".to_string()];
        let mut guard = Some(
            git::begin_recorded_op(
                &repo,
                &config,
                OperationKind::Clean,
                args.clone(),
                Some("stack".to_string()),
                SnapshotScope::AllUserBranches,
            )
            .expect("begin local cleanup segment"),
        );
        let mut remote_effects = Vec::new();
        let mut touched_remote = false;
        {
            let mut owner = RemoteDeletionSegmentOwner::new(
                &repo,
                OperationKind::Clean,
                "clean",
                &args,
                Some("stack"),
                &mut guard,
                &mut remote_effects,
                &mut touched_remote,
            );

            owner
                .checkpoint(&mut config, RemoteDeletionCheckpoint::LocalMutationComplete)
                .expect("finalize local mutation before success output");
        }

        assert!(
            guard.is_none(),
            "success output must not run while a post-output segment is pending"
        );
    }

    #[test]
    fn normal_clean_deletes_remote_branches_only_when_verified() {
        assert!(should_delete_remote_branches(
            &MergeStatus {
                merged: true,
                verified: true,
                merged_reviews: Vec::new(),
            },
            false,
        ));

        assert!(!should_delete_remote_branches(
            &MergeStatus {
                merged: true,
                verified: false,
                merged_reviews: Vec::new(),
            },
            false,
        ));
    }

    #[test]
    fn verified_land_allows_remote_branch_deletion_after_config_mappings_are_removed() {
        assert!(should_delete_remote_branches(
            &MergeStatus {
                merged: true,
                verified: false,
                merged_reviews: Vec::new(),
            },
            true,
        ));
    }

    #[test]
    fn verified_land_does_not_allow_remote_branch_deletion_for_unmerged_stack() {
        assert!(!should_delete_remote_branches(
            &MergeStatus {
                merged: false,
                verified: false,
                merged_reviews: Vec::new(),
            },
            true,
        ));
    }

    #[test]
    fn delete_remote_branch_reports_git_errors() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let repo = Repository::init(temp.path()).expect("init repo");

        let mut config = Config::default();
        let error = delete_remote_branch(
            &repo,
            None,
            &mut config,
            "u/cleanup--c-1111111",
            ("cleanup", "u", &[]),
            &mut |_, _| Ok(()),
        )
        .unwrap_err();

        assert!(
            error.to_string().contains("git ls-remote failed"),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn verified_land_keeps_stack_retryable_when_remote_entry_cleanup_fails() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let repo_path = temp.path().join("repo");
        std::fs::create_dir(&repo_path).expect("create repo dir");

        let init = std::process::Command::new("git")
            .args(["init", "-b", "main"])
            .current_dir(&repo_path)
            .output()
            .expect("git init");
        assert!(
            init.status.success(),
            "git init failed: {}",
            String::from_utf8_lossy(&init.stderr)
        );
        std::process::Command::new("git")
            .args(["config", "user.email", "test@example.com"])
            .current_dir(&repo_path)
            .output()
            .expect("git config email");
        std::process::Command::new("git")
            .args(["config", "user.name", "Test User"])
            .current_dir(&repo_path)
            .output()
            .expect("git config name");
        std::fs::write(repo_path.join("README.md"), "test\n").expect("write readme");
        std::process::Command::new("git")
            .args(["add", "README.md"])
            .current_dir(&repo_path)
            .output()
            .expect("git add");
        let commit = std::process::Command::new("git")
            .args(["commit", "-m", "init"])
            .current_dir(&repo_path)
            .output()
            .expect("git commit");
        assert!(
            commit.status.success(),
            "git commit failed: {}",
            String::from_utf8_lossy(&commit.stderr)
        );
        std::process::Command::new("git")
            .args(["branch", "u/cleanup"])
            .current_dir(&repo_path)
            .output()
            .expect("git branch");

        let gg_dir = repo_path.join(".git/gg");
        std::fs::create_dir_all(&gg_dir).expect("create gg dir");
        std::fs::write(
            gg_dir.join("config.json"),
            serde_json::json!({
                "defaults": {"branch_username": "u", "base": "main"},
                "stacks": {"cleanup": {"mrs": {"c-1111111": 1}}}
            })
            .to_string(),
        )
        .expect("write config");

        let repo = Repository::open(&repo_path).expect("open repo");
        let result = run_for_stack_with_repo_after_verified_land(
            &repo,
            "cleanup",
            true,
            true,
            &mut |_, _| Ok(()),
        );

        let (result, _) = result.expect("no land deletions are queued");
        assert!(result.is_err(), "missing origin should fail remote cleanup");
        assert!(
            repo.find_branch("u/cleanup", BranchType::Local).is_ok(),
            "stack branch must remain retryable"
        );
        assert!(
            Config::load_with_global(repo.commondir())
                .expect("reload config")
                .get_stack("cleanup")
                .is_some(),
            "stack config must remain retryable"
        );
    }

    #[test]
    fn verified_land_keeps_orphan_entry_retryable_when_remote_cleanup_fails() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let repo_path = temp.path().join("repo");
        std::fs::create_dir(&repo_path).expect("create repo dir");

        let init = std::process::Command::new("git")
            .args(["init", "-b", "main"])
            .current_dir(&repo_path)
            .output()
            .expect("git init");
        assert!(
            init.status.success(),
            "git init failed: {}",
            String::from_utf8_lossy(&init.stderr)
        );
        std::process::Command::new("git")
            .args(["config", "user.email", "test@example.com"])
            .current_dir(&repo_path)
            .output()
            .expect("git config email");
        std::process::Command::new("git")
            .args(["config", "user.name", "Test User"])
            .current_dir(&repo_path)
            .output()
            .expect("git config name");
        std::fs::write(repo_path.join("README.md"), "test\n").expect("write readme");
        std::process::Command::new("git")
            .args(["add", "README.md"])
            .current_dir(&repo_path)
            .output()
            .expect("git add");
        let commit = std::process::Command::new("git")
            .args(["commit", "-m", "init"])
            .current_dir(&repo_path)
            .output()
            .expect("git commit");
        assert!(
            commit.status.success(),
            "git commit failed: {}",
            String::from_utf8_lossy(&commit.stderr)
        );
        std::process::Command::new("git")
            .args(["branch", "u/cleanup"])
            .current_dir(&repo_path)
            .output()
            .expect("git branch");
        std::process::Command::new("git")
            .args(["branch", "u/cleanup--c-1111111"])
            .current_dir(&repo_path)
            .output()
            .expect("git branch");

        let gg_dir = repo_path.join(".git/gg");
        std::fs::create_dir_all(&gg_dir).expect("create gg dir");
        std::fs::write(
            gg_dir.join("config.json"),
            serde_json::json!({
                "defaults": {"branch_username": "u", "base": "main"},
                "stacks": {"cleanup": {}}
            })
            .to_string(),
        )
        .expect("write config");

        let repo = Repository::open(&repo_path).expect("open repo");
        let result = run_for_stack_with_repo_after_verified_land(
            &repo,
            "cleanup",
            true,
            true,
            &mut |_, _| Ok(()),
        );

        let (result, _) = result.expect("no land deletions are queued");
        assert!(result.is_err(), "missing origin should fail remote cleanup");
        assert!(
            repo.find_branch("u/cleanup--c-1111111", BranchType::Local)
                .is_ok(),
            "orphan entry branch must remain retryable"
        );
    }

    #[test]
    fn verified_land_validates_before_removing_configured_worktree() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let repo_path = temp.path().join("repo");
        std::fs::create_dir(&repo_path).expect("create repo dir");

        let init = std::process::Command::new("git")
            .args(["init", "-b", "main"])
            .current_dir(&repo_path)
            .output()
            .expect("git init");
        assert!(
            init.status.success(),
            "git init failed: {}",
            String::from_utf8_lossy(&init.stderr)
        );

        std::process::Command::new("git")
            .args(["config", "user.email", "test@example.com"])
            .current_dir(&repo_path)
            .output()
            .expect("git config email");
        std::process::Command::new("git")
            .args(["config", "user.name", "Test User"])
            .current_dir(&repo_path)
            .output()
            .expect("git config name");
        std::fs::write(repo_path.join("README.md"), "test\n").expect("write readme");
        std::process::Command::new("git")
            .args(["add", "README.md"])
            .current_dir(&repo_path)
            .output()
            .expect("git add");
        let commit = std::process::Command::new("git")
            .args(["commit", "-m", "init"])
            .current_dir(&repo_path)
            .output()
            .expect("git commit");
        assert!(
            commit.status.success(),
            "git commit failed: {}",
            String::from_utf8_lossy(&commit.stderr)
        );

        let worktree_path = temp.path().join("configured-worktree");
        let worktree = std::process::Command::new("git")
            .args([
                "worktree",
                "add",
                "--detach",
                worktree_path.to_str().unwrap(),
                "HEAD",
            ])
            .current_dir(&repo_path)
            .output()
            .expect("git worktree add");
        assert!(
            worktree.status.success(),
            "git worktree add failed: {}",
            String::from_utf8_lossy(&worktree.stderr)
        );

        let gg_dir = repo_path.join(".git/gg");
        std::fs::create_dir_all(&gg_dir).expect("create gg dir");
        std::fs::write(
            gg_dir.join("config.json"),
            serde_json::json!({
                "defaults": {"branch_username": "bad/name", "base": "main"},
                "stacks": {"cleanup": {"worktree_path": worktree_path.display().to_string()}}
            })
            .to_string(),
        )
        .expect("write config");

        let repo = Repository::open(&repo_path).expect("open repo");
        let result = run_for_stack_with_repo_after_verified_land(
            &repo,
            "cleanup",
            true,
            false,
            &mut |_, _| Ok(()),
        );

        assert!(result.is_err(), "invalid username should fail validation");
        assert!(
            worktree_path.exists(),
            "configured worktree must not be removed before validation"
        );
        let config = Config::load_with_global(repo.commondir()).expect("reload config");
        assert_eq!(
            config
                .get_stack("cleanup")
                .and_then(|stack| stack.worktree_path.as_deref()),
            Some(worktree_path.to_str().unwrap())
        );
    }

    #[test]
    fn verified_land_reports_incomplete_branch_cleanup() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let repo_path = temp.path().join("repo");
        std::fs::create_dir(&repo_path).expect("create repo dir");

        let init = std::process::Command::new("git")
            .args(["init", "-b", "main"])
            .current_dir(&repo_path)
            .output()
            .expect("git init");
        assert!(
            init.status.success(),
            "git init failed: {}",
            String::from_utf8_lossy(&init.stderr)
        );
        std::process::Command::new("git")
            .args(["config", "user.email", "test@example.com"])
            .current_dir(&repo_path)
            .output()
            .expect("git config email");
        std::process::Command::new("git")
            .args(["config", "user.name", "Test User"])
            .current_dir(&repo_path)
            .output()
            .expect("git config name");
        std::fs::write(repo_path.join("README.md"), "test\n").expect("write readme");
        std::process::Command::new("git")
            .args(["add", "README.md"])
            .current_dir(&repo_path)
            .output()
            .expect("git add");
        let commit = std::process::Command::new("git")
            .args(["commit", "-m", "init"])
            .current_dir(&repo_path)
            .output()
            .expect("git commit");
        assert!(
            commit.status.success(),
            "git commit failed: {}",
            String::from_utf8_lossy(&commit.stderr)
        );
        std::process::Command::new("git")
            .args(["branch", "u/cleanup"])
            .current_dir(&repo_path)
            .output()
            .expect("git branch");

        let worktree_path = temp.path().join("stack-worktree");
        let worktree = std::process::Command::new("git")
            .args([
                "worktree",
                "add",
                worktree_path.to_str().unwrap(),
                "u/cleanup",
            ])
            .current_dir(&repo_path)
            .output()
            .expect("git worktree add");
        assert!(
            worktree.status.success(),
            "git worktree add failed: {}",
            String::from_utf8_lossy(&worktree.stderr)
        );
        let lock = std::process::Command::new("git")
            .args(["worktree", "lock", worktree_path.to_str().unwrap()])
            .current_dir(&repo_path)
            .output()
            .expect("git worktree lock");
        assert!(
            lock.status.success(),
            "git worktree lock failed: {}",
            String::from_utf8_lossy(&lock.stderr)
        );

        let gg_dir = repo_path.join(".git/gg");
        std::fs::create_dir_all(&gg_dir).expect("create gg dir");
        std::fs::write(
            gg_dir.join("config.json"),
            serde_json::json!({
                "defaults": {"branch_username": "u", "base": "main"},
                "stacks": {"cleanup": {}}
            })
            .to_string(),
        )
        .expect("write config");

        let repo = Repository::open(&repo_path).expect("open repo");
        let result = run_for_stack_with_repo_after_verified_land(
            &repo,
            "cleanup",
            true,
            true,
            &mut |_, _| Ok(()),
        );

        let (cleaned, report) = result.expect("the land deletion drain should not error");
        assert!(report.deleted.is_empty() && report.blocked.is_empty());
        assert!(!cleaned.expect("cleanup should not error"));
        assert!(
            Config::load_with_global(repo.commondir())
                .expect("reload config")
                .get_stack("cleanup")
                .is_some(),
            "incomplete cleanup must not remove stack config"
        );
    }
}
