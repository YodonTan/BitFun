//! Persisted provenance of a user-role message.
//!
//! Every assertion here reads the turn back from the record the persistence
//! owner wrote, never from the in-memory admission request. A full
//! `start_dialog_turn` needs a configured provider and an AI client, so the
//! narrowest real path is used instead: the submission owner helper decides the
//! metadata, and the turn is persisted through the Session-level dialog-turn
//! path that admission itself calls (`SessionManager::start_dialog_turn` ->
//! `save_dialog_turn` -> `load_dialog_turn`).

use super::super::test_support::test_persistent_coordinator;
use super::super::ConversationCoordinator;
use crate::agentic::core::SessionConfig;
use crate::agentic::session::SessionManager;
use crate::service::session::DialogTurnData;
use openbitfun_core_types::user_message_provenance::{
    UserMessageProvenance, UserMessageSubmissionKind,
    CURRENT_USER_MESSAGE_PROVENANCE_SCHEMA_VERSION, USER_MESSAGE_PROVENANCE_METADATA_KEY,
};
use openbitfun_runtime_ports::{AgentSubmissionSource, DialogQueuePriority, DialogSubmissionPolicy};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::Arc;

/// One workspace and one session that can persist exactly one dialog turn.
struct TurnFixture {
    // Kept alive for the duration of the test; the session owner is what the
    // assertions read.
    _workspace: tempfile::TempDir,
    _coordinator: ConversationCoordinator,
    session_manager: Arc<SessionManager>,
    session_id: String,
    storage: PathBuf,
}

impl TurnFixture {
    async fn new() -> Self {
        let workspace = tempfile::tempdir().expect("provenance test workspace");
        crate::service::workspace::legacy_compat::register_local_fixture_blocking(workspace.path());
        let (coordinator, session_manager) = test_persistent_coordinator();
        let session = session_manager
            .create_session(
                "User message provenance".to_string(),
                "Standard".to_string(),
                SessionConfig {
                    tool_presentation_mode: Default::default(),
                    workspace_path: Some(workspace.path().to_string_lossy().into_owned()),
                    ..Default::default()
                },
            )
            .await
            .expect("create provenance test session");
        let storage = session_manager
            .effective_session_storage_path(&session.session_id)
            .await
            .expect("provenance test session storage path");
        Self {
            _workspace: workspace,
            _coordinator: coordinator,
            session_manager,
            session_id: session.session_id,
            storage,
        }
    }

    /// Persists one dialog turn with the given user-message metadata and
    /// returns the turn as written to disk.
    async fn persist_turn(&self, metadata: Option<Value>) -> DialogTurnData {
        self.session_manager
            .start_dialog_turn(
                &self.session_id,
                "Standard".to_string(),
                "raw human text".to_string(),
                Some(format!("turn-{}", uuid::Uuid::new_v4())),
                None,
                metadata,
            )
            .await
            .expect("start a persisted dialog turn");
        self.session_manager
            .persistence_manager()
            .load_dialog_turn(&self.storage, &self.session_id, 0)
            .await
            .expect("load the persisted turn")
            .expect("the dialog turn must be persisted")
    }

    async fn cleanup(&self) {
        let _ = self
            .session_manager
            .delete_session_by_id(&self.session_id)
            .await;
    }
}

/// The submission owner source with every whitespace run removed, so a
/// structural assertion does not depend on the exact line wrapping.
fn compact_coordinator_source() -> String {
    include_str!("../../coordinator.rs")
        .replace("\r\n", "\n")
        .split_whitespace()
        .collect()
}

/// Blocks trusting caller metadata.
///
/// A caller-supplied record must never survive as if the submission owner had
/// written it, and the caller's unrelated keys must keep their own values.
#[tokio::test]
async fn caller_supplied_provenance_is_overwritten_by_the_owner_record() {
    let fixture = TurnFixture::new().await;
    let caller_metadata = json!({
        USER_MESSAGE_PROVENANCE_METADATA_KEY: {
            "schema_version": CURRENT_USER_MESSAGE_PROVENANCE_SCHEMA_VERSION,
            "kind": "bot",
        },
        "surface": "desktop",
    });
    let metadata = ConversationCoordinator::user_message_metadata_with_provenance(
        Some(caller_metadata),
        Some(AgentSubmissionSource::DesktopUi),
    );

    let turn = fixture.persist_turn(metadata).await;
    let persisted = turn
        .user_message
        .metadata
        .expect("the owner wrote a record into the persisted turn");
    assert_eq!(
        persisted["surface"],
        json!("desktop"),
        "the caller's own keys keep their value"
    );
    assert_eq!(
        persisted[USER_MESSAGE_PROVENANCE_METADATA_KEY]["kind"],
        json!("desktop_ui"),
        "a caller-supplied kind must not survive the owner record"
    );
    assert_eq!(
        persisted[USER_MESSAGE_PROVENANCE_METADATA_KEY]["schema_version"],
        json!(CURRENT_USER_MESSAGE_PROVENANCE_SCHEMA_VERSION)
    );
    let record = UserMessageProvenance::from_metadata(Some(&persisted))
        .expect("the persisted record must be readable");
    assert_eq!(record.kind, UserMessageSubmissionKind::DesktopUi);
    assert_eq!(
        record.schema_version,
        CURRENT_USER_MESSAGE_PROVENANCE_SCHEMA_VERSION
    );
    assert!(
        persisted.get("raw_metadata").is_none(),
        "an object caller metadata must not be re-wrapped"
    );

    fixture.cleanup().await;
}

