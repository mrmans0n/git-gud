//! Structured output helpers.

use std::io::{self, Write};

use serde::{Serialize, Serializer};

use crate::github_stacks::{GithubStackAction, GithubStackSyncResult};

pub const OUTPUT_VERSION: u32 = 1;
const STREAMING_ABORT_EXIT_CODE: i32 = 1;

pub fn print_json<T: Serialize>(data: &T) {
    println!(
        "{}",
        serde_json::to_string_pretty(data).expect("failed to serialize JSON output")
    );
}

/// Streaming NDJSON helper: emits one compact JSON object per line and flushes
/// after every write so long-running commands can be consumed incrementally.
#[derive(Debug)]
pub struct StreamingJson {
    stdout: io::Stdout,
}

impl Default for StreamingJson {
    fn default() -> Self {
        Self::new()
    }
}

impl StreamingJson {
    pub fn new() -> Self {
        Self {
            stdout: io::stdout(),
        }
    }

    /// Emit a single NDJSON line and flush immediately.
    pub fn emit<T: Serialize>(&mut self, event: &T) {
        let line = serde_json::to_string(event).expect("failed to serialize streaming event");
        let mut lock = self.stdout.lock();
        if let Err(error) = write_streaming_line(&mut lock, &line) {
            handle_streaming_write_error(error, STREAMING_ABORT_EXIT_CODE);
        }
    }

    /// Emit a single NDJSON line, returning the write error instead of
    /// terminating the process. Use when the caller must clean up (e.g.
    /// restore a checkout) before giving up on a closed stream.
    pub fn try_emit<T: Serialize>(&mut self, event: &T) -> io::Result<()> {
        let line = serde_json::to_string(event).expect("failed to serialize streaming event");
        let mut lock = self.stdout.lock();
        write_streaming_line(&mut lock, &line)
    }

    /// Emit an event and terminate the process with the given exit code.
    ///
    /// This is the streaming equivalent of `print_json_error` + `exit(1)`: it
    /// guarantees the consumer sees the error event before the process ends.
    pub fn emit_and_exit<T: Serialize>(event: &T, code: i32) -> ! {
        let line = serde_json::to_string(event).expect("failed to serialize streaming event");
        let mut stdout = io::stdout();
        if let Err(error) = write_streaming_line(&mut stdout, &line) {
            handle_streaming_write_error(error, code);
        }
        std::process::exit(code);
    }
}

fn write_streaming_line(writer: &mut impl Write, line: &str) -> io::Result<()> {
    writeln!(writer, "{}", line)?;
    writer.flush()
}

fn handle_streaming_write_error(error: io::Error, code: i32) -> ! {
    if error.kind() == io::ErrorKind::BrokenPipe {
        std::process::exit(code);
    }
    panic!("failed to write streaming event: {}", error);
}

#[derive(Serialize)]
pub struct ErrorJson<'a> {
    pub version: u32,
    pub error: &'a str,
}

#[derive(Serialize)]
pub struct StreamingErrorResponse<'a> {
    pub version: u32,
    pub command: &'a str,
    pub status: &'static str,
    pub event: &'static str,
    pub message: String,
}

pub fn print_json_error(message: &str) {
    print_json(&ErrorJson {
        version: OUTPUT_VERSION,
        error: message,
    });
}

/// End the stream of a command that failed after it started: an `error`
/// event, then the final `summary` (spec W5). Write errors are ignored
/// because a closed stream may be the failure being reported.
pub fn emit_streaming_failure<T: Serialize>(command: &str, message: &str, summary: &T) {
    let mut streamer = StreamingJson::new();
    let _ = streamer.try_emit(&StreamingErrorResponse {
        version: OUTPUT_VERSION,
        command,
        status: "error",
        event: "error",
        message: message.to_string(),
    });
    let _ = streamer.try_emit(summary);
}

#[derive(Serialize)]
pub struct SingleStackResponse {
    pub version: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operation_id: Option<String>,
    pub stack: StackJson,
}

#[derive(Serialize)]
pub struct StackJson {
    pub name: String,
    pub base: String,
    pub total_commits: usize,
    pub synced_commits: usize,
    pub current_position: Option<usize>,
    pub behind_base: Option<usize>,
    pub entries: Vec<StackEntryJson>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unintegrated_commits: Vec<UnintegratedCommitJson>,
}

#[derive(Serialize)]
pub struct UnintegratedCommitJson {
    pub sha: String,
    pub subject: String,
    pub sits_on_position: usize,
    pub count: usize,
}

#[derive(Serialize)]
pub struct StackEntryJson {
    pub position: usize,
    pub sha: String,
    pub title: String,
    pub gg_id: Option<String>,
    pub gg_parent: Option<String>,
    pub pr_number: Option<u64>,
    pub pr_state: Option<String>,
    pub approved: bool,
    pub ci_status: Option<String>,
    pub is_current: bool,
    pub in_merge_train: bool,
    pub merge_train_position: Option<usize>,
    /// Whether the forge has a merge queued for this entry (GitHub auto-merge,
    /// GitLab auto-merge or merge train). False when unknown or no PR/MR.
    pub auto_merge: bool,
}

#[derive(Serialize)]
pub struct AllStacksResponse {
    pub version: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operation_id: Option<String>,
    pub current_stack: Option<String>,
    pub stacks: Vec<StackSummaryJson>,
}

#[derive(Serialize)]
pub struct StackSummaryJson {
    pub name: String,
    pub base: String,
    pub commit_count: usize,
    pub is_current: bool,
    pub has_worktree: bool,
    pub behind_base: Option<usize>,
    pub commits: Vec<StackCommitJson>,
}

#[derive(Serialize)]
pub struct StackCommitJson {
    pub position: usize,
    pub sha: String,
    pub title: String,
}

#[derive(Serialize)]
pub struct RemoteStacksResponse {
    pub version: u32,
    pub stacks: Vec<RemoteStackJson>,
}

#[derive(Serialize)]
pub struct RemoteStackJson {
    pub name: String,
    pub commit_count: usize,
    pub pr_numbers: Vec<u64>,
}

#[derive(Serialize)]
pub struct SyncResponse {
    pub version: u32,
    pub sync: SyncResultJson,
}

pub struct SyncStreamingResponse {
    pub version: u32,
    pub command: String,
    pub event: SyncStreamingEvent,
}

