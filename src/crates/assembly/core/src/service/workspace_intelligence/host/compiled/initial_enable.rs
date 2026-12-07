//! Initial-enable admission, queued tenure and the crate-internal preparation.
//!
//! This module carries the whole first-enable lifecycle of one scope: the read-only
//! admission observation and its typed refusals, the queued reservation a complete
//! preparation publishes, the app-facing OFF mutation, and the preparation,
//! cancellation and confirmation entry points on the host handle. Nothing here
//! enables anything by itself; the enable ordering and the residue a refusal may
//! leave are documented on the module that owns the handle.

use std::sync::atomic::Ordering;
use std::sync::Arc;

use log::{info, warn};
use openbitfun_services_core::workspace_intelligence_claim::{
    InitialEnableAttempt, InitialEnableExpectation, InitialEnableRefusal as ReservationRefusal,
    InitialEnableReservation,
};
use openbitfun_services_core::workspace_intelligence_host_anchor::{
    HostAnchorEnsure, HostAnchorError, HostAnchorState, HostAnchorStore,
};
#[cfg(feature = "agent-runtime")]
use openbitfun_services_core::workspace_intelligence_store::{
    ControlFieldUpdate, ControlGenerationExpectation, WorkspaceIntelligenceControlPatch,
};

use crate::service::workspace_intelligence::catalog_readonly::PersistedWorkspace;
#[cfg(feature = "agent-runtime")]
use crate::service::workspace_intelligence::confirm::{self, ConfirmOutcome, ConfirmRefusal};
use crate::service::workspace_intelligence::control::{
    ControlAuthority, ControlError, ControlMutation, ControlMutationOutcome,
    WorkspaceIntelligenceControl,
};
#[cfg(feature = "agent-runtime")]
use crate::service::workspace_intelligence::host_binding;
use crate::service::workspace_intelligence::host_binding::{
    ExecutionBinding, LOCAL_EXECUTION_DOMAIN,
};
#[cfg(feature = "agent-runtime")]
use crate::service::workspace_intelligence::legacy_preview;
#[cfg(feature = "agent-runtime")]
use crate::service::workspace_intelligence::migration::{
    decode_migration, encode_migration, is_stale, validate_migration, MigrationDecision,
};
#[cfg(feature = "agent-runtime")]
use crate::service::workspace_intelligence::scoped_read_io::acquire_legacy_anchor_bootstrap;
use crate::service::workspace_intelligence::scope::{
    HostExecutionDomainKey, WorkspaceControlScope,
};
use crate::service::workspace_intelligence::status_readout::{
    read_persisted_cursor, ScopeStatusReadout,
};

use super::super::{
    WorkspaceIntelligenceHostReason, WorkspaceIntelligenceHostState,
    WorkspaceIntelligenceHostUnsupportedScope,
};
#[cfg(feature = "agent-runtime")]
use super::support::{confirm_refusal_of, control_error_code, promoted_generation};
use super::support::{
    anchor_error_code, anchor_root, binding_describes, expected_scope, load_model_library,
    mutation_error_code, observe_status_with_model_name, redacted_marker, reserve_error_code,
    resolution_not_consulted, status_delivery, StatusModelLibrary,
};
use super::tenure::{HostCore, InFlight, ScopeFacts, ScopeLookup, Tenancy};
use super::WorkspaceIntelligenceHost;
#[cfg(test)]
use super::HostPause;

/// One read-only observation for the future confirmed preparation owner.
/// No `Debug`: the observations carry private identity, paths and raw policy.
pub(in crate::service::workspace_intelligence::host) enum InitialEnableAdmission {
    NeedsAnchor {
        workspace: PersistedWorkspace,
    },
    Anchored {
        scope: WorkspaceControlScope,
        binding: ExecutionBinding,
        control: InitialEnableControl,
    },
}

/// One complete `Disabled` observation of a scope's persisted control record.
///
/// Every modelled field plus the complete decoded document, so two observations
/// are equivalent only when the whole record is. `PartialEq` is what the complete
/// preparation compares: the generation and the raw policy alone would let a
/// same-generation edit to the schema version, the model reference or any unknown
/// key pass as "the same record". No `Debug`: this carries private storage
/// content verbatim.
#[derive(PartialEq)]
pub(in crate::service::workspace_intelligence::host) struct InitialEnableRecordSnapshot {
    pub(super) schema_version: Option<u32>,
    pub(super) control_generation: u64,
    pub(super) enabled: Option<bool>,
    pub(super) model_ref: Option<String>,
    pub(super) policy: Option<serde_json::Value>,
    pub(super) raw: serde_json::Value,
}

#[cfg(test)]
impl InitialEnableRecordSnapshot {
    /// Generation and whole raw policy of one observed snapshot, for fixtures
    /// that assert what a preflight observation read.
    pub(in crate::service::workspace_intelligence::host) fn generation_and_policy_for_tests(
        &self,
    ) -> (u64, Option<&serde_json::Value>) {
        (self.control_generation, self.policy.as_ref())
    }
}

#[derive(PartialEq)]
pub(in crate::service::workspace_intelligence::host) enum InitialEnableControl {
    /// No record was observed for this scope.
    Absent,
    /// One record was observed and it does not read as enabled.
    Disabled {
        record: InitialEnableRecordSnapshot,
    },
}

impl InitialEnableAdmission {
    /// Persisted workspace id of the admitted target.
    ///
    /// The candidate carries the workspace the future confirm owner selected
    /// from this host's own persisted catalog; no caller supplies a namespace,
    /// a host id or an anchor value here.
    pub(super) fn workspace_id(&self) -> &str {
        match self {
            Self::NeedsAnchor { workspace } => workspace.id(),
            Self::Anchored { binding, .. } => binding.workspace_id(),
        }
    }
}

/// Only typed reasons leave the admission check or the preparation of one
/// admitted candidate, never the underlying errors.
///
/// What every variant refuses is the write this module must not take: none of them
/// writes a control record, an ON record or a cognition partition. None of them
/// promises a byte-identical anchor root either. The guarded mint of the anchor
/// step may have created that root, an inert lock inside it, or a complete and
/// valid anchor before a later step refused, and those are the documented residue
/// a refusal is allowed to leave.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InitialEnableRefusal {
    Stopping,
    Host(WorkspaceIntelligenceHostReason),
    WorkspaceNotFound,
    UnsupportedScope(WorkspaceIntelligenceHostUnsupportedScope),
    UnrenderableWorktreeMainPath,
    AnchorChanged,
    AlreadyEnabled,
    ControlSchemaUnsupported,
    ControlPolicyUnreadable,
    /// The guarded anchor step, or the host-owned task running it, did not
    /// complete. The underlying error never leaves this module: only its
    /// stable code is logged.
    AnchorPreparationFailed,
    /// The guarded anchor mint found this namespace's control root already
    /// occupied, which is exactly the forbidden order: a reservation reached the
    /// namespace before the anchor that must precede it. No control record was
    /// written; the anchor root of the refused mint is what remains.
    AnchorNamespaceBusy,
    /// Another owner (or another preparation of this host) already holds the
    /// scope's owner lease. A typed busy refusal, not a queue: no control record
    /// was written, no worker was started and no retry is scheduled. An anchor the
    /// anchor step adopted or minted is unaffected by this refusal.
    ReserveBusy,
    /// The reservation's own guarded comparison refused; only the services-side
    /// typed refusal crosses this boundary, never a path or a payload.
    ReserveRefused(ReservationRefusal),
    /// The reservation attempt failed before any decision was taken (lease or
    /// control IO). Only its stable code is logged.
    ReserveFailed,
    /// The record, or the binding for the admitted target, is no longer the one
    /// this preparation observed and reserved against. Refused without writing a
    /// control record; the anchor of the admitted target is not touched either.
    ControlChanged,
    /// The caller stopped waiting for this preparation before it published. The
    /// reservation was released and nothing was published.
    Abandoned,
}

