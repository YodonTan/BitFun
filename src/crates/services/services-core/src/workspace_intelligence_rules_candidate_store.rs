//! Durable independent store of rule candidates for workspace intelligence.
//!
//! This module owns exactly one document per caller-provided opaque scope, under a
//! caller-injected root, and nothing else: it reads no session, resolves no model, decides no
//! eligibility, starts no scan and generates no rule. It is a *candidate* store, so the one
//! question it answers is what a generation proposed and what a human decided about it.
//!
//! # Why it is its own file space
//!
//! The rules-learning sidecar owns the scan cursors and the settled accounting of the pushed v1
//! document. Its shape is a shipped compatibility contract, so candidates - which carry
//! provenance that can cite a prompt *or* an answer, and which are decided by a human later - live
//! in their own directory and their own document. Nothing here reads, rewrites or extends the v1
//! document, and nothing there reads this one.
//!
//! # What one record holds
//!
//! - the content-addressed `candidate_id`, the model's derived `rule_text`, and the identities the
//!   candidate cites, each with its own `source_kind` so a prompt identity and an answer identity
//!   stay distinguishable;
//! - the candidate's own aggregate `source_kind` (see [`PendingCandidate::source_kind`]);
//! - its `origin` - [`CandidateOrigin::Ai`] when a model proposed the rule, [`CandidateOrigin::Human`]
//!   when a human typed it. The field is additive: a document written before it existed carries no
//!   `origin` key and reads as `ai`, and an AI candidate is still written without the key, so an
//!   AI-only document keeps exactly the bytes and the shape earlier builds wrote;
//! - the acceptance facts a later approval has to check: `control_generation`, `model_id` and
//!   `source_revision`, all stored and never interpreted here;
//! - `state` - pending, approved or rejected - and the file revision the decision was taken at.
//!
//! # No user text is stored
//!
//! The only text this document holds is [`StoredCandidate::rule_text`], which is derived model
//! output about the user's input, not the input itself. Prompt text, answer text, question text,
//! transcript renderings and Session paths are never written here: an input is represented by an
//! identity only.
//!
//! # Storage contract
//!
//! - The caller injects a host-local root; the opaque scope is only hashed into a file name, so it
//!   can never contribute a separator, a parent segment or a drive prefix. The scope and the
//!   workspace are also stored inside the document and compared on every call, so a renamed, moved
//!   or copied file is refused instead of being read as another scope's record.
//! - Reads never create the root, the document or a lock file.
//! - Every mutation is a read-modify-write under the JSON cross-process OS lock: it reloads the
//!   document, applies the whole change in memory and ends in exactly one strict atomic
//!   replacement. A refusal, a conflict or an error writes nothing, so a rejected call leaves the
//!   stored bytes identical by construction rather than by cleanup.
//! - A document this build cannot verify - unparseable bytes, a field it does not know, another
//!   schema version, another scope or workspace, or a checkpoint that does not match its contents -
//!   is refused and never rewritten, repaired or deleted.
//!
//! # Decisions are final
//!
//! A candidate is recorded pending and is effective only after an approval. Decisions are terminal:
//! approving an approved candidate, or rejecting a rejected one, is an idempotent no-op that writes
//! nothing, while a decision the stored state does not allow - approving a rejected candidate,
//! rejecting an approved one, revoking a proposal - is refused with
//! [`CandidatesRefusal::DecisionConflict`] and zero write. Only a human revoke withdraws an
//! approval: a dedup verdict never does, and it can retire a *proposal* only. Nothing here revives a
//! rejected or revoked candidate, or lets a decision be "moved" to another revision.
//!
//! # Human-written rules
//!
//! [`append_human_rule`] is the one entry that records an effective rule without a model: the text
//! lands [`CandidateState::Approved`] with `origin = `[`CandidateOrigin::Human`], so a rule a human
//! typed needs no classification, no merge and no approval step. It is bounded so that the **front**
//! projection can always carry it: at most [`MAX_HUMAN_RULES`] rules of at most
//! [`MAX_HUMAN_RULE_BYTES`] bytes, totalling at most [`MAX_HUMAN_RULES_BYTES`], which is 8260 bytes
//! of projected section including the head and the per-line markdown - comfortably inside the
//! projection's 16 KiB budget. Exceeding a cap is a refusal, never a silent truncation, and human
//! rules lead the effective set so that budget can only ever drop a model-proposed rule there. An
//! append to an already saturated delivered section has no such room (it omits whole rules and says
//! so); the injection path answers that with a front rebuild, which is where this guarantee holds.
//!
//! A rule a human wrote is immune to the learning path: a dedup verdict can retire a *proposal* that
//! restates it (the human rule stays exactly as it is), an offline merge can only apply a pending
//! proposal so it can never name a human rule, and a rollback skips human candidates explicitly.
//! Only [`decide_candidate`] with [`CandidateDecision::Revoke`] takes one out of force, and that is
//! terminal: the identical text written again is a replay of the revoked candidate, not a new rule.
//!
//! # Retention
//!
//! There is no clear, delete, purge, expiry or garbage-collection path in this module, and no such
//! method may be added. A record is only ever appended or decided; switching a feature off and on
//! again is not an input to this store.

use crate::json_store::{JsonFileStore, JsonFileStoreError};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::{Path, PathBuf};

/// Schema version this build writes and the only one it reads.
pub const RULES_CANDIDATES_SCHEMA_VERSION: u32 = 1;

/// Version of the *record* shape inside the document.
///
/// It is documented rather than persisted per record because the document's own
/// [`RULES_CANDIDATES_SCHEMA_VERSION`] covers the whole shape: a build that changes a record field
/// changes the document version with it. The constant exists so a caller and a test can name the
/// shape they were written against.
pub const CANDIDATE_RECORD_SCHEMA_VERSION: u32 = 1;

/// Version of one semantic-dedup increment record.
///
/// It *is* persisted on every increment, because the log is append-only: an old increment stays
/// readable for as long as the document exists, so each one states the shape it was written in.
pub const DEDUP_INCREMENT_SCHEMA_VERSION: u32 = 1;

/// Directory this store owns under the root a caller injects.
pub const RULES_CANDIDATES_DIRECTORY: &str = "rules-candidates";

/// Longest accepted candidate id in bytes.
pub const MAX_CANDIDATE_ID_BYTES: usize = 512;

/// Longest accepted rule statement in bytes.
pub const MAX_RULE_TEXT_BYTES: usize = 8 * 1024;

/// Most identities one candidate may cite.
pub const MAX_PROVENANCE_ENTRIES: usize = 64;

/// Longest accepted identity field in bytes.
pub const MAX_PROVENANCE_ID_BYTES: usize = 512;

/// Most conflict targets one candidate may name.
pub const MAX_CONFLICT_TARGETS: usize = 64;

/// Longest accepted model id in bytes.
pub const MAX_MODEL_ID_BYTES: usize = 512;

/// Longest accepted source revision in bytes.
pub const MAX_SOURCE_REVISION_BYTES: usize = 512;

/// Most target ids one dedup verdict may name.
pub const MAX_VERDICT_TARGETS: usize = 64;

/// Suffix one rollback record's `merge_id` carries.
///
/// A rollback is not a merge: the suffix is what tells an audit reader - and
/// [`rollback_offline_merge`] itself - that a record records an undo rather than an application.
pub const ROLLBACK_MERGE_SUFFIX: &str = "#rollback";

/// Version of one offline-merge record.
///
/// It *is* persisted on every record, for the same reason a dedup increment states its own: the
/// merge log is append-only, so every record stays readable for as long as the document exists.
pub const OFFLINE_MERGE_SCHEMA_VERSION: u32 = 1;

/// Longest accepted merge id in bytes.
pub const MAX_MERGE_ID_BYTES: usize = 128;

/// Longest accepted proposal reason code in bytes.
pub const MAX_MERGE_REASON_BYTES: usize = 128;

/// Most candidate ids one merge record may carry, applied and proposed together.
pub const MAX_MERGE_ENTRIES: usize = 256;

/// Longest accepted human-written rule statement in bytes.
///
/// It is far below [`MAX_RULE_TEXT_BYTES`] because a human rule reaches the projection directly:
/// nothing classifies, merges or condenses it, so the statement itself must be a size a projected
/// section can always carry.
pub const MAX_HUMAN_RULE_BYTES: usize = 1024;

/// Most human-written rules one scope may hold in force.
pub const MAX_HUMAN_RULES: usize = 16;

/// Total bytes of human-written rule text one scope may hold in force.
///
/// # Why these three numbers
///
/// The projection's section budget is 16 KiB and counts the section text: the `## Workspace rules`
/// head (18 bytes) plus its two separating newlines, then one `- <text>\n` line per rule, so three
/// bytes of markdown overhead per rule. A scope holding the maximum number of maximum-length human
/// rules therefore projects `20 + 8192 + 16 * 3 = 8260` bytes, which leaves 8124 bytes of the
/// budget for model-proposed rules. Exceeding any cap is
/// [`CandidatesRefusal::HumanRuleLimitReached`] or [`CandidatesRefusal::HumanRuleTooLong`], never a
/// silent truncation.
///
/// What the caps guarantee is the **front** projection - the one a first turn and a post-compaction
/// rebuild render - where human rules lead the effective set, so this budget is spent on them first
/// and they can never be the rules the bound drops. They do not, on their own, guarantee that a rule
/// added to a *saturated* delivered section is appended: an append has only the bytes the delivered
/// text left over, so it can omit a rule whole (it reports that as `append_bound_reached`). The
/// injection path answers such an omission by marking the Session for a front rebuild, which is where
/// the ordering guarantee applies again; nothing here relies on the append having room.
pub const MAX_HUMAN_RULES_BYTES: usize = 8 * 1024;

/// What kind of input one identity, or one candidate as a whole, comes from.
///
/// [`Self::Human`] is only ever the *aggregate* kind of a rule a human typed into the workspace: a
/// provenance identity is a prompt or an answer and never a human rule, because a human rule cites
/// no Session input at all. No code path produces a human identity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CandidateSourceKind {
    /// A prompt the human wrote in a Session.
    Prompt,
    /// An answer the human gave to a question.
    Answer,
    /// A rule the human typed in the workspace, resting on no Session input.
    Human,
}

impl CandidateSourceKind {
    /// Stable machine-readable code, safe for logs and diagnostics.
    pub fn code(self) -> &'static str {
        match self {
            Self::Prompt => "prompt",
            Self::Answer => "answer",
            Self::Human => "human",
        }
    }
}

/// Who produced one rule.
///
/// The origin is a stored fact, not a write-time argument a reader re-derives: it decides whether a
/// rule may be retired by a classifier, applied by an offline merge, or undone by a rollback. A
/// document written before this field existed carries no origin, and its rules are [`Self::Ai`] —
/// the historical meaning — so an upgrade never reinterprets a stored rule.
///
/// [`Self::Ai`] is the default *and* the serialization skip: an AI document is written without the
/// field, so its bytes are exactly the shape older builds wrote and read.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CandidateOrigin {
    /// A model proposed the rule from a Session's prompts or answers.
    #[default]
    Ai,
    /// A human typed the rule into the workspace; no model took part.
    Human,
}

impl CandidateOrigin {
    /// Stable machine-readable code, safe for logs and diagnostics.
    pub fn code(self) -> &'static str {
        match self {
            Self::Ai => "ai",
            Self::Human => "human",
        }
    }

    /// Whether a model produced this rule.
    pub fn is_ai(self) -> bool {
        matches!(self, Self::Ai)
    }

    /// Whether a human wrote this rule.
    pub fn is_human(self) -> bool {
        matches!(self, Self::Human)
    }
}

/// What a human decided about one candidate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CandidateState {
    /// Recorded and not effective: it travels nowhere and is injected nowhere.
    Pending,
    /// Approved and effective for a projection that reads the effective set.
    Approved,
    /// Rejected: terminal, and never revived by this store.
    Rejected,
    /// Approved once, then withdrawn by the human who approved it.
    Revoked,
}

impl CandidateState {
    /// Stable machine-readable code, safe for logs and diagnostics.
    pub fn code(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Approved => "approved",
            Self::Rejected => "rejected",
            Self::Revoked => "revoked",
        }
    }
}

/// The stable identity of one input a candidate cites.
///
/// An identity, never content. `source_kind` is part of it because a prompt identity and an answer
/// identity are shaped differently: a prompt names a dialog turn and the authoritative revision of
/// the persisted record, while an answer has no turn position and no record revision, so
/// [`Self::turn_index`] and [`Self::turn_id`] stay empty and [`Self::message_id`] carries its
/// answer id. Without the kind a reader could not tell an answer from a turn-zero prompt.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CandidateProvenance {
    /// Whether this identity is a prompt or an answer.
    pub source_kind: CandidateSourceKind,
    /// Session the input belongs to.
    pub session_id: String,
    /// Position of the turn in the Session's authoritative order, `0` for an answer.
    pub turn_index: usize,
    /// Persisted turn id, empty for an answer.
    pub turn_id: String,
    /// Persisted message id of a prompt, or the answer id of an answer.
    pub message_id: String,
    /// Authoritative revision of the persisted prompt record, empty for an answer.
    pub revision: String,
}

impl CandidateProvenance {
    /// The identity of one prompt turn.
    pub fn prompt(
        session_id: impl Into<String>,
        turn_index: usize,
        turn_id: impl Into<String>,
        message_id: impl Into<String>,
        revision: impl Into<String>,
    ) -> Self {
        Self {
            source_kind: CandidateSourceKind::Prompt,
            session_id: session_id.into(),
            turn_index,
            turn_id: turn_id.into(),
            message_id: message_id.into(),
            revision: revision.into(),
        }
    }

    /// The identity of one attested answer.
    ///
    /// An answer has no dialog-turn position and no authoritative revision of its own, so both stay
    /// empty rather than being filled with an invented value; its answer id is what a later reader
    /// resolves against the answer store.
    pub fn answer(session_id: impl Into<String>, answer_id: impl Into<String>) -> Self {
        Self {
            source_kind: CandidateSourceKind::Answer,
            session_id: session_id.into(),
            turn_index: 0,
            turn_id: String::new(),
            message_id: answer_id.into(),
            revision: String::new(),
        }
    }
}

/// One candidate a caller asks the store to record as pending.
///
/// The id is content addressed: [`Self::content_addressed`] derives it from the rule text and the
/// identities the candidate cites, so the same rule over the same input always carries the same id
/// and a re-delivery of one generation is one candidate. The store never derives an id itself; it
/// compares the ids and payloads a caller states.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingCandidate {
    /// Stable candidate id.
    pub candidate_id: String,
    /// Derived rule text the candidate proposes.
    pub rule_text: String,
    /// The inputs this candidate cites.
    pub provenance: Vec<CandidateProvenance>,
    /// Existing rules this candidate conflicts with, as caller-owned ids.
    pub conflict_target_ids: Vec<String>,
}

impl PendingCandidate {
    /// Builds one candidate whose id is a digest of its own content.
    pub fn content_addressed(
        rule_text: impl Into<String>,
        provenance: Vec<CandidateProvenance>,
        conflict_target_ids: Vec<String>,
    ) -> Self {
        let rule_text = rule_text.into();
        let candidate_id = content_digest(&rule_text, &provenance);
        Self {
            candidate_id,
            rule_text,
            provenance,
            conflict_target_ids,
        }
    }

    /// The kind of input this candidate as a whole comes from.
    ///
    /// A candidate citing at least one answer is classified [`CandidateSourceKind::Answer`],
    /// because the human's own answer is what the rule rests on; a candidate citing only prompts is
    /// [`CandidateSourceKind::Prompt`]. Each cited identity keeps its own kind either way, so a
    /// mixed candidate is not flattened into one.
    pub fn source_kind(&self) -> CandidateSourceKind {
        match self
            .provenance
            .iter()
            .any(|identity| identity.source_kind == CandidateSourceKind::Answer)
        {
            true => CandidateSourceKind::Answer,
            false => CandidateSourceKind::Prompt,
        }
    }
}

/// One candidate as persisted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StoredCandidate {
    /// Stable, content-addressed candidate id.
    pub candidate_id: String,
    /// Derived rule text.
    pub rule_text: String,
    /// The inputs this candidate cites, in the order the caller stated them.
    pub provenance: Vec<CandidateProvenance>,
    /// The kind of input this candidate as a whole comes from.
    pub source_kind: CandidateSourceKind,
    /// Who produced this rule.
    ///
    /// An AI candidate omits the key, so an AI-only document keeps exactly the shape earlier builds
    /// wrote and can still read; a human rule states `human` and an earlier build refuses the
    /// document as one it does not know instead of misreading it.
    #[serde(default, skip_serializing_if = "origin_is_ai")]
    pub origin: CandidateOrigin,
    /// Existing rules this candidate conflicts with.
    pub conflict_target_ids: Vec<String>,
    /// Control generation the recording caller stated; stored, never interpreted here.
    pub control_generation: u64,
    /// Model id that produced the candidate; stored, never resolved here.
    pub model_id: String,
    /// Source revision the recording caller stated; stored, never compared here.
    pub source_revision: String,
    /// What a human decided, if anything.
    pub state: CandidateState,
    /// File revision the decision was taken at, `None` while the candidate is pending.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decided_at_revision: Option<u64>,
}

impl StoredCandidate {
    /// Whether one stored candidate carries exactly the payload a caller proposes.
    ///
    /// The state and the decision revision are not part of the payload: re-recording an already
    /// approved candidate is the same candidate, and re-recording it must never move its state.
    fn same_payload(&self, pending: &PendingCandidate) -> bool {
        self.rule_text == pending.rule_text
            && self.provenance == pending.provenance
            && self.conflict_target_ids == pending.conflict_target_ids
    }
}

/// The decoded document a caller reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CandidateSnapshot {
    /// Declared schema version of the document.
    pub schema_version: u32,
    /// Opaque scope the document belongs to.
    pub scope: String,
    /// Workspace the candidates were recorded for.
    pub workspace_id: String,
    /// Control generation of the most recent write; stored, never interpreted here.
    pub control_generation: u64,
    /// Every candidate, in recording order.
    pub candidates: Vec<StoredCandidate>,
}

/// What one semantic-dedup classification settled about one candidate.
///
/// The vocabulary is the store's because the store persists it verbatim: a verdict is an
/// append-only increment of the log, never an edit of a candidate.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "target", rename_all = "snake_case")]
pub enum DedupVerdict {
    /// Says nothing another rule already says.
    Unique,
    /// Restates one existing rule.
    DuplicateOf(String),
    /// Says the same thing in other words as one existing rule.
    EquivalentTo(String),
    /// Contradicts these rules.
    ConflictsWith(Vec<String>),
}

impl DedupVerdict {
    /// Stable machine-readable code, safe for logs and diagnostics.
    pub fn code(&self) -> &'static str {
        match self {
            Self::Unique => "unique",
            Self::DuplicateOf(_) => "duplicate_of",
            Self::EquivalentTo(_) => "equivalent_to",
            Self::ConflictsWith(_) => "conflicts_with",
        }
    }

    /// The candidate ids this verdict names, if any.
    pub fn target_ids(&self) -> Vec<&str> {
        match self {
            Self::Unique => Vec::new(),
            Self::DuplicateOf(target) | Self::EquivalentTo(target) => vec![target.as_str()],
            Self::ConflictsWith(targets) => targets.iter().map(String::as_str).collect(),
        }
    }

    /// The one candidate this verdict retires, when it is a duplicate or an equivalent.
    pub fn retires(&self) -> Option<&str> {
        match self {
            Self::DuplicateOf(target) | Self::EquivalentTo(target) => Some(target.as_str()),
            Self::Unique | Self::ConflictsWith(_) => None,
        }
    }
}

/// One verdict a caller asks the store to append.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DedupIncrement {
    /// The candidate this verdict is about.
    pub candidate_id: String,
    /// What the classification settled.
    pub verdict: DedupVerdict,
}

/// One verdict as persisted: the caller's statement plus the facts of the append.
///
/// An increment is appended and never rewritten or removed, so the log is the whole history of what
/// a classifier said about a candidate and in which order it said it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StoredDedupIncrement {
    /// Schema version of this record.
    pub schema_version: u32,
    /// Monotonic position in this document's log; starts at one.
    pub increment_seq: u64,
    /// The candidate this verdict is about.
    pub candidate_id: String,
    /// What the classification settled.
    pub verdict: DedupVerdict,
    /// Model id that classified it; stored, never resolved here.
    pub model_id: String,
    /// Source revision the classifying caller stated; stored, never compared here.
    pub source_revision: String,
}

/// One rule that is effective right now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EffectiveRule {
    /// Candidate the rule came from.
    pub candidate_id: String,
    /// The rule statement a projection carries.
    pub rule_text: String,
}

/// One proposal a verdict retired, with the reason.
///
/// It is reported rather than dropped: a pending proposal that a classifier found to restate an
/// effective rule is exactly the case where a surface should let a human decide, so the fold names
/// it and the proposal stays pending. An approved rule is never reported here - a verdict cannot
/// take one out of force.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetiredRule {
    /// Candidate the rule came from.
    pub candidate_id: String,
    /// The rule statement, so a surface can say what was retired.
    pub rule_text: String,
    /// The verdict that retired it.
    pub verdict: DedupVerdict,
    /// The effective candidate the verdict named.
    pub retired_to: String,
}

/// The approved candidates of one scope, folded through the increment log.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EffectiveRuleSet {
    /// Rules a projection may carry: human-written rules first, then model-proposed ones, each
    /// group in recording order.
    pub effective: Vec<EffectiveRule>,
    /// Proposals a verdict retired, in recording order. They stay pending.
    pub retired: Vec<RetiredRule>,
}

