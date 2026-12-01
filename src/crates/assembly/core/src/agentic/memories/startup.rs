use crate::agentic::memories::{MemoryPhase1Service, MemoryPhase2Runner};
use crate::agentic::SessionKind;
#[cfg(all(feature = "workspace-intelligence-host", feature = "agent-runtime"))]
use crate::infrastructure::{get_path_manager_arc, PathManager};
use crate::service::config::get_global_config_service;
use crate::service::config::types::GlobalConfig;
#[cfg(all(feature = "workspace-intelligence-host", feature = "agent-runtime"))]
use crate::service::workspace_intelligence::scoped_read_io::resolve_scope_route;
use log::{debug, info, warn};

#[derive(Debug, Clone)]
pub struct MemoryStartupRequest {
    pub session_id: String,
    pub session_kind: SessionKind,
    pub agent_type: String,
    pub workspace_path: Option<String>,
    /// Stable identifier of the workspace this turn runs in, when the caller knows
    /// it. It is the only key a scope route can be resolved for: it is never
    /// derived from a path, so a request without it keeps the legacy chain exactly
    /// as it behaves today.
    pub workspace_id: Option<String>,
    pub is_remote_workspace: bool,
    pub has_user_input: bool,
}

pub async fn start_memory_startup_task(request: MemoryStartupRequest) {
    if !memory_startup_is_eligible(&request) {
        debug!(
            "Memory startup skipped by eligibility gate: session_id={}, session_kind={:?}, agent_type={}, workspace_path={:?}, is_remote_workspace={}, has_user_input={}",
            request.session_id,
            request.session_kind,
            request.agent_type,
            request.workspace_path,
            request.is_remote_workspace,
            request.has_user_input
        );
        return;
    }

    let config = load_global_config().await;
    if !config.memories.generate_memories {
        debug!(
            "Memory startup skipped because generate_memories is disabled: session_id={}",
            request.session_id
        );
        return;
    }

    // D26 legacy run-chain circuit break (per scope). A workspace whose scope
    // routes memory to the scoped path must run no legacy memory pass at all, so
    // this gate returns before the spawned task prunes, collects, extracts or
    // dispatches anything. Only `ScopeRoute::NotRouted` (no record, or an
    // explicitly off record) keeps the legacy chain, which is why an OFF or never
    // switched workspace is unchanged byte for byte. The check is made in the turn
    // that would have started the pass, so a scope that changed since is never
    // reached through a stale decision of its own.
    #[cfg(all(feature = "workspace-intelligence-host", feature = "agent-runtime"))]
    if let Some(workspace_id) = request.workspace_id.as_deref() {
        let path_manager = get_path_manager_arc();
        if memory_startup_scope_is_blocked(path_manager.as_ref(), workspace_id).await {
            warn!(
                "Memory startup skipped because the workspace scope blocks the legacy memory chain: session_id={}, workspace_id={}",
                request.session_id, workspace_id
            );
            return;
        }
    }

    info!(
        "Memory startup task scheduled: session_id={}, session_kind={:?}, agent_type={}, workspace_path={:?}",
        request.session_id, request.session_kind, request.agent_type, request.workspace_path
    );
    tokio::spawn(async move {
        let started_at = std::time::Instant::now();
        info!(
            "Memory startup task started: session_id={}, generate_memories={}, use_memories={}",
            request.session_id, config.memories.generate_memories, config.memories.use_memories
        );
        let phase1 = match MemoryPhase1Service::new().await {
            Ok(service) => service,
            Err(error) => {
                warn!("Memory phase1 service initialization failed: {}", error);
                return;
            }
        };
        match phase1
            .prune_stage1_outputs_for_retention(config.memories.max_unused_days)
            .await
        {
            Ok(pruned) if pruned > 0 => {
                info!(
                    "Memory startup pruned stale stage1 output rows: pruned={}, max_unused_days={}",
                    pruned, config.memories.max_unused_days
                );
            }
            Ok(_) => {}
            Err(error) => {
                warn!(
                    "Memory startup failed to prune stale stage1 output rows: {}",
                    error
                );
            }
        }
        if let Err(error) = phase1
            .run_once_excluding_session(Some(request.session_id.as_str()))
            .await
        {
            warn!("Memory phase1 startup run failed: {}", error);
        }
        info!(
            "Memory startup phase1 pass finished: session_id={}, elapsed_ms={}",
            request.session_id,
            started_at.elapsed().as_millis()
        );

        let phase2 = match MemoryPhase2Runner::new().await {
            Ok(runner) => runner,
            Err(error) => {
                warn!("Memory phase2 runner initialization failed: {}", error);
                return;
            }
        };
        if let Err(error) = phase2.run_once().await {
            warn!("Memory phase2 startup run failed: {}", error);
        }
        info!(
            "Memory startup task completed: session_id={}, duration_ms={}",
            request.session_id,
            started_at.elapsed().as_millis()
        );
    });
}

pub fn memory_startup_is_eligible(request: &MemoryStartupRequest) -> bool {
    if !request.has_user_input {
        return false;
    }
    if request.is_remote_workspace || request.workspace_path.is_none() {
        return false;
    }
    if matches!(
        request.session_kind,
        SessionKind::Subagent | SessionKind::EphemeralChild
    ) {
        return false;
    }
    let agent_type = request.agent_type.trim();
    !agent_type.is_empty() && agent_type != "MemoryPhase2"
}

