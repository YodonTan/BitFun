//! WP3.4a read-only status readout: the persisted-cursor state of one exact scope and
//! the saved-policy projection of one control record.
//!
//! # What this module is
//!
//! Two read-only projections the app-facing status facade needs beside the control
//! observation, kept here so the host read path and the facade stay small:
//!
//! - [`read_persisted_cursor`] answers whether one exact scope currently holds a
//!   persisted cognition cursor. It reports that state alone: the opaque cursor text,
//!   the incarnation token, the cognition root, the record path and the partition key
//!   never leave this module. `absent` states only that this read observed no cursor
//!   value; it is deliberately not proof of liveness, of restart recovery, or that a
//!   partition exists at all.
//! - [`project_saved_policy`] projects the already-parsed, fail-closed policy view into
//!   its read-only report. It performs no IO.
//!
//! # What it deliberately is not
//!
//! - It never creates, repairs or upgrades anything: the cognition store's `read`
//!   opens an existing record read-only and reports a missing one as observed-absent.
//!   There is no `initialize`, no directory creation, no `read_dir` and no glob here.
//! - It never speaks for running state. A domain row and the approval row describe
//!   SAVED CONFIGURATION; whether a row is in effect is a fact of the scope's tier and
//!   is deliberately not re-derived here.
//! - It projects no countdown: an `AutoTimeout` approval reports its mode alone and
//!   the stored timeout stays in the record.
//!
//! The module is gated on `workspace-intelligence-host` exactly like its two callers
//! (the host read path and the facade projection). It depends on neither `entries` nor
//! `agent-runtime`, so a host build without the runtime still projects both readouts.

#[cfg(test)]
use std::path::Path;

use openbitfun_services_core::workspace_intelligence_cognition::WorkspaceIntelligenceCognitionStore;

use crate::infrastructure::PathManager;

use super::app::{
    ApprovalPolicyReport, DomainPolicyReport, PersistedCursorReport, SavedPolicyReport,
};
use super::control::ControlObservation;
use super::policy::{
    ApprovalPolicy, ControlPolicyView, DomainPolicy, EnhancementDomain, PolicyPresence,
};
use super::scope::WorkspaceControlScope;

/// The read-only readout of one scope: its control observation, and the persisted
/// cursor state read once beside it.
///
/// No `Debug`: the observation carries the raw persisted policy payload.
pub(crate) struct ScopeStatusReadout {
    /// The control observation of this scope.
    ///
    /// Every producer hands a readout back together with the observation it was read
    /// for, so the projection has no state without one; the field is optional because
    /// the readout is the row-shaped value and not every row has an observation.
    pub(crate) observation: Option<ControlObservation>,
    /// Display name of the model this scope binds, from the same library snapshot the
    /// observation resolved against.
    ///
    /// `None` means the row binds no model (an `off` or `baseline` tier), the library could
    /// not be read, the bound id no longer resolves, or the library stores no name for it.
    /// It is never a guess, never a fallback label and never a credential: the model id stays
    /// the authority, and this is the label that id happens to carry.
    pub(crate) model_name: Option<String>,
    /// Whether this exact scope holds a persisted cognition cursor, as read here.
    pub(crate) cursor: PersistedCursorReport,
}

