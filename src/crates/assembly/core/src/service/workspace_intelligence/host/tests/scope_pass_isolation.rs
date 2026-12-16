//! The scope-keyed exclusive pass: what one workspace's pass may block, and what it may not.
//!
//! Every case drives the real host, the real control store, the real sidecar, the real candidate
//! store and the real app facade, and parks one real pass inside its model call with a generator
//! that answers only when the case releases it. The only seam is that generator, which is the
//! pass's own port: no case reaches a network, a model or a configuration service.
//!
//! What these cases state is the fence's blast radius. A pass is registered per canonical
//! workspace scope, so one workspace's generation may not hold another workspace's work hostage -
//! not its scan, not its learning reset, not its model selection, not its human rule, not the
//! evaluation that settles its switch - while everything the fence existed for stays excluded
//! inside one scope: a second pass of the same scope, a reset of the same scope, and the settings
//! writes of the same scope.
//!
//! No case records or prints a prompt, a rule text, a credential or a session body: the fixtures
//! carry synthetic ids and one synthetic prompt, the generator ignores the prompt it is given, and
//! every assertion is a stable code or a stored fact.
use super::*;

use super::super::compiled::{
    install_rules_model_resolution_for_tests, RulesModelResolutionRegistration,
};
use super::super::HOST_STOPPING_CODE;
use crate::service::config::types::{AIConfig, AIModelConfig};
use crate::service::workspace_intelligence::app::{
    MODEL_SELECTION_BOUND_CODE, MODEL_SELECTION_CLEARED_CODE, RULE_ADDED_CODE,
};
use crate::service::workspace_intelligence::mode::WorkspaceModelResolution;
use crate::service::workspace_intelligence::rescan::SCOPE_BUSY_CODE;
use crate::service::workspace_intelligence::rules_candidates::RulesGenerationRaw;
use crate::service::workspace_intelligence::rules_dedup::{
    DedupError as RulesDedupError, DedupRequest, DedupVerdicts, RulesSemanticDedup,
};
use crate::service::workspace_intelligence::rules_pass::{
    pending_candidates, scan_rules_once_with_deadline, RulesGenerator, RulesGeneratorError,
    ScanReport, SCAN_NO_CANDIDATES_CODE,
};
use crate::service::workspace_intelligence::rules_request::RulesPrompt;
use openbitfun_core_types::user_message_provenance::{
    UserMessageProvenance, UserMessageSubmissionKind,
    CURRENT_USER_MESSAGE_PROVENANCE_SCHEMA_VERSION, USER_MESSAGE_PROVENANCE_METADATA_KEY,
};
use openbitfun_services_core::session::{
    DialogTurnData, DialogTurnKind, SessionMetadata, SessionStorageLayout, SessionTurnCatalog,
    SessionTurnCatalogEntry, TurnStatus, UserMessageData,
};
use openbitfun_services_core::workspace_intelligence_rules_candidate_store::{
    DedupIncrement, DedupVerdict,
};
use openbitfun_services_core::workspace_intelligence_rules_sidecar::{
    RulesSidecarSnapshot, RulesSidecarStore, RULES_SIDECAR_SCHEMA_VERSION,
};
use std::sync::atomic::{AtomicUsize, Ordering};

/// The workspace whose pass the cases park inside its model call.
const WORKSPACE_A: &str = "workspace-a";
/// The workspace whose work must not wait behind that pass.
const WORKSPACE_B: &str = "workspace-b";
/// The Session the parked workspace's pass reads.
const SESSION_A: &str = "session-a";
/// The Session the other workspace's pass reads.
const SESSION_B: &str = "session-b";
/// The model reference both fixtures store.
const REFERENCE_A: &str = "workspace-model-a";
/// A second model reference, for the select and rebind steps.
const REFERENCE_B: &str = "workspace-model-b";
/// The candidate schema tag a valid reply carries.
const CANDIDATE_SCHEMA: &str = "rules_generation_candidates_v1";
/// How long a parked generation may wait before the pass's own deadline answers.
const GENERATION_BUDGET: Duration = Duration::from_secs(30);

/// One persisted user dialog turn a direct desktop-UI submission produced.
fn turn(session_id: &str, index: usize, text: &str) -> DialogTurnData {
    let provenance = UserMessageProvenance {
        schema_version: CURRENT_USER_MESSAGE_PROVENANCE_SCHEMA_VERSION,
        kind: UserMessageSubmissionKind::DesktopUi,
    };
    let timestamp = 1_000 + index as u64;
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
            metadata: Some(json!({
                USER_MESSAGE_PROVENANCE_METADATA_KEY: provenance.encode(),
            })),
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
        recovery_epoch: Some(1),
        status: TurnStatus::Completed,
    }
}

/// A run of eligible turns of one Session, indices `0..count`.
fn turns_of(session_id: &str, count: usize) -> Vec<DialogTurnData> {
    (0..count)
        .map(|index| turn(session_id, index, &format!("prompt {index}")))
        .collect()
}

