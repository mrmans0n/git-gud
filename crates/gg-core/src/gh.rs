//! GitHub CLI (gh) integration
//!
//! Wraps gh subprocess calls for PR management.

use std::process::Command;

use serde::Deserialize;

use crate::error::{GgError, Result};

/// PR state from GitHub
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PrState {
    Open,
    Merged,
    Closed,
    Draft,
}

/// PR information from gh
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
    /// Raw `mergeable` value: `MERGEABLE`, `CONFLICTING`, or `UNKNOWN`.
    pub mergeable_status: Option<String>,
    /// Raw `mergeStateStatus` value (e.g. `CLEAN`, `BEHIND`, `DIRTY`, `UNKNOWN`).
    pub merge_state_status: Option<String>,
    /// Whether auto-merge is enabled (`autoMergeRequest` is non-null).
    pub auto_merge: bool,
    /// The PR's head commit SHA (`headRefOid`).
    pub head_sha: Option<String>,
}

/// The fields needed to display a PR in the review inbox.
#[derive(Debug, Clone)]
pub struct InboxPrSnapshot {
    pub state: PrState,
    pub url: String,
    pub approved: bool,
    pub changes_requested: bool,
    pub mergeable: bool,
    pub ci_status: Option<CiStatus>,
}

/// JSON response from `gh pr view --json`
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
#[allow(dead_code)]
struct GhPrJson {
    number: u64,
    title: String,
    state: String,
    url: String,
    head_ref_name: Option<String>,
    head_ref_oid: Option<String>,
    base_ref_name: Option<String>,
    merge_commit: Option<GhMergeCommit>,
    #[serde(default)]
    is_draft: bool,
    mergeable: Option<String>,
    merge_state_status: Option<String>,
    auto_merge_request: Option<serde_json::Value>,
    #[serde(default)]
    reviews: Vec<GhReview>,
    review_decision: Option<String>,
    #[serde(default)]
    status_check_rollup: Vec<GhStatusCheck>,
}

#[derive(Debug, Deserialize)]
struct GhMergeCommit {
    oid: String,
}

#[derive(Debug, Deserialize)]
#[allow(dead_code)]
struct GhReview {
    state: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GhStatusCheck {
    conclusion: Option<String>,
    status: Option<String>,
    state: Option<String>,
}

/// The error for a failed `gh` mutation: `ProviderRejected` for an explicit
/// refusal, otherwise the unclassified `GgError::Other`.
fn mutation_error(action: &str, output: &std::process::Output) -> GgError {
    crate::provider_error::mutation_failure_error(
        crate::provider::Provider::GitHub,
        action,
        output,
        |stderr| GgError::Other(format!("Failed to {action}: {stderr}")),
    )
}

/// Check if gh is installed
pub fn check_gh_installed() -> Result<()> {
    let output = Command::new("gh").arg("--version").output();

    match output {
        Ok(o) if o.status.success() => Ok(()),
        _ => Err(GgError::Other("gh CLI not installed".to_string())),
    }
}

/// Check if authenticated with GitHub
///
/// Distinguishes between actual auth failures and network errors:
/// - Returns `Ok(())` if authenticated
/// - Returns `Err(GgError::NetworkError(...))` if a network error is detected
/// - Returns `Err(GgError::Other(...))` for actual auth failures
pub fn check_gh_auth() -> Result<()> {
    let output = Command::new("gh").args(["auth", "status"]).output()?;

    if output.status.success() {
        return Ok(());
    }

    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let combined = format!("{} {}", stderr, stdout);

    if crate::error::is_network_error(&combined) {
        return Err(GgError::NetworkError(
            "Could not verify GitHub authentication (network error). Check your connection."
                .to_string(),
        ));
    }

    Err(GgError::Other(
        "Not authenticated with GitHub. Run `gh auth login` first.".to_string(),
    ))
}

/// Get the current GitHub username
pub fn whoami() -> Result<String> {
    let output = Command::new("gh")
        .args(["api", "user", "--jq", ".login"])
        .output()?;

    if !output.status.success() {
        return Err(GgError::Other(
            "Could not determine GitHub username".to_string(),
        ));
    }

    let username = String::from_utf8_lossy(&output.stdout).trim().to_string();

    if username.is_empty() {
        return Err(GgError::Other(
            "Could not determine GitHub username".to_string(),
        ));
    }

    Ok(username)
}

/// Result of creating a PR
#[derive(Debug, Clone)]
pub struct PrCreationResult {
    pub number: u64,
    pub url: String,
}

/// Create a new PR
pub fn create_pr(
    source_branch: &str,
    target_branch: &str,
    title: &str,
    description: &str,
    draft: bool,
) -> Result<PrCreationResult> {
    let mut args = vec![
        "pr",
        "create",
        "--head",
        source_branch,
        "--base",
        target_branch,
        "--title",
        title,
        "--body",
        description,
    ];

    if draft {
        args.push("--draft");
    }

    let output = crate::change_point::run("pr_create", source_branch, || {
        let output = Command::new("gh").args(&args).output()?;
        if !output.status.success() {
            return Err(mutation_error("create PR", &output));
        }
        Ok(output)
    })?;

    // Parse the output to get the PR URL and extract number
    let stdout = String::from_utf8_lossy(&output.stdout);

    // gh outputs a URL like https://github.com/user/repo/pull/123
    for line in stdout.lines() {
        if line.contains("/pull/") {
            let url = line.trim().to_string();
            if let Some(num_str) = line.split("/pull/").nth(1) {
                let num_str = num_str.trim();
                if let Ok(num) = num_str.parse::<u64>() {
                    return Ok(PrCreationResult { number: num, url });
                }
            }
        }
    }

    Err(GgError::Other(
        "Could not parse PR number from gh output".to_string(),
    ))
}

/// View PR information
pub fn view_pr(pr_number: u64) -> Result<PrInfo> {
    let output = Command::new("gh")
        .args([
            "pr",
            "view",
            &pr_number.to_string(),
            "--json",
            "number,title,state,url,headRefName,headRefOid,isDraft,mergeable,mergeStateStatus,autoMergeRequest,reviews,reviewDecision,baseRefName,mergeCommit",
        ])
        .output()?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(GgError::Other(format!(
            "Failed to view PR #{}: {}",
            pr_number, stderr
        )));
    }

    parse_pr_info(&output.stdout)
}

