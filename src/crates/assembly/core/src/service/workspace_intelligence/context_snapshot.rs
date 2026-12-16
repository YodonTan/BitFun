//! The shared baseline snapshot (WP4.0b-2 / 52B): one bounded, immutable version of what every
//! session of one owner, one workspace and one authorization view may share.
//!
//! # What a snapshot is
//!
//! Four kinds of content, and nothing else: the role catalog with the public duties and boundaries,
//! the slow project cognition baseline (L1), the catalog of rules, Skills and knowledge, and a
//! bounded set of session summaries. It is built once from facts a caller already read, it is never
//! mutated afterwards, and a new version is a new snapshot.
//!
//! # What it never carries
//!
//! - No detailed role template, no tool list and no permission conclusion: ① is the same bytes for
//!   every admitted role of one family, and the role a run activates belongs to its session tail.
//! - No rule body, no rule source version and no knowledge body: the catalog says what exists, the
//!   rule projection stays with its own owner, and knowledge bodies arrive through retrieval later.
//! - No session-private material: the role, the goal, the branch, the increments and the recall
//!   records of one session never enter a shared baseline.
//! - No cognition in the system prompt: the L1 baseline is its own segment, never ①.
//! - No pending content: an entry that is not effective yet never enters a snapshot and never moves
//!   its identity.
//!
//! # How the overview is bounded
//!
//! Running and awaiting-decision sessions are retained first, inside the caller's own budget; the
//! rest are selected by recency and evicted by it. Nothing here heats or reorders anything: recency
//! is an input fact this module only reads, and the selected summaries are ordered by their stable
//! reference afterwards, so one build and the next produce the same bytes for the same facts.
//!
//! # Identity, and what invalidates it
//!
//! Every segment carries the identity key of the 52A contract, so a caller re-derives a snapshot
//! from current facts and compares the keys: a control generation that moved, an owner, workspace or
//! authorization view that differs and content that changed all move the keys. The storage revision
//! is carried beside them and is never part of one.
//!
//! No caller in this tree: activation belongs to a later slice, and nothing here reaches a store, a
//! model, a clock or a learning entry.

use sha2::{Digest, Sha256};

use super::context_assembly::{
    segment_identity, AssemblyEntry, ContextSegment, SegmentFacts, SegmentIdentity, SharedScope,
};
use super::mode::WorkspaceIntelligenceTier;

/// Whether one piece of content is in force.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ContentState {
    /// It is in force and may enter a snapshot.
    Effective,
    /// It still waits for a decision: it never enters a snapshot and never moves an identity.
    Pending,
}

/// One role of the catalog: which role exists and what it owns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RoleCatalogEntry {
    /// The stable role id.
    pub(crate) role: String,
    /// The public duty and boundary of that role, never its detailed template.
    pub(crate) duty: String,
}

/// One entry of the slow project cognition baseline (L1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ProjectEntry {
    /// The stable entry id.
    pub(crate) id: String,
    /// The entry text.
    pub(crate) text: String,
    /// Whether it is in force.
    pub(crate) state: ContentState,
}

/// What a catalog entry points at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CatalogKind {
    /// An approved rule, named by its id only.
    Rule,
    /// A Skill, named by its id only.
    Skill,
    /// A knowledge entry, named by its id only.
    Knowledge,
}

/// One catalog entry: what exists, never its body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CatalogEntry {
    /// What the entry points at.
    pub(crate) kind: CatalogKind,
    /// The stable id of that thing.
    pub(crate) id: String,
    /// The short label the catalog shows. It is never the rule text.
    pub(crate) label: String,
    /// Whether it is in force.
    pub(crate) state: ContentState,
}

/// What one session is doing, as far as retention is concerned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SessionActivity {
    /// It is running right now.
    Running,
    /// It waits for a decision.
    AwaitingDecision,
    /// Any other business activity.
    Other,
}

/// One session's bounded summary. A field that was never extracted stays unknown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SessionSummary {
    /// The session's current goal.
    pub(crate) goal: Option<String>,
    /// The form the work is to take and how it is accepted.
    pub(crate) delivery: Option<String>,
    /// The last progress that has evidence behind it.
    pub(crate) verified_progress: Option<String>,
    /// Where the session executes.
    pub(crate) execution_target: Option<String>,
    /// The session's own branch. A workspace branch is never used in its place.
    pub(crate) branch: Option<String>,
    /// What blocks the session and what input it waits for.
    pub(crate) blocking: Option<String>,
    /// A few executable next steps.
    pub(crate) next_steps: Option<String>,
    /// The version of the source the summary was derived from.
    pub(crate) source_version: Option<u64>,
    /// Whether the summary is explicitly stale.
    pub(crate) stale: bool,
}

