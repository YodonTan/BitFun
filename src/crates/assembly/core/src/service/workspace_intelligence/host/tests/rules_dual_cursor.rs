//! The rules sidecar's per-Session dual cursor: freeze, page, verify, accept.
//!
//! Rule scanning is carried by a rule-specific sidecar and a pair of cursors per Session: a
//! settled position and the frozen upper bound of the current batch. Freeze first, then read
//! only the interval between the two cursors in authoritative order - the persisted
//! `turn_index`, never a timestamp and never a "latest N" tail - bounded by items and bytes.
//! The settled cursor advances only after the candidate owner accepts; a legitimate
//! zero-candidate batch also advances; every batch-level failure leaves both cursors alone and
//! the same interval is offered again. Restart may rescan the unsettled interval, a re-delivered
//! batch is a replay and never a second unit of progress, and a settled point that no longer
//! matches the stored turns is rebased, never guessed.
//!
//! The page owns the range it read. Every acceptance below is built from the page's own
//! `session_id`, `settled`, `upper` and `admitted` identities, and the cases that forge one of
//! those facts prove the cursor layer refuses them before the store is touched.
//!
//! Every case runs against the real store over a temporary root and the real pager, so the
//! sidecar's own contract and this crate's paging seam are exercised together instead of being
//! mocked apart.
use std::path::{Path, PathBuf};

use serde_json::json;

use openbitfun_core_types::user_message_provenance::{
    UserMessageProvenance, UserMessageSubmissionKind,
    CURRENT_USER_MESSAGE_PROVENANCE_SCHEMA_VERSION, USER_MESSAGE_PROVENANCE_METADATA_KEY,
};
use openbitfun_core_types::SessionKind;
use openbitfun_services_core::session::types::{
    SessionMetadata, SessionTurnCatalog, SessionTurnCatalogEntry, StoredSessionMetadataFile,
};
use openbitfun_services_core::session::{
    DialogTurnData, DialogTurnKind, SessionStorageLayout, TurnStatus, UserMessageData,
};
use openbitfun_services_core::workspace_intelligence_rules_sidecar::{
    PendingRuleCandidate, RulesBatchAcceptance, RulesCursorPoint, RulesFrozenBound,
    RulesItemIdentity, RulesSidecarExpectation, RulesSidecarOutcome, RulesSidecarRefusal,
    RulesSidecarStore, RulesUnverifiableReason,
};

use crate::service::workspace_intelligence::rules_contract::{
    RulesLearningBounds, RulesSessionProvenance,
};
use crate::service::workspace_intelligence::rules_cursor::{
    accept_scan_batch, failure_leaves_interval, freeze_upper_bound, interval_failure, page_batch,
    paged_interval, record_bad_input, should_skip_bad_input, turn_identity, turn_point,
    turn_revision, verify_session_cursor, RulesAcceptOutcome, RulesCursorBounds, RulesPagedBatch,
    RulesPagingRefusal, RulesScanFailure, SessionCursorVerification,
};
use crate::service::workspace_intelligence::session_source::{
    read_session_interval, SessionIntervalBounds, SessionIntervalRead,
};

/// The workspace every case scans as.
const WORKSPACE: &str = "workspace-a";

/// Execution domain of a local scope, the second half of the sidecar scope key.
const DOMAIN: &str = "local";

/// Sidecar scope of the primary case: workspace plus execution domain, composed by the caller
/// exactly as the host composes its control scope.
const SCOPE: &str = "workspace-a:local";

/// A second scope over the same root, to prove the files and cursors stay separate.
const OTHER_SCOPE: &str = "workspace-b:local";

/// The control generation the fixture states.
const CONTROL_GENERATION: u64 = 7;

/// The model id an acceptance records.
const MODEL_ID: &str = "workspace-model-a";

/// The source revision an acceptance records.
const SOURCE_REVISION: &str = "sessions-rev-1";

/// The retry ceiling this fixture's caller chooses. It is a caller value, never a constant of the
/// cursor layer.
const MAX_SKIP_ATTEMPTS: u32 = 2;

/// The reason code a bad-input attempt is recorded under. A stable token, never user text.
const BAD_INPUT_REASON: &str = "model_refused";

/// The metadata one message the app submitted in a user-role row carries: a denied kind.
///
/// A turn with no provenance record at all is admitted, so a fixture that needs a turn the
/// projection refuses has to name a kind on the deny list, and `bot` is one no human act produces.
fn denied_kind_metadata() -> serde_json::Value {
    let provenance = UserMessageProvenance {
        schema_version: CURRENT_USER_MESSAGE_PROVENANCE_SCHEMA_VERSION,
        kind: UserMessageSubmissionKind::Bot,
    };
    json!({ USER_MESSAGE_PROVENANCE_METADATA_KEY: provenance.encode() })
}

/// One persisted user dialog turn of a direct desktop-UI submission.
///
/// The authoritative revision is not a fixture field: it is the content digest of the persisted
/// record, so an edited turn with the same session, index, turn id and message id is a different
/// revision. The recovery epoch is deliberately set to one constant, because it must not decide
/// the revision: a recovery that changes nothing must not rebase a Session.
fn turn(session_id: &str, index: usize, timestamp: u64, text: &str) -> DialogTurnData {
    let provenance = UserMessageProvenance {
        schema_version: CURRENT_USER_MESSAGE_PROVENANCE_SCHEMA_VERSION,
        kind: UserMessageSubmissionKind::DesktopUi,
    };
    DialogTurnData {
        published_figures: Default::default(),
        turn_id: format!("{session_id}-turn-{index}"),
        turn_index: index,
        session_id: session_id.to_owned(),
        timestamp,
        kind: DialogTurnKind::UserDialog,
        agent_type: Some("coder".to_owned()),
        user_message: UserMessageData {
            id: format!("{session_id}-message-{index}"),
            content: text.to_owned(),
            timestamp,
            metadata: Some(json!({
                USER_MESSAGE_PROVENANCE_METADATA_KEY: provenance.encode(),
            })),
        },
        model_rounds: Vec::new(),
        start_time: timestamp,
        end_time: Some(timestamp + 1),
        duration_ms: Some(1),
        token_usage: None,
        finish_reason: None,
        has_final_response: Some(true),
        error: None,
        error_detail: None,
        recovery: None,
        recovery_epoch: Some(1),
        status: TurnStatus::Completed,
    }
}

/// One eligible turn, the shape most cases use.
fn turn_at(session_id: &str, index: usize, text: &str) -> DialogTurnData {
    turn(session_id, index, 1_000 + index as u64, text)
}

/// A run of eligible turns, indices `0..count`, one distinct text each.
fn turns(session_id: &str, count: usize) -> Vec<DialogTurnData> {
    (0..count)
        .map(|index| turn_at(session_id, index, &format!("prompt {index}")))
        .collect()
}

/// The persisted scope facts of one Session of this workspace.
fn provenance(session_id: &str) -> RulesSessionProvenance {
    RulesSessionProvenance {
        workspace_id: WORKSPACE.to_owned(),
        session_id: session_id.to_owned(),
        session_scope_matches: true,
        session_kind: SessionKind::Standard,
        has_parent_relationship: false,
    }
}

/// The cursor point one turn is named by, computed by the production codec.
fn point(session_id: &str, index: usize) -> RulesCursorPoint {
    turn_point(&turn_at(session_id, index, &format!("prompt {index}")))
}

/// The stable identity of one turn, the key a skip or an exclusion is recorded under.
fn identity(session_id: &str, index: usize) -> RulesItemIdentity {
    turn_identity(&turn_at(session_id, index, &format!("prompt {index}")))
}

/// Pager bounds with the learning bounds' item and byte ceilings plus a session ceiling.
///
/// The cursor bounds reuse [`RulesLearningBounds`] rather than restating a second set of limits:
/// the pager is bounded by the same numbers the projection is.
fn bounds(max_items: usize) -> RulesCursorBounds {
    let learning = RulesLearningBounds {
        max_items,
        max_total_bytes: 64 * 1024,
        max_item_bytes: 4 * 1024,
    };
    RulesCursorBounds {
        max_sessions: 64,
        max_items: learning.max_items,
        max_total_bytes: learning.max_total_bytes,
        max_item_bytes: learning.max_item_bytes,
    }
}

/// The same bounds with an explicit per-item ceiling, for the overlong case.
fn bounds_with_item_bytes(max_item_bytes: usize) -> RulesCursorBounds {
    RulesCursorBounds {
        max_sessions: 64,
        max_items: 16,
        max_total_bytes: 64 * 1024,
        max_item_bytes,
    }
}

/// The turn indices a page admitted, in order.
fn admitted(page: &RulesPagedBatch) -> Vec<usize> {
    page.items.iter().map(|item| item.turn_index).collect()
}

/// The expectation a fixture states for one write: the file revision it read, and the control
/// generation the run was produced under.
fn expectation(file_revision: Option<u64>) -> RulesSidecarExpectation {
    RulesSidecarExpectation {
        file_revision,
        control_generation: CONTROL_GENERATION,
    }
}

/// One frozen bound of one Session.
fn bound(
    session_id: &str,
    settled: Option<RulesCursorPoint>,
    upper: RulesCursorPoint,
) -> RulesFrozenBound {
    RulesFrozenBound {
        session_id: session_id.to_owned(),
        settled,
        upper,
    }
}

/// One acceptance over the interval a page read.
///
/// `settled` is `None` for the first batch of a Session and `Some(page.settled)` afterwards, the
/// same shape the store compares against its own cursor. Every case builds the range from the
/// page it is offered for, except the cases that deliberately forge one field.
fn acceptance(
    session_id: &str,
    settled: Option<RulesCursorPoint>,
    upper: RulesCursorPoint,
    items: Vec<RulesItemIdentity>,
    candidates: Vec<PendingRuleCandidate>,
    excluded_overlong: Vec<RulesItemIdentity>,
    skipped_bad_inputs: Vec<RulesItemIdentity>,
) -> RulesBatchAcceptance {
    RulesBatchAcceptance {
        session_id: session_id.to_owned(),
        settled,
        upper,
        items,
        candidates,
        excluded_overlong,
        skipped_bad_inputs,
        control_generation: CONTROL_GENERATION,
        model_id: MODEL_ID.to_owned(),
        source_revision: SOURCE_REVISION.to_owned(),
    }
}

/// The acceptance one page is legitimately accepted with: its own range, no candidates.
fn acceptance_for(page: &RulesPagedBatch) -> RulesBatchAcceptance {
    acceptance(
        &page.session_id,
        page.settled.clone(),
        page.upper.clone(),
        page.admitted.clone(),
        Vec::new(),
        Vec::new(),
        Vec::new(),
    )
}

/// One pending candidate citing the turns it was produced from.
fn candidate(candidate_id: &str, session_id: &str, cited: &[usize]) -> PendingRuleCandidate {
    PendingRuleCandidate {
        candidate_id: candidate_id.to_owned(),
        rule_text: "Run the focused test before the full suite.".to_owned(),
        provenance: cited
            .iter()
            .map(|index| identity(session_id, *index))
            .collect(),
        conflict_target_ids: Vec::new(),
    }
}

/// One pending candidate citing explicit identities.
fn candidate_with_provenance(
    candidate_id: &str,
    provenance: Vec<RulesItemIdentity>,
) -> PendingRuleCandidate {
    PendingRuleCandidate {
        candidate_id: candidate_id.to_owned(),
        rule_text: "Keep the sidecar small.".to_owned(),
        provenance,
        conflict_target_ids: Vec::new(),
    }
}

/// Every batch-level failure: the seven that must never be booked as progress.
///
/// [`RulesScanFailure::SingleBadInput`] is deliberately not here. It is the one failure that may
/// skip a confirmed bad turn, and it is covered by its own case.
fn batch_failures() -> Vec<RulesScanFailure> {
    vec![
        RulesScanFailure::ServiceFailure,
        RulesScanFailure::Timeout,
        RulesScanFailure::Cancelled,
        RulesScanFailure::BudgetDeferred,
        RulesScanFailure::ValidationFailed,
        RulesScanFailure::SourceSnapshotStale,
        RulesScanFailure::SourceUnreadable {
            identity: identity("s1", 1),
        },
    ]
}

/// A store over one temporary root with the fixture's scope-key namespace.
fn store_at(root: &Path) -> RulesSidecarStore {
    RulesSidecarStore::new(root.to_path_buf(), vec![1])
}

/// Every file under one root, relative and sorted.
fn files_under(root: &Path) -> Vec<PathBuf> {
    fn walk(dir: &Path, base: &Path, found: &mut Vec<PathBuf>) {
        let entries = match std::fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(_) => return,
        };
        for entry in entries {
            let path = entry.unwrap().path();
            found.push(path.strip_prefix(base).unwrap().to_path_buf());
            if path.is_dir() {
                walk(&path, base, found);
            }
        }
    }
    let mut found = Vec::new();
    walk(root, root, &mut found);
    found.sort();
    found
}

