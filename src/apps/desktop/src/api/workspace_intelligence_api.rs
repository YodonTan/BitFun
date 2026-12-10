//! Workspace intelligence commands: the typed boundary between the Web UI and the core app
//! facade.
//!
//! Every command is one projection of `WorkspaceIntelligenceApp`, so this layer decides no
//! policy of its own: it resolves the facade of the host this process installed, calls one
//! operation and maps the answer to a stable code. Nothing here reads storage, a catalogue or
//! a lease directly, and no payload carries a scope, a path, a token or an error text.
//!
//! The module is compiled unconditionally so `tauri::generate_handler!` and the Product
//! Operation Registry see the same names in every build of this crate. A build without
//! the `workspace-intelligence-host` feature installs no host, so `get_status` answers the
//! status that says so (`surfaceAvailable = false`, `unavailability = host_not_compiled`) and
//! every other command body answers that same code as a failure, before it reads a slot, a
//! request payload or the filesystem.
//!
//! The facade's `preview_legacy`, `confirm_enable`, `list_entries` and `delete_entry`
//! operations are additionally gated on Core's `agent-runtime` feature. This crate's Core
//! dependency edge always selects `product-full`, which implies `agent-runtime`, so those
//! operations are compiled whenever this crate's own host feature is on.

use crate::api::app_state::AppState;
use crate::workspace_intelligence::HostUnavailable;
#[cfg(feature = "workspace-intelligence-host")]
use crate::workspace_intelligence as host_slot;
#[cfg(feature = "workspace-intelligence-host")]
use openbitfun_core::runtime_ownership::RuntimeDeployment;
#[cfg(feature = "workspace-intelligence-host")]
use openbitfun_core::service::workspace_intelligence::AppRefusal;
#[cfg(feature = "workspace-intelligence-host")]
use openbitfun_core::service::workspace_intelligence::WorkspaceIntelligenceApp;
#[cfg(not(feature = "workspace-intelligence-host"))]
use openbitfun_core::service::workspace_intelligence::WorkspaceIntelligenceHost;
#[cfg(feature = "workspace-intelligence-host")]
use openbitfun_core::service::workspace_intelligence::WorkspaceIntelligenceHostState;
#[cfg(feature = "workspace-intelligence-host")]
use openbitfun_core::service::workspace_intelligence::p3_profile_declarations;
use openbitfun_core::service::workspace_intelligence::{
    CandidateDecisionRequest, CandidateDecisionView, CandidateListView, ConfirmReport,
    DisableReport, EntryReport, LegacyPreviewReport, MigrationDecisionInput, OfflineMergeView,
    RescanReport, ScanReport, WorkspaceIntelligenceAppStatus, WorkspaceIntelligenceScopeStatus,
    WorkspaceModelOptionView, WorkspaceModelSelectionReport, WorkspaceRuleAddView,
    CANDIDATE_UNKNOWN_DECISION_CODE,
};
use serde::{Deserialize, Serialize};
use tauri::State;

/// One typed command failure.
///
/// `code` is the answer a surface branches on. `detail` is the stable code of whatever
/// decided that answer, and it is only filled when `code` names a class rather than a case:
/// `host_closed` with `drain_timed_out`, or `host_skipped` with the skip's own code. A facade
/// refusal needs no detail, because every `AppRefusal` code is already the most specific code
/// that refusal can carry. Neither field ever holds a path, a scope, a token or an error text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceIntelligenceCommandError {
    /// Stable machine-readable code.
    pub code: String,
    /// Stable code of the underlying decision, when this failure names a class.
    pub detail: Option<String>,
}

impl WorkspaceIntelligenceCommandError {
    /// One answer built from a slot refusal.
    #[cfg(feature = "workspace-intelligence-host")]
    fn from_unavailable(unavailable: HostUnavailable) -> Self {
        Self {
            code: unavailable.code().to_owned(),
            detail: unavailable.detail().map(str::to_owned),
        }
    }

    /// One answer built from the app facade's refusal.
    #[cfg(feature = "workspace-intelligence-host")]
    fn from_refusal(refusal: AppRefusal) -> Self {
        Self {
            code: refusal.code().to_owned(),
            detail: None,
        }
    }

    /// The one answer a build without the host feature gives.
    ///
    /// It is the code `HostUnavailable::NotCompiled` reports, so the same unchanged code
    /// reaches a surface from this command, from an install and from a status read.
    #[cfg(not(feature = "workspace-intelligence-host"))]
    fn not_compiled() -> Self {
        let unavailable = HostUnavailable::NotCompiled;
        Self {
            code: unavailable.code().to_owned(),
            detail: unavailable.detail().map(str::to_owned),
        }
    }
}

impl std::fmt::Display for WorkspaceIntelligenceCommandError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.detail {
            Some(detail) => write!(formatter, "{}: {detail}", self.code),
            None => formatter.write_str(&self.code),
        }
    }
}

/// One workspace-scoped request.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GetScopeStatusRequest {
    /// Catalogue id of the workspace.
    pub workspace_id: String,
}

/// One legacy preview request.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PreviewLegacyRequest {
    /// Catalogue id of the workspace whose legacy source is previewed.
    pub workspace_id: String,
}

/// One queued-preparation request.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PrepareEnableRequest {
    /// Catalogue id of the workspace to prepare.
    pub workspace_id: String,
}

/// One cancellation request.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CancelEnableRequest {
    /// Catalogue id of the workspace whose preparation is revoked.
    pub workspace_id: String,
}

/// One confirmation request: the workspace and the decision the user took.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConfirmEnableRequest {
    /// Catalogue id of the workspace to enable.
    pub workspace_id: String,
    /// The decision the confirmation re-reads and re-validates against the source.
    pub decision: MigrationDecisionInput,
}

/// One OFF request under the caller's expected control generation.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DisableRequest {
    /// Catalogue id of the workspace to switch off.
    pub workspace_id: String,
    /// The control generation the caller read before this call.
    pub expected_generation: u64,
}

/// One entry-listing request.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ListEntriesRequest {
    /// Catalogue id of the workspace whose human entries are listed.
    pub workspace_id: String,
}

/// One entry deletion request under the caller's expected revision.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeleteEntryRequest {
    /// Catalogue id of the workspace the entry belongs to.
    pub workspace_id: String,
    /// Identity of the stored entry to withdraw.
    pub entry_id: String,
    /// The revision the caller read, which the withdrawal compares exactly.
    pub expected_revision: i64,
}

/// One learning-progress rescan request.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RescanRulesRequest {
    /// Catalogue id of the workspace whose learning progress is discarded.
    pub workspace_id: String,
}

/// One explicit rules-scan request.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScanRulesRequest {
    /// Catalogue id of the workspace to scan.
    pub workspace_id: String,
}

/// One rule-candidate listing request.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ListRuleCandidatesRequest {
    /// Catalogue id of the workspace whose rule candidates are listed.
    pub workspace_id: String,
}

/// One rule-candidate decision request.
///
/// `decision` is the wire value of the decision, not a flag: `approve`, `reject` or `revoke`. A
/// boolean could not say "withdraw the approval this rule already has", which is the only way an
/// effective rule stops being effective, so the value is spelled out and an unknown one is refused
/// before any store is opened.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DecideRuleCandidateRequest {
    /// Catalogue id of the workspace the candidate belongs to.
    pub workspace_id: String,
    /// Identity of the candidate this decision is about.
    pub candidate_id: String,
    /// `approve`, `reject` or `revoke`.
    pub decision: String,
}

impl DecideRuleCandidateRequest {
    /// The decision this request asks for, or the stable refusal of a value this tree lacks.
    fn decision_of(&self) -> Result<CandidateDecisionRequest, WorkspaceIntelligenceCommandError> {
        CandidateDecisionRequest::parse(&self.decision).ok_or_else(|| {
            WorkspaceIntelligenceCommandError {
                code: CANDIDATE_UNKNOWN_DECISION_CODE.to_owned(),
                detail: None,
            }
        })
    }
}

/// One human-rule write request: add this text to this workspace's rules, now.
///
/// `text` is the rule exactly as the human typed it, and the store keeps it verbatim - this layer
/// trims nothing, normalises nothing and derives nothing from it. It names no model, no candidate id
/// and no decision: the rule lands approved because the human stated it.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AddWorkspaceRuleRequest {
    /// Catalogue id of the workspace the rule belongs to.
    pub workspace_id: String,
    /// The rule statement, exactly as the human wrote it.
    pub text: String,
}

/// One offline merge request: merge this workspace's pending proposals, now.
///
/// It names a workspace and nothing else. What is merged is what the store holds as pending, which
/// the surface lists before the user asks, and the classification's model is the workspace's own
/// explicit reference - never a choice this request can make.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MergeRuleCandidatesRequest {
    /// Catalogue id of the workspace whose pending proposals are merged.
    pub workspace_id: String,
}

/// One rollback request: undo this workspace's named offline merge.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RollbackRuleMergeRequest {
    /// Catalogue id of the workspace the merge belongs to.
    pub workspace_id: String,
    /// The merge id the listing or the merge answer reported.
    pub merge_id: String,
}

/// One model-listing request.
///
/// The workspace is what the listing is asked for: the admission uses it, so a remote or unknown
/// workspace is refused before the model library is read at all. It names no model and no
/// selector - what is listed is the library the host stores.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ListWorkspaceModelsRequest {
    /// Catalogue id of the workspace whose model picker is opened.
    pub workspace_id: String,
}

