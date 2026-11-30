//! The cursor stage of one pass: which scopes advance a cursor, what moves it, and
//! every degraded arm that must leave it untouched.
//!
//! The durable cursor column is the observable, so a pass that has no legal marker
//! writes nothing there: no enabled scope, another host's scope, a missing Session
//! index, a Session root that is a plain file, an incomplete observation, a policy
//! change mid-stage, a drain that started during the stage, or a deleted cognition
//! partition. The degraded arms are pinned by the gap code they report.
use super::*;

// ---- the cursor stage of a pass ---------------------------------------
//
// Every case below drives real passes over the real stores. None of them
// fabricates a cursor or a marker: the durable cursor column is the
// observable. The one exception is the incomplete-observation case: an
// observation that reached a bound advances nothing by design, so its only
// trace is the diagnostic it emits and that diagnostic is the thing asserted.

/// Records the diagnostics of the degraded paths a case has to prove.
///
/// `log` has one process-wide sink, so the recorder is installed once and every
/// assertion filters on the exact code the arm under test emits, after a mark that
/// excludes everything a concurrently running case produced earlier.
mod diagnostics {
    use std::sync::{Mutex, MutexGuard, Once};

    use log::{Level, LevelFilter, Log, Metadata, Record};

    struct Recorder;

    static RECORDS: Mutex<Vec<String>> = Mutex::new(Vec::new());
    static RECORDER: Recorder = Recorder;

    impl Log for Recorder {
        fn enabled(&self, metadata: &Metadata<'_>) -> bool {
            metadata.level() <= Level::Warn
        }

        fn log(&self, record: &Record<'_>) {
            if !self.enabled(record.metadata()) {
                return;
            }
            records().push(record.args().to_string());
        }

        fn flush(&self) {}
    }

    fn records() -> MutexGuard<'static, Vec<String>> {
        RECORDS
            .lock()
            .expect("the diagnostic recorder is not poisoned")
    }

    /// Installs the recorder once and returns the count every later read starts at.
    pub(super) fn mark() -> usize {
        static INSTALL: Once = Once::new();
        INSTALL.call_once(|| {
            // Warn is the only level the stage reports its gap codes at, so a lower
            // level would only cost the other cases time.
            log::set_logger(&RECORDER).expect("the diagnostic recorder is installed once");
            log::set_max_level(LevelFilter::Warn);
        });
        records().len()
    }

    /// Every record after `mark` whose text contains `needle`.
    pub(super) fn after(mark: usize, needle: &str) -> Vec<String> {
        records()
            .iter()
            .skip(mark)
            .filter(|record| record.contains(needle))
            .cloned()
            .collect()
    }
}

/// One enabled scope plus the paths its cursor stage will read.
///
/// Kept apart from the host handle so a case can register a pause point that
/// `HostCore::new` has to see while it builds.
struct CursorScope {
    fixture: Fixture,
    scope: String,
    bound_policy: Value,
    sessions_root: PathBuf,
}

impl CursorScope {
    /// A published local workspace under its own exact binding.
    ///
    /// `enabled` decides whether the first pass claims it. A case that must observe
    /// the cursor stage of the very first advance starts disabled: a host that
    /// claims during bootstrap reaches the stage before a test can park it.
    async fn prepare(enabled: bool) -> Self {
        let fixture = Fixture::new().await;
        fixture
            .publish(vec![local_record(&fixture, "workspace-a", "a")])
            .await;
        let host_id = fixture.anchor().await;
        let scope = fixture.scope(&host_id, "workspace-a");
        let binding = fixture.binding(&host_id, "workspace-a").await;
        let bound_policy = Fixture::bound_policy(&binding);
        fixture
            .seed_control(&scope, enabled, Some(bound_policy.clone()))
            .await;
        let sessions_root = fixture.paths.project_sessions_dir(&fixture.dir.path().join("a"));
        Self {
            fixture,
            scope,
            bound_policy,
            sessions_root,
        }
    }

    async fn enabled() -> Self {
        Self::prepare(true).await
    }

    async fn inactive() -> Self {
        Self::prepare(false).await
    }