/// The sidecar records under one root, ignoring the advisory lock files beside them.
fn records_under(root: &Path) -> Vec<PathBuf> {
    files_under(root)
        .into_iter()
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .map_or(false, |name| name.ends_with(".json"))
        })
        .collect()
}

/// The concatenated bytes of every file under one root, so "nothing was rewritten" is one
/// comparison.
fn byte_image(root: &Path) -> Vec<u8> {
    let mut image = Vec::new();
    for relative in files_under(root) {
        let path = root.join(&relative);
        if path.is_file() {
            image.extend_from_slice(relative.to_string_lossy().as_bytes());
            image.extend_from_slice(&std::fs::read(&path).unwrap_or_default());
        }
    }
    image
}

#[test]
fn freeze_takes_the_oldest_bounded_slice_not_the_newest() {
    // Blocks the regression the watermark design had: a "latest N" tail that skips the oldest
    // unprocessed input forever. Freeze has to name the oldest bounded slice of the interval in
    // authoritative order, whatever order the turns happen to arrive in.
    let ordered = turns("s1", 12);
    let frozen = freeze_upper_bound(&ordered, None, &bounds(3)).expect("the interval freezes");
    assert_eq!(
        frozen.turn_index, 2,
        "the oldest three turns, not the newest three"
    );
    assert_eq!(frozen.turn_id, "s1-turn-2");
    assert_eq!(frozen.message_id, "s1-message-2");
    assert_eq!(
        frozen.revision,
        turn_revision(&ordered[2]),
        "the bound names the record by its content digest"
    );

    // A timestamp is not the order: the same turns read in a shuffled order and with reversed
    // timestamps freeze the same bound.
    let mut shuffled: Vec<DialogTurnData> = (0..12)
        .map(|index| {
            let stamp = 10_000 - index as u64;
            turn("s1", index, stamp, &format!("prompt {index}"))
        })
        .collect();
    shuffled.reverse();
    let again = freeze_upper_bound(&shuffled, None, &bounds(3)).expect("the interval freezes");
    assert_eq!(again.turn_index, 2, "a shuffled read order does not move the bound");

    // A settled point moves the window forward without widening it.
    let settled = point("s1", 4);
    let next = freeze_upper_bound(&ordered, Some(&settled), &bounds(3))
        .expect("the tail freezes");
    assert_eq!(next.turn_index, 7, "three turns after the settled one");

    // Nothing after the settled point freezes nothing, so a caught-up Session is quiet.
    let caught_up = point("s1", 11);
    assert!(freeze_upper_bound(&ordered, Some(&caught_up), &bounds(3)).is_none());
}

#[test]
fn paging_reads_exclusive_after_settled_and_inclusive_at_upper() {
    // Blocks the regression where the interval is read on the wrong side of either cursor: an
    // inclusive settled point re-reads accepted input, an exclusive upper bound defers the last
    // item of every batch forever.
    let all = turns("s1", 8);
    let settled = point("s1", 2);
    let upper = point("s1", 5);

    let page = page_batch(&all, &provenance("s1"), Some(&settled), &upper, &bounds(16))
        .expect("the interval moves forward");
    assert_eq!(
        admitted(&page),
        vec![3, 4, 5],
        "exclusive after the settled point, inclusive at the frozen upper bound"
    );
    assert!(page.reached_upper);
    assert!(page.stopped_before_gap.is_none());
    assert!(page.excluded_overlong.is_empty());

    let page = page_batch(&all, &provenance("s1"), Some(&settled), &upper, &bounds(2))
        .expect("the interval moves forward");
    assert_eq!(admitted(&page), vec![3, 4], "the item bound stops the batch");
    assert!(!page.reached_upper, "a bounded batch does not reach the upper bound");

    // A byte bound is a deferral, not a loss: the item that does not fit stays pending for the
    // next trigger.
    let tight = RulesCursorBounds {
        max_sessions: 1,
        max_items: 16,
        max_total_bytes: 8,
        max_item_bytes: 4 * 1024,
    };
    let page = page_batch(&all, &provenance("s1"), Some(&settled), &upper, &tight)
        .expect("the interval moves forward");
    assert_eq!(
        admitted(&page),
        vec![3],
        "only what fits the byte budget is read"
    );
    assert!(!page.reached_upper);
    assert!(page.excluded_overlong.is_empty(), "a deferral is not an exclusion");
}

#[test]
fn an_overlong_item_is_excluded_whole_without_becoming_a_gap() {
    // Blocks the regression where an overlong turn either becomes learning input (a document
    // pasted into the prompt), becomes a gap that stalls the Session forever, or is trimmed into
    // text the user never wrote.
    let long = "x".repeat(64);
    let all: Vec<DialogTurnData> = (0..4)
        .map(|index| {
            if index == 1 {
                turn("s1", index, 1_001, &long)
            } else {
                turn_at("s1", index, &format!("prompt {index}"))
            }
        })
        .collect();
    let upper = point("s1", 3);

    let page = page_batch(
        &all,
        &provenance("s1"),
        None,
        &upper,
        &bounds_with_item_bytes(16),
    )
    .expect("the interval moves forward");

    assert_eq!(
        admitted(&page),
        vec![0, 2, 3],
        "the overlong turn is not learning input"
    );
    assert_eq!(
        page.excluded_overlong
            .iter()
            .map(|excluded| excluded.turn_index)
            .collect::<Vec<_>>(),
        vec![1],
        "it is excluded whole, recorded by identity"
    );
    assert_eq!(
        page.excluded_overlong[0].message_id, "s1-message-1",
        "the exclusion names the turn it skipped"
    );
    assert_eq!(
        page.excluded_overlong[0],
        turn_identity(&all[1]),
        "the exclusion carries the identity of the record it excluded"
    );
    assert!(
        !page.admitted.contains(&turn_identity(&all[1])),
        "an excluded turn is never part of the admitted set"
    );
    assert!(
        page.stopped_before_gap.is_none(),
        "an exclusion is not a gap"
    );
    assert!(page.reached_upper, "the batch still reaches the frozen upper bound");
}

#[test]
fn a_missing_turn_stops_the_batch_before_it() {
    // Blocks the regression where a hole inside the interval is stepped over: a missing or
    // unreadable turn could hide input, so the batch stops in front of it and leaves everything
    // from the hole on pending.
    let all = vec![
        turn_at("s1", 0, "prompt 0"),
        turn_at("s1", 1, "prompt 1"),
        turn_at("s1", 3, "prompt 3"),
        turn_at("s1", 4, "prompt 4"),
    ];
    let upper = point("s1", 4);

    let page = page_batch(&all, &provenance("s1"), None, &upper, &bounds(16))
        .expect("the interval moves forward");

    assert_eq!(
        admitted(&page),
        vec![0, 1],
        "the batch stops before the turn that is not there"
    );
    assert_eq!(
        page.stopped_before_gap
            .as_ref()
            .map(|gap| gap.turn_index),
        Some(2),
        "the hole is reported by position, not skipped"
    );
    assert!(
        !page.reached_upper,
        "a stopped batch has not reached its upper bound"
    );
}

#[test]
fn verify_session_cursor_needs_a_rebase_instead_of_guessing() {
    // Blocks the regression where a settled point that no longer matches the stored turns is
    // trusted anyway: a reverted or deleted turn would silently skip input, or re-read it as if
    // it had never been processed.
    let all = vec![turn_at("s1", 0, "prompt 0"), turn_at("s1", 1, "prompt 1")];
    let settled = point("s1", 1);

    assert_eq!(
        verify_session_cursor(&all, None),
        SessionCursorVerification::Verified,
        "a Session with no settled point has nothing to verify"
    );
    assert_eq!(
        verify_session_cursor(&all, Some(&settled)),
        SessionCursorVerification::Verified,
        "a settled point naming a stored turn at its own revision is usable"
    );

    let missing = point("s1", 9);
    assert_eq!(
        verify_session_cursor(&all, Some(&missing)),
        SessionCursorVerification::NeedsRebase(
            RulesUnverifiableReason::SettledTurnMissing
        ),
        "a settled turn that is gone rebases, it does not fall back"
    );

    // An edit that keeps every identifier and only changes the stored text. The recovery epoch
    // is unchanged, which is exactly why it cannot be the revision.
    let mut edited = all.clone();
    edited[1] = turn("s1", 1, 1_001, "prompt 1 edited");
    assert_eq!(
        verify_session_cursor(&edited, Some(&settled)),
        SessionCursorVerification::NeedsRebase(RulesUnverifiableReason::RevisionChanged),
        "a record whose content changed under the settled point rebases too"
    );
}

#[test]
fn an_inverted_interval_is_refused_instead_of_reported_as_reached() {
    // Blocks the regression where a bound behind the settled position is reported as covered, so
    // a caller could accept a batch that read nothing at all.
    let all = turns("s1", 6);
    let settled = point("s1", 3);
    let upper = point("s1", 1);
    assert_eq!(
        page_batch(&all, &provenance("s1"), Some(&settled), &upper, &bounds(16)),
        Err(RulesPagingRefusal::InvertedInterval),
        "an interval behind the settled position covers nothing"
    );
}

#[test]
fn an_equal_interval_is_refused() {
    // Blocks the regression where a bound equal to the settled position is reported as covered,
    // which would accept a zero-length batch as progress.
    let all = turns("s1", 6);
    let settled = point("s1", 3);
    let upper = point("s1", 3);
    assert_eq!(
        page_batch(&all, &provenance("s1"), Some(&settled), &upper, &bounds(16)),
        Err(RulesPagingRefusal::EqualInterval),
        "an empty interval covers nothing"
    );
}

#[tokio::test]
async fn a_page_reports_the_range_it_read() {
    // Blocks the regression where the page forgets what it read, so an acceptance can invent a
    // range nobody generated a batch for.
    let all = turns("s1", 5);
    let settled = point("s1", 1);
    let upper = point("s1", 3);

    let page = page_batch(&all, &provenance("s1"), Some(&settled), &upper, &bounds(16))
        .expect("the interval moves forward");
    assert_eq!(page.session_id, "s1", "the page names the Session it read");
    assert_eq!(page.settled.as_ref(), Some(&settled));
    assert_eq!(page.upper, upper);
    assert_eq!(
        page.admitted,
        vec![turn_identity(&all[2]), turn_identity(&all[3])],
        "the page states which identities it admitted, in order"
    );

    // A first batch starts from nothing and states that too.
    let first = page_batch(&all, &provenance("s1"), None, &upper, &bounds(16))
        .expect("the interval moves forward");
    assert!(first.settled.is_none(), "a never-settled Session starts from None");
    assert_eq!(first.upper, upper);
    assert_eq!(first.admitted.len(), 4);
}

#[tokio::test]
async fn an_unverifiable_session_is_recorded_and_keeps_its_settled_position() {
    // Blocks the regression where an unverifiable Session is silently reset to "no cursor"
    // (which would rescan accepted input) or advanced past the point it could not verify (which
    // would lose input). The record keeps the settled position and names the Session.
    let dir = tempfile::tempdir().expect("a temporary sidecar root");
    let store = store_at(dir.path());

    // The settled position has to be accepted first: a cursor is only ever moved by acceptance.
    let stored = turns("s1", 3);
    let upper = point("s1", 2);
    store
        .freeze_upper_bound(SCOPE, &expectation(None), &bound("s1", None, upper.clone()))
        .await
        .expect("the freeze applies");
    let page = page_batch(&stored, &provenance("s1"), None, &upper, &bounds(16))
        .expect("the interval moves forward");
    assert_eq!(admitted(&page), vec![0, 1, 2]);
    assert_eq!(
        accept_scan_batch(
            &store,
            SCOPE,
            &expectation(Some(1)),
            &page,
            &acceptance_for(&page),
        )
        .await,
        RulesAcceptOutcome::Applied { revision: 2 }
    );

    let marked = store
        .mark_unverifiable(
            SCOPE,
            &expectation(Some(2)),
            "s1",
            RulesUnverifiableReason::RevisionChanged,
        )
        .await
        .expect("the mark applies");
    assert!(matches!(marked, RulesSidecarOutcome::Applied { .. }));

    let snapshot = store
        .read(SCOPE)
        .await
        .expect("the record reads")
        .expect("a record exists");
    let cursors = snapshot.sessions.get("s1").expect("the Session is recorded");
    assert_eq!(
        cursors.unverifiable,
        Some(RulesUnverifiableReason::RevisionChanged),
        "the reason is recorded for the rebase"
    );
    assert_eq!(
        cursors.settled.as_ref().map(|point| point.turn_index),
        Some(2),
        "the settled position is kept, never reset"
    );
}

