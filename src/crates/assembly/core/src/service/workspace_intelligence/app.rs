//! WP3.1a app-facing facade: the one surface an application drives.
//!
//! # What this module is
//!
//! [`WorkspaceIntelligenceApp`] is a thin, typed projection over one
//! [`WorkspaceIntelligenceHost`] handle. It answers the questions a settings surface
//! asks — what the host looks like, what one workspace's tier is, what the legacy
//! source holds, whether a workspace can be prepared, confirmed or disabled, and which
//! human entries that workspace holds — and every answer is a stable code or a plain
//! value, never a path, a scope string, a token, a lease or a storage document.
//!
//! # The one answer that carries user content
//!
//! [`WorkspaceIntelligenceApp::list_entries`] reports the entries the user themselves
//! entered in that workspace, so the statement text is part of the projection: a surface
//! that could not show it could not offer a delete. Nothing else travels with it — no
//! partition key, no digest, no visibility or authorization column, no content of another
//! authority — and [`WorkspaceIntelligenceApp::delete_entry`] is the only entry mutation of
//! this tree, a withdrawal of one human record under the caller's revision.
//!
//! # What it deliberately is not
//!
//! - It owns no policy, no storage and no decision: every answer is either a projection
//!   of facts the host already decided, or a call into the host's own crate-internal
//!   entry points. Nothing here enables, disables, prepares or confirms on its own.
//! - It is not a transport. There is no command name, no registry row, no capability and
//!   no UI here; those are later slices that consume this facade.
//! - It does not widen the host: the handle's crate-internal entry points stay
//!   crate-internal, and this module is the only reason any of them is reachable outside
//!   the `host` module.
//!
//! # Availability
//!
//! The facade exists in every build. A build without `workspace-intelligence-host` still
//! constructs one from [`WorkspaceIntelligenceHost::not_compiled`] and gets a
//! [`WorkspaceIntelligenceAppStatus`] that reports the surface as unavailable with the
//! stable code `host_not_compiled`, instead of a compile error or a silent success. The
//! operations then do not exist at all, because there is nothing truthful they could
//! answer.
//!
//! # The one degraded projection
//!
//! The status projection reports delivery from the host's own delivery fact and model
//! resolution from the host's own resolver: a configured workspace model reference resolves
//! only when it points at a model that exists and is enabled in the model library this host
//! can read. An unknown, disabled, deleted or ambiguous reference — and a library that
//! cannot be read at all — is projected as degraded (`model_ref_unresolved`) on an
//! `intelligent` workspace. That is a fact about the record, not a fallback: no reference is
//! rewritten, dropped or replaced, the tier itself is unaffected, and the library is read
//! only for a workspace whose tier actually binds a model.

use serde::{Deserialize, Serialize};

use openbitfun_services_core::runtime_ownership::RuntimeDeployment;

use super::host::{WorkspaceIntelligenceHost, WorkspaceIntelligenceHostState};
#[cfg(feature = "workspace-intelligence-host")]
use super::host::WorkspaceIntelligenceHostBlock;
use super::profiles::{p3_profile_declarations, WorkspaceIntelligenceProfileDeclaration};
#[cfg(all(feature = "workspace-intelligence-host", feature = "agent-runtime"))]
use super::confirm::{ConfirmOutcome, ConfirmRefusal};
#[cfg(feature = "workspace-intelligence-host")]
use super::control::ControlAuthority;
#[cfg(feature = "workspace-intelligence-host")]
use super::host::{
    InitialEnableRefusal, ScopeDisableOutcome, WorkspaceIntelligenceHostScopeReport,
};
#[cfg(all(feature = "workspace-intelligence-host", feature = "agent-runtime"))]
use super::host::EntryRefusal;
#[cfg(all(feature = "workspace-intelligence-host", feature = "agent-runtime"))]
use super::legacy_preview::{
    AttributedCandidate, LegacyPreview, LegacySourceFingerprint, PreviewDiagnostic,
    UnattributedItem, UnattributedKind, UnattributedReason,
};
#[cfg(feature = "workspace-intelligence-host")]
use super::mode::{DerivedMode, WorkspaceIntelligenceTier};
#[cfg(feature = "workspace-intelligence-host")]
use super::policy::ControlPolicyView;
#[cfg(feature = "workspace-intelligence-host")]
use super::status_readout::{project_saved_policy, ScopeStatusReadout};
use super::migration::{
    validate_migration, Assignment, MigrationDecision, MigrationSourceFingerprint,
};
#[cfg(feature = "workspace-intelligence-host")]
use super::migration::decode_migration;
#[cfg(all(feature = "workspace-intelligence-host", feature = "agent-runtime"))]
use openbitfun_services_core::workspace_intelligence_cognition::StoredCognitionEntry;
#[cfg(feature = "workspace-intelligence-host")]
use openbitfun_services_core::workspace_intelligence_claim::{
    InitialEnableRefusal as ReservationRefusal,
};
#[cfg(all(feature = "workspace-intelligence-host", feature = "agent-runtime"))]
use std::path::Path;

/// One host-and-scope snapshot as an application renders it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceIntelligenceAppStatus {
    /// Stable code of the host state.
    pub host_state: String,
    /// Stable code of the first blocking reason, when the host reports one.
    pub reason: Option<String>,
    /// True when this application may show the workspace intelligence surface.
    ///
    /// It is false for every host state in which this host cannot answer for a workspace
    /// at all (`not_compiled`, `unavailable`, `draining`, `stopped`), and
    /// `unavailability` says which one it is.
    pub surface_available: bool,
    /// Stable code of why the surface is unavailable, when it is.
    pub unavailability: Option<String>,
    /// One row per enumerated scope, in the host's own order.
    pub scopes: Vec<WorkspaceIntelligenceScopeStatus>,
    /// What THIS BUILD wired for the three P3 delivery profiles, in declaration
    /// order, under the embedded deployment a user of this build can be in.
    ///
    /// The declaration is a compile-time fact, not an observation of the running
    /// host: a host that failed to bootstrap, is stopping or is not compiled still
    /// declares the profile it was built for. A shared deployment is refused by the
    /// host state and by the delivery admission rule, so it is not a per-row value
    /// here; a profile this build does not start a host for carries `supported:
    /// false` and its stable reason code instead.
    pub profiles: Vec<WorkspaceIntelligenceProfileDeclaration>,
}

/// One workspace's projection.
///
/// The tier and the availability are deliberately two columns: a workspace can be
/// `intelligent` and still be unable to *use* its model right now, and a surface that
/// folded the two together could not tell "off" from "not working yet".
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceIntelligenceScopeStatus {
    /// Persisted workspace id this row describes.
    pub workspace_id: String,
    /// Derived tier: `off`, `baseline` or `intelligent`.
    ///
    /// `off` on its own does **not** mean "the workspace is switched off": when
    /// `availability` is `control_unreadable` the record exists but could not be read, so
    /// the tier is unknown and this value is only the fail-closed placeholder. A surface
    /// must decide whether the workspace is operable from `availability` (and
    /// `control_fault`), never from `tier` alone.
    pub tier: String,
    /// Whether control is readable and any configured model reference resolves:
    /// `available`, `model_ref_unresolved` or `control_unreadable`.
    ///
    /// `available` is a configuration-level fact, not proof of credential readiness,
    /// provider reachability or delivered AI governance.
    ///
    /// `control_unreadable` means this build could not observe the scope's control record
    /// at all: a record written by a newer build (an unsupported schema version), a
    /// corrupt document, a storage failure, or a catalogue/anchor read the scope needed
    /// and did not get. The workspace may well be enabled; this build simply cannot say.
    ///
    /// A surface layers its own version-level `ai_not_delivered` over this column when its
    /// delivery profile lacks the capability; the facade never reports it.
    pub availability: String,
    /// Stable code of why the record is unreadable, when `availability` is
    /// `control_unreadable`.
    ///
    /// It is always a stable code and never a path, a raw document or an error text: the
    /// store's own fault code when the record was located but not decoded, and the
    /// refusal's code (for example `anchor_unreadable`) when the scope itself could not be
    /// read. The two stay distinguishable, so a failed read of a scope is never mistaken
    /// for a damaged record.
    pub control_fault: Option<String>,
    /// True when a configured model reference does not resolve. Orthogonal to the tier:
    /// a degraded `intelligent` workspace is still `intelligent`.
    pub degraded: bool,
    /// Stable code of this scope's disposition in the host's last pass.
    pub host_state: Option<String>,
    /// Stable code of the block phase, when the scope is blocked.
    pub block: Option<String>,
    /// True when the host latched this scope as awaiting a new control authority
    /// because its stored execution binding is unverified, malformed,
    /// schema-unsupported or changed. The latch is the host's own admission
    /// observation: it is dropped only by a strictly newer control generation
    /// carrying a matching stored binding, so a row that stays blocked keeps asking
    /// for one. Display-only in P3: no surface offers a review action, and the
    /// record itself is neither rewritten nor adopted.
    pub binding_review_required: bool,
    /// The stored migration decision, when this build can decode one.
    pub migration: Option<MigrationReport>,
    /// Observed control generation, when a record was observed.
    pub generation: Option<u64>,
    /// Whether this exact scope currently holds a persisted cognition cursor.
    ///
    /// Always present in this build, and state only: the opaque cursor value, the
    /// incarnation token, the cognition root, the record path and the partition key
    /// never leave the core. A scope whose cursor could not be read reports
    /// `unavailable` with the store's own stable fault code, and a scope this build
    /// could not name at all reports `unavailable` with the refusal's code.
    pub cursor: PersistedCursorReport,
    /// The saved policy of this scope's control record, when one could be projected.
    ///
    /// `None` means no policy could be projected at all: the scope, its anchor or the
    /// catalogue was refused, or the record exists but this build cannot decode it. It
    /// is deliberately not the closed policy: reporting an unreadable record as "every
    /// domain off" would tell a surface that a configured workspace is switched off.
    pub policy: Option<SavedPolicyReport>,
}

