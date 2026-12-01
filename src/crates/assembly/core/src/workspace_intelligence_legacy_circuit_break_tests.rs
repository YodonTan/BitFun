//! LP8a acceptance: the D26 legacy memory circuit break, at the seams the production
//! path exposes.
//!
//! # What this file is
//!
//! D26 requires two independent circuit breaks for a scope whose effective memory route
//! switched to the new memory path: the legacy run chain must not execute, and the legacy
//! rule face must not receive legacy memory text. This file is the coherent acceptance
//! module for the LP8a slice. It publishes the persisted control records through the real
//! test fixture writer, resolves the route through the production resolver
//! (`resolve_scope_route`), and asserts what the production prompt builder then injects.
//!
//! It deliberately does not re-derive what the earlier packages already prove. The pure
//! route predicates and IO states are P1's inline tests
//! (`service::workspace_intelligence::scoped_read*`), the prompt branches and the
//! cache-identity fence are P2's (`agentic::agents::prompt_builder::prompt_builder_impl`,
//! `agentic::execution::execution_engine`), and the startup gate, root retention,
//! candidate partition and commit/dispatch fences are P3's
//! (`agentic::memories::{startup, service, runner}`). Those helpers are private to their
//! owners, so this file cites them instead of re-implementing them.
//!
//! # Acceptance map
//!
//! - **AC-16** (routed scope runs no legacy chain): the injection half is
//!   `workspace_intelligence_routed_scope_injects_no_legacy_memory_and_off_scope_still_does`.
//!   The legacy run-chain zero is proven by P3's inline tests
//!   `memory_startup_workspace_intelligence_scope_gate_blocks_a_routed_workspace_and_keeps_off`,
//!   `memory_phase1_workspace_intelligence_collection_skips_blocked_roots_and_keeps_off_roots`
//!   and `memory_phase2_workspace_intelligence_partition_excludes_blocked_and_keeps_unmapped`,
//!   not by this file, which does not re-run those passes. The byte-identity half is covered
//!   here for the control records (tests 1, 3, 6, 7); no writer in this slice touches a
//!   legacy database, a legacy migration assignment or a digest.
//! - **AC-17** (no fallback): `workspace_intelligence_routed_scope_never_falls_back_without_a_model_ref_or_with_an_unresolvable_ref`.
//!   The empty-partition row of the same matrix is P2's
//!   `a_permitted_scoped_read_never_falls_back_to_the_global_summary`; no learning pass
//!   exists in LP8a, so no learning-failure row can be exercised.
//! - **AC-18** (stale in-flight result): `workspace_intelligence_a_scope_that_switches_before_commit_makes_the_legacy_result_stale`.
//!   The commit and dispatch wiring is P3's
//!   `memory_phase1_workspace_intelligence_legacy_commit_fence_rejects_route_and_generation_changes`
//!   and `memory_phase2_workspace_intelligence_dispatch_fence_refuses_a_scope_that_switched`;
//!   the pure witness predicate is P1's
//!   `workspace_intelligence_legacy_observation_fence_rejects_an_off_on_off_sequence`.
//!   The acceptance case below also covers the OFF -> ON -> OFF ABA sequence and a
//!   fresh no-record scope that switched on and back off, which a route-only predicate
//!   cannot distinguish.
//! - **AC-19** (mixed ON/OFF job): partial. The candidate-stage exclusion and the
//!   all-excluded stale rejection are proven by P3's inline test
//!   `memory_phase2_workspace_intelligence_partition_excludes_blocked_and_keeps_unmapped`,
//!   which also asserts the all-excluded split; that pass now records a bounded
//!   `legacy_circuit_break_stale` job failure instead of consolidating. The mixed-scope
//!   safe-commit primitive and its cohort-version semantics do not exist in this tree, so this
//!   file claims neither and the full AC is not claimed here.
//! - **AC-20** (known record unreadable): `workspace_intelligence_a_damaged_control_record_is_unavailable_and_injects_no_legacy_memory`.
//!   The unknown-schema-version half stays with P1's
//!   `workspace_intelligence_unsupported_schema_version_is_unavailable`.
//! - **AC-21** (legacy returns only on an explicit switch off):
//!   `workspace_intelligence_routed_scope_injects_no_legacy_memory_and_off_scope_still_does`.
//!   The OFF sibling is a real disabled record, so the legacy section returns for an
//!   explicitly off scope and never as a fallback from a routed one. The explicit
//!   cut-back entry is out of this slice.
//! - **AC-22** (closed rule-source whitelist): invariant only, in
//!   `workspace_intelligence_legacy_memory_and_tool_text_never_enter_the_rules_section_or_system_prefix`.
//!   No rule generator exists in LP8a, so this file neither generates rules nor asserts
//!   rule output; provenance and laundering cases belong to LP2.
//! - **AC-23** (old rule segments and reminder caches inject nothing after a switch): P1's
//!   `workspace_intelligence_scope_route_cache_fence_separates_generations_and_states`, P2's
//!   `workspace_intelligence_user_context_identity_fence_tracks_route_and_generation`,
//!   `a_workspace_intelligence_unavailable_route_never_injects_the_legacy_summary` and
//!   `a_workspace_intelligence_not_routed_route_keeps_the_legacy_section`. This file only
//!   restates the route invariant while asserting the generation advance in test 4.
//! - **AC-24** (hand-written rules and unknown managed content): partial, in
//!   `workspace_intelligence_handwritten_rules_and_control_records_stay_byte_identical`.
//!   The managed-fragment marking half needs the managed-segment primitive, which does not
//!   exist in LP8a; this file makes no claim about identifying legacy traces.
//! - **AC-25** (knowledge data context isolated from instructions): invariant only, in
//!   `workspace_intelligence_legacy_memory_and_tool_text_never_enter_the_rules_section_or_system_prefix`.
//!   No knowledge producer exists in LP8a, so the data-context half is LP6 and out of this
//!   slice.
//! - **AC-26** (OFF and other workspaces unaffected): partial. Covered by this file's OFF
//!   sibling in test 1, by
//!   `workspace_intelligence_a_routed_sibling_never_changes_an_off_sibling_route_or_bytes`,
//!   and by the existing OFF differential suite
//!   `workspace_intelligence_off_baseline_tests`. A full OFF differential rerun and the
//!   explicit cut-back entry are out of this slice.
//!
//! # Fixtures
//!
//! Every fixture lives under one `tempfile::tempdir()` root: the user-data root the
//! resolver and the fixture writer share, the workspace directories, and the legacy memory
//! root. Nothing here reads the developer's real user data or memory root, the
//! process-global path manager, the global config service, a model provider or the network,
//! and nothing sleeps.
//!
//! # Remote scenarios
//!
//! These are single-process local-filesystem fixtures. They say nothing about a remote
//! workspace, Remote Control, Peer Device Mode or Detached Dispatch, where the memory route
//! is resolved by the host that owns the workspace rather than by this one.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use openbitfun_services_core::workspace_intelligence_host_anchor::HOST_ANCHOR_FILE_NAME;

