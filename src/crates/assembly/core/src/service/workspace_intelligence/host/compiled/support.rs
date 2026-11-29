//! Small shared helpers of the host slice.
//!
//! Scope-report constructors, stable error codes, the anchor path probes, the
//! persisted-host-id reader and the binding comparisons are used by the pass, the
//! initial-enable flow and the bootstrap facade, so they live here instead of in any
//! one of them. Nothing here reads, writes or decides anything by itself.

use std::path::PathBuf;

use log::debug;
use openbitfun_services_core::workspace_intelligence_claim::WorkspaceIntelligenceClaimError;
#[cfg(feature = "agent-runtime")]
use openbitfun_services_core::workspace_intelligence_claim::{
    InitialEnableRefusal as ReservationRefusal,
};
use openbitfun_services_core::workspace_intelligence_commit::{
    GovernedClaimRefusal, WorkspaceIntelligenceCommitError,
};
use openbitfun_services_core::workspace_intelligence_host_anchor::{
    HostAnchorError, HostAnchorState, HostAnchorStore, HOST_ID_PREFIX,
};
use openbitfun_services_core::workspace_intelligence_store::WorkspaceIntelligenceStoreError;
#[cfg(feature = "agent-runtime")]
use openbitfun_services_core::workspace_intelligence_store::ControlGenerationExpectation;

use crate::infrastructure::PathManager;
use crate::service::workspace_intelligence::catalog_readonly::{
    PersistedCatalogUnsupported, PersistedWorkspace,
};
#[cfg(feature = "agent-runtime")]
use crate::service::workspace_intelligence::confirm::ConfirmRefusal;
use crate::service::workspace_intelligence::control::ControlError;
use crate::service::workspace_intelligence::host_binding::{
    ExecutionBinding, LOCAL_EXECUTION_DOMAIN,
};
use crate::service::workspace_intelligence::mode::{
    CapabilityDelivery, WorkspaceModelRef, WorkspaceModelResolution,
};
use crate::service::workspace_intelligence::scope::{
    HostExecutionDomainKey, WorkspaceControlScope,
};

use super::super::{
    WorkspaceIntelligenceHostBlock, WorkspaceIntelligenceHostReason,
    WorkspaceIntelligenceHostScopeReport, WorkspaceIntelligenceHostScopeState,
    WorkspaceIntelligenceHostUnsupportedScope,
};
#[cfg(feature = "agent-runtime")]
use super::InitialEnableRefusal;

pub(super) fn active(workspace_id: &str) -> WorkspaceIntelligenceHostScopeReport {
    WorkspaceIntelligenceHostScopeReport {
        workspace_id: workspace_id.to_owned(),
        state: WorkspaceIntelligenceHostScopeState::Active,
        block: None,
    }
}

pub(super) fn standby(workspace_id: &str) -> WorkspaceIntelligenceHostScopeReport {
    WorkspaceIntelligenceHostScopeReport {
        workspace_id: workspace_id.to_owned(),
        state: WorkspaceIntelligenceHostScopeState::Standby,
        block: None,
    }
}

pub(super) fn disabled(workspace_id: &str) -> WorkspaceIntelligenceHostScopeReport {
    WorkspaceIntelligenceHostScopeReport {
        workspace_id: workspace_id.to_owned(),
        state: WorkspaceIntelligenceHostScopeState::Disabled,
        block: None,
    }
}

pub(super) fn blocked(
    workspace_id: &str,
    reason: WorkspaceIntelligenceHostReason,
) -> WorkspaceIntelligenceHostScopeReport {
    WorkspaceIntelligenceHostScopeReport {
        workspace_id: workspace_id.to_owned(),
        state: WorkspaceIntelligenceHostScopeState::Blocked(reason),
        block: Some(WorkspaceIntelligenceHostBlock::Transient),
    }
}

