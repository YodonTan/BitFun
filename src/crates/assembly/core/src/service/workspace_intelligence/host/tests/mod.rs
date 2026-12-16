//! Test suite of the workspace intelligence host.
//!
//! One shared harness lives here: the fixture that writes a real persisted registry
//! and a real storage anchor under one temporary user root, plus the small record
//! builders and wait helpers every case starts from. The cases themselves live in
//! the topic modules declared below, one file per concern, and each of them reaches
//! this harness through `use super::*`.

mod binding;
mod bootstrap_and_anchor;
mod control_errors;
mod cursor_stage;
mod delivery_gate_exits;
mod drain;
mod governance_spawn;
mod hint_and_standby;
mod initial_enable_admission;
mod initial_enable_anchor_preparation;
#[cfg(feature = "agent-runtime")]
mod initial_enable_confirmation;
mod initial_enable_preparation;
mod latch;
// The scope-keyed exclusive pass: what one workspace's pass may block and what it may not. It
// parks a real pass inside its model call and drives the real app facade, so it needs both the
// model seam the pass is gated on and the runtime the settings entries are gated on.
#[cfg(all(feature = "ai-adapter-runtime", feature = "agent-runtime"))]
mod scope_pass_isolation;
mod profile_and_process;
mod publish_windows;
// The rules stage is gated on the model seam it calls, exactly as the stage itself is: a
// host-only test build cannot drive a stage it does not compile.
#[cfg(feature = "ai-adapter-runtime")]
mod rules_stage;
// The rule sidecar's per-Session dual cursor: freeze, page, verify and accept against the real
// sidecar store over a temporary root. It pins the paging seam this crate owns, so a change that
// skips a gap, re-reads settled input or books a failure as progress fails here.
#[cfg(feature = "ai-adapter-runtime")]
mod rules_dual_cursor;
#[cfg(feature = "ai-adapter-runtime")]
mod rules_pass;
// The one caller of the rules projection: what a turn's system prompt carries, against the real
// control record and the real candidate store. It needs the `agent-runtime` half of the injection
// module and nothing from the model seam.
#[cfg(feature = "agent-runtime")]
mod rules_injection;
mod unsupported_records;

use super::compiled::{
    HostTiming, WorkspaceCatalogSource, WorkspaceIntelligenceHost,
    WorkspaceIntelligenceHostOptions,
};
use super::{
    HostPause, WorkspaceIntelligenceHostBlock, WorkspaceIntelligenceHostDrain,
    WorkspaceIntelligenceHostReason, WorkspaceIntelligenceHostScopeState,
    WorkspaceIntelligenceHostState, WorkspaceIntelligenceHostSurface,
    WorkspaceIntelligenceHostUnsupportedProfile,
    WorkspaceIntelligenceHostUnsupportedScope,
};
use crate::infrastructure::PathManager;
use crate::service::workspace_intelligence::catalog_readonly;
use crate::service::workspace_intelligence::host_binding::{
    classify, BindingState, ExecutionBinding, EXECUTION_BINDING_SCHEMA_VERSION,
    LOCAL_EXECUTION_DOMAIN,
};
use crate::service::workspace_intelligence::profiles::profile_support;
use crate::service::workspace_intelligence::scope::{
    HostExecutionDomainKey, WorkspaceControlScope,
};
use crate::service::workspace_intelligence::session_source;
use openbitfun_core_types::product_identity::product_id;
use openbitfun_services_core::json_store::JsonFileStore;
use openbitfun_services_core::persistence::{PersistenceService, StorageOptions};
use openbitfun_services_core::runtime_ownership::RuntimeDeployment;
use openbitfun_services_core::workspace_intelligence_cognition::WorkspaceIntelligenceCognitionStore;
use openbitfun_services_core::workspace_intelligence_commit::{
    GovernedClaimRefusal, GovernedCommitOutcome, GovernedCommitRefusal,
};
use openbitfun_services_core::workspace_intelligence_host_anchor::{
    HostAnchorEnsure, HostAnchorStore, HOST_ANCHOR_FILE_NAME, HOST_ID_PREFIX,
};
use openbitfun_services_core::workspace_intelligence_store::{
    ControlFieldUpdate, ControlGenerationExpectation, WorkspaceIntelligenceControlPatch,
    WorkspaceIntelligenceStore,
};
use openbitfun_services_core::workspace_persistence::{
    WorkspacePersistenceData, WORKSPACE_PERSISTENCE_FORMAT_VERSION,
};
use openbitfun_services_core::workspace_records::WorkspaceInfo;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

