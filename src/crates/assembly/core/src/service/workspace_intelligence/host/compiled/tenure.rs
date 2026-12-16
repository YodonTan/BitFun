//! Host state of the compiled body: the validated tenancy, the catalog source,
//! the mutable book and the `HostCore` that owns them.
//!
//! Everything that answers "what does this process own right now" lives here: the
//! `Book` behind the host lock (published claims, the volatile admission latch, the
//! per-scope cursor progress, the queued initial-enable reservations and the standby
//! worker), the `Tenancy` attached exactly once, and the `HostCore` fields plus the
//! read-only admission steps the pass and the initial-enable flow both start from.
//! The pass itself is `pass.rs`; the first-enable lifecycle is `initial_enable.rs`.

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex, OnceLock};

use openbitfun_services_core::workspace_intelligence_claim::GovernedClaim;
use openbitfun_services_core::workspace_intelligence_host_anchor::{
    HostAnchorState, HostAnchorStore,
};
use openbitfun_services_core::workspace_intelligence_store::{
    WorkspaceIntelligenceStore, WorkspaceIntelligenceStoreError,
};
use tokio::sync::{watch, Mutex};

use crate::infrastructure::PathManager;
use crate::service::workspace_intelligence::catalog_readonly::{
    self, PersistedCatalog, PersistedCatalogEntry, PersistedWorkspace,
};
use crate::service::workspace_intelligence::host_binding::{
    self, BindingState, ExecutionBinding, LOCAL_EXECUTION_DOMAIN,
};
use crate::service::workspace_intelligence::host_standby::StandbyWorker;
use crate::service::workspace_intelligence::policy::{ControlPolicyView, CONTROL_SCHEMA_VERSION};
use crate::service::workspace_intelligence::scope::{
    HostExecutionDomainKey, WorkspaceControlScope,
};
use crate::service::workspace_intelligence::session_source::SessionIndexState;

use super::super::{
    WorkspaceIntelligenceHostCounts, WorkspaceIntelligenceHostReason,
    WorkspaceIntelligenceHostScopeReport, WorkspaceIntelligenceHostScopeState,
    WorkspaceIntelligenceHostState,
};
use super::initial_enable::{
    InitialEnableAdmission, InitialEnableControl, InitialEnablePendingSlot,
    InitialEnableRecordSnapshot, InitialEnableRefusal,
};
use super::support::{anchor_root, control_directory_is_vacant, unscoped_unsupported};
use super::HostTiming;
#[cfg(test)]
use super::HostPause;

/// The scope half of one admission: everything the admission decides before it
/// reads the control record.
///
/// It exists because two owners need the same scope facts: the admission, which
/// then compares the record against the enable rules, and the app-facing status
/// projection, which must project an already-enabled record instead of refusing
/// it. Splitting here keeps the catalogue read, the anchor read and the tenancy
/// comparison in exactly one place, so both callers observe the same facts in the
/// same order.
pub(super) enum ScopeLookup {
    /// No anchor exists, so no scope can be named. The admitted workspace travels
    /// so the admission can report it as needing an anchor.
    Unanchored(PersistedWorkspace),
    /// The anchored scope, the host key it was built for and the binding that
    /// describes the admitted workspace.
    Anchored {
        host: HostExecutionDomainKey,
        scope: WorkspaceControlScope,
        binding: ExecutionBinding,
    },
}

/// The host-wide facts every scope of one call is resolved against.
///
/// Both facts describe the whole host rather than one scope: the persisted registry
/// lists every workspace and the storage anchor names the namespace every scope key
/// is derived from. A caller that resolves many scopes therefore reads them once and
/// resolves each workspace against that one snapshot, instead of repeating an
/// O(catalog) read per scope. Nothing here decides whether a scope may be named:
/// that rule depends on the calling host and stays per workspace in
/// [`HostCore::resolve_scope`], because an absent anchor is a legitimate answer for
/// one workspace rather than a host-wide failure.
///
/// The anchor is held unread, because the admission decides the workspace first: a
/// workspace this host cannot name is refused by its catalogue classification and by
/// the unrenderable-main-path check before the anchor is ever consulted, so an
/// unreadable anchor must not pre-empt either of them. [`HostCore::anchor_of`] reads
/// it on the first scope that needs it and keeps the result — including a refusal —
/// for every later scope of the same call.
pub(in crate::service::workspace_intelligence::host) struct ScopeFacts {
    catalog: PersistedCatalog,
    anchor: tokio::sync::OnceCell<Result<HostAnchorState, InitialEnableRefusal>>,
}

impl ScopeFacts {
    /// One snapshot with an anchor that is read on first use.
    fn new(catalog: PersistedCatalog) -> Self {
        Self {
            catalog,
            anchor: tokio::sync::OnceCell::new(),
        }
    }
}

