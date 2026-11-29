//! The binding fence: a persisted execution binding that no longer describes the
//! live workspace is refused instead of claimed.
//!
//! A kind change, a worktree projection change in either direction, and a policy
//! rewritten through the owner between the host read and its claim all end in
//! `BindingChanged` or `AuthorityChanged`, with no published tenure and an
//! untouched control record.
use super::*;

// 5
#[tokio::test]
async fn binding_kind_change_is_detected_before_claim() {
    let fixture = Fixture::new().await;
    fixture.publish(vec![local_record(&fixture, "workspace-a", "a")]).await;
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
    assert_eq!(host.status().await.state(), WorkspaceIntelligenceHostState::Active);
    let bytes = fixture.control_bytes();

    // Rewrite the persisted registry for the same workspace id through the
    // real owner: the record becomes a worktree child.
    fixture
        .publish(vec![
            local_record(&fixture, "parent-workspace", "parent"),
            child_record(&fixture, "workspace-a", "parent-workspace", "child"),
        ])
        .await;
    host.evaluate_for_tests().await;
    let status = host.status().await;
    assert_eq!(status.state(), WorkspaceIntelligenceHostState::Unavailable);
    assert_eq!(
        status.reason(),
        Some(WorkspaceIntelligenceHostReason::BindingChanged)
    );
    assert_eq!(status.counts().active(), 0, "no new claim is published");
    assert_eq!(fixture.control_bytes(), bytes, "the control record is untouched");
}

// R2: the observed worktree projection is part of the binding. A record that
// gains or loses the stored `is_main` fact keeps every previously known field
// identical — same kind, same absent parent — so only the wider binding can see
// the change, in either direction.
#[tokio::test]
async fn a_worktree_projection_change_between_passes_is_detected_and_refused() {
    for rewrite_to_main in [true, false] {
        let fixture = Fixture::new().await;
        let (stored, rewritten) = if rewrite_to_main {
            (
                local_record(&fixture, "workspace-a", "a"),
                main_record(&fixture, "workspace-a", "a"),
            )
        } else {
            (
                main_record(&fixture, "workspace-a", "a"),
                local_record(&fixture, "workspace-a", "a"),
            )
        };
        fixture.publish(vec![stored]).await;
        let host_id = fixture.anchor().await;
        let scope = fixture.scope(&host_id, "workspace-a");
        let binding = fixture.binding(&host_id, "workspace-a").await;
        assert_eq!(
            binding.worktree_is_main(),
            if rewrite_to_main { None } else { Some(true) },
            "the seeded binding carries the projection it was minted from"
        );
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
        assert_eq!(
            host.status().await.state(),
            WorkspaceIntelligenceHostState::Active,
            "the seeded projection is claimed"
        );
        let bytes = fixture.control_bytes();
        let partitions = fixture.sqlite_files();

        // Rewrite the persisted record through the real owner path: same id,
        // same root, same kind, same absent parent, different worktree facts.
        fixture.publish(vec![rewritten]).await;
        let persisted = catalog_readonly::read_persisted_catalog(&fixture.paths)
            .await
            .unwrap();
        let workspace = persisted.workspace("workspace-a").expect("still eligible");
        assert_eq!(
            workspace.worktree_is_main(),
            if rewrite_to_main { Some(true) } else { None },
            "the owner write really changed the persisted registry"
        );

        host.evaluate_for_tests().await;
        let status = host.status().await;
        assert_eq!(
            status.reason(),
            Some(WorkspaceIntelligenceHostReason::BindingChanged),
            "the wider binding must see the projection change (to_main={rewrite_to_main})"
        );
        assert_eq!(
            status.counts().active(),
            0,
            "no claim survives a projection change"
        );
        assert_eq!(fixture.control_bytes(), bytes, "the ON record is untouched");
        assert_eq!(
            fixture.sqlite_files(),
            partitions,
            "a refused publish adds no cognition partition"
        );
    }
}

// 6
#[tokio::test]
async fn same_generation_policy_change_after_the_host_read_is_rejected() {
    let fixture = Fixture::new().await;
    fixture.publish(vec![local_record(&fixture, "workspace-a", "a")]).await;
    let host_id = fixture.anchor().await;
    let scope = fixture.scope(&host_id, "workspace-a");
    let binding = fixture.binding(&host_id, "workspace-a").await;
    fixture
        .seed_control(&scope, true, Some(Fixture::bound_policy(&binding)))
        .await;

    let (pause, mut entered) = HostPause::new();
    let _registration = super::super::pauses::register(
        fixture.paths.user_root_dir(),
        super::super::pauses::PausePoint::BeforeClaim,
        pause.clone(),
    );
    let paths = Arc::clone(&fixture.paths);
    let bootstrap = tokio::spawn(async move {
        WorkspaceIntelligenceHost::bootstrap_with_options(
            paths,
            source(),
            WorkspaceIntelligenceHostSurface::Desktop,
            RuntimeDeployment::Embedded,
            options(sleeping()),
        )
        .await
    });
    tokio::time::timeout(DEADLINE, entered.recv())
        .await
        .expect("the host must reach the pause point")
        .expect("the pause channel stays open");

    // Mutate the policy through the owner while the host is between its read
    // and its claim. The generation advances, but the claim carries the exact
    // raw value it read, so the owner refuses it.
    let mut changed = Fixture::bound_policy(&binding);
    changed["domains"]["memory"]["enabled"] = json!(false);
    fixture
        .control()
        .update(
            &scope,
            ControlGenerationExpectation::Exactly(1),
            WorkspaceIntelligenceControlPatch {
                policy: ControlFieldUpdate::Set(changed),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    pause.release();

    let host = tokio::time::timeout(DEADLINE, bootstrap)
        .await
        .expect("bootstrap completes")
        .unwrap();
    let status = host.status().await;
    assert_eq!(status.state(), WorkspaceIntelligenceHostState::Unavailable);
    assert_eq!(
        status.reason(),
        Some(WorkspaceIntelligenceHostReason::AuthorityChanged)
    );
    assert_eq!(status.counts().active(), 0);
    assert!(
        !fixture.cognition_dir().exists(),
        "a refused claim publishes nothing"
    );
}
