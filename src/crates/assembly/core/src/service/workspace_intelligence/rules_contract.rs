//! Shared value contract for the rules-learning input: bounds, item shape, rejection
//! reasons, the two closed code tables this slice decides by, and the counters.
//!
//! # P4 / LP1-2 first slice: the input contract, and nothing after it
//!
//! This module is one bounded package of the rules main-generation chain. It owns the value
//! types that a later generation slice, a later host pass and a later status projection code
//! against. It performs no IO, calls no model, persists nothing, reads no clock, emits no log
//! line and adds no host or app entry point. The eligibility decision over a persisted turn
//! is [`super::rules_input`]; the ordering, dedup and budget projection is
//! [`super::rules_batch`].
//!
//! # Bounds are supplied, not chosen here
//!
//! Every limit is an upper limit the caller passes in. This module deliberately carries no
//! default bound, because "how many bytes of user text one generation may carry" is a
//! product decision that belongs to the wiring slice, not to the contract that compares
//! against it. An item over the per-item bound is excluded whole, never shortened: this tree
//! does not call `truncate_middle_tokens` or any other truncation, because a shortened user
//! sentence is a statement the user never wrote.
//!
//! # Identity is copied, never derived
//!
//! [`RulesInputItem::item_id`] and [`RulesInputItem::message_id`] are the persisted
//! `user_message.id` copied verbatim. Nothing here hashes, reformats, prefixes or
//! synthesizes an identifier: a rule generated from an item has to be traceable to the
//! message that produced it, and an id this layer invented would break that trace silently.
//! [`RulesInputItem::identity`] adds the scope and the persisted source to that id, which is
//! the fact a caller deduplicates and remembers by.
//!
//! # Text is never an identity
//!
//! Two items with the same text are not one item. The same sentence said in two sessions, or
//! said once as a prompt and once as an answer, is independent user input, and collapsing the
//! two would quietly lose one occurrence from both the generation and the record of what was
//! already read. Deduplication therefore compares [`RulesItemIdentity`] only, and nothing in
//! this layer digests, hashes or compares [`RulesInputItem::text`] to decide whether an item
//! is new.
//!
//! # The reason set is closed
//!
//! [`RulesInputRejectionReason`] is the exhaustive answer of the eligibility projection. The
//! per-kind counters in [`RulesInputCounters`] follow it field by field, so a new reason has
//! to be added in both places rather than falling into an "other" bucket.

use openbitfun_core_types::background_delivery::BACKGROUND_DELIVERY_METADATA_KEY;
use serde_json::Value;

/// Upper limits one rules-learning projection and one batch are bounded by.
///
/// The caller supplies all three. Nothing in this module clamps, repairs or widens a bound,
/// and a bound of zero is legal: it admits nothing rather than meaning "unbounded".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RulesLearningBounds {
    /// Maximum number of items one batch may carry.
    pub(crate) max_items: usize,
    /// Maximum sum of [`RulesInputItem::raw_bytes`] one batch may carry.
    pub(crate) max_total_bytes: usize,
    /// Maximum raw UTF-8 byte length of one admitted item.
    pub(crate) max_item_bytes: usize,
}

/// Which half of one user's own text an item holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RulesInputItemKind {
    /// A prompt the user submitted to the assistant.
    HumanPrompt,
    /// A human answer to an assistant question, proven by author attestation.
    HumanAnswer,
}

/// Persisted-source code identity carries for a prompt item.
///
/// The code names the persisted record an item was read from, not what the item is, and it is
/// part of [`RulesItemIdentity`] so a prompt and an answer can never be confused even when
/// their persisted ids are equal. It is one closed constant, never a caller-supplied string.
pub(crate) const RULES_SOURCE_USER_PROMPT: &str = "user_prompt";

/// Persisted-source code identity carries for an attested human answer item.
pub(crate) const RULES_SOURCE_HUMAN_ANSWER: &str = "human_answer";

impl RulesInputItemKind {
    /// Stable machine-readable code for counters, logs and diagnostics.
    pub(crate) fn code(self) -> &'static str {
        match self {
            Self::HumanPrompt => "human_prompt",
            Self::HumanAnswer => "human_answer",
        }
    }

    /// The closed persisted-source code [`RulesInputItem::identity`] carries for this kind.
    ///
    /// This is a different vocabulary from [`Self::code`]: that code names the item kind for
    /// counters and diagnostics, while this one names the persisted record the item was read
    /// from, and only this one is part of an item's identity.
    pub(crate) fn source_code(self) -> &'static str {
        match self {
            Self::HumanPrompt => RULES_SOURCE_USER_PROMPT,
            Self::HumanAnswer => RULES_SOURCE_HUMAN_ANSWER,
        }
    }
}

/// One admitted piece of the user's own text, ready to be batched.
///
/// The item is a projection of one persisted message, not a transcript rendering: `text` is
/// the stored text as it is, and every id is the persisted one. No attachment is expanded,
/// no markup is stripped and no display rewriting is applied.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RulesInputItem {
    /// The stable persisted message id, copied verbatim. Never synthesized.
    pub(crate) item_id: String,
    /// Whether this item is a prompt or an answer.
    pub(crate) kind: RulesInputItemKind,
    /// Workspace the provenanced session belongs to.
    pub(crate) workspace_id: String,
    /// Session the persisted turn belongs to.
    pub(crate) session_id: String,
    /// Persisted turn id, empty for an item that is not a dialog turn.
    pub(crate) turn_id: String,
    /// Persisted turn index, `0` for an item that is not a dialog turn.
    pub(crate) turn_index: usize,
    /// The same stable persisted message id as [`Self::item_id`].
    pub(crate) message_id: String,
    /// Raw UTF-8 byte length of [`Self::text`].
    pub(crate) raw_bytes: usize,
    /// The user's own persisted text, verbatim and whole.
    pub(crate) text: String,
}

