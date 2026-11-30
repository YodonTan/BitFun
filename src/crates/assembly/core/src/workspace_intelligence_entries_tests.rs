//! The app-facing entry operations (WP3.2), end to end over real storage.
//!
//! # What this file proves
//!
//! The facade's two entry operations are the only ones that carry user content and the only
//! entry mutation this tree performs, so every claim they make is checked against the real
//! cognition partition and not only against a hand-built value:
//!
//! - a workspace with no anchor and a workspace with no partition both answer an empty list,
//!   and neither read creates an anchor, a control record or a partition;
//! - only human rows are listed, with the codes, the statement and the revision the delete
//!   expects, while a derived row written by another owner stays out of the listing;
//! - a delete withdraws the row, so the next listing shows it as `withdrawn` with the bumped
//!   revision and the unchanged statement;
//! - a stale revision, an already withdrawn row, an unknown id and a derived row are each
//!   refused with their own code and write nothing;
//! - a partition whose cursor a pass already advanced can still be withdrawn from, which is
//!   the reason the withdrawal reads that cursor before it commits;
//! - a workspace this host cannot name is refused with the same code the status projection
//!   answers for it, and a workspace outside the catalogue with its own code;
//! - a delete on a workspace without an anchor names no partition and creates none.
//!
//! These are single-process, local-filesystem fixtures: they cover neither a live remote
//! workspace nor a Peer or Relay connection, and no fixture runs the governance pass far
//! enough to advance a cursor on its own (the one cursor test writes it explicitly).

use std::sync::Arc;

use openbitfun_services_core::runtime_ownership::RuntimeDeployment;
use openbitfun_services_core::workspace_intelligence_cognition::{
    NewCognitionEntry, StoredCognitionEntry, WorkspaceIntelligenceCognitionStore,
};
use openbitfun_services_core::workspace_intelligence_host_anchor::{
    HostAnchorState, HostAnchorStore,
};

use crate::infrastructure::PathManager;
use crate::service::workspace_intelligence::cognition::CognitionKind;
use crate::service::workspace_intelligence::entries::create_human_entry;
use crate::service::workspace_intelligence::entries_contract::NewHumanEntry;
use crate::service::workspace_intelligence::host::WorkspaceIntelligenceHost;
use crate::service::workspace_intelligence::host_binding::LOCAL_EXECUTION_DOMAIN;
use crate::service::workspace_intelligence::host_fixture::{
    disable_workspace, seed_assistant_workspace, seed_local_workspace, test_path_manager,
};
use crate::service::workspace_intelligence::partition::WorkspaceIntelligenceCognition;
use crate::service::workspace_intelligence::scope::{
    HostExecutionDomainKey, WorkspaceControlScope,
};
use crate::service::workspace_intelligence::{AppRefusal, WorkspaceIntelligenceHostSurface};

const WORKSPACE_ID: &str = "workspace-entries-app";
const NOW: i64 = 1_700_000_000_000;

/// One isolated user-data root with one catalogued workspace and no anchor yet.
struct Fixture {
    _temp: tempfile::TempDir,
    paths: Arc<PathManager>,
}

async fn fixture() -> Fixture {
    let temp = tempfile::tempdir().expect("temporary root");
    let paths = test_path_manager(&temp.path().join("user"));
    seed_local_workspace(&paths, WORKSPACE_ID, &temp.path().join("workspace"))
        .await
        .expect("seed one local workspace");
    Fixture {
        _temp: temp,
        paths,
    }
}

impl Fixture {
    /// The temporary root every fixture directory lives under.
    fn root(&self) -> &std::path::Path {
        self._temp.path()
    }

    async fn host(&self) -> WorkspaceIntelligenceHost {
        WorkspaceIntelligenceHost::bootstrap(
            Arc::clone(&self.paths),
            None,
            WorkspaceIntelligenceHostSurface::Desktop,
            RuntimeDeployment::Embedded,
        )
        .await
    }

    /// Mints this root's anchor by publishing one OFF control record, which is the one
    /// fixture write that creates a storage namespace without enabling a scope.
    async fn mint_anchor(&self) {
        disable_workspace(&self.paths, WORKSPACE_ID, None)
            .await
            .expect("seed one off record");
    }

    /// The host key of this root's anchor, which is what a scope is derived from.
    async fn host_key(&self) -> HostExecutionDomainKey {
        let anchor = HostAnchorStore::new(self.paths.workspace_intelligence_dir())
            .read_strict()
            .await
            .expect("the anchor must be readable");
        let HostAnchorState::Present(anchor) = anchor else {
            panic!("the fixture mints an anchor first");
        };
        HostExecutionDomainKey::new(anchor.host_id(), LOCAL_EXECUTION_DOMAIN)
            .expect("a validated anchor id is never blank")
    }

