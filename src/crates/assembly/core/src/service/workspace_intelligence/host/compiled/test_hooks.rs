//! Test-only hooks of the compiled host body.
//!
//! The pause handle a fixture parks a host with, the read-only accessors a fixture
//! drives a host through, and the bridges the crate-root confirmation test reaches
//! the preparation/confirmation pair with. Nothing here exists in a non-test build.

use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::Arc;

use crate::infrastructure::PathManager;
#[cfg(feature = "agent-runtime")]
use crate::service::workspace_intelligence::confirm::{ConfirmOutcome, ConfirmRefusal};
#[cfg(feature = "agent-runtime")]
use crate::service::workspace_intelligence::migration::MigrationDecision;
#[cfg(all(test, feature = "ai-adapter-runtime"))]
use crate::service::workspace_intelligence::mode::WorkspaceModelResolution;

#[cfg(all(feature = "test-support", feature = "agent-runtime"))]
use super::initial_enable::InitialEnablePending;
#[cfg(feature = "agent-runtime")]
use super::support::confirm_refusal_of;
use super::support::anchor_root;
use super::WorkspaceIntelligenceHost;

/// Test-only pause the `pauses` registry can install at a named point.
///
/// It fires once: the first `wait()` blocks until the fixture releases it, and
/// every later call returns immediately.
#[cfg(test)]
#[derive(Clone)]
pub(crate) struct HostPause {
    entered: tokio::sync::mpsc::UnboundedSender<()>,
    gate: Arc<tokio::sync::Semaphore>,
    armed: Arc<std::sync::atomic::AtomicBool>,
    /// Blocking side of the same gate.
    ///
    /// A release that runs from a synchronous drop cannot await, so a fixture that
    /// must park exactly that window releases the drop thread through this pair.
    blocking: Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>,
}

#[cfg(test)]
impl HostPause {
    pub(crate) fn new() -> (Self, tokio::sync::mpsc::UnboundedReceiver<()>) {
        let (entered, receiver) = tokio::sync::mpsc::unbounded_channel();
        (
            Self {
                entered,
                gate: Arc::new(tokio::sync::Semaphore::new(0)),
                armed: Arc::new(std::sync::atomic::AtomicBool::new(true)),
                blocking: Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new())),
            },
            receiver,
        )
    }

    pub(crate) fn release(&self) {
        self.gate.add_permits(1);
        let (released, condvar) = &*self.blocking;
        let mut released = released
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *released = true;
        condvar.notify_all();
    }

    pub(super) async fn wait(&self) {
        if !self.entered_once() {
            return;
        }
        let _ = self.gate.acquire().await;
    }

    /// Parks a synchronous caller until this pause is released.
    ///
    /// The entered signal is sent before blocking, so a fixture can wait for this
    /// thread deterministically and then release it.
    pub(super) fn wait_blocking(&self) {
        if !self.entered_once() {
            return;
        }
        let (released, condvar) = &*self.blocking;
        let mut released = released
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        while !*released {
            released = condvar
                .wait(released)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
    }

    /// Announces this pause once and reports whether this call owns the wait.
    fn entered_once(&self) -> bool {
        if !self
            .armed
            .swap(false, std::sync::atomic::Ordering::SeqCst)
        {
            return false;
        }
        let _ = self.entered.send(());
        true
    }
}

#[cfg(test)]
impl WorkspaceIntelligenceHost {
    /// Anchor root the production bootstrap uses, so fixtures cannot drift.
    pub(crate) fn anchor_root_for_tests(paths: &PathManager) -> PathBuf {
        anchor_root(paths)
    }

    /// In-flight evaluation passes, so a fixture can synchronize on a blocked
    /// owner instead of sleeping.
    pub(crate) async fn in_flight_for_tests(&self) -> usize {
        self.core.in_flight.load(Ordering::SeqCst)
    }

    /// True while the bounded standby worker exists.
    pub(crate) async fn has_standby_worker_for_tests(&self) -> bool {
        self.core.book.lock().await.worker.is_some()
    }

