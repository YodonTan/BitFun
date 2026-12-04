//! The rules main-generation stage of one host pass.
//!
//! The stage is the second half of a pass: it runs for exactly the scopes that pass published a
//! claim for, after the source cursor stage, and never from a submission path. This suite drives
//! real passes over the real control and cognition stores. The only seam it installs is the
//! model-resolution fact the admission chain reads, because a unit-test binary has no
//! configuration service.
//!
//! What it pins is the current wiring contract of this build. Rule scanning is carried by a
//! rule-specific sidecar with a per-Session dual cursor, and that sidecar is a real owner-side
//! store; what this build does not have is a *trigger* that would hand a frozen interval to the
//! stage, so an eligible scope answers one typed notice and does nothing else: no Session turn is
//! read, no model is asked, no sidecar record is written and the existing Session cursor never
//! moves. A persisted eligible turn therefore stays pending instead of being consumed, and the
//! sidecar package can start scanning without migrating anything away.
//!
//! Every assertion is on a durable or typed observable: the scope's opaque cursor column, the
//! bytes of the seeded Session storage, the file set under the user root, and the stage's own
//! code-only report. No case asserts on a log line or on user text.
use super::*;

use super::super::compiled::{
    install_rules_model_resolution_for_tests, RulesModelResolutionRegistration,
    RulesStageOutcome, RulesStageReport,
};
use crate::service::workspace_intelligence::mode::WorkspaceModelResolution;
use openbitfun_core_types::user_message_provenance::{
    UserMessageProvenance, UserMessageSubmissionKind,
    CURRENT_USER_MESSAGE_PROVENANCE_SCHEMA_VERSION, USER_MESSAGE_PROVENANCE_METADATA_KEY,
};
use openbitfun_services_core::session::{
    DialogTurnData, DialogTurnKind, SessionMetadata, SessionStorageLayout, SessionTurnCatalog,
    SessionTurnCatalogEntry, TurnStatus, UserMessageData,
};
use openbitfun_services_core::workspace_intelligence_rules_answers::{
    record_answer, TrustedAnswerAuthor, TrustedAnswerRecord, ANSWERS_DIRECTORY,
};

/// The outcome code this build owes every eligible scope: the sidecar store exists, but nothing
/// wakes the stage, so the periodic pass must not scan on its own.
const SCAN_TRIGGER_UNWIRED: &str = "rules_scan_trigger_unwired";

/// The model reference an intelligent fixture stores.
const REFERENCE: &str = "workspace-model-a";

/// One persisted user dialog turn a direct desktop-UI submission produced.
///
/// It is the shape the Session owner writes, including the provenance record the eligibility
/// projection reads, so the seeded storage is genuinely eligible input and not a stand-in.
fn eligible_turn(session_id: &str, index: usize, timestamp: u64, text: &str) -> DialogTurnData {
    let provenance = UserMessageProvenance {
        schema_version: CURRENT_USER_MESSAGE_PROVENANCE_SCHEMA_VERSION,
        kind: UserMessageSubmissionKind::DesktopUi,
    };
    let metadata = json!({
        USER_MESSAGE_PROVENANCE_METADATA_KEY: provenance.encode(),
    });
    DialogTurnData {
        published_figures: Default::default(),
        turn_id: format!("{session_id}-turn-{index}"),
        turn_index: index,
        session_id: session_id.to_owned(),
        timestamp,
        kind: DialogTurnKind::UserDialog,
        agent_type: Some("coder".to_owned()),
        user_message: UserMessageData {
            id: format!("{session_id}-message-{index}"),
            content: text.to_owned(),
            timestamp,
            metadata: Some(metadata),
        },
        model_rounds: Vec::new(),
        start_time: timestamp,
        end_time: Some(timestamp + 1),
        duration_ms: Some(1),
        token_usage: None,
        finish_reason: None,
        has_final_response: Some(true),
        error: None,
        error_detail: None,
        recovery: None,
        recovery_epoch: None,
        status: TurnStatus::Completed,
    }
}

