//! The one caller of the rules projection: what a turn's system prompt carries.
//!
//! Every case drives the real scope resolution, the real control record and the real candidate
//! store over one temporary user root. No case boots a host, starts a scan, calls a model or
//! touches a network.
//!
//! What these cases pin is the delivery contract: the template-built core stays byte-identical as
//! the prefix, a later turn appends only what is new, a rule that left the effective set is
//! invalidated by an appended line and never rewritten, an OFF scope injects nothing and reads no
//! candidate document while a baseline (`on`, no workspace model) and an intelligent scope both
//! inject, a compaction rebuilds from the currently effective set alone, and the whole path writes
//! no repository file.
use super::*;

use crate::service::workspace_intelligence::rules_injection::{
    append_rules_tail, installed, note_compaction, note_sent, revalidate_before_send,
    system_prompt_with_rules, system_prompt_with_rules_in, DeliveredRules, RulesCredential,
    RulesTail, SendGate, SharedSnapshots, MAX_SHARED_SNAPSHOTS, MAX_TRACKED_SESSIONS,
    RULES_SCOPE_OFF_CODE, RULES_STORE_REFUSED_CODE,
};
use crate::service::workspace_intelligence::rules_projection::{
    APPENDED_CODE, APPEND_BOUND_CODE, NOTHING_TO_APPEND_CODE, PROJECTION_COMPLETE_CODE,
    PROJECTION_OVERFLOW_CODE, RULES_SECTION_TITLE,
};
use openbitfun_services_core::workspace_intelligence_rules_candidate_store::{
    append_human_rule, decide_candidate, read_merge_input, record_pending_candidates,
    CandidateDecision, CandidateProvenance, PendingCandidate, RULES_CANDIDATES_DIRECTORY,
};

/// The workspace every case delivers rules for.
const WORKSPACE: &str = "workspace-inject";
/// The model reference an intelligent scope stores.
const MODEL: &str = "workspace-model-inject";
/// The source revision a proposal states.
const REVISION: &str = "revision-1";
/// The core system prompt every case appends to.
const CORE: &str = "## System\n\nYou are OpenBitFun, an agent that edits code.\n";

/// One enabled, intelligent scope over its own temporary user root.
struct Scope {
    fixture: Fixture,
    scope: String,
}

/// Boots one anchor and one control record with the switch on and no workspace model: the baseline
/// tier, which injects the effective set without a model.
async fn baseline() -> Scope {
    let fixture = Fixture::new().await;
    let host_id = fixture.anchor().await;
    let scope = fixture.scope(&host_id, WORKSPACE);
    fixture.seed_control(&scope, true, None).await;
    Scope { fixture, scope }
}

/// Boots one anchor, one control record and its model reference: no host, no catalogue.
async fn intelligent() -> Scope {
    let fixture = Fixture::new().await;
    let host_id = fixture.anchor().await;
    let scope = fixture.scope(&host_id, WORKSPACE);
    fixture.seed_control(&scope, true, None).await;
    set_reference(&fixture, &scope, Some(MODEL)).await;
    Scope { fixture, scope }
}

/// Stores (or clears) the workspace model reference without touching the enable switch.
async fn set_reference(fixture: &Fixture, scope: &str, reference: Option<&str>) {
    let generation = fixture
        .control()
        .read(scope)
        .await
        .expect("the control record reads")
        .expect("the control record exists")
        .control_generation;
    fixture
        .control()
        .update(
            scope,
            ControlGenerationExpectation::Exactly(generation),
            WorkspaceIntelligenceControlPatch {
                model_ref: match reference {
                    Some(reference) => ControlFieldUpdate::Set(reference.to_owned()),
                    None => ControlFieldUpdate::Keep,
                },
                ..Default::default()
            },
        )
        .await
        .expect("the reference is stored");
}

impl Scope {
    /// The candidate store root this scope is filed under.
    fn candidates_root(&self) -> PathBuf {
        self.fixture.paths.workspace_intelligence_rules_candidates_dir()
    }

    /// The one document the store files this scope in.
    fn candidate_document(&self) -> PathBuf {
        let digest = Sha256::digest(self.scope.as_bytes());
        self.candidates_root()
            .join(RULES_CANDIDATES_DIRECTORY)
            .join(format!("{digest:x}.json"))
    }

    /// Records one proposal and answers its content-addressed id.
    async fn propose(&self, statement: &str) -> String {
        let candidate = PendingCandidate::content_addressed(
            statement,
            vec![CandidateProvenance::prompt(
                "session-inject-source",
                0,
                "turn-0",
                "message-0",
                "rev-0",
            )],
            Vec::new(),
        );
        record_pending_candidates(
            &self.candidates_root(),
            &self.scope,
            WORKSPACE,
            1,
            MODEL,
            REVISION,
            std::slice::from_ref(&candidate),
        )
        .await
        .expect("the proposal is recorded");
        candidate.candidate_id
    }

    /// Records one proposal and approves it, so it is effective.
    async fn approve(&self, statement: &str) -> String {
        let id = self.propose(statement).await;
        decide_candidate(
            &self.candidates_root(),
            &self.scope,
            WORKSPACE,
            &id,
            CandidateDecision::Approve,
        )
        .await
        .expect("the approval is recorded");
        id
    }

    /// Withdraws one approval: the rule stops being effective.
    async fn revoke(&self, candidate_id: &str) {
        decide_candidate(
            &self.candidates_root(),
            &self.scope,
            WORKSPACE,
            candidate_id,
            CandidateDecision::Revoke,
        )
        .await
        .expect("the revoke is recorded");
    }

    /// Writes one human rule, which lands approved and effective with no model involved.
    async fn add_human(&self, statement: &str) {
        append_human_rule(&self.candidates_root(), &self.scope, WORKSPACE, 1, statement)
            .await
            .expect("the human rule is recorded");
    }

    /// Composes one turn's system prompt for this scope and confirms it at the send boundary.
    ///
    /// A turn that reaches a model is the only one that delivers: the boundary re-assembles the
    /// prompt under the authorization in force, exactly as the round executor does before it opens
    /// a request, and the delivery is recorded from the ticket that boundary answers.
    async fn prompt(&self, session_id: &str, core: &str) -> (String, RulesTail) {
        let (composed, tail, credential) = self.compose_with_credential(session_id, core).await;
        let Some(credential) = credential else {
            return (composed, tail);
        };
        match revalidate_before_send(&credential).await {
            SendGate::Send { ticket, .. } => {
                assert!(
                    note_sent(ticket),
                    "a confirmed send records the delivery"
                );
                (composed, tail)
            }
            SendGate::Rewrite { prompt, ticket, .. } => {
                if let Some(ticket) = ticket {
                    assert!(
                        note_sent(ticket),
                        "a re-assembled send records what it delivered"
                    );
                }
                (prompt, tail)
            }
        }
    }