/// Reads whether one exact scope holds a persisted cognition cursor.
///
/// One read, of one exact scope: the cognition store is composed over this host's own
/// cognition root, construction performs no IO, and the store's own `read` hashes the
/// scope to its record path. It never lists the root, never globs, never initializes a
/// partition and never creates a directory, so an absent record stays absent.
///
/// The read is blocking SQLite IO, so it runs off the async worker. The answer is one
/// of three states:
///
/// - `persisted`: the scope's record exists and its cursor column holds a value;
/// - `absent`: the record exists with a NULL cursor column, or no record exists at
///   all. It is not proof of an accepted close, a reset or a delete, and not proof
///   that no partition exists;
/// - `unavailable`: the record exists but this build could not read it (a corrupt or
///   unrecognized document, an unsupported schema version, a storage fault), or the
///   blocking task itself did not complete. The fault column names the store's own
///   stable code, never its message: the message carries the record path.
pub(crate) async fn read_persisted_cursor(
    paths: &PathManager,
    scope: &WorkspaceControlScope,
) -> PersistedCursorReport {
    let cognition_root = paths.workspace_intelligence_cognition_dir();
    #[cfg(test)]
    record_cursor_read_for_tests(&cognition_root);
    // Construction is pure: it only composes the root the store hashes a record path
    // under, and the store's read never creates that root or a record in it.
    let store = WorkspaceIntelligenceCognitionStore::new(cognition_root);
    let scope_key = scope.as_str();
    match tokio::task::spawn_blocking(move || store.read(&scope_key)).await {
        Ok(Ok(Some(state))) if state.cursor.is_some() => cursor_report("persisted", None),
        // A record with a NULL cursor and no record at all are the same read-only
        // state: this scope holds nothing to resume from.
        Ok(Ok(Some(_))) | Ok(Ok(None)) => cursor_report("absent", None),
        Ok(Err(error)) => cursor_report("unavailable", Some(error.code())),
        // The blocking task itself did not complete: a host-side fault, never a
        // statement about the scope's storage.
        Err(_) => cursor_report("unavailable", Some("blocking_task_failed")),
    }
}

/// One cursor report from a state code and a stable fault code.
fn cursor_report(state: &str, fault: Option<&str>) -> PersistedCursorReport {
    PersistedCursorReport {
        state: state.to_owned(),
        fault: fault.map(str::to_owned),
    }
}

/// Projects one already-parsed policy view into its read-only report.
///
/// Pure and total: it reads the three domains in their stable
/// memory/cron/collaboration order through the view's own accessor, so the report
/// cannot drift from the parse rules. Every value is a stable code; a diagnostic code
/// is the only thing a fault carries, and the `auto_timeout` mode travels without its
/// duration.
pub(crate) fn project_saved_policy(view: &ControlPolicyView) -> SavedPolicyReport {
    let domains = EnhancementDomain::ALL
        .iter()
        .map(|domain| {
            let (state, autonomy, fault) = match view.domain(*domain) {
                DomainPolicy::Off => ("off", None, None),
                DomainPolicy::Active { autonomy } => ("active", Some(autonomy.key()), None),
                DomainPolicy::Unreadable { code } => ("unreadable", None, Some(code.as_str())),
            };
            DomainPolicyReport {
                domain: domain.key().to_owned(),
                state: state.to_owned(),
                autonomy: autonomy.map(str::to_owned),
                fault: fault.map(str::to_owned),
            }
        })
        .collect();
    let approval = match view.approval() {
        ApprovalPolicy::Off => ApprovalPolicyReport {
            mode: "off".to_owned(),
            fault: None,
        },
        ApprovalPolicy::Recommend => ApprovalPolicyReport {
            mode: "recommend".to_owned(),
            fault: None,
        },
        // The stored duration is deliberately not projected: the report carries the
        // mode alone, so no countdown and no timer semantics reach a surface.
        ApprovalPolicy::AutoTimeout { .. } => ApprovalPolicyReport {
            mode: "auto_timeout".to_owned(),
            fault: None,
        },
        ApprovalPolicy::Unreadable { code } => ApprovalPolicyReport {
            mode: "unreadable".to_owned(),
            fault: Some(code.as_str().to_owned()),
        },
    };
    SavedPolicyReport {
        // Presence is a fact of the record: a record without a policy payload is the
        // legacy and closed shape, which is a different statement from a payload this
        // build could not interpret.
        present: matches!(view.presence, PolicyPresence::Object),
        domains,
        approval,
    }
}

/// Test-only count of exact-scope cursor reads, armed for one cognition root.
///
/// The count is process-global, so a fixture arms it with its own cognition root:
/// only a read of that root is counted and every other fixture running beside it stays
/// invisible. A non-test build has no counter at all.
#[cfg(test)]
static CURSOR_READS_FOR_TESTS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// Cognition root the test-only counter above is armed for.
#[cfg(test)]
static CURSOR_READS_ROOT_FOR_TESTS: std::sync::RwLock<Option<std::path::PathBuf>> =
    std::sync::RwLock::new(None);

/// Serializes the fixtures that arm the test-only cursor-read counter.
///
/// The armed root is one process-global value, so two fixtures arming it at the same
/// time would count each other's window; the fixtures that use it hold this lock for
/// the whole armed window.
#[cfg(test)]
fn cursor_read_count_lock() -> &'static tokio::sync::Mutex<()> {
    static LOCK: std::sync::OnceLock<tokio::sync::Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