/// One session the view may see, with the facts retention is decided on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SessionCandidate {
    /// The stable opaque session reference. It carries no path, no title and no private text.
    pub(crate) session_ref: String,
    /// What the session is doing.
    pub(crate) activity: SessionActivity,
    /// The owner's own recency fact. This module only reads it.
    pub(crate) last_activity_seq: u64,
    /// The bounded summary of that session.
    pub(crate) summary: SessionSummary,
}

/// One selected session summary, as the snapshot carries it.
///
/// The activity and the recency fact are deliberately absent: they decide selection and are never
/// part of the shared baseline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SessionOverview {
    /// The stable opaque session reference.
    pub(crate) session_ref: String,
    /// The bounded summary of that session.
    pub(crate) summary: SessionSummary,
}

/// One fact or collection together with the scope it was read under.
///
/// A value whose scope is not the request's own scope never enters a snapshot: the builder drops it
/// whole and reports nothing about it, so an unauthorized read cannot leak into a shared baseline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Scoped<T> {
    /// The scope the value was read under.
    pub(crate) scope: SharedScope,
    /// The value itself.
    pub(crate) value: T,
}

/// The bounds the caller's own budget places on the overview.
///
/// The values are the caller's: this module decides no budget of its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SnapshotBudget {
    /// How many session summaries one snapshot may carry.
    pub(crate) max_overview_sessions: usize,
    /// How many bytes of session summaries one snapshot may carry.
    pub(crate) max_overview_bytes: usize,
}

/// Everything one snapshot is derived from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SnapshotRequest {
    /// The tier of the scope. Only `Intelligent` gets a snapshot.
    pub(crate) tier: WorkspaceIntelligenceTier,
    /// Which entry asks for one. Only a governance role entry may.
    pub(crate) entry: AssemblyEntry,
    /// The trusted scope: the owner, the workspace and the authorization view this run was admitted
    /// under. It is resolved by the host and is never derived from content.
    pub(crate) scope: SharedScope,
    /// The control generation this run was admitted under.
    pub(crate) control_generation: u64,
    /// The storage revision the facts were read under. It is verified at a commit and is never part
    /// of an identity key.
    pub(crate) storage_revision: u64,
    /// The caller's own budget for the overview.
    pub(crate) budget: SnapshotBudget,
    /// The version of the public governance template.
    pub(crate) public_contract_version: u64,
    /// The project epoch the baseline was frozen in.
    pub(crate) project_epoch: u64,
    /// The cohort the overview covers.
    pub(crate) cohort: String,
    /// The version of the overview snapshot.
    pub(crate) overview_version: u64,
    /// The public boundary every admitted role of this family shares.
    pub(crate) boundary: Scoped<String>,
    /// The role catalog.
    pub(crate) roles: Scoped<Vec<RoleCatalogEntry>>,
    /// The slow project cognition baseline.
    pub(crate) project: Scoped<Vec<ProjectEntry>>,
    /// The catalog of rules, Skills and knowledge.
    pub(crate) catalog: Scoped<Vec<CatalogEntry>>,
    /// The sessions this view may see.
    pub(crate) sessions: Scoped<Vec<SessionCandidate>>,
}

/// One immutable shared baseline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SharedSnapshot {
    identities: Vec<SegmentIdentity>,
    boundary: String,
    roles: Vec<RoleCatalogEntry>,
    project: Vec<ProjectEntry>,
    catalog: Vec<CatalogEntry>,
    overview: Vec<SessionOverview>,
    storage_revision: u64,
    truncated_overview: usize,
}

impl SharedSnapshot {
    /// The identity keys of the shared segments, in the contract order.
    ///
    /// They are the whole invalidation surface: a caller re-derives a snapshot from current facts
    /// and compares these keys.
    pub(crate) fn identities(&self) -> &[SegmentIdentity] {
        &self.identities
    }

    /// The public boundary every admitted role of this family shares.
    pub(crate) fn boundary(&self) -> &str {
        &self.boundary
    }

    /// The role catalog, in stable order.
    pub(crate) fn roles(&self) -> &[RoleCatalogEntry] {
        &self.roles
    }

    /// The slow project cognition baseline, in stable order.
    pub(crate) fn project(&self) -> &[ProjectEntry] {
        &self.project
    }

    /// The catalog of rules, Skills and knowledge, in stable order.
    pub(crate) fn catalog(&self) -> &[CatalogEntry] {
        &self.catalog
    }

