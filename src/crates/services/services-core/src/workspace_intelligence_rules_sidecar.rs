//! Durable rules-learning sidecar: per-Session dual cursors plus idempotent candidate intake.
//!
//! This module is the storage half of the workspace intelligence rules-learning chain. It owns
//! exactly one authoritative sidecar file per caller-provided opaque scope, and nothing else: it
//! reads no session, resolves no model, decides no eligibility, generates no rule, and interprets
//! neither the control generation nor the model's output.
//!
//! # What one document holds
//!
//! - one schema version, the opaque scope it belongs to and the file revision a caller
//!   compare-and-swaps on;
//! - per Session, two cursors: the **settled position** a later pass continues from, and the
//!   **frozen upper bound** of the batch currently being generated, plus an optional
//!   unverifiable reason that stops that Session without moving its settled cursor;
//! - the rule candidates accepted so far, each with its stable candidate id, its derived rule
//!   text, the provenance identities it cites, and the acceptance facts (control generation,
//!   model id, source revision);
//! - the item identities excluded whole for their own length, which are terminal and never
//!   pending;
//! - the item identities that could not be read at all, each with the number of attempts already
//!   spent on it and a stable reason code, so a caller can skip one of them only after its own
//!   bounded retries;
//! - a checkpoint digest over the canonical bytes of the schema version, the scope, the sessions,
//!   the candidates and the bad inputs.
//!
//! # No user text is stored
//!
//! An item record is an identity - session, turn index, turn id, message id and authoritative
//! revision - and never a copy of anybody's words. The only text this document holds is
//! [`PendingRuleCandidate::rule_text`], which is derived model output about the user's input, not
//! the input itself. Prompt text, answer text, transcript renderings, attachments and tool
//! payloads are never written here, so the sidecar can be read for cursors and candidates without
//! carrying a second transcript.
//!
//! # Storage contract
//!
//! - The host injects a host-local storage root and the opaque scope. The scope is only hashed
//!   into a file name, so it can never contribute a separator, parent segment or drive prefix; it
//!   is also stored inside the document and compared on every read, so a renamed or moved file is
//!   refused instead of being read as another scope's record.
//! - Reads never create the root, the document or a lock file.
//! - Every mutation is a read-modify-write under the JSON cross-process OS lock: it reloads the
//!   document, compares the caller's file revision, applies the whole change in memory and ends in
//!   exactly one strict atomic replacement. A refusal, a conflict or an error writes nothing, so a
//!   rejected batch leaves the stored bytes identical by construction rather than by cleanup.
//! - This root is a new directory that only this store opens. A build without this feature never
//!   touches it, and it is never shared with control records or cognition state.
//!
//! # The two cursors
//!
//! A pass freezes the upper bound of the batch it is about to generate, reads the bounded range
//! between the settled position and that bound, and only an accepted batch moves the settled
//! position. The store never moves a cursor on its own: waking, retrying, over-budget and failure
//! paths live in the caller, and none of them reach this layer.
//!
//! An interval only ever moves forward: an upper bound at or behind the settled position is
//! refused, and a batch that would not advance the cursor cannot be accepted.
//!
//! # Replays and reclaim
//!
//! A pass that dies after freezing a bound leaves it behind. Reading the document returns it, and
//! freezing the identical bound again is an idempotent no-op, so the same interval can be rescanned
//! and accepted by the next pass; a different bound is refused while one is still frozen.
//!
//! A pass that fails visibly does not leave a bound behind at all: [`RulesSidecarStore::
//! release_upper_bound`] gives the scope's frozen cursor up, so the same Session can freeze a
//! different interval afterwards. A release never moves the settled position, never drops a
//! candidate and never removes a recorded bad-input attempt - those are facts an acceptance earned.
//!
//! A batch that is delivered again on a settled interval is never applied twice. When everything it
//! carries is already stored it answers [`RulesSidecarOutcome::Replayed`] and writes nothing; when
//! it carries a candidate, an exclusion or a bad-input skip the settled batch did not carry, it is
//! refused with [`RulesSidecarRefusal::AlreadySettled`] and writes nothing. A replay never moves a
//! cursor, never resurrects a frozen bound and is never progress.
//!
//! # Retention
//!
//! There is no clear, delete, purge, expiry or garbage-collection path in this module, and no such
//! method may be added: switching the feature off and on again is not an input to this store, so
//! nothing it recorded can be dropped by a state change elsewhere. A record is only ever extended
//! or advanced in place.
//!
//! Two narrow removals exist, and neither is a loss of the learning record. The user-initiated
//! progress reset ([`RulesSidecarStore::reset_learning_progress`]) discards this scope's cursors,
//! its bad-input trace and its excluded accounting, and keeps every accepted candidate. The
//! failure-path release ([`RulesSidecarStore::release_upper_bound`]) gives up one frozen bound and
//! keeps everything else. Both are called by a caller that decided to call them; no timer, expiry
//! or state change reaches either.
//!
//! # Fail-closed reads
//!
//! A corrupt document, a checkpoint that does not match its contents, an unsupported schema
//! version, a scope that is not the requested one and a malformed authoritative revision are
//! explicit errors. None of them is repaired, reset, downgraded or deleted, because a silent
//! reset would re-learn everything the user already settled and would lose the accepted rules.
//!
//! # Errors and refusals
//!
//! A caller distinguishes three kinds of answer:
//!
//! - [`RulesSidecarOutcome::Applied`], [`RulesSidecarOutcome::Conflict`] and
//!   [`RulesSidecarOutcome::Unverifiable`] are settled outcomes of a mutation;
//! - [`RulesSidecarOutcome::Rejected`] is a settled refusal: the stored state or the request
//!   violates this contract, and the same call would fail again unchanged. The document
//!   conditions - a corrupt document, a checkpoint that no longer matches, and a schema version
//!   this build does not accept - are refusals on the mutation path and detailed
//!   [`RulesSidecarError`] values on the read path, because a read has no outcome to settle;
//! - [`RulesSidecarError`] is a failure this layer cannot settle: storage, a scope that is not the
//!   requested one, an empty scope, a malformed authoritative revision, a revision overflow or an
//!   encoding failure.
//!
//! The two narrow removals answer in their own types, [`RulesResetOutcome`] and
//! [`RulesReleaseOutcome`], because a caller has to tell "this scope had progress to discard" and
//! "this scope had a bound to give up" from the case where there was nothing to do and nothing was
//! written.

use crate::json_store::{JsonFileStore, JsonFileStoreError};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};

/// Schema version of the sidecar document this build writes and understands.
pub const RULES_SIDECAR_SCHEMA_VERSION: u32 = 1;

/// Provisional upper bound on one candidate's rule text, in UTF-8 bytes.
///
/// This is a placeholder ceiling so a runaway generation cannot write an unbounded document. It
/// is not a calibrated product value: the final limit belongs to the generation slice, which owns
/// how much rule text one candidate may carry.
pub const MAX_CANDIDATE_RULE_BYTES: usize = 8192;

/// One authoritative position inside a Session's persisted turn order.
///
/// The revision is a 64-character lowercase hex content digest of the persisted user record this
/// point names. It is not a counter and this module never computes it: an edited record keeps its
/// identity and arrives with a new authoritative revision, which is what makes "the same message,
/// changed" distinguishable from "a new message".
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RulesCursorPoint {
    /// Position of the turn in the Session's authoritative order.
    pub turn_index: usize,
    /// Persisted turn id at that position.
    pub turn_id: String,
    /// Persisted user-message id at that position.
    pub message_id: String,
    /// Authoritative revision of that persisted record.
    pub revision: String,
}

/// The two cursors - and the stop reason - of one Session.
///
/// `settled` is where a later pass continues from; `frozen` is the upper bound of the batch being
/// generated and is cleared by the accepted batch that consumed it. `unverifiable` is durable: once
/// a Session cannot be proved to continue, it stops without losing its settled position.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RulesSessionCursors {
    /// Position already processed and advanced past.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settled: Option<RulesCursorPoint>,
    /// Upper bound of the batch currently being generated, if one is frozen.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frozen: Option<RulesCursorPoint>,
    /// Why this Session can no longer be continued, if it was marked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unverifiable: Option<RulesUnverifiableReason>,
}

/// Why a Session can no longer be continued.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RulesUnverifiableReason {
    /// The turn the settled cursor named is no longer present in the Session.
    SettledTurnMissing,
    /// The persisted record the cursor named now has another authoritative revision.
    RevisionChanged,
}

/// The stable identity of one user item a batch covered.
///
/// An identity, never content: the store keeps no copy of anybody's words, so a rule can be traced
/// back to the persisted record without the sidecar becoming a second transcript.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct RulesItemIdentity {
    /// Session the item belongs to.
    pub session_id: String,
    /// Position of the turn inside that Session.
    pub turn_index: usize,
    /// Persisted turn id.
    pub turn_id: String,
    /// Persisted user-message id.
    pub message_id: String,
    /// Authoritative revision of the persisted record.
    pub revision: String,
}

/// One rule candidate a caller asks the store to accept.
///
/// `rule_text` is derived model output. It is the only text this document holds; the user input it
/// was derived from is represented by `provenance` identities only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingRuleCandidate {
    /// Stable candidate id; two deliveries of one id are one candidate.
    pub candidate_id: String,
    /// Derived rule text the candidate proposes.
    pub rule_text: String,
    /// The batch items this candidate cites, each of which must be in the accepted batch.
    pub provenance: Vec<RulesItemIdentity>,
    /// Existing rules this candidate conflicts with, as caller-owned ids.
    pub conflict_target_ids: Vec<String>,
}

/// One accepted candidate, as persisted.
///
/// This is [`PendingRuleCandidate`] plus the facts of the acceptance that stored it, so a later
/// reader can tell which control generation, which model and which source revision produced it
/// without asking the store to interpret any of them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredRuleCandidate {
    /// Stable candidate id.
    pub candidate_id: String,
    /// Derived rule text.
    pub rule_text: String,
    /// Provenance identities the candidate cites.
    pub provenance: Vec<RulesItemIdentity>,
    /// Existing rules this candidate conflicts with.
    pub conflict_target_ids: Vec<String>,
    /// Control generation the accepting caller stated; stored, never interpreted here.
    pub control_generation: u64,
    /// Model id that produced the candidate; stored, never resolved here.
    pub model_id: String,
    /// Source revision the accepting caller stated; stored, never compared here.
    pub source_revision: String,
}

impl StoredRuleCandidate {
    fn from_pending(candidate: &PendingRuleCandidate, acceptance: &RulesBatchAcceptance) -> Self {
        Self {
            candidate_id: candidate.candidate_id.clone(),
            rule_text: candidate.rule_text.clone(),
            provenance: candidate.provenance.clone(),
            conflict_target_ids: candidate.conflict_target_ids.clone(),
            control_generation: acceptance.control_generation,
            model_id: acceptance.model_id.clone(),
            source_revision: acceptance.source_revision.clone(),
        }
    }

    /// True when a re-delivery of one candidate id carries the same rule payload.
    ///
    /// The acceptance facts are deliberately excluded: re-delivering one rule under another model
    /// id or control generation is still the same rule, and only a changed payload is a conflict.
    fn same_payload(&self, candidate: &PendingRuleCandidate) -> bool {
        self.candidate_id == candidate.candidate_id
            && self.rule_text == candidate.rule_text
            && self.provenance == candidate.provenance
            && self.conflict_target_ids == candidate.conflict_target_ids
    }
}

/// The upper bound of one batch, frozen before the batch is read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RulesFrozenBound {
    /// Session the bound belongs to.
    pub session_id: String,
    /// The settled position the caller believes is current; compared exactly.
    ///
    /// `None` means the Session has no settled position yet, which is the only legal state before
    /// its first batch is accepted. A bound may be frozen for a Session that never settled, so a
    /// single turn at index zero can be read and generated as a complete interval.
    pub settled: Option<RulesCursorPoint>,
    /// Upper bound of the batch; stays frozen until a batch covering it is accepted.
    pub upper: RulesCursorPoint,
}

/// One accepted batch: the range it covered, the items it saw, and what came back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RulesBatchAcceptance {
    /// Session the batch belongs to.
    pub session_id: String,
    /// Settled position the batch started from.
    ///
    /// `None` means this Session has no settled position yet and the batch is its first one. It is
    /// not a fabricated index: a Session whose only turn is index zero can be read, generated and
    /// accepted without inventing a position it never had. A caller may not declare a position the
    /// Session never settled.
    pub settled: Option<RulesCursorPoint>,
    /// Frozen upper bound the batch ends at; becomes the new settled position.
    pub upper: RulesCursorPoint,
    /// Every item identity the batch carried; candidate provenance must be a subset.
    pub items: Vec<RulesItemIdentity>,
    /// Rule candidates the generation produced.
    pub candidates: Vec<PendingRuleCandidate>,
    /// Items excluded whole because their own text exceeded the per-item bound.
    pub excluded_overlong: Vec<RulesItemIdentity>,
    /// Items the caller skips as confirmed bad input, after its own bounded retries.
    ///
    /// Every one of them must already be recorded through
    /// [`RulesSidecarStore::record_bad_input`] for this Session, and must belong to it; this store
    /// records the fact, it never decides the ceiling.
    pub skipped_bad_inputs: Vec<RulesItemIdentity>,
    /// Control generation of the acceptance; stored per candidate, never interpreted.
    pub control_generation: u64,
    /// Model that produced the candidates; stored per candidate, never resolved.
    pub model_id: String,
    /// Source revision of the batch; stored per candidate, never compared.
    pub source_revision: String,
}

/// The compare-and-set token of one mutation.
///
/// `file_revision` is the only token this store compares: `None` means "the document must not exist
/// yet", `Some(revision)` means "the document must still be at this revision". A mismatch is
/// [`RulesSidecarOutcome::Conflict`] and writes nothing.
///
/// `control_generation` is the caller's own fencing fact. This store never compares or interprets
/// it; the generation that is actually persisted per candidate is
/// [`RulesBatchAcceptance::control_generation`], the acceptance's own statement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RulesSidecarExpectation {
    /// The revision the caller believes is current, or `None` for a document not yet created.
    pub file_revision: Option<u64>,
    /// The caller's fencing fact; never compared or interpreted here.
    pub control_generation: u64,
}

/// What one mutation settled.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RulesSidecarOutcome {
    /// The call settled and the document is at this revision.
    ///
    /// An idempotent no-op - an identical freeze, or re-marking a Session with the reason it
    /// already carries - reports the current revision without rewriting the document.
    Applied {
        /// Current file revision after the call.
        revision: u64,
    },
    /// The caller's expectation no longer holds; nothing was read for writing and nothing written.
    Conflict {
        /// Revision this call observed, `None` when no document exists.
        observed_revision: Option<u64>,
    },
    /// The interval this call covers is already settled: it was accepted before and changed
    /// nothing now.
    ///
    /// A replay never moves the settled cursor and never writes, so an already settled range can
    /// not be counted as progress a second time.
    Replayed {
        /// Current file revision, unchanged by this call.
        revision: u64,
    },
    /// The Session is durably recorded as unverifiable and this call changed nothing.
    Unverifiable {
        /// The Session that cannot be continued.
        session_id: String,
    },
    /// The caller's request violates the stored or documented contract; nothing was written.
    Rejected(RulesSidecarRefusal),
}

/// What one user-initiated learning-progress reset settled.
///
/// A reset is its own outcome type rather than a [`RulesSidecarOutcome`]: the caller has to be able
/// to tell a rescan that actually discarded progress from one that found nothing to discard, and
/// "applied" would lose exactly that fact.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RulesResetOutcome {
    /// This scope's learning progress was discarded; the document is at this revision.
    Reset {
        /// Current file revision after the reset.
        revision: u64,
    },
    /// There was nothing to discard, so nothing was written.
    AlreadyReset {
        /// Revision this call observed, `None` when this scope has no document at all.
        revision: Option<u64>,
    },
    /// The caller's expectation no longer holds; nothing was read for writing and nothing written.
    Conflict {
        /// Revision this call observed, `None` when no document exists.
        observed_revision: Option<u64>,
    },
    /// The stored document cannot be used by this build; its bytes are untouched.
    Rejected(RulesSidecarRefusal),
}

/// What giving up a frozen upper bound settled.
///
/// A release is its own outcome type rather than a [`RulesSidecarOutcome`]: the caller has to tell
/// a bound it actually gave up from one that was never frozen, and "applied" would lose exactly
/// that fact. It is not a reset either: only `frozen` is cleared, never `settled`, the bad-input
/// trace, the excluded accounting or a candidate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RulesReleaseOutcome {
    /// This scope's frozen cursor was cleared; the document is at this revision.
    Released {
        /// Current file revision after the release.
        revision: u64,
    },
    /// No Session of this scope held a frozen bound, so nothing was written.
    NotFrozen {
        /// Revision this call observed, `None` when this scope has no document at all.
        revision: Option<u64>,
    },
    /// The caller's expectation no longer holds; nothing was read for writing and nothing written.
    Conflict {
        /// Revision this call observed, `None` when no document exists.
        observed_revision: Option<u64>,
    },
    /// The stored document cannot be used by this build; its bytes are untouched.
    Rejected(RulesSidecarRefusal),
}

/// Why a request was refused without writing anything.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RulesSidecarRefusal {
    /// One candidate id was already accepted with a different rule payload.
    DuplicateCandidateConflict,
    /// The stored cursor state is not the one the request assumes.
    SettledUpperMismatch,
    /// The acceptance is not covered by a frozen upper bound of its own.
    BoundNotFrozen,
    /// The Session is durably marked unverifiable.
    SessionUnverifiable,
    /// The stored document declares a schema version this build does not accept.
    SchemaUnsupported,
    /// The stored checkpoint does not match the stored contents.
    CheckpointMismatch,
    /// The stored document could not be decoded.
    CorruptRecord,
    /// One candidate's rule text exceeds the provisional per-candidate bound.
    CandidateTooLong,
    /// A candidate cites an item the accepted batch did not carry.
    ProvenanceOutsideBatch,
    /// The requested interval does not move forward: the upper bound is at or behind the settled
    /// position, so the batch would cover nothing.
    IntervalNotAdvancing,
    /// The requested interval is already settled and the call carries work that was not stored.
    AlreadySettled,
    /// A skipped item has no recorded bad-input attempt for this Session.
    BadInputNotRecorded,
}