impl Serialize for SyncStreamingResponse {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let status = match &self.event {
            SyncStreamingEvent::Error { .. }
            | SyncStreamingEvent::Summary { error: Some(_), .. }
            | SyncStreamingEvent::PushError { .. }
            | SyncStreamingEvent::PrCreateError { .. } => "error",
            SyncStreamingEvent::PrComment { error, .. }
            | SyncStreamingEvent::PrClosed { error, .. }
                if error.is_some() =>
            {
                "error"
            }
            SyncStreamingEvent::GithubStack { result }
                if result.action == GithubStackAction::Warning =>
            {
                "warning"
            }
            _ => "ok",
        };
        let mut value = serde_json::to_value(&self.event).map_err(serde::ser::Error::custom)?;
        let object = value
            .as_object_mut()
            .ok_or_else(|| serde::ser::Error::custom("streaming event serialized non-object"))?;
        object.insert("version".to_string(), serde_json::json!(self.version));
        object.insert("command".to_string(), serde_json::json!(self.command));
        object.insert("status".to_string(), serde_json::json!(status));
        value.serialize(serializer)
    }
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case", tag = "event")]
pub enum SyncStreamingEvent {
    Start {
        stack: String,
        base: String,
        total_entries: usize,
    },
    LintStarted {
        total_entries: usize,
        commands: Vec<String>,
    },
    LintEntryStarted {
        position: usize,
        sha: String,
        title: String,
    },
    LintCommandDone {
        position: usize,
        command: String,
        passed: bool,
        duration_ms: u64,
        /// Tail of the command output, present only when the command failed.
        #[serde(skip_serializing_if = "Option::is_none")]
        output: Option<String>,
    },
    LintEntryDone {
        position: usize,
        /// Commit SHA after lint (differs from the start SHA when `amended`).
        sha: String,
        passed: bool,
        amended: bool,
    },
    LintDone {
        all_passed: bool,
    },
    EntryStarted {
        position: usize,
        sha: String,
        title: String,
        gg_id: String,
        branch: String,
    },
    PushStarted {
        position: usize,
        branch: String,
    },
    PushDone {
        position: usize,
        branch: String,
        forced: bool,
    },
    PushError {
        position: usize,
        branch: String,
        error: String,
    },
    PrCreated {
        position: usize,
        pr_number: u64,
        pr_url: Option<String>,
        draft: bool,
    },
    PrCreateError {
        position: usize,
        branch: String,
        error: String,
    },
    PrComment {
        position: usize,
        pr_number: u64,
        action: String,
        error: Option<String>,
    },
    PrClosed {
        position: usize,
        pr_number: u64,
        error: Option<String>,
    },
    PrUpdated {
        position: usize,
        pr_number: u64,
        action: String,
    },
    PrSkippedClosed {
        position: usize,
        pr_number: u64,
    },
    NavComment {
        position: usize,
        pr_number: u64,
        action: String,
        error: Option<String>,
    },
    GithubStack {
        #[serde(flatten)]
        result: GithubStackSyncResult,
    },
    Error {
        message: String,
    },
    Summary {
        stack: String,
        base: String,
        rebased_before_sync: bool,
        warnings: Vec<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        github_stack: Option<GithubStackSyncResult>,
        metadata: SyncMetadataJson,
        entries: Vec<SyncEntryResultJson>,
        #[serde(skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
}

impl SyncStreamingEvent {
    /// The final `summary` event for `result`.
    pub fn summary(result: SyncResultJson) -> Self {
        Self::Summary {
            stack: result.stack,
            base: result.base,
            rebased_before_sync: result.rebased_before_sync,
            warnings: result.warnings,
            github_stack: result.github_stack,
            metadata: result.metadata,
            entries: result.entries,
            error: result.error,
        }
    }
}

#[derive(Serialize, Clone, Default)]
pub struct SyncResultJson {
    pub stack: String,
    pub base: String,
    pub rebased_before_sync: bool,
    pub warnings: Vec<String>,
    pub github_stack: Option<GithubStackSyncResult>,
    pub metadata: SyncMetadataJson,
    pub entries: Vec<SyncEntryResultJson>,
    /// Why sync stopped early; present only on failure, which exits 1.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Serialize, Clone, Default)]
pub struct SyncMetadataJson {
    pub gg_ids_added: usize,
    pub gg_parents_updated: usize,
    pub gg_parents_removed: usize,
}

#[derive(Serialize, Clone)]
pub struct SyncEntryResultJson {
    pub position: usize,
    pub sha: String,
    pub title: String,
    pub gg_id: String,
    pub branch: String,
    pub action: String,
    pub pr_number: Option<u64>,
    pub pr_url: Option<String>,
    pub draft: bool,
    pub pushed: bool,
    pub error: Option<String>,
    /// Optional: action taken on the managed nav comment for this entry's PR.
    /// One of "created", "updated", "unchanged", "deleted", or "error".
    /// Omitted when the feature is disabled and no cleanup was required.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub nav_comment_action: Option<String>,
}

#[derive(Serialize)]
pub struct LintResponse {
    pub version: u32,
    pub lint: LintResultJson,
}

#[derive(Serialize)]
pub struct LintResultJson {
    pub results: Vec<LintCommitResult>,
    pub all_passed: bool,
}

#[derive(Serialize)]
pub struct LintCommitResult {
    pub position: usize,
    pub sha: String,
    pub title: String,
    pub passed: bool,
    pub commands: Vec<LintCommandResult>,
}

#[derive(Serialize)]
pub struct LintCommandResult {
    pub command: String,
    pub passed: bool,
    pub output: Option<String>,
}

#[derive(Serialize)]
pub struct RunResponse {
    pub version: u32,
    pub run: RunResultJson,
}

#[derive(Serialize)]
pub struct RunResultJson {
    pub results: Vec<RunCommitResult>,
    pub all_passed: bool,
}

#[derive(Serialize)]
pub struct RunCommitResult {
    pub position: usize,
    pub sha: String,
    pub title: String,
    pub passed: bool,
    pub commands: Vec<RunCommandResult>,
}

#[derive(Serialize)]
pub struct RunCommandResult {
    pub command: String,
    pub passed: bool,
    pub output: Option<String>,
}

/// `gg reconcile --json`.
#[derive(Serialize)]
pub struct ReconcileResponse {
    pub version: u32,
    pub dry_run: bool,
    /// Every leftover recovery marker and what the resolver concluded.
    pub markers: Vec<ReconcileMarkerOutput>,
    /// The current stack, when HEAD is on one.
    pub stack: Option<String>,
    /// Commits missing GG metadata (GG-ID / GG-Parent).
    pub commits_needing_ids: Vec<ReconcileCommitOutput>,
    /// Existing reviews found for unmapped entry branches.
    pub reviews_to_map: Vec<ReconcileReviewOutput>,
    /// Whether commit metadata was normalised (a rebase) in this run.
    pub normalized: bool,
}

#[derive(Serialize, Clone)]
pub struct ReconcileMarkerOutput {
    /// Owning stack; empty for repository-wide markers.
    pub stack: String,
    /// `review_creation`, `direct_merge`, `gitlab_landing`,
    /// `gitlab_train_queue`, `replacement_followup`, `land_maintenance`,
    /// `remote_deletion` or `interrupted_rebase`.
    pub kind: String,
    pub key: String,
    pub review: Option<u64>,
    pub summary: String,
    /// `completed`, `not_applied`, `undetermined`, `unknown` (dry run without
    /// a usable provider) or `in_progress` (a paused rebase gg still owns).
    pub resolution: String,
    pub reason: Option<String>,
    /// What discarding the marker abandons; set when `--discard-pending`
    /// would remove it or did.
    pub consequence: Option<String>,
    /// Whether `--discard-pending` removed the marker.
    pub discarded: bool,
}

#[derive(Serialize)]
pub struct ReconcileCommitOutput {
    pub sha: String,
    pub title: String,
}

#[derive(Serialize)]
pub struct ReconcileReviewOutput {
    pub gg_id: String,
    pub branch: String,
    pub number: u64,
}

#[derive(Serialize)]
pub struct LandResponse {
    pub version: u32,
    pub land: LandResultJson,
}

pub struct LandStreamingResponse {
    pub version: u32,
    pub command: String,
    pub event: LandStreamingEvent,
}

impl Serialize for LandStreamingResponse {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let status = match &self.event {
            LandStreamingEvent::Wait { error: Some(_), .. } => "warning",
            LandStreamingEvent::Entry { entry } if entry.error.is_some() => "error",
            LandStreamingEvent::Entry { entry } if entry.action == "skipped_closed" => "warning",
            LandStreamingEvent::Summary { result } if result.error.is_some() => "error",
            LandStreamingEvent::Summary { result } if !result.warnings.is_empty() => "warning",
            _ => "ok",
        };
        let mut value = serde_json::to_value(&self.event).map_err(serde::ser::Error::custom)?;
        let object = value
            .as_object_mut()
            .ok_or_else(|| serde::ser::Error::custom("streaming event serialized non-object"))?;
        object.insert("version".to_string(), serde_json::json!(self.version));
        object.insert("command".to_string(), serde_json::json!(self.command));
        object.insert("status".to_string(), serde_json::json!(status));
        value.serialize(serializer)
    }
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case", tag = "event")]
pub enum LandStreamingEvent {
    Start {
        stack: String,
        base: String,
        total_entries: usize,
    },
    Wait {
        position: usize,
        pr_number: u64,
        phase: String,
        poll: u64,
        elapsed_seconds: u64,
        ci_status: Option<String>,
        approved: Option<bool>,
        merge_train_status: Option<String>,
        merge_train_position: Option<usize>,
        pipeline_running: Option<bool>,
        error: Option<String>,
    },
    PipelineCheckpoint {
        pr_number: u64,
    },
    Entry {
        #[serde(flatten)]
        entry: LandedEntryJson,
    },
    Summary {
        #[serde(flatten)]
        result: LandResultJson,
    },
}

#[derive(Clone, Default, Serialize)]
pub struct LandResultJson {
    pub stack: String,
    pub base: String,
    pub landed: Vec<LandedEntryJson>,
    pub remaining: usize,
    pub cleaned: bool,
    pub warnings: Vec<String>,
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remote_deletions: Option<RemoteDeletionsJson>,
}

#[derive(Clone, Serialize)]
pub struct LandedEntryJson {
    pub position: usize,
    pub sha: String,
    pub title: String,
    pub gg_id: String,
    pub pr_number: u64,
    pub action: String,
    pub error: Option<String>,
}

// ---------------------------------------------------------------------------
// Inbox responses
// ---------------------------------------------------------------------------

pub struct InboxStreamingResponse {
    pub version: u32,
    pub command: String,
    pub event: InboxStreamingEvent,
}

impl Serialize for InboxStreamingResponse {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let mut value = serde_json::to_value(&self.event).map_err(serde::ser::Error::custom)?;
        let object = value
            .as_object_mut()
            .ok_or_else(|| serde::ser::Error::custom("streaming event serialized non-object"))?;
        object.insert("version".to_string(), serde_json::json!(self.version));
        object.insert("command".to_string(), serde_json::json!(self.command));
        value.serialize(serializer)
    }
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case", tag = "event")]
pub enum InboxStreamingEvent {
    Start {
        total_candidates: usize,
        total_stack_errors: usize,
    },
    StackError {
        stack_name: String,
        error: String,
    },
    Entry {
        completed: usize,
        total_candidates: usize,
        included: bool,
        bucket: Option<String>,
        remote_state: String,
        entry: InboxEntryJson,
    },
    EntryError {
        completed: usize,
        total_candidates: usize,
        included: bool,
        bucket: String,
        entry: InboxCandidateJson,
        error: String,
    },
    Summary {
        total_items: usize,
        buckets: InboxBucketsJson,
        stack_errors: Vec<InboxStackErrorJson>,
    },
}

#[derive(Serialize)]
pub struct InboxResponse {
    pub version: u32,
    pub total_items: usize,
    pub buckets: InboxBucketsJson,
    pub stack_errors: Vec<InboxStackErrorJson>,
}

#[derive(Serialize, Clone)]
pub struct InboxBucketsJson {
    pub refresh_failed: Vec<InboxEntryJson>,
    pub ready_to_land: Vec<InboxEntryJson>,
    pub changes_requested: Vec<InboxEntryJson>,
    pub blocked_on_ci: Vec<InboxEntryJson>,
    pub awaiting_review: Vec<InboxEntryJson>,
    pub behind_base: Vec<InboxEntryJson>,
    pub draft: Vec<InboxEntryJson>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub merged: Vec<InboxEntryJson>,
}

#[derive(Serialize, Clone)]
pub struct InboxEntryJson {
    pub stack_name: String,
    pub position: usize,
    pub sha: String,
    pub title: String,
    pub pr_number: u64,
    pub pr_url: String,
    pub ci_status: Option<String>,
    pub behind_base: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub refresh_error: Option<String>,
}

#[derive(Serialize)]
pub struct InboxCandidateJson {
    pub stack_name: String,
    pub position: usize,
    pub sha: String,
    pub title: String,
    pub pr_number: u64,
    pub behind_base: Option<usize>,
}

#[derive(Serialize)]
pub struct InboxStackErrorJson {
    pub stack_name: String,
    pub error: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::GithubStacksIntegration;
    use crate::github_stacks::{GithubStackAction, GithubStackReason, GithubStackSyncResult};
    use std::io::{self, Write};