    /// The selected session summaries, ordered by their stable reference.
    pub(crate) fn overview(&self) -> &[SessionOverview] {
        &self.overview
    }

    /// The storage revision the facts were read under.
    pub(crate) fn storage_revision(&self) -> u64 {
        self.storage_revision
    }

    /// How many authorized session summaries the budget left out.
    pub(crate) fn truncated_overview(&self) -> usize {
        self.truncated_overview
    }
}

/// Builds one immutable shared baseline from facts the caller already read.
///
/// `None` means this run gets no shared baseline at all: an `Off` or `Baseline` scope adds nothing,
/// and an ordinary business session is never given governance context.
pub(crate) fn build(request: &SnapshotRequest) -> Option<SharedSnapshot> {
    if request.tier != WorkspaceIntelligenceTier::Intelligent {
        return None;
    }
    if !matches!(request.entry, AssemblyEntry::GovernanceRole { .. }) {
        return None;
    }

    // Content that declares another scope is dropped whole: it is not this run's to share, and the
    // snapshot reports nothing about it.
    let boundary = in_scope(&request.boundary, &request.scope)
        .cloned()
        .unwrap_or_default();
    let role_entries: &[RoleCatalogEntry] = match in_scope(&request.roles, &request.scope) {
        Some(value) => value.as_slice(),
        None => &[],
    };
    let project_entries: &[ProjectEntry] = match in_scope(&request.project, &request.scope) {
        Some(value) => value.as_slice(),
        None => &[],
    };
    let catalog_entries: &[CatalogEntry] = match in_scope(&request.catalog, &request.scope) {
        Some(value) => value.as_slice(),
        None => &[],
    };
    let session_entries: &[SessionCandidate] = match in_scope(&request.sessions, &request.scope) {
        Some(value) => value.as_slice(),
        None => &[],
    };
    let roles = normalized_roles(role_entries);
    let project = normalized_project(project_entries);
    let catalog = normalized_catalog(catalog_entries);
    let candidates = normalized_candidates(session_entries);
    let (overview, truncated_overview) = select_overview(&candidates, request.budget);

    let identities = vec![
        segment_identity(
            ContextSegment::GovernanceContract,
            &request.scope,
            request.control_generation,
            &governance_digest(&boundary, &roles),
            SegmentFacts::Governance {
                public_contract_version: request.public_contract_version,
            },
        ),
        segment_identity(
            ContextSegment::ProjectBaseline,
            &request.scope,
            request.control_generation,
            &baseline_digest(&project, &catalog),
            SegmentFacts::Project {
                project_epoch: request.project_epoch,
            },
        ),
        segment_identity(
            ContextSegment::SessionOverview,
            &request.scope,
            request.control_generation,
            &overview_digest(&overview),
            SegmentFacts::Overview {
                cohort: request.cohort.clone(),
                overview_version: request.overview_version,
            },
        ),
    ];

    Some(SharedSnapshot {
        identities,
        boundary,
        roles,
        project,
        catalog,
        overview,
        storage_revision: request.storage_revision,
        truncated_overview,
    })
}

/// The value of one collection when it was read under this request's own scope.
fn in_scope<'a, T>(scoped: &'a Scoped<T>, scope: &SharedScope) -> Option<&'a T> {
    (&scoped.scope == scope).then_some(&scoped.value)
}

/// The role catalog in stable order: a role without an id cannot be named, and one role is named
/// once.
fn normalized_roles(entries: &[RoleCatalogEntry]) -> Vec<RoleCatalogEntry> {
    let mut kept: Vec<RoleCatalogEntry> = entries
        .iter()
        .filter(|entry| !entry.role.trim().is_empty())
        .cloned()
        .collect();
    kept.sort_by(|a, b| (&a.role, &a.duty).cmp(&(&b.role, &b.duty)));
    kept.dedup_by(|later, earlier| later.role == earlier.role);
    kept
}

/// The effective project entries in stable order. Pending entries never enter a snapshot.
fn normalized_project(entries: &[ProjectEntry]) -> Vec<ProjectEntry> {
    let mut kept: Vec<ProjectEntry> = entries
        .iter()
        .filter(|entry| entry.state == ContentState::Effective && !entry.id.trim().is_empty())
        .cloned()
        .collect();
    kept.sort_by(|a, b| (&a.id, &a.text).cmp(&(&b.id, &b.text)));
    kept.dedup_by(|later, earlier| later.id == earlier.id);
    kept
}