/// Writes one Session into a real Session storage root, in the shapes the owner writes.
///
/// The metadata carries this workspace's persisted attribution and goes through the owner's own
/// metadata store, so the Session is listed by the index the set authority is built from: a reader
/// that trusted the metadata would admit it, and a listing that trusted the index can find it.
async fn write_real_session(
    root: &Path,
    session_id: &str,
    workspace_id: &str,
    turns: &[DialogTurnData],
) {
    let layout = SessionStorageLayout::new(root);
    let mut metadata = SessionMetadata::new(
        session_id.to_owned(),
        format!("Session {session_id}"),
        "Standard".to_owned(),
        "model".to_owned(),
    );
    metadata.workspace_id = Some(workspace_id.to_owned());
    metadata.project_workspace_id = Some(workspace_id.to_owned());
    openbitfun_services_core::session::SessionMetadataStore::new(root.to_path_buf())
        .save_metadata(&metadata)
        .await
        .expect("the owner writes the fixture metadata and its index entry");

    let catalog = SessionTurnCatalog {
        schema_version: 1,
        session_id: session_id.to_owned(),
        revision: "rev-1".to_owned(),
        total_turn_count: turns.len(),
        complete: true,
        entries: turns
            .iter()
            .enumerate()
            .map(|(ordinal, turn)| SessionTurnCatalogEntry {
                ordinal,
                storage_turn_index: turn.turn_index,
                turn_id: Some(turn.turn_id.clone()),
                preview: None,
                preview_truncated: false,
                capsule_preview: None,
            })
            .collect(),
    };
    std::fs::write(
        layout.turn_catalog_path(session_id),
        serde_json::to_vec(&catalog).expect("the fixture turn catalog serializes"),
    )
    .expect("write the fixture turn catalog");
    for turn in turns {
        let path = layout.turn_path(session_id, turn.turn_index);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("the fixture turns directory");
        }
        std::fs::write(
            path,
            serde_json::to_vec(turn).expect("the fixture turn serializes"),
        )
        .expect("write the fixture turn");
    }
}

/// A digest of every file under one root, so "nothing touched this storage" is one comparison.
fn tree_digest(root: &Path) -> String {
    fn walk(dir: &Path, hasher: &mut Sha256) {
        let mut entries: Vec<PathBuf> = match std::fs::read_dir(dir) {
            Ok(entries) => entries.map(|entry| entry.unwrap().path()).collect(),
            Err(_) => return,
        };
        entries.sort();
        for path in entries {
            hasher.update(path.strip_prefix(dir).unwrap().to_string_lossy().as_bytes());
            if path.is_dir() {
                hasher.update(b"dir");
                walk(&path, hasher);
            } else {
                hasher.update(b"file");
                if let Ok(bytes) = std::fs::read(&path) {
                    hasher.update(&bytes);
                }
            }
        }
    }
    let mut hasher = Sha256::new();
    walk(root, &mut hasher);
    format!("{:x}", hasher.finalize())
}

/// Every path under one root, relative and sorted, so "this pass created nothing" is one
/// comparison that survives a rewritten file (a digest would not).
fn files_under(root: &Path) -> Vec<PathBuf> {
    fn walk(dir: &Path, base: &Path, found: &mut Vec<PathBuf>) {
        let entries = match std::fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(_) => return,
        };
        for entry in entries {
            let path = entry.unwrap().path();
            found.push(path.strip_prefix(base).unwrap().to_path_buf());
            if path.is_dir() {
                walk(&path, base, found);
            }
        }
    }
    let mut found = Vec::new();
    walk(root, root, &mut found);
    found.sort();
    found
}

/// Stores the model reference a scope binds, without touching its enable switch.
async fn seed_model_ref(fixture: &Fixture, scope: &str, reference: &str) {
    seed_control_field(
        fixture,
        scope,
        ControlFieldUpdate::Set(reference.to_owned()),
    )
    .await;
}

/// Clears the model reference a scope binds, so its derived tier is the baseline.
async fn clear_model_ref(fixture: &Fixture, scope: &str) {
    seed_control_field(fixture, scope, ControlFieldUpdate::Clear).await;
}

/// Writes one field of the control record as a confirmed owner update would.
async fn seed_control_field(
    fixture: &Fixture,
    scope: &str,
    model_ref: ControlFieldUpdate<String>,
) {
    let generation = fixture.control_generation(scope).await;
    fixture
        .control()
        .update(
            scope,
            ControlGenerationExpectation::Exactly(generation),
            WorkspaceIntelligenceControlPatch {
                model_ref,
                ..Default::default()
            },
        )
        .await
        .expect("the reference is stored");
}

/// Stores one attested answer for one fixture workspace, under its own control scope.
async fn seed_answer(host: &RulesHost, workspace_id: &str, session_id: &str, value: &str) {
    let record = TrustedAnswerRecord {
        schema_version: 1,
        workspace_id: workspace_id.to_owned(),
        session_id: session_id.to_owned(),
        submission_id: format!("{session_id}-submission"),
        answer_id: format!("{session_id}-answer-0"),
        question_key: Some("question:0".to_owned()),
        value: value.to_owned(),
        author: TrustedAnswerAuthor::FormSubmission,
    };
    record_answer(
        &host.fixture.paths.workspace_intelligence_dir(),
        host.scope(workspace_id),
        workspace_id,
        &record,
    )
    .await
    .expect("the fixture answer is stored");
}

