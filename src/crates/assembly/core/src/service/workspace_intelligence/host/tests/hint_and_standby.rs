//! Wake-up and take-over: the catalog revision hint is a real pass source, and one
//! standby host takes over exactly once after the owner releases.
//!
//! The fallback delay is an hour in both cases, so a pass that starts can only be the
//! hint's or the standby worker's, and a repeated hint that reads the same facts adds
//! no lease, no token rotation and no write.
use super::*;

// 7b: the catalog revision hint is a real wake-up source, not a decoration. The
// fallback delay is an hour, so a pass can only start because the hint fired.
#[tokio::test]
async fn a_catalog_hint_wakes_a_real_pass_and_a_repeated_hint_adds_no_tenure() {
    let fixture = Fixture::new().await;
    // Two local workspaces. Only the first is enabled before bootstrap, so the
    // bootstrap pass owns something and therefore spawns the standby worker that
    // holds the hint receiver.
    fixture
        .publish(vec![
            local_record(&fixture, "workspace-a", "a"),
            local_record(&fixture, "workspace-b", "b"),
        ])
        .await;
    let host_id = fixture.anchor().await;
    let scope_a = fixture.scope(&host_id, "workspace-a");
    let binding_a = fixture.binding(&host_id, "workspace-a").await;
    fixture
        .seed_control(&scope_a, true, Some(Fixture::bound_policy(&binding_a)))
        .await;

    let (revision, revision_rx) = tokio::sync::watch::channel(0u64);
    let host = WorkspaceIntelligenceHost::bootstrap_with_options(
        Arc::clone(&fixture.paths),
        WorkspaceCatalogSource::from_hint_for_tests(revision_rx),
        WorkspaceIntelligenceHostSurface::Desktop,
        RuntimeDeployment::Embedded,
        options(sleeping()),
    )
    .await;
    let status = host.status().await;
    assert_eq!(status.counts().active(), 1, "the bootstrap pass owns workspace-a");
    assert_eq!(
        status.scope_state("workspace-b"),
        Some(WorkspaceIntelligenceHostScopeState::Disabled),
        "workspace-b has no control record yet: {status:?}"
    );
    assert!(
        host.has_standby_worker_for_tests().await,
        "an enabled scope keeps the hint receiver alive"
    );
    let token_a = fixture
        .token(&scope_a)
        .expect("the bootstrap pass committed a cognition incarnation");
    let scope_b = fixture.scope(&host_id, "workspace-b");
    assert!(
        fixture.token(&scope_b).is_none(),
        "no pass has read workspace-b yet"
    );
    let leases_before_hint = fixture.lock_files();
    assert_eq!(leases_before_hint.len(), 1, "one lease for the one owned scope");

    // Workspace-b becomes enabled ON DISK only. Nothing in this process reports
    // it, so the only thing that can make a pass read it is the hint.
    let binding_b = fixture.binding(&host_id, "workspace-b").await;
    fixture
        .seed_control(&scope_b, true, Some(Fixture::bound_policy(&binding_b)))
        .await;
    let control_records = fixture.control_records();
    assert_eq!(control_records.len(), 2, "one enabled record per scope");

    // (a) One hint event must start a pass that owns the newly enabled scope.
    revision.send(1).unwrap();
    let deadline = tokio::time::Instant::now() + DEADLINE;
    loop {
        let status = host.status().await;
        if status.scope_state("workspace-b")
            == Some(WorkspaceIntelligenceHostScopeState::Active)
        {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the hint must wake a pass: {status:?}"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let status = host.status().await;
    assert_eq!(status.counts().active(), 2, "the hinted pass owns both scopes");
    assert_eq!(status.counts().standby(), 0);
    let token_b = fixture
        .token(&scope_b)
        .expect("the hinted pass committed a cognition incarnation for workspace-b");
    let leases_after_hint = fixture.lock_files();
    assert_eq!(leases_after_hint.len(), 2, "one lease per owned scope");
    assert_eq!(fixture.token(&scope_a).as_deref(), Some(token_a.as_str()));
    assert_eq!(
        fixture.control_records(),
        control_records,
        "a pass never rewrites a control record"
    );
    let partitions = fixture.sqlite_bytes();

    // (b) A second hint with nothing changed on disk must re-read the same facts
    // and add no tenure: no second lease, no token rotation, no control write and
    // no cognition write.
    //
    // The pass is observed rather than assumed. `in_flight` is raised at the top
    // of every evaluation pass, this runtime is single-threaded, and the fallback
    // is an hour away, so a pass that starts now can only be the hint's.
    let deadline = tokio::time::Instant::now() + DEADLINE;
    while host.in_flight_for_tests().await > 0 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the hinted pass must finish before the next hint"
        );
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    revision.send(2).unwrap();
    let deadline = tokio::time::Instant::now() + DEADLINE;
    // `observed` means a pass was seen pending at least once: `in_flight` is
    // raised at pass entry and lowered on drop, so the poll below witnesses the
    // hint-started pass itself, not a later state of it.
    let mut observed = false;
    while tokio::time::Instant::now() < deadline {
        if host.in_flight_for_tests().await > 0 {
            observed = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    assert!(observed, "the second hint must start a pass");
    let deadline = tokio::time::Instant::now() + DEADLINE;
    while host.in_flight_for_tests().await > 0 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the second hinted pass must finish"
        );
        tokio::time::sleep(Duration::from_millis(1)).await;
    }

    assert_eq!(
        fixture.lock_files(),
        leases_after_hint,
        "an empty pass takes no second lease"
    );
    assert_eq!(
        fixture.token(&scope_a).as_deref(),
        Some(token_a.as_str()),
        "workspace-a keeps its incarnation"
    );
    assert_eq!(
        fixture.token(&scope_b).as_deref(),
        Some(token_b.as_str()),
        "workspace-b keeps its incarnation"
    );
    assert_eq!(
        fixture.control_records(),
        control_records,
        "an empty pass writes no control record"
    );
    assert_eq!(
        fixture.sqlite_bytes(),
        partitions,
        "an empty pass writes no cognition partition"
    );
    let status = host.status().await;
    assert_eq!(status.counts().active(), 2, "the same tenure is still reported");
    host.shutdown().await;
}

// 8
#[tokio::test]
async fn standby_takes_over_after_the_owner_releases() {
    let fixture = Fixture::new().await;
    fixture.publish(vec![local_record(&fixture, "workspace-a", "a")]).await;
    let host_id = fixture.anchor().await;
    let scope = fixture.scope(&host_id, "workspace-a");
    let binding = fixture.binding(&host_id, "workspace-a").await;
    fixture
        .seed_control(&scope, true, Some(Fixture::bound_policy(&binding)))
        .await;

    let owner = WorkspaceIntelligenceHost::bootstrap_with_options(
        Arc::clone(&fixture.paths),
        source(),
        WorkspaceIntelligenceHostSurface::Desktop,
        RuntimeDeployment::Embedded,
        options(fast()),
    )
    .await;
    assert_eq!(owner.status().await.state(), WorkspaceIntelligenceHostState::Active);
    let first_token = fixture.token(&scope).expect("owner token");

    let standby = WorkspaceIntelligenceHost::bootstrap_with_options(
        Arc::clone(&fixture.paths),
        source(),
        WorkspaceIntelligenceHostSurface::Desktop,
        RuntimeDeployment::Embedded,
        options(fast()),
    )
    .await;
    let standby_status = standby.status().await;
    assert_eq!(standby_status.counts().active(), 0);
    assert_eq!(standby_status.counts().standby(), 1);
    assert!(standby.has_standby_worker_for_tests().await);
    assert_eq!(fixture.token(&scope), Some(first_token.clone()));

    let shutdown = owner.shutdown().await;
    assert_eq!(shutdown.drain(), WorkspaceIntelligenceHostDrain::Drained);
    assert_eq!(shutdown.state(), WorkspaceIntelligenceHostState::Stopped);
    assert_eq!(owner.status().await.counts().active(), 0);

    let deadline = tokio::time::Instant::now() + DEADLINE;
    loop {
        if standby.status().await.counts().active() == 1 {
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "takeover deadline");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let takeover_token = fixture.token(&scope).expect("takeover token");
    assert_ne!(takeover_token, first_token, "the token must advance");

    // Exactly one takeover: the standby host keeps its claim instead of
    // re-claiming on every fallback tick.
    tokio::time::sleep(SETTLE).await;
    assert_eq!(standby.status().await.counts().active(), 1);
    assert_eq!(fixture.token(&scope), Some(takeover_token));
}
