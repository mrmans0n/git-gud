//! Configuration management for git-gud
//!
//! Config is stored in `.git/gg/config.json` and contains:
//! - Default settings (base branch, username, lint commands)
//! - Per-stack settings and MR mappings

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use fs2::FileExt;
use serde::{Deserialize, Serialize};

use crate::error::{GgError, Result};
use crate::journal::{ChangeKind, ChangeState, RemoteChange};

/// Default configuration values
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Defaults {
    /// Git hosting provider ("github" or "gitlab")
    /// Used for self-hosted instances where URL detection fails
    pub provider: Option<String>,

    /// GitLab-specific defaults
    #[serde(default)]
    pub gitlab: GitLabDefaults,

    /// GitHub-specific defaults
    #[serde(default)]
    pub github: GithubDefaults,

    /// Base branch name (default: auto-detect main/master/trunk)
    pub base: Option<String>,

    /// Username for branch naming (default: glab whoami)
    pub branch_username: Option<String>,

    /// Lint commands to run per commit
    #[serde(default)]
    pub lint: Vec<String>,

    /// Deprecated: kept for backward compatibility with existing config files.
    /// Runtime behavior always enforces GG-ID metadata normalization.
    #[serde(default = "default_true")]
    pub auto_add_gg_ids: bool,

    /// Timeout in minutes for `gg land --wait` (default: 30)
    pub land_wait_timeout_minutes: Option<u64>,

    /// Automatically clean up stack after landing all PRs/MRs (default: false)
    #[serde(default)]
    pub land_auto_clean: bool,

    /// Use admin privileges to bypass approval requirements on land (default: false)
    #[serde(default)]
    pub land_admin: bool,

    /// Automatically run lint before sync (default: false)
    #[serde(default)]
    pub sync_auto_lint: bool,

    /// Automatically rebase before sync when stack base is behind origin/<base> (default: false)
    #[serde(default)]
    pub sync_auto_rebase: bool,

    /// Warn/rebase threshold for sync when base is behind origin/<base> (default: 1)
    #[serde(default = "default_sync_behind_threshold")]
    pub sync_behind_threshold: usize,

    /// Default action for `gg amend` when unstaged changes are present (default: ask)
    #[serde(default)]
    pub unstaged_action: UnstagedAction,

    /// Create new PRs/MRs as drafts by default during sync (default: false)
    #[serde(default)]
    pub sync_draft: bool,

    /// Update PR/MR descriptions on re-sync (default: true)
    #[serde(default = "default_true")]
    pub sync_update_descriptions: bool,

    /// Update PR/MR titles on re-sync (default: false)
    #[serde(default)]
    pub sync_update_title: bool,

    /// Post and maintain a managed navigation comment on each PR/MR in a
    /// multi-entry stack. Default: false (opt-in).
    #[serde(default)]
    pub stack_nav_comments: bool,
}

fn default_sync_behind_threshold() -> usize {
    1
}

fn default_true() -> bool {
    true
}

/// Behavior for `gg amend` when unstaged changes are detected.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum UnstagedAction {
    /// Prompt the user to choose what to do.
    #[default]
    Ask,
    /// Stage all changes (including untracked files) and continue automatically.
    Add,
    /// Stash unstaged changes and continue automatically.
    Stash,
    /// Continue without including unstaged changes.
    Continue,
    /// Abort the operation when unstaged changes are present.
    Abort,
}

impl Default for Defaults {
    fn default() -> Self {
        Self {
            provider: None,
            gitlab: GitLabDefaults::default(),
            github: GithubDefaults::default(),
            base: None,
            branch_username: None,
            lint: Vec::new(),
            auto_add_gg_ids: true,
            land_wait_timeout_minutes: None,
            land_auto_clean: false,
            land_admin: false,
            sync_auto_lint: false,
            sync_auto_rebase: false,
            sync_behind_threshold: default_sync_behind_threshold(),
            unstaged_action: UnstagedAction::Ask,
            sync_draft: false,
            sync_update_descriptions: true,
            sync_update_title: false,
            stack_nav_comments: false,
        }
    }
}

/// GitLab-specific default settings
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
pub struct GitLabDefaults {
    /// When landing, request GitLab to auto-merge the MR when the pipeline succeeds
    /// ("merge when pipeline succeeds") instead of attempting an immediate merge.
    #[serde(default)]
    pub auto_merge_on_land: bool,
}

/// GitHub Stacked PR integration behavior during sync.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum GithubStacksIntegration {
    Off,
    #[default]
    Auto,
    Force,
}

/// GitHub-specific default settings.
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
pub struct GithubDefaults {
    #[serde(default)]
    pub stacks_integration: GithubStacksIntegration,
}

/// Durable identity for a review create request whose provider response may be ambiguous.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ReviewCreationIntent {
    pub source_branch: String,
    pub target_branch: String,
    pub origin_operation_id: String,
    /// The existing review this create replaces, when the create is a
    /// replacement for a review whose source branch changed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replaces: Option<ReplacedReview>,
    /// The entry head pushed before the create request. A recovered review
    /// must be at this head. Absent in intents written by v0.10.11.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head_sha: Option<String>,
}

/// Durable evidence of a direct merge request whose response may be lost.
///
/// Saved after the Land operation persists its remote-uncertainty barrier and
/// before the merge request is sent, and bound to that exact operation. It
/// lives in the journal (see [`crate::direct_merge`]).
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct DirectMergeAttempt {
    /// Provider name (`github` or `gitlab`).
    pub provider: String,
    pub number: u64,
    #[serde(default)]
    pub url: String,
    pub source_branch: String,
    pub head_sha: String,
    pub target_branch: String,
    pub operation_id: String,
}

/// Immutable identity of a review superseded by a replacement review.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ReplacedReview {
    pub number: u64,
    #[serde(default)]
    pub url: String,
    pub source_branch: String,
    pub target_branch: String,
}

/// Progress of the follow-up work on a replaced review.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ReplacementFollowupPhase {
    /// The closing comment has not been requested yet.
    CommentPending,
    /// The closing comment may have reached the provider.
    CommentAttempted,
    /// The comment is confirmed; the close has not been requested yet.
    ClosePending,
    /// The close may have reached the provider.
    CloseAttempted,
}

/// Durable follow-up for a replaced review: comment on it, then close it.
///
/// Installed together with the replacement mapping so the old review stays
/// reachable until both steps conclusively complete.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ReplacementFollowup {
    /// Provider name (`github` or `gitlab`).
    pub provider: String,
    /// The `origin` remote URL identifying the provider project.
    pub project: String,
    pub old: ReplacedReview,
    pub replacement_number: u64,
    #[serde(default)]
    pub replacement_url: String,
    pub replacement_source: String,
    pub replacement_target: String,
    /// Operation that created the replacement.
    pub operation_id: String,
    pub phase: ReplacementFollowupPhase,
}

/// Durability state for one post-merge provider mutation.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum LandMaintenanceMutationState {
    /// The request may have reached the provider; automatic retry is unsafe.
    Attempted,
    /// The provider returned a conclusive success response.
    Completed,
}

/// A post-merge retarget or push as v0.10.13 recorded it in
/// [`LandMaintenanceProgress`]. Read only: loading moves the attempted ones
/// into the journal (see [`crate::land_maintenance`]) and nothing writes it.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(try_from = "LegacyLandMaintenanceMutationWire")]
pub struct LegacyLandMaintenanceMutation {
    pub state: LandMaintenanceMutationState,
    pub operation_id: String,
    pub target_base: Option<String>,
    /// Exact source branch for retargets, or source commit confirmed by a push.
    pub pushed_oid: Option<String>,
    /// Exact previous base for retargets, or the latest superseding push commit.
    pub superseded_by_oid: Option<String>,
}

#[derive(Deserialize)]
struct LegacyLandMaintenanceMutationWire {
    state: LandMaintenanceMutationState,
    operation_id: String,
    #[serde(default)]
    target_base: Option<String>,
    #[serde(default)]
    source_branch: Option<String>,
    #[serde(default)]
    previous_base: Option<String>,
    #[serde(default)]
    pushed_oid: Option<String>,
    #[serde(default)]
    superseded_by_oid: Option<String>,
}

impl TryFrom<LegacyLandMaintenanceMutationWire> for LegacyLandMaintenanceMutation {
    type Error = &'static str;

    fn try_from(wire: LegacyLandMaintenanceMutationWire) -> std::result::Result<Self, Self::Error> {
        let retarget = wire.target_base.is_some();
        let conflict = if retarget {
            wire.pushed_oid.is_some() || wire.superseded_by_oid.is_some()
        } else {
            wire.source_branch.is_some() || wire.previous_base.is_some()
        };
        if conflict {
            return Err("conflicting Land maintenance mutation authority");
        }
        Ok(Self {
            state: wire.state,
            operation_id: wire.operation_id,
            target_base: wire.target_base,
            pushed_oid: if retarget {
                wire.source_branch
            } else {
                wire.pushed_oid
            },
            superseded_by_oid: if retarget {
                wire.previous_base
            } else {
                wire.superseded_by_oid
            },
        })
    }
}

/// Worktree ownership of a local downstream rebase performed by Land.
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum LandLocalRebaseOwnership {
    /// Legacy state without enough information to select a worktree safely.
    #[default]
    Unknown,
    /// The exact Git directory of the worktree that owns the temporary checkout.
    WorktreeGitDir { git_dir: String },
}

fn land_local_rebase_ownership_is_unknown(ownership: &LandLocalRebaseOwnership) -> bool {
    matches!(ownership, LandLocalRebaseOwnership::Unknown)
}

/// Durable state of one local downstream rebase performed by Land.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LandLocalRebase {
    pub state: LandMaintenanceMutationState,
    /// The local-only Land segment of this rebase. Its record shows HEAD as
    /// it was when the segment began, which for every branch after the first
    /// is the previous entry branch, not the caller's checkout: that is kept
    /// in [`LandMaintenanceProgress::caller_checkout`].
    pub operation_id: String,
    /// Worktree ownership required to recover this temporary checkout safely.
    #[serde(
        default,
        skip_serializing_if = "land_local_rebase_ownership_is_unknown"
    )]
    pub ownership: LandLocalRebaseOwnership,
    pub branch: String,
    pub previous_oid: String,
    /// Exact branch tip produced by a conclusively successful rebase.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rebased_oid: Option<String>,
}

/// GitLab identity that must be reauthorized before a deferred Land deletion.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct GitLabBranchDeletionAuthorization {
    pub mr_number: u64,
    pub project_url: String,
}

/// Restart-safe progress for maintenance after one merged stack entry.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LandMaintenanceProgress {
    pub merged_mr: u64,
    /// v0.10.13's retargets, by review number. Read on load, moved into the
    /// journal there, and never written again.
    #[serde(default, skip_serializing)]
    pub retargets: HashMap<String, LegacyLandMaintenanceMutation>,
    /// v0.10.13's pushes, by branch. Read on load, moved into the journal
    /// there, and never written again.
    #[serde(default, skip_serializing)]
    pub pushes: HashMap<String, LegacyLandMaintenanceMutation>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub local_rebases: HashMap<String, LandLocalRebase>,
    /// Where HEAD was before Land checked out an entry branch to rebase it,
    /// saved in the same write as each local rebase's `attempted` record.
    /// Cleared when Land restores the checkout (after the rebases, or at the
    /// start of the next `gg land` after a crash), when the user has moved
    /// HEAD off `left_on`, with its progress record, and by
    /// `gg reconcile --discard-pending`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caller_checkout: Option<SavedCallerCheckout>,
}

/// The caller's checkout as Land found it before its local rebases.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SavedCallerCheckout {
    /// The exact Git directory of the worktree whose HEAD this is.
    pub git_dir: String,
    pub head: SavedHead,
    /// The `refs/heads/...` entry branch Land checked out last.
    pub left_on: String,
}

/// A saved HEAD: a local branch at an exact commit, or a detached commit.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SavedHead {
    Attached { reference: String, oid: String },
    Detached { oid: String },
}

/// How far a GitLab landing request got: attempted, or a completed hand-off
/// Land resumes (journal `target.handoff = "completed"`).
#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum GitLabLandingAttemptState {
    #[default]
    Attempted,
    Completed,
}

/// A GitLab landing request whose result has not been durably confirmed. It
/// lives in the journal (see [`crate::gitlab_landing`]).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct GitLabLandingAttempt {
    pub mr_number: u64,
    pub action: String,
    pub operation_id: String,
    #[serde(default)]
    pub state: GitLabLandingAttemptState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_project_id: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_project_id: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_oid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pipeline_id: Option<u64>,
}

/// The stack commit an entry branch held before land rebased it, and the tip
/// land's last completed rebase left (`None` while a rebase is attempted).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LandRebaseOrigin {
    pub entry_oid: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rebased_oid: Option<String>,
}

/// Per-stack configuration
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct StackConfig {
    /// Base branch override for this stack
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base: Option<String>,

    /// Mapping from entry-id to MR number
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub mrs: HashMap<String, u64>,

    /// v0.10.13's review creates that must be resolved before another create
    /// is attempted, by GG-ID. Read on load, moved into the journal there (see
    /// [`crate::review_creation`]), and never written again; read them through
    /// `Config::get_review_creation_intent`.
    #[serde(default, skip_serializing)]
    pub review_creation_intents: HashMap<String, ReviewCreationIntent>,

    /// v0.10.13's direct merge request in flight for this stack. Read on
    /// load, moved into the journal there (see [`crate::direct_merge`]), and
    /// never written again; read it through [`Config::direct_merge_attempt`].
    #[serde(default, skip_serializing)]
    pub direct_merge_attempt: Option<DirectMergeAttempt>,

    /// v0.10.13's replaced reviews whose closing comment or close is still
    /// outstanding, by GG-ID. Read on load, moved into the journal there (see
    /// [`crate::review_creation`]), and never written again; read them through
    /// [`Config::replacement_followups_of`].
    #[serde(default, skip_serializing)]
    pub replacement_followups: HashMap<String, ReplacementFollowup>,

    /// v0.10.13's GitLab landing request in flight for this stack (squash
    /// update, pipeline creation or auto-merge queue). Read on load, moved
    /// into the journal there (see [`crate::gitlab_landing`]), and never
    /// written again; read it through [`Config::gitlab_landing_attempt`].
    #[serde(default, skip_serializing)]
    pub gitlab_landing_attempt: Option<GitLabLandingAttempt>,

    /// v0.10.13's GitLab merge-train queue or requeue request in flight. Read
    /// on load, moved into the journal there (see [`crate::gitlab_landing`]),
    /// and never written again; read it through
    /// [`Config::gitlab_merge_train_queue_attempt`].
    #[serde(default, skip_serializing)]
    pub gitlab_merge_train_queue_attempt: Option<GitLabLandingAttempt>,

    /// Restart-safe post-merge mutation progress by merged GG-ID.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub land_maintenance: HashMap<String, LandMaintenanceProgress>,

    /// Land's own rebases of entry branches, by entry branch: proof that the
    /// branch's tip derives from a stack commit only through land's rebases.
    /// Written by each post-merge local rebase (in the save that records it
    /// `Attempted`, completed in the save that records it `Completed`, removed
    /// when it fails). Cleared:
    /// - when the entry merges: moved into its land deletion as
    ///   `landed_entry_oid` in the final replacement;
    /// - with the stack;
    /// - by `gg reconcile --discard-pending`, which clears every chain of a
    ///   stack whose `land_maintenance` marker it discards
    ///   (`recovery::discard`).
    ///
    /// Not a marker: it is read only at that final replacement, and a stale
    /// chain is harmless because it counts only when its `rebased_oid` is
    /// exactly the merged head.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub land_rebase_origins: HashMap<String, LandRebaseOrigin>,

    /// Absolute path to a linked worktree for this stack
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worktree_path: Option<String>,
}

/// Lifecycle of an authorized remote entry-branch deletion.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RemoteBranchDeletionState {
    #[default]
    Pending,
    /// The delete was attempted, but its final local persistence is not known.
    Deleting,
}

