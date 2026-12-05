//! `gg reconcile` - Reconcile state that was changed outside gg
//!
//! This command helps recover stacks that got out of sync, such as when
//! someone does `gg co mystack` → commit → `git push` (skipping `gg sync`),
//! and settles the recovery markers an interrupted command left behind.
//!
//! It will:
//! 1. Resolve every leftover recovery marker (across all stacks) from forge
//!    state, and with `--discard-pending` abandon the ones that stay
//!    undetermined. A stale interrupted-rebase marker in this worktree is
//!    cleared.
//! 2. Add GG-IDs to commits that don't have them (via rebase)
//! 3. Search for existing PRs/MRs for the stack's entry branches and map them

use console::style;
use dialoguer::Confirm;
use git2::Repository;

use crate::config::Config;
use crate::error::{GgError, Result};
use crate::git;
use crate::operations::{self, OperationKind, RemoteEffect, SnapshotScope};
use crate::output::{
    print_json, ReconcileCommitOutput, ReconcileMarkerOutput, ReconcileResponse,
    ReconcileReviewOutput, OUTPUT_VERSION,
};
use crate::provider::Provider;
use crate::recovery::{self, MarkerKind, PendingMarker, Resolution};
use crate::stack::Stack;

/// Actions that reconcile would perform
#[derive(Debug)]
struct ReconcileActions {
    /// Commits that need GG-IDs added
    commits_needing_ids: Vec<CommitInfo>,
    /// Entry branches that have PRs/MRs to map
    prs_to_map: Vec<PrMapping>,
}

#[derive(Debug)]
struct CommitInfo {
    short_sha: String,
    title: String,
}

#[derive(Debug)]
struct PrMapping {
    gg_id: String,
    branch: String,
    pr_number: u64,
}

/// Decide whether to normalize metadata, respecting `--yes`.
///
/// When `yes` is true, the interactive prompt is skipped and the operation
/// proceeds. When false, the user is asked via `dialoguer::Confirm`.
fn should_normalize_metadata_with<F>(yes: bool, confirm: F) -> bool
where
    F: FnOnce() -> bool,
{
    yes || confirm()
}

/// Production wrapper that uses `dialoguer::Confirm`.
fn should_normalize_metadata(yes: bool) -> bool {
    should_normalize_metadata_with(yes, || {
        Confirm::new()
            .with_prompt("Normalize GG metadata on commits? (requires rebase)")
            .default(true)
            .interact()
            .unwrap_or(false)
    })
}

impl ReconcileActions {
    fn is_empty(&self) -> bool {
        self.commits_needing_ids.is_empty() && self.prs_to_map.is_empty()
    }
}

/// Options for the reconcile command.
pub struct ReconcileOptions {
    /// Preview only; make no changes.
    pub dry_run: bool,
    /// Skip the confirmation prompts (metadata normalization and
    /// `--discard-pending`).
    pub yes: bool,
    /// Also remove recovery markers whose outcome stays undetermined.
    pub discard_pending: bool,
    /// Print one JSON document instead of human output.
    pub json: bool,
}

/// Kind name of the per-worktree interrupted-rebase marker in the output.
const INTERRUPTED_REBASE: &str = "interrupted_rebase";