    fn scope_of(host: &HostExecutionDomainKey) -> WorkspaceControlScope {
        WorkspaceControlScope::new(host, WORKSPACE_ID).expect("a seeded workspace id is not blank")
    }

    /// Creates the v2 cognition partition this slice reads and writes.
    fn initialize_partition(&self, host: &HostExecutionDomainKey) {
        WorkspaceIntelligenceCognition::for_host(&self.paths, host.clone())
            .initialize(&Self::scope_of(host))
            .expect("the fixture v2 partition must initialize");
    }

    /// Adds this root's anchor and one v2 partition, the shape every entry test starts from.
    async fn with_partition(&self) -> HostExecutionDomainKey {
        self.mint_anchor().await;
        let host = self.host_key().await;
        self.initialize_partition(&host);
        host
    }

    /// Stores one human entry the way a surface would, without a caller-chosen id.
    async fn submit(&self, host: &HostExecutionDomainKey, statement: &str) -> (String, i64) {
        let receipt = create_human_entry(
            &self.paths,
            host,
            WORKSPACE_ID,
            NewHumanEntry {
                kind: CognitionKind::Goal,
                statement: statement.to_owned(),
                source_resource: None,
                idempotency_key: None,
            },
            None,
            NOW,
        )
        .await
        .expect("the fixture human entry is stored");
        (receipt.entry_id, receipt.revision)
    }

    /// Stores one derived row through the store itself, which is the only way to obtain a
    /// record another owner would have written.
    fn store_derived(&self, host: &HostExecutionDomainKey, entry_id: &str, statement: &str) {
        let scope = Self::scope_of(host).as_str();
        self.cognition_store().commit_entries_with_cursor(
            &scope,
            None,
            None,
            &[NewCognitionEntry {
                entry_id: entry_id.to_owned(),
                kind: "knowledge".to_owned(),
                category: "fact".to_owned(),
                authority: "derived".to_owned(),
                state: "active".to_owned(),
                statement: statement.to_owned(),
                visibility: "partition".to_owned(),
                shared_scope: None,
                shared_authorization: None,
                source_owner: "session".to_owned(),
                source_resource: None,
                source_revision: None,
                observed_at_unix_ms: NOW,
                valid_until_unix_ms: None,
                confidence: None,
                revision: 1,
                epoch: 1,
                supersedes: None,
                invalidated_reason: None,
            }],
            &[],
        )
        .expect("the derived fixture row is stored");
    }

    /// Every stored row of this workspace's partition, read through the store.
    fn stored(&self, host: &HostExecutionDomainKey) -> Vec<StoredCognitionEntry> {
        self.cognition_store()
            .read_entries(&Self::scope_of(host).as_str())
            .expect("the fixture partition is readable")
            .expect("the fixture partition exists")
    }

    /// Advances this partition's cursor, which is what a governance pass would have done.
    fn advance_cursor(&self, host: &HostExecutionDomainKey, cursor: &str) {
        self.cognition_store()
            .commit_entries_with_cursor(
                &Self::scope_of(host).as_str(),
                None,
                Some(cursor),
                &[],
                &[],
            )
            .expect("the fixture cursor advance is stored");
    }

    /// The store over this root's cognition directory, the root the facade reads.
    fn cognition_store(&self) -> WorkspaceIntelligenceCognitionStore {
        WorkspaceIntelligenceCognitionStore::new(
            self.paths.workspace_intelligence_cognition_dir(),
        )
    }

    /// Number of cognition partition files, so a read can prove it created none.
    fn partitions(&self) -> usize {
        let root = self.paths.workspace_intelligence_cognition_dir();
        let Ok(entries) = std::fs::read_dir(root) else {
            return 0;
        };
        entries
            .map(|entry| entry.expect("readable entry").path())
            .filter(|path| path.extension().and_then(|value| value.to_str()) == Some("sqlite"))
            .count()
    }
}