    struct BrokenPipeWriter;

    impl Write for BrokenPipeWriter {
        fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
            Err(io::Error::new(io::ErrorKind::BrokenPipe, "closed pipe"))
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    struct TrackingWriter {
        bytes: Vec<u8>,
        flushed: bool,
    }

    impl Write for TrackingWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.bytes.extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            self.flushed = true;
            Ok(())
        }
    }

    #[test]
    fn land_wait_event_serializes_structured_heartbeat() {
        let response = LandStreamingResponse {
            version: OUTPUT_VERSION,
            command: "land".to_string(),
            event: LandStreamingEvent::Wait {
                position: 2,
                pr_number: 42,
                phase: "readiness".to_string(),
                poll: 3,
                elapsed_seconds: 20,
                ci_status: Some("running".to_string()),
                approved: Some(false),
                merge_train_status: None,
                merge_train_position: None,
                pipeline_running: None,
                error: None,
            },
        };

        let json = serde_json::to_value(&response).expect("should serialize");

        assert_eq!(json["version"], 1);
        assert_eq!(json["command"], "land");
        assert_eq!(json["status"], "ok");
        assert_eq!(json["event"], "wait");
        assert_eq!(json["position"], 2);
        assert_eq!(json["pr_number"], 42);
        assert_eq!(json["phase"], "readiness");
        assert_eq!(json["poll"], 3);
        assert_eq!(json["elapsed_seconds"], 20);
        assert_eq!(json["ci_status"], "running");
        assert_eq!(json["approved"], false);
        assert!(json["merge_train_status"].is_null());
    }

