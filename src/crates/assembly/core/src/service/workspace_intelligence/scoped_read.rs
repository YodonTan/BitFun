//! Scoped workspace intelligence read contract (WP2.1).
//!
//! This module is the pure half of one decision: given a workspace and its
//! derived tier, may the prompt builder read workspace-scoped cognition content
//! for that workspace, and what does the rendered memory section look like.
//!
//! # What this module is
//!
//! It owns five facts and no behavior beyond them: whether a tier permits the
//! read, the narrow entry shape a read would return, the typed diagnostics of a
//! read that returned nothing, the typed reasons a record outside the reader's
//! partition is refused, and the rendering of a non-empty entry list.
//!
//! It performs no IO, reads no clock, writes no log line, and touches no store.
//! The IO half lives in `scoped_read_io`, which resolves the persisted host anchor
//! and reads this host's cognition partition; both halves stay apart so the
//! decision can be tested without a filesystem.
//!
//! # What a permitted read returns
//!
//! The eligible content of this workspace's own v2 partition, projected into
//! [`ScopedMemoryEntry`] and bounded by the injection limits of
//! [`super::entries_contract`]. A v2 partition whose rows are all inactive,
//! expired, shared or a commitment without a validity bound answers
//! [`ScopedReadDiagnostic::NoEligibleEntries`] and no entries. A v1 partition is
//! the explicit degraded case: it holds the partition state only and no content
//! table, so the IO half answers
//! [`ScopedReadDiagnostic::PartitionV1NoContent`] and never upgrades the record to
//! read it. An empty read never falls back to the legacy global memory files: a
//! permitted scoped read that finds nothing injects nothing, because mixing another
//! workspace's content into this workspace's prompt is exactly what the scoped read
//! exists to prevent.
//!
//! The global `memories.use_memories` switch still gates the section: a permitted
//! tier is necessary but not sufficient, and this contract never overrides the
//! user's global switch.
//!
//! # Cross-partition reads
//!
//! This phase has no cross-partition read path. [`explain_visibility`] answers
//! with the reason a record outside the reader's partition, or a share without
//! owner authorization, is refused, so a caller that must answer "unsupported"
//! gets a typed code instead of an empty list that could be mistaken for "there is
//! nothing here".
//!
//! # Remote scenarios
//!
//! This contract is workspace-local. A remote workspace is out of scope here, and
//! the caller keeps the legacy path for it rather than reading a controller-side
//! directory: the remote decision is made by the existing remote-execution gate,
//! not by this module.

use super::cognition::{CognitionKind, CognitionRevision, CognitionVisibility};
use super::entries_contract::kind_code;
use super::mode::{tier_permits_scoped_read, WorkspaceIntelligenceTier};

/// The scoped read decision of one workspace.
///
/// `workspace_id` is the caller's stable workspace identifier, never a path and
/// never a scope key: the scope is an opaque storage identity derived by the IO
/// half, and it must not travel in a prompt-facing structure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ScopedMemoryReadContext {
    /// Stable workspace identifier this read would be scoped to.
    pub(crate) workspace_id: String,
    /// Derived tier the decision was made from.
    pub(crate) tier: WorkspaceIntelligenceTier,
}

impl ScopedMemoryReadContext {
    /// True when this context permits reading scoped cognition content.
    ///
    /// `false` means the caller keeps the legacy path unchanged; it never means
    /// "read the global memory summary instead".
    pub(crate) fn permits_scoped_read(&self) -> bool {
        tier_permits_scoped_read(self.tier)
    }
}

/// One narrow cognition record a scoped read would carry into the prompt.
///
/// It keeps the three fields a prompt needs — the record kind, the rendered text and
/// the revision the reader saw — plus one fact about the section it belongs to, and
/// nothing else. A record identifier stays out on purpose, because the prompt text
/// is not a place to expose storage identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ScopedMemoryEntry {
    /// Which cognition axis this record belongs to.
    pub(crate) kind: CognitionKind,
    /// The record text as the owner stored it.
    pub(crate) text: String,
    /// Revision the reader observed.
    pub(crate) revision: CognitionRevision,
    /// How many further injection-eligible records the section bound left out after
    /// this entry.
    ///
    /// Only the last entry of a bounded section carries a non-zero value, and
    /// [`super::entries_contract::project_for_injection`] is the only producer, so a
    /// zero on every entry means the list is the complete eligible set. The count is
    /// not printed per entry: [`render_scoped_memory_reminder`] sums it once to say
    /// how many records the section shows out of how many exist.
    pub(crate) omitted_after: usize,
}

