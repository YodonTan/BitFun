//! The app-facing facade (WP3.1a), end to end over real storage.
//!
//! # What this file proves
//!
//! The facade is the only surface an application will drive, so every claim it makes has
//! to be true against real storage and not only against a hand-built value:
//!
//! - an off workspace is projected without this feature writing anything at all;
//! - the three tiers are projected with the availability that belongs to them;
//! - a queued preparation survives returning from `prepare_enable`, can be cancelled, and
//!    releases the scope lease exactly once;
//! - a confirmation through the facade stores the switch plus the decision, initializes
//!    the partition and reports the generation it left behind;
//! - a moved source, a tampered fingerprint, an unprepared target, an already-enabled
//!    target and a conflicting decision are refused with their own stable codes and write
//!    nothing;
//! - an assistant workspace is refused with its own scope code by every projection and
//!   command, never as an eligible scope and never by naming a partition;
//! - disabling is a compare-and-swap: a stale generation is refused, and the owner of the
//!    scope releases it after the pass this call triggers;
//! - an OFF switch keeps the partition and the decision the enable committed, a governance
//!    pass over that scope writes nothing into the partition, and turning the workspace back
//!    on costs a fresh preparation plus a fresh check of the legacy source;
//! - a sibling workspace of the same project reads exactly what it read before while another
//!    one is switched on and off, keeps no control record of its own, and the shared legacy
//!    source stays byte-identical;
//! - a decision that defers recall is visible in the projected assignment counts;
//! - the persisted-cursor state of one exact scope is projected as a state alone, and
//!   reading it never initializes a partition or leaks the cursor text, the incarnation
//!   token, the cognition root or the partition digest;
//! - the saved policy of a record is projected as three domain rows plus one approval
//!   mode, never as running state and never with the stored timeout, and an unreadable
//!   record projects no policy at all instead of an "everything off" one;
//! - a host that stopped reports the surface as unavailable instead of pretending;
//! - the status declares the three P3 delivery profiles this build wired, in declaration
//!    order, whichever host state it reports.
//!
//! It never runs the offline legacy migration engine, never calls a model and never
//! claims cross-process or remote evidence: a `cargo test` run of this file is
//! single-process, local-filesystem evidence only.

use std::path::Path;
use std::sync::Arc;

use openbitfun_services_core::runtime_ownership::RuntimeDeployment;
use openbitfun_services_core::workspace_intelligence_cognition::WorkspaceIntelligenceCognitionStore;
use openbitfun_services_core::workspace_intelligence_host_anchor::{
    HostAnchorState, HostAnchorStore, HOST_ANCHOR_FILE_NAME,
};
use openbitfun_services_core::workspace_intelligence_store::{
    ControlFieldUpdate, ControlGenerationExpectation, WorkspaceIntelligenceControlPatch,
    WorkspaceIntelligenceStore,
};

use sha2::{Digest, Sha256};

use crate::infrastructure::PathManager;
use crate::service::workspace_intelligence::host::WorkspaceIntelligenceHost;
use crate::service::workspace_intelligence::host_binding::LOCAL_EXECUTION_DOMAIN;
use crate::service::workspace_intelligence::host_fixture::{
    disable_workspace, enable_workspace, seed_assistant_workspace, seed_legacy_memory_rows,
    seed_local_workspace, test_path_manager,
};
use crate::service::workspace_intelligence::legacy_preview::read_legacy_preview;
use crate::service::workspace_intelligence::migration::{
    encode_migration, MigrationDecision, MigrationSourceFingerprint,
};
use crate::service::workspace_intelligence::policy::CONTROL_SCHEMA_VERSION;
use crate::service::workspace_intelligence::scope::{
    HostExecutionDomainKey, WorkspaceControlScope,
};
use crate::service::workspace_intelligence::status_readout::{
    arm_cursor_read_count_for_tests, cursor_reads_for_tests, disarm_cursor_read_count_for_tests,
    lock_cursor_read_count_for_tests,
};
use crate::service::workspace_intelligence::{
    AppRefusal, AssignmentInput, FingerprintDto, MigrationDecisionInput,
    WorkspaceIntelligenceAppStatus, WorkspaceIntelligenceHostSurface,
    WorkspaceIntelligenceProfileWiring, WorkspaceIntelligenceScopeStatus,
};

const WORKSPACE_ID: &str = "workspace-app";
const MODEL_REF: &str = "model-x";
const DECISION_KEY: &str = "decision-1";

/// One isolated user-data root with a seeded workspace and, optionally, a legacy source.
struct Fixture {
    _temp: tempfile::TempDir,
    paths: Arc<PathManager>,
}

async fn fixture(legacy_rows: usize) -> Fixture {
    let temp = tempfile::tempdir().expect("temporary root");
    let paths = test_path_manager(&temp.path().join("user"));
    seed_local_workspace(&paths, WORKSPACE_ID, &temp.path().join("workspace"))
        .await
        .expect("seed one local workspace");
    if legacy_rows > 0 {
        seed_legacy_memory_rows(&paths, legacy_rows)
            .await
            .expect("seed the legacy memory source");
    }
    Fixture {
        _temp: temp,
        paths,
    }
}

async fn host_of(fixture: &Fixture) -> WorkspaceIntelligenceHost {
    WorkspaceIntelligenceHost::bootstrap(
        Arc::clone(&fixture.paths),
        None,
        WorkspaceIntelligenceHostSurface::Desktop,
        RuntimeDeployment::Embedded,
    )
    .await
}

fn control_store(paths: &PathManager) -> WorkspaceIntelligenceStore {
    WorkspaceIntelligenceStore::new(
        paths.workspace_intelligence_control_dir(),
        vec![CONTROL_SCHEMA_VERSION],
    )
}

async fn scope_key(paths: &PathManager) -> String {
    scope_key_of(paths, WORKSPACE_ID).await
}

/// The control scope key of one seeded workspace, derived from the stored anchor.
async fn scope_key_of(paths: &PathManager, workspace_id: &str) -> String {
    let anchor = HostAnchorStore::new(paths.workspace_intelligence_dir())
        .read_strict()
        .await
        .expect("the anchor must be readable");
    let HostAnchorState::Present(anchor) = anchor else {
        panic!("a prepared scope always has an anchor");
    };
    let host = HostExecutionDomainKey::new(anchor.host_id(), LOCAL_EXECUTION_DOMAIN)
        .expect("a validated anchor id is never blank");
    WorkspaceControlScope::new(&host, workspace_id)
        .expect("a seeded workspace id is never blank")
        .as_str()
}

async fn write_record(
    paths: &PathManager,
    expectation: ControlGenerationExpectation,
    patch: WorkspaceIntelligenceControlPatch,
) {
    let scope = scope_key(paths).await;
    control_store(paths)
        .update(&scope, expectation, patch)
        .await
        .expect("the fixture must be able to write the control record");
}

/// Number of stored control record files, so a refusal can prove it wrote nothing.
fn control_records(paths: &PathManager) -> usize {
    control_record_paths(paths).len()
}

/// Every stored control record file, so a write can prove which one it added.
fn control_record_paths(paths: &PathManager) -> Vec<std::path::PathBuf> {
    let Ok(entries) = std::fs::read_dir(paths.workspace_intelligence_control_dir()) else {
        return Vec::new();
    };
    entries
        .map(|entry| entry.expect("readable entry").path())
        .filter(|path| path.extension().and_then(|value| value.to_str()) == Some("json"))
        .collect()
}

/// The one stored control record file of a single-scope fixture.
///
/// A test that must hand-patch the document reads and rewrites exactly this file, which is
/// the only way to produce a shape the store itself would never write.
fn single_control_record(paths: &PathManager) -> std::path::PathBuf {
    let mut files: Vec<std::path::PathBuf> =
        std::fs::read_dir(paths.workspace_intelligence_control_dir())
            .expect("the control directory must exist")
            .map(|entry| entry.expect("readable entry").path())
            .filter(|path| path.extension().and_then(|value| value.to_str()) == Some("json"))
            .collect();
    files.sort();
    assert_eq!(files.len(), 1, "the fixture holds exactly one control record");
    files.pop().expect("one record")
}

/// Writes one OFF record for a seeded workspace and answers the file it published.
///
/// The store names its records after a private hash of the scope, so this helper
/// observes the one file `disable_workspace` added instead of reproducing that name.
async fn off_record_written_for(paths: &PathManager, workspace_id: &str) -> std::path::PathBuf {
    let before = control_record_paths(paths);
    disable_workspace(paths, workspace_id, None)
        .await
        .expect("seed one off record");
    let mut added: Vec<std::path::PathBuf> = control_record_paths(paths)
        .into_iter()
        .filter(|path| !before.contains(path))
        .collect();
    added.sort();
    assert_eq!(added.len(), 1, "one OFF write publishes exactly one record");
    added.pop().expect("one record")
}

/// Raises one stored record's schema version, which is the shape a rollback sees after a
/// newer build wrote the document.
fn raise_record_schema_version(path: &Path) {
    let mut document: serde_json::Value =
        serde_json::from_slice(&std::fs::read(path).expect("read the record"))
            .expect("the record is JSON");
    document["schema_version"] = serde_json::json!(CONTROL_SCHEMA_VERSION + 1);
    std::fs::write(path, serde_json::to_vec(&document).expect("encode the record"))
        .expect("rewrite the record");
}

/// The projected row of one workspace, so a test can name it before it compares rows.
fn row_of<'a>(
    status: &'a WorkspaceIntelligenceAppStatus,
    workspace_id: &str,
) -> &'a WorkspaceIntelligenceScopeStatus {
    status
        .scopes
        .iter()
        .find(|row| row.workspace_id == workspace_id)
        .unwrap_or_else(|| panic!("the pass must project {workspace_id}"))
}

/// Inserts one legacy row with an explicit workspace path.
///
/// [`seed_legacy_memory_rows`] always writes POSIX paths that cannot be attributed on this
/// host, so a test that needs a real attribution writes the row itself.
fn insert_legacy_row(database: &Path, thread_id: &str, workspace_path: &str) {
    let connection = rusqlite::Connection::open(database).expect("open the legacy database");
    connection
        .execute(
            "INSERT INTO stage1_outputs (thread_id, workspace_path, rollout_path, \
             source_updated_at, raw_memory, rollout_summary, generated_at, selected_for_phase2) \
             VALUES (?1, ?2, ?3, 5, 'raw memory', 'summary', 5, 0)",
            rusqlite::params![thread_id, workspace_path, format!("/legacy/{thread_id}.json")],
        )
        .expect("insert one legacy row");
}