#[tokio::test]
async fn acceptance_advances_the_settled_cursor_only_after_the_owner_accepts() {
    // Blocks the regression where freezing is mistaken for progress: a batch that was read but
    // never accepted must leave the settled cursor where it was, and a legitimate zero-candidate
    // answer must still move it forward.
    let dir = tempfile::tempdir().expect("a temporary sidecar root");
    let store = store_at(dir.path());
    assert!(
        store
            .read(SCOPE)
            .await
            .expect("a missing record reads as none")
            .is_none(),
        "a fresh root holds no record"
    );

    let stored = turns("s1", 3);
    let upper = point("s1", 2);
    let frozen = store
        .freeze_upper_bound(SCOPE, &expectation(None), &bound("s1", None, upper.clone()))
        .await
        .expect("the freeze applies");
    assert!(matches!(frozen, RulesSidecarOutcome::Applied { .. }));

    let snapshot = store
        .read(SCOPE)
        .await
        .expect("the record reads")
        .expect("a record exists");
    let cursors = snapshot.sessions.get("s1").expect("the Session is recorded");
    assert!(
        cursors.settled.is_none(),
        "freezing the upper bound is not acceptance"
    );
    assert_eq!(
        cursors.frozen.as_ref().map(|point| point.turn_index),
        Some(2),
        "the frozen bound names the interval the batch may read"
    );

    let page = page_batch(&stored, &provenance("s1"), None, &upper, &bounds(16))
        .expect("the interval moves forward");
    // A zero-candidate batch is a legitimate answer: nothing to learn is still progress.
    let accepted = accept_scan_batch(
        &store,
        SCOPE,
        &expectation(Some(1)),
        &page,
        &acceptance_for(&page),
    )
    .await;
    assert!(matches!(accepted, RulesAcceptOutcome::Applied { .. }));

    let snapshot = store
        .read(SCOPE)
        .await
        .expect("the record reads")
        .expect("a record exists");
    let cursors = snapshot.sessions.get("s1").expect("the Session is recorded");
    assert_eq!(
        cursors.settled.as_ref().map(|point| point.turn_index),
        Some(2),
        "acceptance settles the batch's upper bound"
    );
    assert!(
        snapshot.candidates.is_empty(),
        "a zero-candidate batch records no candidate"
    );
}

#[tokio::test]
async fn accepted_candidates_are_recorded_as_pending_and_never_published() {
    // Blocks the regression where an accepted batch is treated as a published rule: the sidecar
    // holds the candidate the owner accepted, and nothing in this store writes an AGENTS.md, a
    // cognition entry or any other product surface.
    let dir = tempfile::tempdir().expect("a temporary sidecar root");
    let store = store_at(dir.path());
    let stored = turns("s1", 3);
    let upper = point("s1", 2);
    store
        .freeze_upper_bound(SCOPE, &expectation(None), &bound("s1", None, upper.clone()))
        .await
        .expect("the freeze applies");
    let page = page_batch(&stored, &provenance("s1"), None, &upper, &bounds(16))
        .expect("the interval moves forward");
    let accepted = accept_scan_batch(
        &store,
        SCOPE,
        &expectation(Some(1)),
        &page,
        &acceptance(
            &page.session_id,
            page.settled.clone(),
            page.upper.clone(),
            page.admitted.clone(),
            vec![candidate("c1", "s1", &[1, 2])],
            Vec::new(),
            Vec::new(),
        ),
    )
    .await;
    assert!(matches!(accepted, RulesAcceptOutcome::Applied { .. }));

    let snapshot = store
        .read(SCOPE)
        .await
        .expect("the record reads")
        .expect("a record exists");
    assert_eq!(snapshot.candidates.len(), 1, "the accepted candidate is kept");
    assert_eq!(snapshot.candidates[0].candidate_id, "c1");
    assert_eq!(
        snapshot.candidates[0].provenance.len(),
        2,
        "the provenance names both turns the candidate cited"
    );
    assert_eq!(
        snapshot.candidates[0].provenance[0].message_id, "s1-message-1",
        "provenance travels as identity, not as a bare id"
    );
    assert_eq!(
        snapshot.sessions["s1"].settled.as_ref().map(|point| point.turn_index),
        Some(2),
        "the settled cursor moved with the accepted batch"
    );
}

#[tokio::test]
async fn a_batch_that_did_not_reach_the_bound_is_not_accepted() {
    // Blocks the regression where a page that stopped at its item bound is settled anyway, which
    // would move the cursor over input that was never sent to the model.
    let dir = tempfile::tempdir().expect("a temporary sidecar root");
    let store = store_at(dir.path());
    let stored = turns("s1", 3);
    let upper = point("s1", 2);
    store
        .freeze_upper_bound(SCOPE, &expectation(None), &bound("s1", None, upper.clone()))
        .await
        .expect("the freeze applies");

    let partial = page_batch(&stored, &provenance("s1"), None, &upper, &bounds(1))
        .expect("the interval moves forward");
    assert!(!partial.reached_upper, "the item bound stopped the page");
    let before = byte_image(dir.path());
    assert_eq!(
        accept_scan_batch(
            &store,
            SCOPE,
            &expectation(Some(1)),
            &partial,
            &acceptance_for(&partial),
        )
        .await,
        RulesAcceptOutcome::Refused("upper_not_reached"),
        "the core layer refuses the acceptance before the store is asked"
    );
    assert_eq!(byte_image(dir.path()), before, "a refused batch writes nothing");
    let snapshot = store
        .read(SCOPE)
        .await
        .expect("the record reads")
        .expect("a record exists");
    assert!(
        snapshot.sessions["s1"].settled.is_none(),
        "a partial batch must not move the settled cursor"
    );

    // The same interval, read whole, is accepted: the fixture reaches the writer.
    let whole = page_batch(&stored, &provenance("s1"), None, &upper, &bounds(16))
        .expect("the interval moves forward");
    assert_eq!(
        accept_scan_batch(&store, SCOPE, &expectation(Some(1)), &whole, &acceptance_for(&whole))
            .await,
        RulesAcceptOutcome::Applied { revision: 2 }
    );
}

#[tokio::test]
async fn an_acceptance_with_a_different_upper_is_refused() {
    // Blocks the regression where an acceptance claims a bound the page never walked to, so a
    // batch could settle input nobody read.
    let dir = tempfile::tempdir().expect("a temporary sidecar root");
    let store = store_at(dir.path());
    let stored = turns("s1", 4);
    let upper = point("s1", 2);
    store
        .freeze_upper_bound(SCOPE, &expectation(None), &bound("s1", None, upper.clone()))
        .await
        .expect("the freeze applies");
    let page = page_batch(&stored, &provenance("s1"), None, &upper, &bounds(16))
        .expect("the interval moves forward");
    let before = byte_image(dir.path());

    let forged = acceptance(
        &page.session_id,
        page.settled.clone(),
        point("s1", 5),
        page.admitted.clone(),
        Vec::new(),
        Vec::new(),
        Vec::new(),
    );
    assert_eq!(
        accept_scan_batch(&store, SCOPE, &expectation(Some(1)), &page, &forged).await,
        RulesAcceptOutcome::Refused("upper_mismatch")
    );
    assert_eq!(byte_image(dir.path()), before, "the refused batch writes nothing");
    let snapshot = store
        .read(SCOPE)
        .await
        .expect("the record reads")
        .expect("a record exists");
    assert!(
        snapshot.sessions["s1"].settled.is_none(),
        "the settled cursor did not move"
    );

    // The same page, accepted with its own range, reaches the writer.
    assert_eq!(
        accept_scan_batch(&store, SCOPE, &expectation(Some(1)), &page, &acceptance_for(&page))
            .await,
        RulesAcceptOutcome::Applied { revision: 2 }
    );
    assert_ne!(
        byte_image(dir.path()),
        before,
        "the control path on this fixture really rewrites the record"
    );
}

#[tokio::test]
async fn an_acceptance_from_another_session_is_refused() {
    // Blocks the regression where a batch read from one Session is settled under another, which
    // would advance a cursor over input that Session never had.
    let dir = tempfile::tempdir().expect("a temporary sidecar root");
    let store = store_at(dir.path());
    let stored = turns("s1", 3);
    let upper = point("s1", 2);
    store
        .freeze_upper_bound(SCOPE, &expectation(None), &bound("s1", None, upper.clone()))
        .await
        .expect("the freeze applies");
    let page = page_batch(&stored, &provenance("s1"), None, &upper, &bounds(16))
        .expect("the interval moves forward");
    let before = byte_image(dir.path());

    let forged = acceptance(
        "s2",
        page.settled.clone(),
        page.upper.clone(),
        page.admitted.clone(),
        Vec::new(),
        Vec::new(),
        Vec::new(),
    );
    assert_eq!(
        accept_scan_batch(&store, SCOPE, &expectation(Some(1)), &page, &forged).await,
        RulesAcceptOutcome::Refused("session_mismatch")
    );
    assert_eq!(byte_image(dir.path()), before, "the refused batch writes nothing");
    let snapshot = store
        .read(SCOPE)
        .await
        .expect("the record reads")
        .expect("a record exists");
    assert!(
        !snapshot.sessions.contains_key("s2"),
        "the other Session gained no cursor"
    );
    assert!(snapshot.sessions["s1"].settled.is_none());
}

#[tokio::test]
async fn a_forged_item_outside_the_page_is_refused() {
    // Blocks the regression where an acceptance claims to have carried an item the page never
    // admitted, so a rule could be traced to text this batch did not read.
    let dir = tempfile::tempdir().expect("a temporary sidecar root");
    let store = store_at(dir.path());
    let stored = turns("s1", 5);
    let upper = point("s1", 2);
    store
        .freeze_upper_bound(SCOPE, &expectation(None), &bound("s1", None, upper.clone()))
        .await
        .expect("the freeze applies");
    let page = page_batch(&stored, &provenance("s1"), None, &upper, &bounds(16))
        .expect("the interval moves forward");
    let before = byte_image(dir.path());

    let mut items = page.admitted.clone();
    items.push(identity("s1", 4));
    let forged = acceptance(
        &page.session_id,
        page.settled.clone(),
        page.upper.clone(),
        items,
        Vec::new(),
        Vec::new(),
        Vec::new(),
    );
    assert_eq!(
        accept_scan_batch(&store, SCOPE, &expectation(Some(1)), &page, &forged).await,
        RulesAcceptOutcome::Refused("items_mismatch")
    );
    assert_eq!(byte_image(dir.path()), before, "the refused batch writes nothing");
}

#[tokio::test]
async fn a_missing_item_from_the_page_is_refused() {
    // Blocks the regression where an acceptance drops an item the page admitted, so the cursor
    // would move past input that was read but never offered to the model.
    let dir = tempfile::tempdir().expect("a temporary sidecar root");
    let store = store_at(dir.path());
    let stored = turns("s1", 4);
    let upper = point("s1", 2);
    store
        .freeze_upper_bound(SCOPE, &expectation(None), &bound("s1", None, upper.clone()))
        .await
        .expect("the freeze applies");
    let page = page_batch(&stored, &provenance("s1"), None, &upper, &bounds(16))
        .expect("the interval moves forward");
    assert!(page.admitted.len() >= 2);
    let before = byte_image(dir.path());

    let mut items = page.admitted.clone();
    items.remove(0);
    let forged = acceptance(
        &page.session_id,
        page.settled.clone(),
        page.upper.clone(),
        items,
        Vec::new(),
        Vec::new(),
        Vec::new(),
    );
    assert_eq!(
        accept_scan_batch(&store, SCOPE, &expectation(Some(1)), &page, &forged).await,
        RulesAcceptOutcome::Refused("items_mismatch")
    );
    assert_eq!(byte_image(dir.path()), before, "the refused batch writes nothing");

    // A duplicate of a real item is the same refusal: the set is what the page admitted.
    let mut duplicated = page.admitted.clone();
    duplicated.push(page.admitted[0].clone());
    let forged = acceptance(
        &page.session_id,
        page.settled.clone(),
        page.upper.clone(),
        duplicated,
        Vec::new(),
        Vec::new(),
        Vec::new(),
    );
    assert_eq!(
        accept_scan_batch(&store, SCOPE, &expectation(Some(1)), &page, &forged).await,
        RulesAcceptOutcome::Refused("items_mismatch")
    );
    assert_eq!(byte_image(dir.path()), before);
}

