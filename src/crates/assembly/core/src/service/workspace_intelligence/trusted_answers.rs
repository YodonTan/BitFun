//! Durable record of an accepted human answer (P4 part 2: core adapter).
//!
//! The question owner states the only fact this module acts on: it consumed its own pending form
//! for one submission, which is what a human answering that form looks like from the owner's side.
//! It removes the pending form, hands the waiting tool its response, and then tells a
//! `TrustedAnswerSink` either that the submission was accepted ([`TrustedAnswerSink::record`]) or
//! that the spent value can never carry a record ([`TrustedAnswerSink::discard`]). This module
//! infers neither statement, invents no missing one and times none out. [`project_answers`] is the
//! pure projection onto the records one submission may persist, [`TrustedAnswerWriter`] is the sink
//! that keeps the owner's acceptance order, resolves the Session's own workspace, gates on the
//! derived tier and stores through the trusted-answer store, and
//! [`TrustedAnswerWriter::drain`] closes it with an account of every value it was handed.
//!
//! # Installed, and read back by the rules pass
//!
//! The composition root that owns the answer port installs this writer once
//! ([`install_trusted_answer_sink`], called from `ConversationCoordinator`'s constructor), and the
//! rules pass reads the records back and proposes rule candidates from them. Nothing is learned
//! without two further steps a human owns: a pass runs only when someone asks for one, and no
//! proposal becomes a rule until it is approved. So an answer is stored, learned from on the next
//! pass, and then either approved or left as a proposal.
//!
//! The only trust this seam carries is the question owner's own observation, and it is an
//! observation rather than a claim about the payload: the owner removed the pending form it
//! registered and handed the value to the waiting tool, and it states that
//! ([`AcceptedUserAnswer::attested`]). It says nothing about who produced the payload and nothing
//! about how it travelled - a Peer controller that forwards a human's own submission is that same
//! submission and is equal to a local one by decision. A programmatic or synthetic submission that
//! never consumed a form carries no such observation, and this writer stores nothing for it: reaching
//! the generic answer port is not evidence about who answered, because an API caller, an SDK caller
//! and an automated answer all reach that same port without consuming a form.
//!
//! # The projection carries no assistant text
//!
//! Identity is the owner's: `workspace_id` is the caller's resolved workspace, `session_id`,
//! `submission_id` and `answer_id` come from the removed pending form, and `question_key` is the
//! question's position in the registered form, never its text. `value` is only the human's own
//! text: `answers` keys that are not a position inside the registered form are not read, so no
//! question, option description, header or tool result can become a value.
//!
//! A value that repeats one of *that question's* registered option labels produces no record at
//! all: the labels are model-generated, a click and a copy of a label cannot be told apart, and
//! neither is the human's words, so it attests nothing and no empty-value row is ever written.
//! Comparison is trimmed exact string equality (a case difference is typed text) against that
//! answer's own question's labels, so a submission mixing selections and typed text stores exactly
//! the typed text. The dropped count is reported for one log line. A blank value, a non-string
//! value and an answer object that names no registered question all produce no record either: no
//! default, placeholder or empty answer is ever produced.
//!
//! # Ordering: the owner's acceptance order, never task scheduling
//!
//! `acceptance_sequence` is assigned under the lock that removes the pending form, so it is the
//! order a reader can trust. A value is never written before every lower value has been written,
//! rejected or stated void. The owner states every spent value exactly once, so the writer never
//! guesses, never waits for a statement and holds no timer. A value the owner has not stated when
//! the writer closes is not void: `drain` reports the lowest such value as `stalled_at` and stops.
//!
//! Both port methods are synchronous and run on the answer path, so neither performs IO: they touch
//! the queue and return. The single consumer is one task on the existing Tokio runtime. This module
//! adds no thread, timer, daemon or second runtime, and adds no reader, scan, model call,
//! injection, host pass trigger or product command.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use log::{info, warn};
use openbitfun_agent_runtime::user_questions::{AcceptedUserAnswer, TrustedAnswerSink};
use openbitfun_core_types::human_answer_provenance::{
    HumanAnswerAuthor, HumanAnswerProvenance, HUMAN_ANSWER_PROVENANCE_SCHEMA_VERSION,
};
use openbitfun_core_types::SessionKind;
use openbitfun_services_core::workspace_intelligence_rules_answers::{
    read_answer_shard, record_answer, AnswerShard, AnswersOutcome, TrustedAnswerRecord,
};
use serde_json::Value;

use crate::agentic::session::session_manager::SessionManager;
use crate::infrastructure::PathManager;
use crate::service::workspace_intelligence::mode::{
    CapabilityDelivery, WorkspaceIntelligenceTier, WorkspaceModelResolution,
};
use crate::service::workspace_intelligence::rules_batch::select_batch;
use crate::service::workspace_intelligence::rules_contract::{
    RulesInputItem, RulesLearningBounds, RulesSessionProvenance,
};
use crate::service::workspace_intelligence::rules_input::{
    project_answers as project_answer_items, AttestedHumanAnswer, AttestedHumanAuthor,
};
use crate::service::workspace_intelligence::scope::WorkspaceControlScope;
use crate::service::workspace_intelligence::scoped_read_io::{
    resolve_scope_handle, ScopedTierRefusal,
};

/// Upper bound on the records one submission may produce.
///
/// The owner's own form is bounded by `validate_ask_user_question_input`: at most four questions,
/// each with at most ten options and at most one typed value, so a legal submission selects at most
/// `4 * (10 + 1) = 44` values. The cap is exactly that bound: no legal answer is ever dropped from
/// the middle of a submission, and one submission can never write an unbounded record set.
pub(crate) const MAX_ANSWERS_PER_SUBMISSION: usize = 44;

/// Cap on accepted submissions waiting behind the writer's current one.
///
/// The answer path never blocks on the writer, so a burst has to be bounded somewhere: this is the
/// bound. A submission beyond it is an explicit, counted rejection, never a silently dropped answer
/// and never unbounded memory.
pub(crate) const MAX_QUEUED_ANSWERS: usize = 256;

/// A queued acceptance beyond the cap was refused.
pub(crate) const REJECTED_QUEUE_FULL: &str = "rules_answer_write_queue_full";
/// A sequence that is already queued or currently being written was refused.
pub(crate) const REJECTED_DUPLICATE_SEQUENCE: &str = "rules_answer_write_duplicate_sequence";
/// A sequence the writer already accounted for - written, rejected or stated void - was refused.
pub(crate) const REJECTED_SEQUENCE_PASSED: &str = "rules_answer_write_sequence_passed";
/// An acceptance arrived after the writer was closed.
pub(crate) const REJECTED_WRITER_CLOSED: &str = "rules_answer_write_writer_closed";
/// An acceptance arrived with no Tokio runtime to hand it to.
pub(crate) const REJECTED_NO_RUNTIME: &str = "rules_answer_write_no_runtime";
/// The store refused one record without naming a narrower refusal to this layer.
pub(crate) const REJECTED_STORE: &str = "rules_answer_write_store_refused";
/// An acceptance the question owner did not attest, so this writer has no evidence to store.
pub(crate) const REJECTED_UNATTESTED: &str = "rules_answer_write_unattested";

/// What one accepted submission projects onto, and what the projection refused to carry.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct ProjectedAnswers {
    /// The records this submission may persist, in ascending question position.
    pub(crate) records: Vec<HumanAnswerProvenance>,
    /// How many submitted values repeated one of *their own* question's registered option labels.
    ///
    /// Their text is the assistant's, so no record carries them and nothing is stored for them.
    /// The count exists only so the writer can log how many answers a submission did not record.
    pub(crate) option_only: usize,
}

/// Projects one accepted submission onto the answer records it may persist.
///
/// Pure: no IO, no clock, no lock and no state. `workspace_id` is the caller's already resolved
/// workspace; everything else that is not the human's own text comes from the owner's accepted
/// evidence. Keys are visited in ascending question position, so two runs over one submission
/// produce identical records in identical order, and a re-delivered submission cites the same
/// `answer_id`s the store already holds.
pub(crate) fn project_answers(
    workspace_id: &str,
    accepted: &AcceptedUserAnswer,
) -> ProjectedAnswers {
    let mut projected = ProjectedAnswers::default();
    if workspace_id.trim().is_empty()
        || accepted.session_id.trim().is_empty()
        || accepted.tool_id.trim().is_empty()
    {
        return projected;
    }
    let Some(answers) = accepted.answers.as_object() else {
        return projected;
    };
    // The owner holds its questions by position: `answers` is keyed by it and the tool result is
    // rendered from it. A key that is not a position inside the registered form is not an answer to
    // anything the owner asked, so it is not read at all.
    let question_count = accepted
        .questions
        .get("questions")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    if question_count == 0 {
        return projected;
    }

    let mut indexed: Vec<(usize, &Value)> = answers
        .iter()
        .filter_map(|(key, value)| {
            let index = key.parse::<usize>().ok()?;
            (index < question_count).then_some((index, value))
        })
        .collect();
    indexed.sort_by_key(|(index, _)| *index);

    for (index, value) in indexed {
        let labels = registered_labels(&accepted.questions, index);
        // A single answer cites its question, one element of a list cites its own position, so a
        // skipped element never renumbers the elements kept beside it.
        let submitted: Vec<(Option<usize>, &str)> = match value {
            Value::String(text) => vec![(None, text.as_str())],
            Value::Array(elements) => elements
                .iter()
                .enumerate()
                .filter_map(|(position, element)| {
                    element.as_str().map(|text| (Some(position), text))
                })
                .collect(),
            _ => Vec::new(),
        };
        for (position, text) in submitted {
            if projected.records.len() >= MAX_ANSWERS_PER_SUBMISSION {
                return projected;
            }
            let trimmed = text.trim();
            if trimmed.is_empty() {
                continue;
            }
            if labels.iter().any(|label| label.trim() == trimmed) {
                projected.option_only += 1;
                continue;
            }
            projected
                .records
                .push(record_for(workspace_id, accepted, index, position, text));
        }
    }
    projected
}

/// The option labels the owner registered for the question at `index`.
///
/// The registered form is model-generated, so these strings are the assistant's text and never
/// evidence about what the human wrote.
fn registered_labels(questions: &Value, index: usize) -> Vec<&str> {
    let Some(question) = questions
        .get("questions")
        .and_then(Value::as_array)
        .and_then(|list| list.get(index))
    else {
        return Vec::new();
    };
    question
        .get("options")
        .and_then(Value::as_array)
        .map(|options| {
            options
                .iter()
                .filter_map(|option| option.get("label").and_then(Value::as_str))
                .collect()
        })
        .unwrap_or_default()
}

/// One record for one value the human supplied themselves.
fn record_for(
    workspace_id: &str,
    accepted: &AcceptedUserAnswer,
    index: usize,
    position: Option<usize>,
    value: &str,
) -> HumanAnswerProvenance {
    HumanAnswerProvenance {
        schema_version: HUMAN_ANSWER_PROVENANCE_SCHEMA_VERSION,
        workspace_id: workspace_id.to_string(),
        session_id: accepted.session_id.clone(),
        submission_id: accepted.tool_id.clone(),
        answer_id: match position {
            Some(position) => format!("{}:{index}#{position}", accepted.tool_id),
            None => format!("{}:{index}", accepted.tool_id),
        },
        question_key: Some(format!("question:{index}")),
        value: value.to_string(),
        author: HumanAnswerAuthor::FormSubmission,
    }
}

/// Resolves the workspace a Session belongs to, from the owner of that fact.
///
/// It exists so the sink never takes a workspace from the submission, and so a test can answer with
/// a known binding without a real Session owner. The production implementation is the Session
/// owner itself.
pub(crate) trait SessionWorkspaceResolver: Send + Sync {
    /// The workspace id of one Session this host has loaded, if it has one.
    fn workspace_id(&self, session_id: &str) -> Option<String>;
}

impl SessionWorkspaceResolver for SessionManager {
    /// The owning workspace id of a loaded Session.
    ///
    /// A Session this host has not loaded, and a loaded Session whose persisted configuration
    /// carries no workspace id, both answer `None`: no workspace id means no scope, and a scope is
    /// never derived from a path, a device or an account fact.
    fn workspace_id(&self, session_id: &str) -> Option<String> {
        let binding = self.session_workspace_binding(session_id)?;
        binding
            .workspace_id
            .filter(|workspace_id| !workspace_id.trim().is_empty())
    }
}

/// What one accepted submission stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct AnswerWriteOutcome {
    /// Records this call stored for the first time.
    pub(crate) written: usize,
    /// Records the store already held, which were not written again.
    pub(crate) already_stored: usize,
    /// Records the store refused, or could not be asked about.
    pub(crate) rejected: usize,
    /// Stable code of the first refusal in this submission, if any record was refused.
    pub(crate) refusal_code: Option<&'static str>,
}

/// Why one accepted submission stored nothing.
///
/// Every variant is a fail-closed condition with a stable code. None of them is an error the answer
/// path could observe: [`TrustedAnswerSink::record`] has already returned by the time any of them
/// is known.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AnswerWriteSkip {
    /// The question owner did not attest this value, so it is no evidence of a human answer.
    Unattested,
    /// This host has no workspace binding for the Session, so it cannot name a scope.
    UnknownSession,
    /// The host anchor, host key or scope could not be resolved.
    ScopeUnavailable(ScopedTierRefusal),
    /// The scope's control record could not be observed at all.
    ControlUnavailable,
    /// The workspace is not switched on, so no learning IO happens.
    NotIntelligent,
    /// The submission carried no answer this build may record.
    NoAnswers,
}