    /// Composes one turn's system prompt without sending it.
    async fn compose(&self, session_id: &str, core: &str) -> (String, RulesTail) {
        let (prompt, tail, _) = self.compose_with_credential(session_id, core).await;
        (prompt, tail)
    }

    /// Composes one turn's system prompt and answers the credential that binds it to its request.
    async fn compose_with_credential(
        &self,
        session_id: &str,
        core: &str,
    ) -> (String, RulesTail, Option<RulesCredential>) {
        system_prompt_with_rules(
            core.to_owned(),
            self.fixture.paths.as_ref(),
            session_id,
            WORKSPACE,
        )
        .await
    }
}

/// The bytes the delivered core occupies as the prefix of an assembled prompt.
fn prefix(prompt: &str, core: &str) -> Vec<u8> {
    let end = prompt.len().min(core.len());
    prompt.as_bytes()[..end].to_vec()
}

/// Every file under `root`, as a sorted list of its relative path and its bytes.
fn snapshot(root: &Path) -> Vec<(String, Vec<u8>)> {
    fn walk(root: &Path, dir: &Path, files: &mut Vec<(String, Vec<u8>)>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries {
            let entry = entry.expect("a directory entry");
            let path = entry.path();
            if path.is_dir() {
                walk(root, &path, files);
                continue;
            }
            let relative = path
                .strip_prefix(root)
                .expect("a path under the root")
                .to_string_lossy()
                .replace('\\', "/");
            files.push((relative, std::fs::read(&path).expect("a readable file")));
        }
    }
    let mut files = Vec::new();
    walk(root, root, &mut files);
    files.sort();
    files
}

/// Blocks the regression where the rules tail replaces, precedes or rewrites the template-bodied
/// system prompt the model's prompt cache keys on.
#[tokio::test]
async fn an_intelligent_scope_appends_the_rules_tail_after_the_template() {
    let scope = intelligent().await;
    scope.approve("keep the focused test green").await;
    scope.approve("prefer unit tests").await;

    let (prompt, tail) = scope.prompt("session-inject-first", CORE).await;

    assert_eq!(tail.code, PROJECTION_COMPLETE_CODE, "the whole set was delivered");
    assert_eq!(
        tail.appended, tail.text,
        "a first delivery appends everything it carries"
    );
    assert_eq!(
        prefix(&prompt, CORE),
        CORE.as_bytes(),
        "the template-built core is byte-identical as the prefix"
    );
    assert!(
        prompt.len() > CORE.len(),
        "the tail is appended after the core, not instead of it"
    );
    assert_eq!(
        prompt,
        append_rules_tail(CORE.to_owned(), tail.text.as_deref()),
        "the assembly is exactly the core plus the composed tail"
    );
    let section = prompt
        .find(RULES_SECTION_TITLE)
        .expect("the section travels in the prompt");
    assert!(
        section > CORE.len() - 1,
        "the section starts after the whole core"
    );
    assert_eq!(
        prompt.matches(RULES_SECTION_TITLE).count(),
        1,
        "the section is delivered once"
    );
    for statement in ["keep the focused test green", "prefer unit tests"] {
        assert_eq!(
            prompt.matches(statement).count(),
            1,
            "each effective rule appears exactly once"
        );
    }
}

/// Blocks the regression where every turn re-appends the whole section, which grows the prompt
/// without adding a rule and breaks the prefix a prompt cache depends on.
#[tokio::test]
async fn the_second_turn_appends_only_the_new_rules() {
    let scope = intelligent().await;
    scope.approve("keep the focused test green").await;
    let (first, first_tail) = scope.prompt("session-inject-second", CORE).await;
    assert_eq!(first_tail.code, PROJECTION_COMPLETE_CODE);

    scope.approve("prefer unit tests").await;
    let (second, second_tail) = scope.prompt("session-inject-second", CORE).await;

    assert_eq!(second_tail.code, APPENDED_CODE);
    assert_eq!(
        second_tail.appended.as_deref(),
        Some("- prefer unit tests\n"),
        "only the rule this Session has not seen is appended"
    );
    assert_eq!(
        &second.as_bytes()[..first.len()],
        first.as_bytes(),
        "the delivered prefix is byte-identical across turns"
    );
    assert_eq!(
        second,
        format!("{first}- prefer unit tests\n"),
        "the turn carries the whole projection, and its addition only at the end"
    );
    assert_eq!(
        second.matches("keep the focused test green").count(),
        1,
        "a delivered rule is never repeated"
    );
    assert_eq!(second.matches("prefer unit tests").count(), 1);

    let (third, third_tail) = scope.prompt("session-inject-second", CORE).await;
    assert_eq!(
        third_tail.code, NOTHING_TO_APPEND_CODE,
        "an unchanged effective set appends nothing"
    );
    assert_eq!(third_tail.appended, None, "nothing new is reported");
    assert_eq!(third, second, "and the prompt is exactly the previous one");
}

/// Blocks the regression where a rule that left the effective set is edited out of the delivered
/// text, which rewrites the prefix and leaves the reader with a rule nobody withdrew.
#[tokio::test]
async fn a_retired_rule_is_invalidated_by_an_appended_line_and_never_rewritten() {
    let scope = intelligent().await;
    scope.approve("keep the focused test green").await;
    let withdrawn = scope.approve("prefer unit tests").await;
    let (first, _) = scope.prompt("session-inject-retire", CORE).await;
    assert!(first.contains("prefer unit tests"));

    scope.revoke(&withdrawn).await;
    let (second, tail) = scope.prompt("session-inject-retire", CORE).await;

    assert_eq!(tail.code, APPENDED_CODE);
    assert_eq!(
        tail.appended.as_deref(),
        Some("- Invalidate \"prefer unit tests\"\n"),
        "the withdrawal is an appended directive naming the rule"
    );
    assert_eq!(
        &second.as_bytes()[..first.len()],
        first.as_bytes(),
        "the earlier text is untouched byte for byte"
    );
    assert!(
        second.contains("- prefer unit tests"),
        "the delivered rule line is still there: an invalidation never deletes it"
    );

    let (third, repeated) = scope.prompt("session-inject-retire", CORE).await;
    assert_eq!(
        repeated.code, NOTHING_TO_APPEND_CODE,
        "a rule is invalidated once, not on every later turn"
    );
    assert_eq!(third, second);
}

