//! The whole preparation lifecycle of one scope: reservation, queued permit, release
//! and the drain accounting around it.
//!
//! A preparation takes one lease and one queued slot without enabling anything, and a
//! refused or abandoned one mutates nothing. Every window between the reservation and
//! the publish -- the record, the catalog, the anchor or the binding changing
//! underneath, a caller that stops waiting, a drain that times out -- ends without
//! publishing, and releasing the permit makes the same scope preparable again.
use super::super::compiled::{InitialEnableRefusal, WorkspaceIntelligenceHost};
use super::*;
use openbitfun_services_core::workspace_intelligence_host_anchor::HostAnchorState;
use InitialEnableRefusal as Refusal;
use WorkspaceIntelligenceHostReason as Reason;
use WorkspaceIntelligenceHostUnsupportedProfile as Profile;

/// The id of the workspace a caller may select from this host's own catalog.
/// It is the only input of a preparation: never a path, a scope key, a host id
/// or an anchor value.
const ID: &str = "  persisted:workspace/a  ";
/// A second workspace of the same catalog, so scope independence is visible.
const OTHER: &str = "persisted:workspace/b";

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

/// One host whose drain budget is short enough to expire on purpose.
async fn bootstrap_with_budget(
    fixture: &Fixture,
    drain_budget: Duration,
) -> WorkspaceIntelligenceHost {
    WorkspaceIntelligenceHost::bootstrap_with_options(
        Arc::clone(&fixture.paths),
        source(),
        WorkspaceIntelligenceHostSurface::Desktop,
        RuntimeDeployment::Embedded,
        options(HostTiming::new(
            Duration::from_secs(3600),
            Duration::from_secs(3600),
            drain_budget,
        )),
    )
    .await
}

fn anchor_path(fixture: &Fixture) -> PathBuf {
    fixture
        .paths
        .workspace_intelligence_dir()
        .join(HOST_ANCHOR_FILE_NAME)
}

async fn stored_host_id(fixture: &Fixture) -> Option<String> {
    let store = HostAnchorStore::new(WorkspaceIntelligenceHost::anchor_root_for_tests(
        &fixture.paths,
    ));
    match store.read_strict().await.unwrap() {
        HostAnchorState::Present(anchor) => Some(anchor.host_id().to_owned()),
        HostAnchorState::Absent => None,
    }
}

fn registry_bytes(fixture: &Fixture) -> Vec<u8> {
    std::fs::read(fixture.registry_path()).unwrap()
}

fn namespace_entries(fixture: &Fixture) -> Vec<String> {
    let mut names: Vec<String> =
        match std::fs::read_dir(fixture.paths.workspace_intelligence_dir()) {
            Ok(entries) => entries
                .map(|entry| entry.unwrap().file_name().to_string_lossy().to_string())
                .collect(),
            Err(_) => Vec::new(),
        };
    names.sort();
    names
}

/// File names under the control root, sorted.
fn control_entries(fixture: &Fixture) -> Vec<String> {
    let mut names: Vec<String> = match std::fs::read_dir(fixture.control_dir()) {
        Ok(entries) => entries
            .map(|entry| entry.unwrap().file_name().to_string_lossy().to_string())
            .collect(),
        Err(_) => Vec::new(),
    };
    names.sort();
    names
}

/// The digest the lease and control owners derive from one scope key.
fn scope_digest(scope: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(scope.as_bytes());
    format!("{:x}", hasher.finalize())
}

/// A readable OFF policy bound to this host's observed binding.
///
/// The binding fence the admission checks plus a closed memory domain, which
/// the policy reader accepts without a diagnostic. An `enabled: true` domain
/// without its autonomy block is deliberately unreadable there, so a fixture
/// that needs a usable OFF record must close the domain.
fn bound_off_policy(binding: &ExecutionBinding) -> Value {
    let mut policy = Fixture::bound_policy(binding);
    policy["domains"]["memory"]["enabled"] = json!(false);
    policy
}

/// The files a published preparation may leave: the payload-free control guard
/// lock and the scope lease, plus the control record when the scope already had
/// one. Nothing else, and never a new record.
fn assert_prepared_residue(fixture: &Fixture, scope: &str, with_record: bool) {
    let digest = scope_digest(scope);
    let mut expected = vec![format!("{digest}.json.lock")];
    if with_record {
        expected.insert(0, format!("{digest}.json"));
    }
    assert_eq!(
        control_entries(fixture),
        expected,
        "the payload-free control guard lock is the only added control-root entry"
    );
    assert_eq!(
        fixture.control_records().len(),
        usize::from(with_record),
        "a preparation never writes a control record"
    );
    assert_eq!(
        fixture.lock_files(),
        vec![fixture.lease_dir().join(format!("{digest}.lock"))],
        "exactly the scope lease, never more"
    );
    assert!(!fixture.cognition_dir().exists(), "no cognition partition");
    assert!(fixture.sqlite_files().is_empty(), "no cognition database");
}

async fn assert_started_nothing(host: &WorkspaceIntelligenceHost) {
    assert!(!host.has_standby_worker_for_tests().await, "no standby worker");
    assert_eq!(host.in_flight_for_tests().await, 0, "no work is left in flight");
    assert_eq!(host.live_initial_enable_pendings_for_tests().await, 0);
}

