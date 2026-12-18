//! Cron schedule queries
//!
//! Durable time-based pipeline triggers. The CI service's firing ticker
//! consumes [`CronScheduleQueries::due_schedules`]; the API surface manages
//! rows through the remaining CRUD methods.

use crate::queries::shared::{
    parse_optional_timestamp_column, parse_timestamp_column, parse_uuid_column,
};
use crate::Pool;
use chrono::{DateTime, Utc};
use cron::Schedule;
use gitforge_common::{Error, PipelineId, RepoId, Result};
use sqlx::sqlite::SqliteRow;
use sqlx::Row;
use std::str::FromStr;

fn hydrate(row: SqliteRow) -> Result<crate::models::CronSchedule> {
    let id = parse_uuid_column(&row, "id")?;
    let repo_id = RepoId::from(parse_uuid_column(&row, "repo_id")?);
    let pipeline_id = match row.try_get::<Option<String>, _>("pipeline_id") {
        Ok(Some(raw)) => Some(PipelineId::from(uuid::Uuid::parse_str(&raw).map_err(
            |error| Error::database(format!("invalid cron pipeline_id: {error}")),
        )?)),
        Ok(None) => None,
        Err(error) => {
            return Err(Error::database(format!(
                "invalid cron pipeline_id: {error}"
            )));
        }
    };
    Ok(crate::models::CronSchedule {
        id,
        repo_id,
        pipeline_id,
        expression: row
            .try_get("expression")
            .map_err(|error| Error::database(format!("invalid cron expression: {error}")))?,
        enabled: row
            .try_get::<i64, _>("enabled")
            .map(|value| value != 0)
            .map_err(|error| Error::database(format!("invalid cron enabled flag: {error}")))?,
        last_fired_at: parse_optional_timestamp_column(&row, "last_fired_at")?,
        created_at: parse_timestamp_column(&row, "created_at")?,
        updated_at: parse_timestamp_column(&row, "updated_at")?,
    })
}

/// Queries for the `cron_schedules` table.
pub struct CronScheduleQueries;

impl CronScheduleQueries {
    /// Insert a new schedule. The caller validates the expression first.
    pub async fn create(pool: &Pool, schedule: &crate::models::CronSchedule) -> Result<()> {
        sqlx::query(
            r#"INSERT INTO cron_schedules
                   (id, repo_id, pipeline_id, expression, enabled, last_fired_at, created_at, updated_at)
               VALUES (?, ?, ?, ?, ?, ?, ?, ?)"#,
        )
        .bind(schedule.id.to_string())
        .bind(schedule.repo_id.to_string())
        .bind(schedule.pipeline_id.map(|id| id.to_string()))
        .bind(&schedule.expression)
        .bind(i64::from(schedule.enabled))
        .bind(schedule.last_fired_at.map(|ts| ts.to_rfc3339()))
        .bind(schedule.created_at.to_rfc3339())
        .bind(schedule.updated_at.to_rfc3339())
        .execute(pool.pool())
        .await
        .map_err(|e| Error::database(format!("failed to create cron schedule: {e}")))?;
        Ok(())
    }

    /// Get a schedule by ID.
    pub async fn get(pool: &Pool, id: uuid::Uuid) -> Result<Option<crate::models::CronSchedule>> {
        let row = sqlx::query("SELECT * FROM cron_schedules WHERE id = ?")
            .bind(id.to_string())
            .fetch_optional(pool.pool())
            .await
            .map_err(|e| Error::database(format!("failed to get cron schedule: {e}")))?;
        match row {
            Some(row) => hydrate(row).map(Some),
            None => Ok(None),
        }
    }

    /// List schedules for a repository, newest first.
    pub async fn list_by_repo(
        pool: &Pool,
        repo_id: RepoId,
    ) -> Result<Vec<crate::models::CronSchedule>> {
        let rows =
            sqlx::query("SELECT * FROM cron_schedules WHERE repo_id = ? ORDER BY created_at DESC")
                .bind(repo_id.to_string())
                .fetch_all(pool.pool())
                .await
                .map_err(|e| Error::database(format!("failed to list cron schedules: {e}")))?;
        rows.into_iter().map(hydrate).collect()
    }

