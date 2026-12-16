//! The evaluation pass of one host, its standby worker, and the status/shutdown
//! projection of the published state.
//!
//! One pass reads the persisted registry, reads every scope's control record, claims
//! or refuses each scope, publishes tenure under the book lock, advances the
//! per-scope source cursors and settles the reported state. `status` projects that
//! state and `shutdown` drains it; neither writes a control record.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::Arc;

use log::{info, warn};
use openbitfun_services_core::workspace_intelligence_claim::{
    ClaimAttempt, ClaimVerification, CursorAttempt, GovernedClaim, InitialEnableReservation,
};
use openbitfun_services_core::workspace_intelligence_cognition::WorkspaceIntelligenceCognitionStore;

use crate::service::workspace_intelligence::catalog_readonly::PersistedCatalogEntry;
use crate::service::workspace_intelligence::cursor::SourceId;
use crate::service::workspace_intelligence::cursor_consumer::{
    self, ConsumerAction, SESSION_SNAPSHOT_SOURCE,
};
use crate::service::workspace_intelligence::cursor_record::{
    CursorRecord, CursorRecordRefusal, RecordedCursor,
};
use crate::service::workspace_intelligence::host_binding::{
    self, BindingState, ExecutionBinding,
};
use crate::service::workspace_intelligence::host_standby::StandbyWorker;
use crate::service::workspace_intelligence::scope::WorkspaceControlScope;
use crate::service::workspace_intelligence::session_source;

use super::super::{
    WorkspaceIntelligenceHostDrain, WorkspaceIntelligenceHostReason,
    WorkspaceIntelligenceHostScopeReport, WorkspaceIntelligenceHostShutdown,
    WorkspaceIntelligenceHostState, WorkspaceIntelligenceHostStatus,
};
use super::support::{
    active, awaiting_authority, blocked, claim_error_code, claim_refusal_reason, control_error_code,
    demote_active_reports, disabled, refusal_report, standby, unsupported_report,
    unscoped_unsupported,
};
use super::tenure::{BlockedScope, CursorProgress, HostCore, InFlight};

