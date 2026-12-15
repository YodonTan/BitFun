//! The context-assembly contract (WP4.0b-1 / 52A): which segments one request carries, in which
//! order, and under which identity key.
//!
//! # What this module answers, and what it never does
//!
//! One request, one answer: **the segment order and the identity key of every segment**. It renders
//! no text, places no `cache_control` breakpoint, creates no store, reads no store, calls no model
//! and performs no retrieval. A breakpoint inserted here would make the Anthropic adapter skip its
//! own automatic placement for the whole request, so breakpoints stay the adapter's budget and this
//! module never emits one.
//!
//! # The order is the contract
//!
//! ① the public governance contract and the compact role catalog, ②-a the project baseline, ②-b the
//! session overview, ③ the role and the concrete work of this session. The segment that changes most
//! often sits last, so a change in ③ leaves every earlier key intact. Tool definitions are not a
//! segment: they are a request-level provider payload whose miss starts at its own vendor position,
//! and no cross-provider order of system and tools is assumed here.
//!
//! # What a key carries, and what it must not
//!
//! Every key carries the shared safety scope (owner, workspace, authorization view), the control
//! generation and the digest of that segment's **effective** content, plus the segment's own
//! structural facts. The storage revision is deliberately absent: a pending change moves a store's
//! revision without changing what is effective, so a key that carried it would invalidate every
//! prefix on every write. It travels beside the keys as a commit-time fact.
//!
//! # What this module refuses to plan
//!
//! An `Off` or `Baseline` scope adds no segment and no identity, and an ordinary business session is
//! planned nothing at all, so governance context cannot leak into it. Approved rules are not a
//! segment either - they keep their own single projection - so a plan carries their version facts
//! for a pre-send re-check instead of their text.

use super::mode::WorkspaceIntelligenceTier;

/// One position in an assembled context.
///
/// The declaration order is the contract order: the segment that changes most often sits last, so a
/// change there leaves every earlier key intact.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ContextSegment {
    /// ① The public governance contract and the compact role catalog.
    ///
    /// This is the system-prompt position. It carries the shared boundary, the refusal rules and
    /// "which roles exist and what each owns" - never a role's detailed template, its tool list or a
    /// permission conclusion, and never the current role, so every admitted role of one family reads
    /// the same bytes. A catalog is a description, not a permission.
    GovernanceContract,
    /// ②-a Project information: the slow project cognition baseline, versioned on its own.
    ///
    /// It is deliberately not the system prompt: a cognition snapshot travels as its own versioned
    /// baseline and is never folded into a system prompt.
    ProjectBaseline,
    /// ②-b The session overview: one bounded snapshot of the sessions a cohort may see.
    ///
    /// It is a cohort fact, not a "this session / other sessions" split: a session that is selected
    /// is not excluded from its own cohort's snapshot, so two sessions of one cohort read the same
    /// bytes. It is never planned for an ordinary business session.
    SessionOverview,
    /// ③ The role and the concrete work of this session: the role/task head, the history it needs
    /// and the ordinary tail increments.
    ///
    /// It is session-private: it never enters a shared baseline, and no other session may see it
    /// because of a cache.
    RoleAndTask,
}

/// The safety scope every segment of one request shares.
///
/// These are isolation, authorization and invalidation dimensions, never content versions: a shared
/// baseline is not reused across an owner, a workspace or an authorization view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SharedScope {
    /// The owner scope the material was read under.
    pub(crate) owner: String,
    /// The stable workspace id.
    pub(crate) workspace: String,
    /// The authorization view this request was admitted under.
    pub(crate) authorization_view: String,
}

/// The structural facts one segment's key carries beside the scope and the versions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SegmentFacts {
    /// ①: the version of the public governance template, which already contains the role catalog's
    /// own version and content digest. The current role is deliberately absent.
    Governance {
        /// The public governance template version.
        public_contract_version: u64,
    },
    /// ②-a: the project epoch this baseline was frozen in.
    Project {
        /// The project epoch.
        project_epoch: u64,
    },
    /// ②-b: the cohort the snapshot was taken for, and the version of that snapshot.
    Overview {
        /// The visibility cohort the snapshot covers.
        cohort: String,
        /// The version of the overview snapshot.
        overview_version: u64,
    },
    /// ③: the session, its own generation, the context generation and the role this session
    /// activated. The detailed role template lives here and nowhere earlier.
    RoleTask {
        /// The session this tail belongs to.
        session_id: String,
        /// The generation of that session.
        session_generation: u64,
        /// The generation of the context this tail continues.
        context_generation: u64,
        /// The role this session activated.
        role: String,
    },
}

