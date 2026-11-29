#[cfg(all(feature = "workspace-intelligence-host", feature = "agent-runtime"))]
use crate::infrastructure::PathManager;
use crate::service::config::global::GlobalConfigManager;
use crate::service::config::types::{AgentProfileConfig, GlobalConfig};
#[cfg(all(feature = "workspace-intelligence-host", feature = "agent-runtime"))]
use crate::service::workspace_intelligence::control::WorkspaceIntelligenceControl;
#[cfg(all(feature = "workspace-intelligence-host", feature = "agent-runtime"))]
use crate::service::workspace_intelligence::host::{
    read_persisted_host_id_state, PersistedHostId,
};
#[cfg(all(feature = "workspace-intelligence-host", feature = "agent-runtime"))]
use crate::service::workspace_intelligence::host_binding::LOCAL_EXECUTION_DOMAIN;
#[cfg(all(feature = "workspace-intelligence-host", feature = "agent-runtime"))]
use crate::service::workspace_intelligence::mode::{
    CapabilityDelivery, WorkspaceIntelligenceTier, WorkspaceModelResolution,
};
#[cfg(all(feature = "workspace-intelligence-host", feature = "agent-runtime"))]
use crate::service::workspace_intelligence::scope::{
    HostExecutionDomainKey, WorkspaceControlScope,
};
use crate::util::errors::OpenBitFunResult;
#[cfg(all(feature = "workspace-intelligence-host", feature = "agent-runtime"))]
use log::debug;
use openbitfun_agent_runtime::permission::{
    AUTO_APPROVE_ASK_CONTEXT_KEY, PERMISSION_MODE_CONTEXT_KEY,
};
use openbitfun_runtime_ports::{
    resolve_child_permission_policy, resolve_permission_policy, ChildPermissionPolicyLayers,
    PermissionApprovalStrategy, PermissionConstraintLayer, PermissionEffect, PermissionMode,
    PermissionPolicyLayers, PermissionRule, PermissionRuntimeCeiling, ResolvedPermissionPolicy,
};

/// Reads the effective mode a submission carried into tool execution.
///
/// The owning surface resolves the layered selection once and writes it to the
/// execution context, so this is a lookup and not a second resolution. The
/// legacy auto-approve flag is still honored for submissions and product
/// surfaces that predate the mode key.
pub(crate) fn permission_mode_from_context(
    global: &GlobalConfig,
    context_vars: &std::collections::HashMap<String, String>,
) -> PermissionMode {
    if let Some(mode) = context_vars
        .get(PERMISSION_MODE_CONTEXT_KEY)
        .map(String::as_str)
        .and_then(PermissionMode::parse)
    {
        return mode;
    }

    let default_mode = PermissionMode::from_config(&global.tool_permissions);
    match context_vars
        .get(AUTO_APPROVE_ASK_CONTEXT_KEY)
        .and_then(|value| value.parse::<bool>().ok())
    {
        // A legacy flag only speaks for the auto-approval half. It must not
        // downgrade a full-access selection that the same turn resolved.
        Some(true) if default_mode != PermissionMode::FullAccess => PermissionMode::AutoApprove,
        Some(false) if default_mode == PermissionMode::AutoApprove => PermissionMode::Ask,
        _ => default_mode,
    }
}

/// Reads the approval strategy a submission explicitly carried into tool
/// execution.
///
/// This is the top layer of the approval resolution: a turn that selected a
/// strategy writes it to the execution context, so a present value outranks
/// every configuration layer below it. An unknown or absent value yields `None`
/// and the lower layers decide.
pub(crate) fn context_approval_strategy(
    context_vars: &std::collections::HashMap<String, String>,
) -> Option<PermissionApprovalStrategy> {
    context_vars
        .get(openbitfun_agent_runtime::permission::PERMISSION_APPROVAL_STRATEGY_CONTEXT_KEY)
        .and_then(|value| match value.trim().to_ascii_lowercase().as_str() {
            "interactive" => Some(PermissionApprovalStrategy::Interactive),
            "immediate_allow" => Some(PermissionApprovalStrategy::ImmediateAllow),
            "model" => Some(PermissionApprovalStrategy::Model),
            _ => None,
        })
}