/// Every answer document under one user root, sorted.
fn answer_documents(paths: &PathManager) -> Vec<PathBuf> {
    let mut found: Vec<PathBuf> = std::fs::read_dir(
        paths.workspace_intelligence_dir().join(ANSWERS_DIRECTORY),
    )
    .map(|entries| entries.map(|entry| entry.unwrap().path()).collect())
    .unwrap_or_default();
    found.sort();
    found
}

/// One host over one temporary user root, its scopes, and the resolution fact its stage reads.
///
/// The bootstrap pass is deferred, so a case drives every pass itself and "nothing happened yet"
/// cannot race a pass the case did not start.
struct RulesHost {
    fixture: Fixture,
    /// `(workspace id, control scope key)` of every fixture workspace.
    scopes: Vec<(String, String)>,
    host: WorkspaceIntelligenceHost,
    // Kept alive for the whole case: dropping them ends a seam the host reads.
    _resolution: RulesModelResolutionRegistration,
    _first_pass: super::super::pauses::FirstPassDeferral,
    _cursor_pause: Option<super::super::pauses::Registration>,
}

/// Boots one host over the given workspace ids under the stated control and resolution facts.
async fn boot(
    workspaces: &[&str],
    enabled: bool,
    reference: Option<&str>,
    resolution: WorkspaceModelResolution,
) -> RulesHost {
    boot_with_pause(workspaces, enabled, reference, resolution, None).await
}

/// The same, with one pause installed in the cursor stage's observation window.
async fn boot_with_pause(
    workspaces: &[&str],
    enabled: bool,
    reference: Option<&str>,
    resolution: WorkspaceModelResolution,
    cursor_stage_pause: Option<HostPause>,
) -> RulesHost {
    let fixture = Fixture::new().await;
    let records: Vec<Value> = workspaces
        .iter()
        .map(|id| local_record(&fixture, id, id))
        .collect();
    fixture.publish(records).await;
    let host_id = fixture.anchor().await;
    let mut scopes = Vec::new();
    for id in workspaces {
        let scope = fixture.scope(&host_id, id);
        let binding = fixture.binding(&host_id, id).await;
        fixture
            .seed_control(&scope, enabled, Some(Fixture::bound_policy(&binding)))
            .await;
        if let Some(reference) = reference {
            seed_model_ref(&fixture, &scope, reference).await;
        }
        scopes.push(((*id).to_owned(), scope));
    }
    let resolution = install_rules_model_resolution_for_tests(&fixture.paths, resolution);
    let cursor_pause = cursor_stage_pause.map(|pause| {
        super::super::pauses::register(
            fixture.paths.user_root_dir(),
            super::super::pauses::PausePoint::AfterCursorObserve,
            pause,
        )
    });
    let first_pass = super::super::pauses::defer_first_pass(fixture.paths.user_root_dir());
    let host = WorkspaceIntelligenceHost::bootstrap_with_options(
        Arc::clone(&fixture.paths),
        source(),
        WorkspaceIntelligenceHostSurface::Desktop,
        RuntimeDeployment::Embedded,
        options(sleeping()),
    )
    .await;
    RulesHost {
        fixture,
        scopes,
        host,
        _resolution: resolution,
        _first_pass: first_pass,
        _cursor_pause: cursor_pause,
    }
}

impl RulesHost {
    /// The control scope key of one fixture workspace.
    fn scope(&self, workspace_id: &str) -> &str {
        self.scopes
            .iter()
            .find(|(id, _)| id == workspace_id)
            .map(|(_, scope)| scope.as_str())
            .expect("the fixture knows this workspace")
    }

    /// The workspace root the registry recorded for one fixture workspace.
    fn workspace_root(&self, workspace_id: &str) -> PathBuf {
        self.fixture.dir.path().join(workspace_id)
    }

    /// Runs one evaluation pass and waits for it to finish.
    async fn run_pass(&self) {
        self.host.evaluate_for_tests().await;
    }

    /// The last rules run this host performed for one workspace.
    fn report(&self, workspace_id: &str) -> RulesStageReport {
        self.host
            .rules_stage_report_for_tests(self.scope(workspace_id))
            .expect("the stage ran for this scope")
    }

    /// The raw opaque cursor of one scope, when the partition holds one.
    fn recorded(&self, workspace_id: &str) -> Option<String> {
        WorkspaceIntelligenceCognitionStore::new(self.fixture.cognition_dir())
            .read(self.scope(workspace_id))
            .unwrap()
            .and_then(|state| state.cursor)
    }