#[tokio::test]
async fn a_workspace_without_a_namespace_or_a_partition_lists_nothing_and_creates_nothing() {
    let fixture = fixture().await;

    // (a) No anchor yet: this host cannot name a storage namespace for the workspace, so no
    // record can exist and the projection answers an empty list instead of a refusal.
    let unanchored = fixture.host().await.app();
    let listed = unanchored
        .list_entries(WORKSPACE_ID)
        .await
        .expect("a workspace without an anchor lists nothing");
    assert!(listed.is_empty());
    assert!(
        !fixture.paths.workspace_intelligence_dir().exists(),
        "a listing must not mint an anchor"
    );
    assert_eq!(fixture.partitions(), 0, "a listing must not create a partition");

    // (b) An anchor exists but this workspace has no partition: nothing is stored, so the
    // answer is the same empty list, and still neither a record nor a root is created.
    fixture.mint_anchor().await;
    let anchored = fixture.host().await.app();
    let listed = anchored
        .list_entries(WORKSPACE_ID)
        .await
        .expect("a workspace without a partition lists nothing");
    assert!(listed.is_empty());
    assert_eq!(fixture.partitions(), 0, "a listing must not create a partition");
}

#[tokio::test]
async fn only_human_entries_are_listed_with_the_fields_a_surface_renders() {
    let fixture = fixture().await;
    let host_key = fixture.with_partition().await;
    let (goal_id, _) = fixture.submit(&host_key, "ship the scoped read").await;
    let (knowledge_id, _) = fixture.submit(&host_key, "the partition is v2").await;
    fixture.store_derived(&host_key, "derived-1", "derived text");

    let listed = fixture
        .host()
        .await
        .app()
        .list_entries(WORKSPACE_ID)
        .await
        .expect("an anchored workspace with a partition must list");
    assert_eq!(listed.len(), 2, "the derived row is not this surface's record");
    let ids: Vec<&str> = listed.iter().map(|row| row.entry_id.as_str()).collect();
    assert!(ids.contains(&goal_id.as_str()), "{ids:?}");
    assert!(ids.contains(&knowledge_id.as_str()), "{ids:?}");
    assert!(
        !ids.contains(&"derived-1"),
        "a derived row belongs to the owner that derived it: {ids:?}"
    );
    for row in &listed {
        assert_eq!(row.kind, "goal");
        assert_eq!(row.state, "active");
        assert_eq!(row.revision, 1, "the revision a delete will compare");
        assert_eq!(row.observed_at_unix_ms, NOW);
        assert!(
            row.statement == "ship the scoped read" || row.statement == "the partition is v2",
            "the statement travels verbatim: {}",
            row.statement
        );
    }
}

#[tokio::test]
async fn a_deleted_entry_stays_listed_as_withdrawn_and_cannot_be_deleted_again() {
    let fixture = fixture().await;
    let host_key = fixture.with_partition().await;
    let (entry_id, revision) = fixture.submit(&host_key, "ship the scoped read").await;
    let app = fixture.host().await.app();

    app.delete_entry(WORKSPACE_ID, &entry_id, revision)
        .await
        .expect("the withdrawal must succeed");

    let listed = app
        .list_entries(WORKSPACE_ID)
        .await
        .expect("the listing must still answer");
    assert_eq!(listed.len(), 1, "a withdrawal keeps the row");
    assert_eq!(listed[0].entry_id, entry_id);
    assert_eq!(listed[0].state, "withdrawn");
    assert_eq!(listed[0].revision, revision + 1, "the withdrawal bumped it");
    assert_eq!(listed[0].statement, "ship the scoped read");

    // The stored row carries the stable reason code this delete publishes.
    let stored = fixture.stored(&host_key);
    assert_eq!(stored[0].invalidated_reason.as_deref(), Some("user_deleted"));

    let again = app
        .delete_entry(WORKSPACE_ID, &entry_id, listed[0].revision)
        .await
        .expect_err("a withdrawn entry is terminal");
    assert_eq!(again, AppRefusal::Entry("already_terminal".to_owned()));
    assert_eq!(again.code(), "already_terminal");
}

#[tokio::test]
async fn a_stale_revision_is_refused_and_the_entry_survives() {
    let fixture = fixture().await;
    let host_key = fixture.with_partition().await;
    let (entry_id, _) = fixture.submit(&host_key, "ship the scoped read").await;

    let error = fixture
        .host()
        .await
        .app()
        .delete_entry(WORKSPACE_ID, &entry_id, 7)
        .await
        .expect_err("the observed revision is not the stored one");
    assert_eq!(error, AppRefusal::Entry("revision_conflict".to_owned()));

    let listed = fixture
        .host()
        .await
        .app()
        .list_entries(WORKSPACE_ID)
        .await
        .expect("the listing must still answer");
    assert_eq!(listed[0].state, "active");
    assert_eq!(listed[0].revision, 1);
}