    #[test]
    fn land_summary_event_reuses_atomic_result() {
        let response = LandStreamingResponse {
            version: OUTPUT_VERSION,
            command: "land".to_string(),
            event: LandStreamingEvent::Summary {
                result: LandResultJson {
                    stack: "feat-stack".to_string(),
                    base: "main".to_string(),
                    landed: vec![LandedEntryJson {
                        position: 1,
                        sha: "abc1234".to_string(),
                        title: "First".to_string(),
                        gg_id: "c-abc1234".to_string(),
                        pr_number: 42,
                        action: "merged".to_string(),
                        error: None,
                    }],
                    remaining: 0,
                    cleaned: false,
                    warnings: vec![],
                    error: None,
                    remote_deletions: None,
                },
            },
        };

        let json = serde_json::to_value(&response).expect("should serialize");

        assert_eq!(json["status"], "ok");
        assert_eq!(json["event"], "summary");
        assert_eq!(json["stack"], "feat-stack");
        assert_eq!(json["landed"][0]["action"], "merged");
    }

    #[test]
    fn land_summary_with_warnings_has_warning_status() {
        let response = LandStreamingResponse {
            version: OUTPUT_VERSION,
            command: "land".to_string(),
            event: LandStreamingEvent::Summary {
                result: LandResultJson {
                    stack: "feat-stack".to_string(),
                    base: "main".to_string(),
                    landed: vec![],
                    remaining: 0,
                    cleaned: false,
                    warnings: vec!["cleanup skipped".to_string()],
                    error: None,
                    remote_deletions: None,
                },
            },
        };

        let json = serde_json::to_value(&response).expect("should serialize");

        assert_eq!(json["status"], "warning");
    }

    #[test]
    fn run_response_serializes() {
        let response = RunResponse {
            version: OUTPUT_VERSION,
            run: RunResultJson {
                all_passed: false,
                results: vec![RunCommitResult {
                    position: 1,
                    sha: "abc1234".to_string(),
                    title: "Test commit".to_string(),
                    passed: false,
                    commands: vec![RunCommandResult {
                        command: "cargo test".to_string(),
                        passed: false,
                        output: Some("test failed".to_string()),
                    }],
                }],
            },
        };

        let value = serde_json::to_value(&response).expect("should serialize");
        assert_eq!(value["version"], OUTPUT_VERSION);
        assert_eq!(value["run"]["all_passed"], false);
        assert_eq!(value["run"]["results"][0]["position"], 1);
        assert_eq!(value["run"]["results"][0]["commands"][0]["passed"], false);
        assert_eq!(
            value["run"]["results"][0]["commands"][0]["output"],
            "test failed"
        );
    }

    #[test]
    fn lint_response_serializes() {
        let response = LintResponse {
            version: OUTPUT_VERSION,
            lint: LintResultJson {
                all_passed: false,
                results: vec![LintCommitResult {
                    position: 1,
                    sha: "abc1234".to_string(),
                    title: "Test commit".to_string(),
                    passed: false,
                    commands: vec![LintCommandResult {
                        command: "cargo clippy".to_string(),
                        passed: false,
                        output: Some("error: warning denied".to_string()),
                    }],
                }],
            },
        };

        let value = serde_json::to_value(&response).expect("should serialize");
        assert_eq!(value["version"], OUTPUT_VERSION);
        assert_eq!(value["lint"]["all_passed"], false);
        assert_eq!(value["lint"]["results"][0]["position"], 1);
        assert_eq!(value["lint"]["results"][0]["commands"][0]["passed"], false);
        assert_eq!(
            value["lint"]["results"][0]["commands"][0]["output"],
            "error: warning denied"
        );
    }