impl RulesSidecarRefusal {
    /// Stable machine-readable code, safe for logs and diagnostics.
    pub fn code(self) -> &'static str {
        match self {
            Self::DuplicateCandidateConflict => "duplicate_candidate_conflict",
            Self::SettledUpperMismatch => "settled_upper_mismatch",
            Self::BoundNotFrozen => "bound_not_frozen",
            Self::SessionUnverifiable => "session_unverifiable",
            Self::SchemaUnsupported => "schema_unsupported",
            Self::CheckpointMismatch => "checkpoint_mismatch",
            Self::CorruptRecord => "corrupt_record",
            Self::CandidateTooLong => "candidate_too_long",
            Self::ProvenanceOutsideBatch => "provenance_outside_batch",
            Self::IntervalNotAdvancing => "interval_not_advancing",
            Self::AlreadySettled => "already_settled",
            Self::BadInputNotRecorded => "bad_input_not_recorded",
        }
    }
}

impl fmt::Display for RulesSidecarRefusal {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.code())
    }
}

/// Failures of the rules sidecar store.
///
/// Every variant is a typed, fail-closed condition: none of them is turned into an empty document
/// and none of them rewrites or deletes what was stored.
#[derive(Debug, thiserror::Error)]
pub enum RulesSidecarError {
    #[error("Rules sidecar scope must be a non-empty opaque identifier")]
    EmptyScope,

    #[error("Rules sidecar storage failed: {0}")]
    Storage(#[from] JsonFileStoreError),

    #[error("Rules sidecar document {path} is not valid JSON: {source}")]
    CorruptRecord {
        path: PathBuf,
        #[source]
        source: serde_json::Error,
    },

    #[error("Rules sidecar document {path} does not match its own checkpoint")]
    CheckpointMismatch { path: PathBuf },

    #[error("Rules sidecar document {path} uses unsupported schema version {version}")]
    SchemaUnsupported { path: PathBuf, version: u32 },

    #[error("Rules sidecar document {path} belongs to another scope")]
    ScopeMismatch { path: PathBuf },

    #[error("Rules sidecar document {path} carries a malformed authoritative revision")]
    RevisionMalformed { path: PathBuf },

    #[error("Rules sidecar document {path} cannot advance its file revision past u64::MAX")]
    RevisionOverflow { path: PathBuf },

    #[error("Rules sidecar bad-input reason code is empty or over its bound")]
    ReasonCodeMalformed { path: PathBuf },

    #[error("Rules sidecar document could not be encoded: {0}")]
    Encode(#[source] serde_json::Error),
}

impl RulesSidecarError {
    /// Stable machine-readable code, safe for logs and diagnostics.
    pub fn code(&self) -> &'static str {
        match self {
            Self::EmptyScope => "empty_scope",
            Self::Storage(_) => "storage",
            Self::CorruptRecord { .. } => "corrupt_record",
            Self::CheckpointMismatch { .. } => "checkpoint_mismatch",
            Self::SchemaUnsupported { .. } => "schema_unsupported",
            Self::ScopeMismatch { .. } => "scope_mismatch",
            Self::RevisionMalformed { .. } => "revision_malformed",
            Self::RevisionOverflow { .. } => "revision_overflow",
            Self::ReasonCodeMalformed { .. } => "reason_code_malformed",
            Self::Encode(_) => "encode",
        }
    }
}

/// Provisional upper bound on one bad-input reason code, in UTF-8 bytes.
///
/// A reason code is a stable diagnostic token, never user text, so a short ceiling is enough. This
/// is a placeholder like [`MAX_CANDIDATE_RULE_BYTES`], not a calibrated product value.
pub const MAX_BAD_INPUT_REASON_CODE_BYTES: usize = 64;

/// What this store remembers about one item that could not be read.
///
/// The record carries an attempt count and a stable reason code only. It never carries the item's
/// text, and this store never decides how many attempts are too many: the caller owns the retry
/// ceiling, and this record is the durable fact it compares against.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BadInputRecord {
    /// Attempts recorded for this identity, monotonic within one document.
    pub attempts: u32,
    /// Stable reason code the caller supplied for the most recent attempt.
    pub reason_code: String,
}

/// One serialized bad-input record: the identity plus its attempt facts.
///
/// The document cannot use a map with a struct key in JSON, so the persisted form is a list of
/// these entries in identity order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct BadInputEntry {
    identity: RulesItemIdentity,
    attempts: u32,
    reason_code: String,
}

/// Projects one bad-input map into its persisted list form, in identity order.
fn bad_input_entries(
    bad_inputs: &BTreeMap<RulesItemIdentity, BadInputRecord>,
) -> Vec<BadInputEntry> {
    bad_inputs
        .iter()
        .map(|(identity, record)| BadInputEntry {
            identity: identity.clone(),
            attempts: record.attempts,
            reason_code: record.reason_code.clone(),
        })
        .collect()
}

/// Serializes and deserializes the bad-input map as the documented list of entries.
mod bad_inputs_serde {
    use super::{bad_input_entries, BadInputEntry, BadInputRecord, RulesItemIdentity};
    use serde::{Deserialize, Deserializer, Serialize, Serializer};
    use std::collections::BTreeMap;

    pub(super) fn serialize<S: Serializer>(
        bad_inputs: &BTreeMap<RulesItemIdentity, BadInputRecord>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        bad_input_entries(bad_inputs).serialize(serializer)
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<BTreeMap<RulesItemIdentity, BadInputRecord>, D::Error> {
        let entries = Vec::<BadInputEntry>::deserialize(deserializer)?;
        Ok(entries
            .into_iter()
            .map(|entry| {
                let record = BadInputRecord {
                    attempts: entry.attempts,
                    reason_code: entry.reason_code,
                };
                (entry.identity, record)
            })
            .collect())
    }
}

/// The decoded document a caller reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RulesSidecarSnapshot {
    /// Declared schema version of the document.
    pub schema_version: u32,
    /// Opaque scope the document belongs to.
    pub scope: String,
    /// Revision a caller compare-and-swaps on.
    pub file_revision: u64,
    /// Per-Session cursors, ordered by Session id.
    pub sessions: BTreeMap<String, RulesSessionCursors>,
    /// Accepted candidates, in acceptance order.
    pub candidates: Vec<StoredRuleCandidate>,
    /// Items that could not be read, with the attempts recorded for each.
    ///
    /// This is how a caller learns how many attempts it has already spent on one bad input; the
    /// ceiling itself belongs to the caller.
    pub bad_inputs: BTreeMap<RulesItemIdentity, BadInputRecord>,
}

/// The persisted document.
///
/// Field order is the canonical order the checkpoint is computed over, so it must not be
/// rearranged without changing the schema version.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct SidecarDocument {
    schema_version: u32,
    scope: String,
    file_revision: u64,
    sessions: BTreeMap<String, RulesSessionCursors>,
    candidates: Vec<StoredRuleCandidate>,
    #[serde(default)]
    excluded_overlong: Vec<RulesItemIdentity>,
    /// Items that could not be read, keyed by identity and persisted as a list of entries.
    #[serde(default, with = "bad_inputs_serde")]
    bad_inputs: BTreeMap<RulesItemIdentity, BadInputRecord>,
    /// Checkpoint over `(schema_version, scope, sessions, candidates, bad_inputs)`.
    ///
    /// The excluded identities are outside the checkpoint because the documented digest covers
    /// exactly those five fields; a loss there must never re-offer an item, because the settled
    /// cursor has already advanced past it.
    #[serde(default)]
    checkpoint_digest: String,
}

/// What one mutation decided after it inspected the document under the lock.
enum RulesSidecarChange {
    /// Rewrite the document at the next revision.
    Write,
    /// The call is already satisfied; write nothing.
    Unchanged,
    /// The interval is already settled; write nothing.
    Replayed,
    /// The Session is durably unverifiable; write nothing.
    Unverifiable { session_id: String },
}

/// The checkpoint body: the canonical bytes the digest is computed over.
///
/// Serialization is compact and follows the declared field order, the bad-input map is projected
/// into identity order first, and `BTreeMap` orders the Sessions, so two builds compute the same
/// digest for the same document.
#[derive(Serialize)]
struct CheckpointBody<'a> {
    schema_version: u32,
    scope: &'a str,
    sessions: &'a BTreeMap<String, RulesSessionCursors>,
    candidates: &'a [StoredRuleCandidate],
    bad_inputs: Vec<BadInputEntry>,
}

/// Authoritative per-scope rules-learning sidecar over a host-injected, host-local root.
#[derive(Debug, Clone)]
pub struct RulesSidecarStore {
    root: PathBuf,
    accepted_schema_versions: Vec<u32>,
}

impl RulesSidecarStore {
    /// Builds a store over a host-injected sidecar root.
    ///
    /// `accepted_schema_versions` lists the document schema versions this host understands. The
    /// store refuses to read or write any other version and writes
    /// [`RULES_SIDECAR_SCHEMA_VERSION`]. The list must therefore contain it; a list that does not
    /// makes every mutation fail closed instead of publishing a shape the caller's own projection
    /// would reject. Construction performs no IO.
    pub fn new(root: PathBuf, accepted_schema_versions: Vec<u32>) -> Self {
        Self {
            root,
            accepted_schema_versions,
        }
    }

    /// Hashes the opaque scope into the one file name this store owns.
    fn record_path(&self, scope: &str) -> Result<PathBuf, RulesSidecarError> {
        if scope.is_empty() {
            return Err(RulesSidecarError::EmptyScope);
        }
        let digest = Sha256::digest(scope.as_bytes());
        Ok(self.root.join(format!("{digest:x}.json")))
    }

    /// Reads the sidecar of one scope.
    ///
    /// The read is lock-free and never creates the root, the document or a lock file. `Ok(None)`
    /// means this call observed no document; it is not an empty document, so a caller must not
    /// read it as "no settled cursor and no candidates". A corrupt, mismatched, unsupported or
    /// foreign document is an explicit error and its bytes are left untouched.
    pub async fn read(
        &self,
        scope: &str,
    ) -> Result<Option<RulesSidecarSnapshot>, RulesSidecarError> {
        let path = self.record_path(scope)?;
        match self.load(&path, scope).await? {
            Some(document) => Ok(Some(document.into_snapshot())),
            None => Ok(None),
        }
    }

    /// Freezes the upper bound of the batch a caller is about to generate.
    ///
    /// The stored settled position must be the one the caller states, so a bound is never frozen
    /// on top of a cursor another pass already moved, and the interval must move forward: an upper
    /// bound at or behind the settled position is refused with
    /// [`RulesSidecarRefusal::IntervalNotAdvancing`], because a batch over nothing can never be
    /// progress. Freezing the identical bound again is an idempotent no-op, which is what lets a
    /// crashed pass reclaim a bound it left behind; a different bound is refused while one is
    /// already frozen, because a running batch would otherwise be reading a range another batch
    /// also claimed. A Session recorded as unverifiable refuses.
    pub async fn freeze_upper_bound(
        &self,
        scope: &str,
        expectation: &RulesSidecarExpectation,
        bound: &RulesFrozenBound,
    ) -> Result<RulesSidecarOutcome, RulesSidecarError> {
        let path = self.record_path(scope)?;
        validate_bound(&path, bound)?;
        if let Some(settled) = &bound.settled {
            if bound.upper.turn_index <= settled.turn_index {
                return Ok(RulesSidecarOutcome::Rejected(
                    RulesSidecarRefusal::IntervalNotAdvancing,
                ));
            }
        }
        self.mutate(scope, expectation, |document| {
            let session = document
                .sessions
                .entry(bound.session_id.clone())
                .or_default();
            if session.unverifiable.is_some() {
                return Err(RulesSidecarRefusal::SessionUnverifiable);
            }
            if session.settled != bound.settled {
                return Err(RulesSidecarRefusal::SettledUpperMismatch);
            }
            match &session.frozen {
                Some(frozen) if frozen == &bound.upper => Ok(RulesSidecarChange::Unchanged),
                // A different bound is already frozen: another batch owns this Session.
                Some(_) => Err(RulesSidecarRefusal::SettledUpperMismatch),
                None => {
                    session.frozen = Some(bound.upper.clone());
                    Ok(RulesSidecarChange::Write)
                }
            }
        })
        .await
    }

    /// Gives up this scope's frozen upper bound, so a batch that never produced a result cannot pin
    /// the Session it was read from.
    ///
    /// Only `frozen` is cleared, for every Session of the scope, because a pass holds the exclusive
    /// fence of its scope while it runs and never shares a bound with another writer. Everything
    /// else is left exactly as stored: the settled position, the durable unverifiable marks, the
    /// recorded bad-input attempts, the excluded accounting and the accepted candidates are facts
    /// an acceptance earned, not claims a release gives up. Re-freezing the same interval
    /// afterwards is therefore legal, and so is freezing a different one.
    ///
    /// A scope with no bound - because it never froze one, or because the last acceptance consumed
    /// it - answers [`RulesReleaseOutcome::NotFrozen`] and writes nothing, which is what makes a
    /// repeated release idempotent. A scope with no document answers the same way with `revision:
    /// None`: a release never creates a document, a directory or a lock file. A document this build
    /// cannot verify is refused as [`RulesReleaseOutcome::Rejected`] and left byte-identical.
    pub async fn release_upper_bound(
        &self,
        scope: &str,
        expectation: &RulesSidecarExpectation,
    ) -> Result<RulesReleaseOutcome, RulesSidecarError> {
        let path = self.record_path(scope)?;
        self.check_writable_version(&path)?;
        // An absent document has nothing to give up, so the answer is settled before the lock: a
        // release of a scope it does not have to touch creates neither the directory nor the lock.
        let observed = match self.load(&path, scope).await {
            Ok(observed) => observed,
            Err(error) => match Self::load_refusal(error)? {
                refusal => return Ok(RulesReleaseOutcome::Rejected(refusal)),
            },
        };
        if observed.is_none() {
            return Ok(RulesReleaseOutcome::NotFrozen { revision: None });
        }
        let _lock = JsonFileStore.acquire_cross_process_lock(&path).await?;
        let loaded = match self.load(&path, scope).await {
            Ok(loaded) => loaded,
            Err(error) => match Self::load_refusal(error)? {
                refusal => return Ok(RulesReleaseOutcome::Rejected(refusal)),
            },
        };
        let observed_revision = loaded.as_ref().map(|document| document.file_revision);
        if observed_revision != expectation.file_revision {
            return Ok(RulesReleaseOutcome::Conflict { observed_revision });
        }
        let Some(mut document) = loaded else {
            return Ok(RulesReleaseOutcome::NotFrozen { revision: None });
        };
        let mut cleared = false;
        for cursors in document.sessions.values_mut() {
            if cursors.frozen.take().is_some() {
                cleared = true;
            }
        }
        if !cleared {
            return Ok(RulesReleaseOutcome::NotFrozen {
                revision: Some(document.file_revision),
            });
        }
        let revision = self.commit(&path, &mut document).await?;
        Ok(RulesReleaseOutcome::Released { revision })
    }

    /// Accepts one finished batch: its candidates, its excluded items and its cursor advance.
    ///
    /// The acceptance must be covered by the frozen bound it was generated from, and it must state
    /// the stored settled position exactly: a Session with no settled position is continued only by
    /// a batch that also declares none ([`RulesBatchAcceptance::settled`]), and a settled Session
    /// only by a batch that declares the position it settled. Nothing may be invented in either
    /// direction. The acceptance's own interval must also move forward when it declares a lower
    /// bound ([`RulesSidecarRefusal::IntervalNotAdvancing`] otherwise); a first batch declares
    /// none, so a single turn at index zero is a complete interval. Every identity the batch
    /// carries - its items, every candidate provenance and every excluded item - must belong to the
    /// accepted Session, and every candidate provenance must be one of the items the batch carried,
    /// so a rule can never cite text this batch did not see.
    ///
    /// Candidates are appended by candidate id against the stored list **and** against the ones
    /// this call already accepted: the same payload twice is stored once, and a different payload
    /// under one id refuses the whole acceptance. Skipped items must already be recorded through
    /// [`Self::record_bad_input`] for this Session.
    ///
    /// An accepted batch - including one with no candidate and no exclusion - moves the settled
    /// position to the upper bound, clears the frozen bound and advances the file revision by one.
    ///
    /// An interval that is already settled is never applied a second time. If the call carries
    /// nothing that is not already stored it answers [`RulesSidecarOutcome::Replayed`] and writes
    /// nothing; if it carries a new candidate or a new exclusion it is refused with
    /// [`RulesSidecarRefusal::AlreadySettled`] and writes nothing. A replay never moves the settled
    /// cursor, never resurrects a frozen bound, and never counts as new progress.
    pub async fn accept_batch(
        &self,
        scope: &str,
        expectation: &RulesSidecarExpectation,
        acceptance: &RulesBatchAcceptance,
    ) -> Result<RulesSidecarOutcome, RulesSidecarError> {
        let path = self.record_path(scope)?;
        validate_acceptance(&path, acceptance)?;
        if let Some(settled) = &acceptance.settled {
            if acceptance.upper.turn_index <= settled.turn_index {
                return Ok(RulesSidecarOutcome::Rejected(
                    RulesSidecarRefusal::IntervalNotAdvancing,
                ));
            }
        }
        if !acceptance_belongs_to_session(acceptance) {
            return Ok(RulesSidecarOutcome::Rejected(
                RulesSidecarRefusal::ProvenanceOutsideBatch,
            ));
        }
        self.mutate(scope, expectation, |document| {
            let session = document
                .sessions
                .entry(acceptance.session_id.clone())
                .or_default();
            if session.unverifiable.is_some() {
                return Err(RulesSidecarRefusal::SessionUnverifiable);
            }

            // An interval that is already settled is never applied again. It is answered before
            // the frozen-bound check on purpose: a settled range has no bound left, and replaying
            // it must not be read as "no batch is covered".
            if session.settled.as_ref() == Some(&acceptance.upper) {
                let adds_candidate = acceptance.candidates.iter().any(|candidate| {
                    !document.candidates.iter().any(|stored| {
                        stored.candidate_id == candidate.candidate_id
                            && stored.same_payload(candidate)
                    })
                });
                let adds_exclusion = acceptance
                    .excluded_overlong
                    .iter()
                    .any(|identity| !document.excluded_overlong.contains(identity));
                let adds_skip = acceptance
                    .skipped_bad_inputs
                    .iter()
                    .any(|identity| !document.bad_inputs.contains_key(identity));
                if adds_candidate || adds_exclusion || adds_skip {
                    return Err(RulesSidecarRefusal::AlreadySettled);
                }
                return Ok(RulesSidecarChange::Replayed);
            }

            match &session.frozen {
                Some(frozen) if frozen == &acceptance.upper => {}
                // No bound, or a bound another batch froze: this batch is not covered.
                Some(_) | None => return Err(RulesSidecarRefusal::BoundNotFrozen),
            }
            // The stored settled position and the one the batch declares are compared exactly, in
            // both directions: a Session with nothing settled may only be continued by a batch
            // that also declares nothing, and a settled Session may only be continued from the
            // position it actually settled. Neither side may be invented.
            if session.settled != acceptance.settled {
                return Err(RulesSidecarRefusal::SettledUpperMismatch);
            }
            for identity in &acceptance.skipped_bad_inputs {
                if !document.bad_inputs.contains_key(identity) {
                    return Err(RulesSidecarRefusal::BadInputNotRecorded);
                }
            }

            let mut appended: Vec<StoredRuleCandidate> = Vec::new();
            for candidate in &acceptance.candidates {
                // One candidate id decides the candidate against the stored list and against the
                // ones this call already accepted: an identical payload is stored once, and a
                // changed payload refuses the whole acceptance. Neither case is a new rule, so
                // neither is judged against this batch's provenance.
                let existing = document
                    .candidates
                    .iter()
                    .chain(appended.iter())
                    .find(|stored| stored.candidate_id == candidate.candidate_id)
                    .map(|stored| stored.same_payload(candidate));
                match existing {
                    Some(true) => continue,
                    Some(false) => return Err(RulesSidecarRefusal::DuplicateCandidateConflict),
                    None => {}
                }
                if candidate.rule_text.len() > MAX_CANDIDATE_RULE_BYTES {
                    return Err(RulesSidecarRefusal::CandidateTooLong);
                }
                for identity in &candidate.provenance {
                    if !acceptance.items.contains(identity) {
                        return Err(RulesSidecarRefusal::ProvenanceOutsideBatch);
                    }
                }
                appended.push(StoredRuleCandidate::from_pending(candidate, acceptance));
            }

            document.candidates.extend(appended);
            for excluded in &acceptance.excluded_overlong {
                if !document.excluded_overlong.contains(excluded) {
                    document.excluded_overlong.push(excluded.clone());
                }
            }
            session.settled = Some(acceptance.upper.clone());
            session.frozen = None;
            Ok(RulesSidecarChange::Write)
        })
        .await
    }

