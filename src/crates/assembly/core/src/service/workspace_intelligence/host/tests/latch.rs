//! The binding latch (R5): once a scope is latched, only an explicit new authority at
//! a new generation carrying the matching binding recovers it.
//!
//! A reverted live projection, a same-generation hand patch, an eligibility blip and
//! a generation advance with the wrong binding all stay blocked, while a control write
//! that arrives with no catalog event is still observed.
use super::*;

// R5: the latch must not be defeated by the live facts reverting. A detected
// binding change is latched at the generation it was detected under, so the
// scope stays refused even once the persisted projection is restored and the
// live catalog matches the stored binding again.
#[tokio::test]
async fn a_detected_binding_change_stays_blocked_after_the_live_catalog_reverts_at_the_same_generation(
) {
    let fixture = Fixture::new().await;
    let original = local_record(&fixture, "workspace-a", "a");
    fixture.publish(vec![original.clone()]).await;
    let host_id = fixture.anchor().await;
    let scope = fixture.scope(&host_id, "workspace-a");
    let binding = fixture.binding(&host_id, "workspace-a").await;
    fixture
        .seed_control(&scope, true, Some(Fixture::bound_policy(&binding)))
        .await;
    let generation = fixture.control_generation(&scope).await;
    let control = fixture.control_bytes();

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

    // 1. A real owner write changes the persisted worktree projection.
    fixture
        .publish(vec![main_record(&fixture, "workspace-a", "a")])
        .await;
    host.evaluate_for_tests().await;
    let changed = host.status().await;
    assert_eq!(
        changed.reason(),
        Some(WorkspaceIntelligenceHostReason::BindingChanged),
        "the projection change is detected: {changed:?}"
    );
    assert_eq!(changed.counts().active(), 0, "no tenure over a changed binding");
    assert_eq!(
        changed.scope_state("workspace-a"),
        Some(WorkspaceIntelligenceHostScopeState::Blocked(
            WorkspaceIntelligenceHostReason::BindingChanged
        )),
        "the row keeps the reason it was refused for"
    );
    assert_eq!(
        changed
            .scopes()
            .iter()
            .find(|report| report.workspace_id() == "workspace-a")
            .and_then(|report| report.block()),
        Some(WorkspaceIntelligenceHostBlock::AwaitingNewAuthority),
        "the row is latched, not merely blocked for this pass"
    );
    let latched_leases = fixture.lock_files();

    // 2. The same owner path restores the original projection. The control
    //    generation is untouched, so no new authority was written.
    fixture.publish(vec![original]).await;
    let restored = catalog_readonly::read_persisted_catalog(&fixture.paths)
        .await
        .unwrap();
    assert_eq!(
        restored
            .workspace("workspace-a")
            .expect("still eligible")
            .worktree_is_main(),
        None,
        "the owner write really restored the persisted projection"
    );
    assert_eq!(
        fixture.control_generation(&scope).await,
        generation,
        "the revert did not advance the generation"
    );

    for pass in 0..3 {
        host.evaluate_for_tests().await;
        let status = host.status().await;
        assert_eq!(
            status.reason(),
            Some(WorkspaceIntelligenceHostReason::BindingChanged),
            "pass {pass}: the latch survives the revert: {status:?}"
        );
        assert_eq!(
            status.counts().active(),
            0,
            "pass {pass}: a reverted catalog never re-opens a latched scope"
        );
        assert_eq!(
            status.scope_state("workspace-a"),
            Some(WorkspaceIntelligenceHostScopeState::Blocked(
                WorkspaceIntelligenceHostReason::BindingChanged
            )),
            "pass {pass}: the row stays blocked"
        );
    }
    assert_eq!(
        fixture.lock_files(),
        latched_leases,
        "no new lease is taken while latched"
    );
    assert_eq!(
        fixture.control_bytes(),
        control,
        "the persisted ON record is never rewritten"
    );
}