impl HostCore {
    /// One full re-evaluation pass over the persisted facts.
    ///
    /// Never called concurrently with itself: a second call returns
    /// immediately instead of queueing a second pass.
    pub(super) async fn evaluate(self: &Arc<Self>) {
        let _in_flight = InFlight::enter(Arc::clone(self));
        // The evaluation pass keeps its own reentrancy guard: two passes of this host never
        // overlap, and no user-facing pass of one scope excludes it, because the two exclude
        // different things.
        let Ok(_pass) = self.evaluation.try_lock() else {
            return;
        };
        if self.shutdown_requested() {
            return;
        }
        let Some(tenancy) = self.tenancy.get() else {
            return;
        };
        let catalog = match self.read_catalog().await {
            Ok(catalog) => catalog,
            Err(error) => {
                warn!(
                    "Workspace intelligence host could not read the persisted workspace registry: code={}",
                    error.code()
                );
                let mut book = self.book.lock().await;
                // The tenure published by the previous pass is released here
                // rather than kept: with no readable authority this host cannot
                // prove it still holds a scope, so it must not settle
                // `Unavailable` — documented as "no scope is owned" — while
                // still holding one. The leases release on drop, and a later
                // pass re-claims from fresh persisted facts. Both maps are taken
                // under the lock and dropped after it, because releasing a lease
                // is blocking IO.
                let released = std::mem::take(&mut book.claims);
                let released_cursors = std::mem::take(&mut book.cursors);
                book.fatal = Some(WorkspaceIntelligenceHostReason::CatalogUnreadable);
                book.scopes.clear();
                book.settle();
                drop(book);
                drop(released);
                drop(released_cursors);
                return;
            }
        };

        let (mut owned, latched, retry_earned, mut cursors): (
            BTreeMap<String, GovernedClaim>,
            BTreeMap<String, BlockedScope>,
            bool,
            BTreeMap<String, CursorProgress>,
        ) = {
            let mut book = self.book.lock().await;
            // Retry is earned by evidence this host already observed, never by an
            // unreadable record: a worker in place, tenure this host still holds, or
            // a latch all presuppose a scope that was read as enabled at some
            // generation. Read under the same lock as the two maps it is taken with,
            // so the three facts describe one state of the book.
            let retry_earned = book.worker.is_some()
                || !book.claims.is_empty()
                || !book.blocked_generation.is_empty();
            (
                std::mem::take(&mut book.claims),
                std::mem::take(&mut book.blocked_generation),
                retry_earned,
                std::mem::take(&mut book.cursors),
            )
        };
        // Rebuilt from the scopes this pass actually enumerates, so a scope that
        // leaves the catalog or goes OFF drops its latch without a second sweep.
        let mut next_latched: BTreeMap<String, BlockedScope> = BTreeMap::new();
        let mut reports: Vec<WorkspaceIntelligenceHostScopeReport> = Vec::new();
        let mut published: BTreeMap<String, GovernedClaim> = BTreeMap::new();
        // `(observed_binding, raw_expected_policy)` of every scope this pass publishes.
        // Kept beside `published` so the cursor stage reads the same binding the claim was
        // made under instead of re-deriving one from the catalog.
        let mut bindings: BTreeMap<String, (ExecutionBinding, Option<serde_json::Value>)> =
            BTreeMap::new();
        // `(scope_id, observed_binding, observed_control_generation,
        //   raw_expected_policy, claim)`. The control facts are the ones this
        // pass observed when it made the claim, so the publish step can prove the
        // authority it committed under is still the authority in force. The
        // policy is the exact raw value handed to `claim_expecting`, not a
        // re-serialization and not a merge.
        let mut pending: Vec<(
            String,
            ExecutionBinding,
            u64,
            Option<serde_json::Value>,
            GovernedClaim,
        )> = Vec::new();
        let mut has_enabled = false;

        for (id, entry) in catalog.entries() {
            let workspace = match entry {
                PersistedCatalogEntry::Eligible(workspace) => workspace,
                PersistedCatalogEntry::Unsupported(reason) => {
                    // An eligibility change is a catalog write and does not advance
                    // the control generation, so it is not a new authority: a
                    // latched scope that merely became ineligible here keeps its
                    // latch, or the blip would be a way to reach a claim at the
                    // old generation once the record becomes eligible again.
                    let latched_scope = WorkspaceControlScope::new(&tenancy.host, id);
                    if let Some(scope) = latched_scope.as_ref() {
                        let ineligible_scope_id = scope.as_str();
                        if let Some(existing) = latched.get(&ineligible_scope_id).copied() {
                            next_latched.insert(ineligible_scope_id, existing);
                            reports.push(awaiting_authority(id, existing.reason));
                            continue;
                        }
                    }
                    // No scope is ever minted for this record, so the report
                    // carries the persisted workspace id instead of a scope id.
                    reports.push(unsupported_report(id, unscoped_unsupported(*reason)));
                    continue;
                }
            };
            // Outward label of this scope. It is the persisted workspace id,
            // never the internal scope key: `WorkspaceControlScope::as_str`
            // embeds the full storage-namespace anchor, and status rows, their
            // derived `Debug` and every log field are outward data.
            let label = workspace.id();
            let Some(scope) = WorkspaceControlScope::new(&tenancy.host, workspace.id()) else {
                continue;
            };
            let scope_id = scope.as_str();
            let record = match self.control.read(&scope_id).await {
                Ok(record) => record,
                Err(error) => {
                    warn!(
                        "Workspace intelligence host could not read a control record: workspace={} code={}",
                        label,
                        control_error_code(&error)
                    );
                    // A transient read failure is not evidence that the authority
                    // changed, so an existing latch is carried across it: a read
                    // error must never be a way to re-open a latched scope.
                    if let Some(existing) = latched.get(scope_id.as_str()) {
                        next_latched.insert(scope_id.clone(), *existing);
                    }
                    reports.push(blocked(label, WorkspaceIntelligenceHostReason::ControlUnreadable));
                    // A control read can fail transiently, and an already-earned
                    // recovery timer must survive it. A pass that has never confirmed
                    // an enabled scope must not invent one from an unreadable record:
                    // with no ON evidence there is nothing to retry and no worker is
                    // created, exactly as a missing anchor starts no task. Note
                    // `has_enabled` here means a scope of THIS pass was really read as
                    // enabled, `latched`/`owned` only hold scopes that were once read
                    // as enabled, and `retry_earned` covers a worker, tenure or latch
                    // this host already holds from an earlier pass.
                    let proven_on = retry_earned
                        || has_enabled
                        || latched.contains_key(scope_id.as_str())
                        || owned.contains_key(scope_id.as_str());
                    if proven_on {
                        has_enabled = true;
                    }
                    continue;
                }
            };
            let Some(record) = record else {
                reports.push(disabled(label));
                continue;
            };
            if record.enabled != Some(true) {
                reports.push(disabled(label));
                continue;
            }
            has_enabled = true;
            let observed = ExecutionBinding::observed(tenancy.host.host_id(), workspace);

            // The latch is consulted before ANY claim or tenure path: an existing
            // entry and a generation that did not strictly advance means this scope
            // must not claim, must not take a lease, must not commit and must not
            // publish, whatever the live facts now say. That is what makes a
            // revert of the live catalog, or a binding hand-patched into the same
            // generation, unable to re-open a scope that this host already
            // refused: only an explicit new authority can.
            if let Some(existing) = latched.get(scope_id.as_str()).copied() {
                if record.control_generation <= existing.generation {
                    // Tenure is not carried over a latched block, exactly as it is
                    // not carried over a detected change.
                    owned.remove(scope_id.as_str());
                    next_latched.insert(scope_id.clone(), existing);
                    reports.push(awaiting_authority(label, existing.reason));
                    continue;
                }
            }
            // A strictly newer generation is necessary but not sufficient: the
            // stored binding at that generation must also match the live facts,
            // which the classification below decides. Reaching a claim therefore
            // clears the latch by never re-inserting it.
            let latch_at_first_block = |reason: WorkspaceIntelligenceHostReason| {
                // Never overwrite: the latch records the generation at which the
                // block was FIRST observed, so an unrelated later read cannot
                // raise the bar for this scope.
                latched
                    .get(scope_id.as_str())
                    .copied()
                    .unwrap_or(BlockedScope {
                        generation: record.control_generation,
                        reason,
                    })
            };

            match host_binding::classify(record.policy.as_ref()) {
                BindingState::Absent => {
                    next_latched.insert(
                        scope_id.clone(),
                        latch_at_first_block(WorkspaceIntelligenceHostReason::Unverified),
                    );
                    owned.remove(scope_id.as_str());
                    reports.push(awaiting_authority(
                        label,
                        WorkspaceIntelligenceHostReason::Unverified,
                    ));
                    continue;
                }
                BindingState::UnsupportedSchema { observed } => {
                    warn!(
                        "Workspace intelligence host refuses an unknown execution binding schema: workspace={} observed={}",
                        label, observed
                    );
                    next_latched.insert(
                        scope_id.clone(),
                        latch_at_first_block(
                            WorkspaceIntelligenceHostReason::BindingSchemaUnsupported,
                        ),
                    );
                    owned.remove(scope_id.as_str());
                    reports.push(awaiting_authority(
                        label,
                        WorkspaceIntelligenceHostReason::BindingSchemaUnsupported,
                    ));
                    continue;
                }
                BindingState::Malformed => {
                    next_latched.insert(
                        scope_id.clone(),
                        latch_at_first_block(
                            WorkspaceIntelligenceHostReason::BindingMalformed,
                        ),
                    );
                    owned.remove(scope_id.as_str());
                    reports.push(awaiting_authority(
                        label,
                        WorkspaceIntelligenceHostReason::BindingMalformed,
                    ));
                    continue;
                }
                BindingState::Present(stored) if !stored.matches(&observed) => {
                    // Tenure is not carried over a changed binding.
                    owned.remove(scope_id.as_str());
                    next_latched.insert(
                        scope_id.clone(),
                        latch_at_first_block(WorkspaceIntelligenceHostReason::BindingChanged),
                    );
                    reports.push(awaiting_authority(
                        label,
                        WorkspaceIntelligenceHostReason::BindingChanged,
                    ));
                    continue;
                }
                BindingState::Present(_) => {}
            }

            #[cfg(test)]
            if let Some(pause) = self.pause.as_ref() {
                // Test-only: the control record has been read and nothing has
                // been claimed yet.
                pause.wait().await;
            }

            if let Some(claim) = owned.remove(scope_id.as_str()) {
                // Already owned: verify tenure read-only instead of claiming a
                // second time, which would only report standby against
                // ourselves. This is also the read-only control-generation
                // check that keeps a control change observable without a
                // catalog event.
                match claim.verify_expecting(claim.ticket(), record.policy.as_ref()).await {
                    Ok(ClaimVerification::Verified { .. }) => {
                        // The verification awaited, so the drain may have
                        // started while it ran. Tenure is not published after
                        // that point: an already-owned claim must obey the same
                        // drop rule as a fresh one, otherwise a `Draining` host
                        // would report an owned scope it had just re-published.
                        if self.shutdown_requested() {
                            drop(claim);
                            info!(
                                "Workspace intelligence host dropped a verified claim because shutdown started: workspace={}",
                                label
                            );
                            reports.push(blocked(
                                label,
                                WorkspaceIntelligenceHostReason::ClaimRefused,
                            ));
                        } else {
                            // A held claim reaches the cursor stage too, under the
                            // binding and policy this pass just verified.
                            bindings.insert(
                                scope_id.clone(),
                                (observed.clone(), record.policy.clone()),
                            );
                            published.insert(scope_id.clone(), claim);
                            reports.push(active(label));
                        }
                    }
                    Ok(ClaimVerification::Refused(refusal)) => {
                        drop(claim);
                        reports.push(refusal_report(label, refusal));
                    }
                    Err(error) => {
                        drop(claim);
                        warn!(
                            "Workspace intelligence host tenure verification failed: workspace={} code={}",
                            label,
                            claim_error_code(&error)
                        );
                        reports.push(blocked(label, WorkspaceIntelligenceHostReason::ClaimFailed));
                    }
                }
                continue;
            }

            if self.shutdown_requested() {
                // The drain contract: once draining, no NEW hand-off starts. A
                // pass that only reaches its attempt now must not take a lease,
                // commit an incarnation or open a cognition partition at all,
                // which is what makes "no new claim while draining" true rather
                // than merely "no published claim".
                info!(
                    "Workspace intelligence host refused a new claim because shutdown started: workspace={}",
                    label
                );
                reports.push(blocked(label, WorkspaceIntelligenceHostReason::ClaimRefused));
                continue;
            }

            // The exact raw `policy` of the record this claim is made under, and
            // the generation that carried it. Both are carried to the publish
            // step unchanged.
            let expected_policy = record.policy.clone();
            let observed_control_generation = record.control_generation;
            match GovernedClaim::claim_expecting(
                self.control.clone(),
                self.cognition_root.clone(),
                self.lease_root.clone(),
                &scope_id,
                expected_policy.as_ref(),
            )
            .await
            {
                Ok(ClaimAttempt::Claimed(claim)) => pending.push((
                    scope_id,
                    observed,
                    observed_control_generation,
                    expected_policy,
                    claim,
                )),
                Ok(ClaimAttempt::Standby) => reports.push(standby(label)),
                Ok(ClaimAttempt::Refused(refusal)) => {
                    reports.push(refusal_report(label, refusal))
                }
                Err(error) => {
                    warn!(
                        "Workspace intelligence host could not attempt an owner claim: workspace={} code={}",
                        label,
                        claim_error_code(&error)
                    );
                    reports.push(blocked(label, WorkspaceIntelligenceHostReason::ClaimFailed));
                }
            }
        }
        drop(owned);

        #[cfg(test)]
        if let Some(pause) = self.after_claim.as_ref() {
            if !pending.is_empty() {
                // Test-only: a candidate claim of this pass has already committed
                // and nothing has been published yet.
                pause.wait().await;
            }
        }

        // Publish step. A claim is only handed off when shutdown has not
        // started AND the persisted registry still binds the same shape AND the
        // control authority it committed under is still in force. Once the drain
        // began the whole phase is skipped: there is no hand-off, so the
        // registry is not even re-read and every candidate claim is dropped (its
        // lease releases on drop) instead of being published.
        if !pending.is_empty() {
            if self.shutdown_requested() {
                for (_, observed, _, _, claim) in pending {
                    drop(claim);
                    info!(
                        "Workspace intelligence host dropped a claim because shutdown started: workspace={}",
                        observed.workspace_id()
                    );
                    reports.push(blocked(
                        observed.workspace_id(),
                        WorkspaceIntelligenceHostReason::ClaimRefused,
                    ));
                }
            } else {
                let after = self.read_catalog().await;
                for (
                    scope_id,
                    observed,
                    observed_control_generation,
                    expected_policy,
                    claim,
                ) in pending
                {
                    let catalog_outcome = match &after {
                        Err(error) => {
                            warn!(
                                "Workspace intelligence host could not re-read the registry before publish: code={}",
                                error.code()
                            );
                            Err(WorkspaceIntelligenceHostReason::CatalogUnreadable)
                        }
                        Ok(catalog) => match catalog.workspace(observed.workspace_id()) {
                            Some(workspace)
                                if ExecutionBinding::observed(
                                    tenancy.host.host_id(),
                                    workspace,
                                )
                                .matches(&observed) =>
                            {
                                Ok(())
                            }
                            _ => Err(WorkspaceIntelligenceHostReason::BindingChanged),
                        },
                    };
                    // The catalog decides the workspace fact and the control
                    // record decides the authority, so a claim committed under
                    // one authority is never published under another. Generation
                    // equality is what makes a close, a model change or a policy
                    // change after the commit observable: a model change leaves
                    // the raw policy equal, so only the generation can reveal it.
                    // The whole raw policy is compared, so unknown nested keys
                    // still participate exactly as stored. Verification is
                    // read-only and rollback-only, and it re-runs the
                    // same-transaction double-token check.
                    let control_outcome = match claim
                        .verify_expecting(claim.ticket(), expected_policy.as_ref())
                        .await
                    {
                        Ok(ClaimVerification::Verified { control_generation })
                            if control_generation == observed_control_generation =>
                        {
                            Ok(())
                        }
                        Ok(ClaimVerification::Verified { .. }) => {
                            Err(WorkspaceIntelligenceHostReason::AuthorityChanged)
                        }
                        Ok(ClaimVerification::Refused(refusal)) => {
                            Err(claim_refusal_reason(refusal))
                        }
                        Err(error) => {
                            warn!(
                                "Workspace intelligence host could not verify the control authority before publish: workspace={} code={}",
                                observed.workspace_id(),
                                claim_error_code(&error)
                            );
                            Err(WorkspaceIntelligenceHostReason::ClaimFailed)
                        }
                    };
                    match (catalog_outcome, control_outcome) {
                        (Ok(()), Ok(())) => {
                            bindings
                                .insert(scope_id.clone(), (observed.clone(), expected_policy));
                            published.insert(scope_id, claim);
                            reports.push(active(observed.workspace_id()));
                        }
                        (Err(reason), _) | (_, Err(reason)) => {
                            // The claim is dropped, so its lease releases. No
                            // persisted record is rewritten or deleted and no
                            // cognition partition is removed: the host only
                            // stops claiming.
                            drop(claim);
                            reports.push(blocked(observed.workspace_id(), reason));
                        }
                    }
                }
            }
        }

        // The cursor stage runs after every claim of this pass is published and before
        // the book records the pass, so a scope that is no longer admitted never
        // advances a cursor. It holds no book lock: only the local maps are touched,
        // and the result is written back inside the lock below.
        self.advance_cursors(&published, &bindings, &mut cursors)
            .await;

        // The rules stage runs after the source cursors of this pass, for the same published
        // set, and under the same in-flight account, so a drain waits for it instead of racing
        // it. It holds no book lock. It reads no user text, calls no model and writes no
        // cursor: no owner holds the durable per-item processing record it would have to
        // record a disposition in, so an eligible scope is refused and every input stays
        // pending. The single position this stage used to write into the cursor column is
        // gone, replaced by the per-item record that has to exist first.
        #[cfg(feature = "ai-adapter-runtime")]
        self.run_rules_stage(&published, &bindings).await;

        #[cfg(test)]
        if let Some(book_pause) = self.before_book.as_ref() {
            // Test-only: every claim of this pass is committed and the book has
            // not been written yet, which is the exact window a drain can race.
            book_pause.wait().await;
        }

        // A pass that raced the drain start never publishes tenure. The decision
        // is taken INSIDE the book lock, because `shutdown()` sets the stop flag
        // and the `Draining` state while holding that same lock: an in-lock read
        // of both is consistent by construction, while a read outside it would
        // let this pass observe `false`, lose the lock race and then store a
        // non-empty `published`, which `settle()` could no longer fix because a
        // teardown state always wins. This governs a claim that was just
        // published by this pass, not only one that was already held. Every claim
        // cleared here is released, and no row may keep claiming `active`.
        reports.sort_by(|left, right| left.workspace_id.cmp(&right.workspace_id));
        // The tenure a pass that raced the drain took out of its own map. It is
        // dropped after the lock below, because releasing a lease is blocking IO.
        let mut released_published: Option<BTreeMap<String, GovernedClaim>> = None;
        let spawn_worker = {
            #[cfg(test)]
            if let Some(lock_pause) = self.at_book_lock.as_ref() {
                // Test-only: nothing between here and the lock below, so a drain
                // started now is invisible to any snapshot of the stop flag taken
                // above this point.
                lock_pause.wait().await;
            }
            let mut book = self.book.lock().await;
            let tearing_down = self.shutdown_requested()
                || matches!(
                    book.state,
                    WorkspaceIntelligenceHostState::Draining
                        | WorkspaceIntelligenceHostState::Stopped
                );
            if tearing_down {
                // Taken under the lock and released after it, so no lease of this
                // pass is freed while the book is held.
                released_published = Some(std::mem::take(&mut published));
                demote_active_reports(&mut reports);
            }
            book.claims = published;
            book.cursors = cursors;
            book.scopes = reports;
            // The rebuilt latch replaces the previous one wholesale, so a scope
            // that left the catalog or went OFF is no longer latched.
            book.blocked_generation = next_latched;
            book.fatal = None;
            // The worker decision comes from the same in-lock read, so a drain
            // can never leave a fresh wake-up task behind for a host that is
            // already tearing down.
            let spawn_worker = !tearing_down && has_enabled && book.worker.is_none();
            book.settle();
            // Keep the fallback alive while ANY scope is enabled: an unverified
            // or binding-changed scope is still genuinely on, and a standby
            // scope needs the timer to notice an owner release. With no enabled
            // scope there is nothing to re-read, so no task exists at all.
            if !has_enabled && book.worker.take().is_some() {
                info!("Workspace intelligence host stopped its standby worker: no enabled scope remains");
            }
            spawn_worker && book.worker.is_none()
        };
        if let Some(released) = released_published {
            drop(released);
        }
        if spawn_worker {
            let worker = self.spawn_worker();
            // The task is spawned outside the lock, so the slot is re-checked
            // under it: a drain that started in between must not be left with a
            // live wake-up task. Dropping the handle aborts it, so the fallback
            // never outlives the drain.
            let mut book = self.book.lock().await;
            if self.shutdown_requested() || book.worker.is_some() {
                drop(book);
                drop(worker);
            } else {
                book.worker = Some(worker);
            }
        }
    }

