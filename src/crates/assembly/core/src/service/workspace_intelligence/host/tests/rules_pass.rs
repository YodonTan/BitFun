//! The explicit rules-generation pass: one pass, one generation, two cursors.
//!
//! Every case drives the real entry over a real host, the real control store, the real sidecar and
//! the real answer store. The only seam is the generator, which is the pass's own port: no case
//! reaches a network, a model or a configuration service.
//!
//! What these cases pin is the pass contract: one generation per pass, frozen bounds before a byte
//! is generated, no advance on any failure, a legal zero-candidate batch that still advances, no
//! rescan of settled input, and no candidate ever reaching the request.
use super::*;

use super::super::compiled::{
    install_rules_model_resolution_for_tests, RulesModelResolutionRegistration,
};
use crate::service::workspace_intelligence::mode::WorkspaceModelResolution;
use openbitfun_services_core::workspace_intelligence_rules_sidecar::{
    RulesItemIdentity as StoredItemIdentity, RulesSidecarSnapshot,
};
use openbitfun_services_core::workspace_intelligence_rules_candidate_store::{
    decide_candidate, read_candidates, read_effective, read_effective_set, read_increments,
    CandidateDecision, CandidateProvenance, CandidateSourceKind, CandidateState, DedupIncrement,
    DedupVerdict, EffectiveRuleSet, StoredCandidate, StoredDedupIncrement,
};
use crate::service::workspace_intelligence::rules_cursor::{turn_identity, turn_point};
use crate::service::workspace_intelligence::rules_pass::{
    pending_candidates, scan_rules_once, scan_rules_once_with_deadline, RulesGenerator,
    RulesGeneratorError, RulesRejectionCount, ScanReport, GENERATOR_CANCELLED_CODE,
    GENERATOR_PROVIDER_CODE, GENERATOR_TIMEOUT_CODE, MAX_PASS_ITEMS, MAX_PASS_ITEM_BYTES,
    MAX_PASS_REQUEST_BYTES, MAX_PASS_TOTAL_BYTES, SCAN_ANSWER_UNPROJECTABLE_CODE,
    SCAN_GENERATED_CODE, SCAN_INVALID_REPLY_CODE, SCAN_MODEL_UNRESOLVABLE_CODE,
    SCAN_DEFERRED_CODE, SCAN_NO_CANDIDATES_CODE, SCAN_NO_INPUT_CODE, SCAN_NO_LEARNABLE_INPUT_CODE,
    SCAN_REQUEST_TOO_LARGE_CODE, SCAN_SESSION_SOURCE_INCONSISTENT_CODE,
    SCAN_SOURCE_UNREADABLE_CODE, SCAN_STORE_REFUSED_CODE,
};
use crate::service::workspace_intelligence::rules_candidates::RulesGenerationRaw;
use crate::service::workspace_intelligence::rules_dedup::{
    DedupError as RulesDedupError, DedupRequest, DedupVerdicts, RulesSemanticDedup,
};
use crate::service::workspace_intelligence::rules_request::RulesPrompt;
use crate::service::workspace_intelligence::rescan::{
    SCOPE_BUSY_CODE, SCOPE_NOT_INTELLIGENT_CODE,
};
use openbitfun_core_types::user_message_provenance::{
    UserMessageProvenance, UserMessageSubmissionKind,
    CURRENT_USER_MESSAGE_PROVENANCE_SCHEMA_VERSION, USER_MESSAGE_PROVENANCE_METADATA_KEY,
};
use openbitfun_services_core::session::{
    DialogTurnData, DialogTurnKind, SessionMetadata, SessionStorageLayout, SessionTurnCatalog,
    SessionTurnCatalogEntry, TurnStatus, UserMessageData,
};
use openbitfun_services_core::workspace_intelligence_rules_answers::{
    read_scan_state, record_answer, TrustedAnswerAuthor, TrustedAnswerRecord, MAX_ITEM_SEND_BYTES,
};
use openbitfun_services_core::workspace_intelligence_rules_sidecar::{
    RulesFrozenBound, RulesSidecarExpectation, RulesSidecarOutcome, RulesSidecarStore,
    RulesUnverifiableReason, RULES_SIDECAR_SCHEMA_VERSION,
};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::Duration;

/// The workspace every case scans.
const WORKSPACE: &str = "workspace-a";
/// The Session every case seeds first.
const SESSION: &str = "session-a";
/// The model reference an intelligent fixture stores.
const REFERENCE: &str = "workspace-model-a";
/// The candidate schema tag a valid reply carries.
const CANDIDATE_SCHEMA: &str = "rules_generation_candidates_v1";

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

/// A run of eligible turns, indices `0..count`.
fn turns(count: usize) -> Vec<DialogTurnData> {
    (0..count)
        .map(|index| turn(SESSION, index, &format!("prompt {index}")))
        .collect()
}

/// A run of eligible turns of one Session, indices `0..count`.
fn session_turns(session_id: &str, count: usize) -> Vec<DialogTurnData> {
    (0..count)
        .map(|index| turn(session_id, index, &format!("prompt {index}")))
        .collect()
}

/// The identity of one seeded turn, computed by the production codec.
fn identity(index: usize) -> StoredItemIdentity {
    turn_identity(&turn(SESSION, index, &format!("prompt {index}")))
}

/// Writes one fully attributable Session through the owner's own metadata store.
async fn write_session(
    root: &Path,
    session_id: &str,
    workspace_id: &str,
    turns: &[DialogTurnData],
) {
    write_session_with_catalog(root, session_id, workspace_id, turns, CatalogShape::Exact).await;
}

/// How the derived `turn-catalog.json` of a fixture Session relates to the turn files stored beside
/// it.
///
/// The catalog is a cache the owner deletes and rebuilds; the turn files are the authority. A case
/// states the shape it needs instead of assuming the two always agree.
#[derive(Clone)]
enum CatalogShape {
    /// Names exactly the stored turns, as the owner writes it.
    Exact,
    /// Absent: what the product leaves behind after it deletes the cache.
    Missing,
    /// Present, readable, names its own Session and names no turn at all.
    Empty,
    /// Present, readable, marked incomplete and naming only the first stored turn.
    Incomplete,
    /// Present and naming these positions, which may disagree with the turn files.
    Positions(Vec<usize>),
}

/// Writes one Session whose catalog is shaped as the case asks and whose turn files are `turns`.
async fn write_session_with_catalog(
    root: &Path,
    session_id: &str,
    workspace_id: &str,
    turns: &[DialogTurnData],
    catalog: CatalogShape,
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

    let stored: Vec<usize> = turns.iter().map(|turn| turn.turn_index).collect();
    let (indices, complete, total) = match &catalog {
        CatalogShape::Exact => (stored.clone(), true, stored.len()),
        CatalogShape::Missing => (Vec::new(), true, 0),
        CatalogShape::Empty => (Vec::new(), true, 0),
        CatalogShape::Incomplete => (stored.iter().copied().take(1).collect(), false, stored.len()),
        CatalogShape::Positions(indices) => (indices.clone(), true, indices.len()),
    };
    if !matches!(catalog, CatalogShape::Missing) {
        let document = SessionTurnCatalog {
            schema_version: 1,
            session_id: session_id.to_owned(),
            revision: "rev-1".to_owned(),
            total_turn_count: total,
            complete,
            entries: indices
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
    }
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

/// The deterministic generator double the pass's own port allows.
///
/// It reads no global state, opens no socket and answers every call with the reply it holds now, so
/// a case can change the answer between two passes of one fixture. An optional side effect runs
/// while the pass is suspended inside the generation, which is the only moment a store can be
/// damaged between the freeze a pass performs and the release it performs afterwards.
struct FakeGenerator {
    reply: Mutex<Result<RulesGenerationRaw, RulesGeneratorError>>,
    calls: AtomicUsize,
    prompts: Mutex<Vec<RulesPrompt>>,
    on_call: Mutex<Option<Box<dyn Fn() + Send + Sync>>>,
}

impl FakeGenerator {
    fn returning(reply: impl Into<String>) -> Arc<Self> {
        Self::with(Ok(RulesGenerationRaw {
            raw_text: reply.into(),
        }))
    }

    fn refusing(error: RulesGeneratorError) -> Arc<Self> {
        Self::with(Err(error))
    }

    fn with(reply: Result<RulesGenerationRaw, RulesGeneratorError>) -> Arc<Self> {
        Arc::new(Self {
            reply: Mutex::new(reply),
            calls: AtomicUsize::new(0),
            prompts: Mutex::new(Vec::new()),
            on_call: Mutex::new(None),
        })
    }

    /// Answers the next calls with this reply.
    fn answer(&self, reply: impl Into<String>) {
        *self.reply.lock().unwrap() = Ok(RulesGenerationRaw {
            raw_text: reply.into(),
        });
    }

    /// Runs this once, while the first pass is waiting for its reply.
    fn during(self: &Arc<Self>, action: impl Fn() + Send + Sync + 'static) {
        *self.on_call.lock().unwrap() = Some(Box::new(action));
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }

    fn prompts(&self) -> Vec<RulesPrompt> {
        self.prompts.lock().unwrap().clone()
    }
}

#[async_trait::async_trait]
impl RulesGenerator for FakeGenerator {
    async fn generate(
        &self,
        prompt: RulesPrompt,
    ) -> Result<RulesGenerationRaw, RulesGeneratorError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.prompts.lock().unwrap().push(prompt);
        if let Some(action) = self.on_call.lock().unwrap().take() {
            // One-shot: a retried pass must not re-damage what the caller repaired.
            action();
        }
        self.reply.lock().unwrap().clone()
    }
}

/// A generator that answers only after a delay, so a case can exceed the pass's own deadline.
struct SlowGenerator {
    delay: std::time::Duration,
    calls: AtomicUsize,
}

impl SlowGenerator {
    fn sleeping(delay: std::time::Duration) -> Self {
        Self {
            delay,
            calls: AtomicUsize::new(0),
        }
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

#[async_trait::async_trait]
impl RulesGenerator for SlowGenerator {
    async fn generate(
        &self,
        _prompt: RulesPrompt,
    ) -> Result<RulesGenerationRaw, RulesGeneratorError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        tokio::time::sleep(self.delay).await;
        Ok(RulesGenerationRaw {
            raw_text: empty_reply(),
        })
    }
}

/// One host over one temporary user root, its single enabled scope, and its Session storage.
struct PassHost {
    fixture: Fixture,
    scope: String,
    host: WorkspaceIntelligenceHost,
    sessions_root: PathBuf,
    // Kept alive for the whole case: dropping them ends a seam the host reads.
    _resolution: RulesModelResolutionRegistration,
    _first_pass: super::super::pauses::FirstPassDeferral,
}

/// Boots one host over one workspace, under the stated control and resolution facts.
async fn boot(
    enabled: bool,
    reference: Option<&str>,
    resolution: WorkspaceModelResolution,
) -> PassHost {
    let fixture = Fixture::new().await;
    fixture
        .publish(vec![local_record(&fixture, WORKSPACE, WORKSPACE)])
        .await;
    let host_id = fixture.anchor().await;
    let scope = fixture.scope(&host_id, WORKSPACE);
    let binding = fixture.binding(&host_id, WORKSPACE).await;
    fixture
        .seed_control(&scope, enabled, Some(Fixture::bound_policy(&binding)))
        .await;
    if let Some(reference) = reference {
        seed_model_ref(&fixture, &scope, reference).await;
    }
    let resolution = install_rules_model_resolution_for_tests(&fixture.paths, resolution);
    let first_pass = super::super::pauses::defer_first_pass(fixture.paths.user_root_dir());
    let host = WorkspaceIntelligenceHost::bootstrap_with_options(
        Arc::clone(&fixture.paths),
        source(),
        WorkspaceIntelligenceHostSurface::Desktop,
        RuntimeDeployment::Embedded,
        options(sleeping()),
    )
    .await;
    let sessions_root = fixture
        .paths
        .project_sessions_dir(&fixture.dir.path().join(WORKSPACE));
    PassHost {
        fixture,
        scope,
        host,
        sessions_root,
        _resolution: resolution,
        _first_pass: first_pass,
    }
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

impl PassHost {
    /// The sidecar root this host's pass writes under.
    fn sidecar_root(&self) -> PathBuf {
        self.fixture.paths.workspace_intelligence_rules_sidecar_dir()
    }

    /// The answer store's root.
    fn answers_root(&self) -> PathBuf {
        self.fixture.paths.workspace_intelligence_dir()
    }

    /// The sidecar snapshot of this scope, when the store holds one.
    async fn snapshot(&self) -> Option<RulesSidecarSnapshot> {
        RulesSidecarStore::new(self.sidecar_root(), vec![RULES_SIDECAR_SCHEMA_VERSION])
            .read(&self.scope)
            .await
            .expect("the sidecar reads")
    }

    /// The settled position this scope holds for one Session.
    async fn settled(&self, session_id: &str) -> Option<usize> {
        self.snapshot()
            .await
            .and_then(|snapshot| {
                snapshot
                    .sessions
                    .get(session_id)
                    .and_then(|cursors| cursors.settled.as_ref().map(|point| point.turn_index))
            })
    }

    /// The frozen bound this scope holds for one Session.
    async fn frozen(&self, session_id: &str) -> Option<usize> {
        self.snapshot()
            .await
            .and_then(|snapshot| {
                snapshot
                    .sessions
                    .get(session_id)
                    .and_then(|cursors| cursors.frozen.as_ref().map(|point| point.turn_index))
            })
    }

    /// The pending candidates this scope holds.
    async fn candidates(&self) -> Vec<StoredCandidate> {
        pending_candidates(
            &self.fixture.paths.workspace_intelligence_rules_candidates_dir(),
            &self.scope,
            WORKSPACE,
        )
        .await
        .expect("the pending set reads")
    }

    /// Every candidate this scope holds, decided ones included.
    async fn all_candidates(&self) -> Vec<StoredCandidate> {
        read_candidates(
            &self.fixture.paths.workspace_intelligence_rules_candidates_dir(),
            &self.scope,
            WORKSPACE,
        )
        .await
        .expect("the candidate document reads")
        .map(|snapshot| snapshot.candidates)
        .unwrap_or_default()
    }

    /// The semantic-dedup log of this scope, in append order.
    async fn increments(&self) -> Vec<StoredDedupIncrement> {
        read_increments(
            &self.fixture.paths.workspace_intelligence_rules_candidates_dir(),
            &self.scope,
            WORKSPACE,
        )
        .await
        .expect("the dedup log reads")
    }

    /// The approved candidates folded through the log: what a projection may carry.
    async fn effective_set(&self) -> EffectiveRuleSet {
        read_effective_set(
            &self.fixture.paths.workspace_intelligence_rules_candidates_dir(),
            &self.scope,
            WORKSPACE,
        )
        .await
        .expect("the effective set reads")
    }

    /// The effective (approved) candidates of this scope.
    async fn effective(&self) -> Vec<(String, String)> {
        read_effective(
            &self.fixture.paths.workspace_intelligence_rules_candidates_dir(),
            &self.scope,
            WORKSPACE,
        )
        .await
        .expect("the effective set reads")
    }

    /// Approves or rejects one candidate through the real store.
    async fn decide(&self, candidate_id: &str, decision: CandidateDecision) {
        decide_candidate(
            &self.fixture.paths.workspace_intelligence_rules_candidates_dir(),
            &self.scope,
            WORKSPACE,
            candidate_id,
            decision,
        )
        .await
        .expect("the decision is recorded");
    }

    /// The stored answer cursor of one Session.
    async fn answer_cursors(
        &self,
        session_id: &str,
    ) -> Option<openbitfun_services_core::workspace_intelligence_rules_answers::AnswerScanCursors>
    {
        read_scan_state(&self.answers_root(), &self.scope, WORKSPACE, session_id)
            .await
            .expect("the answer cursor reads")
    }

    /// Stores one attested answer for this scope.
    async fn record_answer(&self, session_id: &str, answer_id: &str, value: &str) {
        let record = TrustedAnswerRecord {
            schema_version: 1,
            workspace_id: WORKSPACE.to_owned(),
            session_id: session_id.to_owned(),
            submission_id: format!("{session_id}-submission"),
            answer_id: answer_id.to_owned(),
            question_key: Some("question:0".to_owned()),
            value: value.to_owned(),
            author: TrustedAnswerAuthor::FormSubmission,
        };
        record_answer(&self.answers_root(), &self.scope, WORKSPACE, &record)
            .await
            .expect("the fixture answer is stored");
    }

    /// Every byte of the Session storage, so "nothing was read or written" is one comparison.
    fn session_bytes(&self) -> Vec<(PathBuf, Vec<u8>)> {
        fn walk(dir: &Path, found: &mut Vec<(PathBuf, Vec<u8>)>) {
            let Ok(entries) = std::fs::read_dir(dir) else {
                return;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    walk(&path, found);
                } else {
                    found.push((path.clone(), std::fs::read(&path).unwrap_or_default()));
                }
            }
        }
        let mut found = Vec::new();
        walk(&self.sessions_root, &mut found);
        found.sort();
        found
    }
}

/// A valid reply naming exactly these items.
fn reply_citing(item_ids: &[&str], rule: &str) -> String {
    json!({
        "schema": CANDIDATE_SCHEMA,
        "rules": [{
            "rule": rule,
            "provenance_item_ids": item_ids,
            "conflict_target_ids": [],
        }],
    })
    .to_string()
}

/// A valid reply with no rule at all.
fn empty_reply() -> String {
    json!({ "schema": CANDIDATE_SCHEMA, "rules": [] }).to_string()
}

/// The one document `root` holds, for a fixture whose user root carries exactly one scope.
fn single_document(root: &Path) -> PathBuf {
    let mut documents: Vec<PathBuf> = std::fs::read_dir(root)
        .expect("the document root exists")
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|extension| extension == "json"))
        .collect();
    documents.sort();
    assert_eq!(documents.len(), 1, "one scope holds one document");
    documents.remove(0)
}

/// The one sidecar document this scope owns under `root`, which must exist by the time it is asked.
fn sidecar_document(root: &Path) -> PathBuf {
    single_document(root)
}

/// Which fact of the control record a case changes while the pass is inside its generation.
#[derive(Debug, Clone, Copy)]
enum ControlChange {
    /// A new control generation: the record was rewritten under the generation.
    Generation,
    /// The enable switch was flipped off.
    Disabled,
}

/// One pass over the fixture, with the generator given and every proposal classified as unique.
async fn run(host: &PassHost, generator: &FakeGenerator) -> ScanReport {
    run_with_dedup(host, generator, &AllUniqueDedup).await
}

/// One pass over the fixture, with both seams given.
async fn run_with_dedup(
    host: &PassHost,
    generator: &FakeGenerator,
    dedup: &dyn RulesSemanticDedup,
) -> ScanReport {
    scan_rules_once(
        &host.fixture.paths,
        &host.host,
        WORKSPACE,
        generator as &dyn RulesGenerator,
        dedup,
    )
    .await
}

/// The classifier the cases that do not care about dedup use: every proposal is unique.
struct AllUniqueDedup;

#[async_trait::async_trait]
impl RulesSemanticDedup for AllUniqueDedup {
    async fn classify(
        &self,
        request: DedupRequest,
    ) -> Result<DedupVerdicts, RulesDedupError> {
        Ok(unique_for(&request))
    }
}

