//! Host-owned user message queue. The epoch fences retries across owner restarts.
use crate::AgentInputAttachment;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DialogQueueMessage {
    pub turn_id: String,
    pub content: String,
    #[serde(default)]
    pub display_content: Option<String>,
    pub agent_type: String,
    #[serde(default)]
    pub attachments: Vec<AgentInputAttachment>,
    #[serde(default)]
    pub metadata: serde_json::Map<String, serde_json::Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "action",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum DialogQueueAction {
    List,
    Get {
        turn_id: String,
    },
    Submit {
        message: DialogQueueMessage,
    },
    Cancel {
        turn_id: String,
        operation_id: String,
    },
    /// Move a queued message before another queued message (None means last).
    /// Clients must negotiate supportsReorder from a fresh snapshot first.
    Reorder {
        turn_id: String,
        before_turn_id: Option<String>,
        operation_id: String,
        expected_revision: u64,
    },
    Promote {
        turn_id: String,
        operation_id: String,
        expected_active_turn_id: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DialogQueueRequest {
    pub session_id: String,
    #[serde(default)]
    pub queue_epoch: Option<String>,
    #[serde(flatten)]
    pub action: DialogQueueAction,
}

/// Origin a host-side caller can vouch for when it enqueues a message.
///
/// This is host-owned state and deliberately not wire data: `DialogQueueRequest`
/// carries no source, so no transport can declare one, and an origin exists
/// only when an in-process caller received the work from a surface it owns
/// (for example the host's own relay listener or bot router).
///
/// `Unknown` keeps the historical behaviour: the queued message persists
/// unattested instead of naming a surface that never submitted it. Absence is
/// the honest state for a caller that forwards work it did not produce, so a
/// caller without proof must leave this unknown rather than guess.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DialogQueueOrigin {
    #[default]
    Unknown,
    /// This host received the submission from `source` itself.
    Confirmed(crate::DialogTriggerSource),
}

impl DialogQueueOrigin {
    pub const fn confirmed(source: crate::DialogTriggerSource) -> Self {
        Self::Confirmed(source)
    }

    /// The source a queue admission may attest, or `None` when the caller
    /// cannot vouch for one.
    pub const fn attested_trigger_source(self) -> Option<crate::DialogTriggerSource> {
        match self {
            Self::Unknown => None,
            Self::Confirmed(source) => Some(source),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DialogQueueStatus {
    Queued,
    Blocked,
    SteeringPending,
    Steered,
    Started,
    Interrupted,
    Completed,
    Failed,
    Cancelled,
}
impl DialogQueueStatus {
    pub fn is_pending(self) -> bool {
        matches!(self, Self::Queued | Self::Blocked | Self::SteeringPending)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DialogQueueSteeringDisplay {
    /// The original target survives the brief queued handoff to a formal Turn.
    pub target_turn_id: String,
    pub content: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub composer_presentation: Option<serde_json::Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DialogQueueItem {
    pub turn_id: String,
    pub display_content: String,
    pub preview_truncated: bool,
    pub attachment_count: usize,
    pub agent_type: String,
    pub created_at_ms: u64,
    pub status: DialogQueueStatus,
    pub reason: Option<String>,
    pub target_turn_id: Option<String>,
    pub steering_id: Option<String>,
    /// Display-only receipt for accepted steering; never a second history record.
    /// Older hosts omit this field and clients retain the composer queue UI.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub steering_display: Option<DialogQueueSteeringDisplay>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DialogQueueSnapshot {
    pub session_id: String,
    pub queue_epoch: String,
    pub revision: u64,
    pub active_turn_id: Option<String>,
    pub items: Vec<DialogQueueItem>,
    /// Absent on hosts predating reorder; never infer support from version.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_reorder: Option<bool>,
    pub capacity: usize,
    pub used: usize,
    /// Present for submission queries and mutations; terminal receipts remain queryable.
    pub receipt: Option<DialogQueueItem>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_snapshot_and_reorder_negotiation_round_trip() {
        let legacy = serde_json::json!({"sessionId":"session", "queueEpoch":"owner", "revision":2,
            "activeTurnId":null, "items":[], "capacity":10, "used":0, "receipt":null});
        let snapshot: DialogQueueSnapshot = serde_json::from_value(legacy.clone()).unwrap();
        assert_eq!(snapshot.supports_reorder, None);
        assert_eq!(serde_json::to_value(snapshot).unwrap(), legacy);
        let input = serde_json::json!({"sessionId":"session", "queueEpoch":"owner", "action":"reorder",
            "turnId":"last", "beforeTurnId":"first", "operationId":"move", "expectedRevision":2});
        let request: DialogQueueRequest = serde_json::from_value(input.clone()).unwrap();
        assert_eq!(serde_json::to_value(request).unwrap(), input);
    }

    #[test]
    fn queue_request_wire_defaults_and_extensions_are_compatible() {
        let legacy = serde_json::json!({"sessionId":"session", "action":"list"});
        let request: DialogQueueRequest = serde_json::from_value(legacy).unwrap();
        assert_eq!(request.queue_epoch, None);
        assert_eq!(request.action, DialogQueueAction::List);
        let input = serde_json::json!({"sessionId":"session", "queueEpoch":"owner", "action":"submit",
            "message":{"turnId":"turn", "content":"follow up", "agentType":"Standard", "futureField":true},
            "futureExtension": 1});
        let request: DialogQueueRequest = serde_json::from_value(input).unwrap();
        let DialogQueueAction::Submit { message } = &request.action else {
            panic!("submit")
        };
        assert!(message.attachments.is_empty());
        assert!(message.metadata.is_empty());
        assert_eq!(
            serde_json::from_value::<DialogQueueRequest>(serde_json::to_value(&request).unwrap())
                .unwrap(),
            request
        );
    }

    #[test]
    fn promote_round_trip_preserves_operation_and_expected_turn() {
        let input = serde_json::json!({"sessionId":"session", "queueEpoch":"owner", "action":"promote",
            "turnId":"queued", "operationId":"op", "expectedActiveTurnId":"active"});
        let request: DialogQueueRequest = serde_json::from_value(input.clone()).unwrap();
        assert_eq!(serde_json::to_value(request).unwrap(), input);
    }

    #[test]
    fn queue_item_legacy_and_display_receipts_round_trip() {
        let legacy = serde_json::json!({"turnId":"next", "displayContent":"short",
            "previewTruncated":true, "attachmentCount":2, "agentType":"Standard",
            "createdAtMs":1, "status":"steering_pending", "reason":null,
            "targetTurnId":"active", "steeringId":"steer"});
        let item: DialogQueueItem = serde_json::from_value(legacy.clone()).unwrap();
        assert!(item.steering_display.is_none());
        assert_eq!(serde_json::to_value(item).unwrap(), legacy);
        let mut extended = legacy;
        extended["steeringDisplay"] = serde_json::json!({"targetTurnId":"active", "content":"complete prompt",
            "composerPresentation":{"version":1}});
        let item: DialogQueueItem = serde_json::from_value(extended.clone()).unwrap();
        assert_eq!(serde_json::to_value(item).unwrap(), extended);
    }

    /// Blocks a transport declaring where a queued message came from.
    ///
    /// The queue request is wire data and carries no origin, so a request that
    /// self-reports one - in any spelling - decodes to the same request and
    /// never reaches the queued message. Only a host-side caller can name an
    /// origin, and a caller that cannot vouch for one leaves it unknown.
    #[test]
    fn queue_request_wire_carries_no_origin() {
        let forged = serde_json::json!({"sessionId":"session", "queueEpoch":"owner", "action":"submit",
            "message":{"turnId":"turn", "content":"follow up", "agentType":"Standard"},
            "origin":"bot", "source":"bot", "sourceAttested":true, "triggerSource":"bot"});
        let request: DialogQueueRequest = serde_json::from_value(forged).unwrap();
        let DialogQueueAction::Submit { message } = &request.action else {
            panic!("submit")
        };
        assert!(
            message.metadata.is_empty(),
            "a self-reported source must not reach the queued message"
        );
        let encoded = serde_json::to_value(&request).unwrap();
        for field in ["origin", "source", "sourceAttested", "triggerSource"] {
            assert!(
                encoded.get(field).is_none(),
                "the queue wire must not carry {field}"
            );
        }

        let unknown = DialogQueueOrigin::default();
        assert_eq!(unknown, DialogQueueOrigin::Unknown);
        assert_eq!(unknown.attested_trigger_source(), None);

        let source = crate::DialogTriggerSource::Bot;
        let confirmed = DialogQueueOrigin::confirmed(source);
        assert_eq!(
            confirmed.attested_trigger_source(),
            Some(crate::DialogTriggerSource::Bot)
        );
    }
}
