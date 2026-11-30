//! Workspace intelligence commands: the typed boundary between the Web UI and the core app
//! facade.
//!
//! Every command is one projection of `WorkspaceIntelligenceApp`, so this layer decides no
//! policy of its own: it resolves the facade of the host this process installed, calls one
//! operation and maps the answer to a stable code. Nothing here reads storage, a catalogue or
//! a lease directly, and no payload carries a scope, a path, a token or an error text.
//!
//! The module is compiled unconditionally so `tauri::generate_handler!` and the Product
//! Operation Registry see the same nine names in every build of this crate. A build without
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
    ConfirmReport, DisableReport, EntryReport, LegacyPreviewReport, MigrationDecisionInput,
    WorkspaceIntelligenceAppStatus, WorkspaceIntelligenceScopeStatus,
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
#[tauri::command]
pub async fn workspace_intelligence_get_status(
    _state: State<'_, AppState>,
) -> Result<WorkspaceIntelligenceAppStatus, WorkspaceIntelligenceCommandError> {
    resolve_status().await
}

/// One workspace's projection, read even when the host's last pass enumerated nothing.
#[tauri::command]
pub async fn workspace_intelligence_get_scope_status(
    _state: State<'_, AppState>,
    request: GetScopeStatusRequest,
) -> Result<WorkspaceIntelligenceScopeStatus, WorkspaceIntelligenceCommandError> {
    resolve_scope_status(request).await
}

/// One read-only preview of a workspace's legacy Memory source.
#[tauri::command]
pub async fn workspace_intelligence_preview_legacy(
    _state: State<'_, AppState>,
    request: PreviewLegacyRequest,
) -> Result<LegacyPreviewReport, WorkspaceIntelligenceCommandError> {
    resolve_preview_legacy(request).await
}

/// Queues one initial-enable preparation; the queued tenure stays with the host.
#[tauri::command]
pub async fn workspace_intelligence_prepare_enable(
    _state: State<'_, AppState>,
    request: PrepareEnableRequest,
) -> Result<(), WorkspaceIntelligenceCommandError> {
    resolve_prepare_enable(request).await
}

/// Revokes the queued preparation of one workspace.
#[tauri::command]
pub async fn workspace_intelligence_cancel_enable(
    _state: State<'_, AppState>,
    request: CancelEnableRequest,
) -> Result<CancelEnableResponse, WorkspaceIntelligenceCommandError> {
    resolve_cancel_enable(request).await
}

/// Confirms the one OFF-to-ON transition of one workspace.
#[tauri::command]
pub async fn workspace_intelligence_confirm_enable(
    _state: State<'_, AppState>,
    request: ConfirmEnableRequest,
) -> Result<ConfirmReport, WorkspaceIntelligenceCommandError> {
    resolve_confirm_enable(request).await
}

/// Stores one workspace OFF under the caller's expected generation.
#[tauri::command]
pub async fn workspace_intelligence_disable(
    _state: State<'_, AppState>,
    request: DisableRequest,
) -> Result<DisableReport, WorkspaceIntelligenceCommandError> {
    resolve_disable(request).await
}

/// Lists one workspace's human entries, the withdrawn ones included.
#[tauri::command]
pub async fn workspace_intelligence_list_entries(
    _state: State<'_, AppState>,
    request: ListEntriesRequest,
) -> Result<Vec<EntryReport>, WorkspaceIntelligenceCommandError> {
    resolve_list_entries(request).await
}

/// Withdraws one human entry under the caller's expected revision.
#[tauri::command]
pub async fn workspace_intelligence_delete_entry(
    _state: State<'_, AppState>,
    request: DeleteEntryRequest,
) -> Result<(), WorkspaceIntelligenceCommandError> {
    resolve_delete_entry(request).await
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

#[cfg(test)]
mod tests {
    use super::*;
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

    #[cfg(feature = "workspace-intelligence-host")]
    #[test]
    fn every_slot_refusal_becomes_its_class_code_and_its_own_detail() {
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
    fn refusal_name(refusal: &AppRefusal) -> &'static str {
        match refusal {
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
}