    async fn bootstrap(self) -> CursorFixture {
        let host = WorkspaceIntelligenceHost::bootstrap_with_options(
            Arc::clone(&self.fixture.paths),
            source(),
            WorkspaceIntelligenceHostSurface::Desktop,
            RuntimeDeployment::Embedded,
            options(sleeping()),
        )
        .await;
        CursorFixture { scope: self, host }
    }
}

struct CursorFixture {
    scope: CursorScope,
    host: WorkspaceIntelligenceHost,
}

impl CursorFixture {
    /// Enabled before the first pass, so bootstrap itself claims the scope.
    async fn enabled() -> Self {
        let cursor = CursorScope::enabled().await.bootstrap().await;
        assert_eq!(
            cursor.host.status().await.state(),
            WorkspaceIntelligenceHostState::Active,
            "the fixture must reach a claimed scope"
        );
        cursor
    }

    /// Enabled only after bootstrap, so the first pass through the cursor stage is
    /// the one a case drives itself.
    async fn inactive() -> Self {
        CursorScope::inactive().await.bootstrap().await
    }

    /// Turns the scope on through the owner, keeping the policy it already stores.
    async fn enable(&self) {
        let generation = self.fixture().control_generation(self.scope_id()).await;
        self.fixture()
            .control()
            .update(
                self.scope_id(),
                ControlGenerationExpectation::Exactly(generation),
                WorkspaceIntelligenceControlPatch {
                    enabled: ControlFieldUpdate::Set(true),
                    ..Default::default()
                },
            )
            .await
            .expect("the owner update is applied");
    }

    fn fixture(&self) -> &Fixture {
        &self.scope.fixture
    }

    fn scope_id(&self) -> &str {
        &self.scope.scope
    }

    fn sessions_root(&self) -> &Path {
        &self.scope.sessions_root
    }

    fn recorded(&self) -> Option<String> {
        WorkspaceIntelligenceCognitionStore::new(self.fixture().cognition_dir())
            .read(self.scope_id())
            .unwrap()
            .and_then(|state| state.cursor)
    }

    /// The marker this host recorded, read back out of its own envelope.
    fn marker(&self) -> String {
        let raw = self.recorded().expect("the pass recorded a cursor");
        let envelope: Value =
            serde_json::from_str(&raw).expect("the recorded cursor is this envelope");
        assert_eq!(
            envelope["source"],
            json!("session_snapshot"),
            "the envelope names the source kind the observation declares"
        );
        envelope["marker"]
            .as_str()
            .expect("the envelope carries a marker")
            .to_owned()
    }

    fn token(&self) -> Option<String> {
        self.fixture().token(self.scope_id())
    }
}

/// Writes one real Session through the metadata owner, so the index shape the
/// cursor stage reads is the production one.
async fn save_session(sessions_root: &Path, session_id: &str, last_active_at: u64) {
    let store = openbitfun_services_core::session::SessionMetadataStore::new(
        sessions_root.to_path_buf(),
    );
    let mut metadata = openbitfun_services_core::session::types::SessionMetadata::new(
        session_id.to_owned(),
        format!("Session {session_id}"),
        "Standard".to_owned(),
        "model".to_owned(),
    );
    metadata.last_active_at = last_active_at;
    store
        .save_metadata(&metadata)
        .await
        .expect("the metadata owner writes the fixture");
}

/// The sorted names directly under a Session root, so "the stage wrote nothing"
/// is a property of the whole directory rather than of one guessed file.
fn session_entries(root: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(root)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().to_string())
        .collect();
    names.sort();
    names
}

#[tokio::test]
async fn a_pass_records_a_marker_for_a_workspace_without_sessions() {
    let cursor = CursorFixture::enabled().await;
    let marker = cursor.marker();
    assert!(
        marker.starts_with("s1-root_absent-0-0-"),
        "a workspace with no Session root records an empty observation: {marker}"
    );
    assert!(
        !cursor.sessions_root().exists(),
        "the stage never creates the Session root it reads"
    );
}

#[tokio::test]
async fn an_unchanged_snapshot_keeps_the_recorded_cursor() {
    let cursor = CursorFixture::enabled().await;
    let before = cursor.recorded();
    let token = cursor.token();
    cursor.host.evaluate_for_tests().await;
    assert_eq!(cursor.recorded(), before, "the same marker is a duplicate");
    assert_eq!(cursor.token(), token, "a duplicate pass advances no token");
}

