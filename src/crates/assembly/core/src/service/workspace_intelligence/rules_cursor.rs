//! Paging and acceptance seam of the rules-learning scan.
//!
//! # What this module decides
//!
//! One Session's persisted turns are ordered by the persisted `turn_index`, never by a
//! timestamp and never as a "latest N" tail. One batch is read only inside the interval between
//! two cursors: the settled position the candidate owner already accepted, and the frozen upper
//! bound of the batch being generated. [`freeze_upper_bound`] names that bound before a byte is
//! read, [`page_batch`] reads the bounded interval, [`verify_session_cursor`] proves a settled
//! point still names the record it named, and [`accept_scan_batch`] reports what the sidecar
//! store settled.
//!
//! # The authoritative revision of one item
//!
//! [`turn_revision`] is the only revision rule here, and it is a 64-character lowercase hex
//! SHA-256 digest over the persisted user record: `message_id`, `timestamp` (as its decimal
//! ASCII spelling) and `content` bytes, in that order, NUL-separated. It is a verifiable
//! fingerprint and stores no user text.
//!
//! It is deliberately not the persisted recovery epoch. That counter moves when a recovery
//! lifecycle advances, so it misses an edit that changes the text and it forces a rebase on a
//! recovery that changed nothing. An edited message keeps its identity - session, turn index,
//! turn id and message id - and arrives with a new digest, which is exactly the distinction a
//! settled cursor has to notice.
//!
//! # Freeze and page agree by construction
//!
//! The frozen bound is the last index a page over the same turns can cover, so an accepted batch
//! always reaches its own upper bound. Both sides therefore account the budget the same way: a
//! turn the projection admits consumes one item and its `raw_bytes`; a turn excluded whole for
//! its own length, a turn the eligibility projection refuses, and a turn that is not a user
//! dialog consume nothing. Only a gap and an exhausted budget stop the walk, so a bound can
//! never name input the page then fails to reach.
//!
//! The freeze's budget predicate cannot see the Session, so it counts a turn the projection will
//! refuse. That asymmetry only ever makes the bound smaller than the page's own budget, which is
//! the conservative direction: the page still reaches the bound, and the input after it stays
//! pending for the next batch.
//!
//! A frozen bound always moves forward: the walk starts at the position after the settled cursor,
//! so a bound it hands out is strictly ahead of that cursor. `None` means the Session has nothing
//! left to read, or that its very next turn is a gap.
//!
//! # An interval that cannot advance is refused, not covered
//!
//! [`page_batch`] answers [`RulesPagingRefusal::EqualInterval`] when the frozen bound is the
//! settled position itself and [`RulesPagingRefusal::InvertedInterval`] when it is behind it (or
//! behind the first position this read can continue from). Such an interval covers nothing, and a
//! batch that covered nothing must never be reportable as progress: the `Result` makes the refusal
//! impossible to ignore, and no refusal path ever sets [`RulesPagedBatch::reached_upper`].
//!
//! [`acceptable_batch`] is the second half of the same rule: the page owns the range it read -
//! its Session, the position it started from, the bound it walked to and the identities it
//! admitted - and an acceptance that disagrees with any of those facts is refused before the
//! store is asked, so an unfinished batch can never be settled by mistake and an acceptance can
//! never self-report a range nobody generated a batch for. A page that did not cover its bound,
//! or that stopped in front of a gap, is refused the same way.
//!
//! # The three states stay apart
//!
//! An item excluded whole for its own length is reported by identity in
//! [`RulesPagedBatch::excluded_overlong`] and is terminal. An admitted item a bound could not
//! take is simply not returned: it stays pending, [`RulesPagedBatch::reached_upper`] is false,
//! and the caller must not accept a batch that did not reach its bound. An item already behind
//! the settled cursor is never read again. A turn that is missing inside the interval is a gap:
//! the page stops in front of it and names its position in
//! [`RulesPagedBatch::stopped_before_gap`], and nothing from the gap onward is read or skipped. A
//! turn the source could not prove is not a gap - see the next section - but it stops the page in
//! the same way.
//!
//! A present turn that the eligibility projection refuses is paged over rather than treated as
//! a gap: its refusal is a deterministic fact of its own persisted record - it is not user
//! dialog, it proves a denied submission kind, it carries no stable id, it is empty, or the
//! Session's scope does not match - not a record this layer could not read. It consumes no
//! budget and it is not learning material, so it is neither sent nor counted as pending. It is
//! counted in [`RulesPagedBatch::counters`], because "read and refused" is not "nothing to read".
//!
//! # Reading the source interval
//!
//! [`paged_interval`] is where a read of the Session source becomes a page, and it is the only
//! place the two halves of one interval meet. The read answers four things - the turns it read in
//! authoritative order, the first catalog hole, the first record it could not prove, and whether
//! the caller's own bound stopped it - and a page may never turn any of them into progress:
//!
//! - a deferred read names the position it stopped at, the page does not reach its bound, and the
//!   caller must not accept it; the read's own IO ceiling is the same kind of deferral, because a
//!   run of turns the projection refuses consumes no learning budget and still has to stop; a
//!   frozen bound whose stored turn was replaced is refused whole
//!   ([`RulesPagingRefusal::UpperReplaced`]), because the page would otherwise settle text this
//!   batch was never generated for;
//! - a record the source could not prove is named by identity in
//!   [`RulesPagedBatch::stopped_before_gap`], so the page stops in front of it instead of reading
//!   it as a hole;
//! - a catalog hole is a hole: the page stops in front of it and nothing after it is read;
//! - [`interval_failure`] is the caller's one answer for the first two. It reports
//!   [`RulesScanFailure::BudgetDeferred`] (for either deferral) or
//!   [`RulesScanFailure::SourceUnreadable`], and a hole or a readable stop answers `None`, because
//!   there is nothing to retry and nothing to skip.
//!
//! [`RulesScanFailure::SourceUnreadable`] is deliberately not a skippable single bad input: a
//! record this build could not read is not a confirmed bad input, so it leaves the interval and is
//! retried, never dropped. A page that covered its bound while the read reported a stop could only
//! come from another read of another snapshot, so it is reported as
//! [`RulesScanFailure::SourceSnapshotStale`] instead of being booked as progress.
//!
//! # A fresh Session starts at its first stored turn
//!
//! With no settled position there is no earlier record to be contiguous with, so the interval
//! starts at the first stored turn of the Session. From a settled position onward every index
//! has to be present, which is what makes a hole that appears later stop the batch instead of
//! being jumped over.
//!
//! # Acceptance is fenced, and a replay is not progress
//!
//! [`accept_scan_batch`] maps the store outcome one to one, so only
//! [`RulesAcceptOutcome::Applied`] moves a caller's position. A legitimate zero-candidate batch is
//! an acceptance like any other.
//!
//! A page that admitted nothing at all is such a batch too: [`settles_without_generation`] names
//! the one shape a caller may accept without a generation behind it, and it is deliberately the
//! shape that read its whole interval and refused every turn of it - never a page that stopped.
//!
//! A re-delivered batch is answered [`RulesAcceptOutcome::Replayed`]: the store already holds that
//! range, it writes nothing, and the caller's settled position stays exactly where it is. A replay
//! therefore never re-advances a cursor and is never counted as a second unit of progress. An old
//! replay that carries work the store does not already hold - a new candidate, a new exclusion, a
//! skip that was never recorded - is refused `already_settled`, so a late duplicate can not smuggle
//! new output past the settled cursor.
//!
//! A conflict, an unverifiable Session, a refusal and a storage failure are all distinguishable
//! and none of them is progress. The store's own acceptance refuses a Session it recorded as
//! unverifiable, so [`RulesAcceptOutcome::Unverifiable`] mirrors the store's outcome vocabulary
//! rather than a reachable acceptance result.
//!
//! [`failure_leaves_interval`] answers whether a failed batch leaves the interval to be offered
//! again: every batch-level failure does, because the caller must not call the acceptance at
//! all. [`RulesScanFailure::SingleBadInput`] is the one failure that may skip a confirmed bad
//! turn, and it is only allowed after a bounded retry count and carries the identity and the
//! attempt count for the trace.
//!
//! # A bad input is counted by the store and skipped by the caller's ceiling
//!
//! [`record_bad_input`] records one attempt for one identity, monotonically, so a crash and resume
//! cannot lose the count. [`should_skip_bad_input`] answers whether that count reached the ceiling
//! the caller supplies: this layer holds no ceiling constant of its own and no "latest N" window,
//! because how many retries are too many is a product decision that belongs to the caller. An
//! identity with no recorded attempt is never skipped.
//!
//! A skip is only accepted through the store's own `bad_input_not_recorded` check, and a skipped
//! item does not stop the interval: the batch that skips it still settles its full range, so one
//! permanently unreadable turn cannot block a Session forever.
//!
//! # No model call and no IO of its own
//!
//! Nothing here reads a Session, calls a model, writes a file or persists a cursor: the caller
//! reads the turns, and the store it passes in is the only writer. A crash after the model
//! request leaves the interval unsettled, so the same input is offered again: this chain is
//! at-least-once and never claims exactly-once billing.

