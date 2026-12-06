//! Land's GitLab landing requests as journal entries
//! (`Config::pending_remote_changes`).
//!
//! Each request is one attempt-only entry (`owed = false`), id
//! `land:gitlab:<action>:<stack>:<operation_id>`, `review` the MR, state
//! `Attempted`, and `source_operation_id` the Land operation that sent it.
//! Its kind is the slot v0.10.13 kept it in:
//! - `gitlab_landing` (`StackConfig.gitlab_landing_attempt` before the
//!   journal): `squash_disable`, `pipeline_start` and `queue_auto_merge`;
//! - `gitlab_train_queue` (`StackConfig.gitlab_merge_train_queue_attempt`):
//!   `queue_merge_train` and `requeue_merge_train`.
//!
//! A stack holds at most one entry of each kind. `target` is
//! `{"action","mr_number","target_project_id"?,"source_project_id"?,
//! "source_branch"?,"target_branch"?,"handoff"?,"pipeline_id"?}` and
//! `expected` is `{"source_oid"?}`; optional fields are omitted when absent,
//! as v0.10.11 markers lack some. `"handoff": "completed"` marks a completed
//! hand-off (the old `state: completed`), with the pipeline it started when
//! known.
//!
//! `gg reconcile` keys an entry by its operation id. An entry that does not
//! read as a request (a hand edit) is listed as `unreadable GitLab landing
//! request <id>` or `unreadable merge-train queue <id>`, keyed by its id when
//! that id does not name its stack and operation; it resolves as
//! undetermined, so `--discard-pending` can remove it.
//!
//! Clearing rule:
//! - Queue, requeue and auto-merge entries are attempt-only: the executor
//!   ([`GitLabQueueKind`]) removes them on success, on a rejection and when
//!   GitLab shows the request absent; the resolver removes them on Completed
//!   or NotApplied.
//! - Squash and pipeline entries ([`GitLabHandoffKind`]): the executor
//!   removes one when the request was not sent (revalidation said it is not
//!   needed or failed, or a pipeline rejection). On success `on_applied`
//!   keeps it with `target.handoff = "completed"`. Land removes a completed
//!   squash entry once it emits `squash_checkpoint`, and a completed pipeline
//!   entry where the completed slot was cleared: a terminal MR, a moot
//!   identity, a finished queue. The resolver turns an attempted entry into
//!   a completed one or removes it.
//! - All of them: `Config::remove_stack` drops the stack's entries, and
//!   `gg reconcile --discard-pending` removes an undetermined one.

use std::cell::RefCell;

use serde_json::{Map, Value};

use crate::config::{Config, GitLabLandingAttempt, GitLabLandingAttemptState};
use crate::error::GgError;
use crate::executor::{Observation, Precheck, RemoteChangeKind};
use crate::glab::AutoMergeResult;
use crate::journal::{ChangeKind, ChangeState, RemoteChange};
use crate::operations::RemoteEffect;
use crate::provider::{PrInfo, PrState, Provider};

/// The value of `target.handoff` on a completed hand-off.
const COMPLETED: &str = "completed";

/// The journal id of the GitLab `action` attempted by `operation_id` in
/// `stack`.
pub fn gitlab_id(action: &str, stack: &str, operation_id: &str) -> String {
    format!("land:gitlab:{action}:{stack}:{operation_id}")
}

/// Whether `change` is a completed hand-off (`target.handoff = "completed"`).
pub(crate) fn is_completed_handoff(change: &RemoteChange) -> bool {
    change.target.get("handoff").and_then(Value::as_str) == Some(COMPLETED)
}

/// Whether `kind` is one of the two GitLab landing kinds.
pub(crate) fn is_gitlab_kind(kind: ChangeKind) -> bool {
    matches!(
        kind,
        ChangeKind::GitLabLanding | ChangeKind::GitLabTrainQueue
    )
}

/// `(kind, stack, attempt)` as a journal entry of `kind`.
impl From<(ChangeKind, &str, &GitLabLandingAttempt)> for RemoteChange {
    fn from((kind, stack, attempt): (ChangeKind, &str, &GitLabLandingAttempt)) -> Self {
        let mut target = Map::new();
        target.insert("action".into(), attempt.action.clone().into());
        target.insert("mr_number".into(), attempt.mr_number.into());
        if let Some(id) = attempt.target_project_id {
            target.insert("target_project_id".into(), id.into());
        }
        if let Some(id) = attempt.source_project_id {
            target.insert("source_project_id".into(), id.into());
        }
        if let Some(branch) = &attempt.source_branch {
            target.insert("source_branch".into(), branch.clone().into());
        }
        if let Some(branch) = &attempt.target_branch {
            target.insert("target_branch".into(), branch.clone().into());
        }
        if attempt.state == GitLabLandingAttemptState::Completed {
            target.insert("handoff".into(), COMPLETED.into());
        }
        if let Some(id) = attempt.pipeline_id {
            target.insert("pipeline_id".into(), id.into());
        }
        let mut expected = Map::new();
        if let Some(oid) = &attempt.source_oid {
            expected.insert("source_oid".into(), oid.clone().into());
        }
        RemoteChange {
            id: gitlab_id(&attempt.action, stack, &attempt.operation_id),
            kind,
            stack: stack.to_string(),
            review: Some(attempt.mr_number),
            target: target.into(),
            expected: expected.into(),
            state: ChangeState::Attempted,
            source_operation_id: attempt.operation_id.clone(),
            owed: false,
        }
    }
}

impl TryFrom<&RemoteChange> for GitLabLandingAttempt {
    type Error = GgError;

    fn try_from(change: &RemoteChange) -> Result<Self, Self::Error> {
        let malformed = |why: &str| {
            GgError::Other(format!(
                "journal entry {} is not a GitLab landing request: {why}",
                change.id
            ))
        };
        let optional = |value: &Value, key: &str| -> Result<Option<Value>, GgError> {
            // A JSON `null` reads as absent, as the legacy serde slot did.
            match value.get(key) {
                None | Some(Value::Null) => Ok(None),
                Some(field) => Ok(Some(field.clone())),
            }
        };
        let text = |value: &Value, key: &str| -> Result<Option<String>, GgError> {
            optional(value, key)?
                .map(|field| {
                    field
                        .as_str()
                        .map(str::to_string)
                        .ok_or_else(|| malformed(&format!("bad {key}")))
                })
                .transpose()
        };
        let number = |value: &Value, key: &str| -> Result<Option<u64>, GgError> {
            optional(value, key)?
                .map(|field| {
                    field
                        .as_u64()
                        .ok_or_else(|| malformed(&format!("bad {key}")))
                })
                .transpose()
        };
        if !is_gitlab_kind(change.kind) {
            return Err(malformed("wrong kind"));
        }
        if change.state != ChangeState::Attempted || change.owed {
            return Err(malformed("not an attempt"));
        }
        let action = text(&change.target, "action")?.ok_or_else(|| malformed("missing action"))?;
        if gitlab_id(&action, &change.stack, &change.source_operation_id) != change.id {
            return Err(malformed(
                "id does not name its action, stack and operation",
            ));
        }
        let mr_number =
            number(&change.target, "mr_number")?.ok_or_else(|| malformed("missing mr_number"))?;
        if change.review != Some(mr_number) {
            return Err(malformed("review is not the MR"));
        }
        let state = match text(&change.target, "handoff")?.as_deref() {
            None => GitLabLandingAttemptState::Attempted,
            Some(COMPLETED) => GitLabLandingAttemptState::Completed,
            Some(_) => return Err(malformed("bad handoff")),
        };
        Ok(GitLabLandingAttempt {
            mr_number,
            action,
            operation_id: change.source_operation_id.clone(),
            state,
            target_project_id: number(&change.target, "target_project_id")?,
            source_project_id: number(&change.target, "source_project_id")?,
            source_branch: text(&change.target, "source_branch")?,
            source_oid: text(&change.expected, "source_oid")?,
            target_branch: text(&change.target, "target_branch")?,
            pipeline_id: number(&change.target, "pipeline_id")?,
        })
    }
}

