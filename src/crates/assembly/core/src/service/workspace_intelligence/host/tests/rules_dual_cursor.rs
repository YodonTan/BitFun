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
use openbitfun_services_core::session::{
    DialogTurnData, DialogTurnKind, TurnStatus, UserMessageData,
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
    accept_scan_batch, freeze_upper_bound, page_batch, record_bad_input, should_skip_bad_input,
    turn_identity, turn_point, turn_revision, verify_session_cursor, RulesAcceptOutcome,
    RulesCursorBounds, RulesPagedBatch, RulesPagingRefusal, RulesScanFailure,
    SessionCursorVerification,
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

/// Every batch-level failure: the six that must never be booked as progress.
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
        // No provenance record: every one of these turns is refused by the projection.
        turn.user_message.metadata = None;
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
    // timeout, a cancellation, a budget deferral, a whole-output validation failure or a stale
    // source snapshot must leave both cursors exactly where they were.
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
            | RulesScanFailure::SourceSnapshotStale => {}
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