/// A blocked row whose scope is latched: no later pass may claim it until an
/// explicit new control authority advances the generation.
pub(super) fn awaiting_authority(
    workspace_id: &str,
    reason: WorkspaceIntelligenceHostReason,
) -> WorkspaceIntelligenceHostScopeReport {
    WorkspaceIntelligenceHostScopeReport {
        workspace_id: workspace_id.to_owned(),
        state: WorkspaceIntelligenceHostScopeState::Blocked(reason),
        block: Some(WorkspaceIntelligenceHostBlock::AwaitingNewAuthority),
    }
}

pub(super) fn unsupported_report(
    workspace_id: &str,
    reason: WorkspaceIntelligenceHostUnsupportedScope,
) -> WorkspaceIntelligenceHostScopeReport {
    WorkspaceIntelligenceHostScopeReport {
        workspace_id: workspace_id.to_owned(),
        state: WorkspaceIntelligenceHostScopeState::Unsupported(reason),
        block: None,
    }
}

/// Removes every `active` row from a pass that raced the drain start.
///
/// A draining host holds no published tenure, so a row that still claimed
/// ownership would be the one place contradicting both the state and the
/// counts. The row is reported as a refused hand-off instead. Its block phase
/// is `Transient`: nothing is latched, because the next pass of a live host may
/// publish again; this pass simply could not.
pub(super) fn demote_active_reports(reports: &mut [WorkspaceIntelligenceHostScopeReport]) {
    for report in reports.iter_mut() {
        if report.state == WorkspaceIntelligenceHostScopeState::Active {
            report.state = WorkspaceIntelligenceHostScopeState::Blocked(
                WorkspaceIntelligenceHostReason::ClaimRefused,
            );
            report.block = Some(WorkspaceIntelligenceHostBlock::Transient);
        }
    }
}

/// Delivery fact every app-facing observation of this host reports.
///
/// The host runs the pass that owns the control record, so the capability the tier
/// needs is delivered. Delivery never changes the tier; it is only projected into
/// the readability fact next to it.
pub(super) fn status_delivery() -> CapabilityDelivery {
    CapabilityDelivery::Delivered
}

/// Model-reference resolver of every app-facing observation of this host.
///
/// Core owns no model catalogue in this phase: the workspace model reference is
/// opaque here and provider settings keep their own owner, so a configured
/// reference is reported as unresolvable — the same fact the scoped-read decision
/// already reports. An `Intelligent` workspace is therefore projected as degraded
/// until the resolver slice lands. This is not a fallback: no reference is
/// rewritten, dropped or replaced by a default model, and the tier itself is
/// unaffected.
pub(super) fn status_resolver(_: &WorkspaceModelRef) -> WorkspaceModelResolution {
    WorkspaceModelResolution::Unresolvable
}

/// Stable machine-readable code of one control-handle failure.
///
/// The `Display` form of the store error carries the record path, so no caller of
/// this host may print it: only a code crosses this boundary.
pub(super) fn mutation_error_code(error: &ControlError) -> &'static str {
    match error {
        ControlError::HostScopeMismatch => "host_scope_mismatch",
        ControlError::StaleGeneration { .. } => "control_generation_conflict",
        ControlError::UnexpectedRecord { .. } => "unexpected_record",
        ControlError::BlankModelReference => "blank_model_reference",
        ControlError::MigrationShapeInvalid { fault } => fault.as_str(),
        ControlError::UnmergeablePolicy(_) => "unmergeable_policy",
        ControlError::Store(inner) => control_error_code(inner),
    }
}