impl RulesInputItem {
    /// The identity this item is deduplicated and remembered by.
    ///
    /// Text is not part of it; see [`RulesItemIdentity`] for each component and for why the
    /// revision is `None` for every source this slice admits.
    pub(crate) fn identity(&self) -> RulesItemIdentity {
        RulesItemIdentity {
            workspace_id: self.workspace_id.clone(),
            session_id: self.session_id.clone(),
            source_id: self.kind.source_code().to_string(),
            item_id: self.item_id.clone(),
            item_revision: None,
        }
    }
}

/// The stable identity of one admitted item: what a caller deduplicates and remembers by.
///
/// The five components are the facts a caller persists so a later pass never reads the same
/// input twice:
///
/// - [`Self::workspace_id`] and [`Self::session_id`] are the scope the text was read in, so the
///   same sentence in two Sessions stays two inputs;
/// - [`Self::source_id`] is the closed persisted-source code of the record the item was read
///   from ([`RULES_SOURCE_USER_PROMPT`] or [`RULES_SOURCE_HUMAN_ANSWER`]), never free text;
/// - [`Self::item_id`] is the persisted identifier copied verbatim, exactly as
///   [`RulesInputItem::item_id`] carries it;
/// - [`Self::item_revision`] is described below.
///
/// # Prompts and answers share one id namespace
///
/// A prompt id and an answer id are both persisted identifiers of the same message namespace,
/// so equal ids do not imply one item. [`Self::source_id`] is part of the identity, so a prompt
/// with id `m1` and an answer with id `m1` are two identities and both stay admitted.
///
/// # The revision exists only where an owner exposes one
///
/// [`Self::item_revision`] is `Some(authoritative revision)` only when the underlying record can
/// be edited and its owner exposes a revision for it. Every source admitted in this slice is an
/// immutable persisted record - a submitted user message and a submitted human answer - so
/// [`RulesInputItem::identity`] answers `None`, and a later editable source has to add the
/// owner's revision rather than invent one here. `None` sorts before every revision value, so an
/// unrevised record never hides a revised one behind it.
///
/// Field declaration order is also the ordering order, because the derived `Ord` compares the
/// declared fields in turn: every caller that sorts identities gets the same relative order
/// without supplying a comparator.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct RulesItemIdentity {
    /// Workspace the item was read in.
    pub(crate) workspace_id: String,
    /// Session the item was read in.
    pub(crate) session_id: String,
    /// Closed persisted-source code of the record the item came from.
    pub(crate) source_id: String,
    /// The persisted identifier of that record, copied verbatim.
    pub(crate) item_id: String,
    /// The owner's authoritative revision, present only for an editable record.
    pub(crate) item_revision: Option<String>,
}

/// The session facts a projection is decided under.
///
/// These are observations of an already resolved session, not derived facts: the caller
/// states whether the session's scope is this workspace, what kind of session it is and
/// whether it is a child of another session. This module never derives any of them from a
/// path, a session name or a URI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RulesSessionProvenance {
    /// Workspace the session belongs to.
    pub(crate) workspace_id: String,
    /// The session itself.
    pub(crate) session_id: String,
    /// Whether the session's scope is the workspace a caller asked about.
    pub(crate) session_scope_matches: bool,
    /// What kind of session this is.
    pub(crate) session_kind: openbitfun_core_types::SessionKind,
    /// Whether the session was delegated by another session.
    pub(crate) has_parent_relationship: bool,
}

/// Why one user-role message was not admitted as rules-learning input.
///
/// The set is closed on purpose: the eligibility projection answers with exactly these, and
/// [`super::rules_input::project_turn`] never reports a reason it cannot also name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RulesInputRejectionReason {
    /// The persisted turn is not a user dialog turn.
    NotUserDialog,
    /// The provenanced session is not a top-level standard session.
    SessionNotTopLevel,
    /// The provenanced session belongs to another workspace.
    WorkspaceScopeMismatch,
    /// The message carries no provenance record at all.
    MissingProvenance,
    /// The provenance record is unreadable, is versioned differently, or names a kind this
    /// slice cannot resolve.
    UnknownProvenance,
    /// The provenance record names a submission kind this slice cannot prove.
    UnattestedSubmissionKind,
    /// The message carries a known system-generated marker; the name is the table entry.
    KnownSystemGeneratedMarker(&'static str),
    /// The message carries no stable persisted identifier.
    ///
    /// A rule generated from this input has to trace back to the message that produced it, and
    /// the batch dedups by that identifier first. An item without a persisted id can satisfy
    /// neither, and this layer never mints one, so the row is refused instead.
    MissingStableId,
    /// The persisted text is empty or only whitespace.
    EmptyContent,
    /// The raw text exceeds the per-item bound and the whole item is excluded.
    OverlongItem,
    /// An answer whose human author could not be attested.
    AnswerAuthorUnattested,
}