impl AnswerWriteSkip {
    /// Stable machine-readable code, safe for logs and diagnostics.
    pub(crate) fn code(self) -> &'static str {
        match self {
            Self::Unattested => REJECTED_UNATTESTED,
            Self::UnknownSession => "rules_answer_write_unknown_session",
            Self::ScopeUnavailable(refusal) => refusal.as_str(),
            Self::ControlUnavailable => "rules_answer_write_control_unavailable",
            Self::NotIntelligent => "rules_answer_write_not_intelligent",
            Self::NoAnswers => "rules_answer_write_no_answers",
        }
    }
}

/// Everything one writer was handed, accounted for.
///
/// A value is in exactly one of four classes: written (or already stored), stated void by the
/// owner, counted as a rejection under its stable code, or still unstated when the writer closed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct WriteDrainReport {
    /// Submissions whose records were all stored or already present.
    pub(crate) submissions_written: usize,
    /// Submissions that produced no stored record.
    pub(crate) submissions_rejected: usize,
    /// Records stored for the first time.
    pub(crate) records_written: usize,
    /// Records the store already held.
    pub(crate) records_already_stored: usize,
    /// Acceptance values the owner stated void, ascending: nothing is stored for them.
    pub(crate) void: Vec<u64>,
    /// The lowest value the writer was still waiting for when it closed, if any. The owner states
    /// every spent value, so this only means the close raced a statement that never arrived; the
    /// writer reports it and writes nothing for it.
    pub(crate) stalled_at: Option<u64>,
    /// Accepted values left unwritten behind `stalled_at`.
    pub(crate) queued_unwritten: usize,
    /// Rejections by stable code.
    pub(crate) rejected: BTreeMap<&'static str, usize>,
}

impl WriteDrainReport {
    /// How many values were rejected under one stable code.
    pub(crate) fn rejected_count(&self, code: &str) -> usize {
        self.rejected.get(code).copied().unwrap_or(0)
    }

    /// How many values were rejected in total.
    pub(crate) fn rejected_total(&self) -> usize {
        self.rejected.values().sum()
    }
}

/// The writer's own bookkeeping, shared by its clones and its one consumer task.
struct WriterShared {
    queue: Mutex<WriterQueue>,
    wake: tokio::sync::Notify,
    finished: tokio::sync::Notify,
    pump_started: AtomicBool,
}

impl WriterShared {
    fn new() -> Self {
        // The owner's acceptance values start at one, so the writer's watermark does too.
        let queue = WriterQueue {
            next_expected: 1,
            ..Default::default()
        };
        Self {
            queue: Mutex::new(queue),
            wake: tokio::sync::Notify::new(),
            finished: tokio::sync::Notify::new(),
            pump_started: AtomicBool::new(false),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, WriterQueue> {
        self.queue
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// Why the watermark may step over a value without writing it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SkipClass {
    /// The owner stated that this value can never carry a record.
    Discarded,
    /// The writer refused this value and already counted the refusal.
    Refused,
}

/// Everything the writer holds between one acceptance and the next.
#[derive(Default)]
struct WriterQueue {
    /// Acceptances waiting, keyed by the owner's own value so ordering never depends on arrival.
    waiting: BTreeMap<u64, AcceptedUserAnswer>,
    /// Values the watermark steps over without writing, with the class already accounted for.
    skip: BTreeMap<u64, SkipClass>,
    /// The next acceptance value the writer may write. Values start at one and the owner's contract
    /// keeps them strictly increasing, so this is the whole watermark.
    next_expected: u64,
    /// Sequence currently being written, if any. Such a value may not be queued again.
    in_flight: Option<u64>,
    /// Set by [`TrustedAnswerWriter::drain`]; no further acceptance is queued.
    closed: bool,
    /// Set by the consumer task when it returns.
    pump_exited: bool,
    /// Acceptance values declared void, ascending.
    void: Vec<u64>,
    /// The lowest value the writer was still waiting for when it closed.
    stalled_at: Option<u64>,
    /// Accepted values left unwritten behind `stalled_at`.
    queued_unwritten: usize,
    /// Rejections by stable code.
    rejected: BTreeMap<&'static str, usize>,
    records_written: usize,
    records_already_stored: usize,
    submissions_written: usize,
    submissions_rejected: usize,
}

impl WriterQueue {
    fn reject(&mut self, code: &'static str) {
        *self.rejected.entry(code).or_default() += 1;
    }

    /// Steps the watermark over every value it already accounted for.
    ///
    /// A stated void value is counted and logged here, once: the entry is removed as the watermark
    /// passes it, so no later call can count it again.
    fn advance(&mut self) {
        while let Some(class) = self.skip.remove(&self.next_expected) {
            if class == SkipClass::Discarded {
                self.void.push(self.next_expected);
                warn!("rules_answer_write_void sequence={}", self.next_expected);
            }
            self.next_expected = self.next_expected.saturating_add(1);
        }
    }
}

/// The durable writer behind the accepted-answer port.
#[derive(Clone)]
pub(crate) struct TrustedAnswerWriter {
    paths: Arc<PathManager>,
    sessions: Arc<dyn SessionWorkspaceResolver>,
    shared: Arc<WriterShared>,
    queue_cap: usize,
}

impl TrustedAnswerWriter {
    /// Binds the existing workspace-intelligence root and the Session workspace owner.
    pub(crate) fn with_resolver(
        paths: Arc<PathManager>,
        sessions: Arc<dyn SessionWorkspaceResolver>,
    ) -> Self {
        Self::with_limits(paths, sessions, MAX_QUEUED_ANSWERS)
    }

    /// Binds the writer with an explicit queue bound, for a test that must bound it.
    fn with_limits(
        paths: Arc<PathManager>,
        sessions: Arc<dyn SessionWorkspaceResolver>,
        queue_cap: usize,
    ) -> Self {
        Self {
            paths,
            sessions,
            shared: Arc::new(WriterShared::new()),
            queue_cap,
        }
    }

    /// A writer with an explicit queue bound, so a test can exercise the cap directly.
    #[cfg(test)]
    pub(crate) fn with_limits_for_tests(
        paths: Arc<PathManager>,
        sessions: Arc<dyn SessionWorkspaceResolver>,
        queue_cap: usize,
    ) -> Self {
        Self::with_limits(paths, sessions, queue_cap)
    }

    /// Places the watermark after `last_spent`, the owner's statement of where this writer starts.
    ///
    /// Only the install calls this, with the value the owner answered in the same critical section
    /// as the swap. Every value up to `last_spent` was spent while another sink (or none) was
    /// installed, so it will never be stated here; starting after it is what makes a second install
    /// continue the owner's order instead of waiting for a value that cannot arrive.
    fn continue_after(&self, last_spent: u64) {
        {
            let mut queue = self.shared.lock();
            if queue.next_expected > last_spent {
                return;
            }
            queue.next_expected = last_spent.saturating_add(1);
            queue.advance();
        }
        // A successor may now be writable, or the consumer may be waiting for this very value.
        self.shared.wake.notify_one();
    }

    /// Resolves, gates and stores one accepted submission.
    ///
    /// This is the whole write decision in one place: no workspace binding, no scope, no
    /// intelligent tier, or no recordable answer each answer a [`AnswerWriteSkip`] and touch no
    /// storage at all. Only the store's own directory is ever created, and only for an accepted
    /// answer of an intelligent workspace.
    pub(crate) async fn persist(
        &self,
        accepted: AcceptedUserAnswer,
    ) -> Result<AnswerWriteOutcome, AnswerWriteSkip> {
        if !accepted.is_attested() {
            // The same refusal `record` performs, stated here too: a value the question owner did
            // not attest is no evidence of a human answer, so nothing is resolved and nothing is
            // stored even when this entry is called directly.
            return Err(AnswerWriteSkip::Unattested);
        }
        let Some(workspace_id) = self.sessions.workspace_id(&accepted.session_id) else {
            return Err(AnswerWriteSkip::UnknownSession);
        };
        let (control, scope) = resolve_scope_handle(&self.paths, &workspace_id)
            .await
            .map_err(AnswerWriteSkip::ScopeUnavailable)?;
        // Delivery and resolution never change the tier, so this module consumes the tier only and
        // never reaches a model provider.
        let observation = control
            .observe(&scope, CapabilityDelivery::Delivered, |_| {
                WorkspaceModelResolution::Unresolvable
            })
            .await
            .map_err(|_| AnswerWriteSkip::ControlUnavailable)?;
        if observation.mode.tier != WorkspaceIntelligenceTier::Intelligent {
            return Err(AnswerWriteSkip::NotIntelligent);
        }

        let projected = project_answers(&workspace_id, &accepted);
        if projected.option_only > 0 {
            // The count only: a question, an option label or any of the submitted text stays out
            // of the log, exactly as it stays out of the record.
            info!(
                "rules_answer_write_option_only count={}",
                projected.option_only
            );
        }
        if projected.records.is_empty() {
            return Err(AnswerWriteSkip::NoAnswers);
        }

        let root = self.paths.workspace_intelligence_dir();
        let scope = scope.as_str();
        let mut outcome = AnswerWriteOutcome {
            written: 0,
            already_stored: 0,
            rejected: 0,
            refusal_code: None,
        };
        for provenance in projected.records {
            let Some(record) = stored_record(&provenance) else {
                outcome.rejected += 1;
                outcome.refusal_code.get_or_insert(REJECTED_STORE);
                continue;
            };
            match record_answer(&root, &scope, &workspace_id, &record).await {
                Ok(AnswersOutcome::Recorded { written: true, .. }) => outcome.written += 1,
                Ok(AnswersOutcome::Recorded { written: false, .. }) => outcome.already_stored += 1,
                Ok(AnswersOutcome::Rejected(refusal)) => {
                    warn!("rules_answer_write_rejected code={}", refusal.code());
                    outcome.rejected += 1;
                    outcome.refusal_code.get_or_insert(refusal.code());
                }
                // `record_answer` stores one answer and answers `Recorded` or `Rejected` only.
                Ok(AnswersOutcome::Applied { .. }) | Ok(AnswersOutcome::Replayed { .. }) => {
                    outcome.rejected += 1;
                    outcome.refusal_code.get_or_insert(REJECTED_STORE);
                }
                Err(_) => {
                    warn!("rules_answer_write_failed code={}", REJECTED_STORE);
                    outcome.rejected += 1;
                    outcome.refusal_code.get_or_insert(REJECTED_STORE);
                }
            }
        }
        Ok(outcome)
    }

    /// Closes the writer, finishes the acceptances it already holds, and reports the account.
    ///
    /// Only the writer's one consumer task drains, so a second call reports the same closed writer
    /// instead of starting a second driver. A writer that never received an acceptance has no task
    /// to wait for and reports at once. No statement is ever waited for: a value the owner has not
    /// stated by now is reported as `stalled_at`.
    pub(crate) async fn drain(&self) -> WriteDrainReport {
        self.close();
        if self.shared.pump_started.load(Ordering::SeqCst) {
            loop {
                let mut finished = Box::pin(self.shared.finished.notified());
                // Register before the check, so the consumer's own wake-up cannot be lost.
                finished.as_mut().enable();
                if self.shared.lock().pump_exited {
                    break;
                }
                finished.await;
            }
        }
        self.report()
    }

    /// Marks the writer closed and wakes its consumer.
    fn close(&self) {
        self.shared.lock().closed = true;
        self.shared.wake.notify_one();
    }

    fn report(&self) -> WriteDrainReport {
        let queue = self.shared.lock();
        WriteDrainReport {
            submissions_written: queue.submissions_written,
            submissions_rejected: queue.submissions_rejected,
            records_written: queue.records_written,
            records_already_stored: queue.records_already_stored,
            void: queue.void.clone(),
            stalled_at: queue.stalled_at,
            queued_unwritten: queue.queued_unwritten,
            rejected: queue.rejected.clone(),
        }
    }

    /// Starts the writer's one consumer task, at most once.
    fn ensure_pump(&self) {
        if self.shared.pump_started.swap(true, Ordering::SeqCst) {
            return;
        }
        let writer = self.clone();
        tokio::spawn(async move {
            writer.run_pump().await;
        });
    }

    /// The writer's one consumer: it writes in the owner's acceptance order until it is drained.
    async fn run_pump(self) {
        // Marks the run finished even if a step panics, so a drain can never wait forever.
        let _exit = PumpExit(Arc::clone(&self.shared));
        loop {
            match self.next_step() {
                PumpStep::Write(accepted) => {
                    let sequence = accepted.acceptance_sequence;
                    let outcome = self.persist(accepted).await;
                    self.finish(sequence, outcome);
                }
                PumpStep::Wait => self.wait_for_work().await,
                PumpStep::Exit => return,
            }
        }
    }

    /// Decides what the consumer may do next, from the queue and the owner's statements alone.
    ///
    /// The decision is the watermark, never arrival order: a value below the watermark is already
    /// accounted for, and a value above it waits for the owner to state everything in between.
    fn next_step(&self) -> PumpStep {
        let mut queue = self.shared.lock();
        queue.advance();
        let next = queue.next_expected;
        if let Some(accepted) = queue.waiting.remove(&next) {
            queue.in_flight = Some(next);
            return PumpStep::Write(accepted);
        }
        if queue.closed {
            if queue.waiting.is_empty() {
                return PumpStep::Exit;
            }
            // Closed while the owner had not stated `next`: report it and leave the values behind
            // it unwritten, instead of waiting for a statement that may never come.
            queue.stalled_at = Some(next);
            queue.queued_unwritten = queue.waiting.len();
            return PumpStep::Exit;
        }
        PumpStep::Wait
    }

    /// Waits for one queue message. The consumer re-decides after every wake-up.
    async fn wait_for_work(&self) {
        let mut notified = Box::pin(self.shared.wake.notified());
        // A permit left by an enqueue that happened before this registration is consumed here.
        if notified.as_mut().enable() {
            return;
        }
        notified.await;
    }

    /// Accounts one finished submission and advances the watermark past it.
    fn finish(&self, sequence: u64, outcome: Result<AnswerWriteOutcome, AnswerWriteSkip>) {
        let mut queue = self.shared.lock();
        if queue.in_flight == Some(sequence) {
            queue.in_flight = None;
        }
        if queue.next_expected == sequence {
            queue.next_expected = sequence.saturating_add(1);
        }
        match outcome {
            Ok(outcome) => {
                queue.records_written += outcome.written;
                queue.records_already_stored += outcome.already_stored;
                if outcome.written + outcome.already_stored > 0 {
                    queue.submissions_written += 1;
                } else {
                    queue.submissions_rejected += 1;
                }
                if outcome.rejected > 0 {
                    let code = outcome.refusal_code.unwrap_or(REJECTED_STORE);
                    *queue.rejected.entry(code).or_default() += outcome.rejected;
                }
            }
            Err(skip) => {
                queue.submissions_rejected += 1;
                queue.reject(skip.code());
            }
        }
    }
}

/// What the writer's consumer may do next.
enum PumpStep {
    /// Write this acceptance: it is the value the watermark names.
    Write(AcceptedUserAnswer),
    /// Nothing to do until the owner states the next value or the writer closes.
    Wait,
    /// The writer is closed and holds nothing it may write.
    Exit,
}

/// Marks the consumer run finished when it returns, including on an unwinding step.
struct PumpExit(Arc<WriterShared>);

impl Drop for PumpExit {
    fn drop(&mut self) {
        self.0.lock().pump_exited = true;
        self.0.finished.notify_waiters();
    }
}

impl TrustedAnswerSink for TrustedAnswerWriter {
    /// Queues the accepted submission and returns without doing any IO.
    ///
    /// No IO happens here, so the answer path can never be held by this store's lock, its write or
    /// a slow disk. Everything this refuses is counted under its stable code: a caller outside a
    /// Tokio runtime, a closed writer, a duplicate or already-accounted acceptance, and a full
    /// queue. A refusal that leaves the value without a record - no runtime, a full queue - is
    /// accounted so the watermark steps over it; the queue never stalls behind such a value.
    fn record(&self, accepted: AcceptedUserAnswer) {
        let sequence = accepted.acceptance_sequence;
        if !accepted.is_attested() {
            // The owner did not observe its own form being consumed for this value, so there is no
            // human answer to store: the value is refused under its own code and accounted, so the
            // watermark steps over it and the values behind it are still written. No storage is
            // opened, no workspace is resolved and no tier is observed.
            let mut queue = self.shared.lock();
            queue.reject(REJECTED_UNATTESTED);
            let already_accounted = sequence < queue.next_expected
                || queue.in_flight == Some(sequence)
                || queue.waiting.contains_key(&sequence)
                || queue.skip.contains_key(&sequence);
            if !already_accounted {
                queue.skip.insert(sequence, SkipClass::Refused);
                queue.advance();
            }
            return;
        }
        if tokio::runtime::Handle::try_current().is_err() {
            // Nothing can consume a queued value here, so this value will never carry a record:
            // account it as a refusal so the watermark steps over it and the values behind it are
            // still written. It stays a rejection, never a void the owner stated.
            let mut queue = self.shared.lock();
            queue.reject(REJECTED_NO_RUNTIME);
            let already_accounted = sequence < queue.next_expected
                || queue.in_flight == Some(sequence)
                || queue.waiting.contains_key(&sequence)
                || queue.skip.contains_key(&sequence);
            if !already_accounted {
                queue.skip.insert(sequence, SkipClass::Refused);
                queue.advance();
            }
            return;
        }
        {
            let mut queue = self.shared.lock();
            if queue.closed {
                queue.reject(REJECTED_WRITER_CLOSED);
                return;
            }
            if queue.in_flight == Some(sequence) || queue.waiting.contains_key(&sequence) {
                queue.reject(REJECTED_DUPLICATE_SEQUENCE);
                return;
            }
            if sequence < queue.next_expected || queue.skip.contains_key(&sequence) {
                // Already written, rejected or stated void by the owner: the writer accounts for
                // a value exactly once and never rewrites it.
                queue.reject(REJECTED_SEQUENCE_PASSED);
                return;
            }
            if queue.waiting.len() >= self.queue_cap {
                // Accounted here instead of queued, so the watermark steps over it and it becomes
                // neither a stall nor a void: it was a rejection.
                queue.skip.insert(sequence, SkipClass::Refused);
                queue.reject(REJECTED_QUEUE_FULL);
                return;
            }
            queue.waiting.insert(sequence, accepted);
        }
        // A runtime is present (checked above), so the consumer starts here and only here.
        self.ensure_pump();
        self.shared.wake.notify_one();
    }

    /// States that this acceptance value will never carry a record, and advances the watermark.
    ///
    /// The owner calls this once per spent value whose answer could not be delivered, so this is a
    /// fact and not a guess: the value is counted void and the queue keeps progressing. A repeat,
    /// or a value the writer already accounted for, is an explicit rejection with zero write.
    fn discard(&self, acceptance_sequence: u64) {
        let mut queue = self.shared.lock();
        if queue.closed {
            queue.reject(REJECTED_WRITER_CLOSED);
            return;
        }
        let already_accounted = acceptance_sequence < queue.next_expected
            || queue.in_flight == Some(acceptance_sequence)
            || queue.waiting.contains_key(&acceptance_sequence)
            || queue.skip.contains_key(&acceptance_sequence);
        if already_accounted {
            queue.reject(REJECTED_SEQUENCE_PASSED);
            return;
        }
        queue.skip.insert(acceptance_sequence, SkipClass::Discarded);
        queue.advance();
        drop(queue);
        // A successor may now be writable, or the consumer may be waiting for this very value.
        self.shared.wake.notify_one();
    }
}

/// Converts the product contract record into the store's wire-identical record.
///
/// The two shapes are field-for-field identical and both reject an unknown field, so this is a
/// serialization step and nothing else: no field is added, dropped or rewritten.
fn stored_record(provenance: &HumanAnswerProvenance) -> Option<TrustedAnswerRecord> {
    serde_json::to_value(provenance)
        .ok()
        .and_then(|value| serde_json::from_value(value).ok())
}

/// Sessions one answer read visits at most.
pub(crate) const MAX_ANSWER_SESSIONS: usize = 64;
/// Answers one Session read examines at most, sent and oversized together.
pub(crate) const MAX_ANSWER_ITEMS_PER_SESSION: usize = 32;
/// Whole-batch byte bound one Session read runs under.
///
/// It has to lie inside the store's own `MAX_ITEM_SEND_BYTES..=MAX_BATCH_BYTES`, so the read is
/// always a legal store read; it sits just above the per-item send bound, so an ordinary answer
/// always fits and one read stays cheap.
pub(crate) const MAX_ANSWER_READ_BYTES: usize = 256 * 1024;
/// Largest single answer this reader admits as an item: the store's own send bound, so the reader
/// and the store cannot disagree about what could ever be sent.
pub(crate) const MAX_ANSWER_ITEM_BYTES: usize = 128 * 1024;

/// Bounds one answer read of one scope keeps itself inside.
///
/// Every number is cargo-culted from nothing: they are the caller's own policy, so the read is
/// bounded by what the caller is willing to pay and never by how large a workspace happens to be.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct AnswerReadBudget {
    /// Sessions one read visits.
    pub(crate) max_sessions: usize,
    /// Answers one Session read examines, sent and oversized together.
    pub(crate) max_items_per_session: usize,
    /// Whole-batch byte bound handed to a Session read.
    pub(crate) max_total_bytes: usize,
    /// Largest single answer text this reader admits as an item.
    pub(crate) max_item_bytes: usize,
}

impl AnswerReadBudget {
    /// The learning bounds this budget means, so the two layers cannot disagree.
    fn learning_bounds(self) -> RulesLearningBounds {
        RulesLearningBounds {
            max_items: self.max_items_per_session,
            max_total_bytes: self.max_total_bytes,
            max_item_bytes: self.max_item_bytes,
        }
    }
}

/// What one answer read of one scope observed.
///
/// Counts and stable codes only: no answer id, no Session id, no user text.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct AnswerReadReport {
    /// Sessions this read visited.
    pub(crate) sessions_read: usize,
    /// Sessions the session bound left for a later read.
    pub(crate) sessions_skipped: usize,
    /// Sessions whose store read failed.
    pub(crate) sessions_failed: usize,
    /// Answers taken from the store and attested.
    pub(crate) answers_read: usize,
    /// Answers the store reported as not sendable at any bound.
    pub(crate) answers_oversize: usize,
    /// Answers the eligibility projection refused.
    pub(crate) answers_refused: usize,
    /// Answers dropped because the read already carried their stable id.
    pub(crate) answers_deduplicated: usize,
    /// Sessions whose own item or byte bound deferred answers.
    pub(crate) answers_deferred: usize,
    /// Items the batch projection would send now.
    pub(crate) items_admitted: usize,
    /// Items the batch projection deferred whole.
    pub(crate) items_deferred: usize,
    /// Items the batch projection excluded for their own length.
    pub(crate) items_overlong: usize,
    /// Items the batch projection saw as a repeat of one identity.
    pub(crate) items_duplicate: usize,
    /// The first failure class of this read, when any step refused to answer.
    pub(crate) failure_code: Option<&'static str>,
}

impl AnswerReadReport {
    /// Answers a status readout may show as available right now.
    pub(crate) fn available(&self) -> usize {
        self.items_admitted
    }