/// Why a permitted scoped read produced no entries.
///
/// A diagnostic is an outcome, not an error: the caller injects nothing and says
/// which fact it was missing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum ScopedReadDiagnostic {
    /// The workspace has no cognition partition record yet.
    PartitionAbsent,
    /// The partition exists but is at the v1 shape, which holds no content.
    PartitionV1NoContent,
    /// The partition exists and holds content, but no entry of it may be injected
    /// right now.
    NoEligibleEntries,
    /// This host could not turn the workspace id into a scope: no persisted
    /// anchor, an unusable host key, or a blank workspace id.
    ScopeUnavailable,
    /// The partition exists but could not be read this time.
    PartitionUnavailable,
}

impl ScopedReadDiagnostic {
    /// Stable machine-readable code for logs and diagnostics.
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::PartitionAbsent => "partition_absent",
            Self::PartitionV1NoContent => "partition_v1_no_content",
            Self::NoEligibleEntries => "no_eligible_entries",
            Self::ScopeUnavailable => "scope_unavailable",
            Self::PartitionUnavailable => "partition_unavailable",
        }
    }
}

/// Why a cognition record is not readable from a partition.
///
/// Stable codes only: a refusal never echoes a stored value, a scope, a path or a
/// record id, so it is safe to log and safe to hand to a caller that must answer
/// "unsupported" without leaking what it could not read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum WorkspaceIntelligenceScopeRefusal {
    /// The record belongs to another partition and no cross-partition read path
    /// exists in this phase.
    CrossPartitionRead,
    /// The record declares an explicit shared scope, but no owner authorization
    /// entry exists yet, so the share is not honored.
    ExplicitSharedNotAuthorized,
}

impl WorkspaceIntelligenceScopeRefusal {
    /// Stable machine-readable code for logs and diagnostics.
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::CrossPartitionRead => "cross_partition_read",
            Self::ExplicitSharedNotAuthorized => "explicit_shared_not_authorized",
        }
    }
}

/// Explains visibility the way [`super::cognition::visible_in`] decides it, but
/// returns the reason instead of a bare boolean.
///
/// A read inside the record's own partition is the only allowed case, and it is
/// allowed for both visibilities: a record the owner shared explicitly is still a
/// record of this partition. Everything from another partition is a refusal, and
/// the reason distinguishes "this phase has no cross-partition read path" from
/// "the declared share carries no owner authorization". Because this phase adds no
/// cross-partition read path, a refusal is the only outcome a cross-partition
/// reader can get.
pub(crate) fn explain_visibility(
    visibility: &CognitionVisibility,
    reader_partition: &str,
    record_partition: &str,
) -> Result<(), WorkspaceIntelligenceScopeRefusal> {
    if reader_partition == record_partition {
        return Ok(());
    }
    match visibility {
        CognitionVisibility::Partition => {
            Err(WorkspaceIntelligenceScopeRefusal::CrossPartitionRead)
        }
        CognitionVisibility::ExplicitShared { .. } => {
            Err(WorkspaceIntelligenceScopeRefusal::ExplicitSharedNotAuthorized)
        }
    }
}

