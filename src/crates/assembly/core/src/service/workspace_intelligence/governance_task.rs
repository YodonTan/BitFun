//! Pure governance task identity, state and event contract for the long
//! governance activations (design plan 1.2.3, slice 53A).
//!
//! # What this slice answers
//!
//! A governance activation (scan, rescan, merge, and whatever else the host later
//! runs) is no longer bound to the lifetime of the front-end request that started
//! it. This module is the typed contract that decoupling needs, and nothing else:
//!
//! - a submit answers a **stable [`TaskId`]** together with the **workspace scope
//!   and activation identity** the task belongs to, so a caller holds an identity
//!   instead of an open request;
//! - the same scope and activation submitted again is **idempotent**: it answers
//!   the existing record, never forks a second task and never starts a second run;
//! - two workspaces run the same activation **in parallel** and never share a
//!   record, an event or a committed fact;
//! - a **cancel is an explicit command**: the request is visible while the task is
//!   still live, and only an explicit settlement turns it into a terminal state;
//! - a terminal state is **single assignment**, so a completion and a cancel that
//!   race never overwrite what was already recorded;
//! - a waiter that **disconnects or times out** is recorded as an observation and
//!   cancels nothing;
//! - a task can be **queried as a snapshot** and its events **replayed from a
//!   bounded monotonic cursor**, and a cursor that fell out of the retained window
//!   answers an explicit gap instead of a short stream;
//! - a host restart **never replays a side effect**: a new registry knows nothing,
//!   and an interrupted record exists only when the host imports what it durably
//!   knows.
//!
//! # What this slice deliberately does not deliver
//!
//! - no IO, filesystem, network, storage handle, clock, timer, async, thread or
//!   lock: every method is a pure function of the registry's own state. This
//!   module has no clock on purpose, so it cannot turn elapsed time into a cancel;
//! - no persistence and no fake persistence: nothing here survives a new
//!   [`TaskRegistry`]. A registry that is dropped loses every record, and a new one
//!   answers a foreign [`TaskId`] as [`TaskMiss::ForeignEpoch`] instead of
//!   guessing;
//! - no executor, no scheduler, no daemon and no second exclusive-pass registry:
//!   the host keeps its own scope exclusivity (`scope_busy` / `stopping`) and maps
//!   its existing pass onto these records. This module records identity, state and
//!   events; it starts nothing and runs nothing;
//! - no side effect and no replay of one: a committed fact is a marker the host
//!   already committed. This module stores it verbatim, never re-emits it and
//!   never asks for it twice;
//! - no authorization: a scope key selects records, it does not grant access. The
//!   host decides who may submit, query, replay or cancel;
//! - no wire DTO, no protocol version, no capability, no command, no registry row,
//!   no UI and no CLI dependency: `pub(crate)` only, feature-free, no caller in
//!   this tree;
//! - no result schema: a completed task carries the host's own opaque result
//!   reference, and this module never interprets it.
//!
//! # Identity
//!
//! The idempotency key is the pair of the canonical workspace scope encoding
//! ([`WorkspaceControlScope::as_str`], the one encoding this tree already has) and
//! an opaque [`ActivationId`] the host supplies. There is deliberately no second
//! scope encoding here and no path-to-scope helper. A [`TaskId`] is minted from
//! the registry's own epoch and a sequence that only grows, so an id is never
//! reused inside one epoch and an id from another epoch can never collide with a
//! minted one.
//!
//! # State, cancel and terminal facts
//!
//! A task is [`TaskPhase::Accepted`], [`TaskPhase::Running`] or
//! [`TaskPhase::Terminal`]. A cancel request is recorded beside the phase, so a
//! pending request is observable without being a terminal state. Settling a cancel
//! requires an explicit request first, and every terminal write is single
//! assignment: a second terminal answers [`TerminalAck::TooLate`] and changes
//! nothing. A late cancel is recorded as an observation event only, so what the
//! task already committed stays exactly as recorded.
//!
//! # Events, cursor and gaps
//!
//! Each task owns an append-only log inside a retained window
//! ([`MAX_TASK_EVENTS`]). A [`TaskCursor`] is that task's monotonic event
//! position: it only grows, it is never reissued for another event, and a client
//! that presents one this registry never issued is refused
//! ([`ReplayOutcome::CursorAhead`]) instead of being answered with an empty
//! stream. A cursor below the retained window answers [`ReplayOutcome::Gap`] with
//! the current snapshot, so a client resyncs loudly instead of believing a partial
//! history, and a served replay says whether older history was truncated.
//!
//! # Caller obligations
//!
//! The host owns durability, epoch assignment, authorization and the exclusive
//! pass. A caller must present the canonical scope of the workspace it means, must
//! treat [`SubmitOutcome::Existing`] as the answer to a duplicate or retried
//! request rather than as a new run, must import an interrupted record
//! ([`TaskRegistry::import_interrupted`]) before it accepts new work for a key it
//! knows was interrupted, and must retire a settled record explicitly
//! ([`TaskRegistry::retire`]) when it wants the key to run again. Nothing here
//! removes a record on its own.
//!
//! # Contract status
//!
//! This is a provisional internal contract with no production caller: the real
//! activation wiring belongs to the later host and desktop slices. The shapes may
//! widen once a real host names its activations; nothing here is a published API.

use std::collections::{HashMap, VecDeque};

use super::scope::WorkspaceControlScope;

/// Longest accepted opaque token, in characters.
///
/// Every token below is an identity or a diagnostic field, never a payload, so one
/// bound keeps each of them usable as a single field in a status projection.
const MAX_TOKEN_CHARS: usize = 128;

/// Events one task keeps inside its retained window.
///
/// The window is per task, so one chatty task can never evict another task's or
/// another workspace's events. A cursor below the window answers an explicit gap.
const MAX_TASK_EVENTS: usize = 32;

/// Committed facts one task keeps.
///
/// A host that needs more than this per task needs a wider contract, not a
/// silently truncated record, so a further marker is refused.
const MAX_COMMITTED_MARKERS: usize = 16;

macro_rules! bounded_token {
    ($(#[$meta:meta])* $name:ident) => {
        $(#[$meta])*
        #[derive(Debug, Clone, PartialEq, Eq, Hash)]
        pub(crate) struct $name(String);

        impl $name {
            /// Builds the token, refusing a blank value or one longer than
            /// [`MAX_TOKEN_CHARS`]. The value is kept verbatim.
            pub(crate) fn new(value: &str) -> Option<Self> {
                if value.trim().is_empty() || value.chars().count() > MAX_TOKEN_CHARS {
                    return None;
                }
                Some(Self(value.to_owned()))
            }

            /// The value exactly as the caller supplied it.
            pub(crate) fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl std::fmt::Display for $name {
            fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str(&self.0)
            }
        }
    };
}

bounded_token!(
    /// Opaque identity of the activation a task runs.
    ///
    /// The host supplies it; this module never interprets it and never derives one
    /// from a command name, a path or a model. Two submits of one scope and one
    /// activation identity are the same request, whatever the transport did with
    /// the first answer.
    ActivationId
);

bounded_token!(
    /// Opaque reason of an explicit cancel request.
    CancelReason
);

bounded_token!(
    /// Opaque reason a task failed.
    FailureReason
);

bounded_token!(
    /// Opaque reason a task was interrupted by its host.
    InterruptionReason
);

bounded_token!(
    /// Opaque reference to the result a completed task recorded.
    ///
    /// Result recovery reads this reference and the host's own record; this module
    /// defines no result schema and never interprets the value.
    ResultRef
);

bounded_token!(
    /// Opaque marker of a fact the host already committed for a task.
    ///
    /// Recording a marker is a statement the host makes about work it has already
    /// done. This module stores it, never repeats it and never asks for it again.
    CommitMarker
);

bounded_token!(
    /// Opaque identity of one waiter that stopped waiting.
    WaiterId
);

/// Stable identity of one governance task.
///
/// The id is minted from the registry's own epoch and a sequence that only grows,
/// so it is never reused inside one epoch, and an id from another epoch can never
/// collide with a minted one. A caller holds this instead of an open request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct TaskId {
    epoch: u64,
    sequence: u64,
}

impl TaskId {
    /// Rebuilds an id a host durably recorded.
    ///
    /// Only [`TaskRegistry::import_interrupted`] accepts a caller-built id, and
    /// only for an older epoch: a live task's id is always minted here.
    pub(crate) fn new(epoch: u64, sequence: u64) -> Self {
        Self { epoch, sequence }
    }

    /// Epoch of the registry that minted or imported this id.
    pub(crate) fn epoch(&self) -> u64 {
        self.epoch
    }

    /// Position inside that epoch.
    pub(crate) fn sequence(&self) -> u64 {
        self.sequence
    }
}

impl std::fmt::Display for TaskId {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "wi-task-{}-{}", self.epoch, self.sequence)
    }
}

