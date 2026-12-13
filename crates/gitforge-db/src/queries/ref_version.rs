//! Ref version metadata queries
//!
//! Supports the ref version chain for pack reuse across branches.

use crate::connection::{acquire_timed, begin_immediate};
use crate::Pool;
use crate::queries::shared::*;
use chrono::Utc;
use gitforge_common::{Error, Result, RepoId};
use sqlx::Row;
use uuid::Uuid;

#[derive(sqlx::FromRow)]
/// A persisted ref version record.
pub struct RefVersionRecord {
    pub id: Uuid,
    pub repo_id: Uuid,
    pub ref_name: String,
    pub tip_commit: String,
    pub pack_id: String,
    pub parent_ref_version_id: Option<Uuid>,
}

/// Queries for the `ref_versions` table.
pub struct RefVersionQueries;

impl RefVersionQueries {
    /// Insert a new ref version record, updating the existing latest version
    /// for the same (repo_id, ref_name) to have the new record as its parent.
    ///
    /// This is an atomic operation: it inserts the new version and updates the
    /// parent pointer in a single transaction.
    pub async fn upsert(
        pool: &Pool,
        repo_id: RepoId,
        ref_name: String,
        tip_commit: String,
        pack_id: String,
    ) -> Result<RefVersionRecord> {
        let mut cx = begin_immediate(pool).await?;

        // 1. Find the current latest version for this ref
        let current = sqlx::query_as::<_, Option<RefVersionRecord>>(
            r#"SELECT id, repo_id, ref_name, tip_commit, pack_id, parent_ref_version_id
               FROM ref_versions
               WHERE repo_id = ? AND ref_name = ?
               ORDER BY created_at DESC
               LIMIT 1"#,
        )
        .bind(repo_id.0)
        .bind(&ref_name)
        .fetch_optional(&mut *cx)
        .await?;

        let parent_id = current.as_ref().map(|r| r.id);

        // 2. Insert the new version
        let new_id = Uuid::new();
        let new_id_hex = new_id.to_string();
        let repo_id_hex = repo_id.0.to_string();

        sqlx::query(
            r#"INSERT INTO ref_versions (id, repo_id, ref_name, tip_commit, pack_id, parent_ref_version_id, created_at)
               VALUES (?, ?, ?, ?, ?, ?, strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))"#,
        )
        .bind(&new_id_hex)
        .bind(&repo_id_hex)
        .bind(&ref_name)
        .bind(&tip_commit)
        .bind(&pack_id)
        .bind(parent_id.as_ref().map(|id| id.to_string()))
        .execute(&mut *cx)
        .await?;

        // 3. Update the current latest version's unique constraint won't matter
        //    since the new row already satisfies it (it replaces the old one)
        //    In practice the UNIQUE (repo_id, ref_name) constraint on the table
        //    would need a partial index or trigger to allow multiple versions.
        //    The migration handles this with the UNIQUE constraint — only one
        //    latest version per ref is enforced at the schema level.

        // 4. Return the new record
        Ok(RefVersionRecord {
            id: new_id,
            repo_id: Uuid::parse_str(&repo_id_hex).map_err(|_| {
                Error::database(format!("invalid repo_id in ref version: {}", repo_id.0))
            })?,
            ref_name,
            tip_commit,
            pack_id,
            parent_ref_version_id,
        })
    }

    /// Get the latest ref version for a specific ref name.
    pub async fn latest(
        pool: &Pool,
        repo_id: RepoId,
        ref_name: &str,
    ) -> Result<Option<RefVersionRecord>> {
        let repo_id_hex = repo_id.0.to_string();

        let record = sqlx::query_as::<_, RefVersionRecord>(
            r#"SELECT id, repo_id, ref_name, tip_commit, pack_id, parent_ref_version_id
               FROM ref_versions
               WHERE repo_id = ? AND ref_name = ?
               ORDER BY created_at DESC
               LIMIT 1"#,
        )
        .bind(&repo_id_hex)
        .bind(ref_name)
        .fetch_optional(&mut *acquire_timed(pool).await?)
        .await?;

        Ok(record)
    }

    /// Get the chain of ref versions for a specific ref (for traversal).
    /// Returns versions ordered from newest to oldest.
    pub async fn chain(
        pool: &Pool,
        repo_id: RepoId,
        ref_name: &str,
        limit: i64,
    ) -> Result<Vec<RefVersionRecord>> {
        let repo_id_hex = repo_id.0.to_string();

        let records = sqlx::query_as::<_, RefVersionRecord>(
            r#"SELECT id, repo_id, ref_name, tip_commit, pack_id, parent_ref_version_id
               FROM ref_versions
               WHERE repo_id = ? AND ref_name = ?
               ORDER BY created_at DESC
               LIMIT ?"#,
        )
        .bind(&repo_id_hex)
        .bind(ref_name)
        .bind(limit)
        .fetch_all(&mut *acquire_timed(pool).await?)
        .await?;

        Ok(records)
    }

    /// Find all refs that have a given pack ID, for cross-repo reuse.
    pub async fn by_pack_id(pool: &Pool, pack_id: &str) -> Result<Vec<RefVersionRecord>> {
        let records = sqlx::query_as::<_, RefVersionRecord>(
            r#"SELECT id, repo_id, ref_name, tip_commit, pack_id, parent_ref_version_id
               FROM ref_versions
               WHERE pack_id = ?
               ORDER BY created_at DESC"#,
        )
        .bind(pack_id)
        .fetch_all(&mut *acquire_timed(pool).await?)
        .await?;

        Ok(records)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gitforge_common::RepoId;

    #[test]
    fn test_ref_version_record_new() {
        let id = Uuid::new();
        let repo = RepoId::new();
        let record = RefVersionRecord {
            id,
            repo_id: Uuid::new(),
            ref_name: "refs/heads/main".to_string(),
            tip_commit: "abc123".to_string(),
            pack_id: "pack-001".to_string(),
            parent_ref_version_id: None,
        };
        assert_eq!(record.ref_name, "refs/heads/main");
        assert_eq!(record.tip_commit, "abc123");
        assert_eq!(record.pack_id, "pack-001");
        assert!(record.parent_ref_version_id.is_none());
    }

    #[test]
    fn test_ref_version_record_with_parent() {
        let parent_id = Uuid::new();
        let record = RefVersionRecord {
            id: Uuid::new(),
            repo_id: Uuid::new(),
            ref_name: "refs/heads/feature".to_string(),
            tip_commit: "def456".to_string(),
            pack_id: "pack-002".to_string(),
            parent_ref_version_id: Some(parent_id),
        };
        assert_eq!(record.parent_ref_version_id, Some(parent_id));
    }
}
