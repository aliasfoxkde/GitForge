//! Pack cache for git pack reuse
//!
//! Stores packs in CAS after receive-pack, serves cached packs on fetch.
//! Enables pack reuse across branches and reduces redundant pack generation.

use gitforge_cas::CasStore;
use std::path::{Path, PathBuf};
use tracing::{debug, info, warn};

/// Pack cache for storing and retrieving git packs.
pub struct PackCache {
    cas: CasStore,
}

impl PackCache {
    /// Create a new pack cache with the given CAS store.
    pub fn new(cas: CasStore) -> Self {
        Self { cas }
    }

    /// Cache new packs from a repository's .git/objects/pack/ directory.
    ///
    /// Scans for .pack files and stores them in CAS by their SHA-256 hash.
    /// Returns the number of packs cached.
    pub async fn cache_new_packs(
        &self,
        repo_path: &Path,
    ) -> Result<usize, Box<dyn std::error::Error>> {
        let pack_dir = repo_path.join(".git").join("objects").join("pack");
        if !pack_dir.exists() {
            return Ok(0);
        }

        let mut cached = 0;
        let mut entries = tokio::fs::read_dir(&pack_dir).await?;

        while let Some(entry) = entries.next_entry().await? {
            let path = entry.path();
            if !Self::is_pack_file(&path) {
                continue;
            }

            match self.cache_pack(&path).await {
                Ok(hash) => {
                    debug!(hash = %hash, path = %path.display(), "cached pack");
                    cached += 1;
                }
                Err(e) => {
                    warn!(path = %path.display(), error = %e, "failed to cache pack");
                }
            }
        }

        if cached > 0 {
            info!(count = cached, "cached new packs");
        }

        Ok(cached)
    }

    /// Cache a single pack file in CAS.
    ///
    /// Returns the SHA-256 hash of the pack.
    pub async fn cache_pack(&self, pack_path: &Path) -> Result<String, Box<dyn std::error::Error>> {
        let bytes = tokio::fs::read(pack_path).await?;
        let blob_hash = self.cas.put(&bytes).await?;
        Ok(blob_hash.0)
    }

    /// Serve a pack from CAS by its SHA-256 hash.
    ///
    /// Returns the pack bytes if found.
    pub async fn serve_pack(
        &self,
        hash: &str,
    ) -> Result<Option<Vec<u8>>, Box<dyn std::error::Error>> {
        match self
            .cas
            .get(&gitforge_cas::store::BlobHash(hash.to_string()))
            .await
        {
            Ok(bytes) => Ok(Some(bytes)),
            Err(_) => Ok(None),
        }
    }

    /// Find matching packs for a set of wanted objects.
    ///
    /// This is a stub for P2; full implementation requires pack-index parsing.
    pub async fn find_matching_packs(
        &self,
        _wants: &[String],
    ) -> Result<Vec<String>, Box<dyn std::error::Error>> {
        // TODO: Implement pack-index parsing to find packs containing wanted objects
        Ok(vec![])
    }

    /// Check if a file is a pack file (.pack or .idx).
    fn is_pack_file(path: &Path) -> bool {
        matches!(
            path.extension().and_then(|s| s.to_str()),
            Some("pack") | Some("idx")
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_is_pack_file() {
        assert!(PackCache::is_pack_file(Path::new("pack-abc123.pack")));
        assert!(PackCache::is_pack_file(Path::new("pack-abc123.idx")));
        assert!(!PackCache::is_pack_file(Path::new("README.md")));
        assert!(!PackCache::is_pack_file(Path::new("config")));
    }
}
