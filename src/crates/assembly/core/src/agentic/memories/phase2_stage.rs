//! The private phase 2 memory stage (R29 LP8).
//!
//! A phase 2 pass no longer consolidates inside the official memory root. It builds one
//! disposable stage beside it, hands that stage to the model, and publishes the finished
//! stage back through the owner publish primitive
//! ([`crate::agentic::memories::phase2_publish`]). This module owns the stage itself: how it
//! is created, seeded, diffed, stripped of its git baseline, published and removed.
//!
//! # What one stage is
//!
//! ```text
//! {temp_dir}/memory-phase2/mp2-<uuid>/     <- stage root, created per pass, never reused
//!   <the regular files of the official memory tree, byte for byte>
//!   .git/                                  <- a copy of the official baseline, stage-only
//!   raw_memories.md, rollout_summaries/**  <- rewritten for the current cohort
//!   phase2_workspace_diff.md               <- model-facing diff, never published
//! ```
//!
//! The official root itself receives no sync, no diff, no model write and no baseline reset
//! before the publish. The only write [`Phase2Stage::create`] performs there is creating the
//! root directory when it does not exist yet, which writes no content and is required for
//! the snapshot and the publish to address the same tree.
//!
//! # Why the official `.git` is copied into the stage
//!
//! The legacy phase 2 diff is "what changed since the last commit of the memory workspace".
//! That baseline lives in the official `.git`. Copying it into the stage keeps the diff
//! semantics identical to the pre-stage behavior: a hand-written note or an edited memory
//! output is a change, and the seeded ad hoc instructions of a fresh tree are an addition.
//! A stage without a baseline (an official root that never had one) falls back to the
//! existing behavior: the baseline is the stage's current content.
//!
//! The copy is stage-only. It is removed again
//! ([`Phase2Stage::remove_stage_git_metadata`]) before the model runs, because the object
//! store still contains the bytes of the previous cohort's `raw_memories.md` and
//! `rollout_summaries/**`; a model that could read those objects would be re-fed exactly the
//! rows the model-facing diff deliberately excludes.
//!
//! # Historical official output is not the current cohort
//!
//! The snapshot copies every regular file of the official tree, so a stage also holds the
//! `MEMORY.md`, `memory_summary.md` and `skills/**` an earlier pass wrote. Those files are
//! official **model outputs**, and this pass exists to maintain them: a phase 2 turn updates
//! these artifacts incrementally instead of rebuilding them from nothing. Their bytes may well
//! consolidate rows of a workspace scope that has since switched to the new memory path. That
//! is historical official memory, not cohort input: D26 breaks a switched scope's legacy chain
//! at collection, candidate building, consolidation and injection (the runtime-chain and
//! rule-surface breaks of the workspace-intelligence design, §9.1.7), and R30 keeps what an
//! earlier pass already wrote instead of moving, resetting or deleting it (`D26`/R30: a switch
//! moves nothing, resets nothing and deletes nothing, and no old record is re-injected).
//! Neither contract asks a later pass to erase the official tree's own consolidated history.
//!
//! The current cohort's bytes are the selected rows and nothing else, and they enter the stage
//! in exactly one place, [`Phase2Stage::sync_inputs`]: it overwrites `raw_memories.md` with the
//! selected rows and prunes every `rollout_summaries/**` file outside that cohort. The
//! model-facing diff ([`Phase2Stage::diff`]) drops those paths from both halves, and the copied
//! `.git` object store that still holds the previous cohort's bytes is removed before the model
//! starts ([`Phase2Stage::remove_stage_git_metadata`]). The runner calls
//! [`Phase2Stage::sync_inputs`] on every pass, a pass that selected no rows included, so an
//! empty cohort is authoritative empty: the stage then holds the owner's empty
//! `raw_memories.md` marker and no out-of-cohort `rollout_summaries/**`. No previous-cohort
//! derived input therefore reaches the model — not through a derived input, not through the
//! diff and not through a git object. The historical model outputs above stay visible because
//! they are the memory this pass maintains.
//!
//! # Bounded failure, never a partial success
//!
//! Every step either completes or returns an error. [`Phase2Stage::publish`] returns the
//! publish primitive's outcome unchanged: `Published`, `Refused` or `Failed`. The caller
//! settles the job from that answer. A `Failed` publish may have written some files; nothing
//! here rolls that back, and nothing here ever deletes user data, the official root or a
//! sibling stage.

use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};

use log::{debug, warn};
use openbitfun_services_core::bounded_fs::is_symlink_or_reparse;
use uuid::Uuid;

use crate::agentic::memories::db::MemoryRow;
use crate::agentic::memories::phase2_publish::{
    copy_snapshot_files_to_stage, fingerprint_stage_paths, fingerprint_stage_tree,
    is_phase2_derived_input, publish_phase2_stage, snapshot_official_memory_root,
    Phase2FileFingerprint, Phase2OfficialSnapshot, Phase2PublishOutcome, Phase2PublishRequest,
    Phase2ScopeWitness,
};
use crate::agentic::memories::workspace::{
    ad_hoc_instructions_file, filter_memory_workspace_diff, memory_workspace_diff,
    prepare_memory_workspace, sync_phase2_workspace_inputs, write_workspace_diff,
    MemoryWorkspaceDiff, AD_HOC_EXTENSION_NAME, AD_HOC_INSTRUCTIONS, AD_HOC_INSTRUCTIONS_FILE_NAME,
    MEMORY_EXTENSIONS_DIR_NAME, ROLLOUT_SUMMARIES_DIR_NAME,
};
use crate::infrastructure::PathManager;
use crate::util::errors::{OpenBitFunError, OpenBitFunResult};

/// Directory below the runtime temp root that holds every phase 2 stage.
const MEMORY_PHASE2_STAGE_DIR_NAME: &str = "memory-phase2";

/// Prefix of one stage root. The remainder is a fresh UUID, so two passes can never share a
/// directory and a stale stage can never be mistaken for the live one.
const MEMORY_PHASE2_STAGE_PREFIX: &str = "mp2-";

/// The official memory baseline directory copied into the stage.
const GIT_DIR_NAME: &str = ".git";

/// What produced the stage that is being published.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Phase2StagePublishKind {
    /// A consolidation model turn produced this stage, so both root model outputs must exist
    /// in it. A model that forgot or deleted one cannot turn that into a successful publish.
    ModelRun,
    /// No model ran: the stage carries only owner-computed bytes, so neither root model
    /// output is required and neither is created.
    OwnerSeedOnly,
}

impl Phase2StagePublishKind {
    /// Whether the publish must require `MEMORY.md` and `memory_summary.md`.
    fn require_model_outputs(self) -> bool {
        matches!(self, Self::ModelRun)
    }
}

/// The runtime-only owner scope fence one stage publishes under.
///
/// The two fields are independent facts and the runner computes both:
///
/// - `witnesses` holds one control observation per selected workspace that maps to an
///   observed scope, ascending by workspace id.
/// - `allow_empty_scope_witness` is the no-cohort exemption. It is `true` only when the pass
///   has no selected legacy input cohort that maps to a known scope: no selected row at all,
///   or every selected row unmapped under the approved A mapping. It is **not** derived from
///   `witnesses.is_empty()`: an empty witness list together with a mapped cohort is a missing
///   fence, not an exemption, so the stage must let the publish refuse it.
pub(crate) struct Phase2StageScope {
    witnesses: Vec<Phase2ScopeWitness>,
    allow_empty_scope_witness: bool,
}

impl Phase2StageScope {
    pub(crate) fn new(
        witnesses: Vec<Phase2ScopeWitness>,
        allow_empty_scope_witness: bool,
    ) -> Self {
        Self {
            witnesses,
            allow_empty_scope_witness,
        }
    }

    /// Every witness the publish re-observes under its own control lock.
    fn witnesses(&self) -> &[Phase2ScopeWitness] {
        &self.witnesses
    }
}

/// One disposable phase 2 stage.
///
/// The value owns its stage root: dropping it removes the directory as a best-effort
/// backstop, and [`Phase2Stage::cleanup`] removes it explicitly. It never holds an official
/// path it may delete.
pub(crate) struct Phase2Stage {
    stage_root: PathBuf,
    official_root: PathBuf,
    official_snapshot: Phase2OfficialSnapshot,
    scope: Phase2StageScope,
    derived_snapshot: BTreeMap<String, String>,
    owner_removed_derived_inputs: BTreeMap<String, String>,
    allowed_owner_additions: BTreeMap<String, String>,
    removed: bool,
}

