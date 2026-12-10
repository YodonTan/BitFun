//! Read-only Session directory snapshot source for workspace intelligence.
//!
//! # P1 source slice: WP1.5-b first slice
//!
//! This module is the first real source of WP1.5 and it is a pure reader. It takes an
//! already resolved Session storage root and produces one deterministic snapshot marker over
//! the bytes it read: the index's session set, the valid and invalid counts, and a
//! per-session digest of the raw `metadata.json` bytes plus the `turn-catalog.json` revision.
//!
//! # What this slice deliberately does not deliver
//!
//! - no write of any kind: no file, no directory, no lock and no cursor. It never calls the
//!   owner's index snapshot read, because that path takes an exclusive `.index.lock` and
//!   rebuilds a missing or unparseable index by writing `index.json`. This module reads
//!   `index.json`, every `metadata.json` and every `turn-catalog.json` itself, with lock-free
//!   read-only calls;
//! - no persistence and no decision: it produces an observation and, when that observation is
//!   complete, an [`OfferedStep`] for `cursor::decide_step`. Recording the marker and calling
//!   the decision belong to the next slice;
//! - no repair: a missing, unreadable or self-inconsistent `index.json` is never rebuilt here.
//!   The Sessions it cannot attribute are reported as invalid instead, which is what an
//!   operator already sees today when that file is damaged. A later capability may offer an
//!   explicit repair; this slice does not;
//! - no workspace-root derivation: the caller passes the Session storage root explicitly.
//!   Deriving it from a workspace root would go through `PathManager::project_runtime_root`,
//!   which migrates legacy project runtime state and is not supported for remote or assistant
//!   workspaces. The real assembly (workspace id to Session root) belongs to the host wiring
//!   slice, which is also where the caller's root comes from: the rules pass reads its interval
//!   through [`SessionIntervalRead`] and the standby rules stage reads its scope facts through
//!   [`read_session_scope_facts`], so this module is reached from the product today;
//! - no public API (`pub(crate)`), no feature of its own and no product behavior. The module is
//!   gated on `workspace-intelligence-host` only because the Session storage layout and the
//!   metadata types it reads belong to the `local-storage` capability that host feature
//!   already selects.
//!
//! # What the marker is, and what it is not
//!
//! - The marker is a deterministic function of the bytes this observation read. Two
//!   observations of one directory agree, and the enumeration order does not matter, because
//!   the digest is built over sorted lines.
//! - It is not an atomic snapshot across Sessions: a concurrent writer can leave a byte
//!   combination that never existed on disk as a whole. Equal markers therefore mean "the same
//!   bytes were read", not "the tree was consistent at one instant".
//! - It cannot see an ABA sequence: a value that changes and changes back produces the same
//!   marker as the untouched tree.
//! - The index is only the set authority. Its `updatedAt`, `schemaVersion` and file bytes are
//!   deliberately excluded, so a rewrite that keeps the same session set does not move the
//!   marker. `metadata.json` is hashed by content, which is what detects a same-length
//!   replacement that a file revision would miss.
//! - An observation that hit a documented bound is marked `incomplete` and its marker is only
//!   a bounded prefix digest. [`offered_step`] returns `None` for it: a truncated digest can
//!   coincide with a complete one, which would let a caller answer "duplicate" for a tree it
//!   never fully read.
//!
//! # Session sets on the two paths
//!
//! - A usable index is the session-set authority: its `sessions[]` entries are inspected, and
//!   no additional filtering is applied here because the owner only indexes Sessions it shows
//!   to the user.
//! - A missing, unreadable or inconsistent index falls back to enumerating the entries of the
//!   Session root. Every entry counts, without filtering hidden or subagent directories, and
//!   every one of them is invalid for this observation with reason `index_unavailable` unless a
//!   more specific entry-level reason applies. Counting everything is deliberate: in this state
//!   the adapter cannot tell which entries are Sessions.
//!
//! The scope of that fallback is the entry set, and only the entry set. In this state only entry
//! names, entry kinds and entry-level reasons reach the marker: no `metadata.json` and no
//! `turn-catalog.json` is read, because the adapter cannot attribute a directory to a Session.
//! A content-only change inside an existing Session directory therefore does not move the marker
//! while the index is unusable. That is the accepted trade-off of this slice: reading content it
//! cannot attribute would turn one damaged `index.json` into a partial read of arbitrary
//! directories. The weaker guarantee is bounded and explicit: an added, removed or renamed entry
//! always moves the marker, and a content-only change is caught by the reconcile that follows the
//! index becoming usable again.
//!
//! A single invalid Session never fails the observation; only an absent, non-directory or
//! unreadable Session root is a typed [`SourceReadError`]. An entry that is neither a directory
//! nor a link is `entry_not_directory`; only a real symlink, junction or reparse point is
//! `linked_entry`. Neither kind is ever followed.
//!
//! # The cheap root fingerprint
//!
//! [`sessions_root_fingerprint`] is the one read in this module that touches no file content: it
//! stats the root, the root's entry type and `index.json`, so a caller can answer "did this root
//! move" without paying the linear cost of [`observe_sessions_snapshot`]. It is only an input to
//! that decision. It is not a marker, it is never persisted and it never replaces an observation:
//! a caller that skips the full read because of it must treat the pass exactly as it treats a
//! repeated observation, and it must still observe in full whenever the cheap value could be
//! stale. Bounding that staleness belongs to the caller, because this module has no clock. Two
//! blind spots are stated here because they are properties of the inputs: an in-place rewrite of
//! an existing Session's `metadata.json` or `turn-catalog.json`, and a write made by another
//! process, are both invisible to a `stat` of the root and of the index.
//!
//! # Reading one Session interval, in stored order
//!
//! [`read_session_interval`] is the read a rules pass performs for one Session. It answers the
//! interval between two cursors - the position after the settled cursor, up to and including the
//! frozen upper bound - in the order the turn files are stored in: ascending turn position. The
//! order is never a timestamp and never a "latest N" tail, and no window of this module bounds how
//! much of a Session is reachable: a long Session is read interval by interval, so its older
//! instructions stay learnable and a bounded batch is bounded by the interval, not by the history.
//!
//! **The turn files are the authority for which turns exist.** `turn-catalog.json` is a derived
//! cache: the owner deletes it and rebuilds it, and a rebuild can leave it empty, partial or stale,
//! so it is used only as an accelerator that names each turn's id when its positions are exactly the
//! ones on disk. Everything else about the interval comes from `turns/turn-<digits>.json` itself.
//!
//! Five things stop the walk, and each of them is a distinct answer:
//!
//! - the upper bound was covered;
//! - a position inside the interval has no turn file: the read stops in front of it and names that
//!   position in [`SessionIntervalRead::gap`], so a hole is never jumped;
//! - the first stored turn whose record cannot be read, decoded or attributed to this Session: it
//!   is named in [`SessionIntervalRead::unreadable`] and the walk stops there, because nothing
//!   after a position this read could not prove may be returned as if it had been read;
//! - the caller's learning budget cannot take the next item the eligibility projection admits: the
//!   read stops, reports [`SessionIntervalRead::deferred`], and the caller must not treat the
//!   missing tail as a hole;
//! - this read's own IO ceiling ([`SessionIntervalBounds::max_raw_turns`]) is reached: the read
//!   stops, reports [`SessionIntervalRead::raw_limit_reached`], and the caller must not settle the
//!   part it got either.
//!
//! The learning budget is charged by [`project_turn`], the same decision the page makes, so a turn
//! the page would refuse never consumes a slot here. The IO ceiling is the one bound that is not
//! about learning material: it only stops a read from decoding a Session of refused turns without
//! end, and reaching it is an explicit deferral rather than a silent stop.
//!
//! A staged revert still hides turns: positions at or after the marker's boundary are not read at
//! all, so a redo-only turn is never learned. A Session this read cannot attribute - a linked
//! entry, an absent or mismatched `metadata.json`, a turn catalog that is present but unreadable or
//! names another Session, a revert marker this build cannot read, or provenance facts that belong to
//! another Session - is refused whole as [`SourceReadError::SessionUnattributable`] instead of being
//! guessed at. An attributable Session whose own `turns` storage cannot be enumerated is
//! [`SourceReadError::SessionSourceInconsistent`], which is a named fault rather than an empty
//! Session. The read is pure: it writes nothing, creates nothing, repairs nothing and keeps no state
//! of its own.
//!
//! # Calling
//!
//! Every read here is synchronous, bounded and lock-free. A future asynchronous host caller must
//! run one observation on a blocking thread, for example through `spawn_blocking`, instead of
//! awaiting it on a runtime worker.

use std::path::Path;
use std::time::SystemTime;

use openbitfun_services_core::session::types::{
    DialogTurnData, SessionTurnCatalog, SessionTurnCatalogEntry, StoredSessionMetadataFile,
};
use openbitfun_services_core::session::SessionStorageLayout;
use openbitfun_services_core::workspace_intelligence_rules_sidecar::{
    RulesCursorPoint, RulesItemIdentity,
};
use sha2::{Digest, Sha256};

use super::cursor::{OfferedStep, ReplayCapability, ResumeEvidence, SourceMarker};
use super::rules_contract::{RulesLearningBounds, RulesSessionProvenance};
use super::rules_input::project_turn;

/// Largest number of Session entries one observation considers.
///
/// The bound keeps one observation's work and diagnostic footprint finite. An index or a
/// directory that holds more entries is reported as an incomplete observation rather than being
/// silently truncated into a usable marker.
pub(crate) const MAX_SESSIONS: usize = 10_000;

/// Stable code of a Session whose own turn storage cannot be enumerated.
///
/// A `turns` entry that is a link, is not a directory, or cannot be read is a fault of the
/// Session's own storage: the pass reports it per Session instead of reading the Session as one
/// that stores no turn, because a broken turn set may be hiding turns it must not silently drop.
pub(crate) const SESSION_SOURCE_INCONSISTENT_CODE: &str = "session_source_inconsistent";

/// Turn positions one Session's `turns` directory may hold before this read refuses the Session.
///
/// The enumeration is one `read_dir` over names, then a read per position, so an unbounded directory
/// would let one Session decide how much work a pass does. Exceeding this is
/// [`SourceReadError::SessionSourceInconsistent`] - loud and per Session - rather than a truncated
/// walk that would look like a complete one.
///
/// It is deliberately far above any real Session (the learning batch, the interval and the pass all
/// bound themselves far below it) and its only job is to keep the enumeration finite.
pub(crate) const MAX_STORED_TURNS: usize = 100_000;

/// Largest single file one observation reads, in bytes.
///
/// Session metadata is a small document; a file above this bound is reported as an incomplete
/// observation instead of being read into memory or hashed partially.
pub(crate) const MAX_FILE_BYTES: u64 = 8 * 1024 * 1024;

/// Longest catalog revision accepted into a per-session digest.
const MAX_CATALOG_REVISION_CHARS: usize = 256;

/// Version prefix of the marker shape. A later shape change must change it.
const MARKER_PREFIX: &str = "s1";

/// Set authority the observation was built from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SessionIndexState {
    /// The Session storage root does not exist, which is a legitimate empty observation.
    RootAbsent,
    /// `index.json` was readable and consistent, so its session set was used.
    Usable,
    /// The root exists but `index.json` does not.
    IndexMissing,
    /// `index.json` is not readable, not JSON, or not the index shape this module reads.
    IndexUnreadable,
    /// `index.json` lists fewer metadata files than sessions, so it cannot be trusted.
    IndexInconsistent,
}

impl SessionIndexState {
    /// Stable machine-readable code for logs and diagnostics.
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::RootAbsent => "root_absent",
            Self::Usable => "usable",
            Self::IndexMissing => "index_missing",
            Self::IndexUnreadable => "index_unreadable",
            Self::IndexInconsistent => "index_inconsistent",
        }
    }
}

/// Why an observation is not a complete view of the Session directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum IncompleteReason {
    /// More Session entries exist than [`MAX_SESSIONS`] allows one observation to consider.
    SessionLimitExceeded,
    /// At least one file is larger than [`MAX_FILE_BYTES`].
    FileLimitExceeded,
}

impl IncompleteReason {
    /// Stable machine-readable code for logs and diagnostics.
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::SessionLimitExceeded => "session_limit_exceeded",
            Self::FileLimitExceeded => "file_limit_exceeded",
        }
    }
}

/// Why one Session entry is not a valid source contribution.
///
/// The codes are stable and carry no path, no session identifier and no user content.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InvalidSessionReason {
    /// The entry is a link: a symlink, a Windows junction or another reparse point. The link is
    /// never followed, so no file behind it is read.
    LinkedEntry,
    /// The entry is neither a directory nor a link, so it cannot be a Session directory. A plain
    /// file in the Session root, such as `index.json` or an SQLite sidecar, is reported this way
    /// instead of being called a link.
    EntryNotDirectory,
    /// The name is not a usable session identifier.
    SessionIdInvalid,
    /// No usable index exists, so Session entries cannot be attributed.
    IndexUnavailable,
    /// `metadata.json` is absent.
    MetadataMissing,
    /// `metadata.json` is itself a link.
    MetadataLinked,
    /// `metadata.json` exists but could not be read inside the documented bound.
    MetadataUnreadable,
    /// `metadata.json` is not a Session metadata document.
    MetadataInvalid,
    /// `metadata.json` names a different session than the entry it was read from.
    SessionIdMismatch,
}

impl InvalidSessionReason {
    /// Stable machine-readable code for logs and diagnostics.
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::LinkedEntry => "linked_entry",
            Self::EntryNotDirectory => "entry_not_directory",
            Self::SessionIdInvalid => "session_id_invalid",
            Self::IndexUnavailable => "index_unavailable",
            Self::MetadataMissing => "metadata_missing",
            Self::MetadataLinked => "metadata_linked",
            Self::MetadataUnreadable => "metadata_unreadable",
            Self::MetadataInvalid => "metadata_invalid",
            Self::SessionIdMismatch => "session_id_mismatch",
        }
    }
}

/// One deterministic read of one Session storage root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SessionSnapshotObservation {
    marker: SourceMarker,
    index_state: SessionIndexState,
    sessions: usize,
    invalid_reasons: Vec<InvalidSessionReason>,
    incomplete: Option<IncompleteReason>,
}

impl SessionSnapshotObservation {
    /// Marker over the bytes this observation read.
    pub(crate) fn marker(&self) -> &SourceMarker {
        &self.marker
    }

    /// Which set authority the observation was built from.
    pub(crate) fn index_state(&self) -> SessionIndexState {
        self.index_state
    }

    /// Number of valid Sessions this observation read.
    pub(crate) fn sessions(&self) -> usize {
        self.sessions
    }

    /// Number of entries that were counted but are not valid source contributions.
    pub(crate) fn invalid_sessions(&self) -> usize {
        self.invalid_reasons.len()
    }

    /// One stable reason per invalid entry, ordered by entry key.
    ///
    /// The reasons travel without the entry keys, so a caller can log or count them without
    /// echoing a Session identifier.
    pub(crate) fn invalid_reasons(&self) -> &[InvalidSessionReason] {
        &self.invalid_reasons
    }

    /// Why this observation is not a complete view, when a bound was reached.
    pub(crate) fn incomplete(&self) -> Option<IncompleteReason> {
        self.incomplete
    }

    /// Stable code of this source kind.
    pub(crate) fn code(&self) -> &'static str {
        "session_snapshot"
    }
}

/// Why a Session root could not be observed at all.
///
/// A single invalid Session entry is never one of these in an observation, and neither is an
/// unreadable turn: only the root itself or the one Session a caller named can fail this way.
/// No variant carries a path or any user content.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SourceReadError {
    /// The root exists but is not a directory this module may enumerate: a plain file, a
    /// symlink, a junction or a reparse point.
    RootNotDirectory,
    /// The root exists and is a directory, but it could not be enumerated.
    RootUnreadable,
    /// The one Session a caller named could not be attributed to a readable Session directory:
    /// its entry is a link, its `metadata.json` is absent, unreadable or names another session, its
    /// `turn-catalog.json` is present but unreadable or names another session, or its staged-revert
    /// marker is one this build cannot read. An **absent** catalog is not one of these: the product
    /// treats that document as a derived cache and deletes it, so the turn files decide instead.
    ///
    /// No turn of that Session may be read, and the caller must not read it as an empty Session:
    /// the reason is deliberately one code, because the caller's answer - refuse this Session and
    /// report it - is the same for every one of them, while the per-entry reasons stay with the
    /// listing [`read_session_scope_facts`] performs.
    SessionUnattributable,
    /// The one Session a caller named is attributable, but its own turn storage cannot be
    /// enumerated: `turns` is a link, is not a directory, or cannot be read.
    ///
    /// This is deliberately not [`Self::SessionUnattributable`] and deliberately not an empty
    /// read: the Session may hold turns this build must not silently drop, so the caller names the
    /// fault instead of treating the Session as one that stores no turn.
    SessionSourceInconsistent,
}

impl SourceReadError {
    /// Stable machine-readable code for logs and diagnostics.
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::RootNotDirectory => "root_not_directory",
            Self::RootUnreadable => "root_unreadable",
            Self::SessionUnattributable => "session_unattributable",
            Self::SessionSourceInconsistent => SESSION_SOURCE_INCONSISTENT_CODE,
        }
    }
}

/// Observes one Session storage root without writing anything.
///
/// The caller passes the resolved Session storage root; this module never derives it from a
/// workspace root. The returned marker is deterministic for the bytes that were read.
pub(crate) fn observe_sessions_snapshot(
    sessions_root: &Path,
) -> Result<SessionSnapshotObservation, SourceReadError> {
    observe_with_limits(sessions_root, MAX_SESSIONS, MAX_FILE_BYTES)
}

/// Cheap identity of one Session root, built from `stat` results only.
///
/// This is the value a caller compares before it decides whether to read the root in full. It
/// never reads a file: it stats the root, the root's own entry type and `index.json`, which is
/// what turns a per-pass cost that is linear in the Session count into a constant one for a root
/// that did not move.
///
/// # What it can see
///
/// - A direct child added, removed or renamed under the root moves the root directory's own
///   modified time, so a created or deleted Session directory is visible here.
/// - A rewritten or replaced `index.json` moves its length or its modified time, so a changed
///   session set is visible here.
///
/// # What it cannot see
///
/// - An in-place rewrite of an existing Session's `metadata.json` or `turn-catalog.json` that
///   leaves the root directory and the index alone. Reading those files is exactly the cost this
///   value avoids, so a caller must re-read the root after a bounded interval instead of trusting
///   this value forever.
/// - Which process wrote the root: a second process's write is bounded by the same interval, not
///   by this value.
///
/// # It is never a substitute for the observation
///
/// [`RootFingerprint::NotShortCircuitable`] means "the cheap path must not answer for this root".
/// It covers a root that is a file, a symlink, a junction or another reparse point, a root whose
/// entry type or times could not be read, and a root whose `index.json` could not be stat'ed. The
/// caller runs the full observation in that case, so a typed [`SourceReadError`] and the degraded
/// index states stay the only report of those states.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RootFingerprint {
    /// The Session root does not exist.
    RootAbsent,
    /// The root exists in a shape only the full observation may report.
    NotShortCircuitable,
    /// The root is a real directory.
    Directory {
        /// Modified time of the root directory, the signal for an added or removed entry.
        root_modified: SystemTime,
        /// Cheap identity of `index.json`.
        index: IndexFingerprint,
    },
}

/// Cheap identity of the `index.json` of one Session root, again from `stat` results only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum IndexFingerprint {
    /// `index.json` does not exist.
    Missing,
    /// `index.json` exists: the length and modified time of the entry as they were read.
    Stamped {
        /// Length in bytes.
        len: u64,
        /// Modified time of the entry.
        modified: SystemTime,
    },
}

