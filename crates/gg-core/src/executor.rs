//! Generic executor for journaled remote changes (spec §2). Remote branch
//! deletions, land's direct merge and post-merge maintenance, and sync's
//! review creation and replaced-review follow-ups run through it.
//!
//! Two entry points sit side by side. [`execute`] runs a change that has a
//! journal entry (id, `observe`, `on_applied`, `owed`) through a
//! [`RemoteChangeKind`]. [`execute_convergent`] runs a change that has no
//! entry because rerunning the command recomputes and resends it (a push, a
//! title, body or base edit, a comment, a stack link): it takes closures,
//! writes the barrier, makes the call, records the effect, and returns the
//! call's result unchanged. Both run the remote call inside
//! `change_point::in_executor`, which tags its trace line `executor`.

use crate::config::Config;
use crate::error::{GgError, Result};
use crate::journal::{ChangeState, RemoteChange};
use crate::operations::RemoteEffect;
use crate::{change_point, provider_error::is_not_applied};

/// One kind of remote change, as the executor sees it.
pub trait RemoteChangeKind {
    /// Today's guards; decides whether anything is sent.
    fn precheck(&self, config: &Config) -> Result<Precheck>;
    /// A last check against the live remote. Runs after the entry is saved as
    /// `Attempted` and before `apply`; the default proceeds. An error settles
    /// the entry as unsent (owed: back to planned, else removed) and is
    /// returned.
    fn confirm(&self, _config: &Config) -> Result<Precheck> {
        Ok(Precheck::Proceed)
    }
    /// The one forge or git call. A rejection must be a `ProviderRejected`;
    /// any other error is treated as an unknown outcome.
    fn apply(&self) -> Result<()>;
    /// Ask the forge what happened after an unknown outcome. Called once.
    fn observe(&self) -> Observation;
    /// What the operation record gets when the change took effect.
    fn effect(&self) -> RemoteEffect;
    /// The effect the `Effect` checkpoint records when the change took
    /// effect, or `None` for a change whose operation record has never
    /// carried one (the closing comment on a replaced review). The default
    /// records [`RemoteChangeKind::effect`].
    fn recorded_effect(&self) -> Option<RemoteEffect> {
        Some(self.effect())
    }
    /// Settle the applied change `id` in `config`, in memory, before the save
    /// that records it. The default removes the entry; a kind with more to do
    /// (install a mapping, advance to its next step) does it in the same save.
    fn on_applied(&self, config: &mut Config, id: &str) {
        config.remove_change(id);
    }
}

/// Result of [`RemoteChangeKind::precheck`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Precheck {
    /// Send the change.
    Proceed,
    /// The remote already matches; drop any journal entry.
    AlreadyDone,
    /// Not now; nothing is written.
    Defer(String),
    /// Refused; nothing is written.
    Block(String),
}

/// Result of [`RemoteChangeKind::observe`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Observation {
    /// The change is on the forge.
    Applied,
    /// The change is not on the forge.
    Absent,
    /// The forge could not say; the entry stays attempted.
    Unknown(String),
}

/// Segment events the caller maps onto its operation record.
pub enum ExecCheckpoint<'a> {
    /// Before the entry is saved as attempted.
    Barrier,
    /// The change took effect; record this effect.
    Effect(&'a RemoteEffect),
    /// The segment settled as not applied.
    NotApplied,
    /// The segment settled as applied.
    Complete,
}

/// How an execution ended; unknown is `Err(RemoteMutationUncertain)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExecOutcome {
    /// Applied, directly or confirmed by `observe`.
    Applied,
    /// The precheck or confirm found nothing to do.
    AlreadyDone,
    /// The precheck or confirm deferred the change.
    Deferred(String),
    /// The precheck or confirm blocked the change.
    Blocked(String),
    /// `observe` found the change absent.
    NotApplied,
}