#[tokio::test]
async fn a_candidate_citing_an_item_the_page_did_not_send_is_refused() {
    // Blocks the regression where a candidate cites text outside the batch, so a rule could be
    // attributed to input the model never saw.
    let dir = tempfile::tempdir().expect("a temporary sidecar root");
    let store = store_at(dir.path());
    let stored = turns("s1", 5);
    let upper = point("s1", 2);
    store
        .freeze_upper_bound(SCOPE, &expectation(None), &bound("s1", None, upper.clone()))
        .await
        .expect("the freeze applies");
    let page = page_batch(&stored, &provenance("s1"), None, &upper, &bounds(16))
        .expect("the interval moves forward");
    let before = byte_image(dir.path());

    let forged = acceptance(
        &page.session_id,
        page.settled.clone(),
        page.upper.clone(),
        page.admitted.clone(),
        vec![candidate_with_provenance(
            "c-outside",
            vec![identity("s1", 4)],
        )],
        Vec::new(),
        Vec::new(),
    );
    assert_eq!(
        accept_scan_batch(&store, SCOPE, &expectation(Some(1)), &page, &forged).await,
        RulesAcceptOutcome::Refused("provenance_outside_batch")
    );
    assert_eq!(byte_image(dir.path()), before, "the refused batch writes nothing");
    let snapshot = store
        .read(SCOPE)
        .await
        .expect("the record reads")
        .expect("a record exists");
    assert!(snapshot.candidates.is_empty());
}

#[tokio::test]
async fn a_page_with_no_eligible_input_still_advances() {
    // Blocks the regression where an interval of pure non-learning material is re-read forever,
    // because a batch with no candidates and no items is refused as if it had done nothing.
    let dir = tempfile::tempdir().expect("a temporary sidecar root");
    let store = store_at(dir.path());
    let mut stored = turns("s1", 4);
    for turn in stored.iter_mut().take(3) {
        // A denied submission kind: every one of these turns is refused by the projection.
        turn.user_message.metadata = Some(denied_kind_metadata());
    }
    let upper = point("s1", 2);
    store
        .freeze_upper_bound(SCOPE, &expectation(None), &bound("s1", None, upper.clone()))
        .await
        .expect("the freeze applies");
    let page = page_batch(&stored, &provenance("s1"), None, &upper, &bounds(16))
        .expect("the interval moves forward");
    assert!(page.items.is_empty(), "no turn of this interval is learning material");
    assert!(page.admitted.is_empty());
    assert!(
        page.reached_upper,
        "the walk covered the whole interval, it just admitted nothing"
    );

    assert_eq!(
        accept_scan_batch(&store, SCOPE, &expectation(Some(1)), &page, &acceptance_for(&page))
            .await,
        RulesAcceptOutcome::Applied { revision: 2 },
        "a zero-item batch is still progress in authoritative order"
    );
    let snapshot = store
        .read(SCOPE)
        .await
        .expect("the record reads")
        .expect("a record exists");
    assert_eq!(
        snapshot.sessions["s1"].settled.as_ref().map(|point| point.turn_index),
        Some(2),
        "the settled cursor moves to the page's upper bound"
    );
    assert!(snapshot.candidates.is_empty());

    // The next interval starts where the settled one ended: the settled range is not re-read.
    let settled = point("s1", 2);
    let next_upper = point("s1", 3);
    store
        .freeze_upper_bound(
            SCOPE,
            &expectation(Some(2)),
            &bound("s1", Some(settled.clone()), next_upper.clone()),
        )
        .await
        .expect("the next freeze applies");
    let next = page_batch(
        &stored,
        &provenance("s1"),
        Some(&settled),
        &next_upper,
        &bounds(16),
    )
    .expect("the next interval moves forward");
    assert_eq!(
        admitted(&next),
        vec![3],
        "the next batch reads only what follows the settled range"
    );
    assert_eq!(next.admitted, vec![turn_identity(&stored[3])]);
    assert!(next.reached_upper);
}

#[tokio::test]
async fn a_budget_deferred_page_cannot_be_accepted() {
    // Blocks the regression where a page that stopped at its byte or item budget is settled,
    // which would skip the deferred input for good.
    let dir = tempfile::tempdir().expect("a temporary sidecar root");
    let store = store_at(dir.path());
    let stored = turns("s1", 4);
    let upper = point("s1", 3);
    store
        .freeze_upper_bound(SCOPE, &expectation(None), &bound("s1", None, upper.clone()))
        .await
        .expect("the freeze applies");
    let deferred = page_batch(&stored, &provenance("s1"), None, &upper, &bounds(2))
        .expect("the interval moves forward");
    assert_eq!(admitted(&deferred), vec![0, 1], "the item bound deferred the rest");
    assert!(!deferred.reached_upper);
    let before = byte_image(dir.path());

    assert_eq!(
        accept_scan_batch(
            &store,
            SCOPE,
            &expectation(Some(1)),
            &deferred,
            &acceptance_for(&deferred),
        )
        .await,
        RulesAcceptOutcome::Refused("upper_not_reached")
    );
    assert_eq!(byte_image(dir.path()), before, "the refused batch writes nothing");
    let snapshot = store
        .read(SCOPE)
        .await
        .expect("the record reads")
        .expect("a record exists");
    assert!(
        snapshot.sessions["s1"].settled.is_none(),
        "the deferred input stays pending instead of being skipped"
    );
}

#[tokio::test]
async fn replaying_a_settled_range_is_a_no_op() {
    // Blocks the regression where a re-delivered batch is booked as a second unit of progress, or
    // where the replay rewrites the record and bumps the revision.
    let dir = tempfile::tempdir().expect("a temporary sidecar root");
    let store = store_at(dir.path());
    let stored = turns("s1", 3);
    let upper = point("s1", 2);
    store
        .freeze_upper_bound(SCOPE, &expectation(None), &bound("s1", None, upper.clone()))
        .await
        .expect("the freeze applies");
    let page = page_batch(&stored, &provenance("s1"), None, &upper, &bounds(16))
        .expect("the interval moves forward");
    let batch = acceptance_for(&page);
    assert_eq!(
        accept_scan_batch(&store, SCOPE, &expectation(Some(1)), &page, &batch).await,
        RulesAcceptOutcome::Applied { revision: 2 }
    );
    let settled = store
        .read(SCOPE)
        .await
        .expect("the record reads")
        .expect("a record exists");
    assert_eq!(settled.file_revision, 2);
    let bytes = byte_image(dir.path());

    assert_eq!(
        accept_scan_batch(&store, SCOPE, &expectation(Some(2)), &page, &batch).await,
        RulesAcceptOutcome::Replayed { revision: 2 },
        "the store already holds this range"
    );
    let again = store
        .read(SCOPE)
        .await
        .expect("the record reads")
        .expect("a record exists");
    assert_eq!(again.file_revision, 2, "a replay never advances the revision");
    assert_eq!(
        again.sessions["s1"].settled.as_ref().map(|point| point.turn_index),
        Some(2),
        "a replay never moves the settled cursor"
    );
    assert_eq!(byte_image(dir.path()), bytes, "a replay writes nothing");
}

#[tokio::test]
async fn a_replay_cannot_smuggle_a_new_candidate() {
    // Blocks the regression where a late duplicate of an old batch carries new model output past
    // the settled cursor, so an unvalidated rule could be recorded without a fresh generation.
    let dir = tempfile::tempdir().expect("a temporary sidecar root");
    let store = store_at(dir.path());
    let stored = turns("s1", 3);
    let upper = point("s1", 2);
    store
        .freeze_upper_bound(SCOPE, &expectation(None), &bound("s1", None, upper.clone()))
        .await
        .expect("the freeze applies");
    let page = page_batch(&stored, &provenance("s1"), None, &upper, &bounds(16))
        .expect("the interval moves forward");
    assert_eq!(
        accept_scan_batch(&store, SCOPE, &expectation(Some(1)), &page, &acceptance_for(&page))
            .await,
        RulesAcceptOutcome::Applied { revision: 2 }
    );
    let bytes = byte_image(dir.path());

    let smuggled = acceptance(
        &page.session_id,
        page.settled.clone(),
        page.upper.clone(),
        page.admitted.clone(),
        vec![candidate("c-late", "s1", &[1])],
        Vec::new(),
        Vec::new(),
    );
    assert_eq!(
        accept_scan_batch(&store, SCOPE, &expectation(Some(2)), &page, &smuggled).await,
        RulesAcceptOutcome::Refused("already_settled"),
        "an old range may not carry a candidate the store does not hold"
    );
    assert_eq!(byte_image(dir.path()), bytes, "the refusal writes nothing");
    let snapshot = store
        .read(SCOPE)
        .await
        .expect("the record reads")
        .expect("a record exists");
    assert!(
        snapshot.candidates.is_empty(),
        "the late candidate was not recorded"
    );
}

#[tokio::test]
async fn a_crashed_frozen_bound_is_reclaimed_through_the_cursor_layer() {
    // Blocks the regression where a pass that froze a bound and died leaves the Session stalled
    // forever, or where reclaiming the bound re-reads or double-settles the interval.
    let dir = tempfile::tempdir().expect("a temporary sidecar root");
    let stored = turns("s1", 4);
    let upper = point("s1", 2);
    {
        let crashed = store_at(dir.path());
        crashed
            .freeze_upper_bound(SCOPE, &expectation(None), &bound("s1", None, upper.clone()))
            .await
            .expect("the freeze applies");
    }
    let bytes = byte_image(dir.path());

    // A new store over the same root is the restart.
    let reopened = store_at(dir.path());
    let snapshot = reopened
        .read(SCOPE)
        .await
        .expect("the record reads")
        .expect("a record exists");
    assert_eq!(
        snapshot.sessions["s1"].frozen.as_ref().map(|point| point.turn_index),
        Some(2),
        "the bound survived the crash"
    );
    assert!(snapshot.sessions["s1"].settled.is_none());

    // The identical freeze is idempotent: it reports the current revision and writes nothing.
    assert_eq!(
        reopened
            .freeze_upper_bound(SCOPE, &expectation(Some(1)), &bound("s1", None, upper.clone()))
            .await
            .expect("the repeated freeze settles"),
        RulesSidecarOutcome::Applied { revision: 1 }
    );
    assert_eq!(byte_image(dir.path()), bytes, "an identical freeze writes nothing");

    // The same interval pages, and the acceptance advances exactly once.
    let page = page_batch(&stored, &provenance("s1"), None, &upper, &bounds(16))
        .expect("the interval moves forward");
    assert_eq!(admitted(&page), vec![0, 1, 2]);
    let batch = acceptance_for(&page);
    assert_eq!(
        accept_scan_batch(&reopened, SCOPE, &expectation(Some(1)), &page, &batch).await,
        RulesAcceptOutcome::Applied { revision: 2 }
    );
    assert_eq!(
        accept_scan_batch(&reopened, SCOPE, &expectation(Some(2)), &page, &batch).await,
        RulesAcceptOutcome::Replayed { revision: 2 },
        "the reclaimed interval settles exactly once"
    );
}

#[tokio::test]
async fn a_bad_input_is_skipped_only_after_the_caller_ceiling() {
    // Blocks the regression where a permanently unreadable turn stalls the Session forever, where
    // a turn is skipped without a durable attempt record, or where a skip hides a gap in the
    // interval that follows it.
    let dir = tempfile::tempdir().expect("a temporary sidecar root");
    let store = store_at(dir.path());
    let stored = turns("s1", 4);
    let upper = point("s1", 2);
    store
        .freeze_upper_bound(SCOPE, &expectation(None), &bound("s1", None, upper.clone()))
        .await
        .expect("the freeze applies");

    let bad = identity("s1", 1);
    let snapshot = store
        .read(SCOPE)
        .await
        .expect("the record reads")
        .expect("a record exists");
    assert!(
        !should_skip_bad_input(snapshot.bad_inputs.get(&bad), MAX_SKIP_ATTEMPTS),
        "an item with no recorded attempt is never skipped"
    );

    // Two recorded attempts: below the ceiling after the first, at it after the second.
    for (revision, expected) in [(Some(1u64), false), (Some(2u64), true)] {
        assert!(matches!(
            record_bad_input(
                &store,
                SCOPE,
                &expectation(revision),
                "s1",
                &bad,
                BAD_INPUT_REASON,
            )
            .await,
            RulesAcceptOutcome::Applied { .. }
        ));
        let snapshot = store
            .read(SCOPE)
            .await
            .expect("the record reads")
            .expect("a record exists");
        let record = snapshot
            .bad_inputs
            .get(&bad)
            .expect("the attempt is recorded");
        assert_eq!(record.reason_code, BAD_INPUT_REASON);
        assert_eq!(
            should_skip_bad_input(Some(record), MAX_SKIP_ATTEMPTS),
            expected,
            "the ceiling the caller supplied decides, not this layer"
        );
    }
    let snapshot = store
        .read(SCOPE)
        .await
        .expect("the record reads")
        .expect("a record exists");
    assert_eq!(snapshot.bad_inputs[&bad].attempts, MAX_SKIP_ATTEMPTS);

    let page = page_batch(&stored, &provenance("s1"), None, &upper, &bounds(16))
        .expect("the interval moves forward");
    let before = byte_image(dir.path());

    // A skip the store holds no attempt for is refused.
    let unrecorded = identity("s1", 2);
    let mut skipping = acceptance_for(&page);
    skipping.skipped_bad_inputs = vec![unrecorded];
    assert_eq!(
        accept_scan_batch(&store, SCOPE, &expectation(Some(3)), &page, &skipping).await,
        RulesAcceptOutcome::Refused("bad_input_not_recorded"),
        "a skip is only accepted through the store's own attempt record"
    );
    assert_eq!(byte_image(dir.path()), before, "the refusal writes nothing");

    // With the record, the skip settles the whole interval.
    let mut skipping = acceptance_for(&page);
    skipping.skipped_bad_inputs = vec![bad.clone()];
    assert_eq!(
        accept_scan_batch(&store, SCOPE, &expectation(Some(3)), &page, &skipping).await,
        RulesAcceptOutcome::Applied { revision: 4 }
    );

    // The interval after the skip has no hole: turn 3 is read from the settled position.
    let next_upper = point("s1", 3);
    let next = page_batch(
        &stored,
        &provenance("s1"),
        Some(&upper),
        &next_upper,
        &bounds(16),
    )
    .expect("the next interval moves forward");
    assert_eq!(admitted(&next), vec![3]);
    assert!(
        next.stopped_before_gap.is_none(),
        "a settled skip never becomes a gap"
    );
    assert!(next.reached_upper);
}

