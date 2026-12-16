//! One explicit rules-generation pass: the generator port, one generation, and the two cursors.
//!
//! # What one pass is, and is not
//!
//! A pass is *one* bounded unit of work that a human or a product command starts. It is not a
//! schedule, a timer, a background wake or a side effect of another pass: nothing in this tree
//! calls [`scan_rules_once`] on its own. A caller that runs it twice runs two passes with two
//! generations.
//!
//! # The order is the contract
//!
//! 1. The admission of the rescan entry, unchanged: this host's scope is resolved, the tier must be
//!    `Intelligent`, and the control generation the stores are fenced with is read from the
//!    authoritative control record.
//! 2. This scope's exclusive registration. A scope whose own pass is already running answers
//!    [`SCOPE_BUSY_CODE`] without waiting and without touching a store, a draining or stopped host
//!    answers [`HOST_STOPPING_CODE`], and the guard is released on every exit path. Another
//!    workspace's pass never reaches this step: the registration is keyed by canonical scope.
//! 3. The workspace's own model reference is resolved *before* anything is frozen, so an absent or
//!    unresolvable reference answers [`SCAN_MODEL_UNRESOLVABLE_CODE`] with nothing read, nothing
//!    frozen and nothing advanced. Only the reference the control record names is used: no default
//!    slot, no fallback model and no second attempt.
//! 4. Per Session the upper bound of the batch is frozen **before** a byte is generated from it,
//!    the bounded interval is read, and the page is checked against the read it came from.
//! 5. Prompt items and attested answer items are ordered, deduplicated and bounded by **one**
//!    [`select_batch`] call, so the generator receives one batch of both kinds and this layer
//!    screens nothing by keyword or by type.
//! 6. Exactly one generation. A provider failure, a timeout, a cancellation, an unusable reply and
//!    an invalid document all leave every cursor untouched and record no candidate.
//! 7. Only a valid reply advances, and only the input the batch actually covered: the prompt
//!    intervals that reached their frozen bound and the answer shards frozen with them. The one
//!    advance that needs no reply is an interval that was read whole and refused whole, below.
//! 8. The proposals are recorded and classified **before** any cursor moves, and the classification
//!    never decides whether the input advances.
//!
//! # A fault of one Session, and a refusal of one interval
//!
//! A Session whose own source cannot be proved - a record the source could not read, a turn set that
//! is inconsistent, a directory that cannot be attributed - is isolated: it is diagnosed in
//! [`ScanReport::sessions_inconsistent`] and [`ScanReport::source_codes`], it is **never** settled,
//! and the Sessions beside it are still read, generated from and settled. What still ends the pass is
//! a fault of the pass itself: the scope's admission, a store, or the generation service.
//!
//! An interval that was read whole and holds nothing this build will ever learn from settles on its
//! own, through the ordinary acceptance and without a generation behind it: every turn inside it was
//! refused by a deterministic fact of its own persisted record. A page that stopped - a hole, a record
//! the source could not prove, a bound this pass could not take - is never this, and neither is a
//! Session that still holds an answer nobody processed: unprocessed and retryable input stays pending.
//!
//! # Freezing is how a failure stays harmless
//!
//! The upper bound of a batch is frozen before the batch is read, so the interval cannot grow while
//! the generator works on it. A pass that ends without a validated reply gives every bound it froze
//! back again - the scope's prompt bounds first, then each Session's answer shard - so a failure
//! pins nothing and the next pass freezes the interval anew from the same cursor. A bound freed
//! that way is a claim on an interval, not progress: no settled position moves, no candidate is
//! stored, and the freed interval is offered again exactly as it was. A pass that *does* accept
//! clears its own bounds through the acceptance itself, so nothing is released twice. Releasing is
//! reported, never silent: [`ScanReport::released`] counts the bounds given back and
//! [`ScanReport::release_code`] names the store's own code when a release could not be performed.
//!
//! Only a pass that died with its process leaves a bound behind, and both stores answer an
//! identical freeze as an idempotent no-op, so the next pass reclaims exactly that interval instead
//! of computing a second one. A visible failure never reaches that state.
//!
//! # What is stored, and what is not
//!
//! A candidate is stored as a pending proposal by the scope's own candidate store, together with the
//! input identities it cites, the control generation, the model id and the batch's source revision.
//! Nothing becomes effective here: no rule is injected into a prompt, no `AGENTS.md` is written, no
//! cognition entry is published and no projection is produced.
//!
//! # A classification is a verdict, never an approval
//!
//! Once the proposals are recorded and before any cursor moves, the pass classifies them once,
//! through [`RulesSemanticDedup`], against the rules that are effective at that moment - and only
//! those: a proposal nobody has decided is not context. The verdicts are *appended* to the candidate
//! store's increment log, and the store's fold reports a proposal that restates or conflicts with an
//! effective rule. A human approval is the only thing that puts a rule in the effective set and a
//! human revoke is the only thing that takes one out: a verdict never does either, and a retired
//! proposal is reported rather than dropped.
//!
//! A classification that cannot be performed - a provider failure, a timeout, a cancellation, an
//! unusable reply, a store refusal - is reported in [`ScanReport::dedup_code`], appends no increment
//! and fails nothing: every proposal stays pending and unjudged, and the input the batch covered
//! still settles, because a verdict refines a recorded proposal rather than gating the progress it
//! came from.
//!
//! # A candidate sits in its own store, and may rest on a prompt or on an answer
//!
//! The candidates one generation produces are recorded in the scope's own candidate document, not
//! in the scan-cursor sidecar and not in a Session's acceptance: the acceptance advances a cursor
//! and names the input it covered, and it carries no rule. That is what lets a rule rest on the
//! human's own answer as readily as on a prompt - an answer identity has a home of its own - while
//! the input a rule cites is still verified against exactly the batch this pass read. A citation
//! the batch never carried is refused before it can become a candidate.
//!
//! Every recorded candidate is pending: nothing becomes effective here, no rule is injected into a
//! prompt, no `AGENTS.md` is written, no cognition entry is published and no projection is
//! produced. [`pending_candidates`] is the read-only accessor the approval surface reads them
//! through.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use openbitfun_core_types::SessionKind;
use openbitfun_services_core::workspace_intelligence_rules_answers::{
    accept_answer_batch, freeze_answer_upper, read_answer_shard, release_answer_upper, AnswerShard,
    AnswersOutcome, MAX_ITEM_SEND_BYTES,
};
use openbitfun_services_core::workspace_intelligence_rules_candidate_store::{
    read_effective_set, record_dedup_increments, record_pending_candidates, CandidateProvenance,
    CandidatesError, CandidatesOutcome, PendingCandidate, StoredCandidate,
};
use openbitfun_services_core::workspace_intelligence_rules_sidecar::{
    RulesBatchAcceptance, RulesCursorPoint, RulesFrozenBound, RulesItemIdentity,
    RulesReleaseOutcome, RulesSessionCursors, RulesSidecarExpectation, RulesSidecarOutcome,
    RulesSidecarStore,
    RULES_SIDECAR_SCHEMA_VERSION,
};
use openbitfun_services_core::workspace_intelligence_store::WorkspaceIntelligenceStore;
use sha2::{Digest, Sha256};

use crate::infrastructure::PathManager;

use super::catalog_readonly::read_persisted_catalog;
use super::host::{ExclusivePassRefusal, WorkspaceIntelligenceHost, HOST_STOPPING_CODE};
use super::mode::{WorkspaceIntelligenceTier, WorkspaceModelRef};
#[cfg(test)]
use super::mode::WorkspaceModelResolution;
use super::policy::CONTROL_SCHEMA_VERSION;
use super::rescan::{SCOPE_BUSY_CODE, SCOPE_NOT_INTELLIGENT_CODE};
use super::rules_batch::select_batch;
use super::rules_candidates::{
    validate_rules_output, RulesCandidateBounds, RulesGenerationRaw, ValidatedRule,
};
use super::rules_contract::{
    RulesInputCounters, RulesInputItem, RulesInputItemKind, RulesInputRejectionReason,
    RulesLearningBounds, RulesPromptBatch, RulesSessionProvenance, TURN_LEVEL_REJECTION_REASONS,
};
use super::rules_dedup::{DedupError, DedupRequest, DedupRule, RulesSemanticDedup};
use super::rules_cursor::{
    accept_scan_batch, freeze_upper_bound, interval_failure, paged_interval, record_bad_input,
    settles_without_generation, should_skip_bad_input, RulesAcceptOutcome, RulesCursorBounds,
    RulesPagedBatch, RulesScanFailure,
};
use super::rules_model::{
    resolve_rules_model_reference, ExplicitWorkspaceModelGenerator, RulesCandidateGenerator,
    RulesModelRefusal,
};
use super::rules_request::{build_rules_prompt, RulesPrompt};
use super::scoped_read_io::{observe_local_tier, resolve_scope_handle};
use super::session_source::{
    read_session_interval, read_session_scope_facts, SessionIntervalBounds, SessionIntervalRead,
    SessionScopeFacts, SourceReadError,
};
use super::trusted_answers::project_answer_page;

/// Sessions one pass walks, in every branch and with no exception.
///
/// It is also the size of the window the rotation moves: a scope with more Sessions than this walks
/// a window of them, and the next pass of the same scope starts where this one stopped, so a Session
/// whose every row is refused - or a window that fills the batch budget - cannot keep the Sessions
/// behind it unread. The offset is process state only ([`SESSION_WINDOW_ROTATION`]); a restart
/// begins at the catalogue's first Session again, which is allowed because a pass over an already
/// settled Session settles nothing twice.
///
/// The bound is hard because reading a Session is IO, and a pass that walked past it "because it
/// found nothing" would make a quiet or fully refused scope the most expensive one to scan. A scope
/// wider than this counts the Sessions outside its window in [`ScanReport::sessions_pending`] and
/// covers them on later passes.
pub(crate) const MAX_PASS_SESSIONS: usize = 16;

/// Scopes whose window offset this process remembers.
///
/// It bounds the rotation table: a process that scanned more scopes than this forgets the least
/// recently used one, which costs at most one pass starting at the catalogue's first Session.
const MAX_ROTATION_SCOPES: usize = 64;
/// Items one pass's batch may carry, prompt and answer items together.
pub(crate) const MAX_PASS_ITEMS: usize = 32;
/// Sum of the batch's item text bytes.
///
/// It is 768 KiB, and it is deliberately **smaller** than [`MAX_PASS_REQUEST_BYTES`]: the request
/// that carries a batch is the system message plus the JSON framing plus one identity per item plus
/// the item text, and only the text is counted here. The 256 KiB between the two bounds is the
/// headroom that framing, ids and the system message are paid from, so a batch that fills this
/// budget exactly still assembles into a request inside the request bound - which a budget equal to
/// that bound could never do: such a batch would be refused `request_too_large` on every pass and
/// the interval it covers could never settle.
pub(crate) const MAX_PASS_TOTAL_BYTES: usize = 768 * 1024;
/// Longest single item this pass admits as learning material.
///
/// It is the answer store's own per-item send bound, referenced rather than repeated: an item this
/// pass could admit and the store could never hand over - or the reverse - would be two policies
/// disagreeing about one record. A record above it is excluded whole by the store, never silently
/// dropped and never a reason to stall the Session it belongs to.
pub(crate) const MAX_PASS_ITEM_BYTES: usize = MAX_ITEM_SEND_BYTES;
/// Stored turn records one Session read decodes, admitted or not.
pub(crate) const MAX_PASS_RAW_TURNS: usize = 256;
/// Rules one reply may contribute, matching the system prompt's own ceiling.
pub(crate) const MAX_PASS_RULES: usize = 8;
/// Longest single rule statement this pass accepts.
pub(crate) const MAX_PASS_RULE_BYTES: usize = 8 * 1024;
/// Most one assembled request may carry: the whole payload, framing and system message included.
pub(crate) const MAX_PASS_REQUEST_BYTES: usize = 1024 * 1024;
/// Attempts a confirmed unreadable turn is recorded under before this pass stops counting it.
pub(crate) const MAX_PASS_BAD_INPUT_ATTEMPTS: u32 = 3;

