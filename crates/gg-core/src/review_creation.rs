//! Sync's review creation intents and replaced-review follow-ups as journal
//! entries (`Config::pending_remote_changes`).
//!
//! - A review creation intent is one attempt-only entry (`owed = false`),
//!   kind `review_creation`, id `sync:create:<stack>:<gg_id>`, `review`
//!   none, `target`
//!   `{"gg_id","source_branch","target_branch","replaces": ReplacedReview|null}`,
//!   `expected` `{"head_sha": string|null}`, state `Attempted`, and
//!   `source_operation_id` the operation that armed the create.
//! - A replaced-review follow-up is one owed entry (`owed = true`), kind
//!   `replacement_followup`, id `sync:replaced:<stack>:<gg_id>`, `review` the
//!   old review, `target`
//!   `{"gg_id","step","provider","project","old","replacement_number",
//!   "replacement_url","replacement_source","replacement_target"}`,
//!   `expected` `{}`, and `source_operation_id` the operation that created
//!   the replacement. The phase is the step and the state:
//!   `comment_pending` = `comment`/Planned, `comment_attempted` =
//!   `comment`/Attempted, `close_pending` = `close`/Planned,
//!   `close_attempted` = `close`/Attempted.
//!
//! `gg reconcile` keys both by the GG-ID (`target.gg_id`); the stack is in
//! the id because one GG-ID can be pending in two stacks.
//!
//! A creation entry is cleared when its mapping is installed, when the forge
//! rejects the create, by the resolver, with its stack (`gg clean`), when
//! `gg land` lands its exact mapping, or by `gg reconcile --discard-pending`.
//! A follow-up entry is cleared when its close is recorded, by the resolver
//! when the old review is closed or merged, or by
//! `gg reconcile --discard-pending`.
//!
//! [`CreateKind`], [`CommentKind`] and [`CloseKind`] run the create, the
//! closing comment and the close through the journal executor.

use std::cell::RefCell;

use git2::Repository;
use serde_json::{json, Value};

use crate::config::{
    Config, ReplacedReview, ReplacementFollowup, ReplacementFollowupPhase, ReviewCreationIntent,
};
use crate::error::{GgError, Result as GgResult};
use crate::executor::{Observation, Precheck, RemoteChangeKind};
use crate::journal::{ChangeKind, ChangeState, RemoteChange};
use crate::operations::RemoteEffect;
use crate::provider::{PrCreationResult, PrInfo, PrState, Provider, ReviewSummary};
use crate::provider_error::is_not_applied;

const COMMENT: &str = "comment";
const CLOSE: &str = "close";

/// The journal id of the creation intent for `gg_id` in `stack`.
pub fn creation_id(stack: &str, gg_id: &str) -> String {
    format!("sync:create:{stack}:{gg_id}")
}

/// The journal id of the follow-up on the review `gg_id` replaced in `stack`.
pub fn followup_id(stack: &str, gg_id: &str) -> String {
    format!("sync:replaced:{stack}:{gg_id}")
}

/// The GG-ID a `review_creation` or `replacement_followup` entry is about,
/// read from its target even when the rest of the entry is malformed.
pub(crate) fn entry_gg_id(change: &RemoteChange) -> Option<&str> {
    change.target.get("gg_id").and_then(Value::as_str)
}

/// The key `gg reconcile` lists an entry of these kinds under: its GG-ID, or
/// the entry's own id when the target names none (so it can be discarded).
pub(crate) fn marker_key(change: &RemoteChange) -> &str {
    entry_gg_id(change).unwrap_or(&change.id)
}

/// Whether `change` is a journal entry of `kind` in `stack` listed as `key`.
pub(crate) fn is_review_entry_of(
    change: &RemoteChange,
    kind: ChangeKind,
    stack: &str,
    key: &str,
) -> bool {
    change.kind == kind && change.stack == stack && marker_key(change) == key
}

/// `(stack, gg_id, intent)` as a journal entry.
impl From<(&str, &str, &ReviewCreationIntent)> for RemoteChange {
    fn from((stack, gg_id, intent): (&str, &str, &ReviewCreationIntent)) -> Self {
        RemoteChange {
            id: creation_id(stack, gg_id),
            kind: ChangeKind::ReviewCreation,
            stack: stack.to_string(),
            review: None,
            target: json!({
                "gg_id": gg_id,
                "source_branch": intent.source_branch,
                "target_branch": intent.target_branch,
                "replaces": intent.replaces,
            }),
            expected: json!({ "head_sha": intent.head_sha }),
            state: ChangeState::Attempted,
            source_operation_id: intent.origin_operation_id.clone(),
            owed: false,
        }
    }
}

/// `(stack, gg_id, follow-up)` as a journal entry.
impl From<(&str, &str, &ReplacementFollowup)> for RemoteChange {
    fn from((stack, gg_id, followup): (&str, &str, &ReplacementFollowup)) -> Self {
        let (step, state) = match followup.phase {
            ReplacementFollowupPhase::CommentPending => (COMMENT, ChangeState::Planned),
            ReplacementFollowupPhase::CommentAttempted => (COMMENT, ChangeState::Attempted),
            ReplacementFollowupPhase::ClosePending => (CLOSE, ChangeState::Planned),
            ReplacementFollowupPhase::CloseAttempted => (CLOSE, ChangeState::Attempted),
        };
        RemoteChange {
            id: followup_id(stack, gg_id),
            kind: ChangeKind::ReplacementFollowup,
            stack: stack.to_string(),
            review: Some(followup.old.number),
            target: json!({
                "gg_id": gg_id,
                "step": step,
                "provider": followup.provider,
                "project": followup.project,
                "old": followup.old,
                "replacement_number": followup.replacement_number,
                "replacement_url": followup.replacement_url,
                "replacement_source": followup.replacement_source,
                "replacement_target": followup.replacement_target,
            }),
            expected: json!({}),
            state,
            source_operation_id: followup.operation_id.clone(),
            owed: true,
        }
    }
}

/// Readers for a journal entry's payload, failing with the entry named.
struct Payload<'a> {
    change: &'a RemoteChange,
    what: &'static str,
}

