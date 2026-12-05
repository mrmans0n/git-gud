//! Classification of failed provider (`gh`/`glab`) mutations.
//!
//! A failed mutation is either an explicit refusal by the forge, which proves
//! the request was not applied, or anything else (a killed process, a
//! transport error, a 5xx, unrecognised text), whose outcome is unknown.

use crate::error::GgError;
use crate::provider::Provider;

/// How a non-zero `gh`/`glab` mutation must be treated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MutationFailure {
    /// The forge explicitly refused the request: nothing was applied.
    Rejected,
    /// The request may or may not have been applied.
    Unknown,
}

/// Classify a failed mutation from its exit `status` (`None` when the process
/// was killed or timed out) and its stderr.
pub fn classify_mutation_failure(
    provider: Provider,
    status: Option<i32>,
    stderr: &str,
) -> MutationFailure {
    let stderr = stderr.trim();
    if status.is_none_or(|code| code == 0) || stderr.is_empty() || is_ambiguous(stderr) {
        return MutationFailure::Unknown;
    }
    let lower = stderr.to_lowercase();
    let refusal_text = [
        "validation failed",
        "not mergeable",
        "required status check",
        "part of a stack",
    ]
    .iter()
    .any(|pattern| lower.contains(pattern))
        || regex_is_match(GRAPHQL_MUTATION_REFUSAL, stderr);
    let refusal_code = match provider {
        Provider::GitHub => regex_is_match(r"HTTP 4\d\d\b", stderr),
        Provider::GitLab => regex_is_match(GITLAB_REFUSAL, stderr),
    };
    if refusal_text || refusal_code {
        MutationFailure::Rejected
    } else {
        MutationFailure::Unknown
    }
}

/// A GraphQL error that names the mutation root that failed, as `gh` prints
/// it: `GraphQL: <message> (mergePullRequest)`. A GraphQL error without that
/// suffix may come from a query or from a batch where another field failed,
/// so it does not prove the mutation was refused.
const GRAPHQL_MUTATION_REFUSAL: &str = r"GraphQL: .*\((create|merge|update|close|enable|disable|add|remove|mark|convert|reopen)[A-Z][A-Za-z]*\)";

/// A GitLab 4xx status followed by its reason phrase or a JSON message body.
const GITLAB_REFUSAL: &str = r"\b4\d\d\b[ :]+(\{|Bad Request|Unauthorized|Forbidden|Not Found|Method Not Allowed|Not Acceptable|Conflict|Gone|Precondition Failed|Unprocessable|Locked|Too Many Requests)";

/// Text that leaves the outcome open even if it also looks like a refusal:
/// transport failures, 5xx responses, and 408 request timeouts.
fn is_ambiguous(stderr: &str) -> bool {
    crate::error::is_network_error(stderr)
        || regex_is_match(r"\b(5\d\d|408)\b", stderr)
        || stderr.to_lowercase().contains("something went wrong")
}

fn regex_is_match(pattern: &str, text: &str) -> bool {
    regex::Regex::new(pattern)
        .expect("valid provider error pattern")
        .is_match(text)
}

/// Build the error for a failed mutation `output`: `ProviderRejected` for an
/// explicit refusal, otherwise `unknown(stderr)`, which keeps each module's
/// unclassified error text.
pub(crate) fn mutation_failure_error(
    provider: Provider,
    action: &str,
    output: &std::process::Output,
    unknown: impl FnOnce(&str) -> GgError,
) -> GgError {
    let stderr = String::from_utf8_lossy(&output.stderr);
    match classify_mutation_failure(provider, output.status.code(), &stderr) {
        MutationFailure::Rejected => GgError::ProviderRejected {
            action: action.to_string(),
            message: stderr.trim().to_string(),
        },
        MutationFailure::Unknown => unknown(&stderr),
    }
}

/// Whether a failed single-ref `git push` of `branch` was refused for that
/// ref, so it did not apply. Git prints one status line per ref:
/// `! [rejected] (delete) -> <branch> (stale info)` (or `<oid> -> <branch>`
/// for an update) when the client's lease check refused it (nothing is
/// sent), and `! [remote rejected] <branch>
/// (<reason>)` when the server declined it (a hook, a protected branch,
/// `receive.denyDeletes`). Server output is prefixed `remote:` and never
/// matches. Anything else (`[remote failure]`, a transport error, a killed
/// process, other text) leaves the outcome open.
pub(crate) fn is_push_refused(status: Option<i32>, stderr: &str, branch: &str) -> bool {
    if status.is_none_or(|code| code == 0) || crate::error::is_network_error(stderr) {
        return false;
    }
    let names = [
        branch.to_string(),
        format!("(delete) -> {branch}"),
        format!("refs/heads/{branch}"),
        format!("(delete) -> refs/heads/{branch}"),
    ];
    stderr.lines().any(|line| {
        let line = line.trim();
        let Some(rest) = line
            .strip_prefix("! [rejected]")
            .or_else(|| line.strip_prefix("! [remote rejected]"))
        else {
            return false;
        };
        let Some((name, reason)) = rest.trim().rsplit_once(" (") else {
            return false;
        };
        let name = name.trim();
        // A leased update names its source first: `<oid> -> <branch>`.
        let target = name.rsplit_once(" -> ").map_or(name, |(_, target)| target);
        reason.ends_with(')')
            && (names.iter().any(|candidate| candidate == name)
                || [branch.to_string(), format!("refs/heads/{branch}")]
                    .iter()
                    .any(|candidate| candidate == target))
    })
}