/// One pass generated and its inputs advanced.
pub(crate) const SCAN_GENERATED_CODE: &str = "generated";
/// One pass generated and the reply held no rule: a legal success that still advances.
pub(crate) const SCAN_NO_CANDIDATES_CODE: &str = "no_candidates";
/// Nothing in this scope was pending, so no model was asked and no cursor moved.
pub(crate) const SCAN_NO_INPUT_CODE: &str = "no_input";
/// Turns were read and every one of them was refused by the admission gates.
///
/// It is deliberately not [`SCAN_NO_INPUT_CODE`]: a workspace whose Sessions hold readable turns
/// that this build will not learn from has material and a reason, and a surface that showed "no
/// input" for it would be answering a question the pass never asked. Nothing is settled here
/// either - there is nothing to generate from - so the interval stays pending.
pub(crate) const SCAN_NO_LEARNABLE_INPUT_CODE: &str = "no_learnable_input";
/// Nothing was sent because this pass could not take what the scope still holds.
///
/// It is the honest answer for a pass that read nothing and still leaves work behind: a Session the
/// cursor owner recorded as unverifiable, or one whose interval produced no page this pass could
/// report. It is deliberately not [`SCAN_NO_INPUT_CODE`]: the scope is not idle, this pass simply
/// took nothing, and nothing is settled either.
pub(crate) const SCAN_DEFERRED_CODE: &str = "scan_deferred";
/// The control record names no model reference, or the one it names no longer resolves.
pub(crate) const SCAN_MODEL_UNRESOLVABLE_CODE: &str = "model_unresolvable";
/// The reply was not the documented document.
pub(crate) const SCAN_INVALID_REPLY_CODE: &str = "invalid_reply";
/// A candidate cited input the Session page it would be stored under does not carry.
pub(crate) const SCAN_PROVENANCE_OUTSIDE_PAGE_CODE: &str = "candidate_provenance_outside_page";
/// An answer the store handed over and the learning projection will not turn into an item.
///
/// The projection refuses an empty answer and one longer than this pass's item bound, so such an
/// answer can never be learned by this build. Accepting the shard would settle it for good, so the
/// Session stays pending instead: the pass reports this code, counts the Session as pending and
/// gives the bounds it froze back, and the next pass reads the same shard. Excluding the record is
/// the answer store's exclusion side, which this pass does not own yet.
pub(crate) const SCAN_ANSWER_UNPROJECTABLE_CODE: &str = "answer_not_projectable";
/// The control record changed while the model was working.
///
/// The generation, the model reference or the derived tier moved under the pass: the input it
/// covers was admitted against a scope that no longer exists, so nothing is stored and nothing is
/// settled.
pub(crate) const SCAN_CONTROL_CHANGED_CODE: &str = "control_changed";
/// A read stopped at a record this build could not prove.
pub(crate) const SCAN_SOURCE_UNREADABLE_CODE: &str = "source_unreadable";
/// A Session's own turn storage could not be enumerated, so the Session is not known to be empty.
///
/// This is deliberately distinct from [`SCAN_NO_INPUT_CODE`]: a `turns` entry that is a link, is not
/// a directory or cannot be read says nothing about whether the Session holds input, and reporting
/// it as an idle workspace is exactly the defect this code exists to make impossible.
pub(crate) const SCAN_SESSION_SOURCE_INCONSISTENT_CODE: &str =
    super::session_source::SESSION_SOURCE_INCONSISTENT_CODE;
/// A bound deferred input: nothing was sent, so nothing is settled.
pub(crate) const SCAN_BUDGET_DEFERRED_CODE: &str = "budget_deferred";
/// The merged batch would defer admitted input, which this pass never sends partially.
pub(crate) const SCAN_BATCH_DEFERRED_CODE: &str = "batch_deferred";
/// The assembled request would carry more payload than one request may.
pub(crate) const SCAN_REQUEST_TOO_LARGE_CODE: &str = "request_too_large";
/// The Session listing could not be read.
pub(crate) const SCAN_SESSION_LIST_FAILED_CODE: &str = "session_list_failed";
/// The scope is not an eligible local workspace of this host's persisted catalogue.
pub(crate) const SCAN_WORKSPACE_UNRESOLVABLE_CODE: &str = "workspace_unresolvable";
/// The control record could not be read, so the pass has no generation to be fenced with.
pub(crate) const SCAN_CONTROL_UNAVAILABLE_CODE: &str = "control_unavailable";
/// A store refused; [`ScanReport::store_code`] carries that store's own code.
pub(crate) const SCAN_STORE_REFUSED_CODE: &str = "store_refused";
/// The generator failed at the provider itself.
pub(crate) const GENERATOR_PROVIDER_CODE: &str = "provider_failed";
/// The generation exceeded its own deadline.
pub(crate) const GENERATOR_TIMEOUT_CODE: &str = "generation_timeout";
/// The generation was cancelled before a reply arrived.
pub(crate) const GENERATOR_CANCELLED_CODE: &str = "generation_cancelled";
/// The reply carried no assistant text at all.
pub(crate) const GENERATOR_UNUSABLE_CODE: &str = "unusable_reply";

/// Why no usable reply was produced.
///
/// The four classes are the answers a caller has to treat differently, and none of them is a retry:
/// this pass makes one attempt per pass and owns no backoff, no second model and no fallback.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RulesGeneratorError {
    /// The workspace has no model reference, or the one it names does not resolve right now.
    ModelUnresolvable,
    /// The provider call failed.
    Provider,
    /// The call exceeded its own deadline.
    Timeout,
    /// The run was cancelled before a reply arrived.
    Cancelled,
    /// The reply carried nothing usable at all.
    UnusableReply,
}

impl RulesGeneratorError {
    /// Stable machine-readable code, safe for logs and diagnostics.
    pub(crate) fn code(self) -> &'static str {
        match self {
            Self::ModelUnresolvable => SCAN_MODEL_UNRESOLVABLE_CODE,
            Self::Provider => GENERATOR_PROVIDER_CODE,
            Self::Timeout => GENERATOR_TIMEOUT_CODE,
            Self::Cancelled => GENERATOR_CANCELLED_CODE,
            Self::UnusableReply => GENERATOR_UNUSABLE_CODE,
        }
    }
}

/// The model seam's own refusal, projected onto the pass's four classes.
///
/// A reference that stopped resolving mid-flight is [`RulesGeneratorError::ModelUnresolvable`], not
/// a provider failure: it is never replaced by another model here.
impl From<RulesModelRefusal> for RulesGeneratorError {
    fn from(refusal: RulesModelRefusal) -> Self {
        match refusal {
            RulesModelRefusal::ReferenceMissing
            | RulesModelRefusal::ReferenceUnresolvable
            | RulesModelRefusal::ClientUnavailable => Self::ModelUnresolvable,
            RulesModelRefusal::RequestFailed => Self::Provider,
        }
    }
}

/// One way to obtain candidate text for one prompt.
///
/// The port exists so a pass can be driven by a deterministic double while the production generator
/// keeps the one-attempt, one-explicit-model policy of [`super::rules_model::send_rules_request`].
#[async_trait::async_trait]
pub(crate) trait RulesGenerator: Send + Sync {
    /// Produces the raw candidate text for one prompt, or refuses.
    async fn generate(
        &self,
        prompt: RulesPrompt,
    ) -> Result<RulesGenerationRaw, RulesGeneratorError>;
}

/// The production generator: the workspace's own configured model, one attempt.
#[async_trait::async_trait]
impl RulesGenerator for ExplicitWorkspaceModelGenerator {
    async fn generate(
        &self,
        prompt: RulesPrompt,
    ) -> Result<RulesGenerationRaw, RulesGeneratorError> {
        RulesCandidateGenerator::generate(self, &prompt)
            .await
            .map_err(RulesGeneratorError::from)
    }
}

/// What one pass settled, in codes and counts only.
///
/// It carries no user text, no rule text, no path and no scope string: a surface renders the code
/// and the counters, and nothing here can leak the material the pass read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ScanReport {
    /// Overall code; see the `SCAN_*` constants of this module.
    pub(crate) code: String,
    /// The model reference this pass generated with, when it got that far.
    pub(crate) model_id: Option<String>,
    /// Sessions the scope's listing attributed to this workspace, before any window or budget.
    ///
    /// It is the eligible total, not the number of Sessions one pass walks: a scope wider than a
    /// pass answers how much there was to look at, and [`Self::sessions_pending`] says how much of
    /// it stayed for later.
    pub(crate) sessions_listed: usize,
    /// Sessions whose prompt page covered its frozen bound and was accepted this pass.
    ///
    /// An interval that was read whole and refused whole is accepted without a generation behind it,
    /// so a deterministically refused Session is counted here once and is not offered again.
    pub(crate) sessions_scanned: usize,
    /// Sessions whose interval read produced a page.
    ///
    /// A page is read even when every row of it is refused or excluded - that is exactly what this
    /// field exists to show. A Session a bound deferred, a gap stopped or an idle one never got this
    /// far and is counted in [`Self::sessions_pending`] or [`Self::sessions_without_turns`] instead.
    /// It is counted at the page, not at the settle: the difference between [`Self::sessions_read`]
    /// and [`Self::sessions_scanned`] is "the page could not be settled", and [`Self::code`] names
    /// why - a deferral, a hole, a record the source could not prove or an unlearnable answer.
    pub(crate) sessions_read: usize,
    /// Prompt items the pages admitted.
    pub(crate) prompts_examined: usize,
    /// Answer items the shards admitted.
    pub(crate) answers_examined: usize,
    /// Prompt items the batch sent.
    pub(crate) prompts_sent: usize,
    /// Answer items the batch sent.
    pub(crate) answers_sent: usize,
    /// Prompt items excluded whole for their own length.
    pub(crate) prompts_excluded: usize,
    /// Turn-level admission refusals over the pages this pass read, one per refused turn.
    ///
    /// An overlong item is not counted here: it is [`Self::prompts_excluded`], the terminal state
    /// of its own layer, and counting it twice would make one refusal look like two. Everything
    /// else - a denied submission kind, an unreadable record, a marker, an empty text, another
    /// scope - is here, and [`Self::rejection_counts`] says how they split.
    pub(crate) prompts_rejected: usize,
    /// Items admitted although their message carried no provenance record at all.
    ///
    /// Informational, like the per-page counter it sums: a missing record is admitted by decision,
    /// so this reports how much learned material came from a row nothing attested.
    pub(crate) admitted_unattested: usize,
    /// [`Self::prompts_rejected`] split by reason, in the declared code order, non-zero rows only.
    ///
    /// The order is fixed rather than first-seen, so two passes over one input render the same
    /// rows and a surface can diff them.
    pub(crate) rejection_counts: Vec<RulesRejectionCount>,
    /// Answer items the store classified as unsendable at any bound, excluded whole.
    pub(crate) answers_excluded: usize,
    /// Candidates the reply yielded and the candidate store holds as pending.
    pub(crate) candidates: usize,
    /// Sessions whose cursors advanced.
    ///
    /// It counts the Sessions settled through an acceptance, whether a generation stood behind that
    /// acceptance or the interval was refused whole and needed none.
    pub(crate) sessions_settled: usize,
    /// Sessions this pass did not settle and could not finish.
    ///
    /// It is the Sessions the walk never reached - outside the window, or behind a full batch - plus
    /// the ones a bound, a hole, a source fault or an unlearnable answer left pending. A Session with
    /// nothing left to read is **not** here: it is caught up, and counting it would make a drained
    /// scope look stalled for as long as it stays quiet.
    pub(crate) sessions_pending: usize,
    /// Sessions this pass walked whose own storage genuinely holds no turn.
    ///
    /// It is the "idle, not broken" half of the fault distinction: such a Session has no `turns`
    /// entry at all, so reading it as `no_input` is the truth. A Session whose turn storage cannot
    /// be enumerated is counted in [`Self::sessions_inconsistent`] instead.
    pub(crate) sessions_without_turns: usize,
    /// Sessions this pass could not read because their own source is inconsistent or unreadable.
    ///
    /// A `turns` entry that is a link, is not a directory or cannot be enumerated, or a turn record
    /// that cannot be read or attributed, is this: the Session's material is not known to be empty,
    /// so the pass names the fault rather than reporting a workspace with nothing to learn from.
    pub(crate) sessions_inconsistent: usize,
    /// The stable codes the per-Session source faults answered, in the order they were seen.
    ///
    /// A fault does not stop the pass - one broken Session must not starve the scope - so this is
    /// where its reason stays visible, and the overall code names the first one when nothing else
    /// was learned.
    pub(crate) source_codes: Vec<String>,
    /// Frozen bounds this pass gave back.
    ///
    /// A bound is one store's claim on one interval: the scope's prompt bounds are released
    /// together and each Session's answer shard separately, so this counts what was actually given
    /// back - including the bound of a Session this pass left pending while it settled the rest.
    pub(crate) released: usize,
    /// The store's own code when a release could not be performed.
    ///
    /// A release failure never changes the overall code: the pass still reports why it stopped, and
    /// this names the store condition that left a bound behind, verbatim.
    pub(crate) release_code: Option<String>,
    /// The dedup classification's own code, when it could not be performed.
    ///
    /// A dedup failure is not fatal: the candidates stay pending with no verdict, and the pass still
    /// settles the interval it generated from. `None` means every proposal was classified.
    pub(crate) dedup_code: Option<String>,
    /// The refusing party's own code, when the pass stopped on one.
    pub(crate) store_code: Option<String>,
}

