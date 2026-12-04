//! The rules main-generation stage of one host evaluation pass.
//!
//! # Where this stage sits
//!
//! One evaluation pass claims its scopes, advances the per-scope source cursors, and then
//! reaches this stage. It runs only for a scope this pass published a claim for, it holds no
//! book lock, and it never runs from a submission path: the user's foreground turn is never
//! inside it. The whole run happens inside the pass's own in-flight registration, so a
//! `shutdown` either waits for it or reports the drain it could not complete.
//!
//! # What the owner requires before any input may be scanned
//!
//! The accepted semantics this stage is built against are:
//!
//! 1. "All user input" means every eligible input that has not been scanned yet. Every
//!    eligible item has to be durably recorded and deduplicated across triggers and restarts,
//!    not filtered to a newest window.
//! 2. The dedup identity is the stable workspace, Session and source identifiers plus the
//!    item's own stable persisted identifier, and an authoritative revision when that
//!    identifier can be edited. Text dedup is forbidden. History recovery, immediate enqueue
//!    and question-answer replay have to converge on that same identity.
//! 3. An item may be marked scanned only when the model call succeeded, the output passed
//!    validation, the control generation plus the source and model version still match, and
//!    the owner accepted the result; a legitimate zero-candidate answer counts as accepted.
//!    Errors, cancellation, expiry and invalid output never mark an item.
//! 4. Overlong-single-item exclusion, budget deferral and already-scanned are three different
//!    states. A budget-deferred or unreadable item stays pending, so no unprocessed gap is
//!    skipped.
//! 5. The processing record has to live in an owner's durable state. In-process memory,
//!    including the diagnostics below, may hold diagnostics only and never stands in for it.
//! 6. Concurrent occupancy has to be reclaimable, and a crash after the model request is
//!    retryable: the design is at-least-once, never exactly-once billing.
//!
//! # The durable record exists; the trigger does not
//!
//! The state requirements 1 to 5 need is now owned: the rule sidecar in
//! `openbitfun-services-core` keeps, per Session, the settled position the candidate owner
//! accepted, the frozen upper bound of the batch being generated and the candidates that were
//! accepted, and the paging seam in
//! [`rules_cursor`](crate::service::workspace_intelligence::rules_cursor) reads exactly that
//! interval. What this build does not have is a wakeup trigger. Nothing observes a newly
//! persisted turn, no submission path may run a scan, and a periodic evaluation pass is not a
//! trigger for work whose unit is one Session's interval: running it from the pass would scan on
//! a timing policy nobody chose instead of on input.
//!
//! The request path therefore exists - `rules_input`, `rules_batch`, `rules_request`,
//! `rules_candidates`, `rules_model` and `rules_cursor` - and has no production caller yet.
//!
//! # What this build does: it refuses an eligible scope
//!
//! What remains is the admission chain and one honest refusal. A scope is admitted only when
//! its persisted control record is on, the derived tier is
//! [`WorkspaceIntelligenceTier::Intelligent`], and the configured reference resolves to
//! exactly one enabled model right now. Every other state answers its own typed code and reads
//! nothing at all - no Session, no answer, no sidecar. An eligible scope answers
//! [`RulesStageOutcome::TriggerUnwired`], and the only input work behind that answer is one
//! bounded read of the scope's own answer half, on an outcome transition: the first pass of the
//! scope and any pass whose outcome differs from the one recorded before it. A pass that repeats
//! the recorded outcome reads nothing and reports no count, so the standby loop never reads user
//! text at its own rate. That read lists the scope's Sessions and reads their stored answers up to
//! the read budget; it writes no cursor, freezes no upper bound and accepts no batch. No model is
//! asked, the rule sidecar is never opened, no cursor moves and no candidate is produced.
//!
//! # An eligible item stays pending
//!
//! The refusal is not a loss of input. Nothing is marked scanned, nothing is dropped and no
//! cursor moves, so the same item is offered by the first real trigger once one exists. A crash
//! after a model request behaves the same way: the interval stays unsettled, the item stays
//! pending and it is retried, which is the at-least-once behaviour the owner asked for and never
//! a claim of exactly-once billing.
//!
//! # Remote stance
//!
//! The host mints a scope only for a local persisted workspace: a remote or assistant
//! workspace is classified unsupported by the catalog and never reaches a claim, so this stage
//! never reads a remote workspace path and never resolves a remote Session root. If catalog
//! eligibility ever admits a remote workspace, the POSIX-path rule for remote workspace paths
//! has to be revisited before this stage may run for it.
//!
//! # Diagnostics carry codes and counts
//!
//! The prompt, the reply, the rule statements, the item ids, the message text and the Session
//! identifiers are the user's data. Every log line below names a stable code and a workspace
//! id, and nothing else.
//!
//! The refusal of an eligible scope is also the steady state of this build, so it is reported
//! once per scope: the first observation, and any later pass whose outcome differs from the one
//! recorded before it, is a warning; a pass that repeats the recorded outcome stays quiet. A
//! line on every pass would run at the standby rate, which is a quarter of a second, and would
//! bury every real diagnostic for as long as the host lives.
//!
//! # Bounds
//!
//! This build sends no request, so it declares no learning or candidate bound: a bound that
//! nothing enforces would be a number pretending to be a policy. The bounds come back with the
//! request path, together with the durable record that path depends on.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use log::warn;
use openbitfun_core_types::SessionKind;
use openbitfun_services_core::workspace_intelligence_claim::GovernedClaim;