/// Resolves one round's approval strategy from the four existing layers.
///
/// Order, unchanged from the round executor that used to inline it: the
/// strategy the submission carried, then an `AutoApprove` permission mode, then
/// the legacy persisted `auto_approve_ask` flag, then the stored approval
/// configuration. It reads no clock, no storage and no workspace intelligence
/// fact, so the OFF path resolves exactly as it always did.
pub(crate) fn resolve_approval_strategy(
    global: &GlobalConfig,
    context_vars: &std::collections::HashMap<String, String>,
) -> PermissionApprovalStrategy {
    let legacy_auto_approval = global.tool_permissions.interaction.auto_approve_ask;
    context_approval_strategy(context_vars)
        .or_else(|| {
            context_vars
                .get(openbitfun_agent_runtime::permission::PERMISSION_MODE_CONTEXT_KEY)
                .and_then(|value| PermissionMode::parse(value))
                .and_then(|mode| {
                    (mode == PermissionMode::AutoApprove)
                        .then_some(PermissionApprovalStrategy::Model)
                })
        })
        .or_else(|| legacy_auto_approval.then_some(PermissionApprovalStrategy::Model))
        .unwrap_or(global.tool_permissions.approval.strategy)
}

/// True when a workspace-intelligence tier permits the permission commit point
/// to re-read the approval strategy.
///
/// This gate is a permission fact, so it is decided here, from the tier alone. It
/// deliberately does not ask the memory domain's scoped-read decision: that
/// decision also answers whether cognition content may enter the prompt, so
/// tightening the memory domain (host tenure, a user switch) would silently
/// disable a permission re-read, and loosening it would enable one, while
/// reviewing the approval strategy belongs to this owner.
///
/// `Off` keeps the round-start snapshot: the workspace carries no control record
/// in force, so a re-read would add IO to a decision that nothing moved. `Baseline`
/// and `Intelligent` both carry the switch. Whether such a workspace then holds
/// content to inject is a separate fact about its cognition partition and never
/// changes this gate.
#[cfg(all(feature = "workspace-intelligence-host", feature = "agent-runtime"))]
pub(crate) fn tier_permits_commit_point_reread(tier: WorkspaceIntelligenceTier) -> bool {
    match tier {
        WorkspaceIntelligenceTier::Off => false,
        WorkspaceIntelligenceTier::Baseline | WorkspaceIntelligenceTier::Intelligent => true,
    }
}

/// Observes this host's workspace-intelligence tier for one workspace and answers
/// whether that tier permits a commit-point re-read.
///
/// The round start resolves this once and carries the answer, so every approval
/// batch of that round reads one decision instead of observing the control record
/// again. That keeps an OFF workspace's batches free of host reads while the
/// answer still comes from the authority for "workspace intelligence is on": the
/// control record of this host and scope.
///
/// The observation is read-only and fails closed. An absent storage anchor, an
/// anchor this build cannot read, an unusable workspace id, an unreadable record
/// and a rejected scope all answer `false`, so the commit point keeps the
/// round-start snapshot instead of failing the request, and nothing is created,
/// repaired or deleted on the way. A damaged anchor is reported as such instead of
/// as a host that never minted one, because only the second is a normal state.
///
/// The scope chain is the one the scoped read uses — persisted anchor host id,
/// local execution domain, workspace scope — because a tier may not be derived
/// from a path, a device, an account or a process fact. It is written out here
/// instead of shared because the two callers ask different questions of the same
/// record; a change to how a workspace scope is derived must update both.
#[cfg(all(feature = "workspace-intelligence-host", feature = "agent-runtime"))]
pub(crate) async fn observe_commit_point_reread_permission(
    paths: &PathManager,
    workspace_id: &str,
) -> bool {
    let host_id = match read_persisted_host_id_state(paths).await {
        PersistedHostId::Present(host_id) => host_id,
        PersistedHostId::Absent => {
            debug!(
                "Permission commit point keeps the round-start decision: workspace_id={} reason=anchor_absent",
                workspace_id
            );
            return false;
        }
        // The anchor exists but this build cannot read it. That is not the same fact
        // as a host that never minted one, so it is reported separately; the answer
        // is the same fail-closed `false`.
        PersistedHostId::Unreadable => {
            debug!(
                "Permission commit point keeps the round-start decision: workspace_id={} reason=anchor_unreadable",
                workspace_id
            );
            return false;
        }
    };
    let Some(host) = HostExecutionDomainKey::new(&host_id, LOCAL_EXECUTION_DOMAIN) else {
        debug!(
            "Permission commit point keeps the round-start decision: workspace_id={} reason=host_key_unavailable",
            workspace_id
        );
        return false;
    };
    let Some(scope) = WorkspaceControlScope::new(&host, workspace_id) else {
        debug!(
            "Permission commit point keeps the round-start decision: workspace_id={} reason=scope_unavailable",
            workspace_id
        );
        return false;
    };
    let observation = WorkspaceIntelligenceControl::for_host(paths, host)
        .observe(&scope, CapabilityDelivery::Delivered, |_| {
            WorkspaceModelResolution::Unresolvable
        })
        .await;
    let tier = match observation {
        Ok(observation) => observation.mode.tier,
        Err(_) => {
            debug!(
                "Permission commit point keeps the round-start decision: workspace_id={} reason=control_unavailable",
                workspace_id
            );
            return false;
        }
    };
    let permitted = tier_permits_commit_point_reread(tier);
    debug!(
        "Permission commit point tier gate resolved: workspace_id={} tier={:?} reread_permitted={}",
        workspace_id, tier, permitted
    );
    permitted
}