/// One candidate an offline merge refused to apply, with the reason it was refused.
///
/// The reason is an opaque code the merge caller states - a dedup verdict's code, the port failure
/// that stopped the classification, or `unclassified` - and this store neither interprets nor
/// rewrites it. No rule text, no question text and no answer text travels here.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OfflineMergeProposal {
    /// The candidate that stays a proposal.
    pub candidate_id: String,
    /// Why it was not applied, as the merge caller stated it.
    pub reason_code: String,
}

/// What one offline merge asks this store to do.
///
/// It is the caller's statement, not a stored value: [`record_offline_merge`] turns it into one
/// [`StoredOfflineMerge`] plus the approved state of the candidates it applies.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OfflineMergePlan {
    /// Stable id of this merge, so a repeated call is recognised instead of recorded twice.
    pub merge_id: String,
    /// Candidates this merge applies: they become [`CandidateState::Approved`].
    pub applied: Vec<String>,
    /// Candidates this merge leaves pending, each with its own reason code.
    pub proposals: Vec<OfflineMergeProposal>,
}

/// One offline merge as persisted, in append order.
///
/// A merge is an audit record first: it states which model and source revision produced it, under
/// which control generation it ran, what it applied, what it left as a proposal and whether a later
/// rollback undid it. Nothing is ever removed from the log.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StoredOfflineMerge {
    /// Schema version of this record.
    pub schema_version: u32,
    /// Monotonic position in this document's log; starts at one.
    pub merge_seq: u64,
    /// Stable id of the merge that produced this record.
    pub merge_id: String,
    /// Model the classification ran through; stored, never resolved here.
    pub model_id: String,
    /// Source revision the merge caller stated; stored, never compared here.
    pub source_revision: String,
    /// Control generation the merge ran under; stored, never interpreted here.
    pub control_generation: u64,
    /// Candidates this merge made effective, in the order it stated them.
    pub applied: Vec<String>,
    /// Candidates this merge left pending, in the order it stated them.
    pub proposals: Vec<OfflineMergeProposal>,
    /// `merge_seq` of the rollback record that undid this merge, `None` while it is in force.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rolled_back_by: Option<u64>,
}

/// What a human decided about one candidate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CandidateDecision {
    /// Make the candidate effective.
    Approve,
    /// Keep the candidate out for good.
    Reject,
    /// Withdraw an approval: the rule stops being effective, and the withdrawal is terminal.
    Revoke,
}

impl CandidateDecision {
    /// The state this decision settles the candidate in.
    pub fn state(self) -> CandidateState {
        match self {
            Self::Approve => CandidateState::Approved,
            Self::Reject => CandidateState::Rejected,
            Self::Revoke => CandidateState::Revoked,
        }
    }
}

/// What one candidate-store mutation did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CandidatesOutcome {
    /// The document changed; `revision` is its new file revision.
    Applied {
        /// Current file revision after the call.
        revision: u64,
    },
    /// The call was already satisfied; nothing was written and the revision is unchanged.
    Replayed {
        /// Current file revision, unchanged by this call.
        revision: u64,
    },
    /// The request violates the stored or documented contract; nothing was written.
    Rejected(CandidatesRefusal),
}

/// Why a candidate-store request was refused without writing anything.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CandidatesRefusal {
    /// One candidate id is already stored with a different payload.
    DuplicateCandidateConflict,
    /// The named candidate does not exist in this scope's document.
    CandidateNotFound,
    /// The decision contradicts the state the candidate is already in.
    DecisionConflict,
    /// One candidate exceeds a documented field or collection bound.
    RecordTooLarge,
    /// A verdict names a candidate this scope does not hold.
    UnknownCandidate,
    /// A verdict names a target candidate this scope does not hold.
    UnknownVerdictTarget,
    /// One merge id is already stored with a different plan.
    MergeIdConflict,
    /// The named offline merge does not exist in this scope's document.
    MergeNotFound,
    /// One plan both applies and proposes the same candidate.
    PlanConflict,
    /// The named record is already a rollback and cannot be rolled back again.
    RollbackNotAllowed,
    /// A human rule is blank or whitespace only.
    BlankRule,
    /// A human rule exceeds [`MAX_HUMAN_RULE_BYTES`].
    HumanRuleTooLong,
    /// The scope already holds [`MAX_HUMAN_RULES`] rules, or [`MAX_HUMAN_RULES_BYTES`] of their text.
    HumanRuleLimitReached,
    /// The request would make one rule text effective a second time.
    DuplicateRuleText,
    /// The document moved between the snapshot a merge classified and that merge's own write.
    ///
    /// A merge states verdicts about the effective set and the pending set it classified. If the
    /// document changed while the model answered - a candidate recorded, approved, rejected,
    /// withdrawn or merged by somebody else - those verdicts describe a state the document no
    /// longer holds, so the whole merge is refused, nothing is applied and no candidate is removed.
    SourceRevisionChanged,
}

impl CandidatesRefusal {
    /// Stable machine-readable code, safe for logs and diagnostics.
    pub fn code(self) -> &'static str {
        match self {
            Self::DuplicateCandidateConflict => "duplicate_candidate_conflict",
            Self::CandidateNotFound => "candidate_not_found",
            Self::DecisionConflict => "decision_conflict",
            Self::RecordTooLarge => "record_too_large",
            Self::UnknownCandidate => "unknown_candidate",
            Self::UnknownVerdictTarget => "unknown_verdict_target",
            Self::MergeIdConflict => "merge_id_conflict",
            Self::MergeNotFound => "merge_not_found",
            Self::PlanConflict => "plan_conflict",
            Self::RollbackNotAllowed => "rollback_not_allowed",
            Self::BlankRule => "blank_rule",
            Self::HumanRuleTooLong => "rule_too_long",
            Self::HumanRuleLimitReached => "human_rule_limit_reached",
            Self::DuplicateRuleText => "duplicate_rule_text",
            Self::SourceRevisionChanged => "source_revision_changed",
        }
    }
}

impl fmt::Display for CandidatesRefusal {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.code())
    }
}

/// Failures of the candidate store.
///
/// Every variant is a typed, fail-closed condition: none of them is turned into an empty document
/// and none of them rewrites or deletes what was stored.
#[derive(Debug, thiserror::Error)]
pub enum CandidatesError {
    /// The scope must be a non-empty opaque identifier.
    #[error("Rule-candidate scope must be a non-empty opaque identifier")]
    EmptyScope,

    /// The storage layer failed.
    #[error("Rule-candidate storage failed: {0}")]
    Storage(#[from] JsonFileStoreError),

    /// The document is not valid JSON for this schema.
    #[error("Rule-candidate document {path} is not valid JSON: {source}")]
    CorruptRecord {
        /// Document path.
        path: PathBuf,
        /// Decode failure.
        #[source]
        source: serde_json::Error,
    },

    /// The document declares a schema version this build does not accept.
    #[error("Rule-candidate document {path} uses unsupported schema version {version}")]
    SchemaUnsupported {
        /// Document path.
        path: PathBuf,
        /// Declared version.
        version: u32,
    },

    /// The document carries a field this build does not know.
    #[error("Rule-candidate document {path} carries a field this build does not know")]
    UnknownField {
        /// Document path.
        path: PathBuf,
    },

    /// The document does not match its own checkpoint.
    #[error("Rule-candidate document {path} does not match its own checkpoint")]
    CheckpointMismatch {
        /// Document path.
        path: PathBuf,
    },

    /// The document belongs to another scope.
    #[error("Rule-candidate document {path} belongs to another scope")]
    ScopeMismatch {
        /// Document path.
        path: PathBuf,
    },

    /// The document is bound to another workspace than the one this call expects.
    #[error("Rule-candidate document {path} belongs to another workspace")]
    DocumentWorkspaceMismatch {
        /// Document path.
        path: PathBuf,
    },

    /// The document cannot advance its file revision any further.
    #[error("Rule-candidate document {path} cannot advance past u64::MAX")]
    CounterOverflow {
        /// Document path.
        path: PathBuf,
    },

    /// The document could not be encoded.
    #[error("Rule-candidate document could not be encoded: {0}")]
    Encode(#[source] serde_json::Error),
}

impl CandidatesError {
    /// Stable machine-readable code, safe for logs and diagnostics.
    pub fn code(&self) -> &'static str {
        match self {
            Self::EmptyScope => "empty_scope",
            Self::Storage(_) => "storage",
            Self::CorruptRecord { .. } => "corrupt_record",
            Self::SchemaUnsupported { .. } => "schema_unsupported",
            Self::UnknownField { .. } => "unknown_field",
            Self::CheckpointMismatch { .. } => "checkpoint_mismatch",
            Self::ScopeMismatch { .. } => "scope_mismatch",
            Self::DocumentWorkspaceMismatch { .. } => "document_workspace_mismatch",
            Self::CounterOverflow { .. } => "counter_overflow",
            Self::Encode(_) => "encode",
        }
    }
}

/// The persisted document.
///
/// Field order is the canonical order the checkpoint is computed over, so it must not be rearranged
/// without changing the schema version.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CandidatesDocument {
    schema_version: u32,
    scope: String,
    /// Workspace this document was created for; every later call must name the same one.
    workspace_id: String,
    /// Control generation of the most recent write.
    control_generation: u64,
    /// Candidates in recording order.
    candidates: Vec<StoredCandidate>,
    /// The semantic-dedup log, in append order.
    increments: Vec<StoredDedupIncrement>,
    /// The offline-merge audit log, in append order.
    merges: Vec<StoredOfflineMerge>,
    file_revision: u64,
    /// Checkpoint over `(schema_version, scope, workspace_id, control_generation, candidates,
    /// increments, merges)`.
    #[serde(default)]
    checkpoint_digest: String,
}

/// The checkpoint body: the canonical bytes the digest is computed over.
#[derive(Serialize)]
struct CheckpointBody<'a> {
    schema_version: u32,
    scope: &'a str,
    workspace_id: &'a str,
    control_generation: u64,
    candidates: &'a [StoredCandidate],
    increments: &'a [StoredDedupIncrement],
    merges: &'a [StoredOfflineMerge],
}

/// The document field names this build knows.
const DOCUMENT_FIELDS: [&str; 9] = [
    "schema_version",
    "scope",
    "workspace_id",
    "control_generation",
    "candidates",
    "increments",
    "merges",
    "file_revision",
    "checkpoint_digest",
];

/// The offline-merge field names this build knows.
const MERGE_FIELDS: [&str; 9] = [
    "schema_version",
    "merge_seq",
    "merge_id",
    "model_id",
    "source_revision",
    "control_generation",
    "applied",
    "proposals",
    "rolled_back_by",
];

/// The offline-merge proposal field names this build knows.
const MERGE_PROPOSAL_FIELDS: [&str; 2] = ["candidate_id", "reason_code"];

/// The dedup increment field names this build knows.
const INCREMENT_FIELDS: [&str; 6] = [
    "schema_version",
    "increment_seq",
    "candidate_id",
    "verdict",
    "model_id",
    "source_revision",
];

/// The candidate field names this build knows.
const CANDIDATE_FIELDS: [&str; 11] = [
    "candidate_id",
    "rule_text",
    "provenance",
    "source_kind",
    "origin",
    "conflict_target_ids",
    "control_generation",
    "model_id",
    "source_revision",
    "state",
    "decided_at_revision",
];

/// The provenance field names this build knows.
const PROVENANCE_FIELDS: [&str; 6] = [
    "source_kind",
    "session_id",
    "turn_index",
    "turn_id",
    "message_id",
    "revision",
];

/// Report a version field that is missing, for diagnostics; it is never written.
const NO_DECLARED_VERSION: u32 = 0;

/// Records the candidates one generation produced as pending proposals.
///
/// Nothing becomes effective here: every recorded candidate is
/// [`CandidateState::Pending`] until [`decide_candidate`] settles it. The call is idempotent by
/// content: an id that is already stored with the same rule text, provenance and conflict targets
/// is a no-op that writes nothing, while an id already stored with a different payload is refused
/// with [`CandidatesRefusal::DuplicateCandidateConflict`] and zero write - a changed rule under one
/// id is a different candidate and must not overwrite the one a human may already have seen.
///
/// The document's `control_generation` becomes the one this call states, and every candidate
/// records its own, so a later approval can tell which generation produced it without this store
/// interpreting the value. A no-op re-record writes nothing at all, so it does not move the stored
/// generation either: that field names the recording call that last wrote the document.
pub async fn record_pending_candidates(
    root: &Path,
    scope: &str,
    workspace_id: &str,
    control_generation: u64,
    model_id: &str,
    source_revision: &str,
    candidates: &[PendingCandidate],
) -> Result<CandidatesOutcome, CandidatesError> {
    let path = candidate_path(root, scope)?;
    if let Some(refusal) = candidates.iter().find_map(record_refusal) {
        return Ok(CandidatesOutcome::Rejected(refusal));
    }
    if model_id.len() > MAX_MODEL_ID_BYTES || source_revision.len() > MAX_SOURCE_REVISION_BYTES {
        return Ok(CandidatesOutcome::Rejected(CandidatesRefusal::RecordTooLarge));
    }
    if candidates.is_empty() {
        // Recording nothing is a call that states the current revision: it neither creates the
        // store nor writes a document.
        return Ok(match load(&path, scope, workspace_id).await? {
            Some(document) => CandidatesOutcome::Replayed {
                revision: document.file_revision,
            },
            None => CandidatesOutcome::Replayed { revision: 0 },
        });
    }
    let _lock = JsonFileStore.acquire_cross_process_lock(&path).await?;
    let mut document = match load(&path, scope, workspace_id).await? {
        Some(document) => document,
        None => new_document(scope, workspace_id, control_generation),
    };
    let mut additions: Vec<StoredCandidate> = Vec::new();
    for pending in candidates {
        let already_stored = document
            .candidates
            .iter()
            .find(|stored| stored.candidate_id == pending.candidate_id);
        match already_stored {
            // One id, one payload: the same generation delivered twice is one candidate.
            Some(stored) if stored.same_payload(pending) => continue,
            // One id, another payload: a changed rule never overwrites the stored one.
            Some(_) => {
                return Ok(CandidatesOutcome::Rejected(
                    CandidatesRefusal::DuplicateCandidateConflict,
                ))
            }
            None => {}
        }
        match additions
            .iter()
            .find(|stored| stored.candidate_id == pending.candidate_id)
        {
            Some(stored) if stored.same_payload(pending) => continue,
            Some(_) => {
                return Ok(CandidatesOutcome::Rejected(
                    CandidatesRefusal::DuplicateCandidateConflict,
                ))
            }
            None => additions.push(StoredCandidate {
                candidate_id: pending.candidate_id.clone(),
                rule_text: pending.rule_text.clone(),
                provenance: pending.provenance.clone(),
                source_kind: pending.source_kind(),
                origin: CandidateOrigin::Ai,
                conflict_target_ids: pending.conflict_target_ids.clone(),
                control_generation,
                model_id: model_id.to_string(),
                source_revision: source_revision.to_string(),
                state: CandidateState::Pending,
                decided_at_revision: None,
            }),
        }
    }
    if additions.is_empty() {
        return Ok(CandidatesOutcome::Replayed {
            revision: document.file_revision,
        });
    }
    document.candidates.extend(additions);
    document.control_generation = control_generation;
    let revision = write_document(&path, &mut document).await?;
    Ok(CandidatesOutcome::Applied { revision })
}

/// Appends one rule a human typed, already in force.
///
/// This is the one entry that records an effective rule without a model, a classification or a
/// decision: the human's own statement is the authority, so the rule lands
/// [`CandidateState::Approved`] with `origin = `[`CandidateOrigin::Human`] and cites no Session
/// input. Nothing here resolves a model, classifies, merges or injects.
///
/// - the text is stored **verbatim**: it is not trimmed, normalised or rewritten, so a text that
///   differs from a stored one by a single byte is a different rule;
/// - a text that is already in force is refused with [`CandidatesRefusal::DuplicateRuleText`]
///   instead of becoming a second effective copy of one rule, whichever source proposed the copy
///   already in force. The comparison is the stored text byte for byte, so this is identity of text
///   and not semantic dedup: two differently worded rules saying the same thing are two rules,
///   because only a model may call them equivalent and a model never decides what a human wrote;
/// - only a blank or whitespace-only text is refused, with [`CandidatesRefusal::BlankRule`]; a text
///   longer than [`MAX_HUMAN_RULE_BYTES`] is [`CandidatesRefusal::HumanRuleTooLong`]; and a scope
///   already holding [`MAX_HUMAN_RULES`] rules or [`MAX_HUMAN_RULES_BYTES`] of their text is
///   [`CandidatesRefusal::HumanRuleLimitReached`]. Every refusal writes nothing at all;
/// - the id is content-addressed over the text, so writing the identical rule again is a replay of
///   the same candidate rather than a second copy of it;
/// - the caps count the rules currently *in force*, so a revoked human rule releases its slot while
///   its record stays exactly as it was.
///
/// A rollback, a dedup verdict and an offline merge never touch a human rule: the first two can only
/// act on approvals a merge made, and a merge can only apply a pending proposal. Only
/// [`decide_candidate`] with [`CandidateDecision::Revoke`] takes a human rule out of force, and that
/// is terminal.
pub async fn append_human_rule(
    root: &Path,
    scope: &str,
    workspace_id: &str,
    control_generation: u64,
    rule_text: &str,
) -> Result<CandidatesOutcome, CandidatesError> {
    let path = candidate_path(root, scope)?;
    if rule_text.trim().is_empty() {
        return Ok(CandidatesOutcome::Rejected(CandidatesRefusal::BlankRule));
    }
    if rule_text.len() > MAX_HUMAN_RULE_BYTES {
        return Ok(CandidatesOutcome::Rejected(
            CandidatesRefusal::HumanRuleTooLong,
        ));
    }
    let candidate_id = content_digest(rule_text, &[]);
    let _lock = JsonFileStore.acquire_cross_process_lock(&path).await?;
    let mut document = match load(&path, scope, workspace_id).await? {
        Some(document) => document,
        None => new_document(scope, workspace_id, control_generation),
    };
    if document
        .candidates
        .iter()
        .any(|stored| stored.candidate_id == candidate_id)
    {
        // The same text is the same candidate whatever state it is in: re-writing it writes nothing
        // and never revives a revoked or rejected rule.
        return Ok(CandidatesOutcome::Replayed {
            revision: document.file_revision,
        });
    }
    // A human rule is the human's authority over the wording, not over the fact: when a rule of
    // exactly this text is already in force, the request is refused loudly instead of adding a
    // second copy of it. The refusal is precise - byte-exact text - so a differently worded rule is
    // always a new rule.
    if effective_text_holder(&document.candidates, rule_text, None).is_some() {
        return Ok(CandidatesOutcome::Rejected(
            CandidatesRefusal::DuplicateRuleText,
        ));
    }
    let in_force: Vec<&StoredCandidate> = document
        .candidates
        .iter()
        .filter(|stored| stored.origin.is_human() && stored.state == CandidateState::Approved)
        .collect();
    let in_force_bytes: usize = in_force.iter().map(|stored| stored.rule_text.len()).sum();
    let over_cap = in_force.len() >= MAX_HUMAN_RULES
        || in_force_bytes + rule_text.len() > MAX_HUMAN_RULES_BYTES;
    if over_cap {
        return Ok(CandidatesOutcome::Rejected(
            CandidatesRefusal::HumanRuleLimitReached,
        ));
    }
    let decided_at_revision = document
        .file_revision
        .checked_add(1)
        .ok_or_else(|| CandidatesError::CounterOverflow {
            path: path.to_path_buf(),
        })?;
    document.candidates.push(StoredCandidate {
        candidate_id,
        rule_text: rule_text.to_string(),
        provenance: Vec::new(),
        source_kind: CandidateSourceKind::Human,
        origin: CandidateOrigin::Human,
        conflict_target_ids: Vec::new(),
        control_generation,
        model_id: String::new(),
        source_revision: String::new(),
        state: CandidateState::Approved,
        decided_at_revision: Some(decided_at_revision),
    });
    document.control_generation = control_generation;
    let revision = write_document(&path, &mut document).await?;
    debug_assert_eq!(revision, decided_at_revision);
    Ok(CandidatesOutcome::Applied { revision })
}

/// Reads every candidate of one scope, pending and decided.
///
/// `Ok(None)` means this call observed no document; it is not an empty document, so a caller must
/// not read it as "this scope has no candidates and never had any". A document this build cannot
/// verify is an explicit error and its bytes are left untouched.
pub async fn read_candidates(
    root: &Path,
    scope: &str,
    workspace_id: &str,
) -> Result<Option<CandidateSnapshot>, CandidatesError> {
    let path = candidate_path(root, scope)?;
    Ok(load(&path, scope, workspace_id)
        .await?
        .map(CandidatesDocument::into_snapshot))
}

