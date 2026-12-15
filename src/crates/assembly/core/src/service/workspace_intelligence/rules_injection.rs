//! Wiring the rules projection into one turn's system prompt: the per-Session memory of what a
//! Session has already been shown, and the one read that decides what this turn appends.
//!
//! # Where the text goes
//!
//! A turn's system prompt is the template-built core plus a rules tail. The core is what the prompt
//! cache stores and answers (`SessionManager::cached_system_prompt` / `remember_system_prompt`),
//! so the tail is composed **after** that lookup and is never written into the cache. The cached
//! value therefore keeps being exactly the template core, and a restarted process re-renders the
//! section at the front instead of reusing a tail nobody could keep in step with the effective set.
//! The prompt cache identity stays what it was: it keys the thing that must not change between
//! turns, and the rules tail is appended after it, never inside it.
//!
//! # Online turns only append
//!
//! A system prompt is rebuilt from its core on every turn, so the text a turn injects is the
//! **whole** projection its Session has been shown, placed after the core: the earlier rules keep
//! reaching the model, and because the projection only grows by appending, the prefix stays
//! byte-identical for a model's prompt cache. [`DeliveredRules`] remembers, per Session and in
//! memory only, that projection and the statements it carries as live. What a turn *adds* is
//! [`append_only_tail`], and a rule that left the effective set is expressed as one appended
//! invalidation directive naming it, so the delivered text is never rewritten. A rule is never
//! appended twice: an id this Session already delivered is skipped, and an id whose invalidation
//! was already appended leaves the remembered live set, so it is neither invalidated again nor
//! silently revived.
//!
//! # Compaction discards the projection
//!
//! A compaction summary is not a projection. [`DeliveredRules::note_compaction`] records that the
//! next assembly must rebuild, and that assembly answers [`rebuild_after_compaction`]: the whole
//! currently effective set at the front, with the earlier text and its tails discarded. A rule
//! retired before the compaction therefore cannot come back through the summary, and nothing is
//! appended twice.
//!
//! # The assembly plans, the send boundary confirms
//!
//! Composing a tail is not delivering it. A prompt is assembled long before its request leaves the
//! process - the scaffold is resolved once per stage, and the first attempt may be many tool rounds,
//! a compaction or a retry later - so a turn that is revoked, cancelled or switched off in that
//! window sends nothing at all. [`DeliveredRules::plan`] therefore records a **plan** and leaves the
//! delivered projection untouched; only [`note_sent`], called by the send boundary once a request was
//! really opened, writes what the model was shown. A plan that was never sent is forgotten by the
//! next assembly, so a rule nobody read is never named by an invalidation directive and never
//! suppresses a later delivery.
//!
//! The last controllable point is the attempt loop of the round executor, which also owns the
//! retries. The prompt a request carries is bound to its assembly by a [`RulesCredential`]: the
//! tail-less core it was composed from and the composed prompt itself, byte for byte.
//! [`revalidate_before_send`] answers once per attempt, and it always re-reads: the owner and
//! workspace scope, the switch and its control generation, and the effective set are read again and
//! the prompt is composed again from that core. When the authorization in force still answers the
//! composed prompt, the request is sent as assembled; when it moved - a rule revoked, a scope
//! switched off, a scope this host can no longer attribute - the boundary answers the prompt the
//! current authorization composes and the request carries that instead, so the turn keeps running
//! without ever carrying a tail nobody authorized. The boundary never refuses to send, never guesses
//! a match by searching a request for text, and holds the memory lock for the plan, the re-check
//! answer and the confirmation only, never across a store read or a network call.
//!
//! A Session entry that was lost, overwritten or evicted cannot turn a tail-bearing request into an
//! unchecked one, because the request carries the facts it needs to re-assemble; and every attempt
//! plans again, so a confirmation only ever records what that attempt really sent.
//!
//! # One snapshot per scope, shared by every Session
//!
//! The Session-independent projections of an effective set - what a first delivery answers, what a
//! rebuild after a compaction answers, and the front text an append compares against - are facts of
//! the scope, not of the Session that happened to read first. [`SharedSnapshots`] keeps one
//! immutable snapshot per key, and every other Session reuses it. The key is the whole admission of
//! a reuse: the path owner the read came from, the owner-and-workspace scope it resolved, the
//! control generation it observed and the digest of the effective set. A storage revision is
//! deliberately **not** part of it: it is a commit-time fact of the document, and the effective
//! prefix may not change with it. Nothing here is decided by a file timestamp. A snapshot is built
//! under the store lock and handed out behind an [`Arc`], so a plan can never observe a half-built
//! one, and the store is bounded by [`MAX_SHARED_SNAPSHOTS`].
//!
//! This saves rendering, never reading: every assembly and every send boundary still reads the
//! scope, the control record and the effective set, because that read is the only authoritative
//! answer to what is in force right now.
//!
//! # Cost, and what this module never does
//!
//! One assembly performs at most one effective-set read, and a scope whose switch is off performs
//! none: the tier is observed first and answers the scope before the store is opened. The send
//! boundary reads once per attempt, on purpose: it is the only way an attempt can be answered from
//! the authorization that is in force when it leaves. The switch is the whole admission - a
//! `Baseline` workspace (on, no workspace model) injects the rules that are in force, because
//! injecting them is not learning and needs no model, and only `Off` answers
//! [`RULES_SCOPE_OFF_CODE`]. The memory is bounded to [`MAX_TRACKED_SESSIONS`] Sessions and evicts
//! the least recently used one; it is a process fact, not a store, and it writes nothing.
//!
//! This module writes no file, creates no directory, starts no scan, approves no candidate, calls
//! no model, resolves no model reference and reads no clock. It never writes a repository file and
//! never names `AGENTS.md`.

use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

use openbitfun_services_core::workspace_intelligence_rules_candidate_store::read_merge_input;

use super::context_assembly::{revalidate_rule_version, RuleVersionFacts, RuleVersionVerdict};
use super::control::ControlAuthority;
use super::mode::{CapabilityDelivery, WorkspaceIntelligenceTier, WorkspaceModelResolution};
use super::rules_projection::{
    append_only_tail, project_current, rebuild_after_compaction, ProjectedRulesSection,
};
use super::scoped_read_io::{resolve_scope_handle, ScopedTierRefusal};
use crate::infrastructure::PathManager;

/// The number of Sessions whose delivered projection this process remembers.
///
/// The memory only decides what a *next* turn appends, so forgetting one Session costs one full
/// section at the front of its next prompt and nothing else: the bound is a cost ceiling, never a
/// correctness one.
pub(crate) const MAX_TRACKED_SESSIONS: usize = 64;