#[tokio::test]
async fn a_new_session_moves_the_marker_and_keeps_the_incarnation_token() {
    let cursor = CursorFixture::enabled().await;
    let before = cursor.marker();
    let token = cursor.token();
    save_session(cursor.sessions_root(), "session-a", 10).await;
    cursor.host.evaluate_for_tests().await;
    let after = cursor.marker();
    assert_ne!(after, before, "one more Session changes the marker");
    assert!(
        after.starts_with("s1-usable-1-0-"),
        "the owner-written index is usable: {after}"
    );
    assert_eq!(
        cursor.token(),
        token,
        "a cursor advance never advances the incarnation token"
    );
}

#[tokio::test]
async fn a_missing_index_degrades_the_marker_without_rebuilding_it() {
    let cursor = CursorFixture::enabled().await;
    save_session(cursor.sessions_root(), "session-a", 10).await;
    cursor.host.evaluate_for_tests().await;
    assert!(cursor.marker().starts_with("s1-usable-1-0-"));
    let index = cursor.sessions_root().join("index.json");
    std::fs::remove_file(&index).expect("the owner wrote an index");
    let entries = session_entries(cursor.sessions_root());
    cursor.host.evaluate_for_tests().await;
    let marker = cursor.marker();
    assert!(
        marker.starts_with(&format!("s1-index_missing-0-{}-", entries.len())),
        "every enumerated entry counts as invalid instead: {marker}"
    );
    assert!(!index.exists(), "the stage never rebuilds an index");
    assert_eq!(
        session_entries(cursor.sessions_root()),
        entries,
        "the stage writes nothing at all under the Session root, lock file included"
    );
}

#[tokio::test]
async fn a_session_root_that_is_a_plain_file_leaves_the_cursor_untouched() {
    let cursor = CursorFixture::enabled().await;
    let before = cursor.recorded();
    std::fs::create_dir_all(cursor.sessions_root().parent().unwrap()).unwrap();
    std::fs::write(cursor.sessions_root(), b"not a directory").unwrap();
    cursor.host.evaluate_for_tests().await;
    assert_eq!(cursor.recorded(), before, "an unreadable root writes nothing");
    assert!(
        cursor.sessions_root().is_file(),
        "the stage never repairs the root it could not read"
    );
    assert_eq!(
        cursor.host.status().await.state(),
        WorkspaceIntelligenceHostState::Active,
        "a failed observation is not an admission fact"
    );
}

#[tokio::test]
async fn an_incomplete_observation_reports_its_gap_and_writes_no_cursor() {
    let cursor = CursorFixture::enabled().await;
    let before = cursor.recorded();
    let token = cursor.token();
    // A file above the documented bound makes the observation incomplete instead of
    // silently truncating it. An incomplete observation offers no marker, so the
    // recorded cursor cannot move: this stage writes nothing at all, and the report
    // is the only evidence that the cursor stopped on a bound and not on a duplicate.
    std::fs::create_dir_all(cursor.sessions_root()).expect("create the Session root");
    std::fs::File::create(cursor.sessions_root().join("index.json"))
        .expect("create an oversized index")
        .set_len(session_source::MAX_FILE_BYTES + 1)
        .expect("grow the index past the bound");
    let entries = session_entries(cursor.sessions_root());
    let mark = diagnostics::mark();
    cursor.host.evaluate_for_tests().await;
    assert_eq!(
        cursor.recorded(),
        before,
        "an incomplete observation advances no cursor"
    );
    assert_eq!(
        cursor.token(),
        token,
        "an incomplete observation writes no other partition field either"
    );
    assert_eq!(
        session_entries(cursor.sessions_root()),
        entries,
        "the stage writes nothing under the Session root"
    );
    assert_eq!(
        cursor.host.status().await.state(),
        WorkspaceIntelligenceHostState::Active,
        "a bound is not an admission fact"
    );
    let reported = diagnostics::after(mark, "code=file_limit_exceeded");
    assert_eq!(
        reported.len(),
        1,
        "the stopped cursor is reported exactly once: {reported:?}"
    );
    assert!(
        reported[0].contains("observed an incomplete Session snapshot")
            && reported[0].contains("workspace="),
        "the report names the stage and the scope: {}",
        reported[0]
    );

    // An incomplete observation writes no cursor, so it also remembers nothing about this
    // root: the next pass has to reach the same bound again instead of answering from the
    // fingerprint. That is the whole forget invariant — a remembered bound would report the
    // gap once and then hide it — so the second warning is the evidence.
    cursor.host.evaluate_for_tests().await;
    assert_eq!(
        cursor.recorded(),
        before,
        "the repeated pass still advances no cursor"
    );
    assert_eq!(cursor.token(), token, "and writes no other partition field");
    let repeated = diagnostics::after(mark, "code=file_limit_exceeded");
    assert_eq!(
        repeated.len(),
        2,
        "every pass that still hits the bound reports it: {repeated:?}"
    );
}

