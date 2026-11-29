//! The read-only admission check of one first enable, and the typed refusals it
//! answers with.
//!
//! The catalog is read before any anchor or control probe, so an unreadable catalog
//! never falls through to a mintable `NeedsAnchor`; shared and unsupported surfaces,
//! workspace kind and worktree facts, a strict anchor read, unusable control records
//! and a stopped host all refuse without writing, and an anchor that is only observed
//! is snapshotted, never adopted or rewritten.
use super::super::compiled::{
    InitialEnableAdmission, InitialEnableControl, InitialEnableRefusal,
};
use super::*;
use InitialEnableRefusal as Refusal;
use WorkspaceIntelligenceHostReason as Reason;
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

async fn refuse(host: &WorkspaceIntelligenceHost, id: &str, expected: Refusal) {
    match host.initial_enable_admission(id).await {
        Ok(_) => panic!("expected admission refusal: {expected:?}"),
        Err(actual) => assert_eq!(actual, expected),
    }
}

#[tokio::test]
async fn vacant_root_needs_anchor_and_uses_the_live_exact_id() {
    let fixture = Fixture::new().await;
    let host = bootstrap(&fixture).await;
    assert_eq!(host.status().await.reason(), Some(Reason::NoRecords));
    let empty = fixture.tree_hash();
    refuse(&host, ID, Refusal::WorkspaceNotFound).await;
    assert_eq!(fixture.tree_hash(), empty);

    fixture.publish(vec![local_record(&fixture, ID, "local")]).await;
    let before = fixture.tree_hash();
    refuse(&host, ID.trim(), Refusal::WorkspaceNotFound).await;
    let Ok(InitialEnableAdmission::NeedsAnchor { workspace }) =
        host.initial_enable_admission(ID).await
    else {
        panic!("supported host with no records needs an anchor");
    };
    assert!(workspace.id() == ID);
    assert_eq!(fixture.tree_hash(), before);
    assert!(!fixture.paths.workspace_intelligence_dir().exists());
    assert!(!host.has_standby_worker_for_tests().await);

    std::fs::create_dir_all(fixture.control_dir()).unwrap();
    let before = fixture.tree_hash();
    assert!(matches!(host.initial_enable_admission(ID).await,
        Ok(InitialEnableAdmission::NeedsAnchor { .. })));
    assert_eq!(fixture.tree_hash(), before);
}

#[tokio::test]
async fn shared_and_unsupported_surfaces_refuse_before_reading_catalog() {
    use WorkspaceIntelligenceHostSurface as Surface;
    use WorkspaceIntelligenceHostUnsupportedProfile as Profile;
    let fixture = Fixture::new().await;
    std::fs::create_dir_all(fixture.paths.user_data_dir()).unwrap();
    std::fs::write(fixture.registry_path(), b"invalid catalog").unwrap();
    let before = fixture.tree_hash();
    for (surface, deployment, profile) in [
        (Surface::Desktop, RuntimeDeployment::Shared, Profile::SharedRuntime),
        (Surface::PeerController, RuntimeDeployment::Embedded, Profile::PeerController),
        (Surface::DetachedDispatch, RuntimeDeployment::Embedded, Profile::DetachedDispatch),
        (Surface::ServerStdio, RuntimeDeployment::Embedded, Profile::ServerStdio),
    ] {
        let host = WorkspaceIntelligenceHost::bootstrap(
            Arc::clone(&fixture.paths), None, surface, deployment,
        ).await;
        refuse(&host, ID, Refusal::Host(Reason::ProfileUnsupported(profile))).await;
    }
    assert_eq!(fixture.tree_hash(), before);
}

#[tokio::test]
async fn an_unreadable_catalog_is_refused_instead_of_reading_as_empty() {
    let fixture = Fixture::new().await;
    let host = bootstrap(&fixture).await;
    std::fs::create_dir_all(fixture.paths.user_data_dir()).unwrap();
    std::fs::write(fixture.registry_path(), b"invalid catalog").unwrap();
    let before = fixture.tree_hash();
    // The catalog is read before any anchor or control probe, and an
    // unreadable one is not "no such workspace": it never falls through
    // to a mintable `NeedsAnchor` answer.
    refuse(&host, ID, Refusal::Host(Reason::CatalogUnreadable)).await;
    assert_eq!(fixture.tree_hash(), before);
}

