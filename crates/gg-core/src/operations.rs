//! Per-repo operation log for `gg undo`.
//!
//! See `docs/plans/2026-04-17-task-5-gg-undo-op-log-design.md` for the
//! architectural contract (decisions D1–D11).
//!
//! This module owns the record/replay seam for `gg undo`:
//! - [`OperationRecord`] + [`OperationKind`] + [`OperationStatus`]: the durable
//!   schema persisted at `<commondir>/gg/operations/<id>.json`.
//! - [`OperationStore`]: atomic save/load/list/prune.
//! - [`OperationGuard`]: RAII-ish guard returned alongside the operation lock.
//! - [`snapshot_refs`] + [`SnapshotScope`]: ref capture for `refs_before`
//!   / `refs_after`.
//! - [`run_undo`] + [`UndoOptions`] + [`UndoOutcome`]: undo replay.
//!
//! The on-disk schema is versioned by [`SCHEMA_VERSION`]. Optional fields
//! are always `#[serde(default, skip_serializing_if = "…")]` so a future
//! schema version can deserialize under the current version (forward-compat).
//!
//! One command invocation writes one record. Commands that mutate the remote
//! in several durable steps (`sync`, `land`, `clean`) enter an
//! [`InvocationScope`]; inside it every segment [`crate::git::begin_recorded_op`]
//! opens becomes a [`Checkpoint`] of the same record, persisted (atomic
//! replace + fsync) before the next remote mutation starts. The record's
//! top-level `touched_remote`, `remote_effects` and refs are the invocation
//! aggregate, so `gg undo` treats the command as one unit.

use std::cell::RefCell;
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use git2::{BranchType, Repository};
use serde::{Deserialize, Serialize};

use crate::config::{Config, PendingRemoteBranchDeletion};
use crate::durable::ReplaceOutcome;
use crate::error::{GgError, Result};
use crate::stack::Stack;

/// Newest durable schema version for operation records this binary reads and
/// writes. Bump it only for a change an older binary would lose or misread
/// (3: per-invocation checkpoints and v0.10.11's remote-effect variants). A
/// binary never overwrites a newer record.
pub const SCHEMA_VERSION: u32 = 3;

/// Schema of a record v0.10.10 reads correctly: no checkpoints and only the
/// remote-effect variants it knows. Each record is written at the lowest
/// schema its content needs (see [`OperationRecord::required_schema_version`]).
pub const BASE_SCHEMA_VERSION: u32 = 2;

/// Cap for counted operation history, in records (one per command
/// invocation). Pruning never removes Pending records or records referenced by
/// live review-creation, GitLab landing-attempt, or post-merge maintenance
/// recovery state, but those records share the cap and can reduce retained
/// ordinary history. Records cited by a pending remote-deletion intent are
/// protected outside the cap until that intent clears.
pub const OPERATION_LOG_CAP: usize = 100;

/// How long a `Pending` record may live before the sweep promotes it to
/// `Interrupted`. 30s is 3× the existing operation-lock timeout.
pub(crate) const PENDING_STALENESS_MS: u64 = 30_000;

/// Reserved top-level branch names that never belong to a user namespace,
/// excluded from `SnapshotScope::AllUserBranches`.
const TRUNK_EXCLUSIONS: &[&str] = &["main", "master", "trunk"];
const INTERRUPTED_REBASE_MARKER: &str = "interrupted-rebase-operation.json";

// ---------------------------------------------------------------------------
// Record schema
// ---------------------------------------------------------------------------

/// The kind of operation a record represents. Serialized as snake_case.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OperationKind {
    Drop,
    Squash,
    Split,
    Unstack,
    Rebase,
    Reorder,
    Absorb,
    Checkout,
    Nav,
    Sync,
    Land,
    Clean,
    Reconcile,
    Restack,
    Run,
    Undo,
}

/// Lifecycle status of an operation record.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OperationStatus {
    /// Mutation started but `finalize` not yet called. May be an
    /// in-flight process or a crashed one.
    Pending,
    /// Mutation finished successfully; `finalize` ran.
    Committed,
    /// Mutation did not finish; the sweep promoted a stale `Pending`.
    Interrupted,
}

/// Snapshot of a single ref's target at a point in time.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RefSnapshot {
    /// Fully-qualified reference name (e.g. `refs/heads/nacho/feat/1`) or
    /// the literal `"HEAD"`.
    pub name: String,
    /// Target OID as a hex string, or `None` if the ref did not exist.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    /// True if this snapshot represents `HEAD`.
    #[serde(default)]
    pub is_head: bool,
    /// For `HEAD` snapshots: the symbolic ref HEAD pointed at, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head_symbolic: Option<String>,
}

/// A remote-side effect produced by the operation. `gg undo` does not reverse
/// these — it surfaces them as provider-specific revert hints instead.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RemoteEffect {
    /// A branch was pushed to a remote.
    Pushed {
        remote: String,
        branch: String,
        force: bool,
    },
    /// A remote branch was deleted. `prior_oid` is captured from the live
    /// server tip when available so the refusal hint can restore it.
    BranchDeleted {
        remote: String,
        branch: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        prior_oid: Option<String>,
    },
    /// A pull/merge request was created.
    PrCreated { number: u64, url: String },
    /// A pull/merge request was merged.
    PrMerged { number: u64, url: String },
    /// A pull/merge request was closed (without merging).
    PrClosed { number: u64, url: String },
    /// A pull/merge request's squash-on-merge setting was updated.
    PrSquashUpdated { number: u64, squash: bool },
    /// A pull/merge request was retargeted to a new base branch.
    PrBaseUpdated { number: u64, base: String },
}

/// One repository-local remote-deletion intent changed by an Undo operation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteBranchDeletionChange {
    pub remote: String,
    pub branch: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before: Option<PendingRemoteBranchDeletion>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<PendingRemoteBranchDeletion>,
}

/// One durable step of a command invocation: the segment of work between two
/// persistence points, typically one remote mutation or one local phase.
///
/// The last checkpoint of a `Pending` or `Interrupted` record is the segment
/// that was open when the command stopped; every earlier one was closed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Checkpoint {
    /// What the segment did (e.g. `sync`, `land:retarget`, `clean remote deletion`).
    pub label: String,
    /// Raw args plus any segment identity (`land:*`) recovery matches on.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    /// Ref snapshot when the segment opened.
    #[serde(default)]
    pub refs_before: Vec<RefSnapshot>,
    /// Ref snapshot when the segment closed (empty while open).
    #[serde(default)]
    pub refs_after: Vec<RefSnapshot>,
    #[serde(default)]
    pub remote_effects: Vec<RemoteEffect>,
    #[serde(default)]
    pub touched_remote: bool,
    pub created_at_ms: u64,
}

/// Durable operation record. One JSON file per record.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OperationRecord {
    /// `op_<13-digit-ms>_<32-char-uuid>`. Sortable lexically ↔ chronologically.
    pub id: String,
    /// Schema version at write time.
    pub schema_version: u32,
    pub kind: OperationKind,
    pub status: OperationStatus,
    pub created_at_ms: u64,
    /// Raw CLI args `std::env::args().skip(1)` so operators can audit what ran.
    pub args: Vec<String>,
    /// Stack name if the operation was stack-scoped.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stack_name: Option<String>,
    /// Ref snapshot captured before the mutation.
    pub refs_before: Vec<RefSnapshot>,
    /// Ref snapshot captured after the mutation (empty until `finalize`).
    #[serde(default)]
    pub refs_after: Vec<RefSnapshot>,
    /// Remote side effects captured by the command (empty until `finalize`).
    #[serde(default)]
    pub remote_effects: Vec<RemoteEffect>,
    /// True iff any remote-visible mutation happened. When true, `gg undo`
    /// refuses with a provider-specific hint.
    #[serde(default)]
    pub touched_remote: bool,
    /// For `OperationKind::Undo` records: the id of the operation this undo
    /// reversed (so `--list` can show "undo of op_…").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub undoes: Option<String>,
    /// Open-ended, schema-free per-command annotation. Reserved for future
    /// use (e.g. partial-rebase state).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_plan: Option<serde_json::Value>,
    /// Exact deletion-intent changes made by an Undo operation. This is a
    /// narrow config delta, not a snapshot of unrelated repository settings.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub remote_branch_deletion_changes: Vec<RemoteBranchDeletionChange>,
    /// The invocation's segments, oldest first. Empty for single-segment
    /// commands and for records written before schema 3, which read as one
    /// implicit segment. The top-level fields above are the aggregate.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub checkpoints: Vec<Checkpoint>,
}

#[derive(Debug, Serialize, Deserialize)]
struct InterruptedRebaseMarker {
    operation_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    rebase_state: Option<RebaseStateMarker>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct RebaseStateMarker {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    head_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    orig_head: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    onto: Option<String>,
}

impl OperationRecord {
    /// True iff `gg undo` can locally reverse this record. Land records never
    /// are: even their local segments belong to a remote-coupled command. An
    /// invocation any of whose checkpoints touched the remote never is either.
    pub fn is_undoable_locally(&self) -> bool {
        matches!(self.status, OperationStatus::Committed)
            && !self.touched_remote_anywhere()
            && self.kind != OperationKind::Land
            && self.schema_version <= SCHEMA_VERSION
    }

    /// True iff any part of the invocation touched the remote.
    pub fn touched_remote_anywhere(&self) -> bool {
        self.touched_remote || self.checkpoints.iter().any(|c| c.touched_remote)
    }

    /// True iff this committed local record provably changed nothing, so
    /// plain `gg undo` skips it in favour of an earlier record.
    fn is_proven_noop(&self) -> bool {
        self.status == OperationStatus::Committed
            && !self.touched_remote_anywhere()
            && self.refs_after == self.refs_before
            && self.remote_effects.is_empty()
            && self.remote_branch_deletion_changes.is_empty()
    }

    /// The lowest schema this record's content needs: [`SCHEMA_VERSION`] for
    /// checkpoints or a remote-effect variant added in v0.10.11, else
    /// [`BASE_SCHEMA_VERSION`]. A record never moves below the version it has.
    pub fn required_schema_version(&self) -> u32 {
        let newer_effect = |effect: &RemoteEffect| {
            matches!(
                effect,
                RemoteEffect::PrSquashUpdated { .. } | RemoteEffect::PrBaseUpdated { .. }
            )
        };
        let needs_current =
            !self.checkpoints.is_empty() || self.remote_effects.iter().any(newer_effect);
        let needed = if needs_current {
            SCHEMA_VERSION
        } else {
            BASE_SCHEMA_VERSION
        };
        self.schema_version.max(needed)
    }

    /// The segment a recovery marker cites: the newest checkpoint whose args
    /// contain every `identity` arg. A record without checkpoints (every
    /// record v0.10.11 and earlier wrote) is its own single segment. `None`
    /// when no checkpoint carries the identity: recovery then settles nothing
    /// rather than guess.
    pub fn cited_segment_index(&self, identity: &[String]) -> Option<usize> {
        if self.checkpoints.is_empty() {
            return Some(0);
        }
        self.checkpoints
            .iter()
            .rposition(|c| identity.iter().all(|arg| c.args.contains(arg)))
    }

    /// This single-segment record as its first checkpoint.
    fn as_checkpoint(&self) -> Checkpoint {
        Checkpoint {
            label: segment_label(self.kind, &self.args),
            args: self.args.clone(),
            refs_before: self.refs_before.clone(),
            refs_after: self.refs_after.clone(),
            remote_effects: self.remote_effects.clone(),
            touched_remote: self.touched_remote,
            created_at_ms: self.created_at_ms,
        }
    }

    /// Turn a single-segment record into an invocation record with one
    /// checkpoint; its top-level args keep only the raw CLI args.
    fn convert_to_checkpoints(&mut self) {
        if self.checkpoints.is_empty() {
            self.checkpoints.push(self.as_checkpoint());
            self.args.retain(|arg| !is_segment_identity(arg));
        }
    }

    /// Number of segments: the checkpoints, or 1 for a record without any.
    pub fn segment_count(&self) -> usize {
        self.checkpoints.len().max(1)
    }

    /// Segment `index` as a standalone record with the shape a per-segment
    /// record had before schema 3: its own args, refs, effects and remote
    /// flag. Earlier segments are `Committed`; the last carries the record's
    /// status. A record without checkpoints is its own single segment.
    pub fn segment_at(&self, index: usize) -> OperationRecord {
        let Some(checkpoint) = self.checkpoints.get(index) else {
            return self.clone();
        };
        let last = index + 1 == self.checkpoints.len();
        OperationRecord {
            status: if last {
                self.status
            } else {
                OperationStatus::Committed
            },
            args: checkpoint.args.clone(),
            refs_before: checkpoint.refs_before.clone(),
            refs_after: checkpoint.refs_after.clone(),
            remote_effects: checkpoint.remote_effects.clone(),
            touched_remote: checkpoint.touched_remote,
            checkpoints: Vec::new(),
            ..self.clone()
        }
    }

    /// Write a segment view from [`Self::segment_at`] back and refresh the
    /// aggregate. Settling the last segment settles the record's status.
    pub fn store_segment(&mut self, index: usize, segment: &OperationRecord) {
        let last = index + 1 >= self.checkpoints.len();
        let Some(checkpoint) = self.checkpoints.get_mut(index) else {
            let checkpoints = std::mem::take(&mut self.checkpoints);
            *self = OperationRecord {
                checkpoints,
                ..segment.clone()
            };
            self.schema_version = self.required_schema_version();
            return;
        };
        checkpoint.refs_after = segment.refs_after.clone();
        checkpoint.remote_effects = segment.remote_effects.clone();
        checkpoint.touched_remote = segment.touched_remote;
        if last {
            self.status = segment.status;
        }
        self.fold_checkpoints();
    }

    /// Index of the newest segment whose args satisfy `pick`, else the last.
    pub fn segment_index(&self, pick: impl Fn(&[String]) -> bool) -> usize {
        self.checkpoints
            .iter()
            .rposition(|c| pick(&c.args))
            .unwrap_or_else(|| self.segment_count() - 1)
    }

    /// Recompute the top-level aggregate from the checkpoints: every effect,
    /// whether any segment touched the remote, and the refs after the last
    /// segment. The aggregate only ever unions segment state.
    fn fold_checkpoints(&mut self) {
        let Some(last) = self.checkpoints.last() else {
            return;
        };
        self.refs_after = last.refs_after.clone();
        self.touched_remote = self.checkpoints.iter().any(|c| c.touched_remote);
        self.remote_effects = self
            .checkpoints
            .iter()
            .flat_map(|c| c.remote_effects.iter().cloned())
            .collect();
        self.schema_version = self.required_schema_version();
    }

    /// Apply `update` to the open segment as a standalone record, then fold.
    fn update_open_segment(&mut self, update: impl FnOnce(&mut OperationRecord)) {
        let index = self.segment_count() - 1;
        let mut segment = self.segment_at(index);
        update(&mut segment);
        self.store_segment(index, &segment);
    }
}

/// The record plain `gg undo` targets: the newest locally undoable record that
/// provably changed something. Records are newest first.
pub fn plain_undo_target(records: &[OperationRecord]) -> Option<&OperationRecord> {
    records
        .iter()
        .find(|r| r.is_undoable_locally() && !r.is_proven_noop())
}

// ---------------------------------------------------------------------------
// Invocation scope
// ---------------------------------------------------------------------------

thread_local! {
    static INVOCATION: RefCell<Option<Invocation>> = const { RefCell::new(None) };
}

struct Invocation {
    depth: usize,
    record_id: Option<String>,
}

/// While alive, segments opened on this thread join one operation record.
/// Nested scopes share the outermost one. Dropping the outermost ends it.
#[must_use = "the invocation ends when the scope is dropped"]
pub struct InvocationScope {
    _not_send: std::marker::PhantomData<*const ()>,
}

/// Enter a command invocation; see [`InvocationScope`].
pub fn begin_invocation() -> InvocationScope {
    INVOCATION.with(|slot| {
        let mut slot = slot.borrow_mut();
        match slot.as_mut() {
            Some(invocation) => invocation.depth += 1,
            None => {
                *slot = Some(Invocation {
                    depth: 1,
                    record_id: None,
                })
            }
        }
    });
    InvocationScope {
        _not_send: std::marker::PhantomData,
    }
}

impl Drop for InvocationScope {
    fn drop(&mut self) {
        INVOCATION.with(|slot| {
            let mut slot = slot.borrow_mut();
            if let Some(invocation) = slot.as_mut() {
                invocation.depth -= 1;
                if invocation.depth == 0 {
                    *slot = None;
                }
            }
        });
    }
}

/// `None` outside an invocation; `Some(None)` before its first record.
fn invocation_record() -> Option<Option<String>> {
    INVOCATION.with(|slot| slot.borrow().as_ref().map(|i| i.record_id.clone()))
}

fn set_invocation_record(id: &str) {
    INVOCATION.with(|slot| {
        if let Some(invocation) = slot.borrow_mut().as_mut() {
            invocation.record_id = Some(id.to_string());
        }
    });
}

/// Args that identify one segment (step) of an invocation, so a recovery
/// marker can find the checkpoint it was armed in. They stay on the
/// checkpoint, never on the invocation record's raw args.
pub(crate) fn is_segment_identity(arg: &str) -> bool {
    ["land:", "gitlab:", "sync:", "deletion:"]
        .iter()
        .any(|prefix| arg.starts_with(prefix))
}

/// Checkpoint label for a segment: its `land:<action>` identity, else the kind.
fn segment_label(kind: OperationKind, args: &[String]) -> String {
    args.iter()
        .find(|arg| (arg.starts_with("land:") || arg.starts_with("gitlab:")) && !arg.contains('='))
        .cloned()
        .unwrap_or_else(|| format!("{kind:?}").to_lowercase())
}

/// Open a segment for a recorded command. Inside an [`InvocationScope`] whose
/// record is closed between segments, the segment becomes a new checkpoint of
/// that record; otherwise a new record is written. Called by
/// [`crate::git::begin_recorded_op`] after the sweep and the ref snapshot.
pub(crate) fn open_segment(
    store: OperationStore,
    kind: OperationKind,
    args: Vec<String>,
    stack_name: Option<String>,
    refs_before: Vec<RefSnapshot>,
) -> Result<OperationGuard> {
    let joined = invocation_record();
    if let Some(Some(id)) = &joined {
        // Join only a closed record of the same kind that this binary can
        // write; anything else (a segment left open by an error path, a record
        // pruned while Land waited) gets its own record.
        if let Ok(mut record) = store.load(id) {
            if record.status == OperationStatus::Committed
                && record.kind == kind
                && record.schema_version <= SCHEMA_VERSION
            {
                record.convert_to_checkpoints();
                record.checkpoints.push(Checkpoint {
                    label: segment_label(kind, &args),
                    args,
                    refs_before,
                    refs_after: Vec::new(),
                    remote_effects: Vec::new(),
                    touched_remote: false,
                    created_at_ms: now_ms(),
                });
                record.status = OperationStatus::Pending;
                record.fold_checkpoints();
                store.save(&record)?;
                return Ok(OperationGuard {
                    record,
                    store,
                    finalized: false,
                });
            }
        }
    }
    // The first segment is written as a plain single-segment record, the
    // shape older binaries read; it becomes checkpoint 0 when a second joins.
    let record = OperationRecord {
        id: new_id(),
        schema_version: BASE_SCHEMA_VERSION,
        kind,
        status: OperationStatus::Pending,
        created_at_ms: now_ms(),
        args,
        stack_name,
        refs_before,
        refs_after: vec![],
        remote_effects: vec![],
        touched_remote: false,
        undoes: None,
        pending_plan: None,
        remote_branch_deletion_changes: vec![],
        checkpoints: vec![],
    };
    store.save(&record)?;
    if joined.is_some() {
        set_invocation_record(&record.id);
    }
    Ok(OperationGuard {
        record,
        store,
        finalized: false,
    })
}

// ---------------------------------------------------------------------------
// ID + timestamp helpers
// ---------------------------------------------------------------------------

/// Epoch milliseconds from the wall clock. Test-visible via a public helper
/// so fixtures and the sweep use the same source of truth.
pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Generate `op_{13-digit-ms}_{32-char-uuidv4-no-dashes}`. The zero-padded
/// timestamp prefix keeps lexical sort == chronological sort.
pub fn new_id() -> String {
    let ms = now_ms();
    let uuid = uuid::Uuid::new_v4().simple().to_string();
    format!("op_{ms:013}_{uuid}")
}

/// True iff `id` matches the `op_<digits>_<alphanumeric>` format produced
/// by [`new_id`]. Used by [`OperationStore::path_for`] to reject ids that
/// could traverse out of the operations directory (`../`, absolute paths,
/// `\0`, path separators, etc.). Intentionally permissive on length so
/// ids from older schema versions still parse — the structure check is
/// what matters.
pub fn is_valid_operation_id(id: &str) -> bool {
    // Expected shape: "op_" + >=1 ASCII digits + "_" + >=1 ASCII alphanumerics.
    let Some(rest) = id.strip_prefix("op_") else {
        return false;
    };
    let Some(underscore) = rest.find('_') else {
        return false;
    };
    let (ts, rand) = rest.split_at(underscore);
    let rand = &rand[1..]; // drop the separator
    if ts.is_empty() || rand.is_empty() {
        return false;
    }
    ts.bytes().all(|b| b.is_ascii_digit()) && rand.bytes().all(|b| b.is_ascii_alphanumeric())
}

// ---------------------------------------------------------------------------
// OperationStore (atomic save/load/list/prune)
// ---------------------------------------------------------------------------

/// On-disk store for operation records. One JSON file per record under
/// `<gg_dir>/operations/<id>.json`. Writes atomically replace the destination
/// under normal same-filesystem rename semantics.
#[derive(Debug, Clone)]
pub struct OperationStore {
    common_dir: Option<PathBuf>,
    operations_dir: PathBuf,
}

impl OperationStore {
    /// `gg_dir` is `<repo.commondir()>/gg` (see design §2.1). Resolve it
    /// via `crate::git::gg_dir(repo)` — this type does not look at repos.
    pub fn new(gg_dir: &Path) -> Self {
        Self {
            common_dir: gg_dir.parent().map(Path::to_path_buf),
            operations_dir: gg_dir.join("operations"),
        }
    }