/// The reconcile key of a GitLab entry: the operation that sent the request,
/// or the entry's id when that id does not name its action, stack and
/// operation.
pub(crate) fn marker_key(change: &RemoteChange) -> &str {
    let names_itself = change
        .target
        .get("action")
        .and_then(Value::as_str)
        .is_some_and(|action| {
            gitlab_id(action, &change.stack, &change.source_operation_id) == change.id
        });
    if names_itself {
        &change.source_operation_id
    } else {
        &change.id
    }
}

/// Move v0.10.13's per-stack `gitlab_landing_attempt` and
/// `gitlab_merge_train_queue_attempt` into the journal. An entry already
/// journaled for the stack and kind wins (a stack holds one of each).
pub(crate) fn translate_legacy_gitlab_landing(config: &mut Config) {
    let mut names = config.stacks.keys().cloned().collect::<Vec<_>>();
    names.sort();
    for name in names {
        let stack = config.stacks.get_mut(&name).expect("listed stack");
        let legacy = [
            (
                ChangeKind::GitLabLanding,
                stack.gitlab_landing_attempt.take(),
            ),
            (
                ChangeKind::GitLabTrainQueue,
                stack.gitlab_merge_train_queue_attempt.take(),
            ),
        ];
        for (kind, attempt) in legacy {
            let Some(attempt) = attempt else {
                continue;
            };
            let journaled = config
                .pending_remote_changes
                .iter()
                .any(|change| change.kind == kind && change.stack == name);
            if !journaled {
                config.pending_remote_changes.push(RemoteChange::from((
                    kind,
                    name.as_str(),
                    &attempt,
                )));
            }
        }
    }
}

/// The GitLab queue requests Land sends: the merge-train queue, its requeue
/// inside `--wait`, and the auto-merge queue.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GitLabQueueAction {
    /// The first merge-train queue of an entry.
    QueueMergeTrain,
    /// The merge-train requeue after a push cancelled auto-merge.
    RequeueMergeTrain,
    /// Auto-merge when the pipeline succeeds (no merge trains).
    QueueAutoMerge,
}

impl GitLabQueueAction {
    /// The action as the entry and the operation-record args name it.
    pub fn name(self) -> &'static str {
        match self {
            Self::QueueMergeTrain => "queue_merge_train",
            Self::RequeueMergeTrain => "requeue_merge_train",
            Self::QueueAutoMerge => "queue_auto_merge",
        }
    }

    /// Whether the request puts the MR on a merge train.
    fn train(self) -> bool {
        !matches!(self, Self::QueueAutoMerge)
    }

    /// The journal kind the request is kept under (the slot v0.10.13 used).
    pub fn change_kind(self) -> ChangeKind {
        if self.train() {
            ChangeKind::GitLabTrainQueue
        } else {
            ChangeKind::GitLabLanding
        }
    }
}

/// Whether GitLab shows a queue request took effect: the MR merged at the
/// recorded head, or still open at it with auto-merge set or, for a train
/// request, with a car on the train. A recorded head of `None` (a v0.10.11
/// marker) matches any head. `Err` is the reason the train could not be read.
pub(crate) fn gitlab_queued(
    attempt: &GitLabLandingAttempt,
    train: bool,
    info: &PrInfo,
) -> std::result::Result<bool, String> {
    let same_head = crate::recovery::head_matches(info, attempt.source_oid.as_deref());
    Ok(match info.state {
        PrState::Merged => same_head,
        PrState::Open | PrState::Draft if same_head => {
            if info.auto_merge {
                true
            } else if train {
                let target = attempt
                    .target_branch
                    .clone()
                    .or_else(|| info.base_branch.clone())
                    .unwrap_or_default();
                // Any car on the train, including an `idle` one still waiting
                // for its pipeline, means the queue request took effect.
                match crate::glab::find_merge_train_car(attempt.mr_number, &target) {
                    Ok(car) => car.is_some(),
                    Err(error) => {
                        return Err(format!(
                            "the merge train for !{} could not be read ({error})",
                            attempt.mr_number
                        ))
                    }
                }
            } else {
                false
            }
        }
        _ => false,
    })
}

/// Land's merge-train queue, requeue or auto-merge queue of one MR, as the
/// executor runs it.
///
/// `apply` sends the request bound to the validated head. The executor learns
/// only whether GitLab refused it; the kind keeps GitLab's answer
/// (`take_result`) and the real error (`take_failure`) for the caller, which
/// reports them as it always has. `observe` reads the MR (and, for a train
/// request, the train) once, and keeps the reason it gives for an unknown
/// outcome (`take_unknown_reason`). Land revalidates the MR before it calls
/// the executor, so `precheck` reads nothing. The request records no
/// operation effect, and a settled entry is removed.
pub struct GitLabQueueKind<'a> {
    provider: &'a Provider,
    attempt: GitLabLandingAttempt,
    action: GitLabQueueAction,
    squash: bool,
    head: String,
    result: RefCell<Option<AutoMergeResult>>,
    failure: RefCell<Option<GgError>>,
    unknown_reason: RefCell<Option<String>>,
}

impl<'a> GitLabQueueKind<'a> {
    /// The `action` request of `attempt` through `provider`, squashed or not,
    /// bound to `head`.
    pub fn new(
        provider: &'a Provider,
        attempt: GitLabLandingAttempt,
        action: GitLabQueueAction,
        squash: bool,
        head: &str,
    ) -> Self {
        Self {
            provider,
            attempt,
            action,
            squash,
            head: head.to_string(),
            result: RefCell::new(None),
            failure: RefCell::new(None),
            unknown_reason: RefCell::new(None),
        }
    }

    /// The attempt as `stack`'s journal entry.
    pub fn change(&self, stack: &str) -> RemoteChange {
        RemoteChange::from((self.action.change_kind(), stack, &self.attempt))
    }