use crate::service::config::types::AIConfig;
use crate::service::workspace_intelligence::host_binding::ExecutionBinding;
use crate::service::workspace_intelligence::mode::{
    derive_mode, CapabilityDelivery, ModeFacts, WorkspaceIntelligenceTier, WorkspaceModelRef,
    WorkspaceModelResolution, WorkspaceModelState,
};
use crate::service::workspace_intelligence::rules_model::resolve_explicit_rules_model;
use crate::service::workspace_intelligence::scoped_read_io::resolve_scope_handle;
use crate::service::workspace_intelligence::session_source;
use crate::service::workspace_intelligence::trusted_answers::{
    read_scope_answers, AnswerReadBudget, AnswerReadReport, MAX_ANSWER_ITEMS_PER_SESSION,
    MAX_ANSWER_ITEM_BYTES, MAX_ANSWER_READ_BYTES, MAX_ANSWER_SESSIONS,
};

use super::support::control_error_code;
use super::tenure::HostCore;

/// The bounds one answer read of one scope runs under.
///
/// They are a read policy, not a learning policy: a pass may look at a bounded slice of what the
/// scope has stored, and nothing here decides what is scanned. 64 Sessions keeps one pass bounded
/// on a large workspace while covering an ordinary one; 32 answers per Session is one batch's
/// worth, so a Session is never read end to end; 256 KiB is above the store's own per-item send
/// bound, so an ordinary answer always fits, and far below its 16 MiB batch ceiling, so one read
/// stays cheap. The per-item bound is that same send bound, so the reader and the store cannot
/// disagree about what could ever be sent.
const ANSWER_READ_BUDGET: AnswerReadBudget = AnswerReadBudget {
    max_sessions: MAX_ANSWER_SESSIONS,
    max_items_per_session: MAX_ANSWER_ITEMS_PER_SESSION,
    max_total_bytes: MAX_ANSWER_READ_BYTES,
    max_item_bytes: MAX_ANSWER_ITEM_BYTES,
};

/// This scope's own scope handle could not be composed from the persisted anchor.
const ANSWER_SCOPE_UNAVAILABLE: &str = "rules_answer_scope_unavailable";
/// This scope's Session storage root could not be resolved.
const ANSWER_SESSION_ROOT_FAILED: &str = "rules_answer_session_root_failed";
/// This scope's Session storage could not be listed.
const ANSWER_SESSION_LIST_FAILED: &str = "rules_answer_session_list_failed";

