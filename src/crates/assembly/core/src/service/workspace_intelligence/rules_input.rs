//! Pure eligibility projection for the rules-learning input.
//!
//! # What this layer decides
//!
//! One persisted dialog turn becomes at most one [`RulesInputItem`]. The decision is a set of facts
//! the turn must satisfy - it is a user dialog, of a top-level Session of this workspace, with a
//! stable id, non-empty text inside the item bound, and no known system-generated marker - plus one
//! closed deny list: a provenance record that names a kind on
//! [`super::rules_contract::DENIED_SUBMISSION_KINDS`] refuses the turn, while a turn with no record
//! at all is admitted. Anything this module refuses is answered with one
//! [`RulesInputRejectionReason`], and a refusal is the normal answer, not an error path.
//!
//! # Where the text comes from
//!
//! [`project_turn`] reads `turn.user_message.content` directly. It deliberately does not call
//! the transcript renderer's `transcript_display_user_content`, which prefers a rewritten
//! `original_text` and strips prompt markup: that value is what the transcript shows, and a
//! rule learned from a display rendering would quote text the user never typed. Reading the
//! stored field keeps the item equal to the persisted user message. Expanding attachments,
//! stripping markup and re-deriving a prompt from structured context are all excluded here for
//! the same reason; a later owner that wants such a projection must add it explicitly instead
//! of inheriting it from a display path.
//!
//! # What this layer never does
//!
//! No model call, no IO, no persistence, no clock, no logging and no identifier minting:
//! [`RulesInputItem::item_id`] and [`RulesInputItem::message_id`] are the persisted
//! `user_message.id` copied verbatim. The batch projection that orders, dedups and bounds the
//! admitted items is [`super::rules_batch`].
//!
//! # An overlong message is refused here, and that refusal is terminal
//!
//! A message whose own text exceeds the per-item bound is excluded whole and counted only in
//! [`RulesInputCounters::overlong_excluded`]. It never becomes an item, so it cannot be
//! deferred by a later batch and cannot be counted as scanned input: the three states - read
//! and admitted, read and excluded for its own length, and admitted but not yet sent - stay
//! apart. The text is never shortened to make it fit, because a shortened user sentence is a
//! statement the user never wrote.
//!
//! # The answer branch is closed until an owner attests it
//!
//! A human answer to an assistant question is user text, but a transcript cannot prove that
//! the text came from a human: a tool result, a tool-call payload and an `AskUserQuestion`
//! item all carry answer-shaped strings that the app, a model or a scheduled job produced.
//! [`project_answers`] therefore accepts only [`AttestedHumanAnswer`] values, which no code in
//! this tree can build from a tool item. Production callers pass `&[]`, and the answer half
//! stays empty until a future owner interface attests the author and the form submission.

use openbitfun_core_types::user_message_provenance::{
    UserMessageProvenance, USER_MESSAGE_PROVENANCE_METADATA_KEY,
};
use openbitfun_core_types::SessionKind;
use openbitfun_services_core::session::{DialogTurnData, DialogTurnKind};

use super::rules_contract::{
    known_system_generated_marker, RulesInputCounters, RulesInputItem, RulesInputItemKind,
    RulesInputRejection, RulesInputRejectionReason, RulesLearningBounds, RulesSessionProvenance,
    DENIED_SUBMISSION_KINDS,
};

/// What one persisted user message proves about who submitted it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProvenanceRead {
    /// The message carries no provenance record.
    Missing,
    /// A record exists but this build does not recognize it as a readable one.
    Unknown,
    /// A readable record names this submission kind.
    Kind(&'static str),
}

/// Reads the submission kind one persisted user message proves.
///
/// The shape and its vocabulary belong to
/// [`openbitfun_core_types::user_message_provenance`]: this function only separates "no record
/// was written" from "a record was written but this build does not recognize it", which that
/// owner answers with one `None`. A present key whose record the owner refuses is
/// [`ProvenanceRead::Unknown`], and an absent key is [`ProvenanceRead::Missing`]. Nothing is
/// repaired or guessed: an unreadable record loses admission instead of gaining it.
fn submission_kind(metadata: Option<&serde_json::Value>) -> ProvenanceRead {
    let Some(object) = metadata.and_then(serde_json::Value::as_object) else {
        // A metadata value that is not an object cannot hold the key, so nothing was written.
        return ProvenanceRead::Missing;
    };
    if !object.contains_key(USER_MESSAGE_PROVENANCE_METADATA_KEY) {
        return ProvenanceRead::Missing;
    }
    match UserMessageProvenance::from_metadata(metadata) {
        Some(provenance) => ProvenanceRead::Kind(provenance.kind.as_str()),
        None => ProvenanceRead::Unknown,
    }
}

/// What one persisted turn proves about who submitted it, for a caller that only needs to count.
///
/// [`project_turn`] makes the same read; this is the read without the projection, so a pager that
/// admitted a turn can record whether it came from an unattested row without deciding anything a
/// second time.
pub(crate) fn admission_provenance(turn: &DialogTurnData) -> ProvenanceRead {
    submission_kind(turn.user_message.metadata.as_ref())
}

/// Refuses one turn, tagging the refusal with the persisted message id it carries.
fn refuse(turn: &DialogTurnData, reason: RulesInputRejectionReason) -> RulesInputRejection {
    let message_id = &turn.user_message.id;
    RulesInputRejection {
        item_id: if message_id.is_empty() {
            None
        } else {
            Some(message_id.clone())
        },
        reason,
    }
}

