//! Server-owned translations between behavior-light wire DTOs and runtime or
//! service-owner types.

use openbitfun_agent_runtime::sdk::{
    AgentRunHandle, AgentRunRequest, AgentSessionRestoreRequest, AgentSessionRestoreResult,
    DialogSubmitOutcome, SessionSelector,
};
use openbitfun_agent_runtime::session_state::{ProcessingPhase, SessionState};
use openbitfun_app_server_protocol::agent::{
    RunMessage, RunResponse, RunSessionSpec, SubmitDialogTurnBody, SubmitDialogTurnResponse,
};
use openbitfun_app_server_protocol::config::AgentProfileView;
use openbitfun_app_server_protocol::event::ConfigUpdate;
use openbitfun_app_server_protocol::git::{
    GitBranch, GitBranchStats, GitFileStatus, GitLinesChanged, GitStatus, GitTrustReport,
    GitTrustState,
};
use openbitfun_app_server_protocol::session::{
    RestoreSessionMessage, RestoreSessionResponse, SessionProcessingPhase, SessionRuntimeState,
};
use openbitfun_runtime_ports::{
    AgentDialogTurnRequest, AgentSubmissionSource, DialogSubmissionPolicy,
};

/// Projects one `agent/submitDialogTurn` body into the runtime request.
///
/// A body that carries no policy is a client that declared nothing, and this
/// server is only the transport for it: keep the desktop-UI routing label so
/// queue priority and per-source turn behavior stay exactly as before, and
/// claim no provenance rather than attesting a human desktop submission the
/// client never made.
///
/// A client that does send a policy keeps the routing label it chose, and its
/// attestation is still dropped: only a host that receives the human action can
/// attest a source, so a transport client must not be able to assert owner
/// provenance by setting `sourceAttested` on the wire. The flag stays
/// deserializable because the same policy also crosses our own runtime IPC,
/// where the desktop UI's attestation is real and must survive.
pub(super) fn submit_dialog_turn_request(mut body: SubmitDialogTurnBody) -> AgentDialogTurnRequest {
    body.policy = body.policy.map(DialogSubmissionPolicy::without_source_attestation);
    body.to_request(
        DialogSubmissionPolicy::for_source(AgentSubmissionSource::DesktopUi)
            .without_source_attestation(),
    )
}

pub(super) fn submit_dialog_turn_response(
    outcome: DialogSubmitOutcome,
) -> SubmitDialogTurnResponse {
    match outcome {
        DialogSubmitOutcome::Started {
            session_id,
            turn_id,
        } => SubmitDialogTurnResponse::Started {
            session_id,
            turn_id,
        },
        DialogSubmitOutcome::Queued {
            session_id,
            turn_id,
        } => SubmitDialogTurnResponse::Queued {
            session_id,
            turn_id,
        },
    }
}

/// Projects one `agent/run` request into the runtime request.
///
/// The wire `source` is a routing label: it selects queue priority and
/// per-source turn behavior, so it is forwarded exactly as the client sent it
/// and no route changes. It is never an attestation, and this projection does
/// not try to make it one: the submission owner records no provenance from a
/// label, because only a dialog entry that received the human action can attest
/// a source.
pub(super) fn run_request(request: &RunMessage) -> AgentRunRequest {
    let session = match &request.session {
        RunSessionSpec::Existing { session_id } => SessionSelector::existing(session_id),
        RunSessionSpec::Create {
            session_name,
            agent_type,
            workspace_id,
            workspace_path,
        } => SessionSelector::create(session_name, agent_type, workspace_path.clone())
            .with_workspace_id(workspace_id.clone()),
    };
    let mut runtime_request = AgentRunRequest::new(session, &request.message);
    if let Some(turn_id) = &request.turn_id {
        runtime_request = runtime_request.with_turn_id(turn_id);
    }
    if let Some(source) = request.source {
        runtime_request = runtime_request.with_source(source);
    }
    runtime_request
}