/// Writes one fully attributable Session through the owner's own metadata store.
async fn write_session(root: &Path, session_id: &str, workspace_id: &str, turns: &[DialogTurnData]) {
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

    let stored: Vec<usize> = turns.iter().map(|turn| turn.turn_index).collect();
    let document = SessionTurnCatalog {
        schema_version: 1,
        session_id: session_id.to_owned(),
        revision: "rev-1".to_owned(),
        total_turn_count: stored.len(),
        complete: true,
        entries: stored
            .iter()
            .enumerate()
            .map(|(ordinal, storage_turn_index)| SessionTurnCatalogEntry {
                ordinal,
                storage_turn_index: *storage_turn_index,
                turn_id: Some(format!("{session_id}-turn-{storage_turn_index}")),
                preview: None,
                preview_truncated: false,
                capsule_preview: None,
            })
            .collect(),
    };
    std::fs::write(
        layout.turn_catalog_path(session_id),
        serde_json::to_vec(&document).expect("the fixture turn catalog serializes"),
    )
    .expect("write the fixture turn catalog");
    for turn in turns {
        let path = layout.turn_path(session_id, turn.turn_index);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("the fixture turns directory");
        }
        std::fs::write(path, serde_json::to_vec(turn).expect("the fixture turn serializes"))
            .expect("write the fixture turn");
    }
}

/// A valid reply with no rule at all: a legal zero-candidate batch that still settles its input.
fn empty_reply() -> String {
    json!({ "schema": CANDIDATE_SCHEMA, "rules": [] }).to_string()
}

/// One enabled model of a stated library, so a selection never reads a configuration service.
fn model(id: &str) -> AIModelConfig {
    AIModelConfig {
        id: id.to_owned(),
        name: id.to_owned(),
        enabled: true,
        ..Default::default()
    }
}

/// The library a selection is decided against.
fn library(ids: &[&str]) -> AIConfig {
    AIConfig {
        models: ids.iter().copied().map(model).collect(),
        ..Default::default()
    }
}

/// A generator that answers only when the case releases it, so a pass can be parked inside its
/// model call while it still holds its scope's registration.
///
/// It reads no global state, opens no socket and ignores the prompt it is given, so nothing it
/// sees can reach an assertion or a log line.
struct BlockingGenerator {
    entered: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
    reply: String,
    calls: AtomicUsize,
}

impl BlockingGenerator {
    fn new(reply: impl Into<String>) -> Arc<Self> {
        Arc::new(Self {
            entered: Arc::new(tokio::sync::Notify::new()),
            release: Arc::new(tokio::sync::Notify::new()),
            reply: reply.into(),
            calls: AtomicUsize::new(0),
        })
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }

    /// Lets the parked generation answer.
    fn release(&self) {
        self.release.notify_one();
    }
}

#[async_trait::async_trait]
impl RulesGenerator for BlockingGenerator {
    async fn generate(
        &self,
        _prompt: RulesPrompt,
    ) -> Result<RulesGenerationRaw, RulesGeneratorError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.entered.notify_one();
        self.release.notified().await;
        Ok(RulesGenerationRaw {
            raw_text: self.reply.clone(),
        })
    }
}

/// A generator that answers at once with the reply it holds, for a workspace whose pass must run
/// to its own report while another workspace's pass is parked.
///
/// It reads no global state, opens no socket and ignores the prompt it is given.
struct AnsweringGenerator {
    reply: String,
    calls: AtomicUsize,
}