/// Run the reconcile command
pub fn run(options: ReconcileOptions) -> Result<()> {
    if options.discard_pending && options.json && !options.yes {
        return Err(GgError::Other(
            "`gg reconcile --discard-pending --json` requires `--yes`: discarding a marker abandons the work it tracks. Run `gg reconcile --dry-run --json` to see what would be discarded."
                .to_string(),
        ));
    }
    let json = options.json;
    let repo = git::open_repo()?;
    let git_dir = repo.commondir();
    // A dry run only reads, so it still runs when a newer gg wrote the config.
    let _lock = if options.dry_run {
        git::acquire_operation_lock_for_inspection(&repo, "reconcile")?
    } else {
        git::acquire_operation_lock(&repo, "reconcile")?
    };
    let mut config = Config::load_with_global(git_dir)?;

    // Detect the provider and check installed/auth before resolving
    // anything. Without one, only the markers that need no provider (remote
    // branch deletions, answered by the remote ref, and this worktree's
    // interrupted-rebase marker) are settled; the rest are listed as
    // `unknown`. With nothing of that kind to do, a run that changes state
    // still fails with the provider error.
    let provider = Provider::detect(&repo).and_then(|provider| {
        provider.check_installed()?;
        provider.check_auth()?;
        Ok(provider)
    });
    let (provider, provider_error) = match provider {
        Ok(provider) => (Some(provider), None),
        Err(error) if options.dry_run || has_provider_free_markers(&repo, &config) => {
            (None, Some(error))
        }
        Err(error) => return Err(error),
    };

    // Record an operation for the undo log. A dry run writes nothing: no
    // record, and no sweep or prune of the existing ones.
    let guard = if options.dry_run {
        None
    } else {
        Some(git::begin_recorded_op(
            &repo,
            &config,
            OperationKind::Reconcile,
            std::env::args().skip(1).collect(),
            None,
            SnapshotScope::AllUserBranches,
        )?)
    };

    // Phase 0: leftover recovery markers, across every stack.
    let markers = reconcile_markers(&repo, &mut config, provider.as_ref(), &options)?;
    let remote_effects = markers.remote_effects;
    let mut response = ReconcileResponse {
        version: OUTPUT_VERSION,
        dry_run: options.dry_run,
        markers: markers.outputs,
        stack: None,
        commits_needing_ids: Vec::new(),
        reviews_to_map: Vec::new(),
        normalized: false,
    };
    let finish = |config: &Config, response: &ReconcileResponse| -> Result<()> {
        if json {
            print_json(response);
        }
        let Some(guard) = guard else {
            return Ok(());
        };
        let touched_remote = !remote_effects.is_empty();
        guard.finalize_with_scope(
            &repo,
            config,
            SnapshotScope::AllUserBranches,
            remote_effects.clone(),
            touched_remote,
        )
    };

    // Without the provider, a run that changes state stops after the
    // provider-free markers.
    if let (Some(error), false) = (&provider_error, options.dry_run) {
        if !json {
            println!(
                "{}",
                style(format!(
                    "Skipping the markers that need the provider and stack reconciliation: {error}"
                ))
                .yellow()
            );
        }
        return finish(&config, &response);
    }

    // Normalizing metadata rebases the stack; never start that on top of a
    // paused rebase. Finish or abort it first.
    if git::is_rebase_in_progress(&repo) {
        if !json {
            println!(
                "{}",
                style("Skipping stack reconciliation: a rebase is in progress. Finish it with `gg continue` or `gg abort`, then rerun `gg reconcile`.").dim()
            );
        }
        return finish(&config, &response);
    }

    // Load current stack. Markers are reachable without one: a marker may
    // belong to a stack that no longer exists.
    let stack = match Stack::load(&repo, &config) {
        Ok(stack) => stack,
        Err(error) if !response.markers.is_empty() => {
            if !json {
                println!(
                    "{}",
                    style(format!("Skipping stack reconciliation: {error}")).dim()
                );
            }
            return finish(&config, &response);
        }
        Err(error) => return Err(error),
    };
    response.stack = Some(stack.name.clone());

    if stack.is_empty() {
        if !json {
            println!("{}", style("Stack is empty. Nothing to reconcile.").dim());
        }
        return finish(&config, &response);
    }

    if !json {
        println!(
            "{} Analyzing stack {} ({} commits)...",
            style("→").cyan(),
            style(&stack.name).bold(),
            stack.len()
        );
    }

    // Phase 1: Find commits needing metadata normalization (GG-ID / GG-Parent)
    let commits_needing_ids: Vec<CommitInfo> = stack
        .entries_with_expected_parents(&repo)?
        .filter(|(entry, parent)| entry.gg_id.is_none() || *parent != entry.gg_parent.as_deref())
        .map(|(e, _)| CommitInfo {
            short_sha: e.short_sha.clone(),
            title: e.title.clone(),
        })
        .collect();

    // Phase 2: Find PRs/MRs for entry branches that aren't mapped
    // In dry-run mode, try to find PRs but don't fail if provider isn't available
    let prs_to_map = if let Some(provider) = &provider {
        find_unmapped_prs(&repo, &stack, &config, provider)?
    } else {
        if !json {
            println!(
                "{}",
                style("  (Skipping PR/MR discovery - provider not authenticated)").dim()
            );
        }
        Vec::new()
    };

    let actions = ReconcileActions {
        commits_needing_ids,
        prs_to_map,
    };
    response.commits_needing_ids = actions
        .commits_needing_ids
        .iter()
        .map(|commit| ReconcileCommitOutput {
            sha: commit.short_sha.clone(),
            title: commit.title.clone(),
        })
        .collect();
    response.reviews_to_map = review_outputs(&actions.prs_to_map);

    // Display what would be done
    if !json {
        display_actions(&actions, provider.as_ref());
    }

    if actions.is_empty() {
        if !json {
            println!(
                "\n{} Stack is already reconciled. Nothing to do.",
                style("✓").green().bold()
            );
        }
        return finish(&config, &response);
    }

    if options.dry_run {
        if !json {
            println!("\n{} Dry run complete. No changes made.", style("→").cyan());
        }
        return finish(&config, &response);
    }

    let provider = provider.expect("a non-dry run checked the provider");

    // Confirm before proceeding (skipped when --yes is passed). JSON callers
    // cannot answer a prompt: without --yes they get no rebase. With
    // --discard-pending, --yes confirms only the discard: the rebase waits
    // for a plain `gg reconcile`.
    if !actions.commits_needing_ids.is_empty() {
        let should_add_ids = if options.discard_pending {
            if !json {
                println!(
                    "{}",
                    style("Metadata normalization (a rebase) is not applied with --discard-pending. Run `gg reconcile` to apply it.").yellow()
                );
            }
            false
        } else if json {
            options.yes
        } else {
            should_normalize_metadata(options.yes)
        };

        if should_add_ids {
            git::normalize_stack_metadata(&repo, &stack)?;
            response.normalized = true;
            // Reload stack after rebase to get updated GG-IDs
            let stack = Stack::load(&repo, &config)?;
            // Re-search for PRs with the new stack
            let prs_to_map = find_unmapped_prs(&repo, &stack, &config, &provider)?;
            response.reviews_to_map = review_outputs(&prs_to_map);
            map_prs(&mut config, &stack.name, &prs_to_map, &provider, json)?;
        } else if !json && !options.discard_pending {
            println!("{}", style("Skipping GG-ID addition.").dim());
        }
    } else {
        // Just map the PRs
        map_prs(
            &mut config,
            &stack.name,
            &actions.prs_to_map,
            &provider,
            json,
        )?;
    }

    // Save updated config
    config.save(git_dir)?;

    if !json {
        println!("\n{} Reconciliation complete!", style("OK").green().bold());
    }

    finish(&config, &response)
}