pub(super) fn run_response(handle: AgentRunHandle) -> RunResponse {
    RunResponse {
        session_id: handle.session_id,
        turn_id: handle.turn_id,
        agent_type: handle.agent_type,
        accepted: handle.accepted,
    }
}

pub(super) fn restore_session_request(
    request: RestoreSessionMessage,
) -> AgentSessionRestoreRequest {
    AgentSessionRestoreRequest {
        workspace_id: request.workspace_id,
        workspace_path: request.workspace_path,
        session_id: request.session_id,
        include_internal: request.include_internal,
        remote_connection_id: request.remote_connection_id,
        remote_ssh_host: request.remote_ssh_host,
    }
}

pub(super) fn restore_session_response(
    result: AgentSessionRestoreResult,
) -> RestoreSessionResponse {
    RestoreSessionResponse {
        session: result.session,
        state: session_state(result.state),
    }
}

pub(super) fn session_state(value: SessionState) -> SessionRuntimeState {
    match value {
        SessionState::Idle => SessionRuntimeState::Idle,
        SessionState::Processing {
            current_turn_id,
            phase,
        } => SessionRuntimeState::Processing {
            current_turn_id,
            phase: session_processing_phase(phase),
        },
        SessionState::Error { error, recoverable } => {
            SessionRuntimeState::Error { error, recoverable }
        }
    }
}

fn session_processing_phase(value: ProcessingPhase) -> SessionProcessingPhase {
    match value {
        ProcessingPhase::Starting => SessionProcessingPhase::Starting,
        ProcessingPhase::Compacting => SessionProcessingPhase::Compacting,
        ProcessingPhase::Thinking => SessionProcessingPhase::Thinking,
        ProcessingPhase::Streaming => SessionProcessingPhase::Streaming,
        ProcessingPhase::ToolCalling => SessionProcessingPhase::ToolCalling,
        ProcessingPhase::ToolConfirming => SessionProcessingPhase::ToolConfirming,
    }
}

pub(super) fn agent_profile_view(
    value: openbitfun_core::service::config::AgentProfileView,
) -> AgentProfileView {
    AgentProfileView {
        profile_id: value.profile_id,
        enabled_tools: value.enabled_tools,
        default_tools: value.default_tools,
        disabled_user_skills: value.disabled_user_skills,
        enabled_user_skills: value.enabled_user_skills,
    }
}

pub(super) fn model_config(
    value: openbitfun_core::service::config::AIModelConfig,
) -> Result<serde_json::Value, serde_json::Error> {
    serde_json::to_value(value)
}

pub(super) fn git_status(value: openbitfun_core::service::git::GitStatus) -> GitStatus {
    GitStatus {
        staged: value.staged.into_iter().map(git_file_status).collect(),
        unstaged: value.unstaged.into_iter().map(git_file_status).collect(),
        untracked: value.untracked,
        conflicts: value.conflicts,
        current_branch: value.current_branch,
        ahead: value.ahead,
        behind: value.behind,
    }
}

pub(super) fn git_trust_report(
    value: openbitfun_core::service::git::GitTrustReport,
) -> GitTrustReport {
    GitTrustReport {
        state: git_trust_state(value.state),
        repository_path: value.repository_path,
        detail: value.detail,
        manual_command: value.manual_command,
    }
}

fn git_trust_state(value: openbitfun_core::service::git::GitTrustState) -> GitTrustState {
    match value {
        openbitfun_core::service::git::GitTrustState::Trusted => GitTrustState::Trusted,
        openbitfun_core::service::git::GitTrustState::TrustRequired => GitTrustState::TrustRequired,
        openbitfun_core::service::git::GitTrustState::NotARepository => {
            GitTrustState::NotARepository
        }
    }
}

fn git_file_status(value: openbitfun_core::service::git::GitFileStatus) -> GitFileStatus {
    GitFileStatus {
        path: value.path,
        status: value.status,
        index_status: value.index_status,
        workdir_status: value.workdir_status,
    }
}