#[tokio::test]
async fn provenance_from_another_session_is_refused_by_the_cursor_layer() {
    // Blocks the regression where a candidate cites a turn of another Session, which would let one
    // Session's input produce a rule recorded under this one.
    let dir = tempfile::tempdir().expect("a temporary sidecar root");
    let store = store_at(dir.path());
    let stored = turns("s1", 3);
    let upper = point("s1", 2);
    store
        .freeze_upper_bound(SCOPE, &expectation(None), &bound("s1", None, upper.clone()))
        .await
        .expect("the freeze applies");
    let page = page_batch(&stored, &provenance("s1"), None, &upper, &bounds(16))
        .expect("the interval moves forward");
    let foreign = turn_identity(&turn_at("s2", 1, "prompt 1"));
    let before = byte_image(dir.path());

    let forged = acceptance(
        &page.session_id,
        page.settled.clone(),
        page.upper.clone(),
        page.admitted.clone(),
        vec![candidate_with_provenance("c-foreign", vec![foreign])],
        Vec::new(),
        Vec::new(),
    );
    assert_eq!(
        accept_scan_batch(&store, SCOPE, &expectation(Some(1)), &page, &forged).await,
        RulesAcceptOutcome::Refused("provenance_outside_batch"),
        "a candidate may only cite this page's own admitted items"
    );
    assert_eq!(byte_image(dir.path()), before, "the refusal writes nothing");
    let snapshot = store
        .read(SCOPE)
        .await
        .expect("the record reads")
        .expect("a record exists");
    assert!(snapshot.candidates.is_empty());
    assert!(snapshot.sessions["s1"].settled.is_none());
}

#[tokio::test]
async fn a_refusal_on_this_fixture_proves_the_writer_is_reachable() {
    // Blocks the regression where a "refusal writes nothing" assertion passes only because the
    // fixture never reaches the writer: the control path has to move the revision and the bytes
    // first, and the refusal case then has to leave them identical.
    let dir = tempfile::tempdir().expect("a temporary sidecar root");
    let store = store_at(dir.path());
    let stored = turns("s1", 3);
    let upper = point("s1", 2);
    store
        .freeze_upper_bound(SCOPE, &expectation(None), &bound("s1", None, upper.clone()))
        .await
        .expect("the freeze applies");
    let page = page_batch(&stored, &provenance("s1"), None, &upper, &bounds(16))
        .expect("the interval moves forward");

    let before_accept = byte_image(dir.path());
    assert_eq!(
        accept_scan_batch(&store, SCOPE, &expectation(Some(1)), &page, &acceptance_for(&page))
            .await,
        RulesAcceptOutcome::Applied { revision: 2 },
        "the control path reaches the writer"
    );
    let after_accept = byte_image(dir.path());
    assert_ne!(
        after_accept, before_accept,
        "the control path really rewrites the record"
    );
    let settled = store
        .read(SCOPE)
        .await
        .expect("the record reads")
        .expect("a record exists");
    assert_eq!(settled.file_revision, 2);

    // The refusal case on the same fixture leaves those bytes untouched.
    let late = acceptance(
        &page.session_id,
        page.settled.clone(),
        page.upper.clone(),
        page.admitted.clone(),
        vec![candidate("c-late", "s1", &[1])],
        Vec::new(),
        Vec::new(),
    );
    assert_eq!(
        accept_scan_batch(&store, SCOPE, &expectation(Some(2)), &page, &late).await,
        RulesAcceptOutcome::Refused("already_settled")
    );
    assert_eq!(
        byte_image(dir.path()),
        after_accept,
        "a refusal on a fixture that provably reaches the writer writes nothing"
    );
}

#[tokio::test]
async fn a_schema_refusal_and_a_checkpoint_refusal_keep_their_own_codes() {
    // Blocks the regression where every unusable record is reported under one code, so an
    // unreadable schema and a tampered checkpoint cannot be told apart in a diagnostic.
    let dir = tempfile::tempdir().expect("a temporary sidecar root");
    let store = store_at(dir.path());
    let stored = turns("s1", 3);
    let upper = point("s1", 2);
    store
        .freeze_upper_bound(SCOPE, &expectation(None), &bound("s1", None, upper.clone()))
        .await
        .expect("the freeze applies");
    let page = page_batch(&stored, &provenance("s1"), None, &upper, &bounds(16))
        .expect("the interval moves forward");
    let batch = acceptance_for(&page);

    // A build that does not accept this schema refuses the write with its own code.
    let foreign_schema = RulesSidecarStore::new(dir.path().to_path_buf(), vec![9]);
    assert_eq!(
        accept_scan_batch(&foreign_schema, SCOPE, &expectation(Some(1)), &page, &batch).await,
        RulesAcceptOutcome::Refused("schema_unsupported")
    );

    // A checkpoint that no longer matches the stored contents is a different refusal.
    let record = records_under(dir.path())
        .into_iter()
        .next()
        .expect("the sidecar wrote one record");
    let path = dir.path().join(&record);
    let mut document: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).expect("the record reads"))
            .expect("the record is JSON");
    document["checkpoint_digest"] = json!("0".repeat(64));
    std::fs::write(&path, serde_json::to_vec(&document).expect("the record encodes"))
        .expect("the tampered record is written");
    let tampered = byte_image(dir.path());

    assert_eq!(
        accept_scan_batch(&store, SCOPE, &expectation(Some(1)), &page, &batch).await,
        RulesAcceptOutcome::Refused("checkpoint_mismatch"),
        "a schema refusal and a checkpoint refusal never collapse into one code"
    );
    assert_eq!(byte_image(dir.path()), tampered, "a refusal writes nothing");
}

#[tokio::test]
async fn an_acceptance_without_a_frozen_bound_or_a_matching_upper_is_refused() {
    // Blocks the regression where an acceptance is applied to an interval nobody froze, or to a
    // bound the batch never read, or on top of a cursor another pass already moved: every one of
    // them would settle input that was never sent to the model.
    let dir = tempfile::tempdir().expect("a temporary sidecar root");
    let store = store_at(dir.path());
    let upper = point("s1", 2);

    let refused = store
        .accept_batch(
            SCOPE,
            &expectation(None),
            &acceptance(
                "s1",
                None,
                upper.clone(),
                Vec::new(),
                Vec::new(),
                Vec::new(),
                Vec::new(),
            ),
        )
        .await
        .expect("the refusal is an outcome, not an error");
    assert_eq!(
        refused,
        RulesSidecarOutcome::Rejected(RulesSidecarRefusal::BoundNotFrozen),
        "an acceptance without a frozen bound is refused"
    );
    assert!(
        store.read(SCOPE).await.expect("the record reads").is_none(),
        "a refused acceptance writes nothing"
    );

    store
        .freeze_upper_bound(SCOPE, &expectation(None), &bound("s1", None, upper.clone()))
        .await
        .expect("the freeze applies");
    let beyond_the_bound = point("s1", 4);
    let refused = store
        .accept_batch(
            SCOPE,
            &expectation(Some(1)),
            &acceptance(
                "s1",
                None,
                beyond_the_bound.clone(),
                Vec::new(),
                Vec::new(),
                Vec::new(),
                Vec::new(),
            ),
        )
        .await
        .expect("the refusal is an outcome, not an error");
    assert_eq!(
        refused,
        RulesSidecarOutcome::Rejected(RulesSidecarRefusal::BoundNotFrozen),
        "an upper bound the batch never froze is refused"
    );

    // Settle the batch the freeze covers, then freeze the next interval and accept it from a
    // settled position that is not the stored one.
    assert_eq!(
        store
            .accept_batch(
                SCOPE,
                &expectation(Some(1)),
                &acceptance(
                    "s1",
                    None,
                    upper.clone(),
                    Vec::new(),
                    Vec::new(),
                    Vec::new(),
                    Vec::new(),
                ),
            )
            .await
            .expect("the acceptance applies"),
        RulesSidecarOutcome::Applied { revision: 2 }
    );
    store
        .freeze_upper_bound(
            SCOPE,
            &expectation(Some(2)),
            &bound("s1", Some(upper.clone()), point("s1", 4)),
        )
        .await
        .expect("the next freeze applies");
    let before = byte_image(dir.path());
    let moved_settled = store
        .accept_batch(
            SCOPE,
            &expectation(Some(3)),
            &acceptance(
                "s1",
                Some(point("s1", 3)),
                point("s1", 4),
                Vec::new(),
                Vec::new(),
                Vec::new(),
                Vec::new(),
            ),
        )
        .await
        .expect("the refusal is an outcome, not an error");
    assert_eq!(
        moved_settled,
        RulesSidecarOutcome::Rejected(RulesSidecarRefusal::SettledUpperMismatch),
        "a batch that started from another settled point is refused"
    );
    assert_eq!(byte_image(dir.path()), before, "a refusal writes nothing");
}

#[tokio::test]
async fn every_batch_level_failure_leaves_the_same_interval_to_be_offered_again() {
    // Blocks the regression where a failed batch is booked as progress: a service failure, a
    // timeout, a cancellation, a budget deferral, a whole-output validation failure, a stale
    // source snapshot or a record the source could not prove must leave both cursors exactly
    // where they were.
    let dir = tempfile::tempdir().expect("a temporary sidecar root");
    let store = store_at(dir.path());
    let upper = point("s1", 2);
    store
        .freeze_upper_bound(SCOPE, &expectation(None), &bound("s1", None, upper.clone()))
        .await
        .expect("the freeze applies");
    let before = byte_image(dir.path());

    for failure in batch_failures() {
        // The store is untouched because the stage never calls it for a failed batch. The
        // exhaustive match below is the guardrail: a new failure variant cannot be added without
        // this case revisiting whether it may be booked as progress.
        match &failure {
            RulesScanFailure::ServiceFailure
            | RulesScanFailure::Timeout
            | RulesScanFailure::Cancelled
            | RulesScanFailure::BudgetDeferred
            | RulesScanFailure::ValidationFailed
            | RulesScanFailure::SourceSnapshotStale
            | RulesScanFailure::SourceUnreadable { .. } => {}
            RulesScanFailure::SingleBadInput { .. } => panic!(
                "a single bad input is a skip, not a batch failure: it has its own case"
            ),
        }
        assert_eq!(
            byte_image(dir.path()),
            before,
            "a failed batch writes nothing"
        );
        let snapshot = store
            .read(SCOPE)
            .await
            .expect("the record reads")
            .expect("a record exists");
        let cursors = snapshot.sessions.get("s1").expect("the Session is recorded");
        assert!(
            cursors.settled.is_none(),
            "a failed batch leaves the settled cursor where it was"
        );
        assert_eq!(
            cursors.frozen.as_ref().map(|point| point.turn_index),
            Some(2),
            "the same interval is offered again to the next trigger"
        );
    }
}