/// Observes the cheap identity of one Session root without reading a single byte of content.
///
/// Every failure is conservative: a `stat` that fails for any reason other than "the entry does
/// not exist", and a modified time the platform does not report, answer
/// [`RootFingerprint::NotShortCircuitable`], so the caller observes the root in full instead of
/// treating an unknown root as an unchanged one. The function writes nothing and follows no link.
pub(crate) fn sessions_root_fingerprint(sessions_root: &Path) -> RootFingerprint {
    #[cfg(test)]
    observation_counts::record_fingerprint(sessions_root);

    let root = match std::fs::symlink_metadata(sessions_root) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return RootFingerprint::RootAbsent
        }
        Err(_) => return RootFingerprint::NotShortCircuitable,
    };
    // A file, a link, a junction or a reparse point at the root is the full observation's
    // `RootNotDirectory` to report, so this cheap read must not answer for it.
    if !root.is_dir() || entry_is_linked(&root) {
        return RootFingerprint::NotShortCircuitable;
    }
    let layout = SessionStorageLayout::new(sessions_root);
    let index = match std::fs::symlink_metadata(layout.index_path()) {
        Ok(metadata) => match metadata.modified() {
            Ok(modified) => IndexFingerprint::Stamped {
                len: metadata.len(),
                modified,
            },
            Err(_) => return RootFingerprint::NotShortCircuitable,
        },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => IndexFingerprint::Missing,
        // The root is a directory, so a failing child stat is a transient refusal rather than a
        // state this value may call unchanged.
        Err(_) => return RootFingerprint::NotShortCircuitable,
    };
    match root.modified() {
        Ok(root_modified) => RootFingerprint::Directory { root_modified, index },
        Err(_) => RootFingerprint::NotShortCircuitable,
    }
}

/// The step this observation offers to the cursor contract, or `None` when it is incomplete.
///
/// A complete observation always declares [`ReplayCapability::SnapshotOnly`]: a Session
/// directory is reconciled by comparing snapshots, and the module never has a resumable
/// position of its own. An incomplete observation offers nothing, because a bounded prefix
/// digest could coincide with a complete one and be mistaken for a duplicate.
pub(crate) fn offered_step(
    observation: &SessionSnapshotObservation,
) -> Option<OfferedStep<'_>> {
    if observation.incomplete.is_some() {
        return None;
    }
    Some(OfferedStep {
        capability: ReplayCapability::SnapshotOnly,
        marker: Some(&observation.marker),
        evidence: ResumeEvidence::NotProvided,
    })
}

/// One entry the observation will inspect.
struct Candidate {
    key: String,
    /// The name is valid UTF-8, so it can be a session identifier at all.
    utf8: bool,
    /// The entry came from a usable index rather than from a directory enumeration.
    indexed: bool,
}

/// What one Session entry contributed to the digest.
struct SessionInspection {
    /// Digest field of the metadata document: `hash:<hex>`, `absent`, `linked`, `oversize`,
    /// `unreadable`, or `unread` when the entry was never read.
    metadata_field: String,
    /// Digest field of the turn catalog: `rev:<hex>`, `absent`, `unusable`, or `unread`.
    catalog_field: String,
    /// Why the entry is not a valid contribution, when it is not.
    reason: Option<InvalidSessionReason>,
}

impl SessionInspection {
    /// An entry this observation did not read at all.
    fn unread(reason: InvalidSessionReason) -> Self {
        Self {
            metadata_field: "unread".to_owned(),
            catalog_field: "unread".to_owned(),
            reason: Some(reason),
        }
    }

    /// One digest line: the entry key only appears as its hash.
    fn digest_line(&self, key: &str) -> String {
        let validity = match self.reason {
            None => "valid".to_owned(),
            Some(reason) => format!("invalid:{}", reason.as_str()),
        };
        format!(
            "{}|{}|{}|{}",
            hex_digest(key.as_bytes()),
            validity,
            self.metadata_field,
            self.catalog_field
        )
    }
}

/// One read result, bounded before and after the read itself.
enum FileRead {
    Bytes(Vec<u8>),
    Absent,
    Linked,
    TooLarge,
    Unreadable,
}

fn observe_with_limits(
    sessions_root: &Path,
    max_sessions: usize,
    max_file_bytes: u64,
) -> Result<SessionSnapshotObservation, SourceReadError> {
    #[cfg(test)]
    observation_counts::record_full(sessions_root);

    let root_metadata = match std::fs::symlink_metadata(sessions_root) {
        Ok(metadata) => metadata,
        // A Session root that was never created is a legitimate empty observation: no
        // directory is created here, and the marker still names the state.
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(build_observation(
                SessionIndexState::RootAbsent,
                0,
                Vec::new(),
                &[],
                None,
            ))
        }
        Err(_) => return Err(SourceReadError::RootUnreadable),
    };
    if !root_metadata.is_dir() || entry_is_linked(&root_metadata) {
        return Err(SourceReadError::RootNotDirectory);
    }

    let layout = SessionStorageLayout::new(sessions_root);
    let mut incomplete = None;
    let (index_state, indexed_keys) = read_index(&layout, max_file_bytes, &mut incomplete);

    let mut candidates: Vec<Candidate> = match indexed_keys {
        Some(keys) => keys
            .into_iter()
            .map(|key| Candidate {
                key,
                utf8: true,
                indexed: true,
            })
            .collect(),
        None => enumerate_entries(sessions_root)?,
    };
    candidates.sort_by(|left, right| left.key.cmp(&right.key));
    if candidates.len() > max_sessions {
        // The first bound reached is the one reported; trimming keeps the digest bounded.
        incomplete.get_or_insert(IncompleteReason::SessionLimitExceeded);
        candidates.truncate(max_sessions);
    }

    let mut sessions = 0usize;
    let mut invalid_reasons = Vec::new();
    let mut lines = Vec::with_capacity(candidates.len());
    for candidate in &candidates {
        let inspection = if candidate.indexed {
            inspect_indexed_entry(&layout, &candidate.key, max_file_bytes, &mut incomplete)
        } else {
            inspect_unlisted_entry(sessions_root, candidate)
        };
        match inspection.reason {
            None => sessions += 1,
            Some(reason) => invalid_reasons.push(reason),
        }
        lines.push(inspection.digest_line(&candidate.key));
    }
    lines.sort();

    Ok(build_observation(
        index_state,
        sessions,
        invalid_reasons,
        &lines,
        incomplete,
    ))
}

/// Builds the observation and its marker from the digested lines.
///
/// The marker names the set authority, both counts and the digest of the sorted lines, so two
/// observations agree exactly when they read the same bytes for the same entries.
fn build_observation(
    index_state: SessionIndexState,
    sessions: usize,
    invalid_reasons: Vec<InvalidSessionReason>,
    lines: &[String],
    incomplete: Option<IncompleteReason>,
) -> SessionSnapshotObservation {
    let digest = hex_digest(lines.join("\n").as_bytes());
    let marker = format!(
        "{MARKER_PREFIX}-{}-{sessions}-{}-{digest}",
        index_state.as_str(),
        invalid_reasons.len()
    );
    SessionSnapshotObservation {
        marker: SourceMarker::parse(&marker)
            .expect("the marker shape is fixed by this module and within the marker bound"),
        index_state,
        sessions,
        invalid_reasons,
        incomplete,
    }
}

/// Reads the index document read-only and returns the session set it names.
fn read_index(
    layout: &SessionStorageLayout,
    max_file_bytes: u64,
    incomplete: &mut Option<IncompleteReason>,
) -> (SessionIndexState, Option<Vec<String>>) {
    let bytes = match read_capped(&layout.index_path(), max_file_bytes) {
        FileRead::Absent => return (SessionIndexState::IndexMissing, None),
        FileRead::Bytes(bytes) => bytes,
        FileRead::TooLarge => {
            incomplete.get_or_insert(IncompleteReason::FileLimitExceeded);
            return (SessionIndexState::IndexUnreadable, None);
        }
        FileRead::Linked | FileRead::Unreadable => {
            return (SessionIndexState::IndexUnreadable, None)
        }
    };
    let document: serde_json::Value = match serde_json::from_slice(&bytes) {
        Ok(document) => document,
        Err(_) => return (SessionIndexState::IndexUnreadable, None),
    };
    let Some(object) = document.as_object() else {
        return (SessionIndexState::IndexUnreadable, None);
    };
    let Some(sessions) = object.get("sessions").and_then(|value| value.as_array()) else {
        return (SessionIndexState::IndexUnreadable, None);
    };
    let mut keys = Vec::with_capacity(sessions.len());
    for entry in sessions {
        let Some(entry) = entry.as_object() else {
            return (SessionIndexState::IndexUnreadable, None);
        };
        // The owner type accepts both spellings, so the set authority read does too.
        let Some(identifier) = entry
            .get("sessionId")
            .or_else(|| entry.get("session_id"))
            .and_then(|value| value.as_str())
        else {
            return (SessionIndexState::IndexUnreadable, None);
        };
        keys.push(identifier.to_owned());
    }
    // The owner's own completeness rule: fewer metadata files than sessions means the index
    // cannot be trusted as a set authority.
    let metadata_file_count = object
        .get("metadataFileCount")
        .or_else(|| object.get("metadata_file_count"))
        .and_then(|value| value.as_u64())
        .unwrap_or(0);
    if metadata_file_count < keys.len() as u64 {
        return (SessionIndexState::IndexInconsistent, None);
    }
    (SessionIndexState::Usable, Some(keys))
}

/// Enumerates every entry of the Session root without following any of them.
fn enumerate_entries(sessions_root: &Path) -> Result<Vec<Candidate>, SourceReadError> {
    let entries = match std::fs::read_dir(sessions_root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(_) => return Err(SourceReadError::RootUnreadable),
    };
    let mut candidates = Vec::new();
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(_) => return Err(SourceReadError::RootUnreadable),
        };
        let name = entry.file_name();
        candidates.push(Candidate {
            key: name.to_string_lossy().into_owned(),
            utf8: name.to_str().is_some(),
            indexed: false,
        });
    }
    Ok(candidates)
}

/// Inspects one Session the index named.
fn inspect_indexed_entry(
    layout: &SessionStorageLayout,
    key: &str,
    max_file_bytes: u64,
    incomplete: &mut Option<IncompleteReason>,
) -> SessionInspection {
    if openbitfun_core_types::validate_session_id(key).is_err() {
        return SessionInspection::unread(InvalidSessionReason::SessionIdInvalid);
    }
    match std::fs::symlink_metadata(layout.session_dir(key)) {
        Ok(metadata) if entry_is_linked(&metadata) => {
            return SessionInspection::unread(InvalidSessionReason::LinkedEntry)
        }
        Ok(metadata) if !metadata.is_dir() => {
            return SessionInspection::unread(InvalidSessionReason::EntryNotDirectory)
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return SessionInspection::unread(InvalidSessionReason::MetadataMissing)
        }
        Err(_) => return SessionInspection::unread(InvalidSessionReason::MetadataUnreadable),
    }
    let (metadata_field, reason) = inspect_metadata(layout, key, max_file_bytes, incomplete);
    let catalog_field = inspect_catalog(layout, key, max_file_bytes, incomplete);
    SessionInspection {
        metadata_field,
        catalog_field,
        reason,
    }
}

/// Inspects one entry of the unindexed enumeration.
fn inspect_unlisted_entry(sessions_root: &Path, candidate: &Candidate) -> SessionInspection {
    if !candidate.utf8 {
        return SessionInspection::unread(InvalidSessionReason::SessionIdInvalid);
    }
    let reason = match std::fs::symlink_metadata(sessions_root.join(&candidate.key)) {
        // Only a real link is a link: a junction, a symlink or another reparse point.
        Ok(metadata) if entry_is_linked(&metadata) => InvalidSessionReason::LinkedEntry,
        Ok(metadata) if !metadata.is_dir() => InvalidSessionReason::EntryNotDirectory,
        Ok(_) if openbitfun_core_types::validate_session_id(&candidate.key).is_err() => {
            InvalidSessionReason::SessionIdInvalid
        }
        // A directory that looks like a Session is still not attributable without an index.
        Ok(_) | Err(_) => InvalidSessionReason::IndexUnavailable,
    };
    SessionInspection::unread(reason)
}

/// Reads one `metadata.json` and decides whether the entry is a valid contribution.
fn inspect_metadata(
    layout: &SessionStorageLayout,
    key: &str,
    max_file_bytes: u64,
    incomplete: &mut Option<IncompleteReason>,
) -> (String, Option<InvalidSessionReason>) {
    match read_capped(&layout.metadata_path(key), max_file_bytes) {
        FileRead::Absent => (
            "absent".to_owned(),
            Some(InvalidSessionReason::MetadataMissing),
        ),
        FileRead::Linked => (
            "linked".to_owned(),
            Some(InvalidSessionReason::MetadataLinked),
        ),
        FileRead::TooLarge => {
            incomplete.get_or_insert(IncompleteReason::FileLimitExceeded);
            (
                "oversize".to_owned(),
                Some(InvalidSessionReason::MetadataUnreadable),
            )
        }
        FileRead::Unreadable => (
            "unreadable".to_owned(),
            Some(InvalidSessionReason::MetadataUnreadable),
        ),
        FileRead::Bytes(bytes) => {
            // The raw bytes are hashed before the document is judged, so an invalid or
            // mismatched document still moves the marker when its bytes move.
            let field = format!("hash:{}", hex_digest(&bytes));
            let stored: StoredSessionMetadataFile = match serde_json::from_slice(&bytes) {
                Ok(stored) => stored,
                Err(_) => return (field, Some(InvalidSessionReason::MetadataInvalid)),
            };
            if stored.metadata.session_id != key {
                return (field, Some(InvalidSessionReason::SessionIdMismatch));
            }
            (field, None)
        }
    }
}

/// Reads one `turn-catalog.json` and folds its revision into the digest.
///
/// An unusable catalog does not invalidate the Session: it is a digest input that says the
/// catalog could not be trusted, which is why it is a distinct field rather than an empty
/// revision.
fn inspect_catalog(
    layout: &SessionStorageLayout,
    key: &str,
    max_file_bytes: u64,
    incomplete: &mut Option<IncompleteReason>,
) -> String {
    match read_capped(&layout.turn_catalog_path(key), max_file_bytes) {
        FileRead::Absent => "absent".to_owned(),
        FileRead::Bytes(bytes) => match catalog_revision(&bytes) {
            Some(revision) => format!("rev:{}", hex_digest(revision.as_bytes())),
            None => "unusable".to_owned(),
        },
        FileRead::TooLarge => {
            incomplete.get_or_insert(IncompleteReason::FileLimitExceeded);
            "unusable".to_owned()
        }
        FileRead::Linked | FileRead::Unreadable => "unusable".to_owned(),
    }
}

/// The revision string of one catalog document, when it is usable.
fn catalog_revision(bytes: &[u8]) -> Option<String> {
    let document: serde_json::Value = serde_json::from_slice(bytes).ok()?;
    let revision = document.get("revision")?.as_str()?;
    if revision.is_empty()
        || revision.chars().count() > MAX_CATALOG_REVISION_CHARS
        || revision.chars().any(char::is_control)
    {
        return None;
    }
    Some(revision.to_owned())
}

/// Reads one file without following a link and without exceeding the documented bound.
fn read_capped(path: &Path, max_file_bytes: u64) -> FileRead {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return FileRead::Absent,
        Err(_) => return FileRead::Unreadable,
    };
    if entry_is_linked(&metadata) {
        return FileRead::Linked;
    }
    if !metadata.is_file() {
        return FileRead::Unreadable;
    }
    if metadata.len() > max_file_bytes {
        return FileRead::TooLarge;
    }
    match std::fs::read(path) {
        // The length is checked again after the read, so a file that grew between the two
        // calls is still reported instead of being accepted.
        Ok(bytes) if bytes.len() as u64 > max_file_bytes => FileRead::TooLarge,
        Ok(bytes) => FileRead::Bytes(bytes),
        Err(_) => FileRead::Unreadable,
    }
}

/// True when the metadata describes a directory entry that is itself a link.
///
/// A Windows junction is a reparse point but not a symlink, so the attribute is checked too
/// instead of trusting the file type alone.
///
/// Shared with the legacy preview walk so both readers of the Memory root agree on
/// what counts as a link.
pub(super) fn entry_is_linked(metadata: &std::fs::Metadata) -> bool {
    if metadata.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return true;
        }
    }
    false
}

/// Lowercase hex SHA-256 of the given bytes.
fn hex_digest(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let digest = Sha256::digest(bytes);
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

/// File name of the owner's per-Session staged-revert marker.
///
/// The owner builds this path itself in `agentic/persistence/manager.rs`
/// (`session_revert_path`): the Session directory plus this exact file name. The file stays on
/// disk while the turns it hides stay on disk too, which is what makes redo possible.
const SESSION_REVERT_FILE_NAME: &str = "session-revert.json";

/// Schema version of the revert marker this reader understands.
///
/// The owner's constant is `agentic::session::revert::SESSION_REVERT_SCHEMA_VERSION`, which is
/// compiled only with the `agent-runtime` feature this module is not gated on. The value is
/// kept here once, and a test pins it to the owner constant in every build that compiles the
/// owner module.
const SESSION_REVERT_SCHEMA_VERSION: u32 = 1;

/// The part of the owner's `SessionRevertState` this read decides by.
///
/// The owner writes camelCase JSON with `schemaVersion`, `boundaryTurn`, `originalTurnEnd`,
/// `phase` and `workspaceCheckpoint`. Only the version and the boundary are decoded, so a field
/// the owner adds later does not make the marker unreadable here, while a version this build
/// does not know is refused instead of guessed. A wrong boundary would either admit a reverted
/// turn into the learning input or drop turns the user still sees, so neither default is safe.
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct SessionRevertBoundary {
    schema_version: u32,
    boundary_turn: usize,
}

/// What one Session's persisted revert marker states about its visible turns.
enum SessionRevertMarker {
    /// No marker was written: every catalog turn is visible.
    Absent,
    /// A readable marker hides the turns at and after this index.
    Boundary(usize),
    /// A marker exists but this build cannot read it, so the visible set is unknown.
    Unreadable,
}

/// Reads the persisted revert marker of one Session.
///
/// [`SessionRevertMarker::Absent`] is the ordinary state of a Session that was never reverted.
/// [`SessionRevertMarker::Unreadable`] means the marker exists but cannot be used here -
/// unreadable, linked, over the read bound, not the documented shape, or a schema version this
/// build does not know. The caller refuses the whole Session in that case instead of guessing
/// which turns the owner's own visible-turn projection would hide.
fn read_revert_boundary(layout: &SessionStorageLayout, session_id: &str) -> SessionRevertMarker {
    let path = layout
        .session_dir(session_id)
        .join(SESSION_REVERT_FILE_NAME);
    match read_capped(&path, MAX_FILE_BYTES) {
        FileRead::Absent => SessionRevertMarker::Absent,
        FileRead::Bytes(bytes) => match serde_json::from_slice::<SessionRevertBoundary>(&bytes) {
            Ok(boundary) if boundary.schema_version == SESSION_REVERT_SCHEMA_VERSION => {
                SessionRevertMarker::Boundary(boundary.boundary_turn)
            }
            Ok(_) | Err(_) => SessionRevertMarker::Unreadable,
        },
        FileRead::Linked | FileRead::TooLarge | FileRead::Unreadable => {
            SessionRevertMarker::Unreadable
        }
    }
}

/// The Session facts one attributable Session directory proves.
///
/// Reading them once is what lets the listing and the interval read share exactly one attribution
/// rule: both require the metadata document to name the Session the caller asked for, both refuse a
/// linked entry without following it, and both refuse a Session whose revert marker this build
/// cannot read. The turn catalog is carried only when it is present and readable; it is a derived
/// cache, so its absence is normal and its content never decides which turns exist.
struct SessionAttribution {
    /// The workspace this Session was written for, copied from its persisted metadata.
    workspace_id: Option<String>,
    /// The project workspace that owns this Session's storage, when the metadata records it.
    project_workspace_id: Option<String>,
    /// Persisted Session kind.
    session_kind: openbitfun_core_types::SessionKind,
    /// Whether the Session was delegated by another Session.
    has_parent_relationship: bool,
    /// Boundary of the staged revert marker, when the Session carries a readable one.
    revert_boundary: Option<usize>,
    /// The Session's own turn catalog, when it is present and readable.
    ///
    /// `None` is the product's normal state: `SessionTurnCatalog` is a derived cache the owner
    /// deletes and rebuilds, and the turn files remain the authority for what the Session stores.
    catalog: Option<SessionTurnCatalog>,
}

/// Reads and attributes one Session directory, or answers `None` when it is not attributable.
///
/// The checks run in a fixed order:
///
/// 1. the identifier has to be a usable session id;
/// 2. the entry itself is inspected before anything inside it is opened: a link, junction or
///    reparse point at the Session path is never followed, so no file behind it is read even
///    though every path below would resolve through it, and an entry that is not a directory is
///    not a Session;
/// 3. `metadata.json` has to be readable inside the documented bound and has to name the entry
///    it was read from;
/// 4. the revert marker has to be absent or readable: an unreadable one makes the visible turn
///    set unknowable, so the Session is refused whole instead of being read as if it had never
///    been reverted;
/// 5. `turn-catalog.json`, when it is there at all, has to be readable inside the documented bound
///    and has to name the same Session. A present catalog that cannot be read is refused instead of
///    being ignored, because its claims are unknown and it may be the only account of turns the
///    files no longer hold; an **absent** catalog is carried as `None` and the Session stays
///    readable, because the product deletes that cache on purpose and the turn files are the
///    authority.
fn attribute_session(
    layout: &SessionStorageLayout,
    session_id: &str,
) -> Option<SessionAttribution> {
    if openbitfun_core_types::validate_session_id(session_id).is_err() {
        return None;
    }
    match std::fs::symlink_metadata(layout.session_dir(session_id)) {
        Ok(metadata) if entry_is_linked(&metadata) => return None,
        Ok(metadata) if !metadata.is_dir() => return None,
        Ok(_) => {}
        Err(_) => return None,
    }
    let metadata_bytes = match read_capped(&layout.metadata_path(session_id), MAX_FILE_BYTES) {
        FileRead::Bytes(bytes) => bytes,
        _ => return None,
    };
    let stored: StoredSessionMetadataFile = serde_json::from_slice(&metadata_bytes).ok()?;
    if stored.metadata.session_id != session_id {
        return None;
    }
    let revert_boundary = match read_revert_boundary(layout, session_id) {
        SessionRevertMarker::Absent => None,
        SessionRevertMarker::Boundary(boundary) => Some(boundary),
        SessionRevertMarker::Unreadable => return None,
    };
    let catalog = match read_capped(&layout.turn_catalog_path(session_id), MAX_FILE_BYTES) {
        FileRead::Bytes(bytes) => {
            let catalog: SessionTurnCatalog = serde_json::from_slice(&bytes).ok()?;
            if catalog.session_id != session_id {
                return None;
            }
            Some(catalog)
        }
        FileRead::Absent => None,
        // Present but not readable inside the bound, a link this reader refuses, or bytes this
        // build cannot decode: the Session is refused whole, because a catalog this build cannot
        // read is a document whose claims are unknown - it may be the only account of turns the
        // files no longer hold - and resolving that in favour of "no claims" would silently drop
        // them. (A revert is a separate staged marker and is not part of this document.)
        _ => return None,
    };
    Some(SessionAttribution {
        workspace_id: stored.metadata.workspace_id.clone(),
        project_workspace_id: stored.metadata.project_workspace_id.clone(),
        session_kind: stored.metadata.session_kind,
        has_parent_relationship: stored.metadata.relationship.is_some(),
        revert_boundary,
        catalog,
    })
}

/// Upper limits one Session interval read is bounded by.
///
/// The caller supplies all four; nothing here clamps, repairs or widens a bound, and a bound of
/// zero admits nothing rather than meaning "unbounded". There is no default and no "latest N"
/// fallback: how much input one batch may carry is the caller's decision, and the interval read
/// only reports whether its bound was the reason it stopped.
///
/// The first three are the eligibility projection's own learning bounds and are handed to
/// [`project_turn`] unchanged, so this read and the page over it charge the learning budget with
/// one decision instead of two. The fourth is this read's own IO ceiling and is deliberately not
/// part of the learning budget: a run of turns the projection refuses consumes no learning budget,
/// so without an IO ceiling a read could walk a whole Session looking for material that is not
/// there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SessionIntervalBounds {
    /// Maximum number of admitted items one read may return.
    pub(crate) max_items: usize,
    /// Maximum sum of the admitted items' own text bytes.
    pub(crate) max_total_bytes: usize,
    /// Maximum text length of one turn the projection will still admit.
    ///
    /// A longer turn is excluded whole by the projection, exactly as the page excludes it: this
    /// read still returns it like any other turn, it just does not consume learning budget.
    pub(crate) max_item_bytes: usize,
    /// Maximum number of stored turn records one read may decode, admitted or not.
    ///
    /// This is the read's own IO ceiling: it bounds how many records a walk over a Session of
    /// refused turns may touch. Reaching it is an explicit deferral
    /// ([`SessionIntervalRead::raw_limit_reached`]), never a silent stop and never a hole.
    pub(crate) max_raw_turns: usize,
}