use crate::agentic::agents::{PromptBuilder, PromptBuilderContext, UserContextPolicy};
use crate::infrastructure::PathManager;
use crate::service::workspace_intelligence::host_fixture::{
    disable_workspace, enable_workspace, seed_local_workspace, test_path_manager,
};
use crate::service::workspace_intelligence::mode::WorkspaceIntelligenceTier;
use crate::service::workspace_intelligence::scoped_read::{
    legacy_observation_is_stale, ScopeRoute,
};
use crate::service::workspace_intelligence::scoped_read_io::{
    observe_legacy_scope, resolve_scope_route,
};

/// Summary sentinel that only the legacy memory root carries.
const LEGACY_SUMMARY_SENTINEL: &str = "LEGACY_SUMMARY_SENTINEL";
/// Registry sentinel that only the legacy memory root carries.
const LEGACY_REGISTRY_SENTINEL: &str = "LEGACY_REGISTRY_SENTINEL";
/// Legacy memory sentinel the rule-face fixture writes into the legacy summary.
const LEGACY_MEMORY_SENTINEL: &str = "LEGACY_MEMORY_SENTINEL";
/// Tool-result sentinel the rule-face fixture writes into the legacy registry.
const TOOL_RESULT_SENTINEL: &str = "TOOL_RESULT_SENTINEL";
/// Sentinel of the hand-written rules the routed fixture owns.
const HANDWRITTEN_RULES_SENTINEL: &str = "HANDWRITTEN_RULES_SENTINEL";
/// Sentinel of the hand-written rules the OFF sibling owns.
const OFF_HANDWRITTEN_RULES_SENTINEL: &str = "OFF_HANDWRITTEN_RULES_SENTINEL";
/// A structural marker of the legacy read-path reminder: no routed scope may carry it.
const LEGACY_READ_PATH_MARKER: &str = "MEMORY_SUMMARY BEGINS";
/// A structural marker of the legacy read-path reminder's `MEMORY.md` guidance.
const LEGACY_REGISTRY_MARKER: &str = "MEMORY.md is the searchable registry";

/// The hand-written workspace rules of the routed fixture.
const HANDWRITTEN_RULES: &str = concat!(
    "# Workspace rules\n",
    "HANDWRITTEN_RULES_SENTINEL: keep the hand-written rules unchanged.\n"
);

/// The hand-written workspace rules of the OFF sibling.
const OFF_HANDWRITTEN_RULES: &str = concat!(
    "# Sibling rules\n",
    "OFF_HANDWRITTEN_RULES_SENTINEL: the sibling keeps its own rules.\n"
);

/// One isolated host root: the user-data root the resolver and the fixture writer share,
/// plus the workspace directories and the legacy memory root underneath it.
struct CircuitFixture {
    temp: tempfile::TempDir,
    paths: Arc<PathManager>,
}

impl CircuitFixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().expect("temporary root");
        let paths = test_path_manager(&temp.path().join("user"));
        Self { temp, paths }
    }

    /// The path manager the production resolver and the fixture writer share.
    fn paths(&self) -> &PathManager {
        self.paths.as_ref()
    }

    fn workspace_root(&self, workspace_id: &str) -> PathBuf {
        self.temp.path().join("workspaces").join(workspace_id)
    }

    fn memory_root(&self) -> PathBuf {
        self.temp.path().join("legacy-memory")
    }

    async fn seed(&self, workspace_id: &str) {
        seed_local_workspace(self.paths(), workspace_id, &self.workspace_root(workspace_id))
            .await
            .expect("the fixture seeds one local workspace");
    }

    async fn enable(&self, workspace_id: &str) -> u64 {
        enable_workspace(self.paths(), workspace_id)
            .await
            .expect("the fixture enables the scope")
            .generation()
    }

    async fn disable(&self, workspace_id: &str, model_ref: Option<&str>) -> u64 {
        disable_workspace(self.paths(), workspace_id, model_ref)
            .await
            .expect("the fixture disables the scope")
            .generation()
    }

    /// Resolves one scope route through the production resolver.
    async fn route(&self, workspace_id: &str) -> ScopeRoute {
        resolve_scope_route(self.paths(), workspace_id).await
    }

    /// Observes the runtime witness one legacy job would carry from this state.
    async fn observation(
        &self,
        workspace_id: &str,
    ) -> crate::service::workspace_intelligence::scoped_read::LegacyScopeObservation {
        observe_legacy_scope(self.paths(), workspace_id).await
    }
}