    /// The last rules run of one workspace, when the pass published its scope at all.
    fn maybe_report(&self, workspace_id: &str) -> Option<RulesStageReport> {
        self.host
            .rules_stage_report_for_tests(self.scope(workspace_id))
    }

    /// Flips the enable switch, which advances the control generation.
    async fn set_enabled(&self, workspace_id: &str, enabled: bool) {
        let scope = self.scope(workspace_id);
        let generation = self.fixture.control_generation(scope).await;
        self.fixture
            .control()
            .update(
                scope,
                ControlGenerationExpectation::Exactly(generation),
                WorkspaceIntelligenceControlPatch {
                    enabled: ControlFieldUpdate::Set(enabled),
                    ..Default::default()
                },
            )
            .await
            .expect("the owner update is applied");
    }
}

/// Asserts that the scope's opaque cursor carries no entry of the rules stage.
///
/// The Session snapshot stage writes its own entry into the same column, so "the rules stage
/// wrote nothing" is a property of the entries and not of the column being empty.
fn assert_no_rules_entry(host: &RulesHost, workspace_id: &str) {
    let raw = host.recorded(workspace_id);
    assert!(
        !raw.as_deref().unwrap_or_default().contains("rules_prompt"),
        "{workspace_id} must carry no rules-stage entry: {raw:?}"
    );
}

/// Asserts that one run answered the unwired-trigger notice and nothing else.
///
/// The assertion is on the stable code, not on an enum variant name: the implementation package
/// renames the variant together with the semantics, while the code is the observable contract.
fn assert_unwired_notice(report: &RulesStageReport, what: &str) {
    assert_eq!(report.code(), SCAN_TRIGGER_UNWIRED, "{what}");
}

#[tokio::test]
async fn an_eligible_scope_is_not_scanned_without_a_wired_trigger() {
    // Blocks the regression where the periodic evaluation pass starts scanning on its own. Only
    // a trigger that froze an interval may hand work to the stage, so an eligible scope must
    // answer the unwired notice, create no sidecar file, read no turn and leave the existing
    // Session cursor alone.
    let host = boot(
        &["workspace-a"],
        true,
        Some(REFERENCE),
        WorkspaceModelResolution::Resolved,
    )
    .await;

    // The first pass is the warm-up: the claim, the anchor and the Session snapshot cursor all
    // write on it, so the steady state this case compares against starts after it.
    host.run_pass().await;
    assert_unwired_notice(&host.report("workspace-a"), "an eligible scope is not scanned");
    let files_after_warm_up = files_under(&host.fixture.paths.user_root_dir());
    let cursor_after_warm_up = host.recorded("workspace-a");

    for _ in 0..3 {
        host.run_pass().await;
        assert_unwired_notice(
            &host.report("workspace-a"),
            "every later pass answers the same notice",
        );
    }

    assert_eq!(
        files_under(&host.fixture.paths.user_root_dir()),
        files_after_warm_up,
        "no pass creates a sidecar record, a sidecar directory or any other new path"
    );
    assert_eq!(
        host.recorded("workspace-a"),
        cursor_after_warm_up,
        "the existing Session cursor never moves for a rule scan"
    );
    assert_no_rules_entry(&host, "workspace-a");
}

#[tokio::test]
async fn a_steady_unwired_notice_is_reported_once_per_scope() {
    // Blocks the regression where the unwired notice logs on every evaluation pass. At the
    // standby floor that is a line every 250 ms per scope, forever, which buries every real
    // diagnostic. The stage warns only when the report is not a repeat of the outcome recorded
    // before it, so this test pins that flag across four passes of one scope instead of reading
    // a log sink.
    let host = boot(
        &["workspace-a"],
        true,
        Some(REFERENCE),
        WorkspaceModelResolution::Resolved,
    )
    .await;

    host.run_pass().await;
    let first = host.report("workspace-a");
    assert_unwired_notice(&first, "the steady state of this build is the unwired notice");
    assert!(
        !first.repeated(),
        "the first observation of an outcome is a transition, so it is the one line reported"
    );

    for pass in 2..=4 {
        host.run_pass().await;
        let report = host.report("workspace-a");
        assert_unwired_notice(&report, "pass {pass} repeats the recorded outcome");
        assert!(
            report.repeated(),
            "pass {pass} repeats the recorded outcome, so it reports nothing"
        );
    }

    // A different outcome is a transition, and so is the return to the notice: the staging is
    // "one line per transition", not "one line per host".
    let _unresolvable = install_rules_model_resolution_for_tests(
        &host.fixture.paths,
        WorkspaceModelResolution::Unresolvable,
    );
    host.run_pass().await;
    let moved = host.report("workspace-a");
    assert_eq!(moved.outcome(), Some(RulesStageOutcome::ModelUnresolvable));
    assert!(!moved.repeated(), "a new outcome is reported");

    let _resolved = install_rules_model_resolution_for_tests(
        &host.fixture.paths,
        WorkspaceModelResolution::Resolved,
    );
    host.run_pass().await;
    let back = host.report("workspace-a");
    assert_unwired_notice(&back, "the return to the notice is a transition too");
    assert!(!back.repeated(), "the return to the notice is a transition too");
}

