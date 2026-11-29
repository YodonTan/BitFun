//! The commit-versus-publish window: a claim that committed under an authority which
//! changed before the publish is dropped instead of handed off.
//!
//! A control close, a policy advance, a model change and a drain that starts before
//! the book write each park a real pass in that window. The claim is never
//! republished, its row is demoted with a block phase that matches its state, and the
//! owner's own record, incarnation and database stay exactly as they were.
use super::*;

/// One parked pass in the exact window where its owner claim has committed and
/// nothing has been published yet.
///
/// Shared by the control-authority tests below, which all need that window to
/// change the persisted authority between the commit and the publish.
struct ClaimWindow {
    host: WorkspaceIntelligenceHost,
    evaluation: Option<tokio::task::JoinHandle<()>>,
    pause: HostPause,
    scope: String,
}

impl ClaimWindow {
    /// Bootstraps over `fixture` and parks its first pass after the owner claim.
    async fn open(fixture: &Fixture) -> Self {
        fixture.publish(vec![local_record(fixture, "workspace-a", "a")]).await;
        let host_id = fixture.anchor().await;
        let scope = fixture.scope(&host_id, "workspace-a");
        let binding = fixture.binding(&host_id, "workspace-a").await;
        fixture
            .seed_control(&scope, true, Some(Fixture::bound_policy(&binding)))
            .await;

        let (pause, mut entered) = HostPause::new();
        let _registration = super::super::pauses::register(
            fixture.paths.user_root_dir(),
            super::super::pauses::PausePoint::AfterClaim,
            pause.clone(),
        );
        let _deferred = super::super::pauses::defer_first_pass(fixture.paths.user_root_dir());
        let host = WorkspaceIntelligenceHost::bootstrap_with_options(
            Arc::clone(&fixture.paths),
            source(),
            WorkspaceIntelligenceHostSurface::Desktop,
            RuntimeDeployment::Embedded,
            options(sleeping()),
        )
        .await;
        let evaluation = tokio::spawn({
            let host = host.clone();
            async move { host.evaluate_for_tests().await }
        });
        tokio::time::timeout(DEADLINE, entered.recv())
            .await
            .expect("the pass must reach the post-claim pause")
            .expect("the pause channel stays open");
        Self {
            host,
            evaluation: Some(evaluation),
            pause,
            scope,
        }
    }

    /// Releases the parked pass and waits for it to finish.
    async fn finish(&mut self) {
        self.pause.release();
        let evaluation = self.evaluation.take().expect("one parked pass");
        tokio::time::timeout(DEADLINE, evaluation)
            .await
            .expect("the parked pass finishes once released")
            .unwrap();
    }
}

// A control close after the owner claim committed must not be published: the
// authority the claim was made under is no longer in force.
#[tokio::test]
async fn control_close_after_the_claim_commit_is_never_published() {
    let fixture = Fixture::new().await;
    let mut window = ClaimWindow::open(&fixture).await;
    let scope = window.scope.clone();
    // The claim really is committed and unpublished at this point.
    assert!(fixture.token(&scope).is_some(), "the claim committed before the pause");
    assert!(fixture.lease_is_held(&scope), "the committed claim holds its lease");
    let partitions_at_pause = fixture.sqlite_bytes();
    assert!(!partitions_at_pause.is_empty(), "the claim opened a cognition partition");
    let generation = fixture.control_generation(&scope).await;

    // The real persisted close, through the store's own compare-and-swap.
    fixture
        .control()
        .update(
            &scope,
            ControlGenerationExpectation::Exactly(generation),
            WorkspaceIntelligenceControlPatch {
                enabled: ControlFieldUpdate::Set(false),
                ..Default::default()
            },
        )
        .await
        .expect("the close is applied");

    window.finish().await;

    let status = window.host.status().await;
    assert_eq!(
        status.counts().active(),
        0,
        "a claim committed under an authority that has since closed is never published: {status:?}"
    );
    assert!(
        !matches!(
            status.scope_state("workspace-a"),
            Some(WorkspaceIntelligenceHostScopeState::Active)
                | Some(WorkspaceIntelligenceHostScopeState::Standby)
        ),
        "the refused scope is neither owned nor pending: {status:?}"
    );
    assert!(
        !fixture.lease_is_held(&scope),
        "the dropped claim released its lease, so no tenure survives the refusal"
    );
    assert_eq!(window.host.in_flight_for_tests().await, 0);
    // The host neither rewrote nor deleted the record the owner closed, and it
    // did not touch the owner's own database.
    let record = fixture.control().read(&scope).await.unwrap().unwrap();
    assert_eq!(record.enabled, Some(false), "the host did not reopen the record");
    assert_eq!(record.control_generation, generation + 1, "the close is the only write");
    assert_eq!(
        fixture.sqlite_bytes(),
        partitions_at_pause,
        "the refused publish wrote nothing into the cognition partition"
    );
}

