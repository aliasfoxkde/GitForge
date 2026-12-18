//! // Pipeline Queries
//!
//! //_pipeline query implementations.

//! [domain] query implementations.

use crate::connection::begin_immediate;
use crate::models::*;
use crate::queries::shared::*;
use crate::Pool;
use chrono::Utc;
use gitforge_common::{Error, Result};
use gitforge_common::{PipelineId, PipelineRunId, RepoId};

pub struct PipelineQueries;

impl PipelineQueries {
    /// Create a new pipeline
    pub async fn create(pool: &Pool, pipeline: &crate::models::Pipeline) -> Result<()> {
        sqlx::query(
            r#"
            INSERT INTO pipelines (id, repo_id, name, trigger_type, config, created_at)
            VALUES (?, ?, ?, ?, ?, ?)
            "#,
        )
        .bind(pipeline.id.to_string())
        .bind(pipeline.repo_id.to_string())
        .bind(&pipeline.name)
        .bind(&pipeline.trigger_type)
        .bind(pipeline.config.to_string())
        .bind(pipeline.created_at.to_rfc3339())
        .execute(pool.pool())
        .await
        .map_err(|e| Error::database(format!("failed to create pipeline: {e}")))?;
        Ok(())
    }

    /// Retire the currently active pipeline version for (repo_id, name).
    ///
    /// The partial UNIQUE index `idx_pipelines_active_repo_name` admits only
    /// one active row per repository and name, so a newly pushed version
    /// must deactivate its predecessor or every push after the first fails
    /// run creation with a constraint violation. Superseded rows stay as
    /// history with active = 0.
    pub async fn deactivate_active(pool: &Pool, repo_id: RepoId, name: &str) -> Result<()> {
        sqlx::query(
            "UPDATE pipelines SET active = 0 WHERE repo_id = ? AND name = ? AND active = 1",
        )
        .bind(repo_id.to_string())
        .bind(name)
        .execute(pool.pool())
        .await
        .map_err(|e| Error::database(format!("failed to deactivate pipeline: {e}")))?;
        Ok(())
    }

    /// Record a push's pipeline version and its new run as one durable step.
    ///
    /// The trigger consumer used to issue three independent autocommit
    /// writes (deactivate predecessor, insert pipeline, insert run): a busy
    /// failure between them left a retired predecessor with no successor or
    /// a pipeline with no run, and a retried trigger then minted a second
    /// pipeline version. One BEGIN IMMEDIATE transaction makes the trio
    /// all-or-nothing so a durable trigger request can never point at a
    /// half-created run.
    ///
    /// Version retention (F4): after the insert, run-less versions of the
    /// same (repo_id, name) beyond the newest `PIPELINE_VERSION_RETENTION`
    /// (10) are deleted in the same transaction.
    /// Only run-less rows are eligible — pipeline_runs.pipeline_id
    /// references the version row, so deleting a run-bearing version would
    /// orphan run history. The 226-row dsc / 69-row VIVERE growth from the
    /// 2026-09-20 audit came from exactly this insert path; the prune keeps
    /// the table bounded without a separate sweeper.
    pub async fn activate_pipeline_and_create_run(
        pool: &Pool,
        pipeline: &crate::models::Pipeline,
        run: &crate::models::PipelineRun,
    ) -> Result<()> {
        let mut transaction = begin_immediate(pool.pool(), "pipeline activation").await?;
        sqlx::query(
            "UPDATE pipelines SET active = 0 WHERE repo_id = ? AND name = ? AND active = 1",
        )
        .bind(pipeline.repo_id.to_string())
        .bind(&pipeline.name)
        .execute(&mut *transaction)
        .await
        .map_err(|e| Error::database(format!("failed to deactivate pipeline: {e}")))?;
        sqlx::query(
            r#"
            INSERT INTO pipelines (id, repo_id, name, trigger_type, config, created_at)
            VALUES (?, ?, ?, ?, ?, ?)
            "#,
        )
        .bind(pipeline.id.to_string())
        .bind(pipeline.repo_id.to_string())
        .bind(&pipeline.name)
        .bind(&pipeline.trigger_type)
        .bind(pipeline.config.to_string())
        .bind(pipeline.created_at.to_rfc3339())
        .execute(&mut *transaction)
        .await
        .map_err(|e| Error::database(format!("failed to create pipeline: {e}")))?;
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
        .execute(&mut *transaction)
        .await
        .map_err(|e| Error::database(format!("failed to create pipeline run: {e}")))?;

        // Retention sweep, same transaction (F4): keep the newest
        // PIPELINE_VERSION_RETENTION versions; delete run-less older ones.
        sqlx::query(
            r#"
            DELETE FROM pipelines
            WHERE repo_id = ? AND name = ? AND id NOT IN (?, ?)
              AND NOT EXISTS (
                  SELECT 1 FROM pipeline_runs pr WHERE pr.pipeline_id = pipelines.id
              )
              AND id NOT IN (
                  SELECT id FROM pipelines
                  WHERE repo_id = ? AND name = ?
                  ORDER BY created_at DESC, id DESC
                  LIMIT ?
              )
            "#,
        )
        .bind(pipeline.repo_id.to_string())
        .bind(&pipeline.name)
        .bind(pipeline.id.to_string())
        .bind(run.pipeline_id.to_string())
        .bind(pipeline.repo_id.to_string())
        .bind(&pipeline.name)
        .bind(i64::from(PIPELINE_VERSION_RETENTION))
        .execute(&mut *transaction)
        .await
        .map_err(|e| Error::database(format!("failed to prune pipeline versions: {e}")))?;

        transaction
            .commit()
            .await
            .map_err(|e| Error::database(format!("failed to commit pipeline activation: {e}")))?;
        Ok(())
    }

