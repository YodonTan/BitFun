//! Scoped workspace intelligence read contract (WP2.1).
//!
//! This module is the pure half of one decision: given a workspace and its
//! derived tier, may the prompt builder read workspace-scoped cognition content
//! for that workspace, and what does the rendered memory section look like.
//!
//! # What this module is
//!
//! It owns seven facts and no behavior beyond them: whether a tier permits the
//! read, the narrow entry shape a read would return, the typed diagnostics of a
//! read that returned nothing, the typed reasons a record outside the reader's
//! partition is refused, the rendering of a non-empty entry list, the three-state
//! scope route that decides which memory circuit owns a workspace
//! ([`ScopeRoute`], D26), and the runtime-only observation witness a legacy memory
//! job is fenced by ([`LegacyScopeObservation`], D26).
//!
//! It performs no IO, reads no clock, writes no log line, and touches no store.
//! The IO half lives in `scoped_read_io`, which resolves the persisted host anchor
//! and reads this host's cognition partition; both halves stay apart so the
//! decision can be tested without a filesystem.
//!
//! # What a permitted read returns
//!
//! The eligible content of this workspace's own v2 partition, projected into
//! [`ScopedMemoryEntry`] and bounded by the injection limits of
//! [`super::entries_contract`]. A v2 partition whose rows are all inactive,
//! expired, shared or a commitment without a validity bound answers
//! [`ScopedReadDiagnostic::NoEligibleEntries`] and no entries. A v1 partition is
//! the explicit degraded case: it holds the partition state only and no content
//! table, so the IO half answers
//! [`ScopedReadDiagnostic::PartitionV1NoContent`] and never upgrades the record to
//! read it. An empty read never falls back to the legacy global memory files: a
//! permitted scoped read that finds nothing injects nothing, because mixing another
//! workspace's content into this workspace's prompt is exactly what the scoped read
//! exists to prevent.
//!
//! The global `memories.use_memories` switch still gates the section: a permitted
//! tier is necessary but not sufficient, and this contract never overrides the
//! user's global switch.
//!
//! # Cross-partition reads
//!
//! This phase has no cross-partition read path. [`explain_visibility`] answers
//! with the reason a record outside the reader's partition, or a share without
//! owner authorization, is refused, so a caller that must answer "unsupported"
//! gets a typed code instead of an empty list that could be mistaken for "there is
//! nothing here".
//!
//! # Remote scenarios
//!
//! This contract is workspace-local. A remote workspace is out of scope here, and
//! the caller keeps the legacy path for it rather than reading a controller-side
//! directory: the remote decision is made by the existing remote-execution gate,
//! not by this module.

use super::cognition::{CognitionKind, CognitionRevision, CognitionVisibility};
use super::entries_contract::kind_code;
use super::mode::{tier_permits_scoped_read, WorkspaceIntelligenceTier};

/// The scoped read decision of one workspace.
///
/// `workspace_id` is the caller's stable workspace identifier, never a path and
/// never a scope key: the scope is an opaque storage identity derived by the IO
/// half, and it must not travel in a prompt-facing structure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ScopedMemoryReadContext {
    /// Stable workspace identifier this read would be scoped to.
    pub(crate) workspace_id: String,
    /// Derived tier the decision was made from.
    pub(crate) tier: WorkspaceIntelligenceTier,
}

impl ScopedMemoryReadContext {
    /// True when this context permits reading scoped cognition content.
    ///
    /// `false` means the caller keeps the legacy path unchanged; it never means
    /// "read the global memory summary instead".
    pub(crate) fn permits_scoped_read(&self) -> bool {
        tier_permits_scoped_read(self.tier)
    }
}

/// Which memory circuit owns one workspace scope (D26).
///
/// Every scope has exactly one of three routing facts, and every memory path is
/// meant to read that fact from this one value instead of deciding for itself:
///
/// - [`ScopeRoute::Routed`]: the scope switch is on and a scoped tier owns the
///   workspace. The new scoped path is authoritative for this scope, so the legacy
///   memory chain must not run for it — no legacy collection, no legacy candidate,
///   no legacy induction or database and global-summary write, and no legacy summary
///   or rule-segment injection. The tier travels on the route so a reader can answer
///   "may this scope read scoped content" without a second control read, and the
///   control generation travels with it so a stale result can be fenced against the
///   generation that produced it.
/// - [`ScopeRoute::NotRouted`]: no route owns the scope. Either no control record
///   exists at all (a workspace that never switched, which D3 keeps compatible by
///   deriving off from a missing record) or the record explicitly disables the
///   scope. The legacy chain stays authoritative and unchanged, which also means OFF
///   keeps its pre-route behavior byte for byte: this state deliberately carries no
///   generation and no cache identity. Because it carries no generation it is a
///   rendering and routing answer only; a legacy job that must prove it did not run
///   across an OFF -> ON -> OFF sequence captures [`LegacyScopeObservation`], which
///   keeps the generation this state drops.
/// - [`ScopeRoute::Unavailable`]: a record exists but cannot be read, or its version
///   cannot be decided. It is never the legacy chain and never a silent off: a
///   record that failed to decode must not be disguised as "off" and let the legacy
///   chain run (AC-20). Both circuits stay closed and the stable reason code is what
///   an operator sees.
///
/// The payloads are a tier, a generation and a static reason code only: a route
/// carries no path, no scope key and no record id, so it can be logged and handed to
/// a prompt-facing caller without leaking storage identity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ScopeRoute {
    /// The scoped path owns this scope; the legacy chain must not run for it.
    Routed {
        /// Derived tier the scope is routed at.
        tier: WorkspaceIntelligenceTier,
        /// Control generation this route was observed at.
        generation: u64,
    },
    /// No route owns the scope: no record, or an explicitly disabled record.
    NotRouted,
    /// A record exists but its state cannot be decided. Fail-closed: neither
    /// circuit runs.
    Unavailable {
        /// Stable reason code of the fact that made the record unavailable.
        reason: &'static str,
    },
}

impl ScopeRoute {
    /// True only when a routed scope may read its scoped cognition content.
    ///
    /// A route that is not [`ScopeRoute::Routed`] answers `false`, which never means
    /// "read the global memory summary instead": the three states above are the whole
    /// decision, and the tier check is the same one the read context applies.
    pub(crate) fn permits_scoped_read(&self) -> bool {
        match self {
            Self::Routed { tier, .. } => tier_permits_scoped_read(*tier),
            Self::NotRouted | Self::Unavailable { .. } => false,
        }
    }