// A policy advance after the owner claim committed must not be published: the
// record stays ON, but the claim was made under the previous policy.
#[tokio::test]
async fn policy_generation_advance_after_the_claim_commit_is_never_published() {
    let fixture = Fixture::new().await;
    let mut window = ClaimWindow::open(&fixture).await;
    let scope = window.scope.clone();
    assert!(fixture.token(&scope).is_some(), "the claim committed before the pause");
    assert!(fixture.lease_is_held(&scope), "the committed claim holds its lease");
    let partitions_at_pause = fixture.sqlite_bytes();
    let generation = fixture.control_generation(&scope).await;
    let stored = fixture
        .control()
        .read(&scope)
        .await
        .unwrap()
        .expect("the scope has a control record");
    let mut advanced_policy = stored.policy.clone().expect("the seeded policy is stored");
    advanced_policy["policy_generation_advance"] = json!(1);

    // A real policy advance: the record stays enabled and carries the new value.
    fixture
        .control()
        .update(
            &scope,
            ControlGenerationExpectation::Exactly(generation),
            WorkspaceIntelligenceControlPatch {
                policy: ControlFieldUpdate::Set(advanced_policy.clone()),
                ..Default::default()
            },
        )
        .await
        .expect("the policy advance is applied");

    window.finish().await;

    let status = window.host.status().await;
    assert_eq!(
        status.counts().active(),
        0,
        "a claim is never published under a policy it was not made under: {status:?}"
    );
    assert!(
        !matches!(
            status.scope_state("workspace-a"),
            Some(WorkspaceIntelligenceHostScopeState::Active)
                | Some(WorkspaceIntelligenceHostScopeState::Standby)
        ),
        "the refused scope is neither owned nor pending: {status:?}"
    );
    assert!(
        !fixture.lease_is_held(&scope),
        "the dropped claim released its lease, so no tenure survives the refusal"
    );
    assert_eq!(window.host.in_flight_for_tests().await, 0);
    // The new authority stays exactly as the owner wrote it.
    let record = fixture.control().read(&scope).await.unwrap().unwrap();
    assert_eq!(record.enabled, Some(true), "the record is still on");
    assert_eq!(
        record.policy,
        Some(advanced_policy),
        "the host did not rewrite the advanced policy back"
    );
    assert_eq!(record.control_generation, generation + 1);
    assert_eq!(
        fixture.sqlite_bytes(),
        partitions_at_pause,
        "the refused publish wrote nothing into the cognition partition"
    );
}

// A model change alone leaves the raw policy identical, so only the control
// generation can reveal that the claim was made under an older authority.
#[tokio::test]
async fn model_change_after_the_claim_commit_is_never_published() {
    let fixture = Fixture::new().await;
    let mut window = ClaimWindow::open(&fixture).await;
    let scope = window.scope.clone();
    assert!(fixture.token(&scope).is_some(), "the claim committed before the pause");
    let partitions_at_pause = fixture.sqlite_bytes();
    let generation = fixture.control_generation(&scope).await;
    let policy_before = fixture
        .control()
        .read(&scope)
        .await
        .unwrap()
        .expect("the scope has a control record")
        .policy;

    fixture
        .control()
        .update(
            &scope,
            ControlGenerationExpectation::Exactly(generation),
            WorkspaceIntelligenceControlPatch {
                model_ref: ControlFieldUpdate::Set("model-after-claim".to_owned()),
                ..Default::default()
            },
        )
        .await
        .expect("the model change is applied");

    window.finish().await;

    let status = window.host.status().await;
    assert_eq!(
        status.counts().active(),
        0,
        "a generation advance with an unchanged policy is still an authority change: {status:?}"
    );
    assert!(
        !fixture.lease_is_held(&scope),
        "the dropped claim released its lease"
    );
    let record = fixture.control().read(&scope).await.unwrap().unwrap();
    assert_eq!(record.policy, policy_before, "the policy is untouched by a model change");
    assert_eq!(record.model_ref.as_deref(), Some("model-after-claim"));
    assert_eq!(
        fixture.sqlite_bytes(),
        partitions_at_pause,
        "the refused publish wrote nothing into the cognition partition"
    );
}