#[tokio::test]
async fn only_an_enabled_scope_advances_a_cursor() {
    let fixture = Fixture::new().await;
    fixture
        .publish(vec![
            local_record(&fixture, "workspace-a", "a"),
            local_record(&fixture, "workspace-b", "b"),
        ])
        .await;
    let host_id = fixture.anchor().await;
    let enabled = fixture.scope(&host_id, "workspace-a");
    let disabled = fixture.scope(&host_id, "workspace-b");
    let binding = fixture.binding(&host_id, "workspace-a").await;
    fixture
        .seed_control(&enabled, true, Some(Fixture::bound_policy(&binding)))
        .await;
    fixture.seed_control(&disabled, false, None).await;
    let host = WorkspaceIntelligenceHost::bootstrap_with_options(
        Arc::clone(&fixture.paths),
        source(),
        WorkspaceIntelligenceHostSurface::Desktop,
        RuntimeDeployment::Embedded,
        options(sleeping()),
    )
    .await;
    let store = WorkspaceIntelligenceCognitionStore::new(fixture.cognition_dir());
    assert!(
        store.read(&enabled).unwrap().is_some(),
        "the enabled scope was claimed and advanced"
    );
    assert!(
        store.read(&disabled).unwrap().is_none(),
        "a disabled scope is never claimed, so it has no partition"
    );
    assert_eq!(fixture.sqlite_files().len(), 1, "exactly one partition exists");
    assert_eq!(host.status().await.counts().active(), 1);
}

#[tokio::test]
async fn a_second_host_does_not_advance_a_cursor_it_does_not_own() {
    let cursor = CursorFixture::enabled().await;
    let before = cursor.recorded();
    let second = WorkspaceIntelligenceHost::bootstrap_with_options(
        Arc::clone(&cursor.fixture().paths),
        source(),
        WorkspaceIntelligenceHostSurface::Desktop,
        RuntimeDeployment::Embedded,
        options(sleeping()),
    )
    .await;
    assert_ne!(
        second.status().await.scope_state("workspace-a"),
        Some(WorkspaceIntelligenceHostScopeState::Active),
        "the owner already holds this scope"
    );
    second.evaluate_for_tests().await;
    assert_eq!(
        cursor.recorded(),
        before,
        "a scope this host does not own is never advanced"
    );
    assert_eq!(
        cursor.fixture().sqlite_files().len(),
        1,
        "the second host opened no partition of its own"
    );
}

#[tokio::test]
async fn a_drain_that_starts_during_the_cursor_stage_waits_for_it() {
    let (pause, mut entered) = HostPause::new();
    let scope = CursorScope::inactive().await;
    let _registration = super::super::pauses::register(
        scope.fixture.paths.user_root_dir(),
        super::super::pauses::PausePoint::AfterCursorObserve,
        pause.clone(),
    );
    let cursor = scope.bootstrap().await;
    // The first advance of this scope is the pass this case parks.
    cursor.enable().await;
    assert_eq!(cursor.recorded(), None, "the scope starts with no cursor");
    let pass = tokio::spawn({
        let host = cursor.host.clone();
        async move { host.evaluate_for_tests().await }
    });
    tokio::time::timeout(DEADLINE, entered.recv())
        .await
        .unwrap()
        .unwrap();
    let stop = tokio::spawn({
        let host = cursor.host.clone();
        async move { host.shutdown().await }
    });
    let deadline = tokio::time::Instant::now() + DEADLINE;
    while cursor.host.status().await.state() != WorkspaceIntelligenceHostState::Draining {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the drain never reported Draining"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(
        cursor.recorded(),
        None,
        "the parked stage has written nothing yet"
    );
    pause.release();
    pass.await.unwrap();
    let drained = stop.await.unwrap();
    assert_eq!(drained.drain(), WorkspaceIntelligenceHostDrain::Drained);
    assert!(
        cursor.recorded().is_some(),
        "the advance that was already in flight completed under the held lease"
    );
    assert_eq!(cursor.host.in_flight_for_tests().await, 0);
}

