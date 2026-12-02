//! Owner publish primitive for the phase 2 memory stage (R29 LP8).
//!
//! This module owns the one place where a completed phase 2 stage becomes the
//! official memory tree again. It is deliberately small and reusable: the stage
//! runner (who creates the stage, seeds it, runs the model and settles the job) is a
//! different owner; this module only answers "may this stage be published, and which
//! files change".
//!
//! # What it owns and what it never does
//!
//! - It never runs a model, never waits on one and never acquires an owner lock
//!   during model execution. [`publish_phase2_stage`] is called only after the model
//!   has finished.
//! - It never resets a git baseline, writes a success marker, prunes retention,
//!   introduces a daemon, a fallback or a new persisted truth. The stage runner keeps
//!   all of that, and the legacy memory workspace keeps its existing reset/commit
//!   semantics.
//! - It never deletes or overwrites user data it cannot prove it owns: the publish is
//!   a refusal, not a repair, whenever the official tree, the owner-derived inputs or
//!   a hand-written input disagree with what was validated.
//!
//! # Published-tree classification
//!
//! Every relative path of a memory tree is classified by [`phase2_path_class`]:
//!
//! | Class | Paths | Stage may add | Stage may modify | Stage may delete |
//! |---|---|---|---|---|
//! | owner-derived input | `raw_memories.md`, `rollout_summaries/**` | no | no | only a `rollout_summaries/**` file listed in [`Phase2PublishRequest::owner_removed_derived_inputs`] |
//! | model output | `MEMORY.md`, `memory_summary.md`, `skills/**` | yes | yes | `skills/**` only |
//! | immutable input | `extensions/**` and every other path, including unknown top-level files | only through [`Phase2PublishRequest::allowed_owner_additions`] | no | no |
//! | never published | `.git/**`, `phase2_workspace_diff.md`, `phase2_prompt.md`, `phase2_user_prompt.md` | never copied | never copied | never copied |
//!
//! `raw_memories.md` and `rollout_summaries/**` are the owner's own computation for the
//! current cohort: the stage must carry exactly the bytes the runner recorded in
//! [`Phase2PublishRequest::derived_snapshot`], so a model can neither rewrite them nor
//! smuggle an extra rollout into the tree the next phase 1 pass will read.
//!
//! # Owner-removed cohort summaries
//!
//! The sync that builds a stage also prunes rollout summaries that left the current cohort
//! (a polluted row, a cap, an aged-out row, an upgrade leftover). Those files are still in
//! the official tree when the publish starts, so without an explicit channel the first
//! cohort shrink would be refused as `derived_input_changed` and phase 2 would never
//! publish again. [`Phase2PublishRequest::owner_removed_derived_inputs`] is that channel:
//! an exact, hash-pinned list of `rollout_summaries/**` files the owner itself removed
//! before the model ran.
//!
//! It is a removal channel, never a model permission. Every entry must be a summary the
//! snapshot still holds with exactly the pinned bytes and must be absent from both the
//! stage and the derived snapshot; anything else refuses the whole publish, an unlisted
//! missing derived input keeps the old refusal, a model-added derived path is still caught
//! by the exact-match stage check, and `raw_memories.md` can never be removed because it
//! is always rewritten from the owner's current bytes.
//!
//! The two root outputs are required only when the request declares a model run
//! ([`Phase2PublishRequest::require_model_outputs`]). A seed-only publish carries the
//! owner's own work for a pass that never ran the model: that tree may legitimately hold
//! neither `MEMORY.md` nor `memory_summary.md`, and this module neither requires them nor
//! creates empty ones. A `MEMORY.md` or `memory_summary.md` that the official tree does
//! hold may still never disappear through a publish, in either mode.
//!
//! `extensions/**` is where hand-written notes live. Its content is user input, not
//! model output, so a model edit, deletion or new note refuses the whole publish and
//! leaves the official bytes untouched. The single exception is an owner-seeded file
//! the official tree does not have yet (the ad hoc `instructions.md` seed): the runner
//! declares its exact hash in `allowed_owner_additions`, so the owner's own bytes can
//! be published without granting the model write access to that subtree.
//!
//! # Per-file atomicity, never one transaction
//!
//! Each published file is replaced through
//! [`JsonFileStore::copy_file_atomic_strict`], so a reader of one file sees either the
//! old or the new bytes. The publish as a whole is **not** one transaction: writes are
//! applied in a deterministic order and retained when a later step fails, so a
//! `Failed` outcome can leave a partially published tree. There is no rollback, no
//! whole-directory replacement and no success marker. The caller must treat a
//! `Failed` outcome as "some files may already be published" and rely on the returned
//! counts plus the official tree itself, not on an assumed all-or-nothing behavior.
//!
//! # Owner scope fence
//!
//! On a build with the workspace-intelligence host the publish first takes the owner
//! anchor bootstrap fence — the cross-process guard a confirmed first enable of any scope
//! takes before it reads the legacy source — exactly once, and only then re-observes every
//! witness in [`Phase2PublishRequest::scopes`] under its own control lock in ascending
//! `workspace_id` order. The fence and the scope guards are held until the publish returns,
//! so no scope can be switched on or off between this publish's check and its write. The
//! fence is taken once and only once: a cohort may hold several scopes, and a second
//! acquisition of the same OS lock would block on the fence this very publish already
//! holds. A scope that switched while the model ran is [`Phase2PublishOutcome::Refused`]
//! with `legacy_scope_stale` before any write, and so is a publish whose fence cannot be
//! taken at all (`legacy_scope_stale` / `anchor_bootstrap_unavailable`). Every guard is
//! runtime-only and is released when the publish returns.
//!
//! An empty witness set is a refusal (`legacy_scope_stale` / `no_scope_witness`) unless
//! the caller set [`Phase2PublishRequest::allow_empty_scope_witness`]. That exemption is
//! for the one case with no legacy cohort at all — zero candidate rows, or selected rows
//! that are all unmapped under the approved A mapping — where the publish carries only
//! the owner's own work and the runner then resets the baseline. The exemption skips the
//! witness loop and nothing else: the owner bootstrap fence is still taken and held for the
//! whole publish, the official tree must still equal the snapshot, every classification
//! rule still applies, and a witness that is present but stale still refuses. A caller that
//! has a selected row mapped to a known scope must never use it.
//!
//! The seed-only branch that uses that exemption also never ran the model, so it sets
//! [`Phase2PublishRequest::require_model_outputs`] to `false` and may carry neither root
//! output. The two flags are independent: one describes "no cohort to fence", the other
//! "no model run whose outputs are promised", and both are documented on
//! [`Phase2PublishRequest`].
//!
//! # Blocking boundary
//!
//! Tree walks, fingerprints, copies into the stage and the publish-step verifications
//! are blocking filesystem work. [`snapshot_official_memory_root`],
//! [`copy_snapshot_files_to_stage`], [`fingerprint_stage_paths`] and
//! [`fingerprint_stage_tree`] are synchronous for that reason: a caller must run them
//! on `tokio::task::spawn_blocking`, which [`publish_phase2_stage`] itself does.
//!
//! # Residual races
//!
//! Per-file atomicity is guaranteed; a whole-job transaction is not. Each file is replaced
//! atomically, and a later failure keeps the files already published, so no rollback and no
//! all-or-nothing success exists here.
//!
//! Everything the publish observes before it writes is a refusal, not an overwrite: the
//! first re-snapshot refuses an official tree that changed while the model ran, the second
//! re-snapshot — taken under the owner fence — refuses a change that landed while the fence
//! and the scope locks were being acquired, and the per-file verification refuses a target
//! whose bytes no longer match the expected fingerprint before that file is replaced.
//!
//! What stays open is the window between a per-file verification and that file's replace.
//! The verification compares the target against the expected fingerprint and the replace
//! then writes the stage bytes unconditionally, so there is no expected-content precondition
//! and no compare-and-swap at the replace itself. A concurrent writer that lands in that
//! window is silently overwritten: the replace stores exactly the expected bytes, the
//! post-publish walk therefore sees exactly `expected_final`, and the publish reports
//! `Published` while the concurrent bytes are gone. Deletions have the same window between
//! their fingerprint check and their `remove_file`.
//!
//! The post-publish comparison only detects what is still visible at its own walk: a write
//! that lands after the replace and before that walk (reported as `post_publish_mismatch`),
//! or a path added or removed in that interval. It cannot detect the verify-to-replace
//! window described above, and a change after the comparison is not observed at all.
//!
//! No in-process or product-level lock here can cover a writer this owner does not control,
//! so this module promises no CAS over the memory root. External editors, `ExecCommand`
//! filesystems, git, virus scanners and every other out-of-band writer stay outside the
//! owner's fence by construction. Inside the product, an audit of the normal memory path
//! found this module to be the only writer of `MEMORY.md`, `memory_summary.md` and
//! `skills/**`, and the `workspace.rs` owner writers are stage-only; `reset_memory`, the
//! legacy memory migration, a generic Write/Edit/Delete carrying an approved absolute path,
//! and external tools are not coordinated with this publish. There is no shared product
//! mutex over the memory root, and none is claimed here.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;
use std::path::{Component, Path, PathBuf};

use log::{debug, warn};
use openbitfun_services_core::bounded_fs::is_symlink_or_reparse;
use openbitfun_services_core::json_store::{JsonFileStore, JsonFileStoreError};
use sha2::{Digest, Sha256};

use crate::agentic::memories::workspace::{
    MEMORY_FILE_NAME, MEMORY_SUMMARY_FILE_NAME, PHASE2_WORKSPACE_DIFF_FILE_NAME,
    RAW_MEMORIES_FILENAME, ROLLOUT_SUMMARIES_DIR_NAME,
};
use crate::infrastructure::PathManager;
#[cfg(feature = "workspace-intelligence-host")]
use crate::service::workspace_intelligence::scoped_read::LegacyAnchorBootstrap;
use crate::service::workspace_intelligence::scoped_read::{
    legacy_observation_is_stale, LegacyScopeObservation, LockedLegacyScope,
};
use crate::util::errors::{OpenBitFunError, OpenBitFunResult};

/// Top-level directory the model may add, modify and delete inside.
const SKILLS_DIR_NAME: &str = "skills";

/// Every `.git` entry is excluded from both the official snapshot and the stage walk.
const GIT_DIR_NAME: &str = ".git";

/// Prompt artifacts the phase 2 runner writes beside the memory files. They are inputs
/// to the model turn, never memory content, so they are excluded from the tree and are
/// never published. `MemoryPhase2Runner::prune_prompt_artifacts` removes the same two
/// names from the official root.
const PHASE2_PROMPT_FILE_NAME: &str = "phase2_prompt.md";
const PHASE2_USER_PROMPT_FILE_NAME: &str = "phase2_user_prompt.md";

/// Read buffer for fingerprinting. Files are hashed in streaming chunks so a large
/// memory file is never loaded into the heap in one allocation.
const READ_BUFFER_BYTES: usize = 64 * 1024;

/// Upper bound of one outcome detail. A detail names a reason code and at most one
/// relative path; it never carries an absolute path or a list of paths.
const DETAIL_MAX_CHARS: usize = 200;

/// The owner-derived phase 2 input paths.
///
/// Each entry names either one root file or one top-level directory whose whole
/// subtree belongs to the owner. These paths are computed by the memory owner for the
/// current cohort and are published as owner bytes, never as model output.
///
/// Test-only: production callers classify a path with [`is_phase2_derived_input`], which
/// covers the same set without allocating.
#[cfg(test)]
pub(crate) fn phase2_derived_input_paths() -> &'static [&'static str] {
    const DERIVED_INPUT_PATHS: &[&str] = &[RAW_MEMORIES_FILENAME, ROLLOUT_SUMMARIES_DIR_NAME];
    DERIVED_INPUT_PATHS
}

/// True when `relative_path` is an owner-derived phase 2 input.
pub(crate) fn is_phase2_derived_input(relative_path: &str) -> bool {
    relative_path == RAW_MEMORIES_FILENAME
        || relative_path == ROLLOUT_SUMMARIES_DIR_NAME
        || is_under(relative_path, ROLLOUT_SUMMARIES_DIR_NAME)
}

/// True when `relative_path` is a path the model owns.
pub(crate) fn is_phase2_model_output(relative_path: &str) -> bool {
    relative_path == MEMORY_FILE_NAME
        || relative_path == MEMORY_SUMMARY_FILE_NAME
        || is_under(relative_path, SKILLS_DIR_NAME)
}

/// True when `relative_path` is a generated artifact that is never published.
pub(crate) fn is_phase2_never_published(relative_path: &str) -> bool {
    relative_path == PHASE2_WORKSPACE_DIFF_FILE_NAME
        || relative_path == PHASE2_PROMPT_FILE_NAME
        || relative_path == PHASE2_USER_PROMPT_FILE_NAME
        || relative_path == GIT_DIR_NAME
        || is_under(relative_path, GIT_DIR_NAME)
}

/// Class of one relative path inside a memory tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Phase2PathClass {
    /// Owner-computed input for the current cohort: `raw_memories.md` and
    /// `rollout_summaries/**`.
    OwnerDerivedInput,
    /// Model-owned output: `MEMORY.md`, `memory_summary.md` and `skills/**`.
    ModelOutput,
    /// User or extension input: `extensions/**` and every other path.
    ImmutableInput,
    /// Generated artifact or `.git` content that is never published.
    GeneratedArtifact,
}

/// Classifies one relative path. The rules are documented on the module.
pub(crate) fn phase2_path_class(relative_path: &str) -> Phase2PathClass {
    if is_phase2_never_published(relative_path) {
        return Phase2PathClass::GeneratedArtifact;
    }
    if is_phase2_derived_input(relative_path) {
        return Phase2PathClass::OwnerDerivedInput;
    }
    if is_phase2_model_output(relative_path) {
        return Phase2PathClass::ModelOutput;
    }
    Phase2PathClass::ImmutableInput
}

/// True when `relative_path` is `directory` itself or one of its descendants.
fn is_under(relative_path: &str, directory: &str) -> bool {
    relative_path
        .strip_prefix(directory)
        .is_some_and(|rest| rest.starts_with('/'))
}

/// SHA-256 fingerprint of one memory-tree file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Phase2FileFingerprint {
    /// SHA-256 of the exact file bytes.
    pub(crate) sha256: [u8; 32],
    /// Number of bytes hashed.
    pub(crate) len: u64,
}

impl Phase2FileFingerprint {
    /// Fingerprints one in-memory byte string.
    pub(crate) fn from_bytes(bytes: &[u8]) -> Self {
        let digest = Sha256::digest(bytes);
        let mut sha256 = [0u8; 32];
        sha256.copy_from_slice(&digest);
        Self {
            sha256,
            len: bytes.len() as u64,
        }
    }

    /// Lowercase hexadecimal SHA-256, the form `derived_snapshot` and
    /// `allowed_owner_additions` carry.
    pub(crate) fn sha256_hex(&self) -> String {
        hex::encode(self.sha256)
    }
}

/// One consistent, read-only snapshot of an official memory tree.
///
/// Keys are `/`-separated relative paths, so a snapshot compares byte-for-byte with a
/// stage map and with a later re-snapshot of the same root on every platform. The root
/// is stored exactly as the caller supplied it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Phase2OfficialSnapshot {
    pub(crate) root: PathBuf,
    pub(crate) files: BTreeMap<String, Phase2FileFingerprint>,
}

impl Phase2OfficialSnapshot {
    /// The root this snapshot was read from.
    pub(crate) fn root(&self) -> &Path {
        &self.root
    }

    /// Every recorded regular file.
    pub(crate) fn files(&self) -> &BTreeMap<String, Phase2FileFingerprint> {
        &self.files
    }

    /// Number of recorded regular files.
    pub(crate) fn file_count(&self) -> usize {
        self.files.len()
    }

    /// The fingerprint of one relative path, when the official tree holds it.
    pub(crate) fn fingerprint(&self, relative_path: &str) -> Option<&Phase2FileFingerprint> {
        self.files.get(relative_path)
    }

    /// The owner-derived input paths this snapshot holds, ascending.
    ///
    /// Test-only: the stage runner derives the same set from `fingerprint_stage_tree`
    /// plus [`is_phase2_derived_input`], so no production path needs this projection.
    #[cfg(test)]
    pub(crate) fn derived_input_paths(&self) -> Vec<String> {
        self.files
            .keys()
            .filter(|relative| is_phase2_derived_input(relative))
            .cloned()
            .collect()
    }

    /// Hex fingerprints of the owner-derived inputs, the value a runner passes as
    /// `derived_snapshot`.
    ///
    /// Test-only: production computes it from the stage, never from the official snapshot.
    #[cfg(test)]
    pub(crate) fn derived_input_fingerprints(&self) -> BTreeMap<String, String> {
        self.files
            .iter()
            .filter(|(relative, _)| is_phase2_derived_input(relative))
            .map(|(relative, fingerprint)| (relative.clone(), fingerprint.sha256_hex()))
            .collect()
    }

    /// Hex fingerprints of every recorded file. Test-only.
    #[cfg(test)]
    pub(crate) fn fingerprints_hex(&self) -> BTreeMap<String, String> {
        self.files
            .iter()
            .map(|(relative, fingerprint)| (relative.clone(), fingerprint.sha256_hex()))
            .collect()
    }
}

/// One runtime-only scope witness a phase 2 job carries into its publish.
///
/// It binds the scope observation the job was claimed under to the workspace it
/// belongs to. It is never persisted and never serialized.
#[derive(Debug, Clone)]
pub(crate) struct Phase2ScopeWitness {
    pub(crate) workspace_id: String,
    pub(crate) observation: LegacyScopeObservation,
}

impl Phase2ScopeWitness {
    pub(crate) fn new(
        workspace_id: impl Into<String>,
        observation: LegacyScopeObservation,
    ) -> Self {
        Self {
            workspace_id: workspace_id.into(),
            observation,
        }
    }
}