impl Payload<'_> {
    fn malformed(&self, why: &str) -> GgError {
        GgError::Other(format!(
            "journal entry {} is not a {}: {why}",
            self.change.id, self.what
        ))
    }

    fn text(&self, value: &Value, key: &str) -> Result<String, GgError> {
        value
            .get(key)
            .and_then(Value::as_str)
            .map(str::to_string)
            .ok_or_else(|| self.malformed(&format!("missing {key}")))
    }

    fn number(&self, value: &Value, key: &str) -> Result<u64, GgError> {
        value
            .get(key)
            .and_then(Value::as_u64)
            .ok_or_else(|| self.malformed(&format!("missing {key}")))
    }

    fn replaced(&self, value: Option<&Value>, key: &str) -> Result<ReplacedReview, GgError> {
        value
            .and_then(|value| serde_json::from_value(value.clone()).ok())
            .ok_or_else(|| self.malformed(&format!("bad {key}")))
    }

    /// The entry's GG-ID, checked against its id.
    fn gg_id(&self, id: fn(&str, &str) -> String) -> Result<String, GgError> {
        let gg_id = self.text(&self.change.target, "gg_id")?;
        if id(&self.change.stack, &gg_id) != self.change.id {
            return Err(self.malformed("id does not name its stack and entry"));
        }
        Ok(gg_id)
    }
}

impl TryFrom<&RemoteChange> for ReviewCreationIntent {
    type Error = GgError;

    fn try_from(change: &RemoteChange) -> Result<Self, Self::Error> {
        let payload = Payload {
            change,
            what: "review creation intent",
        };
        if change.kind != ChangeKind::ReviewCreation {
            return Err(payload.malformed("wrong kind"));
        }
        payload.gg_id(creation_id)?;
        let replaces = match change.target.get("replaces") {
            None | Some(Value::Null) => None,
            value => Some(payload.replaced(value, "replaces")?),
        };
        let head_sha = match change.expected.get("head_sha") {
            None | Some(Value::Null) => None,
            Some(Value::String(head)) => Some(head.clone()),
            Some(_) => return Err(payload.malformed("bad head_sha")),
        };
        Ok(ReviewCreationIntent {
            source_branch: payload.text(&change.target, "source_branch")?,
            target_branch: payload.text(&change.target, "target_branch")?,
            origin_operation_id: change.source_operation_id.clone(),
            replaces,
            head_sha,
        })
    }
}

impl TryFrom<&RemoteChange> for ReplacementFollowup {
    type Error = GgError;

    fn try_from(change: &RemoteChange) -> Result<Self, Self::Error> {
        let payload = Payload {
            change,
            what: "replaced-review follow-up",
        };
        if change.kind != ChangeKind::ReplacementFollowup {
            return Err(payload.malformed("wrong kind"));
        }
        payload.gg_id(followup_id)?;
        let target = &change.target;
        let phase = match (payload.text(target, "step")?.as_str(), change.state) {
            (COMMENT, ChangeState::Planned) => ReplacementFollowupPhase::CommentPending,
            (COMMENT, ChangeState::Attempted) => ReplacementFollowupPhase::CommentAttempted,
            (CLOSE, ChangeState::Planned) => ReplacementFollowupPhase::ClosePending,
            (CLOSE, ChangeState::Attempted) => ReplacementFollowupPhase::CloseAttempted,
            _ => return Err(payload.malformed("unknown step")),
        };
        let old = payload.replaced(target.get("old"), "old")?;
        if change.review != Some(old.number) {
            return Err(payload.malformed("review is not the replaced review"));
        }
        Ok(ReplacementFollowup {
            provider: payload.text(target, "provider")?,
            project: payload.text(target, "project")?,
            old,
            replacement_number: payload.number(target, "replacement_number")?,
            replacement_url: payload.text(target, "replacement_url")?,
            replacement_source: payload.text(target, "replacement_source")?,
            replacement_target: payload.text(target, "replacement_target")?,
            operation_id: change.source_operation_id.clone(),
            phase,
        })
    }
}

/// Who runs a kind. The executor's `observe` (after an error that is not a
/// refusal) never reads the forge (R4): a list right after a lost create can
/// miss the new review, and the outcome is left to the next `gg sync`, as
/// before. The resolver's reads it. Land's GitLab squash and pipeline
/// hand-offs (`GitLabHandoffKind`) follow the same split.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// The command (`gg sync`, `gg land`) sending the change.
    Execute,
    /// The startup resolver or `gg reconcile` settling an attempted change.
    Resolve,
}

/// What the executor sees of a failed request: only whether the forge
/// refused it. The kind keeps the real error for its caller, which returns
/// it as it always has.
fn stand_in(rejected: bool) -> GgError {
    if rejected {
        GgError::ProviderRejected {
            action: "the request".to_string(),
            message: "refused".to_string(),
        }
    } else {
        GgError::RemoteMutationUncertain("the request's outcome is unknown".to_string())
    }
}

/// The first seven characters of a SHA.
fn short(sha: &str) -> &str {
    &sha[..sha.len().min(7)]
}

/// The outcome an executed kind leaves to the next `gg sync` (R4).
fn deferred() -> Observation {
    Observation::Unknown("the next `gg sync` settles it".to_string())
}

/// The new review's title, body and draft state.
pub(crate) struct CreateRequest {
    pub(crate) title: String,
    pub(crate) body: String,
    pub(crate) draft: bool,
}

/// The creation of a review for one entry (a [`ReviewCreationIntent`]).
///
/// On success the same settle save removes the intent, maps the entry to the
/// review and, for a replacement, journals the follow-up on the replaced
/// review at `comment`/planned.
pub(crate) struct CreateKind<'a> {
    repo: &'a Repository,
    provider: &'a Provider,
    mode: Mode,
    intent: ReviewCreationIntent,
    request: Option<CreateRequest>,
    /// The review the create made, or the resolver adopted.
    review: RefCell<Option<PrCreationResult>>,
    /// The open review the resolver adopted as the lost create.
    adopted: RefCell<Option<ReviewSummary>>,
    /// The create's own error, when it failed.
    failure: RefCell<Option<GgError>>,
    /// Why an applied create could not be settled into the config: the
    /// entry was left as it was, and the caller must not report success.
    unsettled: RefCell<Option<String>>,
}

impl<'a> CreateKind<'a> {
    /// `request` is what an executed create sends; the resolver has none.
    pub(crate) fn new(
        repo: &'a Repository,
        provider: &'a Provider,
        mode: Mode,
        intent: ReviewCreationIntent,
        request: Option<CreateRequest>,
    ) -> Self {
        Self {
            repo,
            provider,
            mode,
            intent,
            request,
            review: RefCell::new(None),
            adopted: RefCell::new(None),
            failure: RefCell::new(None),
            unsettled: RefCell::new(None),
        }
    }