fn review_outputs(mappings: &[PrMapping]) -> Vec<ReconcileReviewOutput> {
    mappings
        .iter()
        .map(|mapping| ReconcileReviewOutput {
            gg_id: mapping.gg_id.clone(),
            branch: mapping.branch.clone(),
            number: mapping.pr_number,
        })
        .collect()
}

/// The marker phase's result.
struct MarkerPhase {
    outputs: Vec<ReconcileMarkerOutput>,
    /// Effects the resolver confirmed whose cited operation record is gone;
    /// they are recorded in reconcile's own operation.
    remote_effects: Vec<RemoteEffect>,
}

/// One marker with what the resolver concluded about it.
struct MarkerVerdict {
    marker: PendingMarker,
    /// `None` when the provider was unavailable in a dry run.
    resolution: Option<Resolution>,
    discarded: bool,
}

/// Resolve (or, in a dry run, preview) every leftover recovery marker and
/// this worktree's interrupted-rebase marker; with `--discard-pending`,
/// remove the ones that stay undetermined. Saves the config once.
fn reconcile_markers(
    repo: &Repository,
    config: &mut Config,
    provider: Option<&Provider>,
    options: &ReconcileOptions,
) -> Result<MarkerPhase> {
    let mut remote_effects = Vec::new();
    let mut verdicts = if options.dry_run {
        // Resolve against a copy, and never write the cited records.
        let mut scratch = config.clone();
        recovery::inspect(|| -> Result<Vec<MarkerVerdict>> {
            if let Some(provider) = provider {
                return Ok(
                    recovery::resolve_all_detailed(repo, &mut scratch, provider)?
                        .into_iter()
                        .map(|resolved| MarkerVerdict {
                            marker: resolved.marker,
                            resolution: Some(resolved.resolution),
                            discarded: false,
                        })
                        .collect(),
                );
            }
            provider_free_verdicts(repo, &mut scratch)
        })?
    } else if provider.is_none() {
        let before = serde_json::to_vec(&*config)?;
        let verdicts = provider_free_verdicts(repo, config)?;
        if serde_json::to_vec(&*config)? != before {
            config.save(repo.commondir()).map_err(|error| {
                GgError::DurabilityCheckpoint(format!(
                    "failed to save the resolved recovery markers: {error}"
                ))
            })?;
        }
        verdicts
    } else {
        let provider = provider.expect("checked above");
        let before = serde_json::to_vec(&*config)?;
        let resolved = recovery::resolve_all_detailed(repo, config, provider)?;
        remote_effects.extend(
            resolved
                .iter()
                .filter_map(|resolved| resolved.unrecorded.clone()),
        );
        let verdicts = resolved
            .into_iter()
            .map(|resolved| MarkerVerdict {
                marker: resolved.marker,
                resolution: Some(resolved.resolution),
                discarded: false,
            })
            .collect::<Vec<_>>();
        if serde_json::to_vec(&*config)? != before {
            config.save(repo.commondir()).map_err(|error| {
                GgError::DurabilityCheckpoint(format!(
                    "failed to save the resolved recovery markers: {error}"
                ))
            })?;
        }
        verdicts
    };

    let rebase_marker = interrupted_rebase_verdict(repo, options.dry_run)?;

    if !options.json {
        let mut listed = verdicts
            .iter()
            .map(|verdict| marker_output_in(config, verdict))
            .collect::<Vec<_>>();
        listed.extend(rebase_marker.as_ref().map(|rebase| rebase.output.clone()));
        display_markers(&listed, options);
    }

    let mut rebase_discarded = false;
    if options.discard_pending && !options.dry_run {
        let confirmed =
            discard_undetermined(repo, config, &mut verdicts, rebase_marker.as_ref(), options)?;
        rebase_discarded = confirmed == Some(true);
        // Land's saved checkouts are not markers: they go silently, unless
        // the user declined the discard (then nothing changes on disk).
        if confirmed.is_some() && recovery::discard_caller_checkouts(config) {
            config.save(repo.commondir()).map_err(|error| {
                GgError::DurabilityCheckpoint(format!(
                    "failed to save the discarded saved checkouts: {error}"
                ))
            })?;
        }
    }

    let mut outputs = verdicts
        .iter()
        .map(|verdict| marker_output_in(config, verdict))
        .collect::<Vec<_>>();
    if let Some(mut rebase) = rebase_marker {
        rebase.output.discarded = rebase_discarded;
        outputs.push(rebase.output);
    }
    Ok(MarkerPhase {
        outputs,
        remote_effects,
    })
}

