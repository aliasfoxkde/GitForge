//! Filesystem-based storage implementation

use crate::artifact::{Artifact, ArtifactId, ArtifactStore};
use crate::cache::{CacheEntry, CacheKey, CacheStore};
use async_trait::async_trait;
use gitforge_common::{Error, Result};
use std::path::{Path, PathBuf};
use tokio::fs;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// Filesystem-based storage for artifacts and cache
pub struct FileStorage {
    #[allow(dead_code)]
    root: PathBuf,
    artifacts_dir: PathBuf,
    cache_dir: PathBuf,
}

impl FileStorage {
    /// Create a new filesystem storage
    pub async fn new(root: impl Into<PathBuf>) -> Result<Self> {
        let root = root.into();
        let artifacts_dir = root.join("artifacts");
        let cache_dir = root.join("cache");

        // Create directories
        fs::create_dir_all(&artifacts_dir)
            .await
            .map_err(|e| Error::storage(format!("failed to create artifacts directory: {e}")))?;

        fs::create_dir_all(&cache_dir)
            .await
            .map_err(|e| Error::storage(format!("failed to create cache directory: {e}")))?;

        Ok(Self {
            root,
            artifacts_dir,
            cache_dir,
        })
    }

    /// Get artifact path
    fn artifact_path(&self, id: ArtifactId) -> PathBuf {
        self.artifacts_dir.join(format!("{id}.data"))
    }

    /// Get artifact metadata path
    fn artifact_meta_path(&self, id: ArtifactId) -> PathBuf {
        self.artifacts_dir.join(format!("{id}.meta.json"))
    }

    /// Get cache path
    fn cache_path(&self, key: &CacheKey) -> PathBuf {
        self.cache_dir.join(format!("{}.data", key.hash()))
    }

    /// Get cache metadata path
    fn cache_meta_path(&self, key: &CacheKey) -> PathBuf {
        self.cache_dir.join(format!("{}.meta.json", key.hash()))
    }

    /// Evict the oldest cache entries until the cache directory is at or
    /// below `cap_bytes`, returning the bytes reclaimed.
    ///
    /// Cache entries are derived data — a miss only costs a recompute —
    /// so eviction never risks correctness. Entries are ordered by
    /// modification time (oldest first); each entry is a `.data` file
    /// plus a `.meta.json` sibling, and both sizes count toward the
    /// reclaimed total so the figure matches `disk_usage_bytes`. A cache
    /// directory at or below the cap is a no-op.
    pub async fn evict_cache_over(&self, cap_bytes: u64) -> Result<u64> {
        let total = crate::usage::disk_usage_bytes(&self.cache_dir);
        if total <= cap_bytes {
            return Ok(0);
        }
        let mut rd = match fs::read_dir(&self.cache_dir).await {
            Ok(rd) => rd,
            Err(_) => return Ok(0),
        };
        // Collect (mtime, data_size, data_path) for each cache entry.
        let mut entries: Vec<(std::time::SystemTime, u64, PathBuf)> = Vec::new();
        while let Some(entry) = rd
            .next_entry()
            .await
            .map_err(|e| Error::storage(format!("failed to read cache dir: {e}")))?
        {
            let path = entry.path();
            let is_data = path
                .file_name()
                .and_then(|s| s.to_str())
                .is_some_and(|n| n.ends_with(".data"));
            if !is_data {
                continue;
            }
            let meta = match fs::metadata(&path).await {
                Ok(m) => m,
                Err(_) => continue,
            };
            let modified = meta.modified().unwrap_or(std::time::SystemTime::UNIX_EPOCH);
            entries.push((modified, meta.len(), path));
        }
        // Oldest first; unreadable mtimes sort as oldest (UNIX_EPOCH).
        entries.sort_by_key(|e| e.0);
        let mut reclaimed = 0u64;
        let mut current = total;
        for (_, data_size, path) in entries {
            if current <= cap_bytes {
                break;
            }
            let meta_path = path.with_extension("meta.json");
            let meta_size = match fs::metadata(&meta_path).await {
                Ok(m) => m.len(),
                Err(_) => 0,
            };
            let _ = fs::remove_file(&path).await;
            let _ = fs::remove_file(&meta_path).await;
            let entry_reclaimed = data_size + meta_size;
            reclaimed += entry_reclaimed;
            current = current.saturating_sub(entry_reclaimed);
        }
        if reclaimed > 0 {
            tracing::info!("evicted cache entries, reclaimed {reclaimed} bytes");
        }
        Ok(reclaimed)
    }
}

/// Remove a temporary sibling on ordinary error or future cancellation.
///
/// The guard is activated only after `create_new` succeeds, so it never removes
/// a path owned by another writer. Drop cleanup uses a small synchronous unlink
/// because async cleanup cannot be awaited when a future is cancelled.
struct TemporaryFileGuard {
    path: PathBuf,
    active: bool,
}

impl TemporaryFileGuard {
    fn new(path: PathBuf) -> Self {
        Self {
            path,
            active: false,
        }
    }

