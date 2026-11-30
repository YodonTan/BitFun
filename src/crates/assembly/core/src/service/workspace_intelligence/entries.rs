//! IO half of a human cognition entry (WP2.4).
//!
//! This is the only writer of human-entered cognition content in the tree. It
//! validates through the pure contract, turns one workspace into its storage
//! scope, and commits the entry with the merged entries-plus-cursor transaction the
//! services store already owns. A retirement withdraws one entry under an exact
//! revision expectation.
//!
//! # One submission, one entry
//!
//! A keyed submission is identified by its key, so the ways one user action gets
//! delivered twice — a double click, a retried command, a replayed request — reach
//! one record: the entry id is derived from the storage scope and the trimmed key,
//! and a repeat delivery answers the stored row instead of storing it again. A key
//! reused for another statement or another kind is refused, never overwritten. An
//! unkeyed submission keeps the earlier per-call behavior.
//!
//! # One scope encoder, one partition key
//!
//! The store names a record and filters stored rows by the lowercase-hex SHA-256 of
//! [`WorkspaceControlScope::as_str`], and it derives the stored
//! `workspace_partition` column from that same digest itself. This module therefore
//! supplies no partition key: it hands the scope string to the store, and the
//! round-trip test below pins the agreement by reading the committed row back.
//!
//! # Storage root
//!
//! The store root is [`PathManager::workspace_intelligence_cognition_dir`], the
//! same root [`crate::service::workspace_intelligence::partition::WorkspaceIntelligenceCognition::for_host`]
//! composes, so a row written here is the row that handle reads back.
//!
//! # What this module never does
//!
//! It never creates a partition: a scope with no v2 partition answers
//! [`EntryWriteError::PartitionUnavailable`] and stays absent. It never upgrades a
//! v1 partition, never writes a shared or global record, never derives a scope from
//! a path, and never resolves a model. Blocking store calls cross
//! `tokio::task::spawn_blocking`, so an async caller never blocks its worker.
//!
//! A commitment created here always stores `valid_until_unix_ms = None`, so the
//! injection filter never injects it
//! ([`super::entries_contract::InjectionSkip::CommitmentWithoutValidity`]) until a
//! slice adds a path that writes a time bound.

use log::debug;
use openbitfun_services_core::workspace_intelligence_cognition::{
    EntryRetirement, NewCognitionEntry, StoredCognitionEntry,
    WorkspaceIntelligenceCognitionError, WorkspaceIntelligenceCognitionStore,
};
use sha2::{Digest, Sha256};

use crate::infrastructure::PathManager;

use super::cognition::CognitionState;
use super::entries_contract::{
    kind_code, state_code, validate_human_entry, EntryValidationError, NewHumanEntry,
    ValidatedHumanEntry, AUTHORITY_HUMAN, PARTITION_VISIBILITY,
};
use super::scope::{HostExecutionDomainKey, WorkspaceControlScope};

/// Fixed UUID namespace of the human entry id derivation.
///
/// This is the human entry idempotency namespace: a fixed, arbitrary UUID with no
/// other meaning and no key material. It only separates this derivation from every
/// other digest taken over the same bytes, so an id derived from an idempotency key
/// can never collide with an id derived for another purpose.
const HUMAN_ENTRY_IDEMPOTENCY_NAMESPACE: &str = "0d7f1a52-6b93-8c41-a7e5-2f4b9c1d6e83";

/// What one accepted creation stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HumanEntryReceipt {
    /// Stable identity of the stored record.
    pub(crate) entry_id: String,
    /// Revision the record is stored with.
    pub(crate) revision: i64,
    /// True when this call stored nothing because this exact entry was already
    /// stored, so the receipt describes the earlier record.
    pub(crate) duplicate: bool,
}

/// Why a human entry write was refused.
///
/// `Storage` carries a stable error code and never a path or a stored value, so a
/// caller can log it as-is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum EntryWriteError {
    /// The entry itself is not acceptable.
    Validation(EntryValidationError),
    /// The workspace id or the host key could not form a scope.
    ScopeUnavailable,
    /// This scope has no v2 partition this call may write to.
    PartitionUnavailable,
    /// The stored cursor is not the one the caller observed.
    CursorConflict,
    /// The entry id already exists in this partition.
    DuplicateEntry { entry_id: String },
    /// The idempotency key names a stored entry with another kind or statement.
    IdempotencyConflict { entry_id: String },
    /// The stored revision is not the one the caller observed.
    RevisionConflict { entry_id: String },
    /// This partition holds no entry with that id.
    NotFound { entry_id: String },
    /// The entry exists but is not a human-entered record.
    NotHumanEntry { entry_id: String },
    /// The entry is already in a state a withdrawal cannot leave.
    AlreadyTerminal { entry_id: String },
    /// The store failed with a stable code.
    Storage(&'static str),
}

impl EntryWriteError {
    /// Stable machine-readable code.
    pub(crate) fn as_str(&self) -> &'static str {
        match self {
            Self::Validation(error) => error.as_str(),
            Self::ScopeUnavailable => "scope_unavailable",
            Self::PartitionUnavailable => "partition_unavailable",
            Self::CursorConflict => "cursor_conflict",
            Self::DuplicateEntry { .. } => "duplicate_entry",
            Self::IdempotencyConflict { .. } => "idempotency_conflict",
            Self::RevisionConflict { .. } => "revision_conflict",
            Self::NotFound { .. } => "not_found",
            Self::NotHumanEntry { .. } => "not_human_entry",
            Self::AlreadyTerminal { .. } => "already_terminal",
            Self::Storage(_) => "storage",
        }
    }

    /// Stable failure code, including the store's own code for [`Self::Storage`].
    pub(crate) fn code(&self) -> &'static str {
        match self {
            Self::Storage(code) => code,
            other => other.as_str(),
        }
    }
}