/// Verdicts without a provider: remote deletions are answered by the remote
/// ref alone, and a completed GitLab pipeline hand-off is checked against its
/// operation record; every other marker stays unknown (`resolution: None`).
fn provider_free_verdicts(repo: &Repository, config: &mut Config) -> Result<Vec<MarkerVerdict>> {
    let markers = recovery::list_markers(config);
    let deletions = recovery::resolve_remote_deletions(repo, config, |_| true);
    let mut verdicts = markers
        .into_iter()
        .map(|marker| {
            let resolution = deletions
                .iter()
                .find(|(deletion, _)| *deletion == marker)
                .map(|(_, resolution)| resolution.clone());
            MarkerVerdict {
                marker,
                resolution,
                discarded: false,
            }
        })
        .collect::<Vec<_>>();
    verdicts.extend(
        recovery::completed_pipeline_handoffs(repo, config, false)?
            .into_iter()
            .map(|(marker, resolution)| MarkerVerdict {
                marker,
                resolution: Some(resolution),
                discarded: false,
            }),
    );
    Ok(verdicts)
}

/// True when there is a marker reconcile can settle without a provider: a
/// pending remote branch deletion, or this worktree's interrupted-rebase
/// marker.
fn has_provider_free_markers(repo: &Repository, config: &Config) -> bool {
    !config.remote_deletions().is_empty()
        || operations::interrupted_rebase_marker_is_stale(repo)
        || !matches!(
            operations::inspect_interrupted_rebase_operation(repo),
            Ok(None)
        )
}