impl ScanReport {
    /// A report for a pass that stopped before it read anything.
    pub(crate) fn refused(code: &str) -> Self {
        Self {
            code: code.to_owned(),
            model_id: None,
            sessions_listed: 0,
            sessions_scanned: 0,
            sessions_read: 0,
            prompts_examined: 0,
            answers_examined: 0,
            prompts_sent: 0,
            answers_sent: 0,
            prompts_excluded: 0,
            prompts_rejected: 0,
            admitted_unattested: 0,
            rejection_counts: Vec::new(),
            answers_excluded: 0,
            candidates: 0,
            sessions_settled: 0,
            sessions_pending: 0,
            sessions_without_turns: 0,
            sessions_inconsistent: 0,
            source_codes: Vec::new(),
            released: 0,
            release_code: None,
            dedup_code: None,
            store_code: None,
        }
    }
}

/// One rejection code and how many times a pass answered it.
///
/// It carries a code from [`RulesInputRejectionReason::code`] and a count, never a message id, a
/// session id or any text: the report states why input was refused, not what it said.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RulesRejectionCount {
    /// The stable rejection code.
    pub(crate) code: &'static str,
    /// How many turns were refused with that code.
    pub(crate) count: usize,
}

/// The Session-window rotation of this process: one offset per scope, most recently used first.
///
/// It is deliberate process state, not stored state. It decides only *which* Sessions one pass
/// starts at, never which input is pending, so losing it - a restart - costs freshness and no
/// correctness: a pass over an already settled Session settles nothing twice, and the scope is
/// drained by the same rotation a pass later. No lock is held across an await: the offset is read
/// before the pass reads anything and written after it stops.
static SESSION_WINDOW_ROTATION: std::sync::Mutex<Vec<(String, usize)>> =
    std::sync::Mutex::new(Vec::new());

/// The rotation table, with a poisoned lock treated as an empty one.
fn rotation_table() -> std::sync::MutexGuard<'static, Vec<(String, usize)>> {
    SESSION_WINDOW_ROTATION
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// The first slot of this scope's listing one pass walks.
///
/// A scope whose last pass covered its whole listing starts at the catalogue's first Session again,
/// so a scope small enough for one window keeps the catalogue's own order; a scope whose last pass
/// stopped inside the listing continues where it stopped.
fn session_window_start(scope_id: &str, listed: usize) -> usize {
    if listed == 0 {
        return 0;
    }
    let start = rotation_table()
        .iter()
        .find(|(scope, _)| scope == scope_id)
        .map(|(_, offset)| offset % listed)
        .unwrap_or(0);

    start
}

/// Records where the next pass of this scope starts, after it walked `walked` slots from `start`.
///
/// A pass that walked nothing keeps whatever its scope had, and a pass that covered the whole
/// listing forgets the offset: there is no remainder to start at, and every Session of the scope
/// will be looked at again from the head next time.
fn advance_session_window(scope_id: &str, listed: usize, start: usize, walked: usize) {
    if listed == 0 || walked == 0 {
        return;
    }
    if walked >= listed {
        rotation_table().retain(|(scope, _)| scope != scope_id);
        return;
    }
    let next = (start + walked) % listed;
    let mut table = rotation_table();
    table.retain(|(scope, _)| scope != scope_id);
    if table.len() >= MAX_ROTATION_SCOPES {
        table.pop();
    }

    table.insert(0, (scope_id.to_owned(), next));
}

/// Folds one read page into the report: read, admitted, excluded, and what the gates refused.
///
/// A Session this pass can generate from and one it must leave pending both go through here: the
/// page was read either way, and a deferral is not a reason to lose the facts it answered.
fn observe_page(
    report: &mut ScanReport,
    admission: &mut RulesInputCounters,
    page: &RulesPagedBatch,
) {
    report.sessions_read += 1;
    report.prompts_examined += page.items.len();
    report.prompts_excluded += page.excluded_overlong.len();
    admission.merge(&page.counters);
    materialize_admission(report, admission);
}

/// The candidates this scope holds as pending proposals, in recording order.
///
/// Read-only and side-effect free: it neither approves, injects nor rewrites anything. It reads the
/// scope's own candidate document, so a proposal backed by an answer is as visible here as one
/// backed by a prompt. A scope with no document answers an empty list.
///
/// Nothing in this tree calls it: the approval surface builds its list from the candidate store
/// directly (`app::list_rule_candidates`), which is why the module keeps a `dead_code` allowance
/// that names it. It stays as the pass-side reader of the same document.
pub(crate) async fn pending_candidates(
    candidates_root: &Path,
    scope_id: &str,
    workspace_id: &str,
) -> Result<Vec<StoredCandidate>, CandidatesError> {
    use openbitfun_services_core::workspace_intelligence_rules_candidate_store::{
        read_candidates, CandidateState,
    };
    let snapshot = read_candidates(candidates_root, scope_id, workspace_id).await?;
    Ok(snapshot
        .map(|snapshot| {
            snapshot
                .candidates
                .into_iter()
                .filter(|candidate| candidate.state == CandidateState::Pending)
                .collect()
        })
        .unwrap_or_default())
}

/// One Session's contribution to this pass.
struct SessionInput {
    /// The prompt page of this Session.
    page: RulesPagedBatch,
    /// The frozen answer shard of the same Session, when it had one.
    answers: Option<AnswerShard>,
    /// Prompt items plus answer items.
    items: Vec<RulesInputItem>,
    /// Answer items this Session contributed.
    answer_items: usize,
    /// Answer records this Session's shard excluded whole because the store will never send them.
    answer_excluded: usize,
}

/// One Session whose covered interval holds no learning material at all.
///
/// Every turn inside the interval the page read was refused by a deterministic fact of its own
/// persisted record, and the Session contributed no answer item either, so nothing about it depends
/// on a model: it settles on its own instead of being re-read on every later pass. It is settled
/// through the ordinary acceptances, so the range it names is still the range the page read.
struct RefusedSession {
    /// The prompt page of this Session, which covered its frozen bound.
    page: RulesPagedBatch,
    /// The frozen answer shard of the same Session, when it had one.
    answers: Option<AnswerShard>,
    /// Answer records this Session's shard excluded whole because the store will never send them.
    answer_excluded: usize,
}

/// What one Session could not contribute.
struct SessionRefusal {
    code: String,
    store_code: Option<String>,
    /// Sessions this refusal leaves pending, which the report counts.
    pending_sessions: usize,
    /// The page the Session read before this refusal, when it got that far.
    page: Option<RulesPagedBatch>,
}

impl SessionRefusal {
    /// A refusal this pass decided.
    fn pass(code: &str) -> Self {
        Self {
            code: code.to_owned(),
            store_code: None,
            pending_sessions: 0,
            page: None,
        }
    }

    /// A refusal a store answered, carried verbatim.
    fn stored(store_code: &str) -> Self {
        Self {
            code: SCAN_STORE_REFUSED_CODE.to_owned(),
            store_code: Some(store_code.to_owned()),
            pending_sessions: 0,
            page: None,
        }
    }

    /// The page this refusal read, taken out so the report can fold it before the report is built.
    fn take_page(&mut self) -> Option<RulesPagedBatch> {
        self.page.take()
    }

    /// An answer the store handed over and the projection refused, which leaves the Session pending.
    ///
    /// The count of refused answers itself is not carried: no surface renders it, and the one fact
    /// a caller acts on is that this Session is still pending and why.
    fn unprojectable_answer(page: RulesPagedBatch) -> Self {
        Self {
            code: SCAN_ANSWER_UNPROJECTABLE_CODE.to_owned(),
            store_code: None,
            pending_sessions: 1,
            page: Some(page),
        }
    }

    /// A fault of this one Session's own source: it is isolated, diagnosed and left pending.
    ///
    /// One broken Session must not starve the scope, so its fault is carried as the reason this
    /// Session stays pending rather than ending the pass: the Sessions behind it are unaffected, and
    /// a workspace whose every Session is broken reports this code instead of a blanket `no_input`.
    /// Nothing about it is settled, and every bound it froze goes back through the ledger.
    fn isolated_source(code: &str) -> Self {
        Self {
            code: code.to_owned(),
            store_code: None,
            pending_sessions: 1,
            page: None,
        }
    }

    /// The same fault, carrying the page this Session read before it stopped.
    ///
    /// The page travels with the refusal so the facts it answered - what was read, what was refused,
    /// what was excluded whole - are still reported although nothing of it may settle.
    fn isolated_source_with_page(code: &str, page: RulesPagedBatch) -> Self {
        Self {
            code: code.to_owned(),
            store_code: None,
            pending_sessions: 1,
            page: Some(page),
        }
    }

    /// Whether this refusal leaves its Session pending instead of ending the pass.
    ///
    /// A deferral is a fact about one Session - an answer this build can never learn - and the
    /// Sessions behind it in the catalogue are unaffected by it. A store or read refusal is not a
    /// deferral: it says nothing about the next Session, so the pass stops instead of guessing.
    fn leaves_the_session_pending(&self) -> bool {
        self.pending_sessions > 0
    }

    /// The report this refusal turns one pass into, keeping the counters it had reached.
    fn into_report(self, mut report: ScanReport) -> ScanReport {
        report.code = self.code;
        report.store_code = self.store_code;
        report.sessions_pending += self.pending_sessions;
        report
    }
}

/// Whether a per-Session refusal code says the Session's own *source* could not be read.
///
/// Those are the refusals a surface has to be able to tell apart from an empty workspace: the
/// Session's material is unknown, not absent. They are isolated to their own Session - diagnosed and
/// left pending - so they never end the pass.
fn is_source_fault(code: &str) -> bool {
    code == SCAN_SESSION_SOURCE_INCONSISTENT_CODE
        || code == SCAN_SOURCE_UNREADABLE_CODE
        || code == SourceReadError::SessionUnattributable.as_str()
}

/// The bounds one pass froze and still owns, so a failed pass can give them back.
///
/// A Session that an acceptance settles leaves this list: its bound is cleared by the acceptance
/// itself, and releasing it again would be a second write for a state that is already gone.
#[derive(Default)]
struct FreezeLedger {
    /// Whether any Session of this scope holds a prompt bound this pass froze or reclaimed.
    ///
    /// The prompt cursors of a scope are released together, so one boolean covers every Session; a
    /// scope whose accepted Sessions already cleared theirs answers "nothing frozen" and writes
    /// nothing.
    prompts: bool,
    /// Sessions whose answer shard this pass froze and did not accept yet.
    answers: Vec<String>,
}

