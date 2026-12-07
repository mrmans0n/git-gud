//! Git operations for git-gud
//!
//! Provides utilities for repository discovery, branch management,
//! commit traversal, and rebase operations.

use std::borrow::Cow;
use std::fs::{self, File};
use std::path::Path;
use std::process::Command;
use std::time::Duration;

/// Default timeout in seconds for acquiring the index.lock
const INDEX_LOCK_TIMEOUT_SECS: u64 = 10;

use fs2::FileExt;
#[allow(unused_imports)]
use git2::Branch;
use git2::{BranchType, Commit, Oid, Repository, Signature, Sort};
use regex::Regex;

use crate::error::{GgError, Result};

/// Prefix for GG-ID trailers in commit messages
pub const GG_ID_PREFIX: &str = "GG-ID:";
/// Prefix for GG-Parent trailers in commit messages
pub const GG_PARENT_PREFIX: &str = "GG-Parent:";

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct MetadataRewriteCounts {
    pub gg_ids_added: usize,
    pub gg_parents_updated: usize,
    pub gg_parents_removed: usize,
}

/// Open the repository at the current directory or its parents
pub fn open_repo() -> Result<Repository> {
    Repository::discover(".").map_err(|_| GgError::NotInRepo)
}

/// Per-clone gg state directory at `<commondir>/gg`.
///
/// Uses `commondir()` (not `path()`) so worktrees share a single operation
/// log and config with the main working copy.
pub fn gg_dir(repo: &Repository) -> std::path::PathBuf {
    repo.commondir().join("gg")
}

/// Create `<common_dir>/gg` if missing, syncing `common_dir` after a first
/// creation so the new directory entry survives a crash.
fn ensure_gg_dir_with_sync(
    common_dir: &Path,
    sync: &mut dyn FnMut(&Path) -> std::io::Result<()>,
) -> Result<std::path::PathBuf> {
    let gg_dir = common_dir.join("gg");
    crate::durable::create_dir_all_durable(&gg_dir, sync)?;
    Ok(gg_dir)
}

/// Operation lock handle that automatically releases on drop
#[derive(Debug)]
pub struct OperationLock {
    _lock_file: File, // gg/operation.lock (existing flock)
}

impl Drop for OperationLock {
    fn drop(&mut self) {
        // gg/operation.lock flock released automatically via File drop
    }
}

/// Acquire an exclusive operation lock to prevent concurrent gg operations.
///
/// This function implements locking in two layers:
/// 1. Checks for `.git/index.lock` — if git is running, waits or fails
///    (prevents gg from conflicting with an active git operation)
/// 2. Acquires `.git/gg/operation.lock` with flock to block other gg instances
///
/// Note: We don't CREATE index.lock ourselves because libgit2 also checks
/// it internally, and creating it would block gg's own git2 operations.
/// This means git can still start while gg is running (best-effort detection).
///
/// Returns a lock handle that will automatically release when dropped.
pub fn acquire_operation_lock(repo: &Repository, operation: &str) -> Result<OperationLock> {
    acquire_operation_lock_with_timeout_and_silent(repo, operation, INDEX_LOCK_TIMEOUT_SECS, false)
}

pub fn acquire_operation_lock_silent(
    repo: &Repository,
    operation: &str,
    silent: bool,
) -> Result<OperationLock> {
    acquire_operation_lock_with_timeout_and_silent(repo, operation, INDEX_LOCK_TIMEOUT_SECS, silent)
}

/// Test-only file coordination for the sync lock-ordering integration test.
pub fn signal_sync_test_before_lock() -> Result<()> {
    #[cfg(debug_assertions)]
    if let Some(path) = std::env::var_os("GG_TEST_SYNC_BEFORE_LOCK") {
        fs::write(path, b"ready")?;
    }
    Ok(())
}