    /// GitLab's answer to a request that succeeded.
    pub fn take_result(&self) -> Option<AutoMergeResult> {
        self.result.borrow_mut().take()
    }

    /// The request's own error, when it failed.
    pub fn take_failure(&self) -> Option<GgError> {
        self.failure.borrow_mut().take()
    }

    /// Why the last `observe` could not tell what happened, if it could not.
    pub fn take_unknown_reason(&self) -> Option<String> {
        self.unknown_reason.borrow_mut().take()
    }

    fn unknown(&self, reason: String) -> Observation {
        *self.unknown_reason.borrow_mut() = Some(reason.clone());
        Observation::Unknown(reason)
    }
}

/// What the executor sees of a failed queue request: only whether GitLab
/// refused it. The kind keeps the real error for its caller.
fn stand_in(rejected: bool) -> GgError {
    if rejected {
        GgError::ProviderRejected {
            action: "the queue request".to_string(),
            message: "refused".to_string(),
        }
    } else {
        GgError::RemoteMutationUncertain("the queue request's outcome is unknown".to_string())
    }
}

impl RemoteChangeKind for GitLabQueueKind<'_> {
    /// Land revalidates the MR right before it calls the executor, so
    /// nothing is read here.
    fn precheck(&self, _: &Config) -> crate::error::Result<Precheck> {
        Ok(Precheck::Proceed)
    }

    fn apply(&self) -> crate::error::Result<()> {
        let number = self.attempt.mr_number;
        let result = if self.action.train() {
            self.provider
                .add_to_merge_train(number, self.squash, &self.head)
        } else {
            self.provider.auto_merge_pr_when_pipeline_succeeds(
                number,
                self.squash,
                false,
                &self.head,
            )
        };
        match result {
            Ok(result) => {
                *self.result.borrow_mut() = Some(result);
                Ok(())
            }
            Err(error) => {
                let rejected = crate::provider_error::is_not_applied(&error);
                *self.failure.borrow_mut() = Some(error);
                Err(stand_in(rejected))
            }
        }
    }

    /// The MR read once, mapped by [`gitlab_queued`]; an unreadable MR or
    /// train is unknown.
    fn observe(&self) -> Observation {
        let info = match crate::recovery::read_review(self.provider, self.attempt.mr_number) {
            Ok(info) => info,
            Err(reason) => return self.unknown(reason),
        };
        match gitlab_queued(&self.attempt, self.action.train(), &info) {
            Ok(true) => Observation::Applied,
            Ok(false) => Observation::Absent,
            Err(reason) => self.unknown(reason),
        }
    }

    fn effect(&self) -> RemoteEffect {
        unreachable!("a GitLab queue request records no effect (see `recorded_effect`)")
    }

    /// Land has never recorded a queue request as an operation effect.
    fn recorded_effect(&self) -> Option<RemoteEffect> {
        None
    }
}

/// The GitLab hand-off requests Land sends before it queues an MR: turning
/// its squash setting off (`--no-squash`) and starting its missing pipeline
/// (merge trains with `--wait`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GitLabHandoffAction {
    /// Turn the MR's squash setting off.
    SquashDisable,
    /// Start the MR's missing pipeline.
    PipelineStart,
}

impl GitLabHandoffAction {
    /// The action as the entry and the operation-record args name it.
    pub fn name(self) -> &'static str {
        match self {
            Self::SquashDisable => "squash_disable",
            Self::PipelineStart => "pipeline_start",
        }
    }

    /// The request as Land's unresolved-outcome error names it.
    fn request(self) -> &'static str {
        match self {
            Self::SquashDisable => "squash update",
            Self::PipelineStart => "pipeline creation",
        }
    }
}

/// How a hand-off request failed with an unknown outcome.
#[derive(Debug)]
pub enum HandoffFailure {
    /// The request itself failed.
    Request(GgError),
    /// GitLab answered the squash update with an MR Land could not verify.
    Unverified,
}

/// Land's squash update or pipeline start of one MR, as the executor runs it.
///
/// - `confirm` revalidates right before the request, after the barrier and
///   the entry: the project's squash policy (squash), the MR read again,
///   its identity, whether the request is still needed (squash still on, no
///   pipeline yet; `AlreadyDone` otherwise) and its approval.
/// - `apply` sends the request. Every squash failure is an unknown outcome,
///   as `disable_mr_squash` reports none as a refusal; so is a squash answer
///   that does not show the MR, unchanged, with squash off. A pipeline
///   refusal is a rejection. The kind keeps the started pipeline
///   (`pipeline_id`) and the failure (`take_failure`).
/// - `observe`: in `Mode::Execute` an unknown outcome is left to the next
///   `gg land` without a read; in `Mode::Resolve` it reads the MR once.
/// - `on_applied` keeps the entry as the completed hand-off
///   (`target.handoff = "completed"`, with the pipeline started). Neither
///   request records an effect through the executor: Land records the squash
///   update's `PrSquashUpdated` when it finalizes the segment, after the
///   completed entry is saved.
pub struct GitLabHandoffKind {
    mode: crate::review_creation::Mode,
    action: GitLabHandoffAction,
    attempt: GitLabLandingAttempt,
    base: String,
    pipeline_id: RefCell<Option<u64>>,
    failure: RefCell<Option<HandoffFailure>>,
}

impl GitLabHandoffKind {
    /// The `action` request of `attempt`, run by `mode`, for an MR that
    /// targets `base`.
    pub fn new(
        mode: crate::review_creation::Mode,
        action: GitLabHandoffAction,
        attempt: GitLabLandingAttempt,
        base: &str,
    ) -> Self {
        Self {
            mode,
            action,
            attempt,
            base: base.to_string(),
            pipeline_id: RefCell::new(None),
            failure: RefCell::new(None),
        }
    }

    /// The request.
    pub fn action(&self) -> GitLabHandoffAction {
        self.action
    }

    /// The attempt the request is journaled as.
    pub fn attempt(&self) -> &GitLabLandingAttempt {
        &self.attempt
    }

    /// The attempt as `stack`'s journal entry.
    pub fn change(&self, stack: &str) -> RemoteChange {
        RemoteChange::from((ChangeKind::GitLabLanding, stack, &self.attempt))
    }

    /// The pipeline the request started, or `observe` found.
    pub fn pipeline_id(&self) -> Option<u64> {
        *self.pipeline_id.borrow()
    }

    /// Why the request's outcome is unknown, when it is.
    pub fn take_failure(&self) -> Option<HandoffFailure> {
        self.failure.borrow_mut().take()
    }

    /// The reason Land gives for a request whose outcome is unknown.
    pub fn unresolved_reason(&self, error: &GgError) -> String {
        format!(
            "{} for MR !{} is unresolved: {error}; gg will not resubmit it",
            self.action.request(),
            self.attempt.mr_number
        )
    }