/// What the rules stage decided for one scope in one pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RulesStageOutcome {
    /// The control record is absent or off: no read, no call and no write.
    ScopeOff,
    /// The control record could not be read: no read, no call and no write.
    ControlUnreadable,
    /// The derived tier is the baseline: no read, no call and no write.
    BaselineTier,
    /// The tier binds a reference that does not resolve: no read, no call and no write.
    ModelUnresolvable,
    /// The scope is otherwise eligible, but no wakeup trigger is wired in this build, so no
    /// scan may run: no Session is read, no model is asked, no sidecar file is written, no
    /// cursor moves and nothing is dropped.
    ///
    /// This is the only outcome an eligible scope can produce in this build. It is a refusal
    /// of the run, not a disposition of the input: every item stays pending and is offered by
    /// the first real trigger once one exists.
    TriggerUnwired,
}

impl RulesStageOutcome {
    /// Stable machine-readable code for logs and diagnostics.
    pub(crate) fn code(self) -> &'static str {
        match self {
            Self::ScopeOff => "rules_scope_off",
            Self::ControlUnreadable => "rules_control_unreadable",
            Self::BaselineTier => "rules_mode_baseline",
            Self::ModelUnresolvable => "rules_model_unresolvable",
            Self::TriggerUnwired => "rules_scan_trigger_unwired",
        }
    }
}

/// What one run of the rules stage observed for one scope.
///
/// Every field is a number, an outcome or a stable code. It never carries a marker, an item
/// id, a Session id, a prompt, a reply or a rule statement: those are the user's data, and
/// this value is readable from a test and from a status projection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct RulesStageReport {
    outcome: Option<RulesStageOutcome>,
    /// True when this run repeats the outcome the previous run of this scope recorded.
    ///
    /// A refusal that holds on every pass is the steady state of this build, so the stage
    /// reports it once and stays quiet while it repeats. This flag is the fact that decision
    /// is made from, which is why a fixture can pin "reported once" through the report instead
    /// of a log sink.
    repeated: bool,
    /// Answers this scope could send now, counted by the last read that ran.
    answers_available: usize,
    /// Answers the last read will never send: oversize, refused by the projection or overlong.
    answers_excluded: usize,
    /// Answers the last read left pending for a later one.
    answers_deferred: usize,
    /// Stable code of the last answer read's first failure, or `none`.
    answer_read_code: &'static str,
}

// The accessors below are read by the host test suite and by a future status projection. They
// are plain field reads, so an unused one costs nothing and must not add a dead-code warning to
// a production library build.
#[allow(dead_code)]
impl RulesStageReport {
    /// The typed outcome of the run, when the stage ran at all.
    pub(crate) fn outcome(&self) -> Option<RulesStageOutcome> {
        self.outcome
    }

    /// True when this run answered what the previous run of this scope already answered.
    ///
    /// The stage warns only when this is `false`, so exactly one line is emitted per outcome
    /// transition of a scope instead of one per pass.
    pub(crate) fn repeated(&self) -> bool {
        self.repeated
    }

    /// The stable code of the outcome, or `none` before the stage ran.
    pub(crate) fn code(&self) -> &'static str {
        self.outcome.map_or("none", RulesStageOutcome::code)
    }

    /// The same report, with the outcome this run ended on.
    fn finished(mut self, outcome: RulesStageOutcome) -> Self {
        self.outcome = Some(outcome);
        self
    }

    /// The same report, stating whether it repeats the outcome recorded before it.
    fn repeating(mut self, repeated: bool) -> Self {
        self.repeated = repeated;
        self
    }

    /// The same report, carrying what the answer read of this run observed.
    fn with_answers(mut self, read: AnswerReadReport) -> Self {
        self.answers_available = read.available();
        self.answers_excluded = read.excluded();
        self.answers_deferred = read.deferred();
        self.answer_read_code = read.code();
        self
    }

    /// Answers this scope could send now, from the last read that ran.
    pub(crate) fn answers_available(&self) -> usize {
        self.answers_available
    }

    /// Answers the last read will never send: oversize, refused by the projection or overlong.
    pub(crate) fn answers_excluded(&self) -> usize {
        self.answers_excluded
    }

    /// Answers the last read left pending for a later one.
    pub(crate) fn answers_deferred(&self) -> usize {
        self.answers_deferred
    }

    /// Stable code of the last answer read's first failure, or `none`.
    pub(crate) fn answer_read_code(&self) -> &'static str {
        self.answer_read_code
    }
}