/// Durable, version-bound authority to delete one remote entry branch.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PendingRemoteBranchDeletion {
    pub remote: String,
    pub branch: String,
    pub expected_oid: String,
    pub source_operation_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gitlab_land_authorization: Option<GitLabBranchDeletionAuthorization>,
    /// Review number a verified `gg land` merged for this branch. Present means
    /// a *land intent* (authorised by a merge; cleared by a successful delete,
    /// the branch already being gone, or `gg reconcile --discard-pending`);
    /// absent means a *drop intent*. Additive: no schema bump. An older binary
    /// that rewrites the config drops the tag and treats the intent as a drop
    /// intent, which is still safe because the OID recorded is the merged head.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub landed_review: Option<u64>,
    /// Land intents only: the stack commit land's own rebases started from,
    /// set only when that chain of rebases (`StackConfig::land_rebase_origins`)
    /// ends exactly at the merged head (`expected_oid`). `None` otherwise,
    /// including when land did not rebase the branch to the merged head, for
    /// drop intents, and for land intents written before it existed; those
    /// count only at the merged head. `land --clean` counts an unmapped entry
    /// at either commit as landed earlier. Journal `target.landed_entry_oid`,
    /// absent when `None`. Cleared with its deletion entry: a successful
    /// delete, the branch already being gone, or `gg reconcile
    /// --discard-pending`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub landed_entry_oid: Option<String>,
    #[serde(default)]
    pub state: RemoteBranchDeletionState,
}

impl PendingRemoteBranchDeletion {
    /// Whether a verified land merge authorised this deletion.
    pub fn is_land(&self) -> bool {
        self.landed_review.is_some()
    }
}

/// Highest on-disk schema version of `config.json` this gg reads and writes.
/// Bump it only for a change an older binary would lose or misread; a binary
/// refuses to save a config whose version is newer than this. It equals
/// [`JOURNAL_SCHEMA_VERSION`]: this gg writes journal entries (remote branch
/// deletions).
pub const CONFIG_SCHEMA_VERSION: u32 = 3;

/// Version written for a config whose `pending_remote_changes` is non-empty.
/// v0.10.13 and older refuse to rewrite such a config, so it is written only
/// while a remote change is pending.
pub const JOURNAL_SCHEMA_VERSION: u32 = 3;

/// Version of a config that carries no journal entries: what v0.10.12 and
/// v0.10.13 wrote and can still read and write, so a downgrade keeps working
/// once the journal is empty.
const JOURNAL_FREE_CONFIG_SCHEMA_VERSION: u32 = 2;

/// Version of a `config.json` written before configs carried one.
fn legacy_config_schema_version() -> u32 {
    1
}

/// Root configuration structure
///
/// Serialization is hand-written (see `ConfigWire`) because the version
/// written depends on the journal: [`JOURNAL_SCHEMA_VERSION`] when
/// `pending_remote_changes` is non-empty, otherwise 2. Deserialization goes
/// through `ConfigOnDisk`, which also reads the legacy deletion field.
#[derive(Debug, Clone, Deserialize)]
#[serde(from = "ConfigOnDisk")]
pub struct Config {
    /// Schema version read from disk (1 when absent). Saving writes
    /// [`JOURNAL_SCHEMA_VERSION`] when the journal is non-empty and 2
    /// otherwise, and refuses an on-disk version newer than
    /// [`CONFIG_SCHEMA_VERSION`].
    pub schema_version: u32,

    /// Default settings
    pub defaults: Defaults,

    /// Template for stack worktree path.
    /// Variables: {repo} and {stack}
    pub worktree_base_path: Option<String>,

    /// Per-stack configurations
    pub stacks: HashMap<String, StackConfig>,

    /// Journal of in-flight remote changes, including queued remote branch
    /// deletions (read them through [`Config::remote_deletions`]). Cleared by
    /// the executor on success or rejection, by the resolver, or by
    /// `gg reconcile --discard-pending`.
    pub pending_remote_changes: Vec<RemoteChange>,
}

/// `config.json` as read from disk.
#[derive(Deserialize)]
struct ConfigOnDisk {
    #[serde(default = "legacy_config_schema_version")]
    schema_version: u32,
    #[serde(default)]
    defaults: Defaults,
    #[serde(default)]
    worktree_base_path: Option<String>,
    #[serde(default)]
    stacks: HashMap<String, StackConfig>,
    /// Where v0.10.13 and older kept remote branch deletions. Read only:
    /// moved into the journal on load and never written again (Land's
    /// legacy retargets and pushes in `stacks` are moved the same way).
    #[serde(default)]
    pending_remote_branch_deletions: Vec<PendingRemoteBranchDeletion>,
    #[serde(default)]
    pending_remote_changes: Vec<RemoteChange>,
}

impl From<ConfigOnDisk> for Config {
    fn from(disk: ConfigOnDisk) -> Self {
        let ConfigOnDisk {
            schema_version,
            defaults,
            worktree_base_path,
            stacks,
            pending_remote_branch_deletions,
            mut pending_remote_changes,
        } = disk;
        // A journal entry for the same remote branch wins over a legacy one.
        for deletion in &pending_remote_branch_deletions {
            let journaled = pending_remote_changes
                .iter()
                .any(|change| is_deletion_of(change, &deletion.remote, &deletion.branch));
            if !journaled {
                pending_remote_changes.push(RemoteChange::from(deletion));
            }
        }
        let mut config = Config {
            schema_version,
            defaults,
            worktree_base_path,
            stacks,
            pending_remote_changes,
        };
        // v0.10.13's post-merge retargets and pushes move the same way, and
        // so do sync's review creation intents and replacement follow-ups and
        // Land's direct merge attempts and GitLab landing requests.
        crate::land_maintenance::translate_legacy_maintenance(&mut config);
        crate::review_creation::translate_legacy_review_markers(&mut config);
        crate::direct_merge::translate_legacy_direct_merge(&mut config);
        crate::gitlab_landing::translate_legacy_gitlab_landing(&mut config);
        config
    }
}

/// Whether `change` is the well-formed journal entry deleting
/// `remote`/`branch`.
fn is_deletion_of(change: &RemoteChange, remote: &str, branch: &str) -> bool {
    as_deletion(change)
        .is_some_and(|deletion| deletion.remote == remote && deletion.branch == branch)
}

/// The deletion a journal entry holds, if it is a well-formed one.
///
/// A `remote_deletion` entry that does not convert is *malformed*. One rule
/// holds for it everywhere: it is never dropped or rewritten by the deletion
/// accessors (only `gg reconcile --discard-pending` removes it), it counts as
/// present for its branch (`id`) so nothing queues a second deletion of that
/// branch, and reconcile lists it as undetermined with the conversion error
/// (see [`Config::malformed_remote_deletion`]).
fn as_deletion(change: &RemoteChange) -> Option<PendingRemoteBranchDeletion> {
    PendingRemoteBranchDeletion::try_from(change).ok()
}

/// Borrowed serialization form of [`Config`], with the schema version
/// computed from the content.
#[derive(Serialize)]
struct ConfigWire<'a> {
    schema_version: u32,
    defaults: &'a Defaults,
    #[serde(skip_serializing_if = "Option::is_none")]
    worktree_base_path: &'a Option<String>,
    #[serde(skip_serializing_if = "HashMap::is_empty")]
    stacks: &'a HashMap<String, StackConfig>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pending_remote_changes: &'a Vec<RemoteChange>,
}

impl Serialize for Config {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        // Exhaustive on purpose: a new `Config` field must be mapped here
        // (or the build fails) instead of being silently dropped on save.
        let Config {
            schema_version: _,
            defaults,
            worktree_base_path,
            stacks,
            pending_remote_changes,
        } = self;
        let schema_version = if pending_remote_changes.is_empty() {
            JOURNAL_FREE_CONFIG_SCHEMA_VERSION
        } else {
            JOURNAL_SCHEMA_VERSION
        };
        ConfigWire {
            schema_version,
            defaults,
            worktree_base_path,
            stacks,
            pending_remote_changes,
        }
        .serialize(serializer)
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            schema_version: JOURNAL_FREE_CONFIG_SCHEMA_VERSION,
            defaults: Defaults::default(),
            worktree_base_path: None,
            stacks: HashMap::new(),
            pending_remote_changes: Vec::new(),
        }
    }
}

pub(crate) type ConfigSaveOutcome = crate::durable::ReplaceOutcome;

impl Config {
    /// Load config from the given git directory
    /// Uses file locking to prevent race conditions with concurrent operations
    pub fn load(git_dir: &Path) -> Result<Self> {
        let config_path = Self::config_path(git_dir);

        if !config_path.exists() {
            return Ok(Config::default());
        }

        // Acquire shared lock for reading (multiple readers allowed)
        let lock = Self::acquire_lock(git_dir, /*exclusive=*/ false)?;

        let contents = fs::read_to_string(&config_path)?;
        let config: Config = serde_json::from_str(&contents)?;

        // Lock automatically released when dropped
        drop(lock);
        Ok(config)
    }

    /// Save config to the given git directory.
    /// Uses file locking, a synced temporary file, an atomic rename, and a
    /// directory sync on Unix so successful checkpoints survive a crash.
    pub fn save(&self, git_dir: &Path) -> Result<()> {
        match self.save_with_outcome(git_dir)? {
            ConfigSaveOutcome::Durable => Ok(()),
            ConfigSaveOutcome::ReplacedButDirectorySyncFailed(error) => {
                Err(GgError::DurabilityCheckpoint(format!(
                    "config.json was replaced, but its directory could not be synced: {error}"
                )))
            }
        }
    }

    pub(crate) fn save_with_outcome(&self, git_dir: &Path) -> Result<ConfigSaveOutcome> {
        self.save_with_parent_sync(git_dir, crate::durable::sync_dir)
    }

    fn save_with_parent_sync(
        &self,
        git_dir: &Path,
        mut sync_parent: impl FnMut(&Path) -> io::Result<()>,
    ) -> Result<ConfigSaveOutcome> {
        let config_path = Self::config_path(git_dir);

        // Ensure the gg directory exists, syncing the git directory after a
        // first creation so the new `gg/` entry survives a crash.
        if let Some(parent) = config_path.parent() {
            crate::durable::create_dir_all_durable(parent, &mut sync_parent)?;
        }

        // Acquire exclusive lock for writing
        let lock = Self::acquire_lock(git_dir, /*exclusive=*/ true)?;

        // Never overwrite a config a newer gg wrote: its fields would be lost.
        Self::ensure_schema_writable(&config_path, self.schema_version)?;

        // Write and sync the replacement before exposing it at config.json.
        let temp_path = config_path.with_extension("tmp");
        let contents = serde_json::to_string_pretty(self)?;
        {
            let mut temp = File::create(&temp_path)?;
            temp.write_all(contents.as_bytes())?;
            temp.sync_all()?;
        }

        // Atomic rename (overwrites existing file).
        fs::rename(&temp_path, &config_path)?;

        let outcome = if cfg!(unix) {
            match config_path.parent().map(&mut sync_parent).transpose() {
                Ok(Some(())) | Ok(None) => ConfigSaveOutcome::Durable,
                Err(error) => ConfigSaveOutcome::ReplacedButDirectorySyncFailed(error),
            }
        } else {
            ConfigSaveOutcome::Durable
        };

        // Lock automatically released when dropped
        drop(lock);
        Ok(outcome)
    }

    /// Refuse with [`GgError::NewerSchema`] when the repository's config was
    /// written by a newer gg. Mutating commands call this when they take the
    /// operation lock, so they stop before changing anything.
    pub fn ensure_writable(git_dir: &Path) -> Result<()> {
        Self::ensure_schema_writable(&Self::config_path(git_dir), 0)
    }

    fn ensure_schema_writable(config_path: &Path, in_memory: u32) -> Result<()> {
        let found = crate::durable::on_disk_schema_version(config_path)?
            .unwrap_or(0)
            .max(in_memory);
        if found > CONFIG_SCHEMA_VERSION {
            return Err(GgError::NewerSchema {
                file: config_path.display().to_string(),
                found,
                supported: CONFIG_SCHEMA_VERSION,
            });
        }
        Ok(())
    }