impl RulesInputRejectionReason {
    /// Stable machine-readable code for counters, logs and diagnostics.
    pub(crate) fn code(self) -> &'static str {
        match self {
            Self::NotUserDialog => "not_user_dialog",
            Self::SessionNotTopLevel => "session_not_top_level",
            Self::WorkspaceScopeMismatch => "workspace_scope_mismatch",
            Self::MissingProvenance => "missing_provenance",
            Self::UnknownProvenance => "unknown_provenance",
            Self::UnattestedSubmissionKind => "unattested_submission_kind",
            Self::KnownSystemGeneratedMarker(_) => "known_system_generated_marker",
            Self::MissingStableId => "missing_stable_id",
            Self::EmptyContent => "empty_content",
            Self::OverlongItem => "overlong_item",
            Self::AnswerAuthorUnattested => "answer_author_unattested",
        }
    }
}

/// One refusal, carrying the persisted message id when the projection had one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RulesInputRejection {
    /// The persisted message id this refusal is about, when the row carried one.
    pub(crate) item_id: Option<String>,
    /// Why the message was refused.
    pub(crate) reason: RulesInputRejectionReason,
}

/// The admission code table: the submission kinds this slice can prove are human input.
///
/// Exactly one kind is admitted today. Only a direct desktop-UI human submission is a direct
/// human act this build can attest, so only that kind may reach the rules generator. Every
/// other kind the provenance owner names is excluded: `desktop_api`, `agent_session`,
/// `scheduled_job`, `remote_relay`, `bot`, `cli` and `sdk_host` submissions, plus every message
/// written before the provenance key existed. No attested fact distinguishes those from a
/// system-generated or assistant-authored message. Do not widen this list without evidence: a
/// kind added here lets that source's text become a rule input.
///
/// # The queued-prompt consequence of this table
///
/// A prompt typed into the desktop Web UI while a turn is already running does not reach the
/// session directly: the Web UI holds it in `hostDialogQueue`, sends it through the
/// `manage_dialog_queue` command, and the host queue submits it to the session later. That host
/// queue accepts work from every transport - the local UI, a remote controller, a peer host, a
/// scripted client - and the queued message carries no original source, so the submission is
/// deliberately recorded without provenance (`agentic/coordination/host_message_queue.rs`, the
/// `without_source_attestation` policy on the queued submission). Such a prompt therefore has no
/// provenance record, and this table never admits it: a queued desktop prompt is permanently
/// unlearnable, no matter how directly a human typed it.
///
/// That loss is deliberate and fail-closed for this slice. The alternative would be to believe a
/// caller-supplied claim about who submitted a queued message, which is exactly the claim a
/// hostile or buggy client can forge, so an unlearnable prompt is the cheaper error than learning
/// from text a bot or a peer wrote. Restoring it needs a fact this slice cannot produce: the
/// queued message (`DialogQueueMessage`) would have to carry a transport-authenticated source,
/// decided by the transport that accepted it and written by the submission owner, so the queue
/// path can record the same provenance a direct submission records. Until that exists, only a
/// prompt submitted while the session is idle is learnable.
pub(crate) const ADMITTED_SUBMISSION_KINDS: &[&str] = &["desktop_ui"];

/// One entry of the known system-generated user-role marker table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct KnownSystemMarker {
    /// The stable name this marker is reported under.
    pub(crate) name: &'static str,
    /// The `user_message.metadata` key the marker lives at.
    pub(crate) key: &'static str,
    /// `Some(value)` when only one exact JSON string is the marker, `None` for presence.
    pub(crate) value: Option<&'static str>,
}

/// `goal_mode` marker key, spelled as its owner's constant spells it.
///
/// The owner constant is `openbitfun_runtime_ports::GOAL_MODE_METADATA_KEY`, which is compiled
/// only with that crate's `agent-api` feature. This module is compiled by
/// `workspace-intelligence-host`, whose feature list is pinned and does not include it, so the
/// constant cannot be imported here without widening a boundary this package may not move. The
/// spelling is kept once and a test pins it to the owner constant in every build that does
/// compile the owner module.
const GOAL_MODE_METADATA_KEY: &str = "goal_mode";

/// `thread_goal` marker key, with the same owner and the same reason as
/// [`GOAL_MODE_METADATA_KEY`].
const THREAD_GOAL_METADATA_KEY: &str = "thread_goal";

/// `kind` value that marks the app-generated `/init` prompt.
///
/// `/init` submits a fixed instruction under an attested desktop-UI policy, so the persisted turn
/// carries the provenance of a direct desktop submission and would otherwise be admitted as human
/// text. The writer owns the spelling as
/// `agentic::coordination::scheduler::INIT_AGENTS_MD_METADATA_KIND`; that module is compiled only
/// with `agent-runtime`, so the value is repeated here and pinned to the writer's constant by a
/// test in every build that compiles both.
const INIT_AGENTS_MD_METADATA_KIND: &str = "init_agents_md";