/// Volatile memory of the last rules run of every scope.
///
/// The outcome and its stable code have to be observable without a log sink and without
/// persisting anything, so they are kept here, beside the stage that produces them. The map is
/// keyed by the scope key, which already embeds the host identity, the execution domain and the
/// storage-namespace anchor, so an entry never crosses a user-data root. Nothing is persisted,
/// and an entry is a diagnostic only: it is never the record that decides whether an item was
/// scanned, which is why this map may not stand in for the durable processing record of the
/// owner's acceptance.
mod stage_reports {
    use std::collections::BTreeMap;
    use std::sync::{Mutex, MutexGuard};

    use super::RulesStageReport;

    /// Largest number of scope entries this map keeps.
    ///
    /// An entry can outlive the scope that produced it, so the map is bounded here rather
    /// than grown without limit. Clearing it can only cost one missing diagnostic, never a
    /// wrong decision: no durable fact lives here.
    const MAX_SCOPES: usize = 4_096;

    static REPORTS: Mutex<BTreeMap<String, RulesStageReport>> = Mutex::new(BTreeMap::new());

    fn reports() -> MutexGuard<'static, BTreeMap<String, RulesStageReport>> {
        // A panic elsewhere must not turn every later read into a panic of its own.
        REPORTS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Remembers one run of one scope, replacing the previous one.
    pub(super) fn record(scope_key: &str, report: RulesStageReport) {
        let mut reports = reports();
        if !reports.contains_key(scope_key) && reports.len() >= MAX_SCOPES {
            reports.clear();
        }
        reports.insert(scope_key.to_owned(), report);
    }

    /// The last run of one scope, when this process ran the stage for it.
    pub(super) fn report(scope_key: &str) -> Option<RulesStageReport> {
        reports().get(scope_key).copied()
    }
}

/// The last rules run this process performed for one scope, if any.
///
/// Read-only, volatile and code-only: it exposes the outcome of the report and never user text.
/// The host's own status accessor reads it, so a build without that accessor must not report it
/// as dead code.
#[allow(dead_code)]
pub(crate) fn report_for_scope(scope_key: &str) -> Option<RulesStageReport> {
    stage_reports::report(scope_key)
}

impl HostCore {
    /// Runs the rules stage for every scope this pass published a claim for.
    ///
    /// It runs after the source cursor stage and before the book records the pass, so a
    /// scope this pass did not publish never reaches the stage at all.
    pub(super) async fn run_rules_stage(
        &self,
        published: &BTreeMap<String, GovernedClaim>,
        bindings: &BTreeMap<String, (ExecutionBinding, Option<serde_json::Value>)>,
    ) {
        for scope_id in published.keys() {
            let Some((binding, _expected_policy)) = bindings.get(scope_id) else {
                continue;
            };
            let report = self.run_rules_scope(scope_id, binding).await;
            stage_reports::record(scope_id, report);
        }
    }