/// Writes the legacy memory root a not-routed scope still reads.
///
/// Both files carry a sentinel of their own: the summary is what a legacy prompt injects,
/// and the registry is what the legacy read-path reminder points at.
fn write_legacy_memory_root(memory_root: &Path, summary: &str, registry: &str) {
    std::fs::create_dir_all(memory_root).expect("the fixture memory root is creatable");
    std::fs::write(memory_root.join("memory_summary.md"), summary)
        .expect("the fixture memory summary is writable");
    std::fs::write(memory_root.join("MEMORY.md"), registry)
        .expect("the fixture memory registry is writable");
}

/// Every control-record document of this host root, sorted by path.
///
/// Only `*.json` documents are records; the store's cross-process lock file is named
/// `.json.lock`, so it is not part of a record's bytes.
fn control_records(paths: &PathManager) -> Vec<(PathBuf, Vec<u8>)> {
    let Ok(entries) = std::fs::read_dir(paths.workspace_intelligence_control_dir()) else {
        return Vec::new();
    };
    let mut records = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.extension().and_then(|extension| extension.to_str()) == Some("json"))
        .map(|path| {
            let bytes = std::fs::read(&path).expect("the fixture control record is readable");
            (path, bytes)
        })
        .collect::<Vec<_>>();
    records.sort_by(|left, right| left.0.cmp(&right.0));
    records
}

/// The one control record of a fixture root that enabled exactly one scope.
fn only_control_record(paths: &PathManager) -> PathBuf {
    let mut records = control_records(paths);
    assert_eq!(
        records.len(),
        1,
        "the fixture enables exactly one scope, found {records:?}"
    );
    records.pop().expect("the fixture enables exactly one scope").0
}

/// How many instruction documents the rules section rendered.
fn rendered_rule_documents(reminder: &str) -> usize {
    reminder.matches("<document name=").count()
}

/// One prompt context wired to the fixture host, the fixture legacy memory root and the
/// route the production resolver answered.
fn prompt_context(
    workspace_root: &Path,
    workspace_id: &str,
    route: ScopeRoute,
    memory_root: &Path,
    paths: &Arc<PathManager>,
) -> PromptBuilderContext {
    let mut context = PromptBuilderContext::new(
        workspace_root.display().to_string(),
        Some("session-wi-legacy-circuit-break".to_string()),
        None,
    )
    .with_memory_root_for_tests(memory_root.to_path_buf())
    .with_memory_enabled_for_tests(true)
    .with_scoped_read_paths_for_tests(Arc::clone(paths));
    context.workspace_id = Some(workspace_id.to_string());
    context.memory_route = route;
    context
}

/// The policy of a turn that asks for workspace context and the memory summary.
fn memory_policy() -> UserContextPolicy {
    UserContextPolicy::empty()
        .with_workspace_context()
        .with_memory_summary()
}

/// The policy of a turn that asks for the workspace rules and the memory summary.
fn rules_and_memory_policy() -> UserContextPolicy {
    UserContextPolicy::empty()
        .with_workspace_instructions()
        .with_memory_summary()
}

/// The tier of a routed scope, with a clear failure when the scope is not routed.
fn routed_tier(route: ScopeRoute) -> WorkspaceIntelligenceTier {
    match route {
        ScopeRoute::Routed { tier, .. } => tier,
        other => panic!("the fixture scope must be routed, observed {other:?}"),
    }
}

