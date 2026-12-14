use crate::agentic::coordination::{get_global_coordinator, InternalAgentExecutionRequest};
use crate::agentic::memories::db::{
    MemoryDatabase, MemoryPhase2CandidateRow, MemoryPhase2ClaimOutcome, MemoryPhase2SelectionRow,
    MEMORY_PHASE2_GLOBAL_JOB_KEY,
};
use crate::agentic::memories::phase2_publish::{
    is_phase2_derived_input, Phase2PublishOutcome, Phase2ScopeWitness,
};
use crate::agentic::memories::phase2_stage::{
    Phase2Stage, Phase2StagePublishKind, Phase2StageScope,
};
use crate::agentic::memories::transcript::redact_memory_secrets;
use crate::agentic::memories::workspace::{
    remove_phase2_prompt_artifacts, reset_memory_workspace_baseline, MemoryWorkspaceDiff,
    AD_HOC_EXTENSION_NAME, AD_HOC_INSTRUCTIONS_FILE_NAME, MEMORY_EXTENSIONS_DIR_NAME,
};
use crate::agentic::persistence::PersistenceManager;
use crate::agentic::tools::{ToolPathPolicy, ToolRuntimeRestrictions};
use crate::agentic::SessionKind;
use crate::infrastructure::{get_path_manager_arc, PathManager};
use crate::service::config::get_global_config_service;
use crate::service::session::SessionMemoryMode;
use crate::service::workspace_intelligence::normalize_workspace_root_text;
use crate::service::workspace_intelligence::scoped_read::{
    legacy_observation_is_stale, LegacyScopeObservation, ScopeRoute,
};
use crate::util::errors::{OpenBitFunError, OpenBitFunResult};
use async_trait::async_trait;
use log::{debug, info, warn};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::task::JoinHandle;
use uuid::Uuid;

const PHASE2_JOB_KEY: &str = MEMORY_PHASE2_GLOBAL_JOB_KEY;

/// Stable code of a phase2 pass refused because a selected scope left the legacy
/// memory chain (D26). It travels in the job's bounded retry record and in the log.
const LEGACY_CIRCUIT_BREAK_STALE: &str = "legacy_circuit_break_stale";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Phase2RunReport {
    pub selected_count: usize,
    pub candidate_count: usize,
    pub input_watermark: i64,
    pub input_bytes: usize,
    pub duration_ms: u128,
    pub consolidation_output: String,
}

/// The one consolidation step a phase 2 pass runs.
///
/// The implementation receives the official memory root (the tree that owns the job, the
/// session and the published result) and the private stage root (the only tree the model may
/// read and write). Production always passes both; a test may pass a consolidator that
/// asserts on either.
#[async_trait]
pub(crate) trait MemoryPhase2Consolidator: Send + Sync {
    async fn consolidate(
        &self,
        official_root: &Path,
        stage_root: &Path,
        model_id: Option<String>,
    ) -> OpenBitFunResult<String>;
}

struct InternalAgentMemoryPhase2Consolidator;

#[async_trait]
impl MemoryPhase2Consolidator for InternalAgentMemoryPhase2Consolidator {
    async fn consolidate(
        &self,
        official_root: &Path,
        stage_root: &Path,
        model_id: Option<String>,
    ) -> OpenBitFunResult<String> {
        let coordinator = get_global_coordinator().ok_or_else(|| {
            OpenBitFunError::service(
                "Memory phase2 consolidation requires an initialized agent coordinator".to_string(),
            )
        })?;
        let task_description = build_phase2_user_prompt(stage_root);
        // The stage root travels as a typed context value, so it must be a UTF-8 path: a
        // lossy rendering would point the coordinator at a different directory. This is
        // validated before anything is registered, so a refused pass touches no catalog.
        stage_root_context_text(stage_root)?;
        info!(
            "Memory phase2 internal agent request prepared: official_root={}, stage_root={}, model_id={:?}, task_description=\n{}",
            official_root.display(),
            stage_root.display(),
            model_id,
            task_description
        );
        let workspace_service = crate::service::workspace::get_global_workspace_service()
            .ok_or_else(|| OpenBitFunError::service("Workspace service is unavailable"))?;
        // Only the OFFICIAL memory workspace is registered. The stage is a runtime-only
        // directory: it never enters the workspace catalog, its recents or its events, and
        // the turn's session storage stays on the official workspace.
        let workspace = workspace_service
            .track_workspace_activity(
                official_root.to_path_buf(),
                crate::service::workspace::WorkspaceCreateOptions {
                    add_to_recent: false,
                    auto_set_current: false,
                    ..Default::default()
                },
                crate::service::workspace::WorkspaceActivityMode::TouchOnly,
            )
            .await?;
        let request = build_phase2_internal_request(
            workspace.id,
            stage_root,
            model_id.clone(),
            task_description,
        )?;
        let started_at = std::time::Instant::now();
        let result = coordinator
            .execute_internal_agent(request, None, Some(20 * 60))
            .await?;
        info!(
            "Memory phase2 internal agent raw response: stage_root={}, model_id={:?}, output_bytes={}, duration_ms={}, raw_response=\n{}",
            stage_root.display(),
            model_id,
            result.text.len(),
            started_at.elapsed().as_millis(),
            redact_memory_secrets(&result.text)
        );
        Ok(result.text)
    }
}

struct Phase2HeartbeatTask {
    handle: JoinHandle<()>,
}

impl Phase2HeartbeatTask {
    fn start(db: Arc<MemoryDatabase>, ownership_token: String) -> Self {
        let handle = tokio::spawn(async move {
            loop {
                tokio::time::sleep(std::time::Duration::from_secs(30)).await;
                let now = current_unix_secs();
                match db
                    .touch_phase2_job_heartbeat(
                        PHASE2_JOB_KEY,
                        &ownership_token,
                        now,
                        phase2_lease_seconds().await.unwrap_or(60 * 60),
                    )
                    .await
                {
                    Ok(true) => {}
                    Ok(false) => {
                        warn!("Memory phase2 heartbeat stopped because ownership was lost");
                        break;
                    }
                    Err(error) => {
                        warn!("Memory phase2 heartbeat update failed: {}", error);
                    }
                }
            }
        });
        Self { handle }
    }
}

impl Drop for Phase2HeartbeatTask {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

#[derive(Clone)]
pub struct MemoryPhase2Runner {
    db: Arc<MemoryDatabase>,
    persistence: Arc<PersistenceManager>,
    memory_root: std::path::PathBuf,
    consolidator: Arc<dyn MemoryPhase2Consolidator>,
    /// Path manager every phase 2 owner lock, scope observation and stage root resolves
    /// from. It is carried explicitly so a test never reaches the developer's real root.
    paths: Arc<PathManager>,
}

impl MemoryPhase2Runner {
    pub async fn new() -> OpenBitFunResult<Self> {
        let paths = get_path_manager_arc();
        let db = Arc::new(MemoryDatabase::new(paths.clone()));
        db.initialize().await?;
        let persistence = Arc::new(PersistenceManager::new(paths.clone())?);
        Ok(Self {
            memory_root: paths.memories_root_dir(),
            db,
            persistence,
            consolidator: Arc::new(InternalAgentMemoryPhase2Consolidator),
            paths,
        })
    }

    /// Test constructor with an explicit consolidator.
    ///
    /// The database is initialized here so another test module can build a runner in one
    /// call: `paths` decides every stage root, lock and database file, and `memory_root` is
    /// the official memory tree of the fixture.
    #[cfg(test)]
    pub(crate) async fn for_tests(
        paths: Arc<PathManager>,
        memory_root: std::path::PathBuf,
        consolidator: Arc<dyn MemoryPhase2Consolidator>,
    ) -> OpenBitFunResult<Self> {
        let db = Arc::new(MemoryDatabase::new(paths.clone()));
        db.initialize().await?;
        let persistence = Arc::new(PersistenceManager::new(paths.clone())?);
        Ok(Self {
            db,
            persistence,
            memory_root,
            consolidator,
            paths,
        })
    }

    /// The official memory root this runner settles.
    #[cfg(test)]
    pub(crate) fn memory_root(&self) -> &Path {
        &self.memory_root
    }

    /// The phase 2 job store, for a test that seeds or reads job state.
    #[cfg(test)]
    pub(crate) fn database(&self) -> &Arc<MemoryDatabase> {
        &self.db
    }

    /// The path manager the pass resolves locks, scopes and stage roots from.
    #[cfg(test)]
    pub(crate) fn paths(&self) -> &Arc<PathManager> {
        &self.paths
    }

    pub async fn run_once(&self) -> OpenBitFunResult<Option<Phase2RunReport>> {
        let config = get_phase2_runtime_config().await;
        self.run_once_with_config(config).await
    }