    /// Number of active pipeline versions for (repo_id, name) — at most one
    /// by the partial UNIQUE index; lets callers verify deactivation.
    pub async fn count_active(pool: &Pool, repo_id: RepoId, name: &str) -> Result<i64> {
        let (count,) = sqlx::query_as::<_, (i64,)>(
            "SELECT COUNT(*) FROM pipelines WHERE repo_id = ? AND name = ? AND active = 1",
        )
        .bind(repo_id.to_string())
        .bind(name)
        .fetch_one(pool.pool())
        .await
        .map_err(|e| Error::database(format!("failed to count active pipelines: {e}")))?;
        Ok(count)
    }

    /// Supersede older runs on the same (repo, ref, pipeline) when a newer
    /// push lands: grade their non-terminal rows `cancelled` and cancel the
    /// runs' never-dispatched job rows. The newest SHA wins — executing a
    /// stale SHA's queued jobs after its successor arrived only burns
    /// runner capacity on code that is already history (2026-11-02 queue
    /// incident: a 109-job backlog that a supersede policy would have cut
    /// ~7×). Rows already `assigned`/`running` belong to the runner
    /// lifecycle and are left alone; their runs still finalize from the
    /// job outcomes. Returns the number of runs superseded.
    ///
    /// "Same pipeline" is the pipeline's logical identity — its name and
    /// trigger type within the repo — not the `pipelines` row id. The push
    /// path mints a fresh `PipelineId` and activates a new version row for
    /// every push, so consecutive pushes of one repo carry different row
    /// ids on their runs; matching on the row id could therefore never
    /// reach the previous push's run, and the policy was vacuous.
    pub async fn supersede_stale_runs(
        pool: &Pool,
        repo_id: RepoId,
        ref_name: &str,
        pipeline_id: PipelineId,
        keep_run_id: PipelineRunId,
    ) -> Result<u64> {
        let mut transaction = begin_immediate(pool.pool(), "run supersede").await?;
        let stale: Vec<String> = sqlx::query_scalar(
            "SELECT pr.id FROM pipeline_runs pr \
             JOIN pipelines p ON p.id = pr.pipeline_id \
             JOIN pipelines target ON target.id = ? AND target.repo_id = pr.repo_id \
             WHERE pr.repo_id = ? \
             AND p.name = target.name AND p.trigger_type = target.trigger_type \
             AND pr.id != ? \
             AND pr.ref_name = ? \
             AND pr.status IN ('pending', 'running', 'queued') \
             AND pr.created_at < (SELECT created_at FROM pipeline_runs WHERE id = ?)",
        )
        .bind(pipeline_id.to_string())
        .bind(repo_id.to_string())
        .bind(keep_run_id.to_string())
        .bind(ref_name)
        .bind(keep_run_id.to_string())
        .fetch_all(&mut *transaction)
        .await
        .map_err(|e| Error::database(format!("failed to list stale runs: {e}")))?;
        let mut superseded = 0u64;
        for run_id in &stale {
            sqlx::query(
                "UPDATE jobs SET status = ?, finished_at = COALESCE(finished_at, ?) \
                 WHERE pipeline_run_id = ? AND status IN ('pending', 'queued')",
            )
            .bind(JobStatus::Cancelled.as_str())
            .bind(Utc::now().to_rfc3339())
            .bind(run_id)
            .execute(&mut *transaction)
            .await
            .map_err(|e| Error::database(format!("failed to cancel superseded jobs: {e}")))?;
            sqlx::query(
                "UPDATE pipeline_runs SET status = 'cancelled', \
                 finished_at = COALESCE(finished_at, ?), \
                 error = COALESCE(error, 'superseded by a newer push') \
                 WHERE id = ?",
            )
            .bind(Utc::now().to_rfc3339())
            .bind(run_id)
            .execute(&mut *transaction)
            .await
            .map_err(|e| Error::database(format!("failed to supersede run: {e}")))?;
            superseded += 1;
        }
        transaction
            .commit()
            .await
            .map_err(|e| Error::database(format!("failed to commit supersede: {e}")))?;
        Ok(superseded)
    }

