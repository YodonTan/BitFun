//! Portable contracts for user-question tool handlers.

use log::{debug, info, warn};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, Weak};
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::sync::{oneshot, watch};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct QuestionOption {
    pub label: String,
    pub description: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Question {
    pub question: String,
    pub header: String,
    pub options: Vec<QuestionOption>,
    #[serde(rename = "multiSelect", default)]
    pub multi_select: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AskUserQuestionInput {
    pub questions: Vec<Question>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserQuestionToolResult {
    pub data: Value,
    pub result_for_assistant: String,
}

#[derive(Debug, Clone)]
pub struct UserInputResponse {
    pub answers: Value,
}

/// One blocking user-question interaction owned by the running Agent Runtime.
///
/// This is process-local live state, not persisted Session history. Product
/// surfaces use it to re-attach after an event gap without restarting or
/// cancelling the Dialog Turn that is waiting for the answer.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PendingUserQuestion {
    pub tool_id: String,
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dialog_turn_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_round_id: Option<String>,
    pub questions: Value,
    pub registered_at_ms: u64,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub interaction_started: bool,
}

impl PendingUserQuestion {
    pub fn new(
        tool_id: impl Into<String>,
        session_id: impl Into<String>,
        dialog_turn_id: Option<String>,
        model_round_id: Option<String>,
        questions: Value,
    ) -> Self {
        Self {
            tool_id: tool_id.into(),
            session_id: session_id.into(),
            dialog_turn_id,
            model_round_id,
            questions,
            interaction_started: false,
            registered_at_ms: current_time_ms(),
        }
    }
}

/// A coherent, monotonic view of the user-question mailbox for one Session.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PendingUserQuestionSnapshot {
    pub revision: u64,
    #[serde(default)]
    pub questions: Vec<PendingUserQuestion>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum UserInputSendError {
    #[error("Waiting channel not found: {tool_id}")]
    MissingChannel { tool_id: String },
    #[error("Channel closed, cannot send answer: {tool_id}")]
    ChannelClosed { tool_id: String },
}

/// Evidence that one human answer to an AI question was accepted by the question owner.
pub struct AcceptedUserAnswer {
    /// Session that owned the pending form, never the caller's value.
    pub session_id: String,
    /// The owner's stable id for this question interaction.
    pub tool_id: String,
    pub dialog_turn_id: Option<String>,
    /// The registered question payload (options, headers) as the owner holds it.
    pub questions: Value,
    /// Exactly what the submission carried.
    pub answers: Value,
    pub accepted_at_ms: u64,
    /// Monotonic position of this acceptance in the owner's own acceptance order.
    ///
    /// Assigned under the same lock that removes the pending form, so two acceptances get
    /// distinct, strictly increasing values in the order the owner linearized them, and a
    /// downstream writer can order its work by this value instead of by task scheduling.
    ///
    /// Values start at 1. An answer that records nothing spends no value, so those paths state
    /// nothing. Every value that is spent is followed by exactly one notification on the same
    /// port: either `record` for the delivered answer or [`TrustedAnswerSink::discard`] when the
    /// waiting tool was gone. The writer therefore never has to guess and never needs a timer. A
    /// spent value that is neither recorded nor discarded can only mean this process died in
    /// between, which is a recorded defect rather than a case a writer must time out.
    pub acceptance_sequence: u64,
    /// The question owner's own observation that its pending form was consumed by this answer.
    ///
    /// Private on purpose, and the whole reason it is a fact of the type rather than of the caller:
    /// only this crate's owner can construct a value, so no transport, adapter or writer can state
    /// the claim for itself. A local human submission and a Peer-forwarded one are equal by
    /// decision and both carry it; a programmatic submission that never consumed a form cannot mint
    /// it at all. A reader outside this crate reads it through
    /// [`AcceptedUserAnswer::is_attested`].
    attested: bool,
}

impl AcceptedUserAnswer {
    /// Owner-derived evidence for one consumed form: the only attested construction in this tree.
    ///
    /// # The contract a caller must satisfy
    ///
    /// The one fact this constructor may encode is: *the asking owner consumed its own pending
    /// ask-user form for this session*. Everything else a caller does follows from that.
    ///
    /// - The caller must already hold the accepted pending question - the owner's own state for a
    ///   form it registered and is about to resolve, such as [`PendingUserQuestion`] - and it must
    ///   pass the response the human actually chose or typed, exactly as submitted.
    /// - It must not be reachable from a generic API, SDK, protocol or service entry point: a
    ///   programmatic caller has no form of its own to consume, so it has no fact to state.
    /// - It must not derive the response from a tool result, a question body, a default or any
    ///   automatically produced answer. Those are what a form *asks*; they are never what a human
    ///   answered.
    /// - It must not be called for a session it did not itself have pending.
    ///
    /// The claim is uniform across transports: a local submission and a Peer-forwarded one are
    /// equal by decision, so the transport is not part of the fact and nothing here reads one. A
    /// submission that never consumed a form has no owner observation at all, and therefore no
    /// record - it does not get to state the opposite claim either.
    ///
    /// The owner calls this after it removed the pending form it registered and handed the answer
    /// to the waiting tool - that is the entire claim. Identity and question payload come from the
    /// removed form, never from the submission, and the answers value is carried exactly as
    /// submitted.
    pub(crate) fn attested_form_submission(
        session_id: impl Into<String>,
        tool_id: impl Into<String>,
        dialog_turn_id: Option<String>,
        questions: Value,
        answers: Value,
        accepted_at_ms: u64,
        acceptance_sequence: u64,
    ) -> Self {
        Self {
            session_id: session_id.into(),
            tool_id: tool_id.into(),
            dialog_turn_id,
            questions,
            answers,
            accepted_at_ms,
            acceptance_sequence,
            attested: true,
        }
    }

    /// Whether the owner observed its own pending form consumed by this answer.
    ///
    /// The one read-only way to state the fact outside this crate.
    pub fn is_attested(&self) -> bool {
        self.attested
    }

    /// The same shape for a downstream in-process test, stating the owner's observation.
    ///
    /// Compiled only for a build that enables this crate's `test-support` feature, which no product
    /// assembly selects: a test outside this crate has no owner to observe a form for it.
    #[cfg(feature = "test-support")]
    pub fn attested_for_tests(
        session_id: impl Into<String>,
        tool_id: impl Into<String>,
        dialog_turn_id: Option<String>,
        questions: Value,
        answers: Value,
        accepted_at_ms: u64,
        acceptance_sequence: u64,
    ) -> Self {
        Self::attested_form_submission(
            session_id,
            tool_id,
            dialog_turn_id,
            questions,
            answers,
            accepted_at_ms,
            acceptance_sequence,
        )
    }

    /// The same shape for a downstream in-process test, stating that no form was consumed.
    ///
    /// This is the only construction in the tree that states the opposite claim, and it is compiled
    /// only for `test-support`: a production build cannot mint an unattested value at all, which is
    /// what makes "the writer refuses an unattested value" reachable from a test and unreachable
    /// from a caller.
    #[cfg(feature = "test-support")]
    pub fn unattested_for_tests(
        session_id: impl Into<String>,
        tool_id: impl Into<String>,
        dialog_turn_id: Option<String>,
        questions: Value,
        answers: Value,
        accepted_at_ms: u64,
        acceptance_sequence: u64,
    ) -> Self {
        Self {
            session_id: session_id.into(),
            tool_id: tool_id.into(),
            dialog_turn_id,
            questions,
            answers,
            accepted_at_ms,
            acceptance_sequence,
            attested: false,
        }
    }
}

/// Port for the durable record of accepted human answers.
///
/// The question owner calls [`TrustedAnswerSink::record`] once, synchronously, after the waiting
/// tool has received its answer, and never while holding the mailbox lock. `record` therefore
/// cannot be a source of I/O back-pressure on the answer path: an implementation hands the value
/// to its own writer.
pub trait TrustedAnswerSink: Send + Sync {
    fn record(&self, accepted: AcceptedUserAnswer);

    /// States that the acceptance value `acceptance_sequence` will never carry a record.
    ///
    /// The owner calls this exactly once for a value it already spent when the answer could not
    /// be delivered (the waiting tool disappeared between removal and delivery). A writer must
    /// advance past the value instead of inventing a timer or waiting for a record that cannot
    /// come. Called synchronously, after the mailbox lock is released, like `record`.
    fn discard(&self, acceptance_sequence: u64);
}

pub const USER_INPUT_PARENT_CONTEXT_KEY: &str = "user_input_parent_controller";

/// Trusted execution lineage, not model-supplied question parameters.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UserQuestionController {
    pub session_id: String,
    pub dialog_turn_id: Option<String>,
}

struct PendingUserInput {
    sender: oneshot::Sender<UserInputResponse>,
    question: Option<PendingUserQuestion>,
    controllers: Vec<UserQuestionController>,
    registration_sequence: u64,
    interaction_started: watch::Sender<bool>,
}

impl PendingUserInput {
    fn controlled_by(&self, session_id: &str) -> bool {
        self.question
            .as_ref()
            .is_some_and(|question| question.session_id == session_id)
            || self
                .controllers
                .iter()
                .any(|controller| controller.session_id == session_id)
    }
}

struct UserInputState {
    pending: HashMap<String, PendingUserInput>,
    next_registration_sequence: u64,
    next_acceptance_sequence: u64,
    revision: u64,
    changes: watch::Sender<u64>,
    trusted_answer_sink: Option<Arc<dyn TrustedAnswerSink>>,
}

impl Default for UserInputState {
    fn default() -> Self {
        Self {
            pending: HashMap::new(),
            next_registration_sequence: 0,
            next_acceptance_sequence: 0,
            revision: 0,
            changes: watch::channel(0).0,
            trusted_answer_sink: None,
        }
    }
}
impl UserInputState {
    fn bump_revision(&mut self) {
        self.revision = self.revision.saturating_add(1);
        self.changes.send_replace(self.revision);
    }
}

/// Drop guard tying a pending mailbox record to the Tool future that waits on
/// it. Cancelling a Dialog Turn drops the future and therefore removes the
/// request instead of leaving an unanswerable stale interaction behind.
#[must_use = "keep the registration alive while awaiting the user response"]
pub struct UserInputRegistration {
    state: Weak<Mutex<UserInputState>>,
    tool_id: String,
    registration_sequence: u64,
    interaction_started: watch::Receiver<bool>,
}

impl UserInputRegistration {
    /// Atomically arbitrate timeout against the first interaction or answer.
    fn expire_if_unstarted(&self) -> bool {
        let Some(state) = self.state.upgrade() else {
            return false;
        };
        let mut state = lock_user_input_state(&state);
        let can_expire = state.pending.get(&self.tool_id).is_some_and(|pending| {
            pending.registration_sequence == self.registration_sequence
                && !*pending.interaction_started.borrow()
        });
        if can_expire {
            state.pending.remove(&self.tool_id);
            state.bump_revision();
        }
        can_expire
    }
}

pub enum UserQuestionWaitOutcome {
    Answered(UserInputResponse),
    Cancelled,
    TimedOut,
}

/// The deadline only applies while unattended. Interaction permanently removes
/// the deadline for this question; submitting and cancelling keep their meaning.
pub async fn wait_for_user_question_response(
    registration: &UserInputRegistration,
    response: oneshot::Receiver<UserInputResponse>,
    unattended_timeout: impl Into<Option<std::time::Duration>>,
) -> UserQuestionWaitOutcome {
    let deadline = unattended_timeout
        .into()
        .map(|timeout| tokio::time::Instant::now() + timeout);
    wait_for_user_question_response_until(registration, response, deadline).await
}

/// Uses the deadline captured when the question was registered, including event delivery time.
pub async fn wait_for_user_question_response_until(
    registration: &UserInputRegistration,
    mut response: oneshot::Receiver<UserInputResponse>,
    deadline: Option<tokio::time::Instant>,
) -> UserQuestionWaitOutcome {
    let mut activity = registration.interaction_started.clone();
    let result = tokio::select! {
        biased;
        result = &mut response => result,
        _ = async { let _ = activity.wait_for(|started| *started).await; } => response.await,
        _ = async { match deadline { Some(deadline) => tokio::time::sleep_until(deadline).await, None => std::future::pending::<()>().await } } => {
            if registration.expire_if_unstarted() {
                return UserQuestionWaitOutcome::TimedOut;
            }
            response.await
        }
    };
    match result {
        Ok(answer) => UserQuestionWaitOutcome::Answered(answer),
        Err(_) => UserQuestionWaitOutcome::Cancelled,
    }
}

impl Drop for UserInputRegistration {
    fn drop(&mut self) {
        let Some(state) = self.state.upgrade() else {
            return;
        };
        let mut state = lock_user_input_state(&state);
        let belongs_to_registration = state
            .pending
            .get(&self.tool_id)
            .is_some_and(|pending| pending.registration_sequence == self.registration_sequence);
        if belongs_to_registration {
            state.pending.remove(&self.tool_id);
            state.bump_revision();
            debug!(
                "Removed dropped user-input registration: tool_id={}",
                self.tool_id
            );
        }
    }
}

#[derive(Clone)]
pub struct UserInputManager {
    state: Arc<Mutex<UserInputState>>,
}

impl Default for UserInputManager {
    fn default() -> Self {
        Self::new()
    }
}

impl UserInputManager {
    pub fn new() -> Self {
        Self {
            state: Arc::new(Mutex::new(UserInputState::default())),
        }
    }

    /// Install the port that receives one record per accepted human answer.
    ///
    /// The sink is optional: until an owner installs one, accepted answers are not recorded and
    /// the answer path behaves exactly as before.
    ///
    /// Answers the last acceptance value the owner has spent, read in the same critical section as
    /// the swap. A sink installed over an earlier one therefore knows where the owner's own order
    /// continues: the values up to that point were spent while the earlier sink (or none) was
    /// installed, and every later value is spent with this one.
    pub fn set_trusted_answer_sink(&self, sink: Arc<dyn TrustedAnswerSink>) -> u64 {
        let mut state = lock_user_input_state(&self.state);
        state.trusted_answer_sink = Some(sink);
        state.next_acceptance_sequence
    }

    /// Coalesced invalidation of the live question mailbox. Consumers read
    /// pending_question_counts plus their previous session set to also publish
    /// removals; no tool payload or bounded queue sits on the execution path.
    pub fn subscribe_changes(&self) -> watch::Receiver<u64> {
        lock_user_input_state(&self.state).changes.subscribe()
    }

    pub fn register_channel(&self, tool_id: String, sender: oneshot::Sender<UserInputResponse>) {
        debug!("Registered waiting channel: tool_id={}", tool_id);
        self.insert_pending(tool_id, sender, None, Vec::new());
    }

    /// Register a replayable user question and return the lifetime guard for
    /// the Tool future that owns it.
    pub fn register_question(
        &self,
        question: PendingUserQuestion,
        sender: oneshot::Sender<UserInputResponse>,
    ) -> UserInputRegistration {
        self.register_question_with_controllers(question, sender, Vec::new())
    }

    pub fn register_question_with_controllers(
        &self,
        question: PendingUserQuestion,
        sender: oneshot::Sender<UserInputResponse>,
        controllers: Vec<UserQuestionController>,
    ) -> UserInputRegistration {
        let tool_id = question.tool_id.clone();
        debug!(
            "Registered pending user question: tool_id={}, session_id={}",
            tool_id, question.session_id
        );
        let (registration_sequence, interaction_started) =
            self.insert_pending(tool_id.clone(), sender, Some(question), controllers);
        UserInputRegistration {
            state: Arc::downgrade(&self.state),
            tool_id,
            registration_sequence,
            interaction_started,
        }
    }

    fn insert_pending(
        &self,
        tool_id: String,
        sender: oneshot::Sender<UserInputResponse>,
        question: Option<PendingUserQuestion>,
        controllers: Vec<UserQuestionController>,
    ) -> (u64, watch::Receiver<bool>) {
        let (interaction_started, activity) = watch::channel(false);
        let mut state = lock_user_input_state(&self.state);
        let registration_sequence = state.next_registration_sequence;
        state.next_registration_sequence = state.next_registration_sequence.saturating_add(1);
        state.pending.insert(
            tool_id,
            PendingUserInput {
                sender,
                question,
                controllers,
                registration_sequence,
                interaction_started,
            },
        );
        state.bump_revision();
        (registration_sequence, activity)
    }

    /// Session-scoped, idempotent acknowledgement; never consumes an answer.
    pub fn start_interaction(
        &self,
        session_id: &str,
        tool_id: &str,
    ) -> Result<(), UserInputSendError> {
        let mut state = lock_user_input_state(&self.state);
        let pending = state
            .pending
            .get_mut(tool_id)
            .filter(|pending| pending.controlled_by(session_id))
            .ok_or_else(|| UserInputSendError::MissingChannel {
                tool_id: tool_id.to_string(),
            })?;
        if !*pending.interaction_started.borrow() {
            pending.interaction_started.send_replace(true);
            if let Some(question) = pending.question.as_mut() {
                question.interaction_started = true;
                if let Some(payload) = question.questions.as_object_mut() {
                    payload.insert("responseDeadlineMs".into(), Value::Null);
                }
            }
            state.bump_revision();
        }
        Ok(())
    }

    pub fn send_answer(&self, tool_id: &str, answers: Value) -> Result<(), UserInputSendError> {
        info!("Sending user answer: tool_id={}", tool_id);

        // The acceptance is linearized here: removal of the form, the revision bump and the
        // acceptance value all happen in this one critical section, so two acceptances are
        // ordered by the owner and never by task scheduling. Only an answer that will actually
        // be notified spends a value, and every spent value is stated again below, either as a
        // record or as a discard.
        let (pending, sink, acceptance_sequence) = {
            let mut state = lock_user_input_state(&self.state);
            let pending = state.pending.remove(tool_id);
            if pending.is_some() {
                state.bump_revision();
            }
            let sink = state.trusted_answer_sink.clone();
            let notify = sink.is_some()
                && pending
                    .as_ref()
                    .is_some_and(|pending| pending.question.is_some())
                && answers.is_object();
            let acceptance_sequence = notify.then(|| {
                state.next_acceptance_sequence =
                    state.next_acceptance_sequence.saturating_add(1);
                state.next_acceptance_sequence
            });
            (pending, sink, acceptance_sequence)
        };
        if let Some(pending) = pending {
            // Built from the removed owner form and the untouched submission, before the answers
            // value moves into the response the waiting tool receives.
            let accepted = acceptance_sequence.and_then(|sequence| {
                accepted_user_answer(pending.question.as_ref(), &answers, sequence)
            });
            let response = UserInputResponse { answers };
            if pending.sender.send(response).is_err() {
                // The waiting tool disappeared between removal and delivery, so this spent value
                // can never carry a record. The owner states that here, after the mailbox lock is
                // released, and returns exactly the error it returned before.
                if let (Some(sink), Some(acceptance_sequence)) = (sink, acceptance_sequence) {
                    sink.discard(acceptance_sequence);
                }
                return Err(UserInputSendError::ChannelClosed {
                    tool_id: tool_id.to_string(),
                });
            }
            debug!("Answer sent: tool_id={}", tool_id);
            // The tool already owns its answer, and the mailbox lock is released, so recording
            // here cannot change the outcome of this submission or block the answer path.
            if let (Some(sink), Some(accepted)) = (sink, accepted) {
                sink.record(accepted);
            }
            Ok(())
        } else {
            let error = UserInputSendError::MissingChannel {
                tool_id: tool_id.to_string(),
            };
            warn!("{}", error);
            Err(error)
        }
    }

    pub fn cancel_for_session(
        &self,
        session_id: &str,
        tool_id: &str,
    ) -> Result<(), UserInputSendError> {
        let mut state = lock_user_input_state(&self.state);
        if !state
            .pending
            .get(tool_id)
            .is_some_and(|pending| pending.controlled_by(session_id))
        {
            return Err(UserInputSendError::MissingChannel {
                tool_id: tool_id.to_string(),
            });
        }
        state.pending.remove(tool_id);
        state.bump_revision();
        Ok(())
    }

    pub fn cancel(&self, tool_id: &str) -> bool {
        let removed = {
            let mut state = lock_user_input_state(&self.state);
            let removed = state.pending.remove(tool_id).is_some();
            if removed {
                state.bump_revision();
            }
            removed
        };
        if removed {
            debug!("Cancelled waiting: tool_id={}", tool_id);
            true
        } else {
            false
        }
    }

    pub fn has_pending(&self, tool_id: &str) -> bool {
        lock_user_input_state(&self.state)
            .pending
            .contains_key(tool_id)
    }

    pub fn pending_tool_ids(&self) -> Vec<String> {
        let state = lock_user_input_state(&self.state);
        let mut pending = state
            .pending
            .iter()
            .map(|(tool_id, entry)| (entry.registration_sequence, tool_id.clone()))
            .collect::<Vec<_>>();
        pending.sort_by_key(|(sequence, _)| *sequence);
        pending.into_iter().map(|(_, tool_id)| tool_id).collect()
    }

    /// Compact batch read for navigation; do not clone question/tool payloads.
    pub fn pending_question_counts(&self) -> HashMap<String, usize> {
        let state = lock_user_input_state(&self.state);
        let mut counts = HashMap::new();
        for pending in state.pending.values() {
            if let Some(question) = &pending.question {
                let mut sessions = std::collections::HashSet::from([question.session_id.clone()]);
                sessions.extend(
                    pending
                        .controllers
                        .iter()
                        .map(|controller| controller.session_id.clone()),
                );
                for session_id in sessions {
                    *counts.entry(session_id).or_default() += 1;
                }
            }
        }
        counts
    }

    pub fn pending_question_snapshot(&self, session_id: &str) -> PendingUserQuestionSnapshot {
        let state = lock_user_input_state(&self.state);
        let mut questions = state
            .pending
            .values()
            .filter_map(|pending| {
                if !pending.controlled_by(session_id) {
                    return None;
                }
                pending.question.clone().map(|mut question| {
                    if question.questions.get("responseDeadlineMs").is_some() {
                        question.questions["responseHostNowMs"] = json!(SystemTime::now()
                            .duration_since(UNIX_EPOCH)
                            .unwrap_or_default()
                            .as_millis()
                            as u64);
                    }
                    if question.session_id != session_id {
                        if let Some(controller) = pending
                            .controllers
                            .iter()
                            .find(|controller| controller.session_id == session_id)
                        {
                            question.session_id = controller.session_id.clone();
                            question.dialog_turn_id = controller.dialog_turn_id.clone();
                            question.model_round_id = None;
                        }
                    }
                    (pending.registration_sequence, question)
                })
            })
            .collect::<Vec<_>>();
        questions.sort_by_key(|(sequence, _)| *sequence);
        PendingUserQuestionSnapshot {
            revision: state.revision,
            questions: questions
                .into_iter()
                .map(|(_, question)| question)
                .collect(),
        }
    }
}

fn lock_user_input_state(state: &Mutex<UserInputState>) -> MutexGuard<'_, UserInputState> {
    state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn current_time_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(u64::MAX as u128) as u64
}