/// Settles one candidate's state and records the file revision the decision was taken at.
///
/// A decision is terminal: repeating the decision a candidate already carries answers
/// [`CandidatesOutcome::Replayed`] and writes nothing, while a decision that contradicts it is
/// refused with [`CandidatesRefusal::DecisionConflict`] and writes nothing. Only a pending
/// candidate can be approved or rejected, and only an approved one can be revoked - a revoke
/// withdraws an approval, so revoking a proposal or a rejection is a conflict. A revoke is terminal
/// in the same way a rejection is: nothing in this store takes a revoked candidate back. An id this
/// scope does not hold is [`CandidatesRefusal::CandidateNotFound`].
///
/// An approval is refused with [`CandidatesRefusal::DuplicateRuleText`] when another candidate
/// already holds exactly this rule text in force, because one rule text is effective once per
/// scope. The candidate keeps its state, so a human may still reject it, and a rejection or a revoke
/// is never blocked by this check: they only take a rule out.
pub async fn decide_candidate(
    root: &Path,
    scope: &str,
    workspace_id: &str,
    candidate_id: &str,
    decision: CandidateDecision,
) -> Result<CandidatesOutcome, CandidatesError> {
    let path = candidate_path(root, scope)?;
    // A scope with no document has nothing to decide, and a decision never creates one: the answer
    // is settled before the lock, so no directory, document or lock file appears.
    if load(&path, scope, workspace_id).await?.is_none() {
        return Ok(CandidatesOutcome::Rejected(
            CandidatesRefusal::CandidateNotFound,
        ));
    }
    let _lock = JsonFileStore.acquire_cross_process_lock(&path).await?;
    let Some(mut document) = load(&path, scope, workspace_id).await? else {
        return Ok(CandidatesOutcome::Rejected(
            CandidatesRefusal::CandidateNotFound,
        ));
    };
    let Some(index) = document
        .candidates
        .iter()
        .position(|stored| stored.candidate_id == candidate_id)
    else {
        return Ok(CandidatesOutcome::Rejected(
            CandidatesRefusal::CandidateNotFound,
        ));
    };
    let current = document.candidates[index].state;
    let target = decision.state();
    if current == target {
        // The decision is already the stored one: the already-satisfied answer, and no write.
        return Ok(CandidatesOutcome::Replayed {
            revision: document.file_revision,
        });
    }
    // A decision is one step from where the candidate is, and only one step: a proposal is
    // approved or rejected, and an approval is withdrawn. Nothing else is a decision this store
    // takes, so a decision is terminal in every direction.
    let allowed = matches!(
        (current, decision),
        (
            CandidateState::Pending,
            CandidateDecision::Approve | CandidateDecision::Reject
        ) | (CandidateState::Approved, CandidateDecision::Revoke)
    );
    if !allowed {
        return Ok(CandidatesOutcome::Rejected(
            CandidatesRefusal::DecisionConflict,
        ));
    }
    // An approval of a text another candidate already holds in force would make the rule effective
    // twice, so it is refused and writes nothing. Rejecting and revoking stay available: they only
    // ever take a rule out, and neither can create a duplicate.
    if decision == CandidateDecision::Approve
        && effective_text_holder(
            &document.candidates,
            &document.candidates[index].rule_text,
            Some(candidate_id),
        )
        .is_some()
    {
        return Ok(CandidatesOutcome::Rejected(
            CandidatesRefusal::DuplicateRuleText,
        ));
    }
    let decided_at_revision = document
        .file_revision
        .checked_add(1)
        .ok_or_else(|| CandidatesError::CounterOverflow {
            path: path.to_path_buf(),
        })?;
    document.candidates[index].state = target;
    document.candidates[index].decided_at_revision = Some(decided_at_revision);
    let revision = write_document(&path, &mut document).await?;
    debug_assert_eq!(revision, decided_at_revision);
    Ok(CandidatesOutcome::Applied { revision })
}

/// Reads the approved candidates of one scope.
///
/// Only approvals are effective: a pending proposal and a rejected one are absent, so a projection
/// built from this list can never carry something a human did not approve. A rule a human wrote
/// comes first, then the model-proposed rules, each group in recording order.
pub async fn read_effective(
    root: &Path,
    scope: &str,
    workspace_id: &str,
) -> Result<Vec<(String, String)>, CandidatesError> {
    Ok(read_effective_set(root, scope, workspace_id)
        .await?
        .effective
        .into_iter()
        .map(|rule| (rule.candidate_id, rule.rule_text))
        .collect())
}

/// Appends one classification of the current candidates to this scope's dedup log.
///
/// The log is append-only: a verdict is never rewritten and never removed, so the history of what a
/// classifier said and in which order it said it stays readable. Appending the identical statement
/// again - the same candidate, verdict, model and source revision - answers
/// [`CandidatesOutcome::Replayed`] and writes nothing. A *changed* verdict for the same candidate
/// appends a new increment instead: the later one wins when the log is folded, and the earlier one
/// stays exactly as it was stored.
///
/// A verdict naming a candidate this scope does not hold, or naming a target it does not hold, is
/// refused with zero write: the log never becomes a place to file a claim about a rule that does not
/// exist here. Nothing here approves anything: a candidate's state is decided by
/// [`decide_candidate`] alone.
pub async fn record_dedup_increments(
    root: &Path,
    scope: &str,
    workspace_id: &str,
    model_id: &str,
    source_revision: &str,
    increments: &[DedupIncrement],
) -> Result<CandidatesOutcome, CandidatesError> {
    let path = candidate_path(root, scope)?;
    if model_id.len() > MAX_MODEL_ID_BYTES
        || source_revision.len() > MAX_SOURCE_REVISION_BYTES
        || increments.iter().any(|increment| {
            increment.candidate_id.len() > MAX_CANDIDATE_ID_BYTES
                || increment.verdict.target_ids().len() > MAX_VERDICT_TARGETS
                || increment
                    .verdict
                    .target_ids()
                    .iter()
                    .any(|target| target.len() > MAX_CANDIDATE_ID_BYTES)
        })
    {
        return Ok(CandidatesOutcome::Rejected(CandidatesRefusal::RecordTooLarge));
    }
    if increments.is_empty() {
        // Classifying nothing appends nothing: it states the current revision and creates nothing.
        return Ok(match load(&path, scope, workspace_id).await? {
            Some(document) => CandidatesOutcome::Replayed {
                revision: document.file_revision,
            },
            None => CandidatesOutcome::Replayed { revision: 0 },
        });
    }
    // A scope with no document holds no candidate a verdict could be about, and an append never
    // creates one: the refusal is settled before the lock, so nothing appears on disk.
    if load(&path, scope, workspace_id).await?.is_none() {
        return Ok(CandidatesOutcome::Rejected(
            CandidatesRefusal::UnknownCandidate,
        ));
    }
    let _lock = JsonFileStore.acquire_cross_process_lock(&path).await?;
    let Some(mut document) = load(&path, scope, workspace_id).await? else {
        return Ok(CandidatesOutcome::Rejected(
            CandidatesRefusal::UnknownCandidate,
        ));
    };
    let known: BTreeSet<&str> = document
        .candidates
        .iter()
        .map(|candidate| candidate.candidate_id.as_str())
        .collect();
    let mut appended: Vec<StoredDedupIncrement> = Vec::new();
    let mut next_seq = document
        .increments
        .last()
        .map(|increment| increment.increment_seq)
        .unwrap_or(0);
    for increment in increments {
        if !known.contains(increment.candidate_id.as_str()) {
            return Ok(CandidatesOutcome::Rejected(
                CandidatesRefusal::UnknownCandidate,
            ));
        }
        if increment
            .verdict
            .target_ids()
            .iter()
            .any(|target| !known.contains(target))
        {
            return Ok(CandidatesOutcome::Rejected(
                CandidatesRefusal::UnknownVerdictTarget,
            ));
        }
        let already_stated = document
            .increments
            .iter()
            .chain(appended.iter())
            .any(|stored| {
                stored.candidate_id == increment.candidate_id
                    && stored.verdict == increment.verdict
                    && stored.model_id == model_id
                    && stored.source_revision == source_revision
            });
        if already_stated {
            continue;
        }
        let Some(sequence) = next_seq.checked_add(1) else {
            return Err(CandidatesError::CounterOverflow {
                path: path.to_path_buf(),
            });
        };
        next_seq = sequence;
        appended.push(StoredDedupIncrement {
            schema_version: DEDUP_INCREMENT_SCHEMA_VERSION,
            increment_seq: sequence,
            candidate_id: increment.candidate_id.clone(),
            verdict: increment.verdict.clone(),
            model_id: model_id.to_string(),
            source_revision: source_revision.to_string(),
        });
    }
    if appended.is_empty() {
        return Ok(CandidatesOutcome::Replayed {
            revision: document.file_revision,
        });
    }
    document.increments.extend(appended);
    let revision = write_document(&path, &mut document).await?;
    Ok(CandidatesOutcome::Applied { revision })
}

/// Reads the semantic-dedup log of one scope, in append order.
///
/// A scope with no document, or one whose log is empty, answers an empty list.
pub async fn read_increments(
    root: &Path,
    scope: &str,
    workspace_id: &str,
) -> Result<Vec<StoredDedupIncrement>, CandidatesError> {
    let path = candidate_path(root, scope)?;
    Ok(load(&path, scope, workspace_id)
        .await?
        .map(|document| document.increments)
        .unwrap_or_default())
}

/// Reads the effective rules of one scope, folded through the dedup log.
///
/// # The fold rule
///
/// 1. Only a candidate a human approved is effective. A pending proposal, a rejection and a revoke
///    are never effective, and none of them ever retires anything. Every entry the store writes
///    keeps one rule text effective at most once (see [`decide_candidate`]); a document written
///    before that check can still hold two copies of one text, and both are reported exactly as
///    stored, because a read never repairs what a user's document states.
/// 2. A dedup verdict never removes an approval. An [`CandidateState::Approved`] candidate stays in
///    force whatever a classifier says about it, and only [`decide_candidate`] with
///    [`CandidateDecision::Revoke`] takes it out - a verdict is a statement about a rule, not a
///    decision about a candidate.
/// 3. A *proposal* is what a verdict can retire: each candidate's *effective verdict* is the verdict
///    of the highest `increment_seq` that names it, a candidate no increment names counts as unique,
///    and a [`CandidateState::Pending`] candidate whose verdict is [`DedupVerdict::DuplicateOf`] or
///    [`DedupVerdict::EquivalentTo`] an effective candidate is reported in
///    [`EffectiveRuleSet::retired`] rather than dropped. It stays pending: a duplicate of an
///    approved rule is still a proposal a human may decide.
/// 4. [`DedupVerdict::ConflictsWith`] retires nothing and approves nothing: both rules stay
///    effective until a human decides otherwise.
/// 5. The walk is ordered and consults only the document, so the fold is deterministic for one
///    document and one log, and it never depends on the wall clock, on a revision or on the order
///    the increments arrived in beyond their own sequence.
/// 6. A rule a human wrote leads the list, and each origin group keeps recording order. The
///    projection counts its section's bytes and omits whole rules once the budget is spent, so the
///    ordering is what keeps that bound from ever dropping a human rule in favour of a
///    model-proposed one. The human caps bound what still fits (see [`MAX_HUMAN_RULES_BYTES`]).
pub async fn read_effective_set(
    root: &Path,
    scope: &str,
    workspace_id: &str,
) -> Result<EffectiveRuleSet, CandidatesError> {
    let path = candidate_path(root, scope)?;
    match load(&path, scope, workspace_id).await? {
        Some(document) => Ok(effective_set_of(&document)),
        None => Ok(EffectiveRuleSet::default()),
    }
}

/// The effective set one loaded document holds.
fn effective_set_of(document: &CandidatesDocument) -> EffectiveRuleSet {
    // Rule 3: the highest sequence that names a candidate is its verdict. The log is appended in
    // order, so a plain scan keeps the last one and never re-reads an earlier statement.
    let mut verdicts: BTreeMap<&str, &StoredDedupIncrement> = BTreeMap::new();
    for increment in &document.increments {
        let newer = verdicts
            .get(increment.candidate_id.as_str())
            .map(|stored| increment.increment_seq > stored.increment_seq)
            .unwrap_or(true);
        if newer {
            verdicts.insert(increment.candidate_id.as_str(), increment);
        }
    }
    // Rule 1 and 2: every approval is in force, and no verdict removes one. A rule a human wrote
    // comes first, and each group keeps recording order: the projection counts the section's bytes
    // and omits whole rules when the budget runs out, so ordering the human rules in front is what
    // guarantees the bound can only ever drop a model-proposed rule, never one the human typed.
    let mut set = EffectiveRuleSet::default();
    let mut effective: BTreeSet<&str> = BTreeSet::new();
    let human_first = document
        .candidates
        .iter()
        .filter(|candidate| candidate.origin.is_human())
        .chain(
            document
                .candidates
                .iter()
                .filter(|candidate| candidate.origin.is_ai()),
        );
    for candidate in human_first {
        if candidate.state != CandidateState::Approved {
            continue;
        }
        effective.insert(candidate.candidate_id.as_str());
        set.effective.push(EffectiveRule {
            candidate_id: candidate.candidate_id.clone(),
            rule_text: candidate.rule_text.clone(),
        });
    }
    // Rule 3: a proposal a verdict retires is reported with the verdict, and stays pending.
    for candidate in &document.candidates {
        if candidate.state != CandidateState::Pending {
            continue;
        }
        let Some(increment) = verdicts.get(candidate.candidate_id.as_str()) else {
            continue;
        };
        let Some(retired_to) = increment
            .verdict
            .retires()
            .filter(|target| effective.contains(target))
        else {
            continue;
        };
        set.retired.push(RetiredRule {
            candidate_id: candidate.candidate_id.clone(),
            rule_text: candidate.rule_text.clone(),
            verdict: increment.verdict.clone(),
            retired_to: retired_to.to_string(),
        });
    }
    set
}

/// One scope's merge input, read as one document snapshot.
///
/// The effective set is exactly the one a merge asks its classifier about, and `revision` is the
/// document revision that same read observed. A merge hands the revision back to
/// [`record_offline_merge`], so a document that moved while the model answered refuses the whole
/// merge instead of applying verdicts about a state that no longer exists.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MergeInput {
    /// Rules that are effective right now, in projection order.
    pub effective: Vec<EffectiveRule>,
    /// Revision of the document this snapshot read; `0` when no document exists.
    pub revision: u64,
}

/// Reads the input one offline merge classifies, together with the revision it was read at.
///
/// The two halves come from one load, so the effective set and the revision always describe the
/// same document state. A scope with no document answers an empty set at revision `0`.
pub async fn read_merge_input(
    root: &Path,
    scope: &str,
    workspace_id: &str,
) -> Result<MergeInput, CandidatesError> {
    let path = candidate_path(root, scope)?;
    Ok(match load(&path, scope, workspace_id).await? {
        Some(document) => MergeInput {
            effective: effective_set_of(&document).effective,
            revision: document.file_revision,
        },
        None => MergeInput::default(),
    })
}

/// Appends one offline merge and approves the candidates it applies.
///
/// This is the one entry that approves without a per-candidate human decision, so it approves only
/// what the caller states and records the whole statement in the same write:
///
/// - every applied id must be a candidate this scope holds in [`CandidateState::Pending`]. An id the
///   scope does not hold is [`CandidatesRefusal::UnknownCandidate`]; an id a human or an earlier
///   merge already decided is [`CandidatesRefusal::DecisionConflict`]; an id both applied and
///   proposed by one plan is [`CandidatesRefusal::PlanConflict`]. Every refusal writes nothing;
/// - a plan may not make one rule text effective twice: an applied candidate whose text another
///   candidate already holds in force, or whose text another candidate of the same plan also
///   applies, is [`CandidatesRefusal::DuplicateRuleText`] for the whole plan, so no merge record is
///   written and every candidate the plan names keeps the state it had;
/// - the record states the model id, the source revision and the control generation the caller
///   passed, so an audit reader can tell which classification produced which rule without this
///   store resolving or comparing any of them;
/// - the caller states the document revision it classified ([`read_merge_input`]). A document that
///   moved since - a candidate recorded, decided or merged by somebody else - refuses the whole
///   merge with [`CandidatesRefusal::SourceRevisionChanged`], so no verdict about a state that no
///   longer exists is applied and no candidate is removed by the refusal;
/// - the call is idempotent by `merge_id`: the same id with the same plan answers
///   [`CandidatesOutcome::Replayed`] and writes nothing, while the same id with a different plan is
///   refused with [`CandidatesRefusal::MergeIdConflict`];
/// - an empty plan records nothing and creates nothing; a plan naming candidates in a scope with no
///   document is [`CandidatesRefusal::UnknownCandidate`], so a merge never creates the store.
///
/// Applied candidates are leaved at [`CandidateState::Approved`] with `decided_at_revision` set to
/// the file revision this write produced. Nothing here injects, projects or writes a file other than
/// this store's own document.
pub async fn record_offline_merge(
    root: &Path,
    scope: &str,
    workspace_id: &str,
    control_generation: u64,
    model_id: &str,
    source_revision: &str,
    plan: &OfflineMergePlan,
    expected_revision: u64,
) -> Result<CandidatesOutcome, CandidatesError> {
    let path = candidate_path(root, scope)?;
    if let Some(refusal) = merge_plan_refusal(plan, model_id, source_revision) {
        return Ok(CandidatesOutcome::Rejected(refusal));
    }
    if plan.applied.is_empty() && plan.proposals.is_empty() {
        // A merge of nothing is a call that states the current revision: it creates nothing and
        // writes nothing, and every candidate it names stays exactly as it was.
        return Ok(match load(&path, scope, workspace_id).await? {
            Some(document) => CandidatesOutcome::Replayed {
                revision: document.file_revision,
            },
            None => CandidatesOutcome::Replayed { revision: 0 },
        });
    }
    if load(&path, scope, workspace_id).await?.is_none() {
        return Ok(CandidatesOutcome::Rejected(
            CandidatesRefusal::UnknownCandidate,
        ));
    }
    let _lock = JsonFileStore.acquire_cross_process_lock(&path).await?;
    let Some(mut document) = load(&path, scope, workspace_id).await? else {
        return Ok(CandidatesOutcome::Rejected(
            CandidatesRefusal::UnknownCandidate,
        ));
    };
    if let Some(stored) = document
        .merges
        .iter()
        .find(|stored| stored.merge_id == plan.merge_id)
    {
        return Ok(match merge_matches(stored, plan, control_generation, model_id, source_revision) {
            true => CandidatesOutcome::Replayed {
                revision: document.file_revision,
            },
            false => CandidatesOutcome::Rejected(CandidatesRefusal::MergeIdConflict),
        });
    }
    // The document the plan describes is the one this caller classified. If it moved - a candidate
    // recorded, decided or merged by somebody else - every verdict in the plan is about a state the
    // document no longer holds, so the whole merge is refused. The refusal writes nothing and
    // removes nothing: each candidate keeps exactly the state the concurrent writer left.
    if document.file_revision != expected_revision {
        return Ok(CandidatesOutcome::Rejected(
            CandidatesRefusal::SourceRevisionChanged,
        ));
    }
    if let Some(refusal) = merge_state_refusal(&document, plan) {
        return Ok(CandidatesOutcome::Rejected(refusal));
    }
    if let Some(refusal) = merge_text_refusal(&document, plan) {
        return Ok(CandidatesOutcome::Rejected(refusal));
    }
    let decided_at_revision = document
        .file_revision
        .checked_add(1)
        .ok_or_else(|| CandidatesError::CounterOverflow {
            path: path.to_path_buf(),
        })?;
    let Some(merge_seq) = document
        .merges
        .last()
        .map(|stored| stored.merge_seq)
        .unwrap_or(0)
        .checked_add(1)
    else {
        return Err(CandidatesError::CounterOverflow {
            path: path.to_path_buf(),
        });
    };
    for candidate_id in &plan.applied {
        let index = document
            .candidates
            .iter()
            .position(|candidate| &candidate.candidate_id == candidate_id)
            .expect("the plan was verified against this document");
        document.candidates[index].state = CandidateState::Approved;
        document.candidates[index].decided_at_revision = Some(decided_at_revision);
    }
    document.merges.push(StoredOfflineMerge {
        schema_version: OFFLINE_MERGE_SCHEMA_VERSION,
        merge_seq,
        merge_id: plan.merge_id.clone(),
        model_id: model_id.to_string(),
        source_revision: source_revision.to_string(),
        control_generation,
        applied: plan.applied.clone(),
        proposals: plan.proposals.clone(),
        rolled_back_by: None,
    });
    document.control_generation = control_generation;
    let revision = write_document(&path, &mut document).await?;
    debug_assert_eq!(revision, decided_at_revision);
    Ok(CandidatesOutcome::Applied { revision })
}