/// The number of scope snapshots this process shares between Sessions.
///
/// A snapshot is immutable and keyed by everything that bounds it, so evicting one only costs the
/// next read of that scope a rebuild of its projection. The bound is a cost ceiling, never a
/// correctness one.
pub(crate) const MAX_SHARED_SNAPSHOTS: usize = 8;

/// What separates the template-built core system prompt from the appended rules tail.
pub(crate) const RULES_TAIL_SEPARATOR: &str = "\n\n";

/// Stable code of a scope whose tier could not be observed.
pub(crate) const RULES_SCOPE_UNOBSERVABLE_CODE: &str = "rules_scope_unobservable";

/// Stable code of a scope whose switch is off: it is injected nothing and reads no store.
///
/// Injection needs the switch, not a model. A workspace with the switch on and no workspace model
/// (the `Baseline` tier) injects the rules that are already effective, because a rule that is in
/// force is in force whether or not a model may also learn new ones.
pub(crate) const RULES_SCOPE_OFF_CODE: &str = "rules_scope_off";

/// Stable code of a candidate store this process could not read.
pub(crate) const RULES_STORE_REFUSED_CODE: &str = "rules_store_refused";

/// The rules text one assembly carries: what goes after the core, and what is new this turn.
///
/// The two are not the same answer. A system prompt is rebuilt from its core on every turn, so the
/// text a turn injects is the **whole** projection this Session has been shown, not the new part
/// alone: otherwise the earlier rules would simply stop reaching the model. The appended part is
/// reported beside it so a caller can say what this turn added.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RulesTail {
    /// The rules text this turn's prompt carries after the core, or `None` when it carries none.
    pub text: Option<String>,
    /// What this turn appends to what the Session was already shown, when anything is new.
    pub appended: Option<String>,
    /// Stable machine-readable code of this decision, safe for a log or a test.
    pub code: &'static str,
}

impl RulesTail {
    /// A tail that injects nothing, for the stated reason.
    fn nothing(code: &'static str) -> Self {
        Self {
            text: None,
            appended: None,
            code,
        }
    }

    /// Whether this turn injects no rules text at all.
    pub(crate) fn is_empty(&self) -> bool {
        self.text.is_none()
    }
}

/// What one Session has been shown, as far as this process remembers.
#[derive(Debug, Clone)]
enum Delivery {
    /// The section a turn already delivered, with the statements it carried live.
    Shown {
        /// The text and ids delivered so far, in the order they were delivered.
        section: ProjectedRulesSection,
        /// One entry per statement the delivered text carries as live: its id and its statement.
        statements: Vec<(String, String)>,
    },
    /// A compaction happened since the last delivery, so the next assembly rebuilds at the front.
    NeedsRebuild,
}

/// One remembered Session and its recency.
#[derive(Debug, Clone)]
struct SessionProjection {
    session_id: String,
    /// What this Session was really shown. `None` until a send confirms a delivery.
    delivered: Option<Delivery>,
    /// The assembly this Session planned last, confirmed or not.
    plan: Option<Plan>,
    /// Monotonic touch counter; the smallest value is the least recently used entry.
    touched: u64,
}

/// The facts one plan's tail was read under, kept for the pre-send re-check.
#[derive(Debug, Clone)]
struct PlannedSend {
    /// The workspace the assembly read for.
    workspace_id: String,
    /// The owner-and-workspace scope encoding the assembly resolved.
    scope: String,
    /// The version facts the tail was planned under.
    version: RuleVersionFacts,
}

/// One assembly of a Session, which no send has confirmed yet.
#[derive(Debug, Clone)]
struct Plan {
    /// Monotonic position of this plan; a confirmation is fenced by it.
    seq: u64,
    /// What a confirmed send records as delivered.
    next: Option<Delivery>,
    /// Set when a compaction discarded the context this plan was read for.
    invalidated: bool,
    /// Whether a send already confirmed this plan.
    committed: bool,
}

/// The proof a send boundary carries from its re-check to its confirmation.
///
/// It is opaque on purpose: a caller may only hand it back to [`note_sent`], so a stale ticket
/// cannot write a delivery that a newer plan or a compaction already superseded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SendTicket {
    session_id: String,
    seq: u64,
}

/// The credential one assembled prompt carries into the request it belongs to.
///
/// It binds the request to the assembly that produced it: the tail-less core it was composed from
/// and the composed prompt this credential owns, byte for byte. The boundary re-reads the world and
/// re-assembles from the core, so a Session entry that was lost, overwritten or evicted can never
/// turn a tail-bearing request into an unchecked one, and the request never has to be searched for
/// a tail by its text.
#[derive(Debug, Clone)]
pub(crate) struct RulesCredential {
    /// The path manager the assembly read through.
    paths: PathManager,
    session_id: String,
    workspace_id: String,
    /// The tail-less core this prompt was composed from.
    core: String,
    /// The composed prompt this credential owns, byte for byte.
    composed: String,
    /// The facts the composed tail was read under.
    planned: PlannedSend,
}

impl RulesCredential {
    /// The composed prompt this credential owns, byte for byte.
    ///
    /// A send boundary finds the request's message by this identity and replaces it; it never
    /// searches a request for a tail.
    pub(crate) fn composed_prompt(&self) -> &str {
        &self.composed
    }
}

/// What a send boundary answers for one attempt.
#[derive(Debug, Clone)]
pub(crate) enum SendGate {
    /// The authorization in force answers the prompt the assembly composed; this ticket records
    /// what the request delivers.
    Send {
        /// The ticket that records the delivery once the request really reaches a model.
        ticket: SendTicket,
        /// The credential the next attempt re-checks under.
        credential: RulesCredential,
    },
    /// The prompt this credential owns (`composed`) must be replaced by `prompt` before the
    /// request is opened; `ticket` records what the rewritten request delivers, when it delivers
    /// a tail at all.
    Rewrite {
        /// The prompt this credential owns and the boundary may replace.
        composed: String,
        /// The prompt the request must carry instead.
        prompt: String,
        /// The ticket that records the delivery once the request really reaches a model.
        ticket: Option<SendTicket>,
        /// The credential the next attempt re-checks under.
        credential: RulesCredential,
    },
}