    /// Starts the single bounded standby worker of this host.
    fn spawn_worker(self: &Arc<Self>) -> StandbyWorker {
        let weak = Arc::downgrade(self);
        info!(
            "Workspace intelligence host started its standby worker: base_ms={} cap_ms={}",
            self.timing.standby_base.as_millis(),
            self.timing.standby_cap.as_millis()
        );
        let worker = StandbyWorker::spawn(
            self.timing.standby_base,
            self.timing.standby_cap,
            self.catalog.revision(),
            self.stop.subscribe(),
            move || {
                let weak = weak.clone();
                async move {
                    if let Some(core) = weak.upgrade() {
                        core.evaluate().await;
                    }
                }
            },
        );
        // Test-only measurement of this production-wired standby worker creation.
        // Counted after the creation returned, so an OFF host that merely clears an
        // already empty slot stays at zero instead of being inferred from a handle.
        #[cfg(test)]
        self.standby_spawns.fetch_add(1, Ordering::SeqCst);
        worker
    }

    pub(super) async fn status(&self) -> WorkspaceIntelligenceHostStatus {
        let book = self.book.lock().await;
        WorkspaceIntelligenceHostStatus {
            state: book.state,
            reason: book.reason,
            counts: book.counts(),
            anchor_present: self.tenancy.get().is_some(),
            host_marker: self.tenancy.get().map(|tenancy| tenancy.marker.clone()),
            scopes: book.scopes.clone(),
        }
    }