#[tokio::test]
async fn workspace_kind_and_worktree_refusals_leave_the_tree_untouched() {
    let fixture = Fixture::new().await;
    let host = bootstrap(&fixture).await;
    let mut remote = local_record(&fixture, "remote", "remote-decoy");
    remote["workspaceKind"] = json!("remote");
    remote["rootPath"] = json!("/srv/posix/remote");
    remote["metadata"] = json!({"connectionId": "offline"});
    let mut assistant = local_record(&fixture, "assistant", "assistant");
    assistant["workspaceKind"] = json!("assistant");
    assistant["assistantId"] = json!("helper");
    let mut legacy = child_record(&fixture, "legacy", "main", "legacy");
    legacy["worktree"].as_object_mut().unwrap().remove("mainWorkspaceId");
    let unresolved = child_record(&fixture, "unresolved", "missing", "unresolved");
    let mut main = main_record(&fixture, "main", "main");
    main["worktree"]["mainRepoPath"] = json!("relative/main");
    let mut child = child_record(&fixture, "child", "main", "child");
    child["worktree"]["mainRepoPath"] = json!("");
    fixture.publish(vec![remote, assistant, legacy, unresolved, main, child]).await;
    let before = fixture.tree_hash();
    for (id, reason) in [
        ("remote", Unsupported::RemoteScope),
        ("assistant", Unsupported::AssistantWorkspace),
        ("legacy", Unsupported::LegacyWorktreeReference),
        ("unresolved", Unsupported::UnresolvedWorktreeParent),
    ] {
        refuse(&host, id, Refusal::UnsupportedScope(reason)).await;
    }
    for id in ["main", "child"] {
        refuse(&host, id, Refusal::UnrenderableWorktreeMainPath).await;
    }
    assert_eq!(fixture.tree_hash(), before);
}

#[tokio::test]
async fn missing_anchor_never_mints_over_unknown_control_storage() {
    let fixture = Fixture::new().await;
    fixture.publish(vec![local_record(&fixture, ID, "local")]).await;
    let host = bootstrap(&fixture).await;
    std::fs::create_dir_all(fixture.control_dir().parent().unwrap()).unwrap();
    std::fs::write(fixture.control_dir(), b"not a directory").unwrap();
    let before = fixture.tree_hash();
    refuse(&host, ID, Refusal::Host(Reason::AnchorMissingWithRecords)).await;
    assert_eq!(fixture.tree_hash(), before);

    std::fs::rename(fixture.control_dir(), fixture.dir.path().join("moved")).unwrap();
    std::fs::create_dir(fixture.control_dir()).unwrap();
    std::fs::write(fixture.control_dir().join("unknown"), b"keep").unwrap();
    let before = fixture.tree_hash();
    refuse(&host, ID, Refusal::Host(Reason::AnchorMissingWithRecords)).await;
    let restarted = bootstrap(&fixture).await;
    refuse(&restarted, ID, Refusal::Host(Reason::AnchorMissingWithRecords)).await;
    assert_eq!(fixture.tree_hash(), before);
}

#[tokio::test]
async fn strict_anchor_read_refuses_invalid_loss_or_replacement() {
    let fixture = Fixture::new().await;
    fixture.publish(vec![local_record(&fixture, ID, "local")]).await;
    let unanchored = bootstrap(&fixture).await;
    let host_id = fixture.anchor().await;
    let anchored = bootstrap(&fixture).await;
    let path = fixture.paths.workspace_intelligence_dir().join(HOST_ANCHOR_FILE_NAME);
    let mut replacement: Value = serde_json::from_slice(&fixture.anchor_bytes()).unwrap();
    std::fs::rename(&path, fixture.dir.path().join("original-anchor")).unwrap();
    let before = fixture.tree_hash();
    refuse(&anchored, ID, Refusal::AnchorChanged).await;
    assert_eq!(fixture.tree_hash(), before);

    let other = if anchor_suffix(&host_id).starts_with('0') { '1' } else { '0' };
    replacement["anchor"] = json!(other.to_string().repeat(32));
    std::fs::write(&path, serde_json::to_vec(&replacement).unwrap()).unwrap();
    let before = fixture.tree_hash();
    refuse(&anchored, ID, Refusal::AnchorChanged).await;
    assert_eq!(fixture.tree_hash(), before);

    std::fs::write(&path, b"invalid anchor").unwrap();
    let before = fixture.tree_hash();
    refuse(&unanchored, ID, Refusal::Host(Reason::AnchorUnreadable)).await;
    let invalid_at_boot = bootstrap(&fixture).await;
    refuse(&invalid_at_boot, ID, Refusal::Host(Reason::AnchorUnreadable)).await;
    assert_eq!(fixture.tree_hash(), before);
}