/// Every proposal of one request classified as unique.
fn unique_for(request: &DedupRequest) -> DedupVerdicts {
    DedupVerdicts {
        increments: request
            .candidates
            .iter()
            .map(|rule| DedupIncrement {
                candidate_id: rule.candidate_id.clone(),
                verdict: DedupVerdict::Unique,
            })
            .collect(),
    }
}

/// A classifier that never answers, so a case can prove the pass does not wait for one.
///
/// The pass runs under its own scope's exclusive registration, so a classifier that never returns
/// would pin that scope's `scan_rules`, `rescan_rules` and settings writes at `scope_busy` for as
/// long as the process lives.
struct HungDedup;

#[async_trait::async_trait]
impl RulesSemanticDedup for HungDedup {
    async fn classify(
        &self,
        _request: DedupRequest,
    ) -> Result<DedupVerdicts, RulesDedupError> {
        std::future::pending::<Result<DedupVerdicts, RulesDedupError>>().await
    }
}

/// The classifier a dedup case drives: it answers with whatever the case says, records every request
/// it was given and counts its calls.
struct FakeDedup {
    behaviour:
        Mutex<Box<dyn Fn(&DedupRequest) -> Result<DedupVerdicts, RulesDedupError> + Send + Sync>>,
    calls: AtomicUsize,
    requests: Mutex<Vec<DedupRequest>>,
}

impl FakeDedup {
    fn with(
        behaviour: impl Fn(&DedupRequest) -> Result<DedupVerdicts, RulesDedupError>
            + Send
            + Sync
            + 'static,
    ) -> Arc<Self> {
        Arc::new(Self {
            behaviour: Mutex::new(Box::new(behaviour)),
            calls: AtomicUsize::new(0),
            requests: Mutex::new(Vec::new()),
        })
    }

    fn all_unique() -> Arc<Self> {
        Self::with(|request| Ok(unique_for(request)))
    }

    fn refusing(error: RulesDedupError) -> Arc<Self> {
        Self::with(move |_| Err(error))
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }

    fn requests(&self) -> Vec<DedupRequest> {
        self.requests.lock().unwrap().clone()
    }
}

#[async_trait::async_trait]
impl RulesSemanticDedup for FakeDedup {
    async fn classify(
        &self,
        request: DedupRequest,
    ) -> Result<DedupVerdicts, RulesDedupError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let answer = (self.behaviour.lock().unwrap())(&request);
        self.requests.lock().unwrap().push(request);
        answer
    }
}

/// What one case wants said about a proposal that restates an effective rule.
#[derive(Debug, Clone, Copy)]
enum Restates {
    Duplicate,
    Equivalent,
    Conflict,
}

/// A classifier that marks the proposal whose text is `new_text` against the effective rule whose
/// text is `target_text`, and calls everything else unique.
///
/// It resolves both ids from the request it is given, so a case never has to know a content-addressed
/// id before the pass computes it.
fn marking(
    new_text: &'static str,
    target_text: &'static str,
    restates: Restates,
) -> impl Fn(&DedupRequest) -> Result<DedupVerdicts, RulesDedupError> + Send + Sync {
    move |request| {
        let mut verdicts = unique_for(request);
        let Some(target) = request
            .effective
            .iter()
            .find(|rule| rule.rule_text == target_text)
        else {
            return Err(RulesDedupError::UnusableReply);
        };
        for increment in &mut verdicts.increments {
            let is_marked = request
                .candidates
                .iter()
                .any(|rule| {
                    rule.candidate_id == increment.candidate_id && rule.rule_text == new_text
                });
            if !is_marked {
                continue;
            }
            increment.verdict = match restates {
                Restates::Duplicate => DedupVerdict::DuplicateOf(target.candidate_id.clone()),
                Restates::Equivalent => DedupVerdict::EquivalentTo(target.candidate_id.clone()),
                Restates::Conflict => {
                    DedupVerdict::ConflictsWith(vec![target.candidate_id.clone()])
                }
            };
        }
        Ok(verdicts)
    }
}

#[tokio::test]
async fn an_explicit_pass_generates_once_and_advances_the_covered_inputs() {
    // Blocks the regression where a pass reads input without ever settling it, or settles input it
    // did not generate from: one generation, and both cursors of the covered interval advance.
    let host = boot(true, Some(REFERENCE), WorkspaceModelResolution::Resolved).await;
    write_session(&host.sessions_root, SESSION, WORKSPACE, &turns(2)).await;
    host.record_answer(SESSION, "answer-1", "a typed answer").await;
    let generator = FakeGenerator::returning(reply_citing(
        &[&identity(0).message_id],
        "run the focused test first",
    ));

    let report = run(&host, &generator).await;

    assert_eq!(report.code, SCAN_GENERATED_CODE);
    assert_eq!(report.model_id.as_deref(), Some(REFERENCE));
    assert_eq!(report.sessions_listed, 1);
    assert_eq!(report.sessions_settled, 1);
    assert_eq!(report.candidates, 1);
    assert_eq!(report.prompts_sent, 2, "both stored prompts are in the batch");
    assert_eq!(report.answers_sent, 1, "the attested answer is in the batch");
    assert_eq!(generator.calls(), 1, "one pass generates once");
    assert_eq!(host.settled(SESSION).await, Some(1), "the interval settles");
    assert_eq!(host.frozen(SESSION).await, None, "the freeze is consumed");
    let cursors = host
        .answer_cursors(SESSION)
        .await
        .expect("the answer cursor exists");
    assert_eq!(cursors.settled_seq, Some(1), "the answer shard settles too");
    assert_eq!(cursors.frozen_seq, None, "the answer freeze is consumed");
}

#[tokio::test]
async fn a_provider_failure_advances_nothing_and_leaves_no_frozen_bound() {
    // Blocks the regression where a failed generation still settles the input it never generated
    // from, and the one where the bound it froze is left behind for good: a pass that accepts
    // nothing gives every bound it froze back, so the store holds no frozen cursor at all and the
    // next pass freezes the same interval anew.
    let host = boot(true, Some(REFERENCE), WorkspaceModelResolution::Resolved).await;
    write_session(&host.sessions_root, SESSION, WORKSPACE, &turns(2)).await;
    host.record_answer(SESSION, "answer-1", "a typed answer").await;
    let failing = FakeGenerator::refusing(RulesGeneratorError::Provider);

    let report = run(&host, &failing).await;

    assert_eq!(report.code, GENERATOR_PROVIDER_CODE);
    assert_eq!(report.candidates, 0);
    assert_eq!(host.settled(SESSION).await, None, "nothing settles");
    assert!(host.candidates().await.is_empty(), "no candidate is recorded");
    assert_eq!(
        host.frozen(SESSION).await,
        None,
        "the failed pass gives the bound it froze back instead of pinning the Session"
    );
    assert_eq!(
        host.answer_cursors(SESSION)
            .await
            .and_then(|cursors| cursors.frozen_seq),
        None,
        "the answer shard is released too"
    );
    assert_eq!(
        report.released, 2,
        "the scope's prompt bound and this Session's answer shard are both given back"
    );
    assert_eq!(report.release_code, None, "both releases succeeded");

    let recovering = FakeGenerator::returning(reply_citing(
        &[&identity(0).message_id],
        "run the focused test first",
    ));
    let second = run(&host, &recovering).await;
    assert_eq!(second.code, SCAN_GENERATED_CODE);
    assert_eq!(host.settled(SESSION).await, Some(1));
    assert_eq!(host.frozen(SESSION).await, None);
    assert_eq!(recovering.calls(), 1);
    assert_eq!(
        second.released, 0,
        "an accepting pass leaves the clearing to the acceptance itself"
    );
}

#[tokio::test]
async fn a_timeout_advances_nothing() {
    // Blocks the regression where a timeout settles the interval: the batch-level failure classes
    // are all "no cursor moves", and the next pass has to offer the same input again.
    let host = boot(true, Some(REFERENCE), WorkspaceModelResolution::Resolved).await;
    write_session(&host.sessions_root, SESSION, WORKSPACE, &turns(2)).await;
    let generator = FakeGenerator::refusing(RulesGeneratorError::Timeout);

    let report = run(&host, &generator).await;

    assert_eq!(report.code, GENERATOR_TIMEOUT_CODE);
    assert_eq!(report.sessions_settled, 0);
    assert_eq!(host.settled(SESSION).await, None);
    assert!(host.candidates().await.is_empty());
    assert_eq!(host.frozen(SESSION).await, None, "no bound outlives the timeout");

    generator.answer(reply_citing(&[&identity(0).message_id], "one rule"));
    let second = run(&host, &generator).await;
    assert_eq!(second.code, SCAN_GENERATED_CODE, "the same input is offered again");
    assert_eq!(host.settled(SESSION).await, Some(1));
}

#[tokio::test]
async fn a_cancellation_advances_nothing() {
    // Blocks the regression where a cancellation is read as a completed batch: the input it would
    // have covered stays pending, and the store holds no settled position and no bound for it.
    let host = boot(true, Some(REFERENCE), WorkspaceModelResolution::Resolved).await;
    write_session(&host.sessions_root, SESSION, WORKSPACE, &turns(1)).await;
    let generator = FakeGenerator::refusing(RulesGeneratorError::Cancelled);

    let report = run(&host, &generator).await;

    assert_eq!(report.code, GENERATOR_CANCELLED_CODE);
    assert_eq!(report.sessions_settled, 0);
    assert_eq!(host.settled(SESSION).await, None);
    assert!(host.candidates().await.is_empty());
    assert_eq!(host.frozen(SESSION).await, None, "a cancellation pins nothing");
    assert_eq!(report.released, 1, "the prompt bound is given back");
}

#[tokio::test]
async fn an_invalid_reply_advances_nothing_and_records_no_candidate() {
    // Blocks the regression where a chatty or malformed reply is stored as if it were a rule set,
    // and where an unusable reply still advances the input it was generated from or leaves the
    // bound it froze behind.
    let host = boot(true, Some(REFERENCE), WorkspaceModelResolution::Resolved).await;
    write_session(&host.sessions_root, SESSION, WORKSPACE, &turns(2)).await;
    let generator = FakeGenerator::returning("Here is a rule: always run tests.");

    let report = run(&host, &generator).await;

    assert_eq!(report.code, SCAN_INVALID_REPLY_CODE);
    assert!(
        report.store_code.is_some(),
        "the validation refusal names its own reason"
    );
    assert_eq!(report.candidates, 0);
    assert_eq!(host.settled(SESSION).await, None);
    assert!(host.candidates().await.is_empty());
    assert_eq!(host.frozen(SESSION).await, None, "an unusable reply pins nothing");
}

#[tokio::test]
async fn a_valid_reply_records_pending_candidates_with_their_input_identities() {
    // Blocks the regression where a candidate is stored without the input it came from, or without
    // the generation facts a later approval has to check: the pending proposal carries the verified
    // identities, the control generation, the model id and the batch revision.
    let host = boot(true, Some(REFERENCE), WorkspaceModelResolution::Resolved).await;
    write_session(&host.sessions_root, SESSION, WORKSPACE, &turns(2)).await;
    let cited = identity(1);
    let generator = FakeGenerator::returning(reply_citing(
        &[&cited.message_id],
        "keep the test beside the change",
    ));

    let report = run(&host, &generator).await;

    assert_eq!(report.code, SCAN_GENERATED_CODE);
    let stored = host.candidates().await;
    assert_eq!(stored.len(), 1);
    let candidate = &stored[0];
    assert_eq!(candidate.rule_text, "keep the test beside the change");
    assert_eq!(
        candidate.provenance,
        vec![CandidateProvenance::prompt(
            SESSION,
            cited.turn_index,
            cited.turn_id.clone(),
            cited.message_id.clone(),
            cited.revision.clone(),
        )],
        "the proposal carries the identity it was verified against, and no prompt text"
    );
    assert_eq!(candidate.source_kind, CandidateSourceKind::Prompt);
    assert_eq!(candidate.state, CandidateState::Pending, "nothing is effective yet");
    assert!(
        candidate.candidate_id.starts_with("cand-"),
        "the id is a content digest, never a counter: {}",
        candidate.candidate_id
    );
    assert_eq!(
        candidate.control_generation,
        host.fixture
            .control()
            .read(&host.scope)
            .await
            .expect("the control record reads")
            .expect("the control record exists")
            .control_generation
    );
    assert_eq!(candidate.model_id, REFERENCE);
    assert_eq!(candidate.source_revision.len(), 64, "the batch revision is a digest");
    assert!(candidate.conflict_target_ids.is_empty(), "nothing is effective yet");
    assert!(
        host.effective().await.is_empty(),
        "a recorded proposal is not an effective rule"
    );
}

#[tokio::test]
async fn zero_candidates_with_a_complete_batch_still_advances() {
    // Blocks the regression where an empty rule set is read as a failed batch: a complete input set
    // that yielded no rule is a legal success and settles its interval.
    let host = boot(true, Some(REFERENCE), WorkspaceModelResolution::Resolved).await;
    write_session(&host.sessions_root, SESSION, WORKSPACE, &turns(2)).await;
    let generator = FakeGenerator::returning(empty_reply());

    let report = run(&host, &generator).await;

    assert_eq!(report.code, SCAN_NO_CANDIDATES_CODE);
    assert_eq!(report.candidates, 0);
    assert_eq!(host.settled(SESSION).await, Some(1), "the interval settles");
    assert!(host.candidates().await.is_empty());
}

#[tokio::test]
async fn an_unresolvable_or_absent_model_ref_does_no_io() {
    // Blocks the regression where a scope without a usable model reference still reads Sessions,
    // freezes bounds or creates the sidecar: the reference is resolved before anything is touched.
    // An *absent* reference is the tier owner's refusal (`scope_not_intelligent`, because an
    // enabled switch without a reference is the baseline tier); a reference that stops resolving
    // keeps the tier `Intelligent`, so this pass is what refuses it, before any store is opened.
    let absent = boot(true, None, WorkspaceModelResolution::Resolved).await;
    write_session(&absent.sessions_root, SESSION, WORKSPACE, &turns(2)).await;
    let generator = FakeGenerator::returning(empty_reply());
    let before = absent.session_bytes();

    let report = run(&absent, &generator).await;

    assert_eq!(
        report.code, SCOPE_NOT_INTELLIGENT_CODE,
        "an enabled switch with no reference is the baseline tier, refused before any IO"
    );
    assert!(!absent.sidecar_root().exists(), "no store is created or opened");
    assert_eq!(generator.calls(), 0, "no model is asked");
    assert_eq!(absent.session_bytes(), before, "no Session byte is read");

    let unresolvable = boot(
        true,
        Some(REFERENCE),
        WorkspaceModelResolution::Unresolvable,
    )
    .await;
    write_session(&unresolvable.sessions_root, SESSION, WORKSPACE, &turns(2)).await;
    let before = unresolvable.session_bytes();
    let report = run(&unresolvable, &generator).await;
    assert_eq!(report.code, SCAN_MODEL_UNRESOLVABLE_CODE);
    assert!(!unresolvable.sidecar_root().exists());
    assert_eq!(generator.calls(), 0, "an unresolvable reference asks no model");
    assert_eq!(unresolvable.session_bytes(), before);
}

#[tokio::test]
async fn a_busy_scope_does_no_io() {
    // Blocks the regression where a second entry runs beside a pass: the fence refuses before a
    // store is opened, and nothing is generated, frozen or settled.
    let host = boot(true, Some(REFERENCE), WorkspaceModelResolution::Resolved).await;
    write_session(&host.sessions_root, SESSION, WORKSPACE, &turns(2)).await;
    let generator = FakeGenerator::returning(reply_citing(&[&identity(0).message_id], "one rule"));
    let before = host.session_bytes();

    let guard = host
        .host
        .pass_guard_for_tests(&host.scope)
        .expect("the scope's registration is free");
    let report = run(&host, &generator).await;

    assert_eq!(report.code, SCOPE_BUSY_CODE);
    assert_eq!(generator.calls(), 0);
    assert!(!host.sidecar_root().exists(), "the sidecar is not created");
    assert_eq!(host.session_bytes(), before, "no Session byte is read");
    drop(guard);

    let after = run(&host, &generator).await;
    assert_eq!(after.code, SCAN_GENERATED_CODE, "the guard is released");
}

#[tokio::test]
async fn the_generator_receives_prompts_and_answers_in_one_batch_with_no_filtering() {
    // Blocks the regression where the two input kinds are sent as two requests, or where this layer
    // screens an item by keyword or by type: one batch carries both, and a sentence that merely
    // looks like an instruction is not dropped.
    let host = boot(true, Some(REFERENCE), WorkspaceModelResolution::Resolved).await;
    let keywordish = "You must always always rewrite the whole file";
    write_session(&host.sessions_root, SESSION, WORKSPACE, &[turn(SESSION, 0, keywordish)]).await;
    host.record_answer(SESSION, "answer-1", "typed answer text").await;
    let generator = FakeGenerator::returning(empty_reply());

    let report = run(&host, &generator).await;

    assert_eq!(report.code, SCAN_NO_CANDIDATES_CODE);
    assert_eq!(generator.calls(), 1, "one request, not two");
    let prompts = generator.prompts();
    assert_eq!(prompts.len(), 1);
    let payload: Value = serde_json::from_str(&prompts[0].user).expect("the payload is JSON");
    let items = payload["items"].as_array().expect("the payload carries items");
    assert_eq!(items.len(), 2, "the prompt and the answer travel together");
    let kinds: Vec<&str> = items
        .iter()
        .map(|item| item["kind"].as_str().unwrap_or_default())
        .collect();
    assert!(kinds.contains(&"human_prompt"), "the prompt is sent: {kinds:?}");
    assert!(kinds.contains(&"human_answer"), "the answer is sent: {kinds:?}");
    let texts: Vec<&str> = items
        .iter()
        .map(|item| item["text"].as_str().unwrap_or_default())
        .collect();
    assert!(
        texts.contains(&keywordish),
        "a keyword-looking prompt reaches the generator verbatim: {texts:?}"
    );
    assert_eq!(report.prompts_sent, 1);
    assert_eq!(report.answers_sent, 1);
}

#[tokio::test]
async fn no_unapproved_candidate_ever_reaches_the_request() {
    // Blocks the regression where a stored candidate is fed back into the next generation as if it
    // were learning material or a conflict target: a pending proposal travels nowhere until an
    // approval slice decides it may.
    let host = boot(true, Some(REFERENCE), WorkspaceModelResolution::Resolved).await;
    write_session(&host.sessions_root, SESSION, WORKSPACE, &turns(2)).await;
    let generator = FakeGenerator::returning(reply_citing(
        &[&identity(0).message_id],
        "a rule nobody approved yet",
    ));
    let first = run(&host, &generator).await;
    assert_eq!(first.code, SCAN_GENERATED_CODE);
    let stored = host.candidates().await;
    assert_eq!(stored.len(), 1);

    // The Session grows, so the second pass has input of its own.
    write_session(&host.sessions_root, SESSION, WORKSPACE, &turns(3)).await;
    generator.answer(reply_citing(&[&identity(2).message_id], "a second rule"));
    let second = run(&host, &generator).await;

    assert_eq!(second.code, SCAN_GENERATED_CODE);
    let prompts = generator.prompts();
    assert_eq!(prompts.len(), 2);
    let payload: Value = serde_json::from_str(&prompts[1].user).expect("the payload is JSON");
    let serialized = prompts[1].user.clone();
    assert!(
        !serialized.contains(&stored[0].candidate_id),
        "a pending candidate id never reaches a request"
    );
    assert!(
        !serialized.contains(&stored[0].rule_text),
        "a pending rule text never reaches a request"
    );
    assert_eq!(
        payload["conflict_targets"].as_array().map(Vec::len),
        Some(0),
        "nothing effective exists yet, so no conflict target exists"
    );
    assert_eq!(
        second.prompts_sent, 1,
        "only the new, unsettled prompt is sent"
    );
}