impl FreezeLedger {
    /// Records a prompt bound this pass froze, or reclaimed from a crashed pass.
    fn froze_prompts(&mut self) {
        self.prompts = true;
    }

    /// Records an answer shard this pass froze.
    fn froze_answers(&mut self, session_id: &str) {
        self.answers.push(session_id.to_owned());
    }

    /// Forgets one Session, whose bound its own acceptance just cleared.
    fn accepted(&mut self, session_id: &str) {
        self.answers.retain(|stored| stored != session_id);
    }

    /// Gives every bound this pass still owns back, in a stated order, and reports the outcome.
    ///
    /// The prompt bounds of the scope go first, because they are one call and cover the Sessions a
    /// later generation would otherwise find pinned; then each frozen answer shard, one Session at
    /// a time. Nothing here changes an overall code: the pass already decided why it stopped, so a
    /// release that refuses is reported beside that reason instead of replacing it.
    async fn release(
        self,
        sidecar: &RulesSidecarStore,
        answers_root: &Path,
        scope_id: &str,
        workspace_id: &str,
        control_generation: u64,
        mut report: ScanReport,
    ) -> ScanReport {
        if self.prompts {
            match current_revision(sidecar, scope_id).await {
                Ok(revision) => {
                    let expectation = expectation(revision, control_generation);
                    match sidecar.release_upper_bound(scope_id, &expectation).await {
                        Ok(RulesReleaseOutcome::Released { .. }) => report.released += 1,
                        Ok(RulesReleaseOutcome::NotFrozen { .. }) => {}
                        Ok(RulesReleaseOutcome::Conflict { .. }) => {
                            report.release_code.get_or_insert_with(|| "conflict".to_owned());
                        }
                        Ok(RulesReleaseOutcome::Rejected(refusal)) => {
                            report
                                .release_code
                                .get_or_insert_with(|| refusal.code().to_owned());
                        }
                        Err(error) => {
                            report
                                .release_code
                                .get_or_insert_with(|| error.code().to_owned());
                        }
                    }
                }
                Err(refusal) => {
                    let code = refusal.store_code.unwrap_or(refusal.code);
                    report.release_code.get_or_insert(code);
                }
            }
        }
        for session_id in &self.answers {
            match release_answer_upper(answers_root, scope_id, workspace_id, session_id).await {
                Ok(AnswersOutcome::Applied { .. }) => report.released += 1,
                Ok(AnswersOutcome::Replayed { .. }) => {}
                Ok(AnswersOutcome::Rejected(refusal)) => {
                    report
                        .release_code
                        .get_or_insert_with(|| refusal.code().to_owned());
                }
                Ok(AnswersOutcome::Recorded { .. }) => {
                    report
                        .release_code
                        .get_or_insert_with(|| "unexpected_store_outcome".to_owned());
                }
                Err(error) => {
                    report
                        .release_code
                        .get_or_insert_with(|| error.code().to_owned());
                }
            }
        }
        report
    }
}

/// The control facts one pass is fenced with.
#[derive(Clone, PartialEq, Eq)]
struct ControlFacts {
    /// The generation the stores are fenced with, read from the authoritative record.
    generation: u64,
    /// The model reference the record names, when it names one.
    model_reference: Option<WorkspaceModelRef>,
}

/// The deadline one generation is given when the production entry runs the pass.
pub(crate) const GENERATION_DEADLINE: std::time::Duration = std::time::Duration::from_secs(120);

/// Runs one explicit pass over one already-admitted scope.
///
/// See this module's documentation for the order. Every step is a refusal instead of a guess, and a
/// refusal leaves both stores exactly as it found them.
pub(crate) async fn scan_rules_once(
    paths: &PathManager,
    host: &WorkspaceIntelligenceHost,
    workspace_id: &str,
    generator: &dyn RulesGenerator,
    dedup: &dyn RulesSemanticDedup,
) -> ScanReport {
    scan_rules_once_with_deadline(
        paths,
        host,
        workspace_id,
        generator,
        dedup,
        GENERATION_DEADLINE,
    )
    .await
}