/// This worktree's interrupted-rebase marker, when there is one.
struct RebaseMarker {
    output: ReconcileMarkerOutput,
    /// Only an inconsistent marker (a rebase is in progress, but the
    /// marker does not match it) may be discarded.
    discardable: bool,
}

fn interrupted_rebase_verdict(repo: &Repository, dry_run: bool) -> Result<Option<RebaseMarker>> {
    let output = |key: String, resolution: &str, reason: String| ReconcileMarkerOutput {
        stack: String::new(),
        kind: INTERRUPTED_REBASE.to_string(),
        key,
        review: None,
        summary: "interrupted-rebase marker in this worktree".to_string(),
        resolution: resolution.to_string(),
        reason: Some(reason),
        consequence: None,
        discarded: false,
    };
    if operations::interrupted_rebase_marker_is_stale(repo) {
        let reason = "no rebase is in progress, so the marker is stale".to_string();
        if dry_run {
            return Ok(Some(RebaseMarker {
                output: output(String::new(), "not_applied", reason),
                discardable: false,
            }));
        }
        operations::clear_stale_interrupted_rebase_marker(repo)?;
        return Ok(Some(RebaseMarker {
            output: output(String::new(), "not_applied", format!("{reason}; cleared")),
            discardable: false,
        }));
    }
    match operations::inspect_interrupted_rebase_operation(repo) {
        Ok(None) => Ok(None),
        Ok(Some(record)) => Ok(Some(RebaseMarker {
            output: output(
                record.id,
                "in_progress",
                "a rebase gg stopped on is paused; finish it with `gg continue` or `gg abort`"
                    .to_string(),
            ),
            discardable: false,
        })),
        Err(GgError::InterruptedRebaseEvidence { reason, .. }) => Ok(Some(RebaseMarker {
            output: ReconcileMarkerOutput {
                consequence: Some(REBASE_MARKER_CONSEQUENCE.to_string()),
                ..output(String::new(), "undetermined", reason)
            },
            discardable: true,
        })),
        Err(error) => Err(error),
    }
}

/// Print each undetermined marker and what discarding it abandons, confirm,
/// then remove them and save the config once. Nothing remote is touched.
/// Returns `None` when the user declined, else whether this worktree's
/// interrupted-rebase marker was discarded (`Some(false)` when there was
/// nothing to confirm).
fn discard_undetermined(
    repo: &Repository,
    config: &mut Config,
    verdicts: &mut [MarkerVerdict],
    rebase_marker: Option<&RebaseMarker>,
    options: &ReconcileOptions,
) -> Result<Option<bool>> {
    let undetermined = verdicts
        .iter_mut()
        .filter(|verdict| discardable(config, verdict))
        .collect::<Vec<_>>();
    let rebase_marker = rebase_marker.filter(|rebase| rebase.discardable);
    if undetermined.is_empty() && rebase_marker.is_none() {
        return Ok(Some(false));
    }
    if !options.json {
        println!(
            "{} Discarding pending markers gg cannot settle:",
            style("!").yellow().bold()
        );
        for verdict in &undetermined {
            println!(
                "  {} {}: {}",
                style("•").dim(),
                marker_title(&verdict.marker),
                recovery::discard_consequence(&verdict.marker)
            );
        }
        if rebase_marker.is_some() {
            println!(
                "  {} interrupted-rebase marker in this worktree: {REBASE_MARKER_CONSEQUENCE}",
                style("•").dim()
            );
        }
    }
    let confirmed = options.yes
        || Confirm::new()
            .with_prompt("Discard these markers?")
            .default(false)
            .interact()
            .unwrap_or(false);
    if !confirmed {
        if !options.json {
            println!("{}\n", style("Nothing discarded.").dim());
        }
        return Ok(None);
    }
    let mut discarded = 0;
    for verdict in undetermined {
        if recovery::discard(config, &verdict.marker) {
            verdict.discarded = true;
            discarded += 1;
        }
    }
    if discarded > 0 {
        config.save(repo.commondir()).map_err(|error| {
            GgError::DurabilityCheckpoint(format!(
                "failed to save the discarded recovery markers: {error}"
            ))
        })?;
    }
    if rebase_marker.is_some() {
        operations::clear_interrupted_rebase_operation(repo)?;
        discarded += 1;
    }
    if !options.json {
        println!(
            "{} Discarded {discarded} marker{}.\n",
            style("OK").green().bold(),
            if discarded == 1 { "" } else { "s" }
        );
    }
    Ok(Some(rebase_marker.is_some()))
}