    /// Resolve the on-disk path for a record id. Rejects ids that do not
    /// match the `op_<13-digit-ms>_<hex-or-alphanumeric>` format generated
    /// by [`new_id`], which defends against a confused-deputy path-traversal
    /// gadget via `gg undo <id>` / MCP `stack_undo` (a caller passing e.g.
    /// `../../etc/passwd` would otherwise escape the operations dir).
    fn path_for(&self, id: &str) -> Result<PathBuf> {
        if !is_valid_operation_id(id) {
            return Err(GgError::OperationRecordNotFound(id.to_string()));
        }
        Ok(self.operations_dir.join(format!("{id}.json")))
    }

    /// Persist a record by syncing a same-directory temporary file, atomically
    /// replacing the destination, and syncing the operations directory on Unix.
    /// A first creation of `gg/` or `operations/` also syncs the directory that
    /// owns the new entry. Afterwards, prunes oldest unprotected ordinary
    /// history beyond `OPERATION_LOG_CAP`; records carrying recovery evidence
    /// remain.
    ///
    /// If the record was already replaced but the directory sync failed, this
    /// returns [`GgError::DurabilityCheckpoint`]: the new record is visible on
    /// disk but may not survive a crash.
    ///
    /// Refuses with [`GgError::NewerSchema`] to replace a record a newer gg
    /// wrote, or to write one carrying a newer schema version.
    pub fn save(&self, record: &OperationRecord) -> Result<()> {
        let outcome = self.save_with_outcome(record, &mut crate::durable::sync_dir)?;
        record_outcome_to_result(record, outcome)
    }

    pub(crate) fn save_with_outcome(
        &self,
        record: &OperationRecord,
        sync: &mut dyn FnMut(&Path) -> std::io::Result<()>,
    ) -> Result<ReplaceOutcome> {
        let path = self.path_for(&record.id)?;
        let found = crate::durable::on_disk_schema_version(&path)?
            .unwrap_or(0)
            .max(record.schema_version);
        let normalized;
        let record = if record.required_schema_version() == record.schema_version {
            record
        } else {
            normalized = OperationRecord {
                schema_version: record.required_schema_version(),
                ..record.clone()
            };
            &normalized
        };
        if found > SCHEMA_VERSION {
            return Err(GgError::NewerSchema {
                file: path.display().to_string(),
                found,
                supported: SCHEMA_VERSION,
            });
        }
        crate::durable::create_dir_all_durable(&self.operations_dir, sync)?;
        let tmp = path.with_extension("json.tmp");
        let json = serde_json::to_vec_pretty(record)?;
        let outcome = crate::durable::replace_file_durable(&path, &tmp, &json, sync)?;
        if matches!(outcome, ReplaceOutcome::Durable) {
            self.prune_to_cap();
        }
        Ok(outcome)
    }

    /// Load a record by id. Returns `OperationRecordNotFound` if absent or
    /// if the id fails [`is_valid_operation_id`].
    pub fn load(&self, id: &str) -> Result<OperationRecord> {
        let path = self.path_for(id)?;
        let bytes = fs::read(&path).map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => GgError::OperationRecordNotFound(id.to_string()),
            _ => GgError::Io(e),
        })?;
        let rec = serde_json::from_slice(&bytes)?;
        Ok(rec)
    }

    /// Load the segment of record `id` a recovery marker or read-back cites:
    /// the newest checkpoint whose args satisfy `pick`, else the last one,
    /// shaped as the per-segment record it was before schema 3. A record
    /// without checkpoints is returned whole.
    pub fn load_segment(
        &self,
        id: &str,
        pick: impl Fn(&[String]) -> bool,
    ) -> Result<OperationRecord> {
        let record = self.load(id)?;
        Ok(record.segment_at(record.segment_index(pick)))
    }

    /// Newest-first ids (lexical sort == chronological because of the
    /// zero-padded timestamp prefix). Cheap: no JSON parse.
    ///
    /// Filenames that don't parse as a valid operation id are skipped so
    /// stray files in the operations directory can't leak into `--list`.
    pub fn list_ids(&self, limit: usize) -> Result<Vec<String>> {
        if !self.operations_dir.exists() {
            return Ok(vec![]);
        }
        let mut ids: Vec<String> = fs::read_dir(&self.operations_dir)?
            .filter_map(|e| e.ok())
            .filter_map(|e| e.file_name().into_string().ok())
            .filter(|name| name.ends_with(".json") && !name.ends_with(".json.tmp"))
            .map(|name| name.trim_end_matches(".json").to_string())
            .filter(|id| is_valid_operation_id(id))
            .collect();
        ids.sort_by(|a, b| b.cmp(a));
        ids.truncate(limit);
        Ok(ids)
    }

    /// Newest-first records, up to `limit`. Records that fail to parse are
    /// skipped (a poisoned record must not block the rest of the log).
    pub fn list(&self, limit: usize) -> Result<Vec<OperationRecord>> {
        let mut records: Vec<OperationRecord> = self
            .list_ids(usize::MAX)?
            .into_iter()
            .filter_map(|id| self.load(&id).ok())
            .collect();
        records.sort_by_key(|r| std::cmp::Reverse(r.created_at_ms));
        records.truncate(limit);
        Ok(records)
    }

    /// Prune oldest unprotected Committed/Interrupted records when counted
    /// history exceeds the cap. Pending records and review-creation origins stay
    /// protected under the existing shared budget. Records cited by a pending
    /// remote-deletion intent stay protected outside that budget until the
    /// intent clears; deletion evidence alone no longer protects a record.
    /// Errors are swallowed to avoid cascading a save failure into the caller.
    fn prune_to_cap(&self) {
        // Cheap bound first: parsing every record on every save is what made
        // a large log slow.
        if self
            .list_ids(usize::MAX)
            .map_or(true, |ids| ids.len() <= OPERATION_LOG_CAP)
        {
            return;
        }
        let Ok(mut records) = self.headers() else {
            return;
        };
        let Some(common_dir) = &self.common_dir else {
            return;
        };
        let Ok(config) = Config::load(common_dir) else {
            return;
        };
        // Review creation intents only: a follow-up's record is not protected.
        let review_origin_ids: HashSet<&str> = config
            .pending_remote_changes
            .iter()
            .filter(|change| change.kind == crate::journal::ChangeKind::ReviewCreation)
            .map(|change| change.source_operation_id.as_str())
            .collect();
        let land_recovery_ids: HashSet<&str> = config
            .stacks
            .values()
            .flat_map(|stack| {
                stack.land_maintenance.values().flat_map(|progress| {
                    progress
                        .local_rebases
                        .values()
                        .map(|phase| phase.operation_id.as_str())
                })
            })
            .chain(
                config
                    .pending_remote_changes
                    .iter()
                    .filter(|change| {
                        matches!(
                            change.kind,
                            crate::journal::ChangeKind::LandMaintenance
                                | crate::journal::ChangeKind::DirectMerge
                                | crate::journal::ChangeKind::GitLabLanding
                                | crate::journal::ChangeKind::GitLabTrainQueue
                        )
                    })
                    .map(|change| change.source_operation_id.as_str()),
            )
            .collect();
        let deletions = config.remote_deletions();
        let deletion_origin_ids: HashSet<&str> = deletions
            .iter()
            .map(|intent| intent.source_operation_id.as_str())
            .collect();
        let is_outside_budget =
            |record: &RecordHeader| deletion_origin_ids.contains(record.id.as_str());
        let is_protected = |record: &RecordHeader| {
            record.status == OperationStatus::Pending
                || review_origin_ids.contains(record.id.as_str())
                || land_recovery_ids.contains(record.id.as_str())
                || is_outside_budget(record)
        };
        let counted_record_count = records
            .iter()
            .filter(|record| !is_outside_budget(record))
            .count();
        if counted_record_count <= OPERATION_LOG_CAP {
            return;
        }
        // Sort oldest-first for pruning.
        records.sort_by_key(|r| r.created_at_ms);
        let excess = counted_record_count - OPERATION_LOG_CAP;
        let mut pruned = 0;
        for rec in records {
            if pruned >= excess {
                break;
            }
            if is_protected(&rec) {
                continue;
            }
            if let Ok(path) = self.path_for(&rec.id) {
                let _ = fs::remove_file(path);
            }
            pruned += 1;
        }
    }

    /// Promote Pending records older than [`PENDING_STALENESS_MS`] to
    /// `Interrupted`. Swallows all errors: a poisoned record must not block
    /// mutations.
    pub fn sweep_pending(&self, now_ms_value: u64) {
        let Ok(headers) = self.headers() else {
            return;
        };
        for header in headers {
            // A long invocation's record is old, but its open checkpoint may
            // have just started: staleness is measured from that checkpoint.
            let opened_at = header
                .checkpoints
                .last()
                .map_or(header.created_at_ms, |open| open.created_at_ms);
            if header.status != OperationStatus::Pending
                || opened_at.saturating_add(PENDING_STALENESS_MS) >= now_ms_value
            {
                continue;
            }
            let Ok(mut rec) = self.load(&header.id) else {
                continue;
            };
            rec.status = OperationStatus::Interrupted;
            let _ = self.save(&rec);
        }
    }

    /// The id, status and age of every parseable record, without parsing
    /// snapshots or effects: the sweep and prune only need these.
    fn headers(&self) -> Result<Vec<RecordHeader>> {
        Ok(self
            .list_ids(usize::MAX)?
            .into_iter()
            .filter_map(|id| {
                let bytes = fs::read(self.path_for(&id).ok()?).ok()?;
                serde_json::from_slice::<RecordHeader>(&bytes)
                    .ok()
                    .filter(|header| header.id == id)
            })
            .collect())
    }
}

/// The fields of an [`OperationRecord`] the sweep and prune read.
#[derive(Deserialize)]
struct RecordHeader {
    id: String,
    status: OperationStatus,
    created_at_ms: u64,
    #[serde(default)]
    checkpoints: Vec<CheckpointStamp>,
}

#[derive(Deserialize)]
struct CheckpointStamp {
    created_at_ms: u64,
}

fn record_outcome_to_result(record: &OperationRecord, outcome: ReplaceOutcome) -> Result<()> {
    match outcome {
        ReplaceOutcome::Durable => Ok(()),
        ReplaceOutcome::ReplacedButDirectorySyncFailed(error) => {
            Err(GgError::DurabilityCheckpoint(format!(
                "operation record {} was replaced, but its directory could not be synced: {error}",
                record.id
            )))
        }
    }
}

// ---------------------------------------------------------------------------
// Cross-invocation finalization for interrupted rebases
// ---------------------------------------------------------------------------

fn interrupted_rebase_marker_path(repo: &Repository) -> PathBuf {
    repo.path().join("gg").join(INTERRUPTED_REBASE_MARKER)
}

fn current_rebase_state(repo: &Repository) -> Option<RebaseStateMarker> {
    let git_dir = repo.path();
    let rebase_dir = if git_dir.join("rebase-merge").exists() {
        git_dir.join("rebase-merge")
    } else if git_dir.join("rebase-apply").exists() {
        git_dir.join("rebase-apply")
    } else {
        return None;
    };

    Some(RebaseStateMarker {
        head_name: read_trimmed_file(&rebase_dir.join("head-name")),
        orig_head: read_trimmed_file(&rebase_dir.join("orig-head")),
        onto: read_trimmed_file(&rebase_dir.join("onto")),
    })
}

fn read_trimmed_file(path: &Path) -> Option<String> {
    let value = fs::read_to_string(path).ok()?;
    let value = value.trim();
    if value.is_empty() {
        None
    } else {
        Some(value.to_string())
    }
}

/// Remember which operation owns the current Git rebase state.
///
/// Commands call this when a recorded operation stops on a rebase conflict.
/// A later `gg continue` invocation uses the marker to finalize the original
/// operation record after `git rebase --continue` completes.
pub fn remember_interrupted_rebase_operation(repo: &Repository, operation_id: &str) -> Result<()> {
    if !is_valid_operation_id(operation_id) {
        return Err(GgError::OperationRecordNotFound(operation_id.to_string()));
    }

    remember_interrupted_rebase_operation_with_sync(
        repo,
        operation_id,
        &mut crate::durable::sync_dir,
    )
}

fn remember_interrupted_rebase_operation_with_sync(
    repo: &Repository,
    operation_id: &str,
    sync: &mut dyn FnMut(&Path) -> std::io::Result<()>,
) -> Result<()> {
    let path = interrupted_rebase_marker_path(repo);
    if let Some(parent) = path.parent() {
        crate::durable::create_dir_all_durable(parent, sync)?;
    }
    let tmp = path.with_extension("json.tmp");
    let marker = InterruptedRebaseMarker {
        operation_id: operation_id.to_string(),
        rebase_state: current_rebase_state(repo),
    };
    let json = serde_json::to_vec_pretty(&marker)?;
    match crate::durable::replace_file_durable(&path, &tmp, &json, sync)? {
        ReplaceOutcome::Durable => Ok(()),
        ReplaceOutcome::ReplacedButDirectorySyncFailed(error) => {
            Err(GgError::DurabilityCheckpoint(format!(
                "interrupted-rebase marker was written, but its directory could not be synced: {error}"
            )))
        }
    }
}

/// Operation kinds that record an interrupted-rebase marker when they stop on
/// a rebase conflict. A marker citing any other kind is conflicting evidence.
fn kind_records_interrupted_rebase(kind: OperationKind) -> bool {
    matches!(
        kind,
        OperationKind::Drop
            | OperationKind::Squash
            | OperationKind::Split
            | OperationKind::Rebase
            | OperationKind::Reorder
            | OperationKind::Nav
            | OperationKind::Sync
            | OperationKind::Restack
            | OperationKind::Run
    )
}

/// True when this worktree has an interrupted-rebase marker but no rebase in
/// progress (neither `rebase-merge` nor `rebase-apply` in its git dir): the
/// rebase it was written for has ended, typically by a plain
/// `git rebase --abort`.
pub fn interrupted_rebase_marker_is_stale(repo: &Repository) -> bool {
    interrupted_rebase_marker_path(repo).exists() && current_rebase_state(repo).is_none()
}