/// The admitted facts one complete preparation must still bind after every await
/// it takes.
///
/// The admission value itself is deliberately not `Clone` and is moved into the
/// anchor step, so the target it was admitted for is captured here before that
/// step: the re-verification after a possibly long anchor wait must compare
/// against the facts this preparation started from, not against a second read of
/// whatever is live afterwards. No `Debug`: it holds private identity and paths.
#[derive(Clone, PartialEq)]
enum AdmittedTarget {
    /// Admitted before any anchor existed: the fresh observation must carry an
    /// anchor whose binding describes exactly these workspace facts.
    NeedsAnchor(PersistedWorkspace),
    /// Admitted against this anchor: the fresh observation must describe the same
    /// scope and the same binding.
    Anchored {
        scope: String,
        binding: ExecutionBinding,
    },
}

impl AdmittedTarget {
    /// Captures the admitted facts before the candidate is moved into the anchor
    /// step.
    fn capture(admitted: &InitialEnableAdmission) -> Self {
        match admitted {
            InitialEnableAdmission::NeedsAnchor { workspace } => {
                Self::NeedsAnchor(workspace.clone())
            }
            InitialEnableAdmission::Anchored { scope, binding, .. } => Self::Anchored {
                scope: scope.as_str(),
                binding: binding.clone(),
            },
        }
    }

    /// True when one fresh observation still binds exactly this target.
    ///
    /// Never looser than the `(NeedsAnchor, Anchored)` rule of the anchor step: an
    /// observation without a binding anchor refuses, a different scope refuses,
    /// and the binding must equal the admitted facts field by field.
    fn holds(&self, observed: &InitialEnableAdmission) -> bool {
        match (self, observed) {
            (Self::NeedsAnchor(workspace), InitialEnableAdmission::Anchored { binding, .. }) => {
                binding_describes(binding, workspace)
            }
            (
                Self::Anchored { scope, binding },
                InitialEnableAdmission::Anchored {
                    scope: fresh_scope,
                    binding: fresh_binding,
                    ..
                },
            ) => fresh_scope.as_str() == scope.as_str() && fresh_binding.matches(binding),
            // A target admitted with an anchor cannot lose it, and a target
            // admitted without one must have gained exactly one by now: an
            // observation without a binding anchor is never this target.
            _ => false,
        }
    }
}

/// What one app-facing OFF mutation of a scope produced.
///
/// Every variant is a decision about the record, never a message: a caller can log
/// or render it without exposing a path, a scope or a stored payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ScopeDisableOutcome {
    /// No control record exists for the scope, so there is nothing to disable.
    RecordMissing,
    /// The record exists, but at a generation other than the one the caller
    /// expected. Nothing was written.
    StaleGeneration,
    /// The record exists but cannot be read, so nothing was written. Carries the
    /// stable store fault.
    Unreadable {
        /// Stable fault code of the unreadable record.
        fault: &'static str,
    },
    /// The switch was stored off and the generation advanced by one.
    Disabled {
        /// Generation of the record after the write.
        generation: u64,
    },
    /// The record already read off at the expected generation, so nothing was
    /// written.
    AlreadyDisabled {
        /// Generation of the record that already read off.
        generation: u64,
    },
    /// The store refused the write for another reason. Carries its stable code.
    Failed {
        /// Stable control error code.
        code: &'static str,
    },
}

/// Queued tenure of one prepared initial enable.
///
/// The permit is a queued slot handle, not a grant: it is non-`Clone`,
/// non-serializable, not `Debug` and not an `OriginTicket`, it exposes nothing and
/// it authorizes nothing. Dropping it revokes the queued reservation
/// synchronously; holding it changes no status and starts no work. The weak
/// reference is deliberate: a permit can never keep the host or the lease alive
/// past the host's own publication decision.
pub(in crate::service::workspace_intelligence::host) struct InitialEnablePending {
    slot: std::sync::Weak<InitialEnablePendingSlot>,
}

impl InitialEnablePending {
    /// True while the queued reservation of this permit is still held.
    #[cfg(test)]
    pub(in crate::service::workspace_intelligence::host) fn is_live_for_tests(&self) -> bool {
        self.slot.upgrade().is_some_and(|slot| slot.is_live())
    }

    /// Hands the queued tenure over to the book and makes this handle inert.
    ///
    /// After this call the handle no longer refers to the slot, so its `Drop`
    /// releases nothing; the book owns the reservation from here on and releases
    /// it through the confirmation, the cancellation or the drain. This replaces
    /// a `mem::forget`, which kept the whole handle allocation alive for the
    /// process lifetime once per queued preparation.
    pub(super) fn disarm(mut self) {
        self.slot = std::sync::Weak::new();
    }
}

impl Drop for InitialEnablePending {
    /// Releases the queued tenure immediately, so a dropped permit cannot leave
    /// an owner lease behind until some later sweep.
    fn drop(&mut self) {
        if let Some(slot) = self.slot.upgrade() {
            // A drop cannot report anything: whether this permit or a decider
            // released the reservation first does not matter here.
            let _ = slot.revoke();
        }
    }
}

/// One queued reservation under the book lock.
///
/// The reservation is taken with a plain `std` mutex, so revoking it from a drop
/// or from the drain path is synchronous and never needs an await. A poisoned
/// mutex is not a reason to leak a lease: the state is read with the poison
/// ignored and the reservation is still released.
pub(super) struct InitialEnablePendingSlot {
    /// The host whose in-flight account covers the physical release of this slot.
    ///
    /// Weak on purpose: the slot lives in that host's own book, so a strong handle
    /// here would be a reference cycle, and a slot whose host is gone has nothing
    /// left to account for.
    core: std::sync::Weak<HostCore>,
    state: std::sync::Mutex<InitialEnablePendingState>,
}

struct InitialEnablePendingState {
    reservation: Option<InitialEnableReservation>,
    /// What this preparation observed and reserved against.
    ///
    /// A confirmation compares a fresh complete observation against exactly this
    /// one, never only against the generation-plus-policy projection the
    /// reservation itself carries, which is why the whole record is kept. It
    /// crosses no boundary, authorizes nothing by itself and is dropped with the
    /// slot.
    ///
    /// A build without `agent-runtime` has no confirmation to compare it with, so
    /// there it is carried and never read.
    #[cfg_attr(
        not(feature = "agent-runtime"),
        allow(
            dead_code,
            reason = "consumed by the confirmation, which requires agent-runtime"
        )
    )]
    observed: Option<InitialEnableObservation>,
}

/// The facts one queued preparation closed against.
///
/// Deliberately not `Debug`: the target holds private identity and paths, and the
/// control value holds the raw persisted document.
#[cfg_attr(
    not(feature = "agent-runtime"),
    allow(
        dead_code,
        reason = "consumed by the confirmation, which requires agent-runtime"
    )
)]
struct InitialEnableObservation {
    target: AdmittedTarget,
    control: InitialEnableControl,
}

impl InitialEnablePendingSlot {
    fn new(
        reservation: InitialEnableReservation,
        core: &Arc<HostCore>,
        observation: InitialEnableObservation,
    ) -> Self {
        Self {
            core: Arc::downgrade(core),
            state: std::sync::Mutex::new(InitialEnablePendingState {
                reservation: Some(reservation),
                observed: Some(observation),
            }),
        }
    }

    fn state(&self) -> std::sync::MutexGuard<'_, InitialEnablePendingState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Takes the reservation, if any, out of this slot.
    ///
    /// The caller drops it outside the slot mutex, because releasing a lease is
    /// blocking IO. A revoked slot never holds one again. The drain registers
    /// the physical release in the same Book critical section as this take;
    /// `revoke` instead registers it before the take under the slot mutex.
    pub(super) fn take_reservation(&self) -> Option<InitialEnableReservation> {
        self.state().reservation.take()
    }

    /// Takes the reservation and the observation this preparation closed against,
    /// in one hold of the slot mutex.
    ///
    /// Both halves leave together or neither does: the confirmation must never pair
    /// a reservation with somebody else's observation, and two confirmations of
    /// the same scope race on this one critical section, so exactly one of them
    /// walks away with a complete pair and the other reads `None` and refuses
    /// without any IO. A revoked slot hands out nothing. The observation owns no
    /// resource: dropping it releases nothing.
    ///
    /// Gated like its only caller: a build without `agent-runtime` never confirms.
    #[cfg(feature = "agent-runtime")]
    fn take_confirmation(
        &self,
    ) -> Option<(InitialEnableReservation, InitialEnableObservation)> {
        let mut state = self.state();
        match (state.reservation.take(), state.observed.take()) {
            (Some(reservation), Some(observed)) => Some((reservation, observed)),
            // A slot holding one half only is not a state any producer writes.
            // The half that was taken is put back, so the ordinary revoke and
            // drain paths release it; the confirmation refuses.
            (reservation, observed) => {
                state.reservation = reservation;
                state.observed = observed;
                None
            }
        }
    }