/// The same pass with an explicit model deadline.
///
/// The deadline bounds both model calls the pass makes - the one generation and the one semantic
/// classification - and the two are **sequential**, so a worst-case pass waits about twice the
/// deadline while it holds its own scope's exclusive registration. It is a parameter so a caller
/// can state
/// the one value the pass otherwise owns, and so a test can bound it in milliseconds; the
/// production entry above states [`GENERATION_DEADLINE`].
pub(crate) async fn scan_rules_once_with_deadline(
    paths: &PathManager,
    host: &WorkspaceIntelligenceHost,
    workspace_id: &str,
    generator: &dyn RulesGenerator,
    dedup: &dyn RulesSemanticDedup,
    deadline: std::time::Duration,
) -> ScanReport {
    let scope = match resolve_scope_handle(paths, workspace_id).await {
        Ok((_control, scope)) => scope,
        Err(refusal) => return ScanReport::refused(refusal.as_str()),
    };
    match observe_local_tier(paths, workspace_id).await {
        Ok(WorkspaceIntelligenceTier::Intelligent) => {}
        Ok(_) => return ScanReport::refused(SCOPE_NOT_INTELLIGENT_CODE),
        Err(refusal) => return ScanReport::refused(refusal.as_str()),
    }
    let scope_id = scope.as_str();
    let Some(control) = control_facts(paths, &scope_id).await else {
        return ScanReport::refused(SCAN_CONTROL_UNAVAILABLE_CODE);
    };
    // The scope's registration is taken before a store is opened, so a busy scope reads nothing,
    // freezes nothing and asks no model, and a host that is draining or stopped starts no pass at
    // all. The guard is held across the whole pass and dropped on every exit path.
    let _pass = match host.try_begin_exclusive_pass(&scope_id) {
        Ok(guard) => guard,
        Err(ExclusivePassRefusal::Busy) => return ScanReport::refused(SCOPE_BUSY_CODE),
        Err(ExclusivePassRefusal::Stopping) => return ScanReport::refused(HOST_STOPPING_CODE),
    };
    // The model is resolved before anything is frozen: an absent or unresolvable reference is a
    // refusal with nothing read and nothing pinned.
    let Some(reference) = control.model_reference.clone() else {
        return ScanReport::refused(SCAN_MODEL_UNRESOLVABLE_CODE);
    };
    if resolve_model(paths, host, &reference).await.is_err() {
        return ScanReport::refused(SCAN_MODEL_UNRESOLVABLE_CODE);
    }
    let model_id = reference.as_str().to_owned();

    let Some(workspace_root) = workspace_root_of(paths, workspace_id).await else {
        return ScanReport::refused(SCAN_WORKSPACE_UNRESOLVABLE_CODE);
    };
    let sessions_root = paths.project_sessions_dir(&workspace_root);
    let facts = match list_sessions(sessions_root.clone()).await {
        Ok(facts) => facts,
        Err(()) => return ScanReport::refused(SCAN_SESSION_LIST_FAILED_CODE),
    };
    let sessions: Vec<String> = facts
        .sessions
        .iter()
        .filter(|session| {
            session.workspace_id.as_deref() == Some(workspace_id)
                && session.session_kind == SessionKind::Standard
                && !session.has_parent_relationship
        })
        .map(|session| session.session_id.clone())
        .collect();

    let sidecar_root = paths.workspace_intelligence_rules_sidecar_dir();
    let sidecar = RulesSidecarStore::new(sidecar_root, vec![RULES_SIDECAR_SCHEMA_VERSION]);
    let answers_root = paths.workspace_intelligence_dir();
    let candidates_root = paths.workspace_intelligence_rules_candidates_dir();
    let learning = learning_bounds();

    let mut report = ScanReport::refused(SCAN_NO_INPUT_CODE);
    report.model_id = Some(model_id.clone());
    report.sessions_listed = sessions.len();

    let mut collected: Vec<SessionInput> = Vec::new();
    // Intervals that were read whole and refused whole: they settle on their own after the walk,
    // whatever the rest of this pass decides.
    let mut refusals: Vec<RefusedSession> = Vec::new();
    let mut frozen = FreezeLedger::default();
    let mut remaining_items = MAX_PASS_ITEMS;
    let mut remaining_bytes = MAX_PASS_TOTAL_BYTES;
    // How many Sessions this pass walked, and how many of those had nothing left to read.
    let mut walked = 0usize;
    let mut caught_up = 0usize;
    // Items a page admitted and this pass could not take: a deferred page never settles, so its
    // items stay unsent - and that is a deferral, not a scope with nothing to learn from.
    let mut deferred_items = 0usize;
    // What the eligibility projection answered for every turn the pages read, folded across the
    // Sessions. It is reporting only: no cursor, no acceptance and no generation reads it.
    let mut admission = RulesInputCounters::default();
    // The code of the last deferral that leaves a Session pending, so a pass with no material at all
    // can name the reason instead of reporting a blanket absence of input.
    let mut unprojectable: Option<String> = None;
    // The walk covers this pass's window and stops there: a Session is read only inside it, so one
    // pass costs one window of IO whatever the scope holds. It also stops when the batch is full.
    // The Sessions it did not reach stay pending for the next pass, whose window starts where this
    // one stopped - that rotation is what keeps the Sessions behind a refused or budget-filling
    // window reachable at all.
    let window_start = session_window_start(&scope_id, sessions.len());
    while walked < sessions.len() && walked < MAX_PASS_SESSIONS {
        if remaining_items == 0 || remaining_bytes == 0 {
            break;
        }
        let session_id = &sessions[(window_start + walked) % sessions.len()];

        walked += 1;
        let bounds = cursor_bounds(remaining_items, remaining_bytes);
        let collected_session = collect_session(
            &sessions_root,
            &sidecar,
            &answers_root,
            &scope_id,
            workspace_id,
            session_id,
            &bounds,
            &learning,
            control.generation,
            remaining_bytes,
            &mut frozen,
        )
        .await;
        match collected_session {
            Ok(Collected::Input(input)) => {
                observe_page(&mut report, &mut admission, &input.page);
                report.answers_examined += input.answer_items;
                report.answers_excluded += input.answer_excluded;
                remaining_items = remaining_items.saturating_sub(input.items.len());
                remaining_bytes = remaining_bytes
                    .saturating_sub(input.items.iter().map(|item| item.raw_bytes).sum());
                collected.push(input);
            }
            // An idle Session is a fact about that Session, not a reason to stop: it is counted on
            // its own so a surface can tell "this workspace has nothing yet" from "this workspace's
            // storage could not be read", which is the distinction the answer to a user depends on.
            Ok(Collected::NoTurn) => report.sessions_without_turns += 1,
            // An interval that was read whole and refused whole is terminal for this build: it is
            // settled after the walk, through the ordinary acceptances, so no later pass re-reads the
            // same refusals. The page it walked still answers what the gates said about those turns.
            Ok(Collected::Refused(refused)) => {
                observe_page(&mut report, &mut admission, &refused.page);
                report.answers_excluded += refused.answer_excluded;
                refusals.push(refused);
            }
            // A deferred Session takes no material, but the page it walked still answered something:
            // a deferral is not a reason to lose what the admission gates said about those turns.
            Ok(Collected::Pending(page)) => {
                report.sessions_pending += 1;
                if let Some(page) = page.as_ref() {
                    deferred_items += page.items.len();
                    observe_page(&mut report, &mut admission, page);
                }
            }
            // Every turn this Session stores is already settled: it is caught up, not deferred, so it
            // moves neither counter. Counting it would make a drained scope look stalled for as long
            // as it stays quiet.
            Ok(Collected::Settled) => caught_up += 1,
            // One Session's unlearnable answer or unreadable source must not starve the scope: it is
            // counted as pending, its frozen bounds stay in the ledger for the release below, and the
            // pass carries on with the Sessions behind it in the catalogue's own order.
            Err(mut refusal) => {
                // A refusal that comes after a page was read still carries that page: the pass stops
                // (or leaves its Session pending) for a reason of its own, and the facts that page
                // answered must not disappear with it.
                if let Some(page) = refusal.take_page() {
                    observe_page(&mut report, &mut admission, &page);
                }
                if refusal.leaves_the_session_pending() {
                    report.sessions_pending += refusal.pending_sessions;
                    if is_source_fault(&refusal.code) {
                        report.sessions_inconsistent += refusal.pending_sessions;
                        report.source_codes.push(refusal.code.clone());
                    }
                    unprojectable.get_or_insert(refusal.code);
                } else {
                    // A fatal refusal still names the Session it came from, so a surface that sees the
                    // pass stop can see that its source, not its content, was the reason.
                    if is_source_fault(&refusal.code) {
                        report.sessions_inconsistent += 1;
                        report.source_codes.push(refusal.code.clone());
                    }
                    let mut report = refusal.into_report(report);
                    // A pass that stops on one Session's fault still leaves the rest of its window
                    // and the rest of the listing unread. Those Sessions are pending for the next
                    // pass, and the next pass starts after the one that stopped this pass - so a
                    // fault cannot pin the same window, and the Sessions behind it are read.
                    report.sessions_pending += sessions.len().saturating_sub(walked);
                    advance_session_window(&scope_id, sessions.len(), window_start, walked);
                    return frozen
                        .release(
                            &sidecar,
                            &answers_root,
                            &scope_id,
                            workspace_id,
                            control.generation,
                            report,
                        )
                        .await;
                }
            }
        }
    }
    // The Sessions this pass did not reach stay pending for the next one, whose window starts here.
    report.sessions_pending += sessions.len().saturating_sub(walked);
    advance_session_window(&scope_id, sessions.len(), window_start, walked);

    // Deterministic refusals settle on their own, before anything is generated. The intervals they
    // name were read whole and hold nothing this build will ever learn from, so no later outcome of
    // this pass - a provider failure, a refused store, a control change - can make them pending
    // again. Each one is settled through the ordinary acceptances, so the range it names is still
    // the range the page read; a store that refuses one of them is a storage fault and ends the pass
    // like any other, with the bounds this pass still owns given back.
    for refused in &refusals {
        if let Err(refusal) = advance_prompts(
            &sidecar,
            &scope_id,
            &refused.page,
            control.generation,
            &model_id,
            &refusal_source_revision(&refused.page),
        )
        .await
        {
            let report = refusal.into_report(report);
            return frozen
                .release(
                    &sidecar,
                    &answers_root,
                    &scope_id,
                    workspace_id,
                    control.generation,
                    report,
                )
                .await;
        }
        report.sessions_scanned += 1;
        if let Some(shard) = &refused.answers {
            if let Err(refusal) = advance_answers(
                &answers_root,
                &scope_id,
                workspace_id,
                &refused.page.session_id,
                shard,
            )
            .await
            {
                let report = refusal.into_report(report);
                return frozen
                    .release(
                        &sidecar,
                        &answers_root,
                        &scope_id,
                        workspace_id,
                        control.generation,
                        report,
                    )
                    .await;
            }
        }
        report.sessions_settled += 1;
        // The acceptance cleared this Session's bounds itself, so the release below has nothing to
        // give back for it.
        frozen.accepted(&refused.page.session_id);
    }

    let mut items: Vec<RulesInputItem> = Vec::new();
    for input in &collected {
        items.extend(input.items.iter().cloned());
    }
    if items.is_empty() {
        report.code = empty_pass_code(
            unprojectable.as_deref(),
            deferred_items,
            &report,
        );
        return frozen
            .release(
                &sidecar,
                &answers_root,
                &scope_id,
                workspace_id,
                control.generation,
                report,
            )
            .await;
    }
    let selection = select_batch(items, &learning);
    if !selection.deferred.is_empty() {
        // Every page was bounded by the remaining budget, so a deferral here means the pages and
        // the batch disagree. This pass never sends a partial batch.
        report.code = SCAN_BATCH_DEFERRED_CODE.to_owned();
        report.sessions_pending = unsettled_sessions(&report, caught_up);
        return frozen
            .release(
                &sidecar,
                &answers_root,
                &scope_id,
                workspace_id,
                control.generation,
                report,
            )
            .await;
    }
    let batch: RulesPromptBatch = selection.batch;
    report.prompts_sent = batch
        .items
        .iter()
        .filter(|item| item.kind == RulesInputItemKind::HumanPrompt)
        .count();
    report.answers_sent = batch.items.len() - report.prompts_sent;

    // The request is assembled here and bounded here: the batch is legal item by item and inside the
    // text budget, and the payload it turns into - framing, ids and the system message included - is
    // what one request may carry. Crossing that ceiling refuses the pass with its own code instead
    // of sending a request no provider would take whole.
    let request = build_rules_prompt(&batch, &[]);
    if request.user.len() + request.system.len() > MAX_PASS_REQUEST_BYTES {
        report.code = SCAN_REQUEST_TOO_LARGE_CODE.to_owned();
        return frozen
            .release(
                &sidecar,
                &answers_root,
                &scope_id,
                workspace_id,
                control.generation,
                report,
            )
            .await;
    }
    // One attempt, under one deadline. The generation is the only step that can take unbounded
    // time, so it is the only step that is bounded by a clock: on elapse the attempt is abandoned,
    // no candidate is stored, no cursor moves and the ledger gives both frozen bounds back.
    let generated = match tokio::time::timeout(deadline, generator.generate(request)).await {
        Ok(result) => result,
        Err(_) => Err(RulesGeneratorError::Timeout),
    };
    let reply = match generated {
        Ok(raw) => raw,
        Err(error) => {
            report.code = error.code().to_owned();
            return frozen
                .release(
                    &sidecar,
                    &answers_root,
                    &scope_id,
                    workspace_id,
                    control.generation,
                    report,
                )
                .await;
        }
    };
    // The control record and the tier are re-read now that the model has answered and before a
    // single candidate is stored or a cursor moves. The record the pass was admitted under was read
    // before it froze anything, and a generation takes real time: a scope that was switched off,
    // re-pointed at another model or moved to a new control generation meanwhile must not have the
    // input it admitted settled against a control that no longer exists. Any difference - and a
    // record or tier that can no longer be read at all - refuses the whole pass.
    if control_moved(paths, workspace_id, &scope_id, &control).await {
        report.code = SCAN_CONTROL_CHANGED_CODE.to_owned();
        return frozen
            .release(
                &sidecar,
                &answers_root,
                &scope_id,
                workspace_id,
                control.generation,
                report,
            )
            .await;
    }
    let validated = match validate_rules_output(
        &reply,
        &batch,
        &[],
        &RulesCandidateBounds {
            max_rules: MAX_PASS_RULES,
            max_rule_bytes: MAX_PASS_RULE_BYTES,
        },
    ) {
        Ok(validated) => validated,
        Err(refusal) => {
            report.code = SCAN_INVALID_REPLY_CODE.to_owned();
            report.store_code = Some(refusal.code().to_owned());
            return frozen
                .release(
                    &sidecar,
                    &answers_root,
                    &scope_id,
                    workspace_id,
                    control.generation,
                    report,
                )
                .await;
        }
    };
    // One identity map for the whole batch. A prompt identity is the admitted page's own, an answer
    // identity comes from the attested answer the shard carried, and a candidate may cite either:
    // a rule resting on the human's own answer is storable, so the kind of input it rests on no
    // longer refuses the batch. What still refuses it is a citation this batch never carried.
    let mut identities: BTreeMap<String, CandidateProvenance> = BTreeMap::new();
    for input in &collected {
        for identity in &input.page.admitted {
            identities
                .entry(identity.message_id.clone())
                .or_insert_with(|| {
                    CandidateProvenance::prompt(
                        identity.session_id.clone(),
                        identity.turn_index,
                        identity.turn_id.clone(),
                        identity.message_id.clone(),
                        identity.revision.clone(),
                    )
                });
        }
        for item in input
            .items
            .iter()
            .filter(|item| item.kind == RulesInputItemKind::HumanAnswer)
        {
            identities
                .entry(item.item_id.clone())
                .or_insert_with(|| {
                    CandidateProvenance::answer(item.session_id.clone(), item.item_id.clone())
                });
        }
    }
    let mut candidates: Vec<PendingCandidate> = Vec::new();
    for rule in &validated.rules {
        let cited: Option<Vec<CandidateProvenance>> = rule
            .provenance_item_ids
            .iter()
            .map(|id| identities.get(id).cloned())
            .collect();
        let Some(cited) = cited else {
            // The model cited input this batch never carried. Nothing is dropped silently and
            // nothing is accepted or recorded.
            report.code = SCAN_PROVENANCE_OUTSIDE_PAGE_CODE.to_owned();
            report.sessions_pending = unsettled_sessions(&report, caught_up);
            return frozen
                .release(
                    &sidecar,
                    &answers_root,
                    &scope_id,
                    workspace_id,
                    control.generation,
                    report,
                )
                .await;
        };
        candidates.push(pending_candidate(rule, cited));
    }
    let source_revision = batch_source_revision(&batch);

    // The candidates are recorded as pending proposals before any cursor moves: the rule the model
    // wrote is the durable artifact, and recording the same content again is an idempotent no-op,
    // so a failure after this point repeats the record instead of losing the rule.
    if let Err(refusal) = record_candidates(
        &candidates_root,
        &scope_id,
        workspace_id,
        control.generation,
        &model_id,
        &source_revision,
        &candidates,
    )
    .await
    {
        let report = refusal.into_report(report);
        return frozen
            .release(
                &sidecar,
                &answers_root,
                &scope_id,
                workspace_id,
                control.generation,
                report,
            )
            .await;
    }
    report.candidates = candidates.len();

    // Semantic dedup of the proposals just recorded against the rules that are effective right now.
    // It runs once, after the record and before any cursor moves, and it never approves anything: the
    // verdicts are appended to the candidate log and folded there. A failure is reported and changes
    // no cursor - the proposals stay pending with no verdict.
    report.dedup_code = classify_candidates(
        &candidates_root,
        &scope_id,
        workspace_id,
        &model_id,
        &source_revision,
        &candidates,
        dedup,
        deadline,
    )
    .await;

    for input in &collected {
        if let Err(refusal) = advance_prompts(
            &sidecar,
            &scope_id,
            &input.page,
            control.generation,
            &model_id,
            &source_revision,
        )
        .await
        {
            let report = refusal.into_report(report);
            return frozen
                .release(
                    &sidecar,
                    &answers_root,
                    &scope_id,
                    workspace_id,
                    control.generation,
                    report,
                )
                .await;
        }
        report.sessions_scanned += 1;
        if let Some(shard) = &input.answers {
            if let Err(refusal) = advance_answers(
                &answers_root,
                &scope_id,
                workspace_id,
                &input.page.session_id,
                shard,
            )
            .await
            {
                let report = refusal.into_report(report);
                return frozen
                    .release(
                        &sidecar,
                        &answers_root,
                        &scope_id,
                        workspace_id,
                        control.generation,
                        report,
                    )
                    .await;
            }
        }
        report.sessions_settled += 1;
        // The acceptance cleared this Session's bounds itself, so a later failure in this loop has
        // nothing to give back for it - and must not write a second time for a state already gone.
        frozen.accepted(&input.page.session_id);
    }

    report.code = if report.candidates == 0 {
        SCAN_NO_CANDIDATES_CODE.to_owned()
    } else {
        SCAN_GENERATED_CODE.to_owned()
    };
    // A pass can now answer while leaving a Session pending, and that Session may still hold a bound
    // it froze: give it back before the pass answers, so the next pass reads the same shard instead
    // of finding it pinned. For a pass whose every frozen Session settled this releases nothing -
    // each acceptance already cleared its own bound, and the store answers `NotFrozen` for the
    // scope's prompt cursors - so it costs one read and writes nothing.
    frozen
        .release(
            &sidecar,
            &answers_root,
            &scope_id,
            workspace_id,
            control.generation,
            report,
        )
        .await
}