/// Everything that bounds one shared snapshot.
///
/// The key is the whole admission of a reuse: the path owner the read came from, the
/// owner-and-workspace scope it resolved, the control generation it observed and the digest of the
/// effective set the projections were rendered from. A storage revision is deliberately **not** part
/// of it: it is a commit-time fact of the document, and the effective prefix may not change with
/// it. Nothing here is derived from a file timestamp.
#[derive(Debug, Clone, PartialEq, Eq)]
struct SnapshotKey {
    /// The candidate root this read came from, so two owners never share a snapshot.
    owner: String,
    /// The owner-and-workspace scope encoding the read resolved.
    scope: String,
    /// The control generation the read observed: the authorization this snapshot was read under.
    generation: u64,
    /// The digest of the effective set the projections were rendered from.
    digest: String,
}

/// One immutable read of a scope's effective rules, with the Session-independent projections of it.
///
/// A Session only ever reads this: the projection of a first delivery, the projection a rebuild
/// after a compaction answers, and the front text an append compares against are facts of the
/// effective set, not of the Session that happened to read first. It is built under the store lock
/// and handed out behind an [`Arc`], so a plan can never observe a half-built snapshot.
#[derive(Debug, Clone)]
struct RulesSnapshot {
    /// The effective set this snapshot was rendered from, in the store's own order.
    rules: Vec<(String, String)>,
    /// The content digest the projections were rendered under.
    version: u64,
    /// What a first delivery of this set answers.
    front: (RulesTail, Option<Delivery>),
    /// What the first assembly after a compaction answers.
    rebuild: (RulesTail, Option<Delivery>),
    /// The text a front render produces, which an append compares against what a Session carries.
    front_text: String,
}

impl RulesSnapshot {
    /// Renders the Session-independent projections of one effective set.
    fn build(effective: &[(String, String)], version: u64) -> Self {
        let front = DeliveredRules::front(effective, version, project_current);
        let rebuild = DeliveredRules::front(effective, version, rebuild_after_compaction);
        let front_text = front.0.text.clone().unwrap_or_default();
        Self {
            rules: effective.to_vec(),
            version,
            front,
            rebuild,
            front_text,
        }
    }
}

/// The snapshots one process shares between Sessions, bounded by [`MAX_SHARED_SNAPSHOTS`].
#[derive(Debug)]
pub(crate) struct SharedSnapshots {
    inner: Mutex<SnapshotMemory>,
}

/// The interior state: the entries, the touch counter and the build/reuse counters.
#[derive(Debug, Default)]
struct SnapshotMemory {
    entries: Vec<SnapshotEntry>,
    tick: u64,
    builds: u64,
    reuses: u64,
}

/// One remembered snapshot and its recency.
#[derive(Debug)]
struct SnapshotEntry {
    key: SnapshotKey,
    snapshot: Arc<RulesSnapshot>,
    /// Monotonic touch counter; the smallest value is the least recently used entry.
    touched: u64,
}

impl Default for SharedSnapshots {
    fn default() -> Self {
        Self {
            inner: Mutex::new(SnapshotMemory::default()),
        }
    }
}

impl SharedSnapshots {
    /// An empty store. Production uses [`installed_snapshots`]; a test uses its own instance.
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Takes the store, ignoring a poisoned lock: a panic in one assembly must not lose the
    /// snapshot every other Session reuses.
    fn lock(&self) -> MutexGuard<'_, SnapshotMemory> {
        self.inner.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Answers the immutable snapshot of this key, building it once.
    ///
    /// The build is pure computation over the effective set the caller has just read - no store
    /// read, no clock, no await - so it happens under the lock and no reader can observe a
    /// half-built snapshot.
    fn shared(
        &self,
        key: SnapshotKey,
        build: impl FnOnce() -> RulesSnapshot,
    ) -> Arc<RulesSnapshot> {
        let mut memory = self.lock();
        memory.tick = memory.tick.saturating_add(1);
        let touched = memory.tick;
        let reused = memory
            .entries
            .iter_mut()
            .find(|entry| entry.key == key)
            .map(|entry| {
                entry.touched = touched;
                Arc::clone(&entry.snapshot)
            });
        if let Some(snapshot) = reused {
            memory.reuses = memory.reuses.saturating_add(1);
            return snapshot;
        }
        let snapshot = Arc::new(build());
        memory.builds = memory.builds.saturating_add(1);
        memory.entries.push(SnapshotEntry {
            key,
            snapshot: Arc::clone(&snapshot),
            touched,
        });
        evict_snapshots(&mut memory);
        snapshot
    }

    /// How many snapshots this process shares right now.
    #[cfg(test)]
    pub(crate) fn tracked(&self) -> usize {
        self.lock().entries.len()
    }

    /// How many snapshots were built, and how many reads reused one instead of building.
    #[cfg(test)]
    pub(crate) fn stats(&self) -> (u64, u64) {
        let memory = self.lock();
        (memory.builds, memory.reuses)
    }
}

/// Drops the least recently used snapshots until the store fits its bound.
fn evict_snapshots(memory: &mut SnapshotMemory) {
    while memory.entries.len() > MAX_SHARED_SNAPSHOTS {
        let Some((index, _)) = memory
            .entries
            .iter()
            .enumerate()
            .min_by_key(|(_, entry)| entry.touched)
        else {
            return;
        };
        memory.entries.remove(index);
    }
}

/// The process-wide snapshots the prompt assembly shares between Sessions.
fn installed_snapshots() -> &'static SharedSnapshots {
    static INSTALLED: OnceLock<SharedSnapshots> = OnceLock::new();
    INSTALLED.get_or_init(SharedSnapshots::new)
}

/// The remembered projections of one process, bounded by [`MAX_TRACKED_SESSIONS`].
#[derive(Debug)]
pub(crate) struct DeliveredRules {
    inner: Mutex<Memory>,
}
/// The interior state: the entries, the touch counter and the plan counter.
#[derive(Debug, Default)]
struct Memory {
    entries: Vec<SessionProjection>,
    tick: u64,
    plans: u64,
}

impl Default for DeliveredRules {
    fn default() -> Self {
        Self {
            inner: Mutex::new(Memory::default()),
        }
    }
}

impl DeliveredRules {
    /// An empty memory. Production uses [`installed`]; a test uses its own instance.
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Takes the memory, ignoring a poisoned lock: a panic in one assembly must not lose the
    /// delivered set of every other Session.
    fn lock(&self) -> MutexGuard<'_, Memory> {
        self.inner.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// How many Sessions this memory holds right now.
    #[cfg(test)]
    pub(crate) fn tracked(&self) -> usize {
        self.lock().entries.len()
    }