    fn unknown(&self, failure: HandoffFailure) -> GgError {
        *self.failure.borrow_mut() = Some(failure);
        GgError::RemoteMutationUncertain("the hand-off request's outcome is unknown".to_string())
    }

    /// The MR as GitLab shows it, after an unknown outcome.
    fn resolve(&self) -> Observation {
        let number = self.attempt.mr_number;
        let mr = match crate::glab::read_landing_merge_request(number) {
            Ok(mr) => mr,
            Err(error) => {
                return Observation::Unknown(format!("MR !{number} could not be read ({error})"))
            }
        };
        if mr.iid.is_some_and(|iid| iid != number) {
            return Observation::Unknown(format!(
                "GitLab answered for another MR instead of !{number}"
            ));
        }
        match self.action {
            GitLabHandoffAction::SquashDisable if mr.squash => Observation::Absent,
            GitLabHandoffAction::SquashDisable => Observation::Applied,
            GitLabHandoffAction::PipelineStart => match handoff_pipeline(&self.attempt, &mr) {
                Ok(None) => Observation::Absent,
                Ok(Some(id)) => {
                    *self.pipeline_id.borrow_mut() = Some(id);
                    Observation::Applied
                }
                Err(reason) => Observation::Unknown(reason),
            },
        }
    }
}

/// The head pipeline of an MR whose pipeline start is unresolved:
/// `Ok(Some(id))` when it has one for the recorded head, `Ok(None)` when it
/// is at the recorded head with none, `Err` with the reason otherwise.
fn handoff_pipeline(
    attempt: &GitLabLandingAttempt,
    mr: &crate::glab::LandingMergeRequest,
) -> std::result::Result<Option<u64>, String> {
    let at_head = attempt.source_oid.is_some() && mr.sha == attempt.source_oid;
    if !at_head {
        return Err(format!(
            "MR !{} is no longer at the recorded head {}",
            attempt.mr_number,
            attempt.source_oid.as_deref().unwrap_or("(unknown)")
        ));
    }
    match mr.extra.get("head_pipeline") {
        Some(Value::Null) => Ok(None),
        Some(Value::Object(pipeline)) => {
            let sha = pipeline.get("sha").and_then(Value::as_str);
            let id = pipeline.get("id").and_then(Value::as_u64);
            match (id, sha) {
                (Some(id), None) => Ok(Some(id)),
                (Some(id), Some(sha)) if Some(sha) == attempt.source_oid.as_deref() => Ok(Some(id)),
                _ => Err(format!(
                    "MR !{} has a head pipeline that does not match the recorded head",
                    attempt.mr_number
                )),
            }
        }
        _ => Err(format!(
            "MR !{} reports no readable pipeline state",
            attempt.mr_number
        )),
    }
}

impl RemoteChangeKind for GitLabHandoffKind {
    /// Land reads the MR before it opens the segment; the revalidation runs
    /// in `confirm`, after the barrier and the entry.
    fn precheck(&self, _: &Config) -> crate::error::Result<Precheck> {
        Ok(Precheck::Proceed)
    }

    fn confirm(&self, _: &Config) -> crate::error::Result<Precheck> {
        use crate::commands::land::{
            no_squash_refusal, pipeline_identity, pipeline_identity_matches, pipeline_is_missing,
            require_fresh_approval,
        };
        let number = self.attempt.mr_number;
        let identity = pipeline_identity(&self.attempt)?;
        if self.action == GitLabHandoffAction::SquashDisable {
            let policy = crate::glab::get_project_merge_settings()?;
            if let Some(error) = no_squash_refusal(false, policy.squash_option.as_deref()) {
                return Err(GgError::Other(error));
            }
        }
        let fresh = crate::glab::read_landing_merge_request(number)?;
        crate::glab::validate_landing_merge_request(number, &self.base, &fresh)?;
        if !pipeline_identity_matches(&fresh, &identity) {
            let what = match self.action {
                GitLabHandoffAction::SquashDisable => "squash",
                GitLabHandoffAction::PipelineStart => "pipeline",
            };
            return Err(GgError::Other(format!(
                "GitLab {what} identity changed for MR !{number}"
            )));
        }
        let needed = match self.action {
            GitLabHandoffAction::SquashDisable => fresh.squash,
            GitLabHandoffAction::PipelineStart => pipeline_is_missing(number, &fresh)?,
        };
        if !needed {
            return Ok(Precheck::AlreadyDone);
        }
        require_fresh_approval(&Provider::GitLab, number, false)?;
        Ok(Precheck::Proceed)
    }

    fn apply(&self) -> crate::error::Result<()> {
        use crate::commands::land::{pipeline_identity, pipeline_identity_matches};
        let number = self.attempt.mr_number;
        let identity = pipeline_identity(&self.attempt).expect("`confirm` checked the identity");
        match self.action {
            GitLabHandoffAction::SquashDisable => {
                let updated = crate::glab::disable_mr_squash(number)
                    .map_err(|error| self.unknown(HandoffFailure::Request(error)))?;
                if crate::glab::validate_landing_merge_request(number, &self.base, &updated)
                    .is_err()
                    || !pipeline_identity_matches(&updated, &identity)
                    || updated.squash
                {
                    return Err(self.unknown(HandoffFailure::Unverified));
                }
                Ok(())
            }
            GitLabHandoffAction::PipelineStart => {
                match crate::glab::start_mr_pipeline(identity.target_project_id(), number) {
                    Ok(id) => {
                        *self.pipeline_id.borrow_mut() = Some(id);
                        Ok(())
                    }
                    Err(error) if crate::provider_error::is_not_applied(&error) => Err(error),
                    Err(error) => Err(self.unknown(HandoffFailure::Request(error))),
                }
            }
        }
    }

    /// Land leaves an unknown outcome to the next `gg land` and reads
    /// nothing; the resolver reads the MR once.
    fn observe(&self) -> Observation {
        match self.mode {
            crate::review_creation::Mode::Execute => {
                Observation::Unknown("the next `gg land` settles it from GitLab".to_string())
            }
            crate::review_creation::Mode::Resolve => self.resolve(),
        }
    }

    /// What a squash update that took effect records (Land adds it when it
    /// finalizes the segment; see `recorded_effect`).
    fn effect(&self) -> RemoteEffect {
        match self.action {
            GitLabHandoffAction::SquashDisable => RemoteEffect::PrSquashUpdated {
                number: self.attempt.mr_number,
                squash: false,
            },
            GitLabHandoffAction::PipelineStart => {
                unreachable!("a pipeline start records no effect (see `recorded_effect`)")
            }
        }
    }

    /// Nothing through the executor: a squash update's effect is recorded by
    /// Land at finalize, after the completed entry is saved, since an
    /// attempted entry over a record that holds the effect does not validate.
    fn recorded_effect(&self) -> Option<RemoteEffect> {
        None
    }