use std::collections::BTreeMap;

use openbitfun_services_core::session::{DialogTurnData, DialogTurnKind};
use openbitfun_services_core::workspace_intelligence_rules_sidecar::{
    BadInputRecord, RulesBatchAcceptance, RulesCursorPoint, RulesItemIdentity,
    RulesSidecarExpectation, RulesSidecarOutcome, RulesSidecarStore, RulesUnverifiableReason,
};
use sha2::{Digest, Sha256};

use super::rules_contract::{
    RulesInputCounters, RulesInputItem, RulesInputRejectionReason, RulesLearningBounds,
    RulesSessionProvenance,
};
use super::rules_input::{admission_provenance, project_turn, ProvenanceRead};
use super::session_source::SessionIntervalRead;

/// Upper limits one scan walk is bounded by.
///
/// The caller supplies all of them; nothing here clamps, repairs or widens a bound, and a bound
/// of zero admits nothing rather than meaning "unbounded". [`Self::max_sessions`] bounds the
/// Session listing the caller performs before it pages, and the other three are the learning
/// bounds one batch is projected under, so the pager, the freeze and the projection cannot
/// disagree about how much text one batch may carry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RulesCursorBounds {
    /// Maximum number of Sessions one scan pass may consider.
    pub(crate) max_sessions: usize,
    /// Maximum number of items one batch may carry.
    pub(crate) max_items: usize,
    /// Maximum sum of the admitted items' raw byte lengths one batch may carry.
    pub(crate) max_total_bytes: usize,
    /// Maximum raw UTF-8 byte length of one admitted item.
    pub(crate) max_item_bytes: usize,
}

impl RulesCursorBounds {
    /// The eligibility projection's own view of the same three item limits.
    fn learning(&self) -> RulesLearningBounds {
        RulesLearningBounds {
            max_items: self.max_items,
            max_total_bytes: self.max_total_bytes,
            max_item_bytes: self.max_item_bytes,
        }
    }
}

/// What a settled point's verification answered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SessionCursorVerification {
    /// The settled point still names the record it named, or there is no settled point.
    Verified,
    /// The settled point can no longer be proved; the Session has to be rebased, not guessed.
    NeedsRebase(RulesUnverifiableReason),
}

/// Why one interval may not be read at all.
///
/// Every variant describes an interval that cannot be covered by the batch it was frozen for, so
/// none of them can ever be answered with a page a caller might accept.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RulesPagingRefusal {
    /// The frozen bound is the settled position itself: the batch would read zero turns.
    EqualInterval,
    /// The frozen bound is behind the settled position, or behind the first position this read
    /// can continue from.
    InvertedInterval,
    /// The turn stored at the frozen bound is no longer the record the bound names.
    ///
    /// Its turn id, message id or revision changed after the bound was frozen, so the text this
    /// batch was generated for is not the text the Session now holds at that position.
    UpperReplaced,
}

impl RulesPagingRefusal {
    /// Stable machine-readable code, safe for logs and diagnostics.
    pub(crate) fn code(self) -> &'static str {
        match self {
            Self::EqualInterval => "equal_interval",
            Self::InvertedInterval => "inverted_interval",
            Self::UpperReplaced => "upper_replaced",
        }
    }
}

/// Why one finished page may not be offered to the candidate owner.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RulesAcceptRefusal {
    /// The page did not cover its frozen bound, or it stopped in front of a gap.
    UpperNotReached,
    /// The acceptance names another Session than the page read.
    SessionMismatch,
    /// The acceptance starts from another position than the page did.
    SettledMismatch,
    /// The acceptance ends at another bound than the page walked to.
    UpperMismatch,
    /// The acceptance carries a different item set than the page admitted.
    ItemsMismatch,
    /// A candidate cites an item the page never admitted.
    ProvenanceOutsideBatch,
    /// The acceptance does not describe an interval that moves forward.
    IntervalNotAdvancing,
}

impl RulesAcceptRefusal {
    /// Stable machine-readable code, safe for logs and diagnostics.
    pub(crate) fn code(self) -> &'static str {
        match self {
            Self::UpperNotReached => "upper_not_reached",
            Self::SessionMismatch => "session_mismatch",
            Self::SettledMismatch => "settled_mismatch",
            Self::UpperMismatch => "upper_mismatch",
            Self::ItemsMismatch => "items_mismatch",
            Self::ProvenanceOutsideBatch => "provenance_outside_batch",
            Self::IntervalNotAdvancing => "interval_not_advancing",
        }
    }
}

/// The bounded interval one batch read, and the range it read it from.
///
/// The page is the only thing that may state what was read: the Session, the position it started
/// from, the frozen bound it walked to and the identities it admitted are filled by
/// [`page_batch`] from its own arguments and its own walk. A caller that builds the acceptance
/// must copy those facts, and [`acceptable_batch`] refuses any acceptance that disagrees with
/// them, so an acceptance can never self-report a range it was not generated from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RulesPagedBatch {
    /// Session the page was read from.
    pub(crate) session_id: String,
    /// The position the page started from; `None` for a Session nothing has settled yet.
    pub(crate) settled: Option<RulesCursorPoint>,
    /// The frozen upper bound the page walked to.
    pub(crate) upper: RulesCursorPoint,
    /// The admitted items, in authoritative order.
    pub(crate) items: Vec<RulesInputItem>,
    /// The identity of every admitted item, in the same order as [`Self::items`].
    ///
    /// It is the set an acceptance has to name exactly, and the set a candidate may cite.
    pub(crate) admitted: Vec<RulesItemIdentity>,
    /// The turns excluded whole because their own text exceeded the per-item bound.
    pub(crate) excluded_overlong: Vec<RulesItemIdentity>,
    /// The position of the turn that stopped the walk, when the interval has a hole.
    pub(crate) stopped_before_gap: Option<RulesItemIdentity>,
    /// True when the walk covered the frozen upper bound itself.
    pub(crate) reached_upper: bool,
    /// What the eligibility projection answered for every turn this walk looked at.
    ///
    /// It is reporting only, and the page's own facts never depend on it: no acceptance reads it,
    /// no identity comparison includes it, and a replay over the same interval recomputes it from
    /// the same turns. A caller that reports "why was this Session not learned" reads it here
    /// instead of scanning the turns a second time.
    pub(crate) counters: RulesInputCounters,
}

/// Why one batch produced no acceptance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RulesScanFailure {
    /// The generation service failed.
    ServiceFailure,
    /// The generation call exceeded its own bound.
    Timeout,
    /// The run was cancelled, for example by a shutdown.
    Cancelled,
    /// A whole-output validation failure: the input it was derived from stays pending.
    ValidationFailed,
    /// The source snapshot the batch was read from is no longer the current one.
    SourceSnapshotStale,
    /// The bound deferred admitted input: nothing was sent, so nothing is settled.
    BudgetDeferred,
    /// A stored turn the source could not read, decode or attribute to its Session.
    ///
    /// It is retryable like every other batch-level failure, because a record this build could not
    /// prove is not a confirmed bad input: the position stops the batch, the interval stays
    /// pending, and nothing is skipped past it.
    SourceUnreadable {
        /// The identity the source reported for the record it could not prove.
        identity: RulesItemIdentity,
    },
    /// One confirmed input is unreadable in every attempt and may be skipped.
    ///
    /// This is the only failure that may move past an item, it is only allowed after the caller's
    /// retry ceiling is reached, and it carries the identity and the attempt count so the skip is
    /// traceable.
    SingleBadInput {
        /// The turn that is being skipped.
        identity: RulesItemIdentity,
        /// How many attempts were spent on it before the skip.
        attempts: u32,
    },
}

/// Whether a failed batch leaves its interval to be offered again.
///
/// Every batch-level failure does, so the caller must not call the acceptance at all. A
/// [`RulesScanFailure::SingleBadInput`] does not: it is the one failure a caller may answer with
/// a recorded skip instead of a retry.
pub(crate) fn failure_leaves_interval(failure: &RulesScanFailure) -> bool {
    match failure {
        RulesScanFailure::ServiceFailure
        | RulesScanFailure::Timeout
        | RulesScanFailure::Cancelled
        | RulesScanFailure::ValidationFailed
        | RulesScanFailure::SourceSnapshotStale
        | RulesScanFailure::BudgetDeferred
        | RulesScanFailure::SourceUnreadable { .. } => true,
        RulesScanFailure::SingleBadInput { .. } => false,
    }
}