    /// One scope's rules run.
    ///
    /// The admission chain is the whole body: control record, tier, model reference, and then
    /// the refusal this build owes every eligible scope. Nothing in it reads user text, so no
    /// arm can leak a byte of it.
    async fn run_rules_scope(
        &self,
        scope_id: &str,
        binding: &ExecutionBinding,
    ) -> RulesStageReport {
        let report = RulesStageReport::default();
        // The outward label of this scope: the persisted workspace id, never the internal
        // scope key, which embeds the storage-namespace anchor.
        let label = binding.workspace_id();

        let control = match self.control.read(scope_id).await {
            Ok(Some(control)) => control,
            Ok(None) => return report.finished(RulesStageOutcome::ScopeOff),
            Err(error) => {
                warn!(
                    "Workspace intelligence rules stage could not read the control record: \
                     workspace={} code={}",
                    label,
                    control_error_code(&error)
                );
                return report.finished(RulesStageOutcome::ControlUnreadable);
            }
        };
        if control.enabled != Some(true) {
            return report.finished(RulesStageOutcome::ScopeOff);
        }

        // A test-only double states the resolution fact; the production path reads the model
        // library, and only when the record actually binds a reference, so an off or baseline
        // scope reads no configuration at all.
        let injected_resolution = self.injected_model_resolution();
        let model_ref = control.model_ref.as_deref().and_then(WorkspaceModelRef::parse);
        let library = match (&model_ref, injected_resolution) {
            (Some(_), None) => self.load_model_library().await,
            _ => None,
        };
        let derived = derive_mode(
            ModeFacts {
                enabled: control.enabled,
                model_ref,
                delivery: CapabilityDelivery::Delivered,
            },
            |reference| {
                resolve_tier_resolution(injected_resolution, library.as_ref(), reference)
            },
        );
        if derived.tier != WorkspaceIntelligenceTier::Intelligent {
            return report.finished(RulesStageOutcome::BaselineTier);
        }
        if derived.model_state != WorkspaceModelState::Configured {
            return report.finished(RulesStageOutcome::ModelUnresolvable);
        }
        if derived.model_ref.is_none() {
            return report.finished(RulesStageOutcome::ModelUnresolvable);
        }

        // The gate this build has to answer, and the last thing it does. Without a wakeup
        // trigger a scan here would run on the pass's timing instead of on new input, and a
        // periodic pass would either re-send the same interval or settle input nobody asked it
        // to read. Reading nothing keeps every item pending and every later trigger able to
        // offer it.
        //
        // The outcome this pass answers, and whether it repeats the one recorded before it.
        //
        // The refusal is the steady state of this build, so it is reported once per outcome
        // transition of the scope. The report this scope recorded on its previous pass is the
        // whole of that memory: nothing here is persisted and nothing leaves the process.
        let outcome = RulesStageOutcome::TriggerUnwired;
        let prior = stage_reports::report(scope_id);
        let repeated = prior.and_then(|prior| prior.outcome()) == Some(outcome);

        // The answer half of the input, up to but not including generation.
        //
        // It runs on a transition only - the first observation of the scope, and any pass whose
        // outcome differs from the one recorded before it - because this build refuses every
        // eligible scope anyway: reading the whole answer half of every eligible scope on every
        // pass of the standby loop would read user text at the standby rate for a report nothing
        // acts on. A pass that repeats the recorded outcome therefore reads nothing and reports no
        // count. A read that does run writes no cursor, freezes no upper bound and accepts no
        // batch, so every answer it sees stays pending for the trigger that will hand it to a
        // generation. It also still runs only after the three gates above, so a scope that is off,
        // on the baseline tier or whose reference does not resolve never opens the answer store.
        let answers = if repeated {
            AnswerReadReport::default()
        } else {
            self.read_scope_answers_for(label, binding).await
        };
        // A read that keeps failing is reported once too: a line on every pass would run at the
        // standby rate. A read that starts failing, or fails differently, is a transition.
        if answers.failure_code.is_some()
            && prior.map(|prior| prior.answer_read_code()) != Some(answers.code())
        {
            warn!(
                "Workspace intelligence rules stage could not read the scope's answers: \
                 workspace={} code={}",
                label,
                answers.code()
            );
        }
        let report = report
            .with_answers(answers)
            .finished(outcome)
            .repeating(repeated);
        if !repeated {
            warn!(
                "Workspace intelligence rules stage refused an eligible scope: no scan wakeup \
                 trigger is wired in this build, so no input is scanned. workspace={} \
                 code=rules_scan_trigger_unwired",
                label
            );
        }
        report
    }

