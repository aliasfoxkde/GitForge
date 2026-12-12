//! Job logs storage

use async_trait::async_trait;
use gitforge_common::{Error, JobId, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::PathBuf;
use std::sync::PoisonError;
use tokio::fs;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::receipt::LogReceipt;

/// Marker prepended when a stored log exceeds the size bound. Fixed-size
/// on purpose: the kept tail window is `max_bytes - marker.len()`, so a
/// truncated log still stores exactly `max_bytes` and the receipt stays
/// comparable across truncation events.
pub const LOG_TRUNCATION_MARKER: &str = "[job log truncated: oldest content dropped, newest retained; the full output exceeded the storage bound]\n";

/// Keep the tail of an oversized log, prefixed by the truncation marker.
/// Step summaries and failure evidence sit at the END of job output, so
/// the tail is the part worth keeping (F30).
fn truncate_keeping_tail(data: Vec<u8>, max_bytes: usize) -> Vec<u8> {
    let total = data.len();
    if LOG_TRUNCATION_MARKER.len() >= max_bytes {
        // Pathological bound smaller than the marker: keep a raw tail so
        // the stored size still honors the bound exactly.
        let mut tail = data;
        let keep_from = total - max_bytes;
        return tail.split_off(keep_from);
    }
    let keep = max_bytes - LOG_TRUNCATION_MARKER.len();
    let mut stored = LOG_TRUNCATION_MARKER.as_bytes().to_vec();
    stored.extend_from_slice(&data[total - keep..]);
    stored
}

/// Job log metadata
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobLogMeta {
    pub job_id: JobId,
    pub size_bytes: u64,
    pub created_at: chrono::DateTime<chrono::Utc>,
}

/// Job log store trait
#[async_trait]
pub trait JobLogStore: Send + Sync {
    /// Store job logs
    async fn put(&self, job_id: JobId, data: Vec<u8>) -> Result<()>;

    /// Retrieve job logs
    async fn get(&self, job_id: &JobId) -> Result<Option<Vec<u8>>>;

    /// Delete job logs
    async fn delete(&self, job_id: &JobId) -> Result<()>;

    /// List all job logs
    async fn list(&self) -> Result<Vec<JobLogMeta>>;
}

/// In-memory job log store (for MVP / testing)
#[derive(Debug)]
pub struct InMemoryJobLogStore {
    logs: std::sync::Mutex<std::collections::HashMap<JobId, (Vec<u8>, JobLogMeta)>>,
}

impl InMemoryJobLogStore {
    /// Create a new in-memory job log store
    pub fn new() -> Self {
        Self {
            logs: std::sync::Mutex::new(std::collections::HashMap::new()),
        }
    }
}

impl Default for InMemoryJobLogStore {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl JobLogStore for InMemoryJobLogStore {
    async fn put(&self, job_id: JobId, data: Vec<u8>) -> Result<()> {
        let size_bytes = data.len() as u64;
        let meta = JobLogMeta {
            job_id,
            size_bytes,
            created_at: chrono::Utc::now(),
        };

        let mut logs = self.logs.lock().unwrap_or_else(PoisonError::into_inner);
        logs.insert(job_id, (data, meta));
        tracing::debug!("stored job log for job {} ({} bytes)", job_id, size_bytes);
        Ok(())
    }

    async fn get(&self, job_id: &JobId) -> Result<Option<Vec<u8>>> {
        let logs = self.logs.lock().unwrap_or_else(PoisonError::into_inner);
        Ok(logs.get(job_id).map(|(data, _)| data.clone()))
    }

    async fn delete(&self, job_id: &JobId) -> Result<()> {
        let mut logs = self.logs.lock().unwrap_or_else(PoisonError::into_inner);
        logs.remove(job_id);
        Ok(())
    }

    async fn list(&self) -> Result<Vec<JobLogMeta>> {
        let logs = self.logs.lock().unwrap_or_else(PoisonError::into_inner);
        Ok(logs.values().map(|(_, meta)| meta.clone()).collect())
    }
}

/// File-based job log store for persistent storage
#[derive(Debug)]
pub struct FileJobLogStore {
    root: PathBuf,
}

impl FileJobLogStore {
    /// Create a new file-based job log store
    pub async fn new(root: impl Into<PathBuf>) -> Result<Self> {
        let root = root.into();
        let logs_dir = root.join("job_logs");

        fs::create_dir_all(&logs_dir)
            .await
            .map_err(|e| Error::storage(format!("failed to create job logs directory: {e}")))?;

        Ok(Self { root })
    }

    fn log_path(&self, job_id: &JobId) -> PathBuf {
        self.root.join("job_logs").join(format!("{job_id}.log"))
    }

    fn meta_path(&self, job_id: &JobId) -> PathBuf {
        self.root
            .join("job_logs")
            .join(format!("{job_id}.meta.json"))
    }

    /// Store job logs with a size bound, returning a LogReceipt.
    ///
    /// If `data` exceeds `max_bytes`, the OLDEST bytes are dropped: a
    /// marker naming the truncation is prepended and the NEWEST content
    /// is kept, because step summaries and failure evidence sit at the
    /// end of a job's output — the previous head-keeping truncation hid
    /// exactly the bytes an operator needs (F30). The SHA-256 is always
    /// computed over the (potentially truncated) stored content.
    pub async fn bounded_put(
        &self,
        job_id: JobId,
        data: Vec<u8>,
        max_bytes: u64,
    ) -> Result<LogReceipt> {
        let started_at = chrono::Utc::now();
        let original_len = data.len();

        let (stored_data, truncated) = if original_len as u64 > max_bytes {
            (truncate_keeping_tail(data, max_bytes as usize), true)
        } else {
            (data, false)
        };

        let size_bytes = stored_data.len() as u64;

        // Compute SHA-256 of stored content
        let mut hasher = Sha256::new();
        hasher.update(&stored_data);
        let sha256 = hex::encode(hasher.finalize());

        let log_path = self.log_path(&job_id);
        let meta_path = self.meta_path(&job_id);

        // Write log data
        let mut file = fs::File::create(&log_path)
            .await
            .map_err(|e| Error::storage(format!("failed to create log file: {e}")))?;
        file.write_all(&stored_data)
            .await
            .map_err(|e| Error::storage(format!("failed to write log data: {e}")))?;
        file.flush()
            .await
            .map_err(|e| Error::storage(format!("failed to flush log data: {e}")))?;
        drop(file);

        // Write metadata
        let meta = JobLogMeta {
            job_id,
            size_bytes,
            created_at: started_at,
        };
        let meta_json = serde_json::to_string(&meta)
            .map_err(|e| Error::storage(format!("failed to serialize log meta: {e}")))?;
        let mut meta_file = fs::File::create(&meta_path)
            .await
            .map_err(|e| Error::storage(format!("failed to create log metadata file: {e}")))?;
        meta_file
            .write_all(meta_json.as_bytes())
            .await
            .map_err(|e| Error::storage(format!("failed to write log metadata: {e}")))?;
        meta_file
            .flush()
            .await
            .map_err(|e| Error::storage(format!("failed to flush log metadata: {e}")))?;
        drop(meta_file);

        if truncated {
            tracing::warn!(
                "job {} log truncated from {} to {} bytes",
                job_id,
                original_len,
                size_bytes
            );
        }
        tracing::debug!("stored job log for job {} ({} bytes)", job_id, size_bytes);

        Ok(LogReceipt {
            uri: format!("gitforge://log/{job_id}"),
            sha256,
            bytes: size_bytes,
        })
    }

    /// Delete job logs whose metadata is older than `max_age`, returning
    /// the bytes reclaimed.
    ///
    /// Each log is a `.log` plus a `.meta.json` carrying `created_at`. A
    /// log whose meta predates the cutoff is removed together with its
    /// metadata; the `.log` size counts toward the reclaimed total. Logs
    /// for still-active jobs are never touched because callers pass a
    /// retention horizon far beyond any job's lifetime. A missing or
    /// unparseable meta is skipped rather than guessed at.
    pub async fn sweep_expired_logs(&self, max_age: chrono::Duration) -> Result<u64> {
        let logs_dir = self.root.join("job_logs");
        let cutoff = chrono::Utc::now() - max_age;
        let mut entries = match fs::read_dir(&logs_dir).await {
            Ok(entries) => entries,
            Err(_) => return Ok(0),
        };
        let mut reclaimed = 0u64;
        while let Some(entry) = entries
            .next_entry()
            .await
            .map_err(|e| Error::storage(format!("failed to read job_logs dir: {e}")))?
        {
            let path = entry.path();
            let is_meta = path
                .file_name()
                .and_then(|s| s.to_str())
                .is_some_and(|n| n.ends_with(".meta.json"));
            if !is_meta {
                continue;
            }
            let meta_bytes = match fs::read(&path).await {
                Ok(b) => b,
                Err(_) => continue,
            };
            let meta: JobLogMeta = match serde_json::from_slice(&meta_bytes) {
                Ok(m) => m,
                Err(_) => continue,
            };
            if meta.created_at >= cutoff {
                continue;
            }
            let log_path = self.log_path(&meta.job_id);
            let log_size = match fs::metadata(&log_path).await {
                Ok(m) => m.len(),
                Err(_) => 0,
            };
            let _ = fs::remove_file(&log_path).await;
            let _ = fs::remove_file(&path).await;
            reclaimed += log_size;
        }
        if reclaimed > 0 {
            tracing::info!("swept expired job logs, reclaimed {reclaimed} bytes");
        }
        Ok(reclaimed)
    }
}

#[async_trait]
impl JobLogStore for FileJobLogStore {
    async fn put(&self, job_id: JobId, data: Vec<u8>) -> Result<()> {
        let size_bytes = data.len() as u64;
        let now = chrono::Utc::now();

        let meta = JobLogMeta {
            job_id,
            size_bytes,
            created_at: now,
        };

        let log_path = self.log_path(&job_id);
        let meta_path = self.meta_path(&job_id);

        // Write log data
        let mut file = fs::File::create(&log_path)
            .await
            .map_err(|e| Error::storage(format!("failed to create log file: {e}")))?;
        file.write_all(&data)
            .await
            .map_err(|e| Error::storage(format!("failed to write log data: {e}")))?;
        file.flush()
            .await
            .map_err(|e| Error::storage(format!("failed to flush log data: {e}")))?;
        drop(file);

        // Write metadata
        let meta_json = serde_json::to_string(&meta)
            .map_err(|e| Error::storage(format!("failed to serialize log meta: {e}")))?;
        let mut meta_file = fs::File::create(&meta_path)
            .await
            .map_err(|e| Error::storage(format!("failed to create log metadata file: {e}")))?;
        meta_file
            .write_all(meta_json.as_bytes())
            .await
            .map_err(|e| Error::storage(format!("failed to write log metadata: {e}")))?;
        meta_file
            .flush()
            .await
            .map_err(|e| Error::storage(format!("failed to flush log metadata: {e}")))?;
        drop(meta_file);

        tracing::debug!("stored job log for job {} ({} bytes)", job_id, size_bytes);
        Ok(())
    }

    async fn get(&self, job_id: &JobId) -> Result<Option<Vec<u8>>> {
        let log_path = self.log_path(job_id);

        if !log_path.exists() {
            tracing::debug!("job log not found for job {}", job_id);
            return Ok(None);
        }

        let mut file = fs::File::open(&log_path)
            .await
            .map_err(|e| Error::storage(format!("failed to open log file: {e}")))?;
        let mut data = Vec::new();
        file.read_to_end(&mut data)
            .await
            .map_err(|e| Error::storage(format!("failed to read log data: {e}")))?;

        tracing::debug!(
            "retrieved job log for job {} ({} bytes)",
            job_id,
            data.len()
        );
        Ok(Some(data))
    }

    async fn delete(&self, job_id: &JobId) -> Result<()> {
        let log_path = self.log_path(job_id);
        let meta_path = self.meta_path(job_id);

        if log_path.exists() {
            fs::remove_file(&log_path)
                .await
                .map_err(|e| Error::storage(format!("failed to delete log file: {e}")))?;
        }
        if meta_path.exists() {
            fs::remove_file(&meta_path)
                .await
                .map_err(|e| Error::storage(format!("failed to delete log metadata: {e}")))?;
        }

        Ok(())
    }

    async fn list(&self) -> Result<Vec<JobLogMeta>> {
        let logs_dir = self.root.join("job_logs");
        let mut entries = Vec::new();

        let mut dir = fs::read_dir(&logs_dir)
            .await
            .map_err(|e| Error::storage(format!("failed to read job logs directory: {e}")))?;

        while let Some(item) = dir
            .next_entry()
            .await
            .map_err(|e| Error::storage(format!("failed to read job log entry: {e}")))?
        {
            let path = item.path();
            if path.extension().is_some_and(|e| e == "json") {
                // This is a metadata file
                if let Ok(meta_json) = fs::read_to_string(&path).await {
                    if let Ok(meta) = serde_json::from_str::<JobLogMeta>(&meta_json) {
                        entries.push(meta);
                    }
                }
            }
        }

        Ok(entries)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_in_memory_job_log_store() {
        let store = InMemoryJobLogStore::new();
        let job_id = JobId::new();

        // Put
        store
            .put(job_id, b"test log output".to_vec())
            .await
            .unwrap();

        // Get
        let logs = store.get(&job_id).await.unwrap();
        assert!(logs.is_some());
        assert_eq!(logs.unwrap(), b"test log output");

        // Delete
        store.delete(&job_id).await.unwrap();
        let logs = store.get(&job_id).await.unwrap();
        assert!(logs.is_none());
    }

    #[tokio::test]
    async fn test_in_memory_job_log_store_list() {
        let store = InMemoryJobLogStore::new();

        for i in 0..5 {
            let job_id = JobId::new();
            store
                .put(job_id, format!("log {i}").into_bytes())
                .await
                .unwrap();
        }

        let entries = store.list().await.unwrap();
        assert_eq!(entries.len(), 5);
    }

    #[tokio::test]
    async fn test_in_memory_job_log_store_not_found() {
        let store = InMemoryJobLogStore::new();
        let job_id = JobId::new();

        let logs = store.get(&job_id).await.unwrap();
        assert!(logs.is_none());
    }

    #[tokio::test]
    async fn test_in_memory_job_log_store_overwrite() {
        let store = InMemoryJobLogStore::new();
        let job_id = JobId::new();

        store.put(job_id, b"first".to_vec()).await.unwrap();
        store.put(job_id, b"second".to_vec()).await.unwrap();

        let logs = store.get(&job_id).await.unwrap();
        assert_eq!(logs.unwrap(), b"second");

        let entries = store.list().await.unwrap();
        assert_eq!(entries.len(), 1);
    }

    #[test]
    fn test_job_log_meta_serialization() {
        let meta = JobLogMeta {
            job_id: JobId::new(),
            size_bytes: 1024,
            created_at: chrono::Utc::now(),
        };

        let json = serde_json::to_string(&meta).unwrap();
        let deserialized: JobLogMeta = serde_json::from_str(&json).unwrap();
        assert_eq!(meta.size_bytes, deserialized.size_bytes);
    }

    #[tokio::test]
    async fn test_file_job_log_store() {
        let temp_dir = tempfile::tempdir().unwrap();
        let store = FileJobLogStore::new(temp_dir.path()).await.unwrap();
        let job_id = JobId::new();

        // Put
        store
            .put(job_id, b"test log output".to_vec())
            .await
            .unwrap();

        // Get
        let logs = store.get(&job_id).await.unwrap();
        assert!(logs.is_some());
        assert_eq!(logs.unwrap(), b"test log output");

        // List
        let entries = store.list().await.unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].job_id, job_id);

        // Delete
        store.delete(&job_id).await.unwrap();
        let logs = store.get(&job_id).await.unwrap();
        assert!(logs.is_none());
    }

    #[tokio::test]
    async fn test_file_job_log_store_not_found() {
        let temp_dir = tempfile::tempdir().unwrap();
        let store = FileJobLogStore::new(temp_dir.path()).await.unwrap();
        let job_id = JobId::new();

        let logs = store.get(&job_id).await.unwrap();
        assert!(logs.is_none());
    }

    #[tokio::test]
    async fn test_file_job_log_store_empty_list() {
        let temp_dir = tempfile::tempdir().unwrap();
        let store = FileJobLogStore::new(temp_dir.path()).await.unwrap();

        let entries = store.list().await.unwrap();
        assert!(entries.is_empty());
    }

    // ─── bounded_put: truncation and integrity receipts ─────────────────

    fn expected_sha256(data: &[u8]) -> String {
        let mut hasher = Sha256::new();
        hasher.update(data);
        hex::encode(hasher.finalize())
    }

    #[tokio::test]
    async fn test_bounded_put_returns_receipt_over_exact_content() {
        let temp_dir = tempfile::tempdir().unwrap();
        let store = FileJobLogStore::new(temp_dir.path()).await.unwrap();
        let job_id = JobId::new();
        let data = b"step 1 ok\nstep 2 ok\n".to_vec();

        let receipt = store.bounded_put(job_id, data.clone(), 1024).await.unwrap();

        assert_eq!(receipt.uri, format!("gitforge://log/{job_id}"));
        assert_eq!(receipt.bytes, data.len() as u64);
        assert_eq!(receipt.sha256, expected_sha256(&data));
        // The stored bytes are exactly what the receipt describes.
        let stored = store.get(&job_id).await.unwrap().expect("stored log");
        assert_eq!(stored, data);
        assert_eq!(expected_sha256(&stored), receipt.sha256);
    }

    #[tokio::test]
    async fn test_bounded_put_truncates_oversized_logs() {
        let temp_dir = tempfile::tempdir().unwrap();
        let store = FileJobLogStore::new(temp_dir.path()).await.unwrap();
        let job_id = JobId::new();
        let data: Vec<u8> = (0..=255u8).cycle().take(10_000).collect();
        let max_bytes = 4_000u64;

        let receipt = store
            .bounded_put(job_id, data.clone(), max_bytes)
            .await
            .unwrap();

        assert_eq!(receipt.bytes, max_bytes, "receipt reflects the truncation");
        let stored = store.get(&job_id).await.unwrap().expect("stored log");
        assert_eq!(stored.len() as u64, max_bytes);
        assert!(
            stored.starts_with(LOG_TRUNCATION_MARKER.as_bytes()),
            "a truncated log is introduced by the marker"
        );
        let keep = max_bytes as usize - LOG_TRUNCATION_MARKER.len();
        assert_eq!(
            &stored[LOG_TRUNCATION_MARKER.len()..],
            &data[data.len() - keep..],
            "the kept bytes are the TAIL of the log (F30: summaries and failure evidence live at the end)"
        );
        assert_eq!(receipt.sha256, expected_sha256(&stored));

        let entries = store.list().await.unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].size_bytes, max_bytes);
    }

    #[tokio::test]
    async fn test_bounded_put_raw_tail_when_bound_is_below_marker() {
        let temp_dir = tempfile::tempdir().unwrap();
        let store = FileJobLogStore::new(temp_dir.path()).await.unwrap();
        let job_id = JobId::new();
        let data: Vec<u8> = (0..100u8).collect();
        let max_bytes = (LOG_TRUNCATION_MARKER.len() as u64) / 2;

        let receipt = store
            .bounded_put(job_id, data.clone(), max_bytes)
            .await
            .unwrap();

        assert_eq!(receipt.bytes, max_bytes);
        let stored = store.get(&job_id).await.unwrap().expect("stored log");
        assert_eq!(
            stored,
            &data[data.len() - max_bytes as usize..],
            "below the marker size the bound still holds via a raw tail"
        );
    }

    #[tokio::test]
    async fn test_bounded_put_at_exact_boundary_is_not_truncated() {
        let temp_dir = tempfile::tempdir().unwrap();
        let store = FileJobLogStore::new(temp_dir.path()).await.unwrap();
        let job_id = JobId::new();
        let data = vec![b'x'; 512];

        let receipt = store.bounded_put(job_id, data.clone(), 512).await.unwrap();

        assert_eq!(receipt.bytes, 512);
        assert_eq!(receipt.sha256, expected_sha256(&data));
    }

    #[tokio::test]
    async fn test_bounded_put_overwrite_replaces_receipt() {
        let temp_dir = tempfile::tempdir().unwrap();
        let store = FileJobLogStore::new(temp_dir.path()).await.unwrap();
        let job_id = JobId::new();

        let first = store
            .bounded_put(job_id, b"first".to_vec(), 1024)
            .await
            .unwrap();
        let second = store
            .bounded_put(job_id, b"second and longer".to_vec(), 1024)
            .await
            .unwrap();

        assert_ne!(first.sha256, second.sha256);
        assert_eq!(second.bytes, 17);
        let stored = store.get(&job_id).await.unwrap().expect("stored log");
        assert_eq!(stored, b"second and longer");

        let entries = store.list().await.unwrap();
        assert_eq!(entries.len(), 1, "overwrite must not duplicate metadata");
        assert_eq!(entries[0].size_bytes, 17);
    }

    #[tokio::test]
    async fn test_file_delete_removes_both_log_and_metadata() {
        let temp_dir = tempfile::tempdir().unwrap();
        let store = FileJobLogStore::new(temp_dir.path()).await.unwrap();
        let job_id = JobId::new();
        store.put(job_id, b"ephemeral".to_vec()).await.unwrap();
        let logs_dir = temp_dir.path().join("job_logs");
        assert!(logs_dir.join(format!("{job_id}.log")).exists());
        assert!(logs_dir.join(format!("{job_id}.meta.json")).exists());

        store.delete(&job_id).await.unwrap();

        assert!(!logs_dir.join(format!("{job_id}.log")).exists());
        assert!(!logs_dir.join(format!("{job_id}.meta.json")).exists());
        assert!(store.list().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn test_file_list_skips_corrupt_metadata() {
        let temp_dir = tempfile::tempdir().unwrap();
        let store = FileJobLogStore::new(temp_dir.path()).await.unwrap();
        let good = JobId::new();
        store.put(good, b"good".to_vec()).await.unwrap();
        // A torn write or hand-edited file must not fail the listing.
        std::fs::write(
            temp_dir.path().join("job_logs").join("garbage.meta.json"),
            "not json",
        )
        .unwrap();

        let entries = store.list().await.unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].job_id, good);
    }

    #[tokio::test]
    async fn test_file_get_without_log_returns_none_even_with_metadata() {
        let temp_dir = tempfile::tempdir().unwrap();
        let store = FileJobLogStore::new(temp_dir.path()).await.unwrap();
        let job_id = JobId::new();
        store.put(job_id, b"present".to_vec()).await.unwrap();
        // Remove only the log, as a partial cleanup would.
        std::fs::remove_file(
            temp_dir
                .path()
                .join("job_logs")
                .join(format!("{job_id}.log")),
        )
        .unwrap();

        assert!(store.get(&job_id).await.unwrap().is_none());
        // The orphaned metadata still lists; deletion clears it.
        assert_eq!(store.list().await.unwrap().len(), 1);
        store.delete(&job_id).await.unwrap();
        assert!(store.list().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn test_sweep_expired_logs_removes_only_old() {
        let temp_dir = tempfile::tempdir().unwrap();
        let store = FileJobLogStore::new(temp_dir.path()).await.unwrap();

        // A recent log must survive the sweep.
        let job_recent = JobId::new();
        let recent_data = b"recent log output\n".to_vec();
        store
            .bounded_put(job_recent, recent_data.clone(), 1024)
            .await
            .unwrap();

        // An old log: its metadata predates the retention cutoff.
        let job_old = JobId::new();
        let old_data = vec![b'x'; 512];
        store
            .bounded_put(job_old, old_data.clone(), 1024)
            .await
            .unwrap();
        let old_meta = JobLogMeta {
            job_id: job_old,
            size_bytes: old_data.len() as u64,
            created_at: chrono::Utc::now() - chrono::Duration::days(60),
        };
        std::fs::write(
            temp_dir
                .path()
                .join("job_logs")
                .join(format!("{job_old}.meta.json")),
            serde_json::to_string(&old_meta).unwrap(),
        )
        .unwrap();

        let reclaimed = store
            .sweep_expired_logs(chrono::Duration::days(30))
            .await
            .unwrap();

        // Only the old log's bytes are reclaimed.
        assert_eq!(reclaimed, old_data.len() as u64);
        // The old log and its metadata are gone.
        assert!(store.get(&job_old).await.unwrap().is_none());
        assert!(!temp_dir
            .path()
            .join("job_logs")
            .join(format!("{job_old}.meta.json"))
            .exists());
        // The recent log survives intact.
        assert_eq!(
            store.get(&job_recent).await.unwrap().unwrap(),
            recent_data
        );
    }
}