/// Number of initialized cognition partition files.
fn partitions(paths: &PathManager) -> usize {
    let Ok(entries) = std::fs::read_dir(paths.workspace_intelligence_cognition_dir()) else {
        return 0;
    };
    entries
        .map(|entry| entry.expect("readable entry").path())
        .filter(|path| path.extension().and_then(|value| value.to_str()) == Some("sqlite"))
        .count()
}

/// The one initialized cognition partition file of a single-scope fixture.
///
/// A test that must write a stored cursor or corrupt the record reads and rewrites exactly
/// this file, which the store names after a private hash of the scope.
fn single_partition_file(paths: &PathManager) -> std::path::PathBuf {
    let mut files: Vec<std::path::PathBuf> =
        std::fs::read_dir(paths.workspace_intelligence_cognition_dir())
            .expect("the cognition directory must exist")
            .map(|entry| entry.expect("readable entry").path())
            .filter(|path| path.extension().and_then(|value| value.to_str()) == Some("sqlite"))
            .collect();
    files.sort();
    assert_eq!(files.len(), 1, "the fixture holds exactly one partition");
    files.pop().expect("one partition")
}

/// Initializes the partition of one exact scope and stores both cursor columns in it.
///
/// The store exposes no write for an arbitrary cursor, so a fixture that must be observed as
/// holding a persisted cursor writes the record's own columns. `scope` has to be the store
/// scope of the seeded workspace ([`scope_key_of`]), otherwise this seeds a partition no
/// projection of [`WORKSPACE_ID`] ever reads.
fn seed_partition_cursor(paths: &PathManager, scope: &str, cursor: &str, token: &str) {
    WorkspaceIntelligenceCognitionStore::new(paths.workspace_intelligence_cognition_dir())
        .initialize(scope)
        .expect("initialize the fixture partition");
    let file = single_partition_file(paths);
    rusqlite::Connection::open(&file)
        .expect("open the fixture record")
        .execute(
            "UPDATE partition_state SET cursor = ?1, incarnation_token = ?2 WHERE state_id = 1",
            rusqlite::params![cursor, token],
        )
        .expect("seed the cursor");
}

/// SHA-256 over every file of every cognition partition, in name order.
///
/// A test that claims a governance pass wrote nothing into a partition compares this
/// value across the pass. It is a whole-store digest on purpose: a cursor advance and a
/// new entry are the same failure for a scope that reads off, and both change bytes.
fn partition_digest(paths: &PathManager) -> String {
    let mut files: Vec<std::path::PathBuf> =
        std::fs::read_dir(paths.workspace_intelligence_cognition_dir())
        .map(|entries| {
            entries
                .map(|entry| entry.expect("readable entry").path())
                .filter(|path| path.is_file())
                .collect()
        })
        .unwrap_or_default();
    files.sort();
    let mut hasher = Sha256::new();
    hasher.update((files.len() as u64).to_le_bytes());
    for file in files {
        hasher.update(
            file.file_name()
                .map(|name| name.to_string_lossy().to_string())
                .unwrap_or_default()
                .as_bytes(),
        );
        hasher.update(std::fs::read(&file).expect("the partition file must be readable"));
    }
    format!("{:x}", hasher.finalize())
}

/// The stable fingerprint of the current legacy source, as a surface would echo it back.
fn fingerprint_of(paths: &PathManager) -> FingerprintDto {
    let preview = read_legacy_preview(&paths.memories_database_file(), &paths.memories_root_dir());
    FingerprintDto {
        row_count: preview.source.row_count,
        rows_digest: preview.source.rows_digest,
        schema_shape: preview.source.schema_shape,
        derived_tree_hash: preview.source.derived_tree_hash,
        notes_tree_hash: preview.source.notes_tree_hash,
        db_present: preview.source.db_present,
    }
}

/// One submitted decision that matches the current source.
fn decision_input(paths: &PathManager) -> MigrationDecisionInput {
    MigrationDecisionInput {
        idempotency_key: DECISION_KEY.to_owned(),
        decided_at_unix_ms: 1_700_000_000_000,
        source: fingerprint_of(paths),
        assignments: vec![AssignmentInput {
            kind: "keep_shared".to_owned(),
            key: "legacy-thread-0".to_owned(),
            workspace: None,
        }],
    }
}

/// The same submitted decision under another idempotency key, against the current source.
///
/// A second enable of one workspace is a new decision, not a replay of the first one: the
/// stored key decides whether a confirmation replays an enable or conflicts with it.
fn decision_input_for(paths: &PathManager, idempotency_key: &str) -> MigrationDecisionInput {
    MigrationDecisionInput {
        idempotency_key: idempotency_key.to_owned(),
        ..decision_input(paths)
    }
}

fn append_legacy_row(database: &Path) {
    let connection = rusqlite::Connection::open(database).expect("open the legacy database");
    connection
        .execute(
            "INSERT INTO stage1_outputs (thread_id, workspace_path, rollout_path, \
             source_updated_at, raw_memory, rollout_summary, generated_at, selected_for_phase2) \
             VALUES ('late', '/legacy/late', '/legacy/late.json', 9, 'raw', 'summary', 9, 0)",
            [],
        )
        .expect("append one legacy row");
}

#[tokio::test]
async fn an_off_workspace_is_projected_without_writing_anything() {
    // No legacy source on purpose: this test is about the status projection alone.
    let fixture = fixture(0).await;
    let host = host_of(&fixture).await;
    let app = host.app();

    let status = app.status().await;
    assert_eq!(status.host_state, "inactive");
    assert!(status.surface_available);
    assert_eq!(status.unavailability, None);
    // An inactive host enumerated nothing, so it reports no rows instead of inventing one.
    assert!(status.scopes.is_empty());

    let row = app
        .scope_status(WORKSPACE_ID)
        .await
        .expect("a catalogued workspace must be projectable");
    assert_eq!(row.workspace_id, WORKSPACE_ID);
    assert_eq!(row.tier, "off");
    assert_eq!(row.availability, "available");
    assert!(!row.degraded);
    assert_eq!(row.generation, None);
    assert_eq!(row.migration, None);
    assert!(!row.binding_review_required);

    // Projecting a workspace must not create a control record, a lease or a cognition
    // root: this whole slice is a reader until a caller asks for a write.
    assert_eq!(control_records(&fixture.paths), 0);
    assert!(!fixture.paths.workspace_intelligence_lease_dir().exists());
    assert!(!fixture.paths.workspace_intelligence_cognition_dir().exists());

    let unknown = app
        .scope_status("workspace-not-in-catalog")
        .await
        .expect_err("an unknown workspace must be refused");
    assert_eq!(unknown, AppRefusal::WorkspaceNotFound);
    assert_eq!(unknown.code(), "workspace_not_found");
}

#[tokio::test]
async fn the_three_tiers_are_projected_with_their_own_availability() {
    // Baseline: the switch is on and no model reference is configured.
    let baseline = fixture(0).await;
    let seeded = enable_workspace(&baseline.paths, WORKSPACE_ID)
        .await
        .expect("seed one enabled record");
    assert_eq!(seeded.generation(), 1);
    let row = host_of(&baseline)
        .await
        .app()
        .scope_status(WORKSPACE_ID)
        .await
        .expect("an enabled workspace must be projectable");
    assert_eq!(row.tier, "baseline");
    assert_eq!(row.availability, "available");
    assert!(!row.degraded);
    assert_eq!(row.generation, Some(1));
    // The fixture publishes the observed execution binding, so the host claims the
    // scope and nothing asks for a binding review.
    assert!(!row.binding_review_required, "a verified scope asks for no review");

    // Intelligent: the switch is on and a model reference is stored. `MODEL_REF` names no
    // enabled model in the available library. This fixture seeds no model of that id
    // and does not itself initialize a configuration service, so the reference is
    // reported as unresolvable and the row is degraded while keeping its tier and the
    // reference itself.
    let intelligent = fixture(0).await;
    let seeded = disable_workspace(&intelligent.paths, WORKSPACE_ID, Some(MODEL_REF))
        .await
        .expect("seed one disabled record with a reference");
    write_record(
        &intelligent.paths,
        ControlGenerationExpectation::Exactly(seeded.generation()),
        WorkspaceIntelligenceControlPatch {
            enabled: ControlFieldUpdate::Set(true),
            ..Default::default()
        },
    )
    .await;
    let host = host_of(&intelligent).await;
    let app = host.app();
    let row = app
        .scope_status(WORKSPACE_ID)
        .await
        .expect("an intelligent workspace must be projectable");
    assert_eq!(row.tier, "intelligent");
    assert_eq!(row.availability, "model_ref_unresolved");
    assert!(row.degraded);
    assert_eq!(row.generation, Some(2));
    // The batch projection reports the same two facts. The pass itself reports the scope
    // as blocked, because this fixture seeds a record without an execution binding: the
    // tier projection must not turn that host fact into a different tier or availability.
    let status = app.status().await;
    assert_eq!(status.scopes.len(), 1);
    let projected = &status.scopes[0];
    assert_eq!(projected.workspace_id, WORKSPACE_ID);
    assert_eq!(projected.tier, "intelligent");
    assert_eq!(projected.availability, "model_ref_unresolved");
    assert!(projected.host_state.is_some());

    // The same status declares this build's three P3 delivery profiles, in declaration
    // order. The declaration is a fact of the build, not of this row, so it rides along
    // even though the row above is blocked.
    let profiles: Vec<(&str, bool)> = status
        .profiles
        .iter()
        .map(|row| {
            (
                row.profile,
                row.wiring == WorkspaceIntelligenceProfileWiring::Supported,
            )
        })
        .collect();
    assert_eq!(
        profiles,
        [("desktop", true), ("cli", true), ("server", true)]
    );
    let json = serde_json::to_string(&status).expect("the status must serialize");
    assert!(
        json.contains("\"profiles\":[{\"profile\":\"desktop\",\"wiring\":{\"supported\":true}},"),
        "{json}"
    );
}