    /// Answers this read will never send: oversize, refused by the projection or overlong.
    pub(crate) fn excluded(&self) -> usize {
        self.answers_oversize + self.answers_refused + self.items_overlong
    }

    /// Answers that stay pending for a later, larger read.
    pub(crate) fn deferred(&self) -> usize {
        self.answers_deferred + self.items_deferred
    }

    /// The stable code of the first failure, or `none`.
    pub(crate) fn code(&self) -> &'static str {
        self.failure_code.unwrap_or("none")
    }
}

/// One Session's answers, as this layer may use them.
#[derive(Debug, Default)]
pub(crate) struct AnswerPage {
    /// Items the eligibility projection admitted.
    pub(crate) items: Vec<RulesInputItem>,
    /// Answers the store handed over.
    pub(crate) answers: usize,
    /// Answers the store reported as not sendable at any bound.
    pub(crate) oversize: usize,
    /// Answers the projection refused.
    pub(crate) refused: usize,
}

/// Maps one Session's stored page onto admitted items, without IO.
///
/// The record's own `workspace_id` and `session_id` are copied into the attested answer, never the
/// caller's: a record that disagrees with the Session it was read under is refused by
/// [`rules_input::project_answers`] instead of being relabelled into this scope.
pub(crate) fn project_answer_page(
    workspace_id: &str,
    session_id: &str,
    shard: &AnswerShard,
    bounds: &RulesLearningBounds,
) -> AnswerPage {
    let attested: Vec<AttestedHumanAnswer> = shard
        .answers
        .iter()
        .map(|sequenced| AttestedHumanAnswer {
            answer_id: sequenced.record.answer_id.clone(),
            workspace_id: sequenced.record.workspace_id.clone(),
            session_id: sequenced.record.session_id.clone(),
            // The assistant's question is never projected into an item, so the reader does not
            // copy it: the store carries no question text in the first place.
            question_text: String::new(),
            answer_text: sequenced.record.value.clone(),
            author: AttestedHumanAuthor::FormSubmission,
        })
        .collect();
    let session = RulesSessionProvenance {
        workspace_id: workspace_id.to_string(),
        session_id: session_id.to_string(),
        // The caller attributed this Session to this workspace before naming it; the answers are
        // still re-verified against the records that were read.
        session_scope_matches: true,
        session_kind: SessionKind::Standard,
        has_parent_relationship: false,
    };
    let (items, refused) = project_answer_items(&attested, &session, bounds);
    AnswerPage {
        items,
        answers: shard.answers.len(),
        oversize: shard.oversize.len(),
        refused,
    }
}

