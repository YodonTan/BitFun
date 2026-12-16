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
use super::host::WorkspaceIntelligenceHostUnsupportedScope;
#[cfg(all(feature = "workspace-intelligence-host", feature = "agent-runtime"))]
use super::host::{EntryRefusal, ExclusivePassRefusal, HOST_STOPPING_CODE};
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
    /// The workspace model this scope binds right now, when it binds one.
    ///
    /// `None` means no model is in force: an `off` or `baseline` tier consumes no reference,
    /// and neither does an unreadable record. It is never a fallback value and never a default
    /// slot - the row reports the reference the derived mode consumed, or nothing.
    ///
    /// The key is omitted from the wire while no model is in force, so a surface reads presence
    /// to mean "a model is bound" and never has to tell `null` from absent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<WorkspaceModelBindingView>,
}

/// The workspace model one scope binds, as a surface renders it.
///
/// It carries the id and the library's display name and nothing else: no credential, no
/// endpoint, no provider key and no stored payload. A surface that had to reach configuration
/// to render a model row would be reading the provider secrets this type deliberately cannot
/// hold.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceModelBindingView {
    /// Model id the control record binds, verbatim.
    pub model_id: String,
    /// Display name the library carries for that id, when it carries one.
    ///
    /// `None` means the library could not be read, the id no longer resolves, or it stores no
    /// name for it. It is never guessed from the id and never a default label.
    pub model_name: Option<String>,
}

/// One selectable entry of the workspace model library, as a picker renders it.
///
/// It carries the id, the display name and whether the library has the model switched on, and
/// nothing else: no credential, no endpoint, no provider key and no stored payload. A surface that
/// had to reach configuration to render a model list would be reading the provider secrets this
/// type deliberately cannot hold.
///
/// A disabled entry is listed too, because a surface shows it as unavailable rather than hiding
/// it; a duplicate id is listed twice, because the library stores two entries and only the bind
/// refuses the ambiguity. The order is the library's own.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceModelOptionView {
    /// The stored model id, verbatim.
    pub model_id: String,
    /// The display name the library stores for it, verbatim. A blank name stays blank: it is
    /// never derived from the id and never defaulted.
    pub display_name: String,
    /// Whether the library has this model switched on.
    pub enabled: bool,
}

/// What one workspace model selection call produced.
///
/// Codes only, plus the reference the record now names and the display name the library gives
/// it: no path, no scope string, no credential and no stored payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceModelSelectionReport {
    /// `bound`, `cleared`, `nothing_selected`, `selection_unresolvable`,
    /// `blank_model_reference`, `scope_busy`, or one existing control code
    /// (`control_generation_conflict`, `control_unavailable`, a store fault).
    pub code: String,
    /// The reference the control record now names, when it names one.
    ///
    /// It is the stored value verbatim. Whether that reference is in force is the status
    /// projection's answer (a switched-off scope consumes none), not this field's.
    pub model_ref: Option<String>,
    /// Display name the library carries for `model_ref`, when it carries one.
    pub model_name: Option<String>,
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

/// What one store answered to a learning-progress rescan, as a surface renders it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RescanStoreReport {
    /// `reset`, `already_reset`, `refused` or `not_attempted`.
    pub state: String,
    /// The store's own code: `reset`, `already_reset`, or the refusal it answered.
    pub code: String,
    /// The revision the store ended at, when it reported one that names a document.
    pub revision: Option<u64>,
}

/// What one learning-progress rescan settled.
///
/// It is codes and revisions only: no path, no scope string, no stored answer, no rule text, no
/// candidate id. A surface that could not render this could not report what a rescan did, and one
/// that received more would be receiving content it must never hold.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RescanReport {
    /// Overall code: `reset`, `already_reset`, `partial_reset(<store code>)`, or the refusal that
    /// stopped the call before either store was touched (`scope_busy`, `scope_not_intelligent`, a
    /// resolver code, `control_unavailable`).
    pub code: String,
    /// What the rules sidecar answered.
    pub sidecar: RescanStoreReport,
    /// What the answer store answered.
    pub answers: RescanStoreReport,
}

/// The code a rescan answers for a workspace this host does not govern because it lives elsewhere.
///
/// The catalogue names the class `remote_scope`; a rescan reports it as
/// `remote_workspace_unsupported`, because that is the fact a surface renders: this build cannot
/// rescan a remote workspace, and it must never quietly rescan the local stores instead.
pub const REMOTE_WORKSPACE_UNSUPPORTED_CODE: &str = "remote_workspace_unsupported";

/// Stable codes of one workspace model selection call.
///
/// They are the answer of [`WorkspaceIntelligenceApp::set_workspace_model`] and
/// [`WorkspaceIntelligenceApp::clear_workspace_model`] beside the existing control codes
/// (`control_generation_conflict`, `control_unavailable`, a store fault) and the admission's own
/// (`scope_busy`, [`REMOTE_WORKSPACE_UNSUPPORTED_CODE`]).
pub const MODEL_SELECTION_BOUND_CODE: &str = "bound";
/// The reference was removed; the switch, the policy and the decision were not touched.
pub const MODEL_SELECTION_CLEARED_CODE: &str = "cleared";
/// Nothing was bound, so nothing was removed and no record was rewritten.
pub const MODEL_SELECTION_NOTHING_SELECTED_CODE: &str = "nothing_selected";
/// The id does not name one usable model in this build's library, so it was not stored.
pub const MODEL_SELECTION_UNRESOLVABLE_CODE: &str = "selection_unresolvable";
/// The submitted id was empty or blank; the control layer's own refusal is this same code.
pub const MODEL_SELECTION_BLANK_CODE: &str = "blank_model_reference";

/// The model library could not be read at all, so no selection or listing could be answered.
///
/// It is deliberately not an empty list: "this build stores no model" and "this build cannot read
/// its configuration right now" are different facts, and a surface that saw an empty list for the
/// second would offer nothing to pick from while a model is in fact configured.
pub const MODEL_LIBRARY_UNAVAILABLE_CODE: &str = "model_library_unavailable";

/// The `bound`, `cleared` and `refused` answers exist for the two selection entries, which are
/// `agent-runtime` machinery: a host-only build has no writer that could construct one, so the
/// constructors are gated with their callers instead of warning as dead code. The type itself is
/// ungated, because a surface names it in its own response shape.
#[cfg(all(feature = "workspace-intelligence-host", feature = "agent-runtime"))]
impl WorkspaceModelSelectionReport {
    /// A call that stored the reference, with the display name the library gave it.
    fn bound(model_ref: String, model_name: Option<String>) -> Self {
        Self {
            code: MODEL_SELECTION_BOUND_CODE.to_owned(),
            model_ref: Some(model_ref),
            model_name,
        }
    }

    /// A call that removed the reference.
    fn cleared() -> Self {
        Self {
            code: MODEL_SELECTION_CLEARED_CODE.to_owned(),
            model_ref: None,
            model_name: None,
        }
    }

    /// A call that wrote nothing, answered with its own code.
    fn refused(code: &str) -> Self {
        Self {
            code: code.to_owned(),
            model_ref: None,
            model_name: None,
        }
    }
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

#[cfg(all(feature = "workspace-intelligence-host", feature = "agent-runtime"))]
impl RescanReport {
    /// The surface rendering of one core rescan report.
    ///
    /// Every code is carried verbatim: this mapping classifies nothing and invents nothing, so
    /// a surface that sees `partial_reset(checkpoint_mismatch)` or `scope_busy` is seeing the
    /// code the store or the entry itself answered.
    fn of(report: super::rescan::RescanReport) -> Self {
        Self {
            code: report.code,
            sidecar: rescan_store_report(report.sidecar),
            answers: rescan_store_report(report.answers),
        }
    }
}

#[cfg(all(feature = "workspace-intelligence-host", feature = "agent-runtime"))]
fn rescan_store_report(outcome: super::rescan::RescanStoreOutcome) -> RescanStoreReport {
    RescanStoreReport {
        state: outcome.state.code().to_owned(),
        code: outcome.code,
        revision: outcome.revision,
    }
}

/// The facade's refusal for a workspace its own catalogue does not govern.
///
/// The remote class is renamed to [`REMOTE_WORKSPACE_UNSUPPORTED_CODE`], because "this build cannot
/// rescan a remote workspace" is the fact a surface renders; every other refusal keeps the code its
/// own decision already names.
///
/// It is the one mapping of that refusal: a rescan, an explicit scan, a candidate listing and a
/// candidate decision all answer it, so a surface cannot see one entry fall back to local storage
/// while another refuses.
#[cfg(all(feature = "workspace-intelligence-host", feature = "agent-runtime"))]
fn rescan_scope_refusal(refusal: &InitialEnableRefusal) -> AppRefusal {
    match refusal {
        InitialEnableRefusal::UnsupportedScope(
            WorkspaceIntelligenceHostUnsupportedScope::RemoteScope,
        ) => AppRefusal::Host(REMOTE_WORKSPACE_UNSUPPORTED_CODE.to_owned()),
        other => app_refusal_of(other),
    }
}

/// The picker's projection of one already loaded model library.
///
/// It classifies nothing: every stored entry becomes one row in the library's own order, because
/// the fact a surface renders is what is configured, not what this build would currently accept.
/// An unreadable library is the one refusal, and it is not the empty list.
#[cfg(all(feature = "workspace-intelligence-host", feature = "agent-runtime"))]
fn workspace_model_options(
    library: Option<&crate::service::config::types::AIConfig>,
) -> Result<Vec<WorkspaceModelOptionView>, AppRefusal> {
    let library = library.ok_or_else(|| {
        AppRefusal::Host(MODEL_LIBRARY_UNAVAILABLE_CODE.to_owned())
    })?;
    Ok(library
        .models
        .iter()
        .map(|model| WorkspaceModelOptionView {
            model_id: model.id.clone(),
            display_name: model.name.clone(),
            enabled: model.enabled,
        })
        .collect())
}

/// What one explicit rules scan did.
///
/// It is codes and counters only: no prompt text, no answer text, no rule text, no candidate id and
/// no path. Every counter is the pass's own count carried verbatim, so a surface that shows
/// "candidates: 0" next to `no_candidates` is showing what the pass decided, not a re-derivation of
/// it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ScanReport {
    /// Overall code: `generated`, `no_candidates`, `no_input`, `no_learnable_input`,
    /// `scan_deferred`, `model_unresolvable`, `scope_busy`, `scope_not_intelligent`,
    /// `invalid_reply`, `store_refused`, a generator code, a resolver code.
    ///
    /// The three "nothing was sent" codes are deliberately distinct: `no_input` says the scope holds
    /// nothing to read, `no_learnable_input` says it was read and this build will not learn from it,
    /// and `scan_deferred` says what is left could not be taken this pass and nothing was settled.
    ///
    /// When a pass sends nothing they are answered in that order of what a user can act on. A reason
    /// one Session answered for itself comes first, then `scan_deferred` for a page that admitted
    /// input the pass could not take (that material is learnable - the pass ran out of room), then
    /// `no_learnable_input` for pages read and refused whole (including items excluded for their own
    /// length), then `scan_deferred` again when nothing was read and Sessions were left unread, and
    /// `no_input` only when nothing was read and nothing was left behind.
    ///
    /// A page that was read whole and refused whole settles on its own, so `no_learnable_input` is
    /// answered once for such an interval and a later pass has nothing left to read there.
    pub code: String,
    /// The explicit model reference the pass ran under, when it got that far.
    pub model_id: Option<String>,
    /// Sessions the pass listed, before any window or batch bound.
    ///
    /// It is the eligible total, not the number of Sessions one pass walks: a scope wider than one
    /// pass answers how much there was to look at, and [`Self::sessions_pending`] says how much of it
    /// stayed for later.
    pub sessions_listed: usize,
    /// Sessions whose covered interval this pass accepted.
    ///
    /// An interval that was read whole and refused whole is accepted without a generation behind it,
    /// so a deterministically refused Session is counted here exactly once and is not offered again.
    pub sessions_scanned: usize,
    /// Sessions whose interval read produced a page.
    ///
    /// A page is read even when every row of it is refused or excluded, which is what this counter is
    /// for. It differs from [`Self::sessions_scanned`] when the page could not be settled: a bound, a
    /// hole, a record the source could not prove or an unlearnable answer leaves that Session pending,
    /// and [`Self::code`] names why.
    pub sessions_read: usize,
    /// Prompt items the pages admitted.
    pub prompts_examined: usize,
    /// Answer items the shards admitted.
    pub answers_examined: usize,
    /// Prompt items the batch sent.
    pub prompts_sent: usize,
    /// Answer items the batch sent.
    pub answers_sent: usize,
    /// Prompt items excluded whole for their own length.
    pub prompts_excluded: usize,
    /// Turn-level admission refusals over the pages the pass read.
    ///
    /// An overlong item is not here: it is [`Self::prompts_excluded`], the terminal state of its own
    /// layer. [`Self::rejection_counts`] splits this number by reason.
    pub prompts_rejected: usize,
    /// Items admitted although their message carried no provenance record at all.
    ///
    /// Informational: a missing record is admitted by decision, so this counts how much learned
    /// material came from a row nothing attested.
    pub admitted_unattested: usize,
    /// [`Self::prompts_rejected`] split by reason, in the pass's declared code order.
    pub rejection_counts: Vec<RejectionCountView>,
    /// Answer items the answer store classified as unsendable, excluded whole.
    pub answers_excluded: usize,
    /// Candidates the reply yielded, held as pending proposals.
    pub candidates: usize,
    /// Sessions whose cursors advanced.
    ///
    /// It counts the Sessions settled through an acceptance, whether a generation stood behind that
    /// acceptance or the interval was refused whole and needed none.
    pub sessions_settled: usize,
    /// Sessions this pass did not settle and could not finish.
    ///
    /// It is the Sessions the walk never reached - outside its window or behind a full batch - plus
    /// the ones a bound, a hole, an unlearnable answer or a source fault left pending. A Session with
    /// nothing left to read is **not** here: it is caught up, and counting it would make a drained
    /// scope look stalled for as long as it stays quiet. A per-Session source fault no longer ends the
    /// pass: that Session is isolated, counted here and named in [`Self::sessions_inconsistent`] and
    /// [`Self::source_codes`], so a fault reads as work left for the next pass rather than as absence.
    pub sessions_pending: usize,
    /// Sessions this pass walked whose own storage genuinely holds no turn.
    ///
    /// The "idle, not broken" answer: such a Session has no turn on disk at all. A Session whose
    /// turn storage cannot be read is counted in [`Self::sessions_inconsistent`] instead, and a pass
    /// with nothing else to answer names that fault rather than `no_input`.
    pub sessions_without_turns: usize,
    /// Sessions whose own source could not be read: an inconsistent turn set or an unreadable record.
    ///
    /// Such a Session is diagnosed and never settled, and the Sessions beside it are still read.
    pub sessions_inconsistent: usize,
    /// The stable codes those per-Session source faults answered, in the order they were seen.
    pub source_codes: Vec<String>,
    /// Frozen bounds the pass gave back because it ended without an accepted batch.
    pub released: usize,
    /// The store's own code when a release could not be performed.
    pub release_code: Option<String>,
    /// The classification's own code when it could not be performed; the pass still settled.
    pub dedup_code: Option<String>,
    /// The refusing store's own code, when a store refused.
    pub store_code: Option<String>,
}

/// One rejection code and its count, as a surface renders it.
///
/// The code comes from the eligibility projection's closed set and the count is the pass's own: no
/// text, no message id and no session id, so a report can be shown without exposing what was read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RejectionCountView {
    /// The stable rejection code.
    pub code: String,
    /// How many turns the pass refused with that code.
    pub count: usize,
}

/// One rule candidate as a surface renders it.
///
/// It carries the statement a human decides about plus the facts that say where the statement came
/// from and what has happened to it since: the model that produced it, the control generation it was
/// recorded under, the file revision a decision settled it at, the last merge that named it and -
/// for a proposal a verdict retired - the verdict's own code. It carries no prompt text, no answer
/// text, no question text, no session id and no path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CandidateView {
    /// Content-addressed id of the candidate.
    pub candidate_id: String,
    /// The rule statement, exactly as it was recorded.
    pub rule_text: String,
    /// `prompt` when the candidate rests on prompts, `answer` when it rests on an answer and
    /// `human` when a human typed the rule in the workspace.
    pub source_kind: String,
    /// Who produced the rule: `ai` for a model-proposed candidate, `human` for a rule a human
    /// wrote. A human rule is stored approved and is never retired, rewritten or withdrawn by a
    /// classifier, a merge or a rollback - only a human revoke takes it out of force.
    pub origin: String,
    /// The model that produced the statement; stored, never resolved here.
    pub model_id: String,
    /// The control generation the candidate was recorded under.
    pub control_generation: u64,
    /// The file revision the settling decision wrote, `None` while the candidate is pending.
    pub decided_at_revision: Option<u64>,
    /// The last offline merge that named this candidate, `None` when no merge did.
    ///
    /// It is the newest merge whose plan applied or proposed the candidate. A rollback is an undo
    /// and is not counted, so a rule that was merged and then rolled back still names the merge that
    /// applied it.
    pub last_merge_id: Option<String>,
    /// The verdict that made this proposal retired, `None` for every other row.
    ///
    /// Only a `retired` row carries one, and it is the classifier's own code - `duplicate_of` or
    /// `equivalent_to` - so a surface can say why a proposal is not in force.
    pub reason_code: Option<String>,
}

/// One workspace's rule candidates, split by what a surface can do with them.
///
/// `pending` is what a human decides about, `effective` is what a projection would carry right now,
/// `retired` is a *proposal* a later duplicate/equivalent verdict retired - those stay pending in the
/// store and are listed here with their decision still open, so a surface can say "this restates an
/// effective rule" instead of showing nothing - and `revoked` is a rule a human withdrew. An approved
/// rule is never in `retired`: a verdict cannot take one out of force, and only a manual revoke
/// removes it. A withdrawn rule is terminal and appears nowhere else: it is not offered as a proposal
/// again, and it is not in force.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CandidateListView {
    /// Candidates awaiting a decision, in recording order.
    pub pending: Vec<CandidateView>,
    /// Approved candidates the dedup fold keeps effective, in recording order.
    pub effective: Vec<CandidateView>,
    /// Proposals a verdict retired, in recording order. They stay pending.
    pub retired: Vec<CandidateView>,
    /// Rules a human withdrew, in recording order. A withdrawal is terminal.
    pub revoked: Vec<CandidateView>,
}

/// What one candidate decision did.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CandidateDecisionView {
    /// The candidate the decision is about.
    pub candidate_id: String,
    /// The decision's own code: `approved`, `rejected`, `revoked`, `already_decided`, or the
    /// store's refusal code for a call that was refused (`candidate_not_found`,
    /// `decision_conflict`).
    pub code: String,
    /// The state the candidate holds after this call: `pending`, `approved`, `rejected` or
    /// `revoked`, or `unchanged` for a decision that settled nothing.
    pub state: String,
    /// The file revision the decision was taken at, when this call settled one.
    pub revision: Option<u64>,
    /// Whether the candidate is in the effective set after this call.
    pub effective: bool,
}

/// The code of a decision that approved its candidate.
pub const CANDIDATE_APPROVED_CODE: &str = "approved";
/// The code of a decision that rejected its candidate.
pub const CANDIDATE_REJECTED_CODE: &str = "rejected";
/// The code of a decision that withdrew an approval, so the rule stopped being effective.
pub const CANDIDATE_REVOKED_CODE: &str = "revoked";
/// The code of a decision the store already held.
pub const CANDIDATE_ALREADY_DECIDED_CODE: &str = "already_decided";
/// The code of a decision value this tree does not have.
pub const CANDIDATE_UNKNOWN_DECISION_CODE: &str = "unknown_candidate_decision";

/// The code a human rule answers when this call recorded it.
pub const RULE_ADDED_CODE: &str = "rule_added";
/// The code a human rule answers when the identical text was already stored.
///
/// It is a replay, not a second rule: the id is content-addressed over the text, so the answer names
/// the candidate that already exists and its stored state - which is how a surface learns that the
/// text it just typed is a rule that was revoked rather than a new one in force.
pub const RULE_ALREADY_ADDED_CODE: &str = "already_added";
/// The code a rule entry answers for a workspace whose switch is not on.
///
/// Adding a rule is not learning: it needs no model and no `Intelligent` tier, but it does need the
/// feature to be on for this workspace, because a rule of a workspace that is off is injected
/// nowhere and the surface would be writing to a store nothing reads.
pub const RULE_SCOPE_OFF_CODE: &str = "scope_off";

/// What one human rule write did.
///
/// It carries the rule the call recorded - its id, its statement, its origin and its state - so a
/// surface can render the row it just created without a second listing, and so a replayed call says
/// which state the stored rule is really in. Every field but `code` is `None` for a refusal, and a
/// refusal writes nothing, so a refused call has no id to render.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceRuleAddView {
    /// `rule_added`, `already_added`, `blank_rule`, `rule_too_long`, `human_rule_limit_reached`,
    /// `scope_off`, `scope_busy`, or the store's / control's own fault code.
    pub code: String,
    /// Content-addressed id of the rule this call is about, `None` for a refusal.
    pub candidate_id: Option<String>,
    /// The statement exactly as it was stored - verbatim, never trimmed, `None` for a refusal.
    pub rule_text: Option<String>,
    /// Who produced the rule: `human` for every row this entry answers.
    pub origin: Option<String>,
    /// The state the rule holds after this call: `approved`, or `revoked` when the text is a rule a
    /// human withdrew earlier and this call could only replay it.
    pub state: Option<String>,
    /// The file revision the store answered: the revision this call wrote, or the revision it
    /// observed when the call was already satisfied and wrote nothing.
    pub revision: Option<u64>,
}

impl WorkspaceRuleAddView {
    /// A call that wrote nothing, with the code that says why.
    fn refused(code: &str) -> Self {
        Self {
            code: code.to_owned(),
            candidate_id: None,
            rule_text: None,
            origin: None,
            state: None,
            revision: None,
        }
    }
}

/// The code an offline merge answers when the scope holds no proposal to merge.
///
/// It is its own code because it is not a failure: the call did what it was asked and found nothing
/// to classify, and writing an empty merge record would put a statement in the audit log that
/// nothing happened. No document is created for it.
pub const MERGE_NO_PENDING_CODE: &str = "no_pending_candidates";