/// A scope the host latched as awaiting a new control authority is the one row that
/// projects the binding-review state, and the projection is display-only: reading or
/// rendering the row reviews nothing and rewrites nothing.
#[tokio::test]
async fn a_latched_scope_projects_the_binding_review_state() {
    let fixture = fixture(0).await;
    let seeded = disable_workspace(&fixture.paths, WORKSPACE_ID, None)
        .await
        .expect("seed one disabled record");
    let scope = scope_key(&fixture.paths).await;
    // The legacy shape this state exists for: the switch is on while no
    // `policy.execution_binding` is stored, so the pass latches the scope as
    // `unverified` instead of adopting the record.
    write_record(
        &fixture.paths,
        ControlGenerationExpectation::Exactly(seeded.generation()),
        WorkspaceIntelligenceControlPatch {
            enabled: ControlFieldUpdate::Set(true),
            ..Default::default()
        },
    )
    .await;
    let host = host_of(&fixture).await;
    host.evaluate_for_tests().await;

    let status = host.app().status().await;
    let row = row_of(&status, WORKSPACE_ID);
    assert_eq!(row.host_state.as_deref(), Some("unverified"), "{row:?}");
    assert_eq!(row.block.as_deref(), Some("awaiting_new_authority"), "{row:?}");
    assert!(
        row.binding_review_required,
        "a latched scope asks for a new control authority: {row:?}"
    );
    let json = serde_json::to_string(&status).expect("the status must serialize");
    assert!(json.contains("\"bindingReviewRequired\":true"), "{json}");

    // Display-only: the projection reviewed nothing, and the stored record still
    // carries the enabled switch with no back-filled binding.
    let record = control_store(&fixture.paths)
        .read(&scope)
        .await
        .expect("readable")
        .expect("stored");
    assert_eq!(record.enabled, Some(true), "the legacy switch stays as stored");
    assert_eq!(record.policy, None, "no binding is back-filled by a projection");
}

#[tokio::test]
async fn a_queued_preparation_can_be_cancelled_and_releases_the_lease() {
    let fixture = fixture(0).await;
    let host = host_of(&fixture).await;
    let app = host.app();
    app.prepare_enable(WORKSPACE_ID)
        .await
        .expect("the preparation must succeed");
    assert_eq!(host.live_initial_enable_pendings_for_tests().await, 1);
    assert!(app.cancel_enable(WORKSPACE_ID).await);
    assert!(!app.cancel_enable(WORKSPACE_ID).await);
    assert_eq!(host.live_initial_enable_pendings_for_tests().await, 0);
    // The cancelled target can no longer be confirmed, and the lease it held is free.
    let error = app
        .confirm_enable(WORKSPACE_ID, decision_input(&fixture.paths))
        .await
        .expect_err("a cancelled preparation cannot be confirmed");
    assert_eq!(error, AppRefusal::NotPrepared);
    let second = host_of(&fixture).await;
    second
        .app()
        .prepare_enable(WORKSPACE_ID)
        .await
        .expect("a cancelled preparation must not keep the scope lease");
}

#[tokio::test]
async fn a_queued_preparation_is_not_revoked_by_returning_from_prepare() {
    let fixture = fixture(0).await;
    let host = host_of(&fixture).await;
    let app = host.app();
    app.prepare_enable(WORKSPACE_ID)
        .await
        .expect("the preparation must succeed");
    // The permit lives in the host's own book, not in the caller: nothing about returning
    // from `prepare_enable` may revoke it.
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    assert_eq!(host.live_initial_enable_pendings_for_tests().await, 1);
}

#[tokio::test]
async fn the_facade_confirms_an_initial_enable() {
    let fixture = fixture(2).await;
    let host = host_of(&fixture).await;
    let app = host.app();
    app.prepare_enable(WORKSPACE_ID)
        .await
        .expect("the preparation must succeed");
    let report = app
        .confirm_enable(WORKSPACE_ID, decision_input(&fixture.paths))
        .await
        .expect("the confirmation must succeed");
    assert_eq!(report.outcome, "enabled");
    assert_eq!(report.generation, Some(1));
    assert_eq!(report.intelligent, Some(false));

    let record = control_store(&fixture.paths)
        .read(&scope_key(&fixture.paths).await)
        .await
        .expect("readable")
        .expect("the confirmation must have stored a record");
    assert_eq!(record.enabled, Some(true));
    assert_eq!(record.control_generation, 1);
    assert!(record.migration.is_some());
    assert_eq!(partitions(&fixture.paths), 1);
    assert_eq!(host.live_initial_enable_pendings_for_tests().await, 0);

    // The stored decision is projected, so a surface can show what it confirmed without
    // reading the record itself.
    let row = app
        .scope_status(WORKSPACE_ID)
        .await
        .expect("the enabled workspace must be projectable");
    let migration = row.migration.expect("the confirmation stored a decision");
    assert_eq!(migration.idempotency_key, DECISION_KEY);
    assert_eq!(migration.assignment_counts.keep_shared, 1);
    assert_eq!(migration.assignment_counts.assign_to, 0);
    assert_eq!(migration.assignment_counts.defer_recall, 0);
}

#[tokio::test]
async fn the_facade_refuses_an_unprepared_and_an_already_enabled_workspace() {
    let unprepared = fixture(1).await;
    let host = host_of(&unprepared).await;
    let error = host
        .app()
        .confirm_enable(WORKSPACE_ID, decision_input(&unprepared.paths))
        .await
        .expect_err("nothing was prepared");
    assert_eq!(error, AppRefusal::NotPrepared);
    assert_eq!(error.code(), "not_prepared");
    assert_eq!(control_records(&unprepared.paths), 0);

    let enabled = fixture(1).await;
    let host = host_of(&enabled).await;
    let app = host.app();
    app.prepare_enable(WORKSPACE_ID)
        .await
        .expect("the preparation must succeed");
    write_record(
        &enabled.paths,
        ControlGenerationExpectation::Absent,
        WorkspaceIntelligenceControlPatch {
            enabled: ControlFieldUpdate::Set(true),
            ..Default::default()
        },
    )
    .await;
    let error = app
        .confirm_enable(WORKSPACE_ID, decision_input(&enabled.paths))
        .await
        .expect_err("an enabled scope needs no initial enable");
    assert_eq!(error, AppRefusal::AlreadyEnabled);
    assert_eq!(error.code(), "already_enabled");
}

#[tokio::test]
async fn the_facade_refuses_a_moved_source_and_a_conflicting_decision() {
    let moved = fixture(2).await;
    let host = host_of(&moved).await;
    let app = host.app();
    app.prepare_enable(WORKSPACE_ID)
        .await
        .expect("the preparation must succeed");
    let decision = decision_input(&moved.paths);
    append_legacy_row(&moved.paths.memories_database_file());
    let error = app
        .confirm_enable(WORKSPACE_ID, decision)
        .await
        .expect_err("a moved source must refuse");
    assert_eq!(error, AppRefusal::SourceChanged);
    assert_eq!(error.code(), "source_changed");
    assert_eq!(control_records(&moved.paths), 0);

    // Same idempotency key, different payload: a conflict, never a silent replacement.
    let conflicting = fixture(2).await;
    let decision = decision_input(&conflicting.paths);
    let stored = MigrationDecision {
        idempotency_key: DECISION_KEY.to_owned(),
        decided_at_unix_ms: decision.decided_at_unix_ms,
        source: MigrationSourceFingerprint {
            row_count: decision.source.row_count + 1,
            rows_digest: decision.source.rows_digest.clone(),
            schema_shape: decision.source.schema_shape.clone(),
            derived_tree_hash: decision.source.derived_tree_hash.clone(),
            notes_tree_hash: decision.source.notes_tree_hash.clone(),
            db_present: decision.source.db_present,
        },
        assignments: Vec::new(),
    };
    let seeded = disable_workspace(&conflicting.paths, WORKSPACE_ID, None)
        .await
        .expect("seed one disabled record");
    write_record(
        &conflicting.paths,
        ControlGenerationExpectation::Exactly(seeded.generation()),
        WorkspaceIntelligenceControlPatch {
            migration: ControlFieldUpdate::Set(encode_migration(&stored)),
            ..Default::default()
        },
    )
    .await;
    let host = host_of(&conflicting).await;
    let app = host.app();
    app.prepare_enable(WORKSPACE_ID)
        .await
        .expect("the preparation must succeed");
    let error = app
        .confirm_enable(WORKSPACE_ID, decision)
        .await
        .expect_err("a conflicting payload must refuse");
    assert_eq!(error, AppRefusal::DecisionConflict);
    assert_eq!(error.code(), "decision_conflict");
}

#[tokio::test]
async fn a_tampered_fingerprint_is_refused_as_a_moved_source() {
    let fixture = fixture(2).await;
    let host = host_of(&fixture).await;
    let app = host.app();
    app.prepare_enable(WORKSPACE_ID)
        .await
        .expect("the preparation must succeed");
    let mut decision = decision_input(&fixture.paths);
    // A surface that hands back a fingerprint other than the one it previewed is
    // describing a source that is not the one on disk.
    decision.source.row_count += 1;
    let error = app
        .confirm_enable(WORKSPACE_ID, decision)
        .await
        .expect_err("a tampered fingerprint must refuse");
    assert_eq!(error, AppRefusal::SourceChanged);
    assert_eq!(control_records(&fixture.paths), 0);
    assert_eq!(partitions(&fixture.paths), 0);
}

