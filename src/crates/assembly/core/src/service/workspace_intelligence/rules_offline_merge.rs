//! The offline dedup merge: what a batch of accepted-once proposals becomes when nobody is watching.
//!
//! # What one merge decides
//!
//! A merge takes the proposals a generation produced, records them as pending, classifies them once
//! against the rules that are effective *right now*, and then makes exactly one decision per
//! candidate:
//!
//! - a candidate the classification proved unique is **applied**: the candidate store approves it
//!   and it becomes effective in the same write that records the audit entry;
//! - a candidate that restates an effective rule (duplicate or equivalent) stays a **proposal** with
//!   that verdict as its reason: the original stays effective and nothing is merged;
//! - a candidate that conflicts with an effective rule stays a **proposal** with `conflicts_with`:
//!   a conflict never retires the rule it contradicts and never merges itself;
//! - a candidate the classification did not answer for stays a **proposal** with `unclassified`, and
//!   a classification that fails as a whole turns *every* candidate into a proposal with the port's
//!   own failure code.
//!
//! A merge therefore never merges anything it is unsure about. Uncertainty is the default in every
//! branch: only a positive `unique` verdict applies a rule, and the audit record states the reason
//! every other candidate was left alone.
//!
//! # The audit comes first
//!
//! Every merge that reaches the store is one append-only [`StoredOfflineMerge`]: which candidates it
//! applied, which it proposed and why, the model that classified, the source revision and the
//! control generation it ran under. The merge id is content-addressed over that whole statement, so
//! running the identical merge twice replays it instead of recording a second one, and a different
//! statement is a different merge.
//!
//! # Rollback is a first-class outcome
//!
//! [`rollback`] undoes one recorded merge: every candidate it applied returns to pending and leaves
//! the effective set, an undo record is appended, and the original audit record keeps its facts. A
//! second rollback of the same merge is reported as already done and writes nothing.
//!
//! # What this never does
//!
//! It injects nothing into a turn, projects no section, writes no repository file - no `AGENTS.md`,
//! no prompt, no rule file - and starts no scan. The only state it changes is the candidate store's
//! own document: approvals, the merge log and, on a rollback, the pending state of the rules it
//! returns. A projection reads the resulting effective set through its own entry point.

use openbitfun_services_core::workspace_intelligence_rules_candidate_store::{
    read_merge_input, read_merges, record_offline_merge, record_pending_candidates,
    rollback_offline_merge, CandidatesOutcome, OfflineMergePlan, OfflineMergeProposal,
    PendingCandidate,
};
use sha2::{Digest, Sha256};

use crate::infrastructure::PathManager;

use super::control::{ControlAuthority, LockedControlObservation};
use super::rules_dedup::{DedupRequest, DedupRule, RulesSemanticDedup};
use super::scope::WorkspaceControlScope;

/// Stable code of a merge that applied at least one rule.
pub(crate) const MERGE_APPLIED_CODE: &str = "merged";

/// Stable code of a merge that recorded only proposals.
pub(crate) const MERGE_NOTHING_APPLIED_CODE: &str = "nothing_applied";

/// Stable code of a merge the store already holds with the identical statement.
pub(crate) const MERGE_REPLAYED_CODE: &str = "already_merged";

/// Stable code of a proposal the classification did not answer for.
pub(crate) const MERGE_UNCLASSIFIED_CODE: &str = "unclassified";

/// Stable code of a merge that answered for a candidate nobody proposed.
pub(crate) const MERGE_UNUSABLE_CODE: &str = "unusable_reply";

/// Stable code of a rollback that undid a merge.
pub(crate) const ROLLBACK_APPLIED_CODE: &str = "rolled_back";

/// Stable code of a rollback the store already holds.
pub(crate) const ROLLBACK_REPLAYED_CODE: &str = "already_rolled_back";

/// The domain tag the merge id is derived under.
const MERGE_ID_TAG: &str = "rules-offline-merge-v1";

/// The domain tag the source revision is derived under.
const SOURCE_REVISION_TAG: &str = "rules-offline-merge-source-v1";

/// Stable code of a merge whose control record moved while the classification ran.
///
/// It is the control owner's own generation-conflict code rather than a new one: the merge was
/// admitted for one control generation, the record the write re-read carries another, and the same
/// code a control writer sees for that fact is what this merge reports.
pub(crate) const MERGE_CONTROL_GENERATION_CONFLICT_CODE: &str = "control_generation_conflict";

/// The owner recheck every merge runs at its write, after the classification returned.
///
/// The production implementation takes the scope's own control lock, re-reads the record and
/// refuses a scope that was closed, rebound to another model or advanced past the generation the
/// merge was admitted under. Holding the lock across the classification is forbidden, so this is a
/// seam: it is called only once the model answered, and the guard it returns is held only across the
/// store write that follows.
#[async_trait::async_trait]
pub(crate) trait MergeControlFence: Send + Sync {
    /// Takes the fence and reports whether the admitted scope is still the one it would write.
    ///
    /// `Err` carries the stable code the merge reports instead of writing.
    async fn lock_unchanged(
        &self,
        scope: &WorkspaceControlScope,
        workspace_id: &str,
        control_generation: u64,
        model_id: &str,
    ) -> Result<MergeFence, &'static str>;
}

/// The control fence one merge holds across its store write.
///
/// It carries no statement of its own: the guard is held for its `Drop`, which releases the scope's
/// control lock, and nothing reads it.
pub(crate) struct MergeFence {
    /// Held only for its `Drop`; never persisted and never inspected.
    #[allow(dead_code)]
    guard: Option<LockedControlObservation>,
}

impl MergeFence {
    /// A fence whose guard is still held, so the write that follows is linearized behind it.
    pub(crate) fn holding(locked: LockedControlObservation) -> Self {
        Self {
            guard: Some(locked),
        }
    }

    /// A fence with nothing to release, for the cases that state the control facts instead of
    /// taking a real lock.
    #[cfg(test)]
    pub(crate) fn released() -> Self {
        Self { guard: None }
    }
}

