//! User-initiated learning-progress rescan, unit 1: the two store resets.
//!
//! An authorised rescan discards learning **progress** and nothing else. Progress is the read
//! cursor: the sidecar's per-Session settled/frozen positions, its unverifiable marks, its
//! bad-input attempt counters and its excluded-overlong accounting, plus the answer store's
//! per-Session scan cursors and settled-input accounting. The two stores own those documents, so
//! this module performs exactly two store resets, in a stated order, and reports what each one
//! answered:
//!
//! 1. the rules sidecar, whose reset is fenced by the revision it actually holds;
//! 2. the answer store, whose reset keeps every stored answer.
//!
//! It deliberately owns no host, no fence and no test forwarding: the tier, admission and fence
//! decision belong to a later unit, and this function is only reachable through it. It starts no
//! scan, resolves no model, writes nothing inside the workspace repository, and touches no Session
//! storage and no cognition partition. There is no clear, no TTL, no expiry and no garbage
//! collection here or in either store.
//!
//! # Settled semantic: a reset rewinds the read cursor only
//!
//! A reset moves the read cursor back to the first stored input and never rewinds identity. The
//! answer store keeps `next_submission_seq` and every stored answer's `submission_seq` and record
//! content, because an answer id is a stable identity that a later scan must recognise rather than
//! re-mint: re-recording the same answer afterwards is idempotent and keeps its sequence, and a new
//! answer always receives the next value. The sidecar keeps every accepted rule candidate for the
//! same reason - a candidate is a rule, not progress - so a rescan re-reads input and never
//! republishes or loses a rule.
//!
//! # Order, partial results and rollback
//!
//! The sidecar is reset first because it is the one fenced by a caller expectation; if it refuses,
//! the answer store is not attempted at all (`NotAttempted`), so a refused rescan leaves the answer
//! cursor where the rules cursor still points. The answer store is reset second; if it refuses, the
//! report says so and the sidecar stays as it is.
//!
//! This function never claims a rollback: a refusal of the second store after a successful first
//! reset is reported as a partial reset with the refusing store's own code, so the caller can
//! decide what to do instead of reading a rollback that did not happen.
//! # The one product entry (unit 2)
//!
//! [`rescan_rules`] is the entry the product command calls. It resolves this host's scope, refuses
//! anything that is not the `Intelligent` tier, reads the control generation the stores are fenced
//! with, and only then takes this scope's exclusive registration. That registration is the fence:
//! while a pass of this very scope runs, a second rescan answers `scope_busy` without waiting and
//! without touching a store, a draining or stopped host answers `stopping`, and the guard is
//! released on every exit path - the refusal, the success and the panic-free return alike. Another
//! workspace's pass never reaches this step. The entry never starts a scan, never resolves a model
//! and never writes a stage report.

use std::path::Path;

use openbitfun_services_core::workspace_intelligence_rules_answers::{
    reset_scan_progress, AnswersOutcome,
};
use openbitfun_services_core::workspace_intelligence_rules_sidecar::{
    RulesResetOutcome, RulesSidecarExpectation, RulesSidecarStore, RULES_SIDECAR_SCHEMA_VERSION,
};
#[cfg(feature = "agent-runtime")]
use openbitfun_services_core::workspace_intelligence_store::WorkspaceIntelligenceStore;

use crate::infrastructure::PathManager;

use super::scope::WorkspaceControlScope;
#[cfg(feature = "agent-runtime")]
use super::host::{ExclusivePassRefusal, WorkspaceIntelligenceHost, HOST_STOPPING_CODE};
#[cfg(feature = "agent-runtime")]
use super::mode::WorkspaceIntelligenceTier;
#[cfg(feature = "agent-runtime")]
use super::policy::CONTROL_SCHEMA_VERSION;
#[cfg(feature = "agent-runtime")]
use super::scoped_read_io::{observe_local_tier, resolve_scope_handle};

/// What happened to one of the two stores.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RescanStoreState {
    /// The store discarded learning progress and wrote its document once.
    Reset,
    /// The store had nothing to discard, so it wrote nothing.
    AlreadyReset,
    /// The store could not discard progress; it refused and its bytes were left untouched.
    Refused,
    /// The store was not attempted, because the store before it refused.
    NotAttempted,
}

impl RescanStoreState {
    /// Stable machine-readable code, safe for logs and diagnostics.
    pub(crate) fn code(self) -> &'static str {
        match self {
            Self::Reset => "reset",
            Self::AlreadyReset => "already_reset",
            Self::Refused => "refused",
            Self::NotAttempted => "not_attempted",
        }
    }
}

/// What one store answered, in the words that store used.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RescanStoreOutcome {
    /// The classification of this store's answer.
    pub state: RescanStoreState,
    /// The store's own code: `reset`, `already_reset`, or the refusal it answered.
    ///
    /// It is a `String` rather than a fixed set of literals because a refusal code is the refusing
    /// store's, and this module must report it verbatim instead of inventing a table for it.
    pub code: String,
    /// The revision this store ended at, when it reported one and it names a document.
    pub revision: Option<u64>,
}

impl RescanStoreOutcome {
    fn settled(state: RescanStoreState, code: &str, revision: Option<u64>) -> Self {
        Self {
            state,
            code: code.to_owned(),
            revision,
        }
    }

    fn refused(code: &str) -> Self {
        Self::settled(RescanStoreState::Refused, code, None)
    }

    fn not_attempted() -> Self {
        Self::settled(RescanStoreState::NotAttempted, "not_attempted", None)
    }
}

/// What one authorised rescan settled across both stores.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RescanReport {
    /// Overall code: `reset`, `already_reset`, or `partial_reset(<store code>)`.
    pub code: String,
    /// What the rules sidecar answered.
    pub sidecar: RescanStoreOutcome,
    /// What the answer store answered.
    pub answers: RescanStoreOutcome,
}