#[tokio::test]
async fn the_facade_disables_a_workspace_under_its_generation() {
    let fixture = fixture(0).await;
    let seeded = enable_workspace(&fixture.paths, WORKSPACE_ID)
        .await
        .expect("seed one enabled record");
    let host = host_of(&fixture).await;
    let app = host.app();
    let report = app
        .disable(WORKSPACE_ID, seeded.generation())
        .await
        .expect("the disable must succeed");
    assert!(report.changed);
    assert_eq!(report.generation, seeded.generation() + 1);
    let record = control_store(&fixture.paths)
        .read(&scope_key(&fixture.paths).await)
        .await
        .expect("readable")
        .expect("stored");
    assert_eq!(record.enabled, Some(false));
    // Disabling never deletes content: the partition the enable initialized stays.
    assert_eq!(partitions(&fixture.paths), 1);
    // The pass this call triggered reported the scope as off.
    let status = app.status().await;
    assert_eq!(
        status.scopes.first().map(|row| row.tier.as_str()),
        Some("off")
    );

    // Already off at the current generation: nothing is rewritten.
    let again = app
        .disable(WORKSPACE_ID, report.generation)
        .await
        .expect("a repeated disable is a no-op");
    assert!(!again.changed);
    assert_eq!(again.generation, report.generation);
}

#[tokio::test]
async fn the_facade_refuses_a_stale_disable_generation() {
    let fixture = fixture(0).await;
    let seeded = enable_workspace(&fixture.paths, WORKSPACE_ID)
        .await
        .expect("seed one enabled record");
    let host = host_of(&fixture).await;
    let app = host.app();
    let error = app
        .disable(WORKSPACE_ID, seeded.generation() - 1)
        .await
        .expect_err("a stale generation must refuse");
    assert_eq!(error, AppRefusal::StaleGeneration);
    assert_eq!(error.code(), "stale_generation");
    let record = control_store(&fixture.paths)
        .read(&scope_key(&fixture.paths).await)
        .await
        .expect("readable")
        .expect("stored");
    assert_eq!(record.enabled, Some(true));
    assert_eq!(record.control_generation, seeded.generation());
}

#[tokio::test]
async fn a_standby_host_can_disable_that_the_owner_releases_after_its_pass() {
    let fixture = fixture(0).await;
    let seeded = enable_workspace(&fixture.paths, WORKSPACE_ID)
        .await
        .expect("seed one enabled record");
    let owner = host_of(&fixture).await;
    let standby = host_of(&fixture).await;
    // The owner holds the scope lease; the standby is only a candidate.
    let owner_status = owner.app().status().await;
    assert_eq!(
        owner_status.scopes.first().map(|row| row.host_state.as_deref()),
        Some(Some("active"))
    );
    // A control write is not lease-gated: the standby can switch the scope off.
    let report = standby
        .app()
        .disable(WORKSPACE_ID, seeded.generation())
        .await
        .expect("a standby host may write the control record");
    assert!(report.changed);
    // The owner releases the tenure on its next pass, which the disable already asked for.
    owner.evaluate_for_tests().await;
    let owner_status = owner.app().status().await;
    assert_eq!(
        owner_status.scopes.first().map(|row| row.host_state.as_deref()),
        Some(Some("disabled"))
    );
    // Its lease is free again, so the standby can prepare the scope.
    standby
        .app()
        .prepare_enable(WORKSPACE_ID)
        .await
        .expect("the released lease must be acquirable");
}

#[tokio::test]
async fn a_stopped_host_reports_the_surface_as_unavailable() {
    let fixture = fixture(0).await;
    let host = host_of(&fixture).await;
    let app = host.app();
    host.shutdown().await;
    let status = app.status().await;
    assert!(!status.surface_available);
    let code = status.unavailability.as_deref().unwrap_or_default();
    assert!(
        code == "host_draining" || code == "host_stopped",
        "unexpected unavailability {code}"
    );
    assert!(status.scopes.is_empty());
}

#[tokio::test]
async fn a_preview_is_projected_for_one_workspace() {
    let fixture = fixture(2).await;
    let host = host_of(&fixture).await;
    let report = host
        .app()
        .preview_legacy(WORKSPACE_ID)
        .await
        .expect("a preview must be readable");
    assert_eq!(report.fingerprint.row_count, 2);
    assert!(report.fingerprint.db_present);
    assert_eq!(report.fingerprint.schema_shape, fingerprint_of(&fixture.paths).schema_shape);
    // The seeded rows name POSIX paths that do not resolve on this host, so they stay
    // unattributed instead of being attributed to this workspace.
    assert!(report.attributed.is_empty());
    assert!(report.unattributed.len() >= 2);
    assert!(report
        .unattributed
        .iter()
        .any(|row| row.kind == "legacy_row" && row.reason == "unnormalizable_path"));
    // The seeded source has no notes directory, which is a legitimate empty note set: the
    // only diagnostic allowed here is that absence, never an unreadable-source code.
    assert!(
        report
            .diagnostics
            .iter()
            .all(|code| code == "notes_dir_absent"),
        "{:?}",
        report.diagnostics
    );
}

#[tokio::test]
async fn a_row_of_this_workspace_is_attributed_and_a_foreign_one_is_not() {
    // One row that names this workspace's own root, next to the POSIX rows the shared
    // seeder writes: the attribution has to separate the two, not just drop everything.
    let fixture = fixture(0).await;
    let root = fixture._temp.path().join("workspace");
    seed_legacy_memory_rows(&fixture.paths, 1)
        .await
        .expect("seed the legacy memory source");
    insert_legacy_row(
        &fixture.paths.memories_database_file(),
        "thread-here",
        &root.to_string_lossy(),
    );
    let report = host_of(&fixture)
        .await
        .app()
        .preview_legacy(WORKSPACE_ID)
        .await
        .expect("a preview must be readable");
    assert_eq!(report.fingerprint.row_count, 2);
    assert_eq!(report.attributed.len(), 1, "one row names this workspace");
    assert_eq!(report.attributed[0].thread_id, "thread-here");
    assert!(!report.attributed[0].content_hash.is_empty());
    // The seeded POSIX row cannot be normalized on this host, so it is never attributed to
    // this workspace and travels as an unattributed item.
    assert!(report
        .unattributed
        .iter()
        .any(|row| row.key == "legacy-thread-0" && row.reason == "unnormalizable_path"));
    assert!(!report
        .diagnostics
        .iter()
        .any(|code| code == "workspace_root_unresolvable"));
}

#[tokio::test]
async fn a_workspace_root_that_cannot_be_normalized_is_reported() {
    // The rows are readable and the source is fresh, but the workspace root the attribution
    // compares against is gone: the report must say so instead of returning an empty
    // attributed list a surface would read as "this workspace has no legacy content".
    let fixture = fixture(1).await;
    let root = fixture._temp.path().join("workspace");
    std::fs::remove_dir_all(&root).expect("remove the workspace root");
    let report = host_of(&fixture)
        .await
        .app()
        .preview_legacy(WORKSPACE_ID)
        .await
        .expect("a preview must be readable");
    assert!(report.attributed.is_empty());
    assert_eq!(report.fingerprint.row_count, 1);
    assert!(
        report
            .diagnostics
            .iter()
            .any(|code| code == "workspace_root_unresolvable"),
        "{:?}",
        report.diagnostics
    );
}

#[tokio::test]
async fn an_unreadable_record_is_reported_as_unknown_and_not_as_off() {
    let fixture = fixture(0).await;
    let seeded = enable_workspace(&fixture.paths, WORKSPACE_ID)
        .await
        .expect("seed one enabled record");
    assert_eq!(seeded.generation(), 1);
    // Exactly what a rollback to an older binary sees when a newer build wrote the record:
    // the document declares a schema version this build does not accept.
    let path = single_control_record(&fixture.paths);
    let mut document: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).expect("read the record"))
            .expect("the record is JSON");
    document["schema_version"] = serde_json::json!(CONTROL_SCHEMA_VERSION + 1);
    std::fs::write(&path, serde_json::to_vec(&document).expect("encode the record"))
        .expect("rewrite the record");
    let hand_patched = std::fs::read(&path).expect("read the record back");

    let host = host_of(&fixture).await;
    let row = host
        .app()
        .scope_status(WORKSPACE_ID)
        .await
        .expect("a workspace with an unreadable record must still be projectable");
    assert_eq!(row.tier, "off", "off is the fail-closed placeholder here");
    assert_eq!(row.availability, "control_unreadable");
    assert_eq!(row.control_fault.as_deref(), Some("schema_version_unsupported"));
    assert!(!row.degraded);
    assert_eq!(row.generation, None, "an unreadable record has no authority");
    assert_eq!(row.migration, None);
    // The batch projection answers the same way, and neither read rewrites the document.
    let status = host.app().status().await;
    let projected = status
        .scopes
        .iter()
        .find(|row| row.workspace_id == WORKSPACE_ID)
        .expect("the pass must report the workspace");
    assert_eq!(projected.availability, "control_unreadable");
    assert_eq!(
        projected.control_fault.as_deref(),
        Some("schema_version_unsupported")
    );
    assert_eq!(
        std::fs::read(&path).expect("read the record"),
        hand_patched,
        "projecting an unreadable record must not rewrite it"
    );
}

/// One `status()` call reads the two host-wide facts once for all of its rows.
///
/// The catalogue read parses the whole registry, so a projection that repeated it per
/// row would cost one full registry parse for every scope. This asserts the batch read
/// against the host's own counters: one `status()` call spends exactly one registry read
/// and one anchor read however many rows it projects, while the single-workspace
/// projection keeps spending one of each on its own workspace.
#[tokio::test]
async fn status_reads_the_catalog_and_anchor_once_for_all_scopes() {
    const WORKSPACES: usize = 3;

    let temp = tempfile::tempdir().expect("temporary root");
    let paths = test_path_manager(&temp.path().join("user"));
    for index in 0..WORKSPACES {
        let workspace_id = format!("workspace-{index}");
        let root = temp.path().join("workspaces").join(&workspace_id);
        seed_local_workspace(&paths, &workspace_id, &root)
            .await
            .expect("seed one local workspace");
    }
    // The anchor is minted through its owner, so this host can name a scope for every
    // seeded workspace. Every scope stays OFF, so no standby worker performs reads of its
    // own while the counters below are compared.
    HostAnchorStore::new(paths.workspace_intelligence_dir())
        .ensure()
        .await
        .expect("the fixture anchor is mintable");
    let host = WorkspaceIntelligenceHost::bootstrap(
        Arc::clone(&paths),
        None,
        WorkspaceIntelligenceHostSurface::Desktop,
        RuntimeDeployment::Embedded,
    )
    .await;
    let app = host.app();
    assert_eq!(app.status().await.scopes.len(), WORKSPACES);

    let catalog_reads = host.catalog_reads_for_tests();
    let anchor_reads = host.anchor_reads_for_tests();
    let status = app.status().await;
    assert_eq!(status.scopes.len(), WORKSPACES);
    assert_eq!(
        host.catalog_reads_for_tests() - catalog_reads,
        1,
        "one status() call reads the registry once for every row"
    );
    assert_eq!(
        host.anchor_reads_for_tests() - anchor_reads,
        1,
        "one status() call reads the anchor once for every row"
    );

    // The single-workspace projection is unchanged: it resolves one workspace and reads
    // both host-wide facts for that one scope.
    let catalog_reads = host.catalog_reads_for_tests();
    let anchor_reads = host.anchor_reads_for_tests();
    for index in 0..WORKSPACES {
        app.scope_status(&format!("workspace-{index}"))
            .await
            .expect("a catalogued workspace must be projectable");
    }
    assert_eq!(
        host.catalog_reads_for_tests() - catalog_reads,
        WORKSPACES,
        "the single-workspace projection keeps its own per-workspace read"
    );
    assert_eq!(host.anchor_reads_for_tests() - anchor_reads, WORKSPACES);
}

