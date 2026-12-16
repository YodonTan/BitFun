//! The session-private context (WP4.0b-3 / 52C): what one session carries beside the shared
//! baseline - its own head, the version of that baseline it continues, the tail increments that
//! version makes necessary, and the records of the knowledge it was already shown.
//!
//! # What a session context is, and what it never does
//!
//! Four kinds of material, and nothing else: the head this session activates in ③ (its goal and
//! its own branch; the role comes from the entry), the shared baseline it continues, the ordered
//! tail increments, and the delivered-knowledge records. It renders no text, keeps no body, writes
//! nothing, reads nothing, calls no model and performs no retrieval: every value it holds is an
//! identity, a digest or a key, so there is no second cache and no content of its own, and the
//! bytes of the shared baseline stay in the caller's own immutable snapshot.
//!
//! # Versions
//!
//! A new session continues the baseline that is in force when it opens. An old session keeps the
//! version it started on and carries only the increments a change makes necessary, so the shared
//! prefix it was planned under is not rewritten by an ordinary change. A compaction swaps the
//! baseline: the session continues the version in force and its tail is empty again.
//!
//! A shared segment carries at most one increment, and it is the last version the tail has to
//! carry: a segment that moves again replaces its entry in place, a segment that is back at the
//! version this session started on carries none, and a segment that did not move keeps what it
//! already carries. A superseded increment is therefore never left behind by a revert, a repeated
//! reconcile changes nothing, and the shared part of the tail is bounded by the number of segments.
//!
//! # Appending text is not a revocation
//!
//! A control generation that moved, an owner, workspace or authorization view that differs, a
//! baseline that can no longer be continued and an invalidation an authority declared (a
//! revocation, a sensitive deletion, an ON/OFF switch, a model or an execution-domain change) all
//! drop everything the session carried and close it. A closed context plans nothing, confirms
//! nothing and answers no tail identity, so nothing it once held can be sent or deduplicated
//! against. The remedy for a tail that cannot carry a necessary change is a compaction, never a
//! silent drop.
//!
//! # Delivery is confirmed, never planned
//!
//! A plan records nothing as delivered. Only a confirmed send writes the delivered-knowledge
//! records, so an item nobody was shown is never deduplicated, and a confirmation that arrives
//! after a newer plan, a context generation change, a compaction or an invalidation writes
//! nothing.
//!
//! A ticket is bound to the context instance, the scope, the session and its generation, the
//! context generation, the plan position and the plan's own records, so a receipt of another
//! instance, another owner, workspace or authorization view, another session generation or a
//! context that was replaced never confirms a plan it was not minted for.
//!
//! # The dedup key
//!
//! One record is identified by the owner scope, the workspace, the authorization view, the
//! session and its generation, the context generation, the session's own branch, the knowledge id,
//! its revision and the window it was delivered for. A document that changed is a new revision:
//! nothing here compares text.
//!
//! # Bounds
//!
//! The caller owns the budget. An increment that does not fit is refused whole; the
//! delivered-knowledge ledger evicts its oldest record, which costs one repeated delivery and
//! never a wrong suppression. The per-send selection budget belongs to the retrieval slice.
//!
//! No caller in this tree: activation belongs to a later slice, and nothing here reaches a store,
//! a model, a clock or a learning entry.

use super::context_assembly::{
    segment_identity, AssemblyEntry, ContextSegment, SegmentFacts, SegmentIdentity, SharedScope,
};
use super::context_snapshot::{ContentDigest, SharedSnapshot};
use super::mode::WorkspaceIntelligenceTier;

/// The head this session activates in ③, beside the role its entry carries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SessionHead {
    /// The session's current goal, when one was extracted.
    pub(crate) goal: Option<String>,
    /// The session's own branch. A workspace branch is never used in its place.
    pub(crate) branch: Option<String>,
}

/// The bounds the caller's own budget places on one session's private context.
///
/// The values are the caller's: this module decides no budget of its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SessionBudget {
    /// How many increments one tail may carry.
    pub(crate) max_increments: usize,
    /// How many bytes of increment identities one tail may carry.
    pub(crate) max_increment_bytes: usize,
    /// How many delivered-knowledge records one session remembers.
    pub(crate) max_recall_records: usize,
}

/// Everything one session context is opened under.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SessionOpenRequest {
    /// The tier of the scope. Only `Intelligent` gets a session context.
    pub(crate) tier: WorkspaceIntelligenceTier,
    /// Which entry asks for one. Only a governance role entry may.
    pub(crate) entry: AssemblyEntry,
    /// The trusted scope: the owner, the workspace and the authorization view this run was admitted
    /// under. It is resolved by the host and is never derived from content.
    pub(crate) scope: SharedScope,
    /// The control generation this run was admitted under.
    pub(crate) control_generation: u64,
    /// The session this context belongs to.
    pub(crate) session_id: String,
    /// The generation of that session.
    pub(crate) session_generation: u64,
    /// The generation of the context this tail continues.
    pub(crate) context_generation: u64,
    /// The host's opaque statement of which context incarnation this is.
    ///
    /// Two contexts that must not accept each other's confirmations - a session reopened under a
    /// new incarnation, a second instance of the same facts - are opened under different tokens. A
    /// blank token is refused: a context that cannot say which incarnation it is cannot fence a
    /// receipt.
    pub(crate) instance: String,
    /// The head this session activates.
    pub(crate) head: SessionHead,
    /// The caller's own budget.
    pub(crate) budget: SessionBudget,
}

/// One entry of a session's private tail, in the order it was carried.
///
/// An increment carries identity only: a shared segment's new key, or the id and content digest of
/// material the caller owns. No body ever enters this module. A shared segment carries at most one
/// entry - the last version the tail has to carry - so a superseded entry is replaced in place or
/// withdrawn instead of being left behind.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SessionIncrement {
    /// A shared segment this session continues moved to a new version, so the tail carries that
    /// version after the one the session started on.
    SharedSegment {
        /// Which shared segment moved.
        segment: ContextSegment,
        /// The identity it moved to.
        to: SegmentIdentity,
    },
    /// Ordinary session-private material the caller owns.
    Tail {
        /// The stable id of that material.
        id: String,
        /// The digest of its content, so the tail identity follows the content without keeping it.
        digest: String,
    },
}

/// One knowledge record this session was shown, as far as deduplication is concerned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RecallKey {
    /// The owner scope the record was delivered under.
    pub(crate) scope: SharedScope,
    /// The session it was delivered to.
    pub(crate) session_id: String,
    /// The generation of that session.
    pub(crate) session_generation: u64,
    /// The generation of the context it was delivered into.
    pub(crate) context_generation: u64,
    /// The session's own branch at that time.
    pub(crate) branch: Option<String>,
    /// The stable knowledge id.
    pub(crate) knowledge_id: String,
    /// The revision of that knowledge.
    pub(crate) revision: u64,
    /// The window the record was delivered for.
    pub(crate) window: String,
}

/// One knowledge candidate the caller already selected and authorized.
///
/// The session's own facts - scope, session, generations and branch - are never taken from here:
/// the key is built from the context this record would be delivered into.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RecallCandidate {
    /// The stable knowledge id.
    pub(crate) knowledge_id: String,
    /// The revision of that knowledge.
    pub(crate) revision: u64,
    /// The window the record would be delivered for.
    pub(crate) window: String,
}

/// Why a session may no longer use anything it carried.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Invalidation {
    /// The control generation moved: a switch, a policy or an authorization may have been revoked.
    ControlGeneration,
    /// The owner, the workspace or the authorization view differs.
    Scope,
    /// An authority declared it: a revocation, a sensitive deletion, an ON/OFF switch, a model or
    /// an execution-domain change this module cannot observe itself.
    Declared,
    /// The baseline offered is not one this session may continue: it carries no shared segment, it
    /// mixes scopes or generations, it carries session-private material, or it lost a segment this
    /// session continues.
    UnusableBaseline,
}