/// The stable refusal one control recheck reports, if any.
///
/// A merge may only write while the scope is still exactly the one it was admitted for: the same
/// control generation, still switched on and still bound to the model reference the classification
/// used. Anything else means the world moved under the model, so the whole merge is refused rather
/// than writing rules for a scope that no longer exists. The refusal changes no candidate: it closes
/// nothing, deletes nothing and leaves every pending proposal exactly as stored.
pub(crate) fn control_recheck_refusal(
    authority: &ControlAuthority,
    enabled: Option<bool>,
    model_ref: Option<&str>,
    control_generation: u64,
    model_id: &str,
) -> Option<&'static str> {
    match authority {
        ControlAuthority::Observed { generation, .. } if *generation == control_generation => {}
        ControlAuthority::Observed { .. } => return Some(MERGE_CONTROL_GENERATION_CONFLICT_CODE),
        ControlAuthority::NotObserved | ControlAuthority::Unavailable { .. } => {
            return Some(super::rules_pass::SCAN_CONTROL_UNAVAILABLE_CODE)
        }
    }
    if enabled != Some(true) {
        return Some(super::rescan::SCOPE_NOT_INTELLIGENT_CODE);
    }
    if model_ref != Some(model_id) {
        return Some(super::rules_pass::SCAN_MODEL_UNRESOLVABLE_CODE);
    }
    None
}

/// What one merge or rollback did.
///
/// It carries ids and codes only: no rule text, no question text and no answer text, so a log line
/// or a status surface built from this report never repeats what the user wrote.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MergeReport {
    /// Stable machine-readable code of this call.
    pub code: String,
    /// Content-addressed id of the merge this call was about.
    pub merge_id: String,
    /// Candidates the merge applied, in the order it stated them.
    pub applied: Vec<String>,
    /// Candidates it left as proposals, each with the reason it was left alone.
    pub proposals: Vec<(String, String)>,
    /// Whether the merge whose id this report names has been rolled back.
    pub rolled_back: bool,
}

impl MergeReport {
    /// A report of a call that could not even reach the store.
    fn refused(merge_id: &str, code: &str) -> Self {
        Self {
            code: code.to_owned(),
            merge_id: merge_id.to_owned(),
            applied: Vec::new(),
            proposals: Vec::new(),
            rolled_back: false,
        }
    }
}

/// Merges one batch of proposals into the workspace's rules, applying only what is certainly unique.
///
/// The candidates are recorded as pending first, so a refused or failed merge still leaves them
/// readable rather than lost. The classification then runs once, over the proposals and the rules
/// that are effective at this moment, and its verdicts decide the plan:
///
/// | verdict | outcome |
/// |---|---|
/// | `unique` | applied: the candidate is approved and becomes effective |
/// | `duplicate_of`, `equivalent_to` | proposal, reason `duplicate_of` / `equivalent_to` |
/// | `conflicts_with` | proposal, reason `conflicts_with` |
/// | no verdict for the candidate | proposal, reason `unclassified` |
/// | the classification failed | every candidate a proposal, reason is the failure code |
///
/// The plan is recorded in one store write together with the approvals, and the report states what
/// happened: [`MERGE_APPLIED_CODE`], [`MERGE_NOTHING_APPLIED_CODE`], [`MERGE_REPLAYED_CODE`], or the
/// store's own refusal code. Nothing is injected, projected or written to a repository file.
pub(crate) async fn merge_offline_batch(
    paths: &PathManager,
    scope: &WorkspaceControlScope,
    workspace_id: &str,
    control_generation: u64,
    model_id: &str,
    source_revision: &str,
    dedup: &dyn RulesSemanticDedup,
    fence: &dyn MergeControlFence,
    candidates: &[PendingCandidate],
) -> MergeReport {
    let scope_id = scope.as_str();
    let root = paths.workspace_intelligence_rules_candidates_dir();

    // 1. The proposals are recorded first, so a classification that fails leaves them readable
    // rather than lost. Recording is idempotent, so a retried merge records nothing new.
    match record_pending_candidates(
        &root,
        &scope_id,
        workspace_id,
        control_generation,
        model_id,
        source_revision,
        candidates,
    )
    .await
    {
        Ok(CandidatesOutcome::Applied { .. }) | Ok(CandidatesOutcome::Replayed { .. }) => {}
        Ok(CandidatesOutcome::Rejected(refusal)) => {
            return MergeReport::refused("", refusal.code())
        }
        Err(error) => return MergeReport::refused("", error.code()),
    }

    // 2. The classification sees the proposals and the rules that are effective right now, and
    // nothing else: a pending proposal is not context. The same read states the document revision
    // this input was taken at, which is what the write below compares against.
    let input = match read_merge_input(&root, &scope_id, workspace_id).await {
        Ok(input) => input,
        Err(error) => return MergeReport::refused("", error.code()),
    };
    let classified_at = input.revision;
    let request = DedupRequest {
        model_id: model_id.to_owned(),
        candidates: candidates
            .iter()
            .map(|candidate| DedupRule {
                candidate_id: candidate.candidate_id.clone(),
                rule_text: candidate.rule_text.clone(),
            })
            .collect(),
        effective: input
            .effective
            .into_iter()
            .map(|rule| DedupRule {
                candidate_id: rule.candidate_id,
                rule_text: rule.rule_text,
            })
            .collect(),
    };

    // 3. One decision per candidate, and uncertainty is a proposal in every branch.
    let (code, applied, proposals) = match dedup.classify(request).await {
        Ok(verdicts) => {
            let known: Vec<&str> = candidates
                .iter()
                .map(|candidate| candidate.candidate_id.as_str())
                .collect();
            if verdicts
                .increments
                .iter()
                .any(|increment| !known.contains(&increment.candidate_id.as_str()))
            {
                // An answer about a candidate nobody proposed makes the whole classification
                // unusable: applying the rest would merge on a reply this batch cannot trust.
                let proposals = proposals_for(candidates, MERGE_UNUSABLE_CODE);
                (MERGE_UNUSABLE_CODE.to_owned(), Vec::new(), proposals)
            } else {
                let mut applied = Vec::new();
                let mut proposals = Vec::new();
                for candidate in candidates {
                    let verdict = verdicts
                        .increments
                        .iter()
                        .find(|increment| increment.candidate_id == candidate.candidate_id)
                        .map(|increment| increment.verdict.code());
                    match verdict {
                        Some("unique") => applied.push(candidate.candidate_id.clone()),
                        Some(reason) => {
                            proposals.push((candidate.candidate_id.clone(), reason.to_owned()))
                        }
                        None => proposals.push((
                            candidate.candidate_id.clone(),
                            MERGE_UNCLASSIFIED_CODE.to_owned(),
                        )),
                    }
                }
                let code = match applied.is_empty() {
                    true => MERGE_NOTHING_APPLIED_CODE.to_owned(),
                    false => MERGE_APPLIED_CODE.to_owned(),
                };
                (code, applied, proposals)
            }
        }
        // A failed classification is not fatal: every candidate becomes a proposal under the port's
        // own code, one audit record states that, and nothing is applied.
        Err(error) => {
            let code = error.code().to_owned();
            let proposals = proposals_for(candidates, &code);
            (code, Vec::new(), proposals)
        }
    };

    let merge_id = merge_id_for(
        control_generation,
        model_id,
        source_revision,
        &applied,
        &proposals,
    );
    let plan = OfflineMergePlan {
        merge_id: merge_id.clone(),
        applied: applied.clone(),
        proposals: proposals
            .iter()
            .map(|(candidate_id, reason_code)| OfflineMergeProposal {
                candidate_id: candidate_id.clone(),
                reason_code: reason_code.clone(),
            })
            .collect(),
    };
    // 4. The owner recheck, taken only now: the classification above may have reached a model, and
    // the control record is never held across that. From here until the write returns, the scope's
    // own control lock is held, so a close, a rebind or a generation move either happened before
    // this point - and refuses the merge - or waits until after the write.
    let fence = match fence
        .lock_unchanged(scope, workspace_id, control_generation, model_id)
        .await
    {
        Ok(fence) => fence,
        Err(code) => return MergeReport::refused(&merge_id, code),
    };

    // 5. The plan and the approvals are one store write, so a merge is either fully recorded or not
    // recorded at all. It is taken under the control fence and against the document revision this
    // merge classified: a candidate set or effective set that moved while the model answered
    // refuses the whole merge, and no candidate is removed by that refusal.
    let outcome = record_offline_merge(
        &root,
        &scope_id,
        workspace_id,
        control_generation,
        model_id,
        source_revision,
        &plan,
        classified_at,
    )
    .await;
    // The fence's one job was to order this write against every writer of the same control record.
    // It is released as soon as the write returned, before the report is built.
    drop(fence);
    match outcome {
        Ok(CandidatesOutcome::Applied { .. }) => MergeReport {
            code,
            merge_id,
            applied,
            proposals,
            rolled_back: false,
        },
        Ok(CandidatesOutcome::Replayed { .. }) => MergeReport {
            code: MERGE_REPLAYED_CODE.to_owned(),
            merge_id,
            applied,
            proposals,
            rolled_back: false,
        },
        Ok(CandidatesOutcome::Rejected(refusal)) => {
            MergeReport::refused(&merge_id, refusal.code())
        }
        Err(error) => MergeReport::refused(&merge_id, error.code()),
    }
}