#[tokio::test]
async fn a_deleted_cognition_partition_is_never_recreated_by_a_pass() {
    let cursor = CursorFixture::enabled().await;
    let before = cursor.recorded();
    assert!(before.is_some(), "the fixture recorded a cursor");
    for path in cursor.fixture().sqlite_files() {
        std::fs::remove_file(&path).expect("the partition is not held open");
    }
    cursor.host.evaluate_for_tests().await;
    assert_eq!(
        cursor.recorded(),
        None,
        "no pass writes a cursor into a partition it did not find"
    );
    assert!(
        cursor.fixture().sqlite_files().is_empty(),
        "the missing partition is not recreated"
    );
    let status = cursor.host.status().await;
    assert_ne!(
        status.state(),
        WorkspaceIntelligenceHostState::Active,
        "the tenure cannot be verified against a partition that is gone"
    );
    assert_eq!(
        status.counts().active(),
        0,
        "no scope reports itself active over a missing partition"
    );
}

#[tokio::test]
async fn a_policy_change_during_the_cursor_stage_refuses_the_advance() {
    let (pause, mut entered) = HostPause::new();
    let scope = CursorScope::inactive().await;
    let _registration = super::super::pauses::register(
        scope.fixture.paths.user_root_dir(),
        super::super::pauses::PausePoint::AfterCursorObserve,
        pause.clone(),
    );
    let cursor = scope.bootstrap().await;
    cursor.enable().await;
    let pass = tokio::spawn({
        let host = cursor.host.clone();
        async move { host.evaluate_for_tests().await }
    });
    tokio::time::timeout(DEADLINE, entered.recv())
        .await
        .unwrap()
        .unwrap();
    let mut changed = cursor.scope.bound_policy.clone();
    changed["domains"]["memory"]["enabled"] = json!(false);
    cursor.fixture().patch_policy_same_generation(changed);
    pause.release();
    pass.await.unwrap();
    assert_eq!(
        cursor.recorded(),
        None,
        "an authority change refuses the advance"
    );
    // The refusal is transient: the same policy restored lets the next pass write.
    cursor
        .fixture()
        .patch_policy_same_generation(cursor.scope.bound_policy.clone());
    let observed = observed_reads(cursor.sessions_root()).0;
    cursor.host.evaluate_for_tests().await;
    assert!(
        cursor.recorded().is_some(),
        "the authority is read again next pass instead of being given up"
    );
    assert_eq!(
        observed_reads(cursor.sessions_root()).0,
        observed + 1,
        "the refused advance forgot its entry, so the retry reads the root in full"
    );
}

#[tokio::test]
async fn a_host_with_no_enabled_scope_runs_no_cursor_stage() {
    let fixture = Fixture::new().await;
    fixture
        .publish(vec![local_record(&fixture, "workspace-a", "a")])
        .await;
    let host_id = fixture.anchor().await;
    let scope = fixture.scope(&host_id, "workspace-a");
    fixture.seed_control(&scope, false, None).await;
    let sessions_root = fixture.paths.project_sessions_dir(&fixture.dir.path().join("a"));
    let host = WorkspaceIntelligenceHost::bootstrap_with_options(
        Arc::clone(&fixture.paths),
        source(),
        WorkspaceIntelligenceHostSurface::Desktop,
        RuntimeDeployment::Embedded,
        options(sleeping()),
    )
    .await;
    assert_ne!(
        host.status().await.state(),
        WorkspaceIntelligenceHostState::Active
    );
    assert!(
        !fixture.cognition_dir().exists(),
        "no claim means no cognition partition"
    );
    assert!(
        !sessions_root.exists(),
        "no claim means no Session observation either"
    );
}