fn parse_pr_info(bytes: &[u8]) -> Result<PrInfo> {
    let pr_json: GhPrJson = serde_json::from_slice(bytes)
        .map_err(|e| GgError::Other(format!("Failed to parse PR JSON: {}", e)))?;

    let state = match pr_json.state.to_uppercase().as_str() {
        "MERGED" => PrState::Merged,
        "CLOSED" => PrState::Closed,
        _ if pr_json.is_draft => PrState::Draft,
        _ => PrState::Open,
    };

    let approved = pr_json.review_decision.as_deref() == Some("APPROVED");
    let changes_requested = pr_json.review_decision.as_deref() == Some("CHANGES_REQUESTED");

    let mergeable = pr_json.mergeable.as_deref() == Some("MERGEABLE");

    Ok(PrInfo {
        number: pr_json.number,
        title: pr_json.title,
        state,
        url: pr_json.url,
        head_branch: pr_json.head_ref_name,
        base_branch: pr_json.base_ref_name,
        merge_sha: pr_json.merge_commit.map(|commit| commit.oid),
        draft: pr_json.is_draft,
        approved,
        mergeable,
        changes_requested,
        mergeable_status: pr_json.mergeable,
        merge_state_status: pr_json.merge_state_status,
        auto_merge: pr_json.auto_merge_request.is_some(),
        head_sha: pr_json.head_ref_oid,
    })
}

/// Close a PR without merging.
pub fn close_pr(pr_number: u64) -> Result<()> {
    crate::change_point::run("pr_close", &format!("#{pr_number}"), || {
        let output = Command::new("gh")
            .args(["pr", "close", &pr_number.to_string()])
            .output()?;

        if !output.status.success() {
            return Err(mutation_error(&format!("close PR #{pr_number}"), &output));
        }

        Ok(())
    })
}

/// Alias for view_pr for compatibility
pub fn get_pr_info(pr_number: u64) -> Result<PrInfo> {
    view_pr(pr_number)
}

/// Get all inbox fields for a PR with one `gh pr view` request.
pub fn get_inbox_snapshot(pr_number: u64) -> Result<InboxPrSnapshot> {
    let output = Command::new("gh")
        .args([
            "pr",
            "view",
            &pr_number.to_string(),
            "--json",
            "number,title,state,url,headRefName,isDraft,mergeable,reviewDecision,statusCheckRollup",
        ])
        .output()?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(GgError::Other(format!(
            "Failed to view PR #{}: {}",
            pr_number, stderr
        )));
    }

    parse_inbox_snapshot(&output.stdout)
}

fn parse_inbox_snapshot(bytes: &[u8]) -> Result<InboxPrSnapshot> {
    let pr_json: GhPrJson = serde_json::from_slice(bytes)
        .map_err(|e| GgError::Other(format!("Failed to parse PR JSON: {}", e)))?;

    let state = match pr_json.state.to_uppercase().as_str() {
        "MERGED" => PrState::Merged,
        "CLOSED" => PrState::Closed,
        _ if pr_json.is_draft => PrState::Draft,
        _ => PrState::Open,
    };

    Ok(InboxPrSnapshot {
        state,
        url: pr_json.url,
        approved: matches!(pr_json.review_decision.as_deref(), Some("APPROVED") | None),
        changes_requested: pr_json.review_decision.as_deref() == Some("CHANGES_REQUESTED"),
        mergeable: pr_json.mergeable.as_deref() == Some("MERGEABLE"),
        ci_status: aggregate_status_checks(&pr_json.status_check_rollup),
    })
}

fn aggregate_status_checks(checks: &[GhStatusCheck]) -> Option<CiStatus> {
    if checks.is_empty() {
        return None;
    }

    let mut has_canceled = false;
    let mut has_pending = false;
    let mut has_success = false;

    for check in checks {
        let conclusion = check.conclusion.as_deref().map(str::to_uppercase);
        let status = check.status.as_deref().map(str::to_uppercase);
        let state = check.state.as_deref().map(str::to_uppercase);

        for value in [conclusion.as_deref(), state.as_deref()]
            .into_iter()
            .flatten()
        {
            match value {
                "FAILURE" | "FAILED" | "TIMED_OUT" | "ACTION_REQUIRED" | "ERROR" | "STALE"
                | "STARTUP_FAILURE" => return Some(CiStatus::Failed),
                "CANCELLED" | "CANCELED" => has_canceled = true,
                "EXPECTED" | "PENDING" | "QUEUED" | "IN_PROGRESS" => has_pending = true,
                "SUCCESS" | "NEUTRAL" | "SKIPPED" => has_success = true,
                _ => {}
            }
        }

        if status.as_deref().is_some_and(|value| value != "COMPLETED")
            || (check.state.is_none()
                && check
                    .conclusion
                    .as_deref()
                    .is_none_or(|value| value.trim().is_empty()))
        {
            has_pending = true;
        }
    }

    if has_canceled {
        Some(CiStatus::Canceled)
    } else if has_pending {
        Some(CiStatus::Pending)
    } else if has_success {
        Some(CiStatus::Success)
    } else {
        Some(CiStatus::Unknown)
    }
}

/// Convert an existing PR to draft (GitHub only)
pub fn convert_pr_to_draft(pr_number: u64) -> Result<()> {
    crate::change_point::run("pr_draft", &format!("#{pr_number}"), || {
        let output = Command::new("gh")
            .args(["pr", "ready", "--undo", &pr_number.to_string()])
            .output()?;

        if output.status.success() {
            return Ok(());
        }

        let stderr = String::from_utf8_lossy(&output.stderr);
        // Best-effort: if it's already a draft, gh may still return a non-zero status in some cases.
        if stderr.to_lowercase().contains("already") && stderr.to_lowercase().contains("draft") {
            return Ok(());
        }

        Err(mutation_error(
            &format!("convert PR #{pr_number} to draft"),
            &output,
        ))
    })
}

/// Update PR base branch
pub fn update_pr_base(pr_number: u64, base_branch: &str) -> Result<()> {
    crate::change_point::run("pr_base", &format!("#{pr_number}"), || {
        let output = Command::new("gh")
            .args(["pr", "edit", &pr_number.to_string(), "--base", base_branch])
            .output()?;

        if !output.status.success() {
            let error = mutation_error(&format!("update PR #{pr_number}"), &output);
            return Err(explain_stacked_base_rejection(
                pr_number,
                base_branch,
                error,
            ));
        }

        Ok(())
    })
}

/// GitHub refuses any base change, even a no-op, on a PR linked into a native
/// GitHub stack. Name that cause and the way out alongside GitHub's message,
/// keeping the error's classification.
fn explain_stacked_base_rejection(pr_number: u64, base_branch: &str, error: GgError) -> GgError {
    const STACKED_BASE_REJECTION: &str =
        "Cannot change the base branch because the pull request is part of a stack";
    match error {
        GgError::ProviderRejected { action, message }
            if message.contains(STACKED_BASE_REJECTION) =>
        {
            GgError::ProviderRejected {
                action,
                message: format!(
                    "cannot retarget PR #{pr_number} to {base_branch}: it is linked into a \
                     GitHub stack, which blocks base changes. Unlink it with \
                     `gh stack unstack <stack-number>` (PRs queued for merge or with \
                     auto-merge stay stacked), then retry. GitHub said: {message}"
                ),
            }
        }
        other => other,
    }
}