/// One task's monotonic event position.
///
/// A cursor only grows, is never reissued for another event and belongs to exactly
/// one task, so a client can resume from it and a replay can be checked.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct TaskCursor(u64);

impl TaskCursor {
    /// Builds a cursor for a position a client holds.
    pub(crate) fn new(sequence: u64) -> Self {
        Self(sequence)
    }

    /// The position before a task's first event.
    pub(crate) fn before_first() -> Self {
        Self(0)
    }

    /// The position this cursor names.
    pub(crate) fn sequence(&self) -> u64 {
        self.0
    }
}

/// Terminal state of a task. It is written once and never replaced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Terminal {
    /// The activation finished and recorded a result reference.
    Completed(ResultRef),
    /// An explicit cancel request was settled.
    Cancelled(CancelReason),
    /// The activation failed on its own.
    Failed(FailureReason),
    /// The host interrupted the activation; nothing is replayed.
    Interrupted(InterruptionReason),
}

impl Terminal {
    /// Which terminal state this is, without its payload.
    pub(crate) fn kind(&self) -> TerminalKind {
        match self {
            Self::Completed(_) => TerminalKind::Completed,
            Self::Cancelled(_) => TerminalKind::Cancelled,
            Self::Failed(_) => TerminalKind::Failed,
            Self::Interrupted(_) => TerminalKind::Interrupted,
        }
    }
}

/// Which terminal state a record holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TerminalKind {
    /// The activation completed.
    Completed,
    /// An explicit cancel was settled.
    Cancelled,
    /// The activation failed.
    Failed,
    /// The host interrupted the activation.
    Interrupted,
}

/// Where a task stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TaskPhase {
    /// Submitted, not started yet.
    Accepted,
    /// Running.
    Running,
    /// Settled; the terminal state is final.
    Terminal(Terminal),
}

impl TaskPhase {
    /// True once a terminal state was recorded.
    pub(crate) fn is_terminal(&self) -> bool {
        matches!(self, Self::Terminal(_))
    }

    /// The recorded terminal state, when there is one.
    pub(crate) fn terminal(&self) -> Option<&Terminal> {
        match self {
            Self::Terminal(terminal) => Some(terminal),
            _ => None,
        }
    }
}

/// Why a waiter stopped waiting. Neither reason is a cancel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WaiterGone {
    /// The waiting client disconnected.
    Disconnected,
    /// The waiting client stopped waiting after its own timeout.
    TimedOut,
}

/// One entry of a task's append-only event log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TaskEvent {
    cursor: TaskCursor,
    kind: TaskEventKind,
}

impl TaskEvent {
    /// Position of this event.
    pub(crate) fn cursor(&self) -> TaskCursor {
        self.cursor
    }

    /// What this event records.
    pub(crate) fn kind(&self) -> &TaskEventKind {
        &self.kind
    }
}

/// What one event records.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TaskEventKind {
    /// The task was created by a submit.
    Submitted,
    /// The activation started.
    Started,
    /// The host recorded a fact it already committed.
    Committed(CommitMarker),
    /// An explicit cancel was requested while the task was live.
    CancelRequested(CancelReason),
    /// A cancel arrived after a terminal state and changed nothing.
    CancelRequestRefused {
        /// The reason the late request carried.
        reason: CancelReason,
        /// The terminal state that was already recorded.
        terminal: TerminalKind,
    },
    /// A waiter stopped waiting. This cancels nothing.
    WaiterGone {
        /// Which waiter stopped waiting.
        waiter: WaiterId,
        /// Why it stopped waiting.
        why: WaiterGone,
    },
    /// The task reached its terminal state.
    Terminal(Terminal),
}

/// Why an id did not resolve.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TaskMiss {
    /// This registry never issued that id.
    Unknown,
    /// The id belongs to another epoch, so this registry cannot know it.
    ForeignEpoch,
}

/// Answer to a submit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SubmitOutcome {
    /// A new task was created for this scope and activation.
    Created(TaskId),
    /// The key already had a task; nothing was forked and nothing ran again.
    Existing(TaskSnapshot),
}

/// Answer to a status query.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TaskLookup {
    /// The task's current snapshot.
    Found(TaskSnapshot),
    /// The id did not resolve.
    Miss(TaskMiss),
}

/// Answer to a cursor replay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ReplayOutcome {
    /// Every retained event after the requested cursor, in order.
    Events {
        /// The replayed events.
        events: Vec<TaskEvent>,
        /// The position a client continues from.
        next_cursor: TaskCursor,
        /// True when older history was dropped from the retained window.
        older_history_truncated: bool,
    },
    /// The requested cursor fell out of the retained window; resync from the snapshot.
    Gap {
        /// The cursor the client presented.
        requested: TaskCursor,
        /// The oldest position still retained.
        oldest_retained: TaskCursor,
        /// The newest position.
        latest: TaskCursor,
        /// The current snapshot a client resyncs from.
        snapshot: TaskSnapshot,
    },
    /// The client presented a position this task never issued.
    CursorAhead {
        /// The cursor the client presented.
        requested: TaskCursor,
        /// The newest position.
        latest: TaskCursor,
    },
    /// The id did not resolve.
    Miss(TaskMiss),
}

/// Answer to a progress record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ProgressAck {
    /// The record was appended.
    Recorded,
    /// The record was already there; nothing was duplicated.
    Unchanged,
    /// The task already holds [`MAX_COMMITTED_MARKERS`] facts.
    CapacityRefused,
    /// The task was already settled; nothing changed.
    TooLate(Terminal),
    /// The id did not resolve.
    Miss(TaskMiss),
}

/// Answer to a terminal write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TerminalAck {
    /// The terminal state was recorded.
    Recorded,
    /// A terminal state was already recorded; it stays exactly as it was.
    TooLate(Terminal),
    /// The id did not resolve.
    Miss(TaskMiss),
}

/// Answer to an explicit cancel request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CancelAck {
    /// The request is recorded and visible; the task is still live.
    Requested,
    /// A request was already pending; the first reason stays.
    AlreadyRequested,
    /// The task was already settled; the request changed nothing.
    TooLate(Terminal),
    /// The id did not resolve.
    Miss(TaskMiss),
}

