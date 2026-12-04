//! Durable trusted-answer store: its own submission sequence and its own scan cursors.
//!
//! A human's answer to an AI question is learning input on the same main generator contract as a
//! prompt, but it is scanned by its own submission order instead of by turn position. This module
//! owns that order: a store-assigned, monotonically increasing `submission_seq` per answer, and a
//! per-Session scan cursor over those sequences.
//!
//! # A separate file space
//!
//! The pushed rules sidecar (`workspace_intelligence_rules_sidecar`) has a shipped v1 document
//! format and checkpoint tuple that user files already use, so answers never enter that document.
//! This store writes one file per scope under `<injected root>/rules-answers/<sha256(scope)>.json`
//! with its own document schema version and reuses the same generic atomic JSON IO: cross-process
//! lock, verified read, one strict atomic replacement per mutation. The v1 document, its path, its
//! byte path and its checkpoint are untouched.
//!
//! # Scope and workspace are two facts
//!
//! The scope is an opaque identifier of one rules scope (a workspace root or a worktree path) and
//! only selects the file; it is hashed and never joined into a path. The workspace a record belongs
//! to is a separate expected identity: every call names it, a record must match it, the first write
//! binds the document to it, and every later read, freeze or acceptance verifies it again. Two
//! scopes over one workspace stay two documents; one scope never serves two workspaces.
//!
//! # Order, never renumbering
//!
//! `submission_seq` is assigned when the answer is first stored: 1, 2, 3, ... A repeated identical
//! record keeps the sequence it already has. Nothing is backfilled to the position of the assistant
//! question, nothing is reordered to it, and nothing is renumbered on read.
//!
//! # Cursors, pages and input sets
//!
//! Each Session of each scope has its own `settled_seq`, `settled_from_seq`, frozen `frozen_seq`
//! and the `frozen_max_total_bytes` it was frozen under, all either submission sequences or a byte
//! bound. The bound is part of the frozen state, so a restart re-reads the identical page and no
//! caller can reinterpret a frozen batch by changing it; both are written and cleared together.
//!
//! Only a page a bounded read actually returned may be frozen, and the frozen upper bound is that
//! page's last covered sequence: a budget-prefix page freezes exactly what it read and leaves the
//! unread tail pending, while a page that skips, reorders, substitutes, duplicates or exceeds what
//! is stored is refused. A page is not necessarily contiguous, because an answer whose record
//! exceeds the store's own `MAX_ITEM_SEND_BYTES` can never be sent as a learning item: the page
//! reports it as not-sendable evidence and the store, not the caller, decides that classification.
//! Verification of a freeze is bounded by the page, and verification of an acceptance or a
//! replay by the frozen upper, so an answer stored after the freeze is outside the interval: it
//! is the page's continuation, neither consumed nor a mismatch.
//!
//! An acceptance names exactly the identities the frozen page carries - its sent answers in
//! order as accepted inputs and its not-sendable records in order as exclusions - so no
//! identity can be moved to the other side, repeated, invented or reordered. A batch that
//! produced no rule candidate still settles the interval, because its input set is complete. An
//! already settled interval is never settled again: the same page with the same input set replays
//! without writing or advancing a cursor, and anything else is refused.
//!
//! An answer inside the item limit that does not fit the remaining batch budget is a
//! temporary deferral: the page ends before it and `next_seq` names it, so it stays pending and
//! is never turned into an exclusion. Every examined answer - sent or reported - counts against
//! `max_items` and the remaining batch bound, so one batch never collects unbounded evidence.
//!
//! # Bounded records
//!
//! A record whose identifying fields exceed their documented caps is refused when it is recorded,
//! so an oversized auxiliary field is not discovered only by the batch bound later. The user's own
//! value is bounded as well, and a value too large for a batch is handled as not sendable rather
//! than dropped.
//!
//! # What is stored
//!
//! An answer record, its sequence and the cursors. The record holds the submission owner's stable
//! ids and the human's own value: no assistant question text, no tool result, no transcript and no
//! transport metadata.
//!
//! # Fail-closed reads
//!
//! The declared document version is read before the body, so a future, foreign or unversioned
//! document is refused as an unsupported version rather than being parsed. A body field this build
//! does not know is its own refusal. A corrupt document, a checkpoint that does not match its
//! contents and a scope or workspace that is not the requested one are explicit errors as well.
//! None of them is repaired, reset or deleted, and there is no clear, delete, purge, expiry or
//! garbage-collection path.

use crate::json_store::{JsonFileStore, JsonFileStoreError};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use thiserror::Error;

/// Schema version of the answer document written by this build.
///
/// Version 3 added the frozen batch bound of each Session (`frozen_max_total_bytes`), so a frozen
/// batch stays verifiable after a restart. The document is unreleased, so no earlier file is
/// migrated: an older version is refused with `SchemaUnsupported` and is never rewritten.
pub const ANSWERS_SCHEMA_VERSION: u32 = 3;

/// Schema version of one answer record, which is the submission owner's own record version and is
/// independent of the document version above.
pub const ANSWER_RECORD_SCHEMA_VERSION: u32 = 1;

/// Directory, under the caller-injected root, that owns the answer documents.
pub const ANSWERS_DIRECTORY: &str = "rules-answers";

/// Provisional caps on the identifying fields of one stored answer, in UTF-8 bytes.
///
/// They are not calibrated product values: they exist so a record cannot carry an unbounded
/// auxiliary field that is only noticed later by the batch byte bound. A record that violates any
/// of them is refused whole, before anything is written. The user's own `value` is bounded
/// separately by `MAX_ANSWER_VALUE_BYTES`; the record has no repetition or selection collection, so
/// there is no element count to bound here, and adding such a field later must add its own count
/// cap.
pub const MAX_ANSWER_ID_BYTES: usize = 512;
/// Cap on `workspace_id`.
pub const MAX_WORKSPACE_ID_BYTES: usize = 512;
/// Cap on `session_id`.
pub const MAX_SESSION_ID_BYTES: usize = 512;
/// Cap on `submission_id`.
pub const MAX_SUBMISSION_ID_BYTES: usize = 512;
/// Cap on the question key, which never carries question text.
pub const MAX_QUESTION_KEY_BYTES: usize = 4096;
/// Cap on the human's own value. Larger answers are handled as not sendable by the batch bound, but
/// a single record is never allowed to grow without any limit at all.
pub const MAX_ANSWER_VALUE_BYTES: usize = 256 * 1024;
/// Cap on the sum of every non-value field of one record, so many small auxiliary fields cannot add
/// up to the same problem as one huge field.
pub const MAX_AUXILIARY_BYTES: usize = 8192;

/// Largest serialized record this store will send as one learning item, in bytes.
///
/// This is a store-owned limit, not a caller's batch budget: whether an answer can ever be
/// sent is a property of the record, so a temporary budget shortage can never turn a sendable
/// permanent exclusion. It sits between the storage caps on purpose:
///
/// - it is far above the auxiliary caps, so an ordinary answer is never treated as not sendable;
/// - it is below `MAX_ANSWER_VALUE_BYTES`, so a legal record can be too large to send. Without that
///   gap the not-sendable path could never be exercised and a human's oversized answer would
///   silently become the batch's problem instead of an explicit exclusion.
///
/// Provisional: derived from the storage caps above, not a calibrated product value.
pub const MAX_ITEM_SEND_BYTES: usize = 128 * 1024;

/// Largest batch byte bound a caller may declare, in bytes.
///
/// Below `MAX_ITEM_SEND_BYTES` a bound would manufacture exclusions and stall, and an unbounded
/// batch is not a bounded page at all, so a caller's bound is validated into this declared range.
pub const MAX_BATCH_BYTES: usize = 16 * 1024 * 1024;

/// Who is attested as the author of one stored answer.
///
/// `FormSubmission` is the only variant: the submission owner observed the human submit the form
/// themselves. There is deliberately no variant for a tool result, a transcript, an import, an IPC
/// self-report or a generated answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TrustedAnswerAuthor {
    /// The human submitted the answer through the owner's form path.
    FormSubmission,
}

/// One trusted answer, field for field the product contract record.
///
/// `value` is only the human's own selection or typed text. `session_id`, `submission_id` and
/// `answer_id` are the submission owner's stable persisted ids: this layer never mints them, and
/// `answer_id` is the idempotency key of the document.
///
/// The type is declared here rather than re-used from
/// `openbitfun_core_types::human_answer_provenance::HumanAnswerProvenance` because this crate's
/// `workspace-intelligence-rules-sidecar` feature must not enable the optional
/// `openbitfun-core-types` edge: that feature profile is pinned exactly by the core-boundary rules
/// and their self-tests. The two shapes are wire-identical and both reject unknown fields, so a
/// caller converts with `serde_json::to_value` and `from_value` and nothing else can ride along.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TrustedAnswerRecord {
    /// Schema version of the answer record itself, not of this document.
    pub schema_version: u32,
    /// Workspace the answer belongs to; it is verified against the expected workspace, not the
    /// scope.
    pub workspace_id: String,
    /// Session the answer belongs to.
    pub session_id: String,
    /// Submission owner's stable id for the submission that carried the answer.
    pub submission_id: String,
    /// Submission owner's stable id for the answer itself; never minted here.
    pub answer_id: String,
    /// Stable key of the question that was asked; it never carries the question text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub question_key: Option<String>,
    /// The human's own selection or typed text, and nothing else.
    pub value: String,
    /// Who is attested as the author of this answer.
    pub author: TrustedAnswerAuthor,
}

/// One stored answer with the submission sequence the store assigned it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SequencedAnswer {
    /// Store-assigned, monotonically increasing submission order; never renumbered.
    pub submission_seq: u64,
    /// The answer itself.
    pub record: TrustedAnswerRecord,
}

/// The scan cursors of one Session: the first three values are submission sequences.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AnswerScanCursors {
    /// First submission sequence of the most recently settled interval. It is kept because the
    /// frozen bound is cleared on acceptance, and an exact replay of that interval still has to be
    /// distinguishable from a new claim on the same answer ids.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settled_from_seq: Option<u64>,
    /// Highest submission sequence already consumed by an accepted batch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settled_seq: Option<u64>,
    /// Upper sequence of the shard currently being generated, if one is frozen.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frozen_seq: Option<u64>,
    /// The whole-batch byte bound the frozen shard was read under.
    ///
    /// It is persisted with `frozen_seq`, so a restart re-reads the identical page and no
    /// caller can reinterpret a frozen batch by changing the bound. It is cleared with it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frozen_max_total_bytes: Option<usize>,
}

/// One bounded read of a Session's answers, in submission order.
///
/// The value is the page a caller generated from: freezing and accepting name it, and the store
/// verifies it against the interval the cursors describe before it changes anything. A page is not
/// necessarily contiguous: a record that on its own exceeds `max_total_bytes` is carried in
/// `oversize` as evidence that it cannot be sent, while the sendable answers around it are carried
/// in `answers`. The covered span of the page ends at the last sequence in either list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnswerShard {
    /// The answers the caller can take, ascending by submission sequence.
    pub answers: Vec<SequencedAnswer>,
    /// Records that on their own exceed the bound this read ran with, ascending by submission
    /// sequence: each still the full stored record, reported instead of silently dropped.
    pub oversize: Vec<SequencedAnswer>,
    /// The whole-batch byte bound this read ran with. A later freeze and acceptance reads the same
    /// bound from the page, so what is not sendable is a property of the page and not of a caller.
    pub max_total_bytes: usize,
    /// The first submission sequence this page did not take, when it left work behind: either the
    /// first sequence it did not examine, or - for a frozen page - the first sequence beyond the
    /// frozen upper, which is that page's own continuation and belongs to a later batch.
    pub next_seq: Option<u64>,
    /// Whether work was left behind, which `next_seq` names: an eligible answer the caller's own
    /// bounds did not leave room for, or the continuation of a frozen page.
    pub deferred: bool,
}

impl AnswerShard {
    /// An empty shard under one bound: nothing sent, nothing oversize, nothing deferred.
    pub fn empty(max_total_bytes: usize) -> Self {
        Self {
            answers: Vec::new(),
            oversize: Vec::new(),
            max_total_bytes,
            next_seq: None,
            deferred: false,
        }
    }
}

/// What one answer-store mutation did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AnswersOutcome {
    /// The document changed; `revision` is its new file revision.
    Applied { revision: u64 },
    /// The call was already satisfied; nothing was written and the revision is unchanged.
    Replayed { revision: u64 },
    /// The answer is stored at `submission_seq`.
    Recorded {
        /// Sequence the store assigned to this `answer_id` (unchanged on a repeat).
        submission_seq: u64,
        /// Document revision this answer is stored at.
        revision: u64,
        /// Whether this call wrote the document.
        written: bool,
    },
    /// The request violates the stored or documented contract; nothing was written.
    Rejected(AnswersRefusal),
}

/// Why an answer-store request was refused without writing anything.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnswersRefusal {
    /// The record belongs to another workspace than the expected one.
    WorkspaceMismatch,
    /// The record is not one this build accepts: another record schema version or an empty id.
    UnattestedRecord,
    /// One `answer_id` carries a different payload than the one already stored.
    DuplicateAnswerConflict,
    /// The requested interval does not move forward from the settled position.
    IntervalNotAdvancing,
    /// The acceptance is not covered by the frozen upper bound of its own shard.
    BoundNotFrozen,
    /// The declared settled position is not the stored one.
    SettledUpperMismatch,
    /// The page is not the exact shard a fresh bounded read of the interval returns.
    PageMismatch,
    /// The interval is already settled and this call is not an exact replay of it.
    AlreadySettled,
    /// The page was read under another batch bound than the one frozen for this Session.
    BudgetMismatch,
    /// The declared batch byte bound is outside the range this store accepts.
    BatchBoundOutOfRange,
    /// A non-value field of the record exceeds its documented cap.
    AuxiliaryFieldTooLarge,
    /// The input set leaves part of the interval unaccounted for.
    InputSetIncomplete,
    /// The input set names an answer that is not in the interval.
    InputSetUnknown,
    /// The input set names one answer twice, on the wrong side, or in the wrong order.
    InputSetConflict,
}

impl AnswersRefusal {
    /// Stable machine-readable code, safe for logs and diagnostics.
    pub fn code(self) -> &'static str {
        match self {
            Self::WorkspaceMismatch => "workspace_mismatch",
            Self::UnattestedRecord => "unattested_record",
            Self::DuplicateAnswerConflict => "duplicate_answer_conflict",
            Self::IntervalNotAdvancing => "interval_not_advancing",
            Self::BoundNotFrozen => "bound_not_frozen",
            Self::SettledUpperMismatch => "settled_upper_mismatch",
            Self::PageMismatch => "page_mismatch",
            Self::AlreadySettled => "already_settled",
            Self::BudgetMismatch => "budget_mismatch",
            Self::BatchBoundOutOfRange => "batch_bound_out_of_range",
            Self::AuxiliaryFieldTooLarge => "auxiliary_field_too_large",
            Self::InputSetIncomplete => "input_set_incomplete",
            Self::InputSetUnknown => "input_set_unknown",
            Self::InputSetConflict => "input_set_conflict",
        }
    }
}

/// Failures of the trusted-answer store.
///
/// Every variant is a typed, fail-closed condition: none of them is turned into an empty document
/// and none of them rewrites or deletes what was stored.
#[derive(Debug, Error)]
pub enum AnswersError {
    /// The scope must be a non-empty opaque identifier.
    #[error("Trusted-answer scope must be a non-empty opaque identifier")]
    EmptyScope,

    /// The storage layer failed.
    #[error("Trusted-answer storage failed: {0}")]
    Storage(#[from] JsonFileStoreError),

    /// The document is not valid JSON for this schema.
    #[error("Trusted-answer document {path} is not valid JSON: {source}")]
    CorruptRecord {
        /// Document path.
        path: PathBuf,
        /// Decode failure.
        #[source]
        source: serde_json::Error,
    },

    /// The document does not match its own checkpoint.
    #[error("Trusted-answer document {path} does not match its own checkpoint")]
    CheckpointMismatch {
        /// Document path.
        path: PathBuf,
    },

    /// The document declares a schema version this build does not accept.
    #[error("Trusted-answer document {path} uses unsupported schema version {version}")]
    SchemaUnsupported {
        /// Document path.
        path: PathBuf,
        /// Declared version.
        version: u32,
    },

    /// The document carries a field this build does not know.
    ///
    /// It is its own outcome rather than a malformed record, because ignoring the field would mean
    /// acting on a document this build only partly understands while rewriting the rest.
    #[error("Trusted-answer document {path} carries a field this build does not know")]
    UnknownField {
        /// Document path.
        path: PathBuf,
    },

    /// The document's scan cursors contradict each other.
    ///
    /// A frozen batch bound without a frozen upper bound cannot be a state this store wrote, so the
    /// document is corrupt in the same fail-closed sense as an unreadable one; this variant exists
    /// only to say which inconsistency was found.
    #[error("Trusted-answer document {path} has a frozen batch bound without a frozen upper bound")]
    InconsistentScanState {
        /// Document path.
        path: PathBuf,
    },

    /// The caller declared a batch byte bound this store does not accept.
    #[error("Trusted-answer batch byte bound {max_total_bytes} is outside the declared range")]
    BatchBoundOutOfRange {
        /// The refused bound.
        max_total_bytes: usize,
    },

    /// The document belongs to another scope.
    #[error("Trusted-answer document {path} belongs to another scope")]
    ScopeMismatch {
        /// Document path.
        path: PathBuf,
    },

    /// The document is bound to another workspace than the one this call expects.
    #[error("Trusted-answer document {path} belongs to another workspace")]
    DocumentWorkspaceMismatch {
        /// Document path.
        path: PathBuf,
    },

    /// The document cannot advance its file revision or submission sequence any further.
    #[error("Trusted-answer document {path} cannot advance past u64::MAX")]
    CounterOverflow {
        /// Document path.
        path: PathBuf,
    },

    /// The document could not be encoded.
    #[error("Trusted-answer document could not be encoded: {0}")]
    Encode(#[source] serde_json::Error),
}

impl AnswersError {
    /// Stable machine-readable code, safe for logs and diagnostics.
    pub fn code(&self) -> &'static str {
        match self {
            Self::EmptyScope => "empty_scope",
            Self::Storage(_) => "storage",
            Self::CorruptRecord { .. } => "corrupt_record",
            Self::CheckpointMismatch { .. } => "checkpoint_mismatch",
            Self::SchemaUnsupported { .. } => "schema_unsupported",
            Self::UnknownField { .. } => "unknown_field",
            Self::InconsistentScanState { .. } => "corrupt_record",
            Self::BatchBoundOutOfRange { .. } => "batch_bound_out_of_range",
            Self::ScopeMismatch { .. } => "scope_mismatch",
            Self::DocumentWorkspaceMismatch { .. } => "document_workspace_mismatch",
            Self::CounterOverflow { .. } => "counter_overflow",
            Self::Encode(_) => "encode",
        }
    }
}

/// How the last settled interval of one Session was accounted for: which of its answers were taken
/// as input and which were excluded as overlong.
///
/// Only stable answer ids are kept, never content. It exists because an exact replay has to be
/// distinguishable from the same answers being handled differently.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SettledInputSet {
    accepted: Vec<String>,
    excluded: Vec<String>,
}