/// Whether the attempts recorded for one bad input reached the caller's ceiling.
///
/// The ceiling is supplied by the caller and is never a constant of this layer: how many retries
/// are too many is a product decision, and a hardcoded number here would silently become one. An
/// identity with no recorded attempt is never skipped, so a skip can only follow at least one
/// recorded failure. `attempts` is monotonic in the store, so this comparison cannot flip back.
pub(crate) fn should_skip_bad_input(record: Option<&BadInputRecord>, ceiling: u32) -> bool {
    record.map_or(false, |record| record.attempts >= ceiling)
}

/// What the candidate owner settled for one batch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RulesAcceptOutcome {
    /// The batch was accepted and the stored record is at this revision.
    ///
    /// This is the only outcome that moves a caller's settled position.
    Applied {
        /// Current sidecar revision after the acceptance.
        revision: u64,
    },
    /// The range was already settled: the store wrote nothing and nothing advanced.
    ///
    /// A replay is never progress and never a second unit of billing. It answers the caller's own
    /// earlier acceptance, so the caller's settled position has to stay where it is.
    Replayed {
        /// Current sidecar revision, unchanged by the replay.
        revision: u64,
    },
    /// Another writer moved the record; the caller's expectation did not hold.
    Conflict {
        /// Revision this call observed, `None` when the record does not exist.
        observed_revision: Option<u64>,
    },
    /// The Session is durably recorded as unverifiable and this call changed nothing.
    Unverifiable {
        /// The Session that cannot be continued.
        session_id: String,
    },
    /// The acceptance was refused; the code names the reason and nothing was written.
    Refused(&'static str),
}

/// The authoritative revision of one persisted user record.
///
/// A 64-character lowercase hex SHA-256 digest over `message_id`, `timestamp` and `content`, in
/// that order, NUL-separated. It is a fingerprint of the record and never a copy of its text, so
/// the identity that carries it can be persisted without a second transcript.
pub(crate) fn turn_revision(turn: &DialogTurnData) -> String {
    let mut hasher = Sha256::new();
    hasher.update(turn.user_message.id.as_bytes());
    hasher.update([0u8]);
    hasher.update(turn.user_message.timestamp.to_string().as_bytes());
    hasher.update([0u8]);
    hasher.update(turn.user_message.content.as_bytes());
    hex::encode(hasher.finalize())
}

/// The cursor point one stored turn is named by.
pub(crate) fn turn_point(turn: &DialogTurnData) -> RulesCursorPoint {
    RulesCursorPoint {
        turn_index: turn.turn_index,
        turn_id: turn.turn_id.clone(),
        message_id: turn.user_message.id.clone(),
        revision: turn_revision(turn),
    }
}

/// The stable identity of one stored turn, the key an exclusion or a skip is recorded under.
pub(crate) fn turn_identity(turn: &DialogTurnData) -> RulesItemIdentity {
    RulesItemIdentity {
        session_id: turn.session_id.clone(),
        turn_index: turn.turn_index,
        turn_id: turn.turn_id.clone(),
        message_id: turn.user_message.id.clone(),
        revision: turn_revision(turn),
    }
}

/// Whether a settled point still names the record it named.
///
/// The point has to exist in the Session, at its own index, with the same turn id, the same
/// message id and the same authoritative revision. A missing index is
/// [`RulesUnverifiableReason::SettledTurnMissing`]; any other disagreement is
/// [`RulesUnverifiableReason::RevisionChanged`], because the record at that position is no
/// longer the one the cursor settled on. There is no third answer and no fallback: a caller that
/// cannot verify must rebase the Session rather than guess a position.
pub(crate) fn verify_session_cursor(
    turns: &[DialogTurnData],
    settled: Option<&RulesCursorPoint>,
) -> SessionCursorVerification {
    let Some(settled) = settled else {
        return SessionCursorVerification::Verified;
    };
    let Some(turn) = turns
        .iter()
        .find(|turn| turn.turn_index == settled.turn_index)
    else {
        return SessionCursorVerification::NeedsRebase(
            RulesUnverifiableReason::SettledTurnMissing,
        );
    };
    let current = turn_point(turn);
    if current.turn_id == settled.turn_id
        && current.message_id == settled.message_id
        && current.revision == settled.revision
    {
        SessionCursorVerification::Verified
    } else {
        SessionCursorVerification::NeedsRebase(RulesUnverifiableReason::RevisionChanged)
    }
}

/// Freezes the upper bound of the batch one Session is about to generate.
///
/// The bound is the last turn index the walk can reach from the settled position without crossing
/// a gap and without exceeding the item or byte bound, or `None` when the Session has nothing
/// left to read or when its very next turn is a gap. A turn that costs no budget - one excluded
/// whole for its own length, one that is not a user dialog - can still be the bound, which is
/// what keeps a page over the same interval able to reach it.
///
/// A bound this function returns always moves forward: the walk starts at the position after the
/// settled cursor, so `upper.turn_index > settled.turn_index` holds for every `Some` it answers.
/// That is why a frozen bound can never be the equal or inverted interval [`page_batch`] refuses.
pub(crate) fn freeze_upper_bound(
    turns: &[DialogTurnData],
    settled: Option<&RulesCursorPoint>,
    bounds: &RulesCursorBounds,
) -> Option<RulesCursorPoint> {
    let by_index = index_turns(turns);
    let mut index = next_index(settled, &by_index)?;
    let mut items = 0usize;
    let mut total_bytes = 0usize;
    let mut upper: Option<&DialogTurnData> = None;
    loop {
        let Some(turn) = by_index.get(&index) else {
            break;
        };
        if costs_budget(turn, bounds) {
            let bytes = turn.user_message.content.len();
            if items + 1 > bounds.max_items || total_bytes + bytes > bounds.max_total_bytes {
                break;
            }
            items += 1;
            total_bytes += bytes;
        }
        upper = Some(*turn);
        index = match index.checked_add(1) {
            Some(next) => next,
            None => break,
        };
    }
    upper.map(turn_point)
}

/// Reads the bounded interval between two cursors of one Session.
///
/// The interval is exclusive at the settled position and inclusive at the frozen upper bound. A
/// gap stops the walk before it, an overlong turn is excluded whole and named, and an admitted
/// item the item or byte bound cannot take is left pending. [`RulesPagedBatch::reached_upper`]
/// states whether the bound itself was covered; a caller must not accept a batch that did not
/// reach it, and [`acceptable_batch`] is the guard that enforces it.
///
/// An interval that cannot advance is refused instead of being read: [`RulesPagingRefusal`] names
/// the equal, the inverted and the replaced-upper case, and no refusal path can report a covered
/// batch. A frozen bound names a record by identity as well as by position, so a turn replaced at
/// the bound after the freeze refuses the page instead of settling text nobody generated for.
pub(crate) fn page_batch(
    turns: &[DialogTurnData],
    session: &RulesSessionProvenance,
    settled: Option<&RulesCursorPoint>,
    upper: &RulesCursorPoint,
    bounds: &RulesCursorBounds,
) -> Result<RulesPagedBatch, RulesPagingRefusal> {
    let learning = bounds.learning();
    let by_index = index_turns(turns);
    let mut page = RulesPagedBatch {
        session_id: session.session_id.clone(),
        settled: settled.cloned(),
        upper: upper.clone(),
        items: Vec::new(),
        admitted: Vec::new(),
        excluded_overlong: Vec::new(),
        stopped_before_gap: None,
        reached_upper: false,
        counters: RulesInputCounters::default(),
    };
    let Some(mut index) = next_index(settled, &by_index) else {
        // The Session holds no turn at all, so this batch can cover nothing and must not be
        // accepted. That is a property of the read, not of the interval's direction.
        return Ok(page);
    };
    if let Some(settled) = settled {
        if upper.turn_index < settled.turn_index {
            return Err(RulesPagingRefusal::InvertedInterval);
        }
        if upper.turn_index == settled.turn_index {
            return Err(RulesPagingRefusal::EqualInterval);
        }
    }
    if upper.turn_index < index {
        // The bound is behind the first position this read can continue from, so the interval
        // covers nothing whichever way the settled cursor is spelled.
        return Err(RulesPagingRefusal::InvertedInterval);
    }
    let mut items = 0usize;
    let mut total_bytes = 0usize;
    loop {
        let Some(turn) = by_index.get(&index) else {
            page.stopped_before_gap = Some(gap_identity(&session.session_id, index));
            return Ok(page);
        };
        if index == upper.turn_index && turn_point(turn) != *upper {
            // The frozen bound names a record by identity, not by position alone. A turn replaced
            // at the same index is text this batch was never generated for, so covering the bound
            // would settle a range nobody read.
            return Err(RulesPagingRefusal::UpperReplaced);
        }
        match project_turn(turn, session, &learning) {
            Ok(item) => {
                page.counters.scanned += 1;
                page.counters.admitted += 1;
                if admission_provenance(turn) == ProvenanceRead::Missing {
                    page.counters.admitted_unattested += 1;
                }
                if items + 1 > bounds.max_items
                    || total_bytes + item.raw_bytes > bounds.max_total_bytes
                {
                    // Admitted but deferred: the caller leaves the interval unsettled.
                    return Ok(page);
                }
                items += 1;
                total_bytes += item.raw_bytes;
                page.admitted.push(turn_identity(turn));
                page.items.push(item);
            }
            Err(rejection) => {
                page.counters.scanned += 1;
                page.counters.record(&rejection);
                if rejection.reason == RulesInputRejectionReason::OverlongItem {
                    page.excluded_overlong.push(turn_identity(turn));
                }
                // A refusal is a deterministic fact of this turn's own record, so it is not learning
                // material and it is not a gap: it consumes no budget and the walk continues past it.
                // It is counted rather than dropped, because "read and refused" is a different
                // answer to a user than "nothing to read".
            }
        }
        if index == upper.turn_index {
            page.reached_upper = true;
            return Ok(page);
        }
        index = match index.checked_add(1) {
            Some(next) => next,
            None => return Ok(page),
        };
    }
}