    /// Keep the entry as the completed hand-off, with the pipeline started.
    fn on_applied(&self, config: &mut Config, id: &str) {
        let Some(entry) = config
            .pending_remote_changes
            .iter_mut()
            .find(|change| change.id == id)
        else {
            return;
        };
        let completed = GitLabLandingAttempt {
            state: GitLabLandingAttemptState::Completed,
            pipeline_id: self.pipeline_id(),
            ..self.attempt.clone()
        };
        let stack = entry.stack.clone();
        *entry = RemoteChange::from((ChangeKind::GitLabLanding, stack.as_str(), &completed));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Config, GitLabLandingAttempt, GitLabLandingAttemptState};
    use crate::journal::{ChangeKind, ChangeState, RemoteChange};
    use serde_json::{json, Value};

    fn attempt(action: &str, operation_id: &str) -> GitLabLandingAttempt {
        GitLabLandingAttempt {
            mr_number: 41,
            action: action.to_string(),
            operation_id: operation_id.to_string(),
            state: GitLabLandingAttemptState::Attempted,
            target_project_id: Some(7),
            source_project_id: Some(8),
            source_branch: Some("u/s--c-1111111".to_string()),
            source_oid: Some("1111111111111111111111111111111111111111".to_string()),
            target_branch: Some("main".to_string()),
            pipeline_id: None,
        }
    }

    /// A v0.10.11 train attempt: no identity beyond the MR and target.
    fn bare(action: &str, operation_id: &str) -> GitLabLandingAttempt {
        GitLabLandingAttempt {
            target_project_id: None,
            source_project_id: None,
            source_branch: None,
            source_oid: None,
            ..attempt(action, operation_id)
        }
    }

    fn completed_pipeline(operation_id: &str, pipeline_id: Option<u64>) -> GitLabLandingAttempt {
        GitLabLandingAttempt {
            state: GitLabLandingAttemptState::Completed,
            pipeline_id,
            ..attempt("pipeline_start", operation_id)
        }
    }

    #[test]
    fn gitlab_id_names_action_stack_and_operation() {
        assert_eq!(
            gitlab_id("queue_merge_train", "s", "op_1"),
            "land:gitlab:queue_merge_train:s:op_1"
        );
    }

    #[test]
    fn gitlab_entry_round_trips_every_shape() {
        let attempted = attempt("squash_disable", "op_squash");
        let change = RemoteChange::from((ChangeKind::GitLabLanding, "s", &attempted));
        assert_eq!(change.id, "land:gitlab:squash_disable:s:op_squash");
        assert_eq!(change.kind, ChangeKind::GitLabLanding);
        assert_eq!(change.stack, "s");
        assert_eq!(change.review, Some(41));
        assert_eq!(change.state, ChangeState::Attempted);
        assert_eq!(change.source_operation_id, "op_squash");
        assert!(!change.owed);
        assert_eq!(
            change.target,
            json!({
                "action": "squash_disable",
                "mr_number": 41,
                "target_project_id": 7,
                "source_project_id": 8,
                "source_branch": "u/s--c-1111111",
                "target_branch": "main",
            })
        );
        assert_eq!(
            change.expected,
            json!({"source_oid": "1111111111111111111111111111111111111111"})
        );
        assert_eq!(GitLabLandingAttempt::try_from(&change).unwrap(), attempted);

        // Optional fields stay absent; a completed hand-off says so, with or without its id.
        let train = bare("queue_merge_train", "op_train");
        let change = RemoteChange::from((ChangeKind::GitLabTrainQueue, "s", &train));
        assert_eq!(
            change.target,
            json!({"action": "queue_merge_train", "mr_number": 41, "target_branch": "main"})
        );
        assert_eq!(change.expected, json!({}));
        assert_eq!(GitLabLandingAttempt::try_from(&change).unwrap(), train);
        for pipeline_id in [Some(4242), None] {
            let handoff = completed_pipeline("op_pipeline", pipeline_id);
            let change = RemoteChange::from((ChangeKind::GitLabLanding, "s", &handoff));
            assert_eq!(change.target["handoff"], "completed");
            assert_eq!(
                change.target.get("pipeline_id"),
                pipeline_id.map(Value::from).as_ref()
            );
            assert_eq!(change.state, ChangeState::Attempted);
            assert_eq!(GitLabLandingAttempt::try_from(&change).unwrap(), handoff);
        }
    }

    #[test]
    fn malformed_gitlab_entry_names_itself() {
        let entry = || RemoteChange::from((ChangeKind::GitLabLanding, "s", &attempt("x", "op")));
        let mut missing = entry();
        missing.target.as_object_mut().unwrap().remove("mr_number");
        assert_eq!(
            GitLabLandingAttempt::try_from(&missing)
                .unwrap_err()
                .to_string(),
            "journal entry land:gitlab:x:s:op is not a GitLab landing request: missing mr_number"
        );
        let mut moved = entry();
        moved.stack = "other".to_string();
        assert!(GitLabLandingAttempt::try_from(&moved).is_err());
        let mut wrong_kind = entry();
        wrong_kind.kind = ChangeKind::DirectMerge;
        assert!(GitLabLandingAttempt::try_from(&wrong_kind).is_err());
        let mut other_review = entry();
        other_review.review = Some(42);
        assert!(GitLabLandingAttempt::try_from(&other_review).is_err());
        let mut bad_handoff = entry();
        bad_handoff.target["handoff"] = json!("maybe");
        assert!(GitLabLandingAttempt::try_from(&bad_handoff).is_err());
        let mut bad_oid = entry();
        bad_oid.expected["source_oid"] = json!(7);
        assert!(GitLabLandingAttempt::try_from(&bad_oid).is_err());
    }

    #[test]
    fn null_optional_field_reads_as_absent() {
        let mut change = RemoteChange::from((
            ChangeKind::GitLabLanding,
            "s",
            &attempt("squash_disable", "op"),
        ));
        change.expected["source_oid"] = Value::Null;
        change.target["pipeline_id"] = Value::Null;
        let read = GitLabLandingAttempt::try_from(&change).unwrap();
        assert_eq!(read.source_oid, None);
        assert_eq!(read.pipeline_id, None);
    }

    /// A config as v0.10.13 saved it, with both slots on stack `s`: a completed pipeline
    /// hand-off and a v0.10.11 train attempt, and a completed squash hand-off on `t`.
    fn legacy_on_disk() -> Value {
        json!({
            "schema_version": 2,
            "stacks": {
                "s": {
                    "mrs": {"c-1111111": 41},
                    "gitlab_landing_attempt": {
                        "mr_number": 41,
                        "action": "pipeline_start",
                        "operation_id": "op_pipeline",
                        "state": "completed",
                        "target_project_id": 7,
                        "source_project_id": 8,
                        "source_branch": "u/s--c-1111111",
                        "source_oid": "1111111111111111111111111111111111111111",
                        "target_branch": "main",
                        "pipeline_id": 4242,
                    },
                    "gitlab_merge_train_queue_attempt": {
                        "mr_number": 41,
                        "action": "queue_merge_train",
                        "operation_id": "op_train",
                        "target_branch": "main",
                    },
                },
                "t": {
                    "gitlab_landing_attempt": {
                        "mr_number": 41,
                        "action": "squash_disable",
                        "operation_id": "op_squash",
                        "state": "completed",
                        "target_project_id": 7,
                        "source_project_id": 8,
                        "source_branch": "u/s--c-1111111",
                        "source_oid": "1111111111111111111111111111111111111111",
                        "target_branch": "main",
                    },
                },
            },
        })
    }

