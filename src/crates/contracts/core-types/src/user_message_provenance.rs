//! Owner-written provenance for persisted user-role messages.
//!
//! A product submission owner writes this fact when a user-role message is
//! admitted, so later readers can tell a direct human submission apart from a
//! scheduler, agent, relay, bot, or internal synthetic prompt. Caller-supplied
//! metadata never owns this key: it is either overwritten by the submission
//! owner or absent, and absence must always stay distinguishable from a
//! recognized record.
//!
//! Records are additive and upgrade tolerant. An older persisted turn without
//! the key keeps loading, and a record whose shape this build does not
//! recognize decodes to `None` instead of a guessed submission kind.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Turn metadata key that holds the provenance record.
pub const USER_MESSAGE_PROVENANCE_METADATA_KEY: &str = "openbitfunUserMessageProvenance";

/// Schema version written by this build. A different version is unattested.
pub const CURRENT_USER_MESSAGE_PROVENANCE_SCHEMA_VERSION: u32 = 1;

/// Submission surface that produced a user-role message.
///
/// This is a 1:1 projection of the submission port's `AgentSubmissionSource`.
/// The projection helper lives with the submission owner instead of here: that
/// owner already depends on this crate, so the reverse edge would be a
/// dependency cycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UserMessageSubmissionKind {
    DesktopUi,
    DesktopApi,
    AgentSession,
    ScheduledJob,
    RemoteRelay,
    Bot,
    Cli,
    SdkHost,
}

impl UserMessageSubmissionKind {
    /// Stable wire spelling of this kind.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::DesktopUi => "desktop_ui",
            Self::DesktopApi => "desktop_api",
            Self::AgentSession => "agent_session",
            Self::ScheduledJob => "scheduled_job",
            Self::RemoteRelay => "remote_relay",
            Self::Bot => "bot",
            Self::Cli => "cli",
            Self::SdkHost => "sdk_host",
        }
    }
}

/// Owner-written provenance record for one persisted user-role message.
///
/// Unknown fields are rejected so a record this build does not fully
/// understand is treated as unattested rather than partially trusted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UserMessageProvenance {
    pub schema_version: u32,
    pub kind: UserMessageSubmissionKind,
}

impl UserMessageProvenance {
    pub fn encode(self) -> Value {
        serde_json::json!({
            "schema_version": self.schema_version,
            "kind": self.kind,
        })
    }

    /// Decodes only a record this build recognizes.
    ///
    /// Missing fields, a non-object value, an unknown kind, and a schema
    /// version other than the current one all return `None`: a future version
    /// must remain unattested instead of being guessed.
    pub fn decode(value: &Value) -> Option<Self> {
        let provenance: Self = serde_json::from_value(value.clone()).ok()?;
        (provenance.schema_version == CURRENT_USER_MESSAGE_PROVENANCE_SCHEMA_VERSION)
            .then_some(provenance)
    }

    /// Reads the provenance record out of a user-message metadata object.
    pub fn from_metadata(metadata: Option<&Value>) -> Option<Self> {
        let value = metadata?.get(USER_MESSAGE_PROVENANCE_METADATA_KEY)?;
        Self::decode(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Blocks a persisted record that cannot be read back as written.
    #[test]
    fn encode_decode_round_trips_every_submission_kind() {
        for kind in [
            UserMessageSubmissionKind::DesktopUi,
            UserMessageSubmissionKind::DesktopApi,
            UserMessageSubmissionKind::AgentSession,
            UserMessageSubmissionKind::ScheduledJob,
            UserMessageSubmissionKind::RemoteRelay,
            UserMessageSubmissionKind::Bot,
            UserMessageSubmissionKind::Cli,
            UserMessageSubmissionKind::SdkHost,
        ] {
            let provenance = UserMessageProvenance {
                schema_version: CURRENT_USER_MESSAGE_PROVENANCE_SCHEMA_VERSION,
                kind,
            };
            assert_eq!(UserMessageProvenance::decode(&provenance.encode()), Some(provenance));
            assert_eq!(
                serde_json::to_value(kind).unwrap(),
                Value::String(kind.as_str().to_string()),
                "the wire spelling must match the stable kind string"
            );
        }
    }

    /// Blocks guessing a submission kind for a record written by a future build.
    #[test]
    fn future_schema_version_stays_unattested() {
        let future = serde_json::json!({
            "schema_version": CURRENT_USER_MESSAGE_PROVENANCE_SCHEMA_VERSION + 1,
            "kind": "desktop_ui",
        });
        assert_eq!(UserMessageProvenance::decode(&future), None);
    }

    /// Blocks trusting a record whose kind this build does not know.
    #[test]
    fn unknown_or_missing_kind_stays_unattested() {
        assert_eq!(
            UserMessageProvenance::decode(&serde_json::json!({
                "schema_version": CURRENT_USER_MESSAGE_PROVENANCE_SCHEMA_VERSION,
                "kind": "future_surface",
            })),
            None
        );
        assert_eq!(
            UserMessageProvenance::decode(&serde_json::json!({
                "schema_version": CURRENT_USER_MESSAGE_PROVENANCE_SCHEMA_VERSION,
            })),
            None
        );
        assert_eq!(
            UserMessageProvenance::decode(&serde_json::json!({
                "kind": "desktop_ui",
            })),
            None
        );
    }

    /// Blocks trusting caller metadata, foreign shapes, and future fields.
    #[test]
    fn metadata_lookup_rejects_absent_foreign_and_non_object_values() {
        assert_eq!(UserMessageProvenance::from_metadata(None), None);
        let foreign_kind = serde_json::json!({ "kind": "desktop_ui" });
        assert_eq!(UserMessageProvenance::from_metadata(Some(&foreign_kind)), None);
        assert_eq!(
            UserMessageProvenance::from_metadata(Some(&serde_json::json!({
                USER_MESSAGE_PROVENANCE_METADATA_KEY: "desktop_ui",
            }))),
            None
        );
        assert_eq!(
            UserMessageProvenance::from_metadata(Some(&serde_json::json!({
                USER_MESSAGE_PROVENANCE_METADATA_KEY: {
                    "schema_version": CURRENT_USER_MESSAGE_PROVENANCE_SCHEMA_VERSION,
                    "kind": "desktop_ui",
                    "future_field": true,
                },
            }))),
            None
        );
        assert_eq!(
            UserMessageProvenance::from_metadata(Some(&serde_json::json!({
                "metadata": {
                    USER_MESSAGE_PROVENANCE_METADATA_KEY: {
                        "schema_version": CURRENT_USER_MESSAGE_PROVENANCE_SCHEMA_VERSION,
                        "kind": "desktop_ui",
                    },
                },
            }))),
            None,
            "the key is only read from the top level of the metadata object"
        );
        assert_eq!(
            UserMessageProvenance::from_metadata(Some(&serde_json::json!({
                USER_MESSAGE_PROVENANCE_METADATA_KEY: {
                    "schema_version": CURRENT_USER_MESSAGE_PROVENANCE_SCHEMA_VERSION,
                    "kind": "cli",
                },
            }))),
            Some(UserMessageProvenance {
                schema_version: CURRENT_USER_MESSAGE_PROVENANCE_SCHEMA_VERSION,
                kind: UserMessageSubmissionKind::Cli,
            })
        );
    }
}