/// Whether one exact scope currently holds a persisted cognition cursor.
///
/// It is a state, never a value: the cursor text, the incarnation token, the cognition
/// root, the record path and the partition key are not serialized here, and nothing in
/// this report can be turned back into one of them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PersistedCursorReport {
    /// `persisted`, `absent` or `unavailable`.
    ///
    /// `absent` states only that this read observed no cursor value. It is
    /// deliberately not proof of an accepted close, of a reset or a delete, of restart
    /// recovery, or even that a partition exists.
    pub state: String,
    /// Stable code of why the cursor could not be read, when it could not.
    ///
    /// It is the cognition store's own stable code when the record was located but not
    /// read, and the refusal's own code when the scope itself could not be read at all.
    /// Either way it is a machine-readable code, never a path, a raw document or an
    /// error message (the message carries the record path).
    pub fault: Option<String>,
}

/// One enhancement domain's SAVED configuration, projected.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DomainPolicyReport {
    /// Stable policy key of the domain: `memory`, `cron` or `collaboration`.
    pub domain: String,
    /// `off`, `active` or `unreadable`.
    ///
    /// `off` is a real stored state here, not a fail-closed placeholder: a missing
    /// domain and a disabled one both read `off`, while a domain this build cannot
    /// interpret reads `unreadable` with its own diagnostic code.
    pub state: String,
    /// The configured autonomy upper bound, and only while `state` is `active`:
    /// `recommend`, `low_risk_auto` or `preauthorized_auto`.
    pub autonomy: Option<String>,
    /// Stable policy diagnostic code, and only while `state` is `unreadable`.
    pub fault: Option<String>,
}

/// The approval block's SAVED configuration, projected.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ApprovalPolicyReport {
    /// `off`, `recommend`, `auto_timeout` or `unreadable`.
    ///
    /// The stored `auto_timeout` duration is deliberately not projected: this report
    /// carries the mode alone, so no countdown and no timer semantics reach a surface.
    pub mode: String,
    /// Stable policy diagnostic code, and only while `mode` is `unreadable`.
    pub fault: Option<String>,
}

/// The saved policy of one scope's control record, projected.
///
/// Every field here describes saved configuration, never running state: no row carries
/// an "in effect" flag, because whether a configured row is in effect today is a fact of
/// the scope's own `tier` and is derived by the surface from it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SavedPolicyReport {
    /// True when the record carries a policy payload at all.
    ///
    /// A record without one is the legacy and closed shape rather than a fault: its
    /// three domains and its approval block are all `off`.
    pub present: bool,
    /// The three enhancement domains, always exactly three and always in the stable
    /// memory/cron/collaboration order, so a surface can read them positionally.
    pub domains: Vec<DomainPolicyReport>,
    /// The approval block of the same record.
    pub approval: ApprovalPolicyReport,
}

/// The stored migration decision, projected.
///
/// Only the identity and the shape are reported: no assignment key, no workspace and no
/// fingerprint travels, because a surface that listed them would become a second,
/// unbounded copy of the stored record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MigrationReport {
    /// Idempotency key of the stored decision.
    pub idempotency_key: String,
    /// When the decision was taken, in Unix milliseconds.
    pub decided_at_unix_ms: i64,
    /// How many assignments of each kind the decision holds.
    pub assignment_counts: MigrationAssignmentCounts,
}

/// Assignment counts of one migration decision.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MigrationAssignmentCounts {
    /// Assignments that keep the content shared.
    pub keep_shared: usize,
    /// Assignments that move the content to one workspace.
    pub assign_to: usize,
    /// Assignments that defer the recall of the content.
    pub defer_recall: usize,
}

/// One stored human entry of one workspace, as a surface renders it.
///
/// A stored row carries more columns than this — the partition key, the visibility, the
/// shared scope and authorization, the source columns, the confidence and the content
/// digest — and none of them travels: a surface lists what the user entered and offers a
/// delete, so it needs the statement, the two codes and the revision that delete expects.
///
/// The stored row holds one observation time and no update time, so `observedAtUnixMs` is
/// the only time this build can report. A withdrawal is visible through `state` and the
/// revision bump, never through a second timestamp this store does not keep.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EntryReport {
    /// Stable identity of the stored record, as the delete names it.
    pub entry_id: String,
    /// Stored kind code.
    pub kind: String,
    /// Stored lifecycle state code, as the store returns it. This build writes `active`
    /// for a new human entry and `withdrawn` for a deleted one; a row another build
    /// stored may carry any other code the cognition contract defines, so a surface
    /// renders an unknown code as its raw text and treats every code other than
    /// `active`, `pending` and `conflict` as not deletable.
    pub state: String,
    /// Stored revision, which the delete compares exactly.
    pub revision: i64,
    /// The statement the user entered, stored verbatim.
    pub statement: String,
    /// Observation time of the stored row, in Unix milliseconds.
    pub observed_at_unix_ms: i64,
}

/// One read-only preview of a workspace's legacy Memory source.
///
/// Attribution is filtered to this workspace: `attributed` holds only the candidates
/// whose normalized workspace is the previewed one, while `unattributed` holds every
/// candidate no workspace could claim, which is a fact about the source rather than about
/// one workspace and therefore travels whole.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LegacyPreviewReport {
    /// The fingerprint the preview was built from.
    pub fingerprint: FingerprintDto,
    /// Candidates attributed to this workspace.
    pub attributed: Vec<LegacyAttributedRow>,
    /// Candidates no workspace could claim.
    pub unattributed: Vec<LegacyUnattributedRow>,
    /// Stable codes of the parts of the source this build could not read.
    pub diagnostics: Vec<String>,
}

/// One legacy row attributed to the previewed workspace.
///
/// The content hash travels instead of the content, so a preview can be rendered and
/// compared without carrying memory bodies.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LegacyAttributedRow {
    /// Legacy thread identifier of the row.
    pub thread_id: String,
    /// Source timestamp of the row, in Unix seconds.
    pub source_updated_at: i64,
    /// Hash of the row's content.
    pub content_hash: String,
}

/// One legacy item that no workspace could claim.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LegacyUnattributedRow {
    /// Stable code of the legacy layer the item came from.
    pub kind: String,
    /// Row identifier, or the slash-normalized relative note path.
    pub key: String,
    /// Stable code of why the item stayed unattributed.
    pub reason: String,
}

/// The stable fingerprint of one legacy source.
///
/// It travels as data because a confirmation must hand back the very fingerprint it
/// previewed, and because a surface that renders it must not re-derive it: the host
/// compares exactly this value against a fresh read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FingerprintDto {
    /// Number of legacy rows the preview saw.
    pub row_count: u64,
    /// Digest over every projected field of every row.
    pub rows_digest: String,
    /// The projected column list this build expects.
    pub schema_shape: String,
    /// Hash over the derived file tree.
    pub derived_tree_hash: String,
    /// Hash over the note file tree.
    pub notes_tree_hash: String,
    /// Whether the database file existed at all.
    pub db_present: bool,
}

/// One migration decision as an application submits it.
///
/// Every field is required. The host re-validates the whole decision before it writes
/// anything, so a caller cannot store a decision this tree could not read back.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MigrationDecisionInput {
    /// Caller-generated idempotency key of this decision.
    pub idempotency_key: String,
    /// When the user took the decision, in Unix milliseconds.
    pub decided_at_unix_ms: i64,
    /// The fingerprint the decision was taken against.
    pub source: FingerprintDto,
    /// What the user assigned.
    pub assignments: Vec<AssignmentInput>,
}

/// One assignment as an application submits it.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AssignmentInput {
    /// Assignment kind: `keep_shared`, `assign_to` or `defer_recall`.
    pub kind: String,
    /// Legacy row or note the assignment names.
    pub key: String,
    /// Target workspace of an `assign_to` assignment.
    pub workspace: Option<String>,
}