/// Owner-derived evidence for one accepted answer.
///
/// Identity and question payload come from the removed pending form; the answers value is carried
/// through exactly as submitted. A bare waiting channel has no form and an answer without
/// per-question keys is not a form submission, so both produce no evidence. This is the one place
/// the owner's own acceptance mints an attested value, through
/// [`AcceptedUserAnswer::attested_form_submission`], and nothing else in this crate constructs one.
fn accepted_user_answer(
    question: Option<&PendingUserQuestion>,
    answers: &Value,
    acceptance_sequence: u64,
) -> Option<AcceptedUserAnswer> {
    let question = question?;
    if !answers.is_object() {
        return None;
    }
    Some(AcceptedUserAnswer::attested_form_submission(
        question.session_id.clone(),
        question.tool_id.clone(),
        question.dialog_turn_id.clone(),
        question.questions.clone(),
        answers.clone(),
        current_time_ms(),
        acceptance_sequence,
    ))
}

pub static USER_INPUT_MANAGER: LazyLock<UserInputManager> = LazyLock::new(|| {
    debug!("Initializing global user input manager");
    UserInputManager::new()
});

pub fn get_user_input_manager() -> &'static UserInputManager {
    &USER_INPUT_MANAGER
}

pub const USER_INPUT_AVAILABLE_CONTEXT_KEY: &str = "user_input_available";
/// Internal ToolUseContext key carrying the model round that owns a question.
pub const USER_INPUT_MODEL_ROUND_CONTEXT_KEY: &str = "user_input_model_round_id";