/// One model-selection request: bind this exact model as the workspace's governance model.
///
/// `modelId` is a concrete model id the caller read from the listing, never a slot name
/// (`primary`, `fast`), a session model or a default: the facade resolves it against the same
/// library the listing came from, and an id it cannot resolve writes nothing.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetWorkspaceModelRequest {
    /// Catalogue id of the workspace to bind.
    pub workspace_id: String,
    /// The concrete model id to store.
    pub model_id: String,
}

/// One model-clearing request.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClearWorkspaceModelRequest {
    /// Catalogue id of the workspace whose model selection is withdrawn.
    pub workspace_id: String,
}

/// Every model this build's library stores, in the library's own order.
///
/// It is id, display name and enabled only: no key, endpoint, provider or stored payload, so the
/// picker can render every row without reading configuration. Disabled rows are included and
/// marked unavailable rather than hidden.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceModelsResponse {
    /// One row per stored model, verbatim.
    pub models: Vec<WorkspaceModelOptionView>,
}

/// What one model-selection call produced, with the workspace row to render next.
///
/// `code` is the selection's own answer (`bound`, `cleared`, `nothing_selected`,
/// `selection_unresolvable`, `blank_model_reference`, `scope_busy`, a control code) and `scope` is
/// the same row the status command answers, read after the call: the one shape a surface re-renders
/// from, so a selection never needs a second round trip.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceModelSelectionResponse {
    /// The selection's stable answer code.
    pub code: String,
    /// The workspace row after the call.
    pub scope: WorkspaceIntelligenceScopeStatus,
}

/// Whether the queued preparation was really revoked.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CancelEnableResponse {
    /// True when this call took the queued reservation and released its lease.
    pub cancelled: bool,
}

/// The facade of the host this process installed.
#[cfg(feature = "workspace-intelligence-host")]
async fn installed() -> Result<WorkspaceIntelligenceApp, WorkspaceIntelligenceCommandError> {
    host_slot::installed_app()
        .await
        .map_err(WorkspaceIntelligenceCommandError::from_unavailable)
}

/// The host status and one projected row per enumerated scope.
///
/// This is the one command that answers instead of failing when this process holds no
/// host, because its answer *is* the availability state a surface renders. A build
/// without the host feature, a compiled build whose install never landed, one whose
/// install skipped this deployment and one the exit path already drained all answer the
/// same shape with `surfaceAvailable = false` and `unavailability` naming which case it
/// is.
///
/// Workspace intelligence is owner-only: the Product Operation Registry marks every command in
/// this family `Unsupported` for a remote workspace and `OperatorOnly` for a Peer host, so a
/// remote workspace is refused before any work starts, a peer host always refuses, and the
/// controller never runs one of these against a peer's workspace locally - it forwards only to
/// obtain the owner's explicit refusal. The answer has to come from the machine that owns that
/// workspace's control record, storage tree and model library.
#[tauri::command]
pub async fn workspace_intelligence_get_status(
    _state: State<'_, AppState>,
) -> Result<WorkspaceIntelligenceAppStatus, WorkspaceIntelligenceCommandError> {
    resolve_status().await
}

/// One workspace's projection, read even when the host's last pass enumerated nothing.
///
/// Workspace intelligence is owner-only: the Product Operation Registry marks every command in
/// this family `Unsupported` for a remote workspace and `OperatorOnly` for a Peer host, so a
/// remote workspace is refused before any work starts, a peer host always refuses, and the
/// controller never runs one of these against a peer's workspace locally - it forwards only to
/// obtain the owner's explicit refusal. The answer has to come from the machine that owns that
/// workspace's control record, storage tree and model library.
#[tauri::command]
pub async fn workspace_intelligence_get_scope_status(
    _state: State<'_, AppState>,
    request: GetScopeStatusRequest,
) -> Result<WorkspaceIntelligenceScopeStatus, WorkspaceIntelligenceCommandError> {
    resolve_scope_status(request).await
}

/// One read-only preview of a workspace's legacy Memory source.
///
/// Workspace intelligence is owner-only: the Product Operation Registry marks every command in
/// this family `Unsupported` for a remote workspace and `OperatorOnly` for a Peer host, so a
/// remote workspace is refused before any work starts, a peer host always refuses, and the
/// controller never runs one of these against a peer's workspace locally - it forwards only to
/// obtain the owner's explicit refusal. The answer has to come from the machine that owns that
/// workspace's control record, storage tree and model library.
#[tauri::command]
pub async fn workspace_intelligence_preview_legacy(
    _state: State<'_, AppState>,
    request: PreviewLegacyRequest,
) -> Result<LegacyPreviewReport, WorkspaceIntelligenceCommandError> {
    resolve_preview_legacy(request).await
}

/// Queues one initial-enable preparation; the queued tenure stays with the host.
///
/// Workspace intelligence is owner-only: the Product Operation Registry marks every command in
/// this family `Unsupported` for a remote workspace and `OperatorOnly` for a Peer host, so a
/// remote workspace is refused before any work starts, a peer host always refuses, and the
/// controller never runs one of these against a peer's workspace locally - it forwards only to
/// obtain the owner's explicit refusal. The answer has to come from the machine that owns that
/// workspace's control record, storage tree and model library.
#[tauri::command]
pub async fn workspace_intelligence_prepare_enable(
    _state: State<'_, AppState>,
    request: PrepareEnableRequest,
) -> Result<(), WorkspaceIntelligenceCommandError> {
    resolve_prepare_enable(request).await
}

/// Revokes the queued preparation of one workspace.
///
/// Workspace intelligence is owner-only: the Product Operation Registry marks every command in
/// this family `Unsupported` for a remote workspace and `OperatorOnly` for a Peer host, so a
/// remote workspace is refused before any work starts, a peer host always refuses, and the
/// controller never runs one of these against a peer's workspace locally - it forwards only to
/// obtain the owner's explicit refusal. The answer has to come from the machine that owns that
/// workspace's control record, storage tree and model library.
#[tauri::command]
pub async fn workspace_intelligence_cancel_enable(
    _state: State<'_, AppState>,
    request: CancelEnableRequest,
) -> Result<CancelEnableResponse, WorkspaceIntelligenceCommandError> {
    resolve_cancel_enable(request).await
}

/// Confirms the one OFF-to-ON transition of one workspace.
///
/// Workspace intelligence is owner-only: the Product Operation Registry marks every command in
/// this family `Unsupported` for a remote workspace and `OperatorOnly` for a Peer host, so a
/// remote workspace is refused before any work starts, a peer host always refuses, and the
/// controller never runs one of these against a peer's workspace locally - it forwards only to
/// obtain the owner's explicit refusal. The answer has to come from the machine that owns that
/// workspace's control record, storage tree and model library.
#[tauri::command]
pub async fn workspace_intelligence_confirm_enable(
    _state: State<'_, AppState>,
    request: ConfirmEnableRequest,
) -> Result<ConfirmReport, WorkspaceIntelligenceCommandError> {
    resolve_confirm_enable(request).await
}

/// Stores one workspace OFF under the caller's expected generation.
///
/// Workspace intelligence is owner-only: the Product Operation Registry marks every command in
/// this family `Unsupported` for a remote workspace and `OperatorOnly` for a Peer host, so a
/// remote workspace is refused before any work starts, a peer host always refuses, and the
/// controller never runs one of these against a peer's workspace locally - it forwards only to
/// obtain the owner's explicit refusal. The answer has to come from the machine that owns that
/// workspace's control record, storage tree and model library.
#[tauri::command]
pub async fn workspace_intelligence_disable(
    _state: State<'_, AppState>,
    request: DisableRequest,
) -> Result<DisableReport, WorkspaceIntelligenceCommandError> {
    resolve_disable(request).await
}

/// Lists one workspace's human entries, the withdrawn ones included.
///
/// Workspace intelligence is owner-only: the Product Operation Registry marks every command in
/// this family `Unsupported` for a remote workspace and `OperatorOnly` for a Peer host, so a
/// remote workspace is refused before any work starts, a peer host always refuses, and the
/// controller never runs one of these against a peer's workspace locally - it forwards only to
/// obtain the owner's explicit refusal. The answer has to come from the machine that owns that
/// workspace's control record, storage tree and model library.
#[tauri::command]
pub async fn workspace_intelligence_list_entries(
    _state: State<'_, AppState>,
    request: ListEntriesRequest,
) -> Result<Vec<EntryReport>, WorkspaceIntelligenceCommandError> {
    resolve_list_entries(request).await
}

/// Withdraws one human entry under the caller's expected revision.
///
/// Workspace intelligence is owner-only: the Product Operation Registry marks every command in
/// this family `Unsupported` for a remote workspace and `OperatorOnly` for a Peer host, so a
/// remote workspace is refused before any work starts, a peer host always refuses, and the
/// controller never runs one of these against a peer's workspace locally - it forwards only to
/// obtain the owner's explicit refusal. The answer has to come from the machine that owns that
/// workspace's control record, storage tree and model library.
#[tauri::command]
pub async fn workspace_intelligence_delete_entry(
    _state: State<'_, AppState>,
    request: DeleteEntryRequest,
) -> Result<(), WorkspaceIntelligenceCommandError> {
    resolve_delete_entry(request).await
}