/// Validated storage-namespace tenancy of this host.
pub(super) struct Tenancy {
    pub(super) host: HostExecutionDomainKey,
    pub(super) marker: String,
}

/// The persisted-registry source one host is handed by its composition.
///
/// The host needs exactly one thing from the workspace owner: an optional
/// wake-up hint that the persisted registry changed. It deliberately does NOT
/// take a `WorkspaceService`. That type lives behind the `workspace-runtime`
/// feature, so holding one — or calling `subscribe_catalog_changes()` through
/// it — would make this host a workspace runtime consumer and drag the
/// workspace runtime's process, filesystem and terminal owners into a build
/// that only needs to read a persisted registry location. Because
/// `WorkspaceService::subscribe_catalog_changes()` is an associated function
/// with no receiver, the composition obtains the receiver itself and hands it
/// over here; this module never names that type.
///
/// The registry LOCATION is not part of this value, on purpose. It is derived
/// from the host's own [`PathManager`] by `catalog_readonly`, so no assembled
/// caller can point a host at another profile's user-data root: the strongest
/// form of the same-user-data-root requirement is that the value cannot exist.
pub(crate) struct WorkspaceCatalogSource {
    revision: Option<watch::Receiver<u64>>,
}

impl WorkspaceCatalogSource {
    /// Source with no hint: the coarse fallback timer is the only wake-up.
    ///
    /// Production reaches this through `from_hint(None)`; the name exists so a
    /// fixture states that it deliberately exercises the no-watch path.
    #[cfg(test)]
    pub(crate) fn without_hint() -> Self {
        Self { revision: None }
    }

    /// Source built from the optional hint a public caller supplies.
    pub(super) fn from_hint(revision: Option<watch::Receiver<u64>>) -> Self {
        Self { revision }
    }

    /// Source with a real revision hint, for fixtures that must prove the
    /// hint itself wakes a pass.
    ///
    /// Production reaches the same value through `from_hint`; this name exists
    /// so a fixture states that the hint is the only wake-up it leaves enabled.
    #[cfg(test)]
    pub(crate) fn from_hint_for_tests(revision: watch::Receiver<u64>) -> Self {
        Self {
            revision: Some(revision),
        }
    }

    pub(super) fn revision(&self) -> Option<watch::Receiver<u64>> {
        self.revision.clone()
    }
}

/// One volatile admission latch: the control generation at which this host
/// first refused to claim a still-enabled scope, and the reason it refused for.
///
/// The reason is kept beside the generation because the live facts may revert
/// afterwards, and a reverted record no longer carries the fact that was
/// refused: the row would otherwise have nothing truthful left to report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct BlockedScope {
    pub(super) generation: u64,
    pub(super) reason: WorkspaceIntelligenceHostReason,
}

/// Volatile progress of one scope's source cursor.
///
/// Deliberately not persisted and not part of any report: the durable fact is the cursor
/// column itself, and this only lets a later pass remember what it already saw and how many
/// times a stale snapshot was detected. A restart starts from fresh facts, exactly like the
/// admission latch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) struct CursorProgress {
    /// Index state the last successful advance reconciled, when one succeeded.
    pub(super) last_index_state: Option<SessionIndexState>,
    /// Detected compare-and-set conflicts since the last successful advance.
    pub(super) conflicts: u32,
}

/// Mutable book of one host. Never held across an owner await except for the
/// short, fully synchronous sections below.
pub(super) struct Book {
    pub(super) state: WorkspaceIntelligenceHostState,
    pub(super) reason: Option<WorkspaceIntelligenceHostReason>,
    pub(super) fatal: Option<WorkspaceIntelligenceHostReason>,
    pub(super) scopes: Vec<WorkspaceIntelligenceHostScopeReport>,
    pub(super) claims: BTreeMap<String, GovernedClaim>,
    /// Volatile per-scope admission latch. Deliberately not persisted: it holds
    /// one host's own observation, and a restart starts from fresh facts.
    pub(super) blocked_generation: BTreeMap<String, BlockedScope>,
    /// Volatile per-scope source-cursor progress, keyed like the claims. Never
    /// persisted: the cursor column is the durable fact and a restart re-reads it.
    pub(super) cursors: BTreeMap<String, CursorProgress>,
    /// Queued initial-enable reservations, keyed by scope key. The book owns the
    /// slot so a held permit cannot extend the lease lifetime past this host's own
    /// decision, and the drain transition is written under the same lock that owns
    /// this map.
    pub(super) initial_enable: BTreeMap<String, Arc<InitialEnablePendingSlot>>,
    pub(super) worker: Option<StandbyWorker>,
}