/// Resets only the learning progress of one already-authorized scope.
///
/// The caller owns the fence and the tier/admission decision; this function performs exactly the
/// two store resets, in the order stated in the module documentation, and reports each outcome
/// without claiming a rollback.
///
/// `sidecar_root` is the injected root of the rules sidecar, and `paths.workspace_intelligence_dir`
/// is the root the answer store lives under. `workspace_id` is the expected workspace identity of
/// the answer document - the scope only selects the file - so a document bound to another workspace
/// is refused rather than reset. `control_generation` is passed through as the sidecar's own
/// expectation fact; this function never interprets it.
///
/// A reset rewinds the read cursor only: every stored answer keeps its id, its sequence and its
/// content, `next_submission_seq` keeps counting, and every accepted rule candidate survives.
pub(crate) async fn reset_learning_progress(
    paths: &PathManager,
    scope: &WorkspaceControlScope,
    workspace_id: &str,
    control_generation: u64,
    sidecar_root: &Path,
) -> RescanReport {
    let scope_id = scope.as_str();
    let sidecar = reset_sidecar(sidecar_root, &scope_id, control_generation).await;
    if sidecar.state == RescanStoreState::Refused {
        // The sidecar is the fenced store and it refused: the answer cursor keeps pointing where
        // the rules cursor still points, so the second store is not attempted at all.
        return RescanReport {
            code: partial_reset(&sidecar.code),
            sidecar,
            answers: RescanStoreOutcome::not_attempted(),
        };
    }
    let answers =
        reset_answers(&paths.workspace_intelligence_dir(), &scope_id, workspace_id).await;
    let code = match answers.state {
        RescanStoreState::Refused => partial_reset(&answers.code),
        _ => match (sidecar.state, answers.state) {
            (RescanStoreState::Reset, _) | (_, RescanStoreState::Reset) => "reset".to_owned(),
            _ => "already_reset".to_owned(),
        },
    };
    RescanReport {
        code,
        sidecar,
        answers,
    }
}

/// The overall code of a rescan one store refused.
fn partial_reset(store_code: &str) -> String {
    format!("partial_reset({store_code})")
}

/// Discards this scope's sidecar learning progress, fenced by the revision it holds.
async fn reset_sidecar(
    root: &Path,
    scope_id: &str,
    control_generation: u64,
) -> RescanStoreOutcome {
    let store = RulesSidecarStore::new(root.to_path_buf(), vec![RULES_SIDECAR_SCHEMA_VERSION]);
    // The expectation is the revision this store really holds, read first: the reset must never
    // overwrite a document a concurrent pass changed between the read and the write.
    let expectation = match store.read(scope_id).await {
        Ok(observed) => RulesSidecarExpectation {
            file_revision: observed.map(|snapshot| snapshot.file_revision),
            control_generation,
        },
        Err(error) => return RescanStoreOutcome::refused(error.code()),
    };
    match store.reset_learning_progress(scope_id, &expectation).await {
        Ok(RulesResetOutcome::Reset { revision }) => RescanStoreOutcome::settled(
            RescanStoreState::Reset,
            "reset",
            Some(revision),
        ),
        Ok(RulesResetOutcome::AlreadyReset { revision }) => {
            RescanStoreOutcome::settled(RescanStoreState::AlreadyReset, "already_reset", revision)
        }
        Ok(RulesResetOutcome::Conflict { observed_revision }) => RescanStoreOutcome::settled(
            RescanStoreState::Refused,
            "conflict",
            observed_revision,
        ),
        Ok(RulesResetOutcome::Rejected(refusal)) => RescanStoreOutcome::refused(refusal.code()),
        Err(error) => RescanStoreOutcome::refused(error.code()),
    }
}

/// Discards this scope's answer scan state, keeping every stored answer and its sequence.
async fn reset_answers(root: &Path, scope_id: &str, workspace_id: &str) -> RescanStoreOutcome {
    match reset_scan_progress(root, scope_id, workspace_id).await {
        Ok(AnswersOutcome::Applied { revision }) => RescanStoreOutcome::settled(
            RescanStoreState::Reset,
            "reset",
            Some(revision),
        ),
        // The answer store answers revision `0` when the scope has no document at all, which is not
        // a revision any document has: a first write starts at one. It is reported as no revision
        // rather than as a document that reached zero.
        Ok(AnswersOutcome::Replayed { revision }) => RescanStoreOutcome::settled(
            RescanStoreState::AlreadyReset,
            "already_reset",
            Some(revision).filter(|revision| *revision > 0),
        ),
        Ok(AnswersOutcome::Rejected(refusal)) => RescanStoreOutcome::refused(refusal.code()),
        // A record outcome cannot come from a reset. If one ever did, the rescan reports a refusal
        // rather than claiming progress it did not make.
        Ok(AnswersOutcome::Recorded { .. }) => {
            RescanStoreOutcome::refused("unexpected_store_outcome")
        }
        Err(error) => RescanStoreOutcome::refused(error.code()),
    }
}


/// The codes this entry answers before either store is attempted.
///
/// They are stable diagnostics for logs and for the caller's own reporting; the classification
/// stays [`RescanStoreState`], and both stores are `NotAttempted` whenever one of these is the
/// answer.
pub(crate) const SCOPE_BUSY_CODE: &str = "scope_busy";
/// The workspace is not on the `Intelligent` tier, so there is nothing to rescan.
pub(crate) const SCOPE_NOT_INTELLIGENT_CODE: &str = "scope_not_intelligent";

impl RescanReport {
    /// A report for a call that was refused before either store was attempted.
    ///
    /// The code is the refusal's own - one of the two above, or the resolver's own
    /// `ScopedTierRefusal` code - and both stores stay `NotAttempted`, so a caller can never
    /// read an admission refusal as progress.
    fn refused(code: &str) -> Self {
        Self {
            code: code.to_owned(),
            sidecar: RescanStoreOutcome::not_attempted(),
            answers: RescanStoreOutcome::not_attempted(),
        }
    }
}