    /// The open review the resolver adopted as the lost create.
    pub(crate) fn adopted(&self) -> Option<ReviewSummary> {
        self.adopted.borrow().clone()
    }

    /// Why an applied create was not settled into the config (its entry is
    /// kept), when it was not.
    pub(crate) fn take_unsettled(&self) -> Option<String> {
        self.unsettled.borrow_mut().take()
    }

    /// The resolver's read: the open reviews from the intent's source branch
    /// that the authenticated user opened. Exactly one at the recorded target
    /// (and head, when recorded) is the lost create, adopted (Applied); none
    /// at all means it never happened (Absent). An own review that misses
    /// only the target or the head, more than one candidate, or an
    /// unreadable forge is Unknown, so sync never opens a duplicate.
    fn adoption(&self) -> Observation {
        let provider = self.provider;
        let intent = &self.intent;
        let listed = match provider.list_open_reviews_by_head(&intent.source_branch) {
            Ok(listed) => listed,
            Err(error) => {
                return Observation::Unknown(format!(
                    "open {}s from {} could not be listed ({error})",
                    provider.pr_label(),
                    intent.source_branch
                ))
            }
        };
        let own = if listed.is_empty() {
            listed
        } else {
            let me = match provider.whoami() {
                Ok(me) => me,
                Err(error) => {
                    return Observation::Unknown(format!(
                        "the authenticated {} user could not be read ({error})",
                        provider.name()
                    ))
                }
            };
            listed
                .into_iter()
                .filter(|review| review.author.eq_ignore_ascii_case(&me))
                .collect::<Vec<_>>()
        };
        let head = intent.head_sha.as_deref();
        if head.is_some() && own.iter().any(|review| review.head_sha.is_none()) {
            return Observation::Unknown(format!(
                "the provider did not report the head of an open {} from {}",
                provider.pr_label(),
                intent.source_branch
            ));
        }
        let (mut matches, mismatched): (Vec<_>, Vec<_>) = own.into_iter().partition(|review| {
            review.base == intent.target_branch
                && head.is_none_or(|head| review.head_sha.as_deref() == Some(head))
        });
        if matches.is_empty() && !mismatched.is_empty() {
            let reviews = mismatched
                .iter()
                .map(|review| {
                    format!(
                        "{}{} (into {}, at {})",
                        provider.pr_number_prefix(),
                        review.number,
                        review.base,
                        review
                            .head_sha
                            .as_deref()
                            .map(short)
                            .unwrap_or("an unknown head")
                    )
                })
                .collect::<Vec<_>>()
                .join(", ");
            return Observation::Unknown(format!(
                "your open {} {reviews} from {} does not match the lost create (into {}{}); it may be that review retargeted or updated by hand. Inspect it, then run `gg reconcile`",
                provider.pr_label(),
                intent.source_branch,
                intent.target_branch,
                head.map(|head| format!(", at {}", short(head))).unwrap_or_default()
            ));
        }
        if matches.len() > 1 {
            let numbers = matches
                .iter()
                .map(|review| format!("{}{}", provider.pr_number_prefix(), review.number))
                .collect::<Vec<_>>()
                .join(", ");
            return Observation::Unknown(format!(
                "{} open {}s from {} into {} could be the lost create: {numbers}",
                matches.len(),
                provider.pr_label(),
                intent.source_branch,
                intent.target_branch
            ));
        }
        let Some(review) = matches.pop() else {
            return Observation::Absent;
        };
        *self.review.borrow_mut() = Some(PrCreationResult {
            number: review.number,
            url: review.url.clone(),
        });
        *self.adopted.borrow_mut() = Some(review);
        Observation::Applied
    }

    /// The review the create made, once it did.
    pub(crate) fn created(&self) -> Option<PrCreationResult> {
        self.review.borrow().clone()
    }

    /// The create's own error, when it failed.
    pub(crate) fn take_failure(&self) -> Option<GgError> {
        self.failure.borrow_mut().take()
    }
}

impl RemoteChangeKind for CreateKind<'_> {
    fn precheck(&self, _: &Config) -> GgResult<Precheck> {
        Ok(Precheck::Proceed)
    }

    fn apply(&self) -> GgResult<()> {
        let Some(request) = &self.request else {
            return Err(GgError::Other(
                "a review creation is only requested by `gg sync`".to_string(),
            ));
        };
        match self.provider.create_pr(
            &self.intent.source_branch,
            &self.intent.target_branch,
            &request.title,
            &request.body,
            request.draft,
        ) {
            Ok(created) => {
                *self.review.borrow_mut() = Some(created);
                Ok(())
            }
            Err(error) => {
                let rejected = is_not_applied(&error);
                *self.failure.borrow_mut() = Some(error);
                Err(stand_in(rejected))
            }
        }
    }

    fn observe(&self) -> Observation {
        match self.mode {
            Mode::Execute => deferred(),
            Mode::Resolve => self.adoption(),
        }
    }

    fn effect(&self) -> RemoteEffect {
        let review = self.review.borrow();
        let review = review
            .as_ref()
            .expect("a review creation takes effect with its review known");
        RemoteEffect::PrCreated {
            number: review.number,
            url: review.url.clone(),
        }
    }

    /// All or nothing: the intent is removed, the entry mapped (its stack
    /// created when only the journal named it) and a replacement's follow-up
    /// journaled, or, when the entry or the review is unknown, the config is
    /// left as it was and [`CreateKind::take_unsettled`] says why.
    fn on_applied(&self, config: &mut Config, id: &str) {
        let settled = config
            .pending_remote_changes
            .iter()
            .find(|change| change.id == id)
            .and_then(|entry| {
                let gg_id = entry_gg_id(entry)?.to_string();
                let intent = ReviewCreationIntent::try_from(entry).ok()?;
                Some((entry.stack.clone(), gg_id, intent))
            })
            .zip(self.created());
        let Some(((stack, gg_id, intent), review)) = settled else {
            *self.unsettled.borrow_mut() = Some(format!(
                "the review creation {id} could not be settled: its journal entry or its review is unknown"
            ));
            return;
        };
        config.remove_change(id);
        config
            .get_or_create_stack(&stack)
            .mrs
            .insert(gg_id.clone(), review.number);
        if let Some(old) = intent.replaces {
            let followup = crate::recovery::new_replacement_followup(
                self.repo,
                self.provider,
                old,
                review.number,
                &review.url,
                &intent.source_branch,
                &intent.target_branch,
                &intent.origin_operation_id,
            );
            config.upsert_change(RemoteChange::from((
                stack.as_str(),
                gg_id.as_str(),
                &followup,
            )));
        }
    }
}

