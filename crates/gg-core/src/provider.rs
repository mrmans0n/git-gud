//! Provider abstraction for GitHub and GitLab
//!
//! Provides a unified interface for working with different git hosting providers.

use git2::Repository;

use crate::config::Config;
use crate::error::{GgError, Result};
use crate::gh::{self, CiStatus as GhCiStatus, PrState as GhPrState};
use crate::git;
use crate::glab::{self, AutoMergeResult, CiStatus as GlabCiStatus, MrState as GlabMrState};
use crate::stack_nav;

pub use crate::glab::FailedJob;

/// Handle auth check result with network error fallback.
///
/// On network errors, prints a warning and returns Ok(()) to allow
/// the operation to continue (auth may still be valid, we just can't verify).
fn check_auth_with_network_fallback(result: Result<()>, silent: bool) -> Result<()> {
    match result {
        Ok(()) => Ok(()),
        Err(GgError::NetworkError(msg)) => {
            if !silent {
                eprintln!("{} {}", console::style("Warning:").yellow().bold(), msg);
            }
            Ok(())
        }
        Err(e) => Err(e),
    }
}

/// Supported git hosting providers
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Provider {
    GitHub,
    GitLab,
}

/// Unified PR/MR state across providers
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PrState {
    Open,
    Merged,
    Closed,
    Draft,
}

/// Unified CI status across providers
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CiStatus {
    Pending,
    Running,
    Success,
    Failed,
    Canceled,
    /// Finished without running: GitLab skipped every job (CI rules,
    /// `[ci skip]`). Whether that may merge is the forge's call.
    Skipped,
    Unknown,
}

/// Whether the forge reports that a PR/MR can merge into its target as-is,
/// without rebasing its source branch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BaseMergeability {
    /// The source branch merges cleanly as it is.
    MergesAsIs,
    /// The forge reports conflicts or requires the branch to be rebased/updated.
    NeedsRebase,
    /// The forge is still computing mergeability, or did not report it.
    Unknown,
}

/// Provider-neutral fields needed to display a PR or MR in the review inbox.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InboxSnapshot {
    pub state: PrState,
    pub url: String,
    pub approved: bool,
    pub changes_requested: bool,
    pub mergeable: bool,
    pub ci_status: Option<CiStatus>,
}

/// Unified PR/MR information
#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct PrInfo {
    pub number: u64,
    pub title: String,
    pub state: PrState,
    pub url: String,
    pub head_branch: Option<String>,
    pub base_branch: Option<String>,
    pub merge_sha: Option<String>,
    pub draft: bool,
    pub approved: bool,
    pub mergeable: bool,
    pub changes_requested: bool,
    pub detailed_merge_status: Option<String>,
    /// Whether the forge has a merge queued for this PR/MR (GitHub auto-merge,
    /// GitLab auto-merge or merge train).
    pub auto_merge: bool,
    /// Head commit SHA of the PR/MR source branch, when the forge reports it.
    pub head_sha: Option<String>,
    pub base_mergeability: BaseMergeability,
}

/// One open PR/MR as listed by its source branch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewSummary {
    pub number: u64,
    pub url: String,
    /// Target (base) branch.
    pub base: String,
    /// Head commit SHA, when the forge reports it.
    pub head_sha: Option<String>,
    /// Login of the author.
    pub author: String,
}

/// Result of creating a PR/MR
#[derive(Debug, Clone)]
pub struct PrCreationResult {
    pub number: u64,
    pub url: String,
}

/// A PR/MR comment that git-gud manages (identified by marker).
#[derive(Debug, Clone)]
pub struct ManagedComment {
    pub id: u64,
    pub body: String,
}

impl Provider {
    /// Detect provider from config or repository URL
    ///
    /// Priority:
    /// 1. Config `defaults.provider` if set ("github" or "gitlab")
    /// 2. Auto-detect from remote URL (github.com, gitlab.com)
    pub fn detect(repo: &Repository) -> Result<Self> {
        // Try to load config and check for explicit provider setting
        let common_dir = repo.commondir();
        if let Ok(config) = Config::load_with_global(common_dir) {
            if let Some(provider) = config.defaults.provider.as_deref() {
                return Self::from_name(provider);
            }
        }

        // Fallback to URL-based detection
        match git::detect_remote_provider(repo) {
            Ok(git::RemoteProvider::GitHub) => Ok(Provider::GitHub),
            Ok(git::RemoteProvider::GitLab) => Ok(Provider::GitLab),
            Err(e) => Err(e),
        }
    }