    /// Enters this host's in-flight account for one physical release.
    ///
    /// Called while this slot's mutex is held and strictly before the reservation
    /// leaves it, so a drain can never observe "the queue is empty" without also
    /// observing the release it still owes: it either reads the account before the
    /// take, when nothing has been released yet, or after it, when the count stays
    /// up until the lease itself is gone. A slot whose host is already gone
    /// accounts for nothing.
    ///
    /// [`Self::revoke`] is one caller; [`TakenReservation::drop`] is the other. The
    /// latter holds the guard without this slot's mutex, because the guard it needs
    /// is taken at the take site and not at the release site: the confirmation's own
    /// `_in_flight` covers the whole call, so the count stays up for the entire time
    /// between the take and the physical release as well.
    fn release_guard(&self) -> Option<InFlight> {
        Some(InFlight::enter(self.core.upgrade()?))
    }

    /// Releases the queued reservation, if this slot still holds one.
    ///
    /// The account is entered under the slot mutex and before the take, and it is
    /// left only after the lease was physically dropped. Dropping a lease is
    /// blocking IO, so it happens outside the mutex.
    ///
    /// Answers whether this call is the one that took the reservation, which is the
    /// only answer a caller can trust: an `is_live` probe followed by a `revoke` can
    /// race a confirmation that takes the reservation in between, and that caller
    /// must not report a release it did not perform.
    fn revoke(&self) -> bool {
        let (guard, reservation) = {
            let mut state = self.state();
            let guard = state
                .reservation
                .is_some()
                .then(|| self.release_guard())
                .flatten();
            (guard, state.reservation.take())
        };
        let Some(reservation) = reservation else {
            return false;
        };
        #[cfg(test)]
        if let Some(pause) = self.release_pause() {
            // Test-only: the lease is out of its slot and not yet dropped.
            pause.wait_blocking();
        }
        drop(reservation);
        drop(guard);
        true
    }

    /// True while this slot still holds a reservation.
    pub(super) fn is_live(&self) -> bool {
        self.state().reservation.is_some()
    }

    /// Test-only release window of this slot, keyed by the host's own user root.
    #[cfg(test)]
    fn release_pause(&self) -> Option<HostPause> {
        let core = self.core.upgrade()?;
        super::super::pauses::for_user_root_of(
            core.paths.as_ref(),
            super::super::pauses::PausePoint::InitialEnableRelease,
        )
    }
}

/// Marks one preparation abandoned when its caller stops awaiting it.
///
/// The flag is what keeps a dropped caller from leaving a published preparation
/// behind: the work itself is host-owned and keeps running, and its publication
/// gate refuses once this is set. Nothing is cancelled by it, so the reservation
/// is released by the task itself, outside the book lock.
struct AbandonOnDrop(Arc<std::sync::atomic::AtomicBool>);

impl Drop for AbandonOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

/// Releases a reservation that was taken out of its slot but not consumed.
///
/// Every early return after [`InitialEnablePendingSlot::take_reservation`] must
/// put the lease back on the release path, and a caller that stops awaiting the
/// confirmation must too: this guard makes "taken" and "released" one decision,
/// so no refusal and no cancellation can leave tenure behind. A consumed
/// reservation leaves `None` here, because the promotion owns it from then on
/// and drops the lease itself.
///
/// The release is accounted exactly like [`InitialEnablePendingSlot::revoke`]:
/// the in-flight count is entered before the lease is physically dropped, so a
/// drain never observes an empty queue with a lease still open.
///
/// The observation the preparation closed against travels with the guard, so a
/// cancellation drops it together with the tenure. It owns no resource, so
/// dropping it is not part of the release path; it is carried only because both
/// halves were taken out of the same slot.
#[cfg(feature = "agent-runtime")]
struct TakenReservation {
    slot: Arc<InitialEnablePendingSlot>,
    reservation: Option<InitialEnableReservation>,
    observed: Option<InitialEnableObservation>,
}

#[cfg(feature = "agent-runtime")]
impl Drop for TakenReservation {
    fn drop(&mut self) {
        let Some(reservation) = self.reservation.take() else {
            return;
        };
        let guard = self.slot.release_guard();
        drop(reservation);
        drop(guard);
    }
}

impl WorkspaceIntelligenceHost {
    /// Preflight for the sole confirmed initial-enable preparation owner.
    /// This does not mint, adopt, reserve or authorize anything. Preparation
    /// must revalidate the live facts and stop state at its own commit gate.
    pub(in crate::service::workspace_intelligence::host) async fn initial_enable_admission(
        &self,
        workspace_id: &str,
    ) -> Result<InitialEnableAdmission, InitialEnableRefusal> {
        self.core.check_initial_enable_gate().await?;
        let observed = self.core.observe_initial_enable(workspace_id).await;
        #[cfg(test)]
        if let Some(pause) = super::super::pauses::for_user_root_of(
            &self.core.paths,
            super::super::pauses::PausePoint::AfterInitialEnableObservation,
        ) {
            pause.wait().await;
        }
        self.core.check_initial_enable_gate().await?;
        observed
    }

    /// Explicit anchor preparation for one admitted initial-enable candidate.
    ///
    /// This is the crate-internal preparation path of the future sole confirmed
    /// enable owner; it has no app-facing caller and no command. It accepts only
    /// the candidate the host's own admission produced, and no namespace, host
    /// id or anchor value ever comes from a caller. The candidate is revalidated
    /// against fresh persisted facts, the anchor is minted only through the
    /// guarded `ensure_for_initial_enable` over this host's own `PathManager`
    /// roots (or adopted when the fresh facts already bind one), and the result
    /// is attached to this host exactly once. It writes no control record, takes
    /// no lease, opens no cognition partition, starts no standby worker,
    /// schedules no background wake-up and never enables a scope. The enable
    /// order is fixed: anchor, then lease/claim, then the governed enable under
    /// the same guard as its claim; this entry point never writes an ON record.
    pub(in crate::service::workspace_intelligence::host) async fn prepare_initial_enable_anchor(
        &self,
        admitted: InitialEnableAdmission,
    ) -> Result<(), InitialEnableRefusal> {
        // The preparation is owned by the host, not by the caller's future:
        // dropping the caller loses only the result, while the in-flight account
        // and the guarded step keep running to completion. A drain therefore
        // cannot declare itself complete while that work is still outstanding.
        let host = self.clone();
        let job = tokio::spawn(async move {
            host.run_initial_enable_anchor_preparation(admitted).await
        });
        match job.await {
            Ok(result) => result,
            Err(_) => Err(InitialEnableRefusal::AnchorPreparationFailed),
        }
    }