impl SessionIntervalBounds {
    /// The eligibility projection's own view of the three learning limits.
    fn learning(&self) -> RulesLearningBounds {
        RulesLearningBounds {
            max_items: self.max_items,
            max_total_bytes: self.max_total_bytes,
            max_item_bytes: self.max_item_bytes,
        }
    }
}

/// The stored turn positions of one Session, read from the turn files themselves.
///
/// This is the authority for "which turns does this Session have". Only the names the storage
/// layout owns are positions: `turn-<digits>.json` inside `turns`, matched by name alone, so an
/// unrelated file is ignored, a name that is not the layout's is never resolved, and a link is
/// never followed. The answer is ascending and carries each position once.
///
/// A **missing** `turns` directory is a Session that stores no turn: the owner deletes turn files
/// on a revert and a Session can legitimately be empty, so that is `Ok(vec![])` and the caller
/// reads it as "nothing stored". A `turns` entry that exists but cannot be enumerated - a link, a
/// plain file, or a directory the process cannot read - is a fault of the Session's own storage and
/// is reported as [`SourceReadError::SessionSourceInconsistent`] instead, because treating it as an
/// empty Session would drop every turn behind it without a word.
///
/// Nothing is created, repaired, marked or written, and no clock is read.
fn session_turn_positions(
    layout: &SessionStorageLayout,
    session_id: &str,
) -> Result<Vec<usize>, SourceReadError> {
    session_turn_positions_up_to(layout, session_id, MAX_STORED_TURNS)
}

/// The same enumeration with the caller stating its own ceiling, so a test can prove the bound
/// without materialising thousands of files.
fn session_turn_positions_up_to(
    layout: &SessionStorageLayout,
    session_id: &str,
    max_turns: usize,
) -> Result<Vec<usize>, SourceReadError> {
    let turns = layout.turns_dir(session_id);
    let metadata = match std::fs::symlink_metadata(&turns) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(_) => return Err(SourceReadError::SessionSourceInconsistent),
    };
    if entry_is_linked(&metadata) || !metadata.is_dir() {
        return Err(SourceReadError::SessionSourceInconsistent);
    }
    let entries =
        std::fs::read_dir(&turns).map_err(|_| SourceReadError::SessionSourceInconsistent)?;
    let mut positions = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|_| SourceReadError::SessionSourceInconsistent)?;
        if let Some(position) = turn_position_of_name(&entry.file_name()) {
            positions.push(position);
        }
        if positions.len() > max_turns {
            // A `turns` directory this large is not a Session this build can read in one interval,
            // and truncating it would hide the rest of the Session behind an answer that looks
            // complete. It is named per Session instead, so a caller sees the state rather than a
            // partial walk.
            return Err(SourceReadError::SessionSourceInconsistent);
        }
    }
    positions.sort_unstable();
    positions.dedup();
    Ok(positions)
}

/// The turn position a `turns` entry name states, when it is the exact name the layout owns.
///
/// The rule is stricter than [`SessionStorageLayout::list_indexed_turn_paths`], which is permissive
/// because the owner may be repairing its own files: this read is synchronous and must name exactly
/// the path it will then open, so only a name [`SessionStorageLayout::turn_path`] could have written
/// is a position. That is `turn-` plus the zero-padded width of the value plus `.json`, so `0007`
/// is position 7 while `7` and `007` are not: accepting them would name position 7 and then open
/// `turn-0007.json`, and report a fabricated unreadable record for a file the owner never wrote.
/// Anything else - empty stem, non-digits, another extension or prefix - is not a record.
fn turn_position_of_name(name: &std::ffi::OsStr) -> Option<usize> {
    let name = name.to_str()?;
    let stem = name.strip_prefix("turn-")?.strip_suffix(".json")?;
    if stem.is_empty() || !stem.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let position = stem.parse::<usize>().ok()?;
    // `turn_path` writes `{:04}`, which widens past four digits on its own for larger positions.
    (stem == format!("{position:04}")).then_some(position)
}

/// One position this Session stores, with the catalog's turn id when the catalog describes exactly
/// this turn set.
struct TurnPosition {
    /// The absolute stored position the turn file name states.
    index: usize,
    /// The turn id the catalog names for this position, when the catalog agrees with the files.
    turn_id: Option<String>,
}

/// The positions the Session's own catalog names, ascending, with the turn id it gives each.
///
/// The catalog is read for what it *claims*, never for what exists: this list can only add a turn id
/// to a stored position, or say that a position the files no longer hold was claimed once. A second
/// record at one position is dropped, because the first record of a position is the one that
/// position means - the same rule the pager applies.
fn catalog_positions(catalog: Option<&SessionTurnCatalog>) -> Vec<TurnPosition> {
    let Some(catalog) = catalog else {
        return Vec::new();
    };
    let mut entries: Vec<&SessionTurnCatalogEntry> = catalog.entries.iter().collect();
    entries.sort_by_key(|entry| entry.storage_turn_index);
    let mut positions: Vec<TurnPosition> = Vec::with_capacity(entries.len());
    for entry in entries {
        if positions
            .last()
            .is_some_and(|claimed| claimed.index == entry.storage_turn_index)
        {
            continue;
        }
        positions.push(TurnPosition {
            index: entry.storage_turn_index,
            turn_id: entry.turn_id.clone(),
        });
    }
    positions
}

/// The first claimed position a readable revert does not hide, if there is one.
///
/// A position at or after the boundary is hidden by a staged revert: its record is not lost, it is
/// simply not visible, so it must not be reported as an unreadable record.
fn first_visible_claim(
    claimed: &[TurnPosition],
    revert_boundary: Option<usize>,
) -> Option<&TurnPosition> {
    claimed
        .iter()
        .find(|claimed| !revert_boundary.is_some_and(|boundary| claimed.index >= boundary))
}

/// Joins the enumerated positions with the catalog's turn ids, if the catalog describes them.
///
/// The catalog is an accelerator and never the authority: when its positions are exactly the
/// enumerated ones it also names each turn, so the identity this read reports for an unreadable
/// record carries an id; when it is empty, incomplete, stale or otherwise inconsistent, none of its
/// ids is used and the walk stays with the turn files. Any disagreement - an extra entry, a missing
/// one, another order - discards the whole catalog rather than mixing two accounts of one Session's
/// turns.
fn turn_positions_with_ids(
    catalog: &[TurnPosition],
    positions: Vec<usize>,
) -> Vec<TurnPosition> {
    let agreed = catalog
        .iter()
        .map(|claimed| claimed.index)
        .eq(positions.iter().copied());
    positions
        .into_iter()
        .enumerate()
        .map(|(ordinal, index)| TurnPosition {
            index,
            turn_id: agreed
                .then(|| catalog[ordinal].turn_id.clone())
                .flatten(),
        })
        .collect()
}

/// What one interval read answered.
///
/// Every field is a reason the read is not the whole interval: [`Self::turns`] is what it read in
/// stored order, [`Self::gap`] is the first position the turn files do not hold,
/// [`Self::unreadable`] names the record that stopped the read because it could not be proved,
/// [`Self::deferred`] says the learning budget stopped it, and [`Self::raw_limit_reached`] says
/// this read's own IO ceiling stopped it. Without one of these a caller must not page the interval.
#[derive(Debug, Clone, Default)]
pub(crate) struct SessionIntervalRead {
    /// The readable turns of the interval, in ascending stored order.
    pub(crate) turns: Vec<DialogTurnData>,
    /// The identity of the first selected turn whose record could not be read, decoded or
    /// attributed to this Session, when the walk stopped there.
    ///
    /// At most one entry, because the walk stops at the first one: returning more would mean
    /// walking past a position whose record was never proved, which is exactly the jump this
    /// read refuses. The list is the contract - every unreadable position this read observed -
    /// not a promise of a count.
    pub(crate) unreadable: Vec<RulesItemIdentity>,
    /// The identity of the first selected position the turn files do not hold.
    ///
    /// Only the position is known, so the turn id, the message id and the revision stay empty
    /// rather than being taken from a neighbour. The caller stops in front of it and never jumps
    /// it.
    pub(crate) gap: Option<RulesItemIdentity>,
    /// Whether the caller's learning budget stopped the read before its upper bound.
    ///
    /// An explicit budget defer, never a silent truncation: the missing tail is neither a hole
    /// nor an unreadable record, so a caller that cannot take the whole interval must not read
    /// the part it got as if it were the interval, and must not settle it.
    pub(crate) deferred: bool,
    /// Whether this read's own IO ceiling stopped the walk before its upper bound.
    ///
    /// [`SessionIntervalBounds::max_raw_turns`] bounds how many records the walk decodes, admitted
    /// or not, so a run of turns the projection refuses cannot be walked without end. Like
    /// [`Self::deferred`] it is an explicit deferral: it is not a hole, it does not cover the
    /// upper bound, and the caller must not settle the part it got.
    pub(crate) raw_limit_reached: bool,
    /// Whether this Session's own storage holds no turn record at all.
    ///
    /// It is `true` only when the `turns` directory is missing or holds no canonical turn file
    /// **and** the Session's own catalog claims no record a readable revert does not hide: a claim
    /// without a file is a record that was lost, which is
    /// [`SourceReadError::SessionSourceInconsistent`] or an unreadable identity, never emptiness. A
    /// `turns` entry that exists but cannot be enumerated is not emptiness either. A pass reads this
    /// to tell an idle Session from a broken one: the first is `no_input`, the second must be named.
    pub(crate) stores_no_turn: bool,
}

/// Reads the bounded interval between two cursors of one Session, in stored turn order.
///
/// The interval is exclusive at the settled position and inclusive at the frozen upper bound, and
/// both are absolute stored positions - never a timestamp. A settled position continues at the next
/// position, because the settled turn itself is already accepted; a Session with no settled position
/// starts at its first stored turn, because there is no earlier record to be contiguous with. That
/// is the same rule the pager's own walk applies, which is what keeps this read and the page over it
/// naming one range.
///
/// Which positions exist comes from the turn files, never from `turn-catalog.json`: that document is
/// a derived cache the owner deletes and rebuilds, so it is used only to name each turn's id when its
/// positions match the files exactly. A Session whose catalog is empty, stale, incomplete or absent
/// is read exactly like one whose catalog is perfect.
///
/// The learning budget is charged by [`project_turn`], the very decision the page makes, and not by
/// a shape predicate of this module: only an admitted item consumes an item slot and its
/// `raw_bytes`, a turn excluded whole for its length consumes nothing, and every other refusal of
/// the projection consumes nothing either. A read that charged its own predicate instead would
/// spend its whole budget on turns the page never admits, defer at the next eligible turn, and then
/// repeat the identical read forever, so the batch could never reach its upper bound.
///
/// The walk stops at the first of these, and each is reported as its own field of
/// [`SessionIntervalRead`]: the upper bound was covered; a position has no stored turn; a record
/// could not be read or attributed; the learning budget cannot take the next admitted item; or this
/// read's own IO ceiling was reached. The last two are deferrals - the interval stays pending and
/// must not be settled - while a hole and an unreadable record each stop the walk in front of a
/// position the caller has to answer for. Positions at or after a readable revert boundary are not
/// read at all, so a redo-only turn is never learning input; that stop is not a hole and not a
/// deferral, because the record may be right there and the caller has nothing to retry.
///
/// `session` describes the same Session the caller asks for, and the eligibility projection is the
/// only thing it is used for: a Session this read cannot attribute to that description is refused
/// whole instead of being projected under facts that belong to another Session or workspace.
///
/// Every file is read through the same capped, link-refusing reader as the rest of this module,
/// so a linked, oversize or unreadable file is a refusal that names its identity instead of a
/// panic or a silent skip. Nothing is created, repaired, marked or written, and no cursor, cache
/// or marker of any kind is kept here: the caller owns the cursor, the sidecar and the decision.
pub(crate) fn read_session_interval(
    sessions_root: &Path,
    session_id: &str,
    session: &RulesSessionProvenance,
    settled: Option<&RulesCursorPoint>,
    upper: &RulesCursorPoint,
    bounds: &SessionIntervalBounds,
) -> Result<SessionIntervalRead, SourceReadError> {
    let root_metadata = match std::fs::symlink_metadata(sessions_root) {
        Ok(metadata) => metadata,
        // A root that does not exist has no Session to read, exactly as it has no Session to
        // observe; nothing is created here.
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(SessionIntervalRead::default())
        }
        Err(_) => return Err(SourceReadError::RootUnreadable),
    };
    if !root_metadata.is_dir() || entry_is_linked(&root_metadata) {
        return Err(SourceReadError::RootNotDirectory);
    }
    let layout = SessionStorageLayout::new(sessions_root);
    if session.session_id != session_id {
        // The caller attributed the read to another Session than the facts it projected under; a
        // projection with the wrong workspace or scope would decide eligibility for input that is
        // not this Session's, so the read is refused instead.
        return Err(SourceReadError::SessionUnattributable);
    }
    let attribution = attribute_session(&layout, session_id)
        .ok_or(SourceReadError::SessionUnattributable)?;
    // The turn files are the authority for which positions this Session stores; the catalog can
    // only add each turn's id to them. A Session whose catalog is empty, stale or missing - which is
    // the product's normal state, because that document is a derived cache the owner deletes and
    // rebuilds - is therefore read exactly like one with a perfect catalog.
    let stored = session_turn_positions(&layout, session_id)?;
    // The catalog's claim is read *before* the emptiness of the turn files is answered: a Session
    // whose files are gone and whose catalog still names a position lost that record, and answering
    // "this Session stores no turn" there is the same silent emptiness this read exists to prevent.
    let claimed = catalog_positions(attribution.catalog.as_ref());
    if stored.is_empty() {
        // The turn files hold no record at all. A claimed position the revert boundary does not
        // hide is a record that existed and was lost - the owner prunes turn files before it
        // refreshes the catalog - so it is named as unreadable and the caller answers for it. Only
        // a Session whose claims are empty, or entirely hidden by a readable revert, stores nothing:
        // a user who reverted every turn of a Session must not turn the whole pass into a fault.
        let Some(lost) = first_visible_claim(&claimed, attribution.revert_boundary) else {
            return Ok(SessionIntervalRead {
                stores_no_turn: true,
                ..Default::default()
            });
        };
        return Ok(SessionIntervalRead {
            unreadable: vec![unreadable_identity(
                session_id,
                lost.index,
                lost.turn_id.as_deref(),
            )],
            ..Default::default()
        });
    }
    let positions = turn_positions_with_ids(&claimed, stored);
    // A position the Session's catalog names and no turn file holds is a record that was lost, not
    // a hole in a contiguous run: it is named as unreadable below, so a caller answers for it
    // instead of stalling on a gap that no later pass can ever cross.
    let lost: Vec<&TurnPosition> = claimed
        .iter()
        .filter(|claimed| {
            positions
                .binary_search_by_key(&claimed.index, |stored| stored.index)
                .is_err()
        })
        .collect();
    // The position order is the turn files' own ascending order. The owner writes one file per
    // position, so walking the names is independent of which writer's projection a catalog read
    // would have shown.
    let Some(mut position) = start_interval_position(settled, &positions) else {
        return Ok(SessionIntervalRead::default());
    };

    let mut read = SessionIntervalRead::default();
    let mut cursor = 0usize;
    let learning = bounds.learning();
    let mut items = 0usize;
    let mut total_bytes = 0usize;
    while position <= upper.turn_index {
        if attribution
            .revert_boundary
            .is_some_and(|boundary| position >= boundary)
        {
            // A staged revert hides this position and every one after it. The turn files stay on
            // disk so redo can restore them, so this is a stop and not a hole: the caller has no
            // record to retry and must not read this position as unreadable input either.
            break;
        }
        let Some(stored) = position_at(&positions, &mut cursor, position) else {
            match lost.iter().find(|lost| lost.index == position) {
                // The Session's own catalog names this position and no turn file holds it: a lost
                // record, named with the identity the catalog can prove, exactly as a record that
                // could not be read is.
                Some(lost) => {
                    read.unreadable.push(unreadable_identity(
                        session_id,
                        position,
                        lost.turn_id.as_deref(),
                    ));
                }
                None => read.gap = Some(position_identity(session_id, position)),
            }
            break;
        };
        let turn = match read_interval_turn(
            &layout,
            session_id,
            stored,
            attribution.revert_boundary,
        ) {
            Ok(turn) => turn,
            Err(identity) => {
                read.unreadable.push(identity);
                break;
            }
        };
        if read.turns.len() + 1 > bounds.max_raw_turns {
            // This read's own IO ceiling, not the learning budget: a run of turns the projection
            // refuses would otherwise be decoded without end. An explicit deferral, never a hole.
            read.raw_limit_reached = true;
            break;
        }
        match project_turn(&turn, session, &learning) {
            Ok(item) => {
                if items + 1 > bounds.max_items
                    || total_bytes.saturating_add(item.raw_bytes) > bounds.max_total_bytes
                {
                    read.deferred = true;
                    break;
                }
                items += 1;
                total_bytes += item.raw_bytes;
            }
            // An overlong turn is excluded whole by the projection and every other refusal is a
            // deterministic fact of the turn's own record. Neither is learning material and neither
            // consumes the learning budget, so the walk returns both and continues past them, just
            // as the page does.
            Err(_) => {}
        }
        read.turns.push(turn);
        position = match position.checked_add(1) {
            Some(next) => next,
            // The largest position this platform can address is the last one the inclusive bound
            // can name, so reaching it means the walk is done.
            None => break,
        };
    }
    Ok(read)
}

