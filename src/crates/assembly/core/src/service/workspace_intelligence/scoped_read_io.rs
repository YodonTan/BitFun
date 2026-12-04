//! IO half of the scoped workspace intelligence read (WP2.1).
//!
//! This module answers two questions about one workspace, and it is the only
//! place in the scoped-read path that touches storage:
//!
//! - does this workspace switch workspace intelligence on, so a caller may read
//!   scoped content at all;
//! - what does this host's cognition partition of that workspace hold right now.
//!
//! # Authority and read-only behavior
//!
//! The host identity comes from the persisted storage anchor through
//! [`read_persisted_host_id_state`], which never creates, repairs or deletes the
//! anchor. The tier comes from the control record through [`observe_local_tier`],
//! which reads it once through the same `observe` entry the host facade uses, so
//! this module cannot disagree with the host about what "on" means. That entry is
//! the only place a local tier is derived from persisted facts, so the scoped read
//! and the permission commit-point gate cannot observe two different records for
//! one workspace. The partition is read through the core cognition handle, which is
//! read-only: it creates no root, no record and no schema, and it never resets or
//! deletes anything.
//!
//! A missing anchor, a blank workspace id or an unreadable control record is
//! reported as [`ScopedReadDiagnostic::ScopeUnavailable`] and the caller injects
//! nothing. There is deliberately no default scope, no path-derived scope and no
//! fallback to another workspace's partition.
//!
//! # Scope route (D26)
//!
//! [`resolve_scope_route`] turns the same one observation into the three-state
//! route the memory paths consume: a routed scope, a scope no record routes, and
//! a scope whose record exists but cannot be decided. The tier projection stays what
//! it always was — [`observe_local_tier`] answers `Off` for a damaged record because
//! the permission commit point depends on that fail-closed tier — and the route keeps
//! the fact the tier alone loses: a damaged record is `Unavailable`, not `NotRouted`,
//! so it never lets the legacy chain run (AC-20). A host that lost its storage anchor
//! while the authoritative control root still holds entries is `Unavailable` too,
//! because no anchor can attribute a record that may be ON; only a vacant control root
//! proves the fresh-install `NotRouted` case. [`observe_legacy_scope`] projects the
//! runtime-only witness that keeps the control generation (or the proved absence) a
//! legacy job is fenced by. Resolution is read-only throughout: it writes no control
//! record, no anchor and no cognition row.
//!
//! Host tenure is not consulted in this slice: whether this process currently holds
//! the scope's owner lease is not part of the decision, so the read is gated on the
//! derived tier plus the partition content only. The P3 first-enable work must add
//! the tenure gate before a read is treated as proof that this host owns the scope.
//!
//! # Legacy commit fence and the anchor bootstrap fence (D26/R29)
//!
//! [`lock_legacy_scope`] is the serialization the legacy phase 1 commit re-validates
//! its claim witness under, and it holds two cross-process guards, in this order:
//!
//! 1. the owner anchor bootstrap fence ([`acquire_legacy_anchor_bootstrap`]) over
//!    `host-anchor.json.lock`, the same inert entry the anchor mint uses;
//! 2. the scope's own control record lock, and only when this host has an anchor to
//!    compose a scope from.
//!
//! The fence comes first and exists for exactly one window: a host that has not
//! minted its storage anchor yet cannot name a scope, so it has no control record and
//! no record lock, and the confirmed first enable always mints the anchor before it
//! writes anything. Without the fence the enable's final source fingerprint plus its
//! promotion and a legacy job's check plus write could interleave, and the enable's
//! source-staleness preview would be the only thing standing between them. The fence
//! makes the two one linearized decision instead: the confirmation takes the same
//! fence before it re-reads the legacy source and holds it through the promotion, so
//! either the legacy commit ran entirely before the enable observed the source and
//! committed its output, or it runs entirely after and sees the stored ON record and
//! refuses.
//!
//! The fence mints nothing and proves nothing: taking it creates the inert lock entry
//! and its directory only, the anchor document stays absent, and a fresh scope keeps
//! its proved-absence `NoRecord` route so the legacy chain still runs. Release order
//! is control guard first, fence second, and neither is ever held across model, turn
//! or session work.
//!
//! The global `memories.use_memories` switch still gates the scoped section on the
//! prompt side: a permitted tier is necessary but not sufficient, so an enabled tier
//! never overrides the user's global switch.
//!
//! # Blocking boundary
//!
//! The content read is a blocking SQLite read, so it runs on Tokio's blocking pool
//! and never on a runtime worker. `resolve_scoped_memory_context` still performs its
//! single-row partition observation inside the async context; that is unchanged here
//! and the slice that converges the scoped read (WP2.4) owns moving it onto the same
//! boundary.
//!
//! # What a read returns
//!
//! The content of this workspace's own v2 partition, filtered to what may be
//! injected right now. A v1 partition holds no content table and reports
//! [`ScopedReadDiagnostic::PartitionV1NoContent`]; a v2 partition whose rows are all
//! inactive, expired, shared, self-contradicting or a commitment without a validity
//! bound reports [`ScopedReadDiagnostic::NoEligibleEntries`] and injects nothing.
//! The filter itself is the pure decision of `entries_contract`; this module only
//! projects the stored rows into it and forwards the clock.
//!
//! # Delivery profile
//!
//! Capability delivery is passed as [`CapabilityDelivery::Delivered`] and the
//! model reference is never resolved, because this module consumes the tier only:
//! the derived tier is a function of the control-record switch and the configured
//! reference, and neither depends on the resolution outcome. Not resolving also
//! keeps a prompt build from reaching a model provider.

use log::debug;
use openbitfun_services_core::json_store::JsonFileStore;
use openbitfun_services_core::workspace_intelligence_cognition::{
    StoredCognitionEntry, WorkspaceIntelligenceCognitionError,
};
use openbitfun_services_core::workspace_intelligence_host_anchor::HOST_ANCHOR_FILE_NAME;

use crate::infrastructure::PathManager;
use crate::service::workspace_intelligence::control::{
    ControlAuthority, ControlObservation, WorkspaceIntelligenceControl,
};
use crate::service::workspace_intelligence::entries_contract::{
    project_for_injection, StoredEntryProjection,
};
use crate::service::workspace_intelligence::host::{
    control_directory_has_entries, read_persisted_host_id, read_persisted_host_id_state,
    PersistedHostId, WorkspaceIntelligenceHostReason,
};
use crate::service::workspace_intelligence::host_binding::LOCAL_EXECUTION_DOMAIN;
use crate::service::workspace_intelligence::mode::{
    CapabilityDelivery, WorkspaceIntelligenceTier, WorkspaceModelResolution,
};
use crate::service::workspace_intelligence::partition::{
    CognitionError, WorkspaceIntelligenceCognition,
};
use crate::service::workspace_intelligence::scope::{
    HostExecutionDomainKey, WorkspaceControlScope,
};
use crate::service::workspace_intelligence::scoped_read::{
    LegacyAnchorBootstrap, LegacyControlEvidence, LegacyScopeGuards, LegacyScopeObservation,
    LockedLegacyScope, ScopedMemoryEntry, ScopedMemoryReadContext, ScopedReadDiagnostic,
    ScopeRoute,
};

/// Why a local tier could not be observed. Stable codes, no path, no id.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ScopedTierRefusal {
    /// No storage anchor exists: this host never minted one here.
    AnchorAbsent,
    /// The anchor document exists but this build cannot read it.
    AnchorUnreadable,
    /// The persisted host id and the local execution domain do not compose a host
    /// key, so no scope of this host exists.
    HostKeyUnavailable,
    /// The host key and the workspace id do not compose a control scope.
    ScopeUnavailable,
    /// The control record could not be observed for this host and scope.
    ControlUnavailable,
    /// The owner anchor bootstrap fence could not be taken, so no writer of this
    /// namespace could be excluded and no check may be linearized with a write.
    AnchorBootstrapUnavailable,
}

impl ScopedTierRefusal {
    /// Stable machine-readable reason code. It carries no path and no id.
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::AnchorAbsent => "anchor_absent",
            Self::AnchorUnreadable => "anchor_unreadable",
            Self::HostKeyUnavailable => "host_key_unavailable",
            Self::ScopeUnavailable => "scope_unavailable",
            Self::ControlUnavailable => "control_unavailable",
            Self::AnchorBootstrapUnavailable => "anchor_bootstrap_unavailable",
        }
    }
}

/// The derived tier of this host's control record for one workspace.
///
/// Read-only; creates, repairs and deletes nothing. The one place a local tier is
/// derived from persisted facts, so every caller that asks "what tier is this
/// workspace on this host" answers from the same record and the same scope
/// encoding. The host id is the persisted anchor's and the execution domain is the
/// local one: a tier is never derived from a path, a device, an account or a
/// process fact.
///
/// A missing or damaged record is an observation and not a failure: the control
/// owner derives `Off` from it, so `Ok(Off)` is what an enabled-nowhere workspace
/// and a workspace whose record cannot be parsed both return. Only a handle that
/// refuses to observe the scope it was built for is
/// [`ScopedTierRefusal::ControlUnavailable`], which no caller may read as a tier.
///
/// The tier is a projection of [`observe_scope_control`]; a caller that must tell a
/// damaged record from a missing one asks the route ([`resolve_scope_route`]) instead
/// of widening this answer.
pub(crate) async fn observe_local_tier(
    paths: &PathManager,
    workspace_id: &str,
) -> Result<WorkspaceIntelligenceTier, ScopedTierRefusal> {
    observe_scope_control(paths, workspace_id)
        .await
        .map(|observation| observation.mode.tier)
}