/// What one reconcile against the baseline in force answered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Reconcile {
    /// Nothing this session continues moved.
    Unchanged,
    /// The session keeps its baseline and its tail now carries the change: some increments were
    /// appended, a carried increment was superseded by a newer version of its segment, and an
    /// increment was withdrawn because its segment is back at the version this session started on.
    Adjusted {
        /// How many increments were appended.
        appended: usize,
        /// How many carried increments were superseded.
        replaced: usize,
        /// How many carried increments were withdrawn.
        withdrawn: usize,
    },
    /// The caller's budget cannot carry the change: nothing was applied and nothing was dropped, so
    /// a compaction is the remedy.
    Overflow {
        /// How many increments the change could not carry.
        refused: usize,
    },
    /// The session may no longer use anything it carried and is closed.
    Invalidated(Invalidation),
}

/// What one compaction answered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Compaction {
    /// The session now continues the baseline in force: its tail and its delivered records are
    /// empty again.
    Rebased,
    /// The context generation offered does not move forward: nothing changed.
    Unchanged,
    /// The session may no longer use anything it carried and is closed.
    Invalidated(Invalidation),
}

/// The proof a confirmed send carries from its plan back to this module.
///
/// It is opaque on purpose: a caller may only hand it back to [`SessionContext::note_sent`]. Every
/// dimension a reuse could cross is part of it - the context instance, the scope, the session and
/// its generation, the context generation, the plan position and the digest of the records the plan
/// offers - so a stale ticket cannot write a delivery a newer plan, another incarnation, another
/// scope, another session generation, a compaction or an invalidation already superseded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TailTicket {
    instance: String,
    scope: SharedScope,
    session_id: String,
    session_generation: u64,
    context_generation: u64,
    seq: u64,
    plan_digest: String,
}

/// One planned send of this session's tail.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SessionTail {
    /// The ③ identity key of this tail, from the 52A contract.
    pub(crate) identity: SegmentIdentity,
    /// The tail increments, in stable order.
    pub(crate) increments: Vec<SessionIncrement>,
    /// The knowledge this send offers: candidates this session was not shown under their key.
    pub(crate) recalls: Vec<RecallKey>,
    /// The ticket a confirmed send records with.
    pub(crate) ticket: TailTicket,
}

/// One plan no send has confirmed yet.
#[derive(Debug, Clone, PartialEq, Eq)]
struct PendingPlan {
    seq: u64,
    digest: String,
    recalls: Vec<RecallKey>,
}

/// What one reconcile would change in the tail.
#[derive(Debug, Clone, PartialEq, Eq)]
struct TailAdjustment {
    /// The tail after the change, in stable order.
    tail: Vec<SessionIncrement>,
    /// How many increments the change appends.
    appended: usize,
    /// How many carried increments the change supersedes.
    replaced: usize,
    /// How many carried increments the change withdraws.
    withdrawn: usize,
}

/// One session's private context.
///
/// It is a value the caller owns: no process-wide state, no lock and no store, so two sessions of
/// one workspace can never observe each other's material through it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SessionContext {
    instance: String,
    scope: SharedScope,
    control_generation: u64,
    session_id: String,
    session_generation: u64,
    context_generation: u64,
    role: String,
    head: SessionHead,
    budget: SessionBudget,
    anchor: Vec<SegmentIdentity>,
    increments: Vec<SessionIncrement>,
    delivered: Vec<RecallKey>,
    pending: Option<PendingPlan>,
    plans: u64,
    truncated_recall_records: usize,
    closed: Option<Invalidation>,
}

impl SessionContext {
    /// Opens one session's private context on the baseline that is in force.
    ///
    /// `None` means this run gets no session context at all: an `Off` or `Baseline` scope adds
    /// nothing, an ordinary business session is never given governance context, a session or a
    /// context incarnation that cannot be named has no private tail, and a baseline this run was not
    /// admitted under is never continued.
    pub(crate) fn open(request: &SessionOpenRequest, baseline: &SharedSnapshot) -> Option<Self> {
        if request.tier != WorkspaceIntelligenceTier::Intelligent {
            return None;
        }
        let AssemblyEntry::GovernanceRole { role } = &request.entry else {
            return None;
        };
        if request.session_id.trim().is_empty() || request.instance.trim().is_empty() {
            return None;
        }
        let identities = baseline.identities();
        if !shared_only(identities)
            || !admits(identities, &request.scope, request.control_generation)
        {
            return None;
        }
        Some(Self {
            instance: request.instance.clone(),
            scope: request.scope.clone(),
            control_generation: request.control_generation,
            session_id: request.session_id.clone(),
            session_generation: request.session_generation,
            context_generation: request.context_generation,
            role: role.clone(),
            head: request.head.clone(),
            budget: request.budget,
            anchor: identities.to_vec(),
            increments: Vec::new(),
            delivered: Vec::new(),
            pending: None,
            plans: 0,
            truncated_recall_records: 0,
            closed: None,
        })
    }

    /// Whether this context was invalidated and answers nothing any more.
    pub(crate) fn is_closed(&self) -> bool {
        self.closed.is_some()
    }

    /// The shared identities this session continues, in the contract order.
    pub(crate) fn baseline(&self) -> &[SegmentIdentity] {
        &self.anchor
    }

    /// The tail increments, in stable order.
    pub(crate) fn increments(&self) -> &[SessionIncrement] {
        &self.increments
    }

    /// The knowledge records a confirmed send wrote.
    pub(crate) fn delivered(&self) -> &[RecallKey] {
        &self.delivered
    }

    /// How many delivered-knowledge records the caller's budget evicted.
    pub(crate) fn truncated_recall_records(&self) -> usize {
        self.truncated_recall_records
    }

    /// The ③ identity key of this session's tail, or `None` once the context is closed.
    pub(crate) fn tail_identity(&self) -> Option<SegmentIdentity> {
        if self.closed.is_some() {
            return None;
        }
        Some(segment_identity(
            ContextSegment::RoleAndTask,
            &self.scope,
            self.control_generation,
            &self.tail_digest(),
            SegmentFacts::RoleTask {
                session_id: self.session_id.clone(),
                session_generation: self.session_generation,
                context_generation: self.context_generation,
                role: self.role.clone(),
            },
        ))
    }

    /// Appends one caller-owned tail increment, named by its id and content digest.
    ///
    /// `false` means nothing was appended: the context is closed, the id is blank, the same
    /// increment is already carried, or the caller's budget cannot carry it. Nothing is ever
    /// dropped to make room.
    pub(crate) fn append_tail(&mut self, id: &str, digest: &str) -> bool {
        if self.closed.is_some() {
            return false;
        }
        let id = id.trim();
        if id.is_empty() {
            return false;
        }
        let increment = SessionIncrement::Tail {
            id: id.to_owned(),
            digest: digest.to_owned(),
        };
        if self.increments.contains(&increment) {
            return false;
        }
        let mut tail = self.increments.clone();
        tail.push(increment);
        if !self.tail_fits(&tail) {
            return false;
        }
        self.increments = tail;
        true
    }

    /// Reconciles this session against the baseline that is in force now.
    ///
    /// An authorization change is answered before content: a control generation that moved, then a
    /// scope that differs, then a baseline that can no longer be continued, then an invalidation an
    /// authority declared. What remains is ordinary change, which the tail answers while the session
    /// keeps the version it started on: a segment that moved again replaces its increment, a segment
    /// that is back at that version carries none, and a segment that did not move keeps what it
    /// already carries.
    pub(crate) fn reconcile(
        &mut self,
        current: &SharedSnapshot,
        sensitive_invalidation: bool,
    ) -> Reconcile {
        if let Some(reason) = self.closed {
            return Reconcile::Invalidated(reason);
        }
        if let Some(reason) = continuation_refusal(&self.anchor, current.identities()) {
            self.invalidate(reason);
            return Reconcile::Invalidated(reason);
        }
        if sensitive_invalidation {
            self.invalidate(Invalidation::Declared);
            return Reconcile::Invalidated(Invalidation::Declared);
        }
        let adjustment = self.adjusted_tail(current.identities());
        if adjustment.appended == 0 && adjustment.replaced == 0 && adjustment.withdrawn == 0 {
            return Reconcile::Unchanged;
        }
        // A withdrawal only ever shrinks the tail, so only an append or a replacement can exceed the
        // caller's budget, and then nothing is applied at all.
        let refused = adjustment.appended + adjustment.replaced;
        if refused > 0 && !self.tail_fits(&adjustment.tail) {
            return Reconcile::Overflow { refused };
        }
        self.increments = adjustment.tail;
        Reconcile::Adjusted {
            appended: adjustment.appended,
            replaced: adjustment.replaced,
            withdrawn: adjustment.withdrawn,
        }
    }

