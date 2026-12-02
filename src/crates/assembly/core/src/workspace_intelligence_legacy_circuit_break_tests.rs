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
//! The R29 half below complements that. It drives the production phase 2 stage runner over
//! the same fixture host root, with a scripted consolidator standing in for the one turn
//! this file never takes (a real model), and reads the circuit break back from the runner's
//! own persisted outcome — the phase 2 job record, the stage 1 selection flags — and from
//! the official memory root's bytes. It still does not re-run P-C1's stage-internal tests or
//! P-C2's per-file publish tests: it cites them where a case depends on them.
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
//!   safe-commit primitive and its cohort-version semantics did not exist when this note was
//!   written; the R29 stage publish below now implements them, and
//!   `r29_mixed_off_on_job_is_refused_and_off_only_follow_up_succeeds` is that primitive's
//!   acceptance (a mixed cohort refused at publish, then an OFF-only retry that publishes).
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
//!   exist in LP8a; this file makes no claim about identifying legacy traces. The R29 half
//!   adds the byte half for a memory publish: a hand-written note and an unknown file of the
//!   official memory root keep their exact bytes through every refused and every published
//!   pass below.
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
//! - **AC-27** (legacy memory double circuit breaker over the stage publish): the R29 tests.
//!   `r29_mixed_off_on_job_is_refused_and_off_only_follow_up_succeeds` runs one job whose
//!   selected cohort is two OFF scopes, switches one of them on while the model runs, and
//!   asserts the pass is refused at publish with `legacy_scope_stale`, publishes nothing,
//!   leaves both selection flags at 0 and leaves the official root byte-identical; after a
//!   test-only clear of the retry backoff the follow-up pass excludes the now routed scope,
//!   consolidates only the OFF one and succeeds.
//!   `r29_off_on_off_aba_while_model_runs_is_refused` is the runtime owner-witness proof of
//!   the same fence: the scope ends the turn explicitly off, so only the control generation
//!   the witness keeps can refuse the pass. `r29_model_writes_only_stage_and_publishes_only_current_cohort`
//!   proves the model-facing half: the official root is byte-unchanged during the turn, the
//!   stage is a separate tree without the copied baseline, the stage holds only the current
//!   cohort's derived inputs, the model-facing diff carries no derived section, and the
//!   publish replaces the previous cohort's raw input, removes the summary that left the
//!   cohort and keeps the hand-written and unknown bytes.
//!   `r29_concurrent_official_edit_is_refused_without_success` proves the second breaker: a
//!   concurrent editor of the official tree refuses the publish with `official_changed`,
//!   keeps the concurrent bytes, publishes no staged file and records no success.
//!   `r29_model_facing_diff_filter_drops_change_and_patch_sections` states the filter
//!   invariant the cohort test relies on, for both the change list and the patch text.
//!   Both circuit breaks are the production ones: the candidate partition, the dispatch
//!   fence, the runtime witness, the owner publish, the job retry record and the selection
//!   flags are all the runner's own code, and the only substitution is the model turn.
//! - **AC-28** (no new retention or pruning policy): unchanged and deliberately not touched
//!   here. No test in this file asserts, edits or relies on a TTL, a retention cap or the
//!   `stage1_outputs` prune: the R29 tests only configure the existing pass knobs
//!   (`generate_memories`, `phase2_success_cooldown_seconds`, `max_unused_days`) to make a
//!   pass deterministic, and one test clears a retry backoff instead of sleeping through it.
//!   Every assertion is about the circuit break, and R30 is not implemented by this file and
//!   nothing here claims it.
//!
//! # Fixtures
//!
//! Every fixture lives under one `tempfile::tempdir()` root: the user-data root the
//! resolver and the fixture writer share, the workspace directories, and the legacy memory
//! root. Nothing here reads the developer's real user data or memory root, the
//! process-global path manager, the global config service, a model provider or the network,
//! and nothing sleeps.
//!
//! The R29 fixtures add two more trees under that same temporary root: the phase 2 database
//! (below the fixture user-data root) and the runtime stage root (`PathManager::temp_dir`).
//! They still take no global path manager, and the single test-only time advance — clearing
//! a phase 2 retry backoff instead of sleeping through it — is stated where it is used.
//!
//! # Remote scenarios
//!
//! These are single-process local-filesystem fixtures. They say nothing about a remote
//! workspace, Remote Control, Peer Device Mode or Detached Dispatch, where the memory route
//! is resolved by the host that owns the workspace rather than by this one.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use openbitfun_services_core::workspace_intelligence_host_anchor::HOST_ANCHOR_FILE_NAME;

use crate::agentic::agents::{PromptBuilder, PromptBuilderContext, UserContextPolicy};
use crate::agentic::memories::db::{MemoryJobRow, MemoryRow, MEMORY_PHASE2_GLOBAL_JOB_KEY};
use crate::agentic::memories::phase2_publish::{
    snapshot_official_memory_root, Phase2FileFingerprint,
};
use crate::agentic::memories::runner::{
    current_unix_secs, MemoryPhase2Consolidator, MemoryPhase2Runner,
};
use crate::agentic::memories::workspace::{
    filter_memory_workspace_diff, memory_index_file, memory_summary_file,
    phase2_workspace_diff_file, prepare_memory_workspace, raw_memories_file,
    rollout_summaries_dir, rollout_summary_file_name, MemoryWorkspaceChange,
    MemoryWorkspaceChangeStatus, MemoryWorkspaceDiff, MEMORY_FILE_NAME,
    MEMORY_SUMMARY_FILE_NAME, RAW_MEMORIES_FILENAME, ROLLOUT_SUMMARIES_DIR_NAME,
};
use crate::agentic::persistence::PersistenceManager;
use crate::infrastructure::PathManager;
use crate::service::config::types::GlobalConfig;
use crate::service::session::{SessionMemoryMode, SessionMetadata};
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
use crate::util::errors::{OpenBitFunError, OpenBitFunResult};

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

// ---------------------------------------------------------------------------------
// R29 LP8: the legacy memory double circuit breaker, over the real stage runner
// ---------------------------------------------------------------------------------
//
// The LP8a tests above stop at the seams `resolve_scope_route` and the prompt builder
// expose. R29's AC-27 is about the other half: a legacy phase 2 pass that already selected
// an OFF cohort, ran the model in a private stage, and must still refuse to publish it once
// a scope of that cohort left the legacy chain — and must not turn a concurrent hand edit of
// the official tree into a success either. Every test below drives the production
// `MemoryPhase2Runner` over the fixture host root with a scripted consolidator in place of
// the model, so the only substituted step is the model turn itself: the candidate partition,
// the dispatch fence, the stage, the runtime scope witness, the owner publish and the job
// record are all production code.