/// Takes the test lock that keeps one armed counter window exclusive.
#[cfg(test)]
pub(crate) async fn lock_cursor_read_count_for_tests() -> tokio::sync::MutexGuard<'static, ()> {
    cursor_read_count_lock().lock().await
}

/// Arms the test-only cursor-read counter for one cognition root and zeroes it.
#[cfg(test)]
pub(crate) fn arm_cursor_read_count_for_tests(cognition_root: &Path) {
    let mut armed = CURSOR_READS_ROOT_FOR_TESTS
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    *armed = Some(cognition_root.to_path_buf());
    CURSOR_READS_FOR_TESTS.store(0, std::sync::atomic::Ordering::SeqCst);
}

/// Disarms the test-only cursor-read counter.
#[cfg(test)]
pub(crate) fn disarm_cursor_read_count_for_tests() {
    let mut armed = CURSOR_READS_ROOT_FOR_TESTS
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    *armed = None;
}

/// Exact-scope cursor reads of the armed root since it was armed.
#[cfg(test)]
pub(crate) fn cursor_reads_for_tests() -> usize {
    CURSOR_READS_FOR_TESTS.load(std::sync::atomic::Ordering::SeqCst)
}

/// Moves the test-only counter for one read of `cognition_root`.
#[cfg(test)]
fn record_cursor_read_for_tests(cognition_root: &Path) {
    let armed = CURSOR_READS_ROOT_FOR_TESTS
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if armed.as_deref() != Some(cognition_root) {
        return;
    }
    CURSOR_READS_FOR_TESTS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::service::workspace_intelligence::scope::HostExecutionDomainKey;

    fn scope(workspace_id: &str) -> WorkspaceControlScope {
        let host = HostExecutionDomainKey::new("host-status", "local").expect("host is not blank");
        WorkspaceControlScope::new(&host, workspace_id).expect("workspace is not blank")
    }

    fn cognition_store(paths: &PathManager) -> WorkspaceIntelligenceCognitionStore {
        WorkspaceIntelligenceCognitionStore::new(paths.workspace_intelligence_cognition_dir())
    }

    fn test_paths(temp: &tempfile::TempDir) -> PathManager {
        PathManager::with_user_root_for_tests(temp.path().join("user"))
    }

    #[test]
    fn an_absent_policy_projects_three_closed_domains_in_stable_order() {
        let report = project_saved_policy(&ControlPolicyView::read(None));

        assert!(!report.present);
        let names: Vec<&str> = report
            .domains
            .iter()
            .map(|row| row.domain.as_str())
            .collect();
        assert_eq!(names, ["memory", "cron", "collaboration"]);
        for row in &report.domains {
            assert_eq!(row.state, "off");
            assert_eq!(row.autonomy, None);
            assert_eq!(row.fault, None);
        }
        assert_eq!(report.approval.mode, "off");
        assert_eq!(report.approval.fault, None);
    }

    #[test]
    fn a_saved_policy_projects_codes_and_never_payload_content() {
        let view = ControlPolicyView::read(Some(&json!({
            "domains": {
                "memory": { "enabled": true, "autonomy": "preauthorized_auto" },
                "cron": { "enabled": true, "autonomy": "future_autonomy_v9" },
                "collaboration": { "enabled": "yes" },
            },
            "approval": { "mode": "auto_timeout", "timeout_ms": 4242 },
        })));
        let report = project_saved_policy(&view);

        assert!(report.present);
        assert_eq!(report.domains[0].state, "active");
        assert_eq!(
            report.domains[0].autonomy.as_deref(),
            Some("preauthorized_auto")
        );
        assert_eq!(report.domains[1].state, "unreadable");
        assert_eq!(report.domains[1].autonomy, None);
        assert_eq!(report.domains[1].fault.as_deref(), Some("autonomy_unknown"));
        assert_eq!(report.domains[2].state, "unreadable");
        assert_eq!(
            report.domains[2].fault.as_deref(),
            Some("domain_enabled_malformed")
        );
        // The mode travels and the stored duration does not.
        assert_eq!(report.approval.mode, "auto_timeout");
        assert_eq!(report.approval.fault, None);
        let wire = serde_json::to_string(&report).expect("the report must serialize");
        assert!(!wire.contains("4242"), "{wire}");
        assert!(!wire.contains("future_autonomy_v9"), "{wire}");
        assert!(
            wire.contains(r#""approval":{"mode":"auto_timeout","fault":null}"#),
            "{wire}"
        );
    }

    #[test]
    fn a_non_object_policy_fails_every_row_closed_with_its_code() {
        let report = project_saved_policy(&ControlPolicyView::read(Some(&json!("on"))));

        assert!(report.present, "the payload is present, it just cannot be read");
        for row in &report.domains {
            assert_eq!(row.state, "unreadable");
            assert_eq!(row.fault.as_deref(), Some("policy_not_object"));
        }
        assert_eq!(report.approval.mode, "unreadable");
        assert_eq!(report.approval.fault.as_deref(), Some("policy_not_object"));
    }

    #[tokio::test]
    async fn a_missing_partition_reads_absent_and_creates_nothing() {
        let temp = tempfile::tempdir().expect("temporary root");
        let paths = test_paths(&temp);

        let report = read_persisted_cursor(&paths, &scope("workspace-missing")).await;

        assert_eq!(report.state, "absent");
        assert_eq!(report.fault, None);
        assert!(
            !paths.workspace_intelligence_cognition_dir().exists(),
            "a cursor read never initializes the cognition root"
        );
    }

    #[tokio::test]
    async fn a_stored_cursor_reads_persisted_and_an_unreadable_record_reads_unavailable() {
        let temp = tempfile::tempdir().expect("temporary root");
        let paths = test_paths(&temp);
        let scope = scope("workspace-cursor");
        let store = cognition_store(&paths);
        store.initialize(&scope.as_str()).expect("the partition initializes");
        store
            .commit_entries_with_cursor(&scope.as_str(), None, Some("cursor-envelope"), &[], &[])
            .expect("the fixture cursor is stored");

        let report = read_persisted_cursor(&paths, &scope).await;
        assert_eq!(report.state, "persisted");
        assert_eq!(report.fault, None);
        assert!(
            !format!("{report:?}").contains("cursor-envelope"),
            "the report carries the state, never the stored text"
        );

        // A record this build cannot read reports its own stable code, not a state.
        let mut partitions: Vec<std::path::PathBuf> =
            std::fs::read_dir(paths.workspace_intelligence_cognition_dir())
                .expect("the cognition root exists")
                .map(|entry| entry.expect("readable entry").path())
                .filter(|path| path.extension().and_then(|value| value.to_str()) == Some("sqlite"))
                .collect();
        partitions.sort();
        assert_eq!(partitions.len(), 1, "the fixture published one partition");
        std::fs::write(&partitions[0], b"not a database").expect("corrupt the partition");

        let report = read_persisted_cursor(&paths, &scope).await;
        assert_eq!(report.state, "unavailable");
        assert_eq!(report.fault.as_deref(), Some("corrupt_database"));
        assert!(
            !format!("{report:?}").contains(&partitions[0].to_string_lossy().to_string()),
            "the report carries a stable code, never the record path"
        );
    }

    #[tokio::test]
    async fn the_test_counter_counts_only_the_armed_cognition_root() {
        let _guard = lock_cursor_read_count_for_tests().await;
        let armed = tempfile::tempdir().expect("temporary root");
        let armed_paths = test_paths(&armed);
        let other = tempfile::tempdir().expect("temporary root");
        let other_paths = test_paths(&other);

        arm_cursor_read_count_for_tests(&armed_paths.workspace_intelligence_cognition_dir());
        let _ = read_persisted_cursor(&other_paths, &scope("workspace-beside")).await;
        assert_eq!(cursor_reads_for_tests(), 0, "another root is not counted");
        let _ = read_persisted_cursor(&armed_paths, &scope("workspace-armed")).await;
        let _ = read_persisted_cursor(&armed_paths, &scope("workspace-armed-again")).await;
        assert_eq!(cursor_reads_for_tests(), 2);
        disarm_cursor_read_count_for_tests();
        let _ = read_persisted_cursor(&armed_paths, &scope("workspace-after-disarm")).await;
        assert_eq!(cursor_reads_for_tests(), 2, "a disarmed counter stands still");
    }
}