    /// True when the legacy memory chain must not run for this scope.
    ///
    /// Fail-closed: only [`ScopeRoute::NotRouted`] leaves the legacy chain running,
    /// because only that state means "this scope never switched, or was explicitly
    /// switched off". A routed scope is the D26 case this fence exists for, and an
    /// unavailable scope is closed too, because an unreadable record must not be
    /// turned into a silent "off".
    pub(crate) fn blocks_legacy_chain(&self) -> bool {
        !matches!(self, Self::NotRouted)
    }

    /// True only when the legacy memory chain stays authoritative for this scope.
    ///
    /// This is the readable form of [`Self::blocks_legacy_chain`]; both are answered
    /// from one value, so no caller can reach two conclusions about one scope.
    pub(crate) fn permits_legacy_memory(&self) -> bool {
        matches!(self, Self::NotRouted)
    }

    /// Stable machine-readable route code for logs and diagnostics.
    ///
    /// `"routed"` and `"not_routed"` are this module's codes; an unavailable route
    /// answers the fault code it was built from verbatim, so an operator sees the
    /// store's own reason instead of a generic one. A code never carries a path, a
    /// scope key or a record id.
    pub(crate) fn diagnostic_code(&self) -> &'static str {
        match self {
            Self::Routed { .. } => "routed",
            Self::NotRouted => "not_routed",
            Self::Unavailable { reason } => reason,
        }
    }

    /// The cache identity this route fences local caches with, if it has one.
    ///
    /// [`ScopeRoute::NotRouted`] answers `None` on purpose: an off or never-routed
    /// scope must stay byte-identical to the pre-route build, so it gets no new cache
    /// identity, no new cache key to persist and nothing to invalidate.
    ///
    /// A routed scope is fenced by its control generation, so a switch that advances
    /// the generation changes the fence and content cached under an older generation
    /// can no longer be served. An unavailable scope is fenced by its reason code, so
    /// content cached under a routed generation does not survive the transition into
    /// an unreadable record either. The value carries the workspace id plus the
    /// generation or the reason and nothing else; it deliberately has no path and no
    /// `|` separator, so it is not a composite key that could be split apart or
    /// confused with another cache family.
    pub(crate) fn cache_fence(&self, workspace_id: &str) -> Option<String> {
        match self {
            Self::NotRouted => None,
            Self::Routed { generation, .. } => {
                Some(format!("wi:{workspace_id}:routed:{generation}"))
            }
            Self::Unavailable { reason } => {
                Some(format!("wi:{workspace_id}:unavailable:{reason}"))
            }
        }
    }

    /// The scoped read context this route permits, if any.
    ///
    /// Only a routed scope yields a context, and the context carries the routed tier.
    /// The generation stays on the route: it is the fence value, not a fact a read
    /// needs, so it is not spread into the structure a prompt-facing caller receives.
    pub(crate) fn read_context(&self, workspace_id: &str) -> Option<ScopedMemoryReadContext> {
        match self {
            Self::Routed { tier, .. } => Some(ScopedMemoryReadContext {
                workspace_id: workspace_id.to_owned(),
                tier: *tier,
            }),
            Self::NotRouted | Self::Unavailable { .. } => None,
        }
    }

    /// Projects one authoritative control evidence onto the routing answer.
    ///
    /// This is the only mapping from evidence to route, so the route the prompt and
    /// the memory passes consume cannot disagree with the witness a claimed legacy job
    /// carries. A proved absent record and an explicitly off record both answer
    /// [`Self::NotRouted`], which keeps OFF byte-identical to the pre-route build; the
    /// generation those two cases lose is preserved by [`LegacyControlEvidence`].
    pub(crate) fn from_evidence(evidence: LegacyControlEvidence) -> Self {
        match evidence {
            LegacyControlEvidence::NoRecord => Self::NotRouted,
            LegacyControlEvidence::Recorded { tier, .. } if !tier_permits_scoped_read(tier) => {
                Self::NotRouted
            }
            LegacyControlEvidence::Recorded { tier, generation } => {
                Self::Routed { tier, generation }
            }
            LegacyControlEvidence::Unavailable { reason } => Self::Unavailable { reason },
        }
    }
}

/// Authoritative control evidence one legacy memory job was observed against (D26).
///
/// [`ScopeRoute`] answers which memory circuit owns a scope right now and, for a
/// `NotRouted` scope, deliberately carries no generation so an OFF prompt-cache
/// identity and rendering stay byte-identical to the pre-route build. That is the
/// right value for a routing or rendering decision and the wrong value for a legacy
/// commit fence: an explicit OFF record at generation `1` and the same record
/// switched ON and back OFF at generation `3` both resolve to `ScopeRoute::NotRouted`,
/// so a fence built on the route alone cannot tell an unchanged OFF scope from one
/// that left and re-entered the legacy chain while a job was in flight (D26 ABA).
///
/// This value keeps the facts the route loses: the observed control generation, or
/// the proved absence of control evidence. It is runtime-only — nothing here is
/// persisted — and it is derived from the same single control observation the route
/// is derived from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LegacyControlEvidence {
    /// No control record exists for this scope: a fresh or never-switched scope
    /// whose legacy chain stays compatible (D3). Non-host consumers retain this
    /// compatibility value without inspecting persisted control evidence.
    NoRecord,
    /// One authoritative control record was read at this generation.
    Recorded {
        /// Control generation the record carried.
        generation: u64,
        /// Tier that record derived. It is kept so a routed record can never pass
        /// for an OFF one, even if two observations were compared only by generation.
        tier: WorkspaceIntelligenceTier,
    },
    /// Control evidence exists but cannot be attributed to this scope or decoded.
    Unavailable {
        /// Stable reason code of the fact that made the evidence undecidable.
        reason: &'static str,
    },
}

impl LegacyControlEvidence {
    /// True when this evidence leaves the legacy chain authoritative.
    ///
    /// Only a proved absence of control evidence and a record that derives `Off`
    /// qualify. A routed record, an unreadable record and unattributable control
    /// evidence never do.
    pub(crate) fn permits_legacy_memory(self) -> bool {
        match self {
            Self::NoRecord => true,
            Self::Recorded { tier, .. } => !tier_permits_scoped_read(tier),
            Self::Unavailable { .. } => false,
        }
    }