/// Resolves this host's persisted storage anchor, its local execution domain and one
/// workspace scope, then builds the control handle that owns that scope.
///
/// This is the single anchor-to-scope resolution of the read side: every caller that
/// must name this host's control record for a workspace goes through it, so no two
/// callers can compose a different host key, a different execution domain or a
/// different scope encoding. Read-only; mints no anchor and creates nothing. It is
/// crate-visible because the accepted-answer writer names the same scope: a writer that
/// composed its own host key or scope encoding could file an answer under a scope no
/// read ever observes.
pub(crate) async fn resolve_scope_handle(
    paths: &PathManager,
    workspace_id: &str,
) -> Result<(WorkspaceIntelligenceControl, WorkspaceControlScope), ScopedTierRefusal> {
    let host_id = match read_persisted_host_id_state(paths).await {
        PersistedHostId::Present(host_id) => host_id,
        PersistedHostId::Absent => return Err(ScopedTierRefusal::AnchorAbsent),
        // The anchor exists but this build cannot read it. That is a different fact
        // from a host that never minted one, so it is reported separately.
        PersistedHostId::Unreadable => return Err(ScopedTierRefusal::AnchorUnreadable),
    };
    let Some(host) = HostExecutionDomainKey::new(&host_id, LOCAL_EXECUTION_DOMAIN) else {
        return Err(ScopedTierRefusal::HostKeyUnavailable);
    };
    let Some(scope) = WorkspaceControlScope::new(&host, workspace_id) else {
        return Err(ScopedTierRefusal::ScopeUnavailable);
    };
    Ok((WorkspaceIntelligenceControl::for_host(paths, host), scope))
}

/// Resolves this host's persisted anchor, the local execution domain and the
/// workspace scope, then reads the control record once and returns the whole
/// observation.
///
/// Read-only; creates, repairs and deletes nothing. The refusal mapping is the tier
/// observer's own, so a caller that needs the authority keeps exactly the reasons
/// [`observe_local_tier`] reports. An observation that did read a record but could
/// not decode it is `Ok` with a non-authoritative authority, which is why the route
/// can tell "no record" apart from "an unreadable record" while the tier projection
/// cannot.
async fn observe_scope_control(
    paths: &PathManager,
    workspace_id: &str,
) -> Result<ControlObservation, ScopedTierRefusal> {
    let (control, scope) = resolve_scope_handle(paths, workspace_id).await?;

    // The handle observes the same host and scope it was built for, so a refusal
    // here would be a programming fault. It is still reported as a refusal instead
    // of an observation, because no caller may treat an unobserved record as
    // switched on.
    control
        .observe(&scope, CapabilityDelivery::Delivered, |_| {
            WorkspaceModelResolution::Unresolvable
        })
        .await
        .map_err(|_| ScopedTierRefusal::ControlUnavailable)
}

/// Maps one control observation of this host's own scope to the legacy evidence a
/// memory job is fenced by.
///
/// This is the whole evidence contract in one place, so the lock-free observer and
/// the locked one answer with the same codes for the same observation: a missing
/// record is [`LegacyControlEvidence::NoRecord`], a decoded record keeps its
/// generation and its derived tier (so an `Off` record still names the generation a
/// route would lose), and an unreadable record keeps the store's own stable fault
/// code instead of becoming an absence.
fn legacy_evidence_of(observation: &ControlObservation) -> LegacyControlEvidence {
    match observation.authority {
        ControlAuthority::NotObserved => LegacyControlEvidence::NoRecord,
        // The generation travels even when the tier is `Off`, which is the fact a
        // `ScopeRoute::NotRouted` answer loses.
        ControlAuthority::Observed { generation, .. } => LegacyControlEvidence::Recorded {
            generation,
            tier: observation.mode.tier,
        },
        ControlAuthority::Unavailable { fault } => LegacyControlEvidence::Unavailable {
            reason: fault.code(),
        },
    }
}

/// Observes the authoritative control evidence one legacy memory job is fenced by
/// (D26).
///
/// This is the same single observation [`resolve_scope_route`] is derived from, with
/// one addition: when this host has no persisted storage anchor, the authoritative
/// control root is probed before the absence is read as a fresh scope. The probe is
/// the host owner's own bounded existence check — at most one directory entry, nothing
/// opened, parsed or inferred from a file name, and an unreadable directory counts as
/// not vacant — so:
///
/// - a missing anchor beside a vacant control root is
///   [`LegacyControlEvidence::NoRecord`], which is the fresh-install compatibility
///   case (D3);
/// - a missing anchor beside any control entry cannot be attributed to a workspace
///   without the host identity the anchor owns, so it is
///   [`LegacyControlEvidence::Unavailable`] with the host owner's own
///   `anchor_missing_with_records` code. A record that may be an ON record is never
///   read as a fresh OFF, and the legacy chain does not resume for that host;
/// - a damaged anchor, an unusable host key or scope and a control handle that
///   refuses its own scope stay unavailable with their own stable codes.
///
/// Read-only: nothing is minted, reset, repaired, rewritten or scanned beyond that one
/// directory entry. The probe never opens a record, so a damaged record beside a
/// missing anchor is reported by the same bounded fact and its bytes stay untouched.
async fn observe_legacy_control_evidence(
    paths: &PathManager,
    workspace_id: &str,
) -> LegacyControlEvidence {
    match observe_scope_control(paths, workspace_id).await {
        Ok(observation) => legacy_evidence_of(&observation),
        Err(ScopedTierRefusal::AnchorAbsent) => absent_anchor_evidence(paths),
        Err(refusal) => LegacyControlEvidence::Unavailable {
            reason: refusal.as_str(),
        },
    }
}

/// Evidence of a host that has no persisted storage anchor.
///
/// A missing anchor means no scope can be named, so the control root is the only
/// fact left: vacant means this host never switched a scope (the fresh-install
/// compatibility case), and any entry means a record exists that this build cannot
/// attribute to a workspace, which must never be read as a fresh OFF.
fn absent_anchor_evidence(paths: &PathManager) -> LegacyControlEvidence {
    if control_directory_has_entries(paths) {
        LegacyControlEvidence::Unavailable {
            reason: WorkspaceIntelligenceHostReason::AnchorMissingWithRecords.code(),
        }
    } else {
        LegacyControlEvidence::NoRecord
    }
}

/// Observes the legacy memory scope of one workspace as the runtime-only witness a
/// claimed job carries into its phase 1 commit and its phase 2 dispatch (D26).
///
/// Unlike [`resolve_scope_route`], this answer keeps the observed control generation
/// (or the proved absence of control evidence), so an OFF -> ON -> OFF sequence during
/// a legacy job is detectable. The runtime witness is never persisted.
pub(crate) async fn observe_legacy_scope(
    paths: &PathManager,
    workspace_id: &str,
) -> LegacyScopeObservation {
    LegacyScopeObservation::new(
        workspace_id,
        observe_legacy_control_evidence(paths, workspace_id).await,
    )
}

/// Takes the owner anchor bootstrap fence of this host's workspace-intelligence
/// namespace (D26/R29).
///
/// The fence is the owner's own cross-process OS lock over the anchor's own lock
/// entry, `host-anchor.json.lock`, exactly the entry the anchor mint already uses. It
/// is the outermost guard of the workspace-intelligence write order, and it is the
/// only guard that exists for a scope that has no persisted anchor yet — such a scope
/// has no control record and therefore no record lock, so without this fence the
/// confirmed first enable and a legacy memory commit of the same fresh scope could
/// only be ordered by timing.
///
/// Taking it creates nothing but that inert lock entry and the directory holding it:
/// it never mints the anchor document, never writes a control record, never opens a
/// cognition partition and never creates a SQLite file. The anchor document stays
/// absent, so a fresh scope stays fresh.
///
/// A fence that cannot be taken is [`ScopedTierRefusal::AnchorBootstrapUnavailable`]:
/// no writer of this namespace can be excluded then, so every caller fails closed
/// instead of taking an unfenced decision.
///
/// # Order
///
/// The fence is taken before any control-record lock and before any SQLite work, and
/// it is never taken while a control lock or a transaction is held, so adding it
/// leaves the owner's `control -> SQLite` edge untouched. The one caller that already
/// holds a scope lease when it takes the fence is the confirmed initial enable, whose
/// tenure was taken by its own preparation long before; the resulting order
/// `lease -> fence -> control -> SQLite` is a chain, not a cycle, because no path
/// takes a lease while holding the fence.
///
/// It is released by dropping it — or, when one caller fences several scopes, by
/// dropping the last clone of it — and it must never be held across model, turn or
/// session work.
pub(crate) async fn acquire_legacy_anchor_bootstrap(
    paths: &PathManager,
) -> Result<LegacyAnchorBootstrap, ScopedTierRefusal> {
    let anchor_entry = paths
        .workspace_intelligence_dir()
        .join(HOST_ANCHOR_FILE_NAME);
    match JsonFileStore.acquire_cross_process_lock(&anchor_entry).await {
        Ok(guard) => Ok(LegacyAnchorBootstrap::from_owner_guard(guard)),
        Err(_) => Err(ScopedTierRefusal::AnchorBootstrapUnavailable),
    }
}