/// Rolls one recorded merge back, returning every rule it applied to pending.
///
/// The store appends the undo record and settles the candidates; this function reports what the log
/// says afterwards: the rules the merge had applied, whether they are rolled back now, and the
/// store's own code for a call that could not be performed. A second rollback of the same merge
/// answers [`ROLLBACK_REPLAYED_CODE`] and writes nothing.
pub(crate) async fn rollback(
    paths: &PathManager,
    scope: &WorkspaceControlScope,
    workspace_id: &str,
    merge_id: &str,
) -> MergeReport {
    let scope_id = scope.as_str();
    let root = paths.workspace_intelligence_rules_candidates_dir();
    // The store answers whether *this* call performed the undo - `Applied` the first time,
    // `Replayed` every time after - so the code states the outcome of the call, not the state of the
    // log.
    let code = match rollback_offline_merge(&root, &scope_id, workspace_id, merge_id).await {
        Ok(CandidatesOutcome::Applied { .. }) => ROLLBACK_APPLIED_CODE,
        Ok(CandidatesOutcome::Replayed { .. }) => ROLLBACK_REPLAYED_CODE,
        Ok(CandidatesOutcome::Rejected(refusal)) => {
            return MergeReport::refused(merge_id, refusal.code())
        }
        Err(error) => return MergeReport::refused(merge_id, error.code()),
    };
    // The log is the authority on what the merge had applied; the report reads it back rather than
    // reconstructing it from the call.
    match read_merges(&root, &scope_id, workspace_id).await {
        Ok(log) => {
            let record = log.iter().find(|entry| entry.merge_id == merge_id);
            MergeReport {
                code: code.to_owned(),
                merge_id: merge_id.to_owned(),
                applied: record.map(|entry| entry.applied.clone()).unwrap_or_default(),
                proposals: Vec::new(),
                rolled_back: record
                    .map(|entry| entry.rolled_back_by.is_some())
                    .unwrap_or(false),
            }
        }
        Err(error) => MergeReport::refused(merge_id, error.code()),
    }
}

/// Every candidate of one batch as a proposal under one reason code.
fn proposals_for(candidates: &[PendingCandidate], reason_code: &str) -> Vec<(String, String)> {
    candidates
        .iter()
        .map(|candidate| (candidate.candidate_id.clone(), reason_code.to_owned()))
        .collect()
}