/// Reads this scope's own answers, up to but not including generation.
///
/// `sessions` are the Sessions this caller has already attributed to `workspace_id` as top-level
/// standard Sessions of this workspace. The store cannot re-derive that attribution, so it stays
/// the caller's claim; every *answer* is still re-verified against the record it was read from, so
/// a record filed under another workspace or Session is refused instead of relabelled.
///
/// A read is not a scan result: no cursor is written, no upper bound is frozen and no batch is
/// accepted, so every answer here stays pending for the trigger that will hand it to a generation.
/// A store that holds nothing for this scope is an empty read; a document this build cannot read is
/// a reported code, never a repair and never a panic.
pub(crate) async fn read_scope_answers(
    paths: &PathManager,
    scope: &WorkspaceControlScope,
    workspace_id: &str,
    sessions: &[String],
    budget: AnswerReadBudget,
) -> AnswerReadReport {
    let mut report = AnswerReadReport::default();
    let bounds = budget.learning_bounds();
    let root = paths.workspace_intelligence_dir();
    let scope_key = scope.as_str();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut items: Vec<RulesInputItem> = Vec::new();

    for session_id in sessions {
        if report.sessions_read >= budget.max_sessions {
            // A later read of this scope sees the rest: the bound defers, it never drops.
            report.sessions_skipped += 1;
            continue;
        }
        report.sessions_read += 1;
        let shard = match read_answer_shard(
            &root,
            &scope_key,
            workspace_id,
            session_id,
            None,
            budget.max_items_per_session,
            budget.max_total_bytes,
        )
        .await
        {
            Ok(shard) => shard,
            Err(error) => {
                report.sessions_failed += 1;
                report.failure_code.get_or_insert(error.code());
                continue;
            }
        };
        if shard.deferred {
            report.answers_deferred += 1;
        }
        let page = project_answer_page(workspace_id, session_id, &shard, &bounds);
        report.answers_read += page.answers;
        report.answers_oversize += page.oversize;
        report.answers_refused += page.refused;
        for item in page.items {
            // Online dedup by the stable id: the same answer seen twice in one read is one item,
            // and the repeat is counted instead of being offered again.
            if !seen.insert(item.item_id.clone()) {
                report.answers_deduplicated += 1;
                continue;
            }
            items.push(item);
        }
    }

    // The batch projection runs over what the read admitted, so the batch contract itself - order,
    // dedup, per-item and whole-batch bounds - decides what would be sent.
    let selection = select_batch(items, &bounds);
    report.items_admitted = selection.batch.counters.admitted;
    report.items_deferred = selection.deferred.len();
    report.items_overlong = selection.overlong_excluded;
    report.items_duplicate = selection.batch.counters.duplicates;
    report
}

/// Installs the accepted-answer writer on the process-global answer owner.
///
/// This is the one production entry point of this module: the composition root that owns the answer
/// port calls it once, and the module's own tests call it to drive the real port end to end.
///
/// Installing touches no storage and resolves nothing. The owner answers, in the same critical
/// section as the swap, the last acceptance value it has spent, so a writer installed over an
/// earlier one continues the owner's order instead of waiting for values that belong to the sink
/// that was installed when they were spent.
pub(crate) fn install_trusted_answer_sink(
    paths: Arc<PathManager>,
    sessions: Arc<dyn SessionWorkspaceResolver>,
) -> TrustedAnswerWriter {
    let writer = TrustedAnswerWriter::with_resolver(paths, sessions);
    let last_spent = openbitfun_agent_runtime::user_questions::get_user_input_manager()
        .set_trusted_answer_sink(Arc::new(writer.clone()));
    writer.continue_after(last_spent);
    writer
}

#[cfg(test)]
mod tests {
    use super::{
        install_trusted_answer_sink, project_answer_page, project_answers, read_scope_answers,
        AnswerReadBudget, AnswerReadReport, AnswerWriteSkip, SessionWorkspaceResolver,
        TrustedAnswerWriter, MAX_ANSWERS_PER_SUBMISSION, MAX_ANSWER_ITEM_BYTES,
        MAX_ANSWER_READ_BYTES, REJECTED_DUPLICATE_SEQUENCE, REJECTED_NO_RUNTIME,
        REJECTED_QUEUE_FULL, REJECTED_SEQUENCE_PASSED, REJECTED_UNATTESTED, REJECTED_WRITER_CLOSED,
    };
    use openbitfun_agent_runtime::user_questions::{
        get_user_input_manager, AcceptedUserAnswer, PendingUserQuestion, TrustedAnswerSink,
    };
    use openbitfun_runtime_ports::AgentInteractionResponsePort;
    use crate::agentic::coordination::ConversationCoordinator;
    use crate::agentic::core::SessionConfig;
    use crate::agentic::persistence::PersistenceManager;
    use crate::agentic::session::{
        PromptCachePolicy, SessionContextStore, SessionManager, SessionManagerConfig,
    };
    use openbitfun_core_types::human_answer_provenance::{
        HumanAnswerAuthor, HumanAnswerProvenance, HUMAN_ANSWER_PROVENANCE_SCHEMA_VERSION,
    };
    use openbitfun_services_core::workspace_intelligence_host_anchor::HostAnchorStore;
    use openbitfun_services_core::workspace_intelligence_rules_answers::{
        read_answer_shard, AnswerShard, SequencedAnswer, TrustedAnswerAuthor, TrustedAnswerRecord,
        ANSWERS_DIRECTORY, MAX_ITEM_SEND_BYTES,
    };
    use openbitfun_services_core::workspace_intelligence_store::{
        ControlFieldUpdate, ControlGenerationExpectation, WorkspaceIntelligenceControlPatch,
        WorkspaceIntelligenceStore,
    };
    use serde_json::{json, Value};
    use std::collections::HashMap;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::Duration;

    use crate::infrastructure::PathManager;
    use crate::service::workspace_intelligence::host::WorkspaceIntelligenceHost;
    use crate::service::workspace_intelligence::policy::CONTROL_SCHEMA_VERSION;
    use crate::service::workspace_intelligence::scoped_read_io::resolve_scope_handle;

    const WORKSPACE: &str = "workspace-a";
    const SESSION: &str = "session-1";
    const TOOL: &str = "tool-1";
    /// The label every fixture question registers: model-generated, never the human's words.
    const LABEL: &str = "focused test";

    /// The owner's registered form: `count` questions, each with two named options.
    fn registered_questions(count: usize) -> Value {
        let questions: Vec<Value> = (0..count)
            .map(|index| {
                json!({
                    "question": format!("question text {index}"),
                    "header": format!("H{index}"),
                    "options": [
                        {
                            "label": LABEL,
                            "description": "Run the focused test only",
                        },
                        {
                            "label": "full suite",
                            "description": "Run everything",
                        },
                    ],
                    "multiSelect": false,
                })
            })
            .collect();
        json!({ "questions": questions })
    }

    /// A registered form whose questions carry different labels, one label per question.
    fn questions_with_labels(labels: &[&str]) -> Value {
        let questions: Vec<Value> = labels
            .iter()
            .map(|label| {
                json!({
                    "question": "which one",
                    "header": "H",
                    "options": [{ "label": label, "description": "the only option" }],
                    "multiSelect": false,
                })
            })
            .collect();
        json!({ "questions": questions })
    }