/// Observes the legacy memory scope of one workspace while holding an already-taken
/// owner anchor bootstrap fence (D26/R29).
///
/// This is [`observe_legacy_scope`] under the fence every legacy commit fence is
/// taken under, so the observation cannot be overtaken by a first enable of the same
/// fresh scope: the enable needs the same fence before it fingerprints the legacy
/// source and promotes the switch, so one of the two runs entirely before the other.
/// The caller supplies the fence instead of this function taking it, which is what
/// lets one owner fence several scopes — a phase 2 publish over a cohort, for
/// instance — without taking the same OS lock twice.
pub(crate) async fn lock_legacy_scope_with_bootstrap(
    paths: &PathManager,
    workspace_id: &str,
    bootstrap: &LegacyAnchorBootstrap,
) -> LockedLegacyScope {
    let (control, scope) = match resolve_scope_handle(paths, workspace_id).await {
        Ok(resolved) => resolved,
        // No anchor: no scope, no record path and no record lock. The fence is still
        // held, because a first enable of this scope is exactly what could arrive now.
        Err(ScopedTierRefusal::AnchorAbsent) => {
            return LockedLegacyScope {
                observation: LegacyScopeObservation::new(
                    workspace_id,
                    absent_anchor_evidence(paths),
                ),
                guard: Some(LegacyScopeGuards::bootstrap_only(bootstrap.clone())),
            };
        }
        Err(refusal) => {
            return LockedLegacyScope {
                observation: LegacyScopeObservation::new(
                    workspace_id,
                    LegacyControlEvidence::Unavailable {
                        reason: refusal.as_str(),
                    },
                ),
                guard: Some(LegacyScopeGuards::bootstrap_only(bootstrap.clone())),
            };
        }
    };

    // The handle observes the same host and scope it was built for, so a refusal here
    // is a programming fault. It is mapped to the same unavailable evidence the
    // lock-free observer reports, so a refused scope is stale instead of permitted,
    // and no guard is handed back: a scope nobody could serialize is never one the
    // caller may write. Dropping the fence here releases it at once.
    match control
        .lock_and_observe(&scope, CapabilityDelivery::Delivered, |_| {
            WorkspaceModelResolution::Unresolvable
        })
        .await
    {
        Ok(locked) => LockedLegacyScope {
            observation: LegacyScopeObservation::new(
                workspace_id,
                legacy_evidence_of(&locked.observation),
            ),
            guard: Some(LegacyScopeGuards::with_control(
                locked.guard,
                bootstrap.clone(),
            )),
        },
        Err(_) => LockedLegacyScope {
            observation: LegacyScopeObservation::new(
                workspace_id,
                LegacyControlEvidence::Unavailable {
                    reason: ScopedTierRefusal::ControlUnavailable.as_str(),
                },
            ),
            guard: None,
        },
    }
}

/// Observes the legacy memory scope of one workspace while holding that scope's own
/// control lock and the owner anchor bootstrap fence (D26/LP8/R29).
///
/// This is [`observe_legacy_scope`] with the owner's serialization primitives around
/// it: the anchor and the scope are resolved by the same [`resolve_scope_handle`] the
/// lock-free observer uses, and the record is read through the control owner's locked
/// read, so the returned observation is exactly the record a concurrent writer of this
/// scope could not replace until the guard is dropped. A caller that owns an
/// already-authorized decision about this scope — the legacy phase 1 commit fence is
/// the only one — re-validates that decision from this observation, and its check plus
/// its own write are then one linearized step against an enable, a disable, any other
/// control mutation of the same record, and the first enable of a scope that has no
/// record yet.
///
/// The two guards are runtime-only: they carry no payload, are never persisted, change
/// no stored shape, id or generation, and release by being dropped. A caller must drop
/// them as soon as its own write is done: they serialize one scope plus the anchor
/// namespace, not the workspace, and they must never be held across model, turn or
/// session work.
///
/// The refusal mapping is the lock-free observer's own, with these deliberate
/// differences:
///
/// - no persisted anchor beside a vacant control root is
///   [`LegacyControlEvidence::NoRecord`] **with the fence and without a control
///   guard**. A host that never minted an anchor cannot compose a scope, so it has
///   neither a record path nor a record lock; the fence is what keeps that proved
///   absence from being overtaken by a first enable of the same scope, which needs the
///   same fence before it fingerprints the legacy source and promotes the switch;
/// - no persisted anchor beside any control entry stays
///   [`LegacyControlEvidence::Unavailable`] with `anchor_missing_with_records`, also
///   under the fence;
/// - a damaged anchor, an unusable host key or workspace id stays unavailable with its
///   own stable code, also under the fence;
/// - a scope whose own lock or read failed is [`LegacyControlEvidence::Unavailable`]
///   with the store's own fault code, **under the fence and without a control guard**
///   ([`LegacyScopeGuards::with_control`] over `None`), so a scope that could not be
///   serialized is never handed back as one the caller may write;
/// - a fence that cannot be taken is [`LegacyControlEvidence::Unavailable`] with
///   `anchor_bootstrap_unavailable` and no guard;
/// - a control handle that refuses the scope it was built for is
///   [`LegacyControlEvidence::Unavailable`] with `control_unavailable` and no guard
///   either: that is a programming fault, and the fence is released at once because no
///   scope can be named for it.
///
/// Only the last two cases hand back no guard at all; every other outcome above keeps
/// the fence, and any observation that is not the proved absence fails closed.
///
/// Nothing here mints, resets, repairs or writes: the only side effects are the owner's
/// own lock entries beside the anchor and the record this host would write.
pub(crate) async fn lock_legacy_scope(
    paths: &PathManager,
    workspace_id: &str,
) -> LockedLegacyScope {
    match acquire_legacy_anchor_bootstrap(paths).await {
        Ok(bootstrap) => {
            lock_legacy_scope_with_bootstrap(paths, workspace_id, &bootstrap).await
        }
        Err(refusal) => LockedLegacyScope {
            observation: LegacyScopeObservation::new(
                workspace_id,
                LegacyControlEvidence::Unavailable {
                    reason: refusal.as_str(),
                },
            ),
            guard: None,
        },
    }
}

/// Resolves which memory circuit owns one workspace scope (D26).
///
/// This is the route the memory paths consume, and it is answered from the same
/// single observation [`observe_legacy_scope`] and the tier projection use, so no two
/// callers can disagree about a scope. Read-only: it writes no control record, no
/// anchor and no cognition row, and it never repairs or deletes a record it cannot
/// decode.
///
/// - No storage anchor beside a vacant control root is [`ScopeRoute::NotRouted`]: a
///   host that never minted one cannot have switched a scope, so a fresh install stays
///   on the legacy chain (D3).
/// - No storage anchor beside control entries is [`ScopeRoute::Unavailable`] with the
///   host owner's `anchor_missing_with_records` code. The anchor is the only identity
///   that attributes a record to a workspace, so a record that may be ON must not be
///   disguised as a fresh OFF (AC-20).
/// - A damaged anchor, an unusable host key, an unusable workspace id and a control
///   handle that refuses its own scope are [`ScopeRoute::Unavailable`] with their own
///   stable reason code. Each one is a control surface that exists but cannot be
///   decided, which is never the same fact as "this scope never switched".
/// - An observation that read no record is [`ScopeRoute::NotRouted`]: a missing
///   record and an explicitly disabled one both keep the legacy chain authoritative.
/// - An observation that read a record and derived a tier permitting scoped reads is
///   [`ScopeRoute::Routed`] at that generation; a record that was read but derives
///   `Off` is [`ScopeRoute::NotRouted`].
/// - A record that could not be decoded is [`ScopeRoute::Unavailable`] with the
///   store's own fault code. AC-20: a known record that is corrupt or of an unknown
///   schema version is never disguised as `Off`, so it cannot let the legacy chain
///   run for a workspace that may well be switched on.
///
/// A `NotRouted` outcome stays quiet in the log because it is the normal state of
/// every workspace that never switched; an `Unavailable` outcome logs one debug line
/// with the reason code and the workspace id, and never a path.
pub(crate) async fn resolve_scope_route(paths: &PathManager, workspace_id: &str) -> ScopeRoute {
    let route =
        ScopeRoute::from_evidence(observe_legacy_control_evidence(paths, workspace_id).await);
    if let ScopeRoute::Unavailable { reason } = route {
        debug!(
            "Workspace intelligence scope route unavailable: workspace_id={} reason={}",
            workspace_id, reason
        );
    }
    route
}

/// Resolves the scoped read decision of one workspace.
///
/// Returns `Some` only when this host's control record for the workspace routes the
/// scope to the scoped path. Every other outcome (no anchor, unusable workspace id,
/// unreadable record, explicit `Off`, unavailable control) returns `None`, which
/// means "keep the legacy path", never "read something else". The wrapper is the
/// scoped content read path's entry point and is kept for that path and its tests; the
/// route decision itself is [`resolve_scope_route`].
// The route decision is `resolve_scope_route`; this wrapper survives for the scoped
// content read path and tests.
#[allow(dead_code)]
pub(crate) async fn resolve_scoped_memory_context(
    paths: &PathManager,
    workspace_id: &str,
) -> Option<ScopedMemoryReadContext> {
    resolve_scope_route(paths, workspace_id)
        .await
        .read_context(workspace_id)
}