/// Everything one publish decision needs. All inputs are borrowed: the publish clones
/// nothing and owns no state of its own.
pub(crate) struct Phase2PublishRequest<'a> {
    /// Official memory root the stage is compared against and published into.
    pub(crate) official_root: &'a Path,
    /// Stage root the model worked in. Must be outside `official_root`.
    pub(crate) stage_root: &'a Path,
    /// The official snapshot taken before the model ran.
    pub(crate) official_snapshot: &'a Phase2OfficialSnapshot,
    /// Owner-computed fingerprints of `raw_memories.md` and `rollout_summaries/**`.
    pub(crate) derived_snapshot: &'a BTreeMap<String, String>,
    /// Scopes the job was claimed under; every one is re-observed under its own lock.
    pub(crate) scopes: &'a [Phase2ScopeWitness],
    /// Path manager the owner locks are resolved from.
    pub(crate) paths: &'a PathManager,
    /// Owner-seeded immutable files the official tree does not hold yet, as
    /// `relative path -> lowercase hex SHA-256`. Entries for other classes are ignored.
    pub(crate) allowed_owner_additions: &'a BTreeMap<String, String>,
    /// Official `rollout_summaries/**` files the owner removed from the tree before the
    /// model ran, as `relative path -> lowercase hex SHA-256`.
    ///
    /// The stage is seeded from the official tree, and the owner sync that builds the
    /// stage also prunes rollout summaries that left the current cohort (a polluted row, a
    /// cap, an aged-out row, an upgrade leftover). Without this set the publish would see
    /// an official derived input that is absent from the stage and refuse every shrink as
    /// `derived_input_changed`, which deadlocks phase 2 on the first cohort change.
    ///
    /// This is a removal channel for the owner's own pre-model work, not a model
    /// permission. Every entry must be a `rollout_summaries/**` file, must exist in
    /// [`Self::official_snapshot`] with exactly the pinned hash, must be absent from the
    /// stage and must be absent from [`Self::derived_snapshot`]; any violation refuses the
    /// whole publish. `raw_memories.md` is never accepted here: it is always rewritten from
    /// the owner's current bytes, so it only ever travels through the normal write path.
    /// An official derived input that is missing from the stage and not listed here keeps
    /// the existing `derived_input_changed` refusal, and a derived path the model added is
    /// still refused by the exact-match stage check.
    ///
    /// Accepted entries become planned deletions applied after the writes, one atomic
    /// `remove_file` each, with no rollback and no whole-job transaction.
    pub(crate) owner_removed_derived_inputs: &'a BTreeMap<String, String>,
    /// Exemption for a job that has no selected legacy input cohort.
    ///
    /// A phase 2 job with zero candidate rows, or whose selected rows are all unmapped
    /// under the approved A mapping, has no legacy cohort and therefore no scope witness.
    /// Such a job may still publish the owner's own work (the seeded
    /// `extensions/ad_hoc/instructions.md`) and lets its runner reset the baseline.
    ///
    /// When this is `true` **and** [`Self::scopes`] is empty, the control-witness loop is
    /// skipped and the publish proceeds through the official-conflict, preflight and
    /// per-file steps exactly as it does with a witness. Nothing else changes: the owner
    /// anchor bootstrap fence is still taken and held for the whole publish, the official
    /// tree must still equal the snapshot, and every stage classification rule still
    /// applies.
    ///
    /// When this is `false`, an empty witness set is `legacy_scope_stale` /
    /// `no_scope_witness` and nothing is written. The caller may set `true` only when no
    /// selected row maps to a known scope; it must leave it `false` whenever a selected
    /// row maps to a scope whose witness is missing, because that publish could otherwise
    /// write a scope it cannot fence. The flag never weakens a witness that is present: a
    /// stale witness refuses even when this is `true`.
    ///
    /// This flag is independent of [`Self::require_model_outputs`]; the two describe
    /// different facts about the same pass.
    pub(crate) allow_empty_scope_witness: bool,
    /// Whether the stage must hold both root model outputs.
    ///
    /// `true` is the model-run contract: `MEMORY.md` and `memory_summary.md` must exist in
    /// the stage, so a model that forgot or deleted one cannot turn that into a successful
    /// publish.
    ///
    /// `false` is the owner-only seed publish for a pass that never ran the model: neither
    /// root output is required and neither is created, while every other rule still
    /// applies — the owner's declared addition is published, any model output that does
    /// exist is classified and published normally, owner-derived and immutable changes are
    /// still refused, and the official-conflict, preflight, per-file and post-publish steps
    /// still run. A `MEMORY.md` or `memory_summary.md` the official tree already holds may
    /// still not disappear through such a publish.
    ///
    /// This flag is independent of [`Self::allow_empty_scope_witness`]. The runner sets
    /// `allow_empty_scope_witness = true` together with `require_model_outputs = false` for
    /// exactly its no-cohort, no-model seed-only branch, and keeps `require_model_outputs =
    /// true` for every publish of a model run.
    pub(crate) require_model_outputs: bool,
}

/// Result of one publish decision.
///
/// The three arms are the whole contract: a publish either published a known set of
/// files, refused before writing anything, or failed after possibly writing some. Only
/// [`Self::Published`] may be read as success.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Phase2PublishOutcome {
    /// Every planned change was applied. `skipped` names files the stage left
    /// byte-identical to the official snapshot.
    Published {
        written: Vec<String>,
        deleted: Vec<String>,
        skipped: Vec<String>,
    },
    /// Nothing was written: the stage or the official tree did not satisfy the
    /// publish contract.
    Refused { code: &'static str, detail: String },
    /// Some changes may already be published. `written` and `deleted` count the
    /// entries that were applied before the failure; nothing is rolled back.
    Failed {
        code: &'static str,
        detail: String,
        written: usize,
        deleted: usize,
    },
}

impl Phase2PublishOutcome {
    /// True only for [`Self::Published`].
    ///
    /// Test-only: a production caller matches the variant, which keeps the published sets
    /// in hand and makes the arm explicit at every call site.
    #[cfg(test)]
    pub(crate) fn is_published(&self) -> bool {
        matches!(self, Self::Published { .. })
    }

    /// Stable machine-readable outcome code: `"published"` or the refusal/failure code.
    ///
    /// A code never carries a path, a workspace id or a file name. Test-only, see
    /// [`Self::is_published`].
    #[cfg(test)]
    pub(crate) fn code(&self) -> &'static str {
        match self {
            Self::Published { .. } => "published",
            Self::Refused { code, .. } | Self::Failed { code, .. } => code,
        }
    }

    /// `(written, deleted, skipped)` counts. A refusal and a failure report the changes
    /// they applied before stopping; a refusal always reports `(0, 0, 0)`. Test-only, see
    /// [`Self::is_published`].
    #[cfg(test)]
    pub(crate) fn counts(&self) -> (usize, usize, usize) {
        match self {
            Self::Published {
                written,
                deleted,
                skipped,
            } => (written.len(), deleted.len(), skipped.len()),
            Self::Refused { .. } => (0, 0, 0),
            Self::Failed { written, deleted, .. } => (*written, *deleted, 0),
        }
    }

    /// Bounded diagnostic detail, when the outcome carries one. Test-only, see
    /// [`Self::is_published`].
    #[cfg(test)]
    pub(crate) fn detail(&self) -> Option<&str> {
        match self {
            Self::Published { .. } => None,
            Self::Refused { detail, .. } | Self::Failed { detail, .. } => Some(detail.as_str()),
        }
    }
}

/// Reads one official memory tree without following links and without creating
/// anything.
///
/// Every regular file under `root` is recorded. `.git` content and the generated phase 2
/// artifacts are excluded because they are never published. A symlink or reparse point,
/// a non-regular entry (socket, fifo, device) and an unreadable directory are errors
/// instead of being skipped: a snapshot that silently dropped them could publish a tree
/// that no longer matches what the model read.
///
/// Blocking: call from `tokio::task::spawn_blocking`.
pub(crate) fn snapshot_official_memory_root(
    root: &Path,
) -> OpenBitFunResult<Phase2OfficialSnapshot> {
    let files = walk_memory_tree(root).map_err(|error| error.into_io_error(root))?;
    Ok(Phase2OfficialSnapshot {
        root: root.to_path_buf(),
        files,
    })
}

/// Seeds a stage with the exact regular files of an official snapshot.
///
/// Only snapshot files are copied, so `.git` and the generated phase 2 artifacts never
/// reach the stage. Each copied file is fingerprinted again and must match the snapshot
/// entry: a stage that silently diverged from the snapshot would make the later
/// `derived_snapshot` comparison meaningless.
///
/// Blocking: call from `tokio::task::spawn_blocking`.
pub(crate) fn copy_snapshot_files_to_stage(
    snapshot: &Phase2OfficialSnapshot,
    stage: &Path,
) -> OpenBitFunResult<()> {
    prepare_stage_root(stage)?;
    for (relative, expected) in &snapshot.files {
        let source = join_relative(&snapshot.root, relative);
        let source_metadata = std::fs::symlink_metadata(&source)
            .map_err(|error| io_error("inspect a memory snapshot source", &source, error))?;
        if is_symlink_or_reparse(&source_metadata) {
            return Err(OpenBitFunError::io(format!(
                "Refusing to copy a linked memory snapshot source: {}",
                source.display()
            )));
        }
        if !source_metadata.is_file() {
            return Err(OpenBitFunError::io(format!(
                "Refusing to copy a non-regular memory snapshot source: {}",
                source.display()
            )));
        }

        let target = join_relative(stage, relative);
        let parent = relative_parent(relative);
        match ensure_directory_chain(stage, parent)? {
            DirectoryChain::Ready => {}
            DirectoryChain::Unsafe => {
                return Err(OpenBitFunError::io(format!(
                    "Refusing to create a linked or non-directory stage parent for {}",
                    target.display()
                )))
            }
        }
        std::fs::copy(&source, &target)
            .map_err(|error| io_error("copy a memory snapshot file", &target, error))?;
        let copied = fingerprint_path(&target).map_err(|error| {
            io_error("fingerprint a copied memory snapshot file", &target, error)
        })?;
        if copied != *expected {
            return Err(OpenBitFunError::io(format!(
                "A memory snapshot file changed while the stage was seeded: {}",
                source.display()
            )));
        }
    }
    Ok(())
}

/// Fingerprints the named stage files as `relative path -> lowercase hex SHA-256`.
///
/// This is how a runner records `derived_snapshot` for `raw_memories.md` and
/// `rollout_summaries/**`. A missing, linked or non-regular stage entry is an error: a
/// runner must not record a hash it did not read.
///
/// Blocking: call from `tokio::task::spawn_blocking`.
pub(crate) fn fingerprint_stage_paths(
    stage: &Path,
    paths: &[String],
) -> OpenBitFunResult<BTreeMap<String, String>> {
    let mut fingerprints = BTreeMap::new();
    for raw_path in paths {
        let Some(relative) = normalize_relative_path(raw_path) else {
            return Err(OpenBitFunError::validation(format!(
                "A memory stage path is not a relative path: {raw_path}"
            )));
        };
        let path = join_relative(stage, &relative);
        let metadata = std::fs::symlink_metadata(&path).map_err(|error| {
            io_error("inspect a memory stage file to fingerprint", &path, error)
        })?;
        if is_symlink_or_reparse(&metadata) || !metadata.is_file() {
            return Err(OpenBitFunError::io(format!(
                "Refusing to fingerprint a linked or non-regular memory stage entry: {}",
                path.display()
            )));
        }
        let fingerprint = fingerprint_path(&path)
            .map_err(|error| io_error("fingerprint a memory stage file", &path, error))?;
        fingerprints.insert(relative, fingerprint.sha256_hex());
    }
    Ok(fingerprints)
}

/// Fingerprints the whole stage tree as `relative path -> lowercase hex SHA-256`.
///
/// Uses the same exclusions and the same link/non-regular rejection as
/// [`snapshot_official_memory_root`], so the two maps are directly comparable.
///
/// Blocking: call from `tokio::task::spawn_blocking`.
pub(crate) fn fingerprint_stage_tree(stage: &Path) -> OpenBitFunResult<BTreeMap<String, String>> {
    let files = walk_memory_tree(stage).map_err(|error| error.into_io_error(stage))?;
    Ok(files
        .into_iter()
        .map(|(relative, fingerprint)| (relative, fingerprint.sha256_hex()))
        .collect())
}

/// Publishes one completed phase 2 stage into the official memory tree.
///
/// The order is fixed and observable:
///
/// 1. the stage root must be outside the official root;
/// 2. the official tree is re-snapshotted and must still equal
///    [`Phase2PublishRequest::official_snapshot`];
/// 3. the stage is walked and every path is classified; both root model outputs must be
///    present when [`Phase2PublishRequest::require_model_outputs`] is set, and a seed-only
///    publish that is not a model run may carry neither;
/// 4. the owner anchor bootstrap fence is taken exactly once, then every scope witness is
///    re-observed under its own owner lock, in ascending `workspace_id` order, and the
///    fence plus all guards are held until this function returns; the caller-declared
///    no-cohort exemption skips only the witness part of this step when there is no
///    witness at all — the fence is still taken and held — and an empty witness set
///    without that exemption is `legacy_scope_stale`;
/// 5. the official tree is re-snapshotted once more, which narrows the window opened by
///    the owner lock acquisition;
/// 6. every target is preflighted;
/// 7. owner-derived inputs, then `MEMORY.md` and `memory_summary.md`, then `skills/**`
///    additions and modifications are published; then the owner's declared cohort removals
///    and the removed skills are deleted;
/// 8. the official tree is re-snapshotted and compared with the expected final map.
///
/// The fence and the guards are runtime-only and are released by being dropped when this
/// function returns. Nothing here is persisted about the publish decision itself.
pub(crate) async fn publish_phase2_stage(
    request: Phase2PublishRequest<'_>,
) -> Phase2PublishOutcome {
    let outcome = match publish_phase2_stage_inner(&request).await {
        Ok(outcome) => outcome,
        Err(stop) => stop.into_outcome(),
    };
    match &outcome {
        Phase2PublishOutcome::Published {
            written,
            deleted,
            skipped,
        } => debug!(
            "Memory phase 2 stage published: written={} deleted={} skipped={}",
            written.len(),
            deleted.len(),
            skipped.len()
        ),
        Phase2PublishOutcome::Refused { code, .. } => {
            debug!("Memory phase 2 stage publish refused: code={code}")
        }
        Phase2PublishOutcome::Failed {
            code,
            written,
            deleted,
            ..
        } => warn!(
            "Memory phase 2 stage publish failed: code={code} written={written} deleted={deleted}"
        ),
    }
    outcome
}

async fn publish_phase2_stage_inner(
    request: &Phase2PublishRequest<'_>,
) -> Result<Phase2PublishOutcome, PublishStop> {
    // 1. The stage must be a different tree. A stage inside the official root would let
    // a model write reach the official tree through the stage itself, and publishing a
    // stage that contains the official root would make every deletion unsafe.
    validate_stage_location(request.official_root, request.stage_root)?;
    ensure_snapshot_root(request)?;

    // 2. A concurrent official change since the snapshot refuses before any write: the
    // stage was produced against the snapshot, so publishing it would silently undo
    // whatever else changed the tree.
    resnapshot_official(request.official_root, request.official_snapshot, 0, 0).await?;

    // 3. The stage walk is the only place the model's tree is read.
    let stage_root = request.stage_root.to_path_buf();
    let stage_files = match spawn_blocking_job(move || walk_memory_tree(&stage_root)).await {
        Some(Ok(files)) => files,
        Some(Err(error)) => {
            return Err(PublishStop::refused("stage_tree_unsafe", error.detail()))
        }
        None => {
            return Err(PublishStop::failed(
                "publish_task_failed",
                "stage_walk_interrupted",
                0,
                0,
            ))
        }
    };

    // 4. Classification. Everything that makes the publish illegal is decided here,
    // before any lock is taken and before any byte is written.
    let plan = build_publish_plan(
        request.official_snapshot,
        &stage_files,
        request.derived_snapshot,
        request.allowed_owner_additions,
        request.owner_removed_derived_inputs,
        request.require_model_outputs,
    )?;

    // 5. Owner scope fence: the owner anchor bootstrap fence and every scope's control lock
    // stay alive until this function returns. The witness loop is skipped only for the
    // caller-declared no-cohort case, which still holds the bootstrap fence.
    let _fence = acquire_scope_guards(
        request.paths,
        request.scopes,
        request.allow_empty_scope_witness,
    )
    .await?;

    // 6. Re-snapshot under the locks. A change that landed while the locks were being
    // acquired is refused here instead of being overwritten.
    resnapshot_official(request.official_root, request.official_snapshot, 0, 0).await?;

    // 7. Preflight every target.
    let PublishPlan {
        writes,
        deletes,
        skipped,
        expected_final,
    } = plan;
    let preflight_root = request.official_root.to_path_buf();
    let (writes, deletes) = match spawn_blocking_job(move || {
        preflight_plan(&preflight_root, writes, deletes)
    })
    .await
    {
        Some(Ok(planned)) => planned,
        Some(Err(stop)) => return Err(stop),
        None => {
            return Err(PublishStop::failed(
                "publish_task_failed",
                "preflight_interrupted",
                0,
                0,
            ))
        }
    };

    // 8. Publish per file, deterministically.
    let mut written: Vec<String> = Vec::with_capacity(writes.len());
    for relative in writes {
        let target_expected = request.official_snapshot.fingerprint(&relative).copied();
        let Some(stage_expected) = stage_files.get(&relative).copied() else {
            return Err(PublishStop::failed(
                "stage_changed",
                step_detail("stage_entry_missing", &relative),
                written.len(),
                0,
            ));
        };
        let official_root = request.official_root.to_path_buf();
        let stage_root = request.stage_root.to_path_buf();
        let step = relative.clone();
        let verified = spawn_blocking_job(move || {
            verify_write_step(
                &official_root,
                &stage_root,
                &step,
                target_expected,
                stage_expected,
            )
        })
        .await;
        match verified {
            Some(Ok(())) => {}
            Some(Err((code, detail))) => {
                return Err(PublishStop::failed(code, detail, written.len(), 0))
            }
            None => {
                return Err(PublishStop::failed(
                    "publish_task_failed",
                    "verify_interrupted",
                    written.len(),
                    0,
                ))
            }
        }

        let source = join_relative(request.stage_root, &relative);
        let target = join_relative(request.official_root, &relative);
        if let Err(error) = JsonFileStore.copy_file_atomic_strict(&source, &target).await {
            return Err(PublishStop::failed(
                "write_failed",
                json_store_detail(&error),
                written.len(),
                0,
            ));
        }
        written.push(relative);
    }

    let mut deleted: Vec<String> = Vec::with_capacity(deletes.len());
    for relative in deletes {
        let target_expected = request.official_snapshot.fingerprint(&relative).copied();
        let official_root = request.official_root.to_path_buf();
        let step = relative.clone();
        let removed =
            spawn_blocking_job(move || delete_step(&official_root, &step, target_expected)).await;
        match removed {
            Some(Ok(())) => deleted.push(relative),
            Some(Err((code, detail))) => {
                return Err(PublishStop::failed(code, detail, written.len(), deleted.len()))
            }
            None => {
                return Err(PublishStop::failed(
                    "publish_task_failed",
                    "delete_interrupted",
                    written.len(),
                    deleted.len(),
                ))
            }
        }
    }

    // 9. The published tree must be exactly the expected final map. A mismatch is a
    // failure, never a rollback: this module owns no transaction.
    let written_count = written.len();
    let deleted_count = deleted.len();
    let post_root = request.official_root.to_path_buf();
    let post = spawn_blocking_job(move || match walk_memory_tree(&post_root) {
        Ok(files) => Ok(files == expected_final),
        Err(error) => Err(error.detail()),
    })
    .await;
    match post {
        Some(Ok(true)) => Ok(Phase2PublishOutcome::Published {
            written,
            deleted,
            skipped,
        }),
        Some(Ok(false)) => Err(PublishStop::failed(
            "post_publish_mismatch",
            "official_tree_differs_from_expected",
            written_count,
            deleted_count,
        )),
        Some(Err(detail)) => Err(PublishStop::failed(
            "post_publish_mismatch",
            detail,
            written_count,
            deleted_count,
        )),
        None => Err(PublishStop::failed(
            "publish_task_failed",
            "post_publish_interrupted",
            written_count,
            deleted_count,
        )),
    }
}