    /// The ticket of this Session's latest plan, so a test can state which plan a send confirmed.
    #[cfg(test)]
    pub(crate) fn latest_ticket(&self, session_id: &str) -> Option<SendTicket> {
        let memory = self.lock();
        let entry = memory
            .entries
            .iter()
            .find(|entry| entry.session_id == session_id)?;
        Some(SendTicket {
            session_id: session_id.to_owned(),
            seq: entry.plan.as_ref()?.seq,
        })
    }

    /// Records that a compaction discarded this Session's context.
    ///
    /// The next assembly of this Session answers [`rebuild_after_compaction`] instead of a tail, so
    /// the front of the new context carries the currently effective set only. A plan that was read
    /// for the discarded context is invalidated as well: its tail may no longer be sent, and a late
    /// confirmation of it must not write a delivery the compaction already threw away.
    pub(crate) fn note_compaction(&self, session_id: &str) {
        let mut memory = self.lock();
        memory.tick = memory.tick.saturating_add(1);
        let touched = memory.tick;
        match memory
            .entries
            .iter_mut()
            .find(|entry| entry.session_id == session_id)
        {
            Some(entry) => {
                entry.delivered = Some(Delivery::NeedsRebuild);
                if let Some(plan) = entry.plan.as_mut() {
                    plan.invalidated = true;
                }
                entry.touched = touched;
            }
            None => memory.entries.push(SessionProjection {
                session_id: session_id.to_owned(),
                delivered: Some(Delivery::NeedsRebuild),
                plan: None,
                touched,
            }),
        }
        evict(&mut memory);
    }

    /// Composes the rules text this Session's next prompt carries after its core.
    ///
    /// `effective` is the scope's current effective set in the store's own order and `version` is
    /// metadata of the projection, never rendered. A first assembly (or the first after a
    /// compaction) answers the whole section; a later one answers that same text with only the new
    /// rules after it, plus one invalidation directive per rule that left the effective set since
    /// it was delivered. A Session with nothing effective is injected nothing at all.
    ///
    /// Composing records a **plan** and leaves the delivered projection alone: the tail becomes
    /// delivered only when a send boundary confirms it with [`Self::note_sent`].
    #[cfg(test)]
    pub(crate) fn plan(
        &self,
        session_id: &str,
        effective: &[(String, String)],
        version: u64,
    ) -> RulesTail {
        self.plan_with_send(session_id, effective, version).0
    }

    /// Composes the tail and answers the ticket a send boundary confirms it with.
    ///
    /// This is the entry a caller that already holds an effective set uses; production shares one
    /// [`RulesSnapshot`] per scope through [`SharedSnapshots`] instead, so the Session-independent
    /// projections are rendered once per key rather than once per read.
    #[cfg(test)]
    pub(crate) fn plan_with_send(
        &self,
        session_id: &str,
        effective: &[(String, String)],
        version: u64,
    ) -> (RulesTail, SendTicket) {
        let snapshot = RulesSnapshot::build(effective, version);
        self.plan_with_snapshot(session_id, &snapshot)
    }

    /// Composes the tail from an immutable snapshot of the scope's effective set.
    fn plan_with_snapshot(
        &self,
        session_id: &str,
        snapshot: &RulesSnapshot,
    ) -> (RulesTail, SendTicket) {
        let mut memory = self.lock();
        memory.tick = memory.tick.saturating_add(1);
        let touched = memory.tick;
        let remembered = memory
            .entries
            .iter()
            .find(|entry| entry.session_id == session_id)
            .and_then(|entry| entry.delivered.clone());

        let (tail, next) = match remembered {
            None => snapshot.front.clone(),
            Some(Delivery::NeedsRebuild) => snapshot.rebuild.clone(),
            Some(Delivery::Shown {
                section,
                statements,
            }) => Self::append(section, statements, snapshot),
        };

        memory.plans = memory.plans.saturating_add(1);
        let ticket = SendTicket {
            session_id: session_id.to_owned(),
            seq: memory.plans,
        };
        let plan = Plan {
            seq: ticket.seq,
            next,
            invalidated: false,
            committed: false,
        };
        match memory
            .entries
            .iter_mut()
            .find(|entry| entry.session_id == session_id)
        {
            Some(entry) => {
                entry.plan = Some(plan);
                entry.touched = touched;
            }
            None => memory.entries.push(SessionProjection {
                session_id: session_id.to_owned(),
                delivered: None,
                plan: Some(plan),
                touched,
            }),
        }
        evict(&mut memory);
        (tail, ticket)
    }

    /// Supersedes this Session's plan with one that injects nothing.
    ///
    /// An assembly that answered no tail - a scope that is off, unreadable or empty - carries
    /// nothing a send boundary could confirm, and it must not leave an earlier plan behind for a
    /// later confirmation to write.
    pub(crate) fn plan_nothing(&self, session_id: &str) {
        let mut memory = self.lock();
        memory.tick = memory.tick.saturating_add(1);
        let touched = memory.tick;
        if let Some(entry) = memory
            .entries
            .iter_mut()
            .find(|entry| entry.session_id == session_id)
        {
            entry.plan = None;
            entry.touched = touched;
        }
    }

    /// Records that a request carrying this plan's tail really reached a model.
    ///
    /// The ticket fences the write on both sides: a plan a newer assembly superseded, a plan a
    /// compaction invalidated and a plan that was already confirmed write nothing, so an
    /// out-of-order or late result can never rewrite a newer delivered projection.
    pub(crate) fn note_sent(&self, ticket: SendTicket) -> bool {
        let mut memory = self.lock();
        memory.tick = memory.tick.saturating_add(1);
        let touched = memory.tick;
        let Some(entry) = memory
            .entries
            .iter_mut()
            .find(|entry| entry.session_id == ticket.session_id)
        else {
            return false;
        };
        let Some(plan) = entry.plan.as_mut() else {
            return false;
        };
        if plan.seq != ticket.seq || plan.invalidated || plan.committed {
            return false;
        }
        let Some(next) = plan.next.clone() else {
            return false;
        };
        plan.committed = true;
        entry.delivered = Some(next);
        entry.touched = touched;
        true
    }