/// The effective catalog entries in stable order. Pending entries never enter a snapshot.
fn normalized_catalog(entries: &[CatalogEntry]) -> Vec<CatalogEntry> {
    let mut kept: Vec<CatalogEntry> = entries
        .iter()
        .filter(|entry| entry.state == ContentState::Effective && !entry.id.trim().is_empty())
        .cloned()
        .collect();
    kept.sort_by(|a, b| {
        (catalog_rank(a.kind), &a.id, &a.label).cmp(&(catalog_rank(b.kind), &b.id, &b.label))
    });
    kept.dedup_by(|later, earlier| later.kind == earlier.kind && later.id == earlier.id);
    kept
}

/// The stable rank a catalog kind sorts under.
fn catalog_rank(kind: CatalogKind) -> u8 {
    match kind {
        CatalogKind::Rule => 0,
        CatalogKind::Skill => 1,
        CatalogKind::Knowledge => 2,
    }
}

/// The stable rank an activity sorts under, used only to break a tie deterministically.
fn activity_rank(activity: SessionActivity) -> u8 {
    match activity {
        SessionActivity::Running => 0,
        SessionActivity::AwaitingDecision => 1,
        SessionActivity::Other => 2,
    }
}

/// The candidates this view may see, one per session reference, in an order that does not depend on
/// the order they arrived in.
fn normalized_candidates(entries: &[SessionCandidate]) -> Vec<&SessionCandidate> {
    let mut ranked: Vec<(&SessionCandidate, String)> = entries
        .iter()
        .filter(|candidate| !candidate.session_ref.trim().is_empty())
        .map(|candidate| (candidate, summary_digest(&candidate.summary)))
        .collect();
    ranked.sort_by(|(a, a_digest), (b, b_digest)| {
        (
            &a.session_ref,
            a.last_activity_seq,
            activity_rank(a.activity),
            a_digest,
        )
            .cmp(&(
                &b.session_ref,
                b.last_activity_seq,
                activity_rank(b.activity),
                b_digest,
            ))
    });
    ranked.dedup_by(|(later, _), (earlier, _)| later.session_ref == earlier.session_ref);
    ranked.into_iter().map(|(candidate, _)| candidate).collect()
}

/// Selects the bounded overview and reports how many authorized summaries the budget left out.
///
/// Running and awaiting-decision sessions are walked first, in their stable order; every other
/// session follows by recency, most recent first. An entry that does not fit the remaining budget is
/// dropped and the walk continues, so one oversized summary cannot starve the ones behind it. The
/// walk reads recency and writes nothing: no candidate is heated by being looked at.
fn select_overview(
    candidates: &[&SessionCandidate],
    budget: SnapshotBudget,
) -> (Vec<SessionOverview>, usize) {
    let (mut priority, mut others): (Vec<&SessionCandidate>, Vec<&SessionCandidate>) = candidates
        .iter()
        .copied()
        .partition(|candidate| {
            matches!(
                candidate.activity,
                SessionActivity::Running | SessionActivity::AwaitingDecision
            )
        });
    priority.sort_by(|a, b| a.session_ref.cmp(&b.session_ref));
    others.sort_by(|a, b| {
        b.last_activity_seq
            .cmp(&a.last_activity_seq)
            .then_with(|| a.session_ref.cmp(&b.session_ref))
    });

    let mut selected: Vec<SessionOverview> = Vec::new();
    let mut bytes_left = budget.max_overview_bytes;
    for candidate in priority.iter().chain(others.iter()) {
        if selected.len() >= budget.max_overview_sessions {
            continue;
        }
        let cost = entry_bytes(candidate);
        if cost > bytes_left {
            continue;
        }
        bytes_left -= cost;
        selected.push(SessionOverview {
            session_ref: candidate.session_ref.clone(),
            summary: candidate.summary.clone(),
        });
    }
    let truncated = candidates.len() - selected.len();
    // The rendered order is the stable reference, never what was prioritized and never the order the
    // facts arrived in.
    selected.sort_by(|a, b| a.session_ref.cmp(&b.session_ref));
    (selected, truncated)
}

/// What one summary costs against the byte budget: its own text, nothing else.
fn entry_bytes(candidate: &SessionCandidate) -> usize {
    let summary = &candidate.summary;
    candidate.session_ref.len()
        + optional_len(&summary.goal)
        + optional_len(&summary.delivery)
        + optional_len(&summary.verified_progress)
        + optional_len(&summary.execution_target)
        + optional_len(&summary.branch)
        + optional_len(&summary.blocking)
        + optional_len(&summary.next_steps)
}

fn optional_len(value: &Option<String>) -> usize {
    value.as_ref().map_or(0, |text| text.len())
}