    /// Observed control generation, when a record was read.
    ///
    /// `None` means no record was observed or the control evidence was undecidable;
    /// it never stands for generation zero.
    pub(crate) fn generation(self) -> Option<u64> {
        match self {
            Self::Recorded { generation, .. } => Some(generation),
            Self::NoRecord | Self::Unavailable { .. } => None,
        }
    }

    /// Stable machine-readable code for logs and diagnostics.
    ///
    /// `"recorded_off"` and `"recorded_routed"` keep the generation facts apart in an
    /// operator log; an unavailable evidence answers the store's or the host's own
    /// reason code verbatim. A code never carries a path, a scope key or a record id.
    pub(crate) fn diagnostic_code(self) -> &'static str {
        match self {
            Self::NoRecord => "no_record",
            Self::Recorded { tier, .. } if tier_permits_scoped_read(tier) => "recorded_routed",
            Self::Recorded { .. } => "recorded_off",
            Self::Unavailable { reason } => reason,
        }
    }
}

/// The runtime-only observation witness one legacy memory job carries from its claim
/// to its phase 1 commit and its phase 2 dispatch (D26).
///
/// It binds the evidence to the workspace scope it was observed for, so two
/// observations of different scopes never compare equal even if they carry the same
/// generation. It is created at the moment a legacy candidate is claimed, never
/// persisted, and re-observed immediately before a commit or a dispatch: a missing or
/// unreadable observation on either side is stale.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LegacyScopeObservation {
    workspace_id: String,
    evidence: LegacyControlEvidence,
}

impl LegacyScopeObservation {
    /// Binds one evidence observation to the workspace scope it was read for.
    pub(crate) fn new(workspace_id: &str, evidence: LegacyControlEvidence) -> Self {
        Self {
            workspace_id: workspace_id.to_owned(),
            evidence,
        }
    }

    /// The witness of a scope no control evidence exists for.
    ///
    /// This is what a build without the workspace-intelligence host can observe: it
    /// has no control store, so it cannot contradict the legacy chain and answers the
    /// same `NotRouted`-compatible fact a vacant control root answers.
    pub(crate) fn no_record(workspace_id: &str) -> Self {
        Self::new(workspace_id, LegacyControlEvidence::NoRecord)
    }

    /// Workspace scope this observation is bound to.
    pub(crate) fn workspace_id(&self) -> &str {
        &self.workspace_id
    }

    /// The control evidence this observation read.
    pub(crate) fn evidence(&self) -> LegacyControlEvidence {
        self.evidence
    }

    /// True when this observation leaves the legacy chain authoritative.
    pub(crate) fn permits_legacy_memory(&self) -> bool {
        self.evidence.permits_legacy_memory()
    }

    /// Observed control generation, when a record was read.
    pub(crate) fn generation(&self) -> Option<u64> {
        self.evidence.generation()
    }

    /// Stable machine-readable code for logs and diagnostics.
    pub(crate) fn diagnostic_code(&self) -> &'static str {
        self.evidence.diagnostic_code()
    }
}

/// The owner's cross-process anchor bootstrap fence.
///
/// One inert cross-process OS lock over this host's own `host-anchor.json` lock
/// entry, and the outermost guard of the workspace-intelligence write order. It
/// exists for the one window that has no scope to fence: a host that has not minted
/// its storage anchor yet cannot name a scope, so it has no control record and no
/// control lock, and the confirmed first enable and a legacy memory commit of the
/// same fresh scope would otherwise race between the enable's final source
/// fingerprint plus promotion and the legacy job's check plus write. Without this
/// fence the enable can store its ON record at generation `1` after the legacy job
/// proved the scope absent, and the legacy job then still writes its output.
///
/// Taking it creates nothing but the owner's own inert `host-anchor.json.lock` (and
/// the directory that holds it): no anchor document, no control record, no cognition
/// row and no SQLite file. It never mints the anchor, so the fresh scope stays fresh,
/// and it is not a tenancy marker — no read path treats it as evidence of anything.
///
/// Runtime-only: it carries no payload, is never persisted, changes no stored shape,
/// id or generation, and releases by being dropped. Cloning shares the same physical
/// OS lock, and the fence is released when the last clone is dropped, so a caller
/// that must fence several scopes takes it once and passes clones instead of taking
/// it a second time — a second acquisition in one process would block on the same
/// inode forever.
#[derive(Clone)]
pub(crate) struct LegacyAnchorBootstrap {
    guard: std::sync::Arc<openbitfun_services_core::json_store::JsonFileCrossProcessLock>,
}

impl LegacyAnchorBootstrap {
    /// Binds an already-acquired owner guard.
    ///
    /// Only the owner of the anchor bootstrap path constructs this, so a fence always
    /// describes the OS lock that was really taken.
    pub(crate) fn from_owner_guard(
        guard: openbitfun_services_core::json_store::JsonFileCrossProcessLock,
    ) -> Self {
        Self {
            guard: std::sync::Arc::new(guard),
        }
    }
}

/// The two cross-process guards one locked legacy scope holds.
///
/// The scope's own control guard is kept separately from the anchor bootstrap fence
/// so the release order is structural rather than incidental: the control guard is
/// released strictly before the fence, because the fence is the outer of the two and
/// holding it while a scope lock is still closing would widen the one step it exists
/// to serialize.
pub(crate) struct LegacyScopeGuards {
    /// The scope's own cross-process control guard; released first.
    control: Option<openbitfun_services_core::json_store::JsonFileCrossProcessLock>,
    /// The owner anchor bootstrap fence; released last.
    #[allow(
        dead_code,
        reason = "held for its Drop: the fence is released when this value goes away"
    )]
    bootstrap: LegacyAnchorBootstrap,
}

impl LegacyScopeGuards {
    /// The fence alone, for the no-anchor case where no scope and therefore no record
    /// lock can be named.
    pub(crate) fn bootstrap_only(bootstrap: LegacyAnchorBootstrap) -> Self {
        Self {
            control: None,
            bootstrap,
        }
    }

