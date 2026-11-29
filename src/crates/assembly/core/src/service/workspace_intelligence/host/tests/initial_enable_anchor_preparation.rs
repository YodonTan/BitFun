//! Anchor minting and adoption inside the guarded first-enable preparation.
//!
//! A preparation mints or adopts exactly one identity in memory and enables nothing;
//! repeated and concurrent preparations converge on that identity, and every refusal
//! -- a stopped host, an unsupported profile, an unsafe latch, a replaced, corrupt or
//! missing anchor, foreign facts, or a caller that went away -- leaves the user root
//! exactly as it was.
use super::super::compiled::{
    InitialEnableAdmission, InitialEnableRefusal, WorkspaceIntelligenceHost,
};
use super::*;
use openbitfun_services_core::workspace_intelligence_host_anchor::HostAnchorState;
use InitialEnableRefusal as Refusal;
use WorkspaceIntelligenceHostReason as Reason;
use WorkspaceIntelligenceHostUnsupportedProfile as Profile;
use WorkspaceIntelligenceHostUnsupportedScope as Unsupported;

const ID: &str = "  persisted:workspace/a  ";

async fn bootstrap(fixture: &Fixture) -> WorkspaceIntelligenceHost {
    WorkspaceIntelligenceHost::bootstrap_with_options(
        Arc::clone(&fixture.paths),
        source(),
        WorkspaceIntelligenceHostSurface::Desktop,
        RuntimeDeployment::Embedded,
        options(sleeping()),
    )
    .await
}

/// A drain budget long enough to park the drain loop on a registered pause.
async fn bootstrap_with_long_drain(fixture: &Fixture) -> WorkspaceIntelligenceHost {
    WorkspaceIntelligenceHost::bootstrap_with_options(
        Arc::clone(&fixture.paths),
        source(),
        WorkspaceIntelligenceHostSurface::Desktop,
        RuntimeDeployment::Embedded,
        options(HostTiming::new(
            Duration::from_secs(3600),
            Duration::from_secs(3600),
            Duration::from_secs(30),
        )),
    )
    .await
}

/// The candidate the sole confirmed enable owner would hand to preparation.
async fn admit(host: &WorkspaceIntelligenceHost, id: &str) -> InitialEnableAdmission {
    match host.initial_enable_admission(id).await {
        Ok(candidate) => candidate,
        Err(refusal) => panic!("expected an admitted candidate, got {refusal:?}"),
    }
}

async fn refuse(
    host: &WorkspaceIntelligenceHost,
    candidate: InitialEnableAdmission,
    expected: Refusal,
) {
    match host.prepare_initial_enable_anchor(candidate).await {
        Ok(()) => panic!("expected a preparation refusal: {expected:?}"),
        Err(actual) => assert_eq!(actual, expected),
    }
}

fn anchor_store(fixture: &Fixture) -> HostAnchorStore {
    HostAnchorStore::new(WorkspaceIntelligenceHost::anchor_root_for_tests(&fixture.paths))
}

fn anchor_path(fixture: &Fixture) -> PathBuf {
    fixture
        .paths
        .workspace_intelligence_dir()
        .join(HOST_ANCHOR_FILE_NAME)
}

async fn stored_host_id(fixture: &Fixture) -> Option<String> {
    match anchor_store(fixture).read_strict().await.unwrap() {
        HostAnchorState::Present(anchor) => Some(anchor.host_id().to_owned()),
        HostAnchorState::Absent => None,
    }
}

fn registry_bytes(fixture: &Fixture) -> Vec<u8> {
    std::fs::read(fixture.registry_path()).unwrap()
}

fn namespace_entries(fixture: &Fixture) -> Vec<String> {
    let mut names: Vec<String> =
        match std::fs::read_dir(fixture.paths.workspace_intelligence_dir()) {
            Ok(entries) => entries
                .map(|entry| entry.unwrap().file_name().to_string_lossy().to_string())
                .collect(),
            Err(_) => Vec::new(),
        };
    names.sort();
    names
}