/// The identity key of one segment.
///
/// It carries the shared safety scope, the control generation and the digest of that segment's
/// effective content, plus the segment's own structural facts. The storage revision is deliberately
/// not part of it: a pending change moves a store's revision without changing what is effective, and
/// a key that carried it would invalidate every prefix on every write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SegmentIdentity {
    /// Which position this key belongs to.
    pub(crate) segment: ContextSegment,
    /// The safety scope every segment of this request shares.
    pub(crate) scope: SharedScope,
    /// The control generation this request was admitted under.
    pub(crate) control_generation: u64,
    /// The digest of this segment's effective content. Pending content is not in it.
    pub(crate) effective_digest: String,
    /// This segment's own structural facts.
    pub(crate) facts: SegmentFacts,
}

/// Which entry asks for a plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum AssemblyEntry {
    /// A governance role entry. The role is activated in ③ only, so it never changes the bytes of
    /// ① that the whole family shares.
    GovernanceRole {
        /// The role this run activates.
        role: String,
    },
    /// An ordinary business session: this contract plans nothing for it.
    OrdinarySession,
}

/// The facts of the ① segment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GovernanceFacts {
    /// The version of the public governance template.
    pub(crate) public_contract_version: u64,
    /// The digest of the effective public contract and role catalog.
    pub(crate) effective_digest: String,
}

/// The facts of the ②-a segment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ProjectFacts {
    /// The project epoch the baseline was frozen in.
    pub(crate) project_epoch: u64,
    /// The digest of the effective project baseline.
    pub(crate) effective_digest: String,
}

/// The facts of the ②-b segment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct OverviewFacts {
    /// The visibility cohort the snapshot covers.
    pub(crate) cohort: String,
    /// The version of the overview snapshot.
    pub(crate) overview_version: u64,
    /// The digest of the effective overview snapshot.
    pub(crate) effective_digest: String,
}

/// The facts of the ③ segment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RoleTaskFacts {
    /// The session this tail belongs to.
    pub(crate) session_id: String,
    /// The generation of that session.
    pub(crate) session_generation: u64,
    /// The generation of the context this tail continues.
    pub(crate) context_generation: u64,
    /// The digest of the concrete role-and-task tail this session carries.
    pub(crate) effective_digest: String,
}

/// Everything one plan is derived from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AssemblyRequest {
    /// The tier of the scope. Only `Intelligent` adds segments.
    pub(crate) tier: WorkspaceIntelligenceTier,
    /// Which entry asks for a plan.
    pub(crate) entry: AssemblyEntry,
    /// The safety scope every segment shares.
    pub(crate) scope: SharedScope,
    /// The control generation this request was admitted under.
    pub(crate) control_generation: u64,
    /// The storage revision this request was read under. It is verified at a commit and is never
    /// part of a prefix key.
    pub(crate) storage_revision: u64,
    /// The facts of ①.
    pub(crate) governance: GovernanceFacts,
    /// The facts of ②-a.
    pub(crate) project: ProjectFacts,
    /// The facts of ②-b.
    pub(crate) overview: OverviewFacts,
    /// The facts of ③.
    pub(crate) role_task: RoleTaskFacts,
    /// The digest of the effective rule set this request was read beside.
    ///
    /// Rule text is not a segment: approved rules keep their own single projection, so only their
    /// version facts travel with a plan.
    pub(crate) rules_effective_digest: String,
}

/// The version facts one plan's rule projection was read under.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RuleVersionFacts {
    /// The control generation.
    pub(crate) control_generation: u64,
    /// The storage revision: a commit-time fact, never a prefix key.
    pub(crate) storage_revision: u64,
    /// The digest of the effective rule set.
    pub(crate) effective_digest: String,
}

/// What a pre-send re-check of the rule version answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RuleVersionVerdict {
    /// Still current: the plan may be sent as it is.
    Current,
    /// The control generation moved: the switch, the policy or an authorization may have been
    /// revoked, so nothing of the plan may be reused.
    ControlGenerationChanged,
    /// The effective content moved: a rule was approved, retired or revoked, so the projection the
    /// plan was read beside has to be re-derived.
    EffectiveContentChanged,
}

/// The plan one request assembles to: the ordered segments with their identity keys, and the
/// version facts no prefix key may carry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AssemblyPlan {
    segments: Vec<SegmentIdentity>,
    rule_version: RuleVersionFacts,
}

impl AssemblyPlan {
    /// A plan that carries no segment at all.
    fn empty(rule_version: RuleVersionFacts) -> Self {
        Self {
            segments: Vec::new(),
            rule_version,
        }
    }

