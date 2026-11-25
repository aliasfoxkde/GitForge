//! // User Queries
//!
//! //_user query implementations.

//! [domain] query implementations.

use crate::connection::{acquire_timed, begin_immediate};
use crate::models::*;
use crate::Pool;
use gitforge_common::{Error, Result};
use sqlx::Row;
use chrono::{DateTime, Utc};
use uuid::Uuid;
use crate::queries::shared::*;
use gitforge_common::{UserId};


pub struct UserQueries;

impl UserQueries {
    /// Get the persisted role for a user. This is kept separate from the
    /// legacy User model so existing callers remain source-compatible while
    /// the schema gains least-privilege role persistence.
    pub async fn get_role(pool: &Pool, id: UserId) -> Result<Option<String>> {
        let row = sqlx::query("SELECT role FROM users WHERE id = ?")
            .bind(id.to_string())
            .fetch_optional(pool.pool())
            .await
            .map_err(|e| Error::database(format!("failed to get user role: {e}")))?;
        Ok(row.map(|row| row.get::<String, _>("role")))
    }

    /// Set a user's persisted least-privilege role.
    pub async fn set_role(pool: &Pool, id: UserId, role: &str) -> Result<bool> {
        let result = sqlx::query("UPDATE users SET role = ? WHERE id = ?")
            .bind(role)
            .bind(id.to_string())
            .execute(pool.pool())
            .await
            .map_err(|e| Error::database(format!("failed to set user role: {e}")))?;
        Ok(result.rows_affected() == 1)
    }

    /// Count users currently holding a persisted role.
    pub async fn count_role(pool: &Pool, role: &str) -> Result<i64> {
        let row = sqlx::query("SELECT COUNT(*) AS count FROM users WHERE role = ?")
            .bind(role)
            .fetch_one(pool.pool())
            .await
            .map_err(|e| Error::database(format!("failed to count user roles: {e}")))?;
        Ok(row.get::<i64, _>("count"))
    }

    /// Create a new user
    pub async fn create(pool: &Pool, user: &crate::models::User) -> Result<()> {
        sqlx::query(
            r#"
            INSERT INTO users (id, username, email, password_hash, created_at)
            VALUES (?, ?, ?, ?, ?)
            "#,
        )
        .bind(user.id.to_string())
        .bind(&user.username)
        .bind(&user.email)
        .bind(&user.password_hash)
        .bind(user.created_at.to_rfc3339())
        .execute(pool.pool())
        .await
        .map_err(|e| Error::database(format!("failed to create user: {e}")))?;
        Ok(())
    }

    /// Create a user with an explicitly selected least-privilege role.
    ///
    /// This is intentionally separate from `create` so existing callers retain
    /// the schema default while administrative bootstrap can assign `admin`
    /// atomically with the account insert.
    pub async fn create_with_role(
        pool: &Pool,
        user: &crate::models::User,
        role: &str,
    ) -> Result<()> {
        if !matches!(role, "admin" | "maintainer" | "developer" | "read_only") {
            return Err(Error::invalid_input(format!(
                "unsupported user role: {role}"
            )));
        }
        sqlx::query(
            r#"
            INSERT INTO users (id, username, email, password_hash, role, created_at)
            VALUES (?, ?, ?, ?, ?, ?)
            "#,
        )
        .bind(user.id.to_string())
        .bind(&user.username)
        .bind(&user.email)
        .bind(&user.password_hash)
        .bind(role)
        .bind(user.created_at.to_rfc3339())
        .execute(pool.pool())
        .await
        .map_err(|e| Error::database(format!("failed to create user with role: {e}")))?;
        Ok(())
    }

    /// Get a user by ID
    pub async fn get(pool: &Pool, id: UserId) -> Result<Option<crate::models::User>> {
        let row = sqlx::query("SELECT * FROM users WHERE id = ?")
            .bind(id.to_string())
            .fetch_optional(pool.pool())
            .await
            .map_err(|e| Error::database(format!("failed to get user: {e}")))?;

        row.map(hydrate_user).transpose()
    }

    /// Get a user by username
    pub async fn get_by_username(
        pool: &Pool,
        username: &str,
    ) -> Result<Option<crate::models::User>> {
        let row = sqlx::query("SELECT * FROM users WHERE username = ?")
            .bind(username)
            .fetch_optional(pool.pool())
            .await
            .map_err(|e| Error::database(format!("failed to get user by username: {e}")))?;

        row.map(hydrate_user).transpose()
    }

    /// List all users
    pub async fn list(pool: &Pool) -> Result<Vec<crate::models::User>> {
        let rows = sqlx::query("SELECT * FROM users ORDER BY created_at DESC")
            .fetch_all(pool.pool())
            .await
            .map_err(|e| Error::database(format!("failed to list users: {e}")))?;

        let users = rows
            .into_iter()
            .map(hydrate_user)
            .collect::<Result<Vec<_>>>()?;

        Ok(users)
    }
}