/// Why one publish stopped before [`Phase2PublishOutcome`].
enum PublishStop {
    Refused {
        code: &'static str,
        detail: String,
    },
    Failed {
        code: &'static str,
        detail: String,
        written: usize,
        deleted: usize,
    },
}

impl PublishStop {
    fn refused(code: &'static str, detail: impl Into<String>) -> Self {
        Self::Refused {
            code,
            detail: bounded_detail(detail),
        }
    }

    fn failed(
        code: &'static str,
        detail: impl Into<String>,
        written: usize,
        deleted: usize,
    ) -> Self {
        Self::Failed {
            code,
            detail: bounded_detail(detail),
            written,
            deleted,
        }
    }

    fn into_outcome(self) -> Phase2PublishOutcome {
        match self {
            Self::Refused { code, detail } => Phase2PublishOutcome::Refused { code, detail },
            Self::Failed {
                code,
                detail,
                written,
                deleted,
            } => Phase2PublishOutcome::Failed {
                code,
                detail,
                written,
                deleted,
            },
        }
    }
}

/// The ordered change set one publish applies.
struct PublishPlan {
    writes: Vec<String>,
    deletes: Vec<String>,
    skipped: Vec<String>,
    expected_final: BTreeMap<String, Phase2FileFingerprint>,
}

/// Decides every illegal change before anything is written.
fn build_publish_plan(
    official: &Phase2OfficialSnapshot,
    stage: &BTreeMap<String, Phase2FileFingerprint>,
    derived_snapshot: &BTreeMap<String, String>,
    allowed_owner_additions: &BTreeMap<String, String>,
    owner_removed_derived_inputs: &BTreeMap<String, String>,
    require_model_outputs: bool,
) -> Result<PublishPlan, PublishStop> {
    verify_derived_inputs(stage, derived_snapshot)?;
    let removed_derived =
        verify_owner_removed_derived_inputs(official, stage, derived_snapshot, owner_removed_derived_inputs)?;
    if require_model_outputs {
        // Only a model run promises both root outputs. A seed-only pass never ran the
        // model, so it may legitimately have neither file, and this module must neither
        // require them nor create empty ones.
        verify_required_outputs(stage)?;
    }
    verify_immutable_inputs(official, stage, allowed_owner_additions)?;

    let mut derived_writes: Vec<String> = Vec::new();
    let mut primary_writes: Vec<String> = Vec::new();
    let mut skill_writes: Vec<String> = Vec::new();
    let mut skipped: Vec<String> = Vec::new();
    let mut expected_final = official.files.clone();

    for (relative, fingerprint) in stage {
        let class = phase2_path_class(relative);
        if class == Phase2PathClass::GeneratedArtifact {
            // Never part of a tree: the walk excludes these paths on both sides.
            continue;
        }
        if official.fingerprint(relative) == Some(fingerprint) {
            skipped.push(relative.clone());
            continue;
        }
        expected_final.insert(relative.clone(), *fingerprint);
        match class {
            Phase2PathClass::OwnerDerivedInput => derived_writes.push(relative.clone()),
            Phase2PathClass::ModelOutput if is_under(relative, SKILLS_DIR_NAME) => {
                skill_writes.push(relative.clone())
            }
            _ => primary_writes.push(relative.clone()),
        }
    }

    // `MEMORY.md` before `memory_summary.md`: a reader that resolves the index first
    // never sees a summary that describes an index it has not read yet.
    let mut ordered_primary: Vec<String> = Vec::new();
    for name in [MEMORY_FILE_NAME, MEMORY_SUMMARY_FILE_NAME] {
        if let Some(index) = primary_writes.iter().position(|path| path == name) {
            ordered_primary.push(primary_writes.remove(index));
        }
    }
    ordered_primary.extend(primary_writes);

    let mut deletes: Vec<String> = Vec::with_capacity(removed_derived.len());
    // The owner's own pre-model removals come first. They are not a model change: the
    // sync that built the stage already dropped these summaries from the cohort.
    for relative in &removed_derived {
        deletes.push(relative.clone());
        expected_final.remove(relative);
    }
    for relative in official.files.keys() {
        if stage.contains_key(relative) {
            continue;
        }
        match phase2_path_class(relative) {
            // Only a model-owned skill may disappear. The two required outputs, the
            // owner-derived inputs and every hand-written input are refused here even
            // when a preceding check would have caught the same fact, so no path can
            // be dropped by omission.
            Phase2PathClass::ModelOutput if is_under(relative, SKILLS_DIR_NAME) => {
                deletes.push(relative.clone());
                expected_final.remove(relative);
            }
            Phase2PathClass::ModelOutput => {
                // This arm is the deletion guard, not the existence requirement: it fires
                // in both modes, because a root output the official tree holds may never
                // be dropped by any publish. A seed-only publish may have no such file at
                // all, but it may not remove one that exists.
                return Err(PublishStop::refused(
                    "required_output_missing",
                    step_detail("model_output_dropped", relative),
                ))
            }
            Phase2PathClass::OwnerDerivedInput => {
                if removed_derived.contains(relative) {
                    // Already planned as an owner removal above.
                    continue;
                }
                return Err(PublishStop::refused(
                    "derived_input_changed",
                    step_detail("derived_input_missing", relative),
                ))
            }
            Phase2PathClass::ImmutableInput => {
                return Err(PublishStop::refused(
                    "immutable_input_changed",
                    step_detail("immutable_input_missing", relative),
                ))
            }
            Phase2PathClass::GeneratedArtifact => continue,
        }
    }

    let mut writes = derived_writes;
    writes.extend(ordered_primary);
    writes.extend(skill_writes);

    Ok(PublishPlan {
        writes,
        deletes,
        skipped,
        expected_final,
    })
}

/// The stage must carry exactly the owner's derived input bytes and nothing extra.
fn verify_derived_inputs(
    stage: &BTreeMap<String, Phase2FileFingerprint>,
    derived_snapshot: &BTreeMap<String, String>,
) -> Result<(), PublishStop> {
    let mut expected: BTreeMap<String, String> = BTreeMap::new();
    for (raw_path, hex_digest) in derived_snapshot {
        let Some(relative) = normalize_relative_path(raw_path) else {
            return Err(PublishStop::refused(
                "derived_input_changed",
                "derived_snapshot_path_invalid",
            ));
        };
        if !is_phase2_derived_input(&relative) {
            return Err(PublishStop::refused(
                "derived_input_changed",
                step_detail("derived_snapshot_names_other_path", &relative),
            ));
        }
        let normalized = hex_digest.to_ascii_lowercase();
        if !is_sha256_hex(&normalized) {
            return Err(PublishStop::refused(
                "derived_input_changed",
                step_detail("derived_snapshot_hash_invalid", &relative),
            ));
        }
        if expected.insert(relative.clone(), normalized).is_some() {
            return Err(PublishStop::refused(
                "derived_input_changed",
                step_detail("derived_snapshot_path_duplicate", &relative),
            ));
        }
    }

    let observed: BTreeMap<String, String> = stage
        .iter()
        .filter(|(relative, _)| is_phase2_derived_input(relative))
        .map(|(relative, fingerprint)| (relative.clone(), fingerprint.sha256_hex()))
        .collect();
    if observed != expected {
        return Err(PublishStop::refused(
            "derived_input_changed",
            "derived_input_mismatch",
        ));
    }
    Ok(())
}

/// Validates the owner's declared removals of derived inputs that left the cohort.
///
/// Returns the accepted `rollout_summaries/**` paths, sorted. An official derived input
/// missing from the stage is only allowed to disappear when it is accepted here: the
/// stage sync prunes out-of-cohort summaries before the model runs, so the publish needs
/// an exact, hash-pinned channel for the owner's own removal instead of refusing every
/// cohort shrink forever.
///
/// This is never a model permission. Every entry must name a `rollout_summaries/**` file
/// the snapshot still holds with exactly the pinned bytes, and it must be absent from both
/// the stage and the owner's derived snapshot. Anything else refuses the whole publish, and
/// `raw_memories.md` can not be removed at all because it is always rewritten.
fn verify_owner_removed_derived_inputs(
    official: &Phase2OfficialSnapshot,
    stage: &BTreeMap<String, Phase2FileFingerprint>,
    derived_snapshot: &BTreeMap<String, String>,
    owner_removed_derived_inputs: &BTreeMap<String, String>,
) -> Result<BTreeSet<String>, PublishStop> {
    let snapshot_derived: BTreeSet<String> = derived_snapshot
        .keys()
        .filter_map(|raw_path| normalize_relative_path(raw_path))
        .collect();

    let mut accepted: BTreeSet<String> = BTreeSet::new();
    for (raw_path, pinned_hex) in owner_removed_derived_inputs {
        let Some(relative) = normalize_relative_path(raw_path) else {
            return Err(PublishStop::refused(
                "derived_input_changed",
                "owner_removed_path_invalid",
            ));
        };
        if !is_phase2_derived_input(&relative) {
            return Err(PublishStop::refused(
                "derived_input_changed",
                step_detail("owner_removed_not_derived", &relative),
            ));
        }
        if relative == RAW_MEMORIES_FILENAME {
            // The raw input is rewritten from the owner's current bytes on every pass, so
            // there is no such thing as removing it. Only cohort summaries are pruned.
            return Err(PublishStop::refused(
                "derived_input_changed",
                step_detail("owner_removed_raw_memories", &relative),
            ));
        }
        if !is_under(&relative, ROLLOUT_SUMMARIES_DIR_NAME) {
            return Err(PublishStop::refused(
                "derived_input_changed",
                step_detail("owner_removed_not_summary", &relative),
            ));
        }
        if !accepted.insert(relative.clone()) {
            return Err(PublishStop::refused(
                "derived_input_changed",
                step_detail("owner_removed_path_duplicate", &relative),
            ));
        }
        let Some(official_fingerprint) = official.fingerprint(&relative) else {
            return Err(PublishStop::refused(
                "derived_input_changed",
                step_detail("owner_removed_not_in_official", &relative),
            ));
        };
        let normalized = pinned_hex.to_ascii_lowercase();
        if !is_sha256_hex(&normalized) {
            return Err(PublishStop::refused(
                "derived_input_changed",
                step_detail("owner_removed_hash_invalid", &relative),
            ));
        }
        if normalized != official_fingerprint.sha256_hex() {
            return Err(PublishStop::refused(
                "derived_input_changed",
                step_detail("owner_removed_hash_mismatch", &relative),
            ));
        }
        if stage.contains_key(&relative) {
            return Err(PublishStop::refused(
                "derived_input_changed",
                step_detail("owner_removed_present_in_stage", &relative),
            ));
        }
        if snapshot_derived.contains(&relative) {
            return Err(PublishStop::refused(
                "derived_input_changed",
                step_detail("owner_removed_in_derived_snapshot", &relative),
            ));
        }
    }
    Ok(accepted)
}

/// Both model outputs must exist, so a deletion can never be published as success.
///
/// Called only for a publish that declares a model run
/// ([`Phase2PublishRequest::require_model_outputs`]).
fn verify_required_outputs(
    stage: &BTreeMap<String, Phase2FileFingerprint>,
) -> Result<(), PublishStop> {
    for name in [MEMORY_FILE_NAME, MEMORY_SUMMARY_FILE_NAME] {
        if !stage.contains_key(name) {
            return Err(PublishStop::refused(
                "required_output_missing",
                step_detail("required_output_missing", name),
            ));
        }
    }
    Ok(())
}

/// Hand-written and extension input may not be added, modified or deleted by a model.
fn verify_immutable_inputs(
    official: &Phase2OfficialSnapshot,
    stage: &BTreeMap<String, Phase2FileFingerprint>,
    allowed_owner_additions: &BTreeMap<String, String>,
) -> Result<(), PublishStop> {
    let allowed: BTreeMap<String, String> = allowed_owner_additions
        .iter()
        .filter_map(|(raw_path, hex_digest)| {
            normalize_relative_path(raw_path)
                .map(|relative| (relative, hex_digest.to_ascii_lowercase()))
        })
        .collect();

    for (relative, fingerprint) in stage {
        if phase2_path_class(relative) != Phase2PathClass::ImmutableInput {
            continue;
        }
        if official.fingerprint(relative) == Some(fingerprint) {
            continue;
        }
        // The one allowed addition: the official tree has no such path and the runner
        // declared these exact bytes as the owner's own seed.
        let owner_seeded = official.fingerprint(relative).is_none()
            && allowed
                .get(relative)
                .is_some_and(|hex_digest| *hex_digest == fingerprint.sha256_hex());
        if owner_seeded {
            continue;
        }
        return Err(PublishStop::refused(
            "immutable_input_changed",
            step_detail("immutable_input_changed", relative),
        ));
    }
    Ok(())
}

/// Re-reads the official tree and requires it to equal the snapshot the stage was
/// produced against.
async fn resnapshot_official(
    official_root: &Path,
    expected: &Phase2OfficialSnapshot,
    written: usize,
    deleted: usize,
) -> Result<(), PublishStop> {
    let root = official_root.to_path_buf();
    match spawn_blocking_job(move || snapshot_official_memory_root(&root)).await {
        Some(Ok(current)) if current.files == expected.files => Ok(()),
        Some(Ok(_)) => Err(PublishStop::refused(
            "official_changed",
            "official_tree_changed",
        )),
        Some(Err(_)) => Err(PublishStop::refused(
            "official_changed",
            "official_tree_unreadable",
        )),
        None => Err(PublishStop::failed(
            "publish_task_failed",
            "official_walk_interrupted",
            written,
            deleted,
        )),
    }
}

/// Requires the stage root to be a different tree from the official root.
fn validate_stage_location(official_root: &Path, stage_root: &Path) -> Result<(), PublishStop> {
    let official = canonicalize_or_stop(
        official_root,
        "unsafe_target",
        "official_root_unresolved",
    )?;
    let stage = match dunce::canonicalize(stage_root) {
        Ok(stage) => stage,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(PublishStop::refused(
                "stage_tree_unsafe",
                "stage_root_missing",
            ))
        }
        Err(_) => {
            return Err(PublishStop::refused(
                "stage_tree_unsafe",
                "stage_root_unresolved",
            ))
        }
    };

    if same_path(&official, &stage) {
        return Err(PublishStop::refused(
            "unsafe_target",
            "stage_root_is_official_root",
        ));
    }
    if path_is_within(&stage, &official) {
        return Err(PublishStop::refused(
            "unsafe_target",
            "stage_root_inside_official_root",
        ));
    }
    if path_is_within(&official, &stage) {
        return Err(PublishStop::refused(
            "unsafe_target",
            "official_root_inside_stage_root",
        ));
    }
    Ok(())
}

/// Requires the snapshot to describe the same official root the publish writes into.
fn ensure_snapshot_root(request: &Phase2PublishRequest<'_>) -> Result<(), PublishStop> {
    let official = canonicalize_or_stop(
        request.official_root,
        "unsafe_target",
        "official_root_unresolved",
    )?;
    let snapshot_root = canonicalize_or_stop(
        request.official_snapshot.root(),
        "official_changed",
        "snapshot_root_unresolved",
    )?;
    if same_path(&official, &snapshot_root) {
        Ok(())
    } else {
        Err(PublishStop::refused(
            "official_changed",
            "snapshot_root_mismatch",
        ))
    }
}

fn canonicalize_or_stop(
    path: &Path,
    code: &'static str,
    reason: &'static str,
) -> Result<PathBuf, PublishStop> {
    dunce::canonicalize(path).map_err(|_| PublishStop::refused(code, reason))
}