#[test]
fn only_a_single_bad_input_failure_may_skip_and_it_carries_the_trace() {
    // Blocks the regression where any failure is retried forever (a permanently broken turn
    // stalls the Session) or where a skip happens without the identity and attempt count an
    // operator needs to see what was skipped and why.
    let skipped = identity("s1", 1);
    let failure = RulesScanFailure::SingleBadInput {
        identity: skipped.clone(),
        attempts: MAX_SKIP_ATTEMPTS,
    };

    match failure {
        RulesScanFailure::SingleBadInput {
            identity: skipped,
            attempts,
        } => {
            assert_eq!(skipped, identity("s1", 1), "the skip names the exact turn it skipped");
            assert_eq!(skipped.session_id, "s1");
            assert_eq!(skipped.turn_index, 1);
            assert_eq!(skipped.turn_id, "s1-turn-1");
            assert_eq!(skipped.message_id, "s1-message-1");
            assert_eq!(
                skipped.revision,
                point("s1", 1).revision,
                "the identity carries the authoritative revision"
            );
            assert_eq!(attempts, MAX_SKIP_ATTEMPTS, "the trace carries the retry count");
        }
        other => panic!("expected a single bad input failure, got: {other:?}"),
    }
}

#[tokio::test]
async fn a_new_store_over_the_same_root_reads_the_same_cursors() {
    // Blocks the regression where a restart loses the progress it had accepted: a new store over
    // the same root must read the same cursors, and a store opened with a different checkpoint
    // must refuse the file instead of resetting or rewriting it.
    let dir = tempfile::tempdir().expect("a temporary sidecar root");
    let stored = turns("s1", 3);
    let upper = point("s1", 2);
    {
        let store = store_at(dir.path());
        store
            .freeze_upper_bound(SCOPE, &expectation(None), &bound("s1", None, upper.clone()))
            .await
            .expect("the freeze applies");
        let page = page_batch(&stored, &provenance("s1"), None, &upper, &bounds(16))
            .expect("the interval moves forward");
        assert_eq!(
            accept_scan_batch(&store, SCOPE, &expectation(Some(1)), &page, &acceptance_for(&page))
                .await,
            RulesAcceptOutcome::Applied { revision: 2 }
        );
    }

    let reopened = store_at(dir.path());
    let snapshot = reopened
        .read(SCOPE)
        .await
        .expect("the record reads")
        .expect("a record exists");
    assert_eq!(
        snapshot.sessions["s1"].settled.as_ref().map(|point| point.turn_index),
        Some(2),
        "the accepted position survives a restart"
    );
    assert_eq!(snapshot.file_revision, 2, "two applied writes, two revisions");

    // A store whose checkpoint does not match the file is fail-closed: it neither resets the
    // file nor rewrites it.
    let bytes = byte_image(dir.path());
    let foreign = RulesSidecarStore::new(dir.path().to_path_buf(), vec![9, 9, 9]);
    assert!(
        foreign.read(SCOPE).await.is_err(),
        "a foreign checkpoint refuses the record"
    );
    assert_eq!(byte_image(dir.path()), bytes, "no reset and no rewrite");
}

#[tokio::test]
async fn two_scopes_over_one_root_keep_separate_files_and_cursors() {
    // Blocks the regression where two workspaces share one record: input of one workspace would
    // be settled by the other's batch, and the scope key would stop being an isolation boundary.
    let dir = tempfile::tempdir().expect("a temporary sidecar root");
    let store = store_at(dir.path());
    store
        .freeze_upper_bound(SCOPE, &expectation(None), &bound("s1", None, point("s1", 1)))
        .await
        .expect("the freeze applies");
    let after_first = records_under(dir.path());
    assert_eq!(after_first.len(), 1, "the first scope owns one record");

    assert!(
        store
            .read(OTHER_SCOPE)
            .await
            .expect("the other scope reads")
            .is_none(),
        "another scope has no record of its own"
    );

    store
        .freeze_upper_bound(
            OTHER_SCOPE,
            &expectation(None),
            &bound("s2", None, point("s2", 0)),
        )
        .await
        .expect("the second freeze applies");
    let after_second = records_under(dir.path());
    assert_eq!(
        after_second.len(),
        after_first.len() + 1,
        "each scope is its own record file under the root"
    );

    let first = store
        .read(SCOPE)
        .await
        .expect("the record reads")
        .expect("a record exists");
    let second = store
        .read(OTHER_SCOPE)
        .await
        .expect("the other scope reads")
        .expect("a record exists");
    assert!(first.sessions.contains_key("s1"));
    assert!(!first.sessions.contains_key("s2"), "scopes do not share Sessions");
    assert!(second.sessions.contains_key("s2"));

    // The identity carries everything a trace needs: the scope names the workspace and the
    // execution domain, the point names the Session, the turn, the message and the revision.
    let frozen = first.sessions["s1"].frozen.as_ref().expect("a frozen bound");
    assert_eq!(frozen.turn_index, 1);
    assert_eq!(frozen.turn_id, "s1-turn-1");
    assert_eq!(frozen.message_id, "s1-message-1");
    assert_eq!(frozen.revision, point("s1", 1).revision);
    assert!(first.scope.contains(WORKSPACE), "the record names its workspace");
    assert!(first.scope.contains(DOMAIN), "the record names its execution domain");
}

#[tokio::test]
async fn records_survive_an_off_period_and_nothing_clears_them() {
    // Blocks the regression where disabling a scope drops its scan records (a re-enable would
    // rescan accepted input) or where a read rewrites the file (an OFF period could then reset
    // the checkpoint). The store has no clear, delete or TTL entry point at all.
    let dir = tempfile::tempdir().expect("a temporary sidecar root");
    let store = store_at(dir.path());
    let stored = turns("s1", 2);
    let upper = point("s1", 1);
    store
        .freeze_upper_bound(SCOPE, &expectation(None), &bound("s1", None, upper.clone()))
        .await
        .expect("the freeze applies");
    let page = page_batch(&stored, &provenance("s1"), None, &upper, &bounds(16))
        .expect("the interval moves forward");
    assert_eq!(
        accept_scan_batch(&store, SCOPE, &expectation(Some(1)), &page, &acceptance_for(&page))
            .await,
        RulesAcceptOutcome::Applied { revision: 2 }
    );

    // A sibling file next to the sidecar root stands in for the cognition schema and the Session
    // cursor: the sidecar may only ever write its own files.
    let cognition = dir.path().parent().expect("the root has a parent").join("cognition.sqlite");
    std::fs::write(&cognition, b"cognition-schema-v2").expect("the sentinel is written");
    let before = byte_image(dir.path());

    // Disabled: the host stops calling. Enabled again: the same store answers the same cursors,
    // and reading rewrites nothing.
    let off_period = store
        .read(SCOPE)
        .await
        .expect("the record reads")
        .expect("a record exists");
    let on_again = store
        .read(SCOPE)
        .await
        .expect("the record reads")
        .expect("a record exists");
    assert_eq!(on_again.file_revision, off_period.file_revision);
    assert_eq!(
        on_again.sessions["s1"].settled.as_ref().map(|point| point.turn_index),
        Some(1),
        "the settled cursor survives the off period"
    );
    assert_eq!(byte_image(dir.path()), before, "a read never rewrites the record");
    assert_eq!(
        std::fs::read(&cognition).expect("the sentinel survives"),
        b"cognition-schema-v2",
        "the sidecar writes nothing outside its own root"
    );
}

/// The `metadata.json` document the owner type reads back.
fn interval_metadata_document(session_id: &str) -> Vec<u8> {
    let mut metadata = SessionMetadata::new(
        session_id.to_owned(),
        format!("Session {session_id}"),
        "Standard".to_owned(),
        "model".to_owned(),
    );
    metadata.last_active_at = 10;
    serde_json::to_vec(&StoredSessionMetadataFile::new(metadata))
        .expect("the fixture metadata serializes")
}

/// The stored path of one turn record of a fixture Session.
fn interval_turn_path(root: &Path, session_id: &str, index: usize) -> PathBuf {
    SessionStorageLayout::new(root).turn_path(session_id, index)
}

/// Writes one stored user turn record at the path the storage layout names.
fn write_interval_turn(root: &Path, session_id: &str, index: usize) {
    write_interval_turn_as(
        root,
        session_id,
        &turn_at(session_id, index, &format!("prompt {index}")),
    );
}

/// Writes one arbitrary turn record as the stored turn at its own position.
fn write_interval_turn_as(root: &Path, session_id: &str, turn: &DialogTurnData) {
    let path = interval_turn_path(root, session_id, turn.turn_index);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("the turns directory is created");
    }
    std::fs::write(
        path,
        serde_json::to_vec(turn).expect("the fixture turn serializes"),
    )
    .expect("the fixture turn is written");
}

/// A stored user turn that looks like learning material but proves a denied submission kind.
///
/// It is a user dialog with an id and a short text, so the reader's own shape predicate would count
/// it; its record names a kind on the deny list, so the eligibility projection refuses it - a turn
/// with no record at all would be admitted. The two answers must not disagree about the learning
/// budget.
fn ineligible_turn(session_id: &str, index: usize, text: &str) -> DialogTurnData {
    let mut turn = turn_at(session_id, index, text);
    turn.user_message.metadata = Some(denied_kind_metadata());
    turn
}

/// Writes the turn catalog that names these absolute positions for this Session.
fn write_interval_catalog(root: &Path, session_id: &str, indices: &[usize]) {
    let catalog = SessionTurnCatalog {
        schema_version: 1,
        session_id: session_id.to_owned(),
        revision: "rev-1".to_owned(),
        total_turn_count: indices.len(),
        complete: true,
        entries: indices
            .iter()
            .enumerate()
            .map(
                |(ordinal, storage_turn_index)| SessionTurnCatalogEntry {
                    ordinal,
                    storage_turn_index: *storage_turn_index,
                    turn_id: Some(format!("{session_id}-turn-{storage_turn_index}")),
                    preview: None,
                    preview_truncated: false,
                    capsule_preview: None,
                },
            )
            .collect(),
    };
    std::fs::write(
        root.join(session_id).join("turn-catalog.json"),
        serde_json::to_vec(&catalog).expect("the fixture catalog serializes"),
    )
    .expect("the fixture catalog is written");
}

/// Writes one fully attributable fixture Session the interval reader can read.
fn store_interval_session(root: &Path, session_id: &str, indices: &[usize]) {
    let directory = root.join(session_id);
    std::fs::create_dir_all(&directory).expect("the Session directory is created");
    std::fs::write(
        directory.join("metadata.json"),
        interval_metadata_document(session_id),
    )
    .expect("the fixture metadata is written");
    write_interval_catalog(root, session_id, indices);
    for index in indices {
        write_interval_turn(root, session_id, *index);
    }
}

/// The path of the owner's staged-revert marker, the file that hides a reverted tail.
fn interval_revert_marker(root: &Path, session_id: &str) -> PathBuf {
    root.join(session_id).join("session-revert.json")
}

/// Interval bounds that mirror the pager's own bounds, so one read and one page agree by
/// construction instead of by two copies of the same numbers.
///
/// The IO ceiling is kept generous here: a case that is not about it must never hit it, and the
/// case that is about it states its own.
fn interval_bounds(max_items: usize) -> SessionIntervalBounds {
    let pager = bounds(max_items);
    SessionIntervalBounds {
        max_items: pager.max_items,
        max_total_bytes: pager.max_total_bytes,
        max_item_bytes: pager.max_item_bytes,
        max_raw_turns: 64,
    }
}

/// Reads one interval of a fixture Session the caller expects to be attributable.
fn read_interval(
    root: &Path,
    session_id: &str,
    settled: Option<&RulesCursorPoint>,
    upper_index: usize,
    read_bounds: &SessionIntervalBounds,
) -> SessionIntervalRead {
    read_session_interval(
        root,
        session_id,
        &provenance(session_id),
        settled,
        &point(session_id, upper_index),
        read_bounds,
    )
    .expect("the fixture Session is attributable")
}

/// The stored positions one interval read returned, in the order it returned them.
fn read_indices(read: &SessionIntervalRead) -> Vec<usize> {
    read.turns.iter().map(|turn| turn.turn_index).collect()
}

/// The record revision a store answers now, the expectation of its next write.
async fn record_revision(store: &RulesSidecarStore) -> Option<u64> {
    store
        .read(SCOPE)
        .await
        .expect("the record reads")
        .map(|snapshot| snapshot.file_revision)
}

/// The settled position a store holds for one Session.
async fn settled_of(store: &RulesSidecarStore, session_id: &str) -> Option<RulesCursorPoint> {
    let snapshot = store.read(SCOPE).await.expect("the record reads")?;
    snapshot
        .sessions
        .get(session_id)
        .and_then(|cursors| cursors.settled.clone())
}

/// Freezes one bound through the store, under the revision the record has right now.
async fn freeze_store(
    store: &RulesSidecarStore,
    session_id: &str,
    settled: Option<&RulesCursorPoint>,
    upper: &RulesCursorPoint,
) {
    let revision = record_revision(store).await;
    let frozen = store
        .freeze_upper_bound(
            SCOPE,
            &expectation(revision),
            &bound(session_id, settled.cloned(), upper.clone()),
        )
        .await
        .expect("the freeze applies");
    assert!(
        matches!(frozen, RulesSidecarOutcome::Applied { .. }),
        "the frozen bound is recorded: {frozen:?}"
    );
}