impl Phase2Stage {
    /// Creates and seeds one stage for a phase 2 pass.
    ///
    /// The stage root is proven to be outside the official root **before it is created**, and
    /// the proof runs on the not-yet-existing path by canonicalizing its deepest existing
    /// ancestor. A misconfigured runtime temp root can therefore never produce a stage that
    /// overlaps the official memory root, and a refused pass can never reach a cleanup that
    /// would delete an official tree.
    ///
    /// The official tree is then read, so the stage describes exactly the bytes the pass
    /// started from, and everything the stage needs is written below the runtime temp root.
    ///
    /// What the copy carries is the official tree's own history: the `MEMORY.md`,
    /// `memory_summary.md` and `skills/**` an earlier pass wrote are model-visible in the stage
    /// unchanged. They are historical official model output, not the current cohort (see the
    /// module docs); [`Self::sync_inputs`] is the only writer of cohort bytes, and the caller
    /// runs it on every pass, so a previous cohort's derived inputs never survive into the model
    /// turn.
    pub(crate) async fn create(
        paths: &PathManager,
        official_root: &Path,
        scope: Phase2StageScope,
    ) -> OpenBitFunResult<Self> {
        ensure_official_root(official_root)?;

        let stage_root = paths
            .temp_dir()
            .join(MEMORY_PHASE2_STAGE_DIR_NAME)
            .join(format!("{MEMORY_PHASE2_STAGE_PREFIX}{}", Uuid::new_v4()));
        // Reject an overlapping location before a single directory exists. Nothing below this
        // line can name a tree the official root also owns, so every later cleanup is confined
        // to a stage this call created.
        ensure_stage_is_outside_official(official_root, &stage_root)?;

        if let Err(error) = tokio::fs::create_dir_all(&stage_root).await {
            // The location is proven disjoint, so a partial creation is temp garbage and never
            // user data.
            let _ = remove_stage_tree(&stage_root);
            return Err(io_error(
                "Failed to create the memory phase2 stage root",
                &stage_root,
                error,
            ));
        }
        // Re-verify the tree that now exists: a `memory-phase2` entry swapped for a link
        // between the proof and the creation is caught here. A failure leaves the directory in
        // place instead of removing it, because the path no longer provably names a tree this
        // call created.
        if let Err(error) = ensure_stage_is_outside_official(official_root, &stage_root) {
            warn!(
                "Memory phase2 stage root left in place after the post-creation location check failed: official_root={}, stage_root={}",
                official_root.display(),
                stage_root.display()
            );
            return Err(error);
        }

        let stage_root_for_task = stage_root.clone();
        let official_for_task = official_root.to_path_buf();
        // One blocking step: read the official tree, then build the stage from exactly that
        // snapshot. Nothing in it writes the official root.
        let seeded = tokio::task::spawn_blocking(move || -> OpenBitFunResult<Phase2OfficialSnapshot> {
            let snapshot = snapshot_official_memory_root(&official_for_task)?;
            copy_snapshot_files_to_stage(&snapshot, &stage_root_for_task)?;
            copy_git_metadata(&official_for_task, &stage_root_for_task)?;
            Ok(snapshot)
        })
        .await
        .map_err(|error| {
            OpenBitFunError::service(format!("Memory phase2 stage seeding task failed: {error}"))
        })
        .and_then(|seeded| seeded);

        let mut stage = match seeded {
            Ok(official_snapshot) => Self {
                stage_root,
                official_root: official_root.to_path_buf(),
                official_snapshot,
                scope,
                derived_snapshot: BTreeMap::new(),
                owner_removed_derived_inputs: BTreeMap::new(),
                allowed_owner_additions: BTreeMap::new(),
                removed: false,
            },
            Err(error) => {
                // This call created the stage root and it is proven outside the official
                // root, so removing a partial seed is confined to our own tree.
                let _ = remove_stage_tree(&stage_root);
                return Err(error);
            }
        };
        if let Err(error) = stage.prepare().await {
            stage.cleanup().await;
            return Err(error);
        }
        Ok(stage)
    }

    /// The stage root the model works in.
    pub(crate) fn root(&self) -> &Path {
        &self.stage_root
    }

    /// The official snapshot the stage was seeded from.
    pub(crate) fn official_snapshot(&self) -> &Phase2OfficialSnapshot {
        &self.official_snapshot
    }

    /// Owner-computed fingerprints of the stage's `raw_memories.md` and
    /// `rollout_summaries/**`, as the publish records them.
    pub(crate) fn derived_snapshot(&self) -> &BTreeMap<String, String> {
        &self.derived_snapshot
    }

    /// Whether the publish may proceed without a scope witness.
    ///
    /// This is the runner's answer, not something the stage infers from an empty witness
    /// list: a pass whose selected cohort maps to a known scope must present that scope's
    /// witness, and an empty list then makes the publish refuse instead of exempting it.
    pub(crate) fn allow_empty_scope_witness(&self) -> bool {
        self.scope.allow_empty_scope_witness
    }

    /// How many runtime-only scope witnesses this stage publishes under.
    #[cfg(test)]
    fn scope_witness_count_for_tests(&self) -> usize {
        self.scope.witnesses().len()
    }

    /// Official rollout summaries the owner's sync pruned out of this stage.
    #[cfg(test)]
    fn owner_removed_derived_inputs_for_tests(&self) -> &BTreeMap<String, String> {
        &self.owner_removed_derived_inputs
    }

    /// Rewrites the stage's owner-derived inputs for the current cohort.
    ///
    /// Only the selected rows are written: `sync_phase2_workspace_inputs` overwrites
    /// `raw_memories.md` from those rows and prunes every other rollout summary, so a row that
    /// is not in this cohort cannot survive in the stage. The caller runs this on every pass,
    /// including a pass that selected no rows: an empty cohort is authoritative empty — the
    /// stage keeps the owner's empty raw marker and no out-of-cohort rollout summary — never
    /// "keep the previous cohort's inputs". This is the one place current-cohort bytes enter the
    /// stage; it never rewrites the historical official model outputs (`MEMORY.md`,
    /// `memory_summary.md`, `skills/**`), which are the memory the pass maintains rather than
    /// cohort input (see the module docs). The fingerprints recorded afterwards are the bytes
    /// the publish will require, which is why a model edit of a derived input can never be
    /// published.
    pub(crate) async fn sync_inputs(&mut self, rows: &[MemoryRow]) -> OpenBitFunResult<()> {
        sync_phase2_workspace_inputs(&self.stage_root, rows).await?;
        self.derived_snapshot = stage_derived_input_fingerprints(&self.stage_root).await?;
        self.record_owner_removed_derived_inputs();
        debug!(
            "Memory phase2 stage derived inputs recorded: stage_root={}, derived_input_count={}, owner_removed_derived_input_count={}",
            self.stage_root.display(),
            self.derived_snapshot.len(),
            self.owner_removed_derived_inputs.len()
        );
        Ok(())
    }

    /// Computes the stage diff as `(full, model_facing)`.
    ///
    /// `full` decides the pass: it is what tells "nothing changed", "only the ad hoc seed
    /// changed" and "there is work for the model" apart, and it still contains the
    /// owner-derived inputs because the stage rewrote them. `model_facing` is the same value
    /// with every owner-derived input removed from both halves, and it is the only value that
    /// is ever written into `phase2_workspace_diff.md`.
    ///
    /// Neither value is a channel for previous-cohort bytes. The historical official model
    /// outputs are not cohort inputs either: an unchanged model output is not a diff entry at
    /// all, and an edited one is a real change the pass must propagate.
    pub(crate) async fn diff(
        &self,
    ) -> OpenBitFunResult<(MemoryWorkspaceDiff, MemoryWorkspaceDiff)> {
        let full = memory_workspace_diff(&self.stage_root).await?;
        let model_facing = filter_memory_workspace_diff(&full);
        Ok((full, model_facing))
    }

    /// Writes the model-facing diff into the stage.
    pub(crate) async fn write_model_diff(
        &self,
        diff: &MemoryWorkspaceDiff,
    ) -> OpenBitFunResult<()> {
        write_workspace_diff(&self.stage_root, diff).await
    }