    /// Real standby-worker task creations of this host handle.
    ///
    /// The slot above reports retention, which cannot distinguish "nothing was
    /// ever enabled" from "a worker was created and later stopped". This counter
    /// moves only where the task is really created, so an OFF fixture can prove a
    /// zero task count instead of inferring it from an empty slot.
    pub(crate) fn standby_spawns_for_tests(&self) -> usize {
        self.core.standby_spawns.load(Ordering::SeqCst)
    }

    /// Live queued initial-enable preparations of this host, so a fixture can
    /// prove that a permit was published, released or invalidated without reading
    /// any private identity.
    pub(crate) async fn live_initial_enable_pendings_for_tests(&self) -> usize {
        self.core
            .book
            .lock()
            .await
            .initial_enable
            .values()
            .filter(|slot| slot.is_live())
            .count()
    }

    /// One explicit evaluation pass, for fixtures that must not wait for the
    /// coarse fallback.
    pub(crate) async fn evaluate_for_tests(&self) {
        self.core.evaluate().await;
    }

    /// Registrations this host currently holds for the scope-keyed exclusive passes.
    ///
    /// A fixture uses it to prove that a finished or refused pass leaves no entry behind, so the
    /// registry cannot grow with the number of scopes a host ever touched.
    #[cfg(feature = "agent-runtime")]
    pub(crate) fn scope_pass_registrations_for_tests(&self) -> usize {
        self.core
            .scope_passes
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .len()
    }
}

/// Test-only bridge for the crate-root confirmation test.
///
/// The production preparation entry point is narrower than the crate, and the
/// permit type stays private to this module, so that test drives the pair
/// through these two methods instead of naming either. Nothing here is
/// reachable from a non-test build.
#[cfg(all(test, feature = "test-support", feature = "agent-runtime"))]
impl WorkspaceIntelligenceHost {
    /// Prepares one scope and keeps its queued permit alive for the returned
    /// holder. Dropping the holder revokes the queued reservation exactly like
    /// dropping the permit would.
    pub(crate) async fn prepare_initial_enable_for_tests(
        &self,
        workspace_id: &str,
    ) -> Result<PreparedInitialEnableForTests, ConfirmRefusal> {
        self.prepare_initial_enable(workspace_id)
            .await
            .map(PreparedInitialEnableForTests)
            .map_err(|refusal| confirm_refusal_of(&refusal))
    }

    /// One confirmation of the scope prepared above.
    pub(crate) async fn confirm_initial_enable_for_tests(
        &self,
        workspace_id: &str,
        decision: MigrationDecision,
    ) -> Result<ConfirmOutcome, ConfirmRefusal> {
        self.confirm_initial_enable(workspace_id, decision).await
    }
}

/// Test-only holder of one queued initial-enable permit.
///
/// It exists so a crate-root test can keep the queued reservation alive between
/// preparation and confirmation without naming the permit type, which stays
/// private to this module. The field is held for its `Drop`.
#[cfg(all(test, feature = "test-support", feature = "agent-runtime"))]
pub(crate) struct PreparedInitialEnableForTests(#[allow(dead_code)] InitialEnablePending);

/// Test-only handle of one installed confirmation pause.
///
/// It exists so a crate-root test can park a confirmation in the window where
/// the queued tenure was taken out of its slot and cancel it there, without
/// naming the pause registry or the private permit type. Dropping it removes the
/// registration, so fixtures cannot leak into each other.
#[cfg(all(
    test,
    feature = "test-support",
    feature = "workspace-intelligence-host",
    feature = "agent-runtime"
))]
pub(crate) struct ConfirmPauseForTests {
    pause: HostPause,
    entered: tokio::sync::mpsc::UnboundedReceiver<()>,
    _registration: super::super::pauses::Registration,
}

#[cfg(all(
    test,
    feature = "test-support",
    feature = "workspace-intelligence-host",
    feature = "agent-runtime"
))]
impl ConfirmPauseForTests {
    /// Waits until the parked confirmation reached the take window.
    pub(crate) async fn entered(&mut self) {
        let _ = self.entered.recv().await;
    }