/// Blocks the regression where a rule added to a saturated session is approved, listed as in force
/// and injected nowhere: an append that had to omit a rule leaves the session marked for a rebuild,
/// so the next assembly re-projects from the front - where human rules lead - instead of appending
/// forever to a tail that has no room.
#[tokio::test]
async fn a_rule_that_does_not_fit_a_saturated_tail_is_delivered_by_a_rebuild() {
    let scope = intelligent().await;
    // Two rules fill the projected bound and leave 166 bytes; a human rule's line is 1027.
    scope.approve(&format!("wide-{}", "x".repeat(8187))).await;
    scope
        .approve(&format!("narrow-{}", "y".repeat(7993)))
        .await;
    let (first, first_tail) = scope.prompt("session-saturated", CORE).await;
    assert_eq!(
        first_tail.code, PROJECTION_COMPLETE_CODE,
        "the whole effective set fitted the first delivery"
    );
    assert!(first.contains("wide-") && first.contains("narrow-"));

    // The human rule is 1024 bytes: the largest a human rule may carry.
    let human = format!("human-{}", "h".repeat(1018));
    scope.add_human(&human).await;
    let (saturated, saturated_tail) = scope.prompt("session-saturated", CORE).await;
    assert_eq!(
        saturated_tail.code, APPEND_BOUND_CODE,
        "this turn's append omitted the rule rather than truncating it"
    );
    assert!(!saturated.contains("human-"), "it cannot ride this turn's tail");

    let (rebuilt, rebuild_tail) = scope.prompt("session-saturated", CORE).await;
    assert!(
        rebuilt.contains("human-"),
        "the rule that is in force is finally delivered, instead of staying injected nowhere"
    );
    assert_eq!(
        rebuild_tail.appended, rebuild_tail.text,
        "the answer is a whole section at the front, not another append"
    );
    assert!(
        !rebuilt.contains("narrow-"),
        "the AI rule that no longer fits leaves the prompt: a rule the user typed outranks one the \
         model proposed"
    );

    // The effective set itself now overflows the section, so this front delivery could not carry
    // everything either. A rebuild cannot deliver the rule that is missing, so the machine must
    // settle: the same text, and one stable code, instead of alternating `projection_overflow` and
    // `append_bound_reached` for the rest of the Session's life.
    assert_eq!(
        rebuild_tail.code, PROJECTION_OVERFLOW_CODE,
        "the front delivery reports the shortfall of the set itself"
    );
    let (fourth, fourth_tail) = scope.prompt("session-saturated", CORE).await;
    let (fifth, fifth_tail) = scope.prompt("session-saturated", CORE).await;
    let (sixth, sixth_tail) = scope.prompt("session-saturated", CORE).await;

    for text in [&fourth, &fifth, &sixth] {
        assert_eq!(
            text, &rebuilt,
            "a stable workspace delivers a byte-identical projection on every later turn"
        );
        assert!(
            text.contains("human-"),
            "the rule that is in force is still delivered on every later turn"
        );
    }
    let codes = [
        rebuild_tail.code,
        fourth_tail.code,
        fifth_tail.code,
        sixth_tail.code,
    ];
    assert_eq!(
        codes[0], PROJECTION_OVERFLOW_CODE,
        "the front delivery names the set's own shortfall"
    );
    assert_eq!(
        &codes[1..],
        [APPEND_BOUND_CODE; 3],
        "every later turn on the same workspace answers one stable code: {codes:?}"
    );
}

/// One Session whose delivered section is too tight for even one more human rule: three AI rules
/// fill the bound exactly, and the human rule's front delivery leaves less than a human rule's line
/// free behind it, so no later write can ride an append.
///
/// The arithmetic is the point of this fixture - a looser one cannot tell a rebuild from an append:
/// the first front carries all three AI rules, `20 + 8195 + 7003 + 1153 = 16371` of the 16384 bound;
/// the front that the human rule's arrival produces carries `20 + 1027 + 8195 + 7003 = 16245` and
/// leaves `139` bytes, which is less than the `1027` bytes one 1024-byte human rule occupies. The
/// assertion below pins that, so the fixture cannot drift back to a loose shape that would let an
/// append deliver the next human rule and prove nothing about the rebuild.
///
/// Answers the human rule's statement and the wide AI rule's id.
async fn overflowed(session: &str) -> (Scope, String, String) {
    use crate::service::workspace_intelligence::rules_projection::MAX_PROJECTED_BYTES;
    use openbitfun_services_core::workspace_intelligence_rules_candidate_store::MAX_HUMAN_RULE_BYTES;

    let scope = intelligent().await;
    let wide = scope.approve(&format!("wide-{}", "x".repeat(8187))).await;
    scope
        .approve(&format!("medium-{}", "m".repeat(6993)))
        .await;
    scope
        .approve(&format!("narrow-{}", "y".repeat(1143)))
        .await;
    let _ = scope.prompt(session, CORE).await;
    let human = format!("human-{}", "h".repeat(1018));
    scope.add_human(&human).await;
    let _ = scope.prompt(session, CORE).await;
    let (_, front) = scope.prompt(session, CORE).await;
    assert_eq!(
        front.code, PROJECTION_OVERFLOW_CODE,
        "the effective set itself does not fit the section"
    );
    let free = MAX_PROJECTED_BYTES - front.text.as_deref().unwrap_or_default().len();
    assert!(
        free < MAX_HUMAN_RULE_BYTES + 3,
        "the fixture must leave less than one human rule's line free ({free} bytes left, a rule \
         needs {}) or an append could deliver the next human rule and this Session would prove \
         nothing about the rebuild",
        MAX_HUMAN_RULE_BYTES + 3
    );
    (scope, human, wide)
}