    /// Removes the copied official git baseline from the stage.
    ///
    /// This runs after the diff was computed and before the model starts. The stage keeps
    /// the official baseline's object store until then, and that store still holds the
    /// previous cohort's `raw_memories.md` and `rollout_summaries/**` bytes. Leaving it in
    /// place would hand the model the exact content the model-facing diff excludes.
    ///
    /// A failure here fails the pass: a stage whose baseline cannot be removed is not a tree
    /// a model may be pointed at.
    pub(crate) async fn remove_stage_git_metadata(&self) -> OpenBitFunResult<()> {
        let git_root = self.stage_root.join(GIT_DIR_NAME);
        let metadata = match std::fs::symlink_metadata(&git_root) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => {
                return Err(io_error(
                    "Failed to inspect the memory phase2 stage git metadata",
                    &git_root,
                    error,
                ))
            }
        };
        if is_symlink_or_reparse(&metadata) {
            return Err(OpenBitFunError::io(format!(
                "Refusing to remove linked memory phase2 stage git metadata: {}",
                git_root.display()
            )));
        }
        let removal_root = git_root.clone();
        let is_directory = metadata.is_dir();
        let removed = tokio::task::spawn_blocking(move || {
            if is_directory {
                remove_stage_tree(&removal_root)
            } else {
                std::fs::remove_file(&removal_root)
            }
        })
        .await
        .map_err(|error| {
            OpenBitFunError::service(format!(
                "Memory phase2 stage git metadata removal task failed: {error}"
            ))
        })?;
        removed.map_err(|error| {
            io_error(
                "Failed to remove the memory phase2 stage git metadata",
                &git_root,
                error,
            )
        })?;

        match std::fs::symlink_metadata(&git_root) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            _ => Err(OpenBitFunError::io(format!(
                "The memory phase2 stage git metadata is still present after removal: {}",
                git_root.display()
            ))),
        }
    }

    /// Publishes the finished stage through the owner publish primitive.
    ///
    /// The request carries the official snapshot, the recorded derived input fingerprints,
    /// the runtime-only scope witnesses and the one owner-seeded immutable addition the
    /// official tree does not hold yet. `kind` states whether a model produced this stage,
    /// which decides whether both root model outputs must exist.
    ///
    /// Nothing is written by this call unless the primitive answers `Published`; a `Refused`
    /// result wrote nothing and a `Failed` result may have written some files. This is a
    /// per-file publish, not one transaction, and there is no rollback.
    pub(crate) async fn publish(
        &self,
        paths: &PathManager,
        kind: Phase2StagePublishKind,
    ) -> Phase2PublishOutcome {
        publish_phase2_stage(Phase2PublishRequest {
            official_root: &self.official_root,
            stage_root: &self.stage_root,
            official_snapshot: &self.official_snapshot,
            derived_snapshot: &self.derived_snapshot,
            scopes: self.scope.witnesses(),
            paths,
            allowed_owner_additions: &self.allowed_owner_additions,
            owner_removed_derived_inputs: &self.owner_removed_derived_inputs,
            allow_empty_scope_witness: self.allow_empty_scope_witness(),
            require_model_outputs: kind.require_model_outputs(),
        })
        .await
    }

    /// Removes this stage root. Never touches the official root or a sibling stage.
    pub(crate) async fn cleanup(&mut self) {
        self.remove_root();
    }

    /// Seeds the ad hoc extension, keeps the copied baseline and records what the publish
    /// must later require.
    async fn prepare(&mut self) -> OpenBitFunResult<()> {
        prepare_memory_workspace(&self.stage_root).await?;
        self.derived_snapshot = stage_derived_input_fingerprints(&self.stage_root).await?;
        self.record_owner_removed_derived_inputs();
        self.allowed_owner_additions = self.owner_seed_additions()?;
        Ok(())
    }

    /// Records the official rollout summaries the owner's own sync pruned from the stage.
    ///
    /// The stage is seeded from the official tree and then rewritten for the current cohort,
    /// so every official `rollout_summaries/**` file that is no longer in the stage was
    /// removed by the owner's sync — not by the model, because this is recorded immediately
    /// after the sync and before the model ever sees the stage.
    ///
    /// Without this set the publish would classify such a file as an official derived input
    /// that the stage lost and refuse every pass with `derived_input_changed`, which would
    /// deadlock phase 2 on the first cohort change: an aged-out row, a retention cap, a
    /// polluted previous cohort or an upgrade leftover. The set is the owner's own pre-model
    /// removal channel, and `phase2_publish` re-validates every entry against the official
    /// snapshot hash, the stage and the recorded derived fingerprints before it accepts it.
    ///
    /// `raw_memories.md` is deliberately never collected here: it is always rewritten from the
    /// owner's current bytes, so it travels through the normal write path.
    fn record_owner_removed_derived_inputs(&mut self) {
        let prefix = format!("{ROLLOUT_SUMMARIES_DIR_NAME}/");
        self.owner_removed_derived_inputs = self
            .official_snapshot
            .files()
            .iter()
            .filter(|(relative, _)| relative.starts_with(&prefix))
            .filter(|(relative, _)| !self.derived_snapshot.contains_key(*relative))
            .map(|(relative, fingerprint)| (relative.to_string(), fingerprint.sha256_hex()))
            .collect();
    }

    /// The one immutable addition the owner itself put into the stage.
    ///
    /// `prepare_memory_workspace` seeds `extensions/ad_hoc/instructions.md` when it is
    /// missing. On a tree that never had it, that seed is a stage addition the publish would
    /// otherwise refuse as a model edit of hand-written input. It is declared only when the
    /// official tree does not hold the path yet **and** the stage still carries exactly the
    /// owner's seed bytes; any other content stays undeclared and the publish refuses it.
    fn owner_seed_additions(&self) -> OpenBitFunResult<BTreeMap<String, String>> {
        let mut additions = BTreeMap::new();
        let relative = ad_hoc_instructions_relative_path();
        if self.official_snapshot.fingerprint(&relative).is_some() {
            return Ok(additions);
        }

        let path = ad_hoc_instructions_file(&self.stage_root);
        let bytes = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(additions),
            Err(error) => {
                return Err(io_error(
                    "Failed to read the memory phase2 stage ad hoc instructions",
                    &path,
                    error,
                ))
            }
        };
        if bytes != AD_HOC_INSTRUCTIONS.as_bytes() {
            debug!(
                "Memory phase2 stage ad hoc instructions are not the owner seed and are not declared publishable: stage_root={}",
                self.stage_root.display()
            );
            return Ok(additions);
        }

        additions.insert(
            relative,
            Phase2FileFingerprint::from_bytes(&bytes).sha256_hex(),
        );
        Ok(additions)
    }

    fn remove_root(&mut self) {
        if self.removed {
            return;
        }
        self.removed = true;
        match remove_stage_tree(&self.stage_root) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => warn!(
                "Failed to remove the memory phase2 stage root: stage_root={}, error={}",
                self.stage_root.display(),
                error
            ),
        }
    }
}

impl Drop for Phase2Stage {
    fn drop(&mut self) {
        // Backstop only: the runner calls `cleanup` on every path it can reach. A stage root
        // that outlives its run is bounded garbage below the temp root, never user data.
        self.remove_root();
    }
}

/// The relative path of the seeded ad hoc instructions inside a memory tree.
fn ad_hoc_instructions_relative_path() -> String {
    format!(
        "{MEMORY_EXTENSIONS_DIR_NAME}/{AD_HOC_EXTENSION_NAME}/{AD_HOC_INSTRUCTIONS_FILE_NAME}"
    )
}

/// Fingerprints every owner-derived input the stage currently holds.
async fn stage_derived_input_fingerprints(
    stage_root: &Path,
) -> OpenBitFunResult<BTreeMap<String, String>> {
    let stage_root = stage_root.to_path_buf();
    tokio::task::spawn_blocking(move || -> OpenBitFunResult<BTreeMap<String, String>> {
        let tree = fingerprint_stage_tree(&stage_root)?;
        let mut paths: Vec<String> = tree
            .keys()
            .filter(|relative| is_phase2_derived_input(relative))
            .cloned()
            .collect();
        paths.sort();
        fingerprint_stage_paths(&stage_root, &paths)
    })
    .await
    .map_err(|error| {
        OpenBitFunError::service(format!(
            "Memory phase2 stage derived input fingerprint task failed: {error}"
        ))
    })?
}

/// The official root must be a plain directory for the snapshot and the publish to address
/// the same tree.
///
/// Creating it when it is missing is the only write this module performs on the official
/// side before a publish, and it writes no content. A linked or non-directory root is
/// refused instead of followed.
fn ensure_official_root(official_root: &Path) -> OpenBitFunResult<()> {
    match std::fs::symlink_metadata(official_root) {
        Ok(metadata) => {
            if is_symlink_or_reparse(&metadata) {
                return Err(OpenBitFunError::io(format!(
                    "Refusing a linked memory official root: {}",
                    official_root.display()
                )));
            }
            if !metadata.is_dir() {
                return Err(OpenBitFunError::io(format!(
                    "A memory official root is not a directory: {}",
                    official_root.display()
                )));
            }
            Ok(())
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            std::fs::create_dir_all(official_root).map_err(|error| {
                io_error(
                    "Failed to create the memory official root",
                    official_root,
                    error,
                )
            })
        }
        Err(error) => Err(io_error(
            "Failed to inspect the memory official root",
            official_root,
            error,
        )),
    }
}

