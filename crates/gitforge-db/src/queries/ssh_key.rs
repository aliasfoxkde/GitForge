//! // SSH Key Queries
//!
//! //_ssh_key query implementations.

//! [domain] query implementations.

use crate::connection::{acquire_timed, begin_immediate};
use crate::models::*;
use crate::Pool;
use gitforge_common::{Error, Result};
use sqlx::Row;
use chrono::{DateTime, Utc};
use uuid::Uuid;
use crate::queries::shared::*;
use gitforge_common::{SshKeyId, UserId};


pub struct SshKeyQueries;

impl SshKeyQueries {
    /// Register a new SSH public key for a user. Duplicate fingerprints are
    /// rejected: one public key maps to exactly one account.
    pub async fn create(pool: &Pool, key: &crate::models::SshKey) -> Result<()> {
        sqlx::query(
            r#"
            INSERT INTO ssh_keys (id, user_id, name, fingerprint, public_key, created_at)
            VALUES (?, ?, ?, ?, ?, ?)
            "#,
        )
        .bind(key.id.to_string())
        .bind(key.user_id.to_string())
        .bind(&key.name)
        .bind(&key.fingerprint)
        .bind(&key.public_key)
        .bind(key.created_at.to_rfc3339())
        .execute(pool.pool())
        .await
        .map_err(|e| {
            if e.to_string().contains("UNIQUE constraint failed") {
                Error::invalid_input(format!(
                    "ssh key fingerprint {} is already registered",
                    key.fingerprint
                ))
            } else {
                Error::database(format!("failed to create ssh key: {e}"))
            }
        })?;
        Ok(())
    }

    /// Get a key record by id.
    pub async fn get(pool: &Pool, id: SshKeyId) -> Result<Option<crate::models::SshKey>> {
        let row = sqlx::query("SELECT * FROM ssh_keys WHERE id = ?")
            .bind(id.to_string())
            .fetch_optional(pool.pool())
            .await
            .map_err(|e| Error::database(format!("failed to get ssh key: {e}")))?;

        row.map(hydrate_ssh_key).transpose()
    }

    /// Look up a key by its OpenSSH fingerprint — the identity the git
    /// transport's public-key authentication resolves against.
    pub async fn find_by_fingerprint(
        pool: &Pool,
        fingerprint: &str,
    ) -> Result<Option<crate::models::SshKey>> {
        let row = sqlx::query("SELECT * FROM ssh_keys WHERE fingerprint = ?")
            .bind(fingerprint)
            .fetch_optional(pool.pool())
            .await
            .map_err(|e| {
                Error::database(format!("failed to look up ssh key by fingerprint: {e}"))
            })?;

        row.map(hydrate_ssh_key).transpose()
    }

    /// List every key registered to a user, newest first.
    pub async fn list_by_user(pool: &Pool, user_id: UserId) -> Result<Vec<crate::models::SshKey>> {
        let rows = sqlx::query("SELECT * FROM ssh_keys WHERE user_id = ? ORDER BY created_at DESC")
            .bind(user_id.to_string())
            .fetch_all(pool.pool())
            .await
            .map_err(|e| Error::database(format!("failed to list ssh keys: {e}")))?;

        rows.into_iter().map(hydrate_ssh_key).collect()
    }

    /// Delete a key by id, but only when it belongs to `user_id`. Returns
    /// whether a row was removed.
    pub async fn delete_owned(pool: &Pool, id: SshKeyId, user_id: UserId) -> Result<bool> {
        let result = sqlx::query("DELETE FROM ssh_keys WHERE id = ? AND user_id = ?")
            .bind(id.to_string())
            .bind(user_id.to_string())
            .execute(pool.pool())
            .await
            .map_err(|e| Error::database(format!("failed to delete ssh key: {e}")))?;
        Ok(result.rows_affected() == 1)
    }
}
