//! // Dashboard aggregate stats
//!
//! stats query implementations.

//! [domain] query implementations.

use crate::connection::{acquire_timed, begin_immediate};
use crate::models::*;
use crate::Pool;
use gitforge_common::{Error, Result};
use sqlx::Row;
use chrono::{DateTime, Utc};
use uuid::Uuid;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DashboardStats {
    pub repositories: i64,
    pub pipelines: i64,
    pub artifacts: i64,
    pub runners_online: i64,
    pub runs_last_24h: i64,
    pub runs_succeeded_24h: i64,
}

pub struct StatsQueries;

impl StatsQueries {
    /// Read every dashboard aggregate in one round trip per scalar.
    ///
    /// Timestamps are stored as RFC3339 strings (`to_rfc3339()` on every
    /// write path), so the 24h window is bounded by an RFC3339 bound —
    /// not SQLite's space-separated `datetime('now', ...)`, which
    /// compares wrongly against the `T` separator inside the same day.
    pub async fn dashboard(pool: &Pool) -> Result<DashboardStats> {
        let count = |sql: &'static str| async move {
            let row = sqlx::query(sql)
                .fetch_one(pool.pool())
                .await
                .map_err(|e| Error::database(format!("dashboard count failed: {e}")))?;
            Ok::<i64, Error>(row.get::<i64, _>(0))
        };
        let window_bound = (Utc::now() - chrono::Duration::hours(24)).to_rfc3339();
        let run_row = sqlx::query(
            r#"
            SELECT
                COUNT(*) AS total,
                SUM(CASE WHEN status = 'succeeded' THEN 1 ELSE 0 END) AS succeeded
            FROM pipeline_runs
            WHERE created_at > ?
            "#,
        )
        .bind(window_bound)
        .fetch_one(pool.pool())
        .await
        .map_err(|e| Error::database(format!("dashboard run stats failed: {e}")))?;
        Ok(DashboardStats {
            repositories: count("SELECT COUNT(*) FROM repositories").await?,
            pipelines: count("SELECT COUNT(*) FROM pipelines").await?,
            artifacts: count("SELECT COUNT(*) FROM artifacts").await?,
            runners_online: count("SELECT COUNT(*) FROM runners WHERE status = 'online'").await?,
            runs_last_24h: run_row.get::<i64, _>("total"),
            runs_succeeded_24h: run_row.get::<Option<i64>, _>("succeeded").unwrap_or(0),
        })
    }
}