/// Blocks a source collapsing to the wrong kind.
///
/// Every submission source must persist its own stable kind string, so a later
/// reader cannot mistake a scheduler, relay or bot submission for a human one.
#[tokio::test]
async fn every_submission_source_persists_its_own_kind() {
    for (source, expected) in [
        (AgentSubmissionSource::DesktopUi, "desktop_ui"),
        (AgentSubmissionSource::DesktopApi, "desktop_api"),
        (AgentSubmissionSource::AgentSession, "agent_session"),
        (AgentSubmissionSource::ScheduledJob, "scheduled_job"),
        (AgentSubmissionSource::RemoteRelay, "remote_relay"),
        (AgentSubmissionSource::Bot, "bot"),
        (AgentSubmissionSource::Cli, "cli"),
        (AgentSubmissionSource::SdkHost, "sdk_host"),
    ] {
        let fixture = TurnFixture::new().await;
        let metadata =
            ConversationCoordinator::user_message_metadata_with_provenance(None, Some(source));

        let turn = fixture.persist_turn(metadata).await;
        let persisted = turn
            .user_message
            .metadata
            .expect("the owner wrote a record into the persisted turn");
        assert_eq!(
            persisted[USER_MESSAGE_PROVENANCE_METADATA_KEY]["kind"],
            json!(expected),
            "{source:?} must persist its own kind"
        );
        assert_eq!(
            UserMessageProvenance::from_metadata(Some(&persisted))
                .map(|record| record.kind.as_str()),
            Some(expected)
        );
        assert_eq!(
            persisted.as_object().map(serde_json::Map::len),
            Some(1),
            "a caller that wrote nothing gains only the owner record"
        );

        fixture.cleanup().await;
    }
}

/// Blocks guessing `Bot`.
///
/// The agent-submission port synthesizes `Bot` only as a submission policy for
/// a caller that declared no source, so an undeclared source must persist no
/// record and must keep the caller metadata shape it was given.
///
/// A full port submission cannot reach the turn start in a unit test because it
/// resolves a model against a configured provider. This test therefore asserts
/// the owner decision on the port's own inputs, the persisted turn that
/// decision produces, and that the port forwards `request.source` rather than
/// the synthesized trigger source.
#[tokio::test]
async fn a_port_submission_without_a_declared_source_keeps_the_caller_metadata() {
    // The port turns a non-empty request metadata map into the caller object.
    let caller_metadata = json!({ "surface": "cli", "turnId": "requested-turn" });
    let metadata = ConversationCoordinator::user_message_metadata_with_provenance(
        Some(caller_metadata.clone()),
        None,
    );
    let fixture = TurnFixture::new().await;
    let turn = fixture.persist_turn(metadata).await;
    let persisted = turn
        .user_message
        .metadata
        .expect("the caller metadata must still be persisted");
    assert_eq!(
        persisted, caller_metadata,
        "an undeclared source must not change the caller metadata"
    );
    assert_eq!(UserMessageProvenance::from_metadata(Some(&persisted)), None);
    fixture.cleanup().await;

    // A caller-authored record is not an attestation either: with no declared
    // source the record is removed and the rest of the caller metadata stays.
    let forged = json!({
        USER_MESSAGE_PROVENANCE_METADATA_KEY: {
            "schema_version": CURRENT_USER_MESSAGE_PROVENANCE_SCHEMA_VERSION,
            "kind": "desktop_ui",
        },
        "surface": "cli",
    });
    let metadata =
        ConversationCoordinator::user_message_metadata_with_provenance(Some(forged), None);
    let fixture = TurnFixture::new().await;
    let turn = fixture.persist_turn(metadata).await;
    let persisted = turn
        .user_message
        .metadata
        .expect("the caller metadata must still be persisted");
    assert_eq!(persisted, json!({ "surface": "cli" }));
    assert_eq!(UserMessageProvenance::from_metadata(Some(&persisted)), None);
    fixture.cleanup().await;

    // The port's record decision must never use the caller's declared source.
    // That field is a routing label an external transport can set, so the owner
    // records nothing from it while the label keeps feeding the policy.
    let source = compact_coordinator_source();
    let port_submission = source
        .split_once("asyncfnsubmit_message(")
        .expect("agent submission port entry")
        .1
        .split_once("asyncfnresolve_session_agent_type(")
        .expect("agent submission port boundary")
        .0;
    assert!(
        port_submission
            .contains("Self::user_message_metadata_with_provenance(user_message_metadata,None)"),
        "the port must record no provenance from its routing label"
    );
    let label_as_attestation =
        "user_message_metadata_with_provenance(user_message_metadata,request.source)";
    assert!(
        !port_submission.contains(label_as_attestation),
        "a port routing label must never become an attestation"
    );
}

