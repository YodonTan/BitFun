//! Test-only pause registry keyed by user root and pause point.
//!
//! The pause must be installed before the first bootstrap pass runs, so it cannot be
//! a field a caller sets afterwards.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use super::HostPause;

/// Where a fixture may park a host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PausePoint {
    /// After the control record was read and before any claim attempt.
    BeforeClaim,
    /// After the owner claim of a pass committed and strictly before the pass
    /// publishes tenure. The claim's lease is held and its incarnation advance
    /// is committed here, so a rewrite that lands now is the
    /// commit-versus-publish window.
    AfterClaim,
    /// After the whole publish phase of a pass and strictly before the pass takes
    /// the book lock. The pass has already decided which claims it wants to keep,
    /// so a drain that starts here is the last window in which a stale decision
    /// could be written into the book.
    BeforeBook,
    /// The last point at which a drain can start before the pass reads the stop
    /// flag under the book lock. Placed immediately before that lock, so any
    /// pre-lock snapshot of the flag is older than a drain started here.
    AtBookLock,
    /// After initial-enable reads, before checking the owner gate again.
    AfterInitialEnableObservation,
    /// After an explicit anchor preparation registered itself in the in-flight
    /// account, before it reads any persisted fact.
    PreparingAnchor,
    /// After the fresh revalidation of an explicit anchor preparation and before
    /// its guarded mint/adopt step, so a fixture can make an anchor and control
    /// state appear in exactly that window.
    BeforeGuardedMint,
    /// After the guarded anchor step committed, before the adoption publishes
    /// under the book lock.
    BeforeAnchorAdoption,
    /// After a complete preparation re-observed its target and strictly before its
    /// reservation, so a fixture can start a drain or change the record in exactly
    /// the window between the belief and the guarded read.
    BeforeInitialEnableReserve,
    /// While a complete preparation holds the scope lease and strictly before its
    /// closing observation, so a fixture can cancel the caller or edit the record
    /// or the catalog after the reservation decided.
    AfterInitialEnableReserve,
    /// After one confirmation took the queued reservation out of its slot and
    /// strictly before it reads anything else, so a fixture can cancel the caller
    /// in exactly the window where the taken tenure must be released by its guard.
    ///
    /// Gated like the confirmation itself: a build without `agent-runtime` has no
    /// confirmation to park, so the point would be a dead variant there.
    #[cfg(feature = "agent-runtime")]
    AfterConfirmTakeReservation,
    /// After one confirmation took the owner anchor bootstrap fence and strictly
    /// before it re-reads the legacy source, so a fixture can park the enable while a
    /// legacy commit of the same fresh scope tries to take the same fence.
    ///
    /// Gated like the confirmation itself: a build without `agent-runtime` has no
    /// confirmation to park, so the point would be a dead variant there.
    #[cfg(feature = "agent-runtime")]
    AfterConfirmFence,
    /// In the drain loop, between the in-flight check and the wait.
    DrainWait,
    /// After the cursor stage of a pass observed both the Session snapshot and the
    /// recorded cursor and strictly before it decides and advances, so a fixture can
    /// write the cursor behind the pass, change the control authority, or start a
    /// drain in exactly that window.
    AfterCursorObserve,
    /// After a queued initial-enable reservation was taken out of its slot and
    /// strictly before its OS lease is released, so a fixture can hold a physical
    /// release in flight while a drain decides. Used by the drain batch, which
    /// awaits the window, and by a permit drop, which cannot await and therefore
    /// parks its own thread.
    InitialEnableRelease,
}

static PAUSES: Mutex<Vec<(PathBuf, PausePoint, HostPause)>> = Mutex::new(Vec::new());

/// Removes the registration when dropped, so fixtures do not leak into each
/// other.
pub(super) struct Registration(PathBuf, PausePoint);

impl Drop for Registration {
    fn drop(&mut self) {
        PAUSES
            .lock()
            .expect("pause registry lock")
            .retain(|(root, point, _)| !(root == &self.0 && *point == self.1));
    }
}

pub(super) fn register(
    user_root: &Path,
    point: PausePoint,
    pause: HostPause,
) -> Registration {
    PAUSES
        .lock()
        .expect("pause registry lock")
        .push((user_root.to_path_buf(), point, pause));
    Registration(user_root.to_path_buf(), point)
}

static DEFERRED_FIRST_PASS: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

/// Removes the deferral when dropped, so fixtures do not leak into each other.
pub(super) struct FirstPassDeferral(PathBuf);

impl Drop for FirstPassDeferral {
    fn drop(&mut self) {
        DEFERRED_FIRST_PASS
            .lock()
            .expect("pause registry lock")
            .retain(|root| root != &self.0);
    }
}

/// Leaves the bootstrap's first evaluation pass to the fixture.
///
/// A pass that must be parked in its publish window while the fixture holds the
/// host handle cannot be the bootstrap pass: the handle only exists once
/// bootstrap returned. Deferring that pass is what makes the interleaving
/// reachable without a second constructor or a production seam.
pub(super) fn defer_first_pass(user_root: &Path) -> FirstPassDeferral {
    DEFERRED_FIRST_PASS
        .lock()
        .expect("pause registry lock")
        .push(user_root.to_path_buf());
    FirstPassDeferral(user_root.to_path_buf())
}

#[cfg(feature = "workspace-intelligence-host")]
pub(super) fn first_pass_is_deferred(paths: &crate::infrastructure::PathManager) -> bool {
    DEFERRED_FIRST_PASS
        .lock()
        .expect("pause registry lock")
        .iter()
        .any(|root| root == paths.user_root_dir())
}

fn pause_for(user_root: &Path, point: PausePoint) -> Option<HostPause> {
    PAUSES
        .lock()
        .expect("pause registry lock")
        .iter()
        .find(|(root, candidate, _)| root == user_root && *candidate == point)
        .map(|(_, _, pause)| pause.clone())
}

#[cfg(feature = "workspace-intelligence-host")]
pub(super) fn for_user_root_of(
    paths: &crate::infrastructure::PathManager,
    point: PausePoint,
) -> Option<HostPause> {
    pause_for(paths.user_root_dir(), point)
}