    /// The whole effective set at the front: a first delivery, or the first after a compaction.
    fn front(
        effective: &[(String, String)],
        version: u64,
        render: fn(&[(String, String)], u64) -> super::rules_projection::ProjectedProjection,
    ) -> (RulesTail, Option<Delivery>) {
        let projection = render(effective, version);
        let code = projection.code();
        match projection.section {
            // Nothing is effective: nothing is injected, and no empty header is written.
            None => (RulesTail::nothing(code), None),
            Some(section) => {
                let text = section.text.clone();
                let statements = live_statements(&section, effective);
                (
                    RulesTail {
                        text: Some(text.clone()),
                        appended: Some(text),
                        code,
                    },
                    Some(Delivery::Shown { section, statements }),
                )
            }
        }
    }

    /// Only what is new, plus one invalidation directive per rule that is no longer effective.
    ///
    /// The answer's `text` is the whole projection this Session has been shown - the delivered text
    /// with this turn's addition after it - because the next system prompt is rebuilt from its core
    /// and must still carry every rule. `appended` is only the addition.
    fn append(
        section: ProjectedRulesSection,
        statements: Vec<(String, String)>,
        snapshot: &RulesSnapshot,
    ) -> (RulesTail, Option<Delivery>) {
        let effective = snapshot.rules.as_slice();
        let version = snapshot.version;
        let retired = retired_statements(&statements, effective);
        let tail = append_only_tail(Some(&section), effective, &retired, version);
        let code = tail.code();
        let appended = tail.text.clone();

        let delivered = format!("{}{}", section.text, appended.clone().unwrap_or_default());
        // A tail that had to omit a rule cannot carry the whole effective set: the projection is
        // saturated, and a rule that does not fit the tail - a rule a human just typed above all -
        // would be approved, listed as in force and injected nowhere. The trade-off is this turn's:
        // the rules that no longer fit the tail leave the prompt (they stay in the conversation's
        // history) so the ones that are in force can be delivered whole. That is the right priority
        // - a rule the user typed outranks one the model proposed - and it costs the prompt-cache
        // prefix once, at the point where the section was already full.
        //
        // A rebuild is only worth a turn when it would deliver something this tail could not, so the
        // question is answered by the projection itself: the text a front render would produce for
        // the effective set now, compared with the text this Session already carries. Equal means the
        // shortfall is a property of the set - nothing can be delivered, so the Session settles on
        // its text and one stable code instead of alternating `projection_overflow` and
        // `append_bound_reached` for the rest of its life. Different means the front has the room the
        // tail lacked: human rules lead there, or the set shrank (a withdrawal, or rules retired
        // since the delivery), so one rebuild delivers it. The front text is the snapshot's, so this
        // comparison never re-renders the whole section.
        let rebuild = tail.omitted > 0 && snapshot.front_text != delivered;
        let next = if rebuild {
            Some(Delivery::NeedsRebuild)
        } else {
            // The delivered text only grows, and the remembered statements follow it: an
            // invalidated rule leaves the live set (so it is invalidated once, not every turn), and
            // an appended rule joins it, so a later invalidation can name it.
            let mut ids: Vec<String> = section
                .ids
                .iter()
                .filter(|id| !tail.invalidated.contains(id))
                .cloned()
                .collect();
            ids.extend(tail.appended.iter().cloned());
            let mut live: Vec<(String, String)> = statements
                .into_iter()
                .filter(|(id, _)| !tail.invalidated.contains(id))
                .collect();
            for id in &tail.appended {
                if let Some((_, statement)) = effective.iter().find(|(live_id, _)| live_id == id) {
                    live.push((id.clone(), statement.clone()));
                }
            }
            Some(Delivery::Shown {
                section: ProjectedRulesSection {
                    version,
                    ids,
                    text: delivered.clone(),
                },
                statements: live,
            })
        };
        (
            RulesTail {
                text: Some(delivered),
                appended,
                code,
            },
            next,
        )
    }
}

/// Drops the least recently used entries until the memory fits its bound.
fn evict(memory: &mut Memory) {
    while memory.entries.len() > MAX_TRACKED_SESSIONS {
        let Some((index, _)) = memory
            .entries
            .iter()
            .enumerate()
            .min_by_key(|(_, entry)| entry.touched)
        else {
            return;
        };
        memory.entries.remove(index);
    }
}

/// The statements a section carries as live, in the order it rendered them.
///
/// A rule the section's own bound refused is not here: it was never delivered, so it can never be
/// invalidated and never suppresses a later delivery of the same id.
fn live_statements(
    section: &ProjectedRulesSection,
    effective: &[(String, String)],
) -> Vec<(String, String)> {
    section
        .ids
        .iter()
        .filter_map(|id| {
            effective
                .iter()
                .find(|(live_id, _)| live_id == id)
                .map(|(live_id, statement)| (live_id.clone(), statement.clone()))
        })
        .collect()
}

/// The statements this Session was shown that the effective set no longer carries.
///
/// Only a rule the delivered text carried is named: a rule nobody saw has nothing to invalidate,
/// and naming it would leak a rule the reader never read.
fn retired_statements(
    statements: &[(String, String)],
    effective: &[(String, String)],
) -> Vec<(String, Option<String>)> {
    statements
        .iter()
        .filter(|(id, _)| !effective.iter().any(|(live_id, _)| live_id == id))
        .map(|(id, statement)| (id.clone(), Some(statement.clone())))
        .collect()
}

/// The content digest a projection is versioned by.
///
/// The version is metadata of a delivery and is never rendered, so it only has to answer "is this
/// the same effective set as before" deterministically, without a store read, a clock or a counter
/// that a restart would reset: FNV-1a over each id and statement.
fn projection_version(effective: &[(String, String)]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for (id, statement) in effective {
        for byte in id
            .as_bytes()
            .iter()
            .chain(std::iter::once(&0u8))
            .chain(statement.as_bytes())
        {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x100_0000_01b3);
        }
    }
    hash
}

/// The digest of one effective set, as the version facts carry it.
///
/// It is the projection's own content digest - the same one the delivery is versioned by - so a
/// re-check compares facts of the same kind it planned under, never text it would have to guess a
/// match in.
fn effective_digest(version: u64) -> String {
    format!("{version:016x}")
}

/// The process-wide memory the prompt assembly uses.
pub(crate) fn installed() -> &'static DeliveredRules {
    static INSTALLED: OnceLock<DeliveredRules> = OnceLock::new();
    INSTALLED.get_or_init(DeliveredRules::new)
}

/// Appends a rules tail after a core system prompt.
///
/// The core is returned byte for byte as the prefix of the answer, so the template prefix a model's
/// prompt cache depends on never changes when a tail is added, removed or replaced. An empty core
/// takes the tail alone, and no tail answers the core unchanged.
pub(crate) fn append_rules_tail(core: String, tail: Option<&str>) -> String {
    match tail {
        None => core,
        Some(tail) if tail.is_empty() => core,
        Some(tail) if core.is_empty() => tail.to_owned(),
        Some(tail) => format!("{core}{RULES_TAIL_SEPARATOR}{tail}"),
    }
}