/// Answer to settling a cancel request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CancelSettlement {
    /// The request became the terminal state.
    Settled,
    /// No explicit request exists, so nothing was cancelled.
    NoRequest,
    /// The task was already settled; it stays exactly as it was.
    TooLate(Terminal),
    /// The id did not resolve.
    Miss(TaskMiss),
}

/// Answer to recording that a waiter stopped waiting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ObservationAck {
    /// The observation was appended; no state changed.
    Recorded,
    /// The id did not resolve.
    Miss(TaskMiss),
}

/// Answer to an explicit retire.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RetireOutcome {
    /// The settled record was dropped and its key released.
    Retired,
    /// A live task is never dropped.
    StillLive,
    /// The id did not resolve.
    Miss(TaskMiss),
}

/// Answer to importing an interrupted record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ImportOutcome {
    /// The interrupted record is now queryable under its original id.
    Imported,
    /// That id is already known here.
    AlreadyImported(TaskId),
    /// This scope and activation already has a task in this registry.
    KeyHeld(TaskId),
    /// The id is not from an older epoch, so it cannot be an interrupted record.
    NotFromAnOlderEpoch,
    /// The host named more committed facts than one task keeps.
    TooManyCommits,
}

/// Everything a status query answers about one task.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TaskSnapshot {
    id: TaskId,
    scope: String,
    activation: ActivationId,
    phase: TaskPhase,
    cancel_request: Option<CancelReason>,
    committed: Vec<CommitMarker>,
    cursor: TaskCursor,
    duplicate_submits: u64,
}

impl TaskSnapshot {
    /// The task's stable identity.
    pub(crate) fn id(&self) -> TaskId {
        self.id
    }

    /// The canonical workspace scope encoding this task belongs to.
    pub(crate) fn scope(&self) -> &str {
        &self.scope
    }

    /// The activation identity this task runs.
    pub(crate) fn activation(&self) -> &ActivationId {
        &self.activation
    }

    /// Where the task stands.
    pub(crate) fn phase(&self) -> &TaskPhase {
        &self.phase
    }

    /// The recorded cancel request, when one exists.
    ///
    /// The record is kept after the request is settled, so a set request is not by
    /// itself a sign that it was refused: a request is fulfilled exactly when the
    /// terminal state is [`Terminal::Cancelled`], and a request that is still set
    /// beside any other terminal state was never fulfilled - the task settled first
    /// and the request changed nothing.
    pub(crate) fn cancel_request(&self) -> Option<&CancelReason> {
        self.cancel_request.as_ref()
    }

    /// The facts the host already committed for this task.
    pub(crate) fn committed(&self) -> &[CommitMarker] {
        &self.committed
    }

    /// The newest event position at the time of this snapshot.
    pub(crate) fn cursor(&self) -> TaskCursor {
        self.cursor
    }

    /// How many repeat submits this key answered with this record.
    pub(crate) fn duplicate_submits(&self) -> u64 {
        self.duplicate_submits
    }
}

struct TaskRecord {
    id: TaskId,
    scope: String,
    activation: ActivationId,
    phase: TaskPhase,
    cancel_request: Option<CancelReason>,
    committed: Vec<CommitMarker>,
    events: VecDeque<TaskEvent>,
    next_cursor: u64,
    dropped_events: u64,
    duplicate_submits: u64,
}

impl TaskRecord {
    fn new(id: TaskId, scope: String, activation: ActivationId) -> Self {
        Self {
            id,
            scope,
            activation,
            phase: TaskPhase::Accepted,
            cancel_request: None,
            committed: Vec::new(),
            events: VecDeque::new(),
            next_cursor: 1,
            dropped_events: 0,
            duplicate_submits: 0,
        }
    }

    fn snapshot(&self) -> TaskSnapshot {
        TaskSnapshot {
            id: self.id,
            scope: self.scope.clone(),
            activation: self.activation.clone(),
            phase: self.phase.clone(),
            cancel_request: self.cancel_request.clone(),
            committed: self.committed.clone(),
            cursor: self.latest_cursor(),
            duplicate_submits: self.duplicate_submits,
        }
    }

    fn terminal_clone(&self) -> Option<Terminal> {
        self.phase.terminal().cloned()
    }

    fn latest_cursor(&self) -> TaskCursor {
        TaskCursor::new(self.next_cursor.saturating_sub(1))
    }

    fn oldest_retained_cursor(&self) -> TaskCursor {
        match self.events.front() {
            Some(event) => event.cursor(),
            None => self.latest_cursor(),
        }
    }

    fn push_event(&mut self, kind: TaskEventKind) {
        let cursor = TaskCursor::new(self.next_cursor);
        self.next_cursor = self.next_cursor.saturating_add(1);
        self.events.push_back(TaskEvent { cursor, kind });
        while self.events.len() > MAX_TASK_EVENTS {
            self.events.pop_front();
            self.dropped_events = self.dropped_events.saturating_add(1);
        }
    }
}

/// In-memory contract of the governance tasks one host runs.
///
/// The registry owns identity, state and events only. It performs no IO, holds no
/// lock, reads no clock, starts nothing and persists nothing; the host owns
/// durability, epoch assignment, authorization and its own exclusive pass.
pub(crate) struct TaskRegistry {
    epoch: u64,
    next_sequence: u64,
    tasks: HashMap<TaskId, TaskRecord>,
    by_key: HashMap<(String, ActivationId), TaskId>,
}

impl TaskRegistry {
    /// Builds an empty registry for one host epoch.
    ///
    /// The epoch is the host's own statement about which incarnation this is; this
    /// module neither stores nor invents one.
    pub(crate) fn new(epoch: u64) -> Self {
        Self {
            epoch,
            next_sequence: 1,
            tasks: HashMap::new(),
            by_key: HashMap::new(),
        }
    }

    /// The epoch this registry mints ids in.
    pub(crate) fn epoch(&self) -> u64 {
        self.epoch
    }

    /// Submits one scope and activation, or answers the task that already holds it.
    ///
    /// A repeat submit never forks a second task and never starts a second run: it
    /// answers the existing record, whatever phase that record is in. Two scopes
    /// never share a key, so the same activation in two workspaces runs in
    /// parallel.
    pub(crate) fn submit(
        &mut self,
        scope: &WorkspaceControlScope,
        activation: &ActivationId,
    ) -> SubmitOutcome {
        let scope_key = scope.as_str();
        let key = (scope_key.clone(), activation.clone());
        if let Some(id) = self.by_key.get(&key).copied() {
            let record = self
                .tasks
                .get_mut(&id)
                .expect("the key index and the task record stay in step");
            record.duplicate_submits = record.duplicate_submits.saturating_add(1);
            return SubmitOutcome::Existing(record.snapshot());
        }

        let id = TaskId {
            epoch: self.epoch,
            sequence: self.next_sequence,
        };
        self.next_sequence = self.next_sequence.saturating_add(1);
        let mut record = TaskRecord::new(id, scope_key, activation.clone());
        record.push_event(TaskEventKind::Submitted);
        self.by_key.insert(key, id);
        self.tasks.insert(id, record);
        SubmitOutcome::Created(id)
    }