/// User-role rows the app itself generated, each keyed by its own metadata marker.
///
/// A user-role row is not proof of a human author. Scheduled delivery, goal loops, assistant
/// bootstrap, manual compaction, side questions and the `/init` instruction all persist text
/// under the user role. Each of them leaves one explicit metadata marker, and this table is the
/// only way this module recognises one: an exact key lookup, plus one exact value for each `kind`
/// marker. Message text is never scanned for keywords, prefixes or banner lines, because that
/// both misses a marker spelled differently and refuses a user who merely wrote about one.
///
/// Every entry names a real writer, and each key has exactly one owner:
///
/// - `backgroundDelivery` is written through
///   [`openbitfun_core_types::background_delivery::BACKGROUND_DELIVERY_METADATA_KEY`], so the
///   owner's constant is used here directly;
/// - `goal_mode` and `thread_goal` are the spellings of
///   `openbitfun_runtime_ports::{GOAL_MODE_METADATA_KEY, THREAD_GOAL_METADATA_KEY}`; they are
///   kept as the two constants above for the feature reason documented there;
/// - `assistant_bootstrap` has no owner constant anywhere in the tree: its only writer is the
///   metadata literal in `agentic/coordination/coordinator.rs` (`ensure_assistant_bootstrap`),
///   which passes it to the turn as `extra_user_message_metadata`;
/// - `kind=btw` is written by `agentic/coordination/coordinator.rs`, which sets
///   `user_message_metadata["kind"] = "btw"`;
/// - `kind=manual_compaction` is written by `agentic/coordination/coordinator.rs`
///   (`manual_compaction_metadata`) and can also arrive through a peer dialog, whose
///   `userMessageMetadata` is preserved key by key;
/// - `kind=init_agents_md` is written by
///   `agentic/coordination/scheduler.rs` (`submit_init_agents_md`), which passes it as the
///   user-message metadata of the app-generated `/init` prompt;
/// - `askUserFollowUp` is written by the Web UI ask-user card
///   (`flow_chat/tool-cards/AskUserQuestionCard.tsx`) through the existing
///   `userMessageMetadata` submission option, so the skipped-questionnaire follow-up it
///   composes from the assistant's questions and the human's selections never becomes
///   learning input.
pub(crate) const KNOWN_SYSTEM_GENERATED_MARKERS: &[KnownSystemMarker] = &[
    KnownSystemMarker {
        name: BACKGROUND_DELIVERY_METADATA_KEY,
        key: BACKGROUND_DELIVERY_METADATA_KEY,
        value: None,
    },
    KnownSystemMarker {
        name: GOAL_MODE_METADATA_KEY,
        key: GOAL_MODE_METADATA_KEY,
        value: None,
    },
    KnownSystemMarker {
        name: THREAD_GOAL_METADATA_KEY,
        key: THREAD_GOAL_METADATA_KEY,
        value: None,
    },
    KnownSystemMarker {
        name: "assistant_bootstrap",
        key: "assistant_bootstrap",
        value: None,
    },
    // The ask-user card's skipped-questionnaire follow-up is a user-role row whose text is the
    // assistant's own questions joined with the human's selections. It gets a dedicated
    // presence key instead of a `kind` value, because `kind` already carries the submission
    // kind and is compared by exact value: overwriting it would misreport the row. The writer
    // is the web-ui card (`flow_chat/tool-cards/AskUserQuestionCard.tsx`), which passes it
    // through the existing `userMessageMetadata` option; a row written before that change
    // carries no marker and is not retroactively excluded by this entry.
    KnownSystemMarker {
        name: "askUserFollowUp",
        key: "askUserFollowUp",
        value: None,
    },
    KnownSystemMarker {
        name: "kind=btw",
        key: "kind",
        value: Some("btw"),
    },
    KnownSystemMarker {
        name: "kind=manual_compaction",
        key: "kind",
        value: Some("manual_compaction"),
    },
    KnownSystemMarker {
        name: "kind=init_agents_md",
        key: "kind",
        value: Some(INIT_AGENTS_MD_METADATA_KIND),
    },
];

/// Answers which known system-generated marker the metadata object carries, if any.
///
/// Only the top level of the metadata object is inspected. A marker nested somewhere deeper
/// is not this module's fact to interpret, and a recursive scan would turn any stored string
/// anywhere in the metadata into a rejection switch.
pub(crate) fn known_system_generated_marker(metadata: Option<&Value>) -> Option<&'static str> {
    let metadata = metadata?.as_object()?;
    KNOWN_SYSTEM_GENERATED_MARKERS
        .iter()
        .find(|marker| match marker.value {
            Some(expected) => metadata.get(marker.key).and_then(Value::as_str) == Some(expected),
            None => metadata.contains_key(marker.key),
        })
        .map(|marker| marker.name)
}

/// One bounded batch of admitted items, plus what the batch projection did to them.
///
/// This is the sendable half of one batch projection: what a caller may hand to a generation
/// now. The items it could not take are not lost here - they are
/// [`RulesBatchSelection::deferred`], and an item excluded whole for its own length is
/// [`RulesBatchSelection::overlong_excluded`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RulesPromptBatch {
    /// The admitted items, in batch order.
    pub(crate) items: Vec<RulesInputItem>,
    /// What the batch projection counted on the way in.
    pub(crate) counters: RulesBatchCounters,
}

impl RulesPromptBatch {
    /// Whether the batch carries nothing a caller may send for generation.
    ///
    /// Only [`Self::items`] decides this: a batch with every item deferred is still empty for
    /// generation, while those items stay pending in [`RulesBatchSelection::deferred`].
    pub(crate) fn is_empty(&self) -> bool {
        self.items.is_empty()
    }
}

