//! Workspace intelligence host bootstrap: anchor, scope enumeration, gates,
//! owner tenure, standby and drain.
//!
//! This module is the narrow app-facing surface of the internal host slice. It
//! answers three questions and nothing else: start (bootstrap), `status()`, and
//! `shutdown()`. Two crate-internal preparation entry points additionally serve the
//! future sole confirmed enable owner: the anchor step turns an admission
//! observation into the host's own storage anchor, and the complete preparation
//! composes it with a reserved scope lease and a queued permit. Neither has an app
//! caller, neither ever enables anything, and neither starts by itself. The returned
//! handle never exposes a claim, an origin ticket, a token, a lease path, a control
//! root, or the raw anchor value.
//!
//! ## Visibility
//!
//! `bootstrap`, `status`, `shutdown` and the plain-data result types are `pub`, and
//! an opaque handle is the only way to reach this slice. Tenure, tickets, tokens,
//! lease paths, control and cognition roots, the raw anchor and the full host id
//! are deliberately not part of that surface. The preparation entry points and the
//! queued permit they hand back are `pub(crate)`: they have no app-facing caller, no
//! command and no registry row in this tree, and no caller can hand them a
//! namespace, a host id or an anchor value.
//!
//! ## Authority
//!
//! Fresh authority comes from disk, never from memory:
//!
//! - the anchor is read through the storage-namespace anchor owner
//!   (`HostAnchorStore::read_strict`), which never creates, repairs or deletes it.
//!   The document is `user_data/workspace-intelligence/host-anchor.json`, and its
//!   directory comes from `PathManager::workspace_intelligence_dir` — the shared
//!   parent of the control, cognition and lease roots — rather than from a
//!   subdirectory this host infers. No build has ever written it anywhere else, so
//!   there is no earlier location to migrate from;
//! - the workspace catalog is read through the read-only persisted registry
//!   reader in `service::workspace_intelligence::catalog_readonly`, not from the
//!   in-memory catalog snapshot. That source is supplied by the composition as a
//!   [`WorkspaceCatalogSource`] (a path plus an optional revision hint), never as
//!   the workspace service itself, so this host is not a workspace runtime
//!   consumer;
//! - the control record is read once per scope, and the WHOLE observed raw
//!   `policy` value is handed to `GovernedClaim::claim_expecting` so a
//!   same-generation change that lands after the read is rejected inside the
//!   owner's own lock;
//! - the optional catalog revision hint the composition supplies (the workspace
//!   owner's own `subscribe_catalog_changes` receiver) is a wake-up hint only.
//!   Another host process can rewrite the registry with no local event, so the
//!   hint short-circuits a sleep and never decides anything.
//!
//! ## Footprint
//!
//! An unsupported delivery profile, a missing anchor with no control records, and
//! a catalog with nothing enabled all produce zero writes: no task, no lease, no
//! cognition partition, no control write and no anchor mint. A missing anchor next
//! to a non-empty control directory is a bounded existence probe only: the foreign
//! files are never opened, parsed or guessed from, and every byte is preserved.
//! The one explicit exception is the crate-internal preparation described below:
//! for one admitted eligible OFF scope the anchor step may publish the guarded
//! anchor document and its own anchor guard lock, and a complete preparation
//! additionally leaves the payload-free control guard lock behind and holds the
//! scope lease it reserved. Neither ever writes a control record, opens a cognition
//! partition or mints a tenure marker.
//!
//! ## Naming
//!
//! "Host" here is a persistent storage/user-data namespace anchor. It is never the
//! machine running the process, never hardware, never an account, and nothing may
//! derive device identity from it. `DeviceIdentity` and every device/account
//! identity API are deliberately never called on any path of this module.
//!
//! ## Change detection
//!
//! Only observed changes are detected. This module does not claim system-wide
//! atomic linearization, adds no second store, no transaction and no CAS in the
//! catalog owner, and re-reads the persisted registry before a claim, after the
//! owner commit and before publish, and on a coarse periodic fallback. When the
//! observed binding stops matching, new claims, commits and publishes are refused,
//! the persisted enabled record is left untouched, and the scope reports
//! `BindingChanged`.
//!
//! ## Recovery requires a new authority
//!
//! A scope refused for a binding reason stays refused until an explicit new
//! control authority arrives. The first time an enabled scope is classified
//! `Unverified`, `BindingSchemaUnsupported`, `BindingMalformed` or
//! `BindingChanged`, this host latches `scope -> control_generation` (plus the
//! reason, so a reverted record still has something truthful to report) and
//! reports the row as [`WorkspaceIntelligenceHostBlock::AwaitingNewAuthority`].
//! Every later pass consults the latch before any claim or tenure path: while the
//! generation has not strictly advanced, the scope claims nothing, takes no lease,
//! commits nothing and publishes nothing, even if the live catalog reverts to the
//! stored shape or a binding is patched into the same generation. A scope whose
//! catalog record becomes ineligible keeps its latch too, and keeps reporting the
//! reason it was latched for: an eligibility change is a catalog write that does
//! not advance the control generation, so it is not a new authority either.
//!
//! A latch is dropped in exactly three cases: the record is OFF or absent, the
//! scope stops appearing in the catalog at all, or the generation strictly
//! advanced AND the stored binding at that new generation matches the live facts.
//! Nothing else clears it.
//!
//! The latch is this host's own admission observation and is volatile by
//! construction: it lives in memory beside the published tenure, is never written
//! to any file, and cannot remember an observation across a process restart. A
//! restarted host starts from the persisted facts alone, exactly as the first
//! build to see them would.
//!
//! ## Anchor preparation
//!
//! A host that starts without an anchor still never mints: bootstrap only reads.
//! The crate-internal preparation path is the single exception, and it is reached
//! only with the admission observation of the future sole confirmed enable owner.
//! It revalidates the candidate against fresh persisted facts (the candidate is
//! never trusted for a write), mints only through
//! `HostAnchorStore::ensure_for_initial_enable` over this host's own `PathManager`
//! roots, verifies the anchor strictly one last time, and attaches it to this host
//! exactly once under the book lock that also carries the drain transition. An
//! already attached anchor is reused, never replaced; a corrupt, replaced or
//! missing-with-records anchor is refused, never repaired or re-minted. Preparation
//! adopts the storage namespace in memory: it writes no control record, takes no
//! lease, opens no cognition partition, starts no standby worker, schedules no
//! background wake-up and enables nothing. It runs as one host-owned task, so a
//! dropped caller cannot leave a drain with unaccounted work.
//!
//! An anchor that appears between the fresh read and the guarded step is adopted
//! only after a second, new admission observation binds exactly that anchor
//! identity and exactly the admitted workspace facts, with the scope derived from
//! that host id and that workspace id; that path is never looser than the adoption
//! of an anchor observed before the step.
//!
//! ## Initial-enable preparation
//!
//! One crate-internal entry point composes the anchor step above into a complete
//! preparation of a single workspace for the future sole confirmed first enable, and
//! it is the only caller of the anchor step. It takes a workspace id of this host's
//! own persisted catalog — never a path, a scope key, a host id or an anchor value —
//! and runs, in this fixed order: (1) one admission observation of the target, (2) the
//! anchor step (mint or adopt, exactly as above), (3) a fresh complete observation
//! that must still bind exactly the admitted target, (4) the scope lease, pre-held
//! through the owner's own reservation primitive, whose guarded read re-checks the
//! belief step 3 produced, (5) a second fresh complete observation that must still
//! describe exactly the same record, compared whole, and (6) publication of a queued
//! permit under the same book lock that carries the drain transition.
//!
//! Step 5 is deliberately a whole-record comparison and not the generation-plus-policy
//! belief the reservation itself re-checks: the schema version, the model reference,
//! the switch, the policy and every unknown key of the document are part of the
//! equivalence, so a same-generation edit anywhere in the record refuses exactly like
//! a generation or policy change, and an absent record is never equal to a present
//! one. The anchor step in step 2 may await for a long time, so step 3 re-reads the
//! catalog and the path facts as well: a record that moved, a root that changed or an
//! anchor this host did not observe refuses without writing a control record. The
//! refusal may leave the anchor root, an inert lock inside it or a complete and valid
//! anchor of step 2 behind, exactly as `InitialEnableRefusal` documents. A true
//! absence is a supported outcome; a record that already reads enabled is refused
//! instead, and a legacy enabled record without a binding is never taken over.
//!
//! The permit a successful preparation returns is a queued tenure, not a grant and
//! not an `OriginTicket`: it is non-`Clone`, non-serializable, not `Debug` and the
//! only thing it can do is release the lease synchronously when it is dropped. It
//! carries no switch, no claim, no ticket, no partition and no wake-up; holding it
//! changes no status and starts nothing. A preparation proves only that one scope is
//! prepared: a later consume must re-admit the workspace, re-check its authority under
//! the lease and compare its own complete observation against the one the queued slot
//! kept before any write. The permit holds a weak reference to the queued
//! slot, so it can never extend the host or the lease lifetime, and `shutdown`
//! invalidates it: the drain transition, the closing of new preparations and the
//! take of every queued reservation happen in the same critical section, so no
//! preparation can publish after a drain started and a held permit neither delays
//! `Drained` nor stays usable afterwards. Taking a queued reservation is not releasing
//! it: every physical release is registered in the same in-flight account as the work
//! itself, entered before the reservation leaves its slot and left only after the
//! lease is gone, so no drain can report `Drained` while an OS lease of this host is
//! still being freed. Releasing a lease is blocking IO, so it always happens outside
//! every lock. The catalog-unreadable settle, the teardown-during-publish clear and
//! the final drained clear all take the maps under the lock and drop them after it.
//!
//! One complete preparation is one host-owned task registered in the in-flight
//! account under the same book lock as the drain transition, so a dropped caller
//! cannot leave a drain with unaccounted work: the task keeps running, releases its
//! reservation instead of publishing, and only then stops counting. A preparation
//! refused because another owner already holds the scope lease is a typed busy
//! refusal, never a queued retry, and no path of this module starts a standby worker,
//! a timer or a background wake-up for it.
//!
//! ## Enable ordering
//!
//! The order around the future first enable is fixed and may not be inverted:
//! anchor first (mint or adopt, as above), then the per-scope owner lease and
//! claim, then the governed enable write, which must run under the same guard as
//! the claim that legitimizes it. A control record written for a namespace whose
//! anchor was never obtained cannot be attributed to a host, and an enabled scope
//! without tenure cannot be reconciled, so the enable write always follows the lease
//! that legitimizes it and never precedes it.
//!
//! ## Configuration
//!
//! Exactly one of the two handle bodies below is compiled, and the pair is
//! asymmetric on purpose. With `workspace-intelligence-host` the handle owns an
//! `Arc<HostCore>` behind private fields, `bootstrap` is its only constructor, and
//! it deliberately implements no `Debug`: it owns the anchor value and the
//! control, cognition and lease roots, and a derived `Debug` would make all of
//! them one `{:?}` away from a log line. Without the feature the handle is a unit
//! struct with `Debug` and `Clone`, `not_compiled` is its only constructor, and it
//! holds nothing at all, so printing it is safe by construction. `bootstrap`,
//! `bootstrap_with_options` and the drain machinery exist only in the compiled
//! configuration; `status` and `shutdown` exist in both and share their names,
//! signatures and return types, so a caller reads the same two methods either way.
//! The CONSTRUCTOR is the one member that does not share a signature: it is
//! `cfg`-selected, `bootstrap` in the compiled build and `not_compiled` in the
//! build without the feature, and the composition root picks the one its own
//! feature `cfg` selects.
//!
//! ## Shutdown
//!
//! `Active -> Draining -> Stopped`. Once draining, no new hand-off, claim attempt
//! or publish is accepted: a pass whose claim attempt comes after the drain began
//! takes no lease at all. A claim that was already in flight keeps its lease and
//! its committed incarnation, and is dropped at publish instead of being handed off.
//! [`DRAIN_BUDGET`] is a wait budget, NOT a hard upper bound on a blocking owner
//! commit: the cognition store's SQLite busy timeout is 10 s and the owner guard
//! can outlive it, so in-flight blocking owner work keeps its locks until its
//! transaction ends. On timeout the result is
//! `DrainTimedOut { outstanding }` and the state remains `Draining` (incomplete),
//! never `Stopped`. On timeout the honest statements are "stopped waiting" and
//! "no new hand-off"; the drain does not claim that outstanding owner work has
//! released its leases and never claims a rollback. A lease is released when
//! its owning guard is dropped.
//!
//! ## Layout
//!
//! This file keeps the public state types and the app-facing facade. The bodies live
//! next to it, one concern per file, and every one of them is private to `compiled`:
//!
//! - `host/compiled/tenure.rs`: the tenancy, the catalog source, the `Book` behind
//!   the host lock and the `HostCore` fields with its read-only admission steps.
//! - `host/compiled/pass.rs`: one evaluation pass, the standby worker, `status` and
//!   `shutdown`.
//! - `host/compiled/initial_enable.rs`: the first-enable admission, its queued
//!   reservation, the OFF mutation and the preparation/confirmation entry points.
//! - `host/compiled/support.rs`: the small helpers the other bodies share.
//! - `host/compiled/test_hooks.rs`: the test-only pause handle, fixture accessors, the
//!   model-resolution double the rules stage's admission chain reads (a unit-test binary has
//!   no configuration service) and the crate-root confirmation bridges.
//! - `host/pauses.rs`: the test-only pause registry those hooks read.
//! - `host/tests/`: the host test suite, one file per concern over a shared fixture.