/// Rolls one offline merge back and returns every candidate it applied to pending.
///
/// The rollback appends a compensating record and annotates the merge it undoes with that record's
/// `merge_seq`; it never removes a record and never rewrites an audit fact. Every candidate the
/// merge applied returns to [`CandidateState::Pending`] with no decision revision, so it leaves the
/// effective set and may be decided - or merged - again.
///
/// A second rollback of the same merge answers [`CandidatesOutcome::Replayed`] and writes nothing. A
/// merge id this scope does not hold is [`CandidatesRefusal::MergeNotFound`], and naming a rollback
/// record itself is [`CandidatesRefusal::RollbackNotAllowed`]: a rollback is not a merge and cannot
/// be undone in turn.
pub async fn rollback_offline_merge(
    root: &Path,
    scope: &str,
    workspace_id: &str,
    merge_id: &str,
) -> Result<CandidatesOutcome, CandidatesError> {
    let path = candidate_path(root, scope)?;
    if load(&path, scope, workspace_id).await?.is_none() {
        return Ok(CandidatesOutcome::Rejected(
            CandidatesRefusal::MergeNotFound,
        ));
    }
    let _lock = JsonFileStore.acquire_cross_process_lock(&path).await?;
    let Some(mut document) = load(&path, scope, workspace_id).await? else {
        return Ok(CandidatesOutcome::Rejected(
            CandidatesRefusal::MergeNotFound,
        ));
    };
    let Some(index) = document
        .merges
        .iter()
        .position(|stored| stored.merge_id == merge_id)
    else {
        return Ok(CandidatesOutcome::Rejected(
            CandidatesRefusal::MergeNotFound,
        ));
    };
    let record = document.merges[index].clone();
    if record.merge_id.ends_with(ROLLBACK_MERGE_SUFFIX) {
        return Ok(CandidatesOutcome::Rejected(
            CandidatesRefusal::RollbackNotAllowed,
        ));
    }
    if record.rolled_back_by.is_some() {
        return Ok(CandidatesOutcome::Replayed {
            revision: document.file_revision,
        });
    }
    let Some(rollback_seq) = document
        .merges
        .last()
        .map(|stored| stored.merge_seq)
        .unwrap_or(0)
        .checked_add(1)
    else {
        return Err(CandidatesError::CounterOverflow {
            path: path.to_path_buf(),
        });
    };
    for candidate_id in &record.applied {
        let Some(candidate) = document
            .candidates
            .iter_mut()
            .find(|candidate| &candidate.candidate_id == candidate_id)
        else {
            // A candidate the log names but the document lost is a corrupt document, not a
            // rollback this store can perform halfway: refuse and leave every byte as it is.
            return Err(CandidatesError::CheckpointMismatch {
                path: path.to_path_buf(),
            });
        };
        if candidate.origin.is_human() {
            // A rollback undoes approvals a merge made. A rule a human typed was approved by the
            // human, not by a merge, so no rollback record can take it out of force - even if one
            // somehow named it.
            continue;
        }
        if candidate.state == CandidateState::Approved {
            // A rollback undoes a merge's own approval, never a decision a human took after it: a
            // revoked or rejected rule keeps its decision, because both are terminal here.
            candidate.state = CandidateState::Pending;
            candidate.decided_at_revision = None;
        }
    }
    document.merges[index].rolled_back_by = Some(rollback_seq);
    document.merges.push(StoredOfflineMerge {
        schema_version: OFFLINE_MERGE_SCHEMA_VERSION,
        merge_seq: rollback_seq,
        merge_id: format!("{merge_id}{ROLLBACK_MERGE_SUFFIX}"),
        model_id: record.model_id.clone(),
        source_revision: record.source_revision.clone(),
        control_generation: record.control_generation,
        applied: record.applied.clone(),
        proposals: Vec::new(),
        rolled_back_by: None,
    });
    let revision = write_document(&path, &mut document).await?;
    Ok(CandidatesOutcome::Applied { revision })
}

/// Reads the offline-merge audit log of one scope, in append order.
///
/// A scope with no document, or one whose log is empty, answers an empty list.
pub async fn read_merges(
    root: &Path,
    scope: &str,
    workspace_id: &str,
) -> Result<Vec<StoredOfflineMerge>, CandidatesError> {
    let path = candidate_path(root, scope)?;
    Ok(load(&path, scope, workspace_id)
        .await?
        .map(|document| document.merges)
        .unwrap_or_default())
}

/// The last merge that named each candidate of one scope.
///
/// The log is append-only and ordered by `merge_seq`, so one plain scan keeps the newest statement
/// per candidate: the merge whose `applied` list or proposal list named it. A rollback record is an
/// undo, not a merge that touched a rule, so it is skipped - the candidate keeps naming the merge
/// that applied or proposed it, which is the merge a surface can actually undo.
///
/// A scope with no document answers an empty map and creates nothing. A document this build cannot
/// verify is an error, never an empty map: "no merge touched this" and "this log cannot be read"
/// are different facts, and a surface renders them differently.
pub async fn read_last_merge_ids(
    root: &Path,
    scope: &str,
    workspace_id: &str,
) -> Result<BTreeMap<String, String>, CandidatesError> {
    let path = candidate_path(root, scope)?;
    let Some(document) = load(&path, scope, workspace_id).await? else {
        return Ok(BTreeMap::new());
    };
    let mut last: BTreeMap<String, String> = BTreeMap::new();
    for record in &document.merges {
        if record.merge_id.ends_with(ROLLBACK_MERGE_SUFFIX) {
            continue;
        }
        let proposed = record
            .proposals
            .iter()
            .map(|proposal| &proposal.candidate_id);
        for candidate_id in record.applied.iter().chain(proposed) {
            last.insert(candidate_id.clone(), record.merge_id.clone());
        }
    }
    Ok(last)
}

/// The refusal one merge plan earns before it can be recorded, if any.
fn merge_plan_refusal(
    plan: &OfflineMergePlan,
    model_id: &str,
    source_revision: &str,
) -> Option<CandidatesRefusal> {
    let too_long = plan.merge_id.is_empty()
        || plan.merge_id.len() > MAX_MERGE_ID_BYTES
        || plan.applied.len() + plan.proposals.len() > MAX_MERGE_ENTRIES
        || plan
            .applied
            .iter()
            .any(|candidate_id| candidate_id.len() > MAX_CANDIDATE_ID_BYTES)
        || plan.proposals.iter().any(|proposal| {
            proposal.candidate_id.len() > MAX_CANDIDATE_ID_BYTES
                || proposal.reason_code.is_empty()
                || proposal.reason_code.len() > MAX_MERGE_REASON_BYTES
        })
        || model_id.len() > MAX_MODEL_ID_BYTES
        || source_revision.len() > MAX_SOURCE_REVISION_BYTES;
    match too_long {
        true => Some(CandidatesRefusal::RecordTooLarge),
        false => None,
    }
}

/// Whether one stored record already states exactly this plan and these audit facts.
fn merge_matches(
    stored: &StoredOfflineMerge,
    plan: &OfflineMergePlan,
    control_generation: u64,
    model_id: &str,
    source_revision: &str,
) -> bool {
    stored.applied == plan.applied
        && stored.proposals == plan.proposals
        && stored.control_generation == control_generation
        && stored.model_id == model_id
        && stored.source_revision == source_revision
}

/// Whether one plan can be applied to one loaded document.
///
/// Every candidate the plan names - applied or proposed - must still be
/// [`CandidateState::Pending`]. A candidate that is already decided belongs to the record that
/// decided it: re-describing it under a new merge would write an audit entry claiming a state the
/// document does not hold, so a changed plan over a decided candidate is
/// [`CandidatesRefusal::DecisionConflict`] instead.
fn merge_state_refusal(
    document: &CandidatesDocument,
    plan: &OfflineMergePlan,
) -> Option<CandidatesRefusal> {
    let state_of = |candidate_id: &str| {
        document
            .candidates
            .iter()
            .find(|candidate| candidate.candidate_id == candidate_id)
            .map(|candidate| candidate.state)
    };
    for candidate_id in &plan.applied {
        match state_of(candidate_id) {
            None => return Some(CandidatesRefusal::UnknownCandidate),
            Some(CandidateState::Pending) => {}
            Some(_) => return Some(CandidatesRefusal::DecisionConflict),
        }
    }
    for proposal in &plan.proposals {
        match state_of(&proposal.candidate_id) {
            None => return Some(CandidatesRefusal::UnknownCandidate),
            Some(CandidateState::Pending) => {}
            Some(_) => return Some(CandidatesRefusal::DecisionConflict),
        }
        if plan.applied.contains(&proposal.candidate_id) {
            return Some(CandidatesRefusal::PlanConflict);
        }
    }
    None
}

/// The effective candidate that already holds `rule_text`, if one does.
///
/// One rule text is effective at most once per scope, whatever provenance proposed it: a
/// `candidate_id` covers the provenance as well as the text, so one rule a prompt and an answer both
/// propose is two ids and would otherwise become two effective copies of one rule.
///
/// The comparison is byte-exact. A text that differs in case, spacing or length is a different rule
/// and is approved like any other, so this never swallows a legitimate approval; and a document
/// written before this check may already hold duplicates, which are read exactly as stored rather
/// than repaired. `exempt` names the candidate being decided, because a candidate never conflicts
/// with itself.
fn effective_text_holder<'a>(
    candidates: &'a [StoredCandidate],
    rule_text: &str,
    exempt: Option<&str>,
) -> Option<&'a StoredCandidate> {
    candidates.iter().find(|stored| {
        Some(stored.candidate_id.as_str()) != exempt
            && stored.state == CandidateState::Approved
            && stored.rule_text == rule_text
    })
}

/// Whether one merge plan would make one rule text effective more than once.
///
/// [`merge_state_refusal`] has already established that every applied candidate of the plan exists
/// and is pending, so this only compares text: against the scope's effective set, and among the
/// plan's own candidates, because one batch applying two copies of one text is the same defect as
/// two batches doing it.
fn merge_text_refusal(
    document: &CandidatesDocument,
    plan: &OfflineMergePlan,
) -> Option<CandidatesRefusal> {
    let mut in_plan: Vec<&str> = Vec::new();
    for candidate_id in &plan.applied {
        let candidate = document
            .candidates
            .iter()
            .find(|candidate| &candidate.candidate_id == candidate_id)
            .expect("the plan was verified against this document");
        let already_effective =
            effective_text_holder(&document.candidates, &candidate.rule_text, Some(candidate_id))
                .is_some();
        if already_effective || in_plan.contains(&candidate.rule_text.as_str()) {
            return Some(CandidatesRefusal::DuplicateRuleText);
        }
        in_plan.push(candidate.rule_text.as_str());
    }
    None
}

/// Hashes the opaque scope into the one file name this store owns.
fn candidate_path(root: &Path, scope: &str) -> Result<PathBuf, CandidatesError> {
    if scope.is_empty() {
        return Err(CandidatesError::EmptyScope);
    }
    let digest = Sha256::digest(scope.as_bytes());
    Ok(root
        .join(RULES_CANDIDATES_DIRECTORY)
        .join(format!("{digest:x}.json")))
}

/// The content-addressed id of one candidate.
///
/// Every component is absorbed length-prefixed, so two different payloads cannot produce the same
/// byte stream by concatenation.
fn content_digest(rule_text: &str, provenance: &[CandidateProvenance]) -> String {
    fn absorb(hasher: &mut Sha256, bytes: &[u8]) {
        hasher.update((bytes.len() as u64).to_le_bytes());
        hasher.update(bytes);
    }
    let mut hasher = Sha256::new();
    absorb(&mut hasher, b"rules-candidate-v1");
    absorb(&mut hasher, rule_text.as_bytes());
    for identity in provenance {
        absorb(&mut hasher, identity.source_kind.code().as_bytes());
        absorb(&mut hasher, identity.session_id.as_bytes());
        absorb(&mut hasher, &(identity.turn_index as u64).to_le_bytes());
        absorb(&mut hasher, identity.turn_id.as_bytes());
        absorb(&mut hasher, identity.message_id.as_bytes());
        absorb(&mut hasher, identity.revision.as_bytes());
    }
    format!("cand-{:x}", hasher.finalize())
}

/// Computes the checkpoint over the canonical bytes of the documented fields.
fn checkpoint(document: &CandidatesDocument) -> Result<String, CandidatesError> {
    let body = CheckpointBody {
        schema_version: document.schema_version,
        scope: &document.scope,
        workspace_id: &document.workspace_id,
        control_generation: document.control_generation,
        candidates: &document.candidates,
        increments: &document.increments,
        merges: &document.merges,
    };
    let bytes = serde_json::to_vec(&body).map_err(CandidatesError::Encode)?;
    let digest = Sha256::digest(&bytes);
    Ok(format!("{digest:x}"))
}

/// Whether one stored origin is the default one, which is written without its key.
///
/// It takes a reference because serde's `skip_serializing_if` passes one, and it is a free function
/// rather than a method on [`CandidateOrigin`] so the type itself stays a plain `Copy` value.
fn origin_is_ai(origin: &CandidateOrigin) -> bool {
    origin.is_ai()
}

/// The refusal one proposed candidate earns before it can be recorded, if any.
fn record_refusal(pending: &PendingCandidate) -> Option<CandidatesRefusal> {
    let too_long = pending.candidate_id.len() > MAX_CANDIDATE_ID_BYTES
        || pending.rule_text.len() > MAX_RULE_TEXT_BYTES
        || pending.rule_text.trim().is_empty()
        || pending.provenance.len() > MAX_PROVENANCE_ENTRIES
        || pending.provenance.iter().any(|identity| {
            identity.session_id.len() > MAX_PROVENANCE_ID_BYTES
                || identity.turn_id.len() > MAX_PROVENANCE_ID_BYTES
                || identity.message_id.len() > MAX_PROVENANCE_ID_BYTES
                || identity.revision.len() > MAX_PROVENANCE_ID_BYTES
                || identity.message_id.trim().is_empty()
        })
        || pending.conflict_target_ids.len() > MAX_CONFLICT_TARGETS
        || pending
            .conflict_target_ids
            .iter()
            .any(|target| target.len() > MAX_PROVENANCE_ID_BYTES);
    match too_long {
        true => Some(CandidatesRefusal::RecordTooLarge),
        false => None,
    }
}

/// Whether one JSON object carries a field name this build does not know.
fn has_unknown_field(object: &serde_json::Map<String, Value>, known: &[&str]) -> bool {
    object
        .keys()
        .any(|key| !known.iter().any(|known| known == key))
}

/// Whether the body carries a field name this build does not know, at every level it understands.
///
/// It is checked before decoding so an unknown field is its own refusal instead of being folded
/// into a malformed-document error; `deny_unknown_fields` stays on the types as the second line of
/// defence.
fn body_has_unknown_field(value: &Value) -> bool {
    let Some(document) = value.as_object() else {
        return false;
    };
    if has_unknown_field(document, &DOCUMENT_FIELDS) {
        return true;
    }
    let candidates = document
        .get("candidates")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    for candidate in candidates {
        let Some(candidate) = candidate.as_object() else {
            continue;
        };
        if has_unknown_field(candidate, &CANDIDATE_FIELDS) {
            return true;
        }
        let provenance = candidate
            .get("provenance")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or_default();
        if provenance.iter().any(|identity| {
            identity
                .as_object()
                .map(|identity| has_unknown_field(identity, &PROVENANCE_FIELDS))
                .unwrap_or(false)
        }) {
            return true;
        }
    }
    let increments = document
        .get("increments")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    if increments.iter().any(|increment| {
        increment
            .as_object()
            .map(|increment| has_unknown_field(increment, &INCREMENT_FIELDS))
            .unwrap_or(false)
    }) {
        return true;
    }
    let merges = document
        .get("merges")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    merges.iter().any(|entry| {
        let Some(entry) = entry.as_object() else {
            return false;
        };
        if has_unknown_field(entry, &MERGE_FIELDS) {
            return true;
        }
        entry
            .get("proposals")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or_default()
            .iter()
            .any(|proposal| {
                proposal
                    .as_object()
                    .map(|proposal| has_unknown_field(proposal, &MERGE_PROPOSAL_FIELDS))
                    .unwrap_or(false)
            })
    })
}

/// Decodes, validates and checkpoint-checks one document.
async fn load(
    path: &Path,
    scope: &str,
    workspace_id: &str,
) -> Result<Option<CandidatesDocument>, CandidatesError> {
    let value = match JsonFileStore.read_optional::<Value>(path).await {
        Ok(value) => value,
        Err(JsonFileStoreError::Deserialize { path, source }) => {
            return Err(CandidatesError::CorruptRecord { path, source })
        }
        Err(error) => return Err(CandidatesError::Storage(error)),
    };
    let Some(value) = value else {
        return Ok(None);
    };
    // The declared version is read first and refused before the body is parsed, so a future,
    // foreign or unversioned document is reported as an unsupported version and never as a
    // malformed one, and a body field this build does not know is reported as such instead of
    // being ignored.
    let declared = value
        .get("schema_version")
        .and_then(Value::as_u64)
        .and_then(|version| u32::try_from(version).ok())
        .unwrap_or(NO_DECLARED_VERSION);
    if declared != RULES_CANDIDATES_SCHEMA_VERSION {
        return Err(CandidatesError::SchemaUnsupported {
            path: path.to_path_buf(),
            version: declared,
        });
    }
    if body_has_unknown_field(&value) {
        return Err(CandidatesError::UnknownField {
            path: path.to_path_buf(),
        });
    }
    let document: CandidatesDocument =
        serde_json::from_value(value).map_err(|source| CandidatesError::CorruptRecord {
            path: path.to_path_buf(),
            source,
        })?;
    if document.schema_version != RULES_CANDIDATES_SCHEMA_VERSION {
        return Err(CandidatesError::SchemaUnsupported {
            path: path.to_path_buf(),
            version: document.schema_version,
        });
    }
    if document.scope != scope {
        return Err(CandidatesError::ScopeMismatch {
            path: path.to_path_buf(),
        });
    }
    // The document is bound to the workspace it was created for: one scope never serves two
    // workspaces, not even for a read.
    if document.workspace_id != workspace_id {
        return Err(CandidatesError::DocumentWorkspaceMismatch {
            path: path.to_path_buf(),
        });
    }
    if document.checkpoint_digest != checkpoint(&document)? {
        return Err(CandidatesError::CheckpointMismatch {
            path: path.to_path_buf(),
        });
    }
    Ok(Some(document))
}

/// Advances the revision, refreshes the checkpoint and replaces the document atomically.
async fn write_document(
    path: &Path,
    document: &mut CandidatesDocument,
) -> Result<u64, CandidatesError> {
    let revision = document
        .file_revision
        .checked_add(1)
        .ok_or_else(|| CandidatesError::CounterOverflow {
            path: path.to_path_buf(),
        })?;
    document.file_revision = revision;
    document.checkpoint_digest = checkpoint(document)?;
    JsonFileStore.write_atomic_strict(path, document).await?;
    Ok(revision)
}

/// A fresh document for one scope and workspace.
fn new_document(scope: &str, workspace_id: &str, control_generation: u64) -> CandidatesDocument {
    CandidatesDocument {
        schema_version: RULES_CANDIDATES_SCHEMA_VERSION,
        scope: scope.to_string(),
        workspace_id: workspace_id.to_string(),
        control_generation,
        candidates: Vec::new(),
        increments: Vec::new(),
        merges: Vec::new(),
        file_revision: 0,
        checkpoint_digest: String::new(),
    }
}