    #[test]
    fn inbox_response_serializes() {
        let response = InboxResponse {
            version: OUTPUT_VERSION,
            total_items: 2,
            buckets: InboxBucketsJson {
                refresh_failed: vec![InboxEntryJson {
                    stack_name: "auth".to_string(),
                    position: 2,
                    sha: "def5678".to_string(),
                    title: "Refresh failed".to_string(),
                    pr_number: 42,
                    pr_url: String::new(),
                    ci_status: None,
                    behind_base: None,
                    refresh_error: Some("failed to refresh PR #42".to_string()),
                }],
                ready_to_land: vec![InboxEntryJson {
                    stack_name: "auth".to_string(),
                    position: 1,
                    sha: "abc1234".to_string(),
                    title: "Add login".to_string(),
                    pr_number: 42,
                    pr_url: "https://github.com/org/repo/pull/42".to_string(),
                    ci_status: Some("success".to_string()),
                    behind_base: None,
                    refresh_error: None,
                }],
                changes_requested: vec![],
                blocked_on_ci: vec![],
                awaiting_review: vec![],
                behind_base: vec![],
                draft: vec![],
                merged: vec![],
            },
            stack_errors: vec![],
        };

        let value = serde_json::to_value(&response).expect("should serialize");
        assert_eq!(value["version"], OUTPUT_VERSION);
        assert_eq!(value["total_items"], 2);
        assert_eq!(
            value["buckets"]["refresh_failed"][0]["refresh_error"],
            "failed to refresh PR #42"
        );
        assert_eq!(value["buckets"]["ready_to_land"][0]["pr_number"], 42);
        assert!(value["buckets"]["ready_to_land"][0]
            .get("refresh_error")
            .is_none());
        // merged bucket should be omitted when empty
        assert!(value["buckets"].get("merged").is_none());
    }

    fn inbox_streaming_entry() -> InboxEntryJson {
        InboxEntryJson {
            stack_name: "auth".to_string(),
            position: 1,
            sha: "abc1234".to_string(),
            title: "Add login".to_string(),
            pr_number: 42,
            pr_url: "https://github.com/org/repo/pull/42".to_string(),
            ci_status: Some("success".to_string()),
            behind_base: None,
            refresh_error: None,
        }
    }

    #[test]
    fn inbox_streaming_start_serializes_flat_envelope() {
        let response = InboxStreamingResponse {
            version: OUTPUT_VERSION,
            command: "inbox".to_string(),
            event: InboxStreamingEvent::Start {
                total_candidates: 2,
                total_stack_errors: 1,
            },
        };

        let json = serde_json::to_value(&response).expect("should serialize");

        assert_eq!(json["version"], 1);
        assert_eq!(json["command"], "inbox");
        assert_eq!(json["event"], "start");
        assert_eq!(json["total_candidates"], 2);
        assert_eq!(json["total_stack_errors"], 1);
    }

    #[test]
    fn inbox_streaming_included_entry_serializes_bucket() {
        let response = InboxStreamingResponse {
            version: OUTPUT_VERSION,
            command: "inbox".to_string(),
            event: InboxStreamingEvent::Entry {
                completed: 1,
                total_candidates: 2,
                included: true,
                bucket: Some("ready_to_land".to_string()),
                remote_state: "open".to_string(),
                entry: inbox_streaming_entry(),
            },
        };

        let json = serde_json::to_value(&response).expect("should serialize");

        assert_eq!(json["version"], 1);
        assert_eq!(json["command"], "inbox");
        assert_eq!(json["event"], "entry");
        assert_eq!(json["included"], true);
        assert_eq!(json["bucket"], "ready_to_land");
        assert_eq!(json["remote_state"], "open");
        assert_eq!(json["entry"]["pr_number"], 42);
    }

    #[test]
    fn inbox_streaming_excluded_merged_entry_serializes_null_bucket() {
        let response = InboxStreamingResponse {
            version: OUTPUT_VERSION,
            command: "inbox".to_string(),
            event: InboxStreamingEvent::Entry {
                completed: 2,
                total_candidates: 2,
                included: false,
                bucket: None,
                remote_state: "merged".to_string(),
                entry: inbox_streaming_entry(),
            },
        };

        let json = serde_json::to_value(&response).expect("should serialize");

        assert_eq!(json["event"], "entry");
        assert_eq!(json["included"], false);
        assert!(json["bucket"].is_null());
        assert_eq!(json["remote_state"], "merged");
    }

    #[test]
    fn inbox_streaming_entry_error_serializes_refresh_failed_bucket() {
        let response = InboxStreamingResponse {
            version: OUTPUT_VERSION,
            command: "inbox".to_string(),
            event: InboxStreamingEvent::EntryError {
                completed: 1,
                total_candidates: 1,
                included: true,
                bucket: "refresh_failed".to_string(),
                entry: InboxCandidateJson {
                    stack_name: "auth".to_string(),
                    position: 1,
                    sha: "abc1234".to_string(),
                    title: "Add login".to_string(),
                    pr_number: 42,
                    behind_base: None,
                },
                error: "provider unavailable".to_string(),
            },
        };

        let json = serde_json::to_value(&response).expect("should serialize");

        assert_eq!(json["event"], "entry_error");
        assert_eq!(json["included"], true);
        assert_eq!(json["bucket"], "refresh_failed");
        assert_eq!(json["entry"]["sha"], "abc1234");
        assert_eq!(json["error"], "provider unavailable");
    }

    #[test]
    fn inbox_streaming_summary_serializes_atomic_payload() {
        let response = InboxStreamingResponse {
            version: OUTPUT_VERSION,
            command: "inbox".to_string(),
            event: InboxStreamingEvent::Summary {
                total_items: 1,
                buckets: InboxBucketsJson {
                    refresh_failed: vec![],
                    ready_to_land: vec![inbox_streaming_entry()],
                    changes_requested: vec![],
                    blocked_on_ci: vec![],
                    awaiting_review: vec![],
                    behind_base: vec![],
                    draft: vec![],
                    merged: vec![],
                },
                stack_errors: vec![InboxStackErrorJson {
                    stack_name: "stale".to_string(),
                    error: "missing base".to_string(),
                }],
            },
        };

        let json = serde_json::to_value(&response).expect("should serialize");

        assert_eq!(json["event"], "summary");
        assert_eq!(json["total_items"], 1);
        assert_eq!(json["buckets"]["ready_to_land"][0]["pr_number"], 42);
        assert_eq!(json["stack_errors"][0]["stack_name"], "stale");
    }

    #[test]
    fn test_sync_entry_nav_comment_action_omitted_when_none() {
        let entry = SyncEntryResultJson {
            position: 1,
            sha: "abc".to_string(),
            title: "t".to_string(),
            gg_id: "c-1234567".to_string(),
            branch: "b".to_string(),
            action: "created".to_string(),
            pr_number: Some(1),
            pr_url: None,
            draft: false,
            pushed: true,
            error: None,
            nav_comment_action: None,
        };
        let json = serde_json::to_value(&entry).unwrap();
        assert!(
            json.get("nav_comment_action").is_none(),
            "field should be omitted when None"
        );
    }

