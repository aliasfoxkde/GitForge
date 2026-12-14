//! Ref version metadata model
//!
//! Tracks ref version chains: tip commit, supplying pack ID, parent ref version.
//! Enables pack reuse across branches and correct pack assembly.
//! Each row is immutable (append-only); updates are inserts.

use chrono::{DateTime, Utc};
use gitforge_common::RepoId;
use serde::{Deserialize, Serialize};

/// A single version of a ref (branch, tag, etc.)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RefVersion {
    /// Unique identifier for this ref version entry
    pub id: uuid::Uuid,
    /// Repository this ref belongs to
    pub repo_id: RepoId,
    /// Git ref name (e.g. "refs/heads/main", "refs/tags/v1.0")
    pub ref_name: String,
    /// Tip commit SHA-256 (hex)
    pub tip_commit: String,
    /// CAS pack ID containing the objects for this ref version
    pub pack_id: String,
    /// Parent ref version ID (allows chain traversal)
    pub parent_ref_version_id: Option<uuid::Uuid>,
    /// When this ref version was created
    pub created_at: DateTime<Utc>,
}

impl RefVersion {
    /// Create a new ref version
    pub fn new(
        repo_id: RepoId,
        ref_name: String,
        tip_commit: String,
        pack_id: String,
        parent_ref_version_id: Option<uuid::Uuid>,
    ) -> Self {
        Self {
            id: uuid::Uuid::new_v4(),
            repo_id,
            ref_name,
            tip_commit,
            pack_id,
            parent_ref_version_id,
            created_at: Utc::now(),
        }
    }

    /// Check if this is the first version (no parent)
    pub fn is_first(&self) -> bool {
        self.parent_ref_version_id.is_none()
    }
}



#[cfg(test)]
mod tests {
    use super::*;
    use gitforge_common::RepoId;

    #[test]
    fn test_ref_version_new() {
        let rv = RefVersion::new(
            RepoId::new(),
            "refs/heads/main".to_string(),
            "abc123def456".to_string(),
            "pack-001".to_string(),
            None,
        );
        assert!(rv.is_first());
        assert_eq!(rv.ref_name, "refs/heads/main");
        assert_eq!(rv.tip_commit, "abc123def456");
        assert_eq!(rv.pack_id, "pack-001");
    }

    #[test]
    fn test_ref_version_with_parent() {
        let parent_id = uuid::Uuid::new_v4();
        let rv = RefVersion::new(
            RepoId::new(),
            "refs/heads/feature".to_string(),
            "def456ghi789".to_string(),
            "pack-002".to_string(),
            Some(parent_id),
        );
        assert!(!rv.is_first());
        assert_eq!(rv.parent_ref_version_id, Some(parent_id));
    }
}
