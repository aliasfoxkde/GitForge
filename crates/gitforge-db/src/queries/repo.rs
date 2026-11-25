//! // Repository Queries
//!
//! //_repository query implementations.

//! [domain] query implementations.

use crate::connection::{acquire_timed, begin_immediate};
use crate::models::*;
use crate::Pool;
use gitforge_common::{Error, Result};
use sqlx::Row;
use chrono::{DateTime, Utc};
use uuid::Uuid;
use crate::queries::shared::*;
use gitforge_common::{RepoId, UserId};


pub struct RepoQueries;

impl RepoQueries {
    /// Create a new repository
    pub async fn create(pool: &Pool, repo: &crate::models::Repository) -> Result<()> {
        sqlx::query(
            r#"
            INSERT INTO repositories (id, name, owner_id, visibility, git_path, required_checks, deny_non_fast_forward, created_at, updated_at)
            VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)
            "#,
        )
        .bind(repo.id.to_string())
        .bind(&repo.name)
        .bind(repo.owner_id.to_string())
        .bind(&repo.visibility)
        .bind(&repo.git_path)
        .bind(serde_json::to_string(&repo.required_checks).map_err(|e| {
            Error::database(format!("failed to serialize required checks: {e}"))
        })?)
        .bind(i64::from(repo.deny_non_fast_forward))
        .bind(repo.created_at.to_rfc3339())
        .bind(repo.updated_at.to_rfc3339())
        .execute(pool.pool())
        .await
        .map_err(|e| Error::database(format!("failed to create repository: {e}")))?;
        Ok(())
    }

    /// Persist the ref-update policy (#240) for a repository.
    ///
    /// Single conditional UPDATE in an immediate transaction so a policy read
    /// on the push path can never observe a half-applied pair of settings.
    pub async fn update_policy(
        pool: &Pool,
        repo_id: RepoId,
        required_checks: &[String],
        deny_non_fast_forward: bool,
    ) -> Result<()> {
        let required_checks_json = serde_json::to_string(required_checks)
            .map_err(|e| Error::database(format!("failed to serialize required checks: {e}")))?;
        let mut tx = begin_immediate(pool.pool(), "policy update").await?;
        let result = sqlx::query(
            "UPDATE repositories SET required_checks = ?, deny_non_fast_forward = ?, \
             updated_at = ? WHERE id = ?",
        )
        .bind(&required_checks_json)
        .bind(i64::from(deny_non_fast_forward))
        .bind(Utc::now().to_rfc3339())
        .bind(repo_id.to_string())
        .execute(&mut *tx)
        .await
        .map_err(|e| Error::database(format!("failed to update repository policy: {e}")))?;
        if result.rows_affected() == 0 {
            return Err(Error::not_found("repository", repo_id.to_string()));
        }
        tx.commit()
            .await
            .map_err(|e| Error::database(format!("failed to commit policy update: {e}")))?;
        Ok(())
    }

    /// Get a repository by ID
    pub async fn get(pool: &Pool, id: RepoId) -> Result<Option<crate::models::Repository>> {
        let row = sqlx::query("SELECT * FROM repositories WHERE id = ?")
            .bind(id.to_string())
            .fetch_optional(pool.pool())
            .await
            .map_err(|e| Error::database(format!("failed to get repository: {e}")))?;

        match row {
            Some(row) => hydrate_repository(row).map(Some),
            None => Ok(None),
        }
    }

    /// List repositories by owner
    pub async fn list_by_owner(
        pool: &Pool,
        owner_id: UserId,
    ) -> Result<Vec<crate::models::Repository>> {
        let rows = sqlx::query("SELECT * FROM repositories WHERE owner_id = ?")
            .bind(owner_id.to_string())
            .fetch_all(pool.pool())
            .await
            .map_err(|e| Error::database(format!("failed to list repositories: {e}")))?;

        let repos = rows
            .into_iter()
            .map(hydrate_repository)
            .collect::<Result<Vec<_>>>()?;

        Ok(repos)
    }

    /// Delete a repository
    pub async fn delete(pool: &Pool, id: RepoId) -> Result<()> {
        // Repository deletion is an explicit destructive operation. Remove
        // all dependent execution history in one transaction so a repository
        // with completed or failed CI runs can be deleted just like an empty
        // repository. The schema intentionally keeps these foreign keys
        // restrictive to protect history during ordinary mutations.
        let mut tx = begin_immediate(pool.pool(), "repository delete").await?;
        let repo_id = id.to_string();
        for statement in [
            "DELETE FROM artifacts WHERE job_id IN (SELECT id FROM jobs WHERE pipeline_run_id IN (SELECT id FROM pipeline_runs WHERE repo_id = ?))",
            "DELETE FROM job_log_chunks WHERE job_id IN (SELECT id FROM jobs WHERE pipeline_run_id IN (SELECT id FROM pipeline_runs WHERE repo_id = ?))",
            "DELETE FROM jobs WHERE pipeline_run_id IN (SELECT id FROM pipeline_runs WHERE repo_id = ?)",
            "DELETE FROM pipeline_runs WHERE repo_id = ?",
            "DELETE FROM pipelines WHERE repo_id = ?",
            "DELETE FROM repositories WHERE id = ?",
        ] {
            sqlx::query(statement)
                .bind(&repo_id)
                .execute(&mut *tx)
                .await
                .map_err(|e| Error::database(format!("failed to delete repository: {e}")))?;
        }
        tx.commit()
            .await
            .map_err(|e| Error::database(format!("failed to commit repository delete: {e}")))?;
        Ok(())
    }

    /// List all repositories
    pub async fn list(pool: &Pool) -> Result<Vec<crate::models::Repository>> {
        let rows = sqlx::query("SELECT * FROM repositories ORDER BY created_at DESC")
            .fetch_all(pool.pool())
            .await
            .map_err(|e| Error::database(format!("failed to list repositories: {e}")))?;

        let repos = rows
            .into_iter()
            .map(hydrate_repository)
            .collect::<Result<Vec<_>>>()?;

        Ok(repos)
    }

    /// Get a repository by owner username and repository name
    pub async fn get_by_owner_and_name(
        pool: &Pool,
        owner_username: &str,
        repo_name: &str,
    ) -> Result<Option<crate::models::Repository>> {
        let row = sqlx::query(
            r#"
            SELECT r.* FROM repositories r
            JOIN users u ON r.owner_id = u.id
            WHERE u.username = ? AND r.name = ?
            "#,
        )
        .bind(owner_username)
        .bind(repo_name)
        .fetch_optional(pool.pool())
        .await
        .map_err(|e| Error::database(format!("failed to get repository by owner and name: {e}")))?;

        match row {
            Some(row) => hydrate_repository(row).map(Some),
            None => Ok(None),
        }
    }
}