    #[test]
    fn restack_response_serializes() {
        let response = RestackResponse {
            version: OUTPUT_VERSION,
            restack: RestackResultJson {
                stack_name: "my-feature".to_string(),
                total_entries: 4,
                entries_restacked: 2,
                entries_ok: 2,
                dry_run: false,
                steps: vec![
                    RestackStepJson {
                        position: 1,
                        gg_id: "c-aaa1111".to_string(),
                        title: "Add login form".to_string(),
                        action: "ok".to_string(),
                        current_parent: None,
                        expected_parent: None,
                    },
                    RestackStepJson {
                        position: 2,
                        gg_id: "c-bbb2222".to_string(),
                        title: "Add validation".to_string(),
                        action: "reattach".to_string(),
                        current_parent: Some("c-old1111".to_string()),
                        expected_parent: Some("c-aaa1111".to_string()),
                    },
                ],
            },
        };

        let value = serde_json::to_value(&response).expect("should serialize");
        assert_eq!(value["version"], OUTPUT_VERSION);
        assert_eq!(value["restack"]["stack_name"], "my-feature");
        assert_eq!(value["restack"]["entries_restacked"], 2);
        assert_eq!(value["restack"]["entries_ok"], 2);
        assert_eq!(value["restack"]["dry_run"], false);
        assert_eq!(value["restack"]["steps"][0]["action"], "ok");
        assert_eq!(value["restack"]["steps"][1]["action"], "reattach");
        assert_eq!(value["restack"]["steps"][1]["current_parent"], "c-old1111");
        assert_eq!(value["restack"]["steps"][1]["expected_parent"], "c-aaa1111");
    }

    #[test]
    fn test_sync_entry_nav_comment_action_serializes_when_some() {
        let entry = SyncEntryResultJson {
            position: 1,
            sha: "abc".to_string(),
            title: "t".to_string(),
            gg_id: "c-1234567".to_string(),
            branch: "b".to_string(),
            action: "created".to_string(),
            pr_number: Some(1),
            pr_url: None,
            draft: false,
            pushed: true,
            error: None,
            nav_comment_action: Some("created".to_string()),
        };
        let json = serde_json::to_value(&entry).unwrap();
        assert_eq!(json["nav_comment_action"], "created");
    }

    #[test]
    fn sync_streaming_event_serializes_with_tag_and_version() {
        let response = SyncStreamingResponse {
            version: OUTPUT_VERSION,
            command: "sync".to_string(),
            event: SyncStreamingEvent::Start {
                stack: "my-feature".to_string(),
                base: "main".to_string(),
                total_entries: 3,
            },
        };
        let v = serde_json::to_value(&response).unwrap();
        assert_eq!(v["version"], OUTPUT_VERSION);
        assert_eq!(v["command"], "sync");
        assert_eq!(v["status"], "ok");
        assert_eq!(v["event"], "start");
        assert_eq!(v["stack"], "my-feature");
        assert_eq!(v["base"], "main");
        assert_eq!(v["total_entries"], 3);
    }

    #[test]
    fn sync_streaming_mutation_events_serialize_exact_actions() {
        for (event, expected_event, expected_action) in [
            (
                SyncStreamingEvent::PrUpdated {
                    position: 1,
                    pr_number: 41,
                    action: "title_updated".to_string(),
                },
                "pr_updated",
                Some("title_updated"),
            ),
            (
                SyncStreamingEvent::PrUpdated {
                    position: 1,
                    pr_number: 41,
                    action: "description_updated".to_string(),
                },
                "pr_updated",
                Some("description_updated"),
            ),
            (
                SyncStreamingEvent::PrUpdated {
                    position: 1,
                    pr_number: 41,
                    action: "retargeted".to_string(),
                },
                "pr_updated",
                Some("retargeted"),
            ),
            (
                SyncStreamingEvent::PrComment {
                    position: 1,
                    pr_number: 41,
                    action: "created".to_string(),
                    error: None,
                },
                "pr_comment",
                Some("created"),
            ),
            (
                SyncStreamingEvent::PrClosed {
                    position: 1,
                    pr_number: 41,
                    error: None,
                },
                "pr_closed",
                None,
            ),
        ] {
            let response = SyncStreamingResponse {
                version: OUTPUT_VERSION,
                command: "sync".to_string(),
                event,
            };
            let value = serde_json::to_value(response).unwrap();
            assert_eq!(value["event"], expected_event);
            assert_eq!(value["status"], "ok");
            if let Some(action) = expected_action {
                assert_eq!(value["action"], action);
            }
        }
    }

    #[test]
    fn sync_streaming_mutation_error_events_serialize_error_status() {
        for event in [
            SyncStreamingEvent::PrCreateError {
                position: 1,
                branch: "user/stack--c-1234567".to_string(),
                error: "lost response".to_string(),
            },
            SyncStreamingEvent::PrComment {
                position: 1,
                pr_number: 41,
                action: "error".to_string(),
                error: Some("lost response".to_string()),
            },
            SyncStreamingEvent::PrClosed {
                position: 1,
                pr_number: 41,
                error: Some("lost response".to_string()),
            },
        ] {
            let response = SyncStreamingResponse {
                version: OUTPUT_VERSION,
                command: "sync".to_string(),
                event,
            };
            assert_eq!(serde_json::to_value(response).unwrap()["status"], "error");
        }
    }

    #[test]
    fn sync_streaming_lint_events_serialize_flat() {
        let response = SyncStreamingResponse {
            version: OUTPUT_VERSION,
            command: "sync".to_string(),
            event: SyncStreamingEvent::LintCommandDone {
                position: 2,
                command: "./lint.sh".to_string(),
                passed: false,
                duration_ms: 12,
                output: Some("boom".to_string()),
            },
        };
        let v = serde_json::to_value(&response).unwrap();
        assert_eq!(v["event"], "lint_command_done");
        assert_eq!(v["status"], "ok");
        assert_eq!(v["position"], 2);
        assert_eq!(v["duration_ms"], 12);
        assert_eq!(v["output"], "boom");

        let passed = SyncStreamingResponse {
            version: OUTPUT_VERSION,
            command: "sync".to_string(),
            event: SyncStreamingEvent::LintCommandDone {
                position: 1,
                command: "x".to_string(),
                passed: true,
                duration_ms: 1,
                output: None,
            },
        };
        let v = serde_json::to_value(&passed).unwrap();
        assert!(v.get("output").is_none());
    }