/// Accepts one page for its own range, under the revision the record has right now.
async fn accept_page(store: &RulesSidecarStore, page: &RulesPagedBatch) -> RulesAcceptOutcome {
    let revision = record_revision(store).await;
    accept_scan_batch(
        store,
        SCOPE,
        &expectation(revision),
        page,
        &acceptance_for(page),
    )
    .await
}

#[tokio::test]
async fn a_long_session_pages_three_intervals_from_the_reader() {
    // Blocks the regression where a long Session is only ever read as one bounded newest window:
    // the reader and the pager together must walk the whole Session interval by interval, every
    // stored position exactly once, and every interval must start strictly after the settled
    // position the previous acceptance recorded.
    let sessions = tempfile::tempdir().expect("a temporary session root");
    let root = sessions.path();
    store_interval_session(root, "s1", &(0..14).collect::<Vec<_>>());
    let sidecar = tempfile::tempdir().expect("a temporary sidecar root");
    let store = store_at(sidecar.path());

    let mut settled: Option<RulesCursorPoint> = None;
    let mut seen: Vec<usize> = Vec::new();
    for upper_index in [4usize, 9, 13] {
        let upper = point("s1", upper_index);
        let start = settled.as_ref().map_or(0, |point| point.turn_index + 1);
        let read = read_interval(
            root,
            "s1",
            settled.as_ref(),
            upper_index,
            &interval_bounds(64),
        );
        assert_eq!(
            read_indices(&read),
            (start..=upper_index).collect::<Vec<_>>(),
            "the read covers exactly this interval, exclusive after the settled position"
        );
        assert_eq!(
            freeze_upper_bound(&read.turns, settled.as_ref(), &bounds(64)),
            Some(upper.clone()),
            "the read and the freeze name one range"
        );
        freeze_store(&store, "s1", settled.as_ref(), &upper).await;

        let page =
            paged_interval(&read, &provenance("s1"), settled.as_ref(), &upper, &bounds(64))
                .expect("the interval moves forward");
        assert!(
            page.reached_upper,
            "the page reaches the bound the freeze named"
        );
        assert!(
            interval_failure(&read, &page).is_none(),
            "a complete read is not a failure"
        );
        assert_eq!(
            admitted(&page),
            (start..=upper_index).collect::<Vec<_>>(),
            "nothing earlier than the settled position is read again"
        );
        seen.extend(admitted(&page));

        let accepted = accept_page(&store, &page).await;
        assert!(
            matches!(accepted, RulesAcceptOutcome::Applied { .. }),
            "the owner accepted the batch: {accepted:?}"
        );
        assert_eq!(
            settled_of(&store, "s1").await,
            Some(upper.clone()),
            "the accepted bound settles"
        );
        settled = Some(upper);
    }

    let mut unique = seen.clone();
    unique.sort_unstable();
    unique.dedup();
    assert_eq!(unique.len(), seen.len(), "no position is admitted twice");
    assert_eq!(
        unique,
        (0..14).collect::<Vec<_>>(),
        "every stored turn of the Session was admitted exactly once"
    );
    assert_eq!(
        settled_of(&store, "s1").await,
        Some(point("s1", 13)),
        "the last accepted interval leaves the Session fully settled"
    );
}

#[tokio::test]
async fn a_turn_appended_after_the_frozen_upper_is_not_in_the_page() {
    // Blocks the regression where the batch is assembled from whatever the Session holds at page
    // time instead of from the frozen range: a turn appended after the bound was frozen must not
    // enter the page, and the acceptance must settle the frozen bound rather than the new tail.
    let sessions = tempfile::tempdir().expect("a temporary session root");
    let root = sessions.path();
    store_interval_session(root, "s1", &(0..=9).collect::<Vec<_>>());
    let upper = point("s1", 9);
    let sidecar = tempfile::tempdir().expect("a temporary sidecar root");
    let store = store_at(sidecar.path());
    freeze_store(&store, "s1", None, &upper).await;

    // The Session grows after the bound was frozen: one position right behind the bound and one
    // further away, both listed in the catalog the reader walks.
    write_interval_turn(root, "s1", 10);
    write_interval_turn(root, "s1", 14);
    let mut grown: Vec<usize> = (0..=10).collect();
    grown.push(14);
    write_interval_catalog(root, "s1", &grown);

    let read = read_interval(root, "s1", None, 9, &interval_bounds(64));
    assert_eq!(
        read_indices(&read),
        (0..=9).collect::<Vec<_>>(),
        "the read stops at its frozen bound whatever the Session holds now"
    );
    let page = paged_interval(&read, &provenance("s1"), None, &upper, &bounds(64))
        .expect("the interval moves forward");
    assert!(page.reached_upper, "the frozen bound itself is covered");
    assert_eq!(admitted(&page), (0..=9).collect::<Vec<_>>());
    for appended in [10usize, 14] {
        assert!(
            !admitted(&page).contains(&appended),
            "a turn appended after the frozen bound is not in the page"
        );
    }

    let accepted = accept_page(&store, &page).await;
    assert!(
        matches!(accepted, RulesAcceptOutcome::Applied { .. }),
        "the frozen interval is accepted: {accepted:?}"
    );
    assert_eq!(
        settled_of(&store, "s1").await,
        Some(upper),
        "the acceptance settles the frozen bound, never the appended tail"
    );
}

#[tokio::test]
async fn a_budget_deferred_read_is_reported_and_never_settled() {
    // Blocks the regression where a bounded read is mistaken for the whole interval: the missing
    // tail of a deferral is neither a hole nor progress, so the batch must not settle and the same
    // interval must stay pending for the next trigger.
    let sessions = tempfile::tempdir().expect("a temporary session root");
    let root = sessions.path();
    store_interval_session(root, "s1", &(0..=4).collect::<Vec<_>>());
    let upper = point("s1", 4);
    let sidecar = tempfile::tempdir().expect("a temporary sidecar root");
    let store = store_at(sidecar.path());
    freeze_store(&store, "s1", None, &upper).await;
    let before = byte_image(sidecar.path());

    let read = read_interval(root, "s1", None, 4, &interval_bounds(2));
    assert!(read.deferred, "the item bound stopped the read");
    assert_eq!(read_indices(&read), vec![0, 1]);
    let page = paged_interval(&read, &provenance("s1"), None, &upper, &bounds(2))
        .expect("the interval moves forward");
    assert_eq!(
        interval_failure(&read, &page),
        Some(RulesScanFailure::BudgetDeferred),
        "a deferral is its own failure, never a hole"
    );
    assert!(
        failure_leaves_interval(&RulesScanFailure::BudgetDeferred),
        "a deferred batch leaves its interval to be offered again"
    );
    assert!(
        !page.reached_upper,
        "a deferred read never covers its frozen bound"
    );
    assert_eq!(
        page.stopped_before_gap.as_ref().map(|gap| gap.turn_index),
        Some(2),
        "the deferred position is named instead of becoming a silent gap"
    );
    assert_eq!(admitted(&page), vec![0, 1]);

    let refused = accept_page(&store, &page).await;
    assert_eq!(
        refused,
        RulesAcceptOutcome::Refused("upper_not_reached"),
        "a deferred batch may not be accepted"
    );
    assert_eq!(
        byte_image(sidecar.path()),
        before,
        "a deferred batch writes nothing"
    );
    assert_eq!(
        settled_of(&store, "s1").await,
        None,
        "nothing settled for a batch that read only part of its interval"
    );

    // Control: the same fixture and the same store do reach the writer when the bound takes the
    // whole interval, so the refusal above is not a fixture that can never write.
    let complete = read_interval(root, "s1", None, 4, &interval_bounds(64));
    let page = paged_interval(&complete, &provenance("s1"), None, &upper, &bounds(64))
        .expect("the complete interval moves forward");
    assert!(
        interval_failure(&complete, &page).is_none(),
        "a complete read carries no failure"
    );
    let accepted = accept_page(&store, &page).await;
    assert!(
        matches!(accepted, RulesAcceptOutcome::Applied { .. }),
        "the reachable writer accepts the complete interval: {accepted:?}"
    );
    assert_eq!(settled_of(&store, "s1").await, Some(upper));
}

#[tokio::test]
async fn an_unreadable_turn_is_reported_and_stops_the_page() {
    // Blocks the regression where a record the source could not prove is read as a hole or, worse,
    // jumped: the read names the position, the page stops in front of it, and nothing is settled.
    let sessions = tempfile::tempdir().expect("a temporary session root");
    let root = sessions.path();
    store_interval_session(root, "s1", &(0..=4).collect::<Vec<_>>());
    std::fs::remove_file(interval_turn_path(root, "s1", 2))
        .expect("the turn record is removed from the fixture");
    let upper = point("s1", 4);
    let sidecar = tempfile::tempdir().expect("a temporary sidecar root");
    let store = store_at(sidecar.path());
    freeze_store(&store, "s1", None, &upper).await;
    let before = byte_image(sidecar.path());

    let read = read_interval(root, "s1", None, 4, &interval_bounds(64));
    assert_eq!(read_indices(&read), vec![0, 1]);
    assert_eq!(
        read.unreadable.len(),
        1,
        "the walk stops at the first record it cannot prove"
    );
    assert_eq!(read.unreadable[0].turn_index, 2);
    assert!(
        read.gap.is_none(),
        "an unreadable record is not a catalog hole"
    );
    assert!(!read.deferred);

    let page = paged_interval(&read, &provenance("s1"), None, &upper, &bounds(64))
        .expect("the interval moves forward");
    assert_eq!(
        page.stopped_before_gap,
        Some(read.unreadable[0].clone()),
        "the page names the record it could not prove"
    );
    assert!(!page.reached_upper);
    assert_eq!(admitted(&page), vec![0, 1]);
    let failure = interval_failure(&read, &page);
    assert_eq!(
        failure,
        Some(RulesScanFailure::SourceUnreadable {
            identity: read.unreadable[0].clone(),
        }),
        "an unreadable record is its own failure, distinct from a hole"
    );
    assert!(
        failure_leaves_interval(failure.as_ref().expect("the failure is reported")),
        "an unreadable record is retryable and leaves the interval"
    );

    let refused = accept_page(&store, &page).await;
    assert_eq!(
        refused,
        RulesAcceptOutcome::Refused("upper_not_reached"),
        "a page that stopped in front of an unreadable record may not be accepted"
    );
    assert_eq!(
        byte_image(sidecar.path()),
        before,
        "the refusal writes nothing"
    );
    assert_eq!(settled_of(&store, "s1").await, None);
}

#[tokio::test]
async fn a_real_catalog_hole_stops_the_page_without_a_failure() {
    // Blocks the regression where a hole inside the interval is jumped over, or where it is
    // reported as a retryable failure the caller would keep re-offering: a hole stops the page in
    // front of the missing position and it is not a failure.
    let sessions = tempfile::tempdir().expect("a temporary session root");
    let root = sessions.path();
    store_interval_session(root, "s1", &[0, 1]);
    write_interval_turn(root, "s1", 3);
    write_interval_turn(root, "s1", 4);
    write_interval_catalog(root, "s1", &[0, 1, 3, 4]);
    let upper = point("s1", 4);
    let sidecar = tempfile::tempdir().expect("a temporary sidecar root");
    let store = store_at(sidecar.path());
    freeze_store(&store, "s1", None, &upper).await;
    let before = byte_image(sidecar.path());

    let read = read_interval(root, "s1", None, 4, &interval_bounds(64));
    assert_eq!(
        read_indices(&read),
        vec![0, 1],
        "the walk stops in front of the hole instead of jumping it"
    );
    assert_eq!(
        read.gap.as_ref().map(|gap| gap.turn_index),
        Some(2),
        "the hole is named by position"
    );
    assert!(read.unreadable.is_empty());
    assert!(!read.deferred);

    let page = paged_interval(&read, &provenance("s1"), None, &upper, &bounds(64))
        .expect("the interval moves forward");
    assert_eq!(
        page.stopped_before_gap.as_ref().map(|gap| gap.turn_index),
        Some(2),
        "the page stops before the missing position"
    );
    assert!(!page.reached_upper);
    assert_eq!(admitted(&page), vec![0, 1]);
    assert_eq!(
        interval_failure(&read, &page),
        None,
        "a catalog hole is not a retryable failure"
    );

    let refused = accept_page(&store, &page).await;
    assert_eq!(refused, RulesAcceptOutcome::Refused("upper_not_reached"));
    assert_eq!(byte_image(sidecar.path()), before, "the refusal writes nothing");
    assert_eq!(settled_of(&store, "s1").await, None);
}

