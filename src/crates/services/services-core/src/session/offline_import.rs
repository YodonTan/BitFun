//! Offline Session bundle writer and validator.
//!
//! The standalone data migrator cannot run the live Session runtime. It still
//! writes metadata and Turn envelopes through the same storage owners so a
//! successful import is immediately readable by Desktop, CLI, and Server.
//!
//! Every Turn this module writes has its user-message provenance key removed: an imported record is
//! another installation's copy, so it is never evidence that this user submitted the text, and no
//! reader may treat it as learning input. Nothing else about a Turn is touched - the text, the ids,
//! the positions and every other metadata key are written as the bundle carries them.
//!
//! Removing a record a bundle carries is not the same as removing one this installation wrote. When
//! a write replaces a Turn that is already stored with the same content, the stored record survives:
//! an import is not evidence that a local attestation never happened, and erasing it would turn a
//! row a reader refuses into a row nothing attested. The boundary never writes a record of its own
//! and never adopts the one a bundle claims.

use super::{
    DialogTurnData, SessionMetadata, SessionMetadataStore, SessionMetadataStoreError,
    SessionStorageLayout, StoredDialogTurnFile, StoredSessionMetadataFile,
    SESSION_STORAGE_SCHEMA_VERSION,
};
use crate::json_store::{JsonFileStore, JsonFileStoreError};
use openbitfun_core_types::user_message_provenance::USER_MESSAGE_PROVENANCE_METADATA_KEY;
use openbitfun_core_types::validate_session_id;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use thiserror::Error;
use tokio::fs;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OfflineSessionBundle {
    pub metadata: SessionMetadata,
    pub turns: Vec<DialogTurnData>,
}

#[derive(Serialize, Deserialize)]
struct BundleRepair {
    schema_version: u32,
    before: OfflineSessionBundle,
    after: OfflineSessionBundle,
}

fn same_record(left: &impl Serialize, right: &impl Serialize) -> bool {
    matches!((serde_json::to_value(left), serde_json::to_value(right)), (Ok(left), Ok(right)) if left == right)
}

/// The stored form of one imported Turn.
///
/// An imported record is never evidence that a human submitted the text: the provenance key is
/// another build's claim about its own installation, so it is removed at this write boundary,
/// whatever schema version or kind it names. Every other metadata key, the text, the ids and the
/// positions are written exactly as the bundle carries them, and a metadata value this function
/// cannot edit - no metadata at all, or a value that is not an object - is left as it came in.
fn imported_turn_record(turn: &DialogTurnData) -> StoredDialogTurnFile {
    let mut turn = turn.clone();
    if let Some(serde_json::Value::Object(metadata)) = turn.user_message.metadata.as_mut() {
        metadata.remove(USER_MESSAGE_PROVENANCE_METADATA_KEY);
    }
    StoredDialogTurnFile::new(turn)
}

/// The equality normal form of one Turn: the turn's own content, without its provenance record.
///
/// The record is never part of "is this the same turn": an incoming bundle's label and the stored
/// record are both claims about who wrote the text, not the text, its ids or its positions. An
/// object that holds nothing but the record is the same as no metadata at all, and a record of any
/// schema version or kind is removed like any other.
fn turn_equivalence_form(turn: &DialogTurnData) -> StoredDialogTurnFile {
    let mut record = imported_turn_record(turn);
    if let Some(serde_json::Value::Object(metadata)) = record.turn.user_message.metadata.as_mut() {
        if metadata.is_empty() {
            record.turn.user_message.metadata = None;
        }
    }
    record
}

/// Whether one bundle Turn and one persisted Turn are the same turn's content.
///
/// Both sides are compared in the equality normal form, so a stored provenance record - this
/// installation's own, or one an older import left behind - never makes an otherwise identical turn
/// look changed, and a storage schema never enters the comparison at all.
fn same_stored_turn(left: &DialogTurnData, right: &DialogTurnData) -> bool {
    same_record(&turn_equivalence_form(left), &turn_equivalence_form(right))
}

/// Whether a prepared bundle still describes the Session exactly as it is stored.
///
/// Session metadata is compared strictly: any edit to it is a change. Turns are compared in the
/// equality normal form, because a persisted turn's provenance record is not part of its content -
/// the import boundary sanitizes the record that the preparing client still carries, and a repair
/// has to stay authorized across exactly that difference. Text, ids, positions and every other
/// metadata key are still compared, so real drift is refused.
fn same_prepared_session(current: &OfflineSessionBundle, prepared: &OfflineSessionBundle) -> bool {
    same_record(&current.metadata, &prepared.metadata)
        && current.turns.len() == prepared.turns.len()
        && prepared.turns.iter().all(|prepared_turn| {
            current
                .turns
                .iter()
                .any(|stored| same_stored_turn(prepared_turn, stored))
        })
}

/// The stored form of one Turn written back over a Turn this installation already stored.
///
/// Unchanged content is written back exactly as the stored turn is, including the provenance
/// record this installation wrote for it: neither a repair nor a new import is a relabelling, and
/// that stored record is the only evidence about the turn. Changed content is a new record, so it
/// goes through the import normal form and carries no provenance at all - an old label must not
/// ride along with new text.
fn repaired_turn_record(
    incoming: &DialogTurnData,
    stored: &DialogTurnData,
) -> StoredDialogTurnFile {
    if same_stored_turn(incoming, stored) {
        return StoredDialogTurnFile::new(stored.clone());
    }
    imported_turn_record(incoming)
}

impl OfflineSessionBundle {
    pub fn validate(&self) -> Result<(), OfflineSessionImportError> {
        validate_bundle_shape(self)
    }
}