/// Segment events of [`execute_convergent`].
pub enum ConvergentCheckpoint<'a> {
    /// Before the call.
    Barrier,
    /// The call succeeded; record this effect.
    Effect(&'a RemoteEffect),
}

/// Run one convergent remote change: no journal entry, no `observe`.
///
/// Order: `checkpoint(Barrier)` (a failure returns before `apply` runs),
/// `apply` inside the executor scope, then on `Ok` the `Effect` checkpoint
/// when `effect` returns `Some`, then `change_point::settled()`. The call's
/// result is returned unchanged, Ok or Err; the caller settles its own
/// segment and a rerun recomputes anything left undone.
///
/// `settled()` runs after every convergent call (debug builds only), so a
/// manual `GG_TEST_CRASH_AT=N:after_settle` on a convergent point aborts there.
/// A failed `Effect` checkpoint returns its error before `settled()`, as in
/// [`execute`].
pub fn execute_convergent<T>(
    apply: impl FnOnce() -> Result<T>,
    effect: impl FnOnce(&T) -> Option<RemoteEffect>,
    checkpoint: &mut impl FnMut(ConvergentCheckpoint) -> Result<()>,
) -> Result<T> {
    checkpoint(ConvergentCheckpoint::Barrier)?;
    let result = change_point::in_executor(apply);
    if let Ok(value) = &result {
        if let Some(effect) = effect(value) {
            checkpoint(ConvergentCheckpoint::Effect(&effect))?;
        }
    }
    change_point::settled();
    result
}

type Save<'a> = &'a mut dyn FnMut(&mut Config) -> Result<()>;
type Checkpoint<'a> = &'a mut dyn FnMut(ExecCheckpoint, &mut Config) -> Result<()>;

/// Run one remote change through the journal.
///
/// Write order: precheck, `checkpoint(Barrier)`, the entry saved as
/// `Attempted`, `confirm`, then `apply`, then settle (on success the
/// `Effect` checkpoint and [`RemoteChangeKind::on_applied`]; otherwise the
/// entry removed or returned to planned; saved, then the matching
/// checkpoint). `change_point::settled()`
/// runs exactly once and never before `apply`: after the final settle save
/// and checkpoint when the change settles, or straight after `observe` when
/// the outcome stays unknown (nothing is saved then; the entry stays
/// `Attempted`).
/// A rejection returns the original error, except for kinds that stash their
/// failure (the review-creation kinds): those return a stand-in, and the caller
/// recovers the original through the kind (`take_failure()`). An unresolved unknown outcome
/// returns `RemoteMutationUncertain` and leaves the entry attempted.
pub fn execute(
    config: &mut Config,
    change: RemoteChange,
    kind: &impl RemoteChangeKind,
    save: &mut impl FnMut(&mut Config) -> Result<()>,
    checkpoint: &mut impl FnMut(ExecCheckpoint, &mut Config) -> Result<()>,
) -> Result<ExecOutcome> {
    match kind.precheck(config)? {
        Precheck::Proceed => {}
        Precheck::AlreadyDone => {
            if config.remove_change(&change.id) {
                save(config)?;
            }
            return Ok(ExecOutcome::AlreadyDone);
        }
        Precheck::Defer(reason) => return Ok(ExecOutcome::Deferred(reason)),
        Precheck::Block(reason) => return Ok(ExecOutcome::Blocked(reason)),
    }
    checkpoint(ExecCheckpoint::Barrier, config)?;
    let (id, owed) = (change.id.clone(), change.owed);
    config.upsert_change(RemoteChange {
        state: ChangeState::Attempted,
        ..change
    });
    save(config)?;
    let confirmed = match kind.confirm(config) {
        Ok(confirmed) => confirmed,
        Err(error) => {
            settle_unsent(config, &id, owed, save, checkpoint).map_err(|save_error| {
                GgError::DurabilityCheckpoint(format!(
                    "{error}; additionally failed to record it: {save_error}"
                ))
            })?;
            return Err(error);
        }
    };
    match confirmed {
        Precheck::Proceed => {}
        Precheck::AlreadyDone => {
            if config.remove_change(&id) {
                save(config)?;
            }
            checkpoint(ExecCheckpoint::NotApplied, config)?;
            return Ok(ExecOutcome::AlreadyDone);
        }
        Precheck::Defer(reason) => {
            settle_unsent(config, &id, owed, save, checkpoint)?;
            return Ok(ExecOutcome::Deferred(reason));
        }
        Precheck::Block(reason) => {
            settle_unsent(config, &id, owed, save, checkpoint)?;
            return Ok(ExecOutcome::Blocked(reason));
        }
    }
    match change_point::in_executor(|| kind.apply()) {
        Ok(()) => settle_applied(config, kind, &id, save, checkpoint),
        Err(error) if is_not_applied(&error) => {
            settle_not_applied(config, &id, owed, save, checkpoint).map_err(|save_error| {
                GgError::DurabilityCheckpoint(format!(
                    "{error}; additionally failed to record it: {save_error}"
                ))
            })?;
            Err(error)
        }
        Err(_) => match kind.observe() {
            Observation::Applied => settle_applied(config, kind, &id, save, checkpoint),
            Observation::Absent => {
                settle_not_applied(config, &id, owed, save, checkpoint)?;
                Ok(ExecOutcome::NotApplied)
            }
            Observation::Unknown(reason) => {
                change_point::settled();
                Err(GgError::RemoteMutationUncertain(format!(
                    "{reason}; the change stays journaled, run `gg reconcile` to resolve it"
                )))
            }
        },
    }
}