/// A rule the user types into a Session whose delivered section has no room left is still
/// delivered, and only a rebuild can deliver it.
///
/// The fixture is what makes this assertion mean something: `overflowed` leaves fewer free bytes
/// than one human rule's line, so this turn's append provably cannot carry the new rule - it reports
/// the omission, and the front is the only place the rule can appear. A machine that settles on
/// "the front already fell short, so never rebuild again" would leave the rule approved, listed as
/// in force and injected nowhere, which is the defect this test exists for. The earlier shape of
/// this test used a loose fixture (14 KiB free behind the front) where the append itself delivered
/// the rule, so neither the fix nor the rejected design could fail it.
#[tokio::test]
async fn a_human_rule_added_to_an_overflowed_session_is_delivered() {
    let (scope, first_human, _) = overflowed("session-overflow-human").await;
    let second_human = format!("late-{}", "L".repeat(1019));
    scope.add_human(&second_human).await;

    // The append has no room for it, and it is refused whole rather than truncated.
    let (saturated, saturated_tail) = scope.prompt("session-overflow-human", CORE).await;
    assert_eq!(
        saturated_tail.code, APPEND_BOUND_CODE,
        "the tail has no room for the rule the user just typed"
    );
    assert!(!saturated.contains("late-"));

    // So one rebuild delivers it, from the front where human rules lead.
    let (rebuilt, rebuild_tail) = scope.prompt("session-overflow-human", CORE).await;
    assert!(
        rebuilt.contains("late-"),
        "the rule the user just typed is delivered even though no append could carry it"
    );
    assert!(
        rebuilt.contains(&first_human),
        "and the human rule that was already delivered is still there"
    );
    assert_eq!(
        rebuild_tail.appended, rebuild_tail.text,
        "the answer is a whole section at the front, not another append"
    );

    // And it settles there: the same text, and one stable code, on every later turn.
    let (settled, settled_tail) = scope.prompt("session-overflow-human", CORE).await;
    let (third, third_tail) = scope.prompt("session-overflow-human", CORE).await;
    let (fourth, fourth_tail) = scope.prompt("session-overflow-human", CORE).await;
    assert_eq!(settled, rebuilt, "the projection settles on the rebuilt text");
    assert_eq!(third, settled);
    assert_eq!(fourth, settled);
    assert!(settled.contains("late-"), "the rule stays delivered from now on");
    assert_eq!(
        settled_tail.code, third_tail.code,
        "a stable workspace answers one stable code instead of alternating"
    );
    assert_eq!(fourth_tail.code, third_tail.code);
}

/// A withdrawal whose invalidation does not fit the saturated tail is still delivered: the set it
/// left has room at the front, so one rebuild drops the retired rule's line instead of leaving it in
/// the prompt forever.
#[tokio::test]
async fn an_overflowed_session_delivers_an_invalidation_it_could_not_append() {
    let (scope, _, wide) = overflowed("session-overflow-retire").await;
    scope.revoke(&wide).await;

    let (saturated, saturated_tail) = scope.prompt("session-overflow-retire", CORE).await;
    assert_eq!(
        saturated_tail.code, APPEND_BOUND_CODE,
        "the invalidation directive does not fit the saturated tail"
    );
    assert!(saturated.contains("wide-"), "it is still in the delivered text");

    let (rebuilt, rebuild_tail) = scope.prompt("session-overflow-retire", CORE).await;
    assert_eq!(
        rebuild_tail.appended, rebuild_tail.text,
        "the answer is a whole section at the front"
    );
    assert!(
        !rebuilt.contains("wide-"),
        "the retired rule is dropped from the prompt instead of being repeated without an \
         invalidation forever"
    );
    assert!(rebuilt.contains("human-"), "the rules in force are still delivered");
}

/// The projected section bound can hold a maximal human set - the drift guard for the three caps
#[test]
fn the_projected_bound_holds_a_maximal_human_set() {
    use crate::service::workspace_intelligence::rules_projection::MAX_PROJECTED_BYTES;
    use openbitfun_services_core::workspace_intelligence_rules_candidate_store::{
        MAX_HUMAN_RULES, MAX_HUMAN_RULES_BYTES,
    };

    // The section head is `## Workspace rules` plus its blank line, and every rule costs one
    // `- ` prefix and one line break around its own text.
    const SECTION_HEAD_BYTES: usize = 20;
    const LINE_OVERHEAD_BYTES: usize = 3;
    let worst_case =
        MAX_HUMAN_RULES_BYTES + MAX_HUMAN_RULES * LINE_OVERHEAD_BYTES + SECTION_HEAD_BYTES;
    assert!(
        MAX_PROJECTED_BYTES >= worst_case,
        "a maximal human set needs {worst_case} bytes of section but the bound is {MAX_PROJECTED_BYTES}"
    );
}

/// Blocks the regression where an OFF scope still reads its candidate document, or injects a
/// section into a workspace whose switch is off.
#[tokio::test]
async fn an_off_scope_injects_nothing_and_reads_no_effective_set() {
    let fixture = Fixture::new().await;
    let host_id = fixture.anchor().await;
    let scope_id = fixture.scope(&host_id, WORKSPACE);
    fixture.seed_control(&scope_id, false, None).await;
    let scope = Scope {
        fixture,
        scope: scope_id,
    };
    // A document the store cannot parse sits exactly where this scope's candidates live: if the
    // assembly read it, the answer would be the store's own refusal code instead of the tier's.
    let document = scope.candidate_document();
    std::fs::create_dir_all(document.parent().unwrap()).expect("the fixture directory");
    std::fs::write(&document, b"{ not a candidate document").expect("the poisoned document");
    let before = std::fs::read(&document).expect("the document reads");

    let (prompt, tail) = scope.prompt("session-inject-off", CORE).await;

    assert_eq!(
        tail.code, RULES_SCOPE_OFF_CODE,
        "the tier decided, so no candidate document was read"
    );
    assert!(tail.is_empty(), "nothing is injected");
    assert_eq!(prompt, CORE, "the system prompt is the core alone");
    assert_eq!(
        std::fs::read(&document).expect("the document still reads"),
        before,
        "the document is untouched"
    );

    // And the poison really would have been hit: the same document, on an enabled scope, is a
    // store refusal. This is what proves the read above did not happen.
    set_reference(&scope.fixture, &scope.scope, Some(MODEL)).await;
    let enabled = scope.fixture.control();
    let generation = enabled
        .read(&scope.scope)
        .await
        .unwrap()
        .unwrap()
        .control_generation;
    enabled
        .update(
            &scope.scope,
            ControlGenerationExpectation::Exactly(generation),
            WorkspaceIntelligenceControlPatch {
                enabled: ControlFieldUpdate::Set(true),
                ..Default::default()
            },
        )
        .await
        .expect("the scope is enabled");
    let (_, enabled_tail) = scope.prompt("session-inject-off", CORE).await;
    assert_eq!(
        enabled_tail.code, RULES_STORE_REFUSED_CODE,
        "an enabled scope does read the document, so the OFF case proved the absence of that read"
    );
}

/// Blocks the regression where the injection path still requires the `Intelligent` tier: a scope
/// with the switch on and no workspace model injects the rules that are already effective, and it
/// still resolves no model to do it.
#[tokio::test]
async fn a_baseline_scope_injects_the_effective_set() {
    let scope = baseline().await;
    scope.approve("keep the focused test green").await;
    scope.approve("prefer unit tests").await;

    let (prompt, tail) = scope.prompt("session-inject-baseline", CORE).await;

    assert_eq!(
        tail.code, PROJECTION_COMPLETE_CODE,
        "a baseline workspace carries its whole effective set"
    );
    assert_eq!(
        prefix(&prompt, CORE),
        CORE.as_bytes(),
        "the template-built core is still byte-identical as the prefix"
    );
    assert_eq!(
        prompt,
        append_rules_tail(
            CORE.to_owned(),
            Some("## Workspace rules\n\n- keep the focused test green\n- prefer unit tests\n")
        ),
        "the injected context is the effective set, in recording order"
    );
}