    /// Drops everything this session carried, for a fact this module cannot observe itself.
    pub(crate) fn invalidate(&mut self, reason: Invalidation) {
        self.anchor.clear();
        self.increments.clear();
        self.delivered.clear();
        self.pending = None;
        self.closed = Some(reason);
    }

    /// Moves this session to a new context generation.
    ///
    /// A confirmation planned for the previous context is discarded, and the records of what was
    /// delivered into it no longer suppress a delivery into this one. The baseline and the tail
    /// increments stay: they are this session's own material, and a context that was really
    /// discarded is a compaction.
    ///
    /// `false` means nothing changed: the context is closed, or the generation does not move
    /// forward.
    pub(crate) fn advance_context_generation(&mut self, context_generation: u64) -> bool {
        if self.closed.is_some() || context_generation <= self.context_generation {
            return false;
        }
        self.context_generation = context_generation;
        self.pending = None;
        self.delivered.clear();
        true
    }

    /// Swaps this session onto the baseline that is in force, as a compaction does.
    ///
    /// The tail increments and the delivered-knowledge records are gone, so knowledge may be
    /// recalled again, and a confirmation planned for the discarded context writes nothing. A
    /// baseline whose authorization moved is an invalidation, not a rebase.
    pub(crate) fn compact(
        &mut self,
        current: &SharedSnapshot,
        context_generation: u64,
    ) -> Compaction {
        if let Some(reason) = self.closed {
            return Compaction::Invalidated(reason);
        }
        if let Some(reason) = continuation_refusal(&self.anchor, current.identities()) {
            self.invalidate(reason);
            return Compaction::Invalidated(reason);
        }
        if context_generation <= self.context_generation {
            return Compaction::Unchanged;
        }
        self.anchor = current.identities().to_vec();
        self.increments.clear();
        self.delivered.clear();
        self.pending = None;
        self.context_generation = context_generation;
        Compaction::Rebased
    }

    /// Plans one send of this session's tail.
    ///
    /// A plan records nothing as delivered: the candidates it offers are the ones this session was
    /// not shown under their key, and an unconfirmed plan leaves the next plan free to offer them
    /// again. `None` means this context is closed.
    pub(crate) fn plan(&mut self, candidates: &[RecallCandidate]) -> Option<SessionTail> {
        if self.closed.is_some() {
            return None;
        }
        let mut recalls: Vec<RecallKey> = Vec::new();
        for candidate in candidates {
            if candidate.knowledge_id.trim().is_empty() {
                continue;
            }
            let key = self.recall_key(candidate);
            if recalls.contains(&key) || self.delivered.contains(&key) {
                continue;
            }
            recalls.push(key);
        }
        self.plans = self.plans.saturating_add(1);
        let digest = plan_digest(&recalls);
        let ticket = TailTicket {
            instance: self.instance.clone(),
            scope: self.scope.clone(),
            session_id: self.session_id.clone(),
            session_generation: self.session_generation,
            context_generation: self.context_generation,
            seq: self.plans,
            plan_digest: digest.clone(),
        };
        self.pending = Some(PendingPlan {
            seq: ticket.seq,
            digest,
            recalls: recalls.clone(),
        });
        Some(SessionTail {
            identity: self.tail_identity()?,
            increments: self.increments.clone(),
            recalls,
            ticket,
        })
    }

    /// Records that a request carrying this plan really reached a model.
    ///
    /// The ticket fences the write on every dimension a reuse could cross: a receipt of another
    /// context instance, another owner, workspace or authorization view, another session or session
    /// generation, another context generation, a plan a newer assembly superseded, a plan whose
    /// records differ, a plan a compaction or an invalidation discarded and a plan that was already
    /// confirmed write nothing.
    pub(crate) fn note_sent(&mut self, ticket: TailTicket) -> bool {
        if self.closed.is_some() {
            return false;
        }
        if ticket.instance != self.instance
            || ticket.scope != self.scope
            || ticket.session_id != self.session_id
            || ticket.session_generation != self.session_generation
            || ticket.context_generation != self.context_generation
        {
            return false;
        }
        let Some(pending) = self.pending.as_ref() else {
            return false;
        };
        if pending.seq != ticket.seq || pending.digest != ticket.plan_digest {
            return false;
        }
        let records = pending.recalls.clone();
        self.pending = None;
        for key in records {
            if !self.delivered.contains(&key) {
                self.delivered.push(key);
            }
        }
        self.enforce_recall_bound();
        true
    }

    /// The dedup key one candidate would be delivered under.
    fn recall_key(&self, candidate: &RecallCandidate) -> RecallKey {
        RecallKey {
            scope: self.scope.clone(),
            session_id: self.session_id.clone(),
            session_generation: self.session_generation,
            context_generation: self.context_generation,
            branch: self.head.branch.clone(),
            knowledge_id: candidate.knowledge_id.clone(),
            revision: candidate.revision,
            window: candidate.window.clone(),
        }
    }

    /// The tail that carries the baseline in force, with every shared segment reconciled against the
    /// version it has to carry now.
    ///
    /// A shared segment carries at most one increment, the last effective version: an entry whose
    /// segment did not move is kept, an entry whose segment moved again is replaced in place, and an
    /// entry whose segment is back at the version this session started on is withdrawn, so a revert
    /// never leaves a stale increment behind. A segment the tail does not carry yet gets its first
    /// increment, in the order the baseline carries its segments. Entries the caller owns are never
    /// touched.
    fn adjusted_tail(&self, current: &[SegmentIdentity]) -> TailAdjustment {
        let mut tail: Vec<SessionIncrement> = Vec::with_capacity(self.increments.len());
        let mut carried: Vec<ContextSegment> = Vec::new();
        let mut replaced = 0;
        let mut withdrawn = 0;
        for increment in &self.increments {
            let SessionIncrement::SharedSegment { segment, to } = increment else {
                tail.push(increment.clone());
                continue;
            };
            carried.push(*segment);
            let continued = self
                .anchor
                .iter()
                .find(|identity| identity.segment == *segment);
            let now = current.iter().find(|identity| identity.segment == *segment);
            let (Some(continued), Some(now)) = (continued, now) else {
                // `continuation_refusal` answers a baseline that lost a segment before a tail is
                // planned, so this keeps what it carries rather than inventing a change.
                tail.push(increment.clone());
                continue;
            };
            if now == to {
                tail.push(increment.clone());
                continue;
            }
            if now == continued {
                withdrawn += 1;
                continue;
            }
            replaced += 1;
            tail.push(SessionIncrement::SharedSegment {
                segment: *segment,
                to: now.clone(),
            });
        }
        let mut appended: Vec<SessionIncrement> = Vec::new();
        for continued in &self.anchor {
            if carried.contains(&continued.segment) {
                continue;
            }
            let Some(now) = current
                .iter()
                .find(|identity| identity.segment == continued.segment)
            else {
                continue;
            };
            if now == continued {
                continue;
            }
            appended.push(SessionIncrement::SharedSegment {
                segment: continued.segment,
                to: now.clone(),
            });
        }
        let appended_count = appended.len();
        tail.extend(appended);
        TailAdjustment {
            tail,
            appended: appended_count,
            replaced,
            withdrawn,
        }
    }

    /// Whether the caller's budget can carry this tail as a whole.
    fn tail_fits(&self, tail: &[SessionIncrement]) -> bool {
        tail.len() <= self.budget.max_increments
            && tail.iter().map(increment_bytes).sum::<usize>() <= self.budget.max_increment_bytes
    }

    /// Drops the oldest delivered records until the ledger fits the caller's budget.
    fn enforce_recall_bound(&mut self) {
        while self.delivered.len() > self.budget.max_recall_records {
            self.delivered.remove(0);
            self.truncated_recall_records = self.truncated_recall_records.saturating_add(1);
        }
    }