/// Records that a compaction discarded one Session's context.
pub(crate) fn note_compaction(session_id: &str) {
    installed().note_compaction(session_id);
}

/// Records that a request carrying this Session's planned tail really reached a model.
pub(crate) fn note_sent(ticket: SendTicket) -> bool {
    installed().note_sent(ticket)
}

/// What one planning read answers.
struct PlannedTail {
    /// The tail this read composes.
    tail: RulesTail,
    /// The ticket that records the delivery of this plan, when this scope is rules-bound.
    ticket: Option<SendTicket>,
    /// The facts this read observed, when this scope is rules-bound.
    planned: Option<PlannedSend>,
}

/// One read of the scope, its authorization and its effective set, composed into a plan.
///
/// The tier is observed first, and only `Off` answers nothing: a workspace whose switch is off is
/// injected nothing and reads no candidate document, so it costs one control read and no store read.
/// `Baseline` and `Intelligent` both inject - the switch is what a human turned on, and a rule that
/// is in force belongs in the prompt whether or not a workspace model also learns new ones - and
/// each costs exactly one effective-set read per assembly, with no model resolution either way.
///
/// Every answer that injects nothing supersedes the Session's earlier plan, so a tail that was never
/// sent can never be confirmed afterwards.
///
/// The read is unchanged by the shared snapshot: this still reads the scope, the control record and
/// the effective set, and the snapshot only saves the Session-independent projections from being
/// rendered again for a key that is already known.
async fn plan_tail(paths: &PathManager, session_id: &str, workspace_id: &str) -> PlannedTail {
    plan_tail_with(
        paths,
        session_id,
        workspace_id,
        installed(),
        installed_snapshots(),
    )
    .await
}

/// One read of the scope through the given stores, so a test can count what a shared snapshot built
/// and reused.
async fn plan_tail_with(
    paths: &PathManager,
    session_id: &str,
    workspace_id: &str,
    memory: &DeliveredRules,
    snapshots: &SharedSnapshots,
) -> PlannedTail {
    let (control, scope) = match resolve_scope_handle(paths, workspace_id).await {
        Ok(resolved) => resolved,
        Err(refusal) => return unbound_with(memory, session_id, scope_refusal_code(refusal)),
    };
    // The tier is derived from the one control read this handle takes; the model reference is
    // never resolved, because only the tier decides whether this prompt carries rules.
    let observed = match control
        .observe(&scope, CapabilityDelivery::Delivered, |_| {
            WorkspaceModelResolution::Unresolvable
        })
        .await
    {
        Ok(observed) => observed,
        Err(_) => return unbound_with(memory, session_id, RULES_SCOPE_UNOBSERVABLE_CODE),
    };
    // Only the switch decides whether this prompt carries rules. A baseline workspace has no model
    // to learn with, but it does have rules in force - including the ones a human typed - so it
    // injects them; an off workspace has nothing in force to carry.
    if observed.mode.tier == WorkspaceIntelligenceTier::Off {
        return unbound_with(memory, session_id, RULES_SCOPE_OFF_CODE);
    }
    // A tail is only composed from an authoritative record, so the generation a later re-check
    // compares is the one this read observed.
    let ControlAuthority::Observed { generation, .. } = observed.authority else {
        return unbound_with(memory, session_id, RULES_SCOPE_UNOBSERVABLE_CODE);
    };
    let candidates_root = paths.workspace_intelligence_rules_candidates_dir();
    let read = match read_merge_input(&candidates_root, &scope.as_str(), workspace_id).await {
        Ok(read) => read,
        Err(_) => return unbound_with(memory, session_id, RULES_STORE_REFUSED_CODE),
    };
    let rules: Vec<(String, String)> = read
        .effective
        .into_iter()
        .map(|rule| (rule.candidate_id, rule.rule_text))
        .collect();
    let version = projection_version(&rules);
    let digest = effective_digest(version);
    let scope_key = scope.as_str();
    // The snapshot is keyed by everything that bounds it, so a reuse can never cross an owner, a
    // scope, an authorization or an effective set.
    let snapshot = snapshots.shared(
        SnapshotKey {
            owner: candidates_root.to_string_lossy().into_owned(),
            scope: scope_key.clone(),
            generation,
            digest: digest.clone(),
        },
        || RulesSnapshot::build(&rules, version),
    );
    let (tail, ticket) = memory.plan_with_snapshot(session_id, &snapshot);
    PlannedTail {
        tail,
        ticket: Some(ticket),
        planned: Some(PlannedSend {
            workspace_id: workspace_id.to_owned(),
            scope: scope_key,
            version: RuleVersionFacts {
                control_generation: generation,
                storage_revision: read.revision,
                effective_digest: digest,
            },
        }),
    }
}

/// Answers a read that carries no rules at all and supersedes this Session's earlier plan.
fn unbound_with(memory: &DeliveredRules, session_id: &str, code: &'static str) -> PlannedTail {
    memory.plan_nothing(session_id);
    PlannedTail {
        tail: RulesTail::nothing(code),
        ticket: None,
        planned: None,
    }
}

/// Re-assembles one request's prompt under the authorization that is in force right now.
///
/// This is the last controllable point: the round executor asks it once per attempt, so a first
/// send and every retry are both answered from the world as it is now. It re-reads the owner and
/// workspace scope, the switch and its control generation and the effective set, and composes the
/// prompt again from the **tail-less core** the credential carries. A rule that was revoked, a
/// scope that was switched off, a scope this host can no longer attribute and a store it cannot
/// read therefore never reach the model: the request either carries the tail the current
/// authorization answers, or it carries the core alone.
///
/// The composed prompt is replaced by identity - the message this credential owns, byte for byte -
/// never by searching a request for a tail. No lock is held while a store is read or a request is
/// opened.
pub(crate) async fn revalidate_before_send(credential: &RulesCredential) -> SendGate {
    let now = plan_tail(
        &credential.paths,
        &credential.session_id,
        &credential.workspace_id,
    )
    .await;
    let prompt = append_rules_tail(credential.core.clone(), now.tail.text.as_deref());
    // The authorization dimension is answered first by the contract: a control generation that
    // moved may mean a revoked switch or policy, so the composed prompt is never reused on it. The
    // owner-and-workspace scope this read resolved is part of that dimension too: a prompt composed
    // for one scope is never reused as the answer for another, even when both carry the same text.
    let still_current = now
        .planned
        .as_ref()
        .is_some_and(|current| {
            current.workspace_id == credential.planned.workspace_id
                && current.scope == credential.planned.scope
                && matches!(
                    revalidate_rule_version(&credential.planned.version, &current.version),
                    RuleVersionVerdict::Current
                )
        })
        && prompt == credential.composed;
    let next = RulesCredential {
        paths: credential.paths.clone(),
        session_id: credential.session_id.clone(),
        workspace_id: credential.workspace_id.clone(),
        core: credential.core.clone(),
        composed: prompt.clone(),
        planned: now.planned.unwrap_or_else(|| credential.planned.clone()),
    };
    if still_current {
        if let Some(ticket) = now.ticket {
            return SendGate::Send {
                ticket,
                credential: next,
            };
        }
    }
    SendGate::Rewrite {
        composed: credential.composed.clone(),
        prompt,
        ticket: now.ticket,
        credential: next,
    }
}