    /// Records that the activation started.
    pub(crate) fn mark_started(&mut self, id: TaskId) -> ProgressAck {
        let record = match self.record_mut(id) {
            Ok(record) => record,
            Err(miss) => return ProgressAck::Miss(miss),
        };
        if let Some(terminal) = record.terminal_clone() {
            return ProgressAck::TooLate(terminal);
        }
        if record.phase == TaskPhase::Running {
            return ProgressAck::Unchanged;
        }
        record.phase = TaskPhase::Running;
        record.push_event(TaskEventKind::Started);
        ProgressAck::Recorded
    }

    /// Records a fact the host already committed.
    ///
    /// The same marker twice is one fact, not two, and nothing is recorded after a
    /// terminal state.
    pub(crate) fn record_commit(&mut self, id: TaskId, marker: CommitMarker) -> ProgressAck {
        let record = match self.record_mut(id) {
            Ok(record) => record,
            Err(miss) => return ProgressAck::Miss(miss),
        };
        if let Some(terminal) = record.terminal_clone() {
            return ProgressAck::TooLate(terminal);
        }
        if record.committed.contains(&marker) {
            return ProgressAck::Unchanged;
        }
        if record.committed.len() >= MAX_COMMITTED_MARKERS {
            return ProgressAck::CapacityRefused;
        }
        record.committed.push(marker.clone());
        record.push_event(TaskEventKind::Committed(marker));
        ProgressAck::Recorded
    }

    /// Records an explicit cancel request.
    ///
    /// A request is not a terminal state: it becomes visible while the task keeps
    /// running. A request that arrives after a terminal state changes nothing and
    /// is recorded as an observation, so what was already recorded stays exactly
    /// as it was.
    pub(crate) fn request_cancel(&mut self, id: TaskId, reason: CancelReason) -> CancelAck {
        let record = match self.record_mut(id) {
            Ok(record) => record,
            Err(miss) => return CancelAck::Miss(miss),
        };
        if let Some(terminal) = record.terminal_clone() {
            let kind = terminal.kind();
            record.push_event(TaskEventKind::CancelRequestRefused {
                reason,
                terminal: kind,
            });
            return CancelAck::TooLate(terminal);
        }
        if record.cancel_request.is_some() {
            return CancelAck::AlreadyRequested;
        }
        record.cancel_request = Some(reason.clone());
        record.push_event(TaskEventKind::CancelRequested(reason));
        CancelAck::Requested
    }

    /// Settles the pending cancel request as the task's terminal state.
    ///
    /// A task is never cancelled without an explicit request, and settling one keeps
    /// the request recorded beside the terminal state instead of clearing it.
    pub(crate) fn acknowledge_cancel(&mut self, id: TaskId) -> CancelSettlement {
        let record = match self.record_mut(id) {
            Ok(record) => record,
            Err(miss) => return CancelSettlement::Miss(miss),
        };
        if let Some(terminal) = record.terminal_clone() {
            return CancelSettlement::TooLate(terminal);
        }
        let Some(reason) = record.cancel_request.clone() else {
            return CancelSettlement::NoRequest;
        };
        let terminal = Terminal::Cancelled(reason);
        record.phase = TaskPhase::Terminal(terminal.clone());
        record.push_event(TaskEventKind::Terminal(terminal));
        CancelSettlement::Settled
    }

    /// Records the completed result reference.
    pub(crate) fn complete(&mut self, id: TaskId, result: ResultRef) -> TerminalAck {
        self.settle(id, Terminal::Completed(result))
    }

    /// Records that the activation failed on its own.
    pub(crate) fn fail(&mut self, id: TaskId, reason: FailureReason) -> TerminalAck {
        self.settle(id, Terminal::Failed(reason))
    }

    /// Records that the host interrupted the activation.
    ///
    /// An interruption is not a cancel and not a completion: it settles the record
    /// and replays nothing.
    pub(crate) fn mark_interrupted(
        &mut self,
        id: TaskId,
        reason: InterruptionReason,
    ) -> TerminalAck {
        self.settle(id, Terminal::Interrupted(reason))
    }

    /// Records that a waiter stopped waiting.
    ///
    /// A disconnect or a client timeout is an observation: it never requests a
    /// cancel, never settles a task and never removes a record.
    pub(crate) fn note_waiter_gone(
        &mut self,
        id: TaskId,
        waiter: WaiterId,
        why: WaiterGone,
    ) -> ObservationAck {
        let record = match self.record_mut(id) {
            Ok(record) => record,
            Err(miss) => return ObservationAck::Miss(miss),
        };
        record.push_event(TaskEventKind::WaiterGone { waiter, why });
        ObservationAck::Recorded
    }

    /// Answers the task's current snapshot.
    pub(crate) fn snapshot(&self, id: TaskId) -> TaskLookup {
        match self.record(id) {
            Ok(record) => TaskLookup::Found(record.snapshot()),
            Err(miss) => TaskLookup::Miss(miss),
        }
    }

    /// Replays every retained event after `after`.
    ///
    /// A cursor below the retained window answers an explicit gap with the current
    /// snapshot, and a cursor this task never issued is refused, so a client never
    /// mistakes a partial history for a complete one.
    pub(crate) fn replay(&self, id: TaskId, after: TaskCursor) -> ReplayOutcome {
        let record = match self.record(id) {
            Ok(record) => record,
            Err(miss) => return ReplayOutcome::Miss(miss),
        };
        let latest = record.latest_cursor();
        let oldest_retained = record.oldest_retained_cursor();
        if after.sequence() > latest.sequence() {
            return ReplayOutcome::CursorAhead {
                requested: after,
                latest,
            };
        }
        if after.sequence().saturating_add(1) < oldest_retained.sequence() {
            return ReplayOutcome::Gap {
                requested: after,
                oldest_retained,
                latest,
                snapshot: record.snapshot(),
            };
        }
        let events = record
            .events
            .iter()
            .filter(|event| event.cursor().sequence() > after.sequence())
            .cloned()
            .collect();
        ReplayOutcome::Events {
            events,
            next_cursor: latest,
            older_history_truncated: record.dropped_events > 0,
        }
    }

    /// Answers every task of one scope, ordered by identity.
    ///
    /// A scope key selects records; it does not authorize a caller.
    pub(crate) fn tasks_in_scope(&self, scope: &WorkspaceControlScope) -> Vec<TaskSnapshot> {
        let scope_key = scope.as_str();
        let mut snapshots: Vec<TaskSnapshot> = self
            .tasks
            .values()
            .filter(|record| record.scope == scope_key)
            .map(|record| record.snapshot())
            .collect();
        snapshots.sort_by_key(|snapshot| snapshot.id());
        snapshots
    }

    /// Drops one settled record and releases its key.
    ///
    /// This is the only way a key runs again, and it never drops a live task.
    pub(crate) fn retire(&mut self, id: TaskId) -> RetireOutcome {
        let (is_terminal, key) = match self.record(id) {
            Ok(record) => (
                record.phase.is_terminal(),
                (record.scope.clone(), record.activation.clone()),
            ),
            Err(miss) => return RetireOutcome::Miss(miss),
        };
        if !is_terminal {
            return RetireOutcome::StillLive;
        }
        self.tasks.remove(&id);
        if self.by_key.get(&key) == Some(&id) {
            self.by_key.remove(&key);
        }
        RetireOutcome::Retired
    }