    /// Records durably that one item could not be read, and how often that has happened.
    ///
    /// One call records one attempt: `attempts` grows monotonically, so a caller that crashes and
    /// resumes can tell how many bounded retries it already spent. The identity must belong to the
    /// accepted Session, a Session recorded as unverifiable refuses, and the reason code is a short
    /// stable token, never user text. This store does not decide the retry ceiling; it records the
    /// fact the caller compares against its own ceiling before it skips the item.
    pub async fn record_bad_input(
        &self,
        scope: &str,
        expectation: &RulesSidecarExpectation,
        session_id: &str,
        identity: &RulesItemIdentity,
        reason_code: &str,
    ) -> Result<RulesSidecarOutcome, RulesSidecarError> {
        let path = self.record_path(scope)?;
        validate_revision(&path, &identity.revision)?;
        if reason_code.is_empty() || reason_code.len() > MAX_BAD_INPUT_REASON_CODE_BYTES {
            return Err(RulesSidecarError::ReasonCodeMalformed { path });
        }
        self.mutate(scope, expectation, |document| {
            let session = document.sessions.entry(session_id.to_string()).or_default();
            if session.unverifiable.is_some() {
                return Err(RulesSidecarRefusal::SessionUnverifiable);
            }
            if identity.session_id != session_id {
                // A bad input of another Session is another Session's fact.
                return Err(RulesSidecarRefusal::ProvenanceOutsideBatch);
            }
            let record = document
                .bad_inputs
                .entry(identity.clone())
                .or_insert(BadInputRecord {
                    attempts: 0,
                    reason_code: reason_code.to_string(),
                });
            record.attempts = record.attempts.saturating_add(1);
            record.reason_code = reason_code.to_string();
            Ok(RulesSidecarChange::Write)
        })
        .await
    }

    /// Records durably that one Session can no longer be continued.
    ///
    /// The settled position is never changed and the frozen bound is left as it is; the record only
    /// gains the reason, so the Session stops where it was instead of guessing a new position.
    /// Recording the reason the Session already carries is an idempotent no-op, a different reason
    /// is refused rather than overwritten, and every later freeze or acceptance for that Session
    /// is refused.
    pub async fn mark_unverifiable(
        &self,
        scope: &str,
        expectation: &RulesSidecarExpectation,
        session_id: &str,
        reason: RulesUnverifiableReason,
    ) -> Result<RulesSidecarOutcome, RulesSidecarError> {
        self.mutate(scope, expectation, |document| {
            let session = document.sessions.entry(session_id.to_string()).or_default();
            match session.unverifiable {
                Some(existing) if existing == reason => Ok(RulesSidecarChange::Unverifiable {
                    session_id: session_id.to_string(),
                }),
                Some(_) => Err(RulesSidecarRefusal::SessionUnverifiable),
                None => {
                    session.unverifiable = Some(reason);
                    Ok(RulesSidecarChange::Write)
                }
            }
        })
        .await
    }

    /// Read-modify-writes one scope under the cross-process lock.
    ///
    /// The whole decision happens inside the lock, so the compare-and-set cannot be satisfied by a
    /// stale observation. Exactly one strict atomic replacement ends an accepted call; a conflict,
    /// a refusal and an error return before that and therefore write nothing.
    async fn mutate(
        &self,
        scope: &str,
        expectation: &RulesSidecarExpectation,
        change: impl FnOnce(
            &mut SidecarDocument,
        ) -> Result<RulesSidecarChange, RulesSidecarRefusal>,
    ) -> Result<RulesSidecarOutcome, RulesSidecarError> {
        let path = self.record_path(scope)?;
        self.check_writable_version(&path)?;
        let _lock = JsonFileStore.acquire_cross_process_lock(&path).await?;
        // A document this build cannot use is reported as a refusal rather than as a failure of
        // the call, so a caller's batch loop can settle the outcome and stop instead of retrying a
        // condition that will never change. The read path still reports the detailed error, which
        // is where the path and the offending version are visible.
        let loaded = match self.load(&path, scope).await {
            Ok(loaded) => loaded,
            Err(error) => match Self::load_refusal(error)? {
                refusal => return Ok(RulesSidecarOutcome::Rejected(refusal)),
            },
        };
        let observed_revision = loaded.as_ref().map(|document| document.file_revision);
        if observed_revision != expectation.file_revision {
            return Ok(RulesSidecarOutcome::Conflict { observed_revision });
        }
        let mut document = match loaded {
            Some(document) => document,
            None => SidecarDocument {
                schema_version: RULES_SIDECAR_SCHEMA_VERSION,
                scope: scope.to_string(),
                file_revision: 0,
                sessions: BTreeMap::new(),
                candidates: Vec::new(),
                excluded_overlong: Vec::new(),
                bad_inputs: BTreeMap::new(),
                checkpoint_digest: String::new(),
            },
        };
        match change(&mut document) {
            Ok(RulesSidecarChange::Unchanged) => Ok(RulesSidecarOutcome::Applied {
                revision: document.file_revision,
            }),
            Ok(RulesSidecarChange::Replayed) => Ok(RulesSidecarOutcome::Replayed {
                revision: document.file_revision,
            }),
            Ok(RulesSidecarChange::Unverifiable { session_id }) => {
                Ok(RulesSidecarOutcome::Unverifiable { session_id })
            }
            Ok(RulesSidecarChange::Write) => {
                let revision = self.commit(&path, &mut document).await?;
                Ok(RulesSidecarOutcome::Applied { revision })
            }
            Err(refusal) => Ok(RulesSidecarOutcome::Rejected(refusal)),
        }
    }

    /// Discards this scope's learning progress, so its next scan starts from the first input.
    ///
    /// Progress is exactly the persisted cursor state: the per-Session settled and frozen
    /// positions, the durable unverifiable marks, the recorded bad-input attempts and the excluded
    /// overlong accounting. Those are what a reset clears, and nothing else. The accepted
    /// candidates are rules rather than progress, so every one of them survives exactly as stored,
    /// and so do the schema version, the scope binding and the rest of the document identity. This
    /// is the only removal this store has: it never deletes a document, a candidate or a rule, and
    /// it never runs on its own - a caller decides when a rescan is wanted.
    ///
    /// A scope with nothing left to discard answers [`RulesResetOutcome::AlreadyReset`] and writes
    /// nothing, which is what makes a repeated reset idempotent. A scope with no document answers
    /// the same way with `revision: None`: a reset never creates a document, a directory or a lock
    /// file. A document this build cannot verify - unparseable bytes, another schema version,
    /// another scope, a malformed revision, a mismatched checkpoint - is refused as
    /// [`RulesResetOutcome::Rejected`] and left byte-identical, exactly like every other mutation.
    pub async fn reset_learning_progress(
        &self,
        scope: &str,
        expectation: &RulesSidecarExpectation,
    ) -> Result<RulesResetOutcome, RulesSidecarError> {
        let path = self.record_path(scope)?;
        self.check_writable_version(&path)?;
        // Absent means nothing to discard, so the answer is settled before the lock: a reset of a
        // scope it does not have to touch creates neither the directory nor the lock file. A
        // document this build cannot verify is refused here already, exactly as it would be under
        // the lock.
        let observed = match self.load(&path, scope).await {
            Ok(observed) => observed,
            Err(error) => match Self::load_refusal(error)? {
                refusal => return Ok(RulesResetOutcome::Rejected(refusal)),
            },
        };
        if observed.is_none() {
            return Ok(RulesResetOutcome::AlreadyReset { revision: None });
        }
        let _lock = JsonFileStore.acquire_cross_process_lock(&path).await?;
        let loaded = match self.load(&path, scope).await {
            Ok(loaded) => loaded,
            Err(error) => match Self::load_refusal(error)? {
                refusal => return Ok(RulesResetOutcome::Rejected(refusal)),
            },
        };
        let observed_revision = loaded.as_ref().map(|document| document.file_revision);
        if observed_revision != expectation.file_revision {
            return Ok(RulesResetOutcome::Conflict { observed_revision });
        }
        let Some(mut document) = loaded else {
            return Ok(RulesResetOutcome::AlreadyReset { revision: None });
        };
        if document.sessions.is_empty()
            && document.bad_inputs.is_empty()
            && document.excluded_overlong.is_empty()
        {
            return Ok(RulesResetOutcome::AlreadyReset {
                revision: Some(document.file_revision),
            });
        }
        document.sessions.clear();
        document.bad_inputs.clear();
        document.excluded_overlong.clear();
        let revision = self.commit(&path, &mut document).await?;
        Ok(RulesResetOutcome::Reset { revision })
    }

    /// Refuses a host whose accepted versions do not cover the one this build writes.
    fn check_writable_version(&self, path: &Path) -> Result<(), RulesSidecarError> {
        if self
            .accepted_schema_versions
            .contains(&RULES_SIDECAR_SCHEMA_VERSION)
        {
            return Ok(());
        }
        Err(RulesSidecarError::SchemaUnsupported {
            path: path.to_path_buf(),
            version: RULES_SIDECAR_SCHEMA_VERSION,
        })
    }

    /// The refusal one load failure settles as, or the error the call must propagate.
    fn load_refusal(error: RulesSidecarError) -> Result<RulesSidecarRefusal, RulesSidecarError> {
        match error {
            RulesSidecarError::CorruptRecord { .. } => Ok(RulesSidecarRefusal::CorruptRecord),
            RulesSidecarError::CheckpointMismatch { .. } => {
                Ok(RulesSidecarRefusal::CheckpointMismatch)
            }
            RulesSidecarError::SchemaUnsupported { .. } => {
                Ok(RulesSidecarRefusal::SchemaUnsupported)
            }
            other => Err(other),
        }
    }

    /// Advances the revision, refreshes the checkpoint and replaces the document atomically.
    async fn commit(
        &self,
        path: &Path,
        document: &mut SidecarDocument,
    ) -> Result<u64, RulesSidecarError> {
        let revision = document
            .file_revision
            .checked_add(1)
            .ok_or_else(|| RulesSidecarError::RevisionOverflow {
                path: path.to_path_buf(),
            })?;
        document.file_revision = revision;
        document.checkpoint_digest = checkpoint(document)?;
        JsonFileStore.write_atomic_strict(path, document).await?;
        Ok(revision)
    }

    /// Decodes, validates and checkpoint-checks one document.
    async fn load(
        &self,
        path: &Path,
        scope: &str,
    ) -> Result<Option<SidecarDocument>, RulesSidecarError> {
        let Some(value) = self.read_value(path).await? else {
            return Ok(None);
        };
        let document: SidecarDocument =
            serde_json::from_value(value).map_err(|source| RulesSidecarError::CorruptRecord {
                path: path.to_path_buf(),
                source,
            })?;
        if !self.accepted_schema_versions.contains(&document.schema_version) {
            return Err(RulesSidecarError::SchemaUnsupported {
                path: path.to_path_buf(),
                version: document.schema_version,
            });
        }
        if document.scope != scope {
            return Err(RulesSidecarError::ScopeMismatch {
                path: path.to_path_buf(),
            });
        }
        for cursors in document.sessions.values() {
            for point in [cursors.settled.as_ref(), cursors.frozen.as_ref()]
                .into_iter()
                .flatten()
            {
                validate_revision(path, &point.revision)?;
            }
        }
        for identity in &document.excluded_overlong {
            validate_revision(path, &identity.revision)?;
        }
        for identity in document.bad_inputs.keys() {
            validate_revision(path, &identity.revision)?;
        }
        for candidate in &document.candidates {
            for identity in &candidate.provenance {
                validate_revision(path, &identity.revision)?;
            }
        }
        if document.checkpoint_digest != checkpoint(&document)? {
            return Err(RulesSidecarError::CheckpointMismatch {
                path: path.to_path_buf(),
            });
        }
        Ok(Some(document))
    }

    async fn read_value(
        &self,
        path: &Path,
    ) -> Result<Option<serde_json::Value>, RulesSidecarError> {
        match JsonFileStore.read_optional::<serde_json::Value>(path).await {
            Ok(value) => Ok(value),
            Err(JsonFileStoreError::Deserialize { path, source }) => {
                Err(RulesSidecarError::CorruptRecord { path, source })
            }
            Err(error) => Err(RulesSidecarError::Storage(error)),
        }
    }
}

impl SidecarDocument {
    fn into_snapshot(self) -> RulesSidecarSnapshot {
        RulesSidecarSnapshot {
            schema_version: self.schema_version,
            scope: self.scope,
            file_revision: self.file_revision,
            sessions: self.sessions,
            candidates: self.candidates,
            bad_inputs: self.bad_inputs,
        }
    }
}

/// True when every identity an acceptance carries belongs to the accepted Session.
///
/// A batch is evidence about one Session; an identity from another Session would move that
/// Session's input into this one's rules.
fn acceptance_belongs_to_session(acceptance: &RulesBatchAcceptance) -> bool {
    let belongs = |identity: &RulesItemIdentity| identity.session_id == acceptance.session_id;
    acceptance.items.iter().all(belongs)
        && acceptance.excluded_overlong.iter().all(belongs)
        && acceptance
            .skipped_bad_inputs
            .iter()
            .all(belongs)
        && acceptance
            .candidates
            .iter()
            .flat_map(|candidate| candidate.provenance.iter())
            .all(belongs)
}

/// Computes the checkpoint over the canonical bytes of the documented fields.
fn checkpoint(document: &SidecarDocument) -> Result<String, RulesSidecarError> {
    let body = CheckpointBody {
        schema_version: document.schema_version,
        scope: &document.scope,
        sessions: &document.sessions,
        candidates: &document.candidates,
        bad_inputs: bad_input_entries(&document.bad_inputs),
    };
    let bytes = serde_json::to_vec(&body).map_err(RulesSidecarError::Encode)?;
    let digest = Sha256::digest(&bytes);
    Ok(format!("{digest:x}"))
}

/// Rejects an authoritative revision that is not a 64-character lowercase hex digest.
fn validate_revision(path: &Path, revision: &str) -> Result<(), RulesSidecarError> {
    let well_formed = revision.len() == 64
        && revision
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte));
    if well_formed {
        Ok(())
    } else {
        Err(RulesSidecarError::RevisionMalformed {
            path: path.to_path_buf(),
        })
    }
}

/// Validates a frozen bound before the lock is taken, so malformed input creates nothing.
fn validate_bound(path: &Path, bound: &RulesFrozenBound) -> Result<(), RulesSidecarError> {
    if let Some(settled) = &bound.settled {
        validate_revision(path, &settled.revision)?;
    }
    validate_revision(path, &bound.upper.revision)
}