/// Composes one turn's system prompt: the core, unchanged, followed by this turn's rules tail.
///
/// The credential binds that prompt to the request it belongs to: a scope that is not rules-bound
/// answers none, because its prompt carries no tail and nothing a boundary could re-assemble.
pub(crate) async fn system_prompt_with_rules(
    core: String,
    paths: &PathManager,
    session_id: &str,
    workspace_id: &str,
) -> (String, RulesTail, Option<RulesCredential>) {
    system_prompt_with_rules_in(
        core,
        paths,
        session_id,
        workspace_id,
        installed(),
        installed_snapshots(),
    )
    .await
}

/// Composes one turn's system prompt through the given stores, so a test can state which snapshot
/// the read reused. Production goes through [`system_prompt_with_rules`].
pub(crate) async fn system_prompt_with_rules_in(
    core: String,
    paths: &PathManager,
    session_id: &str,
    workspace_id: &str,
    memory: &DeliveredRules,
    snapshots: &SharedSnapshots,
) -> (String, RulesTail, Option<RulesCredential>) {
    let planned = plan_tail_with(paths, session_id, workspace_id, memory, snapshots).await;
    let prompt = append_rules_tail(core.clone(), planned.tail.text.as_deref());
    let credential = planned.planned.map(|facts| RulesCredential {
        paths: paths.clone(),
        session_id: session_id.to_owned(),
        workspace_id: workspace_id.to_owned(),
        core,
        composed: prompt.clone(),
        planned: facts,
    });
    (prompt, planned.tail, credential)
}

/// The stable code of a scope this host could not resolve for a tier observation.
fn scope_refusal_code(refusal: ScopedTierRefusal) -> &'static str {
    match refusal {
        ScopedTierRefusal::ControlUnavailable => RULES_SCOPE_UNOBSERVABLE_CODE,
        other => other.as_str(),
    }
}

#[cfg(test)]
mod tests {
    use super::DeliveredRules;
    use crate::service::workspace_intelligence::rules_projection::{
        PROJECTION_COMPLETE_CODE, RULES_SECTION_TITLE,
    };

    const SESSION: &str = "session-send-boundary";
    const RULE_ID: &str = "rule-a";
    const RULE_TEXT: &str = "keep the focused test green";