impl Book {
    fn new() -> Self {
        Self {
            state: WorkspaceIntelligenceHostState::Inactive,
            reason: Some(WorkspaceIntelligenceHostReason::NoRecords),
            fatal: None,
            scopes: Vec::new(),
            claims: BTreeMap::new(),
            blocked_generation: BTreeMap::new(),
            cursors: BTreeMap::new(),
            initial_enable: BTreeMap::new(),
            worker: None,
        }
    }

    /// Counts one bucket per enumerated scope.
    pub(super) fn counts(&self) -> WorkspaceIntelligenceHostCounts {
        let mut counts = WorkspaceIntelligenceHostCounts::default();
        for report in &self.scopes {
            match report.state {
                WorkspaceIntelligenceHostScopeState::Active => counts.active += 1,
                WorkspaceIntelligenceHostScopeState::Standby => counts.standby += 1,
                WorkspaceIntelligenceHostScopeState::Blocked(_) => counts.invalid += 1,
                WorkspaceIntelligenceHostScopeState::Unsupported(_) => counts.unsupported += 1,
                WorkspaceIntelligenceHostScopeState::Disabled => {}
            }
        }
        counts
    }

    /// Derives the overall state from the enumerated scopes.
    ///
    /// A teardown state always wins: nothing may resurrect a host that is
    /// draining or stopped.
    pub(super) fn settle(&mut self) {
        if matches!(
            self.state,
            WorkspaceIntelligenceHostState::Draining | WorkspaceIntelligenceHostState::Stopped
        ) {
            return;
        }
        if let Some(fatal) = self.fatal {
            self.state = WorkspaceIntelligenceHostState::Unavailable;
            self.reason = Some(fatal);
            return;
        }
        let counts = self.counts();
        let first_blocked = self.scopes.iter().find_map(|report| match report.state {
            WorkspaceIntelligenceHostScopeState::Blocked(reason) => Some(reason),
            _ => None,
        });
        if counts.active > 0 {
            self.state = if first_blocked.is_some() {
                WorkspaceIntelligenceHostState::Degraded
            } else {
                WorkspaceIntelligenceHostState::Active
            };
            self.reason = first_blocked;
        } else if let Some(reason) = first_blocked {
            self.state = WorkspaceIntelligenceHostState::Unavailable;
            self.reason = Some(reason);
        } else if counts.standby > 0 {
            self.state = WorkspaceIntelligenceHostState::Degraded;
            self.reason = Some(WorkspaceIntelligenceHostReason::Standby);
        } else {
            self.state = WorkspaceIntelligenceHostState::Inactive;
            self.reason = Some(WorkspaceIntelligenceHostReason::NoEnabledScope);
        }
    }
}

/// In-flight accounting for one evaluation pass.
pub(super) struct InFlight(Arc<HostCore>);

impl InFlight {
    pub(super) fn enter(core: Arc<HostCore>) -> Self {
        core.in_flight.fetch_add(1, Ordering::SeqCst);
        Self(core)
    }
}

impl Drop for InFlight {
    fn drop(&mut self) {
        if self.0.in_flight.fetch_sub(1, Ordering::SeqCst) == 1 {
            self.0.idle.notify_waiters();
        }
    }
}

/// Shared state of one host handle.
pub(super) struct HostCore {
    pub(super) paths: Arc<PathManager>,
    pub(super) catalog: WorkspaceCatalogSource,
    pub(super) timing: HostTiming,
    /// Storage-namespace tenancy, attached exactly once: at bootstrap when the
    /// anchor is already present, or by the explicit preparation path. The
    /// `OnceLock` makes "never rebind" a type property instead of a convention.
    pub(super) tenancy: OnceLock<Tenancy>,
    pub(super) control: WorkspaceIntelligenceStore,
    pub(super) cognition_root: PathBuf,
    pub(super) lease_root: PathBuf,
    pub(super) book: Mutex<Book>,
    /// The background evaluation pass's own reentrancy guard.
    ///
    /// Two evaluation passes of one host never overlap, and no user-facing pass of one scope
    /// excludes it: the two facts are separate because they exclude different things.
    pub(super) evaluation: Mutex<()>,
    /// Short-lived registrations of the user-facing passes, keyed by canonical workspace scope.
    ///
    /// The plain mutex is held for a lookup, a clone and one non-blocking try - never across an
    /// await - and the guard that takes an entry removes it again when it was the last holder, so
    /// the registry never keeps a scope that is not running.
    #[cfg(feature = "agent-runtime")]
    pub(super) scope_passes: StdMutex<HashMap<String, Arc<Mutex<()>>>>,
    pub(super) stop: watch::Sender<bool>,
    pub(super) in_flight: AtomicUsize,
    pub(super) idle: tokio::sync::Notify,
    #[cfg(test)]
    pub(super) pause: Option<HostPause>,
    #[cfg(test)]
    pub(super) after_claim: Option<HostPause>,
    #[cfg(test)]
    pub(super) before_book: Option<HostPause>,
    #[cfg(test)]
    pub(super) at_book_lock: Option<HostPause>,
    #[cfg(test)]
    pub(super) drain_window: Option<HostPause>,
    #[cfg(test)]
    pub(super) after_cursor_observe: Option<HostPause>,
    /// Real standby-worker creations of this host handle.
    ///
    /// The worker slot next to it answers "is a worker retained", which an OFF
    /// host also answers `false` for because it never creates one at all. This
    /// counter is incremented at the actual creation seam, so a governance
    /// fixture can tell "no task was ever created" apart from "a task existed
    /// and was later stopped".
    #[cfg(test)]
    pub(super) standby_spawns: AtomicUsize,
    /// Registry reads this host performed.
    ///
    /// Only [`HostCore::read_catalog`] moves it, so every registry read of this host is
    /// counted where it happens. A fixture uses it to prove that one `status()` call
    /// reads the persisted registry once for every scope it projects, while a
    /// per-workspace lookup spends one read on its own scope.
    #[cfg(all(test, feature = "test-support", feature = "agent-runtime"))]
    pub(super) catalog_reads: AtomicUsize,
    /// Anchor reads this host performed, counted like [`Self::catalog_reads`].
    ///
    /// Only the first scope of one [`ScopeFacts`] snapshot reaches it, so the count is
    /// "anchors read", not "scopes resolved".
    #[cfg(all(test, feature = "test-support", feature = "agent-runtime"))]
    pub(super) anchor_reads: AtomicUsize,
}

