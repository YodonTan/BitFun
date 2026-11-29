//! Shutdown drain: a timed-out drain stays `Draining`, a claim that finishes after
//! the drain started is never republished, and a zero drop inside the wait window is
//! still observed.
//!
//! Every case parks real owner work behind the cross-process control guard or a
//! registered pause point, so the outstanding work it reports is real and the late
//! finish is measured instead of fabricated.
use super::*;

// 9
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn drain_timeout_stays_draining_and_never_publishes_late() {
    let fixture = Fixture::new().await;
    fixture.publish(vec![local_record(&fixture, "workspace-a", "a")]).await;
    let host_id = fixture.anchor().await;
    let scope = fixture.scope(&host_id, "workspace-a");
    let binding = fixture.binding(&host_id, "workspace-a").await;

    // Bootstrap with no control record: nothing is enabled and nothing runs.
    let host = WorkspaceIntelligenceHost::bootstrap_with_options(
        Arc::clone(&fixture.paths),
        source(),
        WorkspaceIntelligenceHostSurface::Desktop,
        RuntimeDeployment::Embedded,
        options(HostTiming::new(
            Duration::from_secs(3600),
            Duration::from_secs(3600),
            Duration::from_millis(200),
        )),
    )
    .await;
    assert_eq!(host.status().await.state(), WorkspaceIntelligenceHostState::Inactive);

    fixture
        .seed_control(&scope, true, Some(Fixture::bound_policy(&binding)))
        .await;
    // Hold the control guard so the owner claim blocks after taking its lease.
    let digest = {
        let mut hasher = Sha256::new();
        hasher.update(scope.as_bytes());
        format!("{:x}", hasher.finalize())
    };
    let record_path = fixture.control_dir().join(format!("{digest}.json"));
    let guard = JsonFileStore
        .acquire_cross_process_lock(&record_path)
        .await
        .expect("fixture holds the control guard");

    let evaluation = tokio::spawn({
        let host = host.clone();
        async move { host.evaluate_for_tests().await }
    });
    // The pass must be inside the owner claim when the drain starts. A pass that
    // is still reading now refuses the claim before taking a lease, which is the
    // correct behaviour but not the blocked-owner condition this test pins.
    wait_for_owner_lease(&fixture).await;

    let shutdown = host.shutdown().await;
    assert_eq!(
        shutdown.drain(),
        WorkspaceIntelligenceHostDrain::DrainTimedOut { outstanding: 1 },
        "the blocking owner must be reported, not hidden"
    );
    assert_eq!(
        shutdown.state(),
        WorkspaceIntelligenceHostState::Draining,
        "a timed-out drain stays incomplete, never stopped"
    );

    drop(guard);
    tokio::time::timeout(DEADLINE, evaluation)
        .await
        .expect("the blocked owner finishes once the guard is released")
        .unwrap();

    let status = host.status().await;
    assert_eq!(
        status.state(),
        WorkspaceIntelligenceHostState::Draining,
        "the host must not promote itself to stopped after the fact"
    );
    assert_eq!(status.counts().active(), 0);
    assert_eq!(
        status.scope_state("workspace-a"),
        Some(WorkspaceIntelligenceHostScopeState::Blocked(
            WorkspaceIntelligenceHostReason::ClaimRefused
        )),
        "a claim completing after the drain started must not be published"
    );
    // No assertion about a rollback: the owner's own writes are untouched.
}