/// AC-16/AC-21: a routed scope injects no legacy memory, and an OFF scope still does.
///
/// Both scopes live in one host root and are resolved by the production resolver: the
/// routed one is enabled, the OFF one is a record the user explicitly disabled. The
/// routed prompt must carry no legacy memory section, no legacy summary and none of the
/// legacy read-path text, while the OFF prompt must carry all three, which is what makes
/// the routed negative meaningful instead of vacuous. Both control records must be
/// byte-identical afterwards.
#[tokio::test]
async fn workspace_intelligence_routed_scope_injects_no_legacy_memory_and_off_scope_still_does() {
    const ROUTED_WORKSPACE_ID: &str = "workspace-wi-d26-routed";
    const OFF_WORKSPACE_ID: &str = "workspace-wi-d26-off";

    let fixture = CircuitFixture::new();
    fixture.seed(ROUTED_WORKSPACE_ID).await;
    fixture.seed(OFF_WORKSPACE_ID).await;
    fixture.enable(ROUTED_WORKSPACE_ID).await;
    fixture.disable(OFF_WORKSPACE_ID, None).await;

    let memory_root = fixture.memory_root();
    write_legacy_memory_root(
        &memory_root,
        LEGACY_SUMMARY_SENTINEL,
        LEGACY_REGISTRY_SENTINEL,
    );
    let records_before = control_records(fixture.paths());

    let routed_route = fixture.route(ROUTED_WORKSPACE_ID).await;
    assert!(
        routed_route.permits_scoped_read(),
        "the enabled scope must be routed to the new path, observed {routed_route:?}"
    );
    let routed_reminder = PromptBuilder::new(prompt_context(
        &fixture.workspace_root(ROUTED_WORKSPACE_ID),
        ROUTED_WORKSPACE_ID,
        routed_route,
        &memory_root,
        &fixture.paths,
    ))
    .build_user_context_reminder(&memory_policy())
    .await
    .expect("the workspace context section still produces a reminder");

    assert!(
        !routed_reminder.contains("## Memory"),
        "a routed scope injects no legacy memory section: {routed_reminder}"
    );
    assert!(
        !routed_reminder.contains(LEGACY_SUMMARY_SENTINEL),
        "a routed scope never injects the legacy summary: {routed_reminder}"
    );
    assert!(
        !routed_reminder.contains(LEGACY_REGISTRY_SENTINEL),
        "a routed scope injects no legacy registry text: {routed_reminder}"
    );
    assert!(
        !routed_reminder.contains(LEGACY_READ_PATH_MARKER),
        "a routed scope injects none of the legacy read-path text: {routed_reminder}"
    );
    assert!(
        !routed_reminder.contains(LEGACY_REGISTRY_MARKER),
        "a routed scope injects none of the legacy MEMORY.md guidance: {routed_reminder}"
    );
    assert!(
        !routed_reminder.contains(&memory_root.display().to_string()),
        "a routed scope never names the legacy memory root: {routed_reminder}"
    );
    assert!(
        !routed_reminder.contains("Scoped workspace records"),
        "the routed fixture has no cognition partition, so no scoped section appears: {routed_reminder}"
    );

    let off_route = fixture.route(OFF_WORKSPACE_ID).await;
    assert_eq!(
        off_route,
        ScopeRoute::NotRouted,
        "an explicitly disabled scope keeps the legacy chain"
    );
    let off_reminder = PromptBuilder::new(prompt_context(
        &fixture.workspace_root(OFF_WORKSPACE_ID),
        OFF_WORKSPACE_ID,
        off_route,
        &memory_root,
        &fixture.paths,
    ))
    .build_user_context_reminder(&memory_policy())
    .await
    .expect("the legacy memory section must produce a reminder");

    assert!(
        off_reminder.contains("## Memory"),
        "an off scope keeps the legacy memory section: {off_reminder}"
    );
    assert!(
        off_reminder.contains(LEGACY_SUMMARY_SENTINEL),
        "an off scope still injects the legacy summary: {off_reminder}"
    );
    assert!(
        off_reminder.contains(LEGACY_READ_PATH_MARKER)
            && off_reminder.contains(LEGACY_REGISTRY_MARKER),
        "an off scope still injects the legacy read-path text: {off_reminder}"
    );
    assert!(
        off_reminder.contains(&memory_root.display().to_string()),
        "an off scope still names the legacy memory root: {off_reminder}"
    );

    assert_eq!(
        control_records(fixture.paths()),
        records_before,
        "building either prompt must leave every control record byte-identical"
    );
}

/// AC-17: neither a missing model reference nor an unresolvable one falls back to legacy.
///
/// An enabled record without a workspace model reference derives the baseline tier; a
/// record that was disabled with a reference and enabled again keeps the reference, and
/// this slice never resolves a reference (the route observer passes
/// `WorkspaceModelResolution::Unresolvable`), so that scope is exactly the unresolvable
/// case. Both stay routed and neither prompt may inject the legacy summary: the answer of
/// a degraded tier is a diagnosis, not the old chain.
#[tokio::test]
async fn workspace_intelligence_routed_scope_never_falls_back_without_a_model_ref_or_with_an_unresolvable_ref(
) {
    const BASELINE_WORKSPACE_ID: &str = "workspace-wi-d26-baseline";
    const UNRESOLVABLE_WORKSPACE_ID: &str = "workspace-wi-d26-unresolvable";
    const UNRESOLVABLE_MODEL_REF: &str = "provider-without-a-live-catalog/workspace-model";

    let fixture = CircuitFixture::new();
    fixture.seed(BASELINE_WORKSPACE_ID).await;
    fixture.seed(UNRESOLVABLE_WORKSPACE_ID).await;

    fixture.enable(BASELINE_WORKSPACE_ID).await;
    let baseline_route = fixture.route(BASELINE_WORKSPACE_ID).await;

    fixture
        .disable(UNRESOLVABLE_WORKSPACE_ID, Some(UNRESOLVABLE_MODEL_REF))
        .await;
    fixture.enable(UNRESOLVABLE_WORKSPACE_ID).await;
    let unresolvable_route = fixture.route(UNRESOLVABLE_WORKSPACE_ID).await;

    assert_eq!(
        routed_tier(baseline_route),
        WorkspaceIntelligenceTier::Baseline,
        "an enabled scope without a workspace model reference routes at the baseline tier"
    );
    assert_eq!(
        routed_tier(unresolvable_route),
        WorkspaceIntelligenceTier::Intelligent,
        "a stored reference keeps the intelligent tier even when it cannot be resolved"
    );
    for route in [baseline_route, unresolvable_route] {
        assert!(
            !route.permits_legacy_memory(),
            "no degraded tier may hand the scope back to the legacy chain, observed {route:?}"
        );
        assert_eq!(
            route.diagnostic_code(),
            "routed",
            "a degraded tier is diagnosed as the routed state, never as a legacy fallback"
        );
    }

    let memory_root = fixture.memory_root();
    write_legacy_memory_root(
        &memory_root,
        LEGACY_SUMMARY_SENTINEL,
        LEGACY_REGISTRY_SENTINEL,
    );
    for (workspace_id, route) in [
        (BASELINE_WORKSPACE_ID, baseline_route),
        (UNRESOLVABLE_WORKSPACE_ID, unresolvable_route),
    ] {
        let reminder = PromptBuilder::new(prompt_context(
            &fixture.workspace_root(workspace_id),
            workspace_id,
            route,
            &memory_root,
            &fixture.paths,
        ))
        .build_user_context_reminder(&memory_policy())
        .await
        .expect("the workspace context section still produces a reminder");

        assert!(
            !reminder.contains("## Memory"),
            "scope {workspace_id} must inject no memory section: {reminder}"
        );
        assert!(
            !reminder.contains(LEGACY_SUMMARY_SENTINEL),
            "scope {workspace_id} must not fall back to the legacy summary: {reminder}"
        );
        assert!(
            !reminder.contains(LEGACY_READ_PATH_MARKER),
            "scope {workspace_id} must not fall back to the legacy read-path reminder: {reminder}"
        );
    }
}