    async fn run_initial_enable_anchor_preparation(
        &self,
        admitted: InitialEnableAdmission,
    ) -> Result<(), InitialEnableRefusal> {
        use InitialEnableAdmission as Admission;
        use InitialEnableRefusal as Refusal;
        use WorkspaceIntelligenceHostReason as Reason;

        // In flight from the same Book lock the drain transition is written
        // under: either this registration happens first and the drain observes
        // it, or the drain happened first and this refuses before any IO.
        let _in_flight = self.core.begin_anchor_preparation().await?;

        #[cfg(test)]
        if let Some(pause) = super::super::pauses::for_user_root_of(
            &self.core.paths,
            super::super::pauses::PausePoint::PreparingAnchor,
        ) {
            pause.wait().await;
        }

        // Fresh authority: the candidate only selects the target workspace. The
        // anchor, the persisted registry and the control facts are re-read, and
        // the admission gate re-checks the stop state.
        let workspace_id = admitted.workspace_id().to_owned();
        let fresh = self.initial_enable_admission(&workspace_id).await?;

        // One durable step: adopt the anchor those live facts bind, or mint
        // through the guarded owner when they still prove the anchor absent and
        // the control root vacant. Every mismatch refuses; nothing here can
        // rebind a host that already holds an anchor or replace a stored one.
        let expected_host_id = match (&admitted, &fresh) {
            (
                Admission::NeedsAnchor {
                    workspace: admitted_workspace,
                },
                Admission::NeedsAnchor {
                    workspace: fresh_workspace,
                },
            ) => {
                if admitted_workspace != fresh_workspace {
                    return Err(Refusal::AnchorChanged);
                }
                // A cheap non-authoritative stop check: the authoritative one
                // is the Book critical section below, which also covers a
                // durable step that already ran before the drain started.
                if self.core.shutdown_requested() {
                    return Err(Refusal::Stopping);
                }
                #[cfg(test)]
                if let Some(pause) = super::super::pauses::for_user_root_of(
                    &self.core.paths,
                    super::super::pauses::PausePoint::BeforeGuardedMint,
                ) {
                    pause.wait().await;
                }
                let store = HostAnchorStore::new(anchor_root(&self.core.paths));
                let outcome = store
                    .ensure_for_initial_enable(
                        &self.core.paths.workspace_intelligence_control_dir(),
                    )
                    .await
                    .map_err(|error| {
                        warn!(
                            "Workspace intelligence host could not prepare its storage anchor: code={}",
                            anchor_error_code(&error)
                        );
                        if matches!(error, HostAnchorError::InitialEnableControlOccupied) {
                            // A writer — typically an initial-enable reservation —
                            // reached this namespace's control root between the
                            // observation and the guarded mint. The order is anchor
                            // first, always: this refuses without creating anything.
                            Refusal::AnchorNamespaceBusy
                        } else {
                            Refusal::AnchorPreparationFailed
                        }
                    })?;
                match outcome {
                    // The guarded step minted this document under its own guard
                    // after proving this namespace's control root vacant inside
                    // that critical section, so the identity is this host's own
                    // and no foreign facts can be attached to it here.
                    HostAnchorEnsure::Created(anchor) => anchor.host_id().to_owned(),
                    // An anchor appeared between the fresh read above and the
                    // guarded step. Adopting it is never looser than the
                    // `(NeedsAnchor, Anchored)` arm: a second, new admission
                    // observation must bind exactly this anchor identity and
                    // exactly the admitted workspace facts (root, kind, worktree
                    // parentage, main-repo ownership and id), with the scope
                    // derived from that host id and that workspace id. Anything
                    // else is a stale candidate or a namespace this host did not
                    // observe, and is refused without a write.
                    HostAnchorEnsure::Existing(anchor) => {
                        let recheck = self.initial_enable_admission(&workspace_id).await?;
                        let Admission::Anchored {
                            scope: recheck_scope,
                            binding: recheck_binding,
                            ..
                        } = recheck
                        else {
                            return Err(Refusal::AnchorChanged);
                        };
                        let scope = expected_scope(anchor.host_id(), admitted_workspace.id())
                            .ok_or(Refusal::AnchorChanged)?;
                        if recheck_binding.host_id() != anchor.host_id()
                            || recheck_scope.as_str() != scope.as_str()
                            || !binding_describes(&recheck_binding, admitted_workspace)
                        {
                            return Err(Refusal::AnchorChanged);
                        }
                        anchor.host_id().to_owned()
                    }
                }
            }
            (
                Admission::NeedsAnchor { workspace },
                Admission::Anchored { binding, .. },
            ) => {
                // An anchor appeared between the admission and this preparation.
                // It is adopted only because the fresh facts bind exactly this
                // workspace under it; nothing is minted over it.
                if !binding_describes(binding, workspace) {
                    return Err(Refusal::AnchorChanged);
                }
                binding.host_id().to_owned()
            }
            (
                Admission::Anchored { scope, binding, .. },
                Admission::Anchored {
                    scope: fresh_scope,
                    binding: fresh_binding,
                    ..
                },
            ) => {
                // Both observations must describe the same anchor and the same
                // workspace facts, or the candidate is stale and is refused.
                if fresh_scope != scope || !fresh_binding.matches(binding) {
                    return Err(Refusal::AnchorChanged);
                }
                fresh_binding.host_id().to_owned()
            }
            (Admission::Anchored { .. }, Admission::NeedsAnchor { .. }) => {
                // The anchor this candidate was admitted against is gone; this
                // host never mints a replacement for an observation that
                // expected one, and never rebinds.
                return Err(Refusal::AnchorChanged);
            }
        };

        #[cfg(test)]
        if let Some(pause) = super::super::pauses::for_user_root_of(
            &self.core.paths,
            super::super::pauses::PausePoint::BeforeAnchorAdoption,
        ) {
            pause.wait().await;
        }

        // The anchor is verified strictly one last time, so only a document that
        // is present and identical in identity to the guarded outcome is
        // adopted. A corrupt, replaced or deleted document refuses here and is
        // never repaired or re-minted.
        let anchor = HostAnchorStore::new(anchor_root(&self.core.paths))
            .read_strict()
            .await
            .map_err(|error| {
                warn!(
                    "Workspace intelligence host could not verify its storage anchor before adoption: code={}",
                    anchor_error_code(&error)
                );
                Refusal::Host(Reason::AnchorUnreadable)
            })?;
        let verified = matches!(
            &anchor,
            HostAnchorState::Present(anchor) if anchor.host_id() == expected_host_id.as_str()
        );
        if !verified {
            return Err(Refusal::AnchorChanged);
        }

        // Adoption publication, in the same critical section as the drain
        // transition: the stop state is read under the book lock and the tenancy
        // is attached under it, so a drain that started first always wins and a
        // preparation that started first always leaves the drain something to
        // wait for. No IO runs while the lock is held.
        let mut book = self.core.book.lock().await;
        if self.core.shutdown_requested()
            || matches!(
                book.state,
                WorkspaceIntelligenceHostState::Draining
                    | WorkspaceIntelligenceHostState::Stopped
            )
        {
            return Err(Refusal::Stopping);
        }
        let host = HostExecutionDomainKey::new(&expected_host_id, LOCAL_EXECUTION_DOMAIN)
            .expect("a validated anchor id is never blank");
        match self.core.tenancy.get() {
            // A different anchor never replaces the one this host already
            // adopted: that is a rebind and is refused.
            Some(existing) if existing.host != host => return Err(Refusal::AnchorChanged),
            // The same anchor is already attached: reuse, identity stable.
            Some(_) => {}
            None => {
                let _ = self.core.tenancy.set(Tenancy {
                    marker: redacted_marker(&expected_host_id),
                    host,
                });
            }
        }
        // Only the recoverable startup latch is cleared. An unsupported
        // profile, an unreadable anchor or a foreign control root is not
        // recovered by preparing an anchor and stays exactly as it is.
        book.clear_recoverable_no_records();
        info!(
            "Workspace intelligence host adopted its storage anchor: marker={}",
            redacted_marker(&expected_host_id)
        );
        Ok(())
    }

    /// One complete preparation of one workspace for the future sole confirmed
    /// first enable.
    ///
    /// This is the crate-internal entry point of that future owner; it has no
    /// app-facing caller, no command and no registry row, and the public surface
    /// stays `bootstrap`, `status()` and `shutdown()`. The only thing a caller
    /// supplies is the id of a workspace in THIS host's own persisted catalog: no
    /// path, no scope key, no host id and no anchor value can be handed in, and
    /// nothing in the identity, the scope or the anchor is ever taken from the
    /// caller. The fixed order is anchor, then reservation, then publication; see
    /// the module documentation for each step and what it re-reads.
    ///
    /// The returned permit is a queued tenure, not a grant: it proves only that
    /// this one scope is prepared, it authorizes no write, and a later consume
    /// must re-admit the workspace and re-check its authority under the lease.
    pub(in crate::service::workspace_intelligence::host) async fn prepare_initial_enable(
        &self,
        workspace_id: &str,
    ) -> Result<InitialEnablePending, InitialEnableRefusal> {
        // Host-owned, exactly like the anchor step: dropping this future marks the
        // preparation abandoned and loses only the result, while the guarded work
        // keeps running and stays counted until its reservation is released or
        // published. A drain therefore cannot declare itself complete while this
        // is still outstanding.
        let host = self.clone();
        let workspace = workspace_id.to_owned();
        let abandoned = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = Arc::clone(&abandoned);
        let job = tokio::spawn(async move {
            host.run_initial_enable_preparation(workspace, flag).await
        });
        let _abandon_on_drop = AbandonOnDrop(abandoned);
        match job.await {
            Ok(result) => result,
            Err(_) => Err(InitialEnableRefusal::AnchorPreparationFailed),
        }
    }