    /// Update the mutable fields of a schedule. `None` leaves a field
    /// unchanged; `Some(false)` disables, `Some(true)` re-enables.
    pub async fn update(
        pool: &Pool,
        id: uuid::Uuid,
        expression: Option<&str>,
        enabled: Option<bool>,
        pipeline_id: Option<Option<PipelineId>>,
    ) -> Result<Option<crate::models::CronSchedule>> {
        let current = Self::get(pool, id).await?;
        let Some(current) = current else {
            return Ok(None);
        };
        let next_expression = expression.unwrap_or(&current.expression).to_string();
        let next_enabled = enabled.unwrap_or(current.enabled);
        let next_pipeline = match pipeline_id {
            Some(inner) => inner,
            None => current.pipeline_id,
        };
        sqlx::query(
            r#"UPDATE cron_schedules
                   SET expression = ?, enabled = ?, pipeline_id = ?, updated_at = ?
               WHERE id = ?"#,
        )
        .bind(&next_expression)
        .bind(i64::from(next_enabled))
        .bind(next_pipeline.map(|pid| pid.to_string()))
        .bind(Utc::now().to_rfc3339())
        .bind(id.to_string())
        .execute(pool.pool())
        .await
        .map_err(|e| Error::database(format!("failed to update cron schedule: {e}")))?;
        Self::get(pool, id).await
    }

    /// Delete a schedule. Returns true when a row was removed.
    pub async fn delete(pool: &Pool, id: uuid::Uuid) -> Result<bool> {
        let result = sqlx::query("DELETE FROM cron_schedules WHERE id = ?")
            .bind(id.to_string())
            .execute(pool.pool())
            .await
            .map_err(|e| Error::database(format!("failed to delete cron schedule: {e}")))?;
        Ok(result.rows_affected() == 1)
    }

    /// Enabled schedules whose next scheduled time is at or before `now`.
    ///
    /// A schedule with no `last_fired_at` is due immediately (its first
    /// tick fires on the first evaluation). Expression parsing happens
    /// here so a malformed row (written before validation existed) is
    /// skipped with a warning instead of stalling the whole sweep.
    pub async fn due_schedules(
        pool: &Pool,
        now: DateTime<Utc>,
    ) -> Result<Vec<crate::models::CronSchedule>> {
        let rows = sqlx::query("SELECT * FROM cron_schedules WHERE enabled = 1")
            .fetch_all(pool.pool())
            .await
            .map_err(|e| Error::database(format!("failed to list cron schedules: {e}")))?;
        let mut due = Vec::new();
        for row in rows {
            let schedule = hydrate(row)?;
            let parsed = match Schedule::from_str(&schedule.expression) {
                Ok(parsed) => parsed,
                Err(error) => {
                    tracing::warn!(
                        schedule = %schedule.id,
                        %error,
                        "skipping cron schedule with unparseable expression"
                    );
                    continue;
                }
            };
            // The first upcoming slot after `now` is the next fire time.
            // The schedule is due when it has never fired, or when its
            // last fire predates that slot (a slot was missed).
            let Some(next) = parsed.after(&now).next() else {
                continue;
            };
            match schedule.last_fired_at {
                None => due.push(schedule),
                Some(fired) if fired < next => due.push(schedule),
                Some(_) => {}
            }
        }
        Ok(due)
    }

    /// Stamp `last_fired_at` after a successful trigger hand-off.
    pub async fn mark_fired(pool: &Pool, id: uuid::Uuid, at: DateTime<Utc>) -> Result<()> {
        sqlx::query("UPDATE cron_schedules SET last_fired_at = ?, updated_at = ? WHERE id = ?")
            .bind(at.to_rfc3339())
            .bind(Utc::now().to_rfc3339())
            .bind(id.to_string())
            .execute(pool.pool())
            .await
            .map_err(|e| Error::database(format!("failed to mark cron schedule fired: {e}")))?;
        Ok(())
    }
}