/// The first position one interval read may select, or `None` when there is none.
fn start_interval_position(
    settled: Option<&RulesCursorPoint>,
    positions: &[TurnPosition],
) -> Option<usize> {
    match settled {
        Some(point) => point.turn_index.checked_add(1),
        None => positions.first().map(|position| position.index),
    }
}

/// The stored position at one position, advancing one walk's cursor over the ascending positions.
///
/// A position the turn files do not hold is a hole the caller has to answer for, so the walk stops
/// in front of it instead of skipping to the next stored turn.
fn position_at<'a>(
    positions: &'a [TurnPosition],
    cursor: &mut usize,
    position: usize,
) -> Option<&'a TurnPosition> {
    while let Some(stored) = positions.get(*cursor) {
        if stored.index >= position {
            break;
        }
        *cursor += 1;
    }
    positions
        .get(*cursor)
        .filter(|stored| stored.index == position)
}

/// Reads one selected turn, or answers the identity it must be reported under.
///
/// The file is read through the capped, link-refusing reader, so a missing, linked, oversize or
/// unreadable file is a refusal rather than a panic or a partial read. The decoded record then
/// has to name this Session and to carry the position its turn file names: a record that was
/// moved, replaced or written under another index is refused instead of being admitted under the
/// position that selected it. The revert boundary is checked on the record's own index as well as
/// on the stored position, so the rule that decides visibility is stated on the record itself.
fn read_interval_turn(
    layout: &SessionStorageLayout,
    session_id: &str,
    stored: &TurnPosition,
    revert_boundary: Option<usize>,
) -> Result<DialogTurnData, RulesItemIdentity> {
    let position = stored.index;
    let refuse = || unreadable_identity(session_id, position, stored.turn_id.as_deref());
    let bytes = match read_capped(&layout.turn_path(session_id, position), MAX_FILE_BYTES) {
        FileRead::Bytes(bytes) => bytes,
        _ => return Err(refuse()),
    };
    let turn = match serde_json::from_slice::<DialogTurnData>(&bytes) {
        Ok(turn) => turn,
        Err(_) => return Err(refuse()),
    };
    if turn.session_id != session_id {
        return Err(refuse());
    }
    if turn.turn_index != position {
        return Err(refuse());
    }
    if revert_boundary.is_some_and(|boundary| turn.turn_index >= boundary) {
        return Err(refuse());
    }
    Ok(turn)
}

/// The identity of a position the catalog does not list.
///
/// Only the position is known: a missing turn carries no turn id, no message id and no revision,
/// so those stay empty rather than being invented from a neighbour.
fn position_identity(session_id: &str, turn_index: usize) -> RulesItemIdentity {
    RulesItemIdentity {
        session_id: session_id.to_owned(),
        turn_index,
        turn_id: String::new(),
        message_id: String::new(),
        revision: String::new(),
    }
}

/// The identity of one selected turn whose persisted record could not be proved.
///
/// Only what the catalog states is filled in: the position and the catalog's own turn id. The
/// message id and the authoritative revision live in the record that could not be read, so they
/// stay empty instead of being guessed, and the caller can therefore tell this identity from one
/// derived from a record it did read.
fn unreadable_identity(
    session_id: &str,
    turn_index: usize,
    turn_id: Option<&str>,
) -> RulesItemIdentity {
    RulesItemIdentity {
        session_id: session_id.to_owned(),
        turn_index,
        turn_id: turn_id.unwrap_or_default().to_owned(),
        message_id: String::new(),
        revision: String::new(),
    }
}

/// One Session of a workspace's own Session storage, with the facts the rules input needs.
///
/// Nothing here is derived from a path, a name or a URI of the Session: the kind and the parent
/// fact are the persisted metadata's own. This listing carries no turn at all: the turns of one
/// Session are read interval by interval through [`read_session_interval`], in the order the
/// Session's own turn catalog states, and never from a timestamp or a "newest N" window.
#[derive(Debug, Clone)]
pub(crate) struct SessionScopeSession {
    /// The Session identifier, copied verbatim from the set authority.
    pub(crate) session_id: String,
    /// The workspace this Session was written for, copied from its persisted metadata.
    ///
    /// `None` when the stored metadata predates the field. It is never derived from a path, a
    /// directory name or the root the Session was found under: a shared project Session root
    /// holds the Sessions of a whole worktree group, so only the persisted value can say which
    /// workspace one Session belongs to.
    pub(crate) workspace_id: Option<String>,
    /// The project workspace that owns this Session's storage, when the metadata records it.
    ///
    /// It proves that two workspaces share one Session root, which is what a worktree child and
    /// its main workspace do. It is carried for the caller's diagnostics; admission is decided
    /// by [`Self::workspace_id`].
    pub(crate) project_workspace_id: Option<String>,
    /// Persisted Session kind.
    pub(crate) session_kind: openbitfun_core_types::SessionKind,
    /// Whether the Session was delegated by another Session.
    pub(crate) has_parent_relationship: bool,
}

/// One read of the attributable Sessions of a workspace's own Session storage.
///
/// The listing is the set and attribution half of the rules input: it says which Sessions exist,
/// which workspace and kind each of them persisted, and which entries it could not attribute at
/// all. It reads no turn body, so nothing here is bounded by how long a Session is.
///
/// [`Self::sessions`] is ordered by Session identifier, so two reads of one root agree. The order
/// of the turns *inside* one Session is not this listing's business and is not a time order: it
/// is the stored turn position order, which [`read_session_interval`] applies.
#[derive(Debug, Clone, Default)]
pub(crate) struct SessionScopeFacts {
    /// Sessions this read could attribute, ordered by Session identifier.
    pub(crate) sessions: Vec<SessionScopeSession>,
    /// Why this read is not a complete view, when a documented bound was reached.
    pub(crate) incomplete: Option<IncompleteReason>,
    /// Entries this read could not attribute to a readable Session.
    pub(crate) invalid_sessions: usize,
}

/// Lists the attributable Sessions of one Session storage root, reading no turn body.
///
/// The rules input needs the set of a workspace's own Sessions and their own persisted scope
/// facts, so this read reuses the snapshot source's own rules instead of a second filesystem
/// implementation: the index is the set authority, every file is read through the capped reader,
/// a linked entry is never followed, no documented bound is exceeded, and nothing is created,
/// repaired or written. The turn order inside a Session is not decided here; it is the stored turn
/// position order that [`read_session_interval`] applies.
///
/// A root that does not exist is an empty read, exactly as it is an empty observation
/// there. An index this read cannot trust yields no Session at all rather than falling back
/// to a directory enumeration: the Sessions of a directory it cannot attribute must not become
/// the learning input of the workspace that asked.
pub(crate) fn read_session_scope_facts(
    sessions_root: &Path,
) -> Result<SessionScopeFacts, SourceReadError> {
    let root_metadata = match std::fs::symlink_metadata(sessions_root) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(SessionScopeFacts::default())
        }
        Err(_) => return Err(SourceReadError::RootUnreadable),
    };
    if !root_metadata.is_dir() || entry_is_linked(&root_metadata) {
        return Err(SourceReadError::RootNotDirectory);
    }

    let layout = SessionStorageLayout::new(sessions_root);
    let mut incomplete = None;
    let (_, indexed_keys) = read_index(&layout, MAX_FILE_BYTES, &mut incomplete);
    let Some(mut keys) = indexed_keys else {
        // No usable set authority: every entry of the root is unattributable. Counting them
        // keeps the state visible instead of reporting an empty workspace.
        let entries = enumerate_entries(sessions_root)?;
        return Ok(SessionScopeFacts {
            sessions: Vec::new(),
            incomplete,
            invalid_sessions: entries.len(),
        });
    };
    keys.sort();
    keys.dedup();
    if keys.len() > MAX_SESSIONS {
        incomplete.get_or_insert(IncompleteReason::SessionLimitExceeded);
        keys.truncate(MAX_SESSIONS);
    }

    let mut sessions = Vec::new();
    let mut invalid_sessions = 0usize;
    for key in keys {
        match read_scope_session(&layout, &key) {
            Some(session) => sessions.push(session),
            None => invalid_sessions += 1,
        }
    }
    Ok(SessionScopeFacts {
        sessions,
        incomplete,
        invalid_sessions,
    })
}

/// Reads one Session's own scope facts, or `None` when it is not attributable.
///
/// The whole attribution rule lives in [`attribute_session`], which this shares with
/// [`read_session_interval`], so a Session listed here is exactly a Session the interval read can
/// then walk. No turn body is read: this is the Session listing, and how long a Session is must
/// not change what the listing states about it. The turns of one Session come from
/// [`read_session_interval`], in stored turn position order. A Session whose turn catalog is absent
/// is listed like any other, because that catalog is a derived cache: only the metadata, the entry
/// type and the revert marker decide attribution here.
fn read_scope_session(
    layout: &SessionStorageLayout,
    session_id: &str,
) -> Option<SessionScopeSession> {
    let attribution = attribute_session(layout, session_id)?;
    Some(SessionScopeSession {
        session_id: session_id.to_owned(),
        workspace_id: attribution.workspace_id,
        project_workspace_id: attribution.project_workspace_id,
        session_kind: attribution.session_kind,
        has_parent_relationship: attribution.has_parent_relationship,
    })
}

/// Test-only counters of the two reads one root can cost: a full observation and a cheap
/// fingerprint.
///
/// The cursor stage's saving is exactly "one cheap read replaced one full read", so a fixture
/// has to count both calls. The counters are keyed by the observed root instead of being one
/// process-wide number, because this crate's fixtures run in parallel and several of them drive
/// real passes over their own Session roots: a single shared number could not attribute an
/// observation to the fixture that caused it, and a case asserting "the second pass read nothing"
/// would be measured against every other case in the binary. Nothing here is compiled into a
/// production build.
#[cfg(test)]
pub(crate) mod observation_counts {
    use std::collections::BTreeMap;
    use std::path::{Path, PathBuf};
    use std::sync::{Mutex, MutexGuard};

    /// `(full, fingerprint)` read counts per observed root.
    static COUNTS: Mutex<BTreeMap<PathBuf, (u64, u64)>> = Mutex::new(BTreeMap::new());

    fn counts() -> MutexGuard<'static, BTreeMap<PathBuf, (u64, u64)>> {
        // A panic elsewhere must not turn a fixture's own cheap read into a panic of
        // its own: a lost count only costs an assertion its evidence.
        COUNTS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn bump(root: &Path, fingerprint: bool) {
        let mut counts = counts();
        let entry = counts.entry(root.to_path_buf()).or_insert((0, 0));
        if fingerprint {
            entry.1 += 1;
        } else {
            entry.0 += 1;
        }
    }

    /// Full observations of `root` so far.
    pub(crate) fn full(root: &Path) -> u64 {
        counts().get(root).map_or(0, |counts| counts.0)
    }

    /// Cheap fingerprint reads of `root` so far.
    pub(crate) fn fingerprint(root: &Path) -> u64 {
        counts().get(root).map_or(0, |counts| counts.1)
    }

    /// Records one full observation of `root`.
    pub(crate) fn record_full(root: &Path) {
        bump(root, false);
    }

    /// Records one cheap fingerprint read of `root`.
    pub(crate) fn record_fingerprint(root: &Path) {
        bump(root, true);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::path::PathBuf;

    use openbitfun_core_types::SessionKind;
    use openbitfun_services_core::session::types::SessionMetadata;
    use openbitfun_services_core::session::SessionMetadataStore;

    use crate::service::workspace_intelligence::cursor::{
        decide_step, GapReason, ReplayCapability, ResumeEvidence, StepDecision,
    };
    use crate::service::workspace_intelligence::rules_contract::RulesSessionProvenance;
    use crate::service::workspace_intelligence::rules_cursor::{
        freeze_upper_bound, page_batch, turn_point, RulesCursorBounds,
    };

    /// One `metadata.json` document the owner type can read back.
    fn metadata_document(session_id: &str, last_active_at: u64) -> Vec<u8> {
        let mut metadata = SessionMetadata::new(
            session_id.to_owned(),
            format!("Session {session_id}"),
            "Standard".to_owned(),
            "model".to_owned(),
        );
        metadata.last_active_at = last_active_at;
        serde_json::to_vec(&StoredSessionMetadataFile::new(metadata))
            .expect("the fixture metadata serializes")
    }

    fn write_session(root: &Path, session_id: &str, last_active_at: u64) {
        let directory = root.join(session_id);
        std::fs::create_dir_all(&directory).expect("create a session directory");
        std::fs::write(
            directory.join("metadata.json"),
            metadata_document(session_id, last_active_at),
        )
        .expect("write the fixture metadata");
    }

    fn write_catalog(root: &Path, session_id: &str, revision: &str) {
        let document = serde_json::json!({ "revision": revision });
        std::fs::write(
            root.join(session_id).join("turn-catalog.json"),
            serde_json::to_vec(&document).expect("the fixture catalog serializes"),
        )
        .expect("write the fixture catalog");
    }

    fn write_index(root: &Path, session_ids: &[&str], metadata_file_count: usize) {
        let sessions: Vec<serde_json::Value> = session_ids
            .iter()
            .map(|session_id| serde_json::json!({ "sessionId": session_id }))
            .collect();
        let document = serde_json::json!({
            "schemaVersion": 1,
            "updatedAt": 1,
            "metadataFileCount": metadata_file_count,
            "sessions": sessions,
        });
        std::fs::write(
            root.join("index.json"),
            serde_json::to_vec(&document).expect("the fixture index serializes"),
        )
        .expect("write the fixture index");
    }

    /// Every path under the root with the hash of its bytes, sorted.
    fn tree_fingerprint(root: &Path) -> Vec<(String, String)> {
        fn walk(root: &Path, directory: &Path, out: &mut Vec<(String, String)>) {
            let Ok(entries) = std::fs::read_dir(directory) else {
                return;
            };
            for entry in entries {
                let entry = entry.expect("a readable directory entry");
                let path = entry.path();
                let relative = path
                    .strip_prefix(root)
                    .expect("every entry is under the root")
                    .to_string_lossy()
                    .into_owned();
                let metadata = std::fs::symlink_metadata(&path).expect("entry metadata");
                if metadata.is_dir() && !entry_is_linked(&metadata) {
                    walk(root, &path, out);
                } else {
                    let bytes = std::fs::read(&path).unwrap_or_default();
                    out.push((relative, hex_digest(&bytes)));
                }
            }
        }
        let mut out = Vec::new();
        walk(root, root, &mut out);
        out.sort();
        out
    }

    fn observation(root: &Path) -> SessionSnapshotObservation {
        observe_sessions_snapshot(root).expect("the fixture root is observable")
    }

    fn temp_root() -> tempfile::TempDir {
        tempfile::tempdir().expect("a temporary directory")
    }

    fn root_path(temp: &tempfile::TempDir) -> PathBuf {
        temp.path().to_path_buf()
    }

    #[test]
    fn a_production_shaped_root_is_observed_without_writing() {
        let temp = temp_root();
        let root = root_path(&temp);
        write_session(&root, "session-a", 10);
        write_session(&root, "session-b", 20);
        write_index(&root, &["session-a", "session-b"], 2);
        // A production root has no lock file until the owner takes one; this observation must
        // not create it.
        assert!(!root.join(".index.lock").exists(), "the fixture has no lock file");
        let before = tree_fingerprint(&root);

        let observed = observation(&root);

        assert_eq!(observed.index_state(), SessionIndexState::Usable);
        assert_eq!(observed.index_state().as_str(), "usable");
        assert_eq!(observed.sessions(), 2);
        assert_eq!(observed.invalid_sessions(), 0);
        assert_eq!(observed.incomplete(), None);
        assert_eq!(observed.code(), "session_snapshot");
        assert!(!root.join(".index.lock").exists(), "no lock file may appear");
        assert_eq!(tree_fingerprint(&root), before, "the observation wrote nothing");
    }

    #[test]
    fn a_real_owner_written_root_reads_as_usable() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("a current-thread runtime");
        let temp = temp_root();
        let root = root_path(&temp);
        let store = SessionMetadataStore::new(&root);
        runtime.block_on(async {
            for (session_id, last_active_at) in [("session-a", 10u64), ("session-b", 20u64)] {
                let mut metadata = SessionMetadata::new(
                    session_id.to_owned(),
                    format!("Session {session_id}"),
                    "Standard".to_owned(),
                    "model".to_owned(),
                );
                metadata.last_active_at = last_active_at;
                store
                    .save_metadata(&metadata)
                    .await
                    .expect("the owner writes the fixture");
            }
        });
        let before = tree_fingerprint(&root);

        let observed = observation(&root);

        assert_eq!(observed.index_state(), SessionIndexState::Usable);
        assert_eq!(observed.sessions(), 2);
        assert_eq!(observed.invalid_sessions(), 0);
        assert_eq!(tree_fingerprint(&root), before, "the observation wrote nothing");
    }

    #[test]
    fn a_missing_root_is_an_empty_observation_that_creates_nothing() {
        let temp = temp_root();
        let root = root_path(&temp).join("sessions");

        let observed = observation(&root);

        assert_eq!(observed.index_state(), SessionIndexState::RootAbsent);
        assert_eq!(observed.index_state().as_str(), "root_absent");
        assert_eq!(observed.sessions(), 0);
        assert_eq!(observed.invalid_sessions(), 0);
        assert_eq!(observed.incomplete(), None);
        assert!(!root.exists(), "the observation must not create the root");
    }

    #[test]
    fn two_observations_of_one_root_agree() {
        let temp = temp_root();
        let root = root_path(&temp);
        write_session(&root, "session-b", 20);
        write_session(&root, "session-a", 10);
        write_index(&root, &["session-b", "session-a"], 2);

        assert_eq!(observation(&root).marker(), observation(&root).marker());
    }

    #[test]
    fn adding_a_session_moves_the_marker() {
        let temp = temp_root();
        let root = root_path(&temp);
        write_session(&root, "session-a", 10);
        write_index(&root, &["session-a"], 1);
        let before = observation(&root).marker().clone();

        write_session(&root, "session-b", 20);
        write_index(&root, &["session-a", "session-b"], 2);

        let after = observation(&root);
        assert_eq!(after.sessions(), 2);
        assert_ne!(*after.marker(), before);
    }

    #[test]
    fn changing_last_active_moves_the_marker() {
        let temp = temp_root();
        let root = root_path(&temp);
        write_session(&root, "session-a", 10);
        write_index(&root, &["session-a"], 1);
        let before = observation(&root).marker().clone();

        write_session(&root, "session-a", 11);

        assert_ne!(*observation(&root).marker(), before);
    }

