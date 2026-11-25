//! // Pipeline Run Queries
//!
//! //_pipeline_run query implementations.

//! [domain] query implementations.

use crate::connection::{acquire_timed, begin_immediate};
use crate::models::*;
use crate::Pool;
use gitforge_common::{Error, Result};
use sqlx::Row;
use chrono::{DateTime, Utc};
use uuid::Uuid;
use crate::queries::shared::*;
use gitforge_common::{PipelineId, PipelineRunId, RepoId, UserId};


pub struct PipelineRunQueries;

impl PipelineRunQueries {
    /// Create a new pipeline run
    pub async fn create(pool: &Pool, run: &crate::models::PipelineRun) -> Result<()> {
        sqlx::query(
            r#"
            INSERT INTO pipeline_runs (id, pipeline_id, repo_id, status, triggered_by, commit_hash, started_at, finished_at, created_at, error, ref_name, push_base_sha)
            VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
            "#,
        )
        .bind(run.id.to_string())
        .bind(run.pipeline_id.to_string())
        .bind(run.repo_id.to_string())
        .bind(&run.status)
        .bind(&run.triggered_by)
        .bind(&run.commit_hash)
        .bind(run.started_at.map(|dt| dt.to_rfc3339()))
        .bind(run.finished_at.map(|dt| dt.to_rfc3339()))
        .bind(run.created_at.to_rfc3339())
        .bind(&run.error)
        .bind(&run.ref_name)
        .bind(&run.push_base_sha)
        .execute(pool.pool())
        .await
        .map_err(|e| Error::database(format!("failed to create pipeline run: {e}")))?;
        Ok(())
    }

    /// Get a pipeline run by ID
    pub async fn get(pool: &Pool, id: PipelineRunId) -> Result<Option<crate::models::PipelineRun>> {
        let row = sqlx::query("SELECT * FROM pipeline_runs WHERE id = ?")
            .bind(id.to_string())
            .fetch_optional(pool.pool())
            .await
            .map_err(|e| Error::database(format!("failed to get pipeline run: {e}")))?;

        match row {
            Some(row) => hydrate_pipeline_run(row).map(Some),
            None => Ok(None),
        }
    }

    /// Update pipeline run status.
    ///
    /// A terminal verdict is final: once a run is `succeeded`, `failed`,
    /// `cancelled`, or timed out, later graders cannot rewrite it (F24 — a
    /// cancelled run whose late head job still executed was resurrected to
    /// `succeeded` here, with honest work but dishonest bookkeeping). The
    /// guard is a single conditional UPDATE so two graders racing cannot
    /// both pass it; a blocked write is a no-op that logs both verdicts.
    /// Re-writing the same terminal status stays allowed (idempotent
    /// re-finalize after a restart).
    pub async fn update_status(pool: &Pool, id: PipelineRunId, status: &str) -> Result<()> {
        Self::update_status_with_error(pool, id, status, None).await
    }

    /// Update pipeline run status, optionally recording the cause of a
    /// non-success verdict.
    ///
    /// Same terminal-verdict guard as [`Self::update_status`]. A supplied
    /// error lands on the run row so a failed run explains itself in the API
    /// without log access; a reason-less rewrite of the same status never
    /// erases a previously recorded reason (first cause wins).
    pub async fn update_status_with_error(
        pool: &Pool,
        id: PipelineRunId,
        status: &str,
        error: Option<&str>,
    ) -> Result<()> {
        let finished_at = matches!(
            status,
            "succeeded" | "failed" | "cancelled" | "timed_out" | "timeout" | "timed-out"
        )
        .then(|| Utc::now().to_rfc3339());
        let result = sqlx::query(
            "UPDATE pipeline_runs SET status = ?, finished_at = COALESCE(finished_at, ?), \
             error = COALESCE(?, error) \
             WHERE id = ? AND (status IS NULL OR status NOT IN \
             ('succeeded','failed','cancelled','timed_out','timeout','timed-out') OR status = ?)",
        )
        .bind(status)
        .bind(finished_at.clone())
        .bind(error)
        .bind(id.to_string())
        .bind(status)
        .execute(pool.pool())
        .await
        .map_err(|e| Error::database(format!("failed to update pipeline run status: {e}")))?;
        if result.rows_affected() == 0 {
            let durable =
                sqlx::query_scalar::<_, String>("SELECT status FROM pipeline_runs WHERE id = ?")
                    .bind(id.to_string())
                    .fetch_optional(pool.pool())
                    .await
                    .map_err(|e| {
                        Error::database(format!("failed to read pipeline run status: {e}"))
                    })?;
            if let Some(durable) = durable {
                if durable != status {
                    tracing::warn!(
                        run = %id,
                        durable = %durable,
                        attempted = %status,
                        "refusing to rewrite a terminal run verdict (F24)"
                    );
                }
            }
        }
        Ok(())
    }