/// Re-read review `number` before sync changes it: the review, or why it must
/// not be changed when it is not open (or a draft) from `source` into
/// `target`. A failed read is the error.
pub(crate) fn review_mutation_refusal(
    provider: &Provider,
    number: u64,
    source: &str,
    target: &str,
) -> GgResult<std::result::Result<PrInfo, String>> {
    let info = provider.get_pr_info(number)?;
    if info.number != number
        || !matches!(info.state, PrState::Open | PrState::Draft)
        || info.head_branch.as_deref() != Some(source)
        || info.base_branch.as_deref() != Some(target)
    {
        return Ok(Err(format!(
            "Review {number} is not open at the expected source and target; sync stopped."
        )));
    }
    Ok(Ok(info))
}

/// One step of a replaced-review follow-up, read from its journal entry.
struct FollowupStep<'a> {
    provider: &'a Provider,
    mode: Mode,
    stack: String,
    gg_id: String,
    followup: ReplacementFollowup,
    /// Whether the step was sent (its entry is `Attempted`).
    attempted: bool,
    /// The request's own error, when it failed.
    failure: RefCell<Option<GgError>>,
}

impl<'a> FollowupStep<'a> {
    fn new(provider: &'a Provider, mode: Mode, change: &RemoteChange) -> GgResult<Self> {
        let followup = ReplacementFollowup::try_from(change)?;
        Ok(Self {
            provider,
            mode,
            stack: change.stack.clone(),
            gg_id: marker_key(change).to_string(),
            followup,
            attempted: change.state == ChangeState::Attempted,
            failure: RefCell::new(None),
        })
    }

    /// The replaced review must still be open at its recorded source and
    /// target (Phase A), re-read before each step.
    fn precheck(&self) -> GgResult<Precheck> {
        let old = &self.followup.old;
        Ok(
            match review_mutation_refusal(
                self.provider,
                old.number,
                &old.source_branch,
                &old.target_branch,
            )? {
                Ok(_) => Precheck::Proceed,
                Err(refusal) => Precheck::Block(refusal),
            },
        )
    }

    fn fail(&self, error: GgError, rejected: bool) -> GgError {
        *self.failure.borrow_mut() = Some(error);
        stand_in(rejected)
    }

    /// The answer every step shares, when there is one: an executed step
    /// defers (R4), and a step never sent is absent, without a forge read.
    /// `None` leaves the resolver's read to the step.
    fn settled_observation(&self) -> Option<Observation> {
        match self.mode {
            Mode::Execute => Some(deferred()),
            Mode::Resolve if !self.attempted => Some(Observation::Absent),
            Mode::Resolve => None,
        }
    }
}

/// The closing comment on a replaced review. Applied, the follow-up moves on
/// to its close (`close`/planned) in the same save; refused, it is back at
/// `comment`/planned.
pub(crate) struct CommentKind<'a> {
    step: FollowupStep<'a>,
    body: String,
}

impl<'a> CommentKind<'a> {
    /// The comment step of the follow-up journaled as `change`.
    pub(crate) fn new(provider: &'a Provider, mode: Mode, change: &RemoteChange) -> GgResult<Self> {
        let step = FollowupStep::new(provider, mode, change)?;
        let body = crate::recovery::followup_closing_comment(provider, &step.followup);
        Ok(Self { step, body })
    }

    /// The comment's own error, when it failed.
    pub(crate) fn take_failure(&self) -> Option<GgError> {
        self.step.failure.borrow_mut().take()
    }
}

impl RemoteChangeKind for CommentKind<'_> {
    fn precheck(&self, _: &Config) -> GgResult<Precheck> {
        self.step.precheck()
    }

    fn apply(&self) -> GgResult<()> {
        self.step
            .provider
            .post_pr_comment(self.step.followup.old.number, &self.body)
            .map_err(|failure| self.step.fail(failure.error, failure.rejected))
    }

    /// The resolver lists the old review's comments: the closing comment
    /// present is Applied, absent is Absent.
    fn observe(&self) -> Observation {
        if let Some(observation) = self.step.settled_observation() {
            return observation;
        }
        let number = self.step.followup.old.number;
        match self.step.provider.list_pr_comment_bodies(number) {
            Ok(bodies) if bodies.iter().any(|body| body.trim() == self.body.trim()) => {
                Observation::Applied
            }
            Ok(_) => Observation::Absent,
            Err(error) => Observation::Unknown(format!(
                "comments on {}{number} could not be read ({error})",
                self.step.provider.pr_number_prefix()
            )),
        }
    }

    fn effect(&self) -> RemoteEffect {
        unreachable!("the closing comment records no effect (see `recorded_effect`)")
    }

    /// Sync has never recorded the closing comment in its operation record.
    fn recorded_effect(&self) -> Option<RemoteEffect> {
        None
    }

    fn on_applied(&self, config: &mut Config, _id: &str) {
        let mut next = self.step.followup.clone();
        next.phase = ReplacementFollowupPhase::ClosePending;
        config.upsert_change(RemoteChange::from((
            self.step.stack.as_str(),
            self.step.gg_id.as_str(),
            &next,
        )));
    }
}

/// The close of a replaced review, the follow-up's last step. Applied, the
/// entry is cleared; refused, it is back at `close`/planned.
pub(crate) struct CloseKind<'a> {
    step: FollowupStep<'a>,
    /// The old review's state, as the resolver read it.
    old_state: Option<PrState>,
}

impl<'a> CloseKind<'a> {
    /// The close step of the follow-up journaled as `change`.
    pub(crate) fn new(provider: &'a Provider, mode: Mode, change: &RemoteChange) -> GgResult<Self> {
        Ok(Self {
            step: FollowupStep::new(provider, mode, change)?,
            old_state: None,
        })
    }

    /// The resolver's close step, judged from the old review's `state` it
    /// has already read (no second read).
    pub(crate) fn resolving(
        provider: &'a Provider,
        change: &RemoteChange,
        state: PrState,
    ) -> GgResult<Self> {
        Ok(Self {
            old_state: Some(state),
            ..Self::new(provider, Mode::Resolve, change)?
        })
    }