/// Reads the scoped cognition content of one workspace against the current clock.
///
/// The first value is `Some(entries)` only when the partition carried content that
/// may be injected right now. The diagnostics say which fact was missing, and an
/// empty read is never replaced by the legacy global memory files.
pub(crate) async fn read_scoped_memory(
    paths: &PathManager,
    workspace_id: &str,
) -> (Option<Vec<ScopedMemoryEntry>>, Vec<ScopedReadDiagnostic>) {
    read_scoped_memory_at(paths, workspace_id, now_unix_ms()).await
}

/// Reads the scoped cognition content of one workspace at a caller-supplied instant.
///
/// A validity bound is compared against `now_unix_ms`, so a test decides expiry
/// instead of the wall clock. Everything else is identical to
/// [`read_scoped_memory`].
pub(crate) async fn read_scoped_memory_at(
    paths: &PathManager,
    workspace_id: &str,
    now_unix_ms: i64,
) -> (Option<Vec<ScopedMemoryEntry>>, Vec<ScopedReadDiagnostic>) {
    let Some(host) = scoped_read_host(paths, workspace_id).await else {
        return (None, vec![ScopedReadDiagnostic::ScopeUnavailable]);
    };
    let Some(scope) = WorkspaceControlScope::new(&host, workspace_id) else {
        return (None, vec![ScopedReadDiagnostic::ScopeUnavailable]);
    };

    let cognition = WorkspaceIntelligenceCognition::for_host(paths, host);
    let read = match tokio::task::spawn_blocking(move || cognition.read_entries(&scope)).await {
        Ok(read) => read,
        // A cancelled or panicked blocking task is a read that did not happen: the
        // caller injects nothing rather than treating it as empty content.
        Err(_) => return (None, vec![ScopedReadDiagnostic::PartitionUnavailable]),
    };
    match read {
        // No record yet: nothing to read, and nothing was created by this call.
        Ok(None) => (None, vec![ScopedReadDiagnostic::PartitionAbsent]),
        Ok(Some(stored)) => {
            let projected = stored
                .iter()
                .map(project_stored_entry)
                .collect::<Vec<_>>();
            let (entries, skipped) = project_for_injection(&projected, now_unix_ms);
            log_skipped_entries(workspace_id, skipped.as_slice());
            if entries.is_empty() {
                (None, vec![ScopedReadDiagnostic::NoEligibleEntries])
            } else {
                (Some(entries), Vec::new())
            }
        }
        // Defensive: the v2 branch above is the only way a content read succeeds, and
        // 39a guarantees a v2 record always carries both content tables. A record that
        // reports "no content table" therefore reports the v1 shape it was read as.
        Err(CognitionError::Store(
            WorkspaceIntelligenceCognitionError::ContentTableAbsent { .. },
        )) => (None, vec![ScopedReadDiagnostic::PartitionV1NoContent]),
        Err(_) => (None, vec![ScopedReadDiagnostic::PartitionUnavailable]),
    }
}

/// Projects one stored row onto the fields the injection decision reads.
///
/// The projection never carries a record id, a partition key or an epoch: the
/// injection decision and the prompt text have no use for a storage identity.
fn project_stored_entry(entry: &StoredCognitionEntry) -> StoredEntryProjection {
    StoredEntryProjection {
        kind: entry.kind.clone(),
        state: entry.state.clone(),
        visibility: entry.visibility.clone(),
        authority: entry.authority.clone(),
        statement: entry.statement.clone(),
        revision: entry.revision,
        valid_until_unix_ms: entry.valid_until_unix_ms,
    }
}

/// Logs one debug line per skip reason, with the number of rows it removed.
///
/// A skipped row is an outcome, not an error: an empty section stays empty and the
/// reason is only visible to an operator.
fn log_skipped_entries(
    workspace_id: &str,
    skipped: &[crate::service::workspace_intelligence::entries_contract::InjectionSkip],
) {
    if skipped.is_empty() {
        return;
    }
    let mut counts: std::collections::BTreeMap<&'static str, usize> =
        std::collections::BTreeMap::new();
    for skip in skipped {
        *counts.entry(skip.as_str()).or_default() += 1;
    }
    for (reason, count) in counts {
        debug!(
            "Scoped memory entries skipped: workspace_id={} reason={} count={}",
            workspace_id, reason, count
        );
    }
}

/// The current wall clock in Unix milliseconds.
///
/// A clock before the Unix epoch or a duration that does not fit in `i64` falls
/// back to the nearest representable instant instead of failing a read.
fn now_unix_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