/// Discards one workspace's learning progress, so its next scan starts from its first input.
///
/// The answer is codes and revisions only: the overall code (`reset`, `already_reset`,
/// `partial_reset(<store code>)`), or the refusal that stopped the call before a store was touched.
/// It never carries a path, a scope string, a stored answer, a rule text or a candidate id.
///
/// Workspace intelligence is owner-only: the Product Operation Registry marks every command in
/// this family `Unsupported` for a remote workspace and `OperatorOnly` for a Peer host, so a
/// remote workspace is refused before any work starts, a peer host always refuses, and the
/// controller never runs one of these against a peer's workspace locally - it forwards only to
/// obtain the owner's explicit refusal. The answer has to come from the machine that owns that
/// workspace's control record, storage tree and model library.
#[tauri::command]
pub async fn rescan_rules(
    _state: State<'_, AppState>,
    request: RescanRulesRequest,
) -> Result<RescanReport, WorkspaceIntelligenceCommandError> {
    resolve_rescan_rules(request).await
}

/// Runs one explicit rules scan of one workspace.
///
/// The answer is codes and counters only: no prompt, no answer, no rule text and no path. A workspace
/// this host does not govern answers its own code (`remote_workspace_unsupported` above all), an off
/// or baseline workspace answers `scope_not_intelligent` without reading anything, a missing or
/// unresolvable model reference answers `model_unresolvable`, and a busy host answers `scope_busy`.
///
/// Workspace intelligence is owner-only: the Product Operation Registry marks every command in
/// this family `Unsupported` for a remote workspace and `OperatorOnly` for a Peer host, so a
/// remote workspace is refused before any work starts, a peer host always refuses, and the
/// controller never runs one of these against a peer's workspace locally - it forwards only to
/// obtain the owner's explicit refusal. The answer has to come from the machine that owns that
/// workspace's control record, storage tree and model library.
#[tauri::command]
pub async fn scan_rules(
    _state: State<'_, AppState>,
    request: ScanRulesRequest,
) -> Result<ScanReport, WorkspaceIntelligenceCommandError> {
    resolve_scan_rules(request).await
}

/// Lists one workspace's rule candidates: what a human decides about, and what is in effect.
///
/// Workspace intelligence is owner-only: the Product Operation Registry marks every command in
/// this family `Unsupported` for a remote workspace and `OperatorOnly` for a Peer host, so a
/// remote workspace is refused before any work starts, a peer host always refuses, and the
/// controller never runs one of these against a peer's workspace locally - it forwards only to
/// obtain the owner's explicit refusal. The answer has to come from the machine that owns that
/// workspace's control record, storage tree and model library.
#[tauri::command]
pub async fn list_rule_candidates(
    _state: State<'_, AppState>,
    request: ListRuleCandidatesRequest,
) -> Result<CandidateListView, WorkspaceIntelligenceCommandError> {
    resolve_list_rule_candidates(request).await
}

/// Decides one rule candidate: approve it, reject it, or withdraw an approval - the
/// approval/publish gate.
///
/// Workspace intelligence is owner-only: the Product Operation Registry marks every command in
/// this family `Unsupported` for a remote workspace and `OperatorOnly` for a Peer host, so a
/// remote workspace is refused before any work starts, a peer host always refuses, and the
/// controller never runs one of these against a peer's workspace locally - it forwards only to
/// obtain the owner's explicit refusal. The answer has to come from the machine that owns that
/// workspace's control record, storage tree and model library.
#[tauri::command]
pub async fn decide_rule_candidate(
    _state: State<'_, AppState>,
    request: DecideRuleCandidateRequest,
) -> Result<CandidateDecisionView, WorkspaceIntelligenceCommandError> {
    resolve_decide_rule_candidate(request).await
}

/// Adds one rule the human typed to this workspace's rules, effective at once.
///
/// The answer carries the rule this call is about - its code, its content-addressed id, the stored
/// text, its origin and its state, plus the file revision the store answered. A human rule needs no
/// model, no classification and no approval step: it lands approved, so the only codes are
/// `rule_added`, `already_added` (the identical text is the same content-addressed rule, and the
/// answer names the state it really holds - a revoked rule stays revoked), `blank_rule`,
/// `rule_too_long`, `human_rule_limit_reached`, `scope_off`, `scope_busy`, and the control and
/// remote codes the rest of this family answers. Every refusal writes nothing, and the call is safe
/// to replay: identical text never becomes a second rule.
///
/// Workspace intelligence is owner-only: the Product Operation Registry marks every command in
/// this family `Unsupported` for a remote workspace and `OperatorOnly` for a Peer host, so a
/// remote workspace is refused before any work starts, a peer host always refuses, and the
/// controller never runs one of these against a peer's workspace locally - it forwards only to
/// obtain the owner's explicit refusal. The answer has to come from the machine that owns that
/// workspace's control record, storage tree and model library.
#[tauri::command]
pub async fn add_workspace_intelligence_rule(
    _state: State<'_, AppState>,
    request: AddWorkspaceRuleRequest,
) -> Result<WorkspaceRuleAddView, WorkspaceIntelligenceCommandError> {
    resolve_add_workspace_rule(request).await
}

/// Merges one workspace's pending rule proposals, right now.
///
/// The answer is codes and candidate ids only: no rule text, no user text and no path. A merge
/// applies only what the classification proved certainly unique; a duplicate, an equivalent or a
/// conflicting proposal stays a proposal with its reason code, and a classifier that fails or
/// elapses applies nothing. A workspace this host does not govern answers its own code
/// (`remote_workspace_unsupported` above all), an off or baseline workspace answers
/// `scope_not_intelligent` without reading anything, and a record naming no model answers
/// `model_unresolvable`.
///
/// Workspace intelligence is owner-only: the Product Operation Registry marks every command in
/// this family `Unsupported` for a remote workspace and `OperatorOnly` for a Peer host, so a
/// remote workspace is refused before any work starts, a peer host always refuses, and the
/// controller never runs one of these against a peer's workspace locally - it forwards only to
/// obtain the owner's explicit refusal. The answer has to come from the machine that owns that
/// workspace's control record, storage tree and model library.
#[tauri::command]
pub async fn merge_rule_candidates(
    _state: State<'_, AppState>,
    request: MergeRuleCandidatesRequest,
) -> Result<OfflineMergeView, WorkspaceIntelligenceCommandError> {
    resolve_merge_rule_candidates(request).await
}

/// Rolls one recorded offline merge back, returning every rule it applied to pending.
///
/// This is a maintenance action: it deliberately does not require the workspace to be in the
/// `Intelligent` tier and does not read its model reference, because it makes no model call and
/// performs no learning IO - it only undoes a merge that was already authorised and recorded. It
/// still requires a scope this host governs, so an unknown workspace answers its own code and a
/// remote workspace answers `remote_workspace_unsupported`.
///
/// Workspace intelligence is owner-only: the Product Operation Registry marks every command in
/// this family `Unsupported` for a remote workspace and `OperatorOnly` for a Peer host, so a
/// remote workspace is refused before any work starts, a peer host always refuses, and the
/// controller never runs one of these against a peer's workspace locally - it forwards only to
/// obtain the owner's explicit refusal. The answer has to come from the machine that owns that
/// workspace's control record, storage tree and model library.
#[tauri::command]
pub async fn rollback_rule_merge(
    _state: State<'_, AppState>,
    request: RollbackRuleMergeRequest,
) -> Result<OfflineMergeView, WorkspaceIntelligenceCommandError> {
    resolve_rollback_rule_merge(request).await
}

/// Lists every model this build's library stores, for the workspace model picker.
///
/// It is the read the selection commands are the write of: what this returns is exactly what
/// `set_workspace_intelligence_model` can accept, so a surface never offers an id the facade then
/// refuses. Rows are id, display name and `enabled` only - no key, endpoint, provider or stored
/// payload - and a disabled model is listed as unavailable instead of being hidden. A library that
/// cannot be read is an explicit failure (`model_library_unavailable`), never an empty list.
///
/// Workspace intelligence is owner-only: the Product Operation Registry marks every command in
/// this family `Unsupported` for a remote workspace and `OperatorOnly` for a Peer host, so a
/// remote workspace is refused before any work starts, a peer host always refuses, and the
/// controller never runs one of these against a peer's workspace locally - it forwards only to
/// obtain the owner's explicit refusal. The answer has to come from the machine that owns that
/// workspace's control record, storage tree and model library, so a locally-derived model list is
/// never offered for a peer's workspace.
#[tauri::command]
pub async fn list_workspace_intelligence_models(
    _state: State<'_, AppState>,
    request: ListWorkspaceModelsRequest,
) -> Result<WorkspaceModelsResponse, WorkspaceIntelligenceCommandError> {
    resolve_list_workspace_models(request).await
}

/// Binds one concrete model as the workspace's governance model.
///
/// The answer carries the selection's own code (`bound`, `selection_unresolvable`,
/// `blank_model_reference`, `scope_busy`, a control code) and the workspace row to render next. The
/// id must name exactly one enabled model in this build's library: an id it cannot resolve writes
/// nothing at all, and rebinding replaces the stored id directly - there is no confirmation step
/// and no comparison against the old value, because the selection is one fact the human states. The
/// write goes to this host's control record and never touches the switch, the policy or the stored
/// migration decision.
///
/// Workspace intelligence is owner-only: the Product Operation Registry marks every command in
/// this family `Unsupported` for a remote workspace and `OperatorOnly` for a Peer host, so a
/// remote workspace is refused before any work starts, a peer host always refuses, and the
/// controller never runs one of these against a peer's workspace locally - it forwards only to
/// obtain the owner's explicit refusal. The answer has to come from the machine that owns that
/// workspace's control record, storage tree and model library.
#[tauri::command]
pub async fn set_workspace_intelligence_model(
    _state: State<'_, AppState>,
    request: SetWorkspaceModelRequest,
) -> Result<WorkspaceModelSelectionResponse, WorkspaceIntelligenceCommandError> {
    resolve_set_workspace_model(request).await
}