/// How long one offline merge may wait for its classification.
///
/// It is the same budget the explicit pass gives one generation, for the same reason: a
/// classification is a model call, and the caller is a user action that must answer. On elapse the
/// merge records every proposal as unclassified under `generation_timeout` and applies nothing.
pub const MERGE_DEADLINE: std::time::Duration = std::time::Duration::from_secs(120);

/// One candidate an offline merge left as a proposal, and why.
///
/// It carries the candidate id and the reason code only: no rule text, no question text and no
/// answer text, so a surface or a log line built from it never repeats what the user wrote.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OfflineMergeProposalView {
    /// The candidate that stayed a proposal.
    pub candidate_id: String,
    /// The reason code the merge stated: a verdict code (`duplicate_of`, `equivalent_to`,
    /// `conflicts_with`), `unclassified`, or the classification's own failure code.
    pub reason_code: String,
}

/// What one offline merge or one rollback did.
///
/// `code` is the merge's own answer, carried verbatim: `merged`, `nothing_applied`,
/// `already_merged`, `no_pending_candidates`, `rolled_back`, `already_rolled_back`, a failure code
/// of the classification (`generation_timeout`, `provider_failed`, `unusable_reply`), or a store
/// refusal (`merge_not_found`, `rollback_not_allowed`). An [`AppRefusal`] stays reserved for a
/// workspace this host does not govern and for a document this build cannot verify.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OfflineMergeView {
    /// Overall code of this call.
    pub code: String,
    /// Content-addressed id of the merge this call was about.
    ///
    /// It is empty for a call that changed nothing - `nothing_applied` and `no_pending_candidates` -
    /// so a surface cannot offer to roll back a merge that applied no rule. The audit record of a
    /// `nothing_applied` merge still exists in the store's log; it is simply not an id this answer
    /// hands out. `already_merged` does carry its id, because that is a recorded merge a human may
    /// still want to undo.
    pub merge_id: String,
    /// Candidates this merge made effective, in the order it stated them.
    pub applied: Vec<String>,
    /// Candidates it left as proposals, each with its own reason code.
    pub proposals: Vec<OfflineMergeProposalView>,
    /// Whether the merge this call names has been rolled back.
    pub rolled_back: bool,
}

/// The decision a surface asks for on one rule candidate.
///
/// Three values, because a human can do three things with one proposal: make it effective, keep it
/// out for good, or withdraw an approval that already made it effective. The third is not a
/// rejection - a rejection settles a proposal that was never in force, while a revoke ends a rule
/// that was - so each answers its own code and a surface can say which one happened.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CandidateDecisionRequest {
    /// Make the candidate effective.
    Approve,
    /// Keep the candidate out for good.
    Reject,
    /// Withdraw an approval: the rule stops being effective, and the withdrawal is terminal.
    Revoke,
}

impl CandidateDecisionRequest {
    /// The wire value of this decision, exactly as a command request documents it.
    pub fn code(self) -> &'static str {
        match self {
            Self::Approve => "approve",
            Self::Reject => "reject",
            Self::Revoke => "revoke",
        }
    }

    /// Decodes one wire value, or `None` for a value this tree does not have.
    ///
    /// A caller refuses an unknown value before it opens a store, so a typo can never be read as an
    /// approval and never reaches a candidate document.
    pub fn parse(code: &str) -> Option<Self> {
        match code {
            "approve" => Some(Self::Approve),
            "reject" => Some(Self::Reject),
            "revoke" => Some(Self::Revoke),
            _ => None,
        }
    }
}

#[cfg(all(feature = "workspace-intelligence-host", feature = "agent-runtime"))]
impl ScanReport {
    /// The surface rendering of one core pass report.
    ///
    /// Every field is carried verbatim: this mapping classifies nothing and counts nothing twice, so
    /// a surface that sees `candidates: 0` beside `no_candidates` is seeing the pass's own answer.
    fn of(report: super::rules_pass::ScanReport) -> Self {
        Self {
            code: report.code,
            model_id: report.model_id,
            sessions_listed: report.sessions_listed,
            sessions_scanned: report.sessions_scanned,
            sessions_read: report.sessions_read,
            prompts_examined: report.prompts_examined,
            answers_examined: report.answers_examined,
            prompts_sent: report.prompts_sent,
            answers_sent: report.answers_sent,
            prompts_excluded: report.prompts_excluded,
            prompts_rejected: report.prompts_rejected,
            admitted_unattested: report.admitted_unattested,
            rejection_counts: report
                .rejection_counts
                .into_iter()
                .map(|row| RejectionCountView {
                    code: row.code.to_owned(),
                    count: row.count,
                })
                .collect(),
            answers_excluded: report.answers_excluded,
            candidates: report.candidates,
            sessions_settled: report.sessions_settled,
            sessions_pending: report.sessions_pending,
            sessions_without_turns: report.sessions_without_turns,
            sessions_inconsistent: report.sessions_inconsistent,
            source_codes: report.source_codes,
            released: report.released,
            release_code: report.release_code,
            dedup_code: report.dedup_code,
            store_code: report.store_code,
        }
    }
}

#[cfg(all(feature = "workspace-intelligence-host", feature = "agent-runtime"))]
impl CandidateView {
    /// The surface rendering of one stored candidate.
    ///
    /// `last_merge_id` and `reason_code` are facts of the merge log and of the fold, so they arrive
    /// from the store's own reads rather than from a second interpretation here.
    fn of(
        candidate: &StoredCandidate,
        last_merge_id: Option<String>,
        reason_code: Option<String>,
    ) -> Self {
        Self {
            candidate_id: candidate.candidate_id.clone(),
            rule_text: candidate.rule_text.clone(),
            source_kind: candidate.source_kind.code().to_owned(),
            origin: candidate.origin.code().to_owned(),
            model_id: candidate.model_id.clone(),
            control_generation: candidate.control_generation,
            decided_at_revision: candidate.decided_at_revision,
            last_merge_id,
            reason_code,
        }
    }
}

#[cfg(all(feature = "workspace-intelligence-host", feature = "agent-runtime"))]
impl CandidateListView {
    /// Splits one scope's candidates into pending, effective, retired and revoked.
    ///
    /// The split is decided by the store's own two answers - the recorded state of each candidate
    /// and the effective set the fold computes - never by this facade, so a surface cannot disagree
    /// with a projection about which rule is in effect. `last_merge_ids` is the store's own
    /// last-merge map, so a row names the merge that touched it without this layer scanning a log.
    fn of(
        stored: Vec<
            openbitfun_services_core::workspace_intelligence_rules_candidate_store::StoredCandidate,
        >,
        effective: &EffectiveRuleSet,
        last_merge_ids: &std::collections::BTreeMap<String, String>,
    ) -> Self {
        use openbitfun_services_core::workspace_intelligence_rules_candidate_store::CandidateState;
        let in_effect = |candidate_id: &str| {
            effective
                .effective
                .iter()
                .any(|rule| rule.candidate_id == candidate_id)
        };
        let row = |candidate: &StoredCandidate, reason_code: Option<&str>| {
            CandidateView::of(
                candidate,
                last_merge_ids.get(&candidate.candidate_id).cloned(),
                reason_code.map(str::to_owned),
            )
        };
        let mut pending = Vec::new();
        let mut in_force = Vec::new();
        let mut retired = Vec::new();
        let mut revoked = Vec::new();
        let retired_reasons: std::collections::BTreeMap<&str, &str> = effective
            .retired
            .iter()
            .map(|rule| (rule.candidate_id.as_str(), rule.verdict.code()))
            .collect();
        for candidate in &stored {
            match candidate.state {
                // A proposal a verdict retired stays pending in the store; a surface sees it in
                // `retired` with the verdict that retired it, so the reason a duplicate is not in
                // effect is not lost, and it never looks approved.
                CandidateState::Pending
                    if retired_reasons.contains_key(candidate.candidate_id.as_str()) =>
                {
                    retired.push(row(
                        candidate,
                        retired_reasons.get(candidate.candidate_id.as_str()).copied(),
                    ))
                }
                CandidateState::Pending => pending.push(row(candidate, None)),
                // A rejected candidate is out for good and is not offered to a surface again: the
                // list is about rules that are, or may become, effective.
                CandidateState::Rejected => {}
                // A revoked rule was in force and a human withdrew it: it is decided, not a
                // proposal a surface may re-offer, and it is the only row that says so.
                CandidateState::Revoked => revoked.push(row(candidate, None)),
                CandidateState::Approved => match in_effect(&candidate.candidate_id) {
                    true => in_force.push(row(candidate, None)),
                    // Only a document and a fold read at different moments can put an approval
                    // here: the fold keeps every approved candidate.
                    false => retired.push(row(candidate, None)),
                },
            }
        }
        Self {
            pending,
            effective: in_force,
            retired,
            revoked,
        }
    }
}

#[cfg(all(feature = "workspace-intelligence-host", feature = "agent-runtime"))]
impl CandidateDecisionView {
    /// The surface rendering of one store decision.
    fn of(
        candidate_id: &str,
        decision: CandidateDecisionRequest,
        outcome: CandidatesOutcome,
        effective: &EffectiveRuleSet,
    ) -> Self {
        use openbitfun_services_core::workspace_intelligence_rules_candidate_store::{
            CandidateState, CandidatesOutcome,
        };
        let settled = match decision {
            CandidateDecisionRequest::Approve => CandidateState::Approved,
            CandidateDecisionRequest::Reject => CandidateState::Rejected,
            CandidateDecisionRequest::Revoke => CandidateState::Revoked,
        };
        let settled_code = match decision {
            CandidateDecisionRequest::Approve => CANDIDATE_APPROVED_CODE,
            CandidateDecisionRequest::Reject => CANDIDATE_REJECTED_CODE,
            CandidateDecisionRequest::Revoke => CANDIDATE_REVOKED_CODE,
        };
        let in_effect = effective
            .effective
            .iter()
            .any(|rule| rule.candidate_id == candidate_id);
        let (code, state, revision) = match outcome {
            CandidatesOutcome::Applied { revision } => (
                settled_code.to_owned(),
                settled.code().to_owned(),
                Some(revision),
            ),
            // The store already held this state: the call is satisfied, nothing was written.
            CandidatesOutcome::Replayed { revision } => (
                CANDIDATE_ALREADY_DECIDED_CODE.to_owned(),
                settled.code().to_owned(),
                Some(revision),
            ),
            // A refusal settles nothing, so the state a surface renders is the one it asked about
            // and `effective` answers what the store really holds.
            CandidatesOutcome::Rejected(refusal) => (
                refusal.code().to_owned(),
                "unchanged".to_owned(),
                None,
            ),
        };
        Self {
            candidate_id: candidate_id.to_owned(),
            code,
            state,
            revision,
            effective: in_effect,
        }
    }
}

/// The store's own code for a candidate-document fault, carried verbatim.
#[cfg(all(feature = "workspace-intelligence-host", feature = "agent-runtime"))]
fn candidate_document_refusal(
    error: openbitfun_services_core::workspace_intelligence_rules_candidate_store::CandidatesError,
) -> AppRefusal {
    AppRefusal::Host(error.code().to_owned())
}

/// The candidate-store vocabulary this facade projects, imported once for the mappings above.
#[cfg(all(feature = "workspace-intelligence-host", feature = "agent-runtime"))]
use openbitfun_services_core::workspace_intelligence_rules_candidate_store::{
    CandidatesOutcome, EffectiveRuleSet, StoredCandidate,
};

#[cfg(all(feature = "workspace-intelligence-host", feature = "agent-runtime"))]
impl OfflineMergeView {
    /// The surface rendering of one merge report.
    ///
    /// Every field is carried verbatim: this mapping classifies nothing and re-counts nothing, so a
    /// surface that shows `already_merged` is showing the store's answer rather than a second
    /// opinion of it.
    fn of(report: super::rules_offline_merge::MergeReport) -> Self {
        // A merge that applied nothing is audited but is not an undoable statement: handing its id
        // out would let a surface offer a rollback of a merge that changed no rule.
        let merge_id = match report.code.as_str() {
            super::rules_offline_merge::MERGE_NOTHING_APPLIED_CODE => String::new(),
            _ => report.merge_id,
        };
        Self {
            code: report.code,
            merge_id,
            applied: report.applied,
            proposals: report
                .proposals
                .into_iter()
                .map(|(candidate_id, reason_code)| OfflineMergeProposalView {
                    candidate_id,
                    reason_code,
                })
                .collect(),
            rolled_back: report.rolled_back,
        }
    }
}