/// Why one scope's exclusive pass could not be taken.
#[cfg(feature = "agent-runtime")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ExclusivePassRefusal {
    /// The same scope already runs one.
    Busy,
    /// This host is draining or stopped, so it starts no new pass.
    Stopping,
}

/// The registration one scope's exclusive pass holds.
///
/// Dropping it releases the scope's registration first and only then decides whether the registry
/// entry is still needed, so a caller that reaches the registry next can take the same entry and
/// no entry outlives the pass that created it.
#[cfg(feature = "agent-runtime")]
pub(crate) struct ScopePassGuard<'a> {
    registry: &'a StdMutex<HashMap<String, Arc<Mutex<()>>>>,
    key: String,
    guard: Option<tokio::sync::OwnedMutexGuard<()>>,
}

#[cfg(feature = "agent-runtime")]
impl Drop for ScopePassGuard<'_> {
    fn drop(&mut self) {
        drop(self.guard.take());
        let mut registry = self
            .registry
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if registry
            .get(&self.key)
            .is_some_and(|entry| Arc::strong_count(entry) == 1)
        {
            registry.remove(&self.key);
        }
    }
}

impl HostCore {
    pub(super) fn new(
        paths: Arc<PathManager>,
        catalog: WorkspaceCatalogSource,
        timing: HostTiming,
        tenancy: Option<Tenancy>,
    ) -> Self {
        let control = WorkspaceIntelligenceStore::new(
            paths.workspace_intelligence_control_dir(),
            vec![CONTROL_SCHEMA_VERSION],
        );
        let (stop, _) = watch::channel(false);
        #[cfg(test)]
        let pause = super::super::pauses::for_user_root_of(
            &paths,
            super::super::pauses::PausePoint::BeforeClaim,
        );
        #[cfg(test)]
        let after_claim = super::super::pauses::for_user_root_of(
            &paths,
            super::super::pauses::PausePoint::AfterClaim,
        );
        #[cfg(test)]
        let before_book = super::super::pauses::for_user_root_of(
            &paths,
            super::super::pauses::PausePoint::BeforeBook,
        );
        #[cfg(test)]
        let at_book_lock = super::super::pauses::for_user_root_of(
            &paths,
            super::super::pauses::PausePoint::AtBookLock,
        );
        #[cfg(test)]
        let drain_window = super::super::pauses::for_user_root_of(
            &paths,
            super::super::pauses::PausePoint::DrainWait,
        );
        #[cfg(test)]
        let after_cursor_observe = super::super::pauses::for_user_root_of(
            &paths,
            super::super::pauses::PausePoint::AfterCursorObserve,
        );
        let tenancy_slot = OnceLock::new();
        if let Some(tenancy) = tenancy {
            let _ = tenancy_slot.set(tenancy);
        }
        Self {
            cognition_root: paths.workspace_intelligence_cognition_dir(),
            lease_root: paths.workspace_intelligence_lease_dir(),
            control,
            stop,
            in_flight: AtomicUsize::new(0),
            idle: tokio::sync::Notify::new(),
            evaluation: Mutex::new(()),
            #[cfg(feature = "agent-runtime")]
            scope_passes: StdMutex::new(HashMap::new()),
            book: Mutex::new(Book::new()),
            timing,
            tenancy: tenancy_slot,
            catalog,
            paths,
            #[cfg(test)]
            pause,
            #[cfg(test)]
            after_claim,
            #[cfg(test)]
            before_book,
            #[cfg(test)]
            at_book_lock,
            #[cfg(test)]
            drain_window,
            #[cfg(test)]
            after_cursor_observe,
            #[cfg(test)]
            standby_spawns: AtomicUsize::new(0),
            #[cfg(all(test, feature = "test-support", feature = "agent-runtime"))]
            catalog_reads: AtomicUsize::new(0),
            #[cfg(all(test, feature = "test-support", feature = "agent-runtime"))]
            anchor_reads: AtomicUsize::new(0),
        }
    }