/// Stable machine-readable code of a control-store failure.
///
/// The `Display` form of the store error carries the record path, so no log may
/// print it: the control root is private storage, not a diagnostic detail.
pub(super) fn control_error_code(error: &WorkspaceIntelligenceStoreError) -> &'static str {
    match error {
        WorkspaceIntelligenceStoreError::EmptyScope => "empty_scope",
        WorkspaceIntelligenceStoreError::CorruptRecord { .. } => "corrupt_record",
        WorkspaceIntelligenceStoreError::InvalidRecord { .. } => "invalid_record",
        WorkspaceIntelligenceStoreError::UnsupportedSchemaVersion { .. } => {
            "unsupported_schema_version"
        }
        WorkspaceIntelligenceStoreError::ControlGenerationConflict { .. } => {
            "control_generation_conflict"
        }
        WorkspaceIntelligenceStoreError::ControlGenerationOverflow { .. } => {
            "control_generation_overflow"
        }
        WorkspaceIntelligenceStoreError::BlankModelReference => "blank_model_reference",
        WorkspaceIntelligenceStoreError::Storage(_) => "storage",
        WorkspaceIntelligenceStoreError::Transaction(_) => "transaction",
    }
}

/// Generation one applied promotion writes for the comparator expectation it took.
///
/// The confirmation's promotion is an applied compare-and-swap: it creates an absent
/// record at generation 1 and moves an existing one exactly one generation forward,
/// because the patch it applies always moves the switch to on, so the store can never
/// answer `Unchanged` there. Deriving the answer from the expectation keeps the
/// confirmation from re-reading a record it has just written.
#[cfg(feature = "agent-runtime")]
pub(super) fn promoted_generation(expectation: ControlGenerationExpectation) -> u64 {
    match expectation {
        ControlGenerationExpectation::Absent => 1,
        ControlGenerationExpectation::Exactly(generation) => generation.saturating_add(1),
    }
}

/// Stable machine-readable code of one owner-commit failure.
pub(super) fn commit_error_code(error: &WorkspaceIntelligenceCommitError) -> &'static str {
    match error {
        WorkspaceIntelligenceCommitError::Control(inner) => control_error_code(inner),
        WorkspaceIntelligenceCommitError::Cognition(inner) => inner.code(),
        WorkspaceIntelligenceCommitError::OwnerTask(_) => "owner_task",
    }
}

/// Stable machine-readable code of one owner-claim failure.
///
/// Exhaustive with no wildcard: a new owner failure must be classified here,
/// and nothing but a code may reach a log or a status payload.
pub(super) fn claim_error_code(error: &WorkspaceIntelligenceClaimError) -> &'static str {
    match error {
        WorkspaceIntelligenceClaimError::Lease(_) => "claim_lease",
        WorkspaceIntelligenceClaimError::Control(inner) => control_error_code(inner),
        WorkspaceIntelligenceClaimError::Fence(inner) => commit_error_code(inner),
        WorkspaceIntelligenceClaimError::UnexpectedFenceOutcome { .. } => {
            "claim_unexpected_fence_outcome"
        }
    }
}

/// Stable machine-readable code of one reservation failure.
///
/// The `Display` form of the claim error carries the lease path and the control
/// root, so no log may print it: only a code crosses this boundary.
pub(super) fn reserve_error_code(error: &WorkspaceIntelligenceClaimError) -> &'static str {
    match error {
        WorkspaceIntelligenceClaimError::Lease(_) => "reserve_lease",
        WorkspaceIntelligenceClaimError::Control(_) => "reserve_control",
        WorkspaceIntelligenceClaimError::Fence(_) => "reserve_fence",
        WorkspaceIntelligenceClaimError::UnexpectedFenceOutcome { .. } => {
            "reserve_unexpected_fence_outcome"
        }
    }
}