/// Creates one human-entered record in the workspace's own partition.
///
/// The entry is validated first, so a refused statement never reaches storage. The
/// stored record is partition-visible, human-authored, a fact projection of the
/// statement and active, with revision `1` and epoch baseline `1`. The statement is
/// stored verbatim and its digest is derived by the store from those exact bytes.
///
/// # Idempotency
///
/// A keyed submission ([`NewHumanEntry::idempotency_key`]) is identified by its
/// key, not by the call. Its entry id is derived deterministically from the storage
/// scope and the trimmed key ([`derive_idempotent_entry_id`]), so delivering the
/// same submission twice — a double click, a retried command, a replayed request —
/// targets one record. The second delivery stores nothing: it reads the row the
/// first delivery wrote and answers a receipt for it with
/// [`HumanEntryReceipt::duplicate`] set. A key that names a stored entry carrying
/// another kind or another statement is [`EntryWriteError::IdempotencyConflict`],
/// so one key can never silently mean two different entries.
///
/// The duplicate recognition runs before the cursor expectation: a retry may carry
/// the cursor it held before the first delivery or the one it holds after, and both
/// get the same deterministic answer instead of a `cursor_conflict` that only
/// describes the retry's own clock. A retry that is not a duplicate — a fresh
/// submission, or the key's first delivery — is compared with `expected_cursor`
/// exactly, with the same semantics as the store's own cursor advance: a mismatch
/// writes nothing and answers [`EntryWriteError::CursorConflict`].
///
/// An unkeyed submission keeps the earlier behaviour: every accepted call derives a
/// fresh random entry id and stores another record, so two identical unkeyed
/// statements are two entries.
pub(crate) async fn create_human_entry(
    paths: &PathManager,
    host: &HostExecutionDomainKey,
    workspace_id: &str,
    input: NewHumanEntry,
    expected_cursor: Option<&str>,
    now_unix_ms: i64,
) -> Result<HumanEntryReceipt, EntryWriteError> {
    create_human_entry_with_id(
        paths,
        host,
        workspace_id,
        input,
        expected_cursor,
        now_unix_ms,
        None,
    )
    .await
}

/// Creates one human-entered record, optionally with a caller-supplied entry id.
///
/// This is the shared body of [`create_human_entry`]. A supplied id names the
/// record before it exists, which is the only way a test can pin an id; production
/// callers never choose one. Without a supplied id the id is derived from the
/// accepted idempotency key when there is one, and freshly random otherwise. The
/// duplicate recognition below applies to whichever id names the record.
async fn create_human_entry_with_id(
    paths: &PathManager,
    host: &HostExecutionDomainKey,
    workspace_id: &str,
    input: NewHumanEntry,
    expected_cursor: Option<&str>,
    now_unix_ms: i64,
    entry_id: Option<String>,
) -> Result<HumanEntryReceipt, EntryWriteError> {
    let validated = validate_human_entry(&input).map_err(EntryWriteError::Validation)?;
    let scope = WorkspaceControlScope::new(host, workspace_id)
        .ok_or(EntryWriteError::ScopeUnavailable)?;
    let store_scope = scope.as_str();
    let keyed = validated.idempotency_key.is_some();
    let entry_id = match (entry_id, validated.idempotency_key.as_deref()) {
        (Some(entry_id), _) => entry_id,
        (None, Some(key)) => derive_idempotent_entry_id(&store_scope, key),
        (None, None) => uuid::Uuid::new_v4().to_string(),
    };

    // A keyed submission recognizes its own earlier delivery before the store's
    // cursor comparison runs, so a retry answers the same entry whatever cursor it
    // carries.
    let already_stored = if keyed {
        read_entry(paths, &store_scope, &entry_id).await?
    } else {
        None
    };
    if let Some(stored) = already_stored {
        return replay_duplicate(workspace_id, &stored, &validated);
    }

    let entry = new_cognition_entry(&validated, now_unix_ms, entry_id.clone());
    let receipt = match write_entry(
        paths,
        store_scope.clone(),
        expected_cursor.map(str::to_owned),
        entry,
    )
    .await
    {
        Ok(receipt) => receipt,
        // The read above and this commit are separate transactions, so a concurrent
        // delivery of the same key can win the insert between them. That is the same
        // duplicate, observed one moment later: resolve it by the stored row instead
        // of reporting the id it happens to collide with.
        Err(EntryWriteError::DuplicateEntry { .. }) if keyed => {
            let Some(stored) = read_entry(paths, &store_scope, &entry_id).await? else {
                return Err(EntryWriteError::DuplicateEntry {
                    entry_id: entry_id.clone(),
                });
            };
            return replay_duplicate(workspace_id, &stored, &validated);
        }
        Err(other) => return Err(other),
    };

    debug!(
        "Workspace intelligence human entry created: workspace_id={} entry_id={} revision={}",
        workspace_id, receipt.entry_id, receipt.revision
    );
    Ok(receipt)
}

/// Answers the receipt of an entry a keyed submission already stored.
///
/// One keyed submission is one entry, so a stored row carrying the same kind and the
/// same statement bytes is that entry: the receipt describes the stored row, marks
/// itself as the duplicate delivery and writes nothing. A stored row under the same
/// id with another kind or another statement is a key reused for a different entry,
/// which is refused instead of overwriting the first one.
fn replay_duplicate(
    workspace_id: &str,
    stored: &StoredCognitionEntry,
    validated: &ValidatedHumanEntry,
) -> Result<HumanEntryReceipt, EntryWriteError> {
    if stored.kind != kind_code(validated.kind) || stored.statement != validated.statement {
        return Err(EntryWriteError::IdempotencyConflict {
            entry_id: stored.entry_id.clone(),
        });
    }

    debug!(
        "Workspace intelligence human entry replayed: workspace_id={} entry_id={} revision={}",
        workspace_id, stored.entry_id, stored.revision
    );
    Ok(HumanEntryReceipt {
        entry_id: stored.entry_id.clone(),
        revision: stored.revision,
        duplicate: true,
    })
}