/// AC-20: a known control record that cannot be decoded is unavailable, never off.
///
/// The record exists and is damaged, so neither circuit may run for the scope: the route is
/// `Unavailable` with the store's own reason code, the record's bytes stay exactly as the
/// damage left them, and the prompt injects no legacy memory even though the fixture root
/// still holds a summary.
#[tokio::test]
async fn workspace_intelligence_a_damaged_control_record_is_unavailable_and_injects_no_legacy_memory(
) {
    const DAMAGED_WORKSPACE_ID: &str = "workspace-wi-d26-damaged";

    let fixture = CircuitFixture::new();
    fixture.seed(DAMAGED_WORKSPACE_ID).await;
    fixture.enable(DAMAGED_WORKSPACE_ID).await;

    let record_path = only_control_record(fixture.paths());
    let damaged = b"this is not a control record";
    std::fs::write(&record_path, damaged).expect("the fixture control record is writable");

    let route = fixture.route(DAMAGED_WORKSPACE_ID).await;
    assert_eq!(
        route,
        ScopeRoute::Unavailable {
            reason: "corrupt_record"
        },
        "a known record that cannot be decoded is never disguised as an off scope"
    );
    assert_ne!(
        route,
        ScopeRoute::NotRouted,
        "an unreadable record must not let the legacy chain run for a scope that may be switched on"
    );
    assert!(
        route.blocks_legacy_chain(),
        "an unavailable route closes the legacy chain as well"
    );
    assert_eq!(
        std::fs::read(&record_path).expect("the fixture control record is readable"),
        damaged,
        "resolving the route must not repair or rewrite the record"
    );

    let memory_root = fixture.memory_root();
    write_legacy_memory_root(
        &memory_root,
        LEGACY_SUMMARY_SENTINEL,
        LEGACY_REGISTRY_SENTINEL,
    );
    let reminder = PromptBuilder::new(prompt_context(
        &fixture.workspace_root(DAMAGED_WORKSPACE_ID),
        DAMAGED_WORKSPACE_ID,
        route,
        &memory_root,
        &fixture.paths,
    ))
    .build_user_context_reminder(&memory_policy())
    .await
    .expect("the workspace context section still produces a reminder");

    assert!(
        !reminder.contains("## Memory"),
        "an unavailable scope injects no memory section: {reminder}"
    );
    assert!(
        !reminder.contains(LEGACY_SUMMARY_SENTINEL),
        "an unavailable scope never falls back to the legacy summary: {reminder}"
    );
    assert!(
        !reminder.contains(LEGACY_READ_PATH_MARKER),
        "an unavailable scope injects none of the legacy read-path text: {reminder}"
    );
    assert!(
        !reminder.contains(&memory_root.display().to_string()),
        "an unavailable scope never names the legacy memory root: {reminder}"
    );
    assert_eq!(
        std::fs::read(&record_path).expect("the fixture control record is readable"),
        damaged,
        "building the prompt must not repair or rewrite the damaged record"
    );
}

/// AC-18: a scope that switches before the commit makes the in-flight legacy result stale.
///
/// The witness is observed through the production observer, the user then switches the
/// scope on, and the fence rejects the observed result against the new observation.
/// The same fence must also reject an OFF -> ON -> OFF sequence: both ends resolve to
/// `NotRouted`, so only the control generation the witness keeps can show that the
/// legacy chain was left and re-entered while the job ran. A fresh scope that switched
/// on and back off is stale for the same reason. The commit and dispatch wiring that
/// calls this predicate is P3's, cited in the map above.
#[tokio::test]
async fn workspace_intelligence_a_scope_that_switches_before_commit_makes_the_legacy_result_stale() {
    const WORKSPACE_ID: &str = "workspace-wi-d26-commit-fence";

    let fixture = CircuitFixture::new();
    fixture.seed(WORKSPACE_ID).await;
    let off_generation = fixture.disable(WORKSPACE_ID, None).await;
    let observed = fixture.observation(WORKSPACE_ID).await;
    assert_eq!(observed.generation(), Some(off_generation));
    assert_eq!(observed.diagnostic_code(), "recorded_off");
    assert!(
        !legacy_observation_is_stale(Some(&observed), Some(&observed)),
        "an unchanged off observation still commits, which is the behavior this fence keeps"
    );

    let on_generation = fixture.enable(WORKSPACE_ID).await;
    let enabled = fixture.observation(WORKSPACE_ID).await;
    assert_eq!(
        fixture.route(WORKSPACE_ID).await,
        ScopeRoute::Routed {
            tier: WorkspaceIntelligenceTier::Baseline,
            generation: on_generation,
        },
        "an enabled record without a workspace model reference is routed at baseline"
    );
    assert!(
        legacy_observation_is_stale(Some(&observed), Some(&enabled)),
        "a scope that switched on since the claim is stale for the legacy commit"
    );
    assert!(
        legacy_observation_is_stale(Some(&enabled), Some(&enabled)),
        "a routed observation refuses legacy work even when it did not move"
    );

    // OFF -> ON -> OFF: the route is `NotRouted` on both ends, so this is exactly the
    // ABA case a route-only fence cannot see.
    let off_again_generation = fixture.disable(WORKSPACE_ID, None).await;
    let off_again = fixture.observation(WORKSPACE_ID).await;
    assert_eq!(
        fixture.route(WORKSPACE_ID).await,
        ScopeRoute::NotRouted,
        "the route alone cannot tell the first OFF from the second OFF"
    );
    assert_eq!(off_again.diagnostic_code(), "recorded_off");
    assert!(
        off_again_generation > off_generation,
        "the OFF -> ON -> OFF sequence must advance the control generation: before={off_generation}, after={off_again_generation}"
    );
    assert!(
        legacy_observation_is_stale(Some(&observed), Some(&off_again)),
        "a generation change since the claim is stale even when the route returns to off"
    );

    // A fresh host with no control evidence: the absence itself is the observation, and
    // a scope that switched on and back off is no longer that absence.
    let fresh = CircuitFixture::new();
    fresh.seed(WORKSPACE_ID).await;
    let fresh_observed = fresh.observation(WORKSPACE_ID).await;
    assert_eq!(fresh_observed.diagnostic_code(), "no_record");
    assert_eq!(fresh_observed.generation(), None);
    assert!(
        !legacy_observation_is_stale(Some(&fresh_observed), Some(&fresh_observed)),
        "a genuinely fresh scope keeps the legacy chain"
    );
    fresh.enable(WORKSPACE_ID).await;
    fresh.disable(WORKSPACE_ID, None).await;
    let fresh_after_switching = fresh.observation(WORKSPACE_ID).await;
    assert_eq!(fresh_after_switching.diagnostic_code(), "recorded_off");
    assert!(
        legacy_observation_is_stale(Some(&fresh_observed), Some(&fresh_after_switching)),
        "a fresh no-record scope that switched on and back off is stale for a legacy job"
    );
}