/// Get PR body text
pub fn get_pr_body(pr_number: u64) -> Result<String> {
    let output = Command::new("gh")
        .args([
            "pr",
            "view",
            &pr_number.to_string(),
            "--json",
            "body",
            "--jq",
            ".body",
        ])
        .output()?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(GgError::Other(format!(
            "Failed to get PR #{} body: {}",
            pr_number, stderr
        )));
    }

    let body = String::from_utf8_lossy(&output.stdout);
    // Strip only the single trailing newline that `gh --jq` appends,
    // preserving any user-authored trailing whitespace.
    let body = body.strip_suffix('\n').unwrap_or(&body).to_string();
    Ok(body)
}

/// Update PR description/body
pub fn update_pr_description(pr_number: u64, description: &str) -> Result<()> {
    crate::change_point::run("pr_body", &format!("#{pr_number}"), || {
        let output = Command::new("gh")
            .args(["pr", "edit", &pr_number.to_string(), "--body", description])
            .output()?;

        if !output.status.success() {
            return Err(mutation_error(
                &format!("update PR #{pr_number} description"),
                &output,
            ));
        }

        Ok(())
    })
}

/// Update PR title
pub fn update_pr_title(pr_number: u64, title: &str) -> Result<()> {
    crate::change_point::run("pr_title", &format!("#{pr_number}"), || {
        let output = Command::new("gh")
            .args(["pr", "edit", &pr_number.to_string(), "--title", title])
            .output()?;

        if !output.status.success() {
            return Err(mutation_error(
                &format!("update PR #{pr_number} title"),
                &output,
            ));
        }

        Ok(())
    })
}

/// Merge a PR
/// Merge a PR only if its head is still `expected_head`
/// (`--match-head-commit`), so a push after validation cannot be merged.
pub fn merge_pr(
    pr_number: u64,
    squash: bool,
    delete_branch: bool,
    admin: bool,
    expected_head: &str,
) -> Result<()> {
    let pr_num_str = pr_number.to_string();
    let mut args = vec![
        "pr",
        "merge",
        &pr_num_str,
        "--match-head-commit",
        expected_head,
    ];

    if squash {
        args.push("--squash");
    } else {
        args.push("--merge");
    }

    if delete_branch {
        args.push("--delete-branch");
    }

    if admin {
        args.push("--admin");
    }

    // `true` when GitHub refused the synchronous merge because the PR is in a
    // native stack: nothing was merged, and the asynchronous endpoint is the
    // next (separately traced) change.
    let refused_as_stacked =
        crate::change_point::run("pr_merge", &format!("#{pr_number}"), || {
            let output = Command::new("gh").args(&args).output()?;

            if !output.status.success() {
                if String::from_utf8_lossy(&output.stderr).contains(STACKED_MERGE_REJECTION) {
                    return Ok(true);
                }
                return Err(mutation_error(&format!("merge PR #{pr_number}"), &output));
            }

            Ok(false)
        })?;

    if refused_as_stacked {
        return merge_pr_async(pr_number, squash, admin, expected_head);
    }
    Ok(())
}

/// What GitHub answers when `gh pr merge` (GraphQL `mergePullRequest`) is used
/// on a PR that belongs to a native stack.
const STACKED_MERGE_REJECTION: &str = "must be merged using the asynchronous merge REST API";

/// Polls of an accepted asynchronous merge before its outcome counts as unknown.
const MERGE_ASYNC_POLLS: u32 = 45;
/// Delay between those polls.
const MERGE_ASYNC_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_secs(2);

/// A `merge-async` request's state, from the `PUT` response or a status read.
#[derive(Debug, Deserialize)]
struct MergeAsyncResponse {
    status: String,
    #[serde(default)]
    details: MergeAsyncDetails,
}

#[derive(Debug, Default, Deserialize)]
struct MergeAsyncDetails {
    #[serde(default)]
    message: Option<String>,
    #[serde(default)]
    uuid: Option<String>,
}

/// Merge `pr_number` with `PUT /repos/{owner}/{repo}/pulls/{n}/merge-async`,
/// the only merge GitHub accepts for a PR in a native stack, and wait for it.
///
/// The request is bound to `expected_head` (`sha`), like `--match-head-commit`.
/// GitHub merges every open PR below this one in the stack along with it; land
/// only merges a PR whose base is the stack base, so none sits below it and
/// the request merges this PR alone. A request GitHub already holds for this
/// PR (409) is adopted, so a rerun after a pending outcome never starts a
/// second merge. `merged` succeeds; `enqueued` (added to a merge queue, which
/// may still reject it) is [`GgError::MergeQueued`], never counted as merged;
/// `failed` is a rejection; a request still pending after the poll budget is
/// [`GgError::MergeStillPending`].
fn merge_pr_async(pr_number: u64, squash: bool, admin: bool, expected_head: &str) -> Result<()> {
    let action = format!("merge PR #{pr_number}");
    let endpoint = format!("repos/{{owner}}/{{repo}}/pulls/{pr_number}/merge-async");
    let sha = format!("sha={expected_head}");
    let method = format!("merge_method={}", if squash { "squash" } else { "merge" });
    let mut args = vec!["api", "-X", "PUT", &endpoint, "-f", &sha, "-f", &method];
    if admin {
        args.extend(["-F", "bypass_rules=true"]);
    }
    // The PUT alone is the change point: once it is accepted the request is
    // pending on GitHub, and the status polls below are reads.
    let response = crate::change_point::run("pr_merge_async", &format!("#{pr_number}"), || {
        let output = Command::new("gh").args(&args).output()?;
        merge_async_accepted(
            output.status.success(),
            &output.stdout,
            &String::from_utf8_lossy(&output.stderr),
        )
        .ok_or_else(|| mutation_error(&action, &output))
    })?;
    follow_merge_async(&action, pr_number, response, merge_async_polls(), |uuid| {
        std::thread::sleep(merge_async_poll_interval());
        let status = Command::new("gh")
            .args([
                "api",
                &format!("repos/{{owner}}/{{repo}}/pulls/{pr_number}/merge-async/{uuid}"),
            ])
            .output()
            .ok()?;
        status
            .status
            .success()
            .then(|| serde_json::from_slice::<MergeAsyncResponse>(&status.stdout).ok())
            .flatten()
    })
}