    pub(super) async fn shutdown(self: &Arc<Self>) -> WorkspaceIntelligenceHostShutdown {
        let deadline = tokio::time::Instant::now() + self.timing.drain_budget;
        // ONE critical section for the whole transition: the stop flag, the state
        // and the queued preparations are closed together. A preparation can
        // therefore never publish between them, and a second drain that acquires
        // this lock afterwards observes both the closed state and the release
        // account entered below — never an empty queue with nothing in flight.
        let (pending, released, release_guard) = {
            let mut book = self.book.lock().await;
            if matches!(book.state, WorkspaceIntelligenceHostState::Stopped) {
                return WorkspaceIntelligenceHostShutdown::new(
                    WorkspaceIntelligenceHostDrain::Drained,
                    book.state,
                );
            }
            let _ = self.stop.send_replace(true);
            book.state = WorkspaceIntelligenceHostState::Draining;
            info!(
                "Workspace intelligence host is draining: budget_ms={}",
                self.timing.drain_budget.as_millis()
            );
            let pending = book.take_initial_enable_pending();
            // Taking a queued reservation is a mutex and an option: no IO, so it
            // happens here, while the transition lock is still held, together with
            // the in-flight registration of the release it starts. Every permit a
            // caller still holds is inert from this point on. Dropping a lease is
            // blocking IO and stays outside the lock.
            let released: Vec<InitialEnableReservation> = pending
                .iter()
                .filter_map(|slot| slot.take_reservation())
                .collect();
            let release_guard =
                (!released.is_empty()).then(|| InFlight::enter(Arc::clone(self)));
            (pending, released, release_guard)
        };

        #[cfg(test)]
        if !released.is_empty() {
            if let Some(pause) = super::super::pauses::for_user_root_of(
                &self.paths,
                super::super::pauses::PausePoint::InitialEnableRelease,
            ) {
                // Test-only: the leases are out of their slots and not yet dropped.
                pause.wait().await;
            }
        }
        // The account stays live until the last lease of this batch is physically
        // gone, so a drain can never call this host drained while an OS lock of its
        // own is still being released. A held permit contributes nothing here.
        drop(released);
        drop(pending);
        drop(release_guard);

        // Stop the wake-up source first: no new pass may start.
        let worker = {
            let mut book = self.book.lock().await;
            book.worker.take()
        };
        if let Some(worker) = worker {
            let _ = tokio::time::timeout_at(deadline, worker.join()).await;
        }

        // The loop only waits; the verdict below is taken from the account itself.
        // A release that is still in flight therefore cannot be waited away: when
        // the budget expires with an OS lease still outstanding, the drain reports
        // that instead of claiming completion.
        let _ = tokio::time::timeout_at(deadline, async {
            loop {
                // The wake-up interest is created — and enabled — BEFORE the
                // counter is read. A `Notified` future captures the
                // `notify_waiters` epoch at creation and `notify_waiters` stores
                // no permit, so a 1 -> 0 drop inside this window would be lost
                // if the interest were created afterwards: the loop would then
                // sit until the deadline and report a timeout with nothing
                // outstanding.
                let notified = self.idle.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if self.in_flight.load(Ordering::SeqCst) == 0 {
                    return;
                }
                #[cfg(test)]
                if let Some(window) = self.drain_window.as_ref() {
                    // Test-only: in-flight work is dropped in this exact
                    // window, which is the only place a lost wake-up can hurt.
                    window.wait().await;
                }
                notified.await;
            }
        })
        .await;

        let mut book = self.book.lock().await;
        // Authoritative in the same critical section that decides the verdict: a
        // release registered under this lock in between — the batch above, or a
        // permit drop that took its own reservation — is always accounted for, so
        // `Drained` is only ever reported with the account at zero and everything
        // it covers physically released.
        let outstanding = self.in_flight.load(Ordering::SeqCst);
        if outstanding == 0 {
            // The tenure handles are taken out under the lock and dropped after
            // it is released, because releasing a lease is blocking IO. This is
            // not a rollback and is not reported as one: the persisted control
            // record, the cognition partition and the owner's own writes are
            // untouched.
            let released_claims = std::mem::take(&mut book.claims);
            let released_cursors = std::mem::take(&mut book.cursors);
            // No scope is owned any more, so the per-scope snapshot is cleared
            // instead of leaving stale `active` rows behind.
            book.scopes.clear();
            book.state = WorkspaceIntelligenceHostState::Stopped;
            info!("Workspace intelligence host stopped: drain=stopped");
            let verdict = WorkspaceIntelligenceHostShutdown::new(
                WorkspaceIntelligenceHostDrain::Drained,
                book.state,
            );
            drop(book);
            drop(released_claims);
            drop(released_cursors);
            verdict
        } else {
            book.settle_state_after_timeout();
            warn!(
                "Workspace intelligence host stopped waiting for owner work: outstanding={}",
                outstanding
            );
            WorkspaceIntelligenceHostShutdown::new(
                WorkspaceIntelligenceHostDrain::DrainTimedOut { outstanding },
                book.state,
            )
        }
    }