/// The complete answer of one batch projection: what may be sent, what stays pending and what
/// was refused for good.
///
/// The three states are separate on purpose, and no field double-counts another:
///
/// - [`RulesPromptBatch::items`] is what a caller may send now;
/// - [`Self::deferred`] holds admitted, eligible items that a batch bound could not take. They
///   are still pending, they were not refused, and they are never reported as scanned or as
///   overlong; a caller that wants them later has to persist their identities itself, because
///   this layer remembers nothing between calls;
/// - [`Self::overlong_excluded`] counts items whose own text exceeds the per-item bound. That
///   exclusion is terminal: the same item can never fit any batch, so it is neither deferred
///   nor admitted, and its text is never shortened to make it fit.
///
/// [`RulesBatchCounters::skipped_budget`] is exactly `deferred.len()`, so a caller reading only
/// the counters still learns that something stayed pending.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RulesBatchSelection {
    /// What the batch may send now, in batch order.
    pub(crate) batch: RulesPromptBatch,
    /// Admitted items the batch bound deferred, in batch order.
    pub(crate) deferred: Vec<RulesInputItem>,
    /// Items excluded whole because their own text exceeded the per-item bound.
    pub(crate) overlong_excluded: usize,
}

impl RulesBatchSelection {
    /// Whether the batch may send nothing now.
    pub(crate) fn is_empty(&self) -> bool {
        self.batch.is_empty()
    }
}

/// What one batch projection counted.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct RulesBatchCounters {
    /// Items the batch selected.
    pub(crate) admitted: usize,
    /// Items dropped because an earlier item already carried their identity.
    ///
    /// Identity, never text: two items with equal text and different identities are not
    /// duplicates of one another.
    pub(crate) duplicates: usize,
    /// Admitted items a batch bound deferred, equal to `deferred.len()`.
    pub(crate) skipped_budget: usize,
}

/// What one eligibility projection counted over the rows it scanned.
///
/// Every field is a plain count: no float, no rate, no clock, so two runs over one input
/// agree exactly. `scanned` covers dialog turns only, and `rejected` is the sum of the
/// per-reason fields below it, so `scanned == admitted + rejected` holds for every input.
/// An answer refusal is not an item scan and is counted in `answers_rejected_unattested`
/// instead.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct RulesInputCounters {
    /// Turns the projection looked at.
    pub(crate) scanned: usize,
    /// Items the projection admitted.
    pub(crate) admitted: usize,
    /// Refusals over scanned turns.
    pub(crate) rejected: usize,
    /// Turns whose persisted kind is not a user dialog.
    pub(crate) rejected_not_user_dialog: usize,
    /// Turns of a session that is not a top-level standard session.
    pub(crate) rejected_session_not_top_level: usize,
    /// Turns of a session whose scope is another workspace.
    pub(crate) rejected_workspace_scope_mismatch: usize,
    /// Messages that carried no provenance record.
    pub(crate) rejected_missing_provenance: usize,
    /// Messages whose provenance record could not be read.
    pub(crate) rejected_unknown_provenance: usize,
    /// Messages whose provenance names a submission kind this slice cannot prove.
    pub(crate) rejected_unattested_submission_kind: usize,
    /// Messages that carried a known system-generated marker.
    pub(crate) rejected_known_system_generated_marker: usize,
    /// Messages that carried no stable persisted identifier.
    pub(crate) rejected_missing_stable_id: usize,
    /// Messages whose text was empty or only whitespace.
    pub(crate) rejected_empty_content: usize,
    /// Messages excluded whole for exceeding the per-item bound.
    ///
    /// This is the terminal overlong state of the input layer.
    /// [`Self::overlong_excluded`] reads it under the name the batch projection uses for the
    /// same state.
    pub(crate) rejected_overlong_item: usize,
    /// Answers given to the answer projection that it refused to project.
    pub(crate) answers_rejected_unattested: usize,
}

impl RulesInputCounters {
    /// Items excluded whole because their own text exceeded the per-item bound.
    ///
    /// A reader over [`Self::rejected_overlong_item`], not a second counter: one fact must not
    /// be stored twice, or the two fields could disagree after a partial update. The batch
    /// projection reports the same state as
    /// [`RulesBatchSelection::overlong_excluded`], which is a different layer over a different
    /// input, not another count of these rows.
    pub(crate) fn overlong_excluded(&self) -> usize {
        self.rejected_overlong_item
    }