/// Blocks the port losing a routing label while gaining no attestation.
///
/// `AgentSubmissionRequest.source` reaches the port from an external transport,
/// so the owner records nothing from it. The same field still selects the
/// submission route, and that route must stay exactly what it was: dropping or
/// rewriting the label here would change queue priority and per-source turn
/// behavior for clients that legitimately declare one.
#[tokio::test]
async fn a_port_routing_label_keeps_its_route_and_records_no_provenance() {
    // The route the owner derives from the label is unchanged.
    let route = DialogSubmissionPolicy::for_source(AgentSubmissionSource::DesktopUi);
    assert_eq!(route.trigger_source, AgentSubmissionSource::DesktopUi);
    assert_eq!(route.queue_priority, DialogQueuePriority::Normal);

    // And the record the owner writes for that same submission is absent, even
    // when the caller supplies a `desktop_ui` record of its own.
    let caller_metadata = json!({
        USER_MESSAGE_PROVENANCE_METADATA_KEY: {
            "schema_version": CURRENT_USER_MESSAGE_PROVENANCE_SCHEMA_VERSION,
            "kind": "desktop_ui",
        },
        "surface": "app-server",
    });
    let metadata = ConversationCoordinator::user_message_metadata_with_provenance(
        Some(caller_metadata),
        None,
    );
    let fixture = TurnFixture::new().await;
    let turn = fixture.persist_turn(metadata).await;
    let persisted = turn
        .user_message
        .metadata
        .expect("the caller metadata must still be persisted");
    assert_eq!(
        persisted,
        json!({ "surface": "app-server" }),
        "the caller's own keys stay and its forged record is removed"
    );
    assert_eq!(
        UserMessageProvenance::from_metadata(Some(&persisted)),
        None,
        "a port routing label must not persist a record"
    );
    fixture.cleanup().await;
}

/// Blocks attesting internal synthetic prompts.
///
/// An internal start with no submission wrapper must persist no record: a
/// kickoff or side-conversation prompt also becomes a persisted user-role
/// message, but nothing submitted it from a product surface.
#[tokio::test]
async fn an_internal_synthetic_turn_persists_no_provenance() {
    let fixture = TurnFixture::new().await;
    // The exact metadata `start_assistant_bootstrap_turn` hands to the internal
    // start entry, which has no submission wrapper.
    let internal_metadata = json!({
        "assistant_bootstrap": {
            "trigger": "lazy_auto",
            "system_generated": true,
            "workspace_path": "/workspace",
        },
    });
    let turn = fixture
        .persist_turn(Some(internal_metadata.clone()))
        .await;
    let persisted = turn
        .user_message
        .metadata
        .expect("the internal turn keeps its own metadata");
    assert_eq!(
        persisted, internal_metadata,
        "the internal metadata passes through unchanged"
    );
    assert_eq!(
        UserMessageProvenance::from_metadata(Some(&persisted)),
        None,
        "an internal synthetic prompt must not be attested"
    );
    fixture.cleanup().await;

    // Only an admission wrapper that knows a submission source may write the
    // record. The internal entry cannot add one, so no internal caller can
    // attest itself.
    let source = compact_coordinator_source();
    let internal_entry = source
        .split_once("fnstart_dialog_turn_internal(")
        .expect("internal dialog start entry")
        .1
        .split_once(".start_dialog_turn_with_prepended_messages_if_session_matches(")
        .expect("internal dialog start admission boundary")
        .0;
    assert!(
        !internal_entry.contains(USER_MESSAGE_PROVENANCE_METADATA_KEY),
        "the internal start entry must not write the provenance key"
    );
    assert!(
        !internal_entry.contains("user_message_metadata_with_provenance("),
        "the internal start entry must not derive a provenance record"
    );
}