/// The snapshot one loaded document reads as.
impl CandidatesDocument {
    fn into_snapshot(self) -> CandidateSnapshot {
        CandidateSnapshot {
            schema_version: self.schema_version,
            scope: self.scope,
            workspace_id: self.workspace_id,
            control_generation: self.control_generation,
            candidates: self.candidates,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::collections::BTreeSet;
    use tempfile::TempDir;

    /// The workspace the candidates belong to; the scope is the composite rules scope.
    const WORKSPACE: &str = "workspace-a";
    const SCOPE: &str = "workspace-a::worktree-x";
    const MODEL: &str = "model-1";
    const GENERATION: u64 = 7;

    fn temp_root() -> TempDir {
        tempfile::tempdir().expect("temporary root")
    }

    fn revision() -> String {
        "a".repeat(64)
    }

    fn prompt_identity(turn_index: usize) -> CandidateProvenance {
        CandidateProvenance::prompt(
            "session-1",
            turn_index,
            format!("turn-{turn_index}"),
            format!("message-{turn_index}"),
            revision(),
        )
    }

    fn answer_identity(answer_id: &str) -> CandidateProvenance {
        CandidateProvenance::answer("session-1", answer_id)
    }

    fn candidate(rule_text: &str) -> PendingCandidate {
        PendingCandidate::content_addressed(
            rule_text,
            vec![prompt_identity(0)],
            Vec::new(),
        )
    }

    fn scoped_path(root: &Path, scope: &str) -> PathBuf {
        root.join(RULES_CANDIDATES_DIRECTORY)
            .join(format!("{:x}.json", Sha256::digest(scope.as_bytes())))
    }

    async fn bytes(path: &Path) -> Vec<u8> {
        tokio::fs::read(path).await.expect("read document bytes")
    }

    async fn document(root: &Path, scope: &str) -> Value {
        JsonFileStore
            .read_optional::<Value>(&scoped_path(root, scope))
            .await
            .expect("read document")
            .expect("document exists")
    }

    async fn write_document(root: &Path, scope: &str, document: &Value) {
        JsonFileStore
            .write_atomic_strict(&scoped_path(root, scope), document)
            .await
            .expect("write document");
    }

    fn applied(outcome: CandidatesOutcome) -> u64 {
        match outcome {
            CandidatesOutcome::Applied { revision } => revision,
            other => panic!("expected an applied outcome, observed {other:?}"),
        }
    }

    fn replayed(outcome: CandidatesOutcome) -> u64 {
        match outcome {
            CandidatesOutcome::Replayed { revision } => revision,
            other => panic!("expected a replayed outcome, observed {other:?}"),
        }
    }

    fn refusal(outcome: CandidatesOutcome) -> CandidatesRefusal {
        match outcome {
            CandidatesOutcome::Rejected(refusal) => refusal,
            other => panic!("expected a refusal, observed {other:?}"),
        }
    }

    async fn record(root: &Path, candidates: &[PendingCandidate]) -> CandidatesOutcome {
        record_pending_candidates(
            root,
            SCOPE,
            WORKSPACE,
            GENERATION,
            MODEL,
            "source-revision-1",
            candidates,
        )
        .await
        .expect("record candidates")
    }

    async fn stored(root: &Path) -> CandidateSnapshot {
        read_candidates(root, SCOPE, WORKSPACE)
            .await
            .expect("read candidates")
            .expect("the document exists")
    }

    async fn decide(
        root: &Path,
        candidate_id: &str,
        decision: CandidateDecision,
    ) -> CandidatesOutcome {
        decide_candidate(root, SCOPE, WORKSPACE, candidate_id, decision)
            .await
            .expect("decide candidate")
    }

    async fn effective(root: &Path) -> Vec<(String, String)> {
        read_effective(root, SCOPE, WORKSPACE)
            .await
            .expect("read effective candidates")
    }

    /// Blocks the regression where a recorded candidate is effective, or where an approval is only
    /// a flag on a document nobody reads: a fresh store holds one candidate, it is pending, and the
    /// effective set is empty.
    #[tokio::test]
    async fn a_recorded_candidate_is_pending_and_nothing_is_effective() {
        let root = temp_root();
        let proposed = candidate("run the focused test first");

        let revision = applied(record(root.path(), &[proposed.clone()]).await);

        assert_eq!(revision, 1, "the first write is the first revision");
        let snapshot = stored(root.path()).await;
        assert_eq!(snapshot.schema_version, RULES_CANDIDATES_SCHEMA_VERSION);
        assert_eq!(snapshot.scope, SCOPE);
        assert_eq!(snapshot.workspace_id, WORKSPACE);
        assert_eq!(snapshot.control_generation, GENERATION);
        assert_eq!(snapshot.candidates.len(), 1);
        let stored_candidate = &snapshot.candidates[0];
        assert_eq!(stored_candidate.candidate_id, proposed.candidate_id);
        assert_eq!(stored_candidate.rule_text, proposed.rule_text);
        assert_eq!(stored_candidate.state, CandidateState::Pending);
        assert_eq!(stored_candidate.decided_at_revision, None);
        assert_eq!(stored_candidate.source_kind, CandidateSourceKind::Prompt);
        assert_eq!(stored_candidate.model_id, MODEL);
        assert_eq!(stored_candidate.source_revision, "source-revision-1");
        assert_eq!(stored_candidate.control_generation, GENERATION);
        assert!(
            stored_candidate.candidate_id.starts_with("cand-"),
            "the id is a content digest, never a counter: {}",
            stored_candidate.candidate_id
        );
        assert!(
            effective(root.path()).await.is_empty(),
            "nothing is effective before a human approves it"
        );
    }

    /// Blocks the regression where a re-delivered generation is stored twice, and the one where a
    /// changed rule silently replaces a candidate a human may already have seen.
    #[tokio::test]
    async fn an_identical_record_is_a_no_op_and_a_changed_payload_is_refused() {
        let root = temp_root();
        let proposed = candidate("run the focused test first");
        let revision = applied(record(root.path(), &[proposed.clone()]).await);

        // The same payload again: no write at all, so even the revision does not move.
        assert_eq!(replayed(record(root.path(), &[proposed.clone()]).await), revision);
        let unchanged = bytes(&scoped_path(root.path(), SCOPE)).await;
        assert_eq!(bytes(&scoped_path(root.path(), SCOPE)).await, unchanged);

        // The same id with a different sentence is a different candidate and never overwrites the
        // stored one.
        let changed = PendingCandidate {
            candidate_id: proposed.candidate_id.clone(),
            rule_text: "a sentence nobody reviewed".to_string(),
            provenance: proposed.provenance.clone(),
            conflict_target_ids: Vec::new(),
        };
        assert_eq!(
            refusal(record(root.path(), &[changed]).await),
            CandidatesRefusal::DuplicateCandidateConflict
        );
        assert_eq!(
            bytes(&scoped_path(root.path(), SCOPE)).await,
            unchanged,
            "a refused record writes nothing"
        );
        assert_eq!(stored(root.path()).await.candidates[0].rule_text, proposed.rule_text);

        // A changed provenance under one id is refused the same way.
        let rewidened = PendingCandidate {
            candidate_id: proposed.candidate_id.clone(),
            rule_text: proposed.rule_text.clone(),
            provenance: vec![answer_identity("answer-1")],
            conflict_target_ids: Vec::new(),
        };
        assert_eq!(
            refusal(record(root.path(), &[rewidened]).await),
            CandidatesRefusal::DuplicateCandidateConflict
        );
        assert_eq!(bytes(&scoped_path(root.path(), SCOPE)).await, unchanged);
    }

    /// Blocks the regression where an approval is not what makes a rule effective, and the one
    /// where a rejected proposal still reaches the effective set.
    #[tokio::test]
    async fn an_approval_makes_a_candidate_effective_and_a_rejection_keeps_it_out() {
        let root = temp_root();
        let approved = candidate("run the focused test first");
        let rejected = candidate("rewrite every file you touch");
        applied(record(root.path(), &[approved.clone(), rejected.clone()]).await);

        let decided = applied(
            decide(root.path(), &approved.candidate_id, CandidateDecision::Approve).await,
        );
        assert_eq!(decided, 2, "a decision is its own revision");
        applied(decide(root.path(), &rejected.candidate_id, CandidateDecision::Reject).await);

        let snapshot = stored(root.path()).await;
        let approved_state = &snapshot.candidates[0];
        let rejected_state = &snapshot.candidates[1];
        assert_eq!(approved_state.state, CandidateState::Approved);
        assert_eq!(
            approved_state.decided_at_revision,
            Some(decided),
            "the decision records the revision it was taken at"
        );
        assert_eq!(rejected_state.state, CandidateState::Rejected);
        assert_eq!(
            approved_state.model_id, MODEL,
            "a decision never rewrites the acceptance facts"
        );
        assert_eq!(
            effective(root.path()).await,
            vec![(approved.candidate_id.clone(), approved.rule_text.clone())],
            "only the approval is effective"
        );

        // An id this scope does not hold is its own refusal.
        assert_eq!(
            refusal(decide(root.path(), "cand-unknown", CandidateDecision::Approve).await),
            CandidatesRefusal::CandidateNotFound
        );
    }

    /// Blocks a decision that can be moved: an approved candidate is not silently withdrawn and a
    /// rejected one is not silently revived, while repeating the same decision writes nothing.
    #[tokio::test]
    async fn a_decision_is_final_in_both_directions() {
        let root = temp_root();
        let approved = candidate("run the focused test first");
        let rejected = candidate("rewrite every file you touch");
        applied(record(root.path(), &[approved.clone(), rejected.clone()]).await);
        let approved_at = applied(
            decide(root.path(), &approved.candidate_id, CandidateDecision::Approve).await,
        );
        let rejected_at = applied(
            decide(root.path(), &rejected.candidate_id, CandidateDecision::Reject).await,
        );
        let decided_bytes = bytes(&scoped_path(root.path(), SCOPE)).await;

        assert_eq!(
            replayed(decide(root.path(), &approved.candidate_id, CandidateDecision::Approve).await),
            rejected_at,
            "approving twice is the already-satisfied answer and writes nothing"
        );
        assert_eq!(
            replayed(decide(root.path(), &rejected.candidate_id, CandidateDecision::Reject).await),
            rejected_at
        );
        assert_eq!(bytes(&scoped_path(root.path(), SCOPE)).await, decided_bytes);

        assert_eq!(
            refusal(decide(root.path(), &approved.candidate_id, CandidateDecision::Reject).await),
            CandidatesRefusal::DecisionConflict,
            "an approval is not silently withdrawn"
        );
        assert_eq!(
            refusal(decide(root.path(), &rejected.candidate_id, CandidateDecision::Approve).await),
            CandidatesRefusal::DecisionConflict,
            "a rejection is terminal and never revived"
        );
        assert_eq!(
            bytes(&scoped_path(root.path(), SCOPE)).await,
            decided_bytes,
            "a contradictory decision writes nothing"
        );
        assert_eq!(
            stored(root.path()).await.candidates[0].decided_at_revision,
            Some(approved_at)
        );
    }

    /// Blocks one scope's document being read as another scope's, and a foreign workspace being
    /// served by the document it does not belong to.
    #[tokio::test]
    async fn the_document_is_bound_to_its_scope_and_workspace() {
        let root = temp_root();
        applied(record(root.path(), &[candidate("run the focused test first")]).await);
        let stored_bytes = bytes(&scoped_path(root.path(), SCOPE)).await;

        assert_eq!(
            read_candidates(root.path(), "other-scope::worktree-x", WORKSPACE)
                .await
                .expect("an absent document is not an error"),
            None,
            "another scope reads its own absent document"
        );
        let foreign = read_candidates(root.path(), SCOPE, "workspace-b")
            .await
            .expect_err("the document belongs to another workspace");
        assert_eq!(foreign.code(), "document_workspace_mismatch");
        assert_eq!(
            record_pending_candidates(
                root.path(),
                SCOPE,
                "workspace-b",
                GENERATION,
                MODEL,
                "source-revision-1",
                &[candidate("another rule")]
            )
            .await
            .expect_err("a foreign workspace cannot write here")
            .code(),
            "document_workspace_mismatch"
        );
        assert_eq!(
            bytes(&scoped_path(root.path(), SCOPE)).await,
            stored_bytes,
            "a refused workspace writes nothing"
        );

        // A document written under its own scope name is refused by the store that hashes the
        // requested scope into a different file: it is a different file, so it is simply absent.
        assert_eq!(
            read_candidates(root.path(), SCOPE, WORKSPACE)
                .await
                .expect("the own document reads")
                .expect("the document exists")
                .candidates
                .len(),
            1
        );
    }

    /// Blocks a store that repairs, truncates or replaces what it cannot verify, and one that would
    /// act on a document it only partly understands.
    #[tokio::test]
    async fn a_document_this_build_cannot_verify_is_refused_and_never_rewritten() {
        let root = temp_root();
        applied(record(root.path(), &[candidate("run the focused test first")]).await);
        let path = scoped_path(root.path(), SCOPE);

        // Control: the intact document does record, so a no-write assertion below cannot pass
        // because the write path was never reached.
        assert_eq!(applied(record(root.path(), &[candidate("a second rule")]).await), 2);

        let mut tampered = document(root.path(), SCOPE).await;
        tampered["checkpoint_digest"] = json!("9".repeat(64));
        write_document(root.path(), SCOPE, &tampered).await;
        let tampered_bytes = bytes(&path).await;
        assert_eq!(
            read_candidates(root.path(), SCOPE, WORKSPACE)
                .await
                .expect_err("a mismatched checkpoint is refused")
                .code(),
            "checkpoint_mismatch"
        );
        assert_eq!(bytes(&path).await, tampered_bytes);

        let mut widened = document(root.path(), SCOPE).await;
        widened["answers"] = json!([{ "answer_id": "answer-1", "value": "user text" }]);
        write_document(root.path(), SCOPE, &widened).await;
        let widened_bytes = bytes(&path).await;
        assert_eq!(
            read_candidates(root.path(), SCOPE, WORKSPACE)
                .await
                .expect_err("an unknown field is its own refusal")
                .code(),
            "unknown_field"
        );
        assert_eq!(bytes(&path).await, widened_bytes);

        let mut newest = document(root.path(), SCOPE).await;
        newest["schema_version"] = json!(RULES_CANDIDATES_SCHEMA_VERSION + 1);
        write_document(root.path(), SCOPE, &newest).await;
        let newest_bytes = bytes(&path).await;
        assert_eq!(
            read_candidates(root.path(), SCOPE, WORKSPACE)
                .await
                .expect_err("a future version is refused before the body is parsed")
                .code(),
            "schema_unsupported"
        );
        assert_eq!(bytes(&path).await, newest_bytes);

        tokio::fs::write(&path, b"{ not json").await.unwrap();
        let corrupt = bytes(&path).await;
        assert_eq!(
            read_candidates(root.path(), SCOPE, WORKSPACE)
                .await
                .expect_err("unparseable bytes are refused")
                .code(),
            "corrupt_record"
        );
        assert_eq!(bytes(&path).await, corrupt);
    }

    /// Blocks losing the facts a later approval has to check: the identities a candidate cites, the
    /// control generation, the model id and the source revision all survive a reopen.
    #[tokio::test]
    async fn provenance_and_the_acceptance_facts_survive_a_reload() {
        let root = temp_root();
        let proposed = PendingCandidate::content_addressed(
            "prefer the human's own answer over the prompt",
            vec![prompt_identity(1), answer_identity("answer-1")],
            vec!["rule-1".to_string()],
        );
        applied(record(root.path(), &[proposed.clone()]).await);
        let before = stored(root.path()).await;

        // A second store instance over the same root reads the identical facts.
        let reopened = read_candidates(root.path(), SCOPE, WORKSPACE)
            .await
            .expect("reopen the store")
            .expect("the document exists");
        assert_eq!(reopened, before);
        let stored_candidate = &reopened.candidates[0];
        assert_eq!(stored_candidate.provenance, proposed.provenance);
        assert_eq!(
            stored_candidate.source_kind,
            CandidateSourceKind::Answer,
            "a candidate citing an answer is classified by that answer"
        );
        assert_eq!(
            stored_candidate.provenance[0].source_kind,
            CandidateSourceKind::Prompt
        );
        assert_eq!(
            stored_candidate.provenance[1].source_kind,
            CandidateSourceKind::Answer
        );
        assert_eq!(stored_candidate.conflict_target_ids, vec!["rule-1".to_string()]);
        assert_eq!(stored_candidate.control_generation, GENERATION);
        assert_eq!(stored_candidate.model_id, MODEL);
        assert_eq!(stored_candidate.source_revision, "source-revision-1");
    }

    /// Blocks a read, a decision or an empty record creating the store root, a document or a lock
    /// file for a scope that holds nothing.
    #[tokio::test]
    async fn an_unused_scope_creates_nothing() {
        let root = temp_root();
        let missing = root.path().join("never-written");

        assert_eq!(
            read_candidates(&missing, SCOPE, WORKSPACE).await.expect("read"),
            None
        );
        assert_eq!(
            refusal(decide(&missing, "cand-unknown", CandidateDecision::Approve).await),
            CandidatesRefusal::CandidateNotFound,
            "a decision on a scope with no document is its own refusal, not a written document"
        );
        assert!(effective(&missing).await.is_empty());
        assert!(!missing.exists(), "a read must not create the store root");

        // An empty record list is a call that changes nothing, not a document.
        assert_eq!(
            replayed(record(&missing, &[]).await),
            0,
            "recording nothing states the empty revision"
        );
        let path = scoped_path(&missing, SCOPE);
        assert!(!path.exists(), "an empty record must not create a document");
        assert!(
            !path.parent().expect("the document has a parent").exists(),
            "an empty record must not create the store directory"
        );
    }

    /// Blocks an unbounded record flowing into the document: every bounded field is refused before
    /// a byte is written, so a huge value cannot become a stored candidate a projection has to
    /// carry.
    #[tokio::test]
    async fn a_record_beyond_the_documented_bounds_is_refused() {
        let root = temp_root();
        applied(record(root.path(), &[candidate("run the focused test first")]).await);
        let unchanged = bytes(&scoped_path(root.path(), SCOPE)).await;

        let oversized_text = PendingCandidate::content_addressed(
            "x".repeat(MAX_RULE_TEXT_BYTES + 1),
            vec![prompt_identity(0)],
            Vec::new(),
        );
        assert_eq!(
            refusal(record(root.path(), &[oversized_text]).await),
            CandidatesRefusal::RecordTooLarge
        );
        assert_eq!(bytes(&scoped_path(root.path(), SCOPE)).await, unchanged);

        let too_many_identities = PendingCandidate::content_addressed(
            "a rule citing everything",
            (0..=MAX_PROVENANCE_ENTRIES).map(prompt_identity).collect(),
            Vec::new(),
        );
        assert_eq!(
            refusal(record(root.path(), &[too_many_identities]).await),
            CandidatesRefusal::RecordTooLarge
        );
        let blank =
            PendingCandidate::content_addressed("   ", vec![prompt_identity(0)], Vec::new());
        assert_eq!(
            refusal(record(root.path(), &[blank]).await),
            CandidatesRefusal::RecordTooLarge,
            "a blank rule is not a candidate"
        );
        assert_eq!(bytes(&scoped_path(root.path(), SCOPE)).await, unchanged);
    }

    /// Blocks the document becoming a second transcript: it holds identities and the model's
    /// derived rule text only, and its field set is exactly the documented one.
    #[tokio::test]
    async fn the_document_stores_identities_and_derived_rule_text_only() {
        let root = temp_root();
        applied(record(root.path(), &[candidate("run the focused test first")]).await);
        let stored = document(root.path(), SCOPE).await;

        // `serde_json::Value` keeps an object's keys sorted, so the *set* is what a reader can
        // assert; the written order is the struct's own field order, which the checkpoint and the
        // round trip through the typed document already pin.
        let fields: BTreeSet<&str> = stored
            .as_object()
            .expect("the document is an object")
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(
            fields,
            BTreeSet::from([
                "schema_version",
                "scope",
                "workspace_id",
                "control_generation",
                "candidates",
                "increments",
                "merges",
                "file_revision",
                "checkpoint_digest",
            ]),
            "the document carries exactly the documented fields and nothing else"
        );
        assert_eq!(
            stored["increments"],
            json!([]),
            "a document with no classification yet carries an empty, present log"
        );
        assert_eq!(
            stored["merges"],
            json!([]),
            "a document with no offline merge yet carries an empty, present log"
        );
        let candidate = &stored["candidates"][0];
        let candidate_fields: BTreeSet<&str> = candidate
            .as_object()
            .expect("the candidate is an object")
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(
            candidate_fields,
            BTreeSet::from([
                "candidate_id",
                "rule_text",
                "provenance",
                "source_kind",
                "conflict_target_ids",
                "control_generation",
                "model_id",
                "source_revision",
                "state",
            ]),
            "a pending candidate carries exactly the documented fields"
        );
        let identity_fields: BTreeSet<&str> = candidate["provenance"][0]
            .as_object()
            .expect("the identity is an object")
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(
            identity_fields,
            BTreeSet::from([
                "source_kind",
                "session_id",
                "turn_index",
                "turn_id",
                "message_id",
                "revision",
            ]),
            "an identity is an identity: no text, no question, no path"
        );
        assert_eq!(candidate["state"], json!("pending"));
        assert_eq!(
            candidate.get("decided_at_revision"),
            None,
            "a pending candidate records no decision"
        );

        // The module's public surface is a closed set: no clear, delete, purge or expiry path may
        // appear without failing this pin.
        let source = include_str!("workspace_intelligence_rules_candidate_store.rs");
        let production = source.split("#[cfg(test)]").next().unwrap();
        for forbidden in ["fn clear", "fn delete", "fn purge", "fn forget"] {
            assert!(
                !production.contains(forbidden),
                "the store must not be able to drop a record: {forbidden}"
            );
        }
        assert_eq!(CANDIDATE_RECORD_SCHEMA_VERSION, 1);
        assert_eq!(RULES_CANDIDATES_DIRECTORY, "rules-candidates");
    }

    async fn increments(root: &Path) -> Vec<StoredDedupIncrement> {
        read_increments(root, SCOPE, WORKSPACE)
            .await
            .expect("read the dedup log")
    }

    async fn record_increments(root: &Path, increments: &[DedupIncrement]) -> CandidatesOutcome {
        record_dedup_increments(
            root,
            SCOPE,
            WORKSPACE,
            MODEL,
            "source-revision-1",
            increments,
        )
        .await
        .expect("record the dedup log")
    }

    async fn effective_set(root: &Path) -> EffectiveRuleSet {
        read_effective_set(root, SCOPE, WORKSPACE)
            .await
            .expect("read the effective set")
    }

    fn verdict_of(candidate_id: &str, verdict: DedupVerdict) -> DedupIncrement {
        DedupIncrement {
            candidate_id: candidate_id.to_string(),
            verdict,
        }
    }

    /// Blocks the dedup log being a mutable field: a later verdict is appended, and every byte of
    /// the earlier increment stays exactly as it was stored.
    #[tokio::test]
    async fn an_increment_is_appended_and_never_rewrites_the_log() {
        let root = temp_root();
        let first = candidate("run the focused test first");
        let second = candidate("prefer the answer over the prompt");
        applied(record(root.path(), &[first.clone(), second.clone()]).await);

        let revision = applied(
            record_increments(
                root.path(),
                &[verdict_of(&first.candidate_id, DedupVerdict::Unique)],
            )
            .await,
        );
        assert_eq!(revision, 2, "an append is one revision");
        let stored_before = document(root.path(), SCOPE).await;
        let first_increment = stored_before["increments"][0].clone();
        assert_eq!(first_increment["increment_seq"], json!(1));
        assert_eq!(first_increment["schema_version"], json!(DEDUP_INCREMENT_SCHEMA_VERSION));
        assert_eq!(first_increment["verdict"], json!({ "kind": "unique" }));
        assert_eq!(first_increment["model_id"], json!(MODEL));
        assert_eq!(first_increment["source_revision"], json!("source-revision-1"));

        let revision = applied(
            record_increments(
                root.path(),
                &[verdict_of(
                    &first.candidate_id,
                    DedupVerdict::DuplicateOf(second.candidate_id.clone()),
                )],
            )
            .await,
        );
        assert_eq!(revision, 3);
        let stored_after = document(root.path(), SCOPE).await;
        assert_eq!(
            stored_after["increments"][0], first_increment,
            "the earlier increment is never rewritten, renumbered or removed"
        );
        assert_eq!(
            stored_after["increments"][1]["increment_seq"],
            json!(2),
            "the sequence is monotonic"
        );
        assert_eq!(
            stored_after["increments"][1]["verdict"],
            json!({ "kind": "duplicate_of", "target": second.candidate_id })
        );
        let log = increments(root.path()).await;
        assert_eq!(log.len(), 2);
    }

    /// Blocks a re-delivered classification from growing the log: the identical statement is the
    /// already-satisfied answer and writes nothing.
    #[tokio::test]
    async fn an_identical_increment_is_a_no_op() {
        let root = temp_root();
        let proposed = candidate("run the focused test first");
        applied(record(root.path(), &[proposed.clone()]).await);
        let statement = verdict_of(&proposed.candidate_id, DedupVerdict::Unique);
        let revision =
            applied(record_increments(root.path(), std::slice::from_ref(&statement)).await);
        let stored = bytes(&scoped_path(root.path(), SCOPE)).await;

        assert_eq!(
            replayed(record_increments(root.path(), &[statement.clone()]).await),
            revision
        );
        assert_eq!(
            bytes(&scoped_path(root.path(), SCOPE)).await,
            stored,
            "an identical verdict writes nothing at all"
        );
        assert_eq!(increments(root.path()).await.len(), 1);

        // A different model classifies again: a different statement, so it is appended.
        applied(
            record_dedup_increments(
                root.path(),
                SCOPE,
                WORKSPACE,
                "model-2",
                "source-revision-1",
                std::slice::from_ref(&statement),
            )
            .await
            .expect("record with another model"),
        );
        assert_eq!(
            increments(root.path()).await.len(),
            2,
            "the same verdict from another model is its own statement"
        );
    }

    /// Blocks a verdict about a candidate or a target this scope does not hold from entering the
    /// log: it is refused and nothing is written.
    #[tokio::test]
    async fn a_verdict_naming_an_unknown_candidate_is_refused() {
        let root = temp_root();
        let proposed = candidate("run the focused test first");
        applied(record(root.path(), &[proposed.clone()]).await);
        let stored = bytes(&scoped_path(root.path(), SCOPE)).await;

        assert_eq!(
            refusal(
                record_increments(
                    root.path(),
                    &[verdict_of("cand-unknown", DedupVerdict::Unique)],
                )
                .await
            ),
            CandidatesRefusal::UnknownCandidate
        );
        assert_eq!(
            refusal(
                record_increments(
                    root.path(),
                    &[verdict_of(
                        &proposed.candidate_id,
                        DedupVerdict::DuplicateOf("cand-unknown".to_string()),
                    )],
                )
                .await
            ),
            CandidatesRefusal::UnknownVerdictTarget
        );
        assert_eq!(
            bytes(&scoped_path(root.path(), SCOPE)).await,
            stored,
            "a refused verdict writes nothing"
        );
        assert!(
            increments(root.path()).await.is_empty(),
            "a refused verdict appends nothing"
        );

        // A scope with no document has no candidate to name either, and nothing is created.
        let absent = root.path().join("never-written");
        assert_eq!(
            refusal(
                record_increments(&absent, &[verdict_of("cand-1", DedupVerdict::Unique)]).await,
            ),
            CandidatesRefusal::UnknownCandidate
        );
        assert!(!absent.exists(), "a refused verdict must not create the store");
    }

    /// Blocks the fold misreading the log: the later verdict for one candidate is the one that
    /// counts, and a duplicate or an equivalent of an approved rule is retired as a proposal while
    /// the approved rule keeps its place. A verdict is a statement about a proposal, never a way to
    /// remove a rule a human put in force.
    #[tokio::test]
    async fn a_later_verdict_wins_and_a_duplicate_is_retired_as_a_proposal() {
        let root = temp_root();
        let original = candidate("run the focused test first");
        let duplicate = candidate("always run the focused test before the whole suite");
        let equivalent = candidate("prefer the focused test to the full suite");
        applied(
            record(
                root.path(),
                &[original.clone(), duplicate.clone(), equivalent.clone()],
            )
            .await,
        );
        applied(decide(root.path(), &original.candidate_id, CandidateDecision::Approve).await);
        applied(decide(root.path(), &duplicate.candidate_id, CandidateDecision::Approve).await);
        applied(decide(root.path(), &equivalent.candidate_id, CandidateDecision::Approve).await);

        // The first classification saw them all as unique; the second recognises the duplicates.
        record_increments(
            root.path(),
            &[
                verdict_of(&original.candidate_id, DedupVerdict::Unique),
                verdict_of(&duplicate.candidate_id, DedupVerdict::Unique),
                verdict_of(&equivalent.candidate_id, DedupVerdict::Unique),
            ],
        )
        .await;
        assert_eq!(
            effective_set(root.path()).await.effective.len(),
            3,
            "three unique approvals are three effective rules"
        );
        record_increments(
            root.path(),
            &[
                verdict_of(
                    &duplicate.candidate_id,
                    DedupVerdict::DuplicateOf(original.candidate_id.clone()),
                ),
                verdict_of(
                    &equivalent.candidate_id,
                    DedupVerdict::EquivalentTo(original.candidate_id.clone()),
                ),
            ],
        )
        .await;

        let folded = effective_set(root.path()).await;
        assert_eq!(
            folded.effective.len(),
            3,
            "a verdict never removes an approved rule: all three stay in force"
        );
        assert!(
            folded.retired.is_empty(),
            "the later verdicts are about approved rules, and an approved rule is never retired"
        );
        assert_eq!(
            read_effective(root.path(), SCOPE, WORKSPACE)
                .await
                .expect("read effective")
                .len(),
            3,
            "the plain effective read agrees with the fold"
        );

        // The later verdict for one candidate is the one that counts, and it is the proposal it
        // retires: withdrawing both approvals leaves the duplicate a proposal again.
        applied(decide(root.path(), &duplicate.candidate_id, CandidateDecision::Revoke).await);
        applied(decide(root.path(), &equivalent.candidate_id, CandidateDecision::Revoke).await);
        let folded = effective_set(root.path()).await;
        assert_eq!(
            folded.effective,
            vec![EffectiveRule {
                candidate_id: original.candidate_id.clone(),
                rule_text: original.rule_text.clone(),
            }],
            "only the rule nobody withdrew restates itself"
        );
        assert!(
            folded.retired.is_empty(),
            "a withdrawn rule is decided, not a retired proposal"
        );
    }

    /// Blocks a conflict being read as a merge: a conflicting candidate retires nothing, approves
    /// nothing, and leaves the stored rule exactly as it was.
    #[tokio::test]
    async fn a_conflict_retires_nothing_and_approves_nothing() {
        let root = temp_root();
        let existing = candidate("run the focused test first");
        let conflicting = candidate("never run a focused test on its own");
        let pending_other = candidate("a rule nobody decided yet");
        applied(
            record(
                root.path(),
                &[existing.clone(), conflicting.clone(), pending_other.clone()],
            )
            .await,
        );
        applied(decide(root.path(), &existing.candidate_id, CandidateDecision::Approve).await);
        record_increments(
            root.path(),
            &[verdict_of(
                &conflicting.candidate_id,
                DedupVerdict::ConflictsWith(vec![existing.candidate_id.clone()]),
            )],
        )
        .await;

        let folded = effective_set(root.path()).await;
        assert_eq!(folded.effective.len(), 1, "the existing rule is untouched");
        assert!(
            folded.retired.is_empty(),
            "a conflict retires nothing and does not hide it"
        );
        let snapshot = stored(root.path()).await;
        assert_eq!(
            snapshot.candidates[1].state,
            CandidateState::Pending,
            "a verdict never approves: the conflicting candidate stays pending"
        );
        assert_eq!(
            snapshot.candidates[2].state,
            CandidateState::Pending,
            "a rule with no verdict is not effective either"
        );

        // Once a human approves it, both rules are effective: the conflict is a fact for a human to
        // resolve, not something the store merges.
        applied(decide(root.path(), &conflicting.candidate_id, CandidateDecision::Approve).await);
        assert_eq!(effective_set(root.path()).await.effective.len(), 2);
    }

    /// Blocks a duplicate of a rule that is not effective retiring anything: the fold only retires
    /// against a rule a human already approved.
    #[tokio::test]
    async fn a_duplicate_of_a_pending_rule_retires_nothing() {
        let root = temp_root();
        let pending_original = candidate("run the focused test first");
        let approved_copy = candidate("always run the focused test first");
        applied(
            record(
                root.path(),
                &[pending_original.clone(), approved_copy.clone()],
            )
            .await,
        );
        applied(decide(root.path(), &approved_copy.candidate_id, CandidateDecision::Approve).await);
        record_increments(
            root.path(),
            &[verdict_of(
                &approved_copy.candidate_id,
                DedupVerdict::DuplicateOf(pending_original.candidate_id.clone()),
            )],
        )
        .await;

        let folded = effective_set(root.path()).await;
        assert_eq!(
            folded.effective.len(),
            1,
            "an approval is not retired by a rule that is not effective"
        );
        assert!(folded.retired.is_empty());
    }

    /// Blocks a dedup verdict undoing a human decision: an approved rule is never removed from the
    /// effective set by a classifier, and a duplicate of one stays a proposal.
    #[tokio::test]
    async fn a_dedup_verdict_never_retires_an_approved_rule() {
        let root = temp_root();
        let original = candidate("run the focused test first");
        let duplicate = candidate("always run the focused test before the whole suite");
        applied(record(root.path(), &[original.clone(), duplicate.clone()]).await);
        applied(decide(root.path(), &original.candidate_id, CandidateDecision::Approve).await);
        record_increments(
            root.path(),
            &[verdict_of(
                &duplicate.candidate_id,
                DedupVerdict::DuplicateOf(original.candidate_id.clone()),
            )],
        )
        .await;

        let folded = effective_set(root.path()).await;
        assert_eq!(
            folded.effective,
            vec![EffectiveRule {
                candidate_id: original.candidate_id.clone(),
                rule_text: original.rule_text.clone(),
            }],
            "the approved rule stays in force whatever a classifier says"
        );
        assert_eq!(
            folded
                .retired
                .iter()
                .map(|rule| rule.candidate_id.as_str())
                .collect::<Vec<_>>(),
            vec![duplicate.candidate_id.as_str()],
            "the duplicate is reported as a retired proposal, never applied"
        );
        assert_eq!(
            folded.retired[0].retired_to, original.candidate_id,
            "the report says which effective rule the proposal restates"
        );
        assert_eq!(folded.retired[0].verdict.code(), "duplicate_of");
        assert_eq!(
            stored(root.path()).await.candidates[1].state,
            CandidateState::Pending,
            "a verdict neither approves a proposal nor rejects it"
        );

        // Even a verdict naming the approved rule itself cannot take it out of force.
        record_increments(
            root.path(),
            &[verdict_of(
                &original.candidate_id,
                DedupVerdict::EquivalentTo(duplicate.candidate_id.clone()),
            )],
        )
        .await;
        assert_eq!(
            effective_set(root.path()).await.effective.len(),
            1,
            "an approval is only ever withdrawn by its human"
        );
    }

    /// Blocks the fold removing an approval: only a manual revoke takes an approved rule out.
    #[tokio::test]
    async fn only_a_manual_revoke_removes_an_approved_rule() {
        let root = temp_root();
        let rule = candidate("run the focused test first");
        applied(record(root.path(), &[rule.clone()]).await);
        applied(decide(root.path(), &rule.candidate_id, CandidateDecision::Approve).await);
        assert_eq!(effective_set(root.path()).await.effective.len(), 1);

        let revision =
            applied(decide(root.path(), &rule.candidate_id, CandidateDecision::Revoke).await);

        let folded = effective_set(root.path()).await;
        assert!(
            folded.effective.is_empty(),
            "the revoked rule leaves the effective set"
        );
        assert!(
            folded.retired.is_empty(),
            "a revoked rule is decided, not a retired proposal"
        );
        assert!(
            read_effective(root.path(), SCOPE, WORKSPACE)
                .await
                .expect("read effective")
                .is_empty(),
            "the plain effective read agrees"
        );
        let record = &stored(root.path()).await.candidates[0];
        assert_eq!(record.state, CandidateState::Revoked);
        assert_eq!(
            record.decided_at_revision,
            Some(revision),
            "the revoke is audited with the revision it was taken at"
        );
        assert_eq!(record.state.code(), "revoked");
    }

    /// Blocks a revoke being revisable: it is terminal, and repeating it writes nothing.
    #[tokio::test]
    async fn a_revoke_is_terminal_and_idempotent() {
        let root = temp_root();
        let rule = candidate("run the focused test first");
        applied(record(root.path(), &[rule.clone()]).await);
        applied(decide(root.path(), &rule.candidate_id, CandidateDecision::Approve).await);
        let revoked_at =
            applied(decide(root.path(), &rule.candidate_id, CandidateDecision::Revoke).await);
        let stored_bytes = bytes(&scoped_path(root.path(), SCOPE)).await;

        assert_eq!(
            replayed(decide(root.path(), &rule.candidate_id, CandidateDecision::Revoke).await),
            revoked_at,
            "a repeated revoke is the already-satisfied answer"
        );
        assert_eq!(
            bytes(&scoped_path(root.path(), SCOPE)).await,
            stored_bytes,
            "a repeated revoke writes nothing at all"
        );
        for decision in [CandidateDecision::Approve, CandidateDecision::Reject] {
            assert_eq!(
                refusal(decide(root.path(), &rule.candidate_id, decision).await),
                CandidatesRefusal::DecisionConflict,
                "{decision:?} must not revive a revoked rule"
            );
            assert_eq!(
                bytes(&scoped_path(root.path(), SCOPE)).await,
                stored_bytes,
                "{decision:?} writes nothing"
            );
        }
        assert_eq!(
            stored(root.path()).await.candidates[0].state,
            CandidateState::Revoked,
            "a revoke is terminal"
        );
    }

    /// Blocks revoking a proposal a human never approved: a revoke withdraws an approval.
    #[tokio::test]
    async fn a_revoke_of_a_pending_candidate_is_refused() {
        let root = temp_root();
        let pending = candidate("run the focused test first");
        let rejected = candidate("rewrite every file you touch");
        applied(record(root.path(), &[pending.clone(), rejected.clone()]).await);
        applied(decide(root.path(), &rejected.candidate_id, CandidateDecision::Reject).await);
        let stored_bytes = bytes(&scoped_path(root.path(), SCOPE)).await;

        for candidate_id in [&pending.candidate_id, &rejected.candidate_id] {
            assert_eq!(
                refusal(decide(root.path(), candidate_id, CandidateDecision::Revoke).await),
                CandidatesRefusal::DecisionConflict,
                "nothing but an approval can be revoked"
            );
        }
        assert_eq!(
            bytes(&scoped_path(root.path(), SCOPE)).await,
            stored_bytes,
            "a refused revoke writes nothing"
        );
        let snapshot = stored(root.path()).await;
        assert_eq!(snapshot.candidates[0].state, CandidateState::Pending);
        assert_eq!(snapshot.candidates[1].state, CandidateState::Rejected);
    }

    /// Blocks a rejected candidate being resurrected by a verdict, and blocks a verdict about a
    /// rejected candidate making anything effective.
    #[tokio::test]
    async fn a_verdict_never_resurrects_a_rejected_candidate() {
        let root = temp_root();
        let rejected = candidate("rewrite every file you touch");
        applied(record(root.path(), &[rejected.clone()]).await);
        applied(decide(root.path(), &rejected.candidate_id, CandidateDecision::Reject).await);
        record_increments(
            root.path(),
            &[verdict_of(&rejected.candidate_id, DedupVerdict::Unique)],
        )
        .await;

        let folded = effective_set(root.path()).await;
        assert!(folded.effective.is_empty(), "a rejection is a decision, not a hint");
        assert!(folded.retired.is_empty());
        assert_eq!(
            stored(root.path()).await.candidates[0].state,
            CandidateState::Rejected
        );
    }

    /// Blocks a dedup log the store cannot verify being read or folded: a tampered increment, an
    /// unknown increment field and a future version are all refused with the bytes untouched.
    #[tokio::test]
    async fn a_log_this_build_cannot_verify_is_refused() {
        let root = temp_root();
        let proposed = candidate("run the focused test first");
        applied(record(root.path(), &[proposed.clone()]).await);
        record_increments(
            root.path(),
            &[verdict_of(&proposed.candidate_id, DedupVerdict::Unique)],
        )
        .await;
        let path = scoped_path(root.path(), SCOPE);

        let mut tampered = document(root.path(), SCOPE).await;
        tampered["increments"][0]["verdict"] =
            json!({ "kind": "duplicate_of", "target": "cand-x" });
        write_document(root.path(), SCOPE, &tampered).await;
        let tampered_bytes = bytes(&path).await;
        assert_eq!(
            read_increments(root.path(), SCOPE, WORKSPACE)
                .await
                .expect_err("a rewritten increment fails the checkpoint")
                .code(),
            "checkpoint_mismatch"
        );
        assert_eq!(bytes(&path).await, tampered_bytes);

        let mut widened = document(root.path(), SCOPE).await;
        widened["increments"][0]["confidence"] = json!(0.9);
        write_document(root.path(), SCOPE, &widened).await;
        let widened_bytes = bytes(&path).await;
        assert_eq!(
            read_increments(root.path(), SCOPE, WORKSPACE)
                .await
                .expect_err("an unknown increment field is its own refusal")
                .code(),
            "unknown_field"
        );
        assert_eq!(bytes(&path).await, widened_bytes);

        let mut newest = document(root.path(), SCOPE).await;
        newest["schema_version"] = json!(RULES_CANDIDATES_SCHEMA_VERSION + 1);
        write_document(root.path(), SCOPE, &newest).await;
        let newest_bytes = bytes(&path).await;
        assert_eq!(
            read_effective_set(root.path(), SCOPE, WORKSPACE)
                .await
                .expect_err("a future version is refused before the body is parsed")
                .code(),
            "schema_unsupported"
        );
        assert_eq!(bytes(&path).await, newest_bytes);
    }

    /// One merge plan over the fixtures: what it applies and what it leaves as a proposal.
    fn plan(merge_id: &str, applied: &[&str], proposals: &[(&str, &str)]) -> OfflineMergePlan {
        OfflineMergePlan {
            merge_id: merge_id.to_owned(),
            applied: applied.iter().map(|id| (*id).to_owned()).collect(),
            proposals: proposals
                .iter()
                .map(|(candidate_id, reason_code)| OfflineMergeProposal {
                    candidate_id: (*candidate_id).to_owned(),
                    reason_code: (*reason_code).to_owned(),
                })
                .collect(),
        }
    }

    async fn record_merge(root: &Path, plan: &OfflineMergePlan) -> CandidatesOutcome {
        record_offline_merge(
            root,
            SCOPE,
            WORKSPACE,
            GENERATION,
            MODEL,
            "source-revision-1",
            plan,
            read_merge_input(root, SCOPE, WORKSPACE)
                .await
                .expect("the merge input reads")
                .revision,
        )
        .await
        .expect("record offline merge")
    }

    async fn merges(root: &Path) -> Vec<StoredOfflineMerge> {
        read_merges(root, SCOPE, WORKSPACE)
            .await
            .expect("read the merge log")
    }

    async fn state_of(root: &Path, candidate_id: &str) -> (CandidateState, Option<u64>) {
        let snapshot = stored(root).await;
        let candidate = snapshot
            .candidates
            .iter()
            .find(|candidate| candidate.candidate_id == candidate_id)
            .expect("the candidate is stored");
        (candidate.state, candidate.decided_at_revision)
    }

    /// Blocks the regression where a conflict-free merge is applied without an audit record, or
    /// where the audit record loses the model, the source revision or the control generation: the
    /// applied rule becomes effective and the log states the whole fact, reload after reload.
    #[tokio::test]
    async fn an_offline_merge_applies_and_audits_what_it_states() {
        let root = temp_root();
        let unique = candidate("run the focused test first");
        let conflicting = candidate("prefer e2e tests");
        applied(
            record(
                root.path(),
                &[unique.clone(), conflicting.clone()],
            )
            .await,
        );

        let merged = plan(
            "merge-1",
            &[unique.candidate_id.as_str()],
            &[(conflicting.candidate_id.as_str(), "conflicts_with")],
        );
        let revision = applied(record_merge(root.path(), &merged).await);

        assert_eq!(revision, 2, "one write records both candidates, one writes the merge");
        assert_eq!(
            state_of(root.path(), &unique.candidate_id).await,
            (CandidateState::Approved, Some(revision)),
            "the applied candidate is approved at the revision the merge wrote"
        );
        assert_eq!(
            state_of(root.path(), &conflicting.candidate_id).await,
            (CandidateState::Pending, None),
            "a proposal stays pending and keeps no decision revision"
        );
        assert_eq!(
            effective(root.path()).await,
            vec![(unique.candidate_id.clone(), unique.rule_text.clone())],
            "only the applied rule is effective"
        );

        let log = merges(root.path()).await;
        assert_eq!(log.len(), 1);
        let entry = &log[0];
        assert_eq!(entry.schema_version, OFFLINE_MERGE_SCHEMA_VERSION);
        assert_eq!(entry.merge_seq, 1, "the log starts at one");
        assert_eq!(entry.merge_id, "merge-1");
        assert_eq!(entry.model_id, MODEL);
        assert_eq!(entry.source_revision, "source-revision-1");
        assert_eq!(entry.control_generation, GENERATION);
        assert_eq!(entry.applied, vec![unique.candidate_id.clone()]);
        assert_eq!(
            entry.proposals,
            vec![OfflineMergeProposal {
                candidate_id: conflicting.candidate_id.clone(),
                reason_code: "conflicts_with".to_owned(),
            }]
        );
        assert_eq!(entry.rolled_back_by, None, "the merge is in force");
    }

    /// Blocks the regression where a merge states verdicts about a document that moved while the
    /// model answered: the write is refused, nothing is applied, no merge is recorded and no
    /// candidate is removed.
    #[tokio::test]
    async fn a_merge_refuses_a_document_that_moved_after_the_snapshot_it_classified() {
        let root = temp_root();
        let unique = candidate("run the focused test first");
        let arrived = candidate("prefer unit tests");
        applied(record(root.path(), &[unique.clone()]).await);
        let classified_at = read_merge_input(root.path(), SCOPE, WORKSPACE)
            .await
            .expect("the merge input reads")
            .revision;

        // A concurrent generation records one more proposal after the snapshot was read.
        applied(record(root.path(), &[arrived.clone()]).await);
        let path = scoped_path(root.path(), SCOPE);
        let before = bytes(&path).await;

        let outcome = record_offline_merge(
            root.path(),
            SCOPE,
            WORKSPACE,
            GENERATION,
            MODEL,
            "source-revision-1",
            &plan("merge-moved", &[unique.candidate_id.as_str()], &[]),
            classified_at,
        )
        .await
        .expect("the store answers");

        assert_eq!(
            outcome,
            CandidatesOutcome::Rejected(CandidatesRefusal::SourceRevisionChanged)
        );
        assert_eq!(
            bytes(&path).await,
            before,
            "a refused merge writes nothing at all"
        );
        assert_eq!(
            state_of(root.path(), &unique.candidate_id).await,
            (CandidateState::Pending, None),
            "the candidate it would have applied stays pending"
        );
        assert_eq!(
            state_of(root.path(), &arrived.candidate_id).await,
            (CandidateState::Pending, None),
            "the candidate that arrived meanwhile is not removed"
        );
        assert!(
            merges(root.path()).await.is_empty(),
            "no audit record is written for a refused merge"
        );
    }
    /// Blocks the regression where a retried merge is recorded twice, and the one where a changed
    /// plan under one id silently rewrites the audit of the first.
    #[tokio::test]
    async fn an_offline_merge_is_idempotent_for_the_same_plan_and_refused_for_a_changed_one() {
        let root = temp_root();
        let unique = candidate("run the focused test first");
        applied(record(root.path(), &[unique.clone()]).await);
        let merged = plan("merge-1", &[unique.candidate_id.as_str()], &[]);
        applied(record_merge(root.path(), &merged).await);
        let path = scoped_path(root.path(), SCOPE);
        let settled = bytes(&path).await;

        assert_eq!(
            replayed(record_merge(root.path(), &merged).await),
            2,
            "the identical plan is already recorded and states the same revision"
        );
        assert_eq!(bytes(&path).await, settled, "a replay writes nothing");

        let changed = plan("merge-1", &[], &[(unique.candidate_id.as_str(), "unique")]);
        assert_eq!(
            refusal(record_merge(root.path(), &changed).await),
            CandidatesRefusal::MergeIdConflict
        );
        assert_eq!(
            bytes(&path).await,
            settled,
            "a changed plan under a recorded id never rewrites the record"
        );
        assert_eq!(merges(root.path()).await.len(), 1);
    }

    /// Blocks the regression where a rollback deletes an audit record, or where the applied rules
    /// stay effective after it.
    #[tokio::test]
    async fn rolling_a_merge_back_returns_its_rules_to_pending_and_out_of_the_effective_set() {
        let root = temp_root();
        let unique = candidate("run the focused test first");
        let other = candidate("prefer unit tests");
        applied(record(root.path(), &[unique.clone(), other.clone()]).await);
        let merged = plan(
            "merge-1",
            &[unique.candidate_id.as_str(), other.candidate_id.as_str()],
            &[],
        );
        applied(record_merge(root.path(), &merged).await);
        assert_eq!(effective(root.path()).await.len(), 2);

        let revision = applied(
            rollback_offline_merge(root.path(), SCOPE, WORKSPACE, "merge-1")
                .await
                .expect("roll the merge back"),
        );

        assert_eq!(revision, 3, "the third write is the rollback");
        for candidate in [&unique, &other] {
            assert_eq!(
                state_of(root.path(), &candidate.candidate_id).await,
                (CandidateState::Pending, None),
                "a rolled-back rule is pending again with no decision revision"
            );
        }
        assert!(
            effective(root.path()).await.is_empty(),
            "a rolled-back rule leaves the effective set"
        );

        let log = merges(root.path()).await;
        assert_eq!(log.len(), 2, "nothing is deleted: the undo is appended");
        assert_eq!(
            log[0].rolled_back_by,
            Some(2),
            "the undo annotates the record it undoes"
        );
        assert_eq!(log[1].merge_seq, 2);
        assert_eq!(log[1].merge_id, "merge-1#rollback");
        assert_eq!(
            log[1].applied,
            vec![unique.candidate_id.clone(), other.candidate_id.clone()],
            "the undo states which rules it returned to pending"
        );
        assert!(log[1].proposals.is_empty());
        assert_eq!(
            log[0].applied,
            vec![unique.candidate_id.clone(), other.candidate_id.clone()],
            "the original audit record keeps its own facts"
        );
    }

    /// Blocks the regression where a repeated rollback appends a second undo record or moves a
    /// candidate a second time.
    #[tokio::test]
    async fn rolling_a_merge_back_twice_is_a_no_op() {
        let root = temp_root();
        let unique = candidate("run the focused test first");
        applied(record(root.path(), &[unique.clone()]).await);
        let applied_plan = plan("merge-1", &[unique.candidate_id.as_str()], &[]);
        applied(record_merge(root.path(), &applied_plan).await);
        applied(
            rollback_offline_merge(root.path(), SCOPE, WORKSPACE, "merge-1")
                .await
                .expect("roll the merge back"),
        );
        let path = scoped_path(root.path(), SCOPE);
        let settled = bytes(&path).await;

        assert_eq!(
            replayed(
                rollback_offline_merge(root.path(), SCOPE, WORKSPACE, "merge-1")
                    .await
                    .expect("the second rollback is settled")
            ),
            3
        );
        assert_eq!(bytes(&path).await, settled, "an already-undone merge writes nothing");
        assert_eq!(merges(root.path()).await.len(), 2);
        assert_eq!(
            refusal(
                rollback_offline_merge(root.path(), SCOPE, WORKSPACE, "merge-1#rollback")
                    .await
                    .expect("a rollback is named")
            ),
            CandidatesRefusal::RollbackNotAllowed
        );
        assert_eq!(bytes(&path).await, settled);
    }

    /// Blocks the regression where an unknown merge id writes a document, and where a scope with no
    /// document is created by a rollback.
    #[tokio::test]
    async fn an_unknown_merge_cannot_be_rolled_back() {
        let root = temp_root();
        let unique = candidate("run the focused test first");
        applied(record(root.path(), &[unique.clone()]).await);
        let path = scoped_path(root.path(), SCOPE);
        let settled = bytes(&path).await;

        assert_eq!(
            refusal(
                rollback_offline_merge(root.path(), SCOPE, WORKSPACE, "merge-absent")
                    .await
                    .expect("an unknown merge is settled")
            ),
            CandidatesRefusal::MergeNotFound
        );
        assert_eq!(bytes(&path).await, settled);

        let absent = temp_root();
        assert_eq!(
            refusal(
                rollback_offline_merge(absent.path(), SCOPE, WORKSPACE, "merge-1")
                    .await
                    .expect("an absent document is settled")
            ),
            CandidatesRefusal::MergeNotFound
        );
        assert!(
            !scoped_path(absent.path(), SCOPE).exists(),
            "a rollback never creates a document"
        );
        assert!(
            read_merges(absent.path(), SCOPE, WORKSPACE)
                .await
                .expect("the empty log reads")
                .is_empty()
        );
    }

    /// Blocks the regression where a merge overrides a human decision, where one plan both applies
    /// and proposes a candidate, and where a merge names a candidate this scope does not hold.
    #[tokio::test]
    async fn a_merge_that_contradicts_the_stored_state_is_refused() {
        let root = temp_root();
        let decided = candidate("prefer unit tests");
        let pending = candidate("prefer e2e tests");
        applied(record(root.path(), &[decided.clone(), pending.clone()]).await);
        applied(decide(root.path(), &decided.candidate_id, CandidateDecision::Reject).await);
        let path = scoped_path(root.path(), SCOPE);
        let settled = bytes(&path).await;

        assert_eq!(
            refusal(
                record_merge(root.path(), &plan("merge-1", &[decided.candidate_id.as_str()], &[]))
                    .await
            ),
            CandidatesRefusal::DecisionConflict,
            "a human decision is never overridden by a merge"
        );
        assert_eq!(bytes(&path).await, settled);

        assert_eq!(
            refusal(
                record_merge(
                    root.path(),
                    &plan(
                        "merge-1",
                        &[pending.candidate_id.as_str()],
                        &[(pending.candidate_id.as_str(), "unique")]
                    )
                )
                .await
            ),
            CandidatesRefusal::PlanConflict
        );
        assert_eq!(bytes(&path).await, settled);

        assert_eq!(
            refusal(record_merge(root.path(), &plan("merge-1", &["cand-absent"], &[])).await),
            CandidatesRefusal::UnknownCandidate
        );
        assert_eq!(bytes(&path).await, settled);
        assert!(merges(root.path()).await.is_empty());
    }

    /// Blocks the regression where a damaged, foreign or future-version document is repaired,
    /// rewritten or read as empty while a merge is being recorded.
    #[tokio::test]
    async fn a_damaged_or_foreign_merge_document_is_refused_and_not_rewritten() {
        let root = temp_root();
        let unique = candidate("run the focused test first");
        applied(record(root.path(), &[unique.clone()]).await);
        let applied_plan = plan("merge-1", &[unique.candidate_id.as_str()], &[]);
        applied(record_merge(root.path(), &applied_plan).await);
        let path = scoped_path(root.path(), SCOPE);

        let mut damaged = document(root.path(), SCOPE).await;
        damaged["merges"][0]["applied"] = json!(["cand-forged"]);
        write_document(root.path(), SCOPE, &damaged).await;
        let damaged_bytes = bytes(&path).await;
        assert_eq!(
            read_merges(root.path(), SCOPE, WORKSPACE)
                .await
                .expect_err("the checkpoint no longer matches")
                .code(),
            "checkpoint_mismatch"
        );
        assert_eq!(bytes(&path).await, damaged_bytes, "nothing is repaired");

        let mut unknown = document(root.path(), SCOPE).await;
        unknown["merges"][0]["reason"] = json!("stated by nobody");
        write_document(root.path(), SCOPE, &unknown).await;
        let unknown_bytes = bytes(&path).await;
        assert_eq!(
            read_merges(root.path(), SCOPE, WORKSPACE)
                .await
                .expect_err("an unknown merge field is refused")
                .code(),
            "unknown_field"
        );
        assert_eq!(bytes(&path).await, unknown_bytes);

        let mut foreign = document(root.path(), SCOPE).await;
        assert!(
            foreign["merges"][0]
                .as_object_mut()
                .expect("the merge record is an object")
                .remove("reason")
                .is_some(),
            "the extra field is removed so this step tests the workspace binding alone"
        );
        foreign["workspace_id"] = json!("workspace-b");
        write_document(root.path(), SCOPE, &foreign).await;
        let foreign_bytes = bytes(&path).await;
        assert_eq!(
            record_offline_merge(
                root.path(),
                SCOPE,
                WORKSPACE,
                GENERATION,
                MODEL,
                "source-revision-1",
                &plan("merge-2", &[], &[(unique.candidate_id.as_str(), "unique")]),
                0,
            )
            .await
            .err()
            .map(|error| error.code()),
            Some("document_workspace_mismatch"),
            "a document bound to another workspace is an error, not a merge"
        );
        assert_eq!(bytes(&path).await, foreign_bytes);

        let mut future = document(root.path(), SCOPE).await;
        future["schema_version"] = json!(RULES_CANDIDATES_SCHEMA_VERSION + 1);
        write_document(root.path(), SCOPE, &future).await;
        let future_bytes = bytes(&path).await;
        assert_eq!(
            read_merges(root.path(), SCOPE, WORKSPACE)
                .await
                .expect_err("a future version is refused before the body is parsed")
                .code(),
            "schema_unsupported"
        );
        assert_eq!(bytes(&path).await, future_bytes);
    }

    /// Blocks the regression where a surface cannot say which merge touched a proposal, where a
    /// rollback is mistaken for the merge that applied a rule, and where a damaged document is read
    /// as "no merge touched anything".
    #[tokio::test]
    async fn the_last_merge_of_each_candidate_is_the_newest_one_that_named_it() {
        let root = temp_root();
        let unique = candidate("run the focused test first");
        let restating = candidate("always run the focused test first");
        let untouched = candidate("prefer unit tests");
        applied(
            record(
                root.path(),
                &[
                    unique.clone(),
                    restating.clone(),
                    untouched.clone(),
                ],
            )
            .await,
        );

        let first = plan(
            "merge-1",
            &[unique.candidate_id.as_str()],
            &[(restating.candidate_id.as_str(), "equivalent_to")],
        );
        applied(record_merge(root.path(), &first).await);
        let last = read_last_merge_ids(root.path(), SCOPE, WORKSPACE)
            .await
            .expect("the last-merge map reads");
        assert_eq!(
            last.get(&unique.candidate_id).map(String::as_str),
            Some("merge-1"),
            "an applied candidate names the merge that applied it"
        );
        assert_eq!(
            last.get(&restating.candidate_id).map(String::as_str),
            Some("merge-1"),
            "a proposal names the merge that proposed it"
        );
        assert_eq!(
            last.get(&untouched.candidate_id),
            None,
            "a candidate no merge named has no merge"
        );

        // A rollback undoes a merge; it is not a merge that touched the rule. The rule keeps
        // naming the merge that applied it, not the undo record.
        applied(
            rollback_offline_merge(root.path(), SCOPE, WORKSPACE, "merge-1")
                .await
                .expect("roll the merge back"),
        );
        assert_eq!(
            read_last_merge_ids(root.path(), SCOPE, WORKSPACE)
                .await
                .expect("the map reads after a rollback")
                .get(&unique.candidate_id)
                .map(String::as_str),
            Some("merge-1"),
            "an undo record is not the merge that touched the candidate"
        );

        let second = plan(
            "merge-2",
            &[unique.candidate_id.as_str()],
            &[(untouched.candidate_id.as_str(), "unclassified")],
        );
        applied(record_merge(root.path(), &second).await);
        let last = read_last_merge_ids(root.path(), SCOPE, WORKSPACE)
            .await
            .expect("the map reads after a second merge");
        assert_eq!(
            last.get(&unique.candidate_id).map(String::as_str),
            Some("merge-2"),
            "the newest merge wins"
        );
        assert_eq!(
            last.get(&restating.candidate_id).map(String::as_str),
            Some("merge-1"),
            "an earlier merge keeps the candidates only it named"
        );
        assert_eq!(
            last.get(&untouched.candidate_id).map(String::as_str),
            Some("merge-2")
        );

        // A document this build cannot verify is an error, never "no merge touched anything".
        let path = scoped_path(root.path(), SCOPE);
        let mut damaged = document(root.path(), SCOPE).await;
        damaged["merges"][0]["applied"] = json!(["cand-forged"]);
        write_document(root.path(), SCOPE, &damaged).await;
        let damaged_bytes = bytes(&path).await;
        assert_eq!(
            read_last_merge_ids(root.path(), SCOPE, WORKSPACE)
                .await
                .expect_err("a damaged log is refused, not read as empty")
                .code(),
            "checkpoint_mismatch"
        );
        assert_eq!(bytes(&path).await, damaged_bytes);
    }

    /// A scope with no document and no log has no last merge for anything, and reads nothing into
    /// existence.
    #[tokio::test]
    async fn a_scope_with_no_merge_log_has_no_last_merge_ids() {
        let root = temp_root();
        assert!(read_last_merge_ids(root.path(), SCOPE, WORKSPACE)
            .await
            .expect("an absent document is an empty map")
            .is_empty());
        assert!(!scoped_path(root.path(), SCOPE).exists(), "nothing is created");
    }

    // ---- Human-written rules --------------------------------------------------------------

    async fn add_human(root: &Path, rule_text: &str) -> CandidatesOutcome {
        append_human_rule(root, SCOPE, WORKSPACE, GENERATION, rule_text)
            .await
            .expect("append a human rule")
    }

    async fn revision_of(root: &Path) -> Value {
        document(root, SCOPE).await["file_revision"].clone()
    }

    async fn candidate_of(root: &Path, candidate_id: &str) -> StoredCandidate {
        stored(root)
            .await
            .candidates
            .into_iter()
            .find(|candidate| candidate.candidate_id == candidate_id)
            .expect("the candidate is stored")
    }

    /// A human rule is effective the moment it is written: no approval, no model and no proposal
    /// step stands between the human and the rule, and the text is kept exactly as typed.
    #[tokio::test]
    async fn a_human_rule_is_approved_and_effective_at_once() {
        let root = temp_root();
        let text = "  Always run the focused test first.  ";

        let revision = applied(add_human(root.path(), text).await);

        assert_eq!(revision, 1, "the first write is the first revision");
        let snapshot = stored(root.path()).await;
        assert_eq!(snapshot.candidates.len(), 1);
        let stored_candidate = &snapshot.candidates[0];
        assert_eq!(
            stored_candidate.rule_text, text,
            "the text is stored verbatim: no trimming, no normalisation"
        );
        assert_eq!(stored_candidate.origin, CandidateOrigin::Human);
        assert_eq!(stored_candidate.source_kind, CandidateSourceKind::Human);
        assert_eq!(stored_candidate.state, CandidateState::Approved);
        assert_eq!(stored_candidate.decided_at_revision, Some(1));
        assert!(
            stored_candidate.provenance.is_empty(),
            "a human rule cites no Session input"
        );
        assert_eq!(stored_candidate.model_id, "", "no model produced it");
        assert_eq!(stored_candidate.candidate_id, content_digest(text, &[]));
        assert_eq!(
            effective(root.path()).await,
            vec![(stored_candidate.candidate_id.clone(), text.to_string())]
        );
    }

    /// One text is one rule: writing the identical rule again is a replay of the same
    /// content-addressed candidate, never a second copy of the text.
    #[tokio::test]
    async fn an_identical_human_rule_is_a_replay() {
        let root = temp_root();
        let text = "prefer the smallest change that works";
        let first = applied(add_human(root.path(), text).await);

        let second = replayed(add_human(root.path(), text).await);

        assert_eq!(second, first, "the replay answers the revision it observed");
        let snapshot = stored(root.path()).await;
        assert_eq!(snapshot.candidates.len(), 1, "one text, one candidate");
        assert_eq!(snapshot.candidates[0].state, CandidateState::Approved);
    }

    /// A blank rule is not a rule: it is refused before any write, so a refusal never creates the
    /// document let alone an approved rule inside it.
    #[tokio::test]
    async fn a_blank_human_rule_is_refused_and_nothing_is_created() {
        let root = temp_root();
        for text in ["", "   ", "\n\t ", " \r\n "] {
            assert_eq!(
                refusal(add_human(root.path(), text).await),
                CandidatesRefusal::BlankRule,
                "text {text:?} is blank"
            );
        }
        assert!(
            !scoped_path(root.path(), SCOPE).exists(),
            "a refusal writes no document"
        );
    }

    /// The length bound is inclusive and a refusal writes nothing at all.
    #[tokio::test]
    async fn an_over_long_human_rule_is_refused_and_writes_nothing() {
        let root = temp_root();
        applied(add_human(root.path(), "keep the suite focused").await);
        let path = scoped_path(root.path(), SCOPE);
        let before = bytes(&path).await;
        let revision_before = revision_of(root.path()).await;

        let over = "x".repeat(MAX_HUMAN_RULE_BYTES + 1);
        assert_eq!(
            refusal(add_human(root.path(), &over).await),
            CandidatesRefusal::HumanRuleTooLong
        );
        assert_eq!(bytes(&path).await, before);
        assert_eq!(revision_of(root.path()).await, revision_before);

        let at_bound = "y".repeat(MAX_HUMAN_RULE_BYTES);
        applied(add_human(root.path(), &at_bound).await);
        assert_eq!(
            candidate_of(root.path(), &content_digest(&at_bound, &[]))
                .await
                .rule_text
                .len(),
            MAX_HUMAN_RULE_BYTES,
            "the bound is inclusive"
        );
    }

    /// Both human caps refuse instead of truncating: a full set stays exactly as written and the
    /// write that would exceed a cap changes no byte.
    #[tokio::test]
    async fn the_human_rule_caps_are_refusals_not_silent_truncation() {
        let root = temp_root();
        for index in 0..MAX_HUMAN_RULES {
            applied(add_human(root.path(), &format!("rule {index}")).await);
        }
        let path = scoped_path(root.path(), SCOPE);
        let before = bytes(&path).await;
        assert_eq!(
            refusal(add_human(root.path(), "one rule too many").await),
            CandidatesRefusal::HumanRuleLimitReached
        );
        assert_eq!(bytes(&path).await, before, "a refusal at the cap writes nothing");
        assert_eq!(
            effective(root.path()).await.len(),
            MAX_HUMAN_RULES,
            "every rule the cap accepted is still effective"
        );

        // The byte cap binds before the count cap once the rules are long: the human set is bounded
        // in bytes as well, because it is the projected section's budget that must hold.
        let root = temp_root();
        let fitting = MAX_HUMAN_RULES_BYTES / MAX_HUMAN_RULE_BYTES;
        for index in 0..fitting {
            let widest = format!("{index:0>4}{}", "z".repeat(MAX_HUMAN_RULE_BYTES - 4));
            assert_eq!(widest.len(), MAX_HUMAN_RULE_BYTES);
            applied(add_human(root.path(), &widest).await);
        }
        let path = scoped_path(root.path(), SCOPE);
        let before = bytes(&path).await;
        assert_eq!(
            refusal(add_human(root.path(), "w").await),
            CandidatesRefusal::HumanRuleLimitReached
        );
        assert_eq!(bytes(&path).await, before);
        assert_eq!(effective(root.path()).await.len(), fitting);
    }

    /// The three caps are chosen so a full human set can never be evicted by the projection's
    /// section budget: the section head, the whole human text and one line of per-rule markdown
    /// overhead all fit inside the projection's 16 KiB projection bound.
    #[test]
    fn the_human_caps_fit_inside_the_projected_section_bound() {
        const PROJECTED_SECTION_BYTES: usize = 16 * 1024;
        const SECTION_HEAD_BYTES: usize = "## Workspace rules".len() + "\n\n".len();
        const LINE_OVERHEAD_BYTES: usize = "- ".len() + "\n".len();
        let worst_case = SECTION_HEAD_BYTES
            + MAX_HUMAN_RULES_BYTES
            + MAX_HUMAN_RULES * LINE_OVERHEAD_BYTES;
        assert!(
            worst_case <= PROJECTED_SECTION_BYTES,
            "a full human set must project: {worst_case} > {PROJECTED_SECTION_BYTES}"
        );
        assert!(MAX_HUMAN_RULE_BYTES <= MAX_RULE_TEXT_BYTES);
        assert!(MAX_HUMAN_RULES > 0);
    }

    /// A verdict can retire a proposal, never a rule a human wrote: the AI candidate restating the
    /// human rule is what becomes a proposal, and the human rule keeps its text and its state.
    #[tokio::test]
    async fn a_dedup_verdict_retires_the_ai_proposal_and_leaves_the_human_rule_intact() {
        let root = temp_root();
        let text = "prefer the smallest change that works";
        applied(add_human(root.path(), text).await);
        let human_id = stored(root.path()).await.candidates[0].candidate_id.clone();
        let proposal = candidate(text);
        applied(record(root.path(), &[proposal.clone()]).await);

        applied(
            record_increments(
                root.path(),
                &[verdict_of(
                    &proposal.candidate_id,
                    DedupVerdict::DuplicateOf(human_id.clone()),
                )],
            )
            .await,
        );

        let set = effective_set(root.path()).await;
        assert_eq!(
            set.effective,
            vec![EffectiveRule {
                candidate_id: human_id.clone(),
                rule_text: text.to_string(),
            }],
            "the human rule is the one effective rule"
        );
        assert_eq!(set.retired.len(), 1);
        assert_eq!(set.retired[0].candidate_id, proposal.candidate_id);
        assert_eq!(set.retired[0].retired_to, human_id);
        assert_eq!(set.retired[0].verdict.code(), "duplicate_of");

        let human = candidate_of(root.path(), &set.effective[0].candidate_id).await;
        assert_eq!(human.origin, CandidateOrigin::Human);
        assert_eq!(human.state, CandidateState::Approved);
        assert_eq!(human.rule_text, text);
        let ai = candidate_of(root.path(), &proposal.candidate_id).await;
        assert_eq!(ai.origin, CandidateOrigin::Ai);
        assert_eq!(ai.state, CandidateState::Pending, "a proposal stays pending");
    }

    /// An offline merge approves proposals and cannot reach a rule a human wrote: naming one is a
    /// decision conflict and writes nothing.
    #[tokio::test]
    async fn an_offline_merge_cannot_name_a_human_rule() {
        let root = temp_root();
        applied(add_human(root.path(), "prefer the smallest change").await);
        let human_id = stored(root.path()).await.candidates[0].candidate_id.clone();
        let proposal = candidate("keep the suite focused");
        applied(record(root.path(), &[proposal.clone()]).await);
        let path = scoped_path(root.path(), SCOPE);
        let before = bytes(&path).await;

        assert_eq!(
            refusal(
                record_merge(
                    root.path(),
                    &plan(
                        "merge-1",
                        &[human_id.as_str(), proposal.candidate_id.as_str()],
                        &[]
                    )
                )
                .await
            ),
            CandidatesRefusal::DecisionConflict
        );
        assert_eq!(bytes(&path).await, before, "the refusal writes nothing");
        assert_eq!(
            candidate_of(root.path(), &human_id).await.state,
            CandidateState::Approved
        );
    }

    /// A rollback undoes a merge's own approvals and stops there: a rule a human wrote keeps its
    /// approval even when it is named by the merge the rollback walks.
    #[tokio::test]
    async fn a_rollback_never_withdraws_a_human_rule() {
        let root = temp_root();
        applied(add_human(root.path(), "prefer the smallest change").await);
        let human_id = stored(root.path()).await.candidates[0].candidate_id.clone();
        let proposal = candidate("keep the suite focused");
        applied(record(root.path(), &[proposal.clone()]).await);
        applied(
            record_merge(
                root.path(),
                &plan("merge-1", &[proposal.candidate_id.as_str()], &[]),
            )
            .await,
        );

        applied(
            rollback_offline_merge(root.path(), SCOPE, WORKSPACE, "merge-1")
                .await
                .expect("rollback the merge"),
        );

        assert_eq!(
            candidate_of(root.path(), &human_id).await.state,
            CandidateState::Approved,
            "the rollback never rewrites a human rule"
        );
        assert_eq!(
            candidate_of(root.path(), &proposal.candidate_id).await.state,
            CandidateState::Pending,
            "the merge's own approval is undone"
        );
        assert_eq!(
            effective(root.path()).await,
            vec![(human_id, "prefer the smallest change".to_string())]
        );
    }

    /// A revoke is terminal for a human rule too: it leaves the effective set and nothing revives
    /// it, so an approval afterwards is a conflict that changes nothing.
    #[tokio::test]
    async fn a_revoked_human_rule_is_terminal() {
        let root = temp_root();
        let text = "prefer the smallest change";
        applied(add_human(root.path(), text).await);
        let human_id = stored(root.path()).await.candidates[0].candidate_id.clone();

        applied(decide(root.path(), &human_id, CandidateDecision::Revoke).await);
        assert!(effective(root.path()).await.is_empty());

        let path = scoped_path(root.path(), SCOPE);
        let before = bytes(&path).await;
        assert_eq!(
            refusal(decide(root.path(), &human_id, CandidateDecision::Approve).await),
            CandidatesRefusal::DecisionConflict
        );
        assert_eq!(bytes(&path).await, before);
        assert!(effective(root.path()).await.is_empty());
        // Writing the same text again is the same candidate, so it is a replay of the revoked one
        // and cannot mint a second, approved copy of it.
        replayed(add_human(root.path(), text).await);
        assert_eq!(
            candidate_of(root.path(), &human_id).await.state,
            CandidateState::Revoked,
            "the revoked rule stays revoked"
        );
        assert!(effective(root.path()).await.is_empty());
    }

    /// Human rules lead the effective set, so the projection's byte bound can only ever drop a
    /// model-proposed rule: a human rule is never silently squeezed out by a long AI set.
    #[tokio::test]
    async fn human_rules_lead_the_effective_set() {
        let root = temp_root();
        let proposal = candidate("ai rule written first");
        applied(record(root.path(), &[proposal.clone()]).await);
        applied(decide(root.path(), &proposal.candidate_id, CandidateDecision::Approve).await);
        applied(add_human(root.path(), "human rule written second").await);

        let set = effective_set(root.path()).await;
        assert_eq!(
            set.effective
                .iter()
                .map(|rule| rule.rule_text.as_str())
                .collect::<Vec<_>>(),
            vec!["human rule written second", "ai rule written first"],
            "the human rule is in front although it was written later"
        );
    }

    /// An AI-only document keeps exactly today's shape: no `origin` key at all, so an existing
    /// user's document reads unchanged and an older build still reads what this build writes.
    #[tokio::test]
    async fn an_ai_document_keeps_todays_shape_without_an_origin_key() {
        let root = temp_root();
        applied(record(root.path(), &[candidate("run the focused test first")]).await);
        let path = scoped_path(root.path(), SCOPE);
        let before = bytes(&path).await;

        let written = document(root.path(), SCOPE).await;
        let keys: BTreeSet<&str> = written["candidates"][0]
            .as_object()
            .expect("a candidate object")
            .keys()
            .map(String::as_str)
            .collect();
        let legacy: BTreeSet<&str> = [
            "candidate_id",
            "rule_text",
            "provenance",
            "source_kind",
            "conflict_target_ids",
            "control_generation",
            "model_id",
            "source_revision",
            "state",
        ]
        .into_iter()
        .collect();
        assert_eq!(keys, legacy, "a pending AI candidate carries no origin key");

        // A read is not a rewrite: the shape a document was written in survives being read.
        let candidate_id = stored(root.path()).await.candidates[0].candidate_id.clone();
        assert_eq!(stored(root.path()).await.candidates[0].origin, CandidateOrigin::Ai);
        assert_eq!(bytes(&path).await, before);

        // A settled AI candidate states its decision revision and still no origin, so the field set
        // of a decided candidate is exactly the one an earlier build wrote.
        applied(decide(root.path(), &candidate_id, CandidateDecision::Approve).await);
        let settled = document(root.path(), SCOPE).await;
        let keys: BTreeSet<&str> = settled["candidates"][0]
            .as_object()
            .expect("a candidate object")
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(keys, legacy.into_iter().chain(["decided_at_revision"]).collect());
        assert_eq!(
            effective(root.path()).await,
            vec![(candidate_id, "run the focused test first".to_string())]
        );
    }

    /// A candidate written before `origin` existed reads as an AI candidate: the field is additive,
    /// its default is the historical meaning, and a rewrite does not announce it - so an upgrade
    /// never reinterprets a stored rule and an older build still reads what this build writes.
    #[tokio::test]
    async fn a_document_without_an_origin_field_reads_as_ai() {
        // The legacy record shape, verbatim: nine fields for a pending record (`origin` absent), and
        // a decided one adds `decided_at_revision`.
        let legacy = json!({
            "candidate_id": "cand-legacy",
            "rule_text": "run the focused test first",
            "provenance": [],
            "source_kind": "prompt",
            "conflict_target_ids": [],
            "control_generation": GENERATION,
            "model_id": MODEL,
            "source_revision": "source-revision-1",
            "state": "approved",
        });
        let decoded: StoredCandidate =
            serde_json::from_value(legacy).expect("a legacy candidate decodes");
        assert_eq!(decoded.origin, CandidateOrigin::Ai);
        assert_eq!(decoded.decided_at_revision, None);
        let rewritten = serde_json::to_value(&decoded).expect("a legacy candidate encodes");
        assert!(
            rewritten.get("origin").is_none(),
            "an AI candidate is rewritten without the field, so the shape is unchanged"
        );

        // The same fact at document level: a document holding only AI candidates carries no
        // `origin` key anywhere, and reading it rewrites no byte.
        let root = temp_root();
        applied(record(root.path(), &[candidate("run the focused test first")]).await);
        let path = scoped_path(root.path(), SCOPE);
        let before = bytes(&path).await;
        assert!(document(root.path(), SCOPE).await["candidates"][0]
            .get("origin")
            .is_none());
        let snapshot = stored(root.path()).await;
        assert_eq!(snapshot.candidates[0].origin, CandidateOrigin::Ai);
        assert_eq!(bytes(&path).await, before, "reading rewrites nothing");
    }

    /// A human rule is the one candidate shape that states its origin, and it survives a rewrite:
    /// a later decision keeps the field, so the origin is a stored fact rather than a write-time
    /// argument.
    #[tokio::test]
    async fn a_human_rule_states_its_origin_on_disk_and_keeps_it_across_a_rewrite() {
        let root = temp_root();
        applied(add_human(root.path(), "prefer the smallest change").await);
        let human_id = stored(root.path()).await.candidates[0].candidate_id.clone();
        applied(record(root.path(), &[candidate("keep the suite focused")]).await);

        let written = document(root.path(), SCOPE).await;
        assert_eq!(written["candidates"][0]["origin"], json!("human"));
        assert!(written["candidates"][1].get("origin").is_none());

        applied(decide(root.path(), &human_id, CandidateDecision::Revoke).await);
        let rewritten = document(root.path(), SCOPE).await;
        assert_eq!(rewritten["candidates"][0]["origin"], json!("human"));
        assert_eq!(rewritten["candidates"][0]["state"], json!("revoked"));
    }

    // -- one rule text is effective once ------------------------------------------------
    //
    // A candidate id covers the provenance as well as the text, so one rule proposed by two
    // sources is two ids. Without a text check both approvals become effective and the projection
    // carries one rule twice. Every path into the effective set is blocked here, byte-exact: a text
    // that differs by one byte is a different rule, so a legitimate approval is never swallowed.

    /// The reported regression: one rule text proposed from two different sources. Recording both
    /// stays legal - a proposal is not effective - but approving the second copy is refused and
    /// writes nothing, so the rule can only ever be in force once.
    #[tokio::test]
    async fn an_approval_of_a_text_that_is_already_effective_is_refused() {
        let root = temp_root();
        let text = "run the focused test first";
        let first = PendingCandidate::content_addressed(text, vec![prompt_identity(0)], Vec::new());
        let second =
            PendingCandidate::content_addressed(text, vec![answer_identity("answer-1")], Vec::new());
        assert_ne!(
            first.candidate_id, second.candidate_id,
            "the provenance is part of the id, which is why a text check is needed"
        );
        applied(record(root.path(), &[first.clone(), second.clone()]).await);
        applied(decide(root.path(), &first.candidate_id, CandidateDecision::Approve).await);

        let path = scoped_path(root.path(), SCOPE);
        let before = bytes(&path).await;
        assert_eq!(
            refusal(decide(root.path(), &second.candidate_id, CandidateDecision::Approve).await)
                .code(),
            "duplicate_rule_text"
        );
        assert_eq!(bytes(&path).await, before, "a refused approval writes nothing");
        assert_eq!(
            candidate_of(root.path(), &second.candidate_id).await.state,
            CandidateState::Pending,
            "the refused copy stays a proposal a human may still reject"
        );
        assert_eq!(
            effective(root.path()).await,
            vec![(first.candidate_id, text.to_string())],
            "the rule is in force exactly once"
        );
    }

    /// The same block on the human path: the model rule is already effective, so the human wording
    /// of it is refused loudly with a stable code instead of quietly adding a second copy.
    #[tokio::test]
    async fn a_human_rule_that_duplicates_an_effective_rule_is_refused() {
        let root = temp_root();
        let text = "run the focused test first";
        let proposal = candidate(text);
        applied(record(root.path(), &[proposal.clone()]).await);
        applied(decide(root.path(), &proposal.candidate_id, CandidateDecision::Approve).await);

        let path = scoped_path(root.path(), SCOPE);
        let before = bytes(&path).await;
        assert_eq!(
            refusal(add_human(root.path(), text).await).code(),
            "duplicate_rule_text"
        );
        assert_eq!(bytes(&path).await, before, "a refused human rule writes nothing");
        assert_eq!(
            stored(root.path()).await.candidates.len(),
            1,
            "no second copy of the rule is stored"
        );
        assert_eq!(
            effective(root.path()).await,
            vec![(proposal.candidate_id, text.to_string())]
        );
    }

    /// And in the other direction, where the human rule came first: a human rule leads the
    /// effective set, so a model proposal of the same text cannot be approved on top of it.
    #[tokio::test]
    async fn a_model_rule_that_duplicates_a_human_rule_cannot_be_approved() {
        let root = temp_root();
        let text = "prefer the smallest change";
        applied(add_human(root.path(), text).await);
        let human_id = stored(root.path()).await.candidates[0].candidate_id.clone();
        let proposal = candidate(text);
        applied(record(root.path(), &[proposal.clone()]).await);

        let path = scoped_path(root.path(), SCOPE);
        let before = bytes(&path).await;
        assert_eq!(
            refusal(decide(root.path(), &proposal.candidate_id, CandidateDecision::Approve).await)
                .code(),
            "duplicate_rule_text"
        );
        assert_eq!(bytes(&path).await, before);
        assert_eq!(
            effective(root.path()).await,
            vec![(human_id, text.to_string())]
        );
    }

    /// The merge path blocks the same way, and blocks whole: a plan that would apply a second copy
    /// of an effective text writes neither an approval nor an audit record, so no merge record can
    /// claim a state the document does not hold.
    #[tokio::test]
    async fn a_merge_that_would_apply_an_already_effective_text_is_refused() {
        let root = temp_root();
        let text = "run the focused test first";
        let first = PendingCandidate::content_addressed(text, vec![prompt_identity(0)], Vec::new());
        let second =
            PendingCandidate::content_addressed(text, vec![answer_identity("answer-1")], Vec::new());
        applied(record(root.path(), &[first.clone(), second.clone()]).await);
        applied(decide(root.path(), &first.candidate_id, CandidateDecision::Approve).await);

        let path = scoped_path(root.path(), SCOPE);
        let before = bytes(&path).await;
        assert_eq!(
            refusal(
                record_merge(
                    root.path(),
                    &plan("merge-1", &[second.candidate_id.as_str()], &[])
                )
                .await
            )
            .code(),
            "duplicate_rule_text"
        );
        assert_eq!(bytes(&path).await, before, "a refused merge writes nothing");
        assert!(
            merges(root.path()).await.is_empty(),
            "the refused plan leaves no audit record claiming it applied the candidate"
        );
        assert_eq!(
            candidate_of(root.path(), &second.candidate_id).await.state,
            CandidateState::Pending
        );
    }

    /// Two copies inside one plan are the same defect as two copies across plans: the batch is
    /// refused whole, because applying both would make one merge record create two copies of one
    /// rule.
    #[tokio::test]
    async fn a_merge_that_applies_two_copies_of_one_text_is_refused() {
        let root = temp_root();
        let text = "run the focused test first";
        let first = PendingCandidate::content_addressed(text, vec![prompt_identity(0)], Vec::new());
        let second =
            PendingCandidate::content_addressed(text, vec![answer_identity("answer-1")], Vec::new());
        applied(record(root.path(), &[first.clone(), second.clone()]).await);

        let path = scoped_path(root.path(), SCOPE);
        let before = bytes(&path).await;
        assert_eq!(
            refusal(
                record_merge(
                    root.path(),
                    &plan(
                        "merge-1",
                        &[first.candidate_id.as_str(), second.candidate_id.as_str()],
                        &[]
                    )
                )
                .await
            )
            .code(),
            "duplicate_rule_text"
        );
        assert_eq!(bytes(&path).await, before);
        assert!(merges(root.path()).await.is_empty());
        assert!(
            effective(root.path()).await.is_empty(),
            "neither copy became effective"
        );
    }

    /// The block is byte-exact, so a rule that only reads similarly is a different rule: case,
    /// inner spacing and trailing spacing are all separate, legitimate approvals and none of them
    /// is swallowed.
    #[tokio::test]
    async fn a_text_that_differs_by_one_byte_is_a_different_rule() {
        let root = temp_root();
        let variants = [
            "prefer the smallest change",
            "prefer the smallest  change",
            "Prefer the smallest change",
            "prefer the smallest change ",
        ];
        for (index, text) in variants.iter().enumerate() {
            let proposal =
                PendingCandidate::content_addressed(*text, vec![prompt_identity(index)], Vec::new());
            applied(record(root.path(), &[proposal.clone()]).await);
            applied(decide(root.path(), &proposal.candidate_id, CandidateDecision::Approve).await);
        }
        assert_eq!(
            effective(root.path()).await.len(),
            variants.len(),
            "every byte-distinct text is approved, so no legitimate approval is swallowed"
        );
    }

    /// A document written before this check can already hold two effective copies of one text. It
    /// is read exactly as it was stored - both copies, no refusal, no rewrite - because
    /// compatibility means never reinterpreting stored data, not repairing it behind the user.
    #[tokio::test]
    async fn a_document_that_already_holds_duplicate_rule_text_still_reads() {
        let root = temp_root();
        let text = "run the focused test first";
        let first = PendingCandidate::content_addressed(text, vec![prompt_identity(0)], Vec::new());
        let second =
            PendingCandidate::content_addressed(text, vec![answer_identity("answer-1")], Vec::new());
        applied(record(root.path(), &[first, second]).await);

        // Write the shape an earlier build produced: two approvals of the same text.
        let mut legacy: CandidatesDocument = serde_json::from_value(document(root.path(), SCOPE).await)
            .expect("the written document decodes");
        let revision = legacy.file_revision;
        for stored in legacy.candidates.iter_mut() {
            stored.state = CandidateState::Approved;
            stored.decided_at_revision = Some(revision);
        }
        legacy.checkpoint_digest = checkpoint(&legacy).expect("checkpoint the legacy document");
        write_document(
            root.path(),
            SCOPE,
            &serde_json::to_value(&legacy).expect("encode the legacy document"),
        )
        .await;

        let path = scoped_path(root.path(), SCOPE);
        let before = bytes(&path).await;
        assert_eq!(
            effective(root.path()).await.len(),
            2,
            "stored duplicates are still reported, not hidden by the new check"
        );
        assert_eq!(
            bytes(&path).await,
            before,
            "reading never repairs a stored document"
        );
    }
}