pub(super) fn git_branch(value: openbitfun_core::service::git::GitBranch) -> GitBranch {
    GitBranch {
        name: value.name,
        current: value.current,
        remote: value.remote,
        upstream: value.upstream,
        ahead: value.ahead,
        behind: value.behind,
        last_commit: value.last_commit,
        last_commit_date: value.last_commit_date,
        base_branch: value.base_branch,
        child_branches: value.child_branches,
        merged_branches: value.merged_branches,
        branch_type: value.branch_type,
        has_conflicts: value.has_conflicts,
        can_merge: value.can_merge,
        is_stale: value.is_stale,
        merge_status: value.merge_status,
        stats: value.stats.map(|stats| GitBranchStats {
            commit_count: stats.commit_count,
            contributor_count: stats.contributor_count,
            file_changes: stats.file_changes,
            lines_changed: GitLinesChanged {
                additions: stats.lines_changed.additions,
                deletions: stats.lines_changed.deletions,
            },
            activity_score: stats.activity_score,
        }),
        created_at: value.created_at,
        last_activity_at: value.last_activity_at,
        tags: value.tags,
        description: value.description,
        linked_issues: value.linked_issues,
    }
}

pub(super) fn config_update(
    value: openbitfun_core::service::config::ConfigUpdateEvent,
) -> ConfigUpdate {
    use openbitfun_core::service::config::ConfigUpdateEvent;

    match value {
        ConfigUpdateEvent::ModelConfigurationUpdated => ConfigUpdate::ModelConfigurationUpdated,
        ConfigUpdateEvent::AIModelUpdated {
            model_id,
            model_name,
        } => ConfigUpdate::AiModelUpdated {
            model_id,
            model_name,
        },
        ConfigUpdateEvent::DefaultAIModelUpdated {
            model_id,
            model_name,
        } => ConfigUpdate::DefaultAiModelUpdated {
            model_id,
            model_name,
        },
        ConfigUpdateEvent::AppearanceUpdated { appearance_id } => {
            ConfigUpdate::AppearanceUpdated { appearance_id }
        }
        ConfigUpdateEvent::EditorUpdated => ConfigUpdate::EditorUpdated,
        ConfigUpdateEvent::TerminalUpdated => ConfigUpdate::TerminalUpdated,
        ConfigUpdateEvent::WorkspaceUpdated => ConfigUpdate::WorkspaceUpdated,
        ConfigUpdateEvent::AppUpdated => ConfigUpdate::AppUpdated,
        ConfigUpdateEvent::ConfigReloaded => ConfigUpdate::ConfigReloaded,
        ConfigUpdateEvent::ReasoningCatalogUpdated => ConfigUpdate::ReasoningCatalogUpdated,
        ConfigUpdateEvent::LogLevelUpdated { new_level } => {
            ConfigUpdate::LogLevelUpdated { new_level }
        }
        ConfigUpdateEvent::LoggingSensitiveDiagnosticsUpdated {
            include_sensitive_diagnostics,
        } => ConfigUpdate::LoggingSensitiveDiagnosticsUpdated {
            include_sensitive_diagnostics,
        },
        ConfigUpdateEvent::ModelsReconciled {
            invalidated_model_ids,
            default_models_changed,
            task_models_changed,
            agent_model_defaults_changed,
        } => ConfigUpdate::ModelsReconciled {
            invalidated_model_ids,
            default_models_changed,
            task_models_changed,
            agent_model_defaults_changed,
        },
    }
}

#[cfg(test)]
mod tests {
    use openbitfun_app_server_protocol::agent::{RunMessage, RunSessionSpec, SubmitDialogTurnBody};
    use openbitfun_app_server_protocol::session::{SessionProcessingPhase, SessionRuntimeState};
    use openbitfun_runtime_ports::{
        AgentDialogTurnExecution, AgentSubmissionSource, DialogQueuePriority,
        DialogSubmissionPolicy,
    };