    async fn run_once_with_config(
        &self,
        config: crate::service::config::types::GlobalConfig,
    ) -> OpenBitFunResult<Option<Phase2RunReport>> {
        let started_at = std::time::Instant::now();
        info!(
            "Memory phase2 run started: generate_memories={}, limit={}, max_unused_days={}, phase2_lease_seconds={}, phase2_success_cooldown_seconds={}, phase2_retry_delay_seconds={}, memory_root={}",
            config.memories.generate_memories,
            config.memories.max_raw_memories_for_consolidation.clamp(1, 4096),
            config.memories.max_unused_days.clamp(0, 365),
            config.memories.phase2_lease_seconds.clamp(60, 24 * 60 * 60),
            config.memories.phase2_success_cooldown_seconds.clamp(0, 7 * 24 * 60 * 60),
            config.memories.phase2_retry_delay_seconds.clamp(60, 24 * 60 * 60),
            self.memory_root.display()
        );
        if !config.memories.generate_memories {
            info!("Memory phase2 run skipped because generate_memories is disabled");
            return Ok(None);
        }

        if let Some(job) = self.db.get_phase2_job(PHASE2_JOB_KEY).await? {
            let now = current_unix_secs();
            let cooldown_until = job.success_cooldown_until_unix_secs(
                config
                    .memories
                    .phase2_success_cooldown_seconds
                    .clamp(0, 7 * 24 * 60 * 60),
            );
            if cooldown_until.is_some_and(|until| until > now) {
                info!(
                    "Memory phase2 run skipped by success cooldown: cooldown_until_unix_secs={:?}, now={}",
                    cooldown_until, now
                );
                return Ok(None);
            }
            if job.retry_at_unix_secs.is_some_and(|until| until > now) {
                info!(
                    "Memory phase2 run skipped by retry backoff: retry_after_unix_secs={:?}, now={}",
                    job.retry_at_unix_secs,
                    now
                );
                return Ok(None);
            }
        }

        let ownership_token = Uuid::new_v4().to_string();
        match self.claim_phase2_job(&ownership_token).await? {
            MemoryPhase2ClaimOutcome::Claimed => {
                info!(
                    "Memory phase2 job claimed: job_key={}, ownership_token={}",
                    PHASE2_JOB_KEY, ownership_token
                );
            }
            outcome => {
                info!("Memory phase2 job claim skipped: outcome={:?}", outcome);
                return Ok(None);
            }
        }
        let _heartbeat = Phase2HeartbeatTask::start(self.db.clone(), ownership_token.clone());

        // No official workspace preparation happens here. The official memory root receives
        // no sync, no diff write, no model turn and no baseline reset before the owner
        // publish; everything below works in a private stage.

        let limit = config
            .memories
            .max_raw_memories_for_consolidation
            .clamp(1, 4096);
        let candidate_scan_limit = 4096;
        let max_unused_days = config.memories.max_unused_days.clamp(0, 365);
        let candidate_rows = self
            .db
            .list_phase2_input_candidates(candidate_scan_limit, max_unused_days)
            .await?;
        info!(
            "Memory phase2 input candidates loaded: candidate_count={}, candidate_scan_limit={}, max_unused_days={}",
            candidate_rows.len(),
            candidate_scan_limit,
            max_unused_days
        );
        for row in &candidate_rows {
            debug!(
                "Memory phase2 input candidate: session_id={}, workspace_path={}, source_updated_at={}, usage_count={}, last_usage={:?}, selected_for_phase2={}, raw_memory_bytes={}, rollout_summary_bytes={}",
                row.session_id,
                row.workspace_path,
                row.source_updated_at_unix_secs,
                row.usage_count,
                row.last_usage_unix_secs,
                row.selected_for_phase2,
                row.raw_memory.len(),
                row.rollout_summary.len()
            );
        }
        // D26 phase2 candidate exclusion. The routes are observed once for this
        // pass, and a candidate owned by a scope that left the legacy chain is
        // excluded before it can be selected, synced into the memory workspace or
        // handed to the consolidation agent. A catalog this build cannot enumerate
        // is a refused pass, not an empty observation: assuming nothing is blocked
        // would consolidate a routed scope's rows into the legacy memory workspace.
        let path_manager = Arc::clone(&self.paths);
        let scope_roots = match observe_phase2_scope_roots(path_manager.as_ref()).await {
            Ok(roots) => roots,
            Err(reason) => {
                warn!(
                    "Memory phase2 run skipped because the workspace scope catalog could not be read: reason={}, job_key={}",
                    reason, PHASE2_JOB_KEY
                );
                return Ok(None);
            }
        };
        let loaded_candidate_count = candidate_rows.len();
        let split = partition_phase2_candidates(candidate_rows, &scope_roots);
        log_phase2_scope_partition(&split, loaded_candidate_count, scope_roots.len());
        if loaded_candidate_count > 0 && split.kept.is_empty() {
            // Every candidate belongs to a blocked scope. The pass stops before the
            // selection is persisted, so `selected_for_phase2` stays 0 on those rows as
            // retryable evidence, and the job is closed as an explicit bounded failure
            // instead of being left to its lease: the next pass retries after the
            // configured delay, and the reason is readable on the job record. No new
            // job state is invented and the consolidation agent never runs.
            let _ = self
                .complete_phase2_job_failure(
                    &ownership_token,
                    format!(
                        "{}: all candidates belong to scopes whose legacy chain is blocked (loaded_count={}, excluded_count={})",
                        LEGACY_CIRCUIT_BREAK_STALE, loaded_candidate_count, split.excluded.len()
                    ),
                )
                .await;
            warn!(
                "Memory phase2 stale: all candidates belong to scopes whose legacy chain is blocked; loaded_count={}, excluded_count={}, job_key={}",
                loaded_candidate_count,
                split.excluded.len(),
                PHASE2_JOB_KEY
            );
            return Ok(None);
        }
        let candidate_rows = split.kept;
        let has_candidate_rows = !candidate_rows.is_empty();
        if !has_candidate_rows {
            info!(
                "Memory phase2 found no stage1 candidates; checking workspace diff for extension changes: limit={}, max_unused_days={}",
                limit, max_unused_days
            );
        }

        let selected = if has_candidate_rows {
            self.select_enabled_rows(&candidate_rows, limit).await?
        } else {
            Vec::new()
        };
        info!(
            "Memory phase2 candidates selected: selected_count={}, limit={}, selected_session_ids={}",
            selected.len(),
            limit,
            selected
                .iter()
                .map(|row| row.session_id.as_str())
                .collect::<Vec<_>>()
                .join(",")
        );
        let selected_memory_rows = self.rows_to_memory_rows(&selected);
        let input_bytes = selected_memory_rows
            .iter()
            .map(|row| row.raw_memory.len() + row.rollout_summary.len())
            .sum::<usize>();
        let selected_ids = selected
            .iter()
            .map(|row| row.session_id.clone())
            .collect::<Vec<_>>();

        // The selection row is written only when this pass actually completes: a refusal or a
        // failure must leave `input_watermark`, `last_success_watermark` and the stored
        // selection untouched, so the next pass retries the same cohort instead of inheriting
        // a watermark for work that was never published.
        //
        // D26 dispatch fence. The selection above was decided from scope observations
        // earlier in this pass; re-observing their witnesses refuses a pass whose selected
        // workspace left the legacy chain in between (a route change or a generation
        // change). The refusal happens before any stage is created, before any workspace-diff
        // write and before the consolidation agent runs, and it leaves bounded retry evidence
        // in the job instead of a partial write.
        if let Some(stale) =
            find_stale_selected_scope(path_manager.as_ref(), &selected, &scope_roots).await
        {
            let _ = self
                .complete_phase2_job_failure(
                    &ownership_token,
                    format!(
                        "{}: selected scope observation changed before dispatch (observed={}/{:?}, current={}/{:?})",
                        LEGACY_CIRCUIT_BREAK_STALE,
                        stale.observed_code,
                        stale.observed_generation,
                        stale.current_code,
                        stale.current_generation
                    ),
                )
                .await;
            warn!(
                "Memory phase2 dispatch refused because the scope observation is stale: workspace_id={}, observed_reason={}, observed_generation={:?}, current_reason={}, current_generation={:?}, selected_count={}, job_key={}",
                stale.workspace_id,
                stale.observed_code,
                stale.observed_generation,
                stale.current_code,
                stale.current_generation,
                selected.len(),
                PHASE2_JOB_KEY
            );
            return Ok(None);
        }

        // The stage witnesses are the runtime-only control observations of the scopes this
        // cohort maps to. A row that maps to no observed scope keeps the partition's answer
        // and stays on the legacy chain, so it contributes no witness and no mapping is
        // invented for it.
        let (scope_witnesses, mapped_selected_count, unmapped_selected_count) =
            phase2_stage_scope_witnesses(&selected, &scope_roots);
        // The no-cohort exemption is decided here, from the cohort, and never inferred from an
        // empty witness list. True means "this pass has no selected legacy cohort that maps to
        // a known scope, so there is no witness to check"; a pass whose selected row maps to a
        // scope but cannot present its witness keeps the exemption off and the publish refuses.
        let allow_empty_scope_witness = phase2_stage_allows_empty_scope_witness(
            selected.len(),
            mapped_selected_count,
            scope_witnesses.len(),
        );
        // A pass that observed no scope at all keeps its historical log output: without a
        // catalog this build can attribute no row to a scope, so the diagnostic would only
        // describe its own absence.
        if unmapped_selected_count > 0 && !scope_roots.is_empty() {
            debug!(
                "Memory phase2 stage created without a scope witness for unmapped selected rows: unmapped_selected_count={}, reason=workspace_path_unmapped (kept on the legacy chain by the approved A mapping)",
                unmapped_selected_count
            );
        }
        info!(
            "Memory phase2 stage requested: official_root={}, selected_count={}, mapped_selected_count={}, unmapped_selected_count={}, scope_witness_count={}, allow_empty_scope_witness={}",
            self.memory_root.display(),
            selected.len(),
            mapped_selected_count,
            unmapped_selected_count,
            scope_witnesses.len(),
            allow_empty_scope_witness
        );
        let stage_scope = Phase2StageScope::new(scope_witnesses, allow_empty_scope_witness);
        let mut stage =
            match Phase2Stage::create(self.paths.as_ref(), &self.memory_root, stage_scope).await {
                Ok(stage) => stage,
                Err(error) => {
                    let _ = self
                        .complete_phase2_job_failure(&ownership_token, error.to_string())
                        .await;
                    warn!(
                        "Memory phase2 stage creation failed: official_root={}, selected_count={}, error={}",
                        self.memory_root.display(),
                        selected.len(),
                        error
                    );
                    return Err(error);
                }
            };
        info!(
            "Memory phase2 stage created: official_root={}, stage_root={}, official_file_count={}",
            self.memory_root.display(),
            stage.root().display(),
            stage.official_snapshot().file_count()
        );

        // What the stage starts from is what this pass maintains: the official model outputs
        // (`MEMORY.md`, `memory_summary.md`, `skills/**`) and every immutable input are copied
        // byte for byte, so an incremental consolidation turn edits the memory that already
        // exists instead of rebuilding it.
        //
        // Every owner-derived cohort input is different. `raw_memories.md` and
        // `rollout_summaries/**` are rewritten and pruned here on EVERY pass, including a pass
        // that selected nothing, so the stage always carries the owner's answer for the
        // CURRENT cohort and never the previous cohort's files. An empty cohort is
        // authoritative empty: the stage holds the owner's empty `raw_memories.md` marker and
        // no out-of-cohort `rollout_summaries/**`, which is exactly what the publish then
        // records as the derived snapshot. It is never "keep the previous cohort". Leaving the
        // old derived inputs in the stage would hand the model the previous cohort's rows
        // (which R29 forbids) and would make the publish of an empty cohort refuse with
        // `derived_input_changed`.
        //
        // This is the existing owner sync (`sync_phase2_workspace_inputs`) the legacy pass ran
        // on its own tree, now applied to the stage. It adds no retention rule, no TTL, no
        // migration and no re-injection path.
        if let Err(error) = stage.sync_inputs(&selected_memory_rows).await {
            stage.cleanup().await;
            let _ = self
                .complete_phase2_job_failure(&ownership_token, error.to_string())
                .await;
            warn!(
                "Memory phase2 input sync failed: stage_root={}, selected_count={}, error={}",
                stage.root().display(),
                selected_memory_rows.len(),
                error
            );
            return Err(OpenBitFunError::io(format!(
                "Failed to sync phase2 stage inputs: {}",
                error
            )));
        }
        info!(
            "Memory phase2 inputs synced: stage_root={}, selected_count={}, input_bytes={}, derived_input_count={}",
            stage.root().display(),
            selected_memory_rows.len(),
            input_bytes,
            stage.derived_snapshot().len()
        );

        let (workspace_diff, model_facing_diff) = match stage.diff().await {
            Ok(diff) => diff,
            Err(error) => {
                stage.cleanup().await;
                let _ = self
                    .complete_phase2_job_failure(&ownership_token, error.to_string())
                    .await;
                warn!(
                    "Memory phase2 stage diff failed: stage_root={}, error={}",
                    stage.root().display(),
                    error
                );
                return Err(error);
            }
        };
        info!(
            "Memory phase2 stage diff computed: stage_root={}, has_changes={}, change_count={}, model_facing_change_count={}",
            stage.root().display(),
            workspace_diff.has_changes(),
            workspace_diff.changes.len(),
            model_facing_diff.changes.len()
        );
        for change in &workspace_diff.changes {
            debug!(
                "Memory phase2 workspace diff entry: path={}, status={:?}",
                change.path, change.status
            );
        }

        // A pass with nothing for a model settles here, without a publish and without writing
        // the official tree:
        //
        // - the stage diff has no change at all, or
        // - no stage-1 cohort was selected and every change of the stage diff is an
        //   owner-derived input, i.e. nothing but the sync's own rewrite and prune above. The
        //   model never reads those paths (the model-facing diff drops them), so it has no
        //   work, and publishing them would rewrite or delete official derived inputs on a
        //   pass that writes no memory — the legacy idle pass wrote nothing there either.
        let owner_derived_only_diff = !has_candidate_rows
            && workspace_diff_only_carries_owner_derived_inputs(&workspace_diff);
        if !workspace_diff.has_changes() || owner_derived_only_diff {
            stage.cleanup().await;
            let selection = match self.persist_phase2_selection(&selected).await {
                Ok(selection) => selection,
                Err(error) => {
                    let _ = self
                        .complete_phase2_job_failure(&ownership_token, error.to_string())
                        .await;
                    return Err(error);
                }
            };
            if has_candidate_rows {
                self.confirm_phase2_job_completion(
                    self.complete_phase2_job_success(&ownership_token, &selection)
                        .await?,
                )?;
                self.db
                    .mark_phase2_candidates_selected(&selected_ids, selection.input_watermark)
                    .await?;
            } else {
                self.confirm_phase2_job_completion(
                    self.complete_phase2_job_idle(&ownership_token, &selection)
                        .await?,
                )?;
            }
            let duration_ms = started_at.elapsed().as_millis();
            info!(
                "Memory phase2 run completed without consolidatable workspace changes: candidate_count={}, selected_count={}, input_bytes={}, watermark={}, owner_derived_only={}, duration_ms={}",
                candidate_rows.len(),
                selected.len(),
                input_bytes,
                selection.input_watermark,
                owner_derived_only_diff,
                duration_ms
            );
            if !has_candidate_rows {
                return Ok(None);
            }
            return Ok(Some(Phase2RunReport {
                selected_count: selected.len(),
                candidate_count: candidate_rows.len(),
                input_watermark: selection.input_watermark,
                input_bytes,
                duration_ms,
                consolidation_output: "No memory workspace changes to consolidate.".to_string(),
            }));
        }

        // Seed-only pass: once the owner-derived inputs of the sync above are ignored, the only
        // change this pass carries is the owner's own ad hoc instructions seed, so there is no
        // work for a model. The stage is still published, because the official tree must own the
        // seed and the baseline must move with it; the owner-derived inputs recorded for the
        // current cohort travel through that same publish as owner bytes. A refusal or a failure
        // here is a bounded job failure and never a baseline reset or a success.
        if !has_candidate_rows && workspace_diff_only_seeds_ad_hoc_instructions(&workspace_diff) {
            if let Err(error) = self
                .confirm_phase2_job_ownership(&ownership_token)
                .await
            {
                stage.cleanup().await;
                return Err(error);
            }
            let outcome = stage
                .publish(self.paths.as_ref(), Phase2StagePublishKind::OwnerSeedOnly)
                .await;
            let published = match self.settle_publish_outcome(&ownership_token, &outcome).await {
                Ok(published) => published,
                Err(error) => {
                    stage.cleanup().await;
                    return Err(error);
                }
            };
            if !published {
                stage.cleanup().await;
                return Ok(None);
            }
            if let Err(error) = self.settle_published_phase2_workspace().await {
                stage.cleanup().await;
                let _ = self
                    .complete_phase2_job_failure(&ownership_token, error.to_string())
                    .await;
                warn!(
                    "Memory phase2 official workspace settlement failed after a seed-only publish: official_root={}, error={}",
                    self.memory_root.display(),
                    error
                );
                return Err(error);
            }
            stage.cleanup().await;
            let selection = match self.persist_phase2_selection(&selected).await {
                Ok(selection) => selection,
                Err(error) => {
                    let _ = self
                        .complete_phase2_job_failure(&ownership_token, error.to_string())
                        .await;
                    return Err(error);
                }
            };
            self.confirm_phase2_job_completion(
                self.complete_phase2_job_idle(&ownership_token, &selection)
                    .await?,
            )?;
            info!(
                "Memory phase2 baseline updated for seeded ad-hoc extension instructions without consolidation: official_root={}, duration_ms={}",
                self.memory_root.display(),
                started_at.elapsed().as_millis()
            );
            return Ok(None);
        }

        if let Err(error) = stage.write_model_diff(&model_facing_diff).await {
            stage.cleanup().await;
            let _ = self
                .complete_phase2_job_failure(&ownership_token, error.to_string())
                .await;
            warn!(
                "Memory phase2 stage diff write failed: stage_root={}, error={}",
                stage.root().display(),
                error
            );
            return Err(error);
        }
        info!(
            "Memory phase2 stage diff written: stage_root={}, model_facing_change_count={}",
            stage.root().display(),
            model_facing_diff.changes.len()
        );

        // The copied baseline still holds the previous cohort's bytes, so it is removed
        // before the model is pointed at the stage. A stage whose baseline cannot be removed
        // never reaches the model.
        if let Err(error) = stage.remove_stage_git_metadata().await {
            stage.cleanup().await;
            let _ = self
                .complete_phase2_job_failure(&ownership_token, error.to_string())
                .await;
            warn!(
                "Memory phase2 stage git metadata removal failed: stage_root={}, error={}",
                stage.root().display(),
                error
            );
            return Err(error);
        }

        let consolidation_output = match self.run_consolidation_agent(stage.root()).await {
            Ok(output) => output,
            Err(error) => {
                stage.cleanup().await;
                let _ = self
                    .complete_phase2_job_failure(&ownership_token, error.to_string())
                    .await;
                warn!(
                    "Memory phase2 consolidation agent failed: stage_root={}, error={}",
                    stage.root().display(),
                    error
                );
                return Err(error);
            }
        };
        info!(
            "Memory phase2 consolidation agent completed: stage_root={}, output_bytes={}",
            stage.root().display(),
            consolidation_output.len()
        );

        if let Err(error) = self
            .confirm_phase2_job_ownership(&ownership_token)
            .await
        {
            stage.cleanup().await;
            return Err(error);
        }
        let outcome = stage
            .publish(self.paths.as_ref(), Phase2StagePublishKind::ModelRun)
            .await;
        let published = match self.settle_publish_outcome(&ownership_token, &outcome).await {
            Ok(published) => published,
            Err(error) => {
                stage.cleanup().await;
                return Err(error);
            }
        };
        if !published {
            // A refused publish wrote nothing: the stage is dropped and the official tree
            // keeps its bytes, its baseline and its selection row.
            stage.cleanup().await;
            return Ok(None);
        }
        stage.cleanup().await;

        // The files are published. The baseline moves now, and only now: it is the commit
        // that makes the published tree the next pass's starting point. This is a per-file
        // publish followed by an owner baseline reset, not one transaction, so a failure here
        // records the failure and returns without rolling anything back.
        if let Err(error) = self.settle_published_phase2_workspace().await {
            let _ = self
                .complete_phase2_job_failure(&ownership_token, error.to_string())
                .await;
            warn!(
                "Memory phase2 official workspace settlement failed after publish: official_root={}, error={}",
                self.memory_root.display(),
                error
            );
            return Err(error);
        }
        info!(
            "Memory phase2 official workspace baseline reset: official_root={}",
            self.memory_root.display()
        );

        let selection = match self.persist_phase2_selection(&selected).await {
            Ok(selection) => selection,
            Err(error) => {
                let _ = self
                    .complete_phase2_job_failure(&ownership_token, error.to_string())
                    .await;
                return Err(error);
            }
        };
        self.confirm_phase2_job_completion(
            self.complete_phase2_job_success(&ownership_token, &selection)
                .await?,
        )?;
        if has_candidate_rows {
            self.db
                .mark_phase2_candidates_selected(&selected_ids, selection.input_watermark)
                .await?;
        }
        let duration_ms = started_at.elapsed().as_millis();
        info!(
            "Memory phase2 run completed: candidate_count={}, selected_count={}, input_bytes={}, watermark={}, duration_ms={}",
            candidate_rows.len(),
            selected.len(),
            input_bytes,
            selection.input_watermark,
            duration_ms
        );
        Ok(Some(Phase2RunReport {
            selected_count: selected.len(),
            candidate_count: candidate_rows.len(),
            input_watermark: selection.input_watermark,
            input_bytes,
            duration_ms,
            consolidation_output,
        }))
    }

    /// Records the selection row for a pass that is about to complete.
    async fn persist_phase2_selection(
        &self,
        selected: &[MemoryPhase2CandidateRow],
    ) -> OpenBitFunResult<MemoryPhase2SelectionRow> {
        let selection = self
            .db
            .upsert_phase2_selection(PHASE2_JOB_KEY, selected)
            .await?
            .ok_or_else(|| {
                OpenBitFunError::service(
                    "Memory phase2 selection was not persisted for a completing run".to_string(),
                )
            })?;
        info!(
            "Memory phase2 selection persisted: input_watermark={}",
            selection.input_watermark
        );
        Ok(selection)
    }

    /// Settles one publish outcome as `Ok(true)` published, `Ok(false)` refused and `Err`
    /// failed.
    ///
    /// A refusal wrote nothing and is a bounded job failure; a failure may already have
    /// published some files, so it is also a job failure but is reported to the caller as an
    /// error. Neither can ever be read as success.
    async fn settle_publish_outcome(
        &self,
        ownership_token: &str,
        outcome: &Phase2PublishOutcome,
    ) -> OpenBitFunResult<bool> {
        match outcome {
            Phase2PublishOutcome::Published {
                written,
                deleted,
                skipped,
            } => {
                info!(
                    "Memory phase2 stage published: written={}, deleted={}, skipped={}",
                    written.len(),
                    deleted.len(),
                    skipped.len()
                );
                Ok(true)
            }
            Phase2PublishOutcome::Refused { code, detail } => {
                let _ = self
                    .complete_phase2_job_failure(
                        ownership_token,
                        format!("phase2_publish_refused: {code}: {detail}"),
                    )
                    .await;
                warn!(
                    "Memory phase2 stage publish refused: code={}, detail={}, official_root={}",
                    code,
                    detail,
                    self.memory_root.display()
                );
                Ok(false)
            }
            Phase2PublishOutcome::Failed {
                code,
                detail,
                written,
                deleted,
            } => {
                let _ = self
                    .complete_phase2_job_failure(
                        ownership_token,
                        format!("phase2_publish_failed: {code}: {detail}"),
                    )
                    .await;
                warn!(
                    "Memory phase2 stage publish failed: code={}, detail={}, written={}, deleted={}, official_root={}",
                    code,
                    detail,
                    written,
                    deleted,
                    self.memory_root.display()
                );
                Err(OpenBitFunError::service(format!(
                    "Memory phase2 stage publish failed: code={code}, detail={detail}"
                )))
            }
        }
    }