    fn created_github_stack_result() -> GithubStackSyncResult {
        GithubStackSyncResult {
            mode: GithubStacksIntegration::Auto,
            action: GithubStackAction::Created,
            reason: None,
            stack_number: Some(7),
            pr_numbers: vec![41, 42],
            message: None,
        }
    }

    #[test]
    fn sync_streaming_github_stack_event_is_flat_and_ok() {
        let response = SyncStreamingResponse {
            version: OUTPUT_VERSION,
            command: "sync".to_string(),
            event: SyncStreamingEvent::GithubStack {
                result: created_github_stack_result(),
            },
        };
        let value = serde_json::to_value(response).unwrap();
        assert_eq!(value["event"], "github_stack");
        assert_eq!(value["status"], "ok");
        assert_eq!(value["action"], "created");
        assert_eq!(value["stack_number"], 7);
    }

    #[test]
    fn sync_streaming_github_stack_warning_has_warning_status() {
        let mut result = created_github_stack_result();
        result.action = GithubStackAction::Warning;
        result.reason = Some(GithubStackReason::Diverged);
        let response = SyncStreamingResponse {
            version: OUTPUT_VERSION,
            command: "sync".to_string(),
            event: SyncStreamingEvent::GithubStack { result },
        };
        let value = serde_json::to_value(response).unwrap();
        assert_eq!(value["status"], "warning");
    }

    #[test]
    fn sync_streaming_summary_includes_entries() {
        let response = SyncStreamingResponse {
            version: OUTPUT_VERSION,
            command: "sync".to_string(),
            event: SyncStreamingEvent::Summary {
                stack: "s".to_string(),
                base: "main".to_string(),
                rebased_before_sync: false,
                warnings: vec!["w".to_string()],
                github_stack: Some(created_github_stack_result()),
                metadata: SyncMetadataJson {
                    gg_ids_added: 1,
                    gg_parents_updated: 2,
                    gg_parents_removed: 0,
                },
                entries: vec![],
                error: None,
            },
        };
        let v = serde_json::to_value(&response).unwrap();
        assert_eq!(v["event"], "summary");
        assert_eq!(v["status"], "ok");
        assert_eq!(v["metadata"]["gg_ids_added"], 1);
        assert_eq!(v["warnings"][0], "w");
        assert_eq!(v["github_stack"]["stack_number"], 7);
        assert!(v.get("error").is_none(), "success omits error: {v}");
    }

    #[test]
    fn sync_failure_summary_has_error_status_and_field() {
        let result = SyncResultJson {
            stack: "s".to_string(),
            error: Some("Push failed".to_string()),
            ..SyncResultJson::default()
        };
        let json = serde_json::to_value(SyncResponse {
            version: OUTPUT_VERSION,
            sync: result.clone(),
        })
        .unwrap();
        assert_eq!(json["sync"]["error"], "Push failed");
        let v = serde_json::to_value(SyncStreamingResponse {
            version: OUTPUT_VERSION,
            command: "sync".to_string(),
            event: SyncStreamingEvent::summary(result),
        })
        .unwrap();
        assert_eq!(v["event"], "summary");
        assert_eq!(v["status"], "error");
        assert_eq!(v["error"], "Push failed");
    }

    #[test]
    fn sync_streaming_error_status_serializes_as_error() {
        let response = SyncStreamingResponse {
            version: OUTPUT_VERSION,
            command: "sync".to_string(),
            event: SyncStreamingEvent::Error {
                message: "boom".to_string(),
            },
        };
        let v = serde_json::to_value(&response).unwrap();
        assert_eq!(v["event"], "error");
        assert_eq!(v["status"], "error");
    }