#[tokio::test]
async fn a_reader_failure_never_replaces_the_unwired_notice() {
    // Blocks the regression where a read the stage does not act on decides the stage's answer. The
    // decoy is a Session root any reader would have to fail on: it is a file where the root has to
    // be a directory. The bounded read of the transition pass fails on it and says so, and the
    // outcome is still this build's own notice - the stage never reports a reader's code as its
    // own, and never writes into the storage it could not read.
    let host = boot(
        &["workspace-a"],
        true,
        Some(REFERENCE),
        WorkspaceModelResolution::Resolved,
    )
    .await;
    let sessions_root = host
        .fixture
        .paths
        .project_sessions_dir(&host.workspace_root("workspace-a"));
    std::fs::create_dir_all(sessions_root.parent().expect("the root has a parent"))
        .expect("the fixture Session parent exists");
    std::fs::write(&sessions_root, b"not a directory").expect("the decoy is written");
    let decoy = std::fs::read(&sessions_root).expect("the decoy reads");

    host.run_pass().await;

    let report = host.report("workspace-a");
    assert_unwired_notice(
        &report,
        "the notice is the stage's own answer, whatever the reader could not read",
    );
    assert_ne!(
        report.answer_read_code(),
        "none",
        "the reader's failure is reported beside the notice, not instead of it"
    );
    assert_eq!(
        report.answers_available(),
        0,
        "a reader that could not list a Session offers nothing"
    );
    assert_eq!(
        std::fs::read(&sessions_root).expect("the decoy survives"),
        decoy,
        "the stage writes nothing into the Session storage"
    );
}

#[tokio::test]
async fn a_disabled_scope_never_reaches_the_stage() {
    // Blocks the regression where a disabled scope is admitted at all: the pass publishes no
    // claim for it, so the stage never runs, reports nothing and writes nothing.
    let host = boot(
        &["workspace-a"],
        false,
        Some(REFERENCE),
        WorkspaceModelResolution::Resolved,
    )
    .await;

    host.run_pass().await;

    assert_eq!(
        host.maybe_report("workspace-a"),
        None,
        "a scope the pass did not publish never reaches the stage"
    );
    assert_no_rules_entry(&host, "workspace-a");
}

#[tokio::test]
async fn a_scope_disabled_after_publication_answers_scope_off() {
    // Blocks the regression where the stage trusts the enable switch it saw at claim time. The
    // switch is flipped after the claim was published and before the stage runs, which is the
    // only way the stage's own re-read can disagree with the claim.
    let (pause, mut entered) = HostPause::new();
    let host = boot_with_pause(
        &["workspace-a"],
        true,
        Some(REFERENCE),
        WorkspaceModelResolution::Resolved,
        Some(pause.clone()),
    )
    .await;
    let pass = tokio::spawn({
        let handle = host.host.clone();
        async move { handle.evaluate_for_tests().await }
    });
    tokio::time::timeout(DEADLINE, entered.recv())
        .await
        .expect("the pass reaches the cursor observation window")
        .expect("the pause announces itself");
    host.set_enabled("workspace-a", false).await;
    pause.release();
    pass.await.expect("the pass finishes");

    let report = host.report("workspace-a");
    assert_eq!(report.outcome(), Some(RulesStageOutcome::ScopeOff));
    assert_eq!(report.code(), "rules_scope_off");
    assert_no_rules_entry(&host, "workspace-a");
}

#[tokio::test]
async fn a_baseline_scope_answers_baseline_tier() {
    // Blocks the regression where a scope without a model reference is treated as eligible and
    // reaches the gate, which would hide the real reason it cannot learn.
    let host = boot(&["workspace-a"], true, None, WorkspaceModelResolution::Resolved).await;

    host.run_pass().await;

    let report = host.report("workspace-a");
    assert_eq!(report.outcome(), Some(RulesStageOutcome::BaselineTier));
    assert_eq!(report.code(), "rules_mode_baseline");
    assert_no_rules_entry(&host, "workspace-a");
}

