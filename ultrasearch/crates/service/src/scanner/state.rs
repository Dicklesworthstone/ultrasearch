//! Durable intent and checkpoints for the single journal ingestion lane.
//!
//! A checkpoint never describes queued work: it describes both committed indices.
//! In v5, an eligible metadata document without a content document is durable
//! enrichment debt. Filename coverage does not depend on optional extraction.
//! The pending batch is written first and replayed after a crash. Replacements and
//! deletions are idempotent, so a crash between the two index commits is safe.

use anyhow::{Context, Result, bail, ensure};
use core_types::{DocKey, FileMeta, VolumeId, config::AppConfig};
use ntfs_watcher::{FileEvent, JournalCursor, VolumeInfo};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use uuid::Uuid;

use crate::dispatcher::job_dispatch::{IndexBatch, JobOperation, JobSpec};
use crate::scheduler_runtime::content_job_from_meta;

pub(super) const BATCH_LIMIT: usize = 1024;
pub(super) const MAX_DEFERRED_FILES: usize = 1024;
const STATE_VERSION: u32 = 5;
const MAX_STATE_BYTES: u64 = 32 * 1024 * 1024;
const MAX_RETRY_DELAY_SECS: i64 = 300;

/// Admission failed before any index mutation. Older obligations can still run
/// to release capacity even when this volume has unread journal records.
#[derive(Debug)]
pub(super) struct DeferredCapacity;

impl std::fmt::Display for DeferredCapacity {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("deferred extraction capacity is reserved; retry existing files before admitting new work")
    }
}

impl std::error::Error for DeferredCapacity {}

/// Policy represented by a volume's materialized content index. Missing policy
/// in an older checkpoint requires reconciliation instead of assuming coverage.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(super) struct ContentPolicy {
    pub enabled: bool,
    pub max_bytes_per_file: u64,
    pub max_chars_per_file: u64,
}