/// Builds this host's key for a workspace, or reports why it cannot.
///
/// The host id is the persisted anchor's, and the execution domain is the local
/// one: a scoped read never speaks for another domain, and no fact about the
/// machine, the device or the process stands in for either value.
///
/// This is the partition read's key resolution only. A caller that needs the tier
/// asks [`observe_local_tier`], and a caller that needs the route asks
/// [`resolve_scope_route`]; both observe the control record through the same single
/// read, which keeps "no anchor" and "an anchor this build cannot read" apart.
async fn scoped_read_host(
    paths: &PathManager,
    workspace_id: &str,
) -> Option<HostExecutionDomainKey> {
    let Some(host_id) = read_persisted_host_id(paths).await else {
        debug!(
            "Workspace intelligence scoped read skipped: workspace_id={} reason=anchor_absent",
            workspace_id
        );
        return None;
    };

    match HostExecutionDomainKey::new(&host_id, LOCAL_EXECUTION_DOMAIN) {
        Some(host) => Some(host),
        None => {
            debug!(
                "Workspace intelligence scoped read skipped: workspace_id={} reason=host_key_unavailable",
                workspace_id
            );
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use openbitfun_services_core::workspace_intelligence_cognition::{
        NewCognitionEntry, WorkspaceIntelligenceCognitionStore,
    };
    use openbitfun_services_core::workspace_intelligence_host_anchor::{
        HostAnchorEnsure, HostAnchorStore, HOST_ANCHOR_FILE_NAME,
    };
    use openbitfun_services_core::workspace_intelligence_store::{
        ControlFieldUpdate, ControlGenerationExpectation, WorkspaceIntelligenceControlPatch,
        WorkspaceIntelligenceStore,
    };

    use crate::service::workspace_intelligence::cognition::CognitionKind;
    use crate::service::workspace_intelligence::entries::{
        create_human_entry, retire_human_entry,
    };
    use crate::service::workspace_intelligence::entries_contract::NewHumanEntry;
    use crate::service::workspace_intelligence::host::WorkspaceIntelligenceHost;
    use crate::service::workspace_intelligence::mode::WorkspaceIntelligenceTier;
    use crate::service::workspace_intelligence::policy::CONTROL_SCHEMA_VERSION;

    const FIXTURE_WORKSPACE_ID: &str = "workspace-fixture-a";

    fn fixture_paths(user_root: &std::path::Path) -> PathManager {
        PathManager::with_user_root_for_tests(user_root.join("user"))
    }

    async fn mint_anchor(paths: &PathManager) -> String {
        let store =
            HostAnchorStore::new(WorkspaceIntelligenceHost::anchor_root_for_tests(paths));
        match store.ensure().await.expect("the fixture anchor must mint") {
            HostAnchorEnsure::Created(anchor) | HostAnchorEnsure::Existing(anchor) => {
                anchor.host_id().to_owned()
            }
        }
    }

    fn host_key(host_id: &str) -> HostExecutionDomainKey {
        HostExecutionDomainKey::new(host_id, LOCAL_EXECUTION_DOMAIN)
            .expect("the fixture host key is valid")
    }

    /// Writes one control record through the same store and scope encoding the host
    /// uses, at the accepted schema version, with the supplied switch value.
    async fn write_control_record(paths: &PathManager, host_id: &str, enabled: bool) {
        let scope = WorkspaceControlScope::new(&host_key(host_id), FIXTURE_WORKSPACE_ID)
            .expect("the fixture scope is valid");
        let store = WorkspaceIntelligenceStore::new(
            paths.workspace_intelligence_control_dir(),
            vec![CONTROL_SCHEMA_VERSION],
        );
        store
            .update(
                &scope.as_str(),
                ControlGenerationExpectation::Absent,
                WorkspaceIntelligenceControlPatch {
                    enabled: ControlFieldUpdate::Set(enabled),
                    ..Default::default()
                },
            )
            .await
            .expect("the fixture must be able to write one control record");
    }

    /// Writes one control record as a confirmed enable leaves it.
    async fn write_enabled_control_record(paths: &PathManager, host_id: &str) {
        write_control_record(paths, host_id, true).await;
    }

    /// The one control record the fixture wrote, found by its document extension
    /// instead of re-deriving the scope digest the owner hashes it with.
    fn control_record_path(paths: &PathManager) -> std::path::PathBuf {
        std::fs::read_dir(paths.workspace_intelligence_control_dir())
            .expect("the fixture control root exists")
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .find(|path| path.to_string_lossy().ends_with(".json"))
            .expect("the fixture wrote exactly one control record")
    }

    /// Every entry name of the fixture control root, sorted.
    ///
    /// The store leaves its cross-process `.json.lock` sidecar behind, so a byte
    /// comparison must cover the whole entry set instead of assuming one file.
    fn control_root_entries(paths: &PathManager) -> Vec<String> {
        let mut names = std::fs::read_dir(paths.workspace_intelligence_control_dir())
            .expect("the fixture control root exists")
            .filter_map(Result::ok)
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        names.sort();
        names
    }

    #[tokio::test]
    async fn an_anchor_with_an_enabled_record_observes_the_tier_it_stores() {
        let root = tempfile::tempdir().expect("temporary root");
        let paths = fixture_paths(root.path());
        let host_id = mint_anchor(&paths).await;
        write_enabled_control_record(&paths, &host_id).await;

        assert_eq!(
            observe_local_tier(&paths, FIXTURE_WORKSPACE_ID).await,
            Ok(WorkspaceIntelligenceTier::Baseline),
            "an enabled record without a workspace model reference is the baseline tier"
        );
        let context = resolve_scoped_memory_context(&paths, FIXTURE_WORKSPACE_ID)
            .await
            .expect("a permitted tier yields a context");
        assert_eq!(context.tier, WorkspaceIntelligenceTier::Baseline);
    }

    /// No anchor is reported as an absent one, and nothing is created on the way.
    #[tokio::test]
    async fn a_missing_anchor_refuses_the_tier_as_absent() {
        let root = tempfile::tempdir().expect("temporary root");
        let paths = fixture_paths(root.path());

        assert_eq!(
            observe_local_tier(&paths, FIXTURE_WORKSPACE_ID).await,
            Err(ScopedTierRefusal::AnchorAbsent)
        );
        assert!(!paths.workspace_intelligence_dir().exists());
    }

    /// A damaged anchor is a different fact from a missing one, and the tier is
    /// refused as unreadable instead of folding a corrupt document into a host that
    /// never minted an anchor.
    #[tokio::test]
    async fn an_unreadable_anchor_refuses_the_tier_as_unreadable() {
        let root = tempfile::tempdir().expect("temporary root");
        let paths = fixture_paths(root.path());
        mint_anchor(&paths).await;
        let anchor_path = paths
            .workspace_intelligence_dir()
            .join(HOST_ANCHOR_FILE_NAME);
        std::fs::write(&anchor_path, b"not a host anchor").expect("the fixture anchor is writable");

        assert_eq!(
            observe_local_tier(&paths, FIXTURE_WORKSPACE_ID).await,
            Err(ScopedTierRefusal::AnchorUnreadable)
        );
        assert_eq!(
            resolve_scoped_memory_context(&paths, FIXTURE_WORKSPACE_ID).await,
            None
        );
        assert_eq!(
            std::fs::read(&anchor_path).expect("the fixture anchor is readable"),
            b"not a host anchor",
            "observing the tier must not repair or rewrite the anchor"
        );
    }

    /// An anchor without a control record is an observation, not a failure: the
    /// control owner derives `Off` from a missing record, and nothing is created.
    #[tokio::test]
    async fn an_anchor_without_a_control_record_observes_the_off_tier() {
        let root = tempfile::tempdir().expect("temporary root");
        let paths = fixture_paths(root.path());
        mint_anchor(&paths).await;

        assert_eq!(
            observe_local_tier(&paths, FIXTURE_WORKSPACE_ID).await,
            Ok(WorkspaceIntelligenceTier::Off)
        );
        assert!(
            !paths.workspace_intelligence_control_dir().exists(),
            "observing the tier must not create a control record or its root"
        );
        assert_eq!(
            resolve_scoped_memory_context(&paths, FIXTURE_WORKSPACE_ID).await,
            None
        );
    }

    /// The workspace id composes the scope, so an unusable one is refused before any
    /// control read.
    #[tokio::test]
    async fn a_blank_workspace_id_refuses_the_tier_as_an_unavailable_scope() {
        let root = tempfile::tempdir().expect("temporary root");
        let paths = fixture_paths(root.path());
        mint_anchor(&paths).await;

        for workspace_id in ["", "   "] {
            assert_eq!(
                observe_local_tier(&paths, workspace_id).await,
                Err(ScopedTierRefusal::ScopeUnavailable),
                "workspace id {workspace_id:?}"
            );
        }
        assert!(!paths.workspace_intelligence_control_dir().exists());
    }

    /// The `HostKeyUnavailable` arm has no producer through this entry point.
    ///
    /// The only host id that ever reaches the composition is the persisted anchor's,
    /// and its owner accepts exactly 32 lowercase hex characters, so a blank identity
    /// is refused upstream as a damaged anchor and the key guard is never asked. The
    /// fixture states both halves: a minted id always composes a host key, and a
    /// document that declares a blank one is reported as unreadable.
    #[tokio::test]
    async fn a_blank_anchor_identity_is_refused_before_any_host_key_is_composed() {
        let root = tempfile::tempdir().expect("temporary root");
        let paths = fixture_paths(root.path());
        let host_id = mint_anchor(&paths).await;
        assert!(
            HostExecutionDomainKey::new(&host_id, LOCAL_EXECUTION_DOMAIN).is_some(),
            "a minted anchor id always composes a host key"
        );

        let anchor_path = paths
            .workspace_intelligence_dir()
            .join(HOST_ANCHOR_FILE_NAME);
        let document = std::fs::read(&anchor_path).expect("the fixture anchor is readable");
        let mut document: serde_json::Value =
            serde_json::from_slice(&document).expect("the minted anchor document is JSON");
        document["anchor"] = serde_json::json!("");
        std::fs::write(&anchor_path, document.to_string()).expect("the fixture anchor is writable");

        assert_eq!(
            observe_local_tier(&paths, FIXTURE_WORKSPACE_ID).await,
            Err(ScopedTierRefusal::AnchorUnreadable),
            "a blank host identity is filtered by the anchor owner, not by the key guard"
        );
        assert!(
            HostExecutionDomainKey::new("", LOCAL_EXECUTION_DOMAIN).is_none(),
            "the key guard exists, but nothing in this path can hand it a blank id"
        );
    }

    /// AC-20: a record that cannot be decoded is `Unavailable`, never a silent `off`.
    ///
    /// The tier projection is unchanged and still fails closed to `Off`, because the
    /// permission commit point depends on that answer. The route keeps the fact the
    /// tier alone loses: the record exists and cannot be read, so the scope is
    /// unavailable rather than unrouted, and neither the new path nor the legacy chain
    /// may run for it.
    ///
    /// The `ControlUnavailable` refusal needs `observe` itself to fail, which only a
    /// host/scope mismatch does, and this entry point composes both from the one host
    /// it just read. What a damaged record must still satisfy is the safe path: no
    /// tier is derived from it, the record is neither repaired nor rewritten, and the
    /// route never becomes `NotRouted`.
    #[tokio::test]
    async fn an_unreadable_control_record_is_unavailable_and_never_routes_the_scope() {
        let root = tempfile::tempdir().expect("temporary root");
        let paths = fixture_paths(root.path());
        let host_id = mint_anchor(&paths).await;
        write_enabled_control_record(&paths, &host_id).await;
        let record_path = control_record_path(&paths);
        let damaged = b"this is not a control record";
        std::fs::write(&record_path, damaged).expect("the fixture record is writable");

        assert_eq!(
            observe_local_tier(&paths, FIXTURE_WORKSPACE_ID).await,
            Ok(WorkspaceIntelligenceTier::Off),
            "an unreadable record derives no tier, so the fail-closed answer is Off"
        );
        assert_eq!(
            resolve_scope_route(&paths, FIXTURE_WORKSPACE_ID).await,
            ScopeRoute::Unavailable {
                reason: "corrupt_record"
            },
            "a known record that cannot be decoded is never disguised as an off scope"
        );
        assert_eq!(
            resolve_scoped_memory_context(&paths, FIXTURE_WORKSPACE_ID).await,
            None
        );
        assert_eq!(
            std::fs::read(&record_path).expect("the fixture record is readable"),
            damaged,
            "observing the tier must not repair or rewrite the record"
        );
    }

    /// D26: an enabled record routes the scope to the scoped path at the generation
    /// it was observed at.
    #[tokio::test]
    async fn workspace_intelligence_enabled_record_routes_the_scope() {
        let root = tempfile::tempdir().expect("temporary root");
        let paths = fixture_paths(root.path());
        let host_id = mint_anchor(&paths).await;
        write_enabled_control_record(&paths, &host_id).await;

        let route = resolve_scope_route(&paths, FIXTURE_WORKSPACE_ID).await;

        assert_eq!(
            route,
            ScopeRoute::Routed {
                tier: WorkspaceIntelligenceTier::Baseline,
                generation: 1,
            },
            "an enabled record without a workspace model reference routes at baseline"
        );
        assert!(route.blocks_legacy_chain());
        assert!(route.read_context(FIXTURE_WORKSPACE_ID).is_some());
    }

    /// An explicitly disabled record is still a record: it routes nothing and the
    /// legacy chain stays authoritative.
    #[tokio::test]
    async fn workspace_intelligence_disabled_record_is_not_routed() {
        let root = tempfile::tempdir().expect("temporary root");
        let paths = fixture_paths(root.path());
        let host_id = mint_anchor(&paths).await;
        write_control_record(&paths, &host_id, false).await;

        let route = resolve_scope_route(&paths, FIXTURE_WORKSPACE_ID).await;

        assert_eq!(route, ScopeRoute::NotRouted);
        assert!(route.permits_legacy_memory());
        assert!(resolve_scoped_memory_context(&paths, FIXTURE_WORKSPACE_ID)
            .await
            .is_none());
    }

    /// D3: a workspace that never switched has no record, which is off and not an
    /// unavailable control surface.
    #[tokio::test]
    async fn workspace_intelligence_without_a_control_record_is_not_routed() {
        let root = tempfile::tempdir().expect("temporary root");
        let paths = fixture_paths(root.path());
        mint_anchor(&paths).await;

        assert_eq!(
            resolve_scope_route(&paths, FIXTURE_WORKSPACE_ID).await,
            ScopeRoute::NotRouted
        );
        assert!(
            !paths.workspace_intelligence_control_dir().exists(),
            "resolving the route must not create a control record or its root"
        );
    }

    /// A host that never minted an anchor cannot have switched a scope, so a fresh
    /// install is unrouted rather than unavailable.
    #[tokio::test]
    async fn workspace_intelligence_missing_anchor_is_not_routed() {
        let root = tempfile::tempdir().expect("temporary root");
        let paths = fixture_paths(root.path());

        assert_eq!(
            resolve_scope_route(&paths, FIXTURE_WORKSPACE_ID).await,
            ScopeRoute::NotRouted
        );
        assert!(!paths.workspace_intelligence_dir().exists());
    }

    /// AC-20/D26: a missing anchor beside a control record is never a fresh OFF.
    ///
    /// The anchor is the only identity that attributes a control record to a
    /// workspace, so once it is gone the record cannot be read as this scope's. The
    /// route must be unavailable — with the host owner's own bounded-probe code — and
    /// the record's bytes must stay untouched. The probe reads at most one directory
    /// entry; it opens no record and mints nothing.
    #[tokio::test]
    async fn workspace_intelligence_missing_anchor_beside_control_records_is_unavailable() {
        let root = tempfile::tempdir().expect("temporary root");
        let paths = fixture_paths(root.path());
        let host_id = mint_anchor(&paths).await;
        write_enabled_control_record(&paths, &host_id).await;
        let record_path = control_record_path(&paths);
        let stored = std::fs::read(&record_path).expect("the fixture record is readable");
        let entries_before = control_root_entries(&paths);
        let anchor_path = paths
            .workspace_intelligence_dir()
            .join(HOST_ANCHOR_FILE_NAME);
        std::fs::remove_file(&anchor_path).expect("the fixture anchor is removable");

        assert_eq!(
            resolve_scope_route(&paths, FIXTURE_WORKSPACE_ID).await,
            ScopeRoute::Unavailable {
                reason: "anchor_missing_with_records"
            },
            "an ON record must not be read as a fresh off scope just because the anchor is gone"
        );
        let observation = observe_legacy_scope(&paths, FIXTURE_WORKSPACE_ID).await;
        assert!(
            !observation.permits_legacy_memory(),
            "an unattributable control record never permits the legacy chain: {observation:?}"
        );
        assert_eq!(observation.generation(), None);
        assert_eq!(
            std::fs::read(&record_path).expect("the fixture record is readable"),
            stored,
            "resolving the route must not rewrite the record"
        );
        assert!(
            !anchor_path.exists(),
            "a route observation must not mint a replacement anchor"
        );
        assert_eq!(
            control_root_entries(&paths),
            entries_before,
            "the bounded probe leaves the control root exactly as it was"
        );
    }

    /// The same fail-closed answer covers an explicitly disabled record and a damaged
    /// one: without the anchor neither can be attributed to this workspace, so neither
    /// proves a fresh scope.
    #[tokio::test]
    async fn workspace_intelligence_missing_anchor_beside_any_control_entry_is_unavailable() {
        let root = tempfile::tempdir().expect("temporary root");
        let paths = fixture_paths(root.path());
        let host_id = mint_anchor(&paths).await;
        write_control_record(&paths, &host_id, false).await;
        let record_path = control_record_path(&paths);
        let anchor_path = paths
            .workspace_intelligence_dir()
            .join(HOST_ANCHOR_FILE_NAME);
        std::fs::remove_file(&anchor_path).expect("the fixture anchor is removable");

        assert_eq!(
            resolve_scope_route(&paths, FIXTURE_WORKSPACE_ID).await,
            ScopeRoute::Unavailable {
                reason: "anchor_missing_with_records"
            },
            "an unattributable OFF record is still control evidence, not a fresh scope"
        );

        let damaged = b"this is not a control record";
        std::fs::write(&record_path, damaged).expect("the fixture record is writable");
        assert_eq!(
            resolve_scope_route(&paths, FIXTURE_WORKSPACE_ID).await,
            ScopeRoute::Unavailable {
                reason: "anchor_missing_with_records"
            },
            "the bounded probe reports the same fact without opening the damaged record"
        );
        assert_eq!(
            std::fs::read(&record_path).expect("the fixture record is readable"),
            damaged,
            "the probe must not repair or rewrite the record"
        );
    }

    /// D26: the observation witness keeps the OFF generation the route drops, so an
    /// OFF -> ON -> OFF sequence is visible even though both ends are `NotRouted`.
    #[tokio::test]
    async fn workspace_intelligence_legacy_scope_observation_keeps_the_off_generation() {
        let root = tempfile::tempdir().expect("temporary root");
        let paths = fixture_paths(root.path());
        let host_id = mint_anchor(&paths).await;
        write_control_record(&paths, &host_id, false).await;
        let off_generation_1 = observe_legacy_scope(&paths, FIXTURE_WORKSPACE_ID).await;

        let scope = WorkspaceControlScope::new(&host_key(&host_id), FIXTURE_WORKSPACE_ID)
            .expect("the fixture scope is valid");
        let store = WorkspaceIntelligenceStore::new(
            paths.workspace_intelligence_control_dir(),
            vec![CONTROL_SCHEMA_VERSION],
        );
        store
            .update(
                &scope.as_str(),
                ControlGenerationExpectation::Exactly(1),
                WorkspaceIntelligenceControlPatch {
                    enabled: ControlFieldUpdate::Set(true),
                    ..Default::default()
                },
            )
            .await
            .expect("the fixture switches the scope on");
        store
            .update(
                &scope.as_str(),
                ControlGenerationExpectation::Exactly(2),
                WorkspaceIntelligenceControlPatch {
                    enabled: ControlFieldUpdate::Set(false),
                    ..Default::default()
                },
            )
            .await
            .expect("the fixture switches the scope off again");

        let off_generation_3 = observe_legacy_scope(&paths, FIXTURE_WORKSPACE_ID).await;

        assert!(off_generation_1.permits_legacy_memory());
        assert!(off_generation_3.permits_legacy_memory());
        assert_eq!(off_generation_1.diagnostic_code(), "recorded_off");
        assert_eq!(off_generation_1.generation(), Some(1));
        assert_eq!(
            off_generation_3.generation(),
            Some(3),
            "the OFF -> ON -> OFF sequence must leave a newer control generation"
        );
        assert_eq!(
            resolve_scope_route(&paths, FIXTURE_WORKSPACE_ID).await,
            ScopeRoute::NotRouted,
            "the route alone cannot show the difference, which is why the witness exists"
        );
        assert!(
            crate::service::workspace_intelligence::scoped_read::legacy_observation_is_stale(
                Some(&off_generation_1),
                Some(&off_generation_3)
            ),
            "the witness must reject the stale legacy job across the ABA sequence"
        );
    }

    /// A fresh host with no anchor and no control entry observes a proved absence, and
    /// an enabled record observes its generation and never permits legacy work.
    #[tokio::test]
    async fn workspace_intelligence_legacy_scope_observation_distinguishes_absence_and_routing() {
        let fresh_root = tempfile::tempdir().expect("temporary root");
        let fresh_paths = fixture_paths(fresh_root.path());
        let fresh = observe_legacy_scope(&fresh_paths, FIXTURE_WORKSPACE_ID).await;
        assert_eq!(fresh.diagnostic_code(), "no_record");
        assert_eq!(fresh.generation(), None);
        assert!(fresh.permits_legacy_memory());
        assert!(!fresh_paths.workspace_intelligence_dir().exists());

        let root = tempfile::tempdir().expect("temporary root");
        let paths = fixture_paths(root.path());
        let host_id = mint_anchor(&paths).await;
        write_enabled_control_record(&paths, &host_id).await;
        let routed = observe_legacy_scope(&paths, FIXTURE_WORKSPACE_ID).await;
        assert_eq!(routed.diagnostic_code(), "recorded_routed");
        assert_eq!(routed.generation(), Some(1));
        assert!(!routed.permits_legacy_memory());
    }

    /// A fresh scope is fenced even though it has no scope to lock (D26/R29).
    ///
    /// The locked observation is still the proved absence the legacy chain needs, but it
    /// now comes with the owner anchor bootstrap fence: a first enable of the same fresh
    /// scope would require the same fence before it records the legacy source and
    /// promotes the switch. The fence is inert — it creates the anchor's own lock entry
    /// and nothing else, so no anchor document, no control record and no record lock
    /// appear and the fresh scope stays fresh.
    #[tokio::test]
    async fn a_fresh_scope_is_fenced_by_the_inert_anchor_bootstrap_lock() {
        let root = tempfile::tempdir().expect("temporary root");
        let paths = fixture_paths(root.path());

        let locked = lock_legacy_scope(&paths, FIXTURE_WORKSPACE_ID).await;

        assert_eq!(locked.observation.diagnostic_code(), "no_record");
        assert_eq!(locked.observation.generation(), None);
        assert!(locked.observation.permits_legacy_memory());
        assert!(
            locked.holds_bootstrap_fence(),
            "a fresh scope is fenced by the anchor bootstrap lock"
        );
        assert!(
            !locked.holds_control_guard(),
            "a scope with no anchor has no control record and no record lock to take"
        );
        let anchor_root = paths.workspace_intelligence_dir();
        assert!(
            !anchor_root.join(HOST_ANCHOR_FILE_NAME).exists(),
            "the fence must not mint the anchor document"
        );
        assert!(
            anchor_root
                .join(format!("{HOST_ANCHOR_FILE_NAME}.lock"))
                .is_file(),
            "the fence is the owner's own inert anchor lock entry"
        );
        assert!(
            !paths.workspace_intelligence_control_dir().exists(),
            "the fence must not create a control record or its root"
        );

        // The fence is released with the observation, and nothing it left behind blocks
        // the next one.
        drop(locked);
        let again = lock_legacy_scope(&paths, FIXTURE_WORKSPACE_ID).await;
        assert!(again.holds_bootstrap_fence());
        assert_eq!(again.observation.diagnostic_code(), "no_record");
    }

    /// The bootstrap fence really excludes a second holder: while one is held the next
    /// legacy scope lock does not get its observation, and it completes once the first is
    /// released.
    ///
    /// This is the property the fresh-scope case depends on, so it is asserted on the
    /// lock itself instead of through a commit: a scope with no anchor has no control
    /// lock, and the fence is the only thing that can hold it back.
    #[tokio::test]
    async fn a_held_anchor_bootstrap_fence_blocks_the_next_legacy_scope_lock() {
        let root = tempfile::tempdir().expect("temporary root");
        let paths = fixture_paths(root.path());

        let fence = acquire_legacy_anchor_bootstrap(&paths)
            .await
            .expect("the owner anchor bootstrap fence is takeable");
        let mut blocked = Box::pin(lock_legacy_scope(&paths, FIXTURE_WORKSPACE_ID));

        let timeout =
            tokio::time::timeout(std::time::Duration::from_millis(300), &mut blocked).await;
        assert!(
            timeout.is_err(),
            "a second legacy scope lock must wait for the held bootstrap fence"
        );

        drop(fence);
        let locked = blocked.await;
        assert_eq!(locked.observation.diagnostic_code(), "no_record");
        assert!(locked.holds_bootstrap_fence());
    }

    /// A damaged anchor is a control surface that exists but cannot be decided, which
    /// is never the fresh case.
    #[tokio::test]
    async fn workspace_intelligence_damaged_anchor_is_unavailable() {
        let root = tempfile::tempdir().expect("temporary root");
        let paths = fixture_paths(root.path());
        mint_anchor(&paths).await;
        let anchor_path = paths
            .workspace_intelligence_dir()
            .join(HOST_ANCHOR_FILE_NAME);
        let damaged = b"not a host anchor";
        std::fs::write(&anchor_path, damaged).expect("the fixture anchor is writable");

        assert_eq!(
            resolve_scope_route(&paths, FIXTURE_WORKSPACE_ID).await,
            ScopeRoute::Unavailable {
                reason: "anchor_unreadable"
            }
        );
        assert_eq!(
            std::fs::read(&anchor_path).expect("the fixture anchor is readable"),
            damaged,
            "resolving the route must not repair or rewrite the anchor"
        );
    }

    /// AC-20: a record that declares a schema version this build does not accept is
    /// unavailable, never a silent off, and its bytes stay untouched.
    #[tokio::test]
    async fn workspace_intelligence_unsupported_schema_version_is_unavailable() {
        let root = tempfile::tempdir().expect("temporary root");
        let paths = fixture_paths(root.path());
        let host_id = mint_anchor(&paths).await;
        write_enabled_control_record(&paths, &host_id).await;
        let record_path = control_record_path(&paths);
        let document = std::fs::read(&record_path).expect("the fixture record is readable");
        let mut document: serde_json::Value =
            serde_json::from_slice(&document).expect("the fixture record is JSON");
        document["schema_version"] = serde_json::json!(999);
        let rewritten = document.to_string();
        std::fs::write(&record_path, &rewritten).expect("the fixture record is writable");

        assert_eq!(
            resolve_scope_route(&paths, FIXTURE_WORKSPACE_ID).await,
            ScopeRoute::Unavailable {
                reason: "schema_version_unsupported"
            },
            "an unknown schema version is unavailable, not off"
        );
        assert_eq!(
            std::fs::read(&record_path).expect("the fixture record is readable"),
            rewritten.as_bytes(),
            "resolving the route must not rewrite or repair the record"
        );
    }

    /// The workspace id composes the scope, so an unusable one is an unavailable
    /// control surface rather than an unrouted scope.
    #[tokio::test]
    async fn workspace_intelligence_blank_workspace_id_is_unavailable() {
        let root = tempfile::tempdir().expect("temporary root");
        let paths = fixture_paths(root.path());
        mint_anchor(&paths).await;

        assert_eq!(
            resolve_scope_route(&paths, "   ").await,
            ScopeRoute::Unavailable {
                reason: "scope_unavailable"
            }
        );
        assert!(!paths.workspace_intelligence_control_dir().exists());
    }

    /// The observer reports the real reason and the reader keeps its safe path.
    ///
    /// One damaged anchor, three entry points: the tier observer answers
    /// `AnchorUnreadable` instead of folding the document into a host that never
    /// minted one, and both the resolver and the content read inject nothing rather
    /// than falling back to the legacy global memory files.
    #[tokio::test]
    async fn an_unreadable_anchor_is_reported_by_the_observer_and_refused_by_the_reader() {
        let root = tempfile::tempdir().expect("temporary root");
        let paths = fixture_paths(root.path());
        mint_anchor(&paths).await;
        let anchor_path = paths
            .workspace_intelligence_dir()
            .join(HOST_ANCHOR_FILE_NAME);
        std::fs::remove_file(&anchor_path).expect("the fixture anchor is removable");
        std::fs::create_dir(&anchor_path).expect("the fixture anchor path is writable");

        assert_eq!(
            observe_local_tier(&paths, FIXTURE_WORKSPACE_ID).await,
            Err(ScopedTierRefusal::AnchorUnreadable),
            "a directory where the document belongs is an unreadable anchor"
        );
        assert_eq!(
            resolve_scoped_memory_context(&paths, FIXTURE_WORKSPACE_ID).await,
            None
        );
        let (entries, diagnostics) = read_scoped_memory(&paths, FIXTURE_WORKSPACE_ID).await;
        assert!(entries.is_none(), "an unreadable anchor injects nothing");
        assert_eq!(diagnostics, vec![ScopedReadDiagnostic::ScopeUnavailable]);
    }

    #[tokio::test]
    async fn a_missing_anchor_makes_the_scope_unavailable() {
        let root = tempfile::tempdir().expect("temporary root");
        let paths = fixture_paths(root.path());

        let (entries, diagnostics) = read_scoped_memory(&paths, FIXTURE_WORKSPACE_ID).await;

        assert!(entries.is_none());
        assert_eq!(diagnostics, vec![ScopedReadDiagnostic::ScopeUnavailable]);
        assert!(resolve_scoped_memory_context(&paths, FIXTURE_WORKSPACE_ID)
            .await
            .is_none());
        assert!(!paths.workspace_intelligence_dir().exists());
    }

    #[tokio::test]
    async fn an_absent_partition_is_reported_and_not_created() {
        let root = tempfile::tempdir().expect("temporary root");
        let paths = fixture_paths(root.path());
        mint_anchor(&paths).await;

        let (entries, diagnostics) = read_scoped_memory(&paths, FIXTURE_WORKSPACE_ID).await;

        assert!(entries.is_none());
        assert_eq!(diagnostics, vec![ScopedReadDiagnostic::PartitionAbsent]);
        assert!(!paths.workspace_intelligence_cognition_dir().exists());
    }

    #[tokio::test]
    async fn a_v1_partition_reports_that_it_holds_no_content() {
        let root = tempfile::tempdir().expect("temporary root");
        let paths = fixture_paths(root.path());
        owned_scope(&paths).await;

        // Reproduce a record an older build left behind: `partition_state` only, at
        // `user_version = 1`. No writer in this tree produces that shape any more,
        // so the fixture is built at the file-format level.
        let record = std::fs::read_dir(paths.workspace_intelligence_cognition_dir())
            .expect("the cognition root is readable")
            .map(|entry| entry.expect("readable directory entry").path())
            .find(|path| {
                path.extension().and_then(|extension| extension.to_str()) == Some("sqlite")
            })
            .expect("the fixture record exists");
        rusqlite::Connection::open(&record)
            .expect("the fixture record opens")
            .execute_batch(
                "DROP TABLE cognition_entries;
                 DROP TABLE cognition_dependencies;
                 PRAGMA user_version = 1;",
            )
            .expect("the v1 fixture is created");

        let (entries, diagnostics) = read_scoped_memory(&paths, FIXTURE_WORKSPACE_ID).await;

        assert!(entries.is_none());
        assert_eq!(
            diagnostics,
            vec![ScopedReadDiagnostic::PartitionV1NoContent]
        );
    }

    #[tokio::test]
    async fn a_workspace_without_a_control_record_permits_no_read() {
        let root = tempfile::tempdir().expect("temporary root");
        let paths = fixture_paths(root.path());
        mint_anchor(&paths).await;

        assert!(resolve_scoped_memory_context(&paths, FIXTURE_WORKSPACE_ID)
            .await
            .is_none());
        assert!(
            !paths.workspace_intelligence_control_dir().exists(),
            "resolving the context must not write a control record or create its root"
        );
    }

    #[tokio::test]
    async fn a_blank_workspace_id_is_refused() {
        let root = tempfile::tempdir().expect("temporary root");
        let paths = fixture_paths(root.path());
        mint_anchor(&paths).await;

        let (entries, diagnostics) = read_scoped_memory(&paths, "   ").await;

        assert!(entries.is_none());
        assert_eq!(diagnostics, vec![ScopedReadDiagnostic::ScopeUnavailable]);
        assert!(resolve_scoped_memory_context(&paths, "   ").await.is_none());
    }

    #[test]
    fn a_permitted_context_carries_the_tier_it_was_derived_from() {
        let context = ScopedMemoryReadContext {
            workspace_id: FIXTURE_WORKSPACE_ID.to_string(),
            tier: WorkspaceIntelligenceTier::Baseline,
        };

        assert!(context.permits_scoped_read());
        assert_eq!(context.workspace_id, FIXTURE_WORKSPACE_ID);
    }

    /// A fixture host whose control record is irrelevant here: these tests read the
    /// partition content only.
    const NOW: i64 = 1_700_000_000_000;

    async fn owned_scope(
        paths: &PathManager,
    ) -> (HostExecutionDomainKey, WorkspaceControlScope) {
        let host_id = mint_anchor(paths).await;
        let host = host_key(&host_id);
        let scope = WorkspaceControlScope::new(&host, FIXTURE_WORKSPACE_ID)
            .expect("the fixture scope is valid");
        WorkspaceIntelligenceCognition::for_host(paths, host.clone())
            .initialize(&scope)
            .expect("the fixture v2 partition must initialize");
        (host, scope)
    }

    fn human_entry(kind: CognitionKind, statement: &str) -> NewHumanEntry {
        NewHumanEntry {
            kind,
            statement: statement.to_string(),
            source_resource: None,
            idempotency_key: None,
        }
    }

    #[tokio::test]
    async fn a_created_human_entry_is_injected() {
        let root = tempfile::tempdir().expect("temporary root");
        let paths = fixture_paths(root.path());
        let (host, _scope) = owned_scope(&paths).await;
        create_human_entry(
            &paths,
            &host,
            FIXTURE_WORKSPACE_ID,
            human_entry(CognitionKind::Goal, "ship the scoped read"),
            None,
            NOW,
        )
        .await
        .expect("the entry is created");

        let (entries, diagnostics) =
            read_scoped_memory_at(&paths, FIXTURE_WORKSPACE_ID, NOW).await;

        assert!(diagnostics.is_empty(), "{diagnostics:?}");
        let entries = entries.expect("a created entry must be injected");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].kind, CognitionKind::Goal);
        assert_eq!(entries[0].text, "ship the scoped read");
    }

    #[tokio::test]
    async fn an_empty_v2_partition_reports_no_eligible_entries() {
        let root = tempfile::tempdir().expect("temporary root");
        let paths = fixture_paths(root.path());
        owned_scope(&paths).await;

        let (entries, diagnostics) =
            read_scoped_memory_at(&paths, FIXTURE_WORKSPACE_ID, NOW).await;

        assert!(entries.is_none());
        assert_eq!(diagnostics, vec![ScopedReadDiagnostic::NoEligibleEntries]);
    }

    #[tokio::test]
    async fn a_withdrawn_entry_is_no_longer_injected() {
        let root = tempfile::tempdir().expect("temporary root");
        let paths = fixture_paths(root.path());
        let (host, _scope) = owned_scope(&paths).await;
        let receipt = create_human_entry(
            &paths,
            &host,
            FIXTURE_WORKSPACE_ID,
            human_entry(CognitionKind::Knowledge, "the partition is v2"),
            None,
            NOW,
        )
        .await
        .expect("the entry is created");

        retire_human_entry(
            &paths,
            &host,
            FIXTURE_WORKSPACE_ID,
            &receipt.entry_id,
            receipt.revision,
            "superseded by a newer decision",
            None,
        )
        .await
        .expect("the entry is withdrawn");

        let (entries, diagnostics) =
            read_scoped_memory_at(&paths, FIXTURE_WORKSPACE_ID, NOW).await;

        assert!(entries.is_none());
        assert_eq!(diagnostics, vec![ScopedReadDiagnostic::NoEligibleEntries]);
    }

    #[tokio::test]
    async fn a_commitment_without_a_validity_bound_is_not_injected() {
        let root = tempfile::tempdir().expect("temporary root");
        let paths = fixture_paths(root.path());
        let (host, _scope) = owned_scope(&paths).await;
        create_human_entry(
            &paths,
            &host,
            FIXTURE_WORKSPACE_ID,
            human_entry(CognitionKind::Commitment, "promised without a date"),
            None,
            NOW,
        )
        .await
        .expect("the entry is created");

        let (entries, diagnostics) =
            read_scoped_memory_at(&paths, FIXTURE_WORKSPACE_ID, NOW).await;

        assert!(entries.is_none());
        assert_eq!(diagnostics, vec![ScopedReadDiagnostic::NoEligibleEntries]);
    }

    #[tokio::test]
    async fn only_an_unexpired_validity_bound_is_injected() {
        let root = tempfile::tempdir().expect("temporary root");
        let paths = fixture_paths(root.path());
        let (_host, scope) = owned_scope(&paths).await;
        let store = WorkspaceIntelligenceCognitionStore::new(
            paths.workspace_intelligence_cognition_dir(),
        );
        let store_scope = scope.as_str();
        let mut entry = NewCognitionEntry {
            entry_id: "bounded-1".to_string(),
            kind: "goal".to_string(),
            category: "fact".to_string(),
            authority: "human".to_string(),
            state: "active".to_string(),
            statement: "bounded goal".to_string(),
            visibility: "partition".to_string(),
            shared_scope: None,
            shared_authorization: None,
            source_owner: "human".to_string(),
            source_resource: None,
            source_revision: None,
            observed_at_unix_ms: NOW,
            valid_until_unix_ms: Some(NOW - 1),
            confidence: None,
            revision: 1,
            epoch: 1,
            supersedes: None,
            invalidated_reason: None,
        };
        store
            .commit_entries_with_cursor(&store_scope, None, None, &[entry.clone()], &[])
            .expect("the expired fixture is stored");

        let (entries, diagnostics) =
            read_scoped_memory_at(&paths, FIXTURE_WORKSPACE_ID, NOW).await;
        assert!(entries.is_none(), "an elapsed bound is not injected");
        assert_eq!(diagnostics, vec![ScopedReadDiagnostic::NoEligibleEntries]);

        entry.entry_id = "bounded-2".to_string();
        entry.valid_until_unix_ms = Some(NOW + 1);
        store
            .commit_entries_with_cursor(&store_scope, None, None, &[entry], &[])
            .expect("the live fixture is stored");

        let (entries, diagnostics) =
            read_scoped_memory_at(&paths, FIXTURE_WORKSPACE_ID, NOW).await;
        assert!(diagnostics.is_empty(), "{diagnostics:?}");
        assert_eq!(entries.expect("the live bound is injected").len(), 1);
    }

    /// One record more than a section may carry: the read returns the bounded list and
    /// the rendered section says how many of how many records it shows, instead of
    /// calling a truncated list the complete scoped set.
    #[tokio::test]
    async fn a_read_over_the_entry_bound_reports_how_many_records_it_shows() {
        use crate::service::workspace_intelligence::entries_contract::MAX_INJECTED_ENTRIES;
        use crate::service::workspace_intelligence::scoped_read::render_scoped_memory_reminder;

        let root = tempfile::tempdir().expect("temporary root");
        let paths = fixture_paths(root.path());
        let (_host, scope) = owned_scope(&paths).await;
        let store = WorkspaceIntelligenceCognitionStore::new(
            paths.workspace_intelligence_cognition_dir(),
        );
        let store_scope = scope.as_str();
        let entries = (0..=MAX_INJECTED_ENTRIES)
            .map(|index| NewCognitionEntry {
                entry_id: format!("bounded-{index}"),
                kind: "goal".to_string(),
                category: "fact".to_string(),
                authority: "human".to_string(),
                state: "active".to_string(),
                statement: format!("bounded goal {index}"),
                visibility: "partition".to_string(),
                shared_scope: None,
                shared_authorization: None,
                source_owner: "human".to_string(),
                source_resource: None,
                source_revision: None,
                observed_at_unix_ms: NOW,
                valid_until_unix_ms: None,
                confidence: None,
                revision: 1,
                epoch: 1,
                supersedes: None,
                invalidated_reason: None,
            })
            .collect::<Vec<_>>();
        store
            .commit_entries_with_cursor(&store_scope, None, None, &entries, &[])
            .expect("the bounded fixture is stored");

        let (entries, diagnostics) =
            read_scoped_memory_at(&paths, FIXTURE_WORKSPACE_ID, NOW).await;

        assert!(diagnostics.is_empty(), "{diagnostics:?}");
        let entries = entries.expect("an eligible section is read");
        assert_eq!(entries.len(), MAX_INJECTED_ENTRIES);
        let reminder =
            render_scoped_memory_reminder(&entries, FIXTURE_WORKSPACE_ID)
                .expect("a section renders");
        assert!(
            reminder.contains(&format!(
                "Showing {MAX_INJECTED_ENTRIES} of {} records for this workspace",
                MAX_INJECTED_ENTRIES + 1
            )),
            "the section must state how many of how many records it shows: {reminder}"
        );
        assert!(
            !reminder.contains("complete scoped set for this workspace"),
            "a bounded section must not claim to be complete: {reminder}"
        );
    }
}