/// Proves a stage root is a different tree from the official root.
///
/// The comparison runs twice on purpose: once on the lexically normalized paths, so a `..`
/// segment cannot hide an overlap, and once on the canonical spelling of the deepest existing
/// ancestor, so a link in either path cannot hide one either. The stage root does not have to
/// exist yet: the canonical form of a missing tail is rebuilt on top of the ancestor that
/// does, which is what lets [`Phase2Stage::create`] refuse an overlapping location before it
/// creates a single directory.
fn ensure_stage_is_outside_official(
    official_root: &Path,
    stage_root: &Path,
) -> OpenBitFunResult<()> {
    let lexical_official = lexical_normalize_path(official_root);
    let lexical_stage = lexical_normalize_path(stage_root);
    if let Some(reason) = memory_root_overlap_reason(&lexical_stage, &lexical_official) {
        return Err(stage_overlap_error(stage_root, official_root, reason));
    }

    let canonical_official = canonicalize_with_existing_ancestor(official_root);
    let canonical_stage = canonicalize_with_existing_ancestor(stage_root);
    if let Some(reason) = memory_root_overlap_reason(&canonical_stage, &canonical_official) {
        return Err(stage_overlap_error(stage_root, official_root, reason));
    }
    Ok(())
}

fn stage_overlap_error(stage_root: &Path, official_root: &Path, reason: &'static str) -> OpenBitFunError {
    OpenBitFunError::io(format!(
        "Refusing a memory phase2 stage {} for the official root {}: {}",
        stage_root.display(),
        official_root.display(),
        reason
    ))
}

/// Why two roots may not be used together, or `None` when they are disjoint.
fn memory_root_overlap_reason(stage: &Path, official: &Path) -> Option<&'static str> {
    if paths_are_equivalent(stage, official) {
        return Some("it equals the official memory root");
    }
    if path_is_within_root(stage, official) {
        return Some("it is nested under the official memory root");
    }
    if path_is_within_root(official, stage) {
        return Some("it contains the official memory root");
    }
    None
}

/// Resolves `.` and `..` components without touching the filesystem.
fn lexical_normalize_path(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if path_is_filesystem_root(&normalized) {
                    continue;
                }
                if !normalized.pop() {
                    normalized.push("..");
                }
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    normalized
}

fn path_is_filesystem_root(path: &Path) -> bool {
    let mut components = path.components();
    match components.next() {
        Some(Component::RootDir) => components.next().is_none(),
        Some(Component::Prefix(_)) => {
            matches!(components.next(), Some(Component::RootDir))
                && components.next().is_none()
        }
        _ => false,
    }
}

fn path_component_eq(left: &std::ffi::OsStr, right: &std::ffi::OsStr) -> bool {
    if cfg!(windows) {
        left.eq_ignore_ascii_case(right)
    } else {
        left == right
    }
}

/// Whether `candidate` is `root` itself or lives below it.
fn path_is_within_root(candidate: &Path, root: &Path) -> bool {
    let root = lexical_normalize_path(root);
    if root.as_os_str().is_empty() {
        return false;
    }
    let candidate = lexical_normalize_path(candidate);
    let mut candidate_components = candidate.components();
    for root_component in root.components() {
        let Some(candidate_component) = candidate_components.next() else {
            return false;
        };
        if !path_component_eq(candidate_component.as_os_str(), root_component.as_os_str()) {
            return false;
        }
    }
    true
}

fn paths_are_equivalent(left: &Path, right: &Path) -> bool {
    path_is_within_root(left, right) && path_is_within_root(right, left)
}

/// Canonicalizes the deepest existing ancestor and reattaches the missing tail.
fn canonicalize_with_existing_ancestor(path: &Path) -> PathBuf {
    let mut missing: Vec<std::ffi::OsString> = Vec::new();
    let mut current = path.to_path_buf();
    loop {
        if let Ok(canonical) = dunce::canonicalize(&current) {
            let mut resolved = canonical;
            for part in missing.iter().rev() {
                resolved.push(part);
            }
            return resolved;
        }
        match (current.file_name(), current.parent()) {
            (Some(name), Some(parent)) if !parent.as_os_str().is_empty() => {
                missing.push(name.to_os_string());
                current = parent.to_path_buf();
            }
            _ => return path.to_path_buf(),
        }
    }
}

/// Copies the official memory baseline into the stage when the official root has one.
///
/// The copy is strict: a link, a reparse point or a non-regular entry anywhere in the
/// metadata is refused instead of followed, so a stage can never be built from content
/// outside the official tree. An absent baseline is not an error; it only means the stage
/// baseline is the stage's current content, exactly as the pre-stage behavior did.
fn copy_git_metadata(official_root: &Path, stage_root: &Path) -> OpenBitFunResult<bool> {
    let source = official_root.join(GIT_DIR_NAME);
    let metadata = match std::fs::symlink_metadata(&source) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            debug!(
                "Memory phase2 stage created without an official git baseline: official_root={}",
                official_root.display()
            );
            return Ok(false);
        }
        Err(error) => {
            return Err(io_error(
                "Failed to inspect the official memory git metadata",
                &source,
                error,
            ))
        }
    };
    if is_symlink_or_reparse(&metadata) || !metadata.is_dir() {
        return Err(OpenBitFunError::io(format!(
            "Refusing official memory git metadata that is not a plain directory: {}",
            source.display()
        )));
    }

    copy_directory_tree(&source, &stage_root.join(GIT_DIR_NAME))?;
    Ok(true)
}

/// Copies one directory tree strictly, refusing links and non-regular entries.
fn copy_directory_tree(source: &Path, target: &Path) -> OpenBitFunResult<()> {
    std::fs::create_dir_all(target).map_err(|error| {
        io_error(
            "Failed to create a memory phase2 stage directory",
            target,
            error,
        )
    })?;

    let entries = std::fs::read_dir(source).map_err(|error| {
        io_error(
            "Failed to read a memory baseline metadata directory",
            source,
            error,
        )
    })?;
    for entry in entries {
        let entry = entry.map_err(|error| {
            io_error(
                "Failed to scan a memory baseline metadata directory",
                source,
                error,
            )
        })?;
        let path = entry.path();
        let target_path = target.join(entry.file_name());
        let metadata = std::fs::symlink_metadata(&path).map_err(|error| {
            io_error("Failed to inspect memory baseline metadata", &path, error)
        })?;
        if is_symlink_or_reparse(&metadata) {
            return Err(OpenBitFunError::io(format!(
                "Refusing linked memory baseline metadata: {}",
                path.display()
            )));
        }
        if metadata.is_dir() {
            copy_directory_tree(&path, &target_path)?;
            continue;
        }
        if !metadata.is_file() {
            return Err(OpenBitFunError::io(format!(
                "Refusing non-regular memory baseline metadata: {}",
                path.display()
            )));
        }
        std::fs::copy(&path, &target_path).map_err(|error| {
            io_error(
                "Failed to copy a memory baseline metadata file",
                &target_path,
                error,
            )
        })?;
    }
    Ok(())
}

/// Removes one stage directory tree.
///
/// A copied `.git` carries read-only object files, and Windows refuses to delete a read-only
/// file, so every entry is made writable first. Only a stage root this module created is ever
/// passed here.
fn remove_stage_tree(path: &Path) -> std::io::Result<()> {
    let _ = make_tree_deletable(path);
    std::fs::remove_dir_all(path)
}

/// Clears the read-only attribute of one tree, recursively. Best effort by design: the
/// removal that follows reports the real reason when it still cannot delete an entry.
fn make_tree_deletable(path: &Path) -> std::io::Result<()> {
    let metadata = std::fs::symlink_metadata(path)?;
    if is_symlink_or_reparse(&metadata) {
        return Ok(());
    }
    if metadata.permissions().readonly() {
        let mut permissions = metadata.permissions();
        permissions.set_readonly(false);
        std::fs::set_permissions(path, permissions)?;
    }
    if metadata.is_dir() {
        for entry in std::fs::read_dir(path)? {
            let entry = entry?;
            let _ = make_tree_deletable(&entry.path());
        }
    }
    Ok(())
}