/// The request to follow from the `merge-async` PUT's answer: the accepted
/// request (202), or the one GitHub already holds for this PR (409).
///
/// Observed live on 2026-12-04 (playground PR #814): a PUT while a request is
/// pending fails with HTTP 409 and the body
/// `{"status":"pending","details":{"message":"A merge request already exists
/// for this pull request.","uuid":"…","merge_method":"squash",
/// "merge_action":"default","expected_head_sha":"…","bypass_rules":false}}`,
/// so that uuid is followed instead of starting another merge. Two PUTs sent
/// at the same moment both got 202 with different uuids, and GitHub still
/// merged the PR once. Only a 409 is adopted: any other failure is classified
/// like every other failed mutation.
fn merge_async_accepted(success: bool, stdout: &[u8], stderr: &str) -> Option<MergeAsyncResponse> {
    let response = serde_json::from_slice::<MergeAsyncResponse>(stdout).ok()?;
    if success || (stderr.contains("HTTP 409") && response.details.uuid.is_some()) {
        Some(response)
    } else {
        None
    }
}

/// Follow an asynchronous merge from its first known state, reading its status
/// (`read_status(uuid)`, which also waits between reads) at most `polls` times.
/// The state after the last read counts too. A failed read keeps the previous
/// state.
fn follow_merge_async(
    action: &str,
    pr_number: u64,
    mut response: MergeAsyncResponse,
    polls: u32,
    mut read_status: impl FnMut(&str) -> Option<MergeAsyncResponse>,
) -> Result<()> {
    let mut reads = 0;
    loop {
        if merge_async_settled(action, pr_number, &response)? {
            return Ok(());
        }
        if reads == polls {
            break;
        }
        let Some(uuid) = response.details.uuid.clone() else {
            break;
        };
        reads += 1;
        if let Some(next) = read_status(&uuid) {
            response = MergeAsyncResponse {
                details: MergeAsyncDetails {
                    uuid: next.details.uuid.or(Some(uuid)),
                    ..next.details
                },
                ..next
            };
        }
    }
    Err(GgError::MergeStillPending(pr_number))
}

/// Whether an asynchronous merge in state `response` is done: `merged` is;
/// `enqueued` (added to a merge queue, not merged yet) is
/// [`GgError::MergeQueued`]; `failed` is a rejection; anything else is still
/// pending.
fn merge_async_settled(
    action: &str,
    pr_number: u64,
    response: &MergeAsyncResponse,
) -> Result<bool> {
    match response.status.as_str() {
        "merged" => Ok(true),
        // In a merge queue, not merged: the queue may still reject it.
        "enqueued" => Err(GgError::MergeQueued(pr_number)),
        "failed" => Err(GgError::ProviderRejected {
            action: action.to_string(),
            message: response
                .details
                .message
                .clone()
                .unwrap_or_else(|| "the asynchronous merge failed".to_string()),
        }),
        _ => Ok(false),
    }
}

fn merge_async_polls() -> u32 {
    #[cfg(debug_assertions)]
    if let Some(polls) = std::env::var("GG_TEST_MERGE_ASYNC_POLLS")
        .ok()
        .and_then(|v| v.parse().ok())
    {
        return polls;
    }
    MERGE_ASYNC_POLLS
}

fn merge_async_poll_interval() -> std::time::Duration {
    #[cfg(debug_assertions)]
    if std::env::var_os("GG_TEST_MERGE_ASYNC_POLLS").is_some() {
        return std::time::Duration::ZERO;
    }
    MERGE_ASYNC_POLL_INTERVAL
}

/// Mark PR as ready for review (convert from draft)
#[allow(dead_code)]
pub fn mark_ready_for_review(pr_number: u64) -> Result<()> {
    crate::change_point::run("pr_ready", &format!("#{pr_number}"), || {
        let output = Command::new("gh")
            .args(["pr", "ready", &pr_number.to_string()])
            .output()?;

        if !output.status.success() {
            return Err(mutation_error(
                &format!("mark PR #{pr_number} as ready"),
                &output,
            ));
        }

        Ok(())
    })
}

/// Approve a PR
#[allow(dead_code)]
pub fn approve_pr(pr_number: u64) -> Result<()> {
    crate::change_point::run("pr_approve", &format!("#{pr_number}"), || {
        let output = Command::new("gh")
            .args(["pr", "review", &pr_number.to_string(), "--approve"])
            .output()?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(GgError::Other(format!(
                "Failed to approve PR #{}: {}",
                pr_number, stderr
            )));
        }

        Ok(())
    })
}

/// Check if PR has required approvals
pub fn check_pr_approved(pr_number: u64) -> Result<bool> {
    let output = Command::new("gh")
        .args([
            "pr",
            "view",
            &pr_number.to_string(),
            "--json",
            "reviewDecision",
            "--jq",
            ".reviewDecision",
        ])
        .output()?;

    if !output.status.success() {
        return Ok(false);
    }

    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    // APPROVED = explicitly approved
    // Empty = no review required (e.g., no branch protection rules requiring review)
    // "" = same as empty
    Ok(stdout == "APPROVED" || stdout.is_empty() || stdout == "null")
}

/// Get CI status for a PR
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(dead_code)]
pub enum CiStatus {
    Pending,
    Running,
    Success,
    Failed,
    Canceled,
    Unknown,
}

pub fn get_pr_ci_status(pr_number: u64) -> Result<CiStatus> {
    let output = Command::new("gh")
        .args([
            "pr",
            "view",
            &pr_number.to_string(),
            "--json",
            "statusCheckRollup",
            "--jq",
            ".statusCheckRollup[].conclusion",
        ])
        .output()?;

    if !output.status.success() {
        return Ok(CiStatus::Unknown);
    }

    let stdout = String::from_utf8_lossy(&output.stdout);

    // Check all conclusions - if any failed, overall is failed
    let mut has_success = false;
    let mut has_pending = false;

    for line in stdout.lines() {
        match line.trim().to_uppercase().as_str() {
            "FAILURE" | "FAILED" => return Ok(CiStatus::Failed),
            "SUCCESS" => has_success = true,
            "PENDING" | "QUEUED" => has_pending = true,
            "CANCELLED" | "CANCELED" => return Ok(CiStatus::Canceled),
            _ => {}
        }
    }

    if has_pending {
        Ok(CiStatus::Pending)
    } else if has_success {
        Ok(CiStatus::Success)
    } else {
        Ok(CiStatus::Unknown)
    }
}

/// List PRs for a specific head branch
/// Returns a list of PR numbers for open PRs with the given head branch
pub fn list_prs_for_branch(branch: &str) -> Result<Vec<u64>> {
    list_open_prs("--head", branch)
}