/// What one confirmed enable produced.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConfirmReport {
    /// `enabled`, `enabled_partition_pending` or `already_confirmed`.
    pub outcome: String,
    /// Control generation after the write, when the switch is on.
    pub generation: Option<u64>,
    /// Whether the enable preserved a configured workspace model reference.
    pub intelligent: Option<bool>,
}

/// What one OFF mutation produced.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DisableReport {
    /// Control generation after the call.
    pub generation: u64,
    /// True when this call wrote the switch off, false when it already read off.
    pub changed: bool,
}

/// Why one app-facing call was refused.
///
/// Every variant carries either nothing or one already-stable code, so a surface can
/// render or log it without exposing a path, a scope, a payload or an error text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AppRefusal {
    /// The host is draining or stopped.
    Stopping,
    /// No live preparation exists for this workspace.
    NotPrepared,
    /// The workspace is already enabled.
    AlreadyEnabled,
    /// One typed host refusal, carried as its stable code.
    Host(String),
    /// The record changed between the preparation and this call.
    ControlChanged,
    /// A decision with this idempotency key is already stored with another payload.
    DecisionConflict,
    /// The legacy source moved since the fingerprint the decision recorded.
    SourceChanged,
    /// The legacy source cannot be read in the shape this build expects.
    SourceUnreadable,
    /// The submitted decision is invalid, carried as its validation code.
    InvalidDecision(String),
    /// One control-storage failure, carried as its stable code.
    Control(String),
    /// One entry operation refused, carried as its stable code.
    ///
    /// It is one variant rather than one per cause because the entry writer already names
    /// each cause with its own code (`not_found`, `revision_conflict`, `not_human_entry`,
    /// `already_terminal`, `partition_unavailable`, `cursor_conflict`, a store fault), and
    /// a surface that had to learn those names twice — once here and once in the writer —
    /// would let the two tables drift. `revision_conflict` is what a surface reports as
    /// "someone else changed this entry first"; it is deliberately not folded into
    /// [`Self::StaleGeneration`], which is about a control record's generation.
    Entry(String),
    /// The caller's expected control generation is no longer current.
    StaleGeneration,
    /// The workspace is not in this host's persisted catalogue.
    WorkspaceNotFound,
    /// An outcome this facade never requests. Refused rather than retried.
    Internal,
}

impl AppRefusal {
    /// Stable machine-readable code for a surface, a log or a test.
    pub fn code(&self) -> &str {
        match self {
            Self::Stopping => "stopping",
            Self::NotPrepared => "not_prepared",
            Self::AlreadyEnabled => "already_enabled",
            Self::Host(code) => code,
            Self::ControlChanged => "control_changed",
            Self::DecisionConflict => "decision_conflict",
            Self::SourceChanged => "source_changed",
            Self::SourceUnreadable => "source_unreadable",
            Self::InvalidDecision(code) => code,
            Self::Control(code) => code,
            Self::Entry(code) => code,
            Self::StaleGeneration => "stale_generation",
            Self::WorkspaceNotFound => "workspace_not_found",
            Self::Internal => "internal",
        }
    }
}

impl std::fmt::Display for AppRefusal {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.code())
    }
}

impl std::error::Error for AppRefusal {}

/// What the status projection learned about one scope's control record.
#[cfg(feature = "workspace-intelligence-host")]
enum ScopeRecord {
    /// No scope can be named yet, so no record can exist.
    Absent,
    /// The record was observed in one read, together with the persisted-cursor state
    /// read once beside it.
    Observed(Box<ScopeStatusReadout>),
    /// The scope or its record refused this read, carried as its stable code.
    ///
    /// A refusal is not a decision about the workspace: the catalogue, the anchor or the
    /// store may have failed, and the record may well exist and be enabled. It is kept as
    /// the code the refusal already names, so the projection can report which one it was
    /// instead of collapsing every refusal into one anonymous "unknown".
    Unreadable(String),
}

/// The app-facing facade over one workspace intelligence host handle.
///
/// Cheap to clone in the builds that compile the host: the handle it wraps is one shared
/// owner, not one host per facade.
#[derive(Clone)]
pub struct WorkspaceIntelligenceApp {
    host: WorkspaceIntelligenceHost,
}

impl std::fmt::Debug for WorkspaceIntelligenceApp {
    /// Names the facade only: the handle it wraps holds private identity and paths.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("WorkspaceIntelligenceApp")
    }
}

impl WorkspaceIntelligenceHost {
    /// The app-facing facade of this handle.
    ///
    /// The facade borrows nothing and owns nothing new: it is the same host, answered in
    /// the vocabulary a surface renders.
    pub fn app(&self) -> WorkspaceIntelligenceApp {
        WorkspaceIntelligenceApp {
            host: self.clone(),
        }
    }
}

impl WorkspaceIntelligenceApp {
    /// Current host status, with one projected row per enumerated scope.
    ///
    /// The catalogue and the anchor are host-wide facts, so this call reads the
    /// catalogue once and the anchor once — on the first row that needs it — and
    /// resolves every row against that one snapshot, while each row still reads its
    /// own control record, the only per-scope fact of this projection. The per-row
    /// answer is otherwise the one a single [`Self::scope_status`] makes for its own
    /// workspace; a host whose pass enumerated nothing reports no rows rather than
    /// inventing them.
    ///
    /// A scope whose read is refused keeps its row and reports the refusal's stable
    /// code as `control_fault`, so a surface can tell "this record is corrupt" from
    /// "this scope could not be read at all" instead of seeing one anonymous
    /// unknown.
    pub async fn status(&self) -> WorkspaceIntelligenceAppStatus {
        let status = self.host.status().await;
        let (surface_available, unavailability) = surface_availability(status.state());
        #[cfg(feature = "workspace-intelligence-host")]
        let scopes = {
            let workspace_ids: Vec<String> = status
                .scopes()
                .iter()
                .map(|report| report.workspace_id().to_owned())
                .collect();
            // One read of the host-wide facts for this whole call; the observations
            // come back in the order they were asked for, so each row below reads the
            // answer for the workspace this iteration names.
            let observations = self.host.scope_control_observations(&workspace_ids).await;
            debug_assert_eq!(
                status.scopes().len(),
                observations.len(),
                "one observation per enumerated scope keeps the zip below aligned"
            );
            let mut scopes = Vec::with_capacity(status.scopes().len());
            for (report, observation) in status.scopes().iter().zip(observations) {
                let record = Self::scope_record_of(observation)
                    .unwrap_or_else(|refusal| ScopeRecord::Unreadable(refusal.code().to_owned()));
                let row = scope_projection(report.workspace_id(), Some(report), record);
                scopes.push(row);
            }
            scopes
        };
        // Without the host feature there is no scope to enumerate and no record to read,
        // so the row list is empty rather than absent.
        #[cfg(not(feature = "workspace-intelligence-host"))]
        let scopes: Vec<WorkspaceIntelligenceScopeStatus> = Vec::new();
        WorkspaceIntelligenceAppStatus {
            host_state: status.state().code().to_owned(),
            reason: status.reason().map(|reason| reason.code().to_owned()),
            surface_available,
            unavailability,
            scopes,
            // The profile declaration is a fact of this build, so it is answered on
            // every call, with or without a host body; a user of this build can only
            // be in the embedded deployment.
            profiles: p3_profile_declarations(RuntimeDeployment::Embedded),
        }
    }

    /// One workspace's projection.
    ///
    /// This works even when the host's last pass enumerated no scopes: the catalogue and
    /// the record are read for this workspace alone.
    #[cfg(feature = "workspace-intelligence-host")]
    pub async fn scope_status(
        &self,
        workspace_id: &str,
    ) -> Result<WorkspaceIntelligenceScopeStatus, AppRefusal> {
        let status = self.host.status().await;
        let report = status
            .scopes()
            .iter()
            .find(|report| report.workspace_id() == workspace_id);
        let record = self.scope_record(workspace_id).await?;
        Ok(scope_projection(workspace_id, report, record))
    }

    /// One read-only preview of a workspace's legacy Memory source.
    #[cfg(all(feature = "workspace-intelligence-host", feature = "agent-runtime"))]
    pub async fn preview_legacy(
        &self,
        workspace_id: &str,
    ) -> Result<LegacyPreviewReport, AppRefusal> {
        match self.host.legacy_preview_of(workspace_id).await {
            Ok(Some((root, preview))) => Ok(legacy_report(&root, preview)),
            // The blocking read itself did not complete: a host-side fault, never a
            // statement about the source.
            Ok(None) => Err(AppRefusal::Internal),
            Err(refusal) => Err(app_refusal_of(&refusal)),
        }
    }

    /// Queues one initial-enable preparation of this workspace.
    ///
    /// The queued tenure stays with the host: it is released by the matching
    /// confirmation, by [`Self::cancel_enable`], or by the drain, and never by this call
    /// returning. Nothing is enabled here.
    #[cfg(feature = "workspace-intelligence-host")]
    pub async fn prepare_enable(&self, workspace_id: &str) -> Result<(), AppRefusal> {
        self.host
            .prepare_initial_enable_queued(workspace_id)
            .await
            .map_err(|refusal| app_refusal_of(&refusal))
    }