    /// The fence plus the control guard of the scope it fenced.
    ///
    /// The control guard is optional only because the owner's locked read reports it
    /// that way; a successful locked read always carries one, and
    /// [`Self::control_is_locked`] answers from it instead of assuming.
    pub(crate) fn with_control(
        control: Option<openbitfun_services_core::json_store::JsonFileCrossProcessLock>,
        bootstrap: LegacyAnchorBootstrap,
    ) -> Self {
        Self {
            control,
            bootstrap,
        }
    }

    /// True while the scope's own control lock is held.
    pub(crate) fn control_is_locked(&self) -> bool {
        self.control.is_some()
    }
}

impl Drop for LegacyScopeGuards {
    /// Releases the scope's control guard and then the fence, in that order.
    fn drop(&mut self) {
        // Explicit: the per-scope control guard goes first, and the fence only after
        // this body returned.
        let control = self.control.take();
        drop(control);
    }
}

/// One legacy scope observation taken while that scope's control lock, or at least
/// the owner anchor bootstrap fence, is held.
///
/// This is the witness a legacy phase 1 commit is fenced by, read under the owner
/// serialization primitives instead of beside them: the observation and the guards
/// come from one locked read, so the commit's staleness check and its own write are
/// one linearized step against every other writer of the same control record — and,
/// because the bootstrap fence is always held here, against the confirmed first
/// enable of a scope that has no record and no record lock at all. Both guards are
/// runtime-only and never persisted: they carry no payload, they are released by
/// being dropped, and no stored shape, id or generation changes because of them.
///
/// Which guard a locked observation carries, and what `None` means:
///
/// - a fresh scope — no persisted anchor — is the proved absence with
///   `Some(LegacyScopeGuards::bootstrap_only(..))`: no control record and no record lock
///   can exist, but the fence still covers the commit's check and write;
/// - a scope this host cannot name (a damaged anchor, an unusable host key, a blank
///   workspace id, or control entries beside a missing anchor) is `Unavailable` with
///   `Some(LegacyScopeGuards::bootstrap_only(..))` as well;
/// - a scope whose own lock or read failed is `Unavailable` with
///   `Some(LegacyScopeGuards::with_control(None, ..))`: the fence is still held and only
///   the control guard is missing, so a scope nobody could serialize is never one the
///   caller may write while a first enable is still fenced out;
/// - `guard: None` is deliberate in exactly two cases, and [`Self::observation`] is
///   `Unavailable` in both: the bootstrap fence itself could not be taken, or the control
///   handle refused the scope it was built for (a programming fault, which releases the
///   fence at once). A build that does not compile the host has no control evidence and
///   no fence to take, and constructs the proved absence the way it always has.
pub(crate) struct LockedLegacyScope {
    /// The scope observation, projected exactly like [`LegacyScopeObservation`].
    pub(crate) observation: LegacyScopeObservation,
    /// The cross-process guards held until this value is dropped.
    pub(crate) guard: Option<LegacyScopeGuards>,
}

impl LockedLegacyScope {
    /// True while this observation still holds the owner anchor bootstrap fence.
    ///
    /// Every lock of the legacy commit fence is covered by it, so this is the fact a
    /// test asserts instead of naming the OS guard.
    pub(crate) fn holds_bootstrap_fence(&self) -> bool {
        self.guard.is_some()
    }

    /// True while the scope's own control lock is held as well.
    pub(crate) fn holds_control_guard(&self) -> bool {
        self.guard
            .as_ref()
            .is_some_and(LegacyScopeGuards::control_is_locked)
    }
}

/// True when a legacy job observed through `observed` may not commit or dispatch
/// under `current` (D26).
///
/// Fail-closed three times over: both sides must carry an observation, the current
/// one must be the same observation of the same workspace scope, and it must leave
/// the legacy chain authoritative. Because the witness keeps the control generation,
/// an OFF -> ON -> OFF sequence is stale even though both ends resolve to
/// [`ScopeRoute::NotRouted`]; because it keeps the proved-absence fact, a fresh
/// no-record scope that switches on and back off is stale as well. A routed or
/// unavailable observation never permits a commit, even when both sides agree.
pub(crate) fn legacy_observation_is_stale(
    observed: Option<&LegacyScopeObservation>,
    current: Option<&LegacyScopeObservation>,
) -> bool {
    match (observed, current) {
        (Some(observed), Some(current)) => {
            observed != current || !current.permits_legacy_memory()
        }
        // A job that cannot name its scope, or a re-observation that did not happen,
        // is not evidence that the scope is still off.
        _ => true,
    }
}

/// True when work started under `observed` may not commit under `current` (D26).
///
/// Fail-closed twice over: a route that changed in any way since the work was
/// observed is stale, and so is any route that does not leave the legacy chain
/// authoritative. Only an unchanged [`ScopeRoute::NotRouted`] may commit legacy work,
/// so a workspace that switched while a legacy job was in flight cannot be written,
/// injected or resurrected by that job — and a legacy job may not commit even when
/// both observations agree, if the agreed route is `Routed` or `Unavailable`.
/// This compares the facts the route carries; it never re-reads a record and never
/// invents a generation.
///
/// It is a route-level predicate and deliberately not the complete legacy fence: a
/// route carries no generation, so `legacy_commit_is_stale(NotRouted, NotRouted)`
/// cannot tell an unchanged OFF record from an OFF record that was switched ON and
/// back OFF in between. The legacy commit and dispatch paths therefore use
/// [`legacy_observation_is_stale`] with [`LegacyScopeObservation`]; this predicate
/// stays as the compatible pure statement about routes.
pub(crate) fn legacy_commit_is_stale(observed: &ScopeRoute, current: &ScopeRoute) -> bool {
    *current != *observed || !current.permits_legacy_memory()
}

/// One narrow cognition record a scoped read would carry into the prompt.
///
/// It keeps the three fields a prompt needs — the record kind, the rendered text and
/// the revision the reader saw — plus one fact about the section it belongs to, and
/// nothing else. A record identifier stays out on purpose, because the prompt text
/// is not a place to expose storage identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ScopedMemoryEntry {
    /// Which cognition axis this record belongs to.
    pub(crate) kind: CognitionKind,
    /// The record text as the owner stored it.
    pub(crate) text: String,
    /// Revision the reader observed.
    pub(crate) revision: CognitionRevision,
    /// How many further injection-eligible records the section bound left out after
    /// this entry.
    ///
    /// Only the last entry of a bounded section carries a non-zero value, and
    /// [`super::entries_contract::project_for_injection`] is the only producer, so a
    /// zero on every entry means the list is the complete eligible set. The count is
    /// not printed per entry: [`render_scoped_memory_reminder`] sums it once to say
    /// how many records the section shows out of how many exist.
    pub(crate) omitted_after: usize,
}