#[tokio::test]
async fn an_unresolvable_reference_answers_model_unresolvable() {
    // Blocks the regression where a reference that no longer resolves is treated as eligible:
    // the tier admission has to answer before the gate does.
    let host = boot(
        &["workspace-a"],
        true,
        Some(REFERENCE),
        WorkspaceModelResolution::Unresolvable,
    )
    .await;

    host.run_pass().await;

    let report = host.report("workspace-a");
    assert_eq!(report.outcome(), Some(RulesStageOutcome::ModelUnresolvable));
    assert_eq!(report.code(), "rules_model_unresolvable");
    assert_no_rules_entry(&host, "workspace-a");
}

#[tokio::test]
async fn a_persisted_eligible_turn_is_neither_marked_scanned_nor_dropped() {
    // Blocks the regression where the unwired state is implemented by consuming or by recording
    // the input: an item no trigger handed to the stage must stay byte-identical on disk and be
    // offered again by the next trigger, never silently marked as done.
    let host = boot(
        &["workspace-a"],
        true,
        Some(REFERENCE),
        WorkspaceModelResolution::Resolved,
    )
    .await;
    let sessions_root = host
        .fixture
        .paths
        .project_sessions_dir(&host.workspace_root("workspace-a"));
    write_real_session(
        &sessions_root,
        "session-a",
        "workspace-a",
        &[eligible_turn("session-a", 0, 1_000, "a real prompt")],
    )
    .await;
    let before = tree_digest(&sessions_root);

    host.run_pass().await;
    let first_cursor = host.recorded("workspace-a");
    assert_unwired_notice(&host.report("workspace-a"), "the scan does not start on its own");

    host.run_pass().await;
    assert_unwired_notice(
        &host.report("workspace-a"),
        "the input is still pending, so the next pass answers the same notice",
    );
    assert_eq!(
        tree_digest(&sessions_root),
        before,
        "no disposition of this stage is written into the Session storage"
    );
    assert_eq!(
        host.recorded("workspace-a"),
        first_cursor,
        "no cursor advances past input the stage never scanned"
    );
}

#[tokio::test]
async fn two_scopes_each_answer_their_own_unwired_notice() {
    // Blocks the regression where one scope's run answers for another, or one scope's notice
    // keeps a second scope from being admitted at all.
    let host = boot(
        &["workspace-a", "workspace-b"],
        true,
        Some(REFERENCE),
        WorkspaceModelResolution::Resolved,
    )
    .await;

    host.run_pass().await;

    for workspace_id in ["workspace-a", "workspace-b"] {
        assert_unwired_notice(&host.report(workspace_id), workspace_id);
        assert_no_rules_entry(&host, workspace_id);
    }
}