    fn effective(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(id, statement)| ((*id).to_owned(), (*statement).to_owned()))
            .collect()
    }

    /// Blocks an assembly that never reached a model being remembered as delivered.
    ///
    /// A turn's prompt is composed long before its request is sent: the scaffold is resolved at
    /// `turn_start` and the first attempt can be many tool rounds, a compaction or a retry later.
    /// A turn that is revoked, cancelled or switched off in that window sends nothing, so the next
    /// assembly must still answer a first delivery instead of an append to text no model ever read.
    #[test]
    fn an_assembly_whose_send_never_happened_is_not_remembered_as_delivered() {
        let memory = DeliveredRules::new();
        let rules = effective(&[(RULE_ID, RULE_TEXT)]);
        let assembled = memory.plan(SESSION, &rules, 1);
        assert_eq!(assembled.code, PROJECTION_COMPLETE_CODE);

        // The turn is revoked before the send boundary: no model ever read this text.
        let next = memory.plan(SESSION, &rules, 1);
        assert_eq!(
            next.appended, assembled.appended,
            "an assembly whose send never happened must still be a first delivery"
        );
    }

    /// Blocks naming a rule the model never saw.
    ///
    /// An invalidation directive names a retired rule by its own statement, so a rule remembered
    /// as delivered by an assembly that never reached a model would be leaked to that model by the
    /// next assembly - the very leak the retired-statement filter exists to prevent.
    #[test]
    fn a_rule_revoked_before_the_send_is_never_named_to_the_model() {
        let memory = DeliveredRules::new();
        let rules = effective(&[(RULE_ID, RULE_TEXT)]);
        let assembled = memory.plan(SESSION, &rules, 1);
        assert!(assembled.text.is_some());

        // A human withdraws the rule before the request reaches the model.
        let after_revoke = memory.plan(SESSION, &[], 2);
        let text = after_revoke.text.clone().unwrap_or_default();
        assert!(
            !text.contains(RULE_TEXT),
            "a rule the model never read must not be named afterwards: {text}"
        );
    }

    /// Diagnostic: pins that the assembly plans and the send boundary confirms.
    ///
    /// The delivered projection may only move through the confirmation a send boundary calls, so the
    /// assembly entry must not write it and the confirmation entry must exist beside it.
    #[test]
    fn the_delivered_marker_is_written_by_a_confirmed_send_and_not_by_the_assembly() {
        let source = include_str!("rules_injection.rs").replace("\r\n", "\n");
        let production = source
            .split("#[cfg(test)]\nmod tests")
            .next()
            .expect("the source reads");
        assert!(
            production.contains("memory.plan_with_snapshot(session_id, &snapshot)"),
            "the assembly composes a plan from the immutable snapshot of its scope"
        );
        assert!(
            production.contains("pub(crate) fn note_sent(ticket: SendTicket) -> bool"),
            "the send boundary owns the confirmation"
        );
        assert!(
            production.contains("entry.delivered = Some(next);"),
            "only the confirmation writes the delivered projection"
        );
    }

    /// Diagnostic: the after-compaction boundary still rebuilds at the front.
    ///
    /// A compaction discards the context, so the next assembly must answer the whole currently
    /// effective set.
    #[test]
    fn a_compaction_after_an_unsent_assembly_still_rebuilds_at_the_front() {
        let memory = DeliveredRules::new();
        let rules = effective(&[(RULE_ID, RULE_TEXT)]);
        let assembled = memory.plan(SESSION, &rules, 1);
        memory.note_compaction(SESSION);

        let rebuilt = memory.plan(SESSION, &rules, 1);
        assert_eq!(rebuilt.code, PROJECTION_COMPLETE_CODE);
        assert_eq!(
            rebuilt.appended, assembled.appended,
            "a rebuild answers the whole section at the front"
        );
        assert!(rebuilt
            .text
            .unwrap_or_default()
            .contains(RULES_SECTION_TITLE));
    }

    /// Blocks a confirmed send being forgotten: what the model read decides what the next assembly
    /// appends, so a delivered section is never re-delivered and never silently rewritten.
    #[test]
    fn a_confirmed_send_records_the_delivery_and_the_next_assembly_appends() {
        let memory = DeliveredRules::new();
        let first = effective(&[(RULE_ID, RULE_TEXT)]);
        let planned = memory.plan(SESSION, &first, 1);
        let ticket = memory.latest_ticket(SESSION).expect("the assembly plans");
        assert!(memory.note_sent(ticket));

        let second = effective(&[(RULE_ID, RULE_TEXT), ("rule-b", "keep the diff small")]);
        let next = memory.plan(SESSION, &second, 2);
        assert_eq!(next.appended.as_deref(), Some("- keep the diff small\n"));
        assert!(
            next.text
                .clone()
                .unwrap_or_default()
                .starts_with(&planned.text.clone().unwrap_or_default()),
            "the delivered prefix is kept byte for byte"
        );
    }

    /// Blocks a second confirmation of the same plan writing again.
    #[test]
    fn a_plan_is_confirmed_once() {
        let memory = DeliveredRules::new();
        let rules = effective(&[(RULE_ID, RULE_TEXT)]);
        memory.plan(SESSION, &rules, 1);
        let ticket = memory.latest_ticket(SESSION).expect("the assembly plans");

        assert!(memory.note_sent(ticket.clone()));
        assert!(
            !memory.note_sent(ticket),
            "a repeated confirmation of one plan writes nothing"
        );
    }

    /// Blocks an out-of-order result rewriting a newer plan.
    ///
    /// Two assemblies may race a send: the older plan's confirmation arrives after the newer plan
    /// was composed, and writing it would tell the next assembly the model saw text it never saw.
    #[test]
    fn a_stale_confirmation_never_rewrites_a_newer_plan() {
        let memory = DeliveredRules::new();
        let first = effective(&[(RULE_ID, RULE_TEXT)]);
        memory.plan(SESSION, &first, 1);
        let stale = memory.latest_ticket(SESSION).expect("the first plan");

        let second = effective(&[(RULE_ID, RULE_TEXT), ("rule-b", "keep the diff small")]);
        memory.plan(SESSION, &second, 2);
        let current = memory.latest_ticket(SESSION).expect("the second plan");

        assert!(
            !memory.note_sent(stale),
            "a superseded plan may not be confirmed"
        );
        assert!(memory.note_sent(current));
    }

    /// Blocks a confirmation arriving after the context it was planned for was compacted away.
    #[test]
    fn a_confirmation_after_a_compaction_is_dropped() {
        let memory = DeliveredRules::new();
        let rules = effective(&[(RULE_ID, RULE_TEXT)]);
        memory.plan(SESSION, &rules, 1);
        let ticket = memory.latest_ticket(SESSION).expect("the assembly plans");
        memory.note_compaction(SESSION);

        assert!(
            !memory.note_sent(ticket),
            "a compaction discarded the context this plan was read for"
        );
        let rebuilt = memory.plan(SESSION, &rules, 1);
        assert_eq!(
            rebuilt.appended.as_deref(),
            Some("## Workspace rules\n\n- keep the focused test green\n"),
            "the next assembly still rebuilds at the front"
        );
    }

    /// Blocks an assembly that injected nothing leaving an earlier plan confirmable.
    #[test]
    fn an_assembly_that_injects_nothing_supersedes_the_earlier_plan() {
        let memory = DeliveredRules::new();
        let rules = effective(&[(RULE_ID, RULE_TEXT)]);
        memory.plan(SESSION, &rules, 1);
        let ticket = memory.latest_ticket(SESSION).expect("the assembly plans");
        memory.plan_nothing(SESSION);

        assert!(
            !memory.note_sent(ticket),
            "a prompt that carries no tail confirms nothing"
        );
    }

    /// Blocks a shared snapshot being reused across any dimension that bounds it.
    ///
    /// The key is the whole admission: the path owner, the owner-and-workspace scope, the control
    /// generation and the digest of the effective set. Moving any one of them builds a new snapshot;
    /// nothing else may decide that a projection is still the one in force.
    #[test]
    fn a_snapshot_key_isolates_owner_scope_generation_and_digest() {
        use super::{RulesSnapshot, SharedSnapshots, SnapshotKey};

        let rules = effective(&[(RULE_ID, RULE_TEXT)]);
        let snapshots = SharedSnapshots::new();
        let key = |owner: &str, scope: &str, generation: u64, digest: &str| SnapshotKey {
            owner: owner.to_owned(),
            scope: scope.to_owned(),
            generation,
            digest: digest.to_owned(),
        };
        let build = || RulesSnapshot::build(&rules, 1);

        let first = snapshots.shared(key("/owner-a", "scope-a", 7, "digest-1"), build);
        let again = snapshots.shared(key("/owner-a", "scope-a", 7, "digest-1"), build);
        assert_eq!(snapshots.stats(), (1, 1), "one key builds once and reuses");
        assert!(std::sync::Arc::ptr_eq(&first, &again));

        // Every dimension of the key is a boundary: none of them may be crossed by a reuse.
        snapshots.shared(key("/owner-b", "scope-a", 7, "digest-1"), build);
        snapshots.shared(key("/owner-a", "scope-b", 7, "digest-1"), build);
        snapshots.shared(key("/owner-a", "scope-a", 8, "digest-1"), build);
        snapshots.shared(key("/owner-a", "scope-a", 7, "digest-2"), build);
        assert_eq!(
            snapshots.stats(),
            (5, 1),
            "an owner, a scope, a control generation and a digest each build their own snapshot"
        );
        assert!(snapshots.tracked() <= super::MAX_SHARED_SNAPSHOTS);
    }
}