/// Raw-memory sentinel of the OFF scope A in the R29 fixtures.
const R29_SCOPE_A_RAW_SENTINEL: &str = "R29_SCOPE_A_RAW_SENTINEL";
/// Raw-memory sentinel of the scope B in the R29 fixtures.
const R29_SCOPE_B_RAW_SENTINEL: &str = "R29_SCOPE_B_RAW_SENTINEL";
/// Raw-memory sentinel of the previous cohort's row, owned by a scope that is now routed.
const R29_OLD_ON_RAW_SENTINEL: &str = "R29_OLD_ON_RAW_SENTINEL";
/// Rollout-summary sentinel of that previous cohort's row.
const R29_OLD_ON_SUMMARY_SENTINEL: &str = "R29_OLD_ON_SUMMARY_SENTINEL";
/// Relative path of the hand-written note every R29 fixture keeps in the official root.
const R29_HAND_NOTE_RELATIVE: &str = "extensions/ad_hoc/notes/durable.md";
/// Exact bytes of that hand-written note.
const R29_HAND_NOTE_TEXT: &str = "# Durable note\nR29_HAND_NOTE_SENTINEL: written by hand.\n";
/// Name of an official file no memory owner of this slice knows: immutable user content.
const R29_UNKNOWN_FILE_NAME: &str = "UNKNOWN.txt";
/// Exact bytes of that unknown file.
const R29_UNKNOWN_TEXT: &str = "R29_UNKNOWN_SENTINEL\na file no memory owner produced\n";
/// Marker one scripted turn writes into the staged `MEMORY.md`.
const R29_MODEL_INDEX_SENTINEL: &str = "R29_MODEL_INDEX_SENTINEL";
/// Marker one scripted turn writes into the staged `memory_summary.md`.
const R29_MODEL_SUMMARY_SENTINEL: &str = "R29_MODEL_SUMMARY_SENTINEL";
/// `MEMORY.md` bytes the official tree holds before a cohort pass.
const R29_OLD_INDEX_TEXT: &str = "# MEMORY.md\nR29_OLD_INDEX_SENTINEL\n";
/// `memory_summary.md` bytes the official tree holds before a cohort pass.
const R29_OLD_SUMMARY_TEXT: &str = "v1\nR29_OLD_SUMMARY_SENTINEL\n";
/// `MEMORY.md` bytes a concurrent editor writes while the model runs.
const R29_CONCURRENT_INDEX_TEXT: &str = "# MEMORY.md\nR29_CONCURRENT_INDEX_SENTINEL\n";
/// Unknown-file bytes a concurrent editor writes while the model runs.
const R29_CONCURRENT_UNKNOWN_TEXT: &str = "R29_CONCURRENT_UNKNOWN_SENTINEL\n";
/// The publish refusal code for a scope that left the legacy chain during the model turn.
const R29_LEGACY_SCOPE_STALE: &str = "legacy_scope_stale";
/// The publish refusal code for an official tree that changed during the model turn.
const R29_OFFICIAL_CHANGED: &str = "official_changed";

/// Writes one file below a memory root, creating its parent directory.
fn write_memory_text(root: &Path, relative: &str, text: &str) {
    let path = root.join(relative);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("the fixture memory directory is creatable");
    }
    std::fs::write(&path, text).expect("the fixture memory file is writable");
}

/// The exact bytes of one fixture memory file.
fn memory_bytes(root: &Path, relative: &str) -> Vec<u8> {
    std::fs::read(root.join(relative))
        .unwrap_or_else(|error| panic!("the fixture memory file {relative} is readable: {error}"))
}

/// Hexadecimal fingerprints of one memory tree, keyed by relative path.
fn official_fingerprints(root: &Path) -> BTreeMap<String, String> {
    snapshot_official_memory_root(root)
        .expect("the fixture official memory root is readable")
        .fingerprints_hex()
}

/// Lowercase hexadecimal SHA-256 of one in-memory byte string.
fn hex_of(bytes: &[u8]) -> String {
    Phase2FileFingerprint::from_bytes(bytes).sha256_hex()
}

/// Every `rollout_summaries/**` file of one memory tree, in relative form and sorted.
fn rollout_summary_files(root: &Path) -> Vec<String> {
    let prefix = format!("{ROLLOUT_SUMMARIES_DIR_NAME}/");
    let Ok(entries) = std::fs::read_dir(rollout_summaries_dir(root)) else {
        return Vec::new();
    };
    let mut files = entries
        .filter_map(Result::ok)
        .filter(|entry| entry.path().is_file())
        .filter_map(|entry| {
            entry
                .file_name()
                .to_str()
                .map(|name| format!("{prefix}{name}"))
        })
        .collect::<Vec<_>>();
    files.sort();
    files
}

/// The two model outputs one scripted turn writes into its stage.
fn stage_model_outputs(call: usize) -> (String, String) {
    (
        format!("# MEMORY.md\n\n# Task Group: {R29_MODEL_INDEX_SENTINEL} {call}\n"),
        format!("v1\n\n## User Profile\n\n- {R29_MODEL_SUMMARY_SENTINEL} {call}\n"),
    )
}

/// Writes both required phase 2 model outputs into one stage.
fn write_stage_model_outputs(stage_root: &Path, call: usize) {
    let (index, summary) = stage_model_outputs(call);
    std::fs::write(memory_index_file(stage_root), index)
        .expect("the staged memory index is writable");
    std::fs::write(memory_summary_file(stage_root), summary)
        .expect("the staged memory summary is writable");
}

/// The phase 2 configuration a deterministic R29 pass needs.
fn r29_phase2_config() -> GlobalConfig {
    let mut config = GlobalConfig::default();
    config.memories.generate_memories = true;
    // Zero cooldown: a previous success must never be what stops the follow-up pass.
    config.memories.phase2_success_cooldown_seconds = 0;
    // A generous retention window: these rows are seconds old and must stay candidates.
    config.memories.max_unused_days = 365;
    config
}

/// One stage 1 row a R29 fixture seeds for `session_id`.
fn r29_memory_row(
    session_id: &str,
    workspace_root: &Path,
    raw_memory: &str,
    selected_for_phase2: i64,
) -> MemoryRow {
    let now = current_unix_secs();
    MemoryRow {
        session_id: session_id.to_string(),
        workspace_path: workspace_root.to_string_lossy().to_string(),
        rollout_path: workspace_root
            .join("sessions")
            .join(format!("{session_id}.jsonl"))
            .to_string_lossy()
            .to_string(),
        source_updated_at_unix_secs: now - 10,
        raw_memory: raw_memory.to_string(),
        rollout_summary: format!("summary of {session_id}\n"),
        rollout_slug: Some(format!("slug-{session_id}")),
        generated_at_unix_secs: now - 9,
        usage_count: 5,
        last_usage_unix_secs: Some(now - 10),
        selected_for_phase2,
        selected_for_phase2_source_updated_at: (selected_for_phase2 != 0).then_some(now - 10),
    }
}