/// Reads the control record of one already-admitted scope.
async fn control_facts(paths: &PathManager, scope_id: &str) -> Option<ControlFacts> {
    let record = WorkspaceIntelligenceStore::new(
        paths.workspace_intelligence_control_dir(),
        vec![CONTROL_SCHEMA_VERSION],
    )
    .read(scope_id)
    .await
    .ok()
    .flatten()?;
    Some(ControlFacts {
        generation: record.control_generation,
        model_reference: record.model_ref.as_deref().and_then(WorkspaceModelRef::parse),
    })
}

/// Whether the control the pass was admitted under moved while the model was working.
///
/// It compares the two facts the pass froze against - the control generation and the model
/// reference - and re-derives the tier, which is the one place the enable switch and the policy are
/// projected into the state this pass is allowed to learn for. A record that can no longer be read
/// or a tier that can no longer be observed counts as a change: this pass never settles input
/// against a control it cannot re-verify.
async fn control_moved(
    paths: &PathManager,
    workspace_id: &str,
    scope_id: &str,
    admitted: &ControlFacts,
) -> bool {
    let current = control_facts(paths, scope_id).await;
    if current.as_ref() != Some(admitted) {
        return true;
    }
    !matches!(
        observe_local_tier(paths, workspace_id).await,
        Ok(WorkspaceIntelligenceTier::Intelligent)
    )
}

/// Resolves one explicit reference, or refuses.
///
/// A unit-test binary has no configuration service, so a test build may state the resolution per
/// user-data root - the same seam the host's rules stage reads. Nothing else is injected: the
/// production path reads the library and refuses when the reference no longer names exactly one
/// enabled model.
async fn resolve_model(
    paths: &PathManager,
    host: &WorkspaceIntelligenceHost,
    reference: &WorkspaceModelRef,
) -> Result<(), RulesModelRefusal> {
    let _ = paths;
    let _ = host;
    #[cfg(test)]
    {
        if let Some(hint) = host.rules_model_resolution_for_tests() {
            return match hint {
                WorkspaceModelResolution::Resolved => Ok(()),
                WorkspaceModelResolution::Unresolvable => {
                    Err(RulesModelRefusal::ReferenceUnresolvable)
                }
            };
        }
    }
    resolve_rules_model_reference(reference).await
}

/// The workspace root this host's persisted catalogue records for one eligible local workspace.
async fn workspace_root_of(paths: &PathManager, workspace_id: &str) -> Option<PathBuf> {
    let catalog = read_persisted_catalog(paths).await.ok()?;
    catalog
        .workspace(workspace_id)
        .map(|workspace| PathBuf::from(workspace.root()))
}

/// Lists one Session root's attributable Sessions, off the async worker.
async fn list_sessions(sessions_root: PathBuf) -> Result<SessionScopeFacts, ()> {
    match tokio::task::spawn_blocking(move || read_session_scope_facts(&sessions_root)).await {
        Ok(Ok(facts)) => Ok(facts),
        Ok(Err(_)) => Err(()),
        Err(_) => Err(()),
    }
}

/// Copies the folded admission counters onto the report.
///
/// Called after every page, so the fields are already true when a later Session's fatal refusal
/// returns from inside the collection loop. An overlong item is excluded whole by its own layer and
/// already counted in [`ScanReport::prompts_excluded`], so it is not a rejection here - counting it
/// in both places would make one refused turn look like two.
fn materialize_admission(report: &mut ScanReport, admission: &RulesInputCounters) {
    report.prompts_rejected = admission.rejected - admission.rejected_overlong_item;
    report.admitted_unattested = admission.admitted_unattested;
    report.rejection_counts = rejection_counts_of(admission);
}

/// The answer of a pass that assembled no batch at all.
///
/// The order is the one a user can act on, and each step exists because a surface that showed only
/// "no input" for it would be answering a question the pass never asked:
///
/// 1. a Session this pass left pending for a reason of its own names that reason (`answer_not_
///    projectable`, `session_source_inconsistent`, `source_unreadable`, ...);
/// 2. input that was read and admitted but could not be taken is a **deferral** -
///    [`SCAN_DEFERRED_CODE`] - never a refusal: the material is learnable and this pass ran out of
///    room, and calling it "nothing to learn from" would point a user at the wrong fix;
/// 3. a pass whose pages held no admitted item at all, because the gates refused every turn or the
///    per-item bound excluded it whole, is [`SCAN_NO_LEARNABLE_INPUT_CODE`]: that is a fact about the
///    input;
/// 4. a pass that read nothing and still left Sessions unread or pending is a deferral too;
/// 5. only a pass that read nothing and left nothing behind is [`SCAN_NO_INPUT_CODE`].
fn empty_pass_code(
    unprojectable: Option<&str>,
    deferred_items: usize,
    report: &ScanReport,
) -> String {
    if let Some(code) = unprojectable {
        return code.to_owned();
    }
    if deferred_items > 0 {
        return SCAN_DEFERRED_CODE.to_owned();
    }
    if report.prompts_rejected > 0 || report.sessions_read > 0 {
        return SCAN_NO_LEARNABLE_INPUT_CODE.to_owned();
    }
    if report.sessions_pending > 0 {
        return SCAN_DEFERRED_CODE.to_owned();
    }
    SCAN_NO_INPUT_CODE.to_owned()
}

/// Sessions a pass that ends without a generation leaves behind.
///
/// Every Session that is neither caught up, idle nor settled on its own is still pending: a
/// caught-up one has nothing to settle, an idle one never had, and an interval that was read whole
/// and refused whole settled through its own acceptance before this point.
fn unsettled_sessions(report: &ScanReport, caught_up: usize) -> usize {
    report
        .sessions_listed
        .saturating_sub(caught_up + report.sessions_without_turns + report.sessions_settled)
}

/// The report's rejection rows: one per non-zero reason, in the declared code order.
///
/// The order comes from [`TURN_LEVEL_REJECTION_REASONS`] rather than from the order the pass
/// happened to see a reason, so the same input always renders the same list. `overlong_item` is
/// deliberately absent - it is a terminal exclusion of its own layer, reported as
/// [`ScanReport::prompts_excluded`] - and every other turn-level reason is included exactly when it
/// was answered at least once.
fn rejection_counts_of(counters: &RulesInputCounters) -> Vec<RulesRejectionCount> {
    TURN_LEVEL_REJECTION_REASONS
        .iter()
        .filter(|reason| **reason != RulesInputRejectionReason::OverlongItem)
        .filter_map(|reason| {
            let count = counters.count_of(*reason);
            (count > 0).then_some(RulesRejectionCount {
                code: reason.code(),
                count,
            })
        })
        .collect()
}

/// The learning bounds this pass admits items under.
fn learning_bounds() -> RulesLearningBounds {
    RulesLearningBounds {
        max_items: MAX_PASS_ITEMS,
        max_total_bytes: MAX_PASS_TOTAL_BYTES,
        max_item_bytes: MAX_PASS_ITEM_BYTES,
    }
}

/// The pager bounds one Session's interval is frozen and read under.
fn cursor_bounds(max_items: usize, max_total_bytes: usize) -> RulesCursorBounds {
    RulesCursorBounds {
        max_sessions: MAX_PASS_SESSIONS,
        max_items,
        max_total_bytes,
        max_item_bytes: MAX_PASS_ITEM_BYTES,
    }
}

/// The read bounds one Session's interval is read under: the page's own plus the IO ceiling.
fn interval_bounds(bounds: &RulesCursorBounds) -> SessionIntervalBounds {
    SessionIntervalBounds {
        max_items: bounds.max_items,
        max_total_bytes: bounds.max_total_bytes,
        max_item_bytes: bounds.max_item_bytes,
        max_raw_turns: MAX_PASS_RAW_TURNS,
    }
}

/// A bound far enough ahead that the walk stops on its own budget, a gap or its IO ceiling.
///
/// It is a probe, not a claim: the freeze over the turns it returned is what names a bound, and no
/// caller states a bound that is taken from here.
fn probe_upper() -> RulesCursorPoint {
    RulesCursorPoint {
        turn_index: usize::MAX,
        turn_id: String::new(),
        message_id: String::new(),
        revision: String::new(),
    }
}

/// The immutable identity of one Session this pass reads under.
fn provenance_of(workspace_id: &str, session_id: &str) -> RulesSessionProvenance {
    RulesSessionProvenance {
        workspace_id: workspace_id.to_owned(),
        session_id: session_id.to_owned(),
        // The listing attributed this Session to this workspace before it was named here, and the
        // records read under it are re-verified by the projection.
        session_scope_matches: true,
        session_kind: SessionKind::Standard,
        has_parent_relationship: false,
    }
}

/// What one Session contributed to a pass.
enum Collected {
    /// Its interval was read, and these items are part of this pass's batch.
    Input(SessionInput),
    /// Its interval was read whole and holds nothing this build will ever learn from.
    ///
    /// It is terminal, not pending: no model, no budget and no later pass can turn those refusals
    /// into learning material, so it settles on its own.
    Refused(RefusedSession),
    /// It has something left this pass could not take, with the page it read before it stopped.
    ///
    /// The page is carried even though nothing of it is generated: a deferral is not a reason to
    /// lose what the read answered about the turns it did look at. `None` means the read stopped
    /// before it produced a page at all - its first selected turn is a hole, or a stored bound it
    /// has to be rebased from.
    Pending(Option<RulesPagedBatch>),
    /// Every turn it stores is already settled: it is caught up, not deferred.
    Settled,
    /// Its own storage holds no turn record at all.
    NoTurn,
}

/// Whether a Session has nothing left to read.
///
/// It is the "caught up" answer: nothing is stored after the settled position and the probe proved
/// it - no record it could not read, no bound that cut the read short. A read that deferred, hit its
/// own IO ceiling or could not prove a record is not this: it still holds something this pass could
/// not take, so its Session stays pending.
///
/// The position right after a settled one answering "a hole" is the same answer here, because that
/// position is neither stored nor named by the Session's catalog: it is the end of what this
/// Session holds, not a stall the next pass could get past. A position the catalog does name and no
/// file holds is the opposite case and answers it as an unreadable record instead.
fn is_drained(probe: &SessionIntervalRead, settled: Option<&RulesCursorPoint>) -> bool {
    if probe.deferred || probe.raw_limit_reached || !probe.unreadable.is_empty() {
        return false;
    }
    match settled {
        None => probe.turns.is_empty() && probe.gap.is_none(),
        Some(point) => !probe
            .turns
            .iter()
            .any(|turn| turn.turn_index > point.turn_index),
    }
}

