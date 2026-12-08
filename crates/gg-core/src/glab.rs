//! GitLab CLI (glab) integration
//!
//! Wraps glab subprocess calls for MR management.
//! NOTE: This module is kept for future GitLab support but is not currently used.

#![allow(dead_code)]

use std::process::Command;

use serde::Deserialize;

use crate::error::{GgError, Result};

/// MR state from GitLab
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MrState {
    Open,
    Merged,
    Closed,
    Draft,
}

/// MR information from glab
#[derive(Debug, Clone)]
#[allow(dead_code)] // Fields used for display/future features
pub struct MrInfo {
    pub iid: u64,
    pub title: String,
    pub state: MrState,
    pub web_url: String,
    pub head_branch: Option<String>,
    pub base_branch: Option<String>,
    pub merge_sha: Option<String>,
    pub draft: bool,
    pub approved: bool,
    pub mergeable: bool,
    pub changes_requested: bool,
    pub detailed_merge_status: Option<String>,
    /// GitLab's raw `has_conflicts` flag.
    pub has_conflicts: bool,
    /// Whether the MR is set to squash on merge.
    pub squash: bool,
    /// Whether GitLab has auto-merge set (`merge_when_pipeline_succeeds`).
    /// GitLab reports MRs queued on a merge train through the same flag.
    pub auto_merge: bool,
    /// The MR's current head commit SHA (`sha`).
    pub head_sha: Option<String>,
}

/// The fields needed to display an MR in the review inbox.
#[derive(Debug, Clone)]
pub struct InboxMrDetails {
    pub state: MrState,
    pub web_url: String,
    pub mergeable: bool,
    pub changes_requested: bool,
    pub ci_status: Option<CiStatus>,
}

/// JSON response from `glab mr view --json`
#[derive(Debug, Deserialize)]
struct GlabMrJson {
    iid: u64,
    title: String,
    state: String,
    web_url: String,
    source_branch: Option<String>,
    target_branch: Option<String>,
    merge_commit_sha: Option<String>,
    squash_commit_sha: Option<String>,
    draft: Option<bool>,
    work_in_progress: Option<bool>,
    detailed_merge_status: Option<String>,
    has_conflicts: Option<bool>,
    squash: Option<bool>,
    merge_when_pipeline_succeeds: Option<bool>,
    sha: Option<String>,
    head_pipeline: Option<GlabPipelineJson>,
}

#[derive(Debug, Deserialize)]
struct GlabPipelineJson {
    status: Option<String>,
}

/// Check if glab is installed
pub fn check_glab_installed() -> Result<()> {
    let output = Command::new("glab").arg("--version").output();

    match output {
        Ok(o) if o.status.success() => Ok(()),
        _ => Err(GgError::GlabNotInstalled),
    }
}

/// Check if authenticated with GitLab
///
/// Distinguishes between actual auth failures and network errors:
/// - Returns `Ok(())` if authenticated
/// - Returns `Err(GgError::NetworkError(...))` if a network error is detected
/// - Returns `Err(GgError::GlabNotAuthenticated)` for actual auth failures
pub fn check_glab_auth() -> Result<()> {
    let output = Command::new("glab").args(["auth", "status"]).output()?;

    if output.status.success() {
        return Ok(());
    }

    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let combined = format!("{} {}", stderr, stdout);

    if crate::error::is_network_error(&combined) {
        return Err(GgError::NetworkError(
            "Could not verify GitLab authentication (network error). Check your connection."
                .to_string(),
        ));
    }

    Err(GgError::GlabNotAuthenticated)
}

/// Get the current GitLab username
pub fn whoami() -> Result<String> {
    let output = Command::new("glab")
        .args(["auth", "status", "-t"])
        .output()?;

    if !output.status.success() {
        return Err(GgError::GlabNotAuthenticated);
    }

    // Parse output to find username
    // Format: "Logged in to gitlab.com as <username> ..."
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let combined = format!("{}{}", stdout, stderr);

    for line in combined.lines() {
        if line.contains("Logged in") && line.contains(" as ") {
            if let Some(username_part) = line.split(" as ").nth(1) {
                let username = username_part.split_whitespace().next().unwrap_or("");
                if !username.is_empty() {
                    return Ok(username.to_string());
                }
            }
        }
    }

    // Fallback: try `glab api user`
    // Note: We don't use --jq flag as it's not available in all glab versions
    let api_output = Command::new("glab").args(["api", "user"]).output()?;

    if api_output.status.success() {
        let stdout = String::from_utf8_lossy(&api_output.stdout);
        if let Ok(json) = serde_json::from_str::<serde_json::Value>(&stdout) {
            if let Some(username) = json.get("username").and_then(|v| v.as_str()) {
                if !username.is_empty() {
                    return Ok(username.to_string());
                }
            }
        }
    }

    Err(GgError::GlabError(
        "Could not determine GitLab username".to_string(),
    ))
}

/// Result of creating an MR
#[derive(Debug, Clone)]
pub struct MrCreationResult {
    pub number: u64,
    pub url: String,
}

/// The error for a failed `glab` mutation: `ProviderRejected` for an explicit
/// refusal, otherwise the unclassified `GgError::GlabError`.
fn mutation_error(action: &str, output: &std::process::Output) -> GgError {
    crate::provider_error::mutation_failure_error(
        crate::provider::Provider::GitLab,
        action,
        output,
        |stderr| GgError::GlabError(format!("Failed to {action}: {stderr}")),
    )
}

/// Create a new MR
pub fn create_mr(
    source_branch: &str,
    target_branch: &str,
    title: &str,
    description: &str,
    draft: bool,
) -> Result<MrCreationResult> {
    let mut args = vec![
        "mr",
        "create",
        "--source-branch",
        source_branch,
        "--target-branch",
        target_branch,
        "--title",
        title,
        "--description",
        description,
        "--yes", // Skip confirmation
    ];

    if draft {
        args.push("--draft");
    }

    let output = crate::change_point::run("pr_create", source_branch, || {
        let output = Command::new("glab").args(&args).output()?;
        if !output.status.success() {
            return Err(mutation_error("create MR", &output));
        }
        Ok(output)
    })?;

    // Parse the output to get the MR number and URL
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);

    parse_mr_creation_result(&stdout, &stderr)
}

/// Parse MR creation result (number and URL) from glab command output.
///
/// Tries multiple strategies to extract the MR number and URL:
/// 1. Look for URL containing `/merge_requests/N`
/// 2. Look for `!N` pattern (e.g., "Created merge request !123")
/// 3. Look for "MR N" or "merge request N" patterns
/// 4. Last resort: find any number > 0 in the output
fn parse_mr_creation_result(stdout: &str, stderr: &str) -> Result<MrCreationResult> {
    let combined = format!("{} {}", stdout, stderr);

    // First, try to extract URL - it's more reliable and gives us both URL and number
    let url = extract_mr_url(&combined);

    // Try to get number from URL first
    if let Some(ref url_str) = url {
        if let Some(idx) = url_str.find("/merge_requests/") {
            let after = &url_str[idx + "/merge_requests/".len()..];
            let num_str: String = after.chars().take_while(|c| c.is_ascii_digit()).collect();
            if let Ok(num) = num_str.parse::<u64>() {
                if num > 0 {
                    return Ok(MrCreationResult {
                        number: num,
                        url: url_str.clone(),
                    });
                }
            }
        }
    }

    // Fallback: parse number using various strategies
    let number = parse_mr_number_from_output(stdout, stderr)?;

    // If we have a URL, use it; otherwise construct a placeholder
    let final_url = url.unwrap_or_default();

    Ok(MrCreationResult {
        number,
        url: final_url,
    })
}

/// Extract MR URL from glab output
fn extract_mr_url(text: &str) -> Option<String> {
    // Look for URLs containing /merge_requests/
    for word in text.split_whitespace() {
        if word.contains("/merge_requests/")
            && (word.starts_with("http://") || word.starts_with("https://"))
        {
            // Clean up the URL (remove trailing punctuation)
            let url = word.trim_end_matches(|c: char| !c.is_alphanumeric() && c != '/');
            return Some(url.to_string());
        }
    }
    None
}

/// Parse MR number from glab command output.
///
/// Tries multiple strategies to extract the MR number:
/// 1. Look for `!N` pattern (e.g., "Created merge request !123")
/// 2. Look for `/merge_requests/N` in URLs
/// 3. Look for "MR N" or "merge request N" patterns
/// 4. Last resort: find any number > 0 in the output
fn parse_mr_number_from_output(stdout: &str, stderr: &str) -> Result<u64> {
    let combined = format!("{} {}", stdout, stderr);

    // Strategy 1: Look for !N pattern anywhere in output
    for word in combined.split_whitespace() {
        if let Some(stripped) = word.strip_prefix('!') {
            // Strip any trailing punctuation
            let num_str = stripped.trim_end_matches(|c: char| !c.is_ascii_digit());
            if let Ok(num) = num_str.parse::<u64>() {
                if num > 0 {
                    return Ok(num);
                }
            }
        }
    }

    // Strategy 2: Look for /merge_requests/N in URLs
    if let Some(idx) = combined.find("/merge_requests/") {
        let after = &combined[idx + "/merge_requests/".len()..];
        let num_str: String = after.chars().take_while(|c| c.is_ascii_digit()).collect();
        if let Ok(num) = num_str.parse::<u64>() {
            if num > 0 {
                return Ok(num);
            }
        }
    }

    // Strategy 3: Look for any number after "MR" or "merge request" (case insensitive)
    let lower = combined.to_lowercase();
    for pattern in ["mr ", "mr!", "merge request "] {
        if let Some(idx) = lower.find(pattern) {
            let after = &combined[idx + pattern.len()..];
            let num_str: String = after.chars().take_while(|c| c.is_ascii_digit()).collect();
            if let Ok(num) = num_str.parse::<u64>() {
                if num > 0 {
                    return Ok(num);
                }
            }
        }
    }

    // Strategy 4: Last resort - find any number > 0 in the output (likely the MR number)
    for word in combined.split(|c: char| !c.is_ascii_digit()) {
        if !word.is_empty() {
            if let Ok(num) = word.parse::<u64>() {
                if num > 0 {
                    return Ok(num);
                }
            }
        }
    }

    Err(GgError::GlabError(format!(
        "Could not parse MR number from glab output: {}",
        stdout.trim()
    )))
}

/// View MR information
pub fn view_mr(mr_number: u64) -> Result<MrInfo> {
    let output = Command::new("glab")
        .args(["mr", "view", &mr_number.to_string(), "--output", "json"])
        .output()?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(GgError::GlabError(format!(
            "Failed to view MR !{}: {}",
            mr_number, stderr
        )));
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    parse_mr_info(&stdout)
}