    /// Queues one preparation and leaves its permit with this host's book.
    ///
    /// The permit is deliberately not handed back: the book already holds the
    /// slot, and the handle is disarmed here (its weak reference is taken out) so
    /// dropping this call cannot revoke the reservation it just queued. The queued tenure is therefore
    /// released by the matching confirmation, which consumes it, by
    /// [`Self::cancel_initial_enable`], or by the drain, and a released slot is
    /// swept when the next preparation of the same scope starts. Nothing here
    /// expires it: a build that can leave a queue behind needs the timeout sweep of
    /// the surface slice.
    pub(crate) async fn prepare_initial_enable_queued(
        &self,
        workspace_id: &str,
    ) -> Result<(), InitialEnableRefusal> {
        let pending = self.prepare_initial_enable(workspace_id).await?;
        pending.disarm();
        Ok(())
    }

    /// Revokes the queued preparation of one workspace.
    ///
    /// Returns `true` when a live queued tenure existed and this call released it.
    /// The enable state is deliberately not consulted: a cancellation must work
    /// whatever another writer stored meanwhile. A workspace this host cannot name
    /// a scope for — not in the catalogue, no anchor yet — has nothing queued and
    /// answers `false`.
    pub(crate) async fn cancel_initial_enable(&self, workspace_id: &str) -> bool {
        let Ok(ScopeLookup::Anchored { scope, .. }) =
            self.core.scope_lookup(workspace_id).await
        else {
            return false;
        };
        let scope_key = scope.as_str();
        let queued = {
            let mut book = self.core.book.lock().await;
            book.clear_released_initial_enable();
            book.initial_enable.get(&scope_key).cloned()
        };
        let Some(slot) = queued else {
            return false;
        };
        // Released outside the book lock: dropping a lease is blocking IO. The answer
        // is this call's own take, not a liveness probe, because a confirmation that
        // takes the reservation between the probe and the revoke would otherwise be
        // reported as a cancellation that never released anything.
        slot.revoke()
    }

    /// The control observation of one workspace, before any enable rule.
    ///
    /// This is the app-facing status projection's read: it names exactly the scope
    /// [`Self::initial_enable_admission`] would admit and observes its record
    /// without applying the enable rules, so an already-enabled scope is projected
    /// instead of refused. A workspace whose scope cannot be named yet — not in the
    /// catalogue, no anchor, or a scope record nobody may read — answers with the
    /// typed refusal, never with an empty observation, and a workspace without an
    /// anchor answers `None` because no record can exist for a scope that has no
    /// storage namespace.
    ///
    /// Delivery and model resolution come from [`status_delivery`] and
    /// [`observe_status_with_model_name`], so this projection cannot claim a capability the rest
    /// of the tree does not have, and the model library is read at most once and only for a
    /// workspace whose tier binds a model reference. Delivery is the same fact the scoped read
    /// decision passes, and the resolution here is the one the scoped read deliberately does not
    /// ask for.
    ///
    /// The returned readout carries the scope's persisted-cursor state beside the
    /// observation. It is one extra read-only read of one exact scope, taken after the
    /// scope resolved and never while a book lock, a reservation slot or an enable path
    /// is held; a workspace without an anchor answers `None` and reads no cursor.
    ///
    /// This call reads the catalogue and the anchor for its one workspace, in the
    /// admission's own order: the catalogue classification and the unrenderable-main-path
    /// check decide first, and only a workspace this host can name reaches the anchor read.
    /// A caller that projects many workspaces reads the catalogue once instead, and
    /// answers through [`Self::scope_control_observations`]; the observation itself is the
    /// same single read in both cases.
    pub(crate) async fn scope_control_observation(
        &self,
        workspace_id: &str,
    ) -> Result<Option<ScopeStatusReadout>, InitialEnableRefusal> {
        let facts = self.core.scope_facts().await?;
        let library = StatusModelLibrary::new();
        self.control_observation_of(&facts, &library, workspace_id).await
    }

    /// The control observations of many workspaces, in the order they were asked
    /// for.
    ///
    /// This is the app-facing status projection's read of a whole host. The catalogue is
    /// a host-wide fact, so it is read once for the entire batch — through
    /// [`HostCore::scope_facts`] — and every row is then resolved against that one
    /// snapshot, while each row still reads its own control record and its own
    /// persisted-cursor state, which are the only per-scope facts here. An unreadable
    /// catalogue answers every row with that same typed refusal. The storage anchor is
    /// read by the first row that needs it and kept for the rest of the batch, so an
    /// unreadable anchor answers every such row with `anchor_unreadable` after one
    /// failing read — and it never pre-empts the catalogue classification or the
    /// unrenderable-main-path check of a row, which is the order the per-workspace
    /// admission applies. A row whose scope cannot be named any more — the anchor
    /// disappeared between the enumeration and this read — answers `Ok(None)` exactly
    /// like the per-workspace read, so the two projections keep answering the same row.
    pub(crate) async fn scope_control_observations(
        &self,
        workspace_ids: &[String],
    ) -> Vec<Result<Option<ScopeStatusReadout>, InitialEnableRefusal>> {
        // An enumeration that produced no row has nothing to project, so this call reads
        // no host-wide fact at all instead of reading one for an empty row list.
        if workspace_ids.is_empty() {
            return Vec::new();
        }
        let facts = match self.core.scope_facts().await {
            Ok(facts) => facts,
            // `InitialEnableRefusal` is `Copy`, so one refusal answers for every row
            // that would have read the same broken source again.
            Err(refusal) => return workspace_ids.iter().map(|_| Err(refusal)).collect(),
        };
        // One library for the whole batch: a row reads it only when its own tier binds a
        // workspace model, and every such row of the batch shares that one read.
        let library = StatusModelLibrary::new();
        let mut observations = Vec::with_capacity(workspace_ids.len());
        for workspace_id in workspace_ids {
            observations.push(self.control_observation_of(&facts, &library, workspace_id).await);
        }
        observations
    }

    /// One control observation from an already-read snapshot of the host facts.
    ///
    /// This is the single read the two entry points above both use, so a batch and a
    /// single-workspace call cannot diverge in what they observe. The persisted-cursor
    /// state is read here, once, for the one scope that resolved: it runs after
    /// `observe_status_with_model_name`, outside every book lock, reservation slot and enable
    /// path, so neither a projection nor a slow record read can widen a critical section. A
    /// workspace this host cannot name a scope for answers `Ok(None)` and reads no
    /// cursor at all.
    async fn control_observation_of(
        &self,
        facts: &ScopeFacts,
        library: &StatusModelLibrary,
        workspace_id: &str,
    ) -> Result<Option<ScopeStatusReadout>, InitialEnableRefusal> {
        let ScopeLookup::Anchored { host, scope, .. } =
            self.core.resolve_scope(facts, workspace_id).await?
        else {
            return Ok(None);
        };
        // The handle is built from the very host key this scope was derived from, so
        // the host/scopes mismatch `observe` can report is unreachable here; the
        // mapping below keeps it fail-closed instead of unwrapping.
        let control = WorkspaceIntelligenceControl::for_host(&self.core.paths, host);
        let (observation, model_name) =
            observe_status_with_model_name(&control, &scope, library, load_model_library)
                .await
                .map_err(|_| {
                    InitialEnableRefusal::Host(WorkspaceIntelligenceHostReason::ControlUnreadable)
                })?;
        // One exact-scope read of the persisted cursor, beside the record it belongs
        // to: state only, and never a value, a token or a path.
        let cursor = read_persisted_cursor(&self.core.paths, &scope).await;
        Ok(Some(ScopeStatusReadout {
            observation: Some(observation),
            model_name,
            cursor,
        }))
    }