    /// Advances the recorded source cursor of every scope this pass published.
    ///
    /// Serial across scopes on purpose: this is not the interactive path, the book lock is
    /// held only for the final write-back, one scope reads a bounded directory, the
    /// blocking work already left the runtime worker, and the drain protocol accounts for
    /// one pass of in-flight work. Concurrent blocking tasks would rework that protocol for
    /// no measured gain; a pass that measurably exceeds the standby floor can revisit this
    /// with bounded concurrency.
    ///
    /// The Session root is resolved through `PathManager::project_sessions_dir`, which may
    /// run the one-time legacy runtime-directory migration (`create_dir_all` on the projects
    /// root plus a `rename` of a legacy directory). That is an accepted, idempotent side
    /// effect already carried by every other Session-reading path, and it is the only write
    /// this stage can cause outside the cognition partition. This stage itself never creates
    /// a sessions directory, never repairs or rebuilds an index, and writes nothing at all
    /// under the Session root.
    ///
    /// Every scope pays one cheap `stat` fingerprint of its Session root before the observation
    /// and reads that root in full only when the fingerprint is not the one its last full
    /// observation left behind; see [`full_observation_ledger`]. The short circuit changes no
    /// write: a skipped pass behaves exactly like the `Nothing` arm below, which records no
    /// cursor, advances no incarnation token and counts no conflict.
    ///
    /// Nothing here decides admission: a scope reaches this stage only after its claim was
    /// published, and every write goes back through that claim's own governed fence. A
    /// drain that starts mid-stage may still complete the advance, which is safe: writing
    /// the observed marker is idempotent (the next pass answers that it is a duplicate), the
    /// claim still holds its lease while it advances, and the book discards the published
    /// tenure when it observes the teardown.
    ///
    /// This stage writes the cognition partition of a scope and reads its Session root; it never
    /// touches the rules cursors, the answer store or the candidate store, which is why it runs
    /// beside a user-facing rules pass of the same scope instead of excluding it. A stage that ever
    /// touches a scope's rules cursors must take that scope's exclusive registration first.
    ///
    /// Diagnostics carry the scope label and the stable codes only: never the marker text,
    /// which is a digest of user content.
    async fn advance_cursors(
        &self,
        published: &BTreeMap<String, GovernedClaim>,
        bindings: &BTreeMap<String, (ExecutionBinding, Option<serde_json::Value>)>,
        cursors: &mut BTreeMap<String, CursorProgress>,
    ) {
        // How many invalid-entry reason codes one advance line carries. The codes are
        // stable and identifier-free, the line already bounds itself by the count it
        // reports, and the reasons arrive ordered by entry key, so the prefix is
        // deterministic.
        const LOGGED_INVALID_REASONS: usize = 3;

        for (scope_id, claim) in published {
            let Some((binding, expected_policy)) = bindings.get(scope_id) else {
                continue;
            };
            let label = binding.workspace_id();
            let paths = Arc::clone(&self.paths);
            let workspace_root = PathBuf::from(binding.workspace_root());
            let sessions_root = match tokio::task::spawn_blocking(move || {
                paths.project_sessions_dir(&workspace_root)
            })
            .await
            {
                Ok(root) => root,
                Err(_) => {
                    warn!(
                        "Workspace intelligence host could not resolve the Session root: workspace={} code=cursor_stage_blocking_task_failed",
                        label
                    );
                    continue;
                }
            };
            // The recorded cursor is read before the Session root, because it decides whether
            // the cheap fingerprint may stand in for the full read below. It is the same single
            // partition read this stage has always paid; it now happens first so a partition
            // that holds no marker of this source still forces a full observation.
            let store = WorkspaceIntelligenceCognitionStore::new(self.cognition_root.clone());
            let read_scope = scope_id.clone();
            let read = tokio::task::spawn_blocking(move || store.read(&read_scope)).await;
            let (recorded_raw, expected_raw) = match read {
                Ok(Ok(Some(state))) => (state.cursor.clone(), state.cursor),
                Ok(Ok(None)) => (None, None),
                Ok(Err(error)) => {
                    warn!(
                        "Workspace intelligence host could not read the cognition partition: workspace={} code={}",
                        label,
                        error.code()
                    );
                    continue;
                }
                Err(_) => {
                    warn!(
                        "Workspace intelligence host could not read the cognition partition: workspace={} code=cursor_stage_blocking_task_failed",
                        label
                    );
                    continue;
                }
            };
            let source_id = SourceId::parse(SESSION_SNAPSHOT_SOURCE)
                .expect("the Session snapshot source identifier is valid");
            let record = CursorRecord::new(&source_id);
            let recorded = match record.decode(recorded_raw.as_deref()) {
                Ok(recorded) => recorded,
                Err(CursorRecordRefusal::SourceMismatch) => {
                    warn!(
                        "Workspace intelligence host left a cursor another source recorded: workspace={} code=cursor_source_mismatch",
                        label
                    );
                    continue;
                }
                Err(error) => {
                    warn!(
                        "Workspace intelligence host could not decode a recorded cursor: workspace={} code={}",
                        label,
                        error.code()
                    );
                    continue;
                }
            };
            // The cheap half of the stage: a `stat` of the root, its entry type and the index,
            // on a blocking thread like every other filesystem read here. It reads no file
            // content, so this is the per-pass cost a root that did not move has to pay.
            let fingerprinted_root = sessions_root.clone();
            let fingerprint = match tokio::task::spawn_blocking(move || {
                session_source::sessions_root_fingerprint(&fingerprinted_root)
            })
            .await
            {
                Ok(fingerprint) => fingerprint,
                Err(_) => {
                    warn!(
                        "Workspace intelligence host could not fingerprint the Session root: workspace={} code=cursor_stage_blocking_task_failed",
                        label
                    );
                    continue;
                }
            };
            // An unchanged root would end in the `Nothing` arm below after a read that is
            // linear in the Session count, so the fingerprint answers it instead: nothing is
            // written, no incarnation token advances and no conflict is counted, exactly as
            // that arm. Only a marker this source already recorded may be skipped over; the
            // `false` below covers a partition that holds none, which must observe in full
            // because that observation is what produces its marker.
            if full_observation_ledger::plan(
                scope_id,
                &sessions_root,
                &fingerprint,
                matches!(recorded, RecordedCursor::Parsed { .. }),
            ) == full_observation_ledger::ObservationPlan::Skip
            {
                continue;
            }
            let observed_root = sessions_root.clone();
            let observation = match tokio::task::spawn_blocking(move || {
                session_source::observe_sessions_snapshot(&observed_root)
            })
            .await
            {
                Ok(Ok(observation)) => observation,
                Ok(Err(error)) => {
                    warn!(
                        "Workspace intelligence host could not observe the Session snapshot: workspace={} code={}",
                        label,
                        error.as_str()
                    );
                    // A failed read leaves the observation of this scope pending, so the next
                    // pass has to pay it again instead of answering from the fingerprint.
                    full_observation_ledger::forget(scope_id);
                    continue;
                }
                Err(_) => {
                    warn!(
                        "Workspace intelligence host could not observe the Session snapshot: workspace={} code=cursor_stage_blocking_task_failed",
                        label
                    );
                    // Same as above: the blocking read never produced an observation.
                    full_observation_ledger::forget(scope_id);
                    continue;
                }
            };
            #[cfg(test)]
            if let Some(pause) = self.after_cursor_observe.as_ref() {
                // Test-only: the snapshot and the recorded cursor are both observed and
                // nothing is written yet, which is the window a concurrent writer, a
                // control change or a drain can race.
                pause.wait().await;
            }
            let action = match cursor_consumer::decide(
                &source_id,
                recorded,
                session_source::offered_step(&observation),
            ) {
                Ok(action) => action,
                Err(refusal) => {
                    warn!(
                        "Workspace intelligence host could not decide a cursor step: workspace={} code={}",
                        label,
                        refusal.as_str()
                    );
                    continue;
                }
            };
            let (marker, gap) = match action {
                ConsumerAction::Advance { to, gap } => (to, gap),
                ConsumerAction::Nothing => {
                    // A duplicate observation is the quiet case: the recorded marker
                    // already names these bytes, so nothing is written and nothing is
                    // said. An incomplete observation is not quiet. A bound was
                    // reached, the source offers no marker for it, and the cursor
                    // therefore stops advancing until the bound is no longer hit.
                    // That gap stays visible as a stable code, because the stage
                    // writes nothing here and a stopped cursor would otherwise be
                    // indistinguishable from an unchanged workspace.
                    if let Some(reason) = observation.incomplete() {
                        warn!(
                            "Workspace intelligence host observed an incomplete Session snapshot: workspace={} code={}",
                            label,
                            reason.as_str()
                        );
                        // An incomplete observation is never remembered: the bound may still
                        // be there on the next pass, and it must stay visible instead of
                        // being hidden behind the fingerprint.
                        full_observation_ledger::forget(scope_id);
                    } else {
                        // The observation is complete and repeated, so the cheap fingerprint it
                        // was read from now answers this scope on the next pass.
                        full_observation_ledger::record_full(
                            scope_id,
                            &sessions_root,
                            &fingerprint,
                        );
                    }
                    continue;
                }
                ConsumerAction::SourceMismatch => {
                    warn!(
                        "Workspace intelligence host left a foreign source cursor: workspace={} code=cursor_source_mismatch",
                        label
                    );
                    // The next pass has to read the root again: this one left the cursor
                    // untouched.
                    full_observation_ledger::forget(scope_id);
                    continue;
                }
                ConsumerAction::SourceRefused(refusal) => {
                    warn!(
                        "Workspace intelligence host had a cursor step refused: workspace={} code={}",
                        label,
                        refusal.as_str()
                    );
                    full_observation_ledger::forget(scope_id);
                    continue;
                }
            };
            let replacement = match record.encode(marker) {
                Ok(replacement) => replacement,
                Err(error) => {
                    warn!(
                        "Workspace intelligence host could not encode a cursor: workspace={} code={}",
                        label,
                        error.code()
                    );
                    full_observation_ledger::forget(scope_id);
                    continue;
                }
            };
            match claim
                .advance_cursor(
                    claim.ticket(),
                    expected_policy.as_ref(),
                    expected_raw.as_deref(),
                    &replacement,
                )
                .await
            {
                Ok(CursorAttempt::Advanced(_)) => {
                    let previous_index_state = cursors
                        .get(scope_id.as_str())
                        .and_then(|progress| progress.last_index_state);
                    // The leading reason codes travel with the count. An invalid entry is
                    // reported as a code and never as its Session identifier, so the line
                    // can say why the snapshot was degraded without naming an entry.
                    let invalid_reasons = observation
                        .invalid_reasons()
                        .iter()
                        .take(LOGGED_INVALID_REASONS)
                        .map(|reason| reason.as_str())
                        .collect::<Vec<_>>()
                        .join(",");
                    info!(
                        "Workspace intelligence host advanced a source cursor: workspace={} index_state={} previous_index_state={} sessions={} invalid={} invalid_reasons={} gap={}",
                        label,
                        observation.index_state().as_str(),
                        previous_index_state.map_or("none", |state| state.as_str()),
                        observation.sessions(),
                        observation.invalid_sessions(),
                        if invalid_reasons.is_empty() {
                            "none"
                        } else {
                            invalid_reasons.as_str()
                        },
                        gap.as_str()
                    );
                    cursors.insert(
                        scope_id.clone(),
                        CursorProgress {
                            last_index_state: Some(observation.index_state()),
                            conflicts: 0,
                        },
                    );
                    // This observation is now the recorded state of the scope, so its cheap
                    // fingerprint may answer the next pass.
                    full_observation_ledger::record_full(scope_id, &sessions_root, &fingerprint);
                }
                Ok(CursorAttempt::Conflict) => {
                    let progress = cursors.entry(scope_id.clone()).or_default();
                    progress.conflicts = progress.conflicts.saturating_add(1);
                    warn!(
                        "Workspace intelligence host detected a stale cursor snapshot: workspace={} conflicts={}",
                        label, progress.conflicts
                    );
                    // A conflict is retried on the next pass, which only happens while that
                    // pass reads the root instead of answering from the fingerprint.
                    full_observation_ledger::forget(scope_id);
                }
                Ok(CursorAttempt::Refused(refusal)) => {
                    warn!(
                        "Workspace intelligence host had a cursor advance refused: workspace={} code={}",
                        label,
                        refusal.code()
                    );
                    full_observation_ledger::forget(scope_id);
                }
                Err(error) => {
                    warn!(
                        "Workspace intelligence host could not advance a cursor: workspace={} code={}",
                        label,
                        claim_error_code(&error)
                    );
                    full_observation_ledger::forget(scope_id);
                }
            }
        }
    }
}