    /// The digest of this session's tail content: the head, the increments and the records it was
    /// shown, in that order.
    fn tail_digest(&self) -> String {
        let mut digest = ContentDigest::new();
        digest.text(&self.role);
        digest.optional(self.head.goal.as_deref());
        digest.optional(self.head.branch.as_deref());
        digest.number(self.increments.len() as u64);
        for increment in &self.increments {
            digest.text(&increment_digest(increment));
        }
        digest.number(self.delivered.len() as u64);
        for key in &self.delivered {
            digest.text(&recall_key_digest(key));
        }
        digest.finish()
    }
}

/// Whether these identities are a shared baseline: at least one segment, every segment distinct,
/// and no session-private tail among them.
fn shared_only(identities: &[SegmentIdentity]) -> bool {
    if identities.is_empty() {
        return false;
    }
    let mut seen: Vec<ContextSegment> = Vec::new();
    for identity in identities {
        if identity.segment == ContextSegment::RoleAndTask || seen.contains(&identity.segment) {
            return false;
        }
        seen.push(identity.segment);
    }
    true
}

/// Whether every identity was admitted under this scope and this control generation.
fn admits(identities: &[SegmentIdentity], scope: &SharedScope, control_generation: u64) -> bool {
    identities.iter().all(|identity| {
        &identity.scope == scope && identity.control_generation == control_generation
    })
}

/// Why a session may not continue the baseline offered, answered before content is compared.
fn continuation_refusal(
    anchor: &[SegmentIdentity],
    current: &[SegmentIdentity],
) -> Option<Invalidation> {
    let (Some(first_anchor), Some(first_current)) = (anchor.first(), current.first()) else {
        return Some(Invalidation::UnusableBaseline);
    };
    if !shared_only(current) {
        return Some(Invalidation::UnusableBaseline);
    }
    // Authorization first, exactly as the contract answers it: a control generation that moved may
    // mean a revoked switch, policy or authorization, so it refuses everything before content is
    // even compared.
    if current
        .iter()
        .any(|identity| identity.control_generation != first_current.control_generation)
        || first_anchor.control_generation != first_current.control_generation
    {
        return Some(Invalidation::ControlGeneration);
    }
    if current.iter().any(|identity| identity.scope != first_current.scope)
        || first_anchor.scope != first_current.scope
    {
        return Some(Invalidation::Scope);
    }
    // A segment that disappeared cannot be withdrawn by appending to the tail, so the session may
    // not continue the old version either.
    let continues_every_segment = anchor
        .iter()
        .all(|continued| current.iter().any(|identity| identity.segment == continued.segment));
    if !continues_every_segment {
        return Some(Invalidation::UnusableBaseline);
    }
    None
}

/// What one increment costs against the byte budget: the identity bytes it carries.
fn increment_bytes(increment: &SessionIncrement) -> usize {
    match increment {
        SessionIncrement::SharedSegment { to, .. } => {
            to.effective_digest.len() + facts_bytes(&to.facts)
        }
        SessionIncrement::Tail { id, digest } => id.len() + digest.len(),
    }
}

/// The digest of one increment.
fn increment_digest(increment: &SessionIncrement) -> String {
    let mut digest = ContentDigest::new();
    match increment {
        SessionIncrement::SharedSegment { segment, to } => {
            digest.number(0);
            digest.number(segment_rank(*segment));
            digest.text(&to.effective_digest);
            digest.text(&facts_digest(&to.facts));
        }
        SessionIncrement::Tail { id, digest: content } => {
            digest.number(1);
            digest.text(id);
            digest.text(content);
        }
    }
    digest.finish()
}

/// The digest of one segment's structural facts.
fn facts_digest(facts: &SegmentFacts) -> String {
    let mut digest = ContentDigest::new();
    match facts {
        SegmentFacts::Governance {
            public_contract_version,
        } => {
            digest.number(0);
            digest.number(*public_contract_version);
        }
        SegmentFacts::Project { project_epoch } => {
            digest.number(1);
            digest.number(*project_epoch);
        }
        SegmentFacts::Overview {
            cohort,
            overview_version,
        } => {
            digest.number(2);
            digest.text(cohort);
            digest.number(*overview_version);
        }
        SegmentFacts::RoleTask {
            session_id,
            session_generation,
            context_generation,
            role,
        } => {
            digest.number(3);
            digest.text(session_id);
            digest.number(*session_generation);
            digest.number(*context_generation);
            digest.text(role);
        }
    }
    digest.finish()
}

/// What one segment's structural facts cost against the byte budget.
fn facts_bytes(facts: &SegmentFacts) -> usize {
    match facts {
        SegmentFacts::Governance { .. } | SegmentFacts::Project { .. } => 0,
        SegmentFacts::Overview { cohort, .. } => cohort.len(),
        SegmentFacts::RoleTask {
            session_id, role, ..
        } => session_id.len() + role.len(),
    }
}

/// The digest of one delivered-knowledge key.
fn recall_key_digest(key: &RecallKey) -> String {
    let mut digest = ContentDigest::new();
    digest.text(&key.scope.owner);
    digest.text(&key.scope.workspace);
    digest.text(&key.scope.authorization_view);
    digest.text(&key.session_id);
    digest.number(key.session_generation);
    digest.number(key.context_generation);
    digest.optional(key.branch.as_deref());
    digest.text(&key.knowledge_id);
    digest.number(key.revision);
    digest.text(&key.window);
    digest.finish()
}

/// The digest of one plan's records, so a receipt confirms exactly the plan it was minted for.
fn plan_digest(recalls: &[RecallKey]) -> String {
    let mut digest = ContentDigest::new();
    digest.number(recalls.len() as u64);
    for key in recalls {
        digest.text(&recall_key_digest(key));
    }
    digest.finish()
}

/// The stable rank a segment sorts under.
fn segment_rank(segment: ContextSegment) -> u64 {
    match segment {
        ContextSegment::GovernanceContract => 0,
        ContextSegment::ProjectBaseline => 1,
        ContextSegment::SessionOverview => 2,
        ContextSegment::RoleAndTask => 3,
    }
}

#[cfg(test)]
mod tests {
    use super::super::context_snapshot::{
        build, CatalogEntry, CatalogKind, ContentState, ProjectEntry, RoleCatalogEntry, Scoped,
        SessionActivity, SessionCandidate, SessionSummary, SnapshotBudget, SnapshotRequest,
    };
    use super::*;

    fn scope() -> SharedScope {
        SharedScope {
            owner: "owner-a".to_owned(),
            workspace: "workspace-1".to_owned(),
            authorization_view: "view-1".to_owned(),
        }
    }

    fn other_scope() -> SharedScope {
        SharedScope {
            owner: "owner-b".to_owned(),
            workspace: "workspace-2".to_owned(),
            authorization_view: "view-2".to_owned(),
        }
    }

    fn role(role: &str, duty: &str) -> RoleCatalogEntry {
        RoleCatalogEntry {
            role: role.to_owned(),
            duty: duty.to_owned(),
        }
    }

    fn project_entry(id: &str, state: ContentState) -> ProjectEntry {
        ProjectEntry {
            id: id.to_owned(),
            text: format!("project entry {id}"),
            state,
        }
    }

    fn catalog_entry(kind: CatalogKind, id: &str, state: ContentState) -> CatalogEntry {
        CatalogEntry {
            kind,
            id: id.to_owned(),
            label: format!("{id} label"),
            state,
        }
    }

    fn summary() -> SessionSummary {
        SessionSummary {
            goal: Some("ship the focused test".to_owned()),
            delivery: None,
            verified_progress: Some("one green run".to_owned()),
            execution_target: Some("local".to_owned()),
            branch: None,
            blocking: None,
            next_steps: None,
            source_version: Some(4),
            stale: false,
        }
    }

    fn session_candidate(
        session_ref: &str,
        activity: SessionActivity,
        last_activity_seq: u64,
    ) -> SessionCandidate {
        SessionCandidate {
            session_ref: session_ref.to_owned(),
            activity,
            last_activity_seq,
            summary: summary(),
        }
    }