/// Resolves the strategy the permission commit point must use.
///
/// The round-start snapshot stays authoritative unless every condition holds: the
/// round-start tier gate permits a re-read for this workspace
/// (`reread_permitted`), the fresh configuration was readable (`fresh`), and
/// nothing pinned the strategy already. A failure at any of those layers keeps the
/// snapshot; none of them rejects the request.
///
/// Three facts pin it: an invocation that selected the strategy itself (a CLI
/// `--auto` run, whose key arrives through turn metadata), a caller that already
/// marked the batch (`approval_strategy_pinned`), and a hook that explicitly
/// asked for user confirmation (the batch's hook ask). For the invocation case
/// the answer would be the same without the pin, because the first resolution
/// layer reads that same context key; the pin avoids the host read instead of
/// changing the decision.
#[cfg(all(feature = "workspace-intelligence-host", feature = "agent-runtime"))]
pub(crate) fn commit_point_approval_strategy(
    reread_permitted: bool,
    pinned: bool,
    fresh: Option<&GlobalConfig>,
    context_vars: &std::collections::HashMap<String, String>,
    snapshot: PermissionApprovalStrategy,
) -> PermissionApprovalStrategy {
    if !reread_permitted || pinned {
        return snapshot;
    }
    match fresh {
        Some(global) => resolve_approval_strategy(global, context_vars),
        None => snapshot,
    }
}

/// Loads the current global configuration, or reports why it is unavailable.
///
/// The permission commit point re-reads the same configuration the round start
/// read, through the same service, so the two cannot disagree about where the
/// configuration lives.
///
/// The failure policy deliberately differs from the round start's: the round
/// start falls back to `GlobalConfig::default()`, while a commit-point failure
/// keeps the round-start snapshot. A round that could not read its configuration
/// already decided with the default, and a later read must not silently replace
/// that decision with a different default.
#[cfg(all(feature = "workspace-intelligence-host", feature = "agent-runtime"))]
pub(crate) async fn load_global_config() -> OpenBitFunResult<GlobalConfig> {
    let service = GlobalConfigManager::get_service().await?;
    service.get_config(None).await
}

pub(crate) fn derive_parent_permission_runtime_ceiling(
    agent_profile: Option<&AgentProfileConfig>,
    agent_definition_constraints: Option<&PermissionConstraintLayer>,
) -> PermissionRuntimeCeiling {
    let mut rules: Vec<PermissionRule> = agent_profile
        .into_iter()
        .flat_map(|profile| profile.tool_permission_rules.iter())
        .filter(|rule| {
            rule.effect == PermissionEffect::Deny
                || (rule.action == "external_directory" && rule.effect == PermissionEffect::Ask)
        })
        .cloned()
        .collect();
    rules.extend(
        agent_definition_constraints
            .into_iter()
            .flat_map(PermissionConstraintLayer::rules)
            .filter(|rule| rule.effect != PermissionEffect::Allow)
            .cloned(),
    );

    PermissionRuntimeCeiling::try_new(rules)
        .expect("parent permission ceiling extraction must exclude allow rules")
}

pub(crate) async fn load_parent_permission_runtime_ceiling(
    agent_type: Option<&str>,
    workspace_id: Option<&str>,
) -> OpenBitFunResult<PermissionRuntimeCeiling> {
    let service = GlobalConfigManager::get_service().await?;
    let global: GlobalConfig = service.get_config(None).await?;
    let profile = agent_type.and_then(|agent_type| {
        let profile_id = crate::agentic::agents::resolve_mode_config_profile_id(agent_type);
        global.ai.agent_profiles.get(profile_id.as_ref())
    });
    let definition_constraints = agent_type.and_then(|agent_type| {
        crate::agentic::agents::get_agent_registry()
            .get_agent(agent_type, workspace_id)
            .map(|agent| agent.permission_constraints().clone())
    });
    Ok(derive_parent_permission_runtime_ceiling(
        profile,
        definition_constraints.as_ref(),
    ))
}