    /// The planned segments, in the contract order.
    pub(crate) fn segments(&self) -> &[SegmentIdentity] {
        &self.segments
    }

    /// Whether this request is planned nothing at all.
    pub(crate) fn is_empty(&self) -> bool {
        self.segments.is_empty()
    }

    /// The rule version facts this plan was planned under, for the pre-send re-check.
    pub(crate) fn rule_version(&self) -> &RuleVersionFacts {
        &self.rule_version
    }

    /// The storage revision this plan was read under.
    ///
    /// It is verified at a commit and is deliberately not part of any segment key.
    pub(crate) fn storage_revision(&self) -> u64 {
        self.rule_version.storage_revision
    }
}

/// Builds the identity key of one segment.
///
/// It carries the shared safety scope, the control generation and the digest of that segment's
/// effective content, plus the segment's own structural facts - and never the storage revision: a
/// pending change moves a store's revision without changing what is effective, so a key that carried
/// it would invalidate every prefix on every write. Every producer of a key in this tree builds it
/// here, so the plan and the shared baseline cannot drift apart.
pub(crate) fn segment_identity(
    segment: ContextSegment,
    scope: &SharedScope,
    control_generation: u64,
    effective_digest: &str,
    facts: SegmentFacts,
) -> SegmentIdentity {
    SegmentIdentity {
        segment,
        scope: scope.clone(),
        control_generation,
        effective_digest: effective_digest.to_owned(),
        facts,
    }
}

/// Re-checks, before a send, whether a plan's rule version is still the one in force.
///
/// The two dimensions are kept apart on purpose. A control generation that moved may mean a revoked
/// authorization, so it is answered first and refuses everything. An effective digest that moved
/// means the rule projection has to be re-derived. A storage revision that moved alone is a pending
/// change: it is a commit-time fact and never invalidates a prefix.
pub(crate) fn revalidate_rule_version(
    planned: &RuleVersionFacts,
    current: &RuleVersionFacts,
) -> RuleVersionVerdict {
    // Authorization first: a control generation that moved may mean a revoked switch, policy or
    // authorization, so it refuses the whole plan before content is even compared.
    if planned.control_generation != current.control_generation {
        return RuleVersionVerdict::ControlGenerationChanged;
    }
    if planned.effective_digest != current.effective_digest {
        return RuleVersionVerdict::EffectiveContentChanged;
    }
    // A storage revision that moved on its own is a pending change: it is verified at a commit and
    // never invalidates a prefix.
    RuleVersionVerdict::Current
}