    /// Revokes the queued preparation of one workspace.
    ///
    /// Answers `false` when nothing was queued for it, which includes a workspace this
    /// host cannot name a scope for yet.
    #[cfg(feature = "workspace-intelligence-host")]
    pub async fn cancel_enable(&self, workspace_id: &str) -> bool {
        self.host.cancel_initial_enable(workspace_id).await
    }

    /// Confirms the one OFF-to-ON transition of one workspace.
    ///
    /// The decision is validated here and then re-read, re-compared and re-validated by
    /// the host before it writes: a source that moved since the preview is
    /// [`AppRefusal::SourceChanged`] and nothing is stored.
    #[cfg(all(feature = "workspace-intelligence-host", feature = "agent-runtime"))]
    pub async fn confirm_enable(
        &self,
        workspace_id: &str,
        input: MigrationDecisionInput,
    ) -> Result<ConfirmReport, AppRefusal> {
        let decision = input.into_decision()?;
        match self.host.confirm_initial_enable(workspace_id, decision).await {
            Ok(outcome) => Ok(confirm_report(outcome)),
            Err(refusal) => {
                if matches!(refusal, ConfirmRefusal::SourceChanged) {
                    // One grep-able line per confirmation refused by a moved source, so a
                    // support session can count them. The workspace id is the persisted
                    // directory id, not the storage scope, and no fingerprint is logged.
                    log::info!(
                        "Workspace intelligence legacy source moved since the preview: \
                         workspace_id={} reason=source_changed",
                        workspace_id
                    );
                }
                Err(app_refusal_of_confirm(refusal))
            }
        }
    }

    /// Stores one workspace OFF under the caller's expected generation.
    ///
    /// Nothing is created and nothing is skipped: a record that moved since the caller
    /// read it is [`AppRefusal::StaleGeneration`], and a workspace without a record is a
    /// typed [`AppRefusal::Control`] answer instead of a freshly written OFF record.
    #[cfg(feature = "workspace-intelligence-host")]
    pub async fn disable(
        &self,
        workspace_id: &str,
        expected_generation: u64,
    ) -> Result<DisableReport, AppRefusal> {
        match self.host.disable_scope(workspace_id, expected_generation).await {
            Ok(ScopeDisableOutcome::Disabled { generation }) => Ok(DisableReport {
                generation,
                changed: true,
            }),
            Ok(ScopeDisableOutcome::AlreadyDisabled { generation }) => Ok(DisableReport {
                generation,
                changed: false,
            }),
            Ok(ScopeDisableOutcome::StaleGeneration) => Err(AppRefusal::StaleGeneration),
            Ok(ScopeDisableOutcome::RecordMissing) => {
                Err(AppRefusal::Control("control_record_missing".to_owned()))
            }
            Ok(ScopeDisableOutcome::Unreadable { fault }) => {
                Err(AppRefusal::Control(fault.to_owned()))
            }
            Ok(ScopeDisableOutcome::Failed { code }) => Err(AppRefusal::Control(code.to_owned())),
            Err(refusal) => Err(app_refusal_of(&refusal)),
        }
    }

    /// The human entries of one workspace, withdrawn ones included.
    ///
    /// A workspace this host can name answers the entries the user entered in it, each as
    /// one [`EntryReport`]. A workspace with no anchor yet answers an empty list: no storage
    /// namespace exists, so no record can be stored for it, and that is a read-only fact
    /// rather than a failure to report. A workspace that is not in this host's persisted
    /// catalogue is refused with [`AppRefusal::WorkspaceNotFound`], and one the catalogue
    /// classifies as unsupported for this host is refused with the [`AppRefusal::Host`]
    /// code the status projection answers for it.
    ///
    /// This reads only: it creates no anchor, no control record and no partition, writes no
    /// cursor and triggers no governance pass.
    ///
    /// A withdrawn row stays listed with `state = withdrawn`, because a surface that hid it
    /// could not tell "this entry was deleted" from "this entry never existed". The row is
    /// also what still carries the revision a later delete compares.
    #[cfg(all(feature = "workspace-intelligence-host", feature = "agent-runtime"))]
    pub async fn list_entries(&self, workspace_id: &str) -> Result<Vec<EntryReport>, AppRefusal> {
        match self.host.human_entries_of(workspace_id).await {
            Ok(stored) => Ok(stored.iter().map(entry_report).collect()),
            Err(refusal) => Err(app_refusal_of_entry(refusal)),
        }
    }

    /// Withdraws one human entry under the caller's expected revision.
    ///
    /// The delete is a withdrawal, not a removal: the record keeps its statement, receives
    /// `withdrawn` and the stable reason code `user_deleted`, and bumps its revision. The
    /// expected revision is what keeps two callers from both deleting one record — a stored
    /// revision that moved is [`AppRefusal::Entry`] `revision_conflict` and nothing is
    /// written.
    ///
    /// Only human entries can be deleted: a derived record belongs to the owner that
    /// derived it, and this call answers `not_human_entry` for it instead of touching it.
    /// Nothing else is refreshed afterwards — the surface lists again, so a stale copy can
    /// never be mistaken for the stored record.
    #[cfg(all(feature = "workspace-intelligence-host", feature = "agent-runtime"))]
    pub async fn delete_entry(
        &self,
        workspace_id: &str,
        entry_id: &str,
        expected_revision: i64,
    ) -> Result<(), AppRefusal> {
        self.host
            .delete_human_entry_of(workspace_id, entry_id, expected_revision)
            .await
            .map_err(app_refusal_of_entry)
    }

    /// Reads one scope's control record for the status projection.
    #[cfg(feature = "workspace-intelligence-host")]
    async fn scope_record(&self, workspace_id: &str) -> Result<ScopeRecord, AppRefusal> {
        Self::scope_record_of(self.host.scope_control_observation(workspace_id).await)
    }

    /// Projects one host-side observation read into this facade's vocabulary.
    ///
    /// The single mapping both the batch projection and the per-workspace
    /// projection use, so the two cannot disagree about what a read answered.
    #[cfg(feature = "workspace-intelligence-host")]
    fn scope_record_of(
        readout: Result<Option<ScopeStatusReadout>, InitialEnableRefusal>,
    ) -> Result<ScopeRecord, AppRefusal> {
        match readout {
            Ok(Some(readout)) => Ok(ScopeRecord::Observed(Box::new(readout))),
            Ok(None) => Ok(ScopeRecord::Absent),
            Err(refusal) => Err(app_refusal_of(&refusal)),
        }
    }
}

/// The control-record half of one scope's projection.
///
/// Kept apart from the host-disposition fields so the one place that decides "unknown
/// versus off" is the authority match below, not five separate ternaries.
#[cfg(feature = "workspace-intelligence-host")]
struct ProjectedRecord {
    tier: &'static str,
    availability: &'static str,
    control_fault: Option<String>,
    degraded: bool,
    generation: Option<u64>,
    migration: Option<MigrationReport>,
}