    #[test]
    fn write_streaming_line_writes_newline_and_flushes() {
        let mut writer = TrackingWriter {
            bytes: vec![],
            flushed: false,
        };

        write_streaming_line(&mut writer, r#"{"event":"start"}"#).unwrap();

        assert_eq!(
            writer.bytes,
            br#"{"event":"start"}"#.iter().copied().chain(*b"\n").collect::<Vec<_>>()
        );
        assert!(writer.flushed);
    }

    #[test]
    fn write_streaming_line_returns_broken_pipe() {
        let mut writer = BrokenPipeWriter;

        let error = write_streaming_line(&mut writer, r#"{"event":"start"}"#).unwrap_err();

        assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
    }

    #[test]
    fn ordinary_streaming_broken_pipe_exits_nonzero() {
        assert_eq!(STREAMING_ABORT_EXIT_CODE, 1);
    }
}

#[derive(Serialize)]
pub struct CleanResponse {
    pub version: u32,
    pub clean: CleanResultJson,
}

#[derive(Serialize)]
pub struct CleanResultJson {
    pub cleaned: Vec<String>,
    pub skipped: Vec<String>,
    /// Land-authorised remote branch deletions this run drained; omitted
    /// when there were none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remote_deletions: Option<RemoteDeletionsJson>,
}

/// Outcome of draining queued land deletions (`gg clean`, `gg land --clean`).
#[derive(Clone, Debug, Default, Serialize)]
pub struct RemoteDeletionsJson {
    /// Remote branches deleted at their merged head.
    pub deleted: Vec<String>,
    /// Kept for now (an open review targets it, or that could not be
    /// checked); retried by the next `gg clean`.
    pub deferred: Vec<BranchReasonJson>,
    /// Needs a decision (moved branch, uncertain earlier attempt).
    pub blocked: Vec<BranchReasonJson>,
}

#[derive(Clone, Debug, Serialize)]
pub struct BranchReasonJson {
    pub branch: String,
    pub reason: String,
}

#[derive(Serialize)]
pub struct DropResponse {
    pub version: u32,
    pub drop: DropResultJson,
}

#[derive(Serialize)]
pub struct DropResultJson {
    pub dropped: Vec<DroppedEntryJson>,
    pub remaining: usize,
}

#[derive(Serialize)]
pub struct DroppedEntryJson {
    pub position: usize,
    pub sha: String,
    pub title: String,
}

#[derive(Serialize)]
pub struct UnstackResponse {
    pub version: u32,
    pub unstack: UnstackResultJson,
}

#[derive(Serialize)]
pub struct UnstackResultJson {
    pub original_stack: String,
    pub new_stack: String,
    pub current_stack: String,
    pub split_position: usize,
    pub remaining_entries: Vec<UnstackEntryJson>,
    pub moved_entries: Vec<UnstackEntryJson>,
    pub deleted_entry_branches: Vec<String>,
    pub migrated_review_mappings: usize,
    pub sync_required: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worktree_path: Option<String>,
}

#[derive(Serialize)]
pub struct UnstackEntryJson {
    pub position: usize,
    pub sha: String,
    pub title: String,
    pub gg_id: Option<String>,
}

#[derive(Serialize)]
pub struct RestackResponse {
    pub version: u32,
    pub restack: RestackResultJson,
}

#[derive(Serialize)]
pub struct RestackResultJson {
    pub stack_name: String,
    pub total_entries: usize,
    pub entries_restacked: usize,
    pub entries_ok: usize,
    pub dry_run: bool,
    pub steps: Vec<RestackStepJson>,
}

#[derive(Serialize)]
pub struct RestackStepJson {
    pub position: usize,
    pub gg_id: String,
    pub title: String,
    pub action: String,
    pub current_parent: Option<String>,
    pub expected_parent: Option<String>,
}

#[derive(Serialize)]
pub struct LogResponse {
    pub version: u32,
    pub log: LogJson,
}

#[derive(Serialize)]
pub struct LogJson {
    pub stack: String,
    pub base: String,
    pub current_position: Option<usize>,
    pub entries: Vec<StackEntryJson>,
}

// ---------------------------------------------------------------------------
// Undo responses (task #5)
// ---------------------------------------------------------------------------

use serde_json::Value as JsonValue;

use crate::operations::{OperationKind, OperationRecord, OperationStatus, RemoteEffect};

#[derive(Serialize)]
pub struct UndoResponse {
    pub version: u32,
    pub status: UndoJsonStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub undone: Option<OperationSummaryJson>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub refusal: Option<UndoRefusalJson>,
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
pub enum UndoJsonStatus {
    Succeeded,
    Refused,
}

#[derive(Serialize)]
pub struct UndoRefusalJson {
    pub reason: UndoRefusalReason,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target: Option<OperationSummaryJson>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hints: Vec<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
pub enum UndoRefusalReason {
    Remote,
    Interrupted,
    Stale,
    UnsupportedSchema,
}

#[derive(Serialize)]
pub struct UndoListResponse {
    pub version: u32,
    pub operations: Vec<OperationSummaryJson>,
}

#[derive(Serialize)]
pub struct OperationSummaryJson {
    pub id: String,
    pub kind: String,
    pub status: String,
    pub created_at_ms: u64,
    pub args: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stack_name: Option<String>,
    pub touched_remote: bool,
    pub is_undoable: bool,
    #[serde(default)]
    pub is_undo: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub undoes: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub remote_effects: Vec<RemoteEffectJson>,
}

#[derive(Serialize)]
pub struct RemoteEffectJson {
    pub kind: String,
    #[serde(flatten)]
    pub data: JsonValue,
}

impl From<&OperationRecord> for OperationSummaryJson {
    fn from(r: &OperationRecord) -> Self {
        Self {
            id: r.id.clone(),
            kind: kind_to_snake(&r.kind),
            status: status_to_snake(&r.status),
            created_at_ms: r.created_at_ms,
            args: r.args.clone(),
            stack_name: r.stack_name.clone(),
            touched_remote: r.touched_remote,
            is_undoable: r.is_undoable_locally(),
            is_undo: matches!(r.kind, OperationKind::Undo),
            undoes: r.undoes.clone(),
            remote_effects: r.remote_effects.iter().map(Into::into).collect(),
        }
    }
}

impl From<&RemoteEffect> for RemoteEffectJson {
    fn from(eff: &RemoteEffect) -> Self {
        let mut v = serde_json::to_value(eff).unwrap_or(JsonValue::Null);
        let kind = v
            .get("kind")
            .and_then(|k| k.as_str())
            .unwrap_or("")
            .to_string();
        if let Some(obj) = v.as_object_mut() {
            obj.remove("kind");
        }
        Self { kind, data: v }
    }
}

fn kind_to_snake(k: &OperationKind) -> String {
    serde_json::to_value(k)
        .ok()
        .and_then(|v| v.as_str().map(str::to_string))
        .unwrap_or_default()
}

fn status_to_snake(s: &OperationStatus) -> String {
    serde_json::to_value(s)
        .ok()
        .and_then(|v| v.as_str().map(str::to_string))
        .unwrap_or_default()
}

#[cfg(test)]
mod undo_output_tests {
    use super::*;

    #[test]
    fn operation_summary_json_marks_undo_entry() {
        let summary = OperationSummaryJson {
            id: "op_1_a".into(),
            kind: "undo".into(),
            status: "committed".into(),
            created_at_ms: 1,
            args: vec!["undo".into()],
            stack_name: None,
            touched_remote: false,
            is_undoable: false,
            is_undo: true,
            undoes: Some("op_0_b".into()),
            remote_effects: vec![],
        };
        let v = serde_json::to_value(&summary).unwrap();
        assert_eq!(v["is_undo"], true);
        assert_eq!(v["undoes"], "op_0_b");
    }

    #[test]
    fn undo_response_refused_includes_hints() {
        let resp = UndoResponse {
            version: OUTPUT_VERSION,
            status: UndoJsonStatus::Refused,
            undone: None,
            refusal: Some(UndoRefusalJson {
                reason: UndoRefusalReason::Remote,
                message: "sync touched a remote".into(),
                target: None,
                hints: vec!["gh pr close 42".into()],
            }),
        };
        let v = serde_json::to_value(&resp).unwrap();
        assert_eq!(v["status"], "refused");
        assert_eq!(v["refusal"]["reason"], "remote");
        assert_eq!(v["refusal"]["hints"][0], "gh pr close 42");
    }

    #[test]
    fn remote_effect_json_flattens_data_fields() {
        let eff = RemoteEffect::Pushed {
            remote: "origin".into(),
            branch: "nacho/x/1".into(),
            force: true,
        };
        let rej: RemoteEffectJson = (&eff).into();
        let v = serde_json::to_value(&rej).unwrap();
        assert_eq!(v["kind"], "pushed");
        assert_eq!(v["remote"], "origin");
        assert_eq!(v["branch"], "nacho/x/1");
        assert_eq!(v["force"], true);
    }
}