    /// Stores one scope OFF under the caller's expected generation.
    ///
    /// This is the app-facing OFF switch: it never creates a record, never
    /// back-fills one and never skips the compare-and-swap. The caller names the
    /// generation it read, so a record that moved since is
    /// [`ScopeDisableOutcome::StaleGeneration`] instead of being overwritten. The
    /// expected generation is checked against a fresh observation first, so a stale
    /// caller is answered without a write attempt at all; the store's own guard is
    /// still what decides the write.
    ///
    /// A successful write is followed by one evaluation pass, so the owner of the
    /// scope this host just switched off releases its tenure instead of waiting for
    /// the coarse fallback.
    pub(crate) async fn disable_scope(
        &self,
        workspace_id: &str,
        expected_generation: u64,
    ) -> Result<ScopeDisableOutcome, InitialEnableRefusal> {
        // Imported here rather than at module level: the module-level import is gated
        // on `agent-runtime` for the confirm path, while this method must exist in a
        // host build without it.
        use openbitfun_services_core::workspace_intelligence_store::{
            ControlGenerationExpectation,
        };

        let ScopeLookup::Anchored { host, scope, .. } =
            self.core.scope_lookup(workspace_id).await?
        else {
            // No anchor means no storage namespace, so no record can exist.
            return Ok(ScopeDisableOutcome::RecordMissing);
        };
        let control = WorkspaceIntelligenceControl::for_host(&self.core.paths, host);
        // This call reads the authority and the generation only, so it resolves no model
        // reference and reads no configuration: the workspace model library has nothing
        // to say about whether this OFF mutation may be applied.
        let observed = control
            .observe(&scope, status_delivery(), resolution_not_consulted)
            .await
            .map_err(|_| {
                InitialEnableRefusal::Host(WorkspaceIntelligenceHostReason::ControlUnreadable)
            })?;
        match observed.authority {
            ControlAuthority::NotObserved => return Ok(ScopeDisableOutcome::RecordMissing),
            // An unreadable record is never overwritten by this path: the caller is
            // told which stable fault the read hit and nothing is written.
            ControlAuthority::Unavailable { fault } => {
                return Ok(ScopeDisableOutcome::Unreadable {
                    fault: fault.code(),
                })
            }
            ControlAuthority::Observed {
                generation: observed_generation,
                ..
            } => {
                if observed_generation != expected_generation {
                    return Ok(ScopeDisableOutcome::StaleGeneration);
                }
            }
        }
        match control
            .apply(
                &scope,
                ControlGenerationExpectation::Exactly(expected_generation),
                ControlMutation::SetEnabled(false),
            )
            .await
        {
            Ok(ControlMutationOutcome::Applied(record)) => {
                self.core.evaluate().await;
                Ok(ScopeDisableOutcome::Disabled {
                    generation: record.generation,
                })
            }
            // A record that already read off at the expected generation is not
            // rewritten, so its generation does not move either.
            Ok(ControlMutationOutcome::Unchanged { observed }) => {
                let generation = observed.map_or(expected_generation, |record| {
                    record.generation
                });
                Ok(ScopeDisableOutcome::AlreadyDisabled { generation })
            }
            Err(ControlError::StaleGeneration { .. }) => {
                Ok(ScopeDisableOutcome::StaleGeneration)
            }
            Err(error) => Ok(ScopeDisableOutcome::Failed {
                code: mutation_error_code(&error),
            }),
        }
    }