/// The batch projection and the single-workspace projection describe the same rows.
///
/// `status()` resolves every row against one snapshot of the host-wide facts while
/// `scope_status()` reads those facts for its own workspace. Five shapes of row must
/// therefore come back identical from both: an enabled scope with a stored execution
/// binding, an OFF scope with a stored record, a catalogued scope without any record, a
/// record this build cannot decode, and a workspace this host can never name a scope for
/// at all.
#[tokio::test]
async fn status_over_many_scopes_matches_scope_status_row_by_row() {
    const ENABLED: &str = "workspace-enabled";
    const OFF: &str = "workspace-off";
    const CORRUPT: &str = "workspace-corrupt";
    const PLAIN: &str = "workspace-plain";
    const ASSISTANT: &str = "workspace-assistant";

    let temp = tempfile::tempdir().expect("temporary root");
    let paths = test_path_manager(&temp.path().join("user"));
    for workspace_id in [ENABLED, OFF, CORRUPT, PLAIN] {
        let root = temp.path().join("workspaces").join(workspace_id);
        seed_local_workspace(&paths, workspace_id, &root)
            .await
            .expect("seed one local workspace");
    }
    let assistant_root = temp.path().join("assistants").join(ASSISTANT);
    seed_assistant_workspace(&paths, ASSISTANT, &assistant_root)
        .await
        .expect("seed one assistant workspace");
    // The enabled scope carries the execution binding an enable writes, so its row is a
    // real enabled projection rather than a fail-closed placeholder.
    let seeded = enable_workspace(&paths, ENABLED)
        .await
        .expect("seed one enabled record");
    assert_eq!(seeded.generation(), 1);
    let off_record = off_record_written_for(&paths, OFF).await;
    assert!(off_record.exists(), "the OFF scope keeps its stored record");
    let corrupt_record = off_record_written_for(&paths, CORRUPT).await;
    raise_record_schema_version(&corrupt_record);

    let host = WorkspaceIntelligenceHost::bootstrap(
        Arc::clone(&paths),
        None,
        WorkspaceIntelligenceHostSurface::Desktop,
        RuntimeDeployment::Embedded,
    )
    .await;
    let app = host.app();
    let status = app.status().await;
    let mut projected: Vec<&str> = status
        .scopes
        .iter()
        .map(|row| row.workspace_id.as_str())
        .collect();
    projected.sort_unstable();
    let mut expected = [ENABLED, OFF, CORRUPT, PLAIN, ASSISTANT];
    expected.sort_unstable();
    assert_eq!(projected, expected, "every seeded workspace is projected once");

    // The two corner rows carry the fault their own read produced, so a comparison that
    // silently projected both sides as a healthy "off" could not pass.
    let corrupt_row = row_of(&status, CORRUPT);
    assert_eq!(corrupt_row.availability, "control_unreadable");
    assert_eq!(
        corrupt_row.control_fault.as_deref(),
        Some("schema_version_unsupported")
    );
    let assistant_row = row_of(&status, ASSISTANT);
    assert_eq!(assistant_row.availability, "control_unreadable");
    assert_eq!(
        assistant_row.control_fault.as_deref(),
        Some("assistant_workspace")
    );
    assert_eq!(
        assistant_row.host_state.as_deref(),
        Some("assistant_workspace")
    );
    // The refusal branch is covered too, not just the control-fault column: a scope this
    // host could not name at all reports the refusal's own code on its cursor and no
    // policy whatsoever, so no surface can read the row as a record that merely holds
    // nothing.
    assert_eq!(assistant_row.cursor.state, "unavailable");
    assert!(assistant_row.cursor.fault.is_some());
    assert!(
        assistant_row.policy.is_none(),
        "an unreadable record must project no policy at all"
    );

    // A workspace this host can never name a scope for cannot be projected on its own at
    // all. The batch keeps its row and has to name this very cause, so the two
    // projections are compared through the refusal's own code for that row.
    let refused = app
        .scope_status(ASSISTANT)
        .await
        .expect_err("an assistant workspace is never a scope of its own");
    assert_eq!(refused.code(), "assistant_workspace");

    for row in &status.scopes {
        match app.scope_status(&row.workspace_id).await {
            Ok(single) => assert_eq!(&single, row, "row for {}", row.workspace_id),
            Err(refusal) => assert_eq!(
                row.control_fault.as_deref(),
                Some(refusal.code()),
                "row for {}",
                row.workspace_id
            ),
        }
    }
}

/// A broken anchor document never hides what the catalogue already decided.
///
/// The admission decides the workspace before it consults the storage anchor: the catalogue
/// classification and the unrenderable-main-path check both answer first, so an unreadable
/// anchor is a cause this projection reports for a workspace this host could otherwise name.
/// It must never become a blanket refusal that swallows "unsupported" or "not in this
/// catalogue", which is what reading the anchor up front for the whole batch would do.
#[tokio::test]
async fn an_unreadable_anchor_does_not_pre_empt_the_catalogue_classification() {
    const PLAIN: &str = "workspace-plain";
    const ASSISTANT: &str = "workspace-assistant";
    const UNCATALOGUED: &str = "workspace-not-catalogued";

    let temp = tempfile::tempdir().expect("temporary root");
    let paths = test_path_manager(&temp.path().join("user"));
    seed_local_workspace(&paths, PLAIN, &temp.path().join("workspaces").join(PLAIN))
        .await
        .expect("seed one local workspace");
    seed_assistant_workspace(
        &paths,
        ASSISTANT,
        &temp.path().join("assistants").join(ASSISTANT),
    )
    .await
    .expect("seed one assistant workspace");
    // The pass enumerates the scopes while the anchor is still readable, so both rows exist
    // for the projection below. The anchor is minted through its owner, like production
    // bootstrap finds it.
    HostAnchorStore::new(paths.workspace_intelligence_dir())
        .ensure()
        .await
        .expect("the fixture anchor is mintable");
    let host = WorkspaceIntelligenceHost::bootstrap(
        Arc::clone(&paths),
        None,
        WorkspaceIntelligenceHostSurface::Desktop,
        RuntimeDeployment::Embedded,
    )
    .await;
    let anchor = paths.workspace_intelligence_dir().join(HOST_ANCHOR_FILE_NAME);
    assert!(anchor.exists(), "the fixture minted one anchor");
    std::fs::write(&anchor, b"not an anchor").expect("break the anchor document");
    let app = host.app();

    // A catalogue refusal stays the answer for a workspace the catalogue already decided.
    let unsupported = app
        .scope_status(ASSISTANT)
        .await
        .expect_err("an assistant workspace is never a scope of its own");
    assert_eq!(unsupported.code(), "assistant_workspace");
    let missing = app
        .scope_status(UNCATALOGUED)
        .await
        .expect_err("a workspace outside the catalogue cannot be projected");
    assert_eq!(missing.code(), "workspace_not_found");

    // Only a workspace this host could otherwise name pays the anchor read, and it is the
    // anchor document that refuses it.
    let unreadable = app
        .scope_status(PLAIN)
        .await
        .expect_err("the anchor document cannot name a scope any more");
    assert_eq!(unreadable.code(), "anchor_unreadable");

    // The batch rows tell the same story, one anchor read for the whole call.
    let status = app.status().await;
    let assistant_row = row_of(&status, ASSISTANT);
    assert_eq!(
        assistant_row.control_fault.as_deref(),
        Some("assistant_workspace")
    );
    let plain_row = row_of(&status, PLAIN);
    assert_eq!(plain_row.control_fault.as_deref(), Some("anchor_unreadable"));
    // The same refusal branch as the assistant row above: the anchor read failed, so the
    // cursor and the policy answer for a scope that was never read, not for one that was
    // read and found empty.
    assert_eq!(plain_row.cursor.state, "unavailable");
    assert!(plain_row.cursor.fault.is_some());
    assert!(
        plain_row.policy.is_none(),
        "an unreadable record must project no policy at all"
    );
}