impl AnsweringGenerator {
    fn new(reply: impl Into<String>) -> Arc<Self> {
        Arc::new(Self {
            reply: reply.into(),
            calls: AtomicUsize::new(0),
        })
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

#[async_trait::async_trait]
impl RulesGenerator for AnsweringGenerator {
    async fn generate(
        &self,
        _prompt: RulesPrompt,
    ) -> Result<RulesGenerationRaw, RulesGeneratorError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(RulesGenerationRaw {
            raw_text: self.reply.clone(),
        })
    }
}

/// The classifier every case uses: every proposal is unique.
struct AllUnique;

#[async_trait::async_trait]
impl RulesSemanticDedup for AllUnique {
    async fn classify(&self, request: DedupRequest) -> Result<DedupVerdicts, RulesDedupError> {
        Ok(DedupVerdicts {
            increments: request
                .candidates
                .iter()
                .map(|rule| DedupIncrement {
                    candidate_id: rule.candidate_id.clone(),
                    verdict: DedupVerdict::Unique,
                })
                .collect(),
        })
    }
}

/// One host over one temporary user root, its two enabled scopes and the Session storage of both.
struct TwoScopes {
    fixture: Fixture,
    host: WorkspaceIntelligenceHost,
    scope_a: String,
    scope_b: String,
    sessions_root_a: PathBuf,
    sessions_root_b: PathBuf,
    // Kept alive for the whole case: dropping it ends a seam the host reads.
    _resolution: RulesModelResolutionRegistration,
}

/// Stores the model reference a scope binds, without touching its enable switch.
async fn seed_model_ref(fixture: &Fixture, scope: &str, reference: &str) {
    let generation = fixture
        .control()
        .read(scope)
        .await
        .expect("the control record reads")
        .expect("the control record exists")
        .control_generation;
    fixture
        .control()
        .update(
            scope,
            ControlGenerationExpectation::Exactly(generation),
            WorkspaceIntelligenceControlPatch {
                model_ref: ControlFieldUpdate::Set(reference.to_owned()),
                ..Default::default()
            },
        )
        .await
        .expect("the reference is stored");
}

/// Publishes two workspaces, mints the anchor and seeds both control records and both model
/// references. It runs no host, so a case that must install a pause before bootstrap can seed
/// first and boot second.
async fn seed_pair(fixture: &Fixture) -> (String, String) {
    fixture
        .publish(vec![
            local_record(fixture, WORKSPACE_A, WORKSPACE_A),
            local_record(fixture, WORKSPACE_B, WORKSPACE_B),
        ])
        .await;
    let host_id = fixture.anchor().await;
    let scope_a = fixture.scope(&host_id, WORKSPACE_A);
    let scope_b = fixture.scope(&host_id, WORKSPACE_B);
    let binding_a = fixture.binding(&host_id, WORKSPACE_A).await;
    let binding_b = fixture.binding(&host_id, WORKSPACE_B).await;
    fixture
        .seed_control(&scope_a, true, Some(Fixture::bound_policy(&binding_a)))
        .await;
    fixture
        .seed_control(&scope_b, true, Some(Fixture::bound_policy(&binding_b)))
        .await;
    seed_model_ref(fixture, &scope_a, REFERENCE_A).await;
    seed_model_ref(fixture, &scope_b, REFERENCE_A).await;
    (scope_a, scope_b)
}

/// Boots one host that owns two enabled, model-bound scopes, each with two eligible turns.
async fn boot() -> TwoScopes {
    let fixture = Fixture::new().await;
    let (scope_a, scope_b) = seed_pair(&fixture).await;
    let resolution = install_rules_model_resolution_for_tests(
        &fixture.paths,
        WorkspaceModelResolution::Resolved,
    );
    let host = WorkspaceIntelligenceHost::bootstrap_with_options(
        Arc::clone(&fixture.paths),
        source(),
        WorkspaceIntelligenceHostSurface::Desktop,
        RuntimeDeployment::Embedded,
        options(sleeping()),
    )
    .await;
    let sessions_root_a = fixture
        .paths
        .project_sessions_dir(&fixture.dir.path().join(WORKSPACE_A));
    let sessions_root_b = fixture
        .paths
        .project_sessions_dir(&fixture.dir.path().join(WORKSPACE_B));
    write_session(&sessions_root_a, SESSION_A, WORKSPACE_A, &turns_of(SESSION_A, 2)).await;
    write_session(&sessions_root_b, SESSION_B, WORKSPACE_B, &turns_of(SESSION_B, 2)).await;
    TwoScopes {
        fixture,
        host,
        scope_a,
        scope_b,
        sessions_root_a,
        sessions_root_b,
        _resolution: resolution,
    }
}

impl TwoScopes {
    /// The rules sidecar snapshot one scope holds, when the store holds one.
    async fn sidecar(&self, scope: &str) -> Option<RulesSidecarSnapshot> {
        RulesSidecarStore::new(
            self.fixture.paths.workspace_intelligence_rules_sidecar_dir(),
            vec![RULES_SIDECAR_SCHEMA_VERSION],
        )
        .read(scope)
        .await
        .expect("the sidecar reads")
    }

    /// The settled position one scope holds for one Session.
    async fn settled(&self, scope: &str, session_id: &str) -> Option<usize> {
        self.sidecar(scope).await.and_then(|snapshot| {
            snapshot
                .sessions
                .get(session_id)
                .and_then(|cursors| cursors.settled.as_ref().map(|point| point.turn_index))
        })
    }

    /// The frozen bound one scope holds for one Session.
    async fn frozen(&self, scope: &str, session_id: &str) -> Option<usize> {
        self.sidecar(scope).await.and_then(|snapshot| {
            snapshot
                .sessions
                .get(session_id)
                .and_then(|cursors| cursors.frozen.as_ref().map(|point| point.turn_index))
        })
    }

    /// The pending candidates one scope holds.
    async fn pending(&self, scope: &str, workspace_id: &str) -> usize {
        pending_candidates(
            &self.fixture.paths.workspace_intelligence_rules_candidates_dir(),
            scope,
            workspace_id,
        )
        .await
        .expect("the pending set reads")
        .len()
    }

    /// The model reference one scope's control record stores right now.
    async fn stored_model_ref(&self, scope: &str) -> Option<String> {
        self.fixture
            .control()
            .read(scope)
            .await
            .expect("the control record reads")
            .expect("the control record exists")
            .model_ref
    }