/// Withdraws the workspace's governance model, and nothing else.
///
/// The switch stays on, the policy and the stored migration decision stay stored, and the tier
/// returns to `baseline`; a scope that binds no model answers `nothing_selected` and is not
/// rewritten for it. The answer carries the code and the workspace row to render next, like the
/// bind.
///
/// Workspace intelligence is owner-only: the Product Operation Registry marks every command in
/// this family `Unsupported` for a remote workspace and `OperatorOnly` for a Peer host, so a
/// remote workspace is refused before any work starts, a peer host always refuses, and the
/// controller never runs one of these against a peer's workspace locally - it forwards only to
/// obtain the owner's explicit refusal. The answer has to come from the machine that owns that
/// workspace's control record, storage tree and model library.
#[tauri::command]
pub async fn clear_workspace_intelligence_model(
    _state: State<'_, AppState>,
    request: ClearWorkspaceModelRequest,
) -> Result<WorkspaceModelSelectionResponse, WorkspaceIntelligenceCommandError> {
    resolve_clear_workspace_model(request).await
}

/// The status of the host this process holds, or the status that says it holds none.
///
/// No host is a state this command reports rather than an error it fails with: a surface
/// asks once, reads `surfaceAvailable` and `unavailability`, and hides the section. A
/// failure stays reserved for a fault on the way to a host this process really has.
async fn resolve_status(
) -> Result<WorkspaceIntelligenceAppStatus, WorkspaceIntelligenceCommandError> {
    #[cfg(not(feature = "workspace-intelligence-host"))]
    let answer = {
        // This build compiles no host body, so the facade of the typed `NotCompiled`
        // handle is the whole answer: it reports the surface as unavailable with
        // `host_not_compiled` and enumerates no scope, without reading a slot, the
        // filesystem or the catalogue. The app module compiles in every build for exactly
        // this call.
        let app = WorkspaceIntelligenceHost::not_compiled().app();
        Ok(app.status().await)
    };
    #[cfg(feature = "workspace-intelligence-host")]
    let answer = match host_slot::installed_app().await {
        Ok(app) => Ok(app.status().await),
        // The typed slot refusal, not its projection into a command error: this command
        // reports the refusal as the state it answers rather than as a failure.
        Err(unavailable) => Ok(unavailable_status(unavailable)),
    };
    answer
}

/// The status a compiled build answers when this process holds no host.
///
/// A missing host is not a command failure here, so this projection carries the two codes
/// every other command reports as `code` and `detail`, in the status's own two fields:
/// `unavailability` names the class (`host_not_installed`, `host_closed` or `host_skipped`)
/// and `reason` names the decision behind it (`drain_timed_out`,
/// `host_skip_shared_runtime`). Without that second code a surface could not tell an exit
/// path that finished from one that stopped waiting.
///
/// The row list is empty rather than absent: this process enumerated no scope, and the
/// facade only ever reports scopes a host owned.
#[cfg(feature = "workspace-intelligence-host")]
fn unavailable_status(unavailable: HostUnavailable) -> WorkspaceIntelligenceAppStatus {
    WorkspaceIntelligenceAppStatus {
        // `unavailable` is the host state for "no scope is held by this process and a
        // typed reason explains why", which is what each of these answers says. The code
        // in `unavailability` stays the specific one.
        host_state: WorkspaceIntelligenceHostState::Unavailable.code().to_owned(),
        reason: unavailable.detail().map(str::to_owned),
        surface_available: false,
        unavailability: Some(unavailable.code().to_owned()),
        scopes: Vec::new(),
        // The profile declaration is a fact of this build, so the fabricated status
        // carries it too: no host still declares what this build wired, and a user of
        // this build can only be in the embedded deployment.
        profiles: p3_profile_declarations(RuntimeDeployment::Embedded),
    }
}

async fn resolve_scope_status(
    request: GetScopeStatusRequest,
) -> Result<WorkspaceIntelligenceScopeStatus, WorkspaceIntelligenceCommandError> {
    #[cfg(not(feature = "workspace-intelligence-host"))]
    let answer = {
        // No host means no scope to name, so the payload is never read.
        let _ = &request;
        Err(WorkspaceIntelligenceCommandError::not_compiled())
    };
    #[cfg(feature = "workspace-intelligence-host")]
    let answer = {
        let app = installed().await?;
        app.scope_status(&request.workspace_id)
            .await
            .map_err(WorkspaceIntelligenceCommandError::from_refusal)
    };
    answer
}

async fn resolve_preview_legacy(
    request: PreviewLegacyRequest,
) -> Result<LegacyPreviewReport, WorkspaceIntelligenceCommandError> {
    #[cfg(not(feature = "workspace-intelligence-host"))]
    let answer = {
        let _ = &request;
        Err(WorkspaceIntelligenceCommandError::not_compiled())
    };
    #[cfg(feature = "workspace-intelligence-host")]
    let answer = {
        let app = installed().await?;
        app.preview_legacy(&request.workspace_id)
            .await
            .map_err(WorkspaceIntelligenceCommandError::from_refusal)
    };
    answer
}

async fn resolve_prepare_enable(
    request: PrepareEnableRequest,
) -> Result<(), WorkspaceIntelligenceCommandError> {
    #[cfg(not(feature = "workspace-intelligence-host"))]
    let answer = {
        let _ = &request;
        Err(WorkspaceIntelligenceCommandError::not_compiled())
    };
    #[cfg(feature = "workspace-intelligence-host")]
    let answer = {
        let app = installed().await?;
        app.prepare_enable(&request.workspace_id)
            .await
            .map_err(WorkspaceIntelligenceCommandError::from_refusal)
    };
    answer
}

async fn resolve_cancel_enable(
    request: CancelEnableRequest,
) -> Result<CancelEnableResponse, WorkspaceIntelligenceCommandError> {
    #[cfg(not(feature = "workspace-intelligence-host"))]
    let answer = {
        let _ = &request;
        Err(WorkspaceIntelligenceCommandError::not_compiled())
    };
    #[cfg(feature = "workspace-intelligence-host")]
    let answer = {
        let app = installed().await?;
        let cancelled = app.cancel_enable(&request.workspace_id).await;
        Ok(CancelEnableResponse { cancelled })
    };
    answer
}

async fn resolve_confirm_enable(
    request: ConfirmEnableRequest,
) -> Result<ConfirmReport, WorkspaceIntelligenceCommandError> {
    #[cfg(not(feature = "workspace-intelligence-host"))]
    let answer = {
        let _ = &request;
        Err(WorkspaceIntelligenceCommandError::not_compiled())
    };
    #[cfg(feature = "workspace-intelligence-host")]
    let answer = {
        let app = installed().await?;
        app.confirm_enable(&request.workspace_id, request.decision)
            .await
            .map_err(WorkspaceIntelligenceCommandError::from_refusal)
    };
    answer
}

async fn resolve_disable(
    request: DisableRequest,
) -> Result<DisableReport, WorkspaceIntelligenceCommandError> {
    #[cfg(not(feature = "workspace-intelligence-host"))]
    let answer = {
        let _ = &request;
        Err(WorkspaceIntelligenceCommandError::not_compiled())
    };
    #[cfg(feature = "workspace-intelligence-host")]
    let answer = {
        let app = installed().await?;
        app.disable(&request.workspace_id, request.expected_generation)
            .await
            .map_err(WorkspaceIntelligenceCommandError::from_refusal)
    };
    answer
}

async fn resolve_list_entries(
    request: ListEntriesRequest,
) -> Result<Vec<EntryReport>, WorkspaceIntelligenceCommandError> {
    #[cfg(not(feature = "workspace-intelligence-host"))]
    let answer = {
        let _ = &request;
        Err(WorkspaceIntelligenceCommandError::not_compiled())
    };
    #[cfg(feature = "workspace-intelligence-host")]
    let answer = {
        let app = installed().await?;
        app.list_entries(&request.workspace_id)
            .await
            .map_err(WorkspaceIntelligenceCommandError::from_refusal)
    };
    answer
}

async fn resolve_delete_entry(
    request: DeleteEntryRequest,
) -> Result<(), WorkspaceIntelligenceCommandError> {
    #[cfg(not(feature = "workspace-intelligence-host"))]
    let answer = {
        let _ = &request;
        Err(WorkspaceIntelligenceCommandError::not_compiled())
    };
    #[cfg(feature = "workspace-intelligence-host")]
    let answer = {
        let app = installed().await?;
        app.delete_entry(
            &request.workspace_id,
            &request.entry_id,
            request.expected_revision,
        )
        .await
        .map_err(WorkspaceIntelligenceCommandError::from_refusal)
    };
    answer
}