/// Test-only pause after sync acquires the operation lock and before config load.
pub fn wait_for_sync_test_release() -> Result<()> {
    #[cfg(debug_assertions)]
    if let (Some(ready), Some(release)) = (
        std::env::var_os("GG_TEST_SYNC_LOCKED"),
        std::env::var_os("GG_TEST_SYNC_RELEASE"),
    ) {
        fs::write(ready, b"ready")?;
        let release = std::path::PathBuf::from(release);
        while !release.exists() {
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    Ok(())
}

/// Internal version with configurable timeout (for testing)
#[cfg(test)]
pub(crate) fn acquire_operation_lock_with_timeout(
    repo: &Repository,
    operation: &str,
    timeout_secs: u64,
) -> Result<OperationLock> {
    acquire_operation_lock_with_timeout_and_silent(repo, operation, timeout_secs, false)
}

pub(crate) fn acquire_operation_lock_with_timeout_and_silent(
    repo: &Repository,
    operation: &str,
    timeout_secs: u64,
    silent: bool,
) -> Result<OperationLock> {
    let lock = acquire_lock_file(repo, operation, timeout_secs, silent)?;
    // Every mutating command holds this lock: stop it before any change when
    // a newer gg wrote the repository's config.
    crate::config::Config::ensure_writable(repo.commondir())?;
    Ok(lock)
}

/// Take the operation lock for a command that only reads repository state
/// (`gg reconcile --dry-run`): it serializes with mutating commands but runs
/// even when a newer gg wrote the config.
pub fn acquire_operation_lock_for_inspection(
    repo: &Repository,
    operation: &str,
) -> Result<OperationLock> {
    acquire_lock_file(repo, operation, INDEX_LOCK_TIMEOUT_SECS, false)
}

fn acquire_lock_file(
    repo: &Repository,
    operation: &str,
    timeout_secs: u64,
    silent: bool,
) -> Result<OperationLock> {
    // --- Step 1: Check for index.lock (detect if git is running) ---
    // Use repo.path() for per-worktree index.lock
    let git_dir = repo.path();
    let index_lock_path = git_dir.join("index.lock");
    let index_timeout = Duration::from_secs(timeout_secs);
    let index_start = std::time::Instant::now();

    // Wait for any existing index.lock to be released
    let mut warned = false;
    while index_lock_path.exists() {
        if !silent && !warned {
            eprintln!(
                "{} Waiting for git operation to complete (index.lock exists)...",
                console::style("Note:").cyan().bold()
            );
            warned = true;
        }
        if index_start.elapsed() >= index_timeout {
            return Err(GgError::GitOperationInProgress(
                "git operation timed out".to_string(),
                index_lock_path.display().to_string(),
            ));
        }
        // Note: narrow TOCTOU gap between exists() check and gg lock acquisition
        // is acceptable for best-effort detection
        std::thread::sleep(Duration::from_millis(100));
    }

    // --- Step 2: gg/operation.lock management (blocks other gg instances) ---
    let gg_dir = ensure_gg_dir_with_sync(repo.commondir(), &mut crate::durable::sync_dir)?;

    let lock_path = gg_dir.join("operation.lock");

    // Try to open or create lock file
    let lock_file = File::create(&lock_path)?;

    // Try to acquire exclusive lock with timeout
    let timeout = Duration::from_secs(10);
    let start = std::time::Instant::now();

    loop {
        match lock_file.try_lock_exclusive() {
            Ok(()) => {
                // Successfully acquired lock
                // Write operation info for debugging
                let info = format!("operation: {}\npid: {}\n", operation, std::process::id());
                let _ = fs::write(&lock_path, info);

                return Ok(OperationLock {
                    _lock_file: lock_file,
                });
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                // Lock is held by another process
                if start.elapsed() >= timeout {
                    // Try to read lock info for better error message
                    let lock_info = fs::read_to_string(&lock_path)
                        .unwrap_or_else(|_| "unknown operation".to_string());

                    return Err(GgError::Other(format!(
                        "Another gg operation is currently running.\n\
                         Lock info:\n{}\n\
                         If no other gg process is running, the lock may be stale.\n\
                         You can manually remove: {}",
                        lock_info.trim(),
                        lock_path.display()
                    )));
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            Err(e) => return Err(e.into()),
        }
    }
}

/// Acquire the operation lock AND write a `Pending` operation record.
///
/// The returned [`crate::operations::OperationGuard`] must have `finalize`
/// called on the success path. Dropping without finalize leaves the record
/// `Pending` on disk; the sweep promotes it to `Interrupted` on the next
/// lock acquisition (after `PENDING_STALENESS_MS`).
///
/// This is the instrumentation sibling of [`acquire_operation_lock`]. The
/// original function stays unchanged for callers that do not need to
/// record (e.g. `gg continue` / `gg abort`).
///
/// Callers that need to gate recording on pre-mutation validation (e.g.
/// the immutability guard) should instead use [`acquire_operation_lock`]
/// combined with [`begin_recorded_op`] so that rejected operations never
/// pollute the op log.
pub fn acquire_operation_lock_and_record(
    repo: &Repository,
    config: &crate::config::Config,
    kind: crate::operations::OperationKind,
    args: Vec<String>,
    stack_name: Option<String>,
    scope: crate::operations::SnapshotScope<'_>,
) -> Result<(OperationLock, crate::operations::OperationGuard)> {
    let op_name = format!("{kind:?}").to_lowercase();
    let lock = acquire_operation_lock(repo, &op_name)?;
    let guard = begin_recorded_op(repo, config, kind, args, stack_name, scope)?;
    Ok((lock, guard))
}

/// Write a `Pending` operation record, assuming the caller already holds
/// the operation lock (via [`acquire_operation_lock`]).
///
/// This is the half of [`acquire_operation_lock_and_record`] that runs
/// *after* lock acquisition. Split out so instrumented commands can do
/// pre-mutation validation (e.g. immutability checks) without polluting
/// the op log with rejected operations: acquire the lock first, validate,
/// then call this helper immediately before mutating.
///
/// The returned guard MUST be `finalize`d on the success path — dropping
/// it leaves the record `Pending` on disk for the sweep to promote to
/// `Interrupted`.
pub fn begin_recorded_op(
    repo: &Repository,
    config: &crate::config::Config,
    kind: crate::operations::OperationKind,
    args: Vec<String>,
    stack_name: Option<String>,
    scope: crate::operations::SnapshotScope<'_>,
) -> Result<crate::operations::OperationGuard> {
    use crate::operations::{self, now_ms, OperationStore};

    // 1. Sweep stale Pending records. Swallows all errors.
    let gg_dir_path = gg_dir(repo);
    let store = OperationStore::new(&gg_dir_path);
    store.sweep_pending(now_ms());

    // 2. Capture refs_before. Snapshot errors propagate — if we can't read
    //    refs we can't safely record anything.
    let refs_before = operations::snapshot_refs(repo, config, scope)?;

    // 3. Write the Pending record, or the next checkpoint of the invocation's
    //    record inside an `operations::InvocationScope`.
    operations::open_segment(store, kind, args, stack_name, refs_before)
}

/// Find the base branch (main, master, or trunk)
pub fn find_base_branch(repo: &Repository) -> Result<String> {
    for branch_name in &["main", "master", "trunk"] {
        if repo.find_branch(branch_name, BranchType::Local).is_ok() {
            return Ok(branch_name.to_string());
        }
        // Also check remote branches
        let remote_name = format!("origin/{}", branch_name);
        if repo
            .find_reference(&format!("refs/remotes/{}", remote_name))
            .is_ok()
        {
            return Ok(branch_name.to_string());
        }
    }
    Err(GgError::NoBaseBranch)
}

/// Get the current branch name, if on a branch
pub fn current_branch_name(repo: &Repository) -> Option<String> {
    let head = repo.head().ok()?;
    if head.is_branch() {
        head.shorthand().ok().map(|s| s.to_string())
    } else {
        None
    }
}

/// Parse a stack branch name into (username, stack_name)
/// Note: Entry branches (username/stack--entry_id) should NOT be parsed as stack branches
pub fn parse_stack_branch(branch_name: &str) -> Option<(String, String)> {
    let parts: Vec<&str> = branch_name.split('/').collect();
    if parts.len() == 2 {
        // Exclude entry branches which have "--" in the stack name portion
        if parts[1].contains("--") {
            return None;
        }
        Some((parts[0].to_string(), parts[1].to_string()))
    } else {
        None
    }
}

/// Parse an entry branch name into (username, stack_name, entry_id)
/// Format: username/stack_name--entry_id
pub fn parse_entry_branch(branch_name: &str) -> Option<(String, String, String)> {
    let parts: Vec<&str> = branch_name.split('/').collect();
    if parts.len() == 2 && parts[1].contains("--") {
        let stack_parts: Vec<&str> = parts[1].split("--").collect();
        if stack_parts.len() == 2 {
            Some((
                parts[0].to_string(),
                stack_parts[0].to_string(),
                stack_parts[1].to_string(),
            ))
        } else {
            None
        }
    } else {
        None
    }
}

/// Format a stack branch name
pub fn format_stack_branch(username: &str, stack_name: &str) -> String {
    format!("{}/{}", username, stack_name)
}

/// Format a remote branch name for a specific entry
pub fn format_entry_branch(username: &str, stack_name: &str, entry_id: &str) -> String {
    format!("{}/{}--{}", username, stack_name, entry_id)
}

/// Find the first entry branch for a stack (username/stack_name--*)
pub fn find_entry_branch_for_stack(
    repo: &Repository,
    username: &str,
    stack_name: &str,
) -> Option<String> {
    let branches = repo.branches(Some(BranchType::Local)).ok()?;
    for (branch, _) in branches.flatten() {
        if let Ok(Some(name)) = branch.name() {
            if let Some((branch_user, branch_stack, _entry_id)) = parse_entry_branch(name) {
                if branch_user == username && branch_stack == stack_name {
                    return Some(name.to_string());
                }
            }
        }
    }
    None
}

/// Check if a branch is the HEAD of any worktree
/// Returns the worktree name if the branch is checked out, None otherwise
pub fn is_branch_checked_out_in_worktree(repo: &Repository, branch_name: &str) -> Option<String> {
    if let Ok(worktrees) = repo.worktrees() {
        for name in worktrees.iter().flatten().flatten() {
            if let Ok(wt) = repo.find_worktree(name) {
                // Open repo from worktree to check its HEAD
                if let Ok(wt_repo) = Repository::open_from_worktree(&wt) {
                    if let Some(head_name) = current_branch_name(&wt_repo) {
                        if head_name == branch_name {
                            return Some(name.to_string());
                        }
                    }
                }
            }
        }
    }
    None
}

/// Try to prune a worktree if it's stale (directory no longer exists)
/// Returns true if the worktree was pruned successfully
pub fn try_prune_worktree(repo: &Repository, wt_name: &str) -> bool {
    if let Ok(wt) = repo.find_worktree(wt_name) {
        if wt.validate().is_err() {
            // Worktree is stale, try to prune it
            if wt
                .prune(Some(
                    git2::WorktreePruneOptions::new()
                        .working_tree(true)
                        .valid(false)
                        .locked(false),
                ))
                .is_ok()
            {
                return true;
            }
        }
    }
    false
}

/// Remove a worktree using git CLI
/// This handles both stale and valid worktrees
pub fn remove_worktree(wt_name: &str) -> Result<()> {
    run_git_command(&["worktree", "remove", wt_name, "--force"])?;
    Ok(())
}

/// Check if the working directory is clean
/// Only checks for actual changes (modified, staged, deleted, etc.)
/// Ignores untracked files and submodules to match `git status` behavior
pub fn is_working_directory_clean(repo: &Repository) -> Result<bool> {
    use git2::StatusOptions;

    let mut opts = StatusOptions::new();
    opts.include_untracked(false)
        .include_ignored(false)
        .include_unmodified(false)
        .exclude_submodules(true);

    let statuses = repo.statuses(Some(&mut opts))?;
    Ok(statuses.is_empty())
}

/// Require a clean working directory, returning error if dirty
pub fn require_clean_working_directory(repo: &Repository) -> Result<()> {
    if !is_working_directory_clean(repo)? {
        return Err(GgError::DirtyWorkingDirectory);
    }
    Ok(())
}

// Hash the base name so names like "release" and "release/v2" can coexist
// as loose refs, even when the user switches between those bases.
fn sync_base_ref(stack_branch: &str, base_branch: &str) -> Result<String> {
    let key = Oid::hash_object(git2::ObjectType::Blob, base_branch.as_bytes())?;
    Ok(format!("refs/gg/sync-bases/{stack_branch}/{key}"))
}

/// Remember the freshly confirmed remote base without moving a local branch.
pub(crate) fn record_sync_base(
    repo: &Repository,
    stack: &crate::stack::Stack,
    base_oid: Oid,
) -> Result<()> {
    let name = sync_base_ref(&stack.branch_name(), &stack.base)?;
    repo.reference(&name, base_oid, true, "gg: record confirmed sync base")?;
    Ok(())
}

pub(crate) fn sync_base_oid(
    repo: &Repository,
    stack_branch: &str,
    base_branch: &str,
) -> Result<Option<Oid>> {
    match repo.refname_to_id(&sync_base_ref(stack_branch, base_branch)?) {
        Ok(oid) => Ok(Some(oid)),
        Err(error) if error.code() == git2::ErrorCode::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// A force-push can invalidate a previously confirmed landed prefix.
pub(crate) fn validate_sync_base(
    repo: &Repository,
    stack: &crate::stack::Stack,
    fresh_base: Oid,
) -> Result<()> {
    let branch = stack.branch_name();
    if let Some(previous) = sync_base_oid(repo, &branch, &stack.base)? {
        if previous != fresh_base && !repo.graph_descendant_of(fresh_base, previous)? {
            return Err(GgError::Other(format!(
                "Fetched base '{}' no longer contains the confirmed sync base {previous} for stack '{branch}'. Inspect the rewritten base before syncing.",
                stack.base
            )));
        }
    }
    Ok(())
}

/// Get all commits between base and stack tip (in order from base to tip)
/// Returns commit OIDs rather than Commit objects to avoid lifetime issues
/// If `stack_branch` is provided, use that branch instead of HEAD (for detached HEAD mode)
pub fn get_stack_commit_oids(
    repo: &Repository,
    base_branch: &str,
    stack_branch: Option<&str>,
) -> Result<Vec<Oid>> {
    if let Some(branch) = stack_branch {
        let tip = repo.refname_to_id(&format!("refs/heads/{branch}"))?;
        get_stack_commit_oids_from_tip(repo, base_branch, Some(branch), tip)
    } else {
        let head = repo.head()?;
        let detached_stack;
        let branch = if head.is_branch() {
            Some(head.shorthand()?)
        } else {
            detached_stack = crate::stack::read_current_stack(repo.path());
            detached_stack.as_deref()
        };
        get_stack_commit_oids_from_tip(repo, base_branch, branch, head.peel_to_commit()?.id())
    }
}

pub(crate) fn configured_base_oid(repo: &Repository, base_branch: &str) -> Result<Oid> {
    repo.revparse_single(base_branch)
        .or_else(|_| repo.revparse_single(&format!("origin/{base_branch}")))
        .map(|base| base.id())
        .map_err(|_| GgError::NoBaseBranch)
}

/// Exclude commits reachable from either the local base or the last confirmed sync base.
pub(crate) fn stack_revwalk<'repo>(
    repo: &'repo Repository,
    base_branch: &str,
    stack_branch: Option<&str>,
    tip_oid: Oid,
) -> Result<git2::Revwalk<'repo>> {
    let base_oid = configured_base_oid(repo, base_branch)?;

    let mut revwalk = repo.revwalk()?;
    revwalk.set_sorting(Sort::TOPOLOGICAL | Sort::REVERSE)?;
    revwalk.push(tip_oid)?;
    revwalk.hide(base_oid)?;
    if let Some(branch) = stack_branch {
        if let Some(confirmed) = sync_base_oid(repo, branch, base_branch)? {
            revwalk.hide(confirmed)?;
        }
    }
    Ok(revwalk)
}

/// Get and validate all stack commits between a base branch and a specific tip.
pub(crate) fn get_stack_commit_oids_from_tip(
    repo: &Repository,
    base_branch: &str,
    stack_branch: Option<&str>,
    tip_oid: Oid,
) -> Result<Vec<Oid>> {
    let revwalk = stack_revwalk(repo, base_branch, stack_branch, tip_oid)?;

    let mut oids = Vec::new();
    for oid_result in revwalk {
        let oid = oid_result?;
        let commit = repo.find_commit(oid)?;

        // Check for merge commits
        if commit.parent_count() > 1 {
            return Err(GgError::MergeCommitInStack);
        }

        oids.push(oid);
    }

    Ok(oids)
}

/// Extract the GG-ID from a commit message (case-insensitive)
pub fn get_gg_id(commit: &Commit) -> Option<String> {
    let message = commit.message().ok()?;
    let re = Regex::new(r"(?i)^GG-ID:\s*(.+)$").ok()?;

    for line in message.lines() {
        if let Some(captures) = re.captures(line.trim()) {
            let raw = captures.get(1).map(|m| m.as_str().trim())?;
            return normalize_gg_id(raw);
        }
    }
    None
}

/// Generate a new GG-ID
pub fn generate_gg_id() -> String {
    format!("c-{}", &uuid::Uuid::new_v4().to_string()[..7])
}

/// Extract the GG-Parent from a commit message (case-insensitive)
pub fn get_gg_parent(commit: &Commit) -> Option<String> {
    let message = commit.message().ok()?;
    let re = Regex::new(r"(?i)^GG-Parent:\s*(.+)$").ok()?;

    for line in message.lines() {
        if let Some(captures) = re.captures(line.trim()) {
            let raw = captures.get(1).map(|m| m.as_str().trim())?;
            return normalize_gg_id(raw);
        }
    }
    None
}

/// Add or update GG-ID trailer in a message
pub fn set_gg_id_in_message(message: &str, gg_id: &str) -> String {
    let re = Regex::new(r"(?im)^GG-ID:\s*.+$").unwrap();

    if re.is_match(message) {
        // Replace existing GG-ID
        re.replace(message, format!("{} {}", GG_ID_PREFIX, gg_id))
            .to_string()
    } else {
        append_trailer(message, &format!("{} {}", GG_ID_PREFIX, gg_id))
    }
}

/// Append a trailer line to a message.
///
/// The line joins the message's final paragraph when that paragraph is
/// already a trailer block, so git (`interpret-trailers`, `%(trailers)`) keeps
/// reading every trailer. Otherwise it opens a new paragraph. The subject is
/// never treated as a trailer block, even when it reads like one (`fix: x`).
fn append_trailer(message: &str, line: &str) -> String {
    let trimmed = message.trim_end();
    if trimmed.is_empty() {
        return line.to_string();
    }
    let separator = match trimmed.rfind("\n\n") {
        Some(index) if is_trailer_block(&trimmed[index + 2..]) => "\n",
        _ => "\n\n",
    };
    format!("{trimmed}{separator}{line}")
}

/// Whether every line of a paragraph is a `Token: value` trailer or a folded
/// continuation of one, the way git recognises a trailer block.
fn is_trailer_block(paragraph: &str) -> bool {
    let token = Regex::new(r"^[A-Za-z0-9][A-Za-z0-9-]*\s*:").unwrap();
    let mut lines = paragraph.lines();
    lines.next().is_some_and(|first| token.is_match(first))
        && lines.all(|line| token.is_match(line) || line.starts_with([' ', '\t']))
}

/// Add, update, or remove GG-Parent trailer in a message
pub fn set_gg_parent_in_message(message: &str, gg_parent: Option<&str>) -> String {
    let re = Regex::new(r"(?im)^GG-Parent:\s*.+\n?").unwrap();
    let line = gg_parent.map(|parent| format!("{} {}", GG_PARENT_PREFIX, parent));

    // An unchanged parent keeps the message's layout, including the separate
    // GG-Parent paragraph older gg wrote, so its commit is not rewritten.
    let mut existing = re.find_iter(message);
    if let (Some(line), Some(only), None) = (&line, existing.next(), existing.next()) {
        if only.as_str().trim_end() == line {
            return message.trim_end().to_string();
        }
    }

    let without_parent = re.replace_all(message, "").to_string();
    match line {
        Some(line) => append_trailer(&without_parent, &line),
        None => without_parent.trim_end().to_string(),
    }
}

/// Strip GG-ID trailer from a message (for MR titles/descriptions)
pub fn strip_gg_id_from_message(message: &str) -> String {
    let re = Regex::new(r"(?im)^GG-ID:\s*.+\n?").unwrap();
    let result = re.replace_all(message, "");
    result.trim_end().to_string()
}

/// Strip GG-Parent trailer from a message
pub fn strip_gg_parent_from_message(message: &str) -> String {
    set_gg_parent_in_message(message, None)
}

/// Normalize GG-ID + GG-Parent trailers in one pass.
/// Returns the rewritten message and whether each trailer was changed.
pub fn normalize_gg_metadata_in_message(
    message: &str,
    expected_gg_id: &str,
    expected_parent: Option<&str>,
) -> (String, bool, bool, bool) {
    let had_gg_id = Regex::new(r"(?im)^GG-ID:\s*.+$").unwrap().is_match(message);
    let current_parent = Regex::new(r"(?im)^GG-Parent:\s*(.+)$")
        .unwrap()
        .captures_iter(message)
        .next()
        .and_then(|c| c.get(1).map(|m| m.as_str().trim().to_string()))
        .and_then(|id| normalize_gg_id(&id));

    let with_id = set_gg_id_in_message(message, expected_gg_id);
    let normalized = set_gg_parent_in_message(&with_id, expected_parent);

    let id_added = !had_gg_id;
    let parent_removed = expected_parent.is_none() && current_parent.is_some();
    let parent_updated = expected_parent.is_some() && current_parent.as_deref() != expected_parent;

    (normalized, id_added, parent_updated, parent_removed)
}

/// Rewrite stack commit metadata to enforce GG-ID and GG-Parent invariants.
pub fn normalize_stack_metadata(
    repo: &Repository,
    stack: &crate::stack::Stack,
) -> Result<MetadataRewriteCounts> {
    if stack.entries.is_empty() {
        return Ok(MetadataRewriteCounts::default());
    }

    // In detached-HEAD mode, remember the original OID so we can remap HEAD to
    // the rewritten commit when that commit is part of this stack rewrite.
    let detached_head_oid = if repo.head_detached()? {
        Some(repo.head()?.peel_to_commit()?.id())
    } else {
        None
    };

    let mut rewritten_oids = std::collections::HashMap::<Oid, Oid>::new();
    let sync_base = sync_base_oid(repo, &stack.branch_name(), &stack.base)?;
    let mut previous_gg_id = stack
        .landed_parent_gg_id(repo, sync_base)?
        .map(Cow::Borrowed);
    let mut counts = MetadataRewriteCounts::default();
    let mut tip_oid: Option<Oid> = None;

    for entry in &stack.entries {
        let original_commit = repo.find_commit(entry.oid)?;
        let original_message = original_commit.message().unwrap_or("");
        let effective_gg_id = entry
            .gg_id
            .as_deref()
            .map_or_else(|| Cow::Owned(generate_gg_id()), Cow::Borrowed);

        // Changing spacing or case in already valid trailers would republish
        // a different commit after sync kept this entry on its original parent.
        let new_message = if sync_base.is_some()
            && entry.gg_id.is_some()
            && entry.gg_parent.as_deref() == previous_gg_id.as_deref()
            && original_message
                .lines()
                .filter(|line| {
                    line.trim_start()
                        .get(..GG_PARENT_PREFIX.len())
                        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(GG_PARENT_PREFIX))
                })
                .count()
                == usize::from(previous_gg_id.is_some())
        {
            Cow::Borrowed(original_message)
        } else {
            let (message, added, updated, removed) = normalize_gg_metadata_in_message(
                original_message,
                &effective_gg_id,
                previous_gg_id.as_deref(),
            );
            counts.gg_ids_added += usize::from(added);
            counts.gg_parents_updated += usize::from(updated);
            counts.gg_parents_removed += usize::from(removed);
            Cow::Owned(message)
        };

        let rewritten_parent = original_commit
            .parent_ids()
            .next()
            .and_then(|parent| rewritten_oids.get(&parent).copied());
        let new_oid = if new_message != original_message || rewritten_parent.is_some() {
            let parents = original_commit
                .parent_ids()
                .enumerate()
                .map(|(i, oid)| {
                    repo.find_commit(if i == 0 {
                        rewritten_parent.unwrap_or(oid)
                    } else {
                        oid
                    })
                })
                .collect::<std::result::Result<Vec<_>, _>>()?;
            let parent_refs: Vec<&Commit> = parents.iter().collect();

            repo.commit(
                None,
                &original_commit.author(),
                &original_commit.committer(),
                &new_message,
                &original_commit.tree()?,
                &parent_refs,
            )?
        } else {
            original_commit.id()
        };

        if new_oid != entry.oid {
            rewritten_oids.insert(entry.oid, new_oid);
        }
        previous_gg_id = Some(effective_gg_id);
        tip_oid = Some(new_oid);
    }

    if tip_oid == stack.last().map(|entry| entry.oid) {
        return Ok(counts);
    }

    let target_refname = {
        let stack_refname = format!("refs/heads/{}/{}", stack.username, stack.name);
        if repo.find_reference(&stack_refname).is_ok() {
            stack_refname
        } else {
            let head = repo.head()?;
            if let Ok(branch_name) = head.shorthand() {
                format!("refs/heads/{}", branch_name)
            } else {
                return Err(GgError::Other(format!(
                    "Cannot normalize metadata: missing stack branch ref {} while HEAD is detached",
                    stack_refname
                )));
            }
        }
    };

    if let Some(tip_oid) = tip_oid {
        repo.reference(&target_refname, tip_oid, true, "gg: normalize GG metadata")?;
    }

    if let Some(remapped_head_oid) = detached_head_oid
        .and_then(|original_head_oid| rewritten_oids.get(&original_head_oid).copied())
    {
        repo.set_head_detached(remapped_head_oid)?;
    }

    Ok(counts)
}

fn extract_description_from_message(message: &str) -> Option<String> {
    let stripped = strip_gg_parent_from_message(&strip_gg_id_from_message(message));
    let newline_idx = stripped.find('\n')?;
    let description = stripped[newline_idx + 1..].trim();
    if description.is_empty() {
        None
    } else {
        Some(description.to_string())
    }
}

/// Get the commit message title (first line)
pub fn get_commit_title(commit: &Commit) -> String {
    commit
        .summary()
        .ok()
        .flatten()
        .unwrap_or("<no summary>")
        .to_string()
}

/// Get the commit message description (body), if present
pub fn get_commit_description(commit: &Commit) -> Option<String> {
    let message = commit.message().ok()?;
    extract_description_from_message(message)
}

/// Checkout a branch by name
pub fn checkout_branch(repo: &Repository, branch_name: &str) -> Result<()> {
    let refname = format!("refs/heads/{}", branch_name);
    let obj = repo.revparse_single(&refname)?;

    repo.checkout_tree(&obj, None)?;
    repo.set_head(&refname)?;
    Ok(())
}

/// Ensure HEAD is attached to the given branch.
///
/// In git worktrees, `git rebase ... <branch>` can leave HEAD detached even
/// though the branch ref has been updated correctly. This function detects
/// that situation and re-attaches HEAD to the branch using `git symbolic-ref`.
///
/// Safety: only re-attaches when HEAD and the branch tip point to the same
/// commit, so it won't silently move HEAD to an unexpected location.
///
/// Note: we use `git symbolic-ref` instead of `repo.set_head()` because the
/// latter performs a `git_branch_is_checked_out` check that refuses to point
/// HEAD at a branch that is checked out in another worktree — which is exactly
/// the scenario we need to fix.
pub fn ensure_branch_attached(repo: &Repository, branch_name: &str) -> Result<()> {
    if repo.head_detached()? {
        let head_oid = repo.head()?.peel_to_commit()?.id();
        let refname = format!("refs/heads/{}", branch_name);
        // Only re-attach if branch tip matches HEAD
        if let Ok(branch_ref) = repo.find_reference(&refname) {
            if let Ok(branch_commit) = branch_ref.peel_to_commit() {
                if head_oid == branch_commit.id() {
                    run_git_command_in_repo(repo, &["symbolic-ref", "HEAD", &refname])?;
                }
            }
        }
    }
    Ok(())
}

/// Move a branch to point at the current HEAD commit
pub fn move_branch_to_head(repo: &Repository, branch_name: &str) -> Result<()> {
    let head_oid = repo.head()?.peel_to_commit()?.id();
    let mut reference = repo.find_reference(&format!("refs/heads/{}", branch_name))?;
    reference.set_target(head_oid, "gg lint: update branch")?;
    Ok(())
}

/// Checkout a specific commit (detached HEAD)
pub fn checkout_commit(repo: &Repository, commit: &Commit) -> Result<()> {
    let obj = commit.as_object();
    repo.checkout_tree(obj, None)?;
    repo.set_head_detached(commit.id())?;
    Ok(())
}

/// Get the repository signature
pub fn get_signature(repo: &Repository) -> Result<Signature<'static>> {
    repo.signature().map_err(GgError::Git)
}

/// Run git command as subprocess (for operations git2 doesn't support well)
pub fn run_git_command(args: &[&str]) -> Result<String> {
    execute_git_command(Command::new("git"), args)
}

fn run_git_command_in_repo(repo: &Repository, args: &[&str]) -> Result<String> {
    let workdir = repo.workdir().ok_or_else(|| {
        GgError::Other("Cannot run a worktree Git command in a bare repository".to_string())
    })?;
    let mut command = Command::new("git");
    command
        .arg("--git-dir")
        .arg(repo.path())
        .arg("--work-tree")
        .arg(workdir)
        .current_dir(workdir);
    for variable in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_COMMON_DIR",
        "GIT_INDEX_FILE",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_NAMESPACE",
    ] {
        command.env_remove(variable);
    }
    execute_git_command(command, args)
}

fn execute_git_command(mut command: Command, args: &[&str]) -> Result<String> {
    let output = command.args(args).output()?;

    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr);
        Err(GgError::Other(format!(
            "git {} failed: {}",
            args.join(" "),
            stderr
        )))
    }
}