    /// Acquire a file lock on the config file
    /// Returns a File handle that holds the lock until dropped
    fn acquire_lock(git_dir: &Path, exclusive: bool) -> Result<File> {
        let lock_path = Self::config_path(git_dir).with_extension("lock");

        // Ensure the parent directory exists
        if let Some(parent) = lock_path.parent() {
            fs::create_dir_all(parent)?;
        }

        // Open or create lock file
        let lock_file = File::create(&lock_path)?;

        // Try to acquire lock with timeout to avoid indefinite hangs
        let timeout = Duration::from_secs(5);
        let start = std::time::Instant::now();

        loop {
            // Try to acquire lock (different methods have different return types on some platforms)
            let lock_result = if exclusive {
                lock_file.try_lock_exclusive()
            } else {
                lock_file.try_lock_shared().map_err(|e| {
                    // Convert shared lock error to io::Error
                    std::io::Error::new(std::io::ErrorKind::WouldBlock, e)
                })
            };

            match lock_result {
                Ok(()) => return Ok(lock_file),
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    // Lock is held by another process, retry
                    if start.elapsed() >= timeout {
                        return Err(GgError::Other(
                            "Timeout waiting for config file lock. \
                             Another gg process may be running. \
                             Try again in a moment."
                                .to_string(),
                        ));
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
                Err(e) => return Err(e.into()),
            }
        }
    }

    /// Get the config file path
    pub fn config_path(git_dir: &Path) -> PathBuf {
        git_dir.join("gg").join("config.json")
    }

    /// Get or create stack config
    pub fn get_or_create_stack(&mut self, stack_name: &str) -> &mut StackConfig {
        self.stacks.entry(stack_name.to_string()).or_default()
    }

    /// Get stack config (read-only)
    pub fn get_stack(&self, stack_name: &str) -> Option<&StackConfig> {
        self.stacks.get(stack_name)
    }

    /// Remove a stack from config, with its pending review creation intents,
    /// direct merge attempt and GitLab landing requests. Its other journal
    /// entries stay: callers keep a stack whose replaced reviews still owe a
    /// follow-up.
    pub fn remove_stack(&mut self, stack_name: &str) {
        self.stacks.remove(stack_name);
        self.pending_remote_changes.retain(|change| {
            !matches!(
                change.kind,
                ChangeKind::ReviewCreation
                    | ChangeKind::DirectMerge
                    | ChangeKind::GitLabLanding
                    | ChangeKind::GitLabTrainQueue
            ) || change.stack != stack_name
        });
    }

    /// Get the base branch for a stack, falling back to defaults
    pub fn get_base_for_stack(&self, stack_name: &str) -> Option<&str> {
        self.stacks
            .get(stack_name)
            .and_then(|s| s.base.as_deref())
            .or(self.defaults.base.as_deref())
    }

    /// Get the MR number for an entry ID in a stack
    pub fn get_mr_for_entry(&self, stack_name: &str, entry_id: &str) -> Option<u64> {
        self.stacks
            .get(stack_name)
            .and_then(|s| s.mrs.get(entry_id).copied())
    }

    /// Set the MR number for an entry ID in a stack
    pub fn set_mr_for_entry(&mut self, stack_name: &str, entry_id: &str, mr_number: u64) {
        let stack = self.get_or_create_stack(stack_name);
        stack.mrs.insert(entry_id.to_string(), mr_number);
    }

    /// Remove MR mapping for an entry ID
    pub fn remove_mr_for_entry(&mut self, stack_name: &str, entry_id: &str) {
        if let Some(stack) = self.stacks.get_mut(stack_name) {
            stack.mrs.remove(entry_id);
        }
    }

    /// Get a pending review-creation intent for an entry.
    #[cfg(test)]
    pub fn get_review_creation_intent(
        &self,
        stack_name: &str,
        entry_id: &str,
    ) -> Option<ReviewCreationIntent> {
        let id = crate::review_creation::creation_id(stack_name, entry_id);
        self.pending_remote_changes
            .iter()
            .find(|change| change.kind == ChangeKind::ReviewCreation && change.id == id)
            .and_then(|change| ReviewCreationIntent::try_from(change).ok())
    }

    /// The well-formed replaced-review follow-ups of `stack_name`, with their
    /// GG-IDs, sorted by GG-ID.
    pub fn replacement_followups_of(&self, stack_name: &str) -> Vec<(String, ReplacementFollowup)> {
        let mut followups = self
            .pending_remote_changes
            .iter()
            .filter(|change| {
                change.kind == ChangeKind::ReplacementFollowup && change.stack == stack_name
            })
            .filter_map(|change| {
                let followup = ReplacementFollowup::try_from(change).ok()?;
                Some((
                    crate::review_creation::entry_gg_id(change)?.to_string(),
                    followup,
                ))
            })
            .collect::<Vec<_>>();
        followups.sort_by(|(left, _), (right, _)| left.cmp(right));
        followups
    }

    /// The replaced reviews whose follow-up `stack_name` still owes, sorted
    /// as text, for the guards that keep a stack (and its landing) until
    /// `gg sync` finishes them. Every follow-up entry of the stack counts, a
    /// malformed one too (fail closed): it is named by its review number or,
    /// when it records none, by the key `gg reconcile` lists it under.
    pub fn unfinished_followup_reviews(&self, stack_name: &str) -> Vec<String> {
        let mut reviews = self
            .pending_remote_changes
            .iter()
            .filter(|change| {
                change.kind == ChangeKind::ReplacementFollowup && change.stack == stack_name
            })
            .map(|change| match ReplacementFollowup::try_from(change) {
                Ok(followup) => followup.old.number.to_string(),
                Err(_) => change.review.map_or_else(
                    || crate::review_creation::marker_key(change).to_string(),
                    |review| review.to_string(),
                ),
            })
            .collect::<Vec<_>>();
        reviews.sort();
        reviews
    }

    /// Get the replaced-review follow-up of an entry.
    #[cfg(test)]
    pub fn get_replacement_followup(
        &self,
        stack_name: &str,
        entry_id: &str,
    ) -> Option<ReplacementFollowup> {
        let id = crate::review_creation::followup_id(stack_name, entry_id);
        self.pending_remote_changes
            .iter()
            .find(|change| change.kind == ChangeKind::ReplacementFollowup && change.id == id)
            .and_then(|change| ReplacementFollowup::try_from(change).ok())
    }

    /// Replace the journal entry with `change`'s id, or append it.
    pub(crate) fn upsert_change(&mut self, change: RemoteChange) {
        match self
            .pending_remote_changes
            .iter_mut()
            .find(|existing| existing.id == change.id)
        {
            Some(existing) => *existing = change,
            None => self.pending_remote_changes.push(change),
        }
    }

    /// Drop the journal entry with `id`, if any. Returns whether one was
    /// journaled.
    pub(crate) fn remove_change(&mut self, id: &str) -> bool {
        let before = self.pending_remote_changes.len();
        self.pending_remote_changes.retain(|change| change.id != id);
        self.pending_remote_changes.len() != before
    }

    /// Persist a review-creation intent transactionally.
    ///
    /// Errors before atomic replacement leave memory unchanged. If replacement
    /// succeeds but directory sync fails, memory adopts the on-disk replacement
    /// and the method returns a durability-checkpoint error.
    #[cfg(test)]
    pub fn set_review_creation_intent(
        &mut self,
        git_dir: &Path,
        stack_name: &str,
        entry_id: &str,
        intent: ReviewCreationIntent,
    ) -> Result<()> {
        self.update_transactionally(git_dir, |config| {
            config.get_or_create_stack(stack_name);
            config.upsert_change(RemoteChange::from((stack_name, entry_id, &intent)));
        })
    }

    /// Remove one review-creation intent transactionally.
    ///
    /// Errors before atomic replacement leave memory unchanged. If replacement
    /// succeeds but directory sync fails, memory adopts the on-disk replacement
    /// and the method returns a durability-checkpoint error.
    #[cfg(test)]
    pub fn remove_review_creation_intent(
        &mut self,
        git_dir: &Path,
        stack_name: &str,
        entry_id: &str,
    ) -> Result<()> {
        self.update_transactionally(git_dir, |config| {
            config.remove_change(&crate::review_creation::creation_id(stack_name, entry_id));
        })
    }

    /// Install a recovered review mapping and consume its intent atomically.
    #[cfg(test)]
    pub fn install_review_mapping(
        &mut self,
        git_dir: &Path,
        stack_name: &str,
        entry_id: &str,
        mr_number: u64,
    ) -> Result<()> {
        self.update_transactionally(git_dir, |config| {
            let stack = config.get_or_create_stack(stack_name);
            stack.mrs.insert(entry_id.to_string(), mr_number);
            config.remove_change(&crate::review_creation::creation_id(stack_name, entry_id));
        })
    }

    /// Install a replacement review mapping and its follow-up in one durable
    /// transaction, so the replaced review is never unreachable.
    #[cfg(test)]
    pub(crate) fn install_replacement_mapping(
        &mut self,
        git_dir: &Path,
        stack_name: &str,
        entry_id: &str,
        followup: ReplacementFollowup,
    ) -> Result<()> {
        self.update_transactionally(git_dir, |config| {
            let stack = config.get_or_create_stack(stack_name);
            stack
                .mrs
                .insert(entry_id.to_string(), followup.replacement_number);
            config.remove_change(&crate::review_creation::creation_id(stack_name, entry_id));
            config.upsert_change(RemoteChange::from((stack_name, entry_id, &followup)));
        })
    }

    /// The direct merge attempt journaled for `stack_name`, if any (a stack
    /// holds at most one). A malformed entry reads as none.
    pub fn direct_merge_attempt(&self, stack_name: &str) -> Option<DirectMergeAttempt> {
        self.pending_remote_changes
            .iter()
            .find(|change| change.kind == ChangeKind::DirectMerge && change.stack == stack_name)
            .and_then(|change| DirectMergeAttempt::try_from(change).ok())
    }

    /// Journal `attempt` as `stack_name`'s direct merge attempt, replacing
    /// the one it held, in memory; the caller saves. Land journals its
    /// attempts through the executor; tests seed them with this.
    #[cfg(test)]
    pub(crate) fn set_direct_merge_entry(
        &mut self,
        stack_name: &str,
        attempt: &DirectMergeAttempt,
    ) {
        self.get_or_create_stack(stack_name);
        self.remove_direct_merge_entry(stack_name);
        self.pending_remote_changes
            .push(RemoteChange::from((stack_name, attempt)));
    }

    /// Drop `stack_name`'s direct merge attempt from the journal, in memory;
    /// the caller saves. Returns whether one was journaled.
    pub(crate) fn remove_direct_merge_entry(&mut self, stack_name: &str) -> bool {
        let before = self.pending_remote_changes.len();
        self.pending_remote_changes
            .retain(|change| change.kind != ChangeKind::DirectMerge || change.stack != stack_name);
        self.pending_remote_changes.len() != before
    }

    /// The journaled entry of `kind` for `stack_name`, malformed or not (a
    /// stack holds at most one of each GitLab kind).
    pub(crate) fn gitlab_entry(&self, kind: ChangeKind, stack_name: &str) -> Option<&RemoteChange> {
        self.pending_remote_changes
            .iter()
            .find(|change| change.kind == kind && change.stack == stack_name)
    }

    /// The GitLab landing request (squash update, pipeline creation or
    /// auto-merge queue) journaled for `stack_name`, if any. A malformed
    /// entry reads as none.
    pub fn gitlab_landing_attempt(&self, stack_name: &str) -> Option<GitLabLandingAttempt> {
        self.gitlab_entry(ChangeKind::GitLabLanding, stack_name)
            .and_then(|change| GitLabLandingAttempt::try_from(change).ok())
    }

    /// The GitLab merge-train queue or requeue request journaled for
    /// `stack_name`, if any. A malformed entry reads as none.
    pub fn gitlab_merge_train_queue_attempt(
        &self,
        stack_name: &str,
    ) -> Option<GitLabLandingAttempt> {
        self.gitlab_entry(ChangeKind::GitLabTrainQueue, stack_name)
            .and_then(|change| GitLabLandingAttempt::try_from(change).ok())
    }

    /// Journal `attempt` as `stack_name`'s GitLab landing request, replacing
    /// the one it held, in memory; the caller saves. Land journals these
    /// requests through the executor (`GitLabQueueKind::change`,
    /// `GitLabHandoffKind::change`); tests seed them here.
    #[cfg(test)]
    pub(crate) fn set_gitlab_landing_entry(
        &mut self,
        stack_name: &str,
        attempt: &GitLabLandingAttempt,
    ) {
        self.set_gitlab_entry(ChangeKind::GitLabLanding, stack_name, attempt);
    }

    /// Journal `attempt` as `stack_name`'s merge-train queue or requeue
    /// request, replacing the one it held, in memory; the caller saves.
    /// Land journals these requests through the executor
    /// (`GitLabQueueKind::change`); tests seed them here.
    #[cfg(test)]
    pub(crate) fn set_gitlab_train_queue_entry(
        &mut self,
        stack_name: &str,
        attempt: &GitLabLandingAttempt,
    ) {
        self.set_gitlab_entry(ChangeKind::GitLabTrainQueue, stack_name, attempt);
    }

    /// Drop `stack_name`'s GitLab landing request from the journal, in
    /// memory; the caller saves. Returns whether one was journaled.
    pub(crate) fn remove_gitlab_landing_entry(&mut self, stack_name: &str) -> bool {
        self.remove_gitlab_entry(ChangeKind::GitLabLanding, stack_name)
    }

    /// Drop `stack_name`'s merge-train queue or requeue request from the
    /// journal, in memory; the caller saves. Returns whether one was
    /// journaled.
    pub(crate) fn remove_gitlab_train_queue_entry(&mut self, stack_name: &str) -> bool {
        self.remove_gitlab_entry(ChangeKind::GitLabTrainQueue, stack_name)
    }

    #[cfg(test)]
    fn set_gitlab_entry(
        &mut self,
        kind: ChangeKind,
        stack_name: &str,
        attempt: &GitLabLandingAttempt,
    ) {
        self.get_or_create_stack(stack_name);
        self.remove_gitlab_entry(kind, stack_name);
        self.pending_remote_changes
            .push(RemoteChange::from((kind, stack_name, attempt)));
    }

    fn remove_gitlab_entry(&mut self, kind: ChangeKind, stack_name: &str) -> bool {
        let before = self.pending_remote_changes.len();
        self.pending_remote_changes
            .retain(|change| change.kind != kind || change.stack != stack_name);
        self.pending_remote_changes.len() != before
    }

    /// Apply one durable change to the maintenance progress of a merged entry
    /// and to its stack's `land_rebase_origins`, in one save.
    pub(crate) fn update_land_maintenance_and_origins(
        &mut self,
        git_dir: &Path,
        stack_name: &str,
        merged_entry: &str,
        merged_mr: u64,
        update: impl FnOnce(&mut LandMaintenanceProgress, &mut HashMap<String, LandRebaseOrigin>),
    ) -> Result<()> {
        self.update_transactionally(git_dir, |config| {
            let stack = config.get_or_create_stack(stack_name);
            let progress = stack
                .land_maintenance
                .entry(merged_entry.to_string())
                .or_insert_with(|| LandMaintenanceProgress {
                    merged_mr,
                    retargets: HashMap::new(),
                    pushes: HashMap::new(),
                    local_rebases: HashMap::new(),
                    caller_checkout: None,
                });
            update(progress, &mut stack.land_rebase_origins);
        })
    }

    /// Drop the checkout Land saved for one merged entry's local rebases,
    /// leaving the rest of its progress as it is.
    pub(crate) fn clear_land_caller_checkout(
        &mut self,
        git_dir: &Path,
        stack_name: &str,
        merged_entry: &str,
    ) -> Result<()> {
        self.update_transactionally(git_dir, |config| {
            if let Some(progress) = config
                .stacks
                .get_mut(stack_name)
                .and_then(|stack| stack.land_maintenance.get_mut(merged_entry))
            {
                progress.caller_checkout = None;
            }
        })
    }

    #[cfg(test)]
    pub(crate) fn clear_replacement_followup(
        &mut self,
        git_dir: &Path,
        stack_name: &str,
        entry_id: &str,
    ) -> Result<()> {
        self.update_transactionally(git_dir, |config| {
            config.remove_change(&crate::review_creation::followup_id(stack_name, entry_id));
        })
    }

    /// Apply `update` to a copy and save it. Errors before atomic
    /// replacement leave memory unchanged. If replacement succeeds but
    /// directory sync fails, memory adopts the on-disk replacement and this
    /// returns a durability-checkpoint error.
    pub(crate) fn update_transactionally(
        &mut self,
        git_dir: &Path,
        update: impl FnOnce(&mut Config),
    ) -> Result<()> {
        self.update_transactionally_with_parent_sync(git_dir, update, crate::durable::sync_dir)
    }

    fn update_transactionally_with_parent_sync(
        &mut self,
        git_dir: &Path,
        update: impl FnOnce(&mut Config),
        sync_parent: impl FnMut(&Path) -> io::Result<()>,
    ) -> Result<()> {
        let mut prospective = self.clone();
        update(&mut prospective);
        match prospective.save_with_parent_sync(git_dir, sync_parent)? {
            ConfigSaveOutcome::Durable => {
                *self = prospective;
                Ok(())
            }
            ConfigSaveOutcome::ReplacedButDirectorySyncFailed(error) => {
                *self = prospective;
                Err(GgError::DurabilityCheckpoint(format!(
                    "config.json was replaced, but its directory could not be synced: {error}"
                )))
            }
        }
    }

    /// Get all stacks
    pub fn list_stacks(&self) -> Vec<&str> {
        self.stacks.keys().map(|s| s.as_str()).collect()
    }

    /// Deprecated compatibility flag: always true at runtime.
    pub fn get_auto_add_gg_ids(&self) -> bool {
        true
    }

    /// Get the land wait timeout in minutes (default: 30)
    pub fn get_land_wait_timeout_minutes(&self) -> u64 {
        self.defaults.land_wait_timeout_minutes.unwrap_or(30)
    }

    /// Get whether to auto-clean after landing all PRs/MRs (default: false)
    pub fn get_land_auto_clean(&self) -> bool {
        self.defaults.land_auto_clean
    }

    /// Get whether to use admin privileges when landing (default: false)
    pub fn get_land_admin(&self) -> bool {
        self.defaults.land_admin
    }

    /// Get whether GitLab auto-merge-on-land is enabled by default (default: false)
    pub fn get_gitlab_auto_merge_on_land(&self) -> bool {
        self.defaults.gitlab.auto_merge_on_land
    }

    /// Get the GitHub Stacked PR integration behavior (default: auto).
    pub fn get_github_stacks_integration(&self) -> GithubStacksIntegration {
        self.defaults.github.stacks_integration
    }

    /// Get whether to auto-lint before sync (default: false)
    pub fn get_sync_auto_lint(&self) -> bool {
        self.defaults.sync_auto_lint
    }

    /// Get whether to auto-rebase before sync when behind (default: false)
    pub fn get_sync_auto_rebase(&self) -> bool {
        self.defaults.sync_auto_rebase
    }

    /// Get behind threshold for sync checks (default: 1)
    pub fn get_sync_behind_threshold(&self) -> usize {
        self.defaults.sync_behind_threshold
    }

    /// Get the default action for `gg amend` when unstaged changes are present.
    pub fn get_unstaged_action(&self) -> UnstagedAction {
        self.defaults.unstaged_action
    }

    /// Get whether to create PRs/MRs as drafts by default (default: false)
    pub fn get_sync_draft(&self) -> bool {
        self.defaults.sync_draft
    }

    /// Get whether to update PR/MR descriptions on re-sync (default: true)
    pub fn get_sync_update_descriptions(&self) -> bool {
        self.defaults.sync_update_descriptions
    }

    /// Get whether to update PR/MR titles on re-sync (default: false)
    pub fn get_sync_update_title(&self) -> bool {
        self.defaults.sync_update_title
    }

    /// Whether to post and maintain stack-navigation comments on PRs/MRs.
    pub fn get_stack_nav_comments(&self) -> bool {
        self.defaults.stack_nav_comments
    }

    // ============ Global config loading ============

    /// Get the global config directory path (~/.config/gg)
    /// Uses home directory to ensure consistent cross-platform behavior
    pub fn global_config_dir() -> Option<PathBuf> {
        dirs::home_dir().map(|h| h.join(".config").join("gg"))
    }

    /// Get the global config file path (~/.config/gg/config.json)
    pub fn global_config_path() -> Option<PathBuf> {
        Self::global_config_dir().map(|d| d.join("config.json"))
    }

    /// Load global config from ~/.config/gg/config.json
    /// Returns None if the file doesn't exist
    pub fn load_global() -> Result<Option<Config>> {
        let Some(path) = Self::global_config_path() else {
            return Ok(None);
        };
        if !path.exists() {
            return Ok(None);
        }
        Self::load_global_from(&path).map(Some)
    }

    /// Parse a global config file, dropping the repository-local state it
    /// must never carry.
    fn load_global_from(path: &Path) -> Result<Config> {
        let contents = fs::read_to_string(path)?;
        let mut config: Config = serde_json::from_str(&contents)?;
        // The journal of in-flight remote changes (remote deletion authority
        // included) is repository-local and must never be inherited from a
        // global config file.
        config.pending_remote_changes.clear();
        Ok(config)
    }

    /// Load config with global defaults applied first, then repo-local on top.
    /// Resolution: hardcoded defaults → global config → repo-local config
    pub fn load_with_global(git_dir: &Path) -> Result<Self> {
        // Start with global (or default if no global exists)
        let mut config: Config = Self::load_global()?.unwrap_or_default();

        let local_path = Self::config_path(git_dir);
        if local_path.exists() {
            let lock = Self::acquire_lock(git_dir, /*exclusive=*/ false)?;
            let contents = fs::read_to_string(&local_path)?;
            let local: Config = serde_json::from_str(&contents)?;
            drop(lock);

            // Local overrides global. Preserve new nested defaults when an
            // older repo-local config does not contain the nested object yet.
            config.merge_local_with_github_presence(
                local,
                local_config_has_github_defaults(&contents),
            );
        }

        Ok(config)
    }

    /// Merge a local config on top of self (global).
    /// Local stacks always replace. Local defaults override global defaults.
    /// worktree_base_path from local overrides global if set.
    #[cfg(test)]
    fn merge_local(&mut self, local: Config) {
        self.merge_local_with_github_presence(local, true);
    }

    fn merge_local_with_github_presence(&mut self, local: Config, local_has_github: bool) {
        let inherited_github = self.defaults.github.clone();

        // Stacks, pending remote mutations and the schema are always local.
        self.schema_version = local.schema_version;
        self.stacks = local.stacks;
        self.pending_remote_changes = local.pending_remote_changes;

        // worktree_base_path: local wins if present
        if local.worktree_base_path.is_some() {
            self.worktree_base_path = local.worktree_base_path;
        }

        // Defaults: local wins entirely for established serialized configs.
        self.defaults = local.defaults;
        if !local_has_github {
            self.defaults.github = inherited_github;
        }
    }

    /// Render the target worktree path for a stack.
    ///
    /// Default template: ../{repo}.{stack}
    pub fn render_worktree_path(&self, repo_root: &Path, stack_name: &str) -> PathBuf {
        let repo_name = repo_root
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("repo");

        let template = self
            .worktree_base_path
            .as_deref()
            .unwrap_or("../{repo}.{stack}");

        let rendered = template
            .replace("{repo}", repo_name)
            .replace("{stack}", stack_name);

        let path = PathBuf::from(rendered);
        if path.is_absolute() {
            path
        } else {
            repo_root.join(path)
        }
    }

    /// The queued remote branch deletions, in journal order.
    pub fn remote_deletions(&self) -> Vec<PendingRemoteBranchDeletion> {
        self.pending_remote_changes
            .iter()
            .filter_map(as_deletion)
            .collect()
    }

    /// The queued deletion of `remote`/`branch`, if any.
    pub fn remote_deletion(
        &self,
        remote: &str,
        branch: &str,
    ) -> Option<PendingRemoteBranchDeletion> {
        self.pending_remote_changes
            .iter()
            .find(|change| is_deletion_of(change, remote, branch))
            .and_then(as_deletion)
    }

    /// Remove the queued deletion of `remote`/`branch`. Returns whether one
    /// was queued.
    pub fn remove_remote_deletion(&mut self, remote: &str, branch: &str) -> bool {
        let before = self.pending_remote_changes.len();
        self.pending_remote_changes
            .retain(|change| !is_deletion_of(change, remote, branch));
        self.pending_remote_changes.len() != before
    }

    /// Keep only the queued deletions `keep` accepts; other journal entries
    /// are untouched.
    pub fn retain_remote_deletions(
        &mut self,
        mut keep: impl FnMut(&PendingRemoteBranchDeletion) -> bool,
    ) {
        self.pending_remote_changes
            .retain(|change| as_deletion(change).is_none_or(|deletion| keep(&deletion)));
    }

    /// Set the state of the queued deletion of `remote`/`branch`, if any.
    pub fn set_remote_deletion_state(
        &mut self,
        remote: &str,
        branch: &str,
        state: RemoteBranchDeletionState,
    ) {
        for change in &mut self.pending_remote_changes {
            if is_deletion_of(change, remote, branch) {
                change.state = match state {
                    RemoteBranchDeletionState::Pending => ChangeState::Planned,
                    RemoteBranchDeletionState::Deleting => ChangeState::Attempted,
                };
            }
        }
    }

    /// Why the `remote_deletion` entry for `branch` cannot be read, when
    /// that entry is malformed (see [`as_deletion`]). `None` when the entry
    /// is well formed or there is none.
    pub(crate) fn malformed_remote_deletion(&self, branch: &str) -> Option<String> {
        self.pending_remote_changes
            .iter()
            .filter(|change| change.kind == ChangeKind::RemoteDeletion && change.id == branch)
            .find_map(|change| PendingRemoteBranchDeletion::try_from(change).err())
            .map(|error| error.to_string())
    }

    /// Append `intent` to the journal. The caller has made sure no deletion
    /// of the same remote branch is queued.
    pub(crate) fn push_remote_deletion(&mut self, intent: &PendingRemoteBranchDeletion) {
        self.pending_remote_changes.push(RemoteChange::from(intent));
    }

    /// Add or replace version-bound deletion authority for the same remote ref.
    pub fn queue_remote_branch_deletions(
        &mut self,
        intents: impl IntoIterator<Item = PendingRemoteBranchDeletion>,
    ) {
        for intent in intents {
            let keeps_existing = self.malformed_remote_deletion(&intent.branch).is_some()
                || self
                    .remote_deletion(&intent.remote, &intent.branch)
                    .is_some_and(|existing| {
                        existing.state == RemoteBranchDeletionState::Deleting || existing.is_land()
                    });
            if keeps_existing {
                continue;
            }
            self.remove_remote_deletion(&intent.remote, &intent.branch);
            self.push_remote_deletion(&intent);
        }
    }

    /// Queue a land intent for its branch. It replaces a same-branch `Pending`
    /// entry (a drop intent, or an older land intent) but never a `Deleting`
    /// one, whose earlier attempt is still unresolved.
    pub fn queue_land_branch_deletion(&mut self, intent: PendingRemoteBranchDeletion) {
        debug_assert!(intent.is_land(), "land intents carry landed_review");
        if self.malformed_remote_deletion(&intent.branch).is_some()
            || self
                .remote_deletion(&intent.remote, &intent.branch)
                .is_some_and(|existing| existing.state == RemoteBranchDeletionState::Deleting)
        {
            return;
        }
        let mut intent = intent;
        // A re-queue at the same merged head keeps the stack commit land
        // recorded (for example `gg clean` re-queueing a skipped deletion).
        if intent.landed_entry_oid.is_none() {
            intent.landed_entry_oid = self
                .remote_deletion(&intent.remote, &intent.branch)
                .filter(|existing| {
                    existing.is_land() && existing.expected_oid == intent.expected_oid
                })
                .and_then(|existing| existing.landed_entry_oid);
        }
        self.remove_remote_deletion(&intent.remote, &intent.branch);
        self.push_remote_deletion(&intent);
    }
}

pub(crate) fn local_config_has_github_defaults(contents: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(contents)
        .ok()
        .and_then(|value| {
            value
                .get("defaults")
                .and_then(|defaults| defaults.get("github"))
                .map(|_| ())
        })
        .is_some()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::durable::test_support::SyncRecorder;
    use tempfile::TempDir;

    fn write_local_config(dir: &TempDir, contents: &str) {
        let path = Config::config_path(dir.path());
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, contents).unwrap();
    }

