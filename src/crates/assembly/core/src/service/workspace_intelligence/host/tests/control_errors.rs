//! An unreadable catalog or control record is reported instead of claimed.
//!
//! Each case pins one contract the two errors must not break: a pass that cannot
//! enumerate the scopes releases its own tenure instead of settling while still
//! holding it, and an unreadable control record neither mints a wake-up worker nor
//! kills one that was already earned. The last case pins the commit-versus-publish
//! window, where a binding rewrite must drop a claim whose owner already committed.
use super::*;

// M1: an unreadable catalog must not leave held tenure behind. `Unavailable`
// is documented as "no scope is owned", so the pass that cannot enumerate the
// scopes releases its own claims instead of settling while still holding them.
#[tokio::test]
async fn a_catalog_read_error_releases_held_tenure_and_reports_unavailable() {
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
    assert_eq!(host.status().await.counts().active(), 1, "the first pass owns it");
    assert_eq!(host.status().await.scopes().len(), 1);

    // Replace the registry the host must decode with an undecodable document:
    // the next pass has no authority to prove tenure over.
    let valid = std::fs::read(fixture.registry_path()).unwrap();
    std::fs::write(fixture.registry_path(), b"{ \"workspaces\": ").unwrap();
    host.evaluate_for_tests().await;

    let status = host.status().await;
    assert_eq!(status.state(), WorkspaceIntelligenceHostState::Unavailable);
    assert_eq!(
        status.reason(),
        Some(WorkspaceIntelligenceHostReason::CatalogUnreadable)
    );
    assert_eq!(
        status.counts().active(),
        0,
        "the tenure the previous pass held is released, not reported as owned"
    );
    assert_eq!(status.counts().standby(), 0);
    assert!(
        status.scopes().is_empty(),
        "a pass with no authority reports no scope"
    );

    // The OS lease is the load-bearing part: once the registry is readable
    // again another host must be able to claim the scope. If the unreadable
    // pass had kept `book.claims`, this host would still hold the lease and
    // the second host would only ever be standby.
    std::fs::write(fixture.registry_path(), &valid).unwrap();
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
        second_status.counts().active(),
        1,
        "the released tenure is free for the next host: {second_status:?}"
    );
    assert_eq!(second_status.counts().standby(), 0);
}

// M2: a fresh host that has never confirmed an enabled scope must not mint a
// wake-up worker out of an unreadable control record.
//
// This is the same baseline as "no anchor starts no task": the host has no ON
// evidence at all, so there is nothing to retry, and the retry pass it is not
// given must not earn one for itself either. The control record really exists on
// disk — it is just undecodable — so the only fact under test is readability.
#[tokio::test]
async fn a_fresh_host_with_only_an_unreadable_control_record_starts_no_worker() {
    let fixture = Fixture::new().await;
    fixture.publish(vec![local_record(&fixture, "workspace-a", "a")]).await;
    let host_id = fixture.anchor().await;
    let scope = fixture.scope(&host_id, "workspace-a");
    let binding = fixture.binding(&host_id, "workspace-a").await;
    // A real, valid, enabled record first: if the host could read it, it would
    // claim. Only the overwrite below makes it unreadable.
    fixture
        .seed_control(&scope, true, Some(Fixture::bound_policy(&binding)))
        .await;
    let record: Value = serde_json::from_slice(&fixture.control_bytes()).unwrap();
    assert_eq!(record["enabled"], json!(true), "the seeded record really is ON");

    let corrupt = fixture.overwrite_control_record(b"this is not a control record");
    let preserved = fixture.control_records();
    assert_eq!(preserved.len(), 1, "the record still exists under the control root");
    assert_eq!(preserved[0].1, corrupt, "the bytes are exactly the corrupt ones");
    let before = fixture.tree_hash();
    let registry_bytes = std::fs::read(fixture.registry_path()).unwrap();

    let host = WorkspaceIntelligenceHost::bootstrap_with_options(
        Arc::clone(&fixture.paths),
        source(),
        WorkspaceIntelligenceHostSurface::Desktop,
        RuntimeDeployment::Embedded,
        options(sleeping()),
    )
    .await;
    let status = host.status().await;
    assert_eq!(
        status.state(),
        WorkspaceIntelligenceHostState::Unavailable,
        "an unreadable authority leaves nothing provable: {status:?}"
    );
    assert_eq!(
        status.reason(),
        Some(WorkspaceIntelligenceHostReason::ControlUnreadable)
    );
    assert_eq!(status.counts().active(), 0);
    assert_eq!(status.counts().standby(), 0);
    // `invalid` is the bucket of BLOCKED rows, so the honest count for one
    // unreadable scope is one blocked row and nothing owned. The zero-tenure
    // claim is the lease/sqlite assertions below, not this count.
    assert_eq!(status.counts().invalid(), 1, "one blocked row, nothing owned");
    assert_eq!(
        status.scope_state("workspace-a"),
        Some(WorkspaceIntelligenceHostScopeState::Blocked(
            WorkspaceIntelligenceHostReason::ControlUnreadable
        ))
    );
    assert!(
        !host.has_standby_worker_for_tests().await,
        "a host with no ON evidence spawns no wake-up task: {status:?}"
    );
    assert!(fixture.lock_files().is_empty(), "no lease is attempted");
    assert!(fixture.sqlite_files().is_empty(), "no cognition partition");
    assert_eq!(
        fixture.control_records(),
        preserved,
        "the unreadable record is preserved, never repaired or deleted"
    );
    assert_eq!(
        std::fs::read(fixture.registry_path()).unwrap(),
        registry_bytes,
        "the persisted registry is never rewritten"
    );
    assert_eq!(fixture.tree_hash(), before, "the user root is untouched");

    // The retry path itself must not earn a worker. If one unreadable pass could
    // set the flag, the second pass below would already have a worker in place
    // and would keep the fallback alive forever on nothing.
    for _ in 0..2 {
        host.evaluate_for_tests().await;
        assert!(
            !host.has_standby_worker_for_tests().await,
            "a repeated unreadable pass still has no ON evidence to retry"
        );
        assert_eq!(
            fixture.control_records(),
            preserved,
            "no pass rewrites the unreadable record"
        );
    }
    let status = host.status().await;
    assert_eq!(
        status.state(),
        WorkspaceIntelligenceHostState::Unavailable,
        "the retried pass reaches the same typed state: {status:?}"
    );
    assert_eq!(fixture.tree_hash(), before, "the user root is untouched");
}