/// Fetch from origin and prune stale remote-tracking refs
/// This ensures we have up-to-date remote state before operations like sync
pub fn fetch_and_prune() -> Result<()> {
    // Using subprocess because git2's fetch requires complex auth callback setup
    let output = std::process::Command::new("git")
        .args(["fetch", "origin", "--prune"])
        .output()?;
    if output.status.success() {
        Ok(())
    } else {
        Err(GgError::Other(format!(
            "git fetch origin --prune failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )))
    }
}

/// Get the OID of a remote branch, if it exists
/// Returns None if the remote branch doesn't exist
pub fn get_remote_branch_oid(repo: &Repository, branch_name: &str) -> Option<Oid> {
    let remote_ref = format!("refs/remotes/origin/{}", branch_name);
    repo.revparse_single(&remote_ref).ok().map(|obj| obj.id())
}

/// The tip of local `branch`. When the local branch is missing (for example in
/// a fresh clone), it is created from `refs/remotes/origin/<branch>`; an
/// existing local branch is always used as it is and never overwritten.
pub fn local_branch_tip_or_track_remote(repo: &Repository, branch: &str) -> Result<Oid> {
    if let Ok(local) = repo.find_branch(branch, git2::BranchType::Local) {
        return Ok(local.get().peel_to_commit()?.id());
    }
    let remote_ref = format!("refs/remotes/origin/{branch}");
    let commit = repo
        .find_reference(&remote_ref)
        .and_then(|reference| reference.peel_to_commit())
        .map_err(|_| {
            GgError::Other(format!(
                "Branch '{branch}' exists neither locally nor as {remote_ref}. Run `git fetch origin` (or `gg sync` to republish the stack) and retry."
            ))
        })?;
    repo.branch(branch, &commit, false)?;
    Ok(commit.id())
}

/// Count how many commits `local_ref` is behind `upstream_ref`.
///
/// Returns an error if either ref cannot be resolved.
pub fn count_commits_behind(
    repo: &Repository,
    local_ref: &str,
    upstream_ref: &str,
) -> Result<usize> {
    let local_oid = repo.revparse_single(local_ref)?.id();
    let upstream_oid = repo.revparse_single(upstream_ref)?.id();
    let (_ahead, behind) = repo.graph_ahead_behind(local_oid, upstream_oid)?;
    Ok(behind)
}

/// Count how many commits on `upstream_ref` are not reachable from `local_ref`.
///
/// This uses merge-base to find the fork point, then counts commits from
/// merge-base to upstream. This is useful for determining if a branch needs
/// rebasing regardless of what local tracking branches look like.
///
/// Returns an error if either ref cannot be resolved or if no merge-base exists.
pub fn count_branch_behind_upstream(
    repo: &Repository,
    local_ref: &str,
    upstream_ref: &str,
) -> Result<usize> {
    let local_oid = repo.revparse_single(local_ref)?.id();
    let upstream_oid = repo.revparse_single(upstream_ref)?.id();

    let merge_base = repo.merge_base(local_oid, upstream_oid).map_err(|_| {
        GgError::Other("No merge-base found between branch and upstream".to_string())
    })?;

    // Count commits between merge_base and upstream
    let (_ahead, behind) = repo.graph_ahead_behind(merge_base, upstream_oid)?;
    Ok(behind)
}

/// Build the argv passed to `git push`.
///
/// Order: `push [--force | --force-with-lease] [--no-verify] origin <branch>`.
/// `hard_force` wins over `force_with_lease` when both are true, matching
/// `push_branch`'s existing contract.
fn build_push_args(
    branch_name: &str,
    force_with_lease: bool,
    hard_force: bool,
    no_verify: bool,
) -> Vec<&str> {
    let mut args: Vec<&str> = vec!["push"];
    if hard_force {
        args.push("--force");
    } else if force_with_lease {
        args.push("--force-with-lease");
    }
    if no_verify {
        args.push("--no-verify");
    }
    args.push("origin");
    args.push(branch_name);
    args
}

#[derive(Clone, Copy)]
struct PushOptions {
    force_with_lease: bool,
    hard_force: bool,
    no_verify: bool,
}

struct PushCommandOutput {
    success: bool,
    stderr: Vec<u8>,
}

fn run_push_command(args: &[&str]) -> Result<PushCommandOutput> {
    let target = format!("origin/{}", args.last().copied().unwrap_or_default());
    // A rejected push is a normal result for the caller (it parses stderr),
    // but the change point only counts an accepted push as applied.
    let mut rejected = None;
    let accepted = crate::change_point::run("git_push", &target, || {
        let output = Command::new("git").args(args).output()?;
        if output.status.success() {
            return Ok(output.stderr);
        }
        rejected = Some(output.stderr);
        Err(GgError::Other("git push rejected".to_string()))
    });
    match (accepted, rejected) {
        (_, Some(stderr)) => Ok(PushCommandOutput {
            success: false,
            stderr,
        }),
        (Ok(stderr), None) => Ok(PushCommandOutput {
            success: true,
            stderr,
        }),
        (Err(error), None) => Err(error),
    }
}

/// Push a branch to origin
///
/// - `force_with_lease`: Use --force-with-lease (safe force, recommended for stacked diffs)
/// - `hard_force`: Use --force (overrides force_with_lease, use only as escape hatch)
/// - `no_verify`: Forward `--no-verify` to `git push` (skips the `pre-push` hook only)
///
/// If force_with_lease fails with "stale info", retries without lease since
/// the remote branch may have been deleted (e.g., after a PR was merged).
/// The retry path honors `no_verify` the same way.
pub fn push_branch(
    branch_name: &str,
    force_with_lease: bool,
    hard_force: bool,
    no_verify: bool,
) -> Result<()> {
    push_branch_with_confirmation(
        branch_name,
        force_with_lease,
        hard_force,
        no_verify,
        confirm_force_push,
        || Ok(()),
    )
}

pub(crate) fn push_branch_with_confirmation(
    branch_name: &str,
    force_with_lease: bool,
    hard_force: bool,
    no_verify: bool,
    confirm_force: impl FnOnce(&str) -> bool,
    before_attempt: impl FnMut() -> Result<()>,
) -> Result<()> {
    push_branch_with_confirmation_and_runner(
        branch_name,
        PushOptions {
            force_with_lease,
            hard_force,
            no_verify,
        },
        atty::is(atty::Stream::Stdin),
        confirm_force,
        before_attempt,
        run_push_command,
    )
}

/// The `before_attempt` hook of a push whose first attempt is already
/// authorized and barriered by its caller: the first call does nothing; each
/// later call (the stale-lease forced retry) runs `authorize`, then
/// `mark_barrier`, and sets `failed` when either fails.
pub(crate) fn retry_attempt_hook<'a>(
    mut authorize: impl FnMut() -> Result<()> + 'a,
    mut mark_barrier: impl FnMut() -> Result<()> + 'a,
    failed: &'a std::cell::Cell<bool>,
) -> impl FnMut() -> Result<()> + 'a {
    let mut first_attempt = true;
    move || {
        if std::mem::take(&mut first_attempt) {
            return Ok(());
        }
        let result = authorize().and_then(|()| mark_barrier());
        if result.is_err() {
            failed.set(true);
        }
        result
    }
}

fn push_branch_with_confirmation_and_runner(
    branch_name: &str,
    options: PushOptions,
    interactive: bool,
    confirm_force: impl FnOnce(&str) -> bool,
    mut before_attempt: impl FnMut() -> Result<()>,
    mut run_push: impl FnMut(&[&str]) -> Result<PushCommandOutput>,
) -> Result<()> {
    let args = build_push_args(
        branch_name,
        options.force_with_lease,
        options.hard_force,
        options.no_verify,
    );

    before_attempt()?;
    let output = run_push(&args)?;

    if output.success {
        return Ok(());
    }

    // Push failed - parse stderr for better error messages
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stderr_str = stderr.trim();

    // Check for "stale info" error (force-with-lease conflict)
    if options.force_with_lease && !options.hard_force && stderr_str.contains("stale info") {
        // Check if we're in a non-interactive environment
        if !interactive {
            return Err(GgError::Other(format!(
                "Remote branch '{}' has been updated since your last fetch.\n\
                 This could mean someone else has pushed changes.\n\
                 \n\
                 To proceed safely:\n\
                 1. Run 'git fetch origin'\n\
                 2. Review the changes\n\
                 3. Run 'gg sync' again\n\
                 \n\
                 If you're certain you want to overwrite remote changes, run with --force flag.",
                branch_name
            )));
        }

        if !confirm_force(branch_name) {
            return Err(GgError::Other(
                "Push cancelled. Run 'git fetch origin' to update your local state.".to_string(),
            ));
        }

        let retry_args = build_push_args(branch_name, false, true, options.no_verify);
        before_attempt()?;
        let retry = run_push(&retry_args)?;
        if retry.success {
            return Ok(());
        }
        return Err(GgError::Other(format!(
            "git {} failed: {}",
            retry_args.join(" "),
            String::from_utf8_lossy(&retry.stderr)
        )));
    }

    // Parse stderr to extract hook errors vs git errors
    let (hook_error, git_error) = parse_push_error(stderr_str);

    Err(GgError::PushFailed {
        branch: branch_name.to_string(),
        hook_error,
        git_error,
    })
}

pub(crate) fn confirm_force_push(branch_name: &str) -> bool {
    use dialoguer::Confirm;

    eprintln!(
        "\n{} Remote branch '{}' has been updated since your last fetch.",
        console::style("Warning:").yellow().bold(),
        branch_name
    );
    eprintln!("This could mean someone else has pushed changes to this branch.");
    eprintln!();

    let should_force = Confirm::new()
        .with_prompt(format!(
            "Do you want to force-push and overwrite remote changes on '{}'?",
            branch_name
        ))
        .default(false)
        .interact()
        .unwrap_or(false);

    if should_force {
        eprintln!("{}", console::style("Force-pushing...").dim());
    }

    should_force
}

/// Parse git push stderr to separate hook errors from git errors
fn parse_push_error(stderr: &str) -> (Option<String>, Option<String>) {
    let lines: Vec<&str> = stderr.lines().collect();

    // Look for pre-push hook output (usually appears before "error: failed to push")
    // Hook output typically doesn't start with "error:" or "remote:"
    let mut hook_lines = Vec::new();
    let mut git_lines = Vec::new();

    for line in lines {
        let trimmed = line.trim();

        // Skip empty lines
        if trimmed.is_empty() {
            continue;
        }

        // Git error messages typically start with "error:" or "remote:"
        if trimmed.starts_with("error:") || trimmed.starts_with("remote:") {
            // Skip the generic "failed to push some refs" message (it's redundant)
            if !trimmed.contains("failed to push some refs") {
                git_lines.push(trimmed);
            }
        } else {
            // Assume this is hook output
            hook_lines.push(trimmed);
        }
    }

    let hook_error = if hook_lines.is_empty() {
        None
    } else {
        Some(hook_lines.join("\n"))
    };

    let git_error = if git_lines.is_empty() {
        None
    } else {
        Some(git_lines.join("\n"))
    };

    (hook_error, git_error)
}

/// Resolve a branch directly from the remote server.
pub fn get_live_remote_branch_oid(
    repo: &Repository,
    remote: &str,
    branch_name: &str,
) -> Result<Option<Oid>> {
    let workdir = repo
        .workdir()
        .ok_or_else(|| GgError::Other("Cannot inspect a remote branch from a bare repo".into()))?;
    let branch_ref = format!("refs/heads/{branch_name}");
    let lookup = Command::new("git")
        .args(["-C"])
        .arg(workdir)
        .args(["ls-remote", "--heads", remote, &branch_ref])
        .output()?;
    if !lookup.status.success() {
        return Err(GgError::Other(format!(
            "git ls-remote failed: {}",
            String::from_utf8_lossy(&lookup.stderr).trim()
        )));
    }

    let stdout = String::from_utf8_lossy(&lookup.stdout);
    let Some(oid_text) = stdout.lines().find_map(|line| {
        let mut fields = line.split_whitespace();
        let oid = fields.next()?;
        let remote_ref = fields.next()?;
        (remote_ref == branch_ref).then_some(oid)
    }) else {
        return Ok(None);
    };
    Ok(Some(Oid::from_str(oid_text)?))
}

/// Delete a remote branch only at the exact OID authorized by the caller.
pub fn delete_remote_branch_at_oid(
    repo: &Repository,
    remote: &str,
    branch_name: &str,
    expected_oid: Oid,
) -> Result<()> {
    delete_remote_branch_at_oid_classified(repo, remote, branch_name, expected_oid).map_err(
        |error| match error {
            GgError::ProviderRejected { message, .. } => GgError::Other(format!(
                "Remote deletion attempt for '{branch_name}' failed with an uncertain outcome; run `gg reconcile --dry-run` before retrying: {message}"
            )),
            other => other,
        },
    )
}

/// Like [`delete_remote_branch_at_oid`], but a push refused for that ref (at
/// its lease or by the server; see [`crate::provider_error::is_push_refused`])
/// is a `ProviderRejected`: nothing was deleted.
pub(crate) fn delete_remote_branch_at_oid_classified(
    repo: &Repository,
    remote: &str,
    branch_name: &str,
    expected_oid: Oid,
) -> Result<()> {
    let workdir = repo
        .workdir()
        .ok_or_else(|| GgError::Other("Cannot delete a remote branch from a bare repo".into()))?;
    let branch_ref = format!("refs/heads/{branch_name}");
    let lease = format!("--force-with-lease={branch_ref}:{expected_oid}");
    let delete_refspec = format!(":{branch_ref}");
    crate::change_point::run("git_delete", &format!("{remote}/{branch_name}"), || {
        let deletion = Command::new("git")
            .args(["-C"])
            .arg(workdir)
            .args(["push", &lease, remote, &delete_refspec])
            .output()?;
        if !deletion.status.success() {
            let stderr = String::from_utf8_lossy(&deletion.stderr);
            if crate::provider_error::is_push_refused(deletion.status.code(), &stderr, branch_name)
            {
                return Err(GgError::ProviderRejected {
                    action: format!("Remote deletion of '{branch_name}'"),
                    message: stderr.trim().to_string(),
                });
            }
            return Err(GgError::Other(format!(
                "Remote deletion attempt for '{branch_name}' failed with an uncertain outcome; run `gg reconcile --dry-run` before retrying: {}",
                stderr.trim()
            )));
        }

        Ok(())
    })
}

/// Force-push `oid` to `remote`/`branch_name`, leased on the branch's
/// `lease` tip: a remote that moved since is refused instead of overwritten.
///
/// A refusal of the ref (the lease check, or the server declining it) proved
/// nothing was changed and is `ProviderRejected`; any other failure leaves the
/// outcome open and is `Other` with git's message.
pub(crate) fn force_push_at_lease_classified(
    repo: &Repository,
    remote: &str,
    branch_name: &str,
    oid: Oid,
    lease: Oid,
) -> Result<()> {
    let workdir = repo
        .workdir()
        .ok_or_else(|| GgError::Other("Repository has no working directory".to_string()))?;
    let lease = format!("--force-with-lease=refs/heads/{branch_name}:{lease}");
    let refspec = format!("{oid}:refs/heads/{branch_name}");
    crate::change_point::run("git_push", &format!("{remote}/{branch_name}"), || {
        let output = Command::new("git")
            .args(["push", &lease, remote, &refspec])
            .current_dir(workdir)
            .output()
            .map_err(|error| GgError::Other(format!("Failed to push {branch_name}: {error}")))?;
        if output.status.success() {
            return Ok(());
        }
        let stderr = String::from_utf8_lossy(&output.stderr);
        if crate::provider_error::is_push_refused(output.status.code(), &stderr, branch_name) {
            return Err(GgError::ProviderRejected {
                action: format!("Force-push of '{branch_name}'"),
                message: stderr.trim().to_string(),
            });
        }
        Err(GgError::Other(stderr.trim().to_string()))
    })
}

/// Delete a remote branch using its current server tip as the lease.
///
/// This is appropriate for explicit cleanup commands. Deferred deletion flows
/// must call [`delete_remote_branch_at_oid`] with their previously authorized
/// version instead of adopting the current server tip.
pub fn delete_remote_branch(repo: &Repository, branch_name: &str) -> Result<Option<Oid>> {
    let Some(prior_oid) = get_live_remote_branch_oid(repo, "origin", branch_name)? else {
        return Ok(None);
    };
    delete_remote_branch_at_oid(repo, "origin", branch_name, prior_oid)?;
    Ok(Some(prior_oid))
}

/// Continue a rebase
pub fn rebase_continue() -> Result<()> {
    // Set GIT_EDITOR=true to avoid "Terminal is dumb, but EDITOR unset" errors
    // This allows rebase to continue without requiring an interactive editor
    let output = Command::new("git")
        .args(["rebase", "--continue"])
        .env("GIT_EDITOR", "true")
        .output()?;

    if output.status.success() {
        Ok(())
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr);
        Err(GgError::Other(format!(
            "git rebase --continue failed: {}",
            stderr
        )))
    }
}

