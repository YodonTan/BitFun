//! Profile gating and multi-process evidence: the exhaustive delivery gate, exactly
//! one active and one standby host per user root, a cross-process registry rewrite,
//! and the frozen governed enum names.
//!
//! The gate is matched with no wildcard arm, and the last case repeats that shape over
//! the services owner's claim and commit enums, so a new variant fails to compile here
//! instead of silently changing a code.
use super::*;

// 10
#[tokio::test]
async fn profile_gates_are_exhaustive_and_typed() {
    use WorkspaceIntelligenceHostSurface as Surface;
    use WorkspaceIntelligenceHostUnsupportedProfile as Unsupported;

    let surfaces = [
        Surface::Desktop,
        Surface::CliInteractive,
        Surface::CliExecution,
        Surface::ServerLoopback,
        Surface::ServerStdio,
        Surface::Daemon,
        Surface::DetachedDispatch,
        Surface::Management,
        Surface::SharedRuntime,
        Surface::Acp,
        Surface::SdkHostApp,
        Surface::PeerController,
    ];
    let deployments = [RuntimeDeployment::Embedded, RuntimeDeployment::Shared];
    let mut allowed = Vec::new();
    for surface in surfaces {
        for deployment in deployments {
            if profile_support(surface, deployment).is_ok() {
                allowed.push((surface, deployment));
            }
        }
    }
    assert_eq!(
        allowed,
        vec![
            (Surface::Desktop, RuntimeDeployment::Embedded),
            (Surface::CliInteractive, RuntimeDeployment::Embedded),
            (Surface::CliExecution, RuntimeDeployment::Embedded),
            (Surface::ServerLoopback, RuntimeDeployment::Embedded),
        ]
    );
    // `Shared` means a shared runtime owns the scope and has not drained it.
    // No surface may admit such a scope, so the refusal is total; the reason is
    // the deployment's own unless the surface is refused for a stronger,
    // surface-specific delivery reason.
    for surface in surfaces {
        let outcome = profile_support(surface, RuntimeDeployment::Shared);
        assert!(
            outcome.is_err(),
            "{surface:?} must reject a shared deployment"
        );
        if profile_support(surface, RuntimeDeployment::Embedded).is_ok() {
            assert_eq!(
                outcome,
                Err(Unsupported::SharedRuntime),
                "{surface:?} admits an embedded runtime, so its shared refusal is the deployment"
            );
        }
    }
    // `Daemon` is refused by its delivery, not by the deployment: the typed
    // reason is what the CLI renders as Install/Skip, never UI copy here.
    assert_eq!(
        profile_support(Surface::Daemon, RuntimeDeployment::Embedded),
        Err(Unsupported::Daemon)
    );
    assert_eq!(
        profile_support(Surface::SharedRuntime, RuntimeDeployment::Embedded),
        Err(Unsupported::SharedRuntime)
    );
    assert_eq!(
        profile_support(Surface::ServerStdio, RuntimeDeployment::Embedded),
        Err(Unsupported::ServerStdio)
    );

    // An unsupported profile bootstraps nothing at all.
    let fixture = Fixture::new().await;
    fixture.publish(vec![local_record(&fixture, "workspace-a", "a")]).await;
    let before = fixture.tree_hash();
    let host = WorkspaceIntelligenceHost::bootstrap_with_options(
        Arc::clone(&fixture.paths),
        source(),
        Surface::Daemon,
        RuntimeDeployment::Embedded,
        options(sleeping()),
    )
    .await;
    let status = host.status().await;
    assert_eq!(status.state(), WorkspaceIntelligenceHostState::Unavailable);
    assert_eq!(
        status.reason(),
        Some(WorkspaceIntelligenceHostReason::ProfileUnsupported(
            Unsupported::Daemon
        ))
    );
    assert!(!status.anchor_present());
    assert!(!host.has_standby_worker_for_tests().await);
    assert!(fixture.lock_files().is_empty());
    assert!(!fixture.cognition_dir().exists());
    assert_eq!(fixture.tree_hash(), before, "an unsupported profile writes nothing");
}