// C6+C8: a pass that verified its claims before the drain started must not
// publish tenure after it. The decision is taken inside the book lock, so the
// pass can never store a non-empty tenure set that `settle()` may no longer fix.
#[tokio::test]
async fn a_pass_that_raced_the_drain_start_never_publishes_tenure() {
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
        super::super::pauses::PausePoint::BeforeBook,
        pause.clone(),
    );
    // The fixture drives the first pass itself: the handle has to exist while
    // that pass is parked in its publish window, and the bootstrap pass only
    // returns the handle once it finished.
    let _deferred = super::super::pauses::defer_first_pass(fixture.paths.user_root_dir());
    let host = WorkspaceIntelligenceHost::bootstrap_with_options(
        Arc::clone(&fixture.paths),
        source(),
        WorkspaceIntelligenceHostSurface::Desktop,
        RuntimeDeployment::Embedded,
        // A short drain budget, so the parked pass is reported as a real
        // timeout instead of the fixture waiting the production 12 s.
        options(HostTiming::new(
            Duration::from_millis(5),
            Duration::from_millis(20),
            Duration::from_millis(400),
        )),
    )
    .await;

    let evaluation = tokio::spawn({
        let host = host.clone();
        async move { host.evaluate_for_tests().await }
    });
    tokio::time::timeout(DEADLINE, entered.recv())
        .await
        .expect("the pass must reach the pre-book pause")
        .expect("the pause channel stays open");
    // The pass is parked with a committed claim and an unwritten book, which is
    // exactly the window a drain can race.
    let token = fixture
        .token(&scope)
        .expect("the owner claim committed before the pause");
    let partitions_before = fixture.sqlite_files();

    let shutdown = host.shutdown().await;
    assert_eq!(
        shutdown.drain(),
        WorkspaceIntelligenceHostDrain::DrainTimedOut { outstanding: 1 },
        "the parked pass is the outstanding owner work"
    );
    // No status assertion here: this fixture never lets a pass write the book
    // before the pause, so `active() == 0` above the release holds even with the
    // teardown logic removed. The load-bearing assertions are the post-release
    // ones below, where the pass has actually run its book write.

    pause.release();
    tokio::time::timeout(DEADLINE, evaluation)
        .await
        .expect("the parked pass finishes once released")
        .unwrap();

    let after = host.status().await;
    assert!(!host.has_standby_worker_for_tests().await,
        "the pass that released its tenure must not have spawned a wake-up task: {after:?}");
    assert_eq!(after.state(), WorkspaceIntelligenceHostState::Draining);
    assert_eq!(
        after.counts().active(),
        0,
        "the raced claim is not retained in the DrainTimedOut branch: {after:?}"
    );
    assert!(
        after
            .scopes()
            .iter()
            .all(|report| report.state()
                != WorkspaceIntelligenceHostScopeState::Active),
        "no scope row may keep claiming active: {after:?}"
    );
    assert_eq!(host.in_flight_for_tests().await, 0);
    assert_eq!(fixture.control_bytes(), control, "the ON record is byte-identical");
    assert_eq!(
        fixture.token(&scope).as_deref(),
        Some(token.as_str()),
        "the committed incarnation is never rolled back"
    );
    assert_eq!(fixture.sqlite_files(), partitions_before, "no new cognition partition");
}