/// Collects one Session: freeze the bound, read the interval, freeze the answer shard.
///
/// [`Collected::Pending`] means this Session has nothing pending that this pass may take;
/// [`Collected::NoTurn`] says its storage holds no turn at all, which is the difference between an
/// idle Session and one whose source is broken; `Err` means the pass must stop, because a store or a
/// read refused in a way that is not a deferral.
#[allow(clippy::too_many_arguments)]
async fn collect_session(
    sessions_root: &Path,
    sidecar: &RulesSidecarStore,
    answers_root: &Path,
    scope_id: &str,
    workspace_id: &str,
    session_id: &str,
    bounds: &RulesCursorBounds,
    learning: &RulesLearningBounds,
    control_generation: u64,
    remaining_bytes: usize,
    frozen: &mut FreezeLedger,
) -> Result<Collected, SessionRefusal> {
    let session = provenance_of(workspace_id, session_id);
    let snapshot = sidecar
        .read(scope_id)
        .await
        .map_err(|error| SessionRefusal::stored(error.code()))?;
    let cursors: Option<RulesSessionCursors> = snapshot
        .as_ref()
        .and_then(|snapshot| snapshot.sessions.get(session_id))
        .cloned();
    if cursors.as_ref().is_some_and(|cursors| cursors.unverifiable.is_some()) {
        // A Session this host recorded as unverifiable is never continued by a pass; rebasing it is
        // the cursor owner's operation, not a generation's.
        return Ok(Collected::Pending(None));
    }
    let settled = cursors.as_ref().and_then(|cursors| cursors.settled.clone());

    // Freeze first. A bound an earlier pass left behind is reclaimed verbatim, so a failed pass can
    // never shift the interval under a retry; a bound this pass freezes, or reclaims, is its own to
    // give back if the pass ends without accepting anything.
    let upper = match cursors.as_ref().and_then(|cursors| cursors.frozen.clone()) {
        Some(frozen_bound) => {
            frozen.froze_prompts();
            frozen_bound
        }
        None => {
            let probe = read_interval(
                sessions_root,
                session_id,
                &session,
                settled.as_ref(),
                &probe_upper(),
                &interval_bounds(bounds),
            )
            .await?;
            if let Some(identity) = probe.unreadable.first() {
                record_unreadable(
                    sidecar,
                    scope_id,
                    control_generation,
                    session_id,
                    identity,
                )
                .await;
                // A record this build could not prove is a fault of this one Session: it is isolated,
                // diagnosed and left unsettled, and the Sessions beside it are still read.
                return Err(SessionRefusal::isolated_source(SCAN_SOURCE_UNREADABLE_CODE));
            }
            let Some(upper) = freeze_upper_bound(&probe.turns, settled.as_ref(), bounds) else {
                // Three facts leave nothing to freeze, and they are not the same answer: a Session
                // that stores no turn is idle, one whose every stored turn is already settled is
                // caught up, and one whose very next turn is a hole (or whose read was cut) is
                // deferred.
                return Ok(if probe.stores_no_turn {
                    Collected::NoTurn
                } else if is_drained(&probe, settled.as_ref()) {
                    Collected::Settled
                } else {
                    Collected::Pending(None)
                });
            };
            freeze_store(
                sidecar,
                scope_id,
                control_generation,
                session_id,
                settled.as_ref(),
                &upper,
            )
            .await?;
            frozen.froze_prompts();
            upper
        }
    };

    let read = read_interval(
        sessions_root,
        session_id,
        &session,
        settled.as_ref(),
        &upper,
        &interval_bounds(bounds),
    )
    .await?;
    if read.stores_no_turn {
        return Ok(Collected::NoTurn);
    }
    // A bound that no longer names a forward interval of this Session's own records is a fault of the
    // cursor state, not a corruption of one record: it ends the pass like any other storage fault.
    let page = paged_interval(&read, &session, settled.as_ref(), &upper, bounds)
        .map_err(|refusal| SessionRefusal::pass(refusal.code()))?;
    if let Some(failure) = interval_failure(&read, &page) {
        return match failure {
            RulesScanFailure::SourceUnreadable { identity } => {
                record_unreadable(
                    sidecar,
                    scope_id,
                    control_generation,
                    session_id,
                    &identity,
                )
                .await;
                // The interval stays exactly where it was and nothing past the record is read: the
                // Session is isolated, and the Sessions beside it are still read.
                Err(SessionRefusal::isolated_source_with_page(
                    SCAN_SOURCE_UNREADABLE_CODE,
                    page,
                ))
            }
            // A bound deferred this interval: it stays pending for a later pass, nothing is settled
            // for it, and the page it did read is still reported.
            RulesScanFailure::BudgetDeferred => Ok(Collected::Pending(Some(page))),
            RulesScanFailure::Timeout => Err(SessionRefusal::pass(GENERATOR_TIMEOUT_CODE)),
            RulesScanFailure::Cancelled => Err(SessionRefusal::pass(GENERATOR_CANCELLED_CODE)),
            RulesScanFailure::ServiceFailure | RulesScanFailure::ValidationFailed => {
                Err(SessionRefusal::pass(GENERATOR_PROVIDER_CODE))
            }
            // The page and the read disagree about the same interval, so this Session's own read is
            // not trustworthy: it stays pending and unsettled, and the pass carries on.
            RulesScanFailure::SourceSnapshotStale => Ok(Collected::Pending(Some(page))),
            RulesScanFailure::SingleBadInput { .. } => Err(
                SessionRefusal::isolated_source_with_page(SCAN_SOURCE_UNREADABLE_CODE, page),
            ),
        };
    }
    if !page.reached_upper {
        // The walk stopped short of its bound - in front of a hole, or because the read was cut - so
        // nothing of it may settle; the page travels with the deferral so the pass still reports it.
        return Ok(Collected::Pending(Some(page)));
    }

    // The answer half of the same Session, frozen before anything is generated from it. The store
    // reports the bound a frozen shard was read under, so a reclaimed pass sees the identical page.
    let mut answers = None;
    let mut answer_items = Vec::new();
    let mut answer_count = 0usize;
    let mut answer_excluded = 0usize;
    let answer_slots = bounds.max_items.saturating_sub(page.items.len());
    if answer_slots > 0 && remaining_bytes >= MAX_ITEM_SEND_BYTES {
        let shard = read_answer_shard(
            answers_root,
            scope_id,
            workspace_id,
            session_id,
            None,
            answer_slots,
            remaining_bytes,
        )
        .await
        .map_err(|error| SessionRefusal::stored(error.code()))?;
        if !shard.answers.is_empty() || !shard.oversize.is_empty() {
            freeze_answers(answers_root, scope_id, workspace_id, session_id, &shard).await?;
            frozen.froze_answers(session_id);
            let projected = project_answer_page(workspace_id, session_id, &shard, learning);
            if projected.refused > 0 {
                // The store handed an answer over that the projection will not turn into an item,
                // so this Session's interval can never be learned by this build. Accepting the
                // shard would mark that answer accepted and settle it for good - never learned and
                // never reported - so this Session stays pending instead: the pass counts it and
                // carries on with the rest, and the ledger gives the bound it just froze back when
                // the pass ends, so nothing is settled and the next pass reads the same shard.
                return Err(SessionRefusal::unprojectable_answer(page));
            }
            answer_count = projected.items.len();
            answer_items = projected.items;
            // Records the store classifies as unsendable at any bound are excluded whole: they stay
            // in the store, they never enter the batch, and they do not stall their Session. The
            // acceptance below settles the shard with exactly these ids on its exclusion side.
            answer_excluded = shard.oversize.len();
            answers = Some(shard);
        }
    }

    let mut items: Vec<RulesInputItem> = page.items.clone();
    items.extend(answer_items);
    if items.is_empty() && settles_without_generation(&page) {
        // The interval was read whole, every turn inside it was refused by a deterministic fact of
        // its own record, and this Session contributed no answer item either. No model, no budget
        // and no later pass can turn that into learning material, so it settles on its own instead
        // of being re-read for ever. A page that stopped - a hole, a record the source could not
        // prove, a bound this pass could not take - is never this and stays pending above.
        return Ok(Collected::Refused(RefusedSession {
            page,
            answers,
            answer_excluded,
        }));
    }
    Ok(Collected::Input(SessionInput {
        page,
        answers,
        items,
        answer_items: answer_count,
        answer_excluded,
    }))
}

/// Reads one bounded interval of one Session, off the async worker.
async fn read_interval(
    sessions_root: &Path,
    session_id: &str,
    session: &RulesSessionProvenance,
    settled: Option<&RulesCursorPoint>,
    upper: &RulesCursorPoint,
    bounds: &SessionIntervalBounds,
) -> Result<SessionIntervalRead, SessionRefusal> {
    let root = sessions_root.to_path_buf();
    let session_id = session_id.to_owned();
    let session = session.clone();
    let settled = settled.cloned();
    let upper = upper.clone();
    let bounds = *bounds;
    match tokio::task::spawn_blocking(move || {
        read_session_interval(
            &root,
            &session_id,
            &session,
            settled.as_ref(),
            &upper,
            &bounds,
        )
    })
    .await
    {
        Ok(Ok(read)) => Ok(read),
        Ok(Err(error)) => Err(match error {
            // A Session that cannot be attributed, or whose own turn storage cannot be enumerated, is
            // a fault of that one Session, not of the scope: the pass names it, leaves it unsettled
            // and carries on, because the Sessions behind it are unaffected and a whole-workspace
            // `no_input` would be a false answer.
            SourceReadError::SessionUnattributable | SourceReadError::SessionSourceInconsistent => {
                SessionRefusal::isolated_source(error.as_str())
            }
            other => SessionRefusal::pass(other.as_str()),
        }),
        Err(_) => Err(SessionRefusal::pass(SCAN_SESSION_LIST_FAILED_CODE)),
    }
}

/// Freezes one Session's prompt bound through the sidecar store.
async fn freeze_store(
    sidecar: &RulesSidecarStore,
    scope_id: &str,
    control_generation: u64,
    session_id: &str,
    settled: Option<&RulesCursorPoint>,
    upper: &RulesCursorPoint,
) -> Result<(), SessionRefusal> {
    let revision = current_revision(sidecar, scope_id).await?;
    let bound = RulesFrozenBound {
        session_id: session_id.to_owned(),
        settled: settled.cloned(),
        upper: upper.clone(),
    };
    match sidecar
        .freeze_upper_bound(scope_id, &expectation(revision, control_generation), &bound)
        .await
    {
        Ok(RulesSidecarOutcome::Applied { .. })
        | Ok(RulesSidecarOutcome::Replayed { .. }) => Ok(()),
        Ok(RulesSidecarOutcome::Rejected(refusal)) => {
            Err(SessionRefusal::stored(refusal.code()))
        }
        Ok(RulesSidecarOutcome::Conflict { .. }) => Err(SessionRefusal::stored("conflict")),
        Ok(RulesSidecarOutcome::Unverifiable { .. }) => {
            Err(SessionRefusal::stored("session_unverifiable"))
        }
        Err(error) => Err(SessionRefusal::stored(error.code())),
    }
}

/// Freezes one Session's answer shard through the answer store.
async fn freeze_answers(
    answers_root: &Path,
    scope_id: &str,
    workspace_id: &str,
    session_id: &str,
    shard: &AnswerShard,
) -> Result<(), SessionRefusal> {
    match freeze_answer_upper(answers_root, scope_id, workspace_id, session_id, None, shard).await {
        Ok(AnswersOutcome::Applied { .. }) | Ok(AnswersOutcome::Replayed { .. }) => Ok(()),
        Ok(AnswersOutcome::Rejected(refusal)) => Err(SessionRefusal::stored(refusal.code())),
        Ok(AnswersOutcome::Recorded { .. }) => {
            Err(SessionRefusal::stored("unexpected_store_outcome"))
        }
        Err(error) => Err(SessionRefusal::stored(error.code())),
    }
}

/// The sidecar revision one write is fenced with.
async fn current_revision(
    sidecar: &RulesSidecarStore,
    scope_id: &str,
) -> Result<Option<u64>, SessionRefusal> {
    match sidecar.read(scope_id).await {
        Ok(snapshot) => Ok(snapshot.map(|snapshot| snapshot.file_revision)),
        Err(error) => Err(SessionRefusal::stored(error.code())),
    }
}

/// The compare-and-set token one write is fenced with.
fn expectation(file_revision: Option<u64>, control_generation: u64) -> RulesSidecarExpectation {
    RulesSidecarExpectation {
        file_revision,
        control_generation,
    }
}

/// Records one attempt on an input the source could not prove, up to the pass's own ceiling.
///
/// It is the only skip bookkeeping this pass performs: a record this build could not read is not a
/// confirmed bad input, so the interval stays pending and nothing is ever jumped over. The ceiling
/// bounds how many times this pass adds to that count for one identity.
async fn record_unreadable(
    sidecar: &RulesSidecarStore,
    scope_id: &str,
    control_generation: u64,
    session_id: &str,
    identity: &RulesItemIdentity,
) {
    let Ok(snapshot) = sidecar.read(scope_id).await else {
        return;
    };
    let recorded = snapshot
        .as_ref()
        .and_then(|snapshot| snapshot.bad_inputs.get(identity));
    if should_skip_bad_input(recorded, MAX_PASS_BAD_INPUT_ATTEMPTS) {
        return;
    }
    let revision = snapshot.map(|snapshot| snapshot.file_revision);
    let _ = record_bad_input(
        sidecar,
        scope_id,
        &expectation(revision, control_generation),
        session_id,
        identity,
        SCAN_SOURCE_UNREADABLE_CODE,
    )
    .await;
}