    /// The close's own error, when it failed.
    pub(crate) fn take_failure(&self) -> Option<GgError> {
        self.step.failure.borrow_mut().take()
    }
}

impl RemoteChangeKind for CloseKind<'_> {
    fn precheck(&self, _: &Config) -> GgResult<Precheck> {
        self.step.precheck()
    }

    fn apply(&self) -> GgResult<()> {
        self.step
            .provider
            .close_pr(self.step.followup.old.number)
            .map_err(|error| {
                let rejected = is_not_applied(&error);
                self.step.fail(error, rejected)
            })
    }

    /// The old review closed is Applied; still open is Absent.
    fn observe(&self) -> Observation {
        if let Some(observation) = self.step.settled_observation() {
            return observation;
        }
        match &self.old_state {
            Some(PrState::Closed) => Observation::Applied,
            Some(PrState::Open | PrState::Draft) => Observation::Absent,
            Some(PrState::Merged) => Observation::Unknown(format!(
                "replaced {} {}{} was merged",
                self.step.provider.pr_label(),
                self.step.provider.pr_number_prefix(),
                self.step.followup.old.number
            )),
            None => Observation::Unknown(format!(
                "replaced {} {}{} was not read",
                self.step.provider.pr_label(),
                self.step.provider.pr_number_prefix(),
                self.step.followup.old.number
            )),
        }
    }

    fn effect(&self) -> RemoteEffect {
        RemoteEffect::PrClosed {
            number: self.step.followup.old.number,
            url: self.step.followup.old.url.clone(),
        }
    }
}