#[tokio::test]
async fn the_pass_never_calls_a_model_twice() {
    // Blocks the regression where a pass retries a generation, either on a refusal or after a
    // successful one: one pass is one attempt, and the caller owns pacing.
    let host = boot(true, Some(REFERENCE), WorkspaceModelResolution::Resolved).await;
    write_session(&host.sessions_root, SESSION, WORKSPACE, &turns(2)).await;
    let generator = FakeGenerator::returning(reply_citing(&[&identity(0).message_id], "one rule"));

    let first = run(&host, &generator).await;
    assert_eq!(first.code, SCAN_GENERATED_CODE);
    assert_eq!(generator.calls(), 1);

    // A second pass has nothing pending, so it asks nothing at all.
    let second = run(&host, &generator).await;
    assert_eq!(second.code, SCAN_NO_INPUT_CODE);
    assert_eq!(generator.calls(), 1, "a settled scope asks no model again");

    // A refusing pass is one attempt too.
    let failing = FakeGenerator::refusing(RulesGeneratorError::Provider);
    write_session(&host.sessions_root, SESSION, WORKSPACE, &turns(3)).await;
    let third = run(&host, &failing).await;
    assert_eq!(third.code, GENERATOR_PROVIDER_CODE);
    assert_eq!(failing.calls(), 1, "a refusal is one attempt, never a retry loop");
}

#[tokio::test]
async fn a_candidate_backed_by_an_answer_is_recorded_with_its_identity() {
    // Replaces `a_candidate_that_cites_an_answer_refuses_the_whole_batch`. That case pinned a
    // limitation, not a requirement: a Session's *sidecar* acceptance names only its prompt page,
    // so an answer-backed rule had no home and the pass refused the whole batch. The candidate
    // store has its own document, so the limitation is gone; what stays is that the cited identity
    // must be one this batch actually carried.
    let host = boot(true, Some(REFERENCE), WorkspaceModelResolution::Resolved).await;
    write_session(&host.sessions_root, SESSION, WORKSPACE, &turns(1)).await;
    host.record_answer(SESSION, "answer-1", "a typed answer").await;
    let generator = FakeGenerator::returning(reply_citing(&["answer-1"], "a rule from the answer"));

    let report = run(&host, &generator).await;

    assert_eq!(report.code, SCAN_GENERATED_CODE);
    assert_eq!(report.candidates, 1);
    let stored = host.candidates().await;
    assert_eq!(stored.len(), 1);
    let candidate = &stored[0];
    assert_eq!(candidate.rule_text, "a rule from the answer");
    assert_eq!(candidate.source_kind, CandidateSourceKind::Answer);
    assert_eq!(candidate.provenance.len(), 1);
    assert_eq!(
        candidate.provenance[0],
        CandidateProvenance::answer(SESSION, "answer-1"),
        "the answer is filed by its own identity, never relabelled as a prompt turn"
    );
    assert_eq!(candidate.state, CandidateState::Pending);
    assert!(
        host.effective().await.is_empty(),
        "an answer-backed proposal is not effective either"
    );
    assert_eq!(
        host.settled(SESSION).await,
        Some(0),
        "the prompt interval settles, so the input is not offered again"
    );
    assert_eq!(
        host.answer_cursors(SESSION)
            .await
            .and_then(|cursors| cursors.settled_seq),
        Some(1),
        "the answer shard settles with it"
    );
}

#[tokio::test]
async fn one_batch_records_candidates_that_cite_prompts_and_answers() {
    // Blocks the regression where one generation's rules are split by the kind of input they rest
    // on: a batch of prompts and answers records every rule, all pending, none effective.
    let host = boot(true, Some(REFERENCE), WorkspaceModelResolution::Resolved).await;
    write_session(&host.sessions_root, SESSION, WORKSPACE, &turns(2)).await;
    host.record_answer(SESSION, "answer-1", "a typed answer").await;
    let cited_prompt = identity(0);
    let reply = json!({
        "schema": CANDIDATE_SCHEMA,
        "rules": [
            {
                "rule": "run the focused test first",
                "provenance_item_ids": [cited_prompt.message_id],
                "conflict_target_ids": [],
            },
            {
                "rule": "prefer the answer over the prompt",
                "provenance_item_ids": ["answer-1"],
                "conflict_target_ids": [],
            },
            {
                "rule": "both kinds in one rule",
                "provenance_item_ids": [cited_prompt.message_id, "answer-1"],
                "conflict_target_ids": [],
            },
        ],
    })
    .to_string();
    let generator = FakeGenerator::returning(reply);

    let report = run(&host, &generator).await;

    assert_eq!(report.code, SCAN_GENERATED_CODE);
    assert_eq!(report.candidates, 3);
    let stored = host.candidates().await;
    assert_eq!(stored.len(), 3, "one generation, three proposals");
    let kinds: Vec<CandidateSourceKind> = stored.iter().map(|c| c.source_kind).collect();
    assert_eq!(
        kinds,
        vec![
            CandidateSourceKind::Prompt,
            CandidateSourceKind::Answer,
            CandidateSourceKind::Answer,
        ],
        "a mixed candidate is classified by the answer it rests on"
    );
    assert!(stored.iter().all(|c| c.state == CandidateState::Pending));
    assert_eq!(
        stored[2]
            .provenance
            .iter()
            .map(|identity| identity.source_kind)
            .collect::<Vec<_>>(),
        vec![CandidateSourceKind::Prompt, CandidateSourceKind::Answer],
        "each cited identity keeps its own kind"
    );
    assert!(host.effective().await.is_empty(), "nothing is approved yet");
}

#[tokio::test]
async fn a_reply_that_cites_input_the_batch_did_not_carry_records_nothing() {
    // Blocks the regression where a rule citing text this pass never read is stored as if it had
    // been verified. Such a citation is rejected before it can become a candidate: no rule is
    // recorded, nothing becomes effective, and the input carries no provenance the store could
    // later resolve. The rule is refused, so the reply yields no proposal at all.
    let host = boot(true, Some(REFERENCE), WorkspaceModelResolution::Resolved).await;
    write_session(&host.sessions_root, SESSION, WORKSPACE, &turns(1)).await;
    let generator = FakeGenerator::returning(reply_citing(
        &["invented-message-id"],
        "a rule about a sentence nobody wrote",
    ));

    let report = run(&host, &generator).await;

    assert_eq!(
        report.code, SCAN_NO_CANDIDATES_CODE,
        "the only rule cited an identity the batch never carried, so the reply proposes nothing"
    );
    assert_eq!(report.candidates, 0);
    assert!(
        host.all_candidates().await.is_empty(),
        "no rule is filed anywhere, in any state"
    );
    assert!(host.effective().await.is_empty());
    assert_eq!(host.frozen(SESSION).await, None, "no bound is left behind");
}

#[tokio::test]
async fn a_repeated_generation_records_one_candidate() {
    // Blocks the regression where a retried pass duplicates a rule: the candidate id is content
    // addressed, so the identical proposal recorded twice is one candidate, and it stays pending.
    let host = boot(true, Some(REFERENCE), WorkspaceModelResolution::Resolved).await;
    write_session(&host.sessions_root, SESSION, WORKSPACE, &turns(2)).await;
    let cited = identity(0);
    let generator = FakeGenerator::returning(reply_citing(&[&cited.message_id], "one rule"));

    // The first pass records the candidate, then fails its acceptance because the sidecar document
    // is damaged while the generation is in flight. Nothing is left frozen, so the retry reads the
    // identical interval.
    let root = host.sidecar_root();
    let damage_root = root.clone();
    let backup = root.join("document.backup");
    let backup_for_call = backup.clone();
    generator.during(move || {
        let document = sidecar_document(&damage_root);
        std::fs::copy(&document, &backup_for_call).expect("the document is copied");
        std::fs::write(&document, b"{ not json").expect("the document is damaged");
    });
    let first = run(&host, &generator).await;
    assert_eq!(first.code, SCAN_STORE_REFUSED_CODE, "the acceptance refused");
    assert_eq!(host.candidates().await.len(), 1, "the rule is recorded once");

    // The retry sees the same interval and the same reply, so it records the same candidate id.
    std::fs::copy(&backup, sidecar_document(&root)).expect("the document is restored");
    let second = run(&host, &generator).await;

    assert_eq!(second.code, SCAN_GENERATED_CODE);
    assert_eq!(generator.calls(), 2, "two passes, two generations");
    assert_eq!(
        host.all_candidates().await.len(),
        1,
        "the identical proposal is one candidate, not two"
    );
    assert_eq!(host.settled(SESSION).await, Some(1), "the retry settles");
}

#[tokio::test]
async fn only_approved_candidates_are_effective_and_none_reaches_a_request() {
    // Blocks the regression where a stored proposal re-enters a generation, and the one where a
    // pending rule counts as effective: an approved rule is in the effective set, a pending one is
    // not, and neither travels in a request.
    let host = boot(true, Some(REFERENCE), WorkspaceModelResolution::Resolved).await;
    write_session(&host.sessions_root, SESSION, WORKSPACE, &turns(2)).await;
    let generator = FakeGenerator::returning(reply_citing(
        &[&identity(0).message_id],
        "run the focused test first",
    ));
    let first = run(&host, &generator).await;
    assert_eq!(first.code, SCAN_GENERATED_CODE);
    let approved = host.candidates().await.remove(0);
    host.decide(&approved.candidate_id, CandidateDecision::Approve).await;
    assert_eq!(
        host.effective().await,
        vec![(approved.candidate_id.clone(), approved.rule_text.clone())],
        "only the approval is effective"
    );

    // The Session grows, so the second pass has input of its own.
    write_session(&host.sessions_root, SESSION, WORKSPACE, &turns(3)).await;
    generator.answer(reply_citing(&[&identity(2).message_id], "a second rule"));
    let second = run(&host, &generator).await;

    assert_eq!(second.code, SCAN_GENERATED_CODE);
    let prompts = generator.prompts();
    assert_eq!(prompts.len(), 2);
    for candidate in host.all_candidates().await {
        assert!(
            !prompts[1].user.contains(&candidate.candidate_id),
            "a candidate id never reaches a request"
        );
        assert!(
            !prompts[1].user.contains(&candidate.rule_text),
            "a stored rule never reaches a request, approved or not"
        );
    }
    assert_eq!(
        host.effective().await.len(),
        1,
        "the second generation's rule is pending, so the effective set did not grow"
    );
    assert_eq!(
        host.candidates().await.len(),
        1,
        "the new proposal is pending and the approved one is no longer pending"
    );
}

#[tokio::test]
async fn an_off_or_baseline_scope_is_refused_before_any_io() {
    // Blocks the regression where a pass scans a scope the user did not enable, or one that has no
    // model: the admission of the rescan entry answers, and nothing is read or created.
    let off = boot(false, Some(REFERENCE), WorkspaceModelResolution::Resolved).await;
    write_session(&off.sessions_root, SESSION, WORKSPACE, &turns(2)).await;
    let generator = FakeGenerator::returning(empty_reply());
    let report = run(&off, &generator).await;
    assert_eq!(report.code, SCOPE_NOT_INTELLIGENT_CODE);
    assert_eq!(generator.calls(), 0);
    assert!(!off.sidecar_root().exists());

    let baseline = boot(true, None, WorkspaceModelResolution::Resolved).await;
    write_session(&baseline.sessions_root, SESSION, WORKSPACE, &turns(2)).await;
    let report = run(&baseline, &generator).await;
    assert_eq!(report.code, SCOPE_NOT_INTELLIGENT_CODE);
    assert_eq!(generator.calls(), 0);
}

#[tokio::test]
async fn a_refused_store_is_reported_with_the_store_code_and_settles_nothing() {
    // Blocks the regression where a store refusal is read as progress: the pass answers
    // `store_refused` with that store's own code and leaves the cursors where they are.
    let host = boot(true, Some(REFERENCE), WorkspaceModelResolution::Resolved).await;
    write_session(&host.sessions_root, SESSION, WORKSPACE, &turns(1)).await;
    let generator = FakeGenerator::returning(empty_reply());
    // One pass first, so this scope really has a sidecar document to damage.
    let first = run(&host, &generator).await;
    assert_eq!(first.code, SCAN_NO_CANDIDATES_CODE);
    let document = sidecar_document(&host.sidecar_root());
    std::fs::write(&document, b"{ not json").expect("the corrupt document is written");

    write_session(&host.sessions_root, SESSION, WORKSPACE, &turns(2)).await;
    generator.answer(empty_reply());
    let report = run(&host, &generator).await;

    assert_eq!(report.code, SCAN_STORE_REFUSED_CODE);
    assert_eq!(report.store_code.as_deref(), Some("corrupt_record"));
    assert_eq!(
        std::fs::read(&document).expect("the document survives"),
        b"{ not json",
        "a refused read never repairs or rewrites the document"
    );
}

#[tokio::test]
async fn a_release_refusal_is_reported_and_leaves_the_store_as_the_store_left_it() {
    // Blocks the regression where a release that cannot be performed is swallowed: the pass keeps
    // reporting why it stopped, names the store condition that left a bound behind, gives back what
    // it still can, and never rewrites, repairs or deletes the document it could not verify.
    let host = boot(true, Some(REFERENCE), WorkspaceModelResolution::Resolved).await;
    write_session(&host.sessions_root, SESSION, WORKSPACE, &turns(2)).await;
    host.record_answer(SESSION, "answer-1", "a typed answer").await;
    let generator = FakeGenerator::refusing(RulesGeneratorError::Provider);
    // The document is damaged while the pass is inside its one generation, which is after it froze
    // both bounds and before it can give them back.
    let root = host.sidecar_root();
    let damage_root = root.clone();
    generator.during(move || {
        let damaged = sidecar_document(&damage_root);
        let mut stored: Value =
            serde_json::from_slice(&std::fs::read(&damaged).expect("the frozen document is stored"))
                .expect("the stored document is JSON");
        stored["checkpoint_digest"] = json!("9".repeat(64));
        std::fs::write(&damaged, serde_json::to_vec(&stored).expect("the damage serializes"))
            .expect("the document is damaged");
    });

    let report = run(&host, &generator).await;

    assert_eq!(
        report.code, GENERATOR_PROVIDER_CODE,
        "the pass still reports why it stopped"
    );
    assert_eq!(
        report.release_code.as_deref(),
        Some("checkpoint_mismatch"),
        "the release cannot verify the document and says so"
    );
    assert_eq!(
        report.released, 1,
        "the answer shard is still given back: one refused store never stops the other"
    );

    let document = sidecar_document(&root);
    let stored: Value =
        serde_json::from_slice(&std::fs::read(&document).expect("the document survives"))
            .expect("the stored document is JSON");
    assert_eq!(
        stored["checkpoint_digest"],
        json!("9".repeat(64)),
        "a refused release never repairs or rewrites the document"
    );
    assert!(
        stored["sessions"][SESSION].get("frozen").is_some(),
        "the cursor is left exactly as the store left it: still frozen, not cleared, not invented"
    );
    assert_eq!(
        host.answer_cursors(SESSION)
            .await
            .and_then(|cursors| cursors.frozen_seq),
        None,
        "the answer store's own release succeeded"
    );
}

#[tokio::test]
async fn dedup_a_duplicate_of_an_effective_rule_never_becomes_effective() {
    // Blocks the regression where a restated rule reaches the effective set twice: a verdict is
    // appended by the pass and folded by the store, never applied, so the duplicate is retired and
    // the original stays the one effective rule.
    let host = boot(true, Some(REFERENCE), WorkspaceModelResolution::Resolved).await;
    write_session(&host.sessions_root, SESSION, WORKSPACE, &turns(2)).await;
    let first_generator = FakeGenerator::returning(reply_citing(
        &[&identity(0).message_id],
        "run the focused test first",
    ));
    let first = run(&host, &first_generator).await;
    assert_eq!(first.code, SCAN_GENERATED_CODE);
    assert_eq!(
        first.dedup_code, None,
        "an empty effective set classifies the proposal as unique"
    );
    let original = host.candidates().await.remove(0);
    host.decide(&original.candidate_id, CandidateDecision::Approve)
        .await;
    assert_eq!(host.effective().await.len(), 1);

    write_session(&host.sessions_root, SESSION, WORKSPACE, &turns(3)).await;
    let generator = FakeGenerator::returning(reply_citing(
        &[&identity(2).message_id],
        "always run the focused test",
    ));
    let dedup = FakeDedup::with(marking(
        "always run the focused test",
        "run the focused test first",
        Restates::Duplicate,
    ));
    let second = run_with_dedup(&host, &generator, dedup.as_ref()).await;

    assert_eq!(second.code, SCAN_GENERATED_CODE);
    assert_eq!(second.dedup_code, None, "the verdict was recorded");
    assert_eq!(dedup.calls(), 1, "one pass, one classification");
    assert_eq!(
        host.effective().await.len(),
        1,
        "a recorded verdict is not an approval"
    );
    assert_eq!(
        host.increments().await.len(),
        2,
        "the first proposal is unique and the restatement repeats the original"
    );

    let restatement = host.candidates().await.remove(0);
    assert_eq!(restatement.rule_text, "always run the focused test");
    let set = host.effective_set().await;
    assert_eq!(
        set.effective.len(),
        1,
        "a recorded verdict is not an approval: the restatement stays out"
    );
    assert_eq!(
        set.retired
            .iter()
            .map(|rule| (rule.candidate_id.clone(), rule.retired_to.clone()))
            .collect::<Vec<_>>(),
        vec![(
            restatement.candidate_id.clone(),
            original.candidate_id.clone()
        )],
        "the duplicate proposal is retired and reported, never silently dropped"
    );
    assert_eq!(
        host.effective().await,
        vec![(original.candidate_id.clone(), original.rule_text.clone())],
        "a retired proposal is not in the published set"
    );

    // Approving it is the human's call, and it is not overridden afterwards: both rules are in
    // force, because a verdict never removes an approval.
    host.decide(&restatement.candidate_id, CandidateDecision::Approve)
        .await;
    let set = host.effective_set().await;
    assert_eq!(
        set.effective
            .iter()
            .map(|rule| rule.candidate_id.as_str())
            .collect::<Vec<_>>(),
        vec![
            original.candidate_id.as_str(),
            restatement.candidate_id.as_str()
        ],
        "an approved rule stays effective whatever a classifier said about it"
    );
    assert!(
        set.retired.is_empty(),
        "nothing is retired once the proposal it named is decided"
    );
    assert_eq!(
        host.effective().await.len(),
        2,
        "the published set agrees with the fold"
    );

    // Only the human withdraws it.
    host.decide(&restatement.candidate_id, CandidateDecision::Revoke)
        .await;
    assert_eq!(
        host.effective().await,
        vec![(original.candidate_id.clone(), original.rule_text.clone())],
        "a manual revoke is what takes an approved rule out"
    );
}