/// The persisted document.
///
/// Field order is the canonical order the checkpoint is computed over, so it must not be
/// rearranged without changing the schema version.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct AnswersDocument {
    schema_version: u32,
    scope: String,
    /// Workspace this document was created for; every later call must name the same one.
    workspace_id: String,
    /// Sequence the next stored answer receives; sequences start at one.
    next_submission_seq: u64,
    /// Answers in ascending submission order.
    answers: Vec<SequencedAnswer>,
    /// Per-Session scan cursors, ordered by Session id.
    #[serde(default)]
    scans: BTreeMap<String, AnswerScanCursors>,
    /// Input accounting of the last settled interval, ordered by Session id.
    #[serde(default)]
    settled_inputs: BTreeMap<String, SettledInputSet>,
    file_revision: u64,
    /// Checkpoint over `(schema_version, scope, workspace_id, next_submission_seq, answers, scans,
    /// settled_inputs)`.
    #[serde(default)]
    checkpoint_digest: String,
}

/// The checkpoint body: the canonical bytes the digest is computed over.
#[derive(Serialize)]
struct CheckpointBody<'a> {
    schema_version: u32,
    scope: &'a str,
    workspace_id: &'a str,
    next_submission_seq: u64,
    answers: &'a [SequencedAnswer],
    scans: &'a BTreeMap<String, AnswerScanCursors>,
    settled_inputs: &'a BTreeMap<String, SettledInputSet>,
}

/// Computes the checkpoint over the canonical bytes of the documented fields.
fn checkpoint(document: &AnswersDocument) -> Result<String, AnswersError> {
    let body = CheckpointBody {
        schema_version: document.schema_version,
        scope: &document.scope,
        workspace_id: &document.workspace_id,
        next_submission_seq: document.next_submission_seq,
        answers: &document.answers,
        scans: &document.scans,
        settled_inputs: &document.settled_inputs,
    };
    let bytes = serde_json::to_vec(&body).map_err(AnswersError::Encode)?;
    let digest = Sha256::digest(&bytes);
    Ok(format!("{digest:x}"))
}

/// Hashes the opaque scope into the one file name this store owns.
///
/// The scope is only hashed, so it can never contribute a separator, a parent segment or a drive
/// prefix to the path.
fn answer_path(root: &Path, scope: &str) -> Result<PathBuf, AnswersError> {
    if scope.is_empty() {
        return Err(AnswersError::EmptyScope);
    }
    let digest = Sha256::digest(scope.as_bytes());
    Ok(root
        .join(ANSWERS_DIRECTORY)
        .join(format!("{digest:x}.json")))
}

fn new_document(scope: &str, workspace_id: &str) -> AnswersDocument {
    AnswersDocument {
        schema_version: ANSWERS_SCHEMA_VERSION,
        scope: scope.to_string(),
        workspace_id: workspace_id.to_string(),
        next_submission_seq: 1,
        answers: Vec::new(),
        scans: BTreeMap::new(),
        settled_inputs: BTreeMap::new(),
        file_revision: 0,
        checkpoint_digest: String::new(),
    }
}

/// The document field names this build knows.
const DOCUMENT_FIELDS: [&str; 9] = [
    "schema_version",
    "scope",
    "workspace_id",
    "next_submission_seq",
    "answers",
    "scans",
    "settled_inputs",
    "file_revision",
    "checkpoint_digest",
];

/// Report that a version field is missing, for diagnostics; it is never written.
const NO_DECLARED_VERSION: u32 = 0;

/// Whether one JSON object carries a field name this build does not know.
fn has_unknown_field(object: &serde_json::Map<String, Value>, known: &[&str]) -> bool {
    object
        .keys()
        .any(|key| !known.iter().any(|known| known == key))
}

/// Whether the body carries a field name this build does not know, at the levels it understands.
///
/// This is checked explicitly before decoding so an unknown field is its own refusal instead of
/// being folded into a malformed-document error; `deny_unknown_fields` stays on the types as the
/// second line of defence.
fn body_has_unknown_field(value: &Value) -> bool {
    const ANSWER_FIELDS: [&str; 2] = ["submission_seq", "record"];
    const RECORD_FIELDS: [&str; 8] = [
        "schema_version",
        "workspace_id",
        "session_id",
        "submission_id",
        "answer_id",
        "question_key",
        "value",
        "author",
    ];
    const CURSOR_FIELDS: [&str; 4] = [
        "settled_from_seq",
        "settled_seq",
        "frozen_seq",
        "frozen_max_total_bytes",
    ];
    const SETTLED_FIELDS: [&str; 2] = ["accepted", "excluded"];
    let Some(document) = value.as_object() else {
        return false;
    };
    if has_unknown_field(document, &DOCUMENT_FIELDS) {
        return true;
    }
    let nested_answers = value
        .get("answers")
        .and_then(Value::as_array)
        .map(|items| {
            items.iter().any(|item| match item.as_object() {
                Some(object) => {
                    has_unknown_field(object, &ANSWER_FIELDS)
                        || object
                            .get("record")
                            .and_then(Value::as_object)
                            .map(|record| has_unknown_field(record, &RECORD_FIELDS))
                            .unwrap_or(false)
                }
                None => false,
            })
        })
        .unwrap_or(false);
    if nested_answers {
        return true;
    }
    let nested_map = |field: &str, known: &[&str]| {
        value
            .get(field)
            .and_then(Value::as_object)
            .map(|entries| {
                entries.values().any(|entry| match entry.as_object() {
                    Some(object) => has_unknown_field(object, known),
                    None => false,
                })
            })
            .unwrap_or(false)
    };
    nested_map("scans", &CURSOR_FIELDS) || nested_map("settled_inputs", &SETTLED_FIELDS)
}

/// Decodes, validates and checkpoint-checks one answer document.
///
/// The declared version is read first and refused before the body is parsed, so a future, foreign
/// or unversioned document is reported as an unsupported version and never as a malformed one, and
/// a body field this build does not know is reported as such rather than being ignored.
async fn load(
    path: &Path,
    scope: &str,
    expected_workspace_id: &str,
) -> Result<Option<AnswersDocument>, AnswersError> {
    let value = match JsonFileStore.read_optional::<Value>(path).await {
        Ok(value) => value,
        Err(JsonFileStoreError::Deserialize { path, source }) => {
            return Err(AnswersError::CorruptRecord { path, source })
        }
        Err(error) => return Err(AnswersError::Storage(error)),
    };
    let Some(value) = value else {
        return Ok(None);
    };
    let declared = value
        .get("schema_version")
        .and_then(Value::as_u64)
        .and_then(|version| u32::try_from(version).ok())
        .unwrap_or(NO_DECLARED_VERSION);
    if declared != ANSWERS_SCHEMA_VERSION {
        return Err(AnswersError::SchemaUnsupported {
            path: path.to_path_buf(),
            version: declared,
        });
    }
    if body_has_unknown_field(&value) {
        return Err(AnswersError::UnknownField {
            path: path.to_path_buf(),
        });
    }
    let document: AnswersDocument =
        serde_json::from_value(value).map_err(|source| AnswersError::CorruptRecord {
            path: path.to_path_buf(),
            source,
        })?;
    if document.schema_version != ANSWERS_SCHEMA_VERSION {
        return Err(AnswersError::SchemaUnsupported {
            path: path.to_path_buf(),
            version: document.schema_version,
        });
    }
    if document.scope != scope {
        return Err(AnswersError::ScopeMismatch {
            path: path.to_path_buf(),
        });
    }
    // The document is bound to the workspace it was created for: one scope never serves two
    // workspaces, not even for a read.
    if document.workspace_id != expected_workspace_id {
        return Err(AnswersError::DocumentWorkspaceMismatch {
            path: path.to_path_buf(),
        });
    }
    if document.checkpoint_digest != checkpoint(&document)? {
        return Err(AnswersError::CheckpointMismatch {
            path: path.to_path_buf(),
        });
    }
    // A frozen batch bound is only meaningful with a frozen upper bound; the pair is written and
    // cleared together, so a document with one and not the other was not written by this store.
    if document.scans.values().any(|cursors| {
        cursors.frozen_max_total_bytes.is_some() && cursors.frozen_seq.is_none()
    }) {
        return Err(AnswersError::InconsistentScanState {
            path: path.to_path_buf(),
        });
    }
    Ok(Some(document))
}

/// Advances the revision, refreshes the checkpoint and replaces the document atomically.
async fn write_document(
    path: &Path,
    document: &mut AnswersDocument,
) -> Result<u64, AnswersError> {
    let revision = document
        .file_revision
        .checked_add(1)
        .ok_or_else(|| AnswersError::CounterOverflow {
            path: path.to_path_buf(),
        })?;
    document.file_revision = revision;
    document.checkpoint_digest = checkpoint(document)?;
    JsonFileStore.write_atomic_strict(path, document).await?;
    Ok(revision)
}

/// The refusal one answer record earns before it can be stored, if any.
fn record_refusal(
    expected_workspace_id: &str,
    record: &TrustedAnswerRecord,
) -> Option<AnswersRefusal> {
    let identity = [
        record.workspace_id.as_str(),
        record.session_id.as_str(),
        record.submission_id.as_str(),
        record.answer_id.as_str(),
    ];
    if record.schema_version != ANSWER_RECORD_SCHEMA_VERSION
        || identity.iter().any(|id| id.trim().is_empty())
    {
        return Some(AnswersRefusal::UnattestedRecord);
    }
    // The scope selects the file; the workspace is an independent expected identity, so a record of
    // another workspace can never enter this document and an empty expectation matches nothing.
    if record.workspace_id != expected_workspace_id {
        return Some(AnswersRefusal::WorkspaceMismatch);
    }
    // A field that is too large is refused here rather than becoming a batch the generator can
    // never make progress on.
    if auxiliary_refusal(record) {
        return Some(AnswersRefusal::AuxiliaryFieldTooLarge);
    }
    None
}

/// Whether one record violates a documented field cap.
fn auxiliary_refusal(record: &TrustedAnswerRecord) -> bool {
    let question_key = record
        .question_key
        .as_deref()
        .map_or(0, |key| key.len());
    if record.answer_id.len() > MAX_ANSWER_ID_BYTES
        || record.workspace_id.len() > MAX_WORKSPACE_ID_BYTES
        || record.session_id.len() > MAX_SESSION_ID_BYTES
        || record.submission_id.len() > MAX_SUBMISSION_ID_BYTES
        || question_key > MAX_QUESTION_KEY_BYTES
        || record.value.len() > MAX_ANSWER_VALUE_BYTES
    {
        return true;
    }
    record.workspace_id.len()
        + record.session_id.len()
        + record.submission_id.len()
        + record.answer_id.len()
        + question_key
        > MAX_AUXILIARY_BYTES
}

/// The refusal an interval earns before it can be frozen or accepted, if any.
fn interval_refusal(settled_seq: Option<u64>, upper_seq: u64) -> Option<AnswersRefusal> {
    // Sequences start at one, so an upper bound of zero covers no answer at all.
    if upper_seq == 0 {
        return Some(AnswersRefusal::IntervalNotAdvancing);
    }
    match settled_seq {
        Some(settled) if upper_seq <= settled => Some(AnswersRefusal::IntervalNotAdvancing),
        _ => None,
    }
}

/// The answers of one Session in the closed interval `(settled, upper]`, in submission order.
///
/// The upper bound is what keeps a later answer out of an interval that was read before it arrived.
fn session_interval<'a>(
    document: &'a AnswersDocument,
    session_id: &str,
    settled: Option<u64>,
    upper: u64,
) -> Vec<&'a SequencedAnswer> {
    document
        .answers
        .iter()
        .filter(|stored| stored.record.session_id == session_id)
        .filter(|stored| stored.submission_seq <= upper)
        .filter(|stored| settled.map_or(true, |settled| stored.submission_seq > settled))
        .collect()
}

/// The first submission sequence of one Session after `after`, if that answer exists.
fn next_session_seq(document: &AnswersDocument, session_id: &str, after: u64) -> Option<u64> {
    document
        .answers
        .iter()
        .filter(|stored| stored.record.session_id == session_id)
        .map(|stored| stored.submission_seq)
        .filter(|sequence| *sequence > after)
        .min()
}

/// The answers of the most recently settled interval of one Session, in submission order.
///
/// `None` when the cursors do not identify such an interval, which makes a replay unverifiable and
/// therefore refused instead of trusted.
fn settled_interval<'a>(
    document: &'a AnswersDocument,
    session_id: &str,
    cursors: &AnswerScanCursors,
) -> Option<Vec<&'a SequencedAnswer>> {
    let from = cursors.settled_from_seq?;
    let to = cursors.settled_seq?;
    if from > to {
        return None;
    }
    let interval: Vec<&SequencedAnswer> = document
        .answers
        .iter()
        .filter(|stored| stored.record.session_id == session_id)
        .filter(|stored| stored.submission_seq >= from && stored.submission_seq <= to)
        .collect();
    if interval.is_empty() {
        None
    } else {
        Some(interval)
    }
}

/// The highest submission sequence a page covers: the last record it sent or reported as not
/// sendable.
fn page_upper(page: &AnswerShard) -> Option<u64> {
    page.answers
        .iter()
        .chain(page.oversize.iter())
        .map(|answer| answer.submission_seq)
        .max()
}

/// Verifies that one page covers exactly the given interval.
///
/// Every answer of the interval must appear exactly once, either sent in `answers` or reported in
/// `oversize`, byte for byte as it is stored. The two sides are decided by the store's own item
/// limit: only a record above `MAX_ITEM_SEND_BYTES` may be reported as not sendable, and every sent
/// record must be at or below it. A caller can therefore neither promote a sendable record into an
/// exclusion, nor drop one, nor widen the span.
fn verify_page(page: &AnswerShard, interval: &[&SequencedAnswer]) -> Result<(), AnswersRefusal> {
    if interval.is_empty() {
        // No answer is unread in this interval, so there is no page it could name.
        return Err(AnswersRefusal::IntervalNotAdvancing);
    }
    let mut covered: BTreeSet<u64> = BTreeSet::new();
    for (sent, listed) in [(true, &page.answers), (false, &page.oversize)] {
        let mut previous = None;
        for shown in listed {
            // Each list is ascending: a page may not reorder what it read.
            if previous.map_or(false, |previous| shown.submission_seq <= previous) {
                return Err(AnswersRefusal::PageMismatch);
            }
            previous = Some(shown.submission_seq);
            if !covered.insert(shown.submission_seq) {
                // One sequence carried twice, or once as sent and once as an exclusion.
                return Err(AnswersRefusal::PageMismatch);
            }
            let Some(stored) = interval
                .iter()
                .find(|stored| stored.submission_seq == shown.submission_seq)
            else {
                // A record outside the interval the page claims to cover.
                return Err(AnswersRefusal::PageMismatch);
            };
            // The whole record is compared, so a page cannot substitute one answer's payload for
            // another's.
            if shown.record != stored.record {
                return Err(AnswersRefusal::PageMismatch);
            }
            let sendable = record_bytes(&shown.record) <= MAX_ITEM_SEND_BYTES;
            if sendable != sent {
                return Err(AnswersRefusal::PageMismatch);
            }
        }
    }
    if covered.len() != interval.len() {
        // The span has a gap: an answer of the interval is neither sent nor recorded as oversize.
        return Err(AnswersRefusal::PageMismatch);
    }
    Ok(())
}

/// Verifies that a page describes its own continuation truthfully.
///
/// A page that leaves sendable work behind must name the next stored answer of the Session, and a
/// page that claims a continuation must be naming a stored answer beyond its own span. A page that
/// claims nothing is not required to be exhaustive: a bounded read of a long Session is exactly
/// such a prefix, and what a batch settles is decided by the span it carries, not by the claim.
fn verify_continuation(
    document: &AnswersDocument,
    session_id: &str,
    page: &AnswerShard,
    upper: u64,
) -> Result<(), AnswersRefusal> {
    if page.deferred != page.next_seq.is_some() {
        return Err(AnswersRefusal::PageMismatch);
    }
    if page.next_seq.is_some() && page.next_seq != next_session_seq(document, session_id, upper) {
        return Err(AnswersRefusal::PageMismatch);
    }
    Ok(())
}

/// Verifies a page against the interval a freeze would cover and returns its upper sequence.
///
/// The interval is bounded by the page itself: its last covered sequence is the frozen upper, so a
/// bounded read of a long Session freezes exactly what it read.
fn verify_frozen_page(
    document: &AnswersDocument,
    session_id: &str,
    settled: Option<u64>,
    page: &AnswerShard,
) -> Result<u64, AnswersRefusal> {
    let Some(upper) = page_upper(page) else {
        // A page that covers no answer cannot freeze an interval.
        return Err(AnswersRefusal::IntervalNotAdvancing);
    };
    verify_continuation(document, session_id, page, upper)?;
    let interval = session_interval(document, session_id, settled, upper);
    verify_page(page, &interval)?;
    match interval_refusal(settled, upper) {
        Some(refusal) => Err(refusal),
        None => Ok(upper),
    }
}

/// Verifies that one acceptance names exactly the identities the frozen page carries.
///
/// The page is the value a bounded read returned, so it already decides which answers were sent and
/// which are not sendable. `accepted_input_ids` must be that page's sent ids in order and
/// `excluded_overlong_ids` its not-sendable ids in order: an identity may not be moved to the other
/// side, repeated, invented or reordered, and there is no caller argument that can widen or narrow
/// the classification.
fn input_split_refusal(
    page: &AnswerShard,
    accepted_input_ids: &[String],
    excluded_overlong_ids: &[String],
) -> Option<AnswersRefusal> {
    let sent: Vec<&str> = page
        .answers
        .iter()
        .map(|answer| answer.record.answer_id.as_str())
        .collect();
    let not_sendable: Vec<&str> = page
        .oversize
        .iter()
        .map(|answer| answer.record.answer_id.as_str())
        .collect();
    let mut named: BTreeSet<&str> = BTreeSet::new();
    for answer_id in accepted_input_ids
        .iter()
        .chain(excluded_overlong_ids.iter())
    {
        // An identity named twice, or on both sides at once, is not one input.
        if !named.insert(answer_id.as_str()) {
            return Some(AnswersRefusal::InputSetConflict);
        }
    }
    if accepted_input_ids
        .iter()
        .any(|answer_id| not_sendable.contains(&answer_id.as_str()))
        || excluded_overlong_ids
            .iter()
            .any(|answer_id| sent.contains(&answer_id.as_str()))
    {
        // A not-sendable answer can never be an accepted input, and a sent answer never an
        // exclusion.
        return Some(AnswersRefusal::InputSetConflict);
    }
    if accepted_input_ids
        .iter()
        .chain(excluded_overlong_ids.iter())
        .any(|answer_id| {
            !sent.contains(&answer_id.as_str()) && !not_sendable.contains(&answer_id.as_str())
        })
    {
        return Some(AnswersRefusal::InputSetUnknown);
    }
    let accepted: Vec<&str> = accepted_input_ids.iter().map(String::as_str).collect();
    let excluded: Vec<&str> = excluded_overlong_ids.iter().map(String::as_str).collect();
    if accepted != sent || excluded != not_sendable {
        // One side of the page is missing, so part of the interval is unaccounted for.
        return Some(AnswersRefusal::InputSetIncomplete);
    }
    None
}

/// Whether one replay names exactly the input accounting stored with the settled interval.
///
/// The replay's own page and split are already verified in order by `input_split_refusal`, so this
/// only compares the two identity sets with the accounting of the interval that was settled.
fn input_split_matches(
    stored: Option<&SettledInputSet>,
    accepted_input_ids: &[String],
    excluded_overlong_ids: &[String],
) -> bool {
    fn same(stored: &[String], replayed: &[String]) -> bool {
        let stored: BTreeSet<&str> = stored.iter().map(String::as_str).collect();
        let replayed: BTreeSet<&str> = replayed.iter().map(String::as_str).collect();
        stored == replayed
    }
    let Some(stored) = stored else {
        return false;
    };
    same(&stored.accepted, accepted_input_ids) && same(&stored.excluded, excluded_overlong_ids)
}