    fn submit_dialog_turn_body(policy: Option<DialogSubmissionPolicy>) -> SubmitDialogTurnBody {
        SubmitDialogTurnBody {
            session_id: "session-1".to_string(),
            message: "hello".to_string(),
            original_message: None,
            turn_id: None,
            execution: AgentDialogTurnExecution::Standard,
            agent_type: "general".to_string(),
            workspace_id: None,
            workspace_path: None,
            remote_connection_id: None,
            remote_ssh_host: None,
            policy,
            attachments: Vec::new(),
            metadata: serde_json::Map::new(),
        }
    }

    #[test]
    fn missing_dialog_policy_defaults_only_at_the_server_boundary() {
        let request = super::submit_dialog_turn_request(submit_dialog_turn_body(None));

        // The routing label default is unchanged: a legacy payload that omits
        // the policy still routes and prioritizes like a desktop UI turn.
        assert_eq!(
            request.policy.trigger_source,
            AgentSubmissionSource::DesktopUi
        );
        assert_eq!(
            request.policy.queue_priority,
            DialogQueuePriority::Normal,
            "the default must keep the desktop UI routing priority"
        );
        // Blocked regression: the server boundary defaulting an omitted policy
        // to an *attested* desktop UI submission, which persisted a
        // `desktop_ui` provenance record for a wire client that never declared
        // one and let that client's text reach rules learning.
        assert!(
            !request.policy.source_attested,
            "a policy this server defaulted is never an attestation"
        );
        assert_eq!(
            request.policy.attested_trigger_source(),
            None,
            "an omitted policy must record no provenance"
        );
        assert!(request.reply_route.is_none());
        assert!(request.prepended_reminders.is_empty());

        // A client that supplies its own policy keeps the routing label it
        // sent, and can never arrive attested.
        let declared = DialogSubmissionPolicy::for_source(AgentSubmissionSource::SdkHost);
        let declared_request =
            super::submit_dialog_turn_request(submit_dialog_turn_body(Some(declared)));
        assert_eq!(
            declared_request.policy.trigger_source,
            AgentSubmissionSource::SdkHost,
            "the client's routing label must stay exactly as it sent it"
        );
        assert_eq!(
            declared_request.policy.queue_priority,
            DialogQueuePriority::Normal
        );
        // Blocked regression: a transport client must not be able to assert
        // owner provenance, so an explicit policy may keep its label but never
        // its attestation.
        assert!(
            !declared_request.policy.source_attested,
            "an explicit wire policy can never arrive attested"
        );
        assert_eq!(
            declared_request.policy.attested_trigger_source(),
            None,
            "an explicit wire policy must record no provenance"
        );
    }

    /// Blocks a wire client asserting owner provenance itself.
    ///
    /// `sourceAttested` is part of the policy wire form, so a client can send
    /// it as `true`. Only the host knows whether a submission came from a human
    /// surface it owns, so the server boundary must strip the attestation and
    /// persist no `desktop_ui` record for a client that merely claims one.
    #[test]
    fn wire_client_cannot_assert_the_provenance_attestation() {
        let asserted: DialogSubmissionPolicy = serde_json::from_value(serde_json::json!({
            "triggerSource": "desktop_ui",
            "queuePriority": "normal",
            "sourceAttested": true,
        }))
        .expect("a wire client can serialize an attested policy");
        assert!(
            asserted.source_attested && asserted.attested_trigger_source().is_some(),
            "the policy wire form really can carry the attestation"
        );

        let request = super::submit_dialog_turn_request(submit_dialog_turn_body(Some(asserted)));
        assert_eq!(
            request.policy.trigger_source,
            AgentSubmissionSource::DesktopUi,
            "the client's routing label must stay exactly as it sent it"
        );
        assert_eq!(request.policy.queue_priority, DialogQueuePriority::Normal);
        assert!(
            !request.policy.source_attested,
            "a transport client must not be able to assert owner provenance"
        );
        assert_eq!(
            request.policy.attested_trigger_source(),
            None,
            "a client-asserted attestation must persist no provenance"
        );
    }