/// Derives the entry id of one keyed submission.
///
/// The id is a UUID-shaped digest over the fixed
/// [`HUMAN_ENTRY_IDEMPOTENCY_NAMESPACE`], the storage scope and the trimmed key, so
/// the same submission in the same scope names the same record and two workspaces —
/// or two hosts — never derive the same id from the same key.
///
/// The derivation is SHA-256 with UUID version 8 and RFC 4122 variant bits instead
/// of a name-based UUID v5 for a dependency reason: the workspace's `uuid` feature
/// set is `v4` plus `serde`, and this slice must not widen a shared dependency's
/// feature boundary. `sha2` is already a direct dependency of this crate, so the
/// same namespace-plus-name digest is taken with the hasher the crate already uses.
/// The id is a storage identity only and is never authority-bearing.
fn derive_idempotent_entry_id(store_scope: &str, idempotency_key: &str) -> String {
    let name = format!("{store_scope}\n{idempotency_key}");
    let namespace = uuid::Uuid::parse_str(HUMAN_ENTRY_IDEMPOTENCY_NAMESPACE)
        .expect("the idempotency namespace is a UUID literal");
    let mut hasher = Sha256::new();
    hasher.update(namespace.as_bytes());
    hasher.update(name.as_bytes());
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&hasher.finalize()[..16]);
    // Version 8 (custom, name-derived) and the RFC 4122 variant, so the id stays a
    // well-formed UUID for every reader even though no UUID version function built it.
    bytes[6] = (bytes[6] & 0x0f) | 0x80;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    uuid::Uuid::from_bytes(bytes).to_string()
}

/// Withdraws one human-entered record under an exact revision expectation.
///
/// The record must exist, be human-authored, and still be in a state a withdrawal
/// may leave (`active`, `pending` or `conflict`). The withdrawal stores
/// `withdrawn` and the caller's reason, increments the revision, and rejects a
/// stored revision that is not the expected one, so two callers cannot both
/// withdraw the same observed revision.
///
/// Concurrency safety rests on the second transaction's `expected_revision`
/// compare-and-set, not on the read above it: every writer that changes a record's
/// state bumps its revision, and both the merged commit primitive and this module
/// do, so the checks above can only ever be stale advice. A writer that changed a
/// state without bumping the revision would break that premise.
pub(crate) async fn retire_human_entry(
    paths: &PathManager,
    host: &HostExecutionDomainKey,
    workspace_id: &str,
    entry_id: &str,
    expected_revision: i64,
    reason: &str,
    expected_cursor: Option<&str>,
) -> Result<(), EntryWriteError> {
    let scope = WorkspaceControlScope::new(host, workspace_id)
        .ok_or(EntryWriteError::ScopeUnavailable)?;
    let store_scope = scope.as_str();

    let stored = read_entries(paths, store_scope.clone()).await?;
    let stored = stored.ok_or(EntryWriteError::PartitionUnavailable)?;
    let target = stored
        .iter()
        .find(|entry| entry.entry_id == entry_id)
        .ok_or_else(|| EntryWriteError::NotFound {
            entry_id: entry_id.to_string(),
        })?;
    if target.authority != AUTHORITY_HUMAN {
        return Err(EntryWriteError::NotHumanEntry {
            entry_id: entry_id.to_string(),
        });
    }
    if !matches!(
        target.state.as_str(),
        "active" | "pending" | "conflict"
    ) {
        return Err(EntryWriteError::AlreadyTerminal {
            entry_id: entry_id.to_string(),
        });
    }

    let retirement = EntryRetirement {
        entry_id: entry_id.to_string(),
        expected_revision,
        new_state: state_code(CognitionState::Withdrawn).to_string(),
        reason: Some(reason.to_string()),
    };
    withdraw_entry(
        paths,
        store_scope,
        expected_cursor.map(str::to_owned),
        retirement,
    )
    .await?;

    debug!(
        "Workspace intelligence human entry withdrawn: workspace_id={} entry_id={}",
        workspace_id, entry_id
    );
    Ok(())
}

/// The stored record one validated entry becomes.
///
/// It is a fact projection of a human statement, so the category is `fact` and the
/// authority is `human`; the visibility is this partition's own, so no shared scope
/// or authorization is stored. A later slice owns derived records, shared
/// visibility and any validity bound.
fn new_cognition_entry(
    validated: &ValidatedHumanEntry,
    now_unix_ms: i64,
    entry_id: String,
) -> NewCognitionEntry {
    NewCognitionEntry {
        entry_id,
        kind: kind_code(validated.kind).to_string(),
        category: "fact".to_string(),
        authority: AUTHORITY_HUMAN.to_string(),
        state: state_code(CognitionState::Active).to_string(),
        statement: validated.statement.clone(),
        visibility: PARTITION_VISIBILITY.to_string(),
        shared_scope: None,
        shared_authorization: None,
        source_owner: AUTHORITY_HUMAN.to_string(),
        source_resource: validated.source_resource.clone(),
        source_revision: None,
        observed_at_unix_ms: now_unix_ms,
        valid_until_unix_ms: None,
        confidence: None,
        revision: 1,
        epoch: 1,
        supersedes: None,
        invalidated_reason: None,
    }
}

