//! refresh_token query implementations.
//!
use crate::connection::{acquire_timed, begin_immediate};
use crate::models::*;
use crate::Pool;
use gitforge_common::{Error, Result};
use sqlx::Row;
use chrono::{DateTime, Utc};
use uuid::Uuid;
use crate::queries::shared::*;
use gitforge_common::{UserId};


pub struct RefreshTokenRow {
    pub user_id: UserId,
    pub token_hash: String,
    pub expires_at: DateTime<Utc>,
    pub revoked_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
}

pub struct RefreshTokenQueries;

impl RefreshTokenQueries {
    /// Store a refresh token (digest only) for a user.
    pub async fn create(
        pool: &Pool,
        user_id: UserId,
        token_hash: &str,
        expires_at: DateTime<Utc>,
    ) -> Result<()> {
        sqlx::query(
            r#"
            INSERT INTO refresh_tokens (id, user_id, token_hash, created_at, expires_at)
            VALUES (?, ?, ?, ?, ?)
            "#,
        )
        .bind(Uuid::new_v4().to_string())
        .bind(user_id.to_string())
        .bind(token_hash)
        .bind(Utc::now().to_rfc3339())
        .bind(expires_at.to_rfc3339())
        .execute(pool.pool())
        .await
        .map_err(|e| Error::database(format!("failed to create refresh token: {e}")))?;
        Ok(())
    }

    /// Look up a live (unrevoked, unexpired) token row by its hash.
    pub async fn find_active_by_hash(
        pool: &Pool,
        token_hash: &str,
    ) -> Result<Option<RefreshTokenRow>> {
        let row = sqlx::query(
            r#"
            SELECT user_id, token_hash, expires_at, revoked_at, created_at
            FROM refresh_tokens
            WHERE token_hash = ?
              AND revoked_at IS NULL
              AND expires_at > ?
            "#,
        )
        .bind(token_hash)
        .bind(Utc::now().to_rfc3339())
        .fetch_optional(pool.pool())
        .await
        .map_err(|e| Error::database(format!("failed to look up refresh token: {e}")))?;

        let Some(row) = row else { return Ok(None) };
        let expires_at: String = row
            .try_get("expires_at")
            .map_err(|error| Error::database(format!("invalid expires_at: {error}")))?;
        Ok(Some(RefreshTokenRow {
            user_id: UserId::from(parse_uuid_column(&row, "user_id")?),
            token_hash: row
                .try_get("token_hash")
                .map_err(|error| Error::database(format!("invalid token_hash: {error}")))?,
            expires_at: DateTime::parse_from_rfc3339(&expires_at)
                .map_err(|error| Error::database(format!("invalid expires_at: {error}")))?
                .with_timezone(&Utc),
            revoked_at: row
                .try_get::<Option<String>, _>("revoked_at")
                .map_err(|error| Error::database(format!("invalid revoked_at: {error}")))?
                .map(|value| {
                    DateTime::parse_from_rfc3339(&value)
                        .map_err(|error| Error::database(format!("invalid revoked_at: {error}")))
                })
                .transpose()?
                .map(|value| value.with_timezone(&Utc)),
            created_at: parse_timestamp_column(&row, "created_at")?,
        }))
    }

    /// Revoke a token by hash. Idempotent: revoking an already-revoked (or
    /// unknown) token is not an error — logout must never fail open.
    pub async fn revoke(pool: &Pool, token_hash: &str) -> Result<()> {
        sqlx::query(
            "UPDATE refresh_tokens SET revoked_at = ? WHERE token_hash = ? AND revoked_at IS NULL",
        )
        .bind(Utc::now().to_rfc3339())
        .bind(token_hash)
        .execute(pool.pool())
        .await
        .map_err(|e| Error::database(format!("failed to revoke refresh token: {e}")))?;
        Ok(())
    }

    /// Revoke every live token for a user (password change, admin lockout).
    pub async fn revoke_all_for_user(pool: &Pool, user_id: UserId) -> Result<u64> {
        let result = sqlx::query(
            "UPDATE refresh_tokens SET revoked_at = ? WHERE user_id = ? AND revoked_at IS NULL",
        )
        .bind(Utc::now().to_rfc3339())
        .bind(user_id.to_string())
        .execute(pool.pool())
        .await
        .map_err(|e| Error::database(format!("failed to revoke user refresh tokens: {e}")))?;
        Ok(result.rows_affected())
    }

    /// Drop expired/revoked rows older than the cutoff. Housekeeping only —
    /// revoked rows could stay forever without correctness impact.
    pub async fn prune(pool: &Pool, older_than: DateTime<Utc>) -> Result<u64> {
        let result =
            sqlx::query("DELETE FROM refresh_tokens WHERE (expires_at < ?1 OR revoked_at < ?1)")
                .bind(older_than.to_rfc3339())
                .execute(pool.pool())
                .await
                .map_err(|e| Error::database(format!("failed to prune refresh tokens: {e}")))?;
        Ok(result.rows_affected())
    }
}