/// Saves the enabled session metadata a phase 2 selection requires, then stores the row.
async fn seed_r29_memory_row(
    runner: &MemoryPhase2Runner,
    persistence: &PersistenceManager,
    row: &MemoryRow,
) {
    let mut metadata = SessionMetadata::new(
        row.session_id.clone(),
        format!("session {}", row.session_id),
        "code".to_string(),
        "model".to_string(),
    );
    metadata.memory_mode = SessionMemoryMode::Enabled;
    metadata.turn_count = 3;
    metadata.workspace_path = Some(row.workspace_path.clone());
    persistence
        .save_session_metadata(Path::new(&row.workspace_path), &metadata)
        .await
        .expect("the fixture session metadata is writable");
    runner
        .database()
        .upsert_memory(row)
        .await
        .expect("the fixture stage 1 row is stored");
}

/// What one scripted model turn does after it recorded what it saw.
#[derive(Debug, Clone)]
enum TurnScript {
    /// Write both required outputs and nothing else.
    OutputsOnly,
    /// Switch one still-off scope ON while the model turn runs.
    EnableScope { workspace_id: &'static str },
    /// Switch one still-off scope ON and back OFF during the same model turn.
    OffOnOffScope { workspace_id: &'static str },
    /// Rewrite official files while the model turn runs, like a concurrent editor.
    RewriteOfficial { files: Vec<(&'static str, &'static str)> },
}

/// What a turn must find in its stage, asserted while the model runs.
#[derive(Debug, Clone)]
struct StageExpectation {
    raw_contains: &'static str,
    raw_excludes: &'static str,
    rollout_summaries: Vec<String>,
    diff_excludes: Vec<&'static str>,
}

/// Everything one scripted turn observed about the official tree and its stage.
#[derive(Debug, Clone)]
struct Phase2TurnTrace {
    official_root: PathBuf,
    stage_root: PathBuf,
    official_fingerprint: BTreeMap<String, String>,
    stage_raw_memories: Option<String>,
    stage_rollout_summaries: Vec<String>,
    model_facing_diff: String,
}

/// One consolidator that records what it saw and then behaves as scripted.
///
/// It captures the fixture path manager so a turn can switch a scope on for real, and it
/// asserts the two facts every turn must hold while it runs: the official tree is still the
/// pre-run bytes, and the stage is a separate tree without the copied baseline.
struct ScopeFenceConsolidator {
    paths: Arc<PathManager>,
    official_root: PathBuf,
    expected_official: BTreeMap<String, String>,
    stage_expectation: Option<StageExpectation>,
    turns: Vec<TurnScript>,
    calls: AtomicUsize,
    traces: Mutex<Vec<Phase2TurnTrace>>,
}

impl ScopeFenceConsolidator {
    fn new(
        paths: Arc<PathManager>,
        official_root: PathBuf,
        expected_official: BTreeMap<String, String>,
        stage_expectation: Option<StageExpectation>,
        turns: Vec<TurnScript>,
    ) -> Self {
        Self {
            paths,
            official_root,
            expected_official,
            stage_expectation,
            turns,
            calls: AtomicUsize::new(0),
            traces: Mutex::new(Vec::new()),
        }
    }

    /// How many model turns the runner ran.
    fn call_count(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }

    /// What one turn observed, cloned out of the shared trace.
    fn trace(&self, index: usize) -> Phase2TurnTrace {
        let traces = self
            .traces
            .lock()
            .expect("the scope consolidator trace lock");
        match traces.get(index) {
            Some(trace) => trace.clone(),
            None => panic!(
                "the scripted model must have completed turn {index}, it completed {}",
                traces.len()
            ),
        }
    }
}

#[async_trait]
impl MemoryPhase2Consolidator for ScopeFenceConsolidator {
    async fn consolidate(
        &self,
        official_root: &Path,
        stage_root: &Path,
        _model_id: Option<String>,
    ) -> OpenBitFunResult<String> {
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        let script = self
            .turns
            .get(call)
            .cloned()
            .unwrap_or(TurnScript::OutputsOnly);

        assert_eq!(
            official_root,
            self.official_root.as_path(),
            "the consolidator receives the fixture official memory root"
        );
        assert_ne!(
            official_root, stage_root,
            "the model workspace is never the official memory root"
        );
        assert!(
            !stage_root.starts_with(official_root),
            "the stage is a private tree, not a subtree of the official root: {}",
            stage_root.display()
        );
        assert!(
            !stage_root.join(".git").exists(),
            "the copied baseline is removed before the model runs: {}",
            stage_root.display()
        );

        let official_fingerprint = official_fingerprints(official_root);
        assert_eq!(
            official_fingerprint, self.expected_official,
            "turn {call}: the official tree is byte-unchanged while the model runs"
        );
        let stage_raw_memories = std::fs::read_to_string(raw_memories_file(stage_root)).ok();
        let stage_rollout_summaries = rollout_summary_files(stage_root);
        let model_facing_diff = std::fs::read_to_string(phase2_workspace_diff_file(stage_root))
            .map_err(|error| {
                OpenBitFunError::io(format!(
                    "Expected the phase2 workspace diff before consolidation: {error}"
                ))
            })?;

        if let Some(expectation) = self.stage_expectation.as_ref() {
            let raw = stage_raw_memories
                .as_deref()
                .expect("the stage carries an owner-written raw_memories.md");
            assert!(
                raw.contains(expectation.raw_contains),
                "the stage carries the current cohort's raw memory: {raw}"
            );
            assert!(
                !raw.contains(expectation.raw_excludes),
                "the stage never carries a previous cohort's raw memory: {raw}"
            );
            assert_eq!(
                stage_rollout_summaries, expectation.rollout_summaries,
                "the stage carries exactly the current cohort's rollout summaries"
            );
            for needle in &expectation.diff_excludes {
                assert!(
                    !model_facing_diff.contains(needle),
                    "the model-facing diff carries no owner-derived input ({needle}): {model_facing_diff}"
                );
            }
        }

        self.traces
            .lock()
            .expect("the scope consolidator trace lock")
            .push(Phase2TurnTrace {
                official_root: official_root.to_path_buf(),
                stage_root: stage_root.to_path_buf(),
                official_fingerprint,
                stage_raw_memories,
                stage_rollout_summaries,
                model_facing_diff,
            });

        match script {
            TurnScript::OutputsOnly => {}
            TurnScript::EnableScope { workspace_id } => {
                enable_workspace(self.paths.as_ref(), workspace_id)
                    .await
                    .expect("the fixture switches the scope on during the model turn");
            }
            TurnScript::OffOnOffScope { workspace_id } => {
                enable_workspace(self.paths.as_ref(), workspace_id)
                    .await
                    .expect("the fixture switches the scope on during the model turn");
                disable_workspace(self.paths.as_ref(), workspace_id, None)
                    .await
                    .expect("the fixture switches the same scope off before the model turn ends");
            }
            TurnScript::RewriteOfficial { files } => {
                for (relative, text) in files {
                    write_memory_text(official_root, relative, text);
                }
            }
        }

        write_stage_model_outputs(stage_root, call);
        Ok(format!("scripted phase2 consolidation turn {call}"))
    }
}

/// One phase 2 runner and the persistence owner it shares with the fixture.
async fn r29_runner(
    fixture: &CircuitFixture,
    consolidator: &Arc<ScopeFenceConsolidator>,
) -> (MemoryPhase2Runner, Arc<PersistenceManager>) {
    let persistence = Arc::new(
        PersistenceManager::new(fixture.paths.clone()).expect("the fixture persistence manager"),
    );
    let runner = MemoryPhase2Runner::for_tests(
        fixture.paths.clone(),
        fixture.memory_root(),
        Arc::clone(consolidator) as Arc<dyn MemoryPhase2Consolidator>,
    )
    .await
    .expect("the fixture phase 2 runner");
    (runner, persistence)
}

/// The one phase 2 job record of a fixture root.
async fn r29_phase2_job(runner: &MemoryPhase2Runner) -> MemoryJobRow {
    runner
        .database()
        .get_phase2_job(MEMORY_PHASE2_GLOBAL_JOB_KEY)
        .await
        .expect("the phase2 job record is readable")
        .expect("the phase2 job record exists")
}

/// The last successful watermark of a fixture root, or `None` before any success.
async fn r29_last_success_watermark(runner: &MemoryPhase2Runner) -> Option<i64> {
    runner
        .database()
        .get_phase2_job(MEMORY_PHASE2_GLOBAL_JOB_KEY)
        .await
        .expect("the phase2 job record is readable")
        .and_then(|job| job.last_success_watermark)
}

/// The stored `selected_for_phase2` flag of one stage 1 row.
async fn r29_selection(runner: &MemoryPhase2Runner, session_id: &str) -> bool {
    runner
        .database()
        .phase2_selected_for_session(session_id)
        .await
        .expect("the stage 1 selection flag is readable")
}

/// AC-27: a mixed OFF/ON job is refused, and the OFF-only follow-up publishes.
///
/// Two scopes keep the legacy chain and both have a selected row. While the model turn
/// runs, the user switches scope B on. The pass must then refuse to publish the cohort it
/// selected — the model already worked in a stage, and the owner publish refuses it with
/// `legacy_scope_stale` — and it must leave the official memory root, the selection flags
/// and the success watermark exactly where they were. B is routed afterwards, so the
/// follow-up pass must exclude it and consolidate only the OFF row.
#[tokio::test]
async fn r29_mixed_off_on_job_is_refused_and_off_only_follow_up_succeeds() {
    const OFF_A_WORKSPACE_ID: &str = "workspace-r29-mixed-off-a";
    const OFF_B_WORKSPACE_ID: &str = "workspace-r29-mixed-off-b";
    const SESSION_A: &str = "session-r29-mixed-a";
    const SESSION_B: &str = "session-r29-mixed-b";

    let fixture = CircuitFixture::new();
    fixture.seed(OFF_A_WORKSPACE_ID).await;
    fixture.seed(OFF_B_WORKSPACE_ID).await;
    // Neither scope was ever switched on, so both still keep the legacy chain and the cohort
    // this pass selects is exactly the mixed case once one of them switches mid-turn.
    assert_eq!(
        fixture.route(OFF_A_WORKSPACE_ID).await,
        ScopeRoute::NotRouted
    );
    assert_eq!(
        fixture.route(OFF_B_WORKSPACE_ID).await,
        ScopeRoute::NotRouted
    );

    let memory_root = fixture.memory_root();
    write_memory_text(&memory_root, R29_HAND_NOTE_RELATIVE, R29_HAND_NOTE_TEXT);
    write_memory_text(&memory_root, R29_UNKNOWN_FILE_NAME, R29_UNKNOWN_TEXT);
    prepare_memory_workspace(&memory_root)
        .await
        .expect("the fixture official memory root is preparable");
    let official_before = official_fingerprints(&memory_root);
    let note_before = memory_bytes(&memory_root, R29_HAND_NOTE_RELATIVE);
    let unknown_before = memory_bytes(&memory_root, R29_UNKNOWN_FILE_NAME);

    let consolidator = Arc::new(ScopeFenceConsolidator::new(
        fixture.paths.clone(),
        memory_root.clone(),
        official_before.clone(),
        None,
        vec![
            TurnScript::EnableScope {
                workspace_id: OFF_B_WORKSPACE_ID,
            },
            TurnScript::OutputsOnly,
        ],
    ));
    let (runner, persistence) = r29_runner(&fixture, &consolidator).await;
    let row_a = r29_memory_row(
        SESSION_A,
        &fixture.workspace_root(OFF_A_WORKSPACE_ID),
        R29_SCOPE_A_RAW_SENTINEL,
        0,
    );
    let row_b = r29_memory_row(
        SESSION_B,
        &fixture.workspace_root(OFF_B_WORKSPACE_ID),
        R29_SCOPE_B_RAW_SENTINEL,
        0,
    );
    seed_r29_memory_row(&runner, persistence.as_ref(), &row_a).await;
    seed_r29_memory_row(&runner, persistence.as_ref(), &row_b).await;
    let last_success_before = r29_last_success_watermark(&runner).await;

    // Turn 1 switches scope B on while the model runs: the in-flight case the publish
    // witness exists for.
    let first = runner
        .run_once_with_config_for_tests(r29_phase2_config())
        .await
        .expect("a refused pass is an outcome, not an error");
    assert!(first.is_none(), "a refused publish is never a success");
    assert_eq!(
        consolidator.call_count(),
        1,
        "the model ran before the publish refused the stage"
    );

    let failed = r29_phase2_job(&runner).await;
    let first_error = failed.last_error.clone().unwrap_or_default();
    assert!(
        first_error.contains(R29_LEGACY_SCOPE_STALE),
        "the pass is refused by the scope witness at publish: {first_error}"
    );
    assert!(
        first_error.contains(OFF_B_WORKSPACE_ID),
        "the refusal names the scope that switched: {first_error}"
    );
    assert_eq!(
        failed.last_success_watermark, last_success_before,
        "a refused pass never advances the success watermark"
    );
    assert!(
        !r29_selection(&runner, SESSION_A).await
            && !r29_selection(&runner, SESSION_B).await,
        "a refused pass leaves both selection flags as retryable evidence"
    );
    assert_eq!(
        official_fingerprints(&memory_root),
        official_before,
        "a refused publish writes nothing into the official memory root"
    );
    assert_eq!(
        memory_bytes(&memory_root, R29_HAND_NOTE_RELATIVE),
        note_before,
        "the hand-written note keeps its bytes through a refused pass"
    );
    assert_eq!(
        memory_bytes(&memory_root, R29_UNKNOWN_FILE_NAME),
        unknown_before,
        "the unknown file keeps its bytes through a refused pass"
    );
    assert!(
        !raw_memories_file(&memory_root).exists(),
        "the owner-derived input of a refused pass is never published"
    );
    assert!(
        fixture
            .route(OFF_B_WORKSPACE_ID)
            .await
            .permits_scoped_read(),
        "scope B really is routed now, which is what the refusal is about"
    );

    // Test-only time advance. The refused pass closed the job with the configured retry
    // backoff (the production knob is clamped to at least a minute) and this fixture must
    // not sleep through it. `enqueue_phase2_job` is the same production mutation a caller
    // uses to ask for a run now: it clears the retry record, the backoff and the failure
    // text, and it keeps the success watermark. The failure evidence was asserted above
    // precisely because this call drops it.
    runner
        .database()
        .enqueue_phase2_job(MEMORY_PHASE2_GLOBAL_JOB_KEY, 0)
        .await
        .expect("the fixture clears the phase2 retry backoff");
    let cleared = r29_phase2_job(&runner).await;
    assert!(
        cleared.retry_at_unix_secs.is_none(),
        "the retry backoff is cleared without sleeping: {:?}",
        cleared.retry_at_unix_secs
    );
    assert_eq!(
        cleared.last_error, None,
        "the cleared job carries no failure text"
    );
    assert_eq!(cleared.last_success_watermark, last_success_before);

    // Turn 2: scope B is routed, so the partition excludes it and only the OFF scope is
    // consolidated.
    let second = runner
        .run_once_with_config_for_tests(r29_phase2_config())
        .await
        .expect("the off-only follow-up returns an outcome")
        .expect("the off-only follow-up publishes");
    assert_eq!(
        second.selected_count, 1,
        "only the OFF scope's row is selected"
    );
    assert_eq!(
        consolidator.call_count(),
        2,
        "the follow-up ran its own model turn"
    );
    assert!(
        r29_selection(&runner, SESSION_A).await,
        "the OFF row is consolidated"
    );
    assert!(
        !r29_selection(&runner, SESSION_B).await,
        "the routed row is excluded, not consolidated"
    );

    let raw = std::fs::read_to_string(raw_memories_file(&memory_root))
        .expect("the published raw memories are readable");
    assert!(
        raw.contains(R29_SCOPE_A_RAW_SENTINEL),
        "the OFF cohort is published: {raw}"
    );
    assert!(
        !raw.contains(R29_SCOPE_B_RAW_SENTINEL),
        "the routed cohort never reaches the official raw memories: {raw}"
    );

    let succeeded = r29_phase2_job(&runner).await;
    assert_eq!(succeeded.last_error, None, "the follow-up is a success");
    assert_eq!(succeeded.last_success_watermark, succeeded.input_watermark);
    assert!(
        succeeded.last_success_watermark.is_some(),
        "the follow-up advances the success watermark past {last_success_before:?}"
    );
    assert_eq!(
        memory_bytes(&memory_root, R29_HAND_NOTE_RELATIVE),
        note_before,
        "the hand-written note keeps its bytes through the published pass"
    );
    assert_eq!(
        memory_bytes(&memory_root, R29_UNKNOWN_FILE_NAME),
        unknown_before,
        "the unknown file keeps its bytes through the published pass"
    );
    assert_ne!(
        consolidator.trace(0).stage_root,
        consolidator.trace(1).stage_root,
        "each pass works in its own private stage, never in the official root"
    );
}

/// AC-27: an OFF -> ON -> OFF sequence during the model turn is refused by the witness.
///
/// Both scopes keep the legacy chain and the pass selects both rows. During the model turn
/// the user switches scope B on and immediately off again, so the pass ends with the exact
/// route it started from: `NotRouted` on both ends. A route-only check cannot see that, and
/// this test is the runtime owner-witness proof that the publish still refuses it — the
/// control generation the witness keeps advanced, and no official byte changes.
#[tokio::test]
async fn r29_off_on_off_aba_while_model_runs_is_refused() {
    const OFF_A_WORKSPACE_ID: &str = "workspace-r29-aba-off-a";
    const OFF_B_WORKSPACE_ID: &str = "workspace-r29-aba-off-b";
    const SESSION_A: &str = "session-r29-aba-a";
    const SESSION_B: &str = "session-r29-aba-b";

    let fixture = CircuitFixture::new();
    fixture.seed(OFF_A_WORKSPACE_ID).await;
    fixture.seed(OFF_B_WORKSPACE_ID).await;
    assert_eq!(
        fixture.route(OFF_B_WORKSPACE_ID).await,
        ScopeRoute::NotRouted
    );

    let memory_root = fixture.memory_root();
    write_memory_text(&memory_root, R29_HAND_NOTE_RELATIVE, R29_HAND_NOTE_TEXT);
    write_memory_text(&memory_root, R29_UNKNOWN_FILE_NAME, R29_UNKNOWN_TEXT);
    prepare_memory_workspace(&memory_root)
        .await
        .expect("the fixture official memory root is preparable");
    let official_before = official_fingerprints(&memory_root);

    let consolidator = Arc::new(ScopeFenceConsolidator::new(
        fixture.paths.clone(),
        memory_root.clone(),
        official_before.clone(),
        None,
        vec![TurnScript::OffOnOffScope {
            workspace_id: OFF_B_WORKSPACE_ID,
        }],
    ));
    let (runner, persistence) = r29_runner(&fixture, &consolidator).await;
    let row_a = r29_memory_row(
        SESSION_A,
        &fixture.workspace_root(OFF_A_WORKSPACE_ID),
        R29_SCOPE_A_RAW_SENTINEL,
        0,
    );
    let row_b = r29_memory_row(
        SESSION_B,
        &fixture.workspace_root(OFF_B_WORKSPACE_ID),
        R29_SCOPE_B_RAW_SENTINEL,
        0,
    );
    seed_r29_memory_row(&runner, persistence.as_ref(), &row_a).await;
    seed_r29_memory_row(&runner, persistence.as_ref(), &row_b).await;

    let result = runner
        .run_once_with_config_for_tests(r29_phase2_config())
        .await
        .expect("a refused pass is an outcome, not an error");
    assert!(result.is_none(), "a refused publish is never a success");
    assert_eq!(consolidator.call_count(), 1);
    let trace = consolidator.trace(0);
    assert!(
        trace.stage_raw_memories.as_deref().is_some_and(|raw| {
            raw.contains(R29_SCOPE_A_RAW_SENTINEL) && raw.contains(R29_SCOPE_B_RAW_SENTINEL)
        }),
        "the pass had selected both OFF rows before the scope switched"
    );

    let job = r29_phase2_job(&runner).await;
    let error = job.last_error.clone().unwrap_or_default();
    assert!(
        error.contains(R29_LEGACY_SCOPE_STALE),
        "the ABA sequence is refused by the scope witness: {error}"
    );
    assert!(
        error.contains(OFF_B_WORKSPACE_ID),
        "the refusal names the scope that switched and switched back: {error}"
    );
    assert_eq!(
        fixture.route(OFF_B_WORKSPACE_ID).await,
        ScopeRoute::NotRouted,
        "the scope ends the turn explicitly off, so only the generation can be stale"
    );
    assert!(
        error.contains("observed=no_record") && error.contains("current=recorded_off"),
        "the refusal is the witness mismatch of an OFF -> ON -> OFF sequence: {error}"
    );
    assert!(
        job.last_success_watermark.is_none(),
        "a refused ABA pass records no success"
    );
    assert!(
        !r29_selection(&runner, SESSION_A).await
            && !r29_selection(&runner, SESSION_B).await,
        "both selected rows stay retryable"
    );
    assert_eq!(
        official_fingerprints(&memory_root),
        official_before,
        "the ABA refusal writes nothing into the official memory root"
    );
    assert!(
        !raw_memories_file(&memory_root).exists(),
        "no derived input is published by an ABA refusal"
    );
}

/// AC-27: the model writes only the stage, and only the current cohort is published.
///
/// Scope A keeps the legacy chain and owns the current row; scope B is routed and owns the
/// previous cohort's row, whose raw memory and rollout summary are still in the official
/// tree. While the turn runs it must find the official tree byte-unchanged, a stage that is
/// a different tree without the copied baseline, a stage whose derived inputs are exactly the
/// current cohort, and a model-facing diff without any derived section. After the run the
/// published tree must carry the current cohort only: the previous raw row replaced, the
/// summary that left the cohort removed by the owner's own publish, both model outputs
/// present, and the hand-written and unknown bytes untouched. The routed row is never
/// consolidated, so it is not marked as consolidated either.
#[tokio::test]
async fn r29_model_writes_only_stage_and_publishes_only_current_cohort() {
    const OFF_A_WORKSPACE_ID: &str = "workspace-r29-cohort-off-a";
    const ON_B_WORKSPACE_ID: &str = "workspace-r29-cohort-on-b";
    const SESSION_A: &str = "session-r29-cohort-a";
    const SESSION_OLD_B: &str = "session-r29-cohort-old-b";

    let fixture = CircuitFixture::new();
    fixture.seed(OFF_A_WORKSPACE_ID).await;
    fixture.seed(ON_B_WORKSPACE_ID).await;
    fixture.enable(ON_B_WORKSPACE_ID).await;
    assert!(
        fixture
            .route(ON_B_WORKSPACE_ID)
            .await
            .permits_scoped_read(),
        "the previous cohort's scope is routed to the new memory path"
    );

    let memory_root = fixture.memory_root();
    let row_a = r29_memory_row(
        SESSION_A,
        &fixture.workspace_root(OFF_A_WORKSPACE_ID),
        R29_SCOPE_A_RAW_SENTINEL,
        0,
    );
    let old_row = r29_memory_row(
        SESSION_OLD_B,
        &fixture.workspace_root(ON_B_WORKSPACE_ID),
        R29_OLD_ON_RAW_SENTINEL,
        1,
    );
    let old_summary_file = rollout_summary_file_name(&old_row);
    write_memory_text(
        &memory_root,
        RAW_MEMORIES_FILENAME,
        &format!(
            "# Raw Memories\n\n## Session `{SESSION_OLD_B}`\n\n{R29_OLD_ON_RAW_SENTINEL}\n"
        ),
    );
    write_memory_text(
        &memory_root,
        &format!("{ROLLOUT_SUMMARIES_DIR_NAME}/{old_summary_file}"),
        &format!("session_id: {SESSION_OLD_B}\n\n{R29_OLD_ON_SUMMARY_SENTINEL}\n"),
    );
    write_memory_text(&memory_root, MEMORY_FILE_NAME, R29_OLD_INDEX_TEXT);
    write_memory_text(&memory_root, MEMORY_SUMMARY_FILE_NAME, R29_OLD_SUMMARY_TEXT);
    write_memory_text(&memory_root, R29_HAND_NOTE_RELATIVE, R29_HAND_NOTE_TEXT);
    write_memory_text(&memory_root, R29_UNKNOWN_FILE_NAME, R29_UNKNOWN_TEXT);
    prepare_memory_workspace(&memory_root)
        .await
        .expect("the fixture official memory root is preparable");
    let official_before = official_fingerprints(&memory_root);
    let note_before = memory_bytes(&memory_root, R29_HAND_NOTE_RELATIVE);
    let unknown_before = memory_bytes(&memory_root, R29_UNKNOWN_FILE_NAME);

    let consolidator = Arc::new(ScopeFenceConsolidator::new(
        fixture.paths.clone(),
        memory_root.clone(),
        official_before.clone(),
        Some(StageExpectation {
            raw_contains: R29_SCOPE_A_RAW_SENTINEL,
            raw_excludes: R29_OLD_ON_RAW_SENTINEL,
            rollout_summaries: vec![format!(
                "{ROLLOUT_SUMMARIES_DIR_NAME}/{}",
                rollout_summary_file_name(&row_a)
            )],
            diff_excludes: vec![
                RAW_MEMORIES_FILENAME,
                "rollout_summaries/",
                R29_OLD_ON_RAW_SENTINEL,
                R29_OLD_ON_SUMMARY_SENTINEL,
            ],
        }),
        vec![TurnScript::OutputsOnly],
    ));
    let (runner, persistence) = r29_runner(&fixture, &consolidator).await;
    seed_r29_memory_row(&runner, persistence.as_ref(), &row_a).await;
    seed_r29_memory_row(&runner, persistence.as_ref(), &old_row).await;

    let report = runner
        .run_once_with_config_for_tests(r29_phase2_config())
        .await
        .expect("the cohort pass returns an outcome")
        .expect("the cohort pass publishes");
    assert_eq!(
        report.selected_count, 1,
        "only the OFF scope's current row is in the cohort"
    );
    assert_eq!(consolidator.call_count(), 1);

    let trace = consolidator.trace(0);
    assert_eq!(trace.official_root, memory_root);
    assert_ne!(
        trace.stage_root, memory_root,
        "the model worked in a private stage"
    );
    assert_eq!(
        trace.official_fingerprint, official_before,
        "the official tree is byte-unchanged while the model runs"
    );
    assert_eq!(
        trace.stage_rollout_summaries,
        vec![format!(
            "{ROLLOUT_SUMMARIES_DIR_NAME}/{}",
            rollout_summary_file_name(&row_a)
        )],
        "the recorded stage carried exactly the current cohort's rollout summary"
    );
    assert!(
        trace.stage_raw_memories.as_deref().is_some_and(|raw| {
            raw.contains(R29_SCOPE_A_RAW_SENTINEL) && !raw.contains(R29_OLD_ON_RAW_SENTINEL)
        }),
        "the recorded stage raw memories held the current cohort only"
    );
    assert!(
        !trace.model_facing_diff.contains(RAW_MEMORIES_FILENAME),
        "the recorded model-facing diff carried no raw memories section: {}",
        trace.model_facing_diff
    );

    let raw = std::fs::read_to_string(raw_memories_file(&memory_root))
        .expect("the published raw memories are readable");
    assert!(
        raw.contains(R29_SCOPE_A_RAW_SENTINEL),
        "the current cohort is published: {raw}"
    );
    assert!(
        !raw.contains(R29_OLD_ON_RAW_SENTINEL),
        "the previous cohort's raw row is replaced: {raw}"
    );
    assert!(
        !rollout_summaries_dir(&memory_root)
            .join(&old_summary_file)
            .exists(),
        "the summary that left the cohort is removed by the owner's own publish"
    );
    assert!(
        rollout_summaries_dir(&memory_root)
            .join(rollout_summary_file_name(&row_a))
            .exists(),
        "the current cohort's summary is published"
    );
    let published_index = std::fs::read_to_string(memory_index_file(&memory_root))
        .expect("the published memory index is readable");
    assert!(
        published_index.contains(R29_MODEL_INDEX_SENTINEL),
        "the model's index is published: {published_index}"
    );
    let published_summary = std::fs::read_to_string(memory_summary_file(&memory_root))
        .expect("the published memory summary is readable");
    assert!(
        published_summary.contains(R29_MODEL_SUMMARY_SENTINEL),
        "the model's summary is published: {published_summary}"
    );
    assert_eq!(
        memory_bytes(&memory_root, R29_HAND_NOTE_RELATIVE),
        note_before,
        "the hand-written note keeps its bytes through the published pass"
    );
    assert_eq!(
        memory_bytes(&memory_root, R29_UNKNOWN_FILE_NAME),
        unknown_before,
        "the unknown file keeps its bytes through the published pass"
    );
    assert!(
        r29_selection(&runner, SESSION_A).await,
        "the consolidated row is marked"
    );
    // The routed row is never consolidated: its raw memory and its summary are absent from
    // every published byte asserted above. Its stored `selected_for_phase2` flag ends at 0
    // because a successful pass re-flags exactly its own cohort — `mark_phase2_candidates_selected`
    // (`agentic::memories::db`) clears every previous selection and then sets the selected
    // ids, which is the same documented behavior P3's
    // `phase2_runner_forgets_polluted_previous_selection` asserts for a row that left the
    // cohort. This test therefore asserts the owner's flag contract rather than a retained
    // flag: the row is not marked as consolidated by this pass.
    assert!(
        !r29_selection(&runner, SESSION_OLD_B).await,
        "the routed row is never marked as consolidated by a legacy pass"
    );
    let job = r29_phase2_job(&runner).await;
    assert_eq!(job.last_error, None);
    assert_eq!(job.last_success_watermark, job.input_watermark);
}

/// AC-27: a concurrent official edit refuses the publish without recording a success.
///
/// The official tree holds a `MEMORY.md` and an unknown file. The model turn rewrites both,
/// exactly like a concurrent editor, and the publish must refuse with `official_changed`
/// before it writes anything: the concurrent bytes stay, no staged file is published, the
/// selection flag stays 0, the success watermark stays where it was and the baseline is not
/// reset.
///
/// The partially-published half of a failure — the `write_failed` outcome that keeps the
/// files already written — is P-C2's own: its
/// `publish_reports_partial_evidence_when_a_deletion_is_denied` unit tests (the `windows`
/// and the `unix` variant, in `agentic::memories::phase2_publish`) assert that outcome with
/// the already-published file retained. This runner-level test does not reproduce a real
/// per-file write failure: the official root is an ordinary directory this test process can
/// always write, and a permission trick, a held handle or a lock file would be a simulated
/// failure rather than the production condition. So the only failure this test produces is
/// the genuine concurrent editor, and no staged output is ever read as success.
#[tokio::test]
async fn r29_concurrent_official_edit_is_refused_without_success() {
    const OFF_WORKSPACE_ID: &str = "workspace-r29-race-off";
    const SESSION_ID: &str = "session-r29-race";

    let fixture = CircuitFixture::new();
    fixture.seed(OFF_WORKSPACE_ID).await;
    assert_eq!(
        fixture.route(OFF_WORKSPACE_ID).await,
        ScopeRoute::NotRouted
    );

    let memory_root = fixture.memory_root();
    write_memory_text(&memory_root, MEMORY_FILE_NAME, R29_OLD_INDEX_TEXT);
    write_memory_text(&memory_root, MEMORY_SUMMARY_FILE_NAME, R29_OLD_SUMMARY_TEXT);
    write_memory_text(&memory_root, R29_UNKNOWN_FILE_NAME, R29_UNKNOWN_TEXT);
    prepare_memory_workspace(&memory_root)
        .await
        .expect("the fixture official memory root is preparable");
    let official_before = official_fingerprints(&memory_root);

    let consolidator = Arc::new(ScopeFenceConsolidator::new(
        fixture.paths.clone(),
        memory_root.clone(),
        official_before.clone(),
        None,
        vec![TurnScript::RewriteOfficial {
            files: vec![
                (MEMORY_FILE_NAME, R29_CONCURRENT_INDEX_TEXT),
                (R29_UNKNOWN_FILE_NAME, R29_CONCURRENT_UNKNOWN_TEXT),
            ],
        }],
    ));
    let (runner, persistence) = r29_runner(&fixture, &consolidator).await;
    let row = r29_memory_row(
        SESSION_ID,
        &fixture.workspace_root(OFF_WORKSPACE_ID),
        R29_SCOPE_A_RAW_SENTINEL,
        0,
    );
    seed_r29_memory_row(&runner, persistence.as_ref(), &row).await;

    let result = runner
        .run_once_with_config_for_tests(r29_phase2_config())
        .await
        .expect("a refused pass is an outcome, not an error");
    assert!(result.is_none(), "a refused publish is never a success");
    assert_eq!(
        consolidator.call_count(),
        1,
        "the concurrent edit happens during the model turn, not before it"
    );

    let job = r29_phase2_job(&runner).await;
    let error = job.last_error.clone().unwrap_or_default();
    assert!(
        error.contains(R29_OFFICIAL_CHANGED),
        "the job records the concurrent-official-change refusal: {error}"
    );
    assert_eq!(
        memory_bytes(&memory_root, MEMORY_FILE_NAME),
        R29_CONCURRENT_INDEX_TEXT.as_bytes(),
        "the concurrent MEMORY.md edit is preserved"
    );
    assert_eq!(
        memory_bytes(&memory_root, R29_UNKNOWN_FILE_NAME),
        R29_CONCURRENT_UNKNOWN_TEXT.as_bytes(),
        "the concurrent edit of the unknown file is preserved"
    );
    assert_eq!(
        memory_bytes(&memory_root, MEMORY_SUMMARY_FILE_NAME),
        R29_OLD_SUMMARY_TEXT.as_bytes(),
        "no staged file was published"
    );
    let mut expected_after = official_before.clone();
    expected_after.insert(
        MEMORY_FILE_NAME.to_string(),
        hex_of(R29_CONCURRENT_INDEX_TEXT.as_bytes()),
    );
    expected_after.insert(
        R29_UNKNOWN_FILE_NAME.to_string(),
        hex_of(R29_CONCURRENT_UNKNOWN_TEXT.as_bytes()),
    );
    assert_eq!(
        official_fingerprints(&memory_root),
        expected_after,
        "only the concurrent editor changed the official tree"
    );
    assert!(
        !phase2_workspace_diff_file(&memory_root).exists(),
        "a refused publish leaves no diff artifact and does not reset the baseline"
    );
    assert!(
        !runner.database().phase2_selected_for_session(SESSION_ID).await.unwrap(),
        "a refused pass leaves the selection flag as retryable evidence"
    );
    assert!(
        !raw_memories_file(&memory_root).exists(),
        "the owner-derived input of a refused pass is never published"
    );
    assert!(
        job.last_success_watermark.is_none(),
        "a refused publish records no success"
    );
}

/// AC-27: the model-facing diff filter drops derived inputs from both halves.
///
/// `phase2_workspace_diff.md` is the only diff a model reads. The stage rewrites
/// `raw_memories.md` and `rollout_summaries/**` on every pass, so both the change list and
/// the patch text must lose those paths while every other change — a model output, a skill —
/// is kept in order. This is the filter invariant the cohort test above relies on, stated
/// directly so a regression cannot hide behind an empty diff.
#[test]
fn r29_model_facing_diff_filter_drops_change_and_patch_sections() {
    let raw_change = RAW_MEMORIES_FILENAME;
    let summary_change = format!("{ROLLOUT_SUMMARIES_DIR_NAME}/old-cohort.md");
    let index_change = MEMORY_FILE_NAME;
    let skill_change = format!("{}/new-skill/SKILL.md", "skills");
    let full = MemoryWorkspaceDiff {
        changes: vec![
            MemoryWorkspaceChange {
                status: MemoryWorkspaceChangeStatus::Modified,
                path: raw_change.to_string(),
            },
            MemoryWorkspaceChange {
                status: MemoryWorkspaceChangeStatus::Deleted,
                path: summary_change.clone(),
            },
            MemoryWorkspaceChange {
                status: MemoryWorkspaceChangeStatus::Modified,
                path: index_change.to_string(),
            },
            MemoryWorkspaceChange {
                status: MemoryWorkspaceChangeStatus::Added,
                path: skill_change.clone(),
            },
        ],
        unified_diff: format!(
            concat!(
                "diff --git a/{raw} b/{raw}\n",
                "--- a/{raw}\n",
                "+++ b/{raw}\n",
                "@@ -1 +1 @@\n",
                "-R29_OLD_ON_RAW_SENTINEL\n",
                "+R29_SCOPE_A_RAW_SENTINEL\n",
                "diff --git a/{summary} b/{summary}\n",
                "deleted file mode 100644\n",
                "--- a/{summary}\n",
                "+++ /dev/null\n",
                "@@ -1 +0,0 @@\n",
                "-R29_OLD_ON_SUMMARY_SENTINEL\n",
                "diff --git a/{index} b/{index}\n",
                "--- a/{index}\n",
                "+++ b/{index}\n",
                "@@ -1 +1 @@\n",
                "-R29_OLD_INDEX_SENTINEL\n",
                "+{model}\n",
                "diff --git a/{skill} b/{skill}\n",
                "new file mode 100644\n",
                "--- /dev/null\n",
                "+++ b/{skill}\n",
                "@@ -0,0 +1 @@\n",
                "+a skill\n",
            ),
            raw = raw_change,
            summary = summary_change,
            index = index_change,
            model = R29_MODEL_INDEX_SENTINEL,
            skill = skill_change,
        ),
    };

    let filtered = filter_memory_workspace_diff(&full);

    assert_eq!(
        filtered
            .changes
            .iter()
            .map(|change| change.path.as_str())
            .collect::<Vec<_>>(),
        vec![index_change, skill_change.as_str()],
        "the change list keeps every non-derived change in its original order"
    );
    assert!(
        !filtered.unified_diff.contains(raw_change),
        "the patch text carries no raw memories section: {}",
        filtered.unified_diff
    );
    assert!(
        !filtered.unified_diff.contains(ROLLOUT_SUMMARIES_DIR_NAME),
        "the patch text carries no rollout summary section: {}",
        filtered.unified_diff
    );
    assert!(
        !filtered.unified_diff.contains(R29_OLD_ON_RAW_SENTINEL)
            && !filtered.unified_diff.contains(R29_OLD_ON_SUMMARY_SENTINEL),
        "no previous-cohort content survives the filter: {}",
        filtered.unified_diff
    );
    assert!(
        filtered
            .unified_diff
            .contains(&format!("diff --git a/{index_change} b/{index_change}"))
            && filtered
                .unified_diff
                .contains(&format!("+{R29_MODEL_INDEX_SENTINEL}")),
        "the model output section is kept: {}",
        filtered.unified_diff
    );
    assert!(
        filtered
            .unified_diff
            .contains(&format!("diff --git a/{skill_change} b/{skill_change}")),
        "the skill section is kept: {}",
        filtered.unified_diff
    );
}