/// Preflights every target before the first write.
///
/// Existing ancestors of a target must be plain directories and an existing target must
/// be a regular file. Missing ancestors are allowed: publishing a new skill legitimately
/// creates its directory. Deletion targets must exist as regular files.
fn preflight_plan(
    official_root: &Path,
    writes: Vec<String>,
    deletes: Vec<String>,
) -> Result<(Vec<String>, Vec<String>), PublishStop> {
    for relative in writes.iter().chain(deletes.iter()) {
        if let Err((reason, prefix)) = check_official_ancestors(official_root, relative) {
            return Err(PublishStop::refused(
                "unsafe_target",
                step_detail(reason, &prefix),
            ));
        }
    }
    for relative in &writes {
        if let TargetState::Unsafe(reason) = probe_target(&join_relative(official_root, relative)) {
            return Err(PublishStop::refused(
                "unsafe_target",
                step_detail(reason, relative),
            ));
        }
    }
    for relative in &deletes {
        match probe_target(&join_relative(official_root, relative)) {
            TargetState::Unsafe(reason) => {
                return Err(PublishStop::refused(
                    "unsafe_target",
                    step_detail(reason, relative),
                ))
            }
            TargetState::Missing => {
                return Err(PublishStop::refused(
                    "official_changed",
                    step_detail("delete_target_missing", relative),
                ))
            }
            TargetState::Regular(_) => {}
        }
    }
    Ok((writes, deletes))
}

/// Requires every existing ancestor of one relative path to be a plain directory.
///
/// Returns the offending relative prefix and a bounded reason. A missing ancestor ends
/// the walk: the publish creates the remaining directories itself.
fn check_official_ancestors(
    official_root: &Path,
    relative: &str,
) -> Result<(), (&'static str, String)> {
    let Some(parent) = relative_parent_checked(relative) else {
        return Err(("path_invalid", relative.to_owned()));
    };
    let mut prefix = String::new();
    for part in parent.split('/').filter(|part| !part.is_empty()) {
        if !prefix.is_empty() {
            prefix.push('/');
        }
        prefix.push_str(part);
        match std::fs::symlink_metadata(join_relative(official_root, &prefix)) {
            Ok(metadata) if is_symlink_or_reparse(&metadata) => {
                return Err(("parent_symlink", prefix))
            }
            Ok(metadata) if !metadata.is_dir() => return Err(("parent_not_directory", prefix)),
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(_) => return Err(("parent_unreadable", prefix)),
        }
    }
    Ok(())
}

/// Verifies one planned write immediately before it is applied.
fn verify_write_step(
    official_root: &Path,
    stage_root: &Path,
    relative: &str,
    target_expected: Option<Phase2FileFingerprint>,
    stage_expected: Phase2FileFingerprint,
) -> Result<(), (&'static str, String)> {
    match probe_target(&join_relative(official_root, relative)) {
        TargetState::Missing => {
            if target_expected.is_some() {
                return Err(("official_changed", step_detail("target_missing", relative)));
            }
        }
        TargetState::Regular(fingerprint) => {
            if target_expected != Some(fingerprint) {
                return Err(("official_changed", step_detail("target_changed", relative)));
            }
        }
        TargetState::Unsafe(reason) => {
            return Err(("official_changed", step_detail(reason, relative)))
        }
    }

    match probe_target(&join_relative(stage_root, relative)) {
        TargetState::Regular(fingerprint) if fingerprint == stage_expected => Ok(()),
        TargetState::Regular(_) => Err((
            "stage_changed",
            step_detail("stage_file_changed", relative),
        )),
        TargetState::Missing => Err(("stage_changed", step_detail("stage_file_missing", relative))),
        TargetState::Unsafe(reason) => Err(("stage_changed", step_detail(reason, relative))),
    }
}

/// Verifies and removes one planned deletion immediately before it is applied.
fn delete_step(
    official_root: &Path,
    relative: &str,
    target_expected: Option<Phase2FileFingerprint>,
) -> Result<(), (&'static str, String)> {
    let target = join_relative(official_root, relative);
    match probe_target(&target) {
        TargetState::Regular(fingerprint) if target_expected == Some(fingerprint) => {}
        TargetState::Regular(_) => {
            return Err((
                "official_changed",
                step_detail("delete_target_changed", relative),
            ))
        }
        TargetState::Missing => {
            return Err((
                "official_changed",
                step_detail("delete_target_missing", relative),
            ))
        }
        TargetState::Unsafe(reason) => {
            return Err(("official_changed", step_detail(reason, relative)))
        }
    }
    std::fs::remove_file(&target)
        .map_err(|error| ("write_failed", step_detail(io_kind_label(error.kind()), relative)))
}

/// What one target path currently is.
enum TargetState {
    Missing,
    Regular(Phase2FileFingerprint),
    /// A link, a directory, a special file or an unreadable entry: never a target.
    Unsafe(&'static str),
}

fn probe_target(path: &Path) -> TargetState {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return TargetState::Missing,
        Err(_) => return TargetState::Unsafe("target_unreadable"),
    };
    if is_symlink_or_reparse(&metadata) {
        return TargetState::Unsafe("target_symlink");
    }
    if metadata.is_dir() {
        return TargetState::Unsafe("target_is_directory");
    }
    if !metadata.is_file() {
        return TargetState::Unsafe("target_not_regular");
    }
    match fingerprint_path(path) {
        Ok(fingerprint) => TargetState::Regular(fingerprint),
        Err(_) => TargetState::Unsafe("target_unreadable"),
    }
}

/// One directory-chain step while seeding a stage.
enum DirectoryChain {
    Ready,
    /// An existing component is a link or not a directory.
    Unsafe,
}

/// Creates the missing components of `relative_parent` below `root` one at a time, so a
/// linked component can never redirect the write outside the stage.
fn ensure_directory_chain(root: &Path, relative_parent: &str) -> OpenBitFunResult<DirectoryChain> {
    let mut current = root.to_path_buf();
    for part in relative_parent.split('/').filter(|part| !part.is_empty()) {
        current.push(part);
        match std::fs::symlink_metadata(&current) {
            Ok(metadata) => {
                if is_symlink_or_reparse(&metadata) || !metadata.is_dir() {
                    return Ok(DirectoryChain::Unsafe);
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                std::fs::create_dir(&current).map_err(|error| {
                    io_error("create a memory stage parent directory", &current, error)
                })?;
            }
            Err(error) => {
                return Err(io_error(
                    "inspect a memory stage parent directory",
                    &current,
                    error,
                ))
            }
        }
    }
    Ok(DirectoryChain::Ready)
}

/// Creates the stage root when it is missing and refuses a linked or non-directory one.
fn prepare_stage_root(stage: &Path) -> OpenBitFunResult<()> {
    match std::fs::symlink_metadata(stage) {
        Ok(metadata) => {
            if is_symlink_or_reparse(&metadata) {
                return Err(OpenBitFunError::io(format!(
                    "Refusing a linked memory stage root: {}",
                    stage.display()
                )));
            }
            if !metadata.is_dir() {
                return Err(OpenBitFunError::io(format!(
                    "A memory stage root is not a directory: {}",
                    stage.display()
                )));
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            std::fs::create_dir_all(stage)
                .map_err(|error| io_error("create the memory stage root", stage, error))?;
        }
        Err(error) => return Err(io_error("inspect the memory stage root", stage, error)),
    }
    Ok(())
}

/// A bounded reason a memory tree could not be read.
#[derive(Debug, Clone, PartialEq, Eq)]
struct MemoryTreeError {
    reason: &'static str,
    relative: Option<String>,
}

impl MemoryTreeError {
    fn root(reason: &'static str) -> Self {
        Self {
            reason,
            relative: None,
        }
    }

    fn at(reason: &'static str, relative: impl Into<String>) -> Self {
        Self {
            reason,
            relative: Some(relative.into()),
        }
    }

    fn detail(&self) -> String {
        match &self.relative {
            Some(relative) => bounded_detail(format!("{}: {relative}", self.reason)),
            None => self.reason.to_owned(),
        }
    }

    fn into_io_error(self, root: &Path) -> OpenBitFunError {
        OpenBitFunError::io(format!(
            "Failed to read the memory tree {}: {}",
            root.display(),
            self.detail()
        ))
    }
}

/// Walks one memory tree strictly.
///
/// `.git` entries and the generated phase 2 artifacts are excluded. Links and reparse
/// points, non-regular entries, non-UTF-8 names and unreadable directories are errors
/// instead of being skipped: a tree that cannot be described exactly cannot be
/// published or compared.
fn walk_memory_tree(
    root: &Path,
) -> Result<BTreeMap<String, Phase2FileFingerprint>, MemoryTreeError> {
    let metadata = match std::fs::symlink_metadata(root) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(MemoryTreeError::root("root_missing"))
        }
        Err(_) => return Err(MemoryTreeError::root("root_unreadable")),
    };
    if is_symlink_or_reparse(&metadata) {
        return Err(MemoryTreeError::root("root_symlink"));
    }
    if !metadata.is_dir() {
        return Err(MemoryTreeError::root("root_not_directory"));
    }

    let mut files: BTreeMap<String, Phase2FileFingerprint> = BTreeMap::new();
    let mut pending: Vec<(PathBuf, String)> = vec![(root.to_path_buf(), String::new())];
    while let Some((directory, prefix)) = pending.pop() {
        let unreadable =
            || MemoryTreeError::at("directory_unreadable", display_relative(&prefix));
        let entries = std::fs::read_dir(&directory).map_err(|_| unreadable())?;
        for entry in entries {
            let entry = entry.map_err(|_| unreadable())?;
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                return Err(MemoryTreeError::at("entry_name_not_utf8", prefix));
            };
            if name == GIT_DIR_NAME {
                continue;
            }
            let relative = if prefix.is_empty() {
                name
            } else {
                format!("{prefix}/{name}")
            };
            if is_phase2_never_published(&relative) {
                continue;
            }

            let path = entry.path();
            let metadata = std::fs::symlink_metadata(&path)
                .map_err(|_| MemoryTreeError::at("entry_unreadable", relative.clone()))?;
            if is_symlink_or_reparse(&metadata) {
                return Err(MemoryTreeError::at("entry_symlink", relative));
            }
            if metadata.is_dir() {
                pending.push((path, relative));
                continue;
            }
            if !metadata.is_file() {
                return Err(MemoryTreeError::at("entry_not_regular", relative));
            }
            let fingerprint = fingerprint_path(&path)
                .map_err(|_| MemoryTreeError::at("entry_unreadable", relative.clone()))?;
            files.insert(relative, fingerprint);
        }
    }
    Ok(files)
}

/// Streams one regular file through SHA-256 without loading it into the heap.
fn fingerprint_path(path: &Path) -> std::io::Result<Phase2FileFingerprint> {
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; READ_BUFFER_BYTES];
    let mut len: u64 = 0;
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
        len = len.saturating_add(read as u64);
    }
    let digest = hasher.finalize();
    let mut sha256 = [0u8; 32];
    sha256.copy_from_slice(&digest);
    Ok(Phase2FileFingerprint { sha256, len })
}

/// The owner anchor bootstrap fence one publish holds, or the unit type on a build that
/// has no host control surface and therefore no fence to take.
#[cfg(feature = "workspace-intelligence-host")]
type PublishBootstrap = LegacyAnchorBootstrap;

#[cfg(not(feature = "workspace-intelligence-host"))]
type PublishBootstrap = ();

/// Every runtime-only guard one publish holds from the scope fence until it returns.
struct PublishFence {
    /// Each distinct witness's own scope guard, in ascending `workspace_id` order.
    ///
    /// Declared before the fence so these drop first: a scope's control lock is released
    /// before the owner fence that covers it, which is the owner's documented order. Only a
    /// test reads them, because holding the value is the whole contract for a publish.
    #[allow(
        dead_code,
        reason = "held for their Drop: the control locks are released when these go away"
    )]
    scopes: Vec<LockedLegacyScope>,
    /// The owner anchor bootstrap fence, taken exactly once for the whole publish.
    ///
    /// Kept even when there is no scope witness at all, so the publish's own check and
    /// write still cannot interleave with a first enable of a scope it covers.
    #[allow(
        dead_code,
        reason = "held for its Drop: the owner fence is released when this value goes away"
    )]
    bootstrap: PublishBootstrap,
}

/// Takes the owner anchor bootstrap fence once for one publish.
///
/// A fence that cannot be taken refuses the publish: no writer of the owner namespace can be
/// excluded then, so no check of this publish could be linearized with its write. Taking it
/// mints no anchor and writes no control record — it creates only the owner's own inert
/// anchor lock entry.
#[cfg(feature = "workspace-intelligence-host")]
async fn acquire_publish_bootstrap(paths: &PathManager) -> Result<PublishBootstrap, PublishStop> {
    crate::service::workspace_intelligence::scoped_read_io::acquire_legacy_anchor_bootstrap(paths)
        .await
        .map_err(|refusal| PublishStop::refused("legacy_scope_stale", refusal.as_str()))
}

/// A build without the workspace-intelligence host has no owner control surface to
/// serialize, so it takes no fence and keeps the unchanged no-lock behavior.
#[cfg(not(feature = "workspace-intelligence-host"))]
async fn acquire_publish_bootstrap(_paths: &PathManager) -> Result<PublishBootstrap, PublishStop> {
    Ok(())
}

/// One workspace's own control lock, or the compatible no-lock answer.
///
/// The caller supplies the owner anchor bootstrap fence this publish took once, so this
/// never acquires the fence itself: a second acquisition of the same OS lock in one publish
/// would block on the fence that publish already holds.
#[cfg(feature = "workspace-intelligence-host")]
async fn lock_legacy_scope_for(
    paths: &PathManager,
    workspace_id: &str,
    bootstrap: &PublishBootstrap,
) -> LockedLegacyScope {
    crate::service::workspace_intelligence::scoped_read_io::lock_legacy_scope_with_bootstrap(
        paths,
        workspace_id,
        bootstrap,
    )
    .await
}

/// The compatible no-lock answer for a build without the workspace-intelligence host.
///
/// Such a build cannot observe control evidence, so it answers the proved absence for every
/// workspace and takes no scope lock and no fence. That is the same witness such a build's
/// claim captures, so the legacy path stays unchanged and this module never acquires a lock
/// for a record it cannot have.
#[cfg(not(feature = "workspace-intelligence-host"))]
async fn lock_legacy_scope_for(
    _paths: &PathManager,
    workspace_id: &str,
    _bootstrap: &PublishBootstrap,
) -> LockedLegacyScope {
    LockedLegacyScope {
        observation: LegacyScopeObservation::no_record(workspace_id),
        guard: None,
    }
}

/// Fences the whole publish: one owner anchor bootstrap fence, then every witness's own
/// control lock in ascending `workspace_id` order, each re-validated against the observation
/// read under that lock.
///
/// The bootstrap fence is taken exactly once, before any scope lock, and is returned with
/// the scope guards so it is held until the caller drops them. It is deliberately not taken
/// per scope and not released between scopes: a multi-scope cohort would otherwise block on
/// the fence the same publish already holds, and a first enable of a later scope could
/// interleave between two of this publish's own steps.
///
/// An empty witness set is the documented no-cohort case: it is only accepted when the
/// caller set [`Phase2PublishRequest::allow_empty_scope_witness`], and even then it skips
/// nothing beyond the scope loop — no scope lock is taken, the owner bootstrap fence is
/// still taken and held for the publish, and the publish continues through the
/// official-conflict, preflight and per-file steps. Without that exemption an empty set is
/// the same refusal as a stale witness and no fence is taken at all, because a job that
/// cannot name the scope it was claimed under has no fence to hold.
async fn acquire_scope_guards(
    paths: &PathManager,
    scopes: &[Phase2ScopeWitness],
    allow_empty_scope_witness: bool,
) -> Result<PublishFence, PublishStop> {
    if scopes.is_empty() && !allow_empty_scope_witness {
        return Err(PublishStop::refused("legacy_scope_stale", "no_scope_witness"));
    }

    // One fence for the whole publish, including the no-witness case: the fence is what
    // covers the scopes this host cannot lock yet.
    let bootstrap = acquire_publish_bootstrap(paths).await?;

    let ordered: std::collections::BTreeSet<&str> = scopes
        .iter()
        .map(|witness| witness.workspace_id.as_str())
        .collect();
    let mut guards: BTreeMap<&str, LockedLegacyScope> = BTreeMap::new();
    for workspace_id in ordered {
        guards.insert(
            workspace_id,
            lock_legacy_scope_for(paths, workspace_id, &bootstrap).await,
        );
    }

    for witness in scopes {
        let Some(locked) = guards.get(witness.workspace_id.as_str()) else {
            return Err(PublishStop::refused("legacy_scope_stale", "scope_witness_unresolved"));
        };
        if legacy_observation_is_stale(Some(&witness.observation), Some(&locked.observation)) {
            return Err(PublishStop::refused(
                "legacy_scope_stale",
                format!(
                    "workspace_id={} observed={} current={}",
                    witness.workspace_id,
                    witness.observation.diagnostic_code(),
                    locked.observation.diagnostic_code()
                ),
            ));
        }
    }

    Ok(PublishFence {
        scopes: guards.into_values().collect(),
        bootstrap,
    })
}

/// Runs one blocking step off the async worker.
async fn spawn_blocking_job<T, F>(work: F) -> Option<T>
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
{
    tokio::task::spawn_blocking(work).await.ok()
}

/// Joins one `/`-separated relative path below `base`.
///
/// Every part was validated by [`normalize_relative_path`] or produced by
/// [`walk_memory_tree`], so pushing it cannot escape `base`.
fn join_relative(base: &Path, relative: &str) -> PathBuf {
    let mut path = base.to_path_buf();
    for part in relative.split('/').filter(|part| !part.is_empty()) {
        path.push(part);
    }
    path
}

/// The parent part of one `/`-separated relative path; `""` for a root-level file.
fn relative_parent(relative: &str) -> &str {
    match relative.rfind('/') {
        Some(index) => &relative[..index],
        None => "",
    }
}

/// The parent part of one relative path, or `None` when the path is not a plain relative
/// path.
fn relative_parent_checked(relative: &str) -> Option<&str> {
    if normalize_relative_path(relative).is_some() {
        Some(relative_parent(relative))
    } else {
        None
    }
}