const DEADLINE: Duration = Duration::from_secs(30);
const SETTLE: Duration = Duration::from_millis(300);

/// Fast standby timing: a fixture must never wait for the 250 ms default.
fn fast() -> HostTiming {
    HostTiming::new(Duration::from_millis(5), Duration::from_millis(20), Duration::from_secs(2))
}

/// Standby timing that never ticks, for fixtures that drive passes explicitly.
fn sleeping() -> HostTiming {
    HostTiming::new(Duration::from_secs(3600), Duration::from_secs(3600), Duration::from_secs(2))
}

fn options(timing: HostTiming) -> WorkspaceIntelligenceHostOptions {
    WorkspaceIntelligenceHostOptions::with_timing(timing)
}

/// The composition source a fixture hands over: no hint, so only the coarse
/// fallback wakes the host. `WorkspaceCatalogSource` carries nothing else.
fn source() -> WorkspaceCatalogSource {
    WorkspaceCatalogSource::without_hint()
}

/// The anchor payload without its prefix: the string that must never reach
/// status data or a log line.
fn anchor_suffix(host_id: &str) -> &str {
    host_id.strip_prefix(HOST_ID_PREFIX).unwrap_or(host_id)
}

/// One isolated user root plus the persisted-registry writer over it.
///
/// The fixture writes the registry through the same persistence owner the
/// workspace service uses (`workspace_data` under the user-data root), so the
/// bytes the host reads are the production shape. It holds no workspace
/// runtime on purpose: the host feature must not compile one, and neither does
/// its test fixture.
struct Fixture {
    dir: tempfile::TempDir,
    paths: Arc<PathManager>,
}