fn parse_mr_info(stdout: &str) -> Result<MrInfo> {
    let mr_json: GlabMrJson = serde_json::from_str(stdout)
        .map_err(|e| GgError::GlabError(format!("Failed to parse MR JSON: {}", e)))?;

    let draft = mr_json.draft.unwrap_or(false) || mr_json.work_in_progress.unwrap_or(false);

    let state = match mr_json.state.as_str() {
        "merged" => MrState::Merged,
        "closed" => MrState::Closed,
        _ if draft => MrState::Draft,
        _ => MrState::Open,
    };

    let mergeable = state == MrState::Open && !draft;

    Ok(MrInfo {
        iid: mr_json.iid,
        title: mr_json.title,
        state,
        web_url: mr_json.web_url,
        head_branch: mr_json.source_branch,
        base_branch: mr_json.target_branch,
        merge_sha: mr_json.merge_commit_sha.or(mr_json.squash_commit_sha),
        draft,
        approved: false, // Would need additional API call
        mergeable,
        changes_requested: false, // GitLab doesn't expose this directly
        detailed_merge_status: mr_json.detailed_merge_status,
        has_conflicts: mr_json.has_conflicts.unwrap_or(false),
        squash: mr_json.squash.unwrap_or(false),
        auto_merge: mr_json.merge_when_pipeline_succeeds.unwrap_or(false),
        head_sha: mr_json.sha,
    })
}

/// Close an MR without merging.
pub fn close_mr(mr_number: u64) -> Result<()> {
    crate::change_point::run("pr_close", &format!("#{mr_number}"), || {
        let output = Command::new("glab")
            .args([
                "api",
                "--method",
                "PUT",
                &format!("projects/:id/merge_requests/{}", mr_number),
                "-f",
                "state_event=close",
            ])
            .output()?;

        if !output.status.success() {
            return Err(mutation_error(&format!("close MR !{mr_number}"), &output));
        }

        Ok(())
    })
}

/// Alias for view_mr for compatibility with gh module
pub fn get_mr_info(mr_number: u64) -> Result<MrInfo> {
    view_mr(mr_number)
}

/// Get all inbox fields for an MR with one `glab mr view` request.
///
/// Approval is queried separately because GitLab exposes it from its approvals endpoint.
pub fn get_inbox_snapshot(mr_number: u64) -> Result<(InboxMrDetails, bool)> {
    let output = Command::new("glab")
        .args(["mr", "view", &mr_number.to_string(), "--output", "json"])
        .output()?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(GgError::GlabError(format!(
            "Failed to view MR !{}: {}",
            mr_number, stderr
        )));
    }

    let details = parse_inbox_mr_details(&output.stdout)?;
    let approved = check_mr_approved_strict(mr_number)?;
    Ok((details, approved))
}

fn parse_inbox_mr_details(bytes: &[u8]) -> Result<InboxMrDetails> {
    let mr_json: GlabMrJson = serde_json::from_slice(bytes)
        .map_err(|e| GgError::GlabError(format!("Failed to parse MR JSON: {}", e)))?;

    let draft = mr_json.draft.unwrap_or(false) || mr_json.work_in_progress.unwrap_or(false);
    let state = match mr_json.state.as_str() {
        "merged" => MrState::Merged,
        "closed" => MrState::Closed,
        _ if draft => MrState::Draft,
        _ => MrState::Open,
    };

    let ci_status = mr_json.head_pipeline.map(|pipeline| {
        match pipeline
            .status
            .as_deref()
            .map(str::to_ascii_lowercase)
            .as_deref()
        {
            Some("success") => CiStatus::Success,
            Some("skipped") => CiStatus::Success,
            Some("failed") => CiStatus::Failed,
            Some("pending")
            | Some("created")
            | Some("preparing")
            | Some("waiting_for_resource")
            | Some("scheduled")
            | Some("manual") => CiStatus::Pending,
            Some("running") => CiStatus::Running,
            Some("canceled") | Some("cancelled") => CiStatus::Canceled,
            _ => CiStatus::Unknown,
        }
    });
    let mergeable = state == MrState::Open
        && !draft
        && matches!(mr_json.detailed_merge_status.as_deref(), Some("mergeable"));

    Ok(InboxMrDetails {
        state: state.clone(),
        web_url: mr_json.web_url,
        mergeable,
        changes_requested: false,
        ci_status,
    })
}

/// Update MR target branch
pub fn update_mr_target(mr_number: u64, target_branch: &str) -> Result<()> {
    crate::change_point::run("pr_base", &format!("#{mr_number}"), || {
        let output = Command::new("glab")
            .args([
                "mr",
                "update",
                &mr_number.to_string(),
                "--target-branch",
                target_branch,
            ])
            .output()?;

        if !output.status.success() {
            return Err(mutation_error(&format!("update MR !{mr_number}"), &output));
        }

        Ok(())
    })
}

/// JSON response for getting MR body only
#[derive(Debug, Deserialize)]
struct GlabMrBodyJson {
    description: Option<String>,
}

/// Get MR description/body text
pub fn get_mr_body(mr_number: u64) -> Result<String> {
    let output = Command::new("glab")
        .args(["mr", "view", &mr_number.to_string(), "--output", "json"])
        .output()?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(GgError::GlabError(format!(
            "Failed to get MR !{} body: {}",
            mr_number, stderr
        )));
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let mr_json: GlabMrBodyJson = serde_json::from_str(&stdout)
        .map_err(|e| GgError::GlabError(format!("Failed to parse MR JSON: {}", e)))?;

    Ok(mr_json.description.unwrap_or_default())
}

/// Update MR description/body
pub fn update_mr_description(mr_number: u64, description: &str) -> Result<()> {
    crate::change_point::run("pr_body", &format!("#{mr_number}"), || {
        let output = Command::new("glab")
            .args([
                "mr",
                "update",
                &mr_number.to_string(),
                "--description",
                description,
            ])
            .output()?;

        if !output.status.success() {
            return Err(mutation_error(
                &format!("update MR !{mr_number} description"),
                &output,
            ));
        }

        Ok(())
    })
}

/// Update MR title
pub fn update_mr_title(mr_number: u64, title: &str) -> Result<()> {
    crate::change_point::run("pr_title", &format!("#{mr_number}"), || {
        let output = Command::new("glab")
            .args(["mr", "update", &mr_number.to_string(), "--title", title])
            .output()?;

        if !output.status.success() {
            return Err(mutation_error(
                &format!("update MR !{mr_number} title"),
                &output,
            ));
        }

        Ok(())
    })
}

/// Disable squash and return GitLab's full updated MR representation.
pub(crate) fn disable_mr_squash(mr_number: u64) -> Result<LandingMergeRequest> {
    let output = crate::change_point::run("mr_squash", &format!("#{mr_number}"), || {
        let output = Command::new("glab")
            .args([
                "api",
                "--method",
                "PUT",
                &format!("projects/:id/merge_requests/{}", mr_number),
                "-f",
                "squash=false",
            ])
            .output()?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(GgError::GlabError(format!(
                "Failed to disable squash for MR !{}: {}",
                mr_number, stderr
            )));
        }
        Ok(output)
    })?;

    serde_json::from_slice(&output.stdout).map_err(|error| {
        GgError::GlabError(format!("Failed to parse updated MR !{mr_number}: {error}"))
    })
}

/// How many times a direct merge is sent while GitLab answers 406, and how long
/// to wait between attempts: `glab mr merge`'s own retry.
const MERGE_ATTEMPTS: u32 = 3;
const MERGE_RETRY_DELAY: std::time::Duration = std::time::Duration::from_secs(6);

/// Merge an MR now, only if its source head is still `expected_head`.
///
/// This calls GitLab's merge API, not `glab mr merge`: glab turns on auto-merge
/// whenever the MR has a pipeline, and then exits 0 with the MR only queued.
/// Without auto-merge, GitLab merges at once or refuses (for example 405 while
/// a pipeline the project requires is still running). Like `glab mr merge`,
/// this refuses an MR whose head pipeline failed or was canceled without
/// sending anything, and resends on GitLab's 406, which it can answer for a
/// moment after a push. An answer whose MR is not merged is an error.
pub fn merge_mr(
    mr_number: u64,
    squash: bool,
    delete_branch: bool,
    expected_head: &str,
) -> Result<()> {
    let mr = read_landing_merge_request(mr_number)?;
    if let Some(status) = head_pipeline_status(&mr).filter(|s| matches!(*s, "failed" | "canceled"))
    {
        return Err(GgError::GlabError(format!(
            "Failed to merge MR !{mr_number}: its head pipeline {status}, and gg does not merge an MR whose pipeline failed or was canceled"
        )));
    }

    let endpoint = format!("projects/:id/merge_requests/{mr_number}/merge");
    let sha = format!("sha={expected_head}");
    let mut args = vec![
        "api",
        "--method",
        "PUT",
        endpoint.as_str(),
        "-f",
        sha.as_str(),
    ];
    // Unset options are left out, as `glab mr merge` did, so GitLab applies
    // the MR's own squash and branch-removal settings.
    if squash {
        args.extend(["-f", "squash=true"]);
    }
    if delete_branch {
        args.extend(["-f", "should_remove_source_branch=true"]);
    }

    let output = crate::change_point::run("pr_merge", &format!("#{mr_number}"), || {
        let mut attempt = 1;
        loop {
            let output = Command::new("glab").args(&args).output()?;
            if output.status.success() {
                return Ok(output);
            }
            if attempt < MERGE_ATTEMPTS && is_not_acceptable(&output) {
                attempt += 1;
                std::thread::sleep(MERGE_RETRY_DELAY);
                continue;
            }
            return Err(mutation_error(&format!("merge MR !{mr_number}"), &output));
        }
    })?;
    require_merged(mr_number, &output.stdout)
}

/// The status of the MR's head pipeline, if it has one.
fn head_pipeline_status(mr: &LandingMergeRequest) -> Option<&str> {
    mr.extra.get("head_pipeline")?.get("status")?.as_str()
}

/// Whether GitLab refused a merge with 406 Not Acceptable.
fn is_not_acceptable(output: &std::process::Output) -> bool {
    regex::Regex::new(r"\b406\b")
        .expect("valid 406 pattern")
        .is_match(&String::from_utf8_lossy(&output.stderr))
}