    /// The one confirmed OFF-to-ON transition of one scope.
    ///
    /// This is the crate-internal entry point of the confirmed enable owner. It
    /// consumes the reservation [`Self::prepare_initial_enable`] queued, so the
    /// whole order this module documents is preserved: anchor, then reservation,
    /// then one same-lease promotion. Nothing the caller supplies is trusted as
    /// storage identity: the workspace id names one entry of this host's own
    /// persisted catalog, and everything else (scope, anchor, roots, lease) is
    /// re-derived from it.
    ///
    /// The confirmation re-reads before it writes, in this order:
    ///
    /// 1. the in-flight account, so a drain cannot declare itself complete while
    ///    this is outstanding;
    /// 2. the admission, so a target that is already enabled, unsupported, or
    ///    anchored to other facts refuses here;
    /// 3. the queued reservation, which is taken out of its slot exactly once —
    ///    from that point every early return and every cancellation releases the
    ///    lease through [`TakenReservation`];
    /// 4. the observation that preparation closed against, compared with the
    ///    admission just read: a target or a record that moved after the
    ///    preparation refuses as [`ConfirmRefusal::ControlChanged`] instead of
    ///    enabling the scope from stale facts;
    /// 5. the decision itself ([`validate_migration`]);
    /// 6. the owner anchor bootstrap fence, which is taken before the enable reads
    ///    the legacy source and held through the promotion, so the recorded source
    ///    fingerprint, the record re-read and the write are one linearized step
    ///    against a legacy memory job's own check and write — including for a scope
    ///    that has no record lock to take (D26/R29);
    /// 7. the legacy source, twice: the fingerprint the decision recorded must
    ///    still be current, and the preview must not report a source this build
    ///    cannot read;
    /// 8. the control record, so a stored decision with the same idempotency key
    ///    but a different payload refuses, while an identical decision replays;
    /// 9. the promotion, which is the only write. It stores the switch, the
    ///    decision and the policy of this transition, which is the stored policy
    ///    with this host's observed execution binding merged over it. The fence is
    ///    dropped as soon as its outcome is known.
    ///
    /// The tenure is deliberately not kept: a successful promotion drops the
    /// claim it returns, so the next evaluation pass claims the scope through the
    /// normal ON path. A fence refusal leaves the control record ON and never rolls
    /// back; which answer it produces is decided by
    /// [`super::confirm::fence_outcome`] — a moved incarnation waits for the next
    /// pass ([`ConfirmOutcome::EnabledPartitionPending`]) while a fence that
    /// reports the record itself changed is [`ConfirmRefusal::ControlChanged`].
    #[cfg(feature = "agent-runtime")]
    pub(crate) async fn confirm_initial_enable(
        &self,
        workspace_id: &str,
        decision: MigrationDecision,
    ) -> Result<ConfirmOutcome, ConfirmRefusal> {
        use openbitfun_services_core::workspace_intelligence_claim::{
            PromotionOutcome, PromotionRefusal,
        };
        use InitialEnableAdmission as Admission;

        // Step 1: in flight from the same Book lock the drain transition is
        // written under. The admission below reads storage, so it must not run
        // outside this account.
        let _in_flight = self
            .core
            .begin_anchor_preparation()
            .await
            .map_err(|refusal| confirm_refusal_of(&refusal))?;

        // Step 2: the admission. A target that still needs an anchor was never
        // prepared, because preparation always mints or adopts one.
        let admitted = self
            .initial_enable_admission(workspace_id)
            .await
            .map_err(|refusal| confirm_refusal_of(&refusal))?;
        let Admission::Anchored {
            scope,
            binding,
            control,
        } = &admitted
        else {
            return Err(ConfirmRefusal::NotPrepared);
        };
        let scope_key = scope.as_str();

        // Step 3: the queued reservation and the observation it closed against.
        // The slot stays in the book, so a drain still sees this scope, but it no
        // longer holds tenure: the guard below owns the release from here on.
        let queued = {
            let mut book = self.core.book.lock().await;
            book.clear_released_initial_enable();
            book.initial_enable.get(&scope_key).cloned()
        };
        let Some(slot) = queued else {
            return Err(ConfirmRefusal::NotPrepared);
        };
        if !slot.is_live() {
            return Err(ConfirmRefusal::NotPrepared);
        }
        // Two confirmations of the same scope race on one hold of the slot mutex:
        // exactly one takes the complete pair, the other reads `None` and refuses
        // without any IO.
        let Some((reservation, observed)) = slot.take_confirmation() else {
            return Err(ConfirmRefusal::NotPrepared);
        };
        let mut taken = TakenReservation {
            slot,
            reservation: Some(reservation),
            observed: Some(observed),
        };

        #[cfg(test)]
        if let Some(pause) = super::super::pauses::for_user_root_of(
            &self.core.paths,
            super::super::pauses::PausePoint::AfterConfirmTakeReservation,
        ) {
            pause.wait().await;
        }

        // Step 3b: the facts the preparation closed against. This is the same
        // comparison the preparation itself makes twice — the whole admitted target,
        // then the whole observed record — replayed against the queued observation:
        // a target whose catalog record, root, anchor identity or binding moved, or a
        // record that is no longer the one the preparation reserved against, refuses
        // here instead of being enabled from stale facts. Comparing the whole record
        // is what makes a same-generation edit to a field the generation expectation
        // does not name refuse as well.
        let Some(observed) = taken.observed.as_ref() else {
            // Unreachable: `take_confirmation` hands out both halves or neither.
            return Err(ConfirmRefusal::NotPrepared);
        };
        if !observed.target.holds(&admitted) || &observed.control != control {
            return Err(ConfirmRefusal::ControlChanged);
        }

        // Step 4: the decision's own shape. This is the one place that decides
        // whether a durable decision may be stored at all.
        validate_migration(&decision)
            .map_err(|error| ConfirmRefusal::InvalidDecision(error.as_str()))?;

        // Step 4b: the owner anchor bootstrap fence (D26/R29). The next three steps
        // decide the enable from the legacy source and the stored record, and then
        // write it, so they must not be overtaken by a legacy memory job that is
        // committing output for the very scope this enable is about to route away. A
        // scope without an anchor has no control record and therefore no record lock,
        // which is exactly why the fence is the anchor's own cross-process lock entry:
        // the legacy commit fence takes the same one before it checks and writes, so
        // the source fingerprint this enable records, the record it re-reads and the
        // promotion it performs are one linearized step against that job. Either the
        // job finished its check and write before this fence was taken — and this
        // preview then sees its output — or it runs entirely after the promotion and
        // refuses a scope that is no longer off.
        //
        // The fence mints nothing and re-validates nothing: it creates the inert anchor
        // lock entry only. The anchor document is the one this confirmation's
        // preparation minted or adopted when it was admitted; this step neither mints
        // the document nor re-reads it. A document deleted between that admission and
        // here is therefore not detected, repaired or re-minted here — the scope it
        // named simply stays unattributable, so the existing control and anchor
        // evidence path keeps every reader fail-closed with
        // `anchor_missing_with_records` instead of letting a scope that lost its anchor
        // look usable. A fence that cannot be taken refuses the enable instead of
        // fingerprinting and promoting unfenced.
        let bootstrap_fence = acquire_legacy_anchor_bootstrap(&self.core.paths)
            .await
            .map_err(|refusal| ConfirmRefusal::Control(refusal.as_str()))?;

        #[cfg(test)]
        if let Some(pause) = super::super::pauses::for_user_root_of(
            &self.core.paths,
            super::super::pauses::PausePoint::AfterConfirmFence,
        ) {
            pause.wait().await;
        }

        // Step 5: the legacy source. The preview is blocking IO over SQLite and
        // two file trees, so it runs off the async worker.
        let preview = {
            let database = self.core.paths.memories_database_file();
            let memory_root = self.core.paths.memories_root_dir();
            tokio::task::spawn_blocking(move || {
                legacy_preview::read_legacy_preview(&database, &memory_root)
            })
            .await
            .map_err(|_| ConfirmRefusal::Internal)?
        };
        confirm::source_verdict(is_stale(&decision, &preview.source), &preview.diagnostics)?;

        // Step 6: the record. One read supplies the switch, the stored decision
        // and the model reference the enable must preserve.
        let record = self
            .core
            .control
            .read(&scope_key)
            .await
            .map_err(|error| ConfirmRefusal::Control(control_error_code(&error)))?;
        // A stored payload this build cannot decode is never silently replaced:
        // it is reported as the same conflict an incoming payload mismatch is.
        let existing = match record
            .as_ref()
            .and_then(|record| record.migration.as_ref())
        {
            Some(payload) => Some(
                decode_migration(payload).map_err(|_| ConfirmRefusal::DecisionConflict)?,
            ),
            None => None,
        };
        let enabled = record
            .as_ref()
            .is_some_and(|record| record.enabled == Some(true));
        match confirm::decide(existing.as_ref(), &decision, !enabled)? {
            confirm::Reconcile::AlreadyConfirmed => {
                // Releasing the queued tenure is the only action of a replay that
                // is already complete.
                return Ok(ConfirmOutcome::AlreadyConfirmed);
            }
            confirm::Reconcile::Write | confirm::Reconcile::Replay => {}
        }
        // The enable keeps the model reference and replaces the policy with the
        // observed binding merged over the stored one, so the tier it lands in is
        // decided by the reference that is already stored.
        let intelligent = record
            .as_ref()
            .is_some_and(|record| record.model_ref.is_some());
        let expectation = match &record {
            None => ControlGenerationExpectation::Absent,
            Some(record) => ControlGenerationExpectation::Exactly(record.control_generation),
        };
        // The generation this promotion writes, decided before the compare-and-swap
        // consumes the expectation. The promotion below is the only write, and the
        // answer it produces is built from this value instead of a read after it.
        let promoted_generation = promoted_generation(expectation);

        // Step 7: the promotion. The reservation is moved out of the guard first,
        // because a consumed reservation releases its own lease.
        let reservation = taken
            .reservation
            .take()
            .expect("the guard holds the reservation until it is consumed");
        // The observed execution binding is part of this enable, never a later
        // repair: the switch, the decision and the binding have to become durable
        // together, because an enabled record whose policy carries no binding is
        // exactly the legacy shape the pass reports as unverified instead of
        // adopting it. The merge base is the stored policy the step 3b comparison
        // closed against, which is the one the reservation verified under its own
        // guard; the promotion refuses an authority change before it writes, so the
        // new policy is only ever this binding layered over that verified baseline.
        let enabled_policy = host_binding::encode_observed_policy(
            binding,
            match control {
                InitialEnableControl::Absent => None,
                InitialEnableControl::Disabled { record } => record.policy.as_ref(),
            },
        );
        let patch = WorkspaceIntelligenceControlPatch {
            enabled: ControlFieldUpdate::Set(true),
            policy: ControlFieldUpdate::Set(enabled_policy),
            migration: ControlFieldUpdate::Set(encode_migration(&decision)),
            ..Default::default()
        };
        let outcome = reservation
            .promote(
                &self.core.control,
                self.core.cognition_root.clone(),
                self.core.lease_root.clone(),
                expectation,
                patch,
            )
            .await;
        // The fence's one job was to make the recorded source fingerprint, the record
        // read and this promotion one linearized step against a legacy job's check and
        // write. It is released here, before any answer is built, before the evaluation
        // pass below and before any log line, so it never covers model, turn, session or
        // database work of its own.
        drop(bootstrap_fence);
        match outcome {
            Ok(PromotionOutcome::Promoted(claim)) => {
                // The confirmed enable does not keep the tenure: the next pass
                // claims the scope through the ordinary ON path, which also
                // initializes the partition. Dropping here releases the lease.
                drop(claim);
                // One pass, so the scope the switch just opened is claimed and its
                // partition initialized without waiting for the coarse fallback.
                self.core.evaluate().await;
                // The switch and the decision are already stored, so the answer comes
                // from the generation the promotion wrote and never from a second
                // read: a record that became unreadable between the write and here
                // must not turn a completed enable into a refusal.
                Ok(ConfirmOutcome::Enabled {
                    generation: promoted_generation,
                    intelligent,
                })
            }
            Ok(PromotionOutcome::Refused(PromotionRefusal::Fence(refusal))) => {
                // The switch is already stored, so nothing is rolled back here.
                // Only a moved incarnation is transient enough to wait for the
                // ordinary pass; a fence that reports a replaced record has to
                // reach the caller as a re-read instead of a completed enable.
                let decided = confirm::fence_outcome(refusal);
                warn!(
                    "Workspace intelligence host stored the switch of one initial enable \
                     but the governed fence refused: code={} pending={}",
                    refusal.code(),
                    decided.is_ok()
                );
                self.core.evaluate().await;
                decided
            }
            Ok(PromotionOutcome::Refused(PromotionRefusal::AlreadyEnabled)) => {
                Err(ConfirmRefusal::AlreadyEnabled)
            }
            // A fully formed request can only be refused here on a lost
            // generation, which is the same authority change the record shadow
            // reports.
            Ok(PromotionOutcome::Refused(PromotionRefusal::AuthorityChanged))
            | Ok(PromotionOutcome::Refused(PromotionRefusal::NotAnEnable)) => {
                Err(ConfirmRefusal::ControlChanged)
            }
            Err(error) => Err(ConfirmRefusal::Control(reserve_error_code(&error))),
        }
    }