    /// Removes the phase 2 artifacts of an older install and moves the official baseline onto
    /// the published tree.
    ///
    /// This is the one step that writes the official memory workspace outside the publish
    /// itself, and it runs only after a `Published` outcome. It never rolls a published file
    /// back: a failure here is reported so the next pass retries against the tree that is
    /// actually on disk.
    async fn settle_published_phase2_workspace(&self) -> OpenBitFunResult<()> {
        self.prune_prompt_artifacts().await?;
        reset_memory_workspace_baseline(&self.memory_root).await
    }

    #[cfg(test)]
    pub(crate) async fn run_once_with_config_for_tests(
        &self,
        config: crate::service::config::types::GlobalConfig,
    ) -> OpenBitFunResult<Option<Phase2RunReport>> {
        self.run_once_with_config(config).await
    }

    async fn select_enabled_rows(
        &self,
        rows: &[MemoryPhase2CandidateRow],
        limit: usize,
    ) -> OpenBitFunResult<Vec<MemoryPhase2CandidateRow>> {
        let mut selected = Vec::new();
        for row in rows {
            if selected.len() >= limit {
                break;
            }
            if self.phase2_row_memory_enabled(row).await? {
                selected.push(row.clone());
            }
        }
        Ok(selected)
    }

    async fn phase2_row_memory_enabled(
        &self,
        row: &MemoryPhase2CandidateRow,
    ) -> OpenBitFunResult<bool> {
        let metadata = self
            .persistence
            .load_session_metadata(std::path::Path::new(&row.workspace_path), &row.session_id)
            .await?;
        Ok(metadata
            .map(|metadata| metadata.memory_mode == SessionMemoryMode::Enabled)
            .unwrap_or(false))
    }

    fn rows_to_memory_rows(
        &self,
        rows: &[MemoryPhase2CandidateRow],
    ) -> Vec<crate::agentic::memories::db::MemoryRow> {
        rows.iter()
            .map(|row| crate::agentic::memories::db::MemoryRow {
                session_id: row.session_id.clone(),
                workspace_path: row.workspace_path.clone(),
                rollout_path: row.rollout_path.clone(),
                source_updated_at_unix_secs: row.source_updated_at_unix_secs,
                raw_memory: row.raw_memory.clone(),
                rollout_summary: row.rollout_summary.clone(),
                rollout_slug: row.rollout_slug.clone(),
                generated_at_unix_secs: row.generated_at_unix_secs,
                usage_count: row.usage_count,
                last_usage_unix_secs: row.last_usage_unix_secs,
                selected_for_phase2: row.selected_for_phase2,
                selected_for_phase2_source_updated_at: row.selected_for_phase2_source_updated_at,
            })
            .collect()
    }

    pub async fn claim_phase2_job(
        &self,
        ownership_token: &str,
    ) -> OpenBitFunResult<MemoryPhase2ClaimOutcome> {
        let job = self.db.get_phase2_job(PHASE2_JOB_KEY).await?;
        let input_watermark = job
            .as_ref()
            .and_then(|row| row.input_watermark)
            .unwrap_or_default();
        self.db
            .claim_phase2_job(
                PHASE2_JOB_KEY,
                ownership_token,
                input_watermark,
                phase2_lease_seconds().await?,
            )
            .await
    }

    pub async fn complete_phase2_job_success(
        &self,
        ownership_token: &str,
        selection: &crate::agentic::memories::db::MemoryPhase2SelectionRow,
    ) -> OpenBitFunResult<bool> {
        self.db
            .complete_phase2_job_success(PHASE2_JOB_KEY, ownership_token, selection.input_watermark)
            .await
    }

    pub async fn complete_phase2_job_idle(
        &self,
        ownership_token: &str,
        selection: &crate::agentic::memories::db::MemoryPhase2SelectionRow,
    ) -> OpenBitFunResult<bool> {
        self.db
            .complete_phase2_job_idle(PHASE2_JOB_KEY, ownership_token, selection.input_watermark)
            .await
    }

    pub async fn complete_phase2_job_failure(
        &self,
        ownership_token: &str,
        error: String,
    ) -> OpenBitFunResult<bool> {
        self.db
            .complete_phase2_job_failure(
                PHASE2_JOB_KEY,
                ownership_token,
                current_unix_secs() + phase2_retry_delay_seconds().await?,
                error,
            )
            .await
    }

    /// Runs the consolidation model against one private stage.
    ///
    /// The official root is passed too, but only so the consolidator can register the
    /// official memory workspace: the model's workspace, its tool roots and `{MEMORY_ROOT}`
    /// are the stage.
    async fn run_consolidation_agent(&self, stage_root: &Path) -> OpenBitFunResult<String> {
        let Ok(config_service) = get_global_config_service().await else {
            return self
                .consolidator
                .consolidate(&self.memory_root, stage_root, None)
                .await;
        };
        let config: crate::service::config::types::GlobalConfig =
            config_service.get_config(None).await.map_err(|error| {
                OpenBitFunError::service(format!("Failed to load config: {}", error))
            })?;
        let model_id = Some(select_phase2_model_id(&config)?);
        info!(
            "Memory phase2 internal agent starting: model_id={:?}, official_root={}, stage_root={}",
            model_id,
            self.memory_root.display(),
            stage_root.display()
        );
        let output = self
            .consolidator
            .consolidate(&self.memory_root, stage_root, model_id.clone())
            .await?;
        info!(
            "Memory phase2 internal agent completed: model_id={:?}, output_bytes={}",
            model_id,
            output.len()
        );
        Ok(output)
    }

    /// Removes the phase 2 prompt artifacts an older install left in the official root.
    async fn prune_prompt_artifacts(&self) -> OpenBitFunResult<()> {
        remove_phase2_prompt_artifacts(&self.memory_root).await
    }

    async fn confirm_phase2_job_ownership(&self, ownership_token: &str) -> OpenBitFunResult<()> {
        let job = self.db.get_phase2_job(PHASE2_JOB_KEY).await?;
        if job.as_ref().and_then(|row| row.ownership_token.as_deref()) == Some(ownership_token) {
            self.db
                .touch_phase2_job_heartbeat(
                    PHASE2_JOB_KEY,
                    ownership_token,
                    current_unix_secs(),
                    phase2_lease_seconds().await?,
                )
                .await?
                .then_some(())
                .ok_or_else(|| {
                    OpenBitFunError::service(
                        "Lost memory phase2 job ownership before resetting workspace baseline"
                            .to_string(),
                    )
                })?;
            return Ok(());
        }

        Err(OpenBitFunError::service(
            "Lost memory phase2 job ownership before resetting workspace baseline".to_string(),
        ))
    }

    fn confirm_phase2_job_completion(&self, completed: bool) -> OpenBitFunResult<()> {
        if completed {
            Ok(())
        } else {
            Err(OpenBitFunError::service(
                "Lost memory phase2 job ownership before completing run".to_string(),
            ))
        }
    }
}

fn memory_phase2_tool_restrictions(memory_root: &std::path::Path) -> ToolRuntimeRestrictions {
    let allowed_tool_names = [
        "Read",
        "Grep",
        "Glob",
        "LS",
        "GetFileDiff",
        "GetToolSpec",
        "Write",
        "Edit",
        "Delete",
    ]
    .into_iter()
    .map(str::to_string)
    .collect::<BTreeSet<_>>();
    let denied_tool_messages = BTreeMap::from([(
        "Task".to_string(),
        "Recursive memory consolidation delegation is blocked. Use direct memory workspace tools only."
            .to_string(),
    )]);
    let root = memory_root.to_string_lossy().to_string();
    ToolRuntimeRestrictions {
        allowed_tool_names,
        denied_tool_names: BTreeSet::from(["Task".to_string()]),
        denied_tool_messages,
        path_policy: ToolPathPolicy {
            read_roots: vec![root.clone()],
            write_roots: vec![root.clone()],
            edit_roots: vec![root.clone()],
            delete_roots: vec![root],
        },
        miniapp_context_scope: None,
    }
}

/// The relative path of the ad hoc instructions file the memory owner seeds.
fn ad_hoc_instructions_change_path() -> String {
    format!(
        "{}/{}/{}",
        MEMORY_EXTENSIONS_DIR_NAME, AD_HOC_EXTENSION_NAME, AD_HOC_INSTRUCTIONS_FILE_NAME
    )
}

/// True when every change of `diff` is an owner-derived input.
///
/// `raw_memories.md` and `rollout_summaries/**` are rewritten and pruned by the pass itself on
/// every pass, so they appear in the stage diff even when the tree changed in no other way. A
/// diff made of nothing else has no work for a model: the model-facing diff drops these paths
/// from both halves, so the turn would read an empty change set.
fn workspace_diff_only_carries_owner_derived_inputs(diff: &MemoryWorkspaceDiff) -> bool {
    diff.has_changes()
        && diff
            .changes
            .iter()
            .all(|change| is_phase2_derived_input(&change.path))
}

/// True when the only non-derived change of `diff` is the owner's own ad hoc instructions seed.
///
/// Only the owner-derived inputs are ignored by this decision, because the pass writes them
/// itself on every pass. Every other change — a hand-written note, an unknown file, a model
/// output — keeps the pass on the model path, since that is the work a phase 2 turn exists to
/// consolidate. At least one non-derived change must be present, so a diff made of owner-derived
/// inputs only is not a seed-only pass (see [`workspace_diff_only_carries_owner_derived_inputs`]).
fn workspace_diff_only_seeds_ad_hoc_instructions(diff: &MemoryWorkspaceDiff) -> bool {
    let instructions_path = ad_hoc_instructions_change_path();
    let mut seeds_instructions = false;
    for change in diff
        .changes
        .iter()
        .filter(|change| !is_phase2_derived_input(&change.path))
    {
        if change.path != instructions_path {
            return false;
        }
        seeds_instructions = true;
    }
    seeds_instructions
}

/// The runtime-only scope fence one phase 2 stage publishes under, plus how the selected
/// cohort mapped onto the observed scopes.
///
/// A selected row maps to a scope through [`observed_root_for`], the one comparison rule the
/// candidate partition and the dispatch fence already share. A mapped row contributes one
/// witness per workspace, in ascending workspace id order, which is also the order the
/// publish primitive takes the owner locks in.
///
/// A row this pass cannot attribute to exactly one observed scope contributes no witness.
/// That is not a gap: the partition kept it on the legacy chain on purpose under the
/// approved A mapping, so the pass publishes with no witness for it and the count is
/// reported as the existing `workspace_path_unmapped` diagnostic. No mapping is invented
/// here, and an ambiguous duplicate catalog root counts as unmapped like any other
/// unattributable path.
fn phase2_stage_scope_witnesses(
    selected: &[MemoryPhase2CandidateRow],
    observed_roots: &[ObservedScopeRoot],
) -> (Vec<Phase2ScopeWitness>, usize, usize) {
    let mut unmapped = 0usize;
    let mut mapped = 0usize;
    let mut witnesses: BTreeMap<String, Phase2ScopeWitness> = BTreeMap::new();
    for row in selected {
        match observed_root_for(&row.workspace_path, observed_roots) {
            Some(observed) => {
                mapped += 1;
                witnesses
                    .entry(observed.workspace_id.clone())
                    .or_insert_with(|| {
                        Phase2ScopeWitness::new(
                            observed.workspace_id.clone(),
                            observed.observation.clone(),
                        )
                    });
            }
            None => unmapped += 1,
        }
    }
    (witnesses.into_values().collect(), mapped, unmapped)
}

/// Whether a pass may publish without a scope witness.
///
/// The publish request's `allow_empty_scope_witness` is true only for a pass that has no
/// selected legacy input cohort that maps to a known scope:
///
/// - no selected rows at all, or
/// - every selected row unmapped under the approved A mapping, which keeps those rows on the
///   legacy chain and gives the publish nothing to fence.
///
/// It is never derived from "the witness list happens to be empty". A pass with a mapped
/// selected row must present that scope's witness; if it cannot, the exemption stays `false`
/// and the publish refuses, instead of writing a scope the pass cannot fence.
fn phase2_stage_allows_empty_scope_witness(
    selected_count: usize,
    mapped_selected_count: usize,
    witness_count: usize,
) -> bool {
    let no_mapped_cohort = selected_count == 0 || mapped_selected_count == 0;
    no_mapped_cohort && witness_count == 0
}

pub fn current_unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or_default()
}

async fn phase2_retry_delay_seconds() -> OpenBitFunResult<i64> {
    let config = get_phase2_runtime_config().await;
    Ok(config
        .memories
        .phase2_retry_delay_seconds
        .clamp(60, 24 * 60 * 60))
}

async fn phase2_lease_seconds() -> OpenBitFunResult<i64> {
    let config = get_phase2_runtime_config().await;
    Ok(config.memories.phase2_lease_seconds.clamp(60, 24 * 60 * 60))
}

fn select_phase2_model_id(
    config: &crate::service::config::types::GlobalConfig,
) -> OpenBitFunResult<String> {
    let ai = &config.ai;
    let model_ref = config.memories.consolidation_model.as_deref().or(config
        .ai
        .default_models
        .primary
        .as_deref());

    model_ref
        .and_then(|model_ref| ai.resolve_model_selection(model_ref))
        .or_else(|| ai.first_enabled_model_id())
        .ok_or_else(|| {
            OpenBitFunError::service("No enabled model available for memory phase2".to_string())
        })
}

fn build_phase2_user_prompt(stage_root: &std::path::Path) -> String {
    format!(
        "Consolidate the workspace at:\n{}\n\nFocus on the selected stage-1 memories in raw_memories.md and the rollout_summaries directory. Return a concise markdown result.",
        stage_root.display()
    )
}

/// Renders the stage root as the typed context value the coordinator requires.
///
/// A lossy rendering would point the coordinator at a different directory than the stage this
/// pass created, so a stage root that is not a UTF-8 path is a validation error instead.
fn stage_root_context_text(stage_root: &std::path::Path) -> OpenBitFunResult<&str> {
    stage_root.to_str().ok_or_else(|| {
        OpenBitFunError::Validation(format!(
            "The memory phase2 stage root is not a UTF-8 path: {}",
            stage_root.display()
        ))
    })
}

/// Builds the internal agent request one phase 2 consolidation turn runs under.
///
/// Pure: the caller resolves the official workspace id and the task description, and everything
/// else is derived here, so the request a consolidation turn runs under can be asserted without
/// starting a coordinator or reading global configuration.
///
/// The coordinator requires `INTERNAL_WORKSPACE_ROOT_CONTEXT_KEY` for a `MemoryPhase2` turn and
/// rebinds the execution root, the tool path policy and `{MEMORY_ROOT}` to the stage, so the
/// model can neither read nor write the official memory root. The session, its storage and its
/// events stay on the official workspace through `workspace_id`.
fn build_phase2_internal_request(
    workspace_id: String,
    stage_root: &std::path::Path,
    model_id: Option<String>,
    task_description: String,
) -> OpenBitFunResult<InternalAgentExecutionRequest> {
    let stage_root_text = stage_root_context_text(stage_root)?;
    Ok(InternalAgentExecutionRequest {
        task_description,
        agent_type: "MemoryPhase2".to_string(),
        session_name: "Memory Phase 2 Consolidation".to_string(),
        workspace_id,
        model_id,
        created_by: Some("memory-phase2".to_string()),
        context: HashMap::from([(
            crate::agentic::coordination::coordinator::INTERNAL_WORKSPACE_ROOT_CONTEXT_KEY
                .to_string(),
            stage_root_text.to_string(),
        )]),
        delegation_policy: openbitfun_runtime_ports::DelegationPolicy::top_level().spawn_child(),
        runtime_tool_restrictions: memory_phase2_tool_restrictions(stage_root),
        session_kind: SessionKind::EphemeralChild,
        emit_lifecycle_events: false,
    })
}

async fn get_phase2_runtime_config() -> crate::service::config::types::GlobalConfig {
    match get_global_config_service().await {
        Ok(service) => service.get_config(None).await.unwrap_or_default(),
        Err(_) => crate::service::config::types::GlobalConfig::default(),
    }
}