// L1: an already-earned ON recovery must survive a control read error. The
// worker is not a permanent flag — it lives only in this process and only for a
// scope this host really read as enabled — but a single unreadable read must not
// kill it, or the transient fault would become permanent.
#[tokio::test]
async fn an_enabled_host_keeps_its_recovery_worker_across_a_control_read_error() {
    let poll = Duration::from_millis(1);
    let fixture = Fixture::new().await;
    fixture.publish(vec![local_record(&fixture, "workspace-a", "a")]).await;
    let host_id = fixture.anchor().await;
    let scope = fixture.scope(&host_id, "workspace-a");
    let binding = fixture.binding(&host_id, "workspace-a").await;
    fixture
        .seed_control(&scope, true, Some(Fixture::bound_policy(&binding)))
        .await;
    let original = fixture.control_bytes();

    // `fast()` timing, so the worker really is the thing that retries on its own.
    let host = WorkspaceIntelligenceHost::bootstrap_with_options(
        Arc::clone(&fixture.paths),
        source(),
        WorkspaceIntelligenceHostSurface::Desktop,
        RuntimeDeployment::Embedded,
        options(fast()),
    )
    .await;
    let deadline = tokio::time::Instant::now() + DEADLINE;
    loop {
        let status = host.status().await;
        if status.scope_state("workspace-a") == Some(WorkspaceIntelligenceHostScopeState::Active)
            && host.has_standby_worker_for_tests().await
        {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the enabled scope must be owned by a host with a worker: {status:?}"
        );
        tokio::time::sleep(poll).await;
    }
    let owned = host.status().await;
    assert_eq!(owned.counts().active(), 1, "the enabled scope is owned first");
    assert_eq!(fixture.control_bytes(), original, "the host never wrote control");

    // One truncated document: the record is still there, but the owner cannot
    // decode it, so the pass must report the scope as blocked.
    let corrupt = fixture.overwrite_control_record(b"{\"enabled\":");
    let preserved = fixture.control_records();
    assert_eq!(preserved.len(), 1);
    assert_eq!(preserved[0].1, corrupt, "the bytes are exactly the truncated JSON");
    let deadline = tokio::time::Instant::now() + DEADLINE;
    loop {
        let status = host.status().await;
        if status.scope_state("workspace-a")
            == Some(WorkspaceIntelligenceHostScopeState::Blocked(
                WorkspaceIntelligenceHostReason::ControlUnreadable,
            ))
        {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the worker must retry into the unreadable record: {status:?}"
        );
        tokio::time::sleep(poll).await;
    }
    assert_eq!(
        fixture.control_records(),
        preserved,
        "the unreadable record is preserved"
    );
    // The load-bearing assertion of this test: the earned recovery outlived the
    // error instead of being killed by it.
    assert!(
        host.has_standby_worker_for_tests().await,
        "an earned ON recovery must survive a control read error"
    );

    // Restoring the valid bytes must be enough: the worker retries into a readable
    // ON record again and the scope is owned once more.
    fixture.overwrite_control_record(&original);
    let deadline = tokio::time::Instant::now() + DEADLINE;
    loop {
        let status = host.status().await;
        if status.scope_state("workspace-a") == Some(WorkspaceIntelligenceHostScopeState::Active)
            && status.counts().active() == 1
        {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the kept worker must recover the scope: {status:?}"
        );
        tokio::time::sleep(poll).await;
    }
    let recovered = host.status().await;
    assert_eq!(recovered.counts().active(), 1);
    assert_eq!(recovered.counts().standby(), 0);
    assert_ne!(
        recovered.state(),
        WorkspaceIntelligenceHostState::Unavailable,
        "a recovered host is not Unavailable: {recovered:?}"
    );
    assert_eq!(
        fixture.control_bytes(),
        original,
        "the host never rewrote the control record"
    );
    assert!(
        host.has_standby_worker_for_tests().await,
        "the recovered host keeps its worker"
    );
    // The error pass released the tenure it could no longer prove (the OS lease is
    // dropped; the lease file and the persisted incarnation stay), so recovery
    // re-acquires the lease and mints a NEW incarnation. Only "a token exists" is
    // asserted here on purpose: asserting equality would pin the opposite of what
    // was measured.
    assert!(
        fixture.token(&scope).is_some(),
        "the recovered scope has a cognition incarnation"
    );
}