/// Check GitLab's answer to a merge request: the MR it returns must be merged.
/// A GitLab that accepted the request but did not merge (or an answer gg
/// cannot read) is an error with an unknown outcome, so the caller re-reads
/// the MR.
fn require_merged(mr_number: u64, response: &[u8]) -> Result<()> {
    let mr: serde_json::Value = serde_json::from_slice(response).map_err(|error| {
        GgError::GlabError(format!(
            "Failed to read GitLab's answer to the merge of MR !{mr_number}: {error}"
        ))
    })?;
    let field = |name: &str| mr.get(name).and_then(serde_json::Value::as_str);
    match field("state") {
        Some("merged") => Ok(()),
        state => Err(GgError::GlabError(format!(
            "GitLab answered the merge of MR !{mr_number} but did not merge it (state: {}, merge status: {})",
            state.unwrap_or("unknown"),
            field("detailed_merge_status").unwrap_or("unknown")
        ))),
    }
}

/// Request GitLab to auto-merge an MR when the pipeline succeeds.
///
/// This sets GitLab's "merge when pipeline succeeds" flag via the API.
///
/// Note: this does not wait for the pipeline; it only queues the merge.
///
/// Returns:
/// - `Ok(AutoMergeResult::Queued)` if successfully queued for auto-merge
/// - `Ok(AutoMergeResult::AlreadyQueued)` if already set to auto-merge (HTTP 409)
/// - `Err(...)` for other errors
pub fn auto_merge_mr_when_pipeline_succeeds(
    mr_number: u64,
    squash: bool,
    delete_branch: bool,
    expected_head: &str,
) -> Result<AutoMergeResult> {
    crate::change_point::run("auto_merge", &format!("#{mr_number}"), || {
        let output = Command::new("glab")
            .args([
                "api",
                "--method",
                "PUT",
                &format!("projects/:id/merge_requests/{}/merge", mr_number),
                "-f",
                "merge_when_pipeline_succeeds=true",
                "-f",
                &format!("sha={expected_head}"),
                "-f",
                &format!(
                    "should_remove_source_branch={}",
                    if delete_branch { "true" } else { "false" }
                ),
                "-f",
                &format!("squash={}", if squash { "true" } else { "false" }),
            ])
            .output()?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);

            // Check for HTTP 409 "already set to Auto-Merge" error
            // GitLab CLI returns this when the MR is already queued for auto-merge
            if stderr.contains("409") && stderr.contains("already") && stderr.contains("Auto-Merge")
            {
                return Ok(AutoMergeResult::AlreadyQueued);
            }

            return Err(mutation_error(
                &format!("request auto-merge for MR !{mr_number}"),
                &output,
            ));
        }

        Ok(AutoMergeResult::Queued)
    })
}

/// Check approvals for an MR
pub fn check_mr_approved(mr_number: u64) -> Result<bool> {
    match check_mr_approved_strict(mr_number) {
        Ok(approved) => Ok(approved),
        Err(GgError::GlabError(_)) => Ok(false),
        Err(error) => Err(error),
    }
}

fn check_mr_approved_strict(mr_number: u64) -> Result<bool> {
    // Use glab api to check approvals
    // Note: We don't use --jq flag as it's not available in all glab versions
    let output = Command::new("glab")
        .args([
            "api",
            &format!("projects/:id/merge_requests/{}/approvals", mr_number),
        ])
        .output()?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(GgError::GlabError(format!(
            "Failed to check approvals for MR !{}: {}",
            mr_number, stderr
        )));
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let json: serde_json::Value = serde_json::from_str(&stdout)
        .map_err(|e| GgError::GlabError(format!("Failed to parse MR approvals JSON: {}", e)))?;
    Ok(json
        .get("approved")
        .and_then(|value| value.as_bool())
        .unwrap_or(false))
}

/// Get CI status for an MR
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CiStatus {
    Pending,
    Running,
    Success,
    Failed,
    Canceled,
    /// GitLab skipped every job of the pipeline.
    Skipped,
    Unknown,
}

/// Result of auto-merge or merge train operations
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AutoMergeResult {
    /// Successfully queued for auto-merge
    Queued,
    /// Already queued for auto-merge
    AlreadyQueued,
}

/// Merge train status
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MergeTrainStatus {
    /// MR is idle (not in train)
    Idle,
    /// MR is stale (needs rebase)
    Stale,
    /// MR is fresh (ready to merge)
    Fresh,
    /// MR is currently merging
    Merging,
    /// MR has been merged
    Merged,
    /// MR was skipped from the train
    SkipMerged,
    /// Status unknown or error
    Unknown,
}

impl MergeTrainStatus {
    /// Whether the MR is still on the train waiting to merge.
    pub fn is_active(&self) -> bool {
        matches!(
            self,
            MergeTrainStatus::Stale | MergeTrainStatus::Fresh | MergeTrainStatus::Merging
        )
    }
}

/// Merge train information for an MR
#[derive(Debug, Clone)]
pub struct MergeTrainInfo {
    pub status: MergeTrainStatus,
    pub position: Option<usize>,
    pub pipeline_running: bool,
}

pub fn get_mr_ci_status(mr_number: u64) -> Result<CiStatus> {
    let output = Command::new("glab")
        .args(["mr", "view", &mr_number.to_string(), "--output", "json"])
        .output()?;

    if !output.status.success() {
        return Ok(CiStatus::Unknown);
    }

    Ok(parse_mr_ci_status(&output.stdout))
}

/// CI status of an MR from `glab mr view --output json`: the status of its
/// `head_pipeline`, the pipeline for the MR's current head.
///
/// The response also carries GitLab's older `pipeline` field, which can name a
/// different pipeline, so it is never read. A missing head pipeline, a status
/// gg does not know, or output that does not parse is `Unknown`.
fn parse_mr_ci_status(stdout: &[u8]) -> CiStatus {
    #[derive(Deserialize)]
    struct MrView {
        head_pipeline: Option<GlabPipelineJson>,
    }
    let status = serde_json::from_slice::<MrView>(stdout)
        .ok()
        .and_then(|mr| mr.head_pipeline)
        .and_then(|pipeline| pipeline.status);
    match status.as_deref() {
        Some("success") => CiStatus::Success,
        Some("failed") => CiStatus::Failed,
        Some("running") => CiStatus::Running,
        Some("pending") => CiStatus::Pending,
        Some("canceled") => CiStatus::Canceled,
        Some("skipped") => CiStatus::Skipped,
        _ => CiStatus::Unknown,
    }
}

/// List MRs for a specific source branch
/// Returns a list of MR numbers (iids) for open MRs with the given source branch
pub fn list_mrs_for_branch(branch: &str) -> Result<Vec<u64>> {
    list_open_mrs("--source-branch", branch)
}

/// List open MRs whose source branch is `branch`, with author and head SHA.
pub fn list_open_reviews_by_head(branch: &str) -> Result<Vec<crate::provider::ReviewSummary>> {
    let output = Command::new("glab")
        .args(["mr", "list", "--source-branch", branch, "--output", "json"])
        .output()?;
    ensure_mr_list_succeeded(output.status.success(), &output.stderr, branch)?;
    parse_review_summaries(&output.stdout)
}

fn parse_review_summaries(stdout: &[u8]) -> Result<Vec<crate::provider::ReviewSummary>> {
    #[derive(Deserialize)]
    struct Author {
        username: String,
    }
    #[derive(Deserialize)]
    struct Item {
        iid: u64,
        #[serde(default)]
        web_url: String,
        target_branch: String,
        #[serde(default)]
        state: Option<String>,
        #[serde(default)]
        sha: Option<String>,
        author: Author,
    }
    let items: Vec<Item> = serde_json::from_slice(stdout)
        .map_err(|error| GgError::GlabError(format!("Failed to parse MR list: {error}")))?;
    Ok(items
        .into_iter()
        // `glab mr list` lists open MRs by default; drop anything else it
        // may report.
        .filter(|item| item.state.as_deref().is_none_or(|state| state == "opened"))
        .map(|item| crate::provider::ReviewSummary {
            number: item.iid,
            url: item.web_url,
            base: item.target_branch,
            head_sha: item.sha.filter(|sha| !sha.is_empty()),
            author: item.author.username,
        })
        .collect())
}

/// List open MRs whose target branch is `branch`
pub fn list_mrs_targeting_branch(branch: &str) -> Result<Vec<u64>> {
    list_open_mrs("--target-branch", branch)
}

fn list_open_mrs(branch_flag: &str, branch: &str) -> Result<Vec<u64>> {
    let output = Command::new("glab")
        .args(["mr", "list", branch_flag, branch, "--output", "json"])
        .output()?;

    ensure_mr_list_succeeded(output.status.success(), &output.stderr, branch)?;

    parse_open_mr_numbers(&output.stdout)
}

fn parse_open_mr_numbers(stdout: &[u8]) -> Result<Vec<u64>> {
    #[derive(Deserialize)]
    struct MrListItem {
        iid: u64,
    }

    let mrs: Vec<MrListItem> = serde_json::from_slice(stdout)
        .map_err(|error| GgError::GlabError(format!("Failed to parse MR list: {error}")))?;
    Ok(mrs.into_iter().map(|mr| mr.iid).collect())
}

fn ensure_mr_list_succeeded(success: bool, stderr: &[u8], branch: &str) -> Result<()> {
    if success {
        return Ok(());
    }
    Err(GgError::GlabError(format!(
        "Failed to list MRs for branch {}: {}",
        branch,
        String::from_utf8_lossy(stderr).trim()
    )))
}

/// Project merge settings that affect how gg lands MRs.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProjectMergeSettings {
    /// Whether merge trains are enabled.
    pub merge_trains_enabled: bool,
    /// GitLab `squash_option`: `never`, `always`, `default_on`, or `default_off`.
    pub squash_option: Option<String>,
}