/// List open PRs whose head branch is `branch`, with author and head SHA.
pub fn list_open_reviews_by_head(branch: &str) -> Result<Vec<crate::provider::ReviewSummary>> {
    let output = Command::new("gh")
        .args([
            "pr",
            "list",
            "--head",
            branch,
            "--state",
            "open",
            "--json",
            "number,url,baseRefName,headRefOid,author",
        ])
        .output()?;
    if !output.status.success() {
        return Err(GgError::Other(format!(
            "Failed to list PRs for branch {}: {}",
            branch,
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    parse_review_summaries(&output.stdout)
}

fn parse_review_summaries(stdout: &[u8]) -> Result<Vec<crate::provider::ReviewSummary>> {
    #[derive(Deserialize)]
    struct Author {
        login: String,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Item {
        number: u64,
        #[serde(default)]
        url: String,
        base_ref_name: String,
        #[serde(default)]
        head_ref_oid: Option<String>,
        author: Author,
    }
    let items: Vec<Item> = serde_json::from_slice(stdout)
        .map_err(|error| GgError::Other(format!("Failed to parse PR list output: {error}")))?;
    Ok(items
        .into_iter()
        .map(|item| crate::provider::ReviewSummary {
            number: item.number,
            url: item.url,
            base: item.base_ref_name,
            head_sha: item.head_ref_oid.filter(|sha| !sha.is_empty()),
            author: item.author.login,
        })
        .collect())
}

/// List open PRs whose base branch is `branch`
pub fn list_prs_targeting_branch(branch: &str) -> Result<Vec<u64>> {
    list_open_prs("--base", branch)
}

fn list_open_prs(branch_flag: &str, branch: &str) -> Result<Vec<u64>> {
    let output = Command::new("gh")
        .args([
            "pr",
            "list",
            branch_flag,
            branch,
            "--json",
            "number",
            "--jq",
            ".[].number",
        ])
        .output()?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(GgError::Other(format!(
            "Failed to list PRs for branch {}: {}",
            branch,
            stderr.trim()
        )));
    }

    parse_open_pr_numbers(&output.stdout)
}

fn parse_open_pr_numbers(stdout: &[u8]) -> Result<Vec<u64>> {
    let stdout = std::str::from_utf8(stdout)
        .map_err(|error| GgError::Other(format!("Failed to parse PR list output: {error}")))?;
    stdout
        .lines()
        .map(str::trim)
        .map(|line| {
            line.parse::<u64>().map_err(|error| {
                GgError::Other(format!("Failed to parse PR number '{line}': {error}"))
            })
        })
        .collect()
}

/// A GitHub issue comment (which includes PR comments on the Conversation tab).
#[derive(Debug, Clone, Deserialize)]
pub struct IssueComment {
    pub id: u64,
    pub body: String,
}

/// List all comments on a PR (issue comments, i.e. Conversation-tab comments).
///
/// Paginates manually (100 per page) because `gh api --paginate` without
/// `--slurp` concatenates raw JSON arrays, which is not valid JSON — parsing
/// would fail as soon as a PR has more than one page of comments. We iterate
/// pages until an empty array comes back.
pub fn list_issue_comments(pr_number: u64) -> Result<Vec<IssueComment>> {
    let mut all = Vec::new();
    let mut page = 1u32;

    loop {
        let endpoint = format!(
            "repos/{{owner}}/{{repo}}/issues/{}/comments?per_page=100&page={}",
            pr_number, page
        );
        let output = Command::new("gh").args(["api", &endpoint]).output()?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(GgError::Other(format!(
                "Failed to list comments for PR #{} (page {}): {}",
                pr_number, page, stderr
            )));
        }

        let stdout = String::from_utf8_lossy(&output.stdout);
        let page_comments: Vec<IssueComment> = serde_json::from_str(&stdout).map_err(|e| {
            GgError::Other(format!(
                "Failed to parse comments JSON for PR #{} (page {}): {}",
                pr_number, page, e
            ))
        })?;

        if page_comments.is_empty() {
            break;
        }
        let full_page = page_comments.len() == 100;
        all.extend(page_comments);
        if !full_page {
            break;
        }
        page += 1;
    }

    Ok(all)
}

/// Post a new comment on a PR.
pub fn create_issue_comment(pr_number: u64, body: &str) -> Result<()> {
    post_issue_comment(pr_number, body).map_err(|failure| failure.error)
}

/// Post a new comment on a PR, telling a refusal by GitHub apart from an
/// unknown outcome. The error is [`create_issue_comment`]'s.
pub(crate) fn post_issue_comment(
    pr_number: u64,
    body: &str,
) -> std::result::Result<(), crate::provider_error::ClassifiedFailure> {
    let endpoint = format!("repos/{{owner}}/{{repo}}/issues/{}/comments", pr_number);
    let rejected = std::cell::Cell::new(false);
    crate::change_point::run("comment_create", &format!("#{pr_number}"), || {
        let output = Command::new("gh")
            .args([
                "api",
                "-X",
                "POST",
                &endpoint,
                "-f",
                &format!("body={}", body),
            ])
            .output()?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            rejected.set(
                crate::provider_error::classify_mutation_failure(
                    crate::provider::Provider::GitHub,
                    output.status.code(),
                    &stderr,
                ) == crate::provider_error::MutationFailure::Rejected,
            );
            return Err(GgError::Other(format!(
                "Failed to create comment on PR #{}: {}",
                pr_number, stderr
            )));
        }
        Ok(())
    })
    .map_err(|error| crate::provider_error::ClassifiedFailure {
        error,
        rejected: rejected.get(),
    })
}

/// Edit an existing PR comment by its comment id.
pub fn update_issue_comment(comment_id: u64, body: &str) -> Result<()> {
    let endpoint = format!("repos/{{owner}}/{{repo}}/issues/comments/{}", comment_id);
    crate::change_point::run("comment_update", &format!("comment-{comment_id}"), || {
        let output = Command::new("gh")
            .args([
                "api",
                "-X",
                "PATCH",
                &endpoint,
                "-f",
                &format!("body={}", body),
            ])
            .output()?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(GgError::Other(format!(
                "Failed to update comment {}: {}",
                comment_id, stderr
            )));
        }
        Ok(())
    })
}

/// Delete a PR comment by its comment id.
pub fn delete_issue_comment(comment_id: u64) -> Result<()> {
    let endpoint = format!("repos/{{owner}}/{{repo}}/issues/comments/{}", comment_id);
    crate::change_point::run("comment_delete", &format!("comment-{comment_id}"), || {
        let output = Command::new("gh")
            .args(["api", "-X", "DELETE", &endpoint])
            .output()?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(GgError::Other(format!(
                "Failed to delete comment {}: {}",
                comment_id, stderr
            )));
        }
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn merge_async(body: &str) -> MergeAsyncResponse {
        serde_json::from_str(body).unwrap()
    }

    const CHILD_CASE_ENV: &str = "GG_TEST_CHILD_CASE";
    const NATIVE_MERGE_CASE: &str = "gh-native-merge";

    /// The child body of [`native_merge_traces_two_change_points`]: a no-op
    /// unless re-executed with its case set, since the change-point trace is
    /// read once per process.
    #[test]
    fn native_merge_child_entry() {
        if std::env::var(CHILD_CASE_ENV).as_deref() != Ok(NATIVE_MERGE_CASE) {
            return;
        }
        merge_pr(7, true, false, false, "abc1234").unwrap();
    }

    /// R7: a native-stack merge is two traced changes. GitHub refuses the
    /// synchronous `gh pr merge` (`pr_merge`), then the `merge-async` PUT is
    /// its own point (`pr_merge_async`); the status poll is a read.
    #[cfg(all(unix, debug_assertions))]
    #[test]
    fn native_merge_traces_two_change_points() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("log");
        let gh = dir.path().join("gh");
        std::fs::write(
            &gh,
            format!(
                r#"#!/bin/sh
echo "$*" >> '{log}'
case "$1 $2 $3" in
  "pr merge 7") echo 'GraphQL: Pull request {STACKED_MERGE_REJECTION}. (mergePullRequest)' >&2; exit 1;;
  "api -X PUT") echo '{{"status":"pending","details":{{"uuid":"u-1"}}}}';;
  *) echo '{{"status":"merged","details":{{"uuid":"u-1"}}}}';;
esac
"#,
                log = log.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755)).unwrap();
        let trace = dir.path().join("trace");
        let path = format!(
            "{}:{}",
            dir.path().display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "gh::tests::native_merge_child_entry",
                "--exact",
                "--nocapture",
            ])
            .env(CHILD_CASE_ENV, NATIVE_MERGE_CASE)
            .env("PATH", path)
            .env("GG_TEST_TRACE_CHANGES", &trace)
            .env("GG_TEST_MERGE_ASYNC_POLLS", "3")
            .env_remove("GG_TEST_CRASH_AT")
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        assert_eq!(
            std::fs::read_to_string(&trace).unwrap(),
            "1\tpr_merge\t#7\toutside\n2\tpr_merge_async\t#7\toutside\n"
        );
        let calls = std::fs::read_to_string(&log).unwrap();
        let calls: Vec<&str> = calls.lines().collect();
        assert_eq!(calls.len(), 3, "{calls:?}");
        assert!(calls[0].starts_with("pr merge 7"), "{calls:?}");
        assert!(calls[1].starts_with("api -X PUT"), "{calls:?}");
        assert!(calls[2].ends_with("/merge-async/u-1"), "{calls:?}");
    }

    /// The 409 body GitHub returned live (2026-12-04, playground PR #814).
    const CONFLICT_409: &str = r#"{"status":"pending","details":{"message":"A merge request already exists for this pull request.","uuid":"5d1f0a52-0000-4000-8000-000000000814","merge_method":"squash","merge_action":"default","expected_head_sha":"0123456789abcdef0123456789abcdef01234567","bypass_rules":false}}"#;

    #[test]
    fn merge_async_adopts_only_an_accepted_request_or_a_409() {
        let accepted = merge_async_accepted(
            true,
            br#"{"status":"pending","details":{"uuid":"u-1"}}"#,
            "",
        );
        assert_eq!(accepted.unwrap().details.uuid.as_deref(), Some("u-1"));
        let conflict = merge_async_accepted(
            false,
            CONFLICT_409.as_bytes(),
            "gh: A merge request already exists for this pull request. (HTTP 409)",
        );
        assert_eq!(
            conflict.unwrap().details.uuid.as_deref(),
            Some("5d1f0a52-0000-4000-8000-000000000814")
        );
        // The same body with another failure is not adopted.
        for stderr in [
            "gh: Server Error (HTTP 500)",
            "gh: Unprocessable (HTTP 422)",
            "",
        ] {
            assert!(merge_async_accepted(false, CONFLICT_409.as_bytes(), stderr).is_none());
        }
        assert!(merge_async_accepted(false, b"{\"message\":\"Conflict\"}", "(HTTP 409)").is_none());
    }

    #[test]
    fn follow_merge_async_accepts_an_immediate_merge_without_polls() {
        let reads = std::cell::Cell::new(0);
        let result = follow_merge_async(
            "merge PR #1",
            1,
            merge_async(r#"{"status":"merged","details":{"uuid":"u-1"}}"#),
            0,
            |_| {
                reads.set(reads.get() + 1);
                None
            },
        );
        assert!(result.is_ok());
        assert_eq!(reads.get(), 0);
    }

    #[test]
    fn follow_merge_async_counts_the_state_after_the_last_poll() {
        let result = follow_merge_async(
            "merge PR #1",
            1,
            merge_async(r#"{"status":"pending","details":{"uuid":"u-1"}}"#),
            1,
            |uuid| {
                assert_eq!(uuid, "u-1");
                Some(merge_async(r#"{"status":"merged","details":{}}"#))
            },
        );
        assert!(result.is_ok(), "{result:?}");
    }

    #[test]
    fn follow_merge_async_still_pending_is_merge_still_pending() {
        let mut reads = 0;
        let result = follow_merge_async(
            "merge PR #7",
            7,
            merge_async(r#"{"status":"pending","details":{"uuid":"u-1"}}"#),
            3,
            |_| {
                reads += 1;
                // A failed read keeps the previous state and uuid.
                (reads != 2).then(|| merge_async(r#"{"status":"pending","details":{}}"#))
            },
        );
        assert_eq!(reads, 3);
        let error = result.unwrap_err();
        assert!(matches!(error, GgError::MergeStillPending(7)));
        assert_eq!(
            error.to_string(),
            "GitHub is still merging PR #7; run `gg land` again — gg follows the pending merge request and does not start a second merge"
        );
    }

    #[test]
    fn merge_async_merged_is_settled() {
        let merged = merge_async(r#"{"status":"merged","details":{"sha":"abc"}}"#);
        assert!(merge_async_settled("merge PR #1", 1, &merged).unwrap());
    }

    #[test]
    fn merge_async_enqueued_is_not_counted_as_merged() {
        // A merge queue may still reject the PR, so it must not count as landed.
        let enqueued = merge_async(r#"{"status":"enqueued","details":{"uuid":"u-1"}}"#);
        assert!(matches!(
            merge_async_settled("merge PR #1", 1, &enqueued),
            Err(GgError::MergeQueued(1))
        ));
        assert!(matches!(
            follow_merge_async("merge PR #1", 1, enqueued, 3, |_| None),
            Err(GgError::MergeQueued(1))
        ));
    }

    #[test]
    fn merge_async_pending_is_not_settled_and_keeps_its_uuid() {
        let pending = merge_async(r#"{"status":"pending","details":{"uuid":"u-1"}}"#);
        assert!(!merge_async_settled("merge PR #1", 1, &pending).unwrap());
        assert_eq!(pending.details.uuid.as_deref(), Some("u-1"));
        // A 409 body for an already enqueued request carries the uuid to follow.
        let conflict = merge_async(
            r#"{"message":"already enqueued","status":"pending","details":{"uuid":"u-2"}}"#,
        );
        assert_eq!(conflict.details.uuid.as_deref(), Some("u-2"));
    }

    #[test]
    fn merge_async_failed_is_a_rejection_with_its_message() {
        let failed =
            merge_async(r#"{"status":"failed","details":{"message":"Head branch was modified"}}"#);
        match merge_async_settled("merge PR #1", 1, &failed) {
            Err(GgError::ProviderRejected { action, message }) => {
                assert_eq!(action, "merge PR #1");
                assert_eq!(message, "Head branch was modified");
            }
            other => panic!("expected a rejection, got {other:?}"),
        }
        let bare = merge_async(r#"{"status":"failed"}"#);
        assert!(matches!(
            merge_async_settled("merge PR #1", 1, &bare),
            Err(GgError::ProviderRejected { message, .. }) if message == "the asynchronous merge failed"
        ));
    }

    #[test]
    fn review_summaries_parse_author_base_and_head() {
        let reviews = parse_review_summaries(
            br#"[{"number":7,"url":"https://x/7","baseRefName":"main","headRefOid":"abc","author":{"login":"me"}}]"#,
        )
        .unwrap();
        assert_eq!(reviews.len(), 1);
        assert_eq!(reviews[0].number, 7);
        assert_eq!(reviews[0].base, "main");
        assert_eq!(reviews[0].head_sha.as_deref(), Some("abc"));
        assert_eq!(reviews[0].author, "me");
        assert!(parse_review_summaries(b"not json").is_err());
    }

    #[test]
    fn open_pr_numbers_reject_malformed_nonempty_output() {
        let error = parse_open_pr_numbers(b"12\nnot-a-pr-number\n").unwrap_err();
        assert!(error.to_string().contains("not-a-pr-number"), "{error}");
    }

    #[test]
    fn open_pr_numbers_reject_whitespace_only_nonempty_output() {
        let error = parse_open_pr_numbers(b"  \n").unwrap_err();
        assert!(error.to_string().contains("PR number"), "{error}");
    }

    fn rejected(message: &str) -> GgError {
        GgError::ProviderRejected {
            action: "update PR #10989".to_string(),
            message: message.to_string(),
        }
    }

    #[test]
    fn stacked_base_rejection_names_unstack_and_keeps_github_message() {
        let error = explain_stacked_base_rejection(
            10989,
            "user/stack--c-1",
            rejected("GraphQL: Cannot change the base branch because the pull request is part of a stack. (updatePullRequest)"),
        );
        assert!(crate::provider_error::is_not_applied(&error), "{error}");
        let message = error.to_string();
        assert!(message.contains("PR #10989"), "{message}");
        assert!(message.contains("user/stack--c-1"), "{message}");
        assert!(message.contains("gh stack unstack"), "{message}");
        assert!(message.contains("GraphQL: Cannot change"), "{message}");
    }

    #[test]
    fn other_base_update_failures_keep_their_error() {
        let other = explain_stacked_base_rejection(41, "main", rejected("HTTP 422"));
        assert_eq!(other.to_string(), rejected("HTTP 422").to_string());
        let unknown = explain_stacked_base_rejection(
            41,
            "main",
            GgError::Other("Failed to update PR #41: HTTP 502".to_string()),
        );
        assert_eq!(unknown.to_string(), "Failed to update PR #41: HTTP 502");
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
        assert_ne!(CiStatus::Success, CiStatus::Failed);
    }

    #[test]
    fn test_pr_info_construction() {
        let info = PrInfo {
            number: 42,
            title: "Test PR".to_string(),
            state: PrState::Open,
            url: "https://github.com/test/repo/pull/42".to_string(),
            head_branch: Some("user/stack--c-abc1234".to_string()),
            base_branch: None,
            merge_sha: None,
            draft: false,
            approved: true,
            mergeable: true,
            changes_requested: false,
            mergeable_status: Some("MERGEABLE".to_string()),
            merge_state_status: Some("CLEAN".to_string()),
            auto_merge: false,
            head_sha: None,
        };
        assert_eq!(info.number, 42);
        assert_eq!(info.title, "Test PR");
        assert_eq!(info.state, PrState::Open);
        assert!(info.approved);
        assert!(info.mergeable);
    }

    #[test]
    fn test_gh_pr_json_deserialization() {
        let json = r#"{
            "number": 123,
            "title": "My PR",
            "state": "OPEN",
            "url": "https://github.com/owner/repo/pull/123",
            "headRefName": "user/stack--c-abc1234",
            "isDraft": false,
            "mergeable": "MERGEABLE",
            "reviews": [{"state": "APPROVED"}]
        }"#;

        let parsed: GhPrJson = serde_json::from_str(json).unwrap();
        assert_eq!(parsed.number, 123);
        assert_eq!(parsed.title, "My PR");
        assert_eq!(parsed.state, "OPEN");
        assert_eq!(
            parsed.head_ref_name.as_deref(),
            Some("user/stack--c-abc1234")
        );
        assert!(!parsed.is_draft);
        assert_eq!(parsed.mergeable, Some("MERGEABLE".to_string()));
        assert_eq!(parsed.reviews.len(), 1);
        assert_eq!(parsed.reviews[0].state, "APPROVED");
    }

    #[test]
    fn pr_info_parses_auto_merge_request_and_merge_state() {
        let info = parse_pr_info(
            br#"{
                "number": 7,
                "title": "Queued PR",
                "state": "OPEN",
                "url": "https://github.com/owner/repo/pull/7",
                "mergeable": "CONFLICTING",
                "mergeStateStatus": "DIRTY",
                "headRefOid": "2222222222222222222222222222222222222222",
                "autoMergeRequest": {"mergeMethod": "MERGE", "enabledAt": "2026-11-17T10:00:00Z"}
            }"#,
        )
        .unwrap();

        assert!(info.auto_merge);
        assert_eq!(info.mergeable_status.as_deref(), Some("CONFLICTING"));
        assert_eq!(info.merge_state_status.as_deref(), Some("DIRTY"));
        assert_eq!(
            info.head_sha.as_deref(),
            Some("2222222222222222222222222222222222222222")
        );
    }

    #[test]
    fn pr_info_treats_null_or_missing_auto_merge_request_as_off() {
        let null_request = parse_pr_info(
            br#"{
                "number": 8,
                "title": "Plain PR",
                "state": "OPEN",
                "url": "https://github.com/owner/repo/pull/8",
                "autoMergeRequest": null
            }"#,
        )
        .unwrap();
        let missing_request = parse_pr_info(
            br#"{
                "number": 9,
                "title": "Older gh",
                "state": "OPEN",
                "url": "https://github.com/owner/repo/pull/9"
            }"#,
        )
        .unwrap();

        assert!(!null_request.auto_merge);
        assert!(!missing_request.auto_merge);
        assert!(missing_request.merge_state_status.is_none());
        assert!(missing_request.head_sha.is_none());
    }

    #[test]
    fn test_gh_pr_json_with_missing_optional_fields() {
        let json = r#"{
            "number": 456,
            "title": "Draft PR",
            "state": "OPEN",
            "url": "https://github.com/owner/repo/pull/456"
        }"#;

        let parsed: GhPrJson = serde_json::from_str(json).unwrap();
        assert_eq!(parsed.number, 456);
        assert!(!parsed.is_draft); // defaults to false
        assert!(parsed.mergeable.is_none());
        assert!(parsed.reviews.is_empty()); // defaults to empty
    }

    #[test]
    fn inbox_snapshot_parses_review_and_ci_from_one_response() {
        let json = br#"{
            "number": 42,
            "title": "Add login",
            "state": "OPEN",
            "url": "https://github.com/acme/app/pull/42",
            "headRefName": "nacho/auth/c-abc1234",
            "isDraft": false,
            "mergeable": "MERGEABLE",
            "reviewDecision": "APPROVED",
            "statusCheckRollup": [
                {"status": "COMPLETED", "conclusion": "SUCCESS"}
            ]
        }"#;

        let snapshot = parse_inbox_snapshot(json).unwrap();
        assert_eq!(snapshot.state, PrState::Open);
        assert!(snapshot.approved);
        assert!(!snapshot.changes_requested);
        assert!(snapshot.mergeable);
        assert_eq!(snapshot.ci_status, Some(CiStatus::Success));
    }

    #[test]
    fn inbox_snapshot_treats_empty_rollup_as_no_ci() {
        let json = br#"{
            "number": 43,
            "title": "No checks",
            "state": "OPEN",
            "url": "https://github.com/acme/app/pull/43",
            "isDraft": false,
            "mergeable": "MERGEABLE",
            "reviewDecision": "CHANGES_REQUESTED",
            "statusCheckRollup": []
        }"#;

        let snapshot = parse_inbox_snapshot(json).unwrap();
        assert!(snapshot.changes_requested);
        assert_eq!(snapshot.ci_status, None);
    }

    #[test]
    fn inbox_snapshot_treats_null_review_decision_as_no_review_required() {
        let json = br#"{
            "number": 44,
            "title": "No required reviews",
            "state": "OPEN",
            "url": "https://github.com/acme/app/pull/44",
            "isDraft": false,
            "mergeable": "MERGEABLE",
            "reviewDecision": null,
            "statusCheckRollup": []
        }"#;

        let snapshot = parse_inbox_snapshot(json).unwrap();
        assert!(snapshot.approved);
        assert!(!snapshot.changes_requested);
    }

    #[test]
    fn inbox_snapshot_aggregates_rollup_statuses_by_priority() {
        let cases = [
            (
                r#"[{"status":"COMPLETED","conclusion":"SUCCESS"},{"status":"COMPLETED","conclusion":"FAILURE"}]"#,
                CiStatus::Failed,
            ),
            (
                r#"[{"status":"COMPLETED","conclusion":"SUCCESS"},{"status":"COMPLETED","conclusion":"CANCELLED"}]"#,
                CiStatus::Canceled,
            ),
            (
                r#"[{"status":"IN_PROGRESS","conclusion":null}]"#,
                CiStatus::Pending,
            ),
            (r#"[{"state":"EXPECTED"}]"#, CiStatus::Pending),
            (
                r#"[{"status":"COMPLETED","state":"ERROR"}]"#,
                CiStatus::Failed,
            ),
            (
                r#"[{"status":"COMPLETED","conclusion":"STARTUP_FAILURE"}]"#,
                CiStatus::Failed,
            ),
            (
                r#"[{"status":"COMPLETED","conclusion":"STALE"}]"#,
                CiStatus::Failed,
            ),
        ];

        for (rollup, expected) in cases {
            let json = format!(
                r#"{{
                    "number": 44,
                    "title": "Checks",
                    "state": "OPEN",
                    "url": "https://github.com/acme/app/pull/44",
                    "isDraft": false,
                    "mergeable": "MERGEABLE",
                    "statusCheckRollup": {}
                }}"#,
                rollup
            );

            let snapshot = parse_inbox_snapshot(json.as_bytes()).unwrap();
            assert_eq!(snapshot.ci_status, Some(expected));
        }
    }

    #[test]
    fn test_pr_creation_result_construction() {
        let result = PrCreationResult {
            number: 42,
            url: "https://github.com/user/repo/pull/42".to_string(),
        };
        assert_eq!(result.number, 42);
        assert_eq!(result.url, "https://github.com/user/repo/pull/42");
    }

    #[test]
    fn test_pr_creation_result_clone() {
        let result = PrCreationResult {
            number: 123,
            url: "https://github.com/test/repo/pull/123".to_string(),
        };
        let cloned = result.clone();
        assert_eq!(cloned.number, 123);
        assert_eq!(cloned.url, "https://github.com/test/repo/pull/123");
    }

    #[test]
    fn test_comment_helpers_exist() {
        // Compile-only test; ensures the new functions are wired up.
        // Real invocations require a live gh CLI and are tested manually / in CI.
        let _: fn(u64) -> Result<Vec<IssueComment>> = list_issue_comments;
        let _: fn(u64, &str) -> Result<()> = create_issue_comment;
        let _: fn(u64, &str) -> Result<()> = update_issue_comment;
        let _: fn(u64) -> Result<()> = delete_issue_comment;
    }

    #[test]
    fn test_issue_comment_deserialization() {
        let json = r#"{"id": 12345, "body": "This is a comment\n<!-- gg:stack-nav -->"}"#;
        let comment: IssueComment = serde_json::from_str(json).expect("should deserialize");
        assert_eq!(comment.id, 12345);
        assert!(comment.body.contains("<!-- gg:stack-nav -->"));
    }

    #[test]
    fn test_issue_comment_list_deserialization() {
        let json = r#"[
            {"id": 1, "body": "first"},
            {"id": 2, "body": "second <!-- gg:stack-nav -->"}
        ]"#;
        let comments: Vec<IssueComment> =
            serde_json::from_str(json).expect("should deserialize list");
        assert_eq!(comments.len(), 2);
        assert_eq!(comments[0].id, 1);
        assert_eq!(comments[1].body, "second <!-- gg:stack-nav -->");
    }
}