    pub(super) fn shutdown_requested(&self) -> bool {
        *self.stop.borrow()
    }

    /// Takes one scope's exclusive pass, or reports why it cannot.
    ///
    /// The registration is keyed by the canonical workspace scope, so a pass of one workspace
    /// never excludes another workspace's scan, reset, model selection, human rule or the
    /// evaluation that settles its switch. Inside one scope the mutual exclusion is unchanged: a
    /// second pass, a reset and the settings writes of that scope all answer [`ExclusivePassRefusal::Busy`]
    /// instead of running beside a pass that may reach a model.
    ///
    /// It never waits: a caller that cannot take the registration has to answer without it, and a
    /// host that is draining or stopped starts no new pass at all. Dropping the returned guard
    /// releases the registration and removes the registry entry when it was the last holder, which
    /// is what makes every exit path of the caller release it too.
    #[cfg(feature = "agent-runtime")]
    pub(super) fn try_begin_exclusive_pass(
        &self,
        scope_key: &str,
    ) -> Result<ScopePassGuard<'_>, ExclusivePassRefusal> {
        if self.shutdown_requested() {
            return Err(ExclusivePassRefusal::Stopping);
        }
        // The registry lock spans a lookup, one clone and one non-blocking try, and never an
        // await. An entry this call creates is always taken by this call, so a refused attempt
        // leaves nothing behind.
        let mut registry = self
            .scope_passes
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let entry = registry
            .entry(scope_key.to_owned())
            .or_insert_with(|| Arc::new(Mutex::new(())));
        match Arc::clone(entry).try_lock_owned() {
            Ok(guard) => Ok(ScopePassGuard {
                registry: &self.scope_passes,
                key: scope_key.to_owned(),
                guard: Some(guard),
            }),
            Err(_) => Err(ExclusivePassRefusal::Busy),
        }
    }

    /// Sets a terminal state without evaluating anything.
    pub(super) async fn mark(
        &self,
        state: WorkspaceIntelligenceHostState,
        reason: WorkspaceIntelligenceHostReason,
    ) {
        let mut book = self.book.lock().await;
        book.state = state;
        book.reason = Some(reason);
        book.fatal = Some(reason);
        book.scopes.clear();
        book.claims.clear();
        book.cursors.clear();
    }

    /// Reads the persisted workspace registry through the read-only reader.
    ///
    /// The reader resolves the location from `self.paths`, the same user-data
    /// root this host anchors on, so the registry this pass enumerates is the
    /// one the host's own profile owns. This is the one place a registry of this
    /// process is read, so it is also the one place the test-only read counter is
    /// moved: a caller that reads it through [`Self::scope_facts`],
    /// [`Self::catalog_workspace`] or the pass itself is counted here.
    pub(super) async fn read_catalog(
            &self,
        ) -> Result<PersistedCatalog, catalog_readonly::CatalogReadError> {
        #[cfg(all(test, feature = "test-support", feature = "agent-runtime"))]
        self.catalog_reads.fetch_add(1, Ordering::SeqCst);
        catalog_readonly::read_persisted_catalog(&self.paths).await
    }

    /// The eligible persisted record of one workspace, without any anchor or
    /// control read.
    ///
    /// This is the catalogue half of [`Self::scope_lookup`] on its own: the
    /// admission, which continues into the anchor and the record, and the
    /// app-facing legacy preview, which is a read of the workspace's own Memory
    /// source and needs no scope at all, must name the same record with the same
    /// three refusals. Extracting it keeps that classification in one place.
    #[cfg_attr(
        not(feature = "agent-runtime"),
        allow(
            dead_code,
            reason = "consumed by the legacy preview, which requires agent-runtime"
        )
    )]
    pub(super) async fn catalog_workspace(
        &self,
        workspace_id: &str,
    ) -> Result<PersistedWorkspace, InitialEnableRefusal> {
        use InitialEnableRefusal as Refusal;
        use WorkspaceIntelligenceHostReason as Reason;

        let catalog = self
            .read_catalog()
            .await
            .map_err(|_| Refusal::Host(Reason::CatalogUnreadable))?;
        catalog_workspace_of(&catalog, workspace_id)
    }

    /// Reads the persisted registry once, as the host-wide fact of one call.
    ///
    /// The registry is the fact every scope of a batch shares, so a caller that
    /// resolves many workspaces reads it once and reuses that snapshot instead of
    /// paying one O(catalog) read per workspace. Its only refusal is the one
    /// [`Self::catalog_workspace`] already produced: an unreadable registry is
    /// [`WorkspaceIntelligenceHostReason::CatalogUnreadable`].
    ///
    /// The storage anchor is deliberately NOT read here. The admission decides the
    /// workspace first — its catalogue classification and its unrenderable-main-path
    /// check both refuse before the anchor matters — so reading the anchor up front
    /// would let a broken anchor document hide "this workspace is not in the
    /// catalogue" or "this record is unsupported". [`Self::anchor_of`] reads it on
    /// first use instead, once, and keeps the result for every scope of the same
    /// snapshot.
    pub(in crate::service::workspace_intelligence::host) async fn scope_facts(
        &self,
    ) -> Result<ScopeFacts, InitialEnableRefusal> {
        use InitialEnableRefusal as Refusal;
        use WorkspaceIntelligenceHostReason as Reason;

        let catalog = self
            .read_catalog()
            .await
            .map_err(|_| Refusal::Host(Reason::CatalogUnreadable))?;
        Ok(ScopeFacts::new(catalog))
    }

    /// The storage anchor of one snapshot, read on first use and then kept.
    ///
    /// The read happens at most once per [`ScopeFacts`], and its refusal is cached
    /// with it, so a batch of scopes resolves against one anchor read and answers the
    /// same `anchor_unreadable` refusal for each of them instead of re-reading a
    /// broken document per workspace. This is the one place a host reads the anchor
    /// for a scope, so it is also where the test-only read counter is moved.
    async fn anchor_of<'facts>(
        &self,
        facts: &'facts ScopeFacts,
    ) -> Result<&'facts HostAnchorState, InitialEnableRefusal> {
        let cached = facts
            .anchor
            .get_or_init(|| async {
                #[cfg(all(test, feature = "test-support", feature = "agent-runtime"))]
                self.anchor_reads.fetch_add(1, Ordering::SeqCst);
                HostAnchorStore::new(anchor_root(&self.paths))
                    .read_strict()
                    .await
                    .map_err(|_| {
                        InitialEnableRefusal::Host(
                            WorkspaceIntelligenceHostReason::AnchorUnreadable,
                        )
                    })
            })
            .await;
        match cached {
            Ok(anchor) => Ok(anchor),
            Err(refusal) => Err(*refusal),
        }
    }

    /// Resolves one workspace's scope against already-read host facts.
    ///
    /// This is everything [`Self::scope_lookup`] decides, in the same order: the
    /// persisted record of this workspace (with the three refusals
    /// [`Self::catalog_workspace`] applies), the unrenderable-main-path check, and
    /// then the anchor branch. The anchor is read here — through [`Self::anchor_of`],
    /// which reads it once per snapshot — so an unreadable anchor document is
    /// reported as [`WorkspaceIntelligenceHostReason::AnchorUnreadable`] only for a
    /// workspace this host could otherwise name. An absent anchor still refuses
    /// [`InitialEnableRefusal::AnchorChanged`] when this host holds a tenancy and
    /// [`WorkspaceIntelligenceHostReason::AnchorMissingWithRecords`] when the
    /// control root is not vacant; only a vacant root answers
    /// [`ScopeLookup::Unanchored`]. A present anchor must still match the attached
    /// tenancy, and the scope and the binding are still derived from it.
    pub(in crate::service::workspace_intelligence::host) async fn resolve_scope(
        &self,
        facts: &ScopeFacts,
        workspace_id: &str,
    ) -> Result<ScopeLookup, InitialEnableRefusal> {
        use InitialEnableRefusal as Refusal;
        use WorkspaceIntelligenceHostReason as Reason;

        let workspace = catalog_workspace_of(&facts.catalog, workspace_id)?;
        // The legacy reader projects an unrenderable main path as absent for
        // startup comparison. Do not use that lossy fact for a new binding.
        if workspace.worktree_is_main().is_some() && workspace.main_repo_path().is_none() {
            return Err(Refusal::UnrenderableWorktreeMainPath);
        }

        let host = match self.anchor_of(facts).await? {
            HostAnchorState::Absent => {
                if self.tenancy.get().is_some() {
                    return Err(Refusal::AnchorChanged);
                }
                if !control_directory_is_vacant(&self.paths).await {
                    return Err(Refusal::Host(Reason::AnchorMissingWithRecords));
                }
                return Ok(ScopeLookup::Unanchored(workspace));
            }
            HostAnchorState::Present(anchor) => {
                HostExecutionDomainKey::new(anchor.host_id(), LOCAL_EXECUTION_DOMAIN)
                    .expect("a validated anchor id is never blank")
            }
        };
        if self.tenancy.get().is_some_and(|tenancy| tenancy.host != host) {
            return Err(Refusal::AnchorChanged);
        }
        // Observing a valid anchor does not adopt it into the running host.
        let scope = WorkspaceControlScope::new(&host, workspace.id())
            .expect("an eligible workspace id is never blank");
        let binding = ExecutionBinding::observed(host.host_id(), &workspace);
        Ok(ScopeLookup::Anchored {
            host,
            scope,
            binding,
        })
    }

    /// Resolves the scope facts of one workspace, before any control record is
    /// read.
    ///
    /// The catalogue read, the anchor read, the tenancy comparison and every
    /// refusal are the admission's own, unchanged. The one caller that does not
    /// continue into the record comparison is the app-facing status projection,
    /// which must project an already-enabled record instead of refusing it. One
    /// read of each source is spent on this one workspace; a caller that resolves
    /// many workspaces shares a single snapshot instead, through
    /// [`Self::scope_facts`] and [`Self::resolve_scope`], which is exactly the pair
    /// this method composes.
    pub(super) async fn scope_lookup(
        &self,
        workspace_id: &str,
    ) -> Result<ScopeLookup, InitialEnableRefusal> {
        let facts = self.scope_facts().await?;
        self.resolve_scope(&facts, workspace_id).await
    }

    pub(super) async fn check_initial_enable_gate(&self) -> Result<(), InitialEnableRefusal> {
        let book = self.book.lock().await;
        if self.shutdown_requested()
            || matches!(
                book.state,
                WorkspaceIntelligenceHostState::Draining
                    | WorkspaceIntelligenceHostState::Stopped
            )
        {
            return Err(InitialEnableRefusal::Stopping);
        }
        // Bootstrap records the exhaustive profile gate in `fatal`. The only
        // exception is a supported host that started with no records: that
        // is exactly where first-enable preflight must be possible.
        match (book.state, book.fatal) {
            // A supported host that started with no records is exactly the
            // first-enable shape, so it may preflight.
            (
                WorkspaceIntelligenceHostState::Inactive,
                Some(WorkspaceIntelligenceHostReason::NoRecords),
            )
            | (_, None) => Ok(()),
            (_, Some(reason)) => Err(InitialEnableRefusal::Host(reason)),
        }
    }

    /// Re-admits one workspace against fresh persisted facts.
    ///
    /// The first half is [`Self::scope_lookup`]; the second reads the control
    /// record and holds it against the enable rules.
    pub(super) async fn observe_initial_enable(
        &self,
        workspace_id: &str,
    ) -> Result<InitialEnableAdmission, InitialEnableRefusal> {
        use InitialEnableRefusal as Refusal;
        use WorkspaceIntelligenceHostReason as Reason;

        let (scope, binding) = match self.scope_lookup(workspace_id).await? {
            ScopeLookup::Unanchored(workspace) => {
                return Ok(InitialEnableAdmission::NeedsAnchor { workspace });
            }
            ScopeLookup::Anchored { scope, binding, .. } => (scope, binding),
        };
        // `as_str` renders the storage key; it is not a borrow of the scope.
        let scope_key = scope.as_str();
        let record = self
            .control
            .read(&scope_key)
            .await
            .map_err(|error| match error {
                WorkspaceIntelligenceStoreError::UnsupportedSchemaVersion { .. } => {
                    Refusal::ControlSchemaUnsupported
                }
                _ => Refusal::Host(Reason::ControlUnreadable),
            })?;
        let control = match record {
            None => InitialEnableControl::Absent,
            Some(record) => {
                if record.enabled == Some(true) {
                    return Err(Refusal::AlreadyEnabled);
                }
                match host_binding::classify(record.policy.as_ref()) {
                    BindingState::Absent => {}
                    BindingState::Present(stored) if stored.matches(&binding) => {}
                    BindingState::Present(_) => {
                        return Err(Refusal::Host(Reason::BindingChanged))
                    }
                    BindingState::Malformed => {
                        return Err(Refusal::Host(Reason::BindingMalformed))
                    }
                    BindingState::UnsupportedSchema { .. } => {
                        return Err(Refusal::Host(Reason::BindingSchemaUnsupported));
                    }
                }
                if !ControlPolicyView::read(record.policy.as_ref()).diagnostics().is_empty() {
                    return Err(Refusal::ControlPolicyUnreadable);
                }
                InitialEnableControl::Disabled {
                    // The complete record, so a later observation can be compared
                    // whole instead of against the generation and policy alone.
                    record: InitialEnableRecordSnapshot {
                        schema_version: record.schema_version,
                        control_generation: record.control_generation,
                        enabled: record.enabled,
                        model_ref: record.model_ref,
                        policy: record.policy,
                        raw: record.raw,
                    },
                }
            }
        };
        Ok(InitialEnableAdmission::Anchored { scope, binding, control })
    }

    /// Registers one explicit preparation in the in-flight account.
    ///
    /// The registration happens under the same Book lock the drain transition
    /// is written under, so the two can never be observed in an order that lets
    /// a drain declare itself complete while this preparation still runs:
    /// either this call registered first and the drain loop observes it, or the
    /// drain happened first and this call refuses without any work. Nothing is
    /// held across later IO: the lock is released before this returns.
    pub(super) async fn begin_anchor_preparation(
        self: &Arc<Self>,
    ) -> Result<InFlight, InitialEnableRefusal> {
        let mut book = self.book.lock().await;
        if self.shutdown_requested()
            || matches!(
                book.state,
                WorkspaceIntelligenceHostState::Draining
                    | WorkspaceIntelligenceHostState::Stopped
            )
        {
            return Err(InitialEnableRefusal::Stopping);
        }
        // The map is swept where the next preparation starts, so a released
        // entry of an earlier attempt cannot accumulate across preparations.
        book.clear_released_initial_enable();
        Ok(InFlight::enter(Arc::clone(self)))
    }
}