/// Maps one host admission refusal to the confirmation vocabulary.
///
/// Only a stable code crosses this boundary: the underlying reasons never carry
/// a path, a payload or anchor content, and the two states a confirmation can
/// act on (already enabled, authority changed) keep their own variants instead
/// of being flattened into a code.
#[cfg(feature = "agent-runtime")]
pub(super) fn confirm_refusal_of(refusal: &InitialEnableRefusal) -> ConfirmRefusal {
    match refusal {
        InitialEnableRefusal::Stopping => ConfirmRefusal::Stopping,
        InitialEnableRefusal::AlreadyEnabled => ConfirmRefusal::AlreadyEnabled,
        InitialEnableRefusal::ControlChanged => ConfirmRefusal::ControlChanged,
        InitialEnableRefusal::Host(reason) => ConfirmRefusal::Host(reason.code()),
        InitialEnableRefusal::UnsupportedScope(scope) => ConfirmRefusal::Host(scope.code()),
        InitialEnableRefusal::ReserveRefused(reason) => match reason {
            // Both reservation refusals are already-decided facts about the
            // record, not a storage fault.
            ReservationRefusal::AlreadyEnabled => ConfirmRefusal::AlreadyEnabled,
            ReservationRefusal::AuthorityChanged => ConfirmRefusal::ControlChanged,
        },
        InitialEnableRefusal::WorkspaceNotFound => ConfirmRefusal::Host("workspace_not_found"),
        InitialEnableRefusal::UnrenderableWorktreeMainPath => {
            ConfirmRefusal::Host("unrenderable_worktree_main_path")
        }
        InitialEnableRefusal::AnchorChanged => ConfirmRefusal::Host("anchor_changed"),
        InitialEnableRefusal::ControlSchemaUnsupported => {
            ConfirmRefusal::Host("control_schema_unsupported")
        }
        InitialEnableRefusal::ControlPolicyUnreadable => {
            ConfirmRefusal::Host("control_policy_unreadable")
        }
        InitialEnableRefusal::AnchorPreparationFailed => {
            ConfirmRefusal::Host("anchor_preparation_failed")
        }
        InitialEnableRefusal::AnchorNamespaceBusy => {
            ConfirmRefusal::Host("anchor_namespace_busy")
        }
        InitialEnableRefusal::ReserveBusy => ConfirmRefusal::Host("reserve_busy"),
        InitialEnableRefusal::ReserveFailed => ConfirmRefusal::Host("reserve_failed"),
        InitialEnableRefusal::Abandoned => ConfirmRefusal::Host("abandoned"),
    }
}

pub(super) fn unscoped_unsupported(
    reason: PersistedCatalogUnsupported,
) -> WorkspaceIntelligenceHostUnsupportedScope {
    match reason {
        PersistedCatalogUnsupported::RemoteScope => {
            WorkspaceIntelligenceHostUnsupportedScope::RemoteScope
        }
        PersistedCatalogUnsupported::AssistantWorkspace => {
            WorkspaceIntelligenceHostUnsupportedScope::AssistantWorkspace
        }
        PersistedCatalogUnsupported::LegacyWorktreeReference => {
            WorkspaceIntelligenceHostUnsupportedScope::LegacyWorktreeReference
        }
        PersistedCatalogUnsupported::UnresolvedWorktreeParent => {
            WorkspaceIntelligenceHostUnsupportedScope::UnresolvedWorktreeParent
        }
        PersistedCatalogUnsupported::NonUtf8Root => {
            WorkspaceIntelligenceHostUnsupportedScope::NonUtf8Root
        }
        PersistedCatalogUnsupported::MalformedRecord => {
            WorkspaceIntelligenceHostUnsupportedScope::MalformedRecord
        }
    }
}

/// Exhaustive mapping of an owner claim refusal. No wildcard arm: a new
/// refusal variant must be classified here.
pub(super) fn claim_refusal_reason(
        refusal: GovernedClaimRefusal,
    ) -> WorkspaceIntelligenceHostReason {
    match refusal {
        GovernedClaimRefusal::AuthorityChanged => {
            WorkspaceIntelligenceHostReason::AuthorityChanged
        }
        GovernedClaimRefusal::NotEnabled => WorkspaceIntelligenceHostReason::ClaimRefused,
        GovernedClaimRefusal::NotObserved => WorkspaceIntelligenceHostReason::ClaimRefused,
        GovernedClaimRefusal::ForeignSnapshot => WorkspaceIntelligenceHostReason::ClaimRefused,
        GovernedClaimRefusal::ForeignBinding => WorkspaceIntelligenceHostReason::ClaimRefused,
        GovernedClaimRefusal::StaleIncarnation => WorkspaceIntelligenceHostReason::ClaimRefused,
    }
}