/// Commits one new entry through the store's merged transaction.
async fn write_entry(
    paths: &PathManager,
    store_scope: String,
    expected_cursor: Option<String>,
    entry: NewCognitionEntry,
) -> Result<HumanEntryReceipt, EntryWriteError> {
    let entry_id = entry.entry_id.clone();
    let store = cognition_store(paths);
    let committed = tokio::task::spawn_blocking(move || {
        store.commit_entries_with_cursor(
            &store_scope,
            expected_cursor.as_deref(),
            None,
            &[entry],
            &[],
        )
    })
    .await
    .map_err(|_| EntryWriteError::Storage("blocking_task_failed"))?
    .map_err(|error| map_store_error(error, &entry_id))?;

    debug_assert_eq!(
        committed.committed_entry_ids,
        vec![entry_id.clone()],
        "one committed entry must report the id it was asked to commit"
    );
    Ok(HumanEntryReceipt {
        entry_id,
        revision: 1,
        duplicate: false,
    })
}

/// Commits one withdrawal through the store's merged transaction.
async fn withdraw_entry(
    paths: &PathManager,
    store_scope: String,
    expected_cursor: Option<String>,
    retirement: EntryRetirement,
) -> Result<(), EntryWriteError> {
    let entry_id = retirement.entry_id.clone();
    let store = cognition_store(paths);
    tokio::task::spawn_blocking(move || {
        store.commit_entries_with_cursor(
            &store_scope,
            expected_cursor.as_deref(),
            None,
            &[],
            &[retirement],
        )
    })
    .await
    .map_err(|_| EntryWriteError::Storage("blocking_task_failed"))?
    .map_err(|error| map_store_error(error, &entry_id))?;
    Ok(())
}

/// Reads the stored entries of one scope.
async fn read_entries(
    paths: &PathManager,
    store_scope: String,
) -> Result<Option<Vec<StoredCognitionEntry>>, EntryWriteError> {
    let store = cognition_store(paths);
    tokio::task::spawn_blocking(move || store.read_entries(&store_scope))
        .await
        .map_err(|_| EntryWriteError::Storage("blocking_task_failed"))?
        .map_err(map_read_error)
}

/// Maps one read-only store failure onto the typed entry error.
///
/// The three shapes that carry no content this build may read — no content table, no
/// initialized database, a schema version this build does not support — are one refusal,
/// so a caller cannot mistake "this record holds nothing I can see" for an empty
/// partition. Every other failure keeps the store's own stable code.
fn map_read_error(error: WorkspaceIntelligenceCognitionError) -> EntryWriteError {
    match error {
        WorkspaceIntelligenceCognitionError::ContentTableAbsent { .. }
        | WorkspaceIntelligenceCognitionError::UninitializedDatabase { .. }
        | WorkspaceIntelligenceCognitionError::UnsupportedSchemaVersion { .. } => {
            EntryWriteError::PartitionUnavailable
        }
        other => EntryWriteError::Storage(other.code()),
    }
}

/// Lists the human entries of one scope, withdrawn ones included.
///
/// This is the read-only observation a settings surface renders, so it inherits the
/// module's read path: it never creates a root, a record or a schema, never upgrades a v1
/// record and never writes a cursor or a revision. A scope with no v2 partition answers an
/// empty list because there is nothing stored, while a record whose content this build
/// cannot read answers [`EntryWriteError::PartitionUnavailable`] instead of the same empty
/// list.
///
/// Rows of another authority are dropped here: a derived record belongs to the owner that
/// derived it, and this slice neither shows nor retires it. The caller therefore only ever
/// sees records it may also delete ([`retire_human_entry`] refuses the others).
pub(crate) async fn human_entries(
    paths: &PathManager,
    host: &HostExecutionDomainKey,
    workspace_id: &str,
) -> Result<Vec<StoredCognitionEntry>, EntryWriteError> {
    let scope =
        WorkspaceControlScope::new(host, workspace_id).ok_or(EntryWriteError::ScopeUnavailable)?;
    let stored = read_entries(paths, scope.as_str()).await?;
    Ok(stored
        .unwrap_or_default()
        .into_iter()
        .filter(|entry| entry.authority == AUTHORITY_HUMAN)
        .collect())
}

/// The stored cursor text of one scope's partition.
///
/// A commit compares the stored cursor against the caller's expectation exactly, and
/// `None` means "the stored column is NULL" rather than "do not compare" — so a caller
/// that must retire an entry has to hand back the cursor it observed. This read is that
/// observation: a withdrawal that passed `None` blindly would be refused on every partition
/// whose cursor a pass already advanced, and the store offers no way to skip the
/// comparison. Reading it does not make the withdrawal optimistic: the commit still
/// compares the value it was handed, so a writer that moves the cursor in between makes the
/// withdrawal fail closed.
///
/// A partition this build cannot use answers [`EntryWriteError::PartitionUnavailable`]
/// and nothing is created. A v1 record is readable here (the store observes it), so for
/// that state the refusal comes from the [`retire_human_entry`] that follows, which does
/// require a v2 partition.
///
/// The answer keeps "the column is NULL" and "the column holds text" apart, because the
/// commit compares both states exactly: a caller must hand back the very value it observed,
/// including an absent one.
pub(crate) async fn partition_cursor(
    paths: &PathManager,
    host: &HostExecutionDomainKey,
    workspace_id: &str,
) -> Result<Option<String>, EntryWriteError> {
    let scope =
        WorkspaceControlScope::new(host, workspace_id).ok_or(EntryWriteError::ScopeUnavailable)?;
    let store_scope = scope.as_str();
    let store = cognition_store(paths);
    let state = tokio::task::spawn_blocking(move || store.read(&store_scope))
        .await
        .map_err(|_| EntryWriteError::Storage("blocking_task_failed"))?
        .map_err(map_read_error)?
        .ok_or(EntryWriteError::PartitionUnavailable)?;
    Ok(state.cursor)
}