fn marker_title(marker: &PendingMarker) -> String {
    if marker.stack.is_empty() {
        marker.summary.clone()
    } else {
        format!("{}: {}", marker.stack, marker.summary)
    }
}

/// What discarding this worktree's inconsistent interrupted-rebase marker
/// abandons.
const REBASE_MARKER_CONSEQUENCE: &str =
    "`gg continue` will finish the rebase but no longer finalize the operation that started it";

/// Markers `--discard-pending` removes: those the forge left undetermined,
/// pending deletions no stack owns (nothing would ever retry them), and
/// land-authorised deletions (`gg clean` names this command as the way to
/// keep a branch it deferred or blocked).
fn discardable(config: &Config, verdict: &MarkerVerdict) -> bool {
    match &verdict.resolution {
        Some(Resolution::Undetermined(_)) => true,
        Some(Resolution::NotApplied) => {
            ownerless_deletion(config, &verdict.marker) || land_deletion(config, &verdict.marker)
        }
        _ => false,
    }
}

/// Whether the marker is a pending remote deletion a land merge authorised.
fn land_deletion(config: &Config, marker: &PendingMarker) -> bool {
    marker.kind == MarkerKind::RemoteDeletion
        && config
            .remote_deletions()
            .iter()
            .any(|deletion| deletion.branch == marker.key && deletion.is_land())
}

fn ownerless_deletion(config: &Config, marker: &PendingMarker) -> bool {
    marker.kind == MarkerKind::RemoteDeletion && !deletion_has_owner(config, &marker.key)
}

fn marker_output_in(config: &Config, verdict: &MarkerVerdict) -> ReconcileMarkerOutput {
    let marker = &verdict.marker;
    let (resolution, reason) = match &verdict.resolution {
        None => ("unknown", Some("provider unavailable".to_string())),
        Some(Resolution::Completed) => ("completed", None),
        Some(Resolution::NotApplied) if ownerless_deletion(config, marker) => (
            "not_applied",
            Some("kept, but no stack in this repository owns the branch, so neither `gg sync` nor `gg clean` will retry it; `gg reconcile --discard-pending` drops it".into()),
        ),
        Some(Resolution::NotApplied) if land_deletion(config, marker) => (
            "not_applied",
            Some("kept: the next `gg clean` retries the guarded deletion; `gg reconcile --discard-pending` keeps the branch".into()),
        ),
        Some(Resolution::NotApplied) => ("not_applied", retry_note(marker.kind)),
        Some(Resolution::Undetermined(reason)) => ("undetermined", Some(reason.clone())),
    };
    ReconcileMarkerOutput {
        stack: marker.stack.clone(),
        kind: marker.kind.name().to_string(),
        key: marker.key.clone(),
        review: marker.review,
        summary: marker.summary.clone(),
        resolution: resolution.to_string(),
        reason,
        consequence: (verdict.discarded || discardable(config, verdict))
            .then(|| recovery::discard_consequence(marker)),
        discarded: verdict.discarded,
    }
}

/// Whether a stack in `config` owns the entry branch of a pending deletion,
/// so its `gg sync` or `gg clean` retries it.
fn deletion_has_owner(config: &Config, branch: &str) -> bool {
    let Some((user, stack, _)) = git::parse_entry_branch(branch) else {
        return false;
    };
    config.stacks.contains_key(&stack)
        && config
            .defaults
            .branch_username
            .as_deref()
            .is_none_or(|username| username == user)
}