/// The digest of one role entry.
fn role_digest(entry: &RoleCatalogEntry) -> String {
    let mut digest = ContentDigest::new();
    digest.text(&entry.role);
    digest.text(&entry.duty);
    digest.finish()
}

/// The digest of one project entry.
fn project_digest(entry: &ProjectEntry) -> String {
    let mut digest = ContentDigest::new();
    digest.text(&entry.id);
    digest.text(&entry.text);
    digest.finish()
}

/// The digest of one catalog entry.
fn catalog_digest(entry: &CatalogEntry) -> String {
    let mut digest = ContentDigest::new();
    digest.number(u64::from(catalog_rank(entry.kind)));
    digest.text(&entry.id);
    digest.text(&entry.label);
    digest.finish()
}

/// The digest of one session summary. Recency and activity are deliberately absent: they decide
/// selection and are never content.
fn summary_digest(summary: &SessionSummary) -> String {
    let mut digest = ContentDigest::new();
    digest.optional(summary.goal.as_deref());
    digest.optional(summary.delivery.as_deref());
    digest.optional(summary.verified_progress.as_deref());
    digest.optional(summary.execution_target.as_deref());
    digest.optional(summary.branch.as_deref());
    digest.optional(summary.blocking.as_deref());
    digest.optional(summary.next_steps.as_deref());
    digest.optional_number(summary.source_version);
    digest.flag(summary.stale);
    digest.finish()
}

/// The digest of ①: the public boundary and the role catalog, and nothing session-private.
fn governance_digest(boundary: &str, roles: &[RoleCatalogEntry]) -> String {
    let mut digest = ContentDigest::new();
    digest.text(boundary);
    digest.number(roles.len() as u64);
    for role in roles {
        digest.text(&role_digest(role));
    }
    digest.finish()
}

/// The digest of ②-a: the cognition baseline and the catalog, in that order.
fn baseline_digest(project: &[ProjectEntry], catalog: &[CatalogEntry]) -> String {
    let mut digest = ContentDigest::new();
    digest.number(project.len() as u64);
    for entry in project {
        digest.text(&project_digest(entry));
    }
    digest.number(catalog.len() as u64);
    for entry in catalog {
        digest.text(&catalog_digest(entry));
    }
    digest.finish()
}

/// The digest of ②-b: the selected summaries, in the order they are carried.
fn overview_digest(overview: &[SessionOverview]) -> String {
    let mut digest = ContentDigest::new();
    digest.number(overview.len() as u64);
    for entry in overview {
        digest.text(&entry.session_ref);
        digest.text(&summary_digest(&entry.summary));
    }
    digest.finish()
}

/// A deterministic digest over ordered content. It never reads a clock and never depends on the
/// order the caller happened to pass its facts in.
///
/// It is visible to the sibling `session_context` module on purpose: the session-private tail
/// identity has to be derived by the same rule as a shared segment's, so there is one digest in this
/// tree and not two that could drift apart.
pub(super) struct ContentDigest {
    hasher: Sha256,
}

impl ContentDigest {
    pub(super) fn new() -> Self {
        Self {
            hasher: Sha256::new(),
        }
    }

    pub(super) fn text(&mut self, value: &str) {
        self.hasher.update(value.as_bytes());
        self.hasher.update([0u8]);
    }

    pub(super) fn optional(&mut self, value: Option<&str>) {
        match value {
            Some(text) => {
                self.hasher.update([1u8]);
                self.text(text);
            }
            None => self.hasher.update([0u8]),
        }
    }

    pub(super) fn number(&mut self, value: u64) {
        self.hasher.update(value.to_be_bytes());
    }

    fn optional_number(&mut self, value: Option<u64>) {
        match value {
            Some(number) => {
                self.hasher.update([1u8]);
                self.number(number);
            }
            None => self.hasher.update([0u8]),
        }
    }

    fn flag(&mut self, value: bool) {
        self.hasher.update([u8::from(value)]);
    }