    /// The enable switch one scope's control record stores right now.
    async fn stored_enabled(&self, scope: &str) -> Option<bool> {
        self.fixture
            .control()
            .read(scope)
            .await
            .expect("the control record reads")
            .expect("the control record exists")
            .enabled
    }
}

/// One pass of `workspace` over the fixture, awaited to its report.
async fn run_scan(
    host: &TwoScopes,
    workspace: &str,
    generator: &dyn RulesGenerator,
) -> ScanReport {
    scan_rules_once_with_deadline(
        &host.fixture.paths,
        &host.host,
        workspace,
        generator,
        &AllUnique,
        GENERATION_BUDGET,
    )
    .await
}

/// Starts one real pass of `workspace` and drives it until it is parked inside its model call.
///
/// The returned future is still pending, so the caller can drive other work of this host while
/// the pass holds its scope's registration, and then release the generation and await the report.
macro_rules! park_pass {
    ($host:expr, $workspace:expr, $generator:expr) => {{
        let mut scan = Box::pin(scan_rules_once_with_deadline(
            &($host).fixture.paths,
            &($host).host,
            $workspace,
            ($generator).as_ref(),
            &AllUnique,
            GENERATION_BUDGET,
        ));
        tokio::select! {
            report = &mut scan => panic!(
                "the pass answered before it reached its model: workspace={} code={}",
                $workspace, report.code
            ),
            _ = ($generator).entered.notified() => {}
        }
        scan
    }};
}

/// One workspace never runs two passes at once: the second one is refused without reaching a
/// model, and the parked pass keeps its scope's registration until it finishes.
///
/// This is the mutual exclusion the registration exists for, so it must survive any change to
/// what else the registration gates.
#[tokio::test]
async fn a_second_pass_of_the_same_workspace_is_refused_while_the_first_is_inside_its_generation() {
    let host = boot().await;
    let blocking = BlockingGenerator::new(empty_reply());
    let second = BlockingGenerator::new(empty_reply());

    let mut scan = park_pass!(host, WORKSPACE_A, blocking);

    let refused = run_scan(&host, WORKSPACE_A, second.as_ref()).await;

    assert_eq!(
        refused.code, SCOPE_BUSY_CODE,
        "one workspace never runs two passes at once"
    );
    assert_eq!(second.calls(), 0, "the refused pass reaches no model");

    blocking.release();
    let report = scan.await;
    assert_eq!(blocking.calls(), 1, "the parked pass generated once");
    assert_ne!(
        report.code, SCOPE_BUSY_CODE,
        "the parked pass is the one that owns its registration"
    );
}

/// Another workspace scans to its own report while a generation of this host is in flight, and
/// the parked workspace's cursors are exactly what its own pass left behind.
///
/// The user-facing answer is the point: a workspace whose model is answering must not stop
/// another workspace from learning. A fix that queues the second scan behind the first would not
/// answer this case, because the pass it waits behind may be parked for the whole budget.
#[tokio::test]
async fn another_workspace_scans_while_a_generation_is_in_flight() {
    let host = boot().await;
    let blocking = BlockingGenerator::new(empty_reply());
    let other = AnsweringGenerator::new(empty_reply());

    let mut scan = park_pass!(host, WORKSPACE_A, blocking);
    assert_eq!(
        host.frozen(&host.scope_a, SESSION_A).await,
        Some(1),
        "the parked pass froze its own bound before it generated"
    );

    let report = run_scan(&host, WORKSPACE_B, other.as_ref()).await;

    assert_ne!(
        report.code, SCOPE_BUSY_CODE,
        "another workspace's scan must not wait behind a generation"
    );
    assert_eq!(
        report.code, SCAN_NO_CANDIDATES_CODE,
        "the other workspace's pass reached its own model and answered"
    );
    assert_eq!(other.calls(), 1, "the other workspace generated once");
    assert_eq!(
        host.settled(&host.scope_b, SESSION_B).await,
        Some(1),
        "the other workspace settles its own input"
    );
    assert_eq!(
        host.frozen(&host.scope_a, SESSION_A).await,
        Some(1),
        "the parked workspace's frozen bound is untouched"
    );
    assert_eq!(
        host.settled(&host.scope_a, SESSION_A).await,
        None,
        "the parked workspace settles nothing while its own pass is parked"
    );
    assert_eq!(
        host.pending(&host.scope_a, WORKSPACE_A).await,
        0,
        "the other workspace records no candidate of the parked workspace"
    );

    blocking.release();
    let parked = scan.await;
    assert_eq!(blocking.calls(), 1, "the parked pass generated once");
    assert_ne!(
        parked.code, SCOPE_BUSY_CODE,
        "the parked pass is the one that owns its registration"
    );
    assert_eq!(
        host.settled(&host.scope_a, SESSION_A).await,
        Some(1),
        "the parked workspace settles its own input once its generation answers"
    );
}

/// Another workspace resets its own learning progress while a generation of this host is in
/// flight, and the parked workspace's frozen bound survives it.
#[tokio::test]
async fn another_workspace_resets_its_learning_progress_while_a_generation_is_in_flight() {
    let host = boot().await;
    let app = host.host.app();
    let blocking = BlockingGenerator::new(empty_reply());

    let mut scan = park_pass!(host, WORKSPACE_A, blocking);
    assert_eq!(
        host.frozen(&host.scope_a, SESSION_A).await,
        Some(1),
        "the parked pass froze its own bound before it generated"
    );

    let reset = app
        .rescan_rules(WORKSPACE_B)
        .await
        .expect("a governed workspace answers");

    assert_ne!(
        reset.code, SCOPE_BUSY_CODE,
        "another workspace's reset must not wait behind a generation"
    );
    assert!(
        matches!(reset.code.as_str(), "reset" | "already_reset"),
        "the other workspace's own reset answers its own store: code={}",
        reset.code
    );
    assert_eq!(
        host.frozen(&host.scope_a, SESSION_A).await,
        Some(1),
        "the parked workspace's frozen bound survives another workspace's reset"
    );

    blocking.release();
    let report = scan.await;
    assert_eq!(blocking.calls(), 1, "the parked pass generated once");
    assert_ne!(
        report.code, SCOPE_BUSY_CODE,
        "the parked pass is the one that owns its registration"
    );
}

/// A reset of the workspace whose pass is parked is still refused, so a reset can never discard a
/// cursor a running pass is reading.
#[tokio::test]
async fn a_reset_of_the_same_workspace_is_refused_while_its_pass_is_inside_its_generation() {
    let host = boot().await;
    let app = host.host.app();
    let blocking = BlockingGenerator::new(empty_reply());

    let mut scan = park_pass!(host, WORKSPACE_A, blocking);
    let before = host.frozen(&host.scope_a, SESSION_A).await;

    let reset = app
        .rescan_rules(WORKSPACE_A)
        .await
        .expect("a governed workspace answers");

    assert_eq!(
        reset.code, SCOPE_BUSY_CODE,
        "a reset never overlaps a pass of its own workspace"
    );
    assert_eq!(
        reset.sidecar.state, "not_attempted",
        "the refused reset touches no store"
    );
    assert_eq!(
        host.frozen(&host.scope_a, SESSION_A).await,
        before,
        "the parked pass's bound is exactly as it was"
    );

    blocking.release();
    let report = scan.await;
    assert_eq!(blocking.calls(), 1, "the parked pass generated once");
    assert_ne!(
        report.code, SCOPE_BUSY_CODE,
        "the parked pass is the one that owns its registration"
    );
}

/// Another workspace selects, rebinds and clears its governance model while a generation of this
/// host is in flight.
///
/// A human who changes a model while another workspace is generating must see the change land,
/// not a refusal that lasts as long as the generation.
#[tokio::test]
async fn another_workspace_selects_rebinds_and_clears_its_model_while_a_generation_is_in_flight() {
    let host = boot().await;
    let app = host.host.app();
    let library = library(&[REFERENCE_A, REFERENCE_B]);
    let blocking = BlockingGenerator::new(empty_reply());

    let mut scan = park_pass!(host, WORKSPACE_A, blocking);

    let selected = app
        .set_workspace_model_with_library(WORKSPACE_B, REFERENCE_B, Some(&library))
        .await
        .expect("a governed workspace answers");
    assert_eq!(
        selected.code, MODEL_SELECTION_BOUND_CODE,
        "a model selection of another workspace must not wait behind a generation"
    );
    assert_eq!(
        host.stored_model_ref(&host.scope_b).await.as_deref(),
        Some(REFERENCE_B),
        "the selection is stored"
    );

    let rebound = app
        .set_workspace_model_with_library(WORKSPACE_B, REFERENCE_A, Some(&library))
        .await
        .expect("a governed workspace answers");
    assert_eq!(
        rebound.code, MODEL_SELECTION_BOUND_CODE,
        "a rebind of another workspace must not wait behind a generation"
    );
    assert_eq!(
        host.stored_model_ref(&host.scope_b).await.as_deref(),
        Some(REFERENCE_A),
        "the rebind is stored"
    );

    let cleared = app
        .clear_workspace_model(WORKSPACE_B)
        .await
        .expect("a governed workspace answers");
    assert_eq!(
        cleared.code, MODEL_SELECTION_CLEARED_CODE,
        "a clear of another workspace must not wait behind a generation"
    );
    assert_eq!(
        host.stored_model_ref(&host.scope_b).await, None,
        "the clear is stored"
    );

    blocking.release();
    let report = scan.await;
    assert_eq!(blocking.calls(), 1, "the parked pass generated once");
    assert_ne!(
        report.code, SCOPE_BUSY_CODE,
        "the parked pass is the one that owns its registration"
    );
}

/// A model selection of the workspace whose pass is parked is still refused, so a selection never
/// lands in the middle of a pass of its own workspace.
#[tokio::test]
async fn a_model_selection_of_the_same_workspace_is_refused_while_its_pass_is_inside_its_generation(
) {
    let host = boot().await;
    let app = host.host.app();
    let library = library(&[REFERENCE_A, REFERENCE_B]);
    let blocking = BlockingGenerator::new(empty_reply());

    let mut scan = park_pass!(host, WORKSPACE_A, blocking);

    let selected = app
        .set_workspace_model_with_library(WORKSPACE_A, REFERENCE_B, Some(&library))
        .await
        .expect("a governed workspace answers");
    assert_eq!(
        selected.code, SCOPE_BUSY_CODE,
        "a selection never lands in the middle of a pass of its own workspace"
    );
    assert_eq!(
        host.stored_model_ref(&host.scope_a).await.as_deref(),
        Some(REFERENCE_A),
        "the refused selection stored nothing"
    );

    blocking.release();
    let report = scan.await;
    assert_eq!(blocking.calls(), 1, "the parked pass generated once");
    assert_ne!(
        report.code, SCOPE_BUSY_CODE,
        "the parked pass is the one that owns its registration"
    );
}

/// A human rule of another workspace lands while a generation of this host is in flight.
///
/// The rule needs no model, no classification and no merge, so nothing about it depends on the
/// parked pass.
#[tokio::test]
async fn another_workspace_adds_a_human_rule_while_a_generation_is_in_flight() {
    let host = boot().await;
    let app = host.host.app();
    let blocking = BlockingGenerator::new(empty_reply());

    let mut scan = park_pass!(host, WORKSPACE_A, blocking);

    let added = app
        .add_workspace_rule(WORKSPACE_B, "prefer the focused test")
        .await
        .expect("a governed workspace answers");
    assert_eq!(
        added.code, RULE_ADDED_CODE,
        "a human rule of another workspace must not wait behind a generation"
    );

    blocking.release();
    let report = scan.await;
    assert_eq!(blocking.calls(), 1, "the parked pass generated once");
    assert_ne!(
        report.code, SCOPE_BUSY_CODE,
        "the parked pass is the one that owns its registration"
    );
}

/// A human rule of the workspace whose pass is parked is still refused, so a rule never lands in
/// the middle of a pass of its own workspace.
#[tokio::test]
async fn a_human_rule_of_the_same_workspace_is_refused_while_its_pass_is_inside_its_generation() {
    let host = boot().await;
    let app = host.host.app();
    let blocking = BlockingGenerator::new(empty_reply());

    let mut scan = park_pass!(host, WORKSPACE_A, blocking);

    let added = app
        .add_workspace_rule(WORKSPACE_A, "prefer the focused test")
        .await
        .expect("a governed workspace answers");
    assert_eq!(
        added.code, SCOPE_BUSY_CODE,
        "a human rule never lands in the middle of a pass of its own workspace"
    );
    assert_eq!(
        host.pending(&host.scope_a, WORKSPACE_A).await,
        0,
        "the refused rule recorded nothing"
    );

    blocking.release();
    let report = scan.await;
    assert_eq!(blocking.calls(), 1, "the parked pass generated once");
    assert_ne!(
        report.code, SCOPE_BUSY_CODE,
        "the parked pass is the one that owns its registration"
    );
}

/// The model picker's read answers while a generation of this host is in flight.
///
/// It takes no registration today and must keep answering without one: a picker that cannot list
/// the library is a surface that cannot offer a selection at all.
#[tokio::test]
async fn the_model_picker_read_answers_while_a_generation_is_in_flight() {
    let host = boot().await;
    let app = host.host.app();
    let blocking = BlockingGenerator::new(empty_reply());

    let mut scan = park_pass!(host, WORKSPACE_A, blocking);

    let answered =
        tokio::time::timeout(Duration::from_secs(5), app.list_workspace_models(WORKSPACE_B))
            .await
            .expect("the model picker read must not wait behind a generation");
    if let Err(refusal) = answered {
        assert_ne!(
            refusal.code(),
            SCOPE_BUSY_CODE,
            "a read that takes no registration can never answer the registration's code"
        );
    }

    blocking.release();
    let report = scan.await;
    assert_eq!(blocking.calls(), 1, "the parked pass generated once");
    assert_ne!(
        report.code, SCOPE_BUSY_CODE,
        "the parked pass is the one that owns its registration"
    );
}

/// Switching another workspace off settles while a generation of this host is in flight.
///
/// The switch is stored by the write itself; what the case pins is that the host stops reporting
/// the scope as its own and gives its tenure back. The call is given a short window to answer
/// while the registration is held and is then released, so a fix that lets the follow-up
/// evaluation wait for the registration satisfies this case exactly like one that never waits.
#[tokio::test]
async fn switching_another_workspace_off_settles_while_a_generation_is_in_flight() {
    let host = boot().await;
    assert_eq!(
        host.host.status().await.scope_state(WORKSPACE_B),
        Some(WorkspaceIntelligenceHostScopeState::Active),
        "the fixture must start with a scope this host owns"
    );
    assert!(
        host.fixture.lease_is_held(&host.scope_b),
        "the fixture must start with the scope's tenure held"
    );
    let app = host.host.app();
    let generation = host.fixture.control_generation(&host.scope_b).await;
    let blocking = BlockingGenerator::new(empty_reply());

    let mut scan = park_pass!(host, WORKSPACE_A, blocking);

    let mut disable = Box::pin(app.disable(WORKSPACE_B, generation));
    let early = tokio::time::timeout(Duration::from_millis(250), &mut disable)
        .await
        .ok();
    blocking.release();
    let report = scan.await;
    let disabled = match early {
        Some(answered) => answered,
        None => disable.await,
    }
    .expect("a governed workspace answers");

    assert!(disabled.changed, "the switch is stored");
    assert_eq!(
        host.stored_enabled(&host.scope_b).await,
        Some(false),
        "the record really is off"
    );
    assert_ne!(
        host.host.status().await.scope_state(WORKSPACE_B),
        Some(WorkspaceIntelligenceHostScopeState::Active),
        "a switched-off scope must not stay this host's own"
    );
    assert!(
        !host.fixture.lease_is_held(&host.scope_b),
        "a switched-off scope must give its tenure back"
    );
    assert_eq!(blocking.calls(), 1, "the parked pass generated once");
    assert_ne!(
        report.code, SCOPE_BUSY_CODE,
        "the parked pass is the one that owns its registration"
    );
}

/// Two workspaces never reach into each other: the parked workspace's frozen bound, its candidates
/// and its control generation are exactly what its own pass left, whatever the other workspace
/// does meanwhile.
#[tokio::test]
async fn two_workspaces_never_reach_into_each_other() {
    let host = boot().await;
    let blocking = BlockingGenerator::new(empty_reply());
    let other = AnsweringGenerator::new(empty_reply());
    let generation_a = host.fixture.control_generation(&host.scope_a).await;
    let generation_b = host.fixture.control_generation(&host.scope_b).await;

    let mut scan = park_pass!(host, WORKSPACE_A, blocking);
    let frozen_before = host.frozen(&host.scope_a, SESSION_A).await;

    let first = run_scan(&host, WORKSPACE_B, other.as_ref()).await;
    let second = run_scan(&host, WORKSPACE_B, other.as_ref()).await;

    assert_ne!(
        first.code, SCOPE_BUSY_CODE,
        "the other workspace is not held by the parked one"
    );
    assert_ne!(
        second.code, SCOPE_BUSY_CODE,
        "the other workspace keeps answering while the parked one is still parked"
    );
    assert_eq!(
        host.frozen(&host.scope_a, SESSION_A).await,
        frozen_before,
        "the parked workspace's bound is untouched by two passes of the other workspace"
    );
    assert_eq!(
        host.pending(&host.scope_a, WORKSPACE_A).await,
        0,
        "the parked workspace records nothing the other workspace produced"
    );
    assert_eq!(
        host.fixture.control_generation(&host.scope_a).await,
        generation_a,
        "the parked workspace's control generation does not move"
    );
    assert_eq!(
        host.fixture.control_generation(&host.scope_b).await,
        generation_b,
        "the other workspace's control generation does not move either"
    );

    blocking.release();
    let report = scan.await;
    assert_eq!(blocking.calls(), 1, "the parked pass generated once");
    assert_ne!(
        report.code, SCOPE_BUSY_CODE,
        "the parked pass is the one that owns its registration"
    );
}

/// The background evaluation pass runs beside a generation of a user pass, and the parked pass
/// still settles its own cursors afterwards.
///
/// The two touch different stores - the background pass advances the cognition cursor of a scope,
/// the rules pass freezes and settles the rules cursors - so the case proves the absence of a
/// shared cursor rather than assuming it.
#[tokio::test]
async fn the_background_pass_runs_beside_a_generation_and_leaves_the_rules_cursors_alone() {
    let host = boot().await;
    let blocking = BlockingGenerator::new(empty_reply());
    let reads_before = host.host.catalog_reads_for_tests();

    let mut scan = park_pass!(host, WORKSPACE_A, blocking);

    tokio::time::timeout(Duration::from_secs(5), host.host.evaluate_for_tests())
        .await
        .expect("the background pass must not wait behind a generation");
    assert!(
        host.host.catalog_reads_for_tests() > reads_before,
        "the background pass really ran instead of returning at its own guard"
    );
    assert_eq!(
        host.host.in_flight_for_tests().await,
        0,
        "no evaluation pass is left running"
    );
    assert_eq!(
        host.frozen(&host.scope_a, SESSION_A).await,
        Some(1),
        "the background pass left the parked pass's bound alone"
    );

    blocking.release();
    let report = scan.await;
    assert_eq!(blocking.calls(), 1, "the parked pass generated once");
    assert_ne!(
        report.code, SCOPE_BUSY_CODE,
        "the parked pass is the one that owns its registration"
    );
    assert_eq!(
        host.settled(&host.scope_a, SESSION_A).await,
        Some(1),
        "the parked pass settles its own input after the background pass ran"
    );
}

/// Two background evaluation passes never overlap: the second one answers immediately at its own
/// guard and publishes nothing.
#[tokio::test]
async fn two_background_passes_never_overlap() {
    let fixture = Fixture::new().await;
    let (_scope_a, _scope_b) = seed_pair(&fixture).await;
    let _resolution = install_rules_model_resolution_for_tests(
        &fixture.paths,
        WorkspaceModelResolution::Resolved,
    );
    // The pause is read when the host core is built, so it is installed before bootstrap, and the
    // bootstrap pass itself is deferred so the handle exists while the first pass is parked.
    let (pause, mut entered) = HostPause::new();
    let _registration = super::super::pauses::register(
        fixture.paths.user_root_dir(),
        super::super::pauses::PausePoint::BeforeClaim,
        pause.clone(),
    );
    let _deferral = super::super::pauses::defer_first_pass(fixture.paths.user_root_dir());
    let host = WorkspaceIntelligenceHost::bootstrap_with_options(
        Arc::clone(&fixture.paths),
        source(),
        WorkspaceIntelligenceHostSurface::Desktop,
        RuntimeDeployment::Embedded,
        options(sleeping()),
    )
    .await;

    let parked_host = host.clone();
    let parked = tokio::spawn(async move { parked_host.evaluate_for_tests().await });
    tokio::time::timeout(DEADLINE, entered.recv())
        .await
        .expect("the first pass must reach its pause point")
        .expect("the pause channel stays open");

    let reads_before = host.catalog_reads_for_tests();
    tokio::time::timeout(Duration::from_secs(5), host.evaluate_for_tests())
        .await
        .expect("the second pass answers at its own guard instead of waiting");
    assert_eq!(
        host.catalog_reads_for_tests(),
        reads_before,
        "the excluded pass read nothing"
    );
    assert_eq!(
        host.in_flight_for_tests().await,
        1,
        "only the parked pass is in flight"
    );

    pause.release();
    tokio::time::timeout(DEADLINE, parked)
        .await
        .expect("the parked pass finishes once it is released")
        .expect("the parked pass task joins");
    assert_eq!(
        host.in_flight_for_tests().await,
        0,
        "no evaluation pass is left running"
    );
}

/// A host that is draining or stopped refuses a new pass instead of starting one, and writes
/// nothing.
#[tokio::test]
async fn a_stopping_host_refuses_a_new_pass_and_writes_nothing() {
    let host = boot().await;
    let app = host.host.app();
    let library = library(&[REFERENCE_A, REFERENCE_B]);
    let generator = BlockingGenerator::new(empty_reply());

    let shutdown = host.host.shutdown().await;
    assert_eq!(
        shutdown.drain(),
        WorkspaceIntelligenceHostDrain::Drained,
        "the fixture drains with nothing outstanding"
    );

    let report = run_scan(&host, WORKSPACE_A, generator.as_ref()).await;
    assert_eq!(
        report.code, HOST_STOPPING_CODE,
        "a stopped host starts no pass"
    );
    assert_eq!(generator.calls(), 0, "the refused pass reaches no model");
    assert_eq!(
        host.frozen(&host.scope_a, SESSION_A).await,
        None,
        "the refused pass froze nothing"
    );
    assert_eq!(
        host.settled(&host.scope_a, SESSION_A).await,
        None,
        "the refused pass settled nothing"
    );

    let selected = app
        .set_workspace_model_with_library(WORKSPACE_B, REFERENCE_B, Some(&library))
        .await
        .expect("a governed workspace answers");
    assert_eq!(
        selected.code, HOST_STOPPING_CODE,
        "a stopped host writes no model selection"
    );
    assert_eq!(
        host.stored_model_ref(&host.scope_b).await.as_deref(),
        Some(REFERENCE_A),
        "the refused selection stored nothing"
    );
}

/// A parked pass, a refused attempt and a finished pass leave the registry exactly as they found
/// it, so the registry can never grow with the number of scopes a host ever touched.
#[tokio::test]
async fn the_scope_registry_leaves_no_entry_behind() {
    let host = boot().await;
    assert_eq!(
        host.host.scope_pass_registrations_for_tests(),
        0,
        "the registry starts empty"
    );

    let blocking = BlockingGenerator::new(empty_reply());
    let mut scan = park_pass!(host, WORKSPACE_A, blocking);
    assert_eq!(
        host.host.scope_pass_registrations_for_tests(),
        1,
        "a parked pass registers its own scope"
    );

    let second = AnsweringGenerator::new(empty_reply());
    let refused = run_scan(&host, WORKSPACE_A, second.as_ref()).await;
    assert_eq!(refused.code, SCOPE_BUSY_CODE);
    assert_eq!(
        host.host.scope_pass_registrations_for_tests(),
        1,
        "a refused attempt adds no entry"
    );

    let other = AnsweringGenerator::new(empty_reply());
    let _ = run_scan(&host, WORKSPACE_B, other.as_ref()).await;
    assert_eq!(
        host.host.scope_pass_registrations_for_tests(),
        1,
        "a finished pass of another scope removes its own entry"
    );

    blocking.release();
    let _ = scan.await;
    assert_eq!(
        host.host.scope_pass_registrations_for_tests(),
        0,
        "a finished pass removes its own entry"
    );
}

/// A drain answers while a generation still holds its registration, and the parked pass finishes
/// after it.
///
/// This case records what the drain does today rather than what it should do: the drain accounts
/// owner work, and a pass that holds only its scope's registration is not owner work, so the host
/// reports itself drained while a generation is still running. A change must not turn that into a
/// drain that waits behind a generation budget.
#[tokio::test]
async fn a_drain_answers_while_a_generation_still_holds_its_registration() {
    let host = boot().await;
    let blocking = BlockingGenerator::new(empty_reply());

    let mut scan = park_pass!(host, WORKSPACE_A, blocking);

    let shutdown = tokio::time::timeout(Duration::from_secs(10), host.host.shutdown())
        .await
        .expect("a drain must not wait behind a generation that holds a registration");
    assert_eq!(
        shutdown.drain(),
        WorkspaceIntelligenceHostDrain::Drained,
        "the drain accounts no owner work for a pass that holds only its registration"
    );

    blocking.release();
    let report = scan.await;
    assert_eq!(blocking.calls(), 1, "the parked pass generated once");
    assert_ne!(
        report.code, SCOPE_BUSY_CODE,
        "the parked pass is the one that owns its registration"
    );
}