/// Manual performance measurement, not a CI gate: what one `status()` projection costs
/// against the number of enumerated scopes.
///
/// `status()` reads the catalogue and the anchor once for a whole call, and every row
/// then reads its own control record, so the cost is exactly one full registry parse plus
/// one small record read per scope. This measurement answered the "the per-row registry
/// parse is too slow past a hundred scopes" question, and the number it guards is that
/// the one registry read stays one read however many rows the call projects. Measured on
/// this machine after that batch read landed, five timed calls per fixture:
/// `N=10 median_ms=2.8`, `N=100 median_ms=17.3`, `N=500 median_ms=71.4`. The same
/// fixtures measured 10.6 ms, 54-593 ms and 8.3 s while every row still parsed the whole
/// registry.
///
/// Every fixture scope is OFF, which keeps a standby worker from running passes during
/// the timed calls. For each count it prints `N=<n> median_ms=<x>` from five timed calls,
/// their individual times and the fixture's registry size. Run it by hand with:
///
/// ```text
/// cargo test --locked -p openbitfun-core --no-default-features \
///     --features workspace-intelligence-host,agent-runtime,test-support \
///     --lib -- measure_app_status_cost_by_scope_count --ignored --nocapture
/// ```
#[ignore = "manual performance measurement; seeds up to 500 workspace records"]
#[tokio::test]
async fn measure_app_status_cost_by_scope_count() {
    use std::time::{Duration, Instant};

    fn median_of(mut times: Vec<Duration>) -> Duration {
        times.sort();
        times[times.len() / 2]
    }

    for count in [10usize, 100, 500] {
        let temp = tempfile::tempdir().expect("temporary root");
        let paths = test_path_manager(&temp.path().join("user"));
        let fixture_start = Instant::now();
        for index in 0..count {
            let workspace_id = format!("workspace-{index:04}");
            let root = temp.path().join("workspaces").join(&workspace_id);
            seed_local_workspace(&paths, &workspace_id, &root)
                .await
                .expect("seed one local workspace");
        }
        // The anchor is minted through its owner, so every scope can be named, and no scope
        // is enabled, so no standby worker is spawned and nothing but this measurement
        // reads while the calls below are timed.
        HostAnchorStore::new(paths.workspace_intelligence_dir())
            .ensure()
            .await
            .expect("the fixture anchor is mintable");
        let fixture_ms = fixture_start.elapsed().as_secs_f64() * 1_000.0;
        let catalog_bytes = std::fs::metadata(paths.user_data_dir().join("workspace_data.json"))
            .map(|metadata| metadata.len())
            .unwrap_or(0);

        let host = WorkspaceIntelligenceHost::bootstrap(
            Arc::clone(&paths),
            None,
            WorkspaceIntelligenceHostSurface::Desktop,
            RuntimeDeployment::Embedded,
        )
        .await;
        // Bootstrap already runs one pass; this second one makes the book rows independent
        // of that detail.
        host.evaluate_for_tests().await;
        let app = host.app();
        let warm = app.status().await;
        assert_eq!(warm.scopes.len(), count, "every seeded scope is projected");

        let mut times = Vec::with_capacity(5);
        for _ in 0..5 {
            let start = Instant::now();
            let status = app.status().await;
            times.push(start.elapsed());
            assert_eq!(status.scopes.len(), count);
        }
        let median_ms = median_of(times.clone()).as_secs_f64() * 1_000.0;
        let runs_ms: Vec<f64> = times
            .iter()
            .map(|time| (time.as_secs_f64() * 1_000.0 * 10.0).round() / 10.0)
            .collect();
        eprintln!("N={count} median_ms={median_ms:.1}");
        eprintln!("N={count} runs_ms={runs_ms:?}");
        eprintln!("N={count} fixture_ms={fixture_ms:.1} catalog_bytes={catalog_bytes}");
        drop(app);
        drop(host);
        drop(temp);
    }
}

/// The OFF switch keeps the partition and everything the enable committed, and switching
/// the workspace back on costs a fresh source and authority check.
///
/// Regression this catches: an OFF path that deletes, truncates or rewrites the cognition
/// partition (rolling back content the user already committed), a governance pass that keeps
/// writing a cursor or an entry into a scope that reads off, a `confirm_enable` that can be
/// replayed straight after a disable without a new preparation, and a re-enable that
/// accepts a preview taken against a source that has since moved.
#[tokio::test]
async fn a_disabled_workspace_keeps_its_partition_and_a_re_enable_rechecks_the_source() {
    const SECOND_DECISION_KEY: &str = "decision-2";

    let fixture = fixture(2).await;
    let host = host_of(&fixture).await;
    let app = host.app();

    // ON: one confirmation stores the decision, switches the scope on and opens one partition.
    app.prepare_enable(WORKSPACE_ID)
        .await
        .expect("the preparation must succeed");
    let enabled = app
        .confirm_enable(WORKSPACE_ID, decision_input(&fixture.paths))
        .await
        .expect("the confirmation must succeed");
    assert_eq!(enabled.outcome, "enabled");
    let enabled_generation = enabled.generation.expect("a confirmed enable reports its generation");
    assert_eq!(partitions(&fixture.paths), 1);

    // OFF: the partition survives, the committed decision stays readable, and this host now
    // reports the scope as off under the generation the disable wrote.
    let disabled = app
        .disable(WORKSPACE_ID, enabled_generation)
        .await
        .expect("the disable must succeed");
    assert!(disabled.changed);
    assert_eq!(partitions(&fixture.paths), 1, "OFF never deletes the partition");
    let row = app
        .scope_status(WORKSPACE_ID)
        .await
        .expect("a disabled workspace must stay projectable");
    assert_eq!(row.tier, "off");
    assert_eq!(row.availability, "available");
    assert_eq!(row.generation, Some(disabled.generation));
    let committed = row
        .migration
        .expect("the decision the enable committed is not rolled back by OFF");
    assert_eq!(committed.idempotency_key, DECISION_KEY);
    assert_eq!(committed.assignment_counts.keep_shared, 1);

    // A governance pass over a workspace that reads off writes nothing into its partition:
    // no cursor advance and no new entry. The digest is the whole store, so either would
    // change it.
    let digest_after_off = partition_digest(&fixture.paths);
    host.evaluate_for_tests().await;
    host.evaluate_for_tests().await;
    assert_eq!(
        partition_digest(&fixture.paths),
        digest_after_off,
        "a pass over an off scope must write nothing into its partition"
    );
    let still_off = app
        .scope_status(WORKSPACE_ID)
        .await
        .expect("a disabled workspace must stay projectable");
    assert_eq!(still_off.tier, "off");

    // Restoring the switch is not a toggle: the OFF left nothing prepared, so a confirmation
    // without a fresh preparation is refused instead of reusing the old one.
    let unprepared = app
        .confirm_enable(
            WORKSPACE_ID,
            decision_input_for(&fixture.paths, SECOND_DECISION_KEY),
        )
        .await
        .expect_err("a disabled workspace is not prepared for a confirmation");
    assert_eq!(unprepared, AppRefusal::NotPrepared);
    assert_eq!(partition_digest(&fixture.paths), digest_after_off);

    // A fresh preparation plus a preview taken before the legacy source moved is refused,
    // and the workspace keeps exactly the state OFF left it in.
    app.prepare_enable(WORKSPACE_ID)
        .await
        .expect("the preparation must succeed");
    let stale = decision_input_for(&fixture.paths, SECOND_DECISION_KEY);
    append_legacy_row(&fixture.paths.memories_database_file());
    let moved = app
        .confirm_enable(WORKSPACE_ID, stale)
        .await
        .expect_err("a preview from before the source moved must refuse");
    assert_eq!(moved, AppRefusal::SourceChanged);
    let after_refusal = app
        .scope_status(WORKSPACE_ID)
        .await
        .expect("a refused confirmation leaves a projectable workspace");
    assert_eq!(after_refusal.tier, "off");
    assert_eq!(after_refusal.generation, Some(disabled.generation));
    assert_eq!(
        after_refusal
            .migration
            .expect("the refused confirmation kept the previous decision")
            .idempotency_key,
        DECISION_KEY
    );
    assert_eq!(
        partition_digest(&fixture.paths),
        digest_after_off,
        "a refused confirmation writes nothing"
    );
    assert_eq!(partitions(&fixture.paths), 1);

    // The same source, read again through a fresh preview, does confirm: the re-enable
    // re-observes the source instead of recomputing the stored decision.
    let _ = app.cancel_enable(WORKSPACE_ID).await;
    app.prepare_enable(WORKSPACE_ID)
        .await
        .expect("a refused confirmation must not keep the scope lease");
    let reenabled = app
        .confirm_enable(
            WORKSPACE_ID,
            decision_input_for(&fixture.paths, SECOND_DECISION_KEY),
        )
        .await
        .expect("a fresh preview must confirm");
    assert_eq!(reenabled.outcome, "enabled");
    assert!(
        reenabled
            .generation
            .expect("a confirmed enable reports its generation")
            > disabled.generation,
        "the re-enable writes a strictly newer generation"
    );
    assert_eq!(
        partitions(&fixture.paths),
        1,
        "the re-enable reuses the partition instead of creating a second one"
    );
}