#[tokio::test]
async fn dedup_a_conflict_leaves_the_new_rule_pending_and_the_old_effective() {
    // Blocks the regression where a conflict is resolved automatically: the verdict retires the
    // newcomer from the automatic merge, the old rule stays effective, and a human approval is what
    // puts the second rule in the set.
    let host = boot(true, Some(REFERENCE), WorkspaceModelResolution::Resolved).await;
    write_session(&host.sessions_root, SESSION, WORKSPACE, &turns(2)).await;
    let first_generator =
        FakeGenerator::returning(reply_citing(&[&identity(0).message_id], "prefer unit tests"));
    let first = run(&host, &first_generator).await;
    assert_eq!(first.code, SCAN_GENERATED_CODE);
    let original = host.candidates().await.remove(0);
    host.decide(&original.candidate_id, CandidateDecision::Approve)
        .await;

    write_session(&host.sessions_root, SESSION, WORKSPACE, &turns(3)).await;
    let generator =
        FakeGenerator::returning(reply_citing(&[&identity(2).message_id], "prefer e2e tests"));
    let dedup = FakeDedup::with(marking(
        "prefer e2e tests",
        "prefer unit tests",
        Restates::Conflict,
    ));
    let second = run_with_dedup(&host, &generator, dedup.as_ref()).await;

    assert_eq!(second.code, SCAN_GENERATED_CODE);
    assert_eq!(second.dedup_code, None);
    assert_eq!(
        host.increments().await.len(),
        2,
        "the conflict is recorded as a verdict, not resolved"
    );
    assert_eq!(
        host.effective().await,
        vec![(original.candidate_id.clone(), original.rule_text.clone())],
        "a conflict never retires the effective rule"
    );
    let conflicting = host.candidates().await.remove(0);

    host.decide(&conflicting.candidate_id, CandidateDecision::Approve)
        .await;
    let set = host.effective_set().await;
    assert_eq!(
        set.effective.len(),
        2,
        "the human decision is what makes the conflicting rule effective"
    );
    assert!(
        set.retired.is_empty(),
        "a conflict approves nothing by itself and retires nothing"
    );
}

#[tokio::test]
async fn dedup_a_failure_leaves_everything_pending_and_writes_no_increment() {
    // Blocks the regression where a failed classification either fails the pass or drops the verdict
    // silently: the code is reported, the candidate stays pending, no increment is written and the
    // covered input still settles because a verdict is not a precondition for progress.
    let host = boot(true, Some(REFERENCE), WorkspaceModelResolution::Resolved).await;
    write_session(&host.sessions_root, SESSION, WORKSPACE, &turns(2)).await;
    let generator =
        FakeGenerator::returning(reply_citing(&[&identity(0).message_id], "one rule"));
    let dedup = FakeDedup::refusing(RulesDedupError::Provider);
    let report = run_with_dedup(&host, &generator, dedup.as_ref()).await;

    assert_eq!(
        report.code, SCAN_GENERATED_CODE,
        "a classification failure never fails the pass"
    );
    assert_eq!(report.candidates, 1);
    assert_eq!(
        report.dedup_code.as_deref(),
        Some("provider_failed"),
        "the failure is reported with its own code"
    );
    assert!(host.increments().await.is_empty(), "no verdict is invented");
    assert_eq!(
        host.candidates().await.len(),
        1,
        "the proposal stays pending, unjudged"
    );
    assert_eq!(host.settled(SESSION).await, Some(1), "the input settles");
}

#[tokio::test]
async fn dedup_only_effective_rules_are_sent_as_context() {
    // Blocks the regression where a pending proposal travels into a classification or a generation:
    // the context is the approved set only, so a human has not decided anything about the text the
    // model sees.
    let host = boot(true, Some(REFERENCE), WorkspaceModelResolution::Resolved).await;
    write_session(&host.sessions_root, SESSION, WORKSPACE, &turns(2)).await;
    let generator =
        FakeGenerator::returning(reply_citing(&[&identity(0).message_id], "one rule"));
    let first = run(&host, &generator).await;
    assert_eq!(first.code, SCAN_GENERATED_CODE);
    let pending = host.candidates().await.remove(0);

    write_session(&host.sessions_root, SESSION, WORKSPACE, &turns(3)).await;
    generator.answer(reply_citing(&[&identity(2).message_id], "a second rule"));
    let dedup = FakeDedup::all_unique();
    let second = run_with_dedup(&host, &generator, dedup.as_ref()).await;
    assert_eq!(second.code, SCAN_GENERATED_CODE);

    let first_request = dedup.requests().remove(0);
    assert!(
        first_request.effective.is_empty(),
        "a pending candidate is not context, so the request carries no existing rule"
    );
    assert_eq!(
        first_request
            .candidates
            .iter()
            .map(|rule| rule.rule_text.clone())
            .collect::<Vec<_>>(),
        vec!["a second rule".to_owned()],
        "only the new proposal is under review"
    );
    assert!(
        first_request
            .candidates
            .iter()
            .all(|rule| rule.candidate_id != pending.candidate_id),
        "the pending candidate is never reclassified"
    );

    host.decide(&pending.candidate_id, CandidateDecision::Approve)
        .await;
    write_session(&host.sessions_root, SESSION, WORKSPACE, &turns(4)).await;
    generator.answer(reply_citing(&[&identity(3).message_id], "a third rule"));
    let third = run_with_dedup(&host, &generator, dedup.as_ref()).await;
    assert_eq!(third.code, SCAN_GENERATED_CODE);

    let second_request = dedup.requests().remove(1);
    assert_eq!(
        second_request
            .effective
            .iter()
            .map(|rule| rule.rule_text.clone())
            .collect::<Vec<_>>(),
        vec!["one rule".to_owned()],
        "the approved rule is the only context, and only after approval"
    );
}

#[tokio::test]
async fn dedup_a_verdict_about_an_unproposed_candidate_is_refused() {
    // Blocks the regression where a reply about a rule nobody proposed is partly applied: the whole
    // classification is refused, no increment is written, the proposal stays pending and the input
    // still settles.
    let host = boot(true, Some(REFERENCE), WorkspaceModelResolution::Resolved).await;
    write_session(&host.sessions_root, SESSION, WORKSPACE, &turns(2)).await;
    let generator =
        FakeGenerator::returning(reply_citing(&[&identity(0).message_id], "one rule"));
    let dedup = FakeDedup::with(|_| {
        Ok(DedupVerdicts {
            increments: vec![DedupIncrement {
                candidate_id: "cand-not-proposed".to_owned(),
                verdict: DedupVerdict::Unique,
            }],
        })
    });
    let report = run_with_dedup(&host, &generator, dedup.as_ref()).await;

    assert_eq!(report.code, SCAN_GENERATED_CODE);
    assert_eq!(
        report.dedup_code.as_deref(),
        Some("unusable_reply"),
        "a verdict about an unproposed rule is an unusable reply"
    );
    assert!(host.increments().await.is_empty(), "nothing is written");
    assert_eq!(host.candidates().await.len(), 1);
    assert_eq!(host.settled(SESSION).await, Some(1));
}

#[tokio::test]
async fn a_projection_refused_answer_is_not_marked_accepted() {
    // Blocks the regression where an answer the projection refuses is settled anyway: the store
    // hands it over, the projection will not turn it into an item, and the acceptance used to mark
    // every id the shard carried as accepted - so the answer was settled for good, never learned
    // and never reported. The Session stays pending instead, the bound the pass froze is given
    // back, no model is asked for a batch that can never settle, and the next pass reads the same
    // shard again. An answer the *store* classifies as unsendable is not this case: that one is
    // excluded whole and its Session still settles.
    let host = boot(true, Some(REFERENCE), WorkspaceModelResolution::Resolved).await;
    write_session(&host.sessions_root, SESSION, WORKSPACE, &turns(2)).await;
    // Blank after projection: the store accepts the record, and there is nothing in it to learn.
    host.record_answer(SESSION, "answer-1", "   ").await;
    let generator = FakeGenerator::returning(reply_citing(&[&identity(0).message_id], "one rule"));

    let report = run(&host, &generator).await;

    assert_eq!(report.code, "answer_not_projectable");
    assert_eq!(report.sessions_pending, 1, "the Session is counted as pending");
    assert_eq!(report.sessions_settled, 0, "nothing is settled");
    assert_eq!(
        generator.calls(),
        0,
        "a batch whose Session can never settle is not sent at all"
    );
    assert!(host.candidates().await.is_empty(), "no candidate is recorded");
    assert_eq!(
        host.settled(SESSION).await,
        None,
        "the prompt interval of that Session stays pending"
    );
    assert_eq!(
        host.frozen(SESSION).await,
        None,
        "the prompt bound the pass froze is given back"
    );
    assert_eq!(
        host.answer_cursors(SESSION)
            .await
            .and_then(|cursors| cursors.settled_seq),
        None,
        "the unprojectable answer is never marked accepted"
    );
    assert_eq!(
        host.answer_cursors(SESSION)
            .await
            .and_then(|cursors| cursors.frozen_seq),
        None,
        "the shard is given back instead of being left pinned"
    );
    assert_eq!(report.released, 2, "both frozen bounds are given back");

    // Nothing was lost: the same shard is offered again, and it is still not settled.
    let second = run(&host, &generator).await;
    assert_eq!(
        second.code, "answer_not_projectable",
        "the second pass sees the same answer again"
    );
    assert_eq!(generator.calls(), 0, "and still sends nothing");
    assert_eq!(host.settled(SESSION).await, None);
    assert_eq!(
        host.answer_cursors(SESSION)
            .await
            .and_then(|cursors| cursors.settled_seq),
        None
    );
}

#[tokio::test]
async fn a_bad_answer_does_not_starve_the_scope() {
    // Blocks one Session's unlearnable answer stopping the whole scope: the pass used to abort on
    // the first Session whose answer page carried a record the projection refuses, so every Session
    // behind it in the catalogue waited forever. Now that Session stays pending, its frozen bounds
    // go back through the ledger, and the pass generates from the Sessions that can contribute and
    // settles them.
    const HEALTHY_A: &str = "session-healthy-a";
    const HEALTHY_B: &str = "session-healthy-b";
    let host = boot(true, Some(REFERENCE), WorkspaceModelResolution::Resolved).await;
    // Blank after projection: the store accepts the record, and there is nothing in it to learn.
    write_session(&host.sessions_root, SESSION, WORKSPACE, &turns(1)).await;
    host.record_answer(SESSION, "answer-1", "   ").await;
    write_session(
        &host.sessions_root,
        HEALTHY_A,
        WORKSPACE,
        &session_turns(HEALTHY_A, 2),
    )
    .await;
    write_session(
        &host.sessions_root,
        HEALTHY_B,
        WORKSPACE,
        &session_turns(HEALTHY_B, 2),
    )
    .await;
    let cited = turn_identity(&turn(HEALTHY_A, 0, "prompt 0")).message_id;
    let generator = FakeGenerator::returning(reply_citing(&[&cited], "prefer unit tests"));

    let report = run(&host, &generator).await;

    assert_eq!(
        report.code, SCAN_GENERATED_CODE,
        "the pass answers its normal code: one unlearnable answer is not a scope-wide refusal"
    );
    assert_eq!(report.sessions_pending, 1, "the unlearnable Session is counted");
    assert_eq!(report.sessions_settled, 2, "both healthy Sessions settle");
    assert_eq!(report.candidates, 1);
    assert_eq!(report.prompts_sent, 4, "the healthy material is what was sent");
    assert_eq!(generator.calls(), 1, "and it was really generated from");
    assert_eq!(host.settled(HEALTHY_A).await, Some(1));
    assert_eq!(host.settled(HEALTHY_B).await, Some(1));
    assert_eq!(
        host.settled(SESSION).await,
        None,
        "the bad Session's interval stays pending"
    );
    assert_eq!(host.frozen(SESSION).await, None, "its prompt bound is given back");
    assert_eq!(
        host.answer_cursors(SESSION)
            .await
            .and_then(|cursors| cursors.frozen_seq),
        None,
        "and its answer shard is given back instead of staying pinned"
    );
    assert_eq!(
        host.answer_cursors(SESSION)
            .await
            .and_then(|cursors| cursors.settled_seq),
        None,
        "the unprojectable answer is never marked accepted"
    );

    // Nothing was lost either: the next pass still sees that shard, reports it, and the two settled
    // Sessions behind it simply have nothing new - so the scope is not starved, it is drained.
    let second = run(&host, &generator).await;
    assert_eq!(
        second.code, SCAN_ANSWER_UNPROJECTABLE_CODE,
        "with no new material at all, the unlearnable answer is the reason worth naming"
    );
    assert_eq!(
        second.sessions_pending, 1,
        "only the bad Session is pending: a Session with nothing left to read is caught up, not deferred"
    );
    assert_eq!(host.settled(SESSION).await, None);
}

#[tokio::test]
async fn every_session_unprojectable_reports_answer_not_projectable() {
    // Blocks the scope-wide refusal disappearing: when nothing in the pass can be learned because
    // every Session's answer page carries a record the projection refuses, the report says so
    // instead of claiming there was no input.
    const OTHER: &str = "session-also-bad";
    let host = boot(true, Some(REFERENCE), WorkspaceModelResolution::Resolved).await;
    write_session(&host.sessions_root, SESSION, WORKSPACE, &turns(1)).await;
    host.record_answer(SESSION, "answer-1", "   ").await;
    write_session(&host.sessions_root, OTHER, WORKSPACE, &session_turns(OTHER, 1)).await;
    host.record_answer(OTHER, "answer-other", "   ").await;
    let generator = FakeGenerator::returning(reply_citing(
        &[&turn_identity(&turn(SESSION, 0, "prompt 0")).message_id],
        "one rule",
    ));

    let report = run(&host, &generator).await;

    assert_eq!(report.code, SCAN_ANSWER_UNPROJECTABLE_CODE);
    assert_eq!(report.sessions_pending, 2, "both Sessions are counted");
    assert_eq!(report.sessions_settled, 0, "nothing is settled");
    assert_eq!(generator.calls(), 0, "nothing is generated from");
    assert!(host.candidates().await.is_empty(), "no candidate is recorded");
    for session_id in [SESSION, OTHER] {
        assert_eq!(host.settled(session_id).await, None);
        assert_eq!(host.frozen(session_id).await, None);
        assert_eq!(
            host.answer_cursors(session_id)
                .await
                .and_then(|cursors| cursors.frozen_seq),
            None,
            "every shard a Session froze is given back"
        );
    }
    assert_eq!(report.release_code, None, "every release succeeded");
}

#[tokio::test]
async fn a_control_change_during_generation_settles_nothing() {
    // Blocks the regression where the control record is trusted across the model call: the pass
    // reads it before it freezes and never again, so a scope that was disabled or moved to a new
    // control generation while the model was working would still have its interval settled and its
    // candidates stored against a scope that no longer exists. Every difference is refused with its
    // own code, both frozen bounds are given back and nothing is stored or settled.
    for change in [ControlChange::Generation, ControlChange::Disabled] {
        let host = boot(true, Some(REFERENCE), WorkspaceModelResolution::Resolved).await;
        write_session(&host.sessions_root, SESSION, WORKSPACE, &turns(2)).await;
        host.record_answer(SESSION, "answer-1", "a typed answer").await;
        let generator =
            FakeGenerator::returning(reply_citing(&[&identity(0).message_id], "one rule"));
        // The record is rewritten while the pass is inside its one generation: after it froze both
        // bounds and before the reply can be stored or a cursor can move.
        let control_root = host.fixture.paths.workspace_intelligence_control_dir();
        generator.during(move || {
            let document = single_document(&control_root);
            let mut stored: Value = serde_json::from_slice(
                &std::fs::read(&document).expect("the control record is stored"),
            )
            .expect("the control record is JSON");
            match change {
                ControlChange::Generation => {
                    let next = stored["control_generation"]
                        .as_u64()
                        .expect("the generation is a number")
                        + 1;
                    stored["control_generation"] = json!(next);
                }
                ControlChange::Disabled => stored["enabled"] = json!(false),
            }
            std::fs::write(
                &document,
                serde_json::to_vec(&stored).expect("the changed record serializes"),
            )
            .expect("the control record is changed");
        });

        let report = run(&host, &generator).await;

        assert_eq!(report.code, "control_changed", "{change:?}");
        assert_eq!(generator.calls(), 1, "{change:?}: the check costs no extra call");
        assert!(
            host.candidates().await.is_empty(),
            "{change:?}: no candidate is stored for a scope that changed"
        );
        assert_eq!(
            host.settled(SESSION).await,
            None,
            "{change:?}: the interval stays pending"
        );
        assert_eq!(
            host.frozen(SESSION).await,
            None,
            "{change:?}: the prompt bound is given back"
        );
        assert_eq!(
            host.answer_cursors(SESSION)
                .await
                .and_then(|cursors| cursors.settled_seq),
            None,
            "{change:?}: the answer shard settles nothing"
        );
        assert_eq!(
            host.answer_cursors(SESSION)
                .await
                .and_then(|cursors| cursors.frozen_seq),
            None,
            "{change:?}: the answer shard is given back"
        );
        assert_eq!(report.released, 2, "{change:?}");
    }
}

#[tokio::test]
async fn an_answer_over_128_kib_is_excluded_with_a_reason_and_does_not_block() {
    // Blocks an unsendable answer stalling its Session: the answer store already classifies a record
    // above its own send bound, so the pass leaves it out of the batch, reports the exclusion, and
    // settles the rest of the interval. Nothing is lost - the record stays in the store - and the
    // prompts of the same Session are learned as usual.
    let host = boot(true, Some(REFERENCE), WorkspaceModelResolution::Resolved).await;
    write_session(&host.sessions_root, SESSION, WORKSPACE, &turns(2)).await;
    let over = "x".repeat(129 * 1024);
    host.record_answer(SESSION, "answer-over", &over).await;
    let generator = FakeGenerator::returning(reply_citing(&[&identity(0).message_id], "one rule"));

    let report = run(&host, &generator).await;

    assert_eq!(report.code, SCAN_GENERATED_CODE);
    assert_eq!(
        report.answers_excluded, 1,
        "the answer is counted under its own exclusion class"
    );
    assert_eq!(
        report.answers_sent, 0,
        "an answer the store will never send is not in the batch"
    );
    assert_eq!(report.prompts_sent, 2, "the prompts of the same Session still travel");
    assert_eq!(generator.calls(), 1, "the pass still generates");
    assert_eq!(report.sessions_settled, 1, "the Session still settles");
    assert_eq!(host.settled(SESSION).await, Some(1));
    let cursors = host
        .answer_cursors(SESSION)
        .await
        .expect("the answer cursor exists");
    assert_eq!(
        cursors.settled_seq,
        Some(1),
        "the shard settles: its span is covered, with the oversize record excluded"
    );
    assert_eq!(cursors.frozen_seq, None, "the shard's freeze is consumed");
    assert_eq!(
        host.frozen(SESSION).await,
        None,
        "the prompt bound is consumed, not released"
    );
    assert_eq!(report.released, 0, "a settling pass releases nothing");
}