    #[test]
    fn translate_legacy_gitlab_landing_keeps_every_field_and_state() {
        let config: Config = serde_json::from_value(legacy_on_disk()).unwrap();
        for stack in config.stacks.values() {
            assert!(stack.gitlab_landing_attempt.is_none());
            assert!(stack.gitlab_merge_train_queue_attempt.is_none());
        }
        let pipeline = completed_pipeline("op_pipeline", Some(4242));
        let train = bare("queue_merge_train", "op_train");
        let squash = GitLabLandingAttempt {
            state: GitLabLandingAttemptState::Completed,
            ..attempt("squash_disable", "op_squash")
        };
        assert_eq!(
            config.pending_remote_changes,
            [
                RemoteChange::from((ChangeKind::GitLabLanding, "s", &pipeline)),
                RemoteChange::from((ChangeKind::GitLabTrainQueue, "s", &train)),
                RemoteChange::from((ChangeKind::GitLabLanding, "t", &squash)),
            ]
        );
        assert_eq!(config.gitlab_landing_attempt("s"), Some(pipeline));
        assert_eq!(config.gitlab_merge_train_queue_attempt("s"), Some(train));
        assert_eq!(config.gitlab_landing_attempt("t"), Some(squash));
        assert_eq!(config.gitlab_merge_train_queue_attempt("t"), None);
    }

    // -- GitLabQueueKind -------------------------------------------------------

    const HEAD: &str = "1111111111111111111111111111111111111111";
    const MOVED: &str = "2222222222222222222222222222222222222222";

    /// A `glab` on `PATH` that logs every call to `calls`: `mr view` prints
    /// `mr` (or fails like a dropped connection without it); a merge-train
    /// read prints `train`, fails on `train_fail`, or answers 404; a
    /// landing request fails with `request.err` when present, else prints
    /// `request.out` (or `{}`).
    #[cfg(unix)]
    struct GlabFake {
        _lock: std::sync::MutexGuard<'static, ()>,
        dir: tempfile::TempDir,
        old_path: Option<std::ffi::OsString>,
    }