// ---- the cheap root fingerprint of the cursor stage -------------------
//
// The stage reads its Session root in full once, and answers from a `stat`-only root
// fingerprint afterwards. The two reads are counted per observed root
// (`session_source::observation_counts`), so every case below states which of them the
// pass it drives actually paid. The saving is invisible in the durable cursor column on
// purpose: a short-circuited pass is a duplicate observation, so it writes nothing.

/// The forced observation interval, mirrored from the ledger.
///
/// The ledger lives in a private module of `pass.rs`, so the value is restated here to pin
/// it: a silent retune of the interval has to fail this case.
const FORCED_FULL_PASSES: u32 = 16;

/// How many full observations and how many cheap fingerprint reads the stage paid for `root`.
fn observed_reads(root: &Path) -> (u64, u64) {
    (
        session_source::observation_counts::full(root),
        session_source::observation_counts::fingerprint(root),
    )
}

/// The marker the conflict case writes behind its parked pass.
///
/// A valid marker of the Session snapshot source, so the scope still holds a recorded cursor
/// of this source: the parked observation is stale at its compare-and-swap, which is the
/// conflict arm, while a value this source did not write would be a foreign record instead.
const BEHIND_THE_PASS: &str = "s1-usable-0-0-written-behind-the-pass";

#[tokio::test]
async fn an_unchanged_root_skips_the_full_observation() {
    let cursor = CursorFixture::enabled().await;
    let recorded = cursor.recorded();
    let token = cursor.token();
    assert!(recorded.is_some(), "the bootstrap pass recorded a marker");
    let (full, fingerprints) = observed_reads(cursor.sessions_root());
    assert!(full >= 1, "the bootstrap pass observed the root in full");

    cursor.host.evaluate_for_tests().await;

    assert_eq!(
        observed_reads(cursor.sessions_root()).0,
        full,
        "an unchanged root is not read in full a second time"
    );
    assert_eq!(
        observed_reads(cursor.sessions_root()).1,
        fingerprints + 1,
        "the skipped pass paid exactly one cheap stat read instead"
    );
    assert_eq!(cursor.recorded(), recorded, "the short circuit writes no cursor");
    assert_eq!(
        cursor.token(),
        token,
        "and advances no incarnation token either"
    );
}

#[tokio::test]
async fn a_new_session_directory_invalidates_the_fingerprint() {
    let cursor = CursorFixture::enabled().await;
    // The pass that must be skipped: nothing changed since bootstrap.
    cursor.host.evaluate_for_tests().await;
    let observed = observed_reads(cursor.sessions_root()).0;
    let before = cursor.marker();

    save_session(cursor.sessions_root(), "session-a", 10).await;
    cursor.host.evaluate_for_tests().await;

    assert_eq!(
        observed_reads(cursor.sessions_root()).0,
        observed + 1,
        "a new Session directory moves the root, so the pass reads it in full"
    );
    let after = cursor.marker();
    assert_ne!(after, before, "one more Session changes the marker");
    assert!(
        after.starts_with("s1-usable-1-0-"),
        "the owner-written index is usable: {after}"
    );
}

#[tokio::test]
async fn a_deleted_cognition_partition_forces_a_full_observation() {
    let cursor = CursorFixture::enabled().await;
    save_session(cursor.sessions_root(), "session-a", 10).await;
    cursor.host.evaluate_for_tests().await;
    let marker = cursor.marker();
    assert!(marker.starts_with("s1-usable-1-0-"), "{marker}");
    // One unchanged pass, so the pass after the deletion would answer from the fingerprint.
    cursor.host.evaluate_for_tests().await;
    let observed = observed_reads(cursor.sessions_root()).0;

    for path in cursor.fixture().sqlite_files() {
        std::fs::remove_file(&path).expect("the partition is not held open");
    }
    assert_eq!(cursor.recorded(), None, "the marker went with the partition");

    // The first pass cannot prove tenure against the missing partition; a later one claims
    // again, and that claim recreates the partition with no cursor in it.
    let mut reclaimed = false;
    for _ in 0..4 {
        cursor.host.evaluate_for_tests().await;
        if cursor.recorded().is_some() {
            reclaimed = true;
            break;
        }
    }
    assert!(reclaimed, "the scope was never claimed again");
    assert_eq!(
        observed_reads(cursor.sessions_root()).0,
        observed + 1,
        "a partition without a marker forces one full observation, however unchanged the root is"
    );
    assert_eq!(cursor.marker(), marker, "the rewritten marker names the same bytes");
}