#[tokio::test]
async fn a_derived_or_unknown_entry_is_not_deleted() {
    let fixture = fixture().await;
    let host_key = fixture.with_partition().await;
    fixture.store_derived(&host_key, "derived-1", "derived text");
    let app = fixture.host().await.app();

    let derived = app
        .delete_entry(WORKSPACE_ID, "derived-1", 1)
        .await
        .expect_err("a derived row is not a human entry");
    assert_eq!(derived, AppRefusal::Entry("not_human_entry".to_owned()));

    let unknown = app
        .delete_entry(WORKSPACE_ID, "absent", 1)
        .await
        .expect_err("an unknown id has nothing to withdraw");
    assert_eq!(unknown, AppRefusal::Entry("not_found".to_owned()));

    let stored = fixture.stored(&host_key);
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].state, "active", "a refused delete writes nothing");
    assert_eq!(stored[0].revision, 1);
}

#[tokio::test]
async fn a_delete_holds_on_a_partition_whose_cursor_moved() {
    let fixture = fixture().await;
    let host_key = fixture.with_partition().await;
    let (entry_id, revision) = fixture.submit(&host_key, "ship the scoped read").await;
    // A pass would have advanced the cursor before the user asked for this delete. The store
    // compares the cursor exactly and `None` means "the column is NULL", so a withdrawal that
    // did not read the stored cursor first would be refused here.
    fixture.advance_cursor(&host_key, "cursor-after-a-pass");

    fixture
        .host()
        .await
        .app()
        .delete_entry(WORKSPACE_ID, &entry_id, revision)
        .await
        .expect("a moved cursor must not block the withdrawal");

    let stored = fixture.stored(&host_key);
    assert_eq!(stored[0].state, "withdrawn");
    assert_eq!(stored[0].revision, revision + 1);
    // The withdrawal re-read the cursor only to compare it; the column still names the
    // pass's position, so the next pass resumes exactly where it would have.
    let cursor = fixture
        .cognition_store()
        .read(&Fixture::scope_of(&host_key).as_str())
        .expect("the partition is readable")
        .expect("the partition exists")
        .cursor;
    assert_eq!(cursor.as_deref(), Some("cursor-after-a-pass"));
}

/// A workspace without an anchor has no storage namespace, so no entry of it can exist
/// and a delete answers the entry code for a partition that cannot be there, never a
/// scope refusal and never a created partition.
#[tokio::test]
async fn a_delete_on_a_workspace_without_an_anchor_answers_partition_unavailable() {
    let fixture = fixture().await;
    let refusal = fixture
        .host()
        .await
        .app()
        .delete_entry(WORKSPACE_ID, "entry-a", 1)
        .await
        .expect_err("a workspace without an anchor has no entry to delete");
    assert_eq!(refusal, AppRefusal::Entry("partition_unavailable".to_owned()));
    assert_eq!(refusal.code(), "partition_unavailable");
    assert_eq!(fixture.partitions(), 0, "a refused delete creates no partition");
}

#[tokio::test]
async fn a_workspace_outside_the_catalogue_is_refused_by_both_operations() {
    let fixture = fixture().await;
    fixture.with_partition().await;
    let app = fixture.host().await.app();

    let listed = app
        .list_entries("workspace-not-in-catalog")
        .await
        .expect_err("an unknown workspace must be refused");
    assert_eq!(listed, AppRefusal::WorkspaceNotFound);
    assert_eq!(listed.code(), "workspace_not_found");

    let deleted = app
        .delete_entry("workspace-not-in-catalog", "entry-1", 1)
        .await
        .expect_err("an unknown workspace has no entry to withdraw");
    assert_eq!(deleted, AppRefusal::WorkspaceNotFound);
}

/// An assistant workspace is catalogued, so it is not `workspace_not_found`; the host
/// classifies it as a scope it may never govern, and both entry operations answer with
/// that classification's code instead of naming a partition or an entry.
#[tokio::test]
async fn an_assistant_workspace_is_refused_with_its_scope_code_by_both_operations() {
    let fixture = fixture().await;
    fixture.with_partition().await;
    let assistant_root = fixture.root().join("assistants").join("helper");
    seed_assistant_workspace(&fixture.paths, "workspace-assistant", &assistant_root)
        .await
        .expect("seed one assistant workspace");
    let app = fixture.host().await.app();

    let listed = app
        .list_entries("workspace-assistant")
        .await
        .expect_err("an assistant workspace is never a governance target");
    assert_eq!(
        listed,
        AppRefusal::Host("assistant_workspace".to_owned())
    );
    assert_eq!(listed.code(), "assistant_workspace");

    let deleted = app
        .delete_entry("workspace-assistant", "entry-1", 1)
        .await
        .expect_err("an assistant workspace has no entry to withdraw");
    assert_eq!(deleted, AppRefusal::Host("assistant_workspace".to_owned()));
    assert_eq!(deleted.code(), "assistant_workspace");
}