    pub(super) fn finish(self) -> String {
        hex::encode(self.hasher.finalize())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scope() -> SharedScope {
        SharedScope {
            owner: "owner-a".to_owned(),
            workspace: "workspace-1".to_owned(),
            authorization_view: "view-1".to_owned(),
        }
    }

    fn other_scope() -> SharedScope {
        SharedScope {
            owner: "owner-b".to_owned(),
            workspace: "workspace-2".to_owned(),
            authorization_view: "view-2".to_owned(),
        }
    }

    fn role(role: &str, duty: &str) -> RoleCatalogEntry {
        RoleCatalogEntry {
            role: role.to_owned(),
            duty: duty.to_owned(),
        }
    }

    fn project_entry(id: &str, state: ContentState) -> ProjectEntry {
        ProjectEntry {
            id: id.to_owned(),
            text: format!("project entry {id}"),
            state,
        }
    }

    fn catalog_entry(kind: CatalogKind, id: &str, state: ContentState) -> CatalogEntry {
        CatalogEntry {
            kind,
            id: id.to_owned(),
            label: format!("{id} label"),
            state,
        }
    }

    fn summary() -> SessionSummary {
        SessionSummary {
            goal: Some("ship the focused test".to_owned()),
            delivery: None,
            verified_progress: Some("one green run".to_owned()),
            execution_target: Some("local".to_owned()),
            branch: None,
            blocking: None,
            next_steps: None,
            source_version: Some(4),
            stale: false,
        }
    }

    fn session(
        session_ref: &str,
        activity: SessionActivity,
        last_activity_seq: u64,
    ) -> SessionCandidate {
        SessionCandidate {
            session_ref: session_ref.to_owned(),
            activity,
            last_activity_seq,
            summary: summary(),
        }
    }

    fn request() -> SnapshotRequest {
        SnapshotRequest {
            tier: WorkspaceIntelligenceTier::Intelligent,
            entry: AssemblyEntry::GovernanceRole {
                role: "permission-manager".to_owned(),
            },
            scope: scope(),
            control_generation: 7,
            storage_revision: 41,
            budget: SnapshotBudget {
                max_overview_sessions: 4,
                max_overview_bytes: 4_096,
            },
            public_contract_version: 3,
            project_epoch: 5,
            cohort: "cohort-a".to_owned(),
            overview_version: 9,
            boundary: Scoped {
                scope: scope(),
                value: "no write outside the scope".to_owned(),
            },
            roles: Scoped {
                scope: scope(),
                value: vec![
                    role("permission-manager", "owns approvals"),
                    role("rules-generator", "proposes rules"),
                ],
            },
            project: Scoped {
                scope: scope(),
                value: vec![
                    project_entry("l1-b", ContentState::Effective),
                    project_entry("l1-a", ContentState::Effective),
                ],
            },
            catalog: Scoped {
                scope: scope(),
                value: vec![
                    catalog_entry(CatalogKind::Rule, "rule-2", ContentState::Effective),
                    catalog_entry(CatalogKind::Skill, "skill-1", ContentState::Effective),
                ],
            },
            sessions: Scoped {
                scope: scope(),
                value: vec![
                    session("session-b", SessionActivity::Other, 5),
                    session("session-a", SessionActivity::Running, 1),
                ],
            },
        }
    }

    /// The shared baseline is exactly the shared segments of the 52A contract, in its order.
    #[test]
    fn a_governance_entry_gets_the_shared_segments_in_the_contract_order() {
        let snapshot = build(&request()).expect("an intelligent governance entry gets a baseline");

        assert_eq!(
            snapshot
                .identities()
                .iter()
                .map(|identity| identity.segment)
                .collect::<Vec<_>>(),
            vec![
                ContextSegment::GovernanceContract,
                ContextSegment::ProjectBaseline,
                ContextSegment::SessionOverview,
            ],
            "a shared baseline carries no session-private tail"
        );
    }

    /// Blocks the shared prefix being keyed by anything session-private: the same facts build the
    /// same baseline, so two sessions of one workspace share it.
    #[test]
    fn two_sessions_of_one_workspace_share_the_same_baseline() {
        let first = build(&request()).expect("the first session builds a baseline");
        let second = build(&request()).expect("the second session builds the same baseline");

        assert_eq!(first, second);
        assert_eq!(first.identities(), second.identities());
    }

    /// Blocks an unauthorized read entering a shared baseline: a collection that declares another
    /// scope is dropped whole, and the snapshot carries no trace that it was ever offered.
    #[test]
    fn a_foreign_scope_never_enters_the_snapshot() {
        let mut foreign = request();
        foreign.sessions = Scoped {
            scope: other_scope(),
            value: vec![session("session-z", SessionActivity::Running, 9)],
        };
        foreign.catalog = Scoped {
            scope: other_scope(),
            value: vec![catalog_entry(CatalogKind::Rule, "rule-9", ContentState::Effective)],
        };
        let with_foreign = build(&foreign).expect("the request still builds a baseline");

        let mut nothing_offered = request();
        nothing_offered.sessions = Scoped {
            scope: scope(),
            value: Vec::new(),
        };
        nothing_offered.catalog = Scoped {
            scope: scope(),
            value: Vec::new(),
        };
        let without = build(&nothing_offered).expect("the empty request builds a baseline");

        assert!(with_foreign.catalog().is_empty());
        assert!(with_foreign.overview().is_empty());
        assert_eq!(
            with_foreign, without,
            "an unauthorized collection leaves no trace, not even a count"
        );
    }

    /// Blocks cross-scope reuse of a baseline.
    #[test]
    fn no_baseline_is_shared_across_an_owner_a_workspace_or_an_authorization_view() {
        let planned = build(&request()).expect("the first scope builds a baseline");

        let mutators: [fn(&mut SnapshotRequest); 3] = [
            |request| request.scope.owner = "owner-b".to_owned(),
            |request| request.scope.workspace = "workspace-2".to_owned(),
            |request| request.scope.authorization_view = "view-2".to_owned(),
        ];
        for mutate in mutators {
            let mut other = request();
            mutate(&mut other);
            // The collections still declare the first scope, so the content is refused as well.
            let planned_other = build(&other).expect("the other scope builds its own baseline");
            assert!(
                planned
                    .identities()
                    .iter()
                    .zip(planned_other.identities())
                    .all(|(mine, theirs)| mine != theirs),
                "a shared baseline is never reused across an isolation dimension"
            );
        }
    }

    /// Blocks a control change being served from an old baseline.
    #[test]
    fn a_control_generation_change_invalidates_every_key() {
        let planned = build(&request()).expect("the first generation builds a baseline");
        let mut moved = request();
        moved.control_generation = 8;
        let after = build(&moved).expect("the next generation builds its own baseline");

        assert!(
            planned
                .identities()
                .iter()
                .zip(after.identities())
                .all(|(before, now)| before != now),
            "a control generation is part of every key"
        );
    }

    /// Blocks a content change leaking backwards: it moves its own segment key and nothing before
    /// it.
    #[test]
    fn a_content_change_invalidates_only_its_own_segment() {
        let planned = build(&request()).expect("the first baseline");
        let mut changed = request();
        changed.project.value.push(project_entry("l1-c", ContentState::Effective));
        let after = build(&changed).expect("the changed baseline");

        assert_eq!(planned.identities()[0], after.identities()[0]);
        assert_ne!(planned.identities()[1], after.identities()[1]);
        assert_eq!(planned.identities()[2], after.identities()[2]);
    }

    /// Blocks pending content entering a baseline or moving its identity.
    #[test]
    fn pending_content_never_enters_a_snapshot_or_moves_an_identity() {
        let planned = build(&request()).expect("the effective baseline");

        let mut pending = request();
        pending.storage_revision = 42;
        pending
            .catalog
            .value
            .push(catalog_entry(CatalogKind::Rule, "rule-3", ContentState::Pending));
        pending
            .project
            .value
            .push(project_entry("l1-pending", ContentState::Pending));
        let with_pending = build(&pending).expect("the same baseline");

        assert_eq!(planned.identities(), with_pending.identities());
        assert_eq!(planned.catalog(), with_pending.catalog());
        assert_eq!(planned.project(), with_pending.project());
        assert_eq!(planned.storage_revision(), 41);
        assert_eq!(with_pending.storage_revision(), 42);
    }

    /// Blocks ordinary activity deciding what a shared baseline keeps: running and
    /// awaiting-decision sessions are retained before any other activity.
    #[test]
    fn running_and_awaiting_decision_sessions_are_retained_first() {
        let mut bounded = request();
        bounded.budget = SnapshotBudget {
            max_overview_sessions: 2,
            max_overview_bytes: 4_096,
        };
        bounded.sessions.value = vec![
            session("session-idle", SessionActivity::Other, 99),
            session("session-running", SessionActivity::Running, 1),
            session("session-decision", SessionActivity::AwaitingDecision, 2),
        ];
        let snapshot = build(&bounded).expect("the bounded baseline");

        assert_eq!(
            snapshot
                .overview()
                .iter()
                .map(|entry| entry.session_ref.as_str())
                .collect::<Vec<_>>(),
            vec!["session-decision", "session-running"],
            "the two priority sessions are kept and the busiest other session is not"
        );
        assert_eq!(snapshot.truncated_overview(), 1);
    }

    /// Blocks an unbounded overview: the caller's own budget truncates it.
    #[test]
    fn the_budget_truncates_the_overview() {
        let mut bounded = request();
        bounded.budget = SnapshotBudget {
            max_overview_sessions: 1,
            max_overview_bytes: 4_096,
        };
        bounded.sessions.value = vec![
            session("session-a", SessionActivity::Other, 1),
            session("session-b", SessionActivity::Other, 2),
            session("session-c", SessionActivity::Other, 3),
        ];
        let snapshot = build(&bounded).expect("the truncated baseline");

        assert_eq!(snapshot.overview().len(), 1);
        assert_eq!(snapshot.overview()[0].session_ref, "session-c");
        assert_eq!(snapshot.truncated_overview(), 2);
    }

    /// Blocks one oversized summary starving the ones behind it.
    #[test]
    fn an_oversized_summary_does_not_starve_the_ones_behind_it() {
        let mut bounded = request();
        let mut heavy = session("session-heavy", SessionActivity::Other, 9);
        heavy.summary.goal = Some("x".repeat(512));
        bounded.sessions.value = vec![
            heavy,
            session("session-light", SessionActivity::Other, 8),
        ];
        bounded.budget = SnapshotBudget {
            max_overview_sessions: 4,
            max_overview_bytes: 200,
        };
        let snapshot = build(&bounded).expect("the byte-bounded baseline");

        assert_eq!(
            snapshot
                .overview()
                .iter()
                .map(|entry| entry.session_ref.as_str())
                .collect::<Vec<_>>(),
            vec!["session-light"],
            "the summary that does not fit is dropped and the walk continues"
        );
        assert_eq!(snapshot.truncated_overview(), 1);
    }

    /// Blocks an unstable prefix: the selected summaries are ordered by their stable reference, not
    /// by the order they arrived in and not by what was prioritized.
    #[test]
    fn the_selected_overview_is_ordered_by_stable_reference() {
        let mut shuffled = request();
        shuffled.sessions.value = vec![
            session("session-c", SessionActivity::Other, 1),
            session("session-a", SessionActivity::Running, 2),
            session("session-b", SessionActivity::AwaitingDecision, 3),
        ];
        let snapshot = build(&shuffled).expect("the shuffled baseline");

        assert_eq!(
            snapshot
                .overview()
                .iter()
                .map(|entry| entry.session_ref.as_str())
                .collect::<Vec<_>>(),
            vec!["session-a", "session-b", "session-c"]
        );
    }

    /// Blocks the identity following the order facts arrived in, and blocks a read heating the LRU:
    /// the request is unchanged by a build and two builds of the same facts are equal.
    #[test]
    fn one_request_always_builds_the_same_snapshot_and_is_never_heated() {
        let original = request();
        let before = original.clone();
        let first = build(&original).expect("the first baseline");

        let mut reordered = original.clone();
        reordered.roles.value.reverse();
        reordered.project.value.reverse();
        reordered.catalog.value.reverse();
        reordered.sessions.value.reverse();
        let second = build(&reordered).expect("the reordered baseline");

        assert_eq!(first, second, "the order facts arrive in is not content");
        assert_eq!(original, before, "a build reads recency and writes nothing");
    }

    /// Blocks a baseline leaking into an ordinary business session or into an off or baseline scope.
    #[test]
    fn an_off_or_baseline_scope_and_an_ordinary_session_get_no_snapshot() {
        for tier in [
            WorkspaceIntelligenceTier::Off,
            WorkspaceIntelligenceTier::Baseline,
        ] {
            let mut request = request();
            request.tier = tier;
            assert!(build(&request).is_none(), "{tier:?} gets no snapshot");
        }

        let mut ordinary = request();
        ordinary.entry = AssemblyEntry::OrdinarySession;
        assert!(
            build(&ordinary).is_none(),
            "an ordinary session is never given governance context"
        );
    }

    /// Blocks cognition and rule bodies entering the system-prompt segment.
    #[test]
    fn the_public_contract_carries_no_cognition_and_no_rule_body() {
        let snapshot = build(&request()).expect("the baseline");

        assert_eq!(snapshot.boundary(), "no write outside the scope");
        assert_eq!(
            snapshot
                .roles()
                .iter()
                .map(|entry| entry.role.as_str())
                .collect::<Vec<_>>(),
            vec!["permission-manager", "rules-generator"],
            "the catalog names the roles and their duties, never a detailed template"
        );
        assert_eq!(
            snapshot
                .project()
                .iter()
                .map(|entry| entry.id.as_str())
                .collect::<Vec<_>>(),
            vec!["l1-a", "l1-b"],
            "the cognition baseline is its own segment"
        );
        assert_eq!(
            snapshot
                .catalog()
                .iter()
                .map(|entry| entry.id.as_str())
                .collect::<Vec<_>>(),
            vec!["rule-2", "skill-1"],
            "the catalog says what exists and carries no body"
        );
    }
}