async fn resolve_rescan_rules(
    request: RescanRulesRequest,
) -> Result<RescanReport, WorkspaceIntelligenceCommandError> {
    #[cfg(not(feature = "workspace-intelligence-host"))]
    let answer = {
        // This build compiles no host body, so there is no learning progress to discard and the
        // command answers the same `host_not_compiled` code every other command answers.
        let _ = &request;
        Err(WorkspaceIntelligenceCommandError::not_compiled())
    };
    #[cfg(feature = "workspace-intelligence-host")]
    let answer = {
        let app = installed().await?;
        app.rescan_rules(&request.workspace_id)
            .await
            .map_err(WorkspaceIntelligenceCommandError::from_refusal)
    };
    answer
}

async fn resolve_scan_rules(
    request: ScanRulesRequest,
) -> Result<ScanReport, WorkspaceIntelligenceCommandError> {
    #[cfg(not(feature = "workspace-intelligence-host"))]
    let answer = {
        // No host body means no pass can run, and no model is resolved for one.
        let _ = &request;
        Err(WorkspaceIntelligenceCommandError::not_compiled())
    };
    #[cfg(feature = "workspace-intelligence-host")]
    let answer = {
        let app = installed().await?;
        app.scan_rules(&request.workspace_id)
            .await
            .map_err(WorkspaceIntelligenceCommandError::from_refusal)
    };
    answer
}

async fn resolve_list_rule_candidates(
    request: ListRuleCandidatesRequest,
) -> Result<CandidateListView, WorkspaceIntelligenceCommandError> {
    #[cfg(not(feature = "workspace-intelligence-host"))]
    let answer = {
        // No host body means no candidate document is reachable, so nothing is listed.
        let _ = &request;
        Err(WorkspaceIntelligenceCommandError::not_compiled())
    };
    #[cfg(feature = "workspace-intelligence-host")]
    let answer = {
        let app = installed().await?;
        app.list_rule_candidates(&request.workspace_id)
            .await
            .map_err(WorkspaceIntelligenceCommandError::from_refusal)
    };
    answer
}

async fn resolve_decide_rule_candidate(
    request: DecideRuleCandidateRequest,
) -> Result<CandidateDecisionView, WorkspaceIntelligenceCommandError> {
    #[cfg(not(feature = "workspace-intelligence-host"))]
    let answer = {
        // No host body means no candidate document to settle: the decision is not even attempted.
        let _ = &request;
        Err(WorkspaceIntelligenceCommandError::not_compiled())
    };
    #[cfg(feature = "workspace-intelligence-host")]
    let answer = {
        // An unknown decision value is refused here, before the slot is read or a store is opened,
        // so a typo can never be settled as an approval.
        let decision = request.decision_of()?;
        let app = installed().await?;
        app.decide_rule_candidate(&request.workspace_id, &request.candidate_id, decision)
            .await
            .map_err(WorkspaceIntelligenceCommandError::from_refusal)
    };
    answer
}

async fn resolve_add_workspace_rule(
    request: AddWorkspaceRuleRequest,
) -> Result<WorkspaceRuleAddView, WorkspaceIntelligenceCommandError> {
    #[cfg(not(feature = "workspace-intelligence-host"))]
    let answer = {
        // No host body means no candidate store to write: the rule is not even attempted.
        let _ = &request;
        Err(WorkspaceIntelligenceCommandError::not_compiled())
    };
    #[cfg(feature = "workspace-intelligence-host")]
    let answer = {
        let app = installed().await?;
        // The text travels as the caller typed it: every answer about it - a blank rule, an
        // over-long one, a cap - is the facade's own code, so this layer neither pre-checks nor
        // trims what the human wrote.
        app.add_workspace_rule(&request.workspace_id, &request.text)
            .await
            .map_err(WorkspaceIntelligenceCommandError::from_refusal)
    };
    answer
}

async fn resolve_merge_rule_candidates(
    request: MergeRuleCandidatesRequest,
) -> Result<OfflineMergeView, WorkspaceIntelligenceCommandError> {
    #[cfg(not(feature = "workspace-intelligence-host"))]
    let answer = {
        // No host body means no classifier and no candidate document: the merge is not attempted.
        let _ = &request;
        Err(WorkspaceIntelligenceCommandError::not_compiled())
    };
    #[cfg(feature = "workspace-intelligence-host")]
    let answer = {
        let app = installed().await?;
        app.merge_pending_rules(&request.workspace_id)
            .await
            .map_err(WorkspaceIntelligenceCommandError::from_refusal)
    };
    answer
}

async fn resolve_rollback_rule_merge(
    request: RollbackRuleMergeRequest,
) -> Result<OfflineMergeView, WorkspaceIntelligenceCommandError> {
    #[cfg(not(feature = "workspace-intelligence-host"))]
    let answer = {
        // No host body means no merge log to undo.
        let _ = &request;
        Err(WorkspaceIntelligenceCommandError::not_compiled())
    };
    #[cfg(feature = "workspace-intelligence-host")]
    let answer = {
        let app = installed().await?;
        app.rollback_rule_merge(&request.workspace_id, &request.merge_id)
            .await
            .map_err(WorkspaceIntelligenceCommandError::from_refusal)
    };
    answer
}

async fn resolve_list_workspace_models(
    request: ListWorkspaceModelsRequest,
) -> Result<WorkspaceModelsResponse, WorkspaceIntelligenceCommandError> {
    #[cfg(not(feature = "workspace-intelligence-host"))]
    let answer = {
        // No host body means no configuration is reachable for a picker, so the listing is not
        // attempted and no empty list is invented.
        let _ = &request;
        Err(WorkspaceIntelligenceCommandError::not_compiled())
    };
    #[cfg(feature = "workspace-intelligence-host")]
    let answer = {
        let app = installed().await?;
        let models = app
            .list_workspace_models(&request.workspace_id)
            .await
            .map_err(WorkspaceIntelligenceCommandError::from_refusal)?;
        Ok(WorkspaceModelsResponse { models })
    };
    answer
}

async fn resolve_set_workspace_model(
    request: SetWorkspaceModelRequest,
) -> Result<WorkspaceModelSelectionResponse, WorkspaceIntelligenceCommandError> {
    #[cfg(not(feature = "workspace-intelligence-host"))]
    let answer = {
        // No host body means no control record to write and no model library to resolve against.
        let _ = &request;
        Err(WorkspaceIntelligenceCommandError::not_compiled())
    };
    #[cfg(feature = "workspace-intelligence-host")]
    let answer = {
        let app = installed().await?;
        let report = app
            .set_workspace_model(&request.workspace_id, &request.model_id)
            .await
            .map_err(WorkspaceIntelligenceCommandError::from_refusal)?;
        selection_response(&app, &request.workspace_id, report).await
    };
    answer
}

async fn resolve_clear_workspace_model(
    request: ClearWorkspaceModelRequest,
) -> Result<WorkspaceModelSelectionResponse, WorkspaceIntelligenceCommandError> {
    #[cfg(not(feature = "workspace-intelligence-host"))]
    let answer = {
        // No host body means no control record to rewrite.
        let _ = &request;
        Err(WorkspaceIntelligenceCommandError::not_compiled())
    };
    #[cfg(feature = "workspace-intelligence-host")]
    let answer = {
        let app = installed().await?;
        let report = app
            .clear_workspace_model(&request.workspace_id)
            .await
            .map_err(WorkspaceIntelligenceCommandError::from_refusal)?;
        selection_response(&app, &request.workspace_id, report).await
    };
    answer
}