#[tokio::test]
async fn the_pass_request_bound_refuses_an_oversized_batch_with_its_own_code() {
    // Blocks one request assembling more payload than the pass may send. The oversized part is the
    // **ids**, never the text: the batch's item text here is a few hundred bytes, far inside the
    // text budget, while every item carries a workspace id of its own, and 32 of them cross the 1
    // MiB request ceiling on their own. That is the shape the two bounds leave room for - a
    // text-saturating batch is what the text budget exists to prevent - so this case proves the
    // request guard itself, independently of the text budget.
    //
    // An id is not a path component of any store this pass opens (control, sidecar, answers and
    // candidates are all filed under a digest), and the record's root is the short name beside it.
    let workspace_id = "w".repeat(34 * 1024);
    let fixture = Fixture::new().await;
    fixture
        .publish(vec![local_record(&fixture, &workspace_id, WORKSPACE)])
        .await;
    let host_id = fixture.anchor().await;
    let scope = fixture.scope(&host_id, &workspace_id);
    let binding = fixture.binding(&host_id, &workspace_id).await;
    fixture
        .seed_control(&scope, true, Some(Fixture::bound_policy(&binding)))
        .await;
    seed_model_ref(&fixture, &scope, REFERENCE).await;
    let _resolution = install_rules_model_resolution_for_tests(
        &fixture.paths,
        WorkspaceModelResolution::Resolved,
    );
    let _first_pass = super::super::pauses::defer_first_pass(fixture.paths.user_root_dir());
    let host = WorkspaceIntelligenceHost::bootstrap_with_options(
        Arc::clone(&fixture.paths),
        source(),
        WorkspaceIntelligenceHostSurface::Desktop,
        RuntimeDeployment::Embedded,
        options(sleeping()),
    )
    .await;
    let sessions_root = fixture
        .paths
        .project_sessions_dir(&fixture.dir.path().join(WORKSPACE));
    let wide = turns(MAX_PASS_ITEMS);
    write_session(&sessions_root, SESSION, &workspace_id, &wide).await;
    let generator = FakeGenerator::returning(empty_reply());

    let report = scan_rules_once(
        &fixture.paths,
        &host,
        &workspace_id,
        generator.as_ref(),
        &AllUniqueDedup,
    )
    .await;

    assert_eq!(report.code, SCAN_REQUEST_TOO_LARGE_CODE);
    assert_eq!(
        report.prompts_sent, MAX_PASS_ITEMS,
        "the batch was full and legal: only the assembled request crossed its ceiling"
    );
    assert_eq!(
        generator.calls(),
        0,
        "no request is assembled and sent over the ceiling"
    );
    let sidecar = RulesSidecarStore::new(
        fixture.paths.workspace_intelligence_rules_sidecar_dir(),
        vec![RULES_SIDECAR_SCHEMA_VERSION],
    );
    let cursors = sidecar
        .read(&scope)
        .await
        .expect("the sidecar reads")
        .and_then(|snapshot| snapshot.sessions.get(SESSION).cloned());
    assert!(
        cursors.as_ref().and_then(|cursors| cursors.settled.as_ref()).is_none(),
        "nothing advances"
    );
    assert!(
        cursors.as_ref().and_then(|cursors| cursors.frozen.as_ref()).is_none(),
        "no prompt bound is left frozen"
    );
    assert_eq!(
        report.released, 1,
        "the one bound the pass froze is given back, none stays pinned"
    );
    assert_eq!(report.release_code, None, "the release succeeded");
    let stored = read_candidates(
        &fixture.paths.workspace_intelligence_rules_candidates_dir(),
        &scope,
        &workspace_id,
    )
    .await
    .expect("the candidate document reads");
    assert!(stored.is_none(), "no candidate document is created");
}

#[tokio::test]
async fn a_full_budget_batch_still_assembles_under_the_request_bound() {
    // Blocks the permanent stall the two equal bounds used to cause: a batch that fills the text
    // budget exactly is assembled, sent, and settles. The item count comes from the budget itself,
    // so this case fails the moment the text budget is raised back up to the request bound.
    let host = boot(true, Some(REFERENCE), WorkspaceModelResolution::Resolved).await;
    assert_eq!(
        MAX_PASS_TOTAL_BYTES % MAX_PASS_ITEM_BYTES,
        0,
        "the fixture fills the text budget with whole items"
    );
    let count = MAX_PASS_TOTAL_BYTES / MAX_PASS_ITEM_BYTES;
    let text = "x".repeat(MAX_PASS_ITEM_BYTES);
    let wide: Vec<DialogTurnData> = (0..count).map(|index| turn(SESSION, index, &text)).collect();
    write_session(&host.sessions_root, SESSION, WORKSPACE, &wide).await;
    let generator = FakeGenerator::returning(empty_reply());

    let report = run(&host, &generator).await;

    assert_ne!(
        report.code, SCAN_REQUEST_TOO_LARGE_CODE,
        "a batch inside the text budget must never be refused for its request size"
    );
    assert_eq!(report.code, SCAN_NO_CANDIDATES_CODE);
    assert_eq!(report.prompts_sent, count, "the whole budget was sent");
    let prompts = generator.prompts();
    assert_eq!(prompts.len(), 1, "one request, one generation");
    let prompt = &prompts[0];
    assert!(
        prompt.user.len() >= MAX_PASS_TOTAL_BYTES,
        "the batch really carried the whole text budget"
    );
    assert!(
        prompt.user.len() + prompt.system.len() <= MAX_PASS_REQUEST_BYTES,
        "and the assembled request still fits the request bound"
    );
    assert_eq!(
        host.settled(SESSION).await,
        Some(count - 1),
        "the input settles, so the same batch is never sent twice"
    );
}

#[test]
fn the_two_bounds_cannot_drift() {
    // The learning item bound is the store's own send bound: an item this pass could admit but the
    // store could never hand over, or the reverse, would be two policies disagreeing about one
    // record.
    assert_eq!(
        MAX_PASS_ITEM_BYTES, MAX_ITEM_SEND_BYTES,
        "the item bound is the store's send bound"
    );
    assert_eq!(
        MAX_PASS_REQUEST_BYTES,
        1024 * 1024,
        "one request carries at most 1 MiB of payload"
    );
    // The text budget must leave the request real headroom: the system message, the JSON framing
    // and every item id are part of the request but not of the text budget, and a budget equal to
    // the request bound would make a text-saturating batch permanently unsendable.
    assert_eq!(
        MAX_PASS_TOTAL_BYTES,
        768 * 1024,
        "the text budget is 768 KiB"
    );
    assert!(
        MAX_PASS_TOTAL_BYTES < MAX_PASS_REQUEST_BYTES,
        "a text-saturating batch can never reach the request bound"
    );
    assert_eq!(
        MAX_PASS_REQUEST_BYTES - MAX_PASS_TOTAL_BYTES,
        256 * 1024,
        "the headroom the framing and ids of one full batch are paid from"
    );
}

#[tokio::test]
async fn a_hung_classifier_does_not_hold_the_pass() {
    // Blocks a classifier pinning the pass - and with it this scope's registration, and with that
    // this scope's own scan, reset and settings writes - for as long as the process lives. The
    // deadline is a parameter of the pass, so this case states a short one; the outer timeout is
    // what turns a regression into a failing case instead of a hung suite.
    let host = boot(true, Some(REFERENCE), WorkspaceModelResolution::Resolved).await;
    write_session(&host.sessions_root, SESSION, WORKSPACE, &turns(2)).await;
    let generator = FakeGenerator::returning(reply_citing(
        &[&identity(0).message_id],
        "prefer unit tests",
    ));

    let report = tokio::time::timeout(
        Duration::from_secs(10),
        scan_rules_once_with_deadline(
            &host.fixture.paths,
            &host.host,
            WORKSPACE,
            generator.as_ref(),
            &HungDedup,
            Duration::from_millis(500),
        ),
    )
    .await
    .expect("the pass returns instead of waiting for a hung classifier");

    assert_eq!(
        report.dedup_code.as_deref(),
        Some(GENERATOR_TIMEOUT_CODE),
        "the classifier's own timeout is what the pass reports"
    );
    assert_eq!(
        report.code, SCAN_GENERATED_CODE,
        "a classification never gates progress: the pass still succeeded"
    );
    assert_eq!(report.candidates, 1);
    assert_eq!(
        host.candidates().await.len(),
        1,
        "the proposal stays pending, recorded but unclassified"
    );
    assert!(
        host.increments().await.is_empty(),
        "no verdict is written for a classification that never answered"
    );
    assert_eq!(
        host.settled(SESSION).await,
        Some(1),
        "the input settles anyway: nothing is re-sent because a classifier hung"
    );
}

#[tokio::test]
async fn a_generation_that_exceeds_the_deadline_releases_and_advances_nothing() {
    // Blocks a generation holding the pass, its fence and its frozen bounds forever. The deadline
    // is a parameter of the pass - the production entry states the 120 s default - so this case
    // states milliseconds and drives a double that answers after it.
    let host = boot(true, Some(REFERENCE), WorkspaceModelResolution::Resolved).await;
    write_session(&host.sessions_root, SESSION, WORKSPACE, &turns(2)).await;
    host.record_answer(SESSION, "answer-1", "a typed answer").await;
    let slow = SlowGenerator::sleeping(Duration::from_millis(50));

    let report = scan_rules_once_with_deadline(
        &host.fixture.paths,
        &host.host,
        WORKSPACE,
        &slow,
        &AllUniqueDedup,
        Duration::from_millis(5),
    )
    .await;

    assert_eq!(report.code, GENERATOR_TIMEOUT_CODE);
    assert_eq!(slow.calls(), 1, "one attempt, never a retry");
    assert!(host.candidates().await.is_empty(), "no candidate is stored");
    assert_eq!(host.settled(SESSION).await, None, "nothing settles");
    assert_eq!(
        host.frozen(SESSION).await,
        None,
        "the prompt bound is given back, not pinned"
    );
    assert_eq!(
        host.answer_cursors(SESSION)
            .await
            .and_then(|cursors| cursors.frozen_seq),
        None,
        "the answer shard is given back too"
    );
    assert_eq!(report.released, 2);
    assert_eq!(report.release_code, None);
}

/// Blocks the regression a real user hit: twelve Sessions of one workspace, each with a readable
/// `metadata.json`, a `turn-catalog.json` that names its own Session and carries an empty `entries`
/// list, and real turn files on disk. The derived catalog was treated as the authority for "does
/// this Session have turns", so the pass answered `no_input` with `sessions_scanned == 0` and asked
/// no model at all.
#[tokio::test]
async fn a_workspace_whose_catalogs_name_no_turn_is_read_from_the_turn_files() {
    let host = boot(true, Some(REFERENCE), WorkspaceModelResolution::Resolved).await;
    let session_ids: Vec<String> = (0..12).map(|index| format!("session-{index:02}")).collect();
    for session_id in &session_ids {
        let turns = session_turns(session_id, 1);
        write_session_with_catalog(
            &host.sessions_root,
            session_id,
            WORKSPACE,
            &turns,
            CatalogShape::Empty,
        )
        .await;
    }
    let first = turn(&session_ids[0], 0, "prompt 0");
    let generator = FakeGenerator::returning(reply_citing(
        &[&turn_identity(&first).message_id],
        "run the focused test first",
    ));

    let report = run(&host, &generator).await;

    assert_eq!(
        report.sessions_listed, 12,
        "every fixture Session belongs to the workspace"
    );
    assert_eq!(
        report.code, SCAN_GENERATED_CODE,
        "an empty catalog is not an empty Session"
    );
    assert_eq!(report.sessions_scanned, 12, "every Session's turns are read");
    assert_eq!(report.prompts_examined, 12);
    assert_eq!(report.prompts_sent, 12);
    assert_eq!(generator.calls(), 1, "the model is asked exactly once");
    assert_eq!(report.sessions_without_turns, 0);
    assert_eq!(report.sessions_inconsistent, 0);
    assert!(report.source_codes.is_empty());
}

/// The documents a Session may lose and regrow: the product deletes them as caches and rebuilds
/// them, so none of them may ever be the evidence that a turn exists.
///
/// Any future `*_catalog`, `*_index` or `*_cache` document belongs on this list - that is the whole
/// point of keeping it here rather than spelling the names inside the one case that reads it.
const DERIVED_SESSION_DOCUMENTS: [&str; 1] = ["turn-catalog.json"];

/// The behaviour nail for the twelve-Session defect: a fully populated Session still reads every one
/// of its turns after every derived document is deleted.
///
/// Against the shipped code this is a characterization nail - it passes - and that is what makes it
/// valuable: it states the property the defect violated in the one form that cannot be satisfied by
/// accident. It would have caught the shipped defect (positions taken from the derived catalog
/// alone: `no_input` with the turn files untouched), any future reader that re-derives existence
/// from a cache, and any new derived document added to the list above that a reader starts to rely
/// on.
#[tokio::test]
async fn deleting_every_derived_document_still_reads_every_turn() {
    let host = boot(true, Some(REFERENCE), WorkspaceModelResolution::Resolved).await;
    write_session_with_catalog(
        &host.sessions_root,
        SESSION,
        WORKSPACE,
        &turns(3),
        CatalogShape::Exact,
    )
    .await;
    let session_dir = host.sessions_root.join(SESSION);
    for document in DERIVED_SESSION_DOCUMENTS {
        let path = session_dir.join(document);
        std::fs::remove_file(&path)
            .unwrap_or_else(|error| panic!("the fixture must hold {}: {error}", path.display()));
        assert!(
            !path.exists(),
            "the derived document is gone before the pass runs"
        );
    }
    let generator = FakeGenerator::returning(reply_citing(
        &[&identity(0).message_id],
        "run the focused test first",
    ));

    let report = run(&host, &generator).await;

    assert_eq!(
        report.code, SCAN_GENERATED_CODE,
        "a Session whose caches are gone is still a Session with turns"
    );
    assert_eq!(report.sessions_listed, 1);
    assert_eq!(report.sessions_scanned, 1);
    assert_eq!(report.sessions_without_turns, 0);
    assert_eq!(report.sessions_inconsistent, 0, "nothing faulted");
    assert_eq!(
        report.prompts_examined, 3,
        "every stored turn is examined, not just the first"
    );
    assert_eq!(report.prompts_sent, 3);
    let sent = generator
        .prompts()
        .into_iter()
        .next()
        .expect("the fixture sends one request");
    for index in 0..3 {
        assert!(
            sent.user.contains(&identity(index).message_id),
            "turn {index} is in the request itself, so \"every turn\" is really checked"
        );
    }
    assert_eq!(
        host.settled(SESSION).await,
        Some(2),
        "the interval settles on the last stored turn"
    );
}

/// Blocks the regression where pruning a Session's turn files before its catalog is refreshed turns
/// a lost record into an idle Session.
///
/// The owner deletes turn files first and refreshes the derived catalog afterwards, and a failed
/// refresh only warns, so a Session can be left claiming turns no file holds. The pass must answer
/// `source_unreadable` and count the Session as inconsistent, not report `no_input` with every
/// diagnostic at zero.
#[tokio::test]
async fn an_emptied_turn_set_with_a_claiming_catalog_is_not_no_input() {
    let host = boot(true, Some(REFERENCE), WorkspaceModelResolution::Resolved).await;
    write_session_with_catalog(
        &host.sessions_root,
        SESSION,
        WORKSPACE,
        &turns(1),
        CatalogShape::Exact,
    )
    .await;
    let turns_dir = SessionStorageLayout::new(&host.sessions_root).turns_dir(SESSION);
    std::fs::remove_dir_all(&turns_dir).expect("prune the fixture turn files");
    let generator = FakeGenerator::returning(empty_reply());

    let report = run(&host, &generator).await;

    assert_eq!(
        report.code, SCAN_SOURCE_UNREADABLE_CODE,
        "a claimed record that is gone is a read fault, not an idle workspace"
    );
    assert_eq!(report.sessions_inconsistent, 1);
    assert_eq!(report.sessions_without_turns, 0);
    assert_eq!(
        report.source_codes,
        vec![SCAN_SOURCE_UNREADABLE_CODE.to_owned()]
    );
    assert_eq!(generator.calls(), 0, "no model is asked without input");
    assert_eq!(host.settled(SESSION).await, None, "nothing settles");
}

/// Blocks the regression where a Session whose `turns` directory cannot be enumerated is reported as
/// an empty Session: the pass has to name the fault and answer with its own code instead of
/// `no_input`.
#[tokio::test]
async fn an_inconsistent_session_is_named_instead_of_read_as_empty() {
    let host = boot(true, Some(REFERENCE), WorkspaceModelResolution::Resolved).await;
    write_session_with_catalog(
        &host.sessions_root,
        SESSION,
        WORKSPACE,
        &turns(1),
        CatalogShape::Exact,
    )
    .await;
    let turns_dir = SessionStorageLayout::new(&host.sessions_root).turns_dir(SESSION);
    std::fs::remove_dir_all(&turns_dir).expect("remove the fixture turns directory");
    std::fs::write(&turns_dir, b"not a directory").expect("write a file where turns belong");
    let generator = FakeGenerator::returning(empty_reply());

    let report = run(&host, &generator).await;

    assert_eq!(
        report.code, SCAN_SESSION_SOURCE_INCONSISTENT_CODE,
        "an unreadable turn set is a fault, not an idle workspace"
    );
    assert_eq!(report.sessions_listed, 1);
    assert_eq!(report.sessions_inconsistent, 1);
    assert_eq!(report.sessions_without_turns, 0);
    assert_eq!(report.source_codes, vec![SCAN_SESSION_SOURCE_INCONSISTENT_CODE.to_owned()]);
    assert_eq!(generator.calls(), 0, "no model is asked without input");
    assert_eq!(host.settled(SESSION).await, None, "nothing settles");
}

/// The other half of the same distinction: a Session that genuinely stores no turn is counted as
/// such and still answers `no_input`, so a pass can tell an empty workspace from a broken one.
#[tokio::test]
async fn a_workspace_that_genuinely_stores_no_turn_still_reports_no_input() {
    let host = boot(true, Some(REFERENCE), WorkspaceModelResolution::Resolved).await;
    write_session_with_catalog(
        &host.sessions_root,
        SESSION,
        WORKSPACE,
        &[],
        CatalogShape::Empty,
    )
    .await;
    let generator = FakeGenerator::returning(empty_reply());

    let report = run(&host, &generator).await;

    assert_eq!(report.code, SCAN_NO_INPUT_CODE);
    assert_eq!(report.sessions_without_turns, 1, "the Session stores no turn");
    assert_eq!(report.sessions_inconsistent, 0);
    assert!(report.source_codes.is_empty());
    assert_eq!(generator.calls(), 0);
}

/// Blocks the regression where the cache is believed over the files: a Session whose catalog is
/// missing, stale or incomplete is still read, in the turn files' own ascending order.
#[tokio::test]
async fn a_degraded_catalog_does_not_hide_the_stored_turns() {
    for (name, shape) in [
        ("missing", CatalogShape::Missing),
        ("incomplete", CatalogShape::Incomplete),
        ("stale", CatalogShape::Positions(vec![0])),
    ] {
        let host = boot(true, Some(REFERENCE), WorkspaceModelResolution::Resolved).await;
        write_session_with_catalog(
            &host.sessions_root,
            SESSION,
            WORKSPACE,
            &turns(3),
            shape,
        )
        .await;
        let generator = FakeGenerator::returning(reply_citing(
            &[&identity(0).message_id],
            "run the focused test first",
        ));

        let report = run(&host, &generator).await;

        assert_eq!(
            report.code, SCAN_GENERATED_CODE,
            "a {name} catalog does not hide the turn files"
        );
        assert_eq!(report.prompts_examined, 3, "a {name} catalog skips no turn");
        assert_eq!(report.sessions_scanned, 1);
        assert_eq!(host.settled(SESSION).await, Some(2), "the interval settles");
    }
}