    /// Imports an interrupted record the host durably knows about.
    ///
    /// The original id stays queryable, the committed facts the host names are kept
    /// verbatim, and nothing is replayed: the record is settled as interrupted and
    /// a retried submit reconciles to it instead of running the activation again.
    /// Only an id from an older epoch can be imported.
    pub(crate) fn import_interrupted(
        &mut self,
        id: TaskId,
        scope: &WorkspaceControlScope,
        activation: &ActivationId,
        reason: InterruptionReason,
        committed: Vec<CommitMarker>,
    ) -> ImportOutcome {
        if id.epoch() >= self.epoch {
            return ImportOutcome::NotFromAnOlderEpoch;
        }
        if committed.len() > MAX_COMMITTED_MARKERS {
            return ImportOutcome::TooManyCommits;
        }
        if self.tasks.contains_key(&id) {
            return ImportOutcome::AlreadyImported(id);
        }
        let scope_key = scope.as_str();
        let key = (scope_key.clone(), activation.clone());
        if let Some(held) = self.by_key.get(&key).copied() {
            return ImportOutcome::KeyHeld(held);
        }

        let terminal = Terminal::Interrupted(reason);
        let mut record = TaskRecord::new(id, scope_key, activation.clone());
        record.committed = committed;
        record.phase = TaskPhase::Terminal(terminal.clone());
        record.push_event(TaskEventKind::Terminal(terminal));
        self.by_key.insert(key, id);
        self.tasks.insert(id, record);
        ImportOutcome::Imported
    }

    fn settle(&mut self, id: TaskId, terminal: Terminal) -> TerminalAck {
        let record = match self.record_mut(id) {
            Ok(record) => record,
            Err(miss) => return TerminalAck::Miss(miss),
        };
        if let Some(existing) = record.terminal_clone() {
            return TerminalAck::TooLate(existing);
        }
        record.phase = TaskPhase::Terminal(terminal.clone());
        record.push_event(TaskEventKind::Terminal(terminal));
        TerminalAck::Recorded
    }

    fn miss(&self, id: TaskId) -> TaskMiss {
        if id.epoch() == self.epoch {
            TaskMiss::Unknown
        } else {
            TaskMiss::ForeignEpoch
        }
    }

    fn record(&self, id: TaskId) -> Result<&TaskRecord, TaskMiss> {
        if self.tasks.contains_key(&id) {
            return Ok(self
                .tasks
                .get(&id)
                .expect("the record was just found by key"));
        }
        Err(self.miss(id))
    }

    fn record_mut(&mut self, id: TaskId) -> Result<&mut TaskRecord, TaskMiss> {
        if self.tasks.contains_key(&id) {
            return Ok(self
                .tasks
                .get_mut(&id)
                .expect("the record was just found by key"));
        }
        Err(self.miss(id))
    }
}

#[cfg(test)]
mod tests {
    use super::super::scope::HostExecutionDomainKey;
    use super::*;

    fn host() -> HostExecutionDomainKey {
        HostExecutionDomainKey::new("host-1", "local").expect("the host key is not blank")
    }

    fn workspace(name: &str) -> WorkspaceControlScope {
        WorkspaceControlScope::new(&host(), name).expect("the workspace id is not blank")
    }

    fn activation(name: &str) -> ActivationId {
        ActivationId::new(name).expect("the activation id is not blank")
    }

    fn cancel(reason: &str) -> CancelReason {
        CancelReason::new(reason).expect("the cancel reason is not blank")
    }

    fn commit(marker: &str) -> CommitMarker {
        CommitMarker::new(marker).expect("the commit marker is not blank")
    }

    fn result(reference: &str) -> ResultRef {
        ResultRef::new(reference).expect("the result reference is not blank")
    }

    fn waiter(name: &str) -> WaiterId {
        WaiterId::new(name).expect("the waiter id is not blank")
    }

    fn created(outcome: SubmitOutcome) -> TaskId {
        match outcome {
            SubmitOutcome::Created(id) => id,
            other => panic!("the first submit of a key must create a task, got {other:?}"),
        }
    }

    fn snapshot_of(registry: &TaskRegistry, id: TaskId) -> TaskSnapshot {
        match registry.snapshot(id) {
            TaskLookup::Found(snapshot) => snapshot,
            other => panic!("the task must stay queryable, got {other:?}"),
        }
    }

    fn replay_from_start(registry: &TaskRegistry, id: TaskId) -> Vec<TaskEvent> {
        match registry.replay(id, TaskCursor::before_first()) {
            ReplayOutcome::Events { events, .. } => events,
            other => panic!("the retained window must serve a replay from the start, got {other:?}"),
        }
    }

    fn event_kinds(registry: &TaskRegistry, id: TaskId) -> Vec<TaskEventKind> {
        replay_from_start(registry, id)
            .into_iter()
            .map(|event| event.kind().clone())
            .collect()
    }

    #[test]
    fn a_submit_answers_a_stable_identity_for_its_scope_and_activation() {
        let mut registry = TaskRegistry::new(7);
        let scope = workspace("workspace-a");
        let activation = activation("scan");

        let id = created(registry.submit(&scope, &activation));
        assert_eq!(id.epoch(), 7);
        assert_eq!(id.sequence(), 1);
        assert_eq!(id.to_string(), "wi-task-7-1");

        let snapshot = snapshot_of(&registry, id);
        assert_eq!(snapshot.id(), id);
        assert_eq!(snapshot.scope(), scope.as_str());
        assert_eq!(snapshot.activation(), &activation);
        assert_eq!(snapshot.phase(), &TaskPhase::Accepted);
        assert!(!snapshot.phase().is_terminal());
        assert!(snapshot.cancel_request().is_none());
        assert!(snapshot.committed().is_empty());
        assert_eq!(snapshot.cursor(), TaskCursor::new(1));
        assert_eq!(snapshot.duplicate_submits(), 0);

        assert_eq!(registry.tasks_in_scope(&scope).len(), 1);
        assert!(registry.tasks_in_scope(&workspace("workspace-b")).is_empty());
    }

    #[test]
    fn a_repeat_submit_of_one_scope_and_activation_never_forks_a_second_task() {
        let mut registry = TaskRegistry::new(1);
        let scope = workspace("workspace-a");
        let activation = activation("scan");

        let first = created(registry.submit(&scope, &activation));

        match registry.submit(&scope, &activation) {
            SubmitOutcome::Existing(snapshot) => {
                assert_eq!(snapshot.id(), first);
                assert_eq!(snapshot.duplicate_submits(), 1);
            }
            other => panic!("a repeated submit must answer the existing task, got {other:?}"),
        }
        match registry.submit(&scope, &activation) {
            SubmitOutcome::Existing(snapshot) => {
                assert_eq!(snapshot.id(), first);
                assert_eq!(snapshot.duplicate_submits(), 2);
            }
            other => panic!("a repeated submit must answer the existing task, got {other:?}"),
        }

        assert_eq!(registry.mark_started(first), ProgressAck::Recorded);
        match registry.submit(&scope, &activation) {
            SubmitOutcome::Existing(snapshot) => {
                assert_eq!(snapshot.id(), first);
                assert_eq!(snapshot.phase(), &TaskPhase::Running);
                assert_eq!(snapshot.duplicate_submits(), 3);
            }
            other => panic!("a repeated submit must answer the existing task, got {other:?}"),
        }

        // the log holds one submission, never a second one
        let kinds = event_kinds(&registry, first);
        assert_eq!(
            kinds
                .iter()
                .filter(|kind| matches!(kind, TaskEventKind::Submitted))
                .count(),
            1
        );
        assert_eq!(registry.tasks_in_scope(&scope).len(), 1);

        // a retry after the task settled recovers the recorded result instead of running again
        let recorded = result("scan-1");
        assert_eq!(registry.complete(first, recorded.clone()), TerminalAck::Recorded);
        match registry.submit(&scope, &activation) {
            SubmitOutcome::Existing(snapshot) => {
                assert_eq!(snapshot.id(), first);
                assert_eq!(
                    snapshot.phase(),
                    &TaskPhase::Terminal(Terminal::Completed(recorded))
                );
            }
            other => panic!("a retried submit must reconcile to the settled task, got {other:?}"),
        }
        assert_eq!(registry.tasks_in_scope(&scope).len(), 1);

        // the same scope keeps one task per activation identity, not one per scope
        let merge_activation =
            ActivationId::new("merge").expect("the activation id is not blank");
        let merge = created(registry.submit(&scope, &merge_activation));
        assert_ne!(merge, first);
        assert_eq!(registry.tasks_in_scope(&scope).len(), 2);
    }