/// A rule a human wrote is injected at the baseline tier: it needs no model, no classification and
/// no approval step, so the switch alone is enough for it to reach the prompt.
#[tokio::test]
async fn a_human_rule_is_injected_at_baseline() {
    let scope = baseline().await;
    scope.add_human("never edit generated files by hand").await;

    let (prompt, tail) = scope.prompt("session-inject-human", CORE).await;

    assert_eq!(tail.code, PROJECTION_COMPLETE_CODE);
    assert_eq!(
        prompt,
        append_rules_tail(
            CORE.to_owned(),
            Some("## Workspace rules\n\n- never edit generated files by hand\n")
        ),
        "the human rule is injected at the baseline tier"
    );
}

/// A compaction rebuilds from the effective set alone, so a rule retired before it appears nowhere
/// afterwards - including when the rule that survives is one a human wrote.
#[tokio::test]
async fn a_compaction_rebuild_after_a_human_rule_keeps_only_what_is_effective() {
    let scope = baseline().await;
    scope.add_human("never edit generated files by hand").await;
    let withdrawn = scope.approve("prefer unit tests").await;
    let (before, _) = scope.prompt("session-inject-human-compact", CORE).await;
    assert!(before.contains("prefer unit tests"));

    scope.revoke(&withdrawn).await;
    note_compaction("session-inject-human-compact");

    let (after, tail) = scope.prompt("session-inject-human-compact", CORE).await;

    assert_eq!(
        tail.code, PROJECTION_COMPLETE_CODE,
        "the rebuild is a whole section at the front"
    );
    assert_eq!(
        after,
        append_rules_tail(
            CORE.to_owned(),
            Some("## Workspace rules\n\n- never edit generated files by hand\n")
        ),
        "only the effective set survives the compaction"
    );
    assert!(
        !after.contains("prefer unit tests"),
        "a rule retired before the compaction appears nowhere afterwards"
    );
    assert!(
        !after.contains("Invalidate"),
        "a rebuild appends no directive: the earlier text is discarded, not corrected"
    );
}

/// Blocks the regression where a retired rule survives a compaction through the summary, or where
/// a rebuild appends the earlier tail on top of the new front.
#[tokio::test]
async fn a_compaction_rebuild_puts_only_currently_effective_rules_at_the_front_and_resets_the_delivered_tail()
{
    let scope = intelligent().await;
    scope.approve("keep the focused test green").await;
    let withdrawn = scope.approve("prefer unit tests").await;
    let (before, _) = scope.prompt("session-inject-compact", CORE).await;
    assert!(before.contains("prefer unit tests"));

    scope.revoke(&withdrawn).await;
    scope.approve("prefer integration tests").await;
    note_compaction("session-inject-compact");

    let (after, tail) = scope.prompt("session-inject-compact", CORE).await;

    assert_eq!(
        tail.code, PROJECTION_COMPLETE_CODE,
        "the rebuild is a whole section at the front, not an append"
    );
    assert_eq!(
        after,
        append_rules_tail(
            CORE.to_owned(),
            Some(
                "## Workspace rules\n\n- keep the focused test green\n\
                 - prefer integration tests\n"
            )
        ),
        "the rebuilt context carries the currently effective set and nothing else"
    );
    assert_eq!(
        prefix(&after, CORE),
        CORE.as_bytes(),
        "the rebuild is still appended after the template core"
    );
    assert_eq!(
        after.matches(RULES_SECTION_TITLE).count(),
        1,
        "the rebuilt context carries one section, at the front"
    );
    assert_eq!(
        after.matches("keep the focused test green").count(),
        1,
        "the effective rule is at the front"
    );
    assert_eq!(
        after.matches("prefer integration tests").count(),
        1,
        "a rule approved before the rebuild is delivered once"
    );
    assert!(
        !after.contains("prefer unit tests"),
        "a rule retired before the compaction appears nowhere afterwards"
    );
    assert!(
        !after.contains("Invalidate"),
        "a rebuild appends no directive: the earlier text is discarded, not corrected"
    );

    let (again, next) = scope.prompt("session-inject-compact", CORE).await;
    assert_eq!(
        next.code, NOTHING_TO_APPEND_CODE,
        "nothing is appended twice after a rebuild"
    );
    assert_eq!(next.appended, None);
    assert_eq!(again, after);
}

/// Blocks the regression where the injection path writes the file it renders for, or creates
/// anything in the workspace it reads rules about.
#[tokio::test]
async fn no_repository_file_is_written_by_the_injection_path() {
    let source = include_str!("../../rules_injection.rs");
    let production = source.split("#[cfg(test)]").next().unwrap();
    for forbidden in ["std::fs", "std::path", "tokio::", "log::", "File::"] {
        assert!(
            !production.contains(forbidden),
            "the injection path must not reach {forbidden}"
        );
    }
    for line in production.lines() {
        if line.trim_start().starts_with("//") {
            continue;
        }
        assert!(
            !line.contains("AGENTS.md"),
            "no code line names a file to write: {line}"
        );
    }

    let scope = intelligent().await;
    scope.approve("keep the focused test green").await;
    let workspace = scope.fixture.dir.path().join("workspace-tree");
    std::fs::create_dir_all(workspace.join("src")).expect("the fixture tree");
    std::fs::write(
        workspace.join("AGENTS.md"),
        "## Workspace rules\n\n- untouched by the injection path\n",
    )
    .expect("the fixture file");
    std::fs::write(workspace.join("src/lib.rs"), "fn main() {}\n").expect("the fixture file");
    let before = snapshot(scope.fixture.dir.path());

    let (_, first) = scope.prompt("session-inject-fs", CORE).await;
    let (_, second) = scope.prompt("session-inject-fs", CORE).await;
    assert_eq!(first.code, PROJECTION_COMPLETE_CODE);
    assert!(
        second.appended.is_none(),
        "the second turn adds nothing new"
    );

    assert_eq!(
        snapshot(scope.fixture.dir.path()),
        before,
        "the injection path wrote no file and created no directory"
    );
}