/// Turns one read of the Session source into the page over the same interval.
///
/// [`page_batch`] does the walk; this function is what keeps the read's own stop reasons from being
/// swallowed. A read that deferred, hit its own IO ceiling, stopped at a catalog hole, or stopped
/// at a record it could not prove never yields a page that covers its bound:
/// [`RulesPagedBatch::reached_upper`] is false and
/// [`RulesPagedBatch::stopped_before_gap`] names the position the walk stopped at. A record the
/// source could not prove is named by its full identity, so the caller can trace it and retry the
/// same interval; a deferred or missing position is named by its position, and the reason itself
/// comes from [`interval_failure`].
///
/// The page's range still comes from the caller's cursors, so [`acceptable_batch`] binds an
/// acceptance to this page exactly as it binds one over [`page_batch`].
pub(crate) fn paged_interval(
    read: &SessionIntervalRead,
    session: &RulesSessionProvenance,
    settled: Option<&RulesCursorPoint>,
    upper: &RulesCursorPoint,
    bounds: &RulesCursorBounds,
) -> Result<RulesPagedBatch, RulesPagingRefusal> {
    let mut page = page_batch(&read.turns, session, settled, upper, bounds)?;
    let stopped = read_stopped(read);
    if stopped {
        // The read stopped inside the interval, so this page cannot have covered its bound even if
        // the turns it did return happen to end there.
        page.reached_upper = false;
    }
    if let Some(identity) = read.unreadable.first() {
        page.stopped_before_gap = Some(identity.clone());
    } else if let Some(gap) = &read.gap {
        page.stopped_before_gap = Some(gap.clone());
    } else if (read.deferred || read.raw_limit_reached) && page.stopped_before_gap.is_none() {
        if let Some(position) = deferred_position(read, settled) {
            page.stopped_before_gap = Some(gap_identity(&session.session_id, position));
        }
    }
    Ok(page)
}

/// Whether the source read stopped somewhere inside the interval it was asked for.
///
/// Both deferrals - the learning budget and the read's own IO ceiling - count, because neither
/// covers the upper bound; so do a hole and a record the source could not prove.
fn read_stopped(read: &SessionIntervalRead) -> bool {
    read.deferred
        || read.raw_limit_reached
        || read.gap.is_some()
        || !read.unreadable.is_empty()
}

/// The failure one read of the Session source leaves behind, if any.
///
/// [`RulesScanFailure::BudgetDeferred`] covers both deferrals - the learning budget and the read's
/// own IO ceiling - and, like [`RulesScanFailure::SourceUnreadable`], it leaves the interval to be
/// offered again. A catalog hole or a readable stop answers `None`, because there is nothing to
/// retry and nothing to skip, so the caller stops the Session where the source did.
///
/// The page is checked for the one contradiction the two calls cannot produce together: a page that
/// covered its bound while the read reported a stop came from another read of another snapshot, so
/// it is [`RulesScanFailure::SourceSnapshotStale`] and must never be accepted.
pub(crate) fn interval_failure(
    read: &SessionIntervalRead,
    page: &RulesPagedBatch,
) -> Option<RulesScanFailure> {
    if page.reached_upper && read_stopped(read) {
        return Some(RulesScanFailure::SourceSnapshotStale);
    }
    if read.deferred || read.raw_limit_reached {
        return Some(RulesScanFailure::BudgetDeferred);
    }
    read.unreadable
        .first()
        .cloned()
        .map(|identity| RulesScanFailure::SourceUnreadable { identity })
}

/// The position a deferred read stopped in front of.
///
/// The read returns every turn it read, so the turn it could not take is the one right after the
/// last of them. Only a read that deferred before it could return its very first turn - a bound of
/// zero on a Session with no settled position - leaves the position unknown, and a batch that
/// stopped there is unacceptable either way.
fn deferred_position(
    read: &SessionIntervalRead,
    settled: Option<&RulesCursorPoint>,
) -> Option<usize> {
    if let Some(turn) = read.turns.last() {
        return turn.turn_index.checked_add(1);
    }
    settled.and_then(|point| point.turn_index.checked_add(1))
}

/// Whether one finished page may settle on its own, without a generation behind it.
///
/// A page that covered its frozen bound, stopped in front of nothing and admitted no item at all
/// carries no learning material: every turn inside the interval it read was refused by a
/// deterministic fact of its own persisted record - a denied submission kind, a known
/// system-generated marker, an empty text, a missing id, or a text excluded whole for its own
/// length. Nothing about such an interval depends on a model, so a caller may accept it directly
/// instead of re-reading the same refusals on every later pass. The acceptance is an ordinary one,
/// fenced by the same bound and the same page facts as any other, so it can never name a range the
/// page did not read.
///
/// A page that did not cover its bound, or that stopped in front of a gap or a record the source
/// could not prove, is never this: input it did not read stays pending, and settling it would skip
/// past input nobody processed.
pub(crate) fn settles_without_generation(page: &RulesPagedBatch) -> bool {
    page.reached_upper
        && page.stopped_before_gap.is_none()
        && page.admitted.is_empty()
        && page.items.is_empty()
}

/// Whether one finished page may be offered to the candidate owner at all.
///
/// The page states what was read and the acceptance has to agree with it, field by field, because
/// an acceptance that could name its own range would let a caller settle input nobody generated a
/// batch for. The checks run in this order and every one of them answers before the store is
/// touched:
///
/// 1. the page has to have covered its frozen bound and must not have stopped in front of a gap,
///    because a partial read must never settle the input it did not read;
/// 2. the acceptance has to name the Session the page read;
/// 3. it has to start from the position the page started from, `None` included;
/// 4. it has to end at the bound the page walked to;
/// 5. its item set has to be exactly the page's admitted identities - nothing missing, nothing
///    extra, no duplicate;
/// 6. every candidate may cite only identities the page admitted;
/// 7. the interval has to move forward, because a batch that covers nothing is not progress.
pub(crate) fn acceptable_batch(
    page: &RulesPagedBatch,
    acceptance: &RulesBatchAcceptance,
) -> Result<(), RulesAcceptRefusal> {
    if !page.reached_upper || page.stopped_before_gap.is_some() {
        return Err(RulesAcceptRefusal::UpperNotReached);
    }
    if acceptance.session_id != page.session_id {
        return Err(RulesAcceptRefusal::SessionMismatch);
    }
    if acceptance.settled.as_ref() != page.settled.as_ref() {
        return Err(RulesAcceptRefusal::SettledMismatch);
    }
    if acceptance.upper != page.upper {
        return Err(RulesAcceptRefusal::UpperMismatch);
    }
    if !same_admitted_set(&page.admitted, &acceptance.items) {
        return Err(RulesAcceptRefusal::ItemsMismatch);
    }
    for candidate in &acceptance.candidates {
        for identity in &candidate.provenance {
            if !page.admitted.contains(identity) {
                return Err(RulesAcceptRefusal::ProvenanceOutsideBatch);
            }
        }
    }
    if let Some(settled) = &acceptance.settled {
        if acceptance.upper.turn_index <= settled.turn_index {
            return Err(RulesAcceptRefusal::IntervalNotAdvancing);
        }
    }
    Ok(())
}