async fn wait_until_quiescent(host: &WorkspaceIntelligenceHost) {
    let deadline = tokio::time::Instant::now() + DEADLINE;
    while host.in_flight_for_tests().await != 0 {
        assert!(tokio::time::Instant::now() < deadline, "quiescence deadline");
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
}

/// Runs one complete preparation parked with its reservation already held,
/// edits the fixture in exactly that window, and returns the refusal.
///
/// The edit lands after the reservation decided and before the closing
/// observation, which is the window only a whole-record comparison can catch.
async fn refusal_after_edit(
    seed_record: bool,
    edit: impl FnOnce(&Fixture),
) -> (Refusal, Fixture) {
    let fixture = Fixture::new().await;
    fixture.publish(vec![local_record(&fixture, ID, "local")]).await;
    if seed_record {
        let host_id = fixture.anchor().await;
        let scope = fixture.scope(&host_id, ID);
        let binding = fixture.binding(&host_id, ID).await;
        fixture
            .seed_control(&scope, false, Some(bound_off_policy(&binding)))
            .await;
    }
    let host = bootstrap(&fixture).await;
    let (pause, mut entered) = HostPause::new();
    let _registration = super::super::pauses::register(
        fixture.paths.user_root_dir(),
        super::super::pauses::PausePoint::AfterInitialEnableReserve,
        pause.clone(),
    );
    let caller = tokio::spawn({
        let host = host.clone();
        async move { host.prepare_initial_enable(ID).await.map(|permit| drop(permit)) }
    });
    tokio::time::timeout(DEADLINE, entered.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(host.in_flight_for_tests().await, 1);
    edit(&fixture);
    let edited = fixture.tree_hash();
    pause.release();
    let Err(refusal) = caller.await.unwrap() else {
        panic!("a change after the reservation must refuse");
    };
    assert_eq!(fixture.tree_hash(), edited, "a refusal mutates nothing");
    assert_eq!(host.live_initial_enable_pendings_for_tests().await, 0);
    if let Some(host_id) = stored_host_id(&fixture).await {
        assert!(
            !fixture.lease_is_held(&fixture.scope(&host_id, ID)),
            "a refused preparation releases the lease"
        );
    }
    assert!(host.status().await.counts().active() == 0, "never active");
    assert!(!host.has_standby_worker_for_tests().await, "no worker");
    assert!(!fixture.cognition_dir().exists(), "no cognition partition");
    assert!(fixture.sqlite_files().is_empty(), "no cognition database");
    (refusal, fixture)
}

#[tokio::test]
async fn a_prepared_scope_holds_one_reservation_without_enabling_anything() {
    let fixture = Fixture::new().await;
    fixture.publish(vec![local_record(&fixture, ID, "local")]).await;
    let host = bootstrap(&fixture).await;
    let registry = registry_bytes(&fixture);
    assert!(namespace_entries(&fixture).is_empty(), "bootstrap writes nothing");
    assert!(!host.status().await.anchor_present());

    let permit = host.prepare_initial_enable(ID).await.unwrap();
    assert!(permit.is_live_for_tests());
    assert_eq!(host.live_initial_enable_pendings_for_tests().await, 1);

    let status = host.status().await;
    assert!(status.anchor_present(), "the anchor is adopted in memory");
    assert_eq!(status.state(), WorkspaceIntelligenceHostState::Inactive);
    assert_eq!(
        status.reason(),
        Some(Reason::NoEnabledScope),
        "a preparation is not an execution and enables nothing"
    );
    assert_eq!(status.counts().active(), 0);
    assert_eq!(status.counts().standby(), 0);
    assert!(status.scopes().is_empty());
    assert!(status.host_marker().is_some());

    let host_id = stored_host_id(&fixture).await.unwrap();
    let scope = fixture.scope(&host_id, ID);
    assert!(fixture.lease_is_held(&scope), "the reservation holds the lease");
    assert_prepared_residue(&fixture, &scope, false);
    assert_eq!(registry_bytes(&fixture), registry, "the catalog is never written");
    assert_eq!(host.in_flight_for_tests().await, 0);

    let mut expected = vec![
        HOST_ANCHOR_FILE_NAME.to_owned(),
        format!("{HOST_ANCHOR_FILE_NAME}.lock"),
        fixture
            .control_dir()
            .file_name()
            .unwrap()
            .to_string_lossy()
            .to_string(),
        fixture
            .lease_dir()
            .file_name()
            .unwrap()
            .to_string_lossy()
            .to_string(),
    ];
    expected.sort();
    assert_eq!(namespace_entries(&fixture), expected);

    // Repeated preparation of the same scope is one live preparation: the held
    // lease answers with a typed busy refusal instead of a second queue entry.
    assert_eq!(
        host.prepare_initial_enable(ID).await.err(),
        Some(Refusal::ReserveBusy)
    );
    assert_eq!(host.live_initial_enable_pendings_for_tests().await, 1);
    assert!(!host.has_standby_worker_for_tests().await, "a busy refusal queues nothing");

    // Releasing the permit releases the lease and the queued entry, and the same
    // host epoch can prepare the same target again with a stable identity.
    let anchor = fixture.anchor_bytes();
    drop(permit);
    assert!(!fixture.lease_is_held(&scope));
    assert_eq!(host.live_initial_enable_pendings_for_tests().await, 0);
    let again = host.prepare_initial_enable(ID).await.unwrap();
    assert_eq!(stored_host_id(&fixture).await.unwrap(), host_id);
    assert_eq!(fixture.anchor_bytes(), anchor, "the anchor is never rewritten");
    assert!(fixture.lease_is_held(&scope));
    drop(again);
    assert!(!fixture.lease_is_held(&scope));

    let shutdown = host.shutdown().await;
    assert_eq!(shutdown.drain(), WorkspaceIntelligenceHostDrain::Drained);
    assert_eq!(shutdown.state(), WorkspaceIntelligenceHostState::Stopped);
    assert_started_nothing(&host).await;
}

#[tokio::test]
async fn a_disabled_and_a_legacy_record_without_the_switch_both_prepare() {
    // (a) A supported OFF record at generation 1 with the observed binding.
    let fixture = Fixture::new().await;
    fixture.publish(vec![local_record(&fixture, ID, "local")]).await;
    let host_id = fixture.anchor().await;
    let scope = fixture.scope(&host_id, ID);
    let binding = fixture.binding(&host_id, ID).await;
    fixture
        .seed_control(&scope, false, Some(bound_off_policy(&binding)))
        .await;
    let records = fixture.control_records();
    let host = bootstrap(&fixture).await;
    let permit = host.prepare_initial_enable(ID).await.unwrap();
    assert!(permit.is_live_for_tests());
    assert_eq!(fixture.control_records(), records, "the record is never rewritten");
    assert!(fixture.lease_is_held(&scope));
    assert_prepared_residue(&fixture, &scope, true);
    assert!(!host.has_standby_worker_for_tests().await);
    drop(permit);
    assert!(!fixture.lease_is_held(&scope));
    assert_eq!(host.status().await.counts().active(), 0);

    // (b) A legacy record without schema version, generation or switch still
    // reads as OFF and is prepared without a rewrite.
    let fixture = Fixture::new().await;
    fixture.publish(vec![local_record(&fixture, ID, "local")]).await;
    let host_id = fixture.anchor().await;
    let scope = fixture.scope(&host_id, ID);
    let binding = fixture.binding(&host_id, ID).await;
    fixture
        .seed_control(&scope, false, Some(bound_off_policy(&binding)))
        .await;
    let legacy = fixture.overwrite_control_record(br#"{"policy":{"future":[1,2]}}"#);
    let host = bootstrap(&fixture).await;
    let permit = host.prepare_initial_enable(ID).await.unwrap();
    assert!(permit.is_live_for_tests());
    assert_eq!(
        fixture.control_records(),
        vec![(fixture.control_records()[0].0.clone(), legacy)],
        "the legacy record is preserved byte for byte"
    );
    assert!(fixture.lease_is_held(&scope));
    drop(permit);
    assert!(!fixture.lease_is_held(&scope));
    assert!(!host.has_standby_worker_for_tests().await);
}

#[tokio::test]
async fn an_enabled_scope_refuses_and_is_never_taken_over() {
    // (a) An enabled record with the observed binding: refused before any
    // reservation, so no lease is taken at all. The fixture defers the
    // bootstrap pass on purpose, so the only thing that could take a lease is
    // the preparation itself.
    let fixture = Fixture::new().await;
    fixture.publish(vec![local_record(&fixture, ID, "local")]).await;
    let host_id = fixture.anchor().await;
    let scope = fixture.scope(&host_id, ID);
    let binding = fixture.binding(&host_id, ID).await;
    fixture
        .seed_control(&scope, true, Some(Fixture::bound_policy(&binding)))
        .await;
    let records = fixture.control_records();
    let entries = control_entries(&fixture);
    let _deferral = super::super::pauses::defer_first_pass(fixture.paths.user_root_dir());
    let host = bootstrap(&fixture).await;
    assert_eq!(
        host.prepare_initial_enable(ID).await.err(),
        Some(Refusal::AlreadyEnabled)
    );
    assert_eq!(fixture.control_records(), records, "the ON record is untouched");
    assert_eq!(control_entries(&fixture), entries, "no control-root entry is added");
    assert!(fixture.lock_files().is_empty(), "no lease is taken");
    assert_eq!(host.status().await.counts().active(), 0, "nothing is activated");
    assert_started_nothing(&host).await;

    // (b) A legacy enabled record without any binding is not taken over either.
    let fixture = Fixture::new().await;
    fixture.publish(vec![local_record(&fixture, ID, "local")]).await;
    let host_id = fixture.anchor().await;
    let scope = fixture.scope(&host_id, ID);
    let binding = fixture.binding(&host_id, ID).await;
    fixture
        .seed_control(&scope, false, Some(bound_off_policy(&binding)))
        .await;
    let legacy = fixture.overwrite_control_record(br#"{"enabled":true}"#);
    let _deferral = super::super::pauses::defer_first_pass(fixture.paths.user_root_dir());
    let host = bootstrap(&fixture).await;
    assert_eq!(
        host.prepare_initial_enable(ID).await.err(),
        Some(Refusal::AlreadyEnabled)
    );
    assert_eq!(fixture.control_records()[0].1, legacy);
    assert!(fixture.lock_files().is_empty());
    assert_started_nothing(&host).await;
}

#[tokio::test]
async fn a_reservation_that_reached_the_control_root_first_refuses_the_mint() {
    // The forbidden order: a reservation touches the namespace's control root
    // before the anchor exists. The guarded mint refuses it and creates nothing.
    let fixture = Fixture::new().await;
    fixture.publish(vec![local_record(&fixture, ID, "local")]).await;
    let host = bootstrap(&fixture).await;
    let (pause, mut entered) = HostPause::new();
    let _registration = super::super::pauses::register(
        fixture.paths.user_root_dir(),
        super::super::pauses::PausePoint::BeforeGuardedMint,
        pause.clone(),
    );
    let registry = registry_bytes(&fixture);
    let caller = tokio::spawn({
        let host = host.clone();
        async move { host.prepare_initial_enable(ID).await.map(|permit| drop(permit)) }
    });
    tokio::time::timeout(DEADLINE, entered.recv())
        .await
        .unwrap()
        .unwrap();
    std::fs::create_dir_all(fixture.control_dir()).unwrap();
    let foreign = fixture.control_dir().join("foreign.json.lock");
    std::fs::write(&foreign, b"occupied").unwrap();
    let occupied = fixture.tree_hash();

    pause.release();
    assert_eq!(caller.await.unwrap().err(), Some(Refusal::AnchorNamespaceBusy));
    assert_eq!(fixture.tree_hash(), occupied, "nothing is created and nothing is repaired");
    assert!(!anchor_path(&fixture).exists(), "no late mint");
    assert_eq!(stored_host_id(&fixture).await, None);
    assert_eq!(std::fs::read(&foreign).unwrap(), b"occupied");
    assert!(fixture.lock_files().is_empty(), "no lease is taken");
    assert_eq!(registry_bytes(&fixture), registry);
    assert!(!host.status().await.anchor_present());
    assert_started_nothing(&host).await;
}

#[tokio::test]
async fn a_held_permit_neither_delays_the_drain_nor_stays_valid() {
    let fixture = Fixture::new().await;
    fixture.publish(vec![local_record(&fixture, ID, "local")]).await;
    let host = bootstrap(&fixture).await;
    let permit = host.prepare_initial_enable(ID).await.unwrap();
    let host_id = stored_host_id(&fixture).await.unwrap();
    let scope = fixture.scope(&host_id, ID);
    let anchor = fixture.anchor_bytes();

    // The permit is a queued tenure, not in-flight work: the drain completes
    // while it is still held, and that is what invalidates it.
    let shutdown = host.shutdown().await;
    assert_eq!(shutdown.drain(), WorkspaceIntelligenceHostDrain::Drained);
    assert_eq!(shutdown.state(), WorkspaceIntelligenceHostState::Stopped);
    assert!(!permit.is_live_for_tests(), "a stopped host invalidates the permit");
    assert_eq!(host.live_initial_enable_pendings_for_tests().await, 0);
    assert!(!fixture.lease_is_held(&scope), "the lease is released");
    assert_eq!(fixture.anchor_bytes(), anchor, "no repair and no rewrite");

    drop(permit);
    let before = fixture.tree_hash();
    assert_eq!(
        host.prepare_initial_enable(ID).await.err(),
        Some(Refusal::Stopping)
    );
    assert_eq!(fixture.tree_hash(), before, "a stopped host writes nothing");
    assert_started_nothing(&host).await;
}

#[tokio::test]
async fn dropping_the_permit_or_the_host_releases_the_reservation() {
    // (a) The permit releases the queued tenure synchronously.
    let fixture = Fixture::new().await;
    fixture.publish(vec![local_record(&fixture, ID, "local")]).await;
    let host = bootstrap(&fixture).await;
    let permit = host.prepare_initial_enable(ID).await.unwrap();
    let scope = fixture.scope(&stored_host_id(&fixture).await.unwrap(), ID);
    assert!(fixture.lease_is_held(&scope));
    drop(permit);
    assert!(!fixture.lease_is_held(&scope), "dropping the permit releases the lease");
    assert_eq!(host.live_initial_enable_pendings_for_tests().await, 0);
    assert!(host.status().await.anchor_present(), "the host stays usable");
    assert_eq!(host.shutdown().await.drain(), WorkspaceIntelligenceHostDrain::Drained);

    // (b) The permit holds only a weak reference, so dropping the host releases
    // the lease even while the permit itself is still alive.
    let fixture = Fixture::new().await;
    fixture.publish(vec![local_record(&fixture, ID, "local")]).await;
    let host = bootstrap(&fixture).await;
    let permit = host.prepare_initial_enable(ID).await.unwrap();
    let scope = fixture.scope(&stored_host_id(&fixture).await.unwrap(), ID);
    assert!(fixture.lease_is_held(&scope));
    drop(host);
    assert!(
        !fixture.lease_is_held(&scope),
        "a permit cannot keep the host or its lease alive"
    );
    assert!(!permit.is_live_for_tests(), "the permit is dead with its host");
    drop(permit);
}

#[tokio::test]
async fn a_caller_that_stops_waiting_releases_instead_of_publishing() {
    let fixture = Fixture::new().await;
    fixture.publish(vec![local_record(&fixture, ID, "local")]).await;
    let host = bootstrap(&fixture).await;
    let (pause, mut entered) = HostPause::new();
    let _registration = super::super::pauses::register(
        fixture.paths.user_root_dir(),
        super::super::pauses::PausePoint::AfterInitialEnableReserve,
        pause.clone(),
    );
    let caller = tokio::spawn({
        let host = host.clone();
        async move { host.prepare_initial_enable(ID).await.map(|permit| drop(permit)) }
    });
    tokio::time::timeout(DEADLINE, entered.recv())
        .await
        .unwrap()
        .unwrap();
    let host_id = stored_host_id(&fixture).await.unwrap();
    let scope = fixture.scope(&host_id, ID);
    assert!(fixture.lease_is_held(&scope), "the reservation is really held");
    assert_eq!(host.in_flight_for_tests().await, 1);
    assert_eq!(host.live_initial_enable_pendings_for_tests().await, 0);

    caller.abort();
    assert!(caller.await.unwrap_err().is_cancelled());
    pause.release();
    wait_until_quiescent(&host).await;
    assert!(
        !fixture.lease_is_held(&scope),
        "the owned task releases the reservation instead of publishing it"
    );
    assert_eq!(host.live_initial_enable_pendings_for_tests().await, 0);
    assert!(fixture.control_records().is_empty(), "no control record appears");
    assert!(!host.has_standby_worker_for_tests().await);
    assert!(!fixture.cognition_dir().exists());
    assert_eq!(host.status().await.counts().active(), 0);
}

#[tokio::test]
async fn a_drain_that_times_out_stays_draining_and_never_publishes_after_stop() {
    let fixture = Fixture::new().await;
    fixture.publish(vec![local_record(&fixture, ID, "local")]).await;
    let host = bootstrap_with_budget(&fixture, Duration::from_millis(200)).await;
    let (pause, mut entered) = HostPause::new();
    let _registration = super::super::pauses::register(
        fixture.paths.user_root_dir(),
        super::super::pauses::PausePoint::AfterInitialEnableReserve,
        pause.clone(),
    );
    let caller = tokio::spawn({
        let host = host.clone();
        async move { host.prepare_initial_enable(ID).await.map(|permit| drop(permit)) }
    });
    tokio::time::timeout(DEADLINE, entered.recv())
        .await
        .unwrap()
        .unwrap();
    let host_id = stored_host_id(&fixture).await.unwrap();
    let scope = fixture.scope(&host_id, ID);
    assert!(fixture.lease_is_held(&scope));

    let shutdown = host.shutdown().await;
    assert_eq!(
        shutdown.drain(),
        WorkspaceIntelligenceHostDrain::DrainTimedOut { outstanding: 1 },
        "the parked preparation is real outstanding work"
    );
    assert_eq!(shutdown.state(), WorkspaceIntelligenceHostState::Draining);
    assert_eq!(host.live_initial_enable_pendings_for_tests().await, 0);
    assert!(!caller.is_finished(), "nothing is published while the drain waits");

    pause.release();
    assert_eq!(caller.await.unwrap().err(), Some(Refusal::Stopping));
    wait_until_quiescent(&host).await;
    assert!(!fixture.lease_is_held(&scope), "the lease is released, never published");
    assert_eq!(host.live_initial_enable_pendings_for_tests().await, 0);
    assert_eq!(
        host.status().await.state(),
        WorkspaceIntelligenceHostState::Draining,
        "a timed-out drain is never promoted to stopped"
    );
    assert!(fixture.control_records().is_empty(), "no ON write on any path");
    assert!(!host.has_standby_worker_for_tests().await);
}

#[tokio::test]
async fn a_stop_before_the_first_read_leaves_the_tree_untouched() {
    let fixture = Fixture::new().await;
    fixture.publish(vec![local_record(&fixture, ID, "local")]).await;
    let (drain_pause, mut drain_entered) = HostPause::new();
    let _drain_registration = super::super::pauses::register(
        fixture.paths.user_root_dir(),
        super::super::pauses::PausePoint::DrainWait,
        drain_pause.clone(),
    );
    // A budget far above the runtime of this fixture: the drain must leave
    // through the notification of the zero drop, not through its deadline, and
    // a slow machine must not turn that into a timeout.
    let host = bootstrap_with_budget(&fixture, Duration::from_secs(30)).await;
    let (pause, mut entered) = HostPause::new();
    let _registration = super::super::pauses::register(
        fixture.paths.user_root_dir(),
        super::super::pauses::PausePoint::PreparingAnchor,
        pause.clone(),
    );
    let caller = tokio::spawn({
        let host = host.clone();
        async move { host.prepare_initial_enable(ID).await.map(|permit| drop(permit)) }
    });
    tokio::time::timeout(DEADLINE, entered.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(host.in_flight_for_tests().await, 1);
    assert!(namespace_entries(&fixture).is_empty(), "nothing was written yet");

    // An unreadable catalog would surface as `CatalogUnreadable` if any read
    // happened; the registration gate is what must refuse instead.
    std::fs::write(fixture.registry_path(), b"invalid catalog").unwrap();
    let before = fixture.tree_hash();
    let shutdown = tokio::spawn({
        let host = host.clone();
        async move { host.shutdown().await }
    });
    tokio::time::timeout(DEADLINE, drain_entered.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(host.status().await.state(), WorkspaceIntelligenceHostState::Draining);
    assert!(!shutdown.is_finished(), "the drain observes the preparation");

    // Release the drain's own pause first: the drain is then past its test
    // window and waits on the notification of the in-flight account, which is
    // the zero-drop path under test here. Only then is the preparation
    // released, so the wake-up it owes the drain is the one that ends the wait.
    drain_pause.release();
    assert!(
        !shutdown.is_finished(),
        "the drain waits for the in-flight preparation, not for the fixture"
    );
    pause.release();
    assert_eq!(caller.await.unwrap().err(), Some(Refusal::Stopping));
    assert_eq!(host.in_flight_for_tests().await, 0, "the preparation stopped counting");
    let shutdown = shutdown.await.unwrap();
    assert_eq!(shutdown.drain(), WorkspaceIntelligenceHostDrain::Drained);
    assert_eq!(shutdown.state(), WorkspaceIntelligenceHostState::Stopped);
    assert_eq!(fixture.tree_hash(), before, "a stop before the first read writes nothing");
    assert!(namespace_entries(&fixture).is_empty());
    assert!(!fixture.control_dir().exists(), "no control root is created");
    assert!(!fixture.lease_root_exists(), "no lease root is created");
    assert_started_nothing(&host).await;
}

#[tokio::test]
async fn a_lease_release_of_the_drain_batch_is_never_reported_as_drained() {
    let fixture = Fixture::new().await;
    fixture.publish(vec![local_record(&fixture, ID, "local")]).await;
    let host = bootstrap_with_budget(&fixture, Duration::from_millis(300)).await;
    let permit = host.prepare_initial_enable(ID).await.unwrap();
    let host_id = stored_host_id(&fixture).await.unwrap();
    let scope = fixture.scope(&host_id, ID);
    assert!(fixture.lease_is_held(&scope), "the queued tenure holds the lease");
    let (release, mut entered) = HostPause::new();
    let _registration = super::super::pauses::register(
        fixture.paths.user_root_dir(),
        super::super::pauses::PausePoint::InitialEnableRelease,
        release.clone(),
    );

    // The drain takes the whole batch out of the book and only then leaves the
    // lock, so this window is exactly "the queue is empty and the OS lease is
    // not": a second drain that reads the empty map must not call it drained.
    let owner = tokio::spawn({
        let host = host.clone();
        async move { host.shutdown().await }
    });
    tokio::time::timeout(DEADLINE, entered.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(host.status().await.state(), WorkspaceIntelligenceHostState::Draining);
    assert!(fixture.lease_is_held(&scope), "the physical release is still outstanding");

    let second = host.shutdown().await;
    assert!(
        matches!(
            second.drain(),
            WorkspaceIntelligenceHostDrain::DrainTimedOut { outstanding: 1 }
        ),
        "an outstanding release is real work, not a drained host: {:?}",
        second.drain()
    );
    assert_eq!(second.state(), WorkspaceIntelligenceHostState::Draining);
    assert!(!owner.is_finished(), "the first drain still owes its release");

    release.release();
    let owner = owner.await.unwrap();
    assert_eq!(owner.drain(), WorkspaceIntelligenceHostDrain::Drained);
    assert_eq!(owner.state(), WorkspaceIntelligenceHostState::Stopped);
    assert!(!fixture.lease_is_held(&scope), "the lease is physically released");

    // Released is reacquirable: a fresh host of the same user root takes the
    // same scope again, and its own permit releases it in turn.
    let witness = bootstrap_with_budget(&fixture, Duration::from_millis(300)).await;
    let reacquired = witness.prepare_initial_enable(ID).await.unwrap();
    assert!(fixture.lease_is_held(&scope), "the released lease can be taken again");
    drop(reacquired);
    assert!(!fixture.lease_is_held(&scope));

    // A permit that outlived its queued reservation is inert: it neither holds
    // the lease nor keeps the account of the stopped host busy.
    drop(permit);
    assert_eq!(host.in_flight_for_tests().await, 0);
    assert_eq!(host.live_initial_enable_pendings_for_tests().await, 0);
    assert_eq!(host.shutdown().await.drain(), WorkspaceIntelligenceHostDrain::Drained);
}

#[tokio::test]
async fn a_release_of_a_dropped_permit_is_never_reported_as_drained() {
    let fixture = Fixture::new().await;
    fixture.publish(vec![local_record(&fixture, ID, "local")]).await;
    let host = bootstrap_with_budget(&fixture, Duration::from_millis(300)).await;
    let permit = host.prepare_initial_enable(ID).await.unwrap();
    let host_id = stored_host_id(&fixture).await.unwrap();
    let scope = fixture.scope(&host_id, ID);
    assert!(fixture.lease_is_held(&scope));
    let (release, mut entered) = HostPause::new();
    let _registration = super::super::pauses::register(
        fixture.paths.user_root_dir(),
        super::super::pauses::PausePoint::InitialEnableRelease,
        release.clone(),
    );

    // A permit drop is synchronous, so the release window it owns is parked on
    // that thread: the lease is out of its slot and not yet dropped, which is
    // the exact window a drain may not mistake for a released lease.
    let dropped = std::thread::spawn(move || drop(permit));
    tokio::time::timeout(DEADLINE, entered.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(fixture.lease_is_held(&scope), "the physical release is still outstanding");

    let drain = host.shutdown().await;
    assert!(
        matches!(
            drain.drain(),
            WorkspaceIntelligenceHostDrain::DrainTimedOut { outstanding: 1 }
        ),
        "a release in flight is not a drained host: {:?}",
        drain.drain()
    );
    assert_eq!(drain.state(), WorkspaceIntelligenceHostState::Draining);
    assert!(fixture.lease_is_held(&scope));

    release.release();
    dropped.join().unwrap();
    assert!(!fixture.lease_is_held(&scope), "the lease is physically released");
    let drain = host.shutdown().await;
    assert_eq!(drain.drain(), WorkspaceIntelligenceHostDrain::Drained);
    assert_eq!(drain.state(), WorkspaceIntelligenceHostState::Stopped);
    assert_eq!(host.in_flight_for_tests().await, 0);
    assert_eq!(host.live_initial_enable_pendings_for_tests().await, 0);
    assert_started_nothing(&host).await;
}

#[tokio::test]
async fn concurrent_and_cross_host_preparations_allow_exactly_one_per_scope() {
    // (a) Two concurrent preparations of one scope on one host. Both results are
    // held, so neither permit can release the shared lease before the other one
    // asked for it: the interleaving decides which one wins, never how many.
    let fixture = Fixture::new().await;
    fixture.publish(vec![local_record(&fixture, ID, "local")]).await;
    let host = bootstrap(&fixture).await;
    let left = host.clone();
    let right = host.clone();
    let (left, right) = tokio::join!(
        async move { left.prepare_initial_enable(ID).await },
        async move { right.prepare_initial_enable(ID).await },
    );
    assert_eq!(
        [left.is_ok(), right.is_ok()].iter().filter(|ok| **ok).count(),
        1,
        "exactly one preparation wins"
    );
    let refusal = [left.as_ref().err(), right.as_ref().err()]
        .into_iter()
        .flatten()
        .next()
        .copied();
    assert_eq!(
        refusal,
        Some(Refusal::ReserveBusy),
        "the loser is refused as busy, never queued"
    );
    let host_id = stored_host_id(&fixture).await.unwrap();
    let scope = fixture.scope(&host_id, ID);
    assert!(fixture.lease_is_held(&scope), "the winner holds the one lease");
    assert_eq!(host.live_initial_enable_pendings_for_tests().await, 1);
    assert!(!host.has_standby_worker_for_tests().await);
    drop(left);
    drop(right);
    assert!(!fixture.lease_is_held(&scope), "dropping the winner releases the lease");
    assert_eq!(host.live_initial_enable_pendings_for_tests().await, 0);

    // (b) Two hosts of the same user root, same scope: one wins, and the other
    // adopts the same anchor identity without ever becoming active.
    let fixture = Fixture::new().await;
    fixture.publish(vec![local_record(&fixture, ID, "local")]).await;
    let first = bootstrap(&fixture).await;
    let second = bootstrap(&fixture).await;
    let winning = first.prepare_initial_enable(ID).await.unwrap();
    let host_id = stored_host_id(&fixture).await.unwrap();
    let scope = fixture.scope(&host_id, ID);
    assert!(fixture.lease_is_held(&scope));
    assert_eq!(
        second.prepare_initial_enable(ID).await.err(),
        Some(Refusal::ReserveBusy)
    );
    assert_eq!(first.live_initial_enable_pendings_for_tests().await, 1);
    assert_eq!(second.live_initial_enable_pendings_for_tests().await, 0);
    assert_eq!(second.status().await.counts().active(), 0);
    assert!(!second.has_standby_worker_for_tests().await);
    assert_eq!(
        first.status().await.host_marker(),
        second.status().await.host_marker(),
        "both hosts describe one anchor identity"
    );
    drop(winning);
    assert!(!fixture.lease_is_held(&scope));

    // (c) Different scopes are independent: both may be prepared at once.
    let fixture = Fixture::new().await;
    fixture
        .publish(vec![
            local_record(&fixture, ID, "local"),
            local_record(&fixture, OTHER, "other"),
        ])
        .await;
    let host = bootstrap(&fixture).await;
    let first = host.prepare_initial_enable(ID).await.unwrap();
    let second = host.prepare_initial_enable(OTHER).await.unwrap();
    let host_id = stored_host_id(&fixture).await.unwrap();
    let one = fixture.scope(&host_id, ID);
    let two = fixture.scope(&host_id, OTHER);
    assert!(one != two);
    assert!(fixture.lease_is_held(&one) && fixture.lease_is_held(&two));
    assert_eq!(host.live_initial_enable_pendings_for_tests().await, 2);
    drop(first);
    assert!(!fixture.lease_is_held(&one), "one release does not touch the other");
    assert!(fixture.lease_is_held(&two));
    drop(second);
    assert!(!fixture.lease_is_held(&two));
    assert_eq!(host.live_initial_enable_pendings_for_tests().await, 0);
}

#[tokio::test]
async fn a_record_change_after_the_reservation_refuses_and_never_mutates() {
    // (a) A same-generation model reference edit.
    let (refusal, fixture) = refusal_after_edit(true, |fixture| {
        let mut document: Value =
            serde_json::from_slice(&fixture.control_bytes()).unwrap();
        document["model_ref"] = json!("other-model");
        std::fs::write(
            fixture.control_records()[0].0.clone(),
            serde_json::to_vec(&document).unwrap(),
        )
        .unwrap();
    })
    .await;
    assert_eq!(refusal, Refusal::ControlChanged);
    let document: Value = serde_json::from_slice(&fixture.control_bytes()).unwrap();
    assert_eq!(document["model_ref"], json!("other-model"), "the edit is not reverted");

    // (b) A same-generation edit to a field this module does not model.
    let (refusal, fixture) =
        refusal_after_edit(true, |fixture| {
            let mut document: Value =
                serde_json::from_slice(&fixture.control_bytes()).unwrap();
            document["future"] = json!({"nested": [1, null]});
            assert!(
                document["control_generation"] == json!(1),
                "the hand patch must not touch the generation"
            );
            std::fs::write(
                fixture.control_records()[0].0.clone(),
                serde_json::to_vec(&document).unwrap(),
            )
            .unwrap();
        })
        .await;
    assert_eq!(refusal, Refusal::ControlChanged);
    let document: Value = serde_json::from_slice(&fixture.control_bytes()).unwrap();
    assert!(document.get("future").is_some(), "the unknown key is preserved");

    // (c) A record that disappears after the reservation.
    let (refusal, fixture) = refusal_after_edit(true, |fixture| {
        let path = fixture.control_records()[0].0.clone();
        std::fs::remove_file(path).unwrap();
    })
    .await;
    assert_eq!(refusal, Refusal::ControlChanged);
    assert!(fixture.control_records().is_empty(), "the record is not re-created");

    // (d) A schema version this build does not implement.
    let (refusal, _fixture) = refusal_after_edit(true, |fixture| {
        fixture.overwrite_control_record(br#"{"schema_version":99,"enabled":false}"#);
    })
    .await;
    assert_eq!(refusal, Refusal::ControlSchemaUnsupported);
}

#[tokio::test]
async fn a_record_that_appears_after_the_reservation_is_refused_before_publish() {
    // The absent case of the closing comparison, stated separately because it
    // needs the live host id to seed the very record that must not be adopted.
    let fixture = Fixture::new().await;
    fixture.publish(vec![local_record(&fixture, ID, "local")]).await;
    let host = bootstrap(&fixture).await;
    let (pause, mut entered) = HostPause::new();
    let _registration = super::super::pauses::register(
        fixture.paths.user_root_dir(),
        super::super::pauses::PausePoint::AfterInitialEnableReserve,
        pause.clone(),
    );
    let caller = tokio::spawn({
        let host = host.clone();
        async move { host.prepare_initial_enable(ID).await.map(|permit| drop(permit)) }
    });
    tokio::time::timeout(DEADLINE, entered.recv())
        .await
        .unwrap()
        .unwrap();
    let host_id = stored_host_id(&fixture).await.unwrap();
    let scope = fixture.scope(&host_id, ID);
    let binding = fixture.binding(&host_id, ID).await;
    fixture
        .seed_control(&scope, false, Some(bound_off_policy(&binding)))
        .await;
    let records = fixture.control_records();
    let before = fixture.tree_hash();

    pause.release();
    assert_eq!(
        caller.await.unwrap().err(),
        Some(Refusal::ControlChanged),
        "an absent record is not equal to a present one"
    );
    assert_eq!(fixture.tree_hash(), before, "the foreign record is untouched");
    assert_eq!(fixture.control_records(), records);
    assert!(!fixture.lease_is_held(&scope), "the lease is released");
    assert_eq!(host.live_initial_enable_pendings_for_tests().await, 0);
    assert!(!host.has_standby_worker_for_tests().await);
}

#[tokio::test]
async fn a_catalog_or_anchor_change_after_the_reservation_refuses_without_mutation() {
    // (a) The bound workspace moved to another root while the lease was held.
    let fixture = Fixture::new().await;
    fixture.publish(vec![local_record(&fixture, ID, "local")]).await;
    let host = bootstrap(&fixture).await;
    let (pause, mut entered) = HostPause::new();
    let _registration = super::super::pauses::register(
        fixture.paths.user_root_dir(),
        super::super::pauses::PausePoint::AfterInitialEnableReserve,
        pause.clone(),
    );
    let caller = tokio::spawn({
        let host = host.clone();
        async move { host.prepare_initial_enable(ID).await.map(|permit| drop(permit)) }
    });
    tokio::time::timeout(DEADLINE, entered.recv())
        .await
        .unwrap()
        .unwrap();
    let host_id = stored_host_id(&fixture).await.unwrap();
    let scope = fixture.scope(&host_id, ID);
    let anchor = fixture.anchor_bytes();
    fixture.publish(vec![local_record(&fixture, ID, "moved")]).await;
    let moved = fixture.tree_hash();
    pause.release();
    assert_eq!(
        caller.await.unwrap().err(),
        Some(Refusal::AnchorChanged),
        "a catalog change after the reservation is not adopted"
    );
    assert_eq!(fixture.tree_hash(), moved, "the catalog is not reverted");
    assert_eq!(fixture.anchor_bytes(), anchor);
    assert!(!fixture.lease_is_held(&scope));
    assert_eq!(host.live_initial_enable_pendings_for_tests().await, 0);
    assert_started_nothing(&host).await;

    // (b) The anchor document was replaced with another identity.
    let fixture = Fixture::new().await;
    fixture.publish(vec![local_record(&fixture, ID, "local")]).await;
    let host = bootstrap(&fixture).await;
    let (pause, mut entered) = HostPause::new();
    let _registration = super::super::pauses::register(
        fixture.paths.user_root_dir(),
        super::super::pauses::PausePoint::AfterInitialEnableReserve,
        pause.clone(),
    );
    let caller = tokio::spawn({
        let host = host.clone();
        async move { host.prepare_initial_enable(ID).await.map(|permit| drop(permit)) }
    });
    tokio::time::timeout(DEADLINE, entered.recv())
        .await
        .unwrap()
        .unwrap();
    let before_id = stored_host_id(&fixture).await.unwrap();
    let replacement = {
        let mut document: Value =
            serde_json::from_slice(&fixture.anchor_bytes()).unwrap();
        let current = document["anchor"].as_str().unwrap();
        let other = if current.starts_with('0') { "1" } else { "0" }.repeat(32);
        document["anchor"] = json!(other);
        serde_json::to_vec(&document).unwrap()
    };
    std::fs::write(anchor_path(&fixture), &replacement).unwrap();
    let replaced = fixture.tree_hash();
    let scope = fixture.scope(&before_id, ID);
    pause.release();
    assert_eq!(caller.await.unwrap().err(), Some(Refusal::AnchorChanged));
    assert_eq!(fixture.tree_hash(), replaced, "a replaced anchor is never repaired");
    assert_eq!(std::fs::read(anchor_path(&fixture)).unwrap(), replacement);
    assert!(!fixture.lease_is_held(&scope));
    assert_eq!(host.live_initial_enable_pendings_for_tests().await, 0);
    assert_started_nothing(&host).await;
}

#[tokio::test]
async fn a_record_change_before_the_reservation_refuses_at_the_guarded_read() {
    let fixture = Fixture::new().await;
    fixture.publish(vec![local_record(&fixture, ID, "local")]).await;
    let host_id = fixture.anchor().await;
    let scope = fixture.scope(&host_id, ID);
    let binding = fixture.binding(&host_id, ID).await;
    fixture
        .seed_control(&scope, false, Some(bound_off_policy(&binding)))
        .await;
    let host = bootstrap(&fixture).await;
    let (pause, mut entered) = HostPause::new();
    let _registration = super::super::pauses::register(
        fixture.paths.user_root_dir(),
        super::super::pauses::PausePoint::BeforeInitialEnableReserve,
        pause.clone(),
    );
    let caller = tokio::spawn({
        let host = host.clone();
        async move { host.prepare_initial_enable(ID).await.map(|permit| drop(permit)) }
    });
    tokio::time::timeout(DEADLINE, entered.recv())
        .await
        .unwrap()
        .unwrap();
    fixture.patch_policy_same_generation(json!({"domains": {"memory": {"enabled": false}}}));
    let patched = fixture.control_records();
    let entries = control_entries(&fixture);
    let before = fixture.tree_hash();

    pause.release();
    let refusal = caller.await.unwrap().err();
    assert!(
        matches!(refusal, Some(Refusal::ReserveRefused(_))),
        "the reservation's own guarded read must refuse: {refusal:?}"
    );
    // The lock-free observation refuses before the lease is taken, so no
    // reservation residue exists at all.
    assert!(fixture.lock_files().is_empty(), "no lease is taken");
    assert_eq!(
        control_entries(&fixture),
        entries,
        "the refusal adds no control-root entry"
    );
    assert_eq!(fixture.tree_hash(), before, "the patched record is not repaired");
    assert_eq!(fixture.control_records(), patched);
    assert_eq!(host.live_initial_enable_pendings_for_tests().await, 0);
    assert_started_nothing(&host).await;
}

#[tokio::test]
async fn an_unsupported_profile_refuses_a_preparation_without_io() {
    let fixture = Fixture::new().await;
    fixture.publish(vec![local_record(&fixture, ID, "local")]).await;
    let shared = WorkspaceIntelligenceHost::bootstrap(
        Arc::clone(&fixture.paths),
        None,
        WorkspaceIntelligenceHostSurface::Desktop,
        RuntimeDeployment::Shared,
    )
    .await;
    let expected = Refusal::Host(Reason::ProfileUnsupported(Profile::SharedRuntime));
    assert_eq!(
        shared.status().await.reason(),
        Some(Reason::ProfileUnsupported(Profile::SharedRuntime))
    );
    let before = fixture.tree_hash();
    assert_eq!(shared.prepare_initial_enable(ID).await.err(), Some(expected));
    assert_eq!(fixture.tree_hash(), before, "an unsupported profile writes nothing");
    assert!(namespace_entries(&fixture).is_empty());
    assert!(!shared.status().await.anchor_present(), "the latch is not recovered");
    assert_started_nothing(&shared).await;
}