/// The one entry the product command calls: admission, tier, then this scope's registration, then
/// both resets.
///
/// The order is the contract. This host's scope is resolved first, so a scope that cannot be named
/// is refused before anything is read. The tier must be [`WorkspaceIntelligenceTier::Intelligent`]:
/// an off or baseline workspace is refused with [`SCOPE_NOT_INTELLIGENT_CODE`] and nothing is
/// touched, because there is no learning to rescan. The control generation the request is fenced
/// with is read next, from the authoritative control record of that same scope. Only then does the
/// entry take this scope's exclusive registration, so a rescan never overlaps a pass of its own
/// workspace and never discards a cursor that pass is reading: a scope whose own pass is running
/// answers [`SCOPE_BUSY_CODE`] immediately, with both stores `NotAttempted`, and never waits for
/// the guard. The guard is held across both store resets and released on every exit path.
///
/// It starts no scan, resolves no model and writes no stage report: the only writes are the two
/// stores' own single atomic replacements.
#[cfg(feature = "agent-runtime")]
pub(crate) async fn rescan_rules(
    paths: &PathManager,
    host: &WorkspaceIntelligenceHost,
    workspace_id: &str,
    sidecar_root: &Path,
) -> RescanReport {
    let scope = match resolve_scope_handle(paths, workspace_id).await {
        Ok((_control, scope)) => scope,
        Err(refusal) => return RescanReport::refused(refusal.as_str()),
    };
    match observe_local_tier(paths, workspace_id).await {
        Ok(WorkspaceIntelligenceTier::Intelligent) => {}
        Ok(_) => return RescanReport::refused(SCOPE_NOT_INTELLIGENT_CODE),
        Err(refusal) => return RescanReport::refused(refusal.as_str()),
    }
    // The generation the sidecar request is fenced with is the authoritative one, read after the
    // tier proved a record exists. A record that disappeared or became unreadable between the two
    // reads is a refusal, never a guessed generation.
    let scope_id = scope.as_str();
    let control_generation = match WorkspaceIntelligenceStore::new(
        paths.workspace_intelligence_control_dir(),
        vec![CONTROL_SCHEMA_VERSION],
    )
    .read(&scope_id)
    .await
    {
        Ok(Some(record)) => record.control_generation,
        Ok(None) | Err(_) => return RescanReport::refused("control_unavailable"),
    };
    // The scope's registration is taken last and held across both resets, so a rescan can never run
    // beside a pass of its own scope and can never leave the guard behind: the binding drops on
    // every return path. Another workspace's pass never reaches this step.
    let _pass = match host.try_begin_exclusive_pass(&scope_id) {
        Ok(guard) => guard,
        Err(ExclusivePassRefusal::Busy) => return RescanReport::refused(SCOPE_BUSY_CODE),
        Err(ExclusivePassRefusal::Stopping) => return RescanReport::refused(HOST_STOPPING_CODE),
    };
    reset_learning_progress(
        paths,
        &scope,
        workspace_id,
        control_generation,
        sidecar_root,
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(feature = "agent-runtime")]
    use crate::service::workspace_intelligence::host::WorkspaceIntelligenceHost;
    #[cfg(feature = "agent-runtime")]
    use crate::service::workspace_intelligence::scoped_read_io::resolve_scope_handle;
    #[cfg(feature = "agent-runtime")]
    use openbitfun_services_core::workspace_intelligence_host_anchor::HostAnchorStore;
    #[cfg(feature = "agent-runtime")]
    use openbitfun_services_core::workspace_intelligence_store::{
        ControlFieldUpdate, ControlGenerationExpectation, WorkspaceIntelligenceControlPatch,
        WorkspaceIntelligenceStore,
    };
    #[cfg(feature = "agent-runtime")]
    use std::sync::Arc;
    use openbitfun_services_core::workspace_intelligence_rules_answers::{
        freeze_answer_upper, read_answer_shard, read_scan_state, record_answer, AnswerShard,
        TrustedAnswerAuthor, TrustedAnswerRecord, ANSWER_RECORD_SCHEMA_VERSION, ANSWERS_DIRECTORY,
        MAX_BATCH_BYTES,
    };
    use openbitfun_services_core::workspace_intelligence_rules_sidecar::{
        PendingRuleCandidate, RulesBatchAcceptance, RulesCursorPoint, RulesItemIdentity,
        RulesSidecarOutcome,
    };
    use serde_json::Value;
    use std::path::{Path, PathBuf};
    use tempfile::TempDir;

    use crate::service::workspace_intelligence::scope::HostExecutionDomainKey;

    /// The stable workspace identity the answer document is bound to.
    const WORKSPACE: &str = "workspace-a";
    const SESSION: &str = "session-1";
    const GENERATION: u64 = 7;

    fn fixture() -> (TempDir, PathManager) {
        let fixture = tempfile::tempdir().expect("temporary root");
        let paths = PathManager::with_user_root_for_tests(fixture.path().join("user"));
        (fixture, paths)
    }

    fn scope() -> WorkspaceControlScope {
        let host = HostExecutionDomainKey::new("host-1", "desktop").expect("host key");
        WorkspaceControlScope::new(&host, WORKSPACE).expect("scope")
    }

    fn sidecar_root(paths: &PathManager) -> PathBuf {
        paths.workspace_intelligence_rules_sidecar_dir()
    }

    fn answers_root(paths: &PathManager) -> PathBuf {
        paths.workspace_intelligence_dir()
    }

    fn store(root: &Path) -> RulesSidecarStore {
        RulesSidecarStore::new(root.to_path_buf(), vec![RULES_SIDECAR_SCHEMA_VERSION])
    }

    fn expectation(file_revision: Option<u64>) -> RulesSidecarExpectation {
        RulesSidecarExpectation {
            file_revision,
            control_generation: GENERATION,
        }
    }

    fn point(turn_index: usize, revision: char) -> RulesCursorPoint {
        RulesCursorPoint {
            turn_index,
            turn_id: format!("turn-{turn_index}"),
            message_id: format!("message-{turn_index}"),
            revision: revision.to_string().repeat(64),
        }
    }

    fn item_identity(session: &str, turn_index: usize, revision: char) -> RulesItemIdentity {
        RulesItemIdentity {
            session_id: session.to_owned(),
            turn_index,
            turn_id: format!("turn-{turn_index}"),
            message_id: format!("message-{turn_index}"),
            revision: revision.to_string().repeat(64),
        }
    }

    fn answer(answer_id: &str, value: &str) -> TrustedAnswerRecord {
        TrustedAnswerRecord {
            schema_version: ANSWER_RECORD_SCHEMA_VERSION,
            workspace_id: WORKSPACE.to_owned(),
            session_id: SESSION.to_owned(),
            submission_id: "submission-1".to_owned(),
            answer_id: answer_id.to_owned(),
            question_key: Some("question-1".to_owned()),
            value: value.to_owned(),
            author: TrustedAnswerAuthor::FormSubmission,
        }
    }

    /// One bad-input attempt is enough sidecar progress to reset.
    async fn seed_sidecar_progress(root: &Path, scope_id: &str) {
        let outcome = store(root)
            .record_bad_input(
                scope_id,
                &expectation(None),
                SESSION,
                &item_identity(SESSION, 3, 'c'),
                "unreadable_turn",
            )
            .await
            .expect("record bad input");
        assert!(matches!(outcome, RulesSidecarOutcome::Applied { .. }));
    }

    /// One accepted candidate, written through the store's own frozen/accepted path.
    async fn seed_accepted_candidate(root: &Path, scope_id: &str) -> Vec<Value> {
        let kept = item_identity(SESSION, 5, 'b');
        let revision = match store(root)
            .freeze_upper_bound(
                scope_id,
                &expectation(None),
                &openbitfun_services_core::workspace_intelligence_rules_sidecar::RulesFrozenBound {
                    session_id: SESSION.to_owned(),
                    settled: None,
                    upper: point(5, 'b'),
                },
            )
            .await
            .expect("freeze")
        {
            RulesSidecarOutcome::Applied { revision } => revision,
            other => panic!("expected an applied freeze, observed {other:?}"),
        };
        let acceptance = RulesBatchAcceptance {
            session_id: SESSION.to_owned(),
            settled: None,
            upper: point(5, 'b'),
            items: vec![kept.clone()],
            candidates: vec![PendingRuleCandidate {
                candidate_id: "candidate-1".to_owned(),
                rule_text: "run the focused test first".to_owned(),
                provenance: vec![kept],
                conflict_target_ids: vec!["rule-1".to_owned()],
            }],
            excluded_overlong: Vec::new(),
            skipped_bad_inputs: Vec::new(),
            control_generation: GENERATION,
            model_id: "model-1".to_owned(),
            source_revision: "a".repeat(64),
        };
        match store(root)
            .accept_batch(scope_id, &expectation(Some(revision)), &acceptance)
            .await
            .expect("accept")
        {
            RulesSidecarOutcome::Applied { .. } => {}
            other => panic!("expected an applied acceptance, observed {other:?}"),
        }
        store(root)
            .read(scope_id)
            .await
            .expect("read sidecar")
            .expect("sidecar document")
            .candidates
            .iter()
            .map(|candidate| serde_json::to_value(candidate).expect("candidate json"))
            .collect()
    }

    /// Two answers, read and frozen, so the answer store has progress to discard.
    async fn seed_answers(root: &Path, scope_id: &str) -> AnswerShard {
        for (answer_id, value) in [("answer-1", "one"), ("answer-2", "two")] {
            match record_answer(root, scope_id, WORKSPACE, &answer(answer_id, value))
                .await
                .expect("record answer")
            {
                AnswersOutcome::Recorded { written: true, .. } => {}
                other => panic!("expected a written record, observed {other:?}"),
            }
        }
        let page = read_answer_shard(root, scope_id, WORKSPACE, SESSION, None, 10, MAX_BATCH_BYTES)
            .await
            .expect("read shard");
        assert_eq!(page.answers.len(), 2);
        assert!(matches!(
            freeze_answer_upper(root, scope_id, WORKSPACE, SESSION, None, &page)
                .await
                .expect("freeze answers"),
            AnswersOutcome::Applied { .. }
        ));
        page
    }

    fn only_file(directory: &Path) -> PathBuf {
        let mut files: Vec<PathBuf> = std::fs::read_dir(directory)
            .expect("read directory")
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| path.extension().is_some_and(|extension| extension == "json"))
            .collect();
        files.sort();
        assert_eq!(files.len(), 1, "expected exactly one document in {directory:?}");
        files.remove(0)
    }

    fn document(path: &Path) -> Value {
        serde_json::from_slice(&std::fs::read(path).expect("read document"))
            .expect("document json")
    }

    /// Every path under `root` with its bytes, so "nothing else changed" is checkable.
    fn tree(root: &Path) -> Vec<(String, Vec<u8>)> {
        fn walk(root: &Path, directory: &Path, entries: &mut Vec<(String, Vec<u8>)>) {
            let Ok(listing) = std::fs::read_dir(directory) else {
                return;
            };
            for entry in listing.flatten() {
                let path = entry.path();
                let name = path
                    .strip_prefix(root)
                    .expect("path under root")
                    .to_string_lossy()
                    .replace('\\', "/");
                if path.is_dir() {
                    entries.push((format!("{name}/"), Vec::new()));
                    walk(root, &path, entries);
                } else {
                    entries.push((name, std::fs::read(&path).expect("read file")));
                }
            }
        }
        let mut entries = Vec::new();
        walk(root, root, &mut entries);
        entries.sort();
        entries
    }

    /// A reset clears both stores' progress and keeps every stored answer, its sequence and the
    /// submission counter: the cursor rewinds, identity does not.
    #[tokio::test]
    async fn a_reset_clears_the_sidecar_progress_and_the_answer_scan_state() {
        let (_fixture, paths) = fixture();
        let scope = scope();
        let scope_id = scope.as_str();
        seed_sidecar_progress(&sidecar_root(&paths), &scope_id).await;
        seed_answers(&answers_root(&paths), &scope_id).await;
        let answers_document = only_file(&answers_root(&paths).join(ANSWERS_DIRECTORY));
        let sequence_before = document(&answers_document)["next_submission_seq"].clone();

        let report =
            reset_learning_progress(&paths, &scope, WORKSPACE, GENERATION, &sidecar_root(&paths))
                .await;

        assert_eq!(report.code, "reset");
        assert_eq!(report.sidecar.state, RescanStoreState::Reset);
        assert_eq!(report.sidecar.code, "reset");
        assert_eq!(report.sidecar.revision, Some(2));
        assert_eq!(report.answers.state, RescanStoreState::Reset);
        assert_eq!(report.answers.code, "reset");
        assert_eq!(report.answers.revision, Some(4));

        let sidecar = document(&only_file(&sidecar_root(&paths)));
        assert_eq!(sidecar["sessions"], serde_json::json!({}), "no Session keeps a cursor");
        assert_eq!(
            sidecar["bad_inputs"],
            serde_json::json!([]),
            "no bad-input attempt survives the reset"
        );

        assert_eq!(
            read_scan_state(&answers_root(&paths), &scope_id, WORKSPACE, SESSION)
                .await
                .expect("read scan state"),
            None,
            "the frozen and settled cursors are gone"
        );
        let shard =
            read_answer_shard(&answers_root(&paths), &scope_id, WORKSPACE, SESSION, None, 10,
                MAX_BATCH_BYTES)
                .await
                .expect("read shard");
        assert_eq!(
            shard
                .answers
                .iter()
                .map(|answer| answer.submission_seq)
                .collect::<Vec<_>>(),
            vec![1, 2],
            "the scan starts at the first stored answer again"
        );
        assert_eq!(
            document(&answers_document)["next_submission_seq"],
            sequence_before,
            "a reset rewinds the read cursor only, never the submission counter"
        );
        match record_answer(
            &answers_root(&paths),
            &scope_id,
            WORKSPACE,
            &answer("answer-3", "three"),
        )
        .await
        .expect("record answer")
        {
            AnswersOutcome::Recorded {
                submission_seq,
                written,
                ..
            } => {
                assert_eq!(submission_seq, 3, "the next answer keeps counting");
                assert!(written);
            }
            other => panic!("expected a written record, observed {other:?}"),
        }
    }

    /// A repeated reset reports that it did not have to write, and both documents stay
    /// byte-identical.
    #[tokio::test]
    async fn a_second_reset_reports_already_reset_and_rewrites_nothing() {
        let (_fixture, paths) = fixture();
        let scope = scope();
        let scope_id = scope.as_str();
        seed_sidecar_progress(&sidecar_root(&paths), &scope_id).await;
        seed_answers(&answers_root(&paths), &scope_id).await;
        let first =
            reset_learning_progress(&paths, &scope, WORKSPACE, GENERATION, &sidecar_root(&paths))
                .await;
        assert_eq!(first.code, "reset");

        let sidecar_path = only_file(&sidecar_root(&paths));
        let answers_path = only_file(&answers_root(&paths).join(ANSWERS_DIRECTORY));
        let sidecar_bytes = std::fs::read(&sidecar_path).expect("sidecar bytes");
        let answers_bytes = std::fs::read(&answers_path).expect("answers bytes");

        let second =
            reset_learning_progress(&paths, &scope, WORKSPACE, GENERATION, &sidecar_root(&paths))
                .await;

        assert_eq!(second.code, "already_reset");
        assert_eq!(second.sidecar.state, RescanStoreState::AlreadyReset);
        assert_eq!(second.sidecar.code, "already_reset");
        assert_eq!(second.sidecar.revision, first.sidecar.revision);
        assert_eq!(second.answers.state, RescanStoreState::AlreadyReset);
        assert_eq!(second.answers.code, "already_reset");
        assert_eq!(second.answers.revision, first.answers.revision);
        assert_eq!(
            std::fs::read(&sidecar_path).expect("sidecar bytes"),
            sidecar_bytes,
            "a repeated reset rewrites nothing"
        );
        assert_eq!(
            std::fs::read(&answers_path).expect("answers bytes"),
            answers_bytes,
            "a repeated reset rewrites nothing"
        );
    }

    /// The candidate bytes stay identical: a rule is not progress, so a rescan never republishes or
    /// loses one.
    #[tokio::test]
    async fn accepted_rule_candidates_survive_a_reset() {
        let (_fixture, paths) = fixture();
        let scope = scope();
        let scope_id = scope.as_str();
        // The candidate is written through the store's own frozen/accepted path, so the document is
        // built by the store itself rather than by a hand-written fixture.
        let candidates_before = seed_accepted_candidate(&sidecar_root(&paths), &scope_id).await;
        assert_eq!(candidates_before.len(), 1);
        let sidecar_path = only_file(&sidecar_root(&paths));
        let stored_candidates_before = document(&sidecar_path)["candidates"].clone();
        assert_eq!(
            stored_candidates_before,
            Value::Array(candidates_before.clone())
        );
        assert_eq!(
            store(&sidecar_root(&paths))
                .read(&scope_id)
                .await
                .expect("read sidecar")
                .expect("sidecar document")
                .sessions
                .len(),
            1,
            "the accepted batch left a settled cursor to reset"
        );

        let report =
            reset_learning_progress(&paths, &scope, WORKSPACE, GENERATION, &sidecar_root(&paths))
                .await;

        assert_eq!(report.sidecar.state, RescanStoreState::Reset);
        assert_eq!(
            document(&sidecar_path)["candidates"],
            stored_candidates_before,
            "the accepted candidate is byte-identical after the reset"
        );
        let after = store(&sidecar_root(&paths))
            .read(&scope_id)
            .await
            .expect("read sidecar")
            .expect("sidecar document");
        assert!(after.sessions.is_empty(), "the cursor was the progress");
        assert_eq!(
            after
                .candidates
                .iter()
                .map(|candidate| serde_json::to_value(candidate).expect("candidate json"))
                .collect::<Vec<_>>(),
            candidates_before,
            "a read after the reset still sees the rule"
        );
    }

    /// A refusal of the second store is reported as a partial reset that names the refusing store's
    /// own code, never as a rollback.
    #[tokio::test]
    async fn a_partial_reset_reports_the_completed_store_and_not_attempted() {
        let (_fixture, paths) = fixture();
        let scope = scope();
        let scope_id = scope.as_str();
        seed_sidecar_progress(&sidecar_root(&paths), &scope_id).await;
        seed_answers(&answers_root(&paths), &scope_id).await;
        let answers_path = only_file(&answers_root(&paths).join(ANSWERS_DIRECTORY));
        let answers_bytes = std::fs::read(&answers_path).expect("answers bytes");

        let report = reset_learning_progress(
            &paths,
            &scope,
            "workspace-b",
            GENERATION,
            &sidecar_root(&paths),
        )
        .await;

        assert_eq!(report.code, "partial_reset(document_workspace_mismatch)");
        assert_eq!(report.sidecar.state, RescanStoreState::Reset);
        assert_eq!(report.answers.state, RescanStoreState::Refused);
        assert_eq!(report.answers.code, "document_workspace_mismatch");
        assert_eq!(
            std::fs::read(&answers_path).expect("answers bytes"),
            answers_bytes,
            "a refused answer reset writes nothing"
        );
        assert_eq!(
            read_scan_state(&answers_root(&paths), &scope_id, WORKSPACE, SESSION)
                .await
                .expect("read scan state")
                .is_some(),
            true,
            "the answer cursor is exactly where the refusal left it"
        );
    }

    /// Session storage and the cognition partition are not learning progress: their bytes stay
    /// identical and no entry appears in them.
    #[tokio::test]
    async fn a_reset_touches_no_session_or_cognition_bytes() {
        let (fixture, paths) = fixture();
        let scope = scope();
        let scope_id = scope.as_str();
        let cognition = paths.workspace_intelligence_cognition_dir();
        let workspace_root = fixture.path().join("workspace");
        let sessions = paths.project_sessions_dir(&workspace_root);
        std::fs::create_dir_all(&cognition).expect("cognition dir");
        std::fs::create_dir_all(&sessions).expect("sessions dir");
        std::fs::write(cognition.join("partition-v2.json"), b"{\"entries\":[]}")
            .expect("cognition");
        std::fs::write(sessions.join("session-1.json"), b"{\"turns\":[]}").expect("session");
        seed_sidecar_progress(&sidecar_root(&paths), &scope_id).await;
        seed_answers(&answers_root(&paths), &scope_id).await;

        let cognition_before = tree(&cognition);
        let sessions_before = tree(&sessions);
        let report =
            reset_learning_progress(&paths, &scope, WORKSPACE, GENERATION, &sidecar_root(&paths))
                .await;

        assert_eq!(report.code, "reset");
        assert_eq!(tree(&cognition), cognition_before);
        assert_eq!(tree(&sessions), sessions_before);
    }

    /// The workspace repository is not a learning store: a reset creates no file inside it.
    #[tokio::test]
    async fn a_reset_creates_no_file_inside_the_workspace() {
        let (fixture, paths) = fixture();
        let scope = scope();
        let scope_id = scope.as_str();
        let workspace_root = fixture.path().join("workspace");
        std::fs::create_dir_all(workspace_root.join("src")).expect("workspace dir");
        std::fs::write(workspace_root.join("README.md"), b"# workspace").expect("readme");
        std::fs::write(workspace_root.join("src/lib.rs"), b"fn main() {}").expect("source");
        seed_sidecar_progress(&sidecar_root(&paths), &scope_id).await;
        seed_answers(&answers_root(&paths), &scope_id).await;
        let before = tree(&workspace_root);

        let report =
            reset_learning_progress(&paths, &scope, WORKSPACE, GENERATION, &sidecar_root(&paths))
                .await;

        assert_eq!(report.code, "reset");
        assert_eq!(tree(&workspace_root), before, "the workspace is untouched");
    }

    /// Nothing stored is not an error and not a write: an absent store answers already-reset and
    /// creates no directory, document or lock file.
    #[tokio::test]
    async fn an_absent_store_is_already_reset_and_creates_nothing() {
        let (_fixture, paths) = fixture();
        let scope = scope();

        let report =
            reset_learning_progress(&paths, &scope, WORKSPACE, GENERATION, &sidecar_root(&paths))
                .await;

        assert_eq!(report.code, "already_reset");
        assert_eq!(report.sidecar.state, RescanStoreState::AlreadyReset);
        assert_eq!(report.sidecar.revision, None);
        assert_eq!(report.answers.state, RescanStoreState::AlreadyReset);
        assert_eq!(
            report.answers.revision, None,
            "an absent answer document reports no revision, not revision zero"
        );
        assert!(
            !sidecar_root(&paths).exists(),
            "a reset must not create the sidecar root"
        );
        assert!(
            !answers_root(&paths).exists(),
            "a reset must not create the workspace-intelligence root"
        );
    }

    /// A sidecar document this build cannot read is refused, left byte-identical, and the answer
    /// store is not attempted after it.
    #[tokio::test]
    async fn a_corrupt_sidecar_document_is_refused_and_not_rewritten() {
        let (_fixture, paths) = fixture();
        let scope = scope();
        let scope_id = scope.as_str();
        seed_sidecar_progress(&sidecar_root(&paths), &scope_id).await;
        let sidecar_path = only_file(&sidecar_root(&paths));
        std::fs::write(&sidecar_path, b"{ not json").expect("corrupt document");
        let corrupt_bytes = std::fs::read(&sidecar_path).expect("sidecar bytes");

        let report =
            reset_learning_progress(&paths, &scope, WORKSPACE, GENERATION, &sidecar_root(&paths))
                .await;

        assert_eq!(report.code, "partial_reset(corrupt_record)");
        assert_eq!(report.sidecar.state, RescanStoreState::Refused);
        assert_eq!(report.sidecar.code, "corrupt_record");
        assert_eq!(report.answers.state, RescanStoreState::NotAttempted);
        assert_eq!(report.answers.code, "not_attempted");
        assert_eq!(
            std::fs::read(&sidecar_path).expect("sidecar bytes"),
            corrupt_bytes,
            "a refused reset neither repairs nor replaces the document"
        );
        assert!(
            !answers_root(&paths).join(ANSWERS_DIRECTORY).exists(),
            "the answer store was not attempted, so it created nothing"
        );
    }

    /// A host handle over the same user root, with no catalogue rows of its own.
    #[cfg(feature = "agent-runtime")]
    async fn host_for_tests(paths: &PathManager) -> WorkspaceIntelligenceHost {
        let root = paths.user_root_dir().to_path_buf();
        WorkspaceIntelligenceHost::bootstrap_for_tests(Arc::new(
            PathManager::with_user_root_for_tests(root),
        ))
        .await
    }

    /// Mints this storage namespace's anchor, so a workspace scope resolves.
    #[cfg(feature = "agent-runtime")]
    async fn mint_anchor(paths: &PathManager) {
        HostAnchorStore::new(paths.workspace_intelligence_dir())
            .ensure()
            .await
            .expect("mint the host anchor");
    }

    #[cfg(feature = "agent-runtime")]
    fn control_store(paths: &PathManager) -> WorkspaceIntelligenceStore {
        WorkspaceIntelligenceStore::new(
            paths.workspace_intelligence_control_dir(),
            vec![CONTROL_SCHEMA_VERSION],
        )
    }

    /// An enabled record with a workspace model reference is the Intelligent tier.
    #[cfg(feature = "agent-runtime")]
    async fn seed_intelligent_scope(paths: &PathManager, workspace_id: &str) {
        mint_anchor(paths).await;
        let scope = resolve_scope_handle(paths, workspace_id)
            .await
            .expect("the scope resolves")
            .1;
        control_store(paths)
            .update(
                &scope.as_str(),
                ControlGenerationExpectation::Absent,
                WorkspaceIntelligenceControlPatch {
                    enabled: ControlFieldUpdate::Set(true),
                    model_ref: ControlFieldUpdate::Set("workspace-model-a".to_owned()),
                    ..Default::default()
                },
            )
            .await
            .expect("seed the intelligent control record");
    }

    /// An enabled record without a model reference is the Baseline tier.
    #[cfg(feature = "agent-runtime")]
    async fn seed_baseline_scope(paths: &PathManager, workspace_id: &str) {
        mint_anchor(paths).await;
        let scope = resolve_scope_handle(paths, workspace_id)
            .await
            .expect("the scope resolves")
            .1;
        control_store(paths)
            .update(
                &scope.as_str(),
                ControlGenerationExpectation::Absent,
                WorkspaceIntelligenceControlPatch {
                    enabled: ControlFieldUpdate::Set(true),
                    ..Default::default()
                },
            )
            .await
            .expect("seed the baseline control record");
    }

    /// The same entry the product command will call, over a real host and real stores.
    #[cfg(feature = "agent-runtime")]
    #[tokio::test]
    async fn a_rescan_through_the_host_entry_resets_both_stores() {
        let (_fixture, paths) = fixture();
        let host = host_for_tests(&paths).await;
        seed_intelligent_scope(&paths, WORKSPACE).await;
        let scope_id = resolve_scope_handle(&paths, WORKSPACE)
            .await
            .expect("the scope resolves")
            .1
            .as_str();
        seed_sidecar_progress(&sidecar_root(&paths), &scope_id).await;
        seed_answers(&answers_root(&paths), &scope_id).await;

        let report = rescan_rules(&paths, &host, WORKSPACE, &sidecar_root(&paths)).await;

        assert_eq!(report.code, "reset");
        assert_eq!(report.sidecar.state, RescanStoreState::Reset);
        assert_eq!(report.sidecar.code, "reset");
        assert_eq!(report.answers.state, RescanStoreState::Reset);
        assert_eq!(report.answers.code, "reset");
        let shard = read_answer_shard(
            &answers_root(&paths),
            &scope_id,
            WORKSPACE,
            SESSION,
            None,
            10,
            MAX_BATCH_BYTES,
        )
        .await
        .expect("read shard");
        assert_eq!(
            shard
                .answers
                .iter()
                .map(|answer| answer.submission_seq)
                .collect::<Vec<_>>(),
            vec![1, 2],
            "the scan restarts at the first stored answer"
        );
    }

    /// A host that is already running a pass refuses before either store is touched, and never
    /// waits for the guard.
    #[cfg(feature = "agent-runtime")]
    #[tokio::test]
    async fn a_busy_scope_refuses_before_touching_either_store() {
        let (_fixture, paths) = fixture();
        let host = host_for_tests(&paths).await;
        seed_intelligent_scope(&paths, WORKSPACE).await;
        let scope_id = resolve_scope_handle(&paths, WORKSPACE)
            .await
            .expect("the scope resolves")
            .1
            .as_str();
        seed_sidecar_progress(&sidecar_root(&paths), &scope_id).await;
        seed_answers(&answers_root(&paths), &scope_id).await;
        let sidecar_bytes = std::fs::read(only_file(&sidecar_root(&paths))).expect("sidecar bytes");
        let answers_bytes =
            std::fs::read(only_file(&answers_root(&paths).join(ANSWERS_DIRECTORY)))
                .expect("answers bytes");

        let guard = host
            .pass_guard_for_tests(&scope_id)
            .expect("the scope's registration is free");
        let report = rescan_rules(&paths, &host, WORKSPACE, &sidecar_root(&paths)).await;

        assert_eq!(report.code, "scope_busy");
        assert_eq!(report.sidecar.state, RescanStoreState::NotAttempted);
        assert_eq!(report.answers.state, RescanStoreState::NotAttempted);
        assert_eq!(
            std::fs::read(only_file(&sidecar_root(&paths))).expect("sidecar bytes"),
            sidecar_bytes
        );
        assert_eq!(
            std::fs::read(only_file(&answers_root(&paths).join(ANSWERS_DIRECTORY)))
                .expect("answers bytes"),
            answers_bytes
        );
        drop(guard);
    }

    /// The exclusive pass is released on every exit path, so one refused or finished rescan never
    /// blocks the next one.
    #[cfg(feature = "agent-runtime")]
    #[tokio::test]
    async fn the_guard_is_released_on_every_exit_path() {
        let (_fixture, paths) = fixture();
        let host = host_for_tests(&paths).await;
        seed_intelligent_scope(&paths, WORKSPACE).await;
        let scope_id = resolve_scope_handle(&paths, WORKSPACE)
            .await
            .expect("the scope resolves")
            .1
            .as_str();
        seed_sidecar_progress(&sidecar_root(&paths), &scope_id).await;
        seed_answers(&answers_root(&paths), &scope_id).await;

        // Busy: the refused call took nothing, so the next call reaches the stores.
        let guard = host
            .pass_guard_for_tests(&scope_id)
            .expect("the scope's registration is free");
        assert_eq!(
            rescan_rules(&paths, &host, WORKSPACE, &sidecar_root(&paths))
                .await
                .code,
            "scope_busy"
        );
        drop(guard);
        assert_eq!(
            rescan_rules(&paths, &host, WORKSPACE, &sidecar_root(&paths))
                .await
                .code,
            "reset"
        );

        // Admission refusal for another scope, then the good scope again: still reachable.
        assert_eq!(
            rescan_rules(&paths, &host, "workspace-off", &sidecar_root(&paths))
                .await
                .code,
            "scope_not_intelligent"
        );
        let after_refusal = rescan_rules(&paths, &host, WORKSPACE, &sidecar_root(&paths)).await;
        assert_eq!(after_refusal.code, "already_reset");
        assert_eq!(after_refusal.sidecar.state, RescanStoreState::AlreadyReset);
        assert_eq!(after_refusal.answers.state, RescanStoreState::AlreadyReset);

        // Success, then once more: the guard is not retained by the successful path either.
        let after_success = rescan_rules(&paths, &host, WORKSPACE, &sidecar_root(&paths)).await;
        assert_eq!(after_success.code, "already_reset");
        assert_ne!(after_success.sidecar.state, RescanStoreState::NotAttempted);
    }

    /// Only an Intelligent scope is rescanned: Off and Baseline refuse before anything is touched.
    #[cfg(feature = "agent-runtime")]
    #[tokio::test]
    async fn an_off_or_baseline_scope_is_refused_and_nothing_is_reset() {
        let (_fixture, paths) = fixture();
        let host = host_for_tests(&paths).await;
        seed_baseline_scope(&paths, WORKSPACE).await;
        let scope_id = resolve_scope_handle(&paths, WORKSPACE)
            .await
            .expect("the scope resolves")
            .1
            .as_str();
        seed_sidecar_progress(&sidecar_root(&paths), &scope_id).await;
        seed_answers(&answers_root(&paths), &scope_id).await;
        let sidecar_bytes = std::fs::read(only_file(&sidecar_root(&paths))).expect("sidecar bytes");
        let answers_bytes =
            std::fs::read(only_file(&answers_root(&paths).join(ANSWERS_DIRECTORY)))
                .expect("answers bytes");

        for workspace_id in [WORKSPACE, "workspace-off"] {
            let report = rescan_rules(&paths, &host, workspace_id, &sidecar_root(&paths)).await;
            assert_eq!(report.code, "scope_not_intelligent");
            assert_eq!(report.sidecar.state, RescanStoreState::NotAttempted);
            assert_eq!(report.answers.state, RescanStoreState::NotAttempted);
        }
        assert_eq!(
            std::fs::read(only_file(&sidecar_root(&paths))).expect("sidecar bytes"),
            sidecar_bytes
        );
        assert_eq!(
            std::fs::read(only_file(&answers_root(&paths).join(ANSWERS_DIRECTORY)))
                .expect("answers bytes"),
            answers_bytes
        );
    }

    /// A scope that does not resolve is refused with the resolver's own code.
    #[cfg(feature = "agent-runtime")]
    #[tokio::test]
    async fn an_unresolvable_scope_is_refused() {
        let (_fixture, paths) = fixture();
        let host = host_for_tests(&paths).await;

        let no_anchor = rescan_rules(&paths, &host, WORKSPACE, &sidecar_root(&paths)).await;
        assert_eq!(no_anchor.code, "anchor_absent");
        assert_eq!(no_anchor.sidecar.state, RescanStoreState::NotAttempted);
        assert_eq!(no_anchor.answers.state, RescanStoreState::NotAttempted);

        mint_anchor(&paths).await;
        let blank = rescan_rules(&paths, &host, "   ", &sidecar_root(&paths)).await;
        assert_eq!(blank.code, "scope_unavailable");
        assert_eq!(blank.sidecar.state, RescanStoreState::NotAttempted);
        assert_eq!(blank.answers.state, RescanStoreState::NotAttempted);
    }

    /// A rescan is the two store resets and nothing else: no scan stage is named on the path and
    /// no model is resolved, so the control record and the cognition partition stay untouched.
    #[cfg(feature = "agent-runtime")]
    #[tokio::test]
    async fn a_rescan_does_not_start_a_scan() {
        // The scan stage, the cursor walk and the model seam are the scan's own modules. The entry
        // must not name any of them: this module's production half is the two resets plus the
        // admission, so the pin is over the source itself.
        let source = include_str!("rescan.rs");
        let production = source.split("#[cfg(test)]").next().expect("production half");
        for forbidden in [
            "rules_cursor",
            "rules_model",
            "rules_stage",
            "rules_request",
            "scan_session",
            "resolve_model",
            "ModelResolver",
            "record_rules_stage_report",
        ] {
            assert!(
                !production.contains(forbidden),
                "a rescan must not start a scan or resolve a model: {forbidden}"
            );
        }

        let (_fixture, paths) = fixture();
        let host = host_for_tests(&paths).await;
        seed_intelligent_scope(&paths, WORKSPACE).await;
        let scope_id = resolve_scope_handle(&paths, WORKSPACE)
            .await
            .expect("the scope resolves")
            .1
            .as_str();
        seed_sidecar_progress(&sidecar_root(&paths), &scope_id).await;
        seed_answers(&answers_root(&paths), &scope_id).await;
        let cognition = paths.workspace_intelligence_cognition_dir();
        let control_before = tree(&paths.workspace_intelligence_control_dir());
        let sidecar_before = std::fs::read(only_file(&sidecar_root(&paths))).expect("bytes");

        let report = rescan_rules(&paths, &host, WORKSPACE, &sidecar_root(&paths)).await;

        assert_eq!(report.code, "reset");
        assert_eq!(
            tree(&paths.workspace_intelligence_control_dir()),
            control_before,
            "no stage report is written into the control record"
        );
        assert!(
            !cognition.exists(),
            "no cognition partition is created or read for a rescan"
        );
        assert_ne!(
            std::fs::read(only_file(&sidecar_root(&paths))).expect("bytes"),
            sidecar_before,
            "only the two store documents change"
        );
    }
}