/// Whether two identity lists name the same set of items, each exactly once.
///
/// Order is deliberately not compared: a caller may hand the batch's items back in another order,
/// and the store compares them by membership. A duplicate is a mismatch even when every listed
/// identity was admitted, because a repeated item would claim the batch carried input twice.
fn same_admitted_set(page: &[RulesItemIdentity], items: &[RulesItemIdentity]) -> bool {
    if page.len() != items.len() {
        return false;
    }
    let mut matched = vec![false; page.len()];
    for identity in items {
        match page.iter().position(|candidate| candidate == identity) {
            Some(index) if !matched[index] => matched[index] = true,
            _ => return false,
        }
    }
    true
}

/// Accepts one finished batch through the sidecar store, mapping its outcome one to one.
///
/// The page is checked first: a batch that did not cover its bound, that stopped in front of a
/// gap, or an acceptance that disagrees with the page it was generated from - another Session,
/// another start, another bound, another item set, a candidate citing an item the page never
/// admitted - answers its own [`RulesAcceptRefusal`] code without touching the store. The range a
/// batch settles is therefore always the range the page read, never one the acceptance states
/// about itself.
///
/// Only [`RulesAcceptOutcome::Applied`] is progress; [`RulesAcceptOutcome::Replayed`] means the
/// store already held this range and wrote nothing, so the caller's settled position must not
/// move. A late replay carrying a candidate or an exclusion the store does not already hold is
/// refused `already_settled`, and a storage failure is reported as
/// [`RulesAcceptOutcome::Refused`] with the store's own stable error code, so a failed write can
/// never be mistaken for progress.
pub(crate) async fn accept_scan_batch(
    store: &RulesSidecarStore,
    scope: &str,
    expectation: &RulesSidecarExpectation,
    page: &RulesPagedBatch,
    acceptance: &RulesBatchAcceptance,
) -> RulesAcceptOutcome {
    match acceptable_batch(page, acceptance) {
        Ok(()) => {}
        Err(refusal) => return RulesAcceptOutcome::Refused(refusal.code()),
    }
    match store.accept_batch(scope, expectation, acceptance).await {
        Ok(RulesSidecarOutcome::Applied { revision }) => {
            RulesAcceptOutcome::Applied { revision }
        }
        Ok(RulesSidecarOutcome::Replayed { revision }) => {
            RulesAcceptOutcome::Replayed { revision }
        }
        Ok(RulesSidecarOutcome::Conflict { observed_revision }) => {
            RulesAcceptOutcome::Conflict { observed_revision }
        }
        Ok(RulesSidecarOutcome::Unverifiable { session_id }) => {
            RulesAcceptOutcome::Unverifiable { session_id }
        }
        Ok(RulesSidecarOutcome::Rejected(refusal)) => RulesAcceptOutcome::Refused(refusal.code()),
        Err(error) => RulesAcceptOutcome::Refused(error.code()),
    }
}

/// Records one failed attempt on one item through the sidecar store.
///
/// The count is the store's and grows monotonically, so it survives a restart and can be compared
/// against the caller's own ceiling later. The reason code is a stable token, never user text.
/// This wrapper maps the store outcome exactly like [`accept_scan_batch`], so an attempt is only
/// ever booked when the store actually recorded it.
pub(crate) async fn record_bad_input(
    store: &RulesSidecarStore,
    scope: &str,
    expectation: &RulesSidecarExpectation,
    session_id: &str,
    identity: &RulesItemIdentity,
    reason_code: &str,
) -> RulesAcceptOutcome {
    match store
        .record_bad_input(scope, expectation, session_id, identity, reason_code)
        .await
    {
        Ok(RulesSidecarOutcome::Applied { revision }) => {
            RulesAcceptOutcome::Applied { revision }
        }
        Ok(RulesSidecarOutcome::Replayed { revision }) => {
            RulesAcceptOutcome::Replayed { revision }
        }
        Ok(RulesSidecarOutcome::Conflict { observed_revision }) => {
            RulesAcceptOutcome::Conflict { observed_revision }
        }
        Ok(RulesSidecarOutcome::Unverifiable { session_id }) => {
            RulesAcceptOutcome::Unverifiable { session_id }
        }
        Ok(RulesSidecarOutcome::Rejected(refusal)) => RulesAcceptOutcome::Refused(refusal.code()),
        Err(error) => RulesAcceptOutcome::Refused(error.code()),
    }
}

/// Indexes one read of a Session's turns by their persisted position.
///
/// The first record of an index is the one that index means: a Session that stored two turns at
/// one position is already corrupt, and picking one of them deterministically is not a repair.
fn index_turns(turns: &[DialogTurnData]) -> BTreeMap<usize, &DialogTurnData> {
    let mut by_index = BTreeMap::new();
    for turn in turns {
        by_index.entry(turn.turn_index).or_insert(turn);
    }
    by_index
}

/// The first index a walk of this interval may read, or `None` when there is none.
///
/// A settled position continues at the next index, because the settled turn itself is already
/// accepted. A Session with no settled position starts at its first stored turn: there is no
/// earlier record to be contiguous with, and a pruned front of a long Session is not a hole this
/// walk may stall on forever.
fn next_index(
    settled: Option<&RulesCursorPoint>,
    by_index: &BTreeMap<usize, &DialogTurnData>,
) -> Option<usize> {
    match settled {
        Some(point) => point.turn_index.checked_add(1),
        None => by_index.keys().next().copied(),
    }
}

/// Whether one turn consumes batch budget, as far as this layer can tell without the Session.
///
/// It is the projection's item-shape predicate minus the facts only the Session carries. It never
/// has to be exact in the permissive direction: a turn this answers `true` for and the projection
/// then refuses costs the freeze a budget slot the page still has, so the page reaches the bound
/// the freeze named. The reverse - a turn the page counts and this predicate misses - cannot
/// happen for a user dialog with an id, a non-blank text and a length inside the per-item bound.
fn costs_budget(turn: &DialogTurnData, bounds: &RulesCursorBounds) -> bool {
    turn.kind == DialogTurnKind::UserDialog
        && !turn.user_message.id.is_empty()
        && !turn.user_message.content.trim().is_empty()
        && turn.user_message.content.len() <= bounds.max_item_bytes
}

