//! Bootstrap against the persisted anchor: a vacant root, a restart on the same
//! anchor, and the one reviewed location of the anchor document.
//!
//! A vacant root stays `Inactive`/`NoRecords` and leaves the user root byte
//! identical; a restart reuses one redacted marker and one claim; a missing anchor
//! beside control records is `AnchorMissingWithRecords` and is never minted over;
//! and a legacy enabled record without a binding stays `Unverified` but on.
use super::*;

// 1
#[tokio::test]
async fn no_anchor_and_no_control_records_is_inactive_and_leaves_the_user_root_byte_identical() {
    let fixture = Fixture::new().await;
    fixture.publish(vec![local_record(&fixture, "workspace-a", "a")]).await;
    let before = fixture.tree_hash();

    let host = WorkspaceIntelligenceHost::bootstrap_with_options(
        Arc::clone(&fixture.paths),
        source(),
        WorkspaceIntelligenceHostSurface::Desktop,
        RuntimeDeployment::Embedded,
        options(sleeping()),
    )
    .await;
    let status = host.status().await;
    assert_eq!(status.state(), WorkspaceIntelligenceHostState::Inactive);
    assert_eq!(
        status.reason(),
        Some(WorkspaceIntelligenceHostReason::NoRecords)
    );
    assert!(!status.anchor_present());
    assert_eq!(status.counts().active(), 0);
    assert!(
        !host.has_standby_worker_for_tests().await,
        "no enabled scope must mean no task"
    );
    assert!(fixture.lock_files().is_empty(), "no .lock may be created");
    assert!(!fixture.lease_root_exists(), "no lease root");
    assert!(!fixture.cognition_dir().exists(), "no cognition root");
    assert!(!fixture.control_dir().exists(), "no control root");
    assert_eq!(fixture.tree_hash(), before, "the user root must be untouched");
}

// 2
#[tokio::test]
async fn restart_on_the_same_host_reuses_the_same_anchor_and_claims_once() {
    let fixture = Fixture::new().await;
    fixture.publish(vec![local_record(&fixture, "workspace-a", "a")]).await;
    let host_id = fixture.anchor().await;
    let scope = fixture.scope(&host_id, "workspace-a");
    let binding = fixture.binding(&host_id, "workspace-a").await;
    fixture
        .seed_control(&scope, true, Some(Fixture::bound_policy(&binding)))
        .await;
    let anchor_before = fixture.anchor_bytes();

    let first = WorkspaceIntelligenceHost::bootstrap_with_options(
        Arc::clone(&fixture.paths),
        source(),
        WorkspaceIntelligenceHostSurface::Desktop,
        RuntimeDeployment::Embedded,
        options(sleeping()),
    )
    .await;
    let first_status = first.status().await;
    assert_eq!(first_status.state(), WorkspaceIntelligenceHostState::Active);
    assert_eq!(first_status.counts().active(), 1);
    assert!(first_status.anchor_present());
    let marker = first_status.host_marker().unwrap().to_owned();
    assert!(marker.contains("..."), "the marker must be redacted");
    assert!(
        !marker.contains(anchor_suffix(&host_id)),
        "the marker must not carry the anchor value"
    );

    // H1: the internal control scope embeds the full storage-namespace host id.
    // None of it may leave this module: not a report key, not a `Debug` field.
    let suffix = anchor_suffix(&host_id);
    let debug = format!("{first_status:?}");
    for report in first_status.scopes() {
        assert_eq!(
            report.workspace_id(),
            "workspace-a",
            "the outward key of a scope is the persisted workspace id"
        );
        assert!(
            !report.workspace_id().contains(HOST_ID_PREFIX)
                && !report.workspace_id().contains(suffix),
            "no report key may carry the anchor: {}",
            report.workspace_id()
        );
    }
    assert!(
        !debug.contains(suffix),
        "status data must not publish the anchor: {debug}"
    );
    assert!(
        !debug.contains(&scope),
        "the internal scope key must not be published: {debug}"
    );
    assert_eq!(
        debug.matches(HOST_ID_PREFIX).count(),
        1,
        "the redacted marker is the only host-derived string in status data: {debug}"
    );
    assert!(debug.contains(&marker), "the marker itself stays: {debug}");
    assert!(fixture.token(&scope).is_some(), "the first bootstrap claims");
    let token = fixture.token(&scope);

    let second = WorkspaceIntelligenceHost::bootstrap_with_options(
        Arc::clone(&fixture.paths),
        source(),
        WorkspaceIntelligenceHostSurface::Desktop,
        RuntimeDeployment::Embedded,
        options(sleeping()),
    )
    .await;
    let second_status = second.status().await;
    assert_eq!(
        second_status.host_marker(),
        Some(marker.as_str()),
        "the same storage root must report the same redacted anchor marker"
    );
    assert_eq!(second_status.counts().active(), 0);
    assert_eq!(second_status.counts().standby(), 1);
    let second_debug = format!("{second_status:?}");
    assert!(
        !second_debug.contains(suffix),
        "a standby-only snapshot must not publish the anchor either: {second_debug}"
    );
    assert_eq!(
        second_debug.matches(HOST_ID_PREFIX).count(),
        1,
        "the redacted marker is the only host-derived string in status data: {second_debug}"
    );
    assert_eq!(
        fixture.token(&scope),
        token,
        "a second bootstrap must not mint a second claim"
    );
    assert_eq!(fixture.anchor_bytes(), anchor_before, "the anchor is never rewritten");
}