impl Fixture {
    async fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let paths = Arc::new(PathManager::with_user_root_for_tests(dir.path().join("user")));
        Self { dir, paths }
    }

    fn control_dir(&self) -> PathBuf {
        self.paths.workspace_intelligence_control_dir()
    }

    fn lease_dir(&self) -> PathBuf {
        self.paths.workspace_intelligence_lease_dir()
    }

    fn cognition_dir(&self) -> PathBuf {
        self.paths.workspace_intelligence_cognition_dir()
    }

    /// The registry file the reader and the owner both address.
    fn registry_path(&self) -> PathBuf {
        catalog_readonly::catalog_path(&self.paths)
    }

    fn control(&self) -> WorkspaceIntelligenceStore {
        WorkspaceIntelligenceStore::new(self.control_dir(), vec![1])
    }

    fn scope(&self, host_id: &str, workspace_id: &str) -> String {
        let host = HostExecutionDomainKey::new(host_id, LOCAL_EXECUTION_DOMAIN).unwrap();
        WorkspaceControlScope::new(&host, workspace_id).unwrap().as_str()
    }

    /// Publishes the registry through the persistence owner under the same key
    /// the workspace service writes, so the fixture cannot drift from the
    /// persisted shape the host reads.
    async fn publish(&self, records: Vec<Value>) {
        save_registry(&self.paths, records).await;
    }

    /// Mints the storage-namespace anchor once and returns its host id.
    async fn anchor(&self) -> String {
        let store = HostAnchorStore::new(WorkspaceIntelligenceHost::anchor_root_for_tests(
            &self.paths,
        ));
        match store.ensure().await.unwrap() {
            HostAnchorEnsure::Created(anchor) | HostAnchorEnsure::Existing(anchor) => {
                anchor.host_id().to_owned()
            }
        }
    }

    fn anchor_bytes(&self) -> Vec<u8> {
        std::fs::read(
            WorkspaceIntelligenceHost::anchor_root_for_tests(&self.paths)
                .join(HOST_ANCHOR_FILE_NAME),
        )
        .unwrap()
    }

    /// Observed binding the host should compare against.
    async fn binding(&self, host_id: &str, workspace_id: &str) -> ExecutionBinding {
        let catalog = catalog_readonly::read_persisted_catalog(&self.paths)
            .await
            .unwrap();
        ExecutionBinding::observed(host_id, catalog.workspace(workspace_id).unwrap())
    }

    fn bound_policy(binding: &ExecutionBinding) -> Value {
        json!({
            "execution_binding": {
                "schema_version": binding.schema_version(),
                "host_id": binding.host_id(),
                "execution_domain": binding.execution_domain(),
                "workspace_id": binding.workspace_id(),
                "workspace_root": binding.workspace_root(),
                "workspace_kind": binding.workspace_kind(),
                "is_worktree_child": binding.is_worktree_child(),
                "worktree_parent_id": binding.worktree_parent_id(),
                "worktree_is_main": binding.worktree_is_main(),
                "main_repo_path": binding.main_repo_path(),
            },
            "domains": {"memory": {"enabled": true}},
        })
    }

    /// The complete local-shaped binding fence for one arbitrary workspace id
    /// and root.
    ///
    /// [`Fixture::bound_policy`] serializes the binding this host OBSERVES, which
    /// only exists for an eligible record. A record this host classifies as
    /// unsupported never reaches an observation, so a fixture that wants to show
    /// "even a well-formed ON record is refused" has to state the fence the host
    /// would demand of a local record at that id and root: schema version, the
    /// host/domain/id/root identity and all five worktree fields.
    fn local_shaped_policy(host_id: &str, workspace_id: &str, workspace_root: &str) -> Value {
        json!({
            "execution_binding": {
                "schema_version": EXECUTION_BINDING_SCHEMA_VERSION,
                "host_id": host_id,
                "execution_domain": LOCAL_EXECUTION_DOMAIN,
                "workspace_id": workspace_id,
                "workspace_root": workspace_root,
                "workspace_kind": "local_workspace",
                "is_worktree_child": false,
                "worktree_parent_id": Value::Null,
                "worktree_is_main": Value::Null,
                "main_repo_path": Value::Null,
            },
            "domains": {"memory": {"enabled": true}},
        })
    }

    /// Hand-patches the persisted `policy` of the single control record while
    /// leaving `control_generation` exactly as stored.
    ///
    /// This models a writer that mutates the document behind the store's CAS,
    /// which the store itself never does. It is the only way to build the
    /// same-generation shape the latch has to refuse, and it deliberately
    /// bypasses the owner so the test cannot pass by having the owner renumber.
    fn patch_policy_same_generation(&self, policy: Value) {
        let path = {
            let mut files: Vec<PathBuf> = std::fs::read_dir(self.control_dir())
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .filter(|path| path.extension().and_then(|value| value.to_str()) == Some("json"))
                .collect();
            files.sort();
            assert_eq!(files.len(), 1, "exactly one control record");
            files.pop().unwrap()
        };
        let text = std::fs::read_to_string(&path).unwrap();
        let mut document: Value = serde_json::from_str(&text).unwrap();
        let generation = document["control_generation"].clone();
        document["policy"] = policy;
        assert_eq!(
            document["control_generation"], generation,
            "the hand patch must not touch the generation"
        );
        std::fs::write(&path, serde_json::to_vec(&document).unwrap()).unwrap();
    }

    async fn seed_control(&self, scope: &str, enabled: bool, policy: Option<Value>) {
        self.control()
            .update(
                scope,
                ControlGenerationExpectation::Absent,
                WorkspaceIntelligenceControlPatch {
                    enabled: ControlFieldUpdate::Set(enabled),
                    policy: policy
                        .map(ControlFieldUpdate::Set)
                        .unwrap_or(ControlFieldUpdate::Keep),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
    }

    fn control_bytes(&self) -> Vec<u8> {
        let mut files: Vec<PathBuf> = std::fs::read_dir(self.control_dir())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.extension().and_then(|value| value.to_str()) == Some("json"))
            .collect();
        files.sort();
        assert_eq!(files.len(), 1, "exactly one control record");
        std::fs::read(&files[0]).unwrap()
    }

    /// Bytes of every persisted control record, keyed by file name.
    ///
    /// A fixture that seeds one record per scope needs the whole set: "no pass
    /// rewrote a control record" is then a property of all of them, not of one
    /// hand-picked file.
    fn control_records(&self) -> Vec<(PathBuf, Vec<u8>)> {
        let mut files: Vec<PathBuf> = std::fs::read_dir(self.control_dir())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.extension().and_then(|value| value.to_str()) == Some("json"))
            .collect();
        files.sort();
        files
            .into_iter()
            .map(|path| {
                let bytes = std::fs::read(&path).unwrap();
                (path, bytes)
            })
            .collect()
    }

    fn token(&self, scope: &str) -> Option<String> {
        WorkspaceIntelligenceCognitionStore::new(self.cognition_dir())
            .read(scope)
            .unwrap()
            .and_then(|state| state.incarnation_token)
    }

    /// Overwrites the single persisted control record with the given bytes and
    /// returns them.
    ///
    /// This is the only way a fixture can make the authoritative owner's own read
    /// fail on real storage: the bytes are written in place, so the record still
    /// exists and is still the only `.json` under the control root. Every
    /// intermediate state of a truncated JSON document is a decode error, so an
    /// in-place write can never be mistaken for a missing record. The same helper
    /// restores the saved bytes afterwards.
    fn overwrite_control_record(&self, bytes: &[u8]) -> Vec<u8> {
        let path = {
            let mut files: Vec<PathBuf> = std::fs::read_dir(self.control_dir())
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .filter(|path| path.extension().and_then(|value| value.to_str()) == Some("json"))
                .collect();
            files.sort();
            assert_eq!(files.len(), 1, "exactly one control record");
            files.pop().unwrap()
        };
        std::fs::write(&path, bytes).unwrap();
        bytes.to_vec()
    }

    /// Every `.lock` under the single lease root. Owner tenure is the only thing
    /// this host may create there, so an empty result is the zero-tenure claim.
    /// Fixture-side control and anchor writes hold their own JSON guards and are
    /// deliberately not counted here.
    fn lock_files(&self) -> Vec<PathBuf> {
        fn walk(root: &Path, found: &mut Vec<PathBuf>) {
            let Ok(entries) = std::fs::read_dir(root) else {
                return;
            };
            for entry in entries {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    walk(&path, found);
                } else if path.extension().and_then(|value| value.to_str()) == Some("lock") {
                    found.push(path);
                }
            }
        }
        let mut found = Vec::new();
        walk(&self.lease_dir(), &mut found);
        found.sort();
        found
    }

    /// True when the lease root exists at all.
    fn lease_root_exists(&self) -> bool {
        self.lease_dir().exists()
    }

    fn sqlite_files(&self) -> Vec<PathBuf> {
        let mut files: Vec<PathBuf> = match std::fs::read_dir(self.cognition_dir()) {
            Ok(entries) => entries
                .map(|entry| entry.unwrap().path())
                .filter(|path| path.extension().and_then(|v| v.to_str()) == Some("sqlite"))
                .collect(),
            Err(_) => Vec::new(),
        };
        files.sort();
        files
    }

    /// The control generation currently stored for this scope.
    async fn control_generation(&self, scope: &str) -> u64 {
        self.control()
            .read(scope)
            .await
            .unwrap()
            .expect("the scope has a control record")
            .control_generation
    }

    /// True while some holder still owns the scope's exclusive owner lease.
    ///
    /// `ExclusiveFileLease` keeps an in-process registry next to the OS lock, so
    /// a second acquire answers `InUse` for the same process as well as for
    /// another one. This is therefore the fixture-side proof that a dropped claim
    /// released its tenure, and it writes nothing.
    fn lease_is_held(&self, scope: &str) -> bool {
        let mut hasher = Sha256::new();
        hasher.update(scope.as_bytes());
        let lease_path = self.lease_dir().join(format!("{:x}.lock", hasher.finalize()));
        match openbitfun_services_core::exclusive_file_lease::ExclusiveFileLease::try_acquire(
            &lease_path,
        ) {
            Ok(lease) => {
                drop(lease);
                false
            }
            Err(openbitfun_services_core::exclusive_file_lease::ExclusiveFileLeaseError::InUse) => true,
            Err(error) => panic!("unexpected lease probe error: {error:?}"),
        }
    }

    /// Bytes of every cognition partition, so a refused publish can be shown to
    /// have written nothing into the owner's own database.
    fn sqlite_bytes(&self) -> Vec<(PathBuf, Vec<u8>)> {
        self.sqlite_files()
            .into_iter()
            .map(|path| {
                let bytes = std::fs::read(&path).unwrap();
                (path, bytes)
            })
            .collect()
    }

    fn tree_hash(&self) -> String {
        fn walk(root: &Path, dir: &Path, hasher: &mut Sha256) {
            let mut entries: Vec<_> = match std::fs::read_dir(dir) {
                Ok(entries) => entries.map(|entry| entry.unwrap().path()).collect(),
                Err(_) => return,
            };
            entries.sort();
            for path in entries {
                hasher.update(path.strip_prefix(root).unwrap().to_string_lossy().as_bytes());
                if path.is_dir() {
                    hasher.update(b"dir");
                    walk(root, &path, hasher);
                } else {
                    hasher.update(b"file");
                    if let Ok(bytes) = std::fs::read(&path) {
                        hasher.update(&bytes);
                    }
                }
            }
        }
        let mut hasher = Sha256::new();
        walk(self.dir.path(), self.dir.path(), &mut hasher);
        format!("{:x}", hasher.finalize())
    }
}