/// One eligible catalog workspace with the memory scope route observed for it.
///
/// `root` is the catalog owner's normalized rendering of the persisted workspace
/// root, kept verbatim: it is compared against a stored candidate's
/// `workspace_path` through [`observed_root_for`] and is never used as an IO path.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ObservedScopeRoot {
    workspace_id: String,
    root: String,
    /// Routing answer for the candidate partition only. It is projected from
    /// `observation` and must not be used as a generation fence: a `NotRouted` route
    /// is identical at every OFF generation.
    route: ScopeRoute,
    /// Runtime-only observation witness captured together with the route (D26).
    /// It keeps the control generation (or the proved absence of control evidence)
    /// that the route drops, so the dispatch fence can reject a scope that switched
    /// on and back off while the pass ran.
    observation: LegacyScopeObservation,
}

/// The observed scope root one stored candidate path belongs to, if this pass can
/// name it.
///
/// This is the one comparison rule of the phase2 fence, and both sides are rendered
/// by the same lexical owner before they meet: a stored candidate carries the native
/// `WorkspaceInfo.root_path` spelling (`D:\repo` on Windows) while a catalog root
/// carries the unified spelling (`D:/repo`), so comparing the raw strings would leave
/// every real Windows candidate unmapped and the fence inert. The stored text goes
/// through [`normalize_workspace_root_text`] and the observed root is already in that
/// form.
///
/// It stays a strict, exact comparison otherwise: no case folding and no inference from a
/// neighbouring path. Three outcomes exist, and only one of them names a scope:
///
/// - exactly one observed root equals the normalized text: that scope is the answer;
/// - no observed root equals it, including a stored text that cannot be normalized at
///   all: `None`, and the caller keeps the row and counts it as unmapped;
/// - more than one observed root equals it: also `None`. The catalog owner keys its
///   registry by workspace id and never rejects two records that share a root, so one
///   persisted path can name two live scopes (the same folder opened under two ids, or a
///   worktree record beside the parent at the same path). Whichever record the catalog
///   renders first is not evidence of ownership, so the approved mapping treats the
///   ambiguous path as unmapped — kept on the legacy chain and counted — instead of
///   deciding the row by catalog order. Counting every match makes that answer
///   independent of the order the catalog observes.
fn observed_root_for<'a>(
    stored_path: &str,
    observed_roots: &'a [ObservedScopeRoot],
) -> Option<&'a ObservedScopeRoot> {
    let normalized = normalize_workspace_root_text(stored_path)?;
    let mut matches = observed_roots
        .iter()
        .filter(|observed| observed.root == normalized);
    let observed = matches.next()?;
    if matches.next().is_some() {
        return None;
    }
    Some(observed)
}

/// One candidate row a phase2 pass must not consolidate.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ExcludedPhase2Candidate {
    session_id: String,
    workspace_id: String,
    reason: &'static str,
}

/// How one phase2 candidate list splits against the observed scope routes.
///
/// `kept` preserves the input order exactly, so an OFF-only list is unchanged.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Phase2CandidateSplit {
    kept: Vec<MemoryPhase2CandidateRow>,
    excluded: Vec<ExcludedPhase2Candidate>,
    /// Rows whose stored `workspace_path` this pass cannot attribute to exactly one
    /// observed catalog root.
    ///
    /// Both ways a row becomes unattributable are counted here: no observed root matches
    /// the stored path at all, or two observed roots render it identically. They are kept,
    /// not excluded, because the approved A mapping excludes only what it can prove and
    /// never decides such a row by catalogue order (see `partition_phase2_candidates`).
    unmapped: usize,
}

/// Splits phase2 candidates into the rows this pass may consolidate and the rows a
/// routed scope owns (D26).
///
/// The decision is a pure function of the stored `workspace_path`, the observed
/// catalog roots and the routes observed for them, so it can be tested without a
/// database, a filesystem or a clock:
///
/// - a candidate whose stored path names one observed catalog root whose route blocks
///   the legacy chain is excluded, and the reason it was excluded is kept for the log;
/// - a candidate whose stored path names one observed catalog root that keeps the
///   legacy chain is kept, which is every OFF and never-switched workspace;
/// - a candidate whose stored path cannot be attributed to exactly one observed root —
///   no root matches it, the text cannot be rendered as an absolute root at all, or two
///   observed roots render it identically — is kept and counted as unmapped.
///
/// The mapping is [`observed_root_for`], the one comparison rule shared with the
/// dispatch fence.
///
/// The unmapped rule is the approved A mapping, not an open question: the legacy rows
/// carry a workspace path and nothing else, so a stored path that this host cannot pin
/// to exactly one live `(workspace_id, root_path)` record — a relocated workspace, a
/// workspace this host no longer lists, a path outside every observed root, or a path
/// two live records render identically — is kept on the legacy chain and counted with
/// the existing `workspace_path_unmapped` diagnostic. This fence excludes only what it
/// can prove and never guesses, and the duplicate-root case is decided by counting every
/// match rather than by the order the catalog renders, so the split is order-independent.
fn partition_phase2_candidates(
    rows: Vec<MemoryPhase2CandidateRow>,
    observed_roots: &[ObservedScopeRoot],
) -> Phase2CandidateSplit {
    let mut split = Phase2CandidateSplit {
        kept: Vec::with_capacity(rows.len()),
        ..Default::default()
    };
    for row in rows {
        match observed_root_for(&row.workspace_path, observed_roots) {
            Some(observed) if observed.route.blocks_legacy_chain() => {
                split.excluded.push(ExcludedPhase2Candidate {
                    session_id: row.session_id,
                    workspace_id: observed.workspace_id.clone(),
                    reason: observed.route.diagnostic_code(),
                });
            }
            Some(_) => split.kept.push(row),
            None => {
                split.unmapped += 1;
                split.kept.push(row);
            }
        }
    }
    split
}

/// Reads the eligible catalog workspaces of this host as `(workspace id, root
/// rendering)` pairs.
///
/// A catalog that cannot be enumerated is an error, never an empty observation: an
/// empty observation would claim that no candidate belongs to a blocked scope.
///
/// A build without the workspace-intelligence host cannot read a scope route at all,
/// so it observes no workspace: no candidate can be shown to belong to a blocked
/// scope and the phase2 pass keeps today's behavior byte for byte. That build cannot
/// read scoped content either, so no scope of it can be routed to the new path.
#[cfg(all(feature = "workspace-intelligence-host", feature = "agent-runtime"))]
async fn read_observed_workspaces(
    paths: &PathManager,
) -> Result<Vec<(String, String)>, &'static str> {
    use crate::service::workspace_intelligence::catalog_readonly::read_persisted_catalog;

    let catalog = read_persisted_catalog(paths)
        .await
        .map_err(|error| error.code())?;
    Ok(catalog
        .eligible()
        .map(|workspace| (workspace.id().to_owned(), workspace.root().to_owned()))
        .collect())
}

#[cfg(not(all(feature = "workspace-intelligence-host", feature = "agent-runtime")))]
async fn read_observed_workspaces(
    _paths: &PathManager,
) -> Result<Vec<(String, String)>, &'static str> {
    Ok(Vec::new())
}

/// Reads the eligible catalog workspaces of this host and the memory scope route plus
/// runtime observation witness of each one, once per phase2 pass (D26).
///
/// The route and the witness come from one control observation, so the candidate
/// partition and the dispatch fence cannot describe two different states of a scope.
async fn observe_phase2_scope_roots(
    paths: &PathManager,
) -> Result<Vec<ObservedScopeRoot>, &'static str> {
    let mut observed = Vec::new();
    for (workspace_id, root) in read_observed_workspaces(paths).await? {
        // The catalog owner already renders this root through the same lexical rule,
        // so this is idempotent. It is done anyway because both sides of the candidate
        // comparison must be one form: a root that cannot be rendered is observed as
        // no scope at all, which keeps its rows on the legacy chain instead of
        // excluding them on a guess.
        let Some(root) = normalize_workspace_root_text(&root) else {
            debug!(
                "Memory phase2 scope observation skipped an unrenderable workspace root: workspace_id={}, reason=root_not_renderable",
                workspace_id
            );
            continue;
        };
        let observation = super::service::observe_workspace_scope(paths, &workspace_id).await;
        let route = ScopeRoute::from_evidence(observation.evidence());
        observed.push(ObservedScopeRoot {
            workspace_id,
            root,
            route,
            observation,
        });
    }
    Ok(observed)
}

/// Logs how one candidate list split against the observed scope routes.
///
/// A pass that observed no scope keeps its historical log output: a build without the
/// workspace-intelligence host, and a host whose catalog holds no eligible workspace,
/// can attribute no candidate to a scope, so this fence excluded nothing and the new
/// diagnostic would only describe its own absence.
fn log_phase2_scope_partition(
    split: &Phase2CandidateSplit,
    loaded_count: usize,
    observed_scope_count: usize,
) {
    if observed_scope_count == 0 || (split.excluded.is_empty() && split.unmapped == 0) {
        return;
    }
    info!(
        "Memory phase2 scope exclusion applied: loaded_count={}, kept_count={}, excluded_count={}, unmapped_count={}",
        loaded_count,
        split.kept.len(),
        split.excluded.len(),
        split.unmapped
    );
    for excluded in &split.excluded {
        debug!(
            "Memory phase2 candidate excluded because its scope blocks the legacy memory chain: session_id={}, workspace_id={}, reason={}",
            excluded.session_id, excluded.workspace_id, excluded.reason
        );
    }
    if split.unmapped > 0 {
        debug!(
            "Memory phase2 candidates kept without a mapped scope route: unmapped_count={}, reason=workspace_path_unmapped (kept on the legacy chain by the approved A mapping)",
            split.unmapped
        );
    }
}

/// One selected candidate whose workspace scope left the legacy chain between the
/// candidate split and the dispatch (D26).
#[derive(Debug, Clone, PartialEq, Eq)]
struct StaleSelectedScope {
    workspace_id: String,
    observed_code: &'static str,
    current_code: &'static str,
    observed_generation: Option<u64>,
    current_generation: Option<u64>,
}