/// Clear this worktree's interrupted-rebase marker when it is stale, saying so
/// on stderr. Returns whether a marker was cleared.
///
/// Nothing can continue or finalize a rebase that is no longer in progress,
/// so the marker carries no recovery evidence. This restores the v0.10.10
/// behaviour, where a plain `git rebase --abort` left gg usable.
pub fn clear_stale_interrupted_rebase_marker(repo: &Repository) -> Result<bool> {
    if !interrupted_rebase_marker_is_stale(repo) {
        return Ok(false);
    }
    let path = interrupted_rebase_marker_path(repo);
    let operation = fs::read(&path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
        .and_then(|marker| marker["operation_id"].as_str().map(str::to_owned));
    clear_interrupted_rebase_operation(repo)?;
    // A paused mid-stack integration (`gg restack`) is written together with
    // this marker and is only meaningful while that rebase is in progress. A
    // later `gg continue` of an unrelated rebase must not finish it.
    crate::stack::clear_pending_integration(repo.path())?;
    let owner = operation
        .map(|id| format!(" for operation {id}"))
        .unwrap_or_default();
    eprintln!(
        "{} Cleared a stale interrupted-rebase marker{owner}: no rebase is in progress in this worktree.",
        console::style("Note:").yellow().bold()
    );
    Ok(true)
}

/// Load the operation record associated with the current interrupted rebase.
///
/// Returns `Ok(None)` when no marker exists, or when the marker is stale (no
/// rebase is in progress in this worktree): a stale marker is cleared and
/// reported on stderr. While a rebase *is* in progress, every inconsistency —
/// malformed marker, missing or mismatched rebase state, missing record,
/// internal-ID mismatch, unsupported schema, finished lifecycle, or a command
/// kind that never records a marker — is fatal recovery evidence: this returns
/// [`GgError::InterruptedRebaseEvidence`] and leaves the marker byte-for-byte
/// intact so no caller continues the rebase or finalizes an unrelated record.
pub fn interrupted_rebase_operation(repo: &Repository) -> Result<Option<OperationRecord>> {
    if clear_stale_interrupted_rebase_marker(repo)? {
        return Ok(None);
    }
    inspect_interrupted_rebase_operation(repo)
}

/// [`interrupted_rebase_operation`] without clearing a stale marker. A stale
/// marker is reported as inconsistent evidence.
pub fn inspect_interrupted_rebase_operation(repo: &Repository) -> Result<Option<OperationRecord>> {
    let path = interrupted_rebase_marker_path(repo);
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(GgError::Io(error)),
    };
    let fail = |reason: String| GgError::InterruptedRebaseEvidence {
        reason,
        marker: path.display().to_string(),
    };

    let marker: InterruptedRebaseMarker = serde_json::from_slice(&bytes)
        .map_err(|error| fail(format!("marker is not valid JSON ({error})")))?;
    if !is_valid_operation_id(&marker.operation_id) {
        return Err(fail(format!(
            "marker cites an invalid operation id {:?}",
            marker.operation_id
        )));
    }
    let Some(expected) = &marker.rebase_state else {
        return Err(fail(format!(
            "marker for operation {} does not record the rebase state it owns",
            marker.operation_id
        )));
    };
    match current_rebase_state(repo) {
        Some(current) if &current == expected => {}
        Some(_) => {
            return Err(fail(format!(
                "the rebase in progress does not match the one operation {} stopped on",
                marker.operation_id
            )))
        }
        None => {
            return Err(fail(format!(
                "no rebase is in progress, but operation {} was never finalized",
                marker.operation_id
            )))
        }
    }

    let store = OperationStore::new(&crate::git::gg_dir(repo));
    let record = store.load(&marker.operation_id).map_err(|error| {
        fail(format!(
            "cited operation {} cannot be loaded ({error})",
            marker.operation_id
        ))
    })?;
    if record.id != marker.operation_id {
        return Err(fail(format!(
            "record file for operation {} contains a different operation id {}",
            marker.operation_id, record.id
        )));
    }
    if record.schema_version > SCHEMA_VERSION {
        return Err(fail(format!(
            "operation {} uses unsupported schema version {} (this gg supports {})",
            record.id, record.schema_version, SCHEMA_VERSION
        )));
    }
    if !matches!(
        record.status,
        OperationStatus::Pending | OperationStatus::Interrupted
    ) {
        return Err(fail(format!(
            "operation {} is already {:?}, so it cannot own a paused rebase",
            record.id, record.status
        )));
    }
    if !kind_records_interrupted_rebase(record.kind) {
        return Err(fail(format!(
            "operation {} is a {:?} operation, which never pauses on a rebase",
            record.id, record.kind
        )));
    }

    Ok(Some(record))
}

/// Remove the interrupted-rebase marker and sync its directory.
///
/// If the marker was already removed but the directory sync failed, this
/// returns [`GgError::DurabilityCheckpoint`]: the marker is gone from disk but
/// the removal may not survive a crash.
pub fn clear_interrupted_rebase_operation(repo: &Repository) -> Result<()> {
    clear_interrupted_rebase_operation_with_sync(repo, &mut crate::durable::sync_dir)
}

fn clear_interrupted_rebase_operation_with_sync(
    repo: &Repository,
    sync: &mut dyn FnMut(&Path) -> std::io::Result<()>,
) -> Result<()> {
    match crate::durable::remove_file_durable(&interrupted_rebase_marker_path(repo), sync)? {
        ReplaceOutcome::Durable => Ok(()),
        ReplaceOutcome::ReplacedButDirectorySyncFailed(error) => {
            Err(GgError::DurabilityCheckpoint(format!(
                "interrupted-rebase marker was removed, but its directory could not be synced: {error}"
            )))
        }
    }
}

/// Finalize an existing Pending/Interrupted operation record by id.
///
/// This is used by `gg continue`: the operation guard that wrote the record
/// belonged to the earlier invocation that hit the conflict, so the success
/// path must reopen and commit that record directly.
pub fn finalize_operation_by_id(
    repo: &Repository,
    config: &Config,
    operation_id: &str,
    scope: SnapshotScope<'_>,
    remote_effects: Vec<RemoteEffect>,
    touched_remote: bool,
) -> Result<OperationRecord> {
    let store = OperationStore::new(&crate::git::gg_dir(repo));
    let mut record = store.load(operation_id)?;

    match record.status {
        OperationStatus::Pending | OperationStatus::Interrupted => {}
        OperationStatus::Committed => return Ok(record),
    }

    // Only the open (last) segment is finalized; earlier checkpoints keep
    // their remote state in the aggregate.
    let refs_after = snapshot_refs(repo, config, scope)?;
    record.update_open_segment(|segment| {
        segment.status = OperationStatus::Committed;
        segment.refs_after = refs_after;
        segment.remote_effects = remote_effects;
        segment.touched_remote = touched_remote;
    });
    store.save(&record)?;
    Ok(record)
}

/// Commit a proven no-op without observing refs that may have changed later.
pub(crate) fn finalize_proven_noop_by_id(repo: &Repository, operation_id: &str) -> Result<()> {
    let store = OperationStore::new(&crate::git::gg_dir(repo));
    let mut record = store.load(operation_id)?;
    record.update_open_segment(|segment| {
        segment.status = OperationStatus::Committed;
        segment.refs_after = segment.refs_before.clone();
        segment.remote_effects.clear();
        segment.touched_remote = false;
    });
    store.save(&record)
}

/// Attach one remote effect confirmed by authoritative provider or ref state
/// to the operation that requested it, at most once, and commit the record.
pub fn reconcile_remote_effect_by_id(
    repo: &Repository,
    operation_id: &str,
    effect: RemoteEffect,
) -> Result<OperationRecord> {
    let store = OperationStore::new(&crate::git::gg_dir(repo));
    let mut record = store.load(operation_id)?;
    if record.id != operation_id {
        return Err(GgError::Other(format!(
            "Operation record {operation_id} contains a different operation id"
        )));
    }
    if !record.remote_effects.contains(&effect) {
        record.update_open_segment(|segment| segment.remote_effects.push(effect));
    }
    record.update_open_segment(|segment| {
        segment.touched_remote = true;
        if matches!(
            segment.status,
            OperationStatus::Pending | OperationStatus::Interrupted
        ) {
            segment.status = OperationStatus::Committed;
        }
    });
    store.save(&record)?;
    Ok(record)
}

// ---------------------------------------------------------------------------
// snapshot_refs + SnapshotScope
// ---------------------------------------------------------------------------

/// Which refs to snapshot. `ActiveStack` is the cheap common case;
/// `AllUserBranches` is for cross-stack commands (`clean`, `reconcile`,
/// `run` amending multiple stacks).
pub enum SnapshotScope<'a> {
    ActiveStack(&'a Stack),
    AllUserBranches,
}

/// Capture a ref snapshot per the given scope.
///
/// Always appends a `HEAD` snapshot (symbolic if HEAD points at a branch).
///
/// D2 (conservative filtering): only local heads prefixed by the configured
/// `branch_username`; trunk names (`main` / `master` / `trunk`) are always
/// excluded even if they collide with the prefix filter.
pub fn snapshot_refs(
    repo: &Repository,
    config: &Config,
    scope: SnapshotScope<'_>,
) -> Result<Vec<RefSnapshot>> {
    let username = config.defaults.branch_username.as_deref();

    let mut snapshots: Vec<RefSnapshot> = Vec::new();
    match (scope, username) {
        (SnapshotScope::ActiveStack(stack), _) => {
            // Stack branch itself
            let stack_branch = stack.branch_name();
            let fq = format!("refs/heads/{stack_branch}");
            if let Some(snap) = snapshot_one(repo, &fq)? {
                snapshots.push(snap);
            }
            // Entry branches (gg-owned per-commit refs)
            for entry in &stack.entries {
                if let Some(name) = stack.entry_branch_name(entry) {
                    let fq = format!("refs/heads/{name}");
                    if let Some(snap) = snapshot_one(repo, &fq)? {
                        snapshots.push(snap);
                    }
                }
            }
        }
        (SnapshotScope::AllUserBranches, Some(u)) => {
            let prefix = format!("{u}/");
            for branch in repo.branches(Some(BranchType::Local))? {
                let (branch, _) = branch?;
                let name = match branch.name()? {
                    Some(n) => n.to_string(),
                    None => continue,
                };
                if TRUNK_EXCLUSIONS.contains(&name.as_str()) {
                    continue;
                }
                if !name.starts_with(&prefix) {
                    continue;
                }
                let fq = format!("refs/heads/{name}");
                if let Some(snap) = snapshot_one(repo, &fq)? {
                    snapshots.push(snap);
                }
            }
        }
        (SnapshotScope::AllUserBranches, None) => {
            // Without a username we cannot tell which branches are gg-owned.
            // Record HEAD only; caller still gets a valid snapshot.
        }
    }

    snapshots.push(capture_head(repo)?);
    Ok(snapshots)
}

fn snapshot_one(repo: &Repository, fq_name: &str) -> Result<Option<RefSnapshot>> {
    match repo.find_reference(fq_name) {
        Ok(r) => {
            let target = r.target().map(|o| o.to_string());
            Ok(Some(RefSnapshot {
                name: fq_name.to_string(),
                target,
                is_head: false,
                head_symbolic: None,
            }))
        }
        Err(e) if e.code() == git2::ErrorCode::NotFound => Ok(None),
        Err(e) => Err(GgError::Git(e)),
    }
}

fn capture_head(repo: &Repository) -> Result<RefSnapshot> {
    match repo.head() {
        Ok(head) => {
            let symbolic = if head.is_branch() {
                Some(head.name().unwrap_or("").to_string())
            } else {
                None
            };
            let target = head.target().map(|o| o.to_string());
            Ok(RefSnapshot {
                name: "HEAD".into(),
                target,
                is_head: true,
                head_symbolic: symbolic,
            })
        }
        // Unborn HEAD / empty repo: record HEAD with no target.
        Err(e)
            if e.code() == git2::ErrorCode::UnbornBranch
                || e.code() == git2::ErrorCode::NotFound =>
        {
            Ok(RefSnapshot {
                name: "HEAD".into(),
                target: None,
                is_head: true,
                head_symbolic: None,
            })
        }
        Err(e) => Err(GgError::Git(e)),
    }
}

// ---------------------------------------------------------------------------
// OperationGuard
// ---------------------------------------------------------------------------

/// RAII-ish guard returned alongside the operation lock. On success paths
/// callers MUST invoke `finalize(...)`. Dropping without finalize is a
/// deliberate no-op — the record stays `Pending` on disk and the sweep
/// promotes it to `Interrupted` on the next lock acquisition. See design
/// §2.2 for the rationale (we cannot know mid-error if the mutation
/// partially succeeded).
#[derive(Debug)]
pub struct OperationGuard {
    pub(crate) record: OperationRecord,
    pub(crate) store: OperationStore,
    pub(crate) finalized: bool,
}

impl OperationGuard {
    pub fn id(&self) -> &str {
        &self.record.id
    }

    fn update_record(&mut self, update: impl FnOnce(&mut OperationRecord)) -> Result<()> {
        self.update_record_with_sync(update, &mut crate::durable::sync_dir)
    }

    /// Save an updated record, adopting it in memory whenever it replaced the
    /// on-disk record — including when only the post-rename directory sync
    /// failed — so memory never lags behind what is visible on disk.
    fn update_record_with_sync(
        &mut self,
        update: impl FnOnce(&mut OperationRecord),
        sync: &mut dyn FnMut(&Path) -> std::io::Result<()>,
    ) -> Result<()> {
        let mut record = self.record.clone();
        update(&mut record);
        let outcome = self.store.save_with_outcome(&record, sync)?;
        let result = record_outcome_to_result(&record, outcome);
        self.record = record;
        result
    }

    /// Persist a remote side effect to the Pending record immediately.
    ///
    /// Use this between successive remote mutations (push, PR create, PR
    /// update) inside a long-running operation so a mid-sequence failure
    /// leaves the record with an accurate trail. The guard still needs
    /// `finalize` on success; if the caller drops instead, the sweep will
    /// promote the record to `Interrupted` — with `touched_remote=true`
    /// and `remote_effects` already populated, so `gg undo` correctly
    /// refuses instead of silently rewinding local refs (see design §4.4).
    ///
    /// Errors from the save are swallowed: losing a `remote_effect` update
    /// must not take down the mutating command that just succeeded.
    pub fn record_remote_effect(&mut self, effect: RemoteEffect) {
        let _ = self.record_remote_effect_durable(effect);
    }

    /// Persist a remote side effect and report persistence failures.
    /// Failed saves leave the in-memory record unchanged so retries do not
    /// duplicate the effect.
    pub fn record_remote_effect_durable(&mut self, effect: RemoteEffect) -> Result<()> {
        self.update_record(|record| {
            record.update_open_segment(|segment| {
                segment.remote_effects.push(effect);
                segment.touched_remote = true;
            })
        })
    }

    /// Durably add a segment identity (e.g. `sync:create=<gg-id>`,
    /// `deletion:<remote>/<branch>`) to the open segment, before arming a
    /// recovery marker that cites this operation, so recovery settles exactly
    /// the checkpoint the marker was armed in.
    pub(crate) fn tag_open_segment(&mut self, identity: String) -> Result<()> {
        debug_assert!(is_segment_identity(&identity));
        let present = match self.record.checkpoints.last() {
            Some(open) => open.args.contains(&identity),
            None => self.record.args.contains(&identity),
        };
        if present {
            return Ok(());
        }
        self.update_record(|record| match record.checkpoints.last_mut() {
            Some(open) => open.args.push(identity),
            None => record.args.push(identity),
        })
    }

    /// The segment currently open in this guard, as a standalone record.
    fn open_segment(&self) -> OperationRecord {
        self.record.segment_at(self.record.segment_count() - 1)
    }

    /// Flip `touched_remote` on the Pending record without appending a
    /// specific `RemoteEffect` variant. Use for remote mutations we don't
    /// yet model (e.g. PR base updates, merge-train scheduling): the
    /// "touched remote" bit alone is enough to make `gg undo` refuse, which
    /// is the only property we rely on for correctness.
    ///
    /// Errors from the save are swallowed: a failed persistence step must
    /// not take down the mutating command that just succeeded.
    pub fn mark_touched_remote(&mut self) {
        let _ = self.mark_touched_remote_before_attempt();
    }

    /// Persist remote uncertainty before issuing a mutation whose outcome may
    /// be ambiguous. Unlike post-mutation bookkeeping, failure must stop the
    /// caller before it touches the remote.
    pub fn mark_touched_remote_before_attempt(&mut self) -> Result<()> {
        if self.open_segment().touched_remote {
            return Ok(());
        }
        self.update_record(|record| {
            record.update_open_segment(|segment| segment.touched_remote = true)
        })
    }

    /// Durably clear pre-attempt uncertainty after a conclusive authorization
    /// veto proves that no remote request was sent.
    /// Only the open segment's barrier is cleared: earlier checkpoints of the
    /// invocation keep their remote state.
    pub(crate) fn clear_touched_remote_before_attempt(&mut self) -> Result<()> {
        let segment = self.open_segment();
        if !segment.remote_effects.is_empty() {
            return Err(GgError::Other(
                "cannot clear remote uncertainty after recording a remote effect".to_string(),
            ));
        }
        if !segment.touched_remote {
            return Ok(());
        }
        self.update_record(|record| {
            record.update_open_segment(|segment| segment.touched_remote = false)
        })
    }

    /// Persist command-specific state needed to finish a conflict-resumed
    /// operation from a later `gg continue` invocation.
    pub fn set_pending_plan(&mut self, pending_plan: serde_json::Value) {
        self.record.pending_plan = Some(pending_plan);
        let _ = self.store.save(&self.record);
    }

    /// Persist the config delta before applying it so an interrupted replay
    /// records every local effect it may already have made.
    pub fn set_remote_branch_deletion_changes(
        &mut self,
        changes: Vec<RemoteBranchDeletionChange>,
    ) -> Result<()> {
        self.update_record(|record| record.remote_branch_deletion_changes = changes)
    }

    /// Mark the operation as Committed with the given post-mutation ref
    /// snapshot and remote effects. Consumes the guard.
    ///
    /// Inside an invocation this closes the open segment's checkpoint with the
    /// given segment state; the record's aggregate keeps every earlier one.
    pub fn finalize(
        mut self,
        refs_after: Vec<RefSnapshot>,
        remote_effects: Vec<RemoteEffect>,
        touched_remote: bool,
    ) -> Result<()> {
        self.record.update_open_segment(|segment| {
            segment.status = OperationStatus::Committed;
            segment.refs_after = refs_after;
            segment.remote_effects = remote_effects;
            segment.touched_remote = touched_remote;
        });
        self.store.save(&self.record)?;
        self.finalized = true;
        Ok(())
    }

    /// Finalize the open segment with the remote state already persisted in
    /// it, snapshotting all user branches.
    pub(crate) fn finalize_recorded(self, repo: &Repository, config: &Config) -> Result<()> {
        let open = self.open_segment();
        self.finalize_with_scope(
            repo,
            config,
            SnapshotScope::AllUserBranches,
            open.remote_effects,
            open.touched_remote,
        )
    }

    /// True iff the open segment neither touched the remote nor recorded an effect.
    pub(crate) fn open_segment_is_local(&self) -> bool {
        let open = self.open_segment();
        !open.touched_remote && open.remote_effects.is_empty()
    }