/// A not-applied marker that still carries owed work is kept in its
/// retryable state for the owning command; reconcile never redoes it.
fn retry_note(kind: MarkerKind) -> Option<String> {
    match kind {
        MarkerKind::ReplacementFollowup => {
            Some("kept: the next `gg sync` comments on and closes the replaced review".into())
        }
        MarkerKind::RemoteDeletion => {
            Some("kept: the next `gg sync` or `gg clean` retries the guarded deletion".into())
        }
        _ => None,
    }
}

fn display_markers(outputs: &[ReconcileMarkerOutput], options: &ReconcileOptions) {
    if outputs.is_empty() {
        return;
    }
    println!(
        "{} {} pending recovery marker{}{}:",
        style("→").cyan(),
        outputs.len(),
        if outputs.len() == 1 { "" } else { "s" },
        if options.dry_run {
            " (dry run: nothing changed)"
        } else {
            ""
        }
    );
    let mut undetermined = 0;
    let settled = if options.dry_run {
        "the marker would be cleared"
    } else {
        "marker cleared"
    };
    for output in outputs {
        let title = if output.stack.is_empty() {
            output.summary.clone()
        } else {
            format!("{}: {}", output.stack, output.summary)
        };
        let resolution = match output.resolution.as_str() {
            "completed" => style("completed".to_string()).green(),
            "not_applied" => style("not applied".to_string()).green(),
            "undetermined" => {
                undetermined += 1;
                style("undetermined".to_string()).yellow()
            }
            "in_progress" => style("in progress".to_string()).cyan(),
            other => style(other.to_string()).dim(),
        };
        let reason = output.reason.as_deref().or(matches!(
            output.resolution.as_str(),
            "completed" | "not_applied"
        )
        .then_some(settled));
        match reason {
            Some(reason) => println!("  {} {title}: {resolution} ({reason})", style("•").dim()),
            None => println!("  {} {title}: {resolution}", style("•").dim()),
        }
    }
    if undetermined > 0 && !options.discard_pending {
        println!(
            "  {}",
            style(if options.dry_run {
                "Run `gg reconcile` to apply; undetermined markers stay until the forge can answer, or `gg reconcile --discard-pending` abandons them."
            } else {
                "Undetermined markers were kept. Retry `gg reconcile` once the forge can answer, or run `gg reconcile --discard-pending` to abandon them."
            })
            .yellow()
        );
    }
    println!();
}

/// Find PRs/MRs for entry branches that aren't mapped in config
fn find_unmapped_prs(
    _repo: &Repository,
    stack: &Stack,
    config: &Config,
    provider: &Provider,
) -> Result<Vec<PrMapping>> {
    let mut mappings = Vec::new();

    for entry in &stack.entries {
        // Skip entries without GG-ID (they need IDs first)
        let gg_id = match &entry.gg_id {
            Some(id) => id,
            None => continue,
        };

        // Skip entries that already have a mapped PR/MR
        if config.get_mr_for_entry(&stack.name, gg_id).is_some() {
            continue;
        }

        // Get the entry branch name
        let entry_branch = match stack.entry_branch_name(entry) {
            Some(branch) => branch,
            None => continue,
        };

        // Search for PRs/MRs with this branch
        match provider.list_prs_for_branch(&entry_branch) {
            Ok(prs) if !prs.is_empty() => {
                // Use the first (most recent) PR
                // Could be enhanced to prompt user if multiple
                let pr_number = prs[0];
                mappings.push(PrMapping {
                    gg_id: gg_id.clone(),
                    branch: entry_branch,
                    pr_number,
                });
            }
            Ok(_) => {
                // No PRs found for this branch - that's fine
            }
            Err(e) => {
                // Log warning but continue
                eprintln!(
                    "{} Could not search {}s for {}: {}",
                    style("Warning:").yellow(),
                    provider.pr_label(),
                    entry_branch,
                    e
                );
            }
        }
    }

    Ok(mappings)
}

