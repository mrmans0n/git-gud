//! `gg drop` - Remove commits from the stack

use std::io::Write;

use console::style;
use dialoguer::Confirm;
use serde_json::json;

use crate::config::{Config, PendingRemoteBranchDeletion, RemoteBranchDeletionState};
use crate::error::{GgError, Result};
use crate::git;
use crate::immutability::{self, ImmutabilityPolicy};
use crate::operations::{self, OperationKind, SnapshotScope};
use crate::output::{print_json, DropResponse, DropResultJson, DroppedEntryJson, OUTPUT_VERSION};
use crate::stack::{self, Stack};

/// Options for the drop command
#[derive(Debug, Default)]
pub struct DropOptions {
    /// Targets to drop: position (1-indexed), short SHA, or GG-ID
    pub targets: Vec<String>,
    /// Override the immutability check for merged/base-ancestor commits.
    /// Implies `yes` (skipping confirmation is a superset of bypassing the guard).
    pub force: bool,
    /// Skip the interactive confirmation prompt without bypassing the
    /// immutability guard. Use this for non-interactive callers (CI, MCP)
    /// that do not want to silently rewrite merged commits.
    pub yes: bool,
    /// Output as JSON
    pub json: bool,
}

/// Run the drop command
pub fn run(options: DropOptions) -> Result<()> {
    let repo = git::open_repo()?;
    // Acquire the operation lock early so all validation runs under it, but
    // defer writing the op-log record until *after* the immutability guard
    // passes. This keeps refused operations from polluting `gg undo --list`
    // with Interrupted ghosts (design §4.6).
    let _lock = git::acquire_operation_lock(&repo, "drop")?;
    let mut config = Config::load_with_global(repo.commondir())?;

    // Require clean working directory
    git::require_clean_working_directory(&repo)?;

    // Load stack
    let mut stack_obj = Stack::load(&repo, &config)?;
    // Best-effort refresh of mr_state for the immutability guard (catches
    // squash-merged PRs that base-ancestor would otherwise miss).
    immutability::refresh_mr_state_for_guard(&repo, &mut stack_obj);

    if stack_obj.is_empty() {
        return Err(GgError::Other("Stack is empty".to_string()));
    }

    if options.targets.is_empty() {
        return Err(GgError::Other(
            "No targets specified. Provide positions (1-indexed), short SHAs, or GG-IDs."
                .to_string(),
        ));
    }

    // Resolve targets to positions (1-indexed)
    let mut drop_positions: Vec<usize> = Vec::new();
    for target in &options.targets {
        let pos = stack::resolve_target(&stack_obj, target)?;
        if !drop_positions.contains(&pos) {
            drop_positions.push(pos);
        }
    }

    // Validate: can't drop ALL commits
    if drop_positions.len() >= stack_obj.len() {
        return Err(GgError::Other(
            "Cannot drop all commits from the stack. At least one commit must remain.".to_string(),
        ));
    }

    // Immutability pre-flight: dropping a commit rewrites the stack from the
    // lowest dropped position upward (parents change for every kept commit
    // above). Check the dropped positions themselves and every position above
    // the lowest drop.
    if let Some(&min_drop) = drop_positions.iter().min() {
        let mut targets: Vec<usize> = drop_positions.clone();
        for pos in (min_drop + 1)..=stack_obj.len() {
            targets.push(pos);
        }
        let policy = ImmutabilityPolicy::for_stack(&repo, &stack_obj)?;
        let report = policy.check_positions(&stack_obj, &targets);
        immutability::guard(report, options.force)?;
    }

    // Build list of entries to drop for display and JSON
    let mut dropped_entries: Vec<DroppedEntryJson> = Vec::new();
    for &pos in &drop_positions {
        let entry = stack_obj
            .get_entry_by_position(pos)
            .ok_or_else(|| GgError::Other(format!("Position {} out of range", pos)))?;
        dropped_entries.push(DroppedEntryJson {
            position: pos,
            sha: entry.short_sha.clone(),
            title: entry.title.clone(),
        });
    }

    // Show what will be dropped. Skip the prompt when the caller has opted
    // out (`--yes`), is bypassing immutability (`--force`, which implies
    // yes), or is running in JSON mode.
    if !options.json && !options.force && !options.yes {
        println!(
            "{} Will drop {} commit(s):",
            style("Drop").red().bold(),
            dropped_entries.len()
        );
        for entry in &dropped_entries {
            println!(
                "  {} {} {}",
                style(format!("#{}", entry.position)).dim(),
                style(&entry.sha).yellow(),
                entry.title
            );
        }
        println!();

        // Ask for confirmation
        let confirmed = Confirm::new()
            .with_prompt("Proceed with drop?")
            .default(false)
            .interact()
            .unwrap_or(false);

        if !confirmed {
            println!("{}", style("Drop cancelled.").dim());
            // No mutation occurred and no record was written; drop the lock
            // and exit cleanly without leaving a ghost in `gg undo --list`.
            return Ok(());
        }
    }

    // All pre-mutation checks passed and the user confirmed (or confirmation
    // is not required) — now write the Pending op-log record. Any later
    // failure leaves a Pending record that the sweep promotes to Interrupted,
    // which `gg undo` will refuse.
    let mut guard = git::begin_recorded_op(
        &repo,
        &config,
        OperationKind::Drop,
        std::env::args().skip(1).collect(),
        None,
        SnapshotScope::AllUserBranches,
    )?;
    let dropped_entry_branches: Vec<String> = dropped_entries
        .iter()
        .filter_map(|entry| stack_obj.get_entry_by_position(entry.position))
        .filter_map(|entry| stack_obj.entry_branch_name(entry))
        .collect();
    let remote_deletion_intents: Vec<PendingRemoteBranchDeletion> = dropped_entry_branches
        .iter()
        .filter_map(|branch| {
            git::get_remote_branch_oid(&repo, branch).map(|expected_oid| {
                PendingRemoteBranchDeletion {
                    remote: "origin".to_string(),
                    branch: branch.clone(),
                    expected_oid: expected_oid.to_string(),
                    source_operation_id: guard.id().to_string(),
                    gitlab_land_authorization: None,
                    landed_review: None,
                    landed_entry_oid: None,
                    state: RemoteBranchDeletionState::Pending,
                }
            })
        })
        .collect();
    guard.set_pending_plan(json!({
        "drop": {
            "entry_branches": dropped_entry_branches,
            "remote_deletions": remote_deletion_intents,
        }
    }));

    // Build the rebase todo list, omitting dropped commits
    let drop_indices: Vec<usize> = drop_positions.iter().map(|p| p - 1).collect();
    let kept_entries: Vec<&crate::stack::StackEntry> = stack_obj
        .entries
        .iter()
        .enumerate()
        .filter(|(i, _)| !drop_indices.contains(i))
        .map(|(_, e)| e)
        .collect();

    // Perform rebase omitting dropped commits
    let base_oid = stack_obj.rewrite_base_oid(&repo)?;

    let mut rebase_todo = String::new();
    for entry in &kept_entries {
        rebase_todo.push_str(&format!("pick {}\n", entry.oid));
    }

    let unique_id = std::process::id();
    let todo_file = std::env::temp_dir().join(format!("gg-drop-todo-{}", unique_id));
    std::fs::write(&todo_file, &rebase_todo)?;

    let editor_script = format!("#!/bin/sh\ncat {} > \"$1\"", todo_file.display());
    let script_file = std::env::temp_dir().join(format!("gg-drop-editor-{}.sh", unique_id));
    {
        let mut f = std::fs::File::create(&script_file)?;
        f.write_all(editor_script.as_bytes())?;
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = std::fs::metadata(&script_file)?.permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&script_file, perms)?;
    }

    let output = std::process::Command::new("git")
        .env("GIT_SEQUENCE_EDITOR", script_file.to_str().unwrap())
        .args(["rebase", "-i", &base_oid.to_string()])
        .output()?;

    let _ = std::fs::remove_file(&todo_file);
    let _ = std::fs::remove_file(&script_file);

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        if stderr.contains("CONFLICT") || stderr.contains("conflict") {
            let _ = operations::remember_interrupted_rebase_operation(&repo, guard.id());
            return Err(GgError::RebaseConflict);
        }
        return Err(GgError::Other(format!("Rebase failed: {}", stderr)));
    }

    // Normalize GG metadata after stack shape change
    let rewritten_stack = Stack::load(&repo, &config)?;
    git::normalize_stack_metadata(&repo, &rewritten_stack)?;

    // Clean up per-commit branches for dropped commits
    for branch_name in &dropped_entry_branches {
        // Delete local branch (ignore errors if it doesn't exist)
        let _ = repo
            .find_branch(branch_name, git2::BranchType::Local)
            .and_then(|mut b| b.delete());
    }

    let remaining = stack_obj.len() - dropped_entries.len();

    // Finalize the op record with post-mutation refs. Drop is purely
    // local; no remote effects.
    guard.finalize_with_scope(
        &repo,
        &config,
        SnapshotScope::AllUserBranches,
        vec![],
        false,
    )?;

    // Publish deletion authority only after the local Drop and its undo record
    // are durable. Branches without a trusted remote OID produce no intent.
    config.queue_remote_branch_deletions(remote_deletion_intents);
    config.save(repo.commondir())?;

    if options.json {
        print_json(&DropResponse {
            version: OUTPUT_VERSION,
            drop: DropResultJson {
                dropped: dropped_entries,
                remaining,
            },
        });
    } else {
        println!(
            "{} Dropped {} commit(s), {} remaining",
            style("OK").green().bold(),
            drop_positions.len(),
            remaining
        );
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_drop_options_default() {
        let opts = DropOptions::default();
        assert!(opts.targets.is_empty());
        assert!(!opts.force);
        assert!(!opts.yes);
        assert!(!opts.json);
    }

    #[test]
    fn test_drop_options_with_values() {
        let opts = DropOptions {
            targets: vec!["1".to_string(), "c-abc1234".to_string()],
            force: true,
            yes: false,
            json: false,
        };
        assert_eq!(opts.targets.len(), 2);
        assert!(opts.force);
    }

    #[test]
    fn test_drop_options_yes_without_force() {
        // Non-interactive callers (CI, MCP) should be able to skip the
        // prompt without silently bypassing the immutability guard.
        let opts = DropOptions {
            targets: vec!["2".to_string()],
            force: false,
            yes: true,
            json: true,
        };
        assert!(!opts.force);
        assert!(opts.yes);
    }
}