/// Size of one record as it is persisted, in UTF-8 bytes.
///
/// The record has only plain scalar and optional string fields, so encoding cannot fail; a value
/// that still fails to encode is treated as never sendable, which is what a reader would conclude
/// anyway.
fn record_bytes(record: &TrustedAnswerRecord) -> usize {
    serde_json::to_vec(record).map_or(usize::MAX, |bytes| bytes.len())
}

/// Stores one attested answer under a new submission sequence.
///
/// `scope` only selects the document; `record.workspace_id` must equal `expected_workspace_id`,
/// which is the workspace that document is bound to.
pub async fn record_answer(
    root: &Path,
    scope: &str,
    expected_workspace_id: &str,
    record: &TrustedAnswerRecord,
) -> Result<AnswersOutcome, AnswersError> {
    let path = answer_path(root, scope)?;
    if let Some(refusal) = record_refusal(expected_workspace_id, record) {
        return Ok(AnswersOutcome::Rejected(refusal));
    }
    let _lock = JsonFileStore.acquire_cross_process_lock(&path).await?;
    let mut document = match load(&path, scope, expected_workspace_id).await? {
        Some(document) => document,
        None => new_document(scope, expected_workspace_id),
    };
    // One answer id decides the record: the same payload again is already stored and keeps the
    // sequence it has, and a changed payload can never replace what the human answered.
    if let Some(existing) = document
        .answers
        .iter()
        .find(|stored| stored.record.answer_id == record.answer_id)
    {
        return Ok(if &existing.record == record {
            AnswersOutcome::Recorded {
                submission_seq: existing.submission_seq,
                revision: document.file_revision,
                written: false,
            }
        } else {
            AnswersOutcome::Rejected(AnswersRefusal::DuplicateAnswerConflict)
        });
    }
    let submission_seq = document.next_submission_seq;
    document.next_submission_seq = submission_seq
        .checked_add(1)
        .ok_or_else(|| AnswersError::CounterOverflow {
            path: path.clone(),
        })?;
    document.answers.push(SequencedAnswer {
        submission_seq,
        record: record.clone(),
    });
    let revision = write_document(&path, &mut document).await?;
    Ok(AnswersOutcome::Recorded {
        submission_seq,
        revision,
        written: true,
    })
}

/// Whether a declared batch byte bound is outside the range this store accepts.
///
/// Below the per-item limit a bound would turn sendable answers into exclusions and stall, and
/// above the declared maximum a page is not bounded at all.
fn batch_bound_out_of_range(max_total_bytes: usize) -> bool {
    !(MAX_ITEM_SEND_BYTES..=MAX_BATCH_BYTES).contains(&max_total_bytes)
}

/// Reads one bounded shard of a Session's answers in submission order.
///
/// `after_seq` is an optimisation over the stored settled position, never a way to re-enter settled
/// history: the read starts after `max(after_seq, settled_seq)`, so a stale or zero position
/// degrades to the settled position and a legitimate position inside the unsettled tail still
/// starts there. Reading is the only thing this does - a rescan of settled history would be a
/// separate operation, and there is none.
///
/// `max_total_bytes` is the whole-batch byte bound of the caller and must lie in
/// `MAX_ITEM_SEND_BYTES ..= MAX_BATCH_BYTES`. A frozen Session is read under the bound frozen with
/// it, so a restart reproduces the identical page. An answer whose record exceeds
/// `MAX_ITEM_SEND_BYTES` can never be sent as a learning item at all, so it is reported in
/// `oversize` as evidence instead of being dropped or deferring the read forever; the scan
/// continues past it. An answer inside the limit that does not fit the remaining budget is a
/// temporary deferral: it ends the page and `next_seq` names it. Every examined answer - sent or
/// reported - counts against `max_items`, so the evidence for one batch is bounded by the same
/// read bound as the batch itself.
pub async fn read_answer_shard(
    root: &Path,
    scope: &str,
    expected_workspace_id: &str,
    session_id: &str,
    after_seq: Option<u64>,
    max_items: usize,
    max_total_bytes: usize,
) -> Result<AnswerShard, AnswersError> {
    let path = answer_path(root, scope)?;
    if batch_bound_out_of_range(max_total_bytes) {
        return Err(AnswersError::BatchBoundOutOfRange { max_total_bytes });
    }
    let Some(document) = load(&path, scope, expected_workspace_id).await? else {
        return Ok(AnswerShard::empty(max_total_bytes));
    };
    let scan = document.scans.get(session_id);
    // The stored settled position is the effective lower bound: a caller position only ever narrows
    // the read further, so a stale, zero or replayed position degrades to the settled position and
    // can never hand settled answers to a fresh batch. Re-entering settled history is not a read.
    let lower = after_seq.max(scan.and_then(|scan| scan.settled_seq));
    // A frozen Session reads its frozen page back: the span ends at the frozen upper, and the first
    // answer beyond it is the page's own continuation. The bound it was frozen under is reported
    // instead of the caller's, so the page a restart sees is the page the batch generated from.
    let upper = scan.and_then(|scan| scan.frozen_seq);
    let budget = scan
        .and_then(|scan| scan.frozen_max_total_bytes)
        .unwrap_or(max_total_bytes);
    let mut answers = Vec::new();
    let mut oversize = Vec::new();
    let mut total_bytes = 0usize;
    let mut examined = 0usize;
    let mut next_seq = None;
    for stored in document
        .answers
        .iter()
        .filter(|stored| stored.record.session_id == session_id)
    {
        if lower.map_or(false, |lower| stored.submission_seq <= lower) {
            continue;
        }
        if upper.map_or(false, |upper| stored.submission_seq > upper) {
            // Beyond the frozen span: the continuation of the frozen page, not part of it.
            next_seq = Some(stored.submission_seq);
            break;
        }
        if examined >= max_items {
            next_seq = Some(stored.submission_seq);
            break;
        }
        let bytes = record_bytes(&stored.record);
        if bytes > MAX_ITEM_SEND_BYTES {
            // Not sendable at any batch bound: evidence rather than a deferral, and it counts
            // against the same item bound as a sent answer.
            oversize.push(stored.clone());
            examined += 1;
            continue;
        }
        if total_bytes + bytes > budget {
            next_seq = Some(stored.submission_seq);
            break;
        }
        total_bytes += bytes;
        answers.push(stored.clone());
        examined += 1;
    }
    Ok(AnswerShard {
        deferred: next_seq.is_some(),
        next_seq,
        answers,
        oversize,
        max_total_bytes: budget,
    })
}

/// Freezes the upper submission sequence and the batch bound of the shard a caller is about to
/// generate.
///
/// `page` must be a shard a bounded read actually returned. The frozen upper bound is that page's
/// last covered sequence, so a budget-prefix page freezes exactly what it read and the unread tail
/// stays pending for a later batch. The page's byte bound is frozen with it: a restart re-reads the
/// identical page, and a page read under another bound cannot re-freeze or reinterpret this
/// Session.
pub async fn freeze_answer_upper(
    root: &Path,
    scope: &str,
    expected_workspace_id: &str,
    session_id: &str,
    settled_seq: Option<u64>,
    page: &AnswerShard,
) -> Result<AnswersOutcome, AnswersError> {
    let path = answer_path(root, scope)?;
    if batch_bound_out_of_range(page.max_total_bytes) {
        return Ok(AnswersOutcome::Rejected(
            AnswersRefusal::BatchBoundOutOfRange,
        ));
    }
    let _lock = JsonFileStore.acquire_cross_process_lock(&path).await?;
    let mut document = match load(&path, scope, expected_workspace_id).await? {
        Some(document) => document,
        None => new_document(scope, expected_workspace_id),
    };
    let cursors = document.scans.get(session_id).copied().unwrap_or_default();
    // The stored settled position decides whether this freeze is on top of it: a bound frozen over
    // a cursor another pass already moved would cover a range this shard never read.
    if cursors.settled_seq != settled_seq {
        return Ok(AnswersOutcome::Rejected(
            AnswersRefusal::SettledUpperMismatch,
        ));
    }
    // A frozen batch also freezes the bound it was read under, so a page read under another bound
    // is a different page and cannot take its place.
    if cursors
        .frozen_max_total_bytes
        .map_or(false, |frozen| frozen != page.max_total_bytes)
    {
        return Ok(AnswersOutcome::Rejected(AnswersRefusal::BudgetMismatch));
    }
    let upper = match verify_frozen_page(&document, session_id, settled_seq, page) {
        Ok(upper) => upper,
        Err(refusal) => return Ok(AnswersOutcome::Rejected(refusal)),
    };
    match cursors.frozen_seq {
        // Freezing the identical bound again is what lets a crashed pass reclaim what it left.
        Some(frozen) if frozen == upper => {
            return Ok(AnswersOutcome::Replayed {
                revision: document.file_revision,
            })
        }
        // A different bound is already frozen: another shard owns this Session.
        Some(_) => return Ok(AnswersOutcome::Rejected(AnswersRefusal::BoundNotFrozen)),
        None => {}
    }
    let scan = document.scans.entry(session_id.to_string()).or_default();
    scan.frozen_seq = Some(upper);
    scan.frozen_max_total_bytes = Some(page.max_total_bytes);
    let revision = write_document(&path, &mut document).await?;
    Ok(AnswersOutcome::Applied { revision })
}

/// Accepts the frozen shard of one Session and advances its settled position.
///
/// The page must still be exactly the frozen span, read under the bound frozen with it, and the
/// interval is bounded by the frozen upper: an answer stored after the freeze belongs to a later
/// batch and is neither consumed nor a mismatch. `accepted_input_ids` must be the page's sent
/// answers in order and `excluded_overlong_ids` its not-sendable records in order, so the split is
/// the page's own and no caller argument can widen or narrow it. A batch that produced no rule
/// candidate still settles, because its input set is complete; a partial, empty, reordered or
/// wrong-side input set does not. An already settled interval is never settled again: it replays
/// without writing and without moving a cursor, and anything else is refused. A replay is
/// identified by the page contents - every record and sequence byte-equal to the settled interval,
/// each list ascending and split exactly as the store decides - together with the accepted ids in
/// order and the excluded ids in order, matching the accounting stored with that interval. It
/// accepts no new candidate and no new answer: the frozen bound is cleared by the acceptance it
/// replays, so a replay never re-freezes the Session either.
pub async fn accept_answer_batch(
    root: &Path,
    scope: &str,
    expected_workspace_id: &str,
    session_id: &str,
    page: &AnswerShard,
    accepted_input_ids: &[String],
    excluded_overlong_ids: &[String],
) -> Result<AnswersOutcome, AnswersError> {
    let path = answer_path(root, scope)?;
    if batch_bound_out_of_range(page.max_total_bytes) {
        return Ok(AnswersOutcome::Rejected(
            AnswersRefusal::BatchBoundOutOfRange,
        ));
    }
    let _lock = JsonFileStore.acquire_cross_process_lock(&path).await?;
    let mut document = match load(&path, scope, expected_workspace_id).await? {
        Some(document) => document,
        None => new_document(scope, expected_workspace_id),
    };
    let cursors = document.scans.get(session_id).copied().unwrap_or_default();
    let Some(upper) = page_upper(page) else {
        // A batch that covers no answer cannot settle an interval.
        return Ok(AnswersOutcome::Rejected(
            AnswersRefusal::IntervalNotAdvancing,
        ));
    };
    // The interval this batch answers on is the frozen one, bounded by the frozen upper. The frozen
    // bound is cleared by an acceptance, so a settled interval is reconstructed from its cursors.
    let interval = if cursors.frozen_seq == Some(upper) {
        session_interval(&document, session_id, cursors.settled_seq, upper)
    } else if let Some(interval) = settled_interval(&document, session_id, &cursors) {
        interval
    } else {
        Vec::new()
    };
    if cursors.settled_seq == Some(upper) {
        // The interval is already settled: it is never settled again and never advances a cursor.
        // Only the same page with the same input set replays; anything else is a new claim on
        // answers that were already consumed.
        let exact = verify_page(page, &interval).is_ok()
            && input_split_refusal(page, accepted_input_ids, excluded_overlong_ids).is_none()
            && input_split_matches(
                document.settled_inputs.get(session_id),
                accepted_input_ids,
                excluded_overlong_ids,
            );
        return Ok(match exact {
            true => AnswersOutcome::Replayed {
                revision: document.file_revision,
            },
            false => AnswersOutcome::Rejected(AnswersRefusal::AlreadySettled),
        });
    }
    if cursors.settled_seq.map_or(false, |settled| {
        page.answers
            .iter()
            .chain(page.oversize.iter())
            .map(|answer| answer.submission_seq)
            .min()
            .map_or(false, |first| first <= settled)
    }) {
        // A batch that starts inside settled history would consume answers a previous batch already
        // settled, whatever upper bound it names.
        return Ok(AnswersOutcome::Rejected(AnswersRefusal::AlreadySettled));
    }
    // The page must be the page this Session was frozen on, read under the bound frozen with it.
    let Some(frozen_upper) = cursors.frozen_seq else {
        return Ok(AnswersOutcome::Rejected(AnswersRefusal::BoundNotFrozen));
    };
    if cursors.frozen_max_total_bytes != Some(page.max_total_bytes) {
        return Ok(AnswersOutcome::Rejected(AnswersRefusal::BudgetMismatch));
    }
    if frozen_upper != upper {
        return Ok(AnswersOutcome::Rejected(AnswersRefusal::BoundNotFrozen));
    }
    if let Err(refusal) = verify_page(page, &interval) {
        return Ok(AnswersOutcome::Rejected(refusal));
    }
    if let Some(refusal) = input_split_refusal(page, accepted_input_ids, excluded_overlong_ids) {
        return Ok(AnswersOutcome::Rejected(refusal));
    }
    let settled_from_seq = interval.first().map(|stored| stored.submission_seq);
    let scan = document.scans.entry(session_id.to_string()).or_default();
    scan.settled_from_seq = settled_from_seq;
    scan.settled_seq = Some(upper);
    scan.frozen_seq = None;
    scan.frozen_max_total_bytes = None;
    document.settled_inputs.insert(
        session_id.to_string(),
        SettledInputSet {
            accepted: accepted_input_ids.to_vec(),
            excluded: excluded_overlong_ids.to_vec(),
        },
    );
    let revision = write_document(&path, &mut document).await?;
    Ok(AnswersOutcome::Applied { revision })
}

/// Reads the stored scan cursors of one Session.
pub async fn read_scan_state(
    root: &Path,
    scope: &str,
    expected_workspace_id: &str,
    session_id: &str,
) -> Result<Option<AnswerScanCursors>, AnswersError> {
    let path = answer_path(root, scope)?;
    let Some(document) = load(&path, scope, expected_workspace_id).await? else {
        return Ok(None);
    };
    Ok(document.scans.get(session_id).copied())
}

/// Discards the learning progress of one scope: every Session's scan cursors and the settled-input
/// accounting, and nothing else.
///
/// The answers are not progress. They stay exactly as stored - the same records, the same
/// submission sequences, the same workspace binding - and the monotonic `next_submission_seq` is
/// kept, so a later record still receives the next value and no sequence is ever reused. Only the
/// cursor state is cleared, so the next scan of every Session starts at its first stored answer
/// again.
///
/// This is the only removal this store has: it never deletes a document, an answer or a sequence,
/// it never runs on its own, and a caller decides when a rescan is wanted. The write is the same
/// single strict atomic replacement under the cross-process lock as every other mutation, with the
/// revision advanced by one and the checkpoint recomputed over the whole document.
///
/// A scope whose progress is already clear answers [`AnswersOutcome::Replayed`] and writes nothing.
/// A scope with no document answers the same way with revision `0`: nothing is stored there and a
/// reset never creates a file, a directory or a lock. A document bound to another workspace, of
/// another schema version, with a field this build does not know, with a mismatched checkpoint or
/// with unparseable bytes is refused exactly as on every other call, and is never rewritten.
pub async fn reset_scan_progress(
    root: &Path,
    scope: &str,
    expected_workspace_id: &str,
) -> Result<AnswersOutcome, AnswersError> {
    let path = answer_path(root, scope)?;
    // Nothing stored means nothing to discard, so the answer is settled before the lock: a reset of
    // an unused scope creates neither the directory, the document nor the lock file.
    if load(&path, scope, expected_workspace_id).await?.is_none() {
        return Ok(AnswersOutcome::Replayed { revision: 0 });
    }
    let _lock = JsonFileStore.acquire_cross_process_lock(&path).await?;
    let Some(mut document) = load(&path, scope, expected_workspace_id).await? else {
        return Ok(AnswersOutcome::Replayed { revision: 0 });
    };
    if document.scans.is_empty() && document.settled_inputs.is_empty() {
        return Ok(AnswersOutcome::Replayed {
            revision: document.file_revision,
        });
    }
    document.scans.clear();
    document.settled_inputs.clear();
    let revision = write_document(&path, &mut document).await?;
    Ok(AnswersOutcome::Applied { revision })
}