/// The source revision a merge over one pending set states.
///
/// It is a digest over the identities the merge is about, in the order the store recorded them. Two
/// calls over the same pending set therefore state the same revision - so the second is the same
/// merge and replays - while a different set is a different merge. The candidate ids are themselves
/// content-addressed, so this names the input exactly without carrying a rule text, a session id or
/// a path into the audit log.
pub(crate) fn merge_source_revision(candidates: &[PendingCandidate]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(SOURCE_REVISION_TAG.as_bytes());
    for candidate in candidates {
        let bytes = candidate.candidate_id.as_bytes();
        hasher.update((bytes.len() as u64).to_le_bytes());
        hasher.update(bytes);
    }
    format!("candidates-{:x}", hasher.finalize())
}

/// The content-addressed id of one merge statement.
///
/// Every component is absorbed length-prefixed, so two different statements cannot produce the same
/// byte stream by concatenation, and the same statement always produces the same id - which is what
/// makes a repeated merge a replay instead of a second record.
fn merge_id_for(
    control_generation: u64,
    model_id: &str,
    source_revision: &str,
    applied: &[String],
    proposals: &[(String, String)],
) -> String {
    fn absorb(hasher: &mut Sha256, bytes: &[u8]) {
        hasher.update((bytes.len() as u64).to_le_bytes());
        hasher.update(bytes);
    }
    let mut hasher = Sha256::new();
    absorb(&mut hasher, MERGE_ID_TAG.as_bytes());
    absorb(&mut hasher, &control_generation.to_le_bytes());
    absorb(&mut hasher, model_id.as_bytes());
    absorb(&mut hasher, source_revision.as_bytes());
    for candidate_id in applied {
        absorb(&mut hasher, b"applied");
        absorb(&mut hasher, candidate_id.as_bytes());
    }
    for (candidate_id, reason_code) in proposals {
        absorb(&mut hasher, b"proposal");
        absorb(&mut hasher, candidate_id.as_bytes());
        absorb(&mut hasher, reason_code.as_bytes());
    }
    format!("merge-{:x}", hasher.finalize())
}

#[cfg(test)]
mod tests {
    use super::{
        control_recheck_refusal, merge_offline_batch, rollback, MergeControlFence, MergeFence,
        MergeReport, MERGE_APPLIED_CODE, MERGE_CONTROL_GENERATION_CONFLICT_CODE,
        MERGE_NOTHING_APPLIED_CODE, MERGE_REPLAYED_CODE, MERGE_UNCLASSIFIED_CODE, MERGE_UNUSABLE_CODE,
        ROLLBACK_APPLIED_CODE, ROLLBACK_REPLAYED_CODE,
    };
    use crate::service::workspace_intelligence::control::{
        ControlAuthority, ControlUnavailableFault,
    };
    use crate::service::workspace_intelligence::rescan::SCOPE_NOT_INTELLIGENT_CODE;
    use crate::service::workspace_intelligence::rules_pass::{
        SCAN_CONTROL_UNAVAILABLE_CODE, SCAN_MODEL_UNRESOLVABLE_CODE,
    };
    use openbitfun_services_core::workspace_intelligence_rules_candidate_store::{
        decide_candidate, read_candidates, read_effective, read_merges,
        record_pending_candidates, CandidateDecision, CandidateProvenance, CandidateState,
        DedupIncrement, DedupVerdict, OfflineMergeProposal, PendingCandidate, StoredOfflineMerge,
    };
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;
    use tempfile::TempDir;

    use crate::infrastructure::PathManager;
    use crate::service::workspace_intelligence::rules_dedup::{
        DedupError, DedupRequest, DedupVerdicts, RulesSemanticDedup,
    };
    use crate::service::workspace_intelligence::scope::{
        HostExecutionDomainKey, WorkspaceControlScope,
    };

    const WORKSPACE: &str = "workspace-a";
    const MODEL: &str = "model-1";
    const SOURCE_REVISION: &str = "source-revision-1";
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

    /// The opaque scope key the stores are addressed by.
    fn scope_id() -> String {
        scope().as_str()
    }

    fn candidates_root(paths: &PathManager) -> PathBuf {
        paths.workspace_intelligence_rules_candidates_dir()
    }

    fn identity(turn_index: usize) -> CandidateProvenance {
        CandidateProvenance::prompt(
            "session-1",
            turn_index,
            format!("turn-{turn_index}"),
            format!("message-{turn_index}"),
            "a".repeat(64),
        )
    }

    fn candidate(rule_text: &str, turn_index: usize) -> PendingCandidate {
        PendingCandidate::content_addressed(rule_text, vec![identity(turn_index)], Vec::new())
    }

    /// What the fake classifier answers for one request.
    type Answer = Box<dyn Fn(&DedupRequest) -> Result<DedupVerdicts, DedupError> + Send + Sync>;

    /// The classifier these cases drive: a fixed answer and a call count.
    struct FakeDedup {
        answer: Answer,
        calls: AtomicUsize,
        requests: Mutex<Vec<DedupRequest>>,
    }

    impl FakeDedup {
        fn with(
            answer: impl Fn(&DedupRequest) -> Result<DedupVerdicts, DedupError>
                + Send
                + Sync
                + 'static,
        ) -> Self {
            Self {
                answer: Box::new(answer),
                calls: AtomicUsize::new(0),
                requests: Mutex::new(Vec::new()),
            }
        }

        /// Every candidate unique: nothing restates the rules that are already effective.
        fn all_unique() -> Self {
            Self::with(|request| {
                Ok(DedupVerdicts {
                    increments: request
                        .candidates
                        .iter()
                        .map(|rule| DedupIncrement {
                            candidate_id: rule.candidate_id.clone(),
                            verdict: DedupVerdict::Unique,
                        })
                        .collect(),
                })
            })
        }

        /// One verdict for every candidate, all naming the same target.
        fn restating(
            verdict: impl Fn(String) -> DedupVerdict + Send + Sync + 'static,
        ) -> Self {
            Self::with(move |request| {
                let target = request
                    .effective
                    .first()
                    .expect("the case seeded an effective rule")
                    .candidate_id
                    .clone();
                Ok(DedupVerdicts {
                    increments: request
                        .candidates
                        .iter()
                        .map(|rule| DedupIncrement {
                            candidate_id: rule.candidate_id.clone(),
                            verdict: verdict(target.clone()),
                        })
                        .collect(),
                })
            })
        }