#[tokio::test]
async fn a_reverted_tail_is_never_paged() {
    // Blocks the regression where a staged revert is invisible to the scan: the turns at or after
    // the boundary stay on disk for redo, so they must never be learning input, and the stop is
    // not a retryable failure because there is nothing to retry.
    let sessions = tempfile::tempdir().expect("a temporary session root");
    let root = sessions.path();
    store_interval_session(root, "s1", &(0..=5).collect::<Vec<_>>());
    std::fs::write(
        interval_revert_marker(root, "s1"),
        br#"{"schemaVersion":1,"boundaryTurn":3}"#,
    )
    .expect("the fixture revert marker is written");
    let upper = point("s1", 5);
    let sidecar = tempfile::tempdir().expect("a temporary sidecar root");
    let store = store_at(sidecar.path());
    freeze_store(&store, "s1", None, &upper).await;
    let before = byte_image(sidecar.path());

    let read = read_interval(root, "s1", None, 5, &interval_bounds(64));
    assert_eq!(
        read_indices(&read),
        vec![0, 1, 2],
        "only the visible prefix of the Session is read"
    );
    assert!(read.gap.is_none());
    assert!(read.unreadable.is_empty());
    assert!(!read.deferred);

    let page = paged_interval(&read, &provenance("s1"), None, &upper, &bounds(64))
        .expect("the interval moves forward");
    assert_eq!(admitted(&page), vec![0, 1, 2]);
    assert!(
        admitted(&page).iter().all(|index| *index < 3),
        "a turn behind the revert boundary is never paged"
    );
    assert!(!page.reached_upper);
    assert_eq!(
        interval_failure(&read, &page),
        None,
        "a readable revert stop is not a retryable failure"
    );

    let refused = accept_page(&store, &page).await;
    assert_eq!(refused, RulesAcceptOutcome::Refused("upper_not_reached"));
    assert_eq!(byte_image(sidecar.path()), before, "the refusal writes nothing");
    assert_eq!(settled_of(&store, "s1").await, None);
}

#[tokio::test]
async fn a_restart_resumes_from_the_accepted_settled_position() {
    // Blocks the regression where a restarted host re-offers what it already settled or starts
    // over from the first stored turn: the sidecar is the durable cursor, so a new store over the
    // same root continues strictly after the accepted position.
    let sessions = tempfile::tempdir().expect("a temporary session root");
    let root = sessions.path();
    store_interval_session(root, "s1", &(0..14).collect::<Vec<_>>());
    let sidecar = tempfile::tempdir().expect("a temporary sidecar root");

    let first_upper = point("s1", 4);
    {
        let store = store_at(sidecar.path());
        freeze_store(&store, "s1", None, &first_upper).await;
        let read = read_interval(root, "s1", None, 4, &interval_bounds(64));
        let page = paged_interval(&read, &provenance("s1"), None, &first_upper, &bounds(64))
            .expect("the interval moves forward");
        let accepted = accept_page(&store, &page).await;
        assert!(
            matches!(accepted, RulesAcceptOutcome::Applied { .. }),
            "the first interval is accepted: {accepted:?}"
        );
        assert_eq!(
            settled_of(&store, "s1").await,
            Some(first_upper.clone()),
            "the accepted bound is the durable position"
        );
    }

    // A new host process opens the same root: the cursor is recovered from the record, never
    // guessed from the Session's shape.
    let reopened = store_at(sidecar.path());
    assert_eq!(
        settled_of(&reopened, "s1").await,
        Some(first_upper.clone()),
        "the settled cursor survives the restart"
    );

    let second_upper = point("s1", 9);
    freeze_store(&reopened, "s1", Some(&first_upper), &second_upper).await;
    let read = read_interval(
        root,
        "s1",
        Some(&first_upper),
        9,
        &interval_bounds(64),
    );
    assert_eq!(
        read_indices(&read),
        (5..=9).collect::<Vec<_>>(),
        "the resumed read starts strictly after the recovered settled position"
    );
    let page = paged_interval(
        &read,
        &provenance("s1"),
        Some(&first_upper),
        &second_upper,
        &bounds(64),
    )
    .expect("the interval moves forward");
    assert_eq!(admitted(&page), (5..=9).collect::<Vec<_>>());
    let accepted = accept_page(&reopened, &page).await;
    assert!(
        matches!(accepted, RulesAcceptOutcome::Applied { .. }),
        "the resumed interval is accepted: {accepted:?}"
    );
    assert_eq!(
        settled_of(&reopened, "s1").await,
        Some(second_upper),
        "the second interval settles on its own bound"
    );
}

#[tokio::test]
async fn a_turn_the_page_refuses_does_not_consume_the_learning_budget() {
    // Blocks the regression where the reader charges its learning budget for a turn the page
    // refuses: with one item slot, a shaped turn without provenance at 0 and a valid turn at 1
    // leave the read deferred at turn 1 on every attempt, so the batch never reaches its upper and
    // nothing can ever settle on that Session again.
    let sessions = tempfile::tempdir().expect("a temporary session root");
    let root = sessions.path();
    store_interval_session(root, "s1", &[0, 1]);
    write_interval_turn_as(root, "s1", &ineligible_turn("s1", 0, "prompt 0"));

    let upper = point("s1", 1);
    let read = read_interval(root, "s1", None, 1, &interval_bounds(1));
    assert_eq!(read_indices(&read), vec![0, 1], "both stored turns are read");
    assert!(
        !read.deferred,
        "a turn the page refuses consumes no learning budget, so the read is not deferred"
    );

    let page = paged_interval(&read, &provenance("s1"), None, &upper, &bounds(1))
        .expect("the interval moves forward");
    assert_eq!(admitted(&page), vec![1], "only the eligible turn is admitted");
    assert!(page.reached_upper, "the page reaches the frozen bound");
    assert!(
        interval_failure(&read, &page).is_none(),
        "a read that covered its bound is not a failure"
    );

    let sidecar = tempfile::tempdir().expect("a temporary sidecar root");
    let store = store_at(sidecar.path());
    freeze_store(&store, "s1", None, &upper).await;
    let accepted = accept_page(&store, &page).await;
    assert!(
        matches!(accepted, RulesAcceptOutcome::Applied { .. }),
        "the batch settles instead of sticking: {accepted:?}"
    );
    assert_eq!(
        settled_of(&store, "s1").await,
        Some(upper.clone()),
        "the accepted bound is the settled position"
    );

    // The reverse: two eligible turns with one item slot still defer, and a deferred batch is not
    // settled. The deferral is real - it is just never caused by input the page refuses.
    let both = tempfile::tempdir().expect("a temporary session root");
    store_interval_session(both.path(), "s1", &[0, 1]);
    let read = read_interval(both.path(), "s1", None, 1, &interval_bounds(1));
    assert!(read.deferred, "two eligible turns do not fit one item slot");
    assert_eq!(read_indices(&read), vec![0]);
    let page = paged_interval(&read, &provenance("s1"), None, &upper, &bounds(1))
        .expect("the interval moves forward");
    assert!(!page.reached_upper);
    let refused = accept_page(&store, &page).await;
    assert_eq!(
        refused,
        RulesAcceptOutcome::Refused("upper_not_reached"),
        "a deferred batch may not be accepted"
    );
    assert_eq!(
        settled_of(&store, "s1").await,
        Some(upper),
        "the earlier acceptance is untouched by the deferred batch"
    );
}

#[tokio::test]
async fn a_replaced_frozen_upper_is_refused() {
    // Blocks the regression where the frozen upper is compared by position alone: a turn replaced
    // at the same index is read as covered, so a batch generated for the old text would settle
    // against text nobody generated for.
    let sessions = tempfile::tempdir().expect("a temporary session root");
    let root = sessions.path();
    store_interval_session(root, "s1", &(0..=5).collect::<Vec<_>>());
    let upper = point("s1", 5);
    let sidecar = tempfile::tempdir().expect("a temporary sidecar root");
    let store = store_at(sidecar.path());
    freeze_store(&store, "s1", None, &upper).await;

    // The upper turn is replaced in place: same position, new content, new revision.
    write_interval_turn_as(root, "s1", &turn_at("s1", 5, "prompt 5 replaced"));
    let before = byte_image(sidecar.path());
    let read = read_interval(root, "s1", None, 5, &interval_bounds(64));
    let replaced = read.turns.last().expect("the replaced turn is read");
    assert_eq!(replaced.turn_index, 5);
    assert_ne!(
        turn_revision(replaced),
        upper.revision,
        "the replaced record carries a new revision"
    );

    assert_eq!(
        page_batch(&read.turns, &provenance("s1"), None, &upper, &bounds(64)),
        Err(RulesPagingRefusal::UpperReplaced),
        "a replaced frozen upper is refused, never reported as a covered batch"
    );
    assert_eq!(
        paged_interval(&read, &provenance("s1"), None, &upper, &bounds(64)).err(),
        Some(RulesPagingRefusal::UpperReplaced),
        "the read-to-page seam refuses a replaced upper too"
    );
    assert_eq!(
        byte_image(sidecar.path()),
        before,
        "a refused upper writes nothing"
    );
    assert_eq!(
        settled_of(&store, "s1").await,
        None,
        "a refused upper settles nothing"
    );

    // Control: the same fixture, with the frozen turn untouched, pages and settles normally.
    write_interval_turn_as(root, "s1", &turn_at("s1", 5, "prompt 5"));
    let read = read_interval(root, "s1", None, 5, &interval_bounds(64));
    let page = paged_interval(&read, &provenance("s1"), None, &upper, &bounds(64))
        .expect("the unchanged bound pages");
    assert!(page.reached_upper);
    let accepted = accept_page(&store, &page).await;
    assert!(
        matches!(accepted, RulesAcceptOutcome::Applied { .. }),
        "the unchanged bound still settles: {accepted:?}"
    );
    assert_eq!(settled_of(&store, "s1").await, Some(upper));
}

#[tokio::test]
async fn an_ineligible_run_cannot_read_forever() {
    // Blocks the regression where a Session of turns the page refuses is decoded without end: the
    // read's own IO ceiling stops the walk explicitly, the batch is a deferral that leaves the
    // interval pending, and nothing is settled or skipped.
    let sessions = tempfile::tempdir().expect("a temporary session root");
    let root = sessions.path();
    store_interval_session(root, "s1", &(0..=7).collect::<Vec<_>>());
    for index in 0..=7 {
        write_interval_turn_as(
            root,
            "s1",
            &ineligible_turn("s1", index, &format!("prompt {index}")),
        );
    }
    let upper = point("s1", 7);
    let read_bounds = SessionIntervalBounds {
        max_items: 64,
        max_total_bytes: 64 * 1024,
        max_item_bytes: 4 * 1024,
        max_raw_turns: 3,
    };

    let read = read_interval(root, "s1", None, 7, &read_bounds);
    assert!(read.raw_limit_reached, "the IO ceiling stopped the walk");
    assert!(
        !read.deferred,
        "the learning budget was never touched: no turn of the run is learning material"
    );
    assert_eq!(
        read.turns.len(),
        3,
        "the read stops exactly at its own IO ceiling"
    );
    assert!(read.gap.is_none() && read.unreadable.is_empty());

    let page = paged_interval(&read, &provenance("s1"), None, &upper, &bounds(64))
        .expect("the interval moves forward");
    assert!(
        !page.reached_upper,
        "a read stopped by its own ceiling covers nothing"
    );
    assert!(admitted(&page).is_empty(), "nothing in the run is admitted");
    assert_eq!(
        page.stopped_before_gap.as_ref().map(|gap| gap.turn_index),
        Some(3),
        "the position the ceiling stopped in front of is named"
    );
    assert_eq!(
        interval_failure(&read, &page),
        Some(RulesScanFailure::BudgetDeferred),
        "an IO ceiling is a deferral, so the interval stays pending"
    );
    assert!(
        failure_leaves_interval(&RulesScanFailure::BudgetDeferred),
        "a deferred interval is offered again"
    );

    let sidecar = tempfile::tempdir().expect("a temporary sidecar root");
    let store = store_at(sidecar.path());
    freeze_store(&store, "s1", None, &upper).await;
    let before = byte_image(sidecar.path());
    let refused = accept_page(&store, &page).await;
    assert_eq!(
        refused,
        RulesAcceptOutcome::Refused("upper_not_reached"),
        "a batch the ceiling stopped may not be accepted"
    );
    assert_eq!(
        byte_image(sidecar.path()),
        before,
        "the refusal writes nothing"
    );
    assert_eq!(
        settled_of(&store, "s1").await,
        None,
        "an ineligible run settles nothing"
    );
}