/// Validates an acceptance before the lock is taken, so malformed input creates nothing.
fn validate_acceptance(
    path: &Path,
    acceptance: &RulesBatchAcceptance,
) -> Result<(), RulesSidecarError> {
    validate_revision(path, &acceptance.upper.revision)?;
    if let Some(settled) = &acceptance.settled {
        validate_revision(path, &settled.revision)?;
    }
    for identity in acceptance
        .items
        .iter()
        .chain(acceptance.excluded_overlong.iter())
        .chain(acceptance.skipped_bad_inputs.iter())
        .chain(
            acceptance
                .candidates
                .iter()
                .flat_map(|candidate| candidate.provenance.iter()),
        )
    {
        validate_revision(path, &identity.revision)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};
    use sha2::{Digest, Sha256};
    use std::collections::BTreeSet;
    use std::path::{Path, PathBuf};

    const SCOPE: &str = "workspace-a@host-1";
    const SESSION: &str = "session-1";

    fn sidecar_store(root: &Path) -> RulesSidecarStore {
        RulesSidecarStore::new(root.to_path_buf(), vec![RULES_SIDECAR_SCHEMA_VERSION])
    }

    fn digest(byte: char) -> String {
        std::iter::repeat(byte).take(64).collect()
    }

    fn point(turn_index: usize, revision: char) -> RulesCursorPoint {
        RulesCursorPoint {
            turn_index,
            turn_id: format!("turn-{turn_index}"),
            message_id: format!("message-{turn_index}"),
            revision: digest(revision),
        }
    }

    fn identity(session: &str, turn_index: usize, revision: char) -> RulesItemIdentity {
        RulesItemIdentity {
            session_id: session.to_string(),
            turn_index,
            turn_id: format!("turn-{turn_index}"),
            message_id: format!("message-{turn_index}"),
            revision: digest(revision),
        }
    }

    fn candidate(
        candidate_id: &str,
        rule_text: &str,
        provenance: &[RulesItemIdentity],
    ) -> PendingRuleCandidate {
        PendingRuleCandidate {
            candidate_id: candidate_id.to_string(),
            rule_text: rule_text.to_string(),
            provenance: provenance.to_vec(),
            conflict_target_ids: vec!["rule-1".to_string()],
        }
    }

    fn frozen(
        session: &str,
        settled: Option<RulesCursorPoint>,
        upper: RulesCursorPoint,
    ) -> RulesFrozenBound {
        RulesFrozenBound {
            session_id: session.to_string(),
            settled,
            upper,
        }
    }

    /// The first bound of the shared Session: nothing settled yet, upper bound at turn five.
    fn first_bound() -> RulesFrozenBound {
        frozen(SESSION, None, point(5, 'b'))
    }

    /// The only bound of a Session whose single turn is index zero.
    fn turn_zero_bound() -> RulesFrozenBound {
        frozen(SESSION, None, point(0, 'a'))
    }

    fn acceptance(
        session: &str,
        settled: Option<RulesCursorPoint>,
        upper: RulesCursorPoint,
        items: Vec<RulesItemIdentity>,
        candidates: Vec<PendingRuleCandidate>,
        excluded_overlong: Vec<RulesItemIdentity>,
    ) -> RulesBatchAcceptance {
        acceptance_skipping(
            session,
            settled,
            upper,
            items,
            candidates,
            excluded_overlong,
            Vec::new(),
        )
    }

    fn acceptance_skipping(
        session: &str,
        settled: Option<RulesCursorPoint>,
        upper: RulesCursorPoint,
        items: Vec<RulesItemIdentity>,
        candidates: Vec<PendingRuleCandidate>,
        excluded_overlong: Vec<RulesItemIdentity>,
        skipped_bad_inputs: Vec<RulesItemIdentity>,
    ) -> RulesBatchAcceptance {
        RulesBatchAcceptance {
            session_id: session.to_string(),
            settled,
            upper,
            items,
            candidates,
            excluded_overlong,
            skipped_bad_inputs,
            control_generation: 11,
            model_id: "model-1".to_string(),
            source_revision: digest('a'),
        }
    }

    fn replayed(outcome: RulesSidecarOutcome) -> u64 {
        match outcome {
            RulesSidecarOutcome::Replayed { revision } => revision,
            other => panic!("expected a replayed outcome, observed {other:?}"),
        }
    }

    fn expectation(file_revision: Option<u64>) -> RulesSidecarExpectation {
        RulesSidecarExpectation {
            file_revision,
            control_generation: 11,
        }
    }

    fn record_path(root: &Path, scope: &str) -> PathBuf {
        let digest = Sha256::digest(scope.as_bytes());
        root.join(format!("{digest:x}.json"))
    }

    async fn bytes(root: &Path, scope: &str) -> Vec<u8> {
        tokio::fs::read(record_path(root, scope)).await.unwrap()
    }

    async fn document(root: &Path, scope: &str) -> Value {
        JsonFileStore
            .read_optional::<Value>(&record_path(root, scope))
            .await
            .unwrap()
            .unwrap()
    }

    async fn write_document(root: &Path, scope: &str, document: &Value) {
        JsonFileStore
            .write_atomic_strict(&record_path(root, scope), document)
            .await
            .unwrap();
    }

    fn applied(outcome: RulesSidecarOutcome) -> u64 {
        match outcome {
            RulesSidecarOutcome::Applied { revision } => revision,
            other => panic!("expected an applied outcome, observed {other:?}"),
        }
    }

    fn conflict(outcome: RulesSidecarOutcome) -> Option<u64> {
        match outcome {
            RulesSidecarOutcome::Conflict { observed_revision } => {
                Some(observed_revision).flatten()
            }
            other => panic!("expected a conflict outcome, observed {other:?}"),
        }
    }

    fn refusal(outcome: RulesSidecarOutcome) -> RulesSidecarRefusal {
        match outcome {
            RulesSidecarOutcome::Rejected(refusal) => refusal,
            other => panic!("expected a refusal, observed {other:?}"),
        }
    }

    /// Blocks the regression where a refused acceptance still rewrites the document, so a
    /// rejected batch would leave half-applied cursor or candidate state behind.
    #[tokio::test]
    async fn a_refused_acceptance_leaves_the_file_byte_identical() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().join("rules-sidecar");
        let store = sidecar_store(&root);
        assert_eq!(
            applied(
                store
                    .freeze_upper_bound(
                    SCOPE,
                    &expectation(None),
                    &first_bound(),
                )
                    .await
                    .unwrap()
            ),
            1
        );
        let before = bytes(&root, SCOPE).await;

        let overlong = candidate(
            "candidate-1",
            &"r".repeat(MAX_CANDIDATE_RULE_BYTES + 1),
            &[identity(SESSION, 1, 'c')],
        );
        let refusal = refusal(
            store
                .accept_batch(
                    SCOPE,
                    &expectation(Some(1)),
                    &acceptance(
                        SESSION,
                        None,
                        point(5, 'b'),
                        vec![identity(SESSION, 1, 'c')],
                        vec![overlong],
                        Vec::new(),
                    ),
                )
                .await
                .unwrap(),
        );

        assert_eq!(refusal, RulesSidecarRefusal::CandidateTooLong);
        assert_eq!(bytes(&root, SCOPE).await, before, "a refusal must write nothing");
        let snapshot = store.read(SCOPE).await.unwrap().unwrap();
        assert_eq!(snapshot.file_revision, 1);
        assert_eq!(snapshot.candidates, Vec::new());
        assert_eq!(
            snapshot.sessions[SESSION].settled, None,
            "a refused acceptance must not move the settled cursor"
        );
        assert!(snapshot.sessions[SESSION].frozen.is_some());
    }

    /// Blocks the regression where a re-delivered batch appends the same rule twice, or where a
    /// changed payload under one candidate id is accepted as if it were the same rule.
    #[tokio::test]
    async fn a_duplicate_candidate_id_appends_once_and_a_changed_payload_is_refused() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().join("rules-sidecar");
        let store = sidecar_store(&root);
        let first = candidate(
            "candidate-1",
            "run the focused test first",
            &[identity(SESSION, 1, 'c')],
        );

        let revision = applied(
            store
                .freeze_upper_bound(
                    SCOPE,
                    &expectation(None),
                    &first_bound(),
                )
                .await
                .unwrap(),
        );
        let revision = applied(
            store
                .accept_batch(
                    SCOPE,
                    &expectation(Some(revision)),
                    &acceptance(
                        SESSION,
                        None,
                        point(5, 'b'),
                        vec![identity(SESSION, 1, 'c')],
                        vec![first.clone()],
                        Vec::new(),
                    ),
                )
                .await
                .unwrap(),
        );
        let stored = store.read(SCOPE).await.unwrap().unwrap();
        assert_eq!(stored.candidates.len(), 1);
        assert_eq!(stored.candidates[0].candidate_id, "candidate-1");

        let revision = applied(
            store
                .freeze_upper_bound(
                    SCOPE,
                    &expectation(Some(revision)),
                    &frozen(SESSION, Some(point(5, 'b')), point(9, 'd')),
                )
                .await
                .unwrap(),
        );
        // The same candidate, re-delivered with identical content, is appended once only. The
        // acceptance itself still advances the cursor and bumps the revision, because moving the
        // settled cursor and clearing the frozen bound is a real state change of its own.
        let revision = applied(
            store
                .accept_batch(
                    SCOPE,
                    &expectation(Some(revision)),
                    &acceptance(
                        SESSION,
                        Some(point(5, 'b')),
                        point(9, 'd'),
                        vec![identity(SESSION, 6, 'e')],
                        vec![first.clone()],
                        Vec::new(),
                    ),
                )
                .await
                .unwrap(),
        );
        let stored = store.read(SCOPE).await.unwrap().unwrap();
        assert_eq!(stored.candidates.len(), 1, "one candidate id is stored once");
        assert_eq!(stored.candidates[0].rule_text, first.rule_text);
        assert_eq!(stored.candidates[0].control_generation, 11);
        assert_eq!(stored.candidates[0].model_id, "model-1");

        let revision = applied(
            store
                .freeze_upper_bound(
                    SCOPE,
                    &expectation(Some(revision)),
                    &frozen(SESSION, Some(point(9, 'd')), point(12, 'f')),
                )
                .await
                .unwrap(),
        );
        let before = bytes(&root, SCOPE).await;
        let changed = candidate(
            "candidate-1",
            "run the whole suite first",
            &[identity(SESSION, 10, 'f')],
        );
        let refusal = refusal(
            store
                .accept_batch(
                    SCOPE,
                    &expectation(Some(revision)),
                    &acceptance(
                        SESSION,
                        Some(point(9, 'd')),
                        point(12, 'f'),
                        vec![identity(SESSION, 10, 'f')],
                        vec![changed],
                        Vec::new(),
                    ),
                )
                .await
                .unwrap(),
        );

        assert_eq!(refusal, RulesSidecarRefusal::DuplicateCandidateConflict);
        assert_eq!(bytes(&root, SCOPE).await, before);
        assert_eq!(
            store.read(SCOPE).await.unwrap().unwrap().candidates[0].rule_text,
            "run the focused test first",
            "a refused duplicate must not overwrite the stored rule"
        );
    }

    /// Blocks the regression where a batch is accepted without its frozen bound or after the
    /// settled cursor moved under it, which would let one batch cover input another pass must
    /// still see.
    #[tokio::test]
    async fn an_acceptance_without_its_frozen_bound_or_with_a_moved_settled_is_refused() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().join("rules-sidecar");
        let store = sidecar_store(&root);

        let without_bound = refusal(
            store
                .accept_batch(
                    SCOPE,
                    &expectation(None),
                    &acceptance(
                        SESSION,
                        None,
                        point(5, 'b'),
                        Vec::new(),
                        Vec::new(),
                        Vec::new(),
                    ),
                )
                .await
                .unwrap(),
        );
        assert_eq!(without_bound, RulesSidecarRefusal::BoundNotFrozen);
        assert!(
            !record_path(&root, SCOPE).exists(),
            "an acceptance without a frozen bound must create no document"
        );

        let revision = applied(
            store
                .freeze_upper_bound(
                    SCOPE,
                    &expectation(None),
                    &first_bound(),
                )
                .await
                .unwrap(),
        );
        let before = bytes(&root, SCOPE).await;
        let another_upper = refusal(
            store
                .accept_batch(
                    SCOPE,
                    &expectation(Some(revision)),
                    &acceptance(
                        SESSION,
                        None,
                        point(9, 'd'),
                        Vec::new(),
                        Vec::new(),
                        Vec::new(),
                    ),
                )
                .await
                .unwrap(),
        );
        assert_eq!(
            another_upper,
            RulesSidecarRefusal::BoundNotFrozen,
            "the acceptance upper bound is not the frozen one"
        );
        assert_eq!(bytes(&root, SCOPE).await, before);

        let revision = applied(
            store
                .accept_batch(
                    SCOPE,
                    &expectation(Some(revision)),
                    &acceptance(
                        SESSION,
                        None,
                        point(5, 'b'),
                        Vec::new(),
                        Vec::new(),
                        Vec::new(),
                    ),
                )
                .await
                .unwrap(),
        );
        let revision = applied(
            store
                .freeze_upper_bound(
                    SCOPE,
                    &expectation(Some(revision)),
                    &frozen(SESSION, Some(point(5, 'b')), point(9, 'd')),
                )
                .await
                .unwrap(),
        );
        let before = bytes(&root, SCOPE).await;
        let moved_settled = refusal(
            store
                .accept_batch(
                    SCOPE,
                    &expectation(Some(revision)),
                    &acceptance(
                        SESSION,
                        Some(point(7, 'c')),
                        point(9, 'd'),
                        Vec::new(),
                        Vec::new(),
                        Vec::new(),
                    ),
                )
                .await
                .unwrap(),
        );
        assert_eq!(
            moved_settled,
            RulesSidecarRefusal::SettledUpperMismatch,
            "a batch that started from another settled point must not be accepted"
        );
        assert_eq!(bytes(&root, SCOPE).await, before);
    }

    /// Blocks the regression where a repeated freeze rewrites the document, or where a second
    /// freeze silently replaces the bound the running batch was generated from.
    #[tokio::test]
    async fn freezing_is_idempotent_for_one_bound_and_refuses_another() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().join("rules-sidecar");
        let store = sidecar_store(&root);
        let bound = frozen(SESSION, None, point(5, 'b'));

        let revision = applied(
            store
                .freeze_upper_bound(SCOPE, &expectation(None), &bound)
                .await
                .unwrap(),
        );
        let before = bytes(&root, SCOPE).await;
        let repeated = applied(
            store
                .freeze_upper_bound(SCOPE, &expectation(Some(revision)), &bound)
                .await
                .unwrap(),
        );
        assert_eq!(repeated, revision, "an identical freeze must not rewrite the document");
        assert_eq!(bytes(&root, SCOPE).await, before);

        let refusal = refusal(
            store
                .freeze_upper_bound(
                    SCOPE,
                    &expectation(Some(revision)),
                    &frozen(SESSION, None, point(9, 'd')),
                )
                .await
                .unwrap(),
        );
        assert_eq!(refusal, RulesSidecarRefusal::SettledUpperMismatch);
        assert_eq!(bytes(&root, SCOPE).await, before);
        assert_eq!(
            store.read(SCOPE).await.unwrap().unwrap().sessions[SESSION].frozen,
            Some(point(5, 'b'))
        );
    }

    /// Blocks the regression where the cursors, the accepted candidates or the revision live only
    /// in memory, so a restarted host re-reads or re-generates what it already settled.
    #[tokio::test]
    async fn reopening_the_same_root_reads_the_same_cursors_candidates_and_revision() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().join("rules-sidecar");
        let store = sidecar_store(&root);
        let item = identity(SESSION, 1, 'c');
        let revision = applied(
            store
                .freeze_upper_bound(
                    SCOPE,
                    &expectation(None),
                    &first_bound(),
                )
                .await
                .unwrap(),
        );
        let revision = applied(
            store
                .accept_batch(
                    SCOPE,
                    &expectation(Some(revision)),
                    &acceptance(
                        SESSION,
                        None,
                        point(5, 'b'),
                        vec![item.clone()],
                        vec![candidate("candidate-1", "run the focused test first", &[item])],
                        Vec::new(),
                    ),
                )
                .await
                .unwrap(),
        );
        let before = store.read(SCOPE).await.unwrap().unwrap();
        assert_eq!(before.file_revision, revision);
        assert_eq!(before.candidates.len(), 1);

        let reopened = sidecar_store(&root).read(SCOPE).await.unwrap().unwrap();
        assert_eq!(reopened, before, "a reopened store must observe the same sidecar");
        assert_eq!(reopened.file_revision, revision);
        assert_eq!(reopened.sessions[SESSION].settled, Some(point(5, 'b')));
        assert_eq!(reopened.candidates[0].provenance, vec![identity(SESSION, 1, 'c')]);
    }

    /// Blocks the regression where two scopes share one document, so one workspace's cursor
    /// would gate another workspace's learning.
    #[tokio::test]
    async fn two_scopes_over_one_root_use_two_files_and_never_mix_cursors() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().join("rules-sidecar");
        let store = sidecar_store(&root);

        applied(
            store
                .freeze_upper_bound(
                    "scope-a",
                    &expectation(None),
                    &frozen("session-a", None, point(5, 'b')),
                )
                .await
                .unwrap(),
        );
        applied(
            store
                .freeze_upper_bound(
                    "scope-b",
                    &expectation(None),
                    &frozen("session-b", None, point(2, 'f')),
                )
                .await
                .unwrap(),
        );

        let path_a = record_path(&root, "scope-a");
        let path_b = record_path(&root, "scope-b");
        assert_ne!(path_a, path_b);
        assert!(path_a.exists() && path_b.exists(), "each scope owns one file");
        let scope_a = store.read("scope-a").await.unwrap().unwrap();
        let scope_b = store.read("scope-b").await.unwrap().unwrap();
        assert_eq!(scope_a.scope, "scope-a");
        assert_eq!(scope_b.scope, "scope-b");
        assert!(scope_a.sessions.contains_key("session-a"));
        assert!(!scope_a.sessions.contains_key("session-b"));
        assert!(scope_b.sessions.contains_key("session-b"));
        assert_eq!(scope_b.sessions["session-b"].frozen, Some(point(2, 'f')));
        assert_eq!(
            store.read("scope-c").await.unwrap(),
            None,
            "an unwritten scope is absent, not a copy of another scope"
        );
    }

    /// Blocks the regression where a legitimate batch with no rule to add leaves the cursor where
    /// it was, so the same range is re-scanned on every wake-up.
    #[tokio::test]
    async fn a_zero_candidate_acceptance_advances_the_settled_cursor_and_clears_the_freeze() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().join("rules-sidecar");
        let store = sidecar_store(&root);
        let revision = applied(
            store
                .freeze_upper_bound(
                    SCOPE,
                    &expectation(None),
                    &first_bound(),
                )
                .await
                .unwrap(),
        );
        let revision = applied(
            store
                .accept_batch(
                    SCOPE,
                    &expectation(Some(revision)),
                    &acceptance(
                        SESSION,
                        None,
                        point(5, 'b'),
                        vec![identity(SESSION, 1, 'c')],
                        Vec::new(),
                        Vec::new(),
                    ),
                )
                .await
                .unwrap(),
        );

        let snapshot = store.read(SCOPE).await.unwrap().unwrap();
        assert_eq!(snapshot.file_revision, revision);
        assert_eq!(snapshot.candidates, Vec::new());
        assert_eq!(snapshot.sessions[SESSION].settled, Some(point(5, 'b')));
        assert_eq!(
            snapshot.sessions[SESSION].frozen, None,
            "the next batch must be free to freeze its own bound"
        );
    }

    /// Blocks the regression where an item excluded for its own length blocks the settled
    /// advance, so one pasted wall of text stops all later learning in that session.
    #[tokio::test]
    async fn excluded_overlong_items_are_recorded_and_do_not_block_the_settled_advance() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().join("rules-sidecar");
        let store = sidecar_store(&root);
        let kept = identity(SESSION, 1, 'c');
        let excluded = identity(SESSION, 2, 'd');
        let revision = applied(
            store
                .freeze_upper_bound(
                    SCOPE,
                    &expectation(None),
                    &first_bound(),
                )
                .await
                .unwrap(),
        );
        let revision = applied(
            store
                .accept_batch(
                    SCOPE,
                    &expectation(Some(revision)),
                    &acceptance(
                        SESSION,
                        None,
                        point(5, 'b'),
                        vec![kept.clone(), excluded.clone()],
                        vec![candidate("candidate-1", "run the focused test first", &[kept])],
                        vec![excluded.clone()],
                    ),
                )
                .await
                .unwrap(),
        );

        let snapshot = store.read(SCOPE).await.unwrap().unwrap();
        assert_eq!(revision, 2, "the acceptance advanced the file revision");
        assert_eq!(snapshot.sessions[SESSION].settled, Some(point(5, 'b')));
        assert_eq!(snapshot.candidates.len(), 1);
        let stored = document(&root, SCOPE).await;
        assert_eq!(
            stored["excluded_overlong"],
            json!([excluded]),
            "the terminal exclusion is recorded even though it does not move a cursor"
        );
    }

    /// Blocks the regression where a document written by a newer build is read with this build's
    /// rules, or rewritten into an older shape.
    #[tokio::test]
    async fn a_newer_unknown_schema_is_refused_without_touching_the_file() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().join("rules-sidecar");
        let store = sidecar_store(&root);
        let newer = json!({
            "schema_version": RULES_SIDECAR_SCHEMA_VERSION + 1,
            "scope": SCOPE,
            "file_revision": 4,
            "sessions": {},
            "candidates": [],
            "checkpoint_digest": digest('0'),
        });
        write_document(&root, SCOPE, &newer).await;
        let before = bytes(&root, SCOPE).await;

        let error = store.read(SCOPE).await.unwrap_err();
        assert_eq!(error.code(), "schema_unsupported");
        assert!(matches!(
            error,
            RulesSidecarError::SchemaUnsupported { version, .. }
                if version == RULES_SIDECAR_SCHEMA_VERSION + 1
        ));
        let refusal = refusal(
            store
                .freeze_upper_bound(
                    SCOPE,
                    &expectation(None),
                    &first_bound(),
                )
                .await
                .unwrap(),
        );
        assert_eq!(refusal, RulesSidecarRefusal::SchemaUnsupported);
        assert_eq!(bytes(&root, SCOPE).await, before, "a newer document is never rewritten");
    }

    /// Blocks the regression where a damaged or tampered document is treated as empty, reset or
    /// repaired, which would silently re-learn everything and lose the candidates.
    #[tokio::test]
    async fn corrupt_json_and_a_tampered_checkpoint_fail_closed_without_a_reset() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().join("rules-sidecar");
        let store = sidecar_store(&root);

        tokio::fs::create_dir_all(&root).await.unwrap();
        let corrupt_path = record_path(&root, "scope-corrupt");
        tokio::fs::write(&corrupt_path, b"{ not json").await.unwrap();
        let corrupt = tokio::fs::read(&corrupt_path).await.unwrap();
        let error = store.read("scope-corrupt").await.unwrap_err();
        assert_eq!(error.code(), "corrupt_record");
        let refused_mutation = refusal(
            store
                .freeze_upper_bound(
                    "scope-corrupt",
                    &expectation(None),
                    &first_bound(),
                )
                .await
                .unwrap(),
        );
        assert_eq!(refused_mutation, RulesSidecarRefusal::CorruptRecord);
        assert_eq!(
            tokio::fs::read(&corrupt_path).await.unwrap(),
            corrupt,
            "a corrupt document is neither repaired nor replaced"
        );

        let revision = applied(
            store
                .freeze_upper_bound(
                    SCOPE,
                    &expectation(None),
                    &first_bound(),
                )
                .await
                .unwrap(),
        );
        assert_eq!(revision, 1);
        let mut tampered = document(&root, SCOPE).await;
        tampered["checkpoint_digest"] = json!(digest('9'));
        write_document(&root, SCOPE, &tampered).await;
        let before = bytes(&root, SCOPE).await;

        let error = store.read(SCOPE).await.unwrap_err();
        assert_eq!(error.code(), "checkpoint_mismatch");
        let refusal = refusal(
            store
                .accept_batch(
                    SCOPE,
                    &expectation(Some(1)),
                    &acceptance(
                        SESSION,
                        None,
                        point(5, 'b'),
                        Vec::new(),
                        Vec::new(),
                        Vec::new(),
                    ),
                )
                .await
                .unwrap(),
        );
        assert_eq!(refusal, RulesSidecarRefusal::CheckpointMismatch);
        assert_eq!(bytes(&root, SCOPE).await, before, "a tampered document is never rewritten");
    }

    /// Blocks the regression where a session whose source moved is kept running, so later batches
    /// keep settling positions this host can no longer prove.
    #[tokio::test]
    async fn an_unverifiable_session_is_durable_keeps_its_settled_cursor_and_refuses_movement() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().join("rules-sidecar");
        let store = sidecar_store(&root);
        let revision = applied(
            store
                .freeze_upper_bound(
                    SCOPE,
                    &expectation(None),
                    &first_bound(),
                )
                .await
                .unwrap(),
        );
        let revision = applied(
            store
                .accept_batch(
                    SCOPE,
                    &expectation(Some(revision)),
                    &acceptance(
                        SESSION,
                        None,
                        point(5, 'b'),
                        Vec::new(),
                        Vec::new(),
                        Vec::new(),
                    ),
                )
                .await
                .unwrap(),
        );
        let revision = applied(
            store
                .mark_unverifiable(
                    SCOPE,
                    &expectation(Some(revision)),
                    SESSION,
                    RulesUnverifiableReason::RevisionChanged,
                )
                .await
                .unwrap(),
        );

        let snapshot = sidecar_store(&root).read(SCOPE).await.unwrap().unwrap();
        assert_eq!(
            snapshot.sessions[SESSION].unverifiable,
            Some(RulesUnverifiableReason::RevisionChanged),
            "the reason is durable across a reopen"
        );
        assert_eq!(
            snapshot.sessions[SESSION].settled,
            Some(point(5, 'b')),
            "marking a session unverifiable must not move or clear its settled cursor"
        );

        let before = bytes(&root, SCOPE).await;
        assert_eq!(
            refusal(
                store
                    .freeze_upper_bound(
                        SCOPE,
                        &expectation(Some(revision)),
                        &frozen(SESSION, Some(point(5, 'b')), point(9, 'd')),
                    )
                    .await
                    .unwrap()
            ),
            RulesSidecarRefusal::SessionUnverifiable
        );
        assert_eq!(
            refusal(
                store
                    .accept_batch(
                        SCOPE,
                        &expectation(Some(revision)),
                        &acceptance(
                            SESSION,
                            Some(point(5, 'b')),
                            point(9, 'd'),
                            Vec::new(),
                            Vec::new(),
                            Vec::new(),
                        ),
                    )
                    .await
                    .unwrap()
            ),
            RulesSidecarRefusal::SessionUnverifiable
        );
        assert_eq!(bytes(&root, SCOPE).await, before);
        assert!(
            matches!(
                store
                    .mark_unverifiable(
                        SCOPE,
                        &expectation(Some(revision)),
                        SESSION,
                        RulesUnverifiableReason::RevisionChanged,
                    )
                    .await
                    .unwrap(),
                RulesSidecarOutcome::Unverifiable { ref session_id } if session_id == SESSION
            ),
            "recording the same reason again is an idempotent no-op"
        );
        assert_eq!(
            refusal(
                store
                    .mark_unverifiable(
                        SCOPE,
                        &expectation(Some(revision)),
                        SESSION,
                        RulesUnverifiableReason::SettledTurnMissing,
                    )
                    .await
                    .unwrap()
            ),
            RulesSidecarRefusal::SessionUnverifiable,
            "a second, different reason is refused instead of overwriting the first"
        );
        assert_eq!(bytes(&root, SCOPE).await, before);
    }

    /// Blocks the regression where a generator can cite text the batch never carried, which would
    /// launder a rule from another session or from the assistant into this workspace's rules.
    #[tokio::test]
    async fn a_candidate_whose_provenance_is_outside_the_batch_is_refused() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().join("rules-sidecar");
        let store = sidecar_store(&root);
        let inside = identity(SESSION, 1, 'c');
        let outside = identity("another-session", 2, 'd');
        let revision = applied(
            store
                .freeze_upper_bound(
                    SCOPE,
                    &expectation(None),
                    &first_bound(),
                )
                .await
                .unwrap(),
        );
        let before = bytes(&root, SCOPE).await;

        let refusal = refusal(
            store
                .accept_batch(
                    SCOPE,
                    &expectation(Some(revision)),
                    &acceptance(
                        SESSION,
                        None,
                        point(5, 'b'),
                        vec![inside.clone()],
                        vec![candidate("candidate-1", "run the focused test first", &[outside])],
                        Vec::new(),
                    ),
                )
                .await
                .unwrap(),
        );

        assert_eq!(refusal, RulesSidecarRefusal::ProvenanceOutsideBatch);
        assert_eq!(bytes(&root, SCOPE).await, before);
        assert!(store.read(SCOPE).await.unwrap().unwrap().candidates.is_empty());
    }

    /// Blocks the regression where one acceptance carrying the same candidate id twice appends it
    /// twice, or stores two different payloads under one id.
    #[tokio::test]
    async fn an_in_batch_duplicate_id_with_a_different_payload_refuses_the_whole_call() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().join("rules-sidecar");
        let store = sidecar_store(&root);
        let item = identity(SESSION, 1, 'c');
        let revision = applied(
            store
                .freeze_upper_bound(SCOPE, &expectation(None), &first_bound())
                .await
                .unwrap(),
        );
        let before = bytes(&root, SCOPE).await;

        let refused = refusal(
            store
                .accept_batch(
                    SCOPE,
                    &expectation(Some(revision)),
                    &acceptance(
                        SESSION,
                        None,
                        point(5, 'b'),
                        vec![item.clone()],
                        vec![
                            candidate("candidate-1", "run the focused test first", &[item.clone()]),
                            candidate("candidate-1", "run the whole suite first", &[item]),
                        ],
                        Vec::new(),
                    ),
                )
                .await
                .unwrap(),
        );

        assert_eq!(refused, RulesSidecarRefusal::DuplicateCandidateConflict);
        assert_eq!(
            bytes(&root, SCOPE).await,
            before,
            "one id with two payloads in one batch must write nothing at all"
        );
        assert!(store.read(SCOPE).await.unwrap().unwrap().candidates.is_empty());
    }

    /// Blocks the regression where one acceptance carrying the same candidate twice stores it
    /// twice, so a later reader believes two rules were generated from one candidate.
    #[tokio::test]
    async fn an_in_batch_identical_duplicate_is_stored_once() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().join("rules-sidecar");
        let store = sidecar_store(&root);
        let item = identity(SESSION, 1, 'c');
        let repeated = candidate("candidate-1", "run the focused test first", &[item.clone()]);
        let revision = applied(
            store
                .freeze_upper_bound(SCOPE, &expectation(None), &first_bound())
                .await
                .unwrap(),
        );
        let revision = applied(
            store
                .accept_batch(
                    SCOPE,
                    &expectation(Some(revision)),
                    &acceptance(
                        SESSION,
                        None,
                        point(5, 'b'),
                        vec![item],
                        vec![repeated.clone(), repeated],
                        Vec::new(),
                    ),
                )
                .await
                .unwrap(),
        );

        let snapshot = store.read(SCOPE).await.unwrap().unwrap();
        assert_eq!(snapshot.file_revision, revision);
        assert_eq!(snapshot.candidates.len(), 1, "one candidate id is stored once");
        assert_eq!(snapshot.candidates[0].candidate_id, "candidate-1");
        assert_eq!(
            snapshot.sessions[SESSION].settled,
            Some(point(5, 'b')),
            "the interval settles once"
        );
    }

    /// Blocks the regression where an identity from another Session is accepted because it merely
    /// appears in the batch's item list, which would move a foreign Session's evidence into this
    /// Session's rules.
    #[tokio::test]
    async fn a_provenance_identity_from_another_session_is_refused() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().join("rules-sidecar");
        let store = sidecar_store(&root);
        let foreign = identity("another-session", 1, 'c');
        let revision = applied(
            store
                .freeze_upper_bound(SCOPE, &expectation(None), &first_bound())
                .await
                .unwrap(),
        );
        let before = bytes(&root, SCOPE).await;

        let refused = refusal(
            store
                .accept_batch(
                    SCOPE,
                    &expectation(Some(revision)),
                    &acceptance(
                        SESSION,
                        None,
                        point(5, 'b'),
                        vec![foreign.clone()],
                        vec![candidate("candidate-1", "run the focused test first", &[foreign])],
                        Vec::new(),
                    ),
                )
                .await
                .unwrap(),
        );

        assert_eq!(refused, RulesSidecarRefusal::ProvenanceOutsideBatch);
        assert_eq!(bytes(&root, SCOPE).await, before);
    }

    /// Blocks the regression where an excluded item from another Session is recorded in this
    /// Session's document, so the exclusion list stops describing the Session it belongs to.
    #[tokio::test]
    async fn an_excluded_overlong_identity_from_another_session_is_refused() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().join("rules-sidecar");
        let store = sidecar_store(&root);
        let revision = applied(
            store
                .freeze_upper_bound(SCOPE, &expectation(None), &first_bound())
                .await
                .unwrap(),
        );
        let before = bytes(&root, SCOPE).await;

        let refused = refusal(
            store
                .accept_batch(
                    SCOPE,
                    &expectation(Some(revision)),
                    &acceptance(
                        SESSION,
                        None,
                        point(5, 'b'),
                        vec![identity(SESSION, 1, 'c')],
                        Vec::new(),
                        vec![identity("another-session", 2, 'd')],
                    ),
                )
                .await
                .unwrap(),
        );

        assert_eq!(refused, RulesSidecarRefusal::ProvenanceOutsideBatch);
        assert_eq!(bytes(&root, SCOPE).await, before);
        let stored = document(&root, SCOPE).await;
        assert_eq!(stored["excluded_overlong"], json!([]));
    }

    /// Blocks the regression where a frozen bound covers nothing: an upper bound at or behind the
    /// settled point would let a batch read an empty or inverted range and settle it as progress.
    #[tokio::test]
    async fn freezing_an_empty_or_inverted_interval_is_refused() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().join("rules-sidecar");
        let store = sidecar_store(&root);

        for upper in [point(5, 'b'), point(3, 'c')] {
            let refused = refusal(
                store
                    .freeze_upper_bound(
                        SCOPE,
                        &expectation(None),
                        &frozen(SESSION, Some(point(5, 'b')), upper),
                    )
                    .await
                    .unwrap(),
            );
            assert_eq!(
                refused,
                RulesSidecarRefusal::IntervalNotAdvancing,
                "an upper bound at or before the settled point is not a batch"
            );
        }
        assert!(
            !record_path(&root, SCOPE).exists(),
            "a refused interval must create no document"
        );
    }

    /// Blocks the regression where an acceptance whose own interval does not advance settles a
    /// range that was never read, so the next pass skips a turn it never saw - and where a first
    /// batch, which declares no lower bound at all, is judged by that rule anyway.
    #[tokio::test]
    async fn an_equal_or_inverted_interval_on_a_settled_session_is_refused() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().join("rules-sidecar");
        let store = sidecar_store(&root);
        let revision = applied(
            store
                .freeze_upper_bound(SCOPE, &expectation(None), &first_bound())
                .await
                .unwrap(),
        );
        // The first batch declares no settled position; it settles the Session at turn five.
        let revision = applied(
            store
                .accept_batch(
                    SCOPE,
                    &expectation(Some(revision)),
                    &acceptance(
                        SESSION,
                        None,
                        point(5, 'b'),
                        Vec::new(),
                        Vec::new(),
                        Vec::new(),
                    ),
                )
                .await
                .unwrap(),
        );
        let settled_bytes = bytes(&root, SCOPE).await;

        for upper in [point(5, 'b'), point(3, 'c')] {
            let refused = refusal(
                store
                    .accept_batch(
                        SCOPE,
                        &expectation(Some(revision)),
                        &acceptance(
                            SESSION,
                            Some(point(5, 'b')),
                            upper,
                            Vec::new(),
                            Vec::new(),
                            Vec::new(),
                        ),
                    )
                    .await
                    .unwrap(),
            );
            assert_eq!(
                refused,
                RulesSidecarRefusal::IntervalNotAdvancing,
                "an upper bound at or behind the settled point is not a batch"
            );
            assert_eq!(bytes(&root, SCOPE).await, settled_bytes);
        }
        assert_eq!(
            store.read(SCOPE).await.unwrap().unwrap().sessions[SESSION].settled,
            Some(point(5, 'b')),
            "a refused interval leaves the settled cursor untouched"
        );
    }

    /// Blocks the regression where the first batch of a Session has to fabricate a settled
    /// position, so a Session whose only turn is index zero cannot be settled at all.
    #[tokio::test]
    async fn a_first_batch_over_the_only_turn_zero_is_accepted() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().join("rules-sidecar");
        let store = sidecar_store(&root);
        let revision = applied(
            store
                .freeze_upper_bound(SCOPE, &expectation(None), &turn_zero_bound())
                .await
                .unwrap(),
        );
        assert_eq!(revision, 1, "the freeze is the first revision");
        let revision = applied(
            store
                .accept_batch(
                    SCOPE,
                    &expectation(Some(revision)),
                    &acceptance(
                        SESSION,
                        None,
                        point(0, 'a'),
                        vec![identity(SESSION, 0, 'a')],
                        Vec::new(),
                        Vec::new(),
                    ),
                )
                .await
                .unwrap(),
        );
        assert_eq!(revision, 2, "one acceptance is one revision");

        let snapshot = store.read(SCOPE).await.unwrap().unwrap();
        assert_eq!(snapshot.file_revision, 2);
        assert_eq!(
            snapshot.sessions[SESSION].settled,
            Some(point(0, 'a')),
            "a Session whose only turn is index zero settles at zero"
        );
        assert_eq!(snapshot.sessions[SESSION].frozen, None);
    }

    /// Blocks the regression where a first batch invents a settled position the Session never had,
    /// so the store records a continuation from a range nobody ever settled.
    #[tokio::test]
    async fn a_first_batch_may_not_invent_a_settled_position() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().join("rules-sidecar");
        let store = sidecar_store(&root);
        let revision = applied(
            store
                .freeze_upper_bound(SCOPE, &expectation(None), &first_bound())
                .await
                .unwrap(),
        );
        let before = bytes(&root, SCOPE).await;

        let invented = refusal(
            store
                .accept_batch(
                    SCOPE,
                    &expectation(Some(revision)),
                    &acceptance(
                        SESSION,
                        Some(point(0, 'a')),
                        point(5, 'b'),
                        Vec::new(),
                        Vec::new(),
                        Vec::new(),
                    ),
                )
                .await
                .unwrap(),
        );
        assert_eq!(
            invented,
            RulesSidecarRefusal::SettledUpperMismatch,
            "a Session with nothing settled cannot be told it settled anything"
        );
        assert_eq!(bytes(&root, SCOPE).await, before);
        assert_eq!(
            store.read(SCOPE).await.unwrap().unwrap().sessions[SESSION].settled,
            None
        );

        // The same document accepts the same interval once the batch declares the true position,
        // so the refusal above came from the invented position and not from a dead write path.
        let revision = applied(
            store
                .accept_batch(
                    SCOPE,
                    &expectation(Some(revision)),
                    &acceptance(SESSION, None, point(5, 'b'), Vec::new(), Vec::new(), Vec::new()),
                )
                .await
                .unwrap(),
        );
        assert_eq!(revision, 2);
        assert_ne!(bytes(&root, SCOPE).await, before);
        assert_eq!(
            store.read(SCOPE).await.unwrap().unwrap().sessions[SESSION].settled,
            Some(point(5, 'b'))
        );
    }

    /// Blocks the regression where a later batch is accepted while declaring no settled position,
    /// so a batch that started nowhere overwrites a cursor another pass established.
    #[tokio::test]
    async fn a_later_batch_compares_the_settled_position_exactly() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().join("rules-sidecar");
        let store = sidecar_store(&root);
        let revision = applied(
            store
                .freeze_upper_bound(SCOPE, &expectation(None), &first_bound())
                .await
                .unwrap(),
        );
        let revision = applied(
            store
                .accept_batch(
                    SCOPE,
                    &expectation(Some(revision)),
                    &acceptance(SESSION, None, point(5, 'b'), Vec::new(), Vec::new(), Vec::new()),
                )
                .await
                .unwrap(),
        );
        let revision = applied(
            store
                .freeze_upper_bound(
                    SCOPE,
                    &expectation(Some(revision)),
                    &frozen(SESSION, Some(point(5, 'b')), point(9, 'd')),
                )
                .await
                .unwrap(),
        );
        let before = bytes(&root, SCOPE).await;

        let omitted = refusal(
            store
                .accept_batch(
                    SCOPE,
                    &expectation(Some(revision)),
                    &acceptance(SESSION, None, point(9, 'd'), Vec::new(), Vec::new(), Vec::new()),
                )
                .await
                .unwrap(),
        );
        assert_eq!(
            omitted,
            RulesSidecarRefusal::SettledUpperMismatch,
            "a settled Session cannot be told it never settled"
        );
        assert_eq!(bytes(&root, SCOPE).await, before);

        let revision = applied(
            store
                .accept_batch(
                    SCOPE,
                    &expectation(Some(revision)),
                    &acceptance(
                        SESSION,
                        Some(point(5, 'b')),
                        point(9, 'd'),
                        Vec::new(),
                        Vec::new(),
                        Vec::new(),
                    ),
                )
                .await
                .unwrap(),
        );
        assert_eq!(revision, 4);
        assert_eq!(
            store.read(SCOPE).await.unwrap().unwrap().sessions[SESSION].settled,
            Some(point(9, 'd'))
        );
    }

    /// Blocks the regression where replaying a first batch over turn zero counts as a second
    /// advance, moves the cursor or rewrites the document.
    #[tokio::test]
    async fn a_first_batch_over_turn_zero_replays_without_writing() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().join("rules-sidecar");
        let store = sidecar_store(&root);
        let batch = acceptance(
            SESSION,
            None,
            point(0, 'a'),
            vec![identity(SESSION, 0, 'a')],
            Vec::new(),
            Vec::new(),
        );
        let revision = applied(
            store
                .freeze_upper_bound(SCOPE, &expectation(None), &turn_zero_bound())
                .await
                .unwrap(),
        );
        let revision = applied(
            store
                .accept_batch(SCOPE, &expectation(Some(revision)), &batch)
                .await
                .unwrap(),
        );
        let settled_bytes = bytes(&root, SCOPE).await;
        let settled = store.read(SCOPE).await.unwrap().unwrap();

        let replayed_revision = replayed(
            store
                .accept_batch(SCOPE, &expectation(Some(revision)), &batch)
                .await
                .unwrap(),
        );

        assert_eq!(
            replayed_revision, revision,
            "a replay reports the revision the settled range already has"
        );
        assert_eq!(bytes(&root, SCOPE).await, settled_bytes, "a replay writes nothing");
        assert_eq!(
            store.read(SCOPE).await.unwrap().unwrap(),
            settled,
            "a replay moves no cursor and stores no candidate"
        );
        assert_eq!(settled.sessions[SESSION].settled, Some(point(0, 'a')));
        assert_eq!(settled.sessions[SESSION].frozen, None);
    }

    /// Blocks the regression where the cursor of a first batch over turn zero is outside the
    /// checkpoint, so a reopened or tampered document cannot be told apart from a valid one.
    #[tokio::test]
    async fn the_checkpoint_covers_a_first_batch_over_turn_zero() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().join("rules-sidecar");
        let store = sidecar_store(&root);
        let revision = applied(
            store
                .freeze_upper_bound(SCOPE, &expectation(None), &turn_zero_bound())
                .await
                .unwrap(),
        );
        applied(
            store
                .accept_batch(
                    SCOPE,
                    &expectation(Some(revision)),
                    &acceptance(SESSION, None, point(0, 'a'), Vec::new(), Vec::new(), Vec::new()),
                )
                .await
                .unwrap(),
        );

        let reopened = sidecar_store(&root).read(SCOPE).await.unwrap().unwrap();
        assert_eq!(
            reopened.sessions[SESSION].settled,
            Some(point(0, 'a')),
            "the turn-zero cursor verifies against the checkpoint"
        );
        assert_eq!(reopened.sessions[SESSION].frozen, None);
        assert_eq!(reopened.file_revision, 2);

        let original = document(&root, SCOPE).await;
        let mut tampered = original.clone();
        tampered["sessions"][SESSION]["settled"]["turn_index"] = json!(1);
        write_document(&root, SCOPE, &tampered).await;
        let tampered_bytes = bytes(&root, SCOPE).await;
        assert_eq!(
            sidecar_store(&root).read(SCOPE).await.unwrap_err().code(),
            "checkpoint_mismatch",
            "a moved turn-zero cursor no longer matches the checkpoint"
        );
        assert_eq!(
            bytes(&root, SCOPE).await,
            tampered_bytes,
            "a tampered document is never rewritten"
        );

        // Control: the untouched document verifies again, so the refusal came from the edit.
        write_document(&root, SCOPE, &original).await;
        let restored = sidecar_store(&root).read(SCOPE).await.unwrap().unwrap();
        assert_eq!(restored.sessions[SESSION].settled, Some(point(0, 'a')));
    }

    /// Blocks the regression where a batch that died with its bound frozen leaves the Session
    /// stuck forever, or where reclaiming it settles the same range twice.
    #[tokio::test]
    async fn a_crashed_frozen_bound_can_be_reclaimed_and_rescanned() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().join("rules-sidecar");
        let item = identity(SESSION, 1, 'c');
        let revision = applied(
            sidecar_store(&root)
                .freeze_upper_bound(SCOPE, &expectation(None), &first_bound())
                .await
                .unwrap(),
        );
        let frozen_bytes = bytes(&root, SCOPE).await;

        // The process died after freezing: the bound is still on disk, nothing was settled.
        let reopened = sidecar_store(&root);
        let crashed = reopened.read(SCOPE).await.unwrap().unwrap();
        assert_eq!(
            crashed.sessions[SESSION].frozen,
            Some(point(5, 'b')),
            "a crashed bound stays visible so it can be reclaimed"
        );
        assert_eq!(crashed.sessions[SESSION].settled, None);

        assert_eq!(
            applied(
                reopened
                    .freeze_upper_bound(
                        SCOPE,
                        &expectation(Some(revision)),
                        &first_bound(),
                    )
                    .await
                    .unwrap()
            ),
            revision,
            "freezing the identical bound again is idempotent"
        );
        assert_eq!(bytes(&root, SCOPE).await, frozen_bytes);
        assert_eq!(
            refusal(
                reopened
                    .freeze_upper_bound(
                        SCOPE,
                        &expectation(Some(revision)),
                        &frozen(SESSION, None, point(9, 'd')),
                    )
                    .await
                    .unwrap()
            ),
            RulesSidecarRefusal::SettledUpperMismatch,
            "another bound is still refused while one is frozen"
        );

        let revision = applied(
            reopened
                .accept_batch(
                    SCOPE,
                    &expectation(Some(revision)),
                    &acceptance(
                        SESSION,
                        None,
                        point(5, 'b'),
                        vec![item.clone()],
                        vec![candidate("candidate-1", "run the focused test first", &[item])],
                        Vec::new(),
                    ),
                )
                .await
                .unwrap(),
        );
        let settled = reopened.read(SCOPE).await.unwrap().unwrap();
        assert_eq!(settled.file_revision, revision);
        assert_eq!(
            settled.sessions[SESSION].settled,
            Some(point(5, 'b')),
            "the rescanned interval settles exactly once"
        );
        assert_eq!(settled.sessions[SESSION].frozen, None);
        assert_eq!(settled.candidates.len(), 1);
    }

    /// Blocks the regression where re-delivering an already settled range moves the cursor or
    /// rewrites the document, so a replay looks like new progress.
    #[tokio::test]
    async fn an_exact_replay_of_a_settled_range_answers_replayed_without_writing() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().join("rules-sidecar");
        let store = sidecar_store(&root);
        let item = identity(SESSION, 1, 'c');
        let batch = acceptance(
            SESSION,
            None,
            point(5, 'b'),
            vec![item.clone()],
            vec![candidate("candidate-1", "run the focused test first", &[item])],
            Vec::new(),
        );
        let revision = applied(
            store
                .freeze_upper_bound(SCOPE, &expectation(None), &first_bound())
                .await
                .unwrap(),
        );
        let revision = applied(
            store
                .accept_batch(SCOPE, &expectation(Some(revision)), &batch)
                .await
                .unwrap(),
        );
        let settled_bytes = bytes(&root, SCOPE).await;
        let settled = store.read(SCOPE).await.unwrap().unwrap();
        assert_eq!(settled.sessions[SESSION].settled, Some(point(5, 'b')));

        let replayed_revision = replayed(
            store
                .accept_batch(SCOPE, &expectation(Some(revision)), &batch)
                .await
                .unwrap(),
        );

        assert_eq!(replayed_revision, revision, "a replay reports the current revision");
        assert_eq!(bytes(&root, SCOPE).await, settled_bytes, "a replay writes nothing");
        let after = store.read(SCOPE).await.unwrap().unwrap();
        assert_eq!(after, settled, "a replay changes no cursor and no candidate");
        assert_eq!(
            after.sessions[SESSION].frozen, None,
            "a replay must not resurrect a frozen bound"
        );
    }

    /// Blocks the regression where a replay that carries new work is swallowed as a no-op, so a
    /// candidate or an exclusion that was never stored is silently lost.
    #[tokio::test]
    async fn a_replay_carrying_a_new_candidate_or_exclusion_is_refused_as_already_settled() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().join("rules-sidecar");
        let store = sidecar_store(&root);
        let item = identity(SESSION, 1, 'c');
        let revision = applied(
            store
                .freeze_upper_bound(SCOPE, &expectation(None), &first_bound())
                .await
                .unwrap(),
        );
        let revision = applied(
            store
                .accept_batch(
                    SCOPE,
                    &expectation(Some(revision)),
                    &acceptance(
                        SESSION,
                        None,
                        point(5, 'b'),
                        vec![item.clone()],
                        vec![candidate(
                            "candidate-1",
                            "run the focused test first",
                            &[item.clone()],
                        )],
                        Vec::new(),
                    ),
                )
                .await
                .unwrap(),
        );
        let before = bytes(&root, SCOPE).await;

        let with_new_candidate = acceptance(
            SESSION,
            None,
            point(5, 'b'),
            vec![item.clone()],
            vec![
                candidate("candidate-1", "run the focused test first", &[item.clone()]),
                candidate("candidate-2", "run the whole suite first", &[item.clone()]),
            ],
            Vec::new(),
        );
        assert_eq!(
            refusal(
                store
                    .accept_batch(SCOPE, &expectation(Some(revision)), &with_new_candidate)
                    .await
                    .unwrap()
            ),
            RulesSidecarRefusal::AlreadySettled
        );
        assert_eq!(bytes(&root, SCOPE).await, before);

        let with_new_exclusion = acceptance(
            SESSION,
            None,
            point(5, 'b'),
            vec![item.clone()],
            vec![candidate("candidate-1", "run the focused test first", &[item])],
            vec![identity(SESSION, 2, 'd')],
        );
        assert_eq!(
            refusal(
                store
                    .accept_batch(SCOPE, &expectation(Some(revision)), &with_new_exclusion)
                    .await
                    .unwrap()
            ),
            RulesSidecarRefusal::AlreadySettled
        );
        assert_eq!(bytes(&root, SCOPE).await, before);
        assert_eq!(store.read(SCOPE).await.unwrap().unwrap().candidates.len(), 1);

        let with_new_skip = acceptance_skipping(
            SESSION,
            None,
            point(5, 'b'),
            vec![identity(SESSION, 1, 'c')],
            vec![candidate(
                "candidate-1",
                "run the focused test first",
                &[identity(SESSION, 1, 'c')],
            )],
            Vec::new(),
            vec![identity(SESSION, 2, 'd')],
        );
        assert_eq!(
            refusal(
                store
                    .accept_batch(SCOPE, &expectation(Some(revision)), &with_new_skip)
                    .await
                    .unwrap()
            ),
            RulesSidecarRefusal::AlreadySettled,
            "a replay may not introduce a skip the settled batch never carried"
        );
        assert_eq!(bytes(&root, SCOPE).await, before);
    }

    /// Blocks the regression where one confirmed bad input either blocks its Session forever or is
    /// skipped without a durable trace of the attempts.
    #[tokio::test]
    async fn a_recorded_bad_input_can_be_skipped_and_the_batch_still_settles() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().join("rules-sidecar");
        let store = sidecar_store(&root);
        let bad = identity(SESSION, 2, 'd');

        let revision = applied(
            store
                .record_bad_input(SCOPE, &expectation(None), SESSION, &bad, "revision_changed")
                .await
                .unwrap(),
        );
        assert_eq!(revision, 1);
        let revision = applied(
            store
                .record_bad_input(
                    SCOPE,
                    &expectation(Some(revision)),
                    SESSION,
                    &bad,
                    "revision_changed",
                )
                .await
                .unwrap(),
        );
        assert_eq!(revision, 2, "every attempt is one revision");
        let attempted = document(&root, SCOPE).await;
        assert_eq!(attempted["bad_inputs"][0]["attempts"], json!(2));
        assert_eq!(attempted["bad_inputs"][0]["reason_code"], json!("revision_changed"));
        assert_eq!(
            attempted["bad_inputs"][0]["identity"]["message_id"],
            json!("message-2"),
            "the record names the identity, never the text"
        );
        let snapshot = store.read(SCOPE).await.unwrap().unwrap();
        assert_eq!(
            snapshot.bad_inputs.get(&bad).map(|record| record.attempts),
            Some(2),
            "the caller can read the attempts it has to compare with its own ceiling"
        );

        let revision = applied(
            store
                .freeze_upper_bound(SCOPE, &expectation(Some(revision)), &first_bound())
                .await
                .unwrap(),
        );
        let revision = applied(
            store
                .accept_batch(
                    SCOPE,
                    &expectation(Some(revision)),
                    &acceptance_skipping(
                        SESSION,
                        None,
                        point(5, 'b'),
                        vec![bad.clone()],
                        Vec::new(),
                        Vec::new(),
                        vec![bad.clone()],
                    ),
                )
                .await
                .unwrap(),
        );
        let settled = store.read(SCOPE).await.unwrap().unwrap();
        assert_eq!(settled.file_revision, revision);
        assert_eq!(
            settled.sessions[SESSION].settled,
            Some(point(5, 'b')),
            "a bounded skip lets the interval settle instead of blocking it"
        );
        assert_eq!(settled.sessions[SESSION].frozen, None);
    }

    /// Blocks the regression where an acceptance drops an item on the strength of a skip the store
    /// never recorded, which would hide a lost turn behind a successful settle.
    #[tokio::test]
    async fn a_skip_without_a_recorded_bad_input_is_refused() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().join("rules-sidecar");
        let store = sidecar_store(&root);
        let unrecorded = identity(SESSION, 2, 'd');
        let revision = applied(
            store
                .freeze_upper_bound(SCOPE, &expectation(None), &first_bound())
                .await
                .unwrap(),
        );
        let before = bytes(&root, SCOPE).await;

        let refused = refusal(
            store
                .accept_batch(
                    SCOPE,
                    &expectation(Some(revision)),
                    &acceptance_skipping(
                        SESSION,
                        None,
                        point(5, 'b'),
                        vec![unrecorded.clone()],
                        Vec::new(),
                        Vec::new(),
                        vec![unrecorded.clone()],
                    ),
                )
                .await
                .unwrap(),
        );

        assert_eq!(refused, RulesSidecarRefusal::BadInputNotRecorded);
        assert_eq!(bytes(&root, SCOPE).await, before);
        assert_eq!(store.read(SCOPE).await.unwrap().unwrap().sessions[SESSION].settled, None);

        // A bad input recorded for another Session cannot be used to skip here either.
        let foreign = identity("another-session", 2, 'e');
        assert_eq!(
            refusal(
                store
                    .record_bad_input(
                        SCOPE,
                        &expectation(Some(revision)),
                        SESSION,
                        &foreign,
                        "revision_changed",
                    )
                    .await
                    .unwrap()
            ),
            RulesSidecarRefusal::ProvenanceOutsideBatch
        );
    }

    /// Blocks the regression where the "unsupported schema" and "tampered checkpoint" cases pass
    /// only because the write path was never reachable: every no-write assertion here is paired
    /// with a control that writes the same document once it is valid again.
    #[tokio::test]
    async fn the_schema_and_checkpoint_refusals_are_distinguishable_from_a_writable_control() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().join("rules-sidecar");
        let store = sidecar_store(&root);
        let batch = acceptance(
            SESSION,
            None,
            point(5, 'b'),
            Vec::new(),
            Vec::new(),
            Vec::new(),
        );

        for scope in ["control", "newer", "tampered"] {
            assert_eq!(
                applied(
                    store
                        .freeze_upper_bound(
                            scope,
                            &expectation(None),
                            &first_bound(),
                        )
                        .await
                        .unwrap()
                ),
                1
            );
        }

        // Control: an untouched document accepts and its bytes change, so every refusal below is
        // proved to come from the damaged field and not from an unreachable write path.
        let control_bytes = bytes(&root, "control").await;
        assert_eq!(
            applied(
                store
                    .accept_batch("control", &expectation(Some(1)), &batch)
                    .await
                    .unwrap()
            ),
            2
        );
        assert_ne!(
            bytes(&root, "control").await,
            control_bytes,
            "the control path really writes"
        );

        // A newer schema: the same document one version ahead.
        let mut newer = document(&root, "newer").await;
        newer["schema_version"] = json!(RULES_SIDECAR_SCHEMA_VERSION + 1);
        write_document(&root, "newer", &newer).await;
        let newer_bytes = bytes(&root, "newer").await;
        assert_eq!(store.read("newer").await.unwrap_err().code(), "schema_unsupported");
        assert_eq!(
            refusal(
                store
                    .accept_batch("newer", &expectation(Some(1)), &batch)
                    .await
                    .unwrap()
            ),
            RulesSidecarRefusal::SchemaUnsupported
        );
        assert_eq!(bytes(&root, "newer").await, newer_bytes);
        // Control for this fixture: restoring the current version makes the same call write.
        let mut restored = document(&root, "newer").await;
        restored["schema_version"] = json!(RULES_SIDECAR_SCHEMA_VERSION);
        write_document(&root, "newer", &restored).await;
        let restored_bytes = bytes(&root, "newer").await;
        assert_eq!(
            applied(
                store
                    .accept_batch("newer", &expectation(Some(1)), &batch)
                    .await
                    .unwrap()
            ),
            2,
            "the newer-schema refusal came from the version, not from a dead path"
        );
        assert_ne!(bytes(&root, "newer").await, restored_bytes);

        // A tampered checkpoint: a current document whose digest no longer matches its contents.
        let valid = document(&root, "tampered").await;
        let mut tampered = valid.clone();
        tampered["checkpoint_digest"] = json!(digest('9'));
        write_document(&root, "tampered", &tampered).await;
        let tampered_bytes = bytes(&root, "tampered").await;
        assert_eq!(
            store.read("tampered").await.unwrap_err().code(),
            "checkpoint_mismatch"
        );
        assert_eq!(
            refusal(
                store
                    .accept_batch("tampered", &expectation(Some(1)), &batch)
                    .await
                    .unwrap()
            ),
            RulesSidecarRefusal::CheckpointMismatch
        );
        assert_eq!(bytes(&root, "tampered").await, tampered_bytes);
        // Control for this fixture: restoring the document that matches its own checkpoint makes
        // the same call write, so the refusal above was caused by the digest alone.
        write_document(&root, "tampered", &valid).await;
        let restored_tampered_bytes = bytes(&root, "tampered").await;
        assert_eq!(
            applied(
                store
                    .accept_batch("tampered", &expectation(Some(1)), &batch)
                    .await
                    .unwrap()
            ),
            2
        );
        assert_ne!(bytes(&root, "tampered").await, restored_tampered_bytes);
    }

    /// Blocks the regression where an OFF/ON cycle, a restart or a maintenance call clears the
    /// learning record; retention is the absence of such a path, not a policy in this store.
    #[tokio::test]
    async fn nothing_clears_the_record_and_no_clear_path_exists() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().join("rules-sidecar");
        let store = sidecar_store(&root);
        let item = identity(SESSION, 1, 'c');
        let revision = applied(
            store
                .freeze_upper_bound(
                    SCOPE,
                    &expectation(None),
                    &first_bound(),
                )
                .await
                .unwrap(),
        );
        applied(
            store
                .accept_batch(
                    SCOPE,
                    &expectation(Some(revision)),
                    &acceptance(
                        SESSION,
                        None,
                        point(5, 'b'),
                        vec![item.clone()],
                        vec![candidate("candidate-1", "run the focused test first", &[item])],
                        Vec::new(),
                    ),
                )
                .await
                .unwrap(),
        );
        let before = store.read(SCOPE).await.unwrap().unwrap();

        // The OFF period is simply a period of not calling the store.
        let after_off_period = sidecar_store(&root).read(SCOPE).await.unwrap().unwrap();
        assert_eq!(after_off_period, before);
        assert_eq!(after_off_period.candidates.len(), 1);
        assert_eq!(after_off_period.sessions[SESSION].settled, Some(point(5, 'b')));

        // The module's public surface is a closed set: no clear, delete, purge or expiry path may
        // appear without failing this pin. The one reset it exposes is the user-initiated
        // learning-progress reset, which keeps every accepted candidate.
        let source = include_str!("workspace_intelligence_rules_sidecar.rs");
        let production = source.split("#[cfg(test)]").next().unwrap();
        let mut public_functions: BTreeSet<String> = BTreeSet::new();
        for line in production.lines() {
            let trimmed = line.trim_start();
            let Some(rest) = trimmed.strip_prefix("pub ") else {
                continue;
            };
            let rest = rest.strip_prefix("async ").unwrap_or(rest);
            let Some(rest) = rest.strip_prefix("fn ") else {
                continue;
            };
            let name: String = rest
                .chars()
                .take_while(|character| character.is_alphanumeric() || *character == '_')
                .collect();
            public_functions.insert(name);
        }
        assert_eq!(
            public_functions,
            BTreeSet::from([
                "accept_batch".to_string(),
                "code".to_string(),
                "freeze_upper_bound".to_string(),
                "mark_unverifiable".to_string(),
                "new".to_string(),
                "read".to_string(),
                "record_bad_input".to_string(),
                "release_upper_bound".to_string(),
                "reset_learning_progress".to_string(),
            ]),
            "the store exposes one progress-only reset, one bound-only release and no clear, \
             delete, purge or expiry path"
        );
        let reset_functions: BTreeSet<&String> = public_functions
            .iter()
            .filter(|name| name.contains("reset") || name.contains("restart"))
            .collect();
        assert_eq!(
            reset_functions,
            BTreeSet::from([&"reset_learning_progress".to_string()]),
            "no other reset exists, so a candidate or a document cannot be discarded through one"
        );
        // A removal call is the only way a record could disappear without a public method named
        // for it, so the production half may not reach one either.
        for forbidden in [".remove_file(", ".remove_dir(", "std::fs::remove"] {
            assert!(
                !production.contains(forbidden),
                "the store must not be able to drop a record: {forbidden}"
            );
        }
    }

    /// The second scope and second Session the reset tests keep isolated from the first.
    const OTHER_SCOPE: &str = "workspace-b@host-1";
    const SECOND_SESSION: &str = "session-2";

    fn reset_revision(outcome: RulesResetOutcome) -> u64 {
        match outcome {
            RulesResetOutcome::Reset { revision } => revision,
            other => panic!("expected a reset outcome, observed {other:?}"),
        }
    }

    fn already_reset(outcome: RulesResetOutcome) -> Option<u64> {
        match outcome {
            RulesResetOutcome::AlreadyReset { revision } => revision,
            other => panic!("expected an already-reset outcome, observed {other:?}"),
        }
    }

    fn reset_refusal(outcome: RulesResetOutcome) -> RulesSidecarRefusal {
        match outcome {
            RulesResetOutcome::Rejected(refusal) => refusal,
            other => panic!("expected a refused reset, observed {other:?}"),
        }
    }

    /// Blocks the regression where discarding learning progress also discards the rules that
    /// progress produced, or leaves one piece of progress - a cursor, an unverifiable mark, a
    /// bad-input attempt, an exclusion - behind.
    #[tokio::test]
    async fn a_progress_reset_discards_cursors_and_keeps_every_candidate() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().join("rules-sidecar");
        let store = sidecar_store(&root);
        let kept = identity(SESSION, 5, 'b');
        let excluded = identity(SESSION, 6, 'c');
        let revision = applied(
            store
                .freeze_upper_bound(SCOPE, &expectation(None), &first_bound())
                .await
                .unwrap(),
        );
        let revision = applied(
            store
                .accept_batch(
                    SCOPE,
                    &expectation(Some(revision)),
                    &acceptance(
                        SESSION,
                        None,
                        point(5, 'b'),
                        vec![kept.clone(), excluded.clone()],
                        vec![candidate(
                            "candidate-1",
                            "run the focused test first",
                            &[kept],
                        )],
                        vec![excluded],
                    ),
                )
                .await
                .unwrap(),
        );
        let revision = applied(
            store
                .mark_unverifiable(
                    SCOPE,
                    &expectation(Some(revision)),
                    SECOND_SESSION,
                    RulesUnverifiableReason::SettledTurnMissing,
                )
                .await
                .unwrap(),
        );
        let revision = applied(
            store
                .record_bad_input(
                    SCOPE,
                    &expectation(Some(revision)),
                    SESSION,
                    &identity(SESSION, 7, 'd'),
                    "unreadable_turn",
                )
                .await
                .unwrap(),
        );

        let before = store.read(SCOPE).await.unwrap().unwrap();
        assert_eq!(before.candidates.len(), 1);
        assert_eq!(before.sessions.len(), 2);
        assert_eq!(before.bad_inputs.len(), 1);
        let stored_before = document(&root, SCOPE).await;
        assert_eq!(
            stored_before["excluded_overlong"],
            json!([identity(SESSION, 6, 'c')])
        );
        let bytes_before = bytes(&root, SCOPE).await;

        let reset = reset_revision(
            store
                .reset_learning_progress(SCOPE, &expectation(Some(revision)))
                .await
                .unwrap(),
        );
        assert_eq!(reset, revision + 1, "the reset advances the revision once");

        let after = store.read(SCOPE).await.unwrap().unwrap();
        assert!(
            after.sessions.is_empty(),
            "no Session keeps a settled cursor, a frozen bound or an unverifiable mark"
        );
        assert!(
            after.bad_inputs.is_empty(),
            "no bad-input attempt is remembered across a reset"
        );
        assert_eq!(
            after.candidates, before.candidates,
            "a candidate is a rule, not progress: every one survives the reset exactly"
        );
        assert_eq!(after.schema_version, before.schema_version);
        assert_eq!(after.scope, before.scope);
        assert_eq!(after.file_revision, reset);
        let stored_after = document(&root, SCOPE).await;
        assert_eq!(
            stored_after["excluded_overlong"],
            json!([]),
            "the exclusion accounting is progress and is discarded with the cursors"
        );
        assert_ne!(
            bytes(&root, SCOPE).await,
            bytes_before,
            "the reset did write once, so the repeated call below is a real no-op"
        );

        // Repeating the reset is the already-satisfied answer: nothing to discard, nothing written.
        let cleared = bytes(&root, SCOPE).await;
        assert_eq!(
            already_reset(
                store
                    .reset_learning_progress(SCOPE, &expectation(Some(reset)))
                    .await
                    .unwrap()
            ),
            Some(reset)
        );
        assert_eq!(bytes(&root, SCOPE).await, cleared);
        assert_eq!(
            sidecar_store(&root)
                .read(SCOPE)
                .await
                .unwrap()
                .unwrap()
                .candidates,
            before.candidates,
            "the candidate also survives a reopen after two resets"
        );
    }

    /// Blocks a reset that reaches beyond its own scope: another scope's document, its cursors and
    /// its candidates are not this scope's progress.
    #[tokio::test]
    async fn a_progress_reset_leaves_another_scope_untouched() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().join("rules-sidecar");
        let store = sidecar_store(&root);
        for scope in [SCOPE, OTHER_SCOPE] {
            let item = identity(SESSION, 4, 'e');
            let revision = applied(
                store
                    .freeze_upper_bound(scope, &expectation(None), &first_bound())
                    .await
                    .unwrap(),
            );
            applied(
                store
                    .accept_batch(
                        scope,
                        &expectation(Some(revision)),
                        &acceptance(
                            SESSION,
                            None,
                            point(5, 'b'),
                            vec![item.clone()],
                            vec![candidate(
                                "candidate-1",
                                "run the focused test first",
                                &[item],
                            )],
                            Vec::new(),
                        ),
                    )
                    .await
                    .unwrap(),
            );
        }
        let other_before = store.read(OTHER_SCOPE).await.unwrap().unwrap();
        let other_bytes = bytes(&root, OTHER_SCOPE).await;
        let revision = store.read(SCOPE).await.unwrap().unwrap().file_revision;

        reset_revision(
            store
                .reset_learning_progress(SCOPE, &expectation(Some(revision)))
                .await
                .unwrap(),
        );

        assert!(store.read(SCOPE).await.unwrap().unwrap().sessions.is_empty());
        assert_eq!(
            store.read(OTHER_SCOPE).await.unwrap().unwrap(),
            other_before,
            "another scope keeps its cursors, its accounting and its candidates"
        );
        assert_eq!(
            bytes(&root, OTHER_SCOPE).await,
            other_bytes,
            "another scope's document is byte-identical after the reset"
        );
    }

    /// Blocks a reset creating a document, a directory or a lock file for a scope it does not have
    /// to touch: a reset is not a way to materialise a scope.
    #[tokio::test]
    async fn a_progress_reset_of_an_absent_scope_creates_nothing() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().join("missing-sidecar");
        let store = sidecar_store(&root);

        assert_eq!(
            already_reset(
                store
                    .reset_learning_progress(SCOPE, &expectation(None))
                    .await
                    .unwrap()
            ),
            None,
            "a scope with no document reports that there was nothing to reset"
        );
        assert!(!root.exists(), "a reset must not create the sidecar root");
        assert!(!record_path(&root, SCOPE).exists());
        assert_eq!(store.read(SCOPE).await.unwrap(), None);
    }

    /// Blocks a reset that repairs, truncates or replaces a document it cannot verify, which would
    /// turn a fail-closed read into a silent loss of the learning record.
    #[tokio::test]
    async fn a_progress_reset_refuses_a_document_it_cannot_verify() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().join("rules-sidecar");
        let store = sidecar_store(&root);

        let revision = applied(
            store
                .freeze_upper_bound(SCOPE, &expectation(None), &first_bound())
                .await
                .unwrap(),
        );
        let revision = applied(
            store
                .mark_unverifiable(
                    SCOPE,
                    &expectation(Some(revision)),
                    SECOND_SESSION,
                    RulesUnverifiableReason::SettledTurnMissing,
                )
                .await
                .unwrap(),
        );

        // Control: the same call on the intact document does reset, so the refusals below are not
        // passing because the write path was unreachable.
        let control = reset_revision(
            store
                .reset_learning_progress(SCOPE, &expectation(Some(revision)))
                .await
                .unwrap(),
        );
        assert_eq!(control, revision + 1);
        assert!(store.read(SCOPE).await.unwrap().unwrap().sessions.is_empty());

        // A tampered checkpoint is refused and left exactly as it was.
        let mut tampered = document(&root, SCOPE).await;
        tampered["checkpoint_digest"] = json!(digest('9'));
        write_document(&root, SCOPE, &tampered).await;
        let tampered_bytes = bytes(&root, SCOPE).await;
        assert_eq!(
            reset_refusal(
                store
                    .reset_learning_progress(SCOPE, &expectation(Some(control)))
                    .await
                    .unwrap()
            ),
            RulesSidecarRefusal::CheckpointMismatch
        );
        assert_eq!(bytes(&root, SCOPE).await, tampered_bytes);

        // Unparseable bytes are refused the same way.
        let corrupt_path = record_path(&root, "scope-corrupt");
        tokio::fs::write(&corrupt_path, b"{ not json").await.unwrap();
        let corrupt = tokio::fs::read(&corrupt_path).await.unwrap();
        assert_eq!(
            reset_refusal(
                store
                    .reset_learning_progress("scope-corrupt", &expectation(Some(0)))
                    .await
                    .unwrap()
            ),
            RulesSidecarRefusal::CorruptRecord
        );
        assert_eq!(tokio::fs::read(&corrupt_path).await.unwrap(), corrupt);
    }

    /// Blocks the regression where an absent record reads as an empty document, so a caller would
    /// believe it observed a settled cursor of zero and a candidate list of none.
    #[tokio::test]
    async fn an_absent_record_reads_as_none_and_creates_nothing() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().join("missing-sidecar");
        let store = sidecar_store(&root);

        assert_eq!(store.read(SCOPE).await.unwrap(), None);
        assert_eq!(store.read("another-scope").await.unwrap(), None);
        assert!(!root.exists(), "a read must not create the sidecar root");

        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().join("empty-sidecar");
        tokio::fs::create_dir_all(&root).await.unwrap();
        let store = sidecar_store(&root);
        assert_eq!(store.read(SCOPE).await.unwrap(), None);
        assert!(!record_path(&root, SCOPE).exists(), "a read must not create a document");
        let mut entries = tokio::fs::read_dir(&root).await.unwrap();
        assert!(
            entries.next_entry().await.unwrap().is_none(),
            "an absent read must leave the root empty, including no lock file"
        );
    }

    /// Blocks the regression where two writers that read the same revision both apply, so one
    /// accepted batch silently overwrites the other's cursors or candidates.
    #[tokio::test]
    async fn two_stores_racing_one_scope_apply_exactly_one_expectation() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().join("rules-sidecar");
        let first = sidecar_store(&root);
        let second = sidecar_store(&root);
        let bound = frozen(SESSION, None, point(5, 'b'));
        let expected = expectation(None);

        let (left, right) = tokio::join!(
            first.freeze_upper_bound(SCOPE, &expected, &bound),
            second.freeze_upper_bound(SCOPE, &expected, &bound)
        );
        let outcomes = vec![left.unwrap(), right.unwrap()];
        let applied_count = outcomes
            .iter()
            .filter(|outcome| {
                matches!(outcome, RulesSidecarOutcome::Applied { revision } if *revision == 1)
            })
            .count();
        let conflict_count = outcomes
            .iter()
            .filter(|outcome| matches!(outcome, RulesSidecarOutcome::Conflict { .. }))
            .count();
        assert_eq!(applied_count, 1, "exactly one writer creates the document");
        assert_eq!(conflict_count, 1, "the loser observes a conflict, not a second write");
        assert_eq!(conflict(outcomes.into_iter().find(|outcome| {
            matches!(outcome, RulesSidecarOutcome::Conflict { .. })
        }).unwrap()), Some(1));
        let snapshot = first.read(SCOPE).await.unwrap().unwrap();
        assert_eq!(snapshot.file_revision, 1);
        assert_eq!(snapshot.sessions[SESSION].frozen, Some(point(5, 'b')));
    }

    /// Blocks the regression where user text leaks into the sidecar: the document carries
    /// identities and derived rule text only, never a prompt, an answer or a message body.
    #[tokio::test]
    async fn the_document_stores_identities_and_derived_rule_text_only() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().join("rules-sidecar");
        let store = sidecar_store(&root);
        let item = identity(SESSION, 1, 'c');
        let revision = applied(
            store
                .freeze_upper_bound(
                    SCOPE,
                    &expectation(None),
                    &first_bound(),
                )
                .await
                .unwrap(),
        );
        applied(
            store
                .accept_batch(
                    SCOPE,
                    &expectation(Some(revision)),
                    &acceptance(
                        SESSION,
                        None,
                        point(5, 'b'),
                        vec![item.clone()],
                        vec![candidate("candidate-1", "run the focused test first", &[item])],
                        Vec::new(),
                    ),
                )
                .await
                .unwrap(),
        );

        let stored = document(&root, SCOPE).await;
        let keys: BTreeSet<&str> = stored.as_object().unwrap().keys().map(String::as_str).collect();
        assert_eq!(
            keys,
            BTreeSet::from([
                "bad_inputs",
                "candidates",
                "checkpoint_digest",
                "excluded_overlong",
                "file_revision",
                "schema_version",
                "scope",
                "sessions",
            ]),
            "the document shape is closed"
        );
        let identity_keys: BTreeSet<&str> = stored["candidates"][0]["provenance"][0]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(
            identity_keys,
            BTreeSet::from(["message_id", "revision", "session_id", "turn_id", "turn_index"]),
            "a provenance entry is an identity, never a copy of the text"
        );
        assert_eq!(
            stored["candidates"][0]["rule_text"],
            json!("run the focused test first"),
            "only derived rule text is stored"
        );
    }
    /// The checkpoint digest of the pushed v1 document below.
    ///
    /// It is a golden value: the digest is computed over the canonical bytes of exactly
    /// `(schema_version, scope, sessions, candidates, bad_inputs)`.
    const V1_GOLDEN_CHECKPOINT: &str =
        "af430106ddf5e592d9a4b8e8d0a3da12f77ca3fafb98357e7a648782e5bb0d45";

    /// The exact document the pushed v1 sidecar writes, built by hand.
    ///
    /// Seven fields only - no answer storage - with a settled cursor, an accepted candidate and its
    /// provenance, one excluded item and one recorded bad input.
    fn pushed_v1_document() -> Value {
        json!({
            "schema_version": 1,
            "scope": SCOPE,
            "file_revision": 7,
            "sessions": {
                "session-1": {
                    "settled": {
                        "turn_index": 5,
                        "turn_id": "turn-5",
                        "message_id": "message-5",
                        "revision": digest('b'),
                    },
                },
            },
            "candidates": [{
                "candidate_id": "candidate-1",
                "rule_text": "run the focused test first",
                "provenance": [{
                    "session_id": "session-1",
                    "turn_index": 1,
                    "turn_id": "turn-1",
                    "message_id": "message-1",
                    "revision": digest('c'),
                }],
                "conflict_target_ids": [],
                "control_generation": 11,
                "model_id": "model-1",
                "source_revision": digest('a'),
            }],
            "excluded_overlong": [{
                "session_id": "session-1",
                "turn_index": 3,
                "turn_id": "turn-3",
                "message_id": "message-3",
                "revision": digest('e'),
            }],
            "bad_inputs": [{
                "identity": {
                    "session_id": "session-1",
                    "turn_index": 2,
                    "turn_id": "turn-2",
                    "message_id": "message-2",
                    "revision": digest('d'),
                },
                "attempts": 2,
                "reason_code": "revision_changed",
            }],
            "checkpoint_digest": V1_GOLDEN_CHECKPOINT,
        })
    }

    /// Blocks a document change that makes an already pushed v1 file unreadable: the pushed shape
    /// reads, keeps its revision, and the next mutation advances it by exactly one without losing
    /// anything the file already held.
    #[tokio::test]
    async fn a_document_written_by_the_pushed_v1_shape_still_reads_back() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().join("rules-sidecar");
        let store = sidecar_store(&root);
        tokio::fs::create_dir_all(&root).await.unwrap();
        write_document(&root, SCOPE, &pushed_v1_document()).await;
        let before = bytes(&root, SCOPE).await;

        let snapshot = store.read(SCOPE).await.unwrap().unwrap();
        assert_eq!(snapshot.schema_version, RULES_SIDECAR_SCHEMA_VERSION);
        assert_eq!(snapshot.file_revision, 7, "the pushed revision is preserved");
        assert_eq!(snapshot.sessions[SESSION].settled, Some(point(5, 'b')));
        assert_eq!(snapshot.candidates.len(), 1);
        assert_eq!(snapshot.candidates[0].candidate_id, "candidate-1");
        assert_eq!(snapshot.bad_inputs.len(), 1);
        assert_eq!(bytes(&root, SCOPE).await, before, "a read never rewrites the file");

        // The next mutation continues from the pushed revision instead of resetting it.
        let revision = applied(
            store
                .freeze_upper_bound(
                    SCOPE,
                    &expectation(Some(7)),
                    &frozen(SESSION, Some(point(5, 'b')), point(9, 'd')),
                )
                .await
                .unwrap(),
        );
        assert_eq!(revision, 8, "one mutation advances the pushed revision by one");
        let after = store.read(SCOPE).await.unwrap().unwrap();
        assert_eq!(after.file_revision, 8);
        assert_eq!(after.sessions[SESSION].frozen, Some(point(9, 'd')));
        assert_eq!(
            after.candidates, snapshot.candidates,
            "continuing a pushed document loses no accepted candidate"
        );
        assert_eq!(after.bad_inputs, snapshot.bad_inputs);
        let rewritten = document(&root, SCOPE).await;
        let keys: BTreeSet<&str> = rewritten
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(
            keys,
            BTreeSet::from([
                "bad_inputs",
                "candidates",
                "checkpoint_digest",
                "excluded_overlong",
                "file_revision",
                "schema_version",
                "scope",
                "sessions",
            ]),
            "the rewritten document keeps the pushed key set"
        );
    }

    /// Pins the v1 checkpoint tuple with a golden digest: folding one more field into
    /// `(schema_version, scope, sessions, candidates, bad_inputs)` changes this digest and would
    /// make every already pushed file fail closed, so widening the tuple must be a versioned
    /// decision.
    #[tokio::test]
    async fn the_v1_checkpoint_tuple_is_pinned() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().join("rules-sidecar");
        let store = sidecar_store(&root);
        tokio::fs::create_dir_all(&root).await.unwrap();
        write_document(&root, SCOPE, &pushed_v1_document()).await;

        // The golden digest is this build's digest for that body: the hand-built file verifies.
        assert_eq!(store.read(SCOPE).await.unwrap().unwrap().file_revision, 7);
        assert_eq!(
            document(&root, SCOPE).await["checkpoint_digest"],
            json!(V1_GOLDEN_CHECKPOINT)
        );

        // The pinned digest is over the five-field tuple, and `excluded_overlong` is deliberately
        // outside it: editing that list keeps the digest valid, which is the pushed behavior.
        let mut outside = pushed_v1_document();
        outside["excluded_overlong"] = json!([]);
        write_document(&root, SCOPE, &outside).await;
        assert_eq!(
            sidecar_store(&root).read(SCOPE).await.unwrap().unwrap().file_revision,
            7,
            "a field outside the tuple does not decide the digest"
        );

        // A field inside the tuple does: a changed body can never be read as the pinned one.
        let mut inside = pushed_v1_document();
        inside["bad_inputs"][0]["attempts"] = json!(3);
        write_document(&root, SCOPE, &inside).await;
        let inside_bytes = bytes(&root, SCOPE).await;
        assert_eq!(
            sidecar_store(&root).read(SCOPE).await.unwrap_err().code(),
            "checkpoint_mismatch",
            "a body that does not match the pinned digest fails closed"
        );
        assert_eq!(bytes(&root, SCOPE).await, inside_bytes, "no repair and no reset");
    }

    /// Pins the decode contract of the pushed document: an unknown top-level key is not part of the
    /// document, so it is never adopted as state and the next write drops it, while a document from
    /// another schema version is refused whole. A meaningful new field therefore has to be a
    /// versioned decision, not an accident.
    #[tokio::test]
    async fn the_document_still_rejects_an_unknown_field() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().join("rules-sidecar");
        let store = sidecar_store(&root);
        tokio::fs::create_dir_all(&root).await.unwrap();
        let mut widened = pushed_v1_document();
        widened["answers"] = json!([{
            "answer_id": "answer-1",
            "value": "run it first",
        }]);
        write_document(&root, SCOPE, &widened).await;
        let before = bytes(&root, SCOPE).await;

        // A field the pushed schema does not define is not part of the document, so it neither
        // fails the read nor enters the checkpoint: the file still verifies and is left untouched.
        assert_eq!(store.read(SCOPE).await.unwrap().unwrap().file_revision, 7);
        assert_eq!(bytes(&root, SCOPE).await, before, "a read never rewrites the file");

        // It is also not state: the next mutation rewrites the document without it.
        applied(
            store
                .freeze_upper_bound(
                    SCOPE,
                    &expectation(Some(7)),
                    &frozen(SESSION, Some(point(5, 'b')), point(9, 'd')),
                )
                .await
                .unwrap(),
        );
        assert!(
            document(&root, SCOPE).await.get("answers").is_none(),
            "an unknown key is dropped, never adopted as stored state"
        );

        // A document from another schema version is refused whole instead of being read as v1.
        let mut newer = pushed_v1_document();
        newer["schema_version"] = json!(RULES_SIDECAR_SCHEMA_VERSION + 1);
        newer["scope"] = json!("scope-newer");
        write_document(&root, "scope-newer", &newer).await;
        let newer_bytes = bytes(&root, "scope-newer").await;
        assert_eq!(
            store.read("scope-newer").await.unwrap_err().code(),
            "schema_unsupported",
            "a newer document is never read as this one"
        );
        assert_eq!(bytes(&root, "scope-newer").await, newer_bytes);
    }

    fn released(outcome: RulesReleaseOutcome) -> u64 {
        match outcome {
            RulesReleaseOutcome::Released { revision } => revision,
            other => panic!("expected a released outcome, observed {other:?}"),
        }
    }

    fn not_frozen(outcome: RulesReleaseOutcome) -> Option<u64> {
        match outcome {
            RulesReleaseOutcome::NotFrozen { revision } => revision,
            other => panic!("expected a not-frozen outcome, observed {other:?}"),
        }
    }

    fn release_refusal(outcome: RulesReleaseOutcome) -> RulesSidecarRefusal {
        match outcome {
            RulesReleaseOutcome::Rejected(refusal) => refusal,
            other => panic!("expected a rejection, observed {other:?}"),
        }
    }

    /// Blocks the regression where the bound a failed batch froze can never be given up: the
    /// release clears exactly that scope's frozen cursor, so the same Session can freeze a
    /// different bound afterwards, while its settled position, its candidates, its bad-input trace
    /// and its unverifiable marks stay exactly as they were.
    #[tokio::test]
    async fn a_release_clears_the_frozen_cursor_and_keeps_every_other_fact() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().join("rules-sidecar");
        let store = sidecar_store(&root);
        let revision = applied(
            store
                .freeze_upper_bound(SCOPE, &expectation(None), &turn_zero_bound())
                .await
                .unwrap(),
        );
        let revision = applied(
            store
                .accept_batch(
                    SCOPE,
                    &expectation(Some(revision)),
                    &acceptance(
                        SESSION,
                        None,
                        point(0, 'a'),
                        vec![identity(SESSION, 0, 'a')],
                        vec![candidate(
                            "cand-1",
                            "run the focused test",
                            &[identity(SESSION, 0, 'a')],
                        )],
                        Vec::new(),
                    ),
                )
                .await
                .unwrap(),
        );
        let revision = applied(
            store
                .mark_unverifiable(
                    SCOPE,
                    &expectation(Some(revision)),
                    SECOND_SESSION,
                    RulesUnverifiableReason::SettledTurnMissing,
                )
                .await
                .unwrap(),
        );
        let revision = applied(
            store
                .record_bad_input(
                    SCOPE,
                    &expectation(Some(revision)),
                    SESSION,
                    &identity(SESSION, 1, 'b'),
                    "source_unreadable",
                )
                .await
                .unwrap(),
        );
        let revision = applied(
            store
                .freeze_upper_bound(
                    SCOPE,
                    &expectation(Some(revision)),
                    &frozen(SESSION, Some(point(0, 'a')), point(5, 'b')),
                )
                .await
                .unwrap(),
        );

        let before = store.read(SCOPE).await.unwrap().unwrap();
        assert_eq!(before.sessions[SESSION].frozen, Some(point(5, 'b')));

        let released_revision = released(
            store
                .release_upper_bound(SCOPE, &expectation(Some(revision)))
                .await
                .unwrap(),
        );
        assert_eq!(released_revision, revision + 1, "a release is one revision");

        let after = store.read(SCOPE).await.unwrap().unwrap();
        assert_eq!(after.file_revision, released_revision);
        assert_eq!(after.sessions[SESSION].frozen, None, "the frozen bound is gone");
        assert_eq!(
            after.sessions[SESSION].settled,
            Some(point(0, 'a')),
            "the settled position is progress an accepted batch earned, not a bound to give up"
        );
        assert_eq!(after.sessions, {
            let mut expected = before.sessions.clone();
            expected
                .get_mut(SESSION)
                .expect("the Session is stored")
                .frozen = None;
            expected
        });
        assert_eq!(after.candidates, before.candidates, "candidates are rules, not progress");
        assert_eq!(after.bad_inputs, before.bad_inputs, "the attempt trace survives");
        assert_eq!(
            after.sessions[SECOND_SESSION].unverifiable,
            Some(RulesUnverifiableReason::SettledTurnMissing),
            "a durable stop reason is not a frozen bound"
        );

        // The Session can freeze a different bound afterwards, which is the whole point of giving
        // the old one up instead of leaving it pinned.
        let narrowed = frozen(SESSION, Some(point(0, 'a')), point(2, 'c'));
        let revision = applied(
            store
                .freeze_upper_bound(SCOPE, &expectation(Some(released_revision)), &narrowed)
                .await
                .unwrap(),
        );
        assert_eq!(revision, released_revision + 1);
        assert_eq!(
            store.read(SCOPE).await.unwrap().unwrap().sessions[SESSION].frozen,
            Some(point(2, 'c'))
        );
    }

    /// Blocks a release that writes when there is nothing to give up, and one that creates a
    /// document, a directory or a lock file for a scope it never touched.
    #[tokio::test]
    async fn releasing_a_settled_or_absent_scope_writes_nothing() {
        let fixture = tempfile::tempdir().unwrap();
        let missing = fixture.path().join("missing-sidecar");
        let store = sidecar_store(&missing);
        assert_eq!(
            not_frozen(
                store
                    .release_upper_bound(SCOPE, &expectation(None))
                    .await
                    .unwrap()
            ),
            None,
            "a scope with no document reports that nothing is frozen"
        );
        assert!(!missing.exists(), "a release must not create the sidecar root");
        let path = record_path(&missing, SCOPE);
        assert!(!path.exists(), "a release must not create a document");

        let root = fixture.path().join("rules-sidecar");
        let store = sidecar_store(&root);
        let revision = applied(
            store
                .freeze_upper_bound(SCOPE, &expectation(None), &first_bound())
                .await
                .unwrap(),
        );
        applied(
            store
                .accept_batch(
                    SCOPE,
                    &expectation(Some(revision)),
                    &acceptance(SESSION, None, point(5, 'b'), Vec::new(), Vec::new(), Vec::new()),
                )
                .await
                .unwrap(),
        );
        let settled_only = bytes(&root, SCOPE).await;
        assert_eq!(
            not_frozen(
                store
                    .release_upper_bound(SCOPE, &expectation(Some(revision + 1)))
                    .await
                    .unwrap()
            ),
            Some(revision + 1),
            "a settled-only document has no bound to give up"
        );
        assert_eq!(
            bytes(&root, SCOPE).await,
            settled_only,
            "nothing to release is not a write"
        );

        // A stale expectation is answered without touching the file either.
        let conflict = store
            .release_upper_bound(SCOPE, &expectation(Some(0)))
            .await
            .unwrap();
        assert_eq!(
            conflict,
            RulesReleaseOutcome::Conflict {
                observed_revision: Some(revision + 1)
            }
        );
        assert_eq!(bytes(&root, SCOPE).await, settled_only);
    }

    /// Blocks a release that repairs, truncates or replaces a document it cannot verify, which
    /// would turn a fail-closed read into a silent loss of the learning record.
    #[tokio::test]
    async fn a_release_refuses_a_document_it_cannot_verify() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().join("rules-sidecar");
        let store = sidecar_store(&root);
        let revision = applied(
            store
                .freeze_upper_bound(SCOPE, &expectation(None), &first_bound())
                .await
                .unwrap(),
        );

        // Control: the intact document does release, so the refusals below are not passing because
        // the release path was unreachable.
        let control = released(
            store
                .release_upper_bound(SCOPE, &expectation(Some(revision)))
                .await
                .unwrap(),
        );
        assert_eq!(control, revision + 1);
        assert_eq!(store.read(SCOPE).await.unwrap().unwrap().sessions[SESSION].frozen, None);

        // Frozen again, then a tampered checkpoint: the bound is not given up and the bytes stay.
        let revision = applied(
            store
                .freeze_upper_bound(
                    SCOPE,
                    &expectation(Some(control)),
                    &frozen(SESSION, None, point(9, 'd')),
                )
                .await
                .unwrap(),
        );
        let mut tampered = document(&root, SCOPE).await;
        tampered["checkpoint_digest"] = json!(digest('9'));
        write_document(&root, SCOPE, &tampered).await;
        let tampered_bytes = bytes(&root, SCOPE).await;
        assert_eq!(
            release_refusal(
                store
                    .release_upper_bound(SCOPE, &expectation(Some(revision)))
                    .await
                    .unwrap()
            ),
            RulesSidecarRefusal::CheckpointMismatch
        );
        assert_eq!(bytes(&root, SCOPE).await, tampered_bytes);

        // Unparseable bytes are refused the same way.
        let corrupt_path = record_path(&root, "scope-corrupt");
        tokio::fs::write(&corrupt_path, b"{ not json").await.unwrap();
        let corrupt = tokio::fs::read(&corrupt_path).await.unwrap();
        assert_eq!(
            release_refusal(
                store
                    .release_upper_bound("scope-corrupt", &expectation(Some(0)))
                    .await
                    .unwrap()
            ),
            RulesSidecarRefusal::CorruptRecord
        );
        assert_eq!(tokio::fs::read(&corrupt_path).await.unwrap(), corrupt);
    }
}