    /// Close the open segment (snapshotting all user branches) and open the
    /// next one under `label` in the same record, with one durable save. This
    /// replaces finishing one segment record and opening the next.
    pub fn checkpoint(&mut self, repo: &Repository, config: &Config, label: &str) -> Result<()> {
        let snapshot = snapshot_refs(repo, config, SnapshotScope::AllUserBranches)?;
        let mut record = self.record.clone();
        record.convert_to_checkpoints();
        if let Some(open) = record.checkpoints.last_mut() {
            open.refs_after = snapshot.clone();
        }
        record.checkpoints.push(Checkpoint {
            label: label.to_string(),
            args: record.args.clone(),
            refs_before: snapshot,
            refs_after: Vec::new(),
            remote_effects: Vec::new(),
            touched_remote: false,
            created_at_ms: now_ms(),
        });
        record.fold_checkpoints();
        let outcome = self
            .store
            .save_with_outcome(&record, &mut crate::durable::sync_dir)?;
        let result = record_outcome_to_result(&record, outcome);
        self.record = record;
        result
    }

    /// Variant for the undo handler, which also needs to populate `undoes`.
    /// Separate method to avoid bloating the common signature.
    pub fn finalize_as_undo(
        mut self,
        refs_after: Vec<RefSnapshot>,
        target_id: String,
    ) -> Result<()> {
        self.record.status = OperationStatus::Committed;
        self.record.refs_after = refs_after;
        self.record.undoes = Some(target_id);
        self.store.save(&self.record)?;
        self.finalized = true;
        Ok(())
    }

    /// Convenience: snapshot refs with the given scope and finalize. The
    /// common happy-path one-liner for Phase D instrumented commands.
    pub fn finalize_with_scope(
        self,
        repo: &Repository,
        config: &Config,
        scope: SnapshotScope<'_>,
        remote_effects: Vec<RemoteEffect>,
        touched_remote: bool,
    ) -> Result<()> {
        let refs_after = snapshot_refs(repo, config, scope)?;
        self.finalize(refs_after, remote_effects, touched_remote)
    }

    /// Finalize a segment. `None` records the full `AllUserBranches`
    /// observation. `Some(stack)` declares a segment that left local refs alone:
    /// unless HEAD, `<user>/<stack>` or its `--` entry refs moved, `refs_after`
    /// stays `refs_before`, so unrelated movement is not recorded.
    pub(crate) fn finalize_unmutated(
        self,
        repo: &Repository,
        config: &Config,
        unmutated_stack: Option<&str>,
        remote_effects: Vec<RemoteEffect>,
        touched_remote: bool,
    ) -> Result<()> {
        let observed = snapshot_refs(repo, config, SnapshotScope::AllUserBranches)?;
        let Some(stack_name) = unmutated_stack else {
            return self.finalize(observed, remote_effects, touched_remote);
        };
        let user = config.defaults.branch_username.clone().unwrap_or_default();
        let stack_ref = format!("refs/heads/{user}/{stack_name}");
        let owned = |r: &&RefSnapshot| {
            let rest = r.name.strip_prefix(&stack_ref);
            r.name == "HEAD" || rest.is_some_and(|rest| rest.is_empty() || rest.starts_with("--"))
        };
        let open = self.open_segment();
        let before = &open.refs_before;
        let unmoved = before
            .iter()
            .filter(owned)
            .eq(observed.iter().filter(owned));
        let refs_after = if unmoved { before.clone() } else { observed };
        self.finalize(refs_after, remote_effects, touched_remote)
    }
}

impl Drop for OperationGuard {
    fn drop(&mut self) {
        // Intentional: do nothing. See doc comment above and design §2.2.
    }
}

// ---------------------------------------------------------------------------
// Undo semantics
// ---------------------------------------------------------------------------

/// Options passed to [`run_undo`]. The CLI handler owns the surrounding
/// lock/record scaffolding.
#[derive(Debug, Clone, Default)]
pub struct UndoOptions {
    /// Specific record id to target. `None` → most-recent-undoable.
    pub operation_id: Option<String>,
    /// Reserved: machine-readable output is selected by the caller.
    pub json: bool,
}

/// Outcome of [`run_undo`]. The caller decides exit codes and rendering.
#[derive(Debug)]
pub enum UndoOutcome {
    Succeeded(OperationRecord),
    RefusedRemote {
        target: OperationRecord,
        hints: Vec<String>,
    },
    RefusedInterrupted(OperationRecord),
    RefusedStale {
        target: OperationRecord,
        ref_name: String,
        expected: String,
        actual: String,
    },
    RefusedUnsupportedSchema(OperationRecord),
}

/// Load the segment of record `id` whose args contain every `identity` arg
/// (the newest such checkpoint, else the last); see
/// [`OperationStore::load_segment`]. An empty identity selects the last.
pub fn load_segment(repo: &Repository, id: &str, identity: &[String]) -> Result<OperationRecord> {
    OperationStore::new(&crate::git::gg_dir(repo))
        .load_segment(id, |args| identity.iter().all(|arg| args.contains(arg)))
}

/// List recent operations, newest first.
pub fn list(repo: &Repository, limit: usize) -> Result<Vec<OperationRecord>> {
    let gg_dir = crate::git::gg_dir(repo);
    OperationStore::new(&gg_dir).list(limit)
}

/// Replay an operation's `refs_before` atop the repo. Consumes nothing from
/// the log itself; the caller wraps this in a fresh `Undo` record.
pub fn run_undo(
    repo: &Repository,
    config: &mut Config,
    opts: UndoOptions,
    undo_guard: Option<&mut OperationGuard>,
) -> Result<UndoOutcome> {
    let gg_dir = crate::git::gg_dir(repo);
    let store = OperationStore::new(&gg_dir);

    // 1. Resolve target. When no id is provided, pick the most recent
    // undoable record. Per D5, undo-of-undo is fine: Undo records are
    // themselves undoable (they have refs_before/after and do not touch
    // the remote), so `gg undo; gg undo` naturally redoes the first op.
    let target = match opts.operation_id.clone() {
        Some(id) => store.load(&id)?,
        None => plain_undo_target(&store.list(usize::MAX)?)
            .cloned()
            .ok_or_else(|| GgError::OperationNotUndoable {
                id: "<none>".into(),
                reason: "no undoable operation in the log".into(),
            })?,
    };

    // 2. Gate checks in order.
    if target.schema_version > SCHEMA_VERSION {
        return Ok(UndoOutcome::RefusedUnsupportedSchema(target));
    }
    if target.status == OperationStatus::Interrupted {
        return Ok(UndoOutcome::RefusedInterrupted(target));
    }
    if target.touched_remote_anywhere() || target.kind == OperationKind::Land {
        let hints = build_remote_hints(&target);
        return Ok(UndoOutcome::RefusedRemote { target, hints });
    }
    // 2d. Staleness: every non-HEAD ref in refs_after must still match
    // current state. HEAD movement is allowed (user may have checked out
    // something else since).
    for snap in &target.refs_after {
        if snap.name == "HEAD" {
            continue;
        }
        let current = match repo.find_reference(&snap.name) {
            Ok(r) => r.target().map(|o| o.to_string()),
            Err(e) if e.code() == git2::ErrorCode::NotFound => None,
            Err(e) => return Err(GgError::Git(e)),
        };
        if current != snap.target {
            return Ok(UndoOutcome::RefusedStale {
                ref_name: snap.name.clone(),
                expected: snap.target.clone().unwrap_or_else(|| "<absent>".into()),
                actual: current.unwrap_or_else(|| "<absent>".into()),
                target,
            });
        }
    }

    // 3. Replay only the target's deletion-intent delta. A direct Drop undo
    // cannot revoke authority for a deletion whose remote outcome is uncertain.
    if target.kind == OperationKind::Drop {
        if let Some(intent) = config.remote_deletions().into_iter().find(|intent| {
            intent.source_operation_id == target.id
                && intent.state == crate::config::RemoteBranchDeletionState::Deleting
        }) {
            return Ok(UndoOutcome::RefusedStale {
                ref_name: format!(
                    "pending_remote_branch_deletions[{}/{}]",
                    intent.remote, intent.branch
                ),
                expected: "deletion outcome resolved".to_string(),
                actual: "deletion outcome uncertain".to_string(),
                target,
            });
        }
    }

    // A direct Drop undo cancels any still-pending authority; undoing an Undo
    // reverses the exact state transition that Undo recorded. Consumed authority is absent
    // and therefore never reconstructed from the older Drop record.
    let deletion_changes = if target.kind == OperationKind::Drop {
        config
            .remote_deletions()
            .into_iter()
            .filter(|intent| intent.source_operation_id == target.id)
            .map(|intent| RemoteBranchDeletionChange {
                remote: intent.remote.clone(),
                branch: intent.branch.clone(),
                before: Some(intent),
                after: None,
            })
            .collect::<Vec<_>>()
    } else if target.kind == OperationKind::Undo {
        let mut changes = Vec::with_capacity(target.remote_branch_deletion_changes.len());
        for change in &target.remote_branch_deletion_changes {
            let current = config.remote_deletion(&change.remote, &change.branch);
            if current != change.after {
                return Ok(UndoOutcome::RefusedStale {
                    ref_name: format!(
                        "pending_remote_branch_deletions[{}/{}]",
                        change.remote, change.branch
                    ),
                    expected: serde_json::to_string(&change.after)?,
                    actual: serde_json::to_string(&current)?,
                    target,
                });
            }
            changes.push(RemoteBranchDeletionChange {
                remote: change.remote.clone(),
                branch: change.branch.clone(),
                before: change.after.clone(),
                after: change.before.clone(),
            });
        }
        changes
    } else {
        vec![]
    };

    if !deletion_changes.is_empty() {
        if let Some(guard) = undo_guard {
            guard.set_remote_branch_deletion_changes(deletion_changes.clone())?;
        }
        for change in &deletion_changes {
            config.remove_remote_deletion(&change.remote, &change.branch);
            if let Some(intent) = &change.after {
                config.push_remote_deletion(intent);
            }
        }
        config.save(repo.commondir())?;
    }

    // 4. Apply refs_before.
    for snap in &target.refs_before {
        if snap.name == "HEAD" {
            apply_head_snapshot(repo, snap)?;
            continue;
        }
        match &snap.target {
            Some(oid_str) => {
                let oid = git2::Oid::from_str(oid_str)?;
                repo.reference(&snap.name, oid, true, "gg undo")?;
            }
            None => {
                if let Ok(mut r) = repo.find_reference(&snap.name) {
                    r.delete()?;
                }
            }
        }
    }

    Ok(UndoOutcome::Succeeded(target))
}

fn apply_head_snapshot(repo: &Repository, snap: &RefSnapshot) -> Result<()> {
    if let Some(sym) = &snap.head_symbolic {
        repo.set_head(sym)?;
    } else if let Some(oid_str) = &snap.target {
        let oid = git2::Oid::from_str(oid_str)?;
        repo.set_head_detached(oid)?;
    }
    Ok(())
}