    /// Create provider from string ("github" or "gitlab")
    pub fn from_name(s: &str) -> Result<Self> {
        match s.to_lowercase().as_str() {
            "github" => Ok(Provider::GitHub),
            "gitlab" => Ok(Provider::GitLab),
            _ => Err(GgError::Other(format!(
                "Unknown provider '{}'. Supported: github, gitlab",
                s
            ))),
        }
    }

    /// Convert provider to config string
    #[allow(dead_code)]
    pub fn as_config_str(self) -> &'static str {
        match self {
            Provider::GitHub => "github",
            Provider::GitLab => "gitlab",
        }
    }

    /// Check if CLI tool is installed
    pub fn check_installed(&self) -> Result<()> {
        match self {
            Provider::GitHub => gh::check_gh_installed(),
            Provider::GitLab => glab::check_glab_installed(),
        }
    }

    /// Check if authenticated with provider
    ///
    /// On network errors, prints a warning and returns Ok(()) to allow
    /// the operation to continue (auth may still be valid, we just can't verify).
    pub fn check_auth(&self) -> Result<()> {
        self.check_auth_with_silent(false)
    }

    /// Check if authenticated with provider, optionally suppressing the
    /// recoverable network warning for structured output modes.
    pub fn check_auth_with_silent(&self, silent: bool) -> Result<()> {
        match self {
            Provider::GitHub => check_auth_with_network_fallback(gh::check_gh_auth(), silent),
            Provider::GitLab => check_auth_with_network_fallback(glab::check_glab_auth(), silent),
        }
    }

    /// Get current username
    pub fn whoami(&self) -> Result<String> {
        match self {
            Provider::GitHub => gh::whoami(),
            Provider::GitLab => glab::whoami(),
        }
    }

    /// Create a new PR/MR
    pub fn create_pr(
        &self,
        source_branch: &str,
        target_branch: &str,
        title: &str,
        description: &str,
        draft: bool,
    ) -> Result<PrCreationResult> {
        match self {
            Provider::GitHub => {
                let result =
                    gh::create_pr(source_branch, target_branch, title, description, draft)?;
                Ok(PrCreationResult {
                    number: result.number,
                    url: result.url,
                })
            }
            Provider::GitLab => {
                let result =
                    glab::create_mr(source_branch, target_branch, title, description, draft)?;
                Ok(PrCreationResult {
                    number: result.number,
                    url: result.url,
                })
            }
        }
    }

    /// Get PR/MR information
    pub fn get_pr_info(&self, number: u64) -> Result<PrInfo> {
        match self {
            Provider::GitHub => {
                let info = gh::get_pr_info(number)?;
                Ok(PrInfo {
                    number: info.number,
                    title: info.title,
                    state: convert_gh_state(info.state),
                    url: info.url,
                    head_branch: info.head_branch,
                    base_branch: info.base_branch,
                    merge_sha: info.merge_sha,
                    draft: info.draft,
                    approved: info.approved,
                    mergeable: info.mergeable,
                    changes_requested: info.changes_requested,
                    detailed_merge_status: None,
                    auto_merge: info.auto_merge,
                    head_sha: info.head_sha,
                    base_mergeability: github_base_mergeability(
                        info.mergeable_status.as_deref(),
                        info.merge_state_status.as_deref(),
                    ),
                })
            }
            Provider::GitLab => {
                let info = glab::get_mr_info(number)?;
                Ok(PrInfo {
                    number: info.iid,
                    title: info.title,
                    state: convert_glab_state(info.state),
                    url: info.web_url,
                    head_branch: info.head_branch,
                    base_branch: info.base_branch,
                    merge_sha: info.merge_sha,
                    draft: info.draft,
                    approved: info.approved,
                    mergeable: info.mergeable,
                    changes_requested: info.changes_requested,
                    base_mergeability: gitlab_base_mergeability(
                        info.detailed_merge_status.as_deref(),
                        info.has_conflicts,
                    ),
                    detailed_merge_status: info.detailed_merge_status,
                    auto_merge: info.auto_merge,
                    head_sha: info.head_sha,
                })
            }
        }
    }

    /// Get all inbox fields with the provider's minimal set of remote requests.
    pub fn get_inbox_snapshot(&self, number: u64) -> Result<InboxSnapshot> {
        match self {
            Provider::GitHub => Ok(convert_gh_inbox_snapshot(gh::get_inbox_snapshot(number)?)),
            Provider::GitLab => {
                let (details, approved) = glab::get_inbox_snapshot(number)?;
                Ok(convert_glab_inbox_snapshot(details, approved))
            }
        }
    }

    /// Update PR/MR base/target branch
    pub fn update_pr_base(&self, number: u64, base_branch: &str) -> Result<()> {
        match self {
            Provider::GitHub => gh::update_pr_base(number, base_branch),
            Provider::GitLab => glab::update_mr_target(number, base_branch),
        }
    }

    /// Close a PR/MR without merging.
    pub fn close_pr(&self, number: u64) -> Result<()> {
        match self {
            Provider::GitHub => gh::close_pr(number),
            Provider::GitLab => glab::close_mr(number),
        }
    }

    /// Get PR/MR body text from remote
    pub fn get_pr_body(&self, number: u64) -> Result<String> {
        match self {
            Provider::GitHub => gh::get_pr_body(number),
            Provider::GitLab => glab::get_mr_body(number),
        }
    }

    /// Update PR/MR description/body
    pub fn update_pr_description(&self, number: u64, description: &str) -> Result<()> {
        match self {
            Provider::GitHub => gh::update_pr_description(number, description),
            Provider::GitLab => glab::update_mr_description(number, description),
        }
    }

    /// Find the first comment on a PR/MR that is a git-gud managed nav comment.
    ///
    /// Returns `Ok(None)` if no such comment exists.
    pub fn find_managed_comment(&self, pr_number: u64) -> Result<Option<ManagedComment>> {
        match self {
            Provider::GitHub => {
                let comments = gh::list_issue_comments(pr_number)?;
                Ok(comments
                    .into_iter()
                    .find(|c| stack_nav::is_managed_comment(&c.body))
                    .map(|c| ManagedComment {
                        id: c.id,
                        body: c.body,
                    }))
            }
            Provider::GitLab => {
                let notes = glab::list_mr_notes(pr_number)?;
                Ok(notes
                    .into_iter()
                    .find(|n| stack_nav::is_managed_comment(&n.body))
                    .map(|n| ManagedComment {
                        id: n.id,
                        body: n.body,
                    }))
            }
        }
    }

    /// List the bodies of every comment on a PR/MR.
    pub fn list_pr_comment_bodies(&self, pr_number: u64) -> Result<Vec<String>> {
        match self {
            Provider::GitHub => Ok(gh::list_issue_comments(pr_number)?
                .into_iter()
                .map(|c| c.body)
                .collect()),
            Provider::GitLab => Ok(glab::list_mr_notes(pr_number)?
                .into_iter()
                .map(|n| n.body)
                .collect()),
        }
    }

    /// Create a comment on a PR/MR.
    pub fn create_pr_comment(&self, pr_number: u64, body: &str) -> Result<()> {
        match self {
            Provider::GitHub => gh::create_issue_comment(pr_number, body),
            Provider::GitLab => glab::create_mr_note(pr_number, body),
        }
    }

    /// Post a new comment, telling a refusal by the forge apart from an
    /// unknown outcome. The error is [`Provider::create_pr_comment`]'s.
    pub(crate) fn post_pr_comment(
        &self,
        pr_number: u64,
        body: &str,
    ) -> std::result::Result<(), crate::provider_error::ClassifiedFailure> {
        match self {
            Provider::GitHub => gh::post_issue_comment(pr_number, body),
            Provider::GitLab => glab::post_mr_note(pr_number, body),
        }
    }

    /// Update an existing comment by its id.
    ///
    /// `pr_number` is required for GitLab (notes are per-MR); GitHub ignores it
    /// because issue-comment endpoints address comments by id alone.
    pub fn update_pr_comment(&self, pr_number: u64, comment_id: u64, body: &str) -> Result<()> {
        match self {
            Provider::GitHub => gh::update_issue_comment(comment_id, body),
            Provider::GitLab => glab::update_mr_note(pr_number, comment_id, body),
        }
    }

    /// Delete a comment by its id.
    pub fn delete_pr_comment(&self, pr_number: u64, comment_id: u64) -> Result<()> {
        match self {
            Provider::GitHub => gh::delete_issue_comment(comment_id),
            Provider::GitLab => glab::delete_mr_note(pr_number, comment_id),
        }
    }

    /// Update PR/MR title
    pub fn update_pr_title(&self, number: u64, title: &str) -> Result<()> {
        match self {
            Provider::GitHub => gh::update_pr_title(number, title),
            Provider::GitLab => glab::update_mr_title(number, title),
        }
    }

    /// Merge a PR/MR immediately, but only if its source head is still
    /// `expected_head`. The provider enforces this atomically.
    pub fn merge_pr(
        &self,
        number: u64,
        squash: bool,
        delete_branch: bool,
        admin: bool,
        expected_head: &str,
    ) -> Result<()> {
        match self {
            Provider::GitHub => gh::merge_pr(number, squash, delete_branch, admin, expected_head),
            Provider::GitLab => {
                if admin {
                    eprintln!("⚠ --admin is not supported on GitLab; ignoring flag");
                }
                glab::merge_mr(number, squash, delete_branch, expected_head)
            }
        }
    }

    /// Request auto-merge ("merge when pipeline succeeds").
    ///
    /// GitLab only.
    ///
    /// Returns:
    /// - `Ok(AutoMergeResult::Queued)` if successfully queued for auto-merge
    /// - `Ok(AutoMergeResult::AlreadyQueued)` if already set to auto-merge
    /// - `Err(...)` for other errors or if provider is GitHub
    pub fn auto_merge_pr_when_pipeline_succeeds(
        &self,
        number: u64,
        squash: bool,
        delete_branch: bool,
        expected_head: &str,
    ) -> Result<AutoMergeResult> {
        match self {
            Provider::GitHub => Err(GgError::Other(
                "Auto-merge-on-land is only supported for GitLab".to_string(),
            )),
            Provider::GitLab => glab::auto_merge_mr_when_pipeline_succeeds(
                number,
                squash,
                delete_branch,
                expected_head,
            ),
        }
    }

    /// Check if PR/MR is approved
    pub fn check_pr_approved(&self, number: u64) -> Result<bool> {
        match self {
            Provider::GitHub => gh::check_pr_approved(number),
            Provider::GitLab => glab::check_mr_approved(number),
        }
    }

    /// Get CI status for PR/MR
    pub fn get_pr_ci_status(&self, number: u64) -> Result<CiStatus> {
        match self {
            Provider::GitHub => {
                let status = gh::get_pr_ci_status(number)?;
                Ok(convert_gh_ci_status(status))
            }
            Provider::GitLab => {
                let status = glab::get_mr_ci_status(number)?;
                Ok(convert_glab_ci_status(status))
            }
        }
    }

    /// Get provider name for display
    #[allow(dead_code)]
    pub fn name(&self) -> &'static str {
        match self {
            Provider::GitHub => "GitHub",
            Provider::GitLab => "GitLab",
        }
    }

    /// List PRs/MRs for a specific branch
    /// Returns PR/MR numbers for open PRs/MRs with the given branch as source/head
    pub fn list_prs_for_branch(&self, branch: &str) -> Result<Vec<u64>> {
        match self {
            Provider::GitHub => gh::list_prs_for_branch(branch),
            Provider::GitLab => glab::list_mrs_for_branch(branch),
        }
    }

    /// List open PRs/MRs whose source branch is `branch`, with the fields a
    /// lost review creation is matched on.
    pub fn list_open_reviews_by_head(&self, branch: &str) -> Result<Vec<ReviewSummary>> {
        match self {
            Provider::GitHub => gh::list_open_reviews_by_head(branch),
            Provider::GitLab => glab::list_open_reviews_by_head(branch),
        }
    }

    /// List open PRs/MRs whose base/target is the given branch
    pub fn list_prs_targeting_branch(&self, branch: &str) -> Result<Vec<u64>> {
        match self {
            Provider::GitHub => gh::list_prs_targeting_branch(branch),
            Provider::GitLab => glab::list_mrs_targeting_branch(branch),
        }
    }

    /// Get PR/MR label (PR or MR)
    pub fn pr_label(&self) -> &'static str {
        match self {
            Provider::GitHub => "PR",
            Provider::GitLab => "MR",
        }
    }

    /// Get PR/MR number prefix (# for GitHub, ! for GitLab)
    pub fn pr_number_prefix(&self) -> &'static str {
        match self {
            Provider::GitHub => "#",
            Provider::GitLab => "!",
        }
    }

    /// Read project merge settings (GitLab only).
    /// Returns the defaults for GitHub (no merge trains, no squash option).
    pub fn get_project_merge_settings(&self) -> Result<glab::ProjectMergeSettings> {
        match self {
            Provider::GitHub => Ok(glab::ProjectMergeSettings::default()),
            Provider::GitLab => glab::get_project_merge_settings(),
        }
    }

    /// Add PR/MR to the merge train once its checks pass (GitLab only)
    ///
    /// Returns:
    /// - `Ok(AutoMergeResult::Queued)` if added to, or scheduled for, the merge train
    /// - `Ok(AutoMergeResult::AlreadyQueued)` if already in the merge train
    /// - `Err(...)` for other errors or if provider is GitHub
    pub fn add_to_merge_train(
        &self,
        number: u64,
        squash: bool,
        expected_head: &str,
    ) -> Result<AutoMergeResult> {
        match self {
            Provider::GitHub => Err(GgError::Other(
                "Merge trains are not supported on GitHub".to_string(),
            )),
            Provider::GitLab => glab::add_to_merge_train(number, squash, expected_head),
        }
    }

    /// Get merge train status (GitLab only)
    /// Returns None for GitHub (not supported)
    pub fn get_merge_train_status(
        &self,
        number: u64,
        target_branch: &str,
    ) -> Result<Option<glab::MergeTrainInfo>> {
        match self {
            Provider::GitHub => Ok(None),
            Provider::GitLab => Ok(Some(glab::get_merge_train_status(number, target_branch)?)),
        }
    }

    /// Get failed CI jobs for a PR/MR's head pipeline.
    ///
    /// GitLab only — returns empty vec for GitHub (not yet implemented).
    pub fn get_failed_ci_jobs(&self, number: u64) -> Result<Vec<FailedJob>> {
        match self {
            Provider::GitHub => Ok(vec![]),
            Provider::GitLab => glab::get_mr_failed_ci_jobs(number),
        }
    }
}