use std::time::Duration;

/// Overall state of one workspace intelligence host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkspaceIntelligenceHostState {
    /// The host feature is not compiled into this build. Answerable without it.
    NotCompiled,
    /// Nothing is enabled on this host and nothing is running.
    Inactive,
    /// At least one scope is owned by this process and nothing blocks.
    Active,
    /// At least one scope is owned, but something else is blocked or only standby
    /// tenure was obtained.
    Degraded,
    /// No scope is owned by this process and a typed reason explains why. A pass
    /// that cannot enumerate the scopes releases the tenure it held, so this state
    /// never coexists with a held owner claim.
    Unavailable,
    /// Shutdown started: no new hand-off, claim attempt or publish is accepted. A
    /// claim already in flight keeps its lease and incarnation and is dropped at
    /// publish.
    Draining,
    /// Shutdown completed and the host stopped.
    Stopped,
}

impl WorkspaceIntelligenceHostState {
    /// Stable machine-readable code for status data and logs.
    pub fn code(self) -> &'static str {
        match self {
            Self::NotCompiled => "not_compiled",
            Self::Inactive => "inactive",
            Self::Active => "active",
            Self::Degraded => "degraded",
            Self::Unavailable => "unavailable",
            Self::Draining => "draining",
            Self::Stopped => "stopped",
        }
    }
}