#[derive(Debug, Error)]
pub enum OfflineSessionImportError {
    #[error("Session import cancelled")]
    Cancelled,
    #[error(transparent)]
    Metadata(#[from] SessionMetadataStoreError),
    #[error(transparent)]
    Json(#[from] JsonFileStoreError),
    #[error("Invalid Session bundle: {0}")]
    InvalidBundle(String),
}

#[derive(Debug, Clone)]
pub struct OfflineSessionImportStore {
    layout: SessionStorageLayout,
    metadata_store: SessionMetadataStore,
    json_store: JsonFileStore,
}

impl OfflineSessionImportStore {
    pub fn new(sessions_root: impl Into<PathBuf>) -> Self {
        let sessions_root = sessions_root.into();
        Self {
            layout: SessionStorageLayout::new(sessions_root.clone()),
            metadata_store: SessionMetadataStore::new(sessions_root),
            json_store: JsonFileStore,
        }
    }

    /// Writes a bundle into the Sessions root, replacing whatever is already stored under the
    /// same Session id.
    ///
    /// A Turn this installation already stored keeps the provenance record its own writer
    /// attached, as long as the incoming Turn is the same content: the import boundary removes a
    /// record that arrives with a bundle, because that record is another installation's claim
    /// about its own text, but it must not delete the record this installation wrote for the same
    /// turn. A new import is not evidence that a local attestation never happened, and erasing
    /// one would turn a refused row into a row nothing attested.
    ///
    /// Content that changed is a new record and carries no provenance at all, and a turn the
    /// Session never stored carries none either: this boundary never writes a record of its own
    /// and never adopts the one a bundle claims. Every stored Turn this import would replace is
    /// read before the first write, so a refusal leaves the Session exactly as it was.
    pub async fn write_bundle(
        &self,
        bundle: &OfflineSessionBundle,
    ) -> Result<(), OfflineSessionImportError> {
        validate_bundle_shape(bundle)?;
        let mut records = Vec::with_capacity(bundle.turns.len());
        for turn in &bundle.turns {
            let path = self.layout.turn_path(&turn.session_id, turn.turn_index);
            let record = match self.stored_turn_under_import(&path, turn).await? {
                Some(stored) => repaired_turn_record(turn, &stored.turn),
                None => imported_turn_record(turn),
            };
            records.push((path, record));
        }
        self.metadata_store.save_metadata(&bundle.metadata).await?;
        self.layout
            .ensure_turns_dir(&bundle.metadata.session_id)
            .await
            .map_err(|error| {
                OfflineSessionImportError::InvalidBundle(format!(
                    "failed to create Turns directory: {error}"
                ))
            })?;
        for (path, record) in &records {
            self.json_store.write_atomic_strict(path, record).await?;
        }
        Ok(())
    }

    /// The Turn an import would replace, when the Sessions root already stores one.
    ///
    /// A stored turn this build cannot read, or one stored with a schema newer than this build
    /// supports, is refused on its own terms: overwriting it would discard content and a
    /// provenance record this import never read, so the refusal keeps the file as it is.
    async fn stored_turn_under_import(
        &self,
        path: &Path,
        turn: &DialogTurnData,
    ) -> Result<Option<StoredDialogTurnFile>, OfflineSessionImportError> {
        let stored = self
            .json_store
            .read_optional::<StoredDialogTurnFile>(path)
            .await
            .map_err(|error| {
                OfflineSessionImportError::InvalidBundle(format!(
                    "Turn {} is already stored but could not be read ({error}); refusing to \
                     overwrite it during import",
                    turn.turn_index
                ))
            })?;
        if let Some(stored) = &stored {
            if stored.schema_version > SESSION_STORAGE_SCHEMA_VERSION {
                return Err(OfflineSessionImportError::InvalidBundle(format!(
                    "Turn {} was stored with storage schema {}, newer than this build supports \
                     ({}); its content and provenance are retained",
                    turn.turn_index, stored.schema_version, SESSION_STORAGE_SCHEMA_VERSION
                )));
            }
        }
        Ok(stored)
    }

    /// Publishes a complete bundle only after every turn file has been written.
    /// The metadata file is the visibility boundary used by session listing, so
    /// a failed import cannot leave a half-populated session in the catalog.
    pub async fn write_bundle_atomic(
        &self,
        bundle: &OfflineSessionBundle,
    ) -> Result<(), OfflineSessionImportError> {
        self.write_bundle_atomic_cancellable(bundle, || false).await
    }

    /// Cancellation is honored until publication starts. Once published, the
    /// complete Session remains authoritative even if a late cancel arrives.
    pub async fn write_bundle_atomic_cancellable(
        &self,
        bundle: &OfflineSessionBundle,
        is_cancelled: impl Fn() -> bool,
    ) -> Result<(), OfflineSessionImportError> {
        if is_cancelled() {
            return Err(OfflineSessionImportError::Cancelled);
        }
        validate_bundle_shape(bundle)?;
        fs::create_dir_all(self.sessions_root())
            .await
            .map_err(|error| {
                OfflineSessionImportError::InvalidBundle(format!(
                    "failed to create Sessions directory: {error}"
                ))
            })?;

        let session_id = &bundle.metadata.session_id;
        let final_dir = self.layout.session_dir(session_id);
        if fs::try_exists(&final_dir).await.map_err(|error| {
            OfflineSessionImportError::InvalidBundle(format!(
                "failed to inspect existing Session directory: {error}"
            ))
        })? {
            return Err(OfflineSessionImportError::InvalidBundle(format!(
                "Session {session_id} already exists"
            )));
        }

        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or_default();
        let staging_root = self.sessions_root().join(format!(
            ".importing-{session_id}-{nonce}-{}",
            std::process::id()
        ));
        let staging_layout = SessionStorageLayout::new(&staging_root);
        staging_layout
            .ensure_turns_dir(session_id)
            .await
            .map_err(|error| {
                OfflineSessionImportError::InvalidBundle(format!(
                    "failed to create staging Turns directory: {error}"
                ))
            })?;

        let mut published = false;
        let write_result = async {
            for turn in &bundle.turns {
                if is_cancelled() {
                    return Err(OfflineSessionImportError::Cancelled);
                }
                self.json_store
                    .write_atomic_strict(
                        &staging_layout.turn_path(session_id, turn.turn_index),
                        &imported_turn_record(turn),
                    )
                    .await?;
            }

            if is_cancelled() {
                return Err(OfflineSessionImportError::Cancelled);
            }
            fs::rename(staging_layout.session_dir(session_id), &final_dir)
                .await
                .map_err(|error| {
                    OfflineSessionImportError::InvalidBundle(format!(
                        "failed to publish Session directory: {error}"
                    ))
                })?;
            published = true;
            self.metadata_store
                .save_metadata(&bundle.metadata)
                .await
                .map_err(OfflineSessionImportError::Metadata)
        }
        .await;

        if let Err(error) = write_result {
            let _ = fs::remove_dir_all(&staging_root).await;
            // A competing importer may have published the same stable ID.
            // Failure before our rename must never remove its completed data.
            if published {
                let _ = fs::remove_dir_all(&final_dir).await;
            }
            let _ = self.metadata_store.rebuild_index().await;
            return Err(error);
        }

        let _ = fs::remove_dir_all(&staging_root).await;
        Ok(())
    }

    pub async fn load_bundle(
        &self,
        session_id: &str,
    ) -> Result<Option<OfflineSessionBundle>, OfflineSessionImportError> {
        validate_session_id(session_id).map_err(OfflineSessionImportError::InvalidBundle)?;
        let Some(stored_metadata) = self
            .json_store
            .read_optional::<StoredSessionMetadataFile>(&self.layout.metadata_path(session_id))
            .await?
        else {
            return Ok(None);
        };
        if stored_metadata.schema_version > SESSION_STORAGE_SCHEMA_VERSION {
            return Err(OfflineSessionImportError::InvalidBundle(format!(
                "Session metadata schema {} is newer than supported schema {}",
                stored_metadata.schema_version, SESSION_STORAGE_SCHEMA_VERSION
            )));
        }

        let mut turns = Vec::new();
        for (file_index, path) in self
            .layout
            .list_indexed_turn_paths(session_id)
            .await
            .map_err(|error| {
                OfflineSessionImportError::InvalidBundle(format!(
                    "failed to list persisted Turns: {error}"
                ))
            })?
        {
            let stored = self
                .json_store
                .read_optional::<StoredDialogTurnFile>(&path)
                .await?
                .ok_or_else(|| {
                    OfflineSessionImportError::InvalidBundle(format!(
                        "persisted Turn disappeared while reading {}",
                        path.display()
                    ))
                })?;
            if stored.schema_version > SESSION_STORAGE_SCHEMA_VERSION {
                return Err(OfflineSessionImportError::InvalidBundle(format!(
                    "Turn schema {} is newer than supported schema {}",
                    stored.schema_version, SESSION_STORAGE_SCHEMA_VERSION
                )));
            }
            if stored.turn.turn_index != file_index {
                return Err(OfflineSessionImportError::InvalidBundle(format!(
                    "Turn file index {file_index} does not match payload index {}",
                    stored.turn.turn_index
                )));
            }
            turns.push(stored.turn);
        }
        let bundle = OfflineSessionBundle {
            metadata: stored_metadata.metadata,
            turns,
        };
        validate_bundle_shape(&bundle)?;
        Ok(Some(bundle))
    }

    /// Repairs an existing import under the caller's Session writer lock. The
    /// original bundle and complete target are retained before any replacement;
    /// metadata is committed last. A retry resumes without reading the source.
    ///
    /// The prepared `before` bundle has to describe the stored Session. That comparison is made on
    /// the turns' own content ([`same_prepared_session`]): the preparing client's bundle usually
    /// still carries the provenance record the import boundary sanitized, and that record on either
    /// side is not a change of history.
    pub async fn repair_bundle(
        &self,
        before: &OfflineSessionBundle,
        after: &OfflineSessionBundle,
    ) -> Result<(), OfflineSessionImportError> {
        before.validate()?;
        after.validate()?;
        if before.metadata.session_id != after.metadata.session_id
            || before.turns.iter().any(|turn| {
                !after
                    .turns
                    .iter()
                    .any(|next| next.turn_index == turn.turn_index && next.turn_id == turn.turn_id)
            })
        {
            return Err(OfflineSessionImportError::InvalidBundle(
                "A history repair cannot remove or reidentify existing Turns".into(),
            ));
        }
        let id = &before.metadata.session_id;
        let journal = self.layout.session_dir(id).join(".history-repair.json");
        if self
            .json_store
            .read_optional::<BundleRepair>(&journal)
            .await?
            .is_some()
        {
            return Err(OfflineSessionImportError::InvalidBundle(
                "A history repair already exists; resume it before starting another".into(),
            ));
        }
        let current = self.load_bundle(id).await?.ok_or_else(|| {
            OfflineSessionImportError::InvalidBundle("The Session to repair is missing".into())
        })?;
        if !same_prepared_session(&current, before) {
            return Err(OfflineSessionImportError::InvalidBundle(
                "The Session changed before history repair; preserving its current content".into(),
            ));
        }
        self.json_store
            .write_atomic_strict(
                &journal,
                &BundleRepair {
                    schema_version: 1,
                    before: before.clone(),
                    after: after.clone(),
                },
            )
            .await?;
        self.resume_bundle_repair(id).await?;
        Ok(())
    }

    /// Returns false when no repair journal exists. Never overwrite a Turn or
    /// metadata edited since the journal was written, including by older hosts.
    pub async fn resume_bundle_repair(&self, id: &str) -> Result<bool, OfflineSessionImportError> {
        validate_session_id(id).map_err(OfflineSessionImportError::InvalidBundle)?;
        let Some(repair) = self
            .json_store
            .read_optional::<BundleRepair>(
                &self.layout.session_dir(id).join(".history-repair.json"),
            )
            .await?
        else {
            return Ok(false);
        };
        repair.before.validate()?;
        repair.after.validate()?;
        if repair.schema_version != 1
            || repair.before.metadata.session_id != id
            || repair.after.metadata.session_id != id
            || repair.before.turns.iter().any(|turn| {
                !repair
                    .after
                    .turns
                    .iter()
                    .any(|next| next.turn_index == turn.turn_index && next.turn_id == turn.turn_id)
            })
        {
            return Err(OfflineSessionImportError::InvalidBundle(
                "Unsupported or mismatched history repair journal; original content is retained"
                    .into(),
            ));
        }
        let current = self
            .json_store
            .read_optional::<StoredSessionMetadataFile>(&self.layout.metadata_path(id))
            .await?
            .ok_or_else(|| {
                OfflineSessionImportError::InvalidBundle(
                    "The Session being repaired is missing".into(),
                )
            })?;
        if current.schema_version > SESSION_STORAGE_SCHEMA_VERSION
            || (!same_record(&current.metadata, &repair.before.metadata)
                && !same_record(&current.metadata, &repair.after.metadata))
        {
            return Err(OfflineSessionImportError::InvalidBundle(
                "Session metadata changed during history repair; original content is retained"
                    .into(),
            ));
        }
        let paths = self
            .layout
            .list_indexed_turn_paths(id)
            .await
            .map_err(|error| OfflineSessionImportError::InvalidBundle(error.to_string()))?;
        let mut stored_turns = BTreeMap::new();
        for (index, path) in &paths {
            let current = self
                .json_store
                .read_optional::<StoredDialogTurnFile>(path)
                .await?
                .ok_or_else(|| {
                    OfflineSessionImportError::InvalidBundle(
                        "A Turn disappeared during history repair".into(),
                    )
                })?;
            // A storage schema this build does not know is refused on its own terms: it is a fact
            // about the file, not a claim that the Session's content changed.
            if current.schema_version > SESSION_STORAGE_SCHEMA_VERSION {
                return Err(OfflineSessionImportError::InvalidBundle(format!(
                    "Turn {} was stored with storage schema {}, newer than this build supports \
                     ({}); original and current content are retained",
                    index, current.schema_version, SESSION_STORAGE_SCHEMA_VERSION
                )));
            }
            let matches = |bundle: &OfflineSessionBundle| {
                bundle
                    .turns
                    .iter()
                    .any(|turn| turn.turn_index == *index && same_stored_turn(turn, &current.turn))
            };
            if !matches(&repair.before) && !matches(&repair.after) {
                return Err(OfflineSessionImportError::InvalidBundle("Session history changed during repair; original and current content are retained".into()));
            }
            stored_turns.insert(*index, current.turn);
        }
        if repair
            .before
            .turns
            .iter()
            .any(|turn| !paths.iter().any(|(index, _)| *index == turn.turn_index))
        {
            return Err(OfflineSessionImportError::InvalidBundle("An original Turn is missing during history repair; refusing to recreate deleted history".into()));
        }
        for turn in &repair.after.turns {
            let record = match stored_turns.get(&turn.turn_index) {
                Some(stored) => repaired_turn_record(turn, stored),
                // A turn this Session did not store yet is new content: it carries no provenance.
                None => imported_turn_record(turn),
            };
            self.json_store
                .write_atomic_strict(&self.layout.turn_path(id, turn.turn_index), &record)
                .await?;
        }
        self.metadata_store
            .save_metadata(&repair.after.metadata)
            .await?;
        Ok(true)
    }

    pub async fn rebuild_index(&self) -> Result<(), OfflineSessionImportError> {
        self.metadata_store.rebuild_index().await?;
        Ok(())
    }

    pub async fn list_metadata_including_internal(
        &self,
    ) -> Result<Vec<SessionMetadata>, OfflineSessionImportError> {
        Ok(self
            .metadata_store
            .list_metadata_including_internal()
            .await?)
    }

    pub fn sessions_root(&self) -> &Path {
        self.layout.sessions_root()
    }
}

fn validate_bundle_shape(bundle: &OfflineSessionBundle) -> Result<(), OfflineSessionImportError> {
    validate_session_id(&bundle.metadata.session_id)
        .map_err(OfflineSessionImportError::InvalidBundle)?;
    if bundle.metadata.turn_count != bundle.turns.len() {
        return Err(OfflineSessionImportError::InvalidBundle(format!(
            "Session {} declares {} Turns but contains {}",
            bundle.metadata.session_id,
            bundle.metadata.turn_count,
            bundle.turns.len()
        )));
    }
    let mut indices = BTreeSet::new();
    let mut turn_ids = BTreeSet::new();
    for turn in &bundle.turns {
        if turn.session_id != bundle.metadata.session_id {
            return Err(OfflineSessionImportError::InvalidBundle(format!(
                "Turn {} belongs to a different Session",
                turn.turn_id
            )));
        }
        if !indices.insert(turn.turn_index) {
            return Err(OfflineSessionImportError::InvalidBundle(format!(
                "Session {} contains duplicate Turn index {}",
                bundle.metadata.session_id, turn.turn_index
            )));
        }
        if !turn_ids.insert(turn.turn_id.as_str()) {
            return Err(OfflineSessionImportError::InvalidBundle(format!(
                "Session {} contains duplicate Turn id",
                bundle.metadata.session_id
            )));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn legacy_repair_bundles() -> (OfflineSessionBundle, OfflineSessionBundle) {
        let fixture = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../legacy-migration/tests/fixtures/v0.2.19/home/projects/c--fixture-workspace/sessions/session-1");
        let metadata: StoredSessionMetadataFile =
            serde_json::from_slice(&fs::read(fixture.join("metadata.json")).unwrap()).unwrap();
        let turn: StoredDialogTurnFile =
            serde_json::from_slice(&fs::read(fixture.join("turns/turn-0000.json")).unwrap())
                .unwrap();
        let before = OfflineSessionBundle {
            metadata: metadata.metadata,
            turns: vec![turn.turn],
        };
        let mut after = before.clone();
        after.turns[0].user_message.content.push_str(" restored");
        let mut second = after.turns[0].clone();
        second.turn_index = 1;
        second.turn_id = "restored-turn-2".into();
        after.turns.push(second);
        after.metadata.turn_count = 2;
        after.metadata.message_count += 1;
        (before, after)
    }

    #[tokio::test]
    async fn history_repair_retains_the_original_and_resumes_partial_writes() {
        let (before, after) = legacy_repair_bundles();
        let temp = tempfile::tempdir().unwrap();
        let store = OfflineSessionImportStore::new(temp.path());
        store.write_bundle_atomic(&before).await.unwrap();
        let id = &before.metadata.session_id;
        let journal_path = store.layout.session_dir(id).join(".history-repair.json");
        store
            .json_store
            .write_atomic_strict(
                &journal_path,
                &BundleRepair {
                    schema_version: 1,
                    before: before.clone(),
                    after: after.clone(),
                },
            )
            .await
            .unwrap();
        // Simulate interruption after one replacement and one append, before
        // the metadata commit. Recovery needs no original external source.
        for turn in &after.turns {
            store
                .json_store
                .write_atomic_strict(
                    &store.layout.turn_path(id, turn.turn_index),
                    &StoredDialogTurnFile::new(turn.clone()),
                )
                .await
                .unwrap();
        }
        assert!(store.load_bundle(id).await.is_err());
        let restarted = OfflineSessionImportStore::new(temp.path());
        assert!(restarted.resume_bundle_repair(id).await.unwrap());
        assert!(same_record(
            &restarted.load_bundle(id).await.unwrap().unwrap(),
            &after
        ));
        let journal: BundleRepair = restarted
            .json_store
            .read_optional(&journal_path)
            .await
            .unwrap()
            .unwrap();
        assert!(same_record(&journal.before, &before));
        assert!(restarted.resume_bundle_repair(id).await.unwrap());
        assert!(same_record(
            &restarted.load_bundle(id).await.unwrap().unwrap(),
            &after
        ));
    }

    #[tokio::test]
    async fn history_repair_refuses_changes_made_after_preparation() {
        for edit_metadata in [false, true] {
            let (before, after) = legacy_repair_bundles();
            let temp = tempfile::tempdir().unwrap();
            let store = OfflineSessionImportStore::new(temp.path());
            store.write_bundle_atomic(&before).await.unwrap();
            let id = &before.metadata.session_id;
            store
                .json_store
                .write_atomic_strict(
                    &store.layout.session_dir(id).join(".history-repair.json"),
                    &BundleRepair {
                        schema_version: 1,
                        before: before.clone(),
                        after,
                    },
                )
                .await
                .unwrap();
            let mut edited = before.clone();
            if edit_metadata {
                edited.metadata.session_name = "User edit after interruption".into();
            } else {
                edited.turns[0].user_message.content = "User edit after interruption".into();
            }
            store.write_bundle(&edited).await.unwrap();
            assert!(store.resume_bundle_repair(id).await.is_err());
            assert!(same_record(
                &store.load_bundle(id).await.unwrap().unwrap(),
                &edited
            ));
        }
    }

    #[tokio::test]
    async fn failed_publication_never_removes_another_importers_session() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let temp = tempfile::tempdir().unwrap();
        let store = OfflineSessionImportStore::new(temp.path());
        let bundle = OfflineSessionBundle {
            metadata: SessionMetadata::new(
                "same-source".into(),
                "Imported".into(),
                "primary".into(),
                "primary".into(),
            ),
            turns: vec![],
        };
        let final_dir = temp.path().join("same-source");
        let checkpoints = AtomicUsize::new(0);
        let result = store
            .write_bundle_atomic_cancellable(&bundle, || {
                // Another process publishes after the existence check, before our rename.
                if checkpoints.fetch_add(1, Ordering::SeqCst) == 1 {
                    fs::create_dir_all(&final_dir).unwrap();
                    fs::write(final_dir.join("other-process-history"), b"preserve me").unwrap();
                }
                false
            })
            .await;
        assert!(result.is_err());
        assert_eq!(
            fs::read(final_dir.join("other-process-history")).unwrap(),
            b"preserve me"
        );
    }

    #[tokio::test]
    async fn cancelled_atomic_import_cleans_staging_without_publishing_or_removing_existing_data() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let fixture = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(
            "../legacy-migration/tests/fixtures/v0.2.19/home/projects/c--fixture-workspace/sessions/session-1",
        );
        let stored_metadata: StoredSessionMetadataFile =
            serde_json::from_slice(&fs::read(fixture.join("metadata.json")).unwrap()).unwrap();
        let stored_turn: StoredDialogTurnFile =
            serde_json::from_slice(&fs::read(fixture.join("turns/turn-0000.json")).unwrap())
                .unwrap();
        let bundle = OfflineSessionBundle {
            metadata: stored_metadata.metadata,
            turns: vec![stored_turn.turn],
        };
        let temp = tempfile::tempdir().unwrap();
        fs::write(temp.path().join("existing-data"), b"preserved").unwrap();
        let store = OfflineSessionImportStore::new(temp.path());
        let checkpoints = AtomicUsize::new(0);

        let result = store
            .write_bundle_atomic_cancellable(&bundle, || {
                checkpoints.fetch_add(1, Ordering::SeqCst) >= 2
            })
            .await;

        assert!(matches!(result, Err(OfflineSessionImportError::Cancelled)));
        assert_eq!(checkpoints.load(Ordering::SeqCst), 3);
        assert!(store.load_bundle("session-1").await.unwrap().is_none());
        assert_eq!(
            fs::read(temp.path().join("existing-data")).unwrap(),
            b"preserved"
        );
        assert!(!fs::read_dir(temp.path()).unwrap().any(|entry| entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with(".importing-")));
    }

    #[tokio::test]
    async fn owner_writer_round_trips_a_legacy_bundle_in_the_current_format() {
        let fixture = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(
            "../legacy-migration/tests/fixtures/v0.2.19/home/projects/c--fixture-workspace/sessions/session-1",
        );
        let stored_metadata: StoredSessionMetadataFile =
            serde_json::from_slice(&fs::read(fixture.join("metadata.json")).unwrap()).unwrap();
        let stored_turn: StoredDialogTurnFile =
            serde_json::from_slice(&fs::read(fixture.join("turns/turn-0000.json")).unwrap())
                .unwrap();
        let bundle = OfflineSessionBundle {
            metadata: stored_metadata.metadata,
            turns: vec![stored_turn.turn],
        };
        let temp_root = std::env::var_os("OPENBITFUN_TEST_TMPDIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("E:/tmp"));
        fs::create_dir_all(&temp_root).unwrap();
        let temp = tempfile::Builder::new()
            .prefix("openbitfun-offline-session-")
            .tempdir_in(temp_root)
            .unwrap();
        let store = OfflineSessionImportStore::new(temp.path());

        store.write_bundle_atomic(&bundle).await.unwrap();
        let reloaded = store.load_bundle("session-1").await.unwrap().unwrap();
        reloaded.validate().unwrap();
        assert_eq!(reloaded.metadata.session_id, "session-1");
        assert_eq!(reloaded.turns.len(), 1);
        assert_eq!(reloaded.turns[0].turn_id, "turn-1");
        let stored: StoredSessionMetadataFile =
            serde_json::from_slice(&fs::read(temp.path().join("session-1/metadata.json")).unwrap())
                .unwrap();
        assert_eq!(stored.schema_version, SESSION_STORAGE_SCHEMA_VERSION);
    }

    /// The provenance record another build attaches to a message it wrote itself.
    fn owner_written_provenance() -> serde_json::Value {
        use openbitfun_core_types::user_message_provenance::UserMessageSubmissionKind;
        owner_written_provenance_of(UserMessageSubmissionKind::DesktopUi)
    }

    /// The provenance record this installation's own writer attaches for one submission kind.
    fn owner_written_provenance_of(
        kind: openbitfun_core_types::user_message_provenance::UserMessageSubmissionKind,
    ) -> serde_json::Value {
        use openbitfun_core_types::user_message_provenance::{
            UserMessageProvenance, CURRENT_USER_MESSAGE_PROVENANCE_SCHEMA_VERSION,
        };
        UserMessageProvenance {
            schema_version: CURRENT_USER_MESSAGE_PROVENANCE_SCHEMA_VERSION,
            kind,
        }
        .encode()
    }

    fn import_metadata(session_id: &str, turn_count: usize) -> SessionMetadata {
        let mut metadata = SessionMetadata::new(
            session_id.to_owned(),
            "Imported Session".to_owned(),
            "Standard".to_owned(),
            "model".to_owned(),
        );
        metadata.turn_count = turn_count;
        metadata.message_count = turn_count;
        metadata
    }

    fn imported_turn(session_id: &str, index: usize, text: &str) -> DialogTurnData {
        use crate::session::types::{DialogTurnKind, TurnStatus, UserMessageData};

        DialogTurnData {
            published_figures: Default::default(),
            turn_id: format!("{session_id}-turn-{index}"),
            turn_index: index,
            session_id: session_id.to_owned(),
            timestamp: index as u64,
            kind: DialogTurnKind::UserDialog,
            agent_type: Some("coder".to_owned()),
            user_message: UserMessageData {
                id: format!("{session_id}-message-{index}"),
                content: text.to_owned(),
                timestamp: index as u64,
                metadata: None,
            },
            model_rounds: Vec::new(),
            start_time: index as u64,
            end_time: Some(index as u64 + 1),
            duration_ms: Some(1),
            token_usage: None,
            finish_reason: None,
            has_final_response: Some(true),
            error: None,
            error_detail: None,
            recovery: None,
            recovery_epoch: None,
            status: TurnStatus::Completed,
        }
    }

    /// The turn record one import actually persisted.
    async fn persisted_turn(
        store: &OfflineSessionImportStore,
        session_id: &str,
        index: usize,
    ) -> StoredDialogTurnFile {
        store
            .json_store
            .read_optional(&store.layout.turn_path(session_id, index))
            .await
            .expect("the persisted turn reads")
            .expect("the persisted turn exists")
    }

    /// The provenance record one stored turn carries, if any.
    ///
    /// The import write removes the key rather than the object, so a metadata object that held only
    /// the record stays behind as `{}`: what matters is whether a record is there, not the wrapper.
    async fn stored_provenance_record(
        store: &OfflineSessionImportStore,
        session_id: &str,
        index: usize,
    ) -> Option<serde_json::Value> {
        persisted_turn(store, session_id, index)
            .await
            .turn
            .user_message
            .metadata
            .and_then(|metadata| metadata.get(USER_MESSAGE_PROVENANCE_METADATA_KEY).cloned())
    }

    /// The journal one prepared repair leaves behind, written without going through the store.
    async fn write_repair_journal(
        store: &OfflineSessionImportStore,
        session_id: &str,
        before: &OfflineSessionBundle,
        after: &OfflineSessionBundle,
    ) {
        store
            .json_store
            .write_atomic_strict(
                &store.layout.session_dir(session_id).join(".history-repair.json"),
                &BundleRepair {
                    schema_version: 1,
                    before: before.clone(),
                    after: after.clone(),
                },
            )
            .await
            .expect("the journal is written");
    }

    /// Every file of one Session, relative and sorted, so "nothing was written" is one comparison.
    fn session_bytes(
        store: &OfflineSessionImportStore,
        session_id: &str,
    ) -> Vec<(String, Vec<u8>)> {
        fn walk(base: &Path, directory: &Path, found: &mut Vec<(String, Vec<u8>)>) {
            let Ok(entries) = fs::read_dir(directory) else {
                return;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    walk(base, &path, found);
                } else {
                    found.push((
                        path.strip_prefix(base)
                            .unwrap_or(&path)
                            .to_string_lossy()
                            .into_owned(),
                        fs::read(&path).unwrap_or_default(),
                    ));
                }
            }
        }
        let directory = store.layout.session_dir(session_id);
        let mut found = Vec::new();
        walk(&directory, &directory, &mut found);
        found.sort();
        found
    }

    /// A turn carrying the provenance record this installation's own writer attaches.
    fn locally_attested_turn(session_id: &str, index: usize, text: &str) -> DialogTurnData {
        let mut turn = imported_turn(session_id, index, text);
        turn.user_message.metadata = Some(serde_json::json!({
            USER_MESSAGE_PROVENANCE_METADATA_KEY: owner_written_provenance(),
        }));
        turn
    }

    #[tokio::test]
    async fn a_repair_preserves_the_locally_attested_turn() {
        // Blocks the regression where a repair rewrites every turn through the import normal form
        // and so erases the provenance record this installation wrote for an unchanged turn.
        let temp = tempfile::tempdir().unwrap();
        let store = OfflineSessionImportStore::new(temp.path());
        let attested = locally_attested_turn("session-1", 0, "prompt the user typed here");
        let bundle = OfflineSessionBundle {
            metadata: import_metadata("session-1", 1),
            turns: vec![attested.clone()],
        };
        store.write_bundle_atomic(&bundle).await.unwrap();
        // This installation's own writer persists its record over the imported turn.
        store
            .json_store
            .write_atomic_strict(
                &store.layout.turn_path("session-1", 0),
                &StoredDialogTurnFile::new(attested.clone()),
            )
            .await
            .unwrap();

        let mut after = bundle.clone();
        after.turns[0].user_message.metadata = None;
        store
            .repair_bundle(&bundle, &after)
            .await
            .expect("the repair applies");

        let persisted = persisted_turn(&store, "session-1", 0).await;
        assert_eq!(
            persisted
                .turn
                .user_message
                .metadata
                .as_ref()
                .and_then(|metadata| metadata.get(USER_MESSAGE_PROVENANCE_METADATA_KEY)),
            Some(&owner_written_provenance()),
            "a repair never erases the provenance record this installation wrote"
        );
        assert_eq!(
            persisted.turn.user_message.content,
            "prompt the user typed here",
            "the turn's content is unchanged"
        );
    }

    #[tokio::test]
    async fn an_imported_old_label_is_never_resurrected_by_a_repair() {
        // Blocks the regression where a repair writes the incoming bundle's provenance label back
        // into the Session: an imported label is never evidence, before or after a repair.
        let temp = tempfile::tempdir().unwrap();
        let store = OfflineSessionImportStore::new(temp.path());
        let mut turn = imported_turn("session-1", 0, "prompt from an old install");
        turn.user_message.metadata = Some(serde_json::json!({
            USER_MESSAGE_PROVENANCE_METADATA_KEY: {
                "schema_version": 0,
                "kind": "scheduled_job",
            },
        }));
        let labelled = OfflineSessionBundle {
            metadata: import_metadata("session-1", 1),
            turns: vec![turn],
        };
        store.write_bundle_atomic(&labelled).await.unwrap();
        assert!(
            stored_provenance_record(&store, "session-1", 0)
                .await
                .is_none(),
            "the import boundary already removed the old label"
        );

        // The repair is prepared from the stored state - which is the bundle minus the record, its
        // emptied metadata object included - while its incoming turns still carry the old label.
        let mut stripped = labelled.clone();
        stripped.turns[0].user_message.metadata = Some(serde_json::json!({}));
        store
            .repair_bundle(&stripped, &labelled)
            .await
            .expect("the repair applies");

        assert!(
            stored_provenance_record(&store, "session-1", 0)
                .await
                .is_none(),
            "a repair never resurrects an imported provenance label"
        );
    }

    #[tokio::test]
    async fn an_old_stored_turn_schema_resumes() {
        // Blocks the regression where an older stored turn file is refused as if its storage schema
        // were a change of history: the schema is a separate fact from turn equivalence.
        let temp = tempfile::tempdir().unwrap();
        let store = OfflineSessionImportStore::new(temp.path());
        let turn = imported_turn("session-1", 0, "prompt stored by an older build");
        let bundle = OfflineSessionBundle {
            metadata: import_metadata("session-1", 1),
            turns: vec![turn.clone()],
        };
        store.write_bundle_atomic(&bundle).await.unwrap();
        store
            .json_store
            .write_atomic_strict(
                &store.layout.turn_path("session-1", 0),
                &StoredDialogTurnFile {
                    schema_version: SESSION_STORAGE_SCHEMA_VERSION - 1,
                    turn: turn.clone(),
                },
            )
            .await
            .unwrap();

        store
            .repair_bundle(&bundle, &bundle)
            .await
            .expect("an older stored schema resumes");

        let persisted = persisted_turn(&store, "session-1", 0).await;
        assert_eq!(
            persisted.turn.user_message.content,
            "prompt stored by an older build"
        );
        assert_eq!(
            persisted.schema_version, SESSION_STORAGE_SCHEMA_VERSION,
            "the rewritten turn carries the current storage schema"
        );
    }

    #[tokio::test]
    async fn a_newer_stored_turn_schema_is_refused_on_its_own_terms() {
        // Blocks the regression where a turn written by a newer build is reported as a changed
        // Session (and so can never be told apart from real history drift): the storage schema is
        // its own refusal and writes nothing.
        let temp = tempfile::tempdir().unwrap();
        let store = OfflineSessionImportStore::new(temp.path());
        let turn = imported_turn("session-1", 0, "prompt from a newer build");
        let bundle = OfflineSessionBundle {
            metadata: import_metadata("session-1", 1),
            turns: vec![turn.clone()],
        };
        store.write_bundle_atomic(&bundle).await.unwrap();
        store
            .json_store
            .write_atomic_strict(
                &store.layout.turn_path("session-1", 0),
                &StoredDialogTurnFile {
                    schema_version: SESSION_STORAGE_SCHEMA_VERSION + 1,
                    turn: turn.clone(),
                },
            )
            .await
            .unwrap();
        write_repair_journal(&store, "session-1", &bundle, &bundle).await;
        let before = session_bytes(&store, "session-1");

        let error = store
            .resume_bundle_repair("session-1")
            .await
            .expect_err("a newer stored schema is refused");
        let message = error.to_string();
        assert!(
            message.contains("storage schema"),
            "the schema fact is reported on its own: {message}"
        );
        assert!(
            !message.contains("history changed"),
            "a schema refusal is not a history change: {message}"
        );
        assert_eq!(
            session_bytes(&store, "session-1"),
            before,
            "a refused resume writes nothing"
        );
    }

    #[tokio::test]
    async fn a_first_repair_accepts_a_labelled_source_against_a_sanitized_session() {
        // Blocks the regression where the first repair of an imported Session is refused because
        // the preparing client's bundle still carries the provenance record that the import already
        // removed: authorization compares turn content, so the record on either side is ignored.
        let temp = tempfile::tempdir().unwrap();
        let store = OfflineSessionImportStore::new(temp.path());
        let mut turn = imported_turn("session-1", 0, "prompt imported with a label");
        turn.user_message.metadata = Some(serde_json::json!({
            USER_MESSAGE_PROVENANCE_METADATA_KEY: {
                "schema_version": 1,
                "kind": "desktop_ui",
            },
        }));
        let labelled = OfflineSessionBundle {
            metadata: import_metadata("session-1", 1),
            turns: vec![turn],
        };
        store.write_bundle_atomic(&labelled).await.unwrap();
        assert!(
            stored_provenance_record(&store, "session-1", 0)
                .await
                .is_none(),
            "the import boundary sanitizes the record the client prepared"
        );

        // The repair is prepared from the labelled source and appends one new turn.
        let mut after = labelled.clone();
        let appended = imported_turn("session-1", 1, "prompt appended by the repair");
        after.turns.push(appended);
        after.metadata.turn_count = 2;
        after.metadata.message_count = 2;
        store
            .repair_bundle(&labelled, &after)
            .await
            .expect("the first repair of a sanitized Session is authorized");

        assert!(
            stored_provenance_record(&store, "session-1", 0)
                .await
                .is_none(),
            "the repair never resurrects the prepared label"
        );
        let first = persisted_turn(&store, "session-1", 0).await;
        assert_eq!(
            first.turn.user_message.content, "prompt imported with a label",
            "the existing turn keeps its content"
        );
        let appended_turn = persisted_turn(&store, "session-1", 1).await;
        assert_eq!(
            appended_turn.turn.user_message.content, "prompt appended by the repair",
            "the appended turn is written"
        );
        assert_eq!(
            appended_turn.turn.turn_id, "session-1-turn-1",
            "the appended turn keeps its identity"
        );
        let reloaded = store.load_bundle("session-1").await.unwrap().unwrap();
        assert_eq!(reloaded.turns.len(), 2, "both turns are readable");
        assert_eq!(reloaded.metadata.turn_count, 2, "the repair committed its metadata");

        // Authorization still refuses real content drift: a stored turn that matches neither side
        // of the prepared repair is not a sanitized label, it is a changed Session.
        let mut drift_turn = imported_turn("session-2", 0, "prompt prepared for repair");
        drift_turn.user_message.metadata = Some(serde_json::json!({
            USER_MESSAGE_PROVENANCE_METADATA_KEY: {
                "schema_version": 1,
                "kind": "desktop_ui",
            },
        }));
        let drift_before = OfflineSessionBundle {
            metadata: import_metadata("session-2", 1),
            turns: vec![drift_turn],
        };
        store.write_bundle_atomic(&drift_before).await.unwrap();
        let mut drift_after = drift_before.clone();
        drift_after.turns[0].user_message.content = "prompt rewritten by the repair".into();
        let mut edited = imported_turn("session-2", 0, "prompt edited after preparation");
        edited.user_message.metadata = Some(serde_json::json!({}));
        store
            .json_store
            .write_atomic_strict(
                &store.layout.turn_path("session-2", 0),
                &StoredDialogTurnFile::new(edited),
            )
            .await
            .unwrap();

        let drift_error = store
            .repair_bundle(&drift_before, &drift_after)
            .await
            .expect_err("a changed Session is refused");
        assert!(
            drift_error
                .to_string()
                .contains("The Session changed before history repair"),
            "content drift is still refused by the authorization check: {drift_error}"
        );
    }

    #[tokio::test]
    async fn an_old_stored_schema_is_validated_before_turn_equivalence() {
        // The storage schema is an independent validation, not a by-product of turn equivalence: an
        // older stored schema is accepted on its own terms and resumes, while a schema newer than
        // this build refuses with the schema-specific refusal even though the turn content still
        // matches both sides of the prepared repair, so the schema answer is produced before any
        // equivalence answer would be.
        let turn = imported_turn("session-a", 0, "prompt with an old but known schema");
        let bundle = OfflineSessionBundle {
            metadata: import_metadata("session-a", 1),
            turns: vec![turn.clone()],
        };
        let older = tempfile::tempdir().unwrap();
        let older_store = OfflineSessionImportStore::new(older.path());
        older_store.write_bundle_atomic(&bundle).await.unwrap();
        older_store
            .json_store
            .write_atomic_strict(
                &older_store.layout.turn_path("session-a", 0),
                &StoredDialogTurnFile {
                    schema_version: SESSION_STORAGE_SCHEMA_VERSION - 1,
                    turn: turn.clone(),
                },
            )
            .await
            .unwrap();
        write_repair_journal(&older_store, "session-a", &bundle, &bundle).await;
        assert!(
            older_store
                .resume_bundle_repair("session-a")
                .await
                .expect("an older stored schema resumes"),
            "the prepared repair of an older stored turn is applied"
        );
        let resumed = persisted_turn(&older_store, "session-a", 0).await;
        assert_eq!(
            resumed.turn.user_message.content,
            "prompt with an old but known schema",
            "the older turn's content survives the repair"
        );
        assert_eq!(
            resumed.schema_version, SESSION_STORAGE_SCHEMA_VERSION,
            "the rewritten turn carries the current storage schema"
        );

        let turn = imported_turn("session-b", 0, "prompt with a future schema");
        let bundle = OfflineSessionBundle {
            metadata: import_metadata("session-b", 1),
            turns: vec![turn.clone()],
        };
        let newer = tempfile::tempdir().unwrap();
        let newer_store = OfflineSessionImportStore::new(newer.path());
        newer_store.write_bundle_atomic(&bundle).await.unwrap();
        newer_store
            .json_store
            .write_atomic_strict(
                &newer_store.layout.turn_path("session-b", 0),
                &StoredDialogTurnFile {
                    schema_version: SESSION_STORAGE_SCHEMA_VERSION + 1,
                    turn: turn.clone(),
                },
            )
            .await
            .unwrap();
        write_repair_journal(&newer_store, "session-b", &bundle, &bundle).await;
        let before = session_bytes(&newer_store, "session-b");

        let error = newer_store
            .resume_bundle_repair("session-b")
            .await
            .expect_err("a newer stored schema is refused");
        let message = error.to_string();
        assert!(
            message.contains("storage schema"),
            "the schema refusal answers first, on its own terms: {message}"
        );
        assert!(
            !message.contains("history changed"),
            "an equal-content turn is never reported as changed history: {message}"
        );
        assert_eq!(
            session_bytes(&newer_store, "session-b"),
            before,
            "the schema refusal writes nothing"
        );
    }

    #[tokio::test]
    async fn a_changed_turn_does_not_inherit_the_stored_provenance() {
        // Blocks the regression where a rewritten turn keeps the stored record: changed text is a
        // new record, so the old label must not ride along with it.
        let temp = tempfile::tempdir().unwrap();
        let store = OfflineSessionImportStore::new(temp.path());
        let attested = locally_attested_turn("session-1", 0, "prompt the user typed here");
        let bundle = OfflineSessionBundle {
            metadata: import_metadata("session-1", 1),
            turns: vec![attested.clone()],
        };
        store.write_bundle_atomic(&bundle).await.unwrap();
        store
            .json_store
            .write_atomic_strict(
                &store.layout.turn_path("session-1", 0),
                &StoredDialogTurnFile::new(attested.clone()),
            )
            .await
            .unwrap();

        let mut after = bundle.clone();
        after.turns[0].user_message.content = "prompt the user typed here, corrected".into();
        after.turns[0].user_message.metadata = None;
        store
            .repair_bundle(&bundle, &after)
            .await
            .expect("the repair applies");

        let persisted = persisted_turn(&store, "session-1", 0).await;
        assert_eq!(
            persisted.turn.user_message.content,
            "prompt the user typed here, corrected",
            "the changed text is written"
        );
        assert!(
            persisted.turn.user_message.metadata.is_none(),
            "a changed turn carries no provenance record"
        );
    }

    #[tokio::test]
    async fn an_imported_turn_loses_the_owner_written_provenance() {
        // Blocks the regression where a bundle's own source attestation survives the import and
        // makes another installation's text look like a submission this user made: an imported
        // record is never evidence, so the provenance key must not reach the persisted turn.
        let temp = tempfile::tempdir().unwrap();
        let store = OfflineSessionImportStore::new(temp.path());
        let mut turn = imported_turn("session-1", 0, "prompt from another machine");
        turn.user_message.metadata = Some(serde_json::json!({
            "customKey": { "nested": [1, 2, 3] },
            USER_MESSAGE_PROVENANCE_METADATA_KEY: owner_written_provenance(),
            "anotherKey": "kept",
        }));
        let bundle = OfflineSessionBundle {
            metadata: import_metadata("session-1", 1),
            turns: vec![turn],
        };
        store.write_bundle_atomic(&bundle).await.unwrap();

        let persisted = persisted_turn(&store, "session-1", 0).await;
        let metadata = persisted
            .turn
            .user_message
            .metadata
            .as_ref()
            .expect("the remaining keys keep the metadata object");
        assert!(
            metadata.get(USER_MESSAGE_PROVENANCE_METADATA_KEY).is_none(),
            "an imported record never keeps the source another build attached"
        );
        assert_eq!(
            metadata.get("customKey"),
            Some(&serde_json::json!({ "nested": [1, 2, 3] })),
            "every other metadata key survives verbatim"
        );
        assert_eq!(
            metadata.get("anotherKey"),
            Some(&serde_json::json!("kept")),
            "the strip removes exactly one key"
        );
    }

    #[tokio::test]
    async fn an_imported_turn_without_provenance_is_unchanged() {
        // Blocks the regression where the strip normalizes a record it has nothing to strip: a turn
        // without metadata is written exactly as it came in, never wrapped into an empty object.
        let temp = tempfile::tempdir().unwrap();
        let store = OfflineSessionImportStore::new(temp.path());
        let turn = imported_turn("session-1", 0, "prompt without metadata");
        let bundle = OfflineSessionBundle {
            metadata: import_metadata("session-1", 1),
            turns: vec![turn],
        };
        store.write_bundle_atomic(&bundle).await.unwrap();

        let persisted = persisted_turn(&store, "session-1", 0).await;
        assert!(
            persisted.turn.user_message.metadata.is_none(),
            "an absent metadata value stays absent"
        );
        assert!(
            same_record(&persisted, &StoredDialogTurnFile::new(bundle.turns[0].clone())),
            "the persisted record is the bundle's record, unchanged"
        );
    }

    #[tokio::test]
    async fn a_non_object_metadata_value_is_preserved() {
        // Blocks the regression where the strip normalizes or drops a caller value it cannot edit:
        // a metadata value that is not an object is written exactly as the bundle carries it.
        for value in [
            serde_json::json!("provenance is a string"),
            serde_json::json!([USER_MESSAGE_PROVENANCE_METADATA_KEY]),
        ] {
            let temp = tempfile::tempdir().unwrap();
            let store = OfflineSessionImportStore::new(temp.path());
            let mut turn = imported_turn("session-1", 0, "prompt with an odd metadata value");
            turn.user_message.metadata = Some(value.clone());
            let bundle = OfflineSessionBundle {
                metadata: import_metadata("session-1", 1),
                turns: vec![turn],
            };
            store.write_bundle_atomic(&bundle).await.unwrap();

            let persisted = persisted_turn(&store, "session-1", 0).await;
            assert_eq!(
                persisted.turn.user_message.metadata,
                Some(value),
                "a value the strip cannot edit is preserved byte for byte"
            );
        }
    }

    #[tokio::test]
    async fn the_import_path_still_writes_every_turn() {
        // Blocks the regression where the strip reaches past metadata: the import still writes
        // every turn of the bundle, with its ids, its positions and its text, in bundle order.
        let temp = tempfile::tempdir().unwrap();
        let store = OfflineSessionImportStore::new(temp.path());
        let turns: Vec<DialogTurnData> = (0..3)
            .map(|index| {
                let mut turn = imported_turn("session-1", index, &format!("prompt {index}"));
                turn.user_message.metadata = Some(serde_json::json!({
                    USER_MESSAGE_PROVENANCE_METADATA_KEY: owner_written_provenance(),
                }));
                turn
            })
            .collect();
        let ids: Vec<String> = turns.iter().map(|turn| turn.turn_id.clone()).collect();
        let texts: Vec<String> = turns
            .iter()
            .map(|turn| turn.user_message.content.clone())
            .collect();
        let bundle = OfflineSessionBundle {
            metadata: import_metadata("session-1", turns.len()),
            turns,
        };
        store.write_bundle_atomic(&bundle).await.unwrap();

        let loaded = store
            .load_bundle("session-1")
            .await
            .unwrap()
            .expect("the imported Session is readable");
        assert_eq!(loaded.turns.len(), 3, "every turn of the bundle is written");
        assert_eq!(
            loaded
                .turns
                .iter()
                .map(|turn| turn.turn_index)
                .collect::<Vec<_>>(),
            vec![0, 1, 2],
            "the positions are unchanged"
        );
        assert_eq!(
            loaded
                .turns
                .iter()
                .map(|turn| turn.turn_id.clone())
                .collect::<Vec<_>>(),
            ids,
            "the ids are unchanged"
        );
        assert_eq!(
            loaded
                .turns
                .iter()
                .map(|turn| turn.user_message.content.clone())
                .collect::<Vec<_>>(),
            texts,
            "the text is unchanged"
        );
    }

    /// The four submission kinds the rules reader refuses by name.
    ///
    /// Classifying them belongs to that reader, not to this storage boundary. What this boundary
    /// owns is that a record this installation already wrote survives a new import of the same
    /// turn, so a row that reader refuses can never be laundered into a row nothing attested by
    /// being imported again without its record.
    fn denied_submission_kinds(
    ) -> [openbitfun_core_types::user_message_provenance::UserMessageSubmissionKind; 4] {
        use openbitfun_core_types::user_message_provenance::UserMessageSubmissionKind;
        [
            UserMessageSubmissionKind::ScheduledJob,
            UserMessageSubmissionKind::Bot,
            UserMessageSubmissionKind::AgentSession,
            UserMessageSubmissionKind::SdkHost,
        ]
    }

    /// A turn carrying the record this installation's own writer attached for `kind`.
    fn locally_written_turn(
        session_id: &str,
        index: usize,
        text: &str,
        kind: openbitfun_core_types::user_message_provenance::UserMessageSubmissionKind,
    ) -> DialogTurnData {
        let mut turn = imported_turn(session_id, index, text);
        turn.user_message.metadata = Some(serde_json::json!({
            USER_MESSAGE_PROVENANCE_METADATA_KEY: owner_written_provenance_of(kind),
        }));
        turn
    }

    /// Writes one Turn file exactly as given, without going through the import boundary.
    async fn persist_turn_file(
        store: &OfflineSessionImportStore,
        session_id: &str,
        index: usize,
        file: &StoredDialogTurnFile,
    ) {
        store
            .json_store
            .write_atomic_strict(&store.layout.turn_path(session_id, index), file)
            .await
            .expect("the turn file is written");
    }

    /// One published Session whose one Turn is stored as this installation's writer left it.
    async fn store_locally_written_turn(
        store: &OfflineSessionImportStore,
        session_id: &str,
        turn: &DialogTurnData,
    ) {
        let bundle = OfflineSessionBundle {
            metadata: import_metadata(session_id, 1),
            turns: vec![turn.clone()],
        };
        store
            .write_bundle_atomic(&bundle)
            .await
            .expect("the session is published");
        persist_turn_file(
            store,
            session_id,
            turn.turn_index,
            &StoredDialogTurnFile::new(turn.clone()),
        )
        .await;
    }

    #[tokio::test]
    async fn a_new_import_preserves_the_record_this_installation_wrote_for_an_unchanged_turn() {
        // Blocks the regression where importing over a stored Session deletes the provenance
        // record this installation's own writer attached: a row the reader refuses would then
        // read as a row nothing attested, so the import would have laundered it.
        use openbitfun_core_types::user_message_provenance::UserMessageSubmissionKind;
        let kinds = denied_submission_kinds()
            .into_iter()
            .chain(std::iter::once(UserMessageSubmissionKind::DesktopUi));
        for kind in kinds {
            let temp = tempfile::tempdir().unwrap();
            let store = OfflineSessionImportStore::new(temp.path());
            let stored = locally_written_turn("session-1", 0, "prompt this installation stored", kind);
            store_locally_written_turn(&store, "session-1", &stored).await;

            // The new import carries the same turn and no record of its own.
            let mut incoming_turn = imported_turn("session-1", 0, "prompt this installation stored");
            incoming_turn.user_message.metadata = None;
            let incoming = OfflineSessionBundle {
                metadata: import_metadata("session-1", 1),
                turns: vec![incoming_turn],
            };
            store
                .write_bundle(&incoming)
                .await
                .expect("the import applies");

            assert_eq!(
                stored_provenance_record(&store, "session-1", 0).await,
                Some(owner_written_provenance_of(kind)),
                "a new import keeps the record this installation wrote for {kind:?}"
            );
            assert_eq!(
                persisted_turn(&store, "session-1", 0).await.turn.user_message.content,
                "prompt this installation stored",
                "the turn's content is unchanged"
            );
        }
    }

    #[tokio::test]
    async fn a_new_import_never_writes_a_record_its_own_bundle_carries() {
        // Blocks the regression where a bundle's self-report becomes this installation's evidence:
        // an imported record is another build's claim about its own text, never an attestation
        // here, and history that carried no record keeps carrying none.
        use openbitfun_core_types::user_message_provenance::UserMessageSubmissionKind;
        let kinds = denied_submission_kinds()
            .into_iter()
            .chain(std::iter::once(UserMessageSubmissionKind::DesktopUi));
        for claimed in kinds {
            let temp = tempfile::tempdir().unwrap();
            let store = OfflineSessionImportStore::new(temp.path());
            let stored = imported_turn("session-1", 0, "prompt stored without a record");
            store_locally_written_turn(&store, "session-1", &stored).await;
            assert!(
                stored_provenance_record(&store, "session-1", 0).await.is_none(),
                "the premise: the stored history carries no record"
            );

            let mut incoming_turn = stored.clone();
            incoming_turn.user_message.metadata = Some(serde_json::json!({
                USER_MESSAGE_PROVENANCE_METADATA_KEY: owner_written_provenance_of(claimed),
            }));
            let incoming = OfflineSessionBundle {
                metadata: import_metadata("session-1", 1),
                turns: vec![incoming_turn],
            };
            store
                .write_bundle(&incoming)
                .await
                .expect("the import applies");

            assert!(
                stored_provenance_record(&store, "session-1", 0).await.is_none(),
                "a claimed {claimed:?} record is never written back into the Session"
            );
        }
    }

    #[tokio::test]
    async fn a_new_import_never_attests_a_turn_the_session_did_not_store() {
        // Blocks the regression where a turn this Session never stored is imported with the
        // record its bundle claims: nothing about a new row is evidence of a human submission.
        use openbitfun_core_types::user_message_provenance::UserMessageSubmissionKind;
        let temp = tempfile::tempdir().unwrap();
        let store = OfflineSessionImportStore::new(temp.path());
        let stored = imported_turn("session-1", 0, "prompt stored without a record");
        store_locally_written_turn(&store, "session-1", &stored).await;

        let mut appended = locally_written_turn(
            "session-1",
            1,
            "prompt appended by the import",
            UserMessageSubmissionKind::DesktopUi,
        );
        appended.turn_id = "session-1-turn-1".into();
        let incoming = OfflineSessionBundle {
            metadata: import_metadata("session-1", 2),
            turns: vec![stored.clone(), appended],
        };
        store
            .write_bundle(&incoming)
            .await
            .expect("the import applies");

        assert!(
            stored_provenance_record(&store, "session-1", 1).await.is_none(),
            "a turn the Session never stored carries no provenance after the import"
        );
        assert_eq!(
            persisted_turn(&store, "session-1", 1).await.turn.user_message.content,
            "prompt appended by the import",
            "the appended turn is written"
        );
    }

    #[tokio::test]
    async fn a_new_import_does_not_attach_the_stored_record_to_changed_content() {
        // Blocks the regression where the stored record rides along with text it never described:
        // changed content is a new record, so the old label must not follow it.
        use openbitfun_core_types::user_message_provenance::UserMessageSubmissionKind;
        let temp = tempfile::tempdir().unwrap();
        let store = OfflineSessionImportStore::new(temp.path());
        let stored = locally_written_turn(
            "session-1",
            0,
            "prompt this installation stored",
            UserMessageSubmissionKind::ScheduledJob,
        );
        store_locally_written_turn(&store, "session-1", &stored).await;

        let mut incoming_turn = imported_turn("session-1", 0, "prompt rewritten by the import");
        incoming_turn.user_message.metadata = None;
        let incoming = OfflineSessionBundle {
            metadata: import_metadata("session-1", 1),
            turns: vec![incoming_turn],
        };
        store
            .write_bundle(&incoming)
            .await
            .expect("the import applies");

        assert_eq!(
            persisted_turn(&store, "session-1", 0).await.turn.user_message.content,
            "prompt rewritten by the import",
            "the changed text is written"
        );
        assert!(
            stored_provenance_record(&store, "session-1", 0).await.is_none(),
            "a changed turn carries no provenance record"
        );
    }

    #[tokio::test]
    async fn a_new_import_over_an_older_stored_schema_keeps_the_stored_record() {
        // Blocks the regression where an older stored turn file is treated as unattested history:
        // its storage schema is a separate fact from the record this installation wrote for it.
        use openbitfun_core_types::user_message_provenance::UserMessageSubmissionKind;
        let temp = tempfile::tempdir().unwrap();
        let store = OfflineSessionImportStore::new(temp.path());
        let stored = locally_written_turn(
            "session-1",
            0,
            "prompt stored by an older build",
            UserMessageSubmissionKind::ScheduledJob,
        );
        store_locally_written_turn(&store, "session-1", &stored).await;
        persist_turn_file(
            &store,
            "session-1",
            0,
            &StoredDialogTurnFile {
                schema_version: SESSION_STORAGE_SCHEMA_VERSION - 1,
                turn: stored.clone(),
            },
        )
        .await;

        let mut incoming_turn = imported_turn("session-1", 0, "prompt stored by an older build");
        incoming_turn.user_message.metadata = None;
        let incoming = OfflineSessionBundle {
            metadata: import_metadata("session-1", 1),
            turns: vec![incoming_turn],
        };
        store
            .write_bundle(&incoming)
            .await
            .expect("an older stored schema is imported over");

        assert_eq!(
            stored_provenance_record(&store, "session-1", 0).await,
            Some(owner_written_provenance_of(
                UserMessageSubmissionKind::ScheduledJob
            )),
            "the record an older build stored survives the import"
        );
        assert_eq!(
            persisted_turn(&store, "session-1", 0).await.schema_version,
            SESSION_STORAGE_SCHEMA_VERSION,
            "the rewritten turn carries the current storage schema"
        );
    }

    #[tokio::test]
    async fn a_new_import_refuses_a_turn_stored_with_a_newer_schema() {
        // Blocks the regression where an import overwrites a turn this build cannot understand,
        // discarding content and a provenance record it never read: the schema is its own refusal
        // and the refusal writes nothing.
        use openbitfun_core_types::user_message_provenance::UserMessageSubmissionKind;
        let temp = tempfile::tempdir().unwrap();
        let store = OfflineSessionImportStore::new(temp.path());
        let stored = locally_written_turn(
            "session-1",
            0,
            "prompt stored by a newer build",
            UserMessageSubmissionKind::ScheduledJob,
        );
        store_locally_written_turn(&store, "session-1", &stored).await;
        persist_turn_file(
            &store,
            "session-1",
            0,
            &StoredDialogTurnFile {
                schema_version: SESSION_STORAGE_SCHEMA_VERSION + 1,
                turn: stored.clone(),
            },
        )
        .await;
        let before = session_bytes(&store, "session-1");

        let mut incoming_turn = imported_turn("session-1", 0, "prompt stored by a newer build");
        incoming_turn.user_message.metadata = None;
        let incoming = OfflineSessionBundle {
            metadata: import_metadata("session-1", 1),
            turns: vec![incoming_turn],
        };
        let error = store
            .write_bundle(&incoming)
            .await
            .expect_err("a newer stored schema is refused");
        assert!(
            error.to_string().contains("storage schema"),
            "the schema fact is reported on its own: {error}"
        );
        assert_eq!(
            session_bytes(&store, "session-1"),
            before,
            "a refused import writes nothing"
        );
        assert_eq!(
            stored_provenance_record(&store, "session-1", 0).await,
            Some(owner_written_provenance_of(
                UserMessageSubmissionKind::ScheduledJob
            )),
            "the record of the refused turn is retained"
        );
    }

    #[tokio::test]
    async fn an_atomic_import_never_overwrites_a_session_that_already_exists() {
        // Blocks the regression where the publication path replaces a stored Session instead of
        // refusing it: an atomic import is a new Session, so it can never erase a stored record.
        use openbitfun_core_types::user_message_provenance::UserMessageSubmissionKind;
        let temp = tempfile::tempdir().unwrap();
        let store = OfflineSessionImportStore::new(temp.path());
        let stored = locally_written_turn(
            "session-1",
            0,
            "prompt this installation stored",
            UserMessageSubmissionKind::Bot,
        );
        store_locally_written_turn(&store, "session-1", &stored).await;

        let incoming = OfflineSessionBundle {
            metadata: import_metadata("session-1", 1),
            turns: vec![imported_turn("session-1", 0, "prompt from another machine")],
        };
        let error = store
            .write_bundle_atomic(&incoming)
            .await
            .expect_err("an existing Session is never replaced");
        assert!(
            error.to_string().contains("already exists"),
            "the refusal names the existing Session: {error}"
        );
        assert_eq!(
            stored_provenance_record(&store, "session-1", 0).await,
            Some(owner_written_provenance_of(UserMessageSubmissionKind::Bot)),
            "the stored record survives the refused import"
        );
        assert_eq!(
            persisted_turn(&store, "session-1", 0).await.turn.user_message.content,
            "prompt this installation stored",
            "the stored content survives the refused import"
        );
    }
}