/// Normalizes one caller-supplied relative path to `/`-separated, plain components.
///
/// Returns `None` for an empty path, an absolute path, a drive prefix, a parent
/// component and anything the platform would split into more than one normal component.
fn normalize_relative_path(raw: &str) -> Option<String> {
    let mut parts: Vec<&str> = Vec::new();
    for raw_part in raw.split(['/', '\\']) {
        if raw_part.is_empty() || raw_part == "." {
            continue;
        }
        let mut components = Path::new(raw_part).components();
        match (components.next(), components.next()) {
            (Some(Component::Normal(name)), None) => parts.push(name.to_str()?),
            _ => return None,
        }
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("/"))
    }
}

/// True when `value` is a lowercase 64-character hexadecimal SHA-256 digest.
fn is_sha256_hex(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// A comparable rendering of one absolute path.
///
/// Windows filesystems are case-insensitive, so two canonical spellings of one directory
/// may differ only in case and must still compare equal.
fn comparable_path(path: &Path) -> String {
    let text = path.to_string_lossy().replace('\\', "/");
    #[cfg(windows)]
    {
        text.to_lowercase()
    }
    #[cfg(not(windows))]
    {
        text
    }
}

/// True when two canonical paths name the same location.
fn same_path(left: &Path, right: &Path) -> bool {
    comparable_path(left) == comparable_path(right)
}

/// True when `candidate` is `base` or one of its descendants.
fn path_is_within(candidate: &Path, base: &Path) -> bool {
    let mut base_text = comparable_path(base);
    if !base_text.ends_with('/') {
        base_text.push('/');
    }
    comparable_path(candidate).starts_with(&base_text)
}

/// The relative path of one walk prefix, or `.` for the root itself.
fn display_relative(prefix: &str) -> String {
    if prefix.is_empty() {
        ".".to_owned()
    } else {
        prefix.to_owned()
    }
}

/// A bounded reason and at most one relative path.
fn step_detail(reason: &str, relative: &str) -> String {
    bounded_detail(format!("{reason}: {relative}"))
}

/// Truncates one diagnostic detail to [`DETAIL_MAX_CHARS`].
fn bounded_detail(text: impl Into<String>) -> String {
    let text = text.into();
    if text.chars().count() <= DETAIL_MAX_CHARS {
        return text;
    }
    let truncated: String = text.chars().take(DETAIL_MAX_CHARS).collect();
    format!("{truncated} [truncated]")
}

/// A stable label for one atomic-copy failure. The owner's message is never used because
/// it carries an absolute path.
fn json_store_detail(error: &JsonFileStoreError) -> String {
    let label = match error {
        JsonFileStoreError::NoParentDirectory { .. } => "no_parent_directory",
        JsonFileStoreError::CreateParent { .. } => "create_parent",
        JsonFileStoreError::WriteTemp { .. } => "write_temp",
        JsonFileStoreError::Replace { .. } => "replace",
        JsonFileStoreError::ReplaceUnknown { .. } => "replace_unknown",
        JsonFileStoreError::CrossProcessLock { .. } => "lock",
        JsonFileStoreError::CrossProcessLockTask { .. } => "lock_task",
        JsonFileStoreError::FallbackOverwrite { .. } => "fallback_overwrite",
        _ => "copy_failed",
    };
    match deepest_io_kind(error) {
        Some(kind) => format!("copy_failed: {label}: {}", io_kind_label(kind)),
        None => format!("copy_failed: {label}"),
    }
}

/// The deepest `std::io::ErrorKind` of one error's source chain.
fn deepest_io_kind(error: &JsonFileStoreError) -> Option<std::io::ErrorKind> {
    let mut source = std::error::Error::source(error);
    while let Some(current) = source {
        if let Some(io_error) = current.downcast_ref::<std::io::Error>() {
            return Some(io_error.kind());
        }
        source = current.source();
    }
    None
}

/// A stable label for one IO error kind.
fn io_kind_label(kind: std::io::ErrorKind) -> &'static str {
    match kind {
        std::io::ErrorKind::NotFound => "not_found",
        std::io::ErrorKind::PermissionDenied => "permission_denied",
        std::io::ErrorKind::AlreadyExists => "already_exists",
        std::io::ErrorKind::InvalidInput => "invalid_input",
        std::io::ErrorKind::InvalidData => "invalid_data",
        std::io::ErrorKind::WriteZero => "write_zero",
        std::io::ErrorKind::UnexpectedEof => "unexpected_eof",
        std::io::ErrorKind::NotADirectory => "not_a_directory",
        std::io::ErrorKind::IsADirectory => "is_a_directory",
        std::io::ErrorKind::DirectoryNotEmpty => "directory_not_empty",
        std::io::ErrorKind::ReadOnlyFilesystem => "read_only_filesystem",
        std::io::ErrorKind::StorageFull => "storage_full",
        std::io::ErrorKind::FileTooLarge => "file_too_large",
        _ => "io_error",
    }
}