/// Projects one scope from its host disposition and its control record.
///
/// The authority decides first, because "no record", "a record I cannot read", "a scope I
/// could not read at all" and "a record I read" are four different answers:
///
/// - no record at all is a genuine `off`/`available`, and so is a scope with no storage
///   namespace yet;
/// - an existing record this build cannot read — a newer schema version, a corrupt
///   document, a storage fault — is `off` only as a fail-closed placeholder, paired with
///   `availability = control_unreadable` and the store's stable fault code. Projecting it
///   as a healthy `off` would tell a surface that an enabled workspace is switched off;
/// - a scope whose own read was refused — an unreadable catalogue or anchor, a scope this
///   host may not name — is unknown for the same reason and carries the refusal's stable
///   code, so it stays distinguishable from a corrupt record instead of looking identical;
/// - a record that was read projects its derived tier and its own availability.
///
/// The cursor state and the saved policy ride along on the same decision, so the two
/// readouts can never contradict the authority of the row they sit on: an unreadable
/// record projects no policy at all (never the closed one, which would report a
/// configured workspace as switched off), and only a scope that could not be named at
/// all reports a cursor `unavailable` with the refusal's own code.
#[cfg(feature = "workspace-intelligence-host")]
fn scope_projection(
    workspace_id: &str,
    report: Option<&WorkspaceIntelligenceHostScopeReport>,
    record: ScopeRecord,
) -> WorkspaceIntelligenceScopeStatus {
    let host_state = report.map(|report| report.state().code().to_owned());
    // The typed latch phase is kept beside its code: the binding-review column below
    // is derived from the same value the `block` field carries, so the two can never
    // disagree.
    let block_phase = report.and_then(|report| report.block());
    let block = block_phase.map(|block| block.code().to_owned());
    let (projected, cursor, policy) = match &record {
        ScopeRecord::Absent => (
            ProjectedRecord {
                tier: "off",
                availability: "available",
                control_fault: None,
                degraded: false,
                generation: None,
                migration: None,
            },
            // No scope can be named, so no partition can hold a cursor for it, and the
            // saved configuration is the closed one a fresh record would carry.
            PersistedCursorReport {
                state: "absent".to_owned(),
                fault: None,
            },
            Some(project_saved_policy(&ControlPolicyView::read(None))),
        ),
        // A scope whose read was refused is unknown, not off: the same fail-closed
        // placeholder and the same availability code the unreadable observation below
        // uses, paired with the stable code the refusal named so the two causes stay
        // distinguishable. Nothing was read, so no policy is projected: the closed view
        // would report "everything off" for a scope this build could not read at all.
        ScopeRecord::Unreadable(code) => (
            ProjectedRecord {
                tier: "off",
                availability: "control_unreadable",
                control_fault: Some(code.clone()),
                degraded: false,
                generation: None,
                migration: None,
            },
            PersistedCursorReport {
                state: "unavailable".to_owned(),
                fault: Some(code.clone()),
            },
            None,
        ),
        ScopeRecord::Observed(readout) => {
            let cursor = readout.cursor.clone();
            match readout.observation.as_ref() {
                // The record exists but this read could not decode it. Its own tier is a
                // fail-closed `off` derived from an unobserved read, so it must never be
                // reported as a healthy off state; its cursor state is the readout read
                // beside it, and its policy is unknown rather than closed.
                Some(observation) => match observation.authority {
                    ControlAuthority::Unavailable { fault } => (
                        ProjectedRecord {
                            tier: "off",
                            availability: "control_unreadable",
                            control_fault: Some(fault.code().to_owned()),
                            degraded: false,
                            generation: None,
                            migration: None,
                        },
                        cursor,
                        None,
                    ),
                    ControlAuthority::NotObserved => (
                        ProjectedRecord {
                            tier: tier_code(observation.mode.tier),
                            availability: availability_code(&observation.mode),
                            control_fault: None,
                            degraded: observation.mode.is_degraded(),
                            generation: None,
                            migration: None,
                        },
                        cursor,
                        Some(project_saved_policy(&observation.policy)),
                    ),
                    ControlAuthority::Observed { generation, .. } => (
                        ProjectedRecord {
                            tier: tier_code(observation.mode.tier),
                            availability: availability_code(&observation.mode),
                            control_fault: None,
                            degraded: observation.mode.is_degraded(),
                            generation: Some(generation),
                            migration: observation
                                .migration_payload()
                                .and_then(|payload| decode_migration(payload).ok())
                                .as_ref()
                                .map(migration_report),
                        },
                        cursor,
                        Some(project_saved_policy(&observation.policy)),
                    ),
                },
                // A readout is handed back only together with the observation it was
                // read for, so this state is one no producer writes. It is answered as
                // unknown rather than as a healthy off, so it can never hide a record.
                None => (
                    ProjectedRecord {
                        tier: "off",
                        availability: "control_unreadable",
                        control_fault: Some(AppRefusal::Internal.code().to_owned()),
                        degraded: false,
                        generation: None,
                        migration: None,
                    },
                    cursor,
                    None,
                ),
            }
        }
    };
    WorkspaceIntelligenceScopeStatus {
        workspace_id: workspace_id.to_owned(),
        tier: projected.tier.to_owned(),
        availability: projected.availability.to_owned(),
        control_fault: projected.control_fault,
        degraded: projected.degraded,
        host_state,
        block,
        binding_review_required: block_phase
            == Some(WorkspaceIntelligenceHostBlock::AwaitingNewAuthority),
        migration: projected.migration,
        generation: projected.generation,
        cursor,
        policy,
    }
}

/// Stable code of one derived tier.
#[cfg(feature = "workspace-intelligence-host")]
fn tier_code(tier: WorkspaceIntelligenceTier) -> &'static str {
    match tier {
        WorkspaceIntelligenceTier::Off => "off",
        WorkspaceIntelligenceTier::Baseline => "baseline",
        WorkspaceIntelligenceTier::Intelligent => "intelligent",
    }
}

/// Stable code of one tier's usability, separate from the tier itself.
///
/// `off` is never degraded, so it always reads `available`. Everything else is decided by
/// the model reference alone: a usable capability whose configured reference does not
/// resolve is the degraded `model_ref_unresolved` case.
///
/// `ai_not_delivered` is deliberately not produced here. The host's own delivery fact is
/// constant in this tree, and folding it into a scope row would mark a `baseline`
/// workspace as undelivered even though it needs no model at all; a surface that wants to
/// report a version-level gap layers that code over the projection instead of asking the
/// facade for it.
#[cfg(feature = "workspace-intelligence-host")]
fn availability_code(mode: &DerivedMode) -> &'static str {
    if matches!(mode.tier, WorkspaceIntelligenceTier::Off) {
        return "available";
    }
    if mode.is_degraded() {
        "model_ref_unresolved"
    } else {
        "available"
    }
}

/// Whether a surface may be shown for one host state, and why not when it may not.
fn surface_availability(state: WorkspaceIntelligenceHostState) -> (bool, Option<String>) {
    match state {
        WorkspaceIntelligenceHostState::Inactive
        | WorkspaceIntelligenceHostState::Active
        | WorkspaceIntelligenceHostState::Degraded => (true, None),
        WorkspaceIntelligenceHostState::NotCompiled => {
            (false, Some("host_not_compiled".to_owned()))
        }
        WorkspaceIntelligenceHostState::Unavailable => (false, Some("host_unavailable".to_owned())),
        WorkspaceIntelligenceHostState::Draining => (false, Some("host_draining".to_owned())),
        WorkspaceIntelligenceHostState::Stopped => (false, Some("host_stopped".to_owned())),
    }
}

/// Projects one stored decision into its report.
#[cfg(feature = "workspace-intelligence-host")]
fn migration_report(decision: &MigrationDecision) -> MigrationReport {
    let mut counts = MigrationAssignmentCounts::default();
    for assignment in &decision.assignments {
        match assignment {
            Assignment::KeepShared { .. } => counts.keep_shared += 1,
            Assignment::AssignTo { .. } => counts.assign_to += 1,
            Assignment::DeferRecall { .. } => counts.defer_recall += 1,
        }
    }
    MigrationReport {
        idempotency_key: decision.idempotency_key.clone(),
        decided_at_unix_ms: decision.decided_at_unix_ms,
        assignment_counts: counts,
    }
}

/// Projects one confirmation outcome into its report.
#[cfg(all(feature = "workspace-intelligence-host", feature = "agent-runtime"))]
fn confirm_report(outcome: ConfirmOutcome) -> ConfirmReport {
    match outcome {
        ConfirmOutcome::Enabled {
            generation,
            intelligent,
        } => ConfirmReport {
            outcome: "enabled".to_owned(),
            generation: Some(generation),
            intelligent: Some(intelligent),
        },
        ConfirmOutcome::EnabledPartitionPending => ConfirmReport {
            outcome: "enabled_partition_pending".to_owned(),
            generation: None,
            intelligent: None,
        },
        ConfirmOutcome::AlreadyConfirmed => ConfirmReport {
            outcome: "already_confirmed".to_owned(),
            generation: None,
            intelligent: None,
        },
    }
}

/// Maps one enable-path refusal into the facade's vocabulary.
///
/// Exhaustive with no wildcard: a new refusal must be classified here, and nothing but a
/// stable code crosses into the facade.
#[cfg(feature = "workspace-intelligence-host")]
fn app_refusal_of(refusal: &InitialEnableRefusal) -> AppRefusal {
    match refusal {
        InitialEnableRefusal::Stopping => AppRefusal::Stopping,
        InitialEnableRefusal::AlreadyEnabled => AppRefusal::AlreadyEnabled,
        InitialEnableRefusal::ControlChanged => AppRefusal::ControlChanged,
        InitialEnableRefusal::Host(reason) => AppRefusal::Host(reason.code().to_owned()),
        InitialEnableRefusal::UnsupportedScope(scope) => AppRefusal::Host(scope.code().to_owned()),
        // Both reservation refusals are already-decided facts about the record, not a
        // storage fault.
        InitialEnableRefusal::ReserveRefused(reason) => match reason {
            ReservationRefusal::AlreadyEnabled => AppRefusal::AlreadyEnabled,
            ReservationRefusal::AuthorityChanged => AppRefusal::ControlChanged,
        },
        InitialEnableRefusal::WorkspaceNotFound => AppRefusal::WorkspaceNotFound,
        InitialEnableRefusal::UnrenderableWorktreeMainPath => {
            AppRefusal::Host("unrenderable_worktree_main_path".to_owned())
        }
        InitialEnableRefusal::AnchorChanged => AppRefusal::Host("anchor_changed".to_owned()),
        InitialEnableRefusal::ControlSchemaUnsupported => {
            AppRefusal::Host("control_schema_unsupported".to_owned())
        }
        InitialEnableRefusal::ControlPolicyUnreadable => {
            AppRefusal::Host("control_policy_unreadable".to_owned())
        }
        InitialEnableRefusal::AnchorPreparationFailed => {
            AppRefusal::Host("anchor_preparation_failed".to_owned())
        }
        InitialEnableRefusal::AnchorNamespaceBusy => {
            AppRefusal::Host("anchor_namespace_busy".to_owned())
        }
        InitialEnableRefusal::ReserveBusy => AppRefusal::Host("reserve_busy".to_owned()),
        InitialEnableRefusal::ReserveFailed => AppRefusal::Host("reserve_failed".to_owned()),
        InitialEnableRefusal::Abandoned => AppRefusal::Host("abandoned".to_owned()),
    }
}