    /// Blocks a boundary that narrows the client's routing label.
    ///
    /// `agent/run` forwards into the submission owner, which treats the source as
    /// a routing label only and writes no provenance from it. Dropping the label
    /// here would change queue priority and per-source turn behavior for every
    /// client that declares one, so the projection must pass it through exactly
    /// as sent and leave the attestation decision to the owner.
    #[test]
    fn run_request_forwards_the_client_routing_label() {
        let message = RunMessage {
            session: RunSessionSpec::Existing {
                session_id: "session-1".to_string(),
            },
            message: "hello".to_string(),
            turn_id: Some("turn-1".to_string()),
            source: Some(AgentSubmissionSource::DesktopUi),
        };

        let request = super::run_request(&message);

        assert_eq!(
            request.source,
            Some(AgentSubmissionSource::DesktopUi),
            "the routing label must reach the owner unchanged"
        );
        assert_eq!(request.message, "hello");
        assert_eq!(request.turn_id.as_deref(), Some("turn-1"));
    }

    #[test]
    fn runtime_session_state_maps_without_changing_wire_phase_names() {
        let state = super::session_state(
            openbitfun_agent_runtime::session_state::SessionState::Processing {
                current_turn_id: "turn-1".to_string(),
                phase: openbitfun_agent_runtime::session_state::ProcessingPhase::ToolCalling,
            },
        );

        assert!(matches!(
            state,
            SessionRuntimeState::Processing {
                phase: SessionProcessingPhase::ToolCalling,
                ..
            }
        ));
    }

    #[test]
    fn legacy_model_config_wire_document_is_the_owner_serialization() {
        let owner = openbitfun_core::service::config::AIModelConfig::default();
        let expected = serde_json::to_value(&owner).expect("owner config should serialize");

        assert_eq!(
            super::model_config(owner).expect("wire projection should serialize"),
            expected
        );
    }

    #[test]
    fn legacy_git_wire_projections_preserve_owner_json() {
        let status_json = serde_json::json!({
            "staged": [{
                "path": "src/main.rs",
                "status": "modified",
                "index_status": "M",
                "workdir_status": null
            }],
            "unstaged": [],
            "untracked": ["notes.txt"],
            "conflicts": ["Cargo.toml"],
            "current_branch": "main",
            "ahead": 2,
            "behind": 1
        });
        let status = serde_json::from_value(status_json.clone())
            .expect("owner Git status fixture should deserialize");
        assert_eq!(
            serde_json::to_value(super::git_status(status))
                .expect("wire Git status should serialize"),
            status_json
        );

        let branch_json = serde_json::json!({
            "name": "feature/schema-owner",
            "current": true,
            "remote": false,
            "upstream": "origin/feature/schema-owner",
            "ahead": 3,
            "behind": 0,
            "last_commit": "abc123",
            "last_commit_date": "2026-08-14T00:00:00Z",
            "base_branch": "main",
            "child_branches": ["feature/child"],
            "merged_branches": [],
            "branch_type": "feature",
            "has_conflicts": false,
            "can_merge": true,
            "is_stale": false,
            "merge_status": "clean",
            "stats": {
                "commit_count": 3,
                "contributor_count": 1,
                "file_changes": 4,
                "lines_changed": { "additions": 20, "deletions": 5 },
                "activity_score": 8
            },
            "created_at": "2026-08-13T00:00:00Z",
            "last_activity_at": "2026-08-14T00:00:00Z",
            "tags": ["schema"],
            "description": "schema owner migration",
            "linked_issues": ["#123"]
        });
        let branch = serde_json::from_value(branch_json.clone())
            .expect("owner Git branch fixture should deserialize");
        assert_eq!(
            serde_json::to_value(super::git_branch(branch))
                .expect("wire Git branch should serialize"),
            branch_json
        );
    }
}