/// Projects one persisted dialog turn into at most one rules-learning input item.
///
/// The checks run in a fixed order and the first failing one is the answer:
///
/// 1. the persisted turn kind must be a user dialog;
/// 2. the session's scope must be this workspace, the session must be a standard session and
///    it must not have been delegated by another session;
/// 3. the message must not prove a denied submission kind, and a message with no provenance
///    record at all is admitted;
/// 4. the message must not carry a known system-generated marker;
/// 5. the message must carry its stable persisted identifier, because this layer never mints
///    one and an item without it can be neither traced nor deduplicated;
/// 6. the stored text must not be empty or whitespace only;
/// 7. the raw UTF-8 byte length of the stored text must fit the per-item bound, and an item
///    over the bound is excluded whole instead of being shortened;
/// 8. the item identity is the persisted `user_message.id`, copied verbatim.
pub(crate) fn project_turn(
    turn: &DialogTurnData,
    session: &RulesSessionProvenance,
    bounds: &RulesLearningBounds,
) -> Result<RulesInputItem, RulesInputRejection> {
    if turn.kind != DialogTurnKind::UserDialog {
        return Err(refuse(turn, RulesInputRejectionReason::NotUserDialog));
    }
    if !session.session_scope_matches {
        return Err(refuse(
            turn,
            RulesInputRejectionReason::WorkspaceScopeMismatch,
        ));
    }
    if session.session_kind != SessionKind::Standard || session.has_parent_relationship {
        return Err(refuse(
            turn,
            RulesInputRejectionReason::SessionNotTopLevel,
        ));
    }
    match submission_kind(turn.user_message.metadata.as_ref()) {
        // A record that was never written proves nothing about the author, so it decides nothing:
        // the deny list below is the only provenance gate, and it needs a kind to match.
        ProvenanceRead::Missing => {}
        // A record that exists but cannot be read is the one provenance refusal left: a denied kind
        // cannot be excluded from a record this build does not decode.
        ProvenanceRead::Unknown => {
            return Err(refuse(turn, RulesInputRejectionReason::UnknownProvenance));
        }
        ProvenanceRead::Kind(kind) => {
            if DENIED_SUBMISSION_KINDS.contains(&kind) {
                return Err(refuse(
                    turn,
                    RulesInputRejectionReason::DeniedSubmissionKind,
                ));
            }
        }
    }
    if let Some(marker) = known_system_generated_marker(turn.user_message.metadata.as_ref()) {
        return Err(refuse(
            turn,
            RulesInputRejectionReason::KnownSystemGeneratedMarker(marker),
        ));
    }
    if turn.user_message.id.is_empty() {
        // Without the persisted identifier the item has no stable identity: a rule generated
        // from it could not be traced back to the message that produced it, and the batch
        // projection dedups by that identifier first, so several id-less rows would collapse
        // onto one. This layer never mints an id, so the row is refused instead.
        return Err(refuse(turn, RulesInputRejectionReason::MissingStableId));
    }
    let text = &turn.user_message.content;
    if text.trim().is_empty() {
        return Err(refuse(turn, RulesInputRejectionReason::EmptyContent));
    }
    if text.len() > bounds.max_item_bytes {
        return Err(refuse(turn, RulesInputRejectionReason::OverlongItem));
    }
    Ok(RulesInputItem {
        item_id: turn.user_message.id.clone(),
        kind: RulesInputItemKind::HumanPrompt,
        // The workspace is the one fact the turn row does not carry; it comes from the
        // session whose scope was just proven for this workspace.
        workspace_id: session.workspace_id.clone(),
        session_id: turn.session_id.clone(),
        turn_id: turn.turn_id.clone(),
        turn_index: turn.turn_index,
        message_id: turn.user_message.id.clone(),
        raw_bytes: text.len(),
        text: text.clone(),
    })
}

/// Projects every turn of one already observed session, counting each outcome.
///
/// A caller that cannot see every turn of the session must still report that it did not scan
/// the whole session: this function counts only what it was given, and the caller owns the
/// "not fully scanned" fact, exactly as the batch projection owns the items it had to skip.
pub(crate) fn project_turns(
    turns: &[DialogTurnData],
    session: &RulesSessionProvenance,
    bounds: &RulesLearningBounds,
) -> (Vec<RulesInputItem>, RulesInputCounters) {
    let mut items = Vec::new();
    let mut counters = RulesInputCounters::default();
    for turn in turns {
        counters.scanned += 1;
        match project_turn(turn, session, bounds) {
            Ok(item) => {
                counters.admitted += 1;
                if admission_provenance(turn) == ProvenanceRead::Missing {
                    // Informational only: the item was admitted by decision, and this records how
                    // much of the admitted material came from a row nothing attested.
                    counters.admitted_unattested += 1;
                }
                items.push(item);
            }
            Err(rejection) => counters.record(&rejection),
        }
    }
    (items, counters)
}

/// A human answer whose author and form submission an owner has attested.
///
/// No code in this tree can construct one from a transcript. A tool result, an
/// `AskUserQuestion` tool item, a `tool_call_id` payload and any other model- or app-produced
/// string are not attestations, and building one of these from such a payload is exactly the
/// shortcut this type exists to prevent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AttestedHumanAnswer {
    /// The persisted form-submission id of the answer, copied verbatim.
    pub(crate) answer_id: String,
    /// Workspace the answer was submitted in.
    pub(crate) workspace_id: String,
    /// Session the answer was submitted in.
    pub(crate) session_id: String,
    /// The assistant question the human answered.
    ///
    /// Carried for the attestation owner, never projected into the item text: the assistant's
    /// own question is not user text and must not reach the rules generator.
    pub(crate) question_text: String,
    /// The human's own answer text, verbatim and whole.
    pub(crate) answer_text: String,
    /// How the human author was attested.
    pub(crate) author: AttestedHumanAuthor,
}