// The anchor document sits directly in the workspace intelligence namespace
// root, which `PathManager::workspace_intelligence_dir` owns, and never in an
// inferred subdirectory beside the record roots.
#[tokio::test]
async fn the_anchor_document_lives_in_the_namespace_root_and_never_in_a_subdirectory() {
    let fixture = Fixture::new().await;
    fixture.publish(vec![local_record(&fixture, "workspace-a", "a")]).await;
    // Minted through the anchor owner, so the location under test is the one a
    // real mint uses and not a fixture-local path.
    let host_id = fixture.anchor().await;
    let scope = fixture.scope(&host_id, "workspace-a");
    let binding = fixture.binding(&host_id, "workspace-a").await;
    fixture
        .seed_control(&scope, true, Some(Fixture::bound_policy(&binding)))
        .await;

    let host = WorkspaceIntelligenceHost::bootstrap_with_options(
        Arc::clone(&fixture.paths),
        source(),
        WorkspaceIntelligenceHostSurface::Desktop,
        RuntimeDeployment::Embedded,
        options(sleeping()),
    )
    .await;
    let status = host.status().await;

    let namespace = fixture.paths.workspace_intelligence_dir();
    let document = namespace.join(HOST_ANCHOR_FILE_NAME);
    assert_eq!(
        document,
        fixture
            .paths
            .user_data_dir()
            .join("workspace-intelligence")
            .join("host-anchor.json"),
        "the reviewed location is one level below the user-data root"
    );
    assert!(
        document.is_file(),
        "the host reads its anchor from the namespace root: {document:?}"
    );
    assert_eq!(
        document,
        WorkspaceIntelligenceHost::anchor_root_for_tests(&fixture.paths)
            .join(HOST_ANCHOR_FILE_NAME),
        "the production root and the fixture root are the same function"
    );
    assert_eq!(
        std::fs::read(&document).unwrap(),
        fixture.anchor_bytes(),
        "the host consults exactly this document"
    );
    assert!(
        !namespace.join("anchor").exists(),
        "no anchor subdirectory is created or consulted"
    );
    assert!(
        status.anchor_present(),
        "the anchor is present in the reviewed location: {status:?}"
    );
    assert_eq!(status.counts().active(), 1, "the scope is owned: {status:?}");
}

// 3
#[tokio::test]
async fn anchor_missing_with_control_records_is_unavailable_and_preserves_bytes() {
    let fixture = Fixture::new().await;
    std::fs::create_dir_all(fixture.control_dir()).unwrap();
    // A foreign file whose name looks like a control record and whose content
    // is not JSON: it must be neither opened nor parsed.
    let digest = "a".repeat(64);
    let foreign = fixture.control_dir().join(format!("{digest}.json"));
    std::fs::write(&foreign, b"this is not json at all").unwrap();
    let bytes = std::fs::read(&foreign).unwrap();

    let host = WorkspaceIntelligenceHost::bootstrap_with_options(
        Arc::clone(&fixture.paths),
        source(),
        WorkspaceIntelligenceHostSurface::Desktop,
        RuntimeDeployment::Embedded,
        options(sleeping()),
    )
    .await;
    let status = host.status().await;
    assert_eq!(status.state(), WorkspaceIntelligenceHostState::Unavailable);
    assert_eq!(
        status.reason(),
        Some(WorkspaceIntelligenceHostReason::AnchorMissingWithRecords)
    );
    assert!(!status.anchor_present());
    assert_eq!(std::fs::read(&foreign).unwrap(), bytes, "preserve every byte");
    assert_eq!(std::fs::read_dir(fixture.control_dir()).unwrap().count(), 1);
    assert!(
        !WorkspaceIntelligenceHost::anchor_root_for_tests(&fixture.paths)
            .join(HOST_ANCHOR_FILE_NAME)
            .exists(),
        "the anchor document is never minted by a bootstrap"
    );
    assert!(!host.has_standby_worker_for_tests().await);
}

// 4
#[tokio::test]
async fn legacy_enabled_without_binding_is_unverified_and_stays_on() {
    let fixture = Fixture::new().await;
    fixture.publish(vec![local_record(&fixture, "workspace-a", "a")]).await;
    let host_id = fixture.anchor().await;
    let scope = fixture.scope(&host_id, "workspace-a");
    fixture.seed_control(&scope, true, None).await;
    let bytes = fixture.control_bytes();

    let host = WorkspaceIntelligenceHost::bootstrap_with_options(
        Arc::clone(&fixture.paths),
        source(),
        WorkspaceIntelligenceHostSurface::Desktop,
        RuntimeDeployment::Embedded,
        options(sleeping()),
    )
    .await;
    let status = host.status().await;
    assert_eq!(status.state(), WorkspaceIntelligenceHostState::Unavailable);
    assert_eq!(
        status.reason(),
        Some(WorkspaceIntelligenceHostReason::Unverified)
    );
    assert_eq!(
        status.scope_state("workspace-a"),
        Some(WorkspaceIntelligenceHostScopeState::Blocked(
            WorkspaceIntelligenceHostReason::Unverified
        ))
    );
    assert_eq!(fixture.control_bytes(), bytes, "the enabled record is untouched");
    assert!(fixture.lock_files().is_empty(), "no lease may be taken");
    assert!(!fixture.cognition_dir().exists(), "no cognition partition");
    assert!(fixture.token(&scope).is_none());
}
