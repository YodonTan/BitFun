//! Owner-written provenance for a human's own answer to an AI question.
//!
//! The rules-learning chain may learn a human's own words only. This record is the durable
//! attestation that one answer was typed or selected by the human themselves and submitted through
//! the submission owner's form path, together with the stable ids that path already persists.
//!
//! # What this record is not
//!
//! - It is never written from dialog metadata, from an IPC payload claim, from a tool item, from a
//!   tool result, or from any synthetic or auto-filled answer. No reader derives it from those
//!   either: when the record is absent the answer stays unattested, and absence is never upgraded
//!   into trust.
//! - `value` is only the human's own selection or typed text. It never carries the assistant's
//!   question, a tool result, a transcript rendering, or an imported attachment.
//! - `answer_id` and `submission_id` are the submission owner's stable persisted ids. A reader must
//!   never mint them, and they are the identity later dedup and provenance cite.
//!
//! # Upgrade behavior
//!
//! [`HumanAnswerProvenance::decode`] answers `None` for anything this build does not fully
//! understand: an unknown field, an unknown author, a different schema version, or an empty id. A
//! record from a future build must stay unattested rather than being partly trusted.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Schema version written by this build. A different version is unattested.
pub const HUMAN_ANSWER_PROVENANCE_SCHEMA_VERSION: u32 = 1;

/// Who is attested as the author of one answer.
///
/// `FormSubmission` is the only variant: the submission owner observed the human submit the form
/// themselves. There is deliberately no variant for a tool result, a transcript, an import, an IPC
/// self-report or a generated answer, because none of them is evidence that a human wrote it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HumanAnswerAuthor {
    /// The human submitted the answer through the owner's form path.
    FormSubmission,
}

/// Owner-written provenance record for one human answer.
///
/// Unknown fields are rejected so a record this build does not fully understand is treated as
/// unattested instead of partially trusted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HumanAnswerProvenance {
    /// Schema version of this record.
    pub schema_version: u32,
    /// Workspace the submission happened in; the rules store only accepts its own scope.
    pub workspace_id: String,
    /// Session the answer belongs to.
    pub session_id: String,
    /// Submission owner's stable id for the form submission that carried the answer.
    pub submission_id: String,
    /// Submission owner's stable id for the answer itself.
    pub answer_id: String,
    /// Optional stable key of the question that was asked, as the question owner names it.
    ///
    /// It identifies which question the answer belongs to; it never carries the question text.
    pub question_key: Option<String>,
    /// The human's own selection or typed text, and nothing else.
    pub value: String,
    /// Who is attested as the author of this answer.
    pub author: HumanAnswerAuthor,
}

impl HumanAnswerProvenance {
    /// Encodes this record into its persisted wire shape.
    pub fn encode(&self) -> Value {
        let mut record = serde_json::json!({
            "schema_version": self.schema_version,
            "workspace_id": self.workspace_id.as_str(),
            "session_id": self.session_id.as_str(),
            "submission_id": self.submission_id.as_str(),
            "answer_id": self.answer_id.as_str(),
            "value": self.value.as_str(),
            "author": self.author,
        });
        if let Some(question_key) = &self.question_key {
            record["question_key"] = Value::String(question_key.clone());
        }
        record
    }

    /// Decodes only a record this build fully recognizes.
    ///
    /// Missing fields, unknown fields, an unknown author, a schema version other than the current
    /// one, and an empty or blank stable id all answer `None`: a record that is not fully
    /// understood, or that cannot be cited by a stable identity, is unattested rather than partly
    /// trusted.
    pub fn decode(value: &Value) -> Option<Self> {
        let record: Self = serde_json::from_value(value.clone()).ok()?;
        if record.schema_version != HUMAN_ANSWER_PROVENANCE_SCHEMA_VERSION {
            return None;
        }
        for id in [
            record.workspace_id.as_str(),
            record.session_id.as_str(),
            record.submission_id.as_str(),
            record.answer_id.as_str(),
        ] {
            if id.trim().is_empty() {
                return None;
            }
        }
        Some(record)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record() -> HumanAnswerProvenance {
        HumanAnswerProvenance {
            schema_version: HUMAN_ANSWER_PROVENANCE_SCHEMA_VERSION,
            workspace_id: "workspace-a".to_string(),
            session_id: "session-1".to_string(),
            submission_id: "submission-1".to_string(),
            answer_id: "answer-1".to_string(),
            question_key: Some("question-1".to_string()),
            value: "always run the focused test first".to_string(),
            author: HumanAnswerAuthor::FormSubmission,
        }
    }

    /// Blocks a persisted record that cannot be read back as written, in both optional-key shapes.
    #[test]
    fn encode_decode_round_trips_the_form_submission_record() {
        let with_key = record();
        assert_eq!(HumanAnswerProvenance::decode(&with_key.encode()), Some(with_key.clone()));

        let mut without_key = record();
        without_key.question_key = None;
        let encoded = without_key.encode();
        assert_eq!(
            encoded.get("question_key"),
            None,
            "an absent question key is not persisted as a null field"
        );
        assert_eq!(HumanAnswerProvenance::decode(&encoded), Some(without_key));
        assert_eq!(
            serde_json::to_value(HumanAnswerAuthor::FormSubmission).unwrap(),
            Value::String("form_submission".to_string()),
            "the author wire spelling is stable"
        );
    }

    /// Blocks guessing a record written by a newer build instead of treating it as unattested.
    #[test]
    fn a_future_schema_version_stays_unattested() {
        let mut future = record().encode();
        future["schema_version"] = Value::from(HUMAN_ANSWER_PROVENANCE_SCHEMA_VERSION + 1);
        assert_eq!(HumanAnswerProvenance::decode(&future), None);
    }

    /// Blocks trusting a record with no stable identity, which dedup and provenance could not cite.
    #[test]
    fn an_empty_id_stays_unattested() {
        for field in ["workspace_id", "session_id", "submission_id", "answer_id"] {
            let mut damaged = record().encode();
            damaged[field] = Value::String(String::new());
            assert_eq!(
                HumanAnswerProvenance::decode(&damaged),
                None,
                "an empty {field} is not a stable identity"
            );
            let mut blank = record().encode();
            blank[field] = Value::String("   ".to_string());
            assert_eq!(HumanAnswerProvenance::decode(&blank), None);
        }
    }

    /// Blocks an IPC self-report, an imported metadata blob or a tool result riding along with a
    /// record, and blocks a partial record that omits the human's own value or the attested author.
    #[test]
    fn smuggled_or_missing_fields_stay_unattested() {
        for smuggled in ["question", "tool_result", "metadata", "source"] {
            let mut damaged = record().encode();
            damaged[smuggled] = Value::String("the assistant asked this".to_string());
            assert_eq!(
                HumanAnswerProvenance::decode(&damaged),
                None,
                "a record carrying {smuggled} is not fully understood and must stay unattested"
            );
        }
        for missing in ["value", "author", "answer_id"] {
            let mut damaged = record().encode();
            damaged.as_object_mut().unwrap().remove(missing);
            assert_eq!(
                HumanAnswerProvenance::decode(&damaged),
                None,
                "a record without {missing} is not a human answer"
            );
        }
        let mut unknown_author = record().encode();
        unknown_author["author"] = Value::String("tool_result".to_string());
        assert_eq!(HumanAnswerProvenance::decode(&unknown_author), None);
        assert_eq!(HumanAnswerProvenance::decode(&Value::Null), None);
    }
}
