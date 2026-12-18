//! LSM-style background pack compaction service
//!
//! Implements OpenAI's Pando compaction strategy:
//! - L0: smallest-unit packs created by pushes
//! - L1-L3: progressively larger covers grouping wider ranges
//! - When a cover is sufficiently filled, reconstruct objects into a single pack
//! - Lower-level packs retained for readers slightly behind

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use gitforge_common::{Error, ErrorKind, Result};
use tokio::sync::RwLock;
use tracing::{debug, info, warn};

use crate::store::CasStore;

/// Pack level in the LSM hierarchy (L0 = smallest, L3 = largest)
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub enum PackLevel {
    #[default]
    L0,
    L1,
    L2,
    L3,
}

/// Metadata for a pack in the compaction hierarchy
#[derive(Debug, Clone)]
pub struct PackMetadata {
    /// SHA-256 hash of the pack
    pub hash: String,
    /// Current level in the hierarchy
    pub level: PackLevel,
    /// Number of objects in the pack
    pub object_count: usize,
    /// Size in bytes
    pub size_bytes: u64,
    /// Ref version range covered (start, end)
    pub ref_version_range: Option<(i64, i64)>,
    /// When this pack was created
    pub created_at: chrono::DateTime<chrono::Utc>,
}

/// Compaction service configuration
#[derive(Debug, Clone)]
pub struct CompactionConfig {
    /// Minimum number of L0 packs to trigger compaction
    pub l0_threshold: usize,
    /// Minimum fill ratio (0.0-1.0) to trigger compaction at a level
    pub fill_ratio_threshold: f64,
    /// Maximum number of packs to compact in one operation
    pub max_packs_per_compaction: usize,
    /// Interval between compaction checks
    pub check_interval: Duration,
}

impl Default for CompactionConfig {
    fn default() -> Self {
        Self {
            l0_threshold: 10,
            fill_ratio_threshold: 0.7,
            max_packs_per_compaction: 50,
            check_interval: Duration::from_secs(300), // 5 minutes
        }
    }
}

/// Background pack compaction service
pub struct CompactionService {
    cas: CasStore,
    config: CompactionConfig,
    /// Pack metadata indexed by hash
    pack_metadata: Arc<RwLock<HashMap<String, PackMetadata>>>,
    /// Level statistics: count and total size per level
    level_stats: Arc<RwLock<HashMap<PackLevel, (usize, u64)>>>,
}