/// The row a selection answers with, read after the write this call just made.
///
/// The code is the report's own answer carried verbatim, so a surface branches on one value
/// whether the call changed the record or refused to. The row is read afterwards rather than
/// assembled from the report, because it is the same projection the status command answers: a
/// surface that renders a `nothing_selected` or a `scope_busy` answer still shows the workspace as
/// it really is. If the row cannot be read the whole call fails rather than answering a code with
/// no state beside it, and every selection call is safe to repeat - a rebind stores the same id and
/// a second clear answers `nothing_selected`.
#[cfg(feature = "workspace-intelligence-host")]
async fn selection_response(
    app: &WorkspaceIntelligenceApp,
    workspace_id: &str,
    report: WorkspaceModelSelectionReport,
) -> Result<WorkspaceModelSelectionResponse, WorkspaceIntelligenceCommandError> {
    let scope = app
        .scope_status(workspace_id)
        .await
        .map_err(WorkspaceIntelligenceCommandError::from_refusal)?;
    Ok(WorkspaceModelSelectionResponse {
        code: report.code,
        scope,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use openbitfun_core::service::workspace_intelligence::{CandidateView, RejectionCountView};
    use serde_json::json;

    #[test]
    fn the_command_error_serializes_its_code_and_keeps_detail_null() {
        let error = WorkspaceIntelligenceCommandError {
            code: "source_changed".to_owned(),
            detail: None,
        };
        assert_eq!(
            serde_json::to_value(&error).expect("the error serializes"),
            json!({ "code": "source_changed", "detail": null }),
            "a refusal without a second code still answers the field, as null"
        );
        assert_eq!(
            error.to_string(),
            "source_changed",
            "the display is the code alone"
        );

        let closed = WorkspaceIntelligenceCommandError {
            code: "host_closed".to_owned(),
            detail: Some("drain_timed_out".to_owned()),
        };
        assert_eq!(
            serde_json::to_value(&closed).expect("the error serializes"),
            json!({ "code": "host_closed", "detail": "drain_timed_out" }),
            "a class code carries the underlying decision as detail"
        );
        assert_eq!(
            closed.to_string(),
            "host_closed: drain_timed_out",
            "the display names both codes in English"
        );
    }

    /// Blocks the regression where the two new commands stop carrying the documented request
    /// fields, or where the merge answer stops being codes and candidate ids.
    #[test]
    fn the_merge_requests_carry_their_fields_and_the_answer_carries_only_codes() {
        use openbitfun_core::service::workspace_intelligence::OfflineMergeProposalView;

        let merged: MergeRuleCandidatesRequest =
            serde_json::from_value(json!({ "workspaceId": "workspace-1" }))
                .expect("a merge request is one workspace id");
        assert_eq!(merged.workspace_id, "workspace-1");

        let rolled_back: RollbackRuleMergeRequest = serde_json::from_value(
            json!({ "workspaceId": "workspace-1", "mergeId": "merge-1" }),
        )
        .expect("a rollback request names the merge");
        assert_eq!(rolled_back.workspace_id, "workspace-1");
        assert_eq!(rolled_back.merge_id, "merge-1");

        let answer = OfflineMergeView {
            code: "merged".to_owned(),
            merge_id: "merge-1".to_owned(),
            applied: vec!["candidate-1".to_owned()],
            proposals: vec![OfflineMergeProposalView {
                candidate_id: "candidate-2".to_owned(),
                reason_code: "equivalent_to".to_owned(),
            }],
            rolled_back: false,
        };
        assert_eq!(
            serde_json::to_value(&answer).expect("the answer serializes"),
            json!({
                "code": "merged",
                "mergeId": "merge-1",
                "applied": ["candidate-1"],
                "proposals": [{ "candidateId": "candidate-2", "reasonCode": "equivalent_to" }],
                "rolledBack": false,
            }),
            "the answer is codes and candidate ids, in camel case"
        );
    }

    #[cfg(feature = "workspace-intelligence-host")]
    #[test]
    fn every_slot_refusal_becomes_its_class_code_and_its_own_detail() {        let cases = [
            (HostUnavailable::NotInstalled, "host_not_installed", None),
            (
                HostUnavailable::Closed("drain_timed_out"),
                "host_closed",
                Some("drain_timed_out"),
            ),
            (
                HostUnavailable::Skipped("host_skip_shared_runtime"),
                "host_skipped",
                Some("host_skip_shared_runtime"),
            ),
            (HostUnavailable::NotCompiled, "host_not_compiled", None),
        ];
        for (unavailable, code, detail) in cases {
            let error = WorkspaceIntelligenceCommandError::from_unavailable(unavailable);
            assert_eq!(error.code, code, "the class code of {unavailable:?}");
            assert_eq!(
                error.detail.as_deref(),
                detail,
                "the detail of {unavailable:?}"
            );
        }
    }

    /// A compiled build that holds no host answers a status, not an error.
    ///
    /// The status carries the same two codes every other command would answer as `code`
    /// and `detail`, so a surface reads one vocabulary: the class in `unavailability` and
    /// the decision behind it in `reason`. A surface that only saw the class could not
    /// tell a finished drain from one that stopped waiting.
    #[cfg(feature = "workspace-intelligence-host")]
    #[test]
    fn a_missing_host_answers_a_status_with_its_class_and_its_decision() {
        let cases = [
            (HostUnavailable::NotInstalled, "host_not_installed", None),
            (
                HostUnavailable::Closed("drain_timed_out"),
                "host_closed",
                Some("drain_timed_out"),
            ),
            (
                HostUnavailable::Skipped("host_skip_shared_runtime"),
                "host_skipped",
                Some("host_skip_shared_runtime"),
            ),
        ];
        for (unavailable, code, detail) in cases {
            let status = unavailable_status(unavailable);
            assert_eq!(
                status.unavailability.as_deref(),
                Some(code),
                "the class of {unavailable:?}"
            );
            assert_eq!(
                status.reason.as_deref(),
                detail,
                "the decision behind {unavailable:?}"
            );
            assert!(
                !status.surface_available,
                "no host means no surface: {unavailable:?}"
            );
            assert_eq!(
                status.host_state, "unavailable",
                "these answers hold no scope and name a typed reason: {unavailable:?}"
            );
            assert!(
                status.scopes.is_empty(),
                "no host enumerated no scope: {unavailable:?}"
            );
        }

        let closed = serde_json::to_value(unavailable_status(HostUnavailable::Closed(
            "drain_timed_out",
        )))
        .expect("the status serializes");
        assert_eq!(
            closed["unavailability"],
            json!("host_closed"),
            "the class travels in camelCase: {closed}"
        );
        assert_eq!(
            closed["surfaceAvailable"],
            json!(false),
            "the surface flag travels in camelCase: {closed}"
        );
        assert_eq!(closed["reason"], json!("drain_timed_out"), "{closed}");
    }

    /// Names every refusal variant once. This match is the exhaustiveness guard: a new
    /// `AppRefusal` variant cannot reach this tree without failing to compile here.
    #[cfg(feature = "workspace-intelligence-host")]
    fn refusal_name(refusal: &AppRefusal) -> &'static str {        match refusal {
            AppRefusal::Stopping => "Stopping",
            AppRefusal::NotPrepared => "NotPrepared",
            AppRefusal::AlreadyEnabled => "AlreadyEnabled",
            AppRefusal::Host(_) => "Host",
            AppRefusal::ControlChanged => "ControlChanged",
            AppRefusal::DecisionConflict => "DecisionConflict",
            AppRefusal::SourceChanged => "SourceChanged",
            AppRefusal::SourceUnreadable => "SourceUnreadable",
            AppRefusal::InvalidDecision(_) => "InvalidDecision",
            AppRefusal::Control(_) => "Control",
            AppRefusal::Entry(_) => "Entry",
            AppRefusal::StaleGeneration => "StaleGeneration",
            AppRefusal::WorkspaceNotFound => "WorkspaceNotFound",
            AppRefusal::Internal => "Internal",
        }
    }

    #[cfg(feature = "workspace-intelligence-host")]
    #[test]
    fn every_refusal_becomes_its_own_code_without_a_detail() {
        let refusals = vec![
            AppRefusal::Stopping,
            AppRefusal::NotPrepared,
            AppRefusal::AlreadyEnabled,
            AppRefusal::Host("host_refused".to_owned()),
            AppRefusal::ControlChanged,
            AppRefusal::DecisionConflict,
            AppRefusal::SourceChanged,
            AppRefusal::SourceUnreadable,
            AppRefusal::InvalidDecision("blank_key".to_owned()),
            AppRefusal::Control("control_record_missing".to_owned()),
            AppRefusal::Entry("revision_conflict".to_owned()),
            AppRefusal::StaleGeneration,
            AppRefusal::WorkspaceNotFound,
            AppRefusal::Internal,
        ];
        assert_eq!(refusals.len(), 14, "one case per variant");
        for refusal in refusals {
            let name = refusal_name(&refusal);
            let error = WorkspaceIntelligenceCommandError::from_refusal(refusal.clone());
            assert_eq!(error.code, refusal.code(), "the code of {name}");
            assert!(
                error.detail.is_none(),
                "a facade refusal already answers its most specific code: {name}"
            );
        }
    }

    #[test]
    fn the_requests_read_camel_case_payloads_and_the_decision_round_trips() {
        let status: GetScopeStatusRequest =
            serde_json::from_value(json!({ "workspaceId": "workspace-a" }))
                .expect("the workspace-scoped request reads");
        assert_eq!(status.workspace_id, "workspace-a");
        let preview: PreviewLegacyRequest =
            serde_json::from_value(json!({ "workspaceId": "workspace-a" }))
                .expect("the preview request reads");
        assert_eq!(preview.workspace_id, "workspace-a");
        let prepare: PrepareEnableRequest =
            serde_json::from_value(json!({ "workspaceId": "workspace-a" }))
                .expect("the preparation request reads");
        assert_eq!(prepare.workspace_id, "workspace-a");
        let cancel: CancelEnableRequest =
            serde_json::from_value(json!({ "workspaceId": "workspace-a" }))
                .expect("the cancellation request reads");
        assert_eq!(cancel.workspace_id, "workspace-a");

        let disable: DisableRequest = serde_json::from_value(
            json!({ "workspaceId": "workspace-a", "expectedGeneration": 7 }),
        )
        .expect("the OFF request reads a numeric generation");
        assert_eq!(disable.expected_generation, 7);

        let entries: ListEntriesRequest =
            serde_json::from_value(json!({ "workspaceId": "workspace-a" }))
                .expect("the entry-listing request reads");
        assert_eq!(entries.workspace_id, "workspace-a");

        let deleted: DeleteEntryRequest = serde_json::from_value(json!({
            "workspaceId": "workspace-a",
            "entryId": "entry-1",
            "expectedRevision": 3
        }))
        .expect("the entry-deletion request reads a numeric revision");
        assert_eq!(deleted.workspace_id, "workspace-a");
        assert_eq!(deleted.entry_id, "entry-1");
        assert_eq!(deleted.expected_revision, 3);

        let confirm: ConfirmEnableRequest = serde_json::from_value(json!({
            "workspaceId": "workspace-a",
            "decision": {
                "idempotencyKey": "decision-1",
                "decidedAtUnixMs": 1700000000000i64,
                "source": {
                    "rowCount": 2,
                    "rowsDigest": "digest",
                    "schemaShape": "shape",
                    "derivedTreeHash": "derived",
                    "notesTreeHash": "notes",
                    "dbPresent": true
                },
                "assignments": [
                    { "kind": "keep_shared", "key": "row-1", "workspace": null },
                    { "kind": "assign_to", "key": "row-2", "workspace": "workspace-b" }
                ]
            }
        }))
        .expect("the confirmation request reads a nested decision");
        assert_eq!(confirm.workspace_id, "workspace-a");
        let decision = &confirm.decision;
        assert_eq!(decision.idempotency_key, "decision-1");
        assert_eq!(decision.decided_at_unix_ms, 1_700_000_000_000);
        assert_eq!(decision.source.row_count, 2);
        assert!(decision.source.db_present);
        let kinds: Vec<&str> = decision
            .assignments
            .iter()
            .map(|assignment| assignment.kind.as_str())
            .collect();
        assert_eq!(kinds, vec!["keep_shared", "assign_to"]);
        assert_eq!(decision.assignments[0].workspace, None);
        assert_eq!(
            decision.assignments[1].workspace.as_deref(),
            Some("workspace-b")
        );
    }

    #[cfg(not(feature = "workspace-intelligence-host"))]
    mod no_feature_tests {
        use super::super::*;
        use openbitfun_core::service::workspace_intelligence::FingerprintDto;

        /// The status command answers the availability state of a build without a host,
        /// and every other command refuses with the same code.
        ///
        /// `get_status` is the channel a surface probes: it reads
        /// `surfaceAvailable = false` and `unavailability = host_not_compiled` and hides
        /// the section instead of parsing an error. The eight operations refuse, and they
        /// refuse before they read the request payload.
        #[tokio::test]
        async fn the_status_answers_the_missing_host_and_every_operation_refuses() {
            let status = resolve_status()
                .await
                .expect("a build without the host answers a status instead of failing");
            assert_eq!(
                status.unavailability.as_deref(),
                Some("host_not_compiled"),
                "the status names the build's own reason"
            );
            assert!(
                !status.surface_available,
                "a build without the host shows no surface"
            );
            assert_eq!(
                status.host_state, "not_compiled",
                "the host state is the handle's own `NotCompiled` state"
            );
            assert!(
                status.scopes.is_empty(),
                "a build without the host enumerates no scope"
            );

            let decision = MigrationDecisionInput {
                idempotency_key: "decision-1".to_owned(),
                decided_at_unix_ms: 1_700_000_000_000,
                source: FingerprintDto {
                    row_count: 0,
                    rows_digest: "digest".to_owned(),
                    schema_shape: "shape".to_owned(),
                    derived_tree_hash: "derived".to_owned(),
                    notes_tree_hash: "notes".to_owned(),
                    db_present: false,
                },
                assignments: Vec::new(),
            };
            let answers = [
                resolve_scope_status(GetScopeStatusRequest {
                    workspace_id: "workspace-a".to_owned(),
                })
                .await
                .map(|_| ()),
                resolve_preview_legacy(PreviewLegacyRequest {
                    workspace_id: "workspace-a".to_owned(),
                })
                .await
                .map(|_| ()),
                resolve_prepare_enable(PrepareEnableRequest {
                    workspace_id: "workspace-a".to_owned(),
                })
                .await
                .map(|_| ()),
                resolve_cancel_enable(CancelEnableRequest {
                    workspace_id: "workspace-a".to_owned(),
                })
                .await
                .map(|_| ()),
                resolve_confirm_enable(ConfirmEnableRequest {
                    workspace_id: "workspace-a".to_owned(),
                    decision,
                })
                .await
                .map(|_| ()),
                resolve_disable(DisableRequest {
                    workspace_id: "workspace-a".to_owned(),
                    expected_generation: 1,
                })
                .await
                .map(|_| ()),
                resolve_list_entries(ListEntriesRequest {
                    workspace_id: "workspace-a".to_owned(),
                })
                .await
                .map(|_| ()),
                resolve_delete_entry(DeleteEntryRequest {
                    workspace_id: "workspace-a".to_owned(),
                    entry_id: "entry-1".to_owned(),
                    expected_revision: 1,
                })
                .await
                .map(|_| ()),
            ];
            for (index, answer) in answers.into_iter().enumerate() {
                match answer {
                    Err(error) => {
                        assert_eq!(
                            error.code, "host_not_compiled",
                            "operation {index} answers the not-compiled code"
                        );
                        assert!(
                            error.detail.is_none(),
                            "the not-compiled answer carries no second code: operation {index}"
                        );
                    }
                    Ok(()) => panic!("operation {index} answered instead of refusing"),
                }
            }
        }
    }

    /// Blocks the regression where a rule command's request stops being camelCase, which would
    /// silently drop the workspace id a surface sent, and where a decision request loses the
    /// decision itself.
    #[test]
    fn the_three_rule_commands_take_camel_case_requests() {
        let scan: ScanRulesRequest =
            serde_json::from_value(json!({ "workspaceId": "workspace-1" }))
                .expect("the scan request");
        assert_eq!(scan.workspace_id, "workspace-1");

        let list: ListRuleCandidatesRequest =
            serde_json::from_value(json!({ "workspaceId": "workspace-1" }))
                .expect("the listing request");
        assert_eq!(list.workspace_id, "workspace-1");

        for decision in ["approve", "reject", "revoke"] {
            let request: DecideRuleCandidateRequest = serde_json::from_value(json!({
                "workspaceId": "workspace-1",
                "candidateId": "cand-1",
                "decision": decision,
            }))
            .expect("the decision request");
            assert_eq!(request.workspace_id, "workspace-1");
            assert_eq!(request.candidate_id, "cand-1");
            assert_eq!(
                request.decision_of().map(|value| value.code()),
                Ok(decision),
                "the request carries the decision a surface chose"
            );
        }

        assert!(
            serde_json::from_value::<ScanRulesRequest>(json!({ "workspace_id": "workspace-1" }))
                .is_err(),
            "a snake_case payload is not the documented shape"
        );
        assert!(
            serde_json::from_value::<DecideRuleCandidateRequest>(json!({
                "workspaceId": "workspace-1",
                "candidateId": "cand-1",
            }))
            .is_err(),
            "a decision request without its decision is not the documented shape"
        );
    }

    /// Blocks the regression where an unknown decision value reaches the store, or where its
    /// refusal stops being a stable code a surface can branch on.
    #[test]
    fn an_unknown_decision_value_is_refused_before_any_store_is_opened() {
        let request: DecideRuleCandidateRequest = serde_json::from_value(json!({
            "workspaceId": "workspace-1",
            "candidateId": "cand-1",
            "decision": "delete",
        }))
        .expect("the payload is well formed");
        let error = request
            .decision_of()
            .expect_err("an unknown decision is refused");
        assert_eq!(error.code, "unknown_candidate_decision");
        assert!(error.detail.is_none(), "the refusal names no second code");
    }

    /// Blocks the regression where a rule response renames a code, drops a counter or leaks a field
    /// that is not the candidate's own statement.
    #[test]
    fn the_scan_listing_and_decision_responses_are_camel_case_and_carry_codes() {
        let report = serde_json::to_value(ScanReport {
            code: "generated".to_owned(),
            model_id: Some("model-1".to_owned()),
            sessions_listed: 2,
            sessions_scanned: 2,
            sessions_read: 3,
            prompts_examined: 3,
            answers_examined: 1,
            prompts_sent: 3,
            answers_sent: 1,
            prompts_excluded: 0,
            prompts_rejected: 4,
            admitted_unattested: 2,
            rejection_counts: vec![RejectionCountView {
                code: "denied_submission_kind".to_owned(),
                count: 4,
            }],
            answers_excluded: 1,
            candidates: 2,
            sessions_settled: 2,
            sessions_pending: 0,
            sessions_without_turns: 0,
            sessions_inconsistent: 0,
            source_codes: Vec::new(),
            released: 0,
            release_code: None,
            dedup_code: Some("provider_failed".to_owned()),
            store_code: None,
        })
        .expect("the scan report serializes");
        assert_eq!(report["code"], json!("generated"));
        assert_eq!(report["modelId"], json!("model-1"));
        assert_eq!(report["sessionsListed"], json!(2));
        assert_eq!(report["answersExamined"], json!(1));
        assert_eq!(
            report["answersExcluded"],
            json!(1),
            "an answer the store will never send is reported beside the prompts' own count"
        );
        assert_eq!(report["dedupCode"], json!("provider_failed"));
        assert_eq!(report["releaseCode"], serde_json::Value::Null);
        assert_eq!(report["storeCode"], serde_json::Value::Null);
        assert_eq!(
            report["sessionsWithoutTurns"],
            json!(0),
            "an idle Session is counted apart from a broken one"
        );
        assert_eq!(report["sessionsInconsistent"], json!(0));
        assert_eq!(report["sourceCodes"], json!([]));
        assert_eq!(
            report["sessionsRead"],
            json!(3),
            "a Session that was read and refused is not a Session that was scanned"
        );
        assert_eq!(report["promptsRejected"], json!(4));
        assert_eq!(
            report["admittedUnattested"],
            json!(2),
            "admitted-with-no-record is reported, because it is how much of the input nothing attested"
        );
        assert_eq!(
            report["rejectionCounts"],
            json!([{ "code": "denied_submission_kind", "count": 4 }]),
            "one row per reason, in the pass's own order, with its stable code"
        );

        let view = serde_json::to_value(CandidateListView {
            pending: vec![candidate_view("cand-1", "run the focused test first")],
            effective: Vec::new(),
            retired: Vec::new(),
            revoked: Vec::new(),
        })
        .expect("the listing serializes");
        assert_eq!(view["pending"][0]["candidateId"], json!("cand-1"));
        assert_eq!(
            view["pending"][0]["ruleText"],
            json!("run the focused test first")
        );
        assert_eq!(view["pending"][0]["sourceKind"], json!("prompt"));
        assert_eq!(
            view["pending"][0]["origin"],
            json!("ai"),
            "a model-proposed row says so, so a surface can tell it from one a human typed"
        );
        assert_eq!(view["pending"][0]["modelId"], json!("model-1"));
        assert_eq!(view["pending"][0]["controlGeneration"], json!(7));
        assert_eq!(
            view["pending"][0]["decidedAtRevision"],
            serde_json::Value::Null,
            "a proposal has no decision revision yet"
        );
        assert_eq!(view["pending"][0]["lastMergeId"], serde_json::Value::Null);
        assert_eq!(view["pending"][0]["reasonCode"], serde_json::Value::Null);
        assert_eq!(view["effective"], json!([]));
        assert_eq!(view["revoked"], json!([]));

        // A withdrawn rule and a retired proposal each carry the facts that explain them.
        let withdrawn = serde_json::to_value(CandidateListView {
            pending: Vec::new(),
            effective: Vec::new(),
            retired: vec![CandidateView {
                reason_code: Some("equivalent_to".to_owned()),
                ..candidate_view("cand-2", "always run the focused test first")
            }],
            revoked: vec![CandidateView {
                decided_at_revision: Some(9),
                last_merge_id: Some("merge-1".to_owned()),
                ..candidate_view("cand-3", "prefer no tests")
            }],
        })
        .expect("the listing serializes");
        assert_eq!(withdrawn["retired"][0]["reasonCode"], json!("equivalent_to"));
        assert_eq!(
            withdrawn["revoked"][0]["decidedAtRevision"],
            json!(9),
            "a withdrawn rule names the revision that withdrew it"
        );
        assert_eq!(withdrawn["revoked"][0]["lastMergeId"], json!("merge-1"));

        // A human-written rule is the one row whose origin is not `ai`.
        let human = serde_json::to_value(CandidateView {
            source_kind: "human".to_owned(),
            origin: "human".to_owned(),
            model_id: String::new(),
            ..candidate_view("cand-4", "never edit generated files by hand")
        })
        .expect("the human row serializes");
        assert_eq!(human["origin"], json!("human"));
        assert_eq!(human["sourceKind"], json!("human"));
        assert_eq!(human["modelId"], json!(""));

        let decision = serde_json::to_value(CandidateDecisionView {
            candidate_id: "cand-1".to_owned(),
            code: "approved".to_owned(),
            state: "approved".to_owned(),
            revision: Some(4),
            effective: true,
        })
        .expect("the decision serializes");
        assert_eq!(
            decision,
            json!({
                "candidateId": "cand-1",
                "code": "approved",
                "state": "approved",
                "revision": 4,
                "effective": true,
            })
        );

        // The withdrawal of an approval is the same view with its own code and state, so a
        // surface renders it without a second response type.
        let revoked = serde_json::to_value(CandidateDecisionView {
            candidate_id: "cand-1".to_owned(),
            code: "revoked".to_owned(),
            state: "revoked".to_owned(),
            revision: Some(5),
            effective: false,
        })
        .expect("the withdrawal serializes");
        assert_eq!(
            revoked,
            json!({
                "candidateId": "cand-1",
                "code": "revoked",
                "state": "revoked",
                "revision": 5,
                "effective": false,
            })
        );
    }

    /// One candidate row of the fixtures, in the shape the facade answers.
    fn candidate_view(candidate_id: &str, rule_text: &str) -> CandidateView {
        CandidateView {
            candidate_id: candidate_id.to_owned(),
            rule_text: rule_text.to_owned(),
            source_kind: "prompt".to_owned(),
            origin: "ai".to_owned(),
            model_id: "model-1".to_owned(),
            control_generation: 7,
            decided_at_revision: None,
            last_merge_id: None,
            reason_code: None,
        }
    }

    /// One workspace row of the model fixtures, in the shape the status command answers.
    #[cfg(feature = "workspace-intelligence-host")]
    fn scope_status_fixture(model_id: &str) -> WorkspaceIntelligenceScopeStatus {
        use openbitfun_core::service::workspace_intelligence::{
            PersistedCursorReport, WorkspaceModelBindingView,
        };

        WorkspaceIntelligenceScopeStatus {
            workspace_id: "workspace-1".to_owned(),
            tier: "intelligent".to_owned(),
            availability: "available".to_owned(),
            control_fault: None,
            degraded: false,
            host_state: None,
            block: None,
            binding_review_required: false,
            migration: None,
            generation: Some(3),
            cursor: PersistedCursorReport {
                state: "absent".to_owned(),
                fault: None,
            },
            policy: None,
            model: Some(WorkspaceModelBindingView {
                model_id: model_id.to_owned(),
                model_name: Some("Model A".to_owned()),
            }),
        }
    }

    /// Blocks a regression where the three model commands stop taking the documented camelCase
    /// requests, where the picker's listing stops being id + display name + enabled, or where a
    /// selection's refusal stops travelling in `code` and starts failing the call.
    #[cfg(feature = "workspace-intelligence-host")]
    #[test]
    fn the_model_commands_take_camel_case_requests_and_answer_with_a_code_and_a_scope() {
        use openbitfun_core::service::workspace_intelligence::{
            MODEL_SELECTION_BLANK_CODE, MODEL_SELECTION_BOUND_CODE, MODEL_SELECTION_CLEARED_CODE,
            MODEL_SELECTION_NOTHING_SELECTED_CODE, MODEL_SELECTION_UNRESOLVABLE_CODE,
        };

        let list: ListWorkspaceModelsRequest =
            serde_json::from_value(json!({ "workspaceId": "workspace-1" }))
                .expect("the listing request");
        assert_eq!(list.workspace_id, "workspace-1");

        let set: SetWorkspaceModelRequest = serde_json::from_value(json!({
            "workspaceId": "workspace-1",
            "modelId": "model-a",
        }))
        .expect("the selection request");
        assert_eq!(set.workspace_id, "workspace-1");
        assert_eq!(set.model_id, "model-a");

        let clear: ClearWorkspaceModelRequest =
            serde_json::from_value(json!({ "workspaceId": "workspace-1" }))
                .expect("the withdrawal request");
        assert_eq!(clear.workspace_id, "workspace-1");

        assert!(
            serde_json::from_value::<SetWorkspaceModelRequest>(json!({
                "workspace_id": "workspace-1",
                "model_id": "model-a",
            }))
            .is_err(),
            "a snake_case payload is not the documented shape"
        );
        assert!(
            serde_json::from_value::<SetWorkspaceModelRequest>(
                json!({ "workspaceId": "workspace-1" })
            )
            .is_err(),
            "a selection without its model is not the documented shape"
        );

        let listing = serde_json::to_value(WorkspaceModelsResponse {
            models: vec![
                WorkspaceModelOptionView {
                    model_id: "model-a".to_owned(),
                    display_name: "Model A".to_owned(),
                    enabled: true,
                },
                WorkspaceModelOptionView {
                    model_id: "model-b".to_owned(),
                    display_name: "Model B".to_owned(),
                    enabled: false,
                },
            ],
        })
        .expect("the listing serializes");
        assert_eq!(
            listing,
            json!({
                "models": [
                    { "modelId": "model-a", "displayName": "Model A", "enabled": true },
                    { "modelId": "model-b", "displayName": "Model B", "enabled": false },
                ]
            }),
            "the picker gets id, name and enabled in camel case, with the disabled row kept"
        );

        // Every selection answer is an answer of the view, not a command failure: the code a
        // surface branches on travels in `code` beside the row to render.
        for code in [
            MODEL_SELECTION_BOUND_CODE,
            MODEL_SELECTION_CLEARED_CODE,
            MODEL_SELECTION_NOTHING_SELECTED_CODE,
            MODEL_SELECTION_UNRESOLVABLE_CODE,
            MODEL_SELECTION_BLANK_CODE,
        ] {
            let answer = serde_json::to_value(WorkspaceModelSelectionResponse {
                code: code.to_owned(),
                scope: scope_status_fixture("model-a"),
            })
            .expect("the selection serializes");
            assert_eq!(answer["code"], json!(code), "the selection code {code}");
            assert_eq!(
                answer["scope"]["workspaceId"],
                json!("workspace-1"),
                "the row to render next is the status row: {code}"
            );
        }

        let bound = serde_json::to_value(WorkspaceModelSelectionResponse {
            code: "bound".to_owned(),
            scope: scope_status_fixture("model-a"),
        })
        .expect("the selection serializes");
        assert_eq!(
            bound["scope"]["model"],
            json!({ "modelId": "model-a", "modelName": "Model A" }),
            "the row names the model now in force"
        );
        assert_eq!(
            bound.as_object().expect("an object").len(),
            2,
            "the answer is the code and the row, and nothing else"
        );
    }
}