/// Maps one confirmation refusal into the facade's vocabulary.
#[cfg(all(feature = "workspace-intelligence-host", feature = "agent-runtime"))]
fn app_refusal_of_confirm(refusal: ConfirmRefusal) -> AppRefusal {
    match refusal {
        ConfirmRefusal::Stopping => AppRefusal::Stopping,
        ConfirmRefusal::NotPrepared => AppRefusal::NotPrepared,
        ConfirmRefusal::AlreadyEnabled => AppRefusal::AlreadyEnabled,
        ConfirmRefusal::Host(code) => AppRefusal::Host(code.to_owned()),
        ConfirmRefusal::ControlChanged => AppRefusal::ControlChanged,
        ConfirmRefusal::DecisionConflict => AppRefusal::DecisionConflict,
        ConfirmRefusal::SourceChanged => AppRefusal::SourceChanged,
        ConfirmRefusal::SourceUnreadable => AppRefusal::SourceUnreadable,
        ConfirmRefusal::InvalidDecision(code) => AppRefusal::InvalidDecision(code.to_owned()),
        ConfirmRefusal::Control(code) => AppRefusal::Control(code.to_owned()),
        ConfirmRefusal::Internal => AppRefusal::Internal,
    }
}

/// Maps one entry-operation refusal into the facade's vocabulary.
///
/// Exhaustive with no wildcard, and the two causes stay distinguishable: a scope this host
/// could not name maps through the same enable-path classification the status projection
/// uses, while an entry refusal keeps the entry writer's own stable code.
#[cfg(all(feature = "workspace-intelligence-host", feature = "agent-runtime"))]
fn app_refusal_of_entry(refusal: EntryRefusal) -> AppRefusal {
    match refusal {
        EntryRefusal::Scope(scope) => app_refusal_of(&scope),
        EntryRefusal::Entry(error) => AppRefusal::Entry(error.code().to_owned()),
    }
}

/// Projects one stored row into the report a surface renders.
///
/// Only the columns a surface needs travel, and every one of them is a stored value
/// verbatim: the codes are not re-derived, the statement is not trimmed and the revision is
/// the one the delete must hand back.
#[cfg(all(feature = "workspace-intelligence-host", feature = "agent-runtime"))]
fn entry_report(stored: &StoredCognitionEntry) -> EntryReport {
    EntryReport {
        entry_id: stored.entry_id.clone(),
        kind: stored.kind.clone(),
        state: stored.state.clone(),
        revision: stored.revision,
        statement: stored.statement.clone(),
        observed_at_unix_ms: stored.observed_at_unix_ms,
    }
}

/// Projects one legacy preview into this workspace's report.
///
/// Explicit shared scopes do not exist in this phase, so attribution is a plain
/// comparison against this workspace's own normalized root. That comparison needs the
/// root to normalize, which requires it to exist right now: a root on an offline disk or
/// a workspace deleted since the row was written attributes nothing, and the report says
/// so instead of silently returning an empty list a surface would read as "no legacy
/// content".
#[cfg(all(feature = "workspace-intelligence-host", feature = "agent-runtime"))]
fn legacy_report(root: &str, preview: LegacyPreview) -> LegacyPreviewReport {
    // The preview stores each row's *normalized* workspace, so both sides must be
    // normalized the same way. A row the preview itself could not normalize already
    // travels in `unattributed`.
    let normalized_root =
        openbitfun_services_core::workspace_identity::normalize_local_workspace_root_for_stable_id(
            Path::new(root),
        )
        .ok();
    let attributed = preview
        .attributed
        .into_iter()
        .filter(|candidate: &AttributedCandidate| {
            normalized_root
                .as_deref()
                .is_some_and(|root| root == candidate.normalized_workspace)
        })
        .map(|candidate| LegacyAttributedRow {
            thread_id: candidate.thread_id,
            source_updated_at: candidate.source_updated_at,
            content_hash: candidate.content_hash,
        })
        .collect();
    let unattributed = preview
        .unattributed
        .into_iter()
        .map(|item: UnattributedItem| LegacyUnattributedRow {
            kind: unattributed_kind_code(item.kind).to_owned(),
            key: item.key,
            reason: unattributed_reason_code(item.reason).to_owned(),
        })
        .collect();
    let mut diagnostics: Vec<String> = preview
        .diagnostics
        .into_iter()
        .map(|diagnostic: PreviewDiagnostic| diagnostic.as_str().to_owned())
        .collect();
    if normalized_root.is_none() {
        // Not a preview diagnostic: the source itself was read fine. This is a fact about
        // the *workspace root* the attribution needed, and it is appended so an empty
        // `attributed` list is never mistaken for "this workspace has no legacy content".
        diagnostics.push(WORKSPACE_ROOT_UNRESOLVABLE.to_owned());
    }
    LegacyPreviewReport {
        fingerprint: fingerprint_dto(&preview.source),
        attributed,
        unattributed,
        diagnostics,
    }
}

/// Stable code of a workspace root the attribution could not normalize.
#[cfg(all(feature = "workspace-intelligence-host", feature = "agent-runtime"))]
const WORKSPACE_ROOT_UNRESOLVABLE: &str = "workspace_root_unresolvable";

/// Stable code of one unattributed item's legacy layer.
#[cfg(all(feature = "workspace-intelligence-host", feature = "agent-runtime"))]
fn unattributed_kind_code(kind: UnattributedKind) -> &'static str {
    match kind {
        UnattributedKind::LegacyRow => "legacy_row",
        UnattributedKind::AdHocNote => "ad_hoc_note",
    }
}

/// Stable code of why one item stayed unattributed.
#[cfg(all(feature = "workspace-intelligence-host", feature = "agent-runtime"))]
fn unattributed_reason_code(reason: UnattributedReason) -> &'static str {
    match reason {
        UnattributedReason::UnnormalizablePath => "unnormalizable_path",
        UnattributedReason::NoWorkspaceField => "no_workspace_field",
    }
}

/// Projects one read fingerprint into its transport shape.
#[cfg(all(feature = "workspace-intelligence-host", feature = "agent-runtime"))]
fn fingerprint_dto(fingerprint: &LegacySourceFingerprint) -> FingerprintDto {
    FingerprintDto {
        row_count: fingerprint.row_count,
        rows_digest: fingerprint.rows_digest.clone(),
        schema_shape: fingerprint.schema_shape.clone(),
        derived_tree_hash: fingerprint.derived_tree_hash.clone(),
        notes_tree_hash: fingerprint.notes_tree_hash.clone(),
        db_present: fingerprint.db_present,
    }
}