    #[cfg(unix)]
    impl GlabFake {
        fn new() -> Self {
            use std::os::unix::fs::PermissionsExt;
            let lock = crate::PATH_FAKE_LOCK
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let dir = tempfile::tempdir().unwrap();
            let script = dir.path().join("glab");
            std::fs::write(
                &script,
                format!(
                    r#"#!/bin/sh
d='{dir}'
echo "$*" >> "$d/calls"
if [ "$1 $2" = "mr view" ] && [ -f "$d/mr" ]; then cat "$d/mr"; exit 0; fi
case "$*" in
  *-X\ POST*|*--method\ PUT*)
    if [ -f "$d/request.err" ]; then cat "$d/request.err" >&2; exit 1; fi
    if [ -f "$d/request.out" ]; then cat "$d/request.out"; exit 0; fi
    echo '{{}}'; exit 0;;
esac
if [ "$1" = api ]; then case "$2" in *merge_trains*)
  if [ -f "$d/train_fail" ]; then echo 'dial tcp: connection refused' >&2; exit 1; fi
  if [ -f "$d/train" ]; then cat "$d/train"; exit 0; fi
  echo '404 Not Found' >&2; exit 1;;
esac; fi
echo 'dial tcp: connection refused' >&2
exit 1
"#,
                    dir = dir.path().display()
                ),
            )
            .unwrap();
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
            let old_path = std::env::var_os("PATH");
            let path = format!(
                "{}:{}",
                dir.path().display(),
                old_path.as_deref().unwrap_or_default().to_string_lossy()
            );
            unsafe { std::env::set_var("PATH", path) };
            Self {
                _lock: lock,
                dir,
                old_path,
            }
        }

        /// Answer `mr view` with MR `iid` in `state` at `head`.
        fn mr(&self, iid: u64, state: &str, head: &str, auto_merge: bool) {
            self.write(
                "mr",
                &json!({
                    "iid": iid, "title": "entry", "state": state,
                    "web_url": "https://example.test/41", "source_branch": "u/s--c-1111111",
                    "target_branch": "main", "sha": head,
                    "merge_when_pipeline_succeeds": auto_merge
                })
                .to_string(),
            );
        }

        /// Put MR !41 on the train as a car in `status`.
        fn car(&self, status: &str) {
            self.write(
                "train",
                &json!({"merge_request": {"iid": 41}, "status": status}).to_string(),
            );
        }

        fn write(&self, name: &str, contents: &str) {
            std::fs::write(self.dir.path().join(name), contents).unwrap();
        }

        fn read(&self, name: &str) -> String {
            std::fs::read_to_string(self.dir.path().join(name)).unwrap()
        }

        fn remove(&self, name: &str) {
            let _ = std::fs::remove_file(self.dir.path().join(name));
        }

        fn calls(&self) -> String {
            std::fs::read_to_string(self.dir.path().join("calls")).unwrap_or_default()
        }
    }

    #[cfg(unix)]
    impl Drop for GlabFake {
        fn drop(&mut self) {
            unsafe {
                match self.old_path.take() {
                    Some(path) => std::env::set_var("PATH", path),
                    None => std::env::remove_var("PATH"),
                }
            }
        }
    }

    fn queue_kind(provider: &Provider, action: GitLabQueueAction) -> GitLabQueueKind<'_> {
        GitLabQueueKind::new(
            provider,
            GitLabLandingAttempt {
                source_oid: Some(HEAD.to_string()),
                ..attempt(action.name(), "op_queue")
            },
            action,
            true,
            HEAD,
        )
    }

    #[cfg(unix)]
    #[test]
    fn queue_observe_maps_every_forge_state() {
        let fake = GlabFake::new();
        let provider = Provider::GitLab;
        for action in [
            GitLabQueueAction::QueueMergeTrain,
            GitLabQueueAction::RequeueMergeTrain,
        ] {
            let kind = queue_kind(&provider, action);
            assert_eq!(
                kind.precheck(&Config::default()).unwrap(),
                Precheck::Proceed
            );
            assert_eq!(kind.recorded_effect(), None);

            // Merged at the recorded head: queued.
            fake.remove("train");
            fake.mr(41, "merged", HEAD, false);
            assert_eq!(kind.observe(), Observation::Applied, "{action:?}");
            // Open at the recorded head with auto-merge set: queued.
            fake.mr(41, "opened", HEAD, true);
            assert_eq!(kind.observe(), Observation::Applied, "{action:?}");
            // Open at the head on the train, even as an idle car: queued.
            fake.mr(41, "opened", HEAD, false);
            for status in ["fresh", "idle"] {
                fake.car(status);
                assert_eq!(kind.observe(), Observation::Applied, "{action:?} {status}");
            }
            // Open at the head and off the train: not applied.
            fake.remove("train");
            assert_eq!(kind.observe(), Observation::Absent, "{action:?}");
            assert_eq!(kind.take_unknown_reason(), None);
            // Merged or open at another head, or closed: not applied.
            fake.car("fresh");
            for (state, head) in [("merged", MOVED), ("opened", MOVED), ("closed", HEAD)] {
                fake.mr(41, state, head, true);
                assert_eq!(
                    kind.observe(),
                    Observation::Absent,
                    "{action:?} {state} at {head}"
                );
            }

            // The train cannot be read.
            fake.mr(41, "opened", HEAD, false);
            fake.write("train_fail", "");
            let observed = kind.observe();
            assert!(
                matches!(&observed, Observation::Unknown(reason)
                    if reason.starts_with("the merge train for !41 could not be read (")),
                "{action:?}: {observed:?}"
            );
            assert!(kind
                .take_unknown_reason()
                .is_some_and(|reason| reason.starts_with("the merge train for !41")));
            assert_eq!(kind.take_unknown_reason(), None);
            fake.remove("train_fail");

            // The MR cannot be read, or GitLab answers for another MR.
            fake.remove("mr");
            assert!(
                matches!(kind.observe(), Observation::Unknown(reason)
                    if reason.starts_with("MR !41 could not be read (")),
                "{action:?}"
            );
            fake.mr(42, "merged", HEAD, false);
            assert_eq!(
                kind.observe(),
                Observation::Unknown("the provider answered for !42 instead of !41".to_string())
            );
        }

        // A v0.10.11 attempt recorded no head: any head matches.
        let bare = GitLabQueueKind::new(
            &provider,
            GitLabLandingAttempt {
                source_oid: None,
                ..attempt("queue_merge_train", "op_queue")
            },
            GitLabQueueAction::QueueMergeTrain,
            true,
            HEAD,
        );
        fake.mr(41, "merged", MOVED, false);
        assert_eq!(bare.observe(), Observation::Applied);
        assert!(fake.calls().lines().all(|call| !call.contains("-X POST")));
    }

    #[cfg(unix)]
    #[test]
    fn auto_merge_observe_never_reads_the_train() {
        let fake = GlabFake::new();
        let provider = Provider::GitLab;
        let kind = queue_kind(&provider, GitLabQueueAction::QueueAutoMerge);
        // On the train, and the train unreadable: neither is consulted.
        fake.car("fresh");
        fake.mr(41, "opened", HEAD, false);
        assert_eq!(kind.observe(), Observation::Absent);
        fake.write("train_fail", "");
        assert_eq!(kind.observe(), Observation::Absent);
        fake.mr(41, "opened", HEAD, true);
        assert_eq!(kind.observe(), Observation::Applied);
        fake.mr(41, "merged", HEAD, false);
        assert_eq!(kind.observe(), Observation::Applied);
        let calls = fake.calls();
        assert!(!calls.contains("merge_trains"), "{calls}");
        assert_eq!(calls.lines().count(), 4, "{calls}");
    }

    #[cfg(unix)]
    #[test]
    fn queue_apply_stashes_the_result_and_the_real_error() {
        let fake = GlabFake::new();
        let provider = Provider::GitLab;
        for action in [
            GitLabQueueAction::QueueMergeTrain,
            GitLabQueueAction::QueueAutoMerge,
        ] {
            // Queued, bound to the recorded head.
            fake.remove("request.err");
            let kind = queue_kind(&provider, action);
            kind.apply().unwrap();
            assert_eq!(kind.take_result(), Some(AutoMergeResult::Queued));
            assert!(kind.take_failure().is_none());
            let calls = fake.calls();
            let request = calls.lines().last().unwrap();
            assert!(request.contains(&format!("sha={HEAD}")), "{request}");
            assert!(request.contains("squash=true"), "{request}");

            // Already queued.
            fake.write("request.err", "409 already set to Auto-Merge");
            let kind = queue_kind(&provider, action);
            kind.apply().unwrap();
            assert_eq!(kind.take_result(), Some(AutoMergeResult::AlreadyQueued));

            // Refused: the executor sees a rejection, the caller the real error.
            fake.write(
                "request.err",
                r#"glab: 422 Unprocessable Entity: {"message":"cannot be added"}"#,
            );
            let kind = queue_kind(&provider, action);
            let error = kind.apply().unwrap_err();
            assert!(crate::provider_error::is_not_applied(&error), "{error:?}");
            let failure = kind.take_failure().unwrap();
            assert!(crate::provider_error::is_not_applied(&failure));
            assert!(failure.to_string().contains("cannot be added"), "{failure}");
            assert_eq!(kind.take_result(), None);

            // A dropped connection is an unknown outcome.
            fake.write("request.err", "dial tcp: connection refused");
            let kind = queue_kind(&provider, action);
            let error = kind.apply().unwrap_err();
            assert!(!crate::provider_error::is_not_applied(&error), "{error:?}");
            assert!(kind.take_failure().is_some());
        }
    }

    #[test]
    fn queue_kind_journals_its_attempt_and_removes_it_once_applied() {
        let provider = Provider::GitLab;
        for (action, kind_of) in [
            (
                GitLabQueueAction::QueueMergeTrain,
                ChangeKind::GitLabTrainQueue,
            ),
            (
                GitLabQueueAction::RequeueMergeTrain,
                ChangeKind::GitLabTrainQueue,
            ),
            (GitLabQueueAction::QueueAutoMerge, ChangeKind::GitLabLanding),
        ] {
            let kind = queue_kind(&provider, action);
            let change = kind.change("s");
            assert_eq!(change.kind, kind_of);
            assert_eq!(
                change.id,
                format!("land:gitlab:{}:s:op_queue", action.name())
            );
            assert_eq!(
                GitLabLandingAttempt::try_from(&change).unwrap(),
                kind.attempt
            );
            let mut config = Config {
                pending_remote_changes: vec![change.clone()],
                ..Config::default()
            };
            kind.on_applied(&mut config, &change.id);
            assert!(config.pending_remote_changes.is_empty(), "{action:?}");
        }
    }

    // -- GitLabHandoffKind -----------------------------------------------------

    fn handoff_kind(
        mode: crate::review_creation::Mode,
        action: GitLabHandoffAction,
    ) -> GitLabHandoffKind {
        GitLabHandoffKind::new(mode, action, attempt(action.name(), "op_handoff"), "main")
    }

    /// In `Mode::Execute` an unknown outcome is left to the next `gg land`:
    /// `observe` makes no GitLab call at all. Every squash failure is an
    /// unknown outcome (B2), a pipeline refusal a rejection.
    #[cfg(unix)]
    #[test]
    fn handoff_execute_mode_reads_nothing() {
        use crate::review_creation::Mode;
        let fake = GlabFake::new();
        for (action, what) in [
            (GitLabHandoffAction::SquashDisable, "squash update"),
            (GitLabHandoffAction::PipelineStart, "pipeline creation"),
        ] {
            let kind = handoff_kind(Mode::Execute, action);
            assert_eq!(kind.recorded_effect(), None);
            assert_eq!(
                kind.precheck(&Config::default()).unwrap(),
                Precheck::Proceed
            );

            // A dropped connection: unknown, and observe asks nothing.
            fake.write("request.err", "dial tcp: connection refused");
            let error = kind.apply().unwrap_err();
            assert!(!crate::provider_error::is_not_applied(&error), "{action:?}");
            fake.remove("calls");
            let observed = kind.observe();
            assert!(matches!(observed, Observation::Unknown(_)), "{observed:?}");
            assert_eq!(fake.calls(), "", "{action:?} read GitLab in Mode::Execute");
            let Some(HandoffFailure::Request(request)) = kind.take_failure() else {
                panic!("{action:?} kept no failure");
            };
            assert_eq!(
                kind.unresolved_reason(&request),
                format!("{what} for MR !41 is unresolved: {request}; gg will not resubmit it")
            );
        }

        // GitLab refusing the squash update is still an unknown outcome.
        fake.write(
            "request.err",
            r#"glab: 403 Forbidden: {"message":"403 Forbidden"}"#,
        );
        let squash = handoff_kind(Mode::Execute, GitLabHandoffAction::SquashDisable);
        assert!(!crate::provider_error::is_not_applied(
            &squash.apply().unwrap_err()
        ));
        assert!(matches!(
            squash.take_failure(),
            Some(HandoffFailure::Request(_))
        ));
        // A squash answer that does not show squash off is unverified.
        fake.remove("request.err");
        fake.write(
            "request.out",
            &json!({
                "iid": 41, "source_project_id": 8, "target_project_id": 7,
                "state": "opened", "source_branch": "u/s--c-1111111", "target_branch": "main",
                "sha": HEAD, "draft": false, "work_in_progress": false, "squash": true
            })
            .to_string(),
        );
        let squash = handoff_kind(Mode::Execute, GitLabHandoffAction::SquashDisable);
        assert!(!crate::provider_error::is_not_applied(
            &squash.apply().unwrap_err()
        ));
        assert!(matches!(
            squash.take_failure(),
            Some(HandoffFailure::Unverified)
        ));
        // The same MR with squash off verifies.
        let answer = fake
            .read("request.out")
            .replace(r#""squash":true"#, r#""squash":false"#);
        fake.write("request.out", &answer);
        let squash = handoff_kind(Mode::Execute, GitLabHandoffAction::SquashDisable);
        squash.apply().unwrap();
        assert!(squash.take_failure().is_none());
        fake.remove("request.out");

        // A pipeline refusal is a rejection, returned as GitLab gave it.
        fake.write(
            "request.err",
            r#"glab: 422 Unprocessable Entity: {"message":"filtered out"}"#,
        );
        let pipeline = handoff_kind(Mode::Execute, GitLabHandoffAction::PipelineStart);
        let error = pipeline.apply().unwrap_err();
        assert!(crate::provider_error::is_not_applied(&error), "{error:?}");
        assert!(error.to_string().contains("filtered out"), "{error}");
        assert!(pipeline.take_failure().is_none());
        assert_eq!(pipeline.pipeline_id(), None);
    }

    /// An applied hand-off keeps its entry, under the same id, as the
    /// completed hand-off Land resumes; a pipeline start keeps its pipeline.
    #[test]
    fn handoff_on_applied_keeps_a_completed_entry() {
        use crate::review_creation::Mode;
        for (action, pipeline_id) in [
            (GitLabHandoffAction::SquashDisable, None),
            (GitLabHandoffAction::PipelineStart, Some(4242)),
        ] {
            let kind = handoff_kind(Mode::Execute, action);
            *kind.pipeline_id.borrow_mut() = pipeline_id;
            let change = kind.change("s");
            assert_eq!(change.kind, ChangeKind::GitLabLanding);
            assert_eq!(
                change.id,
                format!("land:gitlab:{}:s:op_handoff", action.name())
            );
            assert!(!is_completed_handoff(&change));
            let other = RemoteChange::from((
                ChangeKind::GitLabTrainQueue,
                "s",
                &attempt("queue_merge_train", "op_train"),
            ));
            let mut config = Config {
                pending_remote_changes: vec![change.clone(), other.clone()],
                ..Config::default()
            };
            kind.on_applied(&mut config, &change.id);
            assert_eq!(config.pending_remote_changes.len(), 2, "{action:?}");
            let kept = &config.pending_remote_changes[0];
            assert_eq!(kept.id, change.id);
            assert_eq!(kept.state, ChangeState::Attempted);
            assert!(is_completed_handoff(kept));
            assert_eq!(
                GitLabLandingAttempt::try_from(kept).unwrap(),
                GitLabLandingAttempt {
                    state: GitLabLandingAttemptState::Completed,
                    pipeline_id,
                    ..kind.attempt().clone()
                }
            );
            assert_eq!(config.pending_remote_changes[1], other);
            assert_eq!(
                config.gitlab_landing_attempt("s").unwrap().pipeline_id,
                pipeline_id
            );
        }
        let squash = handoff_kind(Mode::Execute, GitLabHandoffAction::SquashDisable);
        assert_eq!(
            squash.effect(),
            RemoteEffect::PrSquashUpdated {
                number: 41,
                squash: false
            }
        );
    }

    #[test]
    fn journal_gitlab_entry_wins_over_legacy_slot() {
        let journaled = attempt("queue_auto_merge", "op_journaled");
        let entry = RemoteChange::from((ChangeKind::GitLabLanding, "s", &journaled));
        let mut on_disk = legacy_on_disk();
        on_disk["pending_remote_changes"] = json!([entry]);
        let config: Config = serde_json::from_value(on_disk).unwrap();
        // The landing slot of `s` loses to its journal entry; its train slot and `t`'s
        // landing slot are still translated.
        assert_eq!(config.pending_remote_changes[0], entry);
        assert_eq!(config.pending_remote_changes.len(), 3);
        assert_eq!(config.gitlab_landing_attempt("s"), Some(journaled));
        assert_eq!(
            config.gitlab_merge_train_queue_attempt("s"),
            Some(bare("queue_merge_train", "op_train"))
        );
        assert!(config.stacks["s"].gitlab_landing_attempt.is_none());
        assert!(config.stacks["s"]
            .gitlab_merge_train_queue_attempt
            .is_none());
    }
}