    fn activate(&mut self) {
        self.active = true;
    }

    fn disarm(&mut self) {
        self.active = false;
    }
}

impl Drop for TemporaryFileGuard {
    fn drop(&mut self) {
        if self.active {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// Write and sync a sibling temporary file, then publish it with one rename.
///
/// GitForge's supported storage hosts are Linux: a same-directory rename
/// atomically publishes over an existing destination there. Do not delete the
/// old destination first, since that would expose a missing-file window. If
/// this storage is extended to platforms where rename cannot publish over an
/// existing file, use that platform's atomic publication primitive instead.
///
/// This provides atomic visibility for one file. It syncs the file contents
/// before rename, but does not sync the containing directory, so it does not
/// promise that the rename itself survives sudden power loss.
pub(crate) async fn write_atomic(path: &Path, contents: &[u8], description: &str) -> Result<()> {
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("storage");
    let temporary_path = path.with_file_name(format!(
        ".{file_name}.tmp-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));

    let mut cleanup = TemporaryFileGuard::new(temporary_path.clone());
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temporary_path)
        .await
        .map_err(|e| Error::storage(format!("failed to create temporary {description}: {e}")))?;
    cleanup.activate();

    file.write_all(contents)
        .await
        .map_err(|e| Error::storage(format!("failed to write temporary {description}: {e}")))?;
    file.sync_all()
        .await
        .map_err(|e| Error::storage(format!("failed to sync temporary {description}: {e}")))?;
    drop(file);

    fs::rename(&temporary_path, path)
        .await
        .map_err(|e| Error::storage(format!("failed to publish {description}: {e}")))?;
    cleanup.disarm();
    Ok(())
}

#[async_trait]
impl ArtifactStore for FileStorage {
    async fn put(&self, artifact: &Artifact, data: &[u8]) -> Result<()> {
        let artifact_path = self.artifact_path(artifact.id);
        let meta_path = self.artifact_meta_path(artifact.id);

        let meta_json = serde_json::to_string_pretty(artifact)
            .map_err(|e| Error::storage(format!("failed to serialize artifact metadata: {e}")))?;

        // Publish bytes before metadata so list operations never index bytes
        // that have not been written. These are separate atomic renames, not
        // a two-file transaction; a metadata publish error is returned with
        // an explicit note that the data file may already contain this write.
        write_atomic(&artifact_path, data, "artifact data").await?;
        write_atomic(&meta_path, meta_json.as_bytes(), "artifact metadata")
            .await
            .map_err(|error| {
                Error::storage(format!(
                    "artifact data was published but metadata publication failed: {error}"
                ))
            })?;

        tracing::info!(
            "stored artifact {} ({} bytes)",
            artifact.id,
            artifact.size_bytes
        );
        Ok(())
    }

    async fn get(&self, id: ArtifactId) -> Result<Vec<u8>> {
        let path = self.artifact_path(id);

        let mut file = fs::File::open(&path)
            .await
            .map_err(|e| Error::storage(format!("failed to open artifact file: {e}")))?;

        let mut data = Vec::new();
        file.read_to_end(&mut data)
            .await
            .map_err(|e| Error::storage(format!("failed to read artifact data: {e}")))?;

        Ok(data)
    }

    async fn delete(&self, id: ArtifactId) -> Result<()> {
        let artifact_path = self.artifact_path(id);
        let meta_path = self.artifact_meta_path(id);

        if artifact_path.exists() {
            fs::remove_file(&artifact_path)
                .await
                .map_err(|e| Error::storage(format!("failed to delete artifact file: {e}")))?;
        }

        if meta_path.exists() {
            fs::remove_file(&meta_path).await.map_err(|e| {
                Error::storage(format!("failed to delete artifact metadata file: {e}"))
            })?;
        }

        tracing::info!("deleted artifact {}", id);
        Ok(())
    }

    async fn get_metadata(&self, id: ArtifactId) -> Result<Artifact> {
        let meta_path = self.artifact_meta_path(id);

        let mut file = fs::File::open(&meta_path)
            .await
            .map_err(|e| Error::storage(format!("failed to open artifact metadata file: {e}")))?;

        let mut contents = Vec::new();
        file.read_to_end(&mut contents)
            .await
            .map_err(|e| Error::storage(format!("failed to read artifact metadata: {e}")))?;

        let artifact: Artifact = serde_json::from_slice(&contents)
            .map_err(|e| Error::storage(format!("failed to parse artifact metadata: {e}")))?;

        Ok(artifact)
    }

    async fn list(&self) -> Result<Vec<Artifact>> {
        let mut artifacts = Vec::new();

        let mut entries = fs::read_dir(&self.artifacts_dir)
            .await
            .map_err(|e| Error::storage(format!("failed to read artifacts directory: {e}")))?;

        while let Some(entry) = entries
            .next_entry()
            .await
            .map_err(|e| Error::storage(format!("failed to read artifact entry: {e}")))?
        {
            let path = entry.path();
            // Check if filename ends with .meta.json
            if let Some(filename) = path.file_name().and_then(|n| n.to_str()) {
                if filename.ends_with(".meta.json") {
                    let mut contents = Vec::new();
                    if let Ok(mut file) = fs::File::open(&path).await {
                        if file.read_to_end(&mut contents).await.is_ok() {
                            if let Ok(artifact) = serde_json::from_slice::<Artifact>(&contents) {
                                artifacts.push(artifact);
                            }
                        }
                    }
                }
            }
        }

        Ok(artifacts)
    }

    async fn list_by_job(&self, job_id: gitforge_common::JobId) -> Result<Vec<Artifact>> {
        let all_artifacts = ArtifactStore::list(self).await?;
        Ok(all_artifacts
            .into_iter()
            .filter(|a| a.job_id == job_id)
            .collect())
    }
}

#[async_trait]
impl CacheStore for FileStorage {
    async fn put(&self, key: CacheKey, data: Vec<u8>) -> Result<()> {
        let path = self.cache_path(&key);
        let meta_path = self.cache_meta_path(&key);

        let now = chrono::Utc::now();
        let entry = crate::cache::CacheEntry {
            key: key.clone(),
            size_bytes: data.len() as u64,
            created_at: now,
            accessed_at: now,
        };

        let meta_json = serde_json::to_string(&entry)
            .map_err(|e| Error::storage(format!("failed to serialize cache metadata: {e}")))?;

        // As with artifacts, the metadata rename follows the data rename but
        // cannot make the two files a single transaction.
        write_atomic(&path, &data, "cache data").await?;
        write_atomic(&meta_path, meta_json.as_bytes(), "cache metadata")
            .await
            .map_err(|error| {
                Error::storage(format!(
                    "cache data was published but metadata publication failed: {error}"
                ))
            })?;

        tracing::debug!("cached {} bytes at {:?}", data.len(), path);
        Ok(())
    }

    async fn get(&self, key: &CacheKey) -> Result<Option<Vec<u8>>> {
        let path = self.cache_path(key);

        if !path.exists() {
            return Ok(None);
        }

        let mut file = fs::File::open(&path)
            .await
            .map_err(|e| Error::storage(format!("failed to open cache file: {e}")))?;

        let mut data = Vec::new();
        file.read_to_end(&mut data)
            .await
            .map_err(|e| Error::storage(format!("failed to read cache data: {e}")))?;

        Ok(Some(data))
    }

    async fn delete(&self, key: &CacheKey) -> Result<()> {
        let path = self.cache_path(key);
        let meta_path = self.cache_meta_path(key);

        if path.exists() {
            fs::remove_file(&path)
                .await
                .map_err(|e| Error::storage(format!("failed to delete cache file: {e}")))?;
        }

        if meta_path.exists() {
            fs::remove_file(&meta_path).await.map_err(|e| {
                Error::storage(format!("failed to delete cache metadata file: {e}"))
            })?;
        }

        Ok(())
    }

    async fn list(&self) -> Result<Vec<CacheEntry>> {
        let mut entries = Vec::new();

        let mut dir_entries = fs::read_dir(&self.cache_dir)
            .await
            .map_err(|e| Error::storage(format!("failed to read cache directory: {e}")))?;

        while let Some(entry) = dir_entries
            .next_entry()
            .await
            .map_err(|e| Error::storage(format!("failed to read cache entry: {e}")))?
        {
            let path = entry.path();
            if let Some(filename) = path.file_name().and_then(|n| n.to_str()) {
                if filename.ends_with(".meta.json") {
                    let mut contents = Vec::new();
                    if let Ok(mut file) = fs::File::open(&path).await {
                        if file.read_to_end(&mut contents).await.is_ok() {
                            if let Ok(cache_entry) = serde_json::from_slice::<CacheEntry>(&contents)
                            {
                                entries.push(cache_entry);
                            }
                        }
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
    use tempfile::tempdir;

    #[test]
    fn test_temporary_file_guard_removes_owned_file_on_drop() {
        let dir = tempdir().unwrap();
        let path = dir.path().join(".data.tmp-owned");
        std::fs::write(&path, b"temporary").unwrap();

        let mut guard = TemporaryFileGuard::new(path.clone());
        guard.activate();
        drop(guard);

        assert!(!path.exists());
    }

    #[test]
    fn test_inactive_temporary_file_guard_does_not_remove_unowned_path() {
        let dir = tempdir().unwrap();
        let path = dir.path().join(".data.tmp-collision");
        std::fs::write(&path, b"another writer's file").unwrap();

        drop(TemporaryFileGuard::new(path.clone()));

        assert_eq!(std::fs::read(&path).unwrap(), b"another writer's file");
    }

    #[tokio::test]
    async fn test_atomic_write_replaces_without_exposing_partial_content() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("cache.data");
        let old = vec![b'o'; 256 * 1024];
        let new = vec![b'n'; 256 * 1024];
        fs::write(&path, &old).await.unwrap();

        let writer_path = path.clone();
        let writer_new = new.clone();
        let writer_old = old.clone();
        let writer = tokio::spawn(async move {
            for _ in 0..8 {
                write_atomic(&writer_path, &writer_new, "test data")
                    .await
                    .unwrap();
                write_atomic(&writer_path, &writer_old, "test data")
                    .await
                    .unwrap();
            }
        });

        loop {
            let observed = fs::read(&path).await.unwrap();
            assert!(
                observed == old || observed == new,
                "reader observed a partial or mixed publication"
            );
            if writer.is_finished() {
                break;
            }
            tokio::task::yield_now().await;
        }
        writer.await.unwrap();
    }

    #[tokio::test]
    async fn test_atomic_write_cleans_temporary_file_when_publish_fails() {
        let dir = tempdir().unwrap();
        let target = dir.path().join("occupied.data");
        fs::create_dir(&target).await.unwrap();

        assert!(write_atomic(&target, b"new data", "test data")
            .await
            .is_err());

        assert!(fs::metadata(&target).await.unwrap().is_dir());
        let mut entries = fs::read_dir(dir.path()).await.unwrap();
        while let Some(entry) = entries.next_entry().await.unwrap() {
            assert!(
                !entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".occupied.data.tmp-"),
                "failed publication left a temporary file behind"
            );
        }
    }

    #[tokio::test]
    async fn test_file_storage_artifact() {
        let dir = tempdir().unwrap();
        let storage = FileStorage::new(dir.path()).await.unwrap();

        let artifact = Artifact {
            id: ArtifactId::new(),
            job_id: gitforge_common::JobId::new(),
            name: "test-artifact".to_string(),
            path: "/fake/path".to_string(),
            checksum: "abc123".to_string(),
            size_bytes: 1024,
            content_type: None,
            created_at: chrono::Utc::now(),
        };

        // Put using explicit trait method call to disambiguate
        ArtifactStore::put(&storage, &artifact, b"hello world")
            .await
            .unwrap();

        // Get using explicit trait method call to disambiguate
        let data = ArtifactStore::get(&storage, artifact.id).await.unwrap();
        assert_eq!(data, b"hello world");

        // Get metadata
        let meta = ArtifactStore::get_metadata(&storage, artifact.id)
            .await
            .unwrap();
        assert_eq!(meta.name, "test-artifact");

        // Delete using explicit trait method call
        ArtifactStore::delete(&storage, artifact.id).await.unwrap();
        let data = ArtifactStore::get(&storage, artifact.id).await;
        assert!(data.is_err());
    }

    #[tokio::test]
    async fn test_artifact_replacement_publishes_data_and_valid_metadata() {
        let dir = tempdir().unwrap();
        let storage = FileStorage::new(dir.path()).await.unwrap();
        let id = ArtifactId::new();
        let job_id = gitforge_common::JobId::new();
        let old_data = b"previous artifact";
        let mut artifact = Artifact {
            id,
            job_id,
            name: "previous.txt".to_string(),
            path: "/fake/previous.txt".to_string(),
            checksum: "old".to_string(),
            size_bytes: old_data.len() as u64,
            content_type: Some("text/plain".to_string()),
            created_at: chrono::Utc::now(),
        };
        ArtifactStore::put(&storage, &artifact, old_data)
            .await
            .unwrap();

        let new_data = b"replacement artifact contents";
        artifact.name = "replacement.txt".to_string();
        artifact.path = "/fake/replacement.txt".to_string();
        artifact.checksum = "new".to_string();
        artifact.size_bytes = new_data.len() as u64;
        ArtifactStore::put(&storage, &artifact, new_data)
            .await
            .unwrap();

        assert_eq!(ArtifactStore::get(&storage, id).await.unwrap(), new_data);
        let metadata = ArtifactStore::get_metadata(&storage, id).await.unwrap();
        assert_eq!(metadata.name, "replacement.txt");
        assert_eq!(metadata.size_bytes, new_data.len() as u64);
        let listed = ArtifactStore::list(&storage).await.unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].name, metadata.name);
        assert_eq!(listed[0].size_bytes, metadata.size_bytes);
    }

    #[tokio::test]
    async fn test_artifact_metadata_publish_failure_reports_data_was_published() {
        let dir = tempdir().unwrap();
        let storage = FileStorage::new(dir.path()).await.unwrap();
        let artifact = Artifact {
            id: ArtifactId::new(),
            job_id: gitforge_common::JobId::new(),
            name: "partial-pair.txt".to_string(),
            path: "/fake/partial-pair.txt".to_string(),
            checksum: "new".to_string(),
            size_bytes: 4,
            content_type: None,
            created_at: chrono::Utc::now(),
        };
        fs::create_dir(storage.artifact_meta_path(artifact.id))
            .await
            .unwrap();

        let error = ArtifactStore::put(&storage, &artifact, b"data")
            .await
            .unwrap_err();

        assert!(error
            .to_string()
            .contains("artifact data was published but metadata publication failed"));
        assert_eq!(
            ArtifactStore::get(&storage, artifact.id).await.unwrap(),
            b"data"
        );
        let mut entries = fs::read_dir(&storage.artifacts_dir).await.unwrap();
        while let Some(entry) = entries.next_entry().await.unwrap() {
            assert!(
                !entry.file_name().to_string_lossy().contains(".tmp-"),
                "failed metadata publication left a temporary file behind"
            );
        }
    }

    #[tokio::test]
    async fn test_cache_metadata_publish_failure_reports_data_was_published() {
        let dir = tempdir().unwrap();
        let storage = FileStorage::new(dir.path()).await.unwrap();
        let key = CacheKey::new(gitforge_common::RepoId::new(), "partial-pair", "main");
        fs::create_dir(storage.cache_meta_path(&key)).await.unwrap();

        let error = CacheStore::put(&storage, key.clone(), b"cache bytes".to_vec())
            .await
            .unwrap_err();

        assert!(error
            .to_string()
            .contains("cache data was published but metadata publication failed"));
        assert_eq!(
            CacheStore::get(&storage, &key).await.unwrap().unwrap(),
            b"cache bytes"
        );
        let mut entries = fs::read_dir(&storage.cache_dir).await.unwrap();
        while let Some(entry) = entries.next_entry().await.unwrap() {
            assert!(
                !entry.file_name().to_string_lossy().contains(".tmp-"),
                "failed cache metadata publication left a temporary file behind"
            );
        }
    }

    #[tokio::test]
    async fn test_cache_put_and_get() {
        let dir = tempdir().unwrap();
        let storage = FileStorage::new(dir.path()).await.unwrap();

        let repo_id = gitforge_common::RepoId::new();
        let key = CacheKey::new(repo_id, "test-key", "main");
        let data = b"cache content";

        CacheStore::put(&storage, key.clone(), data.to_vec())
            .await
            .unwrap();

        let retrieved = CacheStore::get(&storage, &key).await.unwrap();
        assert!(retrieved.is_some());
        assert_eq!(retrieved.unwrap(), data);

        let replacement = b"replacement cache data";
        CacheStore::put(&storage, key.clone(), replacement.to_vec())
            .await
            .unwrap();
        assert_eq!(
            CacheStore::get(&storage, &key).await.unwrap().unwrap(),
            replacement
        );
        let entries = CacheStore::list(&storage).await.unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].key, key);
        assert_eq!(entries[0].size_bytes, replacement.len() as u64);
    }

    #[tokio::test]
    async fn test_cache_get_nonexistent() {
        let dir = tempdir().unwrap();
        let storage = FileStorage::new(dir.path()).await.unwrap();

        let repo_id = gitforge_common::RepoId::new();
        let key = CacheKey::new(repo_id, "nonexistent", "main");
        let result = CacheStore::get(&storage, &key).await.unwrap();
        assert!(result.is_none());
    }

    #[tokio::test]
    async fn test_cache_delete() {
        let dir = tempdir().unwrap();
        let storage = FileStorage::new(dir.path()).await.unwrap();

        let repo_id = gitforge_common::RepoId::new();
        let key = CacheKey::new(repo_id, "delete-me", "main");
        CacheStore::put(&storage, key.clone(), b"data".to_vec())
            .await
            .unwrap();

        // Verify it exists
        let result = CacheStore::get(&storage, &key).await.unwrap();
        assert!(result.is_some());

        // Delete and verify gone
        CacheStore::delete(&storage, &key).await.unwrap();

        let result = CacheStore::get(&storage, &key).await.unwrap();
        assert!(result.is_none());

        // List should also not include deleted entry
        let entries = CacheStore::list(&storage).await.unwrap();
        assert!(entries.is_empty());
    }

    #[tokio::test]
    async fn test_cache_list() {
        let dir = tempdir().unwrap();
        let storage = FileStorage::new(dir.path()).await.unwrap();

        let repo_id = gitforge_common::RepoId::new();
        let key1 = CacheKey::new(repo_id, "key1", "main");
        let key2 = CacheKey::new(repo_id, "key2", "main");

        // Initially empty
        let entries = CacheStore::list(&storage).await.unwrap();
        assert!(entries.is_empty());

        // Add entries
        CacheStore::put(&storage, key1.clone(), b"data1".to_vec())
            .await
            .unwrap();
        CacheStore::put(&storage, key2.clone(), b"data2".to_vec())
            .await
            .unwrap();

        // Now list should return entries
        let entries = CacheStore::list(&storage).await.unwrap();
        assert_eq!(entries.len(), 2);
    }

    #[tokio::test]
    async fn test_artifact_delete_nonexistent() {
        let dir = tempdir().unwrap();
        let storage = FileStorage::new(dir.path()).await.unwrap();

        // Deleting nonexistent artifact should not error
        let artifact_id = ArtifactId::new();
        let result = ArtifactStore::delete(&storage, artifact_id).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_artifact_get_nonexistent() {
        let dir = tempdir().unwrap();
        let storage = FileStorage::new(dir.path()).await.unwrap();

        let artifact_id = ArtifactId::new();
        let result = ArtifactStore::get(&storage, artifact_id).await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn test_multiple_artifacts() {
        let dir = tempdir().unwrap();
        let storage = FileStorage::new(dir.path()).await.unwrap();

        for i in 0..5 {
            let artifact = Artifact {
                id: ArtifactId::new(),
                job_id: gitforge_common::JobId::new(),
                name: format!("artifact-{i}"),
                path: "/fake/path".to_string(),
                checksum: format!("checksum{i}"),
                size_bytes: 1024 + i as u64,
                content_type: None,
                created_at: chrono::Utc::now(),
            };

            let data = format!("content{i}");
            ArtifactStore::put(&storage, &artifact, data.as_bytes())
                .await
                .unwrap();

            let retrieved = ArtifactStore::get(&storage, artifact.id).await.unwrap();
            assert_eq!(retrieved, data.as_bytes());
        }
    }

    #[tokio::test]
    async fn test_artifact_metadata_after_put() {
        let dir = tempdir().unwrap();
        let storage = FileStorage::new(dir.path()).await.unwrap();

        let artifact = Artifact {
            id: ArtifactId::new(),
            job_id: gitforge_common::JobId::new(),
            name: "metadata-test".to_string(),
            path: "/fake/path".to_string(),
            checksum: "abc123".to_string(),
            size_bytes: 42,
            content_type: Some("application/octet-stream".to_string()),
            created_at: chrono::Utc::now(),
        };

        ArtifactStore::put(&storage, &artifact, b"test data")
            .await
            .unwrap();

        // Get metadata
        let meta = ArtifactStore::get_metadata(&storage, artifact.id)
            .await
            .unwrap();
        assert_eq!(meta.name, "metadata-test");
        assert_eq!(meta.checksum, "abc123");
        assert_eq!(meta.size_bytes, 42);
        assert_eq!(
            meta.content_type,
            Some("application/octet-stream".to_string())
        );
    }

    #[tokio::test]
    async fn test_cache_put_get_multiple() {
        let dir = tempdir().unwrap();
        let storage = FileStorage::new(dir.path()).await.unwrap();

        let repo_id = gitforge_common::RepoId::new();

        // Put multiple cache entries
        for i in 0..3 {
            let key = CacheKey::new(repo_id, &format!("key-{i}"), "main");
            let data = format!("value{i}");
            CacheStore::put(&storage, key.clone(), data.into_bytes())
                .await
                .unwrap();
        }

        // Get them back
        for i in 0..3 {
            let key = CacheKey::new(repo_id, &format!("key-{i}"), "main");
            let retrieved = CacheStore::get(&storage, &key).await.unwrap();
            assert!(retrieved.is_some());
            assert_eq!(retrieved.unwrap(), format!("value{i}").into_bytes());
        }
    }

    #[tokio::test]
    async fn test_artifact_exactly_at_limit() {
        let dir = tempdir().unwrap();
        let storage = FileStorage::new(dir.path()).await.unwrap();

        let artifact = Artifact {
            id: ArtifactId::new(),
            job_id: gitforge_common::JobId::new(),
            name: "size-test".to_string(),
            path: "/fake/path".to_string(),
            checksum: "xyz".to_string(),
            size_bytes: 0,
            content_type: None,
            created_at: chrono::Utc::now(),
        };

        // Empty data
        ArtifactStore::put(&storage, &artifact, b"").await.unwrap();
        let data = ArtifactStore::get(&storage, artifact.id).await.unwrap();
        assert_eq!(data, b"");
    }

    #[tokio::test]
    async fn test_artifact_with_special_characters_in_name() {
        let dir = tempdir().unwrap();
        let storage = FileStorage::new(dir.path()).await.unwrap();

        let artifact = Artifact {
            id: ArtifactId::new(),
            job_id: gitforge_common::JobId::new(),
            name: "test-artifact-with-dashes_and_underscores".to_string(),
            path: "/fake/path".to_string(),
            checksum: "special".to_string(),
            size_bytes: 100,
            content_type: None,
            created_at: chrono::Utc::now(),
        };

        ArtifactStore::put(&storage, &artifact, b"special content")
            .await
            .unwrap();
        let retrieved = ArtifactStore::get(&storage, artifact.id).await.unwrap();
        assert_eq!(retrieved, b"special content");
    }

    #[tokio::test]
    async fn test_cache_overwrite() {
        let dir = tempdir().unwrap();
        let storage = FileStorage::new(dir.path()).await.unwrap();

        let repo_id = gitforge_common::RepoId::new();
        let key = CacheKey::new(repo_id, "overwrite-test", "main");

        // Put first value
        CacheStore::put(&storage, key.clone(), b"first".to_vec())
            .await
            .unwrap();
        let first = CacheStore::get(&storage, &key).await.unwrap();
        assert_eq!(first.unwrap(), b"first");

        // Overwrite with second value
        CacheStore::put(&storage, key.clone(), b"second".to_vec())
            .await
            .unwrap();
        let second = CacheStore::get(&storage, &key).await.unwrap();
        assert_eq!(second.unwrap(), b"second");
    }

    #[tokio::test]
    async fn test_artifact_list() {
        let dir = tempdir().unwrap();
        let storage = FileStorage::new(dir.path()).await.unwrap();

        // List should be empty initially
        let artifacts = ArtifactStore::list(&storage).await.unwrap();
        assert!(artifacts.is_empty());

        // Add an artifact
        let artifact = Artifact {
            id: ArtifactId::new(),
            job_id: gitforge_common::JobId::new(),
            name: "list-test".to_string(),
            path: "/fake/path".to_string(),
            checksum: "abc123".to_string(),
            size_bytes: 100,
            content_type: None,
            created_at: chrono::Utc::now(),
        };
        ArtifactStore::put(&storage, &artifact, b"test data")
            .await
            .unwrap();

        // List should have one artifact
        let artifacts = ArtifactStore::list(&storage).await.unwrap();
        assert_eq!(artifacts.len(), 1);
        assert_eq!(artifacts[0].name, "list-test");
    }

    #[tokio::test]
    async fn test_artifact_list_by_job() {
        let dir = tempdir().unwrap();
        let storage = FileStorage::new(dir.path()).await.unwrap();

        let job_id = gitforge_common::JobId::new();
        let other_job_id = gitforge_common::JobId::new();

        // Add artifact for job_id
        let artifact1 = Artifact {
            id: ArtifactId::new(),
            job_id,
            name: "job-artifact".to_string(),
            path: "/fake/path1".to_string(),
            checksum: "abc123".to_string(),
            size_bytes: 100,
            content_type: None,
            created_at: chrono::Utc::now(),
        };
        ArtifactStore::put(&storage, &artifact1, b"data1")
            .await
            .unwrap();

        // Add artifact for other_job_id
        let artifact2 = Artifact {
            id: ArtifactId::new(),
            job_id: other_job_id,
            name: "other-job-artifact".to_string(),
            path: "/fake/path2".to_string(),
            checksum: "def456".to_string(),
            size_bytes: 200,
            content_type: None,
            created_at: chrono::Utc::now(),
        };
        ArtifactStore::put(&storage, &artifact2, b"data2")
            .await
            .unwrap();

        // List by job_id should return only artifact1
        let artifacts = ArtifactStore::list_by_job(&storage, job_id).await.unwrap();
        assert_eq!(artifacts.len(), 1);
        assert_eq!(artifacts[0].name, "job-artifact");

        // List by other_job_id should return only artifact2
        let artifacts = ArtifactStore::list_by_job(&storage, other_job_id)
            .await
            .unwrap();
        assert_eq!(artifacts.len(), 1);
        assert_eq!(artifacts[0].name, "other-job-artifact");
    }

    #[tokio::test]
    async fn test_artifact_list_by_job_none() {
        let dir = tempdir().unwrap();
        let storage = FileStorage::new(dir.path()).await.unwrap();

        let job_id = gitforge_common::JobId::new();

        // List by job_id with no artifacts should return empty
        let artifacts = ArtifactStore::list_by_job(&storage, job_id).await.unwrap();
        assert!(artifacts.is_empty());
    }

    #[tokio::test]
    async fn test_artifact_list_multiple() {
        let dir = tempdir().unwrap();
        let storage = FileStorage::new(dir.path()).await.unwrap();

        let job_id = gitforge_common::JobId::new();

        // Add multiple artifacts for same job
        for i in 0..5 {
            let artifact = Artifact {
                id: ArtifactId::new(),
                job_id,
                name: format!("artifact-{i}"),
                path: format!("/fake/path{i}"),
                checksum: format!("checksum{i}"),
                size_bytes: 100 + i as u64,
                content_type: None,
                created_at: chrono::Utc::now(),
            };
            ArtifactStore::put(&storage, &artifact, format!("data{i}").as_bytes())
                .await
                .unwrap();
        }

        let artifacts = ArtifactStore::list_by_job(&storage, job_id).await.unwrap();
        assert_eq!(artifacts.len(), 5);
    }

    #[tokio::test]
    async fn test_artifact_list_all_jobs() {
        let dir = tempdir().unwrap();
        let storage = FileStorage::new(dir.path()).await.unwrap();

        let job1 = gitforge_common::JobId::new();
        let job2 = gitforge_common::JobId::new();

        // Add artifacts for different jobs
        for (i, job_id) in [job1, job1, job2].iter().enumerate() {
            let artifact = Artifact {
                id: ArtifactId::new(),
                job_id: *job_id,
                name: format!("artifact-{i}"),
                path: format!("/fake/path{i}"),
                checksum: format!("checksum{i}"),
                size_bytes: 100,
                content_type: None,
                created_at: chrono::Utc::now(),
            };
            ArtifactStore::put(&storage, &artifact, format!("data{i}").as_bytes())
                .await
                .unwrap();
        }

        // list() should return all artifacts
        let all = ArtifactStore::list(&storage).await.unwrap();
        assert_eq!(all.len(), 3);

        // list_by_job should filter correctly
        let job1_artifacts = ArtifactStore::list_by_job(&storage, job1).await.unwrap();
        assert_eq!(job1_artifacts.len(), 2);
    }

    #[tokio::test]
    async fn test_artifact_list_empty_directory() {
        let dir = tempdir().unwrap();
        let storage = FileStorage::new(dir.path()).await.unwrap();

        // Empty artifacts directory
        let artifacts = ArtifactStore::list(&storage).await.unwrap();
        assert!(artifacts.is_empty());
    }

    #[tokio::test]
    async fn test_artifact_overwrite() {
        let dir = tempdir().unwrap();
        let storage = FileStorage::new(dir.path()).await.unwrap();

        let artifact_id = ArtifactId::new();
        let job_id = gitforge_common::JobId::new();

        let artifact = Artifact {
            id: artifact_id,
            job_id,
            name: "overwrite-test".to_string(),
            path: "/fake/path".to_string(),
            checksum: "original".to_string(),
            size_bytes: 100,
            content_type: None,
            created_at: chrono::Utc::now(),
        };

        // First write
        ArtifactStore::put(&storage, &artifact, b"original data")
            .await
            .unwrap();
        let data1 = ArtifactStore::get(&storage, artifact_id).await.unwrap();
        assert_eq!(data1, b"original data");

        // Overwrite with same ID
        let artifact2 = Artifact {
            id: artifact_id,
            job_id,
            name: "overwrite-test".to_string(),
            path: "/fake/path".to_string(),
            checksum: "updated".to_string(),
            size_bytes: 200,
            content_type: None,
            created_at: chrono::Utc::now(),
        };
        ArtifactStore::put(&storage, &artifact2, b"updated data")
            .await
            .unwrap();
        let data2 = ArtifactStore::get(&storage, artifact_id).await.unwrap();
        assert_eq!(data2, b"updated data");
    }

    /// Stamp a cache entry's data file with an explicit mtime so the
    /// oldest-first eviction order is deterministic regardless of the
    /// filesystem's timestamp resolution.
    fn set_mtime(path: &std::path::Path, when: std::time::SystemTime) {
        let file = std::fs::OpenOptions::new()
            .write(true)
            .open(path)
            .unwrap();
        file.set_modified(when).unwrap();
    }

    #[tokio::test]
    async fn test_evict_cache_over_is_noop_below_cap() {
        let dir = tempdir().unwrap();
        let storage = FileStorage::new(dir.path()).await.unwrap();
        let key = CacheKey::new(gitforge_common::RepoId::new(), "k", "main");
        CacheStore::put(&storage, key.clone(), vec![1u8; 100])
            .await
            .unwrap();

        // A cap above current usage evicts nothing.
        let reclaimed = storage.evict_cache_over(1024 * 1024).await.unwrap();
        assert_eq!(reclaimed, 0);
        assert!(CacheStore::get(&storage, &key).await.unwrap().is_some());
    }

    #[tokio::test]
    async fn test_evict_cache_over_removes_oldest_first() {
        let dir = tempdir().unwrap();
        let storage = FileStorage::new(dir.path()).await.unwrap();

        // Three entries with distinct data sizes and explicit mtimes so the
        // oldest-first ordering is deterministic.
        let now = std::time::SystemTime::now();
        let hours_ago = |h: u64| now - std::time::Duration::from_secs(h * 3600);
        let keys: Vec<CacheKey> = (0..3)
            .map(|i| {
                CacheKey::new(
                    gitforge_common::RepoId::new(),
                    &format!("key-{i}"),
                    "main",
                )
            })
            .collect();
        let data_sizes = [300usize, 200usize, 100usize];
        for (i, key) in keys.iter().enumerate() {
            CacheStore::put(&storage, key.clone(), vec![0u8; data_sizes[i]])
                .await
                .unwrap();
            // keys[0] is oldest, keys[2] is newest.
            set_mtime(&storage.cache_path(key), hours_ago(3 - i as u64));
        }

        let total = crate::usage::disk_usage_bytes(&storage.cache_dir);
        let oldest_meta = fs::metadata(storage.cache_meta_path(&keys[0]))
            .await
            .unwrap()
            .len();
        // A cap just below total-minus-the-oldest-entry forces eviction of
        // exactly the oldest entry.
        let cap = total - data_sizes[0] as u64 - oldest_meta;
        let reclaimed = storage.evict_cache_over(cap).await.unwrap();

        assert_eq!(reclaimed, data_sizes[0] as u64 + oldest_meta);
        assert!(CacheStore::get(&storage, &keys[0]).await.unwrap().is_none());
        assert!(CacheStore::get(&storage, &keys[1]).await.unwrap().is_some());
        assert!(CacheStore::get(&storage, &keys[2]).await.unwrap().is_some());
        let after = crate::usage::disk_usage_bytes(&storage.cache_dir);
        assert_eq!(reclaimed, total - after);
    }
}