/// Accepts one prompt page: its span, its admitted identities and its own exclusions.
///
/// The candidates travel nowhere near this acceptance any more: they live in the scope's own
/// candidate document, so this call names no rule and only advances the cursor the page covered.
async fn advance_prompts(
    sidecar: &RulesSidecarStore,
    scope_id: &str,
    page: &RulesPagedBatch,
    control_generation: u64,
    model_id: &str,
    source_revision: &str,
) -> Result<(), SessionRefusal> {
    let revision = current_revision(sidecar, scope_id).await?;
    let acceptance = RulesBatchAcceptance {
        session_id: page.session_id.clone(),
        settled: page.settled.clone(),
        upper: page.upper.clone(),
        items: page.admitted.clone(),
        candidates: Vec::new(),
        excluded_overlong: page.excluded_overlong.clone(),
        // This pass skips no input: a skip would have to jump a position the page could not read.
        skipped_bad_inputs: Vec::new(),
        control_generation,
        model_id: model_id.to_owned(),
        source_revision: source_revision.to_owned(),
    };
    match accept_scan_batch(
        sidecar,
        scope_id,
        &expectation(revision, control_generation),
        page,
        &acceptance,
    )
    .await
    {
        RulesAcceptOutcome::Applied { .. } | RulesAcceptOutcome::Replayed { .. } => Ok(()),
        RulesAcceptOutcome::Conflict { .. } => Err(SessionRefusal::stored("conflict")),
        RulesAcceptOutcome::Unverifiable { .. } => {
            Err(SessionRefusal::stored("session_unverifiable"))
        }
        RulesAcceptOutcome::Refused(code) => Err(SessionRefusal::stored(code)),
    }
}

/// Accepts one frozen answer shard: the span it covers, with its own split.
async fn advance_answers(
    answers_root: &Path,
    scope_id: &str,
    workspace_id: &str,
    session_id: &str,
    shard: &AnswerShard,
) -> Result<(), SessionRefusal> {
    let accepted: Vec<String> = shard
        .answers
        .iter()
        .map(|answer| answer.record.answer_id.clone())
        .collect();
    let excluded: Vec<String> = shard
        .oversize
        .iter()
        .map(|answer| answer.record.answer_id.clone())
        .collect();
    match accept_answer_batch(
        answers_root,
        scope_id,
        workspace_id,
        session_id,
        shard,
        &accepted,
        &excluded,
    )
    .await
    {
        Ok(AnswersOutcome::Applied { .. }) | Ok(AnswersOutcome::Replayed { .. }) => Ok(()),
        Ok(AnswersOutcome::Rejected(refusal)) => Err(SessionRefusal::stored(refusal.code())),
        Ok(AnswersOutcome::Recorded { .. }) => {
            Err(SessionRefusal::stored("unexpected_store_outcome"))
        }
        Err(error) => Err(SessionRefusal::stored(error.code())),
    }
}

/// One validated rule as the pending proposal the candidate store holds.
///
/// The candidate id is a content digest of the statement and the identities it cites, so
/// re-delivering one generation is one candidate rather than two, and a changed statement is a
/// different candidate rather than a silent replacement.
fn pending_candidate(
    rule: &ValidatedRule,
    provenance: Vec<CandidateProvenance>,
) -> PendingCandidate {
    PendingCandidate::content_addressed(
        rule.rule.clone(),
        provenance,
        rule.conflict_target_ids.clone(),
    )
}

/// Records one generation's candidates as pending proposals of this scope.
///
/// The write is one call for the whole batch, so a partially recorded batch cannot exist. A store
/// that refuses is reported with its own code and settles nothing: no rule is stored and no cursor
/// moves.
async fn record_candidates(
    candidates_root: &Path,
    scope_id: &str,
    workspace_id: &str,
    control_generation: u64,
    model_id: &str,
    source_revision: &str,
    candidates: &[PendingCandidate],
) -> Result<(), SessionRefusal> {
    match record_pending_candidates(
        candidates_root,
        scope_id,
        workspace_id,
        control_generation,
        model_id,
        source_revision,
        candidates,
    )
    .await
    {
        Ok(CandidatesOutcome::Applied { .. }) | Ok(CandidatesOutcome::Replayed { .. }) => Ok(()),
        Ok(CandidatesOutcome::Rejected(refusal)) => Err(SessionRefusal::stored(refusal.code())),
        Err(error) => Err(SessionRefusal::stored(error.code())),
    }
}

/// Classifies the proposals just recorded against the rules that are effective right now.
///
/// One classification, one model, one verdict per proposal: the request carries the proposals' own
/// ids and statements and the effective rules' ids and statements, and nothing else - a pending
/// proposal a human has not decided is not context. The verdicts are appended to the candidate log
/// and change no candidate's state: a proposal that restates an effective rule is reported as retired
/// by the fold, and an approved rule is never removed by a verdict at all.
///
/// `None` means every proposal was classified. `Some(code)` names why the classification could not
/// be performed: nothing is appended, every proposal stays pending, and no cursor moves because of
/// it. A classification is a refinement of a recorded proposal, never a precondition for settling
/// the input it came from.
///
/// The one model call is bounded by `deadline`; a classifier that never answers is reported as its
/// own timeout and left behind rather than waited for, so one hung provider cannot hold the pass,
/// its fence or any other scope's scan.
async fn classify_candidates(
    candidates_root: &Path,
    scope_id: &str,
    workspace_id: &str,
    model_id: &str,
    source_revision: &str,
    candidates: &[PendingCandidate],
    dedup: &dyn RulesSemanticDedup,
    deadline: std::time::Duration,
) -> Option<String> {
    if candidates.is_empty() {
        return None;
    }
    let effective = match read_effective_set(candidates_root, scope_id, workspace_id).await {
        Ok(set) => set.effective,
        Err(error) => return Some(error.code().to_owned()),
    };
    let request = DedupRequest {
        model_id: model_id.to_owned(),
        candidates: candidates
            .iter()
            .map(|candidate| DedupRule {
                candidate_id: candidate.candidate_id.clone(),
                rule_text: candidate.rule_text.clone(),
            })
            .collect(),
        effective: effective
            .into_iter()
            .map(|rule| DedupRule {
                candidate_id: rule.candidate_id,
                rule_text: rule.rule_text,
            })
            .collect(),
    };
    // The classification is a bounded step like the generation, and for the same reason: it is a
    // model call, this pass holds its own scope's exclusive registration while it runs, and a
    // classifier that never answers would pin this scope's own scan, reset and settings writes at
    // `scope_busy` for the life of the process. On elapse the verdicts are abandoned and reported;
    // the proposals stay pending
    // with no verdict and the pass settles the input it generated from, because a classification is
    // a refinement of a recorded proposal, never a precondition for settling it.
    let verdicts = match tokio::time::timeout(deadline, dedup.classify(request)).await {
        Ok(Ok(verdicts)) => verdicts,
        Ok(Err(error)) => return Some(error.code().to_owned()),
        Err(_) => return Some(DedupError::Timeout.code().to_owned()),
    };
    // A verdict about a proposal this pass did not record is a claim about a rule nobody proposed
    // here, so the whole classification is refused rather than partly applied.
    let proposed: Vec<&str> = candidates
        .iter()
        .map(|candidate| candidate.candidate_id.as_str())
        .collect();
    if verdicts
        .increments
        .iter()
        .any(|increment| !proposed.contains(&increment.candidate_id.as_str()))
    {
        return Some(GENERATOR_UNUSABLE_CODE.to_owned());
    }
    match record_dedup_increments(
        candidates_root,
        scope_id,
        workspace_id,
        model_id,
        source_revision,
        &verdicts.increments,
    )
    .await
    {
        Ok(CandidatesOutcome::Applied { .. }) | Ok(CandidatesOutcome::Replayed { .. }) => None,
        Ok(CandidatesOutcome::Rejected(refusal)) => Some(refusal.code().to_owned()),
        Err(error) => Some(error.code().to_owned()),
    }
}

/// The batch's own fingerprint: a digest over the ordered item identities, never their text.
fn batch_source_revision(batch: &RulesPromptBatch) -> String {
    let mut hasher = Sha256::new();
    for item in &batch.items {
        hasher.update(item.item_id.as_bytes());
        hasher.update([0u8]);
    }
    hex::encode(hasher.finalize())
}

/// The fingerprint a refusal acceptance is filed under: a digest over the interval it settled.
///
/// It carries no candidate and no text - the acceptance it belongs to names no rule - so it is
/// derived from the Session, the bound the page covered and the identities the page excluded whole.
/// Two passes that read the same interval file the same revision, and the shape stays the digest the
/// batch revision uses.
fn refusal_source_revision(page: &RulesPagedBatch) -> String {
    let mut hasher = Sha256::new();
    hasher.update(page.session_id.as_bytes());
    hasher.update([0u8]);
    hasher.update(page.upper.turn_index.to_string().as_bytes());
    hasher.update([0u8]);
    hasher.update(page.upper.message_id.as_bytes());
    hasher.update([0u8]);
    for identity in &page.excluded_overlong {
        hasher.update(identity.message_id.as_bytes());
        hasher.update([0u8]);
    }
    hex::encode(hasher.finalize())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A report that read what the arguments state and counted nothing else.
    fn report_with(rejected: usize, read: usize, pending: usize) -> ScanReport {
        let mut report = ScanReport::refused(SCAN_NO_INPUT_CODE);
        report.prompts_rejected = rejected;
        report.sessions_read = read;
        report.sessions_pending = pending;
        report
    }

    /// Blocks the regression where a page that admitted input and could not be taken is reported as
    /// a scope with nothing to learn from: the Session was read, only its items were deferred.
    #[test]
    fn a_deferred_page_with_admitted_items_is_reported_as_deferred() {
        assert_eq!(
            empty_pass_code(None, 3, &report_with(0, 1, 1)),
            SCAN_DEFERRED_CODE,
            "input was read and admitted, so this pass deferred it instead of refusing it"
        );
    }

    /// The order of the answer, one case per step: a user's next action differs for every one.
    #[test]
    fn the_empty_pass_answer_names_the_fact_a_user_can_act_on() {
        assert_eq!(
            empty_pass_code(
                Some(SCAN_ANSWER_UNPROJECTABLE_CODE),
                2,
                &report_with(4, 2, 1)
            ),
            SCAN_ANSWER_UNPROJECTABLE_CODE,
            "a Session left pending for its own reason names that reason"
        );
        assert_eq!(
            empty_pass_code(None, 1, &report_with(4, 1, 1)),
            SCAN_DEFERRED_CODE,
            "admitted input this pass could not take is a deferral even beside refused turns"
        );
        assert_eq!(
            empty_pass_code(None, 0, &report_with(4, 1, 0)),
            SCAN_NO_LEARNABLE_INPUT_CODE,
            "a page read and refused whole is a fact about the input"
        );
        assert_eq!(
            empty_pass_code(None, 0, &report_with(0, 1, 0)),
            SCAN_NO_LEARNABLE_INPUT_CODE,
            "an item excluded whole for its own length is the same answer"
        );
        assert_eq!(
            empty_pass_code(None, 0, &report_with(0, 0, 2)),
            SCAN_DEFERRED_CODE,
            "nothing read and something left behind is a deferral"
        );
        assert_eq!(
            empty_pass_code(None, 0, &report_with(0, 0, 0)),
            SCAN_NO_INPUT_CODE,
            "nothing read and nothing left behind is an idle scope"
        );
    }
}