/// The exact residue a successful preparation may leave: the anchor
/// document and its own guard lock, and nothing else in the namespace.
fn assert_anchor_only_residue(fixture: &Fixture) {
    assert_eq!(
        namespace_entries(fixture),
        vec![
            HOST_ANCHOR_FILE_NAME.to_owned(),
            format!("{HOST_ANCHOR_FILE_NAME}.lock"),
        ],
        "preparation may publish only the anchor document and its guard lock"
    );
    assert!(!fixture.control_dir().exists(), "no control record");
    assert!(fixture.lock_files().is_empty(), "no owner tenure");
    assert!(!fixture.lease_root_exists(), "no lease root");
    assert!(!fixture.cognition_dir().exists(), "no cognition partition");
    assert!(fixture.sqlite_files().is_empty(), "no cognition database");
}

/// The same anchor document with a different anchor value, so the stored
/// identity is replaced while every other byte of the document stays.
fn replaced_anchor_bytes(bytes: &[u8]) -> Vec<u8> {
    let mut document: Value = serde_json::from_slice(bytes).unwrap();
    let current = document["anchor"].as_str().unwrap();
    let other = if current.starts_with('0') { "1" } else { "0" }.repeat(32);
    document["anchor"] = json!(other);
    serde_json::to_vec(&document).unwrap()
}