/// How one answer's human author is attested.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AttestedHumanAuthor {
    /// A submitted form the owner observed, not a transcript guess.
    FormSubmission,
}

/// Projects attested human answers into rules-learning input items.
///
/// The second value counts the answers this call refused to project, whatever the reason:
/// the fixed contract carries one count, not a per-reason histogram, so a caller that needs
/// the reason must ask the owner interface that attested the answer. Refused are: an answer
/// projected under a session that is not a top-level standard session of this workspace, an
/// answer whose own workspace or session disagrees with that session, an answer with no
/// stable persisted id, an empty answer and an answer over the per-item bound.
///
/// The item text is `answer_text` only. The item identity is `answer_id`; `turn_id` stays
/// empty and `turn_index` stays `0`, because an answer is not a dialog turn and this layer
/// must not invent one.
pub(crate) fn project_answers(
    attested: &[AttestedHumanAnswer],
    session: &RulesSessionProvenance,
    bounds: &RulesLearningBounds,
) -> (Vec<RulesInputItem>, usize) {
    let mut items = Vec::new();
    let mut rejected_unattested = 0usize;
    for answer in attested {
        match project_answer(answer, session, bounds) {
            Some(item) => items.push(item),
            None => rejected_unattested += 1,
        }
    }
    (items, rejected_unattested)
}