    #[test]
    fn two_workspaces_run_one_activation_in_parallel_without_sharing_a_record() {
        let mut registry = TaskRegistry::new(3);
        let scope_a = workspace("workspace-a");
        let scope_b = workspace("workspace-b");
        let activation = activation("scan");

        let a = created(registry.submit(&scope_a, &activation));
        let b = created(registry.submit(&scope_b, &activation));
        assert_ne!(a, b);

        // both run at the same time
        assert_eq!(registry.mark_started(a), ProgressAck::Recorded);
        assert_eq!(registry.mark_started(b), ProgressAck::Recorded);
        assert_eq!(registry.record_commit(a, commit("candidate-a")), ProgressAck::Recorded);

        // cancelling one leaves the other running
        let reason = cancel("user_requested");
        assert_eq!(registry.request_cancel(a, reason.clone()), CancelAck::Requested);
        assert_eq!(registry.acknowledge_cancel(a), CancelSettlement::Settled);

        let settled = snapshot_of(&registry, a);
        assert_eq!(
            settled.phase(),
            &TaskPhase::Terminal(Terminal::Cancelled(reason))
        );
        assert_eq!(settled.committed(), [commit("candidate-a")].as_slice());

        let still_running = snapshot_of(&registry, b);
        assert_eq!(still_running.phase(), &TaskPhase::Running);
        assert!(still_running.committed().is_empty());
        assert!(still_running.cancel_request().is_none());

        // enumeration never crosses the scope boundary
        let in_a = registry.tasks_in_scope(&scope_a);
        let in_b = registry.tasks_in_scope(&scope_b);
        assert_eq!(in_a.len(), 1);
        assert_eq!(in_b.len(), 1);
        assert_eq!(in_a[0].id(), a);
        assert_eq!(in_b[0].id(), b);
        assert_eq!(in_a[0].scope(), scope_a.as_str());
        assert_eq!(in_b[0].scope(), scope_b.as_str());

        // one task's events never carry the other workspace's facts
        let kinds_b = event_kinds(&registry, b);
        assert_eq!(
            kinds_b,
            vec![TaskEventKind::Submitted, TaskEventKind::Started]
        );
        let kinds_a = event_kinds(&registry, a);
        assert!(kinds_a.contains(&TaskEventKind::Committed(commit("candidate-a"))));
        assert!(!kinds_b
            .iter()
            .any(|kind| matches!(kind, TaskEventKind::Committed(_))));
    }

    #[test]
    fn an_explicit_cancel_request_is_visible_without_being_a_terminal_state() {
        let mut registry = TaskRegistry::new(1);
        let id = created(registry.submit(&workspace("workspace-a"), &activation("scan")));
        assert_eq!(registry.mark_started(id), ProgressAck::Recorded);

        let reason = cancel("user_requested");
        assert_eq!(registry.request_cancel(id, reason.clone()), CancelAck::Requested);

        let pending = snapshot_of(&registry, id);
        assert_eq!(pending.phase(), &TaskPhase::Running);
        assert!(!pending.phase().is_terminal());
        assert_eq!(pending.cancel_request(), Some(&reason));
        assert!(event_kinds(&registry, id).contains(&TaskEventKind::CancelRequested(reason.clone())));

        // a second request with another reason is idempotent and never overwrites the first
        assert_eq!(
            registry.request_cancel(id, cancel("panel_closed")),
            CancelAck::AlreadyRequested
        );
        assert_eq!(snapshot_of(&registry, id).cancel_request(), Some(&reason));

        // the task keeps working while the request is pending
        assert_eq!(registry.record_commit(id, commit("candidate-1")), ProgressAck::Recorded);
        assert_eq!(snapshot_of(&registry, id).phase(), &TaskPhase::Running);

        // only an explicit settlement turns the request into a terminal state
        assert_eq!(registry.acknowledge_cancel(id), CancelSettlement::Settled);
        let settled = snapshot_of(&registry, id);
        assert_eq!(
            settled.phase(),
            &TaskPhase::Terminal(Terminal::Cancelled(reason.clone()))
        );
        // the settled request stays recorded; fulfilment is read from the terminal state
        assert_eq!(settled.cancel_request(), Some(&reason));
        assert_eq!(settled.committed(), [commit("candidate-1")].as_slice());

        // a cancel can never be settled without an explicit request
        let other = created(registry.submit(&workspace("workspace-b"), &activation("scan")));
        assert_eq!(registry.acknowledge_cancel(other), CancelSettlement::NoRequest);
        assert_eq!(snapshot_of(&registry, other).phase(), &TaskPhase::Accepted);
    }

    #[test]
    fn a_completion_and_a_cancel_race_never_overwrites_a_recorded_terminal() {
        let mut registry = TaskRegistry::new(1);
        let recorded = result("merge-1");

        // completion lands first, the cancel arrives second
        let id = created(registry.submit(&workspace("workspace-a"), &activation("merge")));
        assert_eq!(registry.mark_started(id), ProgressAck::Recorded);
        assert_eq!(registry.record_commit(id, commit("merge-1")), ProgressAck::Recorded);
        assert_eq!(registry.complete(id, recorded.clone()), TerminalAck::Recorded);

        assert_eq!(
            registry.request_cancel(id, cancel("user_requested")),
            CancelAck::TooLate(Terminal::Completed(recorded.clone()))
        );
        assert_eq!(
            registry.acknowledge_cancel(id),
            CancelSettlement::TooLate(Terminal::Completed(recorded.clone()))
        );

        let after = snapshot_of(&registry, id);
        assert_eq!(
            after.phase(),
            &TaskPhase::Terminal(Terminal::Completed(recorded.clone()))
        );
        assert_eq!(after.committed(), [commit("merge-1")].as_slice());
        assert!(after.cancel_request().is_none());
        assert!(event_kinds(&registry, id).contains(&TaskEventKind::CancelRequestRefused {
            reason: cancel("user_requested"),
            terminal: TerminalKind::Completed,
        }));

        // the cancel settles first, the completion arrives second
        let other = created(registry.submit(&workspace("workspace-b"), &activation("merge")));
        assert_eq!(registry.mark_started(other), ProgressAck::Recorded);
        assert_eq!(
            registry.request_cancel(other, cancel("user_requested")),
            CancelAck::Requested
        );
        assert_eq!(registry.acknowledge_cancel(other), CancelSettlement::Settled);
        assert_eq!(
            registry.complete(other, recorded.clone()),
            TerminalAck::TooLate(Terminal::Cancelled(cancel("user_requested")))
        );
        let settled = snapshot_of(&registry, other);
        assert_eq!(
            settled.phase(),
            &TaskPhase::Terminal(Terminal::Cancelled(cancel("user_requested")))
        );
        assert!(settled.committed().is_empty());

        // a pending request never blocks a completion, and stays visible as unfulfilled
        let third = created(registry.submit(&workspace("workspace-c"), &activation("merge")));
        assert_eq!(registry.mark_started(third), ProgressAck::Recorded);
        assert_eq!(
            registry.request_cancel(third, cancel("user_requested")),
            CancelAck::Requested
        );
        assert_eq!(registry.complete(third, recorded.clone()), TerminalAck::Recorded);
        let unfulfilled = snapshot_of(&registry, third);
        assert_eq!(
            unfulfilled.phase(),
            &TaskPhase::Terminal(Terminal::Completed(recorded.clone()))
        );
        assert_eq!(unfulfilled.cancel_request(), Some(&cancel("user_requested")));

        // nothing may be committed after a terminal state
        assert_eq!(
            registry.record_commit(third, commit("late")),
            ProgressAck::TooLate(Terminal::Completed(recorded))
        );
    }