/// Volatile memory of the cursor stage: the last full Session observation of every scope, and
/// how long ago it ran.
///
/// The stage asks [`session_source::sessions_root_fingerprint`] for a `stat`-only identity of one
/// scope's Session root before it reads any Session byte. When that identity is the one this
/// ledger remembers for the scope, the pass answers what a full read would have answered for an
/// unchanged root — the `Nothing` arm — without paying a read that is linear in the Session
/// count. The ledger can only skip a read: every cursor, token and conflict write stays in
/// [`HostCore::advance_cursors`] and is reached exactly as before.
///
/// # Placement, lifetime and sharing
///
/// The host's own state lives in the tenure module, so this memory is kept here, with the stage
/// that uses it, and is keyed by the scope key. That key already embeds the host identity, the
/// execution domain and the storage-namespace anchor, so an entry never crosses a user-data root
/// and never crosses two fixtures. Two hosts of one user-data root in one process would share the
/// entry of a scope, which costs nothing: only one of them can hold that scope's owner claim, and
/// an entry can only ever skip a read. The Session root the observation read is remembered beside
/// the fingerprint as well, so an entry that belonged to another root — a scope key reused under a
/// different user-data root in one process — is observed in full instead of being compared against
/// a `stat` identity of a directory it never described.
///
/// Nothing is persisted and nothing is written to any file, so a restarted process starts with an
/// empty ledger and observes its first pass in full. A second process writing the same root is not
/// a fact this ledger can read: it is visible only through the `stat` inputs, and a write it makes
/// inside an existing Session directory is not visible at all.
/// [`FULL_OBSERVATION_INTERVAL_AGE`] exists for exactly those cases, together with an in-place
/// rewrite of a `metadata.json` or a `turn-catalog.json`.
///
/// # What the ledger is not
///
/// It is not authority and not a marker. The stage consults it only after it has read the
/// cognition partition, and it never lets a matching fingerprint stand in for a missing marker: a
/// scope whose partition holds no cursor of this source is always observed in full, because that
/// observation is what produces the marker. The same holds for every arm that leaves work pending:
/// a refused, conflicted or failed advance, a foreign cursor and an observation that failed or hit
/// a bound all forget their entry, so the re-read those arms answer with is what happens on the
/// next pass instead of being skipped over by the fingerprint.
mod full_observation_ledger {
    use std::collections::BTreeMap;
    use std::path::{Path, PathBuf};
    use std::sync::{Mutex, MutexGuard};
    use std::time::{Duration, Instant};

