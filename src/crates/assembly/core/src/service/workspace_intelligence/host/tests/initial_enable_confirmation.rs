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
use crate::service::workspace_intelligence::scoped_read::legacy_observation_is_stale;
use crate::service::workspace_intelligence::scoped_read_io::{
    acquire_legacy_anchor_bootstrap, lock_legacy_scope, observe_legacy_scope,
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

/// A confirmed enable on an unbound scope stores no model reference.
///
/// This drives the production confirm entry point, not the app fixture: prepare, confirm, and
/// read the record the promotion published. The enable writes the switch and the decision, so a
/// reference appearing here would have been synthesized by the enable itself - the exact thing
/// "opening it never synthesizes a model reference" forbids. The selection is a separate,
/// explicit human mutation.
#[tokio::test]
async fn a_confirmed_enable_stores_no_model_reference() {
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
    assert!(
        matches!(
            outcome,
            ConfirmOutcome::Enabled {
                intelligent: false,
                ..
            }
        ),
        "the fixture's confirm enables without a model: {outcome:?}"
    );

    let host_id = created.anchor().await;
    let record = created
        .control()
        .read(&created.scope(&host_id, ID))
        .await
        .expect("readable")
        .expect("the confirmation stored a record");
    assert_eq!(record.enabled, Some(true), "the enable really happened");
    assert_eq!(record.model_ref, None, "no reference was synthesized");
    assert!(
        record.raw.get("model_ref").is_none(),
        "the stored document carries no model_ref key at all: {}",
        record.raw
    );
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
    let production = production_sources();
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

/// Every production source the confirmation is assembled from.
fn production_sources() -> String {
    [
        include_str!("../../host.rs"),
        include_str!("../pauses.rs"),
        include_str!("../compiled/initial_enable.rs"),
        include_str!("../compiled/pass.rs"),
        include_str!("../compiled/support.rs"),
        include_str!("../compiled/tenure.rs"),
        include_str!("../compiled/test_hooks.rs"),
    ]
    .concat()
}

/// The confirmation takes the owner anchor bootstrap fence before it fingerprints the
/// legacy source, holds it through the promotion and releases it before the pass.
///
/// This is the shape a parked fixture cannot observe from the outside for the release
/// half: what a test can see is that the promotion completes and the pass runs, so the
/// order in which the fence is taken and dropped is pinned on the production source.
#[test]
fn the_confirmation_fences_the_fingerprint_and_the_promotion() {
    let production = production_sources();
    let (_, confirmation) = production
        .split_once("async fn confirm_initial_enable")
        .expect("the confirmation entry point exists");
    let fence = confirmation
        .find("acquire_legacy_anchor_bootstrap(&self.core.paths)")
        .expect("the confirmation must take the owner anchor bootstrap fence");
    let preview = confirmation
        .find("legacy_preview::read_legacy_preview(&database, &memory_root)")
        .expect("the confirmation must still read the legacy source");
    let promote = confirmation
        .find(".promote(")
        .expect("the confirmation must still promote the switch");
    let release = confirmation
        .find("drop(bootstrap_fence)")
        .expect("the confirmation must release the fence explicitly");
    assert!(
        fence < preview,
        "the fence must be taken strictly before the final source fingerprint"
    );
    assert!(
        preview < promote,
        "the fingerprint must be read while the fence is held"
    );
    assert!(
        promote < release,
        "the fence must be released only after the promotion returned"
    );
    let evaluate = confirmation
        .find("self.core.evaluate().await")
        .expect("a promoted enable runs one pass");
    assert!(
        release < evaluate,
        "the fence must never cover the evaluation pass, a log line or a database write"
    );
}

/// A parked confirmation holds the fence, so a legacy job of the same fresh scope can
/// neither take its observation nor commit, and once the enable completes the witness
/// such a job would carry is stale.
///
/// This is the fresh no-anchor race: the witness was captured when this host had no
/// anchor at all, the preparation then minted one, and the enable would have promoted
/// its switch in the window where the legacy job only knew the proved absence. The
/// fence is what orders them, and the witness comparison is what refuses the job
/// afterwards.
#[tokio::test]
async fn a_parked_fence_blocks_the_legacy_scope_lock_and_proves_its_witness_stale() {
    let fixture = Fixture::new().await;
    fixture
        .publish(vec![local_record(&fixture, ID, "fenced")])
        .await;

    // The witness a legacy job captures: no anchor, so this scope is a proved absence.
    let witness = observe_legacy_scope(&fixture.paths, ID).await;
    assert_eq!(witness.diagnostic_code(), "no_record");
    assert!(witness.permits_legacy_memory());

    let host = bootstrap(&fixture).await;
    let permit = host
        .prepare_initial_enable(ID)
        .await
        .expect("the preparation must succeed");
    let decided = decision(&fixture.paths);

    let (pause, mut entered) = HostPause::new();
    let _registration = super::super::pauses::register(
        fixture.paths.user_root_dir(),
        super::super::pauses::PausePoint::AfterConfirmFence,
        pause.clone(),
    );

    let confirming = host.clone();
    let mut confirm = Box::pin(async move { confirming.confirm_initial_enable(ID, decided).await });
    // The confirmation is driven by this task only, so the pause is reached by polling it
    // here: the select ends the moment the pause fires, and the future stays alive with
    // the fence and the taken reservation held.
    tokio::select! {
        entered = entered.recv() => {
            entered.expect("the confirmation reaches its fence window");
        }
        outcome = &mut confirm => {
            panic!("the confirmation finished before its fence window: {outcome:?}");
        }
    }

    // The confirmation is parked with the fence held, so the legacy side cannot even
    // read the scope it would commit under.
    let legacy_paths = Arc::clone(&fixture.paths);
    let mut legacy = Box::pin(async move { lock_legacy_scope(legacy_paths.as_ref(), ID).await });
    let blocked = tokio::time::timeout(Duration::from_millis(300), &mut legacy).await;
    assert!(
        blocked.is_err(),
        "a legacy scope lock must wait while the confirmation holds the fence"
    );

    pause.release();
    let outcome = confirm
        .await
        .expect("the confirmation must succeed once the fence is released");
    assert_eq!(
        outcome,
        ConfirmOutcome::Enabled {
            generation: 1,
            intelligent: false,
        }
    );

    // Only now does the legacy side read the scope, and what it reads is the enabled
    // record rather than the proved absence the job was claimed under.
    let locked = legacy.await;
    assert!(
        locked.holds_bootstrap_fence(),
        "the post-enable observation is still fenced"
    );
    assert!(
        !locked.observation.permits_legacy_memory(),
        "the committed legacy output must not pass a scope that is now routed: {:?}",
        locked.observation.diagnostic_code()
    );
    assert!(
        legacy_observation_is_stale(Some(&witness), Some(&locked.observation)),
        "the fresh no-anchor witness is stale once the enable promoted the switch"
    );
    drop(permit);
}

/// The reverse order: a legacy holder of the fence blocks the confirmation itself, and
/// the enable completes as soon as it is released.
///
/// The preparation has already minted the anchor here, so the scope does have a control
/// record; the fence is still what orders the two, which is why it is taken before the
/// record is read and not after it.
#[tokio::test]
async fn a_held_fence_blocks_the_confirmation_until_it_is_released() {
    let fixture = Fixture::new().await;
    fixture
        .publish(vec![local_record(&fixture, ID, "reverse")])
        .await;
    let host = bootstrap(&fixture).await;
    let permit = host
        .prepare_initial_enable(ID)
        .await
        .expect("the preparation must succeed");
    let decided = decision(&fixture.paths);

    let fence = acquire_legacy_anchor_bootstrap(&fixture.paths)
        .await
        .expect("the owner anchor bootstrap fence is takeable");
    let confirming = host.clone();
    let mut confirm = Box::pin(async move { confirming.confirm_initial_enable(ID, decided).await });
    let blocked = tokio::time::timeout(Duration::from_millis(300), &mut confirm).await;
    assert!(
        blocked.is_err(),
        "the confirmation must wait for a fence a legacy job already holds"
    );

    drop(fence);
    let outcome = confirm
        .await
        .expect("the confirmation succeeds once the fence is free");
    assert_eq!(
        outcome,
        ConfirmOutcome::Enabled {
            generation: 1,
            intelligent: false,
        }
    );
    drop(permit);
}

/// The fresh no-anchor race against a real phase 2 publish, driven end to end.
///
/// A phase 2 job captures its scope witness when it claims the workspace, which is
/// what this test does while the host still has no anchor at all. The confirmation's
/// preparation then mints the anchor and the confirmation is parked with the owner
/// fence held, which is exactly the window in which that job would have published.
/// The production publish primitive cannot even reach its scope lock there, and once
/// the enable released the fence the promoted ON scope refuses the witness the job
/// carries: the pre-enable stage is never published over the official tree.
#[tokio::test]
async fn a_parked_enable_fence_makes_the_phase2_publish_refuse_a_stale_witness() {
    use crate::agentic::memories::phase2_publish::{
        copy_snapshot_files_to_stage, publish_phase2_stage, snapshot_official_memory_root,
        Phase2PublishOutcome, Phase2PublishRequest, Phase2ScopeWitness,
    };
    use crate::agentic::memories::{MEMORY_FILE_NAME, MEMORY_SUMMARY_FILE_NAME};
    use std::collections::BTreeMap;

    const OLD_MEMORY: &str = "# MEMORY\n\nold index\n";
    const OLD_SUMMARY: &str = "old summary\n";

    let fixture = Fixture::new().await;
    fixture
        .publish(vec![local_record(&fixture, ID, "phase2-raced")])
        .await;

    // The real owner memory root and the stage a phase 2 model would hand back: this
    // is the same root the confirmation's final preview fingerprints, the stage is
    // seeded as an exact copy of its bytes, and both root outputs are then replaced
    // with what the model wrote.
    let official = fixture.paths.memories_root_dir();
    std::fs::create_dir_all(&official).expect("the official memory root");
    std::fs::write(official.join(MEMORY_FILE_NAME), OLD_MEMORY).expect("the old index");
    std::fs::write(official.join(MEMORY_SUMMARY_FILE_NAME), OLD_SUMMARY)
        .expect("the old summary");
    let snapshot = snapshot_official_memory_root(&official).expect("the official tree is readable");
    let derived = snapshot.derived_input_fingerprints();
    let stage = fixture.dir.path().join("phase2-stage");
    copy_snapshot_files_to_stage(&snapshot, &stage).expect("the stage is seeded");
    std::fs::write(stage.join(MEMORY_FILE_NAME), "# MEMORY\n\nnew index\n")
        .expect("the model index");
    std::fs::write(stage.join(MEMORY_SUMMARY_FILE_NAME), "new summary\n")
        .expect("the model summary");

    // The witness a phase 2 job captured when it claimed the workspace: no anchor, so
    // the scope was a proved absence and the job may publish.
    let witness = observe_legacy_scope(&fixture.paths, ID).await;
    assert_eq!(witness.diagnostic_code(), "no_record");
    let scopes = vec![Phase2ScopeWitness::new(ID, witness)];

    let host = bootstrap(&fixture).await;
    let permit = host
        .prepare_initial_enable(ID)
        .await
        .expect("the preparation must succeed");
    let decided = decision(&fixture.paths);

    let (pause, mut entered) = HostPause::new();
    let _registration = super::super::pauses::register(
        fixture.paths.user_root_dir(),
        super::super::pauses::PausePoint::AfterConfirmFence,
        pause.clone(),
    );

    let confirming = host.clone();
    let mut confirm = Box::pin(async move { confirming.confirm_initial_enable(ID, decided).await });
    tokio::select! {
        entered = entered.recv() => {
            entered.expect("the confirmation reaches its fence window");
        }
        outcome = &mut confirm => {
            panic!("the confirmation finished before its fence window: {outcome:?}");
        }
    }

    // The production publish primitive the phase 2 runner calls: it has to wait for
    // the owner fence the confirmation holds instead of taking its decision without it.
    let allowed = BTreeMap::new();
    let removed = BTreeMap::new();
    let mut publish = Box::pin(publish_phase2_stage(Phase2PublishRequest {
        official_root: &official,
        stage_root: &stage,
        official_snapshot: &snapshot,
        derived_snapshot: &derived,
        scopes: &scopes,
        paths: fixture.paths.as_ref(),
        allowed_owner_additions: &allowed,
        owner_removed_derived_inputs: &removed,
        allow_empty_scope_witness: false,
        require_model_outputs: true,
    }));
    match tokio::time::timeout(Duration::from_millis(300), &mut publish).await {
        Ok(outcome) => {
            panic!("the publish must wait for the fence the confirmation holds: {outcome:?}")
        }
        Err(_) => {}
    }

    pause.release();
    let outcome = confirm
        .await
        .expect("the confirmation must succeed once the fence is released");
    assert_eq!(
        outcome,
        ConfirmOutcome::Enabled {
            generation: 1,
            intelligent: false,
        }
    );
    let host_id = fixture.anchor().await;
    let record = fixture
        .control()
        .read(&fixture.scope(&host_id, ID))
        .await
        .expect("readable")
        .expect("the confirmation stored a record");
    assert_eq!(
        record.enabled,
        Some(true),
        "the promoted scope is the ON scope that refuses the witness"
    );

    // The promoted ON scope refuses the witness the job was claimed under instead of
    // publishing the pre-enable stage over it.
    let published = publish.await;
    assert!(
        matches!(published, Phase2PublishOutcome::Refused { .. }),
        "{published:?}"
    );
    assert_eq!(published.code(), "legacy_scope_stale", "{published:?}");
    assert_eq!(published.counts(), (0, 0, 0));
    assert_eq!(
        std::fs::read_to_string(official.join(MEMORY_FILE_NAME)).expect("the official index"),
        OLD_MEMORY,
        "the stale publish leaves the official index untouched"
    );
    assert_eq!(
        std::fs::read_to_string(official.join(MEMORY_SUMMARY_FILE_NAME))
            .expect("the official summary"),
        OLD_SUMMARY,
        "the stale publish leaves the official summary untouched"
    );
    drop(permit);
}