// Conversion helpers

/// Classify GitHub's `mergeable` and `mergeStateStatus` values.
fn github_base_mergeability(
    mergeable: Option<&str>,
    merge_state_status: Option<&str>,
) -> BaseMergeability {
    let mergeable = mergeable.map(str::to_ascii_uppercase);
    let merge_state_status = merge_state_status.map(str::to_ascii_uppercase);
    if mergeable.as_deref() == Some("CONFLICTING")
        || matches!(merge_state_status.as_deref(), Some("DIRTY" | "BEHIND"))
    {
        return BaseMergeability::NeedsRebase;
    }
    match (mergeable.as_deref(), merge_state_status.as_deref()) {
        (Some("MERGEABLE"), Some("CLEAN" | "BLOCKED" | "UNSTABLE" | "HAS_HOOKS" | "DRAFT")) => {
            BaseMergeability::MergesAsIs
        }
        _ => BaseMergeability::Unknown,
    }
}

/// Classify GitLab's `detailed_merge_status` and `has_conflicts` values.
///
/// While GitLab is still computing (`checking`, `unchecked`, `preparing`,
/// `approvals_syncing`, or no status) a stale `has_conflicts` is not trusted.
/// Blockers unrelated to the branch contents (approvals, pipelines,
/// discussions) still mean the branch itself merges as-is.
fn gitlab_base_mergeability(
    detailed_merge_status: Option<&str>,
    has_conflicts: bool,
) -> BaseMergeability {
    let Some(status) = detailed_merge_status.map(|s| s.trim().to_ascii_lowercase()) else {
        return BaseMergeability::Unknown;
    };
    match status.as_str() {
        "checking" | "unchecked" | "preparing" | "approvals_syncing" | "" => {
            BaseMergeability::Unknown
        }
        "conflict" | "need_rebase" | "cannot_be_merged" | "cannot_be_merged_recheck" => {
            BaseMergeability::NeedsRebase
        }
        _ if has_conflicts => BaseMergeability::NeedsRebase,
        "mergeable"
        | "not_approved"
        | "ci_still_running"
        | "ci_must_pass"
        | "discussions_not_resolved"
        | "draft_status"
        | "external_status_checks"
        | "jira_association_missing"
        | "merge_time"
        | "requested_changes"
        | "security_policy_violations"
        | "status_checks_must_pass" => BaseMergeability::MergesAsIs,
        _ => BaseMergeability::Unknown,
    }
}