    #[test]
    fn a_same_length_replacement_with_a_restored_mtime_moves_the_marker() {
        let temp = temp_root();
        let root = root_path(&temp);
        write_session(&root, "session-a", 10);
        write_index(&root, &["session-a"], 1);
        let metadata_path = root.join("session-a").join("metadata.json");
        let original = std::fs::read(&metadata_path).expect("the fixture metadata is readable");
        let original_modified = std::fs::metadata(&metadata_path)
            .expect("fixture metadata")
            .modified()
            .expect("the fixture has a modified time");
        let before = observation(&root).marker().clone();

        // Replace one byte inside the session name and keep the length identical.
        let mut replaced = original.clone();
        let position = original
            .windows(b"Session ".len())
            .position(|window| window == b"Session ")
            .expect("the fixture names the session")
            + b"Session ".len();
        replaced[position] = b'X';
        assert_eq!(replaced.len(), original.len(), "the replacement is length preserving");
        std::fs::write(&metadata_path, &replaced).expect("rewrite the fixture metadata");
        let file = std::fs::File::options()
            .write(true)
            .open(&metadata_path)
            .expect("the rewritten metadata opens");
        file.set_times(std::fs::FileTimes::new().set_modified(original_modified))
            .expect("the fixture modified time is restored");
        drop(file);
        assert_eq!(
            std::fs::metadata(&metadata_path)
                .expect("fixture metadata")
                .modified()
                .expect("modified time"),
            original_modified,
            "the file revision signal is unchanged"
        );

        assert_ne!(*observation(&root).marker(), before, "content hash detects the change");
    }

    #[test]
    fn removing_a_session_moves_the_marker() {
        let temp = temp_root();
        let root = root_path(&temp);
        write_session(&root, "session-a", 10);
        write_session(&root, "session-b", 20);
        write_index(&root, &["session-a", "session-b"], 2);
        let before = observation(&root).marker().clone();

        std::fs::remove_dir_all(root.join("session-b")).expect("remove the fixture session");
        write_index(&root, &["session-a"], 1);

        let after = observation(&root);
        assert_eq!(after.sessions(), 1);
        assert_ne!(*after.marker(), before);
    }

    #[test]
    fn a_catalog_revision_moves_the_marker() {
        let temp = temp_root();
        let root = root_path(&temp);
        write_session(&root, "session-a", 10);
        write_index(&root, &["session-a"], 1);
        let absent = observation(&root).marker().clone();

        write_catalog(&root, "session-a", "rev-1");
        let present = observation(&root).marker().clone();
        assert_ne!(present, absent, "a catalog appearing moves the marker");

        write_catalog(&root, "session-a", "rev-2");
        assert_ne!(
            *observation(&root).marker(),
            present,
            "a catalog revision moves the marker"
        );
    }

    #[test]
    fn an_unusable_index_degrades_to_invalid_sessions_without_a_write() {
        for (label, index_writer, expected_state) in [
            (
                "missing",
                Box::new(|root: &Path| {
                    std::fs::remove_file(root.join("index.json")).expect("drop the index");
                }) as Box<dyn Fn(&Path)>,
                SessionIndexState::IndexMissing,
            ),
            (
                "corrupt",
                Box::new(|root: &Path| {
                    std::fs::write(root.join("index.json"), b"{ not json").expect("corrupt index");
                }) as Box<dyn Fn(&Path)>,
                SessionIndexState::IndexUnreadable,
            ),
            (
                "sessions-not-array",
                Box::new(|root: &Path| {
                    let document = serde_json::json!({ "sessions": 7, "metadataFileCount": 0 });
                    std::fs::write(root.join("index.json"), serde_json::to_vec(&document).unwrap())
                        .expect("write a malformed index");
                }) as Box<dyn Fn(&Path)>,
                SessionIndexState::IndexUnreadable,
            ),
            (
                "inconsistent",
                Box::new(|root: &Path| {
                    write_index(root, &["session-a"], 0);
                }) as Box<dyn Fn(&Path)>,
                SessionIndexState::IndexInconsistent,
            ),
        ] {
            let temp = temp_root();
            let root = root_path(&temp);
            write_session(&root, "session-a", 10);
            write_session(&root, "session-b", 20);
            // Start from a usable index so each case is a real degradation of one.
            write_index(&root, &["session-a", "session-b"], 2);
            index_writer(&root);
            let before = tree_fingerprint(&root);

            let observed = observation(&root);

            assert_eq!(observed.index_state(), expected_state, "{label}");
            assert_eq!(observed.sessions(), 0, "{label}");
            // Both session directories plus index.json when the fixture keeps one.
            let expected_invalid = std::fs::read_dir(&root)
                .expect("the fixture root is readable")
                .count();
            assert_eq!(observed.invalid_sessions(), expected_invalid, "{label}");
            assert_eq!(
                observed
                    .invalid_reasons()
                    .iter()
                    .filter(|reason| **reason == InvalidSessionReason::IndexUnavailable)
                    .count(),
                2,
                "{label}"
            );
            assert_eq!(tree_fingerprint(&root), before, "{label}: no write");

            // Repairing the index moves the marker, so the degraded state is not sticky.
            let degraded = observed.marker().clone();
            write_index(&root, &["session-a", "session-b"], 2);
            let repaired = observation(&root);
            assert_eq!(repaired.index_state(), SessionIndexState::Usable, "{label}");
            assert_eq!(repaired.sessions(), 2, "{label}");
            assert_ne!(*repaired.marker(), degraded, "{label}");
        }
    }

    #[test]
    fn one_invalid_session_does_not_fail_the_observation() {
        let temp = temp_root();
        let root = root_path(&temp);
        write_session(&root, "session-a", 10);
        write_session(&root, "session-b", 20);
        write_session(&root, "session-c", 30);
        write_index(&root, &["session-a", "session-b", "session-c"], 3);
        std::fs::remove_file(root.join("session-b").join("metadata.json"))
            .expect("drop one metadata document");
        std::fs::write(root.join("session-c").join("metadata.json"), b"{ not json")
            .expect("corrupt one metadata document");

        let observed = observation(&root);

        assert_eq!(observed.index_state(), SessionIndexState::Usable);
        assert_eq!(observed.sessions(), 1);
        assert_eq!(observed.invalid_sessions(), 2);
        assert_eq!(
            observed.invalid_reasons(),
            &[
                InvalidSessionReason::MetadataMissing,
                InvalidSessionReason::MetadataInvalid
            ]
        );
        assert_eq!(
            InvalidSessionReason::MetadataMissing.as_str(),
            "metadata_missing"
        );
        assert_eq!(
            InvalidSessionReason::MetadataInvalid.as_str(),
            "metadata_invalid"
        );
    }

    #[test]
    fn a_mismatched_session_id_is_invalid_but_still_hashed() {
        let temp = temp_root();
        let root = root_path(&temp);
        std::fs::create_dir_all(root.join("session-a")).expect("create the session directory");
        std::fs::write(
            root.join("session-a").join("metadata.json"),
            metadata_document("session-other", 10),
        )
        .expect("write a mismatched metadata document");
        write_index(&root, &["session-a"], 1);

        let observed = observation(&root);
        assert_eq!(observed.sessions(), 0);
        assert_eq!(
            observed.invalid_reasons(),
            &[InvalidSessionReason::SessionIdMismatch]
        );
        assert_eq!(
            InvalidSessionReason::SessionIdMismatch.as_str(),
            "session_id_mismatch"
        );
        let before = observed.marker().clone();

        std::fs::write(
            root.join("session-a").join("metadata.json"),
            metadata_document("session-other", 11),
        )
        .expect("rewrite the mismatched metadata document");
        assert_ne!(*observation(&root).marker(), before);
    }

    #[test]
    fn a_linked_entry_is_reported_and_never_followed() {
        let temp = temp_root();
        let root = root_path(&temp);
        write_session(&root, "session-a", 10);
        // The link target lives outside the observed root and holds a Session the owner type
        // could read, so a followed link would count as a valid contribution.
        let outside_temp = temp_root();
        let outside = outside_temp.path().join("outside");
        std::fs::create_dir_all(&outside).expect("create the outside directory");
        std::fs::write(
            outside.join("metadata.json"),
            metadata_document("session-link", 10),
        )
        .expect("write the outside metadata");

        assert!(
            link_directory(&outside, &root.join("session-link")),
            "this machine cannot create a directory link without elevation, so the linked-entry \
             path was not evaluated: the precondition of this test does not hold"
        );
        write_index(&root, &["session-a", "session-link"], 2);

        let observed = observation(&root);

        assert_eq!(observed.sessions(), 1);
        assert_eq!(
            observed.invalid_reasons(),
            &[InvalidSessionReason::LinkedEntry],
            "a linked Session entry is reported and never followed"
        );
        assert_eq!(InvalidSessionReason::LinkedEntry.as_str(), "linked_entry");
    }

    #[test]
    fn a_plain_file_entry_is_not_reported_as_a_link() {
        // A file in the Session root is a different kind from a link, so it gets its own code.
        let degraded_root = temp_root();
        let degraded = degraded_root.path().join("sessions");
        std::fs::create_dir_all(&degraded).expect("create the degraded root");
        std::fs::write(degraded.join("stray-file"), b"x").expect("write a stray file");
        std::fs::write(degraded.join("index.json"), b"{ not json").expect("write a stray index");
        std::fs::write(degraded.join("product-search-v1.sqlite"), b"x").expect("write a sidecar");

        let observed = observation(&degraded);

        assert_eq!(observed.index_state(), SessionIndexState::IndexUnreadable);
        assert_eq!(observed.sessions(), 0);
        assert_eq!(
            observed.invalid_reasons(),
            &[InvalidSessionReason::EntryNotDirectory; 3],
            "plain files are never reported as links and never treated as Sessions"
        );
        assert_eq!(
            InvalidSessionReason::EntryNotDirectory.as_str(),
            "entry_not_directory"
        );

        // The same entry through a usable index: the index names it, the entry is a plain file.
        let indexed_root = temp_root();
        let root = indexed_root.path().join("sessions");
        std::fs::create_dir_all(&root).expect("create the indexed root");
        std::fs::write(root.join("session-a"), b"x").expect("write a plain file entry");
        write_index(&root, &["session-a"], 1);

        let indexed = observation(&root);

        assert_eq!(indexed.sessions(), 0);
        assert_eq!(
            indexed.invalid_reasons(),
            &[InvalidSessionReason::EntryNotDirectory],
            "a named entry that is a plain file is not a link either"
        );
    }

    #[test]
    fn an_index_identifier_that_escapes_the_root_is_never_joined() {
        let parent = temp_root();
        let root = parent.path().join("sessions");
        std::fs::create_dir_all(&root).expect("create the sessions root");
        // A file above the documented bound sits next to the root, behind the escaping
        // identifier. Reading it would have reported the file limit, so the assertions below
        // prove that no such read happened either.
        let outside = parent.path().join("outside");
        std::fs::create_dir_all(&outside).expect("create the outside directory");
        let outside_metadata = outside.join("metadata.json");
        std::fs::File::create(&outside_metadata)
            .expect("create the outside metadata")
            .set_len(MAX_FILE_BYTES + 1)
            .expect("grow the outside metadata past the bound");
        write_index(&root, &["..", "../outside", "a/b", "C:evil"], 4);
        let before = tree_fingerprint(&root);

        let observed = observation(&root);

        assert_eq!(observed.index_state(), SessionIndexState::Usable);
        assert_eq!(observed.sessions(), 0);
        assert_eq!(
            observed.invalid_reasons(),
            &[InvalidSessionReason::SessionIdInvalid; 4],
            "every identifier that could leave the root is refused before any join"
        );
        assert_eq!(
            observed.incomplete(),
            None,
            "no out-of-root file was read, so no bound was reached"
        );
        assert_eq!(
            std::fs::metadata(&outside_metadata)
                .expect("the outside metadata still exists")
                .len(),
            MAX_FILE_BYTES + 1,
            "the file behind the escaping identifier was neither read nor changed"
        );
        assert_eq!(
            tree_fingerprint(&root),
            before,
            "the observed root was not written"
        );
    }

    #[test]
    fn an_index_rewrite_with_the_same_session_set_keeps_the_marker() {
        let temp = temp_root();
        let root = root_path(&temp);
        write_session(&root, "session-a", 10);
        write_index(&root, &["session-a"], 1);
        let before = observation(&root).marker().clone();

        // The same session set written by a different owner version: new bytes and new revision
        // fields, same set. The index is only the set authority, so the marker stays.
        let rewritten = serde_json::json!({
            "schemaVersion": 7,
            "updatedAt": 9_999,
            "metadataFileCount": 1,
            "sessions": [{ "sessionId": "session-a" }],
        });
        std::fs::write(
            root.join("index.json"),
            serde_json::to_vec(&rewritten).expect("the rewritten index serializes"),
        )
        .expect("rewrite the fixture index");

        let after = observation(&root);

        assert_eq!(after.index_state(), SessionIndexState::Usable);
        assert_eq!(after.sessions(), 1);
        assert_eq!(
            *after.marker(),
            before,
            "index bytes and revision fields alone do not move the marker"
        );
    }

    #[test]
    fn an_index_that_is_a_directory_and_an_unusable_catalog_are_reported() {
        // An index path that is not a file is not the index shape, so the set falls back to the
        // degraded enumeration instead of being read.
        let index_temp = temp_root();
        let index_root = index_temp.path().join("sessions");
        std::fs::create_dir_all(index_root.join("index.json")).expect("create an index directory");

        let observed = observation(&index_root);

        assert_eq!(observed.index_state(), SessionIndexState::IndexUnreadable);
        assert_eq!(
            observed.index_state().as_str(),
            "index_unreadable",
            "a directory at the index path is unreadable, not missing"
        );
        assert_eq!(
            observed.invalid_reasons(),
            &[InvalidSessionReason::IndexUnavailable],
            "a directory at the index path is not attributable as a Session either"
        );

        // A catalog that is not JSON keeps its Session valid and is reported as an unusable
        // revision rather than as an absent one.
        let temp = temp_root();
        let root = root_path(&temp);
        write_session(&root, "session-a", 10);
        write_index(&root, &["session-a"], 1);
        let absent = observation(&root).marker().clone();
        std::fs::write(
            root.join("session-a").join("turn-catalog.json"),
            b"{ not json",
        )
        .expect("write an unusable catalog");
        let unusable = observation(&root);

        assert_eq!(unusable.sessions(), 1);
        assert_eq!(unusable.incomplete(), None);
        assert_ne!(
            *unusable.marker(),
            absent,
            "an unusable catalog is not the same input as an absent one"
        );

        // A catalog above the bound is a file limit, not a silently unusable revision.
        std::fs::File::create(root.join("session-a").join("turn-catalog.json"))
            .expect("create an oversized catalog")
            .set_len(MAX_FILE_BYTES + 1)
            .expect("grow the catalog past the bound");
        let oversized = observation(&root);

        assert_eq!(
            oversized.incomplete(),
            Some(IncompleteReason::FileLimitExceeded)
        );
        assert!(offered_step(&oversized).is_none());
    }

    #[cfg(windows)]
    fn link_directory(target: &Path, link: &Path) -> bool {
        // The output is captured so the fixture command cannot print into the test log.
        let output = crate::util::create_test_command("cmd")
            .args(["/c", "mklink", "/J"])
            .arg(link)
            .arg(target)
            .output();
        matches!(output, Ok(output) if output.status.success()) && link.exists()
    }

    #[cfg(unix)]
    fn link_directory(target: &Path, link: &Path) -> bool {
        std::os::unix::fs::symlink(target, link).is_ok()
    }

    #[test]
    fn the_session_limit_is_reported_as_incomplete() {
        let temp = temp_root();
        let root = root_path(&temp);
        for session_id in ["session-a", "session-b", "session-c"] {
            write_session(&root, session_id, 10);
        }
        write_index(&root, &["session-a", "session-b", "session-c"], 3);

        let observed = observe_with_limits(&root, 2, MAX_FILE_BYTES)
            .expect("a bounded observation is still a value");

        assert_eq!(observed.incomplete(), Some(IncompleteReason::SessionLimitExceeded));
        assert_eq!(
            observed.incomplete().map(IncompleteReason::as_str),
            Some("session_limit_exceeded")
        );
        assert!(
            offered_step(&observed).is_none(),
            "an incomplete observation must not offer a marker"
        );
        assert_eq!(MAX_SESSIONS, 10_000);
        assert_eq!(MAX_FILE_BYTES, 8 * 1024 * 1024);
    }

    #[test]
    fn the_file_limit_is_reported_as_incomplete() {
        let temp = temp_root();
        let root = root_path(&temp);
        write_session(&root, "session-a", 10);
        write_index(&root, &["session-a"], 1);
        // The bound still admits the index and refuses the larger metadata document, so the
        // reported limit is about that document rather than about the index.
        let index_bytes = std::fs::metadata(root.join("index.json"))
            .expect("the fixture index is present")
            .len();
        let metadata_bytes = std::fs::metadata(root.join("session-a").join("metadata.json"))
            .expect("the fixture metadata is present")
            .len();
        assert!(
            metadata_bytes > index_bytes,
            "the fixture makes the bound meaningful"
        );

        let observed = observe_with_limits(&root, MAX_SESSIONS, index_bytes)
            .expect("a bounded observation is still a value");

        assert_eq!(
            observed.incomplete(),
            Some(IncompleteReason::FileLimitExceeded)
        );
        assert_eq!(
            observed.incomplete().map(IncompleteReason::as_str),
            Some("file_limit_exceeded")
        );
        assert_eq!(observed.index_state(), SessionIndexState::Usable);
        assert_eq!(
            observed.invalid_reasons(),
            &[InvalidSessionReason::MetadataUnreadable]
        );
        assert!(
            offered_step(&observed).is_none(),
            "an incomplete observation must not offer a marker"
        );
    }

    /// Manual performance measurement, not a CI gate: what one
    /// `observe_sessions_snapshot` costs against the Session count, in the shape the cursor
    /// stage pays it once per published scope per pass.
    ///
    /// The standby pass repeats this observation for every published scope on its own
    /// floor, and `MAX_SESSIONS` is the largest root one observation admits, so these are
    /// the numbers that floor has to be judged against. The fixture builds up to
    /// `MAX_SESSIONS` Session directories with two documents each, times three observations
    /// per count, and prints one `N=<n> median_ms=<x> first_ms=<y>` line per count plus a
    /// `repeat_ms` line for the largest root. It never runs in an ordinary test run; run it
    /// by hand with:
    ///
    /// ```text
    /// cargo test --locked -p openbitfun-core --no-default-features \
    ///     --features workspace-intelligence-host,agent-runtime,test-support \
    ///     --lib -- measure_observe_sessions_snapshot_cost_by_session_count --ignored --nocapture
    /// ```
    #[ignore = "manual performance measurement; writes up to MAX_SESSIONS Session directories"]
    #[test]
    fn measure_observe_sessions_snapshot_cost_by_session_count() {
        use std::time::{Duration, Instant};

        fn median_of(mut times: Vec<Duration>) -> Duration {
            times.sort();
            times[times.len() / 2]
        }

        let temp = temp_root();
        let root = root_path(&temp);
        let counts = [100usize, 1_000, 5_000, 10_000];
        let largest = *counts.last().expect("the count list is not empty");
        // Every identifier is validated on the indexed path, so the fixture uses names the
        // production rule accepts and zero-pads them so the set is stable while it grows.
        let ids: Vec<String> = (0..largest)
            .map(|index| format!("session-{index:05}"))
            .collect();
        let mut written = 0usize;
        for count in counts {
            let fixture_start = Instant::now();
            for id in &ids[written..count] {
                write_session(&root, id, count as u64);
                write_catalog(&root, id, "revision-1");
            }
            let listed: Vec<&str> = ids[..count].iter().map(String::as_str).collect();
            write_index(&root, &listed, count);
            written = count;
            let fixture_ms = fixture_start.elapsed().as_secs_f64() * 1_000.0;

            let mut times = Vec::with_capacity(3);
            for _ in 0..3 {
                let start = Instant::now();
                let observed = observation(&root);
                times.push(start.elapsed());
                assert_eq!(observed.index_state(), SessionIndexState::Usable);
                assert_eq!(observed.sessions(), count, "the whole fixture is observed");
                assert_eq!(observed.incomplete(), None);
            }
            let first_ms = times[0].as_secs_f64() * 1_000.0;
            let median_ms = median_of(times).as_secs_f64() * 1_000.0;
            eprintln!("N={count} median_ms={median_ms:.1} first_ms={first_ms:.1}");
            eprintln!("N={count} fixture_ms={fixture_ms:.1}");
            if count == largest {
                // The standby pass re-observes a root whose filesystem cache is already
                // warm, which is what this extra observation measures.
                let start = Instant::now();
                let observed = observation(&root);
                let repeat_ms = start.elapsed().as_secs_f64() * 1_000.0;
                assert_eq!(observed.sessions(), largest);
                eprintln!("N={count} repeat_ms={repeat_ms:.1}");
            }
        }
    }