#[tokio::test]
async fn the_stage_reads_answers_only_for_an_authorised_scope() {
    // Blocks reading a scope's answers before the admission chain admitted it, and blocks a scope
    // that is not intelligent from opening the answer store at all. The intelligent scope reports
    // what it can see; the baseline scope in the same user root reports nothing, even though that
    // root already holds another scope's answer document; the disabled scope never reaches the
    // stage and creates no answer directory.
    let host = boot(
        &["workspace-a", "workspace-c"],
        true,
        Some(REFERENCE),
        WorkspaceModelResolution::Resolved,
    )
    .await;
    let sessions_root = host
        .fixture
        .paths
        .project_sessions_dir(&host.workspace_root("workspace-a"));
    write_real_session(
        &sessions_root,
        "session-a",
        "workspace-a",
        &[eligible_turn("session-a", 0, 1_000, "a real prompt")],
    )
    .await;
    seed_answer(&host, "workspace-a", "session-a", "a typed answer").await;
    // The second scope keeps the enable switch but loses its reference: it is baseline.
    clear_model_ref(&host.fixture, host.scope("workspace-c")).await;
    // The first pass is the warm-up: the claim, the anchor and the Session snapshot cursor all
    // write on it, so the steady state this case compares against starts after it. It is also the
    // pass that reads the scope's own answers: the answer read runs on an outcome transition, and
    // every later pass of the same outcome reads nothing.
    host.run_pass().await;
    let transition = host.report("workspace-a");
    assert_eq!(
        transition.answers_available(),
        1,
        "the transition pass reports the answer this scope can see"
    );
    assert_eq!(transition.answers_excluded(), 0);
    assert_eq!(transition.answers_deferred(), 0);
    assert_eq!(transition.answer_read_code(), "none");
    let documents_before = answer_documents(&host.fixture.paths);
    let files_before = files_under(&host.fixture.paths.user_root_dir());

    host.run_pass().await;

    let intelligent = host.report("workspace-a");
    assert_unwired_notice(&intelligent, "the trigger is still unwired");
    assert!(
        intelligent.repeated(),
        "the second pass repeats the recorded outcome"
    );
    assert_eq!(
        (
            intelligent.answers_available(),
            intelligent.answers_excluded(),
            intelligent.answers_deferred()
        ),
        (0, 0, 0),
        "a pass that repeats the notice reads no answer at all"
    );
    assert_eq!(intelligent.answer_read_code(), "none");

    let baseline = host.report("workspace-c");
    assert_eq!(baseline.outcome(), Some(RulesStageOutcome::BaselineTier));
    assert_eq!(
        (
            baseline.answers_available(),
            baseline.answers_excluded(),
            baseline.answers_deferred()
        ),
        (0, 0, 0),
        "a baseline scope reads no answer, even with a store in the same root"
    );
    assert_eq!(
        answer_documents(&host.fixture.paths),
        documents_before,
        "no scope created a second answer document"
    );
    assert_eq!(
        files_under(&host.fixture.paths.user_root_dir()),
        files_before,
        "the pass created no path at all"
    );

    let off = boot(
        &["workspace-b"],
        false,
        Some(REFERENCE),
        WorkspaceModelResolution::Resolved,
    )
    .await;
    let off_files = files_under(&off.fixture.paths.user_root_dir());
    off.run_pass().await;
    assert_eq!(
        off.maybe_report("workspace-b"),
        None,
        "a disabled scope is never published, so the stage never runs for it"
    );
    assert!(
        !off.fixture
            .paths
            .workspace_intelligence_dir()
            .join(ANSWERS_DIRECTORY)
            .exists(),
        "an off scope never creates the answer store"
    );
    assert_eq!(
        files_under(&off.fixture.paths.user_root_dir()),
        off_files,
        "an off scope creates no path at all"
    );
}

#[tokio::test]
async fn a_store_read_failure_is_reported_and_nothing_advances() {
    // Blocks a torn answer document becoming a panic, a repair or a silent zero: the class is
    // reported, the document keeps its bytes and no cursor moves.
    let host = boot(
        &["workspace-a"],
        true,
        Some(REFERENCE),
        WorkspaceModelResolution::Resolved,
    )
    .await;
    let sessions_root = host
        .fixture
        .paths
        .project_sessions_dir(&host.workspace_root("workspace-a"));
    write_real_session(
        &sessions_root,
        "session-a",
        "workspace-a",
        &[eligible_turn("session-a", 0, 1_000, "a real prompt")],
    )
    .await;
    seed_answer(&host, "workspace-a", "session-a", "a typed answer").await;
    // The document is torn before the first pass, because the answer read runs on an outcome
    // transition only: this is the pass that reports the failure. The cursor the case holds fixed
    // is captured after it, so the repeat below cannot be confused with a first pass that
    // legitimately writes one.
    let document = answer_documents(&host.fixture.paths)
        .into_iter()
        .next()
        .expect("the fixture stored one answer document");
    std::fs::write(&document, b"{ not a document").expect("the torn document is written");
    let torn = std::fs::read(&document).expect("the torn document reads");
    host.run_pass().await;
    let transition = host.report("workspace-a");
    assert_unwired_notice(&transition, "a store failure does not change the outcome");
    assert_ne!(
        transition.answer_read_code(),
        "none",
        "the failure class is reported by the pass that reads"
    );
    assert_eq!(
        (transition.answers_available(), transition.answers_excluded()),
        (0, 0),
        "an unreadable store offers nothing"
    );
    let cursor_before = host.recorded("workspace-a");

    host.run_pass().await;

    let report = host.report("workspace-a");
    assert_unwired_notice(&report, "a store failure does not change the outcome");
    assert!(
        report.repeated(),
        "the second pass repeats the notice, so it reads nothing"
    );
    assert_eq!(
        (report.answers_available(), report.answers_excluded()),
        (0, 0),
        "a pass that reads nothing offers nothing"
    );
    assert_eq!(
        std::fs::read(&document).expect("the torn document survives"),
        torn,
        "a read never repairs, truncates or rewrites the document it could not read"
    );
    assert_eq!(
        host.recorded("workspace-a"),
        cursor_before,
        "nothing advances past input nobody generated from"
    );
}