fn convert_gh_state(state: GhPrState) -> PrState {
    match state {
        GhPrState::Open => PrState::Open,
        GhPrState::Merged => PrState::Merged,
        GhPrState::Closed => PrState::Closed,
        GhPrState::Draft => PrState::Draft,
    }
}

fn convert_glab_state(state: GlabMrState) -> PrState {
    match state {
        GlabMrState::Open => PrState::Open,
        GlabMrState::Merged => PrState::Merged,
        GlabMrState::Closed => PrState::Closed,
        GlabMrState::Draft => PrState::Draft,
    }
}

fn convert_gh_ci_status(status: GhCiStatus) -> CiStatus {
    match status {
        GhCiStatus::Pending => CiStatus::Pending,
        GhCiStatus::Running => CiStatus::Running,
        GhCiStatus::Success => CiStatus::Success,
        GhCiStatus::Failed => CiStatus::Failed,
        GhCiStatus::Canceled => CiStatus::Canceled,
        GhCiStatus::Unknown => CiStatus::Unknown,
    }
}

fn convert_glab_ci_status(status: GlabCiStatus) -> CiStatus {
    match status {
        GlabCiStatus::Pending => CiStatus::Pending,
        GlabCiStatus::Running => CiStatus::Running,
        GlabCiStatus::Success => CiStatus::Success,
        GlabCiStatus::Failed => CiStatus::Failed,
        GlabCiStatus::Canceled => CiStatus::Canceled,
        GlabCiStatus::Skipped => CiStatus::Skipped,
        GlabCiStatus::Unknown => CiStatus::Unknown,
    }
}