/// True when this workspace scope owns the new memory path, so the legacy memory
/// chain must not run for it (D26).
///
/// Read-only: it resolves the persisted route of one workspace and writes no
/// control record, no anchor and no cognition row. Only `ScopeRoute::NotRouted`
/// keeps the legacy chain authoritative, so an off scope and a scope that never
/// switched both answer `false` while a routed scope answers `true`. An
/// unreadable record also answers `true`: AC-20 forbids disguising a damaged
/// record as off and letting the legacy chain run for a workspace that may well be
/// switched on.
///
/// The gate is a function of its two arguments, so a test drives it against a
/// temporary host root without a live application.
///
/// A build without the workspace-intelligence host cannot read a control record
/// and compiles no version of this gate: every turn keeps the legacy behavior it
/// has today. That build cannot read scoped content either, so no scope of it can
/// be routed to the new path in the first place.
#[cfg(all(feature = "workspace-intelligence-host", feature = "agent-runtime"))]
async fn memory_startup_scope_is_blocked(paths: &PathManager, workspace_id: &str) -> bool {
    let route = resolve_scope_route(paths, workspace_id).await;
    if !route.blocks_legacy_chain() {
        return false;
    }
    warn!(
        "Memory legacy chain is blocked by the workspace scope route: workspace_id={}, reason={}",
        workspace_id,
        route.diagnostic_code()
    );
    true
}

async fn load_global_config() -> GlobalConfig {
    match get_global_config_service().await {
        Ok(service) => service.get_config(None).await.unwrap_or_default(),
        Err(_) => GlobalConfig::default(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request() -> MemoryStartupRequest {
        MemoryStartupRequest {
            session_id: "session-a".to_string(),
            session_kind: SessionKind::Standard,
            agent_type: "Standard".to_string(),
            workspace_path: Some("workspace".to_string()),
            workspace_id: None,
            is_remote_workspace: false,
            has_user_input: true,
        }
    }

    #[test]
    fn memory_startup_requires_root_local_user_input() {
        assert!(memory_startup_is_eligible(&request()));

        assert!(!memory_startup_is_eligible(&MemoryStartupRequest {
            has_user_input: false,
            ..request()
        }));
        assert!(!memory_startup_is_eligible(&MemoryStartupRequest {
            is_remote_workspace: true,
            ..request()
        }));
        assert!(!memory_startup_is_eligible(&MemoryStartupRequest {
            session_kind: SessionKind::Subagent,
            ..request()
        }));
        assert!(!memory_startup_is_eligible(&MemoryStartupRequest {
            session_kind: SessionKind::EphemeralChild,
            ..request()
        }));
        assert!(!memory_startup_is_eligible(&MemoryStartupRequest {
            workspace_path: None,
            ..request()
        }));
    }

    /// D26/AC-16: the startup circuit break is decided per scope, and only a
    /// scope the new path routes is blocked.
    ///
    /// The three states are driven through the real fixture writer, so the answer
    /// comes from the same persisted anchor and control record a production turn
    /// reads: an enabled workspace is blocked, the same workspace after an explicit
    /// disable is not, and a workspace that never switched is not either.
    #[cfg(all(feature = "workspace-intelligence-host", feature = "test-support"))]
    #[tokio::test]
    async fn memory_startup_workspace_intelligence_scope_gate_blocks_a_routed_workspace_and_keeps_off() {
        use crate::service::workspace_intelligence::host_fixture;

        const ROUTED_WORKSPACE_ID: &str = "workspace-legacy-circuit-routed";
        const NEVER_SWITCHED_WORKSPACE_ID: &str = "workspace-legacy-circuit-unswitched";

        let routed_root = tempfile::tempdir().expect("temporary root");
        let routed_paths = host_fixture::test_path_manager(routed_root.path());
        host_fixture::seed_local_workspace(
            routed_paths.as_ref(),
            ROUTED_WORKSPACE_ID,
            &routed_root.path().join("workspace"),
        )
        .await
        .expect("the fixture seeds one local workspace");
        host_fixture::enable_workspace(routed_paths.as_ref(), ROUTED_WORKSPACE_ID)
            .await
            .expect("the fixture enables the scope");

        assert!(
            memory_startup_scope_is_blocked(routed_paths.as_ref(), ROUTED_WORKSPACE_ID).await,
            "an enabled scope must run no legacy memory pass for the turn"
        );

        host_fixture::disable_workspace(routed_paths.as_ref(), ROUTED_WORKSPACE_ID, None)
            .await
            .expect("the fixture disables the scope");
        assert!(
            !memory_startup_scope_is_blocked(routed_paths.as_ref(), ROUTED_WORKSPACE_ID).await,
            "an explicitly disabled scope keeps the legacy chain byte for byte"
        );

        let unswitched_root = tempfile::tempdir().expect("temporary root");
        let unswitched_paths = host_fixture::test_path_manager(unswitched_root.path());
        host_fixture::seed_local_workspace(
            unswitched_paths.as_ref(),
            NEVER_SWITCHED_WORKSPACE_ID,
            &unswitched_root.path().join("workspace"),
        )
        .await
        .expect("the fixture seeds one local workspace");
        assert!(
            !memory_startup_scope_is_blocked(unswitched_paths.as_ref(), NEVER_SWITCHED_WORKSPACE_ID)
                .await,
            "a workspace that never switched has no route and keeps the legacy chain"
        );
    }
}
