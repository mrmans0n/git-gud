//! Remote branch deletions as a [`RemoteChangeKind`]: the guarded, leased
//! delete that `gg sync` and `gg clean` run through the executor, and that
//! `gg reconcile` (and the commands that resolve first) settle from the
//! remote ref.

use std::cell::Cell;

use git2::{Oid, Repository};

use crate::commands::sync::intent_deletion_deferral;
use crate::config::{Config, PendingRemoteBranchDeletion, RemoteBranchDeletionState};
use crate::error::Result;
use crate::executor::{Observation, Precheck, RemoteChangeKind};
use crate::git;
use crate::operations::RemoteEffect;
use crate::provider::Provider;

/// One queued deletion, as the executor and the resolver see it.
pub(crate) struct DeletionKind<'a> {
    pub(crate) repo: &'a Repository,
    pub(crate) provider: Option<&'a Provider>,
    pub(crate) intent: PendingRemoteBranchDeletion,
    /// `(expected, live)` when `precheck` blocked because the branch moved.
    pub(crate) moved: Cell<Option<(Oid, Oid)>>,
    /// Whether `apply` ran (picks the wording of a failed settle save).
    pub(crate) applied: Cell<bool>,
}

impl<'a> DeletionKind<'a> {
    pub(crate) fn new(
        repo: &'a Repository,
        provider: Option<&'a Provider>,
        intent: PendingRemoteBranchDeletion,
    ) -> Self {
        Self {
            repo,
            provider,
            intent,
            moved: Cell::new(None),
            applied: Cell::new(false),
        }
    }

    fn expected_oid(&self) -> Result<Oid> {
        Ok(Oid::from_str(&self.intent.expected_oid)?)
    }
}