fn convert_gh_inbox_snapshot(snapshot: gh::InboxPrSnapshot) -> InboxSnapshot {
    InboxSnapshot {
        state: convert_gh_state(snapshot.state),
        url: snapshot.url,
        approved: snapshot.approved,
        changes_requested: snapshot.changes_requested,
        mergeable: snapshot.mergeable,
        ci_status: snapshot.ci_status.map(convert_gh_ci_status),
    }
}

fn convert_glab_inbox_snapshot(details: glab::InboxMrDetails, approved: bool) -> InboxSnapshot {
    InboxSnapshot {
        state: convert_glab_state(details.state),
        url: details.web_url,
        approved,
        changes_requested: details.changes_requested,
        mergeable: details.mergeable,
        ci_status: details.ci_status.map(convert_glab_ci_status),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inbox_snapshot_preserves_github_inbox_fields() {
        let snapshot = convert_gh_inbox_snapshot(gh::InboxPrSnapshot {
            state: GhPrState::Open,
            url: "https://github.com/acme/app/pull/42".to_string(),
            approved: true,
            changes_requested: false,
            mergeable: true,
            ci_status: Some(GhCiStatus::Success),
        });

        assert_eq!(snapshot.state, PrState::Open);
        assert_eq!(snapshot.url, "https://github.com/acme/app/pull/42");
        assert!(snapshot.approved);
        assert!(!snapshot.changes_requested);
        assert!(snapshot.mergeable);
        assert_eq!(snapshot.ci_status, Some(CiStatus::Success));
    }

    #[test]
    fn inbox_snapshot_preserves_gitlab_inbox_fields() {
        let snapshot = convert_glab_inbox_snapshot(
            glab::InboxMrDetails {
                state: GlabMrState::Draft,
                web_url: "https://gitlab.com/acme/app/-/merge_requests/52".to_string(),
                mergeable: false,
                changes_requested: false,
                ci_status: None,
            },
            true,
        );

        assert_eq!(snapshot.state, PrState::Draft);
        assert_eq!(
            snapshot.url,
            "https://gitlab.com/acme/app/-/merge_requests/52"
        );
        assert!(snapshot.approved);
        assert!(!snapshot.changes_requested);
        assert!(!snapshot.mergeable);
        assert_eq!(snapshot.ci_status, None);
    }

    #[test]
    fn test_provider_equality() {
        assert_eq!(Provider::GitHub, Provider::GitHub);
        assert_eq!(Provider::GitLab, Provider::GitLab);
        assert_ne!(Provider::GitHub, Provider::GitLab);
    }

    #[test]
    fn test_pr_state_equality() {
        assert_eq!(PrState::Open, PrState::Open);
        assert_eq!(PrState::Merged, PrState::Merged);
        assert_eq!(PrState::Closed, PrState::Closed);
        assert_eq!(PrState::Draft, PrState::Draft);
        assert_ne!(PrState::Open, PrState::Merged);
    }

    #[test]
    fn test_ci_status_equality() {
        assert_eq!(CiStatus::Success, CiStatus::Success);
        assert_eq!(CiStatus::Failed, CiStatus::Failed);
        assert_eq!(CiStatus::Pending, CiStatus::Pending);
        assert_eq!(CiStatus::Running, CiStatus::Running);
        assert_eq!(CiStatus::Canceled, CiStatus::Canceled);
        assert_eq!(CiStatus::Unknown, CiStatus::Unknown);
        assert_ne!(CiStatus::Success, CiStatus::Failed);
    }

    #[test]
    fn test_provider_name() {
        assert_eq!(Provider::GitHub.name(), "GitHub");
        assert_eq!(Provider::GitLab.name(), "GitLab");
    }

    #[test]
    fn test_provider_pr_label() {
        assert_eq!(Provider::GitHub.pr_label(), "PR");
        assert_eq!(Provider::GitLab.pr_label(), "MR");
    }

    #[test]
    fn test_provider_pr_number_prefix() {
        assert_eq!(Provider::GitHub.pr_number_prefix(), "#");
        assert_eq!(Provider::GitLab.pr_number_prefix(), "!");
    }

    #[test]
    fn test_pr_info_construction() {
        let info = PrInfo {
            number: 42,
            title: "Test PR".to_string(),
            state: PrState::Open,
            url: "https://example.com/pr/42".to_string(),
            head_branch: Some("user/stack--c-abc1234".to_string()),
            base_branch: None,
            merge_sha: None,
            draft: false,
            approved: true,
            mergeable: true,
            changes_requested: false,
            detailed_merge_status: None,
            auto_merge: false,
            head_sha: None,
            base_mergeability: BaseMergeability::MergesAsIs,
        };
        assert_eq!(info.number, 42);
        assert_eq!(info.title, "Test PR");
        assert_eq!(info.state, PrState::Open);
        assert_eq!(info.head_branch.as_deref(), Some("user/stack--c-abc1234"));
        assert!(info.approved);
        assert!(info.mergeable);
        assert!(!info.draft);
    }

    #[test]
    fn github_mergeability_merges_as_is_when_mergeable_and_state_known() {
        for state in ["CLEAN", "BLOCKED", "UNSTABLE", "HAS_HOOKS"] {
            assert_eq!(
                github_base_mergeability(Some("MERGEABLE"), Some(state)),
                BaseMergeability::MergesAsIs,
                "{state}"
            );
        }
    }

    #[test]
    fn github_mergeability_needs_rebase_on_conflict_dirty_or_behind() {
        assert_eq!(
            github_base_mergeability(Some("CONFLICTING"), Some("BLOCKED")),
            BaseMergeability::NeedsRebase
        );
        assert_eq!(
            github_base_mergeability(Some("MERGEABLE"), Some("BEHIND")),
            BaseMergeability::NeedsRebase
        );
        assert_eq!(
            github_base_mergeability(Some("UNKNOWN"), Some("DIRTY")),
            BaseMergeability::NeedsRebase
        );
    }

    #[test]
    fn github_mergeability_unknown_while_computing() {
        assert_eq!(
            github_base_mergeability(Some("MERGEABLE"), Some("UNRECOGNIZED")),
            BaseMergeability::Unknown
        );
        assert_eq!(
            github_base_mergeability(Some("UNKNOWN"), Some("UNKNOWN")),
            BaseMergeability::Unknown
        );
        assert_eq!(
            github_base_mergeability(Some("MERGEABLE"), Some("UNKNOWN")),
            BaseMergeability::Unknown
        );
        assert_eq!(
            github_base_mergeability(Some("MERGEABLE"), None),
            BaseMergeability::Unknown
        );
        assert_eq!(
            github_base_mergeability(None, None),
            BaseMergeability::Unknown
        );
    }

    #[test]
    fn gitlab_mergeability_merges_as_is_for_non_branch_blockers() {
        for status in [
            "mergeable",
            "not_approved",
            "ci_still_running",
            "ci_must_pass",
        ] {
            assert_eq!(
                gitlab_base_mergeability(Some(status), false),
                BaseMergeability::MergesAsIs,
                "{status}"
            );
        }
    }

    #[test]
    fn gitlab_mergeability_needs_rebase_on_conflict_or_need_rebase() {
        for status in ["conflict", "need_rebase", "cannot_be_merged"] {
            assert_eq!(
                gitlab_base_mergeability(Some(status), false),
                BaseMergeability::NeedsRebase,
                "{status}"
            );
        }
        assert_eq!(
            gitlab_base_mergeability(Some("mergeable"), true),
            BaseMergeability::NeedsRebase
        );
    }

    #[test]
    fn gitlab_mergeability_unknown_while_checking() {
        assert_eq!(
            gitlab_base_mergeability(Some("unrecognized"), false),
            BaseMergeability::Unknown
        );
        for status in ["checking", "unchecked", "preparing", "approvals_syncing"] {
            assert_eq!(
                gitlab_base_mergeability(Some(status), true),
                BaseMergeability::Unknown,
                "{status}"
            );
        }
        assert_eq!(
            gitlab_base_mergeability(None, false),
            BaseMergeability::Unknown
        );
    }

    #[test]
    fn test_pr_creation_result_construction() {
        let result = PrCreationResult {
            number: 123,
            url: "https://github.com/user/repo/pull/123".to_string(),
        };
        assert_eq!(result.number, 123);
        assert_eq!(result.url, "https://github.com/user/repo/pull/123");
    }

    #[test]
    fn test_pr_creation_result_empty_url() {
        let result = PrCreationResult {
            number: 456,
            url: String::new(),
        };
        assert_eq!(result.number, 456);
        assert!(result.url.is_empty());
    }

    #[test]
    fn test_convert_gh_state() {
        assert_eq!(convert_gh_state(GhPrState::Open), PrState::Open);
        assert_eq!(convert_gh_state(GhPrState::Merged), PrState::Merged);
        assert_eq!(convert_gh_state(GhPrState::Closed), PrState::Closed);
        assert_eq!(convert_gh_state(GhPrState::Draft), PrState::Draft);
    }

    #[test]
    fn test_convert_glab_state() {
        assert_eq!(convert_glab_state(GlabMrState::Open), PrState::Open);
        assert_eq!(convert_glab_state(GlabMrState::Merged), PrState::Merged);
        assert_eq!(convert_glab_state(GlabMrState::Closed), PrState::Closed);
        assert_eq!(convert_glab_state(GlabMrState::Draft), PrState::Draft);
    }

    #[test]
    fn test_convert_gh_ci_status() {
        assert_eq!(convert_gh_ci_status(GhCiStatus::Pending), CiStatus::Pending);
        assert_eq!(convert_gh_ci_status(GhCiStatus::Running), CiStatus::Running);
        assert_eq!(convert_gh_ci_status(GhCiStatus::Success), CiStatus::Success);
        assert_eq!(convert_gh_ci_status(GhCiStatus::Failed), CiStatus::Failed);
        assert_eq!(
            convert_gh_ci_status(GhCiStatus::Canceled),
            CiStatus::Canceled
        );
        assert_eq!(convert_gh_ci_status(GhCiStatus::Unknown), CiStatus::Unknown);
    }

    #[test]
    fn test_convert_glab_ci_status() {
        assert_eq!(
            convert_glab_ci_status(GlabCiStatus::Pending),
            CiStatus::Pending
        );
        assert_eq!(
            convert_glab_ci_status(GlabCiStatus::Running),
            CiStatus::Running
        );
        assert_eq!(
            convert_glab_ci_status(GlabCiStatus::Success),
            CiStatus::Success
        );
        assert_eq!(
            convert_glab_ci_status(GlabCiStatus::Failed),
            CiStatus::Failed
        );
        assert_eq!(
            convert_glab_ci_status(GlabCiStatus::Canceled),
            CiStatus::Canceled
        );
        assert_eq!(
            convert_glab_ci_status(GlabCiStatus::Unknown),
            CiStatus::Unknown
        );
    }

    #[test]
    fn test_provider_from_str() {
        // Valid providers (case-insensitive)
        assert_eq!(Provider::from_name("github").unwrap(), Provider::GitHub);
        assert_eq!(Provider::from_name("GitHub").unwrap(), Provider::GitHub);
        assert_eq!(Provider::from_name("GITHUB").unwrap(), Provider::GitHub);
        assert_eq!(Provider::from_name("gitlab").unwrap(), Provider::GitLab);
        assert_eq!(Provider::from_name("GitLab").unwrap(), Provider::GitLab);
        assert_eq!(Provider::from_name("GITLAB").unwrap(), Provider::GitLab);

        // Invalid providers
        assert!(Provider::from_name("bitbucket").is_err());
        assert!(Provider::from_name("").is_err());
        assert!(Provider::from_name("git").is_err());
    }

    #[test]
    fn test_provider_as_config_str() {
        assert_eq!(Provider::GitHub.as_config_str(), "github");
        assert_eq!(Provider::GitLab.as_config_str(), "gitlab");
    }

    #[test]
    fn test_check_auth_with_network_fallback_returns_ok_on_network_error() {
        let result = check_auth_with_network_fallback(
            Err(GgError::NetworkError(
                "Could not verify authentication (network error)".to_string(),
            )),
            false,
        );
        assert!(result.is_ok(), "NetworkError should be converted to Ok(())");
    }

    #[test]
    fn test_check_auth_with_network_fallback_silent_returns_ok_on_network_error() {
        let result = check_auth_with_network_fallback(
            Err(GgError::NetworkError(
                "Could not verify authentication (network error)".to_string(),
            )),
            true,
        );
        assert!(
            result.is_ok(),
            "silent NetworkError should be converted to Ok(())"
        );
    }

    #[test]
    fn test_check_auth_with_network_fallback_propagates_other_errors() {
        let result = check_auth_with_network_fallback(
            Err(GgError::Other("Not authenticated".to_string())),
            false,
        );
        assert!(result.is_err(), "Non-network errors should propagate");
    }

    #[test]
    fn test_check_auth_with_network_fallback_passes_through_ok() {
        let result = check_auth_with_network_fallback(Ok(()), false);
        assert!(result.is_ok());
    }

    #[test]
    fn test_managed_comment_construction() {
        let comment = ManagedComment {
            id: 99,
            body: "hello\n<!-- gg:stack-nav -->".to_string(),
        };
        assert_eq!(comment.id, 99);
        assert!(comment.body.contains("<!-- gg:stack-nav -->"));
    }
}