// R5: the latched scope recovers only through an explicit new authority whose
// stored binding matches the live facts.
#[tokio::test]
async fn an_explicit_new_binding_at_a_new_generation_recovers_the_scope() {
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

    // The owner as an explicit new authority is the writer that mints the
    // binding, so this is the exact shape a recovered scope must have.
    fixture
        .publish(vec![main_record(&fixture, "workspace-a", "a")])
        .await;
    host.evaluate_for_tests().await;
    let latched = host.status().await;
    assert_eq!(
        latched.reason(),
        Some(WorkspaceIntelligenceHostReason::BindingChanged),
        "the change is latched: {latched:?}"
    );
    let latched_generation = fixture.control_generation(&scope).await;

    // A revert of the live facts at the same generation leaves the scope
    // blocked: without that, this test would pass on a host with no latch at
    // all, because the mismatching catalog alone explains the block.
    fixture
        .publish(vec![local_record(&fixture, "workspace-a", "a")])
        .await;
    host.evaluate_for_tests().await;
    assert_eq!(
        host.status().await.reason(),
        Some(WorkspaceIntelligenceHostReason::BindingChanged),
        "the reverted live facts do not clear the latch"
    );
    assert_eq!(host.status().await.counts().active(), 0);

    // A generation advance that still does not match must NOT clear the latch.
    // The payload really differs from the stored one, so this write advances the
    // generation; only the binding it carries is wrong, and generation equality
    // is not what recovers a scope.
    let mut stale = Fixture::bound_policy(&binding);
    stale["execution_binding"]["worktree_is_main"] = json!(true);
    stale["domains"]["memory"]["enabled"] = json!(false);
    fixture
        .control()
        .update(
            &scope,
            ControlGenerationExpectation::Exactly(latched_generation),
            WorkspaceIntelligenceControlPatch {
                policy: ControlFieldUpdate::Set(stale),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(
        fixture.control_generation(&scope).await > latched_generation,
        "the stale write still advanced the generation"
    );
    host.evaluate_for_tests().await;
    assert_eq!(
        host.status().await.reason(),
        Some(WorkspaceIntelligenceHostReason::BindingChanged),
        "a newer generation alone does not recover a still-mismatching binding"
    );
    assert_eq!(host.status().await.counts().active(), 0);

    // The real explicit new authority: a generation advance carrying the
    // binding that matches the live facts.
    let current = fixture.binding(&host_id, "workspace-a").await;
    let advanced = fixture.control_generation(&scope).await;
    fixture
        .control()
        .update(
            &scope,
            ControlGenerationExpectation::Exactly(advanced),
            WorkspaceIntelligenceControlPatch {
                policy: ControlFieldUpdate::Set(Fixture::bound_policy(&current)),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(
        fixture.control_generation(&scope).await > latched_generation,
        "the explicit write advanced the generation: latched={latched_generation} now={}",
        fixture.control_generation(&scope).await
    );

    host.evaluate_for_tests().await;
    let recovered = host.status().await;
    assert_eq!(
        recovered.state(),
        WorkspaceIntelligenceHostState::Active,
        "the new authority recovers the scope: {recovered:?}"
    );
    assert_eq!(recovered.counts().active(), 1);
    assert_eq!(
        recovered
            .scopes()
            .iter()
            .find(|report| report.workspace_id() == "workspace-a")
            .and_then(|report| report.block()),
        None,
        "a recovered row is no longer latched"
    );
    assert_eq!(
        recovered.reason(),
        None,
        "nothing is blocked once the scope recovered"
    );
}

// R5: a binding hand-patched into the SAME generation is not an authority
// write, so it never auto-adopts an unverified scope.
#[tokio::test]
async fn a_same_generation_binding_patch_never_auto_adopts_an_unverified_scope() {
    let fixture = Fixture::new().await;
    fixture.publish(vec![local_record(&fixture, "workspace-a", "a")]).await;
    let host_id = fixture.anchor().await;
    let scope = fixture.scope(&host_id, "workspace-a");
    fixture.seed_control(&scope, true, None).await;
    let generation = fixture.control_generation(&scope).await;

    let host = WorkspaceIntelligenceHost::bootstrap_with_options(
        Arc::clone(&fixture.paths),
        source(),
        WorkspaceIntelligenceHostSurface::Desktop,
        RuntimeDeployment::Embedded,
        options(sleeping()),
    )
    .await;
    let unverified = host.status().await;
    assert_eq!(
        unverified.reason(),
        Some(WorkspaceIntelligenceHostReason::Unverified),
        "an enabled record with no binding is unverified: {unverified:?}"
    );
    assert_eq!(
        unverified
            .scopes()
            .iter()
            .find(|report| report.workspace_id() == "workspace-a")
            .and_then(|report| report.block()),
        Some(WorkspaceIntelligenceHostBlock::AwaitingNewAuthority),
        "the unverified scope is latched"
    );

    // Hand-patch a matching binding into the SAME generation: no CAS write,
    // no generation advance, so it is not an authoritative statement.
    let binding = fixture.binding(&host_id, "workspace-a").await;
    fixture.patch_policy_same_generation(Fixture::bound_policy(&binding));
    assert_eq!(
        fixture.control_generation(&scope).await,
        generation,
        "the hand patch left the generation untouched"
    );

    for pass in 0..3 {
        host.evaluate_for_tests().await;
        let status = host.status().await;
        assert_eq!(
            status.reason(),
            Some(WorkspaceIntelligenceHostReason::Unverified),
            "pass {pass}: a same-generation patch never adopts the scope: {status:?}"
        );
        assert_eq!(
            status.counts().active(),
            0,
            "pass {pass}: the scope is never claimed"
        );
        assert!(fixture.token(&scope).is_none(), "pass {pass}: no incarnation");
        assert!(
            fixture.lock_files().is_empty(),
            "pass {pass}: no lease is ever taken"
        );
    }

    // The same binding at a NEW generation is the explicit authority that does
    // recover it, which proves the latch was waiting for that and nothing else.
    // The binding value is already stored, so the advance is carried by the
    // model reference: a `Set` of an identical policy is a no-op and would leave
    // the generation untouched.
    fixture
        .control()
        .update(
            &scope,
            ControlGenerationExpectation::Exactly(generation),
            WorkspaceIntelligenceControlPatch {
                model_ref: ControlFieldUpdate::Set("wi-explicit-authority".to_owned()),
                policy: ControlFieldUpdate::Set(Fixture::bound_policy(&binding)),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(fixture.control_generation(&scope).await > generation);

    host.evaluate_for_tests().await;
    let recovered = host.status().await;
    assert_eq!(
        recovered.state(),
        WorkspaceIntelligenceHostState::Active,
        "the generation advance recovers the scope: {recovered:?}"
    );
    assert_eq!(recovered.counts().active(), 1);
}

// R5: an eligibility blip is a catalog write that does not advance the control
// generation, so it is not a new authority. A latched scope that drops out of
// the eligible set and comes back must stay latched; otherwise the blip would
// be a way to reach a claim at the generation the latch was set under.
#[tokio::test]
async fn a_latched_scope_keeps_its_latch_across_an_eligibility_blip() {
    let fixture = Fixture::new().await;
    let parent = main_record(&fixture, "workspace-p", "p");
    let child = child_record(&fixture, "workspace-a", "workspace-p", "a");
    fixture
        .publish(vec![parent.clone(), child.clone()])
        .await;
    let host_id = fixture.anchor().await;
    let scope = fixture.scope(&host_id, "workspace-a");
    let binding = fixture.binding(&host_id, "workspace-a").await;
    assert_eq!(
        binding.worktree_is_main(),
        Some(false),
        "the seeded child carries its observed worktree facts"
    );
    fixture
        .seed_control(&scope, true, Some(Fixture::bound_policy(&binding)))
        .await;
    let generation = fixture.control_generation(&scope).await;

    let host = WorkspaceIntelligenceHost::bootstrap_with_options(
        Arc::clone(&fixture.paths),
        source(),
        WorkspaceIntelligenceHostSurface::Desktop,
        RuntimeDeployment::Embedded,
        options(sleeping()),
    )
    .await;
    assert_eq!(
        host.status().await.scope_state("workspace-a"),
        Some(WorkspaceIntelligenceHostScopeState::Active),
        "the seeded child is claimed"
    );

    // Latch it: a real owner write changes one observed worktree fact while the
    // record stays an eligible child.
    let mut changed = child.clone();
    changed["worktree"]["mainRepoPath"] = json!(
        fixture
            .dir
            .path()
            .join("other-main-repo")
            .to_string_lossy()
            .to_string()
    );
    fixture.publish(vec![parent.clone(), changed]).await;
    host.evaluate_for_tests().await;
    let latched = host.status().await;
    assert_eq!(
        latched.reason(),
        Some(WorkspaceIntelligenceHostReason::BindingChanged),
        "the child is latched: {latched:?}"
    );
    assert_eq!(
        latched
            .scopes()
            .iter()
            .find(|report| report.workspace_id() == "workspace-a")
            .and_then(|report| report.block()),
        Some(WorkspaceIntelligenceHostBlock::AwaitingNewAuthority)
    );
    // The incarnation the legitimate first claim committed stays as it is: a
    // block is not a rollback. It is therefore the baseline for proving that no
    // LATER claim commits a new one.
    let token_after_latch = fixture.token(&scope);
    assert!(
        token_after_latch.is_some(),
        "the earlier granted claim left its incarnation in place"
    );

    // The blip: the parent record disappears, so the child becomes
    // `UnresolvedWorktreeParent` and is no longer eligible. The control record is
    // untouched, so this is not a new authority.
    fixture.publish(vec![child.clone()]).await;
    host.evaluate_for_tests().await;
    assert_eq!(
        fixture.control_generation(&scope).await,
        generation,
        "the blip did not advance the generation"
    );
    let during_blip = host.status().await;
    assert_eq!(
        during_blip.reason(),
        Some(WorkspaceIntelligenceHostReason::BindingChanged),
        "the ineligible scope still reports the reason it was latched for: {during_blip:?}"
    );
    assert_eq!(
        during_blip
            .scopes()
            .iter()
            .find(|report| report.workspace_id() == "workspace-a")
            .and_then(|report| report.block()),
        Some(WorkspaceIntelligenceHostBlock::AwaitingNewAuthority),
        "the blip does not present the scope as plainly unsupported: {during_blip:?}"
    );

    // The parent returns and the live facts are reverted to exactly the stored
    // binding, still at the same generation. Without a carried latch this is the
    // pass that reaches `Present(_) => {}` and claims at the latched generation.
    fixture.publish(vec![parent, child]).await;
    let restored = catalog_readonly::read_persisted_catalog(&fixture.paths)
        .await
        .unwrap();
    assert_eq!(
        restored
            .workspace("workspace-a")
            .expect("eligible again")
            .main_repo_path(),
        binding.main_repo_path(),
        "the restored record matches the stored binding exactly"
    );

    // A lease file left by the earlier claim stays on disk; what matters is that
    // no tenure is HELD and no further lease file appears.
    assert!(
        !fixture.lease_is_held(&scope),
        "the latched scope holds no owner tenure"
    );
    let lease_files_after_latch = fixture.lock_files();

    for pass in 0..3 {
        host.evaluate_for_tests().await;
        let status = host.status().await;
        assert_eq!(
            status.scope_state("workspace-a"),
            Some(WorkspaceIntelligenceHostScopeState::Blocked(
                WorkspaceIntelligenceHostReason::BindingChanged
            )),
            "pass {pass}: the carried latch still refuses the scope: {status:?}"
        );
        assert_eq!(
            status.counts().active(),
            0,
            "pass {pass}: no claim is made at the latched generation"
        );
        assert!(
            fixture.token(&scope) == token_after_latch,
            "pass {pass}: no new incarnation is committed"
        );
        assert!(
            !fixture.lease_is_held(&scope),
            "pass {pass}: no lease is taken"
        );
        assert_eq!(
            fixture.lock_files(),
            lease_files_after_latch,
            "pass {pass}: no lease file appears"
        );
    }
}


// Liveness: an unverified scope is never auto-adopted, but an explicit new
// authority written with no catalog event must still be observed.
#[tokio::test]
async fn an_unverified_scope_is_re_evaluated_after_an_explicit_binding_write() {
    let fixture = Fixture::new().await;
    fixture.publish(vec![local_record(&fixture, "workspace-a", "a")]).await;
    let host_id = fixture.anchor().await;
    let scope = fixture.scope(&host_id, "workspace-a");
    fixture.seed_control(&scope, true, None).await;

    let host = WorkspaceIntelligenceHost::bootstrap_with_options(
        Arc::clone(&fixture.paths),
        source(),
        WorkspaceIntelligenceHostSurface::Desktop,
        RuntimeDeployment::Embedded,
        options(fast()),
    )
    .await;
    let status = host.status().await;
    assert_eq!(
        status.reason(),
        Some(WorkspaceIntelligenceHostReason::Unverified)
    );
    assert_eq!(status.counts().active(), 0, "absence of a binding is not adopted");
    assert!(
        host.has_standby_worker_for_tests().await,
        "an enabled scope keeps the bounded fallback alive"
    );

    // No catalog event happens here: only the control generation advances.
    let binding = fixture.binding(&host_id, "workspace-a").await;
    fixture
        .control()
        .update(
            &scope,
            ControlGenerationExpectation::Exactly(1),
            WorkspaceIntelligenceControlPatch {
                policy: ControlFieldUpdate::Set(Fixture::bound_policy(&binding)),
                ..Default::default()
            },
        )
        .await
        .unwrap();

    let deadline = tokio::time::Instant::now() + DEADLINE;
    loop {
        if host.status().await.counts().active() == 1 {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the fallback must re-read the control generation"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(fixture.token(&scope).is_some(), "the explicit binding is claimed");
}