/// Blocks a shared wrapper that drops its submission source.
///
/// The desktop UI entry builds `DialogSubmissionPolicy::for_source(
/// DialogTriggerSource::DesktopUi)` and reaches the record through the plain
/// dialog wrapper, so every dialog wrapper must derive the record from what the
/// policy attests instead of from its routing label.
#[test]
fn shared_dialog_wrappers_derive_the_record_from_their_submission_policy() {
    let source = compact_coordinator_source();
    assert_eq!(
        source
            .matches(
                "Self::user_message_metadata_with_provenance(user_message_metadata,\
                 submission_policy.attested_trigger_source(),)"
            )
            .count(),
        4,
        "every dialog wrapper must attest only what its policy attests"
    );
    assert!(
        !source.contains("Some(submission_policy.trigger_source)"),
        "a wrapper must not turn a routing label into an attestation"
    );
}

/// Blocks a policy whose label is not an attestation writing a record.
///
/// The host queue, the server RPC dispatcher and the CLI peer host keep the
/// user-work routing label while declaring that they cannot attest who
/// submitted, so the same wrapper path that writes `desktop_ui` for the desktop
/// UI must write nothing for them.
#[tokio::test]
async fn a_policy_that_attests_no_source_persists_no_record() {
    let policy = DialogSubmissionPolicy::for_source(AgentSubmissionSource::DesktopUi)
        .without_source_attestation();
    let metadata = ConversationCoordinator::user_message_metadata_with_provenance(
        Some(json!({ "surface": "forwarded" })),
        policy.attested_trigger_source(),
    );
    let fixture = TurnFixture::new().await;
    let turn = fixture.persist_turn(metadata).await;
    let persisted = turn
        .user_message
        .metadata
        .expect("the caller metadata must still be persisted");
    assert_eq!(persisted, json!({ "surface": "forwarded" }));
    assert!(
        persisted.get(USER_MESSAGE_PROVENANCE_METADATA_KEY).is_none(),
        "an unattested policy must not write the provenance key"
    );
    assert_eq!(UserMessageProvenance::from_metadata(Some(&persisted)), None);
    fixture.cleanup().await;
}

/// Blocks recovery fabricating provenance for a turn it did not submit.
///
/// Recovery reopens the turn a previous submission already persisted, so it
/// must never reach the only code that writes a provenance record. This asserts
/// the shape of that reuse and keeps the decision, not just the wording.
#[test]
fn recovery_reopens_the_persisted_turn_without_attesting_a_source() {
    let source = compact_coordinator_source();
    let recovery = source
        .split_once("pubasyncfnrecover_interrupted_dialog_turn(")
        .expect("interrupted turn recovery owner")
        .1
        .split_once("asyncfnwait_session_drained(")
        .expect("interrupted turn recovery boundary")
        .0;
    assert!(
        recovery.contains("reopen_interrupted_dialog_turn("),
        "recovery must reuse the persisted turn instead of submitting a new one"
    );
    for writer in [
        "user_message_metadata_with_provenance(",
        "start_dialog_turn(",
        "start_dialog_turn_with_prepended_messages(",
        "start_dialog_turn_with_image_contexts(",
        "start_dialog_turn_with_image_contexts_and_prepended_messages(",
        USER_MESSAGE_PROVENANCE_METADATA_KEY,
    ] {
        assert!(
            !recovery.contains(writer),
            "recovery must not write provenance through {writer}"
        );
    }
}

/// Blocks shape drift.
///
/// An unattested submission with no caller metadata must persist no metadata at
/// all instead of an empty object, because a turn admitted before this record
/// existed never carried one.
#[tokio::test]
async fn an_unattested_turn_without_caller_metadata_persists_no_metadata_object() {
    let metadata = ConversationCoordinator::user_message_metadata_with_provenance(None, None);
    assert_eq!(
        metadata, None,
        "the owner must not materialize an empty metadata object"
    );
    let fixture = TurnFixture::new().await;
    let turn = fixture.persist_turn(metadata).await;
    assert_eq!(
        turn.user_message.metadata, None,
        "an unattested turn persists no metadata"
    );
    fixture.cleanup().await;

    // A non-object caller value is also not normalized when no record is
    // written, so a legacy caller shape survives verbatim.
    let metadata = ConversationCoordinator::user_message_metadata_with_provenance(
        Some(json!("legacy caller metadata")),
        None,
    );
    assert_eq!(metadata, Some(json!("legacy caller metadata")));
    let fixture = TurnFixture::new().await;
    let turn = fixture.persist_turn(metadata).await;
    assert_eq!(
        turn.user_message.metadata,
        Some(json!("legacy caller metadata")),
        "writing no record must not wrap a non-object caller value"
    );
    fixture.cleanup().await;
}