    #[test]
    fn a_waiter_that_disconnects_or_times_out_never_cancels_the_task() {
        let mut registry = TaskRegistry::new(1);
        let id = created(registry.submit(&workspace("workspace-a"), &activation("scan")));
        assert_eq!(registry.mark_started(id), ProgressAck::Recorded);

        assert_eq!(
            registry.note_waiter_gone(id, waiter("panel-1"), WaiterGone::Disconnected),
            ObservationAck::Recorded
        );
        assert_eq!(
            registry.note_waiter_gone(id, waiter("panel-1"), WaiterGone::TimedOut),
            ObservationAck::Recorded
        );

        let waiting = snapshot_of(&registry, id);
        assert_eq!(waiting.phase(), &TaskPhase::Running);
        assert!(waiting.cancel_request().is_none());
        assert!(!waiting.phase().is_terminal());

        // the task keeps working and its result stays recoverable for a later query
        assert_eq!(registry.record_commit(id, commit("candidate-1")), ProgressAck::Recorded);
        assert_eq!(registry.complete(id, result("scan-7")), TerminalAck::Recorded);

        let recovered = snapshot_of(&registry, id);
        assert_eq!(
            recovered.phase(),
            &TaskPhase::Terminal(Terminal::Completed(result("scan-7")))
        );
        assert!(recovered.cancel_request().is_none());
        assert_eq!(recovered.committed(), [commit("candidate-1")].as_slice());

        let kinds = event_kinds(&registry, id);
        assert_eq!(
            kinds
                .iter()
                .filter(|kind| matches!(kind, TaskEventKind::WaiterGone { .. }))
                .count(),
            2
        );
        assert!(!kinds
            .iter()
            .any(|kind| matches!(kind, TaskEventKind::CancelRequested(_))));
    }

    #[test]
    fn a_reconnecting_client_replays_every_event_after_its_cursor_in_order() {
        let mut registry = TaskRegistry::new(1);
        let id = created(registry.submit(&workspace("workspace-a"), &activation("scan")));
        assert_eq!(registry.mark_started(id), ProgressAck::Recorded);
        assert_eq!(registry.record_commit(id, commit("candidate-1")), ProgressAck::Recorded);
        assert_eq!(
            registry.request_cancel(id, cancel("user_requested")),
            CancelAck::Requested
        );
        assert_eq!(registry.acknowledge_cancel(id), CancelSettlement::Settled);

        let all = replay_from_start(&registry, id);
        let cursors: Vec<u64> = all.iter().map(|event| event.cursor().sequence()).collect();
        assert_eq!(cursors, vec![1, 2, 3, 4, 5]);
        assert!(cursors.windows(2).all(|pair| pair[0] < pair[1]));

        match registry.replay(id, TaskCursor::new(2)) {
            ReplayOutcome::Events {
                events,
                next_cursor,
                older_history_truncated,
            } => {
                let replayed: Vec<u64> = events.iter().map(|event| event.cursor().sequence()).collect();
                assert_eq!(replayed, vec![3, 4, 5]);
                assert_eq!(next_cursor, TaskCursor::new(5));
                assert!(!older_history_truncated);
            }
            other => panic!("a cursor inside the window must replay, got {other:?}"),
        }

        match registry.replay(id, TaskCursor::new(5)) {
            ReplayOutcome::Events {
                events,
                next_cursor,
                ..
            } => {
                assert!(events.is_empty());
                assert_eq!(next_cursor, TaskCursor::new(5));
            }
            other => panic!("the latest cursor must replay nothing, got {other:?}"),
        }

        // a cursor this registry never issued is refused instead of answered as an empty stream
        match registry.replay(id, TaskCursor::new(9)) {
            ReplayOutcome::CursorAhead { requested, latest } => {
                assert_eq!(requested, TaskCursor::new(9));
                assert_eq!(latest, TaskCursor::new(5));
            }
            other => panic!("a cursor ahead of the log must be refused, got {other:?}"),
        }

        // replaying the same cursor again answers the same events
        let again = replay_from_start(&registry, id);
        assert_eq!(again, all);
    }

    #[test]
    fn a_cursor_older_than_the_retained_window_answers_an_explicit_gap() {
        let mut registry = TaskRegistry::new(1);
        let id = created(registry.submit(&workspace("workspace-a"), &activation("scan")));
        assert_eq!(registry.mark_started(id), ProgressAck::Recorded);

        // grow the log past its retained window with observations
        for index in 0..(MAX_TASK_EVENTS + 4) {
            assert_eq!(
                registry.note_waiter_gone(
                    id,
                    waiter(&format!("panel-{index}")),
                    WaiterGone::Disconnected
                ),
                ObservationAck::Recorded
            );
        }

        let latest = snapshot_of(&registry, id).cursor();
        let oldest_retained = TaskCursor::new(7);
        assert_eq!(latest, TaskCursor::new(MAX_TASK_EVENTS as u64 + 6));

        match registry.replay(id, TaskCursor::before_first()) {
            ReplayOutcome::Gap {
                requested,
                oldest_retained: reported_oldest,
                latest: reported_latest,
                snapshot,
            } => {
                assert_eq!(requested, TaskCursor::before_first());
                assert_eq!(reported_oldest, oldest_retained);
                assert_eq!(reported_latest, latest);
                assert_eq!(snapshot.id(), id);
                assert_eq!(snapshot.cursor(), latest);
            }
            other => panic!("a cursor below the retained window must answer a gap, got {other:?}"),
        }

        // a cursor in the middle of the dropped range is a gap too, never a short stream
        match registry.replay(id, TaskCursor::new(3)) {
            ReplayOutcome::Gap { requested, .. } => assert_eq!(requested, TaskCursor::new(3)),
            other => panic!("a dropped range must answer a gap, got {other:?}"),
        }

        // the boundary cursor still replays contiguously and says older history is gone
        match registry.replay(id, TaskCursor::new(6)) {
            ReplayOutcome::Events {
                events,
                next_cursor,
                older_history_truncated,
            } => {
                assert_eq!(
                    events.first().map(|event| event.cursor().sequence()),
                    Some(7)
                );
                assert_eq!(events.len(), MAX_TASK_EVENTS);
                assert_eq!(next_cursor, latest);
                assert!(older_history_truncated);
            }
            other => panic!("the boundary cursor must replay, got {other:?}"),
        }
    }