/// Why a delivery profile cannot host workspace intelligence in this wave.
///
/// These are typed delivery decisions, not UI copy: a surface such as the CLI
/// renders its own Install/Skip wording from [`Self::code`], so no product string
/// is invented here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkspaceIntelligenceHostUnsupportedProfile {
    /// A background daemon delivery, even when its surface looks interactive.
    Daemon,
    /// A shared Agent Runtime owns the workspace; that deployment has not drained.
    SharedRuntime,
    /// A server stdio delivery has no local interactive host.
    ServerStdio,
    /// A detached dispatch target runs headless with no guaranteed submitter.
    DetachedDispatch,
    /// A management-only delivery.
    Management,
    /// An ACP host app.
    Acp,
    /// An SDK host app.
    SdkHostApp,
    /// A peer-device controller: product commands are proxied to the peer.
    PeerController,
}

impl WorkspaceIntelligenceHostUnsupportedProfile {
    /// Stable machine-readable code for status data and logs.
    pub fn code(self) -> &'static str {
        match self {
            Self::Daemon => "profile_daemon",
            Self::SharedRuntime => "profile_shared_runtime",
            Self::ServerStdio => "profile_server_stdio",
            Self::DetachedDispatch => "profile_detached_dispatch",
            Self::Management => "profile_management",
            Self::Acp => "profile_acp",
            Self::SdkHostApp => "profile_sdk_host_app",
            Self::PeerController => "profile_peer_controller",
        }
    }
}

/// Why a persisted workspace record can never hold a governed scope here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkspaceIntelligenceHostUnsupportedScope {
    /// A remote/SSH workspace. Every remote execution scope is unsupported.
    RemoteScope,
    /// An assistant workspace is not a governance target.
    AssistantWorkspace,
    /// A worktree record the startup path would upgrade in memory only.
    LegacyWorktreeReference,
    /// A worktree child whose parent does not resolve in the same snapshot.
    UnresolvedWorktreeParent,
    /// A local root this build cannot render exactly (not valid UTF-8).
    NonUtf8Root,
    /// A record that fails structural validation.
    MalformedRecord,
}

impl WorkspaceIntelligenceHostUnsupportedScope {
    /// Stable machine-readable code for status data and logs.
    pub fn code(self) -> &'static str {
        match self {
            Self::RemoteScope => "remote_scope",
            Self::AssistantWorkspace => "assistant_workspace",
            Self::LegacyWorktreeReference => "legacy_worktree_reference",
            Self::UnresolvedWorktreeParent => "unresolved_worktree_parent",
            Self::NonUtf8Root => "non_utf8_root",
            Self::MalformedRecord => "malformed_record",
        }
    }
}

/// Typed reason attached to a host state or to one scope.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkspaceIntelligenceHostReason {
    /// The host feature is not compiled into this build.
    NotCompiled,
    /// No anchor and no control records: nothing to do and nothing written.
    NoRecords,
    /// The catalog was read and holds no enabled scope.
    NoEnabledScope,
    /// The anchor is missing while the control directory holds records.
    AnchorMissingWithRecords,
    /// The anchor document exists but could not be read or validated.
    AnchorUnreadable,
    /// The persisted workspace registry could not be read, decoded or validated.
    CatalogUnreadable,
    /// A persisted control record could not be read or decoded.
    ControlUnreadable,
    /// An enabled record stores no execution binding. It stays enabled and is not
    /// claimed, rewritten or back-filled.
    Unverified,
    /// The observed execution binding no longer matches the stored one.
    BindingChanged,
    /// The stored execution binding declares an unknown schema version.
    BindingSchemaUnsupported,
    /// The stored execution binding is present but not usable.
    BindingMalformed,
    /// The control authority changed between this host's read and the claim.
    AuthorityChanged,
    /// The owner claim was refused for a reason without a narrower mapping.
    ClaimRefused,
    /// The owner claim could not be attempted at all.
    ClaimFailed,
    /// Only standby tenure was obtained: another process owns the scope.
    Standby,
    /// The delivery profile cannot host workspace intelligence.
    ProfileUnsupported(WorkspaceIntelligenceHostUnsupportedProfile),
}

impl WorkspaceIntelligenceHostReason {
    /// Stable machine-readable code for status data and logs.
    pub fn code(self) -> &'static str {
        match self {
            Self::NotCompiled => "not_compiled",
            Self::NoRecords => "no_records",
            Self::NoEnabledScope => "no_enabled_scope",
            Self::AnchorMissingWithRecords => "anchor_missing_with_records",
            Self::AnchorUnreadable => "anchor_unreadable",
            Self::CatalogUnreadable => "catalog_unreadable",
            Self::ControlUnreadable => "control_unreadable",
            Self::Unverified => "unverified",
            Self::BindingChanged => "binding_changed",
            Self::BindingSchemaUnsupported => "binding_schema_unsupported",
            Self::BindingMalformed => "binding_malformed",
            Self::AuthorityChanged => "authority_changed",
            Self::ClaimRefused => "claim_refused",
            Self::ClaimFailed => "claim_failed",
            Self::Standby => "standby",
            Self::ProfileUnsupported(profile) => profile.code(),
        }
    }
}