impl ContentPolicy {
    pub fn for_volume(volume: &VolumeInfo, cfg: &AppConfig) -> Self {
        let automatic = cfg.volumes.is_empty() && cfg.content_index_volumes.is_empty();
        let enabled = automatic
            || volume.drive_letters.iter().any(|letter| {
                cfg.content_index_volumes
                    .iter()
                    .any(|mount| mount.eq_ignore_ascii_case(&format!("{letter}:\\")))
            });
        Self {
            enabled,
            max_bytes_per_file: cfg.extract.max_bytes_per_file,
            max_chars_per_file: cfg.extract.max_chars_per_file,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct VolumeCheckpoint {
    pub guid: String,
    pub id: VolumeId,
    pub cursor: Option<JournalCursor>,
    pub needs_scan: bool,
    pub catching_up: bool,
    #[serde(default)]
    pub content_policy: Option<ContentPolicy>,
    #[serde(default)]
    pub directory_repair: Option<DirectoryRepairCheckpoint>,
    /// A newly discovered subtree may move during its filtered MFT scan. Keep
    /// its identity until journal catch-up so a later rename repeats discovery
    /// even after the directory's own metadata has been committed.
    #[serde(default)]
    pub unsettled_directories: Vec<DocKey>,
}

/// Original path anchors outlive individual descendant commits. A restart
/// replays the same journal range against a fresh index snapshot, including
/// paths whose directory document has already been replaced.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(super) struct DirectoryRepairCheckpoint {
    pub from: JournalCursor,
    pub through: JournalCursor,
    pub paths: Vec<String>,
    pub discover_paths: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(super) enum MetadataChange {
    Upsert(FileMeta),
    Delete(DocKey),
}

impl MetadataChange {
    pub fn key(&self) -> DocKey {
        match self {
            Self::Upsert(meta) => meta.key,
            Self::Delete(key) => *key,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct PendingBatch {
    pub volume: VolumeId,
    pub worker: IndexBatch,
    pub metadata: Vec<MetadataChange>,
    pub next_cursor: Option<JournalCursor>,
    /// Retry attempts never consume a later journal position. A subsequent
    /// journal mutation supersedes the older per-file obligation.
    #[serde(default)]
    pub retry: bool,
    /// Extraction may be replaced by a durable metadata-only transaction when
    /// admission closes. This is not an acknowledgement: the replacement must
    /// still run the worker and commit both physical receipts.
    #[serde(default)]
    pub content_optional: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct DeferredFile {
    pub meta: FileMeta,
    pub attempts: u32,
    pub retry_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct Checkpoints {
    version: u32,
    generation: Uuid,
    meta_path: String,
    content_path: String,
    #[serde(default)]
    pub retired_indices: Vec<String>,
    /// Last fully acknowledged durable batch and its exact physical commits.
    /// Older state without this evidence must rebuild before trusting its USN.
    #[serde(default)]
    pub completed_batch: Option<Uuid>,
    #[serde(default)]
    pub meta_commit: Option<Uuid>,
    #[serde(default)]
    pub content_commit: Option<Uuid>,
    pub volumes: Vec<VolumeCheckpoint>,
    pub pending: Option<PendingBatch>,
    #[serde(default)]
    pub deferred: Vec<DeferredFile>,
}

/// The exclusive lock on one ingestion state directory, shared through `Arc`
/// by the store and every in-flight mutation lease.
///
/// The last owner unlocks explicitly before the handle closes. The lock
/// belongs to the open file description, not to this handle, and a child
/// process spawned anywhere in the service holds a duplicate descriptor until
/// its `exec`. Closing our handle alone would leave the state locked through
/// that window, so a prompt reopen could fail with "another service owns
/// this ingestion state".
#[derive(Debug)]
pub struct IngestionLock(File);

impl IngestionLock {
    /// Take the exclusive lock on an open lock file without waiting.
    pub(crate) fn acquire(file: File) -> Result<Self, std::fs::TryLockError> {
        file.try_lock()?;
        Ok(Self(file))
    }
}

impl Drop for IngestionLock {
    fn drop(&mut self) {
        // Nothing useful can be done with a failure here: the handle closes
        // next, which still releases the lock once no duplicate remains.
        let _ = self.0.unlock();
    }
}

pub(super) struct StateStore {
    path: PathBuf,
    _lock: Arc<IngestionLock>,
    pub state: Checkpoints,
}

impl StateStore {
    /// Open the state and explicitly rebuild incompatible or replaced indices.
    /// Old index directories are retained, never interpreted using the new schema.
    pub fn open(cfg: &AppConfig) -> Result<Self> {
        Self::open_with_index_probe(cfg, probe_index_receipt)
    }

    fn open_with_index_probe(
        cfg: &AppConfig,
        mut probe: impl FnMut(&Path, bool) -> Result<Option<content_index::BatchReceipt>>,
    ) -> Result<Self> {
        fs::create_dir_all(&cfg.paths.state_dir)?;
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(Path::new(&cfg.paths.state_dir).join("ingestion.lock"))?;
        let lock =
            IngestionLock::acquire(lock).context("another service owns this ingestion state")?;
        let path = Path::new(&cfg.paths.state_dir).join("ingestion-v2.json");
        let previous = if path.try_exists()? {
            let file = File::open(&path)?;
            ensure!(
                file.metadata()?.len() <= MAX_STATE_BYTES,
                "ingestion state exceeds size limit"
            );
            let mut state: Checkpoints = serde_json::from_reader(file.take(MAX_STATE_BYTES))
                .context("invalid ingestion state; refusing to guess volume identities")?;
            ensure!(
                matches!(state.version, 2 | 3 | 4 | STATE_VERSION),
                "unsupported ingestion state version"
            );
            // Old pending observations can also finish as real content
            // tombstones + metadata commits. Do not strand an upgrade behind
            // yesterday's extraction admission policy.
            if state.version < STATE_VERSION
                && let Some(pending) = &mut state.pending
            {
                pending.content_optional = true;
            }
            // Older services must reject metadata-first coverage semantics.
            state.version = STATE_VERSION;
            validate_state(&state)?;
            Some(state)
        } else {
            None
        };

        let mut rebuild = previous.as_ref().is_none_or(|state| {
            state.meta_path != cfg.paths.meta_index || state.content_path != cfg.paths.content_index
        });
        let mut meta_batch = None;
        let mut content_batch = None;
        let mut preserve_indices = Vec::with_capacity(2);
        for (index_path, is_content) in [
            (&cfg.paths.meta_index, false),
            (&cfg.paths.content_index, true),
        ] {
            let index_path = Path::new(index_path);
            // Inspect both destinations before preserving or replacing either.
            // In particular, a denied second directory cannot retire a first
            // index that happened to have a detectable corruption error.
            let exists = index_path.try_exists()?;
            preserve_indices
                .push(exists && fs::read_dir(index_path)?.next().transpose()?.is_some());
            let receipt = if exists {
                probe(index_path, is_content)?
            } else {
                None
            };
            rebuild |= receipt.is_none();
            if is_content {
                content_batch = receipt;
            } else {
                meta_batch = receipt;
            }
            let marker = match fs::read_to_string(index_path.join("ingestion-generation")) {
                Ok(marker) => Some(marker),
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::NotFound | std::io::ErrorKind::InvalidData
                    ) =>
                {
                    None
                }
                Err(error) => {
                    return Err(error).with_context(|| {
                        format!("cannot read index generation at {}", index_path.display())
                    });
                }
            };
            if previous.as_ref().is_none_or(|state| {
                marker.as_deref() != Some(state.generation.to_string().as_str())
            }) {
                rebuild = true;
            }
        }
        if previous
            .as_ref()
            .is_some_and(|state| !index_commits_match(state, meta_batch, content_batch))
        {
            tracing::warn!(
                ?meta_batch,
                ?content_batch,
                "index commits do not match durable ingestion state; reconciliation required"
            );
            rebuild = true;
        }

        let mut state = previous.unwrap_or_else(|| Checkpoints {
            version: STATE_VERSION,
            generation: Uuid::new_v4(),
            meta_path: cfg.paths.meta_index.clone(),
            content_path: cfg.paths.content_index.clone(),
            retired_indices: Vec::new(),
            completed_batch: None,
            meta_commit: None,
            content_commit: None,
            volumes: Vec::new(),
            pending: None,
            deferred: Vec::new(),
        });
        if rebuild {
            state.generation = Uuid::new_v4();
            for (index_path, preserve) in [&cfg.paths.meta_index, &cfg.paths.content_index]
                .into_iter()
                .zip(preserve_indices)
            {
                let index_path = Path::new(index_path);
                // Missing meta.json does not make surviving segment files or
                // the managed-file manifest disposable. Preserve the complete
                // directory before initializing the replacement generation.
                if preserve {
                    let archive = index_path
                        .with_extension(format!("before-ingestion-v2-{}", Uuid::new_v4()));
                    fs::rename(index_path, &archive)
                        .with_context(|| format!("preserve old index at {}", archive.display()))?;
                    state
                        .retired_indices
                        .push(archive.to_string_lossy().into_owned());
                    tracing::warn!(path = %archive.display(), "preserved index; full reconciliation required");
                }
                fs::create_dir_all(index_path)?;
            }
            // Both empty indices receive complete receipts for one seed batch,
            // each with its own physical commit identity. Static generation
            // markers alone cannot detect an older same-generation backup
            // restored underneath a newer journal checkpoint.
            let seed = Uuid::new_v4();
            {
                let index = meta_index::open_or_create_index(Path::new(&cfg.paths.meta_index))?;
                let mut writer = meta_index::create_writer(
                    &index,
                    &meta_index::WriterConfig {
                        heap_size_bytes: 32 * 1024 * 1024,
                        num_threads: 1,
                    },
                )?;
                content_index::commit_batch(&mut writer, seed)?;
                state.meta_commit = Some(
                    content_index::batch_receipt(&index.index)?
                        .context("metadata seed commit has no receipt")?
                        .commit_id,
                );
            }
            {
                let index = content_index::open_or_create(Path::new(&cfg.paths.content_index))?;
                let mut writer = content_index::create_writer(
                    &index,
                    &content_index::WriterConfig {
                        heap_size_bytes: 32 * 1024 * 1024,
                        num_threads: 1,
                    },
                )?;
                content_index::commit_batch(&mut writer, seed)?;
                state.content_commit = Some(
                    content_index::batch_receipt(&index.index)?
                        .context("content seed commit has no receipt")?
                        .commit_id,
                );
            }
            state.completed_batch = Some(seed);
            state.meta_path = cfg.paths.meta_index.clone();
            state.content_path = cfg.paths.content_index.clone();
            state.pending = None;
            state.deferred.clear();
            for volume in &mut state.volumes {
                volume.cursor = None;
                volume.needs_scan = true;
                volume.catching_up = true;
                volume.directory_repair = None;
                volume.unsettled_directories.clear();
            }
            for index_path in [&cfg.paths.meta_index, &cfg.paths.content_index] {
                atomic_write(
                    &Path::new(index_path).join("ingestion-generation"),
                    state.generation.to_string().as_bytes(),
                )?;
            }
        }
        let store = Self {
            path,
            _lock: Arc::new(lock),
            state,
        };
        store.save()?;
        Ok(store)
    }

    pub fn save(&self) -> Result<()> {
        validate_state(&self.state)?;
        let bytes = serde_json::to_vec(&self.state)?;
        ensure!(
            bytes.len() as u64 <= MAX_STATE_BYTES,
            "ingestion state exceeds size limit"
        );
        atomic_write(&self.path, &bytes)
    }

    /// Blocking mutations can outlive their async caller. A lease keeps the
    /// same locked file handle open until the final mutation owner exits.
    pub fn mutation_lease(&self) -> Arc<IngestionLock> {
        Arc::clone(&self._lock)
    }

    /// IDs are persisted by GUID and never reassigned when drive discovery changes.
    pub fn bind_volume(&mut self, volume: &mut VolumeInfo) -> Result<()> {
        if let Some(existing) = self
            .state
            .volumes
            .iter()
            .find(|v| v.guid.eq_ignore_ascii_case(&volume.guid_path))
        {
            volume.id = existing.id;
            return Ok(());
        }
        let id = self
            .state
            .volumes
            .iter()
            .map(|v| v.id)
            .max()
            .unwrap_or(0)
            .checked_add(1)
            .context("volume identity space exhausted")?;
        volume.id = id;
        self.state.volumes.push(VolumeCheckpoint {
            guid: volume.guid_path.clone(),
            id,
            cursor: None,
            needs_scan: true,
            catching_up: true,
            content_policy: None,
            directory_repair: None,
            unsettled_directories: Vec::new(),
        });
        self.save()
    }

    /// A changed policy cannot be satisfied by the journal alone: existing
    /// unchanged files may need extraction, truncation changes, or text removal.
    pub fn set_content_policy(&mut self, id: VolumeId, policy: ContentPolicy) -> Result<()> {
        let volume = self.volume_mut(id)?;
        volume.content_policy = Some(policy);
        volume.needs_scan = true;
        volume.catching_up = true;
        volume.directory_repair = None;
        volume.unsettled_directories.clear();
        self.save()
    }

    pub fn volume(&self, id: VolumeId) -> Result<&VolumeCheckpoint> {
        self.state
            .volumes
            .iter()
            .find(|v| v.id == id)
            .context("unknown volume identity")
    }

    pub fn volume_mut(&mut self, id: VolumeId) -> Result<&mut VolumeCheckpoint> {
        self.state
            .volumes
            .iter_mut()
            .find(|v| v.id == id)
            .context("unknown volume identity")
    }

    /// Publish a completed baseline only after its validated native EOF. Keep
    /// the previous in-memory checkpoint as well as the durable one on failure,
    /// so another volume turn cannot mistake a failed save for completed work.
    pub fn complete_scan(&mut self, id: VolumeId, cursor: JournalCursor) -> Result<()> {
        ensure!(
            self.state.pending.is_none(),
            "cannot finish an MFT baseline with pending index work"
        );
        let mut completed = self.state.clone();
        let volume = completed
            .volumes
            .iter_mut()
            .find(|volume| volume.id == id)
            .context("unknown volume identity")?;
        ensure!(volume.needs_scan, "MFT baseline is already complete");
        volume.cursor = Some(cursor);
        volume.needs_scan = false;
        volume.catching_up = true;
        volume.directory_repair = None;
        volume.unsettled_directories.clear();
        validate_state(&completed)?;
        let bytes = serde_json::to_vec(&completed)?;
        ensure!(
            bytes.len() as u64 <= MAX_STATE_BYTES,
            "completed baseline exceeds ingestion state size limit"
        );
        atomic_write(&self.path, &bytes)?;
        self.state = completed;
        Ok(())
    }

    /// Persist every historical prefix before any descendant replacement. A
    /// failed save cannot publish a volatile repair or retire its old anchors.
    pub fn begin_directory_repair(
        &mut self,
        id: VolumeId,
        repair: DirectoryRepairCheckpoint,
        discovery_roots: &[DocKey],
    ) -> Result<()> {
        ensure!(self.state.pending.is_none(), "index work is pending");
        let mut admitted = self.state.clone();
        let volume = admitted
            .volumes
            .iter_mut()
            .find(|volume| volume.id == id)
            .context("unknown volume identity")?;
        ensure!(
            !volume.needs_scan && volume.cursor == Some(repair.from),
            "directory repair does not match the current journal checkpoint"
        );
        if let Some(previous) = &volume.directory_repair {
            ensure!(
                previous.from == repair.from
                    && previous.through.journal_id == repair.through.journal_id
                    && previous.through.last_usn <= repair.through.last_usn
                    && previous
                        .paths
                        .iter()
                        .all(|path| repair.paths.contains(path))
                    && previous
                        .discover_paths
                        .iter()
                        .all(|path| repair.discover_paths.contains(path)),
                "directory replay would discard historical coverage"
            );
        }
        volume.catching_up = true;
        volume.directory_repair = Some(repair);
        volume
            .unsettled_directories
            .extend_from_slice(discovery_roots);
        volume.unsettled_directories.sort_unstable();
        volume.unsettled_directories.dedup();
        validate_state(&admitted)?;
        reserve_existing_retry_capacity(&admitted)?;
        let bytes = serde_json::to_vec(&admitted)?;
        if bytes.len() as u64 > MAX_STATE_BYTES {
            return Err(DeferredCapacity.into());
        }
        atomic_write(&self.path, &bytes)?;
        self.state = admitted;
        Ok(())
    }

    pub fn begin(&mut self, pending: PendingBatch) -> Result<()> {
        ensure!(
            self.state.pending.is_none(),
            "an ingestion batch is already pending"
        );
        reserve_retry_capacity(&self.state, &pending)?;
        let mut admitted = self.state.clone();
        // A queued pathname may disappear after an ancestor moves, causing a
        // successful worker tombstone to erase a still-live file's identity.
        // Persist coverage debt with admission, including ordinary edits and
        // retries, until a fresh journal read after this work proves catch-up.
        if pending
            .worker
            .jobs
            .iter()
            .any(|job| job.operation == JobOperation::Reconcile)
        {
            admitted
                .volumes
                .iter_mut()
                .find(|volume| volume.id == pending.volume)
                .context("unknown volume identity")?
                .catching_up = true;
        }
        admitted.pending = Some(pending);
        validate_state(&admitted)?;
        let bytes = serde_json::to_vec(&admitted)?;
        if bytes.len() as u64 > MAX_STATE_BYTES {
            return Err(DeferredCapacity.into());
        }
        // Failure leaves the old in-memory state usable for capacity recovery,
        // just as it leaves the cursor unchanged on disk. Never install an
        // oversized or invalid pending barrier before its durable write.
        atomic_write(&self.path, &bytes)?;
        self.state = admitted;
        Ok(())
    }

    /// The scheduler explicitly declined extraction before launching a worker.
    /// Preserve the transaction identity and observations, but durably replace
    /// its operations with content tombstones. Replay ALWAYS reruns these jobs;
    /// a receipt from an earlier extraction attempt is never accepted instead.
    pub fn defer_pending_content(&mut self, expected: Uuid) -> Result<()> {
        let mut deferred = self.state.clone();
        let pending = deferred.pending.as_mut().context("no pending batch")?;
        ensure!(
            pending.worker.id == expected && pending.content_optional,
            "content deferral does not own the optional pending batch"
        );
        make_metadata_only(pending);
        validate_state(&deferred)?;
        let bytes = serde_json::to_vec(&deferred)?;
        ensure!(
            bytes.len() as u64 <= MAX_STATE_BYTES,
            "metadata-only intent exceeds size limit"
        );
        atomic_write(&self.path, &bytes)?;
        self.state = deferred;
        Ok(())
    }

    /// Call only after worker success and metadata commit. Failed saves leave the
    /// old on-disk intent available to replay, including its original batch ID.
    pub fn finish(&mut self) -> Result<()> {
        self.finish_at(super::unix_timestamp_secs())
    }

    fn finish_at(&mut self, now: i64) -> Result<()> {
        let pending = self.state.pending.as_ref().context("no pending batch")?;
        let mut receipts = Vec::with_capacity(2);
        let mut deferred = Vec::new();
        for (path, is_content) in [
            (&self.state.meta_path, false),
            (&self.state.content_path, true),
        ] {
            let index = tantivy::Index::open_in_dir(path)?;
            let outcome = content_index::batch_outcome(&index)?
                .with_context(|| format!("index {path} has no ingestion commit receipt"))?;
            let receipt = outcome.receipt;
            ensure!(
                receipt.complete && receipt.batch_id == pending.worker.id,
                "index {} has not committed pending ingestion batch {}",
                path,
                pending.worker.id
            );
            if is_content {
                validate_deferred_outcome(pending, &outcome.deferred)?;
                deferred = outcome.deferred;
            } else {
                ensure!(
                    outcome.deferred.is_empty(),
                    "metadata commit must not contain deferred extraction outcomes"
                );
            }
            receipts.push(receipt);
        }
        let mut completed = self.state.clone();
        let mut retries: BTreeMap<_, _> = completed
            .deferred
            .into_iter()
            .map(|retry| (retry.meta.key, retry))
            .collect();
        for volume in &pending.worker.reset_volumes {
            retries.retain(|key, _| key.volume() != *volume);
        }
        for change in &pending.metadata {
            let previous = retries.remove(&change.key());
            if deferred.binary_search(&change.key()).is_ok() {
                let MetadataChange::Upsert(meta) = change else {
                    bail!("a deletion cannot defer extraction");
                };
                let attempts = if pending.retry {
                    previous.map_or(1, |retry| retry.attempts.saturating_add(1))
                } else {
                    1
                };
                retries.insert(
                    meta.key,
                    DeferredFile {
                        meta: meta.clone(),
                        attempts,
                        retry_at: now.saturating_add(retry_delay(attempts)),
                    },
                );
            }
        }
        completed.deferred = retries.into_values().collect();
        if let Some(cursor) = pending.next_cursor {
            let volume = completed
                .volumes
                .iter_mut()
                .find(|v| v.id == pending.volume)
                .context("unknown volume identity")?;
            volume.cursor = Some(cursor);
            if let Some(repair) = &volume.directory_repair {
                ensure!(
                    cursor.journal_id == repair.through.journal_id
                        && cursor.last_usn >= repair.through.last_usn,
                    "directory cursor cannot precede unfinished descendants"
                );
                volume.directory_repair = None;
            }
        }
        completed.completed_batch = Some(pending.worker.id);
        completed.meta_commit = Some(receipts[0].commit_id);
        completed.content_commit = Some(receipts[1].commit_id);
        completed.pending = None;
        validate_state(&completed)?;
        let bytes = serde_json::to_vec(&completed)?;
        ensure!(
            bytes.len() as u64 <= MAX_STATE_BYTES,
            "deferred ingestion state exceeds size limit; batch remains pending"
        );
        atomic_write(&self.path, &bytes)?;
        self.state = completed;
        Ok(())
    }

    /// Replace retries on unavailable or deselected volumes with a complete
    /// reconciliation obligation. Keeping their per-file records indefinitely
    /// would let one disconnected volume exhaust every mounted volume's retry
    /// capacity. The caller must hide unselected volumes before this operation.
    pub fn reclaim_unavailable_retries(&mut self, selected: &BTreeSet<VolumeId>) -> Result<usize> {
        ensure!(
            self.state.pending.is_none(),
            "durable pending work must finish before reclaiming retry capacity"
        );
        let unavailable: BTreeSet<_> = self
            .state
            .deferred
            .iter()
            .map(|retry| retry.meta.key.volume())
            .filter(|volume| !selected.contains(volume))
            .collect();
        if unavailable.is_empty() {
            return Ok(0);
        }

        let mut reconciled = self.state.clone();
        for volume in &mut reconciled.volumes {
            if unavailable.contains(&volume.id) {
                // Preserve the previous cursor as historical progress. It is
                // unusable until reset, a new MFT scan, and journal catch-up
                // replace this explicit full-volume obligation.
                volume.needs_scan = true;
                volume.catching_up = true;
                volume.directory_repair = None;
                volume.unsettled_directories.clear();
            }
        }
        reconciled
            .deferred
            .retain(|retry| !unavailable.contains(&retry.meta.key.volume()));
        let reclaimed = self.state.deferred.len() - reconciled.deferred.len();
        validate_state(&reconciled)?;
        let bytes = serde_json::to_vec(&reconciled)?;
        ensure!(
            bytes.len() as u64 <= MAX_STATE_BYTES,
            "reconciled ingestion state exceeds size limit"
        );
        // Release no in-memory capacity before the replacement obligation is
        // durable. A failed save leaves the original per-file retries intact.
        atomic_write(&self.path, &bytes)?;
        self.state = reconciled;
        Ok(reclaimed)
    }

    /// Choose the oldest due obligation from the caller's admitted volumes.
    /// Bound one attempt just like an ordinary mutation batch. Unavailable
    /// volumes are retained as full scans by reclaim_unavailable_retries.
    pub fn due_retry(
        &self,
        volumes: &[VolumeInfo],
        cfg: &AppConfig,
        now: i64,
        limit: usize,
    ) -> Option<PendingBatch> {
        if self.state.pending.is_some() {
            return None;
        }
        let mut due: Vec<_> = self
            .state
            .deferred
            .iter()
            .filter(|retry| {
                (retry.retry_at <= now || retry.retry_at > now.saturating_add(MAX_RETRY_DELAY_SECS))
                    && volumes
                        .iter()
                        .any(|volume| volume.id == retry.meta.key.volume())
            })
            .collect();
        due.sort_by_key(|retry| (retry.retry_at, retry.meta.key));
        let volume_id = due.first()?.meta.key.volume();
        let volume = volumes.iter().find(|volume| volume.id == volume_id)?;
        due.retain(|retry| retry.meta.key.volume() == volume_id);
        // The worker's soft deadline can defer an unstarted tail along with a
        // repeatedly slow prefix. Rotate each equal-deadline cohort before
        // either admission bound, using persisted attempts across restarts.
        // Include different attempt histories: their capped retry delays can
        // otherwise give one slow cohort permanent priority over another.
        for cohort in due.chunk_by_mut(|left, right| left.retry_at == right.retry_at) {
            let attempts = cohort.iter().map(|retry| retry.attempts).min()?;
            let rotation = attempts.saturating_sub(1) as usize % cohort.len();
            cohort.rotate_left(rotation);
        }
        let changes = due
            .into_iter()
            .take(limit.min(BATCH_LIMIT))
            .map(|retry| MetadataChange::Upsert(retry.meta.clone()))
            .collect::<Vec<_>>();
        if changes.is_empty() {
            return None;
        }
        let mut pending = pending_for_volume(volume, changes, None, false, cfg);
        pending.retry = true;
        // Measure the saved state once. Add entries only while their actual
        // encoded metadata and worker jobs fit the remaining intent budget.
        // Admission reserves room for the largest single-key retry, so an old
        // long path cannot become permanently stranded behind shorter files.
        let available =
            MAX_STATE_BYTES.checked_sub(json_length(&self.state).ok()?.checked_sub(4)?)?;
        let metadata = std::mem::take(&mut pending.metadata);
        let jobs = std::mem::take(&mut pending.worker.jobs);
        let mut used = json_length(&pending).ok()?;
        for (change, job) in metadata.into_iter().zip(jobs) {
            let separators = if pending.metadata.is_empty() { 0 } else { 2 };
            let additional = json_length(&change)
                .ok()?
                .checked_add(json_length(&job).ok()?)?
                .checked_add(separators)?;
            let next = used.checked_add(additional)?;
            if next > available {
                break;
            }
            pending.metadata.push(change);
            pending.worker.jobs.push(job);
            used = next;
        }
        if pending.metadata.is_empty() {
            return None;
        }
        Some(pending)
    }
}

/// Only definite on-disk damage or an unsupported index representation permits
/// rebuilding. Permission, sharing, lock, device, and other I/O failures leave
/// both existing indices and their checkpoint untouched for a later restart.
fn rebuildable_index_error(error: &tantivy::TantivyError) -> bool {
    use tantivy::TantivyError;
    use tantivy::directory::error::OpenReadError;

    matches!(
        error,
        TantivyError::DataCorruption(_)
            | TantivyError::IncompatibleIndex(_)
            | TantivyError::OpenReadError(
                OpenReadError::FileDoesNotExist(_) | OpenReadError::IncompatibleIndex(_)
            )
    )
}

/// Validate the actual committed segment readers as well as metadata. Opening
/// Index alone does not touch referenced segment files, so otherwise a missing
/// store or term dictionary survives checkpoint validation and stops startup
/// later, after the ingestion writer has already started.
fn probe_index_receipt(path: &Path, content: bool) -> Result<Option<content_index::BatchReceipt>> {
    let index = match tantivy::Index::open_in_dir(path) {
        Ok(index) => index,
        Err(error) if rebuildable_index_error(&error) => {
            tracing::warn!(path = %path.display(), %error, "damaged index metadata; preserved reconciliation required");
            return Ok(None);
        }
        Err(error) => {
            return Err(error).with_context(|| format!("cannot open index {}", path.display()));
        }
    };
    let schema = if content {
        content_index::validate_schema(&index)
    } else {
        meta_index::validate_schema(&index)
    };
    if let Err(error) = schema {
        tracing::warn!(path = %path.display(), %error, "incompatible index schema; preserved reconciliation required");
        return Ok(None);
    }
    match index
        .reader_builder()
        .reload_policy(tantivy::ReloadPolicy::Manual)
        .try_into()
    {
        Ok(reader) => drop(reader),
        Err(error) if rebuildable_index_error(&error) => {
            tracing::warn!(path = %path.display(), %error, "damaged committed index segment; preserved reconciliation required");
            return Ok(None);
        }
        Err(error) => {
            return Err(error)
                .with_context(|| format!("cannot read committed index {}", path.display()));
        }
    }
    match content_index::batch_receipt(&index) {
        Ok(receipt) => Ok(receipt),
        Err(error)
            if error
                .downcast_ref::<tantivy::TantivyError>()
                .is_some_and(|error| !rebuildable_index_error(error)) =>
        {
            Err(error).with_context(|| format!("cannot read index receipt at {}", path.display()))
        }
        Err(error) => {
            // The shared receipt parser rejects malformed identities, partial
            // outcome lists, and oversized payloads. Its I/O errors were kept
            // distinct above, including failures of the second metadata read.
            tracing::warn!(path = %path.display(), %error, "invalid ingestion commit payload; preserved reconciliation required");
            Ok(None)
        }
    }
}

/// Growing durable repair history must not consume the space reserved for
/// existing retries. Project the largest single-file retry through the same
/// admission logic, including maximum counter, cursor and receipt widths.
fn reserve_existing_retry_capacity(state: &Checkpoints) -> Result<()> {
    let mut largest = None;
    let mut largest_bytes = 0;
    for retry in &state.deferred {
        let candidate = largest_single_retry(&retry.meta)?;
        let bytes = json_length(&candidate)?;
        if bytes > largest_bytes {
            largest_bytes = bytes;
            largest = Some(candidate);
        }
    }
    if let Some(retry) = largest {
        reserve_retry_capacity(state, &retry)?;
    }
    Ok(())
}

/// Reserve for the worst permitted worker outcome before admitting any new
/// writes. A full retry queue must not strand a new global pending transaction
/// in front of the older obligations that need to run to free that capacity.
fn reserve_retry_capacity(state: &Checkpoints, pending: &PendingBatch) -> Result<()> {
    let mut keys: std::collections::BTreeSet<_> =
        state.deferred.iter().map(|retry| retry.meta.key).collect();
    for volume in &pending.worker.reset_volumes {
        keys.retain(|key| key.volume() != *volume);
    }
    for change in &pending.metadata {
        keys.remove(&change.key());
    }
    keys.extend(
        pending
            .worker
            .jobs
            .iter()
            .filter(|job| job.operation == JobOperation::Reconcile)
            .map(|job| DocKey::from_parts(job.volume_id, job.file_id)),
    );
    if keys.len() > MAX_DEFERRED_FILES {
        return Err(DeferredCapacity.into());
    }

    // Project the largest completed ledger this batch can legitimately leave.
    // Counters/deadlines use their maximum JSON widths, so repeated failures or
    // changed extraction limits cannot gradually consume reserved retry space.
    let superseded: std::collections::BTreeSet<_> =
        pending.metadata.iter().map(MetadataChange::key).collect();
    let reconcile: std::collections::BTreeSet<_> = pending
        .worker
        .jobs
        .iter()
        .filter(|job| job.operation == JobOperation::Reconcile)
        .map(|job| DocKey::from_parts(job.volume_id, job.file_id))
        .collect();
    let mut projected = state.clone();
    projected.pending = None;
    projected.deferred.retain(|retry| {
        !pending
            .worker
            .reset_volumes
            .contains(&retry.meta.key.volume())
            && !superseded.contains(&retry.meta.key)
    });
    for change in &pending.metadata {
        if let MetadataChange::Upsert(meta) = change
            && reconcile.contains(&meta.key)
        {
            projected.deferred.push(DeferredFile {
                meta: meta.clone(),
                attempts: u32::MAX,
                retry_at: i64::MAX,
            });
        }
    }
    for retry in &mut projected.deferred {
        retry.attempts = u32::MAX;
        retry.retry_at = i64::MAX;
    }
    if let Some(cursor) = pending.next_cursor {
        projected
            .volumes
            .iter_mut()
            .find(|volume| volume.id == pending.volume)
            .context("unknown volume identity")?
            .cursor = Some(cursor);
    }
    // Completing a baseline can populate a missing cursor, and actionless
    // progress can enlarge it or turn a catch-up flag false without admitting
    // another worker batch. Reserve those maximum widths too.
    for volume in &mut projected.volumes {
        volume.cursor = Some(JournalCursor {
            journal_id: u64::MAX,
            last_usn: u64::MAX,
        });
        volume.needs_scan = false;
        volume.catching_up = false;
    }
    projected.completed_batch = Some(pending.worker.id);
    projected.meta_commit = Some(pending.worker.id);
    projected.content_commit = Some(pending.worker.id);
    let completed_bytes = json_length(&projected)?;
    let mut largest_retry = 0;
    for retry in &projected.deferred {
        largest_retry = largest_retry.max(json_length(&largest_single_retry(&retry.meta)?)?);
    }
    let required = if largest_retry == 0 {
        completed_bytes
    } else {
        // Checkpoints.pending always encodes as `null` without an intent.
        completed_bytes
            .saturating_sub(4)
            .saturating_add(largest_retry)
    };
    if required > MAX_STATE_BYTES {
        return Err(DeferredCapacity.into());
    }
    Ok(())
}

/// Maximum encoded single-file retry for this captured identity. The metadata
/// cannot grow on retry; fresh observations pass through admission again. Job
/// limits may change with configuration, so reserve their full integer widths.
fn largest_single_retry(meta: &FileMeta) -> Result<PendingBatch> {
    let path = meta
        .path
        .as_ref()
        .context("deferred file has no retry path")?;
    Ok(PendingBatch {
        volume: meta.key.volume(),
        worker: IndexBatch {
            id: Uuid::from_u128(1), // Every textual UUID occupies the same 36 bytes.
            jobs: vec![JobSpec {
                operation: JobOperation::Reconcile,
                volume_id: meta.key.volume(),
                file_id: meta.key.file_id(),
                path: PathBuf::from(path),
                max_bytes: Some(usize::MAX),
                max_chars: Some(usize::MAX),
                file_size: u64::MAX,
            }],
            reset_volumes: Vec::new(),
        },
        metadata: vec![MetadataChange::Upsert(meta.clone())],
        next_cursor: None,
        retry: true,
        content_optional: true,
    })
}

/// Count JSON bytes without retaining another full copy of the bounded state.
/// Measuring the base once plus each entry once keeps retry sizing linear in
/// the total encoded path bytes instead of serializing the whole state per key.
fn json_length(value: &impl Serialize) -> Result<u64> {
    #[derive(Default)]
    struct Length(u64);
    impl Write for Length {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0 = self
                .0
                .checked_add(bytes.len() as u64)
                .ok_or_else(|| std::io::Error::other("ingestion JSON length overflow"))?;
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut length = Length::default();
    serde_json::to_writer(&mut length, value)?;
    Ok(length.0)
}

fn retry_delay(attempts: u32) -> i64 {
    (5i64 << attempts.saturating_sub(1).min(6)).min(MAX_RETRY_DELAY_SECS)
}

/// The worker may defer only a reconciliation that has a corresponding durable
/// metadata snapshot. Reject invented keys before mutating metadata or moving a
/// cursor; the receipt alone never creates an untracked retry obligation.
pub(super) fn validate_deferred_outcome(pending: &PendingBatch, deferred: &[DocKey]) -> Result<()> {
    ensure!(
        deferred.len() <= BATCH_LIMIT && deferred.windows(2).all(|keys| keys[0] < keys[1]),
        "invalid deferred extraction identity set"
    );
    for key in deferred {
        ensure!(
            pending.metadata.iter().any(|change| {
                matches!(change, MetadataChange::Upsert(meta) if meta.key == *key)
            }) && pending.worker.jobs.iter().any(|job| {
                job.operation == JobOperation::Reconcile
                    && DocKey::from_parts(job.volume_id, job.file_id) == *key
            }),
            "worker deferred a file outside the durable reconciliation batch: {key}"
        );
    }
    Ok(())
}

/// The normal split-commit states are C/C, P/C, and P/P (content/metadata).
/// Metadata P with content C cannot be produced by the ordered commit lane;
/// accepting it would conceal a restored or independently modified index.
fn index_commits_match(
    state: &Checkpoints,
    meta: Option<content_index::BatchReceipt>,
    content: Option<content_index::BatchReceipt>,
) -> bool {
    let Some(completed) = state.completed_batch.filter(|id| !id.is_nil()) else {
        return false;
    };
    let Some(meta_commit) = state.meta_commit else {
        return false;
    };
    let Some(content_commit) = state.content_commit else {
        return false;
    };
    let meta_completed = meta.is_some_and(|receipt| {
        receipt.complete && receipt.batch_id == completed && receipt.commit_id == meta_commit
    });
    let content_completed = content.is_some_and(|receipt| {
        receipt.complete && receipt.batch_id == completed && receipt.commit_id == content_commit
    });
    if meta_completed && content_completed {
        return true;
    }
    state.pending.as_ref().is_some_and(|pending| {
        content.is_some_and(|receipt| receipt.batch_id == pending.worker.id)
            && (meta_completed
                || meta.is_some_and(|receipt| {
                    receipt.complete && receipt.batch_id == pending.worker.id
                }))
    })
}

fn validate_state(state: &Checkpoints) -> Result<()> {
    let mut ids = std::collections::BTreeSet::new();
    let mut guids = std::collections::BTreeSet::new();
    for volume in &state.volumes {
        ensure!(
            volume.id != 0 && ids.insert(volume.id),
            "invalid or duplicate volume identity"
        );
        ensure!(
            guids.insert(volume.guid.to_ascii_lowercase()),
            "duplicate volume GUID"
        );
        ensure!(
            volume.unsettled_directories.len() <= BATCH_LIMIT
                && volume
                    .unsettled_directories
                    .windows(2)
                    .all(|pair| pair[0] < pair[1])
                && volume
                    .unsettled_directories
                    .iter()
                    .all(|key| key.volume() == volume.id),
            "invalid or unbounded unsettled directory identities"
        );
        if let Some(repair) = &volume.directory_repair {
            ensure!(
                !volume.needs_scan
                    && volume.catching_up
                    && volume.cursor == Some(repair.from)
                    && repair.from.journal_id == repair.through.journal_id
                    && repair.from.last_usn < repair.through.last_usn,
                "invalid directory-repair journal range"
            );
            for paths in [&repair.paths, &repair.discover_paths] {
                ensure!(
                    paths.len() <= BATCH_LIMIT
                        && paths.windows(2).all(|pair| pair[0] < pair[1])
                        && paths.iter().all(|path| {
                            !path.is_empty() && *path == core_types::normalize_index_path(path)
                        }),
                    "invalid or unbounded directory-repair paths"
                );
            }
            ensure!(
                !repair.paths.is_empty()
                    && repair
                        .discover_paths
                        .iter()
                        .all(|path| repair.paths.contains(path)),
                "directory discovery is outside its visibility mask"
            );
        }
    }
    ensure!(
        state.deferred.len() <= MAX_DEFERRED_FILES,
        "deferred extraction limit reached; batch remains pending"
    );
    let mut deferred_keys = std::collections::BTreeSet::new();
    for retry in &state.deferred {
        ensure!(
            ids.contains(&retry.meta.key.volume())
                && retry.meta.volume == retry.meta.key.volume()
                && deferred_keys.insert(retry.meta.key)
                && retry.attempts > 0
                && retry.retry_at >= 0
                && retry
                    .meta
                    .path
                    .as_ref()
                    .is_some_and(|path| !path.is_empty()),
            "invalid or duplicate deferred extraction obligation"
        );
    }
    if let Some(batch) = &state.pending {
        reserve_retry_capacity(state, batch)?;
        ensure!(
            !batch.retry || (batch.next_cursor.is_none() && batch.worker.reset_volumes.is_empty()),
            "retry batch cannot advance a journal cursor or reset a volume"
        );
        ensure!(
            !batch.worker.id.is_nil(),
            "pending batch has a nil identity"
        );
        ensure!(
            ids.contains(&batch.volume),
            "pending batch has unknown volume"
        );
        ensure!(
            batch.metadata.len() <= BATCH_LIMIT && batch.worker.jobs.len() <= BATCH_LIMIT,
            "pending batch exceeds record limit"
        );
        ensure!(
            batch
                .worker
                .reset_volumes
                .iter()
                .all(|id| *id == batch.volume),
            "cross-volume reset in pending batch"
        );
        ensure!(
            batch
                .metadata
                .iter()
                .all(|change| change.key().volume() == batch.volume),
            "cross-volume metadata in pending batch"
        );
        ensure!(
            batch
                .worker
                .jobs
                .iter()
                .all(|job| job.volume_id == batch.volume),
            "cross-volume job in pending batch"
        );
        let metadata_keys: std::collections::BTreeSet<_> =
            batch.metadata.iter().map(MetadataChange::key).collect();
        let job_keys: std::collections::BTreeSet<_> = batch
            .worker
            .jobs
            .iter()
            .map(|job| DocKey::from_parts(job.volume_id, job.file_id))
            .collect();
        ensure!(
            metadata_keys.len() == batch.metadata.len()
                && job_keys.len() == batch.worker.jobs.len()
                && metadata_keys == job_keys,
            "pending metadata and worker identities must match exactly once"
        );
    }
    Ok(())
}

/// Coalesce to the last observed state per full document identity. Sorting makes
/// replay independent of hash seeds and preserves different NTFS generations.
pub(super) fn event_changes(events: &[FileEvent]) -> Result<Vec<MetadataChange>> {
    let mut changes = BTreeMap::new();
    for event in events {
        match event {
            FileEvent::Created(meta)
            | FileEvent::Modified(meta)
            | FileEvent::AttributesChanged(meta) => {
                changes.insert(meta.key, MetadataChange::Upsert(meta.clone()));
            }
            FileEvent::Renamed { from, to } => {
                if *from != to.key {
                    changes.insert(*from, MetadataChange::Delete(*from));
                }
                changes.insert(to.key, MetadataChange::Upsert(to.clone()));
            }
            FileEvent::Deleted(key) => {
                changes.insert(*key, MetadataChange::Delete(*key));
            }
            FileEvent::DirectoryRenamed { .. } => {
                bail!("directory descendants must be reconciled before coalescing the rename")
            }
            FileEvent::RescanRequired { .. } => {
                bail!("directory/link change requires volume reconciliation")
            }
            FileEvent::Excluded { .. } => {
                bail!("excluded events must be resolved against the current index")
            }
        }
    }
    ensure!(
        changes.len() <= BATCH_LIMIT,
        "journal batch exceeds record limit"
    );
    Ok(changes.into_values().collect())
}

pub(super) fn make_pending(
    volume: VolumeId,
    changes: Vec<MetadataChange>,
    next_cursor: Option<JournalCursor>,
    reset: bool,
    cfg: &AppConfig,
) -> PendingBatch {
    let jobs = changes
        .iter()
        .map(|change| {
            if let MetadataChange::Upsert(meta) = change
                && let Some(mut job) = content_job_from_meta(meta, &cfg.extract)
            {
                job.operation = JobOperation::Reconcile;
                return job;
            }
            let key = change.key();
            JobSpec {
                volume_id: key.volume(),
                file_id: key.file_id(),
                path: PathBuf::new(),
                max_bytes: None,
                max_chars: None,
                file_size: 0,
                operation: JobOperation::Delete,
            }
        })
        .collect();
    PendingBatch {
        volume,
        worker: IndexBatch {
            id: Uuid::new_v4(),
            jobs,
            reset_volumes: if reset { vec![volume] } else { Vec::new() },
        },
        metadata: changes,
        next_cursor,
        retry: false,
        content_optional: true,
    }
}

/// Production admission applies the selected volume's content policy as well as
/// file eligibility. Delete jobs purge old text while metadata upserts survive.
pub(super) fn pending_for_volume(
    volume: &VolumeInfo,
    changes: Vec<MetadataChange>,
    next_cursor: Option<JournalCursor>,
    reset: bool,
    cfg: &AppConfig,
) -> PendingBatch {
    let mut pending = make_pending(volume.id, changes, next_cursor, reset, cfg);
    if !ContentPolicy::for_volume(volume, cfg).enabled {
        for job in &mut pending.worker.jobs {
            job.operation = JobOperation::Delete;
            job.path = PathBuf::new();
            job.max_bytes = None;
            job.max_chars = None;
            job.file_size = 0;
        }
    }
    pending
}

/// Metadata observations invalidate old text immediately, independently of
/// extraction admission. The missing content document itself retains the work
/// for a later bounded enrichment sweep; it consumes no per-file retry slot.
pub(super) fn pending_for_metadata(
    volume: &VolumeInfo,
    changes: Vec<MetadataChange>,
    next_cursor: Option<JournalCursor>,
    reset: bool,
    cfg: &AppConfig,
) -> PendingBatch {
    let mut pending = pending_for_volume(volume, changes, next_cursor, reset, cfg);
    make_metadata_only(&mut pending);
    pending
}

fn make_metadata_only(pending: &mut PendingBatch) {
    for job in &mut pending.worker.jobs {
        job.operation = JobOperation::Delete;
        job.path = PathBuf::new();
        job.max_bytes = None;
        job.max_chars = None;
        job.file_size = 0;
    }
    pending.content_optional = false;
}

/// Flush the new file before replacing the old checkpoint. Windows rename does
/// not replace an existing destination; MoveFileExW supplies that contract.
pub(super) fn atomic_write(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path.parent().context("state path has no parent")?;
    fs::create_dir_all(parent)?;
    let temporary = path.with_extension("pending-write");
    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(&temporary)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows::Win32::Storage::FileSystem::{
            MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
        };
        use windows::core::PCWSTR;
        let source: Vec<u16> = temporary.as_os_str().encode_wide().chain(Some(0)).collect();
        let target: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        // SAFETY: both buffers are NUL-terminated and live through the call.
        unsafe {
            MoveFileExW(
                PCWSTR(source.as_ptr()),
                PCWSTR(target.as_ptr()),
                MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
            )
        }?;
    }
    #[cfg(not(windows))]
    {
        fs::rename(&temporary, path)?;
        File::open(parent)?.sync_all()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use core_types::FileFlags;

    fn config(root: &Path) -> AppConfig {
        let mut cfg = AppConfig::default();
        cfg.paths.meta_index = root.join("meta").to_string_lossy().into_owned();
        cfg.paths.content_index = root.join("content").to_string_lossy().into_owned();
        cfg.paths.state_dir = root.join("state").to_string_lossy().into_owned();
        cfg.paths.jobs_dir = root.join("jobs").to_string_lossy().into_owned();
        cfg
    }

    fn volume(guid: &str) -> VolumeInfo {
        VolumeInfo {
            id: 999,
            guid_path: guid.into(),
            drive_letters: vec!['X'],
        }
    }

    fn meta(key: DocKey, name: &str, size: u64) -> FileMeta {
        FileMeta::new(
            key,
            key.volume(),
            None,
            name.into(),
            Some(format!("X:\\{name}")),
            size,
            10,
            20,
            FileFlags::empty(),
        )
    }

    fn commit_marker(path: &str, batch: Uuid) -> Result<()> {
        let index = tantivy::Index::open_in_dir(path)?;
        let mut writer = index.writer_with_num_threads(1, 20_000_000)?;
        content_index::commit_batch(&mut writer, batch)?;
        Ok(())
    }

    fn commit_outcome(path: &str, batch: Uuid, deferred: &[DocKey]) -> Result<()> {
        let index = tantivy::Index::open_in_dir(path)?;
        let mut writer = index.writer_with_num_threads(1, 20_000_000)?;
        content_index::commit_batch_with_deferred(&mut writer, batch, deferred)?;
        Ok(())
    }

    fn complete_at(
        store: &mut StateStore,
        cfg: &AppConfig,
        deferred: &[DocKey],
        now: i64,
    ) -> Result<()> {
        let id = store
            .state
            .pending
            .as_ref()
            .context("missing test intent")?
            .worker
            .id;
        commit_outcome(&cfg.paths.content_index, id, deferred)?;
        commit_marker(&cfg.paths.meta_index, id)?;
        store.finish_at(now)
    }

    fn commit_recovery_document(
        store: &mut StateStore,
        cfg: &AppConfig,
        volume: &VolumeInfo,
        meta: &FileMeta,
        text: &str,
    ) -> Result<()> {
        let batch = pending_for_volume(
            volume,
            vec![MetadataChange::Upsert(meta.clone())],
            Some(JournalCursor {
                journal_id: 47,
                last_usn: 100,
            }),
            false,
            cfg,
        );
        store.begin(batch.clone())?;
        {
            let index = content_index::open_or_create(Path::new(&cfg.paths.content_index))?;
            let mut writer = content_index::create_writer(
                &index,
                &content_index::WriterConfig {
                    heap_size_bytes: 20_000_000,
                    num_threads: 1,
                },
            )?;
            content_index::add_content_doc(
                &mut writer,
                &index.fields,
                &content_index::ContentDoc {
                    key: meta.key,
                    volume: meta.volume,
                    name: Some(meta.name.clone()),
                    path: meta.path.clone(),
                    ext: meta.ext.clone(),
                    size: meta.size,
                    created: meta.created,
                    modified: meta.modified,
                    flags: u64::from(meta.flags.bits()),
                    content_lang: None,
                    content: text.into(),
                },
            )?;
            content_index::commit_batch(&mut writer, batch.worker.id)?;
        }
        super::super::apply_metadata(cfg, &batch)?;
        store.finish()?;
        Ok(())
    }

    fn recovery_fixture(root: &Path) -> Result<(AppConfig, StateStore, VolumeInfo, FileMeta)> {
        let cfg = config(root);
        let mut store = StateStore::open(&cfg)?;
        let mut volume = volume("corrupt-index-volume");
        store.bind_volume(&mut volume)?;
        let key = DocKey::from_parts(volume.id, 0xabcd_0000_0000_1234);
        let meta = meta(key, "before-recovery.txt", 10);
        commit_recovery_document(&mut store, &cfg, &volume, &meta, "obsoletebody")?;
        let checkpoint = store.volume_mut(volume.id)?;
        checkpoint.needs_scan = false;
        checkpoint.catching_up = false;
        checkpoint.content_policy = Some(ContentPolicy::for_volume(&volume, &cfg));
        store.save()?;
        Ok((cfg, store, volume, meta))
    }

    fn assert_preserved_rebuild(
        store: &StateStore,
        cfg: &AppConfig,
        volume: &VolumeInfo,
        previous_generation: Uuid,
    ) -> Result<()> {
        assert_ne!(store.state.generation, previous_generation);
        assert_eq!(store.volume(volume.id)?.guid, volume.guid_path);
        assert!(store.volume(volume.id)?.cursor.is_none());
        assert!(store.volume(volume.id)?.needs_scan);
        assert!(store.volume(volume.id)?.catching_up);
        assert!(store.state.pending.is_none());
        assert!(store.state.deferred.is_empty());
        assert_eq!(store.state.retired_indices.len(), 2);
        for (path, expected_commit) in [
            (&cfg.paths.meta_index, store.state.meta_commit),
            (&cfg.paths.content_index, store.state.content_commit),
        ] {
            let index = tantivy::Index::open_in_dir(path)?;
            let reader = index
                .reader_builder()
                .reload_policy(tantivy::ReloadPolicy::Manual)
                .try_into()?;
            assert_eq!(reader.searcher().num_docs(), 0);
            let receipt = content_index::batch_receipt(&index)?.context("new seed receipt")?;
            assert!(receipt.complete);
            assert_eq!(Some(receipt.batch_id), store.state.completed_batch);
            assert_eq!(Some(receipt.commit_id), expected_commit);
        }
        Ok(())
    }

    fn archived_index<'a>(store: &'a StateStore, original: &Path) -> Result<&'a Path> {
        let prefix = original.with_extension("before-ingestion-v2-");
        let prefix = prefix
            .file_name()
            .context("archive prefix")?
            .to_string_lossy();
        store
            .state
            .retired_indices
            .iter()
            .map(Path::new)
            .find(|path| {
                path.file_name()
                    .is_some_and(|name| name.to_string_lossy().starts_with(prefix.as_ref()))
            })
            .context("preserved index directory")
    }

    #[test]
    fn corrupted_index_metadata_rebuilds_both_views_and_replays_original_identity() -> Result<()> {
        for content in [false, true] {
            for filename in ["meta.json", ".managed.json"] {
                let root = tempfile::tempdir()?.keep();
                let (cfg, mut store, volume, old) = recovery_fixture(&root)?;
                let generation = store.state.generation;
                // Existing pending/deferred work belongs to the damaged pair.
                // A full baseline must replace it, retaining its volume binding.
                let retry = meta(DocKey::from_parts(volume.id, 55), "held.txt", 1);
                store.state.deferred.push(DeferredFile {
                    meta: retry,
                    attempts: 3,
                    retry_at: 1_000,
                });
                store.begin(pending_for_volume(
                    &volume,
                    vec![MetadataChange::Delete(old.key)],
                    Some(JournalCursor {
                        journal_id: 47,
                        last_usn: 200,
                    }),
                    false,
                    &cfg,
                ))?;
                drop(store);
                let damaged = Path::new(if content {
                    &cfg.paths.content_index
                } else {
                    &cfg.paths.meta_index
                });
                let other = Path::new(if content {
                    &cfg.paths.meta_index
                } else {
                    &cfg.paths.content_index
                });
                let original_other_metadata = fs::read(other.join("meta.json"))?;
                let corrupt_bytes = br#"{"incomplete": ["#;
                atomic_write(&damaged.join(filename), corrupt_bytes)?;
                assert!(matches!(
                    tantivy::Index::open_in_dir(damaged),
                    Err(tantivy::TantivyError::DataCorruption(_))
                ));

                let mut recovered = StateStore::open(&cfg)?;
                assert_preserved_rebuild(&recovered, &cfg, &volume, generation)?;
                assert_eq!(
                    fs::read(archived_index(&recovered, damaged)?.join(filename))?,
                    corrupt_bytes
                );
                let other_archive = archived_index(&recovered, other)?;
                assert_eq!(
                    fs::read(other_archive.join("meta.json"))?,
                    original_other_metadata
                );
                let old_index = tantivy::Index::open_in_dir(other_archive)?;
                assert_eq!(old_index.reader()?.searcher().num_docs(), 1);
                drop(old_index);

                // Reconciliation and replay use the same full FRN rather than
                // creating a new identity or allowing archived body terms back.
                let current = meta(old.key, "after-recovery.txt", 20);
                for _ in 0..2 {
                    commit_recovery_document(
                        &mut recovered,
                        &cfg,
                        &volume,
                        &current,
                        "currentbody",
                    )?;
                }
                let index = content_index::open_or_create(Path::new(&cfg.paths.content_index))?;
                let reader = content_index::open_reader(&index)?;
                assert_eq!(reader.searcher().num_docs(), 1);
                assert_eq!(
                    content_index::read_file_meta(&index, &reader, old.key)?.map(|meta| meta.path),
                    Some(current.path.clone())
                );
                for (term, count) in [("obsoletebody", 0), ("currentbody", 1)] {
                    let query = tantivy::query::TermQuery::new(
                        tantivy::Term::from_field_text(index.fields.content, term),
                        tantivy::schema::IndexRecordOption::Basic,
                    );
                    assert_eq!(
                        reader
                            .searcher()
                            .search(&query, &tantivy::collector::Count)?,
                        count
                    );
                }
                let metadata = meta_index::open_or_create_index(Path::new(&cfg.paths.meta_index))?;
                assert_eq!(metadata.index.reader()?.searcher().num_docs(), 1);
                assert_eq!(
                    meta_index::file_meta(&metadata, old.key)?.map(|meta| meta.path),
                    Some(current.path)
                );
                assert!(recovered.volume(volume.id)?.needs_scan);
                assert!(recovered.volume(volume.id)?.catching_up);
            }
        }
        Ok(())
    }

    #[test]
    fn missing_committed_files_preserve_surviving_index_directories() -> Result<()> {
        for content in [false, true] {
            for missing_metadata in [false, true] {
                let root = tempfile::tempdir()?.keep();
                let (cfg, store, volume, _) = recovery_fixture(&root)?;
                let generation = store.state.generation;
                drop(store);
                let damaged = Path::new(if content {
                    &cfg.paths.content_index
                } else {
                    &cfg.paths.meta_index
                });
                let missing = if missing_metadata {
                    PathBuf::from("meta.json")
                } else {
                    let index = tantivy::Index::open_in_dir(damaged)?;
                    index
                        .load_metas()?
                        .segments
                        .iter()
                        .flat_map(|segment| segment.list_files())
                        .find(|path| path.extension().is_some_and(|ext| ext == "store"))
                        .context("committed store component")?
                };
                let original = fs::read(damaged.join(&missing))?;
                let retained = missing.with_extension("retained-for-recovery");
                fs::rename(damaged.join(&missing), damaged.join(&retained))?;
                if !missing_metadata {
                    // Receipt verification alone still succeeds, demonstrating
                    // why actual segment-reader preflight is necessary.
                    let index = tantivy::Index::open_in_dir(damaged)?;
                    assert!(content_index::batch_receipt(&index)?.is_some());
                    let error = index
                        .reader_builder()
                        .reload_policy(tantivy::ReloadPolicy::Manual)
                        .try_into()
                        .err()
                        .context("missing segment must reject the reader")?;
                    assert!(rebuildable_index_error(&error));
                }

                let recovered = StateStore::open(&cfg)?;
                assert_preserved_rebuild(&recovered, &cfg, &volume, generation)?;
                let archive = archived_index(&recovered, damaged)?;
                assert_eq!(fs::read(archive.join(&retained))?, original);
                assert!(!archive.join(&missing).try_exists()?);
                assert!(archive.join(".managed.json").try_exists()?);
            }
        }
        Ok(())
    }

    #[test]
    fn inaccessible_index_preflight_cannot_retire_a_damaged_peer() -> Result<()> {
        use tantivy::TantivyError;
        use tantivy::directory::error::{LockError, OpenReadError};

        for error in [
            TantivyError::OpenReadError(OpenReadError::wrap_io_error(
                std::io::Error::from(std::io::ErrorKind::PermissionDenied),
                PathBuf::from("meta.json"),
            )),
            TantivyError::LockFailure(LockError::LockBusy, None),
            TantivyError::IoError(Arc::new(std::io::Error::from(std::io::ErrorKind::TimedOut))),
            TantivyError::SystemError("reader thread unavailable".into()),
        ] {
            assert!(!rebuildable_index_error(&error));
            let root = tempfile::tempdir()?.keep();
            let (cfg, store, volume, _) = recovery_fixture(&root)?;
            let generation = store.state.generation;
            let checkpoint = fs::read(&store.path)?;
            let state_path = store.path.clone();
            drop(store);
            let metadata_path = Path::new(&cfg.paths.meta_index).join("meta.json");
            let original_metadata = fs::read(&metadata_path)?;
            let content_metadata = fs::read(Path::new(&cfg.paths.content_index).join("meta.json"))?;
            atomic_write(&metadata_path, b"{damaged")?;
            let mut visited = Vec::new();
            let failure = StateStore::open_with_index_probe(&cfg, |path, content| {
                visited.push(content);
                if content {
                    Err(error.clone().into())
                } else {
                    probe_index_receipt(path, content)
                }
            });
            assert!(failure.is_err());
            assert_eq!(visited, vec![false, true]);
            assert_eq!(fs::read(&state_path)?, checkpoint);
            assert_eq!(fs::read(&metadata_path)?, b"{damaged");
            assert_eq!(
                fs::read(Path::new(&cfg.paths.content_index).join("meta.json"))?,
                content_metadata
            );
            assert!(fs::read_dir(&root)?.all(|entry| {
                entry.is_ok_and(|entry| {
                    !entry
                        .file_name()
                        .to_string_lossy()
                        .contains("before-ingestion-v2")
                })
            }));
            // Once the original metadata and access are available again, this
            // exact checkpoint remains usable without an unnecessary rebuild.
            atomic_write(&metadata_path, &original_metadata)?;
            let reopened = StateStore::open(&cfg)?;
            assert_eq!(reopened.state.generation, generation);
            assert!(!reopened.volume(volume.id)?.needs_scan);
            assert!(reopened.state.retired_indices.is_empty());
        }
        Ok(())
    }

    #[test]
    fn byte_capacity_keeps_one_retry_admissible_and_shrinks_oversized_groups() -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut cfg = config(root.path());
        cfg.extract.max_bytes_per_file = u64::MAX;
        cfg.extract.max_chars_per_file = u64::MAX;
        let mut store = StateStore::open(&cfg)?;
        let mut volume = volume("byte-capacity-volume");
        store.bind_volume(&mut volume)?;
        let first_key = DocKey::from_parts(volume.id, 42);
        let mut first = meta(first_key, "long-first.txt", 1);
        first.path = Some(format!("X:\\{}", "深".repeat(20_000)));
        let mut second = first.clone();
        let second_key = DocKey::from_parts(volume.id, 43);
        second.key = second_key;
        second.name = "long-second.txt".into();

        let fresh = pending_for_volume(
            &volume,
            vec![MetadataChange::Upsert(first.clone())],
            Some(JournalCursor {
                journal_id: u64::MAX,
                last_usn: u64::MAX,
            }),
            false,
            &cfg,
        );
        // Model accumulated non-retry state without allocating many path
        // copies. The incoming intent fits, but its possible completed ledger
        // would not leave room to retry that same file afterward.
        store.state.retired_indices.push(String::new());
        let filler = MAX_STATE_BYTES - json_length(&store.state)? - (json_length(&fresh)? - 4) - 64;
        store.state.retired_indices[0].extend(std::iter::repeat_n('a', filler as usize));
        store.save()?;
        let persisted_bytes = fs::metadata(&store.path)?.len();
        {
            let mut raw_admission = store.state.clone();
            raw_admission.pending = Some(fresh.clone());
            assert!(json_length(&raw_admission)? <= MAX_STATE_BYTES);
        }
        let error = store.begin(fresh).unwrap_err();
        assert!(error.is::<DeferredCapacity>());
        assert!(store.state.pending.is_none());
        assert_eq!(fs::metadata(&store.path)?.len(), persisted_bytes);

        // A legitimately reserved ledger admits one long-file retry even when
        // the requested two-file group exceeds the available JSON budget.
        store.state.retired_indices[0].clear();
        store.state.deferred = vec![first, second]
            .into_iter()
            .map(|meta| DeferredFile {
                meta,
                attempts: u32::MAX,
                retry_at: i64::MAX,
            })
            .collect();
        let volumes = [volume];
        let whole = store
            .due_retry(&volumes, &cfg, i64::MAX, 2)
            .context("two-file retry")?;
        assert_eq!(whole.metadata.len(), 2);
        let mut one = whole.clone();
        one.metadata.truncate(1);
        one.worker.jobs.truncate(1);
        let filler = MAX_STATE_BYTES - json_length(&store.state)? - (json_length(&one)? - 4) - 256;
        store.state.retired_indices[0].extend(std::iter::repeat_n('a', filler as usize));
        assert!(json_length(&store.state)? - 4 + json_length(&whole)? > MAX_STATE_BYTES);
        let retry = store
            .due_retry(&volumes, &cfg, i64::MAX, 2)
            .context("reserved single retry")?;
        assert_eq!(retry.metadata.len(), 1);
        assert_eq!(retry.metadata[0].key(), first_key);
        assert_eq!(retry.worker.jobs.len(), 1);
        // Equal deadlines with different attempt histories must rotate before
        // byte admission too. Counter widths and reserved capacity are intact,
        // but the other long file must now receive the single available slot.
        store.state.deferred[0].attempts -= 1;
        let rotated = store
            .due_retry(&volumes, &cfg, i64::MAX, 2)
            .context("rotated reserved single retry")?;
        assert_eq!(rotated.metadata.len(), 1);
        assert_eq!(rotated.metadata[0].key(), second_key);
        assert_eq!(rotated.worker.jobs.len(), 1);
        reserve_retry_capacity(&store.state, &rotated)?;
        store.begin(rotated)?;
        assert_eq!(store.state.pending.as_ref().unwrap().metadata.len(), 1);
        assert_eq!(
            store.state.pending.as_ref().unwrap().metadata[0].key(),
            second_key
        );
        assert!(fs::metadata(&store.path)?.len() <= MAX_STATE_BYTES);
        Ok(())
    }

    #[test]
    fn directory_history_cannot_consume_reserved_existing_retry_space() -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut cfg = config(root.path());
        cfg.extract.max_bytes_per_file = u64::MAX;
        cfg.extract.max_chars_per_file = u64::MAX;
        let mut store = StateStore::open(&cfg)?;
        let mut volume = volume("directory-headroom-volume");
        store.bind_volume(&mut volume)?;
        let cursor = JournalCursor {
            journal_id: 7,
            last_usn: 100,
        };
        let checkpoint = store.volume_mut(volume.id)?;
        checkpoint.cursor = Some(cursor);
        checkpoint.needs_scan = false;
        checkpoint.catching_up = false;
        let key = DocKey::from_parts(volume.id, 42);
        let mut held = meta(key, "retry.txt", 10);
        held.path = Some(format!("X:\\{}retry.txt", "parent\\".repeat(512)));
        store.state.deferred.push(DeferredFile {
            meta: held.clone(),
            attempts: 1,
            retry_at: 1000,
        });
        let largest = largest_single_retry(&held)?;
        let retry_bytes = json_length(&largest)?;
        let ancestry = format!("x:\\{}", "directory\\".repeat(1024));
        let history = DirectoryRepairCheckpoint {
            from: cursor,
            through: JournalCursor {
                last_usn: 200,
                ..cursor
            },
            paths: vec![format!("{ancestry}first"), format!("{ancestry}last")],
            discover_paths: Vec::new(),
        };
        let with_history = |state: &Checkpoints| {
            let mut proposed = state.clone();
            let volume = proposed
                .volumes
                .iter_mut()
                .find(|v| v.id == volume.id)
                .unwrap();
            volume.catching_up = true;
            volume.directory_repair = Some(history.clone());
            proposed
        };
        // Model a near-limit checkpoint without allocating hundreds of long
        // file paths. The original state retains more than one retry's space;
        // the proposed history fits but would leave less than that retry needs.
        store.state.retired_indices.push(String::new());
        let original_bytes = json_length(&store.state)?;
        let growth = json_length(&with_history(&store.state))? - original_bytes;
        assert!(growth > retry_bytes);
        let filler = MAX_STATE_BYTES - original_bytes - growth - retry_bytes / 2;
        store.state.retired_indices[0].extend(std::iter::repeat_n('a', filler as usize));
        reserve_retry_capacity(&store.state, &largest)?;
        store.save()?;
        let before = fs::read(&store.path)?;
        let retry = store
            .due_retry(std::slice::from_ref(&volume), &cfg, 1000, 1)
            .context("original retry must remain admissible")?;
        {
            let mut raw_admission = with_history(&store.state);
            validate_state(&raw_admission)?;
            assert!(json_length(&raw_admission)? <= MAX_STATE_BYTES);
            raw_admission.pending = Some(retry);
            assert!(json_length(&raw_admission)? > MAX_STATE_BYTES);
        }
        let error = store
            .begin_directory_repair(volume.id, history, &[])
            .unwrap_err();
        assert!(error.is::<DeferredCapacity>(), "{error:#}");
        assert_eq!(serde_json::to_vec(&store.state)?, before);
        assert_eq!(fs::read(&store.path)?, before);
        let retry = store
            .due_retry(std::slice::from_ref(&volume), &cfg, 1000, 1)
            .context("rejected history consumed retry capacity")?;
        assert_eq!(retry.metadata.len(), 1);
        assert_eq!(retry.metadata[0].key(), key);
        assert!(retry.next_cursor.is_none());
        store.begin(retry)?;
        complete_at(&mut store, &cfg, &[], 1000)?;
        assert!(store.state.deferred.is_empty());
        assert!(store.state.pending.is_none());
        assert_eq!(store.volume(volume.id)?.cursor, Some(cursor));
        assert!(store.volume(volume.id)?.directory_repair.is_none());
        Ok(())
    }

    fn copy_index_snapshot(source: &Path, target: &Path) -> Result<()> {
        fs::create_dir_all(target)?;
        for entry in fs::read_dir(source)? {
            let entry = entry?;
            let destination = target.join(entry.file_name());
            if entry.file_type()?.is_dir() {
                copy_index_snapshot(&entry.path(), &destination)?;
            } else {
                ensure!(
                    entry.file_type()?.is_file(),
                    "unexpected snapshot file type"
                );
                fs::copy(entry.path(), destination)?;
            }
        }
        Ok(())
    }

    #[test]
    fn content_selection_distinguishes_automatic_and_explicit_metadata_only_volumes() -> Result<()>
    {
        let volume = volume("policy-volume");
        let mut cfg = AppConfig::default();
        assert!(ContentPolicy::for_volume(&volume, &cfg).enabled);
        cfg.volumes = vec!["X:\\".into()];
        assert!(!ContentPolicy::for_volume(&volume, &cfg).enabled);
        cfg.content_index_volumes = vec!["Y:\\".into()];
        assert!(!ContentPolicy::for_volume(&volume, &cfg).enabled);
        cfg.content_index_volumes = vec!["x:\\".into()];
        let enabled = ContentPolicy::for_volume(&volume, &cfg);
        assert!(enabled.enabled);
        cfg.extract.max_bytes_per_file += 1;
        assert_ne!(ContentPolicy::for_volume(&volume, &cfg), enabled);
        let different_bytes = ContentPolicy::for_volume(&volume, &cfg);
        cfg.extract.max_chars_per_file += 1;
        assert_ne!(ContentPolicy::for_volume(&volume, &cfg), different_bytes);

        let old: VolumeCheckpoint = serde_json::from_value(serde_json::json!({
            "guid": "policy-volume", "id": 1, "cursor": null,
            "needs_scan": false, "catching_up": false
        }))?;
        assert!(
            old.content_policy.is_none(),
            "old coverage must not be guessed"
        );
        Ok(())
    }

    #[test]
    fn event_replay_coalesces_all_mutations_without_losing_ntfs_generations() -> Result<()> {
        let old_key = DocKey::from_parts(1, 0x0001_0000_0000_000a);
        let new_key = DocKey::from_parts(1, 0x0002_0000_0000_000a);
        let other = DocKey::from_parts(1, 11);
        let renamed = meta(other, "renamed.txt", 40);
        let events = vec![
            FileEvent::Created(meta(old_key, "old.txt", 10)),
            FileEvent::Modified(meta(old_key, "old.txt", 30)),
            FileEvent::Deleted(old_key),
            FileEvent::Created(meta(new_key, "new.txt", 50)),
            FileEvent::Created(meta(other, "before.txt", 20)),
            FileEvent::Renamed {
                from: other,
                to: renamed.clone(),
            },
            FileEvent::AttributesChanged(renamed.clone()),
        ];
        let got = event_changes(&events)?;
        assert_eq!(got, event_changes(&[events.clone(), events].concat())?);
        assert_eq!(got.len(), 3);
        assert!(got.contains(&MetadataChange::Delete(old_key)));
        assert!(got.contains(&MetadataChange::Upsert(meta(new_key, "new.txt", 50))));
        assert!(got.contains(&MetadataChange::Upsert(renamed)));
        assert!(event_changes(&[FileEvent::RescanRequired { doc: other }]).is_err());
        Ok(())
    }

    #[test]
    fn deferred_outcome_replays_across_both_commit_windows_and_retries_independently() -> Result<()>
    {
        for metadata_committed in [false, true] {
            let root = tempfile::tempdir()?;
            let cfg = config(root.path());
            let mut store = StateStore::open(&cfg)?;
            let mut vol = volume("deferred-crash-volume");
            store.bind_volume(&mut vol)?;
            let start = JournalCursor {
                journal_id: 31,
                last_usn: 100,
            };
            let next = JournalCursor {
                last_usn: 500,
                ..start
            };
            store.volume_mut(vol.id)?.cursor = Some(start);
            store.volume_mut(vol.id)?.needs_scan = false;
            store.volume_mut(vol.id)?.catching_up = false;
            store.save()?;
            let generation = store.state.generation;
            let key = DocKey::from_parts(vol.id, 42);
            let pending = make_pending(
                vol.id,
                vec![MetadataChange::Upsert(meta(key, "blocked.txt", 90))],
                Some(next),
                false,
                &cfg,
            );
            let batch_id = pending.worker.id;
            store.begin(pending)?;
            commit_outcome(&cfg.paths.content_index, batch_id, &[key])?;
            if metadata_committed {
                commit_marker(&cfg.paths.meta_index, batch_id)?;
            }
            drop(store);

            let mut replay = StateStore::open(&cfg)?;
            assert_eq!(replay.state.generation, generation);
            assert_eq!(replay.volume(vol.id)?.cursor, Some(start));
            assert_eq!(replay.state.pending.as_ref().unwrap().worker.id, batch_id);
            assert!(replay.state.deferred.is_empty());
            if !metadata_committed {
                assert!(replay.finish_at(1000).is_err());
            }
            // Replay republishes both physical commits, while the durable
            // batch identity and the resulting obligation remain singular.
            complete_at(&mut replay, &cfg, &[key], 1000)?;
            assert_eq!(replay.volume(vol.id)?.cursor, Some(next));
            assert!(replay.state.pending.is_none());
            assert_eq!(replay.state.deferred.len(), 1);
            assert_eq!(replay.state.deferred[0].meta.key, key);
            assert_eq!(replay.state.deferred[0].attempts, 1);
            assert_eq!(replay.state.deferred[0].retry_at, 1005);
            drop(replay);

            let mut replay = StateStore::open(&cfg)?;
            assert_eq!(replay.state.generation, generation);
            assert!(replay.state.retired_indices.is_empty());
            assert_eq!(replay.state.deferred.len(), 1);
            let later = JournalCursor {
                last_usn: 700,
                ..start
            };
            replay.begin(make_pending(
                vol.id,
                vec![MetadataChange::Upsert(meta(
                    DocKey::from_parts(vol.id, 43),
                    "healthy.txt",
                    30,
                ))],
                Some(later),
                false,
                &cfg,
            ))?;
            complete_at(&mut replay, &cfg, &[], 1001)?;
            assert_eq!(replay.volume(vol.id)?.cursor, Some(later));
            assert_eq!(replay.state.deferred.len(), 1);
            assert!(
                replay
                    .due_retry(std::slice::from_ref(&vol), &cfg, 1004, 128)
                    .is_none()
            );
            assert!(replay.due_retry(&[], &cfg, 1005, 128).is_none());
            assert!(
                replay
                    .due_retry(std::slice::from_ref(&vol), &cfg, 1005, 0)
                    .is_none()
            );
            let retry = replay
                .due_retry(std::slice::from_ref(&vol), &cfg, 1005, 128)
                .unwrap();
            assert!(retry.retry);
            assert_eq!(retry.metadata.len(), 1);
            assert!(retry.next_cursor.is_none());
            replay.begin(retry)?;
            complete_at(&mut replay, &cfg, &[key], 1005)?;
            assert_eq!(replay.state.deferred[0].attempts, 2);
            assert_eq!(replay.state.deferred[0].retry_at, 1015);
            assert_eq!(replay.volume(vol.id)?.cursor, Some(later));
            drop(replay);

            let mut replay = StateStore::open(&cfg)?;
            let retry = replay
                .due_retry(std::slice::from_ref(&vol), &cfg, 1015, 128)
                .unwrap();
            replay.begin(retry)?;
            complete_at(&mut replay, &cfg, &[], 1015)?;
            assert!(replay.state.deferred.is_empty());
            assert_eq!(replay.volume(vol.id)?.cursor, Some(later));
        }
        Ok(())
    }

    fn exercise_budgeted_retry_tail(slow_attempts: u32, tail_attempts: u32) -> Result<()> {
        const SLOW_FILES: usize = 6;
        let root = tempfile::tempdir()?;
        let cfg = config(root.path());
        let mut store = StateStore::open(&cfg)?;
        let mut vol = volume("budgeted-retry-volume");
        store.bind_volume(&mut vol)?;
        let start = JournalCursor {
            journal_id: 31,
            last_usn: 100,
        };
        let next = JournalCursor {
            last_usn: 500,
            ..start
        };
        let checkpoint = store.volume_mut(vol.id)?;
        checkpoint.cursor = Some(start);
        checkpoint.needs_scan = false;
        checkpoint.catching_up = false;
        store.save()?;
        let generation = store.state.generation;
        let keys: Vec<_> = (1..=SLOW_FILES as u64 + 1)
            .map(|file| DocKey::from_parts(vol.id, file))
            .collect();
        let healthy = keys[SLOW_FILES];
        let changes = keys
            .iter()
            .map(|key| {
                MetadataChange::Upsert(meta(*key, &format!("retry{}.txt", key.file_id()), 1))
            })
            .collect();
        store.begin(pending_for_volume(&vol, changes, Some(next), false, &cfg))?;
        complete_at(&mut store, &cfg, &keys, 1000)?;
        // Model both a fresh cohort and older retries whose different histories
        // now share the capped backoff deadline. Every counter stays durable.
        for retry in &mut store.state.deferred {
            retry.attempts = if retry.meta.key == healthy {
                tail_attempts
            } else {
                slow_attempts
            };
            retry.retry_at = 1000 + retry_delay(slow_attempts.max(tail_attempts));
        }
        store.save()?;

        for attempt in 0..2 {
            drop(store);
            store = StateStore::open(&cfg)?;
            assert_eq!(store.state.generation, generation);
            let now = store.state.deferred[0].retry_at;
            let retry = store
                .due_retry(std::slice::from_ref(&vol), &cfg, now, keys.len())
                .context("budgeted retry must remain admissible")?;
            assert!(retry.retry);
            assert!(retry.next_cursor.is_none());
            assert!(retry.worker.reset_volumes.is_empty());
            let order: Vec<_> = retry.metadata.iter().map(MetadataChange::key).collect();
            assert_eq!(order.len(), keys.len());
            assert_eq!(
                order.iter().copied().collect::<BTreeSet<_>>().len(),
                keys.len()
            );
            let batch_id = retry.worker.id;
            store.begin(retry)?;
            // A crash after admission must replay the exact admitted order;
            // rotation changes only a later, newly admitted retry attempt.
            drop(store);
            store = StateStore::open(&cfg)?;
            assert_eq!(store.state.generation, generation);
            let durable = store.state.pending.as_ref().context("durable retry")?;
            assert_eq!(durable.worker.id, batch_id);
            assert!(
                durable
                    .worker
                    .jobs
                    .iter()
                    .all(|job| job.operation == JobOperation::Reconcile)
            );
            assert_eq!(
                durable
                    .worker
                    .jobs
                    .iter()
                    .map(|job| DocKey::from_parts(job.volume_id, job.file_id))
                    .collect::<Vec<_>>(),
                order
            );
            // Six 30-second failed captures exhaust the worker's soft budget.
            // The healthy file succeeds quickly only if admitted before the
            // sixth slow capture; otherwise its unstarted obligation defers.
            let mut slow_captures = 0;
            let mut healthy_started = false;
            let mut deferred = Vec::new();
            for job in &durable.worker.jobs {
                let key = DocKey::from_parts(job.volume_id, job.file_id);
                if key == healthy && slow_captures < SLOW_FILES {
                    healthy_started = true;
                } else {
                    if key != healthy {
                        slow_captures += 1;
                    }
                    deferred.push(key);
                }
            }
            assert_eq!(slow_captures, SLOW_FILES);
            assert_eq!(healthy_started, attempt == 1);
            deferred.sort_unstable();
            complete_at(&mut store, &cfg, &deferred, now + 180)?;
            assert_eq!(store.volume(vol.id)?.cursor, Some(next));
            assert_eq!(store.state.completed_batch, Some(batch_id));
            assert_eq!(store.state.deferred.len(), keys.len() - attempt);
        }
        drop(store);
        let store = StateStore::open(&cfg)?;
        assert_eq!(store.state.generation, generation);
        assert_eq!(store.volume(vol.id)?.cursor, Some(next));
        assert_eq!(store.state.deferred.len(), SLOW_FILES);
        assert!(
            store
                .state
                .deferred
                .iter()
                .all(|retry| retry.meta.key != healthy && retry.attempts == slow_attempts + 2)
        );
        Ok(())
    }

    #[test]
    fn retry_budget_rotation_reaches_a_tail_file_after_restart() -> Result<()> {
        exercise_budgeted_retry_tail(1, 1)
    }

    #[test]
    fn last_lease_releases_the_lock_while_a_duplicate_descriptor_survives() -> Result<()> {
        let root = tempfile::tempdir()?;
        let cfg = config(root.path());
        let store = StateStore::open(&cfg)?;
        let lease = store.mutation_lease();
        // A child spawned anywhere in the process between fork and exec holds
        // a duplicate of this descriptor (one open file description, one
        // lock). try_clone makes the same kind of duplicate deterministically.
        let inherited = lease.0.try_clone()?;
        drop(store);
        assert!(
            StateStore::open(&cfg).is_err(),
            "an outstanding mutation lease must keep owning the state"
        );
        drop(lease);
        let reopened = StateStore::open(&cfg)
            .context("the last lease must release the lock even while a duplicate survives")?;
        drop(reopened);
        drop(inherited);
        Ok(())
    }

    #[test]
    fn retry_budget_rotation_reaches_mixed_attempt_tail_after_backoff_caps() -> Result<()> {
        // Both histories have a 300-second delay, and both become one larger
        // every time the worker defers them. Rotating separate attempt-count
        // groups would keep all six slower keys ahead of the healthy tail.
        exercise_budgeted_retry_tail(8, 9)
    }

    #[test]
    fn retry_rotation_preserves_oldest_volume_and_deadline_before_count_admission() -> Result<()> {
        let root = tempfile::tempdir()?;
        let cfg = config(root.path());
        let mut store = StateStore::open(&cfg)?;
        let mut first = volume("first-retry-volume");
        let mut second = volume("second-retry-volume");
        store.bind_volume(&mut first)?;
        store.bind_volume(&mut second)?;
        let older = DocKey::from_parts(first.id, 99);
        let oldest = DocKey::from_parts(second.id, 1);
        store.state.deferred = (1..=4)
            .map(|file| DeferredFile {
                meta: meta(DocKey::from_parts(first.id, file), "retry.txt", 1),
                attempts: 2,
                retry_at: 1000,
            })
            .chain([
                DeferredFile {
                    meta: meta(older, "older.txt", 1),
                    attempts: u32::MAX,
                    retry_at: 900,
                },
                DeferredFile {
                    meta: meta(oldest, "oldest.txt", 1),
                    attempts: 3,
                    retry_at: 899,
                },
            ])
            .collect();
        store.save()?;
        let retry = store
            .due_retry(&[first.clone(), second.clone()], &cfg, 1000, 3)
            .context("oldest volume retry")?;
        assert_eq!(retry.volume, second.id);
        assert_eq!(retry.metadata.len(), 1);
        assert_eq!(retry.metadata[0].key(), oldest);

        let retry = store
            .due_retry(std::slice::from_ref(&first), &cfg, 1000, 3)
            .context("rotated count-limited retry")?;
        assert_eq!(retry.volume, first.id);
        assert_eq!(
            retry
                .metadata
                .iter()
                .map(MetadataChange::key)
                .collect::<Vec<_>>(),
            vec![
                older,
                DocKey::from_parts(first.id, 2),
                DocKey::from_parts(first.id, 3),
            ]
        );
        assert_eq!(retry.worker.jobs.len(), 3);
        assert!(retry.next_cursor.is_none());
        store.begin(retry)?;
        assert!(store.due_retry(&[first, second], &cfg, 1000, 3).is_none());
        Ok(())
    }

    #[test]
    fn retry_capacity_rejects_new_intent_before_blocking_existing_recovery() -> Result<()> {
        let root = tempfile::tempdir()?;
        let cfg = config(root.path());
        let mut store = StateStore::open(&cfg)?;
        let mut vol = volume("retry-capacity-volume");
        store.bind_volume(&mut vol)?;
        let cursor = JournalCursor {
            journal_id: 31,
            last_usn: 100,
        };
        store.volume_mut(vol.id)?.cursor = Some(cursor);
        store.state.deferred = (1..=MAX_DEFERRED_FILES as u64)
            .map(|id| DeferredFile {
                meta: meta(DocKey::from_parts(vol.id, id), &format!("held{id}.txt"), 20),
                attempts: 1,
                retry_at: 1000,
            })
            .collect();
        store.save()?;
        let before = fs::read(&store.path)?;
        let new = make_pending(
            vol.id,
            vec![MetadataChange::Upsert(meta(
                DocKey::from_parts(vol.id, 10_000),
                "new.txt",
                20,
            ))],
            Some(JournalCursor {
                last_usn: 200,
                ..cursor
            }),
            false,
            &cfg,
        );
        let error = store.begin(new.clone()).unwrap_err();
        assert!(error.is::<DeferredCapacity>(), "{error:#}");
        assert!(store.state.pending.is_none());
        assert_eq!(store.volume(vol.id)?.cursor, Some(cursor));
        assert_eq!(fs::read(&store.path)?, before);
        // Incomplete scan/backlog flags cannot forbid capacity recovery. This
        // admitted retry consumes no USN and frees room for the rejected event.
        let retry = store
            .due_retry(std::slice::from_ref(&vol), &cfg, 1000, 128)
            .unwrap();
        assert_eq!(retry.worker.jobs.len(), 128);
        store.begin(retry)?;
        complete_at(&mut store, &cfg, &[], 1000)?;
        assert_eq!(store.state.deferred.len(), MAX_DEFERRED_FILES - 128);
        assert_eq!(store.volume(vol.id)?.cursor, Some(cursor));
        store.begin(new)?;
        complete_at(&mut store, &cfg, &[], 1001)?;
        assert_eq!(store.volume(vol.id)?.cursor.unwrap().last_usn, 200);
        Ok(())
    }

    #[test]
    fn unavailable_retry_capacity_becomes_durable_full_volume_reconciliation() -> Result<()> {
        let root = tempfile::tempdir()?;
        let cfg = config(root.path());
        let mut store = StateStore::open(&cfg)?;
        let mut unavailable = volume("unavailable-capacity-volume");
        let mut active = volume("active-capacity-volume");
        let mut unaffected = volume("unaffected-capacity-volume");
        for volume in [&mut unavailable, &mut active, &mut unaffected] {
            store.bind_volume(volume)?;
            let checkpoint = store.volume_mut(volume.id)?;
            checkpoint.cursor = Some(JournalCursor {
                journal_id: 31,
                last_usn: 100,
            });
            checkpoint.needs_scan = false;
            checkpoint.catching_up = false;
        }
        let cursor = store.volume(active.id)?.cursor.unwrap();
        store.state.deferred = (1..MAX_DEFERRED_FILES as u64)
            .map(|id| DeferredFile {
                meta: meta(DocKey::from_parts(unavailable.id, id), "offline.txt", 20),
                attempts: 1,
                retry_at: 1000,
            })
            .collect();
        let active_retry = meta(DocKey::from_parts(active.id, 2000), "activeheld.txt", 30);
        store.state.deferred.push(DeferredFile {
            meta: active_retry.clone(),
            attempts: 4,
            retry_at: 2000,
        });
        store.save()?;
        let generation = store.state.generation;
        let receipts = (
            store.state.completed_batch,
            store.state.meta_commit,
            store.state.content_commit,
        );
        let new = make_pending(
            active.id,
            vec![MetadataChange::Upsert(meta(
                DocKey::from_parts(active.id, 2001),
                "activefresh.txt",
                40,
            ))],
            Some(JournalCursor {
                last_usn: 200,
                ..cursor
            }),
            false,
            &cfg,
        );
        assert!(
            store
                .begin(new.clone())
                .unwrap_err()
                .is::<DeferredCapacity>()
        );
        assert!(store.state.pending.is_none());

        let selected = BTreeSet::from([active.id]);
        assert_eq!(
            store.reclaim_unavailable_retries(&selected)?,
            MAX_DEFERRED_FILES - 1
        );
        assert_eq!(store.state.deferred.len(), 1);
        assert_eq!(store.state.deferred[0].meta, active_retry);
        assert_eq!(store.state.deferred[0].attempts, 4);
        assert_eq!(store.state.deferred[0].retry_at, 2000);
        assert!(store.volume(unavailable.id)?.needs_scan);
        assert!(store.volume(unavailable.id)?.catching_up);
        assert_eq!(store.volume(unavailable.id)?.cursor, Some(cursor));
        for id in [active.id, unaffected.id] {
            assert!(!store.volume(id)?.needs_scan);
            assert!(!store.volume(id)?.catching_up);
            assert_eq!(store.volume(id)?.cursor, Some(cursor));
        }
        assert_eq!(
            (
                store.state.completed_batch,
                store.state.meta_commit,
                store.state.content_commit,
            ),
            receipts
        );
        let persisted = fs::read(&store.path)?;
        assert_eq!(store.reclaim_unavailable_retries(&selected)?, 0);
        assert_eq!(fs::read(&store.path)?, persisted);
        drop(store);

        let mut store = StateStore::open(&cfg)?;
        assert_eq!(store.state.generation, generation);
        assert!(store.state.retired_indices.is_empty());
        assert!(store.volume(unavailable.id)?.needs_scan);
        assert!(store.volume(unavailable.id)?.catching_up);
        assert_eq!(store.volume(unavailable.id)?.cursor, Some(cursor));
        assert_eq!(store.state.deferred[0].meta, active_retry);
        store.begin(new)?;
        complete_at(&mut store, &cfg, &[], 1001)?;
        assert_eq!(store.volume(active.id)?.cursor.unwrap().last_usn, 200);
        assert_eq!(store.state.deferred.len(), 1);

        // Discovery can succeed with no selected volume at all. The same
        // transfer must run before the scanner's empty-volume early return.
        assert_eq!(store.reclaim_unavailable_retries(&BTreeSet::new())?, 1);
        assert!(store.state.deferred.is_empty());
        assert!(store.volume(active.id)?.needs_scan);
        assert!(store.volume(active.id)?.catching_up);
        assert_eq!(store.volume(active.id)?.cursor.unwrap().last_usn, 200);
        assert!(!store.volume(unaffected.id)?.needs_scan);
        Ok(())
    }

    #[test]
    fn unavailable_retry_reclamation_cannot_overtake_failed_save_or_pending_intent() -> Result<()> {
        let root = tempfile::tempdir()?;
        let cfg = config(root.path());
        let mut store = StateStore::open(&cfg)?;
        let mut unavailable = volume("unavailable-transaction-volume");
        let mut active = volume("active-transaction-volume");
        store.bind_volume(&mut unavailable)?;
        store.bind_volume(&mut active)?;
        let cursor = JournalCursor {
            journal_id: 31,
            last_usn: 100,
        };
        let checkpoint = store.volume_mut(unavailable.id)?;
        checkpoint.cursor = Some(cursor);
        checkpoint.needs_scan = false;
        checkpoint.catching_up = false;
        store.state.deferred.push(DeferredFile {
            meta: meta(DocKey::from_parts(unavailable.id, 42), "retained.txt", 10),
            attempts: 3,
            retry_at: 1000,
        });
        store.save()?;
        let state_path = store.path.clone();
        let persisted = fs::read(&state_path)?;
        let before = serde_json::to_vec(&store.state)?;
        let blocked_parent = root.path().join("checkpoint-parent-file");
        fs::write(&blocked_parent, b"cannot contain a checkpoint")?;
        store.path = blocked_parent.join("ingestion.json");
        let selected = BTreeSet::from([active.id]);
        assert!(store.reclaim_unavailable_retries(&selected).is_err());
        assert_eq!(serde_json::to_vec(&store.state)?, before);
        assert_eq!(fs::read(&state_path)?, persisted);
        store.path = state_path;

        let pending = make_pending(active.id, Vec::new(), None, false, &cfg);
        store.begin(pending)?;
        let persisted = fs::read(&store.path)?;
        let before = serde_json::to_vec(&store.state)?;
        let error = store.reclaim_unavailable_retries(&selected).unwrap_err();
        assert!(format!("{error:#}").contains("durable pending work must finish"));
        assert_eq!(serde_json::to_vec(&store.state)?, before);
        assert_eq!(fs::read(&store.path)?, persisted);

        complete_at(&mut store, &cfg, &[], 1001)?;
        assert_eq!(store.reclaim_unavailable_retries(&selected)?, 1);
        assert!(store.state.deferred.is_empty());
        assert!(store.volume(unavailable.id)?.needs_scan);
        assert!(store.volume(unavailable.id)?.catching_up);
        assert_eq!(store.volume(unavailable.id)?.cursor, Some(cursor));
        Ok(())
    }

    #[test]
    fn version_two_upgrade_preserves_bound_volume_and_physical_checkpoints() -> Result<()> {
        let root = tempfile::tempdir()?;
        let cfg = config(root.path());
        let mut store = StateStore::open(&cfg)?;
        let mut vol = volume("upgrade-volume");
        store.bind_volume(&mut vol)?;
        let cursor = JournalCursor {
            journal_id: 31,
            last_usn: 700,
        };
        store.volume_mut(vol.id)?.cursor = Some(cursor);
        store.volume_mut(vol.id)?.needs_scan = false;
        store.save()?;
        let generation = store.state.generation;
        let content_commit = store.state.content_commit;
        let meta_commit = store.state.meta_commit;
        let mut old = serde_json::to_value(&store.state)?;
        old["version"] = 2.into();
        old.as_object_mut().unwrap().remove("deferred");
        atomic_write(&store.path, &serde_json::to_vec(&old)?)?;
        drop(store);
        let reopened = StateStore::open(&cfg)?;
        assert_eq!(reopened.state.version, STATE_VERSION);
        assert_eq!(reopened.state.generation, generation);
        assert_eq!(reopened.state.content_commit, content_commit);
        assert_eq!(reopened.state.meta_commit, meta_commit);
        assert_eq!(reopened.volume(vol.id)?.cursor, Some(cursor));
        assert!(!reopened.volume(vol.id)?.needs_scan);
        assert!(reopened.state.deferred.is_empty());
        assert!(reopened.state.retired_indices.is_empty());
        let disk: serde_json::Value = serde_json::from_slice(&fs::read(&reopened.path)?)?;
        assert_eq!(disk["version"], STATE_VERSION);
        Ok(())
    }

    #[test]
    fn unowned_deferred_outcome_cannot_publish_a_checkpoint() -> Result<()> {
        let root = tempfile::tempdir()?;
        let cfg = config(root.path());
        let mut store = StateStore::open(&cfg)?;
        let mut vol = volume("invalid-outcome-volume");
        store.bind_volume(&mut vol)?;
        let key = DocKey::from_parts(vol.id, 42);
        store.begin(make_pending(
            vol.id,
            vec![MetadataChange::Upsert(meta(key, "owned.txt", 90))],
            Some(JournalCursor {
                journal_id: 31,
                last_usn: 500,
            }),
            false,
            &cfg,
        ))?;
        let error =
            complete_at(&mut store, &cfg, &[DocKey::from_parts(vol.id, 43)], 1000).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("outside the durable reconciliation batch")
        );
        assert!(store.state.pending.is_some());
        assert!(store.state.deferred.is_empty());
        assert!(store.volume(vol.id)?.cursor.is_none());
        Ok(())
    }

    #[test]
    fn checkpoint_waits_for_complete_transaction_and_replays_identical_intent() -> Result<()> {
        let root = tempfile::tempdir()?;
        let cfg = config(root.path());
        let mut store = StateStore::open(&cfg)?;
        let mut vol = volume("volume-a");
        store.bind_volume(&mut vol)?;
        let start = JournalCursor {
            journal_id: 31,
            last_usn: 100,
        };
        store.volume_mut(vol.id)?.cursor = Some(start);
        store.volume_mut(vol.id)?.needs_scan = false;
        store.save()?;
        let next = JournalCursor {
            journal_id: 31,
            last_usn: 500,
        };
        let key = DocKey::from_parts(vol.id, 0xabcd_0000_0000_002a);
        store.begin(make_pending(
            vol.id,
            vec![MetadataChange::Upsert(meta(key, "a.txt", 90))],
            Some(next),
            false,
            &cfg,
        ))?;
        let batch_id = store.state.pending.as_ref().unwrap().worker.id;
        assert_eq!(store.volume(vol.id)?.cursor, Some(start));
        // A second service cannot race the journal state or its temporary file.
        assert!(StateStore::open(&cfg).is_err());
        drop(store);

        let mut replay = StateStore::open(&cfg)?;
        assert_eq!(replay.volume(vol.id)?.cursor, Some(start));
        let pending = replay.state.pending.as_ref().unwrap();
        assert_eq!(pending.worker.id, batch_id);
        assert_eq!(pending.worker.jobs[0].file_id, key.file_id());
        assert_eq!(pending.metadata[0].key(), key);
        // An admitted job or a content-only commit is not a completed batch.
        assert!(replay.finish().is_err());
        commit_marker(&cfg.paths.content_index, batch_id)?;
        assert!(replay.finish().is_err());
        assert_eq!(replay.volume(vol.id)?.cursor, Some(start));
        commit_marker(&cfg.paths.meta_index, batch_id)?;
        replay.finish()?;
        drop(replay);
        let completed = StateStore::open(&cfg)?;
        assert!(completed.state.pending.is_none());
        assert_eq!(completed.volume(vol.id)?.cursor, Some(next));
        assert_eq!(completed.state.completed_batch, Some(batch_id));
        Ok(())
    }

    #[test]
    fn pending_commit_tokens_preserve_only_reachable_split_commit_states() -> Result<()> {
        for (content_pending, meta_pending, preserve) in [
            (false, false, true),
            (true, false, true),
            (true, true, true),
            (false, true, false),
        ] {
            let root = tempfile::tempdir()?;
            let cfg = config(root.path());
            let mut store = StateStore::open(&cfg)?;
            let mut vol = volume("split-commit-volume");
            store.bind_volume(&mut vol)?;
            let previous = JournalCursor {
                journal_id: 41,
                last_usn: 100,
            };
            store.volume_mut(vol.id)?.cursor = Some(previous);
            store.volume_mut(vol.id)?.needs_scan = false;
            let pending = make_pending(
                vol.id,
                Vec::new(),
                Some(JournalCursor {
                    last_usn: 200,
                    ..previous
                }),
                true,
                &cfg,
            );
            let pending_id = pending.worker.id;
            let generation = store.state.generation;
            store.begin(pending)?;
            if content_pending {
                commit_marker(&cfg.paths.content_index, pending_id)?;
            }
            if meta_pending {
                commit_marker(&cfg.paths.meta_index, pending_id)?;
            }
            drop(store);
            let recovered = StateStore::open(&cfg)?;
            if preserve {
                assert_eq!(recovered.state.generation, generation);
                assert_eq!(recovered.volume(vol.id)?.cursor, Some(previous));
                assert_eq!(
                    recovered.state.pending.as_ref().unwrap().worker.id,
                    pending_id
                );
                // Even P/P is replayed: its commit payload cannot stand in for
                // a successful worker acknowledgement and durable checkpoint.
            } else {
                assert_ne!(recovered.state.generation, generation);
                assert!(recovered.state.pending.is_none());
                assert!(recovered.volume(vol.id)?.cursor.is_none());
                assert!(recovered.volume(vol.id)?.needs_scan);
                assert_eq!(recovered.state.retired_indices.len(), 2);
            }
        }
        Ok(())
    }

    #[test]
    fn same_generation_index_restore_cannot_keep_a_newer_journal_checkpoint() -> Result<()> {
        for restore_content in [true, false] {
            let root = tempfile::tempdir()?;
            let cfg = config(root.path());
            let mut store = StateStore::open(&cfg)?;
            let mut vol = volume("restored-index-volume");
            store.bind_volume(&mut vol)?;
            let key = DocKey::from_parts(vol.id, 0xabcd_0000_0000_1234);
            let old = meta(key, "deleted-before-restore.txt", 10);
            let indexed = make_pending(
                vol.id,
                vec![MetadataChange::Upsert(old.clone())],
                Some(JournalCursor {
                    journal_id: 29,
                    last_usn: 100,
                }),
                false,
                &cfg,
            );
            store.begin(indexed.clone())?;
            {
                let index = content_index::open_or_create(Path::new(&cfg.paths.content_index))?;
                let mut writer = content_index::create_writer(
                    &index,
                    &content_index::WriterConfig {
                        heap_size_bytes: 20_000_000,
                        num_threads: 1,
                    },
                )?;
                content_index::add_content_doc(
                    &mut writer,
                    &index.fields,
                    &content_index::ContentDoc {
                        key,
                        volume: vol.id,
                        name: Some(old.name.clone()),
                        path: old.path.clone(),
                        ext: old.ext.clone(),
                        size: old.size,
                        created: old.created,
                        modified: old.modified,
                        flags: u64::from(old.flags.bits()),
                        content_lang: None,
                        content: "obsolete restored content".into(),
                    },
                )?;
                content_index::commit_batch(&mut writer, indexed.worker.id)?;
            }
            super::super::apply_metadata(&cfg, &indexed)?;
            store.finish()?;
            store.volume_mut(vol.id)?.needs_scan = false;
            store.save()?;
            let generation = store.state.generation;
            let restored_path = if restore_content {
                Path::new(&cfg.paths.content_index)
            } else {
                Path::new(&cfg.paths.meta_index)
            };
            let backup = root.path().join("older-index-snapshot");
            copy_index_snapshot(restored_path, &backup)?;

            let deletion = make_pending(
                vol.id,
                vec![MetadataChange::Delete(key)],
                Some(JournalCursor {
                    journal_id: 29,
                    last_usn: 200,
                }),
                false,
                &cfg,
            );
            store.begin(deletion.clone())?;
            {
                let index = content_index::open_or_create(Path::new(&cfg.paths.content_index))?;
                let mut writer = content_index::create_writer(
                    &index,
                    &content_index::WriterConfig {
                        heap_size_bytes: 20_000_000,
                        num_threads: 1,
                    },
                )?;
                content_index::delete_doc(&mut writer, &index.fields, key);
                content_index::commit_batch(&mut writer, deletion.worker.id)?;
            }
            super::super::apply_metadata(&cfg, &deletion)?;
            store.finish()?;
            drop(store);
            fs::rename(restored_path, root.path().join("newer-index-preserved"))?;
            fs::rename(&backup, restored_path)?;
            // The restored index is valid and has the same generation marker,
            // but still contains the document whose deletion was checkpointed.
            assert_eq!(
                fs::read_to_string(restored_path.join("ingestion-generation"))?,
                generation.to_string()
            );
            let restored = tantivy::Index::open_in_dir(restored_path)?;
            let reader = restored.reader()?;
            assert_eq!(reader.searcher().num_docs(), 1);
            drop(reader);
            drop(restored);

            let rebuilt = StateStore::open(&cfg)?;
            assert_ne!(rebuilt.state.generation, generation);
            assert_eq!(rebuilt.volume(vol.id)?.id, vol.id);
            assert!(rebuilt.volume(vol.id)?.cursor.is_none());
            assert!(rebuilt.volume(vol.id)?.needs_scan);
            assert_eq!(rebuilt.state.retired_indices.len(), 2);
            for path in [&cfg.paths.meta_index, &cfg.paths.content_index] {
                let index = tantivy::Index::open_in_dir(path)?;
                let reader = index.reader()?;
                assert_eq!(reader.searcher().num_docs(), 0);
                assert_eq!(
                    content_index::committed_batch(&index)?,
                    rebuilt.state.completed_batch
                );
            }
        }
        Ok(())
    }

    #[test]
    fn restored_attempt_of_the_same_batch_cannot_impersonate_its_completed_commit() -> Result<()> {
        for partial in [true, false] {
            let root = tempfile::tempdir()?;
            let cfg = config(root.path());
            let mut store = StateStore::open(&cfg)?;
            let mut vol = volume("same-batch-restored-attempt");
            store.bind_volume(&mut vol)?;
            let pending = make_pending(
                vol.id,
                Vec::new(),
                Some(JournalCursor {
                    journal_id: 51,
                    last_usn: 200,
                }),
                true,
                &cfg,
            );
            store.begin(pending.clone())?;
            {
                let index = tantivy::Index::open_in_dir(&cfg.paths.content_index)?;
                let mut writer = index.writer_with_num_threads(1, 20_000_000)?;
                if partial {
                    content_index::commit_partial_batch(&mut writer, pending.worker.id)?;
                } else {
                    content_index::commit_batch(&mut writer, pending.worker.id)?;
                }
            }
            let snapshot = root.path().join("earlier-attempt-preserved");
            copy_index_snapshot(Path::new(&cfg.paths.content_index), &snapshot)?;
            // A later successful retry has the same durable batch identity,
            // but a different physical commit identity. The checkpoint binds
            // to that exact completed attempt, not just its work description.
            commit_marker(&cfg.paths.content_index, pending.worker.id)?;
            commit_marker(&cfg.paths.meta_index, pending.worker.id)?;
            store.finish()?;
            let finished_receipt = store.state.content_commit;
            drop(store);
            fs::rename(
                &cfg.paths.content_index,
                root.path().join("finished-attempt-preserved"),
            )?;
            fs::rename(&snapshot, &cfg.paths.content_index)?;
            let old = tantivy::Index::open_in_dir(&cfg.paths.content_index)?;
            let receipt = content_index::batch_receipt(&old)?.unwrap();
            assert_eq!(receipt.batch_id, pending.worker.id);
            assert_ne!(Some(receipt.commit_id), finished_receipt);
            assert_eq!(receipt.complete, !partial);
            drop(old);
            let rebuilt = StateStore::open(&cfg)?;
            assert!(rebuilt.volume(vol.id)?.cursor.is_none());
            assert!(rebuilt.volume(vol.id)?.needs_scan);
            assert!(rebuilt.state.pending.is_none());
            assert_eq!(rebuilt.state.retired_indices.len(), 2);
        }
        Ok(())
    }

    #[test]
    fn partial_worker_receipt_is_recoverable_only_while_its_batch_remains_pending() -> Result<()> {
        let root = tempfile::tempdir()?;
        let cfg = config(root.path());
        let mut store = StateStore::open(&cfg)?;
        let mut vol = volume("partial-worker-replay");
        store.bind_volume(&mut vol)?;
        let pending = make_pending(vol.id, Vec::new(), None, true, &cfg);
        store.begin(pending.clone())?;
        // A replay can start after metadata committed P but before state saved.
        commit_marker(&cfg.paths.content_index, pending.worker.id)?;
        commit_marker(&cfg.paths.meta_index, pending.worker.id)?;
        {
            let index = tantivy::Index::open_in_dir(&cfg.paths.content_index)?;
            let mut writer = index.writer_with_num_threads(1, 20_000_000)?;
            content_index::commit_partial_batch(&mut writer, pending.worker.id)?;
        }
        let generation = store.state.generation;
        assert!(store.finish().is_err());
        drop(store);
        let recovered = StateStore::open(&cfg)?;
        assert_eq!(recovered.state.generation, generation);
        assert_eq!(
            recovered.state.pending.as_ref().unwrap().worker.id,
            pending.worker.id
        );
        assert!(recovered.state.retired_indices.is_empty());
        Ok(())
    }

    #[test]
    fn legacy_state_without_commit_evidence_rebuilds_instead_of_assuming_coverage() -> Result<()> {
        let root = tempfile::tempdir()?;
        let cfg = config(root.path());
        let mut store = StateStore::open(&cfg)?;
        let mut vol = volume("untagged-old-state");
        store.bind_volume(&mut vol)?;
        store.volume_mut(vol.id)?.cursor = Some(JournalCursor {
            journal_id: 9,
            last_usn: 500,
        });
        store.volume_mut(vol.id)?.needs_scan = false;
        let mut legacy = serde_json::to_value(&store.state)?;
        legacy.as_object_mut().unwrap().remove("completed_batch");
        atomic_write(&store.path, &serde_json::to_vec(&legacy)?)?;
        drop(store);
        let rebuilt = StateStore::open(&cfg)?;
        assert!(rebuilt.volume(vol.id)?.cursor.is_none());
        assert!(rebuilt.volume(vol.id)?.needs_scan);
        assert!(rebuilt.state.completed_batch.is_some());
        assert_eq!(rebuilt.state.retired_indices.len(), 2);
        Ok(())
    }

    #[test]
    fn volume_registry_survives_discovery_reordering_and_mount_reuse() -> Result<()> {
        let root = tempfile::tempdir()?;
        let cfg = config(root.path());
        let mut store = StateStore::open(&cfg)?;
        let mut a = volume("volume-a");
        let mut b = volume("volume-b");
        store.bind_volume(&mut a)?;
        store.bind_volume(&mut b)?;
        assert_ne!(a.id, b.id);
        drop(store);
        let mut store = StateStore::open(&cfg)?;
        let mut rediscovered_b = volume("VOLUME-B");
        store.bind_volume(&mut rediscovered_b)?;
        assert_eq!(rediscovered_b.id, b.id);
        let mut c = volume("volume-c");
        store.bind_volume(&mut c)?;
        assert!(c.id > b.id);
        Ok(())
    }

    #[test]
    fn missing_index_generation_invalidates_checkpoint_and_preserves_old_index() -> Result<()> {
        let root = tempfile::tempdir()?;
        let cfg = config(root.path());
        let mut store = StateStore::open(&cfg)?;
        let mut vol = volume("volume-a");
        store.bind_volume(&mut vol)?;
        store.volume_mut(vol.id)?.cursor = Some(JournalCursor {
            journal_id: 7,
            last_usn: 900,
        });
        store.volume_mut(vol.id)?.needs_scan = false;
        store.save()?;
        drop(store);
        // Simulate a restored/replaced index with the same schema but a different
        // generation. No journal checkpoint can be trusted against that index.
        atomic_write(
            &Path::new(&cfg.paths.content_index).join("ingestion-generation"),
            b"other-generation",
        )?;
        let rebuilt = StateStore::open(&cfg)?;
        assert!(rebuilt.volume(vol.id)?.cursor.is_none());
        assert!(rebuilt.volume(vol.id)?.needs_scan);
        assert_eq!(
            fs::read_dir(root.path())?
                .filter_map(Result::ok)
                .filter(|e| e
                    .file_name()
                    .to_string_lossy()
                    .contains("before-ingestion-v2"))
                .count(),
            2
        );
        Ok(())
    }

    #[test]
    fn directory_history_is_transactional_and_discovery_outlives_the_final_root_commit()
    -> Result<()> {
        let root = tempfile::tempdir()?;
        let cfg = config(root.path());
        let mut store = StateStore::open(&cfg)?;
        let mut volume = volume("directory-history-checkpoint");
        store.bind_volume(&mut volume)?;
        let from = JournalCursor {
            journal_id: 21,
            last_usn: 100,
        };
        let through = JournalCursor {
            last_usn: 200,
            ..from
        };
        let directory = DocKey::from_parts(volume.id, 44);
        let checkpoint = store.volume_mut(volume.id)?;
        checkpoint.cursor = Some(from);
        checkpoint.needs_scan = false;
        checkpoint.catching_up = false;
        store.save()?;
        let history = DirectoryRepairCheckpoint {
            from,
            through,
            paths: vec![r"c:\new".into(), r"c:\old".into()],
            discover_paths: vec![r"c:\new".into()],
        };
        let state_path = store.path.clone();
        let before = fs::read(&state_path)?;
        let blocked_parent = root.path().join("blocked-directory-history-parent");
        fs::write(&blocked_parent, b"not a directory")?;
        store.path = blocked_parent.join("checkpoint.json");
        assert!(
            store
                .begin_directory_repair(volume.id, history.clone(), &[directory])
                .is_err()
        );
        assert!(store.volume(volume.id)?.directory_repair.is_none());
        assert!(store.volume(volume.id)?.unsettled_directories.is_empty());
        assert!(!store.volume(volume.id)?.catching_up);
        assert_eq!(fs::read(&state_path)?, before);
        store.path = state_path;
        store.begin_directory_repair(volume.id, history.clone(), &[directory])?;
        let mut incomplete = history.clone();
        incomplete.paths.pop();
        assert!(
            store
                .begin_directory_repair(volume.id, incomplete, &[])
                .is_err()
        );
        assert_eq!(
            store.volume(volume.id)?.directory_repair,
            Some(history.clone())
        );

        // Even an empty final page uses both exact physical receipts. Finishing
        // it releases historical path masks, but cannot settle MFT discovery
        // until the scanner has read the journal again after that enumeration.
        store.begin(pending_for_volume(
            &volume,
            Vec::new(),
            Some(through),
            false,
            &cfg,
        ))?;
        assert_eq!(store.volume(volume.id)?.cursor, Some(from));
        assert!(store.finish().is_err());
        complete_at(&mut store, &cfg, &[], 10)?;
        assert_eq!(store.volume(volume.id)?.cursor, Some(through));
        assert!(store.volume(volume.id)?.directory_repair.is_none());
        assert_eq!(
            store.volume(volume.id)?.unsettled_directories,
            vec![directory]
        );
        drop(store);
        let restored = StateStore::open(&cfg)?;
        assert_eq!(restored.volume(volume.id)?.cursor, Some(through));
        assert_eq!(
            restored.volume(volume.id)?.unsettled_directories,
            vec![directory]
        );
        assert!(restored.volume(volume.id)?.catching_up);
        Ok(())
    }

    #[test]
    fn baseline_eof_save_failure_keeps_both_checkpoints_incomplete() -> Result<()> {
        let root = tempfile::tempdir()?;
        let cfg = config(root.path());
        let mut store = StateStore::open(&cfg)?;
        let mut volume = volume("transactional-baseline-eof");
        store.bind_volume(&mut volume)?;
        let previous = JournalCursor {
            journal_id: 41,
            last_usn: 100,
        };
        let completed = JournalCursor {
            last_usn: 200,
            ..previous
        };
        store.volume_mut(volume.id)?.cursor = Some(previous);
        store.save()?;
        let state_path = store.path.clone();
        let before = fs::read(&state_path)?;
        let receipts = (
            store.state.completed_batch,
            store.state.meta_commit,
            store.state.content_commit,
        );

        // A real filesystem failure, independent of index mutation, prevents
        // writing the final baseline checkpoint. No file is removed or replaced
        // to inject it: the candidate state's parent is an ordinary fixture file.
        let blocked_parent = root.path().join("blocked-checkpoint-parent");
        fs::write(&blocked_parent, b"not a directory")?;
        store.path = blocked_parent.join("ingestion.json");
        assert!(store.complete_scan(volume.id, completed).is_err());
        assert_eq!(store.volume(volume.id)?.cursor, Some(previous));
        assert!(store.volume(volume.id)?.needs_scan);
        assert_eq!(fs::read(&state_path)?, before);
        assert_eq!(
            (
                store.state.completed_batch,
                store.state.meta_commit,
                store.state.content_commit,
            ),
            receipts
        );

        store.path = state_path;
        store.complete_scan(volume.id, completed)?;
        assert_eq!(store.volume(volume.id)?.cursor, Some(completed));
        assert!(!store.volume(volume.id)?.needs_scan);
        assert!(store.volume(volume.id)?.catching_up);
        drop(store);
        let mut restored = StateStore::open(&cfg)?;
        assert_eq!(restored.volume(volume.id)?.cursor, Some(completed));
        assert!(!restored.volume(volume.id)?.needs_scan);
        assert!(restored.volume(volume.id)?.catching_up);

        restored.volume_mut(volume.id)?.needs_scan = true;
        restored.begin(pending_for_volume(&volume, Vec::new(), None, true, &cfg))?;
        assert!(restored.complete_scan(volume.id, completed).is_err());
        assert!(restored.state.pending.is_some());
        assert!(restored.volume(volume.id)?.needs_scan);
        Ok(())
    }

    #[test]
    fn atomic_checkpoint_replacement_and_bounded_input() -> Result<()> {
        let root = tempfile::tempdir()?;
        let cfg = config(root.path());
        let store = StateStore::open(&cfg)?;
        let path = store.path.clone();
        drop(store);
        atomic_write(&path, b"not valid json")?;
        assert!(StateStore::open(&cfg).is_err());
        let file = OpenOptions::new().write(true).open(&path)?;
        file.set_len(MAX_STATE_BYTES + 1)?;
        assert!(StateStore::open(&cfg).is_err());
        Ok(())
    }
}