    /// Delete a pipeline row outright.
    ///
    /// Only safe for definitions with no runs: runs reference their
    /// pipeline by id, so removing a run-bearing row would orphan that
    /// history. Callers decide (see the API delete route).
    pub async fn delete(pool: &Pool, id: PipelineId) -> Result<bool> {
        let result = sqlx::query("DELETE FROM pipelines WHERE id = ?")
            .bind(id.to_string())
            .execute(pool.pool())
            .await
            .map_err(|e| Error::database(format!("failed to delete pipeline: {e}")))?;
        Ok(result.rows_affected() == 1)
    }

    /// Update a pipeline's name and/or config.
    ///
    /// `None` fields are left unchanged (COALESCE). The active unique
    /// index on (repo_id, name) means a rename can collide; the caller
    /// surfaces the constraint error.
    pub async fn update(
        pool: &Pool,
        id: PipelineId,
        name: Option<&str>,
        config: Option<&serde_json::Value>,
    ) -> Result<Option<crate::models::Pipeline>> {
        let config_json = config
            .map(serde_json::to_string)
            .transpose()
            .map_err(|e| Error::database(format!("failed to serialize pipeline config: {e}")))?;
        sqlx::query(
            "UPDATE pipelines SET name = COALESCE(?, name), config = COALESCE(?, config) WHERE id = ?",
        )
        .bind(name)
        .bind(config_json)
        .bind(id.to_string())
        .execute(pool.pool())
        .await
        .map_err(|e| Error::database(format!("failed to update pipeline: {e}")))?;
        Self::get(pool, id).await
    }

    /// Get a pipeline by ID
    pub async fn get(pool: &Pool, id: PipelineId) -> Result<Option<crate::models::Pipeline>> {
        let row = sqlx::query("SELECT * FROM pipelines WHERE id = ?")
            .bind(id.to_string())
            .fetch_optional(pool.pool())
            .await
            .map_err(|e| Error::database(format!("failed to get pipeline: {e}")))?;

        match row {
            Some(row) => hydrate_pipeline(row).map(Some),
            None => Ok(None),
        }
    }

    /// List pipelines by repository
    pub async fn list_by_repo(
        pool: &Pool,
        repo_id: RepoId,
    ) -> Result<Vec<crate::models::Pipeline>> {
        let rows =
            sqlx::query("SELECT * FROM pipelines WHERE repo_id = ? ORDER BY created_at DESC")
                .bind(repo_id.to_string())
                .fetch_all(pool.pool())
                .await
                .map_err(|e| Error::database(format!("failed to list pipelines: {e}")))?;

        let pipelines = rows
            .into_iter()
            .map(hydrate_pipeline)
            .collect::<Result<Vec<_>>>()?;

        Ok(pipelines)
    }

    /// List the active pipelines, one per (repository, name).
    ///
    /// Retired versions remain as history and are addressable by id, but
    /// they are definitions, not endpoints: returning them here made
    /// `GET /api/pipelines` scan every superseded row ever recorded.
    pub async fn list(pool: &Pool) -> Result<Vec<crate::models::Pipeline>> {
        let rows = sqlx::query("SELECT * FROM pipelines WHERE active = 1 ORDER BY created_at DESC")
            .fetch_all(pool.pool())
            .await
            .map_err(|e| Error::database(format!("failed to list pipelines: {e}")))?;

        let pipelines = rows
            .into_iter()
            .map(hydrate_pipeline)
            .collect::<Result<Vec<_>>>()?;

        Ok(pipelines)
    }
}