/// Blocks the regression where the delivered-projection memory grows without a bound, which turns a
/// per-turn convenience into an unbounded process-lifetime map.
#[tokio::test]
async fn the_delivered_memory_is_bounded() {
    let memory = DeliveredRules::new();
    let effective = vec![("cand-bounded-1".to_owned(), "keep one rule".to_owned())];
    for index in 0..(MAX_TRACKED_SESSIONS * 2) {
        let session = format!("session-bounded-{index}");
        assert_eq!(
            memory.plan(&session, &effective, 1).code,
            PROJECTION_COMPLETE_CODE
        );
    }
    assert_eq!(
        memory.tracked(),
        MAX_TRACKED_SESSIONS,
        "the memory evicts instead of growing without limit"
    );
    // The most recent Session is still tracked: eviction removes the least recently used entries.
    // A delivery is only recorded once a send confirms it, so the last Session is confirmed first.
    let ticket = memory
        .latest_ticket("session-bounded-127")
        .expect("the last Session keeps its plan");
    assert!(memory.note_sent(ticket));
    assert_eq!(
        memory.plan("session-bounded-127", &effective, 1).code,
        NOTHING_TO_APPEND_CODE
    );
}

/// Blocks an assembly that never reached a model being remembered as delivered.
#[tokio::test]
async fn an_assembly_that_was_never_sent_delivers_the_section_again() {
    let scope = intelligent().await;
    scope.approve("keep the focused test green").await;

    let (_, first) = scope.compose("session-inject-unsent", CORE).await;
    let (_, second) = scope.compose("session-inject-unsent", CORE).await;

    assert_eq!(first.code, PROJECTION_COMPLETE_CODE);
    assert_eq!(
        second.appended, first.appended,
        "a turn that never reached a model delivered nothing, so the next one still answers the whole section"
    );
}

/// Blocks naming a rule the model never read.
#[tokio::test]
async fn a_rule_revoked_before_the_send_is_never_named_to_the_model() {
    let scope = intelligent().await;
    let id = scope.approve("keep the focused test green").await;
    let (_, assembled) = scope.compose("session-inject-revoked", CORE).await;
    assert!(assembled.text.is_some());

    scope.revoke(&id).await;

    let (prompt, after) = scope.compose("session-inject-revoked", CORE).await;
    assert!(
        !prompt.contains("keep the focused test green"),
        "a rule the model never read is not named afterwards: {prompt}"
    );
    assert_eq!(after.appended, None);
}

/// Blocks a revoked rule reaching a model through a prompt that was already assembled.
#[tokio::test]
async fn a_revocation_between_the_assembly_and_the_send_reassembles_the_prompt() {
    let scope = intelligent().await;
    let id = scope.approve("keep the focused test green").await;
    let (composed, _, credential) = scope
        .compose_with_credential("session-inject-refuse", CORE)
        .await;
    assert!(composed.contains("keep the focused test green"));
    let credential = credential.expect("a rules-bound scope answers a credential");

    scope.revoke(&id).await;

    let gate = revalidate_before_send(&credential).await;
    let SendGate::Rewrite { prompt, .. } = gate else {
        panic!("a revoked rule may never be sent: {gate:?}");
    };
    assert_eq!(
        prompt, CORE,
        "the request carries the tail-less core the credential owns, and nothing revoked"
    );
}

/// Blocks a switched-off scope still sending the tail its prompt was assembled with.
#[tokio::test]
async fn a_scope_switched_off_between_the_assembly_and_the_send_reassembles_the_prompt() {
    let scope = intelligent().await;
    scope.approve("keep the focused test green").await;
    let (composed, _, credential) = scope
        .compose_with_credential("session-inject-off", CORE)
        .await;
    assert!(composed.contains("keep the focused test green"));
    let credential = credential.expect("a rules-bound scope answers a credential");

    let generation = scope
        .fixture
        .control()
        .read(&scope.scope)
        .await
        .expect("the control record reads")
        .expect("the control record exists")
        .control_generation;
    scope
        .fixture
        .control()
        .update(
            &scope.scope,
            ControlGenerationExpectation::Exactly(generation),
            WorkspaceIntelligenceControlPatch {
                enabled: ControlFieldUpdate::Set(false),
                ..Default::default()
            },
        )
        .await
        .expect("the switch is turned off");

    let gate = revalidate_before_send(&credential).await;
    let SendGate::Rewrite { prompt, ticket, .. } = gate else {
        panic!("a switched-off scope may never be sent a tail: {gate:?}");
    };
    assert_eq!(prompt, CORE, "an off scope carries the core alone");
    assert!(
        ticket.is_none(),
        "a prompt that carries no tail confirms nothing"
    );
}

/// Blocks a control change that keeps the switch on but moves the authorization view.
#[tokio::test]
async fn a_control_generation_change_between_the_assembly_and_the_send_reassembles_the_prompt() {
    let scope = intelligent().await;
    scope.approve("keep the focused test green").await;
    let (_, _, credential) = scope
        .compose_with_credential("session-inject-generation", CORE)
        .await;
    let credential = credential.expect("a rules-bound scope answers a credential");

    set_reference(&scope.fixture, &scope.scope, Some("workspace-model-inject-2")).await;

    let gate = revalidate_before_send(&credential).await;
    let SendGate::Rewrite { prompt, ticket, .. } = gate else {
        panic!("a moved authorization may never reuse the assembled plan: {gate:?}");
    };
    assert!(
        prompt.contains("keep the focused test green"),
        "the request carries the rules the current authorization answers"
    );
    assert!(
        ticket.is_some_and(|ticket| note_sent(ticket)),
        "the re-assembled request records what it delivered"
    );
}

/// Blocks a scope this host can no longer attribute sending an assembled tail.
#[tokio::test]
async fn a_scope_this_host_can_no_longer_resolve_reassembles_the_prompt() {
    let scope = intelligent().await;
    scope.approve("keep the focused test green").await;
    let (composed, _, credential) = scope
        .compose_with_credential("session-inject-anchor", CORE)
        .await;
    assert!(composed.contains("keep the focused test green"));
    let credential = credential.expect("a rules-bound scope answers a credential");

    std::fs::remove_file(
        WorkspaceIntelligenceHost::anchor_root_for_tests(&scope.fixture.paths)
            .join(HOST_ANCHOR_FILE_NAME),
    )
    .expect("the fixture anchor is removable");

    let gate = revalidate_before_send(&credential).await;
    let SendGate::Rewrite { prompt, ticket, .. } = gate else {
        panic!("an unattributable scope may never be sent a tail: {gate:?}");
    };
    assert_eq!(
        prompt, CORE,
        "a scope this host cannot attribute carries the core alone"
    );
    assert!(
        ticket.is_none(),
        "a prompt that carries no tail confirms nothing"
    );
}