/// Writes the persisted workspace registry through the persistence owner.
///
/// Shared by the in-process fixtures and by the cross-process child, so a
/// rewrite from another process goes through exactly the owner path the
/// workspace service uses: the same `workspace_data` key, the same product
/// identity and typed [`WorkspaceInfo`] records. Nothing here hand-writes or
/// hand-parses the registry document.
async fn save_registry(paths: &PathManager, records: Vec<Value>) {
    let mut workspaces = std::collections::HashMap::new();
    let mut ids = Vec::new();
    for record in records {
        let info: WorkspaceInfo = serde_json::from_value(record).unwrap();
        ids.push(info.id.clone());
        workspaces.insert(info.id.clone(), info);
    }
    let data = WorkspacePersistenceData {
        format_version: WORKSPACE_PERSISTENCE_FORMAT_VERSION,
        product_id: product_id().to_owned(),
        workspaces,
        opened_workspace_ids: ids,
        current_workspace_id: None,
        recent_workspaces: Vec::new(),
        recent_assistant_workspaces: Vec::new(),
        primary_assistant_key: None,
        assistant_name_sequence: 0,
        saved_at: chrono::Utc::now(),
    };
    PersistenceService::from_base_dir(paths.user_data_dir())
        .save_json(
            catalog_readonly::WORKSPACE_CATALOG_KEY,
            &data,
            StorageOptions {
                create_backup: false,
                ..Default::default()
            },
        )
        .await
        .unwrap();
}