    /// List pipeline runs by pipeline
    pub async fn list_by_pipeline(
        pool: &Pool,
        pipeline_id: PipelineId,
    ) -> Result<Vec<crate::models::PipelineRun>> {
        let rows = sqlx::query(
            "SELECT * FROM pipeline_runs WHERE pipeline_id = ? ORDER BY created_at DESC",
        )
        .bind(pipeline_id.to_string())
        .fetch_all(pool.pool())
        .await
        .map_err(|e| Error::database(format!("failed to list pipeline runs: {e}")))?;

        let runs = rows
            .into_iter()
            .map(hydrate_pipeline_run)
            .collect::<Result<Vec<_>>>()?;

        Ok(runs)
    }

    /// List all pipeline runs
    pub async fn list(pool: &Pool) -> Result<Vec<crate::models::PipelineRun>> {
        let rows = sqlx::query("SELECT * FROM pipeline_runs ORDER BY created_at DESC")
            .fetch_all(pool.pool())
            .await
            .map_err(|e| Error::database(format!("failed to list pipeline runs: {e}")))?;

        let runs = rows
            .into_iter()
            .map(hydrate_pipeline_run)
            .collect::<Result<Vec<_>>>()?;

        Ok(runs)
    }

    /// List the runs that are not yet terminal, oldest first.
    ///
    /// The reconciliation sweep and the engine rebuild used to read every
    /// run in the table and skip the terminal ones in Rust. With a table
    /// holding years of history that is a full-table scan plus a
    /// multi-thousand-row hydration on every pass — and the sweeps run on a
    /// loop, not once at startup. This listing reads only the non-terminal
    /// rows through a partial index and returns them oldest first, so a
    /// backlog is worked through from the front instead of being re-read
    /// in full on every tick.
    pub async fn list_non_terminal(pool: &Pool) -> Result<Vec<crate::models::PipelineRun>> {
        let rows = sqlx::query(
            "SELECT * FROM pipeline_runs \
             WHERE status NOT IN ('succeeded', 'failed', 'cancelled', 'timed_out', 'timeout', 'timed-out') \
             ORDER BY created_at ASC",
        )
        .fetch_all(pool.pool())
        .await
        .map_err(|e| Error::database(format!("failed to list non-terminal pipeline runs: {e}")))?;

        let runs = rows
            .into_iter()
            .map(hydrate_pipeline_run)
            .collect::<Result<Vec<_>>>()?;

        Ok(runs)
    }

    /// List pipeline runs for an API listing: bounded, ordered, and scoped.
    ///
    /// The listing used to read every run in the table and then filter it in
    /// Rust, issuing one repository authorization query per row. With
    /// thousands of historical runs that was thousands of round trips on a
    /// listing that clients poll, and the `limit`, `repo_id` and `order`
    /// query parameters were ignored. Joining the repository table
    /// replaces the per-row authorization with one index lookup and lets
    /// the database do the bounding.
    ///
    /// `owner_id` restricts the listing to the repositories the caller owns;
    /// `None` means the caller may manage jobs in every repository.
    pub async fn list_scoped(
        pool: &Pool,
        repo_id: Option<RepoId>,
        owner_id: Option<UserId>,
        newest_first: bool,
        limit: i64,
    ) -> Result<Vec<crate::models::PipelineRun>> {
        let sql = if newest_first {
            "SELECT r.* FROM pipeline_runs r \
             JOIN repositories repo ON repo.id = r.repo_id \
             WHERE (? IS NULL OR r.repo_id = ?) \
               AND (? IS NULL OR repo.owner_id = ?) \
             ORDER BY r.created_at DESC \
             LIMIT ?"
        } else {
            "SELECT r.* FROM pipeline_runs r \
             JOIN repositories repo ON repo.id = r.repo_id \
             WHERE (? IS NULL OR r.repo_id = ?) \
               AND (? IS NULL OR repo.owner_id = ?) \
             ORDER BY r.created_at ASC \
             LIMIT ?"
        };

        let rows = sqlx::query(sql)
            .bind(repo_id.map(|id| id.to_string()))
            .bind(repo_id.map(|id| id.to_string()))
            .bind(owner_id.map(|id| id.to_string()))
            .bind(owner_id.map(|id| id.to_string()))
            .bind(limit)
            .fetch_all(pool.pool())
            .await
            .map_err(|e| Error::database(format!("failed to list pipeline runs: {e}")))?;

        let runs = rows
            .into_iter()
            .map(hydrate_pipeline_run)
            .collect::<Result<Vec<_>>>()?;

        Ok(runs)
    }