/// Renders the memory section for a non-empty entry list.
///
/// `None` for an empty list is the whole contract today: a scoped read with no
/// entries injects no section. The text names the workspace so a reader can tell
/// which scope the records belong to.
///
/// The completeness sentence follows what the section actually carries. When no
/// entry reports an omitted tail, the list is the complete eligible set and the
/// section says so. When the projection bound left records out
/// ([`super::entries_contract::MAX_INJECTED_ENTRIES`] or
/// [`super::entries_contract::MAX_INJECTED_TOTAL_CHARS`]), the section states how
/// many of how many records it shows instead, so a model is never told a bounded
/// list is complete.
///
/// The revision travels in the entry but is deliberately not printed: the version
/// is storage metadata, and putting it in a prompt would invite a model to reason
/// about it.
pub(crate) fn render_scoped_memory_reminder(
    entries: &[ScopedMemoryEntry],
    workspace_id: &str,
) -> Option<String> {
    if entries.is_empty() {
        return None;
    }

    let omitted: usize = entries.iter().map(|entry| entry.omitted_after).sum();
    let mut rendered = String::from("## Memory\n\n");
    rendered.push_str(&format!("Scoped workspace records for `{workspace_id}`. "));
    if omitted == 0 {
        rendered.push_str(concat!(
            "These records are the complete scoped set for this workspace; ",
            "do not assume records from other workspaces.\n\n"
        ));
    } else {
        // The bound dropped rows before this call, so the section states what it
        // shows instead of claiming to be the whole scoped set.
        let shown = entries.len();
        let total = shown + omitted;
        rendered.push_str(&format!(
            concat!(
                "Showing {} of {} records for this workspace: ",
                "the section bound left {} further record(s) out, so this list is ",
                "not the complete scoped set. Do not assume records from other workspaces.\n\n"
            ),
            shown, total, omitted,
        ));
    }
    for entry in entries {
        rendered.push_str(&format!(
            "- [{}] {}\n",
            kind_code(entry.kind),
            entry.text.trim()
        ));
    }

    Some(rendered.trim_end().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(kind: CognitionKind, text: &str, revision: u64) -> ScopedMemoryEntry {
        ScopedMemoryEntry {
            kind,
            text: text.to_string(),
            revision: CognitionRevision::new(revision),
            omitted_after: 0,
        }
    }

    #[test]
    fn only_a_switch_on_tier_permits_the_read() {
        let off = ScopedMemoryReadContext {
            workspace_id: "workspace-a".to_string(),
            tier: WorkspaceIntelligenceTier::Off,
        };
        let baseline = ScopedMemoryReadContext {
            workspace_id: "workspace-a".to_string(),
            tier: WorkspaceIntelligenceTier::Baseline,
        };
        let intelligent = ScopedMemoryReadContext {
            workspace_id: "workspace-a".to_string(),
            tier: WorkspaceIntelligenceTier::Intelligent,
        };

        assert!(!off.permits_scoped_read());
        assert!(baseline.permits_scoped_read());
        assert!(intelligent.permits_scoped_read());
    }

    #[test]
    fn an_empty_entry_list_renders_nothing() {
        assert_eq!(render_scoped_memory_reminder(&[], "workspace-a"), None);
    }

    #[test]
    fn a_non_empty_entry_list_names_the_workspace_and_every_entry() {
        let entries = vec![
            entry(CognitionKind::Goal, "ship the scoped read", 3),
            entry(CognitionKind::Knowledge, "the partition is v1", 1),
        ];

        let reminder =
            render_scoped_memory_reminder(&entries, "workspace-a").expect("a section renders");

        assert!(reminder.starts_with("## Memory"));
        assert!(reminder.contains("workspace-a"));
        assert!(reminder.contains("[goal] ship the scoped read"));
        assert!(reminder.contains("[knowledge] the partition is v1"));
        assert!(
            reminder.contains("These records are the complete scoped set for this workspace"),
            "an unbounded section states the complete set: {reminder}"
        );
        assert!(!reminder.contains("revision"));
        assert!(!reminder.ends_with('\n'));
    }

    /// A bounded section never claims to be the complete scoped set: the projection
    /// drops the over-limit tail before rendering, so only the count can say what the
    /// rendered list leaves out.
    #[test]
    fn a_bounded_section_states_how_many_of_how_many_records_it_shows() {
        use super::super::entries_contract::{
            project_for_injection, InjectionSkip, StoredEntryProjection, MAX_INJECTED_ENTRIES,
        };

        // One eligible record more than the section may carry, so the entry bound is
        // the only reason a record stays out.
        let stored = (0..=MAX_INJECTED_ENTRIES)
            .map(|index| StoredEntryProjection {
                kind: "goal".to_string(),
                state: "active".to_string(),
                visibility: "partition".to_string(),
                authority: "human".to_string(),
                statement: format!("record {index}"),
                revision: 1,
                valid_until_unix_ms: None,
            })
            .collect::<Vec<_>>();
        assert_eq!(
            stored.len(),
            33,
            "the fixture assumes the current entry bound: {MAX_INJECTED_ENTRIES}"
        );

        let (entries, skipped) = project_for_injection(&stored, 1_000);
        assert_eq!(entries.len(), MAX_INJECTED_ENTRIES);
        assert_eq!(skipped, vec![InjectionSkip::EntryLimitExceeded]);

        let reminder =
            render_scoped_memory_reminder(&entries, "workspace-a").expect("a section renders");

        assert!(
            !reminder.contains("complete scoped set for this workspace"),
            "a bounded section must not claim to be complete: {reminder}"
        );
        assert!(
            reminder.contains(&format!(
                "Showing {MAX_INJECTED_ENTRIES} of {} records for this workspace",
                MAX_INJECTED_ENTRIES + 1
            )),
            "the section must state how many of how many records it shows: {reminder}"
        );
        assert_eq!(
            reminder.matches("- [goal]").count(),
            MAX_INJECTED_ENTRIES,
            "every entry of the bounded list is still rendered"
        );
    }

    #[test]
    fn every_cognition_kind_has_a_stable_code() {
        for (kind, code) in [
            (CognitionKind::Goal, "goal"),
            (CognitionKind::Knowledge, "knowledge"),
            (CognitionKind::Relation, "relation"),
            (CognitionKind::Commitment, "commitment"),
            (CognitionKind::Action, "action"),
            (CognitionKind::Gap, "gap"),
        ] {
            assert_eq!(kind_code(kind), code);
        }
    }

    #[test]
    fn diagnostic_codes_are_stable() {
        assert_eq!(
            ScopedReadDiagnostic::PartitionAbsent.as_str(),
            "partition_absent"
        );
        assert_eq!(
            ScopedReadDiagnostic::PartitionV1NoContent.as_str(),
            "partition_v1_no_content"
        );
        assert_eq!(
            ScopedReadDiagnostic::NoEligibleEntries.as_str(),
            "no_eligible_entries"
        );
        assert_eq!(
            ScopedReadDiagnostic::ScopeUnavailable.as_str(),
            "scope_unavailable"
        );
        assert_eq!(
            ScopedReadDiagnostic::PartitionUnavailable.as_str(),
            "partition_unavailable"
        );
    }

    #[test]
    fn a_same_partition_read_is_allowed_for_every_visibility() {
        let shared = CognitionVisibility::ExplicitShared {
            scope: "team".to_string(),
            authorization_source: "owner".to_string(),
        };

        assert_eq!(
            explain_visibility(&CognitionVisibility::Partition, "p1", "p1"),
            Ok(())
        );
        assert_eq!(explain_visibility(&shared, "p1", "p1"), Ok(()));
    }

    #[test]
    fn a_cross_partition_read_is_refused_with_a_typed_reason() {
        let shared = CognitionVisibility::ExplicitShared {
            scope: "team".to_string(),
            authorization_source: "owner".to_string(),
        };

        assert_eq!(
            explain_visibility(&CognitionVisibility::Partition, "p2", "p1"),
            Err(WorkspaceIntelligenceScopeRefusal::CrossPartitionRead)
        );
        // A declared share is still not honored without owner authorization.
        assert_eq!(
            explain_visibility(&shared, "p2", "p1"),
            Err(WorkspaceIntelligenceScopeRefusal::ExplicitSharedNotAuthorized)
        );
    }

    #[test]
    fn scope_refusal_codes_are_stable() {
        assert_eq!(
            WorkspaceIntelligenceScopeRefusal::CrossPartitionRead.as_str(),
            "cross_partition_read"
        );
        assert_eq!(
            WorkspaceIntelligenceScopeRefusal::ExplicitSharedNotAuthorized.as_str(),
            "explicit_shared_not_authorized"
        );
    }

    #[test]
    fn explain_visibility_agrees_with_the_boolean_visibility_rule() {
        let shared = CognitionVisibility::ExplicitShared {
            scope: "team".to_string(),
            authorization_source: "owner".to_string(),
        };
        for visibility in [CognitionVisibility::Partition, shared] {
            for (reader, record) in [("p1", "p1"), ("p1", "p2"), ("p2", "p1")] {
                let allowed = explain_visibility(&visibility, reader, record).is_ok();
                let visible = super::super::cognition::visible_in(&visibility, reader, record);
                assert_eq!(
                    allowed, visible,
                    "explanation must agree with visible_in for reader={reader} record={record}"
                );
            }
        }
    }
}