        /// No verdict at all: the classification answered for nothing.
        fn silent() -> Self {
            Self::with(|_| Ok(DedupVerdicts { increments: Vec::new() }))
        }

        /// One verdict about a candidate nobody proposed.
        fn about_a_stranger() -> Self {
            Self::with(|_| {
                Ok(DedupVerdicts {
                    increments: vec![DedupIncrement {
                        candidate_id: "cand-stranger".to_owned(),
                        verdict: DedupVerdict::Unique,
                    }],
                })
            })
        }

        fn failing(error: DedupError) -> Self {
            Self::with(move |_| Err(error))
        }

        fn calls(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }
    }

    #[async_trait::async_trait]
    impl RulesSemanticDedup for FakeDedup {
        async fn classify(&self, request: DedupRequest) -> Result<DedupVerdicts, DedupError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let answer = (self.answer)(&request);
            self.requests.lock().expect("the request log").push(request);
            answer
        }
    }

    /// A fence that holds nothing: the merge cases that care about the control record state its
    /// facts through their own fence, and every other case only exercises the store write.
    struct AllowFence;

    #[async_trait::async_trait]
    impl MergeControlFence for AllowFence {
        async fn lock_unchanged(
            &self,
            _scope: &WorkspaceControlScope,
            _workspace_id: &str,
            _control_generation: u64,
            _model_id: &str,
        ) -> Result<MergeFence, &'static str> {
            Ok(MergeFence::released())
        }
    }

    /// A fence that reports the control owner's refusal instead of taking the lock.
    struct RefusingFence(&'static str);

    #[async_trait::async_trait]
    impl MergeControlFence for RefusingFence {
        async fn lock_unchanged(
            &self,
            _scope: &WorkspaceControlScope,
            _workspace_id: &str,
            _control_generation: u64,
            _model_id: &str,
        ) -> Result<MergeFence, &'static str> {
            Err(self.0)
        }
    }

    /// A fence that models a concurrent writer moving the candidate document while the model
    /// answered: it records one more proposal before it reports the scope unchanged.
    struct MovingDocumentFence<'a> {
        paths: &'a PathManager,
        scope: String,
        extra: PendingCandidate,
    }

    #[async_trait::async_trait]
    impl MergeControlFence for MovingDocumentFence<'_> {
        async fn lock_unchanged(
            &self,
            _scope: &WorkspaceControlScope,
            _workspace_id: &str,
            control_generation: u64,
            model_id: &str,
        ) -> Result<MergeFence, &'static str> {
            record_pending_candidates(
                &candidates_root(self.paths),
                &self.scope,
                WORKSPACE,
                control_generation,
                model_id,
                SOURCE_REVISION,
                std::slice::from_ref(&self.extra),
            )
            .await
            .expect("the concurrent write records");
            Ok(MergeFence::released())
        }
    }

    async fn merge_with(
        paths: &PathManager,
        dedup: &FakeDedup,
        fence: &dyn MergeControlFence,
        candidates: &[PendingCandidate],
    ) -> MergeReport {
        merge_offline_batch(
            paths,
            &scope(),
            WORKSPACE,
            GENERATION,
            MODEL,
            SOURCE_REVISION,
            dedup,
            fence,
            candidates,
        )
        .await
    }

    async fn merge(
        paths: &PathManager,
        dedup: &FakeDedup,
        candidates: &[PendingCandidate],
    ) -> MergeReport {
        merge_with(paths, dedup, &AllowFence, candidates).await
    }

    async fn effective(paths: &PathManager) -> Vec<(String, String)> {
        read_effective(&candidates_root(paths), &scope_id(), WORKSPACE)
            .await
            .expect("the effective set reads")
    }

    async fn merges(paths: &PathManager) -> Vec<StoredOfflineMerge> {
        read_merges(&candidates_root(paths), &scope_id(), WORKSPACE)
            .await
            .expect("the merge log reads")
    }

    async fn state_of(paths: &PathManager, candidate_id: &str) -> CandidateState {
        read_candidates(&candidates_root(paths), &scope_id(), WORKSPACE)
            .await
            .expect("the candidates read")
            .expect("the document exists")
            .candidates
            .into_iter()
            .find(|stored| stored.candidate_id == candidate_id)
            .expect("the candidate is stored")
            .state
    }

    /// Seeds one rule that is already effective, through the store's own recording and approval.
    async fn seed_effective(paths: &PathManager, rule_text: &str) -> PendingCandidate {
        let seeded = candidate(rule_text, 100);
        let root = candidates_root(paths);
        record_pending_candidates(
            &root,
            &scope_id(),
            WORKSPACE,
            GENERATION,
            MODEL,
            SOURCE_REVISION,
            std::slice::from_ref(&seeded),
        )
        .await
        .expect("the seed records");
        decide_candidate(
            &root,
            &scope_id(),
            WORKSPACE,
            &seeded.candidate_id,
            CandidateDecision::Approve,
        )
        .await
        .expect("the seed is approved");
        seeded
    }

    /// Every file under one tree, path and bytes, so a test can prove a tree did not change.
    fn snapshot_tree(root: &Path) -> Vec<(PathBuf, Vec<u8>)> {
        let mut entries = Vec::new();
        let mut pending = vec![root.to_path_buf()];
        while let Some(directory) = pending.pop() {
            let Ok(listing) = std::fs::read_dir(&directory) else {
                continue;
            };
            for entry in listing {
                let entry = entry.expect("the fixture entry reads");
                let path = entry.path();
                if path.is_dir() {
                    pending.push(path);
                } else {
                    let bytes = std::fs::read(&path).expect("the fixture file reads");
                    entries.push((path, bytes));
                }
            }
        }
        entries.sort();
        entries
    }

    /// Blocks the regression where a conflict-free rule is never applied, or where the audit entry
    /// does not state the model, the source revision and the control generation.
    #[tokio::test]
    async fn a_conflict_free_unique_rule_is_applied_and_audited() {
        let (_fixture, paths) = fixture();
        let unique = candidate("run the focused test first", 0);
        let dedup = FakeDedup::all_unique();

        let report = merge(&paths, &dedup, std::slice::from_ref(&unique)).await;

        assert_eq!(report.code, MERGE_APPLIED_CODE);
        assert_eq!(report.applied, vec![unique.candidate_id.clone()]);
        assert!(report.proposals.is_empty());
        assert!(!report.rolled_back);
        assert_eq!(dedup.calls(), 1, "one batch, one classification");
        assert_eq!(
            state_of(&paths, &unique.candidate_id).await,
            CandidateState::Approved
        );
        assert_eq!(
            effective(&paths).await,
            vec![(unique.candidate_id.clone(), unique.rule_text.clone())],
            "the unique rule is the effective set"
        );

        let log = merges(&paths).await;
        assert_eq!(log.len(), 1);
        assert_eq!(log[0].merge_id, report.merge_id);
        assert_eq!(log[0].model_id, MODEL);
        assert_eq!(log[0].source_revision, SOURCE_REVISION);
        assert_eq!(log[0].control_generation, GENERATION);
        assert_eq!(log[0].applied, vec![unique.candidate_id.clone()]);
        assert_eq!(log[0].rolled_back_by, None);
    }

    /// Blocks the regression where a restatement of an effective rule is merged anyway, which would
    /// publish one rule twice.
    #[tokio::test]
    async fn an_equivalent_or_duplicate_rule_is_only_a_proposal() {
        let (_fixture, paths) = fixture();
        let original = seed_effective(&paths, "run the focused test first").await;
        let restatement = candidate("always run the focused test first", 1);
        let dedup = FakeDedup::restating(DedupVerdict::DuplicateOf);

        let report = merge(&paths, &dedup, std::slice::from_ref(&restatement)).await;

        assert_eq!(report.code, MERGE_NOTHING_APPLIED_CODE);
        assert!(report.applied.is_empty(), "a duplicate is never applied");
        assert_eq!(
            report.proposals,
            vec![(restatement.candidate_id.clone(), "duplicate_of".to_owned())]
        );
        assert_eq!(
            effective(&paths).await,
            vec![(original.candidate_id.clone(), original.rule_text.clone())],
            "the original stays the only effective rule"
        );
        assert_eq!(
            state_of(&paths, &restatement.candidate_id).await,
            CandidateState::Pending,
            "the proposal stays pending"
        );
        let log = merges(&paths).await;
        assert_eq!(
            log[0].proposals,
            vec![OfflineMergeProposal {
                candidate_id: restatement.candidate_id.clone(),
                reason_code: "duplicate_of".to_owned(),
            }]
        );

        // An equivalence is the same outcome under its own reason.
        let equivalent = candidate("run the focused test before anything else", 2);
        let dedup = FakeDedup::restating(DedupVerdict::EquivalentTo);
        let report = merge(&paths, &dedup, std::slice::from_ref(&equivalent)).await;
        assert_eq!(report.code, MERGE_NOTHING_APPLIED_CODE);
        assert_eq!(
            report.proposals,
            vec![(equivalent.candidate_id.clone(), "equivalent_to".to_owned())]
        );
    }

    /// Blocks the regression where a conflicting rule merges itself, or where it retires the rule it
    /// contradicts.
    #[tokio::test]
    async fn a_conflicting_rule_is_only_a_proposal_and_never_retires_the_existing_rule() {
        let (_fixture, paths) = fixture();
        let original = seed_effective(&paths, "prefer unit tests").await;
        let conflicting = candidate("prefer e2e tests", 1);
        let dedup = FakeDedup::restating(|target| DedupVerdict::ConflictsWith(vec![target]));

        let report = merge(&paths, &dedup, std::slice::from_ref(&conflicting)).await;

        assert_eq!(report.code, MERGE_NOTHING_APPLIED_CODE);
        assert_eq!(
            report.proposals,
            vec![(conflicting.candidate_id.clone(), "conflicts_with".to_owned())]
        );
        assert_eq!(
            effective(&paths).await,
            vec![(original.candidate_id.clone(), original.rule_text.clone())],
            "the rule a proposal conflicts with stays effective"
        );
        assert_eq!(
            state_of(&paths, &conflicting.candidate_id).await,
            CandidateState::Pending
        );
    }

    /// Blocks the regression where a classification that answered for nothing is read as "everything
    /// is unique", and the one where an answer about a stranger is applied to a proposal.
    #[tokio::test]
    async fn an_unclassified_candidate_is_a_proposal_and_nothing_is_applied() {
        let (_fixture, paths) = fixture();
        let silent_one = candidate("prefer e2e tests", 0);
        let silent = FakeDedup::silent();

        let report = merge(&paths, &silent, std::slice::from_ref(&silent_one)).await;

        assert_eq!(report.code, MERGE_NOTHING_APPLIED_CODE);
        assert!(report.applied.is_empty(), "silence applies nothing");
        assert_eq!(
            report.proposals,
            vec![(silent_one.candidate_id.clone(), MERGE_UNCLASSIFIED_CODE.to_owned())]
        );
        assert!(effective(&paths).await.is_empty());

        let stranger = candidate("prefer unit tests", 1);
        let strange = FakeDedup::about_a_stranger();
        let report = merge(&paths, &strange, std::slice::from_ref(&stranger)).await;

        assert_eq!(
            report.code, MERGE_UNUSABLE_CODE,
            "a verdict about a candidate nobody proposed is unusable"
        );
        assert!(report.applied.is_empty());
        assert_eq!(
            report.proposals,
            vec![(stranger.candidate_id.clone(), MERGE_UNUSABLE_CODE.to_owned())]
        );
        assert!(effective(&paths).await.is_empty());
    }

    /// Blocks the regression where a merge writes after the scope it was admitted for moved: the
    /// control facts are the ones the owner recheck reads, and only the stated scope lets a write
    /// through.
    #[test]
    fn a_control_recheck_refuses_every_scope_that_is_no_longer_the_admitted_one() {
        let observed = |generation: u64| ControlAuthority::Observed {
            generation,
            schema_version: Some(1),
        };
        assert_eq!(
            control_recheck_refusal(
                &observed(GENERATION),
                Some(true),
                Some(MODEL),
                GENERATION,
                MODEL
            ),
            None,
            "the admitted scope keeps its merge"
        );
        assert_eq!(
            control_recheck_refusal(
                &observed(GENERATION + 1),
                Some(true),
                Some(MODEL),
                GENERATION,
                MODEL
            ),
            Some(MERGE_CONTROL_GENERATION_CONFLICT_CODE),
            "a generation that moved refuses the merge"
        );
        assert_eq!(
            control_recheck_refusal(&observed(GENERATION), Some(false), None, GENERATION, MODEL),
            Some(SCOPE_NOT_INTELLIGENT_CODE),
            "a scope switched off refuses the merge"
        );
        assert_eq!(
            control_recheck_refusal(&observed(GENERATION), None, None, GENERATION, MODEL),
            Some(SCOPE_NOT_INTELLIGENT_CODE),
            "a scope with no switch refuses the merge"
        );
        assert_eq!(
            control_recheck_refusal(
                &observed(GENERATION),
                Some(true),
                Some("model-2"),
                GENERATION,
                MODEL
            ),
            Some(SCAN_MODEL_UNRESOLVABLE_CODE),
            "a rebind to another model refuses the merge it did not classify with"
        );
        assert_eq!(
            control_recheck_refusal(&observed(GENERATION), Some(true), None, GENERATION, MODEL),
            Some(SCAN_MODEL_UNRESOLVABLE_CODE),
            "a cleared model reference refuses the merge"
        );
        assert_eq!(
            control_recheck_refusal(
                &ControlAuthority::NotObserved,
                Some(true),
                Some(MODEL),
                GENERATION,
                MODEL
            ),
            Some(SCAN_CONTROL_UNAVAILABLE_CODE),
            "a record that vanished refuses the merge"
        );
        assert_eq!(
            control_recheck_refusal(
                &ControlAuthority::Unavailable {
                    fault: ControlUnavailableFault::Storage
                },
                None,
                None,
                GENERATION,
                MODEL
            ),
            Some(SCAN_CONTROL_UNAVAILABLE_CODE),
            "an unreadable record refuses the merge"
        );
    }

    /// Blocks the regression where a merge refused by the recheck still applies a rule, records an
    /// audit entry or removes the proposal it was about.
    #[tokio::test]
    async fn a_merge_refused_by_the_recheck_writes_nothing_and_keeps_every_proposal() {
        let (_fixture, paths) = fixture();
        let unique = candidate("run the focused test first", 0);
        let dedup = FakeDedup::all_unique();

        let report = merge_with(
            &paths,
            &dedup,
            &RefusingFence(MERGE_CONTROL_GENERATION_CONFLICT_CODE),
            std::slice::from_ref(&unique),
        )
        .await;

        assert_eq!(report.code, MERGE_CONTROL_GENERATION_CONFLICT_CODE);
        assert!(report.applied.is_empty(), "nothing is applied");
        assert!(report.proposals.is_empty());
        assert_eq!(
            dedup.calls(),
            1,
            "the classification ran before the recheck refused the write"
        );
        assert_eq!(
            state_of(&paths, &unique.candidate_id).await,
            CandidateState::Pending,
            "the refusal neither decides nor deletes the proposal"
        );
        assert!(effective(&paths).await.is_empty());
        assert!(
            merges(&paths).await.is_empty(),
            "no audit record claims a merge that never happened"
        );
    }

    /// Blocks the regression where a merge applies verdicts about a document that moved while the
    /// model answered: the write is refused as a whole and both writers' proposals stay pending.
    #[tokio::test]
    async fn a_merge_refuses_a_document_that_moved_while_the_model_classified() {
        let (_fixture, paths) = fixture();
        let unique = candidate("run the focused test first", 0);
        let arrived = candidate("prefer unit tests", 1);
        let dedup = FakeDedup::all_unique();
        let fence = MovingDocumentFence {
            paths: &paths,
            scope: scope_id(),
            extra: arrived.clone(),
        };

        let report = merge_with(&paths, &dedup, &fence, std::slice::from_ref(&unique)).await;

        assert_eq!(report.code, "source_revision_changed");
        assert!(report.applied.is_empty(), "nothing is applied");
        assert!(report.proposals.is_empty());
        assert_eq!(
            state_of(&paths, &unique.candidate_id).await,
            CandidateState::Pending,
            "the candidate this merge classified stays pending"
        );
        assert_eq!(
            state_of(&paths, &arrived.candidate_id).await,
            CandidateState::Pending,
            "the candidate that arrived meanwhile is not removed"
        );
        assert!(effective(&paths).await.is_empty());
        assert!(merges(&paths).await.is_empty());
    }
    /// Blocks the regression where a failed classification fails the whole merge and loses the
    /// proposals, instead of recording them as proposals with the port's own code.
    #[tokio::test]
    async fn a_port_failure_applies_nothing_and_reports_the_code() {
        let (_fixture, paths) = fixture();
        let first = candidate("prefer e2e tests", 0);
        let second = candidate("prefer unit tests", 1);
        let dedup = FakeDedup::failing(DedupError::Provider);

        let report = merge(&paths, &dedup, &[first.clone(), second.clone()]).await;

        assert_eq!(report.code, "provider_failed");
        assert!(report.applied.is_empty(), "a failure applies nothing");
        assert_eq!(
            report.proposals,
            vec![
                (first.candidate_id.clone(), "provider_failed".to_owned()),
                (second.candidate_id.clone(), "provider_failed".to_owned()),
            ]
        );
        assert!(effective(&paths).await.is_empty());
        let log = merges(&paths).await;
        assert_eq!(log.len(), 1, "the failed merge is still one audit record");
        assert!(log[0].applied.is_empty());
        assert_eq!(
            log[0].proposals.len(),
            2,
            "both proposals are recorded with the failure code"
        );
        assert_eq!(
            state_of(&paths, &first.candidate_id).await,
            CandidateState::Pending,
            "a proposal stays pending, unjudged"
        );
    }

    /// Blocks the regression where a rollback leaves a rule effective, deletes the audit record or
    /// moves a candidate twice.
    #[tokio::test]
    async fn a_rollback_returns_every_applied_rule_to_pending_and_out_of_the_effective_set()
    {
        let (_fixture, paths) = fixture();
        let first = candidate("run the focused test first", 0);
        let second = candidate("prefer unit tests", 1);
        let dedup = FakeDedup::all_unique();
        let merged = merge(&paths, &dedup, &[first.clone(), second.clone()]).await;
        assert_eq!(merged.code, MERGE_APPLIED_CODE);
        assert_eq!(effective(&paths).await.len(), 2);

        let report = rollback(
            &paths,
            &scope(),
            WORKSPACE,
            &merged.merge_id,
        )
        .await;

        assert_eq!(report.code, ROLLBACK_APPLIED_CODE);
        assert!(report.rolled_back);
        assert_eq!(
            report.applied,
            vec![first.candidate_id.clone(), second.candidate_id.clone()],
            "the report states the rules the merge had applied"
        );
        assert!(
            effective(&paths).await.is_empty(),
            "no rolled-back rule stays effective"
        );
        for rule in [&first, &second] {
            assert_eq!(
                state_of(&paths, &rule.candidate_id).await,
                CandidateState::Pending
            );
        }
        let log = merges(&paths).await;
        assert_eq!(log.len(), 2, "the undo is appended, nothing is deleted");
        assert_eq!(log[0].applied, merged.applied, "the audit facts stay");

        let again = rollback(&paths, &scope(), WORKSPACE, &merged.merge_id).await;
        assert_eq!(again.code, ROLLBACK_REPLAYED_CODE);
        assert!(again.rolled_back);
        assert_eq!(merges(&paths).await.len(), 2, "a second undo writes nothing");
    }

    /// Blocks the regression where a repeated merge is recorded twice, and the one where a changed
    /// statement silently reuses a recorded merge id.
    #[tokio::test]
    async fn a_merge_is_idempotent_for_the_same_plan_and_refused_for_a_changed_one() {
        let (_fixture, paths) = fixture();
        let unique = candidate("run the focused test first", 0);
        let dedup = FakeDedup::all_unique();
        let first = merge(&paths, &dedup, std::slice::from_ref(&unique)).await;
        assert_eq!(first.code, MERGE_APPLIED_CODE);

        let second = merge(&paths, &dedup, std::slice::from_ref(&unique)).await;
        assert_eq!(
            second.code, MERGE_REPLAYED_CODE,
            "the identical statement is recognised instead of recorded twice"
        );
        assert_eq!(second.merge_id, first.merge_id);
        assert_eq!(merges(&paths).await.len(), 1);

        // The same candidates, classified differently: the plan changes, and the store refuses to
        // approve a rule it already approved.
        let changed = FakeDedup::restating(DedupVerdict::DuplicateOf);
        let refused = merge(&paths, &changed, std::slice::from_ref(&unique)).await;
        assert_eq!(refused.code, "decision_conflict");
        assert!(refused.applied.is_empty());
        assert_eq!(merges(&paths).await.len(), 1, "a refusal records nothing");

        // A different statement is a different merge: a new candidate merges on its own.
        let fresh = candidate("prefer unit tests", 2);
        let third = merge(&paths, &dedup, std::slice::from_ref(&fresh)).await;
        assert_eq!(third.code, MERGE_APPLIED_CODE);
        assert_ne!(third.merge_id, first.merge_id);
        assert_eq!(merges(&paths).await.len(), 2);
    }

    /// Blocks the regression where the offline merge starts injecting a projection, resolving a
    /// model reference or writing a repository file.
    #[tokio::test]
    async fn an_offline_merge_never_injects_projects_or_writes_a_repository_file() {
        // The production half names no filesystem, no projection and no model seam. Doc comments are
        // excluded because they describe what the module does *not* do; a code line may not even
        // mention it.
        let source = include_str!("rules_offline_merge.rs");
        let production = source.split("#[cfg(test)]").next().unwrap();
        for line in production.lines() {
            if line.trim_start().starts_with("//") {
                continue;
            }
            for forbidden in [
                "std::fs",
                "AGENTS.md",
                "rules_projection",
                "projection",
                "acquire_explicit_rules_model",
                "send_rules_request",
            ] {
                assert!(
                    !line.contains(forbidden),
                    "the offline merge must not reach {forbidden}: {line}"
                );
            }
        }

        // And a real run leaves a workspace tree alone: the store it writes is the candidate
        // document under the user data root, never a file inside the repository.
        let (fixture, paths) = fixture();
        let workspace = fixture.path().join("workspace");
        std::fs::create_dir_all(workspace.join("sub")).expect("the fixture workspace exists");
        std::fs::write(workspace.join("AGENTS.md"), "## Workspace rules\n\n- keep me\n")
            .expect("the fixture instructions are written");
        std::fs::write(workspace.join("sub/notes.md"), "notes\n").expect("the fixture note");
        let before = snapshot_tree(&workspace);

        let unique = candidate("run the focused test first", 0);
        let dedup = FakeDedup::all_unique();
        let merged = merge(&paths, &dedup, std::slice::from_ref(&unique)).await;
        assert_eq!(merged.code, MERGE_APPLIED_CODE);
        let _ = rollback(&paths, &scope(), WORKSPACE, &merged.merge_id).await;

        assert_eq!(
            snapshot_tree(&workspace),
            before,
            "the merge wrote nothing inside the workspace"
        );
    }
}