/// One workspace of a main project can be switched on and off without its sibling reading
/// any different and without the legacy source being touched.
///
/// Both records name the same project root, which is the shape the design calls "the same
/// main project": two workspaces over one repository.
///
/// Regression this catches: a control write, a partition or a latch that leaks from one
/// workspace to another of the same project (a second control record or partition where
/// only the switched workspace may have one), and any enable/disable path that rewrites
/// the legacy Memory database or attributes another workspace's rows to the sibling. A
/// record addressed by the project root instead of the scope would simply be invisible
/// to the sibling's reads, so it is the record count that catches it, not the sibling row.
#[tokio::test]
async fn a_sibling_workspace_of_the_same_project_stays_off_and_untouched() {
    const SIBLING: &str = "workspace-sibling";

    let temp = tempfile::tempdir().expect("temporary root");
    let paths = test_path_manager(&temp.path().join("user"));
    let root = temp.path().join("workspace");
    seed_local_workspace(&paths, WORKSPACE_ID, &root)
        .await
        .expect("seed this workspace");
    seed_local_workspace(&paths, SIBLING, &root)
        .await
        .expect("seed the sibling workspace over the same project root");
    seed_legacy_memory_rows(&paths, 1)
        .await
        .expect("seed the legacy memory source");
    // One row names the shared project root, so both workspaces can attribute it and a
    // changed attribution is observable rather than invisible.
    insert_legacy_row(
        &paths.memories_database_file(),
        "thread-shared",
        &root.to_string_lossy(),
    );
    let legacy_bytes = std::fs::read(paths.memories_database_file())
        .expect("the legacy database must be readable");

    let host = WorkspaceIntelligenceHost::bootstrap(
        Arc::clone(&paths),
        None,
        WorkspaceIntelligenceHostSurface::Desktop,
        RuntimeDeployment::Embedded,
    )
    .await;
    let app = host.app();
    let sibling_before = app
        .preview_legacy(SIBLING)
        .await
        .expect("the sibling preview must be readable");
    assert_eq!(
        sibling_before.attributed.len(),
        1,
        "the shared row is attributed to the sibling as well"
    );
    assert_eq!(sibling_before.attributed[0].thread_id, "thread-shared");

    // Switch this workspace on and off again, end to end through the facade.
    app.prepare_enable(WORKSPACE_ID)
        .await
        .expect("the preparation must succeed");
    let enabled = app
        .confirm_enable(WORKSPACE_ID, decision_input(&paths))
        .await
        .expect("the confirmation must succeed");
    let disabled = app
        .disable(
            WORKSPACE_ID,
            enabled.generation.expect("a confirmed enable reports its generation"),
        )
        .await
        .expect("the disable must succeed");
    assert!(disabled.changed);

    // The sibling never gained a switch of its own: it has no control record at all, so
    // nothing is left behind for it to read, and its projection stays OFF with no authority.
    let sibling_scope = scope_key_of(&paths, SIBLING).await;
    let sibling_record = control_store(&paths)
        .read(&sibling_scope)
        .await
        .expect("the control root must stay readable");
    assert!(
        sibling_record.is_none(),
        "one workspace's switch stores no record for its sibling"
    );
    let sibling_row = app
        .scope_status(SIBLING)
        .await
        .expect("the sibling must stay projectable");
    assert_eq!(sibling_row.tier, "off");
    assert_eq!(sibling_row.availability, "available");
    assert_eq!(sibling_row.generation, None);
    assert_eq!(sibling_row.migration, None);

    // It also reads exactly what it read before this workspace was touched, and the legacy
    // source those rows come from is byte-identical.
    let sibling_after = app
        .preview_legacy(SIBLING)
        .await
        .expect("the sibling preview must still be readable");
    assert_eq!(
        sibling_after, sibling_before,
        "the sibling's projection of the shared legacy source is unchanged"
    );
    assert_eq!(
        std::fs::read(paths.memories_database_file()).expect("read the legacy database back"),
        legacy_bytes,
        "switching one workspace on and off never rewrites the legacy source"
    );
    // Exactly one partition and one control record exist in this user-data root, and both
    // belong to the workspace that was switched on: a write keyed on the shared project
    // root would show up here as a second record.
    assert_eq!(partitions(&paths), 1);
    assert_eq!(control_records(&paths), 1);
}

/// A decision that defers recall is visible in the projection a surface renders.
///
/// Regression this catches: a `defer_recall` assignment that is validated and stored but
/// counted nowhere (so the page cannot say "this content is not recalled yet"), and the
/// camel-case wire key a surface reads disappearing from the status payload.
#[tokio::test]
async fn a_deferred_recall_decision_is_visible_in_the_projected_counts() {
    let fixture = fixture(2).await;
    let host = host_of(&fixture).await;
    let app = host.app();
    app.prepare_enable(WORKSPACE_ID)
        .await
        .expect("the preparation must succeed");
    let mut decision = decision_input(&fixture.paths);
    decision.assignments = vec![
        AssignmentInput {
            kind: "keep_shared".to_owned(),
            key: "legacy-thread-0".to_owned(),
            workspace: None,
        },
        AssignmentInput {
            kind: "defer_recall".to_owned(),
            key: "legacy-thread-1".to_owned(),
            workspace: None,
        },
    ];
    let report = app
        .confirm_enable(WORKSPACE_ID, decision)
        .await
        .expect("a decision that defers recall must confirm");
    assert_eq!(report.outcome, "enabled");

    let row = app
        .scope_status(WORKSPACE_ID)
        .await
        .expect("the enabled workspace must be projectable");
    let migration = row.migration.expect("the confirmation stored a decision");
    assert_eq!(migration.assignment_counts.keep_shared, 1);
    assert_eq!(migration.assignment_counts.assign_to, 0);
    assert_eq!(
        migration.assignment_counts.defer_recall, 1,
        "a deferred assignment must be counted"
    );

    // The batch projection carries the same counts, under the key a surface reads.
    let status = app.status().await;
    let projected = row_of(&status, WORKSPACE_ID)
        .migration
        .clone()
        .expect("the pass projects the stored decision");
    assert_eq!(projected.assignment_counts.defer_recall, 1);
    let json = serde_json::to_string(&status).expect("the status must serialize");
    assert!(json.contains("\"deferRecall\":1"), "{json}");
}

/// A scope that holds no partition projects an absent cursor, and reading it creates nothing.
///
/// Regression this catches: a status projection that opens, initializes or "repairs" the
/// cognition root just to answer whether one exact scope holds a cursor, and a legitimate
/// "nothing to resume from" answer that arrives as a fault or as `unavailable` instead of as
/// an observed absence.
#[tokio::test]
async fn status_projects_an_absent_cursor_without_creating_a_partition() {
    let fixture = fixture(0).await;
    let host = host_of(&fixture).await;

    let row = host
        .app()
        .scope_status(WORKSPACE_ID)
        .await
        .expect("a workspace without a partition must be projectable");
    assert_eq!(row.cursor.state, "absent", "{:?}", row.cursor);
    assert_eq!(
        row.cursor.fault, None,
        "an unseeded scope is an absence, not a fault: {:?}",
        row.cursor
    );
    // Nothing was seeded, so nothing may appear: this read observes one exact scope and is
    // never a reason to open, create or repair a partition.
    assert!(
        !fixture.paths.workspace_intelligence_cognition_dir().exists(),
        "projecting an absent cursor must not create the cognition root"
    );
}

/// A stored cursor is projected as the state alone; no value and no location travels.
///
/// Regression this catches: a projection that carries the opaque cursor text, the incarnation
/// token, the cognition root or the partition name into a surface (each one either a
/// resumption secret or a filesystem location), and a stored cursor that is reported as
/// absent so the surface tells the user to start over.
#[tokio::test]
async fn status_projects_a_persisted_cursor_without_revealing_it() {
    const CURSOR: &str = "cursor-7-secret";
    const TOKEN: &str = "token-9-secret";

    let fixture = fixture(0).await;
    let host = host_of(&fixture).await;
    // The store names its records after a private hash of the scope, so the fixture seeds the
    // partition through the scope this host can name for the workspace.
    HostAnchorStore::new(fixture.paths.workspace_intelligence_dir())
        .ensure()
        .await
        .expect("the fixture anchor is mintable");
    let scope = scope_key_of(&fixture.paths, WORKSPACE_ID).await;
    seed_partition_cursor(&fixture.paths, &scope, CURSOR, TOKEN);

    let row = host
        .app()
        .scope_status(WORKSPACE_ID)
        .await
        .expect("a workspace with a stored cursor must be projectable");
    assert_eq!(row.cursor.state, "persisted", "{:?}", row.cursor);
    assert_eq!(row.cursor.fault, None, "{:?}", row.cursor);

    // State only: the row must not carry the cursor text, the incarnation token, the
    // cognition root or the partition digest, so rendering it can neither resume a stale
    // cursor nor point at a private file.
    let wire = serde_json::to_string(&row).expect("the row must serialize");
    let cognition_root_path = fixture.paths.workspace_intelligence_cognition_dir();
    let cognition_root = cognition_root_path.to_string_lossy().to_string();
    let escaped_root = serde_json::to_string(&cognition_root).expect("encode the path");
    let partition_stem = single_partition_file(&fixture.paths)
        .file_stem()
        .map(|stem| stem.to_string_lossy().to_string())
        .expect("the partition file has a stem");
    for secret in [
        CURSOR,
        TOKEN,
        cognition_root.as_str(),
        escaped_root.trim_matches('"'),
        partition_stem.as_str(),
    ] {
        assert!(
            !wire.contains(secret),
            "the projected row leaked {secret:?}: {wire}"
        );
    }
}

/// An unreadable partition reports its stable code and no path, never the record's location.
///
/// Regression this catches: a projection that reports the store's own error message instead of
/// its machine-readable code (that message carries the record path, so a surface would render
/// a user's private directory), and a readable-absence fallback that reports a corrupt record
/// as `absent`, telling the surface there is nothing to resume from when the data is intact.
#[tokio::test]
async fn an_unreadable_cognition_partition_reports_a_stable_code_without_a_path() {
    let fixture = fixture(0).await;
    let host = host_of(&fixture).await;
    HostAnchorStore::new(fixture.paths.workspace_intelligence_dir())
        .ensure()
        .await
        .expect("the fixture anchor is mintable");
    let scope = scope_key_of(&fixture.paths, WORKSPACE_ID).await;
    seed_partition_cursor(&fixture.paths, &scope, "cursor-7-secret", "token-9-secret");
    // A document this build cannot decode: the record still exists and its content is intact
    // for a build that can read it, so the projection may not claim there is nothing there.
    let partition = single_partition_file(&fixture.paths);
    std::fs::write(&partition, b"not a database").expect("corrupt the partition");

    let row = host
        .app()
        .scope_status(WORKSPACE_ID)
        .await
        .expect("a workspace with an unreadable partition must be projectable");
    assert_eq!(row.cursor.state, "unavailable", "{:?}", row.cursor);
    assert!(row.cursor.fault.is_some(), "an unreadable record must name a code: {:?}", row.cursor);

    // The code travels; the record name and its location do not.
    let wire = serde_json::to_string(&row).expect("the row must serialize");
    assert!(!wire.contains(".sqlite"), "the row leaked a record name: {wire}");
    assert!(!wire.contains(&partition.to_string_lossy().to_string()), "{wire}");
    // The separator of this host's temporary root is the one a leaked path would carry.
    let temp_root = fixture._temp.path().to_string_lossy().to_string();
    let separator = if temp_root.contains('\\') { '\\' } else { '/' };
    assert!(!wire.contains(separator), "the row leaked a path: {wire}");
}