#[tokio::test]
async fn the_stage_still_refuses_trigger_unwired_and_calls_no_model() {
    // Blocks the answer read being turned into a generation: the counts are reported, the outcome
    // stays the unwired refusal, and the stage keeps no name for a model call.
    let host = boot(
        &["workspace-a"],
        true,
        Some(REFERENCE),
        WorkspaceModelResolution::Resolved,
    )
    .await;
    let sessions_root = host
        .fixture
        .paths
        .project_sessions_dir(&host.workspace_root("workspace-a"));
    write_real_session(
        &sessions_root,
        "session-a",
        "workspace-a",
        &[eligible_turn("session-a", 0, 1_000, "a real prompt")],
    )
    .await;
    seed_answer(&host, "workspace-a", "session-a", "a typed answer").await;

    host.run_pass().await;

    let report = host.report("workspace-a");
    assert_eq!(report.outcome(), Some(RulesStageOutcome::TriggerUnwired));
    assert_eq!(report.code(), SCAN_TRIGGER_UNWIRED);
    assert!(
        report.answers_available() > 0,
        "the read happened, and generation still does not"
    );
    assert_no_rules_entry(&host, "workspace-a");
}

#[tokio::test]
async fn an_unwired_stage_does_not_touch_the_answer_store() {
    // Blocks the standby pass reading the whole answer half of every eligible scope and then
    // refusing anyway. The read belongs to an outcome transition - the first observation of a
    // scope, and any pass whose outcome differs from the one recorded before it - so it happens
    // once per scope here and never again: the transition pass reports the answer it can see, and
    // every pass that repeats the notice reads nothing at all.
    //
    // The observer is a torn answer document: a read would report its failure class, so `none`
    // after the tear is proof the store was not opened.
    let host = boot(
        &["workspace-a"],
        true,
        Some(REFERENCE),
        WorkspaceModelResolution::Resolved,
    )
    .await;
    let sessions_root = host
        .fixture
        .paths
        .project_sessions_dir(&host.workspace_root("workspace-a"));
    write_real_session(
        &sessions_root,
        "session-a",
        "workspace-a",
        &[eligible_turn("session-a", 0, 1_000, "a real prompt")],
    )
    .await;
    seed_answer(&host, "workspace-a", "session-a", "a typed answer").await;

    host.run_pass().await;
    let transition = host.report("workspace-a");
    assert_unwired_notice(&transition, "the outcome is still the unwired notice");
    assert!(
        !transition.repeated(),
        "the first observation of a scope is a transition"
    );
    assert_eq!(
        transition.answers_available(),
        1,
        "the transition pass does read the scope's answers once"
    );
    assert_eq!(transition.answer_read_code(), "none");

    let document = answer_documents(&host.fixture.paths)
        .into_iter()
        .next()
        .expect("the fixture stored one answer document");
    std::fs::write(&document, b"{ not a document").expect("the torn document is written");
    let torn = std::fs::read(&document).expect("the torn document reads");

    for pass in 2..=3 {
        host.run_pass().await;
        let report = host.report("workspace-a");
        assert_unwired_notice(&report, &format!("pass {pass} repeats the notice"));
        assert!(
            report.repeated(),
            "pass {pass} repeats the recorded outcome, so it is not a transition"
        );
        assert_eq!(
            report.answer_read_code(),
            "none",
            "pass {pass}: a read would have reported the torn document's failure class"
        );
        assert_eq!(
            report.answers_available(),
            0,
            "pass {pass} reports no answer, because it read none"
        );
    }
    assert_eq!(
        std::fs::read(&document).expect("the torn document survives"),
        torn,
        "a skipped read never repairs, truncates or rewrites the document"
    );
}

#[test]
fn the_stage_names_no_model_no_prompt_and_no_cursor_write() {
    // Blocks the regression where a model call, a prompt build or a cursor write is wired into the
    // periodic stage. The reader half is authorised: the stage lists this scope's own Sessions and
    // reads their stored answers, and that read is the only input path. Everything above it - the
    // generator, the prompt, the output validation and the cursor write - must stay unnamed until a
    // trigger hands a frozen interval to the stage.
    let source = include_str!("../compiled/rules.rs");
    for forbidden in [
        "RulesCandidateGenerator",
        "ExplicitWorkspaceModelGenerator",
        "RulesPrompt",
        "build_batch",
        "build_rules_prompt",
        "validate_rules_output",
        "advance_cursor",
        "CursorRecord",
        "SourceMarker",
        "rules_prompt",
        "send_message",
        "send_rules_request",
        "acquire_explicit_rules_model",
        "get_client",
        "get_global_ai_client_factory",
    ] {
        assert!(
            !source.contains(forbidden),
            "the periodic stage must not name `{forbidden}`"
        );
    }
    assert!(
        source.contains("read_scope_answers"),
        "the answer read is the stage's only input path"
    );
}