    /// Load several pipeline runs by id in one query.
    ///
    /// Scheduler recovery (F24 reconciliation sweep, load_pending_jobs)
    /// needs the run behind every queued job. Loading them one at a time
    /// made each pass issue one query per job, so a large backlog cost
    /// thousands of round trips on every tick.
    pub async fn get_many(
        pool: &Pool,
        ids: &[PipelineRunId],
    ) -> Result<std::collections::HashMap<PipelineRunId, crate::models::PipelineRun>> {
        let mut loaded = std::collections::HashMap::new();
        if ids.is_empty() {
            return Ok(loaded);
        }

        let encoded =
            serde_json::to_string(&ids.iter().map(ToString::to_string).collect::<Vec<String>>())
                .map_err(|e| Error::database(format!("failed to encode pipeline run ids: {e}")))?;

        let rows =
            sqlx::query("SELECT * FROM pipeline_runs WHERE id IN (SELECT value FROM json_each(?))")
                .bind(encoded)
                .fetch_all(pool.pool())
                .await
                .map_err(|e| Error::database(format!("failed to load pipeline runs: {e}")))?;

        for row in rows {
            let run = hydrate_pipeline_run(row)?;
            loaded.insert(run.id, run);
        }

        Ok(loaded)
    }

    /// List per-pipeline outcomes recorded for one commit, latest first (#240).
    ///
    /// The ref-update policy matches on the exact commit hash a push wants to
    /// install, so no ancestry walk is needed — the receive path only asks
    /// "has this commit already built green". Hash comparison is
    /// case-insensitive because git clients send lowercase hex while older
    /// rows may carry uppercase from external triggers.
    pub async fn list_commit_statuses(
        pool: &Pool,
        repo_id: RepoId,
        commit_hash: &str,
    ) -> Result<Vec<CommitRunStatus>> {
        let rows = sqlx::query_as::<_, (String, Option<String>)>(
            "SELECT p.name, r.status FROM pipeline_runs r \
             JOIN pipelines p ON r.pipeline_id = p.id \
             WHERE r.repo_id = ? AND LOWER(r.commit_hash) = LOWER(?) \
             ORDER BY r.created_at DESC",
        )
        .bind(repo_id.to_string())
        .bind(commit_hash)
        .fetch_all(pool.pool())
        .await
        .map_err(|e| {
            Error::database(format!(
                "failed to list commit statuses for ref policy: {e}"
            ))
        })?;

        Ok(rows
            .into_iter()
            .map(|(pipeline, status)| CommitRunStatus { pipeline, status })
            .collect())
    }
}

/// A single pipeline run's outcome for one commit, as read from the database.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitRunStatus {
    pub pipeline: String,
    pub status: Option<String>,
}

/// The outcome of one required check for a commit under the ref-update policy.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RequiredCheckStatus {
    /// Pipeline name the check gates on.
    pub check: String,
    /// Latest durable run status for that pipeline on the commit; `None`
    /// when the pipeline has never run on it.
    pub status: Option<String>,
}

impl RequiredCheckStatus {
    /// Green means the pipeline's latest run for the commit succeeded. A
    /// pending, running, cancelled, failed, or never-run check is not green.
    pub fn is_green(&self) -> bool {
        self.status.as_deref() == Some("succeeded")
    }
}

/// True when every required check is green. An empty check list is vacuously
/// satisfied — repositories without a configured policy never block pushes.
pub fn required_checks_satisfied(checks: &[RequiredCheckStatus]) -> bool {
    checks.iter().all(RequiredCheckStatus::is_green)
}

/// Aggregate raw per-run statuses into one entry per required check.
///
/// The most recent run of a pipeline wins; `run_statuses` must be ordered
/// latest-first (as `PipelineRunQueries::list_commit_statuses` returns them),
/// and later duplicate rows for the same pipeline are ignored.
pub fn evaluate_required_checks(
    required_checks: &[String],
    run_statuses: &[CommitRunStatus],
) -> Vec<RequiredCheckStatus> {
    required_checks
        .iter()
        .map(|check| {
            let status = run_statuses
                .iter()
                .find(|run| run.pipeline == *check)
                .and_then(|run| run.status.clone());
            RequiredCheckStatus {
                check: check.clone(),
                status,
            }
        })
        .collect()
}