/// Abort a rebase
pub fn rebase_abort() -> Result<()> {
    run_git_command(&["rebase", "--abort"])?;
    Ok(())
}

/// Check if a rebase is in progress
pub fn is_rebase_in_progress(repo: &Repository) -> bool {
    let git_dir = repo.path();
    git_dir.join("rebase-merge").exists() || git_dir.join("rebase-apply").exists()
}

/// Get short SHA from a commit
pub fn short_sha(commit: &Commit) -> String {
    commit.id().to_string()[..7].to_string()
}

/// Sanitize and validate a stack name
///
/// - Converts spaces to hyphens (kebab-case)
/// - Rejects names containing `/` (conflicts with branch format)
/// - Rejects names containing `--` (conflicts with entry branch format)
/// - Rejects names with other invalid git ref characters
///
/// Returns the sanitized name or an error
pub fn sanitize_stack_name(name: &str) -> Result<String> {
    // First, convert spaces to hyphens
    let sanitized = name.replace(' ', "-");

    // Check for reserved sequences that conflict with gg branch format
    if sanitized.contains('/') {
        return Err(GgError::InvalidStackName(
            "Stack name cannot contain '/' (conflicts with branch format)".to_string(),
        ));
    }

    if sanitized.contains("--") {
        return Err(GgError::InvalidStackName(
            "Stack name cannot contain '--' (conflicts with entry branch format)".to_string(),
        ));
    }

    // Check for other invalid git ref characters
    // Git ref names cannot contain: space, ~, ^, :, ?, *, [, \, control chars
    // Also cannot start or end with dot, contain "..", or end with ".lock"
    let invalid_chars = ['~', '^', ':', '?', '*', '[', '\\', '@'];
    for c in invalid_chars {
        if sanitized.contains(c) {
            return Err(GgError::InvalidStackName(format!(
                "Stack name cannot contain '{}'",
                c
            )));
        }
    }

    // Check for control characters
    if sanitized.chars().any(|c| c.is_control()) {
        return Err(GgError::InvalidStackName(
            "Stack name cannot contain control characters".to_string(),
        ));
    }

    // Check for ".." sequence
    if sanitized.contains("..") {
        return Err(GgError::InvalidStackName(
            "Stack name cannot contain '..'".to_string(),
        ));
    }

    // Check for starting/ending with dot
    if sanitized.starts_with('.') || sanitized.ends_with('.') {
        return Err(GgError::InvalidStackName(
            "Stack name cannot start or end with '.'".to_string(),
        ));
    }

    // Check for ending with .lock
    if sanitized.ends_with(".lock") {
        return Err(GgError::InvalidStackName(
            "Stack name cannot end with '.lock'".to_string(),
        ));
    }

    // Check for empty name after sanitization
    if sanitized.is_empty() || sanitized.chars().all(|c| c == '-') {
        return Err(GgError::InvalidStackName(
            "Stack name cannot be empty".to_string(),
        ));
    }

    Ok(sanitized)
}

/// Validate branch username used in branch names.
///
/// The username must not contain `/` or other invalid git ref characters.
pub fn validate_branch_username(username: &str) -> Result<()> {
    if username.is_empty() {
        return Err(GgError::InvalidBranchUsername(
            "Branch username cannot be empty".to_string(),
        ));
    }

    if username.contains('/') {
        return Err(GgError::InvalidBranchUsername(
            "Branch username cannot contain '/'".to_string(),
        ));
    }

    if username.chars().any(|c| c.is_whitespace()) {
        return Err(GgError::InvalidBranchUsername(
            "Branch username cannot contain whitespace".to_string(),
        ));
    }

    let invalid_chars = ['~', '^', ':', '?', '*', '[', '\\', '@'];
    for c in invalid_chars {
        if username.contains(c) {
            return Err(GgError::InvalidBranchUsername(format!(
                "Branch username cannot contain '{}'",
                c
            )));
        }
    }

    if username.chars().any(|c| c.is_control()) {
        return Err(GgError::InvalidBranchUsername(
            "Branch username cannot contain control characters".to_string(),
        ));
    }

    if username.contains("..") {
        return Err(GgError::InvalidBranchUsername(
            "Branch username cannot contain '..'".to_string(),
        ));
    }

    if username.starts_with('.') || username.ends_with('.') {
        return Err(GgError::InvalidBranchUsername(
            "Branch username cannot start or end with '.'".to_string(),
        ));
    }

    if username.ends_with(".lock") {
        return Err(GgError::InvalidBranchUsername(
            "Branch username cannot end with '.lock'".to_string(),
        ));
    }

    Ok(())
}