fn build_remote_hints(record: &OperationRecord) -> Vec<String> {
    record
        .remote_effects
        .iter()
        .map(|eff| match eff {
            RemoteEffect::Pushed { remote, branch, .. } => format!(
                "This operation pushed `{branch}` to `{remote}`. To revert a pushed \
                 branch manually, run: `git push --force-with-lease {remote} <prior_sha>:refs/heads/{branch}` \
                 where <prior_sha> is the pre-op SHA (see refs_before via `gg undo --json {id}`).",
                id = record.id
            ),
            RemoteEffect::BranchDeleted {
                remote,
                branch,
                prior_oid: Some(prior_oid),
            } => format!(
                "This operation deleted `{branch}` from `{remote}`. Restore it with: \
                 `git push {remote} {prior_oid}:refs/heads/{branch}`."
            ),
            RemoteEffect::BranchDeleted {
                remote,
                branch,
                prior_oid: None,
            } => format!(
                "This operation deleted `{branch}` from `{remote}`. Restore it manually by \
                 pushing the intended commit to `refs/heads/{branch}`."
            ),
            RemoteEffect::PrCreated { number, url } => format!(
                "This operation opened {url}. Close it manually: `gh pr close {number}` / `glab mr close {number}`."
            ),
            RemoteEffect::PrMerged { number, url } => format!(
                "This operation merged {url}. Reversing a merged PR requires a manual revert on the base branch and optional reopen: `gh pr reopen {number}` / `glab mr reopen {number}`."
            ),
            RemoteEffect::PrClosed { number, url } => format!(
                "Reopen {url} with `gh pr reopen {number}` / `glab mr reopen {number}`."
            ),
            RemoteEffect::PrSquashUpdated { number, squash } => format!(
                "This operation set squash={squash} on review {number}. Restore the intended setting manually in the provider."
            ),
            RemoteEffect::PrBaseUpdated { number, base } => format!(
                "This operation retargeted review {number} to {base}. Retarget it back manually in the provider if needed."
            ),
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
pub(crate) mod tests {
    use std::collections::HashMap;

    use super::*;
    use crate::durable::test_support::SyncRecorder;

    // -- small fixtures ------------------------------------------------------

    pub(crate) fn make_record(kind: OperationKind, ts: u64) -> OperationRecord {
        OperationRecord {
            id: format!("op_{ts:013}_fixture00000000000000000000000000"),
            schema_version: SCHEMA_VERSION,
            kind,
            status: OperationStatus::Committed,
            created_at_ms: ts,
            args: vec!["fixture".into()],
            stack_name: None,
            refs_before: vec![],
            refs_after: vec![],
            remote_effects: vec![],
            touched_remote: false,
            undoes: None,
            pending_plan: None,
            remote_branch_deletion_changes: vec![],
            checkpoints: vec![],
        }
    }

    pub(crate) fn tmp_gg_dir() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let gg_dir = dir.path().join("gg");
        (dir, gg_dir)
    }

    fn pending_guard(
        mut record: OperationRecord,
    ) -> (tempfile::TempDir, OperationStore, OperationGuard) {
        let (dir, gg_dir) = tmp_gg_dir();
        let store = OperationStore::new(&gg_dir);
        record.status = OperationStatus::Pending;
        store.save(&record).unwrap();
        let guard = OperationGuard {
            record,
            store: store.clone(),
            finalized: false,
        };
        (dir, store, guard)
    }

    fn block_next_save(store: &OperationStore, id: &str) -> PathBuf {
        let tmp_path = store.path_for(id).unwrap().with_extension("json.tmp");
        fs::create_dir(&tmp_path).unwrap();
        tmp_path
    }

    // -- creation intent reconciliation --------------------------------------

    #[test]
    fn operation_record_current_schema_round_trip() {
        let record = OperationRecord {
            id: "op_0000000001700_abcd".into(),
            schema_version: SCHEMA_VERSION,
            kind: OperationKind::Drop,
            status: OperationStatus::Committed,
            created_at_ms: 1_700_000_000_000,
            args: vec!["drop".into(), "3".into()],
            stack_name: Some("feat/login".into()),
            refs_before: vec![RefSnapshot {
                name: "refs/heads/nacho/login/1".into(),
                target: Some("a".repeat(40)),
                is_head: true,
                head_symbolic: Some("refs/heads/nacho/login/1".into()),
            }],
            refs_after: vec![],
            remote_effects: vec![],
            touched_remote: false,
            undoes: None,
            pending_plan: None,
            remote_branch_deletion_changes: vec![],
            checkpoints: vec![],
        };
        let json = serde_json::to_string(&record).unwrap();
        let back: OperationRecord = serde_json::from_str(&json).unwrap();
        assert_eq!(record.id, back.id);
        assert_eq!(record.kind, OperationKind::Drop);
    }

    #[test]
    fn operation_record_schema_v1_fixture_round_trips() {
        let fixture = r#"{
            "id": "op_0000000001700_abcd",
            "schema_version": 1,
            "kind": "sync",
            "status": "committed",
            "created_at_ms": 1700000000000,
            "args": ["sync", "--json"],
            "stack_name": "feat/login",
            "refs_before": [],
            "refs_after": [],
            "remote_effects": [{
                "kind": "pushed",
                "remote": "origin",
                "branch": "user/feat-login--c-a1b2c3d",
                "force": false
            }],
            "touched_remote": true
        }"#;

        let record: OperationRecord = serde_json::from_str(fixture).unwrap();
        assert_eq!(record.schema_version, 1);
        assert_eq!(record.kind, OperationKind::Sync);
        assert_eq!(record.remote_effects.len(), 1);
        assert!(record.touched_remote);
        assert!(record.undoes.is_none());
        assert!(record.pending_plan.is_none());
        assert!(record.remote_branch_deletion_changes.is_empty());

        let encoded = serde_json::to_string(&record).unwrap();
        let round_tripped: OperationRecord = serde_json::from_str(&encoded).unwrap();
        assert_eq!(round_tripped.schema_version, 1);
        assert_eq!(round_tripped.args, vec!["sync", "--json"]);
        assert!(matches!(
            round_tripped.remote_effects.as_slice(),
            [RemoteEffect::Pushed {
                remote,
                branch,
                force: false,
            }] if remote == "origin" && branch == "user/feat-login--c-a1b2c3d"
        ));
    }

    #[test]
    fn operation_record_tolerates_unknown_fields_forward_compat() {
        let v2_json = r#"{
            "id": "op_0000000001700_efgh",
            "schema_version": 1,
            "kind": "squash",
            "status": "committed",
            "created_at_ms": 1700000000000,
            "args": ["squash"],
            "refs_before": [],
            "refs_after": [],
            "remote_effects": [],
            "touched_remote": false,
            "some_future_field": {"policy": "retain"}
        }"#;
        let parsed: OperationRecord = serde_json::from_str(v2_json).unwrap();
        assert_eq!(parsed.kind, OperationKind::Squash);
    }

    #[test]
    fn remote_effect_serializes_with_kind_tag() {
        let effect = RemoteEffect::Pushed {
            remote: "origin".into(),
            branch: "nacho/feat/1".into(),
            force: true,
        };
        let json = serde_json::to_value(&effect).unwrap();
        assert_eq!(json["kind"], "pushed");
        assert_eq!(json["remote"], "origin");
        assert_eq!(json["force"], true);
    }

    // -- id + timestamp ------------------------------------------------------

    #[test]
    fn new_id_is_sortable_by_time() {
        let a = new_id();
        std::thread::sleep(std::time::Duration::from_millis(2));
        let b = new_id();
        assert!(a < b, "ids must sort chronologically: {a} !< {b}");
        assert!(a.starts_with("op_"));
        assert_eq!(a.len(), 3 + 13 + 1 + 32); // "op_" + 13-digit ms + "_" + uuid no-hyphens
    }

    #[test]
    fn now_ms_increases() {
        let a = now_ms();
        std::thread::sleep(std::time::Duration::from_millis(2));
        let b = now_ms();
        assert!(b >= a + 2);
    }

    // -- store ---------------------------------------------------------------

    #[test]
    fn store_save_and_load_round_trip() {
        let (_guard, gg_dir) = tmp_gg_dir();
        let store = OperationStore::new(&gg_dir);
        let rec = make_record(OperationKind::Drop, 1_700_000_000_000);
        store.save(&rec).unwrap();
        let loaded = store.load(&rec.id).unwrap();
        assert_eq!(loaded.id, rec.id);
        assert_eq!(loaded.kind, OperationKind::Drop);
    }

    #[test]
    fn store_list_returns_newest_first() {
        let (_guard, gg_dir) = tmp_gg_dir();
        let store = OperationStore::new(&gg_dir);
        for ts in [1_000u64, 3_000, 2_000] {
            store.save(&make_record(OperationKind::Nav, ts)).unwrap();
        }
        let list = store.list(10).unwrap();
        let ts: Vec<u64> = list.iter().map(|r| r.created_at_ms).collect();
        assert_eq!(ts, vec![3_000, 2_000, 1_000]);
    }

    #[test]
    fn store_prunes_to_cap_skipping_pending() {
        let (_guard, gg_dir) = tmp_gg_dir();
        let store = OperationStore::new(&gg_dir);
        // 1 Pending at the oldest slot + (OPERATION_LOG_CAP + 5) Committed.
        let mut rec = make_record(OperationKind::Drop, 0);
        rec.status = OperationStatus::Pending;
        rec.id = format!("op_{:013}_pendingpendingpendingpendingpending", 0u64);
        store.save(&rec).unwrap();
        for i in 1..=(OPERATION_LOG_CAP as u64 + 5) {
            store.save(&make_record(OperationKind::Drop, i)).unwrap();
        }
        let all = store.list(usize::MAX).unwrap();
        assert!(all.iter().any(|r| r.status == OperationStatus::Pending));
        assert!(all.len() <= OPERATION_LOG_CAP + 1);
    }

    fn deletion_record(ts: u64) -> OperationRecord {
        let mut deletion = make_record(OperationKind::Clean, ts);
        deletion.remote_effects = vec![RemoteEffect::BranchDeleted {
            remote: "origin".to_string(),
            branch: format!("user/stack--c-{ts:07}"),
            prior_oid: Some(format!("{ts:040x}")),
        }];
        deletion.touched_remote = true;
        deletion
    }

    fn cite_deletions(common_dir: &Path, records: &[&OperationRecord]) {
        let mut config = Config::default();
        for record in records {
            config.push_remote_deletion(&PendingRemoteBranchDeletion {
                remote: "origin".to_string(),
                branch: format!("user/stack--{}", record.id),
                expected_oid: "1111111111111111111111111111111111111111".to_string(),
                source_operation_id: record.id.clone(),
                gitlab_land_authorization: None,
                landed_review: None,
                landed_entry_oid: None,
                state: crate::config::RemoteBranchDeletionState::Pending,
            });
        }
        config.save(common_dir).unwrap();
    }

    #[test]
    fn deletion_evidence_pruned_when_no_pending_deletion_cites_it() {
        let (common_dir, gg_dir) = tmp_gg_dir();
        let store = OperationStore::new(&gg_dir);
        let uncited = deletion_record(0);
        let cited = deletion_record(1);
        store.save(&uncited).unwrap();
        store.save(&cited).unwrap();
        cite_deletions(common_dir.path(), &[&cited]);

        for i in 2..=OPERATION_LOG_CAP as u64 + 1 {
            store.save(&make_record(OperationKind::Drop, i)).unwrap();
        }

        // Exact deletion evidence alone no longer exempts a record: once no
        // pending deletion cites it, it is ordinary history.
        assert!(matches!(
            store.load(&uncited.id),
            Err(GgError::OperationRecordNotFound(_))
        ));
        assert_eq!(store.load(&cited.id).unwrap().id, cited.id);

        // When the citing deletion clears, the record is pruned like any other.
        cite_deletions(common_dir.path(), &[]);
        store
            .save(&make_record(
                OperationKind::Drop,
                OPERATION_LOG_CAP as u64 + 2,
            ))
            .unwrap();
        assert!(store.load(&cited.id).is_err());
        assert_eq!(store.list(usize::MAX).unwrap().len(), OPERATION_LOG_CAP);
    }

    #[test]
    fn cited_deletion_evidence_does_not_consume_ordinary_history_budget() {
        let (common_dir, gg_dir) = tmp_gg_dir();
        let store = OperationStore::new(&gg_dir);

        let deletions: Vec<_> = (0..OPERATION_LOG_CAP as u64).map(deletion_record).collect();
        cite_deletions(common_dir.path(), &deletions.iter().collect::<Vec<_>>());
        for deletion in &deletions {
            store.save(deletion).unwrap();
        }

        let mut ordinary_ids = Vec::new();
        for i in OPERATION_LOG_CAP as u64..(2 * OPERATION_LOG_CAP) as u64 {
            let ordinary = make_record(OperationKind::Drop, i);
            ordinary_ids.push(ordinary.id.clone());
            store.save(&ordinary).unwrap();
        }
        for id in &ordinary_ids {
            assert_eq!(store.load(id).unwrap().id, *id);
        }

        let newest = make_record(OperationKind::Drop, (2 * OPERATION_LOG_CAP) as u64);
        store.save(&newest).unwrap();

        assert!(store.load(&ordinary_ids[0]).is_err());
        for id in ordinary_ids.iter().skip(1) {
            assert_eq!(store.load(id).unwrap().id, *id);
        }
        assert_eq!(store.load(&newest.id).unwrap().id, newest.id);
        for deletion in &deletions {
            assert_eq!(store.load(&deletion.id).unwrap().id, deletion.id);
        }
    }

    #[test]
    fn store_save_refuses_to_overwrite_a_newer_schema_record() {
        let (_dir, gg_dir) = tmp_gg_dir();
        let store = OperationStore::new(&gg_dir);
        let record = make_record(OperationKind::Sync, 1);
        store.save(&record).unwrap();
        let path = store.path_for(&record.id).unwrap();
        let mut newer: serde_json::Value =
            serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        newer["schema_version"] = serde_json::json!(SCHEMA_VERSION + 1);
        newer["future_field"] = serde_json::json!(true);
        fs::write(&path, serde_json::to_vec(&newer).unwrap()).unwrap();

        // Read-only access still works.
        let loaded = store.load(&record.id).unwrap();
        assert_eq!(loaded.schema_version, SCHEMA_VERSION + 1);
        assert_eq!(store.list(10).unwrap().len(), 1);

        for attempt in [record.clone(), loaded] {
            match store.save(&attempt) {
                Err(GgError::NewerSchema {
                    file,
                    found,
                    supported,
                }) => {
                    assert!(file.ends_with(&format!("{}.json", record.id)), "{file}");
                    assert_eq!(found, SCHEMA_VERSION + 1);
                    assert_eq!(supported, SCHEMA_VERSION);
                }
                other => panic!("expected NewerSchema, got {other:?}"),
            }
        }
        let on_disk: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(on_disk["future_field"], serde_json::json!(true));
    }

    fn fixture_operations(fixture: &str) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../gg-cli/tests/differential/fixtures")
            .join(fixture)
            .join("gg/operations")
    }

    fn store_from_fixture(fixture: &str) -> (tempfile::TempDir, OperationStore, usize) {
        let (dir, gg_dir) = tmp_gg_dir();
        let operations = gg_dir.join("operations");
        fs::create_dir_all(&operations).unwrap();
        let mut count = 0;
        for entry in fs::read_dir(fixture_operations(fixture)).unwrap() {
            let entry = entry.unwrap();
            fs::copy(entry.path(), operations.join(entry.file_name())).unwrap();
            count += 1;
        }
        (dir, OperationStore::new(&gg_dir), count)
    }

    #[test]
    fn v0_10_11_segment_records_still_list_and_undo() {
        // A Drop after a segmented v0.10.11 sync: plain undo targets the Drop.
        let (_dir, store, count) = store_from_fixture("v0.10.11/pending-remote-deletion");
        let records = store.list(usize::MAX).unwrap();
        assert_eq!(records.len(), count, "every v0.10.11 record must list");
        assert!(records
            .iter()
            .all(|r| r.schema_version == 2 && r.checkpoints.is_empty()));
        let target = plain_undo_target(&records).expect("drop is undoable");
        assert_eq!(target.kind, OperationKind::Drop);
        assert_eq!(
            target.id,
            "op_1000000007000_00000000000000000000000000000008"
        );

        // v0.10.11 land segments, including the local-only rebase segment,
        // are never plain-undo targets; the sync segments touched the remote.
        let (_dir, store, count) = store_from_fixture("v0.10.11/land-maintenance");
        let records = store.list(usize::MAX).unwrap();
        assert_eq!(records.len(), count);
        let local_rebase = records
            .iter()
            .find(|r| r.args.iter().any(|a| a == "land:local_rebase"))
            .unwrap();
        assert!(!local_rebase.touched_remote);
        assert!(!local_rebase.is_undoable_locally());
        assert_eq!(
            plain_undo_target(&records).map(|r| r.kind),
            Some(OperationKind::Checkout)
        );

        // Settling a v0.10.11 record keeps its shape and schema version, so a
        // v0.10.11 binary can still read and settle it as before.
        let push = store
            .load("op_1000000011000_0000000000000000000000000000000c")
            .unwrap();
        let mut settled = push.clone();
        let last = settled.segment_count() - 1;
        let mut segment = settled.segment_at(last);
        segment.status = OperationStatus::Committed;
        settled.store_segment(last, &segment);
        store.save(&settled).unwrap();
        let raw: serde_json::Value =
            serde_json::from_slice(&fs::read(store.path_for(&push.id).unwrap()).unwrap()).unwrap();
        assert_eq!(raw["schema_version"], serde_json::json!(2));
        assert!(raw.get("checkpoints").is_none());
        assert_eq!(store.load(&push.id).unwrap().args, push.args);

        // v0.10.10 records list too.
        let (_dir, store, count) = store_from_fixture("v0.10.10/synced-stack");
        let records = store.list(usize::MAX).unwrap();
        assert_eq!(records.len(), count);
        assert_eq!(
            plain_undo_target(&records).map(|r| r.kind),
            Some(OperationKind::Checkout)
        );
    }

    #[test]
    fn store_preserves_interrupted_drop_origin_while_remote_deletion_intent_is_live() {
        let (common_dir, gg_dir) = tmp_gg_dir();
        let store = OperationStore::new(&gg_dir);
        let mut origin = make_record(OperationKind::Drop, 0);
        origin.status = OperationStatus::Pending;
        let intent = PendingRemoteBranchDeletion {
            remote: "origin".to_string(),
            branch: "user/stack--c-1111111".to_string(),
            expected_oid: "1111111111111111111111111111111111111111".to_string(),
            source_operation_id: origin.id.clone(),
            gitlab_land_authorization: None,
            landed_review: None,
            landed_entry_oid: None,
            state: crate::config::RemoteBranchDeletionState::Deleting,
        };
        origin.remote_branch_deletion_changes = vec![RemoteBranchDeletionChange {
            remote: intent.remote.clone(),
            branch: intent.branch.clone(),
            before: None,
            after: Some(intent.clone()),
        }];
        store.save(&origin).unwrap();

        let mut config = Config::default();
        config.push_remote_deletion(&intent);
        config.save(common_dir.path()).unwrap();
        store.sweep_pending(PENDING_STALENESS_MS + 1);

        for i in 1..=OPERATION_LOG_CAP as u64 {
            store.save(&make_record(OperationKind::Nav, i)).unwrap();
        }

        let retained = store.load(&origin.id).unwrap();
        assert_eq!(retained.status, OperationStatus::Interrupted);
        assert_eq!(retained.kind, OperationKind::Drop);
        assert_eq!(
            retained.remote_branch_deletion_changes[0].after,
            Some(intent.clone())
        );

        config.retain_remote_deletions(|_| false);
        config.save(common_dir.path()).unwrap();
        store
            .save(&make_record(
                OperationKind::Nav,
                OPERATION_LOG_CAP as u64 + 1,
            ))
            .unwrap();
        assert!(matches!(
            store.load(&origin.id),
            Err(GgError::OperationRecordNotFound(_))
        ));
    }

    #[test]
    fn store_preserves_interrupted_drop_origin_while_pending_deletion_intent_is_live() {
        let (common_dir, gg_dir) = tmp_gg_dir();
        let store = OperationStore::new(&gg_dir);
        let mut origin = make_record(OperationKind::Drop, 0);
        origin.status = OperationStatus::Pending;
        let intent = PendingRemoteBranchDeletion {
            remote: "origin".to_string(),
            branch: "user/stack--c-2222222".to_string(),
            expected_oid: "2222222222222222222222222222222222222222".to_string(),
            source_operation_id: origin.id.clone(),
            gitlab_land_authorization: None,
            landed_review: None,
            landed_entry_oid: None,
            state: crate::config::RemoteBranchDeletionState::Pending,
        };
        origin.remote_branch_deletion_changes = vec![RemoteBranchDeletionChange {
            remote: intent.remote.clone(),
            branch: intent.branch.clone(),
            before: None,
            after: Some(intent.clone()),
        }];
        store.save(&origin).unwrap();

        let mut config = Config::default();
        config.push_remote_deletion(&intent);
        config.save(common_dir.path()).unwrap();
        store.sweep_pending(PENDING_STALENESS_MS + 1);
        for i in 1..=OPERATION_LOG_CAP as u64 {
            store.save(&make_record(OperationKind::Nav, i)).unwrap();
        }

        let retained = store.load(&origin.id).unwrap();
        assert_eq!(retained.status, OperationStatus::Interrupted);
        assert_eq!(retained.kind, OperationKind::Drop);
        assert_eq!(
            retained.remote_branch_deletion_changes[0].after,
            Some(intent)
        );
    }

    #[test]
    fn store_preserves_creation_intent_origin_until_intent_is_removed() {
        let (common_dir, gg_dir) = tmp_gg_dir();
        let store = OperationStore::new(&gg_dir);
        let mut origin = make_record(OperationKind::Sync, 0);
        origin.stack_name = Some("quiet-stack".to_string());
        store.save(&origin).unwrap();

        let mut config = Config::default();
        config
            .get_or_create_stack("quiet-stack")
            .review_creation_intents
            .insert(
                "c-protected".to_string(),
                crate::config::ReviewCreationIntent {
                    replaces: None,
                    head_sha: None,
                    source_branch: "user/quiet/c-protected".to_string(),
                    target_branch: "main".to_string(),
                    origin_operation_id: origin.id.clone(),
                },
            );
        // As loading would: the intent lives in the journal.
        crate::review_creation::translate_legacy_review_markers(&mut config);
        config.save(common_dir.path()).unwrap();

        for i in 1..=OPERATION_LOG_CAP as u64 {
            let mut record = make_record(OperationKind::Drop, i);
            record.stack_name = Some("busy-stack".to_string());
            store.save(&record).unwrap();
        }

        assert_eq!(store.load(&origin.id).unwrap().id, origin.id);

        config
            .remove_review_creation_intent(common_dir.path(), "quiet-stack", "c-protected")
            .unwrap();
        store
            .save(&make_record(
                OperationKind::Drop,
                OPERATION_LOG_CAP as u64 + 1,
            ))
            .unwrap();

        assert!(matches!(
            store.load(&origin.id),
            Err(GgError::OperationRecordNotFound(_))
        ));
        assert!(store.list(usize::MAX).unwrap().len() <= OPERATION_LOG_CAP);
    }

    #[test]
    fn store_preserves_land_maintenance_journal_operations() {
        let (common_dir, gg_dir) = tmp_gg_dir();
        let store = OperationStore::new(&gg_dir);
        let retarget = make_record(OperationKind::Land, 0);
        store.save(&retarget).unwrap();

        let mut config = Config::default();
        config
            .pending_remote_changes
            .push(crate::journal::RemoteChange::from((
                "s",
                &crate::land_maintenance::MaintenanceStep::Retarget {
                    merged_entry: "c-1111111".to_string(),
                    merged_mr: 41,
                    review: 42,
                    base: "main".to_string(),
                    source_branch: "u/s--c-2222222".to_string(),
                    previous_base: "u/s--c-1111111".to_string(),
                },
                crate::journal::ChangeState::Attempted,
                retarget.id.as_str(),
            )));
        config.save(common_dir.path()).unwrap();

        for i in 1..=OPERATION_LOG_CAP as u64 + 5 {
            store.save(&make_record(OperationKind::Nav, i)).unwrap();
        }
        assert_eq!(store.load(&retarget.id).unwrap().id, retarget.id);
    }

    #[test]
    fn pruning_protects_the_direct_merge_operation() {
        let (common_dir, gg_dir) = tmp_gg_dir();
        let store = OperationStore::new(&gg_dir);
        let merge = make_record(OperationKind::Land, 0);
        store.save(&merge).unwrap();

        let mut config = Config::default();
        config.set_direct_merge_entry(
            "s",
            &crate::config::DirectMergeAttempt {
                provider: "github".to_string(),
                number: 41,
                url: String::new(),
                source_branch: "u/s--c-1111111".to_string(),
                head_sha: "1111111111111111111111111111111111111111".to_string(),
                target_branch: "main".to_string(),
                operation_id: merge.id.clone(),
            },
        );
        config.save(common_dir.path()).unwrap();

        for i in 1..=OPERATION_LOG_CAP as u64 + 5 {
            store.save(&make_record(OperationKind::Nav, i)).unwrap();
        }
        assert_eq!(store.load(&merge.id).unwrap().id, merge.id);
    }

    /// Both GitLab landing kinds protect their operation, on any stack.
    #[test]
    fn pruning_protects_gitlab_operations() {
        let (common_dir, gg_dir) = tmp_gg_dir();
        let store = OperationStore::new(&gg_dir);
        let handoff = make_record(OperationKind::Land, 0);
        let train = make_record(OperationKind::Land, 1);
        let other = make_record(OperationKind::Land, 2);
        for record in [&handoff, &train, &other] {
            store.save(record).unwrap();
        }

        let attempt = |action: &str, operation_id: &str| crate::config::GitLabLandingAttempt {
            mr_number: 41,
            action: action.to_string(),
            operation_id: operation_id.to_string(),
            state: crate::config::GitLabLandingAttemptState::Attempted,
            target_project_id: None,
            source_project_id: None,
            source_branch: None,
            source_oid: None,
            target_branch: Some("main".to_string()),
            pipeline_id: None,
        };
        let mut config = Config::default();
        config.set_gitlab_landing_entry("s", &attempt("pipeline_start", &handoff.id));
        config.set_gitlab_train_queue_entry("s", &attempt("queue_merge_train", &train.id));
        config.set_gitlab_landing_entry("t", &attempt("queue_auto_merge", &other.id));
        config.save(common_dir.path()).unwrap();

        for i in 3..=OPERATION_LOG_CAP as u64 + 8 {
            store.save(&make_record(OperationKind::Nav, i)).unwrap();
        }
        for record in [&handoff, &train, &other] {
            assert_eq!(store.load(&record.id).unwrap().id, record.id);
        }
    }

    #[test]
    fn store_preserves_all_recovery_operation_roots() {
        let (common_dir, gg_dir) = tmp_gg_dir();
        let store = OperationStore::new(&gg_dir);
        let landing = make_record(OperationKind::Land, 0);
        let retarget = make_record(OperationKind::Land, 1);
        let local_rebase = make_record(OperationKind::Land, 2);
        let downstream_push = make_record(OperationKind::Land, 3);
        let pending_deletion = make_record(OperationKind::Drop, 4);
        let deleting_deletion = make_record(OperationKind::Clean, 5);
        let direct_merge = make_record(OperationKind::Land, 6);
        let recovery_records = [
            &landing,
            &retarget,
            &local_rebase,
            &downstream_push,
            &pending_deletion,
            &deleting_deletion,
            &direct_merge,
        ];
        for record in recovery_records {
            store.save(record).unwrap();
        }

        let mut config = Config::default();
        config.set_gitlab_landing_entry(
            "recovery-stack",
            &crate::config::GitLabLandingAttempt {
                mr_number: 41,
                action: "direct_merge".to_string(),
                operation_id: landing.id.clone(),
                state: crate::config::GitLabLandingAttemptState::Attempted,
                target_project_id: None,
                source_project_id: None,
                source_branch: None,
                source_oid: None,
                target_branch: None,
                pipeline_id: None,
            },
        );
        let stack = config.get_or_create_stack("recovery-stack");
        stack.land_maintenance.insert(
            "c-1111111".to_string(),
            crate::config::LandMaintenanceProgress {
                merged_mr: 41,
                retargets: HashMap::new(),
                pushes: HashMap::new(),
                local_rebases: HashMap::from([(
                    "c-2222222".to_string(),
                    crate::config::LandLocalRebase {
                        state: crate::config::LandMaintenanceMutationState::Completed,
                        operation_id: local_rebase.id.clone(),
                        ownership: crate::config::LandLocalRebaseOwnership::WorktreeGitDir {
                            git_dir: "/repo/.git/worktrees/recovery-stack".to_string(),
                        },
                        branch: "user/recovery-stack--c-2222222".to_string(),
                        previous_oid: "1111111111111111111111111111111111111111".to_string(),
                        rebased_oid: Some("2222222222222222222222222222222222222222".to_string()),
                    },
                )]),
                caller_checkout: None,
            },
        );
        config.set_direct_merge_entry(
            "recovery-stack",
            &crate::config::DirectMergeAttempt {
                provider: "github".to_string(),
                number: 43,
                url: String::new(),
                source_branch: "user/recovery-stack--c-5555555".to_string(),
                head_sha: "5555555555555555555555555555555555555555".to_string(),
                target_branch: "main".to_string(),
                operation_id: direct_merge.id.clone(),
            },
        );
        // Post-merge retargets and pushes are journal entries.
        for (step, operation_id) in [
            (
                crate::land_maintenance::MaintenanceStep::Retarget {
                    merged_entry: "c-1111111".to_string(),
                    merged_mr: 41,
                    review: 42,
                    base: "main".to_string(),
                    source_branch: "user/recovery-stack--c-2222222".to_string(),
                    previous_base: "user/recovery-stack--c-1111111".to_string(),
                },
                &retarget.id,
            ),
            (
                crate::land_maintenance::MaintenanceStep::Push {
                    merged_entry: "c-1111111".to_string(),
                    merged_mr: 41,
                    branch: "user/recovery-stack--c-2222222".to_string(),
                    oid: Some("2222222222222222222222222222222222222222".to_string()),
                    lease: Some("1111111111111111111111111111111111111111".to_string()),
                },
                &downstream_push.id,
            ),
        ] {
            config
                .pending_remote_changes
                .push(crate::journal::RemoteChange::from((
                    "recovery-stack",
                    &step,
                    crate::journal::ChangeState::Attempted,
                    operation_id.as_str(),
                )));
        }
        config.push_remote_deletion(&PendingRemoteBranchDeletion {
            remote: "origin".to_string(),
            branch: "user/recovery-stack--c-3333333".to_string(),
            expected_oid: "3333333333333333333333333333333333333333".to_string(),
            source_operation_id: pending_deletion.id.clone(),
            gitlab_land_authorization: None,
            landed_review: None,
            landed_entry_oid: None,
            state: crate::config::RemoteBranchDeletionState::Pending,
        });
        config.push_remote_deletion(&PendingRemoteBranchDeletion {
            remote: "origin".to_string(),
            branch: "user/recovery-stack--c-4444444".to_string(),
            expected_oid: "4444444444444444444444444444444444444444".to_string(),
            source_operation_id: deleting_deletion.id.clone(),
            gitlab_land_authorization: Some(crate::config::GitLabBranchDeletionAuthorization {
                mr_number: 44,
                project_url: "https://gitlab.example/group/project".to_string(),
            }),
            landed_review: None,
            landed_entry_oid: None,
            state: crate::config::RemoteBranchDeletionState::Deleting,
        });
        config.save(common_dir.path()).unwrap();

        let mut ordinary_ids = Vec::new();
        for i in 10..=OPERATION_LOG_CAP as u64 + 20 {
            let record = make_record(OperationKind::Nav, i);
            ordinary_ids.push(record.id.clone());
            store.save(&record).unwrap();
        }

        for record in [
            &landing,
            &retarget,
            &local_rebase,
            &downstream_push,
            &pending_deletion,
            &deleting_deletion,
        ] {
            assert_eq!(store.load(&record.id).unwrap().id, record.id);
        }
        assert!(matches!(
            store.load(&ordinary_ids[0]),
            Err(GgError::OperationRecordNotFound(_))
        ));
        assert_eq!(store.list(usize::MAX).unwrap().len(), OPERATION_LOG_CAP + 2);
    }

    #[test]
    fn store_does_not_prune_when_existing_config_cannot_be_read_or_parsed() {
        let setup_full_store = || {
            let (common_dir, gg_dir) = tmp_gg_dir();
            let store = OperationStore::new(&gg_dir);
            let origin = make_record(OperationKind::Sync, 0);
            store.save(&origin).unwrap();
            for i in 1..OPERATION_LOG_CAP as u64 {
                store.save(&make_record(OperationKind::Drop, i)).unwrap();
            }
            (common_dir, store, origin)
        };

        let (malformed_common_dir, malformed_store, malformed_origin) = setup_full_store();
        fs::write(Config::config_path(malformed_common_dir.path()), "{").unwrap();
        malformed_store
            .save(&make_record(OperationKind::Drop, OPERATION_LOG_CAP as u64))
            .unwrap();
        assert_eq!(
            malformed_store.load(&malformed_origin.id).unwrap().id,
            malformed_origin.id
        );
        assert_eq!(
            malformed_store.list(usize::MAX).unwrap().len(),
            OPERATION_LOG_CAP + 1
        );

        let (unreadable_common_dir, unreadable_store, unreadable_origin) = setup_full_store();
        fs::create_dir(Config::config_path(unreadable_common_dir.path())).unwrap();
        unreadable_store
            .save(&make_record(OperationKind::Drop, OPERATION_LOG_CAP as u64))
            .unwrap();
        assert_eq!(
            unreadable_store.load(&unreadable_origin.id).unwrap().id,
            unreadable_origin.id
        );
        assert_eq!(
            unreadable_store.list(usize::MAX).unwrap().len(),
            OPERATION_LOG_CAP + 1
        );
    }

    #[test]
    fn store_load_returns_err_for_unknown_id() {
        let (_guard, gg_dir) = tmp_gg_dir();
        let store = OperationStore::new(&gg_dir);
        assert!(store.load("op_does_not_exist").is_err());
    }

    #[test]
    fn store_load_rejects_path_traversal() {
        let (_guard, gg_dir) = tmp_gg_dir();
        let store = OperationStore::new(&gg_dir);
        // Classic confused-deputy gadgets the old unvalidated `path_for`
        // would happily resolve. Each must surface as OperationRecordNotFound
        // rather than reading outside the operations directory.
        for bad in [
            "../../etc/passwd",
            "../../../../../../etc/shadow",
            "/etc/passwd",
            "op_123_abc/../../../etc/passwd",
            "op_123\x00_abc",
            "op__",
            "op_abc_def", // non-digit timestamp
            "",
        ] {
            let err = store.load(bad).unwrap_err();
            assert!(
                matches!(err, GgError::OperationRecordNotFound(_)),
                "id {bad:?} should be rejected as not-found, got: {err:?}"
            );
        }
    }

    #[test]
    fn list_ids_skips_invalid_filenames() {
        // A stray file with a name that doesn't match the operation-id shape
        // must not appear in `list_ids`. This keeps `gg undo --list` from
        // surfacing arbitrary junk dropped into the operations directory.
        let (_guard, gg_dir) = tmp_gg_dir();
        let store = OperationStore::new(&gg_dir);
        let rec = make_record(OperationKind::Drop, 1_700_000_000_000);
        store.save(&rec).unwrap();
        // Drop a stray .json next to the real record.
        let stray = store.operations_dir.join("totally_bogus.json");
        fs::write(&stray, "{}").unwrap();
        let ids = store.list_ids(usize::MAX).unwrap();
        assert_eq!(ids, vec![rec.id.clone()]);
    }

    // -- guard ---------------------------------------------------------------

    #[test]
    fn guard_finalize_flips_status_to_committed() {
        let (_g, gg_dir) = tmp_gg_dir();
        let store = OperationStore::new(&gg_dir);
        let rec = OperationRecord {
            id: new_id(),
            schema_version: SCHEMA_VERSION,
            kind: OperationKind::Drop,
            status: OperationStatus::Pending,
            created_at_ms: now_ms(),
            args: vec![],
            stack_name: None,
            refs_before: vec![],
            refs_after: vec![],
            remote_effects: vec![],
            touched_remote: false,
            undoes: None,
            pending_plan: None,
            remote_branch_deletion_changes: vec![],
            checkpoints: vec![],
        };
        store.save(&rec).unwrap();
        let guard = OperationGuard {
            record: rec.clone(),
            store: store.clone(),
            finalized: false,
        };
        guard.finalize(vec![], vec![], false).unwrap();
        let loaded = store.load(&rec.id).unwrap();
        assert_eq!(loaded.status, OperationStatus::Committed);
    }

    #[test]
    fn guard_drop_without_finalize_leaves_record_pending() {
        let (_g, gg_dir) = tmp_gg_dir();
        let store = OperationStore::new(&gg_dir);
        let id = new_id();
        {
            let rec = OperationRecord {
                id: id.clone(),
                schema_version: SCHEMA_VERSION,
                kind: OperationKind::Nav,
                status: OperationStatus::Pending,
                created_at_ms: now_ms(),
                args: vec![],
                stack_name: None,
                refs_before: vec![],
                refs_after: vec![],
                remote_effects: vec![],
                touched_remote: false,
                undoes: None,
                pending_plan: None,
                remote_branch_deletion_changes: vec![],
                checkpoints: vec![],
            };
            store.save(&rec).unwrap();
            let _guard = OperationGuard {
                record: rec,
                store: store.clone(),
                finalized: false,
            };
            // guard dropped without finalize
        }
        let loaded = store.load(&id).unwrap();
        assert_eq!(loaded.status, OperationStatus::Pending);
    }

    #[test]
    fn mark_touched_remote_before_attempt_retries_after_save_failure() {
        let (_g, store, mut guard) = pending_guard(make_record(OperationKind::Sync, now_ms()));
        let tmp_path = block_next_save(&store, guard.id());

        assert!(guard.mark_touched_remote_before_attempt().is_err());
        assert!(!guard.record.touched_remote);
        assert!(!store.load(guard.id()).unwrap().touched_remote);

        fs::remove_dir(tmp_path).unwrap();
        guard.mark_touched_remote_before_attempt().unwrap();
        assert!(guard.record.touched_remote);
        assert!(store.load(guard.id()).unwrap().touched_remote);
    }

    #[test]
    fn failed_best_effort_mark_does_not_skip_durable_barrier() {
        let (_g, store, mut guard) = pending_guard(make_record(OperationKind::Sync, now_ms()));
        let tmp_path = block_next_save(&store, guard.id());

        guard.mark_touched_remote();
        assert!(!guard.record.touched_remote);
        assert!(!store.load(guard.id()).unwrap().touched_remote);

        fs::remove_dir(tmp_path).unwrap();
        guard.mark_touched_remote_before_attempt().unwrap();
        assert!(guard.record.touched_remote);
        assert!(store.load(guard.id()).unwrap().touched_remote);
    }

    #[test]
    fn failed_best_effort_remote_effect_does_not_skip_durable_barrier() {
        let (_g, store, mut guard) = pending_guard(make_record(OperationKind::Sync, now_ms()));
        let effect = RemoteEffect::Pushed {
            remote: "origin".into(),
            branch: "user/feature".into(),
            force: false,
        };
        let tmp_path = block_next_save(&store, guard.id());

        guard.record_remote_effect(effect.clone());
        assert!(!store.load(guard.id()).unwrap().touched_remote);

        fs::remove_dir(tmp_path).unwrap();
        guard.mark_touched_remote_before_attempt().unwrap();
        let persisted = store.load(guard.id()).unwrap();
        assert!(
            persisted.touched_remote,
            "barrier returned Ok while disk remained untouched (live touched_remote={})",
            guard.record.touched_remote
        );
        assert!(persisted.remote_effects.is_empty());

        guard.record_remote_effect(effect.clone());
        assert_eq!(guard.record.remote_effects, vec![effect.clone()]);
        let persisted = store.load(guard.id()).unwrap();
        assert_eq!(persisted.remote_effects, vec![effect]);
        assert!(persisted.touched_remote);
    }

    #[test]
    fn record_remote_effect_durable_retries_without_duplication_after_save_failure() {
        let (_g, store, mut guard) = pending_guard(make_record(OperationKind::Sync, now_ms()));
        let effect = RemoteEffect::Pushed {
            remote: "origin".into(),
            branch: "user/feature".into(),
            force: false,
        };
        let tmp_path = block_next_save(&store, guard.id());

        assert!(guard.record_remote_effect_durable(effect.clone()).is_err());
        assert!(guard.record.remote_effects.is_empty());
        assert!(!guard.record.touched_remote);
        let persisted = store.load(guard.id()).unwrap();
        assert!(persisted.remote_effects.is_empty());
        assert!(!persisted.touched_remote);

        fs::remove_dir(tmp_path).unwrap();
        guard.record_remote_effect_durable(effect.clone()).unwrap();
        assert_eq!(guard.record.remote_effects, vec![effect.clone()]);
        assert!(guard.record.touched_remote);
        let persisted = store.load(guard.id()).unwrap();
        assert_eq!(persisted.remote_effects, vec![effect]);
        assert!(persisted.touched_remote);
    }

    #[test]
    fn set_remote_branch_deletion_changes_retries_after_save_failure() {
        let old_changes = vec![RemoteBranchDeletionChange {
            remote: "origin".into(),
            branch: "old-branch".into(),
            before: None,
            after: None,
        }];
        let requested_changes = vec![
            RemoteBranchDeletionChange {
                remote: "origin".into(),
                branch: "feature-a".into(),
                before: None,
                after: None,
            },
            RemoteBranchDeletionChange {
                remote: "upstream".into(),
                branch: "feature-b".into(),
                before: None,
                after: None,
            },
        ];
        let mut record = make_record(OperationKind::Undo, now_ms());
        record.remote_branch_deletion_changes = old_changes.clone();
        let (_g, store, mut guard) = pending_guard(record);
        let tmp_path = block_next_save(&store, guard.id());

        assert!(guard
            .set_remote_branch_deletion_changes(requested_changes.clone())
            .is_err());
        assert_eq!(guard.record.remote_branch_deletion_changes, old_changes);
        assert_eq!(
            store
                .load(guard.id())
                .unwrap()
                .remote_branch_deletion_changes,
            old_changes
        );

        fs::remove_dir(tmp_path).unwrap();
        guard
            .set_remote_branch_deletion_changes(requested_changes.clone())
            .unwrap();
        assert_eq!(
            guard.record.remote_branch_deletion_changes,
            requested_changes
        );
        assert_eq!(
            store
                .load(guard.id())
                .unwrap()
                .remote_branch_deletion_changes,
            requested_changes
        );
    }

    // -- sweep ---------------------------------------------------------------

    #[test]
    fn sweep_promotes_stale_pending_to_interrupted() {
        let (_g, gg_dir) = tmp_gg_dir();
        let store = OperationStore::new(&gg_dir);
        let mut stale = make_record(OperationKind::Nav, 1_000);
        stale.status = OperationStatus::Pending;
        stale.id = format!("op_{:013}_stalestalestalestalestalestalex", 1_000u64);
        let mut fresh = make_record(OperationKind::Nav, 100_000_000);
        fresh.status = OperationStatus::Pending;
        fresh.id = format!("op_{:013}_freshfreshfreshfreshfreshfreshff", 100_000_000u64);
        store.save(&stale).unwrap();
        store.save(&fresh).unwrap();

        store.sweep_pending(100_000_000 + 5_000);

        let stale_loaded = store.load(&stale.id).unwrap();
        let fresh_loaded = store.load(&fresh.id).unwrap();
        assert_eq!(stale_loaded.status, OperationStatus::Interrupted);
        assert_eq!(fresh_loaded.status, OperationStatus::Pending);
    }

    #[test]
    fn interrupted_rebase_marker_is_scoped_to_worktree_git_dir() {
        let parent = tempfile::tempdir().unwrap();
        let repo_path = parent.path().join("repo");
        let worktree_path = parent.path().join("linked");
        let repo = Repository::init(&repo_path).unwrap();
        let sig = git2::Signature::now("gg-test", "gg@test").unwrap();
        let tree_oid = repo.index().unwrap().write_tree().unwrap();
        let tree = repo.find_tree(tree_oid).unwrap();
        let commit_oid = repo
            .commit(Some("HEAD"), &sig, &sig, "init", &tree, &[])
            .unwrap();
        let commit = repo.find_commit(commit_oid).unwrap();
        repo.branch("linked-branch", &commit, true).unwrap();

        let status = std::process::Command::new("git")
            .args([
                "-C",
                repo_path.to_str().unwrap(),
                "worktree",
                "add",
                worktree_path.to_str().unwrap(),
                "linked-branch",
            ])
            .status()
            .unwrap();
        assert!(status.success());
        let worktree_repo = Repository::open(&worktree_path).unwrap();

        let gg_dir = crate::git::gg_dir(&repo);
        let store = OperationStore::new(&gg_dir);
        let mut main_record = make_record(OperationKind::Rebase, 11);
        let mut worktree_record = make_record(OperationKind::Restack, 12);
        main_record.status = OperationStatus::Pending;
        worktree_record.status = OperationStatus::Pending;
        store.save(&main_record).unwrap();
        store.save(&worktree_record).unwrap();

        write_rebase_state(&repo, "refs/heads/main", "aaaaaaaa", "bbbbbbbb");
        write_rebase_state(
            &worktree_repo,
            "refs/heads/linked-branch",
            "cccccccc",
            "dddddddd",
        );

        remember_interrupted_rebase_operation(&repo, &main_record.id).unwrap();
        remember_interrupted_rebase_operation(&worktree_repo, &worktree_record.id).unwrap();

        let main_marker = interrupted_rebase_marker_path(&repo);
        let worktree_marker = interrupted_rebase_marker_path(&worktree_repo);
        assert_ne!(main_marker, worktree_marker);
        assert!(main_marker.exists());
        assert!(worktree_marker.exists());

        let loaded_main = interrupted_rebase_operation(&repo).unwrap().unwrap();
        let loaded_worktree = interrupted_rebase_operation(&worktree_repo)
            .unwrap()
            .unwrap();
        assert_eq!(loaded_main.id, main_record.id);
        assert_eq!(loaded_worktree.id, worktree_record.id);
    }

    fn write_rebase_state(repo: &Repository, head_name: &str, orig_head: &str, onto: &str) {
        let rebase_dir = repo.path().join("rebase-merge");
        fs::create_dir_all(&rebase_dir).unwrap();
        fs::write(rebase_dir.join("head-name"), head_name).unwrap();
        fs::write(rebase_dir.join("orig-head"), orig_head).unwrap();
        fs::write(rebase_dir.join("onto"), onto).unwrap();
    }

    // -- directory-entry durability ------------------------------------------

    fn init_empty_repo() -> (tempfile::TempDir, Repository) {
        let dir = tempfile::tempdir().unwrap();
        let repo = Repository::init(dir.path()).unwrap();
        (dir, repo)
    }

    #[test]
    fn first_record_save_syncs_each_new_directory_entry() {
        let (dir, gg_dir) = tmp_gg_dir();
        let store = OperationStore::new(&gg_dir);
        let recorder = SyncRecorder::default();

        let outcome = store
            .save_with_outcome(&make_record(OperationKind::Drop, 1), &mut |p| {
                recorder.sync(p)
            })
            .unwrap();

        assert!(matches!(outcome, ReplaceOutcome::Durable));
        assert_eq!(
            recorder.synced(),
            vec![
                dir.path().to_path_buf(),
                gg_dir.clone(),
                gg_dir.join("operations"),
            ]
        );
    }

    #[test]
    fn record_save_fails_before_replacement_when_operations_dir_cannot_sync() {
        let (dir, gg_dir) = tmp_gg_dir();
        fs::create_dir_all(&gg_dir).unwrap();
        let store = OperationStore::new(&gg_dir);
        let record = make_record(OperationKind::Drop, 1);
        let failing = SyncRecorder::failing_on(&[&gg_dir]);

        let result = store.save_with_outcome(&record, &mut |p| failing.sync(p));

        assert!(matches!(result, Err(GgError::Io(_))));
        assert!(!gg_dir.join("operations").exists());
        assert!(dir.path().join("gg").is_dir());
    }

    #[test]
    fn record_save_reports_replaced_but_directory_sync_failed() {
        let (_dir, gg_dir) = tmp_gg_dir();
        let store = OperationStore::new(&gg_dir);
        let ops_dir = gg_dir.join("operations");
        fs::create_dir_all(&ops_dir).unwrap();
        let record = make_record(OperationKind::Drop, 1);
        let failing = SyncRecorder::failing_on(&[&ops_dir]);

        let outcome = store
            .save_with_outcome(&record, &mut |p| failing.sync(p))
            .unwrap();

        assert!(matches!(
            outcome,
            ReplaceOutcome::ReplacedButDirectorySyncFailed(_)
        ));
        assert_eq!(store.load(&record.id).unwrap().id, record.id);
    }

    #[test]
    fn guard_update_keeps_memory_aligned_when_directory_sync_fails_after_replace() {
        let (_dir, store, mut guard) = pending_guard(make_record(OperationKind::Sync, 1));
        let ops_dir = store.operations_dir.clone();
        let failing = SyncRecorder::failing_on(&[&ops_dir]);

        let result = guard
            .update_record_with_sync(|record| record.touched_remote = true, &mut |p| {
                failing.sync(p)
            });

        assert!(matches!(result, Err(GgError::DurabilityCheckpoint(_))));
        assert!(guard.record.touched_remote);
        assert!(store.load(guard.id()).unwrap().touched_remote);
    }

    #[test]
    fn marker_write_syncs_git_dir_and_marker_dir() {
        let (_dir, repo) = init_empty_repo();
        let marker_dir = repo.path().join("gg");
        let recorder = SyncRecorder::default();

        remember_interrupted_rebase_operation_with_sync(
            &repo,
            &make_record(OperationKind::Rebase, 1).id,
            &mut |p| recorder.sync(p),
        )
        .unwrap();

        let git_dir = marker_dir.parent().unwrap().to_path_buf();
        assert_eq!(recorder.synced(), vec![git_dir, marker_dir]);
        assert!(interrupted_rebase_marker_path(&repo).exists());
    }

    #[test]
    fn marker_write_fails_before_rename_when_marker_dir_creation_cannot_sync() {
        let (_dir, repo) = init_empty_repo();
        let failing = SyncRecorder::failing_on(&[repo.path()]);

        let result = remember_interrupted_rebase_operation_with_sync(
            &repo,
            &make_record(OperationKind::Rebase, 1).id,
            &mut |p| failing.sync(p),
        );

        assert!(matches!(result, Err(GgError::Io(_))));
        assert!(!repo.path().join("gg").exists());
    }

    #[test]
    fn marker_rename_reports_replaced_but_directory_sync_failed() {
        let (_dir, repo) = init_empty_repo();
        let marker_dir = repo.path().join("gg");
        fs::create_dir_all(&marker_dir).unwrap();
        let failing = SyncRecorder::failing_on(&[&marker_dir]);

        let result = remember_interrupted_rebase_operation_with_sync(
            &repo,
            &make_record(OperationKind::Rebase, 1).id,
            &mut |p| failing.sync(p),
        );

        assert!(matches!(result, Err(GgError::DurabilityCheckpoint(_))));
        assert!(interrupted_rebase_marker_path(&repo).exists());
    }

    #[test]
    fn stale_marker_is_cleared_but_inconsistent_live_marker_fails_closed() {
        let (_dir, repo) = init_empty_repo();
        let id = make_record(OperationKind::Rebase, 1).id;
        // Written with no rebase in progress: stale once read.
        remember_interrupted_rebase_operation(&repo, &id).unwrap();
        assert!(interrupted_rebase_marker_is_stale(&repo));
        assert!(matches!(
            inspect_interrupted_rebase_operation(&repo),
            Err(GgError::InterruptedRebaseEvidence { .. })
        ));
        assert!(interrupted_rebase_operation(&repo).unwrap().is_none());
        assert!(!interrupted_rebase_marker_path(&repo).exists());

        // A rebase in progress that the marker does not describe still fails
        // closed and keeps the marker.
        fs::write(interrupted_rebase_marker_path(&repo), b"{not json").unwrap();
        fs::create_dir_all(repo.path().join("rebase-merge")).unwrap();
        assert!(!interrupted_rebase_marker_is_stale(&repo));
        assert!(matches!(
            interrupted_rebase_operation(&repo),
            Err(GgError::InterruptedRebaseEvidence { .. })
        ));
        assert!(interrupted_rebase_marker_path(&repo).exists());
    }

    #[test]
    fn marker_removal_syncs_marker_dir() {
        let (_dir, repo) = init_empty_repo();
        let id = make_record(OperationKind::Rebase, 1).id;
        remember_interrupted_rebase_operation(&repo, &id).unwrap();
        let marker_dir = repo.path().join("gg");
        let recorder = SyncRecorder::default();

        clear_interrupted_rebase_operation_with_sync(&repo, &mut |p| recorder.sync(p)).unwrap();

        assert_eq!(recorder.synced(), vec![marker_dir]);
        assert!(!interrupted_rebase_marker_path(&repo).exists());
    }

    #[test]
    fn marker_removal_reports_removed_but_directory_sync_failed() {
        let (_dir, repo) = init_empty_repo();
        let id = make_record(OperationKind::Rebase, 1).id;
        remember_interrupted_rebase_operation(&repo, &id).unwrap();
        let marker_dir = repo.path().join("gg");
        let failing = SyncRecorder::failing_on(&[&marker_dir]);

        let result = clear_interrupted_rebase_operation_with_sync(&repo, &mut |p| failing.sync(p));

        assert!(matches!(result, Err(GgError::DurabilityCheckpoint(_))));
        assert!(!interrupted_rebase_marker_path(&repo).exists());

        // Retrying the removal re-syncs the directory and succeeds.
        let recorder = SyncRecorder::default();
        clear_interrupted_rebase_operation_with_sync(&repo, &mut |p| recorder.sync(p)).unwrap();
        assert_eq!(recorder.synced(), vec![marker_dir]);
    }

    #[test]
    fn sweep_never_errors_when_dir_missing() {
        let (_g, gg_dir) = tmp_gg_dir();
        let store = OperationStore::new(&gg_dir);
        store.sweep_pending(now_ms()); // must not panic
    }
}