    fn snapshot_request() -> SnapshotRequest {
        SnapshotRequest {
            tier: WorkspaceIntelligenceTier::Intelligent,
            entry: AssemblyEntry::GovernanceRole {
                role: "permission-manager".to_owned(),
            },
            scope: scope(),
            control_generation: 7,
            storage_revision: 41,
            budget: SnapshotBudget {
                max_overview_sessions: 4,
                max_overview_bytes: 4_096,
            },
            public_contract_version: 3,
            project_epoch: 5,
            cohort: "cohort-a".to_owned(),
            overview_version: 9,
            boundary: Scoped {
                scope: scope(),
                value: "no write outside the scope".to_owned(),
            },
            roles: Scoped {
                scope: scope(),
                value: vec![
                    role("permission-manager", "owns approvals"),
                    role("rules-generator", "proposes rules"),
                ],
            },
            project: Scoped {
                scope: scope(),
                value: vec![
                    project_entry("l1-b", ContentState::Effective),
                    project_entry("l1-a", ContentState::Effective),
                ],
            },
            catalog: Scoped {
                scope: scope(),
                value: vec![
                    catalog_entry(CatalogKind::Rule, "rule-2", ContentState::Effective),
                    catalog_entry(CatalogKind::Skill, "skill-1", ContentState::Effective),
                ],
            },
            sessions: Scoped {
                scope: scope(),
                value: vec![
                    session_candidate("session-b", SessionActivity::Other, 5),
                    session_candidate("session-a", SessionActivity::Running, 1),
                ],
            },
        }
    }

    fn baseline() -> SharedSnapshot {
        build(&snapshot_request()).expect("an intelligent governance entry gets a baseline")
    }

    /// The same baseline with a pending change beside it: a storage revision that moved while
    /// nothing effective did.
    fn pending_baseline() -> SharedSnapshot {
        let mut request = snapshot_request();
        request.storage_revision = 42;
        request
            .catalog
            .value
            .push(catalog_entry(CatalogKind::Rule, "rule-3", ContentState::Pending));
        build(&request).expect("the baseline beside a pending change")
    }

    /// A baseline whose overview moved and nothing before it.
    fn changed_overview_baseline() -> SharedSnapshot {
        let mut request = snapshot_request();
        request.overview_version = 10;
        request
            .sessions
            .value
            .push(session_candidate("session-c", SessionActivity::AwaitingDecision, 6));
        build(&request).expect("the changed baseline")
    }

    fn moved_generation_baseline() -> SharedSnapshot {
        let mut request = snapshot_request();
        request.control_generation = 8;
        build(&request).expect("the next generation builds its own baseline")
    }

    /// A baseline of another scope, with its own content.
    fn baseline_of(scope: &SharedScope) -> SharedSnapshot {
        let mut request = snapshot_request();
        request.scope = scope.clone();
        request.boundary.scope = scope.clone();
        request.roles.scope = scope.clone();
        request.project.scope = scope.clone();
        request.catalog.scope = scope.clone();
        request.sessions.scope = scope.clone();
        build(&request).expect("the other scope builds its own baseline")
    }

    fn open_request() -> SessionOpenRequest {
        SessionOpenRequest {
            tier: WorkspaceIntelligenceTier::Intelligent,
            entry: AssemblyEntry::GovernanceRole {
                role: "permission-manager".to_owned(),
            },
            scope: scope(),
            control_generation: 7,
            session_id: "session-a".to_owned(),
            session_generation: 2,
            context_generation: 11,
            instance: "instance-a".to_owned(),
            head: SessionHead {
                goal: Some("ship the focused test".to_owned()),
                branch: Some("feature/52c".to_owned()),
            },
            budget: SessionBudget {
                max_increments: 8,
                max_increment_bytes: 4_096,
                max_recall_records: 8,
            },
        }
    }

    fn session() -> SessionContext {
        SessionContext::open(&open_request(), &baseline())
            .expect("an intelligent governance session gets a private context")
    }

    fn candidate() -> RecallCandidate {
        RecallCandidate {
            knowledge_id: "knowledge-a".to_owned(),
            revision: 1,
            window: "window-1".to_owned(),
        }
    }

    fn key_of(
        request: &SessionOpenRequest,
        baseline: &SharedSnapshot,
        candidate: RecallCandidate,
    ) -> RecallKey {
        let mut context =
            SessionContext::open(request, baseline).expect("the session gets a private context");
        context
            .plan(&[candidate])
            .expect("an open session plans")
            .recalls
            .into_iter()
            .next()
            .expect("a candidate nobody was shown is offered")
    }

    /// The shared segments the tail currently carries an increment for, in tail order.
    fn shared_segments(context: &SessionContext) -> Vec<ContextSegment> {
        context
            .increments()
            .iter()
            .filter_map(|increment| match increment {
                SessionIncrement::SharedSegment { segment, .. } => Some(*segment),
                SessionIncrement::Tail { .. } => None,
            })
            .collect()
    }

    /// A new session continues the baseline in force and activates its own role in ③ only.
    #[test]
    fn a_new_session_continues_the_baseline_in_force_and_activates_its_own_tail() {
        let context = session();

        assert_eq!(context.baseline(), baseline().identities());
        assert_eq!(
            context
                .baseline()
                .iter()
                .map(|identity| identity.segment)
                .collect::<Vec<_>>(),
            vec![
                ContextSegment::GovernanceContract,
                ContextSegment::ProjectBaseline,
                ContextSegment::SessionOverview,
            ],
            "a session continues the shared baseline and never a tail"
        );
        let identity = context.tail_identity().expect("an open session has a tail");
        assert_eq!(identity.segment, ContextSegment::RoleAndTask);
        assert_eq!(identity.scope, scope());
        assert_eq!(identity.control_generation, 7);
        assert_eq!(
            identity.facts,
            SegmentFacts::RoleTask {
                session_id: "session-a".to_owned(),
                session_generation: 2,
                context_generation: 11,
                role: "permission-manager".to_owned(),
            }
        );
        assert!(context.increments().is_empty());
        assert!(context.delivered().is_empty());
        assert!(!context.is_closed());
    }

    /// Blocks session-private material entering a shared baseline, and blocks two sessions of one
    /// workspace differing anywhere but in ③.
    #[test]
    fn two_sessions_of_one_workspace_share_the_baseline_and_differ_only_in_the_tail() {
        let first = session();
        let mut other = open_request();
        other.session_id = "session-b".to_owned();
        other.context_generation = 3;
        let second = SessionContext::open(&other, &baseline())
            .expect("the second session gets its own private context");

        assert_eq!(first.baseline(), second.baseline());
        assert_ne!(
            first.tail_identity(),
            second.tail_identity(),
            "the tail is session-private"
        );
        assert!(first
            .baseline()
            .iter()
            .all(|identity| identity.segment != ContextSegment::RoleAndTask));
    }

    /// Blocks an ordinary change rewriting the version an old session started on: it keeps that
    /// version and carries only the increment the change makes necessary, once.
    #[test]
    fn an_old_session_keeps_its_baseline_and_carries_only_the_necessary_increment() {
        let mut context = session();
        let started_on = context.baseline().to_vec();
        let changed = changed_overview_baseline();

        assert_eq!(
            context.reconcile(&changed, false),
            Reconcile::Adjusted {
                appended: 1,
                replaced: 0,
                withdrawn: 0,
            }
        );
        assert_eq!(
            context.baseline(),
            started_on.as_slice(),
            "an old session keeps the version it started on"
        );
        assert_eq!(context.increments().len(), 1);
        match &context.increments()[0] {
            SessionIncrement::SharedSegment { segment, to } => {
                assert_eq!(*segment, ContextSegment::SessionOverview);
                assert_eq!(to, &changed.identities()[2]);
            }
            other => panic!("an ordinary change is a shared-segment increment: {other:?}"),
        }

        assert_eq!(
            context.reconcile(&changed, false),
            Reconcile::Unchanged,
            "the change the tail already carries is not carried twice"
        );
        assert_eq!(context.increments().len(), 1);
    }

    /// Blocks a pending change invalidating a session: a storage revision that moved while nothing
    /// effective did is a commit-time fact and moves no identity.
    #[test]
    fn a_pending_change_leaves_the_session_alone() {
        let mut context = session();
        let before = context.tail_identity();

        assert_eq!(context.reconcile(&pending_baseline(), false), Reconcile::Unchanged);
        assert!(context.increments().is_empty());
        assert_eq!(context.tail_identity(), before);
    }