// =============================================================================
// ADMISSION — a real-shaped workspace, and which sources are learned.
//
// These cases started as the diagnosis of a reported panel that showed
// `no_input` with `sessionsListed = 12`, `sessionsScanned = 0` and every other
// counter zero. The read side was proven innocent: it reads every stored turn.
// Admission was the whole answer - only a `desktop_ui` provenance record was
// admitted, and a message written before the provenance key existed (or by a
// queued prompt, which is recorded without one) was refused as
// `missing_provenance`. Admission is now a closed deny-list instead: every
// source is learned except the four that no human act produces, and a message
// with no record at all is admitted.
//
// Every case builds a Session in the shape the owner actually persists, drives
// the real entry, and asserts the read side, the per-turn verdict, the pass
// counters and the report code - so the answer stays evidence, not opinion.
// =============================================================================

use crate::service::workspace_intelligence::rules_contract::{
    RulesLearningBounds, RulesSessionProvenance,
};
use crate::service::workspace_intelligence::rules_cursor::{
    freeze_upper_bound, RulesCursorBounds,
};
use crate::service::workspace_intelligence::rules_input::project_turn;
use crate::service::workspace_intelligence::rules_pass::{MAX_PASS_RAW_TURNS, MAX_PASS_SESSIONS};
use crate::service::workspace_intelligence::session_source::{
    read_session_interval, SessionIntervalBounds, SessionIntervalRead,
};
use openbitfun_core_types::SessionKind;
use openbitfun_services_core::workspace_intelligence_rules_sidecar::RulesCursorPoint;

/// Turns every diagnostic Session stores.
const DIAGNOSTIC_TURNS: usize = 4;

/// The stable turn id the owner writes for one position.
fn real_turn_id(session_id: &str, index: usize) -> String {
    format!("dialog_1794900000000_{session_id}_{index}")
}

/// The provenance facts the pass projects one Session under.
///
/// It is the attribution the listing already performed: this workspace's own top-level standard
/// Session.
fn diagnostic_provenance(session_id: &str) -> RulesSessionProvenance {
    RulesSessionProvenance {
        workspace_id: WORKSPACE.to_owned(),
        session_id: session_id.to_owned(),
        session_scope_matches: true,
        session_kind: SessionKind::Standard,
        has_parent_relationship: false,
    }
}

/// One persisted turn record in the exact shape the owner writes it.
///
/// `schema_version: 2`, a snake_case schema tag and camelCase fields, `kind: "user_dialog"`, the
/// four `userMessage` fields, `modelRounds`, the timing pair, `tokenUsage`, `finishReason`,
/// `hasFinalResponse` and `status`. `userMessage.metadata` carries only the keys a real turn carries
/// (the runtime and policy facts); `provenance` is added at that same top level when a case states
/// one, exactly where the owner puts it.
fn real_shaped_turn(session_id: &str, index: usize, provenance: Option<Value>) -> Value {
    let timestamp = 1_794_900_000_000u64 + index as u64;
    let mut metadata = json!({
        "resolved_permission_mode": "full_access",
        "runtime_model_binding_fingerprint": "24c13d7736b4ebb70ab9dc7b9e5b14a51f21a4419a75bc4e14bf85c403dc5009",
        "runtime_reasoning_fingerprint": "cfa3b79f70164fde3f2182c1b403d9fe622240335624f78cbaffde329db27660",
        "runtime_reasoning_preset": "xhigh",
        "runtime_reasoning_selection": "xhigh",
        "runtime_resolved_model_id": "gpt-6.1-sol",
    });
    if let Some(provenance) = provenance {
        metadata[USER_MESSAGE_PROVENANCE_METADATA_KEY] = provenance;
    }
    json!({
        "schema_version": 2,
        "turnId": real_turn_id(session_id, index),
        "turnIndex": index,
        "sessionId": session_id,
        "timestamp": timestamp,
        "kind": "user_dialog",
        "agentType": "Ultimate",
        "userMessage": {
            "id": format!("{session_id}-message-{index}"),
            "content": format!("read-only investigation turn {index}"),
            "timestamp": timestamp,
            "metadata": metadata,
        },
        "modelRounds": [],
        "startTime": timestamp,
        "endTime": timestamp + 1_000,
        "tokenUsage": {
            "inputTokens": 10,
            "outputTokens": 5,
            "cachedTokens": 0,
            "totalTokens": 15,
            "timestamp": timestamp,
        },
        "finishReason": "complete",
        "hasFinalResponse": true,
        "status": "completed",
    })
}

/// The derived catalog in the shape the owner writes it: camelCase, non-empty and complete.
fn real_shaped_catalog(session_id: &str, indices: &[usize]) -> Value {
    let entries: Vec<Value> = indices
        .iter()
        .enumerate()
        .map(|(ordinal, index)| {
            json!({
                "ordinal": ordinal,
                "storageTurnIndex": index,
                "turnId": real_turn_id(session_id, *index),
                "preview": format!("read-only investigation turn {index}"),
                "previewTruncated": false,
            })
        })
        .collect();
    json!({
        "schemaVersion": 1,
        "sessionId": session_id,
        "revision": "v2-diagnostic",
        "totalTurnCount": indices.len(),
        "complete": true,
        "entries": entries,
    })
}

/// The provenance record the owner writes for one submission kind, spelled exactly as it persists it.
fn provenance_record(kind: &str) -> Value {
    json!({
        "schema_version": CURRENT_USER_MESSAGE_PROVENANCE_SCHEMA_VERSION,
        "kind": kind,
    })
}

/// Writes one Session the way the owner leaves it: owner-written metadata and index entry, a real
/// non-empty derived catalog and one canonical turn file per position.
///
/// `with_provenance` names the positions that carry a provenance record and which one.
async fn write_real_shaped_session(
    root: &Path,
    session_id: &str,
    with_provenance: &[(usize, Value)],
) {
    let layout = SessionStorageLayout::new(root);
    let indices: Vec<usize> = (0..DIAGNOSTIC_TURNS).collect();
    // The metadata and the index entry come from the owner's own store: this is the half the pass
    // attributes the Session by, so it must not be hand-written here.
    write_session(root, session_id, WORKSPACE, &[]).await;
    std::fs::write(
        layout.turn_catalog_path(session_id),
        serde_json::to_vec(&real_shaped_catalog(session_id, &indices))
            .expect("the real-shaped catalog serializes"),
    )
    .expect("write the real-shaped catalog");
    std::fs::create_dir_all(layout.turns_dir(session_id)).expect("create the turns directory");
    for index in &indices {
        let provenance = with_provenance
            .iter()
            .find(|(at, _)| at == index)
            .map(|(_, value)| value.clone());
        std::fs::write(
            layout.turn_path(session_id, *index),
            serde_json::to_vec(&real_shaped_turn(session_id, *index, provenance))
                .expect("the real-shaped turn serializes"),
        )
        .expect("write the real-shaped turn");
    }
}

/// The learning bounds the pass projects one turn under, read from the pass's own constants.
fn diagnostic_learning_bounds() -> RulesLearningBounds {
    RulesLearningBounds {
        max_items: MAX_PASS_ITEMS,
        max_total_bytes: MAX_PASS_TOTAL_BYTES,
        max_item_bytes: MAX_PASS_ITEM_BYTES,
    }
}

/// The pager bounds the pass freezes one Session's interval under.
fn diagnostic_cursor_bounds() -> RulesCursorBounds {
    let learning = diagnostic_learning_bounds();
    RulesCursorBounds {
        max_sessions: MAX_PASS_SESSIONS,
        max_items: learning.max_items,
        max_total_bytes: learning.max_total_bytes,
        max_item_bytes: learning.max_item_bytes,
    }
}

/// The read bounds the pass reads one Session's interval under: the page's own plus the IO ceiling.
fn diagnostic_read_bounds() -> SessionIntervalBounds {
    let pager = diagnostic_cursor_bounds();
    SessionIntervalBounds {
        max_items: pager.max_items,
        max_total_bytes: pager.max_total_bytes,
        max_item_bytes: pager.max_item_bytes,
        max_raw_turns: MAX_PASS_RAW_TURNS,
    }
}

/// What the read side did with one Session, before any model is considered.
struct DiagnosticRead {
    /// The read the pass probes with: `probe_upper()`, i.e. `usize::MAX`, so the walk stops on its
    /// own budget, a hole or its IO ceiling.
    probe: SessionIntervalRead,
    /// The upper bound the freeze named over the probe's turns, if it named one.
    freeze: Option<RulesCursorPoint>,
    /// The read the pass then performs over the interval it froze - the one whose turns are actually
    /// offered to the projection.
    bounded: Option<SessionIntervalRead>,
    /// One code per offered turn: `admitted`, or the projection's rejection code.
    reasons: Vec<&'static str>,
}

/// Reads one Session the way the pass does: probe, freeze, then read the interval the freeze named,
/// and project every turn that interval returned.
fn diagnostic_read(host: &PassHost, session_id: &str) -> DiagnosticRead {
    let provenance = diagnostic_provenance(session_id);
    let bounds = diagnostic_read_bounds();
    let probe = read_session_interval(
        &host.sessions_root,
        session_id,
        &provenance,
        None,
        // The pass's own probe: a position far enough ahead that the walk stops on its own budget,
        // a hole or its IO ceiling rather than on this number.
        &RulesCursorPoint {
            turn_index: usize::MAX,
            turn_id: String::new(),
            message_id: String::new(),
            revision: String::new(),
        },
        &bounds,
    )
    .expect("a real-shaped Session is attributable");
    let freeze = freeze_upper_bound(&probe.turns, None, &diagnostic_cursor_bounds());
    let bounded = freeze.as_ref().map(|upper| {
        read_session_interval(
            &host.sessions_root,
            session_id,
            &provenance,
            None,
            upper,
            &bounds,
        )
        .expect("the interval the freeze named is readable")
    });
    let learning = diagnostic_learning_bounds();
    let reasons = bounded
        .as_ref()
        .unwrap_or(&probe)
        .turns
        .iter()
        .map(|turn| match project_turn(turn, &provenance, &learning) {
            Ok(_) => "admitted",
            Err(rejection) => rejection.reason.code(),
        })
        .collect();
    DiagnosticRead {
        probe,
        freeze,
        bounded,
        reasons,
    }
}

/// Prints the read side: what was read, what the freeze named, and why each turn was refused.
///
/// A position the read refused is decoded straight from disk afterwards, so the output says *why*
/// the record was refused - a shape this fixture got wrong, or a record the read genuinely could not
/// prove - instead of only naming the position.
fn print_read_side(root: &Path, label: &str, session_id: &str, diagnostic: &DiagnosticRead) {
    println!("[{label}] read side of {session_id}:");
    for (name, read) in [
        ("probe (probe_upper)", Some(&diagnostic.probe)),
        ("bounded (frozen upper)", diagnostic.bounded.as_ref()),
    ] {
        let Some(read) = read else {
            println!("  {name}: not read");
            continue;
        };
        println!(
            "  {name}: turns read = {} at positions {:?}",
            read.turns.len(),
            read.turns
                .iter()
                .map(|turn| turn.turn_index)
                .collect::<Vec<_>>()
        );
        println!(
            "    stores_no_turn = {}  gap = {:?}  unreadable = {:?}  deferred = {}  \
             raw_limit_reached = {}",
            read.stores_no_turn,
            read.gap.as_ref().map(|gap| gap.turn_index),
            read.unreadable
                .iter()
                .map(|identity| identity.turn_index)
                .collect::<Vec<_>>(),
            read.deferred,
            read.raw_limit_reached
        );
    }
    let layout = SessionStorageLayout::new(root);
    for identity in &diagnostic.probe.unreadable {
        let path = layout.turn_path(session_id, identity.turn_index);
        match std::fs::read(&path) {
            Ok(bytes) => match serde_json::from_slice::<DialogTurnData>(&bytes) {
                Ok(turn) => println!(
                    "  refused record at {} decoded (session {} index {}) but the read refused it",
                    identity.turn_index, turn.session_id, turn.turn_index
                ),
                Err(error) => println!(
                    "  refused record at {} does not decode: {error}",
                    identity.turn_index
                ),
            },
            Err(error) => println!(
                "  refused record at {} is unreadable: {error}",
                identity.turn_index
            ),
        }
    }
    println!(
        "  freeze_upper_bound = {:?}",
        diagnostic
            .freeze
            .as_ref()
            .map(|point| (point.turn_index, point.turn_id.clone()))
    );
    println!("  per-turn projection = {:?}", diagnostic.reasons);
}

/// Prints every counter one pass reported.
fn print_report(label: &str, report: &ScanReport) {
    println!("[{label}] pass report:");
    println!("  code = {}", report.code);
    println!(
        "  sessions_listed = {}  sessions_scanned = {}  sessions_settled = {}  sessions_pending = {}",
        report.sessions_listed, report.sessions_scanned, report.sessions_settled, report.sessions_pending
    );
    println!(
        "  prompts_examined = {}  prompts_sent = {}  prompts_excluded = {}",
        report.prompts_examined, report.prompts_sent, report.prompts_excluded
    );
    println!(
        "  answers_examined = {}  answers_sent = {}  answers_excluded = {}",
        report.answers_examined, report.answers_sent, report.answers_excluded
    );
    println!(
        "  sessions_without_turns = {}  sessions_inconsistent = {}  source_codes = {:?}",
        report.sessions_without_turns, report.sessions_inconsistent, report.source_codes
    );
    println!(
        "  candidates = {}  released = {}  release_code = {:?}  dedup_code = {:?}  store_code = {:?}",
        report.candidates,
        report.released,
        report.release_code,
        report.dedup_code,
        report.store_code
    );
}

/// The reported panel's own shape: a fully real-shaped Session with **no** provenance record
/// anywhere, which is what 211 of the user's turns look like.
///
/// Both halves are asserted: the read side reads every stored turn and the freeze names a real
/// upper bound, and every one of those turns is admitted - a record that was never written is not
/// evidence that a bot wrote the message, so the closed deny list is what decides.
#[tokio::test]
async fn a_real_shaped_session_without_provenance_is_learned() {
    let host = boot(true, Some(REFERENCE), WorkspaceModelResolution::Resolved).await;
    write_real_shaped_session(&host.sessions_root, SESSION, &[]).await;
    println!(
        "[A] sidecar state before the pass = {:?}",
        host.snapshot().await
    );

    let diagnostic = diagnostic_read(&host, SESSION);
    print_read_side(&host.sessions_root, "A", SESSION, &diagnostic);

    let generator = FakeGenerator::returning(reply_citing(
        &[&identity(1).message_id],
        "run the focused test first",
    ));
    let report = run(&host, &generator).await;
    print_report("A", &report);
    println!(
        "[A] generator calls = {}  settled after the pass = {:?}  frozen after the pass = {:?}",
        generator.calls(),
        host.settled(SESSION).await,
        host.frozen(SESSION).await
    );

    // (a) The read side does read the turns, and the freeze names a bound: nothing stops before the
    // projection.
    assert_eq!(
        diagnostic.probe.turns.len(),
        DIAGNOSTIC_TURNS,
        "the probe returns every stored turn of a real-shaped Session"
    );
    assert!(!diagnostic.probe.stores_no_turn);
    assert!(
        diagnostic.probe.unreadable.is_empty()
            && !diagnostic.probe.deferred
            && !diagnostic.probe.raw_limit_reached,
        "the probe stops for none of the read's own reasons"
    );
    assert_eq!(
        diagnostic.probe.gap.as_ref().map(|gap| gap.turn_index),
        Some(DIAGNOSTIC_TURNS),
        "the probe names the first position nobody stored, because its own bound is usize::MAX"
    );
    let bounded = diagnostic
        .bounded
        .as_ref()
        .expect("the freeze named an upper bound");
    assert_eq!(
        diagnostic.freeze.as_ref().map(|point| point.turn_index),
        Some(DIAGNOSTIC_TURNS - 1),
        "the freeze names the last stored turn"
    );
    assert_eq!(
        bounded.turns.len(),
        DIAGNOSTIC_TURNS,
        "the interval the pass actually reads carries every turn"
    );
    assert!(
        bounded.gap.is_none()
            && bounded.unreadable.is_empty()
            && !bounded.deferred
            && !bounded.raw_limit_reached,
        "the bounded read stops for none of its own reasons"
    );
    // (b) And every turn is admitted: a missing record is admitted by decision.
    assert_eq!(
        diagnostic.reasons,
        vec!["admitted"; DIAGNOSTIC_TURNS],
        "a message with no provenance record is admitted, so every turn here is learned"
    );
    assert_eq!(report.code, SCAN_GENERATED_CODE);
    assert_eq!(report.sessions_listed, 1);
    assert_eq!(report.sessions_read, 1, "the page was read");
    assert_eq!(report.sessions_scanned, 1, "the Session settles");
    assert_eq!(report.sessions_settled, 1);
    assert_eq!(report.sessions_pending, 0);
    assert_eq!(report.prompts_examined, DIAGNOSTIC_TURNS);
    assert_eq!(report.prompts_sent, DIAGNOSTIC_TURNS);
    assert_eq!(report.prompts_excluded, 0);
    assert_eq!(report.prompts_rejected, 0, "nothing here was refused");
    assert_eq!(
        report.admitted_unattested, DIAGNOSTIC_TURNS,
        "every admitted item came from a row with no record, which is reported but gates nothing"
    );
    assert!(report.rejection_counts.is_empty());
    assert_eq!(report.candidates, 1);
    assert_eq!(report.sessions_without_turns, 0, "it stores turns");
    assert_eq!(report.sessions_inconsistent, 0, "nothing faulted");
    assert!(report.source_codes.is_empty());
    assert_eq!(generator.calls(), 1);
    assert_eq!(host.settled(SESSION).await, Some(3), "the interval settles");
    assert_eq!(host.frozen(SESSION).await, None);
}

/// Every source the deny list does not name is learned, record or no record.
///
/// The list is closed and additive: `desktop_ui`, `desktop_api`, `remote_relay` and `cli` all reach
/// the generator, which is the difference between "we know a human typed this" and "nothing says a
/// bot did".
#[tokio::test]
async fn every_admitted_submission_kind_is_learned() {
    let host = boot(true, Some(REFERENCE), WorkspaceModelResolution::Resolved).await;
    write_real_shaped_session(
        &host.sessions_root,
        SESSION,
        &[
            (0, provenance_record("desktop_ui")),
            (1, provenance_record("desktop_api")),
            (2, provenance_record("remote_relay")),
            (3, provenance_record("cli")),
        ],
    )
    .await;

    let diagnostic = diagnostic_read(&host, SESSION);
    print_read_side(&host.sessions_root, "B", SESSION, &diagnostic);
    assert_eq!(
        diagnostic.reasons,
        vec!["admitted"; DIAGNOSTIC_TURNS],
        "no admitted kind is on the deny list"
    );

    let generator = FakeGenerator::returning(empty_reply());
    let report = run(&host, &generator).await;
    print_report("B", &report);

    assert_eq!(report.code, SCAN_NO_CANDIDATES_CODE);
    assert_eq!(report.prompts_examined, DIAGNOSTIC_TURNS);
    assert_eq!(report.prompts_sent, DIAGNOSTIC_TURNS);
    assert_eq!(report.prompts_rejected, 0);
    assert_eq!(
        report.admitted_unattested, 0,
        "every turn here carries a record, so none of the admitted material is unattested"
    );
    assert!(report.rejection_counts.is_empty());
    assert_eq!(report.sessions_read, 1);
    assert_eq!(report.sessions_scanned, 1);
    assert_eq!(report.sessions_settled, 1);
    assert_eq!(report.candidates, 0, "an empty reply stores no proposal");
    assert_eq!(generator.calls(), 1);
}

