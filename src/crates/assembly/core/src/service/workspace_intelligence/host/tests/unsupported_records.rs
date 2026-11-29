//! A remote or assistant workspace is typed unsupported and never claimed, even when
//! it carries a complete local-shaped local execution-binding record that is ON.
//!
//! The seeded record differs from a claimable local scope in exactly one persisted
//! fact -- the workspace kind it declares -- so the refusal is proven by the absence of
//! a lease, a cognition partition, a control write and a registry rewrite.
use super::*;

// 7
#[tokio::test]
async fn remote_and_assistant_workspaces_are_typed_unsupported_and_never_claimed() {
    let fixture = Fixture::new().await;
    let assistant_root = fixture.dir.path().join("assistant");
    std::fs::create_dir_all(&assistant_root).unwrap();
    let assistant_root = assistant_root.to_string_lossy().to_string();
    fixture
        .publish(vec![
            json!({
                "id": "remote-workspace",
                "name": "remote",
                "rootPath": "/srv/apps/remote",
                "workspaceType": "Other",
                "workspaceKind": "remote",
                "status": "Inactive",
                "languages": [],
                "openedAt": "2026-01-01T00:00:00Z",
                "lastAccessed": "2026-01-01T00:00:00Z",
                "description": null,
                "tags": [],
                "statistics": null,
                "metadata": {"connectionId": "ssh-1", "sshHost": "example"},
            }),
            json!({
                "id": "assistant-workspace",
                "name": "assistant",
                "rootPath": assistant_root,
                "workspaceType": "Other",
                "workspaceKind": "assistant",
                "assistantId": "helper",
                "status": "Active",
                "languages": [],
                "openedAt": "2026-01-01T00:00:00Z",
                "lastAccessed": "2026-01-01T00:00:00Z",
                "description": null,
                "tags": [],
                "statistics": null,
                "metadata": {},
            }),
        ])
        .await;
    let host_id = fixture.anchor().await;

    // Each unsupported record carries a REAL enabled control record written
    // through the authoritative owner's own compare-and-swap: the complete
    // local-shaped execution-binding fence this host demands of an eligible
    // scope (identity, domain, id, root and all five worktree fields) plus the ON
    // switch. The seeded body therefore differs from a claimable local scope in
    // exactly one persisted fact: the workspace kind the record declares. That is
    // what makes the typed refusal below meaningful instead of vacuous.
    for (workspace_id, workspace_root) in [
        ("remote-workspace", "/srv/apps/remote"),
        ("assistant-workspace", assistant_root.as_str()),
    ] {
        let policy = Fixture::local_shaped_policy(&host_id, workspace_id, workspace_root);
        let BindingState::Present(seeded) = classify(Some(&policy)) else {
            panic!("the seeded policy must be a complete binding, got {policy}");
        };
        assert_eq!(seeded.schema_version(), EXECUTION_BINDING_SCHEMA_VERSION);
        assert_eq!(seeded.host_id(), host_id.as_str());
        assert_eq!(seeded.execution_domain(), LOCAL_EXECUTION_DOMAIN);
        assert_eq!(seeded.workspace_id(), workspace_id);
        assert_eq!(seeded.workspace_root(), workspace_root);
        assert_eq!(seeded.workspace_kind(), "local_workspace");
        assert!(!seeded.is_worktree_child());
        assert_eq!(seeded.worktree_parent_id(), None);
        assert_eq!(seeded.worktree_is_main(), None);
        assert_eq!(seeded.main_repo_path(), None);
        fixture
            .seed_control(&fixture.scope(&host_id, workspace_id), true, Some(policy))
            .await;
    }
    let control_records = fixture.control_records();
    assert_eq!(control_records.len(), 2, "one enabled record per unsupported scope");
    for (path, bytes) in &control_records {
        let document: Value = serde_json::from_slice(bytes).unwrap();
        assert_eq!(document["enabled"], json!(true), "{} is an ON record", path.display());
        assert_eq!(
            document["control_generation"],
            json!(1),
            "{} is a first-generation record",
            path.display()
        );
    }
    let registry = fixture.registry_path();
    let registry_bytes = std::fs::read(&registry).unwrap();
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
    // `unsupported` is derived from the persisted record shape alone, so this
    // count is structurally independent of the control records seeded above and
    // proves nothing about them. The real evidence of F4 is further down: no
    // lease, no cognition partition, byte-identical ON control records, an
    // untouched registry and an unchanged user-root tree hash.
    assert_eq!(status.counts().unsupported(), 2);
    assert_eq!(status.counts().active(), 0);
    assert_eq!(status.counts().standby(), 0);
    assert_eq!(
        status.scope_state("remote-workspace"),
        Some(WorkspaceIntelligenceHostScopeState::Unsupported(
            WorkspaceIntelligenceHostUnsupportedScope::RemoteScope
        ))
    );
    assert_eq!(
        status.scope_state("assistant-workspace"),
        Some(WorkspaceIntelligenceHostScopeState::Unsupported(
            WorkspaceIntelligenceHostUnsupportedScope::AssistantWorkspace
        ))
    );
    // A remote record stays a record: it is never projected into a
    // `remote:<connection>` execution domain, so no scope, no lease, no control
    // write and no cognition partition can exist for it — the seeded ON record
    // included.
    let debug = format!("{status:?}");
    assert!(
        !debug.contains("remote:"),
        "a remote record must not become a remote execution domain: {debug}"
    );
    assert!(
        !debug.contains("ssh-1"),
        "the connection id is not an execution domain: {debug}"
    );
    for report in status.scopes() {
        assert!(
            report.workspace_id() == "remote-workspace"
                || report.workspace_id() == "assistant-workspace",
            "the outward key is the persisted id, got {}",
            report.workspace_id()
        );
    }
    assert!(fixture.lock_files().is_empty(), "no lease may be created");
    assert!(fixture.sqlite_files().is_empty(), "no cognition partition");
    assert_eq!(
        fixture.control_records(),
        control_records,
        "not one byte of the enabled control records may be rewritten"
    );
    assert_eq!(
        std::fs::read(&registry).unwrap(),
        registry_bytes,
        "the persisted registry is never rewritten"
    );
    assert_eq!(fixture.tree_hash(), before, "the user root is untouched");
}