#[tokio::test]
async fn present_anchor_snapshots_control_without_adopting_or_rewriting() {
    let fixture = Fixture::new().await;
    fixture.publish(vec![local_record(&fixture, ID, "local")]).await;
    let host = bootstrap(&fixture).await;
    let host_id = fixture.anchor().await;
    let scope_key = fixture.scope(&host_id, ID);
    let before = fixture.tree_hash();
    let Ok(InitialEnableAdmission::Anchored {
        scope,
        binding,
        control: InitialEnableControl::Absent,
    }) = host.initial_enable_admission(ID).await
    else {
        panic!("a newly observed anchor has no control record");
    };
    assert!(scope.as_str() == scope_key);
    assert!(binding.host_id() == host_id && binding.workspace_id() == ID);
    assert!(!host.status().await.anchor_present(), "preflight must not adopt tenancy");
    assert_eq!(fixture.tree_hash(), before);

    let mut policy = Fixture::bound_policy(&binding);
    policy["domains"]["memory"]["enabled"] = json!(false);
    policy["future"] = json!({"nested": [true, 1, null]});
    fixture.seed_control(&scope_key, false, Some(policy.clone())).await;
    let before = fixture.tree_hash();
    let Ok(InitialEnableAdmission::Anchored {
        control: InitialEnableControl::Disabled { record },
        ..
    }) = host.initial_enable_admission(ID).await else {
        panic!("a matching disabled record is a usable snapshot");
    };
    let (generation, raw_policy) = record.generation_and_policy_for_tests();
    assert_eq!(generation, 1);
    assert!(raw_policy == Some(&policy), "the whole raw policy must survive");
    assert_eq!(fixture.tree_hash(), before);

    // Old records without schema, generation, switch or binding still read as OFF.
    fixture.overwrite_control_record(br#"{"policy":{"future":[1,2]}}"#);
    let before = fixture.tree_hash();
    let Ok(InitialEnableAdmission::Anchored {
        control: InitialEnableControl::Disabled { record },
        ..
    }) = host.initial_enable_admission(ID).await
    else {
        panic!("a record without a schema version still reads as an OFF snapshot");
    };
    let (generation, raw_policy) = record.generation_and_policy_for_tests();
    assert_eq!(generation, 0);
    assert!(raw_policy == Some(&json!({"future": [1, 2]})));
    assert_eq!(fixture.tree_hash(), before);
}

#[tokio::test]
async fn enabled_and_unusable_control_records_are_refused_without_writes() {
    let fixture = Fixture::new().await;
    fixture.publish(vec![local_record(&fixture, ID, "local")]).await;
    let host_id = fixture.anchor().await;
    let scope = fixture.scope(&host_id, ID);
    fixture.seed_control(&scope, false, None).await;
    let host = bootstrap(&fixture).await;
    let mut changed = Fixture::bound_policy(&fixture.binding(&host_id, ID).await);
    changed["execution_binding"]["workspace_root"] = json!("different");
    for (record, refusal) in [
        (json!({"enabled": true}), Refusal::AlreadyEnabled),
        (
            json!({"enabled": "false"}),
            Refusal::Host(Reason::ControlUnreadable),
        ),
        (
            json!({"schema_version": 99}),
            Refusal::ControlSchemaUnsupported,
        ),
        (
            json!({"policy": {"execution_binding": null}}),
            Refusal::Host(Reason::BindingMalformed),
        ),
        (
            json!({"policy": {"execution_binding": {"schema_version": 1}}}),
            Refusal::Host(Reason::BindingSchemaUnsupported),
        ),
        (json!({"policy": changed}), Refusal::Host(Reason::BindingChanged)),
        (
            json!({"policy": {"approval": {"mode": "unknown"}}}),
            Refusal::ControlPolicyUnreadable,
        ),
    ] {
        fixture.overwrite_control_record(&serde_json::to_vec(&record).unwrap());
        let before = fixture.tree_hash();
        refuse(&host, ID, refusal).await;
        assert_eq!(fixture.tree_hash(), before);
    }
    fixture.overwrite_control_record(b"{");
    let before = fixture.tree_hash();
    refuse(&host, ID, Refusal::Host(Reason::ControlUnreadable)).await;
    assert_eq!(fixture.tree_hash(), before);
    assert!(!host.has_standby_worker_for_tests().await);
}

#[tokio::test]
async fn shutdown_after_reads_rejects_the_observation_and_stays_closed() {
    let fixture = Fixture::new().await;
    fixture.publish(vec![local_record(&fixture, ID, "local")]).await;
    let host = bootstrap(&fixture).await;
    let (pause, mut entered) = HostPause::new();
    let _registration = super::super::pauses::register(
        fixture.paths.user_root_dir(),
        super::super::pauses::PausePoint::AfterInitialEnableObservation,
        pause.clone(),
    );
    let before = fixture.tree_hash();
    let preflight = tokio::spawn({
        let host = host.clone();
        async move { host.initial_enable_admission(ID).await }
    });
    tokio::time::timeout(DEADLINE, entered.recv()).await.unwrap().unwrap();
    assert_eq!(host.shutdown().await.state(), WorkspaceIntelligenceHostState::Stopped);
    pause.release();
    assert!(matches!(preflight.await.unwrap(), Err(Refusal::Stopping)));
    refuse(&host, ID, Refusal::Stopping).await;
    assert_eq!(fixture.tree_hash(), before);
}