#[cfg(all(test, feature = "test-support", feature = "agent-runtime"))]
impl HostCore {
    /// Registry reads this host performed.
    ///
    /// A fixture reads it around one `status()` call to prove that the call reads
    /// the persisted registry once for every scope it projects, and around a
    /// per-workspace projection to see the one read that projection spends.
    pub(super) fn catalog_reads_for_tests(&self) -> usize {
        self.catalog_reads.load(Ordering::SeqCst)
    }

    /// Anchor reads this host performed, counted like the accessor above.
    pub(super) fn anchor_reads_for_tests(&self) -> usize {
        self.anchor_reads.load(Ordering::SeqCst)
    }
}

/// The one classification of a persisted workspace id inside an already-read
/// catalogue.
///
/// Every caller that names a workspace — the admission, the app-facing status
/// projection and the legacy preview — must classify it with exactly the same three
/// refusals, so the eligible projection, the unsupported reason and "not in this
/// catalogue" stay one decision instead of one copy per caller.
fn catalog_workspace_of(
    catalog: &PersistedCatalog,
    workspace_id: &str,
) -> Result<PersistedWorkspace, InitialEnableRefusal> {
    use InitialEnableRefusal as Refusal;

    match catalog.entries().iter().find(|(id, _)| id == workspace_id) {
        Some((_, PersistedCatalogEntry::Eligible(workspace))) => Ok(workspace.clone()),
        Some((_, PersistedCatalogEntry::Unsupported(reason))) => {
            Err(Refusal::UnsupportedScope(unscoped_unsupported(*reason)))
        }
        None => Err(Refusal::WorkspaceNotFound),
    }
}

