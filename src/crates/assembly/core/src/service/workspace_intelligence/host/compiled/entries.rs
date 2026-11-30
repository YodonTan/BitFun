//! Entry operations of the app-facing facade: what a workspace's human entries are,
//! and the one delete this tree performs.
//!
//! # What this module adds
//!
//! Two crate-internal entry points on the host handle. Both resolve the workspace
//! against this host's own persisted catalogue and storage anchor — the same
//! `HostCore::scope_facts` and `HostCore::resolve_scope` pair the status projection
//! uses — and then reach the WP2.4 entry IO of
//! [`crate::service::workspace_intelligence::entries`], which is the tree's only
//! writer of human cognition content.
//!
//! # What it deliberately does not do
//!
//! It never derives a scope from a path, never creates a partition, never enables or
//! disables a scope and never touches the control record. A workspace this host
//! cannot name a scope for is refused by the catalogue or anchor decision the
//! admission already owns; a workspace with no anchor at all has no storage
//! namespace, so it holds no entry to list and nothing to delete.
//!
//! # The cursor a withdrawal has to hand back
//!
//! The store compares the stored cursor text against the caller's expectation
//! exactly, and `None` means "the column holds NULL", not "do not compare". A
//! withdrawal therefore reads the cursor once and hands that very value back, so a
//! partition whose cursor a pass already advanced can still be withdrawn from, and a
//! writer that moves the cursor in between makes the compare-and-set fail closed
//! instead of writing over it.

use openbitfun_services_core::workspace_intelligence_cognition::StoredCognitionEntry;

use crate::service::workspace_intelligence::entries::{self, EntryWriteError};

use super::initial_enable::InitialEnableRefusal;
use super::tenure::ScopeLookup;
use super::WorkspaceIntelligenceHost;

/// Stable reason code stored with a withdrawal this tree performs.
///
/// It is a code, not user copy: a surface localizes its own wording and keeps this
/// value as the stored fact.
const USER_DELETED_REASON: &str = "user_deleted";

/// Why one entry operation was refused.
///
/// Two causes stay distinguishable because they are answers from two different
/// owners: the scope could not be named (catalogue, anchor or host state), or the
/// entry operation itself refused. Neither variant carries a path, a scope, a stored
/// payload or another owner's error text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum EntryRefusal {
    /// The workspace's scope could not be named, or this host may not answer for it.
    Scope(InitialEnableRefusal),
    /// The entry operation refused, carried with its own stable code.
    Entry(EntryWriteError),
}

impl WorkspaceIntelligenceHost {
    /// The human entries of one workspace, withdrawn ones included.
    ///
    /// A workspace with no anchor yet answers an empty list: no storage namespace
    /// exists, so no record can be stored for it. That is the read-only answer this
    /// projection owes a surface, and it writes nothing — no anchor, no control
    /// record, no partition.
    pub(crate) async fn human_entries_of(
        &self,
        workspace_id: &str,
    ) -> Result<Vec<StoredCognitionEntry>, EntryRefusal> {
        let facts = self.core.scope_facts().await.map_err(EntryRefusal::Scope)?;
        let ScopeLookup::Anchored { host, .. } = self
            .core
            .resolve_scope(&facts, workspace_id)
            .await
            .map_err(EntryRefusal::Scope)?
        else {
            return Ok(Vec::new());
        };
        entries::human_entries(&self.core.paths, &host, workspace_id)
            .await
            .map_err(EntryRefusal::Entry)
    }

    /// Withdraws one human entry under the caller's expected revision.
    ///
    /// The scope is resolved exactly as the listing resolves it. A workspace with no
    /// anchor holds no partition, which the withdrawal reports as
    /// [`EntryWriteError::PartitionUnavailable`] rather than as a missing entry: no
    /// record exists for a scope that has no namespace.
    ///
    /// The withdrawal itself — human authority, a state a withdrawal may leave, the
    /// revision compare-and-set and the stored cursor — stays with the WP2.4 writer.
    /// This call adds the host's own scope decision and the cursor observation that
    /// writer cannot make for itself.
    pub(crate) async fn delete_human_entry_of(
        &self,
        workspace_id: &str,
        entry_id: &str,
        expected_revision: i64,
    ) -> Result<(), EntryRefusal> {
        let facts = self.core.scope_facts().await.map_err(EntryRefusal::Scope)?;
        let ScopeLookup::Anchored { host, .. } = self
            .core
            .resolve_scope(&facts, workspace_id)
            .await
            .map_err(EntryRefusal::Scope)?
        else {
            return Err(EntryRefusal::Entry(EntryWriteError::PartitionUnavailable));
        };
        let cursor = entries::partition_cursor(&self.core.paths, &host, workspace_id)
            .await
            .map_err(EntryRefusal::Entry)?;
        entries::retire_human_entry(
            &self.core.paths,
            &host,
            workspace_id,
            entry_id,
            expected_revision,
            USER_DELETED_REASON,
            cursor.as_deref(),
        )
        .await
        .map_err(EntryRefusal::Entry)
    }
}