pub fn ask_user_question_available_for_acp_transport(acp_transport: Option<&Value>) -> bool {
    !acp_transport.is_some_and(|value| value == "true" || value == &json!(true))
}

pub fn ask_user_question_available_in_context(
    acp_transport: Option<&Value>,
    user_input_available: Option<&Value>,
) -> bool {
    ask_user_question_available_for_acp_transport(acp_transport)
        && !user_input_available.is_some_and(|value| value == "false" || value == &json!(false))
}

pub fn validate_ask_user_question_input(input: &AskUserQuestionInput) -> Result<(), String> {
    if input.questions.is_empty() {
        return Err("At least one question is required".to_string());
    }
    if input.questions.len() > 4 {
        return Err("Maximum 4 questions allowed".to_string());
    }

    for (q_idx, question) in input.questions.iter().enumerate() {
        let q_num = q_idx + 1;

        if question.question.trim().is_empty() {
            return Err(format!("Question {} text is required", q_num));
        }

        if question.header.trim().is_empty() {
            return Err(format!("Question {} header is required", q_num));
        }
        if question.header.chars().count() > 20 {
            return Err(format!(
                "Question {} header must be less than 20 characters",
                q_num
            ));
        }

        if question.options.len() < 2 || question.options.len() > 10 {
            return Err(format!("Question {} must have 2-10 options", q_num));
        }

        for (opt_idx, opt) in question.options.iter().enumerate() {
            if opt.label.trim().is_empty() {
                return Err(format!(
                    "Question {} option {} label is required",
                    q_num,
                    opt_idx + 1
                ));
            }
            if opt.description.trim().is_empty() {
                return Err(format!(
                    "Question {} option {} description is required",
                    q_num,
                    opt_idx + 1
                ));
            }
        }
    }

    Ok(())
}

pub fn build_answered_user_question_result(
    input: &AskUserQuestionInput,
    answers: Value,
) -> UserQuestionToolResult {
    let result_for_assistant = format_result_for_assistant(&input.questions, &answers);
    let questions_summary: Vec<Value> = input
        .questions
        .iter()
        .map(|question| {
            json!({
                "question": question.question,
                "header": question.header
            })
        })
        .collect();

    UserQuestionToolResult {
        data: json!({
            "questions": questions_summary,
            "answers": answers,
            "status": "answered"
        }),
        result_for_assistant,
    }
}

pub fn build_cancelled_user_question_result(
    input: &AskUserQuestionInput,
) -> UserQuestionToolResult {
    UserQuestionToolResult {
        data: json!({
            "questions_count": input.questions.len(),
            "status": "cancelled"
        }),
        result_for_assistant: "User input request was cancelled.".to_string(),
    }
}

pub fn build_timed_out_user_question_result(
    input: &AskUserQuestionInput,
) -> UserQuestionToolResult {
    UserQuestionToolResult {
        data: json!({
            "questions_count": input.questions.len(),
            "status": "timeout"
        }),
        result_for_assistant: "The user did not respond before the timeout. Skip the questions and continue execution.".to_string(),
    }
}

