//! The one caller of the rules projection: what a turn's system prompt carries.
//!
//! Every case drives the real scope resolution, the real control record and the real candidate
//! store over one temporary user root. No case boots a host, starts a scan, calls a model or
//! touches a network.
//!
//! What these cases pin is the delivery contract: the template-built core stays byte-identical as
//! the prefix, a later turn appends only what is new, a rule that left the effective set is
//! invalidated by an appended line and never rewritten, an OFF or baseline scope injects nothing
//! and reads no candidate document, a compaction rebuilds from the currently effective set alone,
//! and the whole path writes no repository file.
use super::*;

use crate::service::workspace_intelligence::rules_injection::{
    append_rules_tail, note_compaction, system_prompt_with_rules, DeliveredRules, RulesTail,
    MAX_TRACKED_SESSIONS, RULES_SCOPE_NOT_INTELLIGENT_CODE, RULES_STORE_REFUSED_CODE,
};
use crate::service::workspace_intelligence::rules_projection::{
    APPENDED_CODE, NOTHING_TO_APPEND_CODE, PROJECTION_COMPLETE_CODE, RULES_SECTION_TITLE,
};
use openbitfun_services_core::workspace_intelligence_rules_candidate_store::{
    decide_candidate, record_pending_candidates, CandidateDecision, CandidateProvenance,
    PendingCandidate, RULES_CANDIDATES_DIRECTORY,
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

    /// Composes one turn's system prompt for this scope.
    async fn prompt(&self, session_id: &str, core: &str) -> (String, RulesTail) {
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

/// Blocks the regression where an OFF or baseline scope still reads its candidate document, or
/// injects a section into a workspace that never enabled the feature.
#[tokio::test]
async fn an_off_or_baseline_scope_injects_nothing_and_reads_no_effective_set() {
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
        tail.code, RULES_SCOPE_NOT_INTELLIGENT_CODE,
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
    assert_eq!(
        memory.plan("session-bounded-127", &effective, 1).code,
        NOTHING_TO_APPEND_CODE
    );
}
