//! One confirmed enable of an OFF scope, and the answer it produces.
//!
//! The switch and the decision are persisted before the outcome is built, so the
//! outcome reports the generation the promotion wrote. It never re-reads the record it
//! has just written: a record that becomes unreadable after the write must not turn a
//! completed enable into a refusal.
use super::*;
use crate::service::workspace_intelligence::confirm::ConfirmOutcome;
use crate::service::workspace_intelligence::legacy_preview::read_legacy_preview;
use crate::service::workspace_intelligence::migration::{
    MigrationDecision, MigrationSourceFingerprint,
};

const ID: &str = "workspace-confirm";

async fn bootstrap(fixture: &Fixture) -> WorkspaceIntelligenceHost {
    WorkspaceIntelligenceHost::bootstrap_with_options(
        Arc::clone(&fixture.paths),
        source(),
        WorkspaceIntelligenceHostSurface::Desktop,
        RuntimeDeployment::Embedded,
        options(sleeping()),
    )
    .await
}

/// The decision a surface would produce for this fixture's legacy source.
///
/// An absent database is a legitimate empty source, so the fingerprint compares
/// equal without the fixture having to seed one.
fn decision(paths: &PathManager) -> MigrationDecision {
    let preview =
        read_legacy_preview(&paths.memories_database_file(), &paths.memories_root_dir());
    MigrationDecision {
        idempotency_key: "decision-1".to_owned(),
        decided_at_unix_ms: 1_700_000_000_000,
        source: MigrationSourceFingerprint::from_preview(&preview.source),
        assignments: Vec::new(),
    }
}

#[tokio::test]
async fn a_completed_enable_reports_the_generation_the_promotion_wrote() {
    // An absent record: the promotion creates generation 1.
    let created = Fixture::new().await;
    created
        .publish(vec![local_record(&created, ID, "created")])
        .await;
    let host = bootstrap(&created).await;
    let permit = host
        .prepare_initial_enable(ID)
        .await
        .expect("the preparation must succeed");
    let outcome = host
        .confirm_initial_enable(ID, decision(&created.paths))
        .await
        .expect("the confirmation must succeed");
    assert_eq!(
        outcome,
        ConfirmOutcome::Enabled {
            generation: 1,
            intelligent: false,
        }
    );
    let host_id = created.anchor().await;
    let record = created
        .control()
        .read(&created.scope(&host_id, ID))
        .await
        .expect("readable")
        .expect("the confirmation stored a record");
    assert_eq!(record.enabled, Some(true));
    assert_eq!(
        record.control_generation, 1,
        "the answer reports the generation the promotion wrote"
    );
    drop(permit);

    // A pre-existing OFF record: the same enable moves exactly one generation.
    let advanced = Fixture::new().await;
    advanced
        .publish(vec![local_record(&advanced, ID, "advanced")])
        .await;
    let host_id = advanced.anchor().await;
    let scope = advanced.scope(&host_id, ID);
    // No execution binding: an OFF record is admitted through its absent binding,
    // which is the shape a disabled record has before its first enable.
    advanced.seed_control(&scope, false, None).await;
    let host = bootstrap(&advanced).await;
    let permit = host
        .prepare_initial_enable(ID)
        .await
        .expect("the preparation must succeed");
    let outcome = host
        .confirm_initial_enable(ID, decision(&advanced.paths))
        .await
        .expect("the confirmation must succeed");
    assert_eq!(
        outcome,
        ConfirmOutcome::Enabled {
            generation: 2,
            intelligent: false,
        }
    );
    let record = advanced
        .control()
        .read(&scope)
        .await
        .expect("readable")
        .expect("the confirmation stored a record");
    assert_eq!(record.control_generation, 2);
    drop(permit);
}

/// The answer of a completed enable never consults the record a second time.
///
/// No fixture can park the promotion between its control write and a later read,
/// so the property is pinned on the production source: the outcome is built from
/// the generation the promotion wrote, and the stable code the old second read
/// returned when that read failed is gone.
#[test]
fn the_enabled_answer_comes_from_the_promotion_and_not_a_second_read() {
    let production = [
            include_str!("../../host.rs"),
            include_str!("../pauses.rs"),
            include_str!("../compiled/initial_enable.rs"),
            include_str!("../compiled/pass.rs"),
            include_str!("../compiled/support.rs"),
            include_str!("../compiled/tenure.rs"),
            include_str!("../compiled/test_hooks.rs"),
        ]
        .concat();
    assert!(
        production.contains("generation: promoted_generation"),
        "the enabled answer must come from the promotion's own generation"
    );
    // Assembled at run time so this test's own text cannot satisfy the search.
    let removed_code = ["control_record", "missing"].join("_");
    assert!(
        !production.contains(removed_code.as_str()),
        "a completed enable is never reported as a missing control record"
    );
}