    use crate::service::workspace_intelligence::session_source::RootFingerprint;

    /// Passes one scope may go between two full observations, counting the full one.
    ///
    /// One cheap fingerprint per pass replaces one full observation until this bound is reached,
    /// so a full observation runs at least once every `FULL_OBSERVATION_INTERVAL_PASSES` passes of
    /// a scope. The standby floor doubles from 250 ms to 30 s, so this is about 4 s of a host
    /// that stays busy and about 8 minutes of an idle one; the age bound below owns the idle
    /// case, and this bound keeps the per-pass cost bounded on a busy host. Sixteen is a reviewed
    /// starting value, not a measurement optimum: one full observation of a 10 000-Session root
    /// costs about 5 s, so there is no reason to widen the staleness window further than this.
    pub(super) const FULL_OBSERVATION_INTERVAL_PASSES: u32 = 16;

    /// Age after which the full observation runs even though the fingerprint did not move.
    ///
    /// This is the bound for everything the fingerprint cannot see: an in-place rewrite inside an
    /// existing Session directory and a write another process made. Ten minutes keeps a small
    /// Session root cheap while an unnoticed change cannot outlive a coffee break.
    pub(super) const FULL_OBSERVATION_INTERVAL_AGE: Duration = Duration::from_secs(600);

    /// Largest number of scope entries this ledger keeps.
    ///
    /// An entry can outlive the scope that created it, so the map is bounded here rather than
    /// grown without a limit. The bound is far above the number of scopes one user-data root
    /// publishes, so it is a safety valve: clearing the ledger can only cost one full observation
    /// per scope, never a wrong answer.
    const MAX_SCOPES: usize = 4_096;

    /// What one scope's last full observation left behind.
    #[derive(Debug, Clone)]
    struct Entry {
        /// The Session root the observation read.
        root: PathBuf,
        /// The `stat` identity the observation was read from.
        fingerprint: RootFingerprint,
        /// When that observation ran.
        last_full_at: Instant,
        /// Consecutive passes that answered [`ObservationPlan::Skip`] since `last_full_at`.
        skipped: u32,
    }

    static LEDGER: Mutex<BTreeMap<String, Entry>> = Mutex::new(BTreeMap::new());