pub(super) fn refusal_report(
    workspace_id: &str,
    refusal: GovernedClaimRefusal,
) -> WorkspaceIntelligenceHostScopeReport {
    match refusal {
        // A concurrently closed record is off, not blocked.
        GovernedClaimRefusal::NotEnabled | GovernedClaimRefusal::NotObserved => {
            disabled(workspace_id)
        }
        other => blocked(workspace_id, claim_refusal_reason(other)),
    }
}

/// Outcome of reading this host's persisted storage anchor.
///
/// This is a read result, not an identity: only `Present` carries a host id, and a
/// caller that receives anything else keeps the safe path it would take without an
/// anchor instead of deriving an identity from another fact.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PersistedHostId {
    /// The anchor document is present and this build can read it.
    Present(String),
    /// No anchor document exists: this host never minted one here.
    Absent,
    /// The anchor document exists but could not be read or decoded.
    Unreadable,
}

/// Reads the host id of the persisted storage anchor, if there is one.
///
/// This is the read-only entry a caller outside this module needs in order to
/// compose a host-and-domain key and a workspace scope of its own. The anchor
/// document is read through its owner ([`HostAnchorStore::read_strict`]),
/// which never creates, repairs or deletes it: this function creates no
/// directory, writes no file and takes no lock.
///
/// `None` means the anchor is absent or unreadable. A caller must then skip the
/// work that needed a host id rather than inventing, defaulting or deriving one
/// from a path, a device, an account or a process fact. A caller that has to
/// report *why* it skipped asks [`read_persisted_host_id_state`] instead, which
/// keeps those two facts apart.
#[allow(dead_code)] // Used only by `scoped_read_io::scoped_read_host`, which also requires `agent-runtime`.
pub(crate) async fn read_persisted_host_id(paths: &PathManager) -> Option<String> {
    match read_persisted_host_id_state(paths).await {
        PersistedHostId::Present(host_id) => Some(host_id),
        PersistedHostId::Absent | PersistedHostId::Unreadable => None,
    }
}

/// Three-state read of the persisted storage anchor.
///
/// Same read-only contract as [`read_persisted_host_id`]: nothing is created,
/// repaired or deleted. The states are kept apart because they mean different
/// things to an operator — no anchor was ever minted, versus an anchor document
/// this build cannot read — and collapsing them would report a damaged anchor as
/// a host that never had one.
///
/// `Unreadable` is never resolved into a host id: a caller keeps its safe path
/// and reports this state instead of deriving an identity from anything else.
#[allow(dead_code)] // Used only by `scoped_read_io` and the permission gate, which also require `agent-runtime`.
pub(crate) async fn read_persisted_host_id_state(paths: &PathManager) -> PersistedHostId {
    match HostAnchorStore::new(anchor_root(paths)).read_strict().await {
        Ok(HostAnchorState::Present(anchor)) => {
            PersistedHostId::Present(anchor.host_id().to_owned())
        }
        Ok(HostAnchorState::Absent) => PersistedHostId::Absent,
        Err(error) => {
            debug!(
                "Workspace intelligence host could not read its storage anchor: code={}",
                anchor_error_code(&error)
            );
            PersistedHostId::Unreadable
        }
    }
}

/// Storage-namespace root the host anchor document lives in.
///
/// [`PathManager::workspace_intelligence_dir`] is the single owner of this
/// location: it is the shared parent of the control, cognition and lease roots
/// and the directory the anchor document is written into, so this module neither
/// infers the parent from a sibling root nor adds a subdirectory of its own. The
/// resulting document is
/// `user_data/workspace-intelligence/host-anchor.json`.
///
/// There is no earlier location to migrate from: this feature has no production
/// caller, so no build has ever written the document anywhere else and no
/// compatibility path is needed.
pub(super) fn anchor_root(paths: &PathManager) -> PathBuf {
    paths.workspace_intelligence_dir()
}