/// Releases the frozen upper bound of one Session, so a shard that produced no result cannot pin
/// it.
///
/// Only the frozen pair - `frozen_seq` and the `frozen_max_total_bytes` it was read under - is
/// cleared. Everything else stays exactly as stored: the settled position, the settled-input
/// accounting, every answer with its submission sequence, the monotonic `next_submission_seq` and
/// the document's own identity. A bound an earlier pass froze is a claim on an interval, not
/// progress, so giving it up loses nothing: the next read starts from the settled position again
/// and the next freeze may cover a different span.
///
/// A Session with no frozen bound answers [`AnswersOutcome::Replayed`] and writes nothing, which is
/// what makes a repeated release idempotent. A scope with no document answers the same way with
/// revision `0`: a release never creates a file, a directory or a lock. A document bound to another
/// workspace, of another schema version, with a field this build does not know, with a mismatched
/// checkpoint, with an inconsistent frozen pair or with unparseable bytes is refused exactly as on
/// every other call, and is never rewritten.
pub async fn release_answer_upper(
    root: &Path,
    scope: &str,
    expected_workspace_id: &str,
    session_id: &str,
) -> Result<AnswersOutcome, AnswersError> {
    let path = answer_path(root, scope)?;
    // Nothing stored means nothing to give up, so the answer is settled before the lock: a release
    // of an unused scope creates neither the directory, the document nor the lock file.
    if load(&path, scope, expected_workspace_id).await?.is_none() {
        return Ok(AnswersOutcome::Replayed { revision: 0 });
    }
    let _lock = JsonFileStore.acquire_cross_process_lock(&path).await?;
    let Some(mut document) = load(&path, scope, expected_workspace_id).await? else {
        return Ok(AnswersOutcome::Replayed { revision: 0 });
    };
    let Some(cursors) = document.scans.get(session_id).copied() else {
        return Ok(AnswersOutcome::Replayed {
            revision: document.file_revision,
        });
    };
    if cursors.frozen_seq.is_none() {
        return Ok(AnswersOutcome::Replayed {
            revision: document.file_revision,
        });
    }
    let scan = document.scans.entry(session_id.to_string()).or_default();
    scan.frozen_seq = None;
    scan.frozen_max_total_bytes = None;
    let revision = write_document(&path, &mut document).await?;
    Ok(AnswersOutcome::Applied { revision })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};
    use std::collections::BTreeSet;
    use tempfile::TempDir;

    /// The workspace the answers belong to; the scope is the composite rules scope.
    const WORKSPACE: &str = "workspace-a";
    const SCOPE: &str = "workspace-a::worktree-x";
    const SESSION: &str = "session-1";
    const SESSION_2: &str = "session-2";
    const BYTES: usize = 4 * 1024 * 1024;

    fn temp_root() -> TempDir {
        tempfile::tempdir().expect("temporary root")
    }

    /// A value of exactly `kib` kibibytes, so a record's size can be aimed at a bound on purpose.
    fn value_of(kib: usize) -> String {
        "x".repeat(kib * 1024)
    }

    fn answer(answer_id: &str, value: &str) -> TrustedAnswerRecord {
        answer_in(WORKSPACE, SESSION, answer_id, value)
    }

    fn answer_in(
        workspace_id: &str,
        session_id: &str,
        answer_id: &str,
        value: &str,
    ) -> TrustedAnswerRecord {
        TrustedAnswerRecord {
            schema_version: ANSWER_RECORD_SCHEMA_VERSION,
            workspace_id: workspace_id.to_string(),
            session_id: session_id.to_string(),
            submission_id: "submission-1".to_string(),
            answer_id: answer_id.to_string(),
            question_key: Some("question-1".to_string()),
            value: value.to_string(),
            author: TrustedAnswerAuthor::FormSubmission,
        }
    }

    fn scoped_path(root: &Path, scope: &str) -> PathBuf {
        root.join(ANSWERS_DIRECTORY)
            .join(format!("{:x}.json", Sha256::digest(scope.as_bytes())))
    }

    fn v1_path(root: &Path, scope: &str) -> PathBuf {
        root.join(format!("{:x}.json", Sha256::digest(scope.as_bytes())))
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

    fn recorded(outcome: AnswersOutcome) -> (u64, bool) {
        match outcome {
            AnswersOutcome::Recorded {
                submission_seq,
                written,
                ..
            } => (submission_seq, written),
            other => panic!("expected a recorded outcome, observed {other:?}"),
        }
    }

    fn applied(outcome: AnswersOutcome) -> u64 {
        match outcome {
            AnswersOutcome::Applied { revision } => revision,
            other => panic!("expected an applied outcome, observed {other:?}"),
        }
    }

    fn replayed(outcome: AnswersOutcome) -> u64 {
        match outcome {
            AnswersOutcome::Replayed { revision } => revision,
            other => panic!("expected a replayed outcome, observed {other:?}"),
        }
    }

    fn refusal(outcome: AnswersOutcome) -> AnswersRefusal {
        match outcome {
            AnswersOutcome::Rejected(refusal) => refusal,
            other => panic!("expected a refusal, observed {other:?}"),
        }
    }

    fn seqs(shard: &AnswerShard) -> Vec<u64> {
        shard
            .answers
            .iter()
            .map(|answer| answer.submission_seq)
            .collect()
    }

    fn page_ids(page: &AnswerShard) -> Vec<String> {
        page.answers
            .iter()
            .map(|answer| answer.record.answer_id.clone())
            .collect()
    }

    fn strings(ids: &[&str]) -> Vec<String> {
        ids.iter().map(|id| (*id).to_string()).collect()
    }

    fn cursors(
        settled_from_seq: Option<u64>,
        settled_seq: Option<u64>,
        frozen_seq: Option<u64>,
    ) -> AnswerScanCursors {
        AnswerScanCursors {
            settled_from_seq,
            settled_seq,
            frozen_seq,
            frozen_max_total_bytes: None,
        }
    }

    /// Cursors of a Session with a frozen span, which always carries its read bound.
    fn frozen_cursors(
        settled_from_seq: Option<u64>,
        settled_seq: Option<u64>,
        frozen_seq: Option<u64>,
        frozen_max_total_bytes: usize,
    ) -> AnswerScanCursors {
        AnswerScanCursors {
            settled_from_seq,
            settled_seq,
            frozen_seq,
            frozen_max_total_bytes: Some(frozen_max_total_bytes),
        }
    }

    async fn shard(root: &Path, after_seq: Option<u64>) -> AnswerShard {
        bounded(root, after_seq, 10).await
    }

    async fn bounded(root: &Path, after_seq: Option<u64>, max_items: usize) -> AnswerShard {
        read_answer_shard(root, SCOPE, WORKSPACE, SESSION, after_seq, max_items, BYTES)
            .await
            .expect("read shard")
    }

    /// A read under an explicit whole-batch byte bound, which is what decides a not-sendable item.
    async fn bounded_bytes(root: &Path, max_items: usize, max_total_bytes: usize) -> AnswerShard {
        read_answer_shard(
            root,
            SCOPE,
            WORKSPACE,
            SESSION,
            None,
            max_items,
            max_total_bytes,
        )
        .await
        .expect("read shard")
    }

    async fn scan(root: &Path) -> Option<AnswerScanCursors> {
        read_scan_state(root, SCOPE, WORKSPACE, SESSION)
            .await
            .expect("read scan state")
    }

    async fn freeze(
        root: &Path,
        settled_seq: Option<u64>,
        page: &AnswerShard,
    ) -> AnswersOutcome {
        freeze_answer_upper(root, SCOPE, WORKSPACE, SESSION, settled_seq, page)
            .await
            .expect("freeze")
    }

    async fn frozen(root: &Path, settled_seq: Option<u64>, page: &AnswerShard) {
        applied(freeze(root, settled_seq, page).await);
    }

    async fn accept(
        root: &Path,
        page: &AnswerShard,
        accepted: &[&str],
        excluded: &[&str],
    ) -> AnswersOutcome {
        accept_answer_batch(
            root,
            SCOPE,
            WORKSPACE,
            SESSION,
            page,
            &strings(accepted),
            &strings(excluded),
        )
        .await
        .expect("accept")
    }

    /// Blocks an answer that cannot be ordered: every stored answer gets its own increasing
    /// submission sequence, and a re-delivered identical answer keeps the one it already has.
    #[tokio::test]
    async fn a_trusted_answer_gets_a_monotonic_submission_sequence() {
        let root = temp_root();
        assert_eq!(
            recorded(
                record_answer(root.path(), SCOPE, WORKSPACE, &answer("answer-1", "run it first"))
                    .await
                    .unwrap()
            ),
            (1, true)
        );
        assert_eq!(
            recorded(
                record_answer(
                    root.path(),
                    SCOPE,
                    WORKSPACE,
                    &answer("answer-2", "run the whole suite")
                )
                .await
                .unwrap()
            ),
            (2, true)
        );
        let revision = match record_answer(
            root.path(),
            SCOPE,
            WORKSPACE,
            &answer("answer-3", "check logs"),
        )
        .await
        .unwrap()
        {
            AnswersOutcome::Recorded {
                submission_seq,
                revision,
                written,
            } => {
                assert_eq!((submission_seq, written), (3, true));
                revision
            }
            other => panic!("expected a recorded outcome, observed {other:?}"),
        };
        assert_eq!(revision, 3);
        let before = bytes(&scoped_path(root.path(), SCOPE)).await;

        // The same answer delivered again keeps its sequence and writes nothing.
        let (submission_seq, written) = recorded(
            record_answer(
                root.path(),
                SCOPE,
                WORKSPACE,
                &answer("answer-2", "run the whole suite"),
            )
            .await
            .unwrap(),
        );
        assert_eq!(submission_seq, 2, "a repeat keeps its submission sequence");
        assert!(!written, "an identical repeat writes nothing");
        assert_eq!(bytes(&scoped_path(root.path(), SCOPE)).await, before);
        assert_eq!(
            document(root.path(), SCOPE).await["file_revision"],
            json!(3)
        );

        // A different payload under one answer id cannot replace what the human answered.
        assert_eq!(
            refusal(
                record_answer(
                    root.path(),
                    SCOPE,
                    WORKSPACE,
                    &answer("answer-2", "a different rule")
                )
                .await
                .unwrap()
            ),
            AnswersRefusal::DuplicateAnswerConflict
        );
        assert_eq!(bytes(&scoped_path(root.path(), SCOPE)).await, before);
        assert_eq!(seqs(&shard(root.path(), None).await), vec![1, 2, 3]);
    }

    /// Blocks filing one workspace's human answers under another workspace's document.
    #[tokio::test]
    async fn an_answer_from_another_workspace_is_refused() {
        let root = temp_root();
        // Control: this store and scope really do write an answer that belongs to them.
        assert_eq!(
            recorded(
                record_answer(root.path(), SCOPE, WORKSPACE, &answer("answer-1", "run it first"))
                    .await
                    .unwrap()
            ),
            (1, true)
        );
        let before = bytes(&scoped_path(root.path(), SCOPE)).await;

        let mut foreign = answer("answer-2", "from another workspace");
        foreign.workspace_id = "another-workspace".to_string();
        assert_eq!(
            refusal(
                record_answer(root.path(), SCOPE, WORKSPACE, &foreign)
                    .await
                    .unwrap()
            ),
            AnswersRefusal::WorkspaceMismatch
        );
        assert_eq!(bytes(&scoped_path(root.path(), SCOPE)).await, before);
        assert_eq!(seqs(&shard(root.path(), None).await), vec![1]);
    }

    /// Blocks conflating the composite rules scope with the workspace identity: the scope only
    /// selects the file, a foreign-workspace record never enters it, and the document itself is
    /// bound to the workspace it was created for on every later call.
    #[tokio::test]
    async fn a_composite_scope_binds_the_expected_workspace_separately() {
        let root = temp_root();
        assert_eq!(
            recorded(
                record_answer(root.path(), SCOPE, WORKSPACE, &answer("answer-1", "one"))
                    .await
                    .unwrap()
            ),
            (1, true)
        );
        let before = bytes(&scoped_path(root.path(), SCOPE)).await;

        // A record of another workspace is refused even though the scope still names a file.
        let mut foreign = answer("answer-2", "from workspace b");
        foreign.workspace_id = "workspace-b".to_string();
        assert_eq!(
            refusal(
                record_answer(root.path(), SCOPE, WORKSPACE, &foreign)
                    .await
                    .unwrap()
            ),
            AnswersRefusal::WorkspaceMismatch
        );
        assert_eq!(bytes(&scoped_path(root.path(), SCOPE)).await, before);

        // The stored document is bound to one workspace: another expectation is refused, and the
        // refusal never rewrites or repairs the file.
        let error = read_answer_shard(root.path(), SCOPE, "workspace-b", SESSION, None, 10, BYTES)
            .await
            .expect_err("a document of another workspace is never read as this one");
        assert_eq!(error.code(), "document_workspace_mismatch");
        assert_eq!(bytes(&scoped_path(root.path(), SCOPE)).await, before);

        // Two scopes over the same workspace stay two documents with their own cursors.
        let other_scope = "workspace-a::worktree-y";
        assert_eq!(
            recorded(
                record_answer(
                    root.path(),
                    other_scope,
                    WORKSPACE,
                    &answer("answer-1", "other worktree")
                )
                .await
                .unwrap()
            ),
            (1, true)
        );
        assert_ne!(scoped_path(root.path(), SCOPE), scoped_path(root.path(), other_scope));
        assert_eq!(
            read_scan_state(root.path(), other_scope, WORKSPACE, SESSION)
                .await
                .unwrap(),
            None,
            "the other worktree has its own cursors"
        );
        assert_eq!(
            seqs(
                &read_answer_shard(root.path(), other_scope, WORKSPACE, SESSION, None, 10, BYTES)
                    .await
                    .unwrap()
            ),
            vec![1]
        );
        assert_eq!(seqs(&shard(root.path(), None).await), vec![1]);
    }

    /// Blocks a first scan starting anywhere but the first stored answer.
    #[tokio::test]
    async fn no_cursor_starts_at_the_first_answer() {
        let root = temp_root();
        for (index, value) in ["one", "two", "three"].iter().enumerate() {
            record_answer(
                root.path(),
                SCOPE,
                WORKSPACE,
                &answer(&format!("answer-{}", index + 1), value),
            )
            .await
            .unwrap();
        }
        assert_eq!(
            scan(root.path()).await,
            None,
            "a fresh Session has no stored cursor"
        );

        let first = bounded(root.path(), None, 2).await;
        assert_eq!(seqs(&first), vec![1, 2]);
        assert_eq!(first.next_seq, Some(3), "the next read continues at three");
        assert!(first.deferred);
    }

    /// Blocks a shard ignoring the caller's bounds or hiding that it left work behind.
    #[tokio::test]
    async fn a_shard_is_bounded_and_reports_its_deferral() {
        let root = temp_root();
        for (index, value) in ["one", "two", "three"].iter().enumerate() {
            record_answer(
                root.path(),
                SCOPE,
                WORKSPACE,
                &answer(&format!("answer-{}", index + 1), value),
            )
            .await
            .unwrap();
        }

        let bounded_read = bounded(root.path(), None, 1).await;
        assert_eq!(
            seqs(&bounded_read),
            vec![1],
            "one item bound returns exactly one"
        );
        assert!(
            bounded_read.deferred,
            "the caller learns the shard left work behind"
        );
        assert_eq!(bounded_read.next_seq, Some(2));

        let whole = bounded(root.path(), None, 10).await;
        assert_eq!(seqs(&whole), vec![1, 2, 3]);
        assert!(!whole.deferred);
        assert_eq!(whole.next_seq, None);
    }

    /// Blocks a late answer being folded back into old history or lost: it gets a higher sequence
    /// and is consumed by a later batch while settled answers are not offered again.
    #[tokio::test]
    async fn a_late_answer_is_consumed_by_a_later_batch() {
        let root = temp_root();
        record_answer(root.path(), SCOPE, WORKSPACE, &answer("answer-1", "one"))
            .await
            .unwrap();
        record_answer(root.path(), SCOPE, WORKSPACE, &answer("answer-2", "two"))
            .await
            .unwrap();
        let page = shard(root.path(), None).await;
        frozen(root.path(), None, &page).await;
        applied(accept(root.path(), &page, &["answer-1", "answer-2"], &[]).await);

        let (late_seq, written) = recorded(
            record_answer(root.path(), SCOPE, WORKSPACE, &answer("answer-3", "a later answer"))
                .await
                .unwrap(),
        );
        assert_eq!(late_seq, 3, "a late answer is appended, never backfilled");
        assert!(written);

        assert_eq!(
            seqs(&shard(root.path(), None).await),
            vec![3],
            "settled answers are not offered again and the late one is"
        );
        assert_eq!(
            scan(root.path()).await,
            Some(cursors(Some(1), Some(2), None))
        );
    }

    /// Blocks a frozen shard moving the settled position before its batch is accepted, blocks a
    /// freeze naming a position the Session never had, and blocks accepting a shard that was never
    /// frozen or whose input set is only part of the interval.
    #[tokio::test]
    async fn the_settled_position_advances_only_after_acceptance() {
        let root = temp_root();
        record_answer(root.path(), SCOPE, WORKSPACE, &answer("answer-1", "one"))
            .await
            .unwrap();
        record_answer(root.path(), SCOPE, WORKSPACE, &answer("answer-2", "two"))
            .await
            .unwrap();
        record_answer(root.path(), SCOPE, WORKSPACE, &answer("answer-3", "three"))
            .await
            .unwrap();
        let page = shard(root.path(), None).await;

        // A freeze on top of a settled position this Session never had is not this shard.
        assert_eq!(
            refusal(freeze(root.path(), Some(1), &page).await),
            AnswersRefusal::SettledUpperMismatch,
            "a batch that started elsewhere must not bind this Session"
        );
        frozen(root.path(), None, &page).await;
        let before = bytes(&scoped_path(root.path(), SCOPE)).await;

        // Freezing does not move the start of a scan, even after a restart.
        assert_eq!(seqs(&shard(root.path(), None).await), vec![1, 2, 3]);
        assert_eq!(scan(root.path()).await, Some(frozen_cursors(None, None, Some(3), BYTES)));

        // A shard that was never frozen cannot be accepted.
        let mut shorter = page.clone();
        shorter.answers.truncate(2);
        shorter.next_seq = Some(3);
        assert_eq!(
            refusal(accept(root.path(), &shorter, &["answer-1", "answer-2"], &[]).await),
            AnswersRefusal::BoundNotFrozen,
            "a shard that was never frozen cannot be accepted"
        );
        assert_eq!(bytes(&scoped_path(root.path(), SCOPE)).await, before);
        // A partial input set does not settle the interval either.
        assert_eq!(
            refusal(accept(root.path(), &page, &["answer-1"], &[]).await),
            AnswersRefusal::InputSetIncomplete
        );
        assert_eq!(bytes(&scoped_path(root.path(), SCOPE)).await, before);

        let ids = ["answer-1", "answer-2", "answer-3"];
        assert_eq!(
            applied(accept(root.path(), &page, &ids, &[]).await),
            5
        );
        assert_eq!(
            scan(root.path()).await,
            Some(cursors(Some(1), Some(3), None))
        );
        assert!(shard(root.path(), None).await.answers.is_empty());
    }

    /// Blocks a legal batch that produced no rule candidate being treated as a failure: with the
    /// complete input set it still settles the interval, and only the exact same batch replays.
    #[tokio::test]
    async fn a_zero_candidate_batch_with_complete_input_advances() {
        let root = temp_root();
        record_answer(root.path(), SCOPE, WORKSPACE, &answer("answer-1", "one"))
            .await
            .unwrap();
        record_answer(root.path(), SCOPE, WORKSPACE, &answer("answer-2", "two"))
            .await
            .unwrap();
        let page = shard(root.path(), None).await;
        frozen(root.path(), None, &page).await;

        let revision =
            applied(accept(root.path(), &page, &["answer-1", "answer-2"], &[]).await);
        assert_eq!(revision, 4);
        assert_eq!(
            scan(root.path()).await,
            Some(cursors(Some(1), Some(2), None)),
            "a batch without candidates settles the answers it read"
        );
        assert!(shard(root.path(), None).await.answers.is_empty());

        // A settled interval is never applied a second time and writes nothing.
        let settled_bytes = bytes(&scoped_path(root.path(), SCOPE)).await;
        assert_eq!(
            replayed(accept(root.path(), &page, &["answer-1", "answer-2"], &[]).await),
            revision,
            "a re-delivered batch reports the settled revision"
        );
        assert_eq!(bytes(&scoped_path(root.path(), SCOPE)).await, settled_bytes);
    }

    /// Blocks an empty input set passing as a zero-candidate batch: the answers were not read, so
    /// the interval cannot settle.
    #[tokio::test]
    async fn an_empty_input_set_is_not_a_zero_candidate_batch() {
        let root = temp_root();
        record_answer(root.path(), SCOPE, WORKSPACE, &answer("answer-1", "one"))
            .await
            .unwrap();
        record_answer(root.path(), SCOPE, WORKSPACE, &answer("answer-2", "two"))
            .await
            .unwrap();
        let page = shard(root.path(), None).await;
        frozen(root.path(), None, &page).await;
        let before = bytes(&scoped_path(root.path(), SCOPE)).await;

        assert_eq!(
            refusal(accept(root.path(), &page, &[], &[]).await),
            AnswersRefusal::InputSetIncomplete
        );
        assert_eq!(bytes(&scoped_path(root.path(), SCOPE)).await, before);
        assert_eq!(
            scan(root.path()).await,
            Some(frozen_cursors(None, None, Some(2), BYTES)),
            "the interval stays frozen and unsettled"
        );
    }

    /// Blocks an acceptance naming only part of what it read, which would settle input the batch
    /// never accounted for.
    #[tokio::test]
    async fn a_partial_input_set_is_refused() {
        let root = temp_root();
        record_answer(root.path(), SCOPE, WORKSPACE, &answer("answer-1", "one"))
            .await
            .unwrap();
        record_answer(root.path(), SCOPE, WORKSPACE, &answer("answer-2", "two"))
            .await
            .unwrap();
        let page = shard(root.path(), None).await;
        assert_eq!(page_ids(&page), strings(&["answer-1", "answer-2"]));
        frozen(root.path(), None, &page).await;
        let before = bytes(&scoped_path(root.path(), SCOPE)).await;

        assert_eq!(
            refusal(accept(root.path(), &page, &["answer-1"], &[]).await),
            AnswersRefusal::InputSetIncomplete
        );
        assert_eq!(bytes(&scoped_path(root.path(), SCOPE)).await, before);
        assert_eq!(
            scan(root.path()).await,
            Some(frozen_cursors(None, None, Some(2), BYTES)),
            "an incomplete input set never advances the cursor"
        );
    }

    /// Blocks a caller-chosen upper bound settling answers the batch never read: the span is the
    /// one the page carries, its upper bound is that span's last sequence, and a page cannot widen
    /// its own span. A page that covers only a prefix settles only that prefix.
    #[tokio::test]
    async fn a_caller_supplied_upper_cannot_settle_unread_answers() {
        let root = temp_root();
        for (index, value) in ["one", "two", "three"].iter().enumerate() {
            record_answer(
                root.path(),
                SCOPE,
                WORKSPACE,
                &answer(&format!("answer-{}", index + 1), value),
            )
            .await
            .unwrap();
        }
        let one = bounded(root.path(), None, 1).await;
        assert_eq!(seqs(&one), vec![1]);
        assert!(one.deferred, "the caller bound left two answers behind");

        // There is no upper-bound parameter at all: the span ends at the last record the page
        // covered, so a caller cannot name a bound over answers the page never read. Repeating a
        // record to imply a wider span is refused.
        let mut duplicated = one.clone();
        duplicated.answers.push(one.answers[0].clone());
        let before = bytes(&scoped_path(root.path(), SCOPE)).await;
        assert_eq!(
            refusal(freeze(root.path(), None, &duplicated).await),
            AnswersRefusal::PageMismatch,
            "a page cannot widen its span by carrying a record twice"
        );
        assert_eq!(bytes(&scoped_path(root.path(), SCOPE)).await, before);
        assert_eq!(scan(root.path()).await, None);

        // The real page covers every unread answer, so its own last sequence is the upper bound.
        let whole = shard(root.path(), None).await;
        assert_eq!(page_ids(&whole), strings(&["answer-1", "answer-2", "answer-3"]));
        frozen(root.path(), None, &whole).await;
        assert_eq!(scan(root.path()).await, Some(frozen_cursors(None, None, Some(3), BYTES)));
        let ids = ["answer-1", "answer-2", "answer-3"];
        applied(accept(root.path(), &whole, &ids, &[]).await);
        assert_eq!(scan(root.path()).await, Some(cursors(Some(1), Some(3), None)));
        assert!(
            shard(root.path(), None).await.answers.is_empty(),
            "the next shard starts after the settled position"
        );
    }

    /// Blocks a legal budget-prefix page being unable to freeze: a bounded read of a long session
    /// freezes exactly what it read and settles only that, so the unread tail stays pending.
    #[tokio::test]
    async fn a_budget_prefix_page_freezes_only_what_it_read() {
        let root = temp_root();
        for (index, value) in ["one", "two", "three"].iter().enumerate() {
            record_answer(
                root.path(),
                SCOPE,
                WORKSPACE,
                &answer(&format!("answer-{}", index + 1), value),
            )
            .await
            .unwrap();
        }
        let page = bounded(root.path(), None, 1).await;
        assert_eq!(seqs(&page), vec![1]);
        assert!(
            page.deferred,
            "the caller's own bound left two answers behind"
        );
        assert_eq!(page.next_seq, Some(2));

        // The prefix freezes at its own last included sequence, not at the end of the session.
        assert_eq!(applied(freeze(root.path(), None, &page).await), 4);
        assert_eq!(scan(root.path()).await, Some(frozen_cursors(None, None, Some(1), BYTES)));
        assert_eq!(
            seqs(&shard(root.path(), None).await),
            vec![1],
            "the frozen prefix is the whole shard being generated"
        );

        // Settling the prefix leaves the unread tail pending.
        assert_eq!(
            applied(accept(root.path(), &page, &["answer-1"], &[]).await),
            5
        );
        assert_eq!(
            scan(root.path()).await,
            Some(cursors(Some(1), Some(1), None))
        );
        assert_eq!(
            seqs(&shard(root.path(), None).await),
            vec![2, 3],
            "the unread tail is offered by the next read"
        );
    }

    /// Blocks a late answer polluting a frozen interval or its replay: verification is bounded by
    /// the page and by the frozen upper, so a higher sequence joins a later batch instead.
    #[tokio::test]
    async fn a_late_answer_does_not_change_the_frozen_interval() {
        let root = temp_root();
        for (index, value) in ["one", "two", "three"].iter().enumerate() {
            record_answer(
                root.path(),
                SCOPE,
                WORKSPACE,
                &answer(&format!("answer-{}", index + 1), value),
            )
            .await
            .unwrap();
        }
        let page = bounded(root.path(), None, 1).await;
        frozen(root.path(), None, &page).await;

        // The answer arrives after the freeze, so it is outside the frozen interval.
        let (late_seq, written) = recorded(
            record_answer(root.path(), SCOPE, WORKSPACE, &answer("answer-4", "a late answer"))
                .await
                .unwrap(),
        );
        assert_eq!((late_seq, written), (4, true));

        let revision = applied(accept(root.path(), &page, &["answer-1"], &[]).await);
        assert_eq!(
            scan(root.path()).await,
            Some(cursors(Some(1), Some(1), None)),
            "the acceptance answers on the bounded interval, not on everything after settled"
        );
        // The same page replays exactly, without consuming or tripping over the late answer.
        assert_eq!(
            replayed(accept(root.path(), &page, &["answer-1"], &[]).await),
            revision
        );
        assert_eq!(
            scan(root.path()).await,
            Some(cursors(Some(1), Some(1), None))
        );
        assert_eq!(
            seqs(&shard(root.path(), None).await),
            vec![2, 3, 4],
            "the late answer is offered by a later batch"
        );
    }

    /// Blocks a page being accepted without matching the bounded interval: skipped, reordered,
    /// substituted and extra records stay mismatches, and a page past the frozen upper refuses.
    #[tokio::test]
    async fn the_page_must_still_match_the_bounded_interval() {
        let root = temp_root();
        for (index, value) in ["one", "two", "three"].iter().enumerate() {
            record_answer(
                root.path(),
                SCOPE,
                WORKSPACE,
                &answer(&format!("answer-{}", index + 1), value),
            )
            .await
            .unwrap();
        }
        let page = shard(root.path(), None).await;
        let before = bytes(&scoped_path(root.path(), SCOPE)).await;

        // A page that skips the first unread answer.
        let mut skipped = page.clone();
        skipped.answers.remove(0);
        skipped.deferred = true;
        skipped.next_seq = Some(2);
        assert_eq!(
            refusal(freeze(root.path(), None, &skipped).await),
            AnswersRefusal::PageMismatch
        );
        // A page that reorders the interval.
        let mut reordered = page.clone();
        reordered.answers.swap(0, 1);
        assert_eq!(
            refusal(freeze(root.path(), None, &reordered).await),
            AnswersRefusal::PageMismatch
        );
        // A page that substitutes one record.
        let mut substituted = page.clone();
        substituted.answers[0].record.value = "a value nobody gave".to_string();
        assert_eq!(
            refusal(freeze(root.path(), None, &substituted).await),
            AnswersRefusal::PageMismatch
        );
        // A page carrying a record beyond the interval it claims.
        let mut extra = page.clone();
        let mut beyond = extra.answers[2].clone();
        beyond.submission_seq = 4;
        extra.answers.push(beyond);
        assert_eq!(
            refusal(freeze(root.path(), None, &extra).await),
            AnswersRefusal::PageMismatch
        );
        // A page that claims a continuation that is not the next stored answer.
        let mut wrong_next = page.clone();
        wrong_next.answers.truncate(2);
        wrong_next.deferred = true;
        wrong_next.next_seq = Some(7);
        assert_eq!(
            refusal(freeze(root.path(), None, &wrong_next).await),
            AnswersRefusal::PageMismatch,
            "a continuation claim must name a real unread answer"
        );
        assert_eq!(bytes(&scoped_path(root.path(), SCOPE)).await, before);
        assert_eq!(scan(root.path()).await, None);

        // A page that claims a sequence past the frozen upper is not covered by the frozen bound.
        let prefix = bounded(root.path(), None, 2).await;
        assert!(prefix.deferred);
        frozen(root.path(), None, &prefix).await;
        let frozen_bytes = bytes(&scoped_path(root.path(), SCOPE)).await;
        assert_eq!(
            refusal(
                accept(
                    root.path(),
                    &page,
                    &["answer-1", "answer-2", "answer-3"],
                    &[]
                )
                .await
            ),
            AnswersRefusal::BoundNotFrozen
        );
        assert_eq!(bytes(&scoped_path(root.path(), SCOPE)).await, frozen_bytes);
        assert_eq!(
            scan(root.path()).await,
            Some(frozen_cursors(None, None, Some(2), BYTES))
        );
    }

    /// Blocks an inexact replay re-settling an interval: only the same page with the same input
    /// set replays, and a replay never moves a cursor or writes.
    #[tokio::test]
    async fn an_unequal_replay_is_refused() {
        let root = temp_root();
        for (index, value) in ["one", "two", "three"].iter().enumerate() {
            record_answer(
                root.path(),
                SCOPE,
                WORKSPACE,
                &answer(&format!("answer-{}", index + 1), value),
            )
            .await
            .unwrap();
        }
        let page = shard(root.path(), None).await;
        frozen(root.path(), None, &page).await;
        let ids = ["answer-1", "answer-2", "answer-3"];
        let revision = applied(accept(root.path(), &page, &ids, &[]).await);
        let settled_bytes = bytes(&scoped_path(root.path(), SCOPE)).await;
        let settled_scan = Some(cursors(Some(1), Some(3), None));
        assert_eq!(scan(root.path()).await, settled_scan);

        // The exact replay names the same page and the same input set.
        assert_eq!(
            replayed(accept(root.path(), &page, &ids, &[]).await),
            revision
        );
        assert_eq!(bytes(&scoped_path(root.path(), SCOPE)).await, settled_bytes);
        assert_eq!(scan(root.path()).await, settled_scan, "a replay never advances");

        // A different input set under the same page is not the batch that was accepted.
        assert_eq!(
            refusal(accept(root.path(), &page, &["answer-1", "answer-2"], &[]).await),
            AnswersRefusal::AlreadySettled
        );
        // Excluding one input afterwards is a different input set too.
        let two = ["answer-1", "answer-2"];
        let three = ["answer-3"];
        assert_eq!(
            refusal(accept(root.path(), &page, &two, &three).await),
            AnswersRefusal::AlreadySettled
        );
        // A page naming only settled history is a new claim on answers already settled.
        let mut truncated = page.clone();
        truncated.answers.truncate(2);
        assert_eq!(
            refusal(accept(root.path(), &truncated, &["answer-1", "answer-2"], &[]).await),
            AnswersRefusal::AlreadySettled
        );
        assert_eq!(bytes(&scoped_path(root.path(), SCOPE)).await, settled_bytes);
        assert_eq!(scan(root.path()).await, settled_scan);
    }

    /// Blocks a caller-supplied exclusion list passing as proof: an answer may only be excluded
    /// when the page this batch was generated from recorded it as not sendable at the store's own
    /// item limit, and the acceptance carries no per-item limit the caller could set.
    #[tokio::test]
    async fn the_oversize_limit_comes_from_the_page_not_the_caller() {
        let root = temp_root();
        for (index, value) in ["one", "two", "three"].iter().enumerate() {
            record_answer(
                root.path(),
                SCOPE,
                WORKSPACE,
                &answer(&format!("answer-{}", index + 1), value),
            )
            .await
            .unwrap();
        }
        // Every record fits the item limit, so the page marks none of them as not sendable.
        let page = shard(root.path(), None).await;
        assert!(page.oversize.is_empty());
        frozen(root.path(), None, &page).await;
        let before = bytes(&scoped_path(root.path(), SCOPE)).await;

        // Excluding a normal record is not a fact this page can support.
        assert_eq!(
            refusal(accept(root.path(), &page, &["answer-1", "answer-2"], &["answer-3"]).await),
            AnswersRefusal::InputSetConflict,
            "a record the page sent cannot be claimed as an exclusion"
        );
        assert_eq!(bytes(&scoped_path(root.path(), SCOPE)).await, before);
        // Promoting a sent record into the excluded list while keeping it accepted is a conflict.
        assert_eq!(
            refusal(accept(root.path(), &page, &["answer-1", "answer-3"], &["answer-3"]).await),
            AnswersRefusal::InputSetConflict
        );
        assert_eq!(bytes(&scoped_path(root.path(), SCOPE)).await, before);
        assert_eq!(
            scan(root.path()).await,
            Some(frozen_cursors(None, None, Some(3), BYTES))
        );

        // A caller cannot promote a sendable record into `oversize`: the store's own item limit
        // decides, so moving a sent record across is a mismatch.
        let mut promoted = page.clone();
        let moved = promoted.answers.pop().unwrap();
        promoted.oversize.push(moved);
        assert_eq!(
            refusal(freeze(root.path(), None, &promoted).await),
            AnswersRefusal::PageMismatch,
            "a record that fits the item limit cannot be presented as an exclusion"
        );
        assert_eq!(bytes(&scoped_path(root.path(), SCOPE)).await, before);
        assert_eq!(
            scan(root.path()).await,
            Some(frozen_cursors(None, None, Some(3), BYTES))
        );

        // Control: the same page really does settle when the split needs no exclusion.
        assert_eq!(
            applied(accept(root.path(), &page, &["answer-1", "answer-2", "answer-3"], &[]).await),
            5
        );
        assert_eq!(
            scan(root.path()).await,
            Some(cursors(Some(1), Some(3), None))
        );

        // The limit is the store's own: no per-item bound is a parameter.
        let source = include_str!("workspace_intelligence_rules_answers.rs");
        let production = source.split("#[cfg(test)]").next().unwrap();
        assert!(
            !production.contains("max_item_bytes"),
            "no caller-supplied per-item limit may decide an exclusion"
        );
    }

    /// Blocks the permanent stall where an answer can never be sent at all: not-sendable is a
    /// property of the record (the store's own item limit), so the page carries it as an exclusion
    /// and the batch settles instead of deferring it forever - and shrinking the temporary batch
    /// budget never turns a sendable answer into one.
    #[tokio::test]
    async fn an_answer_that_cannot_fit_the_batch_settles_as_excluded() {
        let root = temp_root();
        let long_value = value_of(140);
        assert!(
            record_bytes(&answer("answer-1", &long_value)) > MAX_ITEM_SEND_BYTES,
            "the head record is past the item limit"
        );
        record_answer(root.path(), SCOPE, WORKSPACE, &answer("answer-1", &long_value))
            .await
            .unwrap();
        record_answer(root.path(), SCOPE, WORKSPACE, &answer("answer-2", "two"))
            .await
            .unwrap();
        record_answer(root.path(), SCOPE, WORKSPACE, &answer("answer-3", "three"))
            .await
            .unwrap();
        let bound = MAX_ITEM_SEND_BYTES;
        assert_eq!(bound, 128 * 1024, "dedicated per-item limit");

        let page = bounded_bytes(root.path(), 10, bound).await;
        assert_eq!(page.max_total_bytes, bound, "the page carries its own bound");
        assert_eq!(
            page.oversize
                .iter()
                .map(|answer| answer.record.answer_id.clone())
                .collect::<Vec<String>>(),
            strings(&["answer-1"]),
            "a record that cannot be sent is reported, not dropped"
        );
        assert_eq!(seqs(&page), vec![2, 3], "the sendable tail is still read");
        assert!(!page.deferred, "nothing sendable was left behind");

        frozen(root.path(), None, &page).await;
        assert_eq!(
            scan(root.path()).await,
            Some(frozen_cursors(None, None, Some(3), bound)),
            "the frozen span ends at the last sequence the page covered"
        );
        applied(accept(root.path(), &page, &["answer-2", "answer-3"], &["answer-1"]).await);
        assert_eq!(
            scan(root.path()).await,
            Some(cursors(Some(1), Some(3), None))
        );
        let next = bounded_bytes(root.path(), 10, bound).await;
        assert!(
            next.answers.is_empty() && next.oversize.is_empty() && !next.deferred,
            "the settled span is not offered again"
        );

        // A first call whose only answer is not sendable settles it too, and the session is then
        // empty rather than deferred forever.
        let only = temp_root();
        let long_value = value_of(140);
        record_answer(
            only.path(),
            SCOPE,
            WORKSPACE,
            &answer("answer-1", &long_value),
        )
        .await
        .unwrap();
        let page = bounded_bytes(only.path(), 10, MAX_ITEM_SEND_BYTES).await;
        assert!(page.answers.is_empty());
        assert_eq!(page.oversize.len(), 1);
        assert!(
            !page.deferred,
            "a record that can never be sent is evidence, not a deferral"
        );
        frozen(only.path(), None, &page).await;
        applied(accept(only.path(), &page, &[], &["answer-1"]).await);
        assert_eq!(
            scan(only.path()).await,
            Some(cursors(Some(1), Some(1), None))
        );
        let after = bounded_bytes(only.path(), 10, MAX_ITEM_SEND_BYTES).await;
        assert!(
            after.answers.is_empty() && after.oversize.is_empty() && !after.deferred,
            "the session reads empty instead of stalling on the same page"
        );
    }

    /// Blocks a temporary budget deferral being turned into an exclusion: an item that fits the
    /// item limit but not together with what was already collected stays pending.
    #[tokio::test]
    async fn a_normal_budget_deferral_stays_pending() {
        let root = temp_root();
        // Every value is far below the item limit, and two of them fill one batch bound.
        for index in 1..=5 {
            record_answer(
                root.path(),
                SCOPE,
                WORKSPACE,
                &answer(&format!("answer-{index}"), &value_of(60)),
            )
            .await
            .unwrap();
        }
        let small = record_bytes(&answer("answer-1", &value_of(60)));
        let bound = MAX_ITEM_SEND_BYTES;
        assert!(small <= bound, "one record fits the bound");
        assert!(
            record_bytes(&answer("answer-2", &value_of(60))) <= MAX_ITEM_SEND_BYTES,
            "a deferred item is still sendable on its own"
        );

        let page = bounded_bytes(root.path(), 10, bound).await;
        assert_eq!(seqs(&page), vec![1, 2]);
        assert!(
            page.oversize.is_empty(),
            "a record that fits the item limit is never an exclusion"
        );
        assert!(page.deferred);
        assert_eq!(page.next_seq, Some(3));

        frozen(root.path(), None, &page).await;
        applied(accept(root.path(), &page, &["answer-1", "answer-2"], &[]).await);
        assert_eq!(
            scan(root.path()).await,
            Some(cursors(Some(1), Some(2), None))
        );

        let next = bounded_bytes(root.path(), 10, bound).await;
        assert_eq!(
            seqs(&next),
            vec![3, 4],
            "the deferred items are offered again, in order"
        );
        assert_eq!(next.answers[0].record.value, value_of(60));
        assert_eq!(next.next_seq, Some(5), "it is still followed by work");
        assert!(next.oversize.is_empty());
    }

    /// Blocks a temporary budget shortage being read as "not sendable": a record inside the item
    /// limit that does not fit the remaining page budget is a deferral that is never settled and
    /// comes back intact.
    #[tokio::test]
    async fn a_temporary_budget_shortage_stays_pending() {
        let root = temp_root();
        let large = value_of(70);
        record_answer(root.path(), SCOPE, WORKSPACE, &answer("answer-1", &large))
            .await
            .unwrap();
        record_answer(root.path(), SCOPE, WORKSPACE, &answer("answer-2", &large))
            .await
            .unwrap();
        record_answer(root.path(), SCOPE, WORKSPACE, &answer("answer-3", "three"))
            .await
            .unwrap();
        let held = record_bytes(&answer("answer-2", &large));
        assert!(
            held <= MAX_ITEM_SEND_BYTES,
            "the held record is individually sendable"
        );
        let bound = MAX_ITEM_SEND_BYTES;

        let page = bounded_bytes(root.path(), 10, bound).await;
        assert_eq!(seqs(&page), vec![1]);
        assert!(
            page.oversize.is_empty(),
            "a record inside the item limit is never evidence of an exclusion"
        );
        assert!(page.deferred);
        assert_eq!(page.next_seq, Some(2));

        // Settling only the page must not consume the held item.
        frozen(root.path(), None, &page).await;
        applied(accept(root.path(), &page, &["answer-1"], &[]).await);
        assert_eq!(
            scan(root.path()).await,
            Some(cursors(Some(1), Some(1), None)),
            "the settled cursor stops at the page"
        );

        let next = bounded_bytes(root.path(), 10, bound).await;
        assert_eq!(seqs(&next), vec![2, 3], "the held item is returned intact");
        assert_eq!(next.answers[0].record.value, large);
        assert!(next.oversize.is_empty());
        assert!(!next.deferred);
    }

    /// Blocks a frozen batch becoming unverifiable after a restart: the bound the page was read
    /// under is part of the frozen state, so a re-read reproduces the identical page.
    #[tokio::test]
    async fn a_frozen_batch_keeps_its_read_bound_across_a_restart() {
        let root = temp_root();
        for index in 1..=3 {
            record_answer(
                root.path(),
                SCOPE,
                WORKSPACE,
                &answer(&format!("answer-{index}"), &value_of(60)),
            )
            .await
            .unwrap();
        }
        let bound = MAX_ITEM_SEND_BYTES;
        let page = bounded_bytes(root.path(), 10, bound).await;
        assert_eq!(seqs(&page), vec![1, 2], "two records fill this bound");
        assert_eq!(page.next_seq, Some(3));
        frozen(root.path(), None, &page).await;

        // The store is the file: a restart is another read, and it asks for a much larger bound.
        let restarted = bounded_bytes(root.path(), 10, 4 * 1024 * 1024).await;
        assert_eq!(
            restarted.max_total_bytes, bound,
            "a frozen Session reports the bound it was frozen with, not the caller's"
        );
        assert_eq!(
            restarted, page,
            "the identical page is reproduced after a restart"
        );
        applied(accept(root.path(), &restarted, &["answer-1", "answer-2"], &[]).await);
        assert_eq!(
            scan(root.path()).await,
            Some(cursors(Some(1), Some(2), None))
        );
    }

    /// Blocks a caller reinterpreting a frozen page by changing the batch bound: the bound is
    /// persisted with the frozen upper, and the old batch stays recoverable at its own bound.
    #[tokio::test]
    async fn a_changed_batch_bound_cannot_reinterpret_a_frozen_page() {
        let root = temp_root();
        for index in 1..=3 {
            record_answer(
                root.path(),
                SCOPE,
                WORKSPACE,
                &answer(&format!("answer-{index}"), &value_of(60)),
            )
            .await
            .unwrap();
        }
        // The same answers read under two honest bounds give two different pages.
        let narrow = bounded_bytes(root.path(), 10, MAX_ITEM_SEND_BYTES).await;
        let wide = bounded_bytes(root.path(), 10, 4 * 1024 * 1024).await;
        assert_eq!(seqs(&narrow), vec![1, 2]);
        assert_eq!(seqs(&wide), vec![1, 2, 3]);
        assert_ne!(narrow.max_total_bytes, wide.max_total_bytes);

        frozen(root.path(), None, &narrow).await;
        let before = bytes(&scoped_path(root.path(), SCOPE)).await;
        assert_eq!(
            refusal(freeze(root.path(), None, &wide).await),
            AnswersRefusal::BudgetMismatch,
            "a page read under another bound cannot re-freeze the Session"
        );
        assert_eq!(bytes(&scoped_path(root.path(), SCOPE)).await, before);
        assert_eq!(
            refusal(accept(root.path(), &wide, &["answer-1", "answer-2", "answer-3"], &[]).await),
            AnswersRefusal::BudgetMismatch,
            "and it cannot be accepted either"
        );
        assert_eq!(bytes(&scoped_path(root.path(), SCOPE)).await, before);
        assert_eq!(
            scan(root.path()).await,
            Some(frozen_cursors(None, None, Some(2), MAX_ITEM_SEND_BYTES)),
            "the frozen cursors and the frozen bound are unchanged"
        );

        // The batch that was really read is still there, at its own bound.
        let recovered = bounded_bytes(root.path(), 10, MAX_ITEM_SEND_BYTES).await;
        assert_eq!(recovered, narrow);
        applied(accept(root.path(), &recovered, &["answer-1", "answer-2"], &[]).await);
        assert_eq!(
            scan(root.path()).await,
            Some(cursors(Some(1), Some(2), None))
        );
    }

    /// Blocks a not-sendable record being counted as sent: the accepted identities must be the
    /// page's own sent answers, in order, and the excluded ones its own not-sendable records.
    #[tokio::test]
    async fn an_oversize_answer_cannot_be_accepted_as_sent() {
        let root = temp_root();
        let long_value = value_of(140);
        record_answer(root.path(), SCOPE, WORKSPACE, &answer("answer-1", &long_value))
            .await
            .unwrap();
        record_answer(root.path(), SCOPE, WORKSPACE, &answer("answer-2", "two"))
            .await
            .unwrap();
        let page = bounded_bytes(root.path(), 10, MAX_ITEM_SEND_BYTES).await;
        assert_eq!(seqs(&page), vec![2]);
        assert_eq!(page.oversize.len(), 1);
        frozen(root.path(), None, &page).await;
        let before = bytes(&scoped_path(root.path(), SCOPE)).await;

        // Naming the not-sendable record as an accepted input would claim it was learnt from.
        assert_eq!(
            refusal(accept(root.path(), &page, &["answer-1", "answer-2"], &[]).await),
            AnswersRefusal::InputSetConflict,
            "an answer past the item limit is never an accepted input"
        );
        assert_eq!(bytes(&scoped_path(root.path(), SCOPE)).await, before);
        assert_eq!(
            refusal(accept(root.path(), &page, &["answer-2", "answer-1"], &[]).await),
            AnswersRefusal::InputSetConflict
        );
        assert_eq!(bytes(&scoped_path(root.path(), SCOPE)).await, before);

        // Control: the honest split settles the span.
        applied(accept(root.path(), &page, &["answer-2"], &["answer-1"]).await);
        assert_eq!(
            scan(root.path()).await,
            Some(cursors(Some(1), Some(2), None))
        );
    }

    /// Blocks a sent answer being dropped as an exclusion: the excluded identities must be exactly
    /// the page's not-sendable records.
    #[tokio::test]
    async fn a_sent_answer_cannot_be_excluded() {
        let root = temp_root();
        for index in 1..=2 {
            record_answer(
                root.path(),
                SCOPE,
                WORKSPACE,
                &answer(&format!("answer-{index}"), "small"),
            )
            .await
            .unwrap();
        }
        let page = bounded_bytes(root.path(), 10, MAX_ITEM_SEND_BYTES).await;
        assert!(page.oversize.is_empty());
        frozen(root.path(), None, &page).await;
        let before = bytes(&scoped_path(root.path(), SCOPE)).await;

        assert_eq!(
            refusal(accept(root.path(), &page, &["answer-1"], &["answer-2"]).await),
            AnswersRefusal::InputSetConflict,
            "a sent answer cannot be claimed as an exclusion"
        );
        assert_eq!(bytes(&scoped_path(root.path(), SCOPE)).await, before);
        assert_eq!(
            refusal(accept(root.path(), &page, &["answer-2", "answer-1"], &[]).await),
            AnswersRefusal::InputSetIncomplete,
            "the accepted identities must be the page's own, in order"
        );
        assert_eq!(bytes(&scoped_path(root.path(), SCOPE)).await, before);
        assert_eq!(
            scan(root.path()).await,
            Some(frozen_cursors(None, None, Some(2), MAX_ITEM_SEND_BYTES))
        );
    }

    /// Blocks unbounded evidence: every examined item counts against `max_items`, so a Session of
    /// excludable answers is read and settled one span at a time.
    #[tokio::test]
    async fn three_excludable_answers_respect_the_item_bound() {
        let root = temp_root();
        let long_value = value_of(140);
        for index in 1..=3 {
            record_answer(
                root.path(),
                SCOPE,
                WORKSPACE,
                &answer(&format!("answer-{index}"), &long_value),
            )
            .await
            .unwrap();
        }
        let bound = MAX_ITEM_SEND_BYTES;

        let first = bounded_bytes(root.path(), 1, bound).await;
        assert!(first.answers.is_empty());
        assert_eq!(
            first.oversize.len(),
            1,
            "one examined item bounds the evidence too"
        );
        assert_eq!(first.next_seq, Some(2));
        frozen(root.path(), None, &first).await;
        applied(accept(root.path(), &first, &[], &["answer-1"]).await);
        assert_eq!(
            scan(root.path()).await,
            Some(cursors(Some(1), Some(1), None)),
            "the batch advances by exactly its span"
        );

        let second = bounded_bytes(root.path(), 1, bound).await;
        assert_eq!(second.oversize.len(), 1);
        assert!(second.answers.is_empty());
        assert_eq!(second.oversize[0].submission_seq, 2);
        assert_eq!(second.next_seq, Some(3));
        frozen(root.path(), Some(1), &second).await;
        applied(accept(root.path(), &second, &[], &["answer-2"]).await);
        assert_eq!(
            scan(root.path()).await,
            Some(cursors(Some(2), Some(2), None))
        );

        let third = bounded_bytes(root.path(), 1, bound).await;
        assert_eq!(third.oversize.len(), 1);
        assert_eq!(third.next_seq, None);
        frozen(root.path(), Some(2), &third).await;
        applied(accept(root.path(), &third, &[], &["answer-3"]).await);
        assert_eq!(
            scan(root.path()).await,
            Some(cursors(Some(3), Some(3), None))
        );

        let done = bounded_bytes(root.path(), 1, bound).await;
        assert!(
            done.answers.is_empty() && done.oversize.is_empty() && !done.deferred,
            "the whole Session is settled, one bounded span at a time"
        );
    }

    /// Blocks a caller turning a temporary shortage into a permanent loss: a bound outside the
    /// declared range is refused instead of manufacturing exclusions or an unbounded page.
    #[tokio::test]
    async fn a_batch_bound_outside_the_declared_range_is_refused() {
        let root = temp_root();
        record_answer(root.path(), SCOPE, WORKSPACE, &answer("answer-1", "one"))
            .await
            .unwrap();
        let before = bytes(&scoped_path(root.path(), SCOPE)).await;

        let too_small = read_answer_shard(
            root.path(),
            SCOPE,
            WORKSPACE,
            SESSION,
            None,
            10,
            MAX_ITEM_SEND_BYTES - 1,
        )
        .await
        .expect_err("a bound below the item limit would manufacture exclusions");
        assert_eq!(too_small.code(), "batch_bound_out_of_range");
        let too_large = read_answer_shard(
            root.path(),
            SCOPE,
            WORKSPACE,
            SESSION,
            None,
            10,
            MAX_BATCH_BYTES + 1,
        )
        .await
        .expect_err("a bound above the declared maximum is not a bounded page");
        assert_eq!(too_large.code(), "batch_bound_out_of_range");
        assert_eq!(bytes(&scoped_path(root.path(), SCOPE)).await, before);

        // A page carrying such a bound cannot be frozen or accepted either.
        let page = bounded_bytes(root.path(), 10, MAX_ITEM_SEND_BYTES).await;
        let mut forged = page.clone();
        forged.max_total_bytes = MAX_ITEM_SEND_BYTES - 1;
        assert_eq!(
            refusal(freeze(root.path(), None, &forged).await),
            AnswersRefusal::BatchBoundOutOfRange
        );
        let mut forged = page.clone();
        forged.max_total_bytes = MAX_BATCH_BYTES + 1;
        assert_eq!(
            refusal(freeze(root.path(), None, &forged).await),
            AnswersRefusal::BatchBoundOutOfRange
        );
        assert_eq!(bytes(&scoped_path(root.path(), SCOPE)).await, before);
        assert_eq!(scan(root.path()).await, None);
    }

    /// Blocks a stale bound surviving a settle: a bound without a frozen upper is a corrupt
    /// document, never a silently ignored field.
    #[tokio::test]
    async fn a_frozen_bound_without_a_frozen_upper_is_corrupt() {
        let root = temp_root();
        for index in 1..=2 {
            record_answer(
                root.path(),
                SCOPE,
                WORKSPACE,
                &answer(&format!("answer-{index}"), "small"),
            )
            .await
            .unwrap();
        }
        let page = bounded_bytes(root.path(), 10, MAX_ITEM_SEND_BYTES).await;
        frozen(root.path(), None, &page).await;
        let stored = document(root.path(), SCOPE).await;

        // The document is rewritten with a valid checkpoint, so only the staleness can refuse it.
        let mut stale: AnswersDocument = serde_json::from_value(stored.clone()).unwrap();
        stale.scans.get_mut(SESSION).unwrap().frozen_seq = None;
        stale.checkpoint_digest = checkpoint(&stale).unwrap();
        write_document(root.path(), SCOPE, &serde_json::to_value(&stale).unwrap()).await;
        let stale_bytes = bytes(&scoped_path(root.path(), SCOPE)).await;
        assert_eq!(
            shard_error_code(root.path()).await,
            "corrupt_record",
            "a frozen bound without a frozen upper is inconsistent"
        );
        assert_eq!(bytes(&scoped_path(root.path(), SCOPE)).await, stale_bytes);

        // Control: dropping the stale bound as well is a consistent, readable document.
        let mut cleared: AnswersDocument = serde_json::from_value(stored.clone()).unwrap();
        cleared.scans.get_mut(SESSION).unwrap().frozen_seq = None;
        cleared.scans.get_mut(SESSION).unwrap().frozen_max_total_bytes = None;
        cleared.checkpoint_digest = checkpoint(&cleared).unwrap();
        write_document(root.path(), SCOPE, &serde_json::to_value(&cleared).unwrap()).await;
        assert_eq!(seqs(&shard(root.path(), None).await), vec![1, 2]);
    }

    /// Blocks a late answer corrupting a read-then-freeze sequence: the frozen span comes from the
    /// page, a restart reads the same span, and only that span can be settled.
    #[tokio::test]
    async fn read_then_late_then_freeze_then_restart_refreezes_the_same_span() {
        let root = temp_root();
        record_answer(root.path(), SCOPE, WORKSPACE, &answer("answer-1", "one"))
            .await
            .unwrap();
        record_answer(root.path(), SCOPE, WORKSPACE, &answer("answer-2", "two"))
            .await
            .unwrap();
        let page = shard(root.path(), None).await;
        assert_eq!(seqs(&page), vec![1, 2]);

        // The answer arrives after the read, so it is outside the span this batch generated from.
        let (late, written) = recorded(
            record_answer(root.path(), SCOPE, WORKSPACE, &answer("answer-3", "a late answer"))
                .await
                .unwrap(),
        );
        assert_eq!((late, written), (3, true));

        let revision = applied(freeze(root.path(), None, &page).await);
        assert_eq!(
            scan(root.path()).await,
            Some(frozen_cursors(None, None, Some(2), BYTES)),
            "the frozen span is the span that was read"
        );

        // A fresh read is the restart path (the module keeps no memory): it reports the frozen span
        // and names the late answer as that page's continuation.
        let capped = bounded(root.path(), None, 10).await;
        assert_eq!(seqs(&capped), vec![1, 2]);
        assert_eq!(
            capped.next_seq,
            Some(3),
            "the late answer is outside the frozen span"
        );

        // A re-freeze of the same page is the same frozen state, and a different span cannot
        // replace it.
        assert_eq!(replayed(freeze(root.path(), None, &page).await), revision);
        let accepted = applied(accept(root.path(), &page, &["answer-1", "answer-2"], &[]).await);
        assert_eq!(
            scan(root.path()).await,
            Some(cursors(Some(1), Some(2), None)),
            "the acceptance settles exactly the frozen span"
        );
        assert_eq!(
            replayed(accept(root.path(), &page, &["answer-1", "answer-2"], &[]).await),
            accepted,
            "a re-delivered acceptance writes nothing"
        );

        // A page covering a different span is not covered by the frozen state.
        let other = bounded(root.path(), None, 10).await;
        assert_eq!(seqs(&other), vec![3]);
        assert_eq!(
            refusal(accept(root.path(), &other, &["answer-3"], &[]).await),
            AnswersRefusal::BoundNotFrozen
        );
    }

    /// Blocks interleaved Sessions leaking into each other: each read is that Session's own
    /// ascending order, and one Session's cursors never move the other's.
    #[tokio::test]
    async fn interleaved_sessions_keep_their_own_order() {
        let root = temp_root();
        let plan = [
            (SESSION, "answer-1", "one"),
            (SESSION_2, "answer-2", "two"),
            (SESSION, "answer-3", "three"),
            (SESSION_2, "answer-4", "four"),
        ];
        for (session_id, answer_id, value) in plan {
            record_answer(
                root.path(),
                SCOPE,
                WORKSPACE,
                &answer_in(WORKSPACE, session_id, answer_id, value),
            )
            .await
            .unwrap();
        }
        let first = bounded(root.path(), None, 10).await;
        assert_eq!(seqs(&first), vec![1, 3], "one Session, ascending");
        let other = read_answer_shard(root.path(), SCOPE, WORKSPACE, SESSION_2, None, 10, BYTES)
            .await
            .unwrap();
        assert_eq!(seqs(&other), vec![2, 4], "the other Session, ascending");

        frozen(root.path(), None, &first).await;
        applied(accept(root.path(), &first, &["answer-1", "answer-3"], &[]).await);

        assert_eq!(
            read_scan_state(root.path(), SCOPE, WORKSPACE, SESSION_2)
                .await
                .unwrap(),
            None,
            "settling one Session writes no cursor for the other"
        );
        let other_after =
            read_answer_shard(root.path(), SCOPE, WORKSPACE, SESSION_2, None, 10, BYTES)
                .await
                .unwrap();
        assert_eq!(
            other_after, other,
            "the other Session's answers, order and deferral are untouched"
        );
        // The revision is document-scoped, so it advances; the settled input accounting is not.
        let stored = document(root.path(), SCOPE).await;
        assert_eq!(
            stored["settled_inputs"]
                .as_object()
                .unwrap()
                .keys()
                .cloned()
                .collect::<Vec<String>>(),
            vec![SESSION.to_string()],
            "only the accepted Session is accounted for"
        );
    }

    /// Blocks an oversized auxiliary field being caught only by the batch budget later: a record
    /// whose non-value fields exceed their caps is refused at record time, with no write.
    #[tokio::test]
    async fn an_oversized_auxiliary_field_is_refused() {
        let root = temp_root();
        recorded(
            record_answer(root.path(), SCOPE, WORKSPACE, &answer("answer-1", "one"))
                .await
                .unwrap(),
        );
        let before = bytes(&scoped_path(root.path(), SCOPE)).await;

        let mut huge_question = answer("answer-2", "two");
        huge_question.question_key = Some("q".repeat(MAX_QUESTION_KEY_BYTES + 1));
        assert_eq!(
            refusal(
                record_answer(root.path(), SCOPE, WORKSPACE, &huge_question)
                    .await
                    .unwrap()
            ),
            AnswersRefusal::AuxiliaryFieldTooLarge
        );
        assert_eq!(bytes(&scoped_path(root.path(), SCOPE)).await, before);

        let huge_id = "a".repeat(MAX_ANSWER_ID_BYTES + 1);
        assert_eq!(
            refusal(
                record_answer(root.path(), SCOPE, WORKSPACE, &answer(&huge_id, "two"))
                    .await
                    .unwrap()
            ),
            AnswersRefusal::AuxiliaryFieldTooLarge
        );
        assert_eq!(bytes(&scoped_path(root.path(), SCOPE)).await, before);
        assert_eq!(seqs(&shard(root.path(), None).await), vec![1]);

        // Control: a field exactly at its cap is admitted, so the refusal is a cap, not a ban.
        let mut at_cap = answer("answer-3", "two");
        at_cap.question_key = Some("q".repeat(MAX_QUESTION_KEY_BYTES));
        assert_eq!(
            recorded(record_answer(root.path(), SCOPE, WORKSPACE, &at_cap).await.unwrap()),
            (2, true)
        );
    }

    /// Blocks a future or unversioned document being parsed as if this build understood it: the
    /// version is read before the body, so the refusal is the version and never a body error.
    #[tokio::test]
    async fn a_future_version_refuses_before_the_body_is_parsed() {
        let root = temp_root();
        recorded(
            record_answer(root.path(), SCOPE, WORKSPACE, &answer("answer-1", "one"))
                .await
                .unwrap(),
        );
        let stored = document(root.path(), SCOPE).await;

        // The fixture also carries a body this build cannot parse, so a body-first reader would
        // report a malformed document instead of an unsupported version.
        let mut future = stored.clone();
        future["schema_version"] = json!(ANSWERS_SCHEMA_VERSION + 97);
        future["answers"][0]["record"]["workspace_id"] = json!(42);
        write_document(root.path(), SCOPE, &future).await;
        let future_bytes = bytes(&scoped_path(root.path(), SCOPE)).await;
        assert_eq!(
            shard_error_code(root.path()).await,
            "schema_unsupported",
            "the version decides before the body is parsed"
        );
        assert_eq!(
            bytes(&scoped_path(root.path(), SCOPE)).await,
            future_bytes
        );

        // A document with no readable version is unsupported as well, never a malformed record.
        let mut unversioned = stored.clone();
        unversioned.as_object_mut().unwrap().remove("schema_version");
        write_document(root.path(), SCOPE, &unversioned).await;
        let unversioned_bytes = bytes(&scoped_path(root.path(), SCOPE)).await;
        assert_eq!(
            shard_error_code(root.path()).await,
            "schema_unsupported"
        );
        assert_eq!(
            bytes(&scoped_path(root.path(), SCOPE)).await,
            unversioned_bytes
        );

        // Control: the same writer and reader accept the untouched document.
        write_document(root.path(), SCOPE, &stored).await;
        assert_eq!(seqs(&shard(root.path(), None).await), vec![1]);
    }

    /// Blocks an unknown field being folded into a malformed-document error or, worse, silently
    /// ignored: it is its own refusal, at the document and at the record level, and never
    /// rewritten.
    #[tokio::test]
    async fn an_unknown_field_is_refused_and_not_rewritten() {
        let root = temp_root();
        recorded(
            record_answer(root.path(), SCOPE, WORKSPACE, &answer("answer-1", "one"))
                .await
                .unwrap(),
        );
        let stored = document(root.path(), SCOPE).await;

        let mut extra = stored.clone();
        extra["unexpected_field"] = json!("x");
        write_document(root.path(), SCOPE, &extra).await;
        let extra_bytes = bytes(&scoped_path(root.path(), SCOPE)).await;
        assert_eq!(
            shard_error_code(root.path()).await,
            "unknown_field",
            "a document field this build does not know is its own refusal"
        );
        assert_eq!(bytes(&scoped_path(root.path(), SCOPE)).await, extra_bytes);

        let mut nested = stored.clone();
        nested["answers"][0]["record"]["unexpected"] = json!(1);
        write_document(root.path(), SCOPE, &nested).await;
        let nested_bytes = bytes(&scoped_path(root.path(), SCOPE)).await;
        assert_eq!(
            shard_error_code(root.path()).await,
            "unknown_field",
            "a record field this build does not know is refused the same way"
        );
        assert_eq!(bytes(&scoped_path(root.path(), SCOPE)).await, nested_bytes);

        // Control: without the extra field the same reader accepts the document.
        write_document(root.path(), SCOPE, &stored).await;
        assert_eq!(seqs(&shard(root.path(), None).await), vec![1]);
    }

    /// Blocks a batch-level failure advancing the cursor: without an acceptance the frozen interval
    /// and the settled position are exactly what they were.
    #[tokio::test]
    async fn a_failure_leaves_the_interval_untouched() {
        let root = temp_root();
        record_answer(root.path(), SCOPE, WORKSPACE, &answer("answer-1", "one"))
            .await
            .unwrap();
        record_answer(root.path(), SCOPE, WORKSPACE, &answer("answer-2", "two"))
            .await
            .unwrap();
        let page = shard(root.path(), None).await;
        frozen(root.path(), None, &page).await;
        let before = bytes(&scoped_path(root.path(), SCOPE)).await;

        // The batch failed (service error, timeout, cancel or a deferred budget): nothing called
        // accept, so a restarted scan must still cover the same interval.
        assert_eq!(scan(root.path()).await, Some(frozen_cursors(None, None, Some(2), BYTES)));
        assert_eq!(bytes(&scoped_path(root.path(), SCOPE)).await, before);
        assert_eq!(seqs(&shard(root.path(), None).await), vec![1, 2]);
    }

    /// Blocks a restart losing the stored position and rescanning settled history.
    #[tokio::test]
    async fn a_restart_rescans_from_the_stored_position() {
        let root = temp_root();
        for (index, value) in ["one", "two", "three"].iter().enumerate() {
            record_answer(
                root.path(),
                SCOPE,
                WORKSPACE,
                &answer(&format!("answer-{}", index + 1), value),
            )
            .await
            .unwrap();
        }
        let page = shard(root.path(), None).await;
        frozen(root.path(), None, &page).await;
        let ids = ["answer-1", "answer-2", "answer-3"];
        applied(accept(root.path(), &page, &ids, &[]).await);
        record_answer(root.path(), SCOPE, WORKSPACE, &answer("answer-4", "a late answer"))
            .await
            .unwrap();

        // A fresh caller reads the same store: no in-memory state survives.
        assert_eq!(
            scan(root.path()).await,
            Some(cursors(Some(1), Some(3), None))
        );
        assert_eq!(
            seqs(&shard(root.path(), None).await),
            vec![4],
            "the scan resumes after the stored position, never from the beginning"
        );

        // A frozen shard survives the restart and is read again from the stored position.
        let late = shard(root.path(), None).await;
        frozen(root.path(), Some(3), &late).await;
        assert_eq!(seqs(&shard(root.path(), None).await), vec![4]);
        assert_eq!(
            scan(root.path()).await,
            Some(frozen_cursors(Some(1), Some(3), Some(4), BYTES))
        );
    }

    /// Blocks one scope's or one Session's cursors and answers leaking into another's.
    #[tokio::test]
    async fn the_scan_state_is_isolated_per_scope_and_per_session() {
        let root = temp_root();
        let other_session = "session-2";
        let other_workspace = "workspace-b";
        let other_scope = "workspace-b::worktree-z";

        record_answer(root.path(), SCOPE, WORKSPACE, &answer("answer-1", "one"))
            .await
            .unwrap();
        record_answer(root.path(), SCOPE, WORKSPACE, &answer("answer-2", "two"))
            .await
            .unwrap();
        record_answer(
            root.path(),
            SCOPE,
            WORKSPACE,
            &answer_in(WORKSPACE, other_session, "answer-3", "three"),
        )
        .await
        .unwrap();
        record_answer(
            root.path(),
            other_scope,
            other_workspace,
            &answer_in(other_workspace, SESSION, "answer-1", "other workspace"),
        )
        .await
        .unwrap();
        let page = shard(root.path(), None).await;
        frozen(root.path(), None, &page).await;
        applied(accept(root.path(), &page, &["answer-1", "answer-2"], &[]).await);

        assert_eq!(
            seqs(
                &read_answer_shard(
                    root.path(),
                    SCOPE,
                    WORKSPACE,
                    other_session,
                    None,
                    10,
                    BYTES
                )
                .await
                .unwrap()
            ),
            vec![3],
            "another Session of the same scope has its own answers and no cursor"
        );
        assert_eq!(
            read_scan_state(root.path(), SCOPE, WORKSPACE, other_session)
                .await
                .unwrap(),
            None
        );
        assert_eq!(
            read_scan_state(root.path(), other_scope, other_workspace, SESSION)
                .await
                .unwrap(),
            None,
            "another scope has its own cursors"
        );
        assert_eq!(
            read_answer_shard(
                root.path(),
                other_scope,
                other_workspace,
                SESSION,
                None,
                10,
                BYTES
            )
            .await
            .unwrap()
            .answers[0]
                .record
                .value,
            "other workspace"
        );
        assert_ne!(
            scoped_path(root.path(), SCOPE),
            scoped_path(root.path(), other_scope)
        );
    }

    /// Blocks the answer store touching, rewriting or depending on the pushed v1 rules-sidecar
    /// document: the shipped v1 file keeps its bytes and its unchanged API read after this store
    /// has written into the same root.
    #[tokio::test]
    async fn the_v1_sidecar_file_is_never_touched() {
        let root = temp_root();
        let scope = "workspace-a@host-1";
        let v1_fixture = json!({
            "schema_version": 1,
            "scope": scope,
            "file_revision": 7,
            "sessions": {
                "session-1": {
                    "settled": {
                        "turn_index": 5,
                        "turn_id": "turn-5",
                        "message_id": "message-5",
                        "revision": "b".repeat(64),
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
                    "revision": "c".repeat(64),
                }],
                "conflict_target_ids": [],
                "control_generation": 11,
                "model_id": "model-1",
                "source_revision": "a".repeat(64),
            }],
            "excluded_overlong": [{
                "session_id": "session-1",
                "turn_index": 3,
                "turn_id": "turn-3",
                "message_id": "message-3",
                "revision": "e".repeat(64),
            }],
            "bad_inputs": [{
                "identity": {
                    "session_id": "session-1",
                    "turn_index": 2,
                    "turn_id": "turn-2",
                    "message_id": "message-2",
                    "revision": "d".repeat(64),
                },
                "attempts": 2,
                "reason_code": "revision_changed",
            }],
            "checkpoint_digest":
                "af430106ddf5e592d9a4b8e8d0a3da12f77ca3fafb98357e7a648782e5bb0d45",
        });
        let v1_path = v1_path(root.path(), scope);
        tokio::fs::create_dir_all(root.path()).await.unwrap();
        JsonFileStore
            .write_atomic_strict(&v1_path, &v1_fixture)
            .await
            .unwrap();
        let v1_before = bytes(&v1_path).await;
        let sidecar = crate::workspace_intelligence_rules_sidecar::RulesSidecarStore::new(
            root.path().to_path_buf(),
            vec![crate::workspace_intelligence_rules_sidecar::RULES_SIDECAR_SCHEMA_VERSION],
        );
        let snapshot = sidecar.read(scope).await.unwrap().unwrap();
        assert_eq!(snapshot.file_revision, 7);

        record_answer(
            root.path(),
            scope,
            WORKSPACE,
            &answer_in(WORKSPACE, SESSION, "answer-1", "one"),
        )
        .await
        .unwrap();
        let page = read_answer_shard(root.path(), scope, WORKSPACE, SESSION, None, 10, BYTES)
            .await
            .unwrap();
        applied(
            freeze_answer_upper(root.path(), scope, WORKSPACE, SESSION, None, &page)
                .await
                .unwrap(),
        );

        assert_eq!(
            bytes(&v1_path).await,
            v1_before,
            "the pushed v1 document is never rewritten by the answer store"
        );
        assert!(
            scoped_path(root.path(), scope).exists(),
            "the answer document lives in its own directory"
        );
        assert_ne!(v1_path, scoped_path(root.path(), scope));
        let reread = sidecar.read(scope).await.unwrap().unwrap();
        assert_eq!(reread, snapshot, "the v1 API still reads the same document");
        let v1_value: Value = serde_json::from_slice(&v1_before).unwrap();
        let v1_keys: BTreeSet<&str> = v1_value
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert!(
            !v1_keys.contains("answers"),
            "the v1 document keeps its shipped key set"
        );
    }

    /// Blocks a bound set that contradicts itself: the item limit must sit above an ordinary record
    /// and below the storage cap, and a batch bound may never be below the item limit.
    #[test]
    fn the_declared_bounds_are_consistent() {
        assert!(
            MAX_ITEM_SEND_BYTES > MAX_AUXILIARY_BYTES + 4096,
            "an ordinary record must never be treated as not sendable"
        );
        assert!(
            MAX_ITEM_SEND_BYTES < MAX_ANSWER_VALUE_BYTES,
            "a stored record must be able to exceed the item limit, or the exclusion path is dead"
        );
        assert!(
            MAX_ITEM_SEND_BYTES <= MAX_BATCH_BYTES,
            "the declared batch range must contain the item limit"
        );
        assert!(
            !batch_bound_out_of_range(MAX_ITEM_SEND_BYTES)
                && !batch_bound_out_of_range(MAX_BATCH_BYTES),
            "the declared range is inclusive"
        );
        assert!(
            batch_bound_out_of_range(MAX_ITEM_SEND_BYTES - 1)
                && batch_bound_out_of_range(MAX_BATCH_BYTES + 1),
            "both ends are enforced"
        );
    }

    /// Blocks an answer-retention policy creeping in: no clear, delete, purge, expiry or
    /// garbage-collection path may exist, because switching the feature off is not an input here.
    ///
    /// The one reset this store has is a learning-progress reset - it clears the scan cursors and
    /// the settled-input accounting of a scope and keeps every stored answer, which is why the
    /// closed public surface below names it explicitly instead of allowing a general clear.
    #[test]
    fn the_answer_store_has_no_clear_or_ttl_path() {
        let source = include_str!("workspace_intelligence_rules_answers.rs");
        let production = source.split("#[cfg(test)]").next().unwrap();
        for forbidden in [
            "fn clear",
            "fn delete",
            "fn remove",
            "fn purge",
            "fn forget",
            "fn expire",
            "garbage_collect",
            "expire_at",
            "time_to_live",
            "retain(",
        ] {
            assert!(
                !production.contains(forbidden),
                "the answer store must not be able to drop a record: {forbidden}"
            );
        }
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
                "accept_answer_batch".to_string(),
                "code".to_string(),
                "empty".to_string(),
                "freeze_answer_upper".to_string(),
                "read_answer_shard".to_string(),
                "read_scan_state".to_string(),
                "record_answer".to_string(),
                "release_answer_upper".to_string(),
                "reset_scan_progress".to_string(),
            ]),
            "the store exposes one progress-only reset, one bound-only release and no clear, \
             delete, purge or expiry path"
        );
        // The only reset in the module is the progress one: an answer-dropping reset would need a
        // name of its own, and no such name exists.
        let reset_functions: BTreeSet<&String> = public_functions
            .iter()
            .filter(|name| name.contains("reset") || name.contains("restart"))
            .collect();
        assert_eq!(
            reset_functions,
            BTreeSet::from([&"reset_scan_progress".to_string()]),
            "no other reset exists, so answers cannot be discarded through one"
        );
    }

    /// Blocks losing answers on reopen and blocks a tampered or future document being read as if it
    /// were valid: the checkpoint covers the answers, the cursors and the workspace binding.
    #[tokio::test]
    async fn answers_survive_a_reopen_and_are_covered_by_the_checkpoint() {
        let root = temp_root();
        record_answer(root.path(), SCOPE, WORKSPACE, &answer("answer-1", "one"))
            .await
            .unwrap();
        record_answer(root.path(), SCOPE, WORKSPACE, &answer("answer-2", "two"))
            .await
            .unwrap();
        let page = shard(root.path(), None).await;
        frozen(root.path(), None, &page).await;
        applied(accept(root.path(), &page, &["answer-1", "answer-2"], &[]).await);
        let stored_before = document(root.path(), SCOPE).await;

        assert_eq!(
            scan(root.path()).await,
            Some(cursors(Some(1), Some(2), None)),
            "the cursors survive a reopen"
        );
        assert!(shard(root.path(), None).await.answers.is_empty());

        // The checkpoint covers the stored answers themselves, not only its own bytes.
        let mut edited = stored_before.clone();
        edited["answers"][0]["record"]["value"] = json!("a rule I never gave");
        write_document(root.path(), SCOPE, &edited).await;
        let edited_bytes = bytes(&scoped_path(root.path(), SCOPE)).await;
        assert_eq!(
            shard_error_code(root.path()).await,
            "checkpoint_mismatch",
            "an edited answer no longer matches the checkpoint"
        );
        assert_eq!(bytes(&scoped_path(root.path(), SCOPE)).await, edited_bytes);

        // The checkpoint covers the settled-interval start of the cursors too.
        let mut cursors_edited = stored_before.clone();
        cursors_edited["scans"][SESSION]["settled_from_seq"] = json!(2);
        write_document(root.path(), SCOPE, &cursors_edited).await;
        let cursors_bytes = bytes(&scoped_path(root.path(), SCOPE)).await;
        assert_eq!(
            shard_error_code(root.path()).await,
            "checkpoint_mismatch",
            "the settled-interval start is inside the checkpoint"
        );
        assert_eq!(
            bytes(&scoped_path(root.path(), SCOPE)).await,
            cursors_bytes
        );

        // The workspace binding is part of the document and is verified on every read.
        let mut foreign = stored_before.clone();
        foreign["workspace_id"] = json!("workspace-b");
        write_document(root.path(), SCOPE, &foreign).await;
        let foreign_bytes = bytes(&scoped_path(root.path(), SCOPE)).await;
        assert_eq!(
            shard_error_code(root.path()).await,
            "document_workspace_mismatch",
            "a document of another workspace is never read as this one"
        );
        assert_eq!(
            bytes(&scoped_path(root.path(), SCOPE)).await,
            foreign_bytes
        );

        // The accepted/excluded split of the settled interval is inside the checkpoint too, so a
        // replay cannot be made to look exact by editing the document.
        let mut split_edited = stored_before.clone();
        split_edited["settled_inputs"][SESSION]["accepted"] = json!(["answer-1"]);
        write_document(root.path(), SCOPE, &split_edited).await;
        let split_bytes = bytes(&scoped_path(root.path(), SCOPE)).await;
        assert_eq!(
            shard_error_code(root.path()).await,
            "checkpoint_mismatch",
            "the settled input accounting is inside the checkpoint"
        );
        assert_eq!(bytes(&scoped_path(root.path(), SCOPE)).await, split_bytes);

        let mut tampered = stored_before.clone();
        tampered["checkpoint_digest"] = json!("9".repeat(64));
        write_document(root.path(), SCOPE, &tampered).await;
        let tampered_bytes = bytes(&scoped_path(root.path(), SCOPE)).await;
        assert_eq!(shard_error_code(root.path()).await, "checkpoint_mismatch");
        assert_eq!(
            bytes(&scoped_path(root.path(), SCOPE)).await,
            tampered_bytes
        );

        let mut newer = stored_before.clone();
        newer["schema_version"] = json!(ANSWERS_SCHEMA_VERSION + 1);
        write_document(root.path(), SCOPE, &newer).await;
        let newer_bytes = bytes(&scoped_path(root.path(), SCOPE)).await;
        assert_eq!(
            shard_error_code(root.path()).await,
            "schema_unsupported",
            "a newer document is never read as this one"
        );
        assert_eq!(bytes(&scoped_path(root.path(), SCOPE)).await, newer_bytes);

        // Control: restoring the document that matches its own checkpoint reads both answers. The
        // settled cursors are cleared for the control, because a read position can no longer
        // re-enter settled history, so their interval has to be unread for this to be a read.
        let mut restored: AnswersDocument =
            serde_json::from_value(stored_before.clone()).expect("stored document");
        restored.scans.clear();
        restored.settled_inputs.clear();
        restored.checkpoint_digest = checkpoint(&restored).expect("checkpoint");
        write_document(
            root.path(),
            SCOPE,
            &serde_json::to_value(&restored).expect("document value"),
        )
        .await;
        assert_eq!(
            read_answer_shard(root.path(), SCOPE, WORKSPACE, SESSION, None, 10, BYTES)
                .await
                .unwrap()
                .answers
                .iter()
                .map(|answer| answer.record.value.clone())
                .collect::<Vec<_>>(),
            vec!["one".to_string(), "two".to_string()]
        );
    }

    /// Blocks the regression that a stale read position re-sends input a model already learned:
    /// `after_seq` is only an optimisation over the stored settled position, never a way to
    /// re-enter settled history, and it cannot escape a frozen upper bound either.
    #[tokio::test]
    async fn a_stale_read_position_cannot_relearn_settled_answers() {
        let root = temp_root();
        for (answer_id, value) in [("answer-1", "one"), ("answer-2", "two")] {
            record_answer(root.path(), SCOPE, WORKSPACE, &answer(answer_id, value))
                .await
                .unwrap();
        }
        let page = shard(root.path(), None).await;
        assert_eq!(seqs(&page), vec![1, 2]);
        frozen(root.path(), None, &page).await;
        applied(accept(root.path(), &page, &["answer-1", "answer-2"], &[]).await);
        let settled = scan(root.path()).await.expect("the Session has cursors");
        let settled_bytes = bytes(&scoped_path(root.path(), SCOPE)).await;

        // A position at or before the settled one re-reads nothing at all: the stored settled
        // position is the effective lower bound.
        for stale in [Some(0), Some(1), Some(2)] {
            let shard = bounded(root.path(), stale, 10).await;
            assert!(
                shard.answers.is_empty() && shard.oversize.is_empty(),
                "a stale read position {stale:?} must not re-send settled answers, observed {:?}",
                seqs(&shard)
            );
            assert_eq!(shard.next_seq, None, "no settled answer is left behind");
            assert!(!shard.deferred, "a read of settled history defers nothing");
        }
        assert_eq!(
            scan(root.path()).await,
            Some(settled),
            "the read moves no cursor"
        );
        assert_eq!(
            bytes(&scoped_path(root.path(), SCOPE)).await,
            settled_bytes,
            "the read writes nothing"
        );

        // A stale position does not escape the frozen upper bound either: the page is the frozen
        // span itself, and what lies beyond it is the page's own continuation.
        for (answer_id, value) in [("answer-3", "three"), ("answer-4", "four")] {
            record_answer(root.path(), SCOPE, WORKSPACE, &answer(answer_id, value))
                .await
                .unwrap();
        }
        let pending = shard(root.path(), None).await;
        assert_eq!(seqs(&pending), vec![3, 4]);
        frozen(root.path(), Some(2), &pending).await;
        let frozen_bytes = bytes(&scoped_path(root.path(), SCOPE)).await;
        let stale_frozen = bounded(root.path(), Some(0), 10).await;
        assert_eq!(
            seqs(&stale_frozen),
            vec![3, 4],
            "a stale position reads the frozen span, not settled answers before it"
        );
        assert_eq!(stale_frozen.next_seq, None);
        assert_eq!(
            bytes(&scoped_path(root.path(), SCOPE)).await,
            frozen_bytes
        );

        // A legitimate position inside the unsettled tail still starts there.
        let tail = bounded(root.path(), Some(3), 10).await;
        assert_eq!(
            seqs(&tail),
            vec![4],
            "a position inside the unsettled tail still starts there"
        );
        assert_eq!(tail.next_seq, None);
        assert_eq!(
            bytes(&scoped_path(root.path(), SCOPE)).await,
            frozen_bytes,
            "neither read writes anything"
        );
    }

    async fn reset(root: &Path, workspace: &str) -> AnswersOutcome {
        reset_scan_progress(root, SCOPE, workspace)
            .await
            .expect("reset scan progress")
    }

    async fn reset_error_code(root: &Path, workspace: &str) -> &'static str {
        reset_scan_progress(root, SCOPE, workspace)
            .await
            .expect_err("the reset must be refused")
            .code()
    }

    /// Blocks the regression where discarding learning progress also drops the human's own answers,
    /// renumbers them, or leaves one Session's cursors behind because another one was cleared.
    #[tokio::test]
    async fn a_progress_reset_clears_cursors_and_keeps_every_answer() {
        let root = temp_root();
        for (answer_id, value) in [("answer-1", "one"), ("answer-2", "two")] {
            record_answer(root.path(), SCOPE, WORKSPACE, &answer(answer_id, value))
                .await
                .unwrap();
        }
        // A second Session settles its own interval, so the reset has two cursor structures and two
        // settled-input accountings to discard.
        record_answer(
            root.path(),
            SCOPE,
            WORKSPACE,
            &answer_in(WORKSPACE, SESSION_2, "answer-3", "three"),
        )
        .await
        .unwrap();
        let page = shard(root.path(), None).await;
        frozen(root.path(), None, &page).await;
        applied(accept(root.path(), &page, &["answer-1", "answer-2"], &[]).await);
        let second = read_answer_shard(root.path(), SCOPE, WORKSPACE, SESSION_2, None, 10, BYTES)
            .await
            .unwrap();
        applied(
            freeze_answer_upper(root.path(), SCOPE, WORKSPACE, SESSION_2, None, &second)
                .await
                .unwrap(),
        );
        applied(
            accept_answer_batch(
                root.path(),
                SCOPE,
                WORKSPACE,
                SESSION_2,
                &second,
                &strings(&["answer-3"]),
                &[],
            )
            .await
            .unwrap(),
        );

        let stored_before = document(root.path(), SCOPE).await;
        let answers_before = stored_before["answers"].clone();
        assert_eq!(stored_before["scans"].as_object().unwrap().len(), 2);
        assert_eq!(stored_before["settled_inputs"].as_object().unwrap().len(), 2);
        let revision_before = stored_before["file_revision"].as_u64().unwrap();

        let reset_revision = applied(reset(root.path(), WORKSPACE).await);
        assert_eq!(reset_revision, revision_before + 1, "the reset advances the revision");

        let stored_after = document(root.path(), SCOPE).await;
        assert_eq!(
            stored_after["answers"], answers_before,
            "every answer, its submission sequence and its record content survive byte for byte"
        );
        assert_eq!(
            stored_after["next_submission_seq"], stored_before["next_submission_seq"],
            "the monotonic submission sequence is kept, so no sequence is ever reused"
        );
        assert_eq!(
            stored_after["workspace_id"], stored_before["workspace_id"],
            "the workspace binding is part of the document identity, not of progress"
        );
        assert_eq!(stored_after["scans"], json!({}), "no Session keeps a cursor");
        assert_eq!(
            stored_after["settled_inputs"],
            json!({}),
            "no Session keeps its settled input accounting"
        );
        assert_eq!(scan(root.path()).await, None);
        assert_eq!(
            read_answer_shard(root.path(), SCOPE, WORKSPACE, SESSION_2, None, 10, BYTES)
                .await
                .unwrap()
                .answers
                .len(),
            1,
            "the second Session starts at its stored answer again too"
        );
        assert_eq!(
            seqs(&shard(root.path(), None).await),
            vec![1, 2],
            "the scan starts at the first stored answer again"
        );

        // Nothing is left to discard: the repeated reset is the already-satisfied answer and writes
        // nothing at all.
        let cleared = bytes(&scoped_path(root.path(), SCOPE)).await;
        assert_eq!(replayed(reset(root.path(), WORKSPACE).await), reset_revision);
        assert_eq!(bytes(&scoped_path(root.path(), SCOPE)).await, cleared);

        // The submission sequence kept counting across the reset.
        assert_eq!(
            recorded(
                record_answer(root.path(), SCOPE, WORKSPACE, &answer("answer-4", "four"))
                    .await
                    .unwrap()
            ),
            (4, true),
            "an answer recorded after a reset gets the next sequence, never a reused one"
        );
    }

    /// Blocks a reset that writes when it is refused, and blocks it from being reachable for a
    /// workspace the document does not belong to or for a document this build cannot understand.
    #[tokio::test]
    async fn a_progress_reset_refuses_a_foreign_workspace_and_a_broken_document() {
        let root = temp_root();
        record_answer(root.path(), SCOPE, WORKSPACE, &answer("answer-1", "one"))
            .await
            .unwrap();
        record_answer(root.path(), SCOPE, WORKSPACE, &answer("answer-2", "two"))
            .await
            .unwrap();
        let page = shard(root.path(), None).await;
        frozen(root.path(), None, &page).await;
        applied(accept(root.path(), &page, &["answer-1", "answer-2"], &[]).await);
        let revision_before = document(root.path(), SCOPE).await["file_revision"]
            .as_u64()
            .unwrap();

        // Control: the same call on the bound workspace does write, so a no-write assertion below
        // cannot pass because the write path was never reached.
        let control = applied(reset(root.path(), WORKSPACE).await);
        assert_eq!(control, revision_before + 1);
        assert_eq!(scan(root.path()).await, None);

        // Progress again, then a foreign expected workspace: the document is bound to its
        // workspace, so the call is refused and the progress is still there afterwards.
        let page = shard(root.path(), None).await;
        frozen(root.path(), None, &page).await;
        applied(accept(root.path(), &page, &["answer-1", "answer-2"], &[]).await);
        let settled = scan(root.path()).await;
        let progress = bytes(&scoped_path(root.path(), SCOPE)).await;
        assert_eq!(
            reset_error_code(root.path(), "workspace-b").await,
            "document_workspace_mismatch"
        );
        assert_eq!(
            bytes(&scoped_path(root.path(), SCOPE)).await,
            progress,
            "a refused reset writes nothing"
        );
        assert_eq!(
            scan(root.path()).await,
            settled,
            "a refused reset discards nothing"
        );

        // A document whose checkpoint does not match its contents is refused, never repaired.
        let mut tampered = document(root.path(), SCOPE).await;
        tampered["checkpoint_digest"] = json!("9".repeat(64));
        write_document(root.path(), SCOPE, &tampered).await;
        let tampered_bytes = bytes(&scoped_path(root.path(), SCOPE)).await;
        assert_eq!(
            reset_error_code(root.path(), WORKSPACE).await,
            "checkpoint_mismatch"
        );
        assert_eq!(
            bytes(&scoped_path(root.path(), SCOPE)).await,
            tampered_bytes
        );
        assert_eq!(
            document(root.path(), SCOPE).await["checkpoint_digest"],
            json!("9".repeat(64)),
            "a reset never repairs a document it cannot verify"
        );

        // A document of another schema version is refused as well.
        let mut newer = document(root.path(), SCOPE).await;
        newer["schema_version"] = json!(ANSWERS_SCHEMA_VERSION + 1);
        write_document(root.path(), SCOPE, &newer).await;
        let newer_bytes = bytes(&scoped_path(root.path(), SCOPE)).await;
        assert_eq!(
            reset_error_code(root.path(), WORKSPACE).await,
            "schema_unsupported"
        );
        assert_eq!(bytes(&scoped_path(root.path(), SCOPE)).await, newer_bytes);
    }

    /// Blocks a reset creating the store directory, a document or a lock file for a scope it does
    /// not have to touch.
    #[tokio::test]
    async fn a_progress_reset_of_an_unused_scope_creates_nothing() {
        let root = temp_root();
        let missing = root.path().join("never-written");
        assert_eq!(replayed(reset(&missing, WORKSPACE).await), 0);
        assert!(!missing.exists(), "a reset must not create the store root");
        let path = answer_path(&missing, SCOPE).unwrap();
        assert!(!path.exists(), "a reset must not create a document");
        assert!(
            !path.parent().unwrap().exists(),
            "a reset must not create the store directory"
        );
    }

    async fn shard_error_code(root: &Path) -> &'static str {
        read_answer_shard(root, SCOPE, WORKSPACE, SESSION, None, 10, BYTES)
            .await
            .expect_err("the document must be refused")
            .code()
    }

    async fn release(root: &Path, session_id: &str) -> AnswersOutcome {
        release_answer_upper(root, SCOPE, WORKSPACE, session_id)
            .await
            .expect("release the frozen bound")
    }

    async fn release_error_code(root: &Path, workspace: &str) -> &'static str {
        release_answer_upper(root, SCOPE, workspace, SESSION)
            .await
            .expect_err("the release must be refused")
            .code()
    }

    /// Blocks the regression where a bound a failed batch froze can never be given up: the release
    /// returns the Session to its settled position, so the next read - and the next freeze - works
    /// on a different interval instead of being pinned to the bound the failure left behind.
    #[tokio::test]
    async fn a_released_bound_returns_the_session_to_its_settled_position() {
        let root = temp_root();
        let stored = [("answer-1", "one"), ("answer-2", "two"), ("answer-3", "three")];
        for (answer_id, value) in stored {
            record_answer(root.path(), SCOPE, WORKSPACE, &answer(answer_id, value))
                .await
                .unwrap();
        }
        let first = bounded(root.path(), None, 1).await;
        frozen(root.path(), None, &first).await;

        // A frozen bound caps the read, so the only way past it is the release.
        assert_eq!(seqs(&bounded(root.path(), None, 10).await), vec![1]);
        let revision = document(root.path(), SCOPE).await["file_revision"]
            .as_u64()
            .unwrap();
        assert_eq!(applied(release(root.path(), SESSION).await), revision + 1);
        assert_eq!(
            scan(root.path()).await,
            Some(cursors(None, None, None)),
            "the release clears the frozen pair and leaves the settled side as it was"
        );
        assert_eq!(
            seqs(&bounded(root.path(), None, 10).await),
            vec![1, 2, 3],
            "the next read starts from the settled position again"
        );

        // A different bound can be frozen afterwards: nothing of the released one restricts it.
        let wider = bounded(root.path(), None, 2).await;
        assert_eq!(seqs(&wider), vec![1, 2]);
        frozen(root.path(), None, &wider).await;
        assert_eq!(
            scan(root.path()).await.map(|cursors| cursors.frozen_seq),
            Some(Some(2))
        );
    }

    /// Blocks a release that moves the settled position, rewrites an answer, reuses a submission
    /// sequence, or writes when there is nothing to release.
    #[tokio::test]
    async fn a_release_keeps_settled_answers_and_writes_only_when_a_bound_is_frozen() {
        let root = temp_root();
        let stored = [("answer-1", "one"), ("answer-2", "two"), ("answer-3", "three")];
        for (answer_id, value) in stored {
            record_answer(root.path(), SCOPE, WORKSPACE, &answer(answer_id, value))
                .await
                .unwrap();
        }
        let settled_page = bounded(root.path(), None, 2).await;
        frozen(root.path(), None, &settled_page).await;
        applied(accept(root.path(), &settled_page, &["answer-1", "answer-2"], &[]).await);
        let pending = bounded(root.path(), None, 10).await;
        assert_eq!(seqs(&pending), vec![3]);
        frozen(root.path(), Some(2), &pending).await;

        let stored_before = document(root.path(), SCOPE).await;
        let revision = stored_before["file_revision"].as_u64().unwrap();
        let released = applied(release(root.path(), SESSION).await);
        assert_eq!(released, revision + 1);

        let stored_after = document(root.path(), SCOPE).await;
        assert_eq!(
            stored_after["answers"], stored_before["answers"],
            "every answer keeps its record and its submission sequence"
        );
        assert_eq!(
            stored_after["next_submission_seq"], stored_before["next_submission_seq"],
            "the monotonic submission sequence is never rewound"
        );
        assert_eq!(
            stored_after["settled_inputs"], stored_before["settled_inputs"],
            "the settled accounting of an accepted interval is not progress a release may discard"
        );
        let cursors = scan(root.path()).await.expect("the Session keeps its cursors");
        assert_eq!(cursors.settled_seq, Some(2), "the settled position stays");
        assert_eq!(cursors.settled_from_seq, Some(1));
        assert_eq!(cursors.frozen_seq, None);
        assert_eq!(cursors.frozen_max_total_bytes, None);

        // Nothing is frozen now: the release is the already-satisfied answer and writes nothing.
        let cleared = bytes(&scoped_path(root.path(), SCOPE)).await;
        assert_eq!(replayed(release(root.path(), SESSION).await), released);
        assert_eq!(bytes(&scoped_path(root.path(), SCOPE)).await, cleared);

        // A Session this document never scanned has nothing to release either, and a document that
        // does not exist is not created by asking.
        assert_eq!(replayed(release(root.path(), SESSION_2).await), released);
        let absent = root.path().join("never-written");
        assert_eq!(replayed(release(&absent, SESSION).await), 0);
        assert!(!absent.exists(), "a release must not create the store root");

        // The sequence kept counting, so no stored answer lost its identity.
        assert_eq!(
            recorded(
                record_answer(root.path(), SCOPE, WORKSPACE, &answer("answer-4", "four"))
                    .await
                    .unwrap()
            ),
            (4, true)
        );
    }

    /// Blocks a release that rewrites, repairs or reinterprets a document it cannot verify, and one
    /// that forgets the workspace binding on a call that only gives up a bound.
    #[tokio::test]
    async fn a_release_refuses_a_foreign_workspace_and_a_document_it_cannot_verify() {
        let root = temp_root();
        record_answer(root.path(), SCOPE, WORKSPACE, &answer("answer-1", "one"))
            .await
            .unwrap();
        let page = bounded(root.path(), None, 10).await;
        frozen(root.path(), None, &page).await;

        // Control: the same call on the bound workspace does release, so a no-write assertion below
        // cannot pass because the write path was never reached.
        applied(release(root.path(), SESSION).await);
        assert_eq!(scan(root.path()).await.map(|cursors| cursors.frozen_seq), Some(None));
        let page = bounded(root.path(), None, 10).await;
        frozen(root.path(), None, &page).await;
        assert_eq!(
            scan(root.path()).await.map(|cursors| cursors.frozen_seq),
            Some(Some(1))
        );

        let frozen_bytes = bytes(&scoped_path(root.path(), SCOPE)).await;
        assert_eq!(
            release_error_code(root.path(), "workspace-b").await,
            "document_workspace_mismatch"
        );
        assert_eq!(
            bytes(&scoped_path(root.path(), SCOPE)).await,
            frozen_bytes,
            "a refused release writes nothing and gives up nothing"
        );
        assert_eq!(
            scan(root.path()).await.map(|cursors| cursors.frozen_seq),
            Some(Some(1)),
            "the bound the release could not give up is still the stored one"
        );

        // A tampered checkpoint is refused, never repaired.
        let mut tampered = document(root.path(), SCOPE).await;
        tampered["checkpoint_digest"] = json!("9".repeat(64));
        write_document(root.path(), SCOPE, &tampered).await;
        let tampered_bytes = bytes(&scoped_path(root.path(), SCOPE)).await;
        assert_eq!(
            release_error_code(root.path(), WORKSPACE).await,
            "checkpoint_mismatch"
        );
        assert_eq!(
            bytes(&scoped_path(root.path(), SCOPE)).await,
            tampered_bytes
        );

        // A future schema version is refused before any body is parsed, and left untouched.
        let mut newer = tampered.clone();
        newer["schema_version"] = json!(ANSWERS_SCHEMA_VERSION + 1);
        write_document(root.path(), SCOPE, &newer).await;
        let newer_bytes = bytes(&scoped_path(root.path(), SCOPE)).await;
        assert_eq!(
            release_error_code(root.path(), WORKSPACE).await,
            "schema_unsupported"
        );
        assert_eq!(bytes(&scoped_path(root.path(), SCOPE)).await, newer_bytes);
    }
}