/// One IO error with an English context message and the path it happened for.
fn io_error(context: &str, path: &Path, error: std::io::Error) -> OpenBitFunError {
    OpenBitFunError::io(format!("{context} {}: {error}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    const WORKSPACE_ID: &str = "workspace-phase2-publish";

    /// One isolated official root, one stage root and the path manager the owner locks
    /// are resolved from.
    ///
    /// No anchor and no control record exist here, so the witness is the proved absence
    /// every fresh host observes and no scope lock is taken. A host build still takes the
    /// owner anchor bootstrap fence once for the whole publish, so a fresh no-anchor publish
    /// is fenced even though it has no scope to lock. A live host's control-lock behavior is
    /// covered by `publish_refuses_a_stale_scope_witness_without_writing` and by
    /// `publish_fences_two_scopes_under_one_bootstrap_and_completes`.
    struct Fixture {
        root: tempfile::TempDir,
        official: PathBuf,
        stage: PathBuf,
        paths: Arc<PathManager>,
        scopes: Vec<Phase2ScopeWitness>,
    }

    impl Fixture {
        fn new() -> Self {
            let root = tempfile::tempdir().expect("a temporary root");
            let paths = Arc::new(PathManager::with_user_root_for_tests(root.path().join("user")));
            Self::with_paths(root, paths)
        }

        fn with_paths(root: tempfile::TempDir, paths: Arc<PathManager>) -> Self {
            let official = root.path().join("memories");
            let stage = root.path().join("stage");
            std::fs::create_dir_all(&official).expect("the official root");
            Self {
                root,
                official,
                stage,
                paths,
                scopes: vec![no_record_witness(WORKSPACE_ID)],
            }
        }

        fn write_official(&self, relative: &str, body: &str) {
            write_file(&self.official, relative, body);
        }

        fn write_stage(&self, relative: &str, body: &str) {
            write_file(&self.stage, relative, body);
        }

        fn read_official(&self, relative: &str) -> String {
            std::fs::read_to_string(join_relative(&self.official, relative))
                .unwrap_or_else(|error| panic!("the official file {relative} is readable: {error}"))
        }

        fn snapshot(&self) -> Phase2OfficialSnapshot {
            snapshot_official_memory_root(&self.official).expect("the official tree is readable")
        }

        fn seed_stage(&self, snapshot: &Phase2OfficialSnapshot) {
            copy_snapshot_files_to_stage(snapshot, &self.stage).expect("the stage is seeded");
        }

        async fn publish(
            &self,
            snapshot: &Phase2OfficialSnapshot,
            derived: &BTreeMap<String, String>,
            allowed: &BTreeMap<String, String>,
        ) -> Phase2PublishOutcome {
            let removed = BTreeMap::new();
            self.publish_removing(snapshot, derived, allowed, &removed)
                .await
        }

        /// The model-run shape that also carries the owner's declared cohort removals.
        async fn publish_removing(
            &self,
            snapshot: &Phase2OfficialSnapshot,
            derived: &BTreeMap<String, String>,
            allowed: &BTreeMap<String, String>,
            removed: &BTreeMap<String, String>,
        ) -> Phase2PublishOutcome {
            self.publish_with_flags(snapshot, derived, allowed, removed, false, true)
                .await
        }

        /// Publishes with the documented no-cohort exemption. This is the shape a phase 2
        /// job with zero candidate rows (or only unmapped rows) has: no scope witness at
        /// all, and only the owner's own seed as an immutable addition.
        async fn publish_without_scope_witness(
            &self,
            snapshot: &Phase2OfficialSnapshot,
            derived: &BTreeMap<String, String>,
            allowed: &BTreeMap<String, String>,
        ) -> Phase2PublishOutcome {
            self.publish_seed_only(snapshot, derived, allowed, true).await
        }

        /// The exact seed-only branch: no cohort, no model run, so neither root output
        /// has to exist. `require_outputs` flips just that one flag so a test can prove
        /// the requirement still bites when a model was supposed to run.
        async fn publish_seed_only(
            &self,
            snapshot: &Phase2OfficialSnapshot,
            derived: &BTreeMap<String, String>,
            allowed: &BTreeMap<String, String>,
            require_outputs: bool,
        ) -> Phase2PublishOutcome {
            let removed = BTreeMap::new();
            self.publish_with_flags(
                snapshot,
                derived,
                allowed,
                &removed,
                true,
                require_outputs,
            )
            .await
        }

        async fn publish_with_flags(
            &self,
            snapshot: &Phase2OfficialSnapshot,
            derived: &BTreeMap<String, String>,
            allowed: &BTreeMap<String, String>,
            removed: &BTreeMap<String, String>,
            allow_empty_scope_witness: bool,
            require_model_outputs: bool,
        ) -> Phase2PublishOutcome {
            if allow_empty_scope_witness {
                assert!(
                    self.scopes.is_empty(),
                    "the no-cohort exemption is asserted for an empty witness set"
                );
            }
            publish_phase2_stage(Phase2PublishRequest {
                official_root: &self.official,
                stage_root: &self.stage,
                official_snapshot: snapshot,
                derived_snapshot: derived,
                scopes: &self.scopes,
                paths: self.paths.as_ref(),
                allowed_owner_additions: allowed,
                owner_removed_derived_inputs: removed,
                allow_empty_scope_witness,
                require_model_outputs,
            })
            .await
        }
    }

    fn no_record_witness(workspace_id: &str) -> Phase2ScopeWitness {
        Phase2ScopeWitness::new(workspace_id, LegacyScopeObservation::no_record(workspace_id))
    }

    fn write_file(root: &Path, relative: &str, body: &str) {
        let path = join_relative(root, relative);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("the fixture parent directory");
        }
        std::fs::write(&path, body.as_bytes()).expect("the fixture file");
    }

    /// The owner's declaration for one seeded `extensions/ad_hoc/instructions.md` body.
    fn owner_seeded_instruction(body: &str) -> BTreeMap<String, String> {
        BTreeMap::from([(
            "extensions/ad_hoc/instructions.md".to_owned(),
            Phase2FileFingerprint::from_bytes(body.as_bytes()).sha256_hex(),
        )])
    }

    /// One rollout summary that left the current cohort, as the owner sees it.
    const AGED_OUT_SUMMARY: &str = "rollout_summaries/aged-out.md";

    /// The owner's pinned declaration for one removed rollout summary body.
    fn owner_removed(relative: &str, body: &str) -> BTreeMap<String, String> {
        BTreeMap::from([(
            relative.to_owned(),
            Phase2FileFingerprint::from_bytes(body.as_bytes()).sha256_hex(),
        )])
    }

    /// A memory tree whose cohort shrank: the owner's phase 1 inputs, both model outputs,
    /// one aged-out rollout summary and a hand-written note.
    fn cohort_shrink_official(fixture: &Fixture) {
        fixture.write_official(MEMORY_FILE_NAME, "# MEMORY\n\nold index\n");
        fixture.write_official(MEMORY_SUMMARY_FILE_NAME, "old summary\n");
        fixture.write_official(RAW_MEMORIES_FILENAME, "# Raw Memories\n\nold cohort\n");
        fixture.write_official(AGED_OUT_SUMMARY, "aged out cohort\n");
        fixture.write_official("extensions/ad_hoc/notes/durable.md", "hand written note\n");
    }

    /// The official tree of a running memory workspace: both model outputs, the owner
    /// inputs, a hand-written note, an unknown top-level file, and the generated
    /// artifacts plus `.git` content that must never travel through a stage.
    fn standard_official(fixture: &Fixture) {
        fixture.write_official(MEMORY_FILE_NAME, "# MEMORY\n\nold index\n");
        fixture.write_official(MEMORY_SUMMARY_FILE_NAME, "old summary\n");
        fixture.write_official(RAW_MEMORIES_FILENAME, "# Raw Memories\n\nold cohort\n");
        fixture.write_official("rollout_summaries/session-a.md", "summary a\n");
        fixture.write_official("extensions/ad_hoc/notes/durable.md", "hand written note\n");
        fixture.write_official("unknown-top-level.txt", "keep me\n");
        fixture.write_official(
            ".git/config",
            "[core]\n\trepositoryformatversion = 0\n",
        );
        fixture.write_official(PHASE2_WORKSPACE_DIFF_FILE_NAME, "# Memory Workspace Diff\n");
        fixture.write_official(PHASE2_PROMPT_FILE_NAME, "prompt body\n");
        fixture.write_official(PHASE2_USER_PROMPT_FILE_NAME, "user prompt body\n");
    }

    /// The official tree of a workspace whose phase 2 pass never ran the model: the
    /// owner's phase 1 inputs and hand-written notes exist, and neither root model output
    /// exists yet. This is the shape the pre-existing seed-only OFF branch publishes from.
    fn seed_only_official(fixture: &Fixture) {
        fixture.write_official(RAW_MEMORIES_FILENAME, "# Raw Memories\n\nnew cohort\n");
        fixture.write_official("rollout_summaries/session-a.md", "summary a\n");
        fixture.write_official("extensions/ad_hoc/notes/durable.md", "hand written note\n");
        fixture.write_official("unknown-top-level.txt", "keep me\n");
        fixture.write_official(".git/config", "[core]\n\trepositoryformatversion = 0\n");
    }

    /// Creates a directory link: a symlink on Unix, a junction on Windows. A junction is
    /// a directory reparse point and needs no symlink privilege, which is exactly the
    /// link shape a memory tree can be attacked with on Windows.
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

    /// Creates a file link. Windows needs the symlink privilege for this, so a host
    /// without it reports `false` and the caller states that it cannot express the
    /// fixture.
    fn create_file_link(link: &Path, target: &Path) -> bool {
        let _ = std::fs::remove_file(link);
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(target, link).is_ok()
        }
        #[cfg(windows)]
        {
            std::os::windows::fs::symlink_file(target, link).is_ok()
        }
    }

    /// Opens one target without sharing deletion, which is how a Windows host can be
    /// made to refuse the model-owned deletion this test needs.
    #[cfg(windows)]
    fn lock_without_delete_sharing(path: &Path) -> std::fs::File {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_SHARE_READ: u32 = 0x0000_0001;
        std::fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ)
            .open(path)
            .expect("the fixture target opens without delete sharing")
    }

    #[test]
    fn phase2_path_classification_covers_the_published_tree() {
        assert_eq!(
            phase2_derived_input_paths(),
            &[RAW_MEMORIES_FILENAME, ROLLOUT_SUMMARIES_DIR_NAME],
            "the owner list names the raw file and the summaries directory"
        );

        for derived in [
            "raw_memories.md",
            "rollout_summaries",
            "rollout_summaries/session-a.md",
            "rollout_summaries/nested/session-b.md",
        ] {
            assert_eq!(
                phase2_path_class(derived),
                Phase2PathClass::OwnerDerivedInput,
                "{derived}"
            );
            assert!(is_phase2_derived_input(derived), "{derived}");
            assert!(!is_phase2_model_output(derived), "{derived}");
        }

        for model in [
            "MEMORY.md",
            "memory_summary.md",
            "skills/new-skill/SKILL.md",
            "skills/new-skill/deep/notes.md",
        ] {
            assert_eq!(
                phase2_path_class(model),
                Phase2PathClass::ModelOutput,
                "{model}"
            );
            assert!(is_phase2_model_output(model), "{model}");
        }

        for immutable in [
            // A root-level file that happens to be named like the skills directory is
            // not model-owned content; only paths below it are.
            "skills",
            "skills-archive/SKILL.md",
            "rollout_summaries_extra/session-a.md",
            "extensions/ad_hoc/notes/durable.md",
            "extensions/ad_hoc/instructions.md",
            "unknown-top-level.txt",
            ".gitignore",
        ] {
            assert_eq!(
                phase2_path_class(immutable),
                Phase2PathClass::ImmutableInput,
                "{immutable}"
            );
            assert!(!is_phase2_derived_input(immutable), "{immutable}");
            assert!(!is_phase2_model_output(immutable), "{immutable}");
        }

        for never in [
            ".git",
            ".git/config",
            "phase2_workspace_diff.md",
            "phase2_prompt.md",
            "phase2_user_prompt.md",
        ] {
            assert_eq!(
                phase2_path_class(never),
                Phase2PathClass::GeneratedArtifact,
                "{never}"
            );
            assert!(is_phase2_never_published(never), "{never}");
        }

        // A nested file that merely shares a generated name is ordinary content.
        assert_eq!(
            phase2_path_class("skills/phase2_prompt.md"),
            Phase2PathClass::ModelOutput
        );
    }

    #[test]
    fn snapshot_skips_git_and_generated_artifacts_and_creates_nothing() {
        let fixture = Fixture::new();
        standard_official(&fixture);
        let before = fingerprint_stage_tree(&fixture.official).expect("the official tree");

        let snapshot = fixture.snapshot();

        let mut names: Vec<&str> = snapshot.files().keys().map(String::as_str).collect();
        names.sort();
        assert_eq!(
            names,
            vec![
                "MEMORY.md",
                "extensions/ad_hoc/notes/durable.md",
                "memory_summary.md",
                "raw_memories.md",
                "rollout_summaries/session-a.md",
                "unknown-top-level.txt",
            ],
            "only regular memory content is recorded"
        );
        assert_eq!(snapshot.root(), fixture.official.as_path());
        assert_eq!(snapshot.file_count(), 6);
        assert_eq!(
            snapshot.fingerprint(MEMORY_FILE_NAME),
            Some(&Phase2FileFingerprint::from_bytes(b"# MEMORY\n\nold index\n")),
            "the snapshot hashes the exact bytes"
        );
        assert_eq!(
            snapshot.derived_input_paths(),
            vec![
                RAW_MEMORIES_FILENAME.to_owned(),
                "rollout_summaries/session-a.md".to_owned(),
            ]
        );
        assert_eq!(
            fingerprint_stage_tree(&fixture.official).expect("the official tree"),
            before,
            "a snapshot creates, rewrites and deletes nothing"
        );
        assert!(!fixture.stage.exists(), "a snapshot creates no stage root");
    }

    #[test]
    fn snapshot_rejects_a_link_entry() {
        let fixture = Fixture::new();
        fixture.write_official(MEMORY_FILE_NAME, "index\n");
        let outside = fixture.root.path().join("outside");
        std::fs::create_dir_all(&outside).expect("the outside directory");
        write_file(&outside, "secret.md", "outside content\n");
        if !create_directory_link(&fixture.official.join("linked"), &outside) {
            // This host refuses to create any link, so the entry cannot be expressed.
            return;
        }

        let error = snapshot_official_memory_root(&fixture.official)
            .expect_err("a linked entry is not memory content");

        assert!(
            error.to_string().contains("entry_symlink"),
            "the refusal names the link entry: {error}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn snapshot_rejects_a_non_regular_entry() {
        let fixture = Fixture::new();
        fixture.write_official(MEMORY_FILE_NAME, "index\n");
        let socket = fixture.official.join("memory-socket");
        let _listener =
            std::os::unix::net::UnixListener::bind(&socket).expect("a unix socket entry");

        let error = snapshot_official_memory_root(&fixture.official)
            .expect_err("a socket is not a regular file");

        assert!(error.to_string().contains("entry_not_regular"), "{error}");
    }

    #[test]
    fn stage_seeding_copies_snapshot_files_without_git_or_artifacts() {
        let fixture = Fixture::new();
        standard_official(&fixture);
        let snapshot = fixture.snapshot();

        fixture.seed_stage(&snapshot);

        assert_eq!(
            fingerprint_stage_tree(&fixture.stage).expect("the seeded stage"),
            snapshot.fingerprints_hex(),
            "the stage starts as an exact copy of the snapshot"
        );
        assert!(!fixture.stage.join(GIT_DIR_NAME).exists());
        assert!(!fixture.stage.join(PHASE2_WORKSPACE_DIFF_FILE_NAME).exists());
        assert!(!fixture.stage.join(PHASE2_PROMPT_FILE_NAME).exists());
        assert_eq!(
            std::fs::read(fixture.stage.join(MEMORY_FILE_NAME)).expect("the stage file"),
            std::fs::read(fixture.official.join(MEMORY_FILE_NAME)).expect("the official file")
        );
    }

    #[test]
    fn stage_seeding_refuses_a_linked_source() {
        let fixture = Fixture::new();
        fixture.write_official(MEMORY_FILE_NAME, "index\n");
        fixture.write_official(MEMORY_SUMMARY_FILE_NAME, "summary\n");
        let snapshot = fixture.snapshot();
        let outside = fixture.root.path().join("outside-note.md");
        std::fs::write(&outside, "outside content\n").expect("the outside file");
        if !create_file_link(&fixture.official.join(MEMORY_SUMMARY_FILE_NAME), &outside) {
            // This host cannot create a file link, so the source shape is unreachable.
            return;
        }

        let error = copy_snapshot_files_to_stage(&snapshot, &fixture.stage)
            .expect_err("a linked source is refused");

        assert!(
            error.to_string().contains("linked memory snapshot source"),
            "{error}"
        );
    }

    #[test]
    fn stage_fingerprints_match_the_bytes_that_are_published() {
        let fixture = Fixture::new();
        write_file(&fixture.stage, RAW_MEMORIES_FILENAME, "# Raw\n");
        write_file(&fixture.stage, "rollout_summaries/session-a.md", "summary\n");
        write_file(
            &fixture.stage,
            "rollout_summaries/nested/session-b.md",
            "nested\n",
        );
        let named = vec![
            RAW_MEMORIES_FILENAME.to_owned(),
            "rollout_summaries/session-a.md".to_owned(),
            "rollout_summaries/nested/session-b.md".to_owned(),
        ];

        let tree = fingerprint_stage_tree(&fixture.stage).expect("the stage tree");
        let paths = fingerprint_stage_paths(&fixture.stage, &named).expect("the named stage files");

        assert_eq!(tree, paths, "both readers describe the same bytes");
        assert_eq!(
            tree[RAW_MEMORIES_FILENAME],
            Phase2FileFingerprint::from_bytes(b"# Raw\n").sha256_hex()
        );
        assert!(
            fingerprint_stage_paths(&fixture.stage, &[ROLLOUT_SUMMARIES_DIR_NAME.to_owned()])
                .is_err(),
            "a directory is not a stage file"
        );
        assert!(
            fingerprint_stage_paths(&fixture.stage, &["../escape.md".to_owned()]).is_err(),
            "a relative path cannot escape the stage"
        );
        assert!(fingerprint_stage_paths(&fixture.stage, &["missing.md".to_owned()]).is_err());
    }

    #[tokio::test]
    async fn publish_of_an_identical_stage_writes_nothing() {
        let fixture = Fixture::new();
        standard_official(&fixture);
        let snapshot = fixture.snapshot();
        let derived = snapshot.derived_input_fingerprints();
        fixture.seed_stage(&snapshot);
        let before = snapshot.fingerprints_hex();

        let outcome = fixture.publish(&snapshot, &derived, &BTreeMap::new()).await;

        assert!(outcome.is_published(), "{outcome:?}");
        assert_eq!(outcome.counts(), (0, 0, snapshot.file_count()));
        assert_eq!(
            fingerprint_stage_tree(&fixture.official).expect("the official tree"),
            before,
            "an unchanged stage leaves every official byte in place"
        );
    }

    #[tokio::test]
    async fn publish_copies_model_outputs_skills_and_derived_inputs_and_preserves_inputs() {
        let fixture = Fixture::new();
        standard_official(&fixture);
        let snapshot = fixture.snapshot();
        let derived = snapshot.derived_input_fingerprints();
        fixture.seed_stage(&snapshot);
        fixture.write_stage(MEMORY_FILE_NAME, "# MEMORY\n\nnew index\n");
        fixture.write_stage(MEMORY_SUMMARY_FILE_NAME, "new summary\n");
        fixture.write_stage("skills/new-skill/SKILL.md", "skill body\n");

        let outcome = fixture.publish(&snapshot, &derived, &BTreeMap::new()).await;

        assert!(outcome.is_published(), "{outcome:?}");
        assert_eq!(outcome.counts(), (3, 0, 4));
        let Phase2PublishOutcome::Published {
            written, skipped, ..
        } = &outcome
        else {
            unreachable!("the outcome was asserted published");
        };
        assert_eq!(
            written,
            &vec![
                MEMORY_FILE_NAME.to_owned(),
                MEMORY_SUMMARY_FILE_NAME.to_owned(),
                "skills/new-skill/SKILL.md".to_owned(),
            ],
            "the index precedes the summary and skills come last"
        );
        assert!(!written.contains(&RAW_MEMORIES_FILENAME.to_owned()));
        assert!(skipped.contains(&RAW_MEMORIES_FILENAME.to_owned()));
        assert!(skipped.contains(&"rollout_summaries/session-a.md".to_owned()));

        // Every published file holds exactly the stage bytes.
        assert_eq!(
            fixture.read_official(MEMORY_FILE_NAME),
            "# MEMORY\n\nnew index\n"
        );
        assert_eq!(
            fixture.read_official(MEMORY_SUMMARY_FILE_NAME),
            "new summary\n"
        );
        assert_eq!(
            fixture.read_official("skills/new-skill/SKILL.md"),
            "skill body\n"
        );
        // Hand-written and unknown inputs are preserved byte for byte.
        assert_eq!(
            fixture.read_official("extensions/ad_hoc/notes/durable.md"),
            "hand written note\n"
        );
        assert_eq!(fixture.read_official("unknown-top-level.txt"), "keep me\n");
        assert_eq!(
            fixture.read_official(RAW_MEMORIES_FILENAME),
            "# Raw Memories\n\nold cohort\n"
        );
        // Neither generated artifacts nor `.git` content were published.
        assert_eq!(
            fixture.read_official(".git/config"),
            "[core]\n\trepositoryformatversion = 0\n"
        );
        assert_eq!(
            fixture.read_official(PHASE2_WORKSPACE_DIFF_FILE_NAME),
            "# Memory Workspace Diff\n"
        );
    }

    #[tokio::test]
    async fn publish_deletes_a_removed_skill() {
        let fixture = Fixture::new();
        standard_official(&fixture);
        fixture.write_official("skills/old-skill/SKILL.md", "old skill\n");
        let snapshot = fixture.snapshot();
        let derived = snapshot.derived_input_fingerprints();
        fixture.seed_stage(&snapshot);
        std::fs::remove_file(fixture.stage.join("skills/old-skill/SKILL.md"))
            .expect("the stage drops the skill");

        let outcome = fixture.publish(&snapshot, &derived, &BTreeMap::new()).await;

        assert!(outcome.is_published(), "{outcome:?}");
        let Phase2PublishOutcome::Published { deleted, .. } = &outcome else {
            unreachable!("the outcome was asserted published");
        };
        assert_eq!(deleted, &vec!["skills/old-skill/SKILL.md".to_owned()]);
        assert!(
            !fixture.official.join("skills/old-skill/SKILL.md").exists(),
            "a model-owned skill may be removed"
        );
    }

    #[tokio::test]
    async fn publish_allows_owner_seeded_instructions_only_through_allowed_owner_additions() {
        let fixture = Fixture::new();
        standard_official(&fixture);
        let snapshot = fixture.snapshot();
        let derived = snapshot.derived_input_fingerprints();
        fixture.seed_stage(&snapshot);
        fixture.write_stage(MEMORY_FILE_NAME, "# MEMORY\n\nnew index\n");
        fixture.write_stage(MEMORY_SUMMARY_FILE_NAME, "new summary\n");
        let seeded = "# Ad-hoc notes\n\n## Instructions\n\n- seeded by the owner\n";
        fixture.write_stage("extensions/ad_hoc/instructions.md", seeded);

        // Without an owner declaration the stage addition is a model change.
        let refused = fixture.publish(&snapshot, &derived, &BTreeMap::new()).await;
        assert_eq!(refused.code(), "immutable_input_changed", "{refused:?}");
        assert_eq!(refused.counts(), (0, 0, 0));
        assert!(!fixture
            .official
            .join("extensions/ad_hoc/instructions.md")
            .exists());
        assert_eq!(
            fixture.read_official(MEMORY_FILE_NAME),
            "# MEMORY\n\nold index\n"
        );

        // A declaration with different bytes is not a permission either.
        let wrong = BTreeMap::from([(
            "extensions/ad_hoc/instructions.md".to_owned(),
            Phase2FileFingerprint::from_bytes(b"some other seed").sha256_hex(),
        )]);
        let refused = fixture.publish(&snapshot, &derived, &wrong).await;
        assert_eq!(refused.code(), "immutable_input_changed", "{refused:?}");
        assert!(!fixture
            .official
            .join("extensions/ad_hoc/instructions.md")
            .exists());

        // The owner's own bytes are.
        let allowed = BTreeMap::from([(
            "extensions/ad_hoc/instructions.md".to_owned(),
            Phase2FileFingerprint::from_bytes(seeded.as_bytes()).sha256_hex(),
        )]);
        let outcome = fixture.publish(&snapshot, &derived, &allowed).await;
        assert!(outcome.is_published(), "{outcome:?}");
        assert_eq!(
            fixture.read_official("extensions/ad_hoc/instructions.md"),
            seeded,
            "an owner-seeded immutable input is published as declared"
        );
        assert_eq!(
            fixture.read_official(MEMORY_FILE_NAME),
            "# MEMORY\n\nnew index\n"
        );
    }

    #[tokio::test]
    async fn publish_refuses_a_model_edit_of_a_hand_written_note() {
        let fixture = Fixture::new();
        standard_official(&fixture);
        let snapshot = fixture.snapshot();
        let derived = snapshot.derived_input_fingerprints();
        fixture.seed_stage(&snapshot);
        fixture.write_stage(MEMORY_FILE_NAME, "# MEMORY\n\nnew index\n");
        fixture.write_stage(
            "extensions/ad_hoc/notes/durable.md",
            "model rewrote the note\n",
        );

        let outcome = fixture.publish(&snapshot, &derived, &BTreeMap::new()).await;

        assert_eq!(outcome.code(), "immutable_input_changed", "{outcome:?}");
        assert_eq!(outcome.counts(), (0, 0, 0));
        assert_eq!(
            fixture.read_official("extensions/ad_hoc/notes/durable.md"),
            "hand written note\n"
        );
        assert_eq!(
            fixture.read_official(MEMORY_FILE_NAME),
            "# MEMORY\n\nold index\n",
            "a refused publish writes nothing at all"
        );
    }

    #[tokio::test]
    async fn publish_refuses_a_model_deletion_of_a_hand_written_note() {
        let fixture = Fixture::new();
        standard_official(&fixture);
        let snapshot = fixture.snapshot();
        let derived = snapshot.derived_input_fingerprints();
        fixture.seed_stage(&snapshot);
        fixture.write_stage(MEMORY_FILE_NAME, "# MEMORY\n\nnew index\n");
        std::fs::remove_file(fixture.stage.join("extensions/ad_hoc/notes/durable.md"))
            .expect("the stage drops the note");

        let outcome = fixture.publish(&snapshot, &derived, &BTreeMap::new()).await;

        assert_eq!(outcome.code(), "immutable_input_changed", "{outcome:?}");
        assert_eq!(
            fixture.read_official("extensions/ad_hoc/notes/durable.md"),
            "hand written note\n",
            "a hand-written note survives a model deletion"
        );
    }

    #[tokio::test]
    async fn publish_refuses_a_model_created_note() {
        let fixture = Fixture::new();
        standard_official(&fixture);
        let snapshot = fixture.snapshot();
        let derived = snapshot.derived_input_fingerprints();
        fixture.seed_stage(&snapshot);
        fixture.write_stage(MEMORY_FILE_NAME, "# MEMORY\n\nnew index\n");
        fixture.write_stage("extensions/ad_hoc/notes/model-note.md", "invented note\n");

        let outcome = fixture.publish(&snapshot, &derived, &BTreeMap::new()).await;

        assert_eq!(outcome.code(), "immutable_input_changed", "{outcome:?}");
        assert!(!fixture
            .official
            .join("extensions/ad_hoc/notes/model-note.md")
            .exists());
    }

    #[tokio::test]
    async fn publish_refuses_a_derived_input_change() {
        let fixture = Fixture::new();
        standard_official(&fixture);
        let snapshot = fixture.snapshot();
        let derived = snapshot.derived_input_fingerprints();
        fixture.seed_stage(&snapshot);
        fixture.write_stage(MEMORY_FILE_NAME, "# MEMORY\n\nnew index\n");
        fixture.write_stage(RAW_MEMORIES_FILENAME, "# Raw Memories\n\nmodel bytes\n");

        let outcome = fixture.publish(&snapshot, &derived, &BTreeMap::new()).await;

        assert_eq!(outcome.code(), "derived_input_changed", "{outcome:?}");
        assert_eq!(
            fixture.read_official(RAW_MEMORIES_FILENAME),
            "# Raw Memories\n\nold cohort\n",
            "the owner's cohort bytes are never replaced by model bytes"
        );
    }

    #[tokio::test]
    async fn publish_refuses_an_extra_rollout_summary() {
        let fixture = Fixture::new();
        standard_official(&fixture);
        let snapshot = fixture.snapshot();
        let derived = snapshot.derived_input_fingerprints();
        fixture.seed_stage(&snapshot);
        fixture.write_stage(MEMORY_FILE_NAME, "# MEMORY\n\nnew index\n");
        fixture.write_stage("rollout_summaries/invented.md", "invented summary\n");

        let outcome = fixture.publish(&snapshot, &derived, &BTreeMap::new()).await;

        assert_eq!(outcome.code(), "derived_input_changed", "{outcome:?}");
        assert!(!fixture
            .official
            .join("rollout_summaries/invented.md")
            .exists());
    }

    #[tokio::test]
    async fn publish_refuses_a_missing_required_output() {
        for missing in [MEMORY_FILE_NAME, MEMORY_SUMMARY_FILE_NAME] {
            let fixture = Fixture::new();
            standard_official(&fixture);
            let snapshot = fixture.snapshot();
            let derived = snapshot.derived_input_fingerprints();
            fixture.seed_stage(&snapshot);
            fixture.write_stage(MEMORY_FILE_NAME, "# MEMORY\n\nnew index\n");
            fixture.write_stage(MEMORY_SUMMARY_FILE_NAME, "new summary\n");
            std::fs::remove_file(fixture.stage.join(missing))
                .expect("the stage drops a required output");

            let outcome = fixture.publish(&snapshot, &derived, &BTreeMap::new()).await;

            assert_eq!(outcome.code(), "required_output_missing", "{missing}");
            assert!(outcome.detail().unwrap_or_default().contains(missing));
            let expected = if missing == MEMORY_FILE_NAME {
                "# MEMORY\n\nold index\n"
            } else {
                "old summary\n"
            };
            assert_eq!(fixture.read_official(missing), expected, "{missing}");
        }
    }

    #[tokio::test]
    async fn publish_accepts_a_first_run_that_creates_both_outputs() {
        let fixture = Fixture::new();
        fixture.write_official(RAW_MEMORIES_FILENAME, "# Raw Memories\n");
        fixture.write_official("rollout_summaries/session-a.md", "summary a\n");
        let snapshot = fixture.snapshot();
        let derived = snapshot.derived_input_fingerprints();
        fixture.seed_stage(&snapshot);
        fixture.write_stage(MEMORY_FILE_NAME, "# MEMORY\n\nfirst index\n");
        fixture.write_stage(MEMORY_SUMMARY_FILE_NAME, "first summary\n");

        let outcome = fixture.publish(&snapshot, &derived, &BTreeMap::new()).await;

        assert!(outcome.is_published(), "{outcome:?}");
        assert_eq!(
            fixture.read_official(MEMORY_FILE_NAME),
            "# MEMORY\n\nfirst index\n"
        );
        assert_eq!(
            fixture.read_official(MEMORY_SUMMARY_FILE_NAME),
            "first summary\n"
        );
    }

    #[tokio::test]
    async fn publish_refuses_a_stage_inside_the_official_root() {
        let fixture = Fixture::new();
        standard_official(&fixture);
        let snapshot = fixture.snapshot();
        let derived = snapshot.derived_input_fingerprints();
        let inner_stage = fixture.official.join("stage");
        std::fs::create_dir_all(&inner_stage).expect("the inner stage root");

        let outcome = publish_phase2_stage(Phase2PublishRequest {
            official_root: &fixture.official,
            stage_root: &inner_stage,
            official_snapshot: &snapshot,
            derived_snapshot: &derived,
            scopes: &fixture.scopes,
            paths: fixture.paths.as_ref(),
            allowed_owner_additions: &BTreeMap::new(),
            owner_removed_derived_inputs: &BTreeMap::new(),
            allow_empty_scope_witness: false,
            require_model_outputs: true,
        })
        .await;

        assert_eq!(outcome.code(), "unsafe_target", "{outcome:?}");
        assert_eq!(outcome.counts(), (0, 0, 0));
        assert!(!inner_stage.join(MEMORY_FILE_NAME).exists());
    }

    #[tokio::test]
    async fn publish_refuses_a_target_that_is_not_a_regular_file() {
        let fixture = Fixture::new();
        standard_official(&fixture);
        std::fs::create_dir_all(fixture.official.join("skills/x.md"))
            .expect("an official directory where the stage has a file");
        let snapshot = fixture.snapshot();
        let derived = snapshot.derived_input_fingerprints();
        fixture.seed_stage(&snapshot);
        fixture.write_stage(MEMORY_FILE_NAME, "# MEMORY\n\nnew index\n");
        fixture.write_stage(MEMORY_SUMMARY_FILE_NAME, "new summary\n");
        fixture.write_stage("skills/x.md", "body\n");

        let outcome = fixture.publish(&snapshot, &derived, &BTreeMap::new()).await;

        assert_eq!(outcome.code(), "unsafe_target", "{outcome:?}");
        assert_eq!(
            fixture.read_official(MEMORY_FILE_NAME),
            "# MEMORY\n\nold index\n",
            "preflight refuses before the first write"
        );
        assert!(fixture.official.join("skills/x.md").is_dir());
    }

    #[tokio::test]
    async fn publish_refuses_when_the_official_tree_changed_after_the_snapshot() {
        let fixture = Fixture::new();
        standard_official(&fixture);
        let snapshot = fixture.snapshot();
        let derived = snapshot.derived_input_fingerprints();
        fixture.seed_stage(&snapshot);
        fixture.write_stage(MEMORY_FILE_NAME, "# MEMORY\n\nmodel index\n");
        fixture.write_stage(MEMORY_SUMMARY_FILE_NAME, "model summary\n");
        fixture.write_stage("skills/new-skill/SKILL.md", "skill body\n");
        fixture.write_official(MEMORY_FILE_NAME, "# MEMORY\n\nhand edit during the run\n");

        let outcome = fixture.publish(&snapshot, &derived, &BTreeMap::new()).await;

        assert_eq!(outcome.code(), "official_changed", "{outcome:?}");
        assert_eq!(outcome.counts(), (0, 0, 0));
        assert_eq!(
            fixture.read_official(MEMORY_FILE_NAME),
            "# MEMORY\n\nhand edit during the run\n",
            "the concurrent bytes are preserved"
        );
        assert!(!fixture.official.join("skills/new-skill/SKILL.md").exists());
    }

    /// Step 9's comparison, which is the whole content of the `post_publish_mismatch` branch.
    ///
    /// The publish has no injection point between its last replace and its final walk, so the
    /// concurrent write is simulated right after a real publish: that interval is exactly the
    /// one the branch can still see. The expected map is rebuilt with the same private helper
    /// the publish used, so both sides are the publish's own decision and not a hand-written
    /// tree. A write that lands there is detected; a write that the per-file replace
    /// overwrote is not, which is why the module's residual note promises no CAS.
    #[tokio::test]
    async fn post_publish_comparison_detects_a_write_that_lands_after_the_replace() {
        let fixture = Fixture::new();
        standard_official(&fixture);
        let snapshot = fixture.snapshot();
        let derived = snapshot.derived_input_fingerprints();
        fixture.seed_stage(&snapshot);
        fixture.write_stage(MEMORY_FILE_NAME, "# MEMORY\n\nmodel index\n");
        fixture.write_stage(MEMORY_SUMMARY_FILE_NAME, "model summary\n");

        let outcome = fixture.publish(&snapshot, &derived, &BTreeMap::new()).await;
        assert!(outcome.is_published(), "{outcome:?}");
        assert_eq!(outcome.counts(), (2, 0, 4));

        // The map step 9 compares the published tree against.
        let stage_files = walk_memory_tree(&fixture.stage).expect("the stage tree is readable");
        let plan = build_publish_plan(
            &snapshot,
            &stage_files,
            &derived,
            &BTreeMap::new(),
            &BTreeMap::new(),
            true,
        )
        .unwrap_or_else(|_| panic!("the publish plan of an untouched publish is built"));
        assert_eq!(
            walk_memory_tree(&fixture.official).expect("the official tree is readable"),
            plan.expected_final,
            "an in-band publish ends on exactly the expected map, which is `Published`"
        );

        // A writer lands after the last replace and before the final walk.
        fixture.write_official(MEMORY_FILE_NAME, "# MEMORY\n\nconcurrent index\n");
        assert_ne!(
            walk_memory_tree(&fixture.official).expect("the official tree is readable"),
            plan.expected_final,
            "the comparison that reports `post_publish_mismatch` detects this write"
        );
        assert_eq!(
            fixture.read_official(MEMORY_FILE_NAME),
            "# MEMORY\n\nconcurrent index\n",
            "the publish applied no rollback and the concurrent bytes are what remains"
        );
        assert_eq!(
            fixture.read_official(MEMORY_SUMMARY_FILE_NAME),
            "model summary\n",
            "the already published files stay published"
        );
    }

    #[cfg(feature = "workspace-intelligence-host")]
    #[tokio::test]
    async fn publish_refuses_a_stale_scope_witness_without_writing() {
        use crate::service::workspace_intelligence::host_fixture;
        use crate::service::workspace_intelligence::scoped_read_io::observe_legacy_scope;

        let root = tempfile::tempdir().expect("a temporary root");
        let paths = host_fixture::test_path_manager(root.path());
        host_fixture::seed_local_workspace(
            paths.as_ref(),
            WORKSPACE_ID,
            &root.path().join("workspace"),
        )
        .await
        .expect("the fixture seeds one local workspace");
        host_fixture::disable_workspace(paths.as_ref(), WORKSPACE_ID, None)
            .await
            .expect("the fixture disables the scope");
        let mut fixture = Fixture::with_paths(root, Arc::clone(&paths));
        fixture.scopes = vec![Phase2ScopeWitness::new(
            WORKSPACE_ID,
            observe_legacy_scope(paths.as_ref(), WORKSPACE_ID).await,
        )];
        standard_official(&fixture);
        let snapshot = fixture.snapshot();
        let derived = snapshot.derived_input_fingerprints();
        fixture.seed_stage(&snapshot);
        fixture.write_stage(MEMORY_FILE_NAME, "# MEMORY\n\nmodel index\n");
        fixture.write_stage(MEMORY_SUMMARY_FILE_NAME, "model summary\n");

        // The scope switches on while the phase 2 model ran.
        host_fixture::enable_workspace(paths.as_ref(), WORKSPACE_ID)
            .await
            .expect("the fixture enables the scope");

        let outcome = fixture.publish(&snapshot, &derived, &BTreeMap::new()).await;

        assert_eq!(outcome.code(), "legacy_scope_stale", "{outcome:?}");
        assert_eq!(outcome.counts(), (0, 0, 0));
        assert_eq!(
            fixture.read_official(MEMORY_FILE_NAME),
            "# MEMORY\n\nold index\n",
            "a stale scope witness leaves the official tree untouched"
        );
        assert_eq!(
            fixture.read_official(MEMORY_SUMMARY_FILE_NAME),
            "old summary\n"
        );
    }

    /// A publish over a cohort of two scopes takes the owner anchor bootstrap fence once and
    /// completes.
    ///
    /// This is the regression the one-bootstrap API exists for: taking the fence per scope
    /// would make the second acquisition wait on the same OS lock this publish already holds,
    /// so a two-scope publish would never return. Both scope guards must be held together,
    /// each with its own control lock, under that single fence.
    #[cfg(feature = "workspace-intelligence-host")]
    #[tokio::test]
    async fn publish_fences_two_scopes_under_one_bootstrap_and_completes() {
        use crate::service::workspace_intelligence::host_fixture;
        use crate::service::workspace_intelligence::scoped_read_io::observe_legacy_scope;

        const SECOND_WORKSPACE_ID: &str = "workspace-phase2-publish-b";

        let root = tempfile::tempdir().expect("a temporary root");
        let paths = host_fixture::test_path_manager(root.path());
        let mut witnesses = Vec::new();
        for workspace_id in [WORKSPACE_ID, SECOND_WORKSPACE_ID] {
            host_fixture::seed_local_workspace(
                paths.as_ref(),
                workspace_id,
                &root.path().join(workspace_id),
            )
            .await
            .expect("the fixture seeds one local workspace");
            host_fixture::disable_workspace(paths.as_ref(), workspace_id, None)
                .await
                .expect("the fixture disables the scope");
            witnesses.push(Phase2ScopeWitness::new(
                workspace_id,
                observe_legacy_scope(paths.as_ref(), workspace_id).await,
            ));
        }

        // Both scope guards are taken under one fence, and the call returns.
        let fenced = tokio::time::timeout(
            std::time::Duration::from_secs(30),
            acquire_scope_guards(paths.as_ref(), &witnesses, false),
        )
        .await;
        let fence = match fenced {
            Ok(Ok(fence)) => fence,
            Ok(Err(stop)) => panic!("two OFF witnesses are fenceable: {:?}", stop.into_outcome()),
            // A publish that waits on the fence it already holds lands here.
            Err(_) => panic!("two scopes must not wait on their own bootstrap fence"),
        };
        assert_eq!(fence.scopes.len(), 2, "one guard per distinct scope");
        for locked in &fence.scopes {
            assert!(
                locked.holds_bootstrap_fence(),
                "every scope guard keeps the owner fence"
            );
            assert!(
                locked.holds_control_guard(),
                "every scope guard holds its own record lock"
            );
        }
        drop(fence);

        // The same two-scope publish also completes end to end.
        let mut fixture = Fixture::with_paths(root, Arc::clone(&paths));
        fixture.scopes = witnesses;
        standard_official(&fixture);
        let snapshot = fixture.snapshot();
        let derived = snapshot.derived_input_fingerprints();
        fixture.seed_stage(&snapshot);
        fixture.write_stage(MEMORY_FILE_NAME, "# MEMORY\n\nmodel index\n");
        fixture.write_stage(MEMORY_SUMMARY_FILE_NAME, "model summary\n");

        let outcome = tokio::time::timeout(
            std::time::Duration::from_secs(60),
            fixture.publish(&snapshot, &derived, &BTreeMap::new()),
        )
        .await
        .expect("a two-scope publish must not deadlock on its own fence");

        assert!(outcome.is_published(), "{outcome:?}");
        assert_eq!(
            fixture.read_official(MEMORY_FILE_NAME),
            "# MEMORY\n\nmodel index\n"
        );
        assert_eq!(
            fixture.read_official(MEMORY_SUMMARY_FILE_NAME),
            "model summary\n"
        );
    }

    /// The declared no-cohort publish has no scope to lock, so the owner anchor bootstrap
    /// fence is the only guard it can hold — and it must hold it for the whole publish
    /// instead of skipping it with the empty witness loop.
    #[cfg(feature = "workspace-intelligence-host")]
    #[tokio::test]
    async fn an_empty_allow_empty_witness_set_still_holds_the_bootstrap_fence() {
        use crate::service::workspace_intelligence::scoped_read_io::acquire_legacy_anchor_bootstrap;

        let fixture = Fixture::new();
        let fence = match acquire_scope_guards(fixture.paths.as_ref(), &[], true).await {
            Ok(fence) => fence,
            Err(stop) => panic!(
                "the caller-declared no-cohort case is accepted: {:?}",
                stop.into_outcome()
            ),
        };
        assert!(
            fence.scopes.is_empty(),
            "no witness means no scope lock is taken"
        );

        // The fence is really held: the next owner fence cannot be taken until this one is
        // dropped, which is what a first enable of any covered scope would need.
        let mut blocked = Box::pin(acquire_legacy_anchor_bootstrap(fixture.paths.as_ref()));
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(300), &mut blocked)
                .await
                .is_err(),
            "the no-cohort publish still holds the owner anchor bootstrap fence"
        );

        drop(fence);
        blocked
            .await
            .expect("the fence is released when the publish fence drops");
    }

    /// The no-cohort OFF path: zero candidate rows means no scope witness at all, and the
    /// owner's seeded ad hoc instructions are the only change the publish carries.
    #[tokio::test]
    async fn publish_allows_an_owner_seeded_instruction_without_a_scope_witness() {
        let mut fixture = Fixture::new();
        fixture.scopes.clear();
        standard_official(&fixture);
        let snapshot = fixture.snapshot();
        let derived = snapshot.derived_input_fingerprints();
        fixture.seed_stage(&snapshot);
        let seeded = "# Ad-hoc notes\n\n## Instructions\n\n- seeded by the owner\n";
        fixture.write_stage("extensions/ad_hoc/instructions.md", seeded);
        let allowed = owner_seeded_instruction(seeded);

        let outcome = fixture
            .publish_without_scope_witness(&snapshot, &derived, &allowed)
            .await;

        assert!(outcome.is_published(), "{outcome:?}");
        let Phase2PublishOutcome::Published {
            written,
            deleted,
            skipped,
        } = &outcome
        else {
            unreachable!("the outcome was asserted published");
        };
        assert_eq!(
            written,
            &vec!["extensions/ad_hoc/instructions.md".to_owned()],
            "the owner's seed is the only change this publish carries"
        );
        assert!(deleted.is_empty());
        assert!(skipped.contains(&MEMORY_FILE_NAME.to_owned()));
        assert!(skipped.contains(&RAW_MEMORIES_FILENAME.to_owned()));
        assert_eq!(
            fixture.read_official("extensions/ad_hoc/instructions.md"),
            seeded
        );
        assert_eq!(
            fixture.read_official(MEMORY_FILE_NAME),
            "# MEMORY\n\nold index\n"
        );
    }

    /// The same tree without the caller's declaration is still the missing-witness
    /// refusal, so an empty scope set never becomes silently allowed.
    #[tokio::test]
    async fn publish_refuses_a_seeded_instruction_without_the_empty_witness_exemption() {
        let mut fixture = Fixture::new();
        fixture.scopes.clear();
        standard_official(&fixture);
        let snapshot = fixture.snapshot();
        let derived = snapshot.derived_input_fingerprints();
        fixture.seed_stage(&snapshot);
        let seeded = "# Ad-hoc notes\n\n## Instructions\n\n- seeded by the owner\n";
        fixture.write_stage("extensions/ad_hoc/instructions.md", seeded);
        let allowed = owner_seeded_instruction(seeded);

        let outcome = fixture.publish(&snapshot, &derived, &allowed).await;

        assert_eq!(outcome.code(), "legacy_scope_stale", "{outcome:?}");
        assert_eq!(outcome.detail(), Some("no_scope_witness"));
        assert_eq!(outcome.counts(), (0, 0, 0));
        assert!(!fixture
            .official
            .join("extensions/ad_hoc/instructions.md")
            .exists());
        assert_eq!(
            fixture.read_official(MEMORY_FILE_NAME),
            "# MEMORY\n\nold index\n"
        );
    }

    /// The exact seed-only OFF branch: no cohort, so no witness, and no model run, so the
    /// tree may legitimately have neither root output. Only the owner's seed is published,
    /// and the publish must not invent empty memory files.
    #[tokio::test]
    async fn publish_allows_a_seed_only_tree_without_model_outputs() {
        let mut fixture = Fixture::new();
        fixture.scopes.clear();
        seed_only_official(&fixture);
        let snapshot = fixture.snapshot();
        let derived = snapshot.derived_input_fingerprints();
        fixture.seed_stage(&snapshot);
        let seeded = "# Ad-hoc notes\n\n## Instructions\n\n- seeded by the owner\n";
        fixture.write_stage("extensions/ad_hoc/instructions.md", seeded);
        let allowed = owner_seeded_instruction(seeded);

        let outcome = fixture
            .publish_seed_only(&snapshot, &derived, &allowed, false)
            .await;

        assert!(outcome.is_published(), "{outcome:?}");
        let Phase2PublishOutcome::Published {
            written,
            deleted,
            skipped,
        } = &outcome
        else {
            unreachable!("the outcome was asserted published");
        };
        assert_eq!(
            written,
            &vec!["extensions/ad_hoc/instructions.md".to_owned()],
            "the owner's seed is the only change this publish carries"
        );
        assert!(deleted.is_empty());
        assert!(skipped.contains(&RAW_MEMORIES_FILENAME.to_owned()));
        assert_eq!(
            fixture.read_official("extensions/ad_hoc/instructions.md"),
            seeded
        );
        assert!(
            !fixture.official.join(MEMORY_FILE_NAME).exists(),
            "a seed-only publish never creates an empty index"
        );
        assert!(
            !fixture.official.join(MEMORY_SUMMARY_FILE_NAME).exists(),
            "a seed-only publish never creates an empty summary"
        );
    }

    /// The same tree with the model-output requirement left on is refused, so a caller
    /// cannot publish a tree that a model run was supposed to fill.
    #[tokio::test]
    async fn publish_refuses_a_seed_only_tree_when_model_outputs_are_required() {
        let mut fixture = Fixture::new();
        fixture.scopes.clear();
        seed_only_official(&fixture);
        let snapshot = fixture.snapshot();
        let derived = snapshot.derived_input_fingerprints();
        fixture.seed_stage(&snapshot);
        let seeded = "# Ad-hoc notes\n\n## Instructions\n\n- seeded by the owner\n";
        fixture.write_stage("extensions/ad_hoc/instructions.md", seeded);
        let allowed = owner_seeded_instruction(seeded);

        let outcome = fixture
            .publish_seed_only(&snapshot, &derived, &allowed, true)
            .await;

        assert_eq!(outcome.code(), "required_output_missing", "{outcome:?}");
        assert!(
            outcome
                .detail()
                .unwrap_or_default()
                .contains(MEMORY_FILE_NAME),
            "the refusal names the missing output: {outcome:?}"
        );
        assert_eq!(outcome.counts(), (0, 0, 0));
        assert!(!fixture
            .official
            .join("extensions/ad_hoc/instructions.md")
            .exists());
    }

    /// A real model run keeps the requirement: a witness-bound publish of a tree without
    /// both root outputs is refused, so the flag cannot be reached by a model-run path.
    #[tokio::test]
    async fn publish_still_requires_model_outputs_for_a_model_run() {
        let fixture = Fixture::new();
        seed_only_official(&fixture);
        let snapshot = fixture.snapshot();
        let derived = snapshot.derived_input_fingerprints();
        fixture.seed_stage(&snapshot);

        let outcome = fixture.publish(&snapshot, &derived, &BTreeMap::new()).await;

        assert_eq!(outcome.code(), "required_output_missing", "{outcome:?}");
        assert_eq!(outcome.counts(), (0, 0, 0));
        assert!(!fixture.official.join(MEMORY_FILE_NAME).exists());
    }

    /// The deletion guard is not the existence requirement: a seed-only publish may have
    /// no root output, but it must still never drop one the official tree already holds.
    #[tokio::test]
    async fn publish_refuses_a_seed_only_tree_that_drops_an_existing_output() {
        let mut fixture = Fixture::new();
        fixture.scopes.clear();
        seed_only_official(&fixture);
        fixture.write_official(MEMORY_FILE_NAME, "# MEMORY\n\nold index\n");
        let snapshot = fixture.snapshot();
        let derived = snapshot.derived_input_fingerprints();
        fixture.seed_stage(&snapshot);
        let seeded = "# Ad-hoc notes\n\n## Instructions\n\n- seeded by the owner\n";
        fixture.write_stage("extensions/ad_hoc/instructions.md", seeded);
        std::fs::remove_file(fixture.stage.join(MEMORY_FILE_NAME))
            .expect("the stage drops the index");
        let allowed = owner_seeded_instruction(seeded);

        let outcome = fixture
            .publish_seed_only(&snapshot, &derived, &allowed, false)
            .await;

        assert_eq!(outcome.code(), "required_output_missing", "{outcome:?}");
        assert_eq!(
            outcome.detail(),
            Some("model_output_dropped: MEMORY.md"),
            "the deletion arm names the dropped output"
        );
        assert_eq!(outcome.counts(), (0, 0, 0));
        assert_eq!(
            fixture.read_official(MEMORY_FILE_NAME),
            "# MEMORY\n\nold index\n",
            "the dropped output keeps its bytes"
        );
        assert!(!fixture
            .official
            .join("extensions/ad_hoc/instructions.md")
            .exists());
    }

    /// The exemption never weakens a witness that is present: a stale witness still
    /// refuses, so the flag cannot be used to bypass the fence.
    #[cfg(feature = "workspace-intelligence-host")]
    #[tokio::test]
    async fn publish_refuses_a_stale_witness_even_with_the_empty_witness_exemption() {
        use crate::service::workspace_intelligence::host_fixture;
        use crate::service::workspace_intelligence::scoped_read_io::observe_legacy_scope;

        let root = tempfile::tempdir().expect("a temporary root");
        let paths = host_fixture::test_path_manager(root.path());
        host_fixture::seed_local_workspace(
            paths.as_ref(),
            WORKSPACE_ID,
            &root.path().join("workspace"),
        )
        .await
        .expect("the fixture seeds one local workspace");
        host_fixture::disable_workspace(paths.as_ref(), WORKSPACE_ID, None)
            .await
            .expect("the fixture disables the scope");
        let mut fixture = Fixture::with_paths(root, Arc::clone(&paths));
        fixture.scopes = vec![Phase2ScopeWitness::new(
            WORKSPACE_ID,
            observe_legacy_scope(paths.as_ref(), WORKSPACE_ID).await,
        )];
        standard_official(&fixture);
        let snapshot = fixture.snapshot();
        let derived = snapshot.derived_input_fingerprints();
        fixture.seed_stage(&snapshot);
        fixture.write_stage(MEMORY_FILE_NAME, "# MEMORY\n\nmodel index\n");

        // The scope switches on while the phase 2 model ran.
        host_fixture::enable_workspace(paths.as_ref(), WORKSPACE_ID)
            .await
            .expect("the fixture enables the scope");

        let outcome = publish_phase2_stage(Phase2PublishRequest {
            official_root: &fixture.official,
            stage_root: &fixture.stage,
            official_snapshot: &snapshot,
            derived_snapshot: &derived,
            scopes: &fixture.scopes,
            paths: fixture.paths.as_ref(),
            allowed_owner_additions: &BTreeMap::new(),
            owner_removed_derived_inputs: &BTreeMap::new(),
            allow_empty_scope_witness: true,
            require_model_outputs: true,
        })
        .await;

        assert_eq!(outcome.code(), "legacy_scope_stale", "{outcome:?}");
        assert_eq!(outcome.counts(), (0, 0, 0));
        assert_eq!(
            fixture.read_official(MEMORY_FILE_NAME),
            "# MEMORY\n\nold index\n",
            "the exemption cannot bypass a stale witness"
        );
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn publish_reports_partial_evidence_when_a_deletion_is_denied() {
        let fixture = Fixture::new();
        standard_official(&fixture);
        fixture.write_official("skills/old-skill/SKILL.md", "old skill\n");
        let snapshot = fixture.snapshot();
        let derived = snapshot.derived_input_fingerprints();
        fixture.seed_stage(&snapshot);
        fixture.write_stage(MEMORY_FILE_NAME, "# MEMORY\n\nmodel index\n");
        std::fs::remove_file(fixture.stage.join("skills/old-skill/SKILL.md"))
            .expect("the stage drops the skill");
        let denied = fixture.official.join("skills/old-skill/SKILL.md");
        // The owner of this host is reading the file without sharing deletion, which is
        // the one shape a Windows host refuses to delete.
        let held = lock_without_delete_sharing(&denied);

        let outcome = fixture.publish(&snapshot, &derived, &BTreeMap::new()).await;

        drop(held);
        match &outcome {
            Phase2PublishOutcome::Failed {
                code,
                written,
                deleted,
                ..
            } => {
                assert_eq!(*code, "write_failed");
                assert_eq!(*written, 1, "the index was already published");
                assert_eq!(*deleted, 0);
            }
            other => panic!("a denied deletion must not report success: {other:?}"),
        }
        assert_eq!(
            fixture.read_official(MEMORY_FILE_NAME),
            "# MEMORY\n\nmodel index\n",
            "an already published file stays published"
        );
        assert_eq!(
            fixture.read_official("skills/old-skill/SKILL.md"),
            "old skill\n",
            "the denied deletion kept its bytes"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn publish_reports_partial_evidence_when_a_deletion_is_denied() {
        use std::os::unix::fs::PermissionsExt;

        let fixture = Fixture::new();
        standard_official(&fixture);
        fixture.write_official("skills/old-skill/SKILL.md", "old skill\n");
        let snapshot = fixture.snapshot();
        let derived = snapshot.derived_input_fingerprints();
        fixture.seed_stage(&snapshot);
        fixture.write_stage(MEMORY_FILE_NAME, "# MEMORY\n\nmodel index\n");
        std::fs::remove_file(fixture.stage.join("skills/old-skill/SKILL.md"))
            .expect("the stage drops the skill");
        let parent = fixture.official.join("skills/old-skill");
        std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o555))
            .expect("the skill directory becomes read-only");

        let outcome = fixture.publish(&snapshot, &derived, &BTreeMap::new()).await;

        std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o755))
            .expect("the skill directory becomes writable again");
        match &outcome {
            Phase2PublishOutcome::Failed {
                code,
                written,
                deleted,
                ..
            } => {
                assert_eq!(*code, "write_failed");
                assert_eq!(*written, 1, "the index was already published");
                assert_eq!(*deleted, 0);
                assert_eq!(
                    fixture.read_official("skills/old-skill/SKILL.md"),
                    "old skill\n",
                    "the denied deletion kept its bytes"
                );
            }
            // A privileged host ignores the directory mode, so the deletion succeeds and
            // the publish is a complete success. Nothing can be asserted about a failure
            // that this host cannot produce.
            Phase2PublishOutcome::Published { deleted, .. } => assert_eq!(*deleted, 1),
            other => panic!("a denied deletion must not report an unexpected outcome: {other:?}"),
        }
        assert_eq!(
            fixture.read_official(MEMORY_FILE_NAME),
            "# MEMORY\n\nmodel index\n"
        );
    }

    /// A cohort shrink must publish: the owner sync dropped an out-of-cohort summary from
    /// the stage, the owner pins exactly that removal, and the publish rewrites the raw
    /// input while deleting the summary.
    #[tokio::test]
    async fn publish_deletes_an_owner_removed_rollout_summary() {
        let fixture = Fixture::new();
        cohort_shrink_official(&fixture);
        let snapshot = fixture.snapshot();
        fixture.seed_stage(&snapshot);
        fixture.write_stage(RAW_MEMORIES_FILENAME, "# Raw Memories\n\nnew cohort\n");
        std::fs::remove_file(fixture.stage.join(AGED_OUT_SUMMARY))
            .expect("the sync pruned the aged-out summary");
        fixture.write_stage(MEMORY_FILE_NAME, "# MEMORY\n\nnew index\n");
        let derived =
            fingerprint_stage_paths(&fixture.stage, &[RAW_MEMORIES_FILENAME.to_owned()])
                .expect("the stage derived inputs are readable");
        let removed = owner_removed(AGED_OUT_SUMMARY, "aged out cohort\n");

        let outcome = fixture
            .publish_removing(&snapshot, &derived, &BTreeMap::new(), &removed)
            .await;

        assert!(outcome.is_published(), "{outcome:?}");
        let Phase2PublishOutcome::Published {
            written,
            deleted,
            skipped,
        } = &outcome
        else {
            unreachable!("the outcome was asserted published");
        };
        assert_eq!(
            written,
            &vec![RAW_MEMORIES_FILENAME.to_owned(), MEMORY_FILE_NAME.to_owned()]
        );
        assert_eq!(deleted, &vec![AGED_OUT_SUMMARY.to_owned()]);
        assert!(skipped.contains(&MEMORY_SUMMARY_FILE_NAME.to_owned()));
        assert_eq!(
            fixture.read_official(RAW_MEMORIES_FILENAME),
            "# Raw Memories\n\nnew cohort\n"
        );
        assert!(
            !fixture.official.join(AGED_OUT_SUMMARY).exists(),
            "the aged-out summary is gone from the official tree"
        );
        assert_eq!(
            fixture.read_official("extensions/ad_hoc/notes/durable.md"),
            "hand written note\n",
            "an unrelated hand-written input keeps its bytes"
        );
    }

    /// `raw_memories.md` is rewritten on every pass, so it is never a removable input.
    #[tokio::test]
    async fn publish_refuses_to_remove_raw_memories() {
        let fixture = Fixture::new();
        cohort_shrink_official(&fixture);
        let snapshot = fixture.snapshot();
        fixture.seed_stage(&snapshot);
        fixture.write_stage(MEMORY_FILE_NAME, "# MEMORY\n\nnew index\n");
        let derived = snapshot.derived_input_fingerprints();
        let removed = owner_removed(RAW_MEMORIES_FILENAME, "# Raw Memories\n\nold cohort\n");

        let outcome = fixture
            .publish_removing(&snapshot, &derived, &BTreeMap::new(), &removed)
            .await;

        assert_eq!(outcome.code(), "derived_input_changed", "{outcome:?}");
        assert_eq!(
            outcome.detail(),
            Some("owner_removed_raw_memories: raw_memories.md")
        );
        assert_eq!(outcome.counts(), (0, 0, 0));
        assert_eq!(
            fixture.read_official(RAW_MEMORIES_FILENAME),
            "# Raw Memories\n\nold cohort\n"
        );
    }

    /// A removal only ever removes: a summary the stage still carries is not a removal.
    #[tokio::test]
    async fn publish_refuses_a_removal_that_is_still_in_the_stage() {
        let fixture = Fixture::new();
        cohort_shrink_official(&fixture);
        let snapshot = fixture.snapshot();
        fixture.seed_stage(&snapshot);
        let derived = snapshot.derived_input_fingerprints();
        let removed = owner_removed(AGED_OUT_SUMMARY, "aged out cohort\n");

        let outcome = fixture
            .publish_removing(&snapshot, &derived, &BTreeMap::new(), &removed)
            .await;

        assert_eq!(outcome.code(), "derived_input_changed", "{outcome:?}");
        assert_eq!(
            outcome.detail(),
            Some("owner_removed_present_in_stage: rollout_summaries/aged-out.md")
        );
        assert_eq!(outcome.counts(), (0, 0, 0));
        assert_eq!(
            fixture.read_official(AGED_OUT_SUMMARY),
            "aged out cohort\n"
        );
    }

    /// The pin must describe the bytes that are actually in the official tree.
    #[tokio::test]
    async fn publish_refuses_a_removal_with_the_wrong_pinned_hash() {
        let fixture = Fixture::new();
        cohort_shrink_official(&fixture);
        let snapshot = fixture.snapshot();
        fixture.seed_stage(&snapshot);
        std::fs::remove_file(fixture.stage.join(AGED_OUT_SUMMARY))
            .expect("the sync pruned the aged-out summary");
        let derived =
            fingerprint_stage_paths(&fixture.stage, &[RAW_MEMORIES_FILENAME.to_owned()])
                .expect("the stage derived inputs are readable");
        let removed = owner_removed(AGED_OUT_SUMMARY, "some other bytes\n");

        let outcome = fixture
            .publish_removing(&snapshot, &derived, &BTreeMap::new(), &removed)
            .await;

        assert_eq!(outcome.code(), "derived_input_changed", "{outcome:?}");
        assert_eq!(
            outcome.detail(),
            Some("owner_removed_hash_mismatch: rollout_summaries/aged-out.md")
        );
        assert_eq!(outcome.counts(), (0, 0, 0));
        assert_eq!(
            fixture.read_official(AGED_OUT_SUMMARY),
            "aged out cohort\n"
        );
    }

    /// A removal may only name a summary the snapshot actually holds.
    #[tokio::test]
    async fn publish_refuses_a_removal_that_is_not_in_the_official_snapshot() {
        let fixture = Fixture::new();
        cohort_shrink_official(&fixture);
        let snapshot = fixture.snapshot();
        fixture.seed_stage(&snapshot);
        std::fs::remove_file(fixture.stage.join(AGED_OUT_SUMMARY))
            .expect("the sync pruned the aged-out summary");
        let derived =
            fingerprint_stage_paths(&fixture.stage, &[RAW_MEMORIES_FILENAME.to_owned()])
                .expect("the stage derived inputs are readable");
        let removed = owner_removed("rollout_summaries/never-existed.md", "aged out cohort\n");

        let outcome = fixture
            .publish_removing(&snapshot, &derived, &BTreeMap::new(), &removed)
            .await;

        assert_eq!(outcome.code(), "derived_input_changed", "{outcome:?}");
        assert_eq!(
            outcome.detail(),
            Some("owner_removed_not_in_official: rollout_summaries/never-existed.md")
        );
        assert_eq!(outcome.counts(), (0, 0, 0));
        assert_eq!(
            fixture.read_official(AGED_OUT_SUMMARY),
            "aged out cohort\n"
        );
    }

    /// An unlisted official derived input that is missing from the stage keeps the old
    /// refusal, so a model can never drop a cohort summary by omission.
    #[tokio::test]
    async fn publish_refuses_a_missing_summary_that_the_owner_did_not_declare() {
        let fixture = Fixture::new();
        cohort_shrink_official(&fixture);
        let snapshot = fixture.snapshot();
        fixture.seed_stage(&snapshot);
        std::fs::remove_file(fixture.stage.join(AGED_OUT_SUMMARY))
            .expect("the stage drops the summary without declaring it");
        let derived =
            fingerprint_stage_paths(&fixture.stage, &[RAW_MEMORIES_FILENAME.to_owned()])
                .expect("the stage derived inputs are readable");

        let outcome = fixture.publish(&snapshot, &derived, &BTreeMap::new()).await;

        assert_eq!(outcome.code(), "derived_input_changed", "{outcome:?}");
        assert_eq!(
            outcome.detail(),
            Some("derived_input_missing: rollout_summaries/aged-out.md")
        );
        assert_eq!(outcome.counts(), (0, 0, 0));
        assert_eq!(
            fixture.read_official(AGED_OUT_SUMMARY),
            "aged out cohort\n"
        );
    }
}