/// Finds the first selected candidate whose workspace scope is stale for a legacy
/// dispatch.
///
/// The witness is observed again for every selected workspace, and the same predicate
/// the phase1 commit uses decides staleness, so a route change, a generation change
/// and an OFF -> ON -> OFF sequence are all refused. A selected candidate whose stored
/// path cannot be attributed to exactly one observed root (by the same
/// [`observed_root_for`] rule the candidate partition uses) cannot be re-resolved and is
/// skipped for the same reason it was kept: the approved A mapping keeps it on the legacy
/// chain, and this fence does not guess which scope would own it.
async fn find_stale_selected_scope(
    paths: &PathManager,
    selected: &[MemoryPhase2CandidateRow],
    observed_roots: &[ObservedScopeRoot],
) -> Option<StaleSelectedScope> {
    for row in selected {
        let Some(observed) = observed_root_for(&row.workspace_path, observed_roots) else {
            continue;
        };
        let current = super::service::observe_workspace_scope(paths, &observed.workspace_id).await;
        if legacy_observation_is_stale(Some(&observed.observation), Some(&current)) {
            return Some(StaleSelectedScope {
                workspace_id: observed.workspace_id.clone(),
                observed_code: observed.observation.diagnostic_code(),
                current_code: current.diagnostic_code(),
                observed_generation: observed.observation.generation(),
                current_generation: current.generation(),
            });
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agentic::memories::db::{MemoryDatabase, MemoryRow};
    use crate::agentic::memories::workspace::{
        MemoryWorkspaceChange, MemoryWorkspaceChangeStatus, MEMORY_FILE_NAME,
        RAW_MEMORIES_FILENAME,
    };
    use crate::agentic::persistence::PersistenceManager;
    use crate::infrastructure::app_paths::PathManager;
    use crate::service::config::types::GlobalConfig;
    use crate::service::session::{SessionMemoryMode, SessionMetadata};
    use std::sync::Arc;
    use tempfile::tempdir;

    fn phase2_enabled_test_config() -> GlobalConfig {
        let mut config = GlobalConfig::default();
        config.memories.generate_memories = true;
        config
    }

    async fn save_memory_row_metadata(
        persistence: &PersistenceManager,
        row: &MemoryRow,
        mode: SessionMemoryMode,
    ) {
        let mut metadata = SessionMetadata::new(
            row.session_id.clone(),
            format!("name {}", row.session_id),
            "code".to_string(),
            "model".to_string(),
        );
        metadata.memory_mode = mode;
        metadata.turn_count = 3;
        metadata.workspace_path = Some(row.workspace_path.clone());
        persistence
            .save_session_metadata(std::path::Path::new(&row.workspace_path), &metadata)
            .await
            .expect("metadata should save");
    }

    fn test_memory_row(
        session_id: &str,
        workspace_path: String,
        raw_memory: &str,
        usage_count: i64,
        last_usage_unix_secs: Option<i64>,
        source_updated_at_unix_secs: i64,
    ) -> MemoryRow {
        MemoryRow {
            session_id: session_id.to_string(),
            rollout_path: format!("{workspace_path}/sessions/{session_id}"),
            workspace_path,
            source_updated_at_unix_secs,
            raw_memory: raw_memory.to_string(),
            rollout_summary: format!("summary {session_id}"),
            rollout_slug: Some(format!("slug-{session_id}")),
            generated_at_unix_secs: source_updated_at_unix_secs + 1,
            usage_count,
            last_usage_unix_secs,
            selected_for_phase2: 0,
            selected_for_phase2_source_updated_at: None,
        }
    }

    #[test]
    fn memory_phase2_tool_restrictions_allow_only_workspace_file_tools() {
        let root = std::path::PathBuf::from("E:/memory-root");
        let restrictions = memory_phase2_tool_restrictions(&root);

        assert!(restrictions.is_tool_allowed("Read"));
        assert!(restrictions.is_tool_allowed("Write"));
        assert!(restrictions.is_tool_allowed("Edit"));
        assert!(!restrictions.is_tool_allowed("Task"));
        assert!(!restrictions.is_tool_allowed("WebFetch"));
        assert_eq!(
            restrictions.path_policy.read_roots,
            vec![root.to_string_lossy().to_string()]
        );
        assert_eq!(
            restrictions.path_policy.write_roots,
            vec![root.to_string_lossy().to_string()]
        );
        assert_eq!(
            restrictions.path_policy.edit_roots,
            vec![root.to_string_lossy().to_string()]
        );
        assert_eq!(
            restrictions.path_policy.delete_roots,
            vec![root.to_string_lossy().to_string()]
        );
    }

    /// R29 LP8: the internal request one consolidation turn runs under is confined to the stage
    /// while the session stays on the official workspace.
    ///
    /// This asserts the request the coordinator receives, without starting a coordinator or
    /// reading global configuration: the official workspace only ever appears as
    /// `workspace_id`, and every path root the turn may touch is the stage.
    #[test]
    fn phase2_internal_request_confines_the_turn_to_the_stage() {
        let official_workspace_id = "workspace-official";
        let stage_root = std::path::PathBuf::from("E:/openbitfun/temp/memory-phase2/mp2-test");
        let task_description = "consolidate the stage".to_string();

        let request = build_phase2_internal_request(
            official_workspace_id.to_string(),
            &stage_root,
            Some("model-for-test".to_string()),
            task_description.clone(),
        )
        .expect("the internal request is built");

        assert_eq!(request.agent_type, "MemoryPhase2");
        assert_eq!(request.workspace_id, official_workspace_id);
        assert_eq!(request.session_kind, SessionKind::EphemeralChild);
        assert_eq!(request.task_description, task_description);
        assert_eq!(
            request.context.get(
                crate::agentic::coordination::coordinator::INTERNAL_WORKSPACE_ROOT_CONTEXT_KEY
            ),
            Some(&stage_root.to_string_lossy().to_string()),
            "the coordinator is pointed at the stage, never at the official root"
        );

        let stage_text = stage_root.to_string_lossy().to_string();
        let path_policy = &request.runtime_tool_restrictions.path_policy;
        assert_eq!(path_policy.read_roots, vec![stage_text.clone()]);
        assert_eq!(path_policy.write_roots, vec![stage_text.clone()]);
        assert_eq!(path_policy.edit_roots, vec![stage_text.clone()]);
        assert_eq!(path_policy.delete_roots, vec![stage_text]);
        assert_eq!(
            request.runtime_tool_restrictions,
            memory_phase2_tool_restrictions(&stage_root),
            "the request carries the unchanged memory phase2 restrictions"
        );
    }

    /// R29 LP8: the no-cohort exemption of a stage publish is decided from the selected
    /// cohort, never from an empty witness list.
    #[test]
    fn phase2_stage_empty_scope_witness_exemption_needs_an_unmapped_cohort() {
        // No selected rows at all: nothing to fence.
        assert!(phase2_stage_allows_empty_scope_witness(0, 0, 0));
        // Every selected row unmapped under the approved A mapping: still nothing to fence.
        assert!(phase2_stage_allows_empty_scope_witness(2, 0, 0));
        // A mapped selected row must present its scope's witness.
        assert!(!phase2_stage_allows_empty_scope_witness(1, 1, 1));
        // A mapped selected row with no witness is a missing fence, not an exemption.
        assert!(!phase2_stage_allows_empty_scope_witness(1, 1, 0));
        // Two rows of one workspace contribute one witness; neither row is exempt.
        assert!(!phase2_stage_allows_empty_scope_witness(2, 2, 1));
    }

    /// R29: the no-cohort decision ignores the owner-derived inputs and nothing else.
    ///
    /// The pass writes `raw_memories.md` and prunes `rollout_summaries/**` itself on every pass,
    /// so those paths are present in the stage diff even when the tree changed in no other way.
    /// They are the only paths the seed-only decision may ignore: a hand-written note, an
    /// unknown file or a model output always keeps the pass on the model path.
    #[test]
    fn phase2_no_cohort_decision_ignores_only_owner_derived_inputs() {
        fn changed(paths: &[&str]) -> MemoryWorkspaceDiff {
            MemoryWorkspaceDiff {
                changes: paths
                    .iter()
                    .map(|path| MemoryWorkspaceChange {
                        status: MemoryWorkspaceChangeStatus::Modified,
                        path: (*path).to_string(),
                    })
                    .collect(),
                unified_diff: String::new(),
            }
        }

        let old_summary = "rollout_summaries/old-cohort.md";
        let note = "extensions/ad_hoc/notes/2026-07-02T12-00-00-note.md";
        let instructions = ad_hoc_instructions_change_path();

        // Nothing changed: neither branch applies.
        assert!(!workspace_diff_only_carries_owner_derived_inputs(&changed(&[])));
        assert!(!workspace_diff_only_seeds_ad_hoc_instructions(&changed(&[])));

        // The owner's own rewrite and prune: owner-derived only, and not a seed pass.
        assert!(workspace_diff_only_carries_owner_derived_inputs(&changed(&[
            RAW_MEMORIES_FILENAME,
            old_summary
        ])));
        assert!(!workspace_diff_only_seeds_ad_hoc_instructions(&changed(&[
            RAW_MEMORIES_FILENAME,
            old_summary
        ])));

        // The owner's seed, with and without the derived cleanup of the same pass.
        assert!(workspace_diff_only_seeds_ad_hoc_instructions(&changed(&[
            instructions.as_str()
        ])));
        assert!(workspace_diff_only_seeds_ad_hoc_instructions(&changed(&[
            RAW_MEMORIES_FILENAME,
            old_summary,
            instructions.as_str()
        ])));
        assert!(!workspace_diff_only_carries_owner_derived_inputs(&changed(&[
            RAW_MEMORIES_FILENAME,
            instructions.as_str()
        ])));

        // A hand-written note or a model output is never ignored.
        assert!(!workspace_diff_only_carries_owner_derived_inputs(&changed(&[
            RAW_MEMORIES_FILENAME,
            note
        ])));
        assert!(!workspace_diff_only_seeds_ad_hoc_instructions(&changed(&[
            RAW_MEMORIES_FILENAME,
            note
        ])));
        assert!(!workspace_diff_only_seeds_ad_hoc_instructions(&changed(&[
            instructions.as_str(),
            note
        ])));
        assert!(!workspace_diff_only_carries_owner_derived_inputs(&changed(&[
            MEMORY_FILE_NAME
        ])));
        assert!(!workspace_diff_only_seeds_ad_hoc_instructions(&changed(&[
            MEMORY_FILE_NAME
        ])));
    }

    #[tokio::test]
    async fn phase2_runner_syncs_workspace_and_updates_job_state() {
        let temp = tempdir().unwrap();
        let (_, persistence, _, runner) =
            runner_with_scripted_consolidator(&temp, ModelBehavior::Clean).await;
        let workspace_a = temp
            .path()
            .join("workspace-a")
            .to_string_lossy()
            .to_string();
        let workspace_b = temp
            .path()
            .join("workspace-b")
            .to_string_lossy()
            .to_string();

        let rows = [
            test_memory_row(
                "session-a",
                workspace_a,
                "memory a",
                5,
                Some(current_unix_secs() - 20),
                current_unix_secs() - 90,
            ),
            test_memory_row(
                "session-b",
                workspace_b,
                "memory b",
                7,
                Some(current_unix_secs() - 10),
                current_unix_secs() - 80,
            ),
        ];
        for row in &rows {
            save_memory_row_metadata(&persistence, row, SessionMemoryMode::Enabled).await;
            runner.db.upsert_memory(row).await.unwrap();
        }

        let report = runner
            .run_once_with_config_for_tests(phase2_enabled_test_config())
            .await
            .unwrap()
            .expect("phase2 report");
        assert_eq!(report.selected_count, 2);

        let job = runner
            .db
            .get_phase2_job(PHASE2_JOB_KEY)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(job.last_success_watermark, job.input_watermark);
        assert!(job.input_watermark.unwrap_or_default() >= 0);

        let raw = tokio::fs::read_to_string(
            crate::agentic::memories::workspace::raw_memories_file(&temp.path().join("memories")),
        )
        .await
        .unwrap();
        assert!(raw.contains("memory a"));
        assert!(raw.contains("memory b"));
        assert!(crate::agentic::memories::workspace::memory_index_file(
            &temp.path().join("memories")
        )
        .exists());
        assert!(crate::agentic::memories::workspace::memory_summary_file(
            &temp.path().join("memories")
        )
        .exists());
        assert!(
            !crate::agentic::memories::workspace::phase2_workspace_diff_file(
                &temp.path().join("memories")
            )
            .exists()
        );
    }

    #[tokio::test]
    async fn phase2_runner_respects_cooldown_before_running() {
        let temp = tempdir().unwrap();
        let (_, _persistence, _, runner) =
            runner_with_scripted_consolidator(&temp, ModelBehavior::Clean).await;
        assert_eq!(
            runner
                .db
                .claim_phase2_job(PHASE2_JOB_KEY, "token-a", 10, 60)
                .await
                .unwrap(),
            MemoryPhase2ClaimOutcome::Claimed
        );
        assert!(runner
            .db
            .complete_phase2_job_success(PHASE2_JOB_KEY, "token-a", 10)
            .await
            .unwrap());

        assert!(runner
            .run_once_with_config_for_tests(phase2_enabled_test_config())
            .await
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn phase2_runner_idle_noop_does_not_set_success_cooldown() {
        let temp = tempdir().unwrap();
        let (_, _persistence, _, runner) =
            runner_with_scripted_consolidator(&temp, ModelBehavior::Clean).await;

        assert!(runner
            .run_once_with_config_for_tests(phase2_enabled_test_config())
            .await
            .unwrap()
            .is_none());

        let job = runner
            .db
            .get_phase2_job(PHASE2_JOB_KEY)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(job.ownership_token, None);
        assert!(job.finished_at_unix_secs.is_some());
        assert_eq!(job.last_success_watermark, None);
        assert!(job.last_error.is_none());

        assert_eq!(
            runner
                .db
                .claim_phase2_job(
                    PHASE2_JOB_KEY,
                    "next-token",
                    job.input_watermark.unwrap_or_default(),
                    60
                )
                .await
                .unwrap(),
            MemoryPhase2ClaimOutcome::Claimed
        );
    }

    #[tokio::test]
    async fn phase2_runner_consolidates_ad_hoc_note_without_stage1_candidates() {
        let temp = tempdir().unwrap();
        let memory_root = temp.path().join("memories");
        let (_, _persistence, _, runner) =
            runner_with_scripted_consolidator(&temp, ModelBehavior::Clean).await;

        crate::agentic::memories::workspace::prepare_memory_workspace(&memory_root)
            .await
            .unwrap();
        tokio::fs::write(
            crate::agentic::memories::workspace::ad_hoc_notes_dir(&memory_root)
                .join("2026-07-02T12-00-00-remember-review-style.md"),
            "Remember to keep memory review notes concise.",
        )
        .await
        .unwrap();

        let report = runner
            .run_once_with_config_for_tests(phase2_enabled_test_config())
            .await
            .unwrap()
            .expect("ad-hoc note should trigger phase2 consolidation");
        assert_eq!(report.candidate_count, 0);
        assert_eq!(report.selected_count, 0);
        assert!(report.consolidation_output.contains("consolidated"));
        assert!(crate::agentic::memories::workspace::memory_summary_file(&memory_root).exists());
        assert!(
            !crate::agentic::memories::workspace::phase2_workspace_diff_file(&memory_root).exists()
        );
    }

    #[tokio::test]
    async fn phase2_runner_forgets_polluted_previous_selection() {
        let temp = tempdir().unwrap();
        let (_, persistence, _, runner) =
            runner_with_scripted_consolidator(&temp, ModelBehavior::Clean).await;
        let workspace_path = temp
            .path()
            .join("workspace-forget")
            .to_string_lossy()
            .to_string();
        let row = test_memory_row(
            "session-forget",
            workspace_path.clone(),
            "memory forget",
            5,
            Some(current_unix_secs() - 10),
            current_unix_secs() - 90,
        );
        save_memory_row_metadata(&persistence, &row, SessionMemoryMode::Enabled).await;
        runner.db.upsert_memory(&row).await.unwrap();

        let first_report = runner
            .run_once_with_config_for_tests(phase2_enabled_test_config())
            .await
            .unwrap()
            .expect("first phase2 report");
        assert_eq!(first_report.selected_count, 1);
        assert!(runner
            .db
            .phase2_selected_for_session(&row.session_id)
            .await
            .unwrap());
        let raw_path =
            crate::agentic::memories::workspace::raw_memories_file(&temp.path().join("memories"));
        let first_raw = tokio::fs::read_to_string(&raw_path).await.unwrap();
        assert!(first_raw.contains("memory forget"));

        persistence
            .mark_session_memory_mode_polluted(
                std::path::Path::new(&workspace_path),
                &row.session_id,
            )
            .await
            .expect("polluted selected session should enqueue phase2");
        let first_success_watermark = runner
            .db
            .get_phase2_job(PHASE2_JOB_KEY)
            .await
            .unwrap()
            .unwrap()
            .last_success_watermark;
        let second_report = runner
            .run_once_with_config_for_tests(phase2_enabled_test_config())
            .await
            .unwrap()
            .expect("pollution should enqueue phase2");

        // A polluted row is not re-selected, so the pass syncs an empty cohort into the stage,
        // which empties `raw_memories.md` and prunes the previous cohort's rollout summary.
        // The pruned summary travels through the owner's own pre-model removal channel
        // (`Phase2PublishRequest::owner_removed_derived_inputs`), so the shrink publishes
        // instead of deadlocking the job on an owner-derived deletion.
        assert_eq!(second_report.candidate_count, 1);
        assert_eq!(second_report.selected_count, 0);
        let job = runner
            .db
            .get_phase2_job(PHASE2_JOB_KEY)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            job.last_error, None,
            "the cohort shrink publishes: {:?}",
            job.last_error
        );
        assert!(
            job.last_success_watermark > first_success_watermark,
            "the published pass advances the watermark"
        );
        let second_raw = tokio::fs::read_to_string(&raw_path).await.unwrap();
        assert!(
            !second_raw.contains("memory forget"),
            "the forgotten row leaves the official raw memories: {second_raw}"
        );
        assert!(!runner
            .db
            .phase2_selected_for_session(&row.session_id)
            .await
            .unwrap());
    }

    #[tokio::test]
    async fn phase2_job_claim_rejects_busy_owned_job() {
        let temp = tempdir().unwrap();
        let path_manager = Arc::new(PathManager::with_user_root_for_tests(
            temp.path().to_path_buf(),
        ));
        let db = MemoryDatabase::new(path_manager.clone());
        db.initialize().await.unwrap();
        assert_eq!(
            db.claim_phase2_job(PHASE2_JOB_KEY, "ownership-token-a", 10, 3600)
                .await
                .unwrap(),
            MemoryPhase2ClaimOutcome::Claimed
        );

        let outcome = db
            .claim_phase2_job(PHASE2_JOB_KEY, "ownership-token-b", 11, 3600)
            .await
            .unwrap();
        assert_eq!(outcome, MemoryPhase2ClaimOutcome::SkippedRunning);
    }

    #[tokio::test]
    async fn phase2_runner_returns_consolidation_output() {
        let temp = tempdir().unwrap();
        let (_, persistence, _, runner) =
            runner_with_scripted_consolidator(&temp, ModelBehavior::Clean).await;
        let row = test_memory_row(
            "session-c",
            temp.path()
                .join("workspace-c")
                .to_string_lossy()
                .to_string(),
            "memory c",
            9,
            Some(current_unix_secs() - 5),
            current_unix_secs() - 90,
        );
        save_memory_row_metadata(&persistence, &row, SessionMemoryMode::Enabled).await;
        runner.db.upsert_memory(&row).await.unwrap();

        let report = runner
            .run_once_with_config_for_tests(phase2_enabled_test_config())
            .await
            .unwrap()
            .expect("phase2 report");
        assert!(!report.consolidation_output.trim().is_empty());
        let summary = tokio::fs::read_to_string(
            crate::agentic::memories::workspace::memory_summary_file(&temp.path().join("memories")),
        )
        .await
        .unwrap();
        assert!(summary.starts_with("v1\n"));
    }

    // ---------------------------------------------------------------------------------
    // R29 LP8 P-C1: the stage runner
    // ---------------------------------------------------------------------------------

    /// What one scripted consolidation turn does after it has recorded what it saw.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum ModelBehavior {
        /// Writes both required outputs, like a well-behaved turn.
        Clean,
        /// Records the stage, then fails like a turn whose provider errored.
        ObserveThenFail,
        /// Writes both required outputs and invents one more rollout summary.
        InventsRolloutSummary,
        /// Writes both required outputs after rewriting a hand-written note.
        RewritesAdHocNote,
        /// Writes both required outputs after a concurrent editor changed the official tree.
        ConcurrentOfficialEdit,
    }

    /// Everything one scripted turn observed about official and stage.
    #[derive(Debug, Clone)]
    struct Phase2ConsolidatorTrace {
        official_root: std::path::PathBuf,
        stage_root: std::path::PathBuf,
        official_fingerprint: BTreeMap<String, String>,
        model_facing_diff: String,
        stage_git_present: bool,
        /// The whole stage tree the turn can reach, as `relative path -> hex`.
        stage_fingerprint: BTreeMap<String, String>,
        stage_raw_memories: Option<String>,
        stage_rollout_summaries: Vec<String>,
    }

    /// One consolidator that records the trees it received and then behaves as scripted.
    struct ScriptedConsolidator {
        behavior: ModelBehavior,
        seen: std::sync::Mutex<Option<Phase2ConsolidatorTrace>>,
    }

    impl ScriptedConsolidator {
        fn new(behavior: ModelBehavior) -> Self {
            Self {
                behavior,
                seen: std::sync::Mutex::new(None),
            }
        }

        fn trace(&self) -> Phase2ConsolidatorTrace {
            self.seen
                .lock()
                .expect("the scripted consolidator trace lock")
                .clone()
                .expect("the scripted consolidator ran")
        }
    }

    #[async_trait]
    impl MemoryPhase2Consolidator for ScriptedConsolidator {
        async fn consolidate(
            &self,
            official_root: &Path,
            stage_root: &Path,
            _model_id: Option<String>,
        ) -> OpenBitFunResult<String> {
            use crate::agentic::memories::phase2_publish::{
                fingerprint_stage_tree, snapshot_official_memory_root,
            };

            assert_ne!(
                official_root, stage_root,
                "the model workspace is never the official memory root"
            );
            let diff = tokio::fs::read_to_string(
                crate::agentic::memories::workspace::phase2_workspace_diff_file(stage_root),
            )
            .await
            .map_err(|error| {
                OpenBitFunError::io(format!(
                    "Expected phase2 workspace diff before consolidation: {}",
                    error
                ))
            })?;
            // The whole stage tree and the whole official tree are recorded, so a test can
            // assert what the pass changed against the official tree and what the turn could
            // reach, next to the filtered model-facing half the turn actually reads.
            let official_fingerprint = snapshot_official_memory_root(official_root)?.fingerprints_hex();
            let stage_fingerprint = fingerprint_stage_tree(stage_root)?;
            let stage_raw_memories =
                tokio::fs::read_to_string(crate::agentic::memories::workspace::raw_memories_file(
                    stage_root,
                ))
                .await
                .ok();
            let stage_rollout_summaries = stage_fingerprint
                .keys()
                .filter(|relative| {
                    relative.starts_with(&format!(
                        "{}/",
                        crate::agentic::memories::workspace::ROLLOUT_SUMMARIES_DIR_NAME
                    ))
                })
                .cloned()
                .collect::<Vec<_>>();
            *self.seen.lock().expect("the scripted consolidator trace lock") =
                Some(Phase2ConsolidatorTrace {
                    official_root: official_root.to_path_buf(),
                    stage_root: stage_root.to_path_buf(),
                    official_fingerprint,
                    model_facing_diff: diff.clone(),
                    stage_git_present: stage_root.join(".git").exists(),
                    stage_fingerprint,
                    stage_raw_memories,
                    stage_rollout_summaries,
                });

            if self.behavior == ModelBehavior::ObserveThenFail {
                return Err(OpenBitFunError::service(
                    "scripted consolidation failure".to_string(),
                ));
            }

            if self.behavior == ModelBehavior::ConcurrentOfficialEdit {
                // A concurrent editor touches the official tree while the model runs.
                tokio::fs::write(
                    crate::agentic::memories::workspace::memory_index_file(official_root),
                    "# MEMORY.md\n\nconcurrent hand edit\n",
                )
                .await
                .unwrap();
            }

            tokio::fs::write(
                crate::agentic::memories::workspace::memory_index_file(stage_root),
                "# MEMORY.md\n\n# Task Group: scripted consolidation\n",
            )
            .await
            .unwrap();
            tokio::fs::write(
                crate::agentic::memories::workspace::memory_summary_file(stage_root),
                "v1\n\n## User Profile\n\n- scripted\n",
            )
            .await
            .unwrap();

            match self.behavior {
                ModelBehavior::InventsRolloutSummary => {
                    let path = crate::agentic::memories::workspace::rollout_summaries_dir(stage_root)
                        .join("invented-by-the-model.md");
                    tokio::fs::write(&path, "invented summary\n").await.unwrap();
                }
                ModelBehavior::RewritesAdHocNote => {
                    let path = crate::agentic::memories::workspace::ad_hoc_notes_dir(stage_root)
                        .join("durable.md");
                    tokio::fs::write(&path, "the model rewrote the note\n")
                        .await
                        .unwrap();
                }
                _ => {}
            }

            Ok(format!("consolidated with diff bytes={}", diff.len()))
        }
    }

    /// One isolated phase 2 runner whose every path comes from the fixture.
    async fn runner_with_scripted_consolidator(
        temp: &tempfile::TempDir,
        behavior: ModelBehavior,
    ) -> (
        Arc<PathManager>,
        Arc<PersistenceManager>,
        Arc<ScriptedConsolidator>,
        MemoryPhase2Runner,
    ) {
        let paths = Arc::new(PathManager::with_user_root_for_tests(
            temp.path().join("user"),
        ));
        let persistence =
            Arc::new(PersistenceManager::new(paths.clone()).expect("persistence manager"));
        let consolidator = Arc::new(ScriptedConsolidator::new(behavior));
        let runner = MemoryPhase2Runner::for_tests(
            paths.clone(),
            temp.path().join("memories"),
            Arc::clone(&consolidator) as Arc<dyn MemoryPhase2Consolidator>,
        )
        .await
        .expect("test runner");
        (paths, persistence, consolidator, runner)
    }

    /// Seeds one enabled stage-1 row for `session_id` and returns it.
    async fn seed_enabled_memory_row(
        runner: &MemoryPhase2Runner,
        persistence: &PersistenceManager,
        session_id: &str,
        workspace_path: &std::path::Path,
    ) -> MemoryRow {
        let row = test_memory_row(
            session_id,
            workspace_path.to_string_lossy().to_string(),
            &format!("memory {session_id}"),
            5,
            Some(current_unix_secs() - 10),
            current_unix_secs() - 90,
        );
        save_memory_row_metadata(persistence, &row, SessionMemoryMode::Enabled).await;
        runner
            .database()
            .upsert_memory(&row)
            .await
            .expect("the seeded memory row");
        row
    }

    fn official_fingerprints(root: &std::path::Path) -> BTreeMap<String, String> {
        crate::agentic::memories::phase2_publish::snapshot_official_memory_root(root)
            .expect("the official tree is readable")
            .fingerprints_hex()
    }

    /// The sorted relative paths whose bytes differ between two `relative path -> hex` trees.
    fn tree_delta(
        before: &BTreeMap<String, String>,
        after: &BTreeMap<String, String>,
    ) -> Vec<String> {
        before
            .keys()
            .chain(after.keys())
            .filter(|relative| before.get(*relative) != after.get(*relative))
            .cloned()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
    }

    /// R29 LP8: a phase 2 pass runs the model in a private stage and publishes the finished
    /// stage into the official root.
    ///
    /// While the model runs, the official tree still equals the pre-run snapshot and the stage
    /// already differs from it (the owner-derived inputs exist only in the stage). After the
    /// run, the official tree holds exactly the stage outputs and its baseline was moved onto
    /// them.
    #[tokio::test]
    async fn phase2_runner_runs_the_model_in_a_stage_and_publishes_the_result() {
        let temp = tempdir().unwrap();
        let (paths, persistence, consolidator, runner) =
            runner_with_scripted_consolidator(&temp, ModelBehavior::Clean).await;
        let memory_root = runner.memory_root().to_path_buf();
        std::fs::create_dir_all(&memory_root).unwrap();
        let workspace = temp.path().join("workspace-stage");
        std::fs::create_dir_all(&workspace).unwrap();
        seed_enabled_memory_row(&runner, &persistence, "session-stage", &workspace).await;
        let official_before = official_fingerprints(&memory_root);

        let report = runner
            .run_once_with_config_for_tests(phase2_enabled_test_config())
            .await
            .unwrap()
            .expect("the pass published");
        assert_eq!(report.selected_count, 1);

        let trace = consolidator.trace();
        assert!(
            std::ptr::eq(runner.paths().as_ref(), paths.as_ref()),
            "the pass resolves every lock, scope and stage root from the injected paths"
        );
        assert_eq!(
            trace.official_root, memory_root,
            "the consolidator receives the official root and the stage separately"
        );
        assert_ne!(trace.stage_root, memory_root);
        assert_eq!(
            trace.official_fingerprint, official_before,
            "the official tree is byte-unchanged while the model runs"
        );
        assert!(
            trace
                .stage_raw_memories
                .as_deref()
                .is_some_and(|raw| raw.contains("session-stage")),
            "the stage carries the cohort the model must consolidate"
        );
        assert_eq!(
            trace.stage_rollout_summaries.len(),
            1,
            "the stage carries the cohort's rollout summary"
        );
        assert!(
            !trace.stage_git_present,
            "the copied baseline is removed before the model runs"
        );

        let job = runner
            .database()
            .get_phase2_job(PHASE2_JOB_KEY)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(job.last_success_watermark, job.input_watermark);
        assert!(job.last_error.is_none());

        // The official tree now holds the owner-derived inputs and both model outputs.
        let official = official_fingerprints(&memory_root);
        assert!(official.contains_key("MEMORY.md"));
        assert!(official.contains_key("memory_summary.md"));
        assert!(official.contains_key("raw_memories.md"));
        assert!(
            official
                .keys()
                .any(|relative| relative.starts_with("rollout_summaries/")),
            "the current cohort's rollout summary is published: {:?}",
            official.keys().collect::<Vec<_>>()
        );
        assert!(
            !official.contains_key("phase2_workspace_diff.md"),
            "the model-facing diff is never published"
        );
        assert!(
            official.contains_key("extensions/ad_hoc/instructions.md"),
            "the owner-seeded instructions are published as the owner's own bytes"
        );
        let published_index = tokio::fs::read_to_string(
            crate::agentic::memories::workspace::memory_index_file(&memory_root),
        )
        .await
        .unwrap();
        assert!(published_index.contains("scripted consolidation"));

        // The published tree is the new baseline: a fresh diff of the official root is empty.
        let residual = crate::agentic::memories::workspace::memory_workspace_diff(&memory_root)
            .await
            .expect("the official workspace diff");
        assert!(
            !residual.has_changes(),
            "the baseline moved onto the published tree: {:?}",
            residual.changes
        );

        // No stage root survives the run.
        let stage_parent = paths.temp_dir().join("memory-phase2");
        let remaining = std::fs::read_dir(&stage_parent)
            .map(|entries| entries.count())
            .unwrap_or(0);
        assert_eq!(remaining, 0, "every stage root is removed");
        assert!(!trace.stage_root.exists(), "the observed stage is gone");
    }

    /// R29 LP8: the stage carries only the current cohort and the diff the model reads never
    /// contains an owner-derived input.
    ///
    /// The official tree of the fixture still holds a previous cohort's `raw_memories.md` row
    /// and rollout summary. A pass that selected a different row must not re-feed either of
    /// them: the stage's derived files are rewritten for the current cohort, and
    /// `phase2_workspace_diff.md` keeps no derived section. The scripted turn fails on purpose
    /// after recording what it saw, so this expectation is about the stage alone and not about
    /// the publish policy for a shrinking cohort.
    #[tokio::test]
    async fn phase2_runner_stage_carries_only_the_current_cohort_and_hides_derived_inputs() {
        let temp = tempdir().unwrap();
        let (_, persistence, consolidator, runner) =
            runner_with_scripted_consolidator(&temp, ModelBehavior::ObserveThenFail).await;
        let memory_root = runner.memory_root().to_path_buf();
        crate::agentic::memories::workspace::ensure_memory_workspace(&memory_root)
            .await
            .unwrap();
        tokio::fs::write(
            crate::agentic::memories::workspace::raw_memories_file(&memory_root),
            "# Raw Memories\n\n## Session `session-old`\n\nold row that must not come back\n",
        )
        .await
        .unwrap();
        tokio::fs::write(
            crate::agentic::memories::workspace::rollout_summaries_dir(&memory_root).join("old.md"),
            "old summary that must not come back\n",
        )
        .await
        .unwrap();
        crate::agentic::memories::workspace::prepare_memory_workspace(&memory_root)
            .await
            .unwrap();
        let workspace = temp.path().join("workspace-cohort");
        std::fs::create_dir_all(&workspace).unwrap();
        let row = seed_enabled_memory_row(&runner, &persistence, "session-current", &workspace).await;

        let error = runner
            .run_once_with_config_for_tests(phase2_enabled_test_config())
            .await
            .expect_err("the scripted model turn failed");
        assert!(error.to_string().contains("scripted consolidation failure"));

        let trace = consolidator.trace();
        let stage_raw = trace.stage_raw_memories.expect("the stage raw memories");
        assert!(stage_raw.contains("## Session `session-current`"));
        assert!(
            !stage_raw.contains("session-old"),
            "the previous cohort's raw row is not re-fed: {stage_raw}"
        );
        assert_eq!(
            trace.stage_rollout_summaries,
            vec![format!(
                "rollout_summaries/{}",
                crate::agentic::memories::workspace::rollout_summary_file_name(&row)
            )],
            "only the current cohort's rollout summary is in the stage"
        );
        assert!(
            !trace.model_facing_diff.contains("raw_memories.md"),
            "the model-facing diff carries no raw memories section: {}",
            trace.model_facing_diff
        );
        assert!(
            !trace.model_facing_diff.contains("rollout_summaries/"),
            "the model-facing diff carries no rollout summary section: {}",
            trace.model_facing_diff
        );
        assert!(!trace.model_facing_diff.contains("session-old"));
        assert!(!trace.model_facing_diff.contains("session-current"));
        // A failed model turn leaves the official tree exactly as it was.
        assert_eq!(
            trace.official_fingerprint,
            official_fingerprints(&memory_root)
        );
    }

    /// R29 LP8: a model that adds an owner-derived input is refused, and nothing is published.
    #[tokio::test]
    async fn phase2_runner_refuses_a_model_that_adds_a_rollout_summary() {
        let temp = tempdir().unwrap();
        let (_, persistence, _, runner) =
            runner_with_scripted_consolidator(&temp, ModelBehavior::InventsRolloutSummary).await;
        let memory_root = runner.memory_root().to_path_buf();
        std::fs::create_dir_all(&memory_root).unwrap();
        let workspace = temp.path().join("workspace-invent");
        std::fs::create_dir_all(&workspace).unwrap();
        let row = seed_enabled_memory_row(&runner, &persistence, "session-invent", &workspace).await;
        let official_before = official_fingerprints(&memory_root);

        let report = runner
            .run_once_with_config_for_tests(phase2_enabled_test_config())
            .await
            .unwrap();

        assert!(report.is_none(), "a refused publish is never a success");
        assert_eq!(
            official_fingerprints(&memory_root),
            official_before,
            "a refused publish writes nothing"
        );
        assert!(!memory_root.join("rollout_summaries/invented-by-the-model.md").exists());
        let job = runner
            .database()
            .get_phase2_job(PHASE2_JOB_KEY)
            .await
            .unwrap()
            .unwrap();
        let last_error = job.last_error.clone().unwrap_or_default();
        assert!(
            last_error.contains("derived_input_changed"),
            "the job records the refusal code: {last_error}"
        );
        assert_eq!(job.last_success_watermark, None);
        assert!(!runner
            .database()
            .phase2_selected_for_session(&row.session_id)
            .await
            .unwrap());
    }

    /// R29 LP8: a model that edits a hand-written note is refused and the note survives.
    #[tokio::test]
    async fn phase2_runner_refuses_a_model_that_rewrites_a_hand_written_note() {
        let temp = tempdir().unwrap();
        let (_, persistence, _, runner) =
            runner_with_scripted_consolidator(&temp, ModelBehavior::RewritesAdHocNote).await;
        let memory_root = runner.memory_root().to_path_buf();
        crate::agentic::memories::workspace::ensure_memory_workspace(&memory_root)
            .await
            .unwrap();
        let note = crate::agentic::memories::workspace::ad_hoc_notes_dir(&memory_root)
            .join("durable.md");
        tokio::fs::create_dir_all(note.parent().unwrap()).await.unwrap();
        tokio::fs::write(&note, "the user's durable note\n")
            .await
            .unwrap();
        crate::agentic::memories::workspace::prepare_memory_workspace(&memory_root)
            .await
            .unwrap();
        let workspace = temp.path().join("workspace-note");
        std::fs::create_dir_all(&workspace).unwrap();
        let row = seed_enabled_memory_row(&runner, &persistence, "session-note", &workspace).await;

        let report = runner
            .run_once_with_config_for_tests(phase2_enabled_test_config())
            .await
            .unwrap();

        assert!(report.is_none(), "a refused publish is never a success");
        assert_eq!(
            tokio::fs::read_to_string(&note).await.unwrap(),
            "the user's durable note\n",
            "the hand-written note keeps its bytes"
        );
        let job = runner
            .database()
            .get_phase2_job(PHASE2_JOB_KEY)
            .await
            .unwrap()
            .unwrap();
        let last_error = job.last_error.clone().unwrap_or_default();
        assert!(
            last_error.contains("immutable_input_changed"),
            "the job records the refusal code: {last_error}"
        );
        assert_eq!(job.last_success_watermark, None);
        assert!(!runner
            .database()
            .phase2_selected_for_session(&row.session_id)
            .await
            .unwrap());
        assert!(!crate::agentic::memories::workspace::memory_index_file(&memory_root).exists());
    }

    /// R29 LP8: a concurrent official edit during the model turn refuses the publish and keeps
    /// the concurrent bytes.
    #[tokio::test]
    async fn phase2_runner_refuses_a_publish_when_the_official_tree_changed_during_the_model() {
        let temp = tempdir().unwrap();
        let (_, persistence, consolidator, runner) =
            runner_with_scripted_consolidator(&temp, ModelBehavior::ConcurrentOfficialEdit).await;
        let memory_root = runner.memory_root().to_path_buf();
        std::fs::create_dir_all(&memory_root).unwrap();
        let workspace = temp.path().join("workspace-race");
        std::fs::create_dir_all(&workspace).unwrap();
        let row = seed_enabled_memory_row(&runner, &persistence, "session-race", &workspace).await;

        let report = runner
            .run_once_with_config_for_tests(phase2_enabled_test_config())
            .await
            .unwrap();

        assert!(report.is_none(), "a refused publish is never a success");
        let trace = consolidator.trace();
        assert_eq!(trace.official_root, memory_root);
        assert_eq!(
            tokio::fs::read_to_string(
                crate::agentic::memories::workspace::memory_index_file(&memory_root)
            )
            .await
            .unwrap(),
            "# MEMORY.md\n\nconcurrent hand edit\n",
            "the concurrent edit is preserved"
        );
        assert!(
            !crate::agentic::memories::workspace::memory_summary_file(&memory_root).exists(),
            "no staged file was published"
        );
        let job = runner
            .database()
            .get_phase2_job(PHASE2_JOB_KEY)
            .await
            .unwrap()
            .unwrap();
        let last_error = job.last_error.clone().unwrap_or_default();
        assert!(
            last_error.contains("official_changed"),
            "the job records the refusal code: {last_error}"
        );
        assert_eq!(job.last_success_watermark, None);
        assert!(!runner
            .database()
            .phase2_selected_for_session(&row.session_id)
            .await
            .unwrap());
    }

    /// R29 LP8: a seed-only pass publishes the owner's ad hoc seed and moves the official
    /// baseline without running a model.
    #[tokio::test]
    async fn phase2_runner_settles_a_seed_only_pass_without_a_model() {
        let temp = tempdir().unwrap();
        let (_, _, consolidator, runner) =
            runner_with_scripted_consolidator(&temp, ModelBehavior::Clean).await;
        let memory_root = runner.memory_root().to_path_buf();
        crate::agentic::memories::workspace::ensure_memory_workspace(&memory_root)
            .await
            .unwrap();
        // No model output at all: a seed-only pass never ran a model, so the publish must not
        // require `MEMORY.md` or `memory_summary.md`, and nothing may create them either.
        crate::agentic::memories::workspace::prepare_memory_workspace(&memory_root)
            .await
            .unwrap();
        // A tree whose baseline predates the ad hoc seed: the next pass sees exactly one
        // change, the owner's own instructions seed.
        tokio::fs::remove_file(crate::agentic::memories::workspace::ad_hoc_instructions_file(
            &memory_root,
        ))
        .await
        .unwrap();
        crate::agentic::memories::workspace::reset_memory_workspace_baseline(&memory_root)
            .await
            .unwrap();

        let report = runner
            .run_once_with_config_for_tests(phase2_enabled_test_config())
            .await
            .unwrap();

        assert!(report.is_none(), "a seed-only pass reports no consolidation");
        assert!(
            consolidator
                .seen
                .lock()
                .expect("the scripted consolidator trace lock")
                .is_none(),
            "a seed-only pass never runs the model"
        );
        let instructions = tokio::fs::read_to_string(
            crate::agentic::memories::workspace::ad_hoc_instructions_file(&memory_root),
        )
        .await
        .unwrap();
        assert!(
            instructions.contains("# Ad-hoc notes"),
            "the owner seed is published: {instructions}"
        );
        assert!(
            !crate::agentic::memories::workspace::phase2_workspace_diff_file(&memory_root).exists(),
            "no model-facing diff artifact is left on the official root"
        );
        assert!(
            !crate::agentic::memories::workspace::memory_index_file(&memory_root).exists(),
            "a seed-only publish creates no `MEMORY.md`"
        );
        assert!(
            !crate::agentic::memories::workspace::memory_summary_file(&memory_root).exists(),
            "a seed-only publish creates no `memory_summary.md`"
        );
        let residual = crate::agentic::memories::workspace::memory_workspace_diff(&memory_root)
            .await
            .expect("the official workspace diff");
        assert!(
            !residual.has_changes(),
            "the baseline moved onto the seeded tree: {:?}",
            residual.changes
        );
        let job = runner
            .database()
            .get_phase2_job(PHASE2_JOB_KEY)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(job.ownership_token, None);
        assert!(job.finished_at_unix_secs.is_some());
        assert_eq!(job.last_success_watermark, None);
        assert!(job.last_error.is_none());
    }

    /// R29: a no-candidate pass whose only real change is a hand-written note never hands the
    /// previous cohort's derived inputs to the model, and its empty cohort publishes.
    ///
    /// The official tree still holds a previous cohort's `raw_memories.md` row and rollout
    /// summary. The stage rewrites and prunes both on every pass, so the turn reads the owner's
    /// empty cohort (the empty raw marker and no out-of-cohort summary), the full stage diff
    /// carries that cleanup next to the note, and the model-facing diff carries only the note.
    /// The publish then records the empty-cohort derived snapshot and succeeds instead of
    /// refusing the stage with `derived_input_changed`.
    #[tokio::test]
    async fn phase2_runner_no_candidate_note_pass_never_feeds_the_previous_cohort() {
        const OLD_RAW: &str = "previous-cohort-raw-r29-gap";
        const OLD_SUMMARY: &str = "previous-cohort-summary-r29-gap";
        const NOTE_RELATIVE: &str =
            "extensions/ad_hoc/notes/2026-07-02T12-00-00-remember-review-style.md";
        const NOTE_TEXT: &str = "Remember to keep memory review notes concise.\n";

        let temp = tempdir().unwrap();
        let (_, _, consolidator, runner) =
            runner_with_scripted_consolidator(&temp, ModelBehavior::Clean).await;
        let memory_root = runner.memory_root().to_path_buf();
        crate::agentic::memories::workspace::ensure_memory_workspace(&memory_root)
            .await
            .unwrap();
        tokio::fs::write(
            crate::agentic::memories::workspace::raw_memories_file(&memory_root),
            format!("# Raw Memories\n\n## Session `session-old`\n\n{OLD_RAW}\n"),
        )
        .await
        .unwrap();
        tokio::fs::write(
            crate::agentic::memories::workspace::rollout_summaries_dir(&memory_root)
                .join("old-cohort.md"),
            format!("session_id: session-old\n\n{OLD_SUMMARY}\n"),
        )
        .await
        .unwrap();
        crate::agentic::memories::workspace::prepare_memory_workspace(&memory_root)
            .await
            .unwrap();
        // The one non-derived change of this pass: a note written after the owner's baseline.
        tokio::fs::write(memory_root.join(NOTE_RELATIVE), NOTE_TEXT)
            .await
            .unwrap();
        let official_before = official_fingerprints(&memory_root);
        assert!(official_before.contains_key("raw_memories.md"));
        assert!(official_before.contains_key("rollout_summaries/old-cohort.md"));

        let report = runner
            .run_once_with_config_for_tests(phase2_enabled_test_config())
            .await
            .unwrap()
            .expect("a no-candidate pass with a real change publishes");

        let trace = consolidator.trace();
        assert_eq!(
            trace.official_fingerprint, official_before,
            "the cohort rewrite happens in the stage, never in the official tree"
        );
        let stage_raw = trace.stage_raw_memories.expect("the stage raw memories");
        assert!(
            stage_raw.contains("No raw memories yet."),
            "an empty cohort is authoritative empty: {stage_raw}"
        );
        assert!(
            !stage_raw.contains("session-old") && !stage_raw.contains(OLD_RAW),
            "the previous cohort's raw row is not re-fed: {stage_raw}"
        );
        assert!(
            trace.stage_rollout_summaries.is_empty(),
            "no out-of-cohort summary reaches the model: {:?}",
            trace.stage_rollout_summaries
        );
        assert_eq!(
            tree_delta(&trace.official_fingerprint, &trace.stage_fingerprint),
            vec![
                "raw_memories.md".to_string(),
                "rollout_summaries/old-cohort.md".to_string(),
            ],
            "the pass carries the owner's derived cleanup as a real change against the official tree"
        );
        assert!(
            !trace.model_facing_diff.contains("raw_memories.md")
                && !trace.model_facing_diff.contains("rollout_summaries/"),
            "the model-facing diff carries no derived path: {}",
            trace.model_facing_diff
        );
        assert!(
            !trace.model_facing_diff.contains(OLD_RAW)
                && !trace.model_facing_diff.contains(OLD_SUMMARY),
            "no previous-cohort byte survives the filter: {}",
            trace.model_facing_diff
        );
        assert!(
            trace.model_facing_diff.contains(NOTE_RELATIVE),
            "the note is the one change the model reads: {}",
            trace.model_facing_diff
        );

        assert_eq!(report.candidate_count, 0);
        assert_eq!(report.selected_count, 0);
        let job = runner
            .database()
            .get_phase2_job(PHASE2_JOB_KEY)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            job.last_error, None,
            "an empty cohort publishes instead of refusing with derived_input_changed"
        );
        assert!(
            job.last_success_watermark.is_some(),
            "the empty-cohort publish is a success"
        );

        let published = official_fingerprints(&memory_root);
        assert!(
            !published.contains_key("rollout_summaries/old-cohort.md"),
            "the owner's own prune is published: {:?}",
            published.keys().collect::<Vec<_>>()
        );
        let published_raw = tokio::fs::read_to_string(
            crate::agentic::memories::workspace::raw_memories_file(&memory_root),
        )
        .await
        .unwrap();
        assert!(published_raw.contains("No raw memories yet."), "{published_raw}");
        assert!(!published_raw.contains(OLD_RAW), "{published_raw}");
        assert_eq!(
            tokio::fs::read_to_string(memory_root.join(NOTE_RELATIVE))
                .await
                .unwrap(),
            NOTE_TEXT,
            "the hand-written note keeps its bytes"
        );
    }

    /// R29: a seed-only pass stays seed-only when the same diff carries the owner's derived
    /// cleanup, and it still never runs a model.
    ///
    /// The fixture official tree holds a previous cohort's `raw_memories.md` row and rollout
    /// summary, and its baseline predates the owner's ad hoc instructions seed. The next pass
    /// therefore has two kinds of owner-computed change in its stage diff: the seed addition and
    /// the sync's derived cleanup. Only the derived paths are ignored when deciding the pass, so
    /// it stays seed-only: no model runs, the job settles idle, no success watermark advances,
    /// and the owner's own bytes — the seed and the empty-cohort derived inputs — travel through
    /// the same owner publish.
    #[tokio::test]
    async fn phase2_runner_seed_only_pass_ignores_the_derived_cleanup_in_its_diff() {
        const OLD_RAW: &str = "previous-cohort-raw-seed-only-r29";
        const OLD_SUMMARY: &str = "previous-cohort-summary-seed-only-r29";

        let temp = tempdir().unwrap();
        let (_, _, consolidator, runner) =
            runner_with_scripted_consolidator(&temp, ModelBehavior::Clean).await;
        let memory_root = runner.memory_root().to_path_buf();
        crate::agentic::memories::workspace::ensure_memory_workspace(&memory_root)
            .await
            .unwrap();
        tokio::fs::write(
            crate::agentic::memories::workspace::raw_memories_file(&memory_root),
            format!("# Raw Memories\n\n## Session `session-old`\n\n{OLD_RAW}\n"),
        )
        .await
        .unwrap();
        tokio::fs::write(
            crate::agentic::memories::workspace::rollout_summaries_dir(&memory_root)
                .join("old-cohort.md"),
            format!("session_id: session-old\n\n{OLD_SUMMARY}\n"),
        )
        .await
        .unwrap();
        crate::agentic::memories::workspace::prepare_memory_workspace(&memory_root)
            .await
            .unwrap();
        // A tree whose baseline predates the ad hoc seed: the next pass sees exactly the owner's
        // own instructions seed as its one non-derived change.
        tokio::fs::remove_file(crate::agentic::memories::workspace::ad_hoc_instructions_file(
            &memory_root,
        ))
        .await
        .unwrap();
        crate::agentic::memories::workspace::reset_memory_workspace_baseline(&memory_root)
            .await
            .unwrap();

        let report = runner
            .run_once_with_config_for_tests(phase2_enabled_test_config())
            .await
            .unwrap();

        assert!(report.is_none(), "a seed-only pass reports no consolidation");
        assert!(
            consolidator
                .seen
                .lock()
                .expect("the scripted consolidator trace lock")
                .is_none(),
            "a seed-only pass never runs the model, even when its diff carries the owner's derived cleanup"
        );
        assert!(
            tokio::fs::read_to_string(
                crate::agentic::memories::workspace::ad_hoc_instructions_file(&memory_root)
            )
            .await
            .unwrap()
            .contains("# Ad-hoc notes"),
            "the owner seed is published"
        );
        let published_raw = tokio::fs::read_to_string(
            crate::agentic::memories::workspace::raw_memories_file(&memory_root),
        )
        .await
        .unwrap();
        assert!(published_raw.contains("No raw memories yet."), "{published_raw}");
        assert!(!published_raw.contains(OLD_RAW), "{published_raw}");
        assert!(
            !crate::agentic::memories::workspace::rollout_summaries_dir(&memory_root)
                .join("old-cohort.md")
                .exists(),
            "the owner's own prune travels through the same owner publish"
        );
        assert!(
            !crate::agentic::memories::workspace::memory_index_file(&memory_root).exists(),
            "a seed-only publish creates no `MEMORY.md`"
        );
        assert!(
            !crate::agentic::memories::workspace::memory_summary_file(&memory_root).exists(),
            "a seed-only publish creates no `memory_summary.md`"
        );
        let job = runner
            .database()
            .get_phase2_job(PHASE2_JOB_KEY)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(job.ownership_token, None);
        assert!(job.finished_at_unix_secs.is_some());
        assert_eq!(
            job.last_success_watermark, None,
            "a seed-only pass is idle, not a success"
        );
        assert!(job.last_error.is_none(), "{:?}", job.last_error);
        let residual = crate::agentic::memories::workspace::memory_workspace_diff(&memory_root)
            .await
            .expect("the official workspace diff");
        assert!(
            !residual.has_changes(),
            "the baseline moved onto the published tree: {:?}",
            residual.changes
        );
    }

    /// R29 LP8: a failed stage cannot reach the model, and a failed pass leaves the official
    /// tree, the baseline and the selection row untouched.
    #[tokio::test]
    async fn phase2_runner_leaves_the_official_root_untouched_when_the_model_fails() {
        let temp = tempdir().unwrap();
        let (_, persistence, _, runner) =
            runner_with_scripted_consolidator(&temp, ModelBehavior::ObserveThenFail).await;
        let memory_root = runner.memory_root().to_path_buf();
        std::fs::create_dir_all(&memory_root).unwrap();
        let workspace = temp.path().join("workspace-fail");
        std::fs::create_dir_all(&workspace).unwrap();
        let row = seed_enabled_memory_row(&runner, &persistence, "session-fail", &workspace).await;
        let official_before = official_fingerprints(&memory_root);

        runner
            .run_once_with_config_for_tests(phase2_enabled_test_config())
            .await
            .expect_err("the scripted model turn failed");

        assert_eq!(
            official_fingerprints(&memory_root),
            official_before,
            "a failed pass writes nothing into the official root"
        );
        let job = runner
            .database()
            .get_phase2_job(PHASE2_JOB_KEY)
            .await
            .unwrap()
            .unwrap();
        assert!(job.last_error.is_some());
        assert_eq!(job.last_success_watermark, None);
        assert!(!runner
            .database()
            .phase2_selected_for_session(&row.session_id)
            .await
            .unwrap());
    }

    /// One synthetic phase2 candidate row for the scope-partition tests.
    #[cfg(all(feature = "workspace-intelligence-host", feature = "test-support"))]
    fn candidate_row(session_id: &str, workspace_path: &str) -> MemoryPhase2CandidateRow {
        MemoryPhase2CandidateRow {
            session_id: session_id.to_string(),
            workspace_path: workspace_path.to_string(),
            rollout_path: format!("{workspace_path}/sessions/{session_id}"),
            source_updated_at_unix_secs: 1_775_204_205,
            raw_memory: format!("memory {session_id}"),
            rollout_summary: format!("summary {session_id}"),
            rollout_slug: Some(format!("slug-{session_id}")),
            generated_at_unix_secs: 1_775_204_206,
            usage_count: 1,
            last_usage_unix_secs: None,
            selected_for_phase2: 0,
            selected_for_phase2_source_updated_at: None,
        }
    }

    /// D26/AC-16, AC-19: the candidate partition excludes a blocked scope, keeps an
    /// off scope and keeps a row it cannot map.
    ///
    /// The routes come from the real catalog reader and the real control record, so
    /// the split is decided from the same persisted facts a phase2 pass reads. The
    /// candidate rows are built from the PRODUCTION spelling of a workspace root — the
    /// native `WorkspaceInfo.root_path` rendering a phase1 row stores — and not from
    /// the catalog's already-normalized string, so this test fails if the two sides
    /// are ever compared without the shared lexical rule. The unmapped row is kept on
    /// purpose: the approved A mapping excludes only what it can prove.
    #[cfg(all(feature = "workspace-intelligence-host", feature = "test-support"))]
    #[tokio::test]
    async fn memory_phase2_workspace_intelligence_partition_excludes_blocked_and_keeps_unmapped() {
        use crate::service::workspace_intelligence::host_fixture;

        const ROUTED_WORKSPACE_ID: &str = "workspace-phase2-routed";
        const OFF_WORKSPACE_ID: &str = "workspace-phase2-off";

        let temp = tempdir().unwrap();
        let paths = host_fixture::test_path_manager(temp.path());
        for workspace_id in [ROUTED_WORKSPACE_ID, OFF_WORKSPACE_ID] {
            host_fixture::seed_local_workspace(
                paths.as_ref(),
                workspace_id,
                &temp.path().join(workspace_id),
            )
            .await
            .expect("the fixture seeds one local workspace");
        }
        host_fixture::enable_workspace(paths.as_ref(), ROUTED_WORKSPACE_ID)
            .await
            .expect("the fixture enables the routed scope");
        host_fixture::disable_workspace(paths.as_ref(), OFF_WORKSPACE_ID, None)
            .await
            .expect("the fixture disables the off scope");

        let observed = observe_phase2_scope_roots(paths.as_ref())
            .await
            .expect("the seeded catalog is readable");
        // The production spelling a phase1 row carries: the native rendering of the
        // persisted workspace root, exactly as `session_roots` hands it to
        // `process_single_session`.
        let stored_root = |workspace_id: &str| {
            temp.path()
                .join(workspace_id)
                .to_string_lossy()
                .to_string()
        };
        let routed_root = stored_root(ROUTED_WORKSPACE_ID);
        let off_root = stored_root(OFF_WORKSPACE_ID);
        assert!(
            observed
                .iter()
                .find(|scope| scope.workspace_id == ROUTED_WORKSPACE_ID)
                .is_some_and(|scope| scope.route.blocks_legacy_chain()),
            "an enabled scope must be observed as blocking the legacy chain"
        );
        assert!(
            observed
                .iter()
                .find(|scope| scope.workspace_id == OFF_WORKSPACE_ID)
                .is_some_and(|scope| scope.route.permits_legacy_memory()),
            "an explicitly disabled scope must stay on the legacy chain"
        );

        // On Windows the stored spelling carries backslashes and the catalog spelling
        // does not, which is the case a raw string comparison gets wrong. The row below
        // must still map, so this branch proves the shared rule is doing the work.
        #[cfg(windows)]
        {
            let catalog_root = observed
                .iter()
                .find(|scope| scope.workspace_id == ROUTED_WORKSPACE_ID)
                .map(|scope| scope.root.as_str())
                .expect("the routed workspace is in the catalog");
            assert!(
                routed_root.contains('\\'),
                "the production spelling keeps native separators: {routed_root:?}"
            );
            assert_ne!(
                routed_root, catalog_root,
                "the two owner spellings differ on Windows before normalization"
            );
            assert_eq!(
                observed_root_for(&routed_root, &observed)
                    .map(|scope| scope.workspace_id.as_str()),
                Some(ROUTED_WORKSPACE_ID),
                "a natively spelled candidate path must still map to its scope"
            );
        }

        let unmapped_root = temp
            .path()
            .join("workspace-not-in-catalog")
            .to_string_lossy()
            .to_string();
        let rows = vec![
            candidate_row("session-routed", &routed_root),
            candidate_row("session-off", &off_root),
            candidate_row("session-unmapped", &unmapped_root),
        ];

        let split = partition_phase2_candidates(rows, &observed);

        assert_eq!(split.excluded.len(), 1);
        assert_eq!(split.excluded[0].session_id, "session-routed");
        assert_eq!(split.excluded[0].workspace_id, ROUTED_WORKSPACE_ID);
        assert_eq!(split.excluded[0].reason, "routed");
        assert_eq!(split.unmapped, 1, "the unmapped row is counted");
        assert_eq!(
            split
                .kept
                .iter()
                .map(|row| row.session_id.as_str())
                .collect::<Vec<_>>(),
            vec!["session-off", "session-unmapped"],
            "the off row and the unmapped row are kept in their original order"
        );

        // A stored path with one trailing separator names the same workspace, so it
        // maps to the same scope on every platform: excluded when that scope is routed,
        // kept when it is off.
        let trailing = |workspace_id: &str| {
            format!("{}{}", stored_root(workspace_id), std::path::MAIN_SEPARATOR)
        };
        let with_trailing_separator = vec![
            candidate_row("session-routed-trailing", &trailing(ROUTED_WORKSPACE_ID)),
            candidate_row("session-off-trailing", &trailing(OFF_WORKSPACE_ID)),
        ];
        let split = partition_phase2_candidates(with_trailing_separator, &observed);
        assert_eq!(
            split
                .excluded
                .iter()
                .map(|excluded| excluded.session_id.as_str())
                .collect::<Vec<_>>(),
            vec!["session-routed-trailing"],
            "a trailing separator must not turn a routed row into an unmapped one"
        );
        assert_eq!(
            split
                .kept
                .iter()
                .map(|row| row.session_id.as_str())
                .collect::<Vec<_>>(),
            vec!["session-off-trailing"],
            "the off row stays on the legacy chain whatever separator it was stored with"
        );
        assert_eq!(split.unmapped, 0);

        // An all-blocked list leaves nothing to consolidate: the pass stops before
        // persisting a selection, so those rows stay retryable evidence.
        let all_blocked = vec![candidate_row("session-routed-2", &routed_root)];
        let split = partition_phase2_candidates(all_blocked, &observed);
        assert!(split.kept.is_empty());
        assert_eq!(split.excluded.len(), 1);
        assert_eq!(split.unmapped, 0);
    }

    /// LP8a/A mapping: a stored path that two eligible catalog workspaces render
    /// identically is ambiguous, so it is kept on the legacy chain and counted as
    /// unmapped in every catalog order instead of being attributed to whichever id
    /// happens to sort first.
    ///
    /// The catalog owner keys its registry by workspace id and never rejects two records
    /// that share a root, so this shape is reachable in persisted data (the same folder
    /// opened under two ids, or a worktree record beside a parent at the same path). Both
    /// route combinations are exercised, because an ordering bug and a route bug can hide
    /// each other: one routed plus one off, and both routed.
    #[cfg(all(feature = "workspace-intelligence-host", feature = "test-support"))]
    #[tokio::test]
    async fn memory_phase2_partition_keeps_a_duplicate_catalog_root_unmapped_in_every_order() {
        use crate::service::workspace_intelligence::host_fixture;

        const DUP_OFF_THEN: &str = "workspace-dup-a";
        const DUP_ROUTED: &str = "workspace-dup-b";
        const UNIQUE_ROUTED: &str = "workspace-dup-unique";

        let temp = tempdir().unwrap();
        let paths = host_fixture::test_path_manager(temp.path());
        let shared_root = temp.path().join("shared-root");
        for workspace_id in [DUP_OFF_THEN, DUP_ROUTED] {
            host_fixture::seed_local_workspace(paths.as_ref(), workspace_id, &shared_root)
                .await
                .expect("the fixture seeds one local workspace");
        }
        let unique_root = temp.path().join("unique-root");
        host_fixture::seed_local_workspace(paths.as_ref(), UNIQUE_ROUTED, &unique_root)
            .await
            .expect("the fixture seeds a distinct workspace root");
        host_fixture::enable_workspace(paths.as_ref(), DUP_ROUTED)
            .await
            .expect("the fixture enables one duplicate");
        host_fixture::disable_workspace(paths.as_ref(), DUP_OFF_THEN, None)
            .await
            .expect("the fixture disables the other duplicate");
        host_fixture::enable_workspace(paths.as_ref(), UNIQUE_ROUTED)
            .await
            .expect("the fixture enables the distinct workspace");

        let observed = observe_phase2_scope_roots(paths.as_ref())
            .await
            .expect("the seeded catalog is readable");
        let mut duplicates: Vec<&ObservedScopeRoot> = observed
            .iter()
            .filter(|scope| scope.workspace_id.starts_with("workspace-dup-") && scope.workspace_id != UNIQUE_ROUTED)
            .collect();
        duplicates.sort_by(|left, right| left.workspace_id.cmp(&right.workspace_id));
        assert_eq!(duplicates.len(), 2, "both duplicates are observed");
        assert_eq!(
            duplicates[0].root, duplicates[1].root,
            "both records render one catalog root"
        );
        assert!(
            duplicates[0].route.permits_legacy_memory()
                && duplicates[1].route.blocks_legacy_chain(),
            "the fixture must observe one off and one routed duplicate"
        );

        // The production spelling a phase1 row carries: the native rendering of the
        // persisted workspace root, not the catalog's normalized string.
        let stored = |root: &std::path::Path| root.to_string_lossy().to_string();
        let ambiguous = candidate_row("session-ambiguous", &stored(&shared_root));
        let split = partition_phase2_candidates(vec![ambiguous.clone()], &observed);
        assert!(split.excluded.is_empty(), "an ambiguous root is never excluded");
        assert_eq!(
            split
                .kept
                .iter()
                .map(|row| row.session_id.as_str())
                .collect::<Vec<_>>(),
            vec!["session-ambiguous"],
            "an ambiguous row stays on the legacy chain"
        );
        assert_eq!(
            split.unmapped, 1,
            "the ambiguity is counted as unmapped, not attributed"
        );

        // Same records, reversed catalog order: the answer must not move. Sorted-id order
        // put the off duplicate first here, which is exactly the state that used to decide
        // the row by accident.
        let mut reversed = observed.clone();
        reversed.reverse();
        assert_eq!(
            partition_phase2_candidates(vec![ambiguous.clone()], &reversed),
            split,
            "the split must not depend on the order the catalog renders"
        );
        assert_eq!(
            observed_root_for(&stored(&shared_root), &observed),
            None,
            "no single scope may be named for an ambiguous root"
        );

        // Both duplicates routed: the row is still not attributed, so it is kept and
        // counted instead of being excluded on a guess about which id owns the path.
        host_fixture::enable_workspace(paths.as_ref(), DUP_OFF_THEN)
            .await
            .expect("the fixture enables the other duplicate");
        let both_routed = observe_phase2_scope_roots(paths.as_ref())
            .await
            .expect("the seeded catalog is still readable");
        let both_duplicates: Vec<&ObservedScopeRoot> = both_routed
            .iter()
            .filter(|scope| scope.workspace_id.starts_with("workspace-dup-") && scope.workspace_id != UNIQUE_ROUTED)
            .collect();
        assert_eq!(both_duplicates.len(), 2);
        assert!(
            both_duplicates
                .iter()
                .all(|scope| scope.route.blocks_legacy_chain()),
            "both duplicates are routed now"
        );
        let split = partition_phase2_candidates(vec![ambiguous.clone()], &both_routed);
        assert!(
            split.excluded.is_empty(),
            "two routed duplicates do not make the path attributable either"
        );
        assert_eq!(split.kept.len(), 1);
        assert_eq!(split.unmapped, 1);

        // The dispatch fence shares the same rule, so an ambiguous row cannot be
        // re-resolved: it is skipped rather than refused on a guess, even though one of
        // the duplicates switched on after the observation.
        assert_eq!(
            find_stale_selected_scope(paths.as_ref(), std::slice::from_ref(&ambiguous), &observed)
                .await,
            None,
            "an ambiguous row has no scope to re-observe"
        );

        // The distinct root still maps, so the ambiguity rule above did not turn every
        // candidate into an unmapped one.
        let unique = candidate_row("session-unique", &stored(&unique_root));
        let split = partition_phase2_candidates(vec![unique], &both_routed);
        assert_eq!(split.unmapped, 0);
        assert_eq!(split.excluded.len(), 1);
        assert_eq!(split.excluded[0].workspace_id, UNIQUE_ROUTED);
        assert_eq!(split.excluded[0].reason, "routed");
    }

    /// D26/AC-18: a workspace that switches between the candidate split and the
    /// dispatch makes the pass stale, so the consolidation agent never runs.
    ///
    /// The selected rows are built from the production spelling of the workspace root,
    /// so the re-resolved fence is exercised through the same lexical rule a real
    /// phase2 pass uses.
    #[cfg(all(feature = "workspace-intelligence-host", feature = "test-support"))]
    #[tokio::test]
    async fn memory_phase2_workspace_intelligence_dispatch_fence_refuses_a_scope_that_switched() {
        use crate::service::workspace_intelligence::host_fixture;

        const WORKSPACE_ID: &str = "workspace-phase2-switch";

        let temp = tempdir().unwrap();
        let paths = host_fixture::test_path_manager(temp.path());
        host_fixture::seed_local_workspace(
            paths.as_ref(),
            WORKSPACE_ID,
            &temp.path().join(WORKSPACE_ID),
        )
        .await
        .expect("the fixture seeds one local workspace");
        host_fixture::disable_workspace(paths.as_ref(), WORKSPACE_ID, None)
            .await
            .expect("the fixture disables the scope");

        let observed = observe_phase2_scope_roots(paths.as_ref())
            .await
            .expect("the seeded catalog is readable");
        let workspace_root = temp
            .path()
            .join(WORKSPACE_ID)
            .to_string_lossy()
            .to_string();
        let selected = vec![candidate_row("session-switch", &workspace_root)];
        assert_eq!(
            find_stale_selected_scope(paths.as_ref(), &selected, &observed).await,
            None,
            "a selected row of an off scope is not stale"
        );

        // The user switches the scope on while the pass runs, which is exactly the
        // in-flight case AC-18 refuses.
        host_fixture::enable_workspace(paths.as_ref(), WORKSPACE_ID)
            .await
            .expect("the fixture enables the scope");
        let stale = find_stale_selected_scope(paths.as_ref(), &selected, &observed)
            .await
            .expect("a selected row of a routed scope is stale");
        assert_eq!(stale.workspace_id, WORKSPACE_ID);
        assert_eq!(stale.observed_code, "recorded_off");
        assert_eq!(stale.current_code, "recorded_routed");
        assert_eq!(stale.observed_generation, Some(1));
        assert_eq!(stale.current_generation, Some(2));

        // D26 ABA: the user switches the scope off again before dispatch. The route is
        // `NotRouted` on both ends, so only the witness can reject the pass.
        host_fixture::disable_workspace(paths.as_ref(), WORKSPACE_ID, None)
            .await
            .expect("the fixture switches the scope off again");
        let stale = find_stale_selected_scope(paths.as_ref(), &selected, &observed)
            .await
            .expect("an OFF -> ON -> OFF sequence before dispatch is stale");
        assert_eq!(stale.observed_code, "recorded_off");
        assert_eq!(stale.current_code, "recorded_off");
        assert!(
            stale.current_generation > stale.observed_generation,
            "the witness must carry the advanced generation: observed={:?}, current={:?}",
            stale.observed_generation,
            stale.current_generation
        );

        // A row no observed scope maps to cannot be re-resolved and stays kept, the
        // same interim rule the candidate partition applies.
        let unmapped = vec![candidate_row(
            "session-unmapped",
            &temp
                .path()
                .join("workspace-not-in-catalog")
                .to_string_lossy()
                .to_string(),
        )];
        assert_eq!(
            find_stale_selected_scope(paths.as_ref(), &unmapped, &observed).await,
            None
        );
    }
}