#[tokio::test]
async fn a_changed_index_bytes_invalidate_the_fingerprint() {
    let cursor = CursorFixture::enabled().await;
    save_session(cursor.sessions_root(), "session-a", 10).await;
    cursor.host.evaluate_for_tests().await;
    let recorded = cursor.recorded();
    // The pass that must be skipped: nothing changed since the full read above.
    cursor.host.evaluate_for_tests().await;
    let observed = observed_reads(cursor.sessions_root()).0;

    // The same document with one more byte: the session set is unchanged, but the file entry
    // is not, and a `stat` sees that deterministically.
    let index = cursor.sessions_root().join("index.json");
    let mut bytes = std::fs::read(&index).expect("the owner wrote an index");
    bytes.push(b' ');
    std::fs::write(&index, &bytes).expect("rewrite the index");

    cursor.host.evaluate_for_tests().await;

    assert_eq!(
        observed_reads(cursor.sessions_root()).0,
        observed + 1,
        "a moved index stamp forces the full read"
    );
    assert_eq!(
        cursor.recorded(),
        recorded,
        "the full read finds the same marker, so nothing is written"
    );

    // That pass ended in the duplicate arm, which is the observation the ledger remembers:
    // an unchanged root is answered by its fingerprint from here on, so the measurement also
    // pins that the `Nothing` arm records the full observation it just paid for.
    let full = observed_reads(cursor.sessions_root()).0;
    let fingerprints = observed_reads(cursor.sessions_root()).1;
    cursor.host.evaluate_for_tests().await;
    assert_eq!(
        observed_reads(cursor.sessions_root()).0,
        full,
        "the remembered observation answers the next unchanged pass"
    );
    assert_eq!(
        observed_reads(cursor.sessions_root()).1,
        fingerprints + 1,
        "which paid exactly one cheap stat read instead of a full observation"
    );
    assert_eq!(cursor.recorded(), recorded, "and wrote no cursor again");
}

#[tokio::test]
async fn the_forced_full_observation_interval_is_bounded() {
    let cursor = CursorFixture::enabled().await;
    let root = cursor.sessions_root();
    let recorded = cursor.recorded();
    // The bootstrap pass is the first pass of the scope and it observed the root in full.
    let observed = observed_reads(root).0;
    let fingerprints = observed_reads(root).1;
    assert_eq!(observed, 1, "the bootstrap pass is the only full read so far");

    // Every pass of the interval answers from the fingerprint: the full observation of pass one
    // covers passes two to sixteen.
    for pass in 1..FORCED_FULL_PASSES {
        cursor.host.evaluate_for_tests().await;
        assert_eq!(
            observed_reads(root).0,
            observed,
            "pass {} of the interval still answers from the fingerprint",
            pass + 1
        );
        assert_eq!(
            observed_reads(root).1,
            fingerprints + u64::from(pass),
            "each of those passes paid exactly one cheap read"
        );
    }

    // The sixteenth pass since the last full observation must read the root again, however
    // unchanged it is.
    cursor.host.evaluate_for_tests().await;

    assert_eq!(
        observed_reads(root).0,
        observed + 1,
        "the interval forces exactly one full observation"
    );
    assert_eq!(
        cursor.recorded(),
        recorded,
        "the forced read finds the same marker, so the cursor does not move"
    );
}