fn io_error(context: &str, path: &Path, error: std::io::Error) -> OpenBitFunError {
    OpenBitFunError::io(format!("{context} {}: {error}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agentic::memories::workspace::{
        ensure_memory_workspace, memory_index_file, memory_summary_file, phase2_workspace_diff_file,
        raw_memories_file, rollout_summaries_dir, rollout_summary_file_name, RAW_MEMORIES_FILENAME,
    };
    use tempfile::tempdir;

    fn no_record_witness(workspace_id: &str) -> Phase2ScopeWitness {
        Phase2ScopeWitness::new(
            workspace_id,
            crate::service::workspace_intelligence::scoped_read::LegacyScopeObservation::no_record(
                workspace_id,
            ),
        )
    }

    fn memory_row(session_id: &str) -> MemoryRow {
        MemoryRow {
            session_id: session_id.to_string(),
            workspace_path: "/workspace".to_string(),
            rollout_path: format!("/workspace/sessions/{session_id}"),
            source_updated_at_unix_secs: 200,
            raw_memory: format!("memory for {session_id}"),
            rollout_summary: format!("summary for {session_id}"),
            rollout_slug: Some(format!("slug-{session_id}")),
            generated_at_unix_secs: 201,
            usage_count: 0,
            last_usage_unix_secs: None,
            selected_for_phase2: 0,
            selected_for_phase2_source_updated_at: None,
        }
    }

    /// The official memory workspace of a tree that already ran phase 2 once: both model
    /// outputs, a hand-written note and a committed baseline.
    async fn prepared_official_root(root: &Path) {
        ensure_memory_workspace(root).await.unwrap();
        tokio::fs::write(memory_index_file(root), "# MEMORY.md\n\nold index\n")
            .await
            .unwrap();
        tokio::fs::write(
            crate::agentic::memories::workspace::memory_summary_file(root),
            "old summary\n",
        )
        .await
        .unwrap();
        prepare_memory_workspace(root).await.unwrap();
    }

    /// Every regular file below `root` as `(relative path, text)`, sorted by path.
    ///
    /// This is the model's whole view of a stage: the tool path policy allows read, write,
    /// edit and delete only below the stage root, and `{MEMORY_ROOT}` renders the stage, so a
    /// byte that is not in this list is not reachable by the consolidation turn.
    fn stage_text_files(root: &Path) -> Vec<(String, String)> {
        let mut files = Vec::new();
        let mut pending = vec![root.to_path_buf()];
        while let Some(directory) = pending.pop() {
            let entries = std::fs::read_dir(&directory).expect("the stage tree is readable");
            for entry in entries {
                let path = entry.expect("the stage entry is readable").path();
                if path.is_dir() {
                    pending.push(path);
                    continue;
                }
                let relative = path
                    .strip_prefix(root)
                    .expect("the entry is below the stage root")
                    .to_string_lossy()
                    .replace('\\', "/");
                let bytes = std::fs::read(&path).expect("the stage file is readable");
                files.push((relative, String::from_utf8_lossy(&bytes).into_owned()));
            }
        }
        files.sort();
        files
    }

    /// The relative paths of `files` whose text contains `marker`.
    fn files_containing(files: &[(String, String)], marker: &str) -> Vec<String> {
        files
            .iter()
            .filter(|(_, text)| text.contains(marker))
            .map(|(path, _)| path.clone())
            .collect()
    }

    #[tokio::test]
    async fn phase2_stage_is_seeded_from_the_snapshot_and_keeps_the_official_baseline() {
        let temp = tempdir().unwrap();
        let user_root = temp.path().join("user");
        let paths = PathManager::with_user_root_for_tests(user_root);
        let official = temp.path().join("memories");
        prepared_official_root(&official).await;
        let official_before = std::fs::read(memory_index_file(&official)).unwrap();

        let mut stage = Phase2Stage::create(
            &paths,
            &official,
            Phase2StageScope::new(Vec::new(), true),
        )
            .await
            .expect("the stage is created");

        assert!(
            stage.root().starts_with(paths.temp_dir()),
            "the stage lives below the runtime temp root: {:?}",
            stage.root()
        );
        assert_ne!(stage.root(), official.as_path());
        assert_eq!(
            std::fs::read(stage.root().join("MEMORY.md")).unwrap(),
            official_before,
            "the stage starts as a copy of the official tree"
        );
        assert!(
            stage.root().join(GIT_DIR_NAME).is_dir(),
            "the official baseline is copied into the stage"
        );
        assert!(
            std::fs::read(memory_index_file(&official)).unwrap() == official_before,
            "creating a stage leaves the official tree untouched"
        );

        // The copied baseline is what makes the stage diff meaningful: a new hand-written
        // note is a change, not part of the baseline.
        tokio::fs::write(
            crate::agentic::memories::workspace::ad_hoc_notes_dir(stage.root())
                .join("2026-07-02T12-00-00-note.md"),
            "Remember the review style.\n",
        )
        .await
        .unwrap();
        let (full, model_facing) = stage.diff().await.expect("the stage diff");
        assert_eq!(
            full.changes
                .iter()
                .map(|change| change.path.as_str())
                .collect::<Vec<_>>(),
            vec!["extensions/ad_hoc/notes/2026-07-02T12-00-00-note.md"],
            "the preserved baseline turns the note into the only change"
        );
        assert_eq!(model_facing, full, "a note is not an owner-derived input");
        stage.cleanup().await;
        assert!(!stage.root().exists(), "cleanup removes the stage root");
    }

    #[tokio::test]
    async fn phase2_stage_without_an_official_baseline_resets_the_stage_baseline() {
        let temp = tempdir().unwrap();
        let user_root = temp.path().join("user");
        let paths = PathManager::with_user_root_for_tests(user_root);
        let official = temp.path().join("memories");
        ensure_memory_workspace(&official).await.unwrap();
        tokio::fs::write(memory_index_file(&official), "# MEMORY.md\n")
            .await
            .unwrap();

        let mut stage = Phase2Stage::create(
            &paths,
            &official,
            Phase2StageScope::new(vec![no_record_witness("ws")], false),
        )
            .await
            .expect("the stage is created");

        assert!(
            stage.root().join(GIT_DIR_NAME).is_dir(),
            "a stage always has a baseline, even when the official root has none"
        );
        let (full, _) = stage.diff().await.expect("the stage diff");
        assert!(
            !full.has_changes(),
            "without an official baseline the stage baseline is its current content: {:?}",
            full.changes
        );
        assert!(
            stage.derived_snapshot().is_empty(),
            "an empty tree has no derived input: {:?}",
            stage.derived_snapshot()
        );
        assert_eq!(
            stage.scope_witness_count_for_tests(),
            1,
            "the stage carries the one witness it was created with"
        );
        assert!(
            !stage.allow_empty_scope_witness(),
            "a stage with a witness never publishes without one"
        );
        stage.cleanup().await;
    }

    #[tokio::test]
    async fn phase2_stage_declares_only_the_owner_seeded_instructions_as_an_addition() {
        let temp = tempdir().unwrap();
        let user_root = temp.path().join("user");
        let paths = PathManager::with_user_root_for_tests(user_root);
        let official = temp.path().join("memories");
        // A tree with a baseline but no ad hoc instructions: exactly the seed-only case.
        ensure_memory_workspace(&official).await.unwrap();
        tokio::fs::write(memory_index_file(&official), "# MEMORY.md\n")
            .await
            .unwrap();
        tokio::fs::write(
            crate::agentic::memories::workspace::memory_summary_file(&official),
            "summary\n",
        )
        .await
        .unwrap();
        prepare_memory_workspace(&official).await.unwrap();
        tokio::fs::remove_file(crate::agentic::memories::workspace::ad_hoc_instructions_file(
            &official,
        ))
        .await
        .unwrap();
        crate::agentic::memories::workspace::reset_memory_workspace_baseline(&official)
            .await
            .unwrap();

        let mut stage = Phase2Stage::create(
            &paths,
            &official,
            Phase2StageScope::new(Vec::new(), true),
        )
            .await
            .expect("the stage is created");

        let relative = ad_hoc_instructions_relative_path();
        assert_eq!(
            stage.allowed_owner_additions.keys().collect::<Vec<_>>(),
            vec![&relative],
            "the owner seed is the one declared immutable addition"
        );
        assert_eq!(
            stage.allowed_owner_additions.get(&relative),
            Some(&Phase2FileFingerprint::from_bytes(AD_HOC_INSTRUCTIONS.as_bytes()).sha256_hex())
        );
        assert!(stage.allow_empty_scope_witness());

        let (full, _) = stage.diff().await.expect("the stage diff");
        assert_eq!(
            full.changes
                .iter()
                .map(|change| change.path.as_str())
                .collect::<Vec<_>>(),
            vec![relative.as_str()],
            "the seeded instructions are the only change of a seed-only pass"
        );
        stage.cleanup().await;
    }

    #[tokio::test]
    async fn phase2_stage_sync_inputs_keeps_only_the_current_cohort() {
        let temp = tempdir().unwrap();
        let user_root = temp.path().join("user");
        let paths = PathManager::with_user_root_for_tests(user_root);
        let official = temp.path().join("memories");
        prepared_official_root(&official).await;
        // An older cohort: one raw row and one rollout summary the current pass no longer
        // selects.
        tokio::fs::write(
            raw_memories_file(&official),
            "# Raw Memories\n\n## Session `session-old`\n\nold row\n",
        )
        .await
        .unwrap();
        tokio::fs::write(
            rollout_summaries_dir(&official).join("old.md"),
            "old summary\n",
        )
        .await
        .unwrap();

        let mut stage = Phase2Stage::create(
            &paths,
            &official,
            Phase2StageScope::new(Vec::new(), true),
        )
            .await
            .expect("the stage is created");
        let row = memory_row("session-current");
        stage.sync_inputs(&[row.clone()]).await.expect("sync");

        let raw = tokio::fs::read_to_string(raw_memories_file(stage.root()))
            .await
            .unwrap();
        assert!(raw.contains("## Session `session-current`"));
        assert!(
            !raw.contains("session-old"),
            "the previous cohort's raw row is not re-fed: {raw}"
        );
        assert!(
            !rollout_summaries_dir(stage.root()).join("old.md").exists(),
            "the previous cohort's rollout summary is pruned from the stage"
        );
        assert!(rollout_summaries_dir(stage.root())
            .join(rollout_summary_file_name(&row))
            .exists());
        assert_eq!(
            stage.derived_snapshot().keys().cloned().collect::<Vec<_>>(),
            vec![RAW_MEMORIES_FILENAME.to_owned(), format!("rollout_summaries/{}", rollout_summary_file_name(&row))],
            "the recorded derived inputs are the current cohort only"
        );
        assert_eq!(
            stage
                .owner_removed_derived_inputs_for_tests()
                .keys()
                .cloned()
                .collect::<Vec<_>>(),
            vec!["rollout_summaries/old.md".to_owned()],
            "the owner's own sync removal is declared, and only for rollout summaries"
        );

        // The full diff still names the derived inputs, the model-facing diff names none.
        let (full, model_facing) = stage.diff().await.expect("the stage diff");
        assert!(full
            .changes
            .iter()
            .any(|change| change.path == RAW_MEMORIES_FILENAME));
        assert!(model_facing
            .changes
            .iter()
            .all(|change| !is_phase2_derived_input(&change.path)));
        assert!(!model_facing.unified_diff.contains("session-current"));
        assert!(!model_facing.unified_diff.contains("session-old"));
        stage.cleanup().await;
    }

    #[tokio::test]
    async fn phase2_stage_git_removal_leaves_the_official_baseline_in_place() {
        let temp = tempdir().unwrap();
        let user_root = temp.path().join("user");
        let paths = PathManager::with_user_root_for_tests(user_root);
        let official = temp.path().join("memories");
        prepared_official_root(&official).await;

        let mut stage = Phase2Stage::create(
            &paths,
            &official,
            Phase2StageScope::new(Vec::new(), true),
        )
            .await
            .expect("the stage is created");
        stage.sync_inputs(&[memory_row("session-a")]).await.unwrap();
        let _ = stage.diff().await.expect("the stage diff");

        stage.remove_stage_git_metadata().await.expect("git removed");

        assert!(
            !stage.root().join(GIT_DIR_NAME).exists(),
            "the stage no longer carries the baseline object store"
        );
        assert!(
            official.join(GIT_DIR_NAME).is_dir(),
            "the official baseline is untouched"
        );
        // Removing it twice is the absent case, not a failure.
        stage.remove_stage_git_metadata().await.expect("absent");
        stage.cleanup().await;
    }

    #[tokio::test]
    async fn phase2_stage_cleanup_removes_only_its_own_root() {
        let temp = tempdir().unwrap();
        let user_root = temp.path().join("user");
        let paths = PathManager::with_user_root_for_tests(user_root);
        let official = temp.path().join("memories");
        prepared_official_root(&official).await;

        let mut first = Phase2Stage::create(
            &paths,
            &official,
            Phase2StageScope::new(Vec::new(), true),
        )
        .await
        .expect("the first stage");
        let second = Phase2Stage::create(
            &paths,
            &official,
            Phase2StageScope::new(Vec::new(), true),
        )
        .await
        .expect("the second stage");
        let second_root = second.root().to_path_buf();
        // A read-only object file is how a copied `.git` behaves; cleanup must still work.
        let read_only = first.root().join(GIT_DIR_NAME).join("read-only-object");
        std::fs::write(&read_only, "object").unwrap();
        let mut permissions = std::fs::metadata(&read_only).unwrap().permissions();
        permissions.set_readonly(true);
        std::fs::set_permissions(&read_only, permissions).unwrap();

        let first_root = first.root().to_path_buf();
        first.cleanup().await;

        assert!(!first_root.exists(), "the stage root is removed");
        assert!(
            second_root.is_dir(),
            "a sibling stage is never removed by another stage's cleanup"
        );
        assert!(official.is_dir(), "the official root is never removed");
        assert!(memory_index_file(&official).exists());
        drop(second);
        assert!(
            !second_root.exists(),
            "dropping a stage is the removal backstop"
        );
        assert!(official.is_dir());
    }

    #[test]
    fn phase2_stage_location_must_be_outside_the_official_root() {
        let official = PathBuf::from("D:/data/memories");
        assert!(ensure_stage_is_outside_official(&official, &PathBuf::from("D:/data/temp/mp2-a")).is_ok());
        assert!(
            ensure_stage_is_outside_official(&official, &official.join("stage")).is_err(),
            "a stage inside the official root is refused"
        );
        assert!(
            ensure_stage_is_outside_official(&official, &PathBuf::from("D:/data")).is_err(),
            "a stage containing the official root is refused"
        );
        assert!(
            ensure_stage_is_outside_official(&official, &PathBuf::from("D:/data/memories/../memories"))
                .is_err(),
            "a lexical overlap is refused"
        );
        assert!(
            ensure_stage_is_outside_official(&official, &official).is_err(),
            "the official root itself is never a stage"
        );
    }

    /// R29 LP8: a rejected overlapping location is refused before anything is created, so the
    /// official root is never the target of a stage cleanup and receives no byte.
    ///
    /// The fixture is a real misconfiguration: the memory root is a parent of the isolated app
    /// home, so the runtime temp root — and every stage below it — would live inside the
    /// official tree.
    #[tokio::test]
    async fn phase2_stage_refuses_an_overlapping_location_without_touching_the_official_root() {
        let temp = tempdir().unwrap();
        let official = temp.path().join("misconfigured-root");
        let paths = PathManager::with_user_root_for_tests(official.join("user"));
        prepared_official_root(&official).await;
        tokio::fs::write(
            raw_memories_file(&official),
            "# Raw Memories\n\n## Session `keep-me`\n\nkeep this row\n",
        )
        .await
        .unwrap();
        tokio::fs::write(
            rollout_summaries_dir(&official).join("keep-me.md"),
            "keep this summary\n",
        )
        .await
        .unwrap();
        let official_before = snapshot_official_memory_root(&official)
            .unwrap()
            .fingerprints_hex();

        let error =
            match Phase2Stage::create(&paths, &official, Phase2StageScope::new(Vec::new(), true))
                .await
            {
                Ok(_) => panic!("a stage inside the official memory root must be refused"),
                Err(error) => error,
            };

        assert!(
            error.to_string().contains("Refusing a memory phase2 stage"),
            "the refusal names the overlap: {error}"
        );
        assert!(
            !paths.temp_dir().exists(),
            "the location is proven before a single directory is created: {}",
            paths.temp_dir().display()
        );
        assert_eq!(
            snapshot_official_memory_root(&official)
                .unwrap()
                .fingerprints_hex(),
            official_before,
            "a refused stage leaves the official tree byte-identical"
        );
        assert_eq!(
            std::fs::read_to_string(raw_memories_file(&official)).unwrap(),
            "# Raw Memories\n\n## Session `keep-me`\n\nkeep this row\n",
            "the official raw memories keep their bytes"
        );
        assert!(
            rollout_summaries_dir(&official).join("keep-me.md").is_file(),
            "the official rollout summary is not removed"
        );
        assert!(
            memory_index_file(&official).is_file(),
            "the official model output is not removed"
        );
    }

    #[tokio::test]
    async fn phase2_stage_refuses_a_linked_official_git_metadata() {
        let temp = tempdir().unwrap();
        let user_root = temp.path().join("user");
        let paths = PathManager::with_user_root_for_tests(user_root);
        let official = temp.path().join("memories");
        ensure_memory_workspace(&official).await.unwrap();
        let outside = temp.path().join("outside-git");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("config"), "[core]\n").unwrap();
        if !create_directory_link(&official.join(GIT_DIR_NAME), &outside) {
            // This host cannot create a link, so the shape cannot be expressed.
            return;
        }

        let error = Phase2Stage::create(
            &paths,
            &official,
            Phase2StageScope::new(Vec::new(), true),
        )
        .await
        .err()
        .expect("a linked baseline is refused");

        assert!(
            error.to_string().contains("not a plain directory")
                || error.to_string().contains("linked memory baseline metadata"),
            "{error}"
        );
        assert!(
            !paths
                .temp_dir()
                .join(MEMORY_PHASE2_STAGE_DIR_NAME)
                .read_dir()
                .map(|mut entries| entries.next().is_some())
                .unwrap_or(false),
            "a refused stage leaves no stage root behind"
        );
    }

    /// Creates a directory link: a symlink on Unix, a junction on Windows.
    fn create_directory_link(link: &Path, target: &Path) -> bool {
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(target, link).is_ok()
        }
        #[cfg(windows)]
        {
            openbitfun_services_core::process_manager::create_command("cmd.exe")
                .args(["/C", "mklink", "/J"])
                .arg(link)
                .arg(target)
                .output()
                .map(|output| output.status.success())
                .unwrap_or(false)
        }
    }

    #[tokio::test]
    async fn phase2_stage_model_diff_file_never_carries_a_derived_section() {
        let temp = tempdir().unwrap();
        let user_root = temp.path().join("user");
        let paths = PathManager::with_user_root_for_tests(user_root);
        let official = temp.path().join("memories");
        prepared_official_root(&official).await;

        let mut stage = Phase2Stage::create(
            &paths,
            &official,
            Phase2StageScope::new(Vec::new(), true),
        )
            .await
            .expect("the stage is created");
        stage.sync_inputs(&[memory_row("session-a")]).await.unwrap();
        let (_, model_facing) = stage.diff().await.expect("the stage diff");
        stage.write_model_diff(&model_facing).await.unwrap();

        let rendered = tokio::fs::read_to_string(phase2_workspace_diff_file(stage.root()))
            .await
            .unwrap();
        assert!(rendered.contains("# Memory Workspace Diff"));
        assert!(
            !rendered.contains(RAW_MEMORIES_FILENAME),
            "the model-facing diff file names no derived input: {rendered}"
        );
        assert!(!rendered.contains("rollout_summaries/"), "{rendered}");
        assert!(!rendered.contains("session-a"), "{rendered}");
        stage.cleanup().await;
    }

    /// A seed-only pass has no model outputs at all, and the publish must neither require
    /// nor create them.
    ///
    /// The same stage is published twice: a model-run publish refuses it (the model never ran
    /// and produced nothing), while the owner-seed publish accepts it and publishes only the
    /// owner's declared instructions seed.
    #[tokio::test]
    async fn phase2_stage_seed_only_publish_requires_no_model_outputs() {
        let temp = tempdir().unwrap();
        let user_root = temp.path().join("user");
        let paths = PathManager::with_user_root_for_tests(user_root);
        let official = temp.path().join("memories");
        ensure_memory_workspace(&official).await.unwrap();
        let note = crate::agentic::memories::workspace::ad_hoc_notes_dir(&official)
            .join("durable.md");
        std::fs::create_dir_all(note.parent().unwrap()).unwrap();
        std::fs::write(&note, "the user's durable note\n").unwrap();
        prepare_memory_workspace(&official).await.unwrap();
        tokio::fs::remove_file(ad_hoc_instructions_file(&official))
            .await
            .unwrap();
        crate::agentic::memories::workspace::reset_memory_workspace_baseline(&official)
            .await
            .unwrap();
        assert!(!memory_index_file(&official).exists());
        assert!(
            !crate::agentic::memories::workspace::memory_summary_file(&official).exists(),
            "the fixture official tree has no model output"
        );

        let mut stage = Phase2Stage::create(
            &paths,
            &official,
            Phase2StageScope::new(Vec::new(), true),
        )
        .await
        .expect("the stage is created");

        let refused = stage
            .publish(&paths, Phase2StagePublishKind::ModelRun)
            .await;
        assert_eq!(refused.code(), "required_output_missing", "{refused:?}");
        assert_eq!(refused.counts(), (0, 0, 0));
        assert!(!ad_hoc_instructions_file(&official).exists());

        let published = stage
            .publish(&paths, Phase2StagePublishKind::OwnerSeedOnly)
            .await;
        assert!(published.is_published(), "{published:?}");
        assert!(
            ad_hoc_instructions_file(&official).exists(),
            "the owner seed is published without a model turn"
        );
        assert!(
            !memory_index_file(&official).exists(),
            "a seed-only publish never creates an empty memory output"
        );
        assert_eq!(
            std::fs::read_to_string(&note).unwrap(),
            "the user's durable note\n",
            "the hand-written note is preserved"
        );
        stage.cleanup().await;
    }

    /// The no-cohort exemption is the caller's answer: an empty witness list with the
    /// exemption withheld makes the publish refuse instead of writing an unfenced tree.
    #[tokio::test]
    async fn phase2_stage_withholds_an_unfenced_publish_when_no_witness_is_declared() {
        let temp = tempdir().unwrap();
        let user_root = temp.path().join("user");
        let paths = PathManager::with_user_root_for_tests(user_root);
        let official = temp.path().join("memories");
        prepared_official_root(&official).await;

        let mut withheld = Phase2Stage::create(
            &paths,
            &official,
            Phase2StageScope::new(Vec::new(), false),
        )
        .await
        .expect("the stage is created");
        assert!(!withheld.allow_empty_scope_witness());
        let refused = withheld
            .publish(&paths, Phase2StagePublishKind::OwnerSeedOnly)
            .await;
        assert_eq!(refused.code(), "legacy_scope_stale", "{refused:?}");
        assert_eq!(refused.counts(), (0, 0, 0));
        withheld.cleanup().await;

        let mut exempt = Phase2Stage::create(
            &paths,
            &official,
            Phase2StageScope::new(Vec::new(), true),
        )
        .await
        .expect("the second stage is created");
        assert!(exempt.allow_empty_scope_witness());
        assert_eq!(exempt.scope_witness_count_for_tests(), 0);
        exempt.cleanup().await;
    }

    /// R29 LP8 / D26 §9.1.7 / R30 boundary: a stage carries the official tree's historical
    /// model output, while the current cohort enters only through `sync_inputs`.
    ///
    /// `MEMORY.md`, `memory_summary.md` and `skills/**` are official **model outputs**. The
    /// bytes an earlier pass wrote — including content consolidated from a workspace scope that
    /// has since switched to the new memory path — are copied into the stage unchanged and stay
    /// model-visible. That is R30-preserved historical material, not the current cohort: D26
    /// cuts a switched scope's collection, candidates, consolidation and injection, and R30
    /// keeps what an earlier pass already wrote instead of moving, resetting or deleting it
    /// ("不搬迁、不重置、不因切换主动删除", "不得迁移、不得重新注入"). Neither decision asks a
    /// later pass to scrub the official tree's own consolidated history, and scrubbing it would
    /// delete memory.
    ///
    /// The test pins the actual split instead of pretending the stage is scrubbed:
    ///
    /// - the historical marker is still in the stage's model-visible official files;
    /// - the previous cohort's `raw_memories.md` row is overwritten, its rollout summary is
    ///   pruned and declared as an owner removal, and neither appears in the model-facing diff;
    /// - after the copied `.git` object store is removed no file in the stage carries the old
    ///   raw or rollout bytes, so those bytes are unreachable for the consolidation turn;
    /// - the official root keeps every byte, which is the R30 answer for old records.
    #[tokio::test]
    async fn phase2_stage_keeps_r30_historical_official_output_and_syncs_only_the_current_cohort() {
        // Three markers stand for official model output an earlier pass wrote (potentially
        // while a workspace scope was ON), two for the previous cohort's owner-derived input.
        const HISTORICAL_MEMORY: &str = "historical-official-memory-r30";
        const HISTORICAL_SUMMARY: &str = "historical-official-summary-r30";
        const HISTORICAL_SKILL: &str = "historical-official-skill-r30";
        const OLD_COHORT_RAW: &str = "old-on-scope-raw-r29";
        const OLD_COHORT_ROLLOUT: &str = "old-on-scope-rollout-r29";
        const OFF_SCOPE: &str = "ws-off-no-record";

        let temp = tempdir().unwrap();
        let user_root = temp.path().join("user");
        let paths = PathManager::with_user_root_for_tests(user_root);
        let official = temp.path().join("memories");
        ensure_memory_workspace(&official).await.unwrap();
        tokio::fs::write(
            memory_index_file(&official),
            format!("# MEMORY.md\n\n{HISTORICAL_MEMORY}\n"),
        )
        .await
        .unwrap();
        tokio::fs::write(
            memory_summary_file(&official),
            format!("v1\n{HISTORICAL_SUMMARY}\n"),
        )
        .await
        .unwrap();
        let official_skill = official
            .join("skills")
            .join("release-notes")
            .join("SKILL.md");
        std::fs::create_dir_all(official_skill.parent().unwrap()).unwrap();
        std::fs::write(
            &official_skill,
            format!("# Release notes\n\n{HISTORICAL_SKILL}\n"),
        )
        .unwrap();
        tokio::fs::write(
            raw_memories_file(&official),
            format!("# Raw Memories\n\n## Session `session-old-on`\n\n{OLD_COHORT_RAW}\n"),
        )
        .await
        .unwrap();
        tokio::fs::write(
            rollout_summaries_dir(&official).join("old-on-scope.md"),
            format!("session_id: session-old-on\n\n{OLD_COHORT_ROLLOUT}\n"),
        )
        .await
        .unwrap();
        // The pass starts from a tree that equals its committed baseline, exactly as the
        // owner's settlement leaves it after the previous publish.
        prepare_memory_workspace(&official).await.unwrap();
        let official_before = snapshot_official_memory_root(&official)
            .unwrap()
            .fingerprints_hex();

        // An OFF/no-record witness: the pass's cohort maps to a scope whose memory route has no
        // record, so this is not a switched-ON scope; the stage itself is seeded the same way.
        let mut stage = Phase2Stage::create(
            &paths,
            &official,
            Phase2StageScope::new(vec![no_record_witness(OFF_SCOPE)], false),
        )
        .await
        .expect("the stage is created");

        // The historical official output is model-visible: this is the fact, not a claim that
        // the stage was scrubbed.
        let staged_memory = tokio::fs::read_to_string(stage.root().join("MEMORY.md"))
            .await
            .unwrap();
        assert!(staged_memory.contains(HISTORICAL_MEMORY), "{staged_memory}");
        let staged_summary = tokio::fs::read_to_string(memory_summary_file(stage.root()))
            .await
            .unwrap();
        assert!(staged_summary.contains(HISTORICAL_SUMMARY), "{staged_summary}");
        let staged_skill = tokio::fs::read_to_string(
            stage.root().join("skills/release-notes/SKILL.md"),
        )
        .await
        .unwrap();
        assert!(staged_skill.contains(HISTORICAL_SKILL), "{staged_skill}");
        // Before the sync the snapshot also carries the previous cohort's official inputs,
        // which is exactly why the sync below is the only writer that keeps them out.
        let staged_raw_before_sync = tokio::fs::read_to_string(raw_memories_file(stage.root()))
            .await
            .unwrap();
        assert!(staged_raw_before_sync.contains(OLD_COHORT_RAW));
        assert!(rollout_summaries_dir(stage.root())
            .join("old-on-scope.md")
            .is_file());

        let row = memory_row("session-current-off");
        stage.sync_inputs(&[row.clone()]).await.expect("sync");

        // Current cohort only: the raw file is rebuilt from the selected rows and the old
        // rollout summary is pruned.
        let raw = tokio::fs::read_to_string(raw_memories_file(stage.root()))
            .await
            .unwrap();
        assert!(raw.contains("## Session `session-current-off`"), "{raw}");
        assert!(!raw.contains("session-old-on"), "{raw}");
        assert!(!raw.contains(OLD_COHORT_RAW), "{raw}");
        assert!(
            !rollout_summaries_dir(stage.root())
                .join("old-on-scope.md")
                .exists(),
            "the previous cohort's rollout summary is pruned from the stage"
        );
        assert!(rollout_summaries_dir(stage.root())
            .join(rollout_summary_file_name(&row))
            .is_file());
        assert_eq!(
            stage.derived_snapshot().keys().cloned().collect::<Vec<_>>(),
            vec![
                RAW_MEMORIES_FILENAME.to_owned(),
                format!("rollout_summaries/{}", rollout_summary_file_name(&row)),
            ],
            "the recorded derived inputs are the current cohort only"
        );
        assert_eq!(
            stage
                .owner_removed_derived_inputs_for_tests()
                .keys()
                .cloned()
                .collect::<Vec<_>>(),
            vec!["rollout_summaries/old-on-scope.md".to_owned()],
            "the sync's own removal of a previous cohort summary is declared"
        );
        // The sync touched only derived inputs: the historical official output is unchanged.
        assert_eq!(
            tokio::fs::read_to_string(stage.root().join("MEMORY.md"))
                .await
                .unwrap(),
            staged_memory
        );
        assert_eq!(
            tokio::fs::read_to_string(memory_summary_file(stage.root()))
                .await
                .unwrap(),
            staged_summary
        );
        assert_eq!(
            tokio::fs::read_to_string(stage.root().join("skills/release-notes/SKILL.md"))
                .await
                .unwrap(),
            staged_skill
        );

        // The full diff names the cohort inputs; the model-facing diff names none of them and
        // carries none of their bytes.
        let (full, model_facing) = stage.diff().await.expect("the stage diff");
        assert!(
            full.changes
                .iter()
                .any(|change| change.path == RAW_MEMORIES_FILENAME),
            "the rewritten raw memories are a change in the full diff: {:?}",
            full.changes
        );
        assert!(model_facing
            .changes
            .iter()
            .all(|change| !is_phase2_derived_input(&change.path)));
        assert!(!model_facing.unified_diff.contains(RAW_MEMORIES_FILENAME));
        assert!(!model_facing.unified_diff.contains("rollout_summaries/"));
        assert!(!model_facing.unified_diff.contains("session-current-off"));
        assert!(!model_facing.unified_diff.contains("session-old-on"));
        assert!(!model_facing.unified_diff.contains(OLD_COHORT_RAW));
        assert!(!model_facing.unified_diff.contains(OLD_COHORT_ROLLOUT));
        // The unchanged historical model outputs are not diff entries at all: the pass maintains
        // them as the tree's current state, so the diff never becomes their channel either.
        assert!(model_facing
            .changes
            .iter()
            .all(|change| change.path != "MEMORY.md"));
        assert!(model_facing
            .changes
            .iter()
            .all(|change| change.path != "memory_summary.md"));
        assert!(model_facing
            .changes
            .iter()
            .all(|change| !change.path.starts_with("skills/")));

        // The runner writes this file and removes the copied baseline before the model starts.
        stage.write_model_diff(&model_facing).await.unwrap();
        assert!(stage.root().join(GIT_DIR_NAME).is_dir());
        stage
            .remove_stage_git_metadata()
            .await
            .expect("git removed");
        assert!(!stage.root().join(GIT_DIR_NAME).exists());

        // Nothing the model can reach carries the previous cohort's bytes: not the pruned
        // summary, not the rewritten raw file, not the model diff and not a git object.
        let stage_files = stage_text_files(stage.root());
        assert!(
            stage_files
                .iter()
                .any(|(path, _)| path.as_str() == RAW_MEMORIES_FILENAME),
            "the current cohort's raw input stays model-visible: {stage_files:?}"
        );
        let leaked_raw = files_containing(&stage_files, OLD_COHORT_RAW);
        assert!(
            leaked_raw.is_empty(),
            "old cohort raw bytes are still reachable in: {leaked_raw:?}"
        );
        let leaked_rollout = files_containing(&stage_files, OLD_COHORT_ROLLOUT);
        assert!(
            leaked_rollout.is_empty(),
            "old cohort rollout bytes are still reachable in: {leaked_rollout:?}"
        );
        assert_eq!(
            files_containing(&stage_files, HISTORICAL_MEMORY),
            vec!["MEMORY.md".to_owned()],
            "the historical official output is still model-visible"
        );
        assert_eq!(
            files_containing(&stage_files, HISTORICAL_SUMMARY),
            vec!["memory_summary.md".to_owned()]
        );
        assert_eq!(
            files_containing(&stage_files, HISTORICAL_SKILL),
            vec!["skills/release-notes/SKILL.md".to_owned()]
        );

        // R30: the official root kept every byte while the pass worked on its own copy.
        assert_eq!(
            snapshot_official_memory_root(&official)
                .unwrap()
                .fingerprints_hex(),
            official_before,
            "creating, syncing and diffing a stage leaves the official tree byte-identical"
        );
        assert!(
            official.join(GIT_DIR_NAME).is_dir(),
            "the official baseline is untouched"
        );
        assert!(tokio::fs::read_to_string(raw_memories_file(&official))
            .await
            .unwrap()
            .contains(OLD_COHORT_RAW));
        assert!(rollout_summaries_dir(&official)
            .join("old-on-scope.md")
            .is_file());

        let stage_root = stage.root().to_path_buf();
        stage.cleanup().await;
        assert!(!stage_root.exists());
        assert!(official.is_dir(), "the official root is never removed");
    }
}