/// Move v0.10.13's per-stack `review_creation_intents` and
/// `replacement_followups` into the journal, one entry each. A journal entry
/// already under the same id wins over the legacy marker.
///
/// Runs on every load (`Config`'s deserialization), so the legacy maps are
/// empty in any loaded config and never serialized.
pub(crate) fn translate_legacy_review_markers(config: &mut Config) {
    let mut names = config.stacks.keys().cloned().collect::<Vec<_>>();
    names.sort();
    let mut translated = Vec::new();
    for name in names {
        let stack = config.stacks.get_mut(&name).expect("listed stack");
        let mut intents = std::mem::take(&mut stack.review_creation_intents)
            .into_iter()
            .collect::<Vec<_>>();
        intents.sort_by(|(a, _), (b, _)| a.cmp(b));
        for (gg_id, intent) in &intents {
            translated.push(RemoteChange::from((name.as_str(), gg_id.as_str(), intent)));
        }
        let mut followups = std::mem::take(&mut stack.replacement_followups)
            .into_iter()
            .collect::<Vec<_>>();
        followups.sort_by(|(a, _), (b, _)| a.cmp(b));
        for (gg_id, followup) in &followups {
            translated.push(RemoteChange::from((
                name.as_str(),
                gg_id.as_str(),
                followup,
            )));
        }
    }
    for change in translated {
        let journaled = config
            .pending_remote_changes
            .iter()
            .any(|existing| existing.id == change.id);
        if !journaled {
            config.pending_remote_changes.push(change);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::executor::{execute, ExecCheckpoint, ExecOutcome};

    /// A `gh` on `PATH` for the kinds' requests: `pr view` answers review 41
    /// open from `u/old--c-1111111` into `main`, `pr create` and `pr close`
    /// succeed, a comment is refused with HTTP 403, and every other call is
    /// logged as a read and fails.
    struct GhFake {
        _lock: std::sync::MutexGuard<'static, ()>,
        dir: tempfile::TempDir,
        old_path: Option<std::ffi::OsString>,
    }

    impl GhFake {
        /// `create` is the `pr create` script line (stdout, exit code).
        fn new(create: &str) -> Self {
            use std::os::unix::fs::PermissionsExt;
            let lock = crate::PATH_FAKE_LOCK
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let dir = tempfile::tempdir().unwrap();
            let log = dir.path().join("log");
            let script = format!(
                r#"#!/bin/sh
case "$1 $2" in
  "pr create") echo "create $*" >> {log}; {create};;
  "pr close") echo "close $*" >> {log}; exit 0;;
  "pr view") echo "view $*" >> {log}; echo '{{"number":41,"title":"t","state":"OPEN","url":"https://example.test/41","headRefName":"u/old--c-1111111","baseRefName":"main","isDraft":false,"mergeable":"MERGEABLE","reviews":[]}}';;
  "api -X") echo "comment $*" >> {log}; echo 'gh: Unable to create comment because issue is locked. (HTTP 403)' >&2; exit 1;;
  *) echo "READ $*" >> {log}; echo 'dial tcp: connection refused' >&2; exit 1;;
esac
"#,
                log = log.display()
            );
            let gh = dir.path().join("gh");
            std::fs::write(&gh, script).unwrap();
            std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755)).unwrap();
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

        fn calls(&self) -> Vec<String> {
            std::fs::read_to_string(self.dir.path().join("log"))
                .unwrap_or_default()
                .lines()
                .map(str::to_string)
                .collect()
        }
    }

    impl Drop for GhFake {
        fn drop(&mut self) {
            unsafe {
                match self.old_path.take() {
                    Some(path) => std::env::set_var("PATH", path),
                    None => std::env::remove_var("PATH"),
                }
            }
        }
    }

    fn repo_with_origin() -> (tempfile::TempDir, Repository) {
        let temp = tempfile::tempdir().unwrap();
        let repo = Repository::init(temp.path()).unwrap();
        repo.remote("origin", "git@github.com:test/repo.git")
            .unwrap();
        (temp, repo)
    }

    /// Runs `kind` on `change`, returning the outcome and every saved journal.
    fn run(
        config: &mut Config,
        change: RemoteChange,
        kind: &impl RemoteChangeKind,
    ) -> (GgResult<ExecOutcome>, Vec<Vec<RemoteChange>>) {
        let mut saves = Vec::new();
        let result = execute(
            config,
            change,
            kind,
            &mut |config: &mut Config| {
                saves.push(config.pending_remote_changes.clone());
                Ok(())
            },
            &mut |_: ExecCheckpoint, _: &mut Config| Ok(()),
        );
        (result, saves)
    }

    fn request() -> CreateRequest {
        CreateRequest {
            title: "Entry".into(),
            body: "body".into(),
            draft: false,
        }
    }

    #[cfg(unix)]
    #[test]
    fn create_on_applied_installs_mapping_and_followup_atomically() {
        let fake = GhFake::new("echo https://github.com/test/repo/pull/50");
        let (_temp, repo) = repo_with_origin();
        let intent = intent(Some("abc"), true);
        let change = RemoteChange::from(("s", "c-1111111", &intent));
        let mut config = Config::default();
        let kind = CreateKind::new(
            &repo,
            &Provider::GitHub,
            Mode::Execute,
            intent.clone(),
            Some(request()),
        );

        let (result, saves) = run(&mut config, change, &kind);

        assert_eq!(result.unwrap(), ExecOutcome::Applied);
        assert_eq!(
            kind.effect(),
            RemoteEffect::PrCreated {
                number: 50,
                url: "https://github.com/test/repo/pull/50".into()
            }
        );
        // The attempt, then one settle save that already holds the mapping
        // and the follow-up in place of the intent.
        assert_eq!(saves.len(), 2);
        assert_eq!(saves[0][0].kind, ChangeKind::ReviewCreation);
        assert_eq!(saves[0][0].state, ChangeState::Attempted);
        let followup = ReplacementFollowup {
            provider: "github".into(),
            project: "git@github.com:test/repo.git".into(),
            old: intent.replaces.clone().unwrap(),
            replacement_number: 50,
            replacement_url: "https://github.com/test/repo/pull/50".into(),
            replacement_source: intent.source_branch.clone(),
            replacement_target: intent.target_branch.clone(),
            operation_id: "op_create".into(),
            phase: ReplacementFollowupPhase::CommentPending,
        };
        assert_eq!(
            saves[1],
            [RemoteChange::from(("s", "c-1111111", &followup))]
        );
        assert_eq!(config.pending_remote_changes, saves[1]);
        assert_eq!(config.get_mr_for_entry("s", "c-1111111"), Some(50));
        assert!(fake.calls().iter().all(|call| !call.starts_with("READ")));
    }

    /// T2-M6: an applied create whose entry or review is unknown is not
    /// settled by halves: the config is left as it was and the kind says why,
    /// so its caller does not report success.
    #[cfg(unix)]
    #[test]
    fn create_on_applied_fails_closed_when_entry_or_review_is_unknown() {
        let _fake = GhFake::new("echo https://github.com/test/repo/pull/50");
        let (_temp, repo) = repo_with_origin();
        let intent = intent(Some("abc"), true);
        let intent_for_settle = intent.clone();
        let change = RemoteChange::from(("s", "c-1111111", &intent));
        let id = change.id.clone();

        // The review is known, but its entry is not in the journal.
        let created = CreateKind::new(
            &repo,
            &Provider::GitHub,
            Mode::Execute,
            intent.clone(),
            Some(request()),
        );
        created.apply().unwrap();
        let mut config = Config::default();
        created.on_applied(&mut config, &id);
        let json = |config: &Config| serde_json::to_value(config).unwrap();
        assert_eq!(json(&config), json(&Config::default()));
        let reason = created.take_unsettled().unwrap();
        assert!(reason.contains(&id), "{reason}");

        // The entry is journaled, but no review is known.
        let unknown = CreateKind::new(&repo, &Provider::GitHub, Mode::Resolve, intent, None);
        let mut config = Config::default();
        config.upsert_change(change);
        let before = json(&config);
        unknown.on_applied(&mut config, &id);
        assert_eq!(json(&config), before);
        assert!(unknown.take_unsettled().is_some());

        // With its entry journaled, the same create settles: mapped, and
        // nothing to report.
        let mut config = Config::default();
        config.upsert_change(RemoteChange::from(("s", "c-1111111", &intent_for_settle)));
        created.on_applied(&mut config, &id);
        assert!(created.take_unsettled().is_none());
        assert_eq!(config.get_mr_for_entry("s", "c-1111111"), Some(50));
        assert!(config
            .get_review_creation_intent("s", "c-1111111")
            .is_none());
    }

    #[cfg(unix)]
    #[test]
    fn execute_mode_observe_is_unknown_without_forge_reads() {
        let fake = GhFake::new("echo 'dial tcp: connection refused' >&2; exit 1");
        let (_temp, repo) = repo_with_origin();
        let intent = intent(Some("abc"), false);
        let change = RemoteChange::from(("s", "c-1111111", &intent));
        let mut config = Config::default();
        let kind = CreateKind::new(
            &repo,
            &Provider::GitHub,
            Mode::Execute,
            intent,
            Some(request()),
        );

        let (result, saves) = run(&mut config, change.clone(), &kind);

        assert!(matches!(
            result,
            Err(GgError::RemoteMutationUncertain(ref message)) if message.contains("the next `gg sync` settles it")
        ));
        // The intent stays attempted for the next sync; nothing else is saved.
        assert_eq!(saves, [vec![change.clone()]]);
        assert_eq!(config.pending_remote_changes, [change]);
        // The create's own error is kept for sync to report.
        let failure = kind.take_failure().unwrap().to_string();
        assert!(failure.contains("connection refused"), "{failure}");
        // One create, and no read of the forge after it.
        let calls = fake.calls();
        assert_eq!(calls.len(), 1, "{calls:?}");
        assert!(calls[0].starts_with("create "), "{calls:?}");
        assert!(kind.created().is_none());

        // The follow-up steps defer the same way, without a read either.
        let change = RemoteChange::from((
            "s",
            "c-1111111",
            &followup(ReplacementFollowupPhase::CommentAttempted),
        ));
        let comment = CommentKind::new(&Provider::GitHub, Mode::Execute, &change).unwrap();
        assert!(matches!(comment.observe(), Observation::Unknown(_)));
        let close = CloseKind::new(&Provider::GitHub, Mode::Execute, &change).unwrap();
        assert!(matches!(close.observe(), Observation::Unknown(_)));
        assert_eq!(fake.calls().len(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn comment_rejection_returns_entry_to_planned_comment() {
        let fake = GhFake::new("exit 1");
        let mut planned = followup(ReplacementFollowupPhase::CommentPending);
        planned.old.source_branch = "u/old--c-1111111".into();
        let change = RemoteChange::from(("s", "c-1111111", &planned));
        let mut config = Config {
            pending_remote_changes: vec![change.clone()],
            ..Config::default()
        };
        let kind = CommentKind::new(&Provider::GitHub, Mode::Execute, &change).unwrap();

        let (result, saves) = run(&mut config, change.clone(), &kind);

        assert!(is_not_applied(&result.unwrap_err()));
        // Attempted around the request, then back to the same step, planned.
        assert_eq!(saves.len(), 2);
        assert_eq!(saves[0][0].state, ChangeState::Attempted);
        assert_eq!(saves[0][0].target["step"], COMMENT);
        assert_eq!(saves[1], std::slice::from_ref(&change));
        assert_eq!(config.pending_remote_changes, [change]);
        assert_eq!(
            config.replacement_followups_of("s"),
            [("c-1111111".to_string(), planned)]
        );
        // The comment's own error, as sync has always reported it.
        assert_eq!(
            kind.take_failure().unwrap().to_string(),
            "Failed to create comment on PR #41: gh: Unable to create comment because issue is locked. (HTTP 403)\n"
        );
        // The precheck re-read the old review once; nothing listed comments.
        let calls = fake.calls();
        let requests = calls
            .iter()
            .filter_map(|call| call.split(' ').next())
            .filter(|word| ["view", "comment", "create", "close", "READ"].contains(word))
            .collect::<Vec<_>>();
        assert_eq!(requests, ["view", "comment"], "{calls:?}");
        assert!(calls[0].starts_with("view pr view 41"), "{calls:?}");
        assert!(
            calls[1].starts_with("comment api -X POST repos/{owner}/{repo}/issues/41/comments"),
            "{calls:?}"
        );
    }

    fn intent(head_sha: Option<&str>, replaces: bool) -> ReviewCreationIntent {
        ReviewCreationIntent {
            source_branch: "u/s--c-1111111".into(),
            target_branch: "main".into(),
            origin_operation_id: "op_create".into(),
            replaces: replaces.then(|| ReplacedReview {
                number: 7,
                url: "https://example.test/7".into(),
                source_branch: "u/old--c-1111111".into(),
                target_branch: "main".into(),
            }),
            head_sha: head_sha.map(str::to_string),
        }
    }

    fn followup(phase: ReplacementFollowupPhase) -> ReplacementFollowup {
        ReplacementFollowup {
            provider: "github".into(),
            project: "git@github.com:test/repo.git".into(),
            old: ReplacedReview {
                number: 41,
                url: "https://example.test/41".into(),
                source_branch: "u/old--c-1111111".into(),
                target_branch: "main".into(),
            },
            replacement_number: 50,
            replacement_url: "https://example.test/50".into(),
            replacement_source: "u/s--c-1111111".into(),
            replacement_target: "main".into(),
            operation_id: "op_create".into(),
            phase,
        }
    }

    #[test]
    fn creation_intent_maps_to_the_journal_and_back() {
        let original = intent(Some("abc"), true);
        let change = RemoteChange::from(("s", "c-1111111", &original));
        assert_eq!(
            change,
            RemoteChange {
                id: "sync:create:s:c-1111111".into(),
                kind: ChangeKind::ReviewCreation,
                stack: "s".into(),
                review: None,
                target: json!({
                    "gg_id": "c-1111111",
                    "source_branch": "u/s--c-1111111",
                    "target_branch": "main",
                    "replaces": {
                        "number": 7,
                        "url": "https://example.test/7",
                        "source_branch": "u/old--c-1111111",
                        "target_branch": "main",
                    },
                }),
                expected: json!({"head_sha": "abc"}),
                state: ChangeState::Attempted,
                source_operation_id: "op_create".into(),
                owed: false,
            }
        );
        assert_eq!(ReviewCreationIntent::try_from(&change).unwrap(), original);

        // A v0.10.11 intent: no head, no replaced review.
        let original = intent(None, false);
        let change = RemoteChange::from(("s", "c-1111111", &original));
        assert_eq!(change.target["replaces"], Value::Null);
        assert_eq!(change.expected, json!({"head_sha": null}));
        assert_eq!(ReviewCreationIntent::try_from(&change).unwrap(), original);
    }

    #[test]
    fn followup_maps_each_phase_to_a_step_and_state() {
        for (phase, step, state) in [
            (
                ReplacementFollowupPhase::CommentPending,
                COMMENT,
                ChangeState::Planned,
            ),
            (
                ReplacementFollowupPhase::CommentAttempted,
                COMMENT,
                ChangeState::Attempted,
            ),
            (
                ReplacementFollowupPhase::ClosePending,
                CLOSE,
                ChangeState::Planned,
            ),
            (
                ReplacementFollowupPhase::CloseAttempted,
                CLOSE,
                ChangeState::Attempted,
            ),
        ] {
            let original = followup(phase);
            let change = RemoteChange::from(("s", "c-1111111", &original));
            assert_eq!(
                change,
                RemoteChange {
                    id: "sync:replaced:s:c-1111111".into(),
                    kind: ChangeKind::ReplacementFollowup,
                    stack: "s".into(),
                    review: Some(41),
                    target: json!({
                        "gg_id": "c-1111111",
                        "step": step,
                        "provider": "github",
                        "project": "git@github.com:test/repo.git",
                        "old": {
                            "number": 41,
                            "url": "https://example.test/41",
                            "source_branch": "u/old--c-1111111",
                            "target_branch": "main",
                        },
                        "replacement_number": 50,
                        "replacement_url": "https://example.test/50",
                        "replacement_source": "u/s--c-1111111",
                        "replacement_target": "main",
                    }),
                    expected: json!({}),
                    state,
                    source_operation_id: "op_create".into(),
                    owed: true,
                },
                "{phase:?}"
            );
            assert_eq!(ReplacementFollowup::try_from(&change).unwrap(), original);
        }
    }

    #[test]
    fn malformed_entries_do_not_convert() {
        let creation = RemoteChange::from(("s", "c-1111111", &intent(None, false)));
        let mut moved = creation.clone();
        moved.stack = "t".into();
        assert!(ReviewCreationIntent::try_from(&moved)
            .is_err_and(|error| error.to_string().contains("id does not name")));
        let mut headless = creation.clone();
        headless.expected = json!({"head_sha": 7});
        assert!(ReviewCreationIntent::try_from(&headless)
            .is_err_and(|error| error.to_string().contains("bad head_sha")));
        let mut wrong = creation.clone();
        wrong.kind = ChangeKind::ReplacementFollowup;
        assert!(ReviewCreationIntent::try_from(&wrong).is_err());
        assert!(ReplacementFollowup::try_from(&creation).is_err());

        let change = RemoteChange::from((
            "s",
            "c-1111111",
            &followup(ReplacementFollowupPhase::ClosePending),
        ));
        let mut step = change.clone();
        step.target["step"] = json!("merge");
        assert!(ReplacementFollowup::try_from(&step)
            .is_err_and(|error| error.to_string().contains("unknown step")));
        let mut review = change.clone();
        review.review = Some(42);
        assert!(ReplacementFollowup::try_from(&review)
            .is_err_and(|error| error.to_string().contains("not the replaced review")));
        let mut keyless = change;
        keyless.target.as_object_mut().unwrap().remove("gg_id");
        assert!(ReplacementFollowup::try_from(&keyless)
            .is_err_and(|error| error.to_string().contains("missing gg_id")));
        assert_eq!(marker_key(&keyless), "sync:replaced:s:c-1111111");
    }

    /// v0.10.13 config with a creation intent and a follow-up in each phase.
    fn legacy_config() -> Config {
        let followups = [
            ("c-3333333", "comment_pending"),
            ("c-4444444", "comment_attempted"),
            ("c-5555555", "close_pending"),
            ("c-6666666", "close_attempted"),
        ]
        .into_iter()
        .map(|(gg_id, phase)| {
            (
                gg_id.to_string(),
                json!({
                    "provider": "github",
                    "project": "git@github.com:test/repo.git",
                    "old": {"number": 41, "source_branch": "u/old", "target_branch": "main"},
                    "replacement_number": 50,
                    "replacement_source": "u/s",
                    "replacement_target": "main",
                    "operation_id": "op_create",
                    "phase": phase,
                }),
            )
        })
        .collect::<serde_json::Map<_, _>>();
        serde_json::from_value(json!({
            "schema_version": 2,
            "stacks": {"s": {
                "review_creation_intents": {"c-1111111": {
                    "source_branch": "u/s--c-1111111",
                    "target_branch": "main",
                    "origin_operation_id": "op_intent",
                    "head_sha": "abc",
                }},
                "replacement_followups": followups,
            }},
        }))
        .unwrap()
    }

    #[test]
    fn translate_legacy_review_markers_maps_every_phase() {
        let config = legacy_config();
        let stack = &config.stacks["s"];
        assert!(stack.review_creation_intents.is_empty());
        assert!(stack.replacement_followups.is_empty());
        let entries = config
            .pending_remote_changes
            .iter()
            .map(|change| {
                (
                    change.id.as_str(),
                    change.kind,
                    change.target.get("step").and_then(Value::as_str),
                    change.state,
                    change.owed,
                    change.source_operation_id.as_str(),
                )
            })
            .collect::<Vec<_>>();
        use ChangeKind::{ReplacementFollowup as Followup, ReviewCreation as Creation};
        use ChangeState::{Attempted, Planned};
        assert_eq!(
            entries,
            [
                (
                    "sync:create:s:c-1111111",
                    Creation,
                    None,
                    Attempted,
                    false,
                    "op_intent"
                ),
                (
                    "sync:replaced:s:c-3333333",
                    Followup,
                    Some(COMMENT),
                    Planned,
                    true,
                    "op_create"
                ),
                (
                    "sync:replaced:s:c-4444444",
                    Followup,
                    Some(COMMENT),
                    Attempted,
                    true,
                    "op_create"
                ),
                (
                    "sync:replaced:s:c-5555555",
                    Followup,
                    Some(CLOSE),
                    Planned,
                    true,
                    "op_create"
                ),
                (
                    "sync:replaced:s:c-6666666",
                    Followup,
                    Some(CLOSE),
                    Attempted,
                    true,
                    "op_create"
                ),
            ]
        );
        // The url a v0.10.11 follow-up lacked reads as empty.
        let followups = config.replacement_followups_of("s");
        assert_eq!(followups.len(), 4);
        assert!(followups
            .iter()
            .all(|(_, followup)| followup.old.url.is_empty()));
    }

    #[test]
    fn journal_entry_wins_over_legacy_marker() {
        let mut journaled = followup(ReplacementFollowupPhase::ClosePending);
        journaled.replacement_number = 99;
        let journal_entry = RemoteChange::from(("s", "c-3333333", &journaled));
        let mut on_disk = serde_json::to_value(legacy_config()).unwrap();
        on_disk["pending_remote_changes"] = json!([journal_entry]);
        // The legacy marker for the same entry, as an older gg left it.
        on_disk["stacks"]["s"]["replacement_followups"] = json!({"c-3333333": {
            "provider": "github",
            "project": "git@github.com:test/repo.git",
            "old": {"number": 41, "source_branch": "u/old", "target_branch": "main"},
            "replacement_number": 50,
            "replacement_source": "u/s",
            "replacement_target": "main",
            "operation_id": "op_create",
            "phase": "comment_pending",
        }});
        let config: Config = serde_json::from_value(on_disk).unwrap();
        let entries = config
            .pending_remote_changes
            .iter()
            .filter(|change| change.id == followup_id("s", "c-3333333"))
            .collect::<Vec<_>>();
        assert_eq!(entries, [&journal_entry]);
        assert_eq!(
            config.replacement_followups_of("s"),
            [("c-3333333".to_string(), journaled)]
        );
    }

    #[test]
    fn same_gg_id_in_two_stacks_keeps_two_entries() {
        let config: Config = serde_json::from_value(json!({"stacks": {
            "s": {"review_creation_intents": {"c-1111111": {
                "source_branch": "u/s--c-1111111", "target_branch": "main",
                "origin_operation_id": "op_s"}}},
            "t": {"review_creation_intents": {"c-1111111": {
                "source_branch": "u/t--c-1111111", "target_branch": "main",
                "origin_operation_id": "op_t"}}},
        }}))
        .unwrap();
        let ids = config
            .pending_remote_changes
            .iter()
            .map(|change| change.id.as_str())
            .collect::<Vec<_>>();
        assert_eq!(ids, ["sync:create:s:c-1111111", "sync:create:t:c-1111111"]);
        let source = |stack: &str| {
            config
                .get_review_creation_intent(stack, "c-1111111")
                .map(|intent| intent.source_branch)
        };
        assert_eq!(source("s").as_deref(), Some("u/s--c-1111111"));
        assert_eq!(source("t").as_deref(), Some("u/t--c-1111111"));
        let listed = crate::recovery::list_markers(&config)
            .into_iter()
            .map(|marker| (marker.stack, marker.key))
            .collect::<Vec<_>>();
        assert_eq!(
            listed,
            [
                ("s".to_string(), "c-1111111".to_string()),
                ("t".to_string(), "c-1111111".to_string())
            ]
        );
    }
}