    fn on_disk_schema_version(dir: &TempDir) -> serde_json::Value {
        let contents = fs::read_to_string(Config::config_path(dir.path())).unwrap();
        serde_json::from_str::<serde_json::Value>(&contents).unwrap()["schema_version"].clone()
    }

    #[test]
    fn save_refuses_newer_config_schema() {
        let dir = TempDir::new().unwrap();
        let newer = CONFIG_SCHEMA_VERSION + 1;
        write_local_config(
            &dir,
            &format!(r#"{{"schema_version":{newer},"defaults":{{"base":"main"}}}}"#),
        );

        // A config loaded before the newer binary wrote it must not overwrite it.
        let error = Config::default().save(dir.path()).unwrap_err();
        match &error {
            GgError::NewerSchema {
                file,
                found,
                supported,
            } => {
                assert!(file.ends_with("config.json"), "{file}");
                assert_eq!(*found, newer);
                assert_eq!(*supported, CONFIG_SCHEMA_VERSION);
            }
            other => panic!("expected NewerSchema, got {other:?}"),
        }
        assert_eq!(
            error.to_string(),
            format!(
                "{} was written by a newer gg (schema {newer}, this gg supports {CONFIG_SCHEMA_VERSION}). Upgrade gg to modify this repository.",
                Config::config_path(dir.path()).display()
            )
        );
        assert_eq!(on_disk_schema_version(&dir), newer);
    }

    #[test]
    fn load_accepts_newer_config_schema() {
        let dir = TempDir::new().unwrap();
        let newer = CONFIG_SCHEMA_VERSION + 1;
        write_local_config(
            &dir,
            &format!(
                r#"{{"schema_version":{newer},"defaults":{{"base":"trunk"}},"future_field":true}}"#
            ),
        );

        let config = Config::load(dir.path()).unwrap();
        assert_eq!(config.schema_version, newer);
        assert!(matches!(
            Config::ensure_writable(dir.path()),
            Err(GgError::NewerSchema { .. })
        ));
        assert_eq!(config.defaults.base.as_deref(), Some("trunk"));
        let merged = Config::load_with_global(dir.path()).unwrap();
        assert_eq!(merged.schema_version, newer);
        // Saving the loaded copy is refused too: it would drop the newer fields.
        assert!(matches!(
            config.save(dir.path()),
            Err(GgError::NewerSchema { .. })
        ));
    }

    #[test]
    fn missing_schema_version_is_one_and_upgrades_on_save() {
        let dir = TempDir::new().unwrap();
        write_local_config(&dir, r#"{"defaults":{"base":"main"}}"#);

        let config = Config::load(dir.path()).unwrap();
        assert_eq!(config.schema_version, 1);
        config.save(dir.path()).unwrap();

        assert_eq!(
            on_disk_schema_version(&dir),
            JOURNAL_FREE_CONFIG_SCHEMA_VERSION
        );
        assert_eq!(
            Config::load(dir.path()).unwrap().schema_version,
            JOURNAL_FREE_CONFIG_SCHEMA_VERSION
        );
        // A brand-new config is written at the current version as well.
        let fresh = TempDir::new().unwrap();
        Config::default().save(fresh.path()).unwrap();
        assert_eq!(
            on_disk_schema_version(&fresh),
            JOURNAL_FREE_CONFIG_SCHEMA_VERSION
        );
    }

    fn sample_change() -> RemoteChange {
        RemoteChange {
            id: "land:retarget:7".to_string(),
            kind: crate::journal::ChangeKind::LandMaintenance,
            stack: "feature".to_string(),
            review: Some(7),
            target: serde_json::json!({"base": "main"}),
            expected: serde_json::json!({"head": "abc123"}),
            state: crate::journal::ChangeState::Attempted,
            source_operation_id: "op_1".to_string(),
            owed: true,
        }
    }

    #[test]
    fn empty_journal_saves_schema_2() {
        let dir = TempDir::new().unwrap();
        let mut config = Config::default();
        config.pending_remote_changes.push(sample_change());
        config.pending_remote_changes.clear();
        config.save(dir.path()).unwrap();
        assert_eq!(on_disk_schema_version(&dir), serde_json::json!(2));
        let contents = fs::read_to_string(Config::config_path(dir.path())).unwrap();
        assert!(!contents.contains("pending_remote_changes"));
    }

    #[test]
    fn non_empty_journal_saves_schema_3() {
        let dir = TempDir::new().unwrap();
        let mut config = Config::default();
        config.pending_remote_changes.push(sample_change());
        config.save(dir.path()).unwrap();
        assert_eq!(
            on_disk_schema_version(&dir),
            serde_json::json!(JOURNAL_SCHEMA_VERSION)
        );
        let loaded = Config::load(dir.path()).unwrap();
        assert_eq!(loaded.pending_remote_changes, vec![sample_change()]);
    }

    #[test]
    fn schema_3_config_is_writable() {
        let dir = TempDir::new().unwrap();
        write_local_config(
            &dir,
            r#"{"schema_version":3,"defaults":{"base":"main"},"pending_remote_changes":[{"id":"x","kind":"remote_deletion","stack":"","review":null,"target":{},"expected":{},"state":"planned","source_operation_id":"","owed":false}]}"#,
        );
        let config = Config::load(dir.path()).unwrap();
        assert_eq!(config.schema_version, JOURNAL_SCHEMA_VERSION);
        assert_eq!(config.pending_remote_changes.len(), 1);
        Config::ensure_writable(dir.path()).unwrap();
        config.save(dir.path()).unwrap();
        assert_eq!(
            on_disk_schema_version(&dir),
            serde_json::json!(JOURNAL_SCHEMA_VERSION)
        );
    }

    #[test]
    fn v0_10_12_fixture_moves_its_deletion_into_the_journal() {
        let original = include_str!(
            "../../gg-cli/tests/differential/fixtures/v0.10.12/config-with-land-intent/gg/config.json"
        );
        let dir = TempDir::new().unwrap();
        write_local_config(&dir, original);
        let config = Config::load(dir.path()).unwrap();
        let mut expected: serde_json::Value = serde_json::from_str(original).unwrap();
        let legacy: Vec<PendingRemoteBranchDeletion> =
            serde_json::from_value(expected["pending_remote_branch_deletions"].clone()).unwrap();
        assert_eq!(config.remote_deletions(), legacy);
        config.save(dir.path()).unwrap();
        let saved: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(Config::config_path(dir.path())).unwrap())
                .unwrap();
        // Saving moves the land intent into the journal, at schema 3, and
        // changes nothing else.
        let object = expected.as_object_mut().unwrap();
        object.remove("pending_remote_branch_deletions");
        assert!(object.get("schema_version").is_none());
        object.insert("schema_version".into(), serde_json::json!(3));
        object.insert(
            "pending_remote_changes".into(),
            serde_json::to_value(legacy.iter().map(RemoteChange::from).collect::<Vec<_>>())
                .unwrap(),
        );
        assert_eq!(saved, expected);
    }

    #[test]
    fn worktree_base_path_survives_save_and_is_omitted_when_unset() {
        let dir = TempDir::new().unwrap();
        let config = Config {
            worktree_base_path: Some("/tmp/{repo}-{stack}".to_string()),
            ..Config::default()
        };
        config.save(dir.path()).unwrap();
        let loaded = Config::load(dir.path()).unwrap();
        assert_eq!(
            loaded.worktree_base_path.as_deref(),
            Some("/tmp/{repo}-{stack}")
        );

        let unset = TempDir::new().unwrap();
        Config::default().save(unset.path()).unwrap();
        let contents = fs::read_to_string(Config::config_path(unset.path())).unwrap();
        assert!(!contents.contains("worktree_base_path"), "{contents}");
    }

    #[test]
    fn remote_change_serde_round_trip() {
        let change = sample_change();
        let value = serde_json::to_value(&change).unwrap();
        assert_eq!(value["kind"], "land_maintenance");
        assert_eq!(value["state"], "attempted");
        let back: RemoteChange = serde_json::from_value(value).unwrap();
        assert_eq!(back, change);
    }

    #[test]
    fn queue_remote_branch_deletions_preserves_existing_uncertain_attempt() {
        let mut config = Config::default();
        let uncertain = PendingRemoteBranchDeletion {
            remote: "origin".to_string(),
            branch: "user/stack--c-1111111".to_string(),
            expected_oid: "1111111111111111111111111111111111111111".to_string(),
            source_operation_id: "uncertain-clean".to_string(),
            gitlab_land_authorization: None,
            landed_review: None,
            landed_entry_oid: None,
            state: RemoteBranchDeletionState::Deleting,
        };
        config.push_remote_deletion(&uncertain.clone());

        config.queue_remote_branch_deletions([PendingRemoteBranchDeletion {
            remote: uncertain.remote.clone(),
            branch: uncertain.branch.clone(),
            expected_oid: uncertain.expected_oid.clone(),
            source_operation_id: "later-drop".to_string(),
            gitlab_land_authorization: None,
            landed_review: None,
            landed_entry_oid: None,
            state: RemoteBranchDeletionState::Pending,
        }]);

        assert_eq!(config.remote_deletions(), vec![uncertain]);
    }

    fn land_test_intent(
        oid: &str,
        landed_review: Option<u64>,
        state: RemoteBranchDeletionState,
    ) -> PendingRemoteBranchDeletion {
        PendingRemoteBranchDeletion {
            remote: "origin".to_string(),
            branch: "u/s--c-1111111".to_string(),
            expected_oid: oid.to_string(),
            source_operation_id: "op".to_string(),
            gitlab_land_authorization: None,
            landed_review,
            landed_entry_oid: None,
            state,
        }
    }

    const OID_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const OID_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    #[test]
    fn land_intent_round_trips_through_save() {
        let dir = TempDir::new().unwrap();
        let mut config = Config::default();
        let land = land_test_intent(OID_A, Some(42), RemoteBranchDeletionState::Pending);
        config.queue_land_branch_deletion(land.clone());
        config.save(dir.path()).unwrap();

        let reloaded = Config::load(dir.path()).unwrap();
        assert_eq!(reloaded.remote_deletions(), vec![land]);
        assert_eq!(reloaded.remote_deletions()[0].landed_review, Some(42));
        assert!(reloaded.remote_deletions()[0].is_land());
    }

    #[test]
    fn drop_queue_does_not_replace_land_intent() {
        let mut config = Config::default();
        config.queue_land_branch_deletion(land_test_intent(
            OID_A,
            Some(42),
            RemoteBranchDeletionState::Pending,
        ));
        config.queue_remote_branch_deletions([land_test_intent(
            OID_B,
            None,
            RemoteBranchDeletionState::Pending,
        )]);

        assert_eq!(config.remote_deletions().len(), 1);
        let stored = &config.remote_deletions()[0];
        assert_eq!(stored.landed_review, Some(42));
        assert_eq!(stored.expected_oid, OID_A);
    }

    #[test]
    fn land_queue_replaces_pending_drop_intent_but_not_deleting() {
        let mut config = Config::default();
        config.queue_remote_branch_deletions([land_test_intent(
            OID_A,
            None,
            RemoteBranchDeletionState::Pending,
        )]);
        let land = land_test_intent(OID_B, Some(7), RemoteBranchDeletionState::Pending);
        config.queue_land_branch_deletion(land.clone());
        assert_eq!(config.remote_deletions(), vec![land.clone()]);

        // An older land intent for the same branch is replaced while pending.
        let newer = land_test_intent(OID_A, Some(8), RemoteBranchDeletionState::Pending);
        config.queue_land_branch_deletion(newer.clone());
        assert_eq!(config.remote_deletions(), vec![newer]);

        // A Deleting entry, drop or land, is never replaced.
        for existing in [
            land_test_intent(OID_A, None, RemoteBranchDeletionState::Deleting),
            land_test_intent(OID_A, Some(9), RemoteBranchDeletionState::Deleting),
        ] {
            let mut config = Config::default();
            config.push_remote_deletion(&existing.clone());
            config.queue_land_branch_deletion(land.clone());
            assert_eq!(config.remote_deletions(), vec![existing]);
        }
    }

    #[test]
    fn config_without_landed_review_loads_as_drop_intent() {
        let dir = TempDir::new().unwrap();
        write_local_config(
            &dir,
            r#"{
  "pending_remote_branch_deletions": [
    {"remote": "origin", "branch": "u/s--c-1111111",
     "expected_oid": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
     "source_operation_id": "op", "state": "pending"}
  ]
}"#,
        );
        let config = Config::load(dir.path()).unwrap();
        let intent = &config.remote_deletions()[0];
        assert_eq!(intent.landed_review, None);
        assert!(!intent.is_land());
    }