impl MigrationDecisionInput {
    /// Turns one submitted decision into the decision the host re-validates.
    ///
    /// The shape is checked here so a malformed submission never reaches the host, and
    /// the host checks it again because nothing a caller sends is trusted for a write. An
    /// `assign_to` assignment without a target workspace is deliberately kept as an empty
    /// workspace, which the shared validation refuses as `blank_workspace`, so the two
    /// layers cannot disagree about that case.
    #[cfg_attr(
        not(all(feature = "workspace-intelligence-host", feature = "agent-runtime")),
        allow(
            dead_code,
            reason = "consumed by the confirmation, which requires the host and agent-runtime"
        )
    )]
    fn into_decision(self) -> Result<MigrationDecision, AppRefusal> {
        let mut assignments = Vec::with_capacity(self.assignments.len());
        for assignment in self.assignments {
            let key = assignment.key;
            let parsed = match assignment.kind.as_str() {
                "keep_shared" => Assignment::KeepShared { key },
                "assign_to" => Assignment::AssignTo {
                    key,
                    workspace: assignment.workspace.unwrap_or_default(),
                },
                "defer_recall" => Assignment::DeferRecall { key },
                _ => {
                    return Err(AppRefusal::InvalidDecision(
                        "unknown_assignment_kind".to_owned(),
                    ))
                }
            };
            assignments.push(parsed);
        }
        let decision = MigrationDecision {
            idempotency_key: self.idempotency_key,
            decided_at_unix_ms: self.decided_at_unix_ms,
            source: MigrationSourceFingerprint {
                row_count: self.source.row_count,
                rows_digest: self.source.rows_digest,
                schema_shape: self.source.schema_shape,
                derived_tree_hash: self.source.derived_tree_hash,
                notes_tree_hash: self.source.notes_tree_hash,
                db_present: self.source.db_present,
            },
            assignments,
        };
        validate_migration(&decision)
            .map_err(|error| AppRefusal::InvalidDecision(error.as_str().to_owned()))?;
        Ok(decision)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fingerprint() -> FingerprintDto {
        FingerprintDto {
            row_count: 3,
            rows_digest: "rows".to_owned(),
            schema_shape: "thread_id,workspace_path".to_owned(),
            derived_tree_hash: "derived".to_owned(),
            notes_tree_hash: "notes".to_owned(),
            db_present: true,
        }
    }

    fn input(kind: &str) -> MigrationDecisionInput {
        MigrationDecisionInput {
            idempotency_key: "decision-1".to_owned(),
            decided_at_unix_ms: 1_700_000_000_000,
            source: fingerprint(),
            assignments: vec![
                AssignmentInput {
                    kind: "keep_shared".to_owned(),
                    key: "thread-1".to_owned(),
                    workspace: None,
                },
                AssignmentInput {
                    kind: kind.to_owned(),
                    key: "thread-2".to_owned(),
                    workspace: Some("workspace-2".to_owned()),
                },
            ],
        }
    }

    #[test]
    fn the_status_report_is_camel_case_and_carries_only_codes() {
        let status = WorkspaceIntelligenceAppStatus {
            host_state: "active".to_owned(),
            reason: None,
            surface_available: true,
            unavailability: None,
            scopes: vec![WorkspaceIntelligenceScopeStatus {
                workspace_id: "workspace-1".to_owned(),
                tier: "baseline".to_owned(),
                availability: "available".to_owned(),
                control_fault: None,
                degraded: false,
                host_state: Some("active".to_owned()),
                block: None,
                binding_review_required: false,
                migration: Some(MigrationReport {
                    idempotency_key: "decision-1".to_owned(),
                    decided_at_unix_ms: 7,
                    assignment_counts: MigrationAssignmentCounts {
                        keep_shared: 1,
                        assign_to: 2,
                        defer_recall: 3,
                    },
                }),
                generation: Some(2),
                cursor: PersistedCursorReport {
                    state: "persisted".to_owned(),
                    fault: None,
                },
                policy: Some(SavedPolicyReport {
                    present: true,
                    domains: vec![
                        DomainPolicyReport {
                            domain: "memory".to_owned(),
                            state: "active".to_owned(),
                            autonomy: Some("low_risk_auto".to_owned()),
                            fault: None,
                        },
                        DomainPolicyReport {
                            domain: "cron".to_owned(),
                            state: "off".to_owned(),
                            autonomy: None,
                            fault: None,
                        },
                        DomainPolicyReport {
                            domain: "collaboration".to_owned(),
                            state: "unreadable".to_owned(),
                            autonomy: None,
                            fault: Some("autonomy_unknown".to_owned()),
                        },
                    ],
                    approval: ApprovalPolicyReport {
                        mode: "auto_timeout".to_owned(),
                        fault: None,
                    },
                }),
            }],
            profiles: p3_profile_declarations(RuntimeDeployment::Embedded),
        };
        let json = serde_json::to_string(&status).expect("status must serialize");
        assert!(json.contains("\"hostState\":\"active\""), "{json}");
        assert!(json.contains("\"surfaceAvailable\":true"), "{json}");
        assert!(json.contains("\"bindingReviewRequired\":false"), "{json}");
        assert!(json.contains("\"controlFault\":null"), "{json}");
        assert!(json.contains("\"assignmentCounts\":{"), "{json}");
        assert!(json.contains("\"keepShared\":1"), "{json}");
        assert!(json.contains("\"generation\":2"), "{json}");
        // The two read-only readouts of the row are codes and states on the wire, in
        // camel case, and the approval mode travels without its stored timeout.
        assert!(
            json.contains("\"cursor\":{\"state\":\"persisted\",\"fault\":null}"),
            "{json}"
        );
        assert!(
            json.contains(
                "\"policy\":{\"present\":true,\"domains\":[\
                 {\"domain\":\"memory\",\"state\":\"active\",\"autonomy\":\"low_risk_auto\",\"fault\":null},\
                 {\"domain\":\"cron\",\"state\":\"off\",\"autonomy\":null,\"fault\":null},\
                 {\"domain\":\"collaboration\",\"state\":\"unreadable\",\"autonomy\":null,\
                 \"fault\":\"autonomy_unknown\"}],\
                 \"approval\":{\"mode\":\"auto_timeout\",\"fault\":null}}"
            ),
            "{json}"
        );
        // The three-profile declaration rides along in every status, in declaration
        // order, even though this row is not blocked.
        assert!(
            json.contains(
                "\"profiles\":[{\"profile\":\"desktop\",\"wiring\":{\"supported\":true}},\
                 {\"profile\":\"cli\",\"wiring\":{\"supported\":true}},\
                 {\"profile\":\"server\",\"wiring\":{\"supported\":true}}]"
            ),
            "{json}"
        );
        // Nothing storage-shaped may leak into a payload a surface renders: no lease, no
        // token, no redacted host marker and no Windows path separator.
        for forbidden in ["lease", "token", "hostMarker", "\\\\"] {
            assert!(!json.contains(forbidden), "{forbidden} in {json}");
        }
    }

    #[test]
    fn a_refusal_renders_as_its_code_and_never_as_content() {
        assert_eq!(AppRefusal::Stopping.code(), "stopping");
        assert_eq!(AppRefusal::NotPrepared.code(), "not_prepared");
        assert_eq!(AppRefusal::AlreadyEnabled.code(), "already_enabled");
        assert_eq!(
            AppRefusal::Host("anchor_changed".to_owned()).code(),
            "anchor_changed"
        );
        assert_eq!(AppRefusal::ControlChanged.code(), "control_changed");
        assert_eq!(AppRefusal::DecisionConflict.code(), "decision_conflict");
        assert_eq!(AppRefusal::SourceChanged.code(), "source_changed");
        assert_eq!(AppRefusal::SourceUnreadable.code(), "source_unreadable");
        assert_eq!(
            AppRefusal::InvalidDecision("blank_key".to_owned()).code(),
            "blank_key"
        );
        assert_eq!(AppRefusal::Control("storage".to_owned()).code(), "storage");
        assert_eq!(
            AppRefusal::Entry("revision_conflict".to_owned()).code(),
            "revision_conflict"
        );
        assert_eq!(AppRefusal::StaleGeneration.code(), "stale_generation");
        assert_eq!(AppRefusal::WorkspaceNotFound.code(), "workspace_not_found");
        assert_eq!(AppRefusal::Internal.code(), "internal");
        assert_eq!(
            format!("{}", AppRefusal::Host("reserve_busy".to_owned())),
            "reserve_busy"
        );
    }

    #[test]
    fn a_submitted_decision_round_trips_into_the_validated_decision() {
        let decision = input("assign_to")
            .into_decision()
            .expect("a well formed decision must pass");
        assert_eq!(decision.idempotency_key, "decision-1");
        assert_eq!(decision.decided_at_unix_ms, 1_700_000_000_000);
        assert_eq!(decision.source.row_count, 3);
        assert!(decision.source.db_present);
        assert_eq!(decision.assignments.len(), 2);
        assert_eq!(decision.assignments[0].kind_code(), "keep_shared");
        assert_eq!(decision.assignments[1].kind_code(), "assign_to");
        assert_eq!(decision.assignments[1].key(), "thread-2");
    }

    #[test]
    fn a_submitted_decision_refuses_an_unknown_kind_and_a_blank_workspace() {
        let unknown = input("retire_everything")
            .into_decision()
            .expect_err("an unknown kind must be refused");
        assert_eq!(
            unknown,
            AppRefusal::InvalidDecision("unknown_assignment_kind".to_owned())
        );
        let mut blank = input("assign_to");
        blank.assignments[1].workspace = None;
        let blank = blank
            .into_decision()
            .expect_err("an assign_to without a workspace must be refused");
        assert_eq!(blank.code(), "blank_workspace");
    }

    #[test]
    fn a_fingerprint_payload_survives_a_json_round_trip() {
        let json = serde_json::to_string(&fingerprint()).expect("fingerprint must serialize");
        assert!(json.contains("\"rowCount\":3"), "{json}");
        assert!(json.contains("\"dbPresent\":true"), "{json}");
        let decoded: FingerprintDto =
            serde_json::from_str(&json).expect("fingerprint must deserialize");
        assert_eq!(decoded, fingerprint());
    }

    #[test]
    fn the_confirmation_and_disable_reports_carry_codes_not_payloads() {
        let enabled = ConfirmReport {
            outcome: "enabled".to_owned(),
            generation: Some(3),
            intelligent: Some(false),
        };
        let json = serde_json::to_string(&enabled).expect("report must serialize");
        assert_eq!(
            json,
            r#"{"outcome":"enabled","generation":3,"intelligent":false}"#
        );
        let pending = serde_json::to_string(&ConfirmReport {
            outcome: "enabled_partition_pending".to_owned(),
            generation: None,
            intelligent: None,
        })
        .expect("report must serialize");
        assert_eq!(
            pending,
            r#"{"outcome":"enabled_partition_pending","generation":null,"intelligent":null}"#
        );
        let disabled = serde_json::to_string(&DisableReport {
            generation: 4,
            changed: true,
        })
        .expect("report must serialize");
        assert_eq!(disabled, r#"{"generation":4,"changed":true}"#);
    }

    #[test]
    fn the_host_state_decides_whether_the_surface_is_available() {
        use WorkspaceIntelligenceHostState as State;
        for state in [State::Inactive, State::Active, State::Degraded] {
            assert_eq!(surface_availability(state), (true, None), "{state:?}");
        }
        assert_eq!(
            surface_availability(State::NotCompiled),
            (false, Some("host_not_compiled".to_owned()))
        );
        assert_eq!(
            surface_availability(State::Unavailable),
            (false, Some("host_unavailable".to_owned()))
        );
        assert_eq!(
            surface_availability(State::Draining),
            (false, Some("host_draining".to_owned()))
        );
        assert_eq!(
            surface_availability(State::Stopped),
            (false, Some("host_stopped".to_owned()))
        );
    }

    #[test]
    fn a_listed_entry_carries_the_statement_and_no_other_column() {
        let entry = EntryReport {
            entry_id: "0d7f1a52-6b93-8c41-a7e5-2f4b9c1d6e83".to_owned(),
            kind: "goal".to_owned(),
            state: "withdrawn".to_owned(),
            revision: 2,
            statement: "ship the scoped read".to_owned(),
            observed_at_unix_ms: 1_700_000_000_000,
        };
        let json = serde_json::to_string(&entry).expect("the report must serialize");
        assert_eq!(
            json,
            r#"{"entryId":"0d7f1a52-6b93-8c41-a7e5-2f4b9c1d6e83","kind":"goal","#.to_owned()
                + r#""state":"withdrawn","revision":2,"statement":"ship the scoped read","#
                + r#""observedAtUnixMs":1700000000000}"#
        );
        // Nothing storage-shaped travels with a listable entry: no partition, no visibility
        // or authority column, no digest and no Windows path separator.
        for forbidden in ["partition", "visibility", "authority", "digest", "\\\\"] {
            assert!(!json.contains(forbidden), "{forbidden} in {json}");
        }
    }

    #[cfg(feature = "workspace-intelligence-host")]
    #[test]
    fn the_tier_and_the_availability_are_two_columns() {
        use super::super::mode::{derive_mode, CapabilityDelivery, ModeFacts};
        use super::super::mode::WorkspaceModelRef;

        let reference = WorkspaceModelRef::parse("model-1").expect("test reference");
        // Off never carries a model reference and is never degraded, whatever the
        // delivery fact says.
        let off = derive_mode(
            ModeFacts {
                enabled: None,
                model_ref: None,
                delivery: CapabilityDelivery::Unavailable,
            },
            |_| unreachable!("off must never resolve a model"),
        );
        assert_eq!(tier_code(off.tier), "off");
        assert_eq!(availability_code(&off), "available");
        assert!(!off.is_degraded());

        let baseline = derive_mode(
            ModeFacts {
                enabled: Some(true),
                model_ref: None,
                delivery: CapabilityDelivery::Delivered,
            },
            |_| unreachable!("baseline must never resolve a model"),
        );
        assert_eq!(tier_code(baseline.tier), "baseline");
        assert_eq!(availability_code(&baseline), "available");

        let intelligent = derive_mode(
            ModeFacts {
                enabled: Some(true),
                model_ref: Some(reference),
                delivery: CapabilityDelivery::Delivered,
            },
            |_| super::super::mode::WorkspaceModelResolution::Unresolvable,
        );
        assert_eq!(tier_code(intelligent.tier), "intelligent");
        assert_eq!(availability_code(&intelligent), "model_ref_unresolved");
        assert!(intelligent.is_degraded());
    }

    /// A scope whose own read is refused reports that refusal's code in `control_fault`.
    ///
    /// The projection used to collapse every refused read into "unreadable" with no fault
    /// at all, which made a scope this host could not even name look exactly like a record
    /// this build cannot decode. Both still read `control_unreadable`, because the
    /// workspace may well be enabled; the fault column is what keeps them apart.
    #[cfg(all(feature = "workspace-intelligence-host", feature = "test-support"))]
    #[tokio::test]
    async fn a_refused_scope_read_carries_its_code_in_the_fault_column() {
        use openbitfun_services_core::runtime_ownership::RuntimeDeployment;
        use openbitfun_services_core::workspace_intelligence_host_anchor::HOST_ANCHOR_FILE_NAME;

        use super::super::host::WorkspaceIntelligenceHost;
        use super::super::host_fixture::{
            disable_workspace, seed_local_workspace, test_path_manager,
        };
        use super::super::policy::CONTROL_SCHEMA_VERSION;
        use super::super::WorkspaceIntelligenceHostSurface;

        const WORKSPACE_ID: &str = "workspace-app";

        /// One isolated user root with one catalogued workspace and one OFF record.
        ///
        /// OFF on purpose: only an enabled scope keeps a standby worker, and no pass may
        /// replace the enumeration the assertions below depend on.
        async fn off_scope(
            workspace_id: &str,
        ) -> (
            tempfile::TempDir,
            std::sync::Arc<crate::infrastructure::PathManager>,
        ) {
            let temp = tempfile::tempdir().expect("temporary root");
            let paths = test_path_manager(&temp.path().join("user"));
            seed_local_workspace(&paths, workspace_id, &temp.path().join("workspace"))
                .await
                .expect("seed one local workspace");
            disable_workspace(&paths, workspace_id, None)
                .await
                .expect("seed one off record");
            (temp, paths)
        }

        // (a) The anchor document cannot be read any more. The record itself is intact,
        // but this host can no longer name the scope it belongs to.
        let (temp, paths) = off_scope(WORKSPACE_ID).await;
        let host = WorkspaceIntelligenceHost::bootstrap(
            std::sync::Arc::clone(&paths),
            None,
            WorkspaceIntelligenceHostSurface::Desktop,
            RuntimeDeployment::Embedded,
        )
        .await;
        let anchor = paths.workspace_intelligence_dir().join(HOST_ANCHOR_FILE_NAME);
        assert!(anchor.exists(), "the fixture minted one anchor");
        std::fs::write(&anchor, b"not an anchor").expect("break the anchor document");
        let status = host.app().status().await;
        let row = status
            .scopes
            .iter()
            .find(|row| row.workspace_id == WORKSPACE_ID)
            .expect("the pass enumerated the scope before the anchor broke");
        assert_eq!(row.availability, "control_unreadable");
        assert_eq!(row.tier, "off", "off stays the fail-closed placeholder");
        let unreadable_scope = row
            .control_fault
            .clone()
            .expect("a refused scope read names its code");
        assert_eq!(unreadable_scope, "anchor_unreadable");
        drop(temp);

        // (b) A record this build cannot decode: the same availability, another code.
        let (temp, paths) = off_scope(WORKSPACE_ID).await;
        let record_path = {
            let mut files: Vec<std::path::PathBuf> =
                std::fs::read_dir(paths.workspace_intelligence_control_dir())
                    .expect("the control directory must exist")
                    .map(|entry| entry.expect("readable entry").path())
                    .filter(|path| {
                        path.extension().and_then(|value| value.to_str()) == Some("json")
                    })
                    .collect();
            files.sort();
            assert_eq!(files.len(), 1, "the fixture holds exactly one control record");
            files.pop().expect("one record")
        };
        let mut document: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&record_path).expect("read the record"))
                .expect("the record is JSON");
        document["schema_version"] = serde_json::json!(CONTROL_SCHEMA_VERSION + 1);
        std::fs::write(
            &record_path,
            serde_json::to_vec(&document).expect("encode the record"),
        )
        .expect("rewrite the record");
        let host = WorkspaceIntelligenceHost::bootstrap(
            std::sync::Arc::clone(&paths),
            None,
            WorkspaceIntelligenceHostSurface::Desktop,
            RuntimeDeployment::Embedded,
        )
        .await;
        let status = host.app().status().await;
        let row = status
            .scopes
            .iter()
            .find(|row| row.workspace_id == WORKSPACE_ID)
            .expect("the pass reports the workspace of an unreadable record");
        assert_eq!(row.availability, "control_unreadable");
        let unreadable_record = row
            .control_fault
            .clone()
            .expect("a corrupt record names its fault");
        assert_eq!(unreadable_record, "schema_version_unsupported");
        assert_ne!(
            unreadable_scope, unreadable_record,
            "a refused scope read and a corrupt record must stay distinguishable"
        );
        drop(temp);
    }
}