    #[test]
    fn a_file_root_is_refused() {
        let temp = temp_root();
        let root = root_path(&temp).join("sessions");
        std::fs::write(&root, b"not a directory").expect("write a file root");

        let error = observe_sessions_snapshot(&root).expect_err("a file root is refused");

        assert_eq!(error, SourceReadError::RootNotDirectory);
        assert_eq!(error.as_str(), "root_not_directory");
    }

    #[test]
    fn the_cheap_fingerprint_separates_the_root_states() {
        let temp = temp_root();
        let absent = root_path(&temp).join("sessions");

        let no_root = sessions_root_fingerprint(&absent);
        assert_eq!(no_root, RootFingerprint::RootAbsent);
        assert_eq!(
            no_root,
            sessions_root_fingerprint(&absent),
            "two reads of one unchanged state agree"
        );
        assert!(!absent.exists(), "the cheap read creates nothing");

        // A real directory the owner never wrote an index into.
        let directory = root_path(&temp).join("bare");
        std::fs::create_dir_all(&directory).expect("create the Session root");
        let bare = sessions_root_fingerprint(&directory);
        assert_eq!(bare, sessions_root_fingerprint(&directory));
        match &bare {
            RootFingerprint::Directory { index, .. } => {
                assert_eq!(*index, IndexFingerprint::Missing)
            }
            other => panic!("a directory root fingerprints as a directory, got {other:?}"),
        }
        assert_ne!(bare, no_root, "a present root is not an absent one");

        // The same directory once a production-shaped index exists.
        write_session(&directory, "session-a", 10);
        write_index(&directory, &["session-a"], 1);
        let indexed = sessions_root_fingerprint(&directory);
        assert_eq!(indexed, sessions_root_fingerprint(&directory));
        match &indexed {
            RootFingerprint::Directory {
                index: IndexFingerprint::Stamped { len, .. },
                ..
            } => assert_eq!(
                *len,
                std::fs::metadata(directory.join("index.json"))
                    .expect("the fixture index is present")
                    .len()
            ),
            other => panic!("an indexed root stamps the index, got {other:?}"),
        }
        assert_ne!(indexed, bare, "an index appearing moves the fingerprint");

        // A plain file at the root path is never short-circuitable: the full observation is what
        // reports `root_not_directory`.
        let file_root = root_path(&temp).join("plain-file");
        std::fs::write(&file_root, b"not a directory").expect("write a file root");
        assert_eq!(
            sessions_root_fingerprint(&file_root),
            RootFingerprint::NotShortCircuitable
        );

        // A link at the root path is refused the same way, and it is refused without being
        // followed: the directory behind it is a different value.
        let outside_temp = temp_root();
        let outside = outside_temp.path().join("outside");
        std::fs::create_dir_all(&outside).expect("create the outside directory");
        let linked = root_path(&temp).join("linked-root");
        assert!(
            link_directory(&outside, &linked),
            "this machine cannot create a directory link without elevation, so the linked-root \
             path was not evaluated: the precondition of this test does not hold"
        );
        assert_eq!(
            sessions_root_fingerprint(&linked),
            RootFingerprint::NotShortCircuitable
        );
        assert_ne!(
            sessions_root_fingerprint(&outside),
            RootFingerprint::NotShortCircuitable,
            "the directory behind the link is itself a plain observable root"
        );
    }

    #[test]
    fn the_observation_feeds_the_cursor_contract() {
        let temp = temp_root();
        let root = root_path(&temp);
        write_session(&root, "session-a", 10);
        write_index(&root, &["session-a"], 1);
        let observed = observation(&root);
        let step = offered_step(&observed).expect("a complete observation offers a step");
        assert_eq!(step.capability, ReplayCapability::SnapshotOnly);
        assert_eq!(step.evidence, ResumeEvidence::NotProvided);

        let source = observed_source_id();
        let first =
            decide_step(&source, None, step).expect("a first sight step is decided");
        match first {
            StepDecision::SnapshotReconcile { gap, .. } => {
                // This source declares `SnapshotOnly`, so the capability failure is the durable
                // cause and outranks "nothing recorded": the answer is a reconcile with an
                // explicit gap, never a replay, an advance or an ack.
                assert_eq!(gap.reason, GapReason::SourceCannotReplay);
                assert!(gap.recorded.is_none(), "nothing was recorded for this source");
            }
            other => panic!("a first sight observation must not resume, got {other:?}"),
        }

        let recorded = observed.marker().clone();
        let repeated = decide_step(&source, Some(&recorded), step)
            .expect("a repeated marker is decided");
        assert_eq!(repeated.code(), "duplicate");
    }

    fn observed_source_id() -> super::super::cursor::SourceId {
        super::super::cursor::SourceId::parse("session-directory")
            .expect("the source identifier is valid")
    }