#[cfg(test)]
mod snapshot_tests {
    use super::*;
    use crate::config::Config;
    use git2::Repository;

    fn init_repo_with_branches(prefix: &str, branches: &[&str]) -> (tempfile::TempDir, Repository) {
        let dir = tempfile::tempdir().unwrap();
        // Use an explicit, non-conflicting initial branch so the test can freely
        // create branches named main/master/trunk without the HEAD-branch clash
        // (init.defaultBranch varies across systems).
        let mut opts = git2::RepositoryInitOptions::new();
        opts.initial_head("gg-test-base");
        let repo = Repository::init_opts(dir.path(), &opts).unwrap();
        {
            let sig = git2::Signature::now("gg-test", "gg@test").unwrap();
            let tree_oid = {
                let mut idx = repo.index().unwrap();
                idx.write_tree().unwrap()
            };
            let tree = repo.find_tree(tree_oid).unwrap();
            let commit_oid = repo
                .commit(Some("HEAD"), &sig, &sig, "init", &tree, &[])
                .unwrap();
            let commit = repo.find_commit(commit_oid).unwrap();
            for name in branches {
                let fq: String = if name.contains('/') {
                    format!("{prefix}/{name}")
                } else {
                    (*name).to_string()
                };
                repo.branch(&fq, &commit, true).unwrap();
            }
        }
        (dir, repo)
    }