// M2: an already-owned claim must obey the same drop rule as a fresh one.
#[tokio::test]
async fn an_owned_claim_finishing_after_the_drain_started_is_not_republished() {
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
        options(HostTiming::new(
            Duration::from_secs(3600),
            Duration::from_secs(3600),
            Duration::from_millis(200),
        )),
    )
    .await;
    let status = host.status().await;
    assert_eq!(status.counts().active(), 1, "the first pass owns the scope");

    // Park the second pass inside the lock-backed owner read, which is the
    // re-verification path of the tenure this host already holds.
    let digest = {
        let mut hasher = Sha256::new();
        hasher.update(scope.as_bytes());
        format!("{:x}", hasher.finalize())
    };
    let record_path = fixture.control_dir().join(format!("{digest}.json"));
    let guard = JsonFileStore
        .acquire_cross_process_lock(&record_path)
        .await
        .expect("fixture holds the control guard");

    let evaluation = tokio::spawn({
        let host = host.clone();
        async move { host.evaluate_for_tests().await }
    });
    wait_for_in_flight(&host, 1).await;

    let shutdown = host.shutdown().await;
    assert_eq!(
        shutdown.drain(),
        WorkspaceIntelligenceHostDrain::DrainTimedOut { outstanding: 1 }
    );
    assert_eq!(shutdown.state(), WorkspaceIntelligenceHostState::Draining);

    drop(guard);
    tokio::time::timeout(DEADLINE, evaluation)
        .await
        .expect("the parked pass finishes once the guard is released")
        .unwrap();

    let status = host.status().await;
    assert_eq!(
        status.counts().active(),
        0,
        "an owned claim re-verified after the drain started must not be counted active"
    );
    // The fixture does not pin which lock-backed owner call parks the pass, so
    // the exact blocked reason is not asserted. What is asserted is the rule:
    // no path may report `active` tenure once the drain has started.
    assert_ne!(
        status.scope_state("workspace-a"),
        Some(WorkspaceIntelligenceHostScopeState::Active),
        "a tenure that outlived the drain start is never re-published"
    );
    assert_eq!(
        status.state(),
        WorkspaceIntelligenceHostState::Draining,
        "the timed-out drain stays incomplete"
    );
    // No assertion on the `.lock` inode: the owner never deletes it, so its
    // existence cannot tell held tenure from released tenure.
}

// M3: a 1 -> 0 in-flight drop between the check and the wait must not be lost.
#[tokio::test]
async fn an_in_flight_drop_between_the_check_and_the_wait_still_drains() {
    let fixture = Fixture::new().await;
    fixture.publish(vec![local_record(&fixture, "workspace-a", "a")]).await;
    let host_id = fixture.anchor().await;
    let scope = fixture.scope(&host_id, "workspace-a");
    let binding = fixture.binding(&host_id, "workspace-a").await;
    fixture
        .seed_control(&scope, true, Some(Fixture::bound_policy(&binding)))
        .await;

    // The pause must be registered before the first bootstrap pass, because the
    // host resolves its pause points once, at construction. It parks the drain
    // loop exactly between its in-flight check and its wait, which is the only
    // window where a notification can be lost.
    let (pause, mut entered) = HostPause::new();
    let _registration = super::super::pauses::register(
        fixture.paths.user_root_dir(),
        super::super::pauses::PausePoint::DrainWait,
        pause.clone(),
    );

    let host = WorkspaceIntelligenceHost::bootstrap_with_options(
        Arc::clone(&fixture.paths),
        source(),
        WorkspaceIntelligenceHostSurface::Desktop,
        RuntimeDeployment::Embedded,
        options(HostTiming::new(
            Duration::from_secs(3600),
            Duration::from_secs(3600),
            // Far longer than the outer `DEADLINE` on purpose: if the 1 -> 0
            // notification were lost, the drain loop could only exit by
            // reaching its own budget, so the outer guard — not an elapsed-time
            // assertion — is what proves the wake-up arrived.
            Duration::from_secs(3600),
        )),
    )
    .await;

    let digest = {
        let mut hasher = Sha256::new();
        hasher.update(scope.as_bytes());
        format!("{:x}", hasher.finalize())
    };
    let record_path = fixture.control_dir().join(format!("{digest}.json"));
    let guard = JsonFileStore
        .acquire_cross_process_lock(&record_path)
        .await
        .expect("fixture holds the control guard");

    let evaluation = tokio::spawn({
        let host = host.clone();
        async move { host.evaluate_for_tests().await }
    });
    wait_for_in_flight(&host, 1).await;

    let draining = tokio::spawn({
        let host = host.clone();
        async move { host.shutdown().await }
    });
    tokio::time::timeout(DEADLINE, entered.recv())
        .await
        .expect("the drain loop must reach the in-flight window")
        .expect("the pause channel stays open");

    // The only in-flight pass finishes while the drain loop is parked: its
    // 1 -> 0 drop notifies an interest that must already be registered.
    drop(guard);
    tokio::time::timeout(DEADLINE, evaluation)
        .await
        .expect("the parked pass finishes once the guard is released")
        .unwrap();
    assert_eq!(host.in_flight_for_tests().await, 0);
    pause.release();

    let shutdown = tokio::time::timeout(DEADLINE, draining)
        .await
        .expect("the drain must not wait for its full budget")
        .unwrap();
    assert_eq!(
        shutdown.drain(),
        WorkspaceIntelligenceHostDrain::Drained,
        "a notification that arrives inside the window must still be observed"
    );
    assert_eq!(shutdown.state(), WorkspaceIntelligenceHostState::Stopped);
}