/// What the admission of one rule entry settled, for the merge that needs it.
///
/// It is the governed scope, the generation the control record held when the call read it, and the
/// one explicit model reference that record names - the same three facts [`WorkspaceIntelligenceApp::scan_rules`]
/// resolves, so both entries refuse for the same reasons in the same order.
#[cfg(all(feature = "workspace-intelligence-host", feature = "agent-runtime"))]
struct RuleAdmission {
    scope: super::scope::WorkspaceControlScope,
    control_generation: u64,
    reference: super::mode::WorkspaceModelRef,
}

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

    /// Binds one concrete model as this workspace's governance model.
    ///
    /// This is the only product writer of the control record's `model_ref`, and it writes
    /// nothing else: the switch, the policy and the stored migration decision keep their
    /// values, and a scope this host does not govern is refused before any read - a remote
    /// workspace answers [`REMOTE_WORKSPACE_UNSUPPORTED_CODE`] instead of binding a local one.
    ///
    /// The id must name one usable model right now (`exists`, `enabled` and unique in this
    /// build's own library), so the decision is taken against the same fact the status
    /// projection resolves against; a blank id is refused with the control layer's own code, an
    /// unusable one with `selection_unresolvable`, and neither writes anything at all. Rebinding
    /// an already bound scope stores the new id directly: no confirmation, no comparison and no
    /// merge, because the value is one fact the human states.
    ///
    /// The write runs under this workspace's own exclusive registration and against the control
    /// generation read in the same call, so a record another writer moved is reported as
    /// `control_generation_conflict` instead of being overwritten. Nothing here repairs,
    /// re-derives or substitutes a reference: a bound id that stopped resolving stays exactly as
    /// stored, degraded, until a human changes it.
    #[cfg(all(feature = "workspace-intelligence-host", feature = "agent-runtime"))]
    pub async fn set_workspace_model(
        &self,
        workspace_id: &str,
        model_id: &str,
    ) -> Result<WorkspaceModelSelectionReport, AppRefusal> {
        // One library read, and only for a call that could actually write: a blank id is
        // refused before it, and the same snapshot answers the display name of a binding.
        if model_id.trim().is_empty() {
            return Ok(WorkspaceModelSelectionReport::refused(
                MODEL_SELECTION_BLANK_CODE,
            ));
        }
        let library = super::host::load_model_library().await;
        self.set_workspace_model_with_library(workspace_id, model_id, library.as_ref())
            .await
    }

    /// The same bind, with the model library its caller states.
    ///
    /// The seam exists for the same reason the merge and the pass have one: the decision of
    /// "is this id usable" belongs to the model library, and a test that must prove the codes,
    /// the fences and the write without a running configuration service states the library
    /// instead. Nothing else differs - the admission, the tier, the pass, the generation
    /// expectation and the write are the same code the public entry runs.
    #[cfg(all(feature = "workspace-intelligence-host", feature = "agent-runtime"))]
    pub(crate) async fn set_workspace_model_with_library(
        &self,
        workspace_id: &str,
        model_id: &str,
        library: Option<&crate::service::config::types::AIConfig>,
    ) -> Result<WorkspaceModelSelectionReport, AppRefusal> {
        if model_id.trim().is_empty() {
            return Ok(WorkspaceModelSelectionReport::refused(
                MODEL_SELECTION_BLANK_CODE,
            ));
        }
        if !super::model_resolver::is_selectable_workspace_model(library, model_id) {
            // Nothing is read and nothing is written: a selection this build cannot resolve
            // would degrade the workspace on the very next projection.
            return Ok(WorkspaceModelSelectionReport::refused(
                MODEL_SELECTION_UNRESOLVABLE_CODE,
            ));
        }
        let model_name = super::model_resolver::workspace_model_name(library, model_id);
        self.mutate_workspace_model(
            workspace_id,
            super::control::ControlMutation::SetModelRef(super::control::ModelRefUpdate::Set(
                model_id.to_owned(),
            )),
            Some((model_id.to_owned(), model_name)),
        )
        .await
    }

    /// Withdraws this workspace's governance model, and nothing else.
    ///
    /// The stored reference is what a rules pass resolves, so clearing it is how a human stops
    /// the workspace from learning: the switch stays on, the policy and the decision stay
    /// stored, and the derived tier returns to `baseline`. A scope that binds no reference
    /// answers `nothing_selected` and is not rewritten for it.
    ///
    /// Like the bind, the write runs under this workspace's own exclusive registration and against
    /// the control generation read in the same call. A reference that no longer resolves is cleared
    /// exactly
    /// like any other: this entry never judges, repairs or replaces what it was asked to remove.
    #[cfg(all(feature = "workspace-intelligence-host", feature = "agent-runtime"))]
    pub async fn clear_workspace_model(
        &self,
        workspace_id: &str,
    ) -> Result<WorkspaceModelSelectionReport, AppRefusal> {
        self.mutate_workspace_model(
            workspace_id,
            super::control::ControlMutation::SetModelRef(super::control::ModelRefUpdate::Clear),
            None,
        )
        .await
    }
    /// Lists every model this build's library stores, in the library's own order.
    ///
    /// This is the picker's read, so it is the counterpart of
    /// [`Self::set_workspace_model`]: what it lists is what that entry can then accept, and
    /// nothing else is projected. Disabled entries are listed (a surface shows them unavailable)
    /// and a duplicate id is listed twice (only the bind refuses the ambiguity); no name is derived
    /// from an id and no credential, endpoint or key enters the answer.
    ///
    /// The workspace is admitted first, so a remote workspace answers
    /// [`REMOTE_WORKSPACE_UNSUPPORTED_CODE`] and an unknown one its own code, but the tier is
    /// deliberately not consulted: an `off` or `baseline` scope lists its models, because choosing
    /// one is how it stops being `baseline`. Nothing is written, no pass is taken and the library
    /// is read once.
    ///
    /// A library that cannot be read is a failure ([`MODEL_LIBRARY_UNAVAILABLE_CODE`]), never an
    /// empty list.
    #[cfg(all(feature = "workspace-intelligence-host", feature = "agent-runtime"))]
    pub async fn list_workspace_models(
        &self,
        workspace_id: &str,
    ) -> Result<Vec<WorkspaceModelOptionView>, AppRefusal> {
        // The admission first, so a workspace this host does not govern costs no library read.
        self.governed_scope(workspace_id).await?;
        let library = super::host::load_model_library().await;
        workspace_model_options(library.as_ref())
    }

    /// The one write path both model-selection entries share.
    ///
    /// The order is the contract: the admission first, so a workspace this host does not govern
    /// is refused before any read; then this scope's own exclusive registration, so a selection
    /// never lands in the middle of a pass of its own workspace; then the control authority, read
    /// and written under the generation expectation the same read produced.
    ///
    /// The registration is keyed by this workspace's canonical scope, so another workspace's
    /// generation never holds this write back: only a pass of this very scope answers `scope_busy`,
    /// and a draining or stopped host answers `stopping`. Nothing here invents a second lock, and
    /// nothing here waits: a workspace whose own pass is running answers `scope_busy` rather than
    /// queueing behind a pass that may reach a model.
    #[cfg(all(feature = "workspace-intelligence-host", feature = "agent-runtime"))]
    async fn mutate_workspace_model(
        &self,
        workspace_id: &str,
        mutation: super::control::ControlMutation,
        bound: Option<(String, Option<String>)>,
    ) -> Result<WorkspaceModelSelectionReport, AppRefusal> {
        let governed = self.governed_scope(workspace_id).await?;
        let _pass = match self.host.try_begin_exclusive_pass(&governed.1.as_str()) {
            Ok(guard) => guard,
            Err(ExclusivePassRefusal::Busy) => {
                return Ok(WorkspaceModelSelectionReport::refused(
                    super::rescan::SCOPE_BUSY_CODE,
                ))
            }
            Err(ExclusivePassRefusal::Stopping) => {
                return Ok(WorkspaceModelSelectionReport::refused(HOST_STOPPING_CODE))
            }
        };
        self.mutate_workspace_model_under_pass(governed, mutation, bound)
            .await
    }

    /// The same write for a caller that already holds this scope's exclusive registration.
    ///
    /// A record this build cannot decode is reported with its own stable fault and is never
    /// overwritten, and a record that is not there at all is reported as `control_unavailable`
    /// for a bind (this entry never creates a record) and as `nothing_selected` for a clear.
    #[cfg(all(feature = "workspace-intelligence-host", feature = "agent-runtime"))]
    async fn mutate_workspace_model_under_pass(
        &self,
        governed: (
            super::control::WorkspaceIntelligenceControl,
            super::scope::WorkspaceControlScope,
        ),
        mutation: super::control::ControlMutation,
        bound: Option<(String, Option<String>)>,
    ) -> Result<WorkspaceModelSelectionReport, AppRefusal> {
        use openbitfun_services_core::workspace_intelligence_store::ControlGenerationExpectation;

        use super::control::{ControlAuthority, ControlMutationOutcome};
        use super::mode::{CapabilityDelivery, WorkspaceModelResolution};

        let clearing = bound.is_none();
        let (control, scope) = governed;
        // This path reads the switch and the generation only: it resolves no reference, so it
        // must not read configuration for a resolution it cannot use.
        let observed = control
            .observe(&scope, CapabilityDelivery::Delivered, |_| {
                WorkspaceModelResolution::Unresolvable
            })
            .await
            .map_err(|error| {
                AppRefusal::Host(super::host::mutation_error_code(&error).to_owned())
            })?;
        let generation = match observed.authority {
            ControlAuthority::Observed { generation, .. } => generation,
            ControlAuthority::NotObserved if clearing => {
                return Ok(WorkspaceModelSelectionReport::refused(
                    MODEL_SELECTION_NOTHING_SELECTED_CODE,
                ))
            }
            // A bind never creates the record: the switch and the policy of a scope are the
            // enable path's business, and a selection is a change to an existing authority.
            ControlAuthority::NotObserved => {
                return Ok(WorkspaceModelSelectionReport::refused(
                    super::rules_pass::SCAN_CONTROL_UNAVAILABLE_CODE,
                ))
            }
            ControlAuthority::Unavailable { fault } => {
                return Ok(WorkspaceModelSelectionReport::refused(fault.code()))
            }
        };

        match control
            .apply(
                &scope,
                ControlGenerationExpectation::Exactly(generation),
                mutation,
            )
            .await
        {
            // A clear that found nothing to remove: the store's own document comparison
            // answered, and the generation did not move.
            Ok(ControlMutationOutcome::Unchanged { .. }) if clearing => {
                Ok(WorkspaceModelSelectionReport::refused(
                    MODEL_SELECTION_NOTHING_SELECTED_CODE,
                ))
            }
            // The reference the record now names is exactly the one this call named: a bind
            // stores its id verbatim and a clear removes the key. Binding the id that is
            // already stored is this same answer, because the record already holds it.
            Ok(ControlMutationOutcome::Applied(_))
            | Ok(ControlMutationOutcome::Unchanged { .. }) => match bound {
                Some((model_id, model_name)) => {
                    Ok(WorkspaceModelSelectionReport::bound(model_id, model_name))
                }
                None => Ok(WorkspaceModelSelectionReport::cleared()),
            },
            Err(error) => Ok(WorkspaceModelSelectionReport::refused(
                super::host::mutation_error_code(&error),
            )),
        }
    }

    /// Resets this workspace's learning progress, so its next scan starts from its first input.
    ///
    /// The admission is this app's own workspace resolution, decided before anything is
    /// touched: a workspace this host does not govern is refused with its own code and neither
    /// store is opened. That is what keeps a rescan from falling back to local storage for a
    /// workspace that lives elsewhere - a remote/SSH scope above all, which answers
    /// [`REMOTE_WORKSPACE_UNSUPPORTED_CODE`] instead of the catalogue's own `remote_scope`, but
    /// also an assistant workspace, a worktree this build cannot bind and a workspace that is
    /// not in the persisted catalogue.
    ///
    /// What follows is the core entry, unchanged: the tier must be `Intelligent` (an off or
    /// baseline workspace answers `scope_not_intelligent`), this scope's exclusive registration is
    /// taken or the call answers `scope_busy` without waiting, and both stores are reset under that
    /// registration - the rules sidecar first, the answer store second - so a partial result is
    /// reported
    /// as `partial_reset(<store code>)` rather than as a rollback.
    ///
    /// A reset rewinds the read cursor only: every stored answer keeps its id, its sequence and its
    /// content, the answer store's submission counter keeps counting and every accepted rule
    /// candidate survives. This call starts no scan, resolves no model and writes no stage report.
    #[cfg(all(feature = "workspace-intelligence-host", feature = "agent-runtime"))]
    pub async fn rescan_rules(&self, workspace_id: &str) -> Result<RescanReport, AppRefusal> {
        if let Err(refusal) = self.host.governs_workspace(workspace_id).await {
            return Err(rescan_scope_refusal(&refusal));
        }
        let paths = self.host.paths();
        let report = super::rescan::rescan_rules(
            paths,
            &self.host,
            workspace_id,
            &paths.workspace_intelligence_rules_sidecar_dir(),
        )
        .await;
        Ok(RescanReport::of(report))
    }

    /// Runs one explicit, user-triggered rules scan of one workspace.
    ///
    /// The admission is this app's own workspace resolution, decided before anything is touched: a
    /// workspace this host does not govern is refused with its own code and nothing is read - a
    /// remote/SSH scope above all, which answers [`REMOTE_WORKSPACE_UNSUPPORTED_CODE`] rather than
    /// scanning the local stores as a substitute.
    ///
    /// The model is the workspace's own explicit reference from its control record, and nothing else:
    /// this call binds [`super::rules_model::ExplicitWorkspaceModelGenerator`] and
    /// [`super::rules_dedup::ExplicitWorkspaceModelDedup`] to that one reference, and a record that
    /// names none - or one this build cannot parse - answers `model_unresolvable` with no read, no
    /// freeze and no model call. There is no default model, no session model and no second attempt;
    /// the pass re-checks the same record, so its own callers get the same refusal.
    ///
    /// What follows is the pass itself, unchanged: the tier must be `Intelligent` (an off or baseline
    /// workspace answers `scope_not_intelligent` without IO), this scope's exclusive registration is
    /// taken or the call answers `scope_busy` without waiting, the input is frozen before a byte is
    /// generated,
    /// one generation runs, and only a validated reply advances. This call never starts a schedule,
    /// never injects a rule into a turn and never writes a repository file.
    #[cfg(all(feature = "workspace-intelligence-host", feature = "agent-runtime"))]
    pub async fn scan_rules(&self, workspace_id: &str) -> Result<ScanReport, AppRefusal> {
        if let Err(refusal) = self.host.governs_workspace(workspace_id).await {
            return Err(rescan_scope_refusal(&refusal));
        }
        let paths = self.host.paths();
        let (_control, scope) = super::scoped_read_io::resolve_scope_handle(paths, workspace_id)
            .await
            .map_err(|refusal| AppRefusal::Host(refusal.as_str().to_owned()))?;
        // The tier decides before the model does: an off or baseline workspace has nothing to learn
        // from and usually no model reference either, and it must answer `scope_not_intelligent`
        // rather than "no model". Nothing is read past this point for such a scope.
        match super::scoped_read_io::observe_local_tier(paths, workspace_id).await {
            Ok(WorkspaceIntelligenceTier::Intelligent) => {}
            Ok(_) => {
                return Err(AppRefusal::Host(
                    super::rescan::SCOPE_NOT_INTELLIGENT_CODE.to_owned(),
                ))
            }
            Err(refusal) => return Err(AppRefusal::Host(refusal.as_str().to_owned())),
        }
        let scope_id = scope.as_str();
        let record =
            openbitfun_services_core::workspace_intelligence_store::WorkspaceIntelligenceStore::new(
                paths.workspace_intelligence_control_dir(),
                vec![super::policy::CONTROL_SCHEMA_VERSION],
            )
            .read(&scope_id)
            .await
            .ok()
            .flatten()
            .ok_or_else(|| {
                AppRefusal::Host(super::rules_pass::SCAN_CONTROL_UNAVAILABLE_CODE.to_owned())
            })?;
        let Some(reference) = record
            .model_ref
            .as_deref()
            .and_then(super::mode::WorkspaceModelRef::parse)
        else {
            return Err(AppRefusal::Host(
                super::rules_pass::SCAN_MODEL_UNRESOLVABLE_CODE.to_owned(),
            ));
        };
        let generator = super::rules_model::ExplicitWorkspaceModelGenerator::new(reference.clone());
        let dedup = super::rules_dedup::ExplicitWorkspaceModelDedup::new(reference);
        let report = super::rules_pass::scan_rules_once(
            paths,
            &self.host,
            workspace_id,
            &generator,
            &dedup,
        )
        .await;
        Ok(ScanReport::of(report))
    }

    /// Lists one workspace's rule candidates: what a human decides about, and what is in effect.
    ///
    /// The admission is the same resolution as [`Self::scan_rules`], so a workspace this host does
    /// not govern is refused with its own code and no candidate document is opened - a remote scope
    /// answers [`REMOTE_WORKSPACE_UNSUPPORTED_CODE`] instead of listing local candidates.
    ///
    /// This reads only: it records nothing, approves nothing, injects nothing and writes no
    /// repository file. An absent candidate document is not a failure - a scope that has never
    /// produced a proposal answers four empty lists (`pending`, `effective`, `retired`, `revoked`)
    /// - while a document this build cannot verify is refused with the store's own code rather than
    /// read as empty.
    #[cfg(all(feature = "workspace-intelligence-host", feature = "agent-runtime"))]
    pub async fn list_rule_candidates(
        &self,
        workspace_id: &str,
    ) -> Result<CandidateListView, AppRefusal> {
        if let Err(refusal) = self.host.governs_workspace(workspace_id).await {
            return Err(rescan_scope_refusal(&refusal));
        }
        let paths = self.host.paths();
        let (_control, scope) = super::scoped_read_io::resolve_scope_handle(paths, workspace_id)
            .await
            .map_err(|refusal| AppRefusal::Host(refusal.as_str().to_owned()))?;
        let scope_id = scope.as_str();
        let root = paths.workspace_intelligence_rules_candidates_dir();
        use openbitfun_services_core::workspace_intelligence_rules_candidate_store::{
            read_candidates, read_effective_set, read_last_merge_ids,
        };
        let stored = read_candidates(&root, &scope_id, workspace_id)
            .await
            .map_err(candidate_document_refusal)?
            .map(|snapshot| snapshot.candidates)
            .unwrap_or_default();
        let effective = read_effective_set(&root, &scope_id, workspace_id)
            .await
            .map_err(candidate_document_refusal)?;
        // The merge log is read by its own owner, so a row names the merge that touched it without
        // this facade scanning the log itself.
        let last_merge_ids = read_last_merge_ids(&root, &scope_id, workspace_id)
            .await
            .map_err(candidate_document_refusal)?;
        Ok(CandidateListView::of(
            stored,
            &effective,
            &last_merge_ids,
        ))
    }

    /// Decides one rule candidate - the approval/publish gate.
    ///
    /// The admission is the same resolution as [`Self::scan_rules`]: a workspace this host does not
    /// govern is refused with its own code and the store is never opened. Approving records the
    /// decision in the candidate store, so the rule becomes effective, and it stays effective: a
    /// dedup verdict never removes an approval. The verdict is what retires a *proposal* - a
    /// duplicate of an effective rule stays a proposal, and the listing reports it as retired
    /// rather than in effect. Rejecting keeps a proposal out for good, and revoking withdraws an
    /// approval, which is the only way an effective rule stops being effective.
    ///
    /// A candidate id this scope does not hold answers the store's own `candidate_not_found`, a
    /// decision that contradicts the stored one answers `decision_conflict` (including a revoke of
    /// a proposal that was never approved), and a repeated identical decision answers
    /// `already_decided`; all of them write nothing. Those are answers of the view, not refusals of
    /// the call: an [`AppRefusal`] is reserved for a workspace this host does not govern and for a
    /// document this build cannot verify. This call injects nothing, projects nothing and writes no
    /// repository file.
    #[cfg(all(feature = "workspace-intelligence-host", feature = "agent-runtime"))]
    pub async fn decide_rule_candidate(
        &self,
        workspace_id: &str,
        candidate_id: &str,
        decision: CandidateDecisionRequest,
    ) -> Result<CandidateDecisionView, AppRefusal> {
        if let Err(refusal) = self.host.governs_workspace(workspace_id).await {
            return Err(rescan_scope_refusal(&refusal));
        }
        let paths = self.host.paths();
        let (_control, scope) = super::scoped_read_io::resolve_scope_handle(paths, workspace_id)
            .await
            .map_err(|refusal| AppRefusal::Host(refusal.as_str().to_owned()))?;
        let scope_id = scope.as_str();
        let root = paths.workspace_intelligence_rules_candidates_dir();
        use openbitfun_services_core::workspace_intelligence_rules_candidate_store::{
            decide_candidate, read_effective_set, CandidateDecision,
        };
        let store_decision = match decision {
            CandidateDecisionRequest::Approve => CandidateDecision::Approve,
            CandidateDecisionRequest::Reject => CandidateDecision::Reject,
            CandidateDecisionRequest::Revoke => CandidateDecision::Revoke,
        };
        let outcome = decide_candidate(
            &root,
            &scope_id,
            workspace_id,
            candidate_id,
            store_decision,
        )
        .await
        .map_err(candidate_document_refusal)?;
        // The effective set is read after the decision, so the answer reports the fold the decision
        // just settled - a revoked rule is out of force here, an approved one stays in force.
        let effective = read_effective_set(&root, &scope_id, workspace_id)
            .await
            .map_err(candidate_document_refusal)?;
        Ok(CandidateDecisionView::of(
            candidate_id,
            decision,
            outcome,
            &effective,
        ))
    }

    /// Adds one rule a human typed to this workspace.
    ///
    /// A human rule is effective the moment it is written: it lands approved in the candidate store
    /// with `origin = human`, so it needs **no model**, no classification, no merge and no separate
    /// approval. That is the point of the entry - the human's own statement is the authority - and it
    /// is why this path resolves no model reference and reads no model library.
    ///
    /// The admission is the same workspace resolution as the sibling rule entries, decided before
    /// anything is touched: a workspace this host does not govern is refused with its own code and no
    /// store is opened - a remote/SSH scope above all, which answers
    /// [`REMOTE_WORKSPACE_UNSUPPORTED_CODE`] rather than writing the local store as a substitute. The
    /// switch must be on ([`RULE_SCOPE_OFF_CODE`] otherwise): a rule of a workspace that is off is
    /// injected nowhere, so writing one would be a write nothing reads. The `Intelligent` tier is
    /// deliberately **not** required here; that gate belongs to learning, and this entry learns
    /// nothing.
    ///
    /// The write runs under this workspace's own exclusive registration, so it never lands in the
    /// middle of a scan or a merge of this workspace ([`SCOPE_BUSY_CODE`] rather than queueing), and
    /// the control generation
    /// read in the same call is stored with the rule, so an audit reader can name the record it was
    /// written under. The store itself is the compare-and-swap for the document it writes, under its
    /// own cross-process lock and checkpoint; this call writes no control record and therefore has no
    /// control generation of its own to compare against.
    ///
    /// The text is stored verbatim; only a blank text, a text over the byte caps or a scope already at
    /// a human cap is refused (`blank_rule`, `rule_too_long`, `human_rule_limit_reached`) and every
    /// refusal writes nothing. Writing the identical text again is `already_added` and writes nothing:
    /// the id is content-addressed over the text, so the answer names the rule that already exists -
    /// including a revoked one, which this call must not and cannot revive.
    ///
    /// This injects nothing, projects nothing, writes no repository file and records no merge.
    #[cfg(all(feature = "workspace-intelligence-host", feature = "agent-runtime"))]
    pub async fn add_workspace_rule(
        &self,
        workspace_id: &str,
        rule_text: &str,
    ) -> Result<WorkspaceRuleAddView, AppRefusal> {
        // The admission first, this scope's registration second. A workspace this host does not
        // govern - a remote one above all - is refused with its own code, so it can never answer
        // `scope_busy` instead, and a refused call never takes (and so never blocks) the
        // registration another workspace's scan needs. The store re-reads the document under its
        // own lock after this, so resolving the scope before the registration costs nothing.
        let governed = self.governed_scope(workspace_id).await?;
        let _pass = match self.host.try_begin_exclusive_pass(&governed.1.as_str()) {
            Ok(guard) => guard,
            Err(ExclusivePassRefusal::Busy) => {
                return Ok(WorkspaceRuleAddView::refused(
                    super::rescan::SCOPE_BUSY_CODE,
                ))
            }
            Err(ExclusivePassRefusal::Stopping) => {
                return Ok(WorkspaceRuleAddView::refused(HOST_STOPPING_CODE))
            }
        };
        self.add_workspace_rule_under_pass(governed, workspace_id, rule_text)
            .await
    }

    /// The write body, split out so a caller that already holds this scope's exclusive registration
    /// can reach it without taking the registration twice.
    ///
    /// The registration is this scope's one mutual exclusion fact and it is not reentrant. This
    /// entry is private and has exactly one caller today - [`Self::add_workspace_rule`], which
    /// resolves the scope, takes the registration and calls it - so it exists as a seam rather than
    /// as a second entry point: nothing else in this tree holds a registration and writes a rule. A
    /// caller that ever does must pass the governed scope it already resolved (this entry runs no
    /// admission of its own) and must not take the registration again.
    #[cfg(all(feature = "workspace-intelligence-host", feature = "agent-runtime"))]
    async fn add_workspace_rule_under_pass(
        &self,
        governed: (
            super::control::WorkspaceIntelligenceControl,
            super::scope::WorkspaceControlScope,
        ),
        workspace_id: &str,
        rule_text: &str,
    ) -> Result<WorkspaceRuleAddView, AppRefusal> {
        use openbitfun_services_core::workspace_intelligence_rules_candidate_store::{
            append_human_rule, read_candidates, CandidatesOutcome,
        };

        use super::control::ControlAuthority;
        use super::mode::{CapabilityDelivery, WorkspaceModelResolution};

        let (control, scope) = governed;
        // The switch and the generation only: this path resolves no reference, so it must not read
        // configuration for a resolution it cannot use and must not require one either.
        let observed = control
            .observe(&scope, CapabilityDelivery::Delivered, |_| {
                WorkspaceModelResolution::Unresolvable
            })
            .await
            .map_err(|error| {
                AppRefusal::Host(super::host::mutation_error_code(&error).to_owned())
            })?;
        let generation = match observed.authority {
            ControlAuthority::Observed { generation, .. } => generation,
            // No record is a workspace that is not on, and nothing is written for it; an unreadable
            // record reports its own fault instead of being treated as a fresh start.
            ControlAuthority::NotObserved => {
                return Ok(WorkspaceRuleAddView::refused(RULE_SCOPE_OFF_CODE))
            }
            ControlAuthority::Unavailable { fault } => {
                return Ok(WorkspaceRuleAddView::refused(fault.code()))
            }
        };
        if observed.mode.tier == WorkspaceIntelligenceTier::Off {
            return Ok(WorkspaceRuleAddView::refused(RULE_SCOPE_OFF_CODE));
        }
        let paths = self.host.paths();
        let root = paths.workspace_intelligence_rules_candidates_dir();
        let scope_id = scope.as_str();
        let (code, revision) =
            match append_human_rule(&root, &scope_id, workspace_id, generation, rule_text)
                .await
                .map_err(candidate_document_refusal)?
            {
                CandidatesOutcome::Applied { revision } => (RULE_ADDED_CODE, revision),
                CandidatesOutcome::Replayed { revision } => (RULE_ALREADY_ADDED_CODE, revision),
                CandidatesOutcome::Rejected(refusal) => {
                    return Ok(WorkspaceRuleAddView::refused(refusal.code()))
                }
            };
        // The row is read back rather than reconstructed: its id, its stored text and its state are
        // the store's answers, and a replay has to report the state that is really stored (a revoked
        // rule stays revoked).
        let stored = read_candidates(&root, &scope_id, workspace_id)
            .await
            .map_err(candidate_document_refusal)?
            .map(|snapshot| snapshot.candidates)
            .unwrap_or_default();
        let row = stored
            .iter()
            .find(|candidate| candidate.origin.is_human() && candidate.rule_text == rule_text);
        Ok(WorkspaceRuleAddView {
            code: code.to_owned(),
            candidate_id: row.map(|candidate| candidate.candidate_id.clone()),
            rule_text: row.map(|candidate| candidate.rule_text.clone()),
            origin: row.map(|candidate| candidate.origin.code().to_owned()),
            state: row.map(|candidate| candidate.state.code().to_owned()),
            revision: Some(revision),
        })
    }

    /// Merges one workspace's pending proposals with the offline dedup merge.
    ///
    /// This is the user action behind an uncalled function: it reads the proposals the store holds
    /// as *pending*, classifies them once against the rules that are effective right now, applies
    /// only what the classification proved unique, and records one audit entry for the statement.
    /// It runs when it is called and never before: no scan starts it, no timer wakes it, and no
    /// turn injects what it applies.
    ///
    /// The admission is the same resolution as [`Self::scan_rules`], decided before anything is
    /// touched: a workspace this host does not govern is refused with its own code and no store is
    /// opened - a remote/SSH scope above all, which answers [`REMOTE_WORKSPACE_UNSUPPORTED_CODE`]
    /// rather than merging the local stores as a substitute - and an off or baseline workspace
    /// answers `scope_not_intelligent` without IO.
    ///
    /// The classifier is the workspace's own explicit reference from its control record, and
    /// nothing else: a record that names none, or one this build cannot parse, answers
    /// `model_unresolvable` with nothing read and nothing written. There is no default model, no
    /// session fallback and no second attempt, and the call is bounded by [`MERGE_DEADLINE`], so a
    /// classifier that never answers answers `generation_timeout` instead of holding the surface.
    ///
    /// A scope with nothing pending answers [`MERGE_NO_PENDING_CODE`] and writes no document.
    ///
    /// The classification may reach a model, so the merge rechecks the world at its write instead of
    /// trusting the facts it was admitted under: it takes the scope's own control lock (never across
    /// the model), refuses a scope that was switched off, rebound to another model or advanced past
    /// the generation it was admitted under, and records the plan only against the candidate
    /// document revision it classified. Any mismatch refuses the whole merge; nothing is applied, no
    /// audit entry is written and no candidate is removed or decided by the refusal.
    #[cfg(all(feature = "workspace-intelligence-host", feature = "agent-runtime"))]
    pub async fn merge_pending_rules(
        &self,
        workspace_id: &str,
    ) -> Result<OfflineMergeView, AppRefusal> {
        let paths = self.host.paths();
        let admission = self.merge_admission(workspace_id).await?;
        let classifier =
            super::rules_dedup::ExplicitWorkspaceModelDedup::new(admission.reference.clone());
        let bounded = super::rules_dedup::DeadlineDedup::new(&classifier, MERGE_DEADLINE);
        self.merge_pending_with(paths, workspace_id, admission, &bounded)
            .await
    }

    /// The same merge with a classifier and a deadline its caller states.
    ///
    /// The seam exists for the same reason the pass has one: a merge is the one step that would
    /// otherwise reach a model, so a test that must prove the admission, the store writes, the
    /// audit and the timeout needs to state the classifier instead of calling one. Nothing else
    /// changes - the admission, the scope, the store and the audit are the same code the public
    /// entry runs.
    // Test-only seam: it exists so a test can drive this facade's merge with a deterministic
    // classifier instead of the model. Production reaches the same code through
    // `merge_pending_rules`, which is why nothing in a shipped build names it.
    #[cfg_attr(not(test), allow(dead_code))]
    #[cfg(all(feature = "workspace-intelligence-host", feature = "agent-runtime"))]
    pub(crate) async fn merge_pending_rules_with_dedup(
        &self,
        workspace_id: &str,
        dedup: &dyn super::rules_dedup::RulesSemanticDedup,
        deadline: std::time::Duration,
    ) -> Result<OfflineMergeView, AppRefusal> {
        let paths = self.host.paths();
        let admission = self.merge_admission(workspace_id).await?;
        let bounded = super::rules_dedup::DeadlineDedup::new(dedup, deadline);
        self.merge_pending_with(paths, workspace_id, admission, &bounded)
            .await
    }

    /// Rolls one recorded offline merge back.
    ///
    /// Every rule that merge applied returns to pending and leaves the effective set, one undo
    /// record is appended, and the original audit entry keeps its facts. A second rollback answers
    /// `already_rolled_back` and writes nothing; a merge id this scope never recorded answers the
    /// store's own `merge_not_found`. The admission is the same resolution as
    /// [`Self::merge_pending_rules`], so a workspace this host does not govern is refused before
    /// the store is opened - a remote workspace above all, which answers
    /// [`REMOTE_WORKSPACE_UNSUPPORTED_CODE`]. This injects nothing and writes no repository file.
    ///
    /// It is a maintenance action, and that is deliberate: it does **not** require the
    /// `Intelligent` tier and it does not read the model reference, because it makes no model call
    /// and performs no learning IO. It only undoes a merge that was already authorised and recorded,
    /// which is why a workspace whose control record has since been switched off can still be put
    /// back the way it was. It still requires a scope this host governs (an anchor and a control
    /// record), so an unknown workspace and a remote workspace are refused exactly as above.
    #[cfg(all(feature = "workspace-intelligence-host", feature = "agent-runtime"))]
    pub async fn rollback_rule_merge(
        &self,
        workspace_id: &str,
        merge_id: &str,
    ) -> Result<OfflineMergeView, AppRefusal> {
        let paths = self.host.paths();
        let (_control, scope) = self.governed_scope(workspace_id).await?;
        let report = super::rules_offline_merge::rollback(paths, &scope, workspace_id, merge_id)
            .await;
        Ok(OfflineMergeView::of(report))
    }

    /// The admission every rule entry runs, and the facts a merge needs from it.
    #[cfg(all(feature = "workspace-intelligence-host", feature = "agent-runtime"))]
    async fn merge_admission(
        &self,
        workspace_id: &str,
    ) -> Result<RuleAdmission, AppRefusal> {
        let paths = self.host.paths();
        let (_control, scope) = self.governed_scope(workspace_id).await?;
        // The tier decides before the model does: an off or baseline workspace has nothing to
        // learn from and usually no model reference either, and it must answer
        // `scope_not_intelligent` rather than "no model". Nothing is read past this point for such
        // a scope.
        match super::scoped_read_io::observe_local_tier(paths, workspace_id).await {
            Ok(WorkspaceIntelligenceTier::Intelligent) => {}
            Ok(_) => {
                return Err(AppRefusal::Host(
                    super::rescan::SCOPE_NOT_INTELLIGENT_CODE.to_owned(),
                ))
            }
            Err(refusal) => return Err(AppRefusal::Host(refusal.as_str().to_owned())),
        }
        let record =
            openbitfun_services_core::workspace_intelligence_store::WorkspaceIntelligenceStore::new(
                paths.workspace_intelligence_control_dir(),
                vec![super::policy::CONTROL_SCHEMA_VERSION],
            )
            .read(&scope.as_str())
            .await
            .ok()
            .flatten()
            .ok_or_else(|| {
                AppRefusal::Host(super::rules_pass::SCAN_CONTROL_UNAVAILABLE_CODE.to_owned())
            })?;
        let Some(reference) = record
            .model_ref
            .as_deref()
            .and_then(super::mode::WorkspaceModelRef::parse)
        else {
            return Err(AppRefusal::Host(
                super::rules_pass::SCAN_MODEL_UNRESOLVABLE_CODE.to_owned(),
            ));
        };
        Ok(RuleAdmission {
            scope,
            control_generation: record.control_generation,
            reference,
        })
    }

    /// The one admission of a governed scope: catalogue first, scope second.
    #[cfg(all(feature = "workspace-intelligence-host", feature = "agent-runtime"))]
    async fn governed_scope(
        &self,
        workspace_id: &str,
    ) -> Result<
        (
            super::control::WorkspaceIntelligenceControl,
            super::scope::WorkspaceControlScope,
        ),
        AppRefusal,
    > {
        if let Err(refusal) = self.host.governs_workspace(workspace_id).await {
            return Err(rescan_scope_refusal(&refusal));
        }
        let paths = self.host.paths();
        super::scoped_read_io::resolve_scope_handle(paths, workspace_id)
            .await
            .map_err(|refusal| AppRefusal::Host(refusal.as_str().to_owned()))
    }

    /// The merge body both entries share once the admission has answered.
    #[cfg(all(feature = "workspace-intelligence-host", feature = "agent-runtime"))]
    async fn merge_pending_with(
        &self,
        paths: &crate::infrastructure::PathManager,
        workspace_id: &str,
        admission: RuleAdmission,
        dedup: &dyn super::rules_dedup::RulesSemanticDedup,
    ) -> Result<OfflineMergeView, AppRefusal> {
        use openbitfun_services_core::workspace_intelligence_rules_candidate_store::{
            read_candidates, CandidateState, PendingCandidate,
        };
        let scope_id = admission.scope.as_str();
        let root = paths.workspace_intelligence_rules_candidates_dir();
        let stored = read_candidates(&root, &scope_id, workspace_id)
            .await
            .map_err(candidate_document_refusal)?
            .map(|snapshot| snapshot.candidates)
            .unwrap_or_default();
        // Only a proposal is merged: an approved rule is in force already, a rejected one is out for
        // good and a revoked one was withdrawn by a human. A merge never re-opens a decision.
        let pending: Vec<PendingCandidate> = stored
            .iter()
            .filter(|candidate| candidate.state == CandidateState::Pending)
            .map(|candidate| PendingCandidate {
                candidate_id: candidate.candidate_id.clone(),
                rule_text: candidate.rule_text.clone(),
                provenance: candidate.provenance.clone(),
                conflict_target_ids: candidate.conflict_target_ids.clone(),
            })
            .collect();
        if pending.is_empty() {
            return Ok(OfflineMergeView {
                code: MERGE_NO_PENDING_CODE.to_owned(),
                merge_id: String::new(),
                applied: Vec::new(),
                proposals: Vec::new(),
                rolled_back: false,
            });
        }
        let model_id = admission.reference.as_str().to_owned();
        let source_revision = super::rules_offline_merge::merge_source_revision(&pending);
        let report = super::rules_offline_merge::merge_offline_batch(
            paths,
            &admission.scope,
            workspace_id,
            admission.control_generation,
            &model_id,
            &source_revision,
            dedup,
            &ControlMergeFence { paths },
            &pending,
        )
        .await;
        Ok(OfflineMergeView::of(report))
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

/// The production control fence of one offline merge.
///
/// It takes the scope's own control lock, re-reads the record and refuses unless the scope is still
/// the enabled, Intelligent, same-generation scope bound to the same model reference the merge was
/// admitted for. The lock is held only from here to the store write that follows: the classification
/// has already returned when this runs, and nothing model-facing happens under it.
#[cfg(all(feature = "workspace-intelligence-host", feature = "agent-runtime"))]
struct ControlMergeFence<'a> {
    paths: &'a crate::infrastructure::PathManager,
}