    fn ledger() -> MutexGuard<'static, BTreeMap<String, Entry>> {
        // A panic elsewhere must not turn every later cheap path into a panic of its own: the
        // ledger is a saving, and losing it costs one full observation.
        LEDGER
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// What the cursor stage may do with one scope after it read the cheap fingerprint.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(super) enum ObservationPlan {
        /// The fingerprint is the one the last full observation of this scope left behind.
        Skip,
        /// The Session root must be read in full.
        Full,
    }

    /// Decides one scope, and arms the next pass when the answer is [`ObservationPlan::Skip`].
    ///
    /// `root` is the Session root this pass read the fingerprint of, and it has to be the root the
    /// remembered observation described: an entry of another root states nothing about this one.
    /// `recorded` is the stage's own fact: whether the partition already holds a marker of this
    /// source. A scope that records none is always observed in full — a partition that was
    /// deleted and recreated, or one holding a value this source did not write, is exactly that
    /// state, and answering "skip" would leave it without a marker until the forced interval.
    pub(super) fn plan(
        scope_key: &str,
        root: &Path,
        observed: &RootFingerprint,
        recorded: bool,
    ) -> ObservationPlan {
        let mut ledger = ledger();
        let Some(entry) = ledger.get_mut(scope_key) else {
            // The first pass of this scope in this process has nothing to compare against.
            return ObservationPlan::Full;
        };
        if !recorded
            || entry.root != root
            || entry.fingerprint != *observed
            || entry.skipped + 1 >= FULL_OBSERVATION_INTERVAL_PASSES
            || entry.last_full_at.elapsed() >= FULL_OBSERVATION_INTERVAL_AGE
        {
            return ObservationPlan::Full;
        }
        entry.skipped = entry.skipped.saturating_add(1);
        ObservationPlan::Skip
    }

    /// Remembers one full observation that terminated the stage for its scope.
    pub(super) fn record_full(scope_key: &str, root: &Path, observed: &RootFingerprint) {
        let mut ledger = ledger();
        if !ledger.contains_key(scope_key) && ledger.len() >= MAX_SCOPES {
            ledger.clear();
        }
        ledger.insert(
            scope_key.to_owned(),
            Entry {
                root: root.to_path_buf(),
                fingerprint: observed.clone(),
                last_full_at: Instant::now(),
                skipped: 0,
            },
        );
    }

    /// Forgets one scope, so the next pass observes it in full.
    ///
    /// Every arm that leaves work pending for the next pass uses this: a retry only happens while
    /// that pass reads the root instead of answering from the fingerprint.
    pub(super) fn forget(scope_key: &str) {
        ledger().remove(scope_key);
    }

    /// Test-only: ages the recorded full observation so a fixture can reach the age bound.
    #[cfg(test)]
    pub(super) fn backdate_for_tests(scope_key: &str, age: Duration) {
        let mut ledger = ledger();
        let Some(entry) = ledger.get_mut(scope_key) else {
            return;
        };
        if let Some(backdated) = Instant::now().checked_sub(age) {
            entry.last_full_at = backdated;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::full_observation_ledger::{
        self, ObservationPlan, FULL_OBSERVATION_INTERVAL_AGE, FULL_OBSERVATION_INTERVAL_PASSES,
    };
    use crate::service::workspace_intelligence::session_source::{
        IndexFingerprint, RootFingerprint,
    };

    use std::path::Path;
    use std::time::{Duration, SystemTime};

    /// The Session root every observation below is stated to belong to.
    ///
    /// These cases are about the ledger's own bookkeeping, so the root only has to be one stable
    /// value; no filesystem is touched.
    fn root() -> &'static Path {
        Path::new("pass::tests::sessions")
    }

    /// A second Session root, for an entry that states nothing about [`root`].
    fn other_root() -> &'static Path {
        Path::new("pass::tests::sessions-elsewhere")
    }

    /// One directory root whose index stamp is `(len, seconds)`.
    fn directory(len: u64, seconds: u64) -> RootFingerprint {
        let stamp = SystemTime::UNIX_EPOCH + Duration::from_secs(seconds);
        RootFingerprint::Directory {
            root_modified: stamp,
            index: IndexFingerprint::Stamped {
                len,
                modified: stamp,
            },
        }
    }

    #[test]
    fn a_scope_without_a_remembered_observation_is_observed_in_full() {
        let scope = "pass::tests::unremembered";
        assert_eq!(
            full_observation_ledger::plan(scope, root(), &directory(1, 1), true),
            ObservationPlan::Full
        );
    }

    #[test]
    fn a_matching_fingerprint_skips_until_the_pass_bound() {
        let scope = "pass::tests::pass_bound";
        let observed = directory(1, 1);
        full_observation_ledger::record_full(scope, root(), &observed);

        // The first pass after a full observation may skip, and so may every pass up to one
        // before the interval: the full observation has to run again on the N-th pass.
        for skipped in 1..FULL_OBSERVATION_INTERVAL_PASSES {
            assert_eq!(
                full_observation_ledger::plan(scope, root(), &observed, true),
                ObservationPlan::Skip,
                "pass {skipped} of {FULL_OBSERVATION_INTERVAL_PASSES} still skips"
            );
        }
        assert_eq!(
            full_observation_ledger::plan(scope, root(), &observed, true),
            ObservationPlan::Full,
            "the interval forces one full observation"
        );
    }

    #[test]
    fn a_moved_fingerprint_is_observed_in_full() {
        let scope = "pass::tests::moved";
        full_observation_ledger::record_full(scope, root(), &directory(1, 1));

        assert_eq!(
            full_observation_ledger::plan(scope, root(), &directory(2, 1), true),
            ObservationPlan::Full,
            "a longer index moves the fingerprint"
        );
        assert_eq!(
            full_observation_ledger::plan(scope, root(), &directory(1, 2), true),
            ObservationPlan::Full,
            "a newer index or directory time moves the fingerprint"
        );
        assert_eq!(
            full_observation_ledger::plan(scope, root(), &RootFingerprint::RootAbsent, true),
            ObservationPlan::Full,
            "a root that disappeared moves the fingerprint"
        );
        assert_eq!(
            full_observation_ledger::plan(
                scope,
                root(),
                &RootFingerprint::NotShortCircuitable,
                true
            ),
            ObservationPlan::Full,
            "a root the cheap read refuses is observed in full"
        );
    }

    #[test]
    fn an_entry_of_another_root_is_observed_in_full() {
        let scope = "pass::tests::other_root";
        let observed = directory(1, 1);
        full_observation_ledger::record_full(scope, other_root(), &observed);

        // A scope key can be reused under another user-data root in one process, so the
        // remembered root has to agree too: an identity of a directory this entry never
        // described states nothing about this one.
        assert_eq!(
            full_observation_ledger::plan(scope, root(), &observed, true),
            ObservationPlan::Full,
            "an entry of another Session root never answers for this one"
        );
        assert_eq!(
            full_observation_ledger::plan(scope, other_root(), &observed, true),
            ObservationPlan::Skip,
            "the entry still answers for the root it was recorded for"
        );
    }

    #[test]
    fn a_scope_without_a_recorded_marker_is_observed_in_full() {
        let scope = "pass::tests::no_recorded_marker";
        let observed = directory(1, 1);
        full_observation_ledger::record_full(scope, root(), &observed);

        assert_eq!(
            full_observation_ledger::plan(scope, root(), &observed, false),
            ObservationPlan::Full,
            "a partition that holds no cursor of this source must produce one"
        );
        assert_eq!(
            full_observation_ledger::plan(scope, root(), &observed, true),
            ObservationPlan::Skip,
            "the refused pass did not arm anything"
        );
    }

    #[test]
    fn the_age_bound_forces_a_full_observation() {
        let scope = "pass::tests::age_bound";
        let observed = directory(1, 1);
        full_observation_ledger::record_full(scope, root(), &observed);
        assert_eq!(
            full_observation_ledger::plan(scope, root(), &observed, true),
            ObservationPlan::Skip
        );

        full_observation_ledger::backdate_for_tests(scope, FULL_OBSERVATION_INTERVAL_AGE);

        assert_eq!(
            full_observation_ledger::plan(scope, root(), &observed, true),
            ObservationPlan::Full,
            "the age bound forces the full observation the fingerprint cannot justify"
        );
    }

    #[test]
    fn a_forgotten_scope_is_observed_in_full() {
        let scope = "pass::tests::forgotten";
        let observed = directory(1, 1);
        full_observation_ledger::record_full(scope, root(), &observed);
        full_observation_ledger::forget(scope);

        assert_eq!(
            full_observation_ledger::plan(scope, root(), &observed, true),
            ObservationPlan::Full
        );
    }
}