    /// Blocks a revocation being served from content a session still carries: a control generation
    /// that moved closes it and drops everything.
    #[test]
    fn a_control_generation_change_invalidates_the_session_and_drops_everything() {
        let mut context = session();
        assert!(context.append_tail("goal-update", "digest-1"));
        let planned = context.plan(&[candidate()]).expect("the session plans");
        assert!(context.note_sent(planned.ticket.clone()));
        assert!(!context.delivered().is_empty());

        assert_eq!(
            context.reconcile(&moved_generation_baseline(), false),
            Reconcile::Invalidated(Invalidation::ControlGeneration)
        );
        assert!(context.is_closed());
        assert!(context.baseline().is_empty());
        assert!(context.increments().is_empty());
        assert!(context.delivered().is_empty());
        assert!(
            context.tail_identity().is_none(),
            "a closed context answers no tail identity"
        );
        assert!(context.plan(&[candidate()]).is_none());
        assert!(
            !context.note_sent(planned.ticket),
            "a confirmation of a discarded context writes nothing"
        );
        assert!(
            !context.append_tail("goal-update", "digest-2"),
            "a closed context carries nothing more"
        );
    }

    /// Blocks a session continuing a baseline across an isolation dimension.
    #[test]
    fn an_owner_a_workspace_or_an_authorization_view_change_invalidates_the_session() {
        let dimensions: [fn(&mut SharedScope); 3] = [
            |scope| scope.owner = "owner-b".to_owned(),
            |scope| scope.workspace = "workspace-2".to_owned(),
            |scope| scope.authorization_view = "view-2".to_owned(),
        ];
        for mutate in dimensions {
            let mut moved = scope();
            mutate(&mut moved);
            let mut context = session();
            assert!(context.append_tail("goal-update", "digest-1"));

            assert_eq!(
                context.reconcile(&baseline_of(&moved), false),
                Reconcile::Invalidated(Invalidation::Scope),
                "a session never continues a baseline of another scope"
            );
            assert!(context.is_closed());
            assert!(context.increments().is_empty());
        }
    }

    /// Blocks a sensitive revocation waiting for a slow update or being expressed as appended text.
    #[test]
    fn a_declared_invalidation_drops_everything_the_session_carried() {
        let mut context = session();
        assert!(context.append_tail("goal-update", "digest-1"));
        let planned = context.plan(&[candidate()]).expect("the session plans");
        assert!(context.note_sent(planned.ticket));

        assert_eq!(
            context.reconcile(&baseline(), true),
            Reconcile::Invalidated(Invalidation::Declared)
        );
        assert!(context.is_closed());
        assert!(context.baseline().is_empty());
        assert!(context.increments().is_empty());
        assert!(context.delivered().is_empty());

        // The same fact, stated by the caller itself: an ON/OFF switch, a model or an
        // execution-domain change this module cannot observe.
        let mut other = session();
        assert!(other.append_tail("goal-update", "digest-1"));
        other.invalidate(Invalidation::Declared);
        assert!(other.is_closed());
        assert!(other.increments().is_empty());
        assert!(other.tail_identity().is_none());
    }

    /// Blocks a late confirmation writing into a context that no longer exists.
    #[test]
    fn a_late_acknowledgement_after_a_context_generation_change_is_discarded() {
        let mut context = session();
        let planned = context.plan(&[candidate()]).expect("the session plans");

        assert!(context.advance_context_generation(12));
        assert!(
            !context.note_sent(planned.ticket),
            "a confirmation planned for the previous context writes nothing"
        );
        assert!(context.delivered().is_empty());

        let again = context.plan(&[candidate()]).expect("the new context plans");
        assert_eq!(
            again.recalls.len(),
            1,
            "what was never delivered into this context may be offered"
        );
        assert_eq!(again.identity.facts, {
            let mut facts = planned.identity.facts.clone();
            if let SegmentFacts::RoleTask {
                context_generation, ..
            } = &mut facts
            {
                *context_generation = 12;
            }
            facts
        });
    }

    /// Blocks an unsent item suppressing a later delivery, and blocks a superseded or repeated
    /// confirmation writing.
    #[test]
    fn an_unsent_recall_is_never_deduplicated_and_only_a_current_confirmation_writes() {
        let mut context = session();
        let first = context.plan(&[candidate(), candidate()]).expect("the first plan");
        assert_eq!(first.recalls.len(), 1, "one plan offers one record once");
        assert!(context.delivered().is_empty(), "a plan delivers nothing");

        let second = context.plan(&[candidate()]).expect("the second plan");
        assert_eq!(
            second.recalls, first.recalls,
            "a plan nobody confirmed does not deduplicate the next one"
        );
        assert!(
            !context.note_sent(first.ticket),
            "a confirmation a newer plan superseded writes nothing"
        );
        assert!(context.delivered().is_empty());

        assert!(context.note_sent(second.ticket.clone()));
        assert_eq!(context.delivered().len(), 1);
        assert!(
            !context.note_sent(second.ticket),
            "one plan is confirmed once"
        );

        let third = context.plan(&[candidate()]).expect("the third plan");
        assert!(
            third.recalls.is_empty(),
            "a record this session was shown under this key is not offered again"
        );
    }

    /// Blocks one delivered record suppressing a different one: every dimension of the key is
    /// compared, and a document that changed is a new revision rather than a text question.
    #[test]
    fn a_delivered_record_is_identified_by_every_dimension_of_its_key() {
        let base = key_of(&open_request(), &baseline(), candidate());
        assert_eq!(base, key_of(&open_request(), &baseline(), candidate()));

        let mut other_owner = scope();
        other_owner.owner = "owner-b".to_owned();
        let mut owner_request = open_request();
        owner_request.scope = other_owner.clone();
        let mut other_workspace = scope();
        other_workspace.workspace = "workspace-2".to_owned();
        let mut workspace_request = open_request();
        workspace_request.scope = other_workspace.clone();
        let mut other_view = scope();
        other_view.authorization_view = "view-2".to_owned();
        let mut view_request = open_request();
        view_request.scope = other_view.clone();

        let mut other_session = open_request();
        other_session.session_id = "session-b".to_owned();
        let mut other_session_generation = open_request();
        other_session_generation.session_generation = 3;
        let mut other_context_generation = open_request();
        other_context_generation.context_generation = 12;
        let mut other_branch = open_request();
        other_branch.head.branch = Some("feature/other".to_owned());

        let mut other_id = candidate();
        other_id.knowledge_id = "knowledge-b".to_owned();
        let mut other_revision = candidate();
        other_revision.revision = 2;
        let mut other_window = candidate();
        other_window.window = "window-2".to_owned();

        let variants = [
            (
                "owner",
                key_of(&owner_request, &baseline_of(&other_owner), candidate()),
            ),
            (
                "workspace",
                key_of(&workspace_request, &baseline_of(&other_workspace), candidate()),
            ),
            (
                "authorization view",
                key_of(&view_request, &baseline_of(&other_view), candidate()),
            ),
            ("session", key_of(&other_session, &baseline(), candidate())),
            (
                "session generation",
                key_of(&other_session_generation, &baseline(), candidate()),
            ),
            (
                "context generation",
                key_of(&other_context_generation, &baseline(), candidate()),
            ),
            ("branch", key_of(&other_branch, &baseline(), candidate())),
            ("knowledge id", key_of(&open_request(), &baseline(), other_id)),
            (
                "revision",
                key_of(&open_request(), &baseline(), other_revision),
            ),
            ("window", key_of(&open_request(), &baseline(), other_window)),
        ];
        for (dimension, key) in variants {
            assert_ne!(key, base, "a record of another {dimension} is another record");
        }

        // And the same session: a record it was shown never suppresses another id, revision or
        // window.
        let mut context = session();
        let planned = context.plan(&[candidate()]).expect("the first plan");
        assert!(context.note_sent(planned.ticket));
        let mut other_id = candidate();
        other_id.knowledge_id = "knowledge-b".to_owned();
        let mut other_revision = candidate();
        other_revision.revision = 2;
        let mut other_window = candidate();
        other_window.window = "window-2".to_owned();
        let next = context
            .plan(&[candidate(), other_id, other_revision, other_window])
            .expect("the next plan");
        assert_eq!(
            next.recalls.len(),
            3,
            "only the record already shown under this exact key is skipped"
        );
    }