/// Reads one stored entry of one scope, or `None` when that id is absent.
///
/// It reuses [`read_entries`], so it inherits the same "never create, never upgrade"
/// read: a scope without a readable v2 partition is
/// [`EntryWriteError::PartitionUnavailable`], exactly what a commit to the same scope
/// answers, and the duplicate check therefore never invents a partition.
async fn read_entry(
    paths: &PathManager,
    store_scope: &str,
    entry_id: &str,
) -> Result<Option<StoredCognitionEntry>, EntryWriteError> {
    let stored = read_entries(paths, store_scope.to_string())
        .await?
        .ok_or(EntryWriteError::PartitionUnavailable)?;
    Ok(stored.into_iter().find(|entry| entry.entry_id == entry_id))
}

/// The cognition store over this host's cognition root.
///
/// The root is the one the core cognition handle composes, so a write here and a
/// read through that handle observe the same record.
fn cognition_store(paths: &PathManager) -> WorkspaceIntelligenceCognitionStore {
    WorkspaceIntelligenceCognitionStore::new(paths.workspace_intelligence_cognition_dir())
}

/// Maps one store failure onto the typed entry write error.
fn map_store_error(
    error: WorkspaceIntelligenceCognitionError,
    entry_id: &str,
) -> EntryWriteError {
    match error {
        WorkspaceIntelligenceCognitionError::CursorPartitionUnavailable { .. } => {
            EntryWriteError::PartitionUnavailable
        }
        // Unreachable on the commit path: `commit_entries_with_cursor` answers
        // `CursorPartitionUnavailable` for a v1 record, so a commit never reports a
        // missing content table. It stays mapped so this match remains total.
        WorkspaceIntelligenceCognitionError::ContentTableAbsent { .. } => {
            EntryWriteError::PartitionUnavailable
        }
        WorkspaceIntelligenceCognitionError::UninitializedDatabase { .. } => {
            EntryWriteError::PartitionUnavailable
        }
        WorkspaceIntelligenceCognitionError::UnsupportedSchemaVersion { .. } => {
            EntryWriteError::PartitionUnavailable
        }
        WorkspaceIntelligenceCognitionError::CursorConflict { .. } => {
            EntryWriteError::CursorConflict
        }
        WorkspaceIntelligenceCognitionError::EntryDuplicate { .. } => {
            EntryWriteError::DuplicateEntry {
                entry_id: entry_id.to_string(),
            }
        }
        WorkspaceIntelligenceCognitionError::EntryRevisionConflict { .. } => {
            EntryWriteError::RevisionConflict {
                entry_id: entry_id.to_string(),
            }
        }
        other => EntryWriteError::Storage(other.code()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use openbitfun_services_core::workspace_intelligence_cognition::StoredCognitionEntry;

    use crate::service::workspace_intelligence::cognition::CognitionKind;

    const WORKSPACE_ID: &str = "workspace-entries-a";
    const NOW: i64 = 1_700_000_000_000;

    fn human(statement: &str) -> NewHumanEntry {
        NewHumanEntry {
            kind: CognitionKind::Goal,
            statement: statement.to_string(),
            source_resource: None,
            idempotency_key: None,
        }
    }

    fn keyed(statement: &str, idempotency_key: &str) -> NewHumanEntry {
        NewHumanEntry {
            kind: CognitionKind::Goal,
            statement: statement.to_string(),
            source_resource: None,
            idempotency_key: Some(idempotency_key.to_string()),
        }
    }

    fn host() -> HostExecutionDomainKey {
        HostExecutionDomainKey::new("host-entries-fixture", "local").expect("the fixture host is valid")
    }

    fn paths(root: &std::path::Path) -> PathManager {
        PathManager::with_user_root_for_tests(root.join("user"))
    }

    /// A scope string for the fixture host.
    fn scope_str(workspace_id: &str) -> String {
        WorkspaceControlScope::new(&host(), workspace_id)
            .expect("the fixture scope is valid")
            .as_str()
    }

    /// Creates the v2 partition a write needs and returns the store over it.
    fn partition(paths: &PathManager, workspace_id: &str) -> WorkspaceIntelligenceCognitionStore {
        let store = cognition_store(paths);
        store
            .initialize(&scope_str(workspace_id))
            .expect("the fixture partition must initialize");
        store
    }

    fn stored_entries(
        paths: &PathManager,
        workspace_id: &str,
    ) -> Vec<StoredCognitionEntry> {
        cognition_store(paths)
            .read_entries(&scope_str(workspace_id))
            .expect("the fixture partition is readable")
            .expect("the fixture partition exists")
    }

    async fn create(
        paths: &PathManager,
        statement: &str,
        expected_cursor: Option<&str>,
        entry_id: &str,
    ) -> Result<HumanEntryReceipt, EntryWriteError> {
        create_human_entry_with_id(
            paths,
            &host(),
            WORKSPACE_ID,
            human(statement),
            expected_cursor,
            NOW,
            Some(entry_id.to_string()),
        )
        .await
    }

    /// Submits one keyed entry the way a production surface does: no caller id, so
    /// the id comes from the key.
    async fn submit(
        paths: &PathManager,
        input: NewHumanEntry,
        expected_cursor: Option<&str>,
    ) -> Result<HumanEntryReceipt, EntryWriteError> {
        create_human_entry(paths, &host(), WORKSPACE_ID, input, expected_cursor, NOW).await
    }

    #[tokio::test]
    async fn a_created_entry_is_readable_through_the_store() {
        let root = tempfile::tempdir().expect("temporary root");
        let paths = paths(root.path());
        partition(&paths, WORKSPACE_ID);

        let receipt = create(&paths, "ship the scoped read", None, "entry-1")
            .await
            .expect("the entry is created");

        assert_eq!(receipt.entry_id, "entry-1");
        assert_eq!(receipt.revision, 1);
        assert!(
            !receipt.duplicate,
            "a first delivery of an entry is not a duplicate"
        );
        let stored = stored_entries(&paths, WORKSPACE_ID);
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].entry_id, "entry-1");
        assert_eq!(stored[0].kind, "goal");
        assert_eq!(stored[0].category, "fact");
        assert_eq!(stored[0].authority, "human");
        assert_eq!(stored[0].state, "active");
        assert_eq!(stored[0].visibility, "partition");
        assert_eq!(stored[0].statement, "ship the scoped read");
        assert_eq!(stored[0].revision, 1);
        assert_eq!(stored[0].epoch, 1);
        assert_eq!(stored[0].observed_at_unix_ms, NOW);
        assert_eq!(stored[0].shared_scope, None);
        // Reading one row back through the store is itself the evidence that the
        // stored partition column is the digest the store selects by: the commit
        // writes that column itself, and a row under any other key would be
        // invisible to this read.
        let validated = validate_human_entry(&human("ship the scoped read"))
            .expect("the fixture statement is acceptable");
        assert_eq!(
            stored[0].content_digest, validated.content_digest,
            "the digest the contract derived equals the digest the store stored"
        );
    }

    #[tokio::test]
    async fn a_duplicate_entry_id_is_refused_and_changes_nothing() {
        let root = tempfile::tempdir().expect("temporary root");
        let paths = paths(root.path());
        partition(&paths, WORKSPACE_ID);
        create(&paths, "first", None, "entry-1")
            .await
            .expect("the first entry is created");

        let error = create(&paths, "second", None, "entry-1")
            .await
            .expect_err("a duplicate id is refused");

        assert_eq!(error.code(), "duplicate_entry");
        assert_eq!(
            error,
            EntryWriteError::DuplicateEntry {
                entry_id: "entry-1".to_string()
            }
        );
        let stored = stored_entries(&paths, WORKSPACE_ID);
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].statement, "first", "the first row is untouched");
    }

    #[tokio::test]
    async fn a_repeated_keyed_submission_answers_the_stored_entry_once() {
        let root = tempfile::tempdir().expect("temporary root");
        let paths = paths(root.path());
        partition(&paths, WORKSPACE_ID);

        let first = submit(&paths, keyed("ship it", "submit-1"), None)
            .await
            .expect("the first delivery is stored");
        assert!(!first.duplicate, "the first delivery stored the entry");
        assert_eq!(first.revision, 1);

        let second = submit(&paths, keyed("ship it", "submit-1"), None)
            .await
            .expect("the second delivery is answered, not stored");
        assert!(second.duplicate, "the second delivery reports a duplicate");
        assert_eq!(second.entry_id, first.entry_id);
        assert_eq!(second.revision, first.revision);

        // The key is trimmed, so the same submission written with surrounding
        // whitespace is the same entry.
        let padded = submit(&paths, keyed("ship it", "  submit-1  "), None)
            .await
            .expect("a padded key is the same key");
        assert!(padded.duplicate);
        assert_eq!(padded.entry_id, first.entry_id);

        // A retry that still carries the cursor it held before the first delivery gets
        // the same answer: the duplicate is recognized before the cursor expectation.
        let retried = submit(
            &paths,
            keyed("ship it", "submit-1"),
            Some("cursor-held-before-the-first-delivery"),
        )
        .await
        .expect("a retry answers the entry, not a cursor conflict");
        assert!(retried.duplicate);
        assert_eq!(retried.entry_id, first.entry_id);

        let stored = stored_entries(&paths, WORKSPACE_ID);
        assert_eq!(stored.len(), 1, "three deliveries stored one entry");
        assert_eq!(stored[0].entry_id, first.entry_id);
        assert_eq!(stored[0].statement, "ship it");
        assert_eq!(stored[0].revision, 1);
    }

    #[tokio::test]
    async fn the_same_key_with_another_entry_is_refused_and_keeps_the_first() {
        let root = tempfile::tempdir().expect("temporary root");
        let paths = paths(root.path());
        partition(&paths, WORKSPACE_ID);
        let first = submit(&paths, keyed("first", "submit-2"), None)
            .await
            .expect("the first delivery is stored");

        for (conflicting, why) in [
            (keyed("second", "submit-2"), "another statement"),
            (keyed("first ", "submit-2"), "another statement byte for byte"),
        ] {
            let error = submit(&paths, conflicting, None)
                .await
                .expect_err("one key cannot name two entries");
            assert_eq!(error.code(), "idempotency_conflict", "{why}");
            assert_eq!(
                error,
                EntryWriteError::IdempotencyConflict {
                    entry_id: first.entry_id.clone()
                },
                "{why}"
            );
        }

        let mut another_kind = keyed("first", "submit-2");
        another_kind.kind = CognitionKind::Knowledge;
        let error = submit(&paths, another_kind, None)
            .await
            .expect_err("the kind is part of the key's identity");
        assert_eq!(error.code(), "idempotency_conflict");

        let stored = stored_entries(&paths, WORKSPACE_ID);
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].entry_id, first.entry_id);
        assert_eq!(stored[0].statement, "first", "the first row is untouched");
        assert_eq!(stored[0].kind, "goal");
        assert_eq!(stored[0].revision, 1, "a refused retry bumps no revision");
    }

    #[tokio::test]
    async fn the_same_statement_under_another_key_is_another_entry() {
        let root = tempfile::tempdir().expect("temporary root");
        let paths = paths(root.path());
        partition(&paths, WORKSPACE_ID);

        let first = submit(&paths, keyed("the same words", "submit-3a"), None)
            .await
            .expect("the first key stores an entry");
        let second = submit(&paths, keyed("the same words", "submit-3b"), None)
            .await
            .expect("another key stores another entry");

        assert_ne!(first.entry_id, second.entry_id);
        assert!(!first.duplicate && !second.duplicate);
        assert_eq!(stored_entries(&paths, WORKSPACE_ID).len(), 2);
    }

    #[tokio::test]
    async fn an_unkeyed_submission_stores_a_new_entry_each_time() {
        let root = tempfile::tempdir().expect("temporary root");
        let paths = paths(root.path());
        partition(&paths, WORKSPACE_ID);

        let first = submit(&paths, human("the same words"), None)
            .await
            .expect("the first call stores an entry");
        let second = submit(&paths, human("the same words"), None)
            .await
            .expect("the second call stores another entry");

        assert_ne!(first.entry_id, second.entry_id);
        assert!(!first.duplicate && !second.duplicate);
        assert_eq!(stored_entries(&paths, WORKSPACE_ID).len(), 2);
    }

    #[tokio::test]
    async fn an_unacceptable_key_never_reaches_storage() {
        let root = tempfile::tempdir().expect("temporary root");
        let paths = paths(root.path());
        partition(&paths, WORKSPACE_ID);
        let too_long = "k".repeat(129);

        for (key, code) in [
            ("", "blank_idempotency_key"),
            ("   ", "blank_idempotency_key"),
            (too_long.as_str(), "idempotency_key_too_long"),
            ("has a space", "idempotency_key_invalid_character"),
            ("slash/key", "idempotency_key_invalid_character"),
        ] {
            let error = submit(&paths, keyed("text", key), None)
                .await
                .expect_err("an unacceptable key is refused");
            assert_eq!(error.code(), code, "{key:?}");
            assert!(matches!(error, EntryWriteError::Validation(_)), "{key:?}");
        }

        assert!(stored_entries(&paths, WORKSPACE_ID).is_empty());
    }

    #[test]
    fn a_derived_entry_id_is_uuid_shaped_and_scope_bound() {
        let scope = scope_str(WORKSPACE_ID);
        let derived = derive_idempotent_entry_id(&scope, "submit-1");

        assert_eq!(
            derived,
            derive_idempotent_entry_id(&scope, "submit-1"),
            "the same key in the same scope names the same entry"
        );
        assert_ne!(
            derived,
            derive_idempotent_entry_id(&scope, "submit-2"),
            "another key names another entry"
        );
        assert_ne!(
            derived,
            derive_idempotent_entry_id(&scope_str("workspace-entries-b"), "submit-1"),
            "the scope is part of the key's identity, so two workspaces never collide"
        );

        assert_eq!(derived.len(), 36);
        assert_eq!(derived, derived.to_lowercase(), "the id is lowercase hex");
        let parsed = uuid::Uuid::parse_str(&derived).expect("the derived id is a UUID");
        let bytes = *parsed.as_bytes();
        assert_eq!(bytes[6] >> 4, 8, "the id carries UUID version 8");
        assert_eq!(bytes[8] >> 6, 0b10, "the id carries the RFC 4122 variant");
    }

    #[tokio::test]
    async fn a_cursor_mismatch_writes_no_entry() {
        let root = tempfile::tempdir().expect("temporary root");
        let paths = paths(root.path());
        partition(&paths, WORKSPACE_ID);

        let error = create(&paths, "first", Some("wrong"), "entry-1")
            .await
            .expect_err("the observed cursor does not match");

        assert_eq!(error.code(), "cursor_conflict");
        assert!(stored_entries(&paths, WORKSPACE_ID).is_empty());
    }

    #[tokio::test]
    async fn a_workspace_without_a_partition_is_never_created() {
        let root = tempfile::tempdir().expect("temporary root");
        let paths = paths(root.path());

        let error = create(&paths, "first", None, "entry-1")
            .await
            .expect_err("a missing partition is not created");

        assert_eq!(error.code(), "partition_unavailable");
        assert!(
            !paths.workspace_intelligence_cognition_dir().exists(),
            "a refused write must not create the cognition root or a record"
        );
    }

    #[tokio::test]
    async fn a_refused_statement_never_reaches_storage() {
        let root = tempfile::tempdir().expect("temporary root");
        let paths = paths(root.path());
        partition(&paths, WORKSPACE_ID);

        for (statement, code) in [
            ("", "empty_statement"),
            ("   \t\n ", "whitespace_only_statement"),
        ] {
            let error = create(&paths, statement, None, "entry-1")
                .await
                .expect_err("a blank statement is refused");
            assert_eq!(error.code(), code);
            assert!(matches!(error, EntryWriteError::Validation(_)));
        }

        let too_long = "a".repeat(2001);
        let error = create(&paths, &too_long, None, "entry-2")
            .await
            .expect_err("an over-long statement is refused");
        assert_eq!(error.code(), "statement_too_long");
        assert!(stored_entries(&paths, WORKSPACE_ID).is_empty());
    }

    #[tokio::test]
    async fn a_blank_workspace_id_has_no_scope() {
        let root = tempfile::tempdir().expect("temporary root");
        let paths = paths(root.path());

        let error = create_human_entry(
            &paths,
            &host(),
            "   ",
            human("text"),
            None,
            NOW,
        )
        .await
        .expect_err("a blank workspace id has no scope");

        assert_eq!(error, EntryWriteError::ScopeUnavailable);
        assert!(!paths.workspace_intelligence_cognition_dir().exists());
    }

    #[tokio::test]
    async fn retiring_a_human_entry_withdraws_it_and_bumps_the_revision() {
        let root = tempfile::tempdir().expect("temporary root");
        let paths = paths(root.path());
        partition(&paths, WORKSPACE_ID);
        create(&paths, "first", None, "entry-1")
            .await
            .expect("the entry is created");

        retire_human_entry(
            &paths,
            &host(),
            WORKSPACE_ID,
            "entry-1",
            1,
            "no longer true",
            None,
        )
        .await
        .expect("the withdrawal succeeds");

        let stored = stored_entries(&paths, WORKSPACE_ID);
        assert_eq!(stored[0].state, "withdrawn");
        assert_eq!(stored[0].revision, 2);
        assert_eq!(
            stored[0].invalidated_reason.as_deref(),
            Some("no longer true")
        );
        assert_eq!(stored[0].statement, "first", "the statement is untouched");
    }

    #[tokio::test]
    async fn a_derived_entry_is_never_withdrawn_as_a_human_one() {
        let root = tempfile::tempdir().expect("temporary root");
        let paths = paths(root.path());
        let store = partition(&paths, WORKSPACE_ID);
        let scope = scope_str(WORKSPACE_ID);
        let derived = NewCognitionEntry {
            entry_id: "derived-1".to_string(),
            kind: "knowledge".to_string(),
            category: "fact".to_string(),
            authority: "derived".to_string(),
            state: "active".to_string(),
            statement: "derived text".to_string(),
            visibility: "partition".to_string(),
            shared_scope: None,
            shared_authorization: None,
            source_owner: "session".to_string(),
            source_resource: None,
            source_revision: None,
            observed_at_unix_ms: NOW,
            valid_until_unix_ms: None,
            confidence: None,
            revision: 1,
            epoch: 1,
            supersedes: None,
            invalidated_reason: None,
        };
        store
            .commit_entries_with_cursor(&scope, None, None, &[derived], &[])
            .expect("the derived fixture is stored");

        let error = retire_human_entry(&paths, &host(), WORKSPACE_ID, "derived-1", 1, "why", None)
            .await
            .expect_err("a derived entry is not a human entry");

        assert_eq!(error, EntryWriteError::NotHumanEntry {
            entry_id: "derived-1".to_string()
        });
        assert_eq!(stored_entries(&paths, WORKSPACE_ID)[0].state, "active");
    }

    #[tokio::test]
    async fn an_already_withdrawn_entry_is_not_withdrawn_again() {
        let root = tempfile::tempdir().expect("temporary root");
        let paths = paths(root.path());
        partition(&paths, WORKSPACE_ID);
        create(&paths, "first", None, "entry-1")
            .await
            .expect("the entry is created");
        retire_human_entry(&paths, &host(), WORKSPACE_ID, "entry-1", 1, "once", None)
            .await
            .expect("the first withdrawal succeeds");

        let error = retire_human_entry(&paths, &host(), WORKSPACE_ID, "entry-1", 2, "twice", None)
            .await
            .expect_err("a withdrawn entry is terminal");

        assert_eq!(error, EntryWriteError::AlreadyTerminal {
            entry_id: "entry-1".to_string()
        });
    }

    #[tokio::test]
    async fn a_stale_revision_is_refused_and_the_entry_survives() {
        let root = tempfile::tempdir().expect("temporary root");
        let paths = paths(root.path());
        partition(&paths, WORKSPACE_ID);
        create(&paths, "first", None, "entry-1")
            .await
            .expect("the entry is created");

        let error = retire_human_entry(&paths, &host(), WORKSPACE_ID, "entry-1", 7, "why", None)
            .await
            .expect_err("the observed revision is not the stored one");

        assert_eq!(error, EntryWriteError::RevisionConflict {
            entry_id: "entry-1".to_string()
        });
        let stored = stored_entries(&paths, WORKSPACE_ID);
        assert_eq!(stored[0].state, "active");
        assert_eq!(stored[0].revision, 1);
    }

    #[tokio::test]
    async fn an_unknown_entry_id_is_reported_as_missing() {
        let root = tempfile::tempdir().expect("temporary root");
        let paths = paths(root.path());
        partition(&paths, WORKSPACE_ID);

        let error = retire_human_entry(&paths, &host(), WORKSPACE_ID, "absent", 1, "why", None)
            .await
            .expect_err("the entry does not exist");

        assert_eq!(error, EntryWriteError::NotFound {
            entry_id: "absent".to_string()
        });
    }

    #[tokio::test]
    async fn two_workspaces_never_see_each_others_entries() {
        let root = tempfile::tempdir().expect("temporary root");
        let paths = paths(root.path());
        partition(&paths, WORKSPACE_ID);
        partition(&paths, "workspace-entries-b");
        create(&paths, "mine", None, "entry-1")
            .await
            .expect("the entry is created");

        assert!(stored_entries(&paths, "workspace-entries-b").is_empty());
        let error = retire_human_entry(
            &paths,
            &host(),
            "workspace-entries-b",
            "entry-1",
            1,
            "why",
            None,
        )
        .await
        .expect_err("another workspace cannot retire this entry");
        assert_eq!(error, EntryWriteError::NotFound {
            entry_id: "entry-1".to_string()
        });
    }

    #[test]
    fn storage_error_codes_are_stable_without_a_path() {
        assert_eq!(
            EntryWriteError::Storage("corrupt_database").code(),
            "corrupt_database"
        );
        assert_eq!(
            EntryWriteError::Storage("corrupt_database").as_str(),
            "storage"
        );
        assert_eq!(
            EntryWriteError::Validation(EntryValidationError::EmptyStatement).code(),
            "empty_statement"
        );
        assert_eq!(
            EntryWriteError::PartitionUnavailable.code(),
            "partition_unavailable"
        );
        assert_eq!(EntryWriteError::CursorConflict.code(), "cursor_conflict");
    }
}