/// Disposition of one enumerated scope.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkspaceIntelligenceHostScopeState {
    /// This process holds the scope's owner tenure.
    Active,
    /// Another process holds it; this process is a candidate for takeover.
    Standby,
    /// The record is off, or there is no record. Nothing is claimed.
    Disabled,
    /// Enabled but blocked by a typed authority, binding or storage reason.
    Blocked(WorkspaceIntelligenceHostReason),
    /// Never eligible on this host.
    Unsupported(WorkspaceIntelligenceHostUnsupportedScope),
}

impl WorkspaceIntelligenceHostScopeState {
    /// Stable machine-readable code for status data and logs.
    pub fn code(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Standby => "standby",
            Self::Disabled => "disabled",
            Self::Blocked(reason) => reason.code(),
            Self::Unsupported(reason) => reason.code(),
        }
    }
}

/// Whether a blocked scope may claim again on a later pass, or is waiting for an
/// explicit new authority.
///
/// A binding block is latched at the control generation where this host first
/// observed it, so the same reasons can mean two different things: a block that
/// this pass merely observed (`Transient`), and one that only a control write
/// advancing the generation can clear (`AwaitingNewAuthority`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkspaceIntelligenceHostBlock {
    /// Blocked by this pass's own observation. A later pass may claim.
    Transient,
    /// Latched at a control generation. Only a strictly newer generation that
    /// carries a matching stored binding recovers the scope, even if the live
    /// facts revert in between.
    AwaitingNewAuthority,
}

impl WorkspaceIntelligenceHostBlock {
    /// Stable machine-readable code for status data and logs.
    pub fn code(self) -> &'static str {
        match self {
            Self::Transient => "transient",
            Self::AwaitingNewAuthority => "awaiting_new_authority",
        }
    }
}

/// Plain-data report of one enumerated scope, keyed by the persisted workspace id.
///
/// The workspace id is the only scope-shaped value that leaves this module: the
/// control scope string embeds the full storage-namespace host id, so it stays an
/// internal storage key and is never projected into status data or a log field.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceIntelligenceHostScopeReport {
    workspace_id: String,
    state: WorkspaceIntelligenceHostScopeState,
    block: Option<WorkspaceIntelligenceHostBlock>,
}

impl WorkspaceIntelligenceHostScopeReport {
    /// Persisted workspace id of this scope.
    ///
    /// Named for the value it returns: the control scope string, which embeds the
    /// storage-namespace host id, is an internal storage key and never reaches this
    /// accessor.
    pub fn workspace_id(&self) -> &str {
        &self.workspace_id
    }

    pub fn state(&self) -> WorkspaceIntelligenceHostScopeState {
        self.state
    }

    /// Latch phase of a blocked row: `None` when the row is not blocked, and the
    /// typed phase otherwise. The generation itself stays host-internal.
    pub fn block(&self) -> Option<WorkspaceIntelligenceHostBlock> {
        self.block
    }
}

/// Counts of the four scope buckets the host reports.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WorkspaceIntelligenceHostCounts {
    active: usize,
    standby: usize,
    invalid: usize,
    unsupported: usize,
}

impl WorkspaceIntelligenceHostCounts {
    pub fn active(&self) -> usize {
        self.active
    }

    pub fn standby(&self) -> usize {
        self.standby
    }

    pub fn invalid(&self) -> usize {
        self.invalid
    }

    pub fn unsupported(&self) -> usize {
        self.unsupported
    }
}

/// Plain-data status of one host handle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceIntelligenceHostStatus {
    state: WorkspaceIntelligenceHostState,
    reason: Option<WorkspaceIntelligenceHostReason>,
    counts: WorkspaceIntelligenceHostCounts,
    anchor_present: bool,
    host_marker: Option<String>,
    scopes: Vec<WorkspaceIntelligenceHostScopeReport>,
}

impl WorkspaceIntelligenceHostStatus {
    /// Overall state.
    pub fn state(&self) -> WorkspaceIntelligenceHostState {
        self.state
    }

    /// First blocking typed reason, if any.
    pub fn reason(&self) -> Option<WorkspaceIntelligenceHostReason> {
        self.reason
    }

    /// Scope counts.
    pub fn counts(&self) -> WorkspaceIntelligenceHostCounts {
        self.counts
    }

    /// True when a validated storage-namespace anchor is available.
    pub fn anchor_present(&self) -> bool {
        self.anchor_present
    }

    /// Redacted marker of the storage-namespace anchor. Never the full host id.
    pub fn host_marker(&self) -> Option<&str> {
        self.host_marker.as_deref()
    }

    /// Per-scope dispositions, sorted by persisted workspace id.
    pub fn scopes(&self) -> &[WorkspaceIntelligenceHostScopeReport] {
        &self.scopes
    }

    /// Disposition of one workspace, if this snapshot enumerated it.
    pub fn scope_state(
        &self,
        workspace_id: &str,
    ) -> Option<WorkspaceIntelligenceHostScopeState> {
        self.scopes
            .iter()
            .find(|report| report.workspace_id == workspace_id)
            .map(|report| report.state)
    }
}

/// Outcome of draining one host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkspaceIntelligenceHostDrain {
    /// The host stopped waiting with no outstanding owner work.
    Drained,
    /// The drain budget expired while owner work was still in flight. The state
    /// stays `Draining`; nothing is rolled back and nothing new is handed off.
    DrainTimedOut { outstanding: usize },
}

/// Result of one shutdown call: the drain outcome and the state it left behind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WorkspaceIntelligenceHostShutdown {
    drain: WorkspaceIntelligenceHostDrain,
    state: WorkspaceIntelligenceHostState,
}

impl WorkspaceIntelligenceHostShutdown {
    /// Drain outcome.
    pub fn drain(&self) -> WorkspaceIntelligenceHostDrain {
        self.drain
    }

    /// State after the drain attempt.
    pub fn state(&self) -> WorkspaceIntelligenceHostState {
        self.state
    }

    pub(super) fn new(
        drain: WorkspaceIntelligenceHostDrain,
        state: WorkspaceIntelligenceHostState,
    ) -> Self {
        Self { drain, state }
    }
}