    /// Blocks a compaction keeping old content, and blocks a recall being suppressed by a record
    /// delivered into a context that no longer exists.
    #[test]
    fn a_compaction_swaps_the_baseline_and_allows_a_recall_again() {
        let mut context = session();
        assert!(context.append_tail("goal-update", "digest-1"));
        let planned = context.plan(&[candidate()]).expect("the session plans");
        assert!(context.note_sent(planned.ticket.clone()));
        let changed = changed_overview_baseline();
        assert!(matches!(
            context.reconcile(&changed, false),
            Reconcile::Adjusted { .. }
        ));

        assert_eq!(context.compact(&changed, 12), Compaction::Rebased);
        assert_eq!(context.baseline(), changed.identities());
        assert!(context.increments().is_empty());
        assert!(context.delivered().is_empty());
        assert!(
            !context.note_sent(planned.ticket),
            "a confirmation of the discarded context writes nothing"
        );

        let again = context.plan(&[candidate()]).expect("the rebased session plans");
        assert_eq!(
            again.recalls.len(),
            1,
            "a compaction allows a recall again"
        );
    }

    /// Blocks a compaction being used to cross an authorization change.
    #[test]
    fn a_compaction_that_would_cross_an_authorization_change_invalidates_instead() {
        let mut context = session();
        assert_eq!(
            context.compact(&moved_generation_baseline(), 12),
            Compaction::Invalidated(Invalidation::ControlGeneration)
        );
        assert!(context.is_closed());

        let mut other = session();
        assert_eq!(
            other.compact(&baseline_of(&other_scope()), 12),
            Compaction::Invalidated(Invalidation::Scope)
        );
        assert!(other.is_closed());
    }

    /// Blocks a context generation moving backwards, which would let a record of a later context
    /// suppress an earlier one.
    #[test]
    fn a_context_generation_never_moves_backwards() {
        let mut context = session();

        assert!(!context.advance_context_generation(11), "the same generation");
        assert!(!context.advance_context_generation(10), "an earlier one");
        assert!(context.advance_context_generation(12));
        assert_eq!(
            context.compact(&baseline(), 11),
            Compaction::Unchanged,
            "a compaction that does not move the context forward changes nothing"
        );
        assert_eq!(context.baseline(), baseline().identities());
    }

    /// Blocks an unbounded tail: the caller's own budget refuses what it cannot carry, and the
    /// ledger evicts its oldest record, which costs a repeated delivery and never a wrong
    /// suppression.
    #[test]
    fn the_tail_and_the_ledger_stay_inside_the_callers_budget() {
        let mut counted = open_request();
        counted.budget = SessionBudget {
            max_increments: 1,
            max_increment_bytes: 4_096,
            max_recall_records: 1,
        };
        let mut context =
            SessionContext::open(&counted, &baseline()).expect("the bounded session");
        assert!(context.append_tail("goal-update", "digest-1"));
        assert!(
            !context.append_tail("progress", "digest-2"),
            "a tail that cannot carry the increment refuses it"
        );
        assert_eq!(context.increments().len(), 1);
        assert_eq!(
            context.reconcile(&changed_overview_baseline(), false),
            Reconcile::Overflow { refused: 1 },
            "a necessary change that does not fit is refused whole"
        );
        assert_eq!(
            context.increments().len(),
            1,
            "nothing is dropped to make room"
        );

        let mut byte_bounded = open_request();
        byte_bounded.budget = SessionBudget {
            max_increments: 8,
            max_increment_bytes: 8,
            max_recall_records: 4,
        };
        let mut tight =
            SessionContext::open(&byte_bounded, &baseline()).expect("the byte-bounded session");
        assert!(
            !tight.append_tail("goal-update", "digest-1"),
            "the byte budget refuses an increment that does not fit"
        );
        assert!(tight.increments().is_empty());

        let first = context.plan(&[candidate()]).expect("the first plan");
        assert!(context.note_sent(first.ticket));
        let mut second_candidate = candidate();
        second_candidate.knowledge_id = "knowledge-b".to_owned();
        let second = context.plan(&[second_candidate]).expect("the second plan");
        assert!(context.note_sent(second.ticket));
        assert_eq!(context.delivered().len(), 1);
        assert_eq!(context.truncated_recall_records(), 1);
    }

    /// Blocks an unstable tail and blocks planning moving anything: the same state plans the same
    /// tail, and a plan that was never sent changes no identity and delivers nothing.
    #[test]
    fn one_state_always_plans_the_same_tail_and_planning_moves_nothing() {
        let mut context = session();
        assert!(context.append_tail("goal-update", "digest-1"));
        let before = context.tail_identity();

        let first = context.plan(&[]).expect("the first plan");
        let second = context.plan(&[]).expect("the second plan");
        assert_eq!(first.identity, second.identity);
        assert_eq!(Some(first.identity), before);
        assert_eq!(first.increments, second.increments);
        assert!(context.delivered().is_empty());

        // An append-only tail: the same increment is never carried twice, and material the caller
        // updated is carried again under its new digest.
        assert!(!context.append_tail("goal-update", "digest-1"));
        assert!(context.append_tail("goal-update", "digest-2"));
        assert_ne!(context.tail_identity(), before);
        assert!(!context.append_tail("  ", "digest-3"));
    }

    /// Blocks governance context reaching an ordinary business session or an off or baseline scope.
    #[test]
    fn an_off_or_baseline_scope_and_an_ordinary_session_get_no_session_context() {
        for tier in [
            WorkspaceIntelligenceTier::Off,
            WorkspaceIntelligenceTier::Baseline,
        ] {
            let mut request = open_request();
            request.tier = tier;
            assert!(
                SessionContext::open(&request, &baseline()).is_none(),
                "{tier:?} gets no session context"
            );
        }

        let mut ordinary = open_request();
        ordinary.entry = AssemblyEntry::OrdinarySession;
        assert!(
            SessionContext::open(&ordinary, &baseline()).is_none(),
            "an ordinary session is never given governance context"
        );
    }

    /// Blocks a session anchoring to a baseline it was not admitted under, and to a session that
    /// cannot be named.
    #[test]
    fn a_baseline_this_run_was_not_admitted_under_is_refused() {
        let mut other_scope_request = open_request();
        other_scope_request.scope = other_scope();
        assert!(SessionContext::open(&other_scope_request, &baseline()).is_none());

        let mut other_generation = open_request();
        other_generation.control_generation = 8;
        assert!(SessionContext::open(&other_generation, &baseline()).is_none());

        let mut unnamed = open_request();
        unnamed.session_id = "  ".to_owned();
        assert!(SessionContext::open(&unnamed, &baseline()).is_none());

        let mut unnamed_instance = open_request();
        unnamed_instance.instance = "  ".to_owned();
        assert!(
            SessionContext::open(&unnamed_instance, &baseline()).is_none(),
            "a context that cannot say which incarnation it is cannot fence a receipt"
        );
    }