    #[test]
    fn a_host_restart_never_replays_a_side_effect_and_keeps_the_old_identity_queryable() {
        let scope = workspace("workspace-a");
        let activation = activation("merge");

        let mut before = TaskRegistry::new(1);
        let old_id = created(before.submit(&scope, &activation));
        assert_eq!(before.mark_started(old_id), ProgressAck::Recorded);
        assert_eq!(
            before.record_commit(old_id, commit("merge-1")),
            ProgressAck::Recorded
        );

        // the host restarts: a new registry knows nothing and must not pretend otherwise
        let mut after = TaskRegistry::new(2);
        assert_eq!(after.snapshot(old_id), TaskLookup::Miss(TaskMiss::ForeignEpoch));
        assert_eq!(
            after.replay(old_id, TaskCursor::before_first()),
            ReplayOutcome::Miss(TaskMiss::ForeignEpoch)
        );
        assert!(after.tasks_in_scope(&scope).is_empty());

        // importing what the host durably knows keeps the old identity and its committed facts
        let reason = InterruptionReason::new("host_restart").expect("the reason is not blank");
        assert_eq!(
            after.import_interrupted(
                old_id,
                &scope,
                &activation,
                reason.clone(),
                vec![commit("merge-1")]
            ),
            ImportOutcome::Imported
        );

        let imported = snapshot_of(&after, old_id);
        assert_eq!(imported.id(), old_id);
        assert_eq!(
            imported.phase(),
            &TaskPhase::Terminal(Terminal::Interrupted(reason.clone()))
        );
        assert_eq!(imported.committed(), [commit("merge-1")].as_slice());
        assert!(imported.cancel_request().is_none());

        // a retried submit reconciles to that record instead of running the activation again
        match after.submit(&scope, &activation) {
            SubmitOutcome::Existing(snapshot) => {
                assert_eq!(snapshot.id(), old_id);
                assert_eq!(
                    snapshot.phase(),
                    &TaskPhase::Terminal(Terminal::Interrupted(reason.clone()))
                );
            }
            other => panic!("a retried submit must reconcile to the imported record, got {other:?}"),
        }
        assert_eq!(after.tasks_in_scope(&scope).len(), 1);

        // importing twice, or over a key this registry already runs, is refused
        assert_eq!(
            after.import_interrupted(old_id, &scope, &activation, reason.clone(), Vec::new()),
            ImportOutcome::AlreadyImported(old_id)
        );

        let mut third = TaskRegistry::new(3);
        let live = created(third.submit(&scope, &activation));
        assert_eq!(
            third.import_interrupted(
                old_id,
                &scope,
                &activation,
                reason.clone(),
                vec![commit("merge-1")]
            ),
            ImportOutcome::KeyHeld(live)
        );
        assert_eq!(snapshot_of(&third, live).phase(), &TaskPhase::Accepted);

        // an id that is not from an older epoch can never be imported as an interrupted record
        let mut fourth = TaskRegistry::new(2);
        assert_eq!(
            fourth.import_interrupted(
                TaskId::new(2, 9),
                &scope,
                &activation,
                reason,
                Vec::new()
            ),
            ImportOutcome::NotFromAnOlderEpoch
        );
        assert!(fourth.tasks_in_scope(&scope).is_empty());
    }

    #[test]
    fn only_an_explicit_retire_drops_a_record_and_releases_its_key() {
        let mut registry = TaskRegistry::new(1);
        let scope = workspace("workspace-a");
        let activation = activation("scan");

        let id = created(registry.submit(&scope, &activation));

        // a live task is never dropped
        assert_eq!(registry.retire(id), RetireOutcome::StillLive);
        assert!(matches!(registry.snapshot(id), TaskLookup::Found(_)));

        assert_eq!(registry.complete(id, result("scan-1")), TerminalAck::Recorded);
        assert_eq!(registry.retire(id), RetireOutcome::Retired);
        assert_eq!(registry.snapshot(id), TaskLookup::Miss(TaskMiss::Unknown));
        assert!(registry.tasks_in_scope(&scope).is_empty());

        // the key runs again only because the record was retired on purpose
        let next = created(registry.submit(&scope, &activation));
        assert_ne!(next, id);
        assert_eq!(registry.tasks_in_scope(&scope).len(), 1);
    }

    #[test]
    fn an_id_this_registry_never_issued_never_resolves_to_a_task() {
        let mut registry = TaskRegistry::new(4);
        let id = created(registry.submit(&workspace("workspace-a"), &activation("scan")));
        let unknown = TaskId::new(4, 99);

        assert_eq!(registry.snapshot(unknown), TaskLookup::Miss(TaskMiss::Unknown));
        assert_eq!(
            registry.replay(unknown, TaskCursor::before_first()),
            ReplayOutcome::Miss(TaskMiss::Unknown)
        );
        assert_eq!(
            registry.request_cancel(unknown, cancel("user_requested")),
            CancelAck::Miss(TaskMiss::Unknown)
        );
        assert_eq!(
            registry.acknowledge_cancel(unknown),
            CancelSettlement::Miss(TaskMiss::Unknown)
        );
        assert_eq!(
            registry.complete(unknown, result("never")),
            TerminalAck::Miss(TaskMiss::Unknown)
        );
        assert_eq!(
            registry.mark_started(unknown),
            ProgressAck::Miss(TaskMiss::Unknown)
        );
        assert_eq!(
            registry.record_commit(unknown, commit("never")),
            ProgressAck::Miss(TaskMiss::Unknown)
        );
        assert_eq!(
            registry.note_waiter_gone(unknown, waiter("panel-1"), WaiterGone::TimedOut),
            ObservationAck::Miss(TaskMiss::Unknown)
        );
        assert_eq!(registry.retire(unknown), RetireOutcome::Miss(TaskMiss::Unknown));

        // an id from another epoch is a different miss than a never-issued one
        assert_eq!(
            registry.snapshot(TaskId::new(5, 1)),
            TaskLookup::Miss(TaskMiss::ForeignEpoch)
        );

        // the real task is untouched by every one of those calls
        assert_eq!(snapshot_of(&registry, id).phase(), &TaskPhase::Accepted);
    }

    #[test]
    fn the_contract_keeps_its_own_bounds_explicit() {
        assert!(ActivationId::new("   ").is_none());
        assert!(ActivationId::new(&"a".repeat(MAX_TOKEN_CHARS + 1)).is_none());
        assert!(ActivationId::new(&"a".repeat(MAX_TOKEN_CHARS)).is_some());
        assert!(CancelReason::new("").is_none());
        assert!(CommitMarker::new("\t").is_none());

        let mut registry = TaskRegistry::new(1);
        let id = created(registry.submit(&workspace("workspace-a"), &activation("scan")));

        for index in 0..MAX_COMMITTED_MARKERS {
            assert_eq!(
                registry.record_commit(id, commit(&format!("fact-{index}"))),
                ProgressAck::Recorded
            );
        }
        assert_eq!(
            registry.record_commit(id, commit("one-too-many")),
            ProgressAck::CapacityRefused
        );
        assert_eq!(
            registry.record_commit(id, commit("fact-0")),
            ProgressAck::Unchanged
        );
        assert_eq!(
            snapshot_of(&registry, id).committed().len(),
            MAX_COMMITTED_MARKERS
        );

        assert_eq!(
            registry.import_interrupted(
                TaskId::new(0, 1),
                &workspace("workspace-b"),
                &activation("scan"),
                InterruptionReason::new("host_restart").expect("the reason is not blank"),
                vec![commit("fact-0"); MAX_COMMITTED_MARKERS + 1]
            ),
            ImportOutcome::TooManyCommits
        );
    }
}