/// Delivery surface a host bootstrap runs on.
///
/// The surface alone is not enough: a CLI daemon and an interactive CLI share
/// a surface shape, so bootstrap also carries the real `RuntimeDeployment`.
///
/// It is declared unconditionally so a build without the host feature can still
/// name the same surface type when it asks for the typed `NotCompiled` answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkspaceIntelligenceHostSurface {
    Desktop,
    CliInteractive,
    CliExecution,
    ServerLoopback,
    ServerStdio,
    Daemon,
    DetachedDispatch,
    Management,
    SharedRuntime,
    Acp,
    SdkHostApp,
    PeerController,
}

/// Drain wait budget.
///
/// This is a named constant rather than a magic number because it is a *wait*
/// budget, not a hard upper bound on a blocking owner commit: the cognition
/// store's SQLite busy timeout is 10 s and the owner guard can outlive it.
// Only a build that compiles the host can drain anything.
#[cfg_attr(
    not(feature = "workspace-intelligence-host"),
    allow(dead_code, reason = "no host body exists to spend a drain budget")
)]
pub(crate) const DRAIN_BUDGET: Duration = Duration::from_secs(12);

#[cfg(not(feature = "workspace-intelligence-host"))]
mod not_compiled {
    use super::{
        WorkspaceIntelligenceHostCounts, WorkspaceIntelligenceHostDrain,
        WorkspaceIntelligenceHostReason, WorkspaceIntelligenceHostShutdown,
        WorkspaceIntelligenceHostState, WorkspaceIntelligenceHostStatus,
    };

    /// Feature-off host handle.
    ///
    /// Without the feature there is no bootstrap dependency to read, so this
    /// handle performs no IO, spawns no task, takes no lease and writes nothing.
    /// It exists so a caller can ask about workspace intelligence in a build that
    /// does not compile it and get a typed answer instead of an absence.
    #[derive(Debug, Clone)]
    pub struct WorkspaceIntelligenceHost;

    impl WorkspaceIntelligenceHost {
        /// The only constructor of a build without the host feature.
        ///
        /// A build that does not compile the host cannot read the anchor or the
        /// persisted registry, so this handle performs no IO and its `status()` is
        /// always `NotCompiled`. A build with the feature obtains a handle only
        /// through [`bootstrap`](super::compiled::WorkspaceIntelligenceHost::bootstrap),
        /// and a composition root picks between the two with the same feature `cfg`
        /// it already uses. Neither path accepts a host id or an anchor value from
        /// the caller: the anchor is always read from the caller's own user-data
        /// root.
        pub fn not_compiled() -> Self {
            Self
        }

        /// Typed `NotCompiled` answer.
        pub async fn status(&self) -> WorkspaceIntelligenceHostStatus {
            WorkspaceIntelligenceHostStatus {
                state: WorkspaceIntelligenceHostState::NotCompiled,
                reason: Some(WorkspaceIntelligenceHostReason::NotCompiled),
                counts: WorkspaceIntelligenceHostCounts::default(),
                anchor_present: false,
                host_marker: None,
                scopes: Vec::new(),
            }
        }

        /// Nothing runs without the feature, so nothing is left to drain.
        pub async fn shutdown(&self) -> WorkspaceIntelligenceHostShutdown {
            WorkspaceIntelligenceHostShutdown::new(
                WorkspaceIntelligenceHostDrain::Drained,
                WorkspaceIntelligenceHostState::NotCompiled,
            )
        }
    }
}

#[cfg(feature = "workspace-intelligence-host")]
mod compiled {
    use std::sync::Arc;
    use std::time::Duration;

    use log::{info, warn};
    use openbitfun_services_core::runtime_ownership::RuntimeDeployment;
    use openbitfun_services_core::workspace_intelligence_host_anchor::{
        HostAnchorState, HostAnchorStore,
    };
    use tokio::sync::watch;

    use crate::infrastructure::PathManager;
    use crate::service::workspace_intelligence::host_binding::LOCAL_EXECUTION_DOMAIN;
    use crate::service::workspace_intelligence::host_standby::{
        STANDBY_BASE_DELAY, STANDBY_MAX_DELAY,
    };
    // The pure admission table lives in `profiles`, so a build without this feature
    // can still project the same answer; this body and the host test suite consume it
    // there.
    use crate::service::workspace_intelligence::profiles::profile_support;
    use crate::service::workspace_intelligence::scope::HostExecutionDomainKey;

    use super::{
        WorkspaceIntelligenceHostReason, WorkspaceIntelligenceHostShutdown,
        WorkspaceIntelligenceHostState, WorkspaceIntelligenceHostStatus,
        WorkspaceIntelligenceHostSurface, DRAIN_BUDGET,
    };

    use self::support::{anchor_error_code, anchor_root, redacted_marker};
    use self::tenure::{HostCore, Tenancy};

    // The scope-keyed exclusive pass: why one scope's registration could not be taken, and the
    // guard that holds it. Gated like the entry that takes it.
    #[cfg(feature = "agent-runtime")]
    pub(crate) use self::tenure::{ExclusivePassRefusal, ScopePassGuard};

    pub(crate) use self::initial_enable::{InitialEnableRefusal, ScopeDisableOutcome};
    #[cfg(feature = "agent-runtime")]
    pub(crate) use self::entries::EntryRefusal;
    #[cfg(test)]
    pub(super) use self::initial_enable::{InitialEnableAdmission, InitialEnableControl};
    pub(crate) use self::support::{
        control_directory_has_entries, read_persisted_host_id, read_persisted_host_id_state,
        PersistedHostId,
    };
    // The workspace model selection entry's two facts: the one library read and the one table
    // that turns a control failure into a stable code. Re-exported again below, at the host
    // module level, because that is where the facade reaches this host.
    pub(crate) use self::support::{load_model_library, mutation_error_code};
    pub(crate) use self::tenure::WorkspaceCatalogSource;
    #[cfg(test)]
    pub(crate) use self::test_hooks::HostPause;
    // The rules stage's typed outcome and code-only report, plus the model-resolution fact a
    // fixture has to state because a unit-test binary has no configuration service. Compiled
    // for the host test suite only: no product build names either of them.
    #[cfg(all(test, feature = "ai-adapter-runtime"))]
    pub(crate) use self::rules::{RulesStageOutcome, RulesStageReport};
    #[cfg(all(test, feature = "ai-adapter-runtime"))]
    pub(crate) use self::test_hooks::{
        install_rules_model_resolution_for_tests, RulesModelResolutionRegistration,
    };