    #[test]
    fn post_rename_sync_failure_keeps_memory_aligned_with_replaced_config() {
        let temp_dir = TempDir::new().unwrap();
        let git_dir = temp_dir.path();

        let mut config = Config::default();
        config.defaults.base = Some("old-base".to_string());
        config.save(git_dir).unwrap();

        let result = config.update_transactionally_with_parent_sync(
            git_dir,
            |prospective| prospective.defaults.base = Some("new-base".to_string()),
            |_| Err(std::io::Error::other("forced directory sync failure")),
        );

        assert!(matches!(result, Err(GgError::DurabilityCheckpoint(_))));
        assert_eq!(config.defaults.base.as_deref(), Some("new-base"));
        assert_eq!(
            Config::load(git_dir).unwrap().defaults.base.as_deref(),
            Some("new-base")
        );
    }

    #[test]
    fn first_save_syncs_git_dir_after_creating_gg_dir() {
        let temp_dir = TempDir::new().unwrap();
        let git_dir = temp_dir.path();
        let gg_dir = git_dir.join("gg");
        let recorder = SyncRecorder::default();

        let outcome = Config::default()
            .save_with_parent_sync(git_dir, |p| recorder.sync(p))
            .unwrap();

        assert!(matches!(outcome, ConfigSaveOutcome::Durable));
        assert_eq!(recorder.synced(), vec![git_dir.to_path_buf(), gg_dir]);
    }

    #[test]
    fn first_save_fails_before_replacement_when_gg_dir_creation_cannot_sync() {
        let temp_dir = TempDir::new().unwrap();
        let git_dir = temp_dir.path();
        let failing = SyncRecorder::failing_on(&[git_dir]);

        let mut config = Config::default();
        let result = config.update_transactionally_with_parent_sync(
            git_dir,
            |prospective| prospective.defaults.base = Some("new-base".to_string()),
            |p| failing.sync(p),
        );

        assert!(matches!(result, Err(GgError::Io(_))));
        assert!(config.defaults.base.is_none());
        assert!(!git_dir.join("gg").exists());
        assert!(!Config::config_path(git_dir).exists());
    }

    #[test]
    fn test_config_roundtrip() {
        let temp_dir = TempDir::new().unwrap();
        let git_dir = temp_dir.path();

        let mut config = Config::default();
        config.defaults.base = Some("main".to_string());
        config.defaults.branch_username = Some("nacho".to_string());
        config.defaults.lint = vec!["cargo fmt".to_string(), "cargo clippy".to_string()];

        let stack = config.get_or_create_stack("my-feature");
        stack.mrs.insert("c-abc123".to_string(), 1234);

        config.save(git_dir).unwrap();

        let loaded = Config::load(git_dir).unwrap();
        assert_eq!(loaded.defaults.base, Some("main".to_string()));
        assert_eq!(loaded.defaults.branch_username, Some("nacho".to_string()));
        assert_eq!(
            loaded.get_mr_for_entry("my-feature", "c-abc123"),
            Some(1234)
        );
    }

    #[test]
    fn recovery_schema_loads_old_config_and_roundtrips_new_provenance() {
        let temp_dir = TempDir::new().unwrap();
        let git_dir = temp_dir.path();
        let config_path = Config::config_path(git_dir);
        fs::create_dir_all(config_path.parent().unwrap()).unwrap();
        fs::write(
            &config_path,
            r#"{
  "stacks": {
    "feature": {
      "mrs": {"c-1111111": 41},
      "worktree_path": "/tmp/feature"
    }
  },
  "pending_remote_branch_deletions": [
    {
      "remote": "origin",
      "branch": "user/feature--c-old0001",
      "expected_oid": "1111111111111111111111111111111111111111",
      "source_operation_id": "op_old_deletion",
      "state": "pending"
    }
  ]
}"#,
        )
        .unwrap();

        let mut config = Config::load(git_dir).unwrap();
        let old_stack = &config.stacks["feature"];
        assert!(config.gitlab_landing_attempt("feature").is_none());
        assert!(old_stack.land_maintenance.is_empty());
        assert!(config.remote_deletions()[0]
            .gitlab_land_authorization
            .is_none());

        let landing_attempt = GitLabLandingAttempt {
            mr_number: 41,
            action: "direct_merge".to_string(),
            operation_id: "op_landing".to_string(),
            state: GitLabLandingAttemptState::Attempted,
            target_project_id: None,
            source_project_id: None,
            source_branch: None,
            source_oid: None,
            target_branch: None,
            pipeline_id: None,
        };
        let local_rebase = LandLocalRebase {
            state: LandMaintenanceMutationState::Completed,
            operation_id: "op_local_rebase".to_string(),
            ownership: LandLocalRebaseOwnership::WorktreeGitDir {
                git_dir: "/repo/.git/worktrees/feature".to_string(),
            },
            branch: "user/feature--c-2222222".to_string(),
            previous_oid: "4444444444444444444444444444444444444444".to_string(),
            rebased_oid: Some("5555555555555555555555555555555555555555".to_string()),
        };
        let maintenance = LandMaintenanceProgress {
            merged_mr: 41,
            retargets: HashMap::new(),
            pushes: HashMap::new(),
            local_rebases: HashMap::from([("c-2222222".to_string(), local_rebase.clone())]),
            caller_checkout: None,
        };
        let authorization = GitLabBranchDeletionAuthorization {
            mr_number: 41,
            project_url: "https://gitlab.example/group/project".to_string(),
        };
        let authorized_deletion = PendingRemoteBranchDeletion {
            remote: "origin".to_string(),
            branch: "user/feature--c-1111111".to_string(),
            expected_oid: "6666666666666666666666666666666666666666".to_string(),
            source_operation_id: "op_authorized_deletion".to_string(),
            gitlab_land_authorization: Some(authorization.clone()),
            landed_review: None,
            landed_entry_oid: None,
            state: RemoteBranchDeletionState::Deleting,
        };

        let stack = config.get_or_create_stack("feature");
        stack
            .land_maintenance
            .insert("c-1111111".to_string(), maintenance.clone());
        config.push_remote_deletion(&authorized_deletion.clone());
        // After the deletions, so they keep their journal positions below.
        config.set_gitlab_landing_entry("feature", &landing_attempt);
        config.save(git_dir).unwrap();

        let reloaded = Config::load(git_dir).unwrap();
        let stack = &reloaded.stacks["feature"];
        assert_eq!(stack.mrs["c-1111111"], 41);
        assert_eq!(stack.worktree_path.as_deref(), Some("/tmp/feature"));
        assert_eq!(
            reloaded.gitlab_landing_attempt("feature"),
            Some(landing_attempt)
        );
        assert_eq!(stack.land_maintenance["c-1111111"], maintenance);
        assert!(reloaded.remote_deletions()[0]
            .gitlab_land_authorization
            .is_none());
        assert_eq!(reloaded.remote_deletions()[1], authorized_deletion);
        assert_eq!(
            reloaded.remote_deletions()[1].branch,
            "user/feature--c-1111111"
        );
        assert_eq!(
            reloaded.remote_deletions()[1].expected_oid,
            "6666666666666666666666666666666666666666"
        );
        assert_eq!(
            reloaded.remote_deletions()[1]
                .gitlab_land_authorization
                .as_ref()
                .unwrap(),
            &authorization
        );