impl Book {
    /// After a timeout the host stays `Draining`. It is never promoted to
    /// `Stopped` and never claims that in-flight work ended.
    pub(super) fn settle_state_after_timeout(&mut self) {
        self.state = WorkspaceIntelligenceHostState::Draining;
    }

    /// Clears the one recoverable startup latch.
    ///
    /// A supported host that started with a vacant control root and no anchor is
    /// `Inactive` with a `NoRecords` fatal. Once an anchor is prepared that
    /// latch no longer describes the host, so it is cleared and the state is
    /// re-derived. Any other fatal reason is not recoverable by preparing an
    /// anchor (an unsupported profile, an unreadable anchor, foreign control
    /// records) and stays exactly as it is.
    pub(super) fn clear_recoverable_no_records(&mut self) {
        if self.state == WorkspaceIntelligenceHostState::Inactive
            && self.fatal == Some(WorkspaceIntelligenceHostReason::NoRecords)
        {
            self.fatal = None;
            self.settle();
        }
    }

    /// Drops the queued entries whose reservation was already released.
    ///
    /// The map is a registry of live preparations, so an entry without a lease
    /// carries no state at all and keeping it would only grow the map. It is swept
    /// on the next preparation and on shutdown, which are the only two places a
    /// released entry can be observed; a live entry is always kept.
    pub(super) fn clear_released_initial_enable(&mut self) {
        self.initial_enable.retain(|_, slot| slot.is_live());
    }

    /// Takes every queued reservation out of the map, leaving it empty.
    ///
    /// Called under the drain book lock, so a preparation that wants to publish in
    /// the same critical section can never be taken: it sees the closed state first
    /// and refuses. The caller releases the leases outside the lock.
    pub(super) fn take_initial_enable_pending(&mut self) -> Vec<Arc<InitialEnablePendingSlot>> {
        std::mem::take(&mut self.initial_enable)
            .into_values()
            .collect()
    }
}