    mod initial_enable;
    mod pass;
    mod support;
    mod tenure;

    // The rules stage that decides whether this host may scan a workspace's input at all.
    // Gated on the model seam it would have to call, exactly as `entries` is gated on the owner
    // it writes through: a host-only build must not compile a model call it cannot make.
    #[cfg(feature = "ai-adapter-runtime")]
    mod rules;

    #[cfg(feature = "agent-runtime")]
    mod entries;

    #[cfg(test)]
    mod test_hooks;

    /// Bootstrap timings. [`bootstrap`](compiled::WorkspaceIntelligenceHost::bootstrap)
    /// always uses [`HostTiming::default`]; fixtures inject a short standby delay and
    /// a short drain budget so tests stay fast.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) struct HostTiming {
        standby_base: Duration,
        standby_cap: Duration,
        drain_budget: Duration,
    }

    impl HostTiming {
        // Fixtures compress the schedule; production uses the defaults below.
        #[cfg(test)]
        pub(crate) fn new(standby_base: Duration, standby_cap: Duration, drain_budget: Duration) -> Self {
            Self {
                standby_base,
                standby_cap,
                drain_budget,
            }
        }
    }

    impl Default for HostTiming {
        fn default() -> Self {
            Self {
                standby_base: STANDBY_BASE_DELAY,
                standby_cap: STANDBY_MAX_DELAY,
                drain_budget: DRAIN_BUDGET,
            }
        }
    }

    /// Internal bootstrap options. The public
    /// [`WorkspaceIntelligenceHost::bootstrap`] never needs this type.
    #[derive(Debug, Clone, Copy, Default)]
    pub(crate) struct WorkspaceIntelligenceHostOptions {
        timing: Option<HostTiming>,
    }

    impl WorkspaceIntelligenceHostOptions {
        // Fixtures compress the schedule; production takes `default()`.
        #[cfg(test)]
        pub(crate) fn with_timing(timing: HostTiming) -> Self {
            Self {
                timing: Some(timing),
            }
        }
    }

    /// One workspace intelligence host handle.
    ///
    /// It exposes bootstrap, `status()` and `shutdown()` only. Tenure handles,
    /// tickets, tokens, lease paths, control roots and the raw anchor value stay
    /// private.
    #[derive(Clone)]
    pub struct WorkspaceIntelligenceHost {
        core: Arc<HostCore>,
    }

    impl WorkspaceIntelligenceHost {
        /// Bootstraps the host of one delivery surface.
        ///
        /// This is the only constructor of a build that compiles the host feature; a
        /// build without it has no anchor or registry reader and reports
        /// `NotCompiled` through `not_compiled()` instead. A composition root chooses
        /// between the two with the same feature `cfg` it already uses, and neither
        /// path accepts a host id or an anchor value from the caller: the anchor is
        /// always read from `paths`, the caller's own user-data root.
        ///
        /// `paths` owns the user-data root this host anchors on and whose persisted
        /// registry it enumerates: it is the only way the host learns where to read,
        /// so a composition cannot point two authorities at two roots.
        /// `catalog_revision` is the optional wake-up hint of the workspace owner's
        /// own catalog revision; `None` is fully supported and only changes how
        /// quickly the next pass starts. The hint is a hint only: another host
        /// process can rewrite the registry with no local event, so the coarse
        /// fallback timer is what makes the pass happen at all.
        pub async fn bootstrap(
            paths: Arc<PathManager>,
            catalog_revision: Option<watch::Receiver<u64>>,
            surface: WorkspaceIntelligenceHostSurface,
            deployment: RuntimeDeployment,
        ) -> Self {
            Self::bootstrap_with_options(
                paths,
                WorkspaceCatalogSource::from_hint(catalog_revision),
                surface,
                deployment,
                WorkspaceIntelligenceHostOptions::default(),
            )
            .await
        }

        /// Bootstrap with explicit internal timings.
        pub(crate) async fn bootstrap_with_options(
            paths: Arc<PathManager>,
            catalog: WorkspaceCatalogSource,
            surface: WorkspaceIntelligenceHostSurface,
            deployment: RuntimeDeployment,
            options: WorkspaceIntelligenceHostOptions,
        ) -> Self {
            let timing = options.timing.unwrap_or_default();
            if let Err(profile) = profile_support(surface, deployment) {
                // Zero footprint: no anchor read, no catalog read, no task.
                let core = Arc::new(HostCore::new(paths, catalog, timing, None));
                core.mark(
                    WorkspaceIntelligenceHostState::Unavailable,
                    WorkspaceIntelligenceHostReason::ProfileUnsupported(profile),
                )
                .await;
                info!(
                    "Workspace intelligence host is unavailable on this delivery profile: reason={}",
                    profile.code()
                );
                return Self { core };
            }

            let anchor = HostAnchorStore::new(anchor_root(&paths)).read_strict().await;
            let host_id = match anchor {
                Ok(HostAnchorState::Present(anchor)) => anchor.host_id().to_owned(),
                Ok(HostAnchorState::Absent) => {
                    let core = Arc::new(HostCore::new(paths, catalog, timing, None));
                    let reason = if control_directory_has_entries(&core.paths) {
                        WorkspaceIntelligenceHostReason::AnchorMissingWithRecords
                    } else {
                        WorkspaceIntelligenceHostReason::NoRecords
                    };
                    let state = if reason == WorkspaceIntelligenceHostReason::NoRecords {
                        WorkspaceIntelligenceHostState::Inactive
                    } else {
                        WorkspaceIntelligenceHostState::Unavailable
                    };
                    if state == WorkspaceIntelligenceHostState::Unavailable {
                        warn!(
                            "Workspace intelligence host has control records but no storage anchor: reason={}",
                            reason.code()
                        );
                    } else {
                        info!(
                            "Workspace intelligence host is inactive: reason={}",
                            reason.code()
                        );
                    }
                    core.mark(state, reason).await;
                    return Self { core };
                }
                Err(error) => {
                    let core = Arc::new(HostCore::new(paths, catalog, timing, None));
                    warn!(
                        "Workspace intelligence host could not read the storage anchor: code={}",
                        anchor_error_code(&error)
                    );
                    core.mark(
                        WorkspaceIntelligenceHostState::Unavailable,
                        WorkspaceIntelligenceHostReason::AnchorUnreadable,
                    )
                    .await;
                    return Self { core };
                }
            };
            let host = HostExecutionDomainKey::new(&host_id, LOCAL_EXECUTION_DOMAIN)
                .expect("a validated anchor id is never blank");
            let tenancy = Tenancy {
                marker: redacted_marker(&host_id),
                host,
            };
            let core = Arc::new(HostCore::new(paths, catalog, timing, Some(tenancy)));
            #[cfg(test)]
            if super::pauses::first_pass_is_deferred(&core.paths) {
                // Test-only: the fixture drives the first pass itself, so it can park
                // that pass in its publish window while already holding the handle.
                return Self { core };
            }
            core.evaluate().await;
            Self { core }
        }

        /// Current typed status.
        pub async fn status(&self) -> WorkspaceIntelligenceHostStatus {
            self.core.status().await
        }

        /// Stops the host and reports the drain result.
        pub async fn shutdown(&self) -> WorkspaceIntelligenceHostShutdown {
            self.core.shutdown().await
        }

        /// Takes one scope's exclusive pass, or reports why it cannot.
        ///
        /// A caller that must not overlap a pass of its own scope - the user-initiated rescan is
        /// one such caller - holds the guard for the whole operation. The call never waits: a
        /// `Busy` answer means the same scope is running a pass now, a `Stopping` answer means
        /// this host is draining or stopped, and in both cases the caller answers without touching
        /// anything. Gated exactly like that entry: a build without the runtime the entry needs
        /// has no caller at all.
        #[cfg(feature = "agent-runtime")]
        pub(crate) fn try_begin_exclusive_pass(
            &self,
            scope_key: &str,
        ) -> Result<ScopePassGuard<'_>, ExclusivePassRefusal> {
            self.core.try_begin_exclusive_pass(scope_key)
        }

        /// This host's own storage paths.
        ///
        /// The app facade needs them for the one operation that writes a store the host does not
        /// own itself - the learning-progress rescan - and this is the only route to them: the
        /// handle keeps exactly one `PathManager`, so no caller can point two authorities at two
        /// roots. It is crate-visible only; no surface ever sees a path.
        #[cfg(feature = "agent-runtime")]
        pub(crate) fn paths(&self) -> &PathManager {
            self.core.paths.as_ref()
        }

        /// Whether this host's own catalogue admits `workspace_id` as a scope it governs.
        ///
        /// The decision is the admission's own classification, so a remote/SSH scope, an assistant
        /// workspace, a worktree this build cannot bind and a workspace that is not in the persisted
        /// catalogue are each refused with the reason they already carry - before any anchor, store
        /// or control record is touched. A caller that must not fall back to local storage for a
        /// workspace that lives elsewhere asks this first.
        #[cfg(feature = "agent-runtime")]
        pub(crate) async fn governs_workspace(
            &self,
            workspace_id: &str,
        ) -> Result<(), InitialEnableRefusal> {
            let facts = self.core.scope_facts().await?;
            self.core
                .resolve_scope(&facts, workspace_id)
                .await
                .map(|_scope| ())
        }
    }

    /// Test-only forwarding of the pass fence and bootstrap, so a fixture can hold the real guard
    /// and observe the refusal without reaching into the compiled body.
    #[cfg(all(test, feature = "test-support", feature = "agent-runtime"))]
    impl WorkspaceIntelligenceHost {
        /// A host over the given paths with no catalog revision hint.
        ///
        /// The catalogue is read from `paths`, exactly as bootstrap reads it, so a fixture root
        /// with no published registry row is the empty catalogue.
        pub(crate) async fn bootstrap_for_tests(paths: Arc<PathManager>) -> Self {
            Self::bootstrap_with_options(
                paths,
                WorkspaceCatalogSource::from_hint(None),
                WorkspaceIntelligenceHostSurface::Desktop,
                openbitfun_services_core::runtime_ownership::RuntimeDeployment::Embedded,
                WorkspaceIntelligenceHostOptions::default(),
            )
            .await
        }

        /// The real registration of one scope's exclusive pass, held by the caller for as long as
        /// it lives.
        pub(crate) fn pass_guard_for_tests(
            &self,
            scope_key: &str,
        ) -> Result<ScopePassGuard<'_>, ExclusivePassRefusal> {
            self.core.try_begin_exclusive_pass(scope_key)
        }
    }

    /// Test-only forwarding of the read counters the crate-root app tests use.
    ///
    /// The counters live on [`HostCore`], whose fields stay private to the compiled
    /// body, so a fixture that must prove how often one `status()` call reads the
    /// persisted registry and the anchor reaches them through these two forwards.
    /// Gated exactly like the only fixture that reads them, the crate-root app test,
    /// so a build that compiles the counters without that fixture does not carry an
    /// unused accessor.
    #[cfg(all(test, feature = "test-support", feature = "agent-runtime"))]
    impl WorkspaceIntelligenceHost {
        /// Registry reads this host handle performed.
        pub(crate) fn catalog_reads_for_tests(&self) -> usize {
            self.core.catalog_reads_for_tests()
        }

        /// Anchor reads this host handle performed, counted like the forward above.
        pub(crate) fn anchor_reads_for_tests(&self) -> usize {
            self.core.anchor_reads_for_tests()
        }
    }

    /// Test-only forwarding of the rules stage's own report.
    ///
    /// The report carries a typed outcome and counts only: never a marker, an item id, a
    /// prompt or a reply. It exists so the host test suite can prove which arm a pass took
    /// without a log sink and without persisting a diagnostic.
    #[cfg(all(test, feature = "ai-adapter-runtime"))]
    impl WorkspaceIntelligenceHost {
        /// The last rules-stage run this process performed for one scope key.
        pub(crate) fn rules_stage_report_for_tests(
            &self,
            scope_key: &str,
        ) -> Option<RulesStageReport> {
            rules::report_for_scope(scope_key)
        }
    }

    #[cfg(test)]
    mod timing_defaults {
        use super::HostTiming;
        use std::time::Duration;

        /// The production timing literal set, kept where the private fields can be
        /// read so a silent retune of the real schedule fails a test.
        #[test]
        fn the_production_timing_defaults_are_the_reviewed_literals() {
            let timing = HostTiming::default();
            assert_eq!(timing.standby_base, Duration::from_millis(250));
            assert_eq!(timing.standby_cap, Duration::from_secs(30));
            assert_eq!(timing.drain_budget, Duration::from_secs(12));
        }
    }
}