    #[test]
    fn the_marker_is_bounded_and_uses_a_clean_alphabet() {
        let temp = temp_root();
        let root = root_path(&temp);
        write_session(&root, "session-a", 10);
        write_index(&root, &["session-a"], 1);

        let marker = observation(&root).marker().clone();
        let text = marker.as_str();
        assert!(text.len() <= 256, "the marker is bounded, got {text}");
        assert!(
            text.chars()
                .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '_' || ch == '-'),
            "the marker alphabet is clean, got {text}"
        );
        assert!(text.starts_with("s1-usable-1-0-"), "got {text}");
    }

    /// One persisted user turn of a scope-read fixture.
    ///
    /// The record carries the same user-submission provenance the pager's own fixtures use, so
    /// one fixture turn is both readable by this module and eligible for the pager's projection:
    /// the cross-module cases compare the two over the very same stored files.
    fn scope_turn(session_id: &str, index: usize) -> DialogTurnData {
        use openbitfun_core_types::user_message_provenance::{
            UserMessageProvenance, UserMessageSubmissionKind,
            CURRENT_USER_MESSAGE_PROVENANCE_SCHEMA_VERSION, USER_MESSAGE_PROVENANCE_METADATA_KEY,
        };
        use openbitfun_services_core::session::types::{
            DialogTurnKind, TurnStatus, UserMessageData,
        };

        let provenance = UserMessageProvenance {
            schema_version: CURRENT_USER_MESSAGE_PROVENANCE_SCHEMA_VERSION,
            kind: UserMessageSubmissionKind::DesktopUi,
        };
        DialogTurnData {
            published_figures: Default::default(),
            turn_id: format!("{session_id}-turn-{index}"),
            turn_index: index,
            session_id: session_id.to_owned(),
            timestamp: index as u64,
            kind: DialogTurnKind::UserDialog,
            agent_type: Some("coder".to_owned()),
            user_message: UserMessageData {
                id: format!("{session_id}-message-{index}"),
                content: format!("prompt {index}"),
                timestamp: index as u64,
                metadata: Some(serde_json::json!({
                    USER_MESSAGE_PROVENANCE_METADATA_KEY: provenance.encode(),
                })),
            },
            model_rounds: Vec::new(),
            start_time: index as u64,
            end_time: Some(index as u64 + 1),
            duration_ms: Some(1),
            token_usage: None,
            finish_reason: None,
            has_final_response: Some(true),
            error: None,
            error_detail: None,
            recovery: None,
            recovery_epoch: None,
            status: TurnStatus::Completed,
        }
    }

    /// The turn-catalog document that names these absolute turn indices for this Session.
    fn turn_catalog_document(session_id: &str, indices: &[usize]) -> Vec<u8> {
        turn_catalog_document_with(session_id, indices, true, indices.len())
    }

    /// The same document with the completeness facts a degraded catalog can carry.
    fn turn_catalog_document_with(
        session_id: &str,
        indices: &[usize],
        complete: bool,
        total_turn_count: usize,
    ) -> Vec<u8> {
        use openbitfun_services_core::session::types::{
            SessionTurnCatalog, SessionTurnCatalogEntry,
        };

        let catalog = SessionTurnCatalog {
            schema_version: 1,
            session_id: session_id.to_owned(),
            revision: "rev-1".to_owned(),
            total_turn_count,
            complete,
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
        serde_json::to_vec(&catalog).expect("the fixture turn catalog serializes")
    }

    /// Writes the turn-catalog document that names these absolute turn indices.
    fn write_turn_catalog(root: &Path, session_id: &str, indices: &[usize]) {
        std::fs::write(
            root.join(session_id).join("turn-catalog.json"),
            turn_catalog_document(session_id, indices),
        )
        .expect("write the fixture turn catalog");
    }

    /// Writes one turn file per index, at the path the storage layout names.
    fn write_scope_turns(root: &Path, session_id: &str, indices: &[usize]) {
        let layout = SessionStorageLayout::new(root);
        for index in indices {
            let path = layout.turn_path(session_id, *index);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).expect("create the turns directory");
            }
            std::fs::write(
                path,
                serde_json::to_vec(&scope_turn(session_id, *index))
                    .expect("the fixture turn serializes"),
            )
            .expect("write the fixture turn");
        }
    }

    /// The path the owner writes its staged-revert marker to.
    fn revert_marker_path(root: &Path, session_id: &str) -> PathBuf {
        root.join(session_id).join(SESSION_REVERT_FILE_NAME)
    }

    /// Writes one fully attributed fixture Session: metadata, index entry, catalog and turns.
    fn write_scope_session(root: &Path, session_id: &str, indices: &[usize]) {
        write_session(root, session_id, 10);
        write_index(root, &[session_id], 1);
        write_turn_catalog(root, session_id, indices);
        write_scope_turns(root, session_id, indices);
    }

    /// The stored path of one fixture turn record.
    fn turn_path_of(root: &Path, session_id: &str, index: usize) -> PathBuf {
        SessionStorageLayout::new(root).turn_path(session_id, index)
    }

    /// Writes one turn record as given, at the position its own index names.
    fn write_scope_turn_record(root: &Path, session_id: &str, turn: &DialogTurnData) {
        let layout = SessionStorageLayout::new(root);
        let path = layout.turn_path(session_id, turn.turn_index);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("create the turns directory");
        }
        std::fs::write(
            path,
            serde_json::to_vec(turn).expect("the fixture turn serializes"),
        )
        .expect("write the fixture turn");
    }

    /// A stored user turn the eligibility projection refuses: its shape looks like learning
    /// material, but its own record names a denied submission kind.
    ///
    /// A turn with no provenance record at all is admitted, so a fixture that needs a refusal has to
    /// name one: `bot` is a kind no human act produces.
    fn denied_kind_turn(session_id: &str, index: usize) -> DialogTurnData {
        use openbitfun_core_types::user_message_provenance::{
            UserMessageProvenance, UserMessageSubmissionKind,
            CURRENT_USER_MESSAGE_PROVENANCE_SCHEMA_VERSION, USER_MESSAGE_PROVENANCE_METADATA_KEY,
        };
        let mut turn = scope_turn(session_id, index);
        let provenance = UserMessageProvenance {
            schema_version: CURRENT_USER_MESSAGE_PROVENANCE_SCHEMA_VERSION,
            kind: UserMessageSubmissionKind::Bot,
        };
        turn.user_message.metadata = Some(serde_json::json!({
            USER_MESSAGE_PROVENANCE_METADATA_KEY: provenance.encode(),
        }));
        turn
    }

    /// The cursor point one fixture turn of this Session is named by.
    fn point(session_id: &str, index: usize) -> RulesCursorPoint {
        turn_point(&scope_turn(session_id, index))
    }

    /// Bounds whose item ceiling is the one under test and whose byte ceilings are no obstacle.
    ///
    /// The IO ceiling is kept generous here, so a case that is not about it never hits it; the case
    /// that is about it states its own ceiling explicitly.
    fn interval_bounds(max_items: usize) -> SessionIntervalBounds {
        SessionIntervalBounds {
            max_items,
            max_total_bytes: 1 << 20,
            max_item_bytes: 1 << 16,
            max_raw_turns: 64,
        }
    }

    /// Reads one interval of a fixture Session the caller expects to be attributable.
    fn read_interval(
        root: &Path,
        session_id: &str,
        settled: Option<&RulesCursorPoint>,
        upper_index: usize,
        bounds: &SessionIntervalBounds,
    ) -> SessionIntervalRead {
        read_session_interval(
            root,
            session_id,
            &session_provenance(session_id),
            settled,
            &point(session_id, upper_index),
            bounds,
        )
        .expect("the fixture Session is attributable")
    }

    /// The stored indices one interval read returned, in the order it returned them.
    fn read_indices(read: &SessionIntervalRead) -> Vec<usize> {
        read.turns.iter().map(|turn| turn.turn_index).collect()
    }

    /// The persisted scope facts of one fixture Session, for the pager cross-checks.
    fn session_provenance(session_id: &str) -> RulesSessionProvenance {
        RulesSessionProvenance {
            workspace_id: "workspace-a".to_owned(),
            session_id: session_id.to_owned(),
            session_scope_matches: true,
            session_kind: SessionKind::Standard,
            has_parent_relationship: false,
        }
    }

    /// Pager bounds that mirror one interval read's own learning bounds.
    fn cursor_bounds(bounds: &SessionIntervalBounds) -> RulesCursorBounds {
        RulesCursorBounds {
            max_sessions: 1,
            max_items: bounds.max_items,
            max_total_bytes: bounds.max_total_bytes,
            max_item_bytes: bounds.max_item_bytes,
        }
    }

    /// Every index of a run, as the fixtures spell one.
    fn indices(count: usize) -> Vec<usize> {
        (0..count).collect()
    }

    /// Blocks the regression this whole change exists for: the rules-specific newest-eight window
    /// made every turn before the last eight of a long Session unreachable, so a user's older
    /// instructions could never be learned and no cursor could page an authoritative interval.
    #[test]
    fn the_reader_returns_every_turn_of_a_long_session() {
        let temp = temp_root();
        let root = root_path(&temp);
        let stored = indices(14);
        write_scope_session(&root, "session-a", &stored);

        let before = tree_fingerprint(&root);
        let read = read_interval(&root, "session-a", None, 13, &interval_bounds(64));

        assert_eq!(
            read_indices(&read),
            stored,
            "every stored turn of a long Session is reachable, in ascending catalog order"
        );
        assert!(
            !read.deferred,
            "the caller's bound admitted the whole interval"
        );
        assert_eq!(read.gap, None, "a complete catalog has no hole");
        assert!(read.unreadable.is_empty(), "every turn record is readable");
        assert_eq!(tree_fingerprint(&root), before, "the read writes nothing");
    }

    /// Blocks the regression where an interval read can only answer a prefix of a Session: the
    /// three intervals of a 14-turn Session have to cover exactly 0..=13 once each.
    #[test]
    fn a_long_session_pages_in_three_intervals_without_losing_a_turn() {
        let temp = temp_root();
        let root = root_path(&temp);
        write_scope_session(&root, "session-a", &indices(14));
        let bounds = interval_bounds(64);

        let mut seen = Vec::new();
        for (settled, upper) in [
            (None, 4usize),
            (Some(point("session-a", 4)), 9),
            (Some(point("session-a", 9)), 13),
        ] {
            let read = read_interval(&root, "session-a", settled.as_ref(), upper, &bounds);
            assert!(!read.deferred, "each page fits its own bound");
            assert_eq!(read.gap, None, "no page crosses a hole");
            let page = read_indices(&read);
            assert!(
                page.windows(2).all(|pair| pair[0] < pair[1]),
                "a page is ascending, got {page:?}"
            );
            seen.extend(page);
        }

        assert_eq!(
            seen,
            indices(14),
            "three intervals cover 0..=13 once each: no gap, no overlap, no duplicate"
        );
    }

    /// Blocks the regression where a read answers turns stored after the bound it was frozen at:
    /// a turn appended once the upper bound is fixed must stay out of that interval.
    #[test]
    fn a_turn_added_after_the_frozen_upper_is_not_returned() {
        let temp = temp_root();
        let root = root_path(&temp);
        write_scope_session(&root, "session-a", &indices(10));
        let upper = point("session-a", 9);
        let bounds = interval_bounds(64);

        let first = read_session_interval(
            &root,
            "session-a",
            &session_provenance("session-a"),
            None,
            &upper,
            &bounds,
        )
        .expect("the fixture Session is attributable");
        assert_eq!(read_indices(&first), indices(10));

        // The Session continues while the caller still holds the bound it froze.
        let grown = indices(11);
        write_turn_catalog(&root, "session-a", &grown);
        write_scope_turns(&root, "session-a", &[10]);

        let again = read_session_interval(
            &root,
            "session-a",
            &session_provenance("session-a"),
            None,
            &upper,
            &bounds,
        )
        .expect("the fixture Session is attributable");
        assert_eq!(
            read_indices(&again),
            indices(10),
            "the frozen bound keeps a turn stored after it out of the interval"
        );
        assert!(!again.deferred);
        assert_eq!(again.gap, None);
    }

    /// Blocks the regression where a staged revert is ignored or guessed at: the owner keeps the
    /// hidden turn files on disk so redo can restore them, so a reader that trusts the catalog
    /// alone would learn from a turn the user already reverted.
    #[test]
    fn a_reverted_turn_is_never_learned() {
        let temp = temp_root();
        let root = root_path(&temp);
        write_scope_session(&root, "session-a", &[0, 1, 2, 3]);
        std::fs::write(
            revert_marker_path(&root, "session-a"),
            serde_json::to_vec(&serde_json::json!({
                "schemaVersion": SESSION_REVERT_SCHEMA_VERSION,
                "boundaryTurn": 2,
                "originalTurnEnd": 4,
                "phase": "staged",
            }))
            .expect("the fixture revert marker serializes"),
        )
        .expect("write the fixture revert marker");

        let before = tree_fingerprint(&root);
        let read = read_interval(&root, "session-a", None, 3, &interval_bounds(64));

        assert_eq!(
            read_indices(&read),
            vec![0, 1],
            "the reverted turns stay out while the turns below the boundary survive"
        );
        assert_eq!(
            read.gap, None,
            "a turn the owner hid is not a hole: its file is right there"
        );
        assert!(!read.deferred);
        assert_eq!(tree_fingerprint(&root), before, "the read writes nothing");

        // An interval that starts inside the hidden range reads nothing and is still no hole:
        // the caller has nothing to retry, so it must not read it as a damaged record either.
        let hidden = read_interval(
            &root,
            "session-a",
            Some(&point("session-a", 1)),
            3,
            &interval_bounds(64),
        );
        assert!(hidden.turns.is_empty(), "a reverted range is never learning input");
        assert_eq!(hidden.gap, None);
        assert!(!hidden.deferred);
        assert!(hidden.unreadable.is_empty());
    }

    /// Blocks the regression where a catalog hole is jumped over: the read stops in front of the
    /// first position the catalog does not list, and the turns after it are never returned as if
    /// the missing one had been read.
    #[test]
    fn a_catalog_hole_is_reported_and_not_crossed() {
        let temp = temp_root();
        let root = root_path(&temp);
        // Turn 2 was never stored, so the catalog lists 0, 1 and 3.
        write_scope_session(&root, "session-a", &[0, 1, 3]);

        let read = read_interval(&root, "session-a", None, 3, &interval_bounds(64));

        assert_eq!(
            read_indices(&read),
            vec![0, 1],
            "the walk stops in front of the hole"
        );
        let gap = read.gap.expect("the hole is named");
        assert_eq!(gap, position_identity("session-a", 2));
        assert_eq!(gap.session_id, "session-a");
        assert_eq!(gap.turn_index, 2);
        assert!(
            gap.turn_id.is_empty() && gap.message_id.is_empty() && gap.revision.is_empty(),
            "only the position is known, so nothing is invented for the gap identity"
        );
        assert!(!read.deferred, "a hole is not a budget defer");
        assert!(read.unreadable.is_empty(), "a hole is not a damaged record");
    }

    /// Blocks the regression where a bounded read quietly truncates: a bound that stops the walk
    /// before its upper bound is reported as a defer, and the same interval with a bound that
    /// admits everything reports the opposite.
    #[test]
    fn a_budget_defer_is_reported_instead_of_silently_truncating() {
        let temp = temp_root();
        let root = root_path(&temp);
        write_scope_session(&root, "session-a", &[0, 1, 2]);

        let tight = read_interval(&root, "session-a", None, 2, &interval_bounds(1));

        assert_eq!(read_indices(&tight), vec![0], "the one admitted turn arrives");
        assert!(
            tight.deferred,
            "the caller's own bound stopped the read, so the missing tail is a defer"
        );
        assert_eq!(tight.gap, None, "a defer is not a hole");
        assert!(tight.unreadable.is_empty());

        let full = read_interval(&root, "session-a", None, 2, &interval_bounds(3));
        assert_eq!(read_indices(&full), vec![0, 1, 2]);
        assert!(!full.deferred, "a bound that admits the interval defers nothing");
    }

    /// Blocks the regression where the read charges the learning budget for a turn the page
    /// refuses: with one item slot, a turn the projection refuses at 0 would defer the read at turn
    /// 1 on every attempt, so the batch could never reach its upper bound and nothing would ever
    /// settle.
    #[test]
    fn an_ineligible_turn_does_not_consume_the_learning_budget() {
        let temp = temp_root();
        let root = root_path(&temp);
        write_scope_session(&root, "session-a", &[0, 1]);
        write_scope_turn_record(&root, "session-a", &denied_kind_turn("session-a", 0));

        let read = read_interval(&root, "session-a", None, 1, &interval_bounds(1));

        assert_eq!(
            read_indices(&read),
            vec![0, 1],
            "a turn the projection refuses costs no slot, so the next turn still arrives"
        );
        assert!(
            !read.deferred,
            "the learning budget was only charged for the one admitted turn"
        );
        assert!(!read.raw_limit_reached);
    }

    /// Blocks the regression where a Session of turns the projection refuses is walked without end,
    /// which would be the price of not charging refused turns to the learning budget: the read's
    /// own IO ceiling stops it explicitly and is never reported as a hole or as a covered interval.
    #[test]
    fn the_raw_turn_ceiling_stops_the_read_explicitly() {
        let temp = temp_root();
        let root = root_path(&temp);
        write_scope_session(&root, "session-a", &[0, 1, 2, 3, 4, 5]);
        for index in 0..6 {
            write_scope_turn_record(&root, "session-a", &denied_kind_turn("session-a", index));
        }
        let bounds = SessionIntervalBounds {
            max_items: 64,
            max_total_bytes: 1 << 20,
            max_item_bytes: 1 << 16,
            max_raw_turns: 3,
        };

        let read = read_interval(&root, "session-a", None, 5, &bounds);

        assert!(read.raw_limit_reached, "the IO ceiling stopped the walk");
        assert!(
            !read.deferred,
            "no admitted item was deferred: the learning budget was never touched"
        );
        assert_eq!(
            read.turns.len(),
            3,
            "the read stops exactly at its IO ceiling"
        );
        assert_eq!(read.gap, None, "an IO ceiling is not a hole");
        assert!(read.unreadable.is_empty());
    }

    /// Blocks the regression where a read is projected under facts that belong to another Session
    /// or workspace: the mismatch is refused whole instead of deciding eligibility for this Session
    /// with someone else's scope.
    #[test]
    fn a_provenance_for_another_session_is_refused() {
        let temp = temp_root();
        let root = root_path(&temp);
        write_scope_session(&root, "session-a", &[0, 1]);

        let refused = read_session_interval(
            &root,
            "session-a",
            &session_provenance("session-b"),
            None,
            &point("session-a", 1),
            &interval_bounds(64),
        )
        .expect_err("another Session's facts are refused");

        assert_eq!(refused, SourceReadError::SessionUnattributable);
    }

    /// Blocks the regression where a damaged turn is silently skipped: it is named by the
    /// identity the catalog can prove, the turns before it are still returned, and the walk stops
    /// there instead of jumping to the next readable record.
    #[test]
    fn an_unreadable_turn_is_named_and_not_silently_dropped() {
        let temp = temp_root();
        let root = root_path(&temp);
        write_scope_session(&root, "session-a", &[0, 1, 2, 3]);
        std::fs::write(turn_path_of(&root, "session-a", 2), b"{ not json")
            .expect("corrupt the fixture turn");

        let read = read_interval(&root, "session-a", None, 3, &interval_bounds(64));

        assert_eq!(
            read_indices(&read),
            vec![0, 1],
            "the turns before the damaged record are still returned"
        );
        assert_eq!(read.unreadable.len(), 1, "the damaged turn is named");
        let named = &read.unreadable[0];
        assert_eq!(named.session_id, "session-a");
        assert_eq!(named.turn_index, 2);
        assert_eq!(
            named.turn_id, "session-a-turn-2",
            "the catalog's own turn id is carried"
        );
        assert!(
            named.message_id.is_empty() && named.revision.is_empty(),
            "the message id and the revision live in the record that could not be read"
        );
        assert_eq!(read.gap, None, "a damaged record is not a hole");
        assert!(!read.deferred);
    }

    /// Blocks the regression where a record stored under another position is admitted under the
    /// catalog position that selected it: a turn whose own index disagrees is refused and named.
    #[test]
    fn a_turn_whose_own_index_disagrees_with_its_catalog_entry_is_refused() {
        let temp = temp_root();
        let root = root_path(&temp);
        write_scope_session(&root, "session-a", &[0, 1, 2]);
        // The catalog places turn 2 at position 2, but the record stored there writes its own
        // index as 7 - a record that was moved or rewritten, not the one the catalog names.
        std::fs::write(
            turn_path_of(&root, "session-a", 2),
            serde_json::to_vec(&scope_turn("session-a", 7)).expect("the fixture turn serializes"),
        )
        .expect("write the mismatching fixture turn");

        let read = read_interval(&root, "session-a", None, 2, &interval_bounds(64));

        assert_eq!(
            read_indices(&read),
            vec![0, 1],
            "the mismatching turn is not admitted"
        );
        assert_eq!(read.unreadable.len(), 1, "it is named instead of dropped");
        assert_eq!(read.unreadable[0].turn_index, 2);
        assert_eq!(read.unreadable[0].turn_id, "session-a-turn-2");
        assert_eq!(read.gap, None);
        assert!(!read.deferred);
    }

    /// Blocks the regression where an interval read repairs, creates or marks something: a root
    /// that goes through a complete read, a page, a hole, a damaged record, a defer and a refusal
    /// is byte-for-byte the root it was.
    #[test]
    fn the_interval_read_writes_nothing() {
        let temp = temp_root();
        let root = root_path(&temp);
        write_scope_session(&root, "session-long", &indices(14));
        write_scope_session(&root, "session-hole", &[0, 1, 3]);
        write_scope_session(&root, "session-damaged", &[0, 1, 2]);
        std::fs::write(turn_path_of(&root, "session-damaged", 1), b"{ not json")
            .expect("corrupt the fixture turn");
        write_scope_session(&root, "session-reverted", &[0, 1, 2]);
        std::fs::write(
            revert_marker_path(&root, "session-reverted"),
            serde_json::to_vec(&serde_json::json!({
                "schemaVersion": SESSION_REVERT_SCHEMA_VERSION,
                "boundaryTurn": 1,
                "originalTurnEnd": 3,
                "phase": "staged",
            }))
            .expect("the fixture revert marker serializes"),
        )
        .expect("write the fixture revert marker");

        let before = tree_fingerprint(&root);
        let complete = read_interval(&root, "session-long", None, 13, &interval_bounds(64));
        assert_eq!(read_indices(&complete).len(), 14);
        assert_eq!(tree_fingerprint(&root), before, "a complete read writes nothing");

        let page = read_interval(
            &root,
            "session-long",
            Some(&point("session-long", 4)),
            9,
            &interval_bounds(64),
        );
        assert_eq!(read_indices(&page), vec![5, 6, 7, 8, 9]);
        assert_eq!(tree_fingerprint(&root), before, "a page writes nothing");

        let hole = read_interval(&root, "session-hole", None, 3, &interval_bounds(64));
        assert!(hole.gap.is_some());
        assert_eq!(tree_fingerprint(&root), before, "a hole read writes nothing");

        let damaged = read_interval(&root, "session-damaged", None, 2, &interval_bounds(64));
        assert_eq!(damaged.unreadable.len(), 1);
        assert_eq!(tree_fingerprint(&root), before, "a damaged read writes nothing");

        let deferred = read_interval(&root, "session-reverted", None, 2, &interval_bounds(0));
        assert!(deferred.deferred, "a zero-item bound admits nothing");
        assert_eq!(tree_fingerprint(&root), before, "a defer writes nothing");

        let refused = read_session_interval(
            &root,
            "session-missing",
            &session_provenance("session-missing"),
            None,
            &point("session-missing", 0),
            &interval_bounds(4),
        )
        .expect_err("an absent Session is refused");
        assert_eq!(refused, SourceReadError::SessionUnattributable);
        assert_eq!(tree_fingerprint(&root), before, "a refusal writes nothing");
    }

    /// Blocks the regression where an unattributable Session is read as an empty or partial one:
    /// every way a Session can fail this read's own checks refuses the whole Session instead.
    #[test]
    fn an_unattributable_session_is_refused_whole() {
        // `metadata.json` names another Session.
        let temp = temp_root();
        let root = root_path(&temp);
        write_scope_session(&root, "session-a", &[0]);
        std::fs::write(
            root.join("session-a").join("metadata.json"),
            metadata_document("session-b", 10),
        )
        .expect("write the mismatching metadata");
        assert_session_unattributable(&root, "session-a");

        // The turn catalog names another Session.
        let temp = temp_root();
        let root = root_path(&temp);
        write_scope_session(&root, "session-a", &[0]);
        std::fs::write(
            root.join("session-a").join("turn-catalog.json"),
            turn_catalog_document("session-b", &[0]),
        )
        .expect("write the mismatching catalog");
        assert_session_unattributable(&root, "session-a");

        // The metadata document is absent, so the Session cannot be placed in a workspace.
        let temp = temp_root();
        let root = root_path(&temp);
        write_scope_session(&root, "session-a", &[0]);
        std::fs::remove_file(root.join("session-a").join("metadata.json"))
            .expect("remove the fixture metadata");
        assert_session_unattributable(&root, "session-a");

        // The turn catalog is absent: that is the product's normal state, because the owner deletes
        // it as a cache and rebuilds it, so the Session stays attributable and its turn files are
        // the authority. (This case asserted the opposite before the fix, which was the defect.)
        let temp = temp_root();
        let root = root_path(&temp);
        write_scope_session(&root, "session-a", &[0]);
        std::fs::remove_file(root.join("session-a").join("turn-catalog.json"))
            .expect("remove the fixture turn catalog");
        let read = read_interval(&root, "session-a", None, 0, &interval_bounds(4));
        assert_eq!(read_indices(&read), vec![0]);
        let facts = read_session_scope_facts(&root).expect("the root is readable");
        assert_eq!(facts.sessions.len(), 1, "the listing attributes it");
        assert_eq!(facts.invalid_sessions, 0);

        // A revert marker this build cannot read, and the listing refuses the same Session.
        let temp = temp_root();
        let root = root_path(&temp);
        write_scope_session(&root, "session-a", &[0]);
        std::fs::write(revert_marker_path(&root, "session-a"), b"not json")
            .expect("write the unreadable fixture revert marker");
        assert_session_unattributable(&root, "session-a");
        let facts = read_session_scope_facts(&root).expect("the root is readable");
        assert!(facts.sessions.is_empty(), "the listing refuses it too");
        assert_eq!(facts.invalid_sessions, 1);

        // A Session directory that is simply not there, and one whose identifier is not usable.
        let temp = temp_root();
        let root = root_path(&temp);
        write_scope_session(&root, "session-a", &[0]);
        assert_session_unattributable(&root, "session-b");
        assert_session_unattributable(&root, "..");
    }

    /// Blocks the regression where a linked Session entry is followed: the link names a directory
    /// full of readable Session files, and none of them may become this workspace's input.
    #[test]
    fn a_linked_session_entry_is_refused_by_the_interval_read() {
        let temp = temp_root();
        let root = root_path(&temp);
        let outside_temp = temp_root();
        let outside = outside_temp.path().join("outside");
        std::fs::create_dir_all(&outside).expect("create the outside directory");
        write_session(&outside, "session-a", 10);
        write_turn_catalog(&outside, "session-a", &[0]);
        write_scope_turns(&outside, "session-a", &[0]);
        write_index(&root, &["session-a"], 1);
        assert!(
            link_directory(&outside.join("session-a"), &root.join("session-a")),
            "this machine cannot create a directory link without elevation, so the linked Session \
             path was not evaluated: the precondition of this test does not hold"
        );

        assert_session_unattributable(&root, "session-a");

        let facts = read_session_scope_facts(&root).expect("the root is readable");
        assert!(facts.sessions.is_empty(), "the listing refuses the link too");
        assert_eq!(facts.invalid_sessions, 1);
    }

    /// Blocks the regression where a fresh read treats a Session whose front was pruned as a hole
    /// at position 0: with nothing settled, the read starts at the first stored turn, exactly as
    /// the pager's own walk does.
    #[test]
    fn a_fresh_read_starts_at_the_first_stored_turn() {
        let temp = temp_root();
        let root = root_path(&temp);
        write_scope_session(&root, "session-a", &[3, 4, 5]);

        let read = read_interval(&root, "session-a", None, 5, &interval_bounds(64));

        assert_eq!(read_indices(&read), vec![3, 4, 5]);
        assert_eq!(
            read.gap, None,
            "an earlier position nobody stored is not a hole this read must stall on"
        );
        assert!(!read.deferred);
    }

    /// Blocks the regression where an empty Session is read as a hole at position 0 or as an
    /// unreadable record: it is simply nothing stored.
    #[test]
    fn an_empty_session_reads_as_nothing_stored() {
        let temp = temp_root();
        let root = root_path(&temp);
        write_scope_session(&root, "session-a", &[]);

        let read = read_interval(&root, "session-a", None, 0, &interval_bounds(64));

        assert!(read.turns.is_empty());
        assert_eq!(read.gap, None, "an empty Session has no hole to report");
        assert!(read.unreadable.is_empty());
        assert!(!read.deferred);
    }

    /// Blocks the regression where an interval that covers nothing still walks and reports a hole:
    /// a settled position at the frozen bound is an empty read, which is what lets a caller leave
    /// such an interval unsettled instead of failing it.
    #[test]
    fn an_interval_that_cannot_advance_reads_nothing() {
        let temp = temp_root();
        let root = root_path(&temp);
        write_scope_session(&root, "session-a", &indices(14));
        let settled = point("session-a", 13);

        let read = read_interval(&root, "session-a", Some(&settled), 13, &interval_bounds(64));

        assert!(read.turns.is_empty());
        assert_eq!(read.gap, None);
        assert!(read.unreadable.is_empty());
        assert!(!read.deferred);
    }

    /// Blocks the regression where an over-bound file is read as if it were a small one: the
    /// existing per-file cap applies to turn records too, and the refusal names the position.
    #[test]
    fn an_oversize_turn_file_is_named_as_unreadable() {
        let temp = temp_root();
        let root = root_path(&temp);
        write_scope_session(&root, "session-a", &[0, 1]);
        let oversize = MAX_FILE_BYTES as usize + 1;
        std::fs::write(
            turn_path_of(&root, "session-a", 1),
            vec![b'x'; oversize],
        )
        .expect("write the oversize fixture turn");

        let read = read_interval(&root, "session-a", None, 1, &interval_bounds(64));

        assert_eq!(read_indices(&read), vec![0]);
        assert_eq!(read.unreadable.len(), 1);
        assert_eq!(read.unreadable[0].turn_index, 1);
        assert_eq!(read.unreadable[0].turn_id, "session-a-turn-1");
        assert_eq!(read.gap, None);
    }

    /// Blocks the regression where one position holding two catalog records is read twice: the
    /// first record of a position is the one that position means, exactly as the pager's own
    /// index map decides.
    #[test]
    fn a_duplicated_catalog_position_reads_the_first_record_once() {
        let temp = temp_root();
        let root = root_path(&temp);
        write_scope_session(&root, "session-a", &[0, 0, 1]);

        let read = read_interval(&root, "session-a", None, 1, &interval_bounds(64));

        assert_eq!(
            read_indices(&read),
            vec![0, 1],
            "the duplicated position contributes one turn"
        );
        assert!(!read.deferred);
        assert_eq!(read.gap, None);
    }

    /// Blocks the regression a real user hit: a Session whose `turn-catalog.json` exists, names its
    /// own Session and carries an empty `entries` list was read as "this Session stores no turn at
    /// all", so a whole workspace of twelve such Sessions generated nothing while their turn files
    /// sat on disk. The catalog is a derived cache; the turn files are the authority.
    #[test]
    fn a_session_whose_catalog_names_no_turn_is_read_from_its_turn_files() {
        let temp = temp_root();
        let root = root_path(&temp);
        write_scope_session(&root, "session-a", &indices(3));
        write_turn_catalog(&root, "session-a", &[]);

        let before = tree_fingerprint(&root);
        let read = read_interval(&root, "session-a", None, 2, &interval_bounds(64));

        assert_eq!(read_indices(&read), vec![0, 1, 2]);
        assert_eq!(read.gap, None, "the stored turns are contiguous");
        assert!(read.unreadable.is_empty());
        assert!(!read.deferred);
        assert!(
            !read.stores_no_turn,
            "a Session with turn files does not store nothing"
        );
        assert_eq!(tree_fingerprint(&root), before, "the read writes nothing");
    }

    /// Blocks the same regression in the shape the product leaves behind on purpose: it deletes
    /// `turn-catalog.json` as a cache and rebuilds it, so a Session with no catalog is normal and
    /// its turns still have to be learnable.
    #[test]
    fn a_session_without_a_turn_catalog_is_read_from_its_turn_files() {
        let temp = temp_root();
        let root = root_path(&temp);
        write_scope_session(&root, "session-a", &indices(2));
        std::fs::remove_file(root.join("session-a").join("turn-catalog.json"))
            .expect("remove the cached fixture turn catalog");

        let read = read_interval(&root, "session-a", None, 1, &interval_bounds(64));

        assert_eq!(read_indices(&read), vec![0, 1]);
        assert_eq!(read.gap, None);
        assert!(read.unreadable.is_empty());
    }

    /// Blocks the regression where a degraded catalog decides the interval: one marked incomplete,
    /// or one whose total disagrees with what it lists, must not shorten what is read.
    #[test]
    fn an_incomplete_catalog_does_not_decide_the_interval() {
        let temp = temp_root();
        let root = root_path(&temp);
        write_scope_session(&root, "session-a", &indices(3));
        std::fs::write(
            root.join("session-a").join("turn-catalog.json"),
            turn_catalog_document_with("session-a", &[0], false, 3),
        )
        .expect("write the incomplete fixture catalog");

        let read = read_interval(&root, "session-a", None, 2, &interval_bounds(64));

        assert_eq!(
            read_indices(&read),
            vec![0, 1, 2],
            "the turn files decide the interval, not an incomplete catalog"
        );
        assert_eq!(read.gap, None, "no position is skipped");
        assert!(read.unreadable.is_empty());
    }

    /// Blocks the regression where a lost record in a Session whose `turns` directory is empty is
    /// answered as "this Session stores no turn".
    ///
    /// The owner prunes turn files before it refreshes the derived catalog, and a failed refresh
    /// only warns, so this state is reachable: the catalog still claims a record the files no longer
    /// hold. Answering emptiness there reproduces the very defect this read exists for - an empty
    /// answer with every diagnostic at zero - where the truth is `source_unreadable` with a named
    /// identity.
    #[test]
    fn an_emptied_turn_set_is_unreadable_when_the_catalog_still_claims_a_record() {
        let temp = temp_root();
        let root = root_path(&temp);
        write_scope_session(&root, "session-a", &[0]);
        std::fs::remove_dir_all(SessionStorageLayout::new(&root).turns_dir("session-a"))
            .expect("the fixture turn files are pruned");

        let read = read_interval(&root, "session-a", None, 0, &interval_bounds(64));

        assert!(
            !read.stores_no_turn,
            "a Session whose catalog claims a record is not an empty Session"
        );
        assert!(read.turns.is_empty(), "no turn record can be read");
        assert_eq!(read.unreadable.len(), 1, "the lost record is named");
        assert_eq!(read.unreadable[0].session_id, "session-a");
        assert_eq!(read.unreadable[0].turn_index, 0);
        assert_eq!(
            read.unreadable[0].turn_id, "session-a-turn-0",
            "the identity is the one the catalog can prove"
        );
        assert_eq!(read.gap, None, "a claimed record is not a hole");
    }

    /// The companion the rule above needs: a Session the owner reverted away entirely has no turn
    /// file either, and it must stay empty rather than becoming a fault. Its claimed positions are
    /// all hidden by the revert boundary, so nothing was lost - a whole pass must not collapse into
    /// `source_unreadable` because a user reverted every turn of a Session.
    #[test]
    fn a_fully_reverted_session_with_no_turn_files_stores_no_turn() {
        let temp = temp_root();
        let root = root_path(&temp);
        write_scope_session(&root, "session-a", &[0]);
        std::fs::remove_dir_all(SessionStorageLayout::new(&root).turns_dir("session-a"))
            .expect("the fixture turn files are pruned");
        std::fs::write(
            revert_marker_path(&root, "session-a"),
            serde_json::to_vec(&serde_json::json!({
                "schemaVersion": SESSION_REVERT_SCHEMA_VERSION,
                "boundaryTurn": 0,
                "originalTurnEnd": 1,
                "phase": "staged",
            }))
            .expect("the fixture revert marker serializes"),
        )
        .expect("write the fixture revert marker");

        let read = read_interval(&root, "session-a", None, 0, &interval_bounds(64));

        assert!(
            read.stores_no_turn,
            "a position the revert boundary hides was not lost"
        );
        assert!(read.unreadable.is_empty(), "nothing is unreadable");
        assert_eq!(read.gap, None);
    }

    /// Blocks the regression where a name the layout could never have written becomes a position:
    /// the enumeration accepts only the canonical `turn-{:04}.json`, so `turn-7.json` is not
    /// position 7. If it were, the read would open `turn-0007.json` - a file nobody wrote - and
    /// report a fabricated unreadable record for it.
    #[test]
    fn a_non_canonical_turn_file_name_is_not_a_position() {
        let temp = temp_root();
        let root = root_path(&temp);
        write_scope_session(&root, "session-a", &indices(7));
        let turns = SessionStorageLayout::new(&root).turns_dir("session-a");
        // Two names the layout could not have written, one of them for position 7.
        std::fs::write(turns.join("turn-7.json"), b"{}").expect("write a short-stem record");
        std::fs::write(turns.join("turn-007.json"), b"{}").expect("write a narrow-stem record");

        // The interval reaches position 7: a non-canonical name is no record there, so with no
        // catalog claim it is a hole rather than an unreadable position 7.
        let read = read_interval(&root, "session-a", None, 7, &interval_bounds(64));
        assert_eq!(read_indices(&read), indices(7));
        assert!(
            read.unreadable.is_empty(),
            "no position is invented from a name the layout does not own"
        );
        assert_eq!(
            read.gap.as_ref().map(|gap| gap.turn_index),
            Some(7),
            "the missing canonical name is a hole, not a record"
        );

        // And a claimed position whose canonical file is missing is still a lost record, so the rule
        // above cannot be satisfied by ignoring claims.
        write_turn_catalog(&root, "session-a", &indices(8));
        let read = read_interval(&root, "session-a", None, 7, &interval_bounds(64));
        assert_eq!(read_indices(&read), indices(7));
        assert_eq!(
            read.unreadable.len(),
            1,
            "the claim makes position 7 a lost record"
        );
        assert_eq!(read.unreadable[0].turn_index, 7);
        assert_eq!(read.unreadable[0].turn_id, "session-a-turn-7");
        assert_eq!(read.gap, None);
    }

    /// Blocks the regression where one Session's `turns` directory decides how much work a pass
    /// does: the enumeration is finite, and crossing the ceiling is a named fault rather than a
    /// truncated walk that looks complete.
    #[test]
    fn the_turn_enumeration_is_bounded_and_refuses_loudly() {
        let temp = temp_root();
        let root = root_path(&temp);
        write_scope_session(&root, "session-a", &indices(3));
        let bounds = interval_bounds(64);

        let at_bound = session_turn_positions_up_to(
            &SessionStorageLayout::new(&root),
            "session-a",
            3,
        )
        .expect("a directory at the ceiling is readable");
        assert_eq!(at_bound, vec![0, 1, 2]);
        let read = read_interval(&root, "session-a", None, 2, &bounds);
        assert_eq!(read_indices(&read), vec![0, 1, 2]);

        let over = session_turn_positions_up_to(
            &SessionStorageLayout::new(&root),
            "session-a",
            2,
        )
        .expect_err("one record past the ceiling is a fault");
        assert_eq!(over, SourceReadError::SessionSourceInconsistent);
        assert_eq!(over.as_str(), "session_source_inconsistent");
    }

    /// Blocks the regression where a lost turn record is reported as a hole, and the companion
    /// error of reporting a genuine hole as a lost record.
    ///
    /// The two must differ, because the caller owes a different answer to each. A position the
    /// Session's own catalog claims and the turn files do not hold is a record that **existed and
    /// was lost**: it is named as unreadable, so the pass reports `source_unreadable` and a human
    /// can see which turn went missing. A position nobody claims is a hole - the source is simply
    /// not contiguous - and the caller must not settle past it, but there is no record to name and
    /// nothing to report: treating that as unreadable would blame the store for a gap, and treating
    /// the lost record as a hole would leave the pass stalled on it forever with no diagnostic.
    #[test]
    fn a_claimed_turn_that_is_missing_is_unreadable_and_a_hole_stays_a_gap() {
        // Claimed by the catalog, absent from the turn files.
        let temp = temp_root();
        let root = root_path(&temp);
        write_scope_session(&root, "session-a", &[0, 1]);
        // The catalog still claims position 2, and no turn file holds it.
        write_turn_catalog(&root, "session-a", &[0, 1, 2]);
        let read = read_interval(&root, "session-a", None, 2, &interval_bounds(64));
        assert_eq!(
            read_indices(&read),
            vec![0, 1],
            "the walk stops in front of the lost record instead of jumping it"
        );
        assert_eq!(
            read.unreadable.len(),
            1,
            "the lost record is named, not silently crossed"
        );
        assert_eq!(read.unreadable[0].session_id, "session-a");
        assert_eq!(read.unreadable[0].turn_index, 2);
        assert_eq!(
            read.unreadable[0].turn_id, "session-a-turn-2",
            "the identity is the one the catalog can prove"
        );
        assert_eq!(read.gap, None, "a claimed record is never a hole");

        // Nobody claims the missing position.
        let temp = temp_root();
        let root = root_path(&temp);
        write_scope_session(&root, "session-hole", &[0, 1, 3]);
        let read = read_interval(&root, "session-hole", None, 3, &interval_bounds(64));
        assert_eq!(read_indices(&read), vec![0, 1]);
        assert!(
            read.unreadable.is_empty(),
            "a hole is not a record that could not be read"
        );
        assert_eq!(
            read.gap.as_ref().map(|gap| gap.turn_index),
            Some(2),
            "the unclaimed position is the hole the caller must not settle past"
        );
        assert_eq!(
            read.gap.as_ref().map(|gap| gap.turn_id.as_str()),
            Some(""),
            "a hole carries no turn id, because nothing named it"
        );
    }

    /// Blocks the regression where a catalog that disagrees with the turn files is believed: an
    /// entry the files do not hold must not be read, a stored turn the catalog omits must not be
    /// skipped, and neither is a hole or an unreadable record.
    #[test]
    fn a_catalog_that_disagrees_with_the_turn_files_does_not_decide_the_interval() {
        // The catalog names a position no file holds.
        let temp = temp_root();
        let root = root_path(&temp);
        write_scope_session(&root, "session-a", &[0, 1, 2]);
        write_turn_catalog(&root, "session-a", &[0, 1, 2, 3]);
        let read = read_interval(&root, "session-a", None, 2, &interval_bounds(64));
        assert_eq!(read_indices(&read), vec![0, 1, 2]);
        assert!(
            read.unreadable.is_empty(),
            "a stale entry is not a record to read"
        );
        assert_eq!(
            read.gap, None,
            "position 3 was never stored, so it is outside this interval"
        );

        // The catalog omits a turn the files hold.
        let temp = temp_root();
        let root = root_path(&temp);
        write_scope_session(&root, "session-a", &[0, 1, 2]);
        write_turn_catalog(&root, "session-a", &[0, 2]);
        let read = read_interval(&root, "session-a", None, 2, &interval_bounds(64));
        assert_eq!(read_indices(&read), vec![0, 1, 2], "nothing is skipped");
        assert_eq!(read.gap, None);

        // The catalog names the right positions in the wrong order and twice.
        let temp = temp_root();
        let root = root_path(&temp);
        write_scope_session(&root, "session-a", &[0, 1, 2]);
        write_turn_catalog(&root, "session-a", &[2, 0, 0, 1]);
        let read = read_interval(&root, "session-a", None, 2, &interval_bounds(64));
        assert_eq!(
            read_indices(&read),
            vec![0, 1, 2],
            "the turn files are walked in their own ascending order"
        );
    }

    /// Blocks the regression where a `turns` entry this build cannot enumerate is read as "no turn
    /// at all": that is a fault the pass must name, never a silent empty Session.
    #[test]
    fn a_turns_entry_that_is_not_a_directory_is_a_source_fault() {
        let temp = temp_root();
        let root = root_path(&temp);
        write_scope_session(&root, "session-a", &[0]);
        let turns = SessionStorageLayout::new(&root).turns_dir("session-a");
        std::fs::remove_dir_all(&turns).expect("remove the fixture turns directory");
        std::fs::write(&turns, b"not a directory").expect("write a file where turns belong");

        let fault = read_session_interval(
            &root,
            "session-a",
            &session_provenance("session-a"),
            None,
            &point("session-a", 0),
            &interval_bounds(64),
        )
        .expect_err("an unenumerable turn set is a fault");

        assert_eq!(fault, SourceReadError::SessionSourceInconsistent);
        assert_eq!(fault.as_str(), "session_source_inconsistent");
    }

    /// Blocks the regression where a linked `turns` directory is followed: the link points at a
    /// directory full of readable turn records, and none of them may become this workspace's input.
    #[test]
    fn a_linked_turns_directory_is_a_source_fault_and_is_never_followed() {
        let temp = temp_root();
        let root = root_path(&temp);
        write_scope_session(&root, "session-a", &[0]);
        let outside_temp = temp_root();
        let outside = outside_temp.path().join("outside-turns");
        std::fs::create_dir_all(&outside).expect("create the outside turns directory");
        let layout = SessionStorageLayout::new(&root);
        let turns = layout.turns_dir("session-a");
        std::fs::remove_dir_all(&turns).expect("remove the fixture turns directory");
        assert!(
            link_directory(&outside, &turns),
            "this machine cannot create a directory link without elevation, so the linked turns \
             path was not evaluated: the precondition of this test does not hold"
        );

        let fault = read_session_interval(
            &root,
            "session-a",
            &session_provenance("session-a"),
            None,
            &point("session-a", 0),
            &interval_bounds(64),
        )
        .expect_err("a linked turn set is a fault");

        assert_eq!(fault, SourceReadError::SessionSourceInconsistent);
    }

    /// Blocks the regression where a name the layout does not own is read as a turn position: only
    /// `turn-<digits>.json` is a record, everything else in `turns` is ignored, and an unrelated
    /// name that happens to be a link is not followed.
    #[test]
    fn an_unrelated_file_in_the_turns_directory_is_ignored() {
        let temp = temp_root();
        let root = root_path(&temp);
        write_scope_session(&root, "session-a", &indices(2));
        let turns = SessionStorageLayout::new(&root).turns_dir("session-a");
        std::fs::write(turns.join("notes.txt"), b"not a turn").expect("write a note");
        std::fs::write(turns.join("turn-abc.json"), b"{}").expect("write a misnamed document");
        std::fs::write(turns.join("turn-.json"), b"{}").expect("write an empty stem");
        std::fs::write(turns.join("turn-0007.json.bak"), b"{}").expect("write a backup");
        std::fs::create_dir_all(turns.join("turn-0009.json"))
            .expect("a directory named like a record is still not a record");

        let read = read_interval(&root, "session-a", None, 1, &interval_bounds(64));

        assert_eq!(read_indices(&read), vec![0, 1]);
        assert_eq!(read.gap, None);
        assert!(
            read.unreadable.is_empty(),
            "no unrelated name becomes a position to read"
        );
    }

    /// Blocks the regression where a Session that genuinely stores nothing is reported as a fault:
    /// no `turns` directory at all is `no turn`, and that is what a pass turns into `no_input`.
    #[test]
    fn a_session_with_no_turns_directory_stores_no_turn() {
        let temp = temp_root();
        let root = root_path(&temp);
        write_scope_session(&root, "session-a", &[]);

        let read = read_interval(&root, "session-a", None, 0, &interval_bounds(64));

        assert!(read.turns.is_empty());
        assert!(
            read.stores_no_turn,
            "an absent turns directory is a Session that stores no turn"
        );
        assert_eq!(read.gap, None, "nothing stored is not a hole");
    }

    /// Blocks the regression where the reader and the pager's freeze disagree about one interval:
    /// over the same stored turns, the bound the freeze names has to be exactly the bound the read
    /// covers, or a page can never be accepted.
    #[test]
    fn the_reader_covers_the_bound_the_freeze_names() {
        let temp = temp_root();
        let root = root_path(&temp);
        let stored = indices(6);
        write_scope_session(&root, "session-a", &stored);
        let in_memory: Vec<DialogTurnData> = stored
            .iter()
            .map(|index| scope_turn("session-a", *index))
            .collect();
        let bounds = interval_bounds(3);

        let upper = freeze_upper_bound(&in_memory, None, &cursor_bounds(&bounds))
            .expect("a Session with turns has a bound");
        assert_eq!(
            upper.turn_index, 2,
            "the fixture makes the item bound the binding one"
        );

        let read = read_interval(
            &root,
            "session-a",
            None,
            upper.turn_index,
            &interval_bounds(3),
        );
        assert!(
            !read.deferred,
            "the read must cover the bound the freeze named"
        );
        assert_eq!(read_indices(&read), vec![0, 1, 2]);
        assert_eq!(read_indices(&read).last().copied(), Some(upper.turn_index));

        let page = page_batch(
            &read.turns,
            &session_provenance("session-a"),
            None,
            &upper,
            &cursor_bounds(&bounds),
        )
        .expect("a bound the freeze named is a readable interval");
        assert!(page.reached_upper, "the page must reach that bound");
        assert_eq!(page.stopped_before_gap, None);
        assert_eq!(
            page.items.len(),
            3,
            "every fixture turn of the interval is eligible input"
        );
    }

    /// Blocks the regression where the reader and the pager name a hole differently: one hole in
    /// one stored Session is one identity both sides use, or a caller can never tell the pager's
    /// stop from the read's.
    #[test]
    fn the_reader_and_the_pager_name_the_same_gap() {
        let temp = temp_root();
        let root = root_path(&temp);
        write_scope_session(&root, "session-a", &[0, 1, 3]);
        let bounds = interval_bounds(64);

        let read = read_interval(&root, "session-a", None, 3, &bounds);
        let gap = read.gap.clone().expect("the hole is named");

        let page = page_batch(
            &read.turns,
            &session_provenance("session-a"),
            None,
            &point("session-a", 3),
            &cursor_bounds(&bounds),
        )
        .expect("the interval is readable");

        assert_eq!(
            page.stopped_before_gap,
            Some(gap),
            "the pager and the reader must name one hole"
        );
        assert!(
            !page.reached_upper,
            "a page that stopped at a hole covers nothing"
        );
    }

    /// Asserts one Session is refused whole by the interval read, with the same code every time.
    fn assert_session_unattributable(root: &Path, session_id: &str) {
        let error = read_session_interval(
            root,
            session_id,
            &session_provenance(session_id),
            None,
            &point(session_id, 0),
            &interval_bounds(4),
        )
        .expect_err("the Session must be refused whole");
        assert_eq!(error, SourceReadError::SessionUnattributable);
        assert_eq!(error.as_str(), "session_unattributable");
    }

    /// Blocks the regression where a Session that was never reverted starts losing turns: with
    /// no marker, every catalog turn of the interval is still returned, and the read writes
    /// nothing.
    #[test]
    fn a_missing_revert_marker_keeps_every_catalog_turn() {
        let temp = temp_root();
        let root = root_path(&temp);
        write_scope_session(&root, "session-a", &[0, 1, 2]);

        let before = tree_fingerprint(&root);
        let read = read_interval(&root, "session-a", None, 2, &interval_bounds(64));
        let facts = read_session_scope_facts(&root).expect("the fixture root is readable");

        assert_eq!(read_indices(&read), vec![0, 1, 2]);
        assert!(!read.deferred);
        assert_eq!(facts.invalid_sessions, 0);
        assert_eq!(tree_fingerprint(&root), before, "the read writes nothing");
    }

    /// Blocks the regression where an unreadable revert marker is treated as "never reverted".
    /// The owner refuses the Session in that state, and guessing would either admit a reverted
    /// turn or drop a visible one, so no Session may be produced for that id.
    #[test]
    fn a_revert_marker_this_build_cannot_read_yields_no_session() {
        for marker in [
            b"not json".to_vec(),
            br#"{"schemaVersion":2,"boundaryTurn":0}"#.to_vec(),
            br#"{"schemaVersion":1}"#.to_vec(),
        ] {
            let temp = temp_root();
            let root = root_path(&temp);
            write_scope_session(&root, "session-a", &[0, 1]);
            std::fs::write(revert_marker_path(&root, "session-a"), &marker)
                .expect("write the fixture revert marker");

            let facts = read_session_scope_facts(&root).expect("the fixture root is readable");

            assert!(
                facts.sessions.is_empty(),
                "marker {:?} must yield no Session",
                String::from_utf8_lossy(&marker)
            );
            assert_eq!(
                facts.invalid_sessions, 1,
                "the refused Session must stay visible as invalid"
            );
        }
    }

    /// Pins the two facts of the owner's revert marker that this reader duplicates: its schema
    /// version and its camelCase field names. Only compiled with the owner module, which is the
    /// build that can disagree.
    #[cfg(feature = "agent-runtime")]
    #[test]
    fn the_revert_boundary_reader_matches_the_owner_state_shape() {
        use crate::agentic::session::revert::{
            SessionRevertPhase, SessionRevertState,
            SESSION_REVERT_SCHEMA_VERSION as OWNER_REVERT_SCHEMA_VERSION,
        };

        assert_eq!(
            SESSION_REVERT_SCHEMA_VERSION, OWNER_REVERT_SCHEMA_VERSION,
            "the local version must track the owner's"
        );

        let temp = temp_root();
        let root = root_path(&temp);
        write_scope_session(&root, "session-a", &[0, 1, 2, 3, 4]);
        let owner_state = SessionRevertState {
            schema_version: OWNER_REVERT_SCHEMA_VERSION,
            boundary_turn: 4,
            original_turn_end: 5,
            phase: SessionRevertPhase::Staged,
            workspace_checkpoint: Vec::new(),
        };
        std::fs::write(
            revert_marker_path(&root, "session-a"),
            serde_json::to_vec(&owner_state).expect("the owner state serializes"),
        )
        .expect("write the owner-shaped revert marker");

        let read = read_interval(&root, "session-a", None, 4, &interval_bounds(64));

        assert_eq!(
            read_indices(&read),
            vec![0, 1, 2, 3],
            "an owner-written marker must be read with the same boundary"
        );
        assert_eq!(read.gap, None);
        assert!(!read.deferred);
    }

    #[test]
    fn the_source_never_names_a_write_api() {
        let source = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/src/service/workspace_intelligence/session_source.rs"
        ))
        .expect("the module source is readable");
        // Only the production part is scanned: the test module writes its own fixtures.
        let production = source
            .split("#[cfg(test)]")
            .next()
            .expect("the production part precedes the test module");
        let code: String = production
            .lines()
            .filter(|line| !line.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        for token in [
            "fs::write",
            "create_dir",
            "OpenOptions",
            "remove_file",
            "FileLock",
            "indexed_metadata_snapshot",
            "tokio::spawn",
            "SystemTime::now",
        ] {
            assert!(
                !code.contains(token),
                "the read-only source must not name `{token}`"
            );
        }
    }
}