/// Bounded existence probe of the control directory.
///
/// At most one entry is taken, nothing is opened, parsed or inferred from a
/// file name, and an unreadable directory fails closed as "not empty".
pub(super) fn control_directory_has_entries(paths: &PathManager) -> bool {
    let root = paths.workspace_intelligence_control_dir();
    match std::fs::read_dir(&root) {
        Ok(mut entries) => entries.next().is_some(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(_) => true,
    }
}

/// True when the metadata describes a directory entry that is itself a link.
///
/// A Windows junction is a reparse point but not a symlink, so the attribute
/// is checked too instead of trusting the file type alone.
fn directory_entry_is_linked(metadata: &std::fs::Metadata) -> bool {
    if metadata.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return true;
        }
    }
    false
}

/// A missing anchor only permits preflight if the namespace and control
/// directories are observed absent or empty. Do not let a linked or
/// unreadable directory masquerade as absent. Every entry is probed, so an
/// absent namespace never skips the control check. This stricter probe is
/// not used by startup.
pub(super) async fn control_directory_is_vacant(paths: &PathManager) -> bool {
    let control = paths.workspace_intelligence_control_dir();
    for path in [anchor_root(paths), control.clone()] {
        let metadata = match tokio::fs::symlink_metadata(&path).await {
            Ok(metadata) => metadata,
            // An absent entry is vacant; the remaining entry is still probed.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => return false,
        };
        if !metadata.is_dir() || directory_entry_is_linked(&metadata) {
            return false;
        }
    }
    // An absent control directory is vacant; an unreadable one is not.
    match tokio::fs::read_dir(&control).await {
        Ok(mut entries) => matches!(entries.next_entry().await, Ok(None)),
        Err(error) => error.kind() == std::io::ErrorKind::NotFound,
    }
}

/// Redacted marker of the storage-namespace anchor: a prefix marker only.
pub(super) fn redacted_marker(host_id: &str) -> String {
    let suffix = host_id.strip_prefix(HOST_ID_PREFIX).unwrap_or(host_id);
    let prefix: String = suffix.chars().take(4).collect();
    format!("{HOST_ID_PREFIX}{prefix}...")
}

pub(super) fn anchor_error_code(error: &HostAnchorError) -> &'static str {
    error.code()
}

/// True when one observed binding describes exactly this persisted workspace.
///
/// Both sides were observed from one live snapshot: the binding under the live
/// anchor and the workspace under the live registry. The comparison is used
/// when a fresh admission already carries an anchor, because that path
/// constructs no [`PersistedWorkspace`] of its own.
pub(super) fn binding_describes(
        binding: &ExecutionBinding,
        workspace: &PersistedWorkspace,
    ) -> bool {
    binding.workspace_id() == workspace.id()
        && binding.workspace_root() == workspace.root()
        && binding.workspace_kind() == workspace.kind().code()
        && binding.is_worktree_child() == workspace.is_worktree_child()
        && binding.worktree_parent_id() == workspace.worktree_parent_id()
        && binding.worktree_is_main() == workspace.worktree_is_main()
        && binding.main_repo_path() == workspace.main_repo_path()
}

/// The one scope a live host id and a workspace id must compose to.
///
/// Used when a guarded step adopted an anchor it did not mint: the live facts
/// must claim exactly the scope built from that anchor's host id and the
/// admitted workspace id, never a scope derived from anything else.
pub(super) fn expected_scope(host_id: &str, workspace_id: &str) -> Option<WorkspaceControlScope> {
    let host = HostExecutionDomainKey::new(host_id, LOCAL_EXECUTION_DOMAIN)?;
    WorkspaceControlScope::new(&host, workspace_id)
}