/// A denied kind is refused by name, and it does not poison the human turns of the same Session.
///
/// `bot` and `scheduled_job` are app-authored rows: they are refused, while the `desktop_ui` turn
/// and the turn with no record at all are learned in the same pass.
#[tokio::test]
async fn a_denied_submission_kind_is_refused_beside_the_human_turns() {
    let host = boot(true, Some(REFERENCE), WorkspaceModelResolution::Resolved).await;
    write_real_shaped_session(
        &host.sessions_root,
        SESSION,
        &[
            (0, provenance_record("bot")),
            (1, provenance_record("desktop_ui")),
            (2, provenance_record("scheduled_job")),
        ],
    )
    .await;

    let diagnostic = diagnostic_read(&host, SESSION);
    print_read_side(&host.sessions_root, "C", SESSION, &diagnostic);
    assert_eq!(
        diagnostic.reasons,
        vec![
            "denied_submission_kind",
            "admitted",
            "denied_submission_kind",
            "admitted"
        ],
        "a denied kind is named, and the missing record beside it is admitted"
    );

    let generator = FakeGenerator::returning(reply_citing(
        &[&identity(1).message_id],
        "run the focused test first",
    ));
    let report = run(&host, &generator).await;
    print_report("C", &report);

    assert_eq!(report.code, SCAN_GENERATED_CODE);
    assert_eq!(report.sessions_scanned, 1);
    assert_eq!(report.prompts_examined, 2, "only the two human turns are input");
    assert_eq!(report.prompts_sent, 2);
    assert_eq!(
        report.prompts_rejected, 2,
        "the two denied turns are counted as refusals, not as absent input"
    );
    assert_eq!(
        report.rejection_counts,
        vec![RulesRejectionCount {
            code: "denied_submission_kind",
            count: 2,
        }],
        "one row, in the pass's declared code order"
    );
    assert_eq!(
        report.admitted_unattested, 1,
        "the one admitted turn with no record is reported"
    );
    assert_eq!(report.candidates, 1);
    assert_eq!(report.sessions_inconsistent, 0, "a refused turn is not a source fault");
    assert_eq!(generator.calls(), 1);
}

/// Every kind on the deny list refuses every turn of the Session, and the pass says so instead of
/// reporting a workspace with nothing to read.
///
/// The refusal is deterministic - a fact of each record's own persisted provenance - so the interval
/// the pass covered settles on its own: no model is asked for a page that carries nothing to learn,
/// and the next pass has nothing left to read instead of re-reading the same refusals for ever.
#[tokio::test]
async fn every_denied_submission_kind_refuses_the_session() {
    for kind in ["scheduled_job", "bot", "agent_session", "sdk_host"] {
        let host = boot(true, Some(REFERENCE), WorkspaceModelResolution::Resolved).await;
        let records: Vec<(usize, Value)> = (0..DIAGNOSTIC_TURNS)
            .map(|index| (index, provenance_record(kind)))
            .collect();
        write_real_shaped_session(&host.sessions_root, SESSION, &records).await;

        let diagnostic = diagnostic_read(&host, SESSION);
        assert_eq!(
            diagnostic.reasons,
            vec!["denied_submission_kind"; DIAGNOSTIC_TURNS],
            "every turn submitted by {kind} is refused by that name"
        );

        let generator = FakeGenerator::returning(empty_reply());
        let report = run(&host, &generator).await;

        assert_eq!(
            report.code, SCAN_NO_LEARNABLE_INPUT_CODE,
            "{kind}: the turns were read and every one was refused, which is not `no_input`"
        );
        assert_eq!(report.sessions_listed, 1);
        assert_eq!(
            report.sessions_read, 1,
            "{kind}: the Session's page was read"
        );
        assert_eq!(
            report.sessions_scanned, 1,
            "{kind}: the covered interval settles without a generation"
        );
        assert_eq!(
            report.sessions_settled, 1,
            "{kind}: a deterministically refused interval is terminal, not pending"
        );
        assert_eq!(report.prompts_examined, 0);
        assert_eq!(report.prompts_rejected, DIAGNOSTIC_TURNS);
        assert_eq!(
            report.rejection_counts,
            vec![RulesRejectionCount {
                code: "denied_submission_kind",
                count: DIAGNOSTIC_TURNS,
            }],
            "{kind}: the report names the one reason it refused everything for"
        );
        assert_eq!(report.admitted_unattested, 0);
        assert_eq!(report.candidates, 0);
        assert_eq!(report.sessions_without_turns, 0, "it stores turns");
        assert_eq!(report.sessions_inconsistent, 0, "a refused turn is not a source fault");
        assert_eq!(
            generator.calls(),
            0,
            "{kind}: no model is asked for a page that carries nothing to learn"
        );
        assert_eq!(
            host.settled(SESSION).await,
            Some(DIAGNOSTIC_TURNS - 1),
            "{kind}: the interval the pass covered is settled"
        );
        assert_eq!(
            host.frozen(SESSION).await,
            None,
            "{kind}: the acceptance consumed the bound the pass froze"
        );
    }
}

/// A record that exists but cannot be read stays refused: a denied kind cannot be excluded from a
/// record this build does not understand, so admission fails closed.
#[tokio::test]
async fn an_unreadable_provenance_record_is_refused_fail_closed() {
    let host = boot(true, Some(REFERENCE), WorkspaceModelResolution::Resolved).await;
    write_real_shaped_session(
        &host.sessions_root,
        SESSION,
        &[(
            0,
            // A newer schema this build does not decode: written, so it cannot be treated as absent.
            json!({
                "schema_version": CURRENT_USER_MESSAGE_PROVENANCE_SCHEMA_VERSION + 1,
                "kind": "desktop_ui",
            }),
        )],
    )
    .await;

    let diagnostic = diagnostic_read(&host, SESSION);
    assert_eq!(
        diagnostic.reasons,
        vec![
            "unknown_provenance",
            "admitted",
            "admitted",
            "admitted"
        ],
        "an unreadable record loses admission instead of gaining it"
    );

    let generator = FakeGenerator::returning(empty_reply());
    let report = run(&host, &generator).await;
    assert_eq!(report.code, SCAN_NO_CANDIDATES_CODE);
    assert_eq!(report.sessions_read, 1);
    assert_eq!(report.sessions_scanned, 1, "the readable turns still settle");
    assert_eq!(report.prompts_examined, DIAGNOSTIC_TURNS - 1);
    assert_eq!(report.prompts_rejected, 1);
    assert_eq!(
        report.rejection_counts,
        vec![RulesRejectionCount {
            code: "unknown_provenance",
            count: 1,
        }],
        "an unreadable record is named as its own reason"
    );
    assert_eq!(report.candidates, 0);
    assert_eq!(generator.calls(), 1);
}

/// A workspace whose Session genuinely stores no turn is still `no_input`: there was nothing to
/// read, so nothing was refused.
#[tokio::test]
async fn a_session_with_no_turn_file_still_reports_no_input() {
    let host = boot(true, Some(REFERENCE), WorkspaceModelResolution::Resolved).await;
    write_session(&host.sessions_root, SESSION, WORKSPACE, &[]).await;

    let generator = FakeGenerator::returning(empty_reply());
    let report = run(&host, &generator).await;

    assert_eq!(report.code, SCAN_NO_INPUT_CODE);
    assert_eq!(report.sessions_listed, 1);
    assert_eq!(report.sessions_without_turns, 1);
    assert_eq!(report.sessions_inconsistent, 0);
    assert_eq!(
        report.sessions_read, 0,
        "a Session that stores no turn produces no page, so `no_input` is the honest answer"
    );
    assert_eq!(report.sessions_scanned, 0);
    assert_eq!(report.prompts_examined, 0);
    assert_eq!(report.prompts_rejected, 0, "nothing was read, so nothing was refused");
    assert!(report.rejection_counts.is_empty());
    assert_eq!(report.candidates, 0);
    assert_eq!(generator.calls(), 0);
    assert_eq!(host.settled(SESSION).await, None);
}

/// Blocks the regression where one Session's own read fault ends the pass and wipes what the
/// Sessions before it already answered.
///
/// The fault is isolated to its own Session: it is diagnosed, it is never settled, and the pass
/// carries on with the Sessions it can read - so the report carries what the earlier page said, and
/// the earlier Session really settles. The Sessions are listed in key order, so `session-a` is read
/// first and `session-b` is the fault.
#[tokio::test]
async fn a_session_source_fault_keeps_the_refusals_an_earlier_session_answered() {
    let host = boot(true, Some(REFERENCE), WorkspaceModelResolution::Resolved).await;
    // session-a: two turns submitted by a bot, two by a human with no record at all.
    write_real_shaped_session(
        &host.sessions_root,
        SESSION,
        &[
            (0, provenance_record("bot")),
            (2, provenance_record("bot")),
        ],
    )
    .await;
    // session-b: its derived catalog claims a turn, and the record it claims is gone. That is a read
    // fault of that one Session, not of the scope.
    write_session_with_catalog(
        &host.sessions_root,
        "session-b",
        WORKSPACE,
        &session_turns("session-b", 1),
        CatalogShape::Exact,
    )
    .await;
    let turns_dir = SessionStorageLayout::new(&host.sessions_root).turns_dir("session-b");
    std::fs::remove_dir_all(&turns_dir).expect("prune the second fixture's turn files");

    let generator = FakeGenerator::returning(empty_reply());
    let report = run(&host, &generator).await;

    assert_eq!(
        report.code, SCAN_NO_CANDIDATES_CODE,
        "the Session that could be read still generates and settles"
    );
    assert_eq!(report.sessions_listed, 2);
    assert_eq!(
        report.sessions_read, 1,
        "the first Session's page was read"
    );
    assert_eq!(
        report.prompts_rejected, 2,
        "the refusals the first page answered are still reported"
    );
    assert_eq!(
        report.rejection_counts,
        vec![RulesRejectionCount {
            code: "denied_submission_kind",
            count: 2,
        }],
        "and they are still split by reason, in the declared order"
    );
    assert_eq!(
        report.sessions_inconsistent, 1,
        "the faulting Session is diagnosed, not hidden"
    );
    assert_eq!(
        report.source_codes,
        vec![SCAN_SOURCE_UNREADABLE_CODE.to_owned()]
    );
    assert_eq!(
        report.sessions_pending, 1,
        "only the faulting Session stays pending"
    );
    assert_eq!(
        host.settled(SESSION).await,
        Some(DIAGNOSTIC_TURNS - 1),
        "the readable Session settles"
    );
    assert_eq!(
        host.settled("session-b").await,
        None,
        "a Session whose source could not be proved is never settled"
    );
    assert_eq!(generator.calls(), 1, "the readable material is generated from");
}

/// How many of these Sessions hold a settled position.
async fn settled_sessions(host: &PassHost, session_ids: &[String]) -> usize {
    let mut settled = 0;
    for session_id in session_ids {
        if host.settled(session_id).await.is_some() {
            settled += 1;
        }
    }
    settled
}

/// Blocks the window starvation: a scope with more Sessions than one window holds used to spend
/// every pass on the same first sixteen, so the Sessions behind them were never read at all.
///
/// Eighteen Sessions with one learnable turn each: one pass walks one window of them and counts the
/// two it did not reach as pending, and the pass after it starts where that window stopped, so no
/// Session is left behind for good.
#[tokio::test]
async fn a_scope_wider_than_one_window_reaches_every_session() {
    let host = boot(true, Some(REFERENCE), WorkspaceModelResolution::Resolved).await;
    let session_ids: Vec<String> = (0..18).map(|index| format!("session-{index:02}")).collect();
    for session_id in &session_ids {
        write_session(
            &host.sessions_root,
            session_id,
            WORKSPACE,
            &session_turns(session_id, 1),
        )
        .await;
    }
    let generator = FakeGenerator::returning(empty_reply());

    let first = run(&host, &generator).await;
    assert_eq!(
        first.sessions_listed, 18,
        "the listed count is the eligible total, not the number one window holds"
    );
    assert_eq!(
        first.sessions_scanned, MAX_PASS_SESSIONS,
        "one pass walks one window and reads nothing outside it"
    );
    assert_eq!(first.prompts_sent, MAX_PASS_SESSIONS);
    assert_eq!(
        first.sessions_pending, 2,
        "the Sessions this pass did not cover are pending, not absent"
    );
    assert_eq!(first.sessions_settled, MAX_PASS_SESSIONS);
    assert_eq!(
        settled_sessions(&host, &session_ids).await,
        MAX_PASS_SESSIONS,
        "the first pass settles exactly the Sessions it walked"
    );

    let _second = run(&host, &generator).await;
    assert_eq!(
        settled_sessions(&host, &session_ids).await,
        18,
        "the next pass starts where the last one stopped, so every Session is reached"
    );

    // A drained scope wider than one window never claims to have covered the whole listing: the
    // Sessions outside the window stay pending, and the pass says it deferred rather than idle.
    let third = run(&host, &generator).await;
    assert_eq!(third.sessions_read, 0, "there is nothing left to read");
    assert_eq!(third.sessions_scanned, 0);
    assert_eq!(third.sessions_pending, 2);
    assert_eq!(
        third.code, SCAN_DEFERRED_CODE,
        "a scope it did not finish walking is deferred, not idle"
    );
}

/// Blocks the same starvation on the input side: a whole window of Sessions whose every turn the
/// gates refuse used to be the entire listing, so the learnable Sessions behind them were never
/// read.
#[tokio::test]
async fn a_window_of_refused_sessions_does_not_hide_the_learnable_ones() {
    const HEALTHY_A: &str = "session-90";
    const HEALTHY_B: &str = "session-91";
    let host = boot(true, Some(REFERENCE), WorkspaceModelResolution::Resolved).await;
    let denied: Vec<(usize, Value)> = (0..DIAGNOSTIC_TURNS)
        .map(|index| (index, provenance_record("bot")))
        .collect();
    for index in 0..MAX_PASS_SESSIONS {
        write_real_shaped_session(
            &host.sessions_root,
            &format!("session-{index:02}"),
            &denied,
        )
        .await;
    }
    write_session(
        &host.sessions_root,
        HEALTHY_A,
        WORKSPACE,
        &session_turns(HEALTHY_A, 1),
    )
    .await;
    write_session(
        &host.sessions_root,
        HEALTHY_B,
        WORKSPACE,
        &session_turns(HEALTHY_B, 1),
    )
    .await;
    let generator = FakeGenerator::returning(empty_reply());

    let first = run(&host, &generator).await;
    assert_eq!(first.sessions_listed, MAX_PASS_SESSIONS + 2);
    assert_eq!(
        first.sessions_pending, 2,
        "one window was walked, so the two Sessions behind it are pending"
    );
    assert!(
        first.prompts_rejected >= (MAX_PASS_SESSIONS - 2) * DIAGNOSTIC_TURNS,
        "the refused turns of the walked window are counted, not treated as absent input: {}",
        first.prompts_rejected
    );

    // Whichever window this pass walked, the next one starts where it stopped, so the learnable pair
    // is reached within one more pass - which is exactly what the fixed window could never do.
    let _second = run(&host, &generator).await;
    assert_eq!(
        host.settled(HEALTHY_A).await,
        Some(0),
        "the Session behind the refused window settles"
    );
    assert_eq!(host.settled(HEALTHY_B).await, Some(0));
    assert!(generator.calls() >= 1, "and it is really generated from");
}

/// Blocks the batch budget hiding the Sessions behind it: the pass stops when its batch is full and
/// the next pass starts where this one stopped, so the deferred Session is read instead of waiting
/// behind the ones that already settled.
#[tokio::test]
async fn a_full_batch_budget_defers_the_sessions_behind_it_and_the_next_pass_continues() {
    let host = boot(true, Some(REFERENCE), WorkspaceModelResolution::Resolved).await;
    let session_ids: Vec<String> = (0..3).map(|index| format!("session-{index:02}")).collect();
    for session_id in &session_ids {
        write_session(
            &host.sessions_root,
            session_id,
            WORKSPACE,
            &session_turns(session_id, 20),
        )
        .await;
    }
    let generator = FakeGenerator::returning(empty_reply());

    let first = run(&host, &generator).await;
    assert_eq!(first.code, SCAN_NO_CANDIDATES_CODE);
    assert_eq!(first.prompts_sent, MAX_PASS_ITEMS, "the batch is full");
    assert_eq!(first.sessions_scanned, 2, "two Sessions fill it");
    assert_eq!(
        first.sessions_pending, 1,
        "the third Session is deferred, not missing"
    );
    assert_eq!(
        host.settled(&session_ids[1]).await,
        Some(11),
        "the page that fit settles"
    );
    assert_eq!(host.settled(&session_ids[2]).await, None);

    let second = run(&host, &generator).await;
    assert_eq!(
        second.sessions_scanned, 2,
        "the deferred Session and the one with turns left"
    );
    assert_eq!(second.prompts_sent, 8 + 20, "the rest of the interval travels");
    assert_eq!(second.sessions_pending, 0);
    assert_eq!(settled_sessions(&host, &session_ids).await, 3);
    assert_eq!(host.settled(&session_ids[2]).await, Some(19));

    let third = run(&host, &generator).await;
    assert_eq!(
        third.code, SCAN_NO_INPUT_CODE,
        "a fully settled scope is idle"
    );
    assert_eq!(
        third.sessions_pending, 0,
        "three caught-up Sessions are not three pending ones"
    );
    assert_eq!(third.sessions_read, 0);
}

/// Blocks a deferred Session losing what the page it read answered: the counters were folded only
/// for the Sessions the pass could generate from, so a pending Session reported zero read.
#[tokio::test]
async fn a_deferred_session_still_reports_the_page_it_read() {
    let host = boot(true, Some(REFERENCE), WorkspaceModelResolution::Resolved).await;
    write_session(&host.sessions_root, SESSION, WORKSPACE, &turns(2)).await;
    // Blank after projection: the store accepts the record and the projection refuses it, so this
    // Session can never settle and stays pending with the page it read.
    host.record_answer(SESSION, "answer-1", "   ").await;
    let generator = FakeGenerator::returning(empty_reply());

    let report = run(&host, &generator).await;

    assert_eq!(report.code, SCAN_ANSWER_UNPROJECTABLE_CODE);
    assert_eq!(report.sessions_pending, 1, "the Session stays pending");
    assert_eq!(
        report.sessions_read, 1,
        "the page it read is counted although nothing was sent"
    );
    assert_eq!(report.prompts_examined, 2, "with the items that page admitted");
    assert_eq!(report.prompts_sent, 0, "nothing travels, so nothing settles");
    assert_eq!(report.sessions_scanned, 0);
    assert_eq!(generator.calls(), 0);
    assert_eq!(host.settled(SESSION).await, None);
}