    /// Blocks a session continuing a baseline that is not a shared baseline any more: one that
    /// carries session-private material, one that mixes scopes or generations, and one that lost a
    /// segment this session continues.
    #[test]
    fn a_baseline_that_is_not_a_shared_baseline_is_never_continued() {
        let shared = baseline().identities().to_vec();
        assert!(shared_only(&shared));
        assert_eq!(continuation_refusal(&shared, &shared), None);

        let mut with_tail = shared.clone();
        with_tail.push(segment_identity(
            ContextSegment::RoleAndTask,
            &scope(),
            7,
            "tail-digest",
            SegmentFacts::RoleTask {
                session_id: "session-a".to_owned(),
                session_generation: 2,
                context_generation: 11,
                role: "permission-manager".to_owned(),
            },
        ));
        assert!(!shared_only(&with_tail));
        assert_eq!(
            continuation_refusal(&shared, &with_tail),
            Some(Invalidation::UnusableBaseline)
        );

        let mut shortened = shared.clone();
        shortened.pop();
        assert_eq!(
            continuation_refusal(&shared, &shortened),
            Some(Invalidation::UnusableBaseline),
            "a segment that disappeared cannot be withdrawn by appending to the tail"
        );
        assert_eq!(
            continuation_refusal(&[], &shared),
            Some(Invalidation::UnusableBaseline)
        );

        let mut mixed_generation = shared.clone();
        mixed_generation[1].control_generation = 8;
        assert_eq!(
            continuation_refusal(&shared, &mixed_generation),
            Some(Invalidation::ControlGeneration)
        );
        let mut mixed_scope = shared.clone();
        mixed_scope[1].scope = other_scope();
        assert_eq!(
            continuation_refusal(&shared, &mixed_scope),
            Some(Invalidation::Scope)
        );
    }

    /// Diagnostic: pins that this module keeps no body, writes nothing, reads nothing, holds no
    /// process-wide state and builds its keys through the 52A contract and the 52B snapshot.
    #[test]
    fn nothing_is_written_and_no_body_is_kept() {
        let source = include_str!("session_context.rs").replace("\r\n", "\n");
        let production = source
            .split("#[cfg(test)]\nmod tests")
            .next()
            .expect("the source reads");
        for forbidden in [
            "std::fs",
            "tokio::fs",
            "PathManager",
            "SystemTime",
            "Instant",
            "OnceLock",
            "Mutex",
            "static ",
            "reqwest",
            "read_merge_input",
            "spawn",
        ] {
            assert!(
                !production.contains(forbidden),
                "a session context writes nothing, reads nothing and holds no process-wide state: {forbidden}"
            );
        }
        assert!(
            production.contains("use super::context_snapshot::{ContentDigest, SharedSnapshot};"),
            "the shared baseline and its digest are reused, never copied"
        );
        assert!(
            production.contains("segment_identity("),
            "the tail key is the 52A contract's own"
        );
    }

    /// Blocks an old receipt committing a new plan: a context reopened for the same session under
    /// another session generation must not accept the previous incarnation's ticket, even though the
    /// session id, the context generation and the plan position are all the same.
    #[test]
    fn a_ticket_of_another_session_generation_never_confirms_a_new_context() {
        let mut first = session();
        let planned = first.plan(&[candidate()]).expect("the first context plans");

        let mut reopened_request = open_request();
        reopened_request.session_generation = 3;
        let mut reopened = SessionContext::open(&reopened_request, &baseline())
            .expect("the reopened context gets its own private context");
        let current = reopened.plan(&[candidate()]).expect("the reopened context plans");

        assert!(
            !reopened.note_sent(planned.ticket),
            "a receipt of another session generation writes nothing"
        );
        assert!(reopened.delivered().is_empty());
        assert!(reopened.note_sent(current.ticket));
        assert_eq!(reopened.delivered().len(), 1);
    }

    /// Blocks a receipt crossing an isolation dimension: a ticket minted under one owner, workspace
    /// or authorization view never confirms a plan of another.
    #[test]
    fn a_ticket_of_another_scope_never_confirms_a_new_context() {
        let mut first = session();
        let planned = first.plan(&[candidate()]).expect("the first scope plans");

        let mut other_request = open_request();
        other_request.scope = other_scope();
        let mut other = SessionContext::open(&other_request, &baseline_of(&other_scope()))
            .expect("the other scope gets its own private context");
        let current = other.plan(&[candidate()]).expect("the other scope plans");

        assert!(
            !other.note_sent(planned.ticket),
            "a receipt of another scope writes nothing"
        );
        assert!(other.delivered().is_empty());
        assert!(other.note_sent(current.ticket));
        assert_eq!(other.delivered().len(), 1);
    }

    /// Blocks a receipt of one context instance confirming another instance that happens to carry
    /// the same facts: the same session, scope and generations are not the same context.
    #[test]
    fn a_ticket_of_another_context_instance_never_confirms_this_one() {
        let mut first = session();
        let planned = first.plan(&[candidate()]).expect("the first instance plans");

        let mut other_instance = open_request();
        other_instance.instance = "instance-b".to_owned();
        let mut second = SessionContext::open(&other_instance, &baseline())
            .expect("the second instance gets its own private context");
        let current = second.plan(&[candidate()]).expect("the second instance plans");

        assert!(
            !second.note_sent(planned.ticket),
            "a receipt of another context instance writes nothing"
        );
        assert!(second.delivered().is_empty());
        assert!(second.note_sent(current.ticket));
        assert_eq!(second.delivered().len(), 1);
    }

    /// Blocks a receipt confirming a plan it was not minted for: the ticket carries the position and
    /// the digest of the records the plan offers, so a forged or reused position writes nothing.
    #[test]
    fn a_receipt_confirms_only_the_plan_it_was_minted_for() {
        let mut context = session();
        let planned = context.plan(&[candidate()]).expect("the session plans");

        let mut another_plan = planned.ticket.clone();
        another_plan.plan_digest = "another-plan".to_owned();
        assert!(
            !context.note_sent(another_plan),
            "a receipt of another plan's records writes nothing"
        );
        let mut another_position = planned.ticket.clone();
        another_position.seq += 1;
        assert!(
            !context.note_sent(another_position),
            "a receipt of another plan position writes nothing"
        );
        assert!(context.delivered().is_empty());

        assert!(context.note_sent(planned.ticket));
        assert_eq!(context.delivered().len(), 1);
    }

    /// Blocks a revert leaving a stale increment behind: when a segment returns to the version this
    /// session started on, the tail carries no increment for it any more.
    #[test]
    fn a_segment_that_returns_to_its_baseline_withdraws_its_increment() {
        let mut context = session();
        let changed = changed_overview_baseline();
        assert!(!matches!(
            context.reconcile(&changed, false),
            Reconcile::Unchanged
        ));
        assert_eq!(
            shared_segments(&context),
            vec![ContextSegment::SessionOverview]
        );

        let reverted = context.reconcile(&baseline(), false);
        assert!(
            !matches!(reverted, Reconcile::Unchanged),
            "a segment that moved back is a change the tail has to answer"
        );
        assert!(
            shared_segments(&context).is_empty(),
            "the tail carries no increment for a segment that is back at its baseline"
        );
    }

    /// Blocks superseded increments stacking up: a segment that moves again replaces its entry, so
    /// the tail carries the last effective version and stays bounded.
    #[test]
    fn a_segment_that_moves_again_replaces_its_increment_instead_of_stacking_them() {
        let mut context = session();
        let first_move = changed_overview_baseline();
        let mut second_request = snapshot_request();
        second_request.overview_version = 11;
        let second_move = build(&second_request).expect("the second move builds a baseline");

        assert!(!matches!(
            context.reconcile(&first_move, false),
            Reconcile::Unchanged
        ));
        assert!(!matches!(
            context.reconcile(&second_move, false),
            Reconcile::Unchanged
        ));

        assert_eq!(
            shared_segments(&context),
            vec![ContextSegment::SessionOverview],
            "one segment carries one increment, the last effective one"
        );
        match &context.increments()[0] {
            SessionIncrement::SharedSegment { to, .. } => {
                assert_eq!(to, &second_move.identities()[2]);
            }
            other => panic!("the tail carries the newest version: {other:?}"),
        }
        assert_eq!(
            context.reconcile(&second_move, false),
            Reconcile::Unchanged,
            "a repeated reconcile of the same baseline changes nothing"
        );
    }

    /// Blocks an unbounded shared tail: however often a segment moves, the tail carries at most one
    /// entry for it.
    #[test]
    fn the_tail_never_carries_two_increments_for_one_segment() {
        let mut context = session();
        for version in 10..16 {
            let mut request = snapshot_request();
            request.overview_version = version;
            let moved = build(&request).expect("the moved baseline");
            context.reconcile(&moved, false);
            assert!(
                shared_segments(&context).len() <= 1,
                "a segment that moved again never stacks a second increment"
            );
        }
        assert_eq!(
            shared_segments(&context),
            vec![ContextSegment::SessionOverview]
        );
    }
}