/// The identity of a turn that is not there.
///
/// Only the position is known: a missing turn carries no turn id, no message id and no revision,
/// so those stay empty rather than being invented from a neighbour.
fn gap_identity(session_id: &str, turn_index: usize) -> RulesItemIdentity {
    RulesItemIdentity {
        session_id: session_id.to_owned(),
        turn_index,
        turn_id: String::new(),
        message_id: String::new(),
        revision: String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use openbitfun_core_types::user_message_provenance::{
        UserMessageProvenance, UserMessageSubmissionKind,
        CURRENT_USER_MESSAGE_PROVENANCE_SCHEMA_VERSION, USER_MESSAGE_PROVENANCE_METADATA_KEY,
    };
    use openbitfun_core_types::SessionKind;
    use openbitfun_services_core::session::{TurnStatus, UserMessageData};
    use openbitfun_services_core::workspace_intelligence_rules_sidecar::{
        PendingRuleCandidate, RulesFrozenBound,
    };
    use serde_json::json;

    const WORKSPACE: &str = "workspace-a";
    const SESSION: &str = "session-1";
    const SCOPE: &str = "workspace-a:local";

    /// One eligible direct desktop-UI turn at one persisted position.
    fn turn(index: usize, text: &str) -> DialogTurnData {
        let provenance = UserMessageProvenance {
            schema_version: CURRENT_USER_MESSAGE_PROVENANCE_SCHEMA_VERSION,
            kind: UserMessageSubmissionKind::DesktopUi,
        };
        let stamp = 1_000 + index as u64;
        DialogTurnData {
            published_figures: Default::default(),
            turn_id: format!("turn-{index}"),
            turn_index: index,
            session_id: SESSION.to_owned(),
            timestamp: stamp,
            kind: DialogTurnKind::UserDialog,
            agent_type: Some("coder".to_owned()),
            user_message: UserMessageData {
                id: format!("message-{index}"),
                content: text.to_owned(),
                timestamp: stamp,
                metadata: Some(json!({
                    USER_MESSAGE_PROVENANCE_METADATA_KEY: provenance.encode(),
                })),
            },
            model_rounds: Vec::new(),
            start_time: stamp,
            end_time: Some(stamp + 1),
            duration_ms: Some(1),
            token_usage: None,
            finish_reason: None,
            has_final_response: Some(true),
            error: None,
            error_detail: None,
            recovery: None,
            recovery_epoch: None,
            status: TurnStatus::Completed,
        }
    }

    /// One persisted user dialog turn the eligibility projection refuses.
    ///
    /// A turn with no provenance record at all is admitted, so a fixture that needs a refusal names
    /// a kind on the deny list; `bot` is one no human act produces.
    fn denied_turn(index: usize, text: &str) -> DialogTurnData {
        let mut turn = turn(index, text);
        let provenance = UserMessageProvenance {
            schema_version: CURRENT_USER_MESSAGE_PROVENANCE_SCHEMA_VERSION,
            kind: UserMessageSubmissionKind::Bot,
        };
        turn.user_message.metadata = Some(json!({
            USER_MESSAGE_PROVENANCE_METADATA_KEY: provenance.encode(),
        }));
        turn
    }

    /// A run of eligible turns, one prompt each.
    fn turns(count: usize) -> Vec<DialogTurnData> {
        (0..count)
            .map(|index| turn(index, &format!("prompt {index}")))
            .collect()
    }

    /// The persisted scope facts of this Session.
    fn provenance() -> RulesSessionProvenance {
        RulesSessionProvenance {
            workspace_id: WORKSPACE.to_owned(),
            session_id: SESSION.to_owned(),
            session_scope_matches: true,
            session_kind: SessionKind::Standard,
            has_parent_relationship: false,
        }
    }

    /// Bounds with an item ceiling, a byte ceiling and a Session ceiling.
    fn bounds(
        max_items: usize,
        max_total_bytes: usize,
        max_item_bytes: usize,
    ) -> RulesCursorBounds {
        RulesCursorBounds {
            max_sessions: 8,
            max_items,
            max_total_bytes,
            max_item_bytes,
        }
    }

    /// The indices one page admitted, in order.
    fn admitted(page: &RulesPagedBatch) -> Vec<usize> {
        page.items.iter().map(|item| item.turn_index).collect()
    }

    /// One acceptance over the interval `settled..=upper` of this Session.
    fn acceptance(
        settled: Option<RulesCursorPoint>,
        upper: RulesCursorPoint,
        items: Vec<RulesItemIdentity>,
        candidates: Vec<PendingRuleCandidate>,
    ) -> RulesBatchAcceptance {
        RulesBatchAcceptance {
            session_id: SESSION.to_owned(),
            settled,
            upper,
            items,
            candidates,
            excluded_overlong: Vec::new(),
            skipped_bad_inputs: Vec::new(),
            control_generation: 1,
            model_id: "model-1".to_owned(),
            source_revision: turn_revision(&turn(0, "prompt 0")),
        }
    }

    /// Blocks the regression where the revision is a recovery counter: a recovery that changes
    /// nothing would rebase the Session, and an edit that changes the text would go unnoticed.
    #[test]
    fn the_revision_is_a_content_digest_of_the_persisted_record() {
        let base = turn(0, "always run the focused test first");
        let revision = turn_revision(&base);
        assert_eq!(revision.len(), 64, "a SHA-256 digest is 64 hex characters");
        assert!(
            revision
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)),
            "the digest is lowercase hex, the shape the sidecar validates"
        );
        assert_eq!(revision, turn_revision(&base), "the digest is deterministic");

        // A recovery epoch that moves without an edit must not move the revision.
        let mut recovered = base.clone();
        recovered.recovery_epoch = Some(9);
        assert_eq!(turn_revision(&recovered), revision);

        // An edit that keeps the identity must move it.
        let mut edited = base.clone();
        edited.user_message.content = "always run the whole suite first".to_owned();
        assert_ne!(turn_revision(&edited), revision);

        // The timestamp and the message id are part of the fingerprint too.
        let mut retimed = base.clone();
        retimed.user_message.timestamp += 1;
        assert_ne!(turn_revision(&retimed), revision);
        let mut reidentified = base.clone();
        reidentified.user_message.id = "message-other".to_owned();
        assert_ne!(turn_revision(&reidentified), revision);
    }

    /// Blocks the regression where two fields digest into the same bytes because the separator is
    /// missing: `ab` + `c` must not fingerprint as `a` + `bc`.
    #[test]
    fn the_revision_separates_its_fields() {
        let mut first = turn(0, "x");
        first.user_message.id = "ab".to_owned();
        first.user_message.content = "c".to_owned();
        let mut second = turn(0, "x");
        second.user_message.id = "a".to_owned();
        second.user_message.content = "bc".to_owned();
        assert_ne!(turn_revision(&first), turn_revision(&second));
    }

    /// Blocks the regression where a settled point is trusted after the record it named was
    /// replaced by another one at the same position.
    #[test]
    fn a_settled_point_that_names_another_record_needs_a_rebase() {
        let stored = turns(4);
        let settled = turn_point(&stored[2]);
        assert_eq!(
            verify_session_cursor(&stored, Some(&settled)),
            SessionCursorVerification::Verified
        );

        let mut another_turn_id = stored.clone();
        another_turn_id[2].turn_id = "turn-other".to_owned();
        assert_eq!(
            verify_session_cursor(&another_turn_id, Some(&settled)),
            SessionCursorVerification::NeedsRebase(RulesUnverifiableReason::RevisionChanged)
        );

        let mut another_message = stored.clone();
        another_message[2].user_message.id = "message-other".to_owned();
        assert_eq!(
            verify_session_cursor(&another_message, Some(&settled)),
            SessionCursorVerification::NeedsRebase(RulesUnverifiableReason::RevisionChanged)
        );

        let mut removed = stored;
        removed.remove(2);
        assert_eq!(
            verify_session_cursor(&removed, Some(&settled)),
            SessionCursorVerification::NeedsRebase(
                RulesUnverifiableReason::SettledTurnMissing
            )
        );
    }

    /// Blocks the regression where the freeze names a bound the page cannot reach, which would
    /// leave the interval permanently unsettled and re-send the same input forever.
    #[test]
    fn a_frozen_bound_is_always_reachable_by_a_page_of_the_same_interval() {
        let mut stored = turns(6);
        // One turn excluded for its own length and one the projection refuses.
        stored[1].user_message.content = "x".repeat(64);
        stored[3] = denied_turn(3, "prompt 3");
        let frozen = bounds(3, 1_024, 16);

        let upper = freeze_upper_bound(&stored, None, &frozen).expect("the interval freezes");
        assert_eq!(
            upper.turn_index, 3,
            "the freeze cannot see the refused turn's provenance, so it counts it: a smaller \
             bound, never a larger one"
        );

        let page = page_batch(&stored, &provenance(), None, &upper, &frozen)
            .expect("the bound the freeze named is a forward interval");
        assert_eq!(admitted(&page), vec![0, 2]);
        assert_eq!(
            page.excluded_overlong
                .iter()
                .map(|excluded| excluded.turn_index)
                .collect::<Vec<_>>(),
            vec![1]
        );
        assert!(page.stopped_before_gap.is_none(), "a refusal is not a gap");
        assert!(
            page.reached_upper,
            "the page covers the bound the freeze named"
        );
    }

    /// Blocks the regression where the freeze crosses a hole, which would let one batch settle
    /// input that lies behind a turn nobody could read.
    #[test]
    fn a_freeze_stops_in_front_of_a_gap() {
        let stored = vec![turn(0, "prompt 0"), turn(1, "prompt 1"), turn(3, "prompt 3")];
        let frozen = freeze_upper_bound(&stored, None, &bounds(16, 1_024, 64))
            .expect("the readable prefix freezes");
        assert_eq!(frozen.turn_index, 1, "the bound stops before the hole");

        let ahead = turn_point(&stored[0]);
        let from_ahead = freeze_upper_bound(&stored, Some(&ahead), &bounds(16, 1_024, 64))
            .expect("the interval still has a readable turn");
        assert_eq!(from_ahead.turn_index, 1, "the hole still bounds the walk");

        let past_the_hole = turn_point(&turn(4, "prompt 4"));
        assert!(
            freeze_upper_bound(&stored, Some(&past_the_hole), &bounds(16, 1_024, 64)).is_none(),
            "nothing is offered from behind the hole"
        );
    }

    /// Blocks the regression where a frozen bound does not move forward, which the store refuses
    /// and a page cannot read.
    #[test]
    fn a_frozen_bound_always_moves_forward_of_the_settled_position() {
        let stored = turns(4);
        let settled = turn_point(&stored[1]);
        let upper = freeze_upper_bound(&stored, Some(&settled), &bounds(16, 1_024, 64))
            .expect("the tail freezes");
        assert!(
            upper.turn_index > settled.turn_index,
            "a bound at or behind the settled position would cover nothing"
        );
        let page =
            page_batch(&stored, &provenance(), Some(&settled), &upper, &bounds(16, 1_024, 64))
                .expect("a forward interval is readable");
        assert!(page.reached_upper);
    }

    /// Blocks the regression where an exhausted budget is mistaken for an empty Session: a bound
    /// of zero has to admit nothing rather than reading everything.
    #[test]
    fn a_zero_item_bound_admits_nothing() {
        let stored = turns(3);
        assert!(freeze_upper_bound(&stored, None, &bounds(0, 1_024, 64)).is_none());
        let upper = turn_point(&stored[2]);
        let page = page_batch(&stored, &provenance(), None, &upper, &bounds(0, 1_024, 64))
            .expect("the interval itself moves forward");
        assert!(page.items.is_empty());
        assert!(
            !page.reached_upper,
            "an interval that admitted nothing was not covered"
        );
        let batch = acceptance(None, upper, Vec::new(), Vec::new());
        assert_eq!(
            acceptable_batch(&page, &batch),
            Err(RulesAcceptRefusal::UpperNotReached),
            "a page that reached nothing may not be accepted"
        );
    }

    /// Blocks the regression where an interval behind the settled position is reported as covered,
    /// so a caller could accept a batch that read nothing at all.
    #[test]
    fn an_inverted_interval_is_refused_instead_of_reported_as_reached() {
        let all = turns(6);
        let settled = turn_point(&all[3]);
        let upper = turn_point(&all[1]);
        assert_eq!(
            page_batch(&all, &provenance(), Some(&settled), &upper, &bounds(16, 1_024, 64)),
            Err(RulesPagingRefusal::InvertedInterval),
            "an interval behind the settled position covers nothing"
        );
        assert_eq!(
            RulesPagingRefusal::InvertedInterval.code(),
            "inverted_interval"
        );
    }

    /// Blocks the regression where a bound equal to the settled position is reported as covered,
    /// which would accept a zero-length batch as progress.
    #[test]
    fn an_equal_interval_is_refused() {
        let all = turns(6);
        let settled = turn_point(&all[3]);
        let upper = turn_point(&all[3]);
        assert_eq!(
            page_batch(&all, &provenance(), Some(&settled), &upper, &bounds(16, 1_024, 64)),
            Err(RulesPagingRefusal::EqualInterval),
            "an empty interval covers nothing"
        );
        assert_eq!(RulesPagingRefusal::EqualInterval.code(), "equal_interval");
    }

    /// Blocks a bound frozen before the first readable turn of a Session, which would page from a
    /// position the read cannot continue from.
    #[test]
    fn a_bound_behind_the_first_stored_turn_is_refused() {
        let stored = vec![turn(3, "prompt 3"), turn(4, "prompt 4")];
        let upper = turn_point(&turn(1, "prompt 1"));
        assert_eq!(
            page_batch(&stored, &provenance(), None, &upper, &bounds(16, 1_024, 64)),
            Err(RulesPagingRefusal::InvertedInterval)
        );
    }

    /// Blocks the regression where the walk follows a timestamp instead of the persisted order,
    /// which would page a later turn before an earlier one and settle a range nobody read.
    #[test]
    fn paging_follows_turn_index_not_timestamp() {
        let mut stored: Vec<DialogTurnData> = (0..5)
            .map(|index| {
                // Descending timestamps: the newest stamp belongs to the oldest turn.
                let mut turn = turn(index, &format!("prompt {index}"));
                turn.timestamp = 10_000 - index as u64;
                turn.user_message.timestamp = turn.timestamp;
                turn
            })
            .collect();
        stored.reverse();
        // The bound has to name the record the fixture actually stores: these turns carry their own
        // timestamps, so a bound built from a freshly minted turn would name another revision.
        let upper = turn_point(
            stored
                .iter()
                .find(|turn| turn.turn_index == 3)
                .expect("the fixture stores turn 3"),
        );
        let page = page_batch(&stored, &provenance(), None, &upper, &bounds(16, 1_024, 64))
            .expect("the interval moves forward");
        assert_eq!(
            admitted(&page),
            vec![0, 1, 2, 3],
            "the read order and the timestamps do not decide the page order"
        );
        assert!(page.reached_upper);
    }

    /// Blocks the regression where a failure is booked as progress.
    #[test]
    fn only_a_single_bad_input_leaves_the_interval() {
        for failure in [
            RulesScanFailure::ServiceFailure,
            RulesScanFailure::Timeout,
            RulesScanFailure::Cancelled,
            RulesScanFailure::BudgetDeferred,
            RulesScanFailure::ValidationFailed,
            RulesScanFailure::SourceSnapshotStale,
            RulesScanFailure::SourceUnreadable {
                identity: turn_identity(&turn(1, "prompt 1")),
            },
        ] {
            assert!(
                failure_leaves_interval(&failure),
                "a batch-level failure keeps the interval: {failure:?}"
            );
        }
        assert!(
            !failure_leaves_interval(&RulesScanFailure::SingleBadInput {
                identity: turn_identity(&turn(1, "prompt 1")),
                attempts: 3,
            }),
            "a confirmed single bad input is the one answer that may move past it"
        );
    }

    /// Blocks the regression where a page from one read is accepted against another read's
    /// interval: the contradiction between a covered page and a stopped read is reported as a
    /// stale snapshot, never as progress.
    #[test]
    fn a_covered_page_over_a_stopped_read_is_a_stale_snapshot() {
        let stored = turns(3);
        let upper = turn_point(&stored[2]);
        let page = page_batch(
            &stored,
            &provenance(),
            None,
            &upper,
            &bounds(16, 64 * 1024, 4 * 1024),
        )
        .expect("the interval moves forward");
        assert!(page.reached_upper, "the page covers its bound");
        let read = SessionIntervalRead {
            turns: Vec::new(),
            unreadable: Vec::new(),
            gap: None,
            deferred: true,
            raw_limit_reached: false,
            stores_no_turn: false,
        };
        assert_eq!(
            interval_failure(&read, &page),
            Some(RulesScanFailure::SourceSnapshotStale),
            "a covered page cannot come from a read that stopped early"
        );
    }

    /// Blocks the regression where the frozen bound is compared by position alone: a turn replaced
    /// at that position after the freeze is text this batch was never generated for, so the page is
    /// refused instead of being reported as covered.
    #[test]
    fn a_replaced_upper_is_refused_by_identity_not_by_position() {
        let stored = turns(6);
        let replaced = turn_point(&turn(5, "prompt 5 replaced"));
        assert_eq!(replaced.turn_index, 5, "the replaced turn keeps its position");
        assert_ne!(replaced.revision, turn_point(&stored[5]).revision);

        assert_eq!(
            page_batch(
                &stored,
                &provenance(),
                None,
                &replaced,
                &bounds(16, 64 * 1024, 4 * 1024)
            ),
            Err(RulesPagingRefusal::UpperReplaced),
            "a replaced bound is refused even when the whole interval was read"
        );
        assert_eq!(
            RulesPagingRefusal::UpperReplaced.code(),
            "upper_replaced",
            "the refusal carries a stable code"
        );

        // The same holds when the replaced turn is the only turn the interval selects.
        let settled = turn_point(&stored[4]);
        assert_eq!(
            page_batch(
                &stored,
                &provenance(),
                Some(&settled),
                &replaced,
                &bounds(16, 64 * 1024, 4 * 1024)
            ),
            Err(RulesPagingRefusal::UpperReplaced),
            "a single selected turn is compared by identity too"
        );
        assert_eq!(
            page_batch(
                &stored,
                &provenance(),
                Some(&settled),
                &turn_point(&stored[5]),
                &bounds(16, 64 * 1024, 4 * 1024)
            )
            .map(|page| page.reached_upper),
            Ok(true),
            "the unchanged bound still pages"
        );
    }

    /// Blocks the regression where the read's own IO ceiling is read as progress: it is a deferral
    /// like the learning budget, so the page cannot reach its bound and the interval stays pending.
    #[test]
    fn a_read_stopped_by_its_io_ceiling_is_a_deferral() {
        let stored = turns(3);
        let upper = turn_point(&stored[2]);
        let read = SessionIntervalRead {
            turns: stored,
            unreadable: Vec::new(),
            gap: None,
            deferred: false,
            raw_limit_reached: true,
            stores_no_turn: false,
        };
        let page = paged_interval(
            &read,
            &provenance(),
            None,
            &upper,
            &bounds(16, 64 * 1024, 4 * 1024),
        )
        .expect("the interval moves forward");
        assert!(
            !page.reached_upper,
            "a read stopped by its own ceiling covers nothing"
        );
        assert_eq!(
            page.stopped_before_gap.as_ref().map(|gap| gap.turn_index),
            Some(3),
            "the position the ceiling stopped in front of is named"
        );
        assert_eq!(
            interval_failure(&read, &page),
            Some(RulesScanFailure::BudgetDeferred),
            "the IO ceiling is a deferral, never a covered interval"
        );
        assert!(failure_leaves_interval(
            &RulesScanFailure::BudgetDeferred
        ));
    }

    /// Blocks the regression where a retry ceiling is decided here instead of by the caller, or
    /// where an item with no recorded failure is skipped.
    #[test]
    fn a_bad_input_is_skipped_only_after_the_caller_ceiling() {
        assert!(
            !should_skip_bad_input(None, 1),
            "an item with no recorded attempt is never skipped, whatever the ceiling"
        );
        assert!(
            !should_skip_bad_input(None, 0),
            "even a zero ceiling never skips an item the store has no attempt for"
        );

        let mut record = BadInputRecord {
            attempts: 0,
            reason_code: "model_refused".to_owned(),
        };
        for attempts in 1..3u32 {
            record.attempts = attempts;
            assert!(
                !should_skip_bad_input(Some(&record), 3),
                "attempts below the ceiling stay retryable: {attempts}"
            );
        }
        record.attempts = 3;
        assert!(
            should_skip_bad_input(Some(&record), 3),
            "the ceiling itself is the point a skip becomes legal"
        );
        record.attempts = 4;
        assert!(
            should_skip_bad_input(Some(&record), 3),
            "a later attempt stays past the ceiling"
        );
        assert!(
            should_skip_bad_input(Some(&record), 0),
            "a zero ceiling is the caller's choice, never a default of this layer"
        );
    }

    /// Blocks the regression where a page that did not cover its bound is offered to the owner
    /// anyway, which would settle input nobody generated a rule for.
    #[test]
    fn an_upper_not_reached_page_is_refused_before_the_store() {
        let stored = turns(4);
        let upper = turn_point(&stored[2]);
        let page = page_batch(&stored, &provenance(), None, &upper, &bounds(1, 1_024, 64))
            .expect("the interval moves forward");
        assert!(!page.reached_upper);
        assert_eq!(
            acceptable_batch(
                &page,
                &acceptance(None, upper.clone(), Vec::new(), Vec::new())
            ),
            Err(RulesAcceptRefusal::UpperNotReached)
        );

        let full = page_batch(&stored, &provenance(), None, &upper, &bounds(16, 1_024, 64))
            .expect("the interval moves forward");
        // A hand-built page that claims to start at the position it ends at: the interval moves
        // nowhere, so accepting it would settle a range of zero turns.
        let mut stalled = full.clone();
        stalled.settled = Some(upper.clone());
        stalled.upper = upper.clone();
        stalled.admitted = Vec::new();
        stalled.items = Vec::new();
        assert_eq!(
            acceptable_batch(
                &stalled,
                &acceptance(Some(upper.clone()), upper.clone(), Vec::new(), Vec::new())
            ),
            Err(RulesAcceptRefusal::IntervalNotAdvancing),
            "a covered page still cannot settle an acceptance that covers nothing"
        );
        assert_eq!(
            RulesAcceptRefusal::UpperNotReached.code(),
            "upper_not_reached"
        );
        assert_eq!(
            RulesAcceptRefusal::IntervalNotAdvancing.code(),
            "interval_not_advancing"
        );
    }

    /// Blocks the regression where an acceptance outcome is collapsed, so a conflict, a refusal or
    /// a replay could be read as progress by a caller.
    #[tokio::test]
    async fn an_acceptance_maps_every_store_outcome_one_to_one() {
        let fixture = tempfile::tempdir().unwrap();
        let store = RulesSidecarStore::new(fixture.path().to_path_buf(), vec![1]);
        let stored = turns(5);
        // The Session's first batch starts from nothing (`None`) and ends at turn 2; every later
        // batch starts from the position the previous acceptance settled.
        let first_upper = turn_point(&stored[2]);
        let first_page = page_batch(
            &stored,
            &provenance(),
            None,
            &first_upper,
            &bounds(16, 1_024, 64),
        )
        .expect("the interval moves forward");
        let first_batch = acceptance(
            None,
            first_upper.clone(),
            first_page.admitted.clone(),
            Vec::new(),
        );

        // The second batch continues from the first acceptance's bound.
        let upper = turn_point(&stored[3]);
        let page = page_batch(
            &stored,
            &provenance(),
            Some(&first_upper),
            &upper,
            &bounds(16, 1_024, 64),
        )
        .expect("the interval moves forward");
        let candidate = PendingRuleCandidate {
            candidate_id: "candidate-1".to_owned(),
            rule_text: "run the focused test first".to_owned(),
            provenance: vec![turn_identity(&stored[3])],
            conflict_target_ids: Vec::new(),
        };
        let batch = acceptance(
            Some(first_upper.clone()),
            upper.clone(),
            vec![turn_identity(&stored[3])],
            vec![candidate],
        );
        let expectation = RulesSidecarExpectation {
            file_revision: None,
            control_generation: 1,
        };

        // Not covered by a frozen bound: a settled refusal, not an error and not progress.
        assert_eq!(
            accept_scan_batch(&store, SCOPE, &expectation, &first_page, &first_batch).await,
            RulesAcceptOutcome::Refused("bound_not_frozen")
        );

        // The interval that will carry the accepted batch, frozen before anything is read.
        store
            .freeze_upper_bound(
                SCOPE,
                &expectation,
                &RulesFrozenBound {
                    session_id: SESSION.to_owned(),
                    settled: None,
                    upper: first_upper.clone(),
                },
            )
            .await
            .unwrap();
        assert_eq!(
            accept_scan_batch(
                &store,
                SCOPE,
                &RulesSidecarExpectation {
                    file_revision: Some(1),
                    control_generation: 1,
                },
                &first_page,
                &first_batch,
            )
            .await,
            RulesAcceptOutcome::Applied { revision: 2 },
            "the first batch settles the Session at its own bound"
        );
        // The next interval, frozen from the settled position.
        store
            .freeze_upper_bound(
                SCOPE,
                &RulesSidecarExpectation {
                    file_revision: Some(2),
                    control_generation: 1,
                },
                &RulesFrozenBound {
                    session_id: SESSION.to_owned(),
                    settled: Some(first_upper.clone()),
                    upper: upper.clone(),
                },
            )
            .await
            .unwrap();

        // A stale file revision: the expectation no longer holds.
        assert_eq!(
            accept_scan_batch(
                &store,
                SCOPE,
                &RulesSidecarExpectation {
                    file_revision: Some(9),
                    control_generation: 1,
                },
                &page,
                &batch,
            )
            .await,
            RulesAcceptOutcome::Conflict {
                observed_revision: Some(3)
            },
            "a stale file revision is a conflict and writes nothing"
        );

        match accept_scan_batch(
            &store,
            SCOPE,
            &RulesSidecarExpectation {
                file_revision: Some(3),
                control_generation: 1,
            },
            &page,
            &batch,
        )
        .await
        {
            RulesAcceptOutcome::Applied { revision } => assert_eq!(revision, 4),
            other => panic!("expected an applied acceptance, observed {other:?}"),
        }

        // The same batch again is a replay: the store already holds this range.
        assert_eq!(
            accept_scan_batch(
                &store,
                SCOPE,
                &RulesSidecarExpectation {
                    file_revision: Some(4),
                    control_generation: 1,
                },
                &page,
                &batch,
            )
            .await,
            RulesAcceptOutcome::Replayed { revision: 4 },
            "a re-delivered batch is not a second unit of progress"
        );
    }

    /// Blocks the regression where a page that stopped short of its bound is settled because it
    /// admitted nothing: only a page that read its whole interval and refused every turn of it may
    /// settle without a generation behind it.
    #[test]
    fn only_a_page_that_covered_its_bound_settles_without_a_generation() {
        let stored = turns(3);
        let frozen = bounds(16, 1_024, 64);
        let upper = freeze_upper_bound(&stored, None, &frozen).expect("the interval freezes");
        let page = page_batch(&stored, &provenance(), None, &upper, &frozen)
            .expect("the bound the freeze named is a forward interval");
        assert!(
            !settles_without_generation(&page),
            "a page that admitted input needs a generation before it may settle"
        );

        let denied: Vec<DialogTurnData> = (0..3)
            .map(|index| denied_turn(index, &format!("prompt {index}")))
            .collect();
        let upper = freeze_upper_bound(&denied, None, &frozen).expect("the interval freezes");
        let page = page_batch(&denied, &provenance(), None, &upper, &frozen)
            .expect("the bound the freeze named is a forward interval");
        assert!(page.items.is_empty() && page.admitted.is_empty());
        assert!(page.reached_upper && page.stopped_before_gap.is_none());
        assert!(
            settles_without_generation(&page),
            "an interval that was read whole and refused whole may settle on its own"
        );

        let gapped = vec![denied_turn(0, "prompt 0"), denied_turn(2, "prompt 2")];
        let upper = turn_point(&gapped[1]);
        let page = page_batch(&gapped, &provenance(), None, &upper, &frozen)
            .expect("the interval is a forward one");
        assert!(page.stopped_before_gap.is_some());
        assert!(
            !settles_without_generation(&page),
            "a page that stopped in front of a hole must stay pending"
        );
    }
}