    /// Text the human typed that repeats no registered option label.
    fn typed_text() -> &'static str {
        "run the focused test before the suite"
    }

    /// The read budget every reader case runs under unless it states its own.
    fn budget() -> AnswerReadBudget {
        AnswerReadBudget {
            max_sessions: 8,
            max_items_per_session: 8,
            max_total_bytes: MAX_ANSWER_READ_BYTES,
            max_item_bytes: MAX_ANSWER_ITEM_BYTES,
        }
    }

    fn accepted(answers: Value) -> AcceptedUserAnswer {
        // The owner's form is bounded at four questions, so the shared fixture registers that many
        // and every per-question key a test uses is inside the registered form.
        accepted_for(TOOL, SESSION, 1, answers)
    }

    fn accepted_for(
        tool_id: &str,
        session_id: &str,
        sequence: u64,
        answers: Value,
    ) -> AcceptedUserAnswer {
        AcceptedUserAnswer::attested_for_tests(
            session_id.to_string(),
            tool_id.to_string(),
            Some("turn-1".to_string()),
            registered_questions(4),
            answers,
            1_700_000_000_000,
            sequence,
        )
    }

    fn accepted_with_questions(
        tool_id: &str,
        questions: Value,
        answers: Value,
    ) -> AcceptedUserAnswer {
        AcceptedUserAnswer::attested_for_tests(
            SESSION.to_string(),
            tool_id.to_string(),
            Some("turn-1".to_string()),
            questions,
            answers,
            1_700_000_000_000,
            1,
        )
    }

    // Projection: owner identity, the human's own text only, bounded output.

    /// Blocks a record set that cannot be cited: identity must be the owner's, and re-delivering
    /// one submission must cite the same ids so the store dedups instead of duplicating.
    #[test]
    fn one_record_per_answered_question_keeps_owner_ids_across_repeats() {
        let submission = accepted(json!({ "0": typed_text(), "1": "also typed by hand" }));

        let first = project_answers(WORKSPACE, &submission).records;
        assert_eq!(
            first,
            project_answers(WORKSPACE, &submission).records,
            "one submission must project identically twice"
        );
        assert_eq!(first.len(), 2);
        assert_eq!(
            first[0],
            HumanAnswerProvenance {
                schema_version: HUMAN_ANSWER_PROVENANCE_SCHEMA_VERSION,
                workspace_id: WORKSPACE.to_string(),
                session_id: SESSION.to_string(),
                submission_id: TOOL.to_string(),
                answer_id: "tool-1:0".to_string(),
                question_key: Some("question:0".to_string()),
                value: typed_text().to_string(),
                author: HumanAnswerAuthor::FormSubmission,
            }
        );
        assert_eq!(first[1].answer_id, "tool-1:1");
        assert_eq!(first[1].question_key.as_deref(), Some("question:1"));
        assert_eq!(first[1].value, "also typed by hand");
        assert_eq!(
            first[0].encode(),
            serde_json::to_value(&first[0]).expect("the contract record encodes"),
            "the persisted shape is the contract's own encoding"
        );
    }

    /// Blocks the question text or an option description leaking into the record: a record carries
    /// the human's text and the owner's identity, and no key for anything the assistant wrote.
    #[test]
    fn a_value_is_only_the_human_text_and_never_the_question_or_option_text() {
        let records = project_answers(WORKSPACE, &accepted(json!({ "0": typed_text() }))).records;
        assert_eq!(records.len(), 1);

        let encoded = records[0].encode();
        assert_eq!(
            encoded
                .as_object()
                .expect("an encoded record is an object")
                .keys()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            vec![
                "answer_id",
                "author",
                "question_key",
                "schema_version",
                "session_id",
                "submission_id",
                "value",
                "workspace_id",
            ],
            "a record carries no question, description, header or tool-result key"
        );
        assert_eq!(encoded["value"], json!(typed_text()));
        let document = encoded.to_string();
        for forbidden in ["question text 0", "Run the focused test only", "H0"] {
            assert!(
                !document.contains(forbidden),
                "the assistant's own question and option text must never reach the record"
            );
        }
    }

    /// Blocks storing a model-written option label as if the human had typed it: a value that
    /// repeats one of its own question's labels produces no record at all, single or multi-select.
    /// The same loop covers the objects that answer no registered question at all.
    #[test]
    fn an_option_only_answer_writes_no_record() {
        let cases = [
            (json!({ "0": LABEL }), 1),
            (json!({ "0": format!("  {LABEL}  ") }), 1),
            (json!({ "2": "full suite" }), 1),
            (json!({ "1": [LABEL, "full suite"] }), 2),
            (json!({}), 0),
            (json!({ "answers": { "0": "typed" } }), 0),
            (json!({ "9": "outside the form" }), 0),
        ];
        for (answers, expected_count) in cases {
            let projected = project_answers(WORKSPACE, &accepted(answers.clone()));
            assert!(
                projected.records.is_empty(),
                "{answers}: an option label is the assistant's text, so nothing is stored for it"
            );
            assert_eq!(
                projected.option_only, expected_count,
                "{answers}: every option-only value is counted for the log line"
            );
        }
    }

    /// Blocks dropping the human's own text beside a selection, and blocks writing an empty-value
    /// row for the selection: the typed answer is stored and the label is only counted.
    #[tokio::test]
    async fn a_mixed_submission_stores_only_the_typed_answer() {
        let submission = accepted(json!({
            "0": LABEL,
            "1": ["full suite", "typed by hand"],
        }));

        let projected = project_answers(WORKSPACE, &submission);
        assert_eq!(projected.option_only, 2, "both option-only values are counted");
        assert_eq!(projected.records.len(), 1);
        assert_eq!(projected.records[0].answer_id, "tool-1:1#1");
        assert_eq!(projected.records[0].value, "typed by hand");

        let (fixture, writer) = intelligent_writer().await;
        writer
            .persist(submission)
            .await
            .expect("the typed answer must still be stored");

        let stored = stored_records(&fixture).await;
        assert_eq!(stored.len(), 1, "only the typed answer reaches the store");
        assert_eq!(stored[0].value, "typed by hand");
        assert!(
            stored.iter().all(|record| !record.value.is_empty()),
            "no empty-value row may reach disk: {stored:?}"
        );
    }

    /// Blocks skipping a value because another question registered that label, and blocks folding
    /// case into the comparison: only the answer's own question's labels decide, and a
    /// case-differing value is text the human typed.
    #[test]
    fn only_the_question_own_labels_skip_its_answer() {
        let submission = accepted_with_questions(
            TOOL,
            questions_with_labels(&["focused test", "ship it"]),
            json!({ "0": "focused test", "1": "focused test" }),
        );

        let projected = project_answers(WORKSPACE, &submission);
        assert_eq!(projected.option_only, 1, "question 0 registered that label");
        assert_eq!(projected.records.len(), 1);
        assert_eq!(projected.records[0].answer_id, "tool-1:1");
        assert_eq!(
            projected.records[0].value, "focused test",
            "question 1 registered another label, so its answer is the human's own text"
        );

        for value in ["Focused Test", "FOCUSED TEST", "focused-Test"] {
            let projected = project_answers(WORKSPACE, &accepted(json!({ "0": value })));
            assert_eq!(projected.option_only, 0, "{value} is not a registered label");
            assert_eq!(projected.records.len(), 1);
            assert_eq!(
                projected.records[0].value, value,
                "the comparison is trimmed exact equality, so a case difference is typed text"
            );
        }
    }

    /// Blocks dropping or rewriting a value that matches no registered label, and blocks a
    /// non-string or blank answer becoming a record.
    #[test]
    fn a_non_label_value_is_kept_verbatim_but_a_blank_one_is_not_recorded() {
        let typed = "  ship it on friday, not before  ";
        let projected = project_answers(WORKSPACE, &accepted(json!({ "0": typed })));
        assert_eq!(projected.records.len(), 1);
        assert_eq!(projected.records[0].value, typed);

        let mixed = accepted(json!({ "0": 7, "1": "   ", "2": "kept by hand" }));
        let projected = project_answers(WORKSPACE, &mixed);
        assert_eq!(projected.records.len(), 1);
        assert_eq!(projected.records[0].answer_id, "tool-1:2");
        assert_eq!(projected.records[0].value, "kept by hand");
    }

    /// Blocks collapsing a multi-select answer into one record, and blocks a non-deterministic id:
    /// each kept element cites its own position, so skipping one never renumbers the rest.
    #[test]
    fn a_list_answer_expands_into_one_deterministic_id_per_selection() {
        let submission = accepted_with_questions(
            TOOL,
            questions_with_labels(&[LABEL]),
            json!({ "0": [LABEL, 7, "", "typed by hand"] }),
        );

        let projected = project_answers(WORKSPACE, &submission);
        assert_eq!(
            projected
                .records
                .iter()
                .map(|record| record.answer_id.as_str())
                .collect::<Vec<_>>(),
            vec!["tool-1:0#3"],
            "the label, the non-string and the blank element are skipped, and the kept one keeps \
             its own position"
        );
        assert_eq!(projected.option_only, 1);
        assert_eq!(projected.records[0].value, "typed by hand");
        assert_eq!(
            project_answers(WORKSPACE, &submission),
            projected,
            "the projection is deterministic"
        );
    }

    /// Blocks one submission writing an unbounded record set.
    #[test]
    fn one_submission_cannot_write_more_than_the_answer_cap() {
        let selections: Vec<Value> = (0..60).map(|index| json!(format!("typed {index}"))).collect();
        let submission = accepted(json!({ "0": Value::Array(selections) }));

        let records = project_answers(WORKSPACE, &submission).records;
        assert_eq!(records.len(), MAX_ANSWERS_PER_SUBMISSION);
        assert_eq!(
            records.last().expect("a bounded record set").answer_id,
            format!("tool-1:0#{}", MAX_ANSWERS_PER_SUBMISSION - 1)
        );
        assert_eq!(
            MAX_ANSWERS_PER_SUBMISSION,
            44,
            "the cap is the owner's own form bound: 4 questions x (10 options + 1 typed value)"
        );
    }

    // Writer: scope resolution, tier gate, the store's own persistence, ordering and accounting.

    /// Writes one control record as a confirmed enable would, so the tier is a stored fact.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum StoredTier {
        Off,
        Baseline,
        Intelligent,
    }

    impl StoredTier {
        /// A stable word for a tool id and a report line, so one loop can name every tier.
        fn label(self) -> &'static str {
            match self {
                Self::Off => "off",
                Self::Baseline => "baseline",
                Self::Intelligent => "intelligent",
            }
        }
    }

    struct Fixture {
        _temp: tempfile::TempDir,
        paths: PathManager,
    }

    impl Fixture {
        fn answers_dir(&self) -> PathBuf {
            self.paths.workspace_intelligence_dir().join(ANSWERS_DIRECTORY)
        }

        fn control_dir(&self) -> PathBuf {
            self.paths.workspace_intelligence_control_dir()
        }

        fn writer(&self, sessions: Arc<dyn SessionWorkspaceResolver>) -> TrustedAnswerWriter {
            TrustedAnswerWriter::with_resolver(Arc::new(self.paths.clone()), sessions)
        }

        fn bounded_writer(
            &self,
            sessions: Arc<dyn SessionWorkspaceResolver>,
            queue_cap: usize,
        ) -> TrustedAnswerWriter {
            TrustedAnswerWriter::with_limits_for_tests(
                Arc::new(self.paths.clone()),
                sessions,
                queue_cap,
            )
        }
    }

    /// One isolated user-data root with this host's anchor minted in it.
    async fn fixture(tier: StoredTier) -> Fixture {
        fixture_for(tier, WORKSPACE).await
    }

    /// The same fixture for a scope this test names, so a test can seed the workspace the Session
    /// owner itself resolved.
    async fn fixture_for(tier: StoredTier, workspace_id: &str) -> Fixture {
        let temp = tempfile::tempdir().expect("temporary root");
        let paths = PathManager::with_user_root_for_tests(temp.path().join("user"));
        let anchor = HostAnchorStore::new(WorkspaceIntelligenceHost::anchor_root_for_tests(
            &paths,
        ));
        anchor.ensure().await.expect("the fixture anchor must mint");
        // A present control record is what a confirmed enable leaves behind; the tier follows from
        // it, so no test decides a tier directly.
        let model_ref = match tier {
            StoredTier::Off => None,
            StoredTier::Baseline => Some(ControlFieldUpdate::Keep),
            StoredTier::Intelligent => Some(ControlFieldUpdate::Set("model-a".to_string())),
        };
        if let Some(model_ref) = model_ref {
            let (_, scope) = resolve_scope_handle(&paths, workspace_id)
                .await
                .expect("the fixture must resolve its own scope");
            let patch = WorkspaceIntelligenceControlPatch {
                enabled: ControlFieldUpdate::Set(true),
                model_ref,
                ..Default::default()
            };
            WorkspaceIntelligenceStore::new(
                paths.workspace_intelligence_control_dir(),
                vec![CONTROL_SCHEMA_VERSION],
            )
            .update(&scope.as_str(), ControlGenerationExpectation::Absent, patch)
            .await
            .expect("the fixture must write one control record");
        }
        Fixture {
            _temp: temp,
            paths,
        }
    }

    /// Session owner double: a fixed binding and the number of resolution attempts.
    struct MapResolver {
        workspaces: HashMap<String, String>,
        calls: AtomicUsize,
    }

    impl MapResolver {
        fn new() -> Arc<Self> {
            let mut workspaces = HashMap::new();
            workspaces.insert(SESSION.to_string(), WORKSPACE.to_string());
            Arc::new(Self {
                workspaces,
                calls: AtomicUsize::new(0),
            })
        }

        fn calls(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }
    }

    impl SessionWorkspaceResolver for MapResolver {
        fn workspace_id(&self, session_id: &str) -> Option<String> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.workspaces.get(session_id).cloned()
        }
    }

    fn resolver(shared: &Arc<MapResolver>) -> Arc<dyn SessionWorkspaceResolver> {
        Arc::clone(shared) as Arc<dyn SessionWorkspaceResolver>
    }

    /// The records the real store reads back for this scope and workspace.
    async fn stored_records(fixture: &Fixture) -> Vec<TrustedAnswerRecord> {
        stored_records_for(fixture, WORKSPACE, SESSION).await
    }

    /// The same read for a scope and Session this test names.
    async fn stored_records_for(
        fixture: &Fixture,
        workspace_id: &str,
        session_id: &str,
    ) -> Vec<TrustedAnswerRecord> {
        let (_, scope) = resolve_scope_handle(&fixture.paths, workspace_id)
            .await
            .expect("the fixture must resolve its own scope");
        let shard = read_answer_shard(
            &fixture.paths.workspace_intelligence_dir(),
            &scope.as_str(),
            workspace_id,
            session_id,
            None,
            100,
            MAX_ITEM_SEND_BYTES,
        )
        .await
        .expect("the answer store must be readable");
        shard
            .answers
            .into_iter()
            .map(|answer| answer.record)
            .collect()
    }

    /// The bytes of this fixture's one control record, so "nothing changed it" is one compare.
    fn control_bytes(fixture: &Fixture) -> Vec<u8> {
        let mut files: Vec<PathBuf> = std::fs::read_dir(fixture.control_dir())
            .expect("the control root must exist")
            .map(|entry| entry.expect("readable directory entry").path())
            .filter(|path| path.extension().and_then(|extension| extension.to_str()) == Some("json"))
            .collect();
        files.sort();
        assert_eq!(files.len(), 1, "expected exactly one control record");
        std::fs::read(&files[0]).expect("the control record must be readable")
    }

    /// The coordinator that owns the answer port in this process, so a test drives the real port
    /// instead of the mailbox behind it.
    fn answer_port() -> ConversationCoordinator {
        crate::agentic::coordination::coordinator::test_support::test_coordinator().0
    }

    /// Registers one pending question and answers it through the coordinator's own answer port.
    ///
    /// This is the production entry point a surface uses: it delegates to the process-global answer
    /// owner, which is the owner whose form the sink is told about.
    async fn answer_through_port(
        port: &ConversationCoordinator,
        tool_id: &str,
        session_id: &str,
        answers: Value,
    ) {
        let (sender, receiver) = tokio::sync::oneshot::channel();
        let registration = get_user_input_manager().register_question(
            PendingUserQuestion::new(
                tool_id,
                session_id,
                Some("turn-1".to_string()),
                None,
                registered_questions(1),
            ),
            sender,
        );
        port.submit_user_answers(openbitfun_agent_runtime::sdk::AgentUserAnswersRequest {
            tool_id: tool_id.to_string(),
            answers,
        })
        .await
        .expect("the answer must still reach the waiting tool");
        assert!(
            receiver.await.is_ok(),
            "the waiting tool must receive its answer"
        );
        drop(registration);
    }

    /// A real Session owner holding one Session bound to `workspace_id`.
    ///
    /// The Session is created through the owner itself, so the binding the sink resolves is the
    /// owner's own fact rather than a fixture's claim.
    async fn session_owner(fixture: &Fixture, workspace_path: &std::path::Path) -> Arc<SessionManager> {
        let sessions = Arc::new(SessionManager::new(
            Arc::new(SessionContextStore::new()),
            Arc::new(
                PersistenceManager::new(Arc::new(fixture.paths.clone()))
                    .expect("persistence manager"),
            ),
            SessionManagerConfig {
                max_active_sessions: 8,
                session_idle_timeout: Duration::from_secs(3600),
                auto_save_interval: Duration::from_secs(300),
                enable_persistence: false,
                prompt_cache_policy: PromptCachePolicy::default(),
            },
        ));
        sessions
            .create_session_with_id(
                Some(SESSION.to_string()),
                "Owner".to_string(),
                "Standard".to_string(),
                SessionConfig {
                    tool_presentation_mode: Default::default(),
                    workspace_path: Some(workspace_path.to_string_lossy().into_owned()),
                    ..Default::default()
                },
            )
            .await
            .expect("the owner must create the Session");
        sessions
    }

    /// The answer port and its acceptance order are process-global, so the tests that install a sink
    /// take this lock: one test's install, submissions and drain must not interleave with another's.
    static INSTALLED_SINK_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn installed_sink_lock() -> std::sync::MutexGuard<'static, ()> {
        INSTALLED_SINK_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Every `.rs` file of this crate, so a guard reads the sources a build compiles.
    fn crate_sources() -> Vec<(PathBuf, String)> {
        fn walk(dir: &std::path::Path, out: &mut Vec<(PathBuf, String)>) {
            for entry in std::fs::read_dir(dir).expect("the source root must be readable") {
                let path = entry.expect("readable directory entry").path();
                if path.is_dir() {
                    walk(&path, out);
                } else if path.extension().and_then(|extension| extension.to_str()) == Some("rs") {
                    out.push((
                        path.clone(),
                        std::fs::read_to_string(&path).expect("a source file must be readable"),
                    ));
                }
            }
        }
        let mut out = Vec::new();
        walk(&PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src"), &mut out);
        out
    }

    /// Waits, bounded, until the writer's consumer has stored `count` records.
    async fn wait_for_records(fixture: &Fixture, count: usize) -> Vec<TrustedAnswerRecord> {
        for _ in 0..400 {
            let stored = stored_records(fixture).await;
            if stored.len() >= count {
                return stored;
            }
            tokio::task::yield_now().await;
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        stored_records(fixture).await
    }

    /// An intelligent fixture with a writer bound to it and to a plain Session binding.
    async fn intelligent_writer() -> (Fixture, TrustedAnswerWriter) {
        let fixture = fixture(StoredTier::Intelligent).await;
        let writer = fixture.writer(resolver(&MapResolver::new()));
        (fixture, writer)
    }

    /// Blocks learning IO for a workspace that is not switched on - off, baseline, or no control
    /// record at all - which must also create no root.
    #[tokio::test]
    async fn a_workspace_that_is_not_intelligent_persists_nothing() {
        for tier in [StoredTier::Off, StoredTier::Baseline] {
            let fixture = fixture(tier).await;
            let sessions = MapResolver::new();
            let writer = fixture.writer(resolver(&sessions));

            let outcome = writer.persist(accepted(json!({ "0": typed_text() }))).await;
            assert_eq!(outcome, Err(AnswerWriteSkip::NotIntelligent));
            assert!(
                !fixture.answers_dir().exists(),
                "a workspace that is not switched on must not create the answer store"
            );
            assert_eq!(sessions.calls(), 1, "the scope is resolved before the gate");
        }
    }

    /// Blocks an intelligent workspace's accepted answer being dropped, and proves the consumption
    /// path reads back exactly what the writer stored.
    #[tokio::test]
    async fn an_intelligent_workspace_persists_an_answer_the_store_reads_back() {
        let (fixture, writer) = intelligent_writer().await;

        let outcome = writer
            .persist(accepted(json!({ "0": typed_text(), "1": "typed second" })))
            .await
            .expect("an intelligent workspace must store its accepted answer");
        assert_eq!((outcome.written, outcome.already_stored, outcome.rejected), (2, 0, 0));

        let stored = stored_records(&fixture).await;
        assert_eq!(stored.len(), 2);
        assert_eq!(stored[0].workspace_id, WORKSPACE);
        assert_eq!(stored[0].session_id, SESSION);
        assert_eq!(stored[0].submission_id, TOOL);
        assert_eq!(stored[0].answer_id, "tool-1:0");
        assert_eq!(stored[0].value, typed_text());
        assert_eq!(stored[1].value, "typed second");

        // The same submission delivered again cites the same ids, so the store keeps one record per
        // answer instead of storing a second one.
        let repeat = writer
            .persist(accepted(json!({ "0": typed_text(), "1": "typed second" })))
            .await
            .expect("a repeat is not an error");
        assert_eq!(repeat.written, 0);
        assert_eq!(repeat.already_stored, 2);
        assert_eq!(stored_records(&fixture).await.len(), 2);
    }

    /// Blocks an option-only or empty submission opening the store: no empty-value row marks a
    /// selected label, and an empty submission writes nothing either.
    #[tokio::test]
    async fn a_submission_with_no_recordable_answer_persists_nothing() {
        let (fixture, writer) = intelligent_writer().await;

        for answers in [
            json!({}),
            json!({ "0": LABEL }),
            json!({ "1": [LABEL, "full suite"] }),
        ] {
            assert_eq!(
                writer.persist(accepted(answers.clone())).await,
                Err(AnswerWriteSkip::NoAnswers),
                "{answers}: an option label leaves nothing to record"
            );
        }
        assert!(
            !fixture.answers_dir().exists(),
            "no recordable answer must not create the answer store's directory"
        );
    }

    /// Blocks an unwritable store taking the answer path down with it.
    #[tokio::test]
    async fn a_store_failure_is_skipped_without_panicking_or_retrying() {
        let (fixture, writer) = intelligent_writer().await;

        // A regular file where the store's own directory belongs: the store cannot create it.
        std::fs::create_dir_all(fixture.paths.workspace_intelligence_dir())
            .expect("the fixture root must exist");
        std::fs::write(fixture.answers_dir(), b"not a directory")
            .expect("the blocking file must be writable");

        let outcome = writer
            .persist(accepted(json!({ "0": typed_text() })))
            .await
            .expect("a store failure must not become a propagated error");
        assert_eq!((outcome.written, outcome.already_stored, outcome.rejected), (0, 0, 1));
        assert_eq!(outcome.refusal_code, Some(super::REJECTED_STORE));
        assert_eq!(
            std::fs::read(fixture.answers_dir()).expect("the blocking file must survive"),
            b"not a directory",
            "a failed write must not replace or remove what blocked it"
        );
    }

    /// Blocks attributing an answer to a workspace this host cannot name.
    #[tokio::test]
    async fn a_session_this_host_does_not_own_persists_nothing() {
        let (fixture, writer) = intelligent_writer().await;

        let outcome = writer
            .persist(accepted_for(
                TOOL,
                "session-unknown",
                1,
                json!({ "0": typed_text() }),
            ))
            .await;
        assert_eq!(outcome, Err(AnswerWriteSkip::UnknownSession));
        assert!(!fixture.answers_dir().exists());
    }

    /// Blocks a submission renaming the workspace, the Session or the value it is filed under, read
    /// back from the real store rather than from the projection.
    #[tokio::test]
    async fn smuggled_identity_keys_cannot_change_the_persisted_record() {
        let (fixture, writer) = intelligent_writer().await;

        writer
            .persist(accepted(json!({
                "workspace_id": "workspace-other",
                "session_id": "session-other",
                "question": "the assistant asked this",
                "tool_result": "generated",
                "0": typed_text(),
            })))
            .await
            .expect("the accepted text must still be stored");

        let stored = stored_records(&fixture).await;
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].workspace_id, WORKSPACE);
        assert_eq!(stored[0].session_id, SESSION);
        assert_eq!(stored[0].submission_id, TOOL);
        assert_eq!(stored[0].value, typed_text());
        let document = serde_json::to_string(&stored).expect("the stored records serialize");
        for smuggled in ["workspace-other", "session-other", "assistant asked", "generated"] {
            assert!(!document.contains(smuggled), "{smuggled} must never be stored");
        }
    }

    /// Blocks the writer touching the control record: recording an answer is not a control change.
    #[tokio::test]
    async fn the_writer_never_writes_the_control_record() {
        let (fixture, writer) = intelligent_writer().await;

        let before = control_bytes(&fixture);
        writer
            .persist(accepted(json!({ "0": typed_text() })))
            .await
            .expect("the accepted text must be stored");
        assert_eq!(
            control_bytes(&fixture),
            before,
            "the control record's bytes must be unchanged"
        );
    }

    /// Blocks `record` doing the work itself: the answer path must return before anything is
    /// stored.
    #[tokio::test]
    async fn record_returns_before_the_persistence_task_has_run() {
        let fixture = fixture(StoredTier::Intelligent).await;
        let sessions = MapResolver::new();
        let writer = fixture.writer(resolver(&sessions));

        writer.record(accepted_for(TOOL, SESSION, 1, json!({ "0": typed_text() })));
        assert_eq!(
            sessions.calls(),
            0,
            "record must hand the value to its consumer instead of resolving on the answer path"
        );
        assert!(
            !fixture.answers_dir().exists(),
            "record must not create the store's directory before its consumer runs"
        );

        let report = writer.drain().await;
        assert_eq!(report.submissions_written, 1);
        assert_eq!(stored_records(&fixture).await.len(), 1);
    }

    /// Blocks a programmatic submission being stored as a human answer: the writer acts only on a
    /// record the owner attested, so an unattested value is refused with one code and no storage.
    #[tokio::test]
    async fn a_programmatic_submission_writes_no_record() {
        let (fixture, writer) = intelligent_writer().await;
        // A production build cannot mint this value at all; the test-support builder is the only
        // way to state the opposite claim, so the refusal below stays reachable from a test and
        // unreachable from a caller.
        let submission = AcceptedUserAnswer::unattested_for_tests(
            SESSION.to_string(),
            TOOL.to_string(),
            Some("turn-1".to_string()),
            registered_questions(4),
            json!({ "0": typed_text() }),
            1_700_000_000_000,
            1,
        );

        writer.record(submission);

        let report = writer.drain().await;
        assert_eq!(
            report.rejected_count(REJECTED_UNATTESTED),
            1,
            "the refusal is counted under its own stable code"
        );
        assert_eq!(report.submissions_written, 0);
        assert_eq!(stored_records(&fixture).await.len(), 0);
        assert!(
            !fixture.answers_dir().exists(),
            "an unattested value never opens or creates the store"
        );
    }

    /// Blocks ordering by task scheduling: the owner linearized 1 before 2, so 2 must not be stored
    /// first even though its call arrived first.
    #[tokio::test]
    async fn answers_are_stored_in_owner_acceptance_order_not_call_order() {
        let (fixture, writer) = intelligent_writer().await;

        writer.record(accepted_for(TOOL, SESSION, 2, json!({ "0": "typed second" })));
        writer.record(accepted_for("tool-first", SESSION, 1, json!({ "0": "typed first" })));

        let report = writer.drain().await;
        assert_eq!(report.submissions_written, 2);
        assert!(
            report.void.is_empty(),
            "the owner stated both values: {:?}",
            report.void
        );
        assert_eq!(report.stalled_at, None);

        let stored = stored_records(&fixture).await;
        assert_eq!(stored.len(), 2);
        assert_eq!(
            stored[0].submission_id, "tool-first",
            "the store's own order must follow the owner's acceptance order"
        );
        assert_eq!(stored[1].submission_id, TOOL);
    }

    /// Blocks guessing a hole from a timer and blocks a stall behind one: the owner's own discard
    /// moves the watermark, and the successor is written without any wait.
    #[tokio::test]
    async fn a_discarded_value_advances_the_watermark_without_a_write_and_without_waiting() {
        let (fixture, writer) = intelligent_writer().await;

        writer.record(accepted_for(TOOL, SESSION, 1, json!({ "0": "typed first" })));
        assert_eq!(wait_for_records(&fixture, 1).await.len(), 1);

        // The owner states that value 2 can never carry a record: the statement alone moves the
        // watermark, with no timer involved.
        writer.discard(2);
        assert_eq!(writer.report().void, vec![2], "the discard alone advances");

        writer.record(accepted_for("tool-third", SESSION, 3, json!({ "0": "typed third" })));
        let report = writer.drain().await;
        assert_eq!((report.void.len(), report.submissions_written), (1, 2));
        assert_eq!(report.stalled_at, None);
        assert_eq!(report.rejected_total(), 0);

        let stored = stored_records(&fixture).await;
        assert_eq!(stored.len(), 2);
        assert_eq!(stored[1].submission_id, "tool-third");
    }

    /// Blocks a discarded value being written afterwards: once stated void, the value is spent.
    #[tokio::test]
    async fn a_record_after_the_discard_is_rejected_with_zero_write() {
        let (fixture, writer) = intelligent_writer().await;

        writer.discard(1);
        writer.record(accepted_for(TOOL, SESSION, 1, json!({ "0": "typed first" })));

        let report = writer.drain().await;
        assert_eq!(report.void, vec![1]);
        assert_eq!(report.rejected_count(REJECTED_SEQUENCE_PASSED), 1);
        assert_eq!(report.submissions_written, 0);
        assert!(
            !fixture.answers_dir().exists(),
            "a value stated void is never written"
        );
    }

    /// Blocks a value the writer already accounted for being written twice or out of order: a
    /// duplicate while it is queued, and a late acceptance for a value already passed.
    #[tokio::test]
    async fn a_sequence_the_writer_already_accounted_for_is_rejected_without_a_write() {
        let (fixture, writer) = intelligent_writer().await;

        writer.record(accepted_for(TOOL, SESSION, 1, json!({ "0": "typed first" })));
        writer.record(accepted_for("tool-other", SESSION, 1, json!({ "0": "typed again" })));
        writer.record(accepted_for("tool-second", SESSION, 2, json!({ "0": "typed second" })));
        // Let the consumer pass both values, so the watermark is past sequence 1.
        assert_eq!(wait_for_records(&fixture, 2).await.len(), 2);
        writer.record(accepted_for("tool-late", SESSION, 1, json!({ "0": "typed late" })));

        let report = writer.drain().await;
        assert_eq!(report.rejected_count(REJECTED_DUPLICATE_SEQUENCE), 1);
        assert_eq!(report.rejected_count(REJECTED_SEQUENCE_PASSED), 1);
        assert_eq!(report.submissions_written, 2);
        let stored = stored_records(&fixture).await;
        assert_eq!(stored.len(), 2, "a passed value is never written again");
        assert_eq!(stored[0].submission_id, TOOL);
        assert!(stored.iter().all(|record| record.submission_id != "tool-late"));
    }

    /// Blocks a cap rejection being a silent drop or a stall: it is counted, stepped over and never
    /// mistaken for a void.
    #[tokio::test]
    async fn a_full_queue_rejects_explicitly_without_a_write() {
        let fixture = fixture(StoredTier::Intelligent).await;
        let sessions = MapResolver::new();
        let writer = fixture.bounded_writer(resolver(&sessions), 1);

        // Queue one value, then a second before the consumer can run: the cap is one.
        writer.record(accepted_for(TOOL, SESSION, 1, json!({ "0": "typed first" })));
        writer.record(accepted_for("tool-second", SESSION, 2, json!({ "0": "typed second" })));

        let report = writer.drain().await;
        assert_eq!(report.rejected_count(REJECTED_QUEUE_FULL), 1);
        assert_eq!(report.submissions_written, 1);
        assert_eq!(report.stalled_at, None, "a refused value never stalls the writer");
        assert!(
            report.void.is_empty(),
            "a capped value is a rejection, not a void: {:?}",
            report.void
        );
        let stored = stored_records(&fixture).await;
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].submission_id, TOOL);
    }

    /// Blocks accepting work after the writer stopped, and blocks a statement the writer cannot act
    /// on: a closed writer and a caller outside any Tokio runtime are each one counted rejection.
    #[tokio::test]
    async fn a_record_the_writer_cannot_take_is_rejected_and_counted() {
        let (fixture, writer) = intelligent_writer().await;

        // The open writer, reached from a thread with no runtime: there is nothing to hand a value
        // to, so it is counted and dropped.
        let probe = writer.clone();
        std::thread::spawn(move || {
            probe.record(accepted_for(TOOL, SESSION, 1, json!({ "0": typed_text() })));
        })
        .join()
        .expect("the answer thread must not panic");
        assert_eq!(
            writer.drain().await.rejected_count(REJECTED_NO_RUNTIME),
            1
        );

        // Closed now: both port methods refuse, and a second drain reports the same closed writer
        // instead of starting a second driver.
        writer.record(accepted_for("tool-second", SESSION, 2, json!({ "0": typed_text() })));
        writer.discard(3);
        let report = writer.drain().await;
        assert_eq!(report.rejected_count(REJECTED_NO_RUNTIME), 1);
        assert_eq!(report.rejected_count(REJECTED_WRITER_CLOSED), 2);
        assert_eq!(report.submissions_written, 0);
        assert!(!fixture.answers_dir().exists(), "a closed writer writes nothing");
    }

    /// Blocks waiting for a statement that never arrives: the close reports the value it is still
    /// waiting for, writes nothing behind it and returns without a timer.
    #[tokio::test]
    async fn closing_with_an_unstated_value_reports_it_instead_of_hanging() {
        let (fixture, writer) = intelligent_writer().await;

        // Sequence 1 is never stated by the owner: no record and no discard.
        writer.record(accepted_for("tool-second", SESSION, 2, json!({ "0": typed_text() })));

        // No timer and no sleep: drain returns because the writer never waits for a statement.
        let report = writer.drain().await;
        assert_eq!((report.stalled_at, report.queued_unwritten), (Some(1), 1));
        assert_eq!(report.submissions_written, 0);
        assert!(
            report.void.is_empty(),
            "an unstated value is not void: {:?}",
            report.void
        );
        assert!(!fixture.answers_dir().exists());
    }

    /// Blocks an account that cannot tell written, void and rejected apart.
    #[tokio::test]
    async fn drain_accounts_written_void_and_rejected_with_codes() {
        let fixture = fixture(StoredTier::Intelligent).await;
        let sessions = MapResolver::new();
        let writer = fixture.bounded_writer(resolver(&sessions), 2);

        // The owner states 2 void, 1, 3, 4 and 5 are accepted, and the cap of two queues exactly
        // two of them, so both rejections are the cap.
        writer.record(accepted_for(TOOL, SESSION, 1, json!({ "0": "typed first" })));
        writer.discard(2);
        writer.record(accepted_for("tool-third", SESSION, 3, json!({ "0": "typed third" })));
        writer.record(accepted_for("tool-fourth", SESSION, 4, json!({ "0": "typed fourth" })));
        writer.record(accepted_for("tool-over", SESSION, 5, json!({ "0": "typed over" })));

        let report = writer.drain().await;
        assert_eq!(report.void, vec![2], "the stated void value is counted once");
        assert_eq!(
            report.rejected_count(REJECTED_QUEUE_FULL),
            2,
            "both capped values are counted under their own code"
        );
        assert_eq!(
            (
                report.rejected_total(),
                report.submissions_written,
                report.records_written,
                report.stalled_at
            ),
            (2, 2, 2, None)
        );
        let stored = stored_records(&fixture).await;
        assert_eq!(
            stored
                .iter()
                .map(|record| record.submission_id.as_str())
                .collect::<Vec<_>>(),
            vec![TOOL, "tool-third"],
            "the store order follows the owner's acceptance order"
        );
    }

    /// Blocks repeated identical answers being stored twice through the queue, and blocks the
    /// account losing the repeat.
    #[tokio::test]
    async fn a_repeated_identical_answer_is_stored_once_through_the_queue() {
        let (fixture, writer) = intelligent_writer().await;
        writer.record(accepted_for(TOOL, SESSION, 1, json!({ "0": typed_text() })));
        writer.record(accepted_for(TOOL, SESSION, 2, json!({ "0": typed_text() })));

        let report = writer.drain().await;
        assert_eq!((report.records_written, report.records_already_stored), (1, 1));
        assert_eq!(stored_records(&fixture).await.len(), 1);
    }

    /// Blocks a no-runtime call stalling the queue. The value can never carry a record, so the
    /// refusal must be accounted and the watermark must step over it; the old behaviour left the
    /// value unaccounted, so every later value waited behind it forever and `drain` reported a
    /// stall for a value that was in fact explicitly refused.
    #[tokio::test]
    async fn a_no_runtime_rejection_does_not_stall_the_queue() {
        let (fixture, writer) = intelligent_writer().await;

        let probe = writer.clone();
        std::thread::spawn(move || {
            probe.record(accepted_for(TOOL, SESSION, 1, json!({ "0": "typed nowhere" })));
        })
        .join()
        .expect("the answer thread must not panic");

        writer.record(accepted_for("tool-second", SESSION, 2, json!({ "0": "typed second" })));
        writer.record(accepted_for("tool-third", SESSION, 3, json!({ "0": "typed third" })));

        let report = writer.drain().await;
        assert_eq!(report.rejected_count(REJECTED_NO_RUNTIME), 1);
        assert!(
            report.void.is_empty(),
            "a refusal is not a void the owner stated: {:?}",
            report.void
        );
        assert_eq!(report.stalled_at, None, "the queue moves past the refusal");
        assert_eq!(report.submissions_written, 2);
        assert_eq!(
            stored_records(&fixture)
                .await
                .iter()
                .map(|record| record.submission_id.as_str())
                .collect::<Vec<_>>(),
            vec!["tool-second", "tool-third"],
            "the values behind the refusal are written in acceptance order"
        );
    }

    // Reader: what one scope's own answers may offer the stage, and what a read may never do.

    /// Answers stored for this scope's workspace, read back through the real store.
    async fn seeded_answers(fixture: &Fixture, session_id: &str, values: &[&str]) {
        let (_, scope) = resolve_scope_handle(&fixture.paths, WORKSPACE)
            .await
            .expect("the fixture must resolve its own scope");
        for (index, value) in values.iter().enumerate() {
            let record = TrustedAnswerRecord {
                schema_version: 1,
                workspace_id: WORKSPACE.to_string(),
                session_id: session_id.to_string(),
                submission_id: format!("tool-{index}"),
                answer_id: format!("{session_id}-answer-{index}"),
                question_key: Some(format!("question:{index}")),
                value: (*value).to_string(),
                author: TrustedAnswerAuthor::FormSubmission,
            };
            openbitfun_services_core::workspace_intelligence_rules_answers::record_answer(
                &fixture.paths.workspace_intelligence_dir(),
                &scope.as_str(),
                WORKSPACE,
                &record,
            )
            .await
            .expect("the fixture answer is stored");
        }
    }

    /// One read of this scope's own answers under a stated budget.
    async fn read_answers(
        fixture: &Fixture,
        sessions: &[&str],
        budget: AnswerReadBudget,
    ) -> AnswerReadReport {
        let (_, scope) = resolve_scope_handle(&fixture.paths, WORKSPACE)
            .await
            .expect("the fixture must resolve its own scope");
        let sessions: Vec<String> = sessions.iter().map(|id| (*id).to_string()).collect();
        read_scope_answers(&fixture.paths, &scope, WORKSPACE, &sessions, budget).await
    }

    /// The bytes of every answer document of this scope, so "a read wrote nothing" is one compare.
    fn answers_bytes(fixture: &Fixture) -> Vec<(PathBuf, Vec<u8>)> {
        let mut found: Vec<(PathBuf, Vec<u8>)> = std::fs::read_dir(fixture.answers_dir())
            .map(|entries| {
                entries
                    .map(|entry| entry.expect("readable entry").path())
                    .filter(|path| path.extension().and_then(|ext| ext.to_str()) == Some("json"))
                    .map(|path| {
                        let bytes = std::fs::read(&path).expect("the answer document reads");
                        (path, bytes)
                    })
                    .collect()
            })
            .unwrap_or_default();
        found.sort();
        found
    }

    /// Blocks a status readout that cannot see what this scope already holds: the reader reports
    /// the answers it attested and the batch counts them as available.
    #[tokio::test]
    async fn the_reader_reports_what_a_scope_can_see() {
        let fixture = fixture(StoredTier::Intelligent).await;
        seeded_answers(&fixture, SESSION, &["typed first", "typed second"]).await;

        let report = read_answers(&fixture, &[SESSION], budget()).await;
        assert_eq!(report.sessions_read, 1);
        assert_eq!(report.answers_read, 2);
        assert_eq!(report.available(), 2, "both answers are sendable now");
        assert_eq!(report.excluded(), 0);
        assert_eq!(report.deferred(), 0);
        assert_eq!(report.code(), "none");
    }

    /// Blocks an answer the store itself calls unsendable being selected: the store's own
    /// `oversize` evidence is counted as excluded and never reaches the batch.
    #[tokio::test]
    async fn an_oversize_answer_is_excluded_and_never_selected() {
        let fixture = fixture(StoredTier::Intelligent).await;
        let huge = "x".repeat(MAX_ANSWER_ITEM_BYTES);
        seeded_answers(&fixture, SESSION, &[huge.as_str()]).await;

        let report = read_answers(&fixture, &[SESSION], budget()).await;
        assert_eq!(report.answers_read, 0, "an unsendable answer is not taken");
        assert_eq!(report.answers_oversize, 1, "the store's evidence is counted");
        assert_eq!(report.available(), 0);
        assert_eq!(report.excluded(), 1);
    }

    /// Blocks a store read failure becoming a panic or a silent zero: the class is reported and
    /// nothing is written or advanced.
    #[tokio::test]
    async fn a_store_read_failure_is_reported_and_nothing_advances() {
        let fixture = fixture(StoredTier::Intelligent).await;
        seeded_answers(&fixture, SESSION, &["typed first"]).await;
        // A malformed document is exactly what a torn write leaves behind: the store refuses it
        // instead of reading it as empty.
        let document = answers_bytes(&fixture)
            .first()
            .map(|(path, _)| path.clone())
            .expect("the fixture stored one document");
        std::fs::write(&document, b"{ not a document").expect("the torn document is written");
        let before = answers_bytes(&fixture);

        let report = read_answers(&fixture, &[SESSION], budget()).await;
        assert_eq!(report.sessions_failed, 1);
        assert_ne!(report.code(), "none", "the failure class is reported");
        assert_eq!(report.answers_read, 0);
        assert_eq!(report.available(), 0);
        assert_eq!(
            answers_bytes(&fixture),
            before,
            "a read never repairs, truncates or rewrites the document it could not read"
        );
    }

    /// Blocks an answer that was filed under another workspace or session being relabelled into
    /// this scope: the record's own identity decides, and the projection refuses it.
    #[test]
    fn an_answer_from_another_workspace_or_session_is_refused() {
        let bounds = budget().learning_bounds();
        let foreign = AnswerShard {
            answers: vec![SequencedAnswer {
                submission_seq: 1,
                record: TrustedAnswerRecord {
                    schema_version: 1,
                    workspace_id: "workspace-other".to_string(),
                    session_id: SESSION.to_string(),
                    submission_id: "tool-other".to_string(),
                    answer_id: "answer-other".to_string(),
                    question_key: Some("question:0".to_string()),
                    value: "not this scope's text".to_string(),
                    author: TrustedAnswerAuthor::FormSubmission,
                },
            }],
            oversize: Vec::new(),
            max_total_bytes: MAX_ANSWER_READ_BYTES,
            next_seq: None,
            deferred: false,
        };

        let page = project_answer_page(WORKSPACE, SESSION, &foreign, &bounds);
        assert_eq!(page.answers, 1);
        assert_eq!(page.refused, 1, "the foreign workspace is refused");
        assert!(page.items.is_empty(), "a refused answer is never an item");

        // The same record filed under this scope is admitted: the refusal is about the identity,
        // not about the shape.
        let mut own = foreign.clone();
        own.answers[0].record.workspace_id = WORKSPACE.to_string();
        let page = project_answer_page(WORKSPACE, SESSION, &own, &bounds);
        assert_eq!(page.refused, 0);
        assert_eq!(page.items.len(), 1);
    }

    /// Blocks the same answer being offered twice for one read: the stable id decides, and the
    /// repeat is counted rather than selected again.
    #[tokio::test]
    async fn a_duplicate_answer_id_is_selected_once() {
        let fixture = fixture(StoredTier::Intelligent).await;
        seeded_answers(&fixture, SESSION, &["typed once"]).await;

        // The same Session named twice is the repeated read a caller can produce, and the store
        // then hands the same answer over twice.
        let report = read_answers(&fixture, &[SESSION, SESSION], budget()).await;
        assert_eq!(report.sessions_read, 2);
        assert_eq!(report.answers_read, 2, "the store answered both reads");
        assert_eq!(report.answers_deduplicated, 1, "the repeat is counted");
        assert_eq!(report.available(), 1, "one identity means one item");
        assert_eq!(report.items_duplicate, 0, "a deduplicated answer never reaches the batch");
    }

    /// Blocks a read being turned into a scan result: nothing is frozen, nothing is accepted and
    /// the stored bytes and cursors are exactly what they were.
    #[tokio::test]
    async fn a_read_is_not_a_scan() {
        let fixture = fixture(StoredTier::Intelligent).await;
        seeded_answers(&fixture, SESSION, &["typed first"]).await;
        let before = answers_bytes(&fixture);

        let report = read_answers(&fixture, &[SESSION], budget()).await;
        assert_eq!(report.available(), 1);
        assert_eq!(
            answers_bytes(&fixture),
            before,
            "a read freezes no upper bound, accepts no batch and writes no cursor"
        );

        // The structural half: the production half of this module has no name for either
        // operation, so a later change cannot quietly turn the read into a scan result.
        let source = include_str!("trusted_answers.rs");
        let (production, _tests) = source
            .split_once("#[cfg(test)]\nmod tests")
            .expect("the module keeps its tests in one block");
        for forbidden in ["freeze_answer_upper", "accept_answer_batch"] {
            assert!(
                !production.contains(forbidden),
                "the reader must not call `{forbidden}`"
            );
        }
        assert_eq!(
            production.matches("record_answer(").count(),
            1,
            "only the writer stores an answer; the reader never does"
        );
    }

    /// Blocks a budget shortfall from dropping an item: it is deferred, counted, and the next read
    /// with room still sees it.
    #[tokio::test]
    async fn a_budget_shortfall_defers_without_dropping() {
        let fixture = fixture(StoredTier::Intelligent).await;
        seeded_answers(&fixture, SESSION, &["typed first", "typed second"]).await;

        let tight = AnswerReadBudget {
            max_items_per_session: 1,
            ..budget()
        };
        let report = read_answers(&fixture, &[SESSION], tight).await;
        assert_eq!(report.available(), 1, "only one answer fits the bound");
        assert_eq!(report.answers_deferred, 1, "the Session read deferred the rest");
        assert_eq!(report.deferred(), 1);

        let roomy = read_answers(&fixture, &[SESSION], budget()).await;
        assert_eq!(
            roomy.available(),
            2,
            "the deferred answer was never dropped: a bigger read still sees it"
        );
        assert_eq!(roomy.deferred(), 0);
    }

    /// The attribute block that immediately guards the item starting at the end of `before`.
    ///
    /// Walks up from that item over blank and comment lines and returns the attribute as written.
    /// Answers `None` when the item carries no attribute: a line that opens or closes a statement
    /// or block stops the walk, so an unguarded item can never borrow an earlier item's attribute.
    fn guarding_attribute_before(before: &str) -> Option<String> {
        let mut block: Vec<&str> = Vec::new();
        for line in before.lines().rev() {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with("//") {
                continue;
            }
            block.push(trimmed);
            if trimmed.starts_with("#[") {
                block.reverse();
                return Some(block.join("\n"));
            }
            if trimmed.ends_with(';') || trimmed.ends_with('{') || trimmed.ends_with('}') {
                return None;
            }
        }
        None
    }

    /// The cfg guard that keeps the production install out of test builds, or why there is none.
    ///
    /// Checks the property, not one spelling: an attribute must guard the install and its cfg must
    /// exclude test builds. Every rejection names the text it actually found.
    fn production_install_guard(constructor: &str) -> Result<String, String> {
        let install_at = constructor
            .find("install_trusted_answer_sink")
            .ok_or_else(|| "the constructor must install the answer sink".to_string())?;
        let guard = guarding_attribute_before(&constructor[..install_at]).ok_or_else(|| {
            "the production install must be cfg-guarded; without a guard every test that builds a \
             coordinator would install a sink for the process-global answer port"
                .to_string()
        })?;
        let tokens: String = guard.split_whitespace().collect();
        if !(tokens.starts_with("#[cfg(") || tokens.starts_with("#[cfg_attr(")) {
            return Err(format!(
                "the install must be guarded by a cfg attribute, found instead: {guard}"
            ));
        }
        if !tokens.contains("not(test)") {
            return Err(format!(
                "the install's cfg must exclude test builds, so it never installs a second sink \
                 for a process-global answer port; found instead: {guard}"
            ));
        }
        Ok(guard)
    }

    /// Blocks the guard check passing on a spelling it does not really see: an unguarded install, a
    /// guard that does not exclude test builds, and the real multi-line guard are each decided on
    /// their property.
    #[test]
    fn the_guard_check_reads_the_property_not_one_spelling() {
        assert!(
            production_install_guard(
                "        let previous = 1;\n        let _ = \
                 crate::service::workspace_intelligence::trusted_answers::\
                 install_trusted_answer_sink(paths, sessions);\n"
            )
            .expect_err("an unguarded install has to be refused")
            .contains("must be cfg-guarded")
        );
        assert!(
            production_install_guard(
                "        #[cfg(all(feature = \"workspace-intelligence-host\", \
                 not(debug_assertions)))]\n        let _ = \
                 install_trusted_answer_sink(paths, sessions);\n"
            )
            .expect_err("a guard that keeps test builds has to be refused")
            .contains("must exclude test builds")
        );
        assert!(
            production_install_guard(
                "        #[cfg(feature = \"workspace-intelligence-host\")]\n        let _ = \
                 install_trusted_answer_sink(paths, sessions);\n"
            )
            .expect_err("a guard that says nothing about test builds has to be refused")
            .contains("must exclude test builds")
        );
        for accepted in [
            "        #[cfg(not(test))]\n        let _ = install_trusted_answer_sink(paths);\n",
            concat!(
                "        #[cfg(all(\n            feature = \"agent-runtime\",\n",
                "            not(test)\n        ))]\n",
                "        let _ = install_trusted_answer_sink(paths);\n",
            ),
            "        #[cfg_attr(not(test), allow(unused))]\n        let _ = \
             install_trusted_answer_sink(paths);\n",
        ] {
            assert!(
                production_install_guard(accepted).is_ok(),
                "a cfg that excludes test builds guards the install however it is spelled: \
                 {accepted}"
            );
        }
    }

    /// Blocks a second install and blocks losing the one install: the only production install in this
    /// crate is the line in the composition root's constructor, and no other file names it.
    #[test]
    fn one_production_install_at_the_coordinator_constructor() {
        let mut installers: Vec<String> = Vec::new();
        for (path, source) in crate_sources() {
            let name = path
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or_default()
                .to_string();
            let count = source.matches("install_trusted_answer_sink").count();
            if count == 0 {
                continue;
            }
            if name == "trusted_answers.rs" {
                // The install helper itself plus this module's own uses of it.
                assert!(count >= 2, "the module keeps its install helper");
                continue;
            }
            assert_eq!(
                name, "coordinator.rs",
                "{name} must not install the answer sink: the composition root is the one owner"
            );
            assert_eq!(count, 1, "the constructor installs the sink exactly once");
            let (before, constructor) = source
                .split_once("fn new_with_coordination_database_file(")
                .expect("the composition root keeps its constructor");
            let (constructor, after) = constructor
                .split_once("pub(crate) fn hook_registry(")
                .expect("the constructor is followed by the next item");
            assert!(
                !before.contains("install_trusted_answer_sink")
                    && !after.contains("install_trusted_answer_sink"),
                "the install belongs to the constructor, not to another item of this file"
            );
            assert!(
                constructor.contains("install_trusted_answer_sink"),
                "the constructor is where the sink is installed"
            );
            // The install is production-only: a test build constructs many coordinators over one
            // process-global answer port, so each test states the sink it drives instead of the
            // constructor installing one behind its back.
            let guard = production_install_guard(constructor)
                .unwrap_or_else(|why| panic!("{why}"));
            assert!(
                !guard.is_empty(),
                "the constructor's install carries a cfg guard that excludes test builds"
            );
            installers.push(name);
        }
        assert_eq!(
            installers,
            vec!["coordinator.rs".to_string()],
            "exactly one file installs the sink"
        );
    }

    /// Blocks a surface building its own writer: the module's install helper is the only place a
    /// writer is constructed, so no other item can bypass the owner, the tier gate or the store.
    #[test]
    fn the_writer_is_not_constructed_outside_this_modules_tests() {
        for (path, source) in crate_sources() {
            let name = path
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or_default();
            for built in ["TrustedAnswerWriter::with_resolver(", "TrustedAnswerWriter {"] {
                if source.contains(built) {
                    assert_eq!(
                        name, "trusted_answers.rs",
                        "{name} must not build a writer: only the install helper does"
                    );
                }
            }
        }

        let source = include_str!("trusted_answers.rs");
        let (production, _tests) = source
            .split_once("#[cfg(test)]\nmod tests")
            .expect("the module keeps its tests in one block");
        assert_eq!(
            production.matches("TrustedAnswerWriter::with_resolver(").count(),
            1,
            "the production half builds a writer in exactly one place"
        );
        let (before_install, install) = production
            .split_once("pub(crate) fn install_trusted_answer_sink(")
            .expect("the install helper is the production entry point");
        assert!(
            !before_install.contains("TrustedAnswerWriter::with_resolver("),
            "nothing before the install helper builds a writer"
        );
        assert!(
            install.contains("TrustedAnswerWriter::with_resolver("),
            "the install helper is what builds the writer"
        );
    }

    /// Blocks the install being a stub, a second writer or a scope of its own: a submission made
    /// through the real answer port is stored for an intelligent scope and for nothing else.
    #[tokio::test]
    async fn an_installed_sink_writes_only_for_an_intelligent_scope() {
        let _installed = installed_sink_lock();
        let port = answer_port();
        for tier in [
            StoredTier::Intelligent,
            StoredTier::Off,
            StoredTier::Baseline,
        ] {
            let fixture = fixture(tier).await;
            let writer = install_trusted_answer_sink(
                Arc::new(fixture.paths.clone()),
                resolver(&MapResolver::new()),
            );
            assert!(
                !fixture.answers_dir().exists(),
                "{}: installing the sink must create no storage",
                tier.label()
            );

            answer_through_port(
                &port,
                &format!("tool-{}", tier.label()),
                SESSION,
                json!({ "0": typed_text() }),
            )
            .await;

            let report = writer.drain().await;
            let stored = stored_records(&fixture).await;
            if tier == StoredTier::Intelligent {
                assert_eq!(report.submissions_written, 1, "the installed sink stored the answer");
                assert_eq!(stored.len(), 1);
                assert_eq!(stored[0].value, typed_text());
            } else {
                assert!(
                    !fixture.answers_dir().exists(),
                    "{}: an installed sink writes nothing and creates no root",
                    tier.label()
                );
                assert_eq!(report.submissions_written, 0);
                assert_eq!(
                    report.rejected_count(AnswerWriteSkip::NotIntelligent.code()),
                    1,
                    "{}: the tier gate is the writer's own, not the caller's",
                    tier.label()
                );
            }
        }
    }

    /// Blocks the install doing work: installing the sink creates no store root and changes no
    /// control record.
    #[tokio::test]
    async fn install_creates_no_storage() {
        let _installed = installed_sink_lock();
        let fixture = fixture(StoredTier::Intelligent).await;
        let before = control_bytes(&fixture);

        let _writer = install_trusted_answer_sink(
            Arc::new(fixture.paths.clone()),
            resolver(&MapResolver::new()),
        );

        assert!(
            !fixture.answers_dir().exists(),
            "the install must not create the answer store"
        );
        assert_eq!(
            control_bytes(&fixture),
            before,
            "the install must not touch the control record"
        );
    }

    /// Blocks a second install losing answers: the sink replaced by a later install continues from
    /// the owner's own point, so the next submission is stored once and only once.
    #[tokio::test]
    async fn installation_is_idempotent() {
        let _installed = installed_sink_lock();
        let port = answer_port();
        let fixture = fixture(StoredTier::Intelligent).await;
        let sessions = resolver(&MapResolver::new());

        let replaced = install_trusted_answer_sink(Arc::new(fixture.paths.clone()), sessions.clone());
        let installed = install_trusted_answer_sink(Arc::new(fixture.paths.clone()), sessions);

        answer_through_port(&port, "tool-once", SESSION, json!({ "0": typed_text() })).await;

        let report = installed.drain().await;
        assert_eq!(
            report.submissions_written, 1,
            "the sink the port holds receives the submission once"
        );
        assert_eq!(report.stalled_at, None, "the second sink starts at the owner's own point");
        assert_eq!(
            stored_records(&fixture).await.len(),
            1,
            "one submission stores one record, never one per install"
        );
        assert_eq!(
            replaced.drain().await.submissions_written,
            0,
            "the replaced sink is not fed twice"
        );
    }

    /// Blocks a sink whose workspace comes from anywhere but this host's Session owner: the owner's
    /// own binding decides, and a Session it does not hold writes nothing.
    #[tokio::test]
    async fn an_installed_sink_is_bound_to_this_hosts_session_owner() {
        let _installed = installed_sink_lock();
        let port = answer_port();
        // The workspace record and the Session are the owners' own facts; the fixture seeds the
        // control record for the workspace the owner resolved, not for a name this test invented.
        let workspace_dir = tempfile::tempdir().expect("workspace root");
        let workspace = crate::service::workspace::legacy_compat::register_local_fixture_blocking(
            workspace_dir.path(),
        );
        let fixture = fixture_for(StoredTier::Intelligent, &workspace.id).await;
        let sessions = session_owner(&fixture, workspace_dir.path()).await;
        assert_eq!(
            sessions
                .session_workspace_binding(SESSION)
                .and_then(|binding| binding.workspace_id),
            Some(workspace.id.clone()),
            "the owner itself must bind the Session to that workspace"
        );

        let writer = install_trusted_answer_sink(
            Arc::new(fixture.paths.clone()),
            Arc::clone(&sessions) as Arc<dyn SessionWorkspaceResolver>,
        );

        answer_through_port(&port, "tool-owned", SESSION, json!({ "0": typed_text() })).await;
        answer_through_port(
            &port,
            "tool-unowned",
            "session-this-host-does-not-hold",
            json!({ "0": "typed elsewhere" }),
        )
        .await;

        let report = writer.drain().await;
        assert_eq!(
            report.submissions_written, 1,
            "the owner bound one of the two Sessions"
        );
        assert_eq!(
            report.rejected_count(AnswerWriteSkip::UnknownSession.code()),
            1,
            "the Session the owner does not hold is refused"
        );
        let stored = stored_records_for(&fixture, &workspace.id, SESSION).await;
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].workspace_id, workspace.id);
        assert_eq!(stored[0].session_id, SESSION);
        assert_eq!(stored[0].value, typed_text());
    }

    /// Blocks the seam being unusable: the installed sink drives the real answer port end to end
    /// and the writer's own account sees the accepted submission.
    #[tokio::test]
    async fn the_installed_seam_reaches_the_writer_through_the_answer_port() {
        let _installed = installed_sink_lock();
        let fixture = fixture(StoredTier::Intelligent).await;
        let sessions = resolver(&MapResolver::new());
        let writer = install_trusted_answer_sink(Arc::new(fixture.paths.clone()), sessions);
        assert!(
            !fixture.answers_dir().exists(),
            "installing the seam must create no storage"
        );

        let (sender, receiver) = tokio::sync::oneshot::channel();
        let registration = get_user_input_manager().register_question(
            PendingUserQuestion::new(
                "seam-tool",
                SESSION,
                Some("turn-1".to_string()),
                None,
                registered_questions(1),
            ),
            sender,
        );
        get_user_input_manager()
            .send_answer("seam-tool", json!({ "0": typed_text() }))
            .expect("the answer must still be delivered to the waiting tool");
        assert!(receiver.await.is_ok());
        drop(registration);

        assert_eq!(writer.drain().await.submissions_written, 1);
        let stored = stored_records(&fixture).await;
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].value, typed_text());
    }
}