fn format_result_for_assistant(questions: &[Question], answers: &Value) -> String {
    let answers_obj = answers
        .as_object()
        .or_else(|| answers.get("answers").and_then(|v| v.as_object()));

    if let Some(answers_map) = answers_obj {
        let mut result_lines = vec!["User has answered your questions:".to_string()];

        for (idx, question) in questions.iter().enumerate() {
            let idx_str = idx.to_string();
            let answer_text = if let Some(answer_value) = answers_map.get(&idx_str) {
                if let Some(arr) = answer_value.as_array() {
                    arr.iter()
                        .filter_map(|v| v.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                } else if let Some(s) = answer_value.as_str() {
                    s.to_string()
                } else {
                    "N/A".to_string()
                }
            } else {
                "N/A".to_string()
            };

            result_lines.push(format!(
                "- {} ({}): \"{}\"",
                question.question, question.header, answer_text
            ));
        }

        result_lines.push("\nYou can now continue with the user's answers in mind.".to_string());
        result_lines.join("\n")
    } else {
        "User has answered your questions (no valid answers received).".to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::{
        AcceptedUserAnswer, PendingUserQuestion, TrustedAnswerSink, UserInputManager,
        UserInputResponse, UserInputSendError,
    };
    use serde_json::{json, Value};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    #[tokio::test]
    async fn mailbox_watch_coalesces_without_losing_sessions_and_notifies_removal() {
        let manager = UserInputManager::new();
        let mut changes = manager.subscribe_changes();
        let (sender_a, receiver_a) = tokio::sync::oneshot::channel();
        let (sender_b, _receiver_b) = tokio::sync::oneshot::channel();
        let a = manager.register_question(
            PendingUserQuestion::new("a", "session-a", None, None, json!({"questions":[]})),
            sender_a,
        );
        let b = manager.register_question(
            PendingUserQuestion::new("b", "session-b", None, None, json!({"questions":[]})),
            sender_b,
        );
        changes.changed().await.unwrap();
        let revision = *changes.borrow_and_update();
        let sessions = manager.pending_question_counts();
        assert_eq!(sessions.len(), 2);
        assert_eq!(sessions.get("session-a"), Some(&1));
        assert_eq!(sessions.get("session-b"), Some(&1));
        manager.send_answer("a", json!({"0":"yes"})).unwrap();
        assert_eq!(receiver_a.await.unwrap().answers, json!({"0":"yes"}));
        drop(b);
        changes.changed().await.unwrap();
        assert!(*changes.borrow_and_update() > revision);
        assert!(manager.pending_question_counts().is_empty());
        drop(a);
    }

    #[tokio::test]
    async fn user_input_manager_delivers_answer_and_clears_channel() {
        let manager = UserInputManager::new();
        let (sender, receiver) = tokio::sync::oneshot::channel::<UserInputResponse>();

        manager.register_channel("tool-1".to_string(), sender);
        assert!(manager.has_pending("tool-1"));
        manager
            .send_answer("tool-1", json!({ "0": "yes" }))
            .expect("answer should be sent");

        let response = receiver.await.expect("receiver should get answer");
        assert_eq!(response.answers, json!({ "0": "yes" }));
        assert!(!manager.has_pending("tool-1"));
    }

    #[tokio::test]
    async fn user_input_manager_cancel_closes_receiver() {
        let manager = UserInputManager::new();
        let (sender, receiver) = tokio::sync::oneshot::channel::<UserInputResponse>();

        manager.register_channel("tool-1".to_string(), sender);

        assert!(manager.cancel("tool-1"));
        assert!(receiver.await.is_err());
        assert!(!manager.cancel("tool-1"));
    }

    #[tokio::test]
    async fn user_input_manager_distinguishes_missing_and_closed_channels() {
        let manager = UserInputManager::new();
        let missing = manager
            .send_answer("missing-tool", json!({ "0": "yes" }))
            .expect_err("missing channel");
        assert_eq!(
            missing,
            UserInputSendError::MissingChannel {
                tool_id: "missing-tool".to_string(),
            }
        );

        let (sender, receiver) = tokio::sync::oneshot::channel::<UserInputResponse>();
        manager.register_channel("closed-tool".to_string(), sender);
        drop(receiver);
        let closed = manager
            .send_answer("closed-tool", json!({ "0": "yes" }))
            .expect_err("closed channel");
        assert_eq!(
            closed,
            UserInputSendError::ChannelClosed {
                tool_id: "closed-tool".to_string(),
            }
        );
    }

    #[test]
    fn user_input_manager_reports_pending_tool_ids() {
        let manager = UserInputManager::new();
        let (sender, _receiver) = tokio::sync::oneshot::channel::<UserInputResponse>();

        manager.register_channel("tool-1".to_string(), sender);

        assert_eq!(manager.pending_tool_ids(), vec!["tool-1".to_string()]);
    }

    #[tokio::test]
    async fn pending_question_snapshot_survives_event_gaps_until_answered() {
        let manager = UserInputManager::new();
        let (sender, receiver) = tokio::sync::oneshot::channel::<UserInputResponse>();
        let question = PendingUserQuestion::new(
            "tool-1",
            "session-1",
            Some("turn-1".to_string()),
            Some("round-1".to_string()),
            json!({"questions": [{"question": "Continue?"}]}),
        );
        let registration = manager.register_question(question.clone(), sender);

        let pending = manager.pending_question_snapshot("session-1");
        assert_eq!(pending.questions, vec![question]);
        assert!(pending.revision > 0);
        assert_eq!(manager.pending_question_counts().get("session-1"), Some(&1));

        manager
            .send_answer("tool-1", json!({"0": "yes"}))
            .expect("answer should be sent");
        assert_eq!(
            receiver.await.expect("receiver should get answer").answers,
            json!({"0": "yes"})
        );
        assert!(manager
            .pending_question_snapshot("session-1")
            .questions
            .is_empty());
        assert!(manager.pending_question_counts().is_empty());
        drop(registration);
    }

    #[test]
    fn dropping_question_registration_cleans_up_cancelled_turn_state() {
        let manager = UserInputManager::new();
        let (sender, _receiver) = tokio::sync::oneshot::channel::<UserInputResponse>();
        let registration = manager.register_question(
            PendingUserQuestion::new(
                "tool-1",
                "session-1",
                Some("turn-1".to_string()),
                Some("round-1".to_string()),
                json!({"questions": []}),
            ),
            sender,
        );
        let registered_revision = manager.pending_question_snapshot("session-1").revision;

        drop(registration);

        let after_drop = manager.pending_question_snapshot("session-1");
        assert!(after_drop.questions.is_empty());
        assert!(after_drop.revision > registered_revision);
    }
    fn unattended_question(
        manager: &UserInputManager,
    ) -> (
        super::UserInputRegistration,
        tokio::sync::oneshot::Receiver<UserInputResponse>,
    ) {
        let (sender, receiver) = tokio::sync::oneshot::channel();
        let registration = manager.register_question(
            PendingUserQuestion::new("tool", "session", None, None, json!({"questions": []})),
            sender,
        );
        (registration, receiver)
    }

    #[tokio::test]
    async fn unlimited_wait_accepts_answer_without_interaction() {
        let manager = UserInputManager::new();
        let (registration, receiver) = unattended_question(&manager);
        let wait = super::wait_for_user_question_response(&registration, receiver, None);
        tokio::pin!(wait);
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(20), &mut wait)
                .await
                .is_err()
        );
        manager.send_answer("tool", json!({"0":"yes"})).unwrap();
        assert!(matches!(
            wait.await,
            super::UserQuestionWaitOutcome::Answered(_)
        ));
    }

    #[tokio::test]
    async fn elapsed_delivery_time_does_not_restart_the_timeout() {
        let manager = UserInputManager::new();
        let (registration, receiver) = unattended_question(&manager);
        let deadline = tokio::time::Instant::now() - std::time::Duration::from_secs(1);
        let result = tokio::time::timeout(
            std::time::Duration::from_millis(100),
            super::wait_for_user_question_response_until(&registration, receiver, Some(deadline)),
        )
        .await
        .expect("an elapsed deadline must expire immediately");
        assert!(matches!(result, super::UserQuestionWaitOutcome::TimedOut));
        assert!(!manager.has_pending("tool"));
    }

    #[tokio::test]
    async fn first_interaction_removes_timeout_and_remains_replayable_until_answered() {
        let manager = UserInputManager::new();
        let (registration, receiver) = unattended_question(&manager);
        let wait = super::wait_for_user_question_response(
            &registration,
            receiver,
            std::time::Duration::from_millis(10),
        );
        tokio::pin!(wait);
        // Poll the wait before activity, so both the timer and activity receiver are live.
        std::future::poll_fn(|cx| {
            assert!(std::future::Future::poll(wait.as_mut(), cx).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
        manager.start_interaction("session", "tool").unwrap();
        let active = manager.pending_question_snapshot("session");
        assert!(active.questions[0].interaction_started);
        manager.start_interaction("session", "tool").unwrap();
        assert_eq!(
            manager.pending_question_snapshot("session").revision,
            active.revision
        );
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(30), &mut wait)
                .await
                .is_err()
        );
        assert!(manager.has_pending("tool"));
        manager.send_answer("tool", json!({"0":"yes"})).unwrap();
        assert!(matches!(
            wait.await,
            super::UserQuestionWaitOutcome::Answered(_)
        ));
    }

    #[tokio::test]
    async fn no_interaction_expires_and_late_or_cross_session_activity_cannot_revive_it() {
        let manager = UserInputManager::new();
        let (registration, receiver) = unattended_question(&manager);
        assert!(manager.start_interaction("other-session", "tool").is_err());
        let outcome = super::wait_for_user_question_response(
            &registration,
            receiver,
            std::time::Duration::from_millis(1),
        )
        .await;
        assert!(matches!(outcome, super::UserQuestionWaitOutcome::TimedOut));
        assert!(!manager.has_pending("tool"));
        assert!(manager.start_interaction("session", "tool").is_err());
    }

    #[tokio::test]
    async fn delegated_question_controllers_share_activity_and_project_replay_to_their_turn() {
        let manager = UserInputManager::new();
        let (sender, receiver) = tokio::sync::oneshot::channel();
        let registration = manager.register_question_with_controllers(
            PendingUserQuestion::new(
                "delegated-tool",
                "child",
                Some("child-turn".into()),
                Some("child-round".into()),
                json!({}),
            ),
            sender,
            vec![super::UserQuestionController {
                session_id: "root".into(),
                dialog_turn_id: Some("root-turn".into()),
            }],
        );
        assert!(manager
            .start_interaction("unrelated", "delegated-tool")
            .is_err());
        manager.start_interaction("root", "delegated-tool").unwrap();
        let root = manager.pending_question_snapshot("root");
        assert_eq!(root.questions[0].session_id, "root");
        assert_eq!(
            root.questions[0].dialog_turn_id.as_deref(),
            Some("root-turn")
        );
        assert!(root.questions[0].model_round_id.is_none());
        assert!(root.questions[0].interaction_started);
        let child = manager.pending_question_snapshot("child");
        assert_eq!(
            child.questions[0].model_round_id.as_deref(),
            Some("child-round")
        );
        assert!(child.questions[0].interaction_started);
        assert!(manager
            .pending_question_snapshot("unrelated")
            .questions
            .is_empty());
        assert_eq!(manager.pending_question_counts().get("root"), Some(&1));
        assert!(manager
            .cancel_for_session("unrelated", "delegated-tool")
            .is_err());
        manager
            .cancel_for_session("root", "delegated-tool")
            .unwrap();
        assert!(matches!(
            super::wait_for_user_question_response(
                &registration,
                receiver,
                std::time::Duration::from_secs(30)
            )
            .await,
            super::UserQuestionWaitOutcome::Cancelled
        ));
        assert!(manager
            .pending_question_snapshot("child")
            .questions
            .is_empty());
    }

    #[tokio::test]
    async fn scoped_cancellation_rejects_other_sessions_and_settles_after_interaction() {
        let manager = UserInputManager::new();
        let (registration, receiver) = unattended_question(&manager);
        manager.start_interaction("session", "tool").unwrap();
        assert!(manager.cancel_for_session("other", "tool").is_err());
        assert!(manager.has_pending("tool"));
        manager.cancel_for_session("session", "tool").unwrap();
        assert!(matches!(
            super::wait_for_user_question_response(
                &registration,
                receiver,
                std::time::Duration::from_secs(30)
            )
            .await,
            super::UserQuestionWaitOutcome::Cancelled
        ));
        assert!(!manager.has_pending("tool"));
    }

    #[tokio::test]
    async fn cancellation_still_settles_an_interacted_question() {
        let manager = UserInputManager::new();
        let (registration, receiver) = unattended_question(&manager);
        manager.start_interaction("session", "tool").unwrap();
        manager.cancel("tool");
        assert!(matches!(
            super::wait_for_user_question_response(
                &registration,
                receiver,
                std::time::Duration::from_secs(30)
            )
            .await,
            super::UserQuestionWaitOutcome::Cancelled
        ));
    }

    #[test]
    fn timeout_and_activity_are_atomically_arbitrated_and_legacy_snapshots_default_to_unstarted() {
        let manager = UserInputManager::new();
        let (registration, _receiver) = unattended_question(&manager);
        manager.start_interaction("session", "tool").unwrap();
        assert!(!registration.expire_if_unstarted());
        let mut value =
            serde_json::to_value(&manager.pending_question_snapshot("session").questions[0])
                .unwrap();
        value.as_object_mut().unwrap().remove("interactionStarted");
        let legacy: PendingUserQuestion = serde_json::from_value(value.clone()).unwrap();
        assert!(!legacy.interaction_started);
        assert_eq!(serde_json::to_value(legacy).unwrap(), value);
    }

    // Trusted-answer sink: the question owner's only evidence that a human answered its form.
    // Every test below reads the persisted record the sink would persist, never the in-memory
    // request, so a wrong owner fact cannot be masked by the caller's payload.

    /// Registered form payload used as the owner's question state in these tests.
    fn registered_form_questions() -> Value {
        json!({
            "questions": [{
                "question": "Which command should run first?",
                "header": "Order",
                "options": [
                    {"label": "focused test", "description": "Run the focused test"},
                    {"label": "full suite", "description": "Run everything"},
                ],
            }],
        })
    }

    fn registered_form(
        manager: &UserInputManager,
        tool_id: &str,
        session_id: &str,
    ) -> (
        super::UserInputRegistration,
        tokio::sync::oneshot::Receiver<UserInputResponse>,
    ) {
        let (sender, receiver) = tokio::sync::oneshot::channel();
        let registration = manager.register_question(
            PendingUserQuestion::new(
                tool_id,
                session_id,
                Some("turn-1".to_string()),
                Some("round-1".to_string()),
                registered_form_questions(),
            ),
            sender,
        );
        (registration, receiver)
    }

    /// Sink that keeps every owner notification so a test can read the persisted record and the
    /// values the owner stated will never carry one.
    struct RecordingSink {
        accepted: Mutex<Vec<AcceptedUserAnswer>>,
        discarded: Mutex<Vec<u64>>,
        notified: Mutex<Vec<u64>>,
    }

    impl RecordingSink {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                accepted: Mutex::new(Vec::new()),
                discarded: Mutex::new(Vec::new()),
                notified: Mutex::new(Vec::new()),
            })
        }

        fn count(&self) -> usize {
            self.accepted.lock().expect("sink lock").len()
        }

        fn with<R>(&self, read: impl FnOnce(&[AcceptedUserAnswer]) -> R) -> R {
            read(&self.accepted.lock().expect("sink lock"))
        }

        /// Values the owner stated will never carry a record, in notification order.
        fn discarded(&self) -> Vec<u64> {
            self.discarded.lock().expect("discarded lock").clone()
        }

        /// Every spent value the owner stated, whether it carried a record or was discarded.
        fn notified(&self) -> Vec<u64> {
            self.notified.lock().expect("notified lock").clone()
        }
    }

    impl TrustedAnswerSink for RecordingSink {
        fn record(&self, accepted: AcceptedUserAnswer) {
            self.notified
                .lock()
                .expect("notified lock")
                .push(accepted.acceptance_sequence);
            self.accepted.lock().expect("sink lock").push(accepted);
        }

        fn discard(&self, acceptance_sequence: u64) {
            self.notified
                .lock()
                .expect("notified lock")
                .push(acceptance_sequence);
            self.discarded
                .lock()
                .expect("discarded lock")
                .push(acceptance_sequence);
        }
    }

    /// Blocks a record whose identity or question payload is taken from the caller's answers
    /// value instead of the removed pending form.
    #[tokio::test]
    async fn trusted_sink_receives_owner_identity_and_untouched_answers() {
        let manager = UserInputManager::new();
        let sink = RecordingSink::new();
        manager.set_trusted_answer_sink(sink.clone());
        let (registration, receiver) = registered_form(&manager, "tool-1", "session-1");

        let answers = json!({"0": ["focused test"], "1": "typed text"});
        manager
            .send_answer("tool-1", answers.clone())
            .expect("answer should be sent");
        assert_eq!(receiver.await.expect("answer delivered").answers, answers);

        sink.with(|records| {
            assert_eq!(records.len(), 1);
            let record = &records[0];
            assert_eq!(record.session_id, "session-1");
            assert_eq!(record.tool_id, "tool-1");
            assert_eq!(record.dialog_turn_id.as_deref(), Some("turn-1"));
            assert_eq!(
                record.answers, answers,
                "the answers value is recorded exactly as submitted"
            );
            assert_eq!(
                record.questions, registered_form_questions(),
                "the question payload is the registered owner state"
            );
            assert!(record.accepted_at_ms > 0);
        });
        drop(registration);
    }

    /// Blocks the answer record standing for a transport, origin or caller claim: the flag is the
    /// owner's own observation that the form it registered was consumed by a submission.
    #[tokio::test]
    async fn an_owner_observed_form_submission_is_attested() {
        let manager = UserInputManager::new();
        let sink = RecordingSink::new();
        manager.set_trusted_answer_sink(sink.clone());
        let (registration, receiver) = registered_form(&manager, "tool-1", "session-1");

        manager
            .send_answer("tool-1", json!({"0": ["focused test"], "1": "typed text"}))
            .expect("answer should be sent");
        receiver.await.expect("answer delivered");

        sink.with(|records| {
            assert_eq!(records.len(), 1);
            assert!(
                records[0].is_attested(),
                "the owner removed its own pending form for this answer, so it attests it"
            );
        });
        drop(registration);
    }

    /// Blocks the claim becoming a field anybody can state: attestation is a type fact of this
    /// crate's owner, so the flag is private, one constructor in this tree states it true, and the
    /// only other construction is the test-support builder a downstream test needs to state the
    /// opposite - which no production build compiles.
    #[test]
    fn attestation_is_minted_only_by_the_owner_and_only_tested_otherwise() {
        let source = include_str!("user_questions.rs");
        let production = source.split("#[cfg(test)]").next().unwrap();

        assert!(
            production.contains("\n    attested: bool,"),
            "the flag is a private field: no caller can set it"
        );
        assert!(
            !production.contains("pub attested"),
            "a public field would let any caller claim an owner observation"
        );
        assert!(
            production.contains("pub struct AcceptedUserAnswer"),
            "the record itself stays public, so readers outside this crate can hold it"
        );
        assert_eq!(
            production.matches("attested: true").count(),
            1,
            "one construction states the owner's observation"
        );
        assert_eq!(
            production.matches("attested: false").count(),
            1,
            "the only other construction is the test-support builder"
        );
        assert_eq!(
            production.matches("AcceptedUserAnswer {").count(),
            2,
            "exactly two struct literals exist: the owner's and the test-only one"
        );
        assert!(
            production.contains("pub(crate) fn attested_form_submission("),
            "the owner's constructor is crate-visible only"
        );
        assert!(
            production.contains("pub fn is_attested(&self) -> bool"),
            "a reader outside this crate has one way to read the fact"
        );
        assert!(
            production.contains("pub fn attested_for_tests(")
                && production.contains("pub fn unattested_for_tests("),
            "downstream tests state either claim through the test-support builders"
        );
        let test_only = production
            .split("#[cfg(feature = \"test-support\")]")
            .skip(1)
            .collect::<Vec<_>>()
            .join("");
        for builder in ["attested_for_tests", "unattested_for_tests"] {
            assert!(
                test_only.contains(&format!("pub fn {builder}(")),
                "{builder} is compiled only for a build that enables test-support"
            );
        }
        assert!(
            production.contains("AcceptedUserAnswer::attested_form_submission("),
            "the owner's own acceptance path is what mints it"
        );
    }

    /// Blocks a caller outside this module minting an attested record.
    ///
    /// The pin above reads this file only, so a new question surface, an IPC path or a test-only
    /// helper left enabled in another module could mint attested records and still pass every gate.
    /// This one walks the whole crate: every *call* of the constructor must sit in this file, in a
    /// function that either is the owner's own acceptance path or is compiled only for
    /// `test-support`.
    ///
    /// Both directions are asserted: a call in another module fails the pin, and a tree where the
    /// walker sees nothing fails it too - a broken walk must not read as "nothing to report".
    #[test]
    fn no_module_outside_the_owner_mints_an_attested_answer() {
        let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut files = Vec::new();
        visit_rust_sources(&src, &mut files);
        assert!(
            files.len() >= 20,
            "the walker visited {} files under {}: a broken walk must fail, not pass",
            files.len(),
            src.display()
        );

        let mut sites = Vec::new();
        for path in &files {
            let text = std::fs::read_to_string(path).expect("one crate source reads");
            let relative = path
                .strip_prefix(&src)
                .expect("the walk starts at src")
                .to_string_lossy()
                .replace('\\', "/");
            for (line, enclosing) in attested_constructor_calls(&text) {
                sites.push((relative.clone(), line + 1, enclosing));
            }
        }
        assert!(
            sites
                .iter()
                .any(|(_, _, enclosing)| enclosing
                    .as_ref()
                    .is_some_and(|(name, _)| name == "accepted_user_answer")),
            "no owner call site was found: the pin would be vacuous, got {sites:?}"
        );

        let mut offenders = Vec::new();
        for (file, line, enclosing) in &sites {
            let (name, test_only) = enclosing
                .clone()
                .unwrap_or_else(|| ("<module scope>".to_owned(), false));
            if *file != "user_questions.rs" || !(name == "accepted_user_answer" || test_only) {
                offenders.push(format!("{file}:{line}:{name}"));
            }
        }
        assert!(
            offenders.is_empty(),
            "only the owner's acceptance path may mint an attested record, got {offenders:?}"
        );
    }

    /// Every `.rs` file under one directory, recursively.
    fn visit_rust_sources(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
        for entry in std::fs::read_dir(dir).expect("the crate's src tree reads") {
            let path = entry.expect("one directory entry reads").path();
            if path.is_dir() {
                visit_rust_sources(&path, out);
            } else if path.extension().is_some_and(|extension| extension == "rs") {
                out.push(path);
            }
        }
    }

    /// Every call of `attested_form_submission` in one source, with its enclosing function.
    ///
    /// A call is an occurrence in code that is neither the definition, a comment, nor a string
    /// literal - the source-scan assertions of this very module quote the name, and quoting it is
    /// not calling it.
    fn attested_constructor_calls(source: &str) -> Vec<(usize, Option<(String, bool)>)> {
        const NAME: &str = "attested_form_submission";
        let lines: Vec<&str> = source.lines().collect();
        let mut calls = Vec::new();
        for (index, line) in lines.iter().enumerate() {
            if line.trim_start().starts_with("//") {
                continue;
            }
            let mut from = 0;
            while let Some(found) = line[from..].find(NAME) {
                let at = from + found;
                from = at + NAME.len();
                // Inside a string literal: the assertion text of a source scan, not a call.
                if line[..at].matches('"').count() % 2 == 1 {
                    continue;
                }
                // The definition itself.
                if line[..at].trim_end().ends_with("fn") {
                    continue;
                }
                calls.push((index, enclosing_function(&lines, index)));
            }
        }
        calls
    }

    /// The function one line sits in - its name and whether it is `test-support` only.
    fn enclosing_function(lines: &[&str], upto: usize) -> Option<(String, bool)> {
        for index in (0..upto).rev() {
            if let Some(name) = declared_function_name(lines[index].trim_start()) {
                return Some((name.to_owned(), test_support_gated(lines, index)));
            }
        }
        None
    }

    /// Whether the declaration on one line is compiled only for this crate's `test-support`.
    ///
    /// The attribute sits directly above the declaration, possibly under doc lines, so the walk
    /// stops at the first line that is neither an attribute nor a doc comment.
    fn test_support_gated(lines: &[&str], declaration: usize) -> bool {
        let mut index = declaration;
        while index > 0 {
            index -= 1;
            let trimmed = lines[index].trim_start();
            if trimmed.starts_with("#[") {
                if trimmed.contains("cfg(feature = \"test-support\")") {
                    return true;
                }
                continue;
            }
            if trimmed.starts_with("///") || trimmed.starts_with("#![") {
                continue;
            }
            break;
        }
        false
    }

    /// The name a function declaration line introduces, if it is one.
    fn declared_function_name(trimmed: &str) -> Option<&str> {
        let rest = [
            "pub(crate) async fn ",
            "pub(crate) fn ",
            "pub(super) fn ",
            "pub async fn ",
            "pub fn ",
            "async fn ",
            "fn ",
        ]
        .iter()
        .find_map(|prefix| trimmed.strip_prefix(prefix))?;
        let name = rest
            .split(|character: char| !(character.is_alphanumeric() || character == '_'))
            .next()
            .unwrap_or_default();
        (!name.is_empty()).then_some(name)
    }

    /// Blocks a caller that smuggles identity or question keys inside the answers value and so
    /// rewrites the attested identity of its own submission.
    #[tokio::test]
    async fn smuggled_identity_keys_inside_answers_do_not_change_the_record() {
        let manager = UserInputManager::new();
        let sink = RecordingSink::new();
        manager.set_trusted_answer_sink(sink.clone());
        let (registration, receiver) = registered_form(&manager, "tool-1", "session-1");

        let smuggled = json!({
            "session_id": "smuggled-session",
            "tool_id": "smuggled-tool",
            "dialog_turn_id": "smuggled-turn",
            "question": "the assistant asked this",
            "questions": [{"header": "smuggled"}],
            "answers": "smuggled",
            "0": ["focused test"],
        });
        manager
            .send_answer("tool-1", smuggled.clone())
            .expect("answer should be sent");
        assert_eq!(receiver.await.expect("answer delivered").answers, smuggled);

        sink.with(|records| {
            assert_eq!(records.len(), 1);
            let record = &records[0];
            assert_eq!(record.session_id, "session-1");
            assert_eq!(record.tool_id, "tool-1");
            assert_eq!(record.dialog_turn_id.as_deref(), Some("turn-1"));
            assert_eq!(
                record.questions, registered_form_questions(),
                "the question payload never comes from the caller's answers"
            );
            assert_eq!(
                record.answers, smuggled,
                "smuggled keys are passed through untouched but never read as identity"
            );
        });
        drop(registration);
    }

    /// Blocks attesting a bare waiting channel as a human answer: there is no form and no question.
    #[tokio::test]
    async fn channel_registration_without_a_form_records_nothing() {
        let manager = UserInputManager::new();
        let sink = RecordingSink::new();
        manager.set_trusted_answer_sink(sink.clone());
        let (sender, receiver) = tokio::sync::oneshot::channel::<UserInputResponse>();
        manager.register_channel("tool-1".to_string(), sender);

        manager
            .send_answer("tool-1", json!({"0": "yes"}))
            .expect("channel answer should be sent");
        assert_eq!(
            receiver.await.expect("answer delivered").answers,
            json!({"0": "yes"})
        );
        assert_eq!(sink.count(), 0);
    }

    /// Blocks a second record for one interaction and blocks changing the answer's return value.
    #[tokio::test]
    async fn repeat_submission_records_exactly_once() {
        let manager = UserInputManager::new();
        let sink = RecordingSink::new();
        manager.set_trusted_answer_sink(sink.clone());
        let (registration, receiver) = registered_form(&manager, "tool-1", "session-1");

        manager
            .send_answer("tool-1", json!({"0": "focused test"}))
            .expect("first answer should be sent");
        assert_eq!(receiver.await.expect("answer delivered").answers["0"], json!("focused test"));
        let repeat = manager
            .send_answer("tool-1", json!({"0": "full suite"}))
            .expect_err("the pending entry is gone");
        assert_eq!(
            repeat,
            UserInputSendError::MissingChannel {
                tool_id: "tool-1".to_string(),
            }
        );
        assert_eq!(sink.count(), 1);
        drop(registration);
    }

    /// Blocks attesting an answer the waiting tool never received.
    #[tokio::test]
    async fn closed_channel_records_nothing() {
        let manager = UserInputManager::new();
        let sink = RecordingSink::new();
        manager.set_trusted_answer_sink(sink.clone());
        let (registration, receiver) = registered_form(&manager, "tool-1", "session-1");
        drop(receiver);

        let error = manager
            .send_answer("tool-1", json!({"0": "focused test"}))
            .expect_err("the waiting tool is gone");
        assert_eq!(
            error,
            UserInputSendError::ChannelClosed {
                tool_id: "tool-1".to_string(),
            }
        );
        assert_eq!(sink.count(), 0);
        drop(registration);
    }

    /// Blocks attesting an interaction that was cancelled, dropped, or timed out instead of
    /// answered.
    #[tokio::test]
    async fn cancel_timeout_and_dropped_registration_record_nothing() {
        let manager = UserInputManager::new();
        let sink = RecordingSink::new();
        manager.set_trusted_answer_sink(sink.clone());

        let (_cancelled, _cancelled_receiver) =
            registered_form(&manager, "tool-cancel", "session-1");
        assert!(manager.cancel("tool-cancel"));
        assert!(manager
            .send_answer("tool-cancel", json!({"0": "focused test"}))
            .is_err());

        let (_scoped, _scoped_receiver) =
            registered_form(&manager, "tool-scoped", "session-1");
        manager
            .cancel_for_session("session-1", "tool-scoped")
            .expect("session owns the question");
        assert!(manager
            .send_answer("tool-scoped", json!({"0": "focused test"}))
            .is_err());

        let (dropped, _dropped_receiver) = registered_form(&manager, "tool-dropped", "session-1");
        drop(dropped);
        assert!(manager
            .send_answer("tool-dropped", json!({"0": "focused test"}))
            .is_err());

        let (timed_out, timed_out_receiver) =
            registered_form(&manager, "tool-timeout", "session-1");
        assert!(matches!(
            super::wait_for_user_question_response(
                &timed_out,
                timed_out_receiver,
                Duration::from_millis(1)
            )
            .await,
            super::UserQuestionWaitOutcome::TimedOut
        ));
        assert!(manager
            .send_answer("tool-timeout", json!({"0": "focused test"}))
            .is_err());

        assert_eq!(sink.count(), 0);
    }

    /// Blocks a record for an answer value that carries no per-question keys.
    #[tokio::test]
    async fn non_object_answers_record_nothing() {
        let manager = UserInputManager::new();
        let sink = RecordingSink::new();
        manager.set_trusted_answer_sink(sink.clone());
        let (registration, receiver) = registered_form(&manager, "tool-1", "session-1");

        manager
            .send_answer("tool-1", json!("just text"))
            .expect("the answer is still delivered");
        assert_eq!(
            receiver.await.expect("answer delivered").answers,
            json!("just text")
        );
        assert_eq!(sink.count(), 0);
        drop(registration);
    }

    /// Blocks any sink requirement leaking into the answer path: with no sink installed the
    /// manager behaves exactly as before.
    #[tokio::test]
    async fn answering_without_an_installed_sink_keeps_the_existing_behaviour() {
        let manager = UserInputManager::new();
        let (registration, receiver) = registered_form(&manager, "tool-1", "session-1");

        manager
            .send_answer("tool-1", json!({"0": "focused test"}))
            .expect("answer should be sent without a sink");
        assert_eq!(
            receiver.await.expect("answer delivered").answers,
            json!({"0": "focused test"})
        );
        assert!(!manager.has_pending("tool-1"));
        drop(registration);
    }

    /// Sink probe that inspects the waiting channel while it is being notified.
    struct DeliveryProbeSink {
        receiver: Mutex<Option<tokio::sync::oneshot::Receiver<UserInputResponse>>>,
        delivered_before_record: AtomicBool,
        observed: Mutex<Option<Value>>,
    }

    impl TrustedAnswerSink for DeliveryProbeSink {
        fn record(&self, _accepted: AcceptedUserAnswer) {
            let received = self
                .receiver
                .lock()
                .expect("probe receiver")
                .take()
                .map(|mut receiver| receiver.try_recv());
            if let Some(Ok(response)) = received {
                self.delivered_before_record.store(true, Ordering::SeqCst);
                *self.observed.lock().expect("probe observed") = Some(response.answers);
            }
        }

        fn discard(&self, _acceptance_sequence: u64) {
            // This probe only observes a delivered answer; a discarded value never reaches it.
        }
    }

    /// Blocks notifying the sink before the response reaches the waiting tool: the tool has
    /// always already received its answer when the record is produced.
    #[tokio::test]
    async fn the_sink_runs_only_after_the_response_reached_the_waiting_tool() {
        let manager = UserInputManager::new();
        let sink = Arc::new(DeliveryProbeSink {
            receiver: Mutex::new(None),
            delivered_before_record: AtomicBool::new(false),
            observed: Mutex::new(None),
        });
        let (registration, receiver) = registered_form(&manager, "tool-1", "session-1");
        *sink.receiver.lock().expect("probe receiver") = Some(receiver);
        manager.set_trusted_answer_sink(sink.clone());

        manager
            .send_answer("tool-1", json!({"0": "focused test"}))
            .expect("answer should be sent");

        assert!(
            sink.delivered_before_record.load(Ordering::SeqCst),
            "the response must be delivered before the sink is notified"
        );
        assert_eq!(
            *sink.observed.lock().expect("probe observed"),
            Some(json!({"0": "focused test"}))
        );
        drop(registration);
    }

    /// Sink probe that re-enters the mailbox from another thread while it is being notified.
    struct MailboxProbeSink {
        manager: UserInputManager,
        probe_tool_id: String,
        probes: AtomicUsize,
        every_probe_saw_a_free_mailbox: AtomicBool,
    }

    impl MailboxProbeSink {
        fn new(manager: UserInputManager, probe_tool_id: &str) -> Arc<Self> {
            Arc::new(Self {
                manager,
                probe_tool_id: probe_tool_id.to_string(),
                probes: AtomicUsize::new(0),
                every_probe_saw_a_free_mailbox: AtomicBool::new(true),
            })
        }

        fn probe(&self) {
            self.probes.fetch_add(1, Ordering::SeqCst);
            let (sender, receiver) = std::sync::mpsc::channel();
            let manager = self.manager.clone();
            let tool_id = self.probe_tool_id.clone();
            let worker = std::thread::spawn(move || {
                let _ = sender.send(manager.has_pending(&tool_id));
            });
            // A notification produced while the manager mailbox lock is held cannot observe a
            // free lock here; the bounded wait keeps the probe from hanging the suite.
            let free = match receiver.recv_timeout(Duration::from_secs(5)) {
                Ok(pending) => {
                    worker.join().ok();
                    !pending
                }
                Err(_) => false,
            };
            self.every_probe_saw_a_free_mailbox
                .fetch_and(free, Ordering::SeqCst);
        }
    }

    impl TrustedAnswerSink for MailboxProbeSink {
        fn record(&self, _accepted: AcceptedUserAnswer) {
            self.probe();
        }

        fn discard(&self, _acceptance_sequence: u64) {
            self.probe();
        }
    }

    /// Blocks a notification that runs while the mailbox lock is held, which would make a store
    /// adapter or any re-entrant reader deadlock the answer path. Both the delivered record and
    /// the discarded value are probed.
    #[tokio::test]
    async fn no_notification_runs_while_the_mailbox_lock_is_held() {
        let manager = UserInputManager::new();
        let sink = MailboxProbeSink::new(manager.clone(), "tool-1");
        manager.set_trusted_answer_sink(sink.clone());

        // A delivered acceptance probes `record`.
        let (registration, receiver) = registered_form(&manager, "tool-1", "session-1");
        manager
            .send_answer("tool-1", json!({"0": "focused test"}))
            .expect("answer should be sent");
        assert_eq!(
            receiver.await.expect("answer delivered").answers,
            json!({"0": "focused test"})
        );
        drop(registration);

        // An undelivered acceptance probes `discard`.
        let (lost_registration, lost_receiver) = registered_form(&manager, "tool-1", "session-1");
        drop(lost_receiver);
        assert!(manager
            .send_answer("tool-1", json!({"0": "focused test"}))
            .is_err());
        drop(lost_registration);

        assert_eq!(
            sink.probes.load(Ordering::SeqCst),
            2,
            "record and discard must both have run"
        );
        assert!(
            sink.every_probe_saw_a_free_mailbox.load(Ordering::SeqCst),
            "the mailbox lock must be free while the sink is notified"
        );
    }

    /// Blocks a downstream writer that has to order its work by its own task scheduling: the owner
    /// linearizes acceptances, so two answered forms carry increasing owner values.
    #[tokio::test]
    async fn acceptance_sequence_increases_in_acceptance_order() {
        let manager = UserInputManager::new();
        let sink = RecordingSink::new();
        manager.set_trusted_answer_sink(sink.clone());

        let (_first, first_receiver) = registered_form(&manager, "tool-1", "session-1");
        manager
            .send_answer("tool-1", json!({"0": "focused test"}))
            .expect("first answer should be sent");
        first_receiver.await.expect("first answer delivered");

        let (_second, second_receiver) = registered_form(&manager, "tool-2", "session-1");
        manager
            .send_answer("tool-2", json!({"0": "full suite"}))
            .expect("second answer should be sent");
        second_receiver.await.expect("second answer delivered");

        sink.with(|records| {
            assert_eq!(records.len(), 2);
            assert_eq!(records[0].tool_id, "tool-1");
            assert_eq!(
                records[0].acceptance_sequence, 1,
                "the first acceptance takes the owner's first value"
            );
            assert_eq!(records[1].acceptance_sequence, 2);
            assert!(
                records[0].acceptance_sequence < records[1].acceptance_sequence,
                "acceptance order is the owner's order, not task scheduling"
            );
        });
    }

    /// Blocks duplicate or missing owner values when two callers submit at the same time. The
    /// owner linearizes under the lock that removes the form; a caller's return happens after its
    /// own record but its relative return order against another caller is not part of the
    /// contract, so only distinctness, completeness and contiguity are asserted here.
    #[tokio::test]
    async fn two_concurrent_acceptances_get_distinct_increasing_sequences() {
        let manager = UserInputManager::new();
        let sink = RecordingSink::new();
        manager.set_trusted_answer_sink(sink.clone());
        let (_first, first_receiver) = registered_form(&manager, "tool-1", "session-1");
        let (_second, second_receiver) = registered_form(&manager, "tool-2", "session-1");

        let start = Arc::new(std::sync::Barrier::new(2));
        let mut workers = Vec::new();
        for tool_id in ["tool-1", "tool-2"] {
            let manager = manager.clone();
            let start = start.clone();
            workers.push(std::thread::spawn(move || {
                start.wait();
                manager
                    .send_answer(tool_id, json!({"0": "focused test"}))
                    .is_ok()
            }));
        }
        for worker in workers {
            assert!(worker.join().expect("worker join"), "both submissions are accepted");
        }
        first_receiver.await.expect("first answer delivered");
        second_receiver.await.expect("second answer delivered");

        sink.with(|records| {
            assert_eq!(records.len(), 2, "one record per accepted form");
            assert_ne!(records[0].tool_id, records[1].tool_id);
            let mut sequences = records
                .iter()
                .map(|record| record.acceptance_sequence)
                .collect::<Vec<_>>();
            sequences.sort_unstable();
            assert_eq!(
                sequences,
                vec![1, 2],
                "concurrent acceptances take the owner's first two distinct values with no gap"
            );
        });
    }

    /// Pins the chosen gap contract: a path that records nothing spends no owner value, except a
    /// form whose waiting tool disappeared between removal and delivery, which spends one and
    /// leaves a gap. A gap is never a stall, so the next acceptance still gets a usable value.
    #[tokio::test]
    async fn a_record_free_answer_does_not_consume_a_sequence() {
        let manager = UserInputManager::new();
        let sink = RecordingSink::new();
        manager.set_trusted_answer_sink(sink.clone());

        // A bare waiting channel has no form: nothing is recorded and no owner value is spent.
        let (sender, plain_receiver) = tokio::sync::oneshot::channel::<UserInputResponse>();
        manager.register_channel("tool-plain".to_string(), sender);
        manager
            .send_answer("tool-plain", json!({"0": "focused test"}))
            .expect("channel answer should be sent");
        plain_receiver.await.expect("channel answer delivered");

        // A cancelled form spends nothing either.
        let _cancelled = registered_form(&manager, "tool-cancel", "session-1");
        manager.cancel("tool-cancel");
        assert!(manager
            .send_answer("tool-cancel", json!({"0": "focused test"}))
            .is_err());

        // The first real acceptance still takes the owner's first value.
        let (_recorded, recorded_receiver) = registered_form(&manager, "tool-form-1", "session-1");
        manager
            .send_answer("tool-form-1", json!({"0": "focused test"}))
            .expect("form answer should be sent");
        recorded_receiver.await.expect("form answer delivered");
        sink.with(|records| {
            assert_eq!(records.len(), 1);
            assert_eq!(
                records[0].acceptance_sequence, 1,
                "record-free answers leave no hole behind"
            );
        });

        // A form whose waiting tool disappeared is already removed when the delivery fails: the
        // owner value is spent and the record is not produced.
        let (_unused, unused_receiver) = registered_form(&manager, "tool-form-unused", "session-1");
        drop(unused_receiver);
        assert!(matches!(
            manager.send_answer("tool-form-unused", json!({"0": "focused test"})),
            Err(UserInputSendError::ChannelClosed { .. })
        ));

        // After a gap the next acceptance still gets a strictly larger, usable value.
        let (_later, later_receiver) = registered_form(&manager, "tool-form-2", "session-1");
        manager
            .send_answer("tool-form-2", json!({"0": "focused test"}))
            .expect("later form answer should be sent");
        later_receiver.await.expect("later answer delivered");
        sink.with(|records| {
            assert_eq!(records.len(), 2, "the closed form produced no record");
            assert_eq!(
                records[1].acceptance_sequence, 3,
                "the closed form spent exactly one value, so the next acceptance is not stalled"
            );
        });

        // A manager with no sink spends nothing: installing one later starts at the first value.
        let bare = UserInputManager::new();
        let (_unrecorded, unrecorded_receiver) = registered_form(&bare, "tool-bare", "session-1");
        bare.send_answer("tool-bare", json!({"0": "focused test"}))
            .expect("answer without a sink should be sent");
        unrecorded_receiver.await.expect("answer delivered");
        let installed_later = RecordingSink::new();
        bare.set_trusted_answer_sink(installed_later.clone());
        let (_first_recorded, first_recorded_receiver) =
            registered_form(&bare, "tool-later", "session-1");
        bare.send_answer("tool-later", json!({"0": "focused test"}))
            .expect("answer after installing a sink should be sent");
        first_recorded_receiver.await.expect("answer delivered");
        installed_later.with(|records| {
            assert_eq!(records.len(), 1);
            assert_eq!(records[0].acceptance_sequence, 1);
        });
    }

    /// Blocks taking the owner value from the caller's payload or from a clock reading that two
    /// acceptances can share.
    #[tokio::test]
    async fn the_sequence_is_not_taken_from_the_caller_or_the_clock() {
        let manager = UserInputManager::new();
        let sink = RecordingSink::new();
        manager.set_trusted_answer_sink(sink.clone());

        let (_first, first_receiver) = registered_form(&manager, "tool-1", "session-1");
        let smuggled = json!({"acceptance_sequence": 999_999, "0": "focused test"});
        manager
            .send_answer("tool-1", smuggled.clone())
            .expect("answer should be sent");
        assert_eq!(
            first_receiver.await.expect("answer delivered").answers,
            smuggled
        );

        let (_second, second_receiver) = registered_form(&manager, "tool-2", "session-1");
        manager
            .send_answer("tool-2", json!({"0": "focused test"}))
            .expect("answer should be sent");
        second_receiver.await.expect("answer delivered");

        sink.with(|records| {
            assert_eq!(records.len(), 2);
            assert_eq!(
                records[0].acceptance_sequence, 1,
                "a smuggled acceptance_sequence in the answers value is ignored"
            );
            assert_eq!(
                records[1].acceptance_sequence, 2,
                "two acceptances inside one millisecond still differ"
            );
        });
    }

    /// Blocks a writer that has to invent a timer for a value the owner already spent: an
    /// answer that cannot be delivered is stated to the same port, once, and the error is
    /// unchanged.
    #[tokio::test]
    async fn a_spent_value_that_cannot_be_delivered_is_discarded() {
        let manager = UserInputManager::new();
        let sink = RecordingSink::new();
        manager.set_trusted_answer_sink(sink.clone());
        let (_registration, receiver) = registered_form(&manager, "tool-1", "session-1");
        drop(receiver);

        let error = manager
            .send_answer("tool-1", json!({"0": "focused test"}))
            .expect_err("the waiting tool is gone");
        assert_eq!(
            error,
            UserInputSendError::ChannelClosed {
                tool_id: "tool-1".to_string(),
            }
        );
        assert_eq!(
            sink.count(),
            0,
            "an undelivered answer cannot produce a record"
        );
        assert_eq!(
            sink.discarded(),
            vec![1],
            "the spent value is stated exactly once"
        );
        assert_eq!(
            sink.notified(),
            vec![1],
            "and nothing else is stated for that value"
        );
    }

    /// Blocks any spent value that is neither recorded nor discarded, and any record-free answer
    /// that spends a value: every spent value is stated exactly once, in owner order.
    #[tokio::test]
    async fn every_spent_value_is_followed_by_exactly_one_notification() {
        let manager = UserInputManager::new();
        let sink = RecordingSink::new();
        manager.set_trusted_answer_sink(sink.clone());

        // Record-free answers first: they must spend nothing.
        let (sender, plain_receiver) = tokio::sync::oneshot::channel::<UserInputResponse>();
        manager.register_channel("tool-plain".to_string(), sender);
        manager
            .send_answer("tool-plain", json!({"0": "focused test"}))
            .expect("channel answer should be sent");
        plain_receiver.await.expect("channel answer delivered");
        let _cancelled = registered_form(&manager, "tool-cancel", "session-1");
        manager.cancel("tool-cancel");
        assert!(manager
            .send_answer("tool-cancel", json!({"0": "focused test"}))
            .is_err());
        let (_non_object, non_object_receiver) =
            registered_form(&manager, "tool-non-object", "session-1");
        manager
            .send_answer("tool-non-object", json!("just text"))
            .expect("non-object answer should be sent");
        non_object_receiver.await.expect("answer delivered");

        // A delivered acceptance is recorded.
        let (_delivered, delivered_receiver) =
            registered_form(&manager, "tool-delivered", "session-1");
        manager
            .send_answer("tool-delivered", json!({"0": "focused test"}))
            .expect("answer should be sent");
        delivered_receiver.await.expect("answer delivered");

        // An undelivered acceptance is discarded.
        let (_undelivered, undelivered_receiver) =
            registered_form(&manager, "tool-undelivered", "session-1");
        drop(undelivered_receiver);
        assert!(matches!(
            manager.send_answer("tool-undelivered", json!({"0": "focused test"})),
            Err(UserInputSendError::ChannelClosed { .. })
        ));

        // A later delivered acceptance keeps going after the discard.
        let (_later, later_receiver) = registered_form(&manager, "tool-later", "session-1");
        manager
            .send_answer("tool-later", json!({"0": "focused test"}))
            .expect("answer should be sent");
        later_receiver.await.expect("answer delivered");

        assert_eq!(
            sink.notified(),
            vec![1, 2, 3],
            "each spent value is stated exactly once, in owner order"
        );
        assert_eq!(sink.discarded(), vec![2]);
        sink.with(|records| {
            assert_eq!(records.len(), 2);
            assert_eq!(records[0].acceptance_sequence, 1);
            assert_eq!(records[1].acceptance_sequence, 3);
        });
    }
}