/// Blocks the boundary answering a send on a credential the world still authorizes as if it had
/// moved, and blocks a confirmed send leaving the projection unrecorded.
#[tokio::test]
async fn an_unchanged_scope_answers_a_send_and_records_the_delivery() {
    let scope = intelligent().await;
    scope.approve("keep the focused test green").await;
    let (_, _, credential) = scope
        .compose_with_credential("session-inject-current", CORE)
        .await;
    let credential = credential.expect("a rules-bound scope answers a credential");

    let ticket = match revalidate_before_send(&credential).await {
        SendGate::Send { ticket, .. } => ticket,
        other => panic!("an unchanged scope answers a send: {other:?}"),
    };
    assert!(note_sent(ticket));

    let (_, next) = scope.compose("session-inject-current", CORE).await;
    assert_eq!(next.code, NOTHING_TO_APPEND_CODE);
    assert_eq!(next.appended, None);
}

/// Blocks a lost Session entry turning a tail-bearing request into an unchecked one.
///
/// The boundary used to look the Session up in a process-wide memory: an entry that was lost,
/// superseded or evicted answered "nothing to check" and let the already assembled tail through.
/// The credential binds the request to the prompt it carries, so the boundary re-assembles from the
/// tail-less core whatever the memory happens to hold.
#[tokio::test]
async fn a_lost_session_entry_cannot_turn_a_tail_bearing_request_into_an_unchecked_one() {
    let scope = intelligent().await;
    scope.approve("keep the focused test green").await;
    let (composed, _, credential) = scope
        .compose_with_credential("session-inject-forgotten", CORE)
        .await;
    assert!(composed.contains("keep the focused test green"));
    let credential = credential.expect("a rules-bound scope answers a credential");

    // This Session's plan is gone: another assembly answered no tail at all, which supersedes it.
    installed().plan_nothing("session-inject-forgotten");
    assert!(
        installed()
            .latest_ticket("session-inject-forgotten")
            .is_none(),
        "the process no longer holds a plan for this Session"
    );

    let gate = revalidate_before_send(&credential).await;
    let SendGate::Send { ticket, .. } = gate else {
        panic!("a request that carries a tail is always re-assembled: {gate:?}");
    };
    assert!(
        note_sent(ticket),
        "the re-assembled request records what it delivered"
    );

    let (_, next) = scope.compose("session-inject-forgotten", CORE).await;
    assert_eq!(
        next.appended, None,
        "the model was shown the whole section by that request"
    );
}

/// Blocks a request carrying a tail no boundary ever confirmed, and blocks an OFF scope paying for
/// a re-check it has nothing to protect from.
#[tokio::test]
async fn an_off_scope_has_nothing_to_check_at_the_send_boundary() {
    let fixture = Fixture::new().await;
    let host_id = fixture.anchor().await;
    let scope = fixture.scope(&host_id, WORKSPACE);
    fixture.seed_control(&scope, false, None).await;
    let scope = Scope { fixture, scope };

    let (prompt, tail, credential) = scope
        .compose_with_credential("session-inject-off-boundary", CORE)
        .await;

    assert_eq!(prompt, CORE);
    assert_eq!(tail.code, RULES_SCOPE_OFF_CODE);
    assert!(
        credential.is_none(),
        "a prompt that carries no tail binds no credential, so there is nothing to re-assemble"
    );
}

/// Blocks every Session of one scope re-rendering the same stable projection.
///
/// One immutable snapshot is built per path owner, scope, control generation and effective-set
/// digest, and every other Session reuses it: the rendered prefix is a fact of that key, never of
/// the Session that happened to read first.
#[tokio::test]
async fn a_scope_snapshot_is_built_once_and_reused_by_every_session() {
    let scope = intelligent().await;
    scope.approve("keep the focused test green").await;
    let memory = DeliveredRules::new();
    let snapshots = SharedSnapshots::new();

    let (first, _, _) = system_prompt_with_rules_in(
        CORE.to_owned(),
        scope.fixture.paths.as_ref(),
        "session-snapshot-a",
        WORKSPACE,
        &memory,
        &snapshots,
    )
    .await;
    let (second, _, _) = system_prompt_with_rules_in(
        CORE.to_owned(),
        scope.fixture.paths.as_ref(),
        "session-snapshot-b",
        WORKSPACE,
        &memory,
        &snapshots,
    )
    .await;
    let (third, _, _) = system_prompt_with_rules_in(
        CORE.to_owned(),
        scope.fixture.paths.as_ref(),
        "session-snapshot-c",
        WORKSPACE,
        &memory,
        &snapshots,
    )
    .await;

    assert_eq!(
        snapshots.stats(),
        (1, 2),
        "one snapshot is built and the other Sessions reuse it"
    );
    assert_eq!(snapshots.tracked(), 1);
    assert!(first.contains("keep the focused test green"));
    assert_eq!(first, second, "the same immutable projection reaches every Session");
    assert_eq!(second, third);
}

/// Blocks a reused snapshot outliving the effective set it was rendered from.
#[tokio::test]
async fn a_changed_effective_set_rebuilds_the_shared_snapshot() {
    let scope = intelligent().await;
    let id = scope.approve("keep the focused test green").await;
    let memory = DeliveredRules::new();
    let snapshots = SharedSnapshots::new();

    let (before, _, _) = system_prompt_with_rules_in(
        CORE.to_owned(),
        scope.fixture.paths.as_ref(),
        "session-snapshot-revoke",
        WORKSPACE,
        &memory,
        &snapshots,
    )
    .await;
    assert_eq!(snapshots.stats(), (1, 0));
    assert!(before.contains("keep the focused test green"));

    scope.revoke(&id).await;

    let (after, _, _) = system_prompt_with_rules_in(
        CORE.to_owned(),
        scope.fixture.paths.as_ref(),
        "session-snapshot-revoke",
        WORKSPACE,
        &memory,
        &snapshots,
    )
    .await;
    assert_eq!(
        snapshots.stats(),
        (2, 0),
        "a changed effective set builds a new snapshot"
    );
    assert!(
        !after.contains("keep the focused test green"),
        "the withdrawn rule leaves with the snapshot it was rendered into: {after}"
    );

    system_prompt_with_rules_in(
        CORE.to_owned(),
        scope.fixture.paths.as_ref(),
        "session-snapshot-revoke",
        WORKSPACE,
        &memory,
        &snapshots,
    )
    .await;
    assert_eq!(snapshots.stats(), (2, 1), "an unchanged world reuses it again");
}