/// A conflict at the compare-and-swap is retried by a full observation, never by the
/// fingerprint.
///
/// The conflict arm is the one that can only be reached with the scope's marker already
/// recorded: the parked pass observes a moved root in full, and a cursor written behind it
/// leaves that observation stale at the pass's own compare-and-swap. The next pass then has
/// the same recorded marker and the same fingerprint as the pass before, so only forgetting
/// the entry makes it read the root again — a remembered conflict would answer from the
/// fingerprint and leave the stale cursor in place.
///
/// Two hosts run over one user root: the pause fires on the first cursor stage that reaches
/// it, so the marker and the remembered observation have to exist before the paused host is
/// built.
#[tokio::test]
async fn a_conflicted_cursor_advance_forces_the_next_pass_to_observe_in_full() {
    // The marker the conflict arm has to keep, and the full observation the ledger remembers
    // for the root as it is now.
    let cursor = CursorFixture::enabled().await;
    save_session(cursor.sessions_root(), "session-a", 10).await;
    cursor.host.evaluate_for_tests().await;
    let first = cursor.marker();
    assert!(first.starts_with("s1-usable-1-0-"), "{first}");
    let after_first_host = observed_reads(cursor.sessions_root()).0;
    assert_eq!(
        cursor.host.shutdown().await.drain(),
        WorkspaceIntelligenceHostDrain::Drained,
        "the first host has to release the scope the second one claims"
    );

    // The paused host. The pause is installed before it is built, because the core reads the
    // registry of pause points while it constructs.
    let (pause, mut entered) = HostPause::new();
    let _registration = super::super::pauses::register(
        cursor.fixture().paths.user_root_dir(),
        super::super::pauses::PausePoint::AfterCursorObserve,
        pause.clone(),
    );
    let host = WorkspaceIntelligenceHost::bootstrap_with_options(
        Arc::clone(&cursor.fixture().paths),
        source(),
        WorkspaceIntelligenceHostSurface::Desktop,
        RuntimeDeployment::Embedded,
        options(sleeping()),
    )
    .await;
    assert_eq!(
        host.status().await.scope_state("workspace-a"),
        Some(WorkspaceIntelligenceHostScopeState::Active),
        "the second host owns the scope the first one released"
    );
    assert_eq!(
        observed_reads(cursor.sessions_root()).0,
        after_first_host,
        "its bootstrap pass inherited the marker and the fingerprint, so it read nothing"
    );

    // A new Session moves the root, so this pass reads it in full and parks before it decides
    // and advances.
    save_session(cursor.sessions_root(), "session-b", 20).await;
    let mark = diagnostics::mark();
    let pass = tokio::spawn({
        let host = host.clone();
        async move { host.evaluate_for_tests().await }
    });
    tokio::time::timeout(DEADLINE, entered.recv())
        .await
        .unwrap()
        .unwrap();
    // The cursor written behind the parked pass. It is a valid envelope of this source, so the
    // scope keeps a recorded marker: only the compare-and-swap of the parked observation is
    // stale, which is the conflict arm and not a refusal.
    let stale = cursor.recorded().expect("the first host left a marker");
    let behind = format!(
        "{{\"v\":1,\"source\":\"session_snapshot\",\"marker\":\"{BEHIND_THE_PASS}\"}}"
    );
    assert_ne!(behind, stale, "the stale snapshot has to differ from the pass");
    WorkspaceIntelligenceCognitionStore::new(cursor.fixture().cognition_dir())
        .commit_entries_with_cursor(cursor.scope_id(), Some(&stale), Some(&behind), &[], &[])
        .expect("a cursor can be written behind the parked pass");
    pause.release();
    pass.await.unwrap();

    assert_eq!(
        observed_reads(cursor.sessions_root()).0,
        after_first_host + 1,
        "the parked pass paid one full observation for the moved root"
    );
    assert_eq!(
        cursor.recorded().as_deref(),
        Some(behind.as_str()),
        "a stale snapshot writes nothing"
    );
    let conflicts = diagnostics::after(mark, "detected a stale cursor snapshot");
    assert_eq!(
        conflicts.len(),
        1,
        "the advance was refused as a conflict: {conflicts:?}"
    );

    // The conflict is retried on the next pass, which only happens while that pass reads the
    // root in full instead of answering from the fingerprint.
    host.evaluate_for_tests().await;
    assert_eq!(
        observed_reads(cursor.sessions_root()).0,
        after_first_host + 2,
        "the conflicted scope is observed in full again"
    );
    let recovered = cursor.marker();
    assert!(recovered.starts_with("s1-usable-2-0-"), "{recovered}");
    assert_ne!(recovered, first, "the retry advanced the cursor it found stale");
}