/// AC-22/AC-25, invariant only: legacy memory and tool text never reach the rules face.
///
/// The fixture writes hand-written `AGENTS.md` rules, a legacy summary carrying
/// `LEGACY_MEMORY_SENTINEL` and a legacy registry carrying `TOOL_RESULT_SENTINEL`. With the
/// routed scope, the rules section keeps the hand-written rules and receives neither legacy
/// sentinel, and the system prefix built from a template receives neither of them either.
/// The same fixture with a not-routed route does put the legacy summary in the reminder,
/// which is what makes the routed negative meaningful. No rule generator exists in this
/// slice, so no rule output is generated or asserted here.
#[tokio::test]
async fn workspace_intelligence_legacy_memory_and_tool_text_never_enter_the_rules_section_or_system_prefix(
) {
    const ROUTED_WORKSPACE_ID: &str = "workspace-wi-d26-rules";

    let fixture = CircuitFixture::new();
    fixture.seed(ROUTED_WORKSPACE_ID).await;
    let workspace_root = fixture.workspace_root(ROUTED_WORKSPACE_ID);
    std::fs::write(workspace_root.join("AGENTS.md"), HANDWRITTEN_RULES)
        .expect("the fixture hand-written rules are writable");
    fixture.enable(ROUTED_WORKSPACE_ID).await;

    let memory_root = fixture.memory_root();
    write_legacy_memory_root(&memory_root, LEGACY_MEMORY_SENTINEL, TOOL_RESULT_SENTINEL);

    let route = fixture.route(ROUTED_WORKSPACE_ID).await;
    assert!(
        route.permits_scoped_read(),
        "the fixture scope must be routed, observed {route:?}"
    );
    let policy = rules_and_memory_policy();
    let builder = PromptBuilder::new(prompt_context(
        &workspace_root,
        ROUTED_WORKSPACE_ID,
        route,
        &memory_root,
        &fixture.paths,
    ));

    let reminder = builder
        .build_user_context_reminder(&policy)
        .await
        .expect("the hand-written rules section still produces a reminder");
    assert!(
        reminder.contains(HANDWRITTEN_RULES_SENTINEL),
        "the hand-written rules stay in the rules section: {reminder}"
    );
    assert!(
        !reminder.contains(LEGACY_MEMORY_SENTINEL),
        "no legacy memory text enters the rules section: {reminder}"
    );
    assert!(
        !reminder.contains(TOOL_RESULT_SENTINEL),
        "no legacy tool-result text enters the rules section: {reminder}"
    );
    assert!(
        !reminder.contains(&memory_root.display().to_string()),
        "the rules section never names the legacy memory root: {reminder}"
    );

    let system_prefix = builder
        .build_prompt_from_template("System prefix\n{FILE_REFERENCES}\nEnd")
        .await
        .expect("the system prefix builds without a configuration read");
    assert!(
        system_prefix.starts_with("System prefix")
            && system_prefix.contains("# File and Image References")
            && system_prefix.ends_with("End"),
        "the fixture template must have been rendered: {system_prefix}"
    );
    assert!(
        !system_prefix.contains(LEGACY_MEMORY_SENTINEL),
        "no legacy memory text enters the system prefix: {system_prefix}"
    );
    assert!(
        !system_prefix.contains(TOOL_RESULT_SENTINEL),
        "no legacy tool-result text enters the system prefix: {system_prefix}"
    );
    assert!(
        !system_prefix.contains(&memory_root.display().to_string()),
        "the system prefix never names the legacy memory root: {system_prefix}"
    );

    // The negative is meaningful: the same fixture and policy with a not-routed route do
    // put the legacy summary in the reminder. The route is assigned explicitly here because
    // the workspace itself is a real routed scope; the resolver-level OFF contrast is test 1.
    let not_routed_reminder = PromptBuilder::new(prompt_context(
        &workspace_root,
        ROUTED_WORKSPACE_ID,
        ScopeRoute::NotRouted,
        &memory_root,
        &fixture.paths,
    ))
    .build_user_context_reminder(&policy)
    .await
    .expect("the legacy memory section must produce a reminder");
    assert!(
        not_routed_reminder.contains(LEGACY_MEMORY_SENTINEL),
        "an off scope does inject the legacy summary: {not_routed_reminder}"
    );
}