async fn wait_until_quiescent(host: &WorkspaceIntelligenceHost) {
    let deadline = tokio::time::Instant::now() + DEADLINE;
    while host.in_flight_for_tests().await != 0 {
        assert!(tokio::time::Instant::now() < deadline, "quiescence deadline");
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
}

#[tokio::test]
async fn preparation_mints_and_adopts_in_memory_without_enabling_anything() {
    let fixture = Fixture::new().await;
    fixture.publish(vec![local_record(&fixture, ID, "local")]).await;
    let host = bootstrap(&fixture).await;
    let status = host.status().await;
    assert!(!status.anchor_present());
    assert_eq!(status.reason(), Some(Reason::NoRecords));
    assert!(namespace_entries(&fixture).is_empty());
    let registry = registry_bytes(&fixture);

    let candidate = admit(&host, ID).await;
    assert!(matches!(candidate, InitialEnableAdmission::NeedsAnchor { .. }));
    host.prepare_initial_enable_anchor(candidate).await.unwrap();

    let status = host.status().await;
    assert!(status.anchor_present(), "the tenancy is attached in memory");
    assert_eq!(status.state(), WorkspaceIntelligenceHostState::Inactive);
    assert_eq!(
        status.reason(),
        Some(Reason::NoEnabledScope),
        "only the recoverable startup latch is cleared"
    );
    assert_eq!(status.counts().active(), 0);
    assert_eq!(status.counts().standby(), 0);
    assert!(!host.has_standby_worker_for_tests().await, "no standby worker");
    assert_eq!(host.in_flight_for_tests().await, 0);
    assert_anchor_only_residue(&fixture);
    assert_eq!(registry_bytes(&fixture), registry, "no control or ON write");

    let host_id = stored_host_id(&fixture).await.unwrap();
    let marker = status.host_marker().unwrap().to_owned();
    assert!(marker.contains(HOST_ID_PREFIX));
    assert!(
        !marker.contains(anchor_suffix(&host_id)),
        "the marker must stay redacted"
    );

    // A restart adopts the same anchor from storage and still enables nothing.
    let restarted = bootstrap(&fixture).await;
    let restarted_status = restarted.status().await;
    assert_eq!(restarted_status.host_marker(), Some(marker.as_str()));
    assert_eq!(restarted_status.state(), WorkspaceIntelligenceHostState::Inactive);
    assert_eq!(restarted_status.reason(), Some(Reason::NoEnabledScope));
    assert_eq!(restarted_status.counts().active(), 0);
    assert_eq!(restarted_status.counts().standby(), 0);
    assert_eq!(stored_host_id(&fixture).await.unwrap(), host_id);
    assert_anchor_only_residue(&fixture);
    assert_eq!(registry_bytes(&fixture), registry);
    assert_eq!(
        std::fs::read(anchor_path(&fixture)).unwrap(),
        fixture.anchor_bytes()
    );
}

#[tokio::test]
async fn repeated_preparation_keeps_one_identity_and_never_rewrites() {
    let fixture = Fixture::new().await;
    fixture.publish(vec![local_record(&fixture, ID, "local")]).await;
    let host = bootstrap(&fixture).await;
    let registry = registry_bytes(&fixture);
    let first = admit(&host, ID).await;
    let stale = admit(&host, ID).await;
    host.prepare_initial_enable_anchor(first).await.unwrap();
    let anchor = fixture.anchor_bytes();
    let host_id = stored_host_id(&fixture).await.unwrap();
    let marker = host.status().await.host_marker().map(str::to_owned);

    // A candidate whose facts no longer hold is revalidated against the live
    // anchor instead of being trusted for a second mint.
    host.prepare_initial_enable_anchor(stale).await.unwrap();
    // A fresh candidate goes through the same commit gate and reuses it.
    let fresh = admit(&host, ID).await;
    assert!(matches!(fresh, InitialEnableAdmission::Anchored { .. }));
    host.prepare_initial_enable_anchor(fresh).await.unwrap();

    assert_eq!(stored_host_id(&fixture).await.unwrap(), host_id);
    assert_eq!(fixture.anchor_bytes(), anchor, "the anchor is never rewritten");
    assert_eq!(host.status().await.host_marker().map(str::to_owned), marker);
    assert!(host.status().await.anchor_present());
    assert_anchor_only_residue(&fixture);
    assert_eq!(registry_bytes(&fixture), registry);
    assert_eq!(host.in_flight_for_tests().await, 0);
}

#[tokio::test]
async fn concurrent_preparations_publish_exactly_one_anchor() {
    let fixture = Fixture::new().await;
    fixture.publish(vec![local_record(&fixture, ID, "local")]).await;
    let host = bootstrap(&fixture).await;
    let registry = registry_bytes(&fixture);
    let first = admit(&host, ID).await;
    let second = admit(&host, ID).await;
    let left = host.clone();
    let right = host.clone();
    let (left_result, right_result) = tokio::join!(
        async move { left.prepare_initial_enable_anchor(first).await },
        async move { right.prepare_initial_enable_anchor(second).await },
    );
    left_result.unwrap();
    right_result.unwrap();

    let host_id = stored_host_id(&fixture).await.unwrap();
    let anchor = fixture.anchor_bytes();
    let marker = host.status().await.host_marker().map(str::to_owned);
    // A third preparation still converges on the same identity.
    let third = admit(&host, ID).await;
    host.prepare_initial_enable_anchor(third).await.unwrap();
    assert_eq!(stored_host_id(&fixture).await.unwrap(), host_id);
    assert_eq!(fixture.anchor_bytes(), anchor, "one anchor, never rewritten");
    assert_eq!(host.status().await.host_marker().map(str::to_owned), marker);
    assert_anchor_only_residue(&fixture);
    assert_eq!(registry_bytes(&fixture), registry);
}

#[tokio::test]
async fn a_stopped_host_refuses_preparation_before_reading_anything() {
    let fixture = Fixture::new().await;
    fixture.publish(vec![local_record(&fixture, ID, "local")]).await;
    let host = bootstrap(&fixture).await;
    let candidate = admit(&host, ID).await;
    let shutdown = host.shutdown().await;
    assert_eq!(shutdown.state(), WorkspaceIntelligenceHostState::Stopped);
    assert_eq!(shutdown.drain(), WorkspaceIntelligenceHostDrain::Drained);

    // An unreadable catalog would surface as `CatalogUnreadable` if anything
    // were read; the refusal must be the stop state instead.
    std::fs::write(fixture.registry_path(), b"invalid catalog").unwrap();
    let before = fixture.tree_hash();
    refuse(&host, candidate, Refusal::Stopping).await;
    assert_eq!(fixture.tree_hash(), before);
    assert!(namespace_entries(&fixture).is_empty());
}

#[tokio::test]
async fn an_unsupported_profile_refuses_preparation_without_io() {
    let fixture = Fixture::new().await;
    fixture.publish(vec![local_record(&fixture, ID, "local")]).await;
    let supported = bootstrap(&fixture).await;
    let candidate = admit(&supported, ID).await;
    std::fs::write(fixture.registry_path(), b"invalid catalog").unwrap();
    let shared = WorkspaceIntelligenceHost::bootstrap(
        Arc::clone(&fixture.paths),
        None,
        WorkspaceIntelligenceHostSurface::Desktop,
        RuntimeDeployment::Shared,
    )
    .await;
    let expected = Refusal::Host(Reason::ProfileUnsupported(Profile::SharedRuntime));
    assert_eq!(shared.status().await.reason(), Some(Reason::ProfileUnsupported(Profile::SharedRuntime)));

    let before = fixture.tree_hash();
    refuse(&shared, candidate, expected).await;
    assert_eq!(fixture.tree_hash(), before);
    assert_eq!(
        shared.status().await.reason(),
        Some(Reason::ProfileUnsupported(Profile::SharedRuntime)),
        "the unsupported-profile latch is not recoverable by an anchor"
    );
    assert!(!shared.status().await.anchor_present());
    assert!(namespace_entries(&fixture).is_empty());
}

#[tokio::test]
async fn an_unsafe_fatal_latch_is_never_cleared_by_a_preparation() {
    // Control records without an anchor are the unsafe startup shape: the
    // foreign bytes are never opened, and no preparation may clear that
    // latch or publish anything next to them.
    let fixture = Fixture::new().await;
    fixture.publish(vec![local_record(&fixture, ID, "local")]).await;
    let supported = bootstrap(&fixture).await;
    let candidate = admit(&supported, ID).await;

    std::fs::create_dir_all(fixture.control_dir()).unwrap();
    std::fs::write(fixture.control_dir().join("foreign-record"), b"keep").unwrap();
    let unsafe_host = bootstrap(&fixture).await;
    assert_eq!(
        unsafe_host.status().await.reason(),
        Some(Reason::AnchorMissingWithRecords)
    );

    let before = fixture.tree_hash();
    refuse(
        &unsafe_host,
        candidate,
        Refusal::Host(Reason::AnchorMissingWithRecords),
    )
    .await;
    assert_eq!(fixture.tree_hash(), before);
    assert_eq!(
        unsafe_host.status().await.reason(),
        Some(Reason::AnchorMissingWithRecords),
        "an unsafe latch is not recoverable by preparing an anchor"
    );
    assert!(!unsafe_host.status().await.anchor_present());
    assert!(!anchor_path(&fixture).exists(), "no anchor is minted");
    assert_eq!(
        std::fs::read(fixture.control_dir().join("foreign-record")).unwrap(),
        b"keep"
    );
}

#[tokio::test]
async fn a_target_that_turned_remote_between_admission_and_preparation_writes_nothing() {
    let fixture = Fixture::new().await;
    fixture.publish(vec![local_record(&fixture, ID, "local")]).await;
    let host = bootstrap(&fixture).await;
    let candidate = admit(&host, ID).await;
    let mut remote = local_record(&fixture, ID, "remote-decoy");
    remote["workspaceKind"] = json!("remote");
    remote["rootPath"] = json!("/srv/posix/remote");
    remote["metadata"] = json!({"connectionId": "offline"});
    fixture.publish(vec![remote]).await;

    let before = fixture.tree_hash();
    refuse(&host, candidate, Refusal::UnsupportedScope(Unsupported::RemoteScope)).await;
    assert_eq!(fixture.tree_hash(), before);
    assert!(namespace_entries(&fixture).is_empty());
    assert_eq!(host.in_flight_for_tests().await, 0);
}

#[tokio::test]
async fn an_external_anchor_is_adopted_only_when_the_live_facts_bind_it() {
    // Matching: the anchor that appeared between admission and preparation
    // binds exactly the admitted workspace, so it is adopted, never minted
    // over.
    let fixture = Fixture::new().await;
    fixture.publish(vec![local_record(&fixture, ID, "local")]).await;
    let host = bootstrap(&fixture).await;
    let candidate = admit(&host, ID).await;
    assert!(matches!(candidate, InitialEnableAdmission::NeedsAnchor { .. }));
    let external = fixture.anchor().await;
    let bytes = fixture.anchor_bytes();
    let registry = registry_bytes(&fixture);
    host.prepare_initial_enable_anchor(candidate).await.unwrap();
    assert_eq!(stored_host_id(&fixture).await.unwrap(), external);
    assert_eq!(fixture.anchor_bytes(), bytes, "the external anchor stays as it is");
    assert!(host.status().await.anchor_present());
    assert_anchor_only_residue(&fixture);
    assert_eq!(registry_bytes(&fixture), registry);
    assert_eq!(host.in_flight_for_tests().await, 0);

    // Mismatching: the anchor that appeared binds a different workspace shape
    // than the admitted candidate, so the preparation refuses it.
    let fixture = Fixture::new().await;
    fixture.publish(vec![local_record(&fixture, ID, "local")]).await;
    let host = bootstrap(&fixture).await;
    let candidate = admit(&host, ID).await;
    let external = fixture.anchor().await;
    fixture.publish(vec![local_record(&fixture, ID, "moved-root")]).await;
    let bytes = fixture.anchor_bytes();
    let before = fixture.tree_hash();
    refuse(&host, candidate, Refusal::AnchorChanged).await;
    assert_eq!(fixture.tree_hash(), before);
    assert!(!host.status().await.anchor_present(), "no adoption of a foreign binding");
    assert_eq!(stored_host_id(&fixture).await.unwrap(), external);
    assert_eq!(fixture.anchor_bytes(), bytes);
}

#[tokio::test]
async fn an_anchor_created_during_the_guarded_step_is_adopted_only_through_a_matching_recheck()
{
    let fixture = Fixture::new().await;
    fixture.publish(vec![local_record(&fixture, ID, "local")]).await;
    let host = bootstrap(&fixture).await;
    let candidate = admit(&host, ID).await;
    let (pause, mut entered) = HostPause::new();
    let _registration = super::super::pauses::register(
        fixture.paths.user_root_dir(),
        super::super::pauses::PausePoint::BeforeGuardedMint,
        pause.clone(),
    );
    let registry = registry_bytes(&fixture);
    let prepare = tokio::spawn({
        let host = host.clone();
        async move { host.prepare_initial_enable_anchor(candidate).await }
    });
    tokio::time::timeout(DEADLINE, entered.recv())
        .await
        .unwrap()
        .unwrap();
    // The exact `ensure` -> `Existing` window: an external writer publishes
    // the anchor after this preparation's fresh read and before its guarded
    // step. The live facts still bind the admitted workspace, so the second
    // revalidation adopts exactly that identity.
    let external = fixture.anchor().await;
    let bytes = fixture.anchor_bytes();
    pause.release();
    assert_eq!(prepare.await.unwrap(), Ok(()));
    assert!(host.status().await.anchor_present());
    assert_eq!(stored_host_id(&fixture).await.unwrap(), external);
    assert_eq!(fixture.anchor_bytes(), bytes, "the external anchor is never rewritten");
    assert_anchor_only_residue(&fixture);
    assert_eq!(registry_bytes(&fixture), registry);
    assert_eq!(host.status().await.counts().active(), 0);
    assert!(!host.has_standby_worker_for_tests().await);
}

#[tokio::test]
async fn an_anchor_created_during_the_guarded_step_never_adopts_foreign_or_changed_facts() {
    // (a) A foreign OFF record appears together with the anchor: the second
    // revalidation refuses it, nothing is modified and nothing is adopted.
    let fixture = Fixture::new().await;
    fixture.publish(vec![local_record(&fixture, ID, "local")]).await;
    let host = bootstrap(&fixture).await;
    let candidate = admit(&host, ID).await;
    let (pause, mut entered) = HostPause::new();
    let _registration = super::super::pauses::register(
        fixture.paths.user_root_dir(),
        super::super::pauses::PausePoint::BeforeGuardedMint,
        pause.clone(),
    );
    let prepare = tokio::spawn({
        let host = host.clone();
        async move { host.prepare_initial_enable_anchor(candidate).await }
    });
    tokio::time::timeout(DEADLINE, entered.recv())
        .await
        .unwrap()
        .unwrap();
    let external = fixture.anchor().await;
    let scope = fixture.scope(&external, ID);
    let binding = fixture.binding(&external, ID).await;
    let mut foreign = Fixture::bound_policy(&binding);
    foreign["execution_binding"]["workspace_root"] = json!("different");
    fixture.seed_control(&scope, false, Some(foreign)).await;
    let anchor = fixture.anchor_bytes();
    let records = fixture.control_records();
    let before = fixture.tree_hash();
    pause.release();
    assert_eq!(
        prepare.await.unwrap(),
        Err(Refusal::Host(Reason::BindingChanged))
    );
    assert_eq!(fixture.tree_hash(), before, "a refused preparation writes nothing");
    assert_eq!(fixture.anchor_bytes(), anchor);
    assert_eq!(fixture.control_records(), records, "the foreign record is untouched");
    assert!(!host.status().await.anchor_present(), "no late adoption");
    assert_eq!(host.in_flight_for_tests().await, 0);
    assert!(fixture.lock_files().is_empty(), "no lease is taken");
    assert!(!host.has_standby_worker_for_tests().await);

    // (b) The admitted workspace loses its live root in the same window: the
    // anchor that appeared can no longer be bound to it, so it is refused.
    let fixture = Fixture::new().await;
    fixture.publish(vec![local_record(&fixture, ID, "local")]).await;
    let host = bootstrap(&fixture).await;
    let candidate = admit(&host, ID).await;
    let (pause, mut entered) = HostPause::new();
    let _registration = super::super::pauses::register(
        fixture.paths.user_root_dir(),
        super::super::pauses::PausePoint::BeforeGuardedMint,
        pause.clone(),
    );
    let prepare = tokio::spawn({
        let host = host.clone();
        async move { host.prepare_initial_enable_anchor(candidate).await }
    });
    tokio::time::timeout(DEADLINE, entered.recv())
        .await
        .unwrap()
        .unwrap();
    let _external = fixture.anchor().await;
    fixture.publish(vec![local_record(&fixture, ID, "moved-root")]).await;
    let anchor = fixture.anchor_bytes();
    let registry = registry_bytes(&fixture);
    let before = fixture.tree_hash();
    pause.release();
    assert_eq!(prepare.await.unwrap(), Err(Refusal::AnchorChanged));
    assert_eq!(fixture.tree_hash(), before);
    assert_eq!(fixture.anchor_bytes(), anchor);
    assert_eq!(registry_bytes(&fixture), registry);
    assert!(!host.status().await.anchor_present(), "no late adoption");
    assert!(!host.has_standby_worker_for_tests().await);
    assert!(fixture.lock_files().is_empty(), "no lease is taken");
}

#[tokio::test]
async fn a_replaced_corrupt_or_missing_anchor_is_refused_and_never_repaired() {
    // Same-name replacement: an anchor already attached to this host is never
    // swapped, and the replacement is preserved exactly as it was written.
    let fixture = Fixture::new().await;
    fixture.publish(vec![local_record(&fixture, ID, "local")]).await;
    let _external = fixture.anchor().await;
    let host = bootstrap(&fixture).await;
    let marker = host.status().await.host_marker().map(str::to_owned);
    let original = fixture.anchor_bytes();
    let path = anchor_path(&fixture);

    let candidate = admit(&host, ID).await;
    std::fs::write(&path, replaced_anchor_bytes(&original)).unwrap();
    let replaced = fixture.anchor_bytes();
    let before = fixture.tree_hash();
    refuse(&host, candidate, Refusal::AnchorChanged).await;
    assert_eq!(fixture.tree_hash(), before);
    assert_eq!(fixture.anchor_bytes(), replaced, "the replacement is preserved");
    assert_eq!(host.status().await.host_marker().map(str::to_owned), marker);
    // A candidate for the replaced identity is refused even before a
    // preparation runs, so no rebind can be committed at all.
    match host.initial_enable_admission(ID).await {
        Ok(_) => panic!("a replaced anchor is never observed as the attached host"),
        Err(actual) => assert_eq!(actual, Refusal::AnchorChanged),
    }
    assert_eq!(fixture.tree_hash(), before);
    assert_eq!(host.status().await.host_marker().map(str::to_owned), marker);

    // Corrupt bytes: refused, never repaired.
    let fixture = Fixture::new().await;
    fixture.publish(vec![local_record(&fixture, ID, "local")]).await;
    let host_id = fixture.anchor().await;
    let host = bootstrap(&fixture).await;
    let marker = host.status().await.host_marker().map(str::to_owned);
    let original = fixture.anchor_bytes();
    let path = anchor_path(&fixture);
    let candidate = admit(&host, ID).await;
    std::fs::write(&path, b"invalid anchor").unwrap();
    let before = fixture.tree_hash();
    refuse(&host, candidate, Refusal::Host(Reason::AnchorUnreadable)).await;
    assert_eq!(fixture.tree_hash(), before);
    assert_eq!(std::fs::read(&path).unwrap(), b"invalid anchor");

    // Missing: refused, never re-minted.
    std::fs::write(&path, &original).unwrap();
    let candidate = admit(&host, ID).await;
    std::fs::remove_file(&path).unwrap();
    let before = fixture.tree_hash();
    refuse(&host, candidate, Refusal::AnchorChanged).await;
    assert_eq!(fixture.tree_hash(), before);
    assert!(!path.exists(), "a missing anchor is never re-minted");
    assert_eq!(
        namespace_entries(&fixture),
        vec![format!("{HOST_ANCHOR_FILE_NAME}.lock")],
        "no replacement document is published"
    );

    // Restored: the same identity is adopted with its bytes untouched.
    std::fs::write(&path, &original).unwrap();
    let candidate = admit(&host, ID).await;
    let before = fixture.tree_hash();
    host.prepare_initial_enable_anchor(candidate).await.unwrap();
    assert_eq!(fixture.tree_hash(), before, "adoption writes nothing");
    assert_eq!(fixture.anchor_bytes(), original);
    assert_eq!(stored_host_id(&fixture).await.unwrap(), host_id);
    assert_eq!(host.status().await.host_marker().map(str::to_owned), marker);
}

#[tokio::test]
async fn an_off_record_bound_to_another_binding_refuses_without_mutation() {
    let fixture = Fixture::new().await;
    fixture.publish(vec![local_record(&fixture, ID, "local")]).await;
    let host_id = fixture.anchor().await;
    let host = bootstrap(&fixture).await;
    let candidate = admit(&host, ID).await;

    let scope = fixture.scope(&host_id, ID);
    let binding = fixture.binding(&host_id, ID).await;
    let mut changed = Fixture::bound_policy(&binding);
    changed["execution_binding"]["workspace_root"] = json!("different");
    fixture.seed_control(&scope, false, Some(changed)).await;

    let records = fixture.control_records();
    let before = fixture.tree_hash();
    refuse(&host, candidate, Refusal::Host(Reason::BindingChanged)).await;
    assert_eq!(fixture.tree_hash(), before);
    assert_eq!(fixture.control_records(), records, "the record is untouched");
    assert_eq!(host.status().await.counts().active(), 0);
    assert!(!host.has_standby_worker_for_tests().await);
}

#[tokio::test]
async fn a_parked_preparation_keeps_the_drain_waiting_and_never_adopts_after_shutdown() {
    let fixture = Fixture::new().await;
    fixture.publish(vec![local_record(&fixture, ID, "local")]).await;
    let (drain_pause, mut drain_entered) = HostPause::new();
    let _drain_registration = super::super::pauses::register(
        fixture.paths.user_root_dir(),
        super::super::pauses::PausePoint::DrainWait,
        drain_pause.clone(),
    );
    let host = bootstrap_with_long_drain(&fixture).await;

    let (prepare_pause, mut prepare_entered) = HostPause::new();
    let _prepare_registration = super::super::pauses::register(
        fixture.paths.user_root_dir(),
        super::super::pauses::PausePoint::BeforeAnchorAdoption,
        prepare_pause.clone(),
    );
    let candidate = admit(&host, ID).await;
    let prepare = tokio::spawn({
        let host = host.clone();
        async move { host.prepare_initial_enable_anchor(candidate).await }
    });
    tokio::time::timeout(DEADLINE, prepare_entered.recv())
        .await
        .unwrap()
        .unwrap();
    // The guarded write already committed; the adoption has not published.
    let anchor = fixture.anchor_bytes();
    assert_eq!(host.in_flight_for_tests().await, 1);

    let shutdown = tokio::spawn({
        let host = host.clone();
        async move { host.shutdown().await }
    });
    tokio::time::timeout(DEADLINE, drain_entered.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        host.status().await.state(),
        WorkspaceIntelligenceHostState::Draining,
        "the drain observed the preparation in flight"
    );
    assert!(
        !shutdown.is_finished(),
        "a drain may not complete while the preparation is outstanding"
    );
    assert_eq!(host.in_flight_for_tests().await, 1);

    drain_pause.release();
    prepare_pause.release();
    assert_eq!(prepare.await.unwrap(), Err(Refusal::Stopping));
    let shutdown = shutdown.await.unwrap();
    assert_eq!(shutdown.drain(), WorkspaceIntelligenceHostDrain::Drained);
    assert_eq!(shutdown.state(), WorkspaceIntelligenceHostState::Stopped);
    assert!(
        !host.status().await.anchor_present(),
        "a durable write that finished before the drain never adopts after shutdown"
    );
    assert_eq!(host.in_flight_for_tests().await, 0);
    assert_eq!(fixture.anchor_bytes(), anchor, "no repair and no rewrite");
    assert_anchor_only_residue(&fixture);
}

#[tokio::test]
async fn a_dropped_caller_keeps_the_host_owned_preparation_in_flight() {
    let fixture = Fixture::new().await;
    fixture.publish(vec![local_record(&fixture, ID, "local")]).await;
    let host = bootstrap(&fixture).await;
    let (pause, mut entered) = HostPause::new();
    let _registration = super::super::pauses::register(
        fixture.paths.user_root_dir(),
        super::super::pauses::PausePoint::PreparingAnchor,
        pause.clone(),
    );
    let registry = registry_bytes(&fixture);
    let candidate = admit(&host, ID).await;
    let prepare = tokio::spawn({
        let host = host.clone();
        async move { host.prepare_initial_enable_anchor(candidate).await }
    });
    tokio::time::timeout(DEADLINE, entered.recv()).await.unwrap().unwrap();
    assert_eq!(host.in_flight_for_tests().await, 1);
    prepare.abort();
    assert!(prepare.await.unwrap_err().is_cancelled());
    assert_eq!(
        host.in_flight_for_tests().await,
        1,
        "the owned task keeps the work in flight without its caller"
    );

    pause.release();
    wait_until_quiescent(&host).await;
    assert!(
        host.status().await.anchor_present(),
        "the owned task completes the adoption on its own"
    );
    assert_eq!(host.status().await.counts().active(), 0);
    assert!(!host.has_standby_worker_for_tests().await);
    assert_anchor_only_residue(&fixture);
    assert_eq!(registry_bytes(&fixture), registry);
}