    fn config_with_username(username: &str) -> Config {
        let mut c = Config::default();
        c.defaults.branch_username = Some(username.to_string());
        c
    }

    #[test]
    fn all_user_branches_filters_by_username_prefix() {
        let (_g, repo) = init_repo_with_branches("nacho", &["main", "x/1", "x/2", "other/mine"]);
        let cfg = config_with_username("nacho");
        let snaps = snapshot_refs(&repo, &cfg, SnapshotScope::AllUserBranches).unwrap();
        let names: Vec<&str> = snaps.iter().map(|s| s.name.as_str()).collect();
        assert!(names.contains(&"refs/heads/nacho/x/1"));
        assert!(names.contains(&"refs/heads/nacho/x/2"));
        assert!(!names.contains(&"refs/heads/main"));
        assert!(!names.contains(&"refs/heads/other/mine"));
    }

    #[test]
    fn all_user_branches_excludes_main_master_trunk() {
        // `init_repo_with_branches` creates trunk/main alongside whatever
        // the default branch is. We only verify the filter: no trunk name
        // should ever land in the snapshot.
        let (_g, repo) = init_repo_with_branches("nacho", &["trunk", "main"]);
        let cfg = config_with_username("nacho");
        let snaps = snapshot_refs(&repo, &cfg, SnapshotScope::AllUserBranches).unwrap();
        assert!(!snaps.iter().any(|s| s.name == "refs/heads/main"));
        assert!(!snaps.iter().any(|s| s.name == "refs/heads/master"));
        assert!(!snaps.iter().any(|s| s.name == "refs/heads/trunk"));
    }

    #[test]
    fn snapshot_captures_head_symbolic_ref() {
        let (_g, repo) = init_repo_with_branches("nacho", &["x/1"]);
        let cfg = config_with_username("nacho");
        let snaps = snapshot_refs(&repo, &cfg, SnapshotScope::AllUserBranches).unwrap();
        let head = snaps
            .iter()
            .find(|s| s.is_head)
            .expect("HEAD should be captured");
        assert!(head.head_symbolic.is_some(), "expected symbolic HEAD");
    }
}

#[cfg(test)]
mod undo_tests {
    use super::*;
    use crate::config::Config;
    use git2::Repository;

    fn setup_repo_with_two_commits() -> (tempfile::TempDir, Repository, git2::Oid, git2::Oid) {
        let dir = tempfile::tempdir().unwrap();
        let repo = Repository::init(dir.path()).unwrap();
        let sig = git2::Signature::now("t", "t@t").unwrap();
        let (c1, c2) = {
            let tree_oid = repo.index().unwrap().write_tree().unwrap();
            let tree = repo.find_tree(tree_oid).unwrap();
            let c1 = repo
                .commit(Some("HEAD"), &sig, &sig, "c1", &tree, &[])
                .unwrap();
            let c1_commit = repo.find_commit(c1).unwrap();
            let c2 = repo
                .commit(Some("HEAD"), &sig, &sig, "c2", &tree, &[&c1_commit])
                .unwrap();
            (c1, c2)
        };
        (dir, repo, c1, c2)
    }

    fn cfg_user(u: &str) -> Config {
        let mut c = Config::default();
        c.defaults.branch_username = Some(u.into());
        c
    }

    #[test]
    fn run_undo_restores_branch_to_prior_oid() {
        let (_dir, repo, c1, c2) = setup_repo_with_two_commits();
        let c1_commit = repo.find_commit(c1).unwrap();
        repo.branch("nacho/feat/1", &c1_commit, true).unwrap();

        let gg_dir = crate::git::gg_dir(&repo);
        let store = OperationStore::new(&gg_dir);

        let rec = OperationRecord {
            id: new_id(),
            schema_version: SCHEMA_VERSION,
            kind: OperationKind::Squash,
            status: OperationStatus::Committed,
            created_at_ms: now_ms(),
            args: vec![],
            stack_name: None,
            refs_before: vec![RefSnapshot {
                name: "refs/heads/nacho/feat/1".into(),
                target: Some(c1.to_string()),
                is_head: false,
                head_symbolic: None,
            }],
            refs_after: vec![RefSnapshot {
                name: "refs/heads/nacho/feat/1".into(),
                target: Some(c2.to_string()),
                is_head: false,
                head_symbolic: None,
            }],
            remote_effects: vec![],
            touched_remote: false,
            undoes: None,
            pending_plan: None,
            remote_branch_deletion_changes: vec![],
            checkpoints: vec![],
        };
        store.save(&rec).unwrap();

        repo.reference("refs/heads/nacho/feat/1", c2, true, "test setup")
            .unwrap();

        let mut config = cfg_user("nacho");
        let outcome = run_undo(
            &repo,
            &mut config,
            UndoOptions {
                operation_id: Some(rec.id.clone()),
                json: false,
            },
            None,
        )
        .unwrap();

        assert!(matches!(outcome, UndoOutcome::Succeeded(_)));
        let restored = repo.find_reference("refs/heads/nacho/feat/1").unwrap();
        assert_eq!(restored.target().unwrap(), c1);
    }

    #[test]
    fn run_undo_refuses_drop_while_remote_deletion_is_uncertain() {
        let (_dir, repo, _c1, _c2) = setup_repo_with_two_commits();
        let gg_dir = crate::git::gg_dir(&repo);
        let store = OperationStore::new(&gg_dir);
        let mut rec = OperationRecord {
            id: new_id(),
            schema_version: SCHEMA_VERSION,
            kind: OperationKind::Drop,
            status: OperationStatus::Committed,
            created_at_ms: now_ms(),
            args: vec!["drop".into()],
            stack_name: Some("uncertain".into()),
            refs_before: vec![],
            refs_after: vec![],
            remote_effects: vec![],
            touched_remote: false,
            undoes: None,
            pending_plan: None,
            remote_branch_deletion_changes: vec![],
            checkpoints: vec![],
        };
        let intent = crate::config::PendingRemoteBranchDeletion {
            remote: "origin".into(),
            branch: "nacho/uncertain--c-1111111".into(),
            expected_oid: "1111111111111111111111111111111111111111".into(),
            source_operation_id: rec.id.clone(),
            gitlab_land_authorization: None,
            landed_review: None,
            landed_entry_oid: None,
            state: crate::config::RemoteBranchDeletionState::Deleting,
        };
        rec.remote_branch_deletion_changes = vec![RemoteBranchDeletionChange {
            remote: intent.remote.clone(),
            branch: intent.branch.clone(),
            before: None,
            after: Some(intent.clone()),
        }];
        store.save(&rec).unwrap();

        let mut config = cfg_user("nacho");
        config.push_remote_deletion(&intent);
        let outcome = run_undo(
            &repo,
            &mut config,
            UndoOptions {
                operation_id: Some(rec.id.clone()),
                json: false,
            },
            None,
        )
        .unwrap();

        assert!(matches!(outcome, UndoOutcome::RefusedStale { .. }));
        assert_eq!(config.remote_deletions(), vec![intent]);
    }