/// Resolves one turn's effective policy.
///
/// `mode` is the already-resolved turn/session/global selection. It only
/// replaces the preset baseline; every later layer (global rules, project,
/// agent, enforced, and the constraint layers appended below) is evaluated
/// afterwards and can still tighten the result.
pub(crate) fn resolve_effective_permission_policy(
    global: &GlobalConfig,
    mode: Option<PermissionMode>,
    project_rules: &[PermissionRule],
    agent_profile: Option<&AgentProfileConfig>,
    agent_definition_constraints: Option<&PermissionConstraintLayer>,
    parent_runtime_ceiling: Option<&PermissionRuntimeCeiling>,
    enforced: &[PermissionRule],
) -> ResolvedPermissionPolicy {
    let agent_rules = agent_profile
        .map(|profile| profile.tool_permission_rules.as_slice())
        .unwrap_or(&[]);

    let resolved = match parent_runtime_ceiling {
        Some(parent_runtime_ceiling) => {
            resolve_child_permission_policy(ChildPermissionPolicyLayers {
                product_defaults: &[],
                global: &global.tool_permissions.policy,
                mode,
                project: project_rules,
                child_agent: agent_rules,
                parent_runtime_ceiling,
                enforced,
            })
        }
        None => resolve_permission_policy(PermissionPolicyLayers {
            product_defaults: &[],
            global: &global.tool_permissions.policy,
            mode,
            project: project_rules,
            agent: agent_rules,
            enforced,
        }),
    };
    let Some(agent_definition_constraints) =
        agent_definition_constraints.filter(|constraints| !constraints.is_empty())
    else {
        return resolved;
    };
    let (rules, mut constraint_layers) = resolved.into_parts();
    constraint_layers.insert(0, agent_definition_constraints.clone());
    ResolvedPermissionPolicy::new(rules, constraint_layers)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(all(feature = "workspace-intelligence-host", feature = "agent-runtime"))]
    use crate::service::workspace_intelligence::policy::CONTROL_SCHEMA_VERSION;
    #[cfg(all(feature = "workspace-intelligence-host", feature = "agent-runtime"))]
    use openbitfun_services_core::workspace_intelligence_store::WorkspaceIntelligenceControlPatch;
    use openbitfun_runtime_ports::{PermissionEvaluator, PermissionPolicyPreset};

    fn rule(action: &str, resource: &str, effect: PermissionEffect) -> PermissionRule {
        PermissionRule::new(action, resource, effect)
    }

    #[test]
    fn context_mode_key_outranks_the_legacy_auto_approve_flag() {
        let mut global = GlobalConfig::default();
        global.tool_permissions.policy.preset =
            openbitfun_runtime_ports::PermissionPolicyPreset::Ask;
        global.tool_permissions.interaction.auto_approve_ask = true;
        let mut context_vars = std::collections::HashMap::new();

        assert_eq!(
            permission_mode_from_context(&global, &context_vars),
            PermissionMode::AutoApprove
        );

        context_vars.insert(
            PERMISSION_MODE_CONTEXT_KEY.to_string(),
            "full_access".to_string(),
        );
        context_vars.insert(
            AUTO_APPROVE_ASK_CONTEXT_KEY.to_string(),
            "false".to_string(),
        );
        assert_eq!(
            permission_mode_from_context(&global, &context_vars),
            PermissionMode::FullAccess
        );
    }

    #[test]
    fn legacy_auto_approve_flag_never_downgrades_a_full_access_default() {
        let mut global = GlobalConfig::default();
        global.tool_permissions.policy.preset = PermissionPolicyPreset::FullAccess;
        let mut context_vars = std::collections::HashMap::new();
        context_vars.insert(AUTO_APPROVE_ASK_CONTEXT_KEY.to_string(), "true".to_string());

        assert_eq!(
            permission_mode_from_context(&global, &context_vars),
            PermissionMode::FullAccess
        );
    }

    #[test]
    fn session_full_access_mode_is_still_bounded_by_project_rules() {
        let global = GlobalConfig::default();
        let project = vec![rule("edit", "generated/*", PermissionEffect::Deny)];

        let resolved = resolve_effective_permission_policy(
            &global,
            Some(PermissionMode::FullAccess),
            &project,
            None,
            None,
            None,
            &[],
        );
        let evaluator = PermissionEvaluator::case_sensitive();

        assert_eq!(
            evaluator.evaluate_policy_resource("edit", "src/main.rs", &resolved),
            PermissionEffect::Allow
        );
        assert_eq!(
            evaluator.evaluate_policy_resource("edit", "generated/api.rs", &resolved),
            PermissionEffect::Deny
        );
    }

    #[test]
    fn parent_ceiling_combines_profile_and_agent_constraints_without_allows() {
        let profile = AgentProfileConfig {
            tool_permission_rules: vec![
                rule("read", "*", PermissionEffect::Allow),
                rule("bash", "rm *", PermissionEffect::Deny),
                rule("edit", "src/*", PermissionEffect::Ask),
                rule("external_directory", "*", PermissionEffect::Ask),
                rule("external_directory", "C:/blocked", PermissionEffect::Deny),
                rule("external_directory", "C:/trusted", PermissionEffect::Allow),
            ],
            ..AgentProfileConfig::default()
        };

        let definition_constraints = PermissionConstraintLayer::new(vec![
            rule("bash", "git push *", PermissionEffect::Ask),
            rule("bash", "git status", PermissionEffect::Allow),
            rule("edit", "secrets/*", PermissionEffect::Deny),
        ]);
        let ceiling =
            derive_parent_permission_runtime_ceiling(Some(&profile), Some(&definition_constraints));

        assert_eq!(
            ceiling.rules(),
            [
                rule("bash", "rm *", PermissionEffect::Deny),
                rule("external_directory", "*", PermissionEffect::Ask),
                rule("external_directory", "C:/blocked", PermissionEffect::Deny),
                rule("bash", "git push *", PermissionEffect::Ask),
                rule("edit", "secrets/*", PermissionEffect::Deny),
            ]
        );
        assert!(ceiling
            .rules()
            .iter()
            .all(|rule| rule.effect != PermissionEffect::Allow));
    }

    #[test]
    fn top_level_resolution_keeps_existing_global_project_and_agent_order() {
        let mut global = GlobalConfig::default();
        global.tool_permissions.policy.preset = PermissionPolicyPreset::FullAccess;
        global.tool_permissions.policy.rules = vec![rule("bash", "rm *", PermissionEffect::Ask)];
        let project = vec![rule("edit", "generated/*", PermissionEffect::Deny)];
        let profile = AgentProfileConfig {
            tool_permission_rules: vec![rule(
                "edit",
                "generated/review.md",
                PermissionEffect::Allow,
            )],
            ..AgentProfileConfig::default()
        };

        let resolved = resolve_effective_permission_policy(
            &global,
            None,
            &project,
            Some(&profile),
            None,
            None,
            &[],
        );

        assert_eq!(
            PermissionEvaluator::case_sensitive().evaluate_policy_resource(
                "edit",
                "generated/review.md",
                &resolved,
            ),
            PermissionEffect::Allow
        );
        assert_eq!(
            PermissionEvaluator::case_sensitive().evaluate_policy_resource(
                "edit",
                "generated/api.rs",
                &resolved,
            ),
            PermissionEffect::Deny
        );
    }

    #[test]
    fn child_profile_allow_cannot_loosen_parent_deny_or_external_directory_ask() {
        let mut global = GlobalConfig::default();
        global.tool_permissions.policy.preset = PermissionPolicyPreset::FullAccess;
        let child_profile = AgentProfileConfig {
            tool_permission_rules: vec![
                rule("bash", "rm *", PermissionEffect::Allow),
                rule("external_directory", "*", PermissionEffect::Allow),
            ],
            ..AgentProfileConfig::default()
        };
        let ceiling = PermissionRuntimeCeiling::try_new(vec![
            rule("bash", "rm *", PermissionEffect::Deny),
            rule("external_directory", "*", PermissionEffect::Ask),
        ])
        .expect("test ceiling should be valid");

        let resolved = resolve_effective_permission_policy(
            &global,
            None,
            &[],
            Some(&child_profile),
            None,
            Some(&ceiling),
            &[],
        );
        let evaluator = PermissionEvaluator::case_sensitive();

        assert_eq!(
            evaluator.evaluate_policy_resource("bash", "rm -rf target", &resolved),
            PermissionEffect::Deny
        );
        assert_eq!(
            evaluator.evaluate_policy_resource("external_directory", "C:/outside", &resolved),
            PermissionEffect::Ask
        );
    }

    #[test]
    fn the_layered_approval_resolution_keeps_its_four_layers() {
        let mut global = GlobalConfig::default();
        let mut context_vars = std::collections::HashMap::new();
        let strategy_key =
            openbitfun_agent_runtime::permission::PERMISSION_APPROVAL_STRATEGY_CONTEXT_KEY;

        // Layer one: the strategy the submission itself carried.
        context_vars.insert(strategy_key.to_string(), "immediate_allow".to_string());
        global.tool_permissions.interaction.auto_approve_ask = true;
        global.tool_permissions.approval.strategy = PermissionApprovalStrategy::Interactive;
        assert_eq!(
            resolve_approval_strategy(&global, &context_vars),
            PermissionApprovalStrategy::ImmediateAllow
        );

        // Layer two: an AutoApprove permission mode resolves to model approval.
        context_vars.clear();
        global.tool_permissions.interaction.auto_approve_ask = false;
        context_vars.insert(
            PERMISSION_MODE_CONTEXT_KEY.to_string(),
            PermissionMode::AutoApprove.as_str().to_string(),
        );
        assert_eq!(
            resolve_approval_strategy(&global, &context_vars),
            PermissionApprovalStrategy::Model
        );

        // Layer three: the legacy persisted flag still resolves to model approval.
        context_vars.clear();
        global.tool_permissions.interaction.auto_approve_ask = true;
        assert_eq!(
            resolve_approval_strategy(&global, &context_vars),
            PermissionApprovalStrategy::Model
        );

        // Layer four: the stored configuration decides when nothing else does.
        global.tool_permissions.interaction.auto_approve_ask = false;
        global.tool_permissions.approval.strategy = PermissionApprovalStrategy::ImmediateAllow;
        assert_eq!(
            resolve_approval_strategy(&global, &context_vars),
            PermissionApprovalStrategy::ImmediateAllow
        );
    }

    /// The commit-point gate is a tier fact, so it is decided from the tier alone.
    /// `Off` never re-reads, the two tiers that carry the switch both do, and the
    /// memory domain's scoped-read decision is not consulted.
    #[cfg(all(feature = "workspace-intelligence-host", feature = "agent-runtime"))]
    #[test]
    fn only_a_workspace_that_carries_the_switch_permits_a_commit_point_reread() {
        assert!(!tier_permits_commit_point_reread(WorkspaceIntelligenceTier::Off));
        assert!(tier_permits_commit_point_reread(WorkspaceIntelligenceTier::Baseline));
        assert!(tier_permits_commit_point_reread(WorkspaceIntelligenceTier::Intelligent));
    }

    /// One isolated user-data root, the storage anchor this host minted there, and
    /// the host key that anchor composes.
    #[cfg(all(feature = "workspace-intelligence-host", feature = "agent-runtime"))]
    struct GateFixture {
        _temp: tempfile::TempDir,
        paths: crate::infrastructure::PathManager,
        host: HostExecutionDomainKey,
    }

    /// Builds the fixture and mints its anchor, which is what every real enable
    /// starts from.
    #[cfg(all(feature = "workspace-intelligence-host", feature = "agent-runtime"))]
    async fn gate_fixture() -> GateFixture {
        use crate::service::workspace_intelligence::host::WorkspaceIntelligenceHost;
        use openbitfun_services_core::workspace_intelligence_host_anchor::{
            HostAnchorEnsure, HostAnchorStore,
        };

        let temp = tempfile::tempdir().expect("temporary root");
        let paths = crate::infrastructure::PathManager::with_user_root_for_tests(
            temp.path().join("user"),
        );
        let store = HostAnchorStore::new(WorkspaceIntelligenceHost::anchor_root_for_tests(&paths));
        let anchor = match store.ensure().await.expect("the fixture anchor must mint") {
            HostAnchorEnsure::Created(anchor) | HostAnchorEnsure::Existing(anchor) => anchor,
        };
        let host = HostExecutionDomainKey::new(anchor.host_id(), LOCAL_EXECUTION_DOMAIN)
            .expect("a minted anchor id is never blank");
        GateFixture {
            _temp: temp,
            paths,
            host,
        }
    }

    #[cfg(all(feature = "workspace-intelligence-host", feature = "agent-runtime"))]
    impl GateFixture {
        /// The scope this host owns for one workspace, encoded exactly as the
        /// scoped read and the commit-point gate encode it.
        fn scope(&self, workspace_id: &str) -> WorkspaceControlScope {
            WorkspaceControlScope::new(&self.host, workspace_id)
                .expect("a fixture workspace id is never blank")
        }

        /// Writes one control record as the confirmed first enable would: at the
        /// accepted schema version, through the same store the host uses.
        async fn write(&self, workspace_id: &str, patch: WorkspaceIntelligenceControlPatch) {
            use openbitfun_services_core::workspace_intelligence_store::{
                ControlGenerationExpectation, WorkspaceIntelligenceStore,
            };

            let store = WorkspaceIntelligenceStore::new(
                self.paths.workspace_intelligence_control_dir(),
                vec![CONTROL_SCHEMA_VERSION],
            );
            store
                .update(
                    &self.scope(workspace_id).as_str(),
                    ControlGenerationExpectation::Absent,
                    patch,
                )
                .await
                .expect("the fixture must be able to write one control record");
        }
    }

    /// The `policy` value one confirmed first enable stores: this host's observed
    /// execution binding, in the shape the host-binding encoder produces.
    #[cfg(all(feature = "workspace-intelligence-host", feature = "agent-runtime"))]
    fn bound_policy(fixture: &GateFixture, workspace_id: &str) -> serde_json::Value {
        use crate::service::workspace_intelligence::host_binding::EXECUTION_BINDING_SCHEMA_VERSION;

        serde_json::json!({
            "execution_binding": {
                "schema_version": EXECUTION_BINDING_SCHEMA_VERSION,
                "host_id": fixture.host.host_id(),
                "execution_domain": LOCAL_EXECUTION_DOMAIN,
                "workspace_id": workspace_id,
                "workspace_root": "/fixtures/repo",
                "workspace_kind": "local",
                "is_worktree_child": false,
                "worktree_parent_id": null,
                "worktree_is_main": null,
                "main_repo_path": null,
            },
        })
    }

    /// The observation behind that gate answers from this host's control record and
    /// fails closed on the two facts a workspace can legitimately lack. It also never
    /// writes the record it looks for.
    #[cfg(all(feature = "workspace-intelligence-host", feature = "agent-runtime"))]
    #[tokio::test]
    async fn a_workspace_without_an_anchor_or_a_control_record_permits_no_reread() {
        use crate::service::workspace_intelligence::host::WorkspaceIntelligenceHost;
        use openbitfun_services_core::workspace_intelligence_host_anchor::{
            HostAnchorEnsure, HostAnchorStore,
        };

        let root = tempfile::tempdir().expect("temporary root");
        let user_root = root.path().join("user");
        let paths = crate::infrastructure::PathManager::with_user_root_for_tests(user_root);
        const WORKSPACE: &str = "workspace-commit-point-gate";

        // Without a storage anchor this host owns no namespace, so no record exists.
        assert!(!observe_commit_point_reread_permission(&paths, WORKSPACE).await);
        assert!(!paths.workspace_intelligence_dir().exists());

        let store = HostAnchorStore::new(WorkspaceIntelligenceHost::anchor_root_for_tests(&paths));
        assert!(matches!(
            store.ensure().await.expect("the fixture anchor must mint"),
            HostAnchorEnsure::Created(_) | HostAnchorEnsure::Existing(_)
        ));

        // An anchor without a control record is an OFF workspace.
        assert!(!observe_commit_point_reread_permission(&paths, WORKSPACE).await);
        assert!(
            !paths.workspace_intelligence_control_dir().exists(),
            "observing the tier must not create a control record or its root"
        );
    }

    /// The enabled path this gate exists for: a workspace this host enabled, whose
    /// policy carries the execution binding that enable stored, permits the re-read.
    ///
    /// This is the case no other test covers. Every tool-pipeline case sets the
    /// round-start answer directly, so an implementation that always answered `false`
    /// would still satisfy them; this one reads the persisted record through the real
    /// scope chain and requires the permission.
    #[cfg(all(feature = "workspace-intelligence-host", feature = "agent-runtime"))]
    #[tokio::test]
    async fn an_enabled_workspace_with_a_current_binding_permits_a_reread() {
        use openbitfun_services_core::workspace_intelligence_store::ControlFieldUpdate;

        const WORKSPACE: &str = "workspace-commit-point-enabled";
        let fixture = gate_fixture().await;
        let policy = bound_policy(&fixture, WORKSPACE);
        fixture
            .write(
                WORKSPACE,
                WorkspaceIntelligenceControlPatch {
                    enabled: ControlFieldUpdate::Set(true),
                    policy: ControlFieldUpdate::Set(policy),
                    ..Default::default()
                },
            )
            .await;

        assert!(
            observe_commit_point_reread_permission(&fixture.paths, WORKSPACE).await,
            "an enabled record must permit the commit-point re-read"
        );
    }

    /// The switch is the whole answer: a record this host wrote as enabled permits the
    /// re-read whether or not it carries a verified binding.
    ///
    /// An `enabled == true` record whose policy has no binding is the legacy shape, and
    /// it derives `Baseline` like any other enabled scope. The gate therefore reads the
    /// tier only and never the binding state: an unverified scope is blocked by the
    /// host owner from governed actions, while re-reading a stored approval strategy is
    /// not one of those actions, so tightening this gate on the binding would disable a
    /// permission decision for a reason that belongs to another owner. The current
    /// answer is `true`, and this test pins it.
    #[cfg(all(feature = "workspace-intelligence-host", feature = "agent-runtime"))]
    #[tokio::test]
    async fn an_enabled_legacy_workspace_without_a_binding_permits_a_reread() {
        use openbitfun_services_core::workspace_intelligence_store::ControlFieldUpdate;

        const WORKSPACE: &str = "workspace-commit-point-legacy";
        let fixture = gate_fixture().await;
        fixture
            .write(
                WORKSPACE,
                WorkspaceIntelligenceControlPatch {
                    enabled: ControlFieldUpdate::Set(true),
                    ..Default::default()
                },
            )
            .await;

        assert!(
            observe_commit_point_reread_permission(&fixture.paths, WORKSPACE).await,
            "the gate is derived from the tier, not from the stored binding"
        );
    }

    /// A closed switch is an `Off` workspace even when it carries a binding, so the
    /// commit point keeps its round-start snapshot.
    #[cfg(all(feature = "workspace-intelligence-host", feature = "agent-runtime"))]
    #[tokio::test]
    async fn a_disabled_workspace_permits_no_reread() {
        use openbitfun_services_core::workspace_intelligence_store::ControlFieldUpdate;

        const WORKSPACE: &str = "workspace-commit-point-disabled";
        let fixture = gate_fixture().await;
        let policy = bound_policy(&fixture, WORKSPACE);
        fixture
            .write(
                WORKSPACE,
                WorkspaceIntelligenceControlPatch {
                    enabled: ControlFieldUpdate::Set(false),
                    policy: ControlFieldUpdate::Set(policy),
                    ..Default::default()
                },
            )
            .await;

        assert!(
            !observe_commit_point_reread_permission(&fixture.paths, WORKSPACE).await,
            "a disabled record must keep the round-start decision"
        );
    }

    /// The second tier that carries the switch also permits the re-read. The reference
    /// is unresolvable here, which is the ordinary state of a gate that must not reach
    /// a model provider: a degraded `Intelligent` scope is still `Intelligent`.
    #[cfg(all(feature = "workspace-intelligence-host", feature = "agent-runtime"))]
    #[tokio::test]
    async fn an_intelligent_workspace_permits_a_reread() {
        use openbitfun_services_core::workspace_intelligence_store::ControlFieldUpdate;

        const WORKSPACE: &str = "workspace-commit-point-intelligent";
        let fixture = gate_fixture().await;
        fixture
            .write(
                WORKSPACE,
                WorkspaceIntelligenceControlPatch {
                    enabled: ControlFieldUpdate::Set(true),
                    model_ref: ControlFieldUpdate::Set("workspace-model-a".to_owned()),
                    ..Default::default()
                },
            )
            .await;

        assert!(
            observe_commit_point_reread_permission(&fixture.paths, WORKSPACE).await,
            "an intelligent record must permit the commit-point re-read"
        );
    }

    /// A damaged anchor is a different fact from a missing one, and neither answers a
    /// tier: the gate fails closed and the read reports `Unreadable` rather than
    /// folding a corrupt document into a host that never minted an anchor.
    #[cfg(all(feature = "workspace-intelligence-host", feature = "agent-runtime"))]
    #[tokio::test]
    async fn an_unreadable_anchor_permits_no_reread() {
        use openbitfun_services_core::workspace_intelligence_host_anchor::HOST_ANCHOR_FILE_NAME;

        const WORKSPACE: &str = "workspace-commit-point-unreadable-anchor";
        let fixture = gate_fixture().await;
        let anchor_path = fixture
            .paths
            .workspace_intelligence_dir()
            .join(HOST_ANCHOR_FILE_NAME);
        std::fs::write(&anchor_path, b"not a host anchor").expect("the fixture anchor is writable");

        assert_eq!(
            read_persisted_host_id_state(&fixture.paths).await,
            PersistedHostId::Unreadable,
            "a corrupt anchor document is unreadable, not absent"
        );
        assert!(
            !observe_commit_point_reread_permission(&fixture.paths, WORKSPACE).await,
            "an unreadable anchor must keep the round-start decision"
        );
    }

    #[cfg(all(feature = "workspace-intelligence-host", feature = "agent-runtime"))]
    #[test]
    fn the_commit_point_keeps_the_snapshot_unless_the_tier_permits_a_reread() {
        let mut fresh = GlobalConfig::default();
        fresh.tool_permissions.approval.strategy = PermissionApprovalStrategy::Model;
        let context_vars = std::collections::HashMap::new();
        let snapshot = PermissionApprovalStrategy::Interactive;

        // The round start's tier gate does not permit a re-read for this workspace.
        assert_eq!(
            commit_point_approval_strategy(false, false, Some(&fresh), &context_vars, snapshot),
            snapshot
        );
        // An unreadable configuration keeps the snapshot instead of failing the request.
        assert_eq!(
            commit_point_approval_strategy(true, false, None, &context_vars, snapshot),
            snapshot
        );
        // An invocation-scoped strategy (`--auto`) is never re-read.
        assert_eq!(
            commit_point_approval_strategy(true, true, Some(&fresh), &context_vars, snapshot),
            snapshot
        );
        // A permitted re-read: the fresh layered resolution decides.
        assert_eq!(
            commit_point_approval_strategy(true, false, Some(&fresh), &context_vars, snapshot),
            PermissionApprovalStrategy::Model
        );
        // A permitted re-read still honors the submission layer.
        let mut overridden = std::collections::HashMap::new();
        let strategy_key =
            openbitfun_agent_runtime::permission::PERMISSION_APPROVAL_STRATEGY_CONTEXT_KEY;
        overridden.insert(strategy_key.to_string(), "interactive".to_string());
        assert_eq!(
            commit_point_approval_strategy(
                true,
                false,
                Some(&fresh),
                &overridden,
                PermissionApprovalStrategy::Model
            ),
            PermissionApprovalStrategy::Interactive
        );
    }
}