/// The saved policy of one control record is projected as three domain rows plus one
/// approval mode, and the stored timeout never leaves the record.
///
/// Regression this catches: a projection that renders the caller-owned payload back to a
/// surface (the stored `timeout_ms` belongs to the record's approval decision, not to a
/// display), a domain list that grows, shrinks or reorders, and a read path that rewrites
/// or normalizes the payload it just projected.
#[tokio::test]
async fn the_saved_policy_projects_domains_and_the_approval_mode_without_its_timeout() {
    let fixture = fixture(0).await;
    let seeded = enable_workspace(&fixture.paths, WORKSPACE_ID)
        .await
        .expect("seed one enabled record");
    // `collaboration` is deliberately absent from this payload: a domain the record never
    // mentioned must project as the same closed `off` row a disabled one does, so the
    // fixture proves the projection reads the parse rules rather than repeating the keys
    // it happened to write.
    // Two keys this build does not model ride along with the ones it does: a top-level
    // `future` block and a per-domain `hint`. A payload built only from known keys would
    // round-trip even through a read path that rebuilt it key by key, so these are what
    // make the verbatim assertion at the end mean something.
    let policy = serde_json::json!({
        "domains": { "memory": { "enabled": true, "autonomy": "low_risk_auto" },
                     "cron": { "enabled": false, "hint": "v9" } },
        "approval": { "mode": "auto_timeout", "timeout_ms": 1234567890123u64 },
        "future": { "flag": true },
    });
    write_record(
        &fixture.paths,
        ControlGenerationExpectation::Exactly(seeded.generation()),
        WorkspaceIntelligenceControlPatch {
            policy: ControlFieldUpdate::Set(policy.clone()),
            ..Default::default()
        },
    )
    .await;

    let host = host_of(&fixture).await;
    let row = host
        .app()
        .scope_status(WORKSPACE_ID)
        .await
        .expect("a workspace with a saved policy must be projectable");
    let report = row
        .policy
        .as_ref()
        .unwrap_or_else(|| panic!("a readable record must project its policy: {row:?}"));
    assert!(report.present, "the payload is stored, so it is present: {report:?}");
    let domains: Vec<&str> = report.domains.iter().map(|row| row.domain.as_str()).collect();
    assert_eq!(domains, ["memory", "cron", "collaboration"]);
    // memory: on, under the autonomy bound the payload stored.
    assert_eq!(report.domains[0].state, "active", "{report:?}");
    assert_eq!(report.domains[0].autonomy.as_deref(), Some("low_risk_auto"));
    assert_eq!(report.domains[0].fault, None, "{report:?}");
    // cron: stored disabled, which ignores whatever autonomy content it carried.
    assert_eq!(report.domains[1].state, "off", "{report:?}");
    assert_eq!(report.domains[1].autonomy, None, "{report:?}");
    assert_eq!(report.domains[1].fault, None, "{report:?}");
    // collaboration: absent from the payload, and projected as the same closed state
    // rather than as a fault or a missing row.
    assert_eq!(report.domains[2].state, "off", "{report:?}");
    assert_eq!(report.domains[2].autonomy, None, "{report:?}");
    assert_eq!(report.domains[2].fault, None, "{report:?}");
    assert_eq!(report.approval.mode, "auto_timeout", "{report:?}");
    assert_eq!(report.approval.fault, None, "{report:?}");

    // The mode travels and the stored duration does not. The mode code itself contains the
    // substring "timeout", so the row is pinned to that one occurrence: no `timeout_ms`,
    // no camelCase `timeoutMs` and no second countdown text anywhere in it.
    let wire = serde_json::to_string(&row).expect("the row must serialize");
    assert!(
        !wire.contains("1234567890123"),
        "the row leaked the stored duration: {wire}"
    );
    assert_eq!(
        wire.matches("timeout").count(),
        1,
        "the approval mode must be the only timeout text in the row: {wire}"
    );
    assert!(wire.contains(r#""mode":"auto_timeout""#), "{wire}");

    // The projection is read-only over the caller-owned payload: the stored document still
    // holds exactly what was written, unknown keys and the stored duration included. This
    // equality is what proves unknown keys are not rewritten — the unmodelled `future`
    // block and the cron `hint` are still there, so a read path that dropped them or
    // rebuilt the payload from the keys it models could not pass.
    let stored = std::fs::read(single_control_record(&fixture.paths))
        .expect("the fixture holds one control record");
    let document: serde_json::Value =
        serde_json::from_slice(&stored).expect("the record is JSON");
    assert_eq!(document["policy"], policy, "a projection must never rewrite the payload");
}

/// An unreadable control record projects no policy at all.
///
/// Regression this catches: reporting the closed policy for a record this build cannot
/// decode, which would tell a surface that a configured workspace is switched off instead
/// of that its saved policy is unknown.
#[tokio::test]
async fn an_unreadable_control_record_projects_no_policy() {
    let fixture = fixture(0).await;
    enable_workspace(&fixture.paths, WORKSPACE_ID)
        .await
        .expect("seed one enabled record");
    // Exactly what a rollback sees when a newer build wrote the record.
    raise_record_schema_version(&single_control_record(&fixture.paths));

    let host = host_of(&fixture).await;
    let row = host
        .app()
        .scope_status(WORKSPACE_ID)
        .await
        .expect("a workspace with an unreadable record must still be projectable");
    assert!(
        row.policy.is_none(),
        "an unreadable record must project no policy: {row:?}"
    );
    assert!(
        row.control_fault.is_some(),
        "an unreadable record must name its own code: {row:?}"
    );
    // And never the closed one: the row holds no domain list to read as three `off` rows
    // and no presence flag to read as a record that carries no policy.
    let wire = serde_json::to_string(&row).expect("the row must serialize");
    assert!(!wire.contains("\"domains\""), "the row must project no domain rows: {wire}");
    assert!(!wire.contains("\"present\""), "the row must project no policy at all: {wire}");
}

/// An OFF workspace still projects the domains its record saved.
///
/// The three rows and the approval mode describe SAVED CONFIGURATION, so switching a
/// workspace off must close its tier without erasing what the record holds: a surface that
/// showed three `off` domains for an OFF workspace could not tell the user what turning it
/// back on would configure.
#[tokio::test]
async fn an_off_workspace_still_projects_its_saved_domains() {
    let fixture = fixture(0).await;
    let seeded = enable_workspace(&fixture.paths, WORKSPACE_ID)
        .await
        .expect("seed one enabled record");
    // `collaboration` is deliberately absent here for the same reason as the projection
    // test above: the missing domain is asserted through the OFF row below.
    let policy = serde_json::json!({
        "domains": { "memory": { "enabled": true, "autonomy": "low_risk_auto" },
                     "cron": { "enabled": false } },
        "approval": { "mode": "auto_timeout", "timeout_ms": 1234567890123u64 },
    });
    write_record(
        &fixture.paths,
        ControlGenerationExpectation::Exactly(seeded.generation()),
        WorkspaceIntelligenceControlPatch {
            policy: ControlFieldUpdate::Set(policy.clone()),
            ..Default::default()
        },
    )
    .await;
    // The OFF switch is a compare-and-swap on the record the policy write left behind, so
    // it closes the tier and keeps the stored payload.
    let scope = scope_key(&fixture.paths).await;
    let stored = control_store(&fixture.paths)
        .read(&scope)
        .await
        .expect("the stored record must be readable")
        .expect("the fixture stored one record");
    write_record(
        &fixture.paths,
        ControlGenerationExpectation::Exactly(stored.control_generation),
        WorkspaceIntelligenceControlPatch {
            enabled: ControlFieldUpdate::Set(false),
            ..Default::default()
        },
    )
    .await;

    let host = host_of(&fixture).await;
    let row = host
        .app()
        .scope_status(WORKSPACE_ID)
        .await
        .expect("an OFF workspace with a saved policy must be projectable");
    assert_eq!(row.tier, "off", "the switch is stored off: {row:?}");
    let report = row
        .policy
        .as_ref()
        .unwrap_or_else(|| panic!("an OFF record still carries its policy: {row:?}"));
    assert!(report.present, "{report:?}");
    assert_eq!(report.domains.len(), 3, "{report:?}");
    assert_eq!(report.domains[0].domain, "memory");
    assert_eq!(report.domains[0].state, "active", "{report:?}");
    assert_eq!(report.domains[0].autonomy.as_deref(), Some("low_risk_auto"));
    assert_eq!(report.domains[0].fault, None, "{report:?}");
    assert_eq!(report.approval.mode, "auto_timeout", "the saved mode survives the switch");
}

/// One `status()` call reads one persisted cursor per anchored scope.
///
/// The cursor state is one exact-scope read per row, so it must equal the number of rows
/// the same call projects: a projection that reused one scope's cursor for every row, or
/// that skipped the read for a scope it could name, would answer a state belonging to no
/// row at all. The catalogue and anchor cost of the same call stays pinned by
/// `status_reads_the_catalog_and_anchor_once_for_all_scopes`.
#[tokio::test]
async fn one_status_call_reads_one_cursor_per_anchored_scope() {
    const WORKSPACES: usize = 3;

    let temp = tempfile::tempdir().expect("temporary root");
    let paths = test_path_manager(&temp.path().join("user"));
    for index in 0..WORKSPACES {
        let workspace_id = format!("workspace-{index}");
        let root = temp.path().join("workspaces").join(&workspace_id);
        seed_local_workspace(&paths, &workspace_id, &root)
            .await
            .expect("seed one local workspace");
    }
    // The anchor is minted through its owner, so this host can name a scope for every
    // seeded workspace and each row reads one cursor of its own. Every scope stays OFF, so
    // no standby worker adds a read while the counter below is compared.
    HostAnchorStore::new(paths.workspace_intelligence_dir())
        .ensure()
        .await
        .expect("the fixture anchor is mintable");
    let host = WorkspaceIntelligenceHost::bootstrap(
        Arc::clone(&paths),
        None,
        WorkspaceIntelligenceHostSurface::Desktop,
        RuntimeDeployment::Embedded,
    )
    .await;

    // The armed root is one process-global value, so the whole window is held under the
    // lock the other arming fixture takes.
    let _guard = lock_cursor_read_count_for_tests().await;
    arm_cursor_read_count_for_tests(&paths.workspace_intelligence_cognition_dir());
    let status = host.app().status().await;
    // The count is read and the window is disarmed before any assertion, so a failure here
    // can never leave the process-global counter armed for another test.
    let counted = cursor_reads_for_tests();
    disarm_cursor_read_count_for_tests();

    assert_eq!(
        counted,
        status.scopes.len(),
        "one status() call reads one cursor per anchored scope"
    );
    assert!(
        counted > 1,
        "the fixture must exercise more than one anchored scope, counted {counted}"
    );
}