// Exactly one host handle per build: the feature decides which body it has.
// Both names are the same type as far as a caller is concerned, so the public
// surface does not change shape with the feature.
#[cfg(not(feature = "workspace-intelligence-host"))]
pub use not_compiled::WorkspaceIntelligenceHost;
#[cfg(feature = "workspace-intelligence-host")]
pub use compiled::WorkspaceIntelligenceHost;
/// The one read-only anchor entry a caller outside this module may use to compose a
/// host key of its own. It never creates, repairs or deletes the anchor.
#[allow(unused_imports)] // The only consumer, `scoped_read_io`, also requires `agent-runtime`.
#[cfg(feature = "workspace-intelligence-host")]
pub(crate) use compiled::read_persisted_host_id;
/// The same read, keeping "no anchor" and "an anchor this build cannot read" apart
/// for a caller that has to report which one it saw.
#[allow(unused_imports)] // Consumed by `scoped_read_io` and the permission gate.
#[cfg(feature = "workspace-intelligence-host")]
pub(crate) use compiled::{read_persisted_host_id_state, PersistedHostId};
/// Bounded existence probe of the authoritative control root, reused by the scope
/// route so a missing anchor beside control evidence is never read as a fresh scope.
#[allow(unused_imports)] // Consumed by `scoped_read_io`, which also requires `agent-runtime`.
#[cfg(feature = "workspace-intelligence-host")]
pub(crate) use compiled::control_directory_has_entries;
/// One app-facing OFF mutation's outcome. It carries stable codes and generations
/// only, so a caller can render or log it without any path, scope or payload.
#[cfg(feature = "workspace-intelligence-host")]
pub(crate) use compiled::ScopeDisableOutcome;
/// The one model-library read and the one control-failure code table, re-exported for the
/// workspace model selection entry: the facade writes a selection through the control
/// authority, so it must not spell either of them a second time.
#[allow(unused_imports)] // The only consumer, the facade entry, requires `agent-runtime`.
#[cfg(feature = "workspace-intelligence-host")]
pub(crate) use compiled::{load_model_library, mutation_error_code};
/// Why one crate-internal enable-path call was refused. Only the app facade maps it,
/// and only into its own stable codes, so no path, scope or payload crosses a
/// boundary with it.
#[cfg(feature = "workspace-intelligence-host")]
pub(crate) use compiled::InitialEnableRefusal;
/// Why one entry operation was refused: the scope could not be named, or the entry
/// operation itself refused. Only the app facade maps it, and only into its own stable
/// codes, so no path, scope or payload crosses a boundary with it.
#[cfg(all(feature = "workspace-intelligence-host", feature = "agent-runtime"))]
pub(crate) use compiled::EntryRefusal;
/// The scope-keyed exclusive pass: why one scope's registration could not be taken, and the
/// guard that holds it. Only the pass, the rescan and the facade entries name either.
#[cfg(all(feature = "workspace-intelligence-host", feature = "agent-runtime"))]
pub(crate) use compiled::{ExclusivePassRefusal, ScopePassGuard};
/// The stable code a user-facing entry answers once this host is draining or stopped.
///
/// It is the word the app facade already answers for its own stopping refusal, so a surface
/// learns one vocabulary for "this host starts no new work".
#[cfg(all(feature = "workspace-intelligence-host", feature = "agent-runtime"))]
pub(crate) const HOST_STOPPING_CODE: &str = "stopping";