    #[test]
    fn run_undo_refuses_when_ref_moved_since_operation() {
        let (_dir, repo, c1, c2) = setup_repo_with_two_commits();
        let c1_commit = repo.find_commit(c1).unwrap();
        repo.branch("nacho/feat/2", &c1_commit, true).unwrap();

        let gg_dir = crate::git::gg_dir(&repo);
        let store = OperationStore::new(&gg_dir);
        let rec = OperationRecord {
            id: new_id(),
            schema_version: SCHEMA_VERSION,
            kind: OperationKind::Squash,
            status: OperationStatus::Committed,
            created_at_ms: now_ms(),
            args: vec![],
            stack_name: None,
            refs_before: vec![RefSnapshot {
                name: "refs/heads/nacho/feat/2".into(),
                target: Some(c1.to_string()),
                is_head: false,
                head_symbolic: None,
            }],
            refs_after: vec![RefSnapshot {
                name: "refs/heads/nacho/feat/2".into(),
                target: Some(c2.to_string()),
                is_head: false,
                head_symbolic: None,
            }],
            remote_effects: vec![],
            touched_remote: false,
            undoes: None,
            pending_plan: None,
            remote_branch_deletion_changes: vec![],
            checkpoints: vec![],
        };
        store.save(&rec).unwrap();

        // Branch is still at c1 (different from refs_after c2).
        let mut config = cfg_user("nacho");
        let outcome = run_undo(
            &repo,
            &mut config,
            UndoOptions {
                operation_id: Some(rec.id.clone()),
                json: false,
            },
            None,
        )
        .unwrap();
        assert!(matches!(outcome, UndoOutcome::RefusedStale { .. }));
    }

    #[test]
    fn run_undo_refuses_remote_touched_op() {
        let (_dir, repo, _c1, _c2) = setup_repo_with_two_commits();
        let gg_dir = crate::git::gg_dir(&repo);
        let store = OperationStore::new(&gg_dir);
        let rec = OperationRecord {
            id: new_id(),
            schema_version: SCHEMA_VERSION,
            kind: OperationKind::Sync,
            status: OperationStatus::Committed,
            created_at_ms: now_ms(),
            args: vec!["sync".into()],
            stack_name: None,
            refs_before: vec![],
            refs_after: vec![],
            remote_effects: vec![RemoteEffect::Pushed {
                remote: "origin".into(),
                branch: "nacho/x/1".into(),
                force: false,
            }],
            touched_remote: true,
            undoes: None,
            pending_plan: None,
            remote_branch_deletion_changes: vec![],
            checkpoints: vec![],
        };
        store.save(&rec).unwrap();
        let mut config = cfg_user("nacho");
        let out = run_undo(
            &repo,
            &mut config,
            UndoOptions {
                operation_id: Some(rec.id.clone()),
                json: false,
            },
            None,
        )
        .unwrap();
        assert!(matches!(out, UndoOutcome::RefusedRemote { .. }));
    }

    #[test]
    fn run_undo_refuses_interrupted_op() {
        let (_dir, repo, _c1, _c2) = setup_repo_with_two_commits();
        let gg_dir = crate::git::gg_dir(&repo);
        let store = OperationStore::new(&gg_dir);
        let mut rec = crate::operations::tests::make_record(OperationKind::Drop, now_ms());
        rec.status = OperationStatus::Interrupted;
        store.save(&rec).unwrap();
        let mut config = cfg_user("nacho");
        let out = run_undo(
            &repo,
            &mut config,
            UndoOptions {
                operation_id: Some(rec.id.clone()),
                json: false,
            },
            None,
        )
        .unwrap();
        assert!(matches!(out, UndoOutcome::RefusedInterrupted(_)));
    }

    /// Plain undo skips a local Land segment whose refs moved and a proven
    /// no-op record, and reverses the newest earlier local operation.
    #[test]
    fn run_undo_plain_skips_land_segments_and_noop_records() {
        let (_dir, repo, c1, c2) = setup_repo_with_two_commits();
        let store = OperationStore::new(&crate::git::gg_dir(&repo));
        let snap = |name: &str, oid: git2::Oid| RefSnapshot {
            name: format!("refs/heads/nacho/{name}"),
            target: Some(oid.to_string()),
            is_head: false,
            head_symbolic: None,
        };
        let mut records = Vec::new();
        for (ts, kind, name) in [
            (1, OperationKind::Squash, "feat"),
            (2, OperationKind::Land, "land"),
            (3, OperationKind::Sync, "noop"),
        ] {
            let mut rec = crate::operations::tests::make_record(kind, ts);
            let after = if name == "noop" { c1 } else { c2 };
            rec.refs_before = vec![snap(name, c1)];
            rec.refs_after = vec![snap(name, after)];
            repo.reference(&rec.refs_after[0].name, after, true, "setup")
                .unwrap();
            store.save(&rec).unwrap();
            records.push(rec);
        }
        let mut config = cfg_user("nacho");
        let opts = UndoOptions {
            operation_id: None,
            json: false,
        };
        let out = run_undo(&repo, &mut config, opts, None).unwrap();
        let UndoOutcome::Succeeded(target) = out else {
            panic!("plain undo must reverse the squash: {out:?}");
        };
        assert_eq!(target.id, records[0].id);
        let oid = |name: &str| repo.refname_to_id(&format!("refs/heads/nacho/{name}"));
        assert_eq!(oid("feat").unwrap(), c1);
        assert_eq!(oid("land").unwrap(), c2);
        assert!(!records[1].is_undoable_locally());
    }
}

#[cfg(test)]
mod checkpoint_tests {
    use super::*;
    use crate::config::Config;
    use git2::Repository;

    fn repo_with_user_branch() -> (tempfile::TempDir, Repository, Config) {
        let dir = tempfile::tempdir().unwrap();
        let repo = Repository::init(dir.path()).unwrap();
        {
            let sig = git2::Signature::now("t", "t@t").unwrap();
            let tree = repo
                .find_tree(repo.index().unwrap().write_tree().unwrap())
                .unwrap();
            let commit = repo
                .commit(Some("HEAD"), &sig, &sig, "c1", &tree, &[])
                .unwrap();
            repo.branch("nacho/feat", &repo.find_commit(commit).unwrap(), true)
                .unwrap();
        }
        let mut config = Config::default();
        config.defaults.branch_username = Some("nacho".into());
        (dir, repo, config)
    }

    fn begin(repo: &Repository, config: &Config, args: &[&str]) -> OperationGuard {
        crate::git::begin_recorded_op(
            repo,
            config,
            OperationKind::Sync,
            args.iter().map(|arg| arg.to_string()).collect(),
            None,
            SnapshotScope::AllUserBranches,
        )
        .unwrap()
    }

    fn pushed() -> RemoteEffect {
        RemoteEffect::Pushed {
            remote: "origin".into(),
            branch: "nacho/feat--c-1".into(),
            force: false,
        }
    }

    fn records(repo: &Repository) -> Vec<OperationRecord> {
        list(repo, usize::MAX).unwrap()
    }

    #[test]
    fn invocation_writes_one_record_with_a_checkpoint_per_segment() {
        let (_dir, repo, config) = repo_with_user_branch();
        let _invocation = begin_invocation();

        let mut push = begin(&repo, &config, &["sync"]);
        push.mark_touched_remote_before_attempt().unwrap();
        push.record_remote_effect_durable(pushed()).unwrap();
        let id = push.id().to_string();
        push.finalize_with_scope(
            &repo,
            &config,
            SnapshotScope::AllUserBranches,
            vec![pushed()],
            true,
        )
        .unwrap();

        let local = begin(&repo, &config, &["sync"]);
        assert_eq!(
            local.id(),
            id,
            "a later segment joins the invocation record"
        );
        local
            .finalize_with_scope(
                &repo,
                &config,
                SnapshotScope::AllUserBranches,
                vec![],
                false,
            )
            .unwrap();

        let all = records(&repo);
        assert_eq!(all.len(), 1);
        let record = &all[0];
        assert_eq!(record.status, OperationStatus::Committed);
        assert_eq!(record.schema_version, SCHEMA_VERSION);
        assert_eq!(record.checkpoints.len(), 2);
        assert!(record.checkpoints[0].touched_remote);
        assert_eq!(record.checkpoints[0].remote_effects, vec![pushed()]);
        assert!(!record.checkpoints[1].touched_remote);
        assert!(!record.checkpoints[1].refs_after.is_empty());
        // The top-level fields are the invocation aggregate, so a binary that
        // ignores checkpoints still refuses to undo it locally.
        assert!(record.touched_remote);
        assert_eq!(record.remote_effects, vec![pushed()]);
        assert_eq!(record.refs_after, record.checkpoints[1].refs_after);
        assert!(!record.is_undoable_locally());
        assert!(plain_undo_target(&all).is_none());
    }

    #[test]
    fn checkpoint_closes_the_segment_and_opens_the_next_in_place() {
        let (_dir, repo, config) = repo_with_user_branch();
        let _invocation = begin_invocation();
        let mut guard = begin(&repo, &config, &["clean"]);
        guard.checkpoint(&repo, &config, "remote deletion").unwrap();
        guard.mark_touched_remote_before_attempt().unwrap();

        // The pre-attempt barrier is durable before the attempt.
        let on_disk = OperationStore::new(&crate::git::gg_dir(&repo))
            .load(guard.id())
            .unwrap();
        assert_eq!(on_disk.status, OperationStatus::Pending);
        assert_eq!(on_disk.checkpoints.len(), 2);
        assert_eq!(on_disk.checkpoints[1].label, "remote deletion");
        assert!(!on_disk.checkpoints[0].refs_after.is_empty());
        assert!(on_disk.checkpoints[1].touched_remote);
        assert!(on_disk.touched_remote);
        guard
            .finalize_with_scope(&repo, &config, SnapshotScope::AllUserBranches, vec![], true)
            .unwrap();
        assert_eq!(records(&repo).len(), 1);
    }

    #[test]
    fn clearing_uncertainty_keeps_earlier_checkpoints_remote_state() {
        let (_dir, repo, config) = repo_with_user_branch();
        let _invocation = begin_invocation();
        let mut push = begin(&repo, &config, &["sync"]);
        push.record_remote_effect_durable(pushed()).unwrap();
        push.finalize_with_scope(
            &repo,
            &config,
            SnapshotScope::AllUserBranches,
            vec![pushed()],
            true,
        )
        .unwrap();

        let mut deferred = begin(&repo, &config, &["sync"]);
        deferred.mark_touched_remote_before_attempt().unwrap();
        deferred.clear_touched_remote_before_attempt().unwrap();
        let id = deferred.id().to_string();
        drop(deferred);
        finalize_proven_noop_by_id(&repo, &id).unwrap();

        let record = OperationStore::new(&crate::git::gg_dir(&repo))
            .load(&id)
            .unwrap();
        assert_eq!(record.status, OperationStatus::Committed);
        assert!(!record.checkpoints[1].touched_remote);
        assert!(record.touched_remote, "the earlier push stays recorded");
        assert_eq!(record.remote_effects, vec![pushed()]);
        assert!(!record.is_undoable_locally());
    }

    #[test]
    fn proven_noop_by_id_retracts_only_the_open_checkpoint() {
        let (_dir, repo, config) = repo_with_user_branch();
        let _invocation = begin_invocation();
        let mut push = begin(&repo, &config, &["sync"]);
        push.record_remote_effect_durable(pushed()).unwrap();
        push.finalize_with_scope(
            &repo,
            &config,
            SnapshotScope::AllUserBranches,
            vec![pushed()],
            true,
        )
        .unwrap();
        let mut attempt = begin(&repo, &config, &["sync"]);
        attempt.mark_touched_remote_before_attempt().unwrap();
        let id = attempt.id().to_string();
        drop(attempt);

        finalize_proven_noop_by_id(&repo, &id).unwrap();
        let record = records(&repo).remove(0);
        assert_eq!(record.status, OperationStatus::Committed);
        assert!(!record.checkpoints[1].touched_remote);
        assert_eq!(
            record.checkpoints[1].refs_after,
            record.checkpoints[1].refs_before
        );
        assert!(record.touched_remote);
        assert_eq!(record.remote_effects, vec![pushed()]);
    }

    #[test]
    fn crash_between_checkpoints_leaves_one_interrupted_row() {
        let (_dir, repo, config) = repo_with_user_branch();
        let id = {
            let _invocation = begin_invocation();
            let local = begin(&repo, &config, &["sync"]);
            local
                .finalize_with_scope(
                    &repo,
                    &config,
                    SnapshotScope::AllUserBranches,
                    vec![],
                    false,
                )
                .unwrap();
            let mut attempt = begin(&repo, &config, &["sync"]);
            attempt.mark_touched_remote_before_attempt().unwrap();
            attempt.id().to_string()
            // dropped without finalize: the process "crashed" mid-attempt
        };
        let store = OperationStore::new(&crate::git::gg_dir(&repo));
        store.sweep_pending(now_ms() + PENDING_STALENESS_MS + 1);
        let all = records(&repo);
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].id, id);
        assert_eq!(all[0].status, OperationStatus::Interrupted);
        assert!(all[0].touched_remote);
        assert!(plain_undo_target(&all).is_none());
    }

    #[test]
    fn segments_outside_an_invocation_scope_stay_separate_records() {
        let (_dir, repo, config) = repo_with_user_branch();
        let first = begin(&repo, &config, &["drop"]);
        let first_id = first.id().to_string();
        first
            .finalize_with_scope(
                &repo,
                &config,
                SnapshotScope::AllUserBranches,
                vec![],
                false,
            )
            .unwrap();
        let second = begin(&repo, &config, &["drop"]);
        assert_ne!(second.id(), first_id);
        second
            .finalize_with_scope(
                &repo,
                &config,
                SnapshotScope::AllUserBranches,
                vec![],
                false,
            )
            .unwrap();
        let all = records(&repo);
        assert_eq!(all.len(), 2);
        assert!(all.iter().all(|r| r.checkpoints.is_empty()));
        // A single-step local command is written at the schema v0.10.10 reads.
        assert!(all.iter().all(|r| r.schema_version == BASE_SCHEMA_VERSION));
    }

    fn raw_schema(repo: &Repository, id: &str) -> serde_json::Value {
        let path = crate::git::gg_dir(repo)
            .join("operations")
            .join(format!("{id}.json"));
        serde_json::from_slice::<serde_json::Value>(&fs::read(path).unwrap()).unwrap()
            ["schema_version"]
            .clone()
    }

    #[test]
    fn records_are_written_at_the_lowest_schema_they_need() {
        let (_dir, repo, config) = repo_with_user_branch();
        let _invocation = begin_invocation();

        // One step: a plain record, readable by v0.10.10.
        let only = begin(&repo, &config, &["sync"]);
        let id = only.id().to_string();
        assert_eq!(raw_schema(&repo, &id), BASE_SCHEMA_VERSION);
        only.finalize_with_scope(
            &repo,
            &config,
            SnapshotScope::AllUserBranches,
            vec![],
            false,
        )
        .unwrap();
        let record = OperationStore::new(&crate::git::gg_dir(&repo))
            .load(&id)
            .unwrap();
        assert!(record.checkpoints.is_empty());
        assert_eq!(raw_schema(&repo, &id), BASE_SCHEMA_VERSION);

        // A second step makes it an invocation record with checkpoints.
        let second = begin(&repo, &config, &["sync"]);
        assert_eq!(second.id(), id);
        assert_eq!(raw_schema(&repo, &id), SCHEMA_VERSION);
        second
            .finalize_with_scope(
                &repo,
                &config,
                SnapshotScope::AllUserBranches,
                vec![],
                false,
            )
            .unwrap();
        let record = OperationStore::new(&crate::git::gg_dir(&repo))
            .load(&id)
            .unwrap();
        assert_eq!(record.checkpoints.len(), 2);
        assert_eq!(record.schema_version, SCHEMA_VERSION);
        drop(_invocation);

        // A v0.10.11-only effect variant needs the current schema too.
        let mut retarget = begin(&repo, &config, &["land"]);
        retarget
            .record_remote_effect_durable(RemoteEffect::PrBaseUpdated {
                number: 4,
                base: "main".into(),
            })
            .unwrap();
        assert_eq!(raw_schema(&repo, retarget.id()), SCHEMA_VERSION);
    }

    #[test]
    fn sweep_measures_staleness_from_the_open_checkpoint() {
        let (_dir, gg_dir) = tests::tmp_gg_dir();
        let store = OperationStore::new(&gg_dir);
        let now = now_ms();
        let mut record = tests::make_record(OperationKind::Land, 1);
        record.status = OperationStatus::Pending;
        let step = |created_at_ms| Checkpoint {
            label: "land".into(),
            args: vec![],
            refs_before: vec![],
            refs_after: vec![],
            remote_effects: vec![],
            touched_remote: false,
            created_at_ms,
        };
        // A long Land: the record is old, its open checkpoint just started.
        record.checkpoints = vec![step(1), step(now)];
        store.save(&record).unwrap();
        store.sweep_pending(now + 1);
        assert_eq!(
            store.load(&record.id).unwrap().status,
            OperationStatus::Pending
        );
        store.sweep_pending(now + PENDING_STALENESS_MS + 1);
        assert_eq!(
            store.load(&record.id).unwrap().status,
            OperationStatus::Interrupted
        );
    }

    #[test]
    fn load_segment_selects_the_newest_matching_checkpoint() {
        let (_dir, repo, config) = repo_with_user_branch();
        let _invocation = begin_invocation();
        let mut merge = begin(&repo, &config, &["land", "land:direct_merge", "land:pr=1"]);
        merge.mark_touched_remote_before_attempt().unwrap();
        let id = merge.id().to_string();
        merge
            .finalize_with_scope(&repo, &config, SnapshotScope::AllUserBranches, vec![], true)
            .unwrap();
        let local = begin(&repo, &config, &["land", "land:local_rebase"]);
        local
            .finalize_with_scope(
                &repo,
                &config,
                SnapshotScope::AllUserBranches,
                vec![],
                false,
            )
            .unwrap();

        let store = OperationStore::new(&crate::git::gg_dir(&repo));
        let record = store.load(&id).unwrap();
        assert_eq!(record.args, ["land"], "identity stays on the checkpoint");
        let segment = store
            .load_segment(&id, |args| args.iter().any(|a| a == "land:direct_merge"))
            .unwrap();
        assert!(segment.touched_remote);
        assert!(segment.args.iter().any(|a| a == "land:pr=1"));
        assert!(segment.checkpoints.is_empty());
        let last = store.load_segment(&id, |_| false).unwrap();
        assert!(
            !last.touched_remote,
            "no match falls back to the last segment"
        );
        assert!(last.args.iter().any(|a| a == "land:local_rebase"));
    }
}