/// Blocks a snapshot being reused under an authorization it was not read under.
#[tokio::test]
async fn a_moved_control_generation_rebuilds_the_shared_snapshot() {
    let scope = intelligent().await;
    scope.approve("keep the focused test green").await;
    let memory = DeliveredRules::new();
    let snapshots = SharedSnapshots::new();

    let (first, _, _) = system_prompt_with_rules_in(
        CORE.to_owned(),
        scope.fixture.paths.as_ref(),
        "session-snapshot-generation",
        WORKSPACE,
        &memory,
        &snapshots,
    )
    .await;
    assert_eq!(snapshots.stats(), (1, 0));

    // The authorization view moves: storing another model reference advances the control generation.
    set_reference(&scope.fixture, &scope.scope, Some("workspace-model-inject-2")).await;

    let (second, _, _) = system_prompt_with_rules_in(
        CORE.to_owned(),
        scope.fixture.paths.as_ref(),
        "session-snapshot-generation",
        WORKSPACE,
        &memory,
        &snapshots,
    )
    .await;
    assert_eq!(
        snapshots.stats(),
        (2, 0),
        "a moved authorization never reuses the snapshot it was not read under"
    );
    assert_eq!(
        first, second,
        "the same rules still render the same text under the new generation"
    );

    system_prompt_with_rules_in(
        CORE.to_owned(),
        scope.fixture.paths.as_ref(),
        "session-snapshot-generation",
        WORKSPACE,
        &memory,
        &snapshots,
    )
    .await;
    assert_eq!(snapshots.stats(), (2, 1));
}

/// Blocks a commit-time fact changing the effective prefix.
///
/// A storage revision is a fact of the document, not of the rules in force: a proposal nobody
/// approved moves it and leaves the effective set - and therefore the delivered prefix - alone.
#[tokio::test]
async fn a_storage_revision_that_keeps_the_effective_set_reuses_the_snapshot() {
    let scope = intelligent().await;
    scope.approve("keep the focused test green").await;
    let memory = DeliveredRules::new();
    let snapshots = SharedSnapshots::new();

    let (first, _, _) = system_prompt_with_rules_in(
        CORE.to_owned(),
        scope.fixture.paths.as_ref(),
        "session-snapshot-revision",
        WORKSPACE,
        &memory,
        &snapshots,
    )
    .await;
    assert_eq!(snapshots.stats(), (1, 0));
    let before = read_merge_input(&scope.candidates_root(), &scope.scope, WORKSPACE)
        .await
        .expect("the store reads")
        .revision;

    scope.propose("a proposal nobody approved").await;
    let after = read_merge_input(&scope.candidates_root(), &scope.scope, WORKSPACE)
        .await
        .expect("the store reads")
        .revision;
    assert!(after > before, "the storage revision moved");

    let (second, _, _) = system_prompt_with_rules_in(
        CORE.to_owned(),
        scope.fixture.paths.as_ref(),
        "session-snapshot-revision",
        WORKSPACE,
        &memory,
        &snapshots,
    )
    .await;
    assert_eq!(
        snapshots.stats(),
        (1, 1),
        "a storage revision that keeps the effective set reuses the snapshot"
    );
    assert_eq!(
        first, second,
        "the effective prefix does not change with a commit-time fact"
    );
}

/// Blocks one scope's rule text reaching another scope, or another owner's scope, through a shared
/// snapshot.
#[tokio::test]
async fn a_snapshot_is_never_shared_across_scopes_or_owners() {
    let fixture = Fixture::new().await;
    let host_id = fixture.anchor().await;
    let scope_a = fixture.scope(&host_id, "workspace-snapshot-a");
    let scope_b = fixture.scope(&host_id, "workspace-snapshot-b");
    fixture.seed_control(&scope_a, true, None).await;
    fixture.seed_control(&scope_b, true, None).await;
    let root = fixture.paths.workspace_intelligence_rules_candidates_dir();
    append_human_rule(&root, &scope_a, "workspace-snapshot-a", 1, "alpha rule")
        .await
        .expect("the human rule is recorded");
    append_human_rule(&root, &scope_b, "workspace-snapshot-b", 1, "beta rule")
        .await
        .expect("the human rule is recorded");

    let memory = DeliveredRules::new();
    let snapshots = SharedSnapshots::new();
    let (first, _, _) = system_prompt_with_rules_in(
        CORE.to_owned(),
        fixture.paths.as_ref(),
        "session-snapshot-scope-a",
        "workspace-snapshot-a",
        &memory,
        &snapshots,
    )
    .await;
    let (second, _, _) = system_prompt_with_rules_in(
        CORE.to_owned(),
        fixture.paths.as_ref(),
        "session-snapshot-scope-b",
        "workspace-snapshot-b",
        &memory,
        &snapshots,
    )
    .await;

    assert_eq!(snapshots.stats(), (2, 0), "two scopes build two snapshots");
    assert!(
        first.contains("alpha rule") && !first.contains("beta rule"),
        "one scope's rule never reaches another: {first}"
    );
    assert!(
        second.contains("beta rule") && !second.contains("alpha rule"),
        "one scope's rule never reaches another: {second}"
    );

    // Another owner reads the same workspace id and the same rule text: it never reuses the first
    // owner's snapshot.
    let other = Fixture::new().await;
    let other_host = other.anchor().await;
    let other_scope = other.scope(&other_host, "workspace-snapshot-a");
    other.seed_control(&other_scope, true, None).await;
    append_human_rule(
        &other.paths.workspace_intelligence_rules_candidates_dir(),
        &other_scope,
        "workspace-snapshot-a",
        1,
        "alpha rule",
    )
    .await
    .expect("the human rule is recorded");

    let (third, _, _) = system_prompt_with_rules_in(
        CORE.to_owned(),
        other.paths.as_ref(),
        "session-snapshot-owner",
        "workspace-snapshot-a",
        &memory,
        &snapshots,
    )
    .await;
    assert_eq!(
        snapshots.stats(),
        (3, 0),
        "another owner builds its own snapshot"
    );
    assert!(third.contains("alpha rule"));
}

/// Blocks the shared snapshot memory growing without a bound.
#[tokio::test]
async fn the_shared_snapshot_memory_is_bounded() {
    let fixture = Fixture::new().await;
    let host_id = fixture.anchor().await;
    let memory = DeliveredRules::new();
    let snapshots = SharedSnapshots::new();

    for index in 0..(MAX_SHARED_SNAPSHOTS + 2) {
        let workspace = format!("workspace-snapshot-bounded-{index}");
        let scope = fixture.scope(&host_id, &workspace);
        fixture.seed_control(&scope, true, None).await;
        append_human_rule(
            &fixture.paths.workspace_intelligence_rules_candidates_dir(),
            &scope,
            &workspace,
            1,
            "keep one rule",
        )
        .await
        .expect("the human rule is recorded");
        system_prompt_with_rules_in(
            CORE.to_owned(),
            fixture.paths.as_ref(),
            &format!("session-snapshot-bounded-{index}"),
            &workspace,
            &memory,
            &snapshots,
        )
        .await;
    }

    assert_eq!(
        snapshots.tracked(),
        MAX_SHARED_SNAPSHOTS,
        "the shared memory evicts instead of growing without limit"
    );
}