/// Waits for a cross-process marker file and returns its text.
///
/// A marker is complete only once it has content: the child creates the file and then
/// writes it, and a read that lands between the two sees an empty file. On Windows that
/// window is real, so an empty read keeps waiting under the same deadline instead of
/// returning a text no marker ever carries.
async fn await_marker(path: &Path) -> String {
    let deadline = tokio::time::Instant::now() + DEADLINE;
    loop {
        if let Ok(text) = tokio::fs::read_to_string(path).await {
            if !text.is_empty() {
                return text;
            }
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "marker deadline: {}",
            path.display()
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

fn local_record(fixture: &Fixture, id: &str, name: &str) -> Value {
    local_record_at(fixture.dir.path(), id, name)
}

fn local_record_at(base: &Path, id: &str, name: &str) -> Value {
    let root = base.join(name);
    std::fs::create_dir_all(&root).unwrap();
    json!({
        "id": id,
        "name": id,
        "rootPath": root.to_string_lossy().to_string(),
        "workspaceType": "Other",
        "workspaceKind": "normal",
        "status": "Active",
        "languages": [],
        "openedAt": "2026-01-01T00:00:00Z",
        "lastAccessed": "2026-01-01T00:00:00Z",
        "description": null,
        "tags": [],
        "statistics": null,
        "metadata": {},
    })
}

fn child_record(fixture: &Fixture, id: &str, parent: &str, name: &str) -> Value {
    child_record_at(fixture.dir.path(), id, parent, name)
}

/// The same local record as [`local_record`], with a worktree block that says it
/// is the main workspace of its group and therefore carries no
/// `mainWorkspaceId`.
fn main_record(fixture: &Fixture, id: &str, name: &str) -> Value {
    let root = fixture.dir.path().join(name);
    std::fs::create_dir_all(&root).unwrap();
    let root = root.to_string_lossy().to_string();
    json!({
        "id": id,
        "name": id,
        "rootPath": root,
        "workspaceType": "Other",
        "workspaceKind": "normal",
        "status": "Active",
        "languages": [],
        "openedAt": "2026-01-01T00:00:00Z",
        "lastAccessed": "2026-01-01T00:00:00Z",
        "description": null,
        "tags": [],
        "statistics": null,
        "metadata": {},
        "worktree": {
            "path": root,
            "mainRepoPath": root,
            "isMain": true,
        },
    })
}

fn child_record_at(base: &Path, id: &str, parent: &str, name: &str) -> Value {
    let root = base.join(name);
    std::fs::create_dir_all(&root).unwrap();
    json!({
        "id": id,
        "name": id,
        "rootPath": root.to_string_lossy().to_string(),
        "workspaceType": "Other",
        "workspaceKind": "normal",
        "status": "Active",
        "languages": [],
        "openedAt": "2026-01-01T00:00:00Z",
        "lastAccessed": "2026-01-01T00:00:00Z",
        "description": null,
        "tags": [],
        "statistics": null,
        "metadata": {},
        "worktree": {
            "mainWorkspaceId": parent,
            "path": root.to_string_lossy().to_string(),
            "mainRepoPath": base.join("main-repo").to_string_lossy().to_string(),
            "isMain": false,
        },
    })
}

async fn wait_for_in_flight(host: &WorkspaceIntelligenceHost, expected: usize) {
    let deadline = tokio::time::Instant::now() + DEADLINE;
    while host.in_flight_for_tests().await < expected {
        assert!(tokio::time::Instant::now() < deadline, "in-flight deadline");
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
}

/// Waits until the in-flight pass holds the scope's owner lease.
///
/// A pass that has taken the lease has passed the pre-claim gate and is inside
/// the owner claim, which is the only state in which a drain can genuinely be
/// blocked by owner work. Waiting for the in-flight counter alone would also
/// match a pass that is still reading the catalog and would then refuse the
/// claim outright.
async fn wait_for_owner_lease(fixture: &Fixture) {
    let deadline = tokio::time::Instant::now() + DEADLINE;
    while fixture.lock_files().is_empty() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the pass must reach the owner claim"
        );
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
}
