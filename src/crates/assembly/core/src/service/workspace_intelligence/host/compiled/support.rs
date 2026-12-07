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
use crate::service::config::get_global_config_service;
use crate::service::config::types::AIConfig;
use crate::service::workspace_intelligence::catalog_readonly::{
    PersistedCatalogUnsupported, PersistedWorkspace,
};
#[cfg(feature = "agent-runtime")]
use crate::service::workspace_intelligence::confirm::ConfirmRefusal;
use crate::service::workspace_intelligence::control::{
    ControlError, ControlObservation, WorkspaceIntelligenceControl,
};
use crate::service::workspace_intelligence::host_binding::{
    ExecutionBinding, LOCAL_EXECUTION_DOMAIN,
};
use crate::service::workspace_intelligence::mode::{
    CapabilityDelivery, WorkspaceIntelligenceTier, WorkspaceModelRef, WorkspaceModelResolution,
};
use crate::service::workspace_intelligence::model_resolver::{
    rederive_with_model_library, workspace_model_name,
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

/// Model-reference resolution fact of a caller that consumes the authority only.
///
/// The OFF mutation reads an observation's authority, never its model state, so this
/// probe resolves nothing and never reaches the model library. A path that does not
/// consume a resolution must not pay for a configuration read it cannot use. The
/// app-facing status projection, which does report the model state, resolves through
/// [`observe_status`] instead.
pub(super) fn resolution_not_consulted(_: &WorkspaceModelRef) -> WorkspaceModelResolution {
    WorkspaceModelResolution::Unresolvable
}

/// Model library one status projection resolves workspace references against.
///
/// The snapshot is read at most once per projection call — one call for a single
/// workspace and one for a whole batch — and only after a derived tier is known to bind
/// a workspace model: `derive_mode` never calls the resolver on `Off` or `Baseline`, so
/// those tiers serialize no configuration at all and a batch of them reads nothing.
pub(super) struct StatusModelLibrary {
    snapshot: tokio::sync::OnceCell<Option<AIConfig>>,
}

impl StatusModelLibrary {
    /// An empty library. Constructing one reads nothing.
    pub(super) fn new() -> Self {
        Self {
            snapshot: tokio::sync::OnceCell::new(),
        }
    }

    /// The snapshot, loaded now if this row is the first one that needs it.
    ///
    /// `load` runs at most once whatever the number of rows that ask for it, so a batch
    /// projection of many intelligent workspaces reads the library exactly once.
    async fn read<L, Fut>(&self, load: L) -> Option<&AIConfig>
    where
        L: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Option<AIConfig>>,
    {
        self.snapshot.get_or_init(load).await.as_ref()
    }

    /// The snapshot if this projection already read it, and nothing otherwise.
    ///
    /// A projection that reads a name after the row's own resolution must not pay a second
    /// read for it: the row that needed the library already initialized this cell, and a
    /// tier that needed none has no cell content at all — `None` here, never a load.
    fn loaded(&self) -> Option<&AIConfig> {
        self.snapshot.get().and_then(|snapshot| snapshot.as_ref())
    }
}

/// Observes one scope exactly as the app-facing status projection reports it.
///
/// This is the projection's single read. The reference is probed and not resolved on
/// the first pass: `derive_mode` calls the resolver only for a tier that binds a
/// workspace model, so the derived tier alone says whether the library is needed,
/// without reading anything — an `Off` or `Baseline` workspace performs no
/// configuration read at all, because `Intelligent` is exactly the branch in which the
/// resolver runs. Only then is the library loaded — once, through the caller's cache —
/// and the SAME observation is re-projected through the pure resolver.
///
/// Nothing here re-reads the control record, writes a record, reaches a model provider
/// or changes the delivery fact: resolution decides one model-state bit and never the
/// tier.
pub(super) async fn observe_status<L, Fut>(
    control: &WorkspaceIntelligenceControl,
    scope: &WorkspaceControlScope,
    library: &StatusModelLibrary,
    load: L,
) -> Result<ControlObservation, ControlError>
where
    L: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Option<AIConfig>>,
{
    let mut observation = control
        .observe(scope, status_delivery(), |_: &WorkspaceModelRef| {
            // Provisional only: the projection below replaces this answer with the real
            // one on exactly the path that reaches here. Claiming `Resolved` would
            // fabricate a usable model before the library was read.
            WorkspaceModelResolution::Unresolvable
        })
        .await?;
    if !matches!(observation.mode.tier, WorkspaceIntelligenceTier::Intelligent) {
        return Ok(observation);
    }
    let snapshot = library.read(load).await;
    observation.mode = rederive_with_model_library(&observation.mode, snapshot);
    Ok(observation)
}

/// Observes one scope and resolves the display name of the model it binds.
///
/// This is [`observe_status`] plus the one fact the status row needs beside the id: the
/// library's own label for the reference the derived mode consumed. The name comes from
/// the snapshot [`observe_status`] already loaded for that row — [`StatusModelLibrary`]
/// caches it, so this costs no second configuration read — and a tier that binds no model
/// returns `None` without one, because the derived mode carries no reference at all.
///
/// A name is never guessed: an unreadable library, an id that stopped resolving and a
/// blank stored name all answer `None`, and nothing here writes, re-resolves or repairs
/// the reference.
pub(super) async fn observe_status_with_model_name<L, Fut>(
    control: &WorkspaceIntelligenceControl,
    scope: &WorkspaceControlScope,
    library: &StatusModelLibrary,
    load: L,
) -> Result<(ControlObservation, Option<String>), ControlError>
where
    L: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Option<AIConfig>>,
{
    let observation = observe_status(control, scope, library, load).await?;
    let name = observation
        .mode
        .model_ref
        .as_ref()
        .and_then(|reference| workspace_model_name(library.loaded(), reference.as_str()));
    Ok((observation, name))
}

/// Reads the model library in force for the workspace model reference check.
///
/// `None` means the library could not be read — no initialized configuration service, a
/// read failure, or a snapshot this build cannot decode. That is reported as an
/// unresolvable reference, never as a fallback: no default slot, no session model and no
/// other configuration section stands in for it. No configuration content is logged and
/// no credential is read, copied or stored here; the device credential vault is
/// deliberately outside this configuration.
pub(crate) async fn load_model_library() -> Option<AIConfig> {
    let service = match get_global_config_service().await {
        Ok(service) => service,
        Err(_) => {
            debug!(
                "Workspace intelligence status could not read the model library: code=config_service_unavailable"
            );
            return None;
        }
    };
    match service.get_effective_ai_config().await {
        Ok(ai) => Some(ai),
        Err(_) => {
            debug!(
                "Workspace intelligence status could not read the model library: code=model_library_unreadable"
            );
            None
        }
    }
}

/// Stable machine-readable code of one control-handle failure.
///
/// The `Display` form of the store error carries the record path, so no caller of
/// this host may print it: only a code crosses this boundary.
pub(crate) fn mutation_error_code(error: &ControlError) -> &'static str {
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
///
/// The scope route reuses this probe so a missing anchor beside control entries is
/// never read as a fresh scope. It is the host owner's one bounded answer to "does
/// the authoritative control root hold anything", and widening it here keeps a
/// second probe from being written next to it.
pub(crate) fn control_directory_has_entries(paths: &PathManager) -> bool {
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

/// The status projection's model-library contract, over real control records.
///
/// Every case here observes one persisted record through [`observe_status`], which is the
/// call the app-facing status projection makes, and states which tiers read the library at
/// all and what a reference that cannot resolve keeps.
#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::path::Path;

    use openbitfun_services_core::workspace_intelligence_store::{
        ControlFieldUpdate, ControlGenerationExpectation, WorkspaceIntelligenceControlPatch,
        WorkspaceIntelligenceStore,
    };

    use super::*;
    use crate::service::config::types::AIModelConfig;
    use crate::service::workspace_intelligence::control::{
        ControlAuthority, ControlMutation, ControlMutationOutcome,
    };
    use crate::service::workspace_intelligence::mode::{
        DerivedMode, WorkspaceIntelligenceTier, WorkspaceModelState,
    };
    use crate::service::workspace_intelligence::policy::CONTROL_SCHEMA_VERSION;

    const WORKSPACE: &str = "workspace-status";
    const REFERENCE: &str = "workspace-model-a";

    fn host_key() -> HostExecutionDomainKey {
        HostExecutionDomainKey::new("host-status", LOCAL_EXECUTION_DOMAIN)
            .expect("the fixture host key is valid")
    }

    fn control(root: &Path) -> WorkspaceIntelligenceControl {
        WorkspaceIntelligenceControl::with_root(root.to_path_buf(), host_key())
    }

    fn scope() -> WorkspaceControlScope {
        WorkspaceControlScope::new(&host_key(), WORKSPACE).expect("the fixture scope is valid")
    }

    fn scope_of(workspace_id: &str) -> WorkspaceControlScope {
        WorkspaceControlScope::new(&host_key(), workspace_id).expect("the fixture scope is valid")
    }

    /// A library holding one model with the given id and enabled state.
    fn library(id: &str, enabled: bool) -> Option<AIConfig> {
        Some(AIConfig {
            models: vec![AIModelConfig {
                id: id.to_owned(),
                name: id.to_owned(),
                enabled,
                ..Default::default()
            }],
            ..Default::default()
        })
    }

    /// Writes one record through the store owner, exactly as a mutation does.
    async fn seed_record(
        root: &Path,
        scope: &WorkspaceControlScope,
        enabled: bool,
        reference: Option<&str>,
    ) {
        WorkspaceIntelligenceStore::new(root.to_path_buf(), vec![CONTROL_SCHEMA_VERSION])
            .update(
                &scope.as_str(),
                ControlGenerationExpectation::Absent,
                WorkspaceIntelligenceControlPatch {
                    enabled: ControlFieldUpdate::Set(enabled),
                    model_ref: reference
                        .map(|value| ControlFieldUpdate::Set(value.to_owned()))
                        .unwrap_or_default(),
                    ..Default::default()
                },
            )
            .await
            .expect("the fixture must be able to write one control record");
    }

    /// The single control record of a fixture root.
    fn record_path(root: &Path) -> std::path::PathBuf {
        let mut files: Vec<std::path::PathBuf> = std::fs::read_dir(root)
            .expect("the fixture control root exists")
            .map(|entry| entry.expect("a readable directory entry").path())
            .filter(|path| path.extension().and_then(|value| value.to_str()) == Some("json"))
            .collect();
        files.sort();
        assert_eq!(files.len(), 1, "the fixture wrote exactly one control record");
        files.pop().expect("one record path")
    }

    fn record_bytes(root: &Path) -> Vec<u8> {
        std::fs::read(record_path(root)).expect("the fixture record is readable")
    }

    /// A loader that counts every time the projection asks for the library.
    fn counting_loader<'a>(
        loads: &'a Cell<usize>,
        snapshot: &'a Option<AIConfig>,
    ) -> impl Fn() -> std::future::Ready<Option<AIConfig>> + 'a {
        move || {
            loads.set(loads.get() + 1);
            std::future::ready(snapshot.clone())
        }
    }

    fn mode_reference(mode: &DerivedMode) -> Option<&str> {
        mode.model_ref.as_ref().map(WorkspaceModelRef::as_str)
    }

    /// Blocks a regression where the status projection future stops being `Send` and the
    /// composition roots that await it — the desktop command layer among them — stop
    /// compiling, or have to move a local read off the multi-threaded runtime.
    ///
    /// The production loader is the only one asserted here: a test loader that counts
    /// through a `Cell` is deliberately not `Sync`, and is used from single-threaded tests
    /// only.
    #[test]
    fn the_status_projection_future_stays_send() {
        fn assert_send<T: Send>(_: T) {}

        let root = std::path::PathBuf::from("unused-status-root");
        let control = control(&root);
        let library = StatusModelLibrary::new();
        assert_send(observe_status(&control, &scope(), &library, load_model_library));
    }

    /// Blocks a regression where a tier that binds no model still serializes the
    /// configuration: `Off` (no record, and an explicitly off record that keeps a
    /// reference) and `Baseline` must all report their tier with zero library reads.
    #[tokio::test]
    async fn off_and_baseline_projections_read_no_model_library() {
        let off = tempfile::tempdir().expect("temporary root");
        let loads = Cell::new(0);
        let snapshot = library(REFERENCE, true);
        let library_cache = StatusModelLibrary::new();
        let observed = observe_status(
            &control(off.path()),
            &scope(),
            &library_cache,
            counting_loader(&loads, &snapshot),
        )
        .await
        .expect("a missing record is an observation");
        assert_eq!(observed.mode.tier, WorkspaceIntelligenceTier::Off);
        assert_eq!(loads.get(), 0, "an off tier must read no model library");

        let closed = tempfile::tempdir().expect("temporary root");
        seed_record(closed.path(), &scope(), false, Some(REFERENCE)).await;
        let loads = Cell::new(0);
        let library_cache = StatusModelLibrary::new();
        let observed = observe_status(
            &control(closed.path()),
            &scope(),
            &library_cache,
            counting_loader(&loads, &snapshot),
        )
        .await
        .expect("an off record is an observation");
        assert_eq!(observed.mode.tier, WorkspaceIntelligenceTier::Off);
        assert_eq!(observed.mode.model_ref, None);
        assert_eq!(
            loads.get(),
            0,
            "an off record that keeps a reference must still read no model library"
        );

        let baseline = tempfile::tempdir().expect("temporary root");
        seed_record(baseline.path(), &scope(), true, None).await;
        let loads = Cell::new(0);
        let library_cache = StatusModelLibrary::new();
        let observed = observe_status(
            &control(baseline.path()),
            &scope(),
            &library_cache,
            counting_loader(&loads, &snapshot),
        )
        .await
        .expect("a baseline record is an observation");
        assert_eq!(observed.mode.tier, WorkspaceIntelligenceTier::Baseline);
        assert!(!observed.mode.is_degraded());
        assert_eq!(loads.get(), 0, "a baseline tier must read no model library");
    }

    /// Blocks a regression where the status projection reports a bound model without its
    /// display name, or pays a second library read for it: the name comes from the same one
    /// snapshot the row already got, and a tier that binds no model reads nothing at all.
    #[tokio::test]
    async fn the_model_name_comes_from_the_same_single_library_read() {
        let root = tempfile::tempdir().expect("temporary root");
        seed_record(root.path(), &scope(), true, Some(REFERENCE)).await;

        let loads = Cell::new(0);
        let snapshot = library(REFERENCE, true);
        let library_cache = StatusModelLibrary::new();
        let (observed, name) = observe_status_with_model_name(
            &control(root.path()),
            &scope(),
            &library_cache,
            counting_loader(&loads, &snapshot),
        )
        .await
        .expect("an enabled record is an observation");
        assert_eq!(observed.mode.tier, WorkspaceIntelligenceTier::Intelligent);
        assert_eq!(name.as_deref(), Some(REFERENCE), "the library's own name");
        assert_eq!(
            loads.get(),
            1,
            "the name is resolved from the read the row already paid for"
        );

        // A model that stopped resolving has no name, and still costs no second read.
        let disabled = library(REFERENCE, false);
        let loads = Cell::new(0);
        let library_cache = StatusModelLibrary::new();
        let (observed, name) = observe_status_with_model_name(
            &control(root.path()),
            &scope(),
            &library_cache,
            counting_loader(&loads, &disabled),
        )
        .await
        .expect("an enabled record is an observation");
        assert!(observed.mode.is_degraded());
        assert_eq!(name, None, "a name is never invented for an unusable model");
        assert_eq!(loads.get(), 1);

        // A tier that binds no model reports no name and performs no read.
        let baseline = tempfile::tempdir().expect("temporary root");
        seed_record(baseline.path(), &scope(), true, None).await;
        let loads = Cell::new(0);
        let library_cache = StatusModelLibrary::new();
        let (observed, name) = observe_status_with_model_name(
            &control(baseline.path()),
            &scope(),
            &library_cache,
            counting_loader(&loads, &snapshot),
        )
        .await
        .expect("a baseline record is an observation");
        assert_eq!(observed.mode.tier, WorkspaceIntelligenceTier::Baseline);
        assert_eq!(name, None);
        assert_eq!(loads.get(), 0, "a baseline tier reads no model library");
    }

    /// Blocks a regression where an intelligent row is projected from the probe alone, and
    /// where one row costs more than the single library read it needs.
    #[tokio::test]
    async fn an_intelligent_projection_reads_the_library_once_and_resolves() {
        let root = tempfile::tempdir().expect("temporary root");
        seed_record(root.path(), &scope(), true, Some(REFERENCE)).await;

        let loads = Cell::new(0);
        let snapshot = library(REFERENCE, true);
        let library_cache = StatusModelLibrary::new();
        let observed = observe_status(
            &control(root.path()),
            &scope(),
            &library_cache,
            counting_loader(&loads, &snapshot),
        )
        .await
        .expect("an enabled record is an observation");

        assert_eq!(loads.get(), 1, "one intelligent row reads the library once");
        assert_eq!(observed.mode.tier, WorkspaceIntelligenceTier::Intelligent);
        assert_eq!(observed.mode.model_state, WorkspaceModelState::Configured);
        assert!(!observed.mode.is_degraded());
        assert_eq!(mode_reference(&observed.mode), Some(REFERENCE));
        assert_eq!(
            observed.mode.delivery,
            CapabilityDelivery::Delivered,
            "a resolved reference never implies a different delivery fact"
        );
    }

    /// Blocks a regression where a batch projection re-reads the library per row, and where
    /// sharing one snapshot could leak a resolution across rows.
    #[tokio::test]
    async fn a_batch_projection_shares_one_library_read_across_intelligent_rows() {
        let root = tempfile::tempdir().expect("temporary root");
        let resolved_scope = scope_of("workspace-resolved");
        let unresolved_scope = scope_of("workspace-unresolved");
        seed_record(root.path(), &resolved_scope, true, Some(REFERENCE)).await;
        seed_record(
            root.path(),
            &unresolved_scope,
            true,
            Some("workspace-model-missing"),
        )
        .await;

        let loads = Cell::new(0);
        let snapshot = library(REFERENCE, true);
        let library_cache = StatusModelLibrary::new();
        let control = control(root.path());
        let first = observe_status(
            &control,
            &resolved_scope,
            &library_cache,
            counting_loader(&loads, &snapshot),
        )
        .await
        .expect("the first row is an observation");
        let second = observe_status(
            &control,
            &unresolved_scope,
            &library_cache,
            counting_loader(&loads, &snapshot),
        )
        .await
        .expect("the second row is an observation");

        assert_eq!(loads.get(), 1, "a batch projection reads the library once for all of its rows");
        assert_eq!(first.mode.model_state, WorkspaceModelState::Configured);
        assert_eq!(
            second.mode.model_state,
            WorkspaceModelState::ConfiguredUnresolvable,
            "each row is resolved against its own reference"
        );
    }

    /// Blocks a regression where an unreadable or unavailable model library resolves a
    /// reference, drops it, or fails the projection instead of degrading the row.
    #[tokio::test]
    async fn an_unreadable_library_degrades_the_row_and_keeps_the_reference() {
        let root = tempfile::tempdir().expect("temporary root");
        seed_record(root.path(), &scope(), true, Some(REFERENCE)).await;

        let loads = Cell::new(0);
        let absent: Option<AIConfig> = None;
        let library_cache = StatusModelLibrary::new();
        let observed = observe_status(
            &control(root.path()),
            &scope(),
            &library_cache,
            counting_loader(&loads, &absent),
        )
        .await
        .expect("an unreadable library is not a failed observation");

        assert_eq!(loads.get(), 1);
        assert_eq!(observed.mode.tier, WorkspaceIntelligenceTier::Intelligent);
        assert!(observed.mode.is_degraded());
        assert_eq!(mode_reference(&observed.mode), Some(REFERENCE));
    }

    /// Blocks a regression where a disabled model resolves, and blocks the one this slice
    /// must not cause either: rewriting, back-filling or dropping the reference of a record
    /// an older build already wrote.
    #[tokio::test]
    async fn a_pre_existing_record_keeps_its_reference_verbatim_and_is_not_rewritten() {
        let root = tempfile::tempdir().expect("temporary root");
        seed_record(root.path(), &scope(), true, Some(REFERENCE)).await;

        // The shape an older build left behind: the switch, the reference and a policy,
        // with no schema version and no control generation.
        let legacy = br#"{"enabled": true, "model_ref": "legacy-model", "policy": {"domains": {"memory": {"enabled": true}}}}"#;
        std::fs::write(record_path(root.path()), legacy).expect("the fixture record is writable");

        let loads = Cell::new(0);
        let disabled = library("legacy-model", false);
        let library_cache = StatusModelLibrary::new();
        let observed = observe_status(
            &control(root.path()),
            &scope(),
            &library_cache,
            counting_loader(&loads, &disabled),
        )
        .await
        .expect("a legacy record is an observation");
        assert_eq!(observed.mode.tier, WorkspaceIntelligenceTier::Intelligent);
        assert!(observed.mode.is_degraded());
        assert_eq!(mode_reference(&observed.mode), Some("legacy-model"));
        assert_eq!(
            record_bytes(root.path()),
            legacy.to_vec(),
            "projecting the status must not rewrite a legacy record"
        );

        // The same record with a usable model resolves without being rewritten either.
        let loads = Cell::new(0);
        let enabled = library("legacy-model", true);
        let library_cache = StatusModelLibrary::new();
        let observed = observe_status(
            &control(root.path()),
            &scope(),
            &library_cache,
            counting_loader(&loads, &enabled),
        )
        .await
        .expect("a legacy record is an observation");
        assert_eq!(observed.mode.tier, WorkspaceIntelligenceTier::Intelligent);
        assert!(!observed.mode.is_degraded());
        assert_eq!(mode_reference(&observed.mode), Some("legacy-model"));
        assert_eq!(
            record_bytes(root.path()),
            legacy.to_vec(),
            "a resolvable reference is still not a reason to write the record"
        );
    }

    /// Blocks a regression where the status projection reaches the library for a caller
    /// that only reads the authority: the OFF mutation must still work with no
    /// configuration at all.
    #[tokio::test]
    async fn the_off_mutation_observes_the_record_without_a_library() {
        let root = tempfile::tempdir().expect("temporary root");
        seed_record(root.path(), &scope(), true, Some(REFERENCE)).await;

        let observed = control(root.path())
            .observe(&scope(), status_delivery(), resolution_not_consulted)
            .await
            .expect("an enabled record is an observation");

        assert!(matches!(
            observed.authority,
            ControlAuthority::Observed { generation: 1, .. }
        ));
        assert_eq!(observed.mode.tier, WorkspaceIntelligenceTier::Intelligent);
        assert!(
            observed.mode.is_degraded(),
            "the probe resolves nothing, so the mutation path never claims a usable model"
        );

        // The same handle can also apply the OFF mutation the authority allowed.
        let outcome = control(root.path())
            .apply(
                &scope(),
                ControlGenerationExpectation::Exactly(1),
                ControlMutation::SetEnabled(false),
            )
            .await
            .expect("the OFF mutation applies");
        assert!(matches!(outcome, ControlMutationOutcome::Applied(_)));
    }
}