/// Read the current project's merge settings with one `glab api projects/:id` call.
pub fn get_project_merge_settings() -> Result<ProjectMergeSettings> {
    // Note: We don't use --jq flag as it's not available in all glab versions
    let output = Command::new("glab")
        .args(["api", "projects/:id"])
        .output()?;

    if !output.status.success() {
        return Err(GgError::GlabError(format!(
            "Failed to read GitLab project merge settings: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }

    parse_project_merge_settings(&String::from_utf8_lossy(&output.stdout))
}

fn parse_project_merge_settings(stdout: &str) -> Result<ProjectMergeSettings> {
    let json = serde_json::from_str::<serde_json::Value>(stdout).map_err(|error| {
        GgError::GlabError(format!(
            "Failed to parse GitLab project merge settings: {error}"
        ))
    })?;
    let merge_trains_enabled = json
        .get("merge_trains_enabled")
        .and_then(|value| value.as_bool())
        .ok_or_else(|| {
            GgError::GlabError(
                "GitLab project merge settings omitted a boolean merge_trains_enabled value"
                    .to_string(),
            )
        })?;
    Ok(ProjectMergeSettings {
        merge_trains_enabled,
        squash_option: json
            .get("squash_option")
            .and_then(|v| v.as_str())
            .map(str::to_string),
    })
}

#[derive(Clone, Debug, Deserialize)]
pub(crate) struct LandingMergeRequest {
    pub(crate) iid: Option<u64>,
    pub(crate) source_project_id: Option<u64>,
    pub(crate) target_project_id: Option<u64>,
    pub(crate) source_branch: Option<String>,
    pub(crate) sha: Option<String>,
    pub(crate) state: String,
    pub(crate) draft: bool,
    pub(crate) work_in_progress: bool,
    pub(crate) target_branch: String,
    pub(crate) squash: bool,
    pub(crate) detailed_merge_status: Option<String>,
    #[serde(flatten)]
    pub(crate) extra: std::collections::BTreeMap<String, serde_json::Value>,
}

pub(crate) fn read_landing_merge_request(mr_number: u64) -> Result<LandingMergeRequest> {
    let endpoint = format!("projects/:id/merge_requests/{mr_number}");
    let output = Command::new("glab").args(["api", &endpoint]).output()?;
    if !output.status.success() {
        return Err(GgError::GlabError(format!(
            "Failed to view MR !{mr_number}: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    serde_json::from_slice(&output.stdout)
        .map_err(|error| GgError::GlabError(format!("Failed to parse MR !{mr_number}: {error}")))
}

pub(crate) fn validate_landing_merge_request(
    mr_number: u64,
    target_branch: &str,
    mr: &LandingMergeRequest,
) -> Result<()> {
    if mr.state != "opened" {
        return Err(GgError::GlabError(format!(
            "MR !{mr_number} is not open (state: {})",
            mr.state
        )));
    }
    if mr.draft || mr.work_in_progress {
        return Err(GgError::GlabError(format!(
            "MR !{mr_number} is a draft or work in progress"
        )));
    }
    if mr.target_branch != target_branch {
        return Err(GgError::GlabError(format!(
            "MR !{mr_number} targets '{}' instead of '{target_branch}'",
            mr.target_branch
        )));
    }
    Ok(())
}

/// Re-read the GitLab MR state immediately before any landing mutation and
/// return the validated MR so callers can bind the mutation to its identity.
pub(crate) fn validate_mr_before_landing(
    mr_number: u64,
    target_branch: &str,
) -> Result<LandingMergeRequest> {
    let mr = read_landing_merge_request(mr_number)?;
    validate_landing_merge_request(mr_number, target_branch, &mr)?;
    Ok(mr)
}

pub(crate) fn start_mr_pipeline(target_project_id: u64, mr_number: u64) -> Result<u64> {
    let endpoint = format!("projects/{target_project_id}/merge_requests/{mr_number}/pipelines");
    let output = crate::change_point::run("mr_pipeline", &format!("#{mr_number}"), || {
        let output = Command::new("glab")
            .args(["api", "-X", "POST", &endpoint])
            .output()?;
        if !output.status.success() {
            let action = format!("start the required pipeline for MR !{mr_number}");
            return Err(crate::provider_error::mutation_failure_error(
                crate::provider::Provider::GitLab,
                &action,
                &output,
                |stderr| GgError::GlabError(format!("Failed to {action}: {}", stderr.trim())),
            ));
        }
        Ok(output)
    })?;
    let response: serde_json::Value = serde_json::from_slice(&output.stdout).map_err(|error| {
        GgError::GlabError(format!(
            "Failed to parse the started pipeline for MR !{mr_number}: {error}"
        ))
    })?;
    response
        .get("id")
        .and_then(serde_json::Value::as_u64)
        .ok_or_else(|| {
            GgError::GlabError(format!(
                "GitLab returned no pipeline ID after starting MR !{mr_number}"
            ))
        })
}

/// Add an MR to the merge train once its checks pass.
///
/// Sends `auto_merge=true`, so GitLab adds the MR immediately when its pipeline
/// has already succeeded and otherwise marks it "set to be added to the merge
/// train when checks pass". gg therefore does not have to wait for the MR
/// pipeline client-side, and the MR still joins the train if gg exits.
/// `when_pipeline_succeeds` is the pre-17.11 name for the same flag; GitLab
/// ignores whichever parameter it does not know.
///
/// Returns:
/// - `Ok(AutoMergeResult::Queued)` if added to, or scheduled for, the merge train
/// - `Ok(AutoMergeResult::AlreadyQueued)` if already in the merge train (HTTP 409)
/// - `Err(...)` for other errors
pub fn add_to_merge_train(
    mr_number: u64,
    squash: bool,
    expected_head: &str,
) -> Result<AutoMergeResult> {
    crate::change_point::run("train_add", &format!("#{mr_number}"), || {
        let output = Command::new("glab")
            .args([
                "api",
                "-X",
                "POST",
                &format!("projects/:id/merge_trains/merge_requests/{}", mr_number),
                "-f",
                &format!("sha={expected_head}"),
                "-f",
                "auto_merge=true",
                "-f",
                "when_pipeline_succeeds=true",
                "-f",
                &format!("squash={}", squash),
            ])
            .output()?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);

            // Check for HTTP 409 "already set to Auto-Merge" error
            // GitLab returns this when the MR is already in the merge train
            if stderr.contains("409") && stderr.contains("already") && stderr.contains("Auto-Merge")
            {
                return Ok(AutoMergeResult::AlreadyQueued);
            }

            return Err(mutation_error(
                &format!("add MR !{mr_number} to merge train"),
                &output,
            ));
        }

        Ok(AutoMergeResult::Queued)
    })
}

/// A failed CI job with its name, stage, and optional URL
#[derive(Debug, Clone)]
pub struct FailedJob {
    pub name: String,
    pub stage: String,
    pub web_url: Option<String>,
}

/// Get failed CI jobs for an MR's head pipeline.
///
/// Steps:
/// 1. `glab mr view <mr_number> --output json` → extract `head_pipeline.id`
/// 2. `glab api "projects/:id/pipelines/<id>/jobs"` → find jobs with status "failed"
pub fn get_mr_failed_ci_jobs(mr_number: u64) -> Result<Vec<FailedJob>> {
    // Step 1: Get MR details to find the head pipeline ID
    let output = Command::new("glab")
        .args(["mr", "view", &mr_number.to_string(), "--output", "json"])
        .output()?;

    if !output.status.success() {
        return Ok(vec![]);
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let mr_json: serde_json::Value = match serde_json::from_str(&stdout) {
        Ok(v) => v,
        Err(_) => return Ok(vec![]),
    };

    let pipeline_id = mr_json
        .get("head_pipeline")
        .and_then(|p| p.get("id"))
        .and_then(|id| id.as_u64());

    let pipeline_id = match pipeline_id {
        Some(id) => id,
        None => return Ok(vec![]),
    };

    // Step 2: Get jobs for this pipeline
    let jobs_output = Command::new("glab")
        .args([
            "api",
            &format!("projects/:id/pipelines/{}/jobs", pipeline_id),
        ])
        .output()?;

    if !jobs_output.status.success() {
        return Ok(vec![]);
    }

    let jobs_stdout = String::from_utf8_lossy(&jobs_output.stdout);

    #[derive(Deserialize)]
    struct JobJson {
        name: String,
        #[serde(default)]
        stage: String,
        status: String,
        #[serde(default)]
        web_url: Option<String>,
    }

    let jobs: Vec<JobJson> = match serde_json::from_str(&jobs_stdout) {
        Ok(v) => v,
        Err(_) => return Ok(vec![]),
    };

    let failed_jobs = jobs
        .into_iter()
        .filter(|j| j.status == "failed")
        .map(|j| FailedJob {
            name: j.name,
            stage: j.stage,
            web_url: j.web_url,
        })
        .collect();

    Ok(failed_jobs)
}

/// Format failed jobs as a compact string for error messages
pub fn format_failed_jobs(jobs: &[FailedJob]) -> String {
    jobs.iter()
        .map(|j| {
            if j.stage.is_empty() {
                j.name.clone()
            } else {
                format!("{} (stage: {})", j.name, j.stage)
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// Build the `glab api` merge-train endpoint path.
///
/// `scope` can be `"active"`, `"complete"`, or `None` for an unscoped lookup.
/// `sort` controls result ordering — `"asc"` for active (queue positions) and
/// `"desc"` for complete (most recent first, avoids paging through history).
fn merge_train_endpoint(
    target_branch: &str,
    per_page: usize,
    page: usize,
    scope: Option<&str>,
    sort: &str,
) -> String {
    let scope_query = match scope {
        Some(s) => format!("scope={}&", s),
        None => String::new(),
    };
    format!(
        "projects/:id/merge_trains/{}?{}sort={}&per_page={}&page={}",
        target_branch, scope_query, sort, per_page, page
    )
}

/// Build the per-MR merge-train endpoint (GitLab 15.11+).
fn merge_train_mr_endpoint(mr_number: u64) -> String {
    format!("projects/:id/merge_trains/merge_requests/{}", mr_number)
}

/// Run `glab api <endpoint>`. Returns `Ok(None)` on HTTP 404, stdout otherwise.
fn glab_api_get(endpoint: &str, target_branch: &str) -> Result<Option<String>> {
    let output = Command::new("glab").args(["api", endpoint]).output()?;
    if output.status.success() {
        return Ok(Some(String::from_utf8_lossy(&output.stdout).into_owned()));
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    if stderr.contains("404") {
        return Ok(None);
    }
    Err(GgError::GlabError(format!(
        "Failed to query merge train for target branch {}: {}",
        target_branch,
        stderr.trim()
    )))
}

/// Get merge train status for an MR.
///
/// Uses the per-MR endpoint, which is a single call and also surfaces terminal
/// states (`merged`, `skip_merged`). If it 404s (MR not on a train, or GitLab
/// older than 15.11), falls back to scanning the *active* train only. The
/// `complete` history is never scanned: it can have thousands of entries and
/// an MR that was never on a train would page through all of them.
pub fn get_merge_train_status(mr_number: u64, target_branch: &str) -> Result<MergeTrainInfo> {
    lookup_merge_train_status(mr_number, target_branch, &mut |endpoint| {
        glab_api_get(endpoint, target_branch)
    })
}

/// Find the MR's merge-train car. `None` means GitLab shows no car for the MR
/// (neither the per-MR endpoint nor the active train lists it); a car that is
/// still `idle` (waiting for its pipeline) is returned as such.
pub fn find_merge_train_car(mr_number: u64, target_branch: &str) -> Result<Option<MergeTrainInfo>> {
    lookup_merge_train_car(mr_number, target_branch, &mut |endpoint| {
        glab_api_get(endpoint, target_branch)
    })
}

fn lookup_merge_train_status(
    mr_number: u64,
    target_branch: &str,
    fetch: &mut dyn FnMut(&str) -> Result<Option<String>>,
) -> Result<MergeTrainInfo> {
    Ok(
        lookup_merge_train_car(mr_number, target_branch, fetch)?.unwrap_or(MergeTrainInfo {
            status: MergeTrainStatus::Idle,
            position: None,
            pipeline_running: false,
        }),
    )
}

fn lookup_merge_train_car(
    mr_number: u64,
    target_branch: &str,
    fetch: &mut dyn FnMut(&str) -> Result<Option<String>>,
) -> Result<Option<MergeTrainInfo>> {
    const PER_PAGE: usize = 100;

    if let Some(stdout) = fetch(&merge_train_mr_endpoint(mr_number))? {
        if let Ok(entry) = serde_json::from_str::<MergeTrainEntry>(&stdout) {
            if entry.merge_request.iid == mr_number {
                // The per-MR endpoint has no queue position; active scan adds it
                // only for MRs still queued.
                let info = merge_train_info_from_entry(&entry, None);
                if !matches!(
                    info.status,
                    MergeTrainStatus::Merged | MergeTrainStatus::SkipMerged
                ) {
                    if let Some(active) =
                        query_merge_train_active(mr_number, target_branch, PER_PAGE, fetch)?
                    {
                        return Ok(Some(active));
                    }
                }
                return Ok(Some(info));
            }
        }
    }

    query_merge_train_active(mr_number, target_branch, PER_PAGE, fetch)
}

/// Scan the active merge train (small, bounded by queue size) for an MR.
fn query_merge_train_active(
    mr_number: u64,
    target_branch: &str,
    per_page: usize,
    fetch: &mut dyn FnMut(&str) -> Result<Option<String>>,
) -> Result<Option<MergeTrainInfo>> {
    let mut page = 1usize;
    let mut position_offset = 0usize;

    loop {
        let endpoint = merge_train_endpoint(target_branch, per_page, page, Some("active"), "asc");
        let Some(stdout) = fetch(&endpoint)? else {
            break;
        };
        let page_entries = parse_merge_train_page(&stdout);
        if let Some(info) =
            find_mr_in_merge_train_page(mr_number, &page_entries, position_offset, true)
        {
            return Ok(Some(info));
        }
        if page_entries.len() < per_page {
            break;
        }
        position_offset += page_entries.len();
        page += 1;
    }

    Ok(None)
}

#[derive(Deserialize)]
struct MergeTrainEntry {
    merge_request: MergeTrainMr,
    status: String,
    #[serde(default)]
    pipeline: Option<MergeTrainPipeline>,
}

#[derive(Deserialize)]
struct MergeTrainMr {
    iid: u64,
}

#[derive(Deserialize)]
struct MergeTrainPipeline {
    status: String,
}

fn parse_merge_train_page(stdout: &str) -> Vec<MergeTrainEntry> {
    serde_json::from_str(stdout).unwrap_or_default()
}

fn merge_train_info_from_entry(entry: &MergeTrainEntry, position: Option<usize>) -> MergeTrainInfo {
    let status = match entry.status.as_str() {
        "idle" => MergeTrainStatus::Idle,
        "stale" => MergeTrainStatus::Stale,
        "fresh" => MergeTrainStatus::Fresh,
        "merging" => MergeTrainStatus::Merging,
        "merged" => MergeTrainStatus::Merged,
        "skip_merged" => MergeTrainStatus::SkipMerged,
        _ => MergeTrainStatus::Unknown,
    };
    let pipeline_running = entry
        .pipeline
        .as_ref()
        .map(|p| matches!(p.status.as_str(), "running" | "pending"))
        .unwrap_or(false);
    MergeTrainInfo {
        status,
        position,
        pipeline_running,
    }
}

fn find_mr_in_merge_train_page(
    mr_number: u64,
    trains: &[MergeTrainEntry],
    position_offset: usize,
    include_position: bool,
) -> Option<MergeTrainInfo> {
    for (idx, entry) in trains.iter().enumerate() {
        if entry.merge_request.iid == mr_number {
            return Some(merge_train_info_from_entry(
                entry,
                include_position.then_some(position_offset + idx + 1),
            ));
        }
    }

    None
}

/// A GitLab MR note (a discussion entry on the merge request).
#[derive(Debug, Clone, Deserialize)]
pub struct MrNote {
    pub id: u64,
    pub body: String,
}

/// Get the project identifier prefix for `glab api` calls.
///
/// `glab api` expands `:id` to the numeric project ID of the current repo,
/// resolved from the git remote.  This matches the pattern used throughout
/// this file (e.g. `projects/:id/merge_requests/…`).
fn glab_project_prefix() -> &'static str {
    ":id"
}

/// List all notes on an MR.
///
/// Note IDs are needed to update or delete individual notes. Paginates
/// manually (100 per page) until a short page is returned, so MRs with
/// many notes still surface the managed nav note reliably.
pub fn list_mr_notes(mr_iid: u64) -> Result<Vec<MrNote>> {
    let mut all = Vec::new();
    let mut page = 1u32;

    loop {
        let endpoint = format!(
            "projects/{}/merge_requests/{}/notes?per_page=100&page={}",
            glab_project_prefix(),
            mr_iid,
            page
        );
        let output = Command::new("glab").args(["api", &endpoint]).output()?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(GgError::GlabError(format!(
                "Failed to list notes for MR !{} (page {}): {}",
                mr_iid, page, stderr
            )));
        }

        let stdout = String::from_utf8_lossy(&output.stdout);
        let page_notes: Vec<MrNote> = serde_json::from_str(&stdout).map_err(|e| {
            GgError::GlabError(format!(
                "Failed to parse notes JSON for MR !{} (page {}): {}",
                mr_iid, page, e
            ))
        })?;

        if page_notes.is_empty() {
            break;
        }
        let full_page = page_notes.len() == 100;
        all.extend(page_notes);
        if !full_page {
            break;
        }
        page += 1;
    }

    Ok(all)
}

/// Create a new note on an MR.
pub fn create_mr_note(mr_iid: u64, body: &str) -> Result<()> {
    post_mr_note(mr_iid, body).map_err(|failure| failure.error)
}

/// Create a new note on an MR, telling a refusal by GitLab apart from an
/// unknown outcome. The error is [`create_mr_note`]'s.
pub(crate) fn post_mr_note(
    mr_iid: u64,
    body: &str,
) -> std::result::Result<(), crate::provider_error::ClassifiedFailure> {
    let rejected = std::cell::Cell::new(false);
    let endpoint = format!(
        "projects/{}/merge_requests/{}/notes",
        glab_project_prefix(),
        mr_iid
    );
    crate::change_point::run("comment_create", &format!("#{mr_iid}"), || {
        let output = Command::new("glab")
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
                    crate::provider::Provider::GitLab,
                    output.status.code(),
                    &stderr,
                ) == crate::provider_error::MutationFailure::Rejected,
            );
            return Err(GgError::GlabError(format!(
                "Failed to create note on MR !{}: {}",
                mr_iid, stderr
            )));
        }
        Ok(())
    })
    .map_err(|error| crate::provider_error::ClassifiedFailure {
        error,
        rejected: rejected.get(),
    })
}

/// Update an existing note on an MR.
pub fn update_mr_note(mr_iid: u64, note_id: u64, body: &str) -> Result<()> {
    let endpoint = format!(
        "projects/{}/merge_requests/{}/notes/{}",
        glab_project_prefix(),
        mr_iid,
        note_id
    );
    crate::change_point::run("comment_update", &format!("#{mr_iid}"), || {
        let output = Command::new("glab")
            .args([
                "api",
                "-X",
                "PUT",
                &endpoint,
                "-f",
                &format!("body={}", body),
            ])
            .output()?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(GgError::GlabError(format!(
                "Failed to update note {} on MR !{}: {}",
                note_id, mr_iid, stderr
            )));
        }
        Ok(())
    })
}

/// Delete a note from an MR.
pub fn delete_mr_note(mr_iid: u64, note_id: u64) -> Result<()> {
    let endpoint = format!(
        "projects/{}/merge_requests/{}/notes/{}",
        glab_project_prefix(),
        mr_iid,
        note_id
    );
    crate::change_point::run("comment_delete", &format!("#{mr_iid}"), || {
        let output = Command::new("glab")
            .args(["api", "-X", "DELETE", &endpoint])
            .output()?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(GgError::GlabError(format!(
                "Failed to delete note {} on MR !{}: {}",
                note_id, mr_iid, stderr
            )));
        }
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn review_summaries_parse_open_mrs_only() {
        let reviews = parse_review_summaries(
            br#"[{"iid":7,"web_url":"https://x/7","target_branch":"main","state":"opened","sha":"abc","author":{"username":"me"}},
                {"iid":8,"web_url":"https://x/8","target_branch":"main","state":"merged","sha":"def","author":{"username":"me"}}]"#,
        )
        .unwrap();
        assert_eq!(reviews.len(), 1);
        assert_eq!(reviews[0].number, 7);
        assert_eq!(reviews[0].head_sha.as_deref(), Some("abc"));
        assert_eq!(reviews[0].author, "me");
    }

    #[test]
    fn open_mr_list_rejects_nonzero_status_without_stderr() {
        let error = ensure_mr_list_succeeded(false, b"", "stack-branch").unwrap_err();
        assert!(error.to_string().contains("stack-branch"), "{error}");
    }

    #[test]
    fn open_mr_numbers_reject_empty_success_output() {
        let error = parse_open_mr_numbers(b"").unwrap_err();
        assert!(error.to_string().contains("parse MR list"), "{error}");
    }

    #[test]
    fn test_parse_mr_number_exclamation_format() {
        // Standard format: !123
        assert_eq!(
            parse_mr_number_from_output("Created merge request !123", "").unwrap(),
            123
        );
        assert_eq!(
            parse_mr_number_from_output("!456 created", "").unwrap(),
            456
        );
        assert_eq!(
            parse_mr_number_from_output("MR !789 is ready", "").unwrap(),
            789
        );
    }

    #[test]
    fn test_parse_mr_number_exclamation_with_punctuation() {
        // Format with trailing punctuation: !123.
        assert_eq!(
            parse_mr_number_from_output("Created !123.", "").unwrap(),
            123
        );
        assert_eq!(parse_mr_number_from_output("See !456!", "").unwrap(), 456);
        assert_eq!(parse_mr_number_from_output("Done: !789,", "").unwrap(), 789);
    }

    #[test]
    fn test_parse_mr_number_url_format() {
        // URL format
        assert_eq!(
            parse_mr_number_from_output("https://gitlab.com/user/repo/-/merge_requests/123", "")
                .unwrap(),
            123
        );
        assert_eq!(
            parse_mr_number_from_output(
                "View at https://gitlab.example.com/group/project/-/merge_requests/456 for details",
                ""
            )
            .unwrap(),
            456
        );
    }

    #[test]
    fn test_parse_mr_number_mr_prefix() {
        // "MR N" format
        assert_eq!(
            parse_mr_number_from_output("Created MR 123", "").unwrap(),
            123
        );
        assert_eq!(parse_mr_number_from_output("MR!456 done", "").unwrap(), 456);
    }

    #[test]
    fn test_parse_mr_number_merge_request_text() {
        // "merge request N" format
        assert_eq!(
            parse_mr_number_from_output("Created merge request 123 successfully", "").unwrap(),
            123
        );
    }

    #[test]
    fn test_parse_mr_number_from_stderr() {
        // Number in stderr
        assert_eq!(
            parse_mr_number_from_output("", "Created !789").unwrap(),
            789
        );
        assert_eq!(
            parse_mr_number_from_output("Some output", "MR 456 created").unwrap(),
            456
        );
    }

    #[test]
    fn test_parse_mr_number_fallback_to_any_number() {
        // Last resort: any number in output
        assert_eq!(parse_mr_number_from_output("Success: 42", "").unwrap(), 42);
    }

    #[test]
    fn test_parse_mr_number_ignores_zero() {
        // Should not return 0
        assert!(parse_mr_number_from_output("Nothing here", "").is_err());
        // But should find non-zero after zero
        assert_eq!(
            parse_mr_number_from_output("0 errors, created 123", "").unwrap(),
            123
        );
    }

    #[test]
    fn test_parse_mr_number_empty_output() {
        assert!(parse_mr_number_from_output("", "").is_err());
        assert!(parse_mr_number_from_output("   ", "   ").is_err());
    }

    #[test]
    fn test_parse_mr_number_no_numbers() {
        assert!(parse_mr_number_from_output("No numbers here", "none here either").is_err());
    }

    #[test]
    fn test_parse_mr_number_real_glab_output() {
        // Real glab output examples
        assert_eq!(
            parse_mr_number_from_output(
                "Creating merge request for feature-branch into main in user/repo\n\n!42 Feature: Add new thing\nhttps://gitlab.com/user/repo/-/merge_requests/42",
                ""
            ).unwrap(),
            42
        );
    }

    #[test]
    fn test_extract_mr_url_basic() {
        let url = extract_mr_url("https://gitlab.com/user/repo/-/merge_requests/123");
        assert_eq!(
            url,
            Some("https://gitlab.com/user/repo/-/merge_requests/123".to_string())
        );
    }

    #[test]
    fn test_extract_mr_url_with_surrounding_text() {
        let url = extract_mr_url(
            "Created MR at https://gitlab.com/user/repo/-/merge_requests/456 successfully",
        );
        assert_eq!(
            url,
            Some("https://gitlab.com/user/repo/-/merge_requests/456".to_string())
        );
    }

    #[test]
    fn test_extract_mr_url_with_trailing_punctuation() {
        let url = extract_mr_url("See https://gitlab.com/user/repo/-/merge_requests/789.");
        assert_eq!(
            url,
            Some("https://gitlab.com/user/repo/-/merge_requests/789".to_string())
        );
    }

    #[test]
    fn test_extract_mr_url_no_url() {
        let url = extract_mr_url("Created MR !123");
        assert_eq!(url, None);
    }

    #[test]
    fn test_extract_mr_url_http() {
        let url = extract_mr_url("http://gitlab.internal/group/project/-/merge_requests/42");
        assert_eq!(
            url,
            Some("http://gitlab.internal/group/project/-/merge_requests/42".to_string())
        );
    }

    #[test]
    fn test_parse_mr_creation_result_with_url() {
        let result = parse_mr_creation_result(
            "Creating merge request\n\n!42 Feature\nhttps://gitlab.com/user/repo/-/merge_requests/42",
            ""
        ).unwrap();
        assert_eq!(result.number, 42);
        assert_eq!(
            result.url,
            "https://gitlab.com/user/repo/-/merge_requests/42"
        );
    }

    #[test]
    fn test_parse_mr_creation_result_url_only() {
        let result =
            parse_mr_creation_result("https://gitlab.com/user/repo/-/merge_requests/123", "")
                .unwrap();
        assert_eq!(result.number, 123);
        assert_eq!(
            result.url,
            "https://gitlab.com/user/repo/-/merge_requests/123"
        );
    }

    #[test]
    fn test_parse_mr_creation_result_no_url() {
        let result = parse_mr_creation_result("Created MR !789", "").unwrap();
        assert_eq!(result.number, 789);
        assert!(result.url.is_empty());
    }

    #[test]
    fn test_mr_creation_result_construction() {
        let result = MrCreationResult {
            number: 42,
            url: "https://gitlab.com/test/repo/-/merge_requests/42".to_string(),
        };
        assert_eq!(result.number, 42);
        assert_eq!(
            result.url,
            "https://gitlab.com/test/repo/-/merge_requests/42"
        );
    }

    #[test]
    fn test_merge_train_status_equality() {
        assert_eq!(MergeTrainStatus::Idle, MergeTrainStatus::Idle);
        assert_eq!(MergeTrainStatus::Fresh, MergeTrainStatus::Fresh);
        assert_eq!(MergeTrainStatus::Merging, MergeTrainStatus::Merging);
        assert_eq!(MergeTrainStatus::Merged, MergeTrainStatus::Merged);
        assert_ne!(MergeTrainStatus::Idle, MergeTrainStatus::Fresh);
    }

    #[test]
    fn test_merge_train_info_construction() {
        let info = MergeTrainInfo {
            status: MergeTrainStatus::Fresh,
            position: Some(3),
            pipeline_running: true,
        };
        assert_eq!(info.status, MergeTrainStatus::Fresh);
        assert_eq!(info.position, Some(3));
        assert!(info.pipeline_running);
    }

    #[test]
    fn test_merge_train_info_idle() {
        let info = MergeTrainInfo {
            status: MergeTrainStatus::Idle,
            position: None,
            pipeline_running: false,
        };
        assert_eq!(info.status, MergeTrainStatus::Idle);
        assert_eq!(info.position, None);
        assert!(!info.pipeline_running);
    }

    #[test]
    fn merge_train_status_is_active_only_while_on_the_train() {
        assert!(MergeTrainStatus::Stale.is_active());
        assert!(MergeTrainStatus::Fresh.is_active());
        assert!(MergeTrainStatus::Merging.is_active());
        assert!(!MergeTrainStatus::Idle.is_active());
        assert!(!MergeTrainStatus::Merged.is_active());
        assert!(!MergeTrainStatus::SkipMerged.is_active());
        assert!(!MergeTrainStatus::Unknown.is_active());
    }

    #[test]
    fn test_merge_train_info_unknown_for_api_or_status_errors() {
        let info = MergeTrainInfo {
            status: MergeTrainStatus::Unknown,
            position: None,
            pipeline_running: false,
        };
        assert_eq!(info.status, MergeTrainStatus::Unknown);
        assert_eq!(info.position, None);
        assert!(!info.pipeline_running);
    }

    #[test]
    fn test_merge_train_status_all_variants() {
        // Test all status variants can be created and compared
        let statuses = vec![
            MergeTrainStatus::Idle,
            MergeTrainStatus::Stale,
            MergeTrainStatus::Fresh,
            MergeTrainStatus::Merging,
            MergeTrainStatus::Merged,
            MergeTrainStatus::SkipMerged,
            MergeTrainStatus::Unknown,
        ];

        // Each status should equal itself
        for status in &statuses {
            assert_eq!(status, status);
        }

        // Different statuses should not be equal
        assert_ne!(MergeTrainStatus::Fresh, MergeTrainStatus::Merging);
        assert_ne!(MergeTrainStatus::Merged, MergeTrainStatus::SkipMerged);
        assert_ne!(MergeTrainStatus::Unknown, MergeTrainStatus::Idle);
    }

    #[test]
    fn test_merge_train_info_with_position() {
        // Test various positions
        for pos in [1, 5, 10, 100] {
            let info = MergeTrainInfo {
                status: MergeTrainStatus::Fresh,
                position: Some(pos),
                pipeline_running: false,
            };
            assert_eq!(info.position, Some(pos));
        }
    }

    #[test]
    fn test_merge_train_info_pipeline_states() {
        // Pipeline running
        let running = MergeTrainInfo {
            status: MergeTrainStatus::Fresh,
            position: Some(1),
            pipeline_running: true,
        };
        assert!(running.pipeline_running);

        // Pipeline not running
        let not_running = MergeTrainInfo {
            status: MergeTrainStatus::Fresh,
            position: Some(1),
            pipeline_running: false,
        };
        assert!(!not_running.pipeline_running);
    }

    #[test]
    fn test_merge_train_status_debug_format() {
        // Ensure Debug trait works correctly
        let status = MergeTrainStatus::Fresh;
        let debug_str = format!("{:?}", status);
        assert_eq!(debug_str, "Fresh");
    }

    #[test]
    fn test_merge_train_status_clone() {
        let original = MergeTrainStatus::Merging;
        let cloned = original.clone();
        assert_eq!(original, cloned);
    }

    fn fake_fetch<'a>(
        calls: &'a std::cell::RefCell<Vec<String>>,
        mr_body: Option<&'static str>,
    ) -> impl FnMut(&str) -> Result<Option<String>> + 'a {
        move |endpoint: &str| {
            calls.borrow_mut().push(endpoint.to_string());
            if endpoint.contains("merge_requests/") {
                Ok(mr_body.map(String::from))
            } else if endpoint.contains("scope=active") {
                Ok(Some("[]".to_string()))
            } else {
                panic!("unexpected endpoint (history scan?): {endpoint}");
            }
        }
    }

    #[test]
    fn test_status_for_mr_never_on_train_does_not_scan_complete_history() {
        let calls = std::cell::RefCell::new(Vec::new());
        let info = lookup_merge_train_status(42, "main", &mut fake_fetch(&calls, None)).unwrap();
        assert_eq!(info.status, MergeTrainStatus::Idle);
        let calls = calls.borrow();
        assert!(calls.iter().all(|c| !c.contains("scope=complete")));
        assert!(calls.len() <= 2, "too many API calls: {calls:?}");
    }

    #[test]
    fn test_car_lookup_distinguishes_no_car_from_an_idle_car() {
        let calls = std::cell::RefCell::new(Vec::new());
        assert!(
            lookup_merge_train_car(42, "main", &mut fake_fetch(&calls, None))
                .unwrap()
                .is_none()
        );
        let idle = r#"{"merge_request":{"iid":42},"status":"idle"}"#;
        let car = lookup_merge_train_car(42, "main", &mut fake_fetch(&calls, Some(idle)))
            .unwrap()
            .expect("an idle car is a car");
        assert_eq!(car.status, MergeTrainStatus::Idle);
    }

    #[test]
    fn test_status_merged_mr_uses_single_call() {
        let calls = std::cell::RefCell::new(Vec::new());
        let body = r#"{"merge_request":{"iid":42},"status":"merged"}"#;
        let info =
            lookup_merge_train_status(42, "main", &mut fake_fetch(&calls, Some(body))).unwrap();
        assert_eq!(info.status, MergeTrainStatus::Merged);
        assert_eq!(calls.borrow().len(), 1);
    }

    #[test]
    fn test_status_queued_mr_gets_position_from_active_scan() {
        let mut fetch = |endpoint: &str| -> Result<Option<String>> {
            if endpoint.contains("merge_requests/") {
                Ok(Some(
                    r#"{"merge_request":{"iid":42},"status":"fresh"}"#.into(),
                ))
            } else {
                Ok(Some(
                    r#"[{"merge_request":{"iid":7},"status":"fresh"},{"merge_request":{"iid":42},"status":"fresh"}]"#
                        .into(),
                ))
            }
        };
        let info = lookup_merge_train_status(42, "main", &mut fetch).unwrap();
        assert_eq!(info.status, MergeTrainStatus::Fresh);
        assert_eq!(info.position, Some(2));
    }

    #[test]
    fn test_merge_train_page_finds_mr_on_first_page() {
        let entries = parse_merge_train_page(
            r#"[
                {"merge_request":{"iid":8513},"status":"fresh","pipeline":{"status":"running"}},
                {"merge_request":{"iid":8514},"status":"stale","pipeline":{"status":"success"}}
            ]"#,
        );

        let info = find_mr_in_merge_train_page(8513, &entries, 0, true).unwrap();
        assert_eq!(info.status, MergeTrainStatus::Fresh);
        assert_eq!(info.position, Some(1));
        assert!(info.pipeline_running);
    }

    #[test]
    fn test_merge_train_page_position_accounts_for_prior_pages() {
        let entries = parse_merge_train_page(
            r#"[
                {"merge_request":{"iid":8510},"status":"fresh"},
                {"merge_request":{"iid":8513},"status":"merging","pipeline":{"status":"pending"}}
            ]"#,
        );

        let info = find_mr_in_merge_train_page(8513, &entries, 100, true).unwrap();
        assert_eq!(info.status, MergeTrainStatus::Merging);
        assert_eq!(info.position, Some(102));
        assert!(info.pipeline_running);
    }

    #[test]
    fn test_merge_train_page_not_found_returns_none() {
        let entries = parse_merge_train_page(
            r#"[
                {"merge_request":{"iid":8510},"status":"fresh"},
                {"merge_request":{"iid":8511},"status":"stale"}
            ]"#,
        );

        assert!(find_mr_in_merge_train_page(8513, &entries, 0, true).is_none());
    }

    #[test]
    fn test_merge_train_empty_page_is_parsed_as_empty() {
        let entries = parse_merge_train_page("[]");
        assert!(entries.is_empty());
        assert!(find_mr_in_merge_train_page(8513, &entries, 0, true).is_none());
    }

    #[test]
    fn test_merge_train_skip_merged_is_terminal_status() {
        let entries =
            parse_merge_train_page(r#"[{"merge_request":{"iid":8513},"status":"skip_merged"}]"#);

        let info = find_mr_in_merge_train_page(8513, &entries, 0, true).unwrap();
        assert_eq!(info.status, MergeTrainStatus::SkipMerged);
        assert_eq!(info.position, Some(1));
    }

    #[test]
    fn test_merge_train_endpoint_includes_requested_scope() {
        assert_eq!(
            merge_train_endpoint("main", 100, 1, Some("active"), "asc"),
            "projects/:id/merge_trains/main?scope=active&sort=asc&per_page=100&page=1"
        );
        assert_eq!(
            merge_train_endpoint("main", 100, 1, Some("complete"), "desc"),
            "projects/:id/merge_trains/main?scope=complete&sort=desc&per_page=100&page=1"
        );
        assert_eq!(
            merge_train_endpoint("feature/foo", 50, 3, Some("active"), "asc"),
            "projects/:id/merge_trains/feature/foo?scope=active&sort=asc&per_page=50&page=3"
        );
    }

    #[test]
    fn test_merge_train_endpoint_can_be_unscoped() {
        assert_eq!(
            merge_train_endpoint("main", 100, 1, None, "asc"),
            "projects/:id/merge_trains/main?sort=asc&per_page=100&page=1"
        );
    }

    #[test]
    fn test_merge_train_active_list_position_is_queue_position() {
        // When only active entries are returned, position should reflect queue order.
        let entries = parse_merge_train_page(
            r#"[
                {"merge_request":{"iid":8527},"status":"fresh","pipeline":{"status":"success"}},
                {"merge_request":{"iid":8528},"status":"fresh","pipeline":{"status":"running"}}
            ]"#,
        );

        let info = find_mr_in_merge_train_page(8528, &entries, 0, true).unwrap();
        assert_eq!(info.status, MergeTrainStatus::Fresh);
        assert_eq!(info.position, Some(2));
        assert!(info.pipeline_running);
    }

    #[test]
    fn test_merge_train_complete_entry_preserves_terminal_status_without_position() {
        let entries = parse_merge_train_page(
            r#"[
                {"merge_request":{"iid":8520},"status":"merged"},
                {"merge_request":{"iid":8528},"status":"skip_merged","pipeline":{"status":"success"}}
            ]"#,
        );

        let info = find_mr_in_merge_train_page(8528, &entries, 0, false).unwrap();
        assert_eq!(info.status, MergeTrainStatus::SkipMerged);
        assert_eq!(info.position, None);
        assert!(!info.pipeline_running);
    }

    #[test]
    fn test_auto_merge_result_equality() {
        assert_eq!(AutoMergeResult::Queued, AutoMergeResult::Queued);
        assert_eq!(
            AutoMergeResult::AlreadyQueued,
            AutoMergeResult::AlreadyQueued
        );
        assert_ne!(AutoMergeResult::Queued, AutoMergeResult::AlreadyQueued);
    }

    #[test]
    fn test_auto_merge_result_debug_format() {
        // Ensure Debug trait works correctly
        let queued = AutoMergeResult::Queued;
        let already_queued = AutoMergeResult::AlreadyQueued;

        let queued_str = format!("{:?}", queued);
        let already_queued_str = format!("{:?}", already_queued);

        assert_eq!(queued_str, "Queued");
        assert_eq!(already_queued_str, "AlreadyQueued");
    }

    #[test]
    fn test_auto_merge_result_clone() {
        let original = AutoMergeResult::Queued;
        let cloned = original.clone();
        assert_eq!(original, cloned);

        let original2 = AutoMergeResult::AlreadyQueued;
        let cloned2 = original2.clone();
        assert_eq!(original2, cloned2);
    }

    // Note: Testing the actual GitLab API calls (auto_merge_mr_when_pipeline_succeeds,
    // add_to_merge_train) requires mocking the glab CLI or having a live GitLab instance.
    // These are better tested via integration tests.
    // The key logic we're testing here is:
    // 1. Parse stderr for "409" + "already" + "Auto-Merge"
    // 2. Return Ok(AutoMergeResult::AlreadyQueued) in that case
    // 3. Return Ok(AutoMergeResult::Queued) on success
    // 4. Return Err(...) for other errors

    #[test]
    fn test_failed_job_construction() {
        let job = FailedJob {
            name: "lint".to_string(),
            stage: "test".to_string(),
            web_url: Some("https://gitlab.com/job/1".to_string()),
        };
        assert_eq!(job.name, "lint");
        assert_eq!(job.stage, "test");
        assert_eq!(job.web_url, Some("https://gitlab.com/job/1".to_string()));
    }

    #[test]
    fn test_failed_job_no_url() {
        let job = FailedJob {
            name: "build".to_string(),
            stage: "build".to_string(),
            web_url: None,
        };
        assert_eq!(job.name, "build");
        assert!(job.web_url.is_none());
    }

    #[test]
    fn test_format_failed_jobs_with_stages() {
        let jobs = vec![
            FailedJob {
                name: "lint".to_string(),
                stage: "test".to_string(),
                web_url: None,
            },
            FailedJob {
                name: "build-android".to_string(),
                stage: "build".to_string(),
                web_url: None,
            },
        ];
        let formatted = format_failed_jobs(&jobs);
        assert_eq!(
            formatted,
            "lint (stage: test), build-android (stage: build)"
        );
    }

    #[test]
    fn test_format_failed_jobs_without_stage() {
        let jobs = vec![FailedJob {
            name: "unit-tests".to_string(),
            stage: String::new(),
            web_url: None,
        }];
        let formatted = format_failed_jobs(&jobs);
        assert_eq!(formatted, "unit-tests");
    }

    #[test]
    fn test_format_failed_jobs_empty() {
        let jobs: Vec<FailedJob> = vec![];
        let formatted = format_failed_jobs(&jobs);
        assert_eq!(formatted, "");
    }

    #[test]
    fn test_format_failed_jobs_single() {
        let jobs = vec![FailedJob {
            name: "security-scan".to_string(),
            stage: "security".to_string(),
            web_url: Some("https://gitlab.com/job/99".to_string()),
        }];
        let formatted = format_failed_jobs(&jobs);
        assert_eq!(formatted, "security-scan (stage: security)");
    }

    #[test]
    fn test_failed_job_clone() {
        let job = FailedJob {
            name: "test".to_string(),
            stage: "test".to_string(),
            web_url: None,
        };
        let cloned = job.clone();
        assert_eq!(cloned.name, job.name);
        assert_eq!(cloned.stage, job.stage);
    }

    #[test]
    fn test_glab_mr_body_json_deserialization() {
        let json = r#"{"description": "Some MR description"}"#;
        let parsed: GlabMrBodyJson = serde_json::from_str(json).unwrap();
        assert_eq!(parsed.description, Some("Some MR description".to_string()));
    }

    #[test]
    fn test_glab_mr_json_deserializes_source_branch() {
        let json = r#"{
            "iid": 428,
            "title": "Test MR",
            "state": "opened",
            "web_url": "https://gitlab.com/group/project/-/merge_requests/428",
            "source_branch": "testuser/stack--c-8b999da",
            "draft": false,
            "work_in_progress": false,
            "detailed_merge_status": "ci_still_running"
        }"#;

        let parsed: GlabMrJson = serde_json::from_str(json).unwrap();
        assert_eq!(parsed.iid, 428);
        assert_eq!(
            parsed.source_branch.as_deref(),
            Some("testuser/stack--c-8b999da")
        );
        assert_eq!(
            parsed.detailed_merge_status.as_deref(),
            Some("ci_still_running")
        );
    }

    #[test]
    fn merge_answer_must_show_the_mr_merged() {
        assert!(require_merged(41, br#"{"iid":41,"state":"merged"}"#).is_ok());
        let error = require_merged(
            41,
            br#"{"iid":41,"state":"opened","detailed_merge_status":"checking"}"#,
        )
        .unwrap_err()
        .to_string();
        assert!(
            error.contains("did not merge it (state: opened, merge status: checking)"),
            "{error}"
        );
        let error = require_merged(41, b"Auto-merge enabled").unwrap_err();
        assert!(error.to_string().contains("Failed to read"), "{error}");
        // Neither is a refusal: the caller re-reads the MR to settle it.
        assert!(!crate::provider_error::is_not_applied(&error));
    }

    #[test]
    fn mr_ci_status_reads_the_head_pipeline_not_the_older_pipeline_field() {
        // Shape of a real `glab mr view --output json` (glab 1.135): compact
        // JSON with both pipeline fields.
        let view = |pipeline: &str, head: &str| {
            format!(
                r#"{{"iid":7,"state":"opened","merge_when_pipeline_succeeds":false,"detailed_merge_status":"unchecked","pipeline":{{"id":1,"status":"{pipeline}"}},"head_pipeline":{{"id":2,"status":"{head}","detailed_status":{{"icon":"status_{head}","group":"{head}"}}}}}}"#
            )
        };
        assert_eq!(
            parse_mr_ci_status(view("success", "running").as_bytes()),
            CiStatus::Running
        );
        assert_eq!(
            parse_mr_ci_status(view("success", "failed").as_bytes()),
            CiStatus::Failed
        );
        assert_eq!(
            parse_mr_ci_status(view("failed", "success").as_bytes()),
            CiStatus::Success
        );
        for (status, expected) in [
            ("pending", CiStatus::Pending),
            ("canceled", CiStatus::Canceled),
            ("skipped", CiStatus::Skipped),
            ("manual", CiStatus::Unknown),
        ] {
            assert_eq!(
                parse_mr_ci_status(view("success", status).as_bytes()),
                expected,
                "{status}"
            );
        }
    }

    #[test]
    fn mr_ci_status_parses_pretty_json_and_reports_a_missing_head_pipeline_as_unknown() {
        let pretty =
            b"{\n  \"iid\": 7,\n  \"head_pipeline\": {\n    \"status\": \"success\"\n  }\n}";
        assert_eq!(parse_mr_ci_status(pretty), CiStatus::Success);
        assert_eq!(
            parse_mr_ci_status(
                br#"{"iid":7,"pipeline":{"status":"success"},"head_pipeline":null}"#
            ),
            CiStatus::Unknown
        );
        assert_eq!(
            parse_mr_ci_status(br#"{"iid":7,"pipeline":{"status":"failed"}}"#),
            CiStatus::Unknown
        );
        assert_eq!(parse_mr_ci_status(b"not json"), CiStatus::Unknown);
    }

    #[test]
    fn head_pipeline_status_reads_the_parsed_pipeline() {
        let mr = |json: &str| -> LandingMergeRequest { serde_json::from_str(json).unwrap() };
        let base = r#""state":"opened","draft":false,"work_in_progress":false,"target_branch":"main","squash":false"#;
        assert_eq!(
            head_pipeline_status(&mr(&format!(
                r#"{{{base},"head_pipeline":{{"status":"failed"}}}}"#
            ))),
            Some("failed")
        );
        assert_eq!(
            head_pipeline_status(&mr(&format!(r#"{{{base},"head_pipeline":null}}"#))),
            None
        );
        assert_eq!(head_pipeline_status(&mr(&format!("{{{base}}}"))), None);
    }

    #[test]
    fn mr_info_parses_auto_merge_squash_and_conflicts() {
        let info = parse_mr_info(
            r#"{
                "iid": 10644,
                "title": "Queued MR",
                "state": "opened",
                "web_url": "https://gitlab.com/group/project/-/merge_requests/10644",
                "detailed_merge_status": "mergeable",
                "has_conflicts": true,
                "squash": true,
                "merge_when_pipeline_succeeds": true,
                "sha": "1111111111111111111111111111111111111111"
            }"#,
        )
        .unwrap();

        assert!(info.auto_merge);
        assert!(info.squash);
        assert!(info.has_conflicts);
        assert_eq!(
            info.head_sha.as_deref(),
            Some("1111111111111111111111111111111111111111")
        );
    }

    #[test]
    fn mr_info_defaults_missing_auto_merge_squash_and_conflicts_to_false() {
        let info = parse_mr_info(
            r#"{
                "iid": 10643,
                "title": "Plain MR",
                "state": "opened",
                "web_url": "https://gitlab.com/group/project/-/merge_requests/10643",
                "merge_when_pipeline_succeeds": false
            }"#,
        )
        .unwrap();

        assert!(!info.auto_merge);
        assert!(!info.squash);
        assert!(!info.has_conflicts);
        assert!(info.head_sha.is_none());
    }

    #[test]
    fn project_merge_settings_reads_merge_trains_and_squash_option() {
        let settings = parse_project_merge_settings(
            r#"{"merge_trains_enabled": true, "squash_option": "default_on", "merge_method": "merge"}"#,
        )
        .unwrap();
        assert_eq!(
            settings,
            ProjectMergeSettings {
                merge_trains_enabled: true,
                squash_option: Some("default_on".to_string()),
            }
        );
    }

    #[test]
    fn project_merge_settings_rejects_unparsable_or_unknown_output() {
        assert!(parse_project_merge_settings("not json").is_err());
        assert!(parse_project_merge_settings("{}").is_err());
        assert!(parse_project_merge_settings(r#"{"merge_trains_enabled":"unknown"}"#).is_err());
    }

    #[test]
    fn inbox_snapshot_parses_typed_pipeline_status() {
        let json = br#"{
            "iid": 52,
            "title": "Add login",
            "state": "opened",
            "web_url": "https://gitlab.com/acme/app/-/merge_requests/52",
            "source_branch": "nacho/auth/c-abc1234",
            "draft": false,
            "detailed_merge_status": "mergeable",
            "head_pipeline": {"status": "running"}
        }"#;

        let details = parse_inbox_mr_details(json).unwrap();
        assert_eq!(details.state, MrState::Open);
        assert_eq!(details.ci_status, Some(CiStatus::Running));
    }

    #[test]
    fn inbox_snapshot_mergeability_requires_mergeable_detailed_status() {
        let json = br#"{
            "iid": 54,
            "title": "Ready",
            "state": "opened",
            "web_url": "https://gitlab.com/acme/app/-/merge_requests/54",
            "draft": false,
            "detailed_merge_status": "mergeable"
        }"#;

        let details = parse_inbox_mr_details(json).unwrap();

        assert!(details.mergeable);
    }

    #[test]
    fn inbox_snapshot_mergeability_rejects_blocked_or_missing_detailed_status() {
        for detailed_status in [r#","detailed_merge_status":"conflict""#, ""] {
            let json = format!(
                r#"{{
                    "iid": 55,
                    "title": "Blocked",
                    "state": "opened",
                    "web_url": "https://gitlab.com/acme/app/-/merge_requests/55",
                    "draft": false
                    {detailed_status}
                }}"#
            );

            let details = parse_inbox_mr_details(json.as_bytes()).unwrap();

            assert!(
                !details.mergeable,
                "status fragment {detailed_status:?} must not be mergeable"
            );
        }
    }

    #[test]
    fn inbox_snapshot_maps_typed_pipeline_statuses() {
        let cases = [
            (r#"{"status":"success"}"#, Some(CiStatus::Success)),
            (r#"{"status":"failed"}"#, Some(CiStatus::Failed)),
            (r#"{"status":"pending"}"#, Some(CiStatus::Pending)),
            (r#"{"status":"canceled"}"#, Some(CiStatus::Canceled)),
            (r#"{"status":"skipped"}"#, Some(CiStatus::Success)),
            ("null", None),
            (r#"{"status":"created"}"#, Some(CiStatus::Pending)),
            (r#"{"status":"preparing"}"#, Some(CiStatus::Pending)),
            (
                r#"{"status":"waiting_for_resource"}"#,
                Some(CiStatus::Pending),
            ),
            (r#"{"status":"scheduled"}"#, Some(CiStatus::Pending)),
            (r#"{"status":"manual"}"#, Some(CiStatus::Pending)),
        ];

        for (pipeline, expected) in cases {
            let json = format!(
                r#"{{
                    "iid": 53,
                    "title": "Pipeline",
                    "state": "opened",
                    "web_url": "https://gitlab.com/acme/app/-/merge_requests/53",
                    "draft": false,
                    "detailed_merge_status": "mergeable",
                    "head_pipeline": {}
                }}"#,
                pipeline
            );

            let details = parse_inbox_mr_details(json.as_bytes()).unwrap();
            assert_eq!(details.ci_status, expected);
        }
    }

    #[test]
    fn test_glab_mr_body_json_null_description() {
        let json = r#"{"description": null}"#;
        let parsed: GlabMrBodyJson = serde_json::from_str(json).unwrap();
        assert_eq!(parsed.description, None);
    }

    #[test]
    fn test_glab_mr_body_json_missing_description() {
        let json = r#"{}"#;
        let parsed: GlabMrBodyJson = serde_json::from_str(json).unwrap();
        assert_eq!(parsed.description, None);
    }

    #[test]
    fn test_note_helpers_exist() {
        // Compile-only; real API calls tested manually.
        let _: fn(u64) -> Result<Vec<MrNote>> = list_mr_notes;
        let _: fn(u64, &str) -> Result<()> = create_mr_note;
        let _: fn(u64, u64, &str) -> Result<()> = update_mr_note;
        let _: fn(u64, u64) -> Result<()> = delete_mr_note;
    }

    #[test]
    fn test_mr_note_deserialization() {
        let json = r#"{"id": 67890, "body": "A note\n<!-- gg:stack-nav -->"}"#;
        let note: MrNote = serde_json::from_str(json).expect("should deserialize");
        assert_eq!(note.id, 67890);
        assert!(note.body.contains("<!-- gg:stack-nav -->"));
    }

    #[test]
    fn test_mr_note_list_deserialization() {
        let json = r#"[
            {"id": 1, "body": "first note"},
            {"id": 2, "body": "nav <!-- gg:stack-nav -->"}
        ]"#;
        let notes: Vec<MrNote> = serde_json::from_str(json).expect("should deserialize list");
        assert_eq!(notes.len(), 2);
        assert_eq!(notes[0].id, 1);
        assert_eq!(notes[1].body, "nav <!-- gg:stack-nav -->");
    }
}