/// Why a permitted scoped read produced no entries.
///
/// A diagnostic is an outcome, not an error: the caller injects nothing and says
/// which fact it was missing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum ScopedReadDiagnostic {
    /// The workspace has no cognition partition record yet.
    PartitionAbsent,
    /// The partition exists but is at the v1 shape, which holds no content.
    PartitionV1NoContent,
    /// The partition exists and holds content, but no entry of it may be injected
    /// right now.
    NoEligibleEntries,
    /// This host could not turn the workspace id into a scope: no persisted
    /// anchor, an unusable host key, or a blank workspace id.
    ScopeUnavailable,
    /// The partition exists but could not be read this time.
    PartitionUnavailable,
}

impl ScopedReadDiagnostic {
    /// Stable machine-readable code for logs and diagnostics.
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::PartitionAbsent => "partition_absent",
            Self::PartitionV1NoContent => "partition_v1_no_content",
            Self::NoEligibleEntries => "no_eligible_entries",
            Self::ScopeUnavailable => "scope_unavailable",
            Self::PartitionUnavailable => "partition_unavailable",
        }
    }
}

/// Why a cognition record is not readable from a partition.
///
/// Stable codes only: a refusal never echoes a stored value, a scope, a path or a
/// record id, so it is safe to log and safe to hand to a caller that must answer
/// "unsupported" without leaking what it could not read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum WorkspaceIntelligenceScopeRefusal {
    /// The record belongs to another partition and no cross-partition read path
    /// exists in this phase.
    CrossPartitionRead,
    /// The record declares an explicit shared scope, but no owner authorization
    /// entry exists yet, so the share is not honored.
    ExplicitSharedNotAuthorized,
}

impl WorkspaceIntelligenceScopeRefusal {
    /// Stable machine-readable code for logs and diagnostics.
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::CrossPartitionRead => "cross_partition_read",
            Self::ExplicitSharedNotAuthorized => "explicit_shared_not_authorized",
        }
    }
}

/// Explains visibility the way [`super::cognition::visible_in`] decides it, but
/// returns the reason instead of a bare boolean.
///
/// A read inside the record's own partition is the only allowed case, and it is
/// allowed for both visibilities: a record the owner shared explicitly is still a
/// record of this partition. Everything from another partition is a refusal, and
/// the reason distinguishes "this phase has no cross-partition read path" from
/// "the declared share carries no owner authorization". Because this phase adds no
/// cross-partition read path, a refusal is the only outcome a cross-partition
/// reader can get.
pub(crate) fn explain_visibility(
    visibility: &CognitionVisibility,
    reader_partition: &str,
    record_partition: &str,
) -> Result<(), WorkspaceIntelligenceScopeRefusal> {
    if reader_partition == record_partition {
        return Ok(());
    }
    match visibility {
        CognitionVisibility::Partition => {
            Err(WorkspaceIntelligenceScopeRefusal::CrossPartitionRead)
        }
        CognitionVisibility::ExplicitShared { .. } => {
            Err(WorkspaceIntelligenceScopeRefusal::ExplicitSharedNotAuthorized)
        }
    }
}