        let serialized: serde_json::Value =
            serde_json::from_slice(&fs::read(config_path).unwrap()).unwrap();
        assert!(serialized.get("pending_remote_branch_deletions").is_none());
        assert!(serialized["pending_remote_changes"][0]["target"]
            .get("gitlab_land_authorization")
            .is_none());
        assert!(serialized["pending_remote_changes"][1]["target"]
            .get("gitlab_land_authorization")
            .is_some());
        // Land's post-merge retargets and pushes live in the journal; the
        // legacy maps are never written.
        let progress = &serialized["stacks"]["feature"]["land_maintenance"]["c-1111111"];
        assert!(progress.get("retargets").is_none(), "{progress}");
        assert!(progress.get("pushes").is_none(), "{progress}");
        let legacy: LegacyLandMaintenanceMutation = serde_json::from_value(serde_json::json!({
            "state": "attempted",
            "operation_id": "op_legacy_retarget"
        }))
        .unwrap();
        assert!(legacy.target_base.is_none());
    }

    #[test]
    fn land_local_rebase_ownership_is_explicit_and_backward_compatible() {
        let legacy: LandLocalRebase = serde_json::from_value(serde_json::json!({
            "state": "completed",
            "operation_id": "op_legacy_rebase",
            "branch": "user/feature--c-2222222",
            "previous_oid": "1111111111111111111111111111111111111111",
            "rebased_oid": "2222222222222222222222222222222222222222"
        }))
        .unwrap();
        assert_eq!(legacy.ownership, LandLocalRebaseOwnership::Unknown);
        assert_eq!(
            LandLocalRebaseOwnership::default(),
            LandLocalRebaseOwnership::Unknown
        );

        let legacy_serialized = serde_json::to_value(&legacy).unwrap();
        assert!(legacy_serialized.get("ownership").is_none());
        assert!(legacy_serialized.get("worktree_git_dir").is_none());
        let legacy_roundtrip: LandLocalRebase = serde_json::from_value(legacy_serialized).unwrap();
        assert_eq!(
            legacy_roundtrip.ownership,
            LandLocalRebaseOwnership::Unknown
        );

        let exact_git_dir = "/repo/.git/worktrees/feature";
        let owned = LandLocalRebase {
            state: LandMaintenanceMutationState::Completed,
            operation_id: "op_owned_rebase".to_string(),
            ownership: LandLocalRebaseOwnership::WorktreeGitDir {
                git_dir: exact_git_dir.to_string(),
            },
            branch: "user/feature--c-2222222".to_string(),
            previous_oid: "1111111111111111111111111111111111111111".to_string(),
            rebased_oid: Some("2222222222222222222222222222222222222222".to_string()),
        };
        let owned_serialized = serde_json::to_value(&owned).unwrap();
        assert_eq!(owned_serialized["ownership"]["kind"], "worktree_git_dir");
        assert_eq!(owned_serialized["ownership"]["git_dir"], exact_git_dir);
        let owned_roundtrip: LandLocalRebase = serde_json::from_value(owned_serialized).unwrap();
        assert_eq!(owned_roundtrip, owned);
    }

    #[test]
    fn test_missing_config_returns_default() {
        let temp_dir = TempDir::new().unwrap();
        let config = Config::load(temp_dir.path()).unwrap();
        assert!(config.stacks.is_empty());
    }

    #[test]
    fn test_auto_add_gg_ids_is_always_true_runtime() {
        let config: Config =
            serde_json::from_str(r#"{"defaults":{"auto_add_gg_ids":false}}"#).unwrap();

        // Keep deserialization compatibility, but runtime behavior is always enabled.
        assert!(!config.defaults.auto_add_gg_ids);
        assert!(config.get_auto_add_gg_ids());
    }

    #[test]
    fn test_land_wait_timeout_default() {
        let config = Config::default();
        assert_eq!(config.get_land_wait_timeout_minutes(), 30);
    }

    #[test]
    fn test_land_wait_timeout_custom() {
        let mut config = Config::default();
        config.defaults.land_wait_timeout_minutes = Some(60);
        assert_eq!(config.get_land_wait_timeout_minutes(), 60);
    }

    #[test]
    fn test_land_auto_clean_default() {
        let config = Config::default();
        assert!(!config.get_land_auto_clean());
    }

    #[test]
    fn test_land_auto_clean_enabled() {
        let mut config = Config::default();
        config.defaults.land_auto_clean = true;
        assert!(config.get_land_auto_clean());
    }

    #[test]
    fn test_land_auto_clean_roundtrip() {
        let temp_dir = TempDir::new().unwrap();
        let git_dir = temp_dir.path();

        let mut config = Config::default();
        config.defaults.land_auto_clean = true;

        config.save(git_dir).unwrap();

        let loaded = Config::load(git_dir).unwrap();
        assert!(loaded.get_land_auto_clean());
    }

    #[test]
    fn test_land_admin_default() {
        let config = Config::default();
        assert!(!config.get_land_admin());
    }

    #[test]
    fn test_land_admin_enabled() {
        let mut config = Config::default();
        config.defaults.land_admin = true;
        assert!(config.get_land_admin());
    }

    #[test]
    fn test_land_admin_roundtrip() {
        let temp_dir = TempDir::new().unwrap();
        let git_dir = temp_dir.path();

        let mut config = Config::default();
        config.defaults.land_admin = true;

        config.save(git_dir).unwrap();

        let loaded = Config::load(git_dir).unwrap();
        assert!(loaded.get_land_admin());
    }

    #[test]
    fn test_provider_config_default_is_none() {
        let config = Config::default();
        assert!(config.defaults.provider.is_none());
    }

    #[test]
    fn test_provider_config_github() {
        let mut config = Config::default();
        config.defaults.provider = Some("github".to_string());
        assert_eq!(config.defaults.provider.as_deref(), Some("github"));
    }

    #[test]
    fn test_provider_config_gitlab() {
        let mut config = Config::default();
        config.defaults.provider = Some("gitlab".to_string());
        assert_eq!(config.defaults.provider.as_deref(), Some("gitlab"));
    }

    #[test]
    fn test_provider_config_roundtrip() {
        let temp_dir = TempDir::new().unwrap();
        let git_dir = temp_dir.path();

        // Test with GitHub
        let mut config = Config::default();
        config.defaults.provider = Some("github".to_string());
        config.save(git_dir).unwrap();

        let loaded = Config::load(git_dir).unwrap();
        assert_eq!(loaded.defaults.provider, Some("github".to_string()));

        // Test with GitLab
        let mut config = Config::default();
        config.defaults.provider = Some("gitlab".to_string());
        config.save(git_dir).unwrap();

        let loaded = Config::load(git_dir).unwrap();
        assert_eq!(loaded.defaults.provider, Some("gitlab".to_string()));
    }

    #[test]
    fn test_provider_config_serialized_as_null_when_none() {
        let temp_dir = TempDir::new().unwrap();
        let git_dir = temp_dir.path();

        let config = Config::default();
        config.save(git_dir).unwrap();

        // All Defaults fields are always serialized
        let contents = std::fs::read_to_string(Config::config_path(git_dir)).unwrap();
        assert!(
            contents.contains("provider"),
            "provider should always be serialized"
        );
    }

    #[test]
    fn test_gitlab_auto_merge_on_land_default_is_false() {
        let config = Config::default();
        assert!(!config.get_gitlab_auto_merge_on_land());
    }

    #[test]
    fn test_gitlab_auto_merge_on_land_roundtrip() {
        let temp_dir = TempDir::new().unwrap();
        let git_dir = temp_dir.path();

        let mut config = Config::default();
        config.defaults.gitlab.auto_merge_on_land = true;
        config.save(git_dir).unwrap();

        let loaded = Config::load(git_dir).unwrap();
        assert!(loaded.get_gitlab_auto_merge_on_land());
    }

    #[test]
    fn test_gitlab_defaults_always_serialized() {
        let temp_dir = TempDir::new().unwrap();
        let git_dir = temp_dir.path();

        let config = Config::default();
        config.save(git_dir).unwrap();

        let contents = std::fs::read_to_string(Config::config_path(git_dir)).unwrap();
        assert!(
            contents.contains("gitlab"),
            "gitlab defaults should always be serialized"
        );
    }

    #[test]
    fn test_github_stacks_integration_defaults_to_auto() {
        let config: Config = serde_json::from_str(r#"{"defaults":{}}"#).unwrap();
        assert_eq!(
            config.get_github_stacks_integration(),
            GithubStacksIntegration::Auto
        );
    }

    #[test]
    fn test_github_stacks_integration_round_trips_all_modes() {
        for mode in [
            GithubStacksIntegration::Off,
            GithubStacksIntegration::Auto,
            GithubStacksIntegration::Force,
        ] {
            let mut config = Config::default();
            config.defaults.github.stacks_integration = mode;
            let json = serde_json::to_string(&config).unwrap();
            let parsed: Config = serde_json::from_str(&json).unwrap();
            assert_eq!(parsed.get_github_stacks_integration(), mode);
        }
    }

    #[test]
    fn test_github_stacks_integration_uses_lowercase_json() {
        let config: Config =
            serde_json::from_str(r#"{"defaults":{"github":{"stacks_integration":"force"}}}"#)
                .unwrap();
        assert_eq!(
            config.get_github_stacks_integration(),
            GithubStacksIntegration::Force
        );
    }

    #[test]
    fn test_local_config_overrides_global_github_stacks_mode() {
        let mut effective = Config::default();
        effective.defaults.github.stacks_integration = GithubStacksIntegration::Force;
        let mut local = Config::default();
        local.defaults.github.stacks_integration = GithubStacksIntegration::Off;
        effective.merge_local(local);
        assert_eq!(
            effective.get_github_stacks_integration(),
            GithubStacksIntegration::Off
        );
    }

    #[test]
    fn test_old_local_config_preserves_global_github_stacks_mode() {
        let mut effective = Config::default();
        effective.defaults.github.stacks_integration = GithubStacksIntegration::Off;
        let local: Config = serde_json::from_str(
            r#"{"defaults":{"branch_username":"testuser","provider":"github"}}"#,
        )
        .unwrap();
        effective.merge_local_with_github_presence(local, false);
        assert_eq!(
            effective.get_github_stacks_integration(),
            GithubStacksIntegration::Off
        );
    }

    #[test]
    fn test_explicit_local_github_stacks_mode_still_overrides_global() {
        let mut effective = Config::default();
        effective.defaults.github.stacks_integration = GithubStacksIntegration::Force;
        let local: Config =
            serde_json::from_str(r#"{"defaults":{"github":{"stacks_integration":"off"}}}"#)
                .unwrap();
        effective.merge_local_with_github_presence(local, true);
        assert_eq!(
            effective.get_github_stacks_integration(),
            GithubStacksIntegration::Off
        );
    }

    #[test]
    fn test_sync_auto_lint_default() {
        let config = Config::default();
        assert!(!config.get_sync_auto_lint());
    }

    #[test]
    fn test_sync_auto_lint_enabled() {
        let mut config = Config::default();
        config.defaults.sync_auto_lint = true;
        assert!(config.get_sync_auto_lint());
    }

    #[test]
    fn test_sync_auto_lint_roundtrip() {
        let temp_dir = TempDir::new().unwrap();
        let git_dir = temp_dir.path();

        let mut config = Config::default();
        config.defaults.sync_auto_lint = true;

        config.save(git_dir).unwrap();

        let loaded = Config::load(git_dir).unwrap();
        assert!(loaded.get_sync_auto_lint());
    }

    #[test]
    fn test_sync_auto_rebase_default() {
        let config = Config::default();
        assert!(!config.get_sync_auto_rebase());
    }

    #[test]
    fn test_sync_auto_rebase_enabled() {
        let mut config = Config::default();
        config.defaults.sync_auto_rebase = true;
        assert!(config.get_sync_auto_rebase());
    }

    #[test]
    fn test_sync_behind_threshold_default() {
        let config = Config::default();
        assert_eq!(config.get_sync_behind_threshold(), 1);
    }

    #[test]
    fn test_sync_behind_threshold_roundtrip() {
        let temp_dir = TempDir::new().unwrap();
        let git_dir = temp_dir.path();

        let mut config = Config::default();
        config.defaults.sync_behind_threshold = 3;

        config.save(git_dir).unwrap();

        let loaded = Config::load(git_dir).unwrap();
        assert_eq!(loaded.get_sync_behind_threshold(), 3);
    }

    #[test]
    fn test_render_worktree_path_default() {
        let config = Config::default();
        let repo_root = Path::new("/tmp/my-repo");
        let path = config.render_worktree_path(repo_root, "feature-a");
        assert_eq!(path, Path::new("/tmp/my-repo/../my-repo.feature-a"));
    }

    #[test]
    fn test_render_worktree_path_custom_template() {
        let config = Config {
            worktree_base_path: Some("/tmp/wt/{repo}-{stack}".to_string()),
            ..Config::default()
        };
        let repo_root = Path::new("/workspace/my-repo");
        let path = config.render_worktree_path(repo_root, "feature-a");
        assert_eq!(path, Path::new("/tmp/wt/my-repo-feature-a"));
    }

    #[test]
    fn test_unstaged_action_deserializes_to_default_when_missing() {
        let config: Config = serde_json::from_str(r#"{"defaults":{"base":"main"}}"#).unwrap();
        assert_eq!(config.get_unstaged_action(), UnstagedAction::Ask);
    }

    #[test]
    fn test_unstaged_action_deserializes_when_present() {
        let config: Config =
            serde_json::from_str(r#"{"defaults":{"unstaged_action":"stash"}}"#).unwrap();
        assert_eq!(config.get_unstaged_action(), UnstagedAction::Stash);
    }

    #[test]
    fn test_unstaged_action_deserializes_add_when_present() {
        let config: Config =
            serde_json::from_str(r#"{"defaults":{"unstaged_action":"add"}}"#).unwrap();
        assert_eq!(config.get_unstaged_action(), UnstagedAction::Add);
    }

    // ============ Tests for sync_draft and sync_update_descriptions ============

    #[test]
    fn test_sync_draft_default_is_false() {
        let config = Config::default();
        assert!(!config.get_sync_draft());
    }

    #[test]
    fn test_sync_draft_enabled() {
        let mut config = Config::default();
        config.defaults.sync_draft = true;
        assert!(config.get_sync_draft());
    }

    #[test]
    fn test_sync_draft_roundtrip() {
        let temp_dir = TempDir::new().unwrap();
        let git_dir = temp_dir.path();

        let mut config = Config::default();
        config.defaults.sync_draft = true;

        config.save(git_dir).unwrap();

        let loaded = Config::load(git_dir).unwrap();
        assert!(loaded.get_sync_draft());
    }

    #[test]
    fn test_sync_update_descriptions_default_is_true() {
        let config = Config::default();
        assert!(config.get_sync_update_descriptions());
    }

    #[test]
    fn test_sync_update_descriptions_disabled() {
        let mut config = Config::default();
        config.defaults.sync_update_descriptions = false;
        assert!(!config.get_sync_update_descriptions());
    }

    #[test]
    fn test_sync_update_descriptions_roundtrip() {
        let temp_dir = TempDir::new().unwrap();
        let git_dir = temp_dir.path();

        let mut config = Config::default();
        config.defaults.sync_update_descriptions = false;

        config.save(git_dir).unwrap();

        let loaded = Config::load(git_dir).unwrap();
        assert!(!loaded.get_sync_update_descriptions());
    }

    #[test]
    fn test_sync_draft_deserializes_to_default_when_missing() {
        let config: Config = serde_json::from_str(r#"{"defaults":{"base":"main"}}"#).unwrap();
        assert!(!config.get_sync_draft());
    }

    #[test]
    fn test_sync_update_descriptions_deserializes_to_default_when_missing() {
        let config: Config = serde_json::from_str(r#"{"defaults":{"base":"main"}}"#).unwrap();
        assert!(config.get_sync_update_descriptions());
    }

    // ============ Tests for sync_update_title ============

    #[test]
    fn test_sync_update_title_default_is_false() {
        let config = Config::default();
        assert!(!config.get_sync_update_title());
    }

    #[test]
    fn test_sync_update_title_enabled() {
        let mut config = Config::default();
        config.defaults.sync_update_title = true;
        assert!(config.get_sync_update_title());
    }

    #[test]
    fn test_sync_update_title_roundtrip() {
        let temp_dir = TempDir::new().unwrap();
        let git_dir = temp_dir.path();

        let mut config = Config::default();
        config.defaults.sync_update_title = true;

        config.save(git_dir).unwrap();

        let loaded = Config::load(git_dir).unwrap();
        assert!(loaded.get_sync_update_title());
    }

    #[test]
    fn test_sync_update_title_deserializes_to_false_when_missing() {
        let config: Config = serde_json::from_str(r#"{"defaults":{"base":"main"}}"#).unwrap();
        assert!(!config.get_sync_update_title());
    }

    // ============ Tests for stack_nav_comments ============

    #[test]
    fn test_stack_nav_comments_defaults_to_false() {
        let defaults = Defaults::default();
        assert!(
            !defaults.stack_nav_comments,
            "should default to false (opt-in)"
        );
    }

    #[test]
    fn test_stack_nav_comments_round_trips_through_json() {
        let mut config = Config::default();
        config.defaults.stack_nav_comments = true;
        let json = serde_json::to_string(&config).unwrap();
        let parsed: Config = serde_json::from_str(&json).unwrap();
        assert!(parsed.defaults.stack_nav_comments);
    }

    #[test]
    fn test_stack_nav_comments_missing_field_loads_as_false() {
        // Existing configs without the field must continue to deserialize.
        let json = r#"{"defaults":{}}"#;
        let parsed: Config = serde_json::from_str(json).unwrap();
        assert!(!parsed.defaults.stack_nav_comments);
    }

    #[test]
    fn review_creation_intents_round_trip_with_required_origin() {
        let json = r#"{
            "stacks": {
                "feature": {
                    "review_creation_intents": {
                        "c-abc1234": {
                            "source_branch": "user/feature--c-abc1234",
                            "target_branch": "main",
                            "origin_operation_id": "op_123_abc"
                        }
                    }
                }
            }
        }"#;

        let config: Config = serde_json::from_str(json).unwrap();
        let serialized = serde_json::to_value(config).unwrap();
        // Saved as its journal entry (see `review_markers_saved_only_in_journal`).
        let reloaded: Config = serde_json::from_value(serialized).unwrap();

        assert_eq!(
            reloaded
                .get_review_creation_intent("feature", "c-abc1234")
                .map(|intent| intent.origin_operation_id),
            Some("op_123_abc".to_string())
        );
    }

    /// Review creation intents and replacement follow-ups are saved only as
    /// journal entries, so a config holding one is written as schema 3.
    #[test]
    fn review_markers_saved_only_in_journal() {
        let temp_dir = TempDir::new().unwrap();
        let git_dir = temp_dir.path();
        let intent = ReviewCreationIntent {
            replaces: None,
            head_sha: Some("abc".to_string()),
            source_branch: "user/feature--c-abc1234".to_string(),
            target_branch: "main".to_string(),
            origin_operation_id: "op_123_abc".to_string(),
        };
        let followup = ReplacementFollowup {
            provider: "github".to_string(),
            project: "git@github.com:test/repo.git".to_string(),
            old: ReplacedReview {
                number: 41,
                url: String::new(),
                source_branch: "user/old--c-def5678".to_string(),
                target_branch: "main".to_string(),
            },
            replacement_number: 50,
            replacement_url: String::new(),
            replacement_source: "user/feature--c-def5678".to_string(),
            replacement_target: "main".to_string(),
            operation_id: "op_123_abc".to_string(),
            phase: ReplacementFollowupPhase::CommentPending,
        };
        let mut config = Config::default();
        config
            .set_review_creation_intent(git_dir, "feature", "c-abc1234", intent.clone())
            .unwrap();
        config
            .install_replacement_mapping(git_dir, "feature", "c-def5678", followup.clone())
            .unwrap();
        let saved: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(Config::config_path(git_dir)).unwrap())
                .unwrap();
        assert_eq!(saved["schema_version"], 3, "{saved}");
        let stack = &saved["stacks"]["feature"];
        assert!(stack.get("review_creation_intents").is_none(), "{saved}");
        assert!(stack.get("replacement_followups").is_none(), "{saved}");
        let ids = saved["pending_remote_changes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|change| change["id"].as_str().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(
            ids,
            [
                "sync:create:feature:c-abc1234",
                "sync:replaced:feature:c-def5678"
            ]
        );
        let reloaded = Config::load(git_dir).unwrap();
        assert_eq!(
            reloaded.get_review_creation_intent("feature", "c-abc1234"),
            Some(intent)
        );
        assert_eq!(
            reloaded.replacement_followups_of("feature"),
            [("c-def5678".to_string(), followup)]
        );

        // Settled: the journal is empty and the config is schema 2 again.
        config
            .remove_review_creation_intent(git_dir, "feature", "c-abc1234")
            .unwrap();
        config
            .clear_replacement_followup(git_dir, "feature", "c-def5678")
            .unwrap();
        let saved: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(Config::config_path(git_dir)).unwrap())
                .unwrap();
        assert_eq!(saved["schema_version"], 2, "{saved}");
        assert!(saved.get("pending_remote_changes").is_none(), "{saved}");
    }

    /// A follow-up journal entry of `stack` owed to replaced review `old`.
    fn followup_entry(stack: &str, gg_id: &str, old: u64) -> RemoteChange {
        RemoteChange::from((
            stack,
            gg_id,
            &ReplacementFollowup {
                provider: "github".to_string(),
                project: "git@github.com:test/repo.git".to_string(),
                old: ReplacedReview {
                    number: old,
                    url: String::new(),
                    source_branch: format!("user/old--{gg_id}"),
                    target_branch: "main".to_string(),
                },
                replacement_number: 50,
                replacement_url: String::new(),
                replacement_source: format!("user/{stack}--{gg_id}"),
                replacement_target: "main".to_string(),
                operation_id: "op_1".to_string(),
                phase: ReplacementFollowupPhase::ClosePending,
            },
        ))
    }

    /// T1-M3: land and clean count every follow-up entry of the stack, a
    /// malformed one too, by its review or else its reconcile key.
    #[test]
    fn unfinished_followup_reviews_count_malformed_entries() {
        let mut config = Config::default();
        config.upsert_change(followup_entry("feature", "c-1111111", 41));
        let mut bad_step = followup_entry("feature", "c-2222222", 7);
        bad_step.target["step"] = "bogus".into();
        config.upsert_change(bad_step);
        let mut no_review = followup_entry("feature", "c-3333333", 9);
        no_review.review = None;
        config.upsert_change(no_review);
        config.upsert_change(followup_entry("other", "c-4444444", 5));
        assert_eq!(
            config.replacement_followups_of("feature").len(),
            1,
            "the readers still skip what they cannot read"
        );
        assert_eq!(
            config.unfinished_followup_reviews("feature"),
            ["41", "7", "c-3333333"]
        );
        assert_eq!(config.unfinished_followup_reviews("other"), ["5"]);
        assert!(config.unfinished_followup_reviews("none").is_empty());
    }

    /// T1-M4: `gg clean`'s stack removal keeps the stack's follow-ups (the
    /// callers keep such a stack until `gg sync` finishes them).
    #[test]
    fn remove_stack_keeps_its_replacement_followups() {
        let mut config = Config::default();
        config.get_or_create_stack("feature");
        config.upsert_change(RemoteChange::from((
            "feature",
            "c-abc1234",
            &ReviewCreationIntent {
                replaces: None,
                head_sha: None,
                source_branch: "user/feature--c-abc1234".to_string(),
                target_branch: "main".to_string(),
                origin_operation_id: "op_1".to_string(),
            },
        )));
        let followup = followup_entry("feature", "c-def5678", 41);
        config.upsert_change(followup.clone());

        config.remove_stack("feature");

        assert!(config.get_stack("feature").is_none());
        assert_eq!(config.pending_remote_changes, [followup]);
        assert_eq!(config.unfinished_followup_reviews("feature"), ["41"]);
    }

    /// `gg clean` drops a stack's creation intents with it, and nothing else
    /// from the journal.
    #[test]
    fn remove_stack_drops_only_its_review_creation_entries() {
        let intent = |stack: &str| ReviewCreationIntent {
            replaces: None,
            head_sha: None,
            source_branch: format!("user/{stack}--c-abc1234"),
            target_branch: "main".to_string(),
            origin_operation_id: "op_1".to_string(),
        };
        let mut config: Config = serde_json::from_value(serde_json::json!({
            "stacks": {
                "feature": {"land_maintenance": {"c-1111111": {"merged_mr": 40,
                    "retargets": {"41": {"state": "attempted", "operation_id": "op_2",
                        "target_base": "main", "source_branch": "user/feature--c-2222222",
                        "previous_base": "user/feature--c-1111111"}}}}},
                "other": {},
            },
        }))
        .unwrap();
        for stack in ["feature", "other"] {
            config.pending_remote_changes.push(RemoteChange::from((
                stack,
                "c-abc1234",
                &intent(stack),
            )));
        }
        config.push_remote_deletion(&PendingRemoteBranchDeletion {
            remote: "origin".to_string(),
            branch: "user/feature--c-1111111".to_string(),
            expected_oid: "1111111111111111111111111111111111111111".to_string(),
            source_operation_id: "op_3".to_string(),
            gitlab_land_authorization: None,
            landed_review: Some(40),
            landed_entry_oid: None,
            state: RemoteBranchDeletionState::Pending,
        });
        let before = config.pending_remote_changes.clone();

        config.remove_stack("feature");

        assert!(config.get_stack("feature").is_none());
        let kept = before
            .into_iter()
            .filter(|change| change.id != "sync:create:feature:c-abc1234")
            .collect::<Vec<_>>();
        assert_eq!(kept.len(), 3);
        assert_eq!(config.pending_remote_changes, kept);
        assert_eq!(
            config.get_review_creation_intent("other", "c-abc1234"),
            Some(intent("other"))
        );
    }

    fn direct_merge(number: u64, operation_id: &str) -> DirectMergeAttempt {
        DirectMergeAttempt {
            provider: "github".to_string(),
            number,
            url: format!("https://github.com/test/repo/pull/{number}"),
            source_branch: "user/feature--c-1111111".to_string(),
            head_sha: "1111111111111111111111111111111111111111".to_string(),
            target_branch: "main".to_string(),
            operation_id: operation_id.to_string(),
        }
    }

    /// A direct merge attempt is saved only as its journal entry, at the
    /// journal schema, and the legacy per-stack key is never written.
    #[test]
    fn direct_merge_saved_only_in_journal() {
        let temp_dir = TempDir::new().unwrap();
        let git_dir = temp_dir.path();
        let mut config = Config::default();
        config.set_direct_merge_entry("feature", &direct_merge(41, "op_1"));
        config.save(git_dir).unwrap();

        let on_disk: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(Config::config_path(git_dir)).unwrap())
                .unwrap();
        assert_eq!(on_disk["schema_version"], 3, "{on_disk}");
        assert!(
            on_disk["stacks"]["feature"]
                .get("direct_merge_attempt")
                .is_none(),
            "{on_disk}"
        );
        assert_eq!(
            on_disk["pending_remote_changes"][0]["id"],
            "land:merge:feature:op_1"
        );
        let loaded = Config::load(git_dir).unwrap();
        assert_eq!(
            loaded.direct_merge_attempt("feature"),
            Some(direct_merge(41, "op_1"))
        );

        let mut loaded = loaded;
        assert!(loaded.remove_direct_merge_entry("feature"));
        assert!(!loaded.remove_direct_merge_entry("feature"));
        loaded.save(git_dir).unwrap();
        let on_disk: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(Config::config_path(git_dir)).unwrap())
                .unwrap();
        assert_eq!(on_disk["schema_version"], 2, "{on_disk}");
    }

    /// A stack holds one direct merge attempt: setting another replaces it,
    /// and other stacks keep theirs.
    #[test]
    fn one_direct_merge_entry_per_stack() {
        let mut config = Config::default();
        config.set_direct_merge_entry("feature", &direct_merge(41, "op_1"));
        config.set_direct_merge_entry("other", &direct_merge(50, "op_2"));
        config.set_direct_merge_entry("feature", &direct_merge(42, "op_3"));

        let ids = config
            .pending_remote_changes
            .iter()
            .map(|change| change.id.as_str())
            .collect::<Vec<_>>();
        assert_eq!(ids, ["land:merge:other:op_2", "land:merge:feature:op_3"]);
        assert_eq!(
            config.direct_merge_attempt("feature"),
            Some(direct_merge(42, "op_3"))
        );
        assert_eq!(
            config.direct_merge_attempt("other"),
            Some(direct_merge(50, "op_2"))
        );
        assert!(config.get_stack("feature").is_some());
    }

    /// `gg clean` drops a stack's direct merge attempt with it, and nothing
    /// else from the journal: other stacks' attempts and the stack's
    /// deletion, maintenance and review entries stay.
    #[test]
    fn remove_stack_drops_only_its_direct_merge_entry() {
        let mut config: Config = serde_json::from_value(serde_json::json!({
            "stacks": {
                "feature": {"land_maintenance": {"c-1111111": {"merged_mr": 40,
                    "retargets": {"41": {"state": "attempted", "operation_id": "op_2",
                        "target_base": "main", "source_branch": "user/feature--c-2222222",
                        "previous_base": "user/feature--c-1111111"}}}}},
                "other": {},
            },
        }))
        .unwrap();
        config.set_direct_merge_entry("feature", &direct_merge(40, "op_1"));
        config.set_direct_merge_entry("other", &direct_merge(50, "op_4"));
        config.upsert_change(followup_entry("feature", "c-def5678", 39));
        config.push_remote_deletion(&PendingRemoteBranchDeletion {
            remote: "origin".to_string(),
            branch: "user/feature--c-1111111".to_string(),
            expected_oid: "1111111111111111111111111111111111111111".to_string(),
            source_operation_id: "op_3".to_string(),
            gitlab_land_authorization: None,
            landed_review: Some(40),
            landed_entry_oid: None,
            state: RemoteBranchDeletionState::Pending,
        });
        let before = config.pending_remote_changes.clone();

        config.remove_stack("feature");

        let kept = before
            .into_iter()
            .filter(|change| change.id != "land:merge:feature:op_1")
            .collect::<Vec<_>>();
        assert_eq!(kept.len(), 4);
        assert_eq!(config.pending_remote_changes, kept);
        assert_eq!(config.direct_merge_attempt("feature"), None);
        assert_eq!(
            config.direct_merge_attempt("other"),
            Some(direct_merge(50, "op_4"))
        );
    }

    fn gitlab_attempt(
        action: &str,
        operation_id: &str,
        state: GitLabLandingAttemptState,
    ) -> GitLabLandingAttempt {
        GitLabLandingAttempt {
            mr_number: 41,
            action: action.to_string(),
            operation_id: operation_id.to_string(),
            state,
            target_project_id: Some(1),
            source_project_id: Some(1),
            source_branch: Some("user/feature--c-1111111".to_string()),
            source_oid: Some("1111111111111111111111111111111111111111".to_string()),
            target_branch: Some("main".to_string()),
            pipeline_id: (state == GitLabLandingAttemptState::Completed).then_some(4242),
        }
    }

    /// Both GitLab landing slots are saved only as their journal entries, at
    /// the journal schema, and the legacy per-stack keys are never written.
    #[test]
    fn gitlab_slots_saved_only_in_journal() {
        let temp_dir = TempDir::new().unwrap();
        let git_dir = temp_dir.path();
        let handoff = gitlab_attempt(
            "pipeline_start",
            "op_1",
            GitLabLandingAttemptState::Completed,
        );
        let train = gitlab_attempt(
            "queue_merge_train",
            "op_2",
            GitLabLandingAttemptState::Attempted,
        );
        let mut config = Config::default();
        config.set_gitlab_landing_entry("feature", &handoff);
        config.set_gitlab_train_queue_entry("feature", &train);
        config.save(git_dir).unwrap();

        let read = || -> serde_json::Value {
            serde_json::from_str(&fs::read_to_string(Config::config_path(git_dir)).unwrap())
                .unwrap()
        };
        let on_disk = read();
        assert_eq!(on_disk["schema_version"], 3, "{on_disk}");
        for field in ["gitlab_landing_attempt", "gitlab_merge_train_queue_attempt"] {
            assert!(
                on_disk["stacks"]["feature"].get(field).is_none(),
                "{on_disk}"
            );
        }
        let ids = on_disk["pending_remote_changes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|change| (change["kind"].clone(), change["id"].clone()))
            .collect::<Vec<_>>();
        assert_eq!(
            ids,
            [
                (
                    serde_json::json!("gitlab_landing"),
                    serde_json::json!("land:gitlab:pipeline_start:feature:op_1")
                ),
                (
                    serde_json::json!("gitlab_train_queue"),
                    serde_json::json!("land:gitlab:queue_merge_train:feature:op_2")
                ),
            ]
        );
        let mut loaded = Config::load(git_dir).unwrap();
        assert_eq!(loaded.gitlab_landing_attempt("feature"), Some(handoff));
        assert_eq!(
            loaded.gitlab_merge_train_queue_attempt("feature"),
            Some(train)
        );

        assert!(loaded.remove_gitlab_landing_entry("feature"));
        assert!(!loaded.remove_gitlab_landing_entry("feature"));
        assert!(loaded.remove_gitlab_train_queue_entry("feature"));
        assert!(!loaded.remove_gitlab_train_queue_entry("feature"));
        loaded.save(git_dir).unwrap();
        let on_disk = read();
        assert_eq!(on_disk["schema_version"], 2, "{on_disk}");
        assert!(on_disk.get("pending_remote_changes").is_none(), "{on_disk}");
    }

    /// A stack holds one GitLab landing entry and one merge-train entry:
    /// setting another of a kind replaces it (whatever its action), the other
    /// kind and other stacks keep theirs.
    #[test]
    fn one_gitlab_entry_of_each_kind_per_stack() {
        let attempted = GitLabLandingAttemptState::Attempted;
        let mut config = Config::default();
        config.set_gitlab_landing_entry(
            "feature",
            &gitlab_attempt("squash_disable", "op_1", attempted),
        );
        config.set_gitlab_train_queue_entry(
            "feature",
            &gitlab_attempt("queue_merge_train", "op_2", attempted),
        );
        config.set_gitlab_landing_entry(
            "other",
            &gitlab_attempt("queue_auto_merge", "op_3", attempted),
        );
        let pipeline = gitlab_attempt(
            "pipeline_start",
            "op_4",
            GitLabLandingAttemptState::Completed,
        );
        config.set_gitlab_landing_entry("feature", &pipeline);
        let requeue = gitlab_attempt("requeue_merge_train", "op_5", attempted);
        config.set_gitlab_train_queue_entry("feature", &requeue);

        let ids = config
            .pending_remote_changes
            .iter()
            .map(|change| change.id.as_str())
            .collect::<Vec<_>>();
        assert_eq!(
            ids,
            [
                "land:gitlab:queue_auto_merge:other:op_3",
                "land:gitlab:pipeline_start:feature:op_4",
                "land:gitlab:requeue_merge_train:feature:op_5",
            ]
        );
        assert_eq!(config.gitlab_landing_attempt("feature"), Some(pipeline));
        assert_eq!(
            config.gitlab_merge_train_queue_attempt("feature"),
            Some(requeue)
        );
        assert_eq!(
            config.gitlab_landing_attempt("other"),
            Some(gitlab_attempt("queue_auto_merge", "op_3", attempted))
        );
        assert_eq!(config.gitlab_merge_train_queue_attempt("other"), None);
        assert!(config.get_stack("feature").is_some());
        assert!(config.get_stack("other").is_some());
    }

    /// `gg clean` drops a stack's GitLab landing entries with it, and
    /// nothing else from the journal.
    #[test]
    fn remove_stack_drops_only_its_gitlab_entries() {
        let attempted = GitLabLandingAttemptState::Attempted;
        let mut config = Config::default();
        config.set_gitlab_landing_entry(
            "feature",
            &gitlab_attempt("queue_auto_merge", "op_1", attempted),
        );
        config.set_gitlab_train_queue_entry(
            "feature",
            &gitlab_attempt("queue_merge_train", "op_2", attempted),
        );
        config.set_gitlab_landing_entry(
            "other",
            &gitlab_attempt("squash_disable", "op_3", attempted),
        );
        config.set_gitlab_train_queue_entry(
            "other",
            &gitlab_attempt("requeue_merge_train", "op_4", attempted),
        );
        config.upsert_change(followup_entry("feature", "c-def5678", 39));
        config.push_remote_deletion(&PendingRemoteBranchDeletion {
            remote: "origin".to_string(),
            branch: "user/feature--c-1111111".to_string(),
            expected_oid: "1111111111111111111111111111111111111111".to_string(),
            source_operation_id: "op_5".to_string(),
            gitlab_land_authorization: None,
            landed_review: Some(41),
            landed_entry_oid: None,
            state: RemoteBranchDeletionState::Pending,
        });
        let before = config.pending_remote_changes.clone();

        config.remove_stack("feature");

        let kept = before
            .into_iter()
            .filter(|change| !change.id.contains(":feature:op_"))
            .collect::<Vec<_>>();
        assert_eq!(kept.len(), 4);
        assert_eq!(config.pending_remote_changes, kept);
        assert_eq!(config.gitlab_landing_attempt("feature"), None);
        assert_eq!(config.gitlab_merge_train_queue_attempt("feature"), None);
        assert!(config.gitlab_landing_attempt("other").is_some());
        assert!(config.gitlab_merge_train_queue_attempt("other").is_some());
    }

    #[test]
    fn failed_intent_removal_save_preserves_in_memory_and_disk_state() {
        let temp_dir = TempDir::new().unwrap();
        let git_dir = temp_dir.path();
        let intent = ReviewCreationIntent {
            replaces: None,
            head_sha: None,
            source_branch: "user/feature--c-abc1234".to_string(),
            target_branch: "main".to_string(),
            origin_operation_id: "op_123_abc".to_string(),
        };
        let mut config = Config::default();
        config
            .set_review_creation_intent(git_dir, "feature", "c-abc1234", intent.clone())
            .unwrap();
        let temp_path = Config::config_path(git_dir).with_extension("tmp");
        fs::create_dir(&temp_path).unwrap();

        assert!(config
            .remove_review_creation_intent(git_dir, "feature", "c-abc1234")
            .is_err());
        assert_eq!(
            config.get_review_creation_intent("feature", "c-abc1234"),
            Some(intent.clone())
        );
        assert_eq!(
            Config::load(git_dir)
                .unwrap()
                .get_review_creation_intent("feature", "c-abc1234"),
            Some(intent)
        );
    }

    #[test]
    fn failed_mapping_install_save_preserves_intent_without_memory_only_mapping() {
        let temp_dir = TempDir::new().unwrap();
        let git_dir = temp_dir.path();
        let intent = ReviewCreationIntent {
            replaces: None,
            head_sha: None,
            source_branch: "user/feature--c-abc1234".to_string(),
            target_branch: "main".to_string(),
            origin_operation_id: "op_123_abc".to_string(),
        };
        let mut config = Config::default();
        config
            .set_review_creation_intent(git_dir, "feature", "c-abc1234", intent.clone())
            .unwrap();
        let temp_path = Config::config_path(git_dir).with_extension("tmp");
        fs::create_dir(&temp_path).unwrap();

        assert!(config
            .install_review_mapping(git_dir, "feature", "c-abc1234", 42)
            .is_err());
        assert_eq!(config.get_mr_for_entry("feature", "c-abc1234"), None);
        assert_eq!(
            config.get_review_creation_intent("feature", "c-abc1234"),
            Some(intent.clone())
        );
        let reloaded = Config::load(git_dir).unwrap();
        assert_eq!(reloaded.get_mr_for_entry("feature", "c-abc1234"), None);
        assert_eq!(
            reloaded.get_review_creation_intent("feature", "c-abc1234"),
            Some(intent)
        );
    }

    // ============ Tests for global config loading ============

    #[test]
    fn test_global_config_path_returns_some() {
        // Should return a path on any system with a home directory
        let path = Config::global_config_path();
        assert!(path.is_some());
        let path = path.unwrap();
        assert!(path.to_string_lossy().contains("gg"));
        assert!(path.to_string_lossy().contains("config.json"));
    }

    #[test]
    fn test_load_global_returns_none_when_no_file() {
        // Just check that load_global handles missing file gracefully
        // (The actual test would need to mock the home directory)
        let result = Config::load_global();
        // Should either return Ok(None) or Ok(Some(config)) - not an error
        assert!(result.is_ok());
    }

    fn legacy_drop_intent() -> PendingRemoteBranchDeletion {
        PendingRemoteBranchDeletion {
            remote: "origin".to_string(),
            branch: "user/stack--c-1111111".to_string(),
            expected_oid: "1111111111111111111111111111111111111111".to_string(),
            source_operation_id: "op_drop".to_string(),
            gitlab_land_authorization: None,
            landed_review: None,
            landed_entry_oid: None,
            state: RemoteBranchDeletionState::Pending,
        }
    }

    fn legacy_land_intent() -> PendingRemoteBranchDeletion {
        PendingRemoteBranchDeletion {
            remote: "origin".to_string(),
            branch: "user/stack--c-2222222".to_string(),
            expected_oid: "2222222222222222222222222222222222222222".to_string(),
            source_operation_id: "op_land".to_string(),
            gitlab_land_authorization: Some(GitLabBranchDeletionAuthorization {
                mr_number: 42,
                project_url: "https://gitlab.example/group/project".to_string(),
            }),
            landed_review: Some(42),
            landed_entry_oid: None,
            state: RemoteBranchDeletionState::Deleting,
        }
    }

    #[test]
    fn requeue_at_the_same_head_keeps_the_landed_entry_oid() {
        let mut first = legacy_land_intent();
        first.state = RemoteBranchDeletionState::Pending;
        first.landed_entry_oid = Some("a".repeat(40));
        let mut config = Config::default();
        config.queue_land_branch_deletion(first.clone());
        // `gg clean` re-queues a skipped deletion without the stack commit.
        let mut requeued = first.clone();
        requeued.landed_entry_oid = None;
        requeued.source_operation_id = String::new();
        config.queue_land_branch_deletion(requeued.clone());
        let kept = config.remote_deletions();
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].landed_entry_oid, Some("a".repeat(40)));
        assert_eq!(kept[0].source_operation_id, "");
        // At another head the old stack commit proves nothing.
        let mut moved = requeued;
        moved.expected_oid = "3".repeat(40);
        config.queue_land_branch_deletion(moved);
        assert_eq!(config.remote_deletions()[0].landed_entry_oid, None);
    }

    #[test]
    fn land_rebase_origins_round_trip_and_are_omitted_when_empty() {
        let mut stack = StackConfig::default();
        assert!(serde_json::to_value(&stack)
            .unwrap()
            .get("land_rebase_origins")
            .is_none());
        stack.land_rebase_origins.insert(
            "u/s--c-1111111".to_string(),
            LandRebaseOrigin {
                entry_oid: "a".repeat(40),
                rebased_oid: None,
            },
        );
        let value = serde_json::to_value(&stack).unwrap();
        assert_eq!(
            value["land_rebase_origins"],
            serde_json::json!({"u/s--c-1111111": {"entry_oid": "a".repeat(40)}})
        );
        let back: StackConfig = serde_json::from_value(value).unwrap();
        assert_eq!(back.land_rebase_origins, stack.land_rebase_origins);
    }

    /// A v0.10.13 config: deletions in the legacy field, no journal.
    fn write_legacy_deletions(dir: &TempDir, deletions: &[PendingRemoteBranchDeletion]) {
        write_local_config(
            dir,
            &serde_json::json!({
                "schema_version": 2,
                "defaults": {"base": "main"},
                "pending_remote_branch_deletions": deletions,
            })
            .to_string(),
        );
    }

    #[test]
    fn legacy_deletions_load_into_the_journal() {
        let dir = TempDir::new().unwrap();
        let originals = vec![legacy_drop_intent(), legacy_land_intent()];
        write_legacy_deletions(&dir, &originals);

        for config in [
            Config::load(dir.path()).unwrap(),
            Config::load_with_global(dir.path()).unwrap(),
        ] {
            assert_eq!(config.remote_deletions(), originals);
            assert_eq!(
                config.pending_remote_changes,
                originals.iter().map(RemoteChange::from).collect::<Vec<_>>()
            );
        }
    }

    #[test]
    fn legacy_field_is_never_written() {
        let dir = TempDir::new().unwrap();
        write_legacy_deletions(&dir, &[legacy_drop_intent(), legacy_land_intent()]);
        Config::load(dir.path()).unwrap().save(dir.path()).unwrap();

        let saved: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(Config::config_path(dir.path())).unwrap())
                .unwrap();
        assert!(
            saved.get("pending_remote_branch_deletions").is_none(),
            "{saved}"
        );
        assert_eq!(saved["pending_remote_changes"].as_array().unwrap().len(), 2);
    }

    /// v0.10.13 kept Land's post-merge retargets and pushes in the
    /// maintenance progress; loading moves the attempted ones into the
    /// journal and never writes the legacy maps again.
    #[test]
    fn legacy_maintenance_drained_on_load() {
        let dir = TempDir::new().unwrap();
        write_local_config(
            &dir,
            &serde_json::json!({
                "schema_version": 2,
                "defaults": {"base": "main"},
                "stacks": {"s": {
                    "mrs": {"c-2": 102},
                    "land_maintenance": {"c-1": {
                        "merged_mr": 101,
                        "retargets": {"102": {
                            "state": "attempted", "operation_id": "op_r",
                            "target_base": "main", "source_branch": "u/s--c-2",
                            "previous_base": "u/s--c-1"
                        }},
                        "pushes": {"u/s--c-2": {
                            "state": "completed", "operation_id": "op_p",
                            "pushed_oid": "2222222222222222222222222222222222222222"
                        }}
                    }}
                }}
            })
            .to_string(),
        );

        let mut config = Config::load(dir.path()).unwrap();
        let ids = config
            .pending_remote_changes
            .iter()
            .map(|change| (change.id.as_str(), change.state))
            .collect::<Vec<_>>();
        assert_eq!(
            ids,
            [(
                "land:retarget:s:c-1:102",
                crate::journal::ChangeState::Attempted
            )]
        );
        config.save(dir.path()).unwrap();
        let saved: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(Config::config_path(dir.path())).unwrap())
                .unwrap();
        let progress = &saved["stacks"]["s"]["land_maintenance"]["c-1"];
        assert_eq!(progress["merged_mr"], 101, "{saved}");
        assert!(progress.get("retargets").is_none(), "{saved}");
        assert!(progress.get("pushes").is_none(), "{saved}");
        assert_eq!(saved["schema_version"], 3, "{saved}");

        // Once the entry settles, the config is journal-free again.
        config.pending_remote_changes.clear();
        config.save(dir.path()).unwrap();
        assert_eq!(on_disk_schema_version(&dir), serde_json::json!(2));
        assert!(Config::load(dir.path())
            .unwrap()
            .pending_remote_changes
            .is_empty());
    }

    #[test]
    fn journal_entry_wins_over_legacy_duplicate() {
        let dir = TempDir::new().unwrap();
        let legacy = legacy_drop_intent();
        let mut journaled = legacy.clone();
        journaled.expected_oid = "3333333333333333333333333333333333333333".to_string();
        journaled.state = RemoteBranchDeletionState::Deleting;
        let other = legacy_land_intent();
        write_local_config(
            &dir,
            &serde_json::json!({
                "schema_version": 3,
                "pending_remote_branch_deletions": [legacy, other],
                "pending_remote_changes": [RemoteChange::from(&journaled)],
            })
            .to_string(),
        );

        let config = Config::load(dir.path()).unwrap();
        assert_eq!(config.remote_deletions(), vec![journaled, other]);
    }

    #[test]
    fn schema_is_three_with_a_pending_deletion_and_two_without() {
        assert_eq!(CONFIG_SCHEMA_VERSION, 3);
        let dir = TempDir::new().unwrap();
        let mut config = Config::default();
        config.queue_remote_branch_deletions([legacy_drop_intent()]);
        config.save(dir.path()).unwrap();
        assert_eq!(on_disk_schema_version(&dir), serde_json::json!(3));

        // This gg rewrites its own schema-3 config.
        let mut config = Config::load(dir.path()).unwrap();
        assert!(config.remove_remote_deletion("origin", "user/stack--c-1111111"));
        config.save(dir.path()).unwrap();
        assert_eq!(on_disk_schema_version(&dir), serde_json::json!(2));
    }

    #[test]
    fn round_trip_with_journal_entries() {
        let dir = TempDir::new().unwrap();
        let mut config = Config::default();
        config.defaults.base = Some("main".to_string());
        config.queue_land_branch_deletion(legacy_land_intent());
        config.save(dir.path()).unwrap();

        let loaded = Config::load(dir.path()).unwrap();
        assert_eq!(loaded.schema_version, 3);
        assert_eq!(
            serde_json::to_value(&loaded).unwrap(),
            serde_json::to_value(&config).unwrap()
        );
        assert_eq!(loaded.remote_deletions(), vec![legacy_land_intent()]);
    }

    #[test]
    fn deletion_accessors_match_remote_and_branch() {
        let mut config = Config::default();
        config.queue_remote_branch_deletions([legacy_drop_intent()]);
        config.queue_land_branch_deletion(legacy_land_intent());
        // A journal entry of another kind is never a deletion.
        config.pending_remote_changes.push(sample_change());
        let drop = legacy_drop_intent();

        assert_eq!(
            config.remote_deletion("origin", &drop.branch),
            Some(drop.clone())
        );
        assert_eq!(config.remote_deletion("upstream", &drop.branch), None);

        config.set_remote_deletion_state(
            "origin",
            &drop.branch,
            RemoteBranchDeletionState::Deleting,
        );
        assert_eq!(
            config
                .remote_deletion("origin", &drop.branch)
                .unwrap()
                .state,
            RemoteBranchDeletionState::Deleting
        );

        assert!(!config.remove_remote_deletion("upstream", &drop.branch));
        assert!(config.remove_remote_deletion("origin", &drop.branch));
        assert_eq!(config.remote_deletions(), vec![legacy_land_intent()]);

        config.retain_remote_deletions(|deletion| !deletion.is_land());
        assert!(config.remote_deletions().is_empty());
        assert_eq!(config.pending_remote_changes, vec![sample_change()]);
    }

    #[test]
    fn malformed_deletion_is_kept_and_blocks_a_second_deletion_of_its_branch() {
        let drop = legacy_drop_intent();
        let mut malformed = RemoteChange::from(&drop);
        malformed.expected = serde_json::json!({});
        let mut config = Config::default();
        config.pending_remote_changes.push(malformed.clone());

        // Not a readable deletion, but its reason is known.
        assert!(config.remote_deletions().is_empty());
        assert_eq!(config.remote_deletion("origin", &drop.branch), None);
        assert!(config
            .malformed_remote_deletion(&drop.branch)
            .is_some_and(|reason| reason.contains("missing oid")));
        assert_eq!(config.malformed_remote_deletion("other"), None);

        // Present for its branch: neither queue adds a second entry.
        config.queue_remote_branch_deletions([drop.clone()]);
        let mut land = drop.clone();
        land.landed_review = Some(7);
        config.queue_land_branch_deletion(land);
        // And no accessor drops or rewrites it.
        assert!(!config.remove_remote_deletion("origin", &drop.branch));
        config.set_remote_deletion_state(
            "origin",
            &drop.branch,
            RemoteBranchDeletionState::Deleting,
        );
        config.retain_remote_deletions(|_| false);
        assert_eq!(config.pending_remote_changes, vec![malformed]);
    }

    #[test]
    fn deletion_whose_id_is_not_its_branch_is_malformed() {
        let drop = legacy_drop_intent();
        let mut change = RemoteChange::from(&drop);
        change.id = "user/stack--c-9999999".to_string();
        assert!(PendingRemoteBranchDeletion::try_from(&change).is_err());
        let mut config = Config::default();
        config.pending_remote_changes.push(change);
        assert!(config.remote_deletions().is_empty());
        assert!(config
            .malformed_remote_deletion("user/stack--c-9999999")
            .is_some());
    }

    #[test]
    fn global_config_has_no_deletions() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("config.json");
        let mut value = serde_json::json!({"defaults": {"base": "trunk"}});
        value["pending_remote_branch_deletions"] = serde_json::json!([legacy_drop_intent()]);
        // A journal entry of another kind is repository-local too.
        value["pending_remote_changes"] =
            serde_json::json!([RemoteChange::from(&legacy_land_intent()), sample_change()]);
        fs::write(&path, value.to_string()).unwrap();
        // The file really carries deletions in both places, and another kind.
        let parsed: Config = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(parsed.remote_deletions().len(), 2);
        // The legacy array is read into the journal: two deletions, one other.
        assert_eq!(parsed.pending_remote_changes.len(), 3);
        assert!(parsed
            .pending_remote_changes
            .iter()
            .any(|change| change.kind != ChangeKind::RemoteDeletion));

        let loaded = Config::load_global_from(&path).unwrap();
        assert_eq!(loaded.defaults.base.as_deref(), Some("trunk"));
        assert!(loaded.remote_deletions().is_empty());
        assert!(loaded.pending_remote_changes.is_empty());
    }

    #[test]
    fn test_load_with_global_uses_local_when_present() {
        let temp_dir = TempDir::new().unwrap();
        let git_dir = temp_dir.path();

        // Create a local config
        let mut config = Config::default();
        config.defaults.base = Some("develop".to_string());
        config.defaults.sync_draft = true;
        config.save(git_dir).unwrap();

        // Load with global should use local values
        let loaded = Config::load_with_global(git_dir).unwrap();
        assert_eq!(loaded.defaults.base, Some("develop".to_string()));
        assert!(loaded.get_sync_draft());
    }

    #[test]
    fn test_load_with_global_uses_global_or_default_when_no_local_config() {
        let temp_dir = TempDir::new().unwrap();
        let git_dir = temp_dir.path();

        // No local config exists, global may or may not exist
        let expected = Config::load_global()
            .unwrap_or_default()
            .unwrap_or_default();
        let loaded = Config::load_with_global(git_dir).unwrap();
        assert_eq!(loaded.get_sync_draft(), expected.get_sync_draft());
        assert_eq!(
            loaded.get_sync_update_descriptions(),
            expected.get_sync_update_descriptions()
        );
    }
}