// C8: a claim this pass has just published is dropped when a drain starts before
// the book write. The pass is parked at the last statement before that lock, so
// the publish decision above the lock is not the authority and any snapshot of
// the stop flag taken there is stale by construction: the in-lock read is what
// clears the tenure, demotes the row, releases the lease and leaves no wake-up
// task behind.
#[tokio::test]
async fn a_drain_starting_before_the_book_write_never_publishes_that_claim() {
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
        super::super::pauses::PausePoint::AtBookLock,
        pause.clone(),
    );
    let _deferred = super::super::pauses::defer_first_pass(fixture.paths.user_root_dir());
    let host = WorkspaceIntelligenceHost::bootstrap_with_options(
        Arc::clone(&fixture.paths),
        source(),
        WorkspaceIntelligenceHostSurface::Desktop,
        RuntimeDeployment::Embedded,
        // A short drain budget, so the parked pass is reported as a real timeout
        // instead of the fixture waiting the production 12 s.
        options(HostTiming::new(
            Duration::from_millis(5),
            Duration::from_millis(20),
            Duration::from_millis(300),
        )),
    )
    .await;

    let evaluation = tokio::spawn({
        let host = host.clone();
        async move { host.evaluate_for_tests().await }
    });
    tokio::time::timeout(DEADLINE, entered.recv())
        .await
        .expect("the pass must reach the pre-lock pause")
        .expect("the pause channel stays open");
    // Above the lock the pass has already accepted this claim: it passed the
    // catalog re-read and the control recheck, so only the in-lock read can still
    // drop it. That is exactly the case under test.
    let token = fixture
        .token(&scope)
        .expect("the owner claim committed before the pause");
    assert!(fixture.lease_is_held(&scope), "the accepted claim holds its lease");
    let partitions_before = fixture.sqlite_bytes();

    // The drain runs to its own budget while the pass is parked, so the reported
    // outcome is a timeout with real outstanding owner work, not a fabricated one.
    let shutdown = host.shutdown().await;
    assert_eq!(
        shutdown.drain(),
        WorkspaceIntelligenceHostDrain::DrainTimedOut { outstanding: 1 },
        "the parked pass is the outstanding owner work"
    );
    assert_eq!(
        shutdown.state(),
        WorkspaceIntelligenceHostState::Draining,
        "a timed-out drain stays incomplete, never stopped"
    );

    pause.release();
    tokio::time::timeout(DEADLINE, evaluation)
        .await
        .expect("the parked pass finishes once released")
        .unwrap();

    let after = host.status().await;
    assert_eq!(
        after.counts().active(),
        0,
        "the claim published just before the drain is not retained: {after:?}"
    );
    // The row exists and is demoted, which is what proves the pass reached the
    // lock holding an `active` row: a stale snapshot would have left it `Active`.
    assert_eq!(
        after.scope_state("workspace-a"),
        Some(WorkspaceIntelligenceHostScopeState::Blocked(
            WorkspaceIntelligenceHostReason::ClaimRefused
        )),
        "the parked pass demoted its own tenure instead of publishing it: {after:?}"
    );
    assert_eq!(
        after.state(),
        WorkspaceIntelligenceHostState::Draining,
        "the teardown state always wins and is never promoted to stopped here"
    );
    // A demoted row is a blocked row, so its typed block phase must agree with
    // its state: a consumer switching on `block()` would otherwise read this
    // blocked row as unblocked.
    assert_eq!(
        after
            .scopes()
            .iter()
            .find(|report| report.workspace_id() == "workspace-a")
            .and_then(|report| report.block()),
        Some(WorkspaceIntelligenceHostBlock::Transient),
        "the demoted row reports a transient block, never `None`: {after:?}"
    );
    assert!(
        !host.has_standby_worker_for_tests().await,
        "no wake-up task is created for a draining host: {after:?}"
    );
    assert_eq!(host.in_flight_for_tests().await, 0);
    // The cleared claim released its own lease. Nothing was rolled back: the
    // owner's record, incarnation and database are exactly as they were.
    assert!(
        !fixture.lease_is_held(&scope),
        "the dropped claim released its lease"
    );
    assert_eq!(fixture.control_bytes(), control, "the ON record is byte-identical");
    assert_eq!(
        fixture.token(&scope).as_deref(),
        Some(token.as_str()),
        "the committed incarnation is never rolled back"
    );
    assert_eq!(
        fixture.sqlite_bytes(),
        partitions_before,
        "the dropped publish wrote nothing into the cognition partition"
    );
}