/// A failed mutation whose error keeps its module's text, with whether the
/// forge explicitly refused it ([`MutationFailure::Rejected`]).
#[derive(Debug)]
pub(crate) struct ClassifiedFailure {
    pub(crate) error: GgError,
    pub(crate) rejected: bool,
}

/// True only when `error` proves the provider did not apply the mutation.
pub fn is_not_applied(error: &GgError) -> bool {
    matches!(error, GgError::ProviderRejected { .. })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A leased update (not a delete) names its source before the branch, as
    /// git 2.x prints it for a moved remote ref.
    #[test]
    fn push_refusal_matches_a_leased_update_line() {
        let lease = "To ../r.git\n ! [rejected]        1f2f4158698b60a6262bbfc1dd758c7d232b1df2 -> u/s--c-1 (stale info)\nerror: failed to push some refs to '../r.git'";
        assert!(is_push_refused(Some(1), lease, "u/s--c-1"));
        assert!(!is_push_refused(Some(1), lease, "s--c-1"));
        assert!(!is_push_refused(Some(1), lease, "u/s--c-2"));
        let hook =
            " ! [remote rejected] 1f2f415 -> refs/heads/u/s--c-1 (pre-receive hook declined)";
        assert!(is_push_refused(Some(1), hook, "u/s--c-1"));
        let spoofed = "remote:  ! [rejected] abc -> u/s--c-1 (stale info)";
        assert!(!is_push_refused(Some(1), spoofed, "u/s--c-1"));
    }

    #[test]
    fn push_refusal_needs_a_refused_status_line_for_the_branch() {
        // As git 2.x prints them for a leased delete.
        let lease = "To ../r.git\n ! [rejected]        (delete) -> u/s--c-1 (stale info)\nerror: failed to push some refs to '../r.git'";
        let hook = "remote: deletion rejected\nTo ../r.git\n ! [remote rejected] u/s--c-1 (pre-receive hook declined)\nerror: failed to push some refs to '../r.git'";
        for stderr in [lease, hook] {
            assert!(is_push_refused(Some(1), stderr, "u/s--c-1"), "{stderr}");
            assert!(!is_push_refused(Some(1), stderr, "u/s--c-2"), "{stderr}");
            assert!(!is_push_refused(Some(1), stderr, "s--c-1"), "{stderr}");
            assert!(!is_push_refused(None, stderr, "u/s--c-1"), "{stderr}");
            assert!(!is_push_refused(Some(0), stderr, "u/s--c-1"), "{stderr}");
        }
        // Server text is prefixed `remote:`; a remote failure is not a refusal.
        let spoofed = "remote:  ! [remote rejected] u/s--c-1 (fake)";
        assert!(!is_push_refused(Some(1), spoofed, "u/s--c-1"));
        let failure = " ! [remote failure]  u/s--c-1 (remote failed to report status)";
        assert!(!is_push_refused(Some(1), failure, "u/s--c-1"));
        assert!(!is_push_refused(
            Some(128),
            "fatal: unable to access 'https://x/': Could not resolve host: x",
            "u/s--c-1"
        ));
    }

    fn gh(stderr: &str) -> MutationFailure {
        classify_mutation_failure(Provider::GitHub, Some(1), stderr)
    }

    fn glab(stderr: &str) -> MutationFailure {
        classify_mutation_failure(Provider::GitLab, Some(1), stderr)
    }

    #[test]
    fn gh_validation_failure_is_rejected() {
        assert_eq!(
            classify_mutation_failure(
                Provider::GitHub,
                Some(1),
                "GraphQL: Draft pull requests are not supported in this repository. (createPullRequest)"
            ),
            MutationFailure::Rejected
        );
    }

    #[test]
    fn gh_graphql_error_without_mutation_root_is_unknown() {
        assert_eq!(
            gh("GraphQL: Could not resolve to a PullRequest with the number of 7."),
            MutationFailure::Unknown
        );
        assert_eq!(
            gh("GraphQL: Resource limits for this query exceeded. (pullRequest)"),
            MutationFailure::Unknown
        );
        assert_eq!(
            gh("GraphQL: Pull request is in clean status (mergePullRequest)"),
            MutationFailure::Rejected
        );
    }

    #[test]
    fn gh_required_check_is_rejected() {
        assert_eq!(
            gh("GraphQL: Required status check \"ci\" is expected. (mergePullRequest)"),
            MutationFailure::Rejected
        );
        assert_eq!(
            gh("Required status check \"ci\" is expected"),
            MutationFailure::Rejected
        );
    }

    #[test]
    fn gh_http_422_is_rejected() {
        assert_eq!(gh("HTTP 422: Validation Failed"), MutationFailure::Rejected);
        assert_eq!(
            gh("HTTP 403: Resource not accessible by integration"),
            MutationFailure::Rejected
        );
    }

    #[test]
    fn gh_stacked_base_edit_is_rejected() {
        assert_eq!(
            gh("Cannot change the base branch because the pull request is part of a stack"),
            MutationFailure::Rejected
        );
    }

    #[test]
    fn glab_merge_405_is_rejected() {
        assert_eq!(
            glab("ERROR: 405 Method Not Allowed"),
            MutationFailure::Rejected
        );
    }

    #[test]
    fn glab_train_422_is_rejected() {
        assert_eq!(
            glab("glab: 422 Unprocessable Entity: {\"message\":\"MR cannot be added to the merge train\"}"),
            MutationFailure::Rejected
        );
        assert_eq!(
            glab("POST https://gitlab.com/api/v4/projects/7/merge_trains/merge_requests/1: 422 {message: Merge request is not mergeable to the merge train}"),
            MutationFailure::Rejected
        );
    }

    #[test]
    fn killed_is_unknown() {
        assert_eq!(
            classify_mutation_failure(Provider::GitHub, None, ""),
            MutationFailure::Unknown
        );
        assert_eq!(
            classify_mutation_failure(Provider::GitHub, None, "HTTP 422: Validation Failed"),
            MutationFailure::Unknown
        );
    }

    #[test]
    fn http_5xx_is_unknown() {
        assert_eq!(gh("HTTP 502: Bad Gateway"), MutationFailure::Unknown);
        assert_eq!(
            glab("glab: 500 Internal Server Error"),
            MutationFailure::Unknown
        );
        assert_eq!(
            gh("GraphQL: Something went wrong while executing your query."),
            MutationFailure::Unknown
        );
        assert_eq!(gh("HTTP 408: Request Timeout"), MutationFailure::Unknown);
    }

    #[test]
    fn transport_error_is_unknown() {
        assert_eq!(
            gh("dial tcp: lookup api.github.com: no such host"),
            MutationFailure::Unknown
        );
        assert_eq!(gh("TLS handshake timeout"), MutationFailure::Unknown);
        assert_eq!(
            glab("Post \"https://gitlab.com/api/v4\": net/http: TLS handshake timeout"),
            MutationFailure::Unknown
        );
    }

    #[test]
    fn empty_stderr_nonzero_is_unknown() {
        assert_eq!(gh(""), MutationFailure::Unknown);
        assert_eq!(glab("  \n"), MutationFailure::Unknown);
    }

    #[test]
    fn unrecognised_text_is_unknown() {
        assert_eq!(gh("Fehler: Anfrage abgelehnt"), MutationFailure::Unknown);
        assert_eq!(gh("landing request failed"), MutationFailure::Unknown);
        assert_eq!(
            glab("Pipeline filtered out by workflow rules"),
            MutationFailure::Unknown
        );
        // A bare GitLab number without a status word is not a refusal.
        assert_eq!(glab("merged 404 files"), MutationFailure::Unknown);
    }

    #[cfg(unix)]
    #[test]
    fn mutation_error_keeps_unknown_text_and_tags_rejections() {
        use std::os::unix::process::ExitStatusExt;
        let output = |stderr: &str| std::process::Output {
            status: std::process::ExitStatus::from_raw(1 << 8),
            stdout: Vec::new(),
            stderr: stderr.as_bytes().to_vec(),
        };
        let rejected = mutation_failure_error(
            Provider::GitHub,
            "merge PR #7",
            &output("HTTP 422: Validation Failed\n"),
            |stderr| GgError::Other(format!("Failed to merge PR #7: {stderr}")),
        );
        assert!(is_not_applied(&rejected));
        assert_eq!(
            rejected.to_string(),
            "merge PR #7 was rejected by the provider: HTTP 422: Validation Failed"
        );
        let unknown = mutation_failure_error(
            Provider::GitHub,
            "merge PR #7",
            &output("connection reset\n"),
            |stderr| GgError::Other(format!("Failed to merge PR #7: {stderr}")),
        );
        assert!(!is_not_applied(&unknown));
        assert_eq!(
            unknown.to_string(),
            "Failed to merge PR #7: connection reset\n"
        );
    }
}