// T-B: the commit-versus-publish window. The owner claim commits, then the
// persisted binding changes before the pass publishes tenure, so the claim
// must be dropped instead of handed off.
#[tokio::test]
async fn a_binding_change_between_the_owner_commit_and_publish_is_not_published() {
    let fixture = Fixture::new().await;
    fixture.publish(vec![local_record(&fixture, "workspace-a", "a")]).await;
    let host_id = fixture.anchor().await;
    let scope = fixture.scope(&host_id, "workspace-a");
    let binding = fixture.binding(&host_id, "workspace-a").await;
    fixture
        .seed_control(&scope, true, Some(Fixture::bound_policy(&binding)))
        .await;
    let control = fixture.control_bytes();

    let (pause, mut entered) = HostPause::new();
    let _registration = super::super::pauses::register(
        fixture.paths.user_root_dir(),
        super::super::pauses::PausePoint::AfterClaim,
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
        .expect("the host must reach the post-claim pause")
        .expect("the pause channel stays open");

    // Strictly after the owner claim: the incarnation advance is committed (so
    // the partition already carries this claim's token) and the lease is held,
    // while nothing has been published.
    let token = fixture
        .token(&scope)
        .expect("the owner claim committed before the pause");
    let partitions = fixture.sqlite_files();
    assert!(
        !partitions.is_empty(),
        "the claim initialized the cognition partition"
    );

    // The persisted binding changes while the claim is committed and
    // unpublished: same workspace id, now a worktree child, written through the
    // real owner.
    fixture
        .publish(vec![
            local_record(&fixture, "parent-workspace", "parent"),
            child_record(&fixture, "workspace-a", "parent-workspace", "child"),
        ])
        .await;
    pause.release();

    let host = tokio::time::timeout(DEADLINE, bootstrap)
        .await
        .expect("bootstrap completes")
        .unwrap();
    let status = host.status().await;
    assert_eq!(
        status.counts().active(),
        0,
        "a claim whose binding changed before publish is never handed off: {status:?}"
    );
    assert_ne!(status.state(), WorkspaceIntelligenceHostState::Active);
    assert_eq!(status.state(), WorkspaceIntelligenceHostState::Unavailable);
    assert_eq!(
        status.reason(),
        Some(WorkspaceIntelligenceHostReason::BindingChanged)
    );
    assert_eq!(
        status.scope_state("workspace-a"),
        Some(WorkspaceIntelligenceHostScopeState::Blocked(
            WorkspaceIntelligenceHostReason::BindingChanged
        ))
    );
    let debug = format!("{status:?}");
    assert!(
        !debug.contains(&scope),
        "status is keyed by the workspace id, never the scope string: {debug}"
    );
    assert!(
        !debug.contains(&token),
        "the unpublished claim token never reaches status data: {debug}"
    );
    assert_eq!(fixture.control_bytes(), control, "the ON record is byte-identical");
    // The refused publish writes no revision: the partition keeps exactly the
    // state the claim itself committed and gains no second one.
    assert_eq!(fixture.token(&scope).as_deref(), Some(token.as_str()));
    assert_eq!(fixture.sqlite_files(), partitions, "no new cognition partition");
}