#[cfg(all(feature = "workspace-intelligence-host", feature = "agent-runtime"))]
#[async_trait::async_trait]
impl super::rules_offline_merge::MergeControlFence for ControlMergeFence<'_> {
    async fn lock_unchanged(
        &self,
        scope: &super::scope::WorkspaceControlScope,
        workspace_id: &str,
        control_generation: u64,
        model_id: &str,
    ) -> Result<super::rules_offline_merge::MergeFence, &'static str> {
        use super::mode::{CapabilityDelivery, WorkspaceModelResolution};

        // The one anchor-to-scope resolution of this host: a merge can only lock the record its own
        // admission named, and a scope this host cannot name refuses instead of writing.
        let (control, resolved) =
            super::scoped_read_io::resolve_scope_handle(self.paths, workspace_id)
                .await
                .map_err(|_| super::rules_pass::SCAN_CONTROL_UNAVAILABLE_CODE)?;
        if resolved.as_str() != scope.as_str() {
            return Err(super::rules_pass::SCAN_CONTROL_UNAVAILABLE_CODE);
        }
        let locked = control
            .lock_and_observe(&resolved, CapabilityDelivery::Delivered, |_| {
                WorkspaceModelResolution::Unresolvable
            })
            .await
            .map_err(|_| super::rules_pass::SCAN_CONTROL_UNAVAILABLE_CODE)?;
        if locked.guard.is_none() {
            // An unserialized scope is never one this merge may write.
            return Err(super::rules_pass::SCAN_CONTROL_UNAVAILABLE_CODE);
        }
        let model_ref = locked
            .observation
            .read
            .model_ref
            .as_ref()
            .map(|reference| reference.as_str());
        if let Some(code) = super::rules_offline_merge::control_recheck_refusal(
            &locked.observation.authority,
            locked.observation.read.enabled,
            model_ref,
            control_generation,
            model_id,
        ) {
            return Err(code);
        }
        Ok(super::rules_offline_merge::MergeFence::holding(locked))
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
    model: Option<WorkspaceModelBindingView>,
}