impl RemoteChangeKind for DeletionKind<'_> {
    /// Today's order: the branch is gone (done), it moved (blocked), an open
    /// review targets it or that cannot be checked (deferred).
    fn precheck(&self, _config: &Config) -> Result<Precheck> {
        let expected = self.expected_oid()?;
        let intent = &self.intent;
        let Some(live) =
            git::get_live_remote_branch_oid(self.repo, &intent.remote, &intent.branch)?
        else {
            return Ok(Precheck::AlreadyDone);
        };
        if live != expected {
            self.moved.set(Some((expected, live)));
            return Ok(Precheck::Block(format!(
                "Refusing to delete remote branch '{}': it changed after the local drop (authorized {}, now {}).",
                intent.branch, expected, live
            )));
        }
        Ok(match intent_deletion_deferral(self.provider, intent) {
            Some(message) => Precheck::Defer(message),
            None => Precheck::Proceed,
        })
    }

    /// The precheck's review lookup ran before the attempt was persisted and
    /// may be stale: a review that started targeting the branch since still
    /// stops the delete.
    fn confirm(&self, _config: &Config) -> Result<Precheck> {
        Ok(
            match intent_deletion_deferral(self.provider, &self.intent) {
                Some(message) => Precheck::Defer(message),
                None => Precheck::Proceed,
            },
        )
    }

    /// The delete push, leased on the expected OID.
    fn apply(&self) -> Result<()> {
        self.applied.set(true);
        let intent = &self.intent;
        git::delete_remote_branch_at_oid_classified(
            self.repo,
            &intent.remote,
            &intent.branch,
            self.expected_oid()?,
        )
    }

    /// Read the remote ref. Absent means deleted. A `Pending` intent was never
    /// attempted, so a present branch is not applied whatever its OID. After
    /// an attempt the push was leased on the expected OID, so a branch still
    /// there was not deleted; at another OID the attempt may have deleted it
    /// before someone pushed again.
    fn observe(&self) -> Observation {
        let intent = &self.intent;
        let live = match git::get_live_remote_branch_oid(self.repo, &intent.remote, &intent.branch)
        {
            Ok(live) => live,
            Err(error) => {
                return Observation::Unknown(format!(
                    "{}/{} could not be read ({error})",
                    intent.remote, intent.branch
                ))
            }
        };
        match (live, intent.state) {
            (None, _) => Observation::Applied,
            (Some(_), RemoteBranchDeletionState::Pending) => Observation::Absent,
            (Some(oid), RemoteBranchDeletionState::Deleting)
                if oid.to_string() == intent.expected_oid =>
            {
                Observation::Absent
            }
            (Some(oid), RemoteBranchDeletionState::Deleting) => Observation::Unknown(format!(
                "an earlier deletion attempt has an uncertain prior outcome, and {}/{} now exists at {oid}, not the expected {}",
                intent.remote, intent.branch, intent.expected_oid
            )),
        }
    }

    fn effect(&self) -> RemoteEffect {
        RemoteEffect::BranchDeleted {
            remote: self.intent.remote.clone(),
            branch: self.intent.branch.clone(),
            prior_oid: Some(self.intent.expected_oid.clone()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BRANCH: &str = "u/s--c-1111111";
    const OTHER: &str = "2222222222222222222222222222222222222222";

    fn commit(repo: &Repository, message: &str) -> Oid {
        let sig = git2::Signature::now("Test", "test@example.com").unwrap();
        let tree = repo
            .find_tree(repo.treebuilder(None).unwrap().write().unwrap())
            .unwrap();
        repo.commit(None, &sig, &sig, message, &tree, &[]).unwrap()
    }

    /// A work tree whose `origin` holds `BRANCH` at the returned commit when
    /// `present`.
    fn repo_with_origin(present: bool) -> (tempfile::TempDir, Repository, String) {
        let temp = tempfile::tempdir().unwrap();
        let repo = Repository::init(temp.path().join("work")).unwrap();
        let remote = temp.path().join("remote.git");
        Repository::init_bare(&remote).unwrap();
        repo.remote("origin", remote.to_str().unwrap()).unwrap();
        let oid = commit(&repo, "entry");
        if present {
            let status = std::process::Command::new("git")
                .arg("-C")
                .arg(repo.workdir().unwrap())
                .args([
                    "push",
                    "-q",
                    "origin",
                    &format!("{oid}:refs/heads/{BRANCH}"),
                ])
                .status()
                .unwrap();
            assert!(status.success());
        }
        (temp, repo, oid.to_string())
    }

    fn intent(oid: &str, state: RemoteBranchDeletionState) -> PendingRemoteBranchDeletion {
        PendingRemoteBranchDeletion {
            remote: "origin".into(),
            branch: BRANCH.into(),
            expected_oid: oid.into(),
            source_operation_id: "op_drop".into(),
            gitlab_land_authorization: None,
            landed_review: None,
            landed_entry_oid: None,
            state,
        }
    }

    #[test]
    fn observe_planned_present_is_absent_regardless_of_oid() {
        let (_temp, repo, oid) = repo_with_origin(true);
        for expected in [oid.as_str(), OTHER] {
            let kind = DeletionKind::new(
                &repo,
                None,
                intent(expected, RemoteBranchDeletionState::Pending),
            );
            assert_eq!(kind.observe(), Observation::Absent, "expected {expected}");
        }
    }

    #[test]
    fn observe_attempted_is_absent_only_at_the_expected_oid() {
        let (_temp, repo, oid) = repo_with_origin(true);
        let kind = DeletionKind::new(
            &repo,
            None,
            intent(&oid, RemoteBranchDeletionState::Deleting),
        );
        assert_eq!(kind.observe(), Observation::Absent);
        let kind = DeletionKind::new(
            &repo,
            None,
            intent(OTHER, RemoteBranchDeletionState::Deleting),
        );
        assert!(
            matches!(kind.observe(), Observation::Unknown(reason) if reason.contains("uncertain prior outcome")),
        );
    }

    #[test]
    fn observe_absent_branch_is_applied() {
        let (_temp, repo, oid) = repo_with_origin(false);
        for state in [
            RemoteBranchDeletionState::Pending,
            RemoteBranchDeletionState::Deleting,
        ] {
            let kind = DeletionKind::new(&repo, None, intent(&oid, state));
            assert_eq!(kind.observe(), Observation::Applied);
        }
    }

    #[test]
    fn observe_unreadable_remote_is_unknown() {
        let (_temp, repo, oid) = repo_with_origin(false);
        let mut unreadable = intent(&oid, RemoteBranchDeletionState::Deleting);
        unreadable.remote = "missing".into();
        let kind = DeletionKind::new(&repo, None, unreadable);
        assert!(
            matches!(kind.observe(), Observation::Unknown(reason) if reason.starts_with(&format!("missing/{BRANCH} could not be read ("))),
        );
    }

    #[test]
    fn precheck_orders_absent_moved_then_deferral() {
        let config = Config::default();
        let (_temp, repo, oid) = repo_with_origin(false);
        let kind = DeletionKind::new(
            &repo,
            None,
            intent(&oid, RemoteBranchDeletionState::Pending),
        );
        assert_eq!(kind.precheck(&config).unwrap(), Precheck::AlreadyDone);

        let (_temp, repo, oid) = repo_with_origin(true);
        let kind = DeletionKind::new(
            &repo,
            None,
            intent(OTHER, RemoteBranchDeletionState::Pending),
        );
        assert!(matches!(
            kind.precheck(&config).unwrap(),
            Precheck::Block(_)
        ));
        assert_eq!(
            kind.moved.get(),
            Some((Oid::from_str(OTHER).unwrap(), Oid::from_str(&oid).unwrap()))
        );

        // Present at the expected OID, but no provider to check for reviews.
        let kind = DeletionKind::new(
            &repo,
            None,
            intent(&oid, RemoteBranchDeletionState::Pending),
        );
        assert!(
            matches!(kind.precheck(&config).unwrap(), Precheck::Defer(message) if message.contains("no provider detected"))
        );
        assert_eq!(kind.moved.get(), None);
    }

    #[test]
    fn confirm_rechecks_reviews() {
        let (_temp, repo, oid) = repo_with_origin(true);
        let kind = DeletionKind::new(
            &repo,
            None,
            intent(&oid, RemoteBranchDeletionState::Pending),
        );
        assert!(
            matches!(kind.confirm(&Config::default()).unwrap(), Precheck::Defer(message) if message.contains("no provider detected"))
        );
    }

    #[test]
    fn apply_at_a_stale_lease_is_a_rejection_and_deletes_nothing() {
        let (_temp, repo, oid) = repo_with_origin(true);
        let kind = DeletionKind::new(
            &repo,
            None,
            intent(OTHER, RemoteBranchDeletionState::Deleting),
        );
        let error = kind.apply().unwrap_err();
        assert!(
            crate::provider_error::is_not_applied(&error),
            "a stale lease proves nothing was deleted: {error}"
        );
        assert_eq!(
            git::get_live_remote_branch_oid(&repo, "origin", BRANCH)
                .unwrap()
                .map(|live| live.to_string()),
            Some(oid)
        );
    }

    #[test]
    fn apply_refused_by_the_server_is_a_rejection() {
        let (temp, repo, oid) = repo_with_origin(true);
        let hook = temp.path().join("remote.git/hooks/pre-receive");
        std::fs::write(&hook, "#!/bin/sh\necho 'deletion rejected' >&2\nexit 1\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let kind = DeletionKind::new(
            &repo,
            None,
            intent(&oid, RemoteBranchDeletionState::Deleting),
        );
        let error = kind.apply().unwrap_err();
        assert!(crate::provider_error::is_not_applied(&error), "{error}");
        assert!(kind.applied.get());
    }

    #[test]
    fn apply_at_the_expected_oid_deletes_the_branch() {
        let (_temp, repo, oid) = repo_with_origin(true);
        let kind = DeletionKind::new(
            &repo,
            None,
            intent(&oid, RemoteBranchDeletionState::Deleting),
        );
        kind.apply().unwrap();
        assert_eq!(kind.observe(), Observation::Applied);
    }

    #[test]
    fn effect_is_the_leased_branch_deletion() {
        let (_temp, repo, oid) = repo_with_origin(false);
        let kind = DeletionKind::new(
            &repo,
            None,
            intent(&oid, RemoteBranchDeletionState::Pending),
        );
        assert_eq!(
            kind.effect(),
            RemoteEffect::BranchDeleted {
                remote: "origin".into(),
                branch: BRANCH.into(),
                prior_oid: Some(oid),
            }
        );
    }
}