impl CompactionService {
    /// Create a new compaction service
    pub fn new(cas: CasStore, config: CompactionConfig) -> Self {
        Self {
            cas,
            config,
            pack_metadata: Arc::new(RwLock::new(HashMap::new())),
            level_stats: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    /// Register a new pack in the compaction hierarchy
    pub async fn register_pack(&self, metadata: PackMetadata) -> Result<()> {
        let mut pack_metadata = self.pack_metadata.write().await;
        let mut level_stats = self.level_stats.write().await;

        let level = metadata.level;
        let entry = level_stats.entry(level).or_insert((0, 0));
        entry.0 += 1;
        entry.1 += metadata.size_bytes;

        debug!(
            hash = %metadata.hash,
            level = ?level,
            size = metadata.size_bytes,
            "registered pack in compaction hierarchy"
        );
        
        pack_metadata.insert(metadata.hash.clone(), metadata);
        Ok(())
    }

    /// Check if compaction is needed at any level
    pub async fn needs_compaction(&self) -> bool {
        let level_stats = self.level_stats.read().await;
        
        // Check L0 threshold
        if let Some((count, _)) = level_stats.get(&PackLevel::L0) {
            if *count >= self.config.l0_threshold {
                return true;
            }
        }

        // Check fill ratios for higher levels
        for level in [PackLevel::L1, PackLevel::L2, PackLevel::L3] {
            if let Some((count, total_size)) = level_stats.get(&level) {
                if *count > 0 {
                    let avg_size = *total_size as f64 / *count as f64;
                    // If average size is below threshold, might need compaction
                    if avg_size < 1_000_000.0 { // 1MB threshold
                        return true;
                    }
                }
            }
        }

        false
    }

    /// Run one compaction cycle
    pub async fn compact(&self) -> Result<CompactionOutcome> {
        let mut outcome = CompactionOutcome::default();

        // Check if compaction is needed
        if !self.needs_compaction().await {
            return Ok(outcome);
        }

        info!("starting compaction cycle");

        // Get L0 packs that need compaction
        let l0_packs = self.get_packs_at_level(PackLevel::L0).await;
        
        if l0_packs.len() < self.config.l0_threshold {
            debug!("L0 pack count below threshold, skipping compaction");
            return Ok(outcome);
        }

        // Select packs to compact (up to max_packs_per_compaction)
        let packs_to_compact: Vec<PackMetadata> = l0_packs
            .into_iter()
            .take(self.config.max_packs_per_compaction)
            .collect();

        if packs_to_compact.is_empty() {
            return Ok(outcome);
        }

        let num_packs = packs_to_compact.len();

        // Compact packs into L1
        match self.compact_packs(packs_to_compact, PackLevel::L1).await {
            Ok(new_pack_hash) => {
                outcome.packs_compacted = num_packs;
                outcome.new_pack_hash = Some(new_pack_hash.clone());
                outcome.level = PackLevel::L1;
                info!(
                    packs = num_packs,
                    new_hash = %new_pack_hash,
                    "compacted L0 packs into L1"
                );
            }
            Err(e) => {
                warn!(error = %e, "compaction failed");
                outcome.errors.push(e.to_string());
            }
        }

        Ok(outcome)
    }

    /// Get all packs at a specific level
    async fn get_packs_at_level(&self, level: PackLevel) -> Vec<PackMetadata> {
        let pack_metadata = self.pack_metadata.read().await;
        pack_metadata
            .values()
            .filter(|m| m.level == level)
            .cloned()
            .collect()
    }

    /// Compact a set of packs into a new pack at the target level
    async fn compact_packs(
        &self,
        packs: Vec<PackMetadata>,
        target_level: PackLevel,
    ) -> Result<String> {
        if packs.is_empty() {
            return Err(Error::new(
                ErrorKind::Storage,
                "cannot compact empty pack set",
            ));
        }

        // TODO: Implement actual pack merging logic
        // For now, this is a stub that would:
        // 1. Read all pack files from CAS
        // 2. Merge their object lists
        // 3. Create a new consolidated pack
        // 4. Store it in CAS
        // 5. Update metadata and level stats
        // 6. Remove old packs from metadata (but keep files for now)

        let total_size: u64 = packs.iter().map(|p| p.size_bytes).sum();
        let total_objects: usize = packs.iter().map(|p| p.object_count).sum();

        // Generate a new hash for the compacted pack
        // In real implementation, this would be the hash of the merged pack content
        let new_hash = format!("compacted-{:x}", total_size);

        // Register the new pack
        let new_metadata = PackMetadata {
            hash: new_hash.clone(),
            level: target_level,
            object_count: total_objects,
            size_bytes: total_size,
            ref_version_range: None, // TODO: compute from source packs
            created_at: chrono::Utc::now(),
        };

        self.register_pack(new_metadata).await?;

        // Remove old packs from metadata
        {
            let mut pack_metadata = self.pack_metadata.write().await;
            let mut level_stats = self.level_stats.write().await;

            for pack in &packs {
                pack_metadata.remove(&pack.hash);
                if let Some(entry) = level_stats.get_mut(&pack.level) {
                    entry.0 = entry.0.saturating_sub(1);
                    entry.1 = entry.1.saturating_sub(pack.size_bytes);
                }
            }
        }

        Ok(new_hash)
    }

    /// Start the background compaction worker
    pub async fn start_worker(self: Arc<Self>) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(self.config.check_interval);
            
            loop {
                interval.tick().await;
                
                if let Err(e) = self.compact().await {
                    warn!(error = %e, "compaction cycle failed");
                }
            }
        })
    }
}

/// Result of a compaction operation
#[derive(Debug, Default)]
pub struct CompactionOutcome {
    /// Number of packs compacted
    pub packs_compacted: usize,
    /// Hash of the new compacted pack
    pub new_pack_hash: Option<String>,
    /// Target level of the new pack
    pub level: PackLevel,
    /// Errors encountered
    pub errors: Vec<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_compaction_config_default() {
        let config = CompactionConfig::default();
        assert_eq!(config.l0_threshold, 10);
        assert_eq!(config.fill_ratio_threshold, 0.7);
        assert_eq!(config.max_packs_per_compaction, 50);
    }

    #[test]
    fn test_pack_level_ordering() {
        assert!(PackLevel::L0 < PackLevel::L1);
        assert!(PackLevel::L1 < PackLevel::L2);
        assert!(PackLevel::L2 < PackLevel::L3);
    }
}