/// Validate GG-ID format and normalize to lowercase.
pub fn normalize_gg_id(gg_id: &str) -> Option<String> {
    let re = Regex::new(r"(?i)^c-[0-9a-f]{7}$").ok()?;
    if re.is_match(gg_id) {
        Some(gg_id.to_lowercase())
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn first_gg_dir_creation_syncs_common_dir() {
        use crate::durable::test_support::SyncRecorder;

        let temp = tempfile::TempDir::new().unwrap();
        let common_dir = temp.path();
        let recorder = SyncRecorder::default();

        let gg_dir = super::ensure_gg_dir_with_sync(common_dir, &mut |p| recorder.sync(p)).unwrap();

        assert!(gg_dir.is_dir());
        assert_eq!(recorder.synced(), vec![common_dir.to_path_buf()]);

        let again = SyncRecorder::default();
        super::ensure_gg_dir_with_sync(common_dir, &mut |p| again.sync(p)).unwrap();
        assert!(again.synced().is_empty());
    }

    #[test]
    fn gg_dir_creation_fails_when_common_dir_cannot_sync() {
        use crate::durable::test_support::SyncRecorder;

        let temp = tempfile::TempDir::new().unwrap();
        let common_dir = temp.path();
        let failing = SyncRecorder::failing_on(&[common_dir]);

        let result = super::ensure_gg_dir_with_sync(common_dir, &mut |p| failing.sync(p));

        assert!(result.is_err());
        assert!(!common_dir.join("gg").exists());
    }

    use super::*;
    use std::path::Path;
    use std::process::{Command, Output};

    use crate::stack::{Stack, StackEntry};

    const CHILD_CASE_ENV: &str = "GG_TEST_CHILD_CASE";
    const ATTACH_NORMAL_CASE: &str = "ensure-branch-attached-normal";
    const ATTACH_LINKED_WORKTREE_CASE: &str = "ensure-branch-attached-linked-worktree";

    fn run_git(repo_path: &Path, args: &[&str]) {
        let output = Command::new("git")
            .args(args)
            .current_dir(repo_path)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn git_stdout(repo_path: &Path, args: &[&str]) -> String {
        let output = Command::new("git")
            .args(args)
            .current_dir(repo_path)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    }

    fn init_repo_with_commit(repo_path: &Path, branch_name: &str) {
        std::fs::create_dir_all(repo_path).unwrap();
        run_git(repo_path, &["init", "--initial-branch", branch_name]);
        run_git(repo_path, &["config", "user.name", "Test"]);
        run_git(repo_path, &["config", "user.email", "test@test.com"]);
        std::fs::write(repo_path.join("README.md"), "test\n").unwrap();
        run_git(repo_path, &["add", "."]);
        run_git(repo_path, &["commit", "-m", "initial"]);
    }

    #[test]
    fn local_branch_tip_or_track_remote_covers_local_remote_and_missing() {
        let temp = tempfile::TempDir::new().unwrap();
        let path = temp.path().join("repo");
        init_repo_with_commit(&path, "main");
        let repo = Repository::open(&path).unwrap();
        let initial = repo.head().unwrap().peel_to_commit().unwrap().id();
        run_git(&path, &["commit", "--allow-empty", "-m", "second"]);
        let second = repo.head().unwrap().peel_to_commit().unwrap().id();

        // Remote-tracking ref only: the local branch is created from it.
        repo.reference("refs/remotes/origin/u/s--c-1", initial, false, "test")
            .unwrap();
        assert_eq!(
            local_branch_tip_or_track_remote(&repo, "u/s--c-1").unwrap(),
            initial
        );
        let created = repo
            .find_branch("u/s--c-1", git2::BranchType::Local)
            .unwrap();
        assert_eq!(created.get().target(), Some(initial));

        // An existing local branch that differs is used as it is, never overwritten.
        repo.reference("refs/heads/u/s--c-2", second, false, "test")
            .unwrap();
        repo.reference("refs/remotes/origin/u/s--c-2", initial, false, "test")
            .unwrap();
        assert_eq!(
            local_branch_tip_or_track_remote(&repo, "u/s--c-2").unwrap(),
            second
        );
        assert_eq!(
            repo.find_reference("refs/heads/u/s--c-2").unwrap().target(),
            Some(second)
        );

        // Neither exists: a clear error naming the branch and the way out.
        let error = local_branch_tip_or_track_remote(&repo, "u/s--c-3")
            .unwrap_err()
            .to_string();
        assert!(error.contains("'u/s--c-3'"), "{error}");
        assert!(
            error.contains("git fetch") && error.contains("gg sync"),
            "{error}"
        );
        assert!(repo
            .find_branch("u/s--c-3", git2::BranchType::Local)
            .is_err());
    }

    fn run_ensure_branch_attached_child(
        test_name: &str,
        child_case: &str,
        repo_path: &Path,
        branch_name: &str,
        decoy_path: &Path,
    ) -> Output {
        Command::new(std::env::current_exe().unwrap())
            .arg(test_name)
            .arg("--exact")
            .arg("--nocapture")
            .env(CHILD_CASE_ENV, child_case)
            .env("GG_TEST_ATTACH_REPO", repo_path)
            .env("GG_TEST_ATTACH_BRANCH", branch_name)
            .env("GIT_DIR", decoy_path.join(".git"))
            .current_dir(decoy_path)
            .output()
            .unwrap()
    }

    fn run_ensure_branch_attached_child_case(expected_case: &str) -> bool {
        if std::env::var(CHILD_CASE_ENV).as_deref() != Ok(expected_case) {
            return false;
        }
        let repo_path = std::env::var_os("GG_TEST_ATTACH_REPO").unwrap();
        let branch_name = std::env::var("GG_TEST_ATTACH_BRANCH").unwrap();
        let repo = Repository::open(repo_path).unwrap();
        ensure_branch_attached(&repo, &branch_name).unwrap();
        true
    }

    fn assert_child_test_succeeded(output: &Output) {
        assert!(
            output.status.success(),
            "child test failed\nstdout={}\nstderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            String::from_utf8_lossy(&output.stdout).contains("test result: ok. 1 passed; 0 failed"),
            "child invocation did not run exactly one passing test\nstdout={}\nstderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn test_sanitize_stack_name() {
        // Spaces converted to hyphens
        assert_eq!(
            sanitize_stack_name("my new feature").unwrap(),
            "my-new-feature"
        );

        // Already valid
        assert_eq!(sanitize_stack_name("my-feature").unwrap(), "my-feature");

        // Invalid: contains /
        assert!(sanitize_stack_name("my/feature").is_err());

        // Invalid: contains --
        assert!(sanitize_stack_name("my--feature").is_err());

        // Invalid: contains special chars
        assert!(sanitize_stack_name("my~feature").is_err());
        assert!(sanitize_stack_name("my:feature").is_err());
        assert!(sanitize_stack_name("my*feature").is_err());

        // Invalid: starts/ends with dot
        assert!(sanitize_stack_name(".myfeature").is_err());
        assert!(sanitize_stack_name("myfeature.").is_err());

        // Invalid: contains ..
        assert!(sanitize_stack_name("my..feature").is_err());

        // Invalid: ends with .lock
        assert!(sanitize_stack_name("feature.lock").is_err());

        // Invalid: empty
        assert!(sanitize_stack_name("").is_err());
        assert!(sanitize_stack_name("   ").is_err());
    }

    #[test]
    fn test_validate_branch_username() {
        assert!(validate_branch_username("nacho").is_ok());
        assert!(validate_branch_username("nacho-lopez").is_ok());
        assert!(validate_branch_username("nacho.lopez").is_ok());

        assert!(validate_branch_username("").is_err());
        assert!(validate_branch_username("na/cho").is_err());
        assert!(validate_branch_username("na cho").is_err());
        assert!(validate_branch_username("na..cho").is_err());
        assert!(validate_branch_username(".nacho").is_err());
        assert!(validate_branch_username("nacho.").is_err());
        assert!(validate_branch_username("nacho.lock").is_err());
        assert!(validate_branch_username("nacho@home").is_err());
    }

    #[test]
    fn test_normalize_gg_id() {
        assert_eq!(normalize_gg_id("c-abc1234"), Some("c-abc1234".to_string()));
        assert_eq!(normalize_gg_id("C-ABC1234"), Some("c-abc1234".to_string()));
        assert_eq!(normalize_gg_id("c-abcdefg"), None);
        assert_eq!(normalize_gg_id("c-123456"), None);
        assert_eq!(normalize_gg_id("invalid"), None);
    }

    #[test]
    fn test_parse_stack_branch() {
        assert_eq!(
            parse_stack_branch("nacho/my-feature"),
            Some(("nacho".to_string(), "my-feature".to_string()))
        );
        assert_eq!(parse_stack_branch("main"), None);
        assert_eq!(parse_stack_branch("nacho/my-feature/c-abc123"), None);
        // Entry branches should NOT be parsed as stack branches
        assert_eq!(parse_stack_branch("nacho/my-feature--c-abc123"), None);
        assert_eq!(parse_stack_branch("nacho/claude.md--c-7d3f2a6"), None);
    }

    #[test]
    fn test_format_entry_branch() {
        assert_eq!(
            format_entry_branch("nacho", "my-feature", "c-abc123"),
            "nacho/my-feature--c-abc123"
        );
    }

    #[test]
    fn test_parse_entry_branch() {
        // Format: username/stack_name--entry_id
        assert_eq!(
            parse_entry_branch("nacho/my-feature--c-abc123"),
            Some((
                "nacho".to_string(),
                "my-feature".to_string(),
                "c-abc123".to_string()
            ))
        );
        assert_eq!(parse_entry_branch("main"), None);
        assert_eq!(parse_entry_branch("nacho/my-feature"), None);
        // Old format with slash should not match
        assert_eq!(parse_entry_branch("nacho/my-feature/c-abc123"), None);
    }

    #[test]
    fn test_set_gg_id_in_message() {
        let msg = "Add feature\n\nSome description";
        let result = set_gg_id_in_message(msg, "c-abc123");
        assert!(result.contains("GG-ID: c-abc123"));

        // Test replacement
        let msg_with_id = "Add feature\n\nGG-ID: c-old123";
        let result = set_gg_id_in_message(msg_with_id, "c-new456");
        assert!(result.contains("GG-ID: c-new456"));
        assert!(!result.contains("c-old123"));
    }

    #[test]
    fn test_set_gg_parent_in_message() {
        let msg = "Add feature\n\nSome description\n\nGG-ID: c-abc123";
        let result = set_gg_parent_in_message(msg, Some("c-parent1"));
        assert!(result.contains("GG-Parent: c-parent1"));

        let replaced = set_gg_parent_in_message(&result, Some("c-parent2"));
        assert!(replaced.contains("GG-Parent: c-parent2"));
        assert!(!replaced.contains("c-parent1"));
    }

    #[test]
    fn set_gg_parent_joins_the_existing_trailer_block() {
        let msg = "Second change\n\nBody two\n\nSigned-off-by: t <t@e>\nGG-ID: c-2222222\n";
        assert_eq!(
            set_gg_parent_in_message(msg, Some("c-1111111")),
            "Second change\n\nBody two\n\nSigned-off-by: t <t@e>\nGG-ID: c-2222222\nGG-Parent: c-1111111"
        );
    }

    #[test]
    fn set_gg_parent_opens_a_trailer_block_after_prose() {
        assert_eq!(
            set_gg_parent_in_message("Title\n\nBody", Some("c-1111111")),
            "Title\n\nBody\n\nGG-Parent: c-1111111"
        );
    }

    #[test]
    fn set_gg_parent_never_joins_the_subject_line() {
        // A conventional-commit subject looks like a trailer, but git never
        // reads the subject as one.
        assert_eq!(
            set_gg_parent_in_message("fix: crash", Some("c-1111111")),
            "fix: crash\n\nGG-Parent: c-1111111"
        );
        assert_eq!(
            set_gg_id_in_message("fix: crash\n", "c-2222222"),
            "fix: crash\n\nGG-ID: c-2222222"
        );
    }

    #[test]
    fn set_gg_parent_keeps_the_layout_of_an_unchanged_parent() {
        // Commits written by older gg keep their message (and hash) when the
        // parent is already right.
        let old_layout = "Title\n\nGG-ID: c-2222222\n\nGG-Parent: c-1111111\n";
        assert_eq!(
            set_gg_parent_in_message(old_layout, Some("c-1111111")),
            old_layout.trim_end()
        );
        let new_layout = "Title\n\nGG-ID: c-2222222\nGG-Parent: c-1111111\n";
        assert_eq!(
            set_gg_parent_in_message(new_layout, Some("c-1111111")),
            new_layout.trim_end()
        );
    }

    #[test]
    fn set_gg_parent_rejoins_the_block_when_the_parent_changes() {
        let old_layout = "Title\n\nGG-ID: c-2222222\n\nGG-Parent: c-9999999";
        assert_eq!(
            set_gg_parent_in_message(old_layout, Some("c-1111111")),
            "Title\n\nGG-ID: c-2222222\nGG-Parent: c-1111111"
        );
        assert_eq!(
            set_gg_parent_in_message(old_layout, None),
            "Title\n\nGG-ID: c-2222222"
        );
    }

    #[test]
    fn set_gg_id_joins_the_existing_trailer_block() {
        let msg = "Title\n\nBody\n\nSigned-off-by: t <t@e>\n";
        assert_eq!(
            set_gg_id_in_message(msg, "c-2222222"),
            "Title\n\nBody\n\nSigned-off-by: t <t@e>\nGG-ID: c-2222222"
        );
    }

    #[test]
    fn normalized_metadata_is_one_trailer_block_for_git() {
        let (normalized, ..) = normalize_gg_metadata_in_message(
            "Title\n\nBody\n\nSigned-off-by: t <t@e>\n",
            "c-2222222",
            Some("c-1111111"),
        );
        let output = std::process::Command::new("git")
            .args(["interpret-trailers", "--parse"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .and_then(|mut child| {
                use std::io::Write;
                child
                    .stdin
                    .take()
                    .unwrap()
                    .write_all(normalized.as_bytes())?;
                child.wait_with_output()
            })
            .expect("git interpret-trailers");
        assert_eq!(
            String::from_utf8(output.stdout).unwrap(),
            "Signed-off-by: t <t@e>\nGG-ID: c-2222222\nGG-Parent: c-1111111\n"
        );
    }

    #[test]
    fn test_strip_gg_parent_from_message() {
        let msg = "Title\n\nBody\n\nGG-ID: c-abc123\nGG-Parent: c-def456";
        let stripped = strip_gg_parent_from_message(msg);
        assert!(!stripped.contains("GG-Parent:"));
        assert!(stripped.contains("GG-ID: c-abc123"));
    }

    #[test]
    fn test_normalize_gg_metadata_in_message() {
        let msg = "Title\n\nBody";
        let (normalized, id_added, parent_updated, parent_removed) =
            normalize_gg_metadata_in_message(msg, "c-abc1234", Some("c-parent1"));
        assert!(normalized.contains("GG-ID: c-abc1234"));
        assert!(normalized.contains("GG-Parent: c-parent1"));
        assert!(id_added);
        assert!(parent_updated);
        assert!(!parent_removed);
    }

    #[test]
    fn test_strip_gg_id_from_message() {
        let msg = "Add feature\n\nSome description\n\nGG-ID: c-abc123";
        let result = strip_gg_id_from_message(msg);
        assert!(!result.contains("GG-ID"));
        assert!(result.contains("Add feature"));
        assert!(result.contains("Some description"));
    }

    fn child_commit(repo: &Repository, parent: Oid, message: &str) -> Oid {
        let parent = repo.find_commit(parent).unwrap();
        let tree = parent.tree().unwrap();
        let signature = repo.signature().unwrap();
        repo.commit(None, &signature, &signature, message, &tree, &[&parent])
            .unwrap()
    }

    #[test]
    fn confirmed_base_hides_only_this_stacks_landed_prefix() {
        let dir = tempfile::tempdir().unwrap();
        init_repo_with_commit(dir.path(), "main");
        let config = crate::config::Config::default();
        let repo = Repository::open(dir.path()).unwrap();
        let root = repo.refname_to_id("refs/heads/main").unwrap();
        let a = child_commit(&repo, root, "A\n\nGG-ID: c-1111111\n");
        let b = child_commit(&repo, a, "B\n\nGG-ID: c-2222222\nGG-Parent: c-1111111\n");
        let c = child_commit(&repo, b, "C\n\nGG-ID: c-3333333\nGG-Parent: c-2222222\n");
        let confirmed = child_commit(&repo, a, "Unrelated upstream change");
        let newer = child_commit(&repo, confirmed, "Later upstream change");
        for branch in ["me/topic", "other/topic"] {
            repo.branch(branch, &repo.find_commit(c).unwrap(), false)
                .unwrap();
        }
        repo.branch("release/v2", &repo.find_commit(root).unwrap(), false)
            .unwrap();
        repo.set_head("refs/heads/me/topic").unwrap();
        let stack = Stack::load(&repo, &config).unwrap();
        assert_eq!(stack.len(), 3);
        validate_sync_base(&repo, &stack, confirmed).unwrap();
        record_sync_base(&repo, &stack, confirmed).unwrap();
        drop(repo);

        let repo = Repository::open(dir.path()).unwrap();
        let entries = |base, branch| get_stack_commit_oids(&repo, base, Some(branch)).unwrap();
        assert_eq!(entries("main", "me/topic"), [b, c]);
        assert_eq!(entries("main", "other/topic"), [a, b, c]);
        assert_eq!(entries("release/v2", "me/topic"), [a, b, c]);
        validate_sync_base(&repo, &stack, confirmed).unwrap();
        validate_sync_base(&repo, &stack, newer).unwrap();
        assert!(validate_sync_base(&repo, &stack, a).is_err());
        assert!(validate_sync_base(&repo, &stack, c).is_err());

        crate::stack::save_current_stack(repo.path(), "me/topic").unwrap();
        repo.set_head_detached(b).unwrap();
        assert_eq!(get_stack_commit_oids(&repo, "main", None).unwrap(), [b]);
        let detached = Stack::load(&repo, &config).unwrap();
        assert_eq!(detached.len(), 2);
        assert_eq!(detached.current_position, Some(0));
        repo.set_head("refs/heads/me/topic").unwrap();

        for _ in 0..2 {
            let survivors = Stack::load(&repo, &config).unwrap();
            assert_eq!(survivors.rewrite_base_oid(&repo).unwrap(), a);
            let parents: Vec<_> = survivors
                .entries_with_expected_parents(&repo)
                .unwrap()
                .map(|(_, parent)| parent)
                .collect();
            assert_eq!(parents, [Some("c-1111111"), Some("c-2222222")]);
            assert_eq!(
                normalize_stack_metadata(&repo, &survivors).unwrap(),
                MetadataRewriteCounts::default()
            );
            assert_eq!(repo.refname_to_id("refs/heads/me/topic").unwrap(), c);
            assert_eq!(repo.refname_to_id("refs/heads/main").unwrap(), root);
        }

        // The confirmed ref supplements rather than replaces the local base.
        repo.reference("refs/heads/main", b, true, "advance local main")
            .unwrap();
        assert_eq!(entries("main", "me/topic"), [c]);
        let survivors = Stack::load(&repo, &config).unwrap();
        assert_eq!(survivors.rewrite_base_oid(&repo).unwrap(), b);
        assert_eq!(
            survivors
                .landed_parent_gg_id(&repo, Some(confirmed))
                .unwrap(),
            None
        );
    }

    #[test]
    fn confirmed_base_does_not_invent_or_trust_a_wrong_parent_trailer() {
        let dir = tempfile::tempdir().unwrap();
        init_repo_with_commit(dir.path(), "main");
        let config = crate::config::Config::default();
        let repo = Repository::open(dir.path()).unwrap();
        let root = repo.refname_to_id("refs/heads/main").unwrap();
        let a = child_commit(&repo, root, "A\n\nGG-ID: c-1111111");
        for (message, removed) in [
            ("B\n\nGG-ID: c-2222222\n", 0),
            ("B\n\nGG-ID: c-2222222\nGG-Parent: c-9999999\n", 1),
        ] {
            let b = child_commit(&repo, a, message);
            repo.reference("refs/heads/me/topic", b, true, "set survivor")
                .unwrap();
            repo.set_head("refs/heads/me/topic").unwrap();
            let stack = Stack::load(&repo, &config).unwrap();
            record_sync_base(&repo, &stack, a).unwrap();
            let survivors = Stack::load(&repo, &config).unwrap();
            assert_eq!(survivors.first().unwrap().oid, b);
            let counts = normalize_stack_metadata(&repo, &survivors).unwrap();
            assert_eq!(counts.gg_parents_removed, removed);
            let tip = repo.head().unwrap().peel_to_commit().unwrap();
            assert_eq!(get_gg_parent(&tip), None);
            assert_eq!(tip.parent_id(0).unwrap(), a);
            if removed == 0 {
                assert_eq!(tip.id(), b);
            }
        }
    }

    #[test]
    fn test_normalize_stack_metadata_preserves_patch_content_when_base_advanced() {
        let temp_dir = tempfile::tempdir().unwrap();
        let repo_path = temp_dir.path();

        run_git(repo_path, &["init", "--initial-branch=main"]);
        run_git(repo_path, &["config", "user.email", "test@example.com"]);
        run_git(repo_path, &["config", "user.name", "Test User"]);

        std::fs::write(repo_path.join("shared.txt"), "base-1\n").unwrap();
        run_git(repo_path, &["add", "."]);
        run_git(repo_path, &["commit", "-m", "base 1"]);
        let base_before_oid = Oid::from_str(
            String::from_utf8_lossy(
                &Command::new("git")
                    .args(["rev-parse", "HEAD"])
                    .current_dir(repo_path)
                    .output()
                    .unwrap()
                    .stdout,
            )
            .trim(),
        )
        .unwrap();

        run_git(repo_path, &["checkout", "-b", "nacho/stack"]);

        std::fs::write(repo_path.join("stack.txt"), "stack-1\n").unwrap();
        run_git(repo_path, &["add", "."]);
        run_git(
            repo_path,
            &["commit", "-m", "stack 1\n\nBody\n\nGG-ID: c-1111111"],
        );
        let stack1_oid = Oid::from_str(
            String::from_utf8_lossy(
                &Command::new("git")
                    .args(["rev-parse", "HEAD"])
                    .current_dir(repo_path)
                    .output()
                    .unwrap()
                    .stdout,
            )
            .trim(),
        )
        .unwrap();

        std::fs::write(repo_path.join("stack.txt"), "stack-2\n").unwrap();
        run_git(repo_path, &["add", "."]);
        run_git(
            repo_path,
            &[
                "commit",
                "-m",
                "stack 2\n\nBody\n\nGG-ID: c-2222222\nGG-Parent: c-deadbee",
            ],
        );
        let stack2_oid = Oid::from_str(
            String::from_utf8_lossy(
                &Command::new("git")
                    .args(["rev-parse", "HEAD"])
                    .current_dir(repo_path)
                    .output()
                    .unwrap()
                    .stdout,
            )
            .trim(),
        )
        .unwrap();

        run_git(repo_path, &["checkout", "main"]);
        std::fs::write(repo_path.join("shared.txt"), "base-2\n").unwrap();
        run_git(repo_path, &["add", "."]);
        run_git(repo_path, &["commit", "-m", "base 2"]);

        run_git(repo_path, &["checkout", "nacho/stack"]);

        let repo = Repository::open(repo_path).unwrap();
        let original_stack1 = repo.find_commit(stack1_oid).unwrap();
        let original_stack2 = repo.find_commit(stack2_oid).unwrap();

        let stack = Stack {
            name: "stack".to_string(),
            username: "nacho".to_string(),
            base: "main".to_string(),
            entries: vec![
                StackEntry::from_commit(&original_stack1, 1),
                StackEntry::from_commit(&original_stack2, 2),
            ],
            current_position: Some(1),
        };

        let counts = normalize_stack_metadata(&repo, &stack).unwrap();
        assert_eq!(
            counts,
            MetadataRewriteCounts {
                gg_ids_added: 0,
                gg_parents_updated: 1,
                gg_parents_removed: 0,
            }
        );

        let new_head = repo.head().unwrap().peel_to_commit().unwrap();
        let rewritten_stack1 = new_head.parent(0).unwrap();

        assert_eq!(rewritten_stack1.parent_id(0).unwrap(), base_before_oid);
        assert_eq!(rewritten_stack1.tree_id(), original_stack1.tree_id());
        assert_eq!(new_head.tree_id(), original_stack2.tree_id());

        let new_head_message = new_head.message().unwrap();
        assert!(new_head_message.contains("GG-ID: c-2222222"));
        assert!(new_head_message.contains("GG-Parent: c-1111111"));
        assert!(!new_head_message.contains("c-deadbee"));
    }

    #[test]
    fn test_normalize_stack_metadata_uses_stack_branch_and_remaps_detached_head() {
        let temp_dir = tempfile::tempdir().unwrap();
        let repo_path = temp_dir.path();

        run_git(repo_path, &["init", "--initial-branch=main"]);
        run_git(repo_path, &["config", "user.email", "test@example.com"]);
        run_git(repo_path, &["config", "user.name", "Test User"]);

        std::fs::write(repo_path.join("base.txt"), "base\n").unwrap();
        run_git(repo_path, &["add", "."]);
        run_git(repo_path, &["commit", "-m", "base"]);

        run_git(repo_path, &["checkout", "-b", "nacho/stack"]);

        std::fs::write(repo_path.join("stack.txt"), "stack-1\n").unwrap();
        run_git(repo_path, &["add", "."]);
        run_git(
            repo_path,
            &["commit", "-m", "stack 1\n\nBody\n\nGG-ID: c-1111111"],
        );

        std::fs::write(repo_path.join("stack.txt"), "stack-2\n").unwrap();
        run_git(repo_path, &["add", "."]);
        run_git(
            repo_path,
            &[
                "commit",
                "-m",
                "stack 2\n\nBody\n\nGG-ID: c-2222222\nGG-Parent: c-deadbee",
            ],
        );

        let stack_tip_before = Oid::from_str(
            String::from_utf8_lossy(
                &Command::new("git")
                    .args(["rev-parse", "nacho/stack"])
                    .current_dir(repo_path)
                    .output()
                    .unwrap()
                    .stdout,
            )
            .trim(),
        )
        .unwrap();

        run_git(repo_path, &["checkout", "--detach", "HEAD"]);

        let repo = Repository::open(repo_path).unwrap();
        assert!(repo.head_detached().unwrap());

        let stack_tip_commit = repo.find_commit(stack_tip_before).unwrap();
        let stack_parent_commit = stack_tip_commit.parent(0).unwrap();

        let stack = Stack {
            name: "stack".to_string(),
            username: "nacho".to_string(),
            base: "main".to_string(),
            entries: vec![
                StackEntry::from_commit(&stack_parent_commit, 1),
                StackEntry::from_commit(&stack_tip_commit, 2),
            ],
            current_position: Some(1),
        };

        let counts = normalize_stack_metadata(&repo, &stack).unwrap();
        assert_eq!(
            counts,
            MetadataRewriteCounts {
                gg_ids_added: 0,
                gg_parents_updated: 1,
                gg_parents_removed: 0,
            }
        );

        let detached_head_after = repo.head().unwrap().peel_to_commit().unwrap();

        let updated_stack_tip = repo
            .find_reference("refs/heads/nacho/stack")
            .unwrap()
            .peel_to_commit()
            .unwrap();

        assert_eq!(detached_head_after.id(), updated_stack_tip.id());
        assert_ne!(detached_head_after.id(), stack_tip_before);

        let updated_message = updated_stack_tip.message().unwrap();
        assert!(updated_message.contains("GG-ID: c-2222222"));
        assert!(updated_message.contains("GG-Parent: c-1111111"));
        assert!(!updated_message.contains("c-deadbee"));
        assert_ne!(updated_stack_tip.id(), stack_tip_before);
    }

    #[test]
    fn test_strip_gg_id_edge_cases() {
        // Case insensitive
        let msg = "Title\n\nBody\n\ngg-id: c-abc123";
        let result = strip_gg_id_from_message(msg);
        assert!(!result.to_lowercase().contains("gg-id"));
        assert_eq!(result, "Title\n\nBody");

        // Mixed case
        let msg = "Title\n\nBody\n\nGg-Id: c-abc123";
        let result = strip_gg_id_from_message(msg);
        assert!(!result.to_lowercase().contains("gg-id"));

        // Multiple GG-IDs (shouldn't happen but should handle)
        let msg = "Title\n\nBody\n\nGG-ID: c-abc123\nGG-ID: c-def456";
        let result = strip_gg_id_from_message(msg);
        assert!(!result.contains("GG-ID"));
        assert_eq!(result, "Title\n\nBody");

        // GG-ID with extra spaces after colon
        let msg = "Title\n\nBody\n\nGG-ID:   c-abc123";
        let result = strip_gg_id_from_message(msg);
        assert!(!result.contains("GG-ID"));

        // GG-ID only (no body)
        let msg = "Title\n\nGG-ID: c-abc123";
        let result = strip_gg_id_from_message(msg);
        assert!(!result.contains("GG-ID"));
        assert_eq!(result, "Title");

        // GG-ID in middle of body (rare but possible)
        let msg = "Title\n\nFirst paragraph\n\nGG-ID: c-abc123\n\nSecond paragraph";
        let result = strip_gg_id_from_message(msg);
        assert!(!result.contains("GG-ID"));
        assert!(result.contains("First paragraph"));
        assert!(result.contains("Second paragraph"));
    }

    #[test]
    fn test_extract_description_from_message() {
        let msg = "Add feature\n\nSome description\n\nGG-ID: c-abc123";
        let result = extract_description_from_message(msg);
        assert_eq!(result.as_deref(), Some("Some description"));

        let msg_no_body = "Add feature\n\nGG-ID: c-abc123";
        let result = extract_description_from_message(msg_no_body);
        assert!(result.is_none());

        let msg_multi = "Add feature\n\nLine one\n\nLine two";
        let result = extract_description_from_message(msg_multi);
        assert_eq!(result.as_deref(), Some("Line one\n\nLine two"));
    }

    #[test]
    fn test_extract_description_filters_gg_id() {
        // Ensure GG-ID is never present in extracted description
        // This is critical for PR/MR descriptions

        // GG-ID at end of body
        let msg = "Title\n\nThis is the body.\n\nMore details here.\n\nGG-ID: c-abc123";
        let result = extract_description_from_message(msg);
        assert!(result.is_some());
        let desc = result.unwrap();
        assert!(!desc.contains("GG-ID"));
        assert!(desc.contains("This is the body."));
        assert!(desc.contains("More details here."));

        // GG-ID with lowercase
        let msg = "Title\n\nBody text\n\ngg-id: c-abc123";
        let result = extract_description_from_message(msg);
        assert!(result.is_some());
        assert!(!result.unwrap().to_lowercase().contains("gg-id"));

        // Multiple paragraphs with GG-ID at end
        let msg = "feat: add new feature\n\nFirst paragraph explaining the change.\n\nSecond paragraph with more details.\n\n- Bullet point 1\n- Bullet point 2\n\nGG-ID: c-1234567";
        let result = extract_description_from_message(msg);
        assert!(result.is_some());
        let desc = result.unwrap();
        assert!(!desc.contains("GG-ID"));
        assert!(desc.contains("First paragraph"));
        assert!(desc.contains("Bullet point"));

        // GG-Parent should also be stripped from PR/MR descriptions
        let msg = "Title\n\nBody text\n\nGG-ID: c-1234567\nGG-Parent: c-7654321";
        let result = extract_description_from_message(msg);
        assert_eq!(result.as_deref(), Some("Body text"));
    }

    fn repo_with_outdated_main() -> (tempfile::TempDir, Repository) {
        let dir = tempfile::Builder::new()
            .prefix("gg base ")
            .tempdir()
            .unwrap();
        let path = dir.path();
        run_git(path, &["init", "--initial-branch=main"]);
        run_git(path, &["config", "user.email", "test@example.com"]);
        run_git(path, &["config", "user.name", "Test User"]);
        std::fs::write(path.join("file.txt"), "base\n").unwrap();
        run_git(path, &["add", "."]);
        run_git(path, &["commit", "-m", "initial"]);
        std::fs::write(path.join("landed.txt"), "landed\n").unwrap();
        run_git(path, &["add", "."]);
        run_git(path, &["commit", "-m", "landed"]);
        run_git(path, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
        run_git(path, &["reset", "--hard", "HEAD~"]);
        let repo = Repository::open(path).unwrap();
        (dir, repo)
    }

    #[test]
    fn test_update_local_branch_not_checked_out() {
        let (dir, repo) = repo_with_outdated_main();
        run_git(dir.path(), &["checkout", "-b", "feature"]);
        let head = repo.head().unwrap().target().unwrap();

        crate::commands::rebase::update_local_branch(&repo, "main").unwrap();

        assert_eq!(
            repo.refname_to_id("refs/heads/main").unwrap(),
            repo.refname_to_id("refs/remotes/origin/main").unwrap()
        );
        assert_eq!(repo.head().unwrap().target().unwrap(), head);
        assert!(!dir.path().join("landed.txt").exists());
        assert!(is_working_directory_clean(&repo).unwrap());
    }

    #[test]
    fn test_update_local_branch_checked_out_clean() {
        // Cover the current checkout, the primary checkout from a linked
        // worktree, and a linked base checkout from the primary worktree.
        for checkout in ["current", "primary", "linked"] {
            let (dir, repo) = repo_with_outdated_main();
            let linked_dir = tempfile::tempdir().unwrap();
            let linked_path = linked_dir.path().join("linked base");
            let linked_path = linked_path.to_str().unwrap();
            let (caller, base_path) = match checkout {
                "primary" => {
                    run_git(
                        dir.path(),
                        &["worktree", "add", "-b", "feature", linked_path],
                    );
                    (Repository::open(linked_path).unwrap(), dir.path())
                }
                "linked" => {
                    run_git(dir.path(), &["checkout", "-b", "feature"]);
                    run_git(dir.path(), &["worktree", "add", linked_path, "main"]);
                    (repo, std::path::Path::new(linked_path))
                }
                _ => (repo, dir.path()),
            };

            crate::commands::rebase::update_local_branch(&caller, "main").unwrap();

            let base = Repository::open(base_path).unwrap();
            assert_eq!(
                base.head().unwrap().target().unwrap(),
                base.refname_to_id("refs/remotes/origin/main").unwrap()
            );
            assert_eq!(
                std::fs::read_to_string(base_path.join("landed.txt")).unwrap(),
                "landed\n"
            );
            let status =
                run_git_command(&["-C", base_path.to_str().unwrap(), "status", "--porcelain"])
                    .unwrap();
            assert!(
                status.is_empty(),
                "{checkout} checkout should stay clean: {status}"
            );
        }
    }

    #[test]
    fn test_update_local_branch_preserves_dirty_worktree() {
        for change in ["staged", "unstaged", "untracked"] {
            let (dir, repo) = repo_with_outdated_main();
            let path = dir.path();
            let head = repo.head().unwrap().target().unwrap();
            let file = if change == "untracked" {
                "new.txt"
            } else {
                "file.txt"
            };
            std::fs::write(path.join(file), "local work\n").unwrap();
            if change == "staged" {
                run_git(path, &["add", file]);
            }
            let status_args = ["-C", path.to_str().unwrap(), "status", "--porcelain"];
            let status_before = run_git_command(&status_args).unwrap();

            let err = crate::commands::rebase::update_local_branch(&repo, "main").unwrap_err();

            assert!(err.to_string().contains(
                repo.workdir()
                    .unwrap()
                    .to_str()
                    .unwrap()
                    .trim_end_matches('/')
            ));
            assert_eq!(repo.head().unwrap().target().unwrap(), head);
            assert_eq!(run_git_command(&status_args).unwrap(), status_before);
            assert_eq!(
                std::fs::read_to_string(path.join(file)).unwrap(),
                "local work\n"
            );
            assert!(!path.join("landed.txt").exists());
            assert!(repo.find_reference("refs/stash").is_err());
        }
    }

    #[test]
    fn test_count_commits_behind() {
        use std::process::Command;

        let temp_dir = tempfile::tempdir().unwrap();
        let repo_path = temp_dir.path();

        Command::new("git")
            .args(["init", "--initial-branch=main"])
            .current_dir(repo_path)
            .output()
            .unwrap();
        Command::new("git")
            .args(["config", "user.email", "test@example.com"])
            .current_dir(repo_path)
            .output()
            .unwrap();
        Command::new("git")
            .args(["config", "user.name", "Test User"])
            .current_dir(repo_path)
            .output()
            .unwrap();

        std::fs::write(repo_path.join("file.txt"), "v1").unwrap();
        Command::new("git")
            .args(["add", "."])
            .current_dir(repo_path)
            .output()
            .unwrap();
        Command::new("git")
            .args(["commit", "-m", "initial"])
            .current_dir(repo_path)
            .output()
            .unwrap();

        // Create a synthetic origin/main ref 2 commits ahead of main.
        std::fs::write(repo_path.join("file.txt"), "v2").unwrap();
        Command::new("git")
            .args(["commit", "-am", "second"])
            .current_dir(repo_path)
            .output()
            .unwrap();
        std::fs::write(repo_path.join("file.txt"), "v3").unwrap();
        Command::new("git")
            .args(["commit", "-am", "third"])
            .current_dir(repo_path)
            .output()
            .unwrap();

        let head = Command::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(repo_path)
            .output()
            .unwrap();
        let head_oid = String::from_utf8_lossy(&head.stdout).trim().to_string();

        // Move local main back by two commits and keep origin/main at HEAD.
        Command::new("git")
            .args(["reset", "--hard", "HEAD~2"])
            .current_dir(repo_path)
            .output()
            .unwrap();
        Command::new("git")
            .args(["update-ref", "refs/remotes/origin/main", &head_oid])
            .current_dir(repo_path)
            .output()
            .unwrap();

        let repo = Repository::open(repo_path).unwrap();
        let behind = count_commits_behind(&repo, "main", "origin/main").unwrap();
        assert_eq!(behind, 2);
    }

    #[test]
    fn test_count_commits_behind_missing_ref() {
        let temp_dir = tempfile::tempdir().unwrap();
        let repo = Repository::init(temp_dir.path()).unwrap();

        let err = count_commits_behind(&repo, "main", "origin/main");
        assert!(err.is_err());
    }

    #[test]
    fn test_count_branch_behind_upstream() {
        use std::process::Command;

        let temp_dir = tempfile::tempdir().unwrap();
        let repo_path = temp_dir.path();

        // Initialize repo
        Command::new("git")
            .args(["init", "--initial-branch=main"])
            .current_dir(repo_path)
            .output()
            .unwrap();
        Command::new("git")
            .args(["config", "user.email", "test@example.com"])
            .current_dir(repo_path)
            .output()
            .unwrap();
        Command::new("git")
            .args(["config", "user.name", "Test User"])
            .current_dir(repo_path)
            .output()
            .unwrap();

        // Create initial commit on main
        std::fs::write(repo_path.join("file.txt"), "v1").unwrap();
        Command::new("git")
            .args(["add", "."])
            .current_dir(repo_path)
            .output()
            .unwrap();
        Command::new("git")
            .args(["commit", "-m", "initial"])
            .current_dir(repo_path)
            .output()
            .unwrap();

        // Create a feature branch from this point
        Command::new("git")
            .args(["checkout", "-b", "feature"])
            .current_dir(repo_path)
            .output()
            .unwrap();

        // Make a commit on feature branch
        std::fs::write(repo_path.join("feature.txt"), "feature work").unwrap();
        Command::new("git")
            .args(["add", "."])
            .current_dir(repo_path)
            .output()
            .unwrap();
        Command::new("git")
            .args(["commit", "-m", "feature work"])
            .current_dir(repo_path)
            .output()
            .unwrap();

        // Go back to main and add commits (simulating upstream progress)
        Command::new("git")
            .args(["checkout", "main"])
            .current_dir(repo_path)
            .output()
            .unwrap();
        std::fs::write(repo_path.join("file.txt"), "v2").unwrap();
        Command::new("git")
            .args(["commit", "-am", "main progress 1"])
            .current_dir(repo_path)
            .output()
            .unwrap();
        std::fs::write(repo_path.join("file.txt"), "v3").unwrap();
        Command::new("git")
            .args(["commit", "-am", "main progress 2"])
            .current_dir(repo_path)
            .output()
            .unwrap();

        // Create origin/main ref at current main position
        let head = Command::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(repo_path)
            .output()
            .unwrap();
        let origin_main_oid = String::from_utf8_lossy(&head.stdout).trim().to_string();
        Command::new("git")
            .args(["update-ref", "refs/remotes/origin/main", &origin_main_oid])
            .current_dir(repo_path)
            .output()
            .unwrap();

        // Now update local main to match origin/main (simulating `git pull`)
        // Local main is now up-to-date with origin/main

        // Switch to feature branch
        Command::new("git")
            .args(["checkout", "feature"])
            .current_dir(repo_path)
            .output()
            .unwrap();

        let repo = Repository::open(repo_path).unwrap();

        // The OLD approach: compare main vs origin/main
        // This would return 0 because local main == origin/main
        let old_behind = count_commits_behind(&repo, "main", "origin/main").unwrap();
        assert_eq!(old_behind, 0, "local main is up-to-date with origin/main");

        // The NEW approach: use merge-base between HEAD (feature) and origin/main
        // This should return 2 because feature was forked from old main
        let new_behind = count_branch_behind_upstream(&repo, "HEAD", "origin/main").unwrap();
        assert_eq!(
            new_behind, 2,
            "feature branch is 2 commits behind origin/main"
        );
    }

    #[test]
    fn test_count_branch_behind_upstream_already_rebased() {
        use std::process::Command;

        let temp_dir = tempfile::tempdir().unwrap();
        let repo_path = temp_dir.path();

        // Initialize repo
        Command::new("git")
            .args(["init", "--initial-branch=main"])
            .current_dir(repo_path)
            .output()
            .unwrap();
        Command::new("git")
            .args(["config", "user.email", "test@example.com"])
            .current_dir(repo_path)
            .output()
            .unwrap();
        Command::new("git")
            .args(["config", "user.name", "Test User"])
            .current_dir(repo_path)
            .output()
            .unwrap();

        // Create initial commit on main
        std::fs::write(repo_path.join("file.txt"), "v1").unwrap();
        Command::new("git")
            .args(["add", "."])
            .current_dir(repo_path)
            .output()
            .unwrap();
        Command::new("git")
            .args(["commit", "-m", "initial"])
            .current_dir(repo_path)
            .output()
            .unwrap();

        // Add more commits to main
        std::fs::write(repo_path.join("file.txt"), "v2").unwrap();
        Command::new("git")
            .args(["commit", "-am", "main progress"])
            .current_dir(repo_path)
            .output()
            .unwrap();

        // Create origin/main ref at current main position
        let head = Command::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(repo_path)
            .output()
            .unwrap();
        let origin_main_oid = String::from_utf8_lossy(&head.stdout).trim().to_string();
        Command::new("git")
            .args(["update-ref", "refs/remotes/origin/main", &origin_main_oid])
            .current_dir(repo_path)
            .output()
            .unwrap();

        // Create a feature branch FROM the latest main (already rebased)
        Command::new("git")
            .args(["checkout", "-b", "feature"])
            .current_dir(repo_path)
            .output()
            .unwrap();

        // Make a commit on feature branch
        std::fs::write(repo_path.join("feature.txt"), "feature work").unwrap();
        Command::new("git")
            .args(["add", "."])
            .current_dir(repo_path)
            .output()
            .unwrap();
        Command::new("git")
            .args(["commit", "-m", "feature work"])
            .current_dir(repo_path)
            .output()
            .unwrap();

        let repo = Repository::open(repo_path).unwrap();

        // Branch is already based on latest origin/main, should be 0 behind
        let behind = count_branch_behind_upstream(&repo, "HEAD", "origin/main").unwrap();
        assert_eq!(
            behind, 0,
            "feature branch is already rebased on origin/main"
        );
    }

    #[test]
    fn test_generate_gg_id() {
        let id = generate_gg_id();
        assert!(id.starts_with("c-"));
        assert_eq!(id.len(), 9); // "c-" + 7 chars
    }

    #[test]
    fn test_parse_push_error_with_hook() {
        let stderr = "😢 ktlint found style violations in Kotlin code.\nerror: failed to push some refs to 'gitlab.example.com:user/repo.git'";
        let (hook_error, git_error) = parse_push_error(stderr);

        assert!(hook_error.is_some());
        assert_eq!(
            hook_error.unwrap(),
            "😢 ktlint found style violations in Kotlin code."
        );
        assert!(git_error.is_none()); // Generic "failed to push" is filtered out
    }

    #[test]
    fn test_parse_push_error_hook_only() {
        let stderr = "Pre-push hook failed\nSome detailed error message";
        let (hook_error, git_error) = parse_push_error(stderr);

        assert!(hook_error.is_some());
        assert!(hook_error.unwrap().contains("Pre-push hook failed"));
        assert!(git_error.is_none());
    }

    #[test]
    fn test_parse_push_error_git_only() {
        let stderr = "error: failed to push some refs to 'origin'\nremote: Permission denied";
        let (hook_error, git_error) = parse_push_error(stderr);

        assert!(hook_error.is_none());
        assert!(git_error.is_some());
        assert_eq!(git_error.unwrap(), "remote: Permission denied");
    }

    #[test]
    fn test_parse_push_error_both() {
        let stderr =
            "Hook output line 1\nHook output line 2\nerror: some git error\nremote: remote error";
        let (hook_error, git_error) = parse_push_error(stderr);

        assert!(hook_error.is_some());
        assert!(hook_error.unwrap().contains("Hook output line 1"));
        assert!(git_error.is_some());
        assert!(git_error.unwrap().contains("some git error"));
    }

    #[test]
    fn test_parse_push_error_empty() {
        let stderr = "";
        let (hook_error, git_error) = parse_push_error(stderr);

        assert!(hook_error.is_none());
        assert!(git_error.is_none());
    }

    #[test]
    fn test_ensure_branch_attached_noop_when_on_branch() {
        let dir = tempfile::tempdir().unwrap();
        let repo = Repository::init(dir.path()).unwrap();

        // Configure git user for commits
        let mut config = repo.config().unwrap();
        config.set_str("user.name", "Test").unwrap();
        config.set_str("user.email", "test@test.com").unwrap();

        // Create an initial commit
        let sig = repo.signature().unwrap();
        let tree_id = repo.index().unwrap().write_tree().unwrap();
        let tree = repo.find_tree(tree_id).unwrap();
        repo.commit(Some("HEAD"), &sig, &sig, "init", &tree, &[])
            .unwrap();

        // HEAD is on a branch, not detached
        assert!(!repo.head_detached().unwrap());

        let branch_name = repo.head().unwrap().shorthand().unwrap().to_string();

        // Should be a no-op when HEAD is already attached
        ensure_branch_attached(&repo, &branch_name).unwrap();
        assert!(!repo.head_detached().unwrap());
    }

    #[test]
    fn test_ensure_branch_attached_reattaches_target_repository_only() {
        if run_ensure_branch_attached_child_case(ATTACH_NORMAL_CASE) {
            return;
        }

        let dir = tempfile::tempdir().unwrap();
        let repo_path = dir.path().join("target");
        let decoy_path = dir.path().join("decoy");
        let branch_name = "target-branch";
        init_repo_with_commit(&repo_path, branch_name);
        init_repo_with_commit(&decoy_path, "decoy-branch");

        let repo = Repository::open(&repo_path).unwrap();
        let oid = repo.head().unwrap().peel_to_commit().unwrap().id();
        repo.set_head_detached(oid).unwrap();
        assert!(repo.head_detached().unwrap());

        let decoy_head = git_stdout(&decoy_path, &["symbolic-ref", "HEAD"]);
        let output = run_ensure_branch_attached_child(
            "git::tests::test_ensure_branch_attached_reattaches_target_repository_only",
            ATTACH_NORMAL_CASE,
            &repo_path,
            branch_name,
            &decoy_path,
        );

        assert_eq!(
            git_stdout(&decoy_path, &["symbolic-ref", "HEAD"]),
            decoy_head,
            "the child process must not rewrite the decoy repository HEAD"
        );
        assert_child_test_succeeded(&output);

        let repo = Repository::open(&repo_path).unwrap();
        assert!(!repo.head_detached().unwrap());
        assert_eq!(repo.head().unwrap().shorthand().unwrap(), branch_name);
    }

    #[test]
    fn test_ensure_branch_attached_scopes_linked_worktree_head() {
        if run_ensure_branch_attached_child_case(ATTACH_LINKED_WORKTREE_CASE) {
            return;
        }

        let dir = tempfile::tempdir().unwrap();
        let primary_path = dir.path().join("primary");
        let linked_path = dir.path().join("linked");
        let decoy_path = dir.path().join("decoy");
        let linked_branch = "linked-branch";
        init_repo_with_commit(&primary_path, "main");
        init_repo_with_commit(&decoy_path, "decoy-branch");
        run_git(
            &primary_path,
            &[
                "worktree",
                "add",
                "-b",
                linked_branch,
                linked_path.to_str().unwrap(),
            ],
        );

        let linked_repo = Repository::open(&linked_path).unwrap();
        let linked_tip = linked_repo.head().unwrap().peel_to_commit().unwrap().id();
        linked_repo.set_head_detached(linked_tip).unwrap();
        assert!(linked_repo.head_detached().unwrap());

        let primary_head = git_stdout(&primary_path, &["symbolic-ref", "HEAD"]);
        let decoy_head = git_stdout(&decoy_path, &["symbolic-ref", "HEAD"]);
        let output = run_ensure_branch_attached_child(
            "git::tests::test_ensure_branch_attached_scopes_linked_worktree_head",
            ATTACH_LINKED_WORKTREE_CASE,
            &linked_path,
            linked_branch,
            &decoy_path,
        );

        assert_eq!(
            git_stdout(&decoy_path, &["symbolic-ref", "HEAD"]),
            decoy_head,
            "the child process must not rewrite the decoy repository HEAD"
        );
        assert_child_test_succeeded(&output);
        assert_eq!(
            git_stdout(&primary_path, &["symbolic-ref", "HEAD"]),
            primary_head,
            "reattaching the linked worktree must not change the primary checkout HEAD"
        );

        let linked_repo = Repository::open(&linked_path).unwrap();
        assert!(!linked_repo.head_detached().unwrap());
        assert_eq!(
            linked_repo.head().unwrap().shorthand().unwrap(),
            linked_branch
        );
    }

    #[test]
    fn test_ensure_branch_attached_skips_when_oids_differ() {
        let dir = tempfile::tempdir().unwrap();
        let repo = Repository::init(dir.path()).unwrap();

        let mut config = repo.config().unwrap();
        config.set_str("user.name", "Test").unwrap();
        config.set_str("user.email", "test@test.com").unwrap();

        let sig = repo.signature().unwrap();
        let tree_id = repo.index().unwrap().write_tree().unwrap();
        let tree = repo.find_tree(tree_id).unwrap();
        let oid1 = repo
            .commit(Some("HEAD"), &sig, &sig, "first", &tree, &[])
            .unwrap();

        let branch_name = repo.head().unwrap().shorthand().unwrap().to_string();

        // Create a second commit, advancing the branch
        let parent = repo.find_commit(oid1).unwrap();
        repo.commit(Some("HEAD"), &sig, &sig, "second", &tree, &[&parent])
            .unwrap();

        // Detach HEAD at the first commit (behind the branch tip)
        repo.set_head_detached(oid1).unwrap();
        assert!(repo.head_detached().unwrap());

        // Should NOT re-attach because HEAD and branch tip differ
        ensure_branch_attached(&repo, &branch_name).unwrap();
        assert!(repo.head_detached().unwrap()); // still detached
    }

    #[test]
    fn test_operation_lock_succeeds_when_no_index_lock() {
        use std::process::Command;

        let temp_dir = tempfile::tempdir().unwrap();
        let repo_path = temp_dir.path();

        Command::new("git")
            .args(["init", "--initial-branch=main"])
            .current_dir(repo_path)
            .output()
            .unwrap();
        Command::new("git")
            .args(["config", "user.email", "test@example.com"])
            .current_dir(repo_path)
            .output()
            .unwrap();
        Command::new("git")
            .args(["config", "user.name", "Test User"])
            .current_dir(repo_path)
            .output()
            .unwrap();

        // Create initial commit
        std::fs::write(repo_path.join("file.txt"), "content").unwrap();
        Command::new("git")
            .args(["add", "."])
            .current_dir(repo_path)
            .output()
            .unwrap();
        Command::new("git")
            .args(["commit", "-m", "initial"])
            .current_dir(repo_path)
            .output()
            .unwrap();

        let repo = Repository::open(repo_path).unwrap();
        let index_lock = repo_path.join(".git/index.lock");

        assert!(
            !index_lock.exists(),
            "index.lock should not exist before lock"
        );

        {
            let lock = acquire_operation_lock(&repo, "test");
            assert!(lock.is_ok(), "Should succeed when no index.lock exists");
        }

        // Lock dropped - we only check for index.lock, we don't create it
        // so there's nothing to verify about index.lock after drop
    }

    #[test]
    fn test_operation_lock_blocks_when_index_lock_exists() {
        use std::process::Command;

        let temp_dir = tempfile::tempdir().unwrap();
        let repo_path = temp_dir.path();

        Command::new("git")
            .args(["init", "--initial-branch=main"])
            .current_dir(repo_path)
            .output()
            .unwrap();
        Command::new("git")
            .args(["config", "user.email", "test@example.com"])
            .current_dir(repo_path)
            .output()
            .unwrap();
        Command::new("git")
            .args(["config", "user.name", "Test User"])
            .current_dir(repo_path)
            .output()
            .unwrap();

        std::fs::write(repo_path.join("file.txt"), "content").unwrap();
        Command::new("git")
            .args(["add", "."])
            .current_dir(repo_path)
            .output()
            .unwrap();
        Command::new("git")
            .args(["commit", "-m", "initial"])
            .current_dir(repo_path)
            .output()
            .unwrap();

        let repo = Repository::open(repo_path).unwrap();
        let index_lock = repo_path.join(".git/index.lock");

        // Create an index.lock file to simulate git holding the lock
        // (git's real index.lock is a binary copy of the index, not text)
        std::fs::write(&index_lock, "binary index data").unwrap();

        // acquire_operation_lock should timeout and fail
        // Use short timeout (1 second) for test speed
        let result = acquire_operation_lock_with_timeout(&repo, "test", 1);
        assert!(result.is_err(), "Should fail when index.lock exists");

        let err = result.unwrap_err().to_string();
        assert!(
            err.contains("git operation is currently in progress") || err.contains("index.lock"),
            "Error should mention git operation in progress. Got: {}",
            err
        );

        // Clean up
        std::fs::remove_file(&index_lock).ok();
    }

    #[test]
    #[allow(clippy::type_complexity)]
    fn test_build_push_args_matrix() {
        let cases: &[((bool, bool, bool), &[&str])] = &[
            (
                (true, false, false),
                &["push", "--force-with-lease", "origin", "feat/x"],
            ),
            (
                (true, false, true),
                &[
                    "push",
                    "--force-with-lease",
                    "--no-verify",
                    "origin",
                    "feat/x",
                ],
            ),
            (
                (false, true, false),
                &["push", "--force", "origin", "feat/x"],
            ),
            (
                (false, true, true),
                &["push", "--force", "--no-verify", "origin", "feat/x"],
            ),
            ((false, false, false), &["push", "origin", "feat/x"]),
            (
                (false, false, true),
                &["push", "--no-verify", "origin", "feat/x"],
            ),
        ];

        for ((fwl, hard, no_verify), expected) in cases {
            let got = build_push_args("feat/x", *fwl, *hard, *no_verify);
            assert_eq!(
                got.as_slice(),
                *expected,
                "mismatch for (fwl={}, hard={}, no_verify={})",
                fwl,
                hard,
                no_verify
            );
        }
    }

    #[test]
    fn push_retry_is_prevented_when_second_authorization_fails() {
        use std::cell::{Cell, RefCell};

        let events = RefCell::new(Vec::new());
        let authorizations = Cell::new(0);

        let result = push_branch_with_confirmation_and_runner(
            "feat/x",
            PushOptions {
                force_with_lease: true,
                hard_force: false,
                no_verify: false,
            },
            true,
            |_| {
                events.borrow_mut().push("confirm".to_string());
                true
            },
            || {
                authorizations.set(authorizations.get() + 1);
                events
                    .borrow_mut()
                    .push(format!("authorize {}", authorizations.get()));
                if authorizations.get() == 2 {
                    Err(GgError::Other("review changed".to_string()))
                } else {
                    Ok(())
                }
            },
            |args| {
                events.borrow_mut().push(args.join(" "));
                Ok(PushCommandOutput {
                    success: false,
                    stderr: b"stale info".to_vec(),
                })
            },
        );

        assert_eq!(result.unwrap_err().to_string(), "review changed");
        assert_eq!(
            events.borrow().as_slice(),
            [
                "authorize 1",
                "push --force-with-lease origin feat/x",
                "confirm",
                "authorize 2",
            ]
        );
    }

    /// Drive `retry_attempt_hook` (the sync push's `before_attempt`) through
    /// a stale-lease push that the user confirms: the first push is refused
    /// with "stale info", the forced retry succeeds. Returns the result, the
    /// event log and the failure flag.
    fn run_retry_hook(fail_authorize: bool, fail_mark: bool) -> (Result<()>, Vec<String>, bool) {
        use std::cell::{Cell, RefCell};

        let events = RefCell::new(Vec::new());
        let failed = Cell::new(false);
        let authorize = || -> Result<()> {
            events.borrow_mut().push("authorize".to_string());
            if fail_authorize {
                Err(GgError::Other("review changed".to_string()))
            } else {
                Ok(())
            }
        };
        let mark = || -> Result<()> {
            events.borrow_mut().push("mark".to_string());
            if fail_mark {
                Err(GgError::Other("barrier write failed".to_string()))
            } else {
                Ok(())
            }
        };
        let result = push_branch_with_confirmation_and_runner(
            "feat/x",
            PushOptions {
                force_with_lease: true,
                hard_force: false,
                no_verify: false,
            },
            true,
            |_| {
                events.borrow_mut().push("confirm".to_string());
                true
            },
            retry_attempt_hook(authorize, mark, &failed),
            |args| {
                let first = events.borrow().iter().all(|e| !e.starts_with("push"));
                events.borrow_mut().push(args.join(" "));
                Ok(PushCommandOutput {
                    success: !first,
                    stderr: if first {
                        b"stale info".to_vec()
                    } else {
                        Vec::new()
                    },
                })
            },
        );
        let log = events.into_inner();
        (result, log, failed.get())
    }

    #[test]
    fn retry_hook_reauthorizes_and_marks_before_the_forced_push_only() {
        let (result, log, failed) = run_retry_hook(false, false);
        result.unwrap();
        assert_eq!(
            log,
            [
                "push --force-with-lease origin feat/x",
                "confirm",
                "authorize",
                "mark",
                "push --force origin feat/x",
            ]
        );
        assert!(!failed);
    }

    #[test]
    fn retry_hook_refused_authorization_sends_no_forced_push() {
        let (result, log, failed) = run_retry_hook(true, false);
        assert_eq!(result.unwrap_err().to_string(), "review changed");
        assert_eq!(
            log,
            [
                "push --force-with-lease origin feat/x",
                "confirm",
                "authorize",
            ]
        );
        assert!(failed);
    }

    #[test]
    fn retry_hook_failed_barrier_sends_no_forced_push() {
        let (result, log, failed) = run_retry_hook(false, true);
        assert_eq!(result.unwrap_err().to_string(), "barrier write failed");
        assert_eq!(
            log,
            [
                "push --force-with-lease origin feat/x",
                "confirm",
                "authorize",
                "mark",
            ]
        );
        assert!(failed);
    }

    fn setup_remote_branch_for_delete() -> (
        tempfile::TempDir,
        std::path::PathBuf,
        std::path::PathBuf,
        Repository,
        Oid,
    ) {
        let temp_dir = tempfile::tempdir().unwrap();
        let repo_path = temp_dir.path().join("repo");
        let remote_path = temp_dir.path().join("remote.git");
        std::fs::create_dir_all(&repo_path).unwrap();
        std::fs::create_dir_all(&remote_path).unwrap();
        run_git(&remote_path, &["init", "--bare", "--initial-branch=main"]);
        run_git(&repo_path, &["init", "--initial-branch=main"]);
        run_git(&repo_path, &["config", "user.email", "test@example.com"]);
        run_git(&repo_path, &["config", "user.name", "Test User"]);
        std::fs::write(repo_path.join("file.txt"), "one\n").unwrap();
        run_git(&repo_path, &["add", "."]);
        run_git(&repo_path, &["commit", "-m", "one"]);
        run_git(
            &repo_path,
            &["remote", "add", "origin", remote_path.to_str().unwrap()],
        );
        run_git(&repo_path, &["push", "origin", "HEAD:refs/heads/feature"]);
        let repo = Repository::open(&repo_path).unwrap();
        let oid = repo.head().unwrap().target().unwrap();
        (temp_dir, repo_path, remote_path, repo, oid)
    }

    #[test]
    fn delete_remote_branch_resolves_tip_when_tracking_ref_is_absent() {
        let (_temp_dir, repo_path, remote_path, repo, server_oid) =
            setup_remote_branch_for_delete();
        run_git(
            &repo_path,
            &["update-ref", "-d", "refs/remotes/origin/feature"],
        );

        let deleted = delete_remote_branch(&repo, "feature").unwrap();
        assert_eq!(deleted, Some(server_oid));
        let output = Command::new("git")
            .args([
                "--git-dir",
                remote_path.to_str().unwrap(),
                "show-ref",
                "refs/heads/feature",
            ])
            .output()
            .unwrap();
        assert!(!output.status.success());
    }

    #[test]
    fn delete_remote_branch_uses_server_tip_when_tracking_ref_is_stale() {
        let (_temp_dir, repo_path, remote_path, repo, stale_oid) = setup_remote_branch_for_delete();
        std::fs::write(repo_path.join("file.txt"), "two\n").unwrap();
        run_git(&repo_path, &["add", "."]);
        run_git(&repo_path, &["commit", "-m", "two"]);
        let server_oid = repo.head().unwrap().target().unwrap();
        run_git(&repo_path, &["push", "origin", "HEAD:refs/heads/feature"]);
        run_git(
            &repo_path,
            &[
                "update-ref",
                "refs/remotes/origin/feature",
                &stale_oid.to_string(),
            ],
        );

        let deleted = delete_remote_branch(&repo, "feature").unwrap();
        assert_eq!(deleted, Some(server_oid));
        let output = Command::new("git")
            .args([
                "--git-dir",
                remote_path.to_str().unwrap(),
                "show-ref",
                "refs/heads/feature",
            ])
            .output()
            .unwrap();
        assert!(!output.status.success());
    }

    #[test]
    fn delete_remote_branch_refuses_when_server_tip_changes_after_lookup() {
        let (_temp_dir, repo_path, remote_path, repo, original_oid) =
            setup_remote_branch_for_delete();
        std::fs::write(repo_path.join("file.txt"), "race winner\n").unwrap();
        run_git(&repo_path, &["add", "."]);
        run_git(&repo_path, &["commit", "-m", "race winner"]);
        let changed_oid = repo.head().unwrap().target().unwrap();
        run_git(
            &repo_path,
            &["push", "origin", "HEAD:refs/heads/race-source"],
        );

        let hook = repo_path.join(".git/hooks/pre-push");
        std::fs::write(
            &hook,
            format!(
                "#!/bin/sh\ngit --git-dir='{}' update-ref refs/heads/feature {}\n",
                remote_path.display(),
                changed_oid
            ),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut permissions = std::fs::metadata(&hook).unwrap().permissions();
            permissions.set_mode(0o755);
            std::fs::set_permissions(&hook, permissions).unwrap();
        }

        let error = delete_remote_branch(&repo, "feature").unwrap_err();
        assert!(error.to_string().contains("uncertain outcome"));
        let output = Command::new("git")
            .args([
                "--git-dir",
                remote_path.to_str().unwrap(),
                "rev-parse",
                "refs/heads/feature",
            ])
            .output()
            .unwrap();
        assert!(output.status.success());
        assert_eq!(
            String::from_utf8_lossy(&output.stdout).trim(),
            changed_oid.to_string()
        );
        assert_ne!(changed_oid, original_oid);
    }
}

/// Remote provider type
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)]
pub enum RemoteProvider {
    GitHub,
    GitLab,
}

/// Detect the remote provider based on a remote URL
#[allow(dead_code)]
pub fn detect_remote_provider_from_url(url: &str) -> Option<RemoteProvider> {
    match remote_url_host(url)?.to_ascii_lowercase().as_str() {
        "github.com" => Some(RemoteProvider::GitHub),
        "gitlab.com" => Some(RemoteProvider::GitLab),
        _ => None,
    }
}

fn remote_url_host(url: &str) -> Option<&str> {
    let url = url.trim();
    if url.is_empty() {
        return None;
    }

    let authority = if let Some((_, rest)) = url.split_once("://") {
        rest.split(['/', '?', '#']).next()?
    } else if let Some((authority, _)) = url.split_once(':') {
        authority
    } else if url.contains('@') {
        url.split('/').next()?
    } else {
        return None;
    };

    let host_with_port = authority.rsplit('@').next()?;
    let host = host_with_port
        .strip_prefix('[')
        .and_then(|host| host.split_once(']').map(|(host, _)| host))
        .unwrap_or_else(|| host_with_port.split(':').next().unwrap_or(host_with_port));

    if host.is_empty() {
        None
    } else {
        Some(host)
    }
}

/// Detect the remote provider based on the remote URL
#[allow(dead_code)]
pub fn detect_remote_provider(repo: &Repository) -> Result<RemoteProvider> {
    let remote = repo
        .find_remote("origin")
        .map_err(|_| GgError::Other("No origin remote found".to_string()))?;

    let url = remote
        .url()
        .map_err(|_| GgError::Other("Origin remote has no URL".to_string()))?;

    detect_remote_provider_from_url(url).ok_or_else(|| {
        GgError::Other(format!(
            "Could not detect remote provider from URL: {}. Supported: github.com, gitlab.com",
            url
        ))
    })
}

#[cfg(test)]
mod remote_provider_tests {
    use super::{detect_remote_provider_from_url, RemoteProvider};

    #[test]
    fn detects_github_remotes() {
        for url in [
            "git@github.com:mrmans0n/zjctl.git",
            "https://github.com/user/repo.git",
            "ssh://git@github.com/user/repo.git",
            "git@github.com/user/repo.git",
            "https://github.com:443/user/repo.git",
            "GIT@GITHUB.COM:user/repo.git",
        ] {
            assert_eq!(
                detect_remote_provider_from_url(url),
                Some(RemoteProvider::GitHub),
                "url: {url}"
            );
        }
    }

    #[test]
    fn detects_gitlab_remotes() {
        for url in [
            "git@gitlab.com:user/repo.git",
            "https://gitlab.com/user/repo.git",
            "ssh://git@gitlab.com/user/repo.git",
            "git@gitlab.com/user/repo.git",
            "https://gitlab.com:443/user/repo.git",
            "GIT@GITLAB.COM:user/repo.git",
        ] {
            assert_eq!(
                detect_remote_provider_from_url(url),
                Some(RemoteProvider::GitLab),
                "url: {url}"
            );
        }
    }

    #[test]
    fn ignores_unknown_self_hosted_and_false_positive_remotes() {
        for url in [
            "git@custom-host.com:user/repo.git",
            "https://example.com/user/repo.git",
            "git@gitlab.mycompany.com:user/repo.git",
            "https://github.enterprise.local/org/repo.git",
            "git@notgithub.com:user/repo.git",
            "https://example.com/github.com/user/repo.git",
            "https://gitlab.com.example.com/user/repo.git",
            "",
        ] {
            assert_eq!(detect_remote_provider_from_url(url), None, "url: {url}");
        }
    }
}