/// Display what actions would be performed
fn display_actions(actions: &ReconcileActions, provider: Option<&Provider>) {
    if !actions.commits_needing_ids.is_empty() {
        println!(
            "\n{} {} commits need GG-IDs:",
            style("→").cyan(),
            actions.commits_needing_ids.len()
        );
        for commit in &actions.commits_needing_ids {
            println!(
                "  {} {} {}",
                style("•").dim(),
                style(&commit.short_sha).yellow(),
                commit.title
            );
        }
    }

    if let Some(provider) = provider.filter(|_| !actions.prs_to_map.is_empty()) {
        println!(
            "\n{} {} existing {}s found to map:",
            style("→").cyan(),
            actions.prs_to_map.len(),
            provider.pr_label()
        );
        for mapping in &actions.prs_to_map {
            println!(
                "  {} {} → {} {}{}",
                style("•").dim(),
                style(&mapping.branch).cyan(),
                provider.pr_label(),
                provider.pr_number_prefix(),
                mapping.pr_number
            );
        }
    }
}

/// Map PRs/MRs to entries in config
fn map_prs(
    config: &mut Config,
    stack_name: &str,
    mappings: &[PrMapping],
    provider: &Provider,
    json: bool,
) -> Result<()> {
    for mapping in mappings {
        config.set_mr_for_entry(stack_name, &mapping.gg_id, mapping.pr_number);
        if json {
            continue;
        }
        println!(
            "{} Mapped {} → {} {}{}",
            style("OK").green().bold(),
            style(&mapping.gg_id).cyan(),
            provider.pr_label(),
            provider.pr_number_prefix(),
            mapping.pr_number
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_should_normalize_metadata_with_yes_true() {
        let called = std::cell::Cell::new(false);
        let result = should_normalize_metadata_with(true, || {
            called.set(true);
            false
        });
        assert!(result, "yes=true should always return true");
        assert!(
            !called.get(),
            "confirm closure should not be called when yes=true"
        );
    }

    #[test]
    fn test_should_normalize_metadata_with_yes_false_delegates() {
        let called = std::cell::Cell::new(false);
        let result = should_normalize_metadata_with(false, || {
            called.set(true);
            true
        });
        assert!(result);
        assert!(
            called.get(),
            "confirm closure should be called when yes=false"
        );
    }

    #[test]
    fn test_should_normalize_metadata_with_yes_false_respects_negative() {
        let called = std::cell::Cell::new(false);
        let result = should_normalize_metadata_with(false, || {
            called.set(true);
            false
        });
        assert!(!result);
        assert!(
            called.get(),
            "confirm closure should be called when yes=false"
        );
    }

    #[test]
    fn test_reconcile_options_defaults() {
        let opts = ReconcileOptions {
            dry_run: false,
            yes: false,
            discard_pending: false,
            json: false,
        };
        assert!(!opts.dry_run);
        assert!(!opts.yes);
    }

    #[test]
    fn test_reconcile_actions_is_empty() {
        let actions = ReconcileActions {
            commits_needing_ids: vec![],
            prs_to_map: vec![],
        };
        assert!(actions.is_empty());
    }

    #[test]
    fn test_reconcile_actions_not_empty_with_commits() {
        let actions = ReconcileActions {
            commits_needing_ids: vec![CommitInfo {
                short_sha: "abc1234".to_string(),
                title: "Test commit".to_string(),
            }],
            prs_to_map: vec![],
        };
        assert!(!actions.is_empty());
    }

    #[test]
    fn test_reconcile_actions_not_empty_with_prs() {
        let actions = ReconcileActions {
            commits_needing_ids: vec![],
            prs_to_map: vec![PrMapping {
                gg_id: "c-abc1234".to_string(),
                branch: "user/stack--c-abc1234".to_string(),
                pr_number: 42,
            }],
        };
        assert!(!actions.is_empty());
    }

    #[test]
    fn test_commit_info_debug() {
        let info = CommitInfo {
            short_sha: "abc1234".to_string(),
            title: "Test commit".to_string(),
        };
        let debug_str = format!("{:?}", info);
        assert!(debug_str.contains("abc1234"));
        assert!(debug_str.contains("Test commit"));
    }

    #[test]
    fn test_pr_mapping_debug() {
        let mapping = PrMapping {
            gg_id: "c-abc1234".to_string(),
            branch: "user/stack--c-abc1234".to_string(),
            pr_number: 42,
        };
        let debug_str = format!("{:?}", mapping);
        assert!(debug_str.contains("c-abc1234"));
        assert!(debug_str.contains("42"));
    }
}