/// Projects one attested answer, refusing anything its session cannot prove.
fn project_answer(
    answer: &AttestedHumanAnswer,
    session: &RulesSessionProvenance,
    bounds: &RulesLearningBounds,
) -> Option<RulesInputItem> {
    if !session.session_scope_matches
        || session.session_kind != SessionKind::Standard
        || session.has_parent_relationship
    {
        return None;
    }
    if answer.answer_id.is_empty() {
        // Without the persisted id the item could not be traced back to the submission, and
        // this layer never mints an identifier.
        return None;
    }
    if answer.workspace_id != session.workspace_id || answer.session_id != session.session_id {
        // An answer from another workspace or session is exactly the cross-scope leak the
        // scope check above exists to stop, so a disagreement is never resolved in favor of
        // either side.
        return None;
    }
    if answer.answer_text.trim().is_empty() || answer.answer_text.len() > bounds.max_item_bytes {
        return None;
    }
    Some(RulesInputItem {
        item_id: answer.answer_id.clone(),
        kind: RulesInputItemKind::HumanAnswer,
        workspace_id: session.workspace_id.clone(),
        session_id: session.session_id.clone(),
        turn_id: String::new(),
        turn_index: 0,
        message_id: answer.answer_id.clone(),
        raw_bytes: answer.answer_text.len(),
        text: answer.answer_text.clone(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::workspace_intelligence::rules_batch::select_batch;
    use openbitfun_core_types::user_message_provenance::{
        UserMessageSubmissionKind, CURRENT_USER_MESSAGE_PROVENANCE_SCHEMA_VERSION,
    };
    use openbitfun_services_core::session::{
        ModelRoundData, ToolCallData, ToolItemData, ToolResultData, TurnStatus, UserMessageData,
    };
    use serde_json::{json, Map, Value};

    const WORKSPACE_ID: &str = "workspace_1";
    const SESSION_ID: &str = "session_1";
    const MESSAGE_ID: &str = "user_message_1";

    fn bounds() -> RulesLearningBounds {
        RulesLearningBounds {
            max_items: 8,
            max_total_bytes: 4096,
            max_item_bytes: 256,
        }
    }

    fn session() -> RulesSessionProvenance {
        RulesSessionProvenance {
            workspace_id: WORKSPACE_ID.to_string(),
            session_id: SESSION_ID.to_string(),
            session_scope_matches: true,
            session_kind: SessionKind::Standard,
            has_parent_relationship: false,
        }
    }

    fn provenance_record() -> Value {
        json!({
            "schema_version": CURRENT_USER_MESSAGE_PROVENANCE_SCHEMA_VERSION,
            "kind": "desktop_ui",
        })
    }

    fn metadata_with_record(record: Value) -> Map<String, Value> {
        let mut metadata = Map::new();
        metadata.insert(USER_MESSAGE_PROVENANCE_METADATA_KEY.to_string(), record);
        metadata
    }

    fn desktop_ui_metadata() -> Map<String, Value> {
        metadata_with_record(provenance_record())
    }

    /// The metadata one message of the stated submission kind carries.
    fn metadata_of_kind(kind: &str) -> Map<String, Value> {
        metadata_with_record(json!({
            "schema_version": CURRENT_USER_MESSAGE_PROVENANCE_SCHEMA_VERSION,
            "kind": kind,
        }))
    }

    fn as_value(metadata: Map<String, Value>) -> Value {
        Value::Object(metadata)
    }

    fn turn_with(content: &str, metadata: Option<Value>) -> DialogTurnData {
        DialogTurnData {
            published_figures: Default::default(),
            turn_id: "turn_1".to_string(),
            turn_index: 3,
            session_id: SESSION_ID.to_string(),
            timestamp: 1,
            kind: DialogTurnKind::UserDialog,
            agent_type: Some("coder".to_string()),
            user_message: UserMessageData {
                id: MESSAGE_ID.to_string(),
                content: content.to_string(),
                timestamp: 1,
                metadata,
            },
            model_rounds: Vec::new(),
            start_time: 1,
            end_time: Some(2),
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

    fn eligible_turn(content: &str) -> DialogTurnData {
        turn_with(content, Some(as_value(desktop_ui_metadata())))
    }

    fn rejection_reason(
        turn: &DialogTurnData,
        session: &RulesSessionProvenance,
        bounds: &RulesLearningBounds,
    ) -> RulesInputRejectionReason {
        project_turn(turn, session, bounds)
            .expect_err("the turn must be refused")
            .reason
    }

    /// Blocks the regression where an eligible direct desktop-UI prompt loses its persisted
    /// identity or its verbatim text on the way into a batch.
    #[test]
    fn an_eligible_desktop_ui_prompt_is_admitted_with_the_verbatim_message_id() {
        let turn = eligible_turn("always run the focused test first");
        let item = project_turn(&turn, &session(), &bounds()).expect("the turn is eligible");

        assert_eq!(item.item_id, MESSAGE_ID);
        assert_eq!(item.message_id, MESSAGE_ID);
        assert_eq!(item.turn_id, "turn_1");
        assert_eq!(item.turn_index, 3);
        assert_eq!(item.session_id, SESSION_ID);
        assert_eq!(item.workspace_id, WORKSPACE_ID);
        assert_eq!(item.kind, RulesInputItemKind::HumanPrompt);
        assert_eq!(item.text, "always run the focused test first");
        assert_eq!(item.raw_bytes, item.text.len());
    }

    /// Blocks the regression where maintenance and local-command turns are read as user
    /// dialog turns.
    #[test]
    fn a_turn_that_is_not_a_user_dialog_is_rejected() {
        for kind in [DialogTurnKind::LocalCommand, DialogTurnKind::ManualCompaction] {
            let mut turn = eligible_turn("internal maintenance text");
            turn.kind = kind;
            assert_eq!(
                rejection_reason(&turn, &session(), &bounds()),
                RulesInputRejectionReason::NotUserDialog,
                "turn kind {kind:?} is not a user dialog"
            );
        }
    }

    /// Blocks the regression where a session of another workspace feeds this workspace's
    /// rules.
    #[test]
    fn a_workspace_scope_mismatch_is_rejected() {
        let mut session = session();
        session.session_scope_matches = false;
        assert_eq!(
            rejection_reason(&eligible_turn("prompt"), &session, &bounds()),
            RulesInputRejectionReason::WorkspaceScopeMismatch
        );
    }

    /// Blocks the regression where delegated or assistant-internal sessions are treated as a
    /// top-level human conversation.
    #[test]
    fn a_session_that_is_not_top_level_is_rejected() {
        for kind in [SessionKind::Subagent, SessionKind::EphemeralChild] {
            let mut session = session();
            session.session_kind = kind;
            assert_eq!(
                rejection_reason(&eligible_turn("prompt"), &session, &bounds()),
                RulesInputRejectionReason::SessionNotTopLevel,
                "session kind {kind:?} is not a top-level session"
            );
        }

        let mut delegated = session();
        delegated.has_parent_relationship = true;
        assert_eq!(
            rejection_reason(&eligible_turn("prompt"), &delegated, &bounds()),
            RulesInputRejectionReason::SessionNotTopLevel,
            "a session delegated by another session is not top-level"
        );
    }

    /// Blocks the regression where a message that merely lacks a provenance record is refused again.
    ///
    /// Admission is a deny list: only a written record can name a denied kind, so nothing that was
    /// never written can refuse a turn. This is the case the reported panel was made of - 211 of a
    /// user's turns predate the provenance key.
    #[test]
    fn a_message_without_a_provenance_record_is_admitted() {
        for metadata in [None, Some(json!({"someOtherKey": 1})), Some(json!("text"))] {
            let item = project_turn(&turn_with("prompt", metadata), &session(), &bounds())
                .expect("a message with no record is admitted");
            assert_eq!(item.text, "prompt");
            assert_eq!(item.item_id, MESSAGE_ID);
        }

        let (items, counters) = project_turns(
            &[
                turn_with("prompt", None),
                turn_with("attested", Some(as_value(desktop_ui_metadata()))),
                turn_with("denied", Some(as_value(metadata_of_kind("bot")))),
            ],
            &session(),
            &bounds(),
        );
        assert_eq!(items.len(), 2);
        assert_eq!(counters.scanned, 3);
        assert_eq!(counters.admitted, 2);
        assert_eq!(counters.rejected, 1);
        assert_eq!(
            counters.admitted_unattested, 1,
            "only the admitted item that carried no record is counted here"
        );
        assert_eq!(counters.rejected_denied_submission_kind, 1);
    }

    /// Blocks the regression where an unreadable record is treated as an admission or as a
    /// different, softer reason.
    #[test]
    fn a_malformed_provenance_record_is_rejected() {
        let records = [
            json!("desktop_ui"),
            json!({"schema_version": 1}),
            json!({"schema_version": 1, "kind": 7}),
            json!({"kind": "desktop_ui"}),
            json!({"schema_version": "1", "kind": "desktop_ui"}),
            json!({"schema_version": 1, "kind": "not_a_documented_kind"}),
        ];
        for record in records {
            let turn = turn_with("prompt", Some(as_value(metadata_with_record(record.clone()))));
            assert_eq!(
                rejection_reason(&turn, &session(), &bounds()),
                RulesInputRejectionReason::UnknownProvenance,
                "record {record} is not the readable documented shape"
            );
        }
    }

    /// Blocks the regression where a record written by a newer schema is read as if this
    /// build understood it.
    #[test]
    fn a_provenance_version_this_slice_does_not_know_is_rejected() {
        let turn = turn_with(
            "prompt",
            Some(as_value(metadata_with_record(json!({
                "schema_version": 2,
                "kind": "desktop_ui",
            })))),
        );
        assert_eq!(
            rejection_reason(&turn, &session(), &bounds()),
            RulesInputRejectionReason::UnknownProvenance
        );
    }

    /// Blocks the regression where a source the deny list does not name is refused: every one of
    /// these kinds is a human act reaching the session through some transport, not an app-authored
    /// row.
    #[test]
    fn every_submission_kind_the_deny_list_does_not_name_is_admitted() {
        let admitted = [
            UserMessageSubmissionKind::DesktopUi,
            UserMessageSubmissionKind::DesktopApi,
            UserMessageSubmissionKind::RemoteRelay,
            UserMessageSubmissionKind::Cli,
        ];
        for kind in admitted {
            let turn = turn_with(
                "prompt",
                Some(as_value(metadata_with_record(json!({
                    "schema_version": CURRENT_USER_MESSAGE_PROVENANCE_SCHEMA_VERSION,
                    "kind": kind,
                })))),
            );
            let item = project_turn(&turn, &session(), &bounds())
                .unwrap_or_else(|rejection| panic!("{kind:?} is admitted: {:?}", rejection.reason));
            assert_eq!(item.text, "prompt");
        }
    }

    /// Blocks the regression where a kind on the deny list is learned because its record parsed.
    ///
    /// The list is the only provenance gate left, so a kind that reaches the generator from here is
    /// text the app, a bot or a scheduler wrote in a user-role row.
    #[test]
    fn every_denied_submission_kind_is_rejected_by_name() {
        let denied = [
            UserMessageSubmissionKind::ScheduledJob,
            UserMessageSubmissionKind::Bot,
            UserMessageSubmissionKind::AgentSession,
            UserMessageSubmissionKind::SdkHost,
        ];
        for kind in denied {
            let turn = turn_with(
                "prompt",
                Some(as_value(metadata_with_record(json!({
                    "schema_version": CURRENT_USER_MESSAGE_PROVENANCE_SCHEMA_VERSION,
                    "kind": kind,
                })))),
            );
            let rejection = project_turn(&turn, &session(), &bounds())
                .expect_err("a denied kind is refused");
            assert_eq!(
                rejection.reason,
                RulesInputRejectionReason::DeniedSubmissionKind,
                "submission kind {kind:?} is on the deny list"
            );
            assert_eq!(rejection.reason.code(), "denied_submission_kind");
        }
    }

    /// Blocks the regression where a scheduled, goal-driven, bootstrap or compaction
    /// user-role row reaches the generator because its provenance happens to look fine.
    #[test]
    fn every_known_system_generated_marker_is_rejected_by_name() {
        for marker in super::super::rules_contract::KNOWN_SYSTEM_GENERATED_MARKERS {
            let mut metadata = desktop_ui_metadata();
            let marker_value = match marker.value {
                Some(value) => json!(value),
                None => json!(true),
            };
            metadata.insert(marker.key.to_string(), marker_value);
            let turn = turn_with("scheduled or internal text", Some(as_value(metadata)));
            assert_eq!(
                rejection_reason(&turn, &session(), &bounds()),
                RulesInputRejectionReason::KnownSystemGeneratedMarker(marker.name),
                "marker {} must be refused by its own name",
                marker.name
            );
        }
    }

    /// Blocks the regression where the app-generated `/init` instruction is learned as human
    /// text.
    ///
    /// `/init` submits a fixed instruction under an attested desktop-UI submission policy, so the
    /// persisted turn is in every other respect a fully eligible direct human prompt: user
    /// dialog, top-level session, matching scope, admitted kind, non-empty and inside the item
    /// bound. A rule generated from it would cite a provenance id that names text the user never
    /// typed, so the marker alone has to refuse it.
    #[test]
    fn an_init_agents_md_prompt_is_rejected_by_its_marker() {
        let mut metadata = desktop_ui_metadata();
        metadata.insert("kind".to_string(), json!("init_agents_md"));
        let turn = turn_with(
            "Please generate or update AGENTS.md so it matches the current project",
            Some(as_value(metadata)),
        );

        assert_eq!(
            rejection_reason(&turn, &session(), &bounds()),
            RulesInputRejectionReason::KnownSystemGeneratedMarker("kind=init_agents_md")
        );
    }

    /// Blocks the regression where the marker rule starts rejecting a plain `kind` key that
    /// carries no marker value, which would refuse a user who wrote nothing unusual.
    #[test]
    fn a_non_marker_kind_key_is_still_admitted() {
        let mut metadata = desktop_ui_metadata();
        metadata.insert("kind".to_string(), json!("user_note"));
        let turn = turn_with("ordinary prompt", Some(as_value(metadata)));
        let item = project_turn(&turn, &session(), &bounds()).expect("the turn is eligible");
        assert_eq!(item.text, "ordinary prompt");
    }

    /// Blocks the regression where a whitespace-only prompt becomes a rule input.
    #[test]
    fn empty_or_whitespace_only_content_is_rejected() {
        for content in ["", "   ", "\n\t "] {
            assert_eq!(
                rejection_reason(&eligible_turn(content), &session(), &bounds()),
                RulesInputRejectionReason::EmptyContent,
                "content {content:?} is empty"
            );
        }
    }

    /// Blocks the regression where a user-role row with no persisted identifier is admitted:
    /// the item would carry an empty identity, and the batch projection's id-first dedup would
    /// then collapse every such row onto one.
    #[test]
    fn a_message_without_a_stable_id_is_rejected() {
        let mut no_id = eligible_turn("keep the focused test green");
        no_id.user_message.id = String::new();

        assert_eq!(
            rejection_reason(&no_id, &session(), &bounds()),
            RulesInputRejectionReason::MissingStableId
        );
        assert_eq!(
            project_turn(&no_id, &session(), &bounds())
                .expect_err("the turn has no stable identity")
                .item_id,
            None,
            "a refusal must not report an identifier the row does not carry"
        );

        let turn_without_id = no_id;
        let (items, counters) = project_turns(
            &[turn_without_id, eligible_turn("a real prompt")],
            &session(),
            &bounds(),
        );
        assert_eq!(items.len(), 1, "a non-empty id is still admitted");
        assert_eq!(items[0].item_id, MESSAGE_ID);
        assert_eq!(items[0].text, "a real prompt");
        assert_eq!(counters.scanned, 2);
        assert_eq!(counters.admitted, 1);
        assert_eq!(counters.rejected, 1);
        assert_eq!(counters.rejected_missing_stable_id, 1);
        assert_eq!(
            counters.scanned,
            counters.admitted + counters.rejected,
            "the new reason must be counted exactly once"
        );
    }

    /// Blocks the regression where an overlong prompt is shortened instead of excluded: a
    /// truncated prefix would be text the user never wrote.
    #[test]
    fn an_overlong_item_is_excluded_whole_without_a_truncated_prefix() {
        let limit = bounds().max_item_bytes;
        let long = "L".repeat(limit + 1);
        let mut overlong = eligible_turn(&long);
        overlong.user_message.id = "user_message_long".to_string();
        let mut short = eligible_turn("short prompt");
        short.user_message.id = "user_message_short".to_string();

        let (items, counters) = project_turns(&[overlong, short], &session(), &bounds());

        assert_eq!(items.len(), 1);
        assert_eq!(items[0].item_id, "user_message_short");
        assert_eq!(items[0].text, "short prompt");
        assert_eq!(counters.rejected_overlong_item, 1);
        assert_eq!(counters.scanned, 2);
        assert_eq!(counters.admitted, 1);
        assert_eq!(counters.rejected, 1);
        for item in &items {
            assert!(
                !long.starts_with(&item.text),
                "no shortened prefix of the excluded text may reach a batch: {}",
                item.text
            );
            assert!(item.raw_bytes <= limit);
        }
    }

    /// Blocks the regression where an overlong message and a deferred item are conflated: the
    /// message is excluded whole in its own bucket and never becomes an item, while a batch
    /// bound refusing an admitted item leaves that item pending and reported.
    #[test]
    fn an_overlong_turn_is_counted_only_in_the_overlong_bucket() {
        let limit = bounds().max_item_bytes;
        let mut overlong = eligible_turn(&"L".repeat(limit + 1));
        overlong.user_message.id = "user_message_long".to_string();
        let mut short = eligible_turn("short prompt");
        short.user_message.id = "user_message_short".to_string();

        let (items, counters) = project_turns(&[overlong, short], &session(), &bounds());

        assert_eq!(items.len(), 1);
        assert_eq!(items[0].item_id, "user_message_short");
        assert_eq!(counters.scanned, 2);
        assert_eq!(counters.admitted, 1);
        assert_eq!(counters.rejected, 1);
        assert_eq!(
            counters.overlong_excluded(),
            1,
            "the terminal overlong count is its own bucket"
        );
        assert_eq!(
            counters.overlong_excluded(),
            counters.rejected_overlong_item,
            "one fact, one number: the two names must never disagree"
        );
        assert_eq!(counters.rejected_empty_content, 0);
        assert_eq!(counters.rejected_missing_stable_id, 0);

        // The admitted item is a different state again: a batch bound that cannot take it
        // defers it and reports it, and no overlong exclusion is invented for it.
        let selection = select_batch(
            items,
            &RulesLearningBounds {
                max_items: 0,
                ..bounds()
            },
        );
        assert_eq!(selection.overlong_excluded, 0);
        assert_eq!(selection.batch.counters.admitted, 0);
        assert_eq!(selection.batch.counters.skipped_budget, 1);
        assert_eq!(selection.deferred.len(), 1);
        assert_eq!(selection.deferred[0].item_id, "user_message_short");
    }

    /// Blocks the regression where one reason is silently folded into another, which would
    /// hide a widened deny list behind an innocent counter.
    #[test]
    fn the_counters_separate_every_rejection_reason() {
        let mut denied = eligible_turn("prompt");
        denied.user_message.metadata = Some(as_value(metadata_of_kind("bot")));
        let mut empty = eligible_turn("   ");
        empty.user_message.id = "user_message_empty".to_string();
        let mut command = eligible_turn("local command");
        command.kind = DialogTurnKind::LocalCommand;
        command.user_message.id = "user_message_command".to_string();
        let turns = [eligible_turn("good prompt"), denied, empty, command];

        let (items, counters) = project_turns(&turns, &session(), &bounds());

        assert_eq!(items.len(), 1);
        assert_eq!(items[0].text, "good prompt");
        assert_eq!(counters.scanned, 4);
        assert_eq!(counters.admitted, 1);
        assert_eq!(counters.rejected, 3);
        assert_eq!(counters.rejected_denied_submission_kind, 1);
        assert_eq!(counters.rejected_empty_content, 1);
        assert_eq!(counters.rejected_not_user_dialog, 1);
        assert_eq!(counters.rejected_overlong_item, 0);
        assert_eq!(
            counters.admitted_unattested, 0,
            "the admitted turn carries a record, so nothing here was admitted unattested"
        );
        assert_eq!(
            counters.scanned,
            counters.admitted + counters.rejected,
            "every scanned turn is either admitted or refused exactly once"
        );
    }

    /// Blocks the regression where an `AskUserQuestion` payload is mined for answers: the
    /// answer-shaped strings in a tool item are model- and app-produced, and only the plain
    /// eligible prompt of that turn may be projected.
    #[test]
    fn an_ask_user_question_tool_answer_is_never_projected() {
        let mut turn = eligible_turn("please pick a deployment target");
        turn.model_rounds.push(ModelRoundData {
            id: "round_1".to_string(),
            turn_id: "turn_1".to_string(),
            round_index: 0,
            round_group_id: None,
            timestamp: 1,
            text_items: Vec::new(),
            tool_items: vec![ToolItemData {
                id: "tool_1".to_string(),
                tool_name: "AskUserQuestion".to_string(),
                tool_call: ToolCallData {
                    id: "call_1".to_string(),
                    input: json!({
                        "questions": [{"question": "Which target?"}],
                        "answers": [{"question": "Which target?", "answer": "staging"}],
                    }),
                },
                tool_result: Some(ToolResultData {
                    result: json!({
                        "answers": [{"question": "Which target?", "answer": "staging"}],
                    }),
                    success: true,
                    result_for_assistant: Some("answers: staging".to_string()),
                    image_attachments: None,
                    error: None,
                    duration_ms: Some(1),
                }),
                ai_intent: Some("ask the user".to_string()),
                start_time: 1,
                end_time: Some(2),
                duration_ms: Some(1),
                queue_wait_ms: None,
                preflight_ms: None,
                confirmation_wait_ms: None,
                execution_ms: None,
                order_index: None,
                is_subagent_item: None,
                parent_task_tool_id: None,
                subagent_session_id: None,
                subagent_dialog_turn_id: None,
                attempt_id: None,
                attempt_index: None,
                subagent_model_id: None,
                subagent_model_display_name: None,
                status: Some("success".to_string()),
                interruption_reason: None,
            }],
            thinking_items: Vec::new(),
            start_time: 1,
            end_time: Some(2),
            duration_ms: Some(1),
            provider_id: None,
            model_config_id: None,
            effective_model_name: None,
            routing: None,
            first_chunk_ms: None,
            first_visible_output_ms: None,
            stream_duration_ms: None,
            ttft_ms: None,
            attempt_count: None,
            attempt_diagnostics: Vec::new(),
            failure_category: None,
            token_details: None,
            status: "completed".to_string(),
        });

        let (items, counters) = project_turns(&[turn], &session(), &bounds());

        assert_eq!(items.len(), 1, "only the plain prompt may be projected");
        assert_eq!(items[0].kind, RulesInputItemKind::HumanPrompt);
        assert_eq!(items[0].item_id, MESSAGE_ID);
        assert_eq!(items[0].text, "please pick a deployment target");
        assert_eq!(counters.admitted, 1);
        for item in &items {
            assert_ne!(item.kind, RulesInputItemKind::HumanAnswer);
            assert!(
                !item.text.contains("staging"),
                "a tool answer must never become user text: {}",
                item.text
            );
        }

        let (answers, rejected) = project_answers(&[], &session(), &bounds());
        assert!(answers.is_empty());
        assert_eq!(rejected, 0);
    }

    /// Blocks the regression where the card's skipped-questionnaire follow-up is learned as
    /// human text.
    ///
    /// That message is submitted from the desktop UI and carries a valid `desktop_ui` provenance
    /// record, so every other check passes: user dialog, top-level session, matching scope,
    /// admitted kind, stable id, non-empty and inside the item bound. Its text, however, is the
    /// assistant's own questions joined with the human's selections, so only the writer's marker
    /// keeps it out. The whole row is refused instead of being trimmed to the lines a heuristic
    /// guessed at, because a rule citing that id would still name text the human never typed.
    #[test]
    fn an_ask_user_follow_up_turn_is_rejected_by_its_marker() {
        let mut metadata = desktop_ui_metadata();
        metadata.insert("askUserFollowUp".to_string(), json!(true));
        let turn = turn_with(
            "Which database?\nPostgreSQL\n\nWhich regions?\nAsia\nEurope",
            Some(as_value(metadata)),
        );

        assert_eq!(
            rejection_reason(&turn, &session(), &bounds()),
            RulesInputRejectionReason::KnownSystemGeneratedMarker("askUserFollowUp")
        );
        let (items, counters) = project_turns(&[turn], &session(), &bounds());
        assert!(items.is_empty(), "a mixed follow-up is never projected as a prompt");
        assert_eq!(counters.admitted, 0);
        assert_eq!(counters.rejected, 1);
    }

    /// Blocks the regression where the answer branch starts inventing identity or attaching
    /// the assistant question to the user's text.
    #[test]
    fn an_attested_answer_is_projected_without_its_question_text() {
        let answer = AttestedHumanAnswer {
            answer_id: "answer_1".to_string(),
            workspace_id: WORKSPACE_ID.to_string(),
            session_id: SESSION_ID.to_string(),
            question_text: "Which target should the deploy use?".to_string(),
            answer_text: "staging".to_string(),
            author: AttestedHumanAuthor::FormSubmission,
        };

        let (items, rejected) = project_answers(&[answer], &session(), &bounds());

        assert_eq!(rejected, 0);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].item_id, "answer_1");
        assert_eq!(items[0].message_id, "answer_1");
        assert_eq!(items[0].kind, RulesInputItemKind::HumanAnswer);
        assert_eq!(items[0].text, "staging");
        assert_eq!(items[0].raw_bytes, "staging".len());
        assert!(
            !items[0].text.contains("Which target"),
            "the assistant question is not user text and must not be projected"
        );
        assert_eq!(
            items[0].turn_id, "",
            "an answer is not a dialog turn, so no turn id is invented"
        );
        assert_eq!(items[0].turn_index, 0);
    }

    /// Blocks the regression where an answer from another session, another workspace or a
    /// non-top-level session is projected because the answer type exists.
    #[test]
    fn an_answer_its_session_cannot_prove_is_not_projected() {
        let base = AttestedHumanAnswer {
            answer_id: "answer_1".to_string(),
            workspace_id: WORKSPACE_ID.to_string(),
            session_id: SESSION_ID.to_string(),
            question_text: "Which target?".to_string(),
            answer_text: "staging".to_string(),
            author: AttestedHumanAuthor::FormSubmission,
        };

        let mut other_workspace = base.clone();
        other_workspace.workspace_id = "workspace_2".to_string();
        let mut other_session = base.clone();
        other_session.session_id = "session_2".to_string();
        let mut no_id = base.clone();
        no_id.answer_id = String::new();
        let mut empty = base.clone();
        empty.answer_text = "  ".to_string();
        let mut overlong = base.clone();
        overlong.answer_text = "A".repeat(bounds().max_item_bytes + 1);
        let mut delegated = session();
        delegated.has_parent_relationship = true;

        let (items, rejected) = project_answers(
            &[
                other_workspace,
                other_session,
                no_id,
                empty,
                overlong,
                base.clone(),
            ],
            &session(),
            &bounds(),
        );
        assert_eq!(items.len(), 1, "only the provable answer may be projected");
        assert_eq!(items[0].item_id, "answer_1");
        assert_eq!(rejected, 5);

        let (items, rejected) = project_answers(&[base], &delegated, &bounds());
        assert!(items.is_empty());
        assert_eq!(rejected, 1);
    }

    /// Blocks the regression where the eligibility layer starts performing IO, reading a
    /// clock or exposing a public item.
    #[test]
    fn the_projection_layer_stays_pure_and_crate_internal() {
        let source = include_str!("rules_input.rs");
        let production = source.split("#[cfg(test)]").next().unwrap();
        for forbidden in [
            "std::fs",
            "tokio::",
            "log::",
            "SystemTime",
            "Instant",
            "rusqlite",
        ] {
            assert!(
                !production.contains(forbidden),
                "the projection layer must not reach {forbidden}"
            );
        }
        for line in production.lines() {
            let trimmed = line.trim_start();
            assert!(
                !trimmed.starts_with("pub "),
                "every item stays crate-internal: {trimmed}"
            );
        }
    }

    /// Pins what the import boundary does to admission, now that a missing record is admitted.
    ///
    /// The import path does not carry a message's provenance: the persisted turn it writes has no
    /// provenance key. Under a deny list that fact no longer changes the verdict - the text was
    /// learnable before the import and it is learnable after it - so this case asserts both halves,
    /// and asserts the record really is gone, so the conclusion is not an accident of the fixture.
    #[tokio::test]
    async fn an_imported_turn_stays_learnable_although_its_record_is_dropped() {
        use openbitfun_services_core::session::{
            OfflineSessionBundle, OfflineSessionImportStore, SessionMetadata, SessionStorageLayout,
            StoredDialogTurnFile,
        };

        let turn = eligible_turn("prompt written by another installation");
        let mut metadata = SessionMetadata::new(
            SESSION_ID.to_owned(),
            "Imported Session".to_owned(),
            "Standard".to_owned(),
            "model".to_owned(),
        );
        metadata.turn_count = 1;
        metadata.message_count = 1;
        let bundle = OfflineSessionBundle {
            metadata,
            turns: vec![turn.clone()],
        };
        assert!(
            project_turn(&turn, &session(), &bounds()).is_ok(),
            "the control: the same record is admitted before it crosses the import boundary"
        );

        let temp = tempfile::tempdir().expect("a temporary Sessions root");
        OfflineSessionImportStore::new(temp.path())
            .write_bundle_atomic(&bundle)
            .await
            .expect("the bundle imports");
        let path = SessionStorageLayout::new(temp.path()).turn_path(SESSION_ID, turn.turn_index);
        let persisted: StoredDialogTurnFile = serde_json::from_slice(
            &std::fs::read(&path).expect("the imported turn file is written"),
        )
        .expect("the imported turn file decodes");

        assert_eq!(
            submission_kind(persisted.turn.user_message.metadata.as_ref()),
            ProvenanceRead::Missing,
            "the premise: the import path does not carry the original record"
        );
        let item = project_turn(&persisted.turn, &session(), &bounds())
            .expect("a missing record is admitted, so the imported turn is learnable");
        assert_eq!(item.text, "prompt written by another installation");
        assert_eq!(item.item_id, MESSAGE_ID);
    }
}