/// AC-24: hand-written rules and control records stay byte-identical.
///
/// Both scopes own hand-written `AGENTS.md` rules. Across the route resolution and both
/// prompt builds, the two rule files and every control record keep their bytes, and the
/// hand-written document is the only rules content either reminder injects.
#[tokio::test]
async fn workspace_intelligence_handwritten_rules_and_control_records_stay_byte_identical() {
    const ROUTED_WORKSPACE_ID: &str = "workspace-wi-d26-bytes-routed";
    const OFF_WORKSPACE_ID: &str = "workspace-wi-d26-bytes-off";

    let fixture = CircuitFixture::new();
    fixture.seed(ROUTED_WORKSPACE_ID).await;
    fixture.seed(OFF_WORKSPACE_ID).await;
    fixture.enable(ROUTED_WORKSPACE_ID).await;
    fixture.disable(OFF_WORKSPACE_ID, None).await;

    let routed_root = fixture.workspace_root(ROUTED_WORKSPACE_ID);
    let off_root = fixture.workspace_root(OFF_WORKSPACE_ID);
    std::fs::write(routed_root.join("AGENTS.md"), HANDWRITTEN_RULES)
        .expect("the fixture hand-written rules are writable");
    std::fs::write(off_root.join("AGENTS.md"), OFF_HANDWRITTEN_RULES)
        .expect("the sibling hand-written rules are writable");
    let memory_root = fixture.memory_root();
    write_legacy_memory_root(
        &memory_root,
        LEGACY_SUMMARY_SENTINEL,
        LEGACY_REGISTRY_SENTINEL,
    );

    let routed_rules_before =
        std::fs::read(routed_root.join("AGENTS.md")).expect("the fixture rules are readable");
    let off_rules_before =
        std::fs::read(off_root.join("AGENTS.md")).expect("the sibling rules are readable");
    let records_before = control_records(fixture.paths());

    let routed_route = fixture.route(ROUTED_WORKSPACE_ID).await;
    let off_route = fixture.route(OFF_WORKSPACE_ID).await;
    let routed_reminder = PromptBuilder::new(prompt_context(
        &routed_root,
        ROUTED_WORKSPACE_ID,
        routed_route,
        &memory_root,
        &fixture.paths,
    ))
    .build_user_context_reminder(&rules_and_memory_policy())
    .await
    .expect("the hand-written rules section still produces a reminder");
    let off_reminder = PromptBuilder::new(prompt_context(
        &off_root,
        OFF_WORKSPACE_ID,
        off_route,
        &memory_root,
        &fixture.paths,
    ))
    .build_user_context_reminder(&rules_and_memory_policy())
    .await
    .expect("the sibling keeps its rules section and its legacy memory section");

    assert_eq!(
        std::fs::read(routed_root.join("AGENTS.md")).expect("the fixture rules are readable"),
        routed_rules_before,
        "the routed rules file must keep its bytes"
    );
    assert_eq!(
        std::fs::read(off_root.join("AGENTS.md")).expect("the sibling rules are readable"),
        off_rules_before,
        "the sibling rules file must keep its bytes"
    );
    assert_eq!(
        routed_rules_before,
        HANDWRITTEN_RULES.as_bytes(),
        "the routed rules file is exactly the hand-written text"
    );
    assert_eq!(
        off_rules_before,
        OFF_HANDWRITTEN_RULES.as_bytes(),
        "the sibling rules file is exactly its hand-written text"
    );
    assert_eq!(
        control_records(fixture.paths()),
        records_before,
        "resolving routes and building prompts must leave every control record byte-identical"
    );

    assert_eq!(
        rendered_rule_documents(&routed_reminder),
        1,
        "the routed reminder injects one rules document: {routed_reminder}"
    );
    assert!(
        routed_reminder.contains(HANDWRITTEN_RULES_SENTINEL),
        "the injected document is the hand-written rules: {routed_reminder}"
    );
    assert_eq!(
        rendered_rule_documents(&off_reminder),
        1,
        "the sibling reminder injects one rules document: {off_reminder}"
    );
    assert!(
        off_reminder.contains(OFF_HANDWRITTEN_RULES_SENTINEL),
        "the sibling injects its own hand-written rules: {off_reminder}"
    );
    assert!(
        !routed_reminder.contains(LEGACY_SUMMARY_SENTINEL)
            && !routed_reminder.contains(LEGACY_REGISTRY_SENTINEL),
        "no legacy memory text joins the rules content: {routed_reminder}"
    );
}