#[allow(unused_imports)]
#[cfg(all(test, feature = "workspace-intelligence-host"))]
pub(crate) use compiled::HostPause;

#[cfg(all(test, feature = "workspace-intelligence-host"))]
mod pauses;

/// Feature-off answer. A build without the host feature must still answer with a
/// typed `NotCompiled` state, without IO and without a task.
#[cfg(all(test, not(feature = "workspace-intelligence-host")))]
mod feature_off_tests {
    use super::not_compiled::WorkspaceIntelligenceHost;
    use super::*;
    use crate::infrastructure::PathManager;
    use sha2::{Digest, Sha256};
    use std::path::{Path, PathBuf};
    use std::sync::Arc;

    /// Recursive content hash of one directory tree, so "no byte changed" is a
    /// property of the whole user root rather than of one known file.
    fn tree_hash(root: &Path) -> String {
        fn walk(root: &Path, dir: &Path, hasher: &mut Sha256) {
            let mut entries: Vec<_> = match std::fs::read_dir(dir) {
                Ok(entries) => entries.map(|entry| entry.unwrap().path()).collect(),
                Err(_) => return,
            };
            entries.sort();
            for path in entries {
                hasher.update(path.strip_prefix(root).unwrap().to_string_lossy().as_bytes());
                if path.is_dir() {
                    hasher.update(b"dir");
                    walk(root, &path, hasher);
                } else {
                    hasher.update(b"file");
                    if let Ok(bytes) = std::fs::read(&path) {
                        hasher.update(&bytes);
                    }
                }
            }
        }
        let mut hasher = Sha256::new();
        walk(root, root, &mut hasher);
        format!("{:x}", hasher.finalize())
    }

    #[tokio::test]
    async fn a_build_without_the_host_feature_answers_not_compiled() {
        // A real user root, so "no IO" is measurable: the handle is built from
        // nothing and must leave this tree byte-identical.
        let fixture = tempfile::tempdir().unwrap();
        let paths = Arc::new(PathManager::with_user_root_for_tests(fixture.path().join("user")));
        std::fs::create_dir_all(paths.user_data_dir()).unwrap();
        std::fs::write(paths.user_data_dir().join("keep.txt"), b"keep").unwrap();
        let before = tree_hash(fixture.path());
        let roots: Vec<PathBuf> = vec![
            paths.workspace_intelligence_control_dir(),
            paths.workspace_intelligence_cognition_dir(),
            paths.workspace_intelligence_lease_dir(),
        ];

        let host = WorkspaceIntelligenceHost::not_compiled();
        let status = host.status().await;
        assert_eq!(status.state(), WorkspaceIntelligenceHostState::NotCompiled);
        assert_eq!(status.reason(), Some(WorkspaceIntelligenceHostReason::NotCompiled));
        assert_eq!(status.counts(), WorkspaceIntelligenceHostCounts::default());
        assert!(!status.anchor_present());
        assert_eq!(status.host_marker(), None);
        assert!(status.scopes().is_empty());
        let shutdown = host.shutdown().await;
        assert_eq!(shutdown.drain(), WorkspaceIntelligenceHostDrain::Drained);
        assert_eq!(shutdown.state(), WorkspaceIntelligenceHostState::NotCompiled);

        assert_eq!(tree_hash(fixture.path()), before, "the user root must be untouched");
        for root in roots {
            assert!(!root.exists(), "a feature-off handle creates no root: {}", root.display());
        }
    }
}

/// The host test suite, split by topic under host/tests/.
#[cfg(all(test, feature = "workspace-intelligence-host"))]
mod tests;