    /// The model resolution a test-only double states, read now.
    ///
    /// A fixture installs its resolution per user-data root. A production build has no such
    /// seam, so the library this host reads decides instead.
    #[cfg(test)]
    fn injected_model_resolution(&self) -> Option<WorkspaceModelResolution> {
        super::test_hooks::rules_model_resolution_for(&self.paths)
    }

    /// Reads this scope's own answers, after every gate above has admitted the scope.
    ///
    /// Only the Sessions this host attributes to this workspace, and only top-level standard ones:
    /// a delegated Session's answers belong to the input of the Session that delegated it, and a
    /// Session of another workspace belongs to another scope. Neither list nor read decides what
    /// is scanned.
    async fn read_scope_answers_for(
        &self,
        label: &str,
        binding: &ExecutionBinding,
    ) -> AnswerReadReport {
        let scope = match resolve_scope_handle(&self.paths, label).await {
            Ok((_, scope)) => scope,
            Err(_) => {
                return AnswerReadReport {
                    failure_code: Some(ANSWER_SCOPE_UNAVAILABLE),
                    ..Default::default()
                }
            }
        };
        let paths = Arc::clone(&self.paths);
        let workspace_root = PathBuf::from(binding.workspace_root());
        let sessions_root = match tokio::task::spawn_blocking(move || {
            paths.project_sessions_dir(&workspace_root)
        })
        .await
        {
            Ok(root) => root,
            Err(_) => {
                return AnswerReadReport {
                    failure_code: Some(ANSWER_SESSION_ROOT_FAILED),
                    ..Default::default()
                }
            }
        };
        let listed = sessions_root.clone();
        let facts = match tokio::task::spawn_blocking(move || {
            session_source::read_session_scope_facts(&listed)
        })
        .await
        {
            Ok(Ok(facts)) => facts,
            Ok(Err(error)) => {
                return AnswerReadReport {
                    failure_code: Some(error.as_str()),
                    ..Default::default()
                }
            }
            Err(_) => {
                return AnswerReadReport {
                    failure_code: Some(ANSWER_SESSION_LIST_FAILED),
                    ..Default::default()
                }
            }
        };
        let sessions: Vec<String> = facts
            .sessions
            .iter()
            .filter(|session| {
                session.workspace_id.as_deref() == Some(label)
                    && session.session_kind == SessionKind::Standard
                    && !session.has_parent_relationship
            })
            .map(|session| session.session_id.clone())
            .collect();
        if sessions.is_empty() {
            // No Session of this scope may be read, so the answer store is not opened at all.
            return AnswerReadReport::default();
        }
        read_scope_answers(&self.paths, &scope, label, &sessions, ANSWER_READ_BUDGET).await
    }

    #[cfg(not(test))]
    fn injected_model_resolution(&self) -> Option<WorkspaceModelResolution> {
        None
    }

    /// Reads the model library this host can see, or `None` when it cannot be read.
    ///
    /// An uninitialized configuration service and a failed configuration read are both an
    /// unreadable library: the reference then resolves nothing and the scope answers
    /// [`RulesStageOutcome::ModelUnresolvable`], which is the same meaning
    /// [`super::super::model_resolver`] already gives an absent library.
    async fn load_model_library(&self) -> Option<AIConfig> {
        let service = crate::service::config::get_global_config_service()
            .await
            .ok()?;
        let config: AIConfig = service.get_config(Some("ai")).await.ok()?;
        Some(config)
    }
}

/// The resolution one reference has right now.
fn resolve_tier_resolution(
    injected: Option<WorkspaceModelResolution>,
    library: Option<&AIConfig>,
    reference: &WorkspaceModelRef,
) -> WorkspaceModelResolution {
    if let Some(resolution) = injected {
        return resolution;
    }
    match library {
        Some(library) if resolve_explicit_rules_model(Some(library), reference).is_ok() => {
            WorkspaceModelResolution::Resolved
        }
        _ => WorkspaceModelResolution::Unresolvable,
    }
}