    /// Lets a parked confirmation continue past the window.
    pub(crate) fn release(&self) {
        self.pause.release();
    }
}

#[cfg(all(
    test,
    feature = "test-support",
    feature = "workspace-intelligence-host",
    feature = "agent-runtime"
))]
impl WorkspaceIntelligenceHost {
    /// Installs one pause at the confirmation's take window for `paths`.
    ///
    /// The pause is armed before the confirmation runs, so the window is reached
    /// deterministically instead of by timing.
    pub(crate) fn install_confirm_take_pause_for_tests(
        paths: &PathManager,
    ) -> ConfirmPauseForTests {
        let (pause, entered) = HostPause::new();
        let registration = super::super::pauses::register(
            paths.user_root_dir(),
            super::super::pauses::PausePoint::AfterConfirmTakeReservation,
            pause.clone(),
        );
        ConfirmPauseForTests {
            pause,
            entered,
            _registration: registration,
        }
    }
}

/// The two seams and the model-resolution fact one fixture installs for the rules stage.
///
/// Test-only model resolution one fixture states for a user-data root.
///
/// The rules stage normally reads the model library from the configuration owner, which a
/// unit-test binary does not have. This seam states the one fact the admission chain needs -
/// whether the configured reference resolves right now - and nothing else, so a case can reach
/// the stage's own decision without a configuration service, a network or a model.
#[cfg(all(test, feature = "ai-adapter-runtime"))]
mod rules_model_resolution {
    use std::collections::BTreeMap;
    use std::path::{Path, PathBuf};
    use std::sync::{Mutex, MutexGuard};

    use super::WorkspaceModelResolution;

    /// The resolution each registered user-data root states.
    static RESOLUTIONS: Mutex<BTreeMap<PathBuf, WorkspaceModelResolution>> =
        Mutex::new(BTreeMap::new());

    fn resolutions() -> MutexGuard<'static, BTreeMap<PathBuf, WorkspaceModelResolution>> {
        // A panic in one case must not turn every later read into a panic of its own.
        RESOLUTIONS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub(super) fn install(root: PathBuf, resolution: WorkspaceModelResolution) {
        resolutions().insert(root, resolution);
    }

    pub(super) fn get(root: &Path) -> Option<WorkspaceModelResolution> {
        resolutions().get(root).copied()
    }

    pub(super) fn remove(root: &Path) {
        resolutions().remove(root);
    }
}

/// One installed model resolution. Dropping it removes the registration.
#[cfg(all(test, feature = "ai-adapter-runtime"))]
pub(crate) struct RulesModelResolutionRegistration {
    root: PathBuf,
}

#[cfg(all(test, feature = "ai-adapter-runtime"))]
impl Drop for RulesModelResolutionRegistration {
    fn drop(&mut self) {
        rules_model_resolution::remove(&self.root);
    }
}

/// The model resolution one host reads, or `None` when no fixture installed one.
#[cfg(all(test, feature = "ai-adapter-runtime"))]
pub(super) fn rules_model_resolution_for(
    paths: &PathManager,
) -> Option<WorkspaceModelResolution> {
    rules_model_resolution::get(paths.user_root_dir())
}

#[cfg(all(test, feature = "ai-adapter-runtime"))]
impl WorkspaceIntelligenceHost {
    /// The model resolution a fixture stated for this host's own user-data root.
    ///
    /// A caller outside this module (the explicit rules pass) reads the same per-root fact the
    /// stage reads, so one fixture states it once and both layers agree.
    pub(crate) fn rules_model_resolution_for_tests(&self) -> Option<WorkspaceModelResolution> {
        rules_model_resolution_for(&self.core.paths)
    }
}

/// States the model resolution of one user-data root and returns the guard that keeps it.
#[cfg(all(test, feature = "ai-adapter-runtime"))]
pub(crate) fn install_rules_model_resolution_for_tests(
    paths: &PathManager,
    resolution: WorkspaceModelResolution,
) -> RulesModelResolutionRegistration {
    let root = paths.user_root_dir().to_path_buf();
    rules_model_resolution::install(root.clone(), resolution);
    RulesModelResolutionRegistration { root }
}