/// Plans one request: the segment order and the identity key of every segment.
///
/// An `Off` or `Baseline` scope adds no segment and no identity, and an ordinary session is planned
/// nothing, so no governance context can reach it.
pub(crate) fn plan(request: &AssemblyRequest) -> AssemblyPlan {
    let rule_version = RuleVersionFacts {
        control_generation: request.control_generation,
        storage_revision: request.storage_revision,
        effective_digest: request.rules_effective_digest.clone(),
    };
    // Only an `Intelligent` scope adds segments, and only a governance entry may carry them.
    let AssemblyEntry::GovernanceRole { role } = &request.entry else {
        return AssemblyPlan::empty(rule_version);
    };
    if request.tier != WorkspaceIntelligenceTier::Intelligent {
        return AssemblyPlan::empty(rule_version);
    }

    let identity = |segment: ContextSegment, facts: SegmentFacts, effective_digest: &str| {
        segment_identity(
            segment,
            &request.scope,
            request.control_generation,
            effective_digest,
            facts,
        )
    };
    // The order is the contract: the segment that changes most often sits last, so a change in ③
    // leaves every earlier key intact.
    let segments = vec![
        identity(
            ContextSegment::GovernanceContract,
            SegmentFacts::Governance {
                public_contract_version: request.governance.public_contract_version,
            },
            &request.governance.effective_digest,
        ),
        identity(
            ContextSegment::ProjectBaseline,
            SegmentFacts::Project {
                project_epoch: request.project.project_epoch,
            },
            &request.project.effective_digest,
        ),
        identity(
            ContextSegment::SessionOverview,
            SegmentFacts::Overview {
                cohort: request.overview.cohort.clone(),
                overview_version: request.overview.overview_version,
            },
            &request.overview.effective_digest,
        ),
        identity(
            ContextSegment::RoleAndTask,
            SegmentFacts::RoleTask {
                session_id: request.role_task.session_id.clone(),
                session_generation: request.role_task.session_generation,
                context_generation: request.role_task.context_generation,
                role: role.clone(),
            },
            &request.role_task.effective_digest,
        ),
    ];
    AssemblyPlan {
        segments,
        rule_version,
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

    fn request() -> AssemblyRequest {
        AssemblyRequest {
            tier: WorkspaceIntelligenceTier::Intelligent,
            entry: AssemblyEntry::GovernanceRole {
                role: "permission-manager".to_owned(),
            },
            scope: scope(),
            control_generation: 7,
            storage_revision: 41,
            governance: GovernanceFacts {
                public_contract_version: 3,
                effective_digest: "governance-digest".to_owned(),
            },
            project: ProjectFacts {
                project_epoch: 5,
                effective_digest: "project-digest".to_owned(),
            },
            overview: OverviewFacts {
                cohort: "cohort-a".to_owned(),
                overview_version: 9,
                effective_digest: "overview-digest".to_owned(),
            },
            role_task: RoleTaskFacts {
                session_id: "session-a".to_owned(),
                session_generation: 2,
                context_generation: 11,
                effective_digest: "tail-digest".to_owned(),
            },
            rules_effective_digest: "rules-digest".to_owned(),
        }
    }

    /// The contract order, asserted as a whole so a reordering cannot pass unnoticed.
    #[test]
    fn an_intelligent_governance_entry_is_planned_in_the_contract_order() {
        let planned = plan(&request());

        assert_eq!(
            planned
                .segments()
                .iter()
                .map(|identity| identity.segment)
                .collect::<Vec<_>>(),
            vec![
                ContextSegment::GovernanceContract,
                ContextSegment::ProjectBaseline,
                ContextSegment::SessionOverview,
                ContextSegment::RoleAndTask,
            ],
            "the segment that changes most often sits last"
        );
    }

    /// Blocks the shared prefix being keyed by anything session-private: two sessions of one
    /// workspace read the same ①, ②-a and ②-b keys and differ only in ③.
    #[test]
    fn two_sessions_of_one_workspace_share_the_shared_prefix() {
        let first = plan(&request());
        let mut other = request();
        other.role_task = RoleTaskFacts {
            session_id: "session-b".to_owned(),
            session_generation: 4,
            context_generation: 2,
            effective_digest: "other-tail-digest".to_owned(),
        };
        let second = plan(&other);

        assert_eq!(first.segments().len(), 4);
        assert_eq!(
            &first.segments()[..3],
            &second.segments()[..3],
            "one workspace, one authorization view and one control generation share the prefix"
        );
        assert_ne!(
            first.segments()[3],
            second.segments()[3],
            "the role-and-task tail is session-private"
        );
    }

    /// Blocks a pending change invalidating a prefix: a store revision that moved while nothing
    /// effective changed is a commit-time fact, so no key may carry it.
    #[test]
    fn a_pending_change_does_not_invalidate_the_prefix() {
        let planned = plan(&request());
        let mut pending = request();
        pending.storage_revision = 42;
        let current = plan(&pending);

        assert_eq!(
            planned.segments(),
            current.segments(),
            "a pending change moves no effective content, so no prefix key moves"
        );
        assert_eq!(planned.storage_revision(), 41);
        assert_eq!(current.storage_revision(), 42);
        assert_eq!(
            revalidate_rule_version(planned.rule_version(), current.rule_version()),
            RuleVersionVerdict::Current,
            "a pending change is not a revocation"
        );
    }

    /// Blocks a revocation or a control change being served from an old plan: both have to be
    /// answered before a send, and the authorization dimension is answered first.
    #[test]
    fn a_revocation_and_a_control_generation_change_both_invalidate_the_plan() {
        let planned = plan(&request());

        let mut revoked = request();
        revoked.rules_effective_digest = "rules-digest-after-revocation".to_owned();
        assert_eq!(
            revalidate_rule_version(planned.rule_version(), plan(&revoked).rule_version()),
            RuleVersionVerdict::EffectiveContentChanged,
            "a revoked rule changes what is effective"
        );

        let mut rebased = request();
        rebased.control_generation = 8;
        assert_eq!(
            revalidate_rule_version(planned.rule_version(), plan(&rebased).rule_version()),
            RuleVersionVerdict::ControlGenerationChanged,
            "a control generation that moved may mean a revoked authorization"
        );
        assert!(
            planned
                .segments()
                .iter()
                .zip(plan(&rebased).segments())
                .all(|(before, after)| before != after),
            "a control generation is part of every key"
        );

        let mut both = request();
        both.control_generation = 8;
        both.rules_effective_digest = "rules-digest-after-revocation".to_owned();
        assert_eq!(
            revalidate_rule_version(planned.rule_version(), plan(&both).rule_version()),
            RuleVersionVerdict::ControlGenerationChanged,
            "authorization is answered before content"
        );
    }

    /// Blocks cross-scope reuse: an owner, a workspace or an authorization view that differs shares
    /// no segment at all.
    #[test]
    fn no_prefix_is_shared_across_an_owner_a_workspace_or_an_authorization_view() {
        let planned = plan(&request());

        let mut other_owner = request();
        other_owner.scope.owner = "owner-b".to_owned();
        let mut other_workspace = request();
        other_workspace.scope.workspace = "workspace-2".to_owned();
        let mut other_view = request();
        other_view.scope.authorization_view = "view-2".to_owned();

        for other in [other_owner, other_workspace, other_view] {
            let planned_other = plan(&other);
            assert_eq!(planned_other.segments().len(), 4);
            assert!(
                planned
                    .segments()
                    .iter()
                    .zip(planned_other.segments())
                    .all(|(mine, theirs)| mine != theirs),
                "a shared baseline is never reused across an isolation dimension"
            );
        }
    }

    /// Blocks an unstable plan: the same request must plan the same segments in the same order.
    #[test]
    fn one_request_always_plans_the_same_plan() {
        assert_eq!(plan(&request()), plan(&request()));
    }

    /// Blocks the current role leaking into the family prefix: ① is the same bytes for every
    /// admitted role, and the detailed role template is activated in ③.
    #[test]
    fn the_public_contract_carries_no_current_role() {
        let first = plan(&request());
        let mut other_role = request();
        other_role.entry = AssemblyEntry::GovernanceRole {
            role: "rules-generator".to_owned(),
        };
        let second = plan(&other_role);

        assert_eq!(
            first.segments()[0],
            second.segments()[0],
            "every admitted role of one family reads the same public contract"
        );
        assert_ne!(
            first.segments()[3],
            second.segments()[3],
            "the role itself is activated in the session tail"
        );
        assert_eq!(
            first.segments()[3].facts,
            SegmentFacts::RoleTask {
                session_id: "session-a".to_owned(),
                session_generation: 2,
                context_generation: 11,
                role: "permission-manager".to_owned(),
            }
        );
    }

    /// Blocks governance context reaching an ordinary business session.
    #[test]
    fn an_ordinary_session_is_planned_nothing() {
        let mut ordinary = request();
        ordinary.entry = AssemblyEntry::OrdinarySession;
        let planned = plan(&ordinary);

        assert!(planned.is_empty());
        assert!(
            planned.segments().is_empty(),
            "an ordinary session receives no governance segment and no identity"
        );
    }

    /// Blocks an off or baseline scope gaining a segment or an identity.
    #[test]
    fn an_off_or_baseline_scope_is_planned_nothing() {
        for tier in [
            WorkspaceIntelligenceTier::Off,
            WorkspaceIntelligenceTier::Baseline,
        ] {
            let mut request = request();
            request.tier = tier;
            let planned = plan(&request);

            assert!(planned.is_empty(), "{tier:?} adds no segment");
            assert!(planned.segments().is_empty());
        }
    }

    /// Blocks approved rules being folded into a shared segment: they keep their own single
    /// projection, so only their version facts travel with a plan.
    #[test]
    fn approved_rules_are_not_a_segment() {
        let planned = plan(&request());
        let mut other_rules = request();
        other_rules.rules_effective_digest = "rules-digest-after-approval".to_owned();
        let changed = plan(&other_rules);

        assert_eq!(
            planned.segments(),
            changed.segments(),
            "rule text is never a segment, so a rule change moves no segment key"
        );
        assert_ne!(planned.rule_version(), changed.rule_version());
        assert_eq!(
            revalidate_rule_version(planned.rule_version(), changed.rule_version()),
            RuleVersionVerdict::EffectiveContentChanged
        );
    }

    /// Blocks the project baseline being folded into the system-prompt segment: a cognition
    /// snapshot travels as its own versioned baseline.
    #[test]
    fn the_project_baseline_is_its_own_segment_and_not_the_system_prompt() {
        let planned = plan(&request());
        let mut rebased = request();
        rebased.project = ProjectFacts {
            project_epoch: 6,
            effective_digest: "project-digest-after-rebase".to_owned(),
        };
        let after = plan(&rebased);

        assert_eq!(planned.segments()[0], after.segments()[0]);
        assert_ne!(
            planned.segments()[1],
            after.segments()[1],
            "a project rebase moves the baseline key and nothing before it"
        );
    }
}