/// Renders the memory section for a non-empty entry list.
///
/// `None` for an empty list is the whole contract today: a scoped read with no
/// entries injects no section. The text names the workspace so a reader can tell
/// which scope the records belong to.
///
/// The completeness sentence follows what the section actually carries. When no
/// entry reports an omitted tail, the list is the complete eligible set and the
/// section says so. When the projection bound left records out
/// ([`super::entries_contract::MAX_INJECTED_ENTRIES`] or
/// [`super::entries_contract::MAX_INJECTED_TOTAL_CHARS`]), the section states how
/// many of how many records it shows instead, so a model is never told a bounded
/// list is complete.
///
/// The revision travels in the entry but is deliberately not printed: the version
/// is storage metadata, and putting it in a prompt would invite a model to reason
/// about it.
pub(crate) fn render_scoped_memory_reminder(
    entries: &[ScopedMemoryEntry],
    workspace_id: &str,
) -> Option<String> {
    if entries.is_empty() {
        return None;
    }

    let omitted: usize = entries.iter().map(|entry| entry.omitted_after).sum();
    let mut rendered = String::from("## Memory\n\n");
    rendered.push_str(&format!("Scoped workspace records for `{workspace_id}`. "));
    if omitted == 0 {
        rendered.push_str(concat!(
            "These records are the complete scoped set for this workspace; ",
            "do not assume records from other workspaces.\n\n"
        ));
    } else {
        // The bound dropped rows before this call, so the section states what it
        // shows instead of claiming to be the whole scoped set.
        let shown = entries.len();
        let total = shown + omitted;
        rendered.push_str(&format!(
            concat!(
                "Showing {} of {} records for this workspace: ",
                "the section bound left {} further record(s) out, so this list is ",
                "not the complete scoped set. Do not assume records from other workspaces.\n\n"
            ),
            shown, total, omitted,
        ));
    }
    for entry in entries {
        rendered.push_str(&format!(
            "- [{}] {}\n",
            kind_code(entry.kind),
            entry.text.trim()
        ));
    }

    Some(rendered.trim_end().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(kind: CognitionKind, text: &str, revision: u64) -> ScopedMemoryEntry {
        ScopedMemoryEntry {
            kind,
            text: text.to_string(),
            revision: CognitionRevision::new(revision),
            omitted_after: 0,
        }
    }

    #[test]
    fn only_a_switch_on_tier_permits_the_read() {
        let off = ScopedMemoryReadContext {
            workspace_id: "workspace-a".to_string(),
            tier: WorkspaceIntelligenceTier::Off,
        };
        let baseline = ScopedMemoryReadContext {
            workspace_id: "workspace-a".to_string(),
            tier: WorkspaceIntelligenceTier::Baseline,
        };
        let intelligent = ScopedMemoryReadContext {
            workspace_id: "workspace-a".to_string(),
            tier: WorkspaceIntelligenceTier::Intelligent,
        };

        assert!(!off.permits_scoped_read());
        assert!(baseline.permits_scoped_read());
        assert!(intelligent.permits_scoped_read());
    }

    #[test]
    fn an_empty_entry_list_renders_nothing() {
        assert_eq!(render_scoped_memory_reminder(&[], "workspace-a"), None);
    }

    #[test]
    fn a_non_empty_entry_list_names_the_workspace_and_every_entry() {
        let entries = vec![
            entry(CognitionKind::Goal, "ship the scoped read", 3),
            entry(CognitionKind::Knowledge, "the partition is v1", 1),
        ];

        let reminder =
            render_scoped_memory_reminder(&entries, "workspace-a").expect("a section renders");

        assert!(reminder.starts_with("## Memory"));
        assert!(reminder.contains("workspace-a"));
        assert!(reminder.contains("[goal] ship the scoped read"));
        assert!(reminder.contains("[knowledge] the partition is v1"));
        assert!(
            reminder.contains("These records are the complete scoped set for this workspace"),
            "an unbounded section states the complete set: {reminder}"
        );
        assert!(!reminder.contains("revision"));
        assert!(!reminder.ends_with('\n'));
    }

    /// A bounded section never claims to be the complete scoped set: the projection
    /// drops the over-limit tail before rendering, so only the count can say what the
    /// rendered list leaves out.
    #[test]
    fn a_bounded_section_states_how_many_of_how_many_records_it_shows() {
        use super::super::entries_contract::{
            project_for_injection, InjectionSkip, StoredEntryProjection, MAX_INJECTED_ENTRIES,
        };

        // One eligible record more than the section may carry, so the entry bound is
        // the only reason a record stays out.
        let stored = (0..=MAX_INJECTED_ENTRIES)
            .map(|index| StoredEntryProjection {
                kind: "goal".to_string(),
                state: "active".to_string(),
                visibility: "partition".to_string(),
                authority: "human".to_string(),
                statement: format!("record {index}"),
                revision: 1,
                valid_until_unix_ms: None,
            })
            .collect::<Vec<_>>();
        assert_eq!(
            stored.len(),
            33,
            "the fixture assumes the current entry bound: {MAX_INJECTED_ENTRIES}"
        );

        let (entries, skipped) = project_for_injection(&stored, 1_000);
        assert_eq!(entries.len(), MAX_INJECTED_ENTRIES);
        assert_eq!(skipped, vec![InjectionSkip::EntryLimitExceeded]);

        let reminder =
            render_scoped_memory_reminder(&entries, "workspace-a").expect("a section renders");

        assert!(
            !reminder.contains("complete scoped set for this workspace"),
            "a bounded section must not claim to be complete: {reminder}"
        );
        assert!(
            reminder.contains(&format!(
                "Showing {MAX_INJECTED_ENTRIES} of {} records for this workspace",
                MAX_INJECTED_ENTRIES + 1
            )),
            "the section must state how many of how many records it shows: {reminder}"
        );
        assert_eq!(
            reminder.matches("- [goal]").count(),
            MAX_INJECTED_ENTRIES,
            "every entry of the bounded list is still rendered"
        );
    }

    #[test]
    fn every_cognition_kind_has_a_stable_code() {
        for (kind, code) in [
            (CognitionKind::Goal, "goal"),
            (CognitionKind::Knowledge, "knowledge"),
            (CognitionKind::Relation, "relation"),
            (CognitionKind::Commitment, "commitment"),
            (CognitionKind::Action, "action"),
            (CognitionKind::Gap, "gap"),
        ] {
            assert_eq!(kind_code(kind), code);
        }
    }

    #[test]
    fn diagnostic_codes_are_stable() {
        assert_eq!(
            ScopedReadDiagnostic::PartitionAbsent.as_str(),
            "partition_absent"
        );
        assert_eq!(
            ScopedReadDiagnostic::PartitionV1NoContent.as_str(),
            "partition_v1_no_content"
        );
        assert_eq!(
            ScopedReadDiagnostic::NoEligibleEntries.as_str(),
            "no_eligible_entries"
        );
        assert_eq!(
            ScopedReadDiagnostic::ScopeUnavailable.as_str(),
            "scope_unavailable"
        );
        assert_eq!(
            ScopedReadDiagnostic::PartitionUnavailable.as_str(),
            "partition_unavailable"
        );
    }

    #[test]
    fn a_same_partition_read_is_allowed_for_every_visibility() {
        let shared = CognitionVisibility::ExplicitShared {
            scope: "team".to_string(),
            authorization_source: "owner".to_string(),
        };

        assert_eq!(
            explain_visibility(&CognitionVisibility::Partition, "p1", "p1"),
            Ok(())
        );
        assert_eq!(explain_visibility(&shared, "p1", "p1"), Ok(()));
    }

    #[test]
    fn a_cross_partition_read_is_refused_with_a_typed_reason() {
        let shared = CognitionVisibility::ExplicitShared {
            scope: "team".to_string(),
            authorization_source: "owner".to_string(),
        };

        assert_eq!(
            explain_visibility(&CognitionVisibility::Partition, "p2", "p1"),
            Err(WorkspaceIntelligenceScopeRefusal::CrossPartitionRead)
        );
        // A declared share is still not honored without owner authorization.
        assert_eq!(
            explain_visibility(&shared, "p2", "p1"),
            Err(WorkspaceIntelligenceScopeRefusal::ExplicitSharedNotAuthorized)
        );
    }

    #[test]
    fn scope_refusal_codes_are_stable() {
        assert_eq!(
            WorkspaceIntelligenceScopeRefusal::CrossPartitionRead.as_str(),
            "cross_partition_read"
        );
        assert_eq!(
            WorkspaceIntelligenceScopeRefusal::ExplicitSharedNotAuthorized.as_str(),
            "explicit_shared_not_authorized"
        );
    }

    #[test]
    fn explain_visibility_agrees_with_the_boolean_visibility_rule() {
        let shared = CognitionVisibility::ExplicitShared {
            scope: "team".to_string(),
            authorization_source: "owner".to_string(),
        };
        for visibility in [CognitionVisibility::Partition, shared] {
            for (reader, record) in [("p1", "p1"), ("p1", "p2"), ("p2", "p1")] {
                let allowed = explain_visibility(&visibility, reader, record).is_ok();
                let visible = super::super::cognition::visible_in(&visibility, reader, record);
                assert_eq!(
                    allowed, visible,
                    "explanation must agree with visible_in for reader={reader} record={record}"
                );
            }
        }
    }

    /// D26: a routed scope reads its own scoped content and never lets the legacy
    /// chain run next to it.
    #[test]
    fn workspace_intelligence_scope_route_routed_permits_the_read_only() {
        let route = ScopeRoute::Routed {
            tier: WorkspaceIntelligenceTier::Baseline,
            generation: 1,
        };

        assert!(route.permits_scoped_read());
        assert!(route.blocks_legacy_chain());
        assert!(
            !route.permits_legacy_memory(),
            "a routed scope owns both circuits: the legacy chain stays closed"
        );
    }

    /// A scope that never switched, or that was explicitly switched off, keeps the
    /// legacy chain and reads no scoped content.
    #[test]
    fn workspace_intelligence_scope_route_not_routed_permits_the_legacy_chain_only() {
        let route = ScopeRoute::NotRouted;

        assert!(route.permits_legacy_memory());
        assert!(!route.blocks_legacy_chain());
        assert!(!route.permits_scoped_read());
    }

    /// AC-20: an unreadable record closes both circuits instead of being disguised as
    /// off, so neither the new path nor the legacy chain runs.
    #[test]
    fn workspace_intelligence_scope_route_unavailable_blocks_both_circuits() {
        let route = ScopeRoute::Unavailable {
            reason: "corrupt_record",
        };

        assert!(!route.permits_scoped_read());
        assert!(route.blocks_legacy_chain());
        assert!(
            !route.permits_legacy_memory(),
            "an unavailable route is never a silent off"
        );
    }

    /// OFF must stay byte-identical: a not-routed scope gains no cache identity.
    #[test]
    fn workspace_intelligence_scope_route_cache_fence_is_absent_when_not_routed() {
        assert_eq!(ScopeRoute::NotRouted.cache_fence("workspace-a"), None);
    }

    /// A routed fence names the workspace and the generation, an unavailable fence
    /// names the reason, and neither carries a path or a composite separator.
    #[test]
    fn workspace_intelligence_scope_route_cache_fence_separates_generations_and_states() {
        let generation_7 = ScopeRoute::Routed {
            tier: WorkspaceIntelligenceTier::Intelligent,
            generation: 7,
        };
        let generation_8 = ScopeRoute::Routed {
            tier: WorkspaceIntelligenceTier::Intelligent,
            generation: 8,
        };
        let unavailable = ScopeRoute::Unavailable {
            reason: "corrupt_record",
        };

        let fence_7 = generation_7
            .cache_fence("workspace-a")
            .expect("a routed scope is fenced");
        let fence_8 = generation_8
            .cache_fence("workspace-a")
            .expect("a routed scope is fenced");
        let fence_unavailable = unavailable
            .cache_fence("workspace-a")
            .expect("an unavailable scope is fenced");

        assert_ne!(
            fence_7, fence_8,
            "a newer control generation must fence older cached content"
        );
        assert_ne!(
            fence_7, fence_unavailable,
            "a route state change must fence cached content as well"
        );
        assert!(
            fence_7.contains("workspace-a"),
            "the fence names the workspace: {fence_7}"
        );
        assert!(
            fence_7.contains('7'),
            "the fence names the generation: {fence_7}"
        );
        for fence in [&fence_7, &fence_8, &fence_unavailable] {
            assert!(
                !fence.contains('|'),
                "the fence is not a composite key: {fence}"
            );
        }
    }

    /// Only an unchanged not-routed route may commit legacy work.
    #[test]
    fn workspace_intelligence_legacy_commit_fence_only_accepts_an_unchanged_not_routed_route() {
        let not_routed = ScopeRoute::NotRouted;
        let routed_1 = ScopeRoute::Routed {
            tier: WorkspaceIntelligenceTier::Baseline,
            generation: 1,
        };
        let routed_2 = ScopeRoute::Routed {
            tier: WorkspaceIntelligenceTier::Baseline,
            generation: 2,
        };
        let unavailable = ScopeRoute::Unavailable {
            reason: "corrupt_record",
        };

        assert!(!legacy_commit_is_stale(&not_routed, &not_routed));
        assert!(legacy_commit_is_stale(&not_routed, &routed_1));
        assert!(
            legacy_commit_is_stale(&routed_1, &routed_2),
            "a generation change is stale"
        );
        assert!(
            legacy_commit_is_stale(&routed_1, &routed_1),
            "an unchanged routed route still refuses legacy work"
        );
        assert!(legacy_commit_is_stale(&unavailable, &not_routed));
        assert!(
            legacy_commit_is_stale(&not_routed, &unavailable),
            "a record that became unreadable is stale for the legacy chain"
        );
    }

    /// The route projection and the observation witness are two views of one evidence
    /// fact: no record and an explicit OFF record both route to the legacy chain, while
    /// only the witness keeps the generation that separates them.
    #[test]
    fn workspace_intelligence_control_evidence_projects_the_route_and_keeps_the_generation() {
        let off = LegacyControlEvidence::Recorded {
            generation: 3,
            tier: WorkspaceIntelligenceTier::Off,
        };
        let routed = LegacyControlEvidence::Recorded {
            generation: 4,
            tier: WorkspaceIntelligenceTier::Intelligent,
        };

        assert_eq!(ScopeRoute::from_evidence(LegacyControlEvidence::NoRecord), ScopeRoute::NotRouted);
        assert_eq!(ScopeRoute::from_evidence(off), ScopeRoute::NotRouted);
        assert_eq!(
            ScopeRoute::from_evidence(routed),
            ScopeRoute::Routed {
                tier: WorkspaceIntelligenceTier::Intelligent,
                generation: 4,
            }
        );
        assert_eq!(
            ScopeRoute::from_evidence(LegacyControlEvidence::Unavailable {
                reason: "corrupt_record"
            }),
            ScopeRoute::Unavailable {
                reason: "corrupt_record"
            }
        );

        assert_eq!(LegacyControlEvidence::NoRecord.generation(), None);
        assert_eq!(off.generation(), Some(3));
        assert_eq!(off.diagnostic_code(), "recorded_off");
        assert_eq!(routed.diagnostic_code(), "recorded_routed");
        assert_eq!(
            LegacyControlEvidence::Unavailable {
                reason: "anchor_missing_with_records"
            }
            .diagnostic_code(),
            "anchor_missing_with_records"
        );
    }

    /// D26 ABA: the witness must reject an unchanged-looking route whose control
    /// generation moved while the legacy job was in flight.
    #[test]
    fn workspace_intelligence_legacy_observation_fence_rejects_an_off_on_off_sequence() {
        let off_generation_1 = LegacyScopeObservation::new(
            "workspace-a",
            LegacyControlEvidence::Recorded {
                generation: 1,
                tier: WorkspaceIntelligenceTier::Off,
            },
        );
        let routed_generation_2 = LegacyScopeObservation::new(
            "workspace-a",
            LegacyControlEvidence::Recorded {
                generation: 2,
                tier: WorkspaceIntelligenceTier::Baseline,
            },
        );
        let off_generation_3 = LegacyScopeObservation::new(
            "workspace-a",
            LegacyControlEvidence::Recorded {
                generation: 3,
                tier: WorkspaceIntelligenceTier::Off,
            },
        );

        // Both ends resolve to the same `NotRouted` route, which is exactly why the
        // route-level predicate cannot answer this case and the witness must.
        assert_eq!(
            ScopeRoute::from_evidence(off_generation_1.evidence()),
            ScopeRoute::from_evidence(off_generation_3.evidence())
        );
        assert!(
            legacy_observation_is_stale(Some(&off_generation_1), Some(&off_generation_3)),
            "OFF at generation 1 and OFF at generation 3 are different observations"
        );
        assert!(
            legacy_observation_is_stale(Some(&off_generation_1), Some(&routed_generation_2)),
            "an ON observation is stale for a legacy commit"
        );
        assert!(
            legacy_observation_is_stale(Some(&routed_generation_2), Some(&routed_generation_2)),
            "a routed observation refuses legacy work even when it did not move"
        );
        assert!(
            !legacy_observation_is_stale(Some(&off_generation_1), Some(&off_generation_1)),
            "an unchanged OFF observation still commits, which is the compatibility case"
        );
    }

    /// A fresh scope that switched on and back off is stale too: the witness keeps
    /// the proved-absence fact, so the new OFF record cannot pass for the old absence.
    #[test]
    fn workspace_intelligence_legacy_observation_fence_rejects_a_fresh_scope_that_switched_twice() {
        let fresh = LegacyScopeObservation::no_record("workspace-a");
        let off_after_switching = LegacyScopeObservation::new(
            "workspace-a",
            LegacyControlEvidence::Recorded {
                generation: 2,
                tier: WorkspaceIntelligenceTier::Off,
            },
        );

        assert!(fresh.permits_legacy_memory());
        assert_eq!(fresh.diagnostic_code(), "no_record");
        assert!(
            legacy_observation_is_stale(Some(&fresh), Some(&off_after_switching)),
            "a fresh scope that switched on and back off is no longer the fresh scope"
        );
        assert!(!legacy_observation_is_stale(Some(&fresh), Some(&fresh)));
    }

    /// The fence is fail-closed for undecidable evidence, mismatched scopes and
    /// missing observations, and never accepts a routed or unavailable observation.
    #[test]
    fn workspace_intelligence_legacy_observation_fence_is_fail_closed() {
        let off = LegacyScopeObservation::new(
            "workspace-a",
            LegacyControlEvidence::Recorded {
                generation: 7,
                tier: WorkspaceIntelligenceTier::Off,
            },
        );
        let other_workspace = LegacyScopeObservation::new(
            "workspace-b",
            LegacyControlEvidence::Recorded {
                generation: 7,
                tier: WorkspaceIntelligenceTier::Off,
            },
        );
        let routed = LegacyScopeObservation::new(
            "workspace-a",
            LegacyControlEvidence::Recorded {
                generation: 7,
                tier: WorkspaceIntelligenceTier::Intelligent,
            },
        );
        let unavailable = LegacyScopeObservation::new(
            "workspace-a",
            LegacyControlEvidence::Unavailable {
                reason: "corrupt_record",
            },
        );

        assert!(
            legacy_observation_is_stale(Some(&off), Some(&other_workspace)),
            "a witness is bound to the scope it was observed for"
        );
        assert!(legacy_observation_is_stale(None, Some(&off)));
        assert!(legacy_observation_is_stale(Some(&off), None));
        assert!(legacy_observation_is_stale(None, None));
        for observation in [&routed, &unavailable] {
            assert!(
                legacy_observation_is_stale(Some(observation), Some(observation)),
                "only evidence that leaves the legacy chain authoritative may commit: {observation:?}"
            );
        }
    }

    /// Only a routed scope yields a read context, and it carries the routed tier.
    #[test]
    fn workspace_intelligence_scope_route_read_context_exists_only_when_routed() {
        let routed = ScopeRoute::Routed {
            tier: WorkspaceIntelligenceTier::Intelligent,
            generation: 4,
        };

        let context = routed
            .read_context("workspace-a")
            .expect("a routed scope reads its own content");
        assert_eq!(context.workspace_id, "workspace-a");
        assert_eq!(context.tier, WorkspaceIntelligenceTier::Intelligent);
        assert!(context.permits_scoped_read());

        assert_eq!(ScopeRoute::NotRouted.read_context("workspace-a"), None);
        assert_eq!(
            ScopeRoute::Unavailable {
                reason: "corrupt_record",
            }
            .read_context("workspace-a"),
            None
        );
    }

    /// Route codes are stable and an unavailable route answers its own fault code.
    #[test]
    fn workspace_intelligence_scope_route_diagnostic_codes_are_stable() {
        assert_eq!(
            ScopeRoute::Routed {
                tier: WorkspaceIntelligenceTier::Baseline,
                generation: 1,
            }
            .diagnostic_code(),
            "routed"
        );
        assert_eq!(ScopeRoute::NotRouted.diagnostic_code(), "not_routed");
        for reason in [
            "anchor_unreadable",
            "host_key_unavailable",
            "scope_unavailable",
            "control_unavailable",
            "corrupt_record",
            "schema_version_unsupported",
        ] {
            assert_eq!(
                ScopeRoute::Unavailable { reason }.diagnostic_code(),
                reason,
                "an unavailable route answers its own reason code verbatim"
            );
        }
    }
}