fn settle_applied(
    config: &mut Config,
    kind: &impl RemoteChangeKind,
    id: &str,
    save: Save,
    checkpoint: Checkpoint,
) -> Result<ExecOutcome> {
    if let Some(effect) = kind.recorded_effect() {
        checkpoint(ExecCheckpoint::Effect(&effect), config)?;
    }
    kind.on_applied(config, id);
    save(config)?;
    checkpoint(ExecCheckpoint::Complete, config)?;
    change_point::settled();
    Ok(ExecOutcome::Applied)
}

fn settle_not_applied(
    config: &mut Config,
    id: &str,
    owed: bool,
    save: Save,
    checkpoint: Checkpoint,
) -> Result<()> {
    settle_unsent(config, id, owed, save, checkpoint)?;
    change_point::settled();
    Ok(())
}

/// Settle an entry whose `apply` never ran (confirm deferred or blocked).
/// No `settled()`: nothing was applied.
fn settle_unsent(
    config: &mut Config,
    id: &str,
    owed: bool,
    save: Save,
    checkpoint: Checkpoint,
) -> Result<()> {
    if owed {
        if let Some(entry) = config
            .pending_remote_changes
            .iter_mut()
            .find(|c| c.id == id)
        {
            entry.state = ChangeState::Planned;
        }
    } else {
        config.remove_change(id);
    }
    save(config)?;
    checkpoint(ExecCheckpoint::NotApplied, config)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::journal::ChangeKind;
    use std::cell::RefCell;

    struct FakeKind {
        precheck: Precheck,
        confirm: Precheck,
        apply: RefCell<Option<Result<()>>>,
        observe: Observation,
    }

    impl FakeKind {
        fn new(apply: Result<()>, observe: Observation) -> Self {
            Self {
                precheck: Precheck::Proceed,
                confirm: Precheck::Proceed,
                apply: RefCell::new(Some(apply)),
                observe,
            }
        }
    }

    impl RemoteChangeKind for FakeKind {
        fn precheck(&self, _: &Config) -> Result<Precheck> {
            Ok(self.precheck.clone())
        }
        fn confirm(&self, _: &Config) -> Result<Precheck> {
            Ok(self.confirm.clone())
        }
        fn apply(&self) -> Result<()> {
            self.apply.borrow_mut().take().expect("apply once")
        }
        fn observe(&self) -> Observation {
            self.observe.clone()
        }
        fn effect(&self) -> RemoteEffect {
            RemoteEffect::PrMerged {
                number: 7,
                url: "u".into(),
            }
        }
    }

    fn change(owed: bool) -> RemoteChange {
        RemoteChange {
            id: "c1".into(),
            kind: ChangeKind::DirectMerge,
            stack: "s".into(),
            review: Some(7),
            target: serde_json::Value::Null,
            expected: serde_json::Value::Null,
            state: ChangeState::Planned,
            source_operation_id: String::new(),
            owed,
        }
    }

    fn rejected() -> GgError {
        GgError::ProviderRejected {
            action: "merge".into(),
            message: "no".into(),
        }
    }

    /// Runs `execute`, returning the outcome, final config, and call log.
    fn run(
        kind: &FakeKind,
        owed: bool,
        start: Vec<RemoteChange>,
    ) -> (Result<ExecOutcome>, Config, Vec<String>) {
        let mut config = Config {
            pending_remote_changes: start,
            ..Config::default()
        };
        let log = RefCell::new(Vec::new());
        let result = execute(
            &mut config,
            change(owed),
            kind,
            &mut |c: &mut Config| {
                log.borrow_mut()
                    .push(format!("save:{}", c.pending_remote_changes.len()));
                Ok(())
            },
            &mut |cp: ExecCheckpoint, _: &mut Config| {
                log.borrow_mut().push(
                    match cp {
                        ExecCheckpoint::Barrier => "barrier",
                        ExecCheckpoint::Effect(_) => "effect",
                        ExecCheckpoint::NotApplied => "not_applied",
                        ExecCheckpoint::Complete => "complete",
                    }
                    .to_string(),
                );
                Ok(())
            },
        );
        (result, config, log.into_inner())
    }

    #[test]
    fn ok_records_effect_and_removes_entry() {
        let kind = FakeKind::new(Ok(()), Observation::Absent);
        let (result, config, log) = run(&kind, false, vec![]);
        assert_eq!(result.unwrap(), ExecOutcome::Applied);
        assert!(config.pending_remote_changes.is_empty());
        assert_eq!(log, ["barrier", "save:1", "effect", "save:0", "complete"]);
    }

    #[test]
    fn rejected_removes_attempt_only_entry() {
        let kind = FakeKind::new(Err(rejected()), Observation::Applied);
        let (result, config, log) = run(&kind, false, vec![]);
        assert!(is_not_applied(&result.unwrap_err()));
        assert!(config.pending_remote_changes.is_empty());
        assert_eq!(log, ["barrier", "save:1", "save:0", "not_applied"]);
    }

    #[test]
    fn rejected_returns_owed_entry_to_planned() {
        let kind = FakeKind::new(Err(rejected()), Observation::Applied);
        let (result, config, _) = run(&kind, true, vec![change(true)]);
        assert!(result.is_err());
        assert_eq!(config.pending_remote_changes.len(), 1);
        assert_eq!(config.pending_remote_changes[0].state, ChangeState::Planned);
    }

    #[test]
    fn unknown_then_observe_applied_settles_applied() {
        let err = GgError::RemoteMutationUncertain("lost".into());
        let kind = FakeKind::new(Err(err), Observation::Applied);
        let (result, config, log) = run(&kind, false, vec![]);
        assert_eq!(result.unwrap(), ExecOutcome::Applied);
        assert!(config.pending_remote_changes.is_empty());
        assert_eq!(log.last().unwrap(), "complete");
    }

    #[test]
    fn unknown_then_observe_absent_settles_not_applied() {
        let err = GgError::RemoteMutationUncertain("lost".into());
        let kind = FakeKind::new(Err(err), Observation::Absent);
        let (result, config, log) = run(&kind, false, vec![]);
        assert_eq!(result.unwrap(), ExecOutcome::NotApplied);
        assert!(config.pending_remote_changes.is_empty());
        assert_eq!(log.last().unwrap(), "not_applied");
    }

    #[test]
    fn unknown_then_observe_unknown_keeps_attempted_and_errors() {
        let err = GgError::RemoteMutationUncertain("lost".into());
        let kind = FakeKind::new(Err(err), Observation::Unknown("no idea".into()));
        let (result, config, log) = run(&kind, false, vec![]);
        let message = result.unwrap_err().to_string();
        assert!(message.contains("gg reconcile"), "{message}");
        assert_eq!(config.pending_remote_changes.len(), 1);
        assert_eq!(
            config.pending_remote_changes[0].state,
            ChangeState::Attempted
        );
        assert_eq!(log, ["barrier", "save:1"]);
    }

    #[test]
    fn barrier_checkpoint_precedes_entry_save() {
        let kind = FakeKind::new(Ok(()), Observation::Absent);
        let (_, _, log) = run(&kind, false, vec![]);
        assert_eq!(&log[..2], ["barrier", "save:1"]);
    }

    #[test]
    fn precheck_defer_writes_nothing() {
        let mut kind = FakeKind::new(Ok(()), Observation::Absent);
        kind.precheck = Precheck::Defer("later".into());
        let (result, config, log) = run(&kind, false, vec![change(true)]);
        assert_eq!(result.unwrap(), ExecOutcome::Deferred("later".into()));
        assert_eq!(config.pending_remote_changes.len(), 1);
        assert_eq!(config.pending_remote_changes[0].state, ChangeState::Planned);
        assert!(log.is_empty());
    }

    #[test]
    fn precheck_already_done_removes_entry_and_saves() {
        let mut kind = FakeKind::new(Ok(()), Observation::Absent);
        kind.precheck = Precheck::AlreadyDone;
        let (result, config, log) = run(&kind, false, vec![change(false)]);
        assert_eq!(result.unwrap(), ExecOutcome::AlreadyDone);
        assert!(config.pending_remote_changes.is_empty());
        assert_eq!(log, ["save:0"]);
    }

    #[test]
    fn confirm_defer_returns_owed_entry_to_planned() {
        let mut kind = FakeKind::new(Ok(()), Observation::Absent);
        kind.confirm = Precheck::Defer("r".into());
        let (result, config, log) = run(&kind, true, vec![]);
        assert_eq!(result.unwrap(), ExecOutcome::Deferred("r".into()));
        assert_eq!(config.pending_remote_changes.len(), 1);
        assert_eq!(config.pending_remote_changes[0].state, ChangeState::Planned);
        assert_eq!(log, ["barrier", "save:1", "save:1", "not_applied"]);
        // `settled()` is not observable in-process (the hook reads its env
        // once); apply never running is what keeps it uncalled.
        assert!(kind.apply.borrow().is_some(), "apply must not run");
    }

    #[test]
    fn confirm_block_removes_attempt_only_entry() {
        let mut kind = FakeKind::new(Ok(()), Observation::Absent);
        kind.confirm = Precheck::Block("no".into());
        let (result, config, log) = run(&kind, false, vec![]);
        assert_eq!(result.unwrap(), ExecOutcome::Blocked("no".into()));
        assert!(config.pending_remote_changes.is_empty());
        assert_eq!(log, ["barrier", "save:1", "save:0", "not_applied"]);
        assert!(kind.apply.borrow().is_some(), "apply must not run");
    }

    #[test]
    fn confirm_already_done_removes_entry() {
        let mut kind = FakeKind::new(Ok(()), Observation::Absent);
        kind.confirm = Precheck::AlreadyDone;
        let (result, config, log) = run(&kind, false, vec![]);
        assert_eq!(result.unwrap(), ExecOutcome::AlreadyDone);
        assert!(config.pending_remote_changes.is_empty());
        assert_eq!(log, ["barrier", "save:1", "save:0", "not_applied"]);
    }

    fn entry(id: &str) -> RemoteChange {
        RemoteChange {
            id: id.into(),
            ..change(false)
        }
    }

    #[test]
    fn upsert_keeps_entry_position() {
        let kind = FakeKind::new(Ok(()), Observation::Absent);
        let mut config = Config {
            pending_remote_changes: vec![entry("a"), entry("c1"), entry("c")],
            ..Config::default()
        };
        let mut first = true;
        let mut order = Vec::new();
        let _ = execute(
            &mut config,
            change(false),
            &kind,
            &mut |c: &mut Config| {
                if first {
                    first = false;
                    order = c
                        .pending_remote_changes
                        .iter()
                        .map(|e| e.id.clone())
                        .collect();
                    assert_eq!(c.pending_remote_changes[1].state, ChangeState::Attempted);
                }
                Ok(())
            },
            &mut |_: ExecCheckpoint, _: &mut Config| Ok(()),
        );
        assert_eq!(order, ["a", "c1", "c"]);
    }

    /// A kind whose `on_applied` advances its entry to the next step instead
    /// of removing it, and whose change records no effect.
    struct Advancing(FakeKind);

    impl RemoteChangeKind for Advancing {
        fn precheck(&self, c: &Config) -> Result<Precheck> {
            self.0.precheck(c)
        }
        fn apply(&self) -> Result<()> {
            self.0.apply()
        }
        fn observe(&self) -> Observation {
            self.0.observe()
        }
        fn effect(&self) -> RemoteEffect {
            self.0.effect()
        }
        fn recorded_effect(&self) -> Option<RemoteEffect> {
            None
        }
        fn on_applied(&self, config: &mut Config, id: &str) {
            let entry = config
                .pending_remote_changes
                .iter_mut()
                .find(|c| c.id == id)
                .expect("the applied entry is journaled");
            entry.target = serde_json::json!({"step": "next"});
            entry.state = ChangeState::Planned;
        }
    }

    #[test]
    fn on_applied_runs_in_the_settle_save() {
        let kind = Advancing(FakeKind::new(Ok(()), Observation::Absent));
        let mut config = Config::default();
        let mut saved = Vec::new();
        let mut log = Vec::new();
        let result = execute(
            &mut config,
            change(true),
            &kind,
            &mut |c: &mut Config| {
                saved.push(c.pending_remote_changes.clone());
                Ok(())
            },
            &mut |cp: ExecCheckpoint, _: &mut Config| {
                log.push(matches!(cp, ExecCheckpoint::Effect(_)));
                Ok(())
            },
        );
        assert_eq!(result.unwrap(), ExecOutcome::Applied);
        // The attempt, then the settle save, which already sees the advanced
        // entry; no effect checkpoint for a change that records none.
        assert_eq!(saved.len(), 2);
        assert_eq!(saved[0][0].state, ChangeState::Attempted);
        assert_eq!(saved[1].len(), 1);
        assert_eq!(saved[1][0].state, ChangeState::Planned);
        assert_eq!(saved[1][0].target, serde_json::json!({"step": "next"}));
        assert_eq!(config.pending_remote_changes, saved[1]);
        assert_eq!(log, [false, false]);
    }

    #[test]
    fn rejection_with_failed_settle_save_reports_both() {
        let kind = FakeKind::new(Err(rejected()), Observation::Absent);
        let mut config = Config::default();
        let mut saves = 0;
        let result = execute(
            &mut config,
            change(false),
            &kind,
            &mut |_: &mut Config| {
                saves += 1;
                if saves == 2 {
                    Err(GgError::Other("disk".into()))
                } else {
                    Ok(())
                }
            },
            &mut |_: ExecCheckpoint, _: &mut Config| Ok(()),
        );
        match result {
            Err(GgError::DurabilityCheckpoint(msg)) => {
                assert!(msg.contains("no") && msg.contains("disk"), "{msg}");
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn confirm_error_settles_unsent_and_returns_error() {
        struct Failing(FakeKind);
        impl RemoteChangeKind for Failing {
            fn precheck(&self, c: &Config) -> Result<Precheck> {
                self.0.precheck(c)
            }
            fn confirm(&self, _: &Config) -> Result<Precheck> {
                Err(GgError::Other("probe".into()))
            }
            fn apply(&self) -> Result<()> {
                self.0.apply()
            }
            fn observe(&self) -> Observation {
                self.0.observe()
            }
            fn effect(&self) -> RemoteEffect {
                self.0.effect()
            }
        }
        for (owed, left) in [(false, 0), (true, 1)] {
            let kind = Failing(FakeKind::new(Ok(()), Observation::Absent));
            let mut config = Config::default();
            let mut log = Vec::new();
            let result = execute(
                &mut config,
                change(owed),
                &kind,
                &mut |_: &mut Config| Ok(()),
                &mut |cp: ExecCheckpoint, _: &mut Config| {
                    log.push(matches!(cp, ExecCheckpoint::NotApplied));
                    Ok(())
                },
            );
            assert!(result.unwrap_err().to_string().contains("probe"));
            assert_eq!(config.pending_remote_changes.len(), left);
            assert_eq!(log, [false, true]);
            assert!(kind.0.apply.borrow().is_some(), "apply must not run");
        }
    }

    fn convergent_log(effect: Option<RemoteEffect>) -> Vec<String> {
        let log = RefCell::new(Vec::new());
        let result = execute_convergent(
            || {
                log.borrow_mut().push("apply".to_string());
                Ok(5)
            },
            |value| {
                assert_eq!(*value, 5);
                effect
            },
            &mut |cp: ConvergentCheckpoint| {
                log.borrow_mut().push(
                    match cp {
                        ConvergentCheckpoint::Barrier => "barrier",
                        ConvergentCheckpoint::Effect(_) => "effect",
                    }
                    .to_string(),
                );
                Ok(())
            },
        );
        assert_eq!(result.unwrap(), 5);
        log.into_inner()
    }

    #[test]
    fn convergent_writes_barrier_then_calls_then_effect() {
        let effect = RemoteEffect::PrMerged {
            number: 7,
            url: "u".into(),
        };
        assert_eq!(convergent_log(Some(effect)), ["barrier", "apply", "effect"]);
        assert_eq!(convergent_log(None), ["barrier", "apply"]);
    }

    #[test]
    fn convergent_returns_the_call_error_unchanged() {
        type Variant = fn(&GgError) -> bool;
        let cases: [(GgError, bool, Variant); 2] = [
            (rejected(), true, |e| {
                matches!(e, GgError::ProviderRejected { .. })
            }),
            (
                GgError::RemoteMutationUncertain("lost".into()),
                false,
                |e| matches!(e, GgError::RemoteMutationUncertain(_)),
            ),
        ];
        for (error, not_applied, same_variant) in cases {
            let expected = error.to_string();
            let mut effects = 0;
            let result: Result<()> = execute_convergent(
                || Err(error),
                |_| {
                    Some(RemoteEffect::PrMerged {
                        number: 1,
                        url: "u".into(),
                    })
                },
                &mut |cp: ConvergentCheckpoint| {
                    if matches!(cp, ConvergentCheckpoint::Effect(_)) {
                        effects += 1;
                    }
                    Ok(())
                },
            );
            let got = result.unwrap_err();
            assert_eq!(got.to_string(), expected);
            assert_eq!(is_not_applied(&got), not_applied);
            assert!(same_variant(&got), "variant changed: {got:?}");
            assert_eq!(effects, 0, "no effect checkpoint on an error");
        }
    }

    #[test]
    fn convergent_barrier_failure_skips_the_call() {
        let mut called = false;
        let result: Result<()> = execute_convergent(
            || {
                called = true;
                Ok(())
            },
            |_| None,
            &mut |_: ConvergentCheckpoint| Err(GgError::Other("barrier".into())),
        );
        assert!(result.unwrap_err().to_string().contains("barrier"));
        assert!(!called, "the call must not run after a failed barrier");
    }
}