/// AC-26: resolving and building a routed sibling changes nothing about an OFF sibling.
///
/// This adds the route-level evidence test 1 does not carry: after the routed sibling's
/// route is resolved and its prompt built, the OFF sibling still resolves to `NotRouted`
/// even though its record stores a model reference, and every control record is unchanged.
#[tokio::test]
async fn workspace_intelligence_a_routed_sibling_never_changes_an_off_sibling_route_or_bytes() {
    const ROUTED_WORKSPACE_ID: &str = "workspace-wi-d26-sibling-routed";
    const OFF_WORKSPACE_ID: &str = "workspace-wi-d26-sibling-off";
    const OFF_MODEL_REF: &str = "provider-without-a-live-catalog/off-sibling-model";

    let fixture = CircuitFixture::new();
    fixture.seed(ROUTED_WORKSPACE_ID).await;
    fixture.seed(OFF_WORKSPACE_ID).await;
    fixture.enable(ROUTED_WORKSPACE_ID).await;
    fixture.disable(OFF_WORKSPACE_ID, Some(OFF_MODEL_REF)).await;

    let records_before = control_records(fixture.paths());
    assert_eq!(
        fixture.route(OFF_WORKSPACE_ID).await,
        ScopeRoute::NotRouted,
        "a disabled record keeps the legacy chain even when it stores a model reference"
    );

    let routed_route = fixture.route(ROUTED_WORKSPACE_ID).await;
    assert!(
        routed_route.permits_scoped_read(),
        "the routed sibling must be routed, observed {routed_route:?}"
    );
    let memory_root = fixture.memory_root();
    write_legacy_memory_root(
        &memory_root,
        LEGACY_SUMMARY_SENTINEL,
        LEGACY_REGISTRY_SENTINEL,
    );
    PromptBuilder::new(prompt_context(
        &fixture.workspace_root(ROUTED_WORKSPACE_ID),
        ROUTED_WORKSPACE_ID,
        routed_route,
        &memory_root,
        &fixture.paths,
    ))
    .build_user_context_reminder(&memory_policy())
    .await
    .expect("the routed sibling still produces a reminder");

    assert_eq!(
        fixture.route(OFF_WORKSPACE_ID).await,
        ScopeRoute::NotRouted,
        "the routed sibling must not change the off sibling's route"
    );
    assert_eq!(
        control_records(fixture.paths()),
        records_before,
        "the routed sibling must not change any sibling control record"
    );
}

/// AC-20/D26: a missing anchor beside a control record never resumes the legacy chain.
///
/// Once the storage anchor is gone, no control record can be attributed to a
/// workspace, so a record that may be ON must not be read as a fresh OFF. The route is
/// `Unavailable` with the host owner's own bounded-probe code, the legacy summary stays
/// out of the prompt, every record keeps its bytes and no anchor is re-minted. A
/// second fixture with no anchor and no control entry proves the compatibility half:
/// a genuinely fresh host still resolves `NotRouted` and still injects the legacy
/// summary, so the fail-closed answer is not a global stop for every unanchored host.
#[tokio::test]
async fn workspace_intelligence_a_missing_anchor_beside_control_records_is_unavailable_and_injects_no_legacy_memory(
) {
    const WORKSPACE_ID: &str = "workspace-wi-d26-anchor-gone";

    let fixture = CircuitFixture::new();
    fixture.seed(WORKSPACE_ID).await;
    fixture.enable(WORKSPACE_ID).await;
    let records_before = control_records(fixture.paths());
    let anchor_path = fixture
        .paths()
        .workspace_intelligence_dir()
        .join(HOST_ANCHOR_FILE_NAME);
    std::fs::remove_file(&anchor_path).expect("the fixture anchor is removable");

    let route = fixture.route(WORKSPACE_ID).await;
    assert_eq!(
        route,
        ScopeRoute::Unavailable {
            reason: "anchor_missing_with_records"
        },
        "a missing anchor beside a control record is never a fresh off scope"
    );
    assert!(
        route.blocks_legacy_chain(),
        "an unattributable control record closes the legacy chain as well"
    );

    let memory_root = fixture.memory_root();
    write_legacy_memory_root(
        &memory_root,
        LEGACY_SUMMARY_SENTINEL,
        LEGACY_REGISTRY_SENTINEL,
    );
    let reminder = PromptBuilder::new(prompt_context(
        &fixture.workspace_root(WORKSPACE_ID),
        WORKSPACE_ID,
        route,
        &memory_root,
        &fixture.paths,
    ))
    .build_user_context_reminder(&memory_policy())
    .await
    .expect("the workspace context section still produces a reminder");
    assert!(
        !reminder.contains("## Memory"),
        "an unattributable scope injects no memory section: {reminder}"
    );
    assert!(
        !reminder.contains(LEGACY_SUMMARY_SENTINEL),
        "an unattributable scope never falls back to the legacy summary: {reminder}"
    );
    assert!(
        !reminder.contains(LEGACY_READ_PATH_MARKER),
        "an unattributable scope injects none of the legacy read-path text: {reminder}"
    );
    assert!(
        !reminder.contains(&memory_root.display().to_string()),
        "an unattributable scope never names the legacy memory root: {reminder}"
    );

    assert_eq!(
        control_records(fixture.paths()),
        records_before,
        "the bounded probe must leave every control record byte-identical"
    );
    assert!(
        !anchor_path.exists(),
        "observing the route must not mint a replacement anchor"
    );

    // The fresh sibling keeps the legacy chain: absence of both the anchor and every
    // control entry is the proved-fresh case, not an unavailable control surface.
    let fresh = CircuitFixture::new();
    fresh.seed(WORKSPACE_ID).await;
    assert_eq!(
        fresh.route(WORKSPACE_ID).await,
        ScopeRoute::NotRouted,
        "a host with no anchor and no control entry keeps the legacy chain"
    );
    let fresh_memory_root = fresh.memory_root();
    write_legacy_memory_root(
        &fresh_memory_root,
        LEGACY_SUMMARY_SENTINEL,
        LEGACY_REGISTRY_SENTINEL,
    );
    let fresh_reminder = PromptBuilder::new(prompt_context(
        &fresh.workspace_root(WORKSPACE_ID),
        WORKSPACE_ID,
        ScopeRoute::NotRouted,
        &fresh_memory_root,
        &fresh.paths,
    ))
    .build_user_context_reminder(&memory_policy())
    .await
    .expect("the legacy memory section must produce a reminder");
    assert!(
        fresh_reminder.contains(LEGACY_SUMMARY_SENTINEL),
        "a genuinely fresh host still injects the legacy summary: {fresh_reminder}"
    );
    assert!(
        !fresh.paths().workspace_intelligence_control_dir().exists(),
        "resolving a fresh route must not create a control record or its root"
    );
}