    /// One read-only preview of the legacy Memory source of one workspace.
    ///
    /// A preview is a read of the workspace's own Memory source, not of its scope:
    /// the workspace must be in this host's persisted catalogue, but no anchor and
    /// no control record is required, because a user previews in order to decide and
    /// therefore before anything is prepared or enabled. The root handed back next
    /// to the preview is the persisted catalog root of that workspace, which is what
    /// a caller compares the preview's normalized workspace against.
    ///
    /// The preview is blocking IO over SQLite and two file trees, so it runs off the
    /// async worker. `Ok(None)` is the one untyped failure: the blocking task itself
    /// did not complete, which is a host-side fault and never a statement about the
    /// source.
    #[cfg(feature = "agent-runtime")]
    pub(crate) async fn legacy_preview_of(
        &self,
        workspace_id: &str,
    ) -> Result<Option<(String, legacy_preview::LegacyPreview)>, InitialEnableRefusal> {
        let workspace = self.core.catalog_workspace(workspace_id).await?;
        let root = workspace.root().to_owned();
        let database = self.core.paths.memories_database_file();
        let memory_root = self.core.paths.memories_root_dir();
        let preview = tokio::task::spawn_blocking(move || {
            legacy_preview::read_legacy_preview(&database, &memory_root)
        })
        .await;
        Ok(preview.ok().map(|preview| (root, preview)))
    }

    /// The host-owned body of one complete initial-enable preparation.
    ///
    /// Every await in here can be long (a guarded mint, a lease acquisition, a
    /// control guard), so each step re-reads what the previous one could have
    /// invalidated, and the only decision that is taken on stale facts would be a
    /// refusal.
    async fn run_initial_enable_preparation(
        &self,
        workspace_id: String,
        abandoned: Arc<std::sync::atomic::AtomicBool>,
    ) -> Result<InitialEnablePending, InitialEnableRefusal> {
        use InitialEnableAdmission as Admission;
        use InitialEnableRefusal as Refusal;

        // In flight from the same Book lock the drain transition is written
        // under: either this registration happens first and the drain observes it,
        // or the drain happened first and this refuses before any IO. The
        // registration is dropped when this body returns, which includes the case
        // where the caller stopped waiting.
        let _in_flight = self.core.begin_anchor_preparation().await?;

        #[cfg(test)]
        if let Some(pause) = super::super::pauses::for_user_root_of(
            &self.core.paths,
            super::super::pauses::PausePoint::PreparingAnchor,
        ) {
            pause.wait().await;
        }

        // Step 1: the candidate. One read-only observation of the target the
        // caller selected by id from this host's own catalog.
        let admitted = self.initial_enable_admission(&workspace_id).await?;
        // The admitted facts are captured before the candidate is moved: the
        // re-verification below must compare against what this preparation was
        // admitted for, never against a second, later read of the live facts.
        let target = AdmittedTarget::capture(&admitted);

        // Step 2: the anchor step (mint or adopt), which re-admits the candidate
        // and adopts only a matching live anchor.
        self.prepare_initial_enable_anchor(admitted).await?;

        // Step 3: the anchor step may have awaited for a long time, so the whole
        // target is observed again and compared: the catalog record, its root, the
        // anchor identity and the whole binding must be the admitted ones.
        let observed = self.initial_enable_admission(&workspace_id).await?;
        if !target.holds(&observed) {
            return Err(Refusal::AnchorChanged);
        }
        let Admission::Anchored { scope, control, .. } = observed else {
            // Unreachable: `holds` refuses an observation without a binding anchor.
            return Err(Refusal::AnchorChanged);
        };
        let scope_key = scope.as_str();

        // Step 4: the reservation. The expectation states exactly what the
        // observation above read; it is the belief the reservation's own guarded
        // read re-checks, and it is deliberately not the closing comparison below,
        // which also covers the fields it does not name.
        let expectation = match &control {
            InitialEnableControl::Absent => InitialEnableExpectation::Absent,
            InitialEnableControl::Disabled { record } => InitialEnableExpectation::Present {
                control_generation: record.control_generation,
                policy: record.policy.clone(),
            },
        };
        // Cheap non-authoritative stop checks; the authoritative one is the Book
        // critical section at publication.
        if self.core.shutdown_requested() {
            return Err(Refusal::Stopping);
        }
        if abandoned.load(Ordering::SeqCst) {
            return Err(Refusal::Abandoned);
        }

        #[cfg(test)]
        if let Some(pause) = super::super::pauses::for_user_root_of(
            &self.core.paths,
            super::super::pauses::PausePoint::BeforeInitialEnableReserve,
        ) {
            pause.wait().await;
        }

        let reservation = match InitialEnableReservation::reserve(
            self.core.control.clone(),
            self.core.lease_root.clone(),
            &scope_key,
            expectation,
        )
        .await
        {
            Ok(InitialEnableAttempt::Reserved(reservation)) => reservation,
            // Another owner holds this scope's lease. A busy refusal, not a queue:
            // no control record is written and no worker, timer or retry is created.
            Ok(InitialEnableAttempt::Standby) => return Err(Refusal::ReserveBusy),
            Ok(InitialEnableAttempt::Refused(refusal)) => {
                return Err(Refusal::ReserveRefused(refusal))
            }
            Err(error) => {
                warn!(
                    "Workspace intelligence host could not reserve its initial enable lease: code={}",
                    reserve_error_code(&error)
                );
                return Err(Refusal::ReserveFailed);
            }
        };

        #[cfg(test)]
        if let Some(pause) = super::super::pauses::for_user_root_of(
            &self.core.paths,
            super::super::pauses::PausePoint::AfterInitialEnableReserve,
        ) {
            pause.wait().await;
        }

        // Step 5: the record must still be the one this preparation reserved
        // against. The whole observed record is compared, so a same-generation edit
        // to a field the expectation does not name — the schema version, the model
        // reference, the switch or any unknown key — refuses exactly like a
        // generation or policy change, and an absent record is not equal to a
        // present one.
        let after = self.initial_enable_admission(&workspace_id).await?;
        if !target.holds(&after) {
            return Err(Refusal::AnchorChanged);
        }
        let Admission::Anchored {
            control: after_control,
            ..
        } = after
        else {
            return Err(Refusal::AnchorChanged);
        };
        if after_control != control {
            return Err(Refusal::ControlChanged);
        }

        // Step 6: publication, in the same critical section that closes new
        // preparations. A drain that started first always wins here, a caller that
        // stopped waiting never publishes, and the queued tenure is released
        // outside the lock.
        //
        // What is queued is the whole observation this preparation closed against,
        // not only the projection the reservation carries: the future confirmed
        // enable owner must be able to compare a fresh complete observation against
        // it. The slot also remembers this host weakly, so the physical release of
        // its lease stays inside this host's in-flight account without keeping the
        // host or the lease alive by itself.
        let observation = InitialEnableObservation {
            target,
            control: after_control,
        };
        let slot = Arc::new(InitialEnablePendingSlot::new(
            reservation,
            &self.core,
            observation,
        ));
        let refusal = {
            let mut book = self.core.book.lock().await;
            if self.core.shutdown_requested()
                || matches!(
                    book.state,
                    WorkspaceIntelligenceHostState::Draining
                        | WorkspaceIntelligenceHostState::Stopped
                )
            {
                Some(Refusal::Stopping)
            } else if abandoned.load(Ordering::SeqCst) {
                Some(Refusal::Abandoned)
            } else if book
                .initial_enable
                .get(&scope_key)
                .is_some_and(|queued| queued.is_live())
            {
                // One live preparation per scope on this host. The lease above
                // already refused every other owner, so this is local bookkeeping
                // and never a second tenure.
                Some(Refusal::ReserveBusy)
            } else {
                book.clear_released_initial_enable();
                book.initial_enable
                    .insert(scope_key.clone(), Arc::clone(&slot));
                None
            }
        };
        if let Some(refusal) = refusal {
            // Released outside the lock: dropping a lease is blocking IO. This slot
            // was never published, so this call is always the releasing one.
            let _ = slot.revoke();
            return Err(refusal);
        }
        info!(
            "Workspace intelligence host prepared one initial enable: marker={}",
            self.core
                .tenancy
                .get()
                .map(|tenancy| tenancy.marker.as_str())
                .unwrap_or("<unattached>")
        );
        Ok(InitialEnablePending {
            slot: Arc::downgrade(&slot),
        })
    }

}