    /// Counts one refusal in its own bucket and in the scanned-turn total.
    ///
    /// `AnswerAuthorUnattested` is the one reason that is not a turn-level refusal: it is
    /// counted in `answers_rejected_unattested` and leaves `rejected` alone, so the
    /// `scanned == admitted + rejected` invariant stays about dialog turns.
    pub(crate) fn record(&mut self, rejection: &RulesInputRejection) {
        match rejection.reason {
            RulesInputRejectionReason::NotUserDialog => {
                self.rejected += 1;
                self.rejected_not_user_dialog += 1;
            }
            RulesInputRejectionReason::SessionNotTopLevel => {
                self.rejected += 1;
                self.rejected_session_not_top_level += 1;
            }
            RulesInputRejectionReason::WorkspaceScopeMismatch => {
                self.rejected += 1;
                self.rejected_workspace_scope_mismatch += 1;
            }
            RulesInputRejectionReason::MissingProvenance => {
                self.rejected += 1;
                self.rejected_missing_provenance += 1;
            }
            RulesInputRejectionReason::UnknownProvenance => {
                self.rejected += 1;
                self.rejected_unknown_provenance += 1;
            }
            RulesInputRejectionReason::UnattestedSubmissionKind => {
                self.rejected += 1;
                self.rejected_unattested_submission_kind += 1;
            }
            RulesInputRejectionReason::KnownSystemGeneratedMarker(_) => {
                self.rejected += 1;
                self.rejected_known_system_generated_marker += 1;
            }
            RulesInputRejectionReason::MissingStableId => {
                self.rejected += 1;
                self.rejected_missing_stable_id += 1;
            }
            RulesInputRejectionReason::EmptyContent => {
                self.rejected += 1;
                self.rejected_empty_content += 1;
            }
            RulesInputRejectionReason::OverlongItem => {
                self.rejected += 1;
                self.rejected_overlong_item += 1;
            }
            RulesInputRejectionReason::AnswerAuthorUnattested => {
                self.answers_rejected_unattested += 1;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use openbitfun_core_types::user_message_provenance::UserMessageSubmissionKind;
    use serde_json::json;

    /// Blocks the regression where the admitted table silently grows: a second kind here
    /// would let a non-desktop source reach the rules generator with no new evidence.
    #[test]
    fn the_admitted_submission_kind_table_is_exactly_desktop_ui() {
        assert_eq!(ADMITTED_SUBMISSION_KINDS, &["desktop_ui"]);
        let owner_kinds = [
            UserMessageSubmissionKind::DesktopUi,
            UserMessageSubmissionKind::DesktopApi,
            UserMessageSubmissionKind::AgentSession,
            UserMessageSubmissionKind::ScheduledJob,
            UserMessageSubmissionKind::RemoteRelay,
            UserMessageSubmissionKind::Bot,
            UserMessageSubmissionKind::Cli,
            UserMessageSubmissionKind::SdkHost,
        ];
        let mut admitted = Vec::new();
        for kind in owner_kinds {
            if ADMITTED_SUBMISSION_KINDS.contains(&kind.as_str()) {
                admitted.push(kind.as_str());
            }
        }
        assert_eq!(
            admitted,
            vec!["desktop_ui"],
            "the provenance owner names the vocabulary; exactly one of its kinds may enter"
        );
    }

    /// Blocks the regression where a marker is recognised by a different key or by presence
    /// instead of exact value: the table is the only switch, so it must stay exactly the
    /// documented entries, each of which names a real writer.
    #[test]
    fn the_known_marker_table_is_the_documented_exact_set() {
        let names: Vec<&str> = KNOWN_SYSTEM_GENERATED_MARKERS
            .iter()
            .map(|marker| marker.name)
            .collect();
        assert_eq!(
            names,
            vec![
                "backgroundDelivery",
                "goal_mode",
                "thread_goal",
                "assistant_bootstrap",
                "askUserFollowUp",
                "kind=btw",
                "kind=manual_compaction",
                "kind=init_agents_md",
            ]
        );
        let mut unique = names.clone();
        unique.sort_unstable();
        unique.dedup();
        assert_eq!(
            unique.len(),
            names.len(),
            "two entries must not share one reported name"
        );
        let mut keys: Vec<&str> = KNOWN_SYSTEM_GENERATED_MARKERS
            .iter()
            .map(|marker| marker.key)
            .collect();
        keys.sort_unstable();
        keys.dedup();
        assert_eq!(
            keys,
            vec![
                "askUserFollowUp",
                "assistant_bootstrap",
                "backgroundDelivery",
                "goal_mode",
                "kind",
                "thread_goal",
            ],
            "a key that no writer ever sets must not keep a table entry"
        );
    }

    /// Blocks the regression where a marker key is spelled differently from the owner constant
    /// that writes it, which would leave every persisted row of that kind unmatched. The two
    /// goal keys cannot be imported unconditionally here, so this pins the spellings instead.
    #[cfg(feature = "agent-runtime")]
    #[test]
    fn the_goal_marker_keys_match_their_owner_constants() {
        assert_eq!(
            GOAL_MODE_METADATA_KEY,
            openbitfun_runtime_ports::GOAL_MODE_METADATA_KEY
        );
        assert_eq!(
            THREAD_GOAL_METADATA_KEY,
            openbitfun_runtime_ports::THREAD_GOAL_METADATA_KEY
        );
    }

    /// Blocks the regression where the app-generated `/init` prompt is admitted as human learning
    /// input again.
    ///
    /// That turn is submitted under an attested desktop-UI policy and carries a valid provenance
    /// record, so the marker is the only thing that excludes it. A renamed marker on either side,
    /// or a table entry that stops matching the written value, reopens the hole silently.
    #[cfg(feature = "agent-runtime")]
    #[test]
    fn the_init_agents_md_marker_matches_its_writer_constant() {
        assert_eq!(
            INIT_AGENTS_MD_METADATA_KIND,
            crate::agentic::coordination::scheduler::INIT_AGENTS_MD_METADATA_KIND
        );
        assert_eq!(
            KNOWN_SYSTEM_GENERATED_MARKERS
                .iter()
                .find(|marker| marker.name == "kind=init_agents_md"),
            Some(&KnownSystemMarker {
                name: "kind=init_agents_md",
                key: "kind",
                value: Some(INIT_AGENTS_MD_METADATA_KIND),
            })
        );
    }

    /// Blocks the regression where a marker lookup starts matching by value alone or by key
    /// presence for a `kind` marker: only presence for a presence marker and one exact value
    /// for a value marker may match.
    #[test]
    fn the_marker_lookup_matches_presence_or_one_exact_value() {
        assert_eq!(
            known_system_generated_marker(Some(&json!({"backgroundDelivery": null}))),
            Some("backgroundDelivery")
        );
        assert_eq!(
            known_system_generated_marker(Some(&json!({"kind": "btw"}))),
            Some("kind=btw")
        );
        assert_eq!(
            known_system_generated_marker(Some(&json!({"kind": "manual_compaction"}))),
            Some("kind=manual_compaction")
        );
        assert_eq!(
            known_system_generated_marker(Some(&json!({"kind": "init_agents_md"}))),
            Some("kind=init_agents_md")
        );
        assert_eq!(
            known_system_generated_marker(Some(&json!({"kind": "user_note"}))),
            None,
            "the `kind` key is only a marker for its documented values"
        );
        assert_eq!(
            known_system_generated_marker(Some(&json!({"askUserFollowUp": true}))),
            Some("askUserFollowUp")
        );
        assert_eq!(
            known_system_generated_marker(Some(&json!({"askUserFollowUp": false}))),
            Some("askUserFollowUp"),
            "the dedicated key is a presence marker, so any written value marks the row"
        );
        assert_eq!(
            known_system_generated_marker(Some(&json!({"nested": {"goal_mode": true}}))),
            None,
            "a nested marker is not interpreted here"
        );
        assert_eq!(known_system_generated_marker(None), None);
        assert_eq!(known_system_generated_marker(Some(&json!("text"))), None);
    }

    /// Blocks the regression where two reasons share one code and become indistinguishable
    /// in a log or a counter.
    #[test]
    fn every_rejection_reason_has_its_own_stable_code() {
        let reasons = [
            RulesInputRejectionReason::NotUserDialog,
            RulesInputRejectionReason::SessionNotTopLevel,
            RulesInputRejectionReason::WorkspaceScopeMismatch,
            RulesInputRejectionReason::MissingProvenance,
            RulesInputRejectionReason::UnknownProvenance,
            RulesInputRejectionReason::UnattestedSubmissionKind,
            RulesInputRejectionReason::KnownSystemGeneratedMarker("goal_mode"),
            RulesInputRejectionReason::MissingStableId,
            RulesInputRejectionReason::EmptyContent,
            RulesInputRejectionReason::OverlongItem,
            RulesInputRejectionReason::AnswerAuthorUnattested,
        ];
        let mut codes: Vec<&str> = reasons.iter().map(|reason| reason.code()).collect();
        codes.sort_unstable();
        let distinct = codes.len();
        codes.dedup();
        assert_eq!(codes.len(), distinct, "each reason needs its own code");
    }

    /// Blocks the regression where a rejection reason reaches no counter field, which would
    /// let `scanned == admitted + rejected` drift.
    #[test]
    fn the_counters_account_for_every_turn_level_rejection() {
        let mut counters = RulesInputCounters::default();
        for reason in [
            RulesInputRejectionReason::NotUserDialog,
            RulesInputRejectionReason::SessionNotTopLevel,
            RulesInputRejectionReason::WorkspaceScopeMismatch,
            RulesInputRejectionReason::MissingProvenance,
            RulesInputRejectionReason::UnknownProvenance,
            RulesInputRejectionReason::UnattestedSubmissionKind,
            RulesInputRejectionReason::KnownSystemGeneratedMarker("goal_mode"),
            RulesInputRejectionReason::MissingStableId,
            RulesInputRejectionReason::EmptyContent,
            RulesInputRejectionReason::OverlongItem,
        ] {
            counters.record(&RulesInputRejection {
                item_id: Some("message_1".to_string()),
                reason,
            });
        }
        assert_eq!(counters.rejected, 10);
        assert_eq!(counters.rejected_not_user_dialog, 1);
        assert_eq!(counters.rejected_session_not_top_level, 1);
        assert_eq!(counters.rejected_workspace_scope_mismatch, 1);
        assert_eq!(counters.rejected_missing_provenance, 1);
        assert_eq!(counters.rejected_unknown_provenance, 1);
        assert_eq!(counters.rejected_unattested_submission_kind, 1);
        assert_eq!(counters.rejected_known_system_generated_marker, 1);
        assert_eq!(counters.rejected_missing_stable_id, 1);
        assert_eq!(counters.rejected_empty_content, 1);
        assert_eq!(counters.rejected_overlong_item, 1);
        assert_eq!(
            counters.answers_rejected_unattested, 0,
            "a turn-level refusal is not an answer refusal"
        );

        counters.record(&RulesInputRejection {
            item_id: None,
            reason: RulesInputRejectionReason::AnswerAuthorUnattested,
        });
        assert_eq!(counters.answers_rejected_unattested, 1);
        assert_eq!(
            counters.rejected, 10,
            "an answer refusal must not be counted as a scanned turn"
        );
    }

    #[test]
    fn an_item_kind_has_a_stable_code() {
        assert_eq!(RulesInputItemKind::HumanPrompt.code(), "human_prompt");
        assert_eq!(RulesInputItemKind::HumanAnswer.code(), "human_answer");
    }

    fn identity_item(kind: RulesInputItemKind, item_id: &str, text: &str) -> RulesInputItem {
        RulesInputItem {
            item_id: item_id.to_string(),
            kind,
            workspace_id: "workspace_1".to_string(),
            session_id: "session_1".to_string(),
            turn_id: "turn_1".to_string(),
            turn_index: 0,
            message_id: item_id.to_string(),
            raw_bytes: text.len(),
            text: text.to_string(),
        }
    }

    /// Blocks the regression where identical text is treated as one item: identity is the only
    /// dedup fact, so the same sentence in another Session stays a distinct item.
    #[test]
    fn the_identity_is_the_stable_fact_and_never_the_text() {
        let prompt = identity_item(RulesInputItemKind::HumanPrompt, "message_1", "same words");
        let mut other_session = prompt.clone();
        other_session.session_id = "session_2".to_string();

        assert_eq!(prompt.text, other_session.text);
        assert_ne!(
            prompt.identity(),
            other_session.identity(),
            "equal text under another session is another input"
        );

        let identity = prompt.identity();
        assert_eq!(identity.workspace_id, "workspace_1");
        assert_eq!(identity.session_id, "session_1");
        assert_eq!(identity.source_id, RULES_SOURCE_USER_PROMPT);
        assert_eq!(
            identity.item_id, "message_1",
            "the persisted id is copied verbatim"
        );
        assert_eq!(
            identity.item_revision, None,
            "a persisted user message is immutable, so it carries no revision"
        );
    }

    /// Blocks the regression where the two persisted-source codes drift into free text, which
    /// would let one source's items be counted as another's.
    #[test]
    fn the_source_codes_are_the_documented_closed_set() {
        assert_eq!(RULES_SOURCE_USER_PROMPT, "user_prompt");
        assert_eq!(RULES_SOURCE_HUMAN_ANSWER, "human_answer");
        assert_eq!(
            RulesInputItemKind::HumanPrompt.source_code(),
            RULES_SOURCE_USER_PROMPT
        );
        assert_eq!(
            RulesInputItemKind::HumanAnswer.source_code(),
            RULES_SOURCE_HUMAN_ANSWER
        );
    }

    /// Blocks the regression where a prompt and an answer are collapsed because their persisted
    /// ids collide: they share one id namespace, so only the source code keeps them apart.
    #[test]
    fn a_prompt_and_an_answer_sharing_an_item_id_are_distinct_identities() {
        let prompt = identity_item(RulesInputItemKind::HumanPrompt, "message_1", "same words");
        let answer = identity_item(RulesInputItemKind::HumanAnswer, "message_1", "same words");

        assert_eq!(prompt.identity().item_id, answer.identity().item_id);
        assert_eq!(prompt.identity().source_id, "user_prompt");
        assert_eq!(answer.identity().source_id, "human_answer");
        assert_ne!(prompt.identity(), answer.identity());
        assert_eq!(
            answer.identity().item_revision, None,
            "a submitted answer is an immutable record too"
        );
    }

    /// Blocks the regression where identity ordering depends on a caller-supplied comparator or
    /// on insertion order: the derived order is the declared field order, so every caller that
    /// sorts identities gets one answer.
    #[test]
    fn the_identity_order_is_the_declared_field_order() {
        let base = |workspace_id: &str,
                    session_id: &str,
                    source_id: &str,
                    item_id: &str,
                    revision: Option<&str>| RulesItemIdentity {
            workspace_id: workspace_id.to_string(),
            session_id: session_id.to_string(),
            source_id: source_id.to_string(),
            item_id: item_id.to_string(),
            item_revision: revision.map(str::to_string),
        };
        let mut identities = vec![
            base("workspace_b", "session_1", "user_prompt", "m1", None),
            base("workspace_a", "session_2", "user_prompt", "m1", None),
            base("workspace_a", "session_1", "user_prompt", "m2", None),
            base("workspace_a", "session_1", "human_answer", "m1", None),
            base("workspace_a", "session_1", "user_prompt", "m1", Some("2")),
            base("workspace_a", "session_1", "user_prompt", "m1", None),
        ];
        identities.sort();

        let ordered: Vec<(&str, &str, &str, &str, Option<&str>)> = identities
            .iter()
            .map(|identity| {
                (
                    identity.workspace_id.as_str(),
                    identity.session_id.as_str(),
                    identity.source_id.as_str(),
                    identity.item_id.as_str(),
                    identity.item_revision.as_deref(),
                )
            })
            .collect();
        assert_eq!(
            ordered,
            vec![
                ("workspace_a", "session_1", "human_answer", "m1", None),
                ("workspace_a", "session_1", "user_prompt", "m1", None),
                ("workspace_a", "session_1", "user_prompt", "m1", Some("2")),
                ("workspace_a", "session_1", "user_prompt", "m2", None),
                ("workspace_a", "session_2", "user_prompt", "m1", None),
                ("workspace_b", "session_1", "user_prompt", "m1", None),
            ],
            "workspace, session, source, id and revision decide the order, in that order"
        );
    }

    /// Blocks the regression where the contract layer starts performing IO, reading a clock
    /// or exposing a public item: it is a value contract, and every item stays crate-internal.
    #[test]
    fn the_contract_layer_stays_pure_and_crate_internal() {
        let source = include_str!("rules_contract.rs");
        let production = source.split("#[cfg(test)]").next().unwrap();
        for forbidden in [
            "std::fs",
            "tokio::",
            "log::",
            "SystemTime",
            "Instant",
            "rusqlite",
        ] {
            assert!(
                !production.contains(forbidden),
                "the contract layer must not reach {forbidden}"
            );
        }
        for line in production.lines() {
            let trimmed = line.trim_start();
            assert!(
                !trimmed.starts_with("pub "),
                "every item stays crate-internal: {trimmed}"
            );
        }
    }
}