/// A Session whose every turn is excluded whole for its own length is *read*: the pass does not call
/// it absent input, and the exclusion is reported on its own counter instead of as a gate refusal.
///
/// The exclusion is terminal - no bound can ever take that record - so the interval the pass covered
/// settles on its own and the next pass has nothing left to read.
#[tokio::test]
async fn an_overlong_only_session_is_read_and_excluded_whole() {
    let host = boot(true, Some(REFERENCE), WorkspaceModelResolution::Resolved).await;
    let over = turn(SESSION, 0, &"x".repeat(MAX_PASS_ITEM_BYTES + 1));
    write_session(&host.sessions_root, SESSION, WORKSPACE, &[over]).await;
    let generator = FakeGenerator::returning(empty_reply());

    let report = run(&host, &generator).await;

    assert_eq!(
        report.code, SCAN_NO_LEARNABLE_INPUT_CODE,
        "an excluded record is read material this build will not learn from"
    );
    assert_eq!(report.sessions_read, 1);
    assert_eq!(report.prompts_excluded, 1);
    assert_eq!(
        report.prompts_rejected, 0,
        "an exclusion is not one of the admission refusals"
    );
    assert_eq!(report.prompts_sent, 0);
    assert_eq!(report.candidates, 0);
    assert_eq!(generator.calls(), 0, "no model is asked for an excluded page");
    assert_eq!(
        report.sessions_settled, 1,
        "an interval that holds only terminal exclusions settles on its own"
    );
    assert_eq!(
        host.settled(SESSION).await,
        Some(0),
        "the excluded record is settled, so it is not offered again"
    );
    assert_eq!(host.frozen(SESSION).await, None, "the acceptance consumed the bound");

    let second = run(&host, &generator).await;
    assert_eq!(
        second.code, SCAN_NO_INPUT_CODE,
        "a settled Session is caught up, not re-read on every later pass"
    );
    assert_eq!(second.sessions_read, 0);
    assert_eq!(second.prompts_excluded, 0);
    assert_eq!(generator.calls(), 0);
}

/// Blocks any branch walking past the window: a quiet scope costs one read per Session it walks, so
/// the bound holds even when every Session it reads turns out to hold nothing.
#[tokio::test]
async fn a_quiet_scope_wider_than_one_window_walks_one_window_and_defers_the_rest() {
    let host = boot(true, Some(REFERENCE), WorkspaceModelResolution::Resolved).await;
    let session_ids: Vec<String> = (0..20).map(|index| format!("session-{index:03}")).collect();
    for session_id in &session_ids {
        write_session(&host.sessions_root, session_id, WORKSPACE, &[]).await;
    }
    let generator = FakeGenerator::returning(empty_reply());

    for pass in 0..2 {
        let report = run(&host, &generator).await;
        assert_eq!(report.sessions_listed, 20);
        assert_eq!(
            report.sessions_without_turns, MAX_PASS_SESSIONS,
            "pass {pass}: one window of empty Sessions is read and not one more"
        );
        assert_eq!(
            report.sessions_pending,
            20 - MAX_PASS_SESSIONS,
            "pass {pass}: the Sessions outside the window are pending, not absent"
        );
        assert_eq!(report.sessions_read, 0, "an empty Session has no page");
        assert_eq!(
            report.code, SCAN_DEFERRED_CODE,
            "pass {pass}: a scope the pass did not finish walking is deferred, not idle"
        );
        assert_eq!(generator.calls(), 0);
    }
}

/// Blocks a pass whose only remaining fact is a deferral answering `no_input`: a Session the cursor
/// owner recorded as unverifiable is not read at all, so calling that "nothing to read" hides a
/// scope this build cannot get past.
#[tokio::test]
async fn a_pass_that_only_deferred_input_is_not_reported_as_no_input() {
    let host = boot(true, Some(REFERENCE), WorkspaceModelResolution::Resolved).await;
    write_session(&host.sessions_root, SESSION, WORKSPACE, &turns(2)).await;
    // A Session the host recorded as unverifiable is never continued by a pass: rebasing it is the
    // cursor owner's operation. The pass must name that deferral instead of reporting an empty scope.
    let generation = host
        .fixture
        .control()
        .read(&host.scope)
        .await
        .expect("the control record reads")
        .expect("the control record exists")
        .control_generation;
    let marked = RulesSidecarStore::new(host.sidecar_root(), vec![RULES_SIDECAR_SCHEMA_VERSION])
        .mark_unverifiable(
            &host.scope,
            &RulesSidecarExpectation {
                file_revision: None,
                control_generation: generation,
            },
            SESSION,
            RulesUnverifiableReason::RevisionChanged,
        )
        .await
        .expect("the mark applies");
    assert!(matches!(marked, RulesSidecarOutcome::Applied { .. }));
    let generator = FakeGenerator::returning(empty_reply());

    let report = run(&host, &generator).await;

    assert_eq!(
        report.code, SCAN_DEFERRED_CODE,
        "nothing was sent and the Session waits for a rebase: that is a deferral"
    );
    assert_eq!(report.sessions_listed, 1);
    assert_eq!(report.sessions_pending, 1);
    assert_eq!(
        report.sessions_read, 0,
        "an unverifiable Session is not read at all"
    );
    assert_eq!(report.prompts_sent, 0);
    assert_eq!(generator.calls(), 0);
    assert_eq!(host.settled(SESSION).await, None);
}

/// Blocks a fault starving the Sessions beside it: a Session whose own source cannot be proved is
/// isolated, diagnosed and never settled, and the pass reads the Sessions around it in the same
/// pass - so one broken Session can no longer keep the rest of the scope unread.
#[tokio::test]
async fn a_fault_in_the_window_does_not_pin_it_forever() {
    const HEALTHY: &str = "session-b";
    let host = boot(true, Some(REFERENCE), WorkspaceModelResolution::Resolved).await;
    // session-a: its catalog claims a turn and the record it claims is gone, which is a source fault
    // of that one Session.
    write_session_with_catalog(
        &host.sessions_root,
        SESSION,
        WORKSPACE,
        &session_turns(SESSION, 1),
        CatalogShape::Exact,
    )
    .await;
    let turns_dir = SessionStorageLayout::new(&host.sessions_root).turns_dir(SESSION);
    std::fs::remove_dir_all(&turns_dir).expect("prune the faulting fixture's turn files");
    write_session(
        &host.sessions_root,
        HEALTHY,
        WORKSPACE,
        &session_turns(HEALTHY, 1),
    )
    .await;
    let generator = FakeGenerator::returning(empty_reply());

    let first = run(&host, &generator).await;
    assert_eq!(
        first.code, SCAN_NO_CANDIDATES_CODE,
        "the Session beside the fault is read, generated from and settled in the same pass"
    );
    assert_eq!(first.sessions_listed, 2);
    assert_eq!(
        first.sessions_inconsistent, 1,
        "the fault is diagnosed, not hidden behind an empty scope"
    );
    assert_eq!(
        first.source_codes,
        vec![SCAN_SOURCE_UNREADABLE_CODE.to_owned()]
    );
    assert_eq!(
        first.sessions_pending, 1,
        "only the faulting Session is pending"
    );
    assert_eq!(
        host.settled(HEALTHY).await,
        Some(0),
        "the Session beside the fault settles"
    );
    assert_eq!(
        host.settled(SESSION).await,
        None,
        "a Session whose source could not be proved is never settled"
    );
    assert_eq!(
        host.frozen(SESSION).await,
        None,
        "and nothing it froze is left pinned"
    );
    assert_eq!(generator.calls(), 1, "the readable material is generated from");

    // The next pass still names the fault instead of dropping it, and has nothing new to read.
    let second = run(&host, &generator).await;
    assert_eq!(
        second.code, SCAN_SOURCE_UNREADABLE_CODE,
        "with nothing new to learn, the fault is the reason worth naming"
    );
    assert_eq!(second.sessions_inconsistent, 1);
    assert_eq!(
        second.source_codes,
        vec![SCAN_SOURCE_UNREADABLE_CODE.to_owned()]
    );
    assert_eq!(second.sessions_pending, 1);
    assert_eq!(host.settled(SESSION).await, None);
    assert_eq!(generator.calls(), 1, "a settled scope asks no model again");
}

/// One persisted turn whose provenance record names a kind on the deny list.
fn bot_turn(session_id: &str, index: usize) -> DialogTurnData {
    let mut denied = turn(session_id, index, &format!("prompt {index}"));
    denied.user_message.metadata = Some(json!({
        USER_MESSAGE_PROVENANCE_METADATA_KEY: provenance_record("bot"),
    }));
    denied
}

/// Blocks one Session's corruption ending the whole pass: a Session whose own source cannot be
/// proved is isolated, diagnosed and left unsettled, while the Sessions that can be read are still
/// generated from and settled in the same pass.
#[tokio::test]
async fn a_source_fault_isolates_its_session_and_the_rest_still_generates() {
    const BROKEN: &str = "session-broken";
    const HEALTHY: &str = "session-healthy";
    let host = boot(true, Some(REFERENCE), WorkspaceModelResolution::Resolved).await;
    // BROKEN: its catalog claims a turn the turn files no longer hold.
    write_session_with_catalog(
        &host.sessions_root,
        BROKEN,
        WORKSPACE,
        &session_turns(BROKEN, 1),
        CatalogShape::Exact,
    )
    .await;
    let turns_dir = SessionStorageLayout::new(&host.sessions_root).turns_dir(BROKEN);
    std::fs::remove_dir_all(&turns_dir).expect("prune the broken fixture's turn files");
    write_session(
        &host.sessions_root,
        HEALTHY,
        WORKSPACE,
        &session_turns(HEALTHY, 2),
    )
    .await;
    let cited = turn_identity(&turn(HEALTHY, 0, "prompt 0")).message_id;
    let generator =
        FakeGenerator::returning(reply_citing(&[&cited], "run the focused test first"));

    let report = run(&host, &generator).await;

    assert_eq!(
        report.code, SCAN_GENERATED_CODE,
        "one broken Session does not stop the pass"
    );
    assert_eq!(generator.calls(), 1, "the readable material is generated from");
    assert_eq!(report.candidates, 1);
    assert_eq!(report.sessions_inconsistent, 1, "the fault is diagnosed");
    assert_eq!(
        report.source_codes,
        vec![SCAN_SOURCE_UNREADABLE_CODE.to_owned()]
    );
    assert_eq!(
        report.sessions_pending, 1,
        "only the broken Session is pending"
    );
    assert_eq!(
        host.settled(BROKEN).await,
        None,
        "a Session whose source could not be proved is never settled"
    );
    assert_eq!(
        host.frozen(BROKEN).await,
        None,
        "and nothing it froze is left pinned"
    );
    assert_eq!(
        host.settled(HEALTHY).await,
        Some(1),
        "the healthy Session settles beside it"
    );
}

/// Blocks an all-refusal Session being re-read for ever: the interval the pass covered holds nothing
/// this build will ever learn from, so it settles on its own and the next pass has nothing to read.
#[tokio::test]
async fn an_all_refused_session_settles_once_and_the_next_pass_reads_nothing() {
    let host = boot(true, Some(REFERENCE), WorkspaceModelResolution::Resolved).await;
    let records: Vec<(usize, Value)> = (0..DIAGNOSTIC_TURNS)
        .map(|index| (index, provenance_record("bot")))
        .collect();
    write_real_shaped_session(&host.sessions_root, SESSION, &records).await;
    let generator = FakeGenerator::returning(empty_reply());

    let first = run(&host, &generator).await;
    assert_eq!(first.code, SCAN_NO_LEARNABLE_INPUT_CODE);
    assert_eq!(first.sessions_read, 1);
    assert_eq!(first.prompts_rejected, DIAGNOSTIC_TURNS);
    assert_eq!(
        first.sessions_settled, 1,
        "a deterministically refused interval is terminal, not pending"
    );
    assert_eq!(host.settled(SESSION).await, Some(DIAGNOSTIC_TURNS - 1));
    assert_eq!(
        generator.calls(),
        0,
        "no model is asked for a page that carries nothing to learn"
    );

    let second = run(&host, &generator).await;
    assert_eq!(
        second.code, SCAN_NO_INPUT_CODE,
        "the second pass has nothing left to read"
    );
    assert_eq!(second.sessions_read, 0);
    assert_eq!(second.prompts_rejected, 0);
    assert_eq!(second.sessions_settled, 0);
    assert_eq!(generator.calls(), 0);
}

/// Blocks a mixed Session settling past input nobody processed: two turns the gates refuse sit in
/// front of a record the source cannot prove, and the refused prefix must not advance past it.
#[tokio::test]
async fn a_mixed_session_never_settles_past_a_record_it_could_not_read() {
    const HEALTHY: &str = "session-healthy";
    let host = boot(true, Some(REFERENCE), WorkspaceModelResolution::Resolved).await;
    write_real_shaped_session(
        &host.sessions_root,
        SESSION,
        &[
            (0, provenance_record("bot")),
            (1, provenance_record("bot")),
        ],
    )
    .await;
    // The third record cannot be decoded, so the read stops in front of it and names it.
    std::fs::write(
        SessionStorageLayout::new(&host.sessions_root).turn_path(SESSION, 2),
        b"{ not json",
    )
    .expect("damage one stored record");
    write_session(
        &host.sessions_root,
        HEALTHY,
        WORKSPACE,
        &session_turns(HEALTHY, 1),
    )
    .await;
    let generator = FakeGenerator::returning(empty_reply());

    let report = run(&host, &generator).await;

    assert_eq!(
        report.code, SCAN_NO_CANDIDATES_CODE,
        "the Session that can be read still generates"
    );
    assert_eq!(
        host.settled(SESSION).await,
        None,
        "the refused prefix must not settle past the record nobody could read"
    );
    assert_eq!(report.sessions_inconsistent, 1);
    assert_eq!(
        report.source_codes,
        vec![SCAN_SOURCE_UNREADABLE_CODE.to_owned()]
    );
    assert_eq!(
        host.settled(HEALTHY).await,
        Some(0),
        "the healthy Session beside it still settles"
    );
    assert_eq!(generator.calls(), 1);
}

/// Blocks a deferred interval settling what it read: a bound this pass cannot cover stays pending, so
/// neither its admitted items nor the turns the gates refused in front of them may advance.
#[tokio::test]
async fn a_deferred_interval_never_settles_what_it_read() {
    const DEFERRED: &str = "session-deferred";
    let host = boot(true, Some(REFERENCE), WorkspaceModelResolution::Resolved).await;
    let mut stored = vec![bot_turn(DEFERRED, 0), bot_turn(DEFERRED, 1)];
    stored.extend((2..40).map(|index| turn(DEFERRED, index, &format!("prompt {index}"))));
    write_session(&host.sessions_root, DEFERRED, WORKSPACE, &stored).await;

    // A bound a crashed pass left behind names an interval wider than this pass's whole batch, so the
    // read it is reclaimed under defers before it can cover the bound.
    let generation = host
        .fixture
        .control()
        .read(&host.scope)
        .await
        .expect("the control record reads")
        .expect("the control record exists")
        .control_generation;
    let frozen = RulesSidecarStore::new(host.sidecar_root(), vec![RULES_SIDECAR_SCHEMA_VERSION])
        .freeze_upper_bound(
            &host.scope,
            &RulesSidecarExpectation {
                file_revision: None,
                control_generation: generation,
            },
            &RulesFrozenBound {
                session_id: DEFERRED.to_owned(),
                settled: None,
                upper: turn_point(&turn(DEFERRED, 39, "prompt 39")),
            },
        )
        .await
        .expect("the crashed pass's bound is stored");
    assert!(matches!(frozen, RulesSidecarOutcome::Applied { .. }));
    let generator = FakeGenerator::returning(empty_reply());

    let report = run(&host, &generator).await;

    assert_eq!(
        report.code, SCAN_DEFERRED_CODE,
        "input this pass could not take is a deferral, never a settled interval"
    );
    assert_eq!(
        host.settled(DEFERRED).await,
        None,
        "a deferred interval settles nothing it read, refused turns included"
    );
    assert_eq!(
        host.frozen(DEFERRED).await,
        None,
        "its bound is given back instead of staying pinned"
    );
    assert_eq!(report.sessions_pending, 1);
    assert_eq!(report.sessions_settled, 0);
    assert_eq!(generator.calls(), 0);
}

/// Blocks an all-refusal prompt page settling while the same Session still holds an answer nobody
/// processed: that answer is unprocessed input, so nothing about the Session may advance.
#[tokio::test]
async fn an_all_refused_session_with_an_unlearnable_answer_never_settles() {
    let host = boot(true, Some(REFERENCE), WorkspaceModelResolution::Resolved).await;
    let records: Vec<(usize, Value)> = (0..DIAGNOSTIC_TURNS)
        .map(|index| (index, provenance_record("bot")))
        .collect();
    write_real_shaped_session(&host.sessions_root, SESSION, &records).await;
    // Blank after projection: the store hands it over and the projection will not turn it into an item.
    host.record_answer(SESSION, "answer-1", "   ").await;
    let generator = FakeGenerator::returning(empty_reply());

    let report = run(&host, &generator).await;

    assert_eq!(report.code, SCAN_ANSWER_UNPROJECTABLE_CODE);
    assert_eq!(
        report.sessions_settled, 0,
        "an unprocessed answer keeps the whole Session unsettled"
    );
    assert_eq!(
        host.settled(SESSION).await,
        None,
        "the refused prompt interval does not settle either"
    );
    assert_eq!(
        host.frozen(SESSION).await,
        None,
        "the bound the pass froze is given back"
    );
    assert_eq!(
        host.answer_cursors(SESSION)
            .await
            .and_then(|cursors| cursors.settled_seq),
        None,
        "the unlearnable answer is never marked accepted"
    );
    assert_eq!(generator.calls(), 0);
}

/// The other half of the same interaction: a Session whose prompts are all refused still holds an
/// answer to learn from, so it travels through the generation and both cursors settle with it.
#[tokio::test]
async fn an_all_refused_session_with_a_learnable_answer_still_generates() {
    let host = boot(true, Some(REFERENCE), WorkspaceModelResolution::Resolved).await;
    let records: Vec<(usize, Value)> = (0..DIAGNOSTIC_TURNS)
        .map(|index| (index, provenance_record("bot")))
        .collect();
    write_real_shaped_session(&host.sessions_root, SESSION, &records).await;
    host.record_answer(SESSION, "answer-1", "a typed answer").await;
    let generator =
        FakeGenerator::returning(reply_citing(&["answer-1"], "a rule from the answer"));

    let report = run(&host, &generator).await;

    assert_eq!(report.code, SCAN_GENERATED_CODE);
    assert_eq!(report.prompts_sent, 0, "no refused prompt travels");
    assert_eq!(report.answers_sent, 1, "the attested answer is the batch");
    assert_eq!(generator.calls(), 1);
    assert_eq!(
        host.settled(SESSION).await,
        Some(DIAGNOSTIC_TURNS - 1),
        "the prompt interval settles with the answer it was read beside"
    );
    let cursors = host
        .answer_cursors(SESSION)
        .await
        .expect("the answer cursor exists");
    assert_eq!(cursors.settled_seq, Some(1), "the answer shard settles too");
}