/// The model row of one observation, when the derived tier consumed a reference.
///
/// The reference comes from the derived mode, so a tier that binds no model reports nothing
/// without a second read: `derive_mode` never carries a reference for `off` or `baseline`. The
/// name travels from the one library snapshot the same projection resolved against.
#[cfg(feature = "workspace-intelligence-host")]
fn model_view(
    observation: &super::control::ControlObservation,
    model_name: Option<String>,
) -> Option<WorkspaceModelBindingView> {
    observation
        .mode
        .model_ref
        .as_ref()
        .map(|reference| WorkspaceModelBindingView {
            model_id: reference.as_str().to_owned(),
            model_name,
        })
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
                model: None,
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
                model: None,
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
                            model: None,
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
                            model: model_view(observation, readout.model_name.clone()),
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
                            model: model_view(observation, readout.model_name.clone()),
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
                        model: None,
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
        model: projected.model,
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
    #[cfg(all(feature = "workspace-intelligence-host", feature = "agent-runtime"))]
    use openbitfun_services_core::workspace_intelligence_rules_candidate_store::{
        CandidateState, StoredCandidate,
    };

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
                // A baseline row binds no model, so the model column is absent from the wire
                // rather than reported as an empty one.
                model: None,
            }],
            profiles: p3_profile_declarations(RuntimeDeployment::Embedded),
        };
        let json = serde_json::to_string(&status).expect("status must serialize");
        assert!(json.contains("\"hostState\":\"active\""), "{json}");
        assert!(json.contains("\"surfaceAvailable\":true"), "{json}");
        assert!(json.contains("\"bindingReviewRequired\":false"), "{json}");
        assert!(json.contains("\"controlFault\":null"), "{json}");
        assert!(
            !json.contains("\"model\""),
            "a row that binds no model carries no model key at all: {json}"
        );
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

    /// The rescan report carries the codes its own owners answered, and the remote class gets the
    /// one code a surface renders for "this build cannot rescan a workspace that lives elsewhere".
    #[cfg(all(feature = "workspace-intelligence-host", feature = "agent-runtime"))]
    #[test]
    fn a_rescan_report_carries_the_codes_its_owners_answered() {
        fn store(
            state: super::super::rescan::RescanStoreState,
            code: &str,
        ) -> super::super::rescan::RescanStoreOutcome {
            super::super::rescan::RescanStoreOutcome {
                state,
                code: code.to_owned(),
                revision: Some(3),
            }
        }
        fn report(code: &str) -> RescanReport {
            use super::super::rescan::RescanStoreState;
            RescanReport::of(super::super::rescan::RescanReport {
                code: code.to_owned(),
                sidecar: store(RescanStoreState::Reset, "reset"),
                answers: store(RescanStoreState::AlreadyReset, "already_reset"),
            })
        }

        // Every overall code the entry and the stores can answer survives verbatim: the mapping
        // classifies nothing, so a surface never has to learn a second vocabulary.
        for code in [
            "reset",
            "already_reset",
            "partial_reset(checkpoint_mismatch)",
            "partial_reset(document_workspace_mismatch)",
            "scope_busy",
            "scope_not_intelligent",
            "anchor_absent",
            "anchor_unreadable",
            "host_key_unavailable",
            "scope_unavailable",
            "control_unavailable",
        ] {
            let rendered = report(code);
            assert_eq!(rendered.code, code, "a rescan code is never rewritten");
            assert_eq!(rendered.sidecar.state, "reset");
            assert_eq!(rendered.sidecar.code, "reset");
            assert_eq!(rendered.sidecar.revision, Some(3));
            assert_eq!(rendered.answers.state, "already_reset");
            assert_eq!(rendered.answers.code, "already_reset");
        }

        // The four store states have one stable spelling each.
        for (state, code) in [
            (super::super::rescan::RescanStoreState::Reset, "reset"),
            (super::super::rescan::RescanStoreState::AlreadyReset, "already_reset"),
            (super::super::rescan::RescanStoreState::Refused, "refused"),
            (super::super::rescan::RescanStoreState::NotAttempted, "not_attempted"),
        ] {
            assert_eq!(rescan_store_report(store(state, "x")).state, code);
        }
    }

    /// A workspace the app's own resolution refuses is refused with its own code, and the remote
    /// class with the one code that says this build cannot rescan it.
    #[cfg(all(feature = "workspace-intelligence-host", feature = "agent-runtime"))]
    #[test]
    fn a_rescan_refuses_every_workspace_the_catalogue_does_not_govern() {
        use WorkspaceIntelligenceHostUnsupportedScope as Unsupported;

        assert_eq!(
            rescan_scope_refusal(&InitialEnableRefusal::UnsupportedScope(
                Unsupported::RemoteScope
            ))
            .code(),
            "remote_workspace_unsupported"
        );
        for (scope, code) in [
            (Unsupported::AssistantWorkspace, "assistant_workspace"),
            (Unsupported::LegacyWorktreeReference, "legacy_worktree_reference"),
            (
                Unsupported::UnresolvedWorktreeParent,
                "unresolved_worktree_parent",
            ),
            (Unsupported::NonUtf8Root, "non_utf8_root"),
            (Unsupported::MalformedRecord, "malformed_record"),
        ] {
            assert_eq!(
                rescan_scope_refusal(&InitialEnableRefusal::UnsupportedScope(scope)).code(),
                code
            );
        }
        assert_eq!(
            rescan_scope_refusal(&InitialEnableRefusal::WorkspaceNotFound).code(),
            "workspace_not_found"
        );
        assert_eq!(
            rescan_scope_refusal(&InitialEnableRefusal::AnchorChanged).code(),
            "anchor_changed"
        );
    }

    /// One stored candidate of the fixtures, with every fact a surface renders.
    #[cfg(all(feature = "workspace-intelligence-host", feature = "agent-runtime"))]
    fn stored_candidate(
        candidate_id: &str,
        rule_text: &str,
        state: CandidateState,
    ) -> StoredCandidate {
        use openbitfun_services_core::workspace_intelligence_rules_candidate_store::{
            CandidateOrigin, CandidateProvenance, CandidateSourceKind,
        };
        StoredCandidate {
            candidate_id: candidate_id.to_owned(),
            rule_text: rule_text.to_owned(),
            provenance: vec![CandidateProvenance::prompt(
                "session-1",
                0,
                "turn-0",
                "message-0",
                "a".repeat(64),
            )],
            source_kind: CandidateSourceKind::Prompt,
            origin: CandidateOrigin::Ai,
            conflict_target_ids: Vec::new(),
            control_generation: 7,
            model_id: "model-1".to_owned(),
            source_revision: "source-revision-1".to_owned(),
            state,
            decided_at_revision: None,
        }
    }

    /// Blocks the regression where a scan code is renamed on its way to a surface, or where the
    /// counters are re-derived instead of carried: every field is the pass's own answer.
    #[cfg(all(feature = "workspace-intelligence-host", feature = "agent-runtime"))]
    #[test]
    fn a_scan_report_carries_the_pass_answers_verbatim() {
        for code in [
            "generated",
            "no_candidates",
            "no_input",
            "model_unresolvable",
            "scope_busy",
            "scope_not_intelligent",
            "invalid_reply",
            "store_refused",
            "provider_failed",
            "generation_timeout",
            "generation_cancelled",
            "unusable_reply",
            "control_unavailable",
            "workspace_unresolvable",
            "session_list_failed",
            "candidate_provenance_outside_page",
        ] {
            let mut pass = super::super::rules_pass::ScanReport::refused(code);
            pass.model_id = Some("model-1".to_owned());
            pass.sessions_listed = 3;
            pass.sessions_scanned = 2;
            pass.prompts_examined = 5;
            pass.answers_examined = 4;
            pass.prompts_sent = 5;
            pass.answers_sent = 4;
            pass.prompts_excluded = 1;
            pass.candidates = 2;
            pass.sessions_settled = 2;
            pass.sessions_pending = 1;
            pass.released = 1;
            pass.release_code = Some("checkpoint_mismatch".to_owned());
            pass.dedup_code = Some("provider_failed".to_owned());
            pass.store_code = Some("unknown_candidate".to_owned());

            let rendered = ScanReport::of(pass);

            assert_eq!(rendered.code, code, "a pass code is never rewritten");
            assert_eq!(rendered.model_id.as_deref(), Some("model-1"));
            assert_eq!(rendered.sessions_listed, 3);
            assert_eq!(rendered.sessions_scanned, 2);
            assert_eq!(rendered.prompts_examined, 5);
            assert_eq!(rendered.answers_examined, 4);
            assert_eq!(rendered.prompts_sent, 5);
            assert_eq!(rendered.answers_sent, 4);
            assert_eq!(rendered.prompts_excluded, 1);
            assert_eq!(rendered.candidates, 2);
            assert_eq!(rendered.sessions_settled, 2);
            assert_eq!(rendered.sessions_pending, 1);
            assert_eq!(rendered.released, 1);
            assert_eq!(rendered.release_code.as_deref(), Some("checkpoint_mismatch"));
            assert_eq!(rendered.dedup_code.as_deref(), Some("provider_failed"));
            assert_eq!(rendered.store_code.as_deref(), Some("unknown_candidate"));
        }
    }

    /// Blocks the listing offering a decided rule as pending, hiding an effective rule, or rendering
    /// a proposal a verdict retired as if it were approved.
    #[cfg(all(feature = "workspace-intelligence-host", feature = "agent-runtime"))]
    #[test]
    fn a_candidate_list_splits_pending_effective_and_retired() {
        use openbitfun_services_core::workspace_intelligence_rules_candidate_store::{
            CandidateState, DedupVerdict, EffectiveRule, EffectiveRuleSet, RetiredRule,
        };
        let stored = vec![
            stored_candidate("cand-pending", "run the focused test first", CandidateState::Pending),
            stored_candidate("cand-retired", "prefer unit tests twice", CandidateState::Pending),
            stored_candidate("cand-effective", "prefer unit tests", CandidateState::Approved),
            stored_candidate("cand-rejected", "prefer e2e tests", CandidateState::Rejected),
            stored_candidate("cand-revoked", "prefer no tests", CandidateState::Revoked),
        ];
        let fold = EffectiveRuleSet {
            effective: vec![EffectiveRule {
                candidate_id: "cand-effective".to_owned(),
                rule_text: "prefer unit tests".to_owned(),
            }],
            retired: vec![RetiredRule {
                candidate_id: "cand-retired".to_owned(),
                rule_text: "prefer unit tests twice".to_owned(),
                verdict: DedupVerdict::DuplicateOf("cand-effective".to_owned()),
                retired_to: "cand-effective".to_owned(),
            }],
        };

        let mut last_merge_ids = std::collections::BTreeMap::new();
        last_merge_ids.insert("cand-effective".to_owned(), "merge-1".to_owned());

        let view = CandidateListView::of(stored, &fold, &last_merge_ids);

        assert_eq!(
            view.pending
                .iter()
                .map(|row| row.candidate_id.as_str())
                .collect::<Vec<_>>(),
            vec!["cand-pending"]
        );
        assert_eq!(
            view.effective
                .iter()
                .map(|row| row.candidate_id.as_str())
                .collect::<Vec<_>>(),
            vec!["cand-effective"],
            "only the folded-in approval is effective"
        );
        assert_eq!(
            view.retired
                .iter()
                .map(|row| row.candidate_id.as_str())
                .collect::<Vec<_>>(),
            vec!["cand-retired"],
            "a proposal a verdict retired is reported, and it is not offered as pending"
        );
        assert_eq!(
            view.revoked
                .iter()
                .map(|row| row.candidate_id.as_str())
                .collect::<Vec<_>>(),
            vec!["cand-revoked"],
            "a withdrawn rule is reported as withdrawn, and nowhere else"
        );
        assert_eq!(
            view.retired[0].reason_code.as_deref(),
            Some("duplicate_of"),
            "a retired proposal carries the verdict that retired it"
        );
        assert_eq!(view.effective[0].reason_code, None);
        assert_eq!(
            view.effective[0].last_merge_id.as_deref(),
            Some("merge-1"),
            "a row names the merge the log says touched it"
        );
        assert_eq!(view.pending[0].last_merge_id, None);
        let row = &view.pending[0];
        assert_eq!(row.rule_text, "run the focused test first");
        assert_eq!(row.source_kind, "prompt");
        assert_eq!(row.model_id, "model-1");
        assert_eq!(row.control_generation, 7);
        assert_eq!(
            row.decided_at_revision, None,
            "a pending proposal has no decision revision"
        );
    }

    /// Blocks the regression where a decision code is invented, where a refusal is reported as an
    /// applied decision, or where the surface cannot tell whether the rule is now in effect.
    #[cfg(all(feature = "workspace-intelligence-host", feature = "agent-runtime"))]
    #[test]
    fn a_candidate_decision_maps_every_outcome() {
        use openbitfun_services_core::workspace_intelligence_rules_candidate_store::{
            CandidatesOutcome, CandidatesRefusal, EffectiveRule, EffectiveRuleSet,
        };
        let in_force = EffectiveRuleSet {
            effective: vec![EffectiveRule {
                candidate_id: "cand-1".to_owned(),
                rule_text: "one rule".to_owned(),
            }],
            retired: Vec::new(),
        };

        let approved = CandidateDecisionView::of(
            "cand-1",
            CandidateDecisionRequest::Approve,
            CandidatesOutcome::Applied { revision: 4 },
            &in_force,
        );
        assert_eq!(approved.code, "approved");
        assert_eq!(approved.state, "approved");
        assert_eq!(approved.revision, Some(4));
        assert!(approved.effective);

        let already = CandidateDecisionView::of(
            "cand-1",
            CandidateDecisionRequest::Approve,
            CandidatesOutcome::Replayed { revision: 4 },
            &in_force,
        );
        assert_eq!(already.code, "already_decided");
        assert_eq!(already.state, "approved");
        assert_eq!(already.revision, Some(4));

        let rejected = CandidateDecisionView::of(
            "cand-1",
            CandidateDecisionRequest::Reject,
            CandidatesOutcome::Applied { revision: 5 },
            &in_force,
        );
        assert_eq!(rejected.code, "rejected");
        assert_eq!(rejected.state, "rejected");
        assert_eq!(rejected.revision, Some(5));

        // A revoke is its own decision and its own code: a surface that rendered it as a rejection
        // could not say that a rule which had been in force was withdrawn.
        let withdrew = CandidateDecisionView::of(
            "cand-1",
            CandidateDecisionRequest::Revoke,
            CandidatesOutcome::Applied { revision: 6 },
            &EffectiveRuleSet::default(),
        );
        assert_eq!(withdrew.code, "revoked");
        assert_eq!(withdrew.state, "revoked");
        assert_eq!(withdrew.revision, Some(6));
        assert!(!withdrew.effective, "a withdrawn rule is not in force");

        for (refusal, code) in [
            (CandidatesRefusal::CandidateNotFound, "candidate_not_found"),
            (CandidatesRefusal::DecisionConflict, "decision_conflict"),
            (CandidatesRefusal::DuplicateCandidateConflict, "duplicate_candidate_conflict"),
        ] {
            let refused = CandidateDecisionView::of(
                "cand-1",
                CandidateDecisionRequest::Approve,
                CandidatesOutcome::Rejected(refusal),
                &in_force,
            );
            assert_eq!(refused.code, code, "a refusal keeps the store's own code");
            assert_eq!(refused.state, "unchanged", "a refusal settles nothing");
            assert_eq!(refused.revision, None, "a refusal writes no revision");
        }
    }

    /// Blocks the regression where a surface can send a decision this tree does not have, or where
    /// the three decisions stop being spelled the way the request documents them.
    #[test]
    fn a_decision_value_parses_to_its_own_decision_and_nothing_else() {
        for (code, decision) in [
            ("approve", CandidateDecisionRequest::Approve),
            ("reject", CandidateDecisionRequest::Reject),
            ("revoke", CandidateDecisionRequest::Revoke),
        ] {
            assert_eq!(CandidateDecisionRequest::parse(code), Some(decision));
            assert_eq!(decision.code(), code);
        }
        for unknown in ["", " ", "Approve", "approved", "revoked", "delete", "revoke "] {
            assert_eq!(
                CandidateDecisionRequest::parse(unknown),
                None,
                "only the three documented values are decisions"
            );
        }
        assert_eq!(
            CANDIDATE_UNKNOWN_DECISION_CODE, "unknown_candidate_decision",
            "the refusal of an unknown value is its own stable code"
        );
    }

    /// Blocks the regression where the scan, the listing or the decision reaches storage for a
    /// workspace this host does not govern, or where an off scope is read anyway.
    ///
    /// The real host, the real catalogue and the real stores: an OFF workspace answers its tier code
    /// and leaves no sidecar, candidate or answer document behind; a governed one lists and settles
    /// a real candidate document without any model call.
    #[cfg(all(feature = "workspace-intelligence-host", feature = "test-support"))]
    #[tokio::test]
    async fn the_scan_listing_and_decision_gate_on_the_scope_they_are_given() {
        use openbitfun_services_core::runtime_ownership::RuntimeDeployment;
        use openbitfun_services_core::workspace_intelligence_rules_candidate_store::{
            record_pending_candidates, CandidateProvenance, PendingCandidate,
        };

        use super::super::host::WorkspaceIntelligenceHost;
        use super::super::host_fixture::{
            disable_workspace, seed_local_workspace, test_path_manager,
        };
        use super::super::policy::CONTROL_SCHEMA_VERSION;
        use super::super::WorkspaceIntelligenceHostSurface;

        const WORKSPACE_ID: &str = "workspace-app";

        let temp = tempfile::tempdir().expect("temporary root");
        let paths = test_path_manager(&temp.path().join("user"));
        seed_local_workspace(&paths, WORKSPACE_ID, &temp.path().join("workspace"))
            .await
            .expect("seed one local workspace");
        disable_workspace(&paths, WORKSPACE_ID, None)
            .await
            .expect("seed one off record");
        let host = WorkspaceIntelligenceHost::bootstrap(
            std::sync::Arc::clone(&paths),
            None,
            WorkspaceIntelligenceHostSurface::Desktop,
            RuntimeDeployment::Embedded,
        )
        .await;
        let app = host.app();

        // An OFF scope is refused by its tier before a store is opened or a model is resolved.
        let refused = app
            .scan_rules(WORKSPACE_ID)
            .await
            .expect_err("an off scope is refused");
        assert_eq!(refused.code(), "scope_not_intelligent");
        assert!(!paths.workspace_intelligence_rules_sidecar_dir().exists());
        assert!(!paths
            .workspace_intelligence_rules_candidates_dir()
            .exists());

        // A workspace this host does not govern is refused with the catalogue's own code, and the
        // remote class with the one code that says this build cannot scan it.
        assert_eq!(
            app.scan_rules("workspace-absent")
                .await
                .expect_err("an unknown workspace is refused")
                .code(),
            "workspace_not_found"
        );

        // A governed scope with a real candidate document lists and settles it, with no model call.
        let scope = super::super::scoped_read_io::resolve_scope_handle(&paths, WORKSPACE_ID)
            .await
            .expect("the scope resolves")
            .1;
        let scope_id = scope.as_str();
        let root = paths.workspace_intelligence_rules_candidates_dir();
        let pending = PendingCandidate::content_addressed(
            "run the focused test first",
            vec![CandidateProvenance::prompt(
                "session-1",
                0,
                "turn-0",
                "message-0",
                "a".repeat(64),
            )],
            Vec::new(),
        );
        record_pending_candidates(
            &root,
            &scope_id,
            WORKSPACE_ID,
            CONTROL_SCHEMA_VERSION as u64 + 6,
            "model-1",
            "source-revision-1",
            std::slice::from_ref(&pending),
        )
        .await
        .expect("record one pending candidate");

        let listed = app
            .list_rule_candidates(WORKSPACE_ID)
            .await
            .expect("the listing reads");
        assert_eq!(listed.pending.len(), 1);
        assert!(listed.effective.is_empty());
        assert_eq!(listed.pending[0].rule_text, "run the focused test first");
        assert_eq!(listed.pending[0].model_id, "model-1");

        let decided = app
            .decide_rule_candidate(
                WORKSPACE_ID,
                &pending.candidate_id,
                CandidateDecisionRequest::Approve,
            )
            .await
            .expect("the approval settles");
        assert_eq!(decided.code, "approved");
        assert_eq!(decided.state, "approved");
        assert!(decided.effective, "an approval is effective at once");

        let listed = app
            .list_rule_candidates(WORKSPACE_ID)
            .await
            .expect("the listing reads again");
        assert!(listed.pending.is_empty());
        assert_eq!(listed.effective.len(), 1);
        assert_eq!(listed.effective[0].candidate_id, pending.candidate_id);

        // The same decision again is answered, not rewritten; a contradictory one is refused.
        let again = app
            .decide_rule_candidate(
                WORKSPACE_ID,
                &pending.candidate_id,
                CandidateDecisionRequest::Approve,
            )
            .await
            .expect("a repeated approval is answered");
        assert_eq!(again.code, "already_decided");
        let contradicted = app
            .decide_rule_candidate(
                WORKSPACE_ID,
                &pending.candidate_id,
                CandidateDecisionRequest::Reject,
            )
            .await
            .expect("a contradictory decision is an answer, not a fault");
        assert_eq!(contradicted.code, "decision_conflict");
        assert_eq!(contradicted.state, "unchanged");
        assert_eq!(contradicted.revision, None);
        assert!(
            contradicted.effective,
            "the approved rule is still the one in effect"
        );
        let unknown = app
            .decide_rule_candidate(
                WORKSPACE_ID,
                "cand-absent",
                CandidateDecisionRequest::Approve,
            )
            .await
            .expect("an unknown candidate is an answer, not a fault");
        assert_eq!(unknown.code, "candidate_not_found");
        assert!(!unknown.effective);
    }

    /// Blocks the regression where a dedup verdict takes an approved rule out of force, where a
    /// revoke is not reachable, or where the listing keeps a withdrawn rule in `effective`.
    #[cfg(all(feature = "workspace-intelligence-host", feature = "test-support"))]
    #[tokio::test]
    async fn only_a_revoke_takes_an_approved_rule_out_of_force() {
        use openbitfun_services_core::runtime_ownership::RuntimeDeployment;
        use openbitfun_services_core::workspace_intelligence_rules_candidate_store::{
            read_effective_set, record_dedup_increments, record_pending_candidates,
            CandidateProvenance, DedupIncrement, DedupVerdict, PendingCandidate,
        };

        use super::super::host::WorkspaceIntelligenceHost;
        use super::super::host_fixture::{
            disable_workspace, seed_local_workspace, test_path_manager,
        };
        use super::super::policy::CONTROL_SCHEMA_VERSION;
        use super::super::WorkspaceIntelligenceHostSurface;

        const WORKSPACE_ID: &str = "workspace-revoke";

        let temp = tempfile::tempdir().expect("temporary root");
        let paths = test_path_manager(&temp.path().join("user"));
        seed_local_workspace(&paths, WORKSPACE_ID, &temp.path().join("workspace"))
            .await
            .expect("seed one local workspace");
        // The anchor and the control record are what name this host's scope; a decision does not
        // need an intelligent workspace, only a governed one.
        disable_workspace(&paths, WORKSPACE_ID, None)
            .await
            .expect("seed one off record");
        let host = WorkspaceIntelligenceHost::bootstrap(
            std::sync::Arc::clone(&paths),
            None,
            WorkspaceIntelligenceHostSurface::Desktop,
            RuntimeDeployment::Embedded,
        )
        .await;
        let app = host.app();

        let scope = super::super::scoped_read_io::resolve_scope_handle(&paths, WORKSPACE_ID)
            .await
            .expect("the scope resolves")
            .1;
        let scope_id = scope.as_str();
        let root = paths.workspace_intelligence_rules_candidates_dir();
        let generation = CONTROL_SCHEMA_VERSION as u64 + 6;
        let mut recorded = Vec::new();
        for (index, statement) in ["prefer unit tests", "prefer integration tests"]
            .into_iter()
            .enumerate()
        {
            let candidate = PendingCandidate::content_addressed(
                statement,
                vec![CandidateProvenance::prompt(
                    "session-1",
                    index,
                    format!("turn-{index}"),
                    format!("message-{index}"),
                    "a".repeat(64),
                )],
                Vec::new(),
            );
            record_pending_candidates(
                &root,
                &scope_id,
                WORKSPACE_ID,
                generation,
                "model-1",
                "source-revision-1",
                std::slice::from_ref(&candidate),
            )
            .await
            .expect("record one pending candidate");
            recorded.push(candidate.candidate_id);
        }
        let (withdrawn, kept) = (recorded[0].clone(), recorded[1].clone());
        for candidate_id in [&withdrawn, &kept] {
            let view = app
                .decide_rule_candidate(
                    WORKSPACE_ID,
                    candidate_id,
                    CandidateDecisionRequest::Approve,
                )
                .await
                .expect("the approval settles");
            assert_eq!(view.code, "approved");
            assert!(view.effective);
        }
        assert_eq!(
            read_effective_set(&root, &scope_id, WORKSPACE_ID)
                .await
                .expect("the fold reads")
                .effective
                .len(),
            2,
            "both approvals are in force"
        );

        // A verdict that would retire a *proposal* cannot retire an approved rule.
        record_dedup_increments(
            &root,
            &scope_id,
            WORKSPACE_ID,
            "model-1",
            "source-revision-2",
            &[DedupIncrement {
                candidate_id: withdrawn.clone(),
                verdict: DedupVerdict::DuplicateOf(kept.clone()),
            }],
        )
        .await
        .expect("the verdict is appended");
        let listed = app
            .list_rule_candidates(WORKSPACE_ID)
            .await
            .expect("the listing reads");
        assert_eq!(
            listed.effective.len(),
            2,
            "a duplicate-of verdict never takes an approved rule out of force"
        );
        assert!(listed.retired.is_empty());

        // The human revoke is the one path that does.
        let revoked = app
            .decide_rule_candidate(
                WORKSPACE_ID,
                &withdrawn,
                CandidateDecisionRequest::Revoke,
            )
            .await
            .expect("the revoke settles");
        assert_eq!(revoked.code, "revoked");
        assert_eq!(revoked.state, "revoked");
        assert!(revoked.revision.is_some(), "the withdrawal is recorded");
        assert!(!revoked.effective, "a withdrawn rule is out of force");

        let listed = app
            .list_rule_candidates(WORKSPACE_ID)
            .await
            .expect("the listing reads again");
        assert_eq!(listed.effective.len(), 1, "only the kept rule is in force");
        assert_eq!(listed.effective[0].candidate_id, kept);
        assert!(
            !listed
                .effective
                .iter()
                .chain(listed.pending.iter())
                .chain(listed.retired.iter())
                .any(|view| view.candidate_id == withdrawn),
            "a withdrawn rule is decided, so it is offered nowhere"
        );

        let repeated = app
            .decide_rule_candidate(
                WORKSPACE_ID,
                &withdrawn,
                CandidateDecisionRequest::Revoke,
            )
            .await
            .expect("a repeated revoke is answered");
        assert_eq!(repeated.code, "already_decided");
        assert!(!repeated.effective);

        // A revoke is only ever a withdrawal of an approval, never a way out of a pending proposal.
        let proposal = PendingCandidate::content_addressed(
            "never approved at all",
            vec![CandidateProvenance::prompt(
                "session-1",
                2,
                "turn-2",
                "message-2",
                "a".repeat(64),
            )],
            Vec::new(),
        );
        record_pending_candidates(
            &root,
            &scope_id,
            WORKSPACE_ID,
            generation,
            "model-1",
            "source-revision-3",
            std::slice::from_ref(&proposal),
        )
        .await
        .expect("record one more proposal");
        let conflicted = app
            .decide_rule_candidate(
                WORKSPACE_ID,
                &proposal.candidate_id,
                CandidateDecisionRequest::Revoke,
            )
            .await
            .expect("a revoke of a proposal is an answer, not a fault");
        assert_eq!(conflicted.code, "decision_conflict");
        assert_eq!(conflicted.state, "unchanged");
        assert!(!conflicted.effective);
    }

    /// A workspace this host does not govern is refused by the admission, not by the registration:
    /// the registration is taken only for a scope that can actually be written, so a remote
    /// workspace answers its own refusal instead of `scope_busy`, and a refused call never takes
    /// (and so never blocks) the registration another workspace's scan needs.
    #[cfg(all(feature = "workspace-intelligence-host", feature = "test-support"))]
    #[tokio::test]
    async fn a_rule_entry_refuses_a_foreign_scope_before_it_takes_its_registration() {
        use openbitfun_services_core::runtime_ownership::RuntimeDeployment;

        use super::super::host::WorkspaceIntelligenceHost;
        use super::super::host_fixture::{
            enable_workspace, seed_assistant_workspace, seed_local_workspace, seed_remote_workspace,
            test_path_manager,
        };
        use super::super::scoped_read_io::resolve_scope_handle;
        use super::super::WorkspaceIntelligenceHostSurface;

        const WORKSPACE_ID: &str = "workspace-pass-local";
        const REMOTE_ID: &str = "workspace-pass-remote";
        const ASSISTANT_ID: &str = "workspace-pass-assistant";

        let temp = tempfile::tempdir().expect("temporary root");
        let paths = test_path_manager(&temp.path().join("user"));
        seed_local_workspace(&paths, WORKSPACE_ID, &temp.path().join("workspace"))
            .await
            .expect("seed one local workspace");
        // The anchor and the control record are what make this scope governed, so it is the one
        // scope whose write can reach a registration.
        enable_workspace(&paths, WORKSPACE_ID)
            .await
            .expect("the local scope enables");
        seed_remote_workspace(&paths, REMOTE_ID).await;
        seed_assistant_workspace(&paths, ASSISTANT_ID, &temp.path().join("assistant"))
            .await
            .expect("seed one assistant workspace");
        let host = WorkspaceIntelligenceHost::bootstrap(
            std::sync::Arc::clone(&paths),
            None,
            WorkspaceIntelligenceHostSurface::Desktop,
            RuntimeDeployment::Embedded,
        )
        .await;
        let app = host.app();
        let scope = resolve_scope_handle(&paths, WORKSPACE_ID)
            .await
            .expect("the governed scope resolves")
            .1;

        // The governed scope's own pass is running: a governed write of that scope would answer
        // `scope_busy`, and that is exactly the answer these three scopes must NOT give, because
        // their admission decides first.
        let pass = host
            .try_begin_exclusive_pass(&scope.as_str())
            .expect("the registration is free before this test takes it");

        assert_eq!(
            app.add_workspace_rule(REMOTE_ID, "prefer unit tests")
                .await
                .expect_err("a remote workspace is refused")
                .code(),
            "remote_workspace_unsupported",
            "the remote refusal is not preempted by the registration"
        );
        assert_eq!(
            app.add_workspace_rule("workspace-pass-absent", "prefer unit tests")
                .await
                .expect_err("an unknown workspace is refused")
                .code(),
            "workspace_not_found",
            "a scope this catalogue does not hold never reaches a registration either"
        );
        let assistant = app
            .add_workspace_rule(ASSISTANT_ID, "prefer unit tests")
            .await
            .expect_err("an assistant workspace is refused");
        assert_ne!(
            assistant.code(),
            "scope_busy",
            "a scope of another class answers its own refusal, never the registration's code"
        );

        // And the registration is still held: a governed write of that very scope answers
        // `scope_busy`, so the assertions above were not passing because it was somehow free.
        assert_eq!(
            app.add_workspace_rule(WORKSPACE_ID, "prefer unit tests")
                .await
                .expect("a busy scope answers, it does not fail")
                .code,
            "scope_busy"
        );
        drop(pass);
    }

    /// The workspace every merge case runs against.
    const MERGE_WORKSPACE_ID: &str = "workspace-merge";

    /// A human rule is in force with no model, no classification and no approval step - and the
    /// learning threshold is untouched by that: scanning and merging this baseline scope still
    /// answer `scope_not_intelligent`.
    ///
    /// The real catalogue, the real anchor, the real control record and the real candidate store:
    /// adding a rule reaches no model, so nothing here needs a double.
    #[cfg(all(feature = "workspace-intelligence-host", feature = "test-support"))]
    #[tokio::test]
    async fn a_human_rule_is_effective_at_once_and_writes_exactly_one_document_write() {
        use openbitfun_services_core::runtime_ownership::RuntimeDeployment;

        use super::super::host::WorkspaceIntelligenceHost;
        use super::super::host_fixture::{
            enable_workspace, seed_local_workspace, test_path_manager,
        };
        use super::super::WorkspaceIntelligenceHostSurface;

        const WORKSPACE_ID: &str = "workspace-human-rule";

        let temp = tempfile::tempdir().expect("temporary root");
        let paths = test_path_manager(&temp.path().join("user"));
        seed_local_workspace(&paths, WORKSPACE_ID, &temp.path().join("workspace"))
            .await
            .expect("seed one local workspace");
        // On, and nothing else: no model reference anywhere, so this scope is `baseline`.
        enable_workspace(&paths, WORKSPACE_ID)
            .await
            .expect("the scope enables");
        let host = WorkspaceIntelligenceHost::bootstrap(
            std::sync::Arc::clone(&paths),
            None,
            WorkspaceIntelligenceHostSurface::Desktop,
            RuntimeDeployment::Embedded,
        )
        .await;
        let app = host.app();

        // The text is stored exactly as it was typed: no trim, no normalisation.
        let text = "  never edit generated files by hand  ";
        let added = app
            .add_workspace_rule(WORKSPACE_ID, text)
            .await
            .expect("a human rule is written");
        assert_eq!(added.code, "rule_added");
        assert_eq!(added.origin.as_deref(), Some("human"));
        assert_eq!(added.state.as_deref(), Some("approved"));
        assert_eq!(added.rule_text.as_deref(), Some(text), "verbatim");
        assert_eq!(added.revision, Some(1), "one generation, one write");
        let candidate_id = added.candidate_id.clone().expect("the rule has an id");

        let listed = app
            .list_rule_candidates(WORKSPACE_ID)
            .await
            .expect("the listing reads");
        assert!(listed.pending.is_empty(), "a human rule is not a proposal");
        assert_eq!(listed.effective.len(), 1, "it is in force at once");
        assert_eq!(listed.effective[0].candidate_id, candidate_id);
        assert_eq!(listed.effective[0].origin, "human");
        assert_eq!(listed.effective[0].source_kind, "human");
        assert_eq!(listed.effective[0].rule_text, text);
        assert_eq!(listed.effective[0].model_id, "", "no model produced it");

        // The same text again is the same content-addressed rule: answered, not written.
        let scope = super::super::scoped_read_io::resolve_scope_handle(&paths, WORKSPACE_ID)
            .await
            .expect("the scope resolves")
            .1;
        let document = paths
            .workspace_intelligence_rules_candidates_dir()
            .join("rules-candidates")
            .join(format!(
                "{:x}.json",
                <sha2::Sha256 as sha2::Digest>::digest(scope.as_str().as_bytes())
            ));
        let before = std::fs::read(&document).expect("the document reads");
        let replayed = app
            .add_workspace_rule(WORKSPACE_ID, text)
            .await
            .expect("a replay is answered");
        assert_eq!(replayed.code, "already_added");
        assert_eq!(replayed.candidate_id.as_deref(), Some(candidate_id.as_str()));
        assert_eq!(replayed.state.as_deref(), Some("approved"));
        assert_eq!(std::fs::read(&document).expect("the document reads"), before);

        // A refusal writes nothing at all, not even a blank rule.
        assert_eq!(
            app.add_workspace_rule(WORKSPACE_ID, "   ")
                .await
                .expect("a blank rule is an answer, not a fault")
                .code,
            "blank_rule"
        );
        let over_long = "x".repeat(
            openbitfun_services_core::workspace_intelligence_rules_candidate_store::MAX_HUMAN_RULE_BYTES
                + 1,
        );
        let refused = app
            .add_workspace_rule(WORKSPACE_ID, &over_long)
            .await
            .expect("an over-long rule is an answer, not a fault");
        assert_eq!(refused.code, "rule_too_long");
        assert_eq!(refused.candidate_id, None, "a refusal has no row");
        assert_eq!(std::fs::read(&document).expect("the document reads"), before);

        // Learning is untouched by any of this: a baseline scope still cannot scan or merge.
        assert_eq!(
            app.scan_rules(WORKSPACE_ID)
                .await
                .expect_err("a baseline scope does not scan")
                .code(),
            "scope_not_intelligent"
        );
        assert_eq!(
            app.merge_pending_rules(WORKSPACE_ID)
                .await
                .expect_err("a baseline scope does not merge")
                .code(),
            "scope_not_intelligent"
        );
    }

    /// The offline merge rechecks the scope at its write: a scope switched off while the classifier
    /// ran refuses the whole merge, applies nothing and keeps the proposal pending.
    ///
    /// The anchor, the control record and the candidate store are the real ones, so the fence this
    /// drives is the production [`ControlMergeFence`]; only the classifier is stated.
    #[cfg(all(feature = "workspace-intelligence-host", feature = "test-support"))]
    #[tokio::test]
    async fn a_merge_refuses_a_scope_that_moved_while_the_classifier_ran() {
        use openbitfun_services_core::runtime_ownership::RuntimeDeployment;
        use openbitfun_services_core::workspace_intelligence_rules_candidate_store::{
            read_candidates, read_merges, record_pending_candidates, CandidateProvenance,
            CandidateState, DedupIncrement, DedupVerdict, PendingCandidate,
        };

        use super::super::host::WorkspaceIntelligenceHost;
        use super::super::host_fixture::{
            disable_workspace, enable_workspace, seed_local_workspace, test_path_manager,
        };
        use super::super::rules_dedup::{DedupError, DedupRequest, DedupVerdicts, RulesSemanticDedup};
        use super::super::WorkspaceIntelligenceHostSurface;

        const WORKSPACE_ID: &str = "workspace-merge-moved";
        const MODEL: &str = "workspace-model-merge";

        /// A classifier that closes the scope before it answers, which is exactly the window the
        /// recheck exists for: the model call finished and the write did not happen yet.
        struct ClosingDedup {
            paths: std::sync::Arc<crate::infrastructure::PathManager>,
        }

        #[async_trait::async_trait]
        impl RulesSemanticDedup for ClosingDedup {
            async fn classify(&self, request: DedupRequest) -> Result<DedupVerdicts, DedupError> {
                disable_workspace(self.paths.as_ref(), WORKSPACE_ID, Some(MODEL))
                    .await
                    .expect("the concurrent switch closes the scope");
                Ok(DedupVerdicts {
                    increments: request
                        .candidates
                        .iter()
                        .map(|candidate| DedupIncrement {
                            candidate_id: candidate.candidate_id.clone(),
                            verdict: DedupVerdict::Unique,
                        })
                        .collect(),
                })
            }
        }

        let temp = tempfile::tempdir().expect("temporary root");
        let paths = test_path_manager(&temp.path().join("user"));
        seed_local_workspace(&paths, WORKSPACE_ID, &temp.path().join("workspace"))
            .await
            .expect("seed one local workspace");
        // An explicit model reference is what makes the scope intelligent, the only tier a merge is
        // admitted for; the disabled state it is written with is the state the enable starts from.
        disable_workspace(&paths, WORKSPACE_ID, Some(MODEL))
            .await
            .expect("seed the model reference");
        enable_workspace(&paths, WORKSPACE_ID)
            .await
            .expect("the scope enables");
        let host = WorkspaceIntelligenceHost::bootstrap(
            std::sync::Arc::clone(&paths),
            None,
            WorkspaceIntelligenceHostSurface::Desktop,
            RuntimeDeployment::Embedded,
        )
        .await;
        let app = host.app();

        let scope = super::super::scoped_read_io::resolve_scope_handle(&paths, WORKSPACE_ID)
            .await
            .expect("the scope resolves")
            .1;
        let root = paths.workspace_intelligence_rules_candidates_dir();
        let proposed = PendingCandidate::content_addressed(
            "run the focused test first",
            vec![CandidateProvenance::prompt(
                "session-1",
                0,
                "turn-0",
                "message-0",
                "a".repeat(64),
            )],
            Vec::new(),
        );
        record_pending_candidates(
            &root,
            &scope.as_str(),
            WORKSPACE_ID,
            1,
            MODEL,
            "scan-1",
            std::slice::from_ref(&proposed),
        )
        .await
        .expect("the proposal records");

        let merging = app
            .merge_pending_rules_with_dedup(
                WORKSPACE_ID,
                &ClosingDedup {
                    paths: std::sync::Arc::clone(&paths),
                },
                std::time::Duration::from_secs(30),
            )
            .await
            .expect("a refused merge is an answer, not a fault");

        assert_eq!(merging.code, "control_generation_conflict");
        assert!(merging.applied.is_empty(), "nothing is applied");
        assert!(
            read_merges(&root, &scope.as_str(), WORKSPACE_ID)
                .await
                .expect("the merge log reads")
                .is_empty(),
            "no audit entry claims a merge that never happened"
        );
        let stored = read_candidates(&root, &scope.as_str(), WORKSPACE_ID)
            .await
            .expect("the candidates read")
            .expect("the document exists");
        let row = stored
            .candidates
            .iter()
            .find(|candidate| candidate.candidate_id == proposed.candidate_id)
            .expect("the proposal is stored");
        assert_eq!(
            row.state,
            CandidateState::Pending,
            "the refusal neither applies nor deletes the proposal"
        );
    }
    /// An off workspace is injected nothing, so a rule written into it would be a write nothing
    /// reads: the entry answers `scope_off` and touches no store. A remote workspace is refused
    /// before any work, so a rule is never written into the local store as a substitute.
    #[cfg(all(feature = "workspace-intelligence-host", feature = "test-support"))]
    #[tokio::test]
    async fn a_rule_entry_gates_on_the_switch_and_refuses_a_remote_workspace() {
        use openbitfun_services_core::runtime_ownership::RuntimeDeployment;

        use super::super::host::WorkspaceIntelligenceHost;
        use super::super::host_fixture::{
            disable_workspace, seed_local_workspace, seed_remote_workspace, test_path_manager,
        };
        use super::super::WorkspaceIntelligenceHostSurface;

        const WORKSPACE_ID: &str = "workspace-rule-off";
        const REMOTE_ID: &str = "workspace-rule-remote";

        let temp = tempfile::tempdir().expect("temporary root");
        let paths = test_path_manager(&temp.path().join("user"));
        seed_local_workspace(&paths, WORKSPACE_ID, &temp.path().join("workspace"))
            .await
            .expect("seed one local workspace");
        disable_workspace(&paths, WORKSPACE_ID, None)
            .await
            .expect("seed one off record");
        seed_remote_workspace(&paths, REMOTE_ID).await;
        let host = WorkspaceIntelligenceHost::bootstrap(
            std::sync::Arc::clone(&paths),
            None,
            WorkspaceIntelligenceHostSurface::Desktop,
            RuntimeDeployment::Embedded,
        )
        .await;
        let app = host.app();

        let off = app
            .add_workspace_rule(WORKSPACE_ID, "prefer unit tests")
            .await
            .expect("an off scope is an answer, not a fault");
        assert_eq!(off.code, "scope_off");
        assert_eq!(off.candidate_id, None);
        assert!(
            !paths
                .workspace_intelligence_rules_candidates_dir()
                .exists(),
            "an off scope's rule write creates no store"
        );

        assert_eq!(
            app.add_workspace_rule(REMOTE_ID, "prefer unit tests")
                .await
                .expect_err("a remote workspace is refused")
                .code(),
            "remote_workspace_unsupported"
        );
        assert!(
            !paths
                .workspace_intelligence_rules_candidates_dir()
                .exists(),
            "a refused remote workspace writes nothing locally"
        );
    }

    /// A host over one enabled workspace whose control record names one explicit model.
    ///
    /// Everything is real - the persisted catalogue, the anchor, the control record and the
    /// candidate store - because the point of these cases is that the *product* path reaches the
    /// merge. Only the classifier is a double, since a merge is the one step that would otherwise
    /// reach a model.
    #[cfg(all(
        feature = "workspace-intelligence-host",
        feature = "agent-runtime",
        feature = "test-support"
    ))]
    async fn merge_fixture() -> (
        tempfile::TempDir,
        std::sync::Arc<crate::infrastructure::PathManager>,
        WorkspaceIntelligenceApp,
    ) {
        use openbitfun_services_core::runtime_ownership::RuntimeDeployment;
        use openbitfun_services_core::workspace_intelligence_store::{
            ControlFieldUpdate, ControlGenerationExpectation, WorkspaceIntelligenceControlPatch,
            WorkspaceIntelligenceStore,
        };

        use super::super::host::WorkspaceIntelligenceHost;
        use super::super::host_fixture::{
            enable_workspace, seed_local_workspace, test_path_manager,
        };
        use super::super::policy::CONTROL_SCHEMA_VERSION;
        use super::super::WorkspaceIntelligenceHostSurface;

        let temp = tempfile::tempdir().expect("temporary root");
        let paths = test_path_manager(&temp.path().join("user"));
        seed_local_workspace(&paths, MERGE_WORKSPACE_ID, &temp.path().join("workspace"))
            .await
            .expect("seed one local workspace");
        enable_workspace(&paths, MERGE_WORKSPACE_ID)
            .await
            .expect("the scope enables");
        // A scope is `Intelligent` once its record names an explicit model, and a merge reads that
        // same reference: without one the call answers `scope_not_intelligent`, which is exactly
        // what the off-scope case asserts.
        let scope = super::super::scoped_read_io::resolve_scope_handle(&paths, MERGE_WORKSPACE_ID)
            .await
            .expect("the scope resolves")
            .1
            .as_str()
            .to_owned();
        let control = WorkspaceIntelligenceStore::new(
            paths.workspace_intelligence_control_dir(),
            vec![CONTROL_SCHEMA_VERSION],
        );
        let generation = control
            .read(&scope)
            .await
            .expect("the control record reads")
            .expect("the control record exists")
            .control_generation;
        control
            .update(
                &scope,
                ControlGenerationExpectation::Exactly(generation),
                WorkspaceIntelligenceControlPatch {
                    model_ref: ControlFieldUpdate::Set("workspace-model".to_owned()),
                    ..Default::default()
                },
            )
            .await
            .expect("the reference is stored");
        let host = WorkspaceIntelligenceHost::bootstrap(
            std::sync::Arc::clone(&paths),
            None,
            WorkspaceIntelligenceHostSurface::Desktop,
            RuntimeDeployment::Embedded,
        )
        .await;
        let app = host.app();
        (temp, paths, app)
    }

    /// The store's own names, spelled once for the doubles below.
    #[cfg(all(
        feature = "workspace-intelligence-host",
        feature = "agent-runtime",
        feature = "test-support"
    ))]
    use openbitfun_services_core::workspace_intelligence_rules_candidate_store::{
        CandidateProvenance as MergeProvenance, DedupVerdict as MergeVerdict,
        PendingCandidate as MergeProposal,
    };

    /// One proposal resting on one prompt of one Session.
    #[cfg(all(
        feature = "workspace-intelligence-host",
        feature = "agent-runtime",
        feature = "test-support"
    ))]
    fn merge_candidate(rule_text: &str, turn: usize) -> MergeProposal {
        MergeProposal::content_addressed(
            rule_text,
            vec![MergeProvenance::prompt(
                "session-1",
                turn,
                format!("turn-{turn}"),
                format!("message-{turn}"),
                "a".repeat(64),
            )],
            Vec::new(),
        )
    }

    /// The bytes of the one candidate document a scope holds.
    #[cfg(all(
        feature = "workspace-intelligence-host",
        feature = "agent-runtime",
        feature = "test-support"
    ))]
    fn candidate_document_bytes(root: &std::path::Path) -> Vec<u8> {
        let mut files = std::fs::read_dir(root.join("rules-candidates"))
            .expect("the candidate root exists")
            .flatten()
            .map(|entry| entry.path())
            // The store keeps its lock beside the document; only the document is the comparison.
            .filter(|path| path.extension().is_some_and(|extension| extension == "json"))
            .collect::<Vec<_>>();
        files.sort();
        assert_eq!(files.len(), 1, "one scope, one document");
        std::fs::read(&files[0]).expect("the document reads")
    }

    /// A classifier that answers a scripted verdict per candidate id.
    #[cfg(all(
        feature = "workspace-intelligence-host",
        feature = "agent-runtime",
        feature = "test-support"
    ))]
    struct ScriptedDedup {
        verdicts: Vec<(String, MergeVerdict)>,
    }

    #[cfg(all(
        feature = "workspace-intelligence-host",
        feature = "agent-runtime",
        feature = "test-support"
    ))]
    #[async_trait::async_trait]
    impl super::super::rules_dedup::RulesSemanticDedup for ScriptedDedup {
        async fn classify(
            &self,
            request: super::super::rules_dedup::DedupRequest,
        ) -> Result<super::super::rules_dedup::DedupVerdicts, super::super::rules_dedup::DedupError>
        {
            use openbitfun_services_core::workspace_intelligence_rules_candidate_store::{
                DedupIncrement, DedupVerdict,
            };
            Ok(super::super::rules_dedup::DedupVerdicts {
                increments: request
                    .candidates
                    .iter()
                    .map(|rule| DedupIncrement {
                        candidate_id: rule.candidate_id.clone(),
                        verdict: self
                            .verdicts
                            .iter()
                            .find(|(candidate_id, _)| *candidate_id == rule.candidate_id)
                            .map(|(_, verdict)| verdict.clone())
                            .unwrap_or(DedupVerdict::Unique),
                    })
                    .collect(),
            })
        }
    }

    /// A classifier that never answers, so a case can prove the merge does not wait for one.
    #[cfg(all(
        feature = "workspace-intelligence-host",
        feature = "agent-runtime",
        feature = "test-support"
    ))]
    struct HungDedup;

    #[cfg(all(
        feature = "workspace-intelligence-host",
        feature = "agent-runtime",
        feature = "test-support"
    ))]
    #[async_trait::async_trait]
    impl super::super::rules_dedup::RulesSemanticDedup for HungDedup {
        async fn classify(
            &self,
            _request: super::super::rules_dedup::DedupRequest,
        ) -> Result<super::super::rules_dedup::DedupVerdicts, super::super::rules_dedup::DedupError>
        {
            std::future::pending().await
        }
    }

    /// Blocks the regression where a merge becomes reachable only from a test, or where the
    /// product path answers a code that hides what happened.
    ///
    /// One unique proposal and one that restates an effective rule: only the unique one is applied,
    /// the other stays a proposal with its own reason, and the store's effective set says the same.
    #[cfg(all(
        feature = "workspace-intelligence-host",
        feature = "agent-runtime",
        feature = "test-support"
    ))]
    #[tokio::test]
    async fn a_merge_applies_only_the_certainly_unique_rule() {
        use openbitfun_services_core::workspace_intelligence_rules_candidate_store::{
            read_effective_set, record_pending_candidates, DedupVerdict,
        };

        let (_temp, paths, app) = merge_fixture().await;
        let root = paths.workspace_intelligence_rules_candidates_dir();
        let scope = super::super::scoped_read_io::resolve_scope_handle(&paths, MERGE_WORKSPACE_ID)
            .await
            .expect("the scope resolves")
            .1
            .as_str()
            .to_owned();
        let unique = merge_candidate("run the focused test first", 0);
        let restating = merge_candidate("always run the focused test first", 1);
        record_pending_candidates(
            &root,
            &scope,
            MERGE_WORKSPACE_ID,
            1,
            "workspace-model",
            "source-revision",
            &[unique.clone(), restating.clone()],
        )
        .await
        .expect("two proposals are recorded");

        let dedup = ScriptedDedup {
            verdicts: vec![
                (unique.candidate_id.clone(), DedupVerdict::Unique),
                (
                    restating.candidate_id.clone(),
                    DedupVerdict::EquivalentTo("already-effective".to_owned()),
                ),
            ],
        };
        let view = app
            .merge_pending_rules_with_dedup(
                MERGE_WORKSPACE_ID,
                &dedup,
                std::time::Duration::from_secs(5),
            )
            .await
            .expect("the workspace is governed, so the merge runs");

        assert_eq!(view.code, "merged");
        assert_eq!(view.applied, vec![unique.candidate_id.clone()]);
        assert_eq!(view.proposals.len(), 1);
        assert_eq!(view.proposals[0].candidate_id, restating.candidate_id);
        assert_eq!(view.proposals[0].reason_code, "equivalent_to");
        assert!(!view.rolled_back);
        assert!(!view.merge_id.is_empty(), "a merge is audited under its id");

        let effective = read_effective_set(&root, &scope, MERGE_WORKSPACE_ID)
            .await
            .expect("the effective set reads");
        assert_eq!(
            effective
                .effective
                .iter()
                .map(|rule| rule.candidate_id.as_str())
                .collect::<Vec<_>>(),
            vec![unique.candidate_id.as_str()],
            "only the rule the classification proved unique is in force"
        );
    }

    /// A merge the store already holds is answered, not recorded twice, and nothing is written.
    #[cfg(all(
        feature = "workspace-intelligence-host",
        feature = "agent-runtime",
        feature = "test-support"
    ))]
    #[tokio::test]
    async fn a_second_identical_merge_is_answered_without_a_write() {
        use openbitfun_services_core::workspace_intelligence_rules_candidate_store::{
            read_merges, record_pending_candidates, DedupVerdict,
        };

        let (_temp, paths, app) = merge_fixture().await;
        let root = paths.workspace_intelligence_rules_candidates_dir();
        let scope = super::super::scoped_read_io::resolve_scope_handle(&paths, MERGE_WORKSPACE_ID)
            .await
            .expect("the scope resolves")
            .1
            .as_str()
            .to_owned();
        let restating = merge_candidate("always run the focused test first", 0);
        record_pending_candidates(
            &root,
            &scope,
            MERGE_WORKSPACE_ID,
            1,
            "workspace-model",
            "source-revision",
            std::slice::from_ref(&restating),
        )
        .await
        .expect("one proposal is recorded");

        let dedup = ScriptedDedup {
            verdicts: vec![(
                restating.candidate_id.clone(),
                DedupVerdict::DuplicateOf("already-effective".to_owned()),
            )],
        };
        let first = app
            .merge_pending_rules_with_dedup(
                MERGE_WORKSPACE_ID,
                &dedup,
                std::time::Duration::from_secs(5),
            )
            .await
            .expect("the first merge runs");
        assert_eq!(first.code, "nothing_applied");
        assert_eq!(first.proposals[0].reason_code, "duplicate_of");
        assert!(
            first.merge_id.is_empty(),
            "a merge that changed nothing offers no rollback"
        );
        let recorded = read_merges(&root, &scope, MERGE_WORKSPACE_ID)
            .await
            .expect("the log reads");
        assert_eq!(recorded.len(), 1, "the attempt is still audited");
        let after_first = candidate_document_bytes(&root);

        let second = app
            .merge_pending_rules_with_dedup(
                MERGE_WORKSPACE_ID,
                &dedup,
                std::time::Duration::from_secs(5),
            )
            .await
            .expect("the second merge is answered");
        assert_eq!(second.code, "already_merged");
        assert_eq!(
            second.merge_id, recorded[0].merge_id,
            "the replay names the statement the log already holds"
        );
        assert_eq!(
            candidate_document_bytes(&root),
            after_first,
            "a replayed merge writes nothing"
        );
    }

    /// A rollback returns every applied rule to pending and out of force, once.
    #[cfg(all(
        feature = "workspace-intelligence-host",
        feature = "agent-runtime",
        feature = "test-support"
    ))]
    #[tokio::test]
    async fn a_rollback_returns_the_applied_rule_to_pending() {
        use openbitfun_services_core::workspace_intelligence_rules_candidate_store::{
            read_effective_set, record_pending_candidates,
        };

        let (_temp, paths, app) = merge_fixture().await;
        let root = paths.workspace_intelligence_rules_candidates_dir();
        let scope = super::super::scoped_read_io::resolve_scope_handle(&paths, MERGE_WORKSPACE_ID)
            .await
            .expect("the scope resolves")
            .1
            .as_str()
            .to_owned();
        let unique = merge_candidate("run the focused test first", 0);
        record_pending_candidates(
            &root,
            &scope,
            MERGE_WORKSPACE_ID,
            1,
            "workspace-model",
            "source-revision",
            std::slice::from_ref(&unique),
        )
        .await
        .expect("one proposal is recorded");
        let dedup = ScriptedDedup {
            verdicts: Vec::new(),
        };
        let merged = app
            .merge_pending_rules_with_dedup(
                MERGE_WORKSPACE_ID,
                &dedup,
                std::time::Duration::from_secs(5),
            )
            .await
            .expect("the merge runs");
        assert_eq!(merged.code, "merged");

        let rolled_back = app
            .rollback_rule_merge(MERGE_WORKSPACE_ID, &merged.merge_id)
            .await
            .expect("the rollback runs");
        assert_eq!(rolled_back.code, "rolled_back");
        assert!(rolled_back.rolled_back);
        assert_eq!(rolled_back.applied, vec![unique.candidate_id.clone()]);
        let effective = read_effective_set(&root, &scope, MERGE_WORKSPACE_ID)
            .await
            .expect("the effective set reads");
        assert!(
            effective.effective.is_empty(),
            "a rolled-back rule leaves the effective set"
        );
        let listed = app
            .list_rule_candidates(MERGE_WORKSPACE_ID)
            .await
            .expect("the listing reads");
        assert_eq!(listed.pending.len(), 1, "the rule is a proposal again");
        assert_eq!(listed.pending[0].candidate_id, unique.candidate_id);

        let bytes = candidate_document_bytes(&root);
        let again = app
            .rollback_rule_merge(MERGE_WORKSPACE_ID, &merged.merge_id)
            .await
            .expect("a repeated rollback is answered");
        assert_eq!(again.code, "already_rolled_back");
        assert_eq!(
            candidate_document_bytes(&root),
            bytes,
            "a repeated rollback writes nothing"
        );
    }

    /// An off scope is refused by its tier before a store is opened.
    #[cfg(all(
        feature = "workspace-intelligence-host",
        feature = "agent-runtime",
        feature = "test-support"
    ))]
    #[tokio::test]
    async fn a_merge_on_an_unintelligent_scope_touches_nothing() {
        use openbitfun_services_core::runtime_ownership::RuntimeDeployment;

        use super::super::host::WorkspaceIntelligenceHost;
        use super::super::host_fixture::{
            disable_workspace, seed_local_workspace, test_path_manager,
        };
        use super::super::WorkspaceIntelligenceHostSurface;

        let temp = tempfile::tempdir().expect("temporary root");
        let paths = test_path_manager(&temp.path().join("user"));
        seed_local_workspace(&paths, MERGE_WORKSPACE_ID, &temp.path().join("workspace"))
            .await
            .expect("seed one local workspace");
        disable_workspace(&paths, MERGE_WORKSPACE_ID, None)
            .await
            .expect("seed one off record");
        let host = WorkspaceIntelligenceHost::bootstrap(
            std::sync::Arc::clone(&paths),
            None,
            WorkspaceIntelligenceHostSurface::Desktop,
            RuntimeDeployment::Embedded,
        )
        .await;
        let refused = host
            .app()
            .merge_pending_rules(MERGE_WORKSPACE_ID)
            .await
            .expect_err("an off scope has nothing to merge");
        assert_eq!(refused.code(), "scope_not_intelligent");
        assert!(!paths
            .workspace_intelligence_rules_candidates_dir()
            .exists());
    }

    /// A remote workspace is refused with the one code that says this build cannot merge it.
    #[cfg(all(
        feature = "workspace-intelligence-host",
        feature = "agent-runtime",
        feature = "test-support"
    ))]
    #[tokio::test]
    async fn a_merge_on_a_remote_workspace_is_refused() {
        use openbitfun_services_core::runtime_ownership::RuntimeDeployment;

        use super::super::host::WorkspaceIntelligenceHost;
        use super::super::host_fixture::{seed_remote_workspace, test_path_manager};
        use super::super::WorkspaceIntelligenceHostSurface;

        let temp = tempfile::tempdir().expect("temporary root");
        let paths = test_path_manager(&temp.path().join("user"));
        seed_remote_workspace(&paths, "workspace-remote").await;
        let host = WorkspaceIntelligenceHost::bootstrap(
            std::sync::Arc::clone(&paths),
            None,
            WorkspaceIntelligenceHostSurface::Desktop,
            RuntimeDeployment::Embedded,
        )
        .await;
        let refused = host
            .app()
            .merge_pending_rules("workspace-remote")
            .await
            .expect_err("a remote scope is not merged locally");
        assert_eq!(refused.code(), REMOTE_WORKSPACE_UNSUPPORTED_CODE);
        assert!(!paths
            .workspace_intelligence_rules_candidates_dir()
            .exists(),
            "nothing is read or written for a remote scope");
    }

    /// A classifier that never answers is bounded, and its silence applies nothing.
    #[cfg(all(
        feature = "workspace-intelligence-host",
        feature = "agent-runtime",
        feature = "test-support"
    ))]
    #[tokio::test]
    async fn a_hung_classifier_answers_the_timeout_code_and_applies_nothing() {
        use openbitfun_services_core::workspace_intelligence_rules_candidate_store::{
            read_effective_set, read_merges, record_pending_candidates,
        };

        let (_temp, paths, app) = merge_fixture().await;
        let root = paths.workspace_intelligence_rules_candidates_dir();
        let scope = super::super::scoped_read_io::resolve_scope_handle(&paths, MERGE_WORKSPACE_ID)
            .await
            .expect("the scope resolves")
            .1
            .as_str()
            .to_owned();
        let unique = merge_candidate("run the focused test first", 0);
        record_pending_candidates(
            &root,
            &scope,
            MERGE_WORKSPACE_ID,
            1,
            "workspace-model",
            "source-revision",
            std::slice::from_ref(&unique),
        )
        .await
        .expect("one proposal is recorded");

        let view = app
            .merge_pending_rules_with_dedup(
                MERGE_WORKSPACE_ID,
                &HungDedup,
                std::time::Duration::from_millis(50),
            )
            .await
            .expect("a silent classifier is answered, not waited for");
        assert_eq!(view.code, "generation_timeout");
        assert!(view.applied.is_empty(), "silence applies nothing");
        assert_eq!(view.proposals.len(), 1);
        assert_eq!(view.proposals[0].reason_code, "generation_timeout");
        let effective = read_effective_set(&root, &scope, MERGE_WORKSPACE_ID)
            .await
            .expect("the effective set reads");
        assert!(effective.effective.is_empty());
        assert_eq!(
            read_merges(&root, &scope, MERGE_WORKSPACE_ID)
                .await
                .expect("the merge log reads")
                .len(),
            1,
            "the attempt is audited, with every candidate left a proposal"
        );
    }

    /// A scope with nothing to merge writes no document and says so.
    #[cfg(all(
        feature = "workspace-intelligence-host",
        feature = "agent-runtime",
        feature = "test-support"
    ))]
    #[tokio::test]
    async fn a_merge_with_no_pending_proposal_writes_nothing() {
        let (_temp, paths, app) = merge_fixture().await;
        let view = app
            .merge_pending_rules(MERGE_WORKSPACE_ID)
            .await
            .expect("an intelligent scope with no proposals is an answer");
        assert_eq!(view.code, MERGE_NO_PENDING_CODE);
        assert!(view.applied.is_empty());
        assert!(view.proposals.is_empty());
        assert!(view.merge_id.is_empty());
        assert!(!paths
            .workspace_intelligence_rules_candidates_dir()
            .exists());
    }

    /// Every code a merge or a rollback can answer reaches the view verbatim.
    #[cfg(all(feature = "workspace-intelligence-host", feature = "agent-runtime"))]
    #[test]
    fn an_offline_merge_view_carries_every_code_verbatim() {
        use super::super::rules_offline_merge::MergeReport;

        let report = |code: &str, applied: Vec<&str>, proposals: Vec<(&str, &str)>, rolled_back| {
            MergeReport {
                code: code.to_owned(),
                merge_id: "merge-1".to_owned(),
                applied: applied.into_iter().map(str::to_owned).collect(),
                proposals: proposals
                    .into_iter()
                    .map(|(candidate_id, reason)| (candidate_id.to_owned(), reason.to_owned()))
                    .collect(),
                rolled_back,
            }
        };

        for (code, rolled_back) in [
            ("merged", false),
            ("nothing_applied", false),
            ("already_merged", false),
            ("generation_timeout", false),
            ("provider_failed", false),
            ("unusable_reply", false),
            ("merge_not_found", false),
            ("merge_id_conflict", false),
            ("rolled_back", true),
            ("already_rolled_back", true),
            ("rollback_not_allowed", true),
        ] {
            let view = OfflineMergeView::of(report(code, Vec::new(), Vec::new(), rolled_back));
            assert_eq!(view.code, code, "the code is carried, never translated");
            // A merge that applied nothing is audited but offers no rollback: only an answer that
            // changed something - or a recorded merge being replayed or undone - hands out an id.
            let expected_id = match code {
                "nothing_applied" => "",
                _ => "merge-1",
            };
            assert_eq!(view.merge_id, expected_id, "the id of {code}");
            assert_eq!(view.rolled_back, rolled_back);
        }

        let view = OfflineMergeView::of(report(
            "merged",
            vec!["candidate-1"],
            vec![("candidate-2", "equivalent_to")],
            false,
        ));
        assert_eq!(view.applied, vec!["candidate-1"]);
        assert_eq!(view.proposals.len(), 1);
        assert_eq!(view.proposals[0].candidate_id, "candidate-2");
        assert_eq!(view.proposals[0].reason_code, "equivalent_to");
    }

    /// A rule a human withdrew is a fact the surface has to be able to show.
    ///
    /// It appears in `revoked` only - not among the proposals a human may decide, not among the
    /// rules in force - and it carries the revision the withdrawal was taken at.
    #[cfg(all(
        feature = "workspace-intelligence-host",
        feature = "agent-runtime",
        feature = "test-support"
    ))]
    #[tokio::test]
    async fn a_revoked_candidate_is_listed_only_as_revoked() {
        use openbitfun_services_core::workspace_intelligence_rules_candidate_store::
            record_pending_candidates;

        let (_temp, paths, app) = merge_fixture().await;
        let root = paths.workspace_intelligence_rules_candidates_dir();
        let scope = super::super::scoped_read_io::resolve_scope_handle(&paths, MERGE_WORKSPACE_ID)
            .await
            .expect("the scope resolves")
            .1
            .as_str()
            .to_owned();
        let proposal = merge_candidate("run the focused test first", 0);
        record_pending_candidates(
            &root,
            &scope,
            MERGE_WORKSPACE_ID,
            1,
            "workspace-model",
            "source-revision",
            std::slice::from_ref(&proposal),
        )
        .await
        .expect("one proposal is recorded");

        let approved = app
            .decide_rule_candidate(
                MERGE_WORKSPACE_ID,
                &proposal.candidate_id,
                CandidateDecisionRequest::Approve,
            )
            .await
            .expect("the approval settles");
        assert_eq!(approved.code, CANDIDATE_APPROVED_CODE);
        let withdrawn = app
            .decide_rule_candidate(
                MERGE_WORKSPACE_ID,
                &proposal.candidate_id,
                CandidateDecisionRequest::Revoke,
            )
            .await
            .expect("the withdrawal settles");
        assert_eq!(withdrawn.code, CANDIDATE_REVOKED_CODE);
        let revision = withdrawn.revision.expect("a revoke writes a revision");

        let listed = app
            .list_rule_candidates(MERGE_WORKSPACE_ID)
            .await
            .expect("the listing reads");
        assert!(listed.pending.is_empty(), "a withdrawn rule is not offered again");
        assert!(listed.effective.is_empty(), "it is not in force");
        assert!(listed.retired.is_empty(), "it was not retired by a verdict");
        assert_eq!(listed.revoked.len(), 1, "it is reported as withdrawn");
        let row = &listed.revoked[0];
        assert_eq!(row.candidate_id, proposal.candidate_id);
        assert_eq!(
            row.decided_at_revision,
            Some(revision),
            "the row names the revision the withdrawal wrote"
        );

        // `revoked` is terminal: the approval path refuses instead of reviving it.
        let revived = app
            .decide_rule_candidate(
                MERGE_WORKSPACE_ID,
                &proposal.candidate_id,
                CandidateDecisionRequest::Approve,
            )
            .await
            .expect("a contradicted decision is an answer, not a fault");
        assert_eq!(revived.code, "decision_conflict");
        assert_eq!(revived.state, "unchanged");
        assert!(!revived.effective);
        let after = app
            .list_rule_candidates(MERGE_WORKSPACE_ID)
            .await
            .expect("the listing reads again");
        assert_eq!(after.revoked.len(), 1, "nothing was revived");
        assert_eq!(after.revoked[0].decided_at_revision, Some(revision));
        assert!(after.effective.is_empty());
        assert!(after.pending.is_empty());
    }

    /// A proposal a verdict retired says which verdict retired it, so a surface can explain it.
    #[cfg(all(
        feature = "workspace-intelligence-host",
        feature = "agent-runtime",
        feature = "test-support"
    ))]
    #[tokio::test]
    async fn a_retired_proposal_carries_its_verdict_code() {
        use openbitfun_services_core::workspace_intelligence_rules_candidate_store::{
            record_dedup_increments, record_pending_candidates, DedupIncrement, DedupVerdict,
        };

        let (_temp, paths, app) = merge_fixture().await;
        let root = paths.workspace_intelligence_rules_candidates_dir();
        let scope = super::super::scoped_read_io::resolve_scope_handle(&paths, MERGE_WORKSPACE_ID)
            .await
            .expect("the scope resolves")
            .1
            .as_str()
            .to_owned();
        let in_force = merge_candidate("run the focused test first", 0);
        let restating = merge_candidate("always run the focused test first", 1);
        record_pending_candidates(
            &root,
            &scope,
            MERGE_WORKSPACE_ID,
            1,
            "workspace-model",
            "source-revision",
            &[in_force.clone(), restating.clone()],
        )
        .await
        .expect("two proposals are recorded");
        app.decide_rule_candidate(
            MERGE_WORKSPACE_ID,
            &in_force.candidate_id,
            CandidateDecisionRequest::Approve,
        )
        .await
        .expect("the first rule is approved");
        record_dedup_increments(
            &root,
            &scope,
            MERGE_WORKSPACE_ID,
            "workspace-model",
            "source-revision",
            &[DedupIncrement {
                candidate_id: restating.candidate_id.clone(),
                verdict: DedupVerdict::EquivalentTo(in_force.candidate_id.clone()),
            }],
        )
        .await
        .expect("the verdict is recorded");

        let listed = app
            .list_rule_candidates(MERGE_WORKSPACE_ID)
            .await
            .expect("the listing reads");
        assert_eq!(listed.retired.len(), 1);
        let row = &listed.retired[0];
        assert_eq!(row.candidate_id, restating.candidate_id);
        assert_eq!(
            row.reason_code.as_deref(),
            Some("equivalent_to"),
            "the retired row names the verdict that retired it"
        );
        assert_eq!(
            listed.effective[0].reason_code, None,
            "a rule in force is not retired by anything"
        );
        assert_eq!(listed.effective[0].decided_at_revision.is_some(), true);
    }

    /// Every candidate says which merge last touched it, or nothing at all.
    #[cfg(all(
        feature = "workspace-intelligence-host",
        feature = "agent-runtime",
        feature = "test-support"
    ))]
    #[tokio::test]
    async fn a_candidate_reports_the_last_merge_that_touched_it() {
        use openbitfun_services_core::workspace_intelligence_rules_candidate_store::{
            record_pending_candidates, DedupVerdict,
        };

        let (_temp, paths, app) = merge_fixture().await;
        let root = paths.workspace_intelligence_rules_candidates_dir();
        let scope = super::super::scoped_read_io::resolve_scope_handle(&paths, MERGE_WORKSPACE_ID)
            .await
            .expect("the scope resolves")
            .1
            .as_str()
            .to_owned();
        let applied_rule = merge_candidate("run the focused test first", 0);
        let restating = merge_candidate("always run the focused test first", 1);
        // Recorded after the merge below, so it is a proposal no merge ever named.
        let untouched = merge_candidate("prefer unit tests", 2);
        record_pending_candidates(
            &root,
            &scope,
            MERGE_WORKSPACE_ID,
            1,
            "workspace-model",
            "source-revision",
            &[applied_rule.clone(), restating.clone()],
        )
        .await
        .expect("two proposals are recorded");
        let dedup = ScriptedDedup {
            verdicts: vec![(
                restating.candidate_id.clone(),
                DedupVerdict::EquivalentTo("already-effective".to_owned()),
            )],
        };
        let merged = app
            .merge_pending_rules_with_dedup(
                MERGE_WORKSPACE_ID,
                &dedup,
                std::time::Duration::from_secs(5),
            )
            .await
            .expect("the merge runs");
        assert_eq!(merged.code, "merged");
        record_pending_candidates(
            &root,
            &scope,
            MERGE_WORKSPACE_ID,
            1,
            "workspace-model",
            "source-revision",
            std::slice::from_ref(&untouched),
        )
        .await
        .expect("one more proposal is recorded outside any merge");

        let listed = app
            .list_rule_candidates(MERGE_WORKSPACE_ID)
            .await
            .expect("the listing reads");
        let row = |candidate_id: &str| {
            listed
                .pending
                .iter()
                .chain(listed.effective.iter())
                .chain(listed.retired.iter())
                .find(|row| row.candidate_id == candidate_id)
                .cloned()
                .expect("the candidate is listed")
        };
        assert_eq!(
            row(&applied_rule.candidate_id).last_merge_id.as_deref(),
            Some(merged.merge_id.as_str()),
            "an applied rule names the merge that applied it"
        );
        assert_eq!(
            row(&restating.candidate_id).last_merge_id.as_deref(),
            Some(merged.merge_id.as_str()),
            "a proposal names the merge that proposed it"
        );
        assert_eq!(
            row(&untouched.candidate_id).last_merge_id,
            None,
            "a candidate no merge named names none"
        );
    }

    /// A merge that changed nothing offers no rollback, and its audit entry still exists.
    #[cfg(all(
        feature = "workspace-intelligence-host",
        feature = "agent-runtime",
        feature = "test-support"
    ))]
    #[tokio::test]
    async fn nothing_applied_publishes_no_rollback_id() {
        use openbitfun_services_core::workspace_intelligence_rules_candidate_store::{
            read_merges, record_pending_candidates, DedupVerdict,
        };

        let (_temp, paths, app) = merge_fixture().await;
        let root = paths.workspace_intelligence_rules_candidates_dir();
        let scope = super::super::scoped_read_io::resolve_scope_handle(&paths, MERGE_WORKSPACE_ID)
            .await
            .expect("the scope resolves")
            .1
            .as_str()
            .to_owned();
        let restating = merge_candidate("always run the focused test first", 0);
        record_pending_candidates(
            &root,
            &scope,
            MERGE_WORKSPACE_ID,
            1,
            "workspace-model",
            "source-revision",
            std::slice::from_ref(&restating),
        )
        .await
        .expect("one proposal is recorded");
        let dedup = ScriptedDedup {
            verdicts: vec![(
                restating.candidate_id.clone(),
                DedupVerdict::DuplicateOf("already-effective".to_owned()),
            )],
        };

        let first = app
            .merge_pending_rules_with_dedup(
                MERGE_WORKSPACE_ID,
                &dedup,
                std::time::Duration::from_secs(5),
            )
            .await
            .expect("the merge runs");
        assert_eq!(first.code, "nothing_applied");
        assert!(
            first.merge_id.is_empty(),
            "a merge that changed nothing offers no rollback"
        );
        let log = read_merges(&root, &scope, MERGE_WORKSPACE_ID)
            .await
            .expect("the log reads");
        assert_eq!(log.len(), 1, "the attempt is still audited");

        // The replay names the recorded merge: that one is real and a human may want it undone.
        let second = app
            .merge_pending_rules_with_dedup(
                MERGE_WORKSPACE_ID,
                &dedup,
                std::time::Duration::from_secs(5),
            )
            .await
            .expect("the second merge is answered");
        assert_eq!(second.code, "already_merged");
        assert_eq!(
            second.merge_id, log[0].merge_id,
            "an existing recorded merge keeps its id"
        );
    }

    // -------------------------------------------------------------------------------------
    // Workspace model selection: the one production writer of `SetModelRef`.
    //
    // The library a real call reads is the running configuration; these cases state the
    // library instead, because the point is the write path, the codes and the fences. The
    // reading half is asserted where the read happens, in `host::compiled::support`.
    // -------------------------------------------------------------------------------------

    #[cfg(all(
        feature = "workspace-intelligence-host",
        feature = "agent-runtime",
        feature = "test-support"
    ))]
    const MODEL_WORKSPACE_ID: &str = "workspace-model-selection";

    /// One host over one enabled scope whose control record binds no model.
    #[cfg(all(
        feature = "workspace-intelligence-host",
        feature = "agent-runtime",
        feature = "test-support"
    ))]
    async fn model_fixture() -> (
        tempfile::TempDir,
        std::sync::Arc<crate::infrastructure::PathManager>,
        WorkspaceIntelligenceApp,
        String,
    ) {
        use openbitfun_services_core::runtime_ownership::RuntimeDeployment;

        use super::super::host::WorkspaceIntelligenceHost;
        use super::super::host_fixture::{
            enable_workspace, seed_local_workspace, test_path_manager,
        };
        use super::super::WorkspaceIntelligenceHostSurface;

        let temp = tempfile::tempdir().expect("temporary root");
        let paths = test_path_manager(&temp.path().join("user"));
        seed_local_workspace(&paths, MODEL_WORKSPACE_ID, &temp.path().join("workspace"))
            .await
            .expect("seed one local workspace");
        enable_workspace(&paths, MODEL_WORKSPACE_ID)
            .await
            .expect("the scope enables");
        let scope = super::super::scoped_read_io::resolve_scope_handle(&paths, MODEL_WORKSPACE_ID)
            .await
            .expect("the scope resolves")
            .1
            .as_str()
            .to_owned();
        let host = WorkspaceIntelligenceHost::bootstrap(
            std::sync::Arc::clone(&paths),
            None,
            WorkspaceIntelligenceHostSurface::Desktop,
            RuntimeDeployment::Embedded,
        )
        .await;
        (temp, paths, host.app(), scope)
    }

    /// The one control document this fixture's root holds, as stored bytes.
    #[cfg(all(
        feature = "workspace-intelligence-host",
        feature = "agent-runtime",
        feature = "test-support"
    ))]
    fn model_record_bytes(paths: &crate::infrastructure::PathManager) -> Vec<u8> {
        let mut documents: Vec<std::path::PathBuf> =
            std::fs::read_dir(paths.workspace_intelligence_control_dir())
                .expect("the control root exists")
                .map(|entry| entry.expect("a readable entry").path())
                .filter(|path| path.extension().and_then(|value| value.to_str()) == Some("json"))
                .collect();
        documents.sort();
        assert_eq!(documents.len(), 1, "the fixture holds one control record");
        std::fs::read(&documents[0]).expect("the record reads")
    }

    /// The one control document this fixture's root holds, decoded.
    #[cfg(all(
        feature = "workspace-intelligence-host",
        feature = "agent-runtime",
        feature = "test-support"
    ))]
    fn model_record_document(paths: &crate::infrastructure::PathManager) -> serde_json::Value {
        serde_json::from_slice(&model_record_bytes(paths)).expect("the record decodes")
    }

    /// A library holding exactly the given `(id, enabled)` models.
    #[cfg(all(
        feature = "workspace-intelligence-host",
        feature = "agent-runtime",
        feature = "test-support"
    ))]
    fn model_library(models: &[(&str, bool)]) -> crate::service::config::types::AIConfig {
        use crate::service::config::types::{AIConfig, AIModelConfig};

        AIConfig {
            models: models
                .iter()
                .map(|(id, enabled)| AIModelConfig {
                    id: (*id).to_owned(),
                    name: format!("{id} display"),
                    enabled: *enabled,
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        }
    }

    /// The tier the rules admission derives for this scope.
    #[cfg(all(
        feature = "workspace-intelligence-host",
        feature = "agent-runtime",
        feature = "test-support"
    ))]
    async fn model_tier(
        paths: &crate::infrastructure::PathManager,
    ) -> super::super::mode::WorkspaceIntelligenceTier {
        super::super::scoped_read_io::observe_local_tier(paths, MODEL_WORKSPACE_ID)
            .await
            .expect("the tier reads")
    }

    /// Binds the fixture's one active model through the stated library.
    #[cfg(all(
        feature = "workspace-intelligence-host",
        feature = "agent-runtime",
        feature = "test-support"
    ))]
    async fn bind_a(
        app: &WorkspaceIntelligenceApp,
        library: &crate::service::config::types::AIConfig,
    ) -> WorkspaceModelSelectionReport {
        app.set_workspace_model_with_library(
            MODEL_WORKSPACE_ID,
            "workspace-model-a",
            Some(library),
        )
        .await
        .expect("the bind is answered")
    }

    /// Blocks a regression where the only way to bind a workspace model stays a mutation no
    /// product caller names: a resolved id is stored verbatim, once, and the scope becomes
    /// `intelligent` without the switch, the policy or the decision being touched.
    #[cfg(all(
        feature = "workspace-intelligence-host",
        feature = "agent-runtime",
        feature = "test-support"
    ))]
    #[tokio::test]
    async fn setting_an_active_model_binds_it_and_makes_the_scope_intelligent() {
        use super::super::mode::WorkspaceIntelligenceTier;

        let (_temp, paths, app, _scope) = model_fixture().await;
        let before = model_record_document(&paths);
        assert_eq!(
            before.get("model_ref"),
            None,
            "the fixture binds no reference"
        );
        assert_eq!(
            model_tier(&paths).await,
            WorkspaceIntelligenceTier::Baseline,
            "an enabled scope without a reference is the baseline"
        );
        let library = model_library(&[("workspace-model-a", true)]);

        let report = bind_a(&app, &library).await;
        assert_eq!(report.code, "bound");
        assert_eq!(report.model_ref.as_deref(), Some("workspace-model-a"));
        assert_eq!(
            report.model_name.as_deref(),
            Some("workspace-model-a display"),
            "the name comes from the same library read"
        );

        let after = model_record_document(&paths);
        assert_eq!(
            after["model_ref"],
            serde_json::json!("workspace-model-a"),
            "the id is stored verbatim"
        );
        assert_eq!(
            after["control_generation"].as_u64(),
            before["control_generation"].as_u64().map(|value| value + 1),
            "exactly one write advanced the generation once"
        );
        assert_eq!(after["enabled"], before["enabled"], "the switch is untouched");
        assert_eq!(after["policy"], before["policy"], "the policy is untouched");
        assert_eq!(
            after["migration"], before["migration"],
            "the decision is untouched"
        );
        assert_eq!(
            model_tier(&paths).await,
            WorkspaceIntelligenceTier::Intelligent,
            "a bound scope derives the intelligent tier"
        );
    }

    /// Blocks a regression where a model that cannot be used right now is stored anyway, and
    /// where a refused call rewrites the record it was refused for.
    #[cfg(all(
        feature = "workspace-intelligence-host",
        feature = "agent-runtime",
        feature = "test-support"
    ))]
    #[tokio::test]
    async fn an_unselectable_model_is_refused_and_writes_nothing() {
        let (_temp, paths, app, _scope) = model_fixture().await;
        let stored = model_record_bytes(&paths);
        let disabled = model_library(&[("workspace-model-a", false)]);
        let deleted = model_library(&[("some-other-model", true)]);
        let ambiguous = model_library(&[("workspace-model-a", true), ("workspace-model-a", true)]);

        for (model_id, library, code) in [
            ("workspace-model-a", Some(&disabled), "selection_unresolvable"),
            ("workspace-model-a", Some(&deleted), "selection_unresolvable"),
            ("workspace-model-a", Some(&ambiguous), "selection_unresolvable"),
            ("workspace-model-a", None, "selection_unresolvable"),
            ("", Some(&disabled), "blank_model_reference"),
            ("   ", Some(&disabled), "blank_model_reference"),
        ] {
            let report = app
                .set_workspace_model_with_library(MODEL_WORKSPACE_ID, model_id, library)
                .await
                .expect("the refusal is an answer, not an error");
            assert_eq!(report.code, code, "{model_id:?}");
            assert_eq!(report.model_ref, None);
            assert_eq!(
                model_record_bytes(&paths),
                stored,
                "a refused selection never writes, {model_id:?}"
            );
        }
    }

    /// Blocks a regression where changing the model of an already bound scope needs a second
    /// step, a comparison or a confirmation: the new id simply replaces the old one.
    #[cfg(all(
        feature = "workspace-intelligence-host",
        feature = "agent-runtime",
        feature = "test-support"
    ))]
    #[tokio::test]
    async fn rebinding_overwrites_the_previous_reference_directly() {
        let (_temp, paths, app, _scope) = model_fixture().await;
        let library = model_library(&[("workspace-model-a", true), ("workspace-model-b", true)]);
        bind_a(&app, &library).await;
        let first_generation = model_record_document(&paths)["control_generation"]
            .as_u64()
            .expect("the record carries a generation");

        let report = app
            .set_workspace_model_with_library(
                MODEL_WORKSPACE_ID,
                "workspace-model-b",
                Some(&library),
            )
            .await
            .expect("the second bind is answered");

        assert_eq!(report.code, "bound");
        assert_eq!(report.model_ref.as_deref(), Some("workspace-model-b"));
        let document = model_record_document(&paths);
        assert_eq!(
            document["model_ref"],
            serde_json::json!("workspace-model-b"),
            "the old reference is gone"
        );
        assert_eq!(
            document["control_generation"].as_u64(),
            Some(first_generation + 1),
            "one write per bind"
        );
    }

    /// Blocks a regression where clearing a model also clears the switch, the policy or the
    /// decision, and where clearing an unbound scope writes a record.
    #[cfg(all(
        feature = "workspace-intelligence-host",
        feature = "agent-runtime",
        feature = "test-support"
    ))]
    #[tokio::test]
    async fn clearing_removes_only_the_reference() {
        let (_temp, paths, app, _scope) = model_fixture().await;
        let library = model_library(&[("workspace-model-a", true)]);
        bind_a(&app, &library).await;
        let bound = model_record_document(&paths);

        let report = app
            .clear_workspace_model(MODEL_WORKSPACE_ID)
            .await
            .expect("the clear is answered");

        assert_eq!(report.code, "cleared");
        assert_eq!(report.model_ref, None);
        let cleared = model_record_document(&paths);
        assert_eq!(
            cleared.get("model_ref"),
            None,
            "the reference is removed, not blanked"
        );
        assert_eq!(cleared["enabled"], bound["enabled"]);
        assert_eq!(cleared["policy"], bound["policy"]);
        assert_eq!(cleared["migration"], bound["migration"]);
        assert_eq!(
            cleared["control_generation"].as_u64(),
            bound["control_generation"].as_u64().map(|value| value + 1)
        );

        // Nothing is bound any more, so a second clear is an answer, not a write.
        let stored = model_record_bytes(&paths);
        let again = app
            .clear_workspace_model(MODEL_WORKSPACE_ID)
            .await
            .expect("the second clear is answered");
        assert_eq!(again.code, "nothing_selected");
        assert_eq!(
            model_record_bytes(&paths),
            stored,
            "clearing an unbound scope writes nothing"
        );
    }

    /// Blocks a regression where the write path compares against a generation it guessed
    /// instead of the one it read: the control owner refuses a stale expectation with the code
    /// the facade reports, and the stored document is untouched.
    #[cfg(all(
        feature = "workspace-intelligence-host",
        feature = "agent-runtime",
        feature = "test-support"
    ))]
    #[tokio::test]
    async fn a_stale_generation_is_a_conflict_and_never_overwrites() {
        use openbitfun_services_core::workspace_intelligence_store::ControlGenerationExpectation;

        use super::super::control::{ControlError, ControlMutation, ModelRefUpdate};
        use super::super::host::mutation_error_code;

        let (_temp, paths, app, _scope) = model_fixture().await;
        let library = model_library(&[("workspace-model-a", true)]);
        bind_a(&app, &library).await;
        let stored = model_record_bytes(&paths);
        let generation = model_record_document(&paths)["control_generation"]
            .as_u64()
            .expect("the record carries a generation");
        let (control, scope) = super::super::scoped_read_io::resolve_scope_handle(
            &paths,
            MODEL_WORKSPACE_ID,
        )
        .await
        .expect("the scope resolves");

        let error = control
            .apply(
                &scope,
                ControlGenerationExpectation::Exactly(generation - 1),
                ControlMutation::SetModelRef(ModelRefUpdate::Set("workspace-model-b".to_owned())),
            )
            .await
            .expect_err("a stale expectation is refused");
        assert!(matches!(error, ControlError::StaleGeneration { .. }));
        assert_eq!(
            mutation_error_code(&error),
            "control_generation_conflict",
            "the facade reports this refusal by this code"
        );
        assert_eq!(
            model_record_bytes(&paths),
            stored,
            "a conflict never overwrites"
        );

        // The same owner answers a fresh expectation, so the refusal above is about the
        // generation and not about the mutation.
        let applied = control
            .apply(
                &scope,
                ControlGenerationExpectation::Exactly(generation),
                ControlMutation::SetModelRef(ModelRefUpdate::Set("workspace-model-b".to_owned())),
            )
            .await
            .expect("a fresh expectation applies");
        assert!(matches!(
            applied,
            super::super::control::ControlMutationOutcome::Applied(_)
        ));
    }

    /// Blocks a regression where a bound reference that stopped resolving is "repaired" by
    /// rewriting it: the tier stays intelligent and degraded with the same id, the record is
    /// untouched, and the rules entry answers the existing unresolvable code.
    #[cfg(all(
        feature = "workspace-intelligence-host",
        feature = "agent-runtime",
        feature = "test-support"
    ))]
    #[tokio::test]
    async fn degradation_never_rewrites_the_record() {
        let (_temp, paths, app, _scope) = model_fixture().await;
        let library = model_library(&[("workspace-model-a", true)]);
        bind_a(&app, &library).await;
        let stored = model_record_bytes(&paths);

        // This fixture runs without a configuration service, so the status projection resolves
        // the bound id against an unreadable library: exactly the degraded shape a model that
        // was disabled produces, and the id stays verbatim.
        let degraded = app
            .scope_status(MODEL_WORKSPACE_ID)
            .await
            .expect("the row reads");
        assert_eq!(degraded.tier, "intelligent");
        assert!(degraded.degraded, "an unresolvable reference degrades the row");
        assert_eq!(degraded.availability, "model_ref_unresolved");
        let model = degraded.model.expect("the row still names what it binds");
        assert_eq!(model.model_id, "workspace-model-a");
        assert_eq!(model.model_name, None, "no name is invented for it");
        assert_eq!(
            model_record_bytes(&paths),
            stored,
            "a degraded scope is never rewritten"
        );

        // The rules entry answers the existing unresolvable code and records nothing.
        let refused = app
            .scan_rules(MODEL_WORKSPACE_ID)
            .await
            .expect("the pass answers instead of failing");
        assert_eq!(refused.code, "model_unresolvable");
        assert_eq!(refused.candidates, 0, "nothing is recorded for it");
        assert!(
            !paths.workspace_intelligence_rules_candidates_dir().exists(),
            "no candidate document is created"
        );
        assert_eq!(
            model_record_bytes(&paths),
            stored,
            "the refused pass leaves the record alone"
        );
    }

    /// Blocks a regression where the rules admission still refuses a scope whose model was
    /// bound through the product: the same gate the scan and the merge run must pass.
    #[cfg(all(
        feature = "workspace-intelligence-host",
        feature = "agent-runtime",
        feature = "test-support"
    ))]
    #[tokio::test]
    async fn a_bound_scope_passes_the_rules_admission() {
        let (_temp, _paths, app, _scope) = model_fixture().await;

        let before = app
            .merge_pending_rules(MODEL_WORKSPACE_ID)
            .await
            .expect_err("an unbound scope has nothing to learn from");
        assert_eq!(before.code(), "scope_not_intelligent");

        let library = model_library(&[("workspace-model-a", true)]);
        bind_a(&app, &library).await;

        let after = app
            .merge_pending_rules(MODEL_WORKSPACE_ID)
            .await
            .expect("the admission now admits the scope");
        assert_eq!(
            after.code, "no_pending_candidates",
            "the call reached the merge, which found nothing pending"
        );
    }

    /// Blocks a regression where a record written before the reference field existed cannot be
    /// bound: the legacy document stays readable, derives the baseline, and a bind adds the
    /// reference without rewriting the field set it already carried.
    #[cfg(all(
        feature = "workspace-intelligence-host",
        feature = "agent-runtime",
        feature = "test-support"
    ))]
    #[tokio::test]
    async fn a_legacy_record_without_a_reference_reads_baseline_and_takes_a_bind() {
        use super::super::mode::WorkspaceIntelligenceTier;

        let (_temp, paths, app, _scope) = model_fixture().await;
        // Overwrite the record the fixture enabled with the legacy shape: no schema version,
        // no generation, no reference, and one key this build does not model.
        let mut documents: Vec<std::path::PathBuf> =
            std::fs::read_dir(paths.workspace_intelligence_control_dir())
                .expect("the control root exists")
                .map(|entry| entry.expect("a readable entry").path())
                .filter(|path| path.extension().and_then(|value| value.to_str()) == Some("json"))
                .collect();
        documents.sort();
        let legacy = serde_json::json!({
            "enabled": true,
            "policy": { "domains": { "memory": { "enabled": true } } },
            "unknown_root": { "nested": [1, null] },
        });
        std::fs::write(&documents[0], serde_json::to_vec(&legacy).unwrap())
            .expect("the legacy record is written");
        assert_eq!(
            model_tier(&paths).await,
            WorkspaceIntelligenceTier::Baseline,
            "a legacy record without a reference derives the baseline"
        );

        let library = model_library(&[("workspace-model-a", true)]);
        let report = bind_a(&app, &library).await;
        assert_eq!(report.code, "bound");

        let after = model_record_document(&paths);
        assert_eq!(after["model_ref"], serde_json::json!("workspace-model-a"));
        assert_eq!(
            after["control_generation"].as_u64(),
            Some(1),
            "a legacy record is not upgraded, it advances from its own generation"
        );
        assert_eq!(after["policy"], legacy["policy"], "the policy survives");
        assert_eq!(
            after["unknown_root"], legacy["unknown_root"],
            "an unmodelled key survives"
        );
        assert_eq!(
            after.get("schema_version"),
            None,
            "a legacy record keeps carrying no schema version"
        );
        assert_eq!(
            model_tier(&paths).await,
            WorkspaceIntelligenceTier::Intelligent
        );
    }

    /// Blocks a regression where the status projection invents a model row: nothing is
    /// reported for `off` or `baseline`, and an `intelligent` scope reports the id it binds.
    #[cfg(all(
        feature = "workspace-intelligence-host",
        feature = "agent-runtime",
        feature = "test-support"
    ))]
    #[tokio::test]
    async fn the_status_projection_reports_a_model_only_while_one_is_in_force() {
        use super::super::host_fixture::disable_workspace;

        let (_temp, _paths, app, _scope) = model_fixture().await;
        let baseline = app
            .scope_status(MODEL_WORKSPACE_ID)
            .await
            .expect("the row reads");
        assert_eq!(baseline.tier, "baseline");
        assert_eq!(baseline.model, None, "a baseline scope binds no model");
        let baseline_wire =
            serde_json::to_value(&baseline).expect("the baseline row serializes");
        assert!(
            baseline_wire.get("model").is_none(),
            "a baseline row carries no model key at all, not a null one: {baseline_wire}"
        );

        let library = model_library(&[("workspace-model-a", true)]);
        bind_a(&app, &library).await;
        let intelligent = app
            .scope_status(MODEL_WORKSPACE_ID)
            .await
            .expect("the row reads");
        assert_eq!(intelligent.tier, "intelligent");
        let model = intelligent
            .model
            .clone()
            .expect("the row names the model it binds");
        assert_eq!(model.model_id, "workspace-model-a");
        assert_eq!(
            model.model_name, None,
            "no library is reachable in this fixture, so no name is invented"
        );
        let wire = serde_json::to_string(&model).expect("the view serializes");
        assert_eq!(
            wire, r#"{"modelId":"workspace-model-a","modelName":null}"#,
            "the wire shape is camelCase and carries id and name only"
        );
        // A row that does bind a model carries the key, with the id it consumed.
        let intelligent_wire =
            serde_json::to_value(&intelligent).expect("the intelligent row serializes");
        assert_eq!(
            intelligent_wire["model"]["modelId"],
            serde_json::json!("workspace-model-a"),
            "an intelligent row names the bound model: {intelligent_wire}"
        );
        assert_eq!(
            intelligent_wire["model"]["modelName"],
            serde_json::Value::Null,
            "the name is null when the library cannot be read, never a guess: {intelligent_wire}"
        );

        // Switching the scope off keeps the reference stored; only the tier stops consuming it.
        disable_workspace(&_paths, MODEL_WORKSPACE_ID, Some("workspace-model-a"))
            .await
            .expect("the scope is switched off");
        let off = app
            .scope_status(MODEL_WORKSPACE_ID)
            .await
            .expect("the row reads");
        assert_eq!(off.tier, "off");
        assert_eq!(off.model, None, "an off scope reports no model");
        let off_wire = serde_json::to_value(&off).expect("the off row serializes");
        assert!(
            off_wire.get("model").is_none(),
            "an off row carries no model key either, even though the reference stays stored: \
             {off_wire}"
        );
    }

    /// Blocks a regression where the enable *fixture* starts writing a model reference.
    ///
    /// The scope here is the fixture's own enabled record (`host_fixture::enable_workspace`), not
    /// the production confirmation: this test proves the record this fixture hands the model tests
    /// carries no selection, so a later fixture change cannot make them pass for the wrong reason.
    /// The production guarantee is pinned where it is decided - the control patch's field list and
    /// `a_confirmed_enable_stores_no_model_reference` in
    /// `host::tests::initial_enable_confirmation`, which drives the real confirm entry point.
    #[cfg(all(
        feature = "workspace-intelligence-host",
        feature = "agent-runtime",
        feature = "test-support"
    ))]
    #[tokio::test]
    async fn the_enable_fixture_stores_no_model_reference() {
        use super::super::mode::WorkspaceIntelligenceTier;

        let (_temp, paths, _app, _scope) = model_fixture().await;

        let document = model_record_document(&paths);
        assert_eq!(
            document.get("model_ref"),
            None,
            "the fixture's enabled record stores no reference"
        );
        assert_eq!(document["enabled"], serde_json::json!(true));
        assert_eq!(
            model_tier(&paths).await,
            WorkspaceIntelligenceTier::Baseline,
            "the enabled scope stays on the baseline until a human binds a model"
        );
    }

    /// Blocks a regression where the picker's list stops being the library verbatim: a filtered,
    /// renamed or differently shaped row would let a surface offer a model the bind then refuses,
    /// or hide one that is in fact configured.
    #[cfg(all(
        feature = "workspace-intelligence-host",
        feature = "agent-runtime",
        feature = "test-support"
    ))]
    #[test]
    fn the_model_picker_lists_the_library_verbatim() {
        let library = model_library(&[("model-a", true), ("model-b", false)]);
        let options = workspace_model_options(Some(&library)).expect("a readable library lists");
        assert_eq!(options.len(), 2, "one row per stored model, in its own order");
        assert_eq!(options[0].model_id, "model-a");
        assert_eq!(options[0].display_name, "model-a display");
        assert!(options[0].enabled);
        assert_eq!(options[1].model_id, "model-b");
        assert!(
            !options[1].enabled,
            "a disabled model is listed and marked off, not hidden"
        );
        assert_eq!(
            serde_json::to_string(&options[0]).expect("the row serializes"),
            r#"{"modelId":"model-a","displayName":"model-a display","enabled":true}"#,
            "the wire shape is camelCase and carries no key, endpoint or provider field"
        );

        // A blank name stays blank: the id is never substituted for it.
        let mut unnamed = model_library(&[("model-c", true)]);
        unnamed.models[0].name = String::new();
        let blank = workspace_model_options(Some(&unnamed)).expect("a readable library lists");
        assert_eq!(blank[0].display_name, "");

        // Two stored entries with one id are two rows: only the bind refuses the ambiguity.
        let ambiguous = model_library(&[("model-a", true), ("model-a", true)]);
        assert_eq!(
            workspace_model_options(Some(&ambiguous))
                .expect("a readable library lists")
                .len(),
            2
        );

        // An empty library is an empty list, and that is not a failure.
        assert!(workspace_model_options(Some(&model_library(&[])))
            .expect("a readable library lists")
            .is_empty());
    }

    /// Blocks a regression where an unreadable model library is answered as "no models
    /// configured", which would empty a picker while a model is in fact stored.
    #[cfg(all(
        feature = "workspace-intelligence-host",
        feature = "agent-runtime",
        feature = "test-support"
    ))]
    #[tokio::test]
    async fn an_unreadable_model_library_is_a_failure_not_an_empty_list() {
        let error = workspace_model_options(None).expect_err("an unreadable library is refused");
        assert_eq!(error.code(), MODEL_LIBRARY_UNAVAILABLE_CODE);
        assert_eq!(error.code(), "model_library_unavailable");

        // The real entry takes the same path: this test process holds no configuration service,
        // so the library read fails and the answer is that failure, not `[]`.
        let (_temp, _paths, app, _scope) = model_fixture().await;
        let unreachable = app
            .list_workspace_models(MODEL_WORKSPACE_ID)
            .await
            .expect_err("no library is reachable in this test process");
        assert_eq!(unreachable.code(), "model_library_unavailable");
    }

    /// Blocks a regression where the picker's list is gated on the tier (a `baseline` scope could
    /// never be given a model) or where it reads the library for a workspace this host does not
    /// govern.
    #[cfg(all(
        feature = "workspace-intelligence-host",
        feature = "agent-runtime",
        feature = "test-support"
    ))]
    #[tokio::test]
    async fn a_baseline_scope_admits_the_listing_and_an_unknown_one_is_refused() {
        use super::super::mode::WorkspaceIntelligenceTier;

        let (_temp, paths, app, _scope) = model_fixture().await;
        assert_eq!(
            model_tier(&paths).await,
            WorkspaceIntelligenceTier::Baseline,
            "the fixture binds no reference"
        );
        // The listing is deliberately not gated on the tier: it passes the admission and reaches
        // the library, where it fails in this fixture, not at the admission with
        // `scope_not_intelligent`.
        let reached = app
            .list_workspace_models(MODEL_WORKSPACE_ID)
            .await
            .expect_err("no library is reachable in this test process");
        assert_eq!(reached.code(), "model_library_unavailable");

        // The admission still comes first for a workspace this host does not govern.
        let unknown = app
            .list_workspace_models("workspace-not-here")
            .await
            .expect_err("an unknown workspace is refused");
        assert_eq!(unknown.code(), "workspace_not_found");
    }
}