// 11
#[tokio::test]
async fn two_processes_have_exactly_one_active_and_one_standby() {
    const CHILD_USER_ROOT: &str = "OPENBITFUN_WI_HOST_CHILD_USER_ROOT";
    const CHILD_SYNC: &str = "OPENBITFUN_WI_HOST_CHILD_SYNC";
    const CHILD_ROLE: &str = "OPENBITFUN_WI_HOST_CHILD_ROLE";

    struct Child(std::process::Child);

    impl Drop for Child {
        fn drop(&mut self) {
            // Kills only this fixture's own children.
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    fn spawn_child(user_root: &Path, sync: &Path, role: &str) -> Child {
        let mut command =
            openbitfun_services_core::process_manager::create_command(std::env::current_exe().unwrap());
        Child(
            command
                .args([
                    "--exact",
                    "service::workspace_intelligence::host::tests::profile_and_process::host_process_fixture",
                    "--nocapture",
                ])
                .env(CHILD_USER_ROOT, user_root)
                .env(CHILD_SYNC, sync)
                .env(CHILD_ROLE, role)
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .unwrap(),
        )
    }

    async fn wait_marker(path: &Path) -> String {
        let deadline = tokio::time::Instant::now() + DEADLINE;
        loop {
            if let Ok(text) = tokio::fs::read_to_string(path).await {
                return text;
            }
            assert!(tokio::time::Instant::now() < deadline, "marker deadline: {}", path.display());
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    let fixture = Fixture::new().await;
    fixture.publish(vec![local_record(&fixture, "workspace-a", "a")]).await;
    let host_id = fixture.anchor().await;
    let scope = fixture.scope(&host_id, "workspace-a");
    let binding = fixture.binding(&host_id, "workspace-a").await;
    fixture
        .seed_control(&scope, true, Some(Fixture::bound_policy(&binding)))
        .await;
    let anchor_before = fixture.anchor_bytes();

    let sync = fixture.dir.path().join("sync");
    std::fs::create_dir_all(&sync).unwrap();
    let user_root = fixture.paths.user_root_dir().to_path_buf();
    let mut children = [
        spawn_child(&user_root, &sync, "a"),
        spawn_child(&user_root, &sync, "b"),
    ];
    wait_marker(&sync.join("a.ready")).await;
    wait_marker(&sync.join("b.ready")).await;
    tokio::fs::write(sync.join("start.ready"), b"start").await.unwrap();
    let outcomes = [wait_marker(&sync.join("a.outcome")).await, wait_marker(&sync.join("b.outcome")).await];
    assert_eq!(
        outcomes.iter().filter(|outcome| *outcome == "active").count(),
        1,
        "exactly one process owns the scope: {outcomes:?}"
    );
    assert_eq!(
        outcomes.iter().filter(|outcome| *outcome == "standby").count(),
        1,
        "exactly one process is standby: {outcomes:?}"
    );
    assert_eq!(fixture.anchor_bytes(), anchor_before, "children never rewrite the anchor");
    assert!(fixture.token(&scope).is_some(), "the winner minted one claim");

    tokio::fs::write(sync.join("release.ready"), b"release").await.unwrap();
    let deadline = tokio::time::Instant::now() + DEADLINE;
    for child in &mut children {
        loop {
            if let Some(status) = child.0.try_wait().unwrap() {
                assert!(status.success());
                break;
            }
            assert!(tokio::time::Instant::now() < deadline, "child exit deadline");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }
}

/// Child process body of [`two_processes_have_exactly_one_active_and_one_standby`].
#[tokio::test]
async fn host_process_fixture() {
    const CHILD_USER_ROOT: &str = "OPENBITFUN_WI_HOST_CHILD_USER_ROOT";
    const CHILD_SYNC: &str = "OPENBITFUN_WI_HOST_CHILD_SYNC";
    const CHILD_ROLE: &str = "OPENBITFUN_WI_HOST_CHILD_ROLE";
    let Some(user_root) = std::env::var_os(CHILD_USER_ROOT) else {
        return;
    };
    let sync = PathBuf::from(std::env::var_os(CHILD_SYNC).unwrap());
    let role = std::env::var(CHILD_ROLE).unwrap();
    let paths = Arc::new(PathManager::with_user_root_for_tests(PathBuf::from(user_root)));
    tokio::fs::write(sync.join(format!("{role}.ready")), b"ready").await.unwrap();
    let deadline = tokio::time::Instant::now() + DEADLINE;
    while !sync.join("start.ready").exists() {
        assert!(tokio::time::Instant::now() < deadline, "start deadline");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let host = WorkspaceIntelligenceHost::bootstrap_with_options(
        paths,
        source(),
        WorkspaceIntelligenceHostSurface::Desktop,
        RuntimeDeployment::Embedded,
        options(sleeping()),
    )
    .await;
    let status = host.status().await;
    tokio::fs::write(
        sync.join(format!("{role}.outcome")),
        if status.counts().active() > 0 {
            "active"
        } else if status.counts().standby() > 0 {
            "standby"
        } else {
            status.state().code()
        },
    )
    .await
    .unwrap();
    while !sync.join("release.ready").exists() {
        assert!(tokio::time::Instant::now() < deadline, "release deadline");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    host.shutdown().await;
}

// T-A: another process rewrites the persisted registry and this host, which has
// no watch hint at all, must still refuse the stale tenure.
#[tokio::test]
async fn a_cross_process_registry_rewrite_is_detected_without_any_watch_hint() {
    const CHILD_BASE: &str = "OPENBITFUN_WI_HOST_REWRITE_BASE";
    const CHILD_SYNC: &str = "OPENBITFUN_WI_HOST_REWRITE_SYNC";

    struct Child(std::process::Child);

    impl Drop for Child {
        fn drop(&mut self) {
            // Kills only this fixture's own child.
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    let fixture = Fixture::new().await;
    fixture.publish(vec![local_record(&fixture, "workspace-a", "a")]).await;
    let host_id = fixture.anchor().await;
    let scope = fixture.scope(&host_id, "workspace-a");
    let binding = fixture.binding(&host_id, "workspace-a").await;
    fixture
        .seed_control(&scope, true, Some(Fixture::bound_policy(&binding)))
        .await;
    let control = fixture.control_bytes();
    let registry_before = std::fs::read(fixture.registry_path()).unwrap();

    // `source()` carries NO revision hint, so no watch event can exist for this
    // rewrite, and `fast()` timing makes the coarse fallback the thing that
    // notices it.
    let host = WorkspaceIntelligenceHost::bootstrap_with_options(
        Arc::clone(&fixture.paths),
        source(),
        WorkspaceIntelligenceHostSurface::Desktop,
        RuntimeDeployment::Embedded,
        options(fast()),
    )
    .await;
    let status = host.status().await;
    assert_eq!(status.counts().active(), 1, "this host owns the scope first");
    let leases = fixture.lock_files();
    let partitions = fixture.sqlite_files();
    assert_eq!(leases.len(), 1, "one lease for the one owned scope");
    assert!(!partitions.is_empty(), "an owned scope has a cognition partition");

    let sync = fixture.dir.path().join("rewrite-sync");
    std::fs::create_dir_all(&sync).unwrap();
    let mut child = Child(
        openbitfun_services_core::process_manager::create_command(
            std::env::current_exe().unwrap(),
        )
        .args([
            "--exact",
            "service::workspace_intelligence::host::tests::profile_and_process::host_registry_rewrite_fixture",
            "--nocapture",
        ])
        .env(CHILD_BASE, fixture.dir.path())
        .env(CHILD_SYNC, &sync)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap(),
    );
    assert_eq!(await_marker(&sync.join("rewritten")).await, "rewritten");

    // The negative that matters: the child really changed the registry on disk.
    // The parent re-reads it through the owner decoder and sees the new facts.
    let rewritten = catalog_readonly::read_persisted_catalog(&fixture.paths)
        .await
        .unwrap();
    let workspace = rewritten
        .workspace("workspace-a")
        .expect("the rewritten record stays eligible");
    assert!(
        workspace.is_worktree_child(),
        "the child process rewrote the persisted workspace facts"
    );
    assert_eq!(workspace.worktree_parent_id(), Some("parent-workspace"));
    assert_ne!(
        std::fs::read(fixture.registry_path()).unwrap(),
        registry_before,
        "the registry bytes on disk really changed"
    );

    // No explicit pass and no hint: the bounded fallback must re-read the
    // registry and refuse the tenure it can no longer prove.
    let deadline = tokio::time::Instant::now() + DEADLINE;
    loop {
        let status = host.status().await;
        if status.scope_state("workspace-a")
            == Some(WorkspaceIntelligenceHostScopeState::Blocked(
                WorkspaceIntelligenceHostReason::BindingChanged,
            ))
        {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the fallback must re-read the registry with no hint: {status:?}"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    let status = host.status().await;
    assert_eq!(status.counts().active(), 0, "the stale tenure is not counted active");
    assert_eq!(status.counts().standby(), 0, "no new claim is attempted");
    assert_eq!(status.state(), WorkspaceIntelligenceHostState::Unavailable);
    assert_eq!(
        status.reason(),
        Some(WorkspaceIntelligenceHostReason::BindingChanged)
    );
    let debug = format!("{status:?}");
    assert!(
        !debug.contains(&scope),
        "status is keyed by the workspace id, never the scope string: {debug}"
    );
    assert!(
        !debug.contains(anchor_suffix(&host_id)),
        "no anchor suffix in status data either: {debug}"
    );
    assert_eq!(
        fixture.control_bytes(),
        control,
        "the persisted ON record is byte-for-byte untouched"
    );
    assert_eq!(fixture.lock_files(), leases, "no new lease file appears");
    assert_eq!(
        fixture.sqlite_files(),
        partitions,
        "no new cognition partition appears"
    );

    let deadline = tokio::time::Instant::now() + DEADLINE;
    loop {
        if let Some(status) = child.0.try_wait().unwrap() {
            assert!(status.success(), "the child process wrote the registry and exited");
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "child exit deadline");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    host.shutdown().await;
}

/// Child process body of [`a_cross_process_registry_rewrite_is_detected_without_any_watch_hint`].
///
/// It rewrites the shared user root's persisted registry through the real
/// persistence owner: same key, same product identity, typed records.
#[tokio::test]
async fn host_registry_rewrite_fixture() {
    const CHILD_BASE: &str = "OPENBITFUN_WI_HOST_REWRITE_BASE";
    const CHILD_SYNC: &str = "OPENBITFUN_WI_HOST_REWRITE_SYNC";
    let Some(base) = std::env::var_os(CHILD_BASE) else {
        return;
    };
    let base = PathBuf::from(base);
    let sync = PathBuf::from(std::env::var_os(CHILD_SYNC).unwrap());
    let paths = PathManager::with_user_root_for_tests(base.join("user"));
    save_registry(
        &paths,
        vec![
            local_record_at(&base, "parent-workspace", "parent"),
            child_record_at(&base, "workspace-a", "parent-workspace", "child"),
        ],
    )
    .await;
    tokio::fs::write(sync.join("rewritten"), b"rewritten").await.unwrap();
}

// 12
#[test]
fn frozen_governed_enums_are_symbol_stable() {
    // Compile-checked exhaustive matches with no wildcard arm: a new variant
    // in the services owner fails here instead of silently changing a code.
    fn claim_refusal_code(refusal: &GovernedClaimRefusal) -> &'static str {
        match refusal {
            GovernedClaimRefusal::ForeignSnapshot => "foreign_snapshot",
            GovernedClaimRefusal::ForeignBinding => "foreign_binding",
            GovernedClaimRefusal::NotObserved => "not_observed",
            GovernedClaimRefusal::NotEnabled => "not_enabled",
            GovernedClaimRefusal::AuthorityChanged => "authority_changed",
            GovernedClaimRefusal::StaleIncarnation => "stale_incarnation",
        }
    }
    fn commit_refusal_code(refusal: &GovernedCommitRefusal) -> &'static str {
        match refusal {
            GovernedCommitRefusal::ForeignSnapshot => "foreign_snapshot",
            GovernedCommitRefusal::NotObserved => "not_observed",
            GovernedCommitRefusal::AuthorityChanged => "authority_changed",
            GovernedCommitRefusal::NotEnabled => "not_enabled",
        }
    }
    fn outcome_name(outcome: &GovernedCommitOutcome) -> &'static str {
        match outcome {
            GovernedCommitOutcome::Committed { .. } => "committed",
            GovernedCommitOutcome::Refused(_) => "refused",
        }
    }

    let claim_refusals = [
        GovernedClaimRefusal::ForeignSnapshot,
        GovernedClaimRefusal::ForeignBinding,
        GovernedClaimRefusal::NotObserved,
        GovernedClaimRefusal::NotEnabled,
        GovernedClaimRefusal::AuthorityChanged,
        GovernedClaimRefusal::StaleIncarnation,
    ];
    let mut claim_codes: Vec<String> = claim_refusals
        .iter()
        .map(|refusal| {
            assert_eq!(refusal.code(), claim_refusal_code(refusal));
            refusal.code().to_owned()
        })
        .collect();
    claim_codes.sort();
    assert_eq!(
        claim_codes,
        vec![
            "authority_changed",
            "foreign_binding",
            "foreign_snapshot",
            "not_enabled",
            "not_observed",
            "stale_incarnation",
        ]
    );

    let commit_refusals = [
        GovernedCommitRefusal::ForeignSnapshot,
        GovernedCommitRefusal::NotObserved,
        GovernedCommitRefusal::AuthorityChanged,
        GovernedCommitRefusal::NotEnabled,
    ];
    let mut commit_codes: Vec<String> = commit_refusals
        .iter()
        .map(|refusal| {
            assert_eq!(refusal.code(), commit_refusal_code(refusal));
            refusal.code().to_owned()
        })
        .collect();
    commit_codes.sort();
    assert_eq!(
        commit_codes,
        vec![
            "authority_changed",
            "foreign_snapshot",
            "not_enabled",
            "not_observed",
        ]
    );

    let refused = GovernedCommitOutcome::Refused(GovernedCommitRefusal::NotEnabled);
    assert_eq!(outcome_name(&refused), "refused");
    // `Committed` needs owner results a fixture must not fabricate; the
    // exhaustive match above already pins both variant names at compile time.
}